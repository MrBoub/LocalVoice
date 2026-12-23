//! Fills a short hole in the voice with more of the same voice (experiment
//! `conceal_pitch`), instead of the silence that sounds like a tick.
//!
//! The usual way of voice codecs (G.711 Appendix I): keep the last sound
//! that was played, find the length of its repetition (the pitch period of
//! a voice), and repeat that until audio comes in again. The repeated part
//! is faded out for holes that last: after [`HOLD`] it goes down to
//! silence. When real audio returns it is cross-faded in.
//!
//! No delay: everything is computed when the hole is already there, from
//! sound that has been played.

use crate::protocol::{Frame, FRAME_SAMPLES, SAMPLE_RATE};

/// Longest and shortest repetition looked for: 66 Hz .. 400 Hz.
const MAX_LAG: usize = SAMPLE_RATE as usize * 15 / 1000;
const MIN_LAG: usize = SAMPLE_RATE as usize / 400;
/// Sound that is compared to find the repetition (10 ms).
const TEMPLATE: usize = SAMPLE_RATE as usize / 100;
const HISTORY: usize = MAX_LAG + TEMPLATE;
/// First search on every 8th sample, then exactly around the best one.
const COARSE: usize = 8;
/// Full level this long, then down to silence in [`FADE`].
const HOLD: usize = SAMPLE_RATE as usize / 100;
const FADE: usize = SAMPLE_RATE as usize / 50;
/// Cross-fade from the made-up sound to the real one (3 ms).
const JOIN: usize = SAMPLE_RATE as usize * 3 / 1000;
/// The first made-up sample continues exactly where the last played one
/// ended; that correction dies out in this many samples (1 ms).
const SETTLE: usize = SAMPLE_RATE as usize / 1000;
/// The end of the repeated piece is blended with what came before it, so
/// that the repetition has no seam (1/4 of the period).
const SEAM: usize = 4;

pub struct Concealer {
    /// The last sound played, oldest first.
    history: [f32; HISTORY],
    /// One repetition, seamless.
    cycle: [f32; MAX_LAG],
    lag: usize,
    /// Jump between the last sound played and the start of the cycle.
    jump: f32,
    /// Samples made up in this hole; 0: no hole.
    made: usize,
    /// Samples of the cross-fade back still to do.
    joining: usize,
}

impl Default for Concealer {
    fn default() -> Self {
        Concealer {
            history: [0.0; HISTORY],
            cycle: [0.0; MAX_LAG],
            lag: MIN_LAG,
            jump: 0.0,
            made: 0,
            joining: 0,
        }
    }
}

impl Concealer {
    fn remember(&mut self, frame: &Frame) {
        self.history.copy_within(FRAME_SAMPLES.., 0);
        let new = &mut self.history[HISTORY - FRAME_SAMPLES..];
        for (h, s) in new.iter_mut().zip(frame) {
            *h = *s as f32;
        }
    }

    /// A real frame arrived: joins it to a hole that was filled before it.
    pub fn real(&mut self, frame: &mut Frame) {
        if self.made > 0 && self.joining == 0 {
            self.joining = JOIN;
        }
        if self.joining > 0 {
            for s in frame.iter_mut() {
                if self.joining == 0 {
                    break;
                }
                let old = self.joining as f32 / JOIN as f32;
                let made = self.next_made();
                *s = (*s as f32 * (1.0 - old) + made * old) as i16;
                self.joining -= 1;
            }
            if self.joining == 0 {
                self.made = 0;
            }
        }
        self.remember(frame);
    }

    /// Sound was dropped before the next real frame: that one is blended in
    /// from what would have come.
    pub fn jump(&mut self) {
        self.start();
        self.joining = JOIN;
    }

    /// Nothing to play: writes one frame of made-up sound.
    pub fn hole(&mut self, frame: &mut Frame) {
        if self.made == 0 || self.joining > 0 {
            self.start();
        }
        for s in frame.iter_mut() {
            *s = self.next_made() as i16;
        }
        self.remember(frame);
    }

    fn next_made(&mut self) -> f32 {
        let late = self.made.saturating_sub(HOLD) as f32;
        let gain = (1.0 - late / FADE as f32).max(0.0);
        let settle = 1.0 - (self.made as f32 / SETTLE as f32).min(1.0);
        let s = self.cycle[self.made % self.lag] + self.jump * settle;
        self.made += 1;
        s * gain
    }

    fn start(&mut self) {
        self.made = 0;
        self.joining = 0;
        self.lag = self.find_lag();
        let (lag, end) = (self.lag, HISTORY);
        self.jump = self.history[end - 1] - self.history[end - lag - 1];
        self.cycle[..lag].copy_from_slice(&self.history[end - lag..]);
        // The last part of the cycle flows into its first sample when it
        // repeats: blend it with the sound just before the cycle.
        let seam = lag / SEAM;
        for i in 0..seam {
            let w = (i + 1) as f32 / seam as f32;
            let k = lag - seam + i;
            let before = self.history[end + k - 2 * lag];
            self.cycle[k] = self.cycle[k] * (1.0 - w) + before * w;
        }
    }

    /// The shift at which the last [`TEMPLATE`] samples look most like the
    /// sound before them.
    fn find_lag(&self) -> usize {
        let score = |lag: usize, step: usize| {
            let now = &self.history[HISTORY - TEMPLATE..];
            let then = &self.history[HISTORY - TEMPLATE - lag..HISTORY - lag];
            let (mut xy, mut yy) = (0.0f32, 1.0f32);
            for (a, b) in now.iter().zip(then).step_by(step) {
                xy += a * b;
                yy += b * b;
            }
            xy / yy.sqrt()
        };
        let best = |lags: &mut dyn Iterator<Item = usize>, step| {
            lags.map(|l| (score(l, step), l))
                .fold((f32::MIN, MIN_LAG), |a, b| if b.0 > a.0 { b } else { a })
                .1
        };
        let rough = best(&mut (MIN_LAG..=MAX_LAG).step_by(COARSE / 2), COARSE);
        let (from, to) = (rough.saturating_sub(COARSE), rough + COARSE);
        best(&mut (from.max(MIN_LAG)..=to.min(MAX_LAG)), 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A voice-like sound: a tone of `hz` with overtones.
    fn voice(hz: f64, at: usize) -> f64 {
        let t = at as f64 / SAMPLE_RATE as f64;
        (1..=8)
            .map(|k| (std::f64::consts::TAU * hz * k as f64 * t).sin() * 4000.0 / k as f64)
            .sum()
    }

    /// Plays 100 ms, a hole of `hole` frames, then goes on where it stopped.
    fn play(hz: f64, hole: usize) -> Vec<i16> {
        let mut c = Concealer::default();
        let mut out = Vec::new();
        let mut at = 0;
        for n in 0..200 {
            let mut f: Frame = [0; FRAME_SAMPLES];
            if (100..100 + hole).contains(&n) {
                c.hole(&mut f);
            } else {
                for s in f.iter_mut() {
                    *s = voice(hz, at) as i16;
                    at += 1;
                }
                c.real(&mut f);
            }
            out.extend_from_slice(&f);
        }
        out
    }

    fn largest_step(x: &[i16]) -> i32 {
        let steps = x.windows(2).map(|w| (w[1] as i32 - w[0] as i32).abs());
        steps.max().unwrap()
    }

    #[test]
    fn a_voice_goes_on_through_a_short_hole() {
        for hz in [90.0, 137.0, 210.0, 333.0] {
            for hole in [1, 3, 8] {
                let out = play(hz, hole);
                let from = 100 * FRAME_SAMPLES;
                let to = from + hole * FRAME_SAMPLES;
                let normal = crate::gate::rms(&out[from - 960..from]);
                let inside = crate::gate::rms(&out[from..to]);
                if hole == 8 {
                    assert!(
                        (inside / normal - 1.0).abs() < 0.2,
                        "{hz} Hz: {inside} / {normal}"
                    );
                }
                // No tick at either end.
                let usual = largest_step(&out[from - 960..from]);
                let around = largest_step(&out[from - 48..to + 480]);
                assert!(
                    around < usual * 5 / 4,
                    "{hz} Hz, {hole} ms: {around} / {usual}"
                );
            }
        }
    }

    #[test]
    fn dropping_a_piece_makes_no_tick() {
        for hz in [90.0, 137.0, 210.0] {
            let mut c = Concealer::default();
            let (mut out, mut at) = (Vec::new(), 0);
            for n in 0..200 {
                if n == 100 {
                    at += 5 * FRAME_SAMPLES + 17;
                    c.jump();
                }
                let mut f: Frame = [0; FRAME_SAMPLES];
                for s in f.iter_mut() {
                    *s = voice(hz, at) as i16;
                    at += 1;
                }
                c.real(&mut f);
                out.extend_from_slice(&f);
            }
            let from = 100 * FRAME_SAMPLES;
            let usual = largest_step(&out[from - 960..from]);
            let around = largest_step(&out[from - 48..from + 480]);
            assert!(around < usual * 5 / 4, "{hz} Hz: {around} / {usual}");
        }
    }

    #[test]
    fn a_long_hole_becomes_silent_and_silence_stays_silent() {
        let out = play(137.0, 60);
        let end = 160 * FRAME_SAMPLES;
        assert!(out[end - 20 * FRAME_SAMPLES..end].iter().all(|s| *s == 0));
        assert!(largest_step(&out[end - 48..end + 480]) < 1500);

        let mut c = Concealer::default();
        let mut f: Frame = [123; FRAME_SAMPLES];
        c.hole(&mut f);
        assert!(f.iter().all(|s| *s == 0));
    }
}
