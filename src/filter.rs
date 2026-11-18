//! "Bromfilter": a 2nd-order Butterworth high-pass for the microphone.
//!
//! Removes rumble below speech (desk knocks, fans, mains hum, handling noise)
//! before the noise gate, so it neither reaches the other PC nor keeps the
//! gate open. At 90 Hz it leaves the voice band alone: −0.1 dB at 300 Hz,
//! and the added group delay is ~0.25 ms at 300 Hz and ~0.02 ms at 1 kHz.
//!
//! Direct form II transposed in `f64`: with a corner this low relative to
//! 48 kHz the poles sit very close to the unit circle, where `f32` state
//! would add audible noise. Cost: 5 multiplies per sample. Never allocates.

/// Biquad high-pass (RBJ cookbook, Q = 1/√2).
#[derive(Debug, Clone)]
pub struct HighPass {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl HighPass {
    pub fn new(corner_hz: f32, sample_rate: u32) -> Self {
        let w0 = std::f64::consts::TAU * corner_hz as f64 / sample_rate as f64;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * std::f64::consts::FRAC_1_SQRT_2);
        let a0 = 1.0 + alpha;
        HighPass {
            b0: (1.0 + cos) / 2.0 / a0,
            b1: -(1.0 + cos) / a0,
            b2: (1.0 + cos) / 2.0 / a0,
            a1: -2.0 * cos / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    /// Forget the signal history (when the filter is switched on again).
    pub fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }

    #[inline]
    fn step(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }

    /// Filters `samples` in place.
    pub fn process(&mut self, samples: &mut [i16]) {
        for s in samples.iter_mut() {
            let y = self.step(*s as f64);
            *s = y.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: u32 = 48_000;

    /// Gain in dB of a steady sine through the filter (after settling).
    fn gain_db(freq: f32) -> f64 {
        let mut f = HighPass::new(90.0, FS);
        let amp = 10_000.0;
        let n = FS as usize; // 1 s
        let mut buf: Vec<i16> = (0..n)
            .map(|i| {
                (amp * (std::f64::consts::TAU * freq as f64 * i as f64 / FS as f64).sin()) as i16
            })
            .collect();
        f.process(&mut buf);
        let tail = &buf[n / 2..];
        let rms =
            (tail.iter().map(|&s| (s as f64).powi(2)).sum::<f64>() / tail.len() as f64).sqrt();
        20.0 * (rms / (amp / std::f64::consts::SQRT_2)).log10()
    }

    #[test]
    fn passes_voice_and_removes_rumble() {
        assert!(gain_db(1000.0).abs() < 0.05, "1 kHz: {}", gain_db(1000.0));
        assert!(gain_db(300.0).abs() < 0.2, "300 Hz: {}", gain_db(300.0));
        let g90 = gain_db(90.0);
        assert!((g90 + 3.0).abs() < 0.3, "corner: {g90}");
        assert!(gain_db(50.0) < -9.0, "50 Hz hum: {}", gain_db(50.0));
        assert!(gain_db(20.0) < -24.0, "20 Hz: {}", gain_db(20.0));
    }

    #[test]
    fn removes_dc_and_never_overflows() {
        let mut f = HighPass::new(90.0, FS);
        let mut dc = vec![8_000i16; FS as usize / 10];
        f.process(&mut dc);
        assert!(dc[dc.len() - 1].abs() <= 1, "DC left: {}", dc[dc.len() - 1]);
        // Full-scale square wave: the overshoot is clamped, not wrapped.
        let mut sq: Vec<i16> = (0..4800)
            .map(|i| {
                if (i / 240) % 2 == 0 {
                    i16::MAX
                } else {
                    i16::MIN
                }
            })
            .collect();
        f.reset();
        f.process(&mut sq);
        // At the edges MIN -> MAX (sample 480) and MAX -> MIN (720) the
        // filter overshoots full scale: clamped to the same sign, not wrapped.
        assert_eq!(sq[480], i16::MAX);
        assert_eq!(sq[720], i16::MIN);
    }

    #[test]
    fn silence_stays_silent_and_reset_clears_history() {
        let mut f = HighPass::new(90.0, FS);
        let mut loud = vec![20_000i16; 480];
        f.process(&mut loud);
        f.reset();
        let mut zero = vec![0i16; 480];
        f.process(&mut zero);
        assert!(zero.iter().all(|&s| s == 0));
    }
}
