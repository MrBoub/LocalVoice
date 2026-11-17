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
use crate::session::{Session, SessionConfig, Snapshot};

// ---------------------------------------------------------------------------
// Test signal

#[derive(Debug, Clone, Copy)]
pub struct GatedSine {
    pub amp: f32,
    pub freq: f32,
    /// Tone length and cycle length in samples.
    pub on: u64,
    pub cycle: u64,
}

impl Default for GatedSine {
    fn default() -> Self {
        GatedSine {
            amp: 8000.0,
            freq: 440.0,
            on: 43_200,
            cycle: 48_000,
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
            let k = (start + i as u64) % self.cycle;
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
        let netem = |sock: UdpSocket,
                     to_b: bool,
                     seed: u64|
         -> std::io::Result<[JoinHandle<()>; 2]> {
            sock.set_read_timeout(Some(Duration::from_millis(50)))?;
            let out = sock.try_clone()?;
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
        threads.extend(netem(sock_a, true, cfg.seed)?);
        threads.extend(netem(sock_b, false, cfg.seed.wrapping_add(7))?);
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

#[derive(Debug, Clone)]
pub struct Scenario {
    pub name: String,
    pub seconds: f64,
    pub warmup_s: f64,
    /// (mic, headset) of PC A and PC B.
    pub a: (SimDevice, SimDevice),
    pub b: (SimDevice, SimDevice),
    pub net: NetCfg,
    /// Pass criteria.
    pub max_median_latency_ms: f64,
    pub max_glitches: usize,
}

#[derive(Debug, Clone)]
pub struct ScenarioReport {
    pub name: String,
    pub a_to_b: DirectionReport,
    pub b_to_a: DirectionReport,
    pub a: Snapshot,
    pub b: Snapshot,
    pub failures: Vec<String>,
}

impl ScenarioReport {
    pub fn passed(&self) -> bool {
        self.failures.is_empty()
    }

    pub fn print(&self) {
        println!(
            "── {} : {}",
            self.name,
            if self.passed() { "OK" } else { "FOUT" }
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
        for f in &self.failures {
            println!("   ✗ {f}");
        }
    }
}

pub fn run(s: &Scenario) -> Result<ScenarioReport, String> {
    let sig = GatedSine::default();
    let net = NetEm::start(s.net).map_err(|e| e.to_string())?;
    let be_a = SimBackend::new(s.a.0.clone(), s.a.1.clone(), Box::new(sig));
    let be_b = SimBackend::new(s.b.0.clone(), s.b.1.clone(), Box::new(sig));
    let local = "127.0.0.1:0".parse().unwrap();
    let a = Session::start(
        SessionConfig {
            bind: local,
            peer: net.addr_for_a,
        },
        &be_a,
    )?;
    let b = Session::start(
        SessionConfig {
            bind: local,
            peer: net.addr_for_b,
        },
        &be_b,
    )?;
    net.connect(a.local_addr, b.local_addr);

    thread::sleep(Duration::from_secs_f64(s.seconds));
    let (snap_a, snap_b) = (a.snapshot(), b.snapshot());
    let alive = a.is_alive() && b.is_alive();
    a.stop();
    b.stop();
    net.stop();

    let warmup = Duration::from_secs_f64(s.warmup_s);
    let dir = |src: &SimBackend, dst: &SimBackend| {
        let (src_start, src_rate) = src.capture_start.lock().unwrap().expect("capture ran");
        let rec = dst.recording.lock().unwrap();
        let mut r = analyse(
            &sig,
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
    let a_to_b = dir(&be_a, &be_b);
    let b_to_a = dir(&be_b, &be_a);

    let mut failures = Vec::new();
    if !alive {
        failures.push("een sessie-thread is gestopt".into());
    }
    let expected_tones = ((s.seconds - s.warmup_s) as usize).saturating_sub(2);
    for (name, r) in [("A→B", &a_to_b), ("B→A", &b_to_a)] {
        if r.tones_analysed < expected_tones {
            failures.push(format!(
                "{name}: maar {} tonen gevonden (verwacht ≥ {expected_tones})",
                r.tones_analysed
            ));
        }
        if r.glitches + r.dropouts > s.max_glitches {
            failures.push(format!(
                "{name}: {} tikjes + {} gaten (max {})",
                r.glitches, r.dropouts, s.max_glitches
            ));
        }
        if r.latency_median_ms.is_nan() || r.latency_median_ms > s.max_median_latency_ms {
            failures.push(format!(
                "{name}: mediane latency {:.1} ms > {:.1} ms",
                r.latency_median_ms, s.max_median_latency_ms
            ));
        }
    }
    Ok(ScenarioReport {
        name: s.name.clone(),
        a_to_b,
        b_to_a,
        a: snap_a,
        b: snap_b,
        failures,
    })
}

/// The standard self-test set. `scale` multiplies durations (1.0 ≈ 15 s each).
pub fn standard_scenarios(scale: f64) -> Vec<Scenario> {
    let d = |name: &str, period: u32, ppm: f64| SimDevice::new(name, period, ppm);
    let base = |name: &str,
                a: (SimDevice, SimDevice),
                b: (SimDevice, SimDevice),
                net: NetCfg,
                max_lat: f64,
                max_glitches: usize| Scenario {
        name: name.into(),
        seconds: 15.0 * scale,
        warmup_s: 3.0,
        a,
        b,
        net,
        max_median_latency_ms: max_lat,
        max_glitches,
    };
    vec![
        base(
            "standaard headsets (10 ms), klokken ±100 ppm",
            (d("mic A", 480, 100.0), d("headset A", 480, -50.0)),
            (d("mic B", 480, -80.0), d("headset B", 480, 120.0)),
            NetCfg::default(),
            40.0,
            0,
        ),
        base(
            "verschillende headsets: 10 ms ↔ 2,67 ms",
            (d("mic A", 480, 150.0), d("headset A", 480, 150.0)),
            (d("mic B", 128, -150.0), d("headset B", 128, -150.0)),
            NetCfg::default(),
            35.0,
            0,
        ),
        base(
            "low-latency headsets (2,67 ms)",
            (d("mic A", 128, 30.0), d("headset A", 128, 30.0)),
            (d("mic B", 128, -40.0), d("headset B", 128, -40.0)),
            NetCfg::default(),
            20.0,
            0,
        ),
        base(
            "netwerkjitter 2 ms + 0,5% verlies",
            (d("mic A", 480, 50.0), d("headset A", 480, 50.0)),
            (d("mic B", 480, -50.0), d("headset B", 480, -50.0)),
            NetCfg {
                base_ms: 0.3,
                jitter_ms: 2.0,
                loss: 0.005,
                seed: 42,
            },
            45.0,
            // Each lost packet may cost one (faded) dropout block.
            (15.0 * scale * 200.0 * 0.005 * 3.0) as usize + 2,
        ),
    ]
}
