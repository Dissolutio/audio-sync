use crate::{
    audio::{self, Processes},
    network::{self, NetworkId},
    protocol::{self, FRAME_SAMPLES, Kind, MAX_PACKET, PCM_SAMPLES, Wire},
};
use opus::{Application, Channels, Decoder, Encoder};
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    collections::{BTreeMap, HashMap},
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const TICK: Duration = Duration::from_millis(10);
const MAX_PEERS: usize = 4;
const TIMEOUT: Duration = Duration::from_secs(3);
const HOST_LOSS_GRACE: Duration = Duration::from_secs(15);
const NETWORK_IDLE_REBIND: Duration = Duration::from_secs(10);
const INITIAL_DISCOVERY_INTERVAL: Duration = Duration::from_millis(400);
const MAX_DISCOVERY_INTERVAL: Duration = Duration::from_secs(5);
const OUTPUT_IDLE: Duration = Duration::from_millis(250);
const OUTPUT_RETRY_MIN: Duration = Duration::from_millis(250);
const OUTPUT_RETRY_MAX: Duration = Duration::from_secs(2);
// Room for every Sender's full jitter budget, so a briefly blocked output never makes
// the receive thread discard audio.
const MIX_QUEUE: usize = MAX_PEERS * 32;
// Captured 10 ms frames queued between parec and the encoder. PipeWire delivers capture
// in 20-40 ms (or larger, on battery) chunks; a one-frame queue dropped most of each.
const CAPTURE_QUEUE: usize = 32;
const QUALITY_WINDOW: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Host,
    Sender,
}

#[derive(Clone, Deserialize)]
pub struct Config {
    pub role: Role,
    pub key: String,
    #[serde(default)]
    pub host: Option<Ipv4Addr>,
    /// Host only: router ids of networks it may listen on; `None` allows any network.
    /// Filled from saved settings by the app, never from the webview.
    #[serde(skip)]
    pub trusted_networks: Option<Vec<String>>,
}

#[derive(Clone, Default, Serialize)]
pub struct Status {
    pub active: bool,
    pub recovery_required: bool,
    pub role: Option<Role>,
    pub network_state: NetworkState,
    pub peers: usize,
    pub error: Option<String>,
    pub output_waiting: bool,
    /// Host: audio currently buffered for the slowest Sender, in milliseconds.
    pub audio_buffer_ms: Option<u32>,
    /// Percentage of audio lost over the last few seconds: concealed or skipped on the
    /// Host, dropped before encoding on the Sender.
    pub audio_loss_percent: Option<f32>,
    /// Host with trusted networks enforced: the network it is currently on.
    pub network: Option<NetworkId>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum NetworkState {
    #[default]
    Idle,
    Searching,
    Connected,
    Reconnecting,
    Listening,
    /// Host paused: the current network is not trusted, so nothing is listening.
    Untrusted,
}

pub struct Controller {
    session: Option<Session>,
    status: Arc<Mutex<Status>>,
    journal: PathBuf,
}

struct Session {
    stop: Arc<AtomicBool>,
    processes: Processes,
    worker: JoinHandle<()>,
}

impl Controller {
    pub fn new(journal: PathBuf) -> Result<Self, String> {
        let error = audio::recover(&journal).err();
        let status = Status {
            recovery_required: error.is_some(),
            error,
            ..Status::default()
        };
        Ok(Self {
            session: None,
            status: Arc::new(Mutex::new(status)),
            journal,
        })
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    pub fn start(&mut self, config: Config) -> Result<(), String> {
        if self.status().active {
            return Err("Turn OFF before changing mode or pairing key.".into());
        }
        self.stop()?;
        if !cfg!(target_os = "linux") {
            return Err(
                "This version supports Linux with PulseAudio or pipewire-pulse only.".into(),
            );
        }
        let wire = Wire::new(&config.key)?;
        let processes = Processes::default();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread_processes = processes.clone();
        let status = self.status.clone();
        let journal = self.journal.clone();
        *status.lock().unwrap() = Status {
            active: true,
            role: Some(config.role),
            network_state: match config.role {
                Role::Host => NetworkState::Listening,
                Role::Sender => NetworkState::Searching,
            },
            ..Status::default()
        };
        let worker = thread::spawn(move || {
            let result = match config.role {
                Role::Host => host(
                    wire,
                    config.trusted_networks,
                    &thread_stop,
                    &thread_processes,
                    &status,
                ),
                Role::Sender => sender(
                    config.key,
                    config.host.unwrap_or(protocol::GROUP),
                    &journal,
                    &thread_stop,
                    &thread_processes,
                    &status,
                ),
            };
            thread_stop.store(true, Ordering::Release);
            thread_processes.stop();
            let cleanup = audio::recover(&journal);
            let recovery_required = cleanup.is_err();
            let error = result
                .err()
                .into_iter()
                .chain(cleanup.err())
                .collect::<Vec<_>>()
                .join(" ");
            *status.lock().unwrap() = Status {
                recovery_required,
                error: (!error.is_empty()).then_some(error),
                ..Status::default()
            };
        });
        self.session = Some(Session {
            stop,
            processes,
            worker,
        });
        Ok(())
    }

    pub fn stop(&mut self) -> Result<(), String> {
        let mut worker_error = None;
        if let Some(session) = self.session.take() {
            session.stop.store(true, Ordering::Release);
            session.processes.stop();
            if session.worker.join().is_err() {
                worker_error =
                    Some("Audio worker panicked; audio routing has been restored.".to_owned());
            }
        }
        if let Err(error) = audio::recover(&self.journal) {
            *self.status.lock().unwrap() = Status {
                recovery_required: true,
                error: Some(error.clone()),
                ..Status::default()
            };
            return Err(error);
        }
        *self.status.lock().unwrap() = Status::default();
        worker_error.map_or(Ok(()), Err)
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Binds the Host's discovery port. Joining the multicast group is best effort: when it
/// fails (for example "No such device" on a laptop with no route for the group), the
/// socket still answers Senders configured with this Host's IP address, and the
/// returned warning explains why automatic discovery is unavailable.
fn discovery_socket() -> Result<(UdpSocket, Option<String>), String> {
    let socket =
        Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).map_err(|e| e.to_string())?;
    socket.set_reuse_address(true).map_err(|e| e.to_string())?;
    socket
        .bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, protocol::PORT)).into())
        .map_err(|e| format!("Cannot listen on UDP port {}: {e}", protocol::PORT))?;
    let warning = socket
        .join_multicast_v4(&protocol::GROUP, &Ipv4Addr::UNSPECIFIED)
        .err()
        .map(|e| {
            format!(
                "Automatic discovery is unavailable on this laptop ({e}). \
                 Enter this Host's IPv4 address on each Sender."
            )
        });
    socket.set_nonblocking(true).map_err(|e| e.to_string())?;
    Ok((socket.into(), warning))
}

fn data_socket() -> Result<UdpSocket, String> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| e.to_string())?;
    socket.set_multicast_ttl_v4(1).map_err(|e| e.to_string())?;
    socket.set_nonblocking(true).map_err(|e| e.to_string())?;
    Ok(socket)
}

/// Lost share of `total` frames as a percentage, or `None` when nothing was played.
fn loss_percent(total: u64, lost: u64) -> Option<f32> {
    (total > 0).then(|| (lost as f64 * 100.0 / total as f64) as f32)
}

/// Shows a background problem in the window and tray, not only on stderr.
fn report(status: &Mutex<Status>, error: String) {
    eprintln!("{error}");
    status.lock().unwrap().error = Some(error);
}

fn idle_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

fn streaming_send_result(result: std::io::Result<usize>) -> Result<(), String> {
    match result {
        Ok(_) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::NetworkUnreachable
                    | std::io::ErrorKind::HostUnreachable
            ) || error.raw_os_error() == Some(105) =>
        {
            // Linux ENOBUFS indicates temporary send-buffer pressure.
            Ok(())
        }
        Err(error) => Err(error.to_string()),
    }
}

fn sender(
    key: String,
    discovery_address: Ipv4Addr,
    journal: &std::path::Path,
    stop: &AtomicBool,
    processes: &Processes,
    status: &Mutex<Status>,
) -> Result<(), String> {
    while !stop.load(Ordering::Acquire) {
        if !recover_sender_audio(journal, stop, processes, status) {
            return Ok(());
        }
        {
            let mut status = status.lock().unwrap();
            status.network_state = NetworkState::Searching;
            status.peers = 0;
            status.audio_loss_percent = None;
        }
        let result = Wire::new(&key).and_then(|mut wire| {
            sender_attempt(
                &mut wire,
                discovery_address,
                journal,
                stop,
                processes,
                status,
            )
        });
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        if !recover_sender_audio(journal, stop, processes, status) {
            return Ok(());
        }
        if let Err(error) = result {
            report(status, format!("Sender reconnecting after error: {error}"));
        }
        wait_or_stop(stop, Duration::from_secs(1));
    }
    Ok(())
}

fn recover_sender_audio(
    journal: &std::path::Path,
    stop: &AtomicBool,
    processes: &Processes,
    status: &Mutex<Status>,
) -> bool {
    processes.cleanup();
    loop {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        match audio::recover(journal) {
            Ok(()) => {
                let mut status = status.lock().unwrap();
                if status.recovery_required {
                    status.error = None;
                }
                status.recovery_required = false;
                return true;
            }
            Err(error) => {
                let mut status = status.lock().unwrap();
                status.recovery_required = true;
                status.network_state = NetworkState::Searching;
                status.peers = 0;
                status.error = Some(error);
                drop(status);
                wait_or_stop(stop, Duration::from_secs(1));
            }
        }
    }
}

fn sender_attempt(
    wire: &mut Wire,
    discovery_address: Ipv4Addr,
    journal: &std::path::Path,
    stop: &AtomicBool,
    processes: &Processes,
    status: &Mutex<Status>,
) -> Result<(), String> {
    let socket = loop {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        match data_socket() {
            Ok(socket) => break socket,
            Err(error) => {
                report(
                    status,
                    format!("Sender waiting for network socket: {error}"),
                );
                wait_or_stop(stop, Duration::from_secs(1));
            }
        }
    };
    let mut buffer = [0; MAX_PACKET + 1];
    let mut next_query = Instant::now();
    let mut query_interval = INITIAL_DISCOVERY_INTERVAL;
    let (address, host_id, last_ack) = loop {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        if Instant::now() >= next_query {
            socket
                .send_to(
                    &wire.seal(Kind::Discover, &[])?,
                    (discovery_address, protocol::PORT),
                )
                .map_err(|e| e.to_string())?;
            next_query = Instant::now() + query_interval;
            query_interval = discovery_backoff(query_interval);
        }
        match socket.recv_from(&mut buffer) {
            Ok((size, addr)) => {
                if let Some(packet) = wire.open(&buffer[..size])
                    && packet.kind == Kind::Advertise
                    && packet.payload == wire.id()
                {
                    break (addr, packet.stream, packet.sequence);
                }
            }
            Err(e) if idle_error(&e) => thread::sleep(TICK),
            Err(e) => return Err(e.to_string()),
        }
    };
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    let monitor = audio::route_sender(journal)?;
    let mut capture = processes.capture(&monitor)?;
    let mut encoder =
        Encoder::new(48_000, Channels::Stereo, Application::LowDelay).map_err(|e| e.to_string())?;
    encoder
        .set_bitrate(opus::Bitrate::Bits(128_000))
        .map_err(|e| e.to_string())?;
    let mut pcm = [0; PCM_SAMPLES];
    let mut encoded = [0; 1000];
    let mut frame = 0u64;
    let (capture_tx, capture_rx) = mpsc::sync_channel(CAPTURE_QUEUE);
    let captured = Arc::new(AtomicU64::new(0));
    let capture_dropped = Arc::new(AtomicU64::new(0));
    let (reader_captured, reader_dropped) = (captured.clone(), capture_dropped.clone());
    let capture_reader = thread::spawn(move || {
        loop {
            let mut raw = [0; PCM_SAMPLES * 2];
            if capture.read_exact(&mut raw).is_err() {
                break;
            }
            reader_captured.fetch_add(1, Ordering::Relaxed);
            match capture_tx.try_send(raw) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    reader_dropped.fetch_add(1, Ordering::Relaxed);
                }
                Err(TrySendError::Disconnected(_)) => break,
            }
        }
    });
    let mut quality_at = Instant::now() + QUALITY_WINDOW;
    let mut quality_base = (0, 0);
    let mut connection = HostConnection {
        address,
        stream: host_id,
        last_ack,
        last_seen: Instant::now(),
    };
    {
        let mut status = status.lock().unwrap();
        status.peers = 1;
        status.network_state = NetworkState::Connected;
        status.error = None;
    }
    next_query = Instant::now() + Duration::from_secs(1);
    let stream_result = (|| {
        while !stop.load(Ordering::Acquire) {
            processes.check()?;
            let raw = match capture_rx.recv_timeout(TICK) {
                Ok(raw) => Some(raw),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("Capture stopped.".to_owned());
                }
            };
            if Instant::now() >= next_query {
                streaming_send_result(
                    socket.send_to(&wire.seal(Kind::Discover, &[])?, connection.address),
                )?;
                next_query = Instant::now() + Duration::from_secs(1);
            }
            for _ in 0..16 {
                match socket.recv_from(&mut buffer) {
                    Ok((size, address)) => {
                        if let Some(packet) = wire.open(&buffer[..size])
                            && packet.kind == Kind::Advertise
                            && packet.payload == wire.id()
                            && connection.update(
                                address,
                                packet.stream,
                                packet.sequence,
                                Instant::now(),
                            )
                        {
                            status.lock().unwrap().network_state = NetworkState::Connected;
                        }
                    }
                    Err(e) if idle_error(&e) => break,
                    Err(e) => return Err(e.to_string()),
                }
            }
            match connection.network_state(Instant::now()) {
                Some(state) => status.lock().unwrap().network_state = state,
                None => return Ok(()),
            };
            if Instant::now() >= quality_at {
                let totals = (
                    captured.load(Ordering::Relaxed),
                    capture_dropped.load(Ordering::Relaxed),
                );
                status.lock().unwrap().audio_loss_percent =
                    loss_percent(totals.0 - quality_base.0, totals.1 - quality_base.1);
                quality_base = totals;
                quality_at = Instant::now() + QUALITY_WINDOW;
            }
            if let Some(raw) = raw {
                for (sample, bytes) in pcm.iter_mut().zip(raw.as_chunks::<2>().0) {
                    *sample = i16::from_le_bytes([bytes[0], bytes[1]]);
                }
                let length = encoder
                    .encode(&pcm, &mut encoded)
                    .map_err(|e| e.to_string())?;
                let mut payload = connection.stream.to_vec();
                payload.extend_from_slice(&frame.to_be_bytes());
                payload.extend_from_slice(&encoded[..length]);
                streaming_send_result(
                    socket.send_to(&wire.seal(Kind::Audio, &payload)?, connection.address),
                )?;
                frame = frame.checked_add(1).ok_or("Audio sequence exhausted.")?;
            }
        }
        Ok(())
    })();
    processes.cleanup();
    capture_reader
        .join()
        .map_err(|_| "Capture reader panicked.")?;
    if stop.load(Ordering::Acquire) {
        Ok(())
    } else {
        stream_result
    }
}

fn wait_or_stop(stop: &AtomicBool, duration: Duration) {
    let deadline = Instant::now() + duration;
    while !stop.load(Ordering::Acquire) && Instant::now() < deadline {
        thread::sleep(TICK.min(deadline.saturating_duration_since(Instant::now())));
    }
}

fn discovery_backoff(interval: Duration) -> Duration {
    interval.saturating_mul(2).min(MAX_DISCOVERY_INTERVAL)
}

struct HostConnection {
    address: SocketAddr,
    stream: [u8; 16],
    last_ack: u64,
    last_seen: Instant,
}

impl HostConnection {
    fn update(
        &mut self,
        address: SocketAddr,
        stream: [u8; 16],
        sequence: u64,
        now: Instant,
    ) -> bool {
        if address != self.address || (stream == self.stream && sequence <= self.last_ack) {
            return false;
        }
        self.stream = stream;
        self.last_ack = sequence;
        self.last_seen = now;
        true
    }

    fn network_state(&self, now: Instant) -> Option<NetworkState> {
        let elapsed = now.duration_since(self.last_seen);
        if elapsed <= TIMEOUT {
            Some(NetworkState::Connected)
        } else if elapsed <= HOST_LOSS_GRACE {
            Some(NetworkState::Reconnecting)
        } else {
            None
        }
    }
}

struct Peer {
    address: SocketAddr,
    replay: ReplayWindow,
    seen: Instant,
}

#[derive(Default)]
struct ReplayWindow {
    highest: u64,
    bits: u64,
}

impl ReplayWindow {
    fn accept(&mut self, sequence: u64) -> bool {
        if sequence > self.highest {
            let gap = sequence - self.highest;
            self.bits = if gap >= 64 { 1 } else { (self.bits << gap) | 1 };
            self.highest = sequence;
            true
        } else {
            let gap = self.highest - sequence;
            if gap >= 64 || self.bits & (1 << gap) != 0 {
                return false;
            }
            self.bits |= 1 << gap;
            true
        }
    }
}

impl Peer {
    fn accepts(&mut self, address: SocketAddr, sequence: u64, now: Instant) -> bool {
        if self.address != address {
            if now.duration_since(self.seen) < TIMEOUT {
                return false;
            }
            self.address = address;
            self.replay = ReplayWindow::default();
        }
        if !self.replay.accept(sequence) {
            return false;
        }
        self.seen = now;
        true
    }
}

struct Frame {
    stream: [u8; 16],
    sequence: u64,
    opus: Vec<u8>,
    received: Instant,
}

/// How often a listening Host re-checks which network it is on.
const NETWORK_CHECK: Duration = Duration::from_secs(3);
/// How long the network may be unidentifiable (router not resolved) before a listening
/// Host stops, rather than treating a brief ARP gap as a network change.
const NETWORK_UNKNOWN_GRACE: Duration = Duration::from_secs(10);
/// How often a paused Host checks whether it is now on a trusted network.
const UNTRUSTED_RECHECK: Duration = Duration::from_secs(2);

/// Stops a listening Host when its laptop moves to a different network.
struct NetworkGuard {
    expected: Option<String>,
    checked: Instant,
    unknown_since: Option<Instant>,
}

impl NetworkGuard {
    fn new(expected: Option<String>) -> Self {
        Self {
            expected,
            checked: Instant::now(),
            unknown_since: None,
        }
    }

    fn still_trusted(&mut self) -> bool {
        let Some(expected) = &self.expected else {
            return true;
        };
        if self.checked.elapsed() < NETWORK_CHECK {
            return true;
        }
        self.checked = Instant::now();
        match network::current() {
            Some(current) if &current.id == expected => {
                self.unknown_since = None;
                true
            }
            Some(_) => false,
            None => {
                let since = *self.unknown_since.get_or_insert_with(Instant::now);
                since.elapsed() < NETWORK_UNKNOWN_GRACE
            }
        }
    }
}

fn host(
    mut wire: Wire,
    trusted: Option<Vec<String>>,
    stop: &Arc<AtomicBool>,
    processes: &Processes,
    status: &Arc<Mutex<Status>>,
) -> Result<(), String> {
    while !stop.load(Ordering::Acquire) {
        // Listen only on a trusted network, unless the user allowed any network.
        let expected = match &trusted {
            None => None,
            Some(trusted) => {
                // Named, so a paused Host can say which network it's on; the name is
                // cached briefly and never affects the trust decision.
                let current = network::current_named();
                let allowed = current.as_ref().is_some_and(|n| trusted.contains(&n.id));
                {
                    let mut status = status.lock().unwrap();
                    status.network_state = if allowed {
                        NetworkState::Listening
                    } else {
                        NetworkState::Untrusted
                    };
                    status.network.clone_from(&current);
                    if !allowed {
                        status.peers = 0;
                    }
                }
                if !allowed {
                    processes.cleanup();
                    wait_or_stop(stop, UNTRUSTED_RECHECK);
                    continue;
                }
                current.map(|n| n.id)
            }
        };
        let socket = match data_socket() {
            Ok(socket) => socket,
            Err(error) => {
                processes.cleanup();
                report(status, format!("Host waiting for network socket: {error}"));
                wait_or_stop(stop, Duration::from_secs(1));
                continue;
            }
        };
        let discovery = match discovery_socket() {
            Ok((discovery, warning)) => {
                if let Some(warning) = &warning {
                    eprintln!("{warning}");
                }
                status.lock().unwrap().error = warning;
                discovery
            }
            Err(error) => {
                drop(socket);
                processes.cleanup();
                report(
                    status,
                    format!("Host waiting for discovery socket: {error}"),
                );
                wait_or_stop(stop, Duration::from_secs(1));
                continue;
            }
        };
        let result = host_attempt(
            socket,
            discovery,
            &mut wire,
            NetworkGuard::new(expected),
            stop,
            processes,
            status,
        );
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        processes.cleanup();
        status.lock().unwrap().peers = 0;
        if let Err(error) = result {
            report(status, format!("Host restarting after error: {error}"));
        }
        wait_or_stop(stop, Duration::from_secs(1));
    }
    Ok(())
}

fn host_attempt(
    socket: UdpSocket,
    discovery: UdpSocket,
    wire: &mut Wire,
    mut network_guard: NetworkGuard,
    stop: &Arc<AtomicBool>,
    processes: &Processes,
    status: &Arc<Mutex<Status>>,
) -> Result<(), String> {
    let (tx, rx) = mpsc::sync_channel(MIX_QUEUE);
    // The mixer has its own stop flag so a Host network restart does not end the session.
    let mixer_stop = Arc::new(AtomicBool::new(false));
    let thread_mixer_stop = mixer_stop.clone();
    let mixer_processes = processes.clone();
    let mixer_status = status.clone();
    let mixer = thread::spawn(move || {
        mix(
            rx,
            ProcessPlayback {
                processes: mixer_processes,
                stdin: None,
            },
            &thread_mixer_stop,
            &mixer_status,
        )
    });
    let result = receive(
        &socket,
        &discovery,
        wire,
        &mut network_guard,
        stop,
        processes,
        status,
        &tx,
        &mixer,
    );
    mixer_stop.store(true, Ordering::Release);
    drop(tx);
    processes.cleanup();
    let mix_result = mixer.join().map_err(|_| "Mixer worker panicked.")?;
    result.and(mix_result)
}

#[allow(clippy::too_many_arguments)]
fn receive(
    socket: &UdpSocket,
    discovery: &UdpSocket,
    wire: &mut Wire,
    network_guard: &mut NetworkGuard,
    stop: &AtomicBool,
    processes: &Processes,
    status: &Mutex<Status>,
    tx: &SyncSender<Frame>,
    mixer: &JoinHandle<Result<(), String>>,
) -> Result<(), String> {
    let mut peers: HashMap<[u8; 16], Peer> = HashMap::new();
    let mut buffer = [0; MAX_PACKET + 1];
    let mut reply_budget = 8;
    let mut refill = Instant::now();
    let mut last_packet = Instant::now();
    let mut last_audio = None;
    let mut output_idle = true;
    while !stop.load(Ordering::Acquire) {
        if mixer.is_finished() {
            return Err("Audio output stopped.".into());
        }
        peers.retain(|_, peer| peer.seen.elapsed() < TIMEOUT);
        if refill.elapsed() >= Duration::from_secs(1) {
            reply_budget = 8;
            refill = Instant::now();
        }
        let mut had_input = false;
        for source in [discovery, socket] {
            for _ in 0..16 {
                let (size, address) = match source.recv_from(&mut buffer) {
                    Ok(packet) => {
                        had_input = true;
                        packet
                    }
                    Err(e) if idle_error(&e) => break,
                    Err(e) => return Err(e.to_string()),
                };
                let Some(packet) = wire.open(&buffer[..size]) else {
                    continue;
                };
                last_packet = Instant::now();
                if packet.kind == Kind::Discover && packet.payload.is_empty() && reply_budget > 0 {
                    reply_budget -= 1;
                    // Reply from the socket the query arrived on, so the source port is
                    // the one the Sender addressed. A NAT or stateful firewall in front of
                    // the Sender only admits replies from that exact address and port;
                    // a reply from another port is dropped and the Sender never connects.
                    source
                        .send_to(&wire.seal(Kind::Advertise, &packet.stream)?, address)
                        .map_err(|e| e.to_string())?;
                } else if packet.kind == Kind::Audio
                    && packet.payload.len() > 24
                    && packet.payload[..16] == wire.id()
                {
                    if !peers.contains_key(&packet.stream) {
                        if peers.len() >= MAX_PEERS {
                            continue;
                        }
                        peers.insert(
                            packet.stream,
                            Peer {
                                address,
                                replay: ReplayWindow::default(),
                                seen: Instant::now(),
                            },
                        );
                    }
                    let peer = peers.get_mut(&packet.stream).unwrap();
                    if !peer.accepts(address, packet.sequence, Instant::now()) {
                        continue;
                    }
                    last_audio = Some(Instant::now());
                    output_idle = false;
                    let frame = Frame {
                        stream: packet.stream,
                        sequence: u64::from_be_bytes(packet.payload[16..24].try_into().unwrap()),
                        opus: packet.payload[24..].to_vec(),
                        received: Instant::now(),
                    };
                    match tx.try_send(frame) {
                        Ok(()) | Err(TrySendError::Full(_)) => {}
                        Err(TrySendError::Disconnected(_)) => return Err("Mixer stopped.".into()),
                    }
                }
            }
        }
        status.lock().unwrap().peers = peers.len();
        if last_audio.is_some_and(|seen: Instant| seen.elapsed() >= OUTPUT_IDLE) {
            last_audio = None;
            output_idle = true;
        }
        if output_idle {
            processes.stop_playback();
        }
        if last_packet.elapsed() >= NETWORK_IDLE_REBIND {
            return Ok(());
        }
        if !network_guard.still_trusted() {
            // Moved to another network: close the port and re-check trust.
            return Ok(());
        }
        if !had_input {
            thread::sleep(TICK);
        }
    }
    Ok(())
}

// Jitter buffer sizing, in 10 ms frames. Wi-Fi delivers packets unevenly (and, with
// power saving, in bursts about every 100 ms) and PipeWire consumes output in chunks,
// so the buffer must absorb far more than a couple of frames of variation.
const JITTER_START_FRAMES: usize = 6; // depth to (re)start playback at: 60 ms
const JITTER_MIN_FRAMES: usize = 4; // smallest start depth it adapts down to: 40 ms
const JITTER_MAX_FRAMES: usize = 30; // hard latency bound: 300 ms
const JITTER_GROW_FRAMES: usize = 2; // start depth added after each underrun
const JITTER_SPARE_FRAMES: usize = 2; // headroom kept above a window's lowest depth
const JITTER_WINDOW_POPS: u32 = 500; // low-water measurement window: 5 s
const JITTER_SHRINK_AFTER_POPS: u32 = 6000; // shrink start depth after 60 s without underrun
const JITTER_TRIM_EVERY_POPS: u32 = 4; // skip at most one frame per 40 ms when trimming

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct JitterStats {
    played: u64,
    concealed: u64,
    late: u64,
    dropped: u64,
    /// Silent frames while rebuffering after an underrun (not the initial fill).
    rebuffering: u64,
}

impl JitterStats {
    fn add(&mut self, other: Self) {
        self.played += other.played;
        self.concealed += other.concealed;
        self.late += other.late;
        self.dropped += other.dropped;
        self.rebuffering += other.rebuffering;
    }

    /// Audible gaps (concealed, skipped or silent while rebuffering) as a share of output.
    fn loss_percent(&self) -> Option<f32> {
        let lost = self.concealed + self.dropped + self.rebuffering;
        loss_percent(self.played + lost, lost)
    }
}

/// Adaptive jitter buffer for one Sender stream.
///
/// Playback (re)starts once `target` frames are buffered. A frame missing while later
/// frames are buffered is a loss and is concealed by Opus. Running out of frames is an
/// underrun: it conceals, then rebuffers with a larger `target`. Over each window the
/// lowest buffered depth is measured, and surplus above a small spare margin is trimmed
/// gradually, which removes excess latency and absorbs Sender/Host clock drift.
struct Jitter {
    frames: BTreeMap<u64, Vec<u8>>,
    next: Option<u64>,
    target: usize,
    low_water: usize,
    window: u32,
    trim: usize,
    stable: u32,
    stats: JitterStats,
}

impl Default for Jitter {
    fn default() -> Self {
        Self {
            frames: BTreeMap::new(),
            next: None,
            target: JITTER_START_FRAMES,
            low_water: usize::MAX,
            window: 0,
            trim: 0,
            stable: 0,
            stats: JitterStats::default(),
        }
    }
}

impl Jitter {
    /// Buffered audio in frames, counting gaps from the next frame to play.
    fn depth(&self) -> usize {
        let Some((&last, _)) = self.frames.last_key_value() else {
            return 0;
        };
        match self.next {
            Some(next) if last >= next => (last - next + 1) as usize,
            Some(_) => 0,
            None => {
                (last
                    - self
                        .frames
                        .first_key_value()
                        .map_or(last, |(first, _)| *first)
                    + 1) as usize
            }
        }
    }

    fn push(&mut self, sequence: u64, bytes: Vec<u8>) {
        if self.next.is_some_and(|next| sequence < next) {
            self.stats.late += 1;
            return;
        }
        self.frames.entry(sequence).or_insert(bytes);
        if self.depth() > JITTER_MAX_FRAMES {
            // Far too much buffered (a long stall or a burst after one): jump ahead and
            // keep only the newest `target` frames instead of letting latency grow.
            let last = *self.frames.last_key_value().unwrap().0;
            let keep_from = last + 1 - self.target as u64;
            while let Some((&first, _)) = self.frames.first_key_value() {
                if first >= keep_from {
                    break;
                }
                self.frames.pop_first();
                self.stats.dropped += 1;
            }
            if self.next.is_some() {
                self.next = Some(keep_from);
            }
        }
    }

    fn pop(&mut self) -> Option<Vec<u8>> {
        let mut next = match self.next {
            Some(next) => next,
            None => {
                if self.depth() < self.target {
                    if self.stats.played > 0 {
                        self.stats.rebuffering += 1;
                    }
                    return None; // Still buffering: silence, not concealment.
                }
                let first = *self.frames.first_key_value()?.0;
                self.low_water = usize::MAX;
                self.window = 0;
                self.trim = 0;
                first
            }
        };
        self.window += 1;
        if self.trim > 0
            && self.window.is_multiple_of(JITTER_TRIM_EVERY_POPS)
            && self.depth() > JITTER_SPARE_FRAMES
        {
            if self.frames.remove(&next).is_some() {
                self.stats.dropped += 1;
            }
            next += 1;
            self.trim -= 1;
        }
        self.next = Some(next);
        self.low_water = self.low_water.min(self.depth());
        if self.window >= JITTER_WINDOW_POPS {
            // Halve the surplus each window: quick enough to shed a spike's latency in
            // under a minute, slow enough to remember the network's recent worst case.
            self.trim = self.low_water.saturating_sub(JITTER_SPARE_FRAMES) / 2;
            self.low_water = usize::MAX;
            self.window = 0;
        }
        let frame = self.frames.remove(&next);
        self.next = Some(next + 1);
        if frame.is_some() {
            self.stats.played += 1;
            self.stable += 1;
            if self.stable >= JITTER_SHRINK_AFTER_POPS {
                self.target = (self.target - 1).max(JITTER_MIN_FRAMES);
                self.stable = 0;
            }
        } else {
            self.stats.concealed += 1;
            if self.frames.is_empty() {
                // Underrun: the network delivered later than the buffer allowed for.
                self.target = (self.target + JITTER_GROW_FRAMES).min(JITTER_MAX_FRAMES);
                self.next = None;
                self.stable = 0;
            }
        }
        frame
    }
}

struct Stream {
    decoder: Decoder,
    jitter: Jitter,
    seen: Instant,
}

trait Playback {
    fn start(&mut self) -> Result<(), String>;
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<()>;
    fn close(&mut self);
}

struct ProcessPlayback {
    processes: Processes,
    stdin: Option<std::process::ChildStdin>,
}

impl Playback for ProcessPlayback {
    fn start(&mut self) -> Result<(), String> {
        self.stdin = Some(self.processes.playback()?);
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.stdin.as_mut().unwrap().write_all(bytes)
    }

    fn close(&mut self) {
        self.processes.stop_playback();
        self.stdin = None;
    }
}

fn mix(
    rx: Receiver<Frame>,
    mut playback: impl Playback,
    stop: &AtomicBool,
    status: &Mutex<Status>,
) -> Result<(), String> {
    let mut streams: HashMap<[u8; 16], Stream> = HashMap::new();
    let mut playing = false;
    let mut retry_at = Instant::now();
    let mut retry_delay = OUTPUT_RETRY_MIN;
    let mut playing_since = Instant::now();
    let mut quality = JitterStats::default();
    let mut quality_at = Instant::now() + QUALITY_WINDOW;
    while !stop.load(Ordering::Acquire) {
        if Instant::now() >= quality_at {
            for stream in streams.values_mut() {
                quality.add(std::mem::take(&mut stream.jitter.stats));
            }
            let mut status = status.lock().unwrap();
            status.audio_loss_percent = quality.loss_percent();
            status.audio_buffer_ms = streams
                .values()
                .map(|stream| stream.jitter.depth() as u32 * 10)
                .max();
            drop(status);
            quality = JitterStats::default();
            quality_at = Instant::now() + QUALITY_WINDOW;
        }
        for _ in 0..MIX_QUEUE {
            let frame = if streams.is_empty() {
                match rx.recv_timeout(TICK) {
                    Ok(frame) => frame,
                    Err(mpsc::RecvTimeoutError::Timeout) => break,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                }
            } else if let Ok(frame) = rx.try_recv() {
                frame
            } else {
                break;
            };
            if frame.received.elapsed() >= OUTPUT_IDLE {
                // A stale frame means the mixer was blocked (for example while a Bluetooth
                // output resumes), not that the Sender went away: keep a known stream alive,
                // but never play stale audio or open output for a stream that only has
                // stale frames.
                if let Some(stream) = streams.get_mut(&frame.stream) {
                    stream.seen = Instant::now();
                }
                continue;
            }
            if !streams.contains_key(&frame.stream) {
                if streams.len() >= MAX_PEERS {
                    continue;
                }
                streams.insert(
                    frame.stream,
                    Stream {
                        decoder: Decoder::new(48_000, Channels::Stereo)
                            .map_err(|e| e.to_string())?,
                        jitter: Jitter::default(),
                        seen: Instant::now(),
                    },
                );
            }
            let stream = streams.get_mut(&frame.stream).unwrap();
            stream.jitter.push(frame.sequence, frame.opus);
            // Measure idleness from when the mixer drained the frame: time spent blocked
            // on a slow-starting output must not expire a live stream.
            stream.seen = Instant::now();
        }
        streams.retain(|_, stream| {
            let live = stream.seen.elapsed() < OUTPUT_IDLE;
            if !live {
                quality.add(stream.jitter.stats);
            }
            live
        });
        if streams.is_empty() {
            {
                let mut status = status.lock().unwrap();
                status.audio_buffer_ms = None;
                status.audio_loss_percent = None;
            }
            if playing {
                playback.close();
                playing = false;
            }
            status.lock().unwrap().output_waiting = false;
            retry_delay = OUTPUT_RETRY_MIN;
            retry_at = Instant::now();
            continue;
        }
        if !playing {
            if Instant::now() < retry_at {
                thread::sleep(TICK);
                continue;
            }
            if playback.start().is_err() {
                status.lock().unwrap().output_waiting = true;
                retry_at = Instant::now() + retry_delay;
                retry_delay = (retry_delay * 2).min(OUTPUT_RETRY_MAX);
                continue;
            }
            playing = true;
            playing_since = Instant::now();
        }
        let mut mixed = [0i32; PCM_SAMPLES];
        for stream in streams.values_mut() {
            let packet = stream.jitter.pop();
            let mut pcm = [0; PCM_SAMPLES];
            // A missing frame invokes Opus packet-loss concealment; malformed frames are silence.
            if stream
                .decoder
                .decode(packet.as_deref().unwrap_or(&[]), &mut pcm, false)
                .is_ok_and(|samples| samples == FRAME_SAMPLES)
            {
                for (sum, sample) in mixed.iter_mut().zip(pcm) {
                    *sum += i32::from(sample);
                }
            }
        }
        let mut bytes = [0; PCM_SAMPLES * 2];
        for (destination, sample) in bytes.as_chunks_mut::<2>().0.iter_mut().zip(mixed) {
            destination.copy_from_slice(
                &(sample.clamp(i16::MIN as i32, i16::MAX as i32) as i16).to_le_bytes(),
            );
        }
        if playback.write(&bytes).is_err() {
            playback.close();
            playing = false;
            status.lock().unwrap().output_waiting = true;
            retry_at = Instant::now() + retry_delay;
            retry_delay = (retry_delay * 2).min(OUTPUT_RETRY_MAX);
            for stream in streams.values_mut() {
                stream.jitter = Jitter::default();
            }
        } else {
            status.lock().unwrap().output_waiting = false;
            if playing_since.elapsed() >= OUTPUT_RETRY_MAX {
                retry_delay = OUTPUT_RETRY_MIN;
            }
        }
    }
    playback.close();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_window_accepts_reordering_but_never_duplicates() {
        let mut window = ReplayWindow::default();
        assert!(window.accept(100));
        assert!(window.accept(98));
        assert!(!window.accept(98));
        assert!(!window.accept(1));
        assert!(window.accept(101));
        assert!(!window.accept(100));
    }

    #[test]
    fn stale_peer_can_rebind_but_live_peer_cannot_change_address() {
        let now = Instant::now();
        let first = SocketAddr::from((Ipv4Addr::LOCALHOST, 1000));
        let rebound = SocketAddr::from((Ipv4Addr::LOCALHOST, 2000));
        let mut peer = Peer {
            address: first,
            replay: ReplayWindow::default(),
            seen: now,
        };
        assert!(peer.accepts(first, 100, now));
        assert!(!peer.accepts(rebound, 101, now + Duration::from_secs(1)));
        let reconnected = now + TIMEOUT + Duration::from_millis(1);
        assert!(peer.accepts(rebound, 1, reconnected));
        assert_eq!(peer.address, rebound);
        assert_eq!(peer.replay.highest, 1);
    }

    #[test]
    fn host_connection_reconnects_until_grace_expires() {
        let now = Instant::now();
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 1000));
        let mut connection = HostConnection {
            address,
            stream: [1; 16],
            last_ack: 10,
            last_seen: now,
        };
        assert!(!connection.update(address, [1; 16], 10, now + Duration::from_secs(1)));
        assert_eq!(
            connection.network_state(now + TIMEOUT),
            Some(NetworkState::Connected)
        );
        assert_eq!(
            connection.network_state(now + TIMEOUT + Duration::from_millis(1)),
            Some(NetworkState::Reconnecting)
        );
        assert_eq!(
            connection.network_state(now + HOST_LOSS_GRACE),
            Some(NetworkState::Reconnecting)
        );
        assert_eq!(
            connection.network_state(now + HOST_LOSS_GRACE + Duration::from_millis(1)),
            None
        );
        let ack = now + Duration::from_secs(10);
        assert!(connection.update(address, [1; 16], 11, ack));
        assert_eq!(connection.network_state(ack), Some(NetworkState::Connected));
        assert_eq!(
            connection.network_state(ack + HOST_LOSS_GRACE),
            Some(NetworkState::Reconnecting)
        );
    }

    #[test]
    fn host_connection_adopts_restart_only_from_same_address() {
        let now = Instant::now();
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 1000));
        let other = SocketAddr::from((Ipv4Addr::LOCALHOST, 2000));
        let mut connection = HostConnection {
            address,
            stream: [1; 16],
            last_ack: 10,
            last_seen: now,
        };
        assert!(!connection.update(other, [2; 16], 1, now + TIMEOUT));
        assert_eq!(connection.stream, [1; 16]);
        assert_eq!(connection.last_ack, 10);
        assert_eq!(connection.last_seen, now);
        assert!(connection.update(address, [2; 16], 1, now + TIMEOUT));
        assert_eq!(connection.stream, [2; 16]);
        assert_eq!(connection.last_ack, 1);
        assert_eq!(connection.last_seen, now + TIMEOUT);
        assert!(!connection.update(address, [2; 16], 1, now + TIMEOUT));
        assert_eq!(
            connection.network_state(now + TIMEOUT),
            Some(NetworkState::Connected)
        );
    }

    #[test]
    fn streaming_send_skips_transient_network_errors_only() {
        for errno in [11, 101, 105, 113] {
            assert!(streaming_send_result(Err(std::io::Error::from_raw_os_error(errno))).is_ok());
        }
        assert!(streaming_send_result(Ok(10)).is_ok());
        assert!(
            streaming_send_result(Err(std::io::Error::from(
                std::io::ErrorKind::PermissionDenied
            )))
            .is_err()
        );
    }

    #[test]
    fn network_state_is_serialized_for_desktop_status() {
        assert_eq!(
            serde_json::to_string(&NetworkState::Reconnecting).unwrap(),
            "\"reconnecting\""
        );
    }

    #[test]
    fn discovery_backoff_doubles_and_stays_bounded() {
        let next = discovery_backoff(INITIAL_DISCOVERY_INTERVAL);
        assert_eq!(next, Duration::from_millis(800));
        assert_eq!(
            discovery_backoff(Duration::from_secs(4)),
            MAX_DISCOVERY_INTERVAL
        );
        assert_eq!(
            discovery_backoff(MAX_DISCOVERY_INTERVAL),
            MAX_DISCOVERY_INTERVAL
        );
    }

    #[test]
    fn jitter_buffers_reorders_and_conceals_loss() {
        let mut jitter = Jitter::default();
        // Out of order arrival; playback waits for the start depth.
        for sequence in [1, 0, 3, 2, 4] {
            jitter.push(sequence, vec![sequence as u8]);
            assert!(
                jitter.pop().is_none(),
                "must not start before {JITTER_START_FRAMES} frames"
            );
        }
        jitter.push(5, vec![5]);
        jitter.push(7, vec![7]); // 6 is lost
        for expected in 0..6 {
            assert_eq!(jitter.pop(), Some(vec![expected]));
        }
        assert_eq!(jitter.pop(), None, "lost frame is concealed");
        assert_eq!(
            jitter.pop(),
            Some(vec![7]),
            "a single loss does not rebuffer"
        );
        jitter.push(6, vec![99]); // Arrives after its slot: never replayed.
        assert_eq!(
            jitter.stats,
            JitterStats {
                played: 7,
                concealed: 1,
                late: 1,
                ..JitterStats::default()
            }
        );
    }

    #[test]
    fn jitter_underrun_rebuffers_deeper_and_keeps_late_audio() {
        let mut jitter = Jitter::default();
        for sequence in 0..JITTER_START_FRAMES as u64 {
            jitter.push(sequence, vec![sequence as u8]);
        }
        for _ in 0..JITTER_START_FRAMES {
            assert!(jitter.pop().is_some());
        }
        assert!(jitter.pop().is_none(), "ran dry: underrun");
        assert_eq!(jitter.target, JITTER_START_FRAMES + JITTER_GROW_FRAMES);
        // The late frames arrive after all: they are played, not discarded.
        let resume = JITTER_START_FRAMES as u64;
        for sequence in resume..resume + jitter.target as u64 {
            assert!(jitter.pop().is_none(), "rebuffering");
            jitter.push(sequence, vec![sequence as u8]);
        }
        assert_eq!(jitter.pop(), Some(vec![resume as u8]));
        assert_eq!(jitter.stats.late, 0);
        assert!(jitter.stats.rebuffering > 0);
    }

    #[test]
    fn jitter_bounds_latency_after_a_burst() {
        let mut jitter = Jitter::default();
        for sequence in 0..200 {
            jitter.push(sequence, vec![0]);
        }
        assert!(jitter.depth() <= JITTER_MAX_FRAMES);
        assert!(jitter.stats.dropped > 0);
        // Playback starts from recent audio, not from the start of the burst.
        assert!(jitter.pop().is_some());
        assert!(jitter.next.unwrap() > 200 - JITTER_MAX_FRAMES as u64);
    }

    /// Network and device conditions for a virtual-time jitter buffer simulation.
    #[derive(Clone, Copy)]
    struct Conditions {
        seconds: u64,
        /// Uniform extra delay per packet, ms.
        jitter_ms: u64,
        /// Wi-Fi power save: packets are delivered at the next beacon (ms), 0 = off.
        beacon_ms: u64,
        /// A delivery stall of `stall_ms` every `stall_every_ms`, 0 = none.
        stall_ms: u64,
        stall_every_ms: u64,
        /// Packet loss, per mille.
        loss_per_mille: u64,
        /// Capture and output are delivered/consumed in chunks of this many frames.
        capture_chunk: u64,
        output_chunk: u64,
        /// Sender clock runs fast by this many ppm.
        drift_ppm: u64,
    }

    const WIFI: Conditions = Conditions {
        seconds: 120,
        jitter_ms: 30,
        beacon_ms: 0,
        stall_ms: 0,
        stall_every_ms: 0,
        loss_per_mille: 2,
        capture_chunk: 2,
        output_chunk: 2,
        drift_ppm: 0,
    };

    struct Outcome {
        lost_percent: f64,
        mean_latency_ms: f64,
        final_latency_ms: f64,
    }

    /// Runs the Sender -> network -> jitter buffer -> output pipeline in virtual time.
    fn simulate(conditions: Conditions, jitter: &mut Jitter) -> Outcome {
        let mut rng = 0x9E37_79B9_7F4A_7C15_u64;
        let mut random = move |below: u64| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            if below == 0 { 0 } else { rng % below }
        };
        let total_ms = conditions.seconds * 1000;
        // Arrival time, sequence and capture time (ms) of each frame.
        let mut arrivals: Vec<(u64, u64, u64)> = Vec::new();
        let mut sequence = 0u64;
        loop {
            let produced = (sequence + 1) * 10 * 1_000_000 / (1_000_000 + conditions.drift_ppm);
            let chunk = conditions.capture_chunk;
            let sent = produced.div_ceil(chunk * 10) * chunk * 10;
            if sent >= total_ms {
                break;
            }
            if random(1000) >= conditions.loss_per_mille {
                let mut arrival = sent + 2 + random(conditions.jitter_ms + 1);
                if conditions.stall_every_ms > 0
                    && arrival % conditions.stall_every_ms < conditions.stall_ms
                {
                    arrival += conditions.stall_ms - arrival % conditions.stall_every_ms;
                }
                if conditions.beacon_ms > 0 {
                    arrival = arrival.div_ceil(conditions.beacon_ms) * conditions.beacon_ms;
                }
                arrivals.push((arrival, sequence, produced));
            }
            sequence += 1;
        }
        arrivals.sort();
        let (mut next_arrival, mut started, mut pops, mut gaps) = (0, false, 0u64, 0u64);
        let (mut latency_sum, mut latency_count, mut final_latency) = (0u64, 0u64, 0u64);
        for now in 0..total_ms {
            while next_arrival < arrivals.len() && arrivals[next_arrival].0 <= now {
                let (_, sequence, produced) = arrivals[next_arrival];
                jitter.push(sequence, produced.to_le_bytes().to_vec());
                next_arrival += 1;
            }
            if now % (conditions.output_chunk * 10) != 0 {
                continue;
            }
            for _ in 0..conditions.output_chunk {
                let frame = jitter.pop();
                if let Some(frame) = &frame {
                    started = true;
                    let produced = u64::from_le_bytes(frame[..8].try_into().unwrap());
                    final_latency = now.saturating_sub(produced);
                    if now > 2000 {
                        latency_sum += final_latency;
                        latency_count += 1;
                    }
                }
                if started && now > 2000 {
                    pops += 1;
                    gaps += u64::from(frame.is_none());
                }
            }
        }
        Outcome {
            lost_percent: gaps as f64 * 100.0 / pops.max(1) as f64,
            mean_latency_ms: latency_sum as f64 / latency_count.max(1) as f64,
            final_latency_ms: final_latency as f64,
        }
    }

    fn report(name: &str, outcome: &Outcome) {
        eprintln!(
            "{name:>22}: {:5.2}% lost, mean latency {:5.1} ms, final {:5.1} ms",
            outcome.lost_percent, outcome.mean_latency_ms, outcome.final_latency_ms
        );
    }

    #[test]
    fn jitter_keeps_wifi_audio_continuous() {
        let scenarios = [
            (
                "wired, steady",
                Conditions {
                    jitter_ms: 3,
                    loss_per_mille: 0,
                    capture_chunk: 1,
                    output_chunk: 1,
                    ..WIFI
                },
                0.1,
                80.0,
            ),
            ("wi-fi", WIFI, 1.0, 120.0),
            (
                "wi-fi power save",
                Conditions {
                    jitter_ms: 10,
                    beacon_ms: 102,
                    capture_chunk: 4,
                    output_chunk: 4,
                    ..WIFI
                },
                1.0,
                200.0,
            ),
            (
                "wi-fi 150 ms stalls",
                Conditions {
                    jitter_ms: 20,
                    stall_ms: 150,
                    stall_every_ms: 5000,
                    ..WIFI
                },
                2.0,
                250.0,
            ),
            (
                "clock drift 200 ppm",
                Conditions {
                    jitter_ms: 10,
                    drift_ppm: 200,
                    seconds: 600,
                    ..WIFI
                },
                1.0,
                120.0,
            ),
        ];
        for (name, conditions, max_lost, max_latency) in scenarios {
            let outcome = simulate(conditions, &mut Jitter::default());
            report(name, &outcome);
            assert!(
                outcome.lost_percent <= max_lost,
                "{name}: too much audio lost"
            );
            assert!(
                outcome.mean_latency_ms <= max_latency,
                "{name}: latency too high"
            );
            assert!(
                outcome.final_latency_ms <= max_latency * 1.5,
                "{name}: latency grew"
            );
        }
    }

    #[test]
    fn mixer_plays_jittery_wifi_stream_without_gaps_in_real_time() {
        // Output consumes in 40 ms chunks at exactly real time, like a PipeWire sink.
        struct Output {
            started: Option<Instant>,
            written: u32,
        }
        impl Playback for Output {
            fn start(&mut self) -> Result<(), String> {
                Ok(())
            }
            fn write(&mut self, _: &[u8]) -> std::io::Result<()> {
                let started = *self.started.get_or_insert_with(Instant::now);
                self.written += 1;
                if self.written.is_multiple_of(4) {
                    let due = started + TICK * self.written;
                    thread::sleep(due.saturating_duration_since(Instant::now()));
                }
                Ok(())
            }
            fn close(&mut self) {}
        }
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(Status::default()));
        let (tx, rx) = mpsc::sync_channel(MIX_QUEUE);
        let (mixer_stop, mixer_status) = (stop.clone(), status.clone());
        let mixer = thread::spawn(move || {
            mix(
                rx,
                Output {
                    started: None,
                    written: 0,
                },
                &mixer_stop,
                &mixer_status,
            )
        });
        let mut encoder = Encoder::new(48_000, Channels::Stereo, Application::LowDelay).unwrap();
        let mut encoded = [0; 1000];
        let size = encoder.encode(&[1000; PCM_SAMPLES], &mut encoded).unwrap();
        // Captured in 20 ms chunks, each packet delayed 0-40 ms by "Wi-Fi".
        let mut due: Vec<(Duration, u64)> = (0..550u64)
            .map(|sequence| {
                let captured = TICK * (sequence as u32 / 2 * 2 + 2);
                let jitter = Duration::from_millis(sequence * 7919 % 41);
                (captured + jitter, sequence)
            })
            .collect();
        due.sort();
        let started = Instant::now();
        for (at, sequence) in due {
            thread::sleep((started + at).saturating_duration_since(Instant::now()));
            tx.send(Frame {
                stream: [7; 16],
                sequence,
                opus: encoded[..size].to_vec(),
                received: Instant::now(),
            })
            .unwrap();
        }
        let quality = status.lock().unwrap().clone();
        stop.store(true, Ordering::Release);
        drop(tx);
        mixer.join().unwrap().unwrap();
        let lost = quality
            .audio_loss_percent
            .expect("quality reported after 5 s");
        assert!(lost < 1.0, "{lost}% of audio lost");
        let buffer = quality.audio_buffer_ms.unwrap();
        assert!((10..=150).contains(&buffer), "buffer {buffer} ms");
    }

    #[test]
    fn opus_ten_millisecond_frames_roundtrip() {
        let mut encoder = Encoder::new(48_000, Channels::Stereo, Application::LowDelay).unwrap();
        let mut decoder = Decoder::new(48_000, Channels::Stereo).unwrap();
        let mut encoded = [0; 1000];
        let len = encoder.encode(&[0; PCM_SAMPLES], &mut encoded).unwrap();
        let mut pcm = [0; PCM_SAMPLES];
        assert_eq!(
            decoder.decode(&encoded[..len], &mut pcm, false).unwrap(),
            FRAME_SAMPLES
        );
    }

    #[test]
    fn mixer_sums_independent_streams_without_sample_overflow() {
        struct Output<'a> {
            bytes: Vec<u8>,
            frames: usize,
            stop: &'a AtomicBool,
        }
        impl Playback for &mut Output<'_> {
            fn start(&mut self) -> Result<(), String> {
                Ok(())
            }
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
                self.bytes.extend_from_slice(bytes);
                self.frames += 1;
                if self.frames == 5 {
                    self.stop.store(true, Ordering::Release);
                }
                Ok(())
            }
            fn close(&mut self) {}
        }
        let mut encoder = Encoder::new(48_000, Channels::Stereo, Application::LowDelay).unwrap();
        let mut encoded = [0; 1000];
        let mut packets = Vec::new();
        // Enough frames for the jitter buffer to start playback.
        for frame in 0..JITTER_START_FRAMES + 2 {
            let pcm: Vec<i16> = (0..PCM_SAMPLES)
                .map(|i| {
                    let phase = ((frame * FRAME_SAMPLES + i / 2) as f32) * 0.06545;
                    (phase.sin() * 25_000.0) as i16
                })
                .collect();
            let size = encoder.encode(&pcm, &mut encoded).unwrap();
            packets.push(encoded[..size].to_vec());
        }
        let render = |peers: u8| {
            let stop = AtomicBool::new(false);
            let (tx, rx) = mpsc::sync_channel(32);
            for peer in 0..peers {
                for (sequence, opus) in packets.iter().enumerate() {
                    tx.send(Frame {
                        stream: [peer; 16],
                        sequence: sequence as u64,
                        opus: opus.clone(),
                        received: Instant::now(),
                    })
                    .unwrap();
                }
            }
            let mut output = Output {
                bytes: Vec::new(),
                frames: 0,
                stop: &stop,
            };
            mix(rx, &mut output, &stop, &Mutex::new(Status::default())).unwrap();
            output
                .bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|sample| i16::from_le_bytes(*sample))
                .collect::<Vec<_>>()
        };
        let single = render(1);
        let doubled = render(2);
        assert!(single.iter().any(|sample| sample.unsigned_abs() > 1000));
        for (one, two) in single.iter().zip(doubled) {
            assert_eq!(two, one.saturating_add(*one));
        }
    }

    #[test]
    fn mixer_retries_output_and_closes_it_when_frames_stop() {
        use std::sync::atomic::AtomicUsize;
        #[derive(Default)]
        struct Counts {
            starts: AtomicUsize,
            writes: AtomicUsize,
            closes: AtomicUsize,
        }
        struct Output(Arc<Counts>);
        impl Playback for Output {
            fn start(&mut self) -> Result<(), String> {
                if self.0.starts.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Err("unavailable".into());
                }
                Ok(())
            }
            fn write(&mut self, _: &[u8]) -> std::io::Result<()> {
                self.0.writes.fetch_add(1, Ordering::SeqCst);
                thread::sleep(TICK);
                Ok(())
            }
            fn close(&mut self) {
                self.0.closes.fetch_add(1, Ordering::SeqCst);
            }
        }
        let counts = Arc::new(Counts::default());
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(Status::default()));
        let (tx, rx) = mpsc::sync_channel(MIX_QUEUE);
        let worker_counts = counts.clone();
        let worker_stop = stop.clone();
        let worker_status = status.clone();
        let worker = thread::spawn(move || {
            mix(rx, Output(worker_counts), &worker_stop, &worker_status).unwrap()
        });
        tx.send(Frame {
            stream: [1; 16],
            sequence: 0,
            opus: vec![0],
            received: Instant::now() - OUTPUT_IDLE,
        })
        .unwrap();
        thread::sleep(Duration::from_millis(50));
        assert_eq!(counts.starts.load(Ordering::SeqCst), 0);
        let mut encoder = Encoder::new(48_000, Channels::Stereo, Application::LowDelay).unwrap();
        let mut encoded = [0; 1000];
        let size = encoder.encode(&[0; PCM_SAMPLES], &mut encoded).unwrap();
        let sending = Arc::new(AtomicBool::new(true));
        let sender_sending = sending.clone();
        let sender = thread::spawn(move || {
            let mut sequence = 0;
            while sender_sending.load(Ordering::Acquire) {
                let _ = tx.try_send(Frame {
                    stream: [1; 16],
                    sequence,
                    opus: encoded[..size].to_vec(),
                    received: Instant::now(),
                });
                sequence += 1;
                thread::sleep(TICK);
            }
            // Keep the channel open while testing idle playback shutdown.
            thread::sleep(OUTPUT_IDLE * 2);
        });
        wait_until(|| status.lock().unwrap().output_waiting);
        wait_until(|| {
            counts.writes.load(Ordering::SeqCst) > 0 && !status.lock().unwrap().output_waiting
        });
        assert!(counts.starts.load(Ordering::SeqCst) >= 2);
        sending.store(false, Ordering::Release);
        wait_until(|| counts.closes.load(Ordering::SeqCst) > 0);
        stop.store(true, Ordering::Release);
        sender.join().unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn slow_starting_output_does_not_restart_a_live_stream() {
        use std::sync::atomic::AtomicUsize;
        #[derive(Default)]
        struct Counts {
            starts: AtomicUsize,
            writes: AtomicUsize,
            closes: AtomicUsize,
        }
        // Like a Bluetooth sink resuming from suspend: the first write blocks well past
        // OUTPUT_IDLE, then the device consumes in real time.
        struct Output(Arc<Counts>);
        impl Playback for Output {
            fn start(&mut self) -> Result<(), String> {
                self.0.starts.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn write(&mut self, _: &[u8]) -> std::io::Result<()> {
                let first = self.0.writes.fetch_add(1, Ordering::SeqCst) == 0;
                thread::sleep(if first { OUTPUT_IDLE * 3 } else { TICK });
                Ok(())
            }
            fn close(&mut self) {
                self.0.closes.fetch_add(1, Ordering::SeqCst);
            }
        }
        let counts = Arc::new(Counts::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::sync_channel(MIX_QUEUE);
        let (worker_counts, worker_stop) = (counts.clone(), stop.clone());
        let worker = thread::spawn(move || {
            mix(
                rx,
                Output(worker_counts),
                &worker_stop,
                &Mutex::new(Status::default()),
            )
            .unwrap()
        });
        let mut encoder = Encoder::new(48_000, Channels::Stereo, Application::LowDelay).unwrap();
        let mut encoded = [0; 1000];
        let size = encoder.encode(&[0; PCM_SAMPLES], &mut encoded).unwrap();
        let started = Instant::now();
        let mut sequence = 0;
        // A Sender that keeps streaming in real time, like the receive thread does.
        while started.elapsed() < OUTPUT_IDLE * 6 {
            let _ = tx.try_send(Frame {
                stream: [1; 16],
                sequence,
                opus: encoded[..size].to_vec(),
                received: Instant::now(),
            });
            sequence += 1;
            thread::sleep(TICK);
        }
        stop.store(true, Ordering::Release);
        worker.join().unwrap();
        assert_eq!(
            counts.starts.load(Ordering::SeqCst),
            1,
            "output was restarted"
        );
        assert!(
            counts.writes.load(Ordering::SeqCst) > 10,
            "output never resumed"
        );
        // The single close is the shutdown at stop.
        assert_eq!(counts.closes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn off_has_no_session_and_invalid_key_does_not_activate() {
        let path = std::env::temp_dir().join(format!(
            "audio-sync-test-{:?}",
            protocol::random_id().unwrap()
        ));
        let mut controller = Controller::new(path).unwrap();
        assert!(!controller.status().active);
        assert!(controller.session.is_none());
        assert!(
            controller
                .start(Config {
                    role: Role::Host,
                    key: "invalid".into(),
                    host: None,
                    trusted_networks: None,
                })
                .is_err()
        );
        assert!(!controller.status().active);
        controller.stop().unwrap();
        controller.stop().unwrap();
    }

    /// Serialises unit tests that start a Host, which binds the fixed discovery port.
    static HOST_PORT: Mutex<()> = Mutex::new(());

    fn temp_journal() -> PathBuf {
        std::env::temp_dir().join(format!(
            "audio-sync-test-{:?}",
            protocol::random_id().unwrap()
        ))
    }

    /// Whether nothing holds the Host's discovery port. The probe does not set
    /// SO_REUSEADDR, so it cannot bind while a Host is listening.
    fn host_port_is_free() -> bool {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
        socket
            .bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, protocol::PORT)).into())
            .is_ok()
    }

    fn host_config(trusted_networks: Option<Vec<String>>) -> Config {
        Config {
            role: Role::Host,
            key: protocol::new_key().unwrap(),
            host: None,
            trusted_networks,
        }
    }

    #[test]
    fn host_on_untrusted_network_pauses_without_opening_its_port() {
        let _port = HOST_PORT.lock().unwrap_or_else(|e| e.into_inner());
        let mut controller = Controller::new(temp_journal()).unwrap();
        // No trusted networks, or only some other router: either way, not this network.
        for trusted in [vec![], vec!["02:00:00:00:00:01".to_string()]] {
            controller.start(host_config(Some(trusted))).unwrap();
            wait_until(|| controller.status().network_state == NetworkState::Untrusted);
            thread::sleep(UNTRUSTED_RECHECK + Duration::from_millis(200));
            let status = controller.status();
            assert!(status.active, "paused, not OFF");
            assert_eq!(status.network_state, NetworkState::Untrusted);
            assert!(
                host_port_is_free(),
                "an untrusted Host must not open its port"
            );
            controller.stop().unwrap();
        }
    }

    #[test]
    fn host_on_trusted_network_listens_and_reports_the_network() {
        let _port = HOST_PORT.lock().unwrap_or_else(|e| e.into_inner());
        let here = network::current().or_else(|| {
            thread::sleep(Duration::from_millis(300));
            network::current()
        });
        let Some(here) = here else {
            eprintln!("skipped: this machine has no identifiable router");
            return;
        };
        let mut controller = Controller::new(temp_journal()).unwrap();
        controller
            .start(host_config(Some(vec![here.id.clone()])))
            .unwrap();
        wait_until(|| !host_port_is_free());
        let status = controller.status();
        assert_eq!(status.network_state, NetworkState::Listening);
        // Compare the router, not the label: the Host's label may include a Wi-Fi or
        // connection name where NetworkManager is available.
        assert_eq!(status.network.map(|n| n.id), Some(here.id));
        controller.stop().unwrap();
        assert!(host_port_is_free(), "OFF closes the port");
    }

    #[test]
    fn start_defers_audio_and_socket_validation_to_worker() {
        let _port = HOST_PORT.lock().unwrap_or_else(|e| e.into_inner());
        let path = std::env::temp_dir().join(format!(
            "audio-sync-test-{:?}",
            protocol::random_id().unwrap()
        ));
        let mut controller = Controller::new(path).unwrap();
        controller
            .start(Config {
                role: Role::Sender,
                key: protocol::new_key().unwrap(),
                host: Some(Ipv4Addr::LOCALHOST),
                trusted_networks: None,
            })
            .unwrap();
        assert_eq!(controller.status().network_state, NetworkState::Searching);
        assert!(controller.status().active);
        controller.stop().unwrap();
        assert_eq!(controller.status().network_state, NetworkState::Idle);

        controller
            .start(Config {
                role: Role::Host,
                key: protocol::new_key().unwrap(),
                host: None,
                trusted_networks: None,
            })
            .unwrap();
        assert_eq!(controller.status().network_state, NetworkState::Listening);
        controller.stop().unwrap();
    }

    fn wait_until(mut condition: impl FnMut() -> bool) {
        wait_until_for(Duration::from_secs(5), &mut condition);
    }

    fn wait_until_for(duration: Duration, mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + duration;
        while !condition() {
            assert!(
                Instant::now() < deadline,
                "Timed out waiting for audio session"
            );
            thread::sleep(TICK);
        }
    }

    #[test]
    #[ignore = "requires a running PulseAudio server and LAN multicast"]
    fn host_discovers_receives_multiple_senders_and_releases_sockets() {
        let original = audio::default_sink().unwrap();
        let journal = audio::journal_path()
            .unwrap()
            .with_file_name("test-host.json");
        let mut controller = Controller::new(journal).unwrap();
        let key = protocol::new_key().unwrap();
        controller
            .start(Config {
                role: Role::Host,
                key: key.clone(),
                host: None,
                trusted_networks: None,
            })
            .unwrap();
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let mut remote = Wire::new(&key).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let mut buffer = [0; MAX_PACKET];
        let mut advertisement = None;
        let mut host = None;
        wait_until(|| {
            socket
                .send_to(
                    &remote.seal(Kind::Discover, &[]).unwrap(),
                    (Ipv4Addr::LOCALHOST, protocol::PORT),
                )
                .unwrap();
            if let Ok((size, address)) = socket.recv_from(&mut buffer)
                && let Some(packet) = remote.open(&buffer[..size])
                && packet.kind == Kind::Advertise
            {
                advertisement = Some(packet);
                host = Some(address);
            }
            advertisement.is_some()
        });
        let advertisement = advertisement.unwrap();
        let host = host.unwrap();
        assert_eq!(advertisement.payload, remote.id());
        assert_eq!(
            host.port(),
            protocol::PORT,
            "Advertise must come from the port the Sender queried, or NAT drops it"
        );
        let mut encoder = Encoder::new(48_000, Channels::Stereo, Application::LowDelay).unwrap();
        let mut encoded = [0; 1000];
        let size = encoder.encode(&[1000; PCM_SAMPLES], &mut encoded).unwrap();
        let mut second_remote = Wire::new(&key).unwrap();
        for sequence in 0u64..10 {
            let mut payload = advertisement.stream.to_vec();
            payload.extend_from_slice(&sequence.to_be_bytes());
            payload.extend_from_slice(&encoded[..size]);
            for remote in [&mut remote, &mut second_remote] {
                socket
                    .send_to(&remote.seal(Kind::Audio, &payload).unwrap(), host)
                    .unwrap();
            }
            thread::sleep(TICK);
        }
        wait_until(|| controller.status().peers == 2);
        assert_eq!(audio::default_sink().unwrap(), original);
        thread::sleep(TIMEOUT + Duration::from_millis(100));
        let reconnect = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let mut payload = advertisement.stream.to_vec();
        payload.extend_from_slice(&10u64.to_be_bytes());
        payload.extend_from_slice(&encoded[..size]);
        reconnect
            .send_to(&remote.seal(Kind::Audio, &payload).unwrap(), host)
            .unwrap();
        wait_until(|| controller.status().peers == 1);
        controller.stop().unwrap();
        assert!(controller.session.is_none());
        assert!(!controller.status().active);
        let exclusive = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, protocol::PORT));
        assert!(
            exclusive.is_ok(),
            "OFF must release the multicast discovery socket"
        );
    }

    #[test]
    #[ignore = "requires a disposable PulseAudio server and LAN multicast"]
    fn host_recovers_after_output_is_removed_and_readded() {
        use std::process::{Command, Stdio};
        fn pactl(args: &[&str]) -> String {
            let output = Command::new("pactl").args(args).output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        }
        fn playback_on(sink: &str) -> bool {
            let sinks: Vec<serde_json::Value> =
                serde_json::from_str(&pactl(&["--format=json", "list", "sinks"])).unwrap();
            let Some(index) = sinks
                .iter()
                .find(|item| item["name"] == sink)
                .map(|item| &item["index"])
            else {
                return false;
            };
            let inputs: Vec<serde_json::Value> =
                serde_json::from_str(&pactl(&["--format=json", "list", "sink-inputs"])).unwrap();
            inputs.iter().any(|item| {
                item["sink"] == *index && item["properties"]["application.name"] == "AudioSync"
            })
        }
        let original = audio::default_sink().unwrap();
        let name = "audio_sync_reconnect_test";
        let load = || {
            pactl(&[
                "load-module",
                "module-null-sink",
                &format!("sink_name={name}"),
                "rate=48000",
            ])
        };
        let mut module = load();
        pactl(&["set-default-sink", name]);
        let journal = audio::journal_path()
            .unwrap()
            .with_file_name("test-reconnect.json");
        let mut controller = Controller::new(journal).unwrap();
        let key = protocol::new_key().unwrap();
        controller
            .start(Config {
                role: Role::Host,
                key: key.clone(),
                host: None,
                trusted_networks: None,
            })
            .unwrap();
        thread::sleep(OUTPUT_IDLE * 2);
        assert!(
            !playback_on(name),
            "idle Host must not create a playback stream"
        );
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut remote = Wire::new(&key).unwrap();
        socket
            .send_to(
                &remote.seal(Kind::Discover, &[]).unwrap(),
                (Ipv4Addr::LOCALHOST, protocol::PORT),
            )
            .unwrap();
        let mut buffer = [0; MAX_PACKET];
        let (size, host) = socket.recv_from(&mut buffer).unwrap();
        let host_id = remote.open(&buffer[..size]).unwrap().stream;
        let sending = Arc::new(AtomicBool::new(true));
        let sender_sending = sending.clone();
        let sender = thread::spawn(move || {
            let mut encoder =
                Encoder::new(48_000, Channels::Stereo, Application::LowDelay).unwrap();
            let mut encoded = [0; 1000];
            let mut sequence = 0u64;
            while sender_sending.load(Ordering::Acquire) {
                let size = encoder.encode(&[4000; PCM_SAMPLES], &mut encoded).unwrap();
                let mut payload = host_id.to_vec();
                payload.extend_from_slice(&sequence.to_be_bytes());
                payload.extend_from_slice(&encoded[..size]);
                socket
                    .send_to(&remote.seal(Kind::Audio, &payload).unwrap(), host)
                    .unwrap();
                sequence += 1;
                thread::sleep(TICK);
            }
        });
        wait_until(|| controller.status().peers == 1 && playback_on(name));
        pactl(&["unload-module", &module]);
        controller
            .session
            .as_ref()
            .unwrap()
            .processes
            .stop_playback();
        wait_until(|| controller.status().output_waiting);
        assert!(controller.status().active);
        assert_eq!(controller.status().peers, 1);
        module = load();
        pactl(&["set-default-sink", name]);
        wait_until(|| !controller.status().output_waiting && playback_on(name));
        let mut recorder = Command::new("parec")
            .args([
                "--raw",
                "--format=s16le",
                "--rate=48000",
                "--channels=2",
                "--latency-msec=10",
                &format!("--device={name}.monitor"),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut samples = [0; PCM_SAMPLES * 20];
        recorder
            .stdout
            .take()
            .unwrap()
            .read_exact(&mut samples)
            .unwrap();
        recorder.kill().unwrap();
        recorder.wait().unwrap();
        assert!(
            samples.iter().any(|byte| *byte != 0),
            "playback should resume with audio"
        );
        sending.store(false, Ordering::Release);
        sender.join().unwrap();
        wait_until(|| !playback_on(name));
        assert!(controller.status().active);
        controller.stop().unwrap();
        pactl(&["set-default-sink", &original]);
        pactl(&["unload-module", &module]);
    }

    #[test]
    #[ignore = "requires a running PulseAudio server and LAN multicast"]
    fn sender_reconnects_and_recovers_automatically_when_host_disappears() {
        let original = audio::default_sink().unwrap();
        let journal = audio::journal_path()
            .unwrap()
            .with_file_name("test-sender.json");
        let mut controller = Controller::new(journal.clone()).unwrap();
        let key = protocol::new_key().unwrap();
        let (discovery, _) = discovery_socket().unwrap();
        let reply = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        reply.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut host_wire = Wire::new(&key).unwrap();
        controller
            .start(Config {
                role: Role::Sender,
                key,
                host: Some(Ipv4Addr::LOCALHOST),
                trusted_networks: None,
            })
            .unwrap();
        let mut buffer = [0; MAX_PACKET];
        let mut source = None;
        let mut sender_id = None;
        wait_until(|| {
            if let Ok((size, address)) = discovery.recv_from(&mut buffer)
                && let Some(packet) = host_wire.open(&buffer[..size])
                && packet.kind == Kind::Discover
            {
                reply
                    .send_to(
                        &host_wire.seal(Kind::Advertise, &packet.stream).unwrap(),
                        address,
                    )
                    .unwrap();
                source = Some(address);
                sender_id = Some(packet.stream);
            }
            source.is_some()
        });
        let first_sender_id = sender_id.unwrap();
        let mut decoder = Decoder::new(48_000, Channels::Stereo).unwrap();
        let mut count = 0;
        while count < 5 {
            let (size, _) = reply.recv_from(&mut buffer).unwrap();
            let packet = host_wire.open(&buffer[..size]).unwrap();
            if packet.kind == Kind::Audio {
                assert_eq!(&packet.payload[..16], &host_wire.id());
                assert_eq!(
                    decoder
                        .decode(&packet.payload[24..], &mut [0; PCM_SAMPLES], false)
                        .unwrap(),
                    FRAME_SAMPLES
                );
                count += 1;
            }
        }
        assert!(journal.exists());
        assert!(
            audio::default_sink().is_err(),
            "Sender should be routed to its virtual sink"
        );
        // Stop acknowledgements, then verify capture routing is restored while searching.
        wait_until_for(HOST_LOSS_GRACE + Duration::from_secs(5), || {
            controller.status().network_state == NetworkState::Searching && !journal.exists()
        });
        assert_eq!(audio::default_sink().unwrap(), original);
        let mut reconnected = false;
        let mut reconnected_challenge = false;
        wait_until(|| {
            if let Ok((size, address)) = discovery.recv_from(&mut buffer)
                && let Some(packet) = host_wire.open(&buffer[..size])
                && packet.kind == Kind::Discover
                && packet.stream != first_sender_id
            {
                reconnected_challenge = true;
                reply
                    .send_to(
                        &host_wire.seal(Kind::Advertise, &first_sender_id).unwrap(),
                        address,
                    )
                    .unwrap();
                reply
                    .send_to(
                        &host_wire.seal(Kind::Advertise, &packet.stream).unwrap(),
                        address,
                    )
                    .unwrap();
                source = Some(address);
            }
            if let Ok((size, _)) = reply.recv_from(&mut buffer)
                && let Some(packet) = host_wire.open(&buffer[..size])
                && packet.kind == Kind::Audio
            {
                assert_eq!(&packet.payload[..16], &host_wire.id());
                assert_eq!(
                    decoder
                        .decode(&packet.payload[24..], &mut [0; PCM_SAMPLES], false)
                        .unwrap(),
                    FRAME_SAMPLES
                );
                reconnected = true;
            }
            reconnected_challenge
                && reconnected
                && controller.status().network_state == NetworkState::Connected
        });
        assert!(journal.exists());
        controller.stop().unwrap();
        assert!(!journal.exists());
        assert_eq!(audio::default_sink().unwrap(), original);
    }

    #[test]
    #[ignore = "requires a running PulseAudio server"]
    fn off_interrupts_discovery_without_changing_routing() {
        let original = audio::default_sink().unwrap();
        let journal = audio::journal_path()
            .unwrap()
            .with_file_name("test-discovery.json");
        let mut controller = Controller::new(journal.clone()).unwrap();
        controller
            .start(Config {
                role: Role::Sender,
                key: protocol::new_key().unwrap(),
                host: Some(Ipv4Addr::LOCALHOST),
                trusted_networks: None,
            })
            .unwrap();
        thread::sleep(Duration::from_millis(30));
        let start = Instant::now();
        controller.stop().unwrap();
        assert!(start.elapsed() < Duration::from_millis(500));
        assert_eq!(audio::default_sink().unwrap(), original);
        assert!(!journal.exists());
    }
}
