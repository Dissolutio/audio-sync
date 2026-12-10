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
const OUTPUT_IDLE: Duration = Duration::from_millis(250);
const OUTPUT_RETRY_MIN: Duration = Duration::from_millis(250);
const OUTPUT_RETRY_MAX: Duration = Duration::from_secs(2);
const MIX_QUEUE: usize = MAX_PEERS * 3;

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
    pub peers: usize,
    pub error: Option<String>,
    pub output_waiting: bool,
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
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| e.to_string())?;
        socket
            .set_read_timeout(Some(TICK))
            .map_err(|e| e.to_string())?;
        socket.set_multicast_ttl_v4(1).map_err(|e| e.to_string())?;
        let discovery = if config.role == Role::Host {
            Some(discovery_socket()?)
        } else {
            None
        };
        let processes = Processes::default();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread_processes = processes.clone();
        let status = self.status.clone();
        let journal = self.journal.clone();
        *status.lock().unwrap() = Status {
            active: true,
            role: Some(config.role),
            ..Status::default()
        };
        let worker = thread::spawn(move || {
            let result = match config.role {
                Role::Host => host(
                    socket,
                    discovery.unwrap(),
                    wire,
                    &thread_stop,
                    &thread_processes,
                    &status,
                ),
                Role::Sender => sender(
                    socket,
                    wire,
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

fn idle_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

fn sender(
    socket: UdpSocket,
    mut wire: Wire,
    discovery_address: Ipv4Addr,
    journal: &std::path::Path,
    stop: &AtomicBool,
    processes: &Processes,
    status: &Mutex<Status>,
) -> Result<(), String> {
    let mut buffer = [0; MAX_PACKET + 1];
    let deadline = Instant::now() + TIMEOUT;
    let mut next_query = Instant::now();
    let (host, host_id, mut last_ack) = loop {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("No paired Host found. Turn ON the Host with the same key; check LAN multicast/firewall.".into());
        }
        if Instant::now() >= next_query {
            socket
                .send_to(
                    &wire.seal(Kind::Discover, &[])?,
                    (discovery_address, protocol::PORT),
                )
                .map_err(|e| e.to_string())?;
            next_query = Instant::now() + Duration::from_millis(400);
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
            Err(e) if idle_error(&e) => {}
            Err(e) => return Err(e.to_string()),
        }
    };
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    socket.connect(host).map_err(|e| e.to_string())?;
    socket.set_nonblocking(true).map_err(|e| e.to_string())?;
    let monitor = audio::route_sender(journal)?;
    let mut capture = processes.capture(&monitor)?;
    let mut encoder =
        Encoder::new(48_000, Channels::Stereo, Application::LowDelay).map_err(|e| e.to_string())?;
    encoder
        .set_bitrate(opus::Bitrate::Bits(128_000))
        .map_err(|e| e.to_string())?;
    let mut raw = [0; PCM_SAMPLES * 2];
    let mut pcm = [0; PCM_SAMPLES];
    let mut encoded = [0; 1000];
    let mut frame = 0u64;
    let mut last_seen = Instant::now();
    status.lock().unwrap().peers = 1;
    next_query = Instant::now();
    while !stop.load(Ordering::Acquire) {
        capture
            .read_exact(&mut raw)
            .map_err(|e| format!("Capture stopped: {e}"))?;
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        processes.check()?;
        for (sample, bytes) in pcm.iter_mut().zip(raw.as_chunks::<2>().0) {
            *sample = i16::from_le_bytes([bytes[0], bytes[1]]);
        }
        let length = encoder
            .encode(&pcm, &mut encoded)
            .map_err(|e| e.to_string())?;
        let mut payload = host_id.to_vec();
        payload.extend_from_slice(&frame.to_be_bytes());
        payload.extend_from_slice(&encoded[..length]);
        frame = frame.checked_add(1).ok_or("Audio sequence exhausted.")?;
        socket
            .send(&wire.seal(Kind::Audio, &payload)?)
            .map_err(|e| e.to_string())?;
        if Instant::now() >= next_query {
            socket
                .send(&wire.seal(Kind::Discover, &[])?)
                .map_err(|e| e.to_string())?;
            next_query = Instant::now() + Duration::from_secs(1);
        }
        for _ in 0..8 {
            match socket.recv(&mut buffer) {
                Ok(size) => {
                    if let Some(packet) = wire.open(&buffer[..size])
                        && packet.kind == Kind::Advertise
                        && packet.stream == host_id
                        && packet.payload == wire.id()
                        && packet.sequence > last_ack
                    {
                        last_ack = packet.sequence;
                        last_seen = Instant::now();
                    }
                }
                Err(e) if idle_error(&e) => break,
                Err(e) => return Err(e.to_string()),
            }
        }
        if last_seen.elapsed() > TIMEOUT {
            return Err("Host disconnected; desktop routing has been restored.".into());
        }
    }
    Ok(())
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

struct Frame {
    stream: [u8; 16],
    sequence: u64,
    opus: Vec<u8>,
    received: Instant,
}

fn host(
    socket: UdpSocket,
    discovery: UdpSocket,
    mut wire: Wire,
    stop: &Arc<AtomicBool>,
    processes: &Processes,
    status: &Arc<Mutex<Status>>,
) -> Result<(), String> {
    let (tx, rx) = mpsc::sync_channel(MIX_QUEUE);
    let mixer_stop = stop.clone();
    let mixer_processes = processes.clone();
    let mixer_status = status.clone();
    let mixer = thread::spawn(move || {
        mix(
            rx,
            ProcessPlayback {
                processes: mixer_processes,
                stdin: None,
            },
            &mixer_stop,
            &mixer_status,
        )
    });
    let result = receive(
        &socket, &discovery, &mut wire, stop, processes, status, &tx, &mixer,
    );
    stop.store(true, Ordering::Release);
    processes.stop();
    drop(tx);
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
    let mut last_audio = None;
    let mut output_idle = true;
    while !stop.load(Ordering::Acquire) {
        if mixer.is_finished() {
            return Err("Audio output stopped.".into());
        }
        if refill.elapsed() >= Duration::from_secs(1) {
            reply_budget = 8;
            refill = Instant::now();
        }
        for source in [discovery, socket] {
            for _ in 0..16 {
                let (size, address) = match source.recv_from(&mut buffer) {
                    Ok(packet) => packet,
                    Err(e) if idle_error(&e) => break,
                    Err(e) => return Err(e.to_string()),
                };
                let Some(packet) = wire.open(&buffer[..size]) else {
                    continue;
                };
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
                    if peer.address != address || !peer.replay.accept(packet.sequence) {
                        continue;
                    }
                    peer.seen = Instant::now();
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
        peers.retain(|_, peer| peer.seen.elapsed() < TIMEOUT);
        status.lock().unwrap().peers = peers.len();
        if last_audio.is_some_and(|seen: Instant| seen.elapsed() >= OUTPUT_IDLE) {
            last_audio = None;
            output_idle = true;
        }
        if output_idle {
            processes.stop_playback();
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
    while !stop.load(Ordering::Acquire) {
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
        streams.retain(|_, stream| stream.seen.elapsed() < OUTPUT_IDLE);
        if streams.is_empty() {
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
                })
                .is_err()
        );
        assert!(!controller.status().active);
        controller.stop().unwrap();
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
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut remote = Wire::new(&key).unwrap();
        socket
            .send_to(
                &remote.seal(Kind::Discover, &[]).unwrap(),
                (Ipv4Addr::LOCALHOST, protocol::PORT),
            )
            .unwrap();
        let mut buffer = [0; MAX_PACKET];
        let (size, host) = socket.recv_from(&mut buffer).unwrap();
        let advertisement = remote.open(&buffer[..size]).unwrap();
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
    fn sender_captures_opus_and_recovers_automatically_when_host_disappears() {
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
            }
            source.is_some()
        });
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
        // Keep the UDP port open but stop acknowledgements: exercise actual heartbeat expiry.
        wait_until(|| !controller.status().active);
        assert!(controller.status().error.is_some());
        assert!(!controller.status().recovery_required);
        assert_eq!(audio::default_sink().unwrap(), original);
        assert!(!journal.exists());
        controller.stop().unwrap();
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
