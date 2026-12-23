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
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, AtomicU64, Ordering};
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
use crate::gate::{self, Gate, GateState, RemoteLevel};
use crate::link::{Action, Link, LinkConfig, LinkStatus};
use crate::playout::{Playout, RenderQueue};
use crate::protocol::{
    decode_audio_plain, encode_audio_plain, foreign_beacon_version, Beacon, Fingerprint, Frame,
    Header, PacketType, AUDIO_PLAIN_LEN, BEACON_PACKET_LEN, CONTROL_KEEPALIVE, CONTROL_MAGIC,
    CONTROL_PLAIN_LEN, FRAME_SAMPLES, HEADER_LEN, MAX_CONTROL_LEN, PORT, SAMPLE_RATE,
};
use crate::roundtrip::StreamClock;
use crate::stalls::{Counters, Place, Stalls, Ticker};

/// Corner frequency of the "Bromfilter" (mic high-pass).
const HIGH_PASS_HZ: f32 = 90.0;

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
    /// Why there is no sound right now (a device could not be opened), until
    /// an [`Engine::restart_audio`] succeeds. Technical text.
    pub audio_error: Option<String>,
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
    /// See `PlayoutStats::forecast`.
    pub forecast: [crate::playout::Would; 2],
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

/// Offset that makes dBFS values positive for [`Shared::meter_peak`].
const METER_OFFSET_DB: f32 = 120.0;

/// One level-meter reading, see [`Engine::take_meter`]. dBFS (RMS).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Meter {
    pub level_db: f32,
    pub open: bool,
    pub threshold_db: f32,
    pub floor_db: f32,
}

impl Default for Meter {
    fn default() -> Self {
        Meter {
            level_db: -100.0,
            open: false,
            threshold_db: -100.0,
            floor_db: -100.0,
        }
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
    forecast: [(AtomicI32, AtomicU64); 2],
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
    stalls: Counters,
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
    gate: Mutex<GateSlot>,
    /// Gate noise floor / mic level in dBFS, as f32 bits.
    gate_floor_db: AtomicU32,
    gate_level_db: AtomicU32,
    /// Current gate open threshold, dBFS as f32 bits (level meter marker).
    gate_threshold_db: AtomicU32,
    /// Level meter: highest mic level since the last [`Engine::take_meter`],
    /// as `(dBFS + 120) * 100` (0 = nothing yet), and whether the gate was
    /// open at any moment in that time.
    meter_peak: AtomicU32,
    meter_open_seen: AtomicBool,
    /// "Bromfilter": high-pass the mic before the gate.
    high_pass: AtomicBool,
    /// Last beacon from a LocalVoice with another protocol version: that
    /// version (0 = never) and when (ns since `epoch`).
    foreign_version: AtomicU32,
    foreign_version_ns: AtomicU64,
    state: Mutex<EngineState>,
    stats: Stats,
    /// Control messages received from the peer, for the app to poll.
    control_in: Mutex<std::collections::VecDeque<Vec<u8>>>,
    /// Experiment toggles, applied when audio (re)starts.
    experiments: Mutex<crate::experiments::Experiments>,
    /// Clock for measurement timestamps (seconds since engine start).
    epoch: Instant,
    /// Round trip, this PC measuring ("A"): the audio threads inject and
    /// record while `measuring` is set. Each buffer is touched by one audio
    /// thread (`try_lock`, never waits) and by the control thread only to
    /// install or remove it.
    measuring: AtomicBool,
    measure_aborted: AtomicBool,
    measure_tx: Mutex<Option<MeasureTx>>,
    measure_rx: Mutex<Option<MeasureRx>>,
    /// Progress, published by the render thread (samples recorded) and
    /// the length to record.
    measure_recorded: AtomicU64,
    measure_len: AtomicU64,
    /// Round trip, this PC being measured ("B"): gate bypass until this
    /// moment (ns since `epoch`; 0 = off). Enforced by the capture thread
    /// itself, so it ends on time whatever the other PC or the UI do.
    remote_measure_until: AtomicU64,
    /// "Hoor jezelf": our own mic (after the gate) in our own headset until
    /// this moment (ns since `epoch`, 0 = off).
    hear_self_until: AtomicU64,
}

/// The gate plus what it had learned before a remote measurement opened it.
struct GateSlot {
    gate: Gate,
    saved: Option<GateState>,
}

impl GateSlot {
    /// Applies the measurement state for this frame: on entering the bypass
    /// it saves what the gate learned; on leaving it puts that back. Learning
    /// is frozen while either measurement runs. Never allocates.
    fn measurement(&mut self, bypass: bool, freeze: bool) {
        if bypass && self.saved.is_none() {
            self.saved = Some(self.gate.snapshot());
            self.gate.set_bypass(true);
        } else if !bypass {
            if let Some(s) = self.saved.take() {
                self.gate.restore(&s);
                self.gate.set_bypass(false);
            }
        }
        self.gate.freeze(bypass || freeze);
    }
}

/// Longest gate bypass a remote measurement can get (spec: max 10 s).
pub const MAX_REMOTE_MEASURE: Duration = Duration::from_secs(10);

/// What the capture thread sends instead of the mic during a measurement.
struct MeasureTx {
    signal: Vec<i16>,
    pos: usize,
    /// Signal offsets whose send time is recorded (chirp starts), ascending.
    marks: Vec<usize>,
    next_mark: usize,
    send_s: Vec<Option<f64>>,
    send_counter: Vec<Option<u64>>,
}

impl MeasureTx {
    /// Replaces `frame` (whose first sample has capture counter `first`)
    /// with the next part of the signal; silence after its end.
    fn inject(&mut self, frame: &mut Frame, first: u64, clock: &StreamClock) {
        for (i, s) in frame.iter_mut().enumerate() {
            if self.pos >= self.signal.len() {
                *s = 0;
                continue;
            }
            if self.marks.get(self.next_mark) == Some(&self.pos) {
                let c = first + i as u64;
                self.send_s[self.next_mark] = Some(clock.time_of(c as f64));
                self.send_counter[self.next_mark] = Some(c);
                self.next_mark += 1;
            }
            *s = self.signal[self.pos];
            self.pos += 1;
        }
    }
}

/// Incoming audio recorded during a measurement, with time markers.
struct MeasureRx {
    samples: Vec<i16>,
    written: usize,
    /// (sample index, play time s), one per render callback.
    markers: Vec<(f64, f64)>,
    n_markers: usize,
}

impl MeasureRx {
    fn record(&mut self, out: &[i16], play_s: f64) {
        if self.written >= self.samples.len() {
            return;
        }
        if self.n_markers < self.markers.len() {
            self.markers[self.n_markers] = (self.written as f64, play_s);
            self.n_markers += 1;
        }
        let n = out.len().min(self.samples.len() - self.written);
        self.samples[self.written..self.written + n].copy_from_slice(&out[..n]);
        self.written += n;
    }
}

/// What a finished measurement on this PC captured (see `roundtrip.rs`).
#[derive(Debug, Clone)]
pub struct MeasureCapture {
    /// Incoming audio (before volume), with its time base.
    pub recv: Vec<i16>,
    pub map: crate::roundtrip::TimeMap,
    /// Send time of each mark (seconds, same clock as `map`).
    pub send_s: Vec<Option<f64>>,
    /// Capture sample counter of each mark (diagnostics / harness).
    pub send_counter: Vec<Option<u64>>,
}

/// Progress of this PC's own measurement.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MeasureStatus {
    Idle,
    /// Fraction done, 0..1.
    Running(f32),
    /// Everything sent and recorded: call [`Engine::measure_take`].
    Finished,
    /// Audio restarted during the measurement.
    Aborted,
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
    /// Starts the engine. Fails only if the network side cannot start; a
    /// sound device that does not open is reported in
    /// [`EngineState::audio_error`] and can be retried with
    /// [`Engine::restart_audio`].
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
            gate: Mutex::new(GateSlot {
                gate: Gate::new(SAMPLE_RATE),
                saved: None,
            }),
            gate_floor_db: AtomicU32::new(f32_bits(-90.0)),
            gate_level_db: AtomicU32::new(f32_bits(-90.0)),
            gate_threshold_db: AtomicU32::new(f32_bits(-90.0)),
            meter_peak: AtomicU32::new(0),
            meter_open_seen: AtomicBool::new(false),
            high_pass: AtomicBool::new(false),
            foreign_version: AtomicU32::new(0),
            foreign_version_ns: AtomicU64::new(0),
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
                audio_error: None,
            }),
            stats: Stats::default(),
            control_in: Mutex::new(std::collections::VecDeque::new()),
            experiments: Mutex::new(experiments),
            epoch: Instant::now(),
            measuring: AtomicBool::new(false),
            measure_aborted: AtomicBool::new(false),
            measure_tx: Mutex::new(None),
            measure_rx: Mutex::new(None),
            measure_recorded: AtomicU64::new(0),
            measure_len: AtomicU64::new(0),
            remote_measure_until: AtomicU64::new(0),
            hear_self_until: AtomicU64::new(0),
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
        // No sound device (yet), e.g. right after logging in: keep running.
        // `audio_alive` is false, so the caller retries, and the state says
        // what is wrong.
        if let Err(e) = engine.restart_audio(backend) {
            crate::logfile::line(format!("Audio openen mislukt: {e}"));
        }
        Ok(engine)
    }

    /// (Re)opens the audio devices, e.g. after a device change. The network
    /// side and the session stay up.
    pub fn restart_audio(&self, backend: &dyn AudioBackend) -> Result<(), String> {
        let mut slot = self.audio.lock().unwrap();
        if let Some(old) = slot.take() {
            old.stop();
            // Tells the other PC that this is no hiccup.
            (self.shared.audio_seq).fetch_add(crate::jitter::RESTART_SKIP, Ordering::Relaxed);
        }
        // Spec: an audio restart aborts a round-trip measurement, on both
        // sides; the gate gets back what it had learned.
        if self.shared.measuring.swap(false, Ordering::Relaxed) {
            self.shared.measure_aborted.store(true, Ordering::Relaxed);
            crate::logfile::line("Rondetijdmeting afgebroken: audio herstart");
        }
        self.end_remote_measure();
        let (producer, consumer) = rtrb::RingBuffer::<RxPacket>::new(256);
        let _ = self.cmd.send(Cmd::NewRing(producer));
        let started = start_audio(&self.shared, &self.socket, backend, consumer);
        let error = started.as_ref().err().cloned();
        self.shared.with_state(|s| s.audio_error = error);
        *slot = Some(started?);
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
    /// "Bromfilter": high-pass the mic (~90 Hz) before the gate.
    pub fn set_high_pass(&self, on: bool) {
        self.shared.high_pass.store(on, Ordering::Relaxed);
    }

    /// "Hoor jezelf": plays what the other PC gets from our mic in our own
    /// headset for `time` (zero = stop). Works without a connection.
    pub fn hear_self(&self, time: Duration) {
        let until = if time.is_zero() {
            0
        } else {
            self.now_ns() + time.as_nanos() as u64
        };
        self.shared.hear_self_until.store(until, Ordering::Relaxed);
    }

    pub fn hearing_self(&self) -> bool {
        self.now_ns() < self.shared.hear_self_until.load(Ordering::Relaxed)
    }

    /// Level meter reading since the previous call (peak level, whether the
    /// gate opened, current threshold and noise floor). Meant for one
    /// reader: the app's control thread.
    pub fn take_meter(&self) -> Meter {
        let sh = &self.shared;
        let peak = sh.meter_peak.swap(0, Ordering::Relaxed);
        let open = sh.meter_open_seen.swap(false, Ordering::Relaxed);
        let db = |a: &AtomicU32| f32::from_bits(a.load(Ordering::Relaxed));
        Meter {
            level_db: if peak == 0 {
                db(&sh.gate_level_db)
            } else {
                peak as f32 / 100.0 - METER_OFFSET_DB
            },
            open: open || sh.gate_open.load(Ordering::Relaxed),
            threshold_db: db(&sh.gate_threshold_db),
            floor_db: db(&sh.gate_floor_db),
        }
    }

    /// What came late since the previous call (one reader, like
    /// [`Engine::take_meter`]).
    pub fn take_stalls(&self) -> Stalls {
        self.shared.stats.stalls.take()
    }

    /// A LocalVoice with another protocol version was heard in the last
    /// 10 s: its version. Such a PC can never connect to this one.
    pub fn version_mismatch(&self) -> Option<u8> {
        let v = self.shared.foreign_version.load(Ordering::Relaxed);
        let at = self.shared.foreign_version_ns.load(Ordering::Relaxed);
        (v != 0 && self.now_ns().saturating_sub(at) < 10_000_000_000).then_some(v as u8)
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
            forecast: [0, 1].map(|i| crate::playout::Would {
                headroom: s.forecast[i].0.load(Ordering::Relaxed),
                dry: l(&s.forecast[i].1),
            }),
            stalled: l(&s.stalled),
        }
    }

    fn now_ns(&self) -> u64 {
        self.shared.epoch.elapsed().as_nanos() as u64
    }

    /// Starts measuring the round trip from this PC: from the next capture
    /// frame on, `signal` replaces the mic in the outgoing audio (after the
    /// gate, before encryption), and `record_len` samples of incoming audio
    /// are recorded. `marks` are signal offsets whose send times are noted.
    /// All buffers are allocated here, not in the audio threads.
    pub fn measure_begin(&self, signal: Vec<i16>, marks: Vec<usize>, record_len: usize) {
        self.measure_cancel();
        let n = marks.len();
        *self.shared.measure_tx.lock().unwrap() = Some(MeasureTx {
            signal,
            pos: 0,
            marks,
            next_mark: 0,
            send_s: vec![None; n],
            send_counter: vec![None; n],
        });
        *self.shared.measure_rx.lock().unwrap() = Some(MeasureRx {
            samples: vec![0; record_len],
            written: 0,
            // One marker per render callback; 0.5 ms periods would still fit.
            markers: vec![(0.0, 0.0); record_len / 24 + 16],
            n_markers: 0,
        });
        self.shared.measure_recorded.store(0, Ordering::Relaxed);
        self.shared
            .measure_len
            .store(record_len as u64, Ordering::Relaxed);
        self.shared.measure_aborted.store(false, Ordering::Relaxed);
        self.shared.measuring.store(true, Ordering::Release);
    }

    pub fn measure_status(&self) -> MeasureStatus {
        let sh = &self.shared;
        if sh.measure_aborted.load(Ordering::Relaxed) {
            return MeasureStatus::Aborted;
        }
        if !sh.measuring.load(Ordering::Acquire) {
            return MeasureStatus::Idle;
        }
        let rec = sh.measure_recorded.load(Ordering::Relaxed);
        let len = sh.measure_len.load(Ordering::Relaxed).max(1);
        if rec >= len {
            MeasureStatus::Finished
        } else {
            MeasureStatus::Running(rec as f32 / len as f32)
        }
    }

    /// Ends this PC's measurement and returns what was captured.
    pub fn measure_take(&self) -> Option<MeasureCapture> {
        let sh = &self.shared;
        sh.measuring.store(false, Ordering::Release);
        let tx = sh.measure_tx.lock().unwrap().take()?;
        let rx = sh.measure_rx.lock().unwrap().take()?;
        let mut samples = rx.samples;
        samples.truncate(rx.written);
        Some(MeasureCapture {
            recv: samples,
            map: crate::roundtrip::TimeMap::from_points(rx.markers[..rx.n_markers].to_vec()),
            send_s: tx.send_s,
            send_counter: tx.send_counter,
        })
    }

    /// Stops this PC's measurement (if any) and drops its buffers.
    pub fn measure_cancel(&self) {
        let sh = &self.shared;
        sh.measuring.store(false, Ordering::Release);
        sh.measure_aborted.store(false, Ordering::Relaxed);
        *sh.measure_tx.lock().unwrap() = None;
        *sh.measure_rx.lock().unwrap() = None;
    }

    /// The other PC measures: pass our mic ungated (and freeze the gate's
    /// learning) for at most `max` (capped at [`MAX_REMOTE_MEASURE`]). Ends
    /// by itself at that time, on [`end_remote_measure`](Self::end_remote_measure),
    /// on link loss / a new session, an audio restart and engine stop.
    pub fn begin_remote_measure(&self, max: Duration) {
        let until = self.now_ns() + max.min(MAX_REMOTE_MEASURE).as_nanos() as u64;
        self.shared
            .remote_measure_until
            .store(until.max(1), Ordering::Relaxed);
    }

    /// Ends the remote measurement now and restores the gate.
    pub fn end_remote_measure(&self) {
        self.shared.remote_measure_until.store(0, Ordering::Relaxed);
        // The capture thread restores on its next frame; do it here too in
        // case it is not running (device gone).
        let mut slot = self.shared.gate.lock().unwrap_or_else(|e| e.into_inner());
        let freeze = self.shared.measuring.load(Ordering::Relaxed);
        slot.measurement(false, freeze);
    }

    /// True while the other PC's measurement keeps our gate open.
    pub fn remote_measure_active(&self) -> bool {
        let until = self.shared.remote_measure_until.load(Ordering::Relaxed);
        until != 0 && self.now_ns() < until
    }

    /// Whether the gate is bypassed right now (diagnostics, tests).
    pub fn gate_bypassed(&self) -> bool {
        let slot = self.shared.gate.lock().unwrap_or_else(|e| e.into_inner());
        slot.gate.is_bypassed()
    }

    /// What the gate has learned (diagnostics, tests).
    pub fn gate_snapshot(&self) -> GateState {
        let slot = self.shared.gate.lock().unwrap_or_else(|e| e.into_inner());
        slot.gate.snapshot()
    }

    pub fn stop(mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.shared.remote_measure_until.store(0, Ordering::Relaxed);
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
    // Round-trip timestamps: capture sample counter -> time (see roundtrip.rs).
    let mut clock = StreamClock::default();
    let mut counter = 0u64;
    let mut hp = crate::filter::HighPass::new(HIGH_PASS_HZ, SAMPLE_RATE);
    let mut hp_on = false;
    let mut mute_gain = if shared.muted.load(Ordering::Relaxed) {
        0.0
    } else {
        1.0
    };
    // "Hoor jezelf": from the capture to the render thread.
    let (mut self_tx, self_rx) = rtrb::RingBuffer::<i16>::new(SelfVoice::CAPACITY);
    let short_clicks = shared.experiments.lock().unwrap().short_clicks;
    let mut denoiser = (shared.experiments.lock().unwrap())
        .noise_expander
        .then(|| crate::denoise::Denoiser::new(SAMPLE_RATE));
    let mut ticker = Ticker::default();
    let capture_cb = Box::new(move |mut mono: &[i16], period: u32| {
        let period = period.min(u16::MAX as u32) as u16;
        let now = sh.epoch.elapsed();
        ticker.tick(now, samples(period as usize), Place::Mic, &sh.stats.stalls);
        // The last sample of this buffer was taken just now.
        clock.update(
            now.as_secs_f64(),
            (counter + mono.len() as u64) as f64 - 1.0,
        );
        let until = sh.remote_measure_until.load(Ordering::Relaxed);
        let bypass = until != 0 && (now.as_nanos() as u64) < until;
        let measuring = sh.measuring.load(Ordering::Acquire);
        while !mono.is_empty() {
            let n = (FRAME_SAMPLES - filled).min(mono.len());
            frame[filled..filled + n].copy_from_slice(&mono[..n]);
            filled += n;
            counter += n as u64;
            mono = &mono[n..];
            if filled < FRAME_SAMPLES {
                continue;
            }
            filled = 0;
            // "Bromfilter" before the gate, so rumble and fan noise neither
            // reach the other PC nor keep the gate open.
            if sh.high_pass.load(Ordering::Relaxed) {
                if !hp_on {
                    hp.reset();
                    hp_on = true;
                }
                hp.process(&mut frame);
            } else {
                hp_on = false;
            }
            // The gate lives in `Shared` so what it learned (noise floor,
            // bleed ratio) survives audio restarts. Only this thread locks it
            // (the previous capture thread has stopped; the control thread
            // only when a measurement ends), so it practically never waits.
            let mut slot = sh.gate.lock().unwrap_or_else(|e| e.into_inner());
            slot.measurement(bypass, measuring);
            let gate = &mut slot.gate;
            gate.set_sensitivity(f32::from_bits(sh.sensitivity.load(Ordering::Relaxed)));
            gate.set_remote_level(sh.remote_level.load());
            gate.set_short_clicks(short_clicks);
            let raw = frame;
            gate.process(&mut frame);
            if let Some(d) = denoiser.as_mut().filter(|_| !bypass) {
                d.process(&raw, &mut frame);
            }
            sh.gate_open.store(gate.is_open(), Ordering::Relaxed);
            sh.gate_floor_db
                .store(f32_bits(gate.floor_db()), Ordering::Relaxed);
            let level = gate.level_db();
            sh.gate_level_db.store(f32_bits(level), Ordering::Relaxed);
            sh.gate_threshold_db
                .store(f32_bits(gate.threshold_db()), Ordering::Relaxed);
            let code = ((level + METER_OFFSET_DB).max(0.01) * 100.0) as u32;
            sh.meter_peak.fetch_max(code, Ordering::Relaxed);
            if gate.is_open() {
                sh.meter_open_seen.store(true, Ordering::Relaxed);
            }
            drop(slot);
            if (now.as_nanos() as u64) < sh.hear_self_until.load(Ordering::Relaxed) {
                for s in &frame {
                    let _ = self_tx.push(*s); // full: the headset stands still
                }
            }
            // Fades over this one frame: muting mid-word must not click.
            let gain = if sh.muted.load(Ordering::Relaxed) {
                0.0
            } else {
                1.0
            };
            fade(&mut frame, std::mem::replace(&mut mute_gain, gain), gain);
            if measuring {
                // Never waits: if the control thread holds it (install or
                // removal), this frame simply carries the mic.
                if let Ok(mut g) = sh.measure_tx.try_lock() {
                    if let Some(tx) = g.as_mut() {
                        tx.inject(&mut frame, counter - FRAME_SAMPLES as u64, &clock);
                    }
                }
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
    let mut limiter = Limiter::default();
    let mut self_voice = SelfVoice::new(self_rx);
    let mut queue = RenderQueue::new();
    let mut clock = StreamClock::default();
    let mut counter = 0u64;
    let mut ticker = Ticker::default();
    let render_cb = Box::new(move |out: &mut [i16], padding: u32, period: u32| {
        let render_period = period as usize;
        let now = sh.epoch.elapsed();
        ticker.tick(
            now,
            samples(render_period),
            Place::Headset,
            &sh.stats.stalls,
        );
        // Exclusive mode: padding 0 and a buffer of exactly one period,
        // which the device starts playing one period from now.
        let exclusive = padding == 0 && out.len() == render_period;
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
        // Round trip: when will out[0] be heard? Record it (before volume).
        let ahead = padding as usize + if exclusive { render_period } else { 0 };
        let play_s = sh.epoch.elapsed().as_secs_f64() + ahead as f64 / SAMPLE_RATE as f64;
        clock.update(play_s, counter as f64);
        if sh.measuring.load(Ordering::Acquire) {
            if let Ok(mut g) = sh.measure_rx.try_lock() {
                if let Some(rx) = g.as_mut() {
                    rx.record(out, clock.time_of(counter as f64));
                    sh.measure_recorded
                        .store(rx.written as u64, Ordering::Relaxed);
                }
            }
        }
        counter += want as u64;
        let vol = f32::from_bits(sh.volume.load(Ordering::Relaxed));
        sh.remote_level
            .store(level_then_volume(out, vol, &mut limiter));
        // The local mute beep is mixed in after measuring the remote level,
        // so it never counts as "the other person talking".
        match sh.beep.swap(0, Ordering::Relaxed) {
            1 => beep.start(440.0),
            2 => beep.start(880.0),
            _ => {}
        }
        beep.mix(out);
        let hear = sh.hear_self_until.load(Ordering::Relaxed);
        self_voice.mix(out, (sh.epoch.elapsed().as_nanos() as u64) < hear);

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
        for (to, w) in st.forecast.iter().zip(&ps.forecast) {
            to.0.store(w.headroom, Ordering::Relaxed);
            to.1.store(w.dry, Ordering::Relaxed);
        }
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

/// Time that `n` samples take.
fn samples(n: usize) -> Duration {
    Duration::from_micros(n as u64 * 1_000_000 / SAMPLE_RATE as u64)
}

/// Applies the volume to `out` and returns the level it had *before* that:
/// the gate's reference for the other person's voice in our mic. That voice
/// comes through the room, so turning her down here does not make it softer
/// (measured after the volume, ducking faded out with the slider).
///
/// A moved slider is followed gradually over `out`; block by block it
/// crackles.
fn level_then_volume(out: &mut [i16], vol: f32, limiter: &mut Limiter) -> f32 {
    let level = gate::rms(out);
    let from = limiter.volume.replace(vol).unwrap_or(vol);
    if (vol - 1.0).abs() > 1e-3 || from != vol {
        let step = (vol - from) / out.len().max(1) as f32;
        for (i, s) in out.iter_mut().enumerate() {
            let vol = from + step * (i + 1) as f32;
            *s = limiter.step(*s as f32 * vol) as i16;
        }
    }
    level
}

/// Gain that goes from `from` to `to` over `frame`.
fn fade(frame: &mut [i16], from: f32, to: f32) {
    if from == 1.0 && to == 1.0 {
        return;
    }
    let step = (to - from) / frame.len().max(1) as f32;
    for (i, s) in frame.iter_mut().enumerate() {
        *s = (*s as f32 * (from + step * (i + 1) as f32)) as i16;
    }
}

/// Keeps a volume above 100 % from clipping: a shout is turned down instead
/// of cut off (which crackles). No delay: the gain follows the peaks at once
/// and recovers in about 0.1 s.
#[derive(Default)]
struct Limiter {
    peak: f32,
    /// Volume at the end of the previous block.
    volume: Option<f32>,
}

impl Limiter {
    /// -1 dBFS.
    const CEILING: f32 = 29_200.0;
    /// Per sample; e-fold in 100 ms.
    const RELEASE: f32 = 1.0 - 1.0 / (0.1 * SAMPLE_RATE as f32);

    #[inline]
    fn step(&mut self, x: f32) -> f32 {
        self.peak = (self.peak * Self::RELEASE).max(x.abs());
        if self.peak > Self::CEILING {
            x * Self::CEILING / self.peak
        } else {
            x
        }
    }
}

/// "Hoor jezelf": our own mic on its way to our own headset. A plain queue:
/// the two devices drift apart about 1 ms in the seconds this lasts.
struct SelfVoice {
    rx: rtrb::Consumer<i16>,
    playing: bool,
}

impl SelfVoice {
    /// 200 ms.
    const CAPACITY: usize = SAMPLE_RATE as usize / 5;
    /// Kept in hand on top of one render period: 12 ms, for a mic that
    /// delivers every 10 ms.
    const RESERVE: usize = SAMPLE_RATE as usize * 12 / 1000;

    fn new(rx: rtrb::Consumer<i16>) -> Self {
        SelfVoice { rx, playing: false }
    }

    fn mix(&mut self, out: &mut [i16], on: bool) {
        let have = self.rx.slots();
        if !on {
            self.playing = false;
            if let Ok(old) = self.rx.read_chunk(have) {
                old.commit_all();
            }
            return;
        }
        self.playing = if self.playing {
            have >= out.len()
        } else {
            have >= out.len() + Self::RESERVE
        };
        if self.playing {
            for (o, s) in out
                .iter_mut()
                .zip(std::iter::from_fn(|| self.rx.pop().ok()))
            {
                *o = o.saturating_add(s);
            }
        }
    }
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
    /// Session the peer asked for while another one is live. Takes over at
    /// the first packet that decrypts with it: an old, recorded handshake
    /// message must not end a working session.
    candidate: Option<(Transport, SocketAddr)>,
    transport: Option<Arc<Transport>>,
    replay: ReplayWindow,
    session_id: u64,
    peer_addr: Option<SocketAddr>,
    ticker: Ticker,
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
            candidate: None,
            transport: None,
            replay: ReplayWindow::new(),
            session_id: 0,
            peer_addr: None,
            ticker: Ticker::default(),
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
        // The receive timeout only changes when the next link deadline
        // does: skip the setsockopt syscall otherwise (1000+ packets/s).
        let mut timeout = Duration::ZERO;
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
            // Round up to whole milliseconds (the socket's resolution), so a
            // deadline that moves by microseconds does not count as a change.
            let wait = Duration::from_millis(wait.as_micros().div_ceil(1000) as u64);
            if wait != timeout && self.socket.set_read_timeout(Some(wait)).is_ok() {
                timeout = wait;
            }
            match self.socket.recv_from(&mut buf) {
                Ok((n, from)) => self.on_datagram(&buf[..n], from),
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
        self.candidate = None;
        self.peer_addr = None;
        self.shared.set_active(None);
        self.shared.remote_level.store(0.0);
        // Link lost: a remote measurement ends with it (capture restores).
        self.shared.remote_measure_until.store(0, Ordering::Relaxed);
    }

    fn activate(&mut self, transport: Transport, addr: SocketAddr) {
        let t = Arc::new(transport);
        self.transport = Some(t.clone());
        self.candidate = None;
        // New session: whatever the old one asked for is over.
        self.shared.remote_measure_until.store(0, Ordering::Relaxed);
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
            if let Some(v) = foreign_beacon_version(pkt) {
                let sh = &self.shared;
                sh.foreign_version.store(v as u32, Ordering::Relaxed);
                sh.foreign_version_ns
                    .store(sh.epoch.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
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
                    if self.promote_candidate(header.counter, payload) {
                        return self.on_datagram(pkt, from);
                    }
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

    /// Switches to the waiting session if this packet belongs to it.
    fn promote_candidate(&mut self, counter: u64, payload: &[u8]) -> bool {
        let mut plain = [0u8; MAX_CONTROL_LEN];
        let proven = self.candidate.as_ref().is_some_and(|(t, _)| {
            t.open_checked(&mut ReplayWindow::new(), counter, payload, &mut plain)
                .is_ok()
        });
        if !proven {
            return false;
        }
        let (Some((t, addr)), Some(key)) = (self.candidate.take(), self.paired) else {
            return false;
        };
        self.activate(t, addr);
        let now = self.now();
        self.link.on_session_established(now, fp_of(&key), addr);
        true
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
        let now = self.shared.epoch.elapsed();
        (self.ticker).tick(now, samples(period as usize), Place::Packets, &st.stalls);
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
                    if self.transport.is_some() {
                        self.candidate = Some((t, from));
                        return;
                    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(n: usize, amp: f32) -> Vec<i16> {
        (0..n)
            .map(|i| (amp * 32767.0 * (i as f32 * 0.05).sin()) as i16)
            .collect()
    }

    /// Restarting our sound jumps ahead in the sequence numbers, further than
    /// the other PC's buffer reaches; see [`crate::jitter::RESTART_SKIP`].
    #[test]
    fn an_audio_restart_skips_sequence_numbers() {
        use crate::audio::sim::{Signal, SimBackend, SimDevice};
        struct Silence;
        impl Signal for Silence {
            fn generate(&mut self, _: u64, out: &mut [i16]) {
                out.fill(0);
            }
        }
        let dev = |n| SimDevice::new(n, 144, 0.0);
        let be = SimBackend::new(dev("mic"), dev("out"), Box::new(Silence));
        let cfg = EngineConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            beacon_targets: vec![],
            advertise_port: None,
            paired_peer: None,
            volume: 1.0,
            sensitivity: 0.0,
        };
        let engine = Engine::start(cfg, Identity::generate().unwrap(), &be).unwrap();
        let seq = || engine.shared.audio_seq.load(Ordering::Relaxed);
        // Not connected: nothing is sent, so nothing else counts.
        assert_eq!(seq(), 0, "the first start is no restart");
        engine.restart_audio(&be).unwrap();
        assert_eq!(seq(), crate::jitter::RESTART_SKIP);
        assert!(seq() > crate::jitter::SLOTS as u64);
        engine.stop();
    }

    /// The capture thread's per-frame logic for a remote measurement: the
    /// gate state after the bypass equals the snapshot taken when it began.
    #[test]
    fn remote_measurement_restores_gate_snapshot() {
        let mut slot = GateSlot {
            gate: Gate::new(SAMPLE_RATE),
            saved: None,
        };
        // Learn something first: quiet room, then the partner talking.
        let mut quiet = vec![3i16; 48_000 * 6];
        for (i, s) in quiet.iter_mut().enumerate() {
            *s = ((i * 7919) % 41) as i16 - 20;
        }
        for c in quiet.chunks_mut(FRAME_SAMPLES) {
            slot.measurement(false, false);
            slot.gate.process(c);
        }
        let before = slot.gate.snapshot();

        let mut loud = tone(48_000 * 7, 0.4);
        let orig = loud.clone();
        for c in loud.chunks_mut(FRAME_SAMPLES) {
            slot.measurement(true, false);
            slot.gate.set_remote_level(0.3);
            slot.gate.process(c);
        }
        assert_eq!(loud, orig, "bypassed gate must pass the chirps untouched");
        assert!(slot.gate.is_frozen() && slot.gate.is_bypassed());
        assert_eq!(slot.saved.as_ref(), Some(&before));

        slot.measurement(false, false);
        assert_eq!(slot.gate.snapshot(), before);
        assert!(slot.saved.is_none() && !slot.gate.is_bypassed() && !slot.gate.is_frozen());

        // Own measurement (A side): frozen, not bypassed, nothing saved.
        slot.measurement(false, true);
        assert!(slot.gate.is_frozen() && !slot.gate.is_bypassed() && slot.saved.is_none());
    }

    #[test]
    fn ducking_reference_ignores_the_volume_slider() {
        let quiet = tone(480, 0.45);
        let full = level_then_volume(&mut quiet.clone(), 1.0, &mut Limiter::default());
        assert!(full > 0.3);
        for vol in [0.0, 0.25, 2.0] {
            let mut out = quiet.clone();
            assert_eq!(
                level_then_volume(&mut out, vol, &mut Limiter::default()),
                full
            );
            let after = gate::rms(&out);
            assert!((after - (full * vol).min(1.0)).abs() < 0.05 * (1.0 + vol));
        }
    }

    /// Muting and moving the volume slider while someone talks: no steps.
    #[test]
    fn mute_and_volume_do_not_click() {
        let sine: Vec<i16> = (0..4800)
            .map(|i| (9000.0 * (i as f64 * 0.0271 + 1.0).sin()) as i16)
            .collect();
        let steepest = |x: &[i16]| {
            (x.windows(2).map(|w| (w[1] as i32 - w[0] as i32).abs()))
                .max()
                .unwrap()
        };
        let normal = steepest(&sine);
        let (mut out, mut gain) = (sine.clone(), 1.0);
        for (n, f) in out.chunks_mut(FRAME_SAMPLES).enumerate() {
            let want = if (n / 10) % 2 == 1 { 0.0 } else { 1.0 };
            fade(f, std::mem::replace(&mut gain, want), want);
        }
        assert!(out[11 * 48..20 * 48].iter().all(|s| *s == 0), "muted");
        assert_eq!(out[21 * 48..30 * 48], sine[21 * 48..30 * 48], "untouched");
        let muting = steepest(&out);
        let (mut out, mut limiter) = (sine.clone(), Limiter::default());
        for (n, f) in out.chunks_mut(144).enumerate() {
            level_then_volume(f, [1.0, 0.8, 0.5, 0.3, 0.6][n % 5], &mut limiter);
        }
        let volume = steepest(&out);
        println!("normal {normal}, muting {muting}, volume {volume}");
        assert!(muting < normal * 2 && volume < normal * 2);
    }

    /// Share of a filtered-out sine that is left over (distortion).
    fn distortion(x: &[i16]) -> f64 {
        let (mut a, mut b, mut total) = (0.0, 0.0, 0.0);
        for (i, s) in x.iter().enumerate() {
            let (sin, cos) = (std::f64::consts::TAU * i as f64 / 100.0).sin_cos();
            a += *s as f64 * sin;
            b += *s as f64 * cos;
            total += (*s as f64).powi(2);
        }
        let own = (a * a + b * b) * 2.0 / x.len() as f64;
        ((total - own).max(0.0) / total).sqrt()
    }

    #[test]
    fn loud_voice_above_100_percent_is_turned_down_not_clipped() {
        let sine = |amp: f64| -> Vec<i16> {
            (0..48_000)
                .map(|i| (amp * (std::f64::consts::TAU * i as f64 / 100.0).sin()) as i16)
                .collect()
        };
        let mut out = sine(20_000.0);
        level_then_volume(&mut out, 2.0, &mut Limiter::default());
        let clipped: Vec<i16> = sine(20_000.0).iter().map(|s| s.saturating_mul(2)).collect();
        let (new, old) = (distortion(&out[4800..]), distortion(&clipped[4800..]));
        println!(
            "distortion {:.2} %, clipping {:.1} %",
            new * 100.0,
            old * 100.0
        );
        assert!(new < 0.01 && old > 0.05);
        assert!(out.iter().all(|s| s.unsigned_abs() <= 29_201));
        // Not loud: exactly the volume asked for.
        let mut out = sine(5_000.0);
        level_then_volume(&mut out, 2.0, &mut Limiter::default());
        assert!(out.iter().zip(sine(5_000.0)).all(|(o, s)| *o == s * 2));
    }

    #[test]
    fn measure_tx_injects_and_timestamps_marks() {
        let mut clock = StreamClock::default();
        clock.update(1.0, 0.0);
        let mut tx = MeasureTx {
            signal: (1..=100).collect(),
            pos: 0,
            marks: vec![0, 50],
            next_mark: 0,
            send_s: vec![None; 2],
            send_counter: vec![None; 2],
        };
        let mut sent = Vec::new();
        for k in 0..3u64 {
            let mut f: Frame = [7; FRAME_SAMPLES];
            tx.inject(&mut f, 480 + k * FRAME_SAMPLES as u64, &clock);
            sent.extend_from_slice(&f);
        }
        assert_eq!(&sent[..100], &(1..=100).collect::<Vec<i16>>()[..]);
        assert!(sent[100..].iter().all(|s| *s == 0));
        assert_eq!(tx.send_counter, vec![Some(480), Some(530)]);
        let t = tx.send_s[1].unwrap();
        assert!((t - (1.0 + 530.0 / 48_000.0)).abs() < 1e-9);
    }

    #[test]
    fn measure_rx_records_with_markers_and_stops_when_full() {
        let mut rx = MeasureRx {
            samples: vec![0; 1000],
            written: 0,
            markers: vec![(0.0, 0.0); 3],
            n_markers: 0,
        };
        rx.record(&[1; 480], 2.0);
        rx.record(&[2; 480], 2.01);
        rx.record(&[3; 480], 2.02);
        rx.record(&[4; 480], 2.03);
        assert_eq!(rx.written, 1000);
        assert_eq!(rx.n_markers, 3);
        assert_eq!(rx.markers[2], (960.0, 2.02));
        assert_eq!(rx.samples[999], 3);
    }
}
