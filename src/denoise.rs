//! Noise reduction without extra delay (experiment `noise_expander`).
//!
//! The gate silences the microphone between sentences, but while it is open
//! the room comes along: fan and PC noise arrives in gusts, with every
//! sentence. Usual noise suppression (RNNoise, WebRTC) works on blocks of
//! 10–20 ms and adds that much delay. This is a dynamic equaliser instead:
//! ten bands, each turned down (at most [`MAX_CUT_DB`]) while it holds
//! nothing but the steady noise of the room. The filters are minimum-phase
//! and work sample by sample, so nothing waits for a block, and with every
//! band open the signal passes unchanged, bit for bit.
//!
//! What it does not do: noise in a band where there is speech at that moment
//! stays (the speech covers most of it), and sounds that come and go, such
//! as a keyboard, are not steady noise.
//!
//! Per band: average power of the raw microphone over a few tens of
//! milliseconds, against the noise floor (quietest tenth of a second of the
//! last few seconds, corrected for being the *quietest*). A loud onset lifts
//! that average within a millisecond, so words start undamaged. Runs on the
//! capture thread: no allocation, about 60 multiplies per sample.

use std::f32::consts::PI;

/// Most a band is turned down.
pub const MAX_CUT_DB: f32 = 12.0;
/// Centre of the bands; the last one is a shelf: everything above.
const CENTRES: [f32; BANDS] = [
    110.0, 180.0, 290.0, 460.0, 740.0, 1180.0, 1900.0, 3000.0, 4900.0, 6800.0,
];
const BANDS: usize = 10;
/// Width of the bands (centres are 0.69 octave apart).
const Q: f32 = 1.6;
/// Neighbouring filters overlap; with this share each, all bands down
/// together give `MAX_CUT_DB`.
const SHARE: f32 = 0.62;
/// The shelf has a neighbour on one side only.
const SHELF_SHARE: f32 = 0.9;
/// Up to this far above the floor a band holds noise; beyond the second it
/// is fully open.
const NOISE_BELOW_DB: f32 = 4.0;
const SPEECH_ABOVE_DB: f32 = 9.0;
/// The floor is the quietest of the last `BLOCKS` blocks of `BLOCK_S`.
const BLOCKS: usize = 48;
const BLOCK_S: f32 = 0.1;
/// Longest averaging time for the decision, in steps.
const LONGEST: usize = 64;

/// State-variable filter (A. Simper): stays well-behaved while its gain
/// changes all the time.
#[derive(Debug, Clone, Copy, Default)]
struct Svf {
    ic1: f32,
    ic2: f32,
}

impl Svf {
    /// (band, low) outputs for damping `k` and frequency `g`.
    #[inline]
    fn step(&mut self, x: f32, a: &[f32; 3]) -> (f32, f32) {
        let v3 = x - self.ic2;
        let v1 = a[0] * self.ic1 + a[1] * v3;
        let v2 = self.ic2 + a[1] * self.ic1 + a[2] * v3;
        self.ic1 = 2.0 * v1 - self.ic1;
        self.ic2 = 2.0 * v2 - self.ic2;
        (v1, v2)
    }
}

fn coefficients(g: f32, k: f32) -> [f32; 3] {
    let a1 = 1.0 / (1.0 + g * (g + k));
    [a1, g * a1, g * g * a1]
}

#[derive(Debug, Clone)]
struct Band {
    g: f32,
    analysis: [f32; 3],
    listen: Svf,
    filter: Svf,
    /// Power of the last `span` steps (ring).
    recent: [f32; LONGEST],
    span: usize,
    /// Mean power per block (ring), the block being filled, and how much
    /// lower than the average the quietest of so many blocks comes out.
    blocks: [f32; BLOCKS],
    filling: f32,
    bias: f32,
    floor: f32,
    /// Current gain in dB (0 = open).
    gain_db: f32,
}

/// See the module docs.
#[derive(Debug, Clone)]
pub struct Denoiser {
    bands: [Band; BANDS],
    rate: f32,
    /// Steps (calls) so far.
    steps: usize,
    /// Steps in the block being filled, blocks filled so far.
    in_block: usize,
    filled: usize,
}

/// Samples per call.
const STEP: usize = crate::protocol::FRAME_SAMPLES;

impl Denoiser {
    pub fn new(sample_rate: u32) -> Self {
        let rate = sample_rate as f32;
        let bands = CENTRES.map(|f| {
            let g = (PI * f / rate).tan();
            let width = f / Q;
            let step_s = STEP as f32 / rate;
            // Noise in a narrow band swings slowly: average it for longer.
            let span = (6.0 / width / step_s).clamp(12.0, LONGEST as f32) as usize;
            Band {
                g,
                analysis: coefficients(g, 1.0 / Q),
                listen: Svf::default(),
                filter: Svf::default(),
                recent: [0.0; LONGEST],
                span,
                blocks: [f32::MAX; BLOCKS],
                filling: 0.0,
                bias: quietest_block(width),
                floor: 0.0,
                gain_db: 0.0,
            }
        });
        Denoiser {
            bands,
            rate,
            steps: 0,
            in_block: 0,
            filled: 0,
        }
    }

    /// `raw`: the microphone, to listen to. `out`: the same moment after the
    /// gate, filtered in place. One frame of 1 ms per call.
    pub fn process(&mut self, raw: &[i16], out: &mut [i16]) {
        self.listen(raw);
        for (i, b) in self.bands.iter_mut().enumerate() {
            if b.gain_db > -0.05 && b.filter.ic1.abs() < 0.5 && b.filter.ic2.abs() < 0.5 {
                continue;
            }
            b.apply(out, i + 1 == BANDS);
        }
    }

    fn listen(&mut self, raw: &[i16]) {
        let n = raw.len() as f32;
        let dt = n / self.rate;
        let smooth = |tau: f32| 1.0 - (-dt / tau).exp();
        // Opening within a few ms keeps the start of a word; closing slowly
        // keeps its end and avoids a warbling remainder.
        let (open, close) = (smooth(0.002), smooth(0.060));
        self.in_block += 1;
        let block_done = self.in_block as f32 * dt >= BLOCK_S;
        for (i, b) in self.bands.iter_mut().enumerate() {
            let mut sum = 0.0;
            for s in raw {
                let x = *s as f32;
                let (band, low) = b.listen.step(x, &b.analysis);
                let y = if i + 1 == BANDS {
                    x - band / Q - low
                } else {
                    band / Q
                };
                sum += y * y;
            }
            let p = sum / n + 1e-3;
            b.recent[self.steps % b.span] = p;
            let mean = b.recent[..b.span].iter().sum::<f32>() / b.span as f32;
            b.filling += p;
            if block_done {
                b.blocks[self.filled % BLOCKS] = b.filling / self.in_block as f32;
                b.filling = 0.0;
                b.floor = b.blocks.iter().copied().fold(f32::MAX, f32::min) / b.bias;
            }
            let want = if self.filled < BLOCKS / 4 {
                0.0 // still getting to know the room
            } else {
                let above = 10.0 * (mean / b.floor).log10();
                let t = (above - NOISE_BELOW_DB) / (SPEECH_ABOVE_DB - NOISE_BELOW_DB);
                -MAX_CUT_DB * (1.0 - t.clamp(0.0, 1.0))
            };
            b.gain_db += (want - b.gain_db) * if want > b.gain_db { open } else { close };
        }
        self.steps += 1;
        if block_done {
            self.in_block = 0;
            self.filled += 1;
        }
    }

    /// Forgets the filter history (when switched on again).
    pub fn reset(&mut self) {
        *self = Denoiser::new(self.rate as u32);
    }
}

/// The quietest of [`BLOCKS`] blocks of steady noise in a band of `width`
/// Hz, relative to the average: a chi-square quantile (Wilson–Hilferty).
fn quietest_block(width: f32) -> f32 {
    const Z: f32 = -2.2; // 1 in 48 is lower
    let v = 2.0 / (9.0 * 2.0 * width * BLOCK_S);
    (1.0 - v + Z * v.sqrt()).powi(3)
}

impl Band {
    /// Bell (or high shelf) with the current gain.
    fn apply(&mut self, out: &mut [i16], shelf: bool) {
        let share = if shelf { SHELF_SHARE } else { SHARE };
        let a = 10f32.powf(self.gain_db * share / 40.0);
        if shelf {
            let k = std::f32::consts::SQRT_2;
            let c = coefficients(self.g * a.sqrt(), k);
            let a2 = a * a;
            for s in out.iter_mut() {
                let x = *s as f32;
                let (band, low) = self.filter.step(x, &c);
                let y = a2 * x + k * (1.0 - a) * a * band + (1.0 - a2) * low;
                *s = y.round().clamp(-32768.0, 32767.0) as i16;
            }
        } else {
            let k = 1.0 / (Q * a);
            let c = coefficients(self.g, k);
            for s in out.iter_mut() {
                let x = *s as f32;
                let (band, _) = self.filter.step(x, &c);
                let y = x + k * (a * a - 1.0) * band;
                *s = y.round().clamp(-32768.0, 32767.0) as i16;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: usize = 48_000;

    fn noise(seed: u64, n: usize, amp: f64) -> Vec<i16> {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..n)
            .map(|_| {
                // xorshift64*
                x ^= x >> 12;
                x ^= x << 25;
                x ^= x >> 27;
                let u = (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64;
                ((u * 2.0 - 1.0) * amp) as i16
            })
            .collect()
    }

    /// Syllable-like bursts of harmonics (180 ms on, 220 ms off).
    fn voice(n: usize, amp: f64) -> Vec<i16> {
        (0..n)
            .map(|i| {
                let t = i as f64 / FS as f64;
                let u = (t % 0.4) / 0.18;
                if u >= 1.0 {
                    return 0;
                }
                let env = (std::f64::consts::PI * u).sin().powi(2);
                let tone: f64 = (1..=20)
                    .map(|k| (std::f64::consts::TAU * 170.0 * k as f64 * t).sin() / k as f64)
                    .sum();
                (amp * env * tone) as i16
            })
            .collect()
    }

    /// Decides on `raw`, filters `part`.
    fn run(d: &mut Denoiser, raw: &[i16], part: &[i16]) -> Vec<i16> {
        let mut out = part.to_vec();
        for (r, o) in raw.chunks(STEP).zip(out.chunks_mut(STEP)) {
            d.process(r, o);
        }
        out
    }

    fn db(x: &[i16]) -> f64 {
        let p = x.iter().map(|s| (*s as f64).powi(2)).sum::<f64>() / x.len() as f64;
        10.0 * p.max(1e-9).log10()
    }

    #[test]
    fn turns_down_steady_noise() {
        let n = noise(1, 8 * FS, 200.0);
        let out = run(&mut Denoiser::new(FS as u32), &n, &n);
        // Untouched until it knows the room.
        assert_eq!(out[..FS], n[..FS]);
        let cut = db(&out[4 * FS..]) - db(&n[4 * FS..]);
        println!("steady noise {cut:.1} dB");
        assert!((-13.0..-9.0).contains(&cut), "{cut}");
    }

    #[test]
    fn leaves_the_voice_alone_and_adds_no_delay() {
        let n = 10 * FS;
        let (v, z) = (voice(n, 4000.0), noise(2, n, 200.0));
        let mix: Vec<i16> = v.iter().zip(&z).map(|(a, b)| a + b).collect();
        let v_out = run(&mut Denoiser::new(FS as u32), &mix, &v);
        let z_out = run(&mut Denoiser::new(FS as u32), &mix, &z);
        let tail = 5 * FS..n;
        let loss = db(&v_out[tail.clone()]) - db(&v[tail.clone()]);
        let cut = db(&z_out[tail.clone()]) - db(&z[tail.clone()]);
        println!("voice {loss:.2} dB, noise while talking {cut:.1} dB");
        assert!(loss.abs() < 0.3, "{loss}");
        assert!(cut < -3.0, "{cut}");
        // Best match with the original within 0.1 ms (a filter that is just
        // closing shifts the phase a little; a block would be 480 samples).
        let at = |lag: usize| -> f64 {
            tail.clone()
                .take(FS)
                .map(|i| v[i] as f64 * v_out[i + lag] as f64)
                .sum()
        };
        let lag = (0..600).max_by(|a, b| at(*a).total_cmp(&at(*b))).unwrap();
        println!("lag {lag} samples");
        assert!(lag <= 5, "delayed by {lag} samples");
    }

    #[test]
    fn follows_a_fan_that_speeds_up() {
        let mut d = Denoiser::new(FS as u32);
        let quiet = noise(3, 6 * FS, 50.0);
        run(&mut d, &quiet, &quiet);
        let loud = noise(4, 8 * FS, 300.0);
        let out = run(&mut d, &loud, &loud);
        // At first that could be speech; within the memory of the floor it
        // is recognised as the new background.
        let cut = db(&out[6 * FS..]) - db(&loud[6 * FS..]);
        assert!(cut < -9.0, "{cut}");
    }

    #[test]
    fn silence_and_full_scale_are_harmless() {
        let mut d = Denoiser::new(FS as u32);
        let zero = vec![0i16; 6 * FS];
        assert!(run(&mut d, &zero, &zero).iter().all(|s| *s == 0));
        let square: Vec<i16> = (0..FS)
            .map(|i| if (i / 240) % 2 == 0 { 32767 } else { -32768 })
            .collect();
        run(&mut d, &square, &square);
        let q = noise(5, 8 * FS, 200.0);
        let out = run(&mut d, &q, &q);
        assert!(db(&out[7 * FS..]) < db(&q[7 * FS..]) - 8.0, "recovers");
    }
}
