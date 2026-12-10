use crate::{
    audio::{self, Processes},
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
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const TICK: Duration = Duration::from_millis(10);
const MAX_PEERS: usize = 4;
const TIMEOUT: Duration = Duration::from_secs(3);
const NETWORK_IDLE_REBIND: Duration = Duration::from_secs(10);
const INITIAL_DISCOVERY_INTERVAL: Duration = Duration::from_millis(400);
const MAX_DISCOVERY_INTERVAL: Duration = Duration::from_secs(5);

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
}

#[derive(Clone, Default, Serialize)]
pub struct Status {
    pub active: bool,
    pub recovery_required: bool,
    pub role: Option<Role>,
    pub network_state: NetworkState,
    pub peers: usize,
    pub error: Option<String>,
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
                Role::Host => host(wire, &thread_stop, &thread_processes, &status),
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

fn discovery_socket() -> Result<UdpSocket, String> {
    let socket =
        Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).map_err(|e| e.to_string())?;
    socket.set_reuse_address(true).map_err(|e| e.to_string())?;
    socket
        .bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, protocol::PORT)).into())
        .map_err(|e| e.to_string())?;
    socket
        .join_multicast_v4(&protocol::GROUP, &Ipv4Addr::UNSPECIFIED)
        .map_err(|e| e.to_string())?;
    socket.set_nonblocking(true).map_err(|e| e.to_string())?;
    Ok(socket.into())
}

fn data_socket() -> Result<UdpSocket, String> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| e.to_string())?;
    socket.set_multicast_ttl_v4(1).map_err(|e| e.to_string())?;
    socket.set_nonblocking(true).map_err(|e| e.to_string())?;
    Ok(socket)
}

fn idle_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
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
            eprintln!("Sender reconnecting after error: {error}");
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
                status.recovery_required = false;
                status.error = None;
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
                eprintln!("Sender waiting for network socket: {error}");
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
    let (capture_tx, capture_rx) = mpsc::sync_channel(1);
    let capture_reader = thread::spawn(move || {
        loop {
            let mut raw = [0; PCM_SAMPLES * 2];
            if capture.read_exact(&mut raw).is_err() {
                break;
            }
            match capture_tx.try_send(raw) {
                Ok(()) | Err(TrySendError::Full(_)) => {}
                Err(TrySendError::Disconnected(_)) => break,
            }
        }
    });
    let mut connection = HostConnection {
        address,
        stream: host_id,
        last_ack,
        last_seen: Instant::now(),
    };
    status.lock().unwrap().peers = 1;
    status.lock().unwrap().network_state = NetworkState::Connected;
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
                socket
                    .send_to(
                        &wire.seal(Kind::Discover, &[])?,
                        (discovery_address, protocol::PORT),
                    )
                    .map_err(|e| e.to_string())?;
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
            if !connection.is_connected(Instant::now()) {
                status.lock().unwrap().network_state = NetworkState::Reconnecting;
                return Ok(());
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
                socket
                    .send_to(&wire.seal(Kind::Audio, &payload)?, connection.address)
                    .map_err(|e| e.to_string())?;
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
        if address != self.address || stream != self.stream || sequence <= self.last_ack {
            return false;
        }
        self.last_ack = sequence;
        self.last_seen = now;
        true
    }

    fn is_connected(&self, now: Instant) -> bool {
        now.duration_since(self.last_seen) <= TIMEOUT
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
}

fn host(
    mut wire: Wire,
    stop: &Arc<AtomicBool>,
    processes: &Processes,
    status: &Mutex<Status>,
) -> Result<(), String> {
    while !stop.load(Ordering::Acquire) {
        let output = match audio::default_sink() {
            Ok(output) => output,
            Err(error) => {
                eprintln!("Host waiting for audio output: {error}");
                wait_or_stop(stop, Duration::from_secs(1));
                continue;
            }
        };
        let playback = match processes.playback(&output) {
            Ok(playback) => playback,
            Err(error) => {
                eprintln!("Host waiting for audio playback: {error}");
                processes.cleanup();
                wait_or_stop(stop, Duration::from_secs(1));
                continue;
            }
        };
        let socket = match data_socket() {
            Ok(socket) => socket,
            Err(error) => {
                drop(playback);
                processes.cleanup();
                eprintln!("Host waiting for network socket: {error}");
                wait_or_stop(stop, Duration::from_secs(1));
                continue;
            }
        };
        let discovery = match discovery_socket() {
            Ok(socket) => socket,
            Err(error) => {
                drop(socket);
                drop(playback);
                processes.cleanup();
                eprintln!("Host waiting for discovery socket: {error}");
                wait_or_stop(stop, Duration::from_secs(1));
                continue;
            }
        };
        let result = host_attempt(
            socket, discovery, &mut wire, stop, processes, status, playback,
        );
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        processes.cleanup();
        status.lock().unwrap().peers = 0;
        if let Err(error) = result {
            eprintln!("Host restarting after error: {error}");
        }
        wait_or_stop(stop, Duration::from_secs(1));
    }
    Ok(())
}

fn host_attempt(
    socket: UdpSocket,
    discovery: UdpSocket,
    wire: &mut Wire,
    stop: &Arc<AtomicBool>,
    processes: &Processes,
    status: &Mutex<Status>,
    playback: impl Write + Send + 'static,
) -> Result<(), String> {
    let (tx, rx) = mpsc::sync_channel(32);
    let mixer_stop = Arc::new(AtomicBool::new(false));
    let thread_mixer_stop = mixer_stop.clone();
    let mixer = thread::spawn(move || mix(rx, playback, &mixer_stop));
    let result = receive(
        &socket, &discovery, wire, stop, processes, status, &tx, &mixer,
    );
    thread_mixer_stop.store(true, Ordering::Release);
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
    while !stop.load(Ordering::Acquire) {
        processes.check()?;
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
                    socket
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
                    let frame = Frame {
                        stream: packet.stream,
                        sequence: u64::from_be_bytes(packet.payload[16..24].try_into().unwrap()),
                        opus: packet.payload[24..].to_vec(),
                    };
                    match tx.try_send(frame) {
                        Ok(()) | Err(TrySendError::Full(_)) => {}
                        Err(TrySendError::Disconnected(_)) => return Err("Mixer stopped.".into()),
                    }
                }
            }
        }
        status.lock().unwrap().peers = peers.len();
        if last_packet.elapsed() >= NETWORK_IDLE_REBIND {
            return Ok(());
        }
        if !had_input {
            thread::sleep(TICK);
        }
    }
    Ok(())
}

#[derive(Default)]
struct Jitter {
    frames: BTreeMap<u64, Vec<u8>>,
    next: Option<u64>,
    missing: usize,
}

impl Jitter {
    fn push(&mut self, sequence: u64, bytes: Vec<u8>) {
        if self.next.is_some_and(|next| sequence < next) {
            return;
        }
        self.frames.entry(sequence).or_insert(bytes);
        while self.frames.len() > 3 {
            self.frames.pop_first();
            self.next = self.frames.first_key_value().map(|(seq, _)| *seq);
        }
    }

    fn pop(&mut self) -> Option<Vec<u8>> {
        let next = match self.next {
            Some(next) => next,
            None if self.frames.len() >= 2 => *self.frames.first_key_value()?.0,
            None => return None,
        };
        self.next = next.checked_add(1);
        let frame = self.frames.remove(&next);
        self.missing = if frame.is_some() { 0 } else { self.missing + 1 };
        if self.missing >= 3 {
            // Rebuffer after an underrun instead of rejecting every subsequent late packet.
            self.next = None;
            self.missing = 0;
        }
        frame
    }
}

struct Stream {
    decoder: Decoder,
    jitter: Jitter,
    seen: Instant,
}

fn mix(rx: Receiver<Frame>, mut playback: impl Write, stop: &AtomicBool) -> Result<(), String> {
    let mut streams: HashMap<[u8; 16], Stream> = HashMap::new();
    let mut deadline = Instant::now();
    while !stop.load(Ordering::Acquire) {
        for _ in 0..32 {
            let Ok(frame) = rx.try_recv() else {
                break;
            };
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
            stream.seen = Instant::now();
        }
        streams.retain(|_, stream| stream.seen.elapsed() < TIMEOUT);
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
        playback
            .write_all(&bytes)
            .map_err(|e| format!("Playback stopped: {e}"))?;
        deadline += TICK;
        if let Some(wait) = deadline.checked_duration_since(Instant::now()) {
            thread::sleep(wait);
        } else {
            // Never catch up by replaying an unbounded backlog after output stalls.
            deadline = Instant::now();
        }
    }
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
    fn host_connection_accepts_restarted_host_and_expires_without_acks() {
        let now = Instant::now();
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 1000));
        let mut connection = HostConnection {
            address,
            stream: [1; 16],
            last_ack: 10,
            last_seen: now,
        };
        assert!(!connection.update(address, [1; 16], 10, now + Duration::from_secs(1)));
        assert!(connection.is_connected(now + Duration::from_secs(2)));
        assert!(!connection.is_connected(now + TIMEOUT + Duration::from_millis(1)));
        assert!(!connection.update(address, [2; 16], 1, now + TIMEOUT));
        let fresh = HostConnection {
            address,
            stream: [2; 16],
            last_ack: 1,
            last_seen: now + TIMEOUT,
        };
        assert_eq!(fresh.stream, [2; 16]);
        assert!(fresh.is_connected(now + TIMEOUT));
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
    fn jitter_reorders_conceals_loss_and_bounds_latency() {
        let mut jitter = Jitter::default();
        jitter.push(1, vec![1]);
        assert!(jitter.pop().is_none());
        jitter.push(0, vec![0]);
        assert_eq!(jitter.pop(), Some(vec![0]));
        assert_eq!(jitter.pop(), Some(vec![1]));
        assert!(jitter.pop().is_none());
        jitter.push(1, vec![99]); // Late packet cannot be replayed.
        assert!(jitter.frames.is_empty());
        for i in 3..100 {
            jitter.push(i, vec![i as u8]);
        }
        assert!(jitter.frames.len() <= 3);
        assert_eq!(jitter.pop(), Some(vec![97]));
    }

    #[test]
    fn jitter_recovers_when_sender_clock_falls_behind() {
        let mut jitter = Jitter::default();
        jitter.push(0, vec![0]);
        jitter.push(1, vec![1]);
        jitter.pop();
        jitter.pop();
        for _ in 0..3 {
            assert!(jitter.pop().is_none());
        }
        jitter.push(2, vec![2]);
        jitter.push(3, vec![3]);
        assert_eq!(jitter.pop(), Some(vec![2]));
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
        impl Write for Output<'_> {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.bytes.extend_from_slice(bytes);
                self.frames += 1;
                if self.frames == 5 {
                    self.stop.store(true, Ordering::Release);
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut encoder = Encoder::new(48_000, Channels::Stereo, Application::LowDelay).unwrap();
        let mut encoded = [0; 1000];
        let mut packets = Vec::new();
        for frame in 0..3 {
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
                    })
                    .unwrap();
                }
            }
            let mut output = Output {
                bytes: Vec::new(),
                frames: 0,
                stop: &stop,
            };
            mix(rx, &mut output, &stop).unwrap();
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
                })
                .is_err()
        );
        assert!(!controller.status().active);
        controller.stop().unwrap();
        controller.stop().unwrap();
    }

    #[test]
    fn start_defers_audio_and_socket_validation_to_worker() {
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
            })
            .unwrap();
        assert_eq!(controller.status().network_state, NetworkState::Listening);
        controller.stop().unwrap();
    }

    fn wait_until(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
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
        UdpSocket::bind(host).expect("OFF must release the Host audio socket");
        let exclusive = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, protocol::PORT));
        assert!(
            exclusive.is_ok(),
            "OFF must release the multicast discovery socket"
        );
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
        let discovery = discovery_socket().unwrap();
        let reply = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        reply.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut host_wire = Wire::new(&key).unwrap();
        controller
            .start(Config {
                role: Role::Sender,
                key,
                host: Some(Ipv4Addr::LOCALHOST),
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
        wait_until(|| {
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
