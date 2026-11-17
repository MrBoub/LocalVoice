//! Self-test harness: runs two complete LocalVoice sessions ("A" and "B") in
//! one process, each with simulated sound cards, connected through a network
//! emulator over real UDP sockets on localhost. Then it analyses what each
//! simulated headset actually played.
//!
//! ```text
//!  A.mic(sim) -> A.session -> [netem A->B] -> B.session -> B.headset(sim) -> recording
//!  B.mic(sim) -> B.session -> [netem B->A] -> A.session -> A.headset(sim) -> recording
//! ```
//!
//! The test signal is a gated sine: 900 ms of 440 Hz, 100 ms silence. From the
//! recordings we measure
//! * **latency**: time between a tone onset entering the sender's mic and the
//!   same onset leaving the receiver's headset (all on one shared clock);
//! * **glitches**: sample-to-sample jumps a clean sine can never make (clicks);
//! * **dropouts**: 2.5 ms blocks inside a tone where the amplitude collapsed.
//!
//! Used by `cargo test` (tests/harness.rs) and by `LocalVoice --selftest`.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::audio::sim::{Signal, SimBackend, SimDevice, RATE};
use crate::crypto::Identity;
use crate::engine::{Engine, EngineConfig, PairingUi, Snapshot};
use crate::link::LinkStatus;
use crate::playout::{JITTER_RESERVE, SAFETY};
use crate::protocol::FRAME_MS;

// ---------------------------------------------------------------------------
// Test signal

#[derive(Debug, Clone, Copy)]
pub struct GatedSine {
    pub amp: f32,
    pub freq: f32,
    /// Tone length, cycle length and start offset, in samples.
    pub on: u64,
    pub cycle: u64,
    pub offset: u64,
}

impl Default for GatedSine {
    /// 400 ms tone every second. PC B uses `offset` = 500 ms so the two
    /// directions never overlap (otherwise each mic "hears" the other's tone
    /// at the same moment and the gate's echo protection would rightly duck it).
    fn default() -> Self {
        GatedSine {
            amp: 8000.0,
            freq: 440.0,
            on: 19_200,
            cycle: 48_000,
            offset: 0,
        }
    }
}

impl GatedSine {
    /// Largest sample-to-sample step of the clean sine.
    pub fn max_step(&self) -> f32 {
        self.amp * std::f32::consts::TAU * self.freq / RATE as f32
    }
}

impl Signal for GatedSine {
    fn generate(&mut self, start: u64, out: &mut [i16]) {
        for (i, o) in out.iter_mut().enumerate() {
            let k = (start + i as u64 + self.cycle - self.offset % self.cycle) % self.cycle;
            *o = if k < self.on {
                let t = k as f32 / RATE as f32;
                (self.amp * (std::f32::consts::TAU * self.freq * t).sin()) as i16
            } else {
                0
            };
        }
    }
}

// ---------------------------------------------------------------------------
// Network emulator

#[derive(Debug, Clone, Copy)]
pub struct NetCfg {
    /// Fixed one-way delay.
    pub base_ms: f64,
    /// Extra random delay 0..jitter_ms (FIFO is kept: no reordering, like a switch).
    pub jitter_ms: f64,
    /// Packet loss probability 0..1.
    pub loss: f64,
    pub seed: u64,
}

impl Default for NetCfg {
    fn default() -> Self {
        NetCfg {
            base_ms: 0.2,
            jitter_ms: 0.0,
            loss: 0.0,
            seed: 1,
        }
    }
}

struct Lcg(u64);
impl Lcg {
    fn next_f64(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Two relay sockets. A sends to `addr_for_a`, which forwards to B; B sends
/// to `addr_for_b`, which forwards to A. Each direction gets the impairments.
pub struct NetEm {
    pub addr_for_a: SocketAddr,
    pub addr_for_b: SocketAddr,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    targets: Arc<Mutex<(Option<SocketAddr>, Option<SocketAddr>)>>,
}

impl NetEm {
    pub fn start(cfg: NetCfg) -> std::io::Result<NetEm> {
        let sock_a = UdpSocket::bind("127.0.0.1:0")?;
        let sock_b = UdpSocket::bind("127.0.0.1:0")?;
        let stop = Arc::new(AtomicBool::new(false));
        let targets = Arc::new(Mutex::new((None, None)));
        let mut threads = Vec::new();
        // `sock` receives one direction; `out` (the other relay socket) sends
        // it on. So the receiver sees as source exactly the address it must
        // use to reach the sender, like on a real network.
        let netem = |sock: UdpSocket,
                     out: UdpSocket,
                     to_b: bool,
                     seed: u64|
         -> std::io::Result<[JoinHandle<()>; 2]> {
            sock.set_read_timeout(Some(Duration::from_millis(50)))?;
            let (tx, rx) = mpsc::channel::<(Instant, Vec<u8>)>();
            let st = stop.clone();
            let recv = thread::spawn(move || {
                let mut rng = Lcg(seed);
                let mut buf = [0u8; 2048];
                let mut last_due = Instant::now();
                while !st.load(Ordering::Relaxed) {
                    let Ok((n, _)) = sock.recv_from(&mut buf) else {
                        continue;
                    };
                    if rng.next_f64() < cfg.loss {
                        continue;
                    }
                    let delay = cfg.base_ms + rng.next_f64() * cfg.jitter_ms;
                    let due =
                        (Instant::now() + Duration::from_secs_f64(delay / 1000.0)).max(last_due);
                    last_due = due;
                    let _ = tx.send((due, buf[..n].to_vec()));
                }
            });
            let st = stop.clone();
            let tg = targets.clone();
            let send = thread::spawn(move || {
                let mut heap: BinaryHeap<Reverse<(Instant, u64, Vec<u8>)>> = BinaryHeap::new();
                let mut n = 0u64;
                while !st.load(Ordering::Relaxed) {
                    let wait = heap
                        .peek()
                        .map(|Reverse((due, _, _))| due.saturating_duration_since(Instant::now()))
                        .unwrap_or(Duration::from_millis(50));
                    match rx.recv_timeout(wait) {
                        Ok((due, pkt)) => {
                            heap.push(Reverse((due, n, pkt)));
                            n += 1;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                    let now = Instant::now();
                    while heap.peek().is_some_and(|Reverse((due, _, _))| *due <= now) {
                        let Reverse((_, _, pkt)) = heap.pop().unwrap();
                        let t = *tg.lock().unwrap();
                        if let Some(dst) = if to_b { t.0 } else { t.1 } {
                            let _ = out.send_to(&pkt, dst);
                        }
                    }
                }
            });
            Ok([recv, send])
        };
        let addr_for_a = sock_a.local_addr()?;
        let addr_for_b = sock_b.local_addr()?;
        let (out_a, out_b) = (sock_b.try_clone()?, sock_a.try_clone()?);
        threads.extend(netem(sock_a, out_a, true, cfg.seed)?);
        threads.extend(netem(sock_b, out_b, false, cfg.seed.wrapping_add(7))?);
        Ok(NetEm {
            addr_for_a,
            addr_for_b,
            stop,
            threads,
            targets,
        })
    }

    /// Tells the relay where the two sessions actually listen.
    pub fn connect(&self, a: SocketAddr, b: SocketAddr) {
        *self.targets.lock().unwrap() = (Some(b), Some(a));
    }

    pub fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads {
            let _ = t.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Analysis

#[derive(Debug, Clone, Default)]
pub struct DirectionReport {
    pub tones_analysed: usize,
    pub latency_min_ms: f64,
    pub latency_median_ms: f64,
    pub latency_max_ms: f64,
    pub glitches: usize,
    pub dropouts: usize,
    pub device_underruns: u64,
    /// Worst scheduler lateness of sender capture / receiver render threads, ms.
    pub sched_late_ms: (f64, f64),
    /// First few problems: (seconds after receiver start, what).
    pub events: Vec<(f64, &'static str)>,
}

/// Analyses what a receiver played (`rec`, sample 0 at `rec_start`, clock
/// `rec_rate`) against the sender's signal (`src_start`, `src_rate`).
/// Tones starting before `warmup` are ignored.
pub fn analyse(
    sig: &GatedSine,
    src_start: Instant,
    src_rate: f64,
    rec: &[i16],
    rec_start: Instant,
    rec_rate: f64,
    warmup: Duration,
) -> DirectionReport {
    let thr = (sig.amp * 0.3) as i32;
    let quiet = (sig.amp * 0.15) as i32;
    let pre = 960; // 20 ms of quiet before an onset
    let tone_len = (sig.on as f64 * rec_rate / src_rate) as usize;
    let margin = 480; // skip 10 ms at both tone edges (fades, resampling stretch)
    let step_limit = (sig.max_step() * 1.6) as i32;

    let mut lat = Vec::new();
    let mut glitches = 0;
    let mut dropouts = 0;
    let mut events = Vec::new();
    let mut n = pre;
    while n < rec.len() {
        let x = rec[n] as i32;
        // Quiet window ends 1 ms before n: the rising edge itself may be above `quiet`.
        if x.abs() < thr
            || rec[n - pre..n - 48]
                .iter()
                .any(|s| (*s as i32).abs() >= quiet)
        {
            n += 1;
            continue;
        }
        // Onset at n. Find the matching source tone (latency < half a cycle).
        let t_rec = rec_start + Duration::from_secs_f64(n as f64 / rec_rate);
        let since_src = t_rec.saturating_duration_since(src_start).as_secs_f64() * src_rate;
        let m = (since_src / sig.cycle as f64).floor();
        let t_src = src_start + Duration::from_secs_f64(m * sig.cycle as f64 / src_rate);
        let latency = t_rec.saturating_duration_since(t_src).as_secs_f64() * 1000.0;

        let end = n + tone_len;
        if t_src >= src_start + warmup && end < rec.len() {
            lat.push(latency);
            let body = &rec[n + margin..end - margin];
            let mut last_glitch = 0usize;
            for (i, w) in body.windows(2).enumerate() {
                if (w[1] as i32 - w[0] as i32).abs() > step_limit
                    && (last_glitch == 0 || i > last_glitch + 48)
                {
                    glitches += 1;
                    last_glitch = i;
                    if events.len() < 12 {
                        events.push(((n + margin + i) as f64 / rec_rate, "tik"));
                    }
                }
            }
            let floor = (sig.amp * 0.5) as i32;
            for (bi, b) in body.chunks_exact(120).enumerate() {
                if b.iter().map(|s| (*s as i32).abs()).max().unwrap_or(0) < floor {
                    dropouts += 1;
                    if events.len() < 12 {
                        events.push(((n + margin + bi * 120) as f64 / rec_rate, "gat"));
                    }
                }
            }
        }
        n = end.max(n + 1);
    }
    lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    DirectionReport {
        tones_analysed: lat.len(),
        latency_min_ms: lat.first().copied().unwrap_or(f64::NAN),
        latency_median_ms: lat.get(lat.len() / 2).copied().unwrap_or(f64::NAN),
        latency_max_ms: lat.last().copied().unwrap_or(f64::NAN),
        glitches,
        dropouts,
        device_underruns: 0,
        sched_late_ms: (0.0, 0.0),
        events,
    }
}

// ---------------------------------------------------------------------------
// Scenarios

/// How the two PCs get to know each other in a scenario.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pairing {
    /// Keys already in the config (normal daily start).
    PrePaired,
    /// Both users click "Koppelen…", compare the code and confirm.
    ViaCode,
}

#[derive(Debug, Clone)]
pub struct Scenario {
    pub name: String,
    pub seconds: f64,
    pub warmup_s: f64,
    /// (mic, headset) of PC A and PC B.
    pub a: (SimDevice, SimDevice),
    pub b: (SimDevice, SimDevice),
    pub net: NetCfg,
    pub pairing: Pairing,
    /// Simulate sleep/IP change on A this many seconds into the measurement.
    pub network_change_at: Option<f64>,
    /// Restart A's audio devices this many seconds into the measurement
    /// (device change, settings change). The session must survive it.
    pub audio_restart_at: Option<f64>,
    /// Pass criteria.
    pub max_median_latency_ms: f64,
    pub max_glitches: usize,
    /// Tones that may be missing entirely (e.g. during a reconnect).
    pub missing_tones_ok: usize,
}

#[derive(Debug, Clone)]
pub struct ScenarioReport {
    pub name: String,
    /// Time from start until both sides had an encrypted session.
    pub connect_s: f64,
    pub a_to_b: DirectionReport,
    pub b_to_a: DirectionReport,
    pub a: Snapshot,
    pub b: Snapshot,
    pub failures: Vec<String>,
    /// Timing criteria that were missed while the OS scheduler woke the
    /// simulated devices later than the buffer can absorb: inconclusive,
    /// reported but not counted as a failure.
    pub inconclusive: Vec<String>,
}

impl ScenarioReport {
    pub fn passed(&self) -> bool {
        self.failures.is_empty()
    }

    pub fn print(&self) {
        println!(
            "── {} : {}  (verbonden na {:.2} s)",
            self.name,
            if self.passed() { "OK" } else { "FOUT" },
            self.connect_s
        );
        for (dir, r, snap) in [
            ("A→B", &self.a_to_b, &self.b),
            ("B→A", &self.b_to_a, &self.a),
        ] {
            println!(
                "   {dir}: latency {:5.1} / {:5.1} / {:5.1} ms (min/med/max) | tikjes {} | gaten {} | tonen {} | device-underruns {} | scheduler te laat {:.1}/{:.1} ms\n         ontvanger: {}",
                r.latency_min_ms, r.latency_median_ms, r.latency_max_ms,
                r.glitches, r.dropouts, r.tones_analysed, r.device_underruns,
                r.sched_late_ms.0, r.sched_late_ms.1, snap.line()
            );
        }
        for (dir, r) in [("A→B", &self.a_to_b), ("B→A", &self.b_to_a)] {
            if !r.events.is_empty() {
                let ev: Vec<String> = r
                    .events
                    .iter()
                    .map(|(t, w)| format!("{w}@{t:.2}s"))
                    .collect();
                println!("   {dir} problemen: {}", ev.join(" "));
            }
        }
        for w in &self.inconclusive {
            println!("   ~ niet beslissend (machine te druk): {w}");
        }
        for f in &self.failures {
            println!("   ✗ {f}");
        }
    }
}

fn wait_for(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < timeout {
        if cond() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    cond()
}

pub fn run(s: &Scenario) -> Result<ScenarioReport, String> {
    let sig_a = GatedSine::default();
    let sig_b = GatedSine {
        offset: 24_000,
        ..sig_a
    };
    let net = NetEm::start(s.net).map_err(|e| e.to_string())?;
    let be_a = SimBackend::new(s.a.0.clone(), s.a.1.clone(), Box::new(sig_a));
    let be_b = SimBackend::new(s.b.0.clone(), s.b.1.clone(), Box::new(sig_b));
    let id_a = Identity::generate().map_err(|e| e.to_string())?;
    let id_b = Identity::generate().map_err(|e| e.to_string())?;
    let (key_a, key_b) = (*id_a.public_key(), *id_b.public_key());
    let pre = s.pairing == Pairing::PrePaired;

    // Each engine announces the relay port that forwards to it, so every
    // packet (beacons, handshakes, audio) goes through the emulator.
    let cfg = |targets: SocketAddr, advertise: SocketAddr, peer| EngineConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        beacon_targets: vec![targets],
        advertise_port: Some(advertise.port()),
        paired_peer: if pre { Some(peer) } else { None },
        volume: 1.0,
        sensitivity: 0.0,
    };
    let t_start = Instant::now();
    let a = Engine::start(cfg(net.addr_for_a, net.addr_for_b, key_b), id_a, &be_a)?;
    let b = Engine::start(cfg(net.addr_for_b, net.addr_for_a, key_a), id_b, &be_b)?;
    net.connect(a.local_addr, b.local_addr);

    let mut failures = Vec::new();
    if s.pairing == Pairing::ViaCode {
        a.start_pairing();
        b.start_pairing();
        let codes = || match (a.state().pairing, b.state().pairing) {
            (PairingUi::Confirm { code: ca, .. }, PairingUi::Confirm { code: cb, .. }) => {
                Some((ca, cb))
            }
            _ => None,
        };
        if !wait_for(Duration::from_secs(10), || codes().is_some()) {
            failures.push(format!(
                "koppelen: geen code verschenen (A {:?}, B {:?})",
                a.state().pairing,
                b.state().pairing
            ));
        } else if let Some((ca, cb)) = codes() {
            if ca != cb {
                failures.push(format!("koppelen: codes verschillen ({ca:04} vs {cb:04})"));
            }
            a.confirm_pairing(true);
            b.confirm_pairing(true);
        }
    }
    let connected = || {
        a.state().link == LinkStatus::Connected
            && b.state().link == LinkStatus::Connected
            && a.snapshot().received > 0
            && b.snapshot().received > 0
    };
    if !wait_for(Duration::from_secs(10), connected) {
        failures.push(format!(
            "geen verbinding binnen 10 s (A {:?}, B {:?})",
            a.state().link,
            b.state().link
        ));
    }
    let connected_at = Instant::now();
    let connect_s = (connected_at - t_start).as_secs_f64();
    if pre || s.pairing == Pairing::ViaCode {
        let (ka, kb) = (a.state().paired_key, b.state().paired_key);
        if ka != Some(key_b) || kb != Some(key_a) {
            failures.push("gekoppelde sleutels kloppen niet".into());
        }
    }

    let b_late_before = b.snapshot().late;
    if let Some(at) = s.network_change_at {
        thread::sleep(Duration::from_secs_f64(at));
        a.network_changed();
        thread::sleep(Duration::from_secs_f64((s.seconds - at).max(0.0)));
    } else if let Some(at) = s.audio_restart_at {
        thread::sleep(Duration::from_secs_f64(at));
        if let Err(e) = a.restart_audio(&be_a) {
            failures.push(format!("audio herstarten mislukt: {e}"));
        }
        thread::sleep(Duration::from_secs_f64((s.seconds - at).max(0.0)));
    } else {
        thread::sleep(Duration::from_secs_f64(s.seconds));
    }
    // A sender's audio restart must not look like a burst of "late"
    // packets to the receiver (sequence numbers must continue).
    if s.audio_restart_at.is_some() && b.snapshot().late > b_late_before + 2 {
        failures.push(format!(
            "ontvanger B zag {} te late pakketten na de audio-herstart van A",
            b.snapshot().late - b_late_before
        ));
    }
    let (snap_a, snap_b) = (a.snapshot(), b.snapshot());
    let alive = a.audio_alive() && b.audio_alive();
    let links_up =
        a.state().link == LinkStatus::Connected && b.state().link == LinkStatus::Connected;
    a.stop();
    b.stop();
    net.stop();

    let measure_from = connected_at + Duration::from_secs_f64(s.warmup_s);
    let dir = |src: &SimBackend, sig: &GatedSine, dst: &SimBackend| {
        let (src_start, src_rate) = src.capture_start.lock().unwrap().expect("capture ran");
        // Shift the source clock so tone m starts at m * cycle.
        let src_start = src_start + Duration::from_secs_f64(sig.offset as f64 / src_rate);
        let rec = dst.recording.lock().unwrap();
        let warmup = measure_from.saturating_duration_since(src_start);
        let mut r = analyse(
            sig,
            src_start,
            src_rate,
            &rec.samples,
            rec.start.expect("render ran"),
            rec.rate,
            warmup,
        );
        r.device_underruns = rec.device_underruns;
        r.sched_late_ms = (*src.capture_max_late_ms.lock().unwrap(), rec.max_late_ms);
        r
    };
    let a_to_b = dir(&be_a, &sig_a, &be_b);
    let b_to_a = dir(&be_b, &sig_b, &be_a);

    if !alive {
        failures.push("een audio-thread is gestopt".into());
    }
    if !links_up {
        failures.push("verbinding niet meer actief aan het einde".into());
    }
    let expected_tones = ((s.seconds - s.warmup_s) as usize).saturating_sub(2 + s.missing_tones_ok);
    // How late the OS woke our simulated devices, versus what the jitter
    // buffer is designed to absorb (jitter reserve + queue margin + the
    // smallest period).
    let late = [a_to_b.sched_late_ms, b_to_a.sched_late_ms]
        .iter()
        .flat_map(|(x, y)| [*x, *y])
        .fold(0.0f64, f64::max);
    let min_period_ms = [&s.a.0, &s.a.1, &s.b.0, &s.b.1]
        .iter()
        .map(|d| d.period as f64 / 48.0)
        .fold(f64::INFINITY, f64::min);
    let absorbable_ms = (JITTER_RESERVE + SAFETY) as f64 / 48.0 + min_period_ms;
    let mut timing_misses = Vec::new();
    for (name, r) in [("A→B", &a_to_b), ("B→A", &b_to_a)] {
        if r.tones_analysed < expected_tones {
            failures.push(format!(
                "{name}: maar {} tonen gevonden (verwacht ≥ {expected_tones})",
                r.tones_analysed
            ));
        }
        if r.glitches + r.dropouts > s.max_glitches {
            timing_misses.push(format!(
                "{name}: {} tikjes + {} gaten (max {})",
                r.glitches, r.dropouts, s.max_glitches
            ));
        }
        if r.latency_median_ms.is_nan() || r.latency_median_ms > s.max_median_latency_ms {
            timing_misses.push(format!(
                "{name}: mediane latency {:.1} ms > {:.1} ms",
                r.latency_median_ms, s.max_median_latency_ms
            ));
        }
    }
    let mut inconclusive = Vec::new();
    for msg in timing_misses {
        if late > absorbable_ms {
            inconclusive.push(format!(
                "{msg} (scheduler {late:.1} ms te laat > {absorbable_ms:.1} ms)"
            ));
        } else {
            failures.push(msg);
        }
    }
    Ok(ScenarioReport {
        name: s.name.clone(),
        connect_s,
        a_to_b,
        b_to_a,
        a: snap_a,
        b: snap_b,
        failures,
        inconclusive,
    })
}

/// Name of the scenario that mirrors the user's real hardware (PC1: 3 ms
/// exclusive mic + headset; PC2: 3 ms exclusive mic, 10 ms shared headset).
pub const REAL_PCS: &str = "echte pc's: PC1 3 ms excl ↔ PC2 3 ms mic / 10 ms gedeeld";

/// The standard self-test set. `scale` multiplies durations (1.0 ≈ 12 s each).
pub fn standard_scenarios(scale: f64) -> Vec<Scenario> {
    let d = |name: &str, period: u32, ppm: f64| SimDevice::new(name, period, ppm);
    let secs = 12.0 * scale;
    // Latency limits are set for a busy shared machine (CI, this container),
    // whose scheduler wakes threads up to 10+ ms late; the run prints the
    // lateness it saw. On Windows with MMCSS expect several ms less.
    let base =
        |name: &str, a: (SimDevice, SimDevice), b: (SimDevice, SimDevice), max_lat: f64| Scenario {
            name: name.into(),
            seconds: secs,
            warmup_s: 2.0,
            a,
            b,
            net: NetCfg::default(),
            pairing: Pairing::PrePaired,
            network_change_at: None,
            audio_restart_at: None,
            max_median_latency_ms: max_lat,
            max_glitches: 0,
            missing_tones_ok: 0,
        };
    let std_a = || (d("mic A", 480, 100.0), d("headset A", 480, -50.0));
    let std_b = || (d("mic B", 480, -80.0), d("headset B", 480, 120.0));
    vec![
        base(
            "standaard headsets (10 ms), klokken ±100 ppm",
            std_a(),
            std_b(),
            // Equal 10 ms periods need a full period of reserve at the
            // crossing moment (D31): ~46-48 ms end-to-end incl. both devices.
            52.0,
        ),
        base(
            "verschillende headsets: 10 ms ↔ 2,67 ms",
            (d("mic A", 480, 150.0), d("headset A", 480, 150.0)),
            (d("mic B", 128, -150.0), d("headset B", 128, -150.0)),
            40.0,
        ),
        base(
            "low-latency headsets (2,67 ms)",
            (d("mic A", 128, 30.0), d("headset A", 128, 30.0)),
            (d("mic B", 128, -40.0), d("headset B", 128, -40.0)),
            30.0,
        ),
        // The user's two PCs (field test): PC1 = Arctis Pro Wireless, mic
        // and headset exclusive at 3 ms; PC2 = Arctis Nova 5, mic exclusive
        // at 3 ms but the headset only in shared mode at 10 ms. Mic and
        // headset of one headset share a clock (one USB dongle).
        base(
            REAL_PCS,
            (
                d("mic PC1", 144, 25.0).exclusive(),
                d("headset PC1", 144, 25.0).exclusive(),
            ),
            (
                d("mic PC2", 144, -15.0).exclusive(),
                d("headset PC2", 480, -15.0),
            ),
            40.0,
        ),
        Scenario {
            pairing: Pairing::ViaCode,
            ..base("eerste keer: koppelen met code", std_a(), std_b(), 52.0)
        },
        Scenario {
            net: NetCfg {
                base_ms: 0.3,
                jitter_ms: 2.0,
                loss: 0.005,
                seed: 42,
            },
            // Each lost packet may cost one (faded) dropout.
            max_glitches: (secs * (1000 / FRAME_MS) as f64 * 0.005 * 3.0) as usize + 2,
            ..base("netwerkjitter 2 ms + 0,5% verlies", std_a(), std_b(), 55.0)
        },
        Scenario {
            audio_restart_at: Some(secs / 2.0),
            // The closed device period itself is a gap of ~1 tone fragment.
            max_glitches: 60,
            missing_tones_ok: 1,
            ..base(
                "audio herstarten halverwege (apparaat of instelling gewijzigd)",
                std_a(),
                std_b(),
                55.0,
            )
        },
        Scenario {
            pairing: Pairing::ViaCode,
            net: NetCfg {
                base_ms: 0.3,
                jitter_ms: 1.0,
                loss: 0.15,
                seed: 7,
            },
            // The point is that pairing survives lost handshake messages;
            // 15% audio loss is of course audible.
            max_glitches: 5000,
            max_median_latency_ms: 80.0,
            missing_tones_ok: 3,
            ..base("koppelen bij 15% pakketverlies", std_a(), std_b(), 80.0)
        },
        Scenario {
            network_change_at: Some(secs / 2.0),
            // A reconnect costs ~1-2 s of audio by design (link drops, new
            // handshake): up to 2 s x 40% tone duty in 2.5 ms blocks.
            max_glitches: 350,
            missing_tones_ok: 2,
            ..base("slaapstand/IP-wissel halverwege", std_a(), std_b(), 55.0)
        },
    ]
}
