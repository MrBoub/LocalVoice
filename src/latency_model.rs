//! Deterministic latency model of one audio direction (mic → network →
//! jitter buffer → headset), for latency research without a noisy scheduler.
//!
//! The self-test harness ([`crate::harness`]) runs the real engines in real
//! time, so its numbers move with the host's scheduler (a shared VM wakes
//! threads 5-10 ms late; the user's PCs about 0.6-1 ms). This model replays
//! the same pipeline in simulated time with a seeded random generator:
//!
//! ```text
//!  mic clock ─► capture events (period, wake-up lateness, wireless bursts)
//!            ─► framing into FRAME_MS frames (as the engine's capture callback)
//!            ─► network (delay + jitter, FIFO)
//!            ─► Playout (the real jitter buffer, controller and resampler)
//!            ─► render queue policy ([`RenderQueue`]) ─► device clock
//! ```
//!
//! The mic signal is a ramp (sample value = sample index mod 2^16), so every
//! sample the device plays says exactly which mic sample it is; latency is
//! measured per sample, from the moment the mic took it to the moment the
//! device plays it. Not modelled: converters, USB/radio and driver buffers,
//! and the Windows audio engine's own buffer in shared mode (constants that
//! add to every number here).

use crate::playout::{Playout, RenderQueue};
use crate::protocol::{Frame, FRAME_SAMPLES, SAMPLE_RATE};

/// One direction of the audio path.
#[derive(Debug, Clone)]
pub struct ModelCfg {
    pub name: String,
    /// Sender's capture period in samples and its clock error in ppm.
    pub capture_period: usize,
    pub capture_ppm: f64,
    /// Receiver's render period in samples and its clock error in ppm.
    pub render_period: usize,
    pub render_ppm: f64,
    /// Render device in exclusive mode (one-period ping-pong buffer).
    pub render_exclusive: bool,
    /// Shared mode as the Windows audio engine does it: once per period
    /// (on time, it is the engine's own clock) it pulls exactly one period
    /// from our buffer and signals the event; that chunk plays one period
    /// later. Without this the shared device plays our buffer continuously
    /// (like the harness' simulated sound card). Ignored when exclusive.
    pub render_pull: bool,
    /// "Late write" (N3 experiment `nova_shared_late_write`, modelled here
    /// only): with `render_pull`, the render thread wakes on the engine
    /// event, then waits until (period - this margin) after it before it
    /// renders; both the wake-up and the end of the wait are late by the
    /// usual lateness. A write that lands after the next engine pass is a
    /// miss (counted as a device underrun). 0: off (write at once).
    pub late_write_margin_ms: f64,
    /// Thread wake-up lateness: uniform 0..`late_ms` on every event, plus
    /// with probability `spike_prob` an extra uniform 0..`spike_ms`.
    pub late_ms: f64,
    pub spike_prob: f64,
    pub spike_ms: f64,
    /// Wireless mic: per capture period, the probability that the radio
    /// stalls for a uniform 0..`radio_gap_ms`; everything captured meanwhile
    /// arrives in one burst afterwards (irregular radio bursts).
    pub radio_gap_prob: f64,
    pub radio_gap_ms: f64,
    /// Radio trouble in episodes: when `radio_cycle_s` > 0, gaps only occur
    /// in the first `radio_episode_s` of every `radio_cycle_s` seconds
    /// (interference that comes and goes). 0: gaps all the time.
    pub radio_episode_s: f64,
    pub radio_cycle_s: f64,
    /// One-way network delay and extra random 0..jitter (FIFO kept).
    pub net_ms: f64,
    pub net_jitter_ms: f64,
    pub seconds: f64,
    pub warmup_s: f64,
    pub seed: u64,
    /// Experiment toggles for the receiver's playout (night run, N4).
    pub experiments: crate::experiments::Experiments,
}

impl ModelCfg {
    /// Defaults: wired LAN, a quiet Windows PC (lateness up to ~1 ms).
    pub fn new(name: &str, capture: usize, render: usize, render_exclusive: bool) -> Self {
        ModelCfg {
            name: name.into(),
            capture_period: capture,
            capture_ppm: 25.0,
            render_period: render,
            render_ppm: -15.0,
            render_exclusive,
            render_pull: false,
            late_write_margin_ms: 0.0,
            late_ms: 0.3,
            spike_prob: 0.01,
            spike_ms: 0.7,
            radio_gap_prob: 0.0,
            radio_gap_ms: 0.0,
            radio_episode_s: 0.0,
            radio_cycle_s: 0.0,
            net_ms: 0.2,
            net_jitter_ms: 0.1,
            seconds: 600.0,
            warmup_s: 30.0,
            seed: 1,
            experiments: Default::default(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ModelReport {
    /// Mic sample → device output, ms (percentiles over all played samples).
    pub lat_p50: f64,
    pub lat_p1: f64,
    pub lat_p99: f64,
    pub lat_mean: f64,
    /// Mean time a sample waits in the sender for its frame to be complete
    /// and sent (capture period wait + framing wait), ms.
    pub send_wait_ms: f64,
    /// Mean jitter-buffer fill right after a render event, and its lowest
    /// 0.5 s trough after warm-up, ms.
    pub fill_ms: f64,
    pub trough_min_ms: f64,
    /// Mean device queue right after a render event (what the newest sample
    /// waits before it is played), ms.
    pub queue_ms: f64,
    /// Counted after warm-up only. Stalled/skipped audio in ms (frames
    /// times the frame length), so different frame sizes compare.
    pub underruns: u64,
    pub device_underruns: u64,
    pub stalled_ms: f64,
    pub skipped_ms: f64,
    pub concealed: u64,
    /// Final controller target and headroom, ms.
    pub target_ms: f64,
    pub headroom_ms: f64,
    /// Averages after warm-up of the headroom, and of what the playout
    /// thinks experiments would have (see `PlayoutStats::forecast`), ms.
    pub headroom_mean_ms: f64,
    pub forecast_mean_ms: [f64; 2],
    pub forecast_dry: [u64; 2],
    /// Time with nothing to play, ms.
    pub dry_ms: f64,
}

impl ModelReport {
    pub fn line(&self, name: &str) -> String {
        format!(
            "{name:<44} lat p1/p50/p99 {:5.2}/{:5.2}/{:5.2} ms (gem {:5.2}) | zendwacht {:4.2} buffer {:4.2} (dal min {:4.2}) wachtrij {:4.2} | doel {:4.1} headroom {:4.1} | underruns {} dev {} stall {:.0} ms skip {:.0} ms",
            self.lat_p1,
            self.lat_p50,
            self.lat_p99,
            self.lat_mean,
            self.send_wait_ms,
            self.fill_ms,
            self.trough_min_ms,
            self.queue_ms,
            self.target_ms,
            self.headroom_ms,
            self.underruns,
            self.device_underruns,
            self.stalled_ms,
            self.skipped_ms,
        )
    }
}

struct Rng(u64);
impl Rng {
    fn f64(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
    fn late(&mut self, c: &ModelCfg) -> f64 {
        let mut l = self.f64() * c.late_ms;
        if self.f64() < c.spike_prob {
            l += self.f64() * c.spike_ms;
        }
        l / 1000.0
    }
}

fn ramp(i: u64) -> i16 {
    (i as u16) as i16
}

/// Runs the model. Deterministic for a given config.
pub fn run(c: &ModelCfg) -> ModelReport {
    let rate = SAMPLE_RATE as f64;
    let rate_c = rate * (1.0 + c.capture_ppm * 1e-6);
    let rate_r = rate * (1.0 + c.render_ppm * 1e-6);
    let mut rng = Rng(c.seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);

    // --- sender: build the list of packets (send time, seq, frame) lazily.
    let mut cap_k = 0u64; // next capture period
    let mut held = 0u64; // periods held back by the "radio"
    let mut radio_until = 0.0f64; // radio stalled until this time
    let mut taken = 0u64; // mic samples delivered so far
    let mut frame: Frame = [0; FRAME_SAMPLES];
    let mut filled = 0usize;
    let mut seq = 0u64;
    let mut last_arrival = 0.0f64;
    let mut send_wait_sum = 0.0f64;
    let mut send_wait_n = 0u64;
    // In flight, FIFO: (arrival time, seq, frame).
    let mut flight: std::collections::VecDeque<(f64, u64, Frame)> = Default::default();

    // --- receiver
    let mut p = Playout::new();
    p.set_experiments(c.experiments);
    p.set_render_period(c.render_period);
    let mut queue = RenderQueue::new();
    let mut out = vec![0i16; c.render_period * 4];
    let mut written = 0u64; // samples handed to the device
    let mut ren_n = 0u64;
    let mut device_underruns = 0u64;
    let mut started = false;
    let (mut fill_sum, mut queue_sum, mut fill_n) = (0.0f64, 0.0f64, 0u64);
    let mut room_sum = (0.0f64, [0.0f64; 2]);
    let mut trough_min = usize::MAX;
    let mut warm = None;

    let mut lats: Vec<f32> = Vec::with_capacity((c.seconds * rate) as usize);
    let mut prev_lat = f64::NAN;
    let period_c = c.capture_period as f64 / rate_c;
    let period_r = c.render_period as f64 / rate_r;

    let late_write = c.render_pull && !c.render_exclusive && c.late_write_margin_ms > 0.0;
    let mut late_write_misses = 0u64;
    loop {
        let t_ren = (ren_n + 1) as f64 * period_r;
        if t_ren > c.seconds {
            break;
        }
        // A late write renders up to one period after the event: capture
        // events up to then must have been generated.
        let cap_until = if late_write { t_ren + period_r } else { t_ren };
        // Capture events up to the next render event.
        loop {
            let t_cap = (cap_k + 1) as f64 * period_c;
            if t_cap > cap_until {
                break;
            }
            cap_k += 1;
            let radio_on = c.radio_cycle_s <= 0.0 || t_cap % c.radio_cycle_s < c.radio_episode_s;
            if t_cap >= radio_until && rng.f64() < c.radio_gap_prob && radio_on {
                radio_until = t_cap + rng.f64() * c.radio_gap_ms / 1000.0;
            }
            if t_cap < radio_until {
                held += 1;
                continue;
            }
            let t_send = t_cap + rng.late(c);
            let n = (held + 1) * c.capture_period as u64;
            held = 0;
            for i in taken..taken + n {
                frame[filled] = ramp(i);
                filled += 1;
                if filled == FRAME_SAMPLES {
                    filled = 0;
                    // Wait of every sample in this frame (taken at i / rate_c).
                    let first = i + 1 - FRAME_SAMPLES as u64;
                    let mid = first as f64 + (FRAME_SAMPLES as f64 - 1.0) / 2.0;
                    send_wait_sum += t_send - mid / rate_c;
                    send_wait_n += 1;
                    let arr = (t_send + (c.net_ms + rng.f64() * c.net_jitter_ms) / 1000.0)
                        .max(last_arrival);
                    last_arrival = arr;
                    flight.push_back((arr, seq, frame));
                    seq += 1;
                }
            }
            taken += n;
        }

        // Render event.
        ren_n += 1;
        let t = if late_write {
            let wait = (period_r - c.late_write_margin_ms / 1000.0).max(0.0);
            let t = t_ren + rng.late(c) + wait + rng.late(c);
            if t > t_ren + period_r && t >= c.warmup_s {
                late_write_misses += 1;
            }
            t
        } else {
            t_ren + rng.late(c)
        };
        while flight.front().is_some_and(|f| f.0 <= t) {
            let (_, s, f) = flight.pop_front().unwrap();
            p.push(s, c.capture_period, &f);
        }
        let played = (t * rate_r).floor() as u64;
        let k;
        if c.render_exclusive {
            // Ping-pong: the half playing now was filled at the previous
            // event; fill the other half (plays one period later).
            let due = (ren_n as f64 * period_r * rate_r).round() as u64;
            if started && written < due + c.render_period as u64 {
                device_underruns += 1;
            }
            written = written.max(due + c.render_period as u64);
            k = c.render_period;
            p.render(&mut out[..k]);
        } else if c.render_pull {
            // The engine pass at t_ren pulled [n P, (n+1) P).
            let pulled = (ren_n + 1) * c.render_period as u64;
            if started && written < pulled {
                device_underruns += 1;
            }
            written = written.max(pulled);
            let padding = (written - pulled) as usize;
            let room = c.render_period * 3 - padding.min(c.render_period * 3);
            k = queue.request(c.render_period, padding, room);
            p.render(&mut out[..k]);
        } else {
            if started && written < played {
                device_underruns += 1;
            }
            written = written.max(played);
            let padding = (written - played) as usize;
            let room = c.render_period * 3 - padding.min(c.render_period * 3);
            k = queue.request(c.render_period, padding, room);
            p.render(&mut out[..k]);
        }
        started |= p.stats.rendered > 0;
        if t >= c.warmup_s {
            warm.get_or_insert((p.stats, device_underruns));
            fill_sum += p.fill() as f64;
            let reference = if c.render_pull && !c.render_exclusive {
                // Played position: pulled so far, minus the engine period.
                ren_n * c.render_period as u64
            } else {
                played
            };
            queue_sum += (written + k as u64).saturating_sub(reference) as f64;
            fill_n += 1;
            room_sum.0 += p.stats.headroom as f64;
            for (sum, w) in room_sum.1.iter_mut().zip(&p.stats.forecast) {
                *sum += w.headroom as f64;
            }
            trough_min = trough_min.min(p.stats.trough);
        }
        // Each sample j plays at j / rate_r (pull mode: one period later).
        let engine = if c.render_pull && !c.render_exclusive {
            c.render_period as u64
        } else {
            0
        };
        for (o, j) in out[..k].iter().zip(written + engine..) {
            let tp = j as f64 / rate_r;
            if tp < c.warmup_s {
                continue;
            }
            // Mic index with this ramp value, just before tp.
            let now_idx = (tp * rate_c) as u64;
            let v = *o as u16 as u64;
            let back = (now_idx.wrapping_sub(v)) & 0xFFFF;
            let lat = back as f64 / rate_c + (tp - now_idx as f64 / rate_c);
            // Fades, concealment and stalls break the ramp: skip those.
            if (lat - prev_lat).abs() < 0.0005 {
                lats.push((lat * 1000.0) as f32);
            }
            prev_lat = lat;
        }
        written += k as u64;
    }

    lats.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let pct = |q: f64| {
        lats.get(((lats.len() as f64 - 1.0) * q) as usize)
            .copied()
            .unwrap_or(f32::NAN) as f64
    };
    let ms = |s: usize| s as f64 * 1000.0 / rate;
    let (w, dev_w) = warm.unwrap_or((p.stats, device_underruns));
    ModelReport {
        lat_p50: pct(0.5),
        lat_p1: pct(0.01),
        lat_p99: pct(0.99),
        lat_mean: lats.iter().map(|&x| x as f64).sum::<f64>() / lats.len().max(1) as f64,
        send_wait_ms: send_wait_sum / send_wait_n.max(1) as f64 * 1000.0,
        fill_ms: fill_sum / fill_n.max(1) as f64 * 1000.0 / rate,
        trough_min_ms: ms(trough_min),
        queue_ms: queue_sum / fill_n.max(1) as f64 * 1000.0 / rate,
        underruns: p.stats.underruns - w.underruns,
        device_underruns: device_underruns - dev_w + late_write_misses,
        stalled_ms: ms((p.stats.stalled_frames - w.stalled_frames) as usize * FRAME_SAMPLES),
        skipped_ms: ms((p.stats.skipped_frames - w.skipped_frames) as usize * FRAME_SAMPLES),
        concealed: p.stats.concealed - w.concealed,
        target_ms: ms(p.stats.target),
        headroom_ms: ms(p.stats.headroom),
        headroom_mean_ms: room_sum.0 / fill_n.max(1) as f64 * 1000.0 / rate,
        forecast_mean_ms: room_sum.1.map(|s| s / fill_n.max(1) as f64 * 1000.0 / rate),
        forecast_dry: [0, 1].map(|i| p.stats.forecast[i].dry - w.forecast[i].dry),
        dry_ms: ms((p.stats.dry_frames - w.dry_frames) as usize * FRAME_SAMPLES),
    }
}

/// Runs `c` with `seeds` different random seeds: latencies are the median
/// over the runs, glitch counters the sum, target/headroom the maximum.
pub fn run_seeds(c: &ModelCfg, seeds: u64) -> ModelReport {
    let runs: Vec<ModelReport> = (0..seeds.max(1))
        .map(|i| {
            run(&ModelCfg {
                seed: c.seed + i,
                ..c.clone()
            })
        })
        .collect();
    let med = |f: fn(&ModelReport) -> f64| {
        let mut v: Vec<f64> = runs.iter().map(f).collect();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        v[v.len() / 2]
    };
    let sum = |f: fn(&ModelReport) -> u64| runs.iter().map(f).sum();
    let max = |f: fn(&ModelReport) -> f64| runs.iter().map(f).fold(f64::MIN, f64::max);
    ModelReport {
        lat_p50: med(|r| r.lat_p50),
        lat_p1: med(|r| r.lat_p1),
        lat_p99: med(|r| r.lat_p99),
        lat_mean: med(|r| r.lat_mean),
        send_wait_ms: med(|r| r.send_wait_ms),
        fill_ms: med(|r| r.fill_ms),
        trough_min_ms: runs
            .iter()
            .map(|r| r.trough_min_ms)
            .fold(f64::MAX, f64::min),
        queue_ms: med(|r| r.queue_ms),
        underruns: sum(|r| r.underruns),
        device_underruns: sum(|r| r.device_underruns),
        stalled_ms: runs.iter().map(|r| r.stalled_ms).sum(),
        skipped_ms: runs.iter().map(|r| r.skipped_ms).sum(),
        concealed: sum(|r| r.concealed),
        target_ms: max(|r| r.target_ms),
        headroom_ms: max(|r| r.headroom_ms),
        headroom_mean_ms: med(|r| r.headroom_mean_ms),
        forecast_mean_ms: [
            med(|r| r.forecast_mean_ms[0]),
            med(|r| r.forecast_mean_ms[1]),
        ],
        forecast_dry: [sum(|r| r.forecast_dry[0]), sum(|r| r.forecast_dry[1])],
        dry_ms: runs.iter().map(|r| r.dry_ms).sum(),
    }
}

/// The user's two PCs (field test), both directions, plus stress variants:
/// wireless-mic bursts and a busier scheduler.
pub fn standard_models() -> Vec<ModelCfg> {
    let pc1_to_pc2 = || ModelCfg::new("PC1→PC2 (3 ms mic → 10 ms gedeeld)", 144, 480, false);
    let pc2_to_pc1 = || ModelCfg {
        capture_ppm: -15.0,
        render_ppm: 25.0,
        ..ModelCfg::new("PC2→PC1 (3 ms mic → 3 ms excl)", 144, 144, true)
    };
    // Wireless mic: on average every 2 s a radio stall of up to 15 ms.
    let bursty = |mut c: ModelCfg| {
        c.name = format!("{} +radio", c.name);
        c.radio_gap_prob = 1.0 / 667.0;
        c.radio_gap_ms = 15.0;
        c
    };
    let busy = |mut c: ModelCfg| {
        c.name = format!("{} +druk", c.name);
        c.late_ms = 0.6;
        c.spike_prob = 0.02;
        c.spike_ms = 1.5;
        c
    };
    // Radio trouble that comes and goes: 20 s of gaps (as +radio) every
    // 5 minutes, quiet in between (night run N4, informational).
    let episodes = |mut c: ModelCfg| {
        c.name = format!("{} +radio-episodes", c.name);
        c.radio_gap_prob = 1.0 / 667.0;
        c.radio_gap_ms = 15.0;
        c.radio_episode_s = 20.0;
        c.radio_cycle_s = 300.0;
        c
    };
    let late_write = |mut c: ModelCfg| {
        c.name = format!("{} +laat schrijven", c.name);
        c.late_write_margin_ms = 3.0;
        c
    };
    let std10 = || ModelCfg::new("10 ms → 10 ms (standaard)", 480, 480, false);
    let pull = |mut c: ModelCfg| {
        c.name = format!("{} +engine", c.name);
        c.render_pull = true;
        c
    };
    vec![
        pc1_to_pc2(),
        pc2_to_pc1(),
        pull(pc1_to_pc2()),
        bursty(pc1_to_pc2()),
        bursty(pc2_to_pc1()),
        busy(pc1_to_pc2()),
        busy(pc2_to_pc1()),
        std10(),
        episodes(pc1_to_pc2()),
        episodes(pc2_to_pc1()),
        late_write(pull(pc1_to_pc2())),
    ]
}

/// Sweep for the N3 experiment `nova_shared_late_write` (PC1→PC2 with the
/// Windows engine, 10 ms shared): write at once vs. late with a margin of
/// 1-4 ms, at a wake-up jitter of 0.5, 1 and 2 ms (uniform 0..J on every
/// wake-up, plus 1 % spikes of another 0..J).
pub fn late_write_sweep() -> Vec<ModelCfg> {
    let mut v = Vec::new();
    for jitter in [0.5, 1.0, 2.0] {
        for margin in [0.0, 1.0, 2.0, 3.0, 4.0] {
            let mut c = ModelCfg::new("", 144, 480, false);
            c.render_pull = true;
            c.late_ms = jitter;
            c.spike_prob = 0.01;
            c.spike_ms = jitter;
            c.late_write_margin_ms = margin;
            c.name = if margin == 0.0 {
                format!("PC1→PC2 +engine jitter {jitter} ms, direct")
            } else {
                format!("PC1→PC2 +engine jitter {jitter} ms, laat marge {margin} ms")
            };
            v.push(c);
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ramp_survives_unity_path() {
        // No drift, no jitter: latency must be constant and plausible.
        let c = ModelCfg {
            capture_ppm: 0.0,
            render_ppm: 0.0,
            late_ms: 0.0,
            spike_prob: 0.0,
            net_jitter_ms: 0.0,
            seconds: 60.0,
            warmup_s: 20.0,
            ..ModelCfg::new("unity", 480, 480, false)
        };
        let r = run(&c);
        println!("{}", r.line(&c.name));
        assert!(r.lat_p1 > 10.0 && r.lat_p99 < 40.0, "{r:?}");
        assert_eq!(r.underruns, 0);
    }

    #[test]
    fn real_setups_play_without_underruns() {
        for mut c in standard_models() {
            c.seconds = 300.0;
            let r = run(&c);
            println!("{}", r.line(&c.name));
            assert_eq!(r.device_underruns, 0, "{}", c.name);
            assert!(r.lat_p50.is_finite() && r.lat_p50 < 60.0, "{}", c.name);
        }
    }

    /// The forecast made while the experiments are off, against really
    /// switching them on (more cases: docs/latency-research.md F).
    #[test]
    fn forecast_of_a_shorter_reserve_comes_true() {
        for gap_every_s in [2.0, 120.0, f64::INFINITY] {
            let c = ModelCfg {
                radio_gap_prob: 144.0 / SAMPLE_RATE as f64 / gap_every_s,
                radio_gap_ms: 15.0,
                seconds: 1800.0,
                warmup_s: 60.0,
                ..ModelCfg::new("gaps", 144, 480, false)
            };
            let off = run(&c);
            for (i, key) in ["stat_headroom", "lean_reserve"].into_iter().enumerate() {
                let mut c = c.clone();
                c.experiments.apply_list(key);
                let on = run(&c);
                let told = off.headroom_mean_ms - off.forecast_mean_ms[i];
                let real = off.lat_mean - on.lat_mean;
                println!(
                    "gap/{gap_every_s} s {key}: gain told {told:.1} real {real:.1} ms; dropouts now {} told {} real {}",
                    off.underruns, off.forecast_dry[i], on.underruns
                );
                assert!((told - real).abs() < 1.5);
                assert!(off.forecast_dry[i].abs_diff(on.underruns) <= 3 + on.underruns / 2);
            }
        }
    }

    /// Regular dips (wireless mic, a busy PC) are covered by the headroom.
    /// The drift controller used to take them for clock drift, ran to
    /// -1000 ppm and made audio that then had to be thrown away: over 1 s
    /// per hour, and 2 ms more delay all the time.
    #[test]
    fn regular_dips_do_not_drive_the_controller_off() {
        // Together with a real clock difference.
        for (cap, ren, exclusive, ppm) in [
            (144, 144, true, 0.0),
            (480, 144, true, 200.0),
            (144, 480, false, -200.0),
        ] {
            let c = ModelCfg {
                capture_ppm: ppm,
                radio_gap_prob: cap as f64 / 48_000.0 / 5.0,
                radio_gap_ms: 15.0,
                seconds: 900.0,
                warmup_s: 60.0,
                ..ModelCfg::new("dips", cap, ren, exclusive)
            };
            let r = run_seeds(&c, 2);
            println!(
                "{cap} -> {ren}: {:.1} ms (p99 {:.1}), thrown away {:.0} ms, underruns {}",
                r.lat_mean, r.lat_p99, r.skipped_ms, r.underruns
            );
            assert!(r.skipped_ms < 50.0, "{} ms thrown away", r.skipped_ms);
            assert!(r.lat_p99 - r.lat_mean < 5.0);
            assert!(r.underruns < 8);
        }
    }

    #[test]
    fn late_write_is_fresher_and_counts_misses() {
        let base = ModelCfg {
            seconds: 120.0,
            warmup_s: 20.0,
            render_pull: true,
            ..ModelCfg::new("+engine", 144, 480, false)
        };
        let direct = run(&base);
        let late = run(&ModelCfg {
            late_write_margin_ms: 3.0,
            ..base.clone()
        });
        println!("{}", direct.line("direct"));
        println!("{}", late.line("laat 3 ms"));
        // Writing 7 ms later with the same buffer depth: ~7 ms fresher.
        assert!(direct.lat_p50 - late.lat_p50 > 6.0, "{late:?}");
        assert_eq!(late.device_underruns, 0);
        // A margin below the wake-up jitter misses engine passes.
        let tight = run(&ModelCfg {
            late_write_margin_ms: 0.2,
            late_ms: 1.0,
            ..base.clone()
        });
        println!("{}", tight.line("laat 0,2 ms"));
        assert!(tight.device_underruns > 0);
    }
}
