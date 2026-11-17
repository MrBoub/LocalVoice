//! The engine: everything LocalVoice does, minus the user interface.
//!
//! ```text
//!                 ┌──────────────────────── net thread ─────────────────────────┐
//!  UDP socket ──► │ beacons → Link (discovery, liveness)                        │
//!  (one port)     │ handshakes → Pairing (XX + SAS) / SessionHandshake (KK)     │
//!                 │ audio/control → Transport::open_checked → RxPacket ring ──┐ │
//!                 └───────────────────────────────────────────────────────────┼─┘
//!  capture thread: mic → Gate (+ ducking) → mute → seal → send_to(peer)       │
//!  render thread : ring ──────────────────────────────► Playout → volume → headset
//! ```
//!
//! Portable: audio comes from an [`AudioBackend`] (WASAPI in the app,
//! simulated sound cards in the test harness), and the network side only
//! uses std UDP sockets. The UI talks to it through the methods on
//! [`Engine`] and reads [`EngineState`] / [`Snapshot`].
//!
//! Realtime rules: the capture and render callbacks never block on the net
//! thread. The active session is published as an `Arc` behind a mutex plus a
//! generation counter; the audio threads only take the lock when the
//! generation changed (i.e. on connect/disconnect), not per packet.

use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::audio::backend::{AudioBackend, StreamInfo};
use crate::crypto::handshake::MAX_HANDSHAKE_LEN;
use crate::crypto::{
    decode_handshake, fingerprint, HandshakeKind, Identity, Pairing, PublicKey, ReplayWindow,
    SessionHandshake, Transport, TAG_LEN,
};
use crate::gate::{self, Gate, RemoteLevel};
use crate::link::{Action, Link, LinkConfig, LinkStatus};
use crate::playout::{Playout, RenderQueue};
use crate::protocol::{
    decode_audio_plain, encode_audio_plain, Beacon, Fingerprint, Frame, Header, PacketType,
    AUDIO_PLAIN_LEN, BEACON_PACKET_LEN, CONTROL_KEEPALIVE, CONTROL_MAGIC, CONTROL_PLAIN_LEN,
    FRAME_SAMPLES, HEADER_LEN, MAX_CONTROL_LEN, PORT, SAMPLE_RATE,
};

/// Largest datagram we ever send or accept.
const MAX_PACKET: usize = HEADER_LEN + AUDIO_PLAIN_LEN + TAG_LEN;

#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Local socket: `0.0.0.0:47820` in the app, `127.0.0.1:0` in tests.
    pub bind: SocketAddr,
    /// Where beacons go. App: the broadcast address. Tests: the other instance.
    pub beacon_targets: Vec<SocketAddr>,
    /// Port announced in beacons (default: the bound port). The harness
    /// announces its network-emulator port instead.
    pub advertise_port: Option<u16>,
    /// Public key of the paired PC, if any (from the config file).
    pub paired_peer: Option<PublicKey>,
    pub volume: f32,
    pub sensitivity: f32,
}

impl EngineConfig {
    /// Settings for the real app.
    pub fn app(paired_peer: Option<PublicKey>) -> Self {
        EngineConfig {
            bind: ([0, 0, 0, 0], PORT).into(),
            beacon_targets: vec![([255, 255, 255, 255], PORT).into()],
            advertise_port: None,
            paired_peer,
            volume: 1.0,
            sensitivity: 0.0,
        }
    }
}

/// What the pairing dialog should show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingUi {
    Idle,
    /// Window open, looking for the other PC (which must also click Koppelen).
    Searching,
    /// Handshake done: show this code on both screens and ask to confirm.
    Confirm {
        code: u16,
        fingerprint: Fingerprint,
    },
    /// The 60 s window ran out without a result.
    Expired,
    Failed(String),
}

/// Slow-changing state for the UI (tray colour, dialogs, notices).
#[derive(Debug, Clone)]
pub struct EngineState {
    pub link: LinkStatus,
    pub peer: Option<Fingerprint>,
    pub paired_key: Option<PublicKey>,
    pub pairing: PairingUi,
    pub firewall_hint: bool,
    pub muted: bool,
    pub capture: Option<StreamInfo>,
    pub render: Option<StreamInfo>,
    /// Latest problem the user should know about (device, firewall, ...).
    pub notice: Option<String>,
}

/// Fast-changing statistics for the statistics panel / CLI.
#[derive(Debug, Clone, Copy, Default)]
pub struct Snapshot {
    pub sent: u64,
    pub received: u64,
    pub rejected: u64,
    /// Encrypted sessions established so far (1 in a stable connection).
    pub sessions: u64,
    pub remote_period_ms: f32,
    pub trough_ms: f32,
    pub target_ms: f32,
    pub avg_fill_ms: f32,
    pub queue_ms: f32,
    pub ppm: f32,
    pub effective_ppm: f32,
    pub underruns: u64,
    pub concealed: u64,
    pub skipped: u64,
    pub late: u64,
    pub gate_open: bool,
    pub gate_floor_db: f32,
    pub gate_level_db: f32,
    pub headroom_ms: f32,
    pub stalled: u64,
}

impl Snapshot {
    /// Mouth-to-ear estimate excluding converter hardware (~1-3 ms).
    pub fn latency_ms(&self) -> f32 {
        self.remote_period_ms + self.avg_fill_ms + self.queue_ms
    }

    pub fn line(&self) -> String {
        format!(
            "latency ~{:5.1} ms | buffer {:4.1} ms (dal {:4.1}, doel {:4.1}) | klok {:+6.1} ppm (totaal {:+6.1}) | underruns {} verlies {} laat {} skips {} | gate {}",
            self.latency_ms(),
            self.avg_fill_ms,
            self.trough_ms,
            self.target_ms,
            self.ppm,
            self.effective_ppm,
            self.underruns,
            self.concealed,
            self.late,
            self.skipped,
            if self.gate_open { "open" } else { "dicht" },
        )
    }
}

/// The session the audio threads should use right now.
struct Active {
    transport: Arc<Transport>,
    peer: SocketAddr,
}

#[derive(Clone, Copy)]
struct RxPacket {
    session: u64,
    seq: u64,
    remote_period: u16,
    frame: Frame,
}

type PacketProducer = rtrb::Producer<RxPacket>;

#[derive(Default)]
struct Stats {
    headroom: AtomicU32,
    stalled: AtomicU64,
    sessions: AtomicU64,
    sent: AtomicU64,
    received: AtomicU64,
    rejected: AtomicU64,
    remote_period: AtomicU32,
    trough: AtomicU32,
    target: AtomicU32,
    avg_fill: AtomicU32,
    padding: AtomicU32,
    ppm_x10: AtomicI64,
    eff_ppm_x10: AtomicI64,
    underruns: AtomicU64,
    concealed: AtomicU64,
    skipped: AtomicU64,
    late: AtomicU64,
}

struct Shared {
    stop: AtomicBool,
    active: Mutex<Option<Arc<Active>>>,
    active_gen: AtomicU64,
    muted: AtomicBool,
    /// Next audio sequence number. Lives here, not in the capture callback,
    /// so it keeps counting across audio restarts: the receiver's session
    /// stays the same, and a restart at 0 looked like 20+ "late" packets.
    audio_seq: AtomicU64,
    /// Pending mute feedback tone: 0 none, 1 "muted" (low), 2 "unmuted" (high).
    beep: AtomicU32,
    volume: AtomicU32,
    sensitivity: AtomicU32,
    remote_level: RemoteLevel,
    gate_open: AtomicBool,
    gate: Mutex<Gate>,
    /// Gate noise floor / mic level in dBFS, as f32 bits.
    gate_floor_db: AtomicU32,
    gate_level_db: AtomicU32,
    state: Mutex<EngineState>,
    stats: Stats,
    /// Control messages received from the peer, for the app to poll.
    control_in: Mutex<std::collections::VecDeque<Vec<u8>>>,
    /// Experiment toggles, applied when audio (re)starts.
    experiments: Mutex<crate::experiments::Experiments>,
}

impl Shared {
    fn set_active(&self, a: Option<Active>) {
        *self.active.lock().unwrap() = a.map(Arc::new);
        self.active_gen.fetch_add(1, Ordering::Release);
    }

    fn with_state(&self, f: impl FnOnce(&mut EngineState)) {
        f(&mut self.state.lock().unwrap());
    }
}

/// Keeps a thread's copy of the active session in sync, locking only when
/// the generation changed.
struct ActiveCache {
    gen: u64,
    current: Option<Arc<Active>>,
}

impl ActiveCache {
    fn new() -> Self {
        ActiveCache {
            gen: u64::MAX,
            current: None,
        }
    }
    fn get(&mut self, shared: &Shared) -> Option<&Arc<Active>> {
        let g = shared.active_gen.load(Ordering::Acquire);
        if g != self.gen {
            self.current = shared.active.lock().unwrap().clone();
            self.gen = g;
        }
        self.current.as_ref()
    }
}

enum Cmd {
    SendControl(Vec<u8>),
    StartPairing,
    ConfirmPairing(bool),
    ForgetPairing,
    NetworkChanged,
    SetBeaconTargets(Vec<SocketAddr>),
    NewRing(PacketProducer),
}

struct AudioIo {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl AudioIo {
    fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads {
            let _ = t.join();
        }
    }
}

pub struct Engine {
    shared: Arc<Shared>,
    cmd: Sender<Cmd>,
    net: Option<JoinHandle<()>>,
    audio: Mutex<Option<AudioIo>>,
    socket: UdpSocket,
    pub local_addr: SocketAddr,
    pub fingerprint: Fingerprint,
}

fn f32_bits(x: f32) -> u32 {
    x.to_bits()
}

fn ms(samples: u32) -> f32 {
    samples as f32 * 1000.0 / SAMPLE_RATE as f32
}

impl Engine {
    pub fn start(
        cfg: EngineConfig,
        identity: Identity,
        backend: &dyn AudioBackend,
    ) -> Result<Engine, String> {
        Self::start_with(cfg, identity, backend, Default::default())
    }

    /// Like [`Engine::start`], with experiment toggles active from the start.
    pub fn start_with(
        cfg: EngineConfig,
        identity: Identity,
        backend: &dyn AudioBackend,
        experiments: crate::experiments::Experiments,
    ) -> Result<Engine, String> {
        // Debug hook (night run): LOCALVOICE_EXPERIMENTS switches experiments
        // on for reproducible before/after self-test runs. Unset: no-op.
        let experiments = experiments.with_env_overrides();
        let socket = UdpSocket::bind(cfg.bind)
            .map_err(|e| format!("kan UDP-poort {} niet openen: {e}", cfg.bind))?;
        let _ = socket.set_broadcast(true);
        let local_addr = socket.local_addr().map_err(|e| e.to_string())?;
        let me = Fingerprint(identity.fingerprint());

        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            active: Mutex::new(None),
            active_gen: AtomicU64::new(0),
            muted: AtomicBool::new(false),
            audio_seq: AtomicU64::new(0),
            beep: AtomicU32::new(0),
            volume: AtomicU32::new(f32_bits(cfg.volume)),
            sensitivity: AtomicU32::new(f32_bits(cfg.sensitivity)),
            remote_level: RemoteLevel::new(),
            gate_open: AtomicBool::new(false),
            gate: Mutex::new(Gate::new(SAMPLE_RATE)),
            gate_floor_db: AtomicU32::new(f32_bits(-90.0)),
            gate_level_db: AtomicU32::new(f32_bits(-90.0)),
            state: Mutex::new(EngineState {
                link: LinkStatus::Searching,
                peer: None,
                paired_key: cfg.paired_peer,
                pairing: PairingUi::Idle,
                firewall_hint: false,
                muted: false,
                capture: None,
                render: None,
                notice: None,
            }),
            stats: Stats::default(),
            control_in: Mutex::new(std::collections::VecDeque::new()),
            experiments: Mutex::new(experiments),
        });

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let net_socket = socket.try_clone().map_err(|e| e.to_string())?;
        let port = cfg.advertise_port.unwrap_or(local_addr.port());
        let net = {
            let shared = shared.clone();
            let targets = cfg.beacon_targets.clone();
            let paired = cfg.paired_peer;
            thread::Builder::new()
                .name("net".into())
                .spawn(move || {
                    NetThread::new(
                        net_socket, identity, me, port, targets, paired, shared, cmd_rx,
                    )
                    .run()
                })
                .map_err(|e| e.to_string())?
        };

        let engine = Engine {
            shared,
            cmd: cmd_tx,
            net: Some(net),
            audio: Mutex::new(None),
            socket,
            local_addr,
            fingerprint: me,
        };
        engine.restart_audio(backend)?;
        Ok(engine)
    }

    /// (Re)opens the audio devices, e.g. after a device change. The network
    /// side and the session stay up.
    pub fn restart_audio(&self, backend: &dyn AudioBackend) -> Result<(), String> {
        let mut slot = self.audio.lock().unwrap();
        if let Some(old) = slot.take() {
            old.stop();
        }
        let (producer, consumer) = rtrb::RingBuffer::<RxPacket>::new(256);
        let _ = self.cmd.send(Cmd::NewRing(producer));
        let io = start_audio(&self.shared, &self.socket, backend, consumer)?;
        *slot = Some(io);
        Ok(())
    }

    /// False if an audio thread ended (device unplugged / invalidated).
    pub fn audio_alive(&self) -> bool {
        self.audio
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|io| io.threads.iter().all(|t| !t.is_finished()))
    }

    pub fn start_pairing(&self) {
        let _ = self.cmd.send(Cmd::StartPairing);
    }
    pub fn confirm_pairing(&self, accept: bool) {
        let _ = self.cmd.send(Cmd::ConfirmPairing(accept));
    }
    pub fn forget_pairing(&self) {
        let _ = self.cmd.send(Cmd::ForgetPairing);
    }
    /// Resume from sleep / IP change (debounce before calling).
    pub fn network_changed(&self) {
        let _ = self.cmd.send(Cmd::NetworkChanged);
    }
    /// Sends an application control message (remote settings) to the peer,
    /// encrypted over the current session. Dropped if not connected.
    pub fn send_control(&self, body: Vec<u8>) {
        let _ = self.cmd.send(Cmd::SendControl(body));
    }

    /// Sets the experiment toggles; they take effect at the next
    /// [`Engine::restart_audio`].
    pub fn set_experiments(&self, e: crate::experiments::Experiments) {
        *self.shared.experiments.lock().unwrap() = e;
    }

    pub fn experiments(&self) -> crate::experiments::Experiments {
        *self.shared.experiments.lock().unwrap()
    }

    /// Next control message received from the peer, if any.
    pub fn poll_control(&self) -> Option<Vec<u8>> {
        self.shared.control_in.lock().unwrap().pop_front()
    }

    pub fn set_beacon_targets(&self, targets: Vec<SocketAddr>) {
        let _ = self.cmd.send(Cmd::SetBeaconTargets(targets));
    }

    pub fn set_muted(&self, muted: bool) {
        let was = self.shared.muted.swap(muted, Ordering::Relaxed);
        if was != muted {
            // Audible feedback (D21): the tray icon is invisible in fullscreen games.
            self.shared
                .beep
                .store(if muted { 1 } else { 2 }, Ordering::Relaxed);
        }
        self.shared.with_state(|s| s.muted = muted);
    }
    pub fn toggle_mute(&self) -> bool {
        let m = !self.shared.muted.load(Ordering::Relaxed);
        self.set_muted(m);
        m
    }
    pub fn set_volume(&self, v: f32) {
        self.shared
            .volume
            .store(f32_bits(v.clamp(0.0, 2.0)), Ordering::Relaxed);
    }
    pub fn set_sensitivity(&self, s: f32) {
        self.shared
            .sensitivity
            .store(f32_bits(s.clamp(-1.0, 1.0)), Ordering::Relaxed);
    }
    pub fn set_notice(&self, notice: Option<String>) {
        self.shared.with_state(|s| s.notice = notice);
    }

    pub fn state(&self) -> EngineState {
        self.shared.state.lock().unwrap().clone()
    }

    pub fn snapshot(&self) -> Snapshot {
        let s = &self.shared.stats;
        let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let r = |a: &AtomicU32| ms(a.load(Ordering::Relaxed));
        Snapshot {
            sent: l(&s.sent),
            received: l(&s.received),
            rejected: l(&s.rejected),
            sessions: l(&s.sessions),
            remote_period_ms: r(&s.remote_period),
            trough_ms: r(&s.trough),
            target_ms: r(&s.target),
            avg_fill_ms: r(&s.avg_fill),
            queue_ms: r(&s.padding),
            ppm: s.ppm_x10.load(Ordering::Relaxed) as f32 / 10.0,
            effective_ppm: s.eff_ppm_x10.load(Ordering::Relaxed) as f32 / 10.0,
            underruns: l(&s.underruns),
            concealed: l(&s.concealed),
            skipped: l(&s.skipped),
            late: l(&s.late),
            gate_open: self.shared.gate_open.load(Ordering::Relaxed),
            gate_floor_db: f32::from_bits(self.shared.gate_floor_db.load(Ordering::Relaxed)),
            gate_level_db: f32::from_bits(self.shared.gate_level_db.load(Ordering::Relaxed)),
            headroom_ms: r(&s.headroom),
            stalled: l(&s.stalled),
        }
    }

    pub fn stop(mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(io) = self.audio.lock().unwrap().take() {
            io.stop();
        }
        if let Some(n) = self.net.take() {
            let _ = n.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Audio threads

fn start_audio(
    shared: &Arc<Shared>,
    socket: &UdpSocket,
    backend: &dyn AudioBackend,
    mut ring: rtrb::Consumer<RxPacket>,
) -> Result<AudioIo, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let mut threads = Vec::new();

    // Capture: frame -> gate -> mute -> encrypt -> send.
    let sh = shared.clone();
    let tx = socket.try_clone().map_err(|e| e.to_string())?;
    let mut cache = ActiveCache::new();
    let mut frame: Frame = [0; FRAME_SAMPLES];
    let mut filled = 0usize;
    let mut plain = [0u8; AUDIO_PLAIN_LEN];
    let mut packet = [0u8; MAX_PACKET];
    let capture_cb = Box::new(move |mut mono: &[i16], period: u32| {
        let period = period.min(u16::MAX as u32) as u16;
        while !mono.is_empty() {
            let n = (FRAME_SAMPLES - filled).min(mono.len());
            frame[filled..filled + n].copy_from_slice(&mono[..n]);
            filled += n;
            mono = &mono[n..];
            if filled < FRAME_SAMPLES {
                continue;
            }
            filled = 0;
            // The gate lives in `Shared` so what it learned (noise floor,
            // bleed ratio) survives audio restarts. Only this thread locks it
            // (the previous capture thread has stopped), so it never waits.
            let mut gate = sh.gate.lock().unwrap_or_else(|e| e.into_inner());
            gate.set_sensitivity(f32::from_bits(sh.sensitivity.load(Ordering::Relaxed)));
            gate.set_remote_level(sh.remote_level.load());
            gate.process(&mut frame);
            sh.gate_open.store(gate.is_open(), Ordering::Relaxed);
            sh.gate_floor_db
                .store(f32_bits(gate.floor_db()), Ordering::Relaxed);
            sh.gate_level_db
                .store(f32_bits(gate.level_db()), Ordering::Relaxed);
            if sh.muted.load(Ordering::Relaxed) {
                frame.fill(0);
            }
            let Some(active) = cache.get(&sh) else {
                continue;
            };
            let seq = sh.audio_seq.fetch_add(1, Ordering::Relaxed);
            encode_audio_plain(seq, period, &frame, &mut plain);
            if let Ok((counter, len)) = active
                .transport
                .seal_next(&plain, &mut packet[HEADER_LEN..])
            {
                Header {
                    kind: PacketType::Audio,
                    counter,
                }
                .write(&mut packet);
                if tx.send_to(&packet[..HEADER_LEN + len], active.peer).is_ok() {
                    sh.stats.sent.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    });
    let (cap_info, h) = backend.start_capture(stop.clone(), capture_cb)?;
    threads.push(h);

    // Render: ring -> playout -> volume -> device.
    let sh = shared.clone();
    let experiments = *shared.experiments.lock().unwrap();
    let mut playout = Playout::new();
    playout.set_experiments(experiments);
    let mut session = u64::MAX;
    let mut avg_fill = 0.0f32;
    let mut beep = Beep::default();
    let mut queue = RenderQueue::new();
    let render_cb = Box::new(move |out: &mut [i16], padding: u32, period: u32| {
        let render_period = period as usize;
        while let Ok(p) = ring.pop() {
            if p.session != session {
                // New session: sequence numbers restart, start a fresh buffer.
                session = p.session;
                playout = Playout::new();
                playout.set_experiments(experiments);
            }
            playout.push(p.seq, p.remote_period as usize, &p.frame);
        }
        playout.set_render_period(render_period);
        let want = queue.request(render_period, padding as usize, out.len());
        if want == 0 {
            return 0;
        }
        let out = &mut out[..want];
        playout.render(out);
        let vol = f32::from_bits(sh.volume.load(Ordering::Relaxed));
        if (vol - 1.0).abs() > 1e-3 {
            for s in out.iter_mut() {
                *s = (*s as f32 * vol).clamp(-32768.0, 32767.0) as i16;
            }
        }
        sh.remote_level.store(gate::rms(out));
        // The local mute beep is mixed in after measuring the remote level,
        // so it never counts as "the other person talking".
        match sh.beep.swap(0, Ordering::Relaxed) {
            1 => beep.start(440.0),
            2 => beep.start(880.0),
            _ => {}
        }
        beep.mix(out);

        let st = &sh.stats;
        let fill = playout.fill() as f32;
        avg_fill += (fill - avg_fill) * 0.02;
        let ps = &playout.stats;
        st.trough.store(ps.trough as u32, Ordering::Relaxed);
        st.target.store(ps.target as u32, Ordering::Relaxed);
        st.avg_fill.store(avg_fill as u32, Ordering::Relaxed);
        st.padding.store(padding, Ordering::Relaxed);
        st.ppm_x10.store((ps.ppm * 10.0) as i64, Ordering::Relaxed);
        st.eff_ppm_x10
            .store((ps.effective_ppm() * 10.0) as i64, Ordering::Relaxed);
        st.underruns.store(ps.underruns, Ordering::Relaxed);
        st.concealed.store(ps.concealed, Ordering::Relaxed);
        st.skipped.store(ps.skipped_frames, Ordering::Relaxed);
        st.stalled.store(ps.stalled_frames, Ordering::Relaxed);
        st.headroom.store(ps.headroom as u32, Ordering::Relaxed);
        st.late.store(playout.jb.stats.late, Ordering::Relaxed);
        want
    });
    let (ren_info, h) = match backend.start_render(stop.clone(), render_cb) {
        Ok(r) => r,
        Err(e) => {
            stop.store(true, Ordering::Relaxed);
            for t in threads {
                let _ = t.join();
            }
            return Err(e);
        }
    };
    threads.push(h);
    shared.with_state(|s| {
        s.capture = Some(cap_info);
        s.render = Some(ren_info);
    });
    Ok(AudioIo { stop, threads })
}

/// Short sine with a smooth envelope, mixed into the local headset only.
#[derive(Default)]
struct Beep {
    freq: f32,
    pos: usize,
    len: usize,
}

impl Beep {
    const LEN: usize = SAMPLE_RATE as usize / 10; // 100 ms
    const AMP: f32 = 3000.0; // about -21 dBFS

    fn start(&mut self, freq: f32) {
        self.freq = freq;
        self.pos = 0;
        self.len = Self::LEN;
    }

    fn mix(&mut self, out: &mut [i16]) {
        for s in out.iter_mut() {
            if self.pos >= self.len {
                return;
            }
            let t = self.pos as f32 / SAMPLE_RATE as f32;
            // sin² envelope: no click at start or end.
            let env = (std::f32::consts::PI * self.pos as f32 / self.len as f32)
                .sin()
                .powi(2);
            let v = Self::AMP * env * (std::f32::consts::TAU * self.freq * t).sin();
            *s = (*s as f32 + v).clamp(-32768.0, 32767.0) as i16;
            self.pos += 1;
        }
    }
}

// ---------------------------------------------------------------------------
// Net thread

/// Pairing runs over plain UDP, so lost messages are handled here:
/// * the initiator restarts the handshake if it has not finished after 1 s;
/// * once finished, the initiator re-sends its last message (msg 3) a few
///   times, in case that one got lost and the responder is still waiting.
///
/// Duplicates are harmless: a finished side ignores them.
struct PairingState {
    hs: Pairing,
    addr: SocketAddr,
    initiator: bool,
    last_sent: Vec<u8>,
    sent_at: Instant,
    resends: u32,
}

const PAIR_RESTART_AFTER: Duration = Duration::from_secs(1);
const PAIR_RESEND_EVERY: Duration = Duration::from_millis(300);
const PAIR_MAX_RESENDS: u32 = 5;

struct NetThread {
    socket: UdpSocket,
    identity: Identity,
    me: Fingerprint,
    link: Link,
    start: Instant,
    targets: Vec<SocketAddr>,
    paired: Option<PublicKey>,
    shared: Arc<Shared>,
    cmds: Receiver<Cmd>,
    ring: Option<PacketProducer>,
    pairing: Option<PairingState>,
    pending_session: Option<(SessionHandshake, SocketAddr)>,
    transport: Option<Arc<Transport>>,
    replay: ReplayWindow,
    session_id: u64,
    peer_addr: Option<SocketAddr>,
}

fn fp_of(key: &PublicKey) -> Fingerprint {
    Fingerprint(fingerprint(key))
}

impl NetThread {
    #[allow(clippy::too_many_arguments)]
    fn new(
        socket: UdpSocket,
        identity: Identity,
        me: Fingerprint,
        port: u16,
        targets: Vec<SocketAddr>,
        paired: Option<PublicKey>,
        shared: Arc<Shared>,
        cmds: Receiver<Cmd>,
    ) -> Self {
        let start = Instant::now();
        let mut link = Link::with_config(Duration::ZERO, me, port, LinkConfig::default());
        if let Some(k) = &paired {
            link.set_paired(&[fp_of(k)]);
        }
        NetThread {
            socket,
            identity,
            me,
            link,
            start,
            targets,
            paired,
            shared,
            cmds,
            ring: None,
            pairing: None,
            pending_session: None,
            transport: None,
            replay: ReplayWindow::new(),
            session_id: 0,
            peer_addr: None,
        }
    }

    fn now(&self) -> Duration {
        self.start.elapsed()
    }

    fn run(mut self) {
        // Received audio waits in the ring for the next render event; if a
        // busy game delays this thread past that event, the packet is a
        // whole render period late. Same scheduling class as the audio
        // threads (spec "Threads": Net RX "hoog"). Best effort.
        #[cfg(windows)]
        let _mmcss = crate::audio::wasapi::MmcssGuard::pro_audio();
        let mut buf = [0u8; 2048];
        while !self.shared.stop.load(Ordering::Relaxed) {
            while let Ok(cmd) = self.cmds.try_recv() {
                self.on_cmd(cmd);
            }
            let now = self.now();
            let wait = self
                .link
                .next_deadline()
                .saturating_sub(now)
                .clamp(Duration::from_millis(1), Duration::from_millis(20));
            let _ = self.socket.set_read_timeout(Some(wait));
            match self.socket.recv_from(&mut buf) {
                Ok((n, from)) => {
                    let pkt = buf[..n].to_vec();
                    self.on_datagram(&pkt, from);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::ConnectionReset
                    ) => {}
                Err(_) => {}
            }
            let now = self.now();
            for action in self.link.poll(now) {
                self.on_action(action);
            }
            self.pairing_tick();
        }
    }

    /// Starts (or restarts) pairing as initiator: sends message 1.
    fn start_pairing_with(&mut self, addr: SocketAddr) {
        let Ok(mut hs) = Pairing::initiator(&self.identity) else {
            return;
        };
        if let Some(pkt) = self.handshake_packet(|o| hs.write_message(o)) {
            self.send(&pkt, addr);
            self.pairing = Some(PairingState {
                hs,
                addr,
                initiator: true,
                last_sent: pkt,
                sent_at: Instant::now(),
                resends: 0,
            });
        }
    }

    /// Retries for lost pairing messages (see [`PairingState`]).
    fn pairing_tick(&mut self) {
        if !self.link.pairing_window_open(self.now()) {
            return;
        }
        let Some(p) = self.pairing.as_mut() else {
            return;
        };
        if !p.initiator {
            return;
        }
        if !p.hs.is_finished() {
            if p.sent_at.elapsed() >= PAIR_RESTART_AFTER {
                let addr = p.addr;
                crate::logfile::line(format!("[{}] koppelen: geen antwoord, opnieuw", self.me));
                self.start_pairing_with(addr);
            }
        } else if p.resends < PAIR_MAX_RESENDS && p.sent_at.elapsed() >= PAIR_RESEND_EVERY {
            p.resends += 1;
            p.sent_at = Instant::now();
            let (pkt, addr) = (p.last_sent.clone(), p.addr);
            self.send(&pkt, addr);
        }
    }

    fn send(&self, pkt: &[u8], to: SocketAddr) {
        let _ = self.socket.send_to(pkt, to);
    }

    fn on_cmd(&mut self, cmd: Cmd) {
        let now = self.now();
        match cmd {
            Cmd::StartPairing => {
                self.pairing = None;
                self.link.open_pairing_window(now);
                self.shared.with_state(|s| s.pairing = PairingUi::Searching);
            }
            Cmd::ConfirmPairing(accept) => {
                let done = self.pairing.take().filter(|p| p.hs.is_finished());
                if let (true, Some(p)) = (accept, done) {
                    if let Ok(key) = p.hs.remote_static() {
                        self.set_paired(Some(key));
                    }
                }
                self.link.close_pairing_window();
                self.shared.with_state(|s| s.pairing = PairingUi::Idle);
            }
            Cmd::ForgetPairing => self.set_paired(None),
            Cmd::NetworkChanged => self.link.on_network_change(now),
            Cmd::SetBeaconTargets(t) => self.targets = t,
            Cmd::NewRing(p) => self.ring = Some(p),
            Cmd::SendControl(body) => self.send_control(&body),
        }
    }

    fn set_paired(&mut self, key: Option<PublicKey>) {
        if let Some(old) = self.paired.take() {
            self.link.remove_paired(fp_of(&old));
        }
        if let Some(k) = key {
            self.link.add_paired(fp_of(&k));
        }
        self.paired = key;
        self.shared.with_state(|s| s.paired_key = key);
    }

    fn deactivate(&mut self) {
        self.transport = None;
        self.pending_session = None;
        self.peer_addr = None;
        self.shared.set_active(None);
        self.shared.remote_level.store(0.0);
    }

    fn activate(&mut self, transport: Transport, addr: SocketAddr) {
        let t = Arc::new(transport);
        self.transport = Some(t.clone());
        self.replay = ReplayWindow::new();
        self.session_id += 1;
        self.shared.stats.sessions.fetch_add(1, Ordering::Relaxed);
        crate::logfile::line(format!(
            "[{}] versleutelde sessie #{} met {addr}",
            self.me, self.session_id
        ));
        self.peer_addr = Some(addr);
        self.shared.set_active(Some(Active {
            transport: t,
            peer: addr,
        }));
    }

    fn on_datagram(&mut self, pkt: &[u8], from: SocketAddr) {
        let now = self.now();
        let Ok((header, payload)) = Header::parse(pkt) else {
            return;
        };
        match header.kind {
            PacketType::Discovery => {
                if let Ok(b) = Beacon::decode(pkt) {
                    self.link.on_beacon(now, from, &b);
                }
            }
            PacketType::Handshake => self.on_handshake(payload, from),
            PacketType::Audio | PacketType::Control => {
                let Some(t) = self.transport.clone() else {
                    return;
                };
                // MAX_CONTROL_LEN (1200) > AUDIO_PLAIN_LEN (490): one buffer fits both.
                let mut plain = [0u8; MAX_CONTROL_LEN];
                let Ok(len) = t.open_checked(&mut self.replay, header.counter, payload, &mut plain)
                else {
                    self.shared.stats.rejected.fetch_add(1, Ordering::Relaxed);
                    return;
                };
                let plain = &plain[..len];
                let ok = match header.kind {
                    PacketType::Audio => self.on_audio(plain),
                    _ => self.on_control(plain),
                };
                if ok {
                    self.link.on_packet_from_peer(now, from);
                }
            }
        }
    }

    /// Keepalive, or a marked control message for the app (remote settings).
    fn on_control(&mut self, plain: &[u8]) -> bool {
        if plain.len() == CONTROL_PLAIN_LEN {
            return plain[0] == CONTROL_KEEPALIVE;
        }
        if plain.len() == AUDIO_PLAIN_LEN || !plain.starts_with(&CONTROL_MAGIC) {
            return false;
        }
        let mut q = self.shared.control_in.lock().unwrap();
        if q.len() < 32 {
            q.push_back(plain[CONTROL_MAGIC.len()..].to_vec());
        }
        true
    }

    /// Encrypts and sends a control message to the current peer.
    fn send_control(&mut self, body: &[u8]) {
        let (Some(t), Some(addr)) = (self.transport.clone(), self.peer_addr) else {
            return;
        };
        let mut plain = Vec::with_capacity(CONTROL_MAGIC.len() + body.len());
        plain.extend_from_slice(&CONTROL_MAGIC);
        plain.extend_from_slice(body);
        if plain.len() == AUDIO_PLAIN_LEN {
            // Never the same length as an audio plaintext (that is how the
            // receiver tells them apart); TOML ignores trailing whitespace.
            plain.push(b' ');
        }
        if plain.len() > MAX_CONTROL_LEN {
            crate::logfile::line(format!(
                "control-bericht te groot ({} bytes), niet verstuurd",
                plain.len()
            ));
            return;
        }
        let mut pkt = vec![0u8; HEADER_LEN + plain.len() + TAG_LEN];
        if let Ok((counter, len)) = t.seal_next(&plain, &mut pkt[HEADER_LEN..]) {
            Header {
                kind: PacketType::Control,
                counter,
            }
            .write(&mut pkt);
            self.send(&pkt[..HEADER_LEN + len], addr);
        }
    }

    fn on_audio(&mut self, plain: &[u8]) -> bool {
        let mut p = RxPacket {
            session: self.session_id,
            seq: 0,
            remote_period: 0,
            frame: [0; FRAME_SAMPLES],
        };
        let Some((seq, period)) = decode_audio_plain(plain, &mut p.frame) else {
            return false;
        };
        p.seq = seq;
        p.remote_period = period;
        let st = &self.shared.stats;
        st.received.fetch_add(1, Ordering::Relaxed);
        st.remote_period.store(period as u32, Ordering::Relaxed);
        if let Some(r) = self.ring.as_mut() {
            let _ = r.push(p);
        }
        true
    }

    fn handshake_packet(
        &self,
        write: impl FnOnce(&mut [u8]) -> Result<usize, crate::crypto::CryptoError>,
    ) -> Option<Vec<u8>> {
        let mut out = [0u8; HEADER_LEN + MAX_HANDSHAKE_LEN];
        let n = Header {
            kind: PacketType::Handshake,
            counter: 0,
        }
        .write(&mut out);
        let len = write(&mut out[n..]).ok()?;
        Some(out[..n + len].to_vec())
    }

    fn on_handshake(&mut self, payload: &[u8], from: SocketAddr) {
        let now = self.now();
        let Ok((kind, _)) = decode_handshake(payload) else {
            return;
        };
        match kind {
            HandshakeKind::PairMsg1 => {
                if !self.link.pairing_window_open(now)
                    || self.pairing.as_ref().is_some_and(|p| p.hs.is_finished())
                {
                    return;
                }
                let Ok(mut hs) = Pairing::responder(&self.identity) else {
                    return;
                };
                if hs.read_message(payload).is_err() {
                    return;
                }
                let Some(pkt) = self.handshake_packet(|o| hs.write_message(o)) else {
                    return;
                };
                self.send(&pkt, from);
                self.pairing = Some(PairingState {
                    hs,
                    addr: from,
                    initiator: false,
                    last_sent: pkt,
                    sent_at: Instant::now(),
                    resends: 0,
                });
            }
            HandshakeKind::PairMsg2 | HandshakeKind::PairMsg3 => {
                let Some(mut p) = self.pairing.take() else {
                    return;
                };
                if p.addr != from || p.hs.read_message(payload).is_err() {
                    self.pairing = (!p.hs.is_failed()).then_some(p);
                    return;
                }
                if p.hs.is_my_turn() {
                    if let Some(pkt) = self.handshake_packet(|o| p.hs.write_message(o)) {
                        self.send(&pkt, from);
                        p.last_sent = pkt;
                        p.sent_at = Instant::now();
                    }
                }
                if p.hs.is_finished() {
                    if let (Ok(code), Ok(key)) = (p.hs.sas(), p.hs.remote_static()) {
                        let fingerprint = fp_of(&key);
                        self.shared
                            .with_state(|s| s.pairing = PairingUi::Confirm { code, fingerprint });
                    }
                }
                self.pairing = Some(p);
            }
            HandshakeKind::SessionMsg1 => {
                let Some(key) = self.paired else { return };
                let Ok(mut hs) = SessionHandshake::responder(&self.identity, &key) else {
                    return;
                };
                if hs.read_message(payload).is_err() {
                    return;
                }
                let Some(pkt) = self.handshake_packet(|o| hs.write_message(o)) else {
                    return;
                };
                self.send(&pkt, from);
                if let Ok(t) = hs.into_transport() {
                    self.pending_session = None;
                    self.activate(t, from);
                    self.link.on_session_established(now, fp_of(&key), from);
                }
            }
            HandshakeKind::SessionMsg2 => {
                let Some((mut hs, addr)) = self.pending_session.take() else {
                    return;
                };
                if addr != from || hs.read_message(payload).is_err() {
                    if !hs.is_failed() {
                        self.pending_session = Some((hs, addr));
                    }
                    return;
                }
                if let (Ok(t), Some(key)) = (hs.into_transport(), self.paired) {
                    self.activate(t, from);
                    self.link.on_session_established(now, fp_of(&key), from);
                }
            }
        }
    }

    fn on_action(&mut self, action: Action) {
        if !matches!(action, Action::SendBeacon(_) | Action::SendKeepalive { .. }) {
            crate::logfile::line(format!("[{}] link: {action:?}", self.me));
        }
        match action {
            Action::SendBeacon(b) => {
                let mut pkt = [0u8; BEACON_PACKET_LEN];
                b.encode(&mut pkt);
                for t in self.targets.clone() {
                    self.send(&pkt, t);
                }
            }
            Action::SendKeepalive { to } => {
                if let Some(t) = &self.transport {
                    let mut pkt = [0u8; HEADER_LEN + CONTROL_PLAIN_LEN + TAG_LEN];
                    if let Ok((counter, len)) =
                        t.seal_next(&[CONTROL_KEEPALIVE], &mut pkt[HEADER_LEN..])
                    {
                        Header {
                            kind: PacketType::Control,
                            counter,
                        }
                        .write(&mut pkt);
                        self.send(&pkt[..HEADER_LEN + len], to);
                    }
                }
            }
            Action::StartHandshake { addr, .. } => {
                let Some(key) = self.paired else { return };
                let Ok(mut hs) = SessionHandshake::initiator(&self.identity, &key) else {
                    return;
                };
                if let Some(pkt) = self.handshake_packet(|o| hs.write_message(o)) {
                    self.send(&pkt, addr);
                    self.pending_session = Some((hs, addr));
                }
            }
            Action::ExpectHandshake { .. } => {}
            Action::PeerLost { .. } => self.deactivate(),
            Action::PeerAddressChanged { new, .. } => {
                if let Some(t) = self.transport.clone() {
                    self.peer_addr = Some(new);
                    self.shared.set_active(Some(Active {
                        transport: t,
                        peer: new,
                    }));
                }
            }
            Action::PairingCandidate { fingerprint, addr } => {
                let busy = self.pairing.is_some();
                if !busy && crate::link::initiates_handshake(self.me, fingerprint) {
                    self.start_pairing_with(addr);
                }
            }
            Action::PairingWindowClosed => {
                let finished = self.pairing.as_ref().is_some_and(|p| p.hs.is_finished());
                if !finished {
                    self.pairing = None;
                    self.shared.with_state(|s| {
                        if s.pairing == PairingUi::Searching {
                            s.pairing = PairingUi::Expired;
                        }
                    });
                }
            }
            Action::ShowFirewallHint => self.shared.with_state(|s| s.firewall_hint = true),
            Action::ClearFirewallHint => self.shared.with_state(|s| s.firewall_hint = false),
            Action::RebindSocket => {}
            Action::StatusChanged(st) => {
                let peer = self.link.peer();
                self.shared.with_state(|s| {
                    s.link = st;
                    s.peer = peer;
                });
            }
        }
    }
}
