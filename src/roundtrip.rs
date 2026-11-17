//! "Rondetijd meten" (spec-nightly.md, D6/D18): the test signal and its
//! analysis. Portable and allocation-happy: everything here runs on the
//! control thread (or in tests), never in a realtime callback.
//!
//! ```text
//!  PC A sends:  |chirp|·········|chirp|·········|chirp| ...   (5 x, 1 s apart)
//!  PC A hears:        ····|chirp'|·········|chirp'| ...        (via B's ear cup)
//!                    ◄────►
//!                    delay = arrival time − send time (both on A's clock)
//! ```
//!
//! * The chirp is a logarithmic sine sweep, 300 Hz → 6 kHz in 200 ms, with
//!   10 ms raised-cosine fades and a peak of −12 dBFS. A sweep spreads its
//!   energy over the whole speech band, so headset processing that kills
//!   one band (noise suppression, a high-pass) still leaves a sharp
//!   correlation peak, and its 200 ms give ~30 dB of processing gain against
//!   noise.
//! * Detection: for chirp *k* we take the received audio from 2 ms before
//!   its send time to [`MAX_ROUND_TRIP_MS`] after it and compute the
//!   normalised cross-correlation with the template, via FFT. We use the
//!   *envelope* of the correlation (analytic signal), so polarity flips and
//!   phase shifts from filters do not move the peak by a carrier cycle.
//! * Peak choice: the earliest prominent peak that reaches 70 % of the
//!   highest one. A late echo (reflection, a second path through headset
//!   processing) is then not mistaken for the direct sound, even if it is a
//!   bit stronger.
//! * Sub-sample position by a parabola through the peak and its neighbours.
//! * Result: median and spread (max − min) of the chirps found, plus a label:
//!   "betrouwbaar" needs ≥ 3 chirps, a median correlation ≥ [`WEAK_NCC`] and
//!   a spread ≤ [`MAX_SPREAD_MS`].

use std::f64::consts::PI;

/// Sample rate of everything here (the engine's rate).
pub const RATE: f64 = crate::protocol::SAMPLE_RATE as f64;
pub const CHIRP_MS: f64 = 200.0;
pub const CHIRP_F0: f64 = 300.0;
pub const CHIRP_F1: f64 = 6000.0;
const FADE_MS: f64 = 10.0;
/// Peak level of the chirp in the outgoing audio (−12 dBFS).
pub const CHIRP_AMP: f64 = 0.25;
/// Number of chirps per measurement.
pub const COUNT: usize = 5;
/// Distance between chirp starts.
pub const CYCLE_MS: f64 = 1000.0;
/// Longest round trip we look for. A chirp is searched for up to this long
/// after it was sent; the next one starts a cycle later, so it never
/// overlaps the search window.
pub const MAX_ROUND_TRIP_MS: f64 = 700.0;
/// Search also this long *before* the send time (clock estimate noise).
const PRE_MS: f64 = 2.0;
/// Below this normalised correlation a chirp counts as not found.
pub const FOUND_NCC: f32 = 0.15;
/// Median correlation below this = weak peak = "onbetrouwbaar".
pub const WEAK_NCC: f32 = 0.3;
/// More spread than this between the chirps = "onbetrouwbaar" (D18).
pub const MAX_SPREAD_MS: f64 = 2.0;
/// Fewer chirps found than this = "onbetrouwbaar".
pub const MIN_FOUND: usize = 3;
/// Peaks below this fraction of the highest are ignored (echo rule).
const FIRST_PEAK_FRACTION: f32 = 0.7;
/// A peak must be the maximum within ± this many samples (0.5 ms).
const PEAK_NEIGHBOURHOOD: usize = 24;

fn samples(ms: f64) -> usize {
    (ms * RATE / 1000.0).round() as usize
}

/// Chirp length in samples.
pub fn chirp_len() -> usize {
    samples(CHIRP_MS)
}

/// The chirp at continuous time `t` seconds after its start, peak 1.0
/// (0 outside the chirp). Exact for any `t`, so tests can make fractional
/// delays without interpolation.
pub fn chirp_at(t: f64) -> f64 {
    let dur = CHIRP_MS / 1000.0;
    if !(0.0..dur).contains(&t) {
        return 0.0;
    }
    let k = (CHIRP_F1 / CHIRP_F0).ln();
    let phase = 2.0 * PI * CHIRP_F0 * dur / k * ((t / dur * k).exp() - 1.0);
    let fade = FADE_MS / 1000.0;
    let env = if t < fade {
        0.5 - 0.5 * (PI * t / fade).cos()
    } else if t > dur - fade {
        0.5 - 0.5 * (PI * (dur - t) / fade).cos()
    } else {
        1.0
    };
    env * phase.sin()
}

/// The template for the correlation (peak 1.0).
pub fn chirp() -> Vec<f32> {
    (0..chirp_len())
        .map(|i| chirp_at(i as f64 / RATE) as f32)
        .collect()
}

/// Where chirp `k` starts in [`sequence`], in samples.
pub fn chirp_offset(k: usize) -> usize {
    k * samples(CYCLE_MS)
}

/// What PC A sends during a measurement: [`COUNT`] chirps, [`CYCLE_MS`]
/// apart, silence in between (4.2 s).
pub fn sequence() -> Vec<i16> {
    let len = chirp_offset(COUNT - 1) + chirp_len();
    let mut out = vec![0i16; len];
    let c = chirp();
    for k in 0..COUNT {
        let o = chirp_offset(k);
        for (i, v) in c.iter().enumerate() {
            out[o + i] = (*v as f64 * CHIRP_AMP * 32767.0).round() as i16;
        }
    }
    out
}

/// How long PC A records incoming audio: the sequence, the longest round
/// trip and a little margin.
pub fn record_len() -> usize {
    sequence_len() + samples(MAX_ROUND_TRIP_MS + 100.0)
}

pub fn sequence_len() -> usize {
    chirp_offset(COUNT - 1) + chirp_len()
}

/// Total duration of a measurement on PC A, ms (sequence + recording tail).
pub fn duration_ms() -> u64 {
    (record_len() as f64 * 1000.0 / RATE).ceil() as u64
}

// ---------------------------------------------------------------------------
// Time base

/// Maps sample indices of a recording to times (seconds on one clock) via
/// measured points, interpolating linearly between them and extrapolating
/// at the nominal rate beyond the ends.
#[derive(Debug, Clone, Default)]
pub struct TimeMap {
    /// (sample index, seconds), sorted by index.
    points: Vec<(f64, f64)>,
}

impl TimeMap {
    /// Sample 0 at `t0` seconds, [`RATE`] samples per second.
    pub fn linear(t0: f64) -> Self {
        TimeMap {
            points: vec![(0.0, t0)],
        }
    }

    pub fn from_points(mut points: Vec<(f64, f64)>) -> Self {
        points.sort_by(|a, b| a.0.total_cmp(&b.0));
        points.dedup_by(|a, b| a.0 == b.0);
        TimeMap { points }
    }

    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    /// Time of (fractional) sample `idx`.
    pub fn time_at(&self, idx: f64) -> f64 {
        let p = &self.points;
        if p.is_empty() {
            return idx / RATE;
        }
        let i = p.partition_point(|q| q.0 <= idx);
        if i == 0 {
            return p[0].1 + (idx - p[0].0) / RATE;
        }
        if i == p.len() {
            let l = p[p.len() - 1];
            return l.1 + (idx - l.0) / RATE;
        }
        let (a, b) = (p[i - 1], p[i]);
        a.1 + (idx - a.0) * (b.1 - a.1) / (b.0 - a.0)
    }

    /// Sample index at time `t` (inverse of [`time_at`](Self::time_at),
    /// assuming time increases with the index).
    pub fn index_at(&self, t: f64) -> f64 {
        let p = &self.points;
        if p.is_empty() {
            return t * RATE;
        }
        let i = p.partition_point(|q| q.1 <= t);
        if i == 0 {
            return p[0].0 + (t - p[0].1) * RATE;
        }
        if i == p.len() {
            let l = p[p.len() - 1];
            return l.0 + (t - l.1) * RATE;
        }
        let (a, b) = (p[i - 1], p[i]);
        a.0 + (t - a.1) * (b.0 - a.0) / (b.1 - a.1)
    }
}

// ---------------------------------------------------------------------------
// FFT (iterative radix-2; sizes here are ≤ 2^17)

#[derive(Debug, Clone, Copy, Default)]
struct Cx {
    re: f64,
    im: f64,
}

fn fft(a: &mut [Cx], inverse: bool) {
    let n = a.len();
    debug_assert!(n.is_power_of_two());
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            a.swap(i, j);
        }
    }
    let sign = if inverse { 1.0 } else { -1.0 };
    let mut len = 2;
    while len <= n {
        let ang = sign * 2.0 * PI / len as f64;
        let (wr, wi) = (ang.cos(), ang.sin());
        for start in (0..n).step_by(len) {
            let (mut cr, mut ci) = (1.0, 0.0);
            for k in 0..len / 2 {
                let u = a[start + k];
                let v = a[start + k + len / 2];
                let tr = v.re * cr - v.im * ci;
                let ti = v.re * ci + v.im * cr;
                a[start + k] = Cx {
                    re: u.re + tr,
                    im: u.im + ti,
                };
                a[start + k + len / 2] = Cx {
                    re: u.re - tr,
                    im: u.im - ti,
                };
                let nr = cr * wr - ci * wi;
                ci = cr * wi + ci * wr;
                cr = nr;
            }
        }
        len <<= 1;
    }
    if inverse {
        let s = 1.0 / n as f64;
        for x in a.iter_mut() {
            x.re *= s;
            x.im *= s;
        }
    }
}

/// Normalised envelope correlation of `x` against `template` for every lag
/// `0..=x.len() - template.len()`: |analytic xcorr| / (‖t‖·‖x[lag..lag+L]‖),
/// in 0..≈1.
fn ncc_envelope(x: &[f32], template: &[f32]) -> Vec<f32> {
    let (n, l) = (x.len(), template.len());
    if n < l || l == 0 {
        return Vec::new();
    }
    let m = (n + l).next_power_of_two();
    let mut xf = vec![Cx::default(); m];
    for (d, s) in xf.iter_mut().zip(x) {
        d.re = *s as f64;
    }
    let mut tf = vec![Cx::default(); m];
    for (d, s) in tf.iter_mut().zip(template) {
        d.re = *s as f64;
    }
    fft(&mut xf, false);
    fft(&mut tf, false);
    // Cross-correlation spectrum X·conj(T), made analytic: positive
    // frequencies doubled, negative ones removed.
    for (k, (a, b)) in xf.iter_mut().zip(&tf).enumerate() {
        let re = a.re * b.re + a.im * b.im;
        let im = a.im * b.re - a.re * b.im;
        let w = if k == 0 || k == m / 2 {
            1.0
        } else if k < m / 2 {
            2.0
        } else {
            0.0
        };
        *a = Cx {
            re: re * w,
            im: im * w,
        };
    }
    fft(&mut xf, true);
    let t_norm = template
        .iter()
        .map(|v| (*v as f64).powi(2))
        .sum::<f64>()
        .sqrt();
    // Running energy of x over the template length.
    let mut prefix = Vec::with_capacity(n + 1);
    prefix.push(0.0f64);
    let mut acc = 0.0;
    for v in x {
        acc += (*v as f64).powi(2);
        prefix.push(acc);
    }
    (0..=n - l)
        .map(|lag| {
            let e = (prefix[lag + l] - prefix[lag]).max(0.0).sqrt();
            let c = xf[lag];
            let mag = (c.re * c.re + c.im * c.im).sqrt();
            if e * t_norm < 1e-9 {
                0.0
            } else {
                (mag / (e * t_norm)) as f32
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Detection

/// One chirp found in the received audio.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChirpHit {
    /// Round trip of this chirp.
    pub delay_ms: f64,
    /// Normalised correlation at the peak (0..1; 1 = undistorted copy).
    pub ncc: f32,
    /// Peak-to-sidelobe ratio: the peak over the highest correlation more
    /// than 2 ms away from it (echoes count as sidelobes).
    pub psr: f32,
}

/// Peak in a correlation curve: (fractional lag, value, psr).
fn pick_peak(ncc: &[f32]) -> Option<(f64, f32, f32)> {
    let max = ncc.iter().copied().fold(0.0f32, f32::max);
    if max <= 0.0 {
        return None;
    }
    let thr = max * FIRST_PEAK_FRACTION;
    let mut best = None;
    for i in 0..ncc.len() {
        if ncc[i] < thr {
            continue;
        }
        let lo = i.saturating_sub(PEAK_NEIGHBOURHOOD);
        let hi = (i + PEAK_NEIGHBOURHOOD + 1).min(ncc.len());
        if ncc[lo..hi].iter().all(|v| *v <= ncc[i]) {
            best = Some(i);
            break;
        }
    }
    let i = best?;
    let mut frac = 0.0;
    if i > 0 && i + 1 < ncc.len() {
        let (a, b, c) = (ncc[i - 1] as f64, ncc[i] as f64, ncc[i + 1] as f64);
        let den = a - 2.0 * b + c;
        if den.abs() > 1e-12 {
            frac = (0.5 * (a - c) / den).clamp(-0.5, 0.5);
        }
    }
    let excl = samples(2.0);
    let side = ncc
        .iter()
        .enumerate()
        .filter(|(j, _)| j.abs_diff(i) > excl)
        .map(|(_, v)| *v)
        .fold(0.0f32, f32::max);
    let psr = if side > 0.0 {
        ncc[i] / side
    } else {
        f32::INFINITY
    };
    Some((i as f64 + frac, ncc[i], psr))
}

/// Finds one chirp in `recv` that was sent at `send_s` (seconds on the clock
/// of `map`). `None` if the window is outside the recording or nothing
/// correlates well enough.
pub fn find_chirp(recv: &[f32], map: &TimeMap, template: &[f32], send_s: f64) -> Option<ChirpHit> {
    let start = map.index_at(send_s - PRE_MS / 1000.0).floor().max(0.0) as usize;
    let end = (map.index_at(send_s + MAX_ROUND_TRIP_MS / 1000.0).ceil() as usize + template.len())
        .min(recv.len());
    if end <= start || end - start < template.len() {
        return None;
    }
    let ncc = ncc_envelope(&recv[start..end], template);
    let (lag, peak, psr) = pick_peak(&ncc)?;
    if peak < FOUND_NCC {
        return None;
    }
    let t = map.time_at(start as f64 + lag);
    Some(ChirpHit {
        delay_ms: (t - send_s) * 1000.0,
        ncc: peak,
        psr,
    })
}

/// Outcome of one measurement.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RoundTripResult {
    /// Per chirp, in send order; `None` = not found.
    pub chirps: Vec<Option<ChirpHit>>,
    /// Median round trip of the chirps found.
    pub median_ms: Option<f64>,
    /// Max − min of the chirps found.
    pub spread_ms: f64,
    pub found: usize,
    pub expected: usize,
    /// Median correlation of the chirps found.
    pub ncc: f32,
    pub reliable: bool,
}

fn median(v: &mut [f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let n = v.len();
    Some(if n % 2 == 1 {
        v[n / 2]
    } else {
        0.5 * (v[n / 2 - 1] + v[n / 2])
    })
}

impl RoundTripResult {
    pub fn from_hits(chirps: Vec<Option<ChirpHit>>) -> Self {
        let mut delays: Vec<f64> = chirps.iter().flatten().map(|h| h.delay_ms).collect();
        let mut nccs: Vec<f64> = chirps.iter().flatten().map(|h| h.ncc as f64).collect();
        let found = delays.len();
        let spread_ms = if found > 0 {
            delays.iter().copied().fold(f64::MIN, f64::max)
                - delays.iter().copied().fold(f64::MAX, f64::min)
        } else {
            0.0
        };
        let median_ms = median(&mut delays);
        let ncc = median(&mut nccs).unwrap_or(0.0) as f32;
        let reliable = found >= MIN_FOUND && ncc >= WEAK_NCC && spread_ms <= MAX_SPREAD_MS;
        RoundTripResult {
            expected: chirps.len(),
            chirps,
            median_ms,
            spread_ms,
            found,
            ncc,
            reliable,
        }
    }

    pub fn label(&self) -> &'static str {
        if self.reliable {
            "betrouwbaar"
        } else {
            "onbetrouwbaar"
        }
    }

    /// One Dutch line for the window, the log and "Statistieken kopiëren".
    pub fn line(&self) -> String {
        match self.median_ms {
            Some(m) => format!(
                "Rondetijd {m:.1} ms (spreiding {:.1} ms, {}/{} chirps, correlatie {:.2}, {})",
                self.spread_ms,
                self.found,
                self.expected,
                self.ncc,
                self.label()
            ),
            None => format!(
                "Rondetijd: geen chirp gevonden (0/{}, onbetrouwbaar)",
                self.expected
            ),
        }
    }

    /// Per-chirp details for the log.
    pub fn details(&self) -> String {
        self.chirps
            .iter()
            .enumerate()
            .map(|(k, h)| match h {
                Some(h) => format!(
                    "#{}: {:.2} ms (corr {:.2}, psr {:.1})",
                    k + 1,
                    h.delay_ms,
                    h.ncc,
                    h.psr
                ),
                None => format!("#{}: niet gevonden", k + 1),
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// Advice when the result is not reliable (spec "Edge Cases").
    pub fn tip(&self) -> Option<&'static str> {
        (!self.reliable).then_some(
            "Tip: zet Sonar en ClearCast uit en houd de microfoon dichter bij de oorschelp.",
        )
    }
}

/// Analyses a whole measurement: `recv` is what came back (time base
/// `map`), `send_s[k]` the send time of chirp *k* on the same clock
/// (`None` = not sent, e.g. aborted).
pub fn analyse(recv: &[i16], map: &TimeMap, send_s: &[Option<f64>]) -> RoundTripResult {
    let x: Vec<f32> = recv.iter().map(|s| *s as f32 / 32768.0).collect();
    let template = chirp();
    let hits = send_s
        .iter()
        .map(|s| s.and_then(|s| find_chirp(&x, map, &template, s)))
        .collect();
    RoundTripResult::from_hits(hits)
}

// ---------------------------------------------------------------------------
// Clock estimate for the audio threads

/// Estimates when sample counter 0 of an audio stream was (or will be)
/// played/captured, from callback wake-up times. A callback can only wake
/// *late*, never early, so the minimum of `now − counter / rate` over recent
/// callbacks is the best estimate. Two half-second buckets keep it fresh
/// (clock drift, an underrun shifting the stream). Realtime-safe: plain
/// arithmetic, no allocation.
#[derive(Debug, Clone, Copy)]
pub struct StreamClock {
    cur_min: f64,
    prev_min: f64,
    bucket_start: f64,
}

impl Default for StreamClock {
    fn default() -> Self {
        StreamClock {
            cur_min: f64::INFINITY,
            prev_min: f64::INFINITY,
            bucket_start: f64::NEG_INFINITY,
        }
    }
}

const CLOCK_BUCKET_S: f64 = 0.5;

impl StreamClock {
    /// `now_s`: the moment sample `counter` is (being) captured/played.
    /// Returns the current estimate of the time of sample 0.
    pub fn update(&mut self, now_s: f64, counter: f64) -> f64 {
        let b = now_s - counter / RATE;
        if now_s - self.bucket_start >= CLOCK_BUCKET_S {
            self.prev_min = self.cur_min;
            self.cur_min = b;
            self.bucket_start = now_s;
        } else {
            self.cur_min = self.cur_min.min(b);
        }
        self.base()
    }

    pub fn base(&self) -> f64 {
        self.cur_min.min(self.prev_min)
    }

    /// Estimated time of sample `counter`.
    pub fn time_of(&self, counter: f64) -> f64 {
        self.base() + counter / RATE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn unit(&mut self) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }
        /// Roughly Gaussian (sum of 4 uniforms), unit variance.
        fn gauss(&mut self) -> f64 {
            let s: f64 = (0..4).map(|_| self.unit()).sum();
            (s - 2.0) * (3.0f64).sqrt()
        }
    }

    const T0: f64 = 10.0;

    /// Received stream: each chirp of the sequence comes back after
    /// `delay_ms` (fractional) with `gain`, plus `echoes` (extra delay ms,
    /// gain). Sent chirp k at T0 + offset(k); recording starts at T0.
    fn received(delays_ms: &[f64], gain: f64, echoes: &[(f64, f64)]) -> Vec<f64> {
        let mut out = vec![0.0; record_len()];
        for (k, d) in delays_ms.iter().enumerate() {
            let paths = std::iter::once((0.0, gain)).chain(echoes.iter().copied());
            for (extra, g) in paths {
                let start = chirp_offset(k) as f64 / RATE + (d + extra) / 1000.0;
                let i0 = (start * RATE).floor() as usize;
                for i in i0..(i0 + chirp_len() + 2).min(out.len()) {
                    out[i] += g * CHIRP_AMP * chirp_at(i as f64 / RATE - start);
                }
            }
        }
        out
    }

    fn to_i16(x: &[f64]) -> Vec<i16> {
        x.iter()
            .map(|v| (v * 32767.0).round().clamp(-32768.0, 32767.0) as i16)
            .collect()
    }

    fn send_times() -> Vec<Option<f64>> {
        (0..COUNT)
            .map(|k| Some(T0 + chirp_offset(k) as f64 / RATE))
            .collect()
    }

    fn run(x: &[f64]) -> RoundTripResult {
        analyse(&to_i16(x), &TimeMap::linear(T0), &send_times())
    }

    fn assert_close(r: &RoundTripResult, want: &[f64], tol_ms: f64) {
        for (k, (h, w)) in r.chirps.iter().zip(want).enumerate() {
            let h = h.unwrap_or_else(|| panic!("chirp {k} not found: {r:?}"));
            assert!(
                (h.delay_ms - w).abs() <= tol_ms,
                "chirp {k}: {:.4} ms, want {w:.4} ± {tol_ms} ({r:?})",
                h.delay_ms
            );
        }
    }

    #[test]
    fn sequence_fits_in_the_time_limit() {
        let s = sequence();
        assert_eq!(s.len(), sequence_len());
        assert!(duration_ms() < 6000, "{} ms", duration_ms());
        let peak = s.iter().map(|v| v.unsigned_abs()).max().unwrap();
        assert!((7000..9000).contains(&peak), "peak {peak}");
        // Faded edges: no click at the start or end of a chirp.
        assert!(s[0].abs() < 10 && s[chirp_len() - 1].abs() < 50);
        assert!(s[chirp_len() + 10..chirp_offset(1)].iter().all(|v| *v == 0));
    }

    #[test]
    fn fft_roundtrip_and_known_spectrum() {
        let mut a: Vec<Cx> = (0..64)
            .map(|i| Cx {
                re: (2.0 * PI * 5.0 * i as f64 / 64.0).cos(),
                im: 0.0,
            })
            .collect();
        let orig = a.clone();
        fft(&mut a, false);
        assert!((a[5].re - 32.0).abs() < 1e-9 && (a[59].re - 32.0).abs() < 1e-9);
        assert!(a[6].re.abs() < 1e-9);
        fft(&mut a, true);
        for (x, y) in a.iter().zip(&orig) {
            assert!((x.re - y.re).abs() < 1e-9 && x.im.abs() < 1e-9);
        }
    }

    #[test]
    fn exact_and_fractional_delays() {
        for want in [
            [12.0, 12.0, 12.0, 12.0, 12.0],
            [37.31, 37.52, 37.0, 37.77, 37.4],
            [101.0104, 100.99, 101.25, 100.8, 101.1],
            [450.6, 450.6, 450.6, 450.6, 450.6],
        ] {
            let r = run(&received(&want, 0.8, &[]));
            assert_close(&r, &want, 0.02);
            assert!(r.reliable, "{r:?}");
            assert_eq!(r.found, 5);
            assert!(r.ncc > 0.95, "{}", r.ncc);
        }
    }

    #[test]
    fn noise_at_several_snrs() {
        let want = [63.27; 5];
        let clean = received(&want, 1.0, &[]);
        // Signal power while a chirp sounds.
        let p_sig = (CHIRP_AMP * CHIRP_AMP) / 2.0;
        for (snr_db, tol, reliable) in [
            (20.0, 0.02, true),
            (10.0, 0.05, true),
            (0.0, 0.1, true),
            (-6.0, 0.25, true),
        ] {
            let sigma = (p_sig / 10f64.powf(snr_db / 10.0)).sqrt();
            let mut rng = Rng(snr_db as u64 + 3);
            let x: Vec<f64> = clean.iter().map(|v| v + sigma * rng.gauss()).collect();
            let r = run(&x);
            assert_close(&r, &want, tol);
            assert_eq!(r.reliable, reliable, "snr {snr_db}: {r:?}");
        }
        // Pure noise: nothing found, unreliable.
        let mut rng = Rng(99);
        let x: Vec<f64> = (0..record_len()).map(|_| 0.05 * rng.gauss()).collect();
        let r = run(&x);
        assert!(r.found <= 1 && !r.reliable, "{r:?}");
        assert!(r.tip().is_some());
    }

    #[test]
    fn filtering_and_clipping() {
        let want = [80.5; 5];
        let x = received(&want, 1.0, &[]);
        // First-order high-pass at 1 kHz (phone-like headset mic) ...
        let a = 1.0 / (1.0 + 2.0 * PI * 1000.0 / RATE);
        let mut y = vec![0.0; x.len()];
        let (mut px, mut py) = (0.0, 0.0);
        for (i, v) in x.iter().enumerate() {
            py = a * (py + v - px);
            px = *v;
            y[i] = py;
        }
        // ... then hard clipping at 30 % of the peak, plus a 4 kHz low-pass.
        let clip = 0.3 * CHIRP_AMP;
        let b = 1.0 - (-2.0 * PI * 4000.0 / RATE).exp();
        let mut lp = 0.0;
        let z: Vec<f64> = y
            .iter()
            .map(|v| {
                lp += b * (v.clamp(-clip, clip) - lp);
                lp
            })
            .collect();
        let r = run(&z);
        assert_close(&r, &want, 0.3);
        assert!(r.reliable, "{r:?}");
        // Inverted polarity changes nothing.
        let inv: Vec<f64> = x.iter().map(|v| -v).collect();
        assert_close(&run(&inv), &want, 0.02);
    }

    #[test]
    fn missing_chirps() {
        let want = [55.0; 5];
        let mut x = received(&want, 1.0, &[]);
        // Chirps 2 and 4 never came back.
        for k in [1, 3] {
            let o = chirp_offset(k);
            x[o..o + samples(CYCLE_MS) - 1].fill(0.0);
        }
        let r = run(&x);
        assert_eq!(r.found, 3);
        assert!(r.chirps[1].is_none() && r.chirps[3].is_none());
        assert!((r.median_ms.unwrap() - 55.0).abs() < 0.02);
        assert!(r.reliable, "3 of 5 is still enough: {r:?}");
        let o = chirp_offset(2);
        x[o..o + samples(CYCLE_MS) - 1].fill(0.0);
        let r = run(&x);
        assert_eq!(r.found, 2);
        assert!(!r.reliable);
        assert!(r.line().contains("2/5"), "{}", r.line());
    }

    #[test]
    fn double_echo_picks_the_direct_path() {
        let want = [70.0; 5];
        // A weaker echo 25 ms later, a stronger one 12 ms later (headset
        // processing), and a far one at 300 ms: always the first arrival.
        for echoes in [
            vec![(25.0, 0.6)],
            vec![(12.0, 1.1)],
            vec![(4.0, 0.9), (300.0, 0.9)],
        ] {
            let r = run(&received(&want, 1.0, &echoes));
            assert_close(&r, &want, 0.05);
            assert!(r.chirps[0].unwrap().psr < 2.0);
        }
        // An echo far below the direct sound is just a sidelobe.
        let r = run(&received(&want, 1.0, &[(20.0, 0.3)]));
        assert_close(&r, &want, 0.05);
        assert!(r.reliable);
    }

    #[test]
    fn spread_over_2ms_is_unreliable() {
        let want = [40.0, 40.5, 43.0, 40.2, 40.1];
        let r = run(&received(&want, 1.0, &[]));
        assert_close(&r, &want, 0.02);
        assert!((r.spread_ms - 3.0).abs() < 0.05);
        assert!(!r.reliable);
        assert!((r.median_ms.unwrap() - 40.2).abs() < 0.02);
    }

    #[test]
    fn time_map_interpolates_and_inverts() {
        let m = TimeMap::from_points(vec![(0.0, 1.0), (48_000.0, 2.001), (96_000.0, 3.0)]);
        assert!((m.time_at(24_000.0) - 1.5005).abs() < 1e-9);
        assert!((m.time_at(-480.0) - 0.99).abs() < 1e-9);
        assert!((m.time_at(96_480.0) - 3.01).abs() < 1e-9);
        for idx in [-100.0, 0.0, 1234.5, 50_000.0, 100_000.0] {
            assert!((m.index_at(m.time_at(idx)) - idx).abs() < 1e-6);
        }
        // A drifting receive clock: chirp still at the right time.
        let want = [30.0; 5];
        let x = to_i16(&received(&want, 1.0, &[]));
        let rate_err = 1.0 + 200e-6; // recording clock runs 200 ppm slow
        let pts = (0..=6)
            .map(|s| {
                let idx = s as f64 * RATE;
                (idx, T0 + idx / RATE * rate_err)
            })
            .collect();
        let r = analyse(&x, &TimeMap::from_points(pts), &send_times());
        // Chirp k arrives at idx (offset_k + 30 ms) whose time is stretched.
        for (k, h) in r.chirps.iter().enumerate() {
            let idx = chirp_offset(k) as f64 + 0.030 * RATE;
            let expect = (idx / RATE * rate_err - chirp_offset(k) as f64 / RATE) * 1000.0;
            assert!((h.unwrap().delay_ms - expect).abs() < 0.02);
        }
    }

    #[test]
    fn stream_clock_ignores_late_wakeups() {
        let mut c = StreamClock::default();
        let mut rng = Rng(5);
        let base = 3.0;
        // 10 ms callbacks, woken 0..4 ms late, a few on time.
        for n in 1..400u32 {
            let counter = n as f64 * 480.0;
            let late = if n % 7 == 0 { 0.0 } else { rng.unit() * 0.004 };
            c.update(base + counter / RATE + late, counter);
        }
        assert!((c.base() - base).abs() < 1e-9, "{}", c.base() - base);
        assert!((c.time_of(48_000.0) - (base + 1.0)).abs() < 1e-9);
    }
}
