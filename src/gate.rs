//! Noise gate with an automatic threshold and "smart ducking" against the
//! partner's voice leaking into the local microphone (milestone M6, D9/D15/D22).
//!
//! Runs on the capture thread, in place, on mono `i16` samples in chunks of any
//! size. Nothing allocates after [`Gate::new`]; the per-sample work is a handful
//! of multiplies and compares, and everything slow (logarithms, minimum
//! tracking, learning) happens once per 5 ms analysis frame.
//!
//! # Signal flow
//!
//! ```text
//!  mic ──┬─► fast envelope (x², τ = 2 ms) ──► open/close decision ──► gain ramp ──► out
//!        │                                         ▲          ▲
//!        └─► 5 ms frame power ─┬─► noise floor ────┘          │  floor + margin
//!                              │   (min over ~5 s)            │
//!                              └─► bleed ratio learning ──────┘  predicted bleed + 8 dB
//!                                      ▲
//!  remote level (render thread, via [`RemoteLevel`]) ─► 50 ms peak hold + slow decay
//! ```
//!
//! * **Noise floor** (`NoiseFloor`) – *minimum statistics*: the smoothed 5 ms
//!   frame power is tracked as a minimum over 8 sub-windows of 0.625 s (5 s in
//!   total). Speech always has gaps between syllables, so the minimum sits on the
//!   background noise even if somebody talks right from the start (D22). There
//!   is no one-shot calibration; when the noise changes the floor follows
//!   (down: immediately, up: within 5 s).
//! * **Gate** – opens when the fast envelope exceeds `floor + margin`
//!   (9 dB by default, ±12 dB with the sensitivity slider). It stays open for a
//!   150 ms *hold* after the level drops 3 dB below the open threshold
//!   (hysteresis), then fades out over 50 ms (*release*). Opening fades in over
//!   1 ms (*attack*). All gain changes are linear ramps, so there are no clicks.
//! * **Smart ducking** (`Bleed`) – the render thread publishes the RMS level
//!   of the partner's voice it plays to us. Her voice also reaches our mic
//!   through the air (she sits 1–2 m away). We learn the ratio
//!   `mic level / remote level` while she talks and treat
//!   `remote level × ratio` as the *predicted bleed*. While she talks, the gate
//!   only opens when the mic is at least 8 dB above that prediction (D15). Our
//!   own voice, centimetres from the mic, clears that easily; hers does not.
//!   The ratio is a running low quantile (30 %) of *50 ms peaks* of mic and reference, so
//!   a reference that leads or lags the acoustic bleed by up to ~30 ms (her
//!   voice reaches our mic through the air in ~5 ms, our headset only after
//!   network + playout delay) is still learned correctly. Below the bleed
//!   criterion the hold shrinks to 20 ms and the release to 15 ms.
//!
//! # Closed gain: −40 dB instead of 0
//!
//! A closed gate attenuates by 40 dB rather than muting. The partner's bleed
//! (typically −35 dBFS) then ends up around −75 dBFS: far below anything audible
//! next to her own voice in the room. Keeping a trace of room tone avoids the
//! "dead line" effect of digital silence and makes the gate's opening and
//! closing less conspicuous (it never switches between *something* and
//! *absolutely nothing*).

use std::sync::atomic::{AtomicU32, Ordering};

/// Length of one analysis frame (5 ms, independent of the network frame).
const FRAME_MS: u32 = 5;

/// Frames per second (analysis frames are always 5 ms).
const FRAMES_PER_SEC: f32 = (1000 / FRAME_MS) as f32;

/// Envelope time constant for the open/close decision (2 ms). Short enough to
/// open within ~1 ms on a speech onset, long enough to be a stable level.
const ENV_TAU_MS: f32 = 2.0;
/// Gain fade-in time when the gate opens.
const ATTACK_MS: f32 = 1.0;
/// How long the gate stays open after the level dropped below the threshold.
const HOLD_MS: f32 = 150.0;
/// Gain fade-out time when the gate closes.
const RELEASE_MS: f32 = 50.0;
/// Hold while the mic is below the *bleed* threshold (see [`Gate::step`]).
const DUCK_HOLD_MS: f32 = 20.0;
/// Release in that case: shorter, but still a ramp (no click).
const DUCK_RELEASE_MS: f32 = 15.0;

/// Experiment `short_clicks`. A key or mouse click is loud for 6 to 36 ms
/// (17 recorded keyboards and mice), a syllable for longer. Until the mic was
/// above the threshold for this long lately, the gate opens gently and
/// closes soon: otherwise every key press lets 200 ms of room noise through,
/// and typing or WASD keeps the gate open nearly all the time.
const CLICK_MS: u32 = 40;
/// ... hold in that case,
const CLICK_HOLD_MS: u32 = 10;
/// ... and fade-in, as a multiple of [`ATTACK_MS`].
const CLICK_ATTACK: f32 = 10.0;
/// Time above the threshold counts up to this much, and is forgotten at half
/// speed below it: a talker keeps the normal hold for 0.2 s between words.
const VOICED_MAX_MS: u32 = 150;

/// Default distance between noise floor and open threshold.
pub const DEFAULT_MARGIN_DB: f32 = 9.0;
/// The sensitivity slider (−1..=1) moves the margin by this much (D9).
pub const SENSITIVITY_RANGE_DB: f32 = 12.0;
/// The gate closes this far below the open threshold (hysteresis).
const HYSTERESIS_DB: f32 = 3.0;
/// Required distance between mic level and predicted bleed (D15).
pub const DUCK_MARGIN_DB: f32 = 8.0;
/// Gain of a closed gate (−40 dB, see the module docs).
pub const CLOSED_GAIN: f32 = 0.01;

/// Power floor for dB conversions (−100 dBFS; below one i16 LSB).
const MIN_POWER: f32 = 1e-10;

/// Noise floor: frames per sub-window (0.625 s).
const SUB_FRAMES: u32 = 125;
/// Noise floor: number of completed sub-windows kept (8 × 0.625 s = 5 s).
const SUB_WINDOWS: usize = 8;
/// Smoothing of the frame power before taking the minimum (one-pole, ~7 ms).
const FLOOR_SMOOTH: f32 = 0.5;
/// The minimum of a fluctuating power sits below its mean. For noise the
/// smoothed 5 ms power has ~5 % spread, so the 5 s minimum is ~1 dB low.
const FLOOR_BIAS_DB: f32 = 1.0;

/// Remote reference: peak hold over this many frames (50 ms). Covers the
/// playout delay (5–30 ms) between the reference and the acoustic bleed.
const REF_HOLD_FRAMES: usize = 10;
/// After the peak hold, the reference decays this fast. Slow, so the ducking
/// stays armed across the pauses between her words and sentences: when the
/// reference lags the acoustic bleed (her voice reaches our mic through the
/// air ~5 ms after she speaks, but our headset only 10–30 ms later), the
/// start of her next sentence is then already covered. This costs little:
/// our own voice is ~15 dB above her bleed, so a reference that is still a
/// few dB too high only affects very quiet speech right after she stops.
const REF_DECAY_DB_PER_SEC: f32 = 6.0;
/// The remote counts as "talking" (for learning) above this level.
const REMOTE_ACTIVE_DB: f32 = -55.0;
/// Learn only on frames whose reference is within this of its recent peak, so
/// the tail of a word (reference falling, held peak still high) is skipped.
const LEARN_WINDOW_DB: f32 = 6.0;

/// Bleed ratio before anything has been learned. Slightly conservative (more
/// ducking) than a typical 1–2 m room path of −15…−25 dB.
const RATIO_INIT_DB: f32 = -10.0;
const RATIO_MIN_DB: f32 = -60.0;
const RATIO_MAX_DB: f32 = 0.0;
/// Quantile tracker steps (dB per learned frame): fast at first, then slow.
const RATIO_FAST_STEP_DB: f32 = 0.25;
const RATIO_SLOW_STEP_DB: f32 = 0.1;
/// Number of learned frames (2 s of her speech) that use the fast step.
const RATIO_FAST_FRAMES: u32 = 400;
/// Which quantile of the per-frame ratio is tracked. Frames in which we talk
/// too (double talk) are outliers *above* the bleed ratio. The median (0.5)
/// ignored them only while they were under half of her talk time; in lively
/// conversation it crept up and then the gate cut our own voice (36 % of it
/// when both talk all the time). The 30 % quantile stays on the bleed itself
/// and leaks less than 1 dB more of her voice; see `conversation_benchmark`.
const RATIO_QUANTILE: f32 = 0.3;
/// Samples this far above the estimate are almost certainly our own voice
/// (double talk) rather than her bleed. They still pull the estimate up, but
/// with only this weight, so a long stretch of double talk cannot drag the
/// ratio up much. A real increase in bleed (she moves closer) is still
/// followed, just more slowly at first.
const RATIO_OUTLIER_DB: f32 = 10.0;
const RATIO_OUTLIER_WEIGHT: f32 = 0.2;

#[inline]
fn db_to_pow(db: f32) -> f32 {
    10f32.powf(db / 10.0)
}

#[inline]
fn pow_to_db(p: f32) -> f32 {
    10.0 * p.max(MIN_POWER).log10()
}

/// RMS of a chunk of samples, normalised so that full scale is 1.0.
///
/// The render thread can use this to compute the value it publishes through
/// [`RemoteLevel::store`].
pub fn rms(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f32 = samples
        .iter()
        .map(|&s| {
            let x = s as f32 / 32768.0;
            x * x
        })
        .sum();
    (sum / samples.len() as f32).sqrt()
}

/// Lock-free hand-over of the remote voice level from the render thread to the
/// capture thread: an `f32` stored as its bit pattern in an `AtomicU32`.
///
/// Share it with `Arc<RemoteLevel>` (or a `static`). The render thread calls
/// [`store`](Self::store) once per device period with the RMS of what it just
/// wrote; the capture thread passes [`load`](Self::load) to
/// [`Gate::set_remote_level`] before each [`Gate::process`]. Relaxed ordering
/// is enough: it is a single self-contained value and a slightly stale one is
/// harmless (the gate holds the reference for 50 ms anyway).
#[derive(Debug, Default)]
pub struct RemoteLevel(AtomicU32);

impl RemoteLevel {
    /// A level of 0 (silence). `0.0f32` has the bit pattern 0.
    pub const fn new() -> Self {
        RemoteLevel(AtomicU32::new(0))
    }

    /// Publishes the current remote RMS level (full scale = 1.0).
    pub fn store(&self, rms: f32) {
        self.0.store(rms.to_bits(), Ordering::Relaxed);
    }

    /// The most recently published level.
    pub fn load(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
}

/// Snapshot of the gate's state for the UI (all levels in dBFS, RMS).
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct GateStats {
    pub open: bool,
    /// Mic level of the last 5 ms frame.
    pub level_db: f32,
    /// Estimated background noise.
    pub floor_db: f32,
    /// Learned `mic / remote` level ratio of the partner's voice.
    pub bleed_ratio_db: f32,
    /// Remote reference after peak hold.
    pub remote_db: f32,
    /// Current open threshold (max of floor and bleed criteria).
    pub threshold_db: f32,
}

/// Continuous noise floor estimate by minimum statistics.
///
/// Each 5 ms frame power is smoothed lightly and fed into a running minimum.
/// Every 0.625 s that minimum is stored in a ring of 8 sub-window minima and
/// restarted. The floor is the minimum over the ring plus the running
/// sub-window, i.e. over the last 5–5.6 s. A loud stretch therefore only
/// raises the floor if it lasts more than 5 s *without a single quiet moment*,
/// which speech never does.
#[derive(Debug, Clone, PartialEq)]
struct NoiseFloor {
    smoothed: f32,
    started: bool,
    current_min: f32,
    current_frames: u32,
    sub_mins: [f32; SUB_WINDOWS],
    pos: usize,
    /// Floor estimate (power, bias corrected).
    floor: f32,
}

impl NoiseFloor {
    fn new() -> Self {
        NoiseFloor {
            smoothed: 0.0,
            started: false,
            current_min: f32::INFINITY,
            current_frames: 0,
            sub_mins: [f32::INFINITY; SUB_WINDOWS],
            pos: 0,
            // Unknown floor: assume loud, so the gate stays shut for the very
            // first frame instead of opening on whatever comes in.
            floor: 1.0,
        }
    }

    fn update(&mut self, frame_power: f32) {
        if self.started {
            self.smoothed += FLOOR_SMOOTH * (frame_power - self.smoothed);
        } else {
            self.smoothed = frame_power;
            self.started = true;
        }
        self.current_min = self.current_min.min(self.smoothed);
        self.current_frames += 1;
        if self.current_frames == SUB_FRAMES {
            self.sub_mins[self.pos] = self.current_min;
            self.pos = (self.pos + 1) % SUB_WINDOWS;
            self.current_min = f32::INFINITY;
            self.current_frames = 0;
        }
        let min = self
            .sub_mins
            .iter()
            .fold(self.current_min, |m, &v| m.min(v));
        self.floor = min.max(MIN_POWER) * db_to_pow(FLOOR_BIAS_DB);
    }
}

/// Remote reference conditioning and bleed-ratio learning.
#[derive(Debug, Clone, PartialEq)]
struct Bleed {
    /// Remote power per frame (max of the levels set during that frame).
    ring: [f32; REF_HOLD_FRAMES],
    /// Mic power per frame, over the same 50 ms.
    mic_ring: [f32; REF_HOLD_FRAMES],
    pos: usize,
    /// Peak-held, slowly decaying remote power: the reference for ducking.
    reference: f32,
    /// Learned bleed ratio (dB, power ratio mic/remote).
    ratio_db: f32,
    learned_frames: u32,
}

impl Bleed {
    fn new() -> Self {
        Bleed {
            ring: [0.0; REF_HOLD_FRAMES],
            mic_ring: [0.0; REF_HOLD_FRAMES],
            pos: 0,
            reference: 0.0,
            ratio_db: RATIO_INIT_DB,
            learned_frames: 0,
        }
    }

    /// One frame: `mic` and `remote` are the frame powers.
    fn update(&mut self, mic: f32, remote: f32) {
        self.ring[self.pos] = remote;
        self.mic_ring[self.pos] = mic;
        self.pos = (self.pos + 1) % REF_HOLD_FRAMES;
        let peak = self.ring.iter().fold(0.0f32, |m, &v| m.max(v));
        let mic_peak = self.mic_ring.iter().fold(0.0f32, |m, &v| m.max(v));
        let decay = db_to_pow(-REF_DECAY_DB_PER_SEC / FRAMES_PER_SEC);
        self.reference = peak.max(self.reference * decay);

        // Learn while she is talking. We cannot know whether we are silent, so
        // we track a quantile of the ratio: the frames where we talk as well
        // only show up as outliers above it. When her bleed is below our noise
        // the ratio comes out as noise/remote: an over-estimate, but then the
        // predicted bleed is about the noise floor, where the floor criterion
        // already sits, so it does no harm.
        //
        // Each sample compares the *peaks over the same 50 ms* of mic and
        // reference. A peak over a window hardly changes when the signal
        // shifts by less than the window, so a reference that leads or lags
        // the bleed by up to ~30 ms still gives the right ratio. And since the
        // ratio is learned between peaks, `reference × ratio` predicts the
        // bleed's peaks, which is what the gate must stay above.
        let remote_db = pow_to_db(remote);
        let peak_db = pow_to_db(peak);
        if remote_db > REMOTE_ACTIVE_DB && peak_db - remote_db < LEARN_WINDOW_DB {
            let sample = pow_to_db(mic_peak) - peak_db;
            let step = if self.learned_frames < RATIO_FAST_FRAMES {
                RATIO_FAST_STEP_DB
            } else {
                RATIO_SLOW_STEP_DB
            };
            // Stochastic quantile tracking: in equilibrium
            // P(sample > est) * up == P(sample < est) * down.
            if sample > self.ratio_db + RATIO_OUTLIER_DB {
                self.ratio_db += step * RATIO_QUANTILE * RATIO_OUTLIER_WEIGHT;
            } else if sample > self.ratio_db {
                self.ratio_db += step * RATIO_QUANTILE;
            } else {
                self.ratio_db -= step * (1.0 - RATIO_QUANTILE);
            }
            self.ratio_db = self.ratio_db.clamp(RATIO_MIN_DB, RATIO_MAX_DB);
            self.learned_frames = self.learned_frames.saturating_add(1);
        }
    }

    /// Predicted bleed power for the current reference.
    fn predicted(&self) -> f32 {
        self.reference * db_to_pow(self.ratio_db)
    }
}

/// The noise gate. One instance per capture stream; see the module docs.
#[derive(Debug, Clone)]
pub struct Gate {
    // --- configuration (fixed after construction, except the margin) ---
    sample_rate: u32,
    frame_len: u32,
    env_coef: f32,
    attack_step: f32,
    release_step: f32,
    duck_release_step: f32,
    hold_samples: u32,
    duck_hold_samples: u32,
    sensitivity: f32,
    margin_db: f32,

    // --- per-sample state ---
    /// Fast power envelope of the mic signal.
    env: f32,
    gain: f32,
    open: bool,
    /// The gate is closing because of the bleed criterion (fast release).
    ducked: bool,
    hold: u32,
    /// Experiment `short_clicks`: time above the threshold lately, in
    /// half samples; see [`CLICK_MS`].
    voiced: u32,

    // --- thresholds (power), recomputed per frame and on parameter changes ---
    open_thr: f32,
    close_thr: f32,
    duck_close_thr: f32,

    // --- frame analysis ---
    frame_acc: f32,
    frame_n: u32,
    level: f32,
    floor: NoiseFloor,
    bleed: Bleed,
    /// Most recent remote level (power) and the max during the current frame.
    remote_now: f32,
    remote_frame_max: f32,

    // --- round-trip measurement (spec-nightly.md D14) ---
    /// Learning (noise floor, bleed ratio) paused.
    frozen: bool,
    /// Output = input (gain 1), the gate decision is ignored.
    bypass: bool,

    /// Experiment `short_clicks`, see [`Gate::set_short_clicks`].
    short_clicks: bool,
}

/// What the gate has learned (noise floor, bleed ratio, remote reference),
/// for [`Gate::snapshot`] / [`Gate::restore`]. Fixed size: taking and
/// restoring one never allocates, so it is safe on the capture thread.
#[derive(Debug, Clone, PartialEq)]
pub struct GateState {
    floor: NoiseFloor,
    bleed: Bleed,
}

impl Gate {
    /// Creates a gate for `sample_rate` Hz. All buffers are fixed-size, so this
    /// is the only place that could allocate (it does not).
    pub fn new(sample_rate: u32) -> Self {
        let sr = sample_rate.max(1000) as f32;
        let ms = |t: f32| t * sr / 1000.0;
        let mut g = Gate {
            sample_rate,
            frame_len: (sample_rate.max(1000) * FRAME_MS / 1000).max(1),
            env_coef: 1.0 - (-1.0 / ms(ENV_TAU_MS)).exp(),
            attack_step: (1.0 - CLOSED_GAIN) / ms(ATTACK_MS),
            release_step: (1.0 - CLOSED_GAIN) / ms(RELEASE_MS),
            duck_release_step: (1.0 - CLOSED_GAIN) / ms(DUCK_RELEASE_MS),
            hold_samples: ms(HOLD_MS) as u32,
            duck_hold_samples: ms(DUCK_HOLD_MS) as u32,
            sensitivity: 0.0,
            margin_db: DEFAULT_MARGIN_DB,
            env: 0.0,
            gain: CLOSED_GAIN,
            open: false,
            ducked: false,
            hold: 0,
            voiced: 0,
            open_thr: f32::INFINITY,
            close_thr: f32::INFINITY,
            duck_close_thr: 0.0,
            frame_acc: 0.0,
            frame_n: 0,
            level: 0.0,
            floor: NoiseFloor::new(),
            bleed: Bleed::new(),
            remote_now: 0.0,
            remote_frame_max: 0.0,
            frozen: false,
            bypass: false,
            short_clicks: false,
        };
        g.update_thresholds();
        g
    }

    /// Forgets everything learned (floor, bleed ratio, state) but keeps the
    /// sensitivity. Use after a device change.
    pub fn reset(&mut self) {
        let sensitivity = self.sensitivity;
        *self = Gate::new(self.sample_rate);
        self.set_sensitivity(sensitivity);
    }

    /// Sets the sensitivity slider, `-1.0..=1.0` (clamped; NaN counts as 0).
    /// +1 lowers the threshold by 12 dB (opens more easily), −1 raises it by
    /// 12 dB. At +1 the margin is −3 dB, so the gate opens on the noise
    /// itself: effectively always open.
    pub fn set_sensitivity(&mut self, sensitivity: f32) {
        let s = if sensitivity.is_nan() {
            0.0
        } else {
            sensitivity.clamp(-1.0, 1.0)
        };
        self.sensitivity = s;
        self.margin_db = DEFAULT_MARGIN_DB - s * SENSITIVITY_RANGE_DB;
        self.update_thresholds();
    }

    /// The current sensitivity setting.
    pub fn sensitivity(&self) -> f32 {
        self.sensitivity
    }

    /// Tells the gate how loud the partner's voice is that is being played to
    /// the local user right now: RMS, full scale = 1.0 (see [`rms`] and
    /// [`RemoteLevel`]). Call before each [`process`](Self::process); 0 when
    /// nothing is playing. Negative or non-finite values count as 0.
    pub fn set_remote_level(&mut self, rms: f32) {
        let p = if rms.is_finite() && rms > 0.0 {
            rms * rms
        } else {
            0.0
        };
        self.remote_now = p;
        self.remote_frame_max = self.remote_frame_max.max(p);
        // React to a rising reference at once rather than at the frame end.
        if p > self.bleed.reference && !self.frozen {
            self.bleed.reference = p;
            self.update_thresholds();
        }
    }

    /// Copy of everything learned so far.
    pub fn snapshot(&self) -> GateState {
        GateState {
            floor: self.floor.clone(),
            bleed: self.bleed.clone(),
        }
    }

    /// Puts back what was learned at [`snapshot`](Self::snapshot) time. The
    /// per-sample state (envelope, gain) is kept, so the gain keeps ramping
    /// smoothly from where it is.
    pub fn restore(&mut self, state: &GateState) {
        self.floor = state.floor.clone();
        self.bleed = state.bleed.clone();
        self.update_thresholds();
    }

    /// Pauses (`true`) or resumes learning the noise floor and bleed ratio.
    /// The gate itself keeps working on what it learned before.
    pub fn freeze(&mut self, frozen: bool) {
        self.frozen = frozen;
    }

    pub fn is_frozen(&self) -> bool {
        self.frozen
    }

    /// `true`: pass audio unchanged (gain 1) whatever the level, for the
    /// round-trip measurement only. When the bypass ends the gain starts
    /// at 1 and the normal hold/release takes over, so there is no click.
    pub fn set_bypass(&mut self, on: bool) {
        if self.bypass && !on {
            self.gain = 1.0;
        }
        self.bypass = on;
    }

    pub fn is_bypassed(&self) -> bool {
        self.bypass
    }

    /// Gates `samples` in place.
    /// Experiment `short_clicks`: keys and mouse clicks open the gate only
    /// briefly, see [`CLICK_MS`].
    pub fn set_short_clicks(&mut self, on: bool) {
        self.short_clicks = on;
    }

    /// For measurements: decides on `mic`, applies that to `part` (only the
    /// voice or only the noise of the same recording).
    pub fn process_part(&mut self, mic: &[i16], part: &mut [i16]) {
        for (m, p) in mic.iter().zip(part) {
            *p = (*p as f32 * self.step(*m as f32 / 32768.0)).round() as i16;
        }
    }

    pub fn process(&mut self, samples: &mut [i16]) {
        if self.bypass {
            // Keep the envelope and level meter running; output untouched.
            for s in samples.iter() {
                self.step(*s as f32 / 32768.0);
            }
            return;
        }
        for s in samples.iter_mut() {
            let g = self.step(*s as f32 / 32768.0);
            // |g| <= 1, so this cannot overflow.
            *s = (*s as f32 * g).round() as i16;
        }
    }

    /// Whether the gate is (being) opened.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Current gain applied to the signal (`CLOSED_GAIN..=1.0`).
    pub fn gain(&self) -> f32 {
        self.gain
    }

    /// Estimated background noise, dBFS.
    pub fn floor_db(&self) -> f32 {
        pow_to_db(self.floor.floor)
    }

    /// Mic level of the last 5 ms frame, dBFS.
    pub fn level_db(&self) -> f32 {
        pow_to_db(self.level)
    }

    /// Current open threshold (noise floor or bleed criterion, whichever is
    /// higher), dBFS; -100 before the first frame.
    pub fn threshold_db(&self) -> f32 {
        if self.open_thr.is_finite() {
            pow_to_db(self.open_thr)
        } else {
            -100.0
        }
    }

    /// Learned ratio between the partner's voice in our mic and the level
    /// played to us, dB.
    pub fn bleed_ratio_db(&self) -> f32 {
        self.bleed.ratio_db
    }

    /// Everything the UI might show, in one copy.
    pub fn stats(&self) -> GateStats {
        GateStats {
            open: self.open,
            level_db: self.level_db(),
            floor_db: self.floor_db(),
            bleed_ratio_db: self.bleed_ratio_db(),
            remote_db: pow_to_db(self.bleed.reference),
            threshold_db: pow_to_db(self.open_thr),
        }
    }

    /// One sample (full scale = 1.0) through the gate; returns the gain to
    /// apply. Kept separate from [`process`](Self::process) so tests can
    /// observe the gain sample by sample.
    #[inline]
    fn half_samples(&self, ms: u32) -> u32 {
        self.sample_rate / 1000 * ms * 2
    }

    /// Not above the threshold long enough to be sure it is a voice.
    fn maybe_click(&self) -> bool {
        self.short_clicks && self.voiced < self.half_samples(CLICK_MS)
    }

    fn step(&mut self, x: f32) -> f32 {
        let p = x * x;
        self.env += self.env_coef * (p - self.env);
        if self.env <= self.close_thr {
            self.voiced = self.voiced.saturating_sub(1);
        }

        if self.env > self.open_thr {
            self.open = true;
            self.ducked = false;
        }
        if self.open {
            if self.env > self.close_thr {
                self.hold = self.hold_samples;
            } else if self.hold > 0 {
                self.hold -= 1;
            } else {
                self.open = false;
            }
            // Below the *bleed* criterion the long hold is not wanted: what
            // keeps the gate open could be her voice, and 150 ms of it would
            // be clearly audible. A short hold still smooths double talk.
            if self.env < self.duck_close_thr {
                self.hold = self.hold.min(self.duck_hold_samples);
                self.ducked = true;
            }
            if self.env > self.close_thr {
                self.voiced = (self.voiced + 2).min(self.half_samples(VOICED_MAX_MS));
            }
            if self.maybe_click() {
                self.hold = self.hold.min(self.half_samples(CLICK_HOLD_MS) / 2);
                self.ducked = true;
            }
        }

        let target = if self.open { 1.0 } else { CLOSED_GAIN };
        if self.gain < target {
            let step = if self.maybe_click() {
                self.attack_step / CLICK_ATTACK
            } else {
                self.attack_step
            };
            self.gain = (self.gain + step).min(target);
        } else if self.gain > target {
            let step = if self.ducked {
                self.duck_release_step
            } else {
                self.release_step
            };
            self.gain = (self.gain - step).max(target);
        }

        self.frame_acc += p;
        self.frame_n += 1;
        if self.frame_n == self.frame_len {
            self.end_frame();
        }
        self.gain
    }

    /// Per-frame analysis: noise floor, remote reference, bleed learning.
    fn end_frame(&mut self) {
        let power = self.frame_acc / self.frame_n as f32;
        self.frame_acc = 0.0;
        self.frame_n = 0;
        self.level = power;
        if !self.frozen {
            self.floor.update(power);
            self.bleed.update(power, self.remote_frame_max);
        }
        self.remote_frame_max = self.remote_now;
        self.update_thresholds();
    }

    fn update_thresholds(&mut self) {
        let floor_thr = self.floor.floor * db_to_pow(self.margin_db);
        let duck_thr = self.bleed.predicted() * db_to_pow(DUCK_MARGIN_DB);
        let hyst = db_to_pow(-HYSTERESIS_DB);
        self.open_thr = floor_thr.max(duck_thr);
        self.close_thr = self.open_thr * hyst;
        self.duck_close_thr = duck_thr * hyst;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: usize = 48_000;

    fn ms(t: f32) -> usize {
        (t * SR as f32 / 1000.0) as usize
    }

    fn db_to_amp(db: f32) -> f32 {
        10f32.powf(db / 20.0)
    }

    fn rms_f(x: &[f32]) -> f32 {
        (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
    }

    /// Deterministic pseudo-random generator.
    struct Lcg(u64);
    impl Lcg {
        fn next_u32(&mut self) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }
        /// Uniform in [0, 1).
        fn unit(&mut self) -> f32 {
            self.next_u32() as f32 / (1u64 << 31) as f32
        }
        fn range(&mut self, lo: f32, hi: f32) -> f32 {
            lo + (hi - lo) * self.unit()
        }
    }

    /// White noise with the given RMS level in dBFS.
    fn noise(seed: u64, n: usize, db: f32) -> Vec<f32> {
        let mut r = Lcg(seed);
        // Uniform in [-1, 1) has RMS 1/sqrt(3).
        let a = db_to_amp(db) * 3f32.sqrt();
        (0..n).map(|_| a * r.range(-1.0, 1.0)).collect()
    }

    /// Speech-like signal: "syllables" of 80–250 ms with a sin² envelope over a
    /// carrier of harmonics (f0 100–220 Hz) plus noise, separated by gaps of
    /// 30–120 ms. With `pauses`, every 3–8 syllables there is a pause of that
    /// many seconds (min, max). Scaled so the RMS *while voiced* is `db`.
    /// Returns the signal and a per-sample "voiced" flag.
    fn speech(seed: u64, n: usize, db: f32, pauses: Option<(f32, f32)>) -> (Vec<f32>, Vec<bool>) {
        let mut r = Lcg(seed);
        let mut out = vec![0.0f32; n];
        let mut voiced = vec![false; n];
        let mut t = 0usize;
        let mut left_in_sentence = 0u32;
        while t < n {
            if let Some((lo, hi)) = pauses {
                if left_in_sentence == 0 {
                    t += (r.range(lo, hi) * SR as f32) as usize;
                    left_in_sentence = 3 + r.next_u32() % 6;
                }
            }
            left_in_sentence = left_in_sentence.saturating_sub(1);
            let len = ms(r.range(80.0, 250.0));
            let f0 = r.range(100.0, 220.0);
            let mut phase = 0.0f32;
            for i in 0..len {
                if t + i >= n {
                    break;
                }
                let env = (std::f32::consts::PI * i as f32 / len as f32).sin().powi(2);
                phase += 2.0 * std::f32::consts::PI * f0 / SR as f32;
                let harm: f32 = (1..=5).map(|k| (phase * k as f32).sin() / k as f32).sum();
                let carrier = 0.6 * harm + 0.8 * r.range(-1.0, 1.0);
                out[t + i] = env * carrier;
                voiced[t + i] = true;
            }
            t += len + ms(r.range(30.0, 120.0));
        }
        let active: Vec<f32> = out
            .iter()
            .zip(&voiced)
            .filter(|(_, &v)| v)
            .map(|(x, _)| *x)
            .collect();
        let k = db_to_amp(db) / rms_f(&active).max(1e-9);
        out.iter_mut().for_each(|x| *x *= k);
        (out, voiced)
    }

    fn add(a: &[f32], b: &[f32]) -> Vec<f32> {
        a.iter().zip(b).map(|(x, y)| x + y).collect()
    }

    /// Runs the gate sample by sample and returns the gain per sample.
    /// `remote` (if any) is published in 10 ms chunks like a render thread
    /// would; `ref_lag` (samples, may be negative) is how far the reference is
    /// behind the remote signal as it bleeds into the mic.
    fn run(gate: &mut Gate, mic: &[f32], remote: Option<(&[f32], isize)>) -> Vec<f32> {
        let chunk = ms(10.0);
        let mut gains = Vec::with_capacity(mic.len());
        for (i, &x) in mic.iter().enumerate() {
            if i % chunk == 0 {
                if let Some((r, lag)) = remote {
                    let end = (i as isize - lag).clamp(0, r.len() as isize) as usize;
                    let start = end.saturating_sub(chunk);
                    gate.set_remote_level(rms_f(&r[start..end]));
                }
            }
            gains.push(gate.step(x));
        }
        gains
    }

    /// Fraction of the energy of `sig` in `range` that the gains let through.
    fn passed(sig: &[f32], gains: &[f32], range: std::ops::Range<usize>) -> f32 {
        let (mut num, mut den) = (0.0f64, 0.0f64);
        for i in range {
            let e = (sig[i] * sig[i]) as f64;
            num += e * (gains[i] * gains[i]) as f64;
            den += e;
        }
        (num / den.max(1e-30)) as f32
    }

    #[test]
    fn floor_converges_and_follows_changes() {
        let mut g = Gate::new(SR as u32);
        let a = noise(1, 6 * SR, -60.0);
        run(&mut g, &a, None);
        let f1 = g.floor_db();
        // Noise gets louder: the floor must follow within ~5.6 s.
        let b = noise(2, 6 * SR, -45.0);
        run(&mut g, &b, None);
        let f2 = g.floor_db();
        // Quieter again: follows at once.
        let c = noise(3, SR / 2, -65.0);
        run(&mut g, &c, None);
        let f3 = g.floor_db();
        println!("floor: -60 dB noise -> {f1:.2}, -45 -> {f2:.2}, -65 (0.5 s) -> {f3:.2}");
        assert!((f1 + 60.0).abs() < 1.5, "{f1}");
        assert!((f2 + 45.0).abs() < 1.5, "{f2}");
        assert!((f3 + 65.0).abs() < 1.5, "{f3}");
        assert!(!g.is_open());
    }

    #[test]
    fn floor_converges_within_5s_from_any_start() {
        // A loud first frame (e.g. a door slam) must not stick for long.
        let mut g = Gate::new(SR as u32);
        let mut sig = noise(4, 6 * SR, -60.0);
        let slam = noise(5, ms(300.0), -10.0);
        sig[..slam.len()].copy_from_slice(&slam);
        let mut t_ok = None;
        for (i, c) in sig.chunks(ms(5.0)).enumerate() {
            run(&mut g, c, None);
            if t_ok.is_none() && i > 60 && (g.floor_db() + 60.0).abs() < 1.5 {
                t_ok = Some(i * 5);
            }
        }
        println!("floor after loud start converged at {t_ok:?} ms");
        assert!(t_ok.unwrap() < 1000);
    }

    #[test]
    fn talking_at_startup_does_not_miscalibrate() {
        let n = 8 * SR;
        let (voice, _) = speech(10, n, -20.0, None);
        let mic = add(&voice, &noise(11, n, -60.0));
        let mut g = Gate::new(SR as u32);
        let mut worst = f32::NEG_INFINITY;
        for (i, c) in mic.chunks(ms(5.0)).enumerate() {
            run(&mut g, c, None);
            if i >= 200 {
                worst = worst.max(g.floor_db());
            }
        }
        println!(
            "continuous talking from t=0 at -20 dBFS over -60 dBFS noise: \
             worst floor after 1 s = {worst:.1} dBFS, final {:.1}",
            g.floor_db()
        );
        assert!(worst < -55.0, "{worst}");
    }

    /// Learns -60 dBFS noise for 6 s, then returns the gate.
    fn settled_gate() -> Gate {
        let mut g = Gate::new(SR as u32);
        run(&mut g, &noise(20, 6 * SR, -60.0), None);
        g
    }

    #[test]
    fn opens_fast_and_holds_word_endings() {
        let mut g = settled_gate();
        // 300 ms of speech-level signal (-20 dBFS), hard onset, then noise.
        let mut sig = noise(21, SR, -60.0);
        let burst = noise(22, ms(300.0), -20.0);
        let onset = ms(100.0);
        for (i, b) in burst.iter().enumerate() {
            sig[onset + i] += b;
        }
        let gains = run(&mut g, &sig, None);
        assert!(gains[..onset].iter().all(|&x| x == CLOSED_GAIN));
        let open_at = gains[onset..].iter().position(|&x| x >= 0.5).unwrap();
        let full_at = gains[onset..].iter().position(|&x| x >= 1.0).unwrap();
        let end = onset + burst.len();
        let still_full = gains[end..].iter().position(|&x| x < 1.0).unwrap();
        let closed = gains[end..].iter().position(|&x| x <= CLOSED_GAIN).unwrap();
        println!(
            "onset -> gain 0.5 after {:.2} ms, full after {:.2} ms; \
             after the burst: full gain for {:.1} ms, closed after {:.1} ms",
            open_at as f32 / 48.0,
            full_at as f32 / 48.0,
            still_full as f32 / 48.0,
            closed as f32 / 48.0
        );
        assert!(open_at <= ms(1.0));
        assert!(full_at <= ms(1.5));
        assert!(still_full >= ms(145.0) && still_full <= ms(170.0));
        assert!(closed <= ms(230.0));
    }

    #[test]
    fn speech_is_not_chopped() {
        // A sentence with gaps of 30-120 ms between syllables: the gate must
        // stay open from the first syllable to the end of the last.
        let mut g = settled_gate();
        let n = 4 * SR;
        let (voice, voiced) = speech(30, n, -30.0, None);
        let mic = add(&voice, &noise(31, n, -60.0));
        let gains = run(&mut g, &mic, None);
        let first = voiced.iter().position(|&v| v).unwrap();
        let last = voiced.iter().rposition(|&v| v).unwrap();
        // Ignore the first 2 ms of the first syllable (its sin² rise is still
        // below the threshold there; that is the real onset of sound).
        let start = first + ms(15.0);
        let min_gain = gains[start..last].iter().cloned().fold(1.0, f32::min);
        let pass = passed(&voice, &gains, 0..n);
        println!(
            "speech at -30 dBFS: min gain inside the sentence {min_gain:.3}, \
             speech energy passed {:.2} %",
            pass * 100.0
        );
        assert!(min_gain > 0.99, "{min_gain}");
        assert!(pass > 0.995);
    }

    #[test]
    fn no_clicks() {
        let mut g = settled_gate();
        let n = 6 * SR;
        let (voice, _) = speech(40, n, -25.0, Some((0.2, 0.6)));
        let mic = add(&voice, &noise(41, n, -60.0));
        let gains = run(&mut g, &mic, None);
        let max_step = gains
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max);
        let transitions = gains
            .windows(2)
            .filter(|w| w[0] == CLOSED_GAIN && w[1] > CLOSED_GAIN)
            .count();
        println!(
            "max gain step per sample {max_step:.4} (= {:.2} ms full ramp), {transitions} openings",
            1.0 / max_step / 48.0
        );
        assert!(transitions > 3);
        assert!(max_step <= (1.0 - CLOSED_GAIN) / 48.0 + 1e-6);
    }

    #[test]
    fn chunk_size_does_not_matter() {
        let n = 3 * SR;
        let (voice, _) = speech(50, n, -25.0, Some((0.2, 0.5)));
        let mic: Vec<i16> = add(&voice, &noise(51, n, -60.0))
            .iter()
            .map(|x| (x * 32768.0).round() as i16)
            .collect();
        let mut whole = mic.clone();
        Gate::new(SR as u32).process(&mut whole);
        let mut chunked = mic.clone();
        let mut g = Gate::new(SR as u32);
        let mut r = Lcg(52);
        let mut pos = 0;
        while pos < n {
            let len = (1 + r.next_u32() as usize % 1056).min(n - pos);
            g.process(&mut chunked[pos..pos + len]);
            pos += len;
        }
        assert_eq!(whole, chunked);
        assert_ne!(whole, mic);
    }

    /// Finds the steady tone level (dB above the -60 dBFS floor) at which the
    /// gate opens, in 1 dB steps.
    fn threshold_above_floor(sensitivity: f32) -> f32 {
        for above in -6..=30 {
            let mut g = settled_gate();
            g.set_sensitivity(sensitivity);
            let n = ms(300.0);
            let a = db_to_amp(-60.0 + above as f32) * 2f32.sqrt();
            let tone: Vec<f32> = (0..n)
                .map(|i| a * (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / SR as f32).sin())
                .collect();
            // Tone on top of the noise: total = noise + tone power.
            let sig = add(&tone, &noise(60, n, -60.0));
            let gains = run(&mut g, &sig, None);
            if gains.iter().any(|&x| x >= 1.0) {
                // Report tone + noise (what the gate actually sees).
                return 10.0 * (1.0 + 10f32.powf(above as f32 / 10.0)).log10();
            }
        }
        f32::INFINITY
    }

    #[test]
    fn sensitivity_shifts_threshold() {
        let lo = threshold_above_floor(-1.0);
        let mid = threshold_above_floor(0.0);
        let hi = threshold_above_floor(0.5);
        println!(
            "level (tone + noise) needed to open, dB above the noise: \
             sens -1 -> {lo:.1}, 0 -> {mid:.1}, +0.5 -> {hi:.1}"
        );
        // Expected: floor (+1 dB bias) + margin (9 - 12 * s), within the
        // 1 dB search step and the envelope's ripple.
        assert!((mid - 10.0).abs() <= 1.5, "{mid}");
        assert!((lo - 22.0).abs() <= 1.5, "{lo}");
        assert!((hi - 4.0).abs() <= 1.5, "{hi}");
    }

    /// Two people in one room. Mic = own voice (-20 dBFS) + her voice through
    /// the air (`bleed_db` relative to the level played to us) + noise.
    struct Room {
        remote: Vec<f32>,
        bleed: Vec<f32>,
        local: Vec<f32>,
        mic: Vec<f32>,
    }

    /// 0..12 s: only she talks. 12..24 s: both talk, in independent sentences.
    fn room(bleed_db: f32) -> Room {
        let n = 24 * SR;
        let (remote, _) = speech(70, n, -20.0, Some((0.3, 1.0)));
        let bleed: Vec<f32> = remote.iter().map(|x| x * db_to_amp(bleed_db)).collect();
        let (mut local, _) = speech(71, n, -20.0, Some((0.3, 1.0)));
        local[..12 * SR].fill(0.0);
        let mic = add(&add(&bleed, &local), &noise(72, n, -60.0));
        Room {
            remote,
            bleed,
            local,
            mic,
        }
    }

    fn duck_scenario(lag_ms: f32) -> (Gate, Vec<f32>, Room) {
        let r = room(-15.0);
        let mut g = Gate::new(SR as u32);
        let lag = (lag_ms * SR as f32 / 1000.0) as isize;
        let gains = run(&mut g, &r.mic, Some((&r.remote, lag)));
        (g, gains, r)
    }

    #[test]
    fn ducking_blocks_bleed_and_passes_double_talk() {
        // Reference: the same room without ducking.
        let r = room(-15.0);
        let mut plain = Gate::new(SR as u32);
        let gains = run(&mut plain, &r.mic, None);
        let plain_bleed = passed(&r.bleed, &gains, 6 * SR..12 * SR);

        let (g, gains, r) = duck_scenario(0.0);
        let bleed = passed(&r.bleed, &gains, 6 * SR..12 * SR);
        let open_frac =
            gains[6 * SR..12 * SR].iter().filter(|&&x| x > 0.5).count() as f32 / (6 * SR) as f32;
        let local = passed(&r.local, &gains, 12 * SR..24 * SR);
        let first = passed(&r.bleed, &gains, 0..6 * SR);
        println!(
            "bleed at -15 dB (she talks alone, 6-12 s): passed {:.2} % with ducking \
             (gate open {:.1} % of the time) vs {:.1} % without (first 6 s, while \
             learning: {:.2} %); double talk: own voice energy passed {:.1} %; \
             learned ratio {:.1} dB",
            bleed * 100.0,
            open_frac * 100.0,
            plain_bleed * 100.0,
            first * 100.0,
            local * 100.0,
            g.bleed_ratio_db()
        );
        assert!(plain_bleed > 0.5);
        assert!(bleed < 0.01, "{bleed}");
        assert!(local > 0.9, "{local}");
    }

    #[test]
    fn bleed_ratio_converges() {
        for &true_db in &[-15.0f32, -25.0] {
            let r = room(true_db);
            let mut g = Gate::new(SR as u32);
            let mut at = Vec::new();
            for sec in 0..12 {
                let s = sec * SR..(sec + 1) * SR;
                // Feed one second at a time, keeping the reference aligned.
                let mut gate_chunk = |range: std::ops::Range<usize>| {
                    let chunk = ms(10.0);
                    for i in range {
                        if i % chunk == 0 {
                            g.set_remote_level(rms_f(&r.remote[i.saturating_sub(chunk)..i]));
                        }
                        g.step(r.mic[i]);
                    }
                };
                gate_chunk(s);
                at.push(g.bleed_ratio_db());
            }
            let last = *at.last().unwrap();
            println!(
                "true bleed {true_db} dB: learned ratio per second {:?}",
                at.iter()
                    .map(|v| (v * 10.0).round() / 10.0)
                    .collect::<Vec<_>>()
            );
            // The learned value is a ratio of 50 ms peaks (5 ms mic frames
            // vs 10 ms reference chunks), so it comes out a little higher.
            assert!((last - true_db).abs() < 2.5, "{last}");
        }
    }

    #[test]
    fn reference_lead_or_lag_of_30ms_is_handled() {
        for lag in [-30.0f32, -15.0, 15.0, 30.0] {
            let (g, gains, r) = duck_scenario(lag);
            let bleed = passed(&r.bleed, &gains, 6 * SR..12 * SR);
            let local = passed(&r.local, &gains, 12 * SR..24 * SR);
            println!(
                "reference {} by {:.0} ms: bleed passed {:.2} %, own voice passed {:.1} %, \
                 ratio {:.1} dB",
                if lag < 0.0 { "leads" } else { "lags" },
                lag.abs(),
                bleed * 100.0,
                local * 100.0,
                g.bleed_ratio_db()
            );
            assert!(bleed < 0.05, "{lag}: {bleed}");
            assert!(local > 0.85, "{lag}: {local}");
        }
    }

    #[test]
    fn ratio_follows_when_she_moves_closer() {
        // 10 s at -25 dB bleed, then 10 s at -15 dB (10 dB more), she talks
        // alone. The outlier weighting must not stop the ratio from rising.
        let n = 20 * SR;
        let (remote, _) = speech(80, n, -20.0, Some((0.3, 1.0)));
        let bleed: Vec<f32> = remote
            .iter()
            .enumerate()
            .map(|(i, x)| x * db_to_amp(if i < n / 2 { -25.0 } else { -15.0 }))
            .collect();
        let mic = add(&bleed, &noise(81, n, -60.0));
        let mut g = Gate::new(SR as u32);
        let gains = run(&mut g, &mic, Some((&remote, ms(20.0) as isize)));
        let early = passed(&bleed, &gains, n / 2..n / 2 + 2 * SR);
        let late = passed(&bleed, &gains, n - 4 * SR..n);
        let last_open = gains.iter().rposition(|&x| x > 0.5).unwrap_or(0);
        println!(
            "bleed -25 -> -15 dB: ratio now {:.1} dB; last gate opening {:.1} s after \
             the jump; bleed passed in the 2 s after the jump {:.2} %, in the last 4 s {:.2} %",
            g.bleed_ratio_db(),
            (last_open as f32 - (n / 2) as f32) / SR as f32,
            early * 100.0,
            late * 100.0
        );
        assert!((g.bleed_ratio_db() + 15.0).abs() < 2.5);
        assert!(late < 0.01);
    }

    #[test]
    fn lagging_reference_after_long_silence() {
        // Known limit: when the reference lags the bleed and she starts after
        // a long silence (the held reference has decayed), the first syllable
        // onset can open the gate until the reference arrives. Quantify it.
        let n = 12 * SR;
        let (mut remote, _) = speech(90, n, -20.0, Some((0.3, 1.0)));
        remote[4 * SR..8 * SR].fill(0.0); // 4 s of silence
        let bleed: Vec<f32> = remote.iter().map(|x| x * db_to_amp(-15.0)).collect();
        let mic = add(&bleed, &noise(91, n, -60.0));
        let mut g = Gate::new(SR as u32);
        let gains = run(&mut g, &mic, Some((&remote, ms(30.0) as isize)));
        let restart = 8 * SR + remote[8 * SR..].iter().position(|&x| x != 0.0).unwrap();
        let open = gains[8 * SR..].iter().filter(|&&x| x > 0.5).count();
        let pass = passed(&bleed, &gains, restart..restart + SR);
        println!(
            "reference lags 30 ms, she restarts after 4 s silence: gate open {:.1} ms, \
             {:.2} % of the bleed energy in the next second passed",
            open as f32 / 48.0,
            pass * 100.0
        );
        assert!(open < ms(80.0));
    }

    #[test]
    fn remote_level_atomic_roundtrip() {
        let l = RemoteLevel::new();
        assert_eq!(l.load(), 0.0);
        l.store(0.125);
        assert_eq!(l.load(), 0.125);
        assert!((rms(&[16384, -16384]) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn reset_keeps_sensitivity() {
        let mut g = settled_gate();
        g.set_sensitivity(0.5);
        g.reset();
        assert_eq!(g.sensitivity(), 0.5);
        assert_eq!(g.floor_db(), 0.0);
        assert!(!g.is_open());
    }

    /// Round-trip measurement (spec-nightly.md D14): with learning frozen and
    /// the bypass on, a loud signal that is also played to us (the chirp in
    /// the ear cup) passes untouched and teaches the gate nothing; afterwards
    /// the learned state is exactly what it was.
    #[test]
    fn measurement_bypass_freezes_learning_and_restores() {
        let (mut g, _, _) = duck_scenario(10.0);
        let before = g.snapshot();
        let (floor, ratio) = (g.floor_db(), g.bleed_ratio_db());
        assert!(ratio > -25.0 && ratio < -5.0, "learned ratio {ratio}");

        let saved = g.snapshot();
        g.freeze(true);
        g.set_bypass(true);
        assert!(g.is_frozen() && g.is_bypassed());
        // 6 s of a loud tone in the mic while the same tone is "played"
        // at a similar level: exactly the pattern bleed learning feeds on.
        let tone: Vec<f32> = (0..6 * SR).map(|i| 0.3 * (i as f32 * 0.07).sin()).collect();
        let mut pcm: Vec<i16> = tone.iter().map(|x| (x * 32767.0) as i16).collect();
        let orig = pcm.clone();
        for chunk in pcm.chunks_mut(480) {
            g.set_remote_level(0.25);
            g.process(chunk);
        }
        assert_eq!(pcm, orig, "bypass must not touch the audio");
        assert_eq!(g.snapshot(), before, "nothing learned while frozen");
        assert_eq!((g.floor_db(), g.bleed_ratio_db()), (floor, ratio));
        assert!(g.level_db() > -20.0, "level meter keeps running");

        g.restore(&saved);
        g.set_bypass(false);
        g.freeze(false);
        assert_eq!(g.snapshot(), saved);
        // Closing after the bypass is a ramp, not a click.
        let mut silence = vec![0i16; ms(300.0)];
        let mut last = g.gain();
        assert_eq!(last, 1.0);
        for i in 0..silence.len() {
            g.process(&mut silence[i..i + 1]);
            assert!(last - g.gain() < 0.01, "gain step at {i}");
            last = g.gain();
        }
        assert!(g.gain() <= CLOSED_GAIN + 1e-6, "closed again: {}", g.gain());
        // Learning works again.
        run(&mut g, &noise(80, 6 * SR, -45.0), None);
        assert!(g.floor_db() > floor + 10.0);
    }

    #[test]
    fn restore_undoes_learning_that_happened_anyway() {
        let mut g = settled_gate();
        let saved = g.snapshot();
        run(&mut g, &noise(81, 7 * SR, -40.0), None);
        assert_ne!(g.snapshot(), saved);
        g.restore(&saved);
        assert_eq!(g.snapshot(), saved);
        assert!((g.floor_db() + 60.0).abs() < 3.0, "{}", g.floor_db());
    }

    /// Key presses: 15 ms of noise dying away, every 0.12 to 0.45 s.
    fn typing(seed: u64, n: usize, db: f32) -> Vec<f32> {
        let mut r = Lcg(seed);
        let mut out = vec![0.0f32; n];
        let mut t = SR;
        while t < n {
            for i in 0..ms(60.0).min(n - t) {
                let fade = (-(i as f32) / ms(7.0) as f32).exp();
                out[t + i] = db_to_amp(db) * 1.7 * fade * r.range(-1.0, 1.0);
            }
            t += ms(r.range(120.0, 450.0));
        }
        out
    }

    /// Typing kept the gate open nearly all the time. With `short_clicks`
    /// only for the clicks themselves, while a voice loses nothing.
    #[test]
    fn short_clicks_keep_the_gate_closed_while_typing() {
        let n = 20 * SR;
        let room = noise(1, n, -58.0);
        let open = |on: bool, db: f32| {
            let keys = typing(2, n, db);
            let mut g = Gate::new(SR as u32);
            g.set_short_clicks(on);
            let gains = run(&mut g, &add(&room, &keys), None);
            let part = &gains[2 * SR..];
            (
                part.iter().filter(|g| **g > 0.3).count() as f32 / part.len() as f32,
                passed(&keys, &gains, 2 * SR..n),
            )
        };
        for db in [-40.0, -30.0] {
            let ((was, keys_was), (now, keys_now)) = (open(false, db), open(true, db));
            println!(
                "typing at {db} dB: open {:.0} -> {:.0} %, clicks passed {:.0} -> {:.0} %",
                was * 100.0,
                now * 100.0,
                keys_was * 100.0,
                keys_now * 100.0
            );
            assert!(was > 0.6 && now < 0.2);
            assert!(keys_now < keys_was / 2.0);
        }
        // Normal and very soft speech.
        for db in [-22.0, -38.0] {
            let (voice, _) = speech(3, n, db, Some((0.2, 0.8)));
            let mut g = Gate::new(SR as u32);
            g.set_short_clicks(true);
            let gains = run(&mut g, &add(&room, &voice), None);
            let through = passed(&voice, &gains, 2 * SR..n);
            println!("voice at {db} dB: {:.2} % passed", through * 100.0);
            assert!(through > 0.98);
        }
    }

    /// Result of one simulated conversation (last 40 of 60 s).
    #[derive(Debug, Clone, Copy)]
    struct Talk {
        /// Energy of our own voice that got through, 0..1.
        own: f32,
        /// Part of our voiced time that was cut (gain < 0.5), 0..1.
        cut: f32,
        /// Her voice leaking back, dB relative to what we hear of her.
        leak_db: f32,
        ratio_db: f32,
    }

    /// 60 s of conversation in one room. `overlap`: part of the sentences in
    /// which both talk at once (the rest alternates). Levels in dBFS while
    /// voiced; the reference lags the bleed by 20 ms, as in reality.
    fn conversation(seed: u64, overlap: f32, bleed_db: f32, own_db: f32, her_db: f32) -> Talk {
        let n = 60 * SR;
        let (mut hers, _) = speech(seed, n, her_db, Some((0.2, 0.6)));
        let (mut own, mut voiced) = speech(seed + 1, n, own_db, Some((0.2, 0.6)));
        // Turns of 2.5 s: both, or one of the two.
        let mut r = Lcg(seed + 2);
        let turn = SR * 5 / 2;
        let mut mine = false;
        for t in 0..n / turn {
            let span = t * turn..(t + 1) * turn;
            if r.unit() < overlap {
                continue;
            }
            mine = !mine;
            if mine {
                hers[span].fill(0.0);
            } else {
                own[span.clone()].fill(0.0);
                voiced[span].fill(false);
            }
        }
        let bleed: Vec<f32> = hers.iter().map(|x| x * db_to_amp(bleed_db)).collect();
        let mic = add(&add(&bleed, &own), &noise(seed + 3, n, -62.0));
        let mut g = Gate::new(SR as u32);
        let gains = run(&mut g, &mic, Some((&hers, ms(20.0) as isize)));
        let range = 20 * SR..n;
        // Loud part of the syllables only: their soft edges are inaudible.
        let loud = db_to_amp(own_db - 6.0);
        let (mut cut, mut total) = (0usize, 0usize);
        for i in range.clone() {
            if voiced[i] && own[i].abs() > loud {
                total += 1;
                cut += (gains[i] < 0.5) as usize;
            }
        }
        let leak: f32 = range
            .clone()
            .map(|i| (bleed[i] * gains[i]).powi(2))
            .sum::<f32>();
        let heard: f32 = range.clone().map(|i| hers[i] * hers[i]).sum::<f32>();
        Talk {
            own: passed(&own, &gains, range),
            cut: cut as f32 / total.max(1) as f32,
            leak_db: pow_to_db(leak / heard.max(1e-12)),
            ratio_db: g.bleed_ratio_db(),
        }
    }

    /// Lively conversation must not make the gate cut our own voice, and her
    /// voice must stay out of our mic just as well as before. With the median
    /// as learning target the first two "both talk" cases were cut 36 %.
    #[test]
    fn conversation_benchmark() {
        // (own dBFS, her dBFS, bleed dB, overlap) -> max cut, max leak dB.
        for (own_db, her_db, bleed_db, overlap, max_cut, max_leak) in [
            (-20.0, -20.0, -15.0, 1.0, 0.12, -18.0),
            (-30.0, -20.0, -25.0, 1.0, 0.12, -28.0),
            (-20.0, -20.0, -15.0, 0.3, 0.06, -21.0),
            (-20.0, -20.0, -15.0, 0.0, 0.03, -25.0),
            (-30.0, -20.0, -25.0, 0.0, 0.03, -35.0),
            (-20.0, -20.0, -35.0, 0.6, 0.01, -37.0),
        ] {
            let t = conversation(500, overlap, bleed_db, own_db, her_db);
            println!(
                "own {own_db} her {her_db} bleed {bleed_db} overlap {:.0} %: own voice \
                 passed {:.1} %, cut {:.1} %, leak {:.1} dB, ratio {:.1} dB",
                overlap * 100.0,
                t.own * 100.0,
                t.cut * 100.0,
                t.leak_db,
                t.ratio_db
            );
            assert!(t.cut < max_cut, "cut {}", t.cut);
            assert!(t.leak_db < max_leak, "leak {}", t.leak_db);
        }
    }
}
