//! Small streaming sample-rate converter for the device side of an
//! exclusive-mode stream whose device rate is not 48 kHz (night run N3,
//! experiment `nova_excl_sweep`). Default behaviour never uses it: every
//! stream that is opened without that experiment runs at 48 kHz (or lets
//! Windows convert in shared mode).
//!
//! * Cubic Hermite (Catmull-Rom) interpolation between the two middle points
//!   of a 4-sample history: cheap, no allocation, continuous phase across
//!   calls, ~3 input samples of delay (60 µs at 48 kHz).
//! * The phase is kept as an exact rational (`phase / out_rate` input
//!   samples), so the long-run ratio is exact: no drift between the device
//!   clock and the 48 kHz side.
//! * No anti-alias filter when decimating (e.g. 96 kHz mic -> 48 kHz); fine
//!   for speech, documented as a risk of the experiment.
//!
//! Runs inside the realtime audio threads: [`Resampler::process`] and
//! [`Resampler::input_for_output`] never allocate.

/// Streaming mono i16 resampler from `in_rate` to `out_rate`.
#[derive(Debug, Clone)]
pub struct Resampler {
    in_rate: u64,
    out_rate: u64,
    /// Position of the next output between `hist[1]` and `hist[2]`, in units
    /// of `1 / out_rate` input samples. `>= out_rate` means "push first".
    phase: u64,
    /// x[-1], x[0], x[1], x[2] around the interpolation interval.
    hist: [f32; 4],
}

impl Resampler {
    /// `in_rate` and `out_rate` in Hz; both must be non-zero.
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        assert!(in_rate > 0 && out_rate > 0, "rates must be non-zero");
        // Reduce the ratio so the phase arithmetic stays small.
        let g = gcd(in_rate as u64, out_rate as u64);
        Resampler {
            in_rate: in_rate as u64 / g,
            out_rate: out_rate as u64 / g,
            phase: 0,
            hist: [0.0; 4],
        }
    }

    /// True when input and output rates are equal (pass-through ratio).
    pub fn is_identity(&self) -> bool {
        self.in_rate == self.out_rate
    }

    /// Exact number of input samples [`Self::process`] will consume to
    /// produce `n_out` output samples from the current state.
    pub fn input_for_output(&self, n_out: usize) -> usize {
        if n_out == 0 {
            return 0;
        }
        ((self.phase + (n_out as u64 - 1) * self.in_rate) / self.out_rate) as usize
    }

    /// Largest number of outputs that `n_in` input samples are guaranteed to
    /// yield (the inverse of [`Self::input_for_output`], rounded down).
    pub fn output_for_input(&self, n_in: usize) -> usize {
        // Output k needs floor((phase + k*in)/out) <= n_in inputs pushed.
        // Largest k with phase + k*in < (n_in + 1) * out.
        let limit = (n_in as u64 + 1) * self.out_rate;
        if self.phase >= limit {
            return 0;
        }
        (((limit - self.phase - 1) / self.in_rate) + 1) as usize
    }

    #[inline]
    fn push(&mut self, x: i16) {
        self.hist = [self.hist[1], self.hist[2], self.hist[3], x as f32];
    }

    /// Converts as much as possible: stops when `output` is full or when the
    /// next output needs an input sample that is not in `input`. Returns
    /// `(consumed, produced)`. State carries over to the next call.
    pub fn process(&mut self, input: &[i16], output: &mut [i16]) -> (usize, usize) {
        let mut used = 0;
        let mut made = 0;
        while made < output.len() {
            while self.phase >= self.out_rate {
                if used == input.len() {
                    return (used, made);
                }
                self.push(input[used]);
                used += 1;
                self.phase -= self.out_rate;
            }
            let t = self.phase as f32 / self.out_rate as f32;
            output[made] = hermite(&self.hist, t);
            made += 1;
            self.phase += self.in_rate;
        }
        (used, made)
    }
}

/// Catmull-Rom cubic between `h[1]` (t = 0) and `h[2]` (t = 1); `h[3]` is
/// the newest sample, so the output lags the input by about three samples.
#[inline]
fn hermite(h: &[f32; 4], t: f32) -> i16 {
    let (xm1, x0, x1, x2) = (h[0], h[1], h[2], h[3]);
    let c1 = 0.5 * (x1 - xm1);
    let c2 = xm1 - 2.5 * x0 + 2.0 * x1 - 0.5 * x2;
    let c3 = 0.5 * (x2 - xm1) + 1.5 * (x0 - x1);
    let y = ((c3 * t + c2) * t + c1) * t + x0;
    y.round().clamp(-32768.0, 32767.0) as i16
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, freq: f64, n: usize, amp: f64) -> Vec<i16> {
        (0..n)
            .map(|i| {
                (amp * (2.0 * std::f64::consts::PI * freq * i as f64 / rate as f64).sin()) as i16
            })
            .collect()
    }

    #[test]
    fn counts_match_process_for_common_ratios() {
        for (a, b) in [
            (44_100, 48_000),
            (48_000, 44_100),
            (96_000, 48_000),
            (48_000, 96_000),
            (16_000, 48_000),
            (32_000, 48_000),
        ] {
            let mut r = Resampler::new(a, b);
            let input = sine(a, 440.0, 20_000, 8000.0);
            let mut out = [0i16; 64];
            let mut pos = 0;
            for chunk in [1usize, 7, 64, 13, 33, 64, 2] {
                let need = r.input_for_output(chunk);
                let (used, made) = r.process(&input[pos..pos + need], &mut out[..chunk]);
                assert_eq!((used, made), (need, chunk), "{a}->{b} chunk {chunk}");
                pos += used;
            }
        }
    }

    #[test]
    fn output_for_input_is_inverse() {
        for (a, b) in [
            (44_100, 48_000),
            (48_000, 44_100),
            (96_000, 48_000),
            (48_000, 96_000),
        ] {
            let mut r = Resampler::new(a, b);
            let input = vec![0i16; 4096];
            let mut out = vec![0i16; 8192];
            for n_in in [0usize, 1, 2, 3, 10, 147, 160, 480, 441] {
                let k = r.output_for_input(n_in);
                assert!(r.input_for_output(k) <= n_in, "{a}->{b} n_in {n_in} k {k}");
                assert!(
                    r.input_for_output(k + 1) > n_in,
                    "{a}->{b} n_in {n_in} k {k}"
                );
                // Advance the state a little so different phases are tested.
                r.process(&input[..5], &mut out[..5]);
            }
        }
    }

    #[test]
    fn long_run_ratio_is_exact() {
        let mut r = Resampler::new(44_100, 48_000);
        let input = vec![100i16; 441];
        let mut out = vec![0i16; 1000];
        let mut produced = 0;
        for _ in 0..1000 {
            // 441 inputs per 10 ms; feed all, collect what comes out.
            let (used, made) = r.process(&input, &mut out);
            assert_eq!(used, 441);
            produced += made;
        }
        // 1000 x 10 ms at 48 kHz = 480_000, give or take the history delay.
        assert!((produced as i64 - 480_000).abs() <= 3, "{produced}");
    }

    #[test]
    fn sine_survives_44k1_to_48k() {
        let freq = 1000.0;
        let input = sine(44_100, freq, 44_100, 10_000.0);
        let mut r = Resampler::new(44_100, 48_000);
        let mut out = vec![0i16; 48_100];
        let (_, made) = r.process(&input, &mut out);
        assert!(made > 47_900);
        // Output n corresponds to input position n*in/out - 3 (history delay).
        let mut max_err = 0.0f64;
        for (n, &y) in out[100..made - 100].iter().enumerate() {
            let n = n + 100;
            let t_in = n as f64 * 44_100.0 / 48_000.0 - 3.0;
            let expect = 10_000.0 * (2.0 * std::f64::consts::PI * freq * t_in / 44_100.0).sin();
            max_err = max_err.max((y as f64 - expect).abs());
        }
        // Cubic interpolation of a 1 kHz tone at 44.1 kHz: well under 1 %.
        assert!(max_err < 60.0, "max error {max_err}");
    }

    #[test]
    fn identity_ratio_is_a_delay() {
        let mut r = Resampler::new(48_000, 48_000);
        assert!(r.is_identity());
        let input: Vec<i16> = (0..100).collect();
        let mut out = vec![0i16; 100];
        let (used, made) = r.process(&input, &mut out);
        assert_eq!((used, made), (99, 100));
        // y[n] = x[n-3] for the exact-ratio case (t == 0 picks h[1]).
        assert_eq!(&out[3..], &input[..97]);
    }

    #[test]
    fn clamps_instead_of_wrapping() {
        let mut r = Resampler::new(44_100, 48_000);
        let input: Vec<i16> = (0..200)
            .map(|i| if i % 2 == 0 { 32767 } else { -32768 })
            .collect();
        let mut out = vec![0i16; 200];
        r.process(&input, &mut out); // overshoot must clamp, not panic/wrap
    }
}
