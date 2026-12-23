//! Playout: jitter buffer -> drift-compensating resampler -> render device.
//!
//! Nothing here is calibrated or stored. Everything adapts at runtime, so any
//! combination of headsets on either PC works and re-adapts after a device
//! change:
//!
//! * **Buffer target** – the controller regulates the *minimum* buffer fill
//!   seen over each 0.5 s window (the trough) towards a target of
//!   `JITTER_RESERVE + queue margin + min(remote capture period, local
//!   render period) + headroom`. The queue margin is how much more than one period
//!   a render event has recently asked for (at most `SAFETY`): 0 for an
//!   exclusive-mode device, which always asks for exactly one period.
//!   The period term covers the moment, once per clock-beat cycle, where a
//!   render event and a sender burst swap order; it is derived from the live
//!   device periods (the sender reports its own in every packet), so any
//!   headset combination works without calibration. `headroom` grows by the
//!   size of any underrun that still happens (network jitter) and decays
//!   slowly.
//! * **Clock drift** – the PI controller's integral term converges on the
//!   ppm difference between the remote capture clock and the local render
//!   clock; the resampler consumes input slightly faster or slower.
//! * **Large excess** (start-up, after a stall) is removed by dropping whole
//!   frames, preferably during a quiet moment.
//! * **Loss / underrun** – repeat the last frame with a fade, then silence;
//!   fade back in on recovery. Never a hard click.

use crate::jitter::{JitterBuffer, Pop};
use crate::protocol::{Frame, FRAME_SAMPLES, SAMPLE_RATE};

/// Device-queue margin: the render callback keeps one period plus this much
/// queued in a shared-mode device (2 ms).
pub const SAFETY: usize = SAMPLE_RATE as usize / 500;
/// Samples kept in reserve at the buffer's lowest point for timing jitter
/// (thread wake-ups, network): 1 ms. Measured scheduler lateness on the
/// user's PCs is 0.6-1 ms and on a wired LAN the network adds < 0.1 ms;
/// bigger hiccups raise `headroom` (underrun) or insert a stall (near-empty
/// dip), so the reserve adapts upward on its own.
pub const JITTER_RESERVE: usize = SAMPLE_RATE as usize / 1000;
/// Upper limit for underrun-driven extra headroom (20 ms).
const MAX_HEADROOM: f64 = SAMPLE_RATE as f64 / 50.0;
/// Headroom decay: 1 ms per 5 minutes, expressed per controller window.
const HEADROOM_DECAY: f64 = (SAMPLE_RATE as f64 / 1000.0) / 600.0;
/// Controller update interval (0.5 s of rendered audio).
const WINDOW: usize = SAMPLE_RATE as usize / 2;
/// Max resampling correction. ±1000 ppm = ±1.7 cents: inaudible.
const MAX_PPM: f64 = 1000.0;
// PI gains. The plant moves the trough by -0.024 samples per ppm per window,
// so KP=4 / KI=0.1 give a critically damped loop (zeta ~ 1) that settles in
// ~10 s. Higher KI made it ring with +-800 ppm swings in the simulations.
const KP: f64 = 4.0; // ppm per sample of error
const KI: f64 = 0.1; // ppm per sample of error, per window
/// Windows before underruns start adding headroom (ignore start-up).
const SETTLE_WINDOWS: u32 = 4;
/// Excess above target (at the trough) that triggers frame dropping (5 ms).
const SKIP_THRESHOLD: usize = SAMPLE_RATE as usize / 200;
/// This much too much (20 ms) during a whole window is no burst pattern but
/// a backlog: this PC or the network stood still for a moment. Dropped at
/// once instead of after 2 s.
const BACKLOG: usize = SAMPLE_RATE as usize / 50;
/// Frame peak below which a skip is inaudible enough to do right away.
const QUIET_PEAK: i16 = 1000;
/// Force a pending skip after this many windows even if it never gets quiet.
const SKIP_MAX_WAIT: u32 = 4;
/// The same for a [`BACKLOG`]: there was a glitch just now anyway.
const BACKLOG_MAX_WAIT: u32 = 1;
/// Force a pending stall sooner: running dry would be worse than a gap.
const STALL_MAX_WAIT: u32 = 2;
/// Windows of trough history (4 x 0.5 s). Equal-period devices dip only
/// when a render event and a sender burst swap order, which may happen in
/// every other window; steering on the minimum over 2 s sees those dips.
const HISTORY: usize = 4;

/// Largest headroom increase from one underrun (5 ms): the silence played
/// can be much longer than the shortfall that caused it.
const MAX_BUMP: usize = SAMPLE_RATE as usize / 200;

/// Nothing to play for this long is no jitter but an interruption: the other
/// PC restarts its sound, or the network was gone. 40 ms, twice the largest
/// headroom: more reserve would not have helped.
const INTERRUPTION: usize = 2 * MAX_HEADROOM as usize;

/// Experiment `lean_reserve`: this many windows of the last 5 minutes may
/// go beyond the reserve: about 2 filled holes a minute at most.
const LEAN_RANK: usize = 10;

/// The drift controller steers on this trough of the last four windows,
/// counted from the lowest (0): two dips in 2 s are not clock drift.
const STEER: usize = 2;

/// Experiment `stat_headroom`: windows of headroom need kept (5 min).
const NEED_WINDOWS: usize = 600;
/// Experiment `stat_headroom`: the largest need is held this long (30 s),
/// after that only the second-largest of the last 5 minutes counts.
const NEED_HOLD: usize = 60;
/// Experiment `stat_headroom`: decrease per window when the need has gone
/// (0.1 ms per 0.5 s = 1 ms per 5 s).
const STAT_DECAY: f64 = SAMPLE_RATE as f64 / 10_000.0;

/// Headroom from the recent *distribution* of dips (experiment
/// `stat_headroom`, after the "second-largest dip" idea in
/// docs/latency-research.md F, and in the spirit of the quantile-based
/// targets of WebRTC NetEq and Jamulus' auto jitter buffer).
///
/// Each controller window records its *need*: the headroom that would have
/// kept that window's trough at [`JITTER_RESERVE`] (`headroom + reserve -
/// trough`, plus the silence played if it underran). The headroom is the
/// largest need of the last 30 s or the second-largest of the last 5 min,
/// whichever is larger: one isolated dip costs latency for 30 s instead
/// of an hour, while dips that recur keep their reserve. It rises at once
/// and decays 1 ms per 5 s.
pub(crate) struct NeedTracker {
    needs: [u16; NEED_WINDOWS],
    idx: usize,
    /// Largest need seen in the current window.
    cur: usize,
}

impl NeedTracker {
    fn new() -> Self {
        NeedTracker {
            needs: [0; NEED_WINDOWS],
            idx: 0,
            cur: 0,
        }
    }

    /// Records a need (samples of headroom) in the current window.
    fn record(&mut self, need: usize) {
        self.cur = self.cur.max(need);
    }

    /// The need that `rank` windows of the last 5 minutes went beyond
    /// (experiment `lean_reserve`).
    fn beyond(&self, rank: usize) -> usize {
        let mut sorted = self.needs;
        sorted.sort_unstable_by(|a, b| b.cmp(a));
        sorted[rank] as usize
    }

    /// Closes the window; returns the headroom the statistics ask for.
    fn close_window(&mut self) -> usize {
        self.needs[self.idx] = self.cur.min(u16::MAX as usize) as u16;
        self.cur = 0;
        self.idx = (self.idx + 1) % NEED_WINDOWS;
        let (mut first, mut second) = (0u16, 0u16);
        for &n in &self.needs {
            if n > first {
                second = first;
                first = n;
            } else if n > second {
                second = n;
            }
        }
        let recent = (1..=NEED_HOLD)
            .map(|k| self.needs[(self.idx + NEED_WINDOWS - k) % NEED_WINDOWS])
            .max()
            .unwrap_or(0);
        second.max(recent) as usize
    }
}

/// What one experiment would have done; see [`Forecast`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Would {
    /// The headroom it would have now, in samples; less than zero if it
    /// would do without part of the fixed reserve as well.
    pub headroom: i32,
    /// Windows of 0.5 s that would have run dry with it.
    pub dry: u64,
}

/// What experiments `stat_headroom` and `lean_reserve` would have done with
/// the dips that really happen while they are off: runs along during a
/// normal conversation, without touching the sound. (Their cost, extra
/// dropouts, depends on how often a wireless mic stutters, which no
/// simulation can tell.)
struct Forecast {
    need: NeedTracker,
    stat_headroom: f64,
    /// `lean_reserve` has no crossing reserve: needs with that on top.
    lean_need: NeedTracker,
}

impl Forecast {
    /// `need`: samples of headroom this window would have taken to stay at
    /// the reserve (less than zero: some to spare).
    fn record(&mut self, need: f64, crossing: usize) {
        self.need.record(need.max(0.0) as usize);
        self.lean_need
            .record((need + crossing as f64).max(0.0) as usize);
    }

    fn close_window(&mut self, crossing: usize, would: &mut [Would; 2]) {
        let crossing = crossing as i32;
        let needs = [self.need.cur as i32, self.lean_need.cur as i32 - crossing];
        for (w, need) in would.iter_mut().zip(needs) {
            w.dry += (need > w.headroom + JITTER_RESERVE as i32) as u64;
        }
        let want = (self.need.close_window() as f64).min(MAX_HEADROOM);
        self.stat_headroom = (self.stat_headroom - STAT_DECAY).max(want);
        would[0].headroom = self.stat_headroom as i32;
        self.lean_need.close_window();
        let lean = self.lean_need.beyond(LEAN_RANK).min(MAX_HEADROOM as usize);
        would[1].headroom = lean as i32 - crossing;
    }
}

/// Gain ramp steps per sample.
const FADE_IN_STEP: f32 = 1.0 / 48.0; // 1 ms
const FADE_OUT_STEP: f32 = 1.0 / FRAME_SAMPLES as f32; // over one frame

/// Smallest device-queue margin [`RenderQueue`] goes down to (0.5 ms).
pub const MIN_QUEUE_MARGIN: usize = SAMPLE_RATE as usize / 2000;
/// Padding below the margin at an event that still counts as "the device
/// took exactly one period" (0.1 ms; an engine may take a sample more or
/// less now and then).
pub const PULL_TOLERANCE: usize = SAMPLE_RATE as usize / 10_000;

/// How many samples the render callback writes at a device event: enough to
/// keep one period plus a margin (at most [`SAFETY`]) queued in the device,
/// but never more than the device has room for. In exclusive mode the
/// device always asks for exactly one period (`padding` 0, `room` = period).
///
/// The margin protects against our render thread waking late while the
/// device keeps playing. Whether it does anything depends on the device: a
/// sound card that plays our buffer continuously eats into the margin by
/// the wake-up lateness, but the Windows audio engine (shared mode) takes
/// exactly one period per pass and signals us right after, so there the
/// padding at every event is the margin itself, however late we wake, and
/// the margin is pure delay (if we miss a whole pass, 2 ms would not save
/// it either). So: watch the lowest padding at an event over 2 s. If
/// nothing of the margin was ever eaten (within [`PULL_TOLERANCE`]), the
/// device pulls in periods and the margin shrinks by 0.25 ms per 2 s down
/// to [`MIN_QUEUE_MARGIN`]; as soon as anything is eaten the device plays
/// continuously and the margin is [`SAFETY`] again, as before.
pub struct RenderQueue {
    margin: usize,
    window_low: usize,
    window_samples: usize,
}

impl Default for RenderQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderQueue {
    /// Adaptation window: 2 s of requested audio.
    const WINDOW: usize = SAMPLE_RATE as usize * 2;
    /// Largest decrease per window (0.25 ms).
    const STEP_DOWN: usize = SAMPLE_RATE as usize / 4000;

    pub fn new() -> Self {
        RenderQueue {
            margin: SAFETY,
            window_low: usize::MAX,
            window_samples: 0,
        }
    }

    /// Current margin above one period, in samples.
    pub fn margin(&self) -> usize {
        self.margin
    }

    /// Samples to write now for a device that still holds `padding` and has
    /// room for `room` more.
    pub fn request(&mut self, period: usize, padding: usize, room: usize) -> usize {
        let want = (period + self.margin).saturating_sub(padding).min(room);
        if want == 0 {
            return 0;
        }
        self.window_low = self.window_low.min(padding);
        self.window_samples += want;
        if self.window_samples >= Self::WINDOW {
            let low = self.window_low;
            self.window_low = usize::MAX;
            self.window_samples = 0;
            // Exclusive mode reports padding 0: the margin does not matter
            // there (the device asks for exactly one period) and stays full.
            let eaten = self.margin.saturating_sub(low);
            self.margin = if low == 0 || eaten > PULL_TOLERANCE {
                SAFETY
            } else {
                self.margin
                    .saturating_sub(Self::STEP_DOWN)
                    .max(MIN_QUEUE_MARGIN)
            };
        }
        want
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct PlayoutStats {
    pub underruns: u64,
    pub concealed: u64,
    pub skipped_frames: u64,
    /// Silent frames inserted to refill a buffer far below target.
    pub stalled_frames: u64,
    /// Frames played while there was nothing to play.
    pub dry_frames: u64,
    /// Lowest fill in the last controller window, in samples.
    pub trough: usize,
    /// Current correction in ppm (+ = consuming faster).
    pub ppm: f64,
    /// Current trough target, in samples.
    pub target: usize,
    /// Underrun-driven part of the target, in samples.
    pub headroom: usize,
    /// What `[stat_headroom, lean_reserve]` would have done, while both
    /// are off.
    pub forecast: [Would; 2],
    /// Output samples rendered so far.
    pub rendered: u64,
    /// Extra input samples consumed by resampling (+) or stretched (-).
    pub resampled: f64,
}

impl PlayoutStats {
    /// Total clock correction applied so far (resampling + dropped frames),
    /// in ppm of rendered audio. Should equal the clock difference.
    pub fn effective_ppm(&self) -> f64 {
        if self.rendered == 0 {
            return 0.0;
        }
        let extra = self.resampled
            + (self.skipped_frames as f64 - self.stalled_frames as f64) * FRAME_SAMPLES as f64;
        extra / self.rendered as f64 * 1e6
    }
}

pub struct Playout {
    experiments: crate::experiments::Experiments,
    pub jb: JitterBuffer,
    frame: Frame,
    /// Experiment `conceal_pitch`.
    conceal: crate::conceal::Concealer,
    /// `frame` is made-up sound although it came as [`Pop::Audio`].
    filled: bool,
    pos: usize,
    last_peak: i16,
    gain: f32,
    gain_target: f32,
    gain_step: f32,
    primed: bool,
    in_underrun: bool,
    empty_run: usize,
    /// An underrun ended in this window: the silence it played has already
    /// refilled the buffer.
    ran_dry: bool,
    headroom: f64,
    remote_period: usize,
    render_period: usize,
    // Resampler: 4-point history and fractional read position.
    hist: [f32; 4],
    frac: f64,
    // Controller.
    window_min: usize,
    window_rendered: usize,
    integral: f64,
    skip_pending: usize,
    skip_wait: u32,
    /// What must be skipped is a [`BACKLOG`].
    backlog: bool,
    /// This frame is inserted silence, not audio.
    stalled: bool,
    /// Silent frames still to insert (buffer far below target).
    stall_pending: usize,
    stall_wait: u32,
    /// Troughs of the last few windows; their minimum steers the controller.
    troughs: [usize; HISTORY],
    /// Largest render request above one render period, in this window and
    /// in the last few (same ring index as `troughs`).
    window_excess: usize,
    excess: [usize; HISTORY],
    trough_idx: usize,
    windows: u32,
    /// Experiment `stat_headroom`.
    need: NeedTracker,
    /// ... and what it would do while it is off.
    forecast: Forecast,
    pub stats: PlayoutStats,
}

impl Default for Playout {
    fn default() -> Self {
        Self::new()
    }
}

fn gcd(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

#[inline]
fn hermite(h: &[f32; 4], t: f32) -> f32 {
    // Catmull-Rom between h[1] and h[2].
    let c0 = h[1];
    let c1 = 0.5 * (h[2] - h[0]);
    let c2 = h[0] - 2.5 * h[1] + 2.0 * h[2] - 0.5 * h[3];
    let c3 = 0.5 * (h[3] - h[0]) + 1.5 * (h[1] - h[2]);
    ((c3 * t + c2) * t + c1) * t + c0
}

impl Playout {
    /// Applies experiment toggles (night run). Call before rendering.
    pub fn set_experiments(&mut self, e: crate::experiments::Experiments) {
        self.experiments = e;
    }

    pub fn new() -> Self {
        Playout {
            experiments: Default::default(),
            jb: JitterBuffer::new(),
            frame: [0; FRAME_SAMPLES],
            conceal: Default::default(),
            filled: false,
            pos: FRAME_SAMPLES,
            last_peak: 0,
            gain: 0.0,
            gain_target: 0.0,
            gain_step: FADE_IN_STEP,
            primed: false,
            in_underrun: false,
            empty_run: 0,
            ran_dry: false,
            headroom: 0.0,
            remote_period: FRAME_SAMPLES,
            render_period: FRAME_SAMPLES,
            hist: [0.0; 4],
            frac: 1.0,
            window_min: usize::MAX,
            window_rendered: 0,
            integral: 0.0,
            skip_pending: 0,
            skip_wait: 0,
            backlog: false,
            stalled: false,
            stall_pending: 0,
            stall_wait: 0,
            troughs: [usize::MAX; HISTORY],
            // Until requests have been seen, assume the worst (full margin).
            window_excess: 0,
            excess: [SAFETY; HISTORY],
            trough_idx: 0,
            windows: 0,
            need: NeedTracker::new(),
            forecast: Forecast {
                need: NeedTracker::new(),
                stat_headroom: 0.0,
                lean_need: NeedTracker::new(),
            },
            stats: PlayoutStats::default(),
        }
    }

    /// Adds a received frame. `remote_period` is the sender's capture period
    /// in samples (from the packet); 0 means unknown.
    pub fn push(&mut self, seq: u64, remote_period: usize, frame: &Frame) {
        if remote_period > 0 {
            self.remote_period = remote_period;
        }
        let resets = self.jb.stats.resets;
        self.jb.push(seq, frame);
        if self.jb.stats.resets != resets {
            self.start_over();
        }
    }

    /// Tells the playout the local render device period, in samples.
    pub fn set_render_period(&mut self, frames: usize) {
        self.render_period = frames.max(1);
    }

    /// The trough the controller aims for, in samples.
    ///
    /// At the "crossing" moment a render event can arrive just before the
    /// sender's burst. That event still takes up to one render period plus
    /// whatever the device queue is short of (up to `SAFETY` with
    /// [`RenderQueue`]) from the buffer, so the trough must cover
    /// `min(burst, period)`, that queue margin *and* a jitter reserve. With
    /// only one margin, precise timers (found on a quiet Windows PC) ran it
    /// dry. The queue margin is measured: an exclusive-mode device always
    /// asks for exactly one period and needs none.
    pub fn target(&self) -> usize {
        JITTER_RESERVE + self.queue_margin() + self.crossing_reserve() + self.headroom as usize
    }

    /// The part of the target that covers a render event and a sender burst
    /// swapping order: the smaller of the two periods. Experiment
    /// `lattice_reserve`: only gcd(remote, render) samples. With unequal
    /// periods, the burst/render phases visited within one cycle of
    /// lcm(periods) form a lattice with spacing gcd(periods); the 2 s
    /// trough history sees the worst lattice point, and clock drift can
    /// only move the true worst phase up to one lattice step away from it.
    /// Equal periods (or one a multiple of the other): gcd = min, unchanged.
    ///
    /// Experiment `lean_reserve`: nothing fixed. What the crossing really
    /// takes shows up as a need in the windows where it happens.
    fn crossing_reserve(&self) -> usize {
        if self.experiments.lean_reserve {
            return 0;
        }
        if self.experiments.lattice_reserve {
            gcd(self.remote_period, self.render_period)
        } else {
            self.remote_period.min(self.render_period)
        }
    }

    /// Largest recent render request above one render period (≤ `SAFETY`).
    fn queue_margin(&self) -> usize {
        let seen = self.excess.iter().copied().max().unwrap_or(SAFETY);
        seen.max(self.window_excess).min(SAFETY)
    }

    /// Samples ready to play: rest of the current frame + queued frames.
    pub fn fill(&self) -> usize {
        (FRAME_SAMPLES - self.pos) + self.jb.queued_frames() * FRAME_SAMPLES
    }

    /// Fills `out` completely. Call once per device event.
    pub fn render(&mut self, out: &mut [i16]) {
        if self.empty_run >= INTERRUPTION {
            self.start_over();
        }
        if !self.primed {
            // Start once the buffer holds the target plus one sender burst
            // or this render request, whichever is larger: right after
            // starting a render takes about that much, so the first trough
            // lands on the target instead of below it.
            let start_at = self.target() + self.remote_period.max(FRAME_SAMPLES).max(out.len());
            // A backlog (packets that piled up while the device was being
            // opened) would only add latency: keep just what we start with.
            while self.fill() > start_at + FRAME_SAMPLES && self.jb.queued_frames() > 1 {
                let mut scratch = [0i16; FRAME_SAMPLES];
                self.jb.pop(&mut scratch);
                self.stats.skipped_frames += 1;
            }
            if self.fill() < start_at {
                out.fill(0);
                return;
            }
            self.primed = true;
        }
        self.window_excess = self
            .window_excess
            .max(out.len().saturating_sub(self.render_period));
        let step = 1.0 + self.stats.ppm * 1e-6;
        self.stats.rendered += out.len() as u64;
        self.stats.resampled += out.len() as f64 * self.stats.ppm * 1e-6;
        for o in out.iter_mut() {
            while self.frac >= 1.0 {
                self.frac -= 1.0;
                let x = self.next_input();
                self.hist = [self.hist[1], self.hist[2], self.hist[3], x];
            }
            let y = hermite(&self.hist, self.frac as f32);
            *o = y.round().clamp(-32768.0, 32767.0) as i16;
            self.frac += step;
        }
        self.observe(out.len());
    }

    /// After an [`INTERRUPTION`] or a jump in the sequence numbers: wait until there is enough to play again,
    /// as at the very start, with the clock difference and the headroom of
    /// before. No reserve can cover such a silence, so it does not count as
    /// a reason for more: that used to add 10-20 ms of delay for an hour.
    fn start_over(&mut self) {
        self.primed = false;
        self.gain = 0.0;
        self.in_underrun = false;
        self.empty_run = 0;
        self.ran_dry = false;
        self.windows = 0;
        self.window_min = usize::MAX;
        self.window_rendered = 0;
        self.troughs = [usize::MAX; HISTORY];
        (self.skip_pending, self.skip_wait, self.backlog) = (0, 0, false);
        (self.stall_pending, self.stall_wait) = (0, 0);
    }

    fn fills_holes(&self) -> bool {
        self.experiments.conceal_pitch || self.experiments.lean_reserve
    }

    fn next_input(&mut self) -> f32 {
        if self.pos >= FRAME_SAMPLES {
            self.fetch_frame();
        }
        let s = self.frame[self.pos] as f32;
        self.pos += 1;
        if self.gain < self.gain_target {
            self.gain = (self.gain + self.gain_step).min(self.gain_target);
        } else if self.gain > self.gain_target {
            self.gain = (self.gain - self.gain_step).max(self.gain_target);
        }
        s * self.gain
    }

    /// Pops the next frame into `self.frame`. While a skip is pending, frames
    /// are dropped only if they are silent themselves and follow a silent
    /// frame, so removing them is inaudible (forced after SKIP_MAX_WAIT).
    fn pop_skipping(&mut self) -> Pop {
        // Refill: play one frame of silence instead of consuming one, right
        // after a quiet frame so it falls in a pause (forced if overdue).
        if self.stall_pending > 0
            && (self.last_peak < QUIET_PEAK || self.stall_wait >= STALL_MAX_WAIT)
        {
            self.stall_pending -= 1;
            self.stats.stalled_frames += 1;
            if self.stall_pending == 0 {
                self.stall_wait = 0;
            }
            if self.fills_holes() {
                self.conceal.hole(&mut self.frame);
                self.filled = true;
            } else {
                self.fade_away();
                self.stalled = true;
            }
            return Pop::Audio;
        }
        // The first dropped frame: how the sound would have gone on.
        let mut dropped: Option<[i16; FRAME_SAMPLES]> = None;
        loop {
            let r = self.jb.pop(&mut self.frame);
            if r == Pop::Audio && self.skip_pending > 0 && self.jb.queued_frames() > 1 {
                let peak = self
                    .frame
                    .iter()
                    .map(|s| s.saturating_abs())
                    .max()
                    .unwrap_or(0);
                let max_wait = if self.backlog {
                    BACKLOG_MAX_WAIT
                } else {
                    SKIP_MAX_WAIT
                };
                let forced = self.skip_wait >= max_wait;
                if forced || (self.last_peak < QUIET_PEAK && peak < QUIET_PEAK) {
                    self.skip_pending -= 1;
                    self.stats.skipped_frames += 1;
                    if self.skip_pending == 0 {
                        self.skip_wait = 0;
                        self.backlog = false;
                    }
                    dropped.get_or_insert(self.frame);
                    continue;
                }
            }
            if let Some(old) = dropped {
                if self.fills_holes() {
                    self.conceal.jump();
                } else if r == Pop::Audio {
                    // Cross-fade over this frame, so the splice does not click.
                    for (i, (new, old)) in self.frame.iter_mut().zip(old).enumerate() {
                        let w = (i as i32 * 2 + 1, FRAME_SAMPLES as i32 * 2);
                        *new = ((*new as i32 * w.0 + old as i32 * (w.1 - w.0)) / w.1) as i16;
                    }
                }
            }
            return r;
        }
    }

    /// Nothing to play: `self.frame` still holds the previous frame. Play it
    /// backwards while fading out, which continues where the sound was
    /// (from its start there would be a step, heard as a tick).
    fn fade_away(&mut self) {
        self.frame.reverse();
        self.gain_target = 0.0;
        self.gain_step = FADE_OUT_STEP;
    }

    fn fetch_frame(&mut self) {
        self.pos = 0;
        match self.pop_skipping() {
            Pop::Audio => {
                if self.in_underrun {
                    // We had to play silence: keep that much more in reserve.
                    if self.windows >= SETTLE_WINDOWS {
                        // One glitch raises the reserve by at most MAX_BUMP.
                        let bump = self.empty_run.min(MAX_BUMP) as f64;
                        if self.experiments.lean_reserve {
                            let need = self.headroom + (JITTER_RESERVE as f64) + bump;
                            self.need.record(need as usize);
                        } else if self.experiments.stat_headroom {
                            // The trough was `bump` below empty: enough
                            // headroom to have stayed at the reserve.
                            let need = self.headroom + (JITTER_RESERVE as f64) + bump;
                            self.need.record(need as usize);
                            self.headroom = self.headroom.max(need).min(MAX_HEADROOM);
                        } else {
                            let need = self.headroom + (JITTER_RESERVE as f64) + bump;
                            self.forecast.record(need, self.crossing_reserve());
                            self.headroom = (self.headroom + bump).min(MAX_HEADROOM);
                        }
                    }
                    self.in_underrun = false;
                    self.empty_run = 0;
                    self.ran_dry = true;
                }
                if self.fills_holes() && !std::mem::take(&mut self.filled) {
                    self.conceal.real(&mut self.frame);
                }
                self.last_peak = self
                    .frame
                    .iter()
                    .map(|s| s.saturating_abs())
                    .max()
                    .unwrap_or(0);
                if !std::mem::take(&mut self.stalled) {
                    self.gain_target = 1.0;
                    self.gain_step = FADE_IN_STEP;
                }
            }
            Pop::Lost => {
                self.stats.concealed += 1;
                if self.fills_holes() {
                    self.conceal.hole(&mut self.frame);
                    return;
                }
                self.fade_away();
            }
            Pop::Empty => {
                // Keep going with a fade to silence; nothing is consumed, so the
                // stream resumes where it left off once data arrives.
                if !self.in_underrun {
                    self.stats.underruns += 1;
                    self.in_underrun = true;
                }
                self.empty_run += FRAME_SAMPLES;
                self.stats.dry_frames += 1;
                if self.fills_holes() {
                    self.conceal.hole(&mut self.frame);
                    return;
                }
                self.fade_away();
            }
        }
    }

    /// Experiment `stat_headroom`: see [`NeedTracker`].
    fn update_stat_headroom(&mut self, trough: usize) {
        let need = self.headroom + JITTER_RESERVE as f64 - trough as f64;
        if need > 0.0 {
            self.need.record(need as usize);
        }
        let want = (self.need.close_window() as f64).min(MAX_HEADROOM);
        self.headroom = if want >= self.headroom {
            want
        } else {
            (self.headroom - STAT_DECAY).max(want)
        };
    }

    /// The trough the drift controller steers on. `low`: lowest of the last
    /// 2 s.
    ///
    /// Not simply `low`: dips are what the headroom is for. Filling the
    /// buffer after each of them, while anything far above the target is
    /// thrown away without counting, drove the controller to -1000 ppm: it
    /// kept making audio that it then had to discard, on top of a reserve
    /// that already covered the dip. A dip deeper than the headroom counts
    /// for the part beyond it; with `lean_reserve` that is meant to happen
    /// now and then.
    fn steer_low(&self, low: usize) -> usize {
        let mut sorted = self.troughs;
        sorted.sort_unstable();
        match sorted[STEER] {
            usize::MAX => low,
            t if self.experiments.lean_reserve => t,
            t => t.min(low + self.headroom as usize),
        }
    }

    fn observe(&mut self, rendered: usize) {
        self.window_min = self.window_min.min(self.fill());
        self.window_rendered += rendered;
        if self.window_rendered < WINDOW {
            return;
        }
        let trough = self.window_min;
        self.window_min = usize::MAX;
        self.window_rendered = 0;
        self.stats.trough = trough;
        // Only count windows in which audio is actually flowing: before the
        // first packet the render thread idles and those windows say nothing.
        if self.primed {
            self.windows = self.windows.saturating_add(1);
        }
        if self.skip_pending > 0 {
            self.skip_wait += 1;
        }
        if self.stall_pending > 0 {
            self.stall_wait += 1;
        }
        self.troughs[self.trough_idx] = trough;
        if self.primed {
            self.excess[self.trough_idx] = self.window_excess;
        }
        self.window_excess = 0;
        self.trough_idx = (self.trough_idx + 1) % HISTORY;
        let low = self.troughs.iter().copied().min().unwrap_or(trough);
        // Still nothing to play: how bad it is shows when sound comes back
        // (or it becomes an interruption).
        let settled = self.primed && self.windows >= SETTLE_WINDOWS && !self.in_underrun;

        if self.experiments.lean_reserve {
            if settled {
                let need = self.headroom + JITTER_RESERVE as f64 - trough as f64;
                self.need.record(need.max(0.0) as usize);
                self.need.close_window();
                self.headroom = (self.need.beyond(LEAN_RANK) as f64).min(MAX_HEADROOM);
            }
        } else if self.experiments.stat_headroom {
            if settled {
                self.update_stat_headroom(trough);
            }
        } else {
            if settled {
                let need = self.headroom + JITTER_RESERVE as f64 - trough as f64;
                let crossing = self.crossing_reserve();
                self.forecast.record(need, crossing);
                self.forecast
                    .close_window(crossing, &mut self.stats.forecast);
            }
            self.headroom = (self.headroom - HEADROOM_DECAY).max(0.0);
        }
        let target = self.target();
        self.stats.target = target;
        self.stats.headroom = self.headroom as usize;
        let ran_dry = std::mem::take(&mut self.ran_dry);
        if self.primed
            && trough < JITTER_RESERVE
            && self.stall_pending == 0
            && !self.in_underrun
            && !self.experiments.lean_reserve
        {
            // Dangerously close to empty (a dip the slow controller cannot
            // catch in time): insert silence in the next pause. Dips down to
            // the target minus one period are expected and left alone. Not
            // after an underrun: the silence it played did the same already,
            // a second helping was one more hole and more delay.
            if !ran_dry {
                self.stall_pending = (2 * JITTER_RESERVE - trough).div_ceil(FRAME_SAMPLES);
            }
            self.skip_pending = 0;
            // A near-empty dip means the reserve was too small (wireless
            // headsets deliver mic audio in irregular bursts): add 1 ms, so we
            // don't oscillate between refilling and trimming.
            // (Experiment `stat_headroom`: already counted as a need.)
            if self.windows >= SETTLE_WINDOWS && !self.experiments.stat_headroom {
                self.headroom = (self.headroom + (SAMPLE_RATE / 1000) as f64).min(MAX_HEADROOM);
            }
        }
        if self.primed && trough > target + BACKLOG && trough != usize::MAX {
            self.backlog = true;
            self.skip_pending = (trough - target) / FRAME_SAMPLES;
            self.stats.ppm = self.integral;
            return;
        }
        if low > target + SKIP_THRESHOLD && low != usize::MAX {
            // Far too much buffered, consistently for 2 s: drop whole frames
            // instead of slowly resampling it away. Hold the drift estimate.
            self.skip_pending = (low - target) / FRAME_SAMPLES;
            self.stats.ppm = self.integral;
            return;
        }
        let steer = self.steer_low(low);
        let err = steer as f64 - target as f64;
        self.integral = (self.integral + KI * err).clamp(-MAX_PPM, MAX_PPM);
        self.stats.ppm = (KP * err + self.integral).clamp(-MAX_PPM, MAX_PPM);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic pseudo-random generator for the simulations.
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

    #[test]
    fn hermite_hits_sample_points() {
        let h = [1.0, 2.0, 3.0, 4.0];
        assert!((hermite(&h, 0.0) - 2.0).abs() < 1e-6);
        assert!((hermite(&h, 1.0) - 3.0).abs() < 1e-6);
        assert!((hermite(&h, 0.5) - 2.5).abs() < 1e-6); // linear data stays linear
    }

    #[test]
    fn unity_ratio_is_transparent() {
        let mut p = Playout::new();
        let mut out = [0i16; FRAME_SAMPLES];
        let mut collected = Vec::new();
        for seq in 0..40u64 {
            let mut f = [0i16; FRAME_SAMPLES];
            for (i, s) in f.iter_mut().enumerate() {
                *s = (((seq * FRAME_SAMPLES as u64 + i as u64) % 200) as i16 - 100) * 100;
            }
            p.push(seq, FRAME_SAMPLES, &f);
            p.render(&mut out);
            collected.extend_from_slice(&out);
        }
        assert_eq!(p.stats.underruns, 0);
        // After the fade-in, output is the input delayed by a constant offset.
        let tail = &collected[collected.len() - 1000..];
        let max_step = tail
            .windows(2)
            .map(|w| (w[1] as i32 - w[0] as i32).abs())
            .max()
            .unwrap();
        assert!(max_step <= 20_000, "unexpected discontinuity {max_step}");
    }

    #[test]
    fn loss_is_concealed_without_underrun() {
        let mut p = Playout::new();
        let f = [1000i16; FRAME_SAMPLES];
        let mut out = [0i16; FRAME_SAMPLES];
        for seq in 0..3 {
            p.push(seq, FRAME_SAMPLES, &f);
        }
        p.render(&mut out);
        for seq in 3..50u64 {
            if seq != 10 {
                p.push(seq, FRAME_SAMPLES, &f);
            }
            p.render(&mut out);
        }
        assert_eq!(p.stats.concealed, 1);
        assert_eq!(p.stats.underruns, 0);
    }

    struct SimResult {
        underruns_after_warmup: u64,
        max_trough_ms_after_warmup: f64,
        avg_excess_ms: f64,
        effective_ppm: f64,
        concealed: u64,
    }

    /// Simulates a sender whose clock is off by `drift_ppm`, delivering bursts
    /// of `burst` samples (its capture period, whole frames) over a network with up to `jitter_ms` of jitter and
    /// `loss` packet loss, to a receiver rendering every `render_period`
    /// samples, for `seconds`.
    fn simulate(
        drift_ppm: f64,
        burst: usize,
        jitter_ms: f64,
        loss: f64,
        render_period: usize,
        seconds: f64,
    ) -> SimResult {
        simulate_dev(
            drift_ppm,
            burst,
            jitter_ms,
            loss,
            render_period,
            false,
            seconds,
        )
    }

    /// [`simulate`] with a choice of render device: `exclusive` asks for
    /// exactly one period per event (WASAPI exclusive ping-pong buffer).
    fn simulate_dev(
        drift_ppm: f64,
        burst: usize,
        jitter_ms: f64,
        loss: f64,
        render_period: usize,
        exclusive: bool,
        seconds: f64,
    ) -> SimResult {
        simulate_exp(
            drift_ppm,
            burst,
            jitter_ms,
            loss,
            render_period,
            exclusive,
            seconds,
            Default::default(),
        )
    }

    /// [`simulate_dev`] with experiment toggles (night run, N4).
    #[allow(clippy::too_many_arguments)]
    fn simulate_exp(
        drift_ppm: f64,
        burst: usize,
        jitter_ms: f64,
        loss: f64,
        render_period: usize,
        exclusive: bool,
        seconds: f64,
        experiments: crate::experiments::Experiments,
    ) -> SimResult {
        let rate = SAMPLE_RATE as f64;
        let mut rng = Lcg(12345);
        let mut p = Playout::new();
        p.set_experiments(experiments);
        p.set_render_period(render_period);
        let mut out = vec![0i16; render_period * 2];

        let send_interval = burst as f64 / rate / (1.0 + drift_ppm * 1e-6);
        let remote_period = burst;
        let burst = burst / FRAME_SAMPLES;
        let render_interval = render_period as f64 / rate;
        let margin = SAFETY; // device queue target above one period
        let mut next_send = 0.0;
        let mut next_render = 0.003; // arbitrary phase
        let mut seq = 0u64;
        // In-flight packets: (arrival time, seq). Small, kept sorted by arrival.
        let mut in_flight: Vec<(f64, u64)> = Vec::new();
        let mut device_queue = 0.0f64; // samples queued in the render device
        let mut last_render_t = 0.0;

        let warmup = 10.0;
        let mut underruns_at_warmup = None;
        let mut max_trough = 0usize;
        let mut excess_sum = 0.0f64;
        let mut excess_n = 0u64;
        let mut stats_at_warmup = None;
        let frame = [500i16; FRAME_SAMPLES];

        while next_render < seconds {
            if next_send <= next_render {
                // Packets of one burst leave back-to-back, so they share the
                // burst's network/scheduling delay and arrive ~20 µs apart.
                let burst_delay = 0.0003 + rng.next_f64() * jitter_ms / 1000.0;
                for i in 0..burst {
                    if rng.next_f64() >= loss {
                        in_flight.push((next_send + burst_delay + i as f64 * 20e-6, seq));
                    }
                    seq += 1;
                }
                next_send += send_interval;
                continue;
            }
            let t = next_render;
            in_flight.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
            let ready = in_flight.iter().take_while(|(a, _)| *a <= t).count();
            for (_, s) in in_flight.drain(..ready) {
                p.push(s, remote_period, &frame);
            }
            device_queue = (device_queue - (t - last_render_t) * rate).max(0.0);
            last_render_t = t;
            let want = if exclusive {
                render_period
            } else {
                (render_period + margin).saturating_sub(device_queue as usize)
            };
            p.render(&mut out[..want]);
            device_queue += want as f64;
            next_render += render_interval;

            if t >= warmup {
                underruns_at_warmup.get_or_insert(p.stats.underruns);
                stats_at_warmup.get_or_insert(p.stats);
                max_trough = max_trough.max(p.stats.trough);
                excess_sum += p.stats.trough as f64 - p.stats.target as f64;
                excess_n += 1;
            }
        }
        SimResult {
            underruns_after_warmup: p.stats.underruns - underruns_at_warmup.unwrap_or(0),
            max_trough_ms_after_warmup: max_trough as f64 * 1000.0 / rate,
            avg_excess_ms: excess_sum / excess_n.max(1) as f64 * 1000.0 / rate,
            effective_ppm: {
                // Correction applied after warm-up only.
                let w = stats_at_warmup.unwrap_or_default();
                let frames = (p.stats.skipped_frames - w.skipped_frames) as f64
                    - (p.stats.stalled_frames - w.stalled_frames) as f64;
                let extra = (p.stats.resampled - w.resampled) + frames * FRAME_SAMPLES as f64;
                extra / (p.stats.rendered - w.rendered).max(1) as f64 * 1e6
            },
            concealed: p.stats.concealed,
        }
    }

    fn check(name: &str, r: &SimResult, drift: f64) {
        println!(
            "{name}: underruns {} | correction {:.1} ppm (drift {drift}) | \
             avg above target {:.2} ms | trough max {:.2} ms | concealed {}",
            r.underruns_after_warmup,
            r.effective_ppm,
            r.avg_excess_ms,
            r.max_trough_ms_after_warmup,
            r.concealed
        );
        assert_eq!(r.underruns_after_warmup, 0, "{name}: underruns");
        assert!(
            (r.effective_ppm - drift).abs() < 10.0,
            "{name}: drift not compensated"
        );
        assert!(
            r.avg_excess_ms < 4.0,
            "{name}: buffer sits too far above target"
        );
        assert!(r.max_trough_ms_after_warmup < 25.0, "{name}: latency spike");
    }

    const THREE_HOURS: f64 = 3.0 * 3600.0;

    #[test]
    fn three_hours_sender_fast_10ms_devices() {
        let r = simulate(200.0, 480, 1.0, 0.0, 480, THREE_HOURS);
        check("+200 ppm, 10 ms", &r, 200.0);
    }

    #[test]
    fn three_hours_sender_slow_mixed_devices() {
        let r = simulate(-200.0, 240, 1.0, 0.0, 128, THREE_HOURS);
        check("-200 ppm, 5 ms -> 2.67 ms", &r, -200.0);
    }

    #[test]
    fn three_hours_sender_slow_10ms_devices() {
        let r = simulate(-200.0, 480, 1.0, 0.0, 480, THREE_HOURS);
        check("-200 ppm, 10 ms", &r, -200.0);
    }

    #[test]
    fn same_period_both_sides_slow_drift() {
        // Worst case for beating: equal periods, tiny drift (crossing every ~8 min).
        let r = simulate(20.0, 480, 0.5, 0.0, 480, THREE_HOURS);
        check("+20 ppm, 10 ms -> 10 ms", &r, 20.0);
    }

    #[test]
    fn three_hours_exclusive_render_equal_periods() {
        // Exclusive render (no queue margin in the target) at the sender's
        // period: the crossing moment must still not run the buffer dry.
        let r = simulate_dev(30.0, 240, 1.0, 0.0, 240, true, THREE_HOURS);
        check("+30 ppm, 5 ms -> 5 ms exclusive", &r, 30.0);
        let r = simulate_dev(-30.0, 240, 1.0, 0.0, 144, true, THREE_HOURS);
        check("-30 ppm, 5 ms -> 3 ms exclusive", &r, -30.0);
    }

    #[test]
    fn three_hours_users_pcs() {
        // The field setup: 3 ms mics; PC1 renders exclusive at 3 ms, PC2
        // shared at 10 ms.
        let r = simulate_dev(40.0, 144, 1.0, 0.0, 144, true, THREE_HOURS);
        check("+40 ppm, 3 ms -> 3 ms exclusive", &r, 40.0);
        let r = simulate(-40.0, 144, 1.0, 0.0, 480, THREE_HOURS);
        check("-40 ppm, 3 ms -> 10 ms shared", &r, -40.0);
    }

    #[test]
    fn exclusive_render_needs_no_queue_margin() {
        let mut p = Playout::new();
        p.set_render_period(144);
        let f = [100i16; FRAME_SAMPLES];
        p.push(0, 240, &f);
        assert_eq!(p.target(), JITTER_RESERVE + SAFETY + 144);
        let mut out = [0i16; 144];
        let mut seq = 1;
        for _ in 0..(3 * SAMPLE_RATE as usize / 144) {
            while p.fill() < 1000 {
                p.push(seq, 240, &f);
                seq += 1;
            }
            p.render(&mut out);
        }
        assert_eq!(p.stats.underruns, 0);
        // Constant one-period requests for > 2 s: the margin is gone.
        assert_eq!(p.target(), JITTER_RESERVE + 144);
    }

    #[test]
    fn render_queue_margin_follows_the_device() {
        let period = 480;
        // Windows engine: one period taken per pass, the event right after:
        // the padding at an event is exactly the margin. Shrinks to the floor.
        let mut q = RenderQueue::new();
        let mut queued = 0usize;
        for _ in 0..2000 {
            queued = queued.saturating_sub(period);
            queued += q.request(period, queued, 3 * period - queued);
        }
        assert_eq!(q.margin(), MIN_QUEUE_MARGIN);
        // A sample more or less per pass still counts as pulling.
        let mut q = RenderQueue::new();
        let mut queued = 0usize;
        for i in 0..2000 {
            queued = queued.saturating_sub(period + i % 2);
            queued += q.request(period, queued, 3 * period - queued);
        }
        assert_eq!(q.margin(), MIN_QUEUE_MARGIN);
        // Continuously playing card, woken up 0.1-0.6 ms late: full margin.
        let mut q = RenderQueue::new();
        let mut queued = 0usize;
        for i in 0..2000 {
            let late = if i % 7 == 0 { 29 } else { 5 };
            queued = queued.saturating_sub(period + late);
            queued += q.request(period, queued, 3 * period - queued);
            queued += late; // the next event comes `late` samples earlier again
        }
        assert_eq!(q.margin(), SAFETY);
        // Ran dry: back to the full margin at once.
        q.request(period, 0, 3 * period);
        for _ in 0..300 {
            q.request(period, 0, 3 * period);
        }
        assert_eq!(q.margin(), SAFETY);
    }

    #[test]
    fn packet_loss_is_concealed_and_bounded() {
        let r = simulate(100.0, 480, 1.0, 0.001, 480, 1800.0);
        println!(
            "loss 0.1%: underruns {} concealed {} trough max {:.2} ms avg above target {:.2} ms",
            r.underruns_after_warmup, r.concealed, r.max_trough_ms_after_warmup, r.avg_excess_ms
        );
        // 0.1% of the packets are lost; each may cost at most one glitch.
        let lost = 1800.0 * (SAMPLE_RATE as f64 / FRAME_SAMPLES as f64) * 0.001;
        assert!(((r.underruns_after_warmup + r.concealed) as f64) < 1.4 * lost);
        // Target is 1 + 2 + 10 ms = 13 ms; one extra burst plus skip slack on top.
        assert!(r.max_trough_ms_after_warmup < 27.0);
    }

    #[test]
    fn bursty_sender_smooth_receiver() {
        let r = simulate(50.0, 480, 0.5, 0.0, 128, 600.0);
        check("+50 ppm, 10 ms -> 2.67 ms", &r, 50.0);
    }

    // --- N4 software experiments ---

    fn exp(f: impl Fn(&mut crate::experiments::Experiments)) -> crate::experiments::Experiments {
        let mut e = crate::experiments::Experiments::default();
        f(&mut e);
        e
    }

    #[test]
    fn gcd_works() {
        assert_eq!(gcd(144, 480), 48);
        assert_eq!(gcd(480, 144), 48);
        assert_eq!(gcd(144, 144), 144);
        assert_eq!(gcd(240, 128), 16);
        assert_eq!(gcd(447, 480), 3);
    }

    #[test]
    fn lattice_reserve_only_changes_unequal_periods() {
        let on = exp(|e| e.lattice_reserve = true);
        for (remote, render, want) in [
            (144, 480, 48),
            (144, 144, 144),
            (96, 480, 96),
            (480, 128, 32),
        ] {
            let mut p = Playout::new();
            p.set_experiments(on);
            p.set_render_period(render);
            p.push(0, remote, &[0; FRAME_SAMPLES]);
            let mut off = Playout::new();
            off.set_render_period(render);
            off.push(0, remote, &[0; FRAME_SAMPLES]);
            assert_eq!(p.crossing_reserve(), want, "{remote} -> {render}");
            assert_eq!(off.crossing_reserve(), remote.min(render));
        }
    }

    #[test]
    fn three_hours_lattice_reserve_unequal_periods() {
        let on = exp(|e| e.lattice_reserve = true);
        // The user's PC1 -> PC2 (3 ms mic -> 10 ms shared), both drift signs.
        let r = simulate_exp(-40.0, 144, 1.0, 0.0, 480, false, THREE_HOURS, on);
        check("lattice: -40 ppm, 3 ms -> 10 ms shared", &r, -40.0);
        let r = simulate_exp(40.0, 144, 1.0, 0.0, 480, false, THREE_HOURS, on);
        check("lattice: +40 ppm, 3 ms -> 10 ms shared", &r, 40.0);
        // Small lattice steps (gcd 16 and 32 samples), slow and fast drift.
        let r = simulate_exp(-200.0, 240, 1.0, 0.0, 128, false, THREE_HOURS, on);
        check("lattice: -200 ppm, 5 ms -> 2.67 ms", &r, -200.0);
        let r = simulate_exp(15.0, 480, 0.5, 0.0, 128, false, THREE_HOURS, on);
        check("lattice: +15 ppm, 10 ms -> 2.67 ms", &r, 15.0);
        // 10 ms mic -> 3 ms exclusive headset.
        let r = simulate_exp(-30.0, 480, 1.0, 0.0, 144, true, THREE_HOURS, on);
        check("lattice: -30 ppm, 10 ms -> 3 ms exclusive", &r, -30.0);
        // Equal periods: identical to the default behaviour.
        let r = simulate_exp(20.0, 480, 0.5, 0.0, 480, false, THREE_HOURS, on);
        check("lattice: +20 ppm, 10 ms -> 10 ms", &r, 20.0);
    }

    #[test]
    fn need_tracker_holds_largest_then_second_largest() {
        let mut t = NeedTracker::new();
        t.record(100);
        assert_eq!(t.close_window(), 100);
        t.record(500);
        assert_eq!(t.close_window(), 500);
        // The largest is held for NEED_HOLD windows ...
        for _ in 1..NEED_HOLD {
            assert_eq!(t.close_window(), 500);
        }
        // ... then only the second-largest of the last 5 minutes counts.
        assert_eq!(t.close_window(), 100);
        for _ in 0..NEED_WINDOWS - NEED_HOLD - 2 {
            assert_eq!(t.close_window(), 100);
        }
        // 5 minutes after the small one, nothing is left.
        assert_eq!(t.close_window(), 0);
        // Two large dips within 5 minutes keep their reserve.
        t.record(400);
        t.close_window();
        for _ in 0..200 {
            t.close_window();
        }
        t.record(450);
        t.close_window();
        for _ in 0..NEED_HOLD + 10 {
            t.close_window();
        }
        assert_eq!(t.close_window(), 400);
    }

    #[test]
    fn controller_ignores_dips_within_headroom() {
        let mut p = Playout::new();
        p.troughs = [500, 200, 520, 510];
        // No headroom: the plain minimum.
        assert_eq!(p.steer_low(200), 200);
        // Headroom covers the dip: steer on what is normal.
        p.headroom = 400.0;
        assert_eq!(p.steer_low(200), 510);
        // Dip deeper than the headroom: only the part beyond it counts.
        p.headroom = 100.0;
        assert_eq!(p.steer_low(200), 300);
        // Two dips are still dips, three are the new normal.
        p.headroom = 400.0;
        p.troughs = [500, 200, 250, 510];
        assert_eq!(p.steer_low(200), 500);
        p.troughs = [300, 200, 250, 510];
        assert_eq!(p.steer_low(200), 300);
        // Just started: not enough windows yet.
        p.troughs = [500, 200, usize::MAX, usize::MAX];
        assert_eq!(p.steer_low(200), 200);
    }

    /// Dropping frames in the middle of a word must not click.
    #[test]
    fn a_forced_skip_does_not_click() {
        let mut p = Playout::new();
        let (mut seq, mut n, mut out) = (0u64, 0u32, [0i16; 144]);
        let (mut last, mut steepest, mut normal) = (0i32, 0i32, 0i32);
        for round in 0..4000 {
            // 60 ms too much from round 2000 on (the tone runs on).
            for _ in 0..if round == 2000 { 63 } else { 3 } {
                let f: [i16; FRAME_SAMPLES] = std::array::from_fn(|_| {
                    n += 1;
                    ((n as f32 * 0.0271).sin() * 9000.0) as i16
                });
                p.push(seq, 144, &f);
                seq += 1;
            }
            p.render(&mut out);
            for s in out {
                steepest = steepest.max((s as i32 - last).abs());
                last = s as i32;
            }
            if round == 1999 {
                normal = std::mem::take(&mut steepest);
            }
        }
        println!("steepest step {steepest}, normal {normal}");
        assert!(p.stats.skipped_frames >= 50);
        assert!(steepest < normal * 3, "{steepest} against {normal}");
    }

    /// A hole (lost packet, nothing left to play, inserted silence) fades
    /// out from where the sound was, without a step at its start.
    #[test]
    fn holes_start_without_a_step() {
        for what in ["lost", "empty", "stall"] {
            let mut p = Playout::new();
            let (mut seq, mut n, mut out) = (0u64, 0u32, [0i16; 144]);
            let (mut last, mut steepest, mut normal) = (0i32, 0i32, 0i32);
            for round in 0..4000 {
                let hit = round >= 2000 && round % 100 == 0;
                // "empty": nothing arrives now, the sound goes on later.
                for i in 0..if hit && what == "empty" { 0 } else { 3 } {
                    let f: [i16; FRAME_SAMPLES] = std::array::from_fn(|_| {
                        n += 1;
                        ((n as f32 * 0.0271).sin() * 9000.0) as i16
                    });
                    if !(hit && what == "lost" && i == 1) {
                        p.push(seq, 144, &f);
                    }
                    seq += 1;
                }
                if hit && what == "stall" {
                    (p.stall_pending, p.stall_wait) = (1, STALL_MAX_WAIT);
                }
                for part in out.chunks_mut(48) {
                    p.render(part);
                    for s in part {
                        steepest = steepest.max((*s as i32 - last).abs());
                        last = *s as i32;
                    }
                }
                if round == 1999 {
                    normal = std::mem::take(&mut steepest);
                }
            }
            println!(
                "{what}: steepest step {steepest}, normal {normal} ({} lost, {} empty, {} stalled)",
                p.stats.concealed, p.stats.underruns, p.stats.stalled_frames
            );
            assert!(p.stats.concealed + p.stats.underruns + p.stats.stalled_frames > 3);
            assert!(steepest < normal * 3, "{steepest} against {normal}");
        }
    }

    /// A PC that stood still (loading a level, waking up) or packets that
    /// piled up: the delay must be back to normal in about a second, also
    /// when nobody pauses for breath. It used to take 4 s or more.
    #[test]
    fn a_backlog_is_gone_in_a_second() {
        for (backlog_ms, loud) in [(30, true), (60, false), (60, true), (200, true)] {
            let mut p = Playout::new();
            let (mut seq, mut out) = (0u64, [0i16; 144]);
            let mut n = 0u32;
            let mut push = |p: &mut Playout, frames: usize| {
                for _ in 0..frames {
                    let f: [i16; FRAME_SAMPLES] = std::array::from_fn(|_| {
                        n += 1;
                        let x = (n as f32 * 0.03).sin();
                        (x * if loud { 9000.0 } else { 300.0 }) as i16
                    });
                    p.push(seq, 144, &f);
                    seq += 1;
                }
            };
            for _ in 0..2000 {
                push(&mut p, 3);
                p.render(&mut out);
            }
            let normal = p.fill();
            push(&mut p, backlog_ms);
            let mut ms = 0;
            while p.fill() > normal + SKIP_THRESHOLD {
                push(&mut p, 3);
                p.render(&mut out);
                ms += 3;
                assert!(ms < 20_000);
            }
            println!("backlog {backlog_ms} ms, loud {loud}: normal again after {ms} ms");
            assert!(ms <= 1500, "{ms} ms");
            assert_eq!(p.stats.underruns, 0);
        }
    }

    /// The other PC restarts its sound (changed setting, another headset):
    /// nothing for a second or two. No reserve covers that, so it must not
    /// raise the delay of the rest of the evening either.
    #[test]
    fn an_interruption_is_not_a_reason_for_more_delay() {
        for (name, e) in [
            ("default", Default::default()),
            ("stat_headroom", exp(|e| e.stat_headroom = true)),
            ("lean_reserve", exp(|e| e.lean_reserve = true)),
        ] {
            // `skip`: sequence numbers that never arrived: the sender restarted
            // its sound, or the network lost them.
            for (silence_ms, skip) in [
                (21usize, crate::jitter::RESTART_SKIP),
                (60, 0),
                (800, 0),
                (2500, 0),
                (800, 800),
            ] {
                let mut p = Playout::new();
                p.set_experiments(e);
                p.set_render_period(144);
                let f = [100i16; FRAME_SAMPLES];
                let mut out = [0i16; 144];
                // Average fill over `ms`, in ms.
                let mut run = |p: &mut Playout, ms: usize, seq: Option<&mut u64>| {
                    let (mut sum, mut seq) = (0, seq);
                    for _ in 0..ms / 3 {
                        for _ in 0..3 {
                            if let Some(seq) = &mut seq {
                                p.push(**seq, 144, &f);
                                **seq += 1;
                            }
                        }
                        p.render(&mut out);
                        sum += p.fill();
                    }
                    sum as f32 / (ms / 3) as f32 / 48.0
                };
                let mut seq = 0u64;
                run(&mut p, 60_000, Some(&mut seq));
                let before = run(&mut p, 10_000, Some(&mut seq));
                run(&mut p, silence_ms, None);
                seq += skip;
                run(&mut p, 5_000, Some(&mut seq));
                let after = run(&mut p, 10_000, Some(&mut seq));
                println!("{name}, {silence_ms} ms of nothing: buffer {before:.1} -> {after:.1} ms");
                assert!(after < before + 1.0, "{after} ms");
                assert!(p.stats.underruns <= 1, "{}", p.stats.underruns);
            }
        }
    }

    #[test]
    fn stat_headroom_forgets_an_isolated_dip() {
        let on = exp(|e| e.stat_headroom = true);
        // Steady 3 ms -> 3 ms exclusive; one 8 ms delivery gap at 60 s.
        for (e, name) in [(Default::default(), "default"), (on, "stat_headroom")] {
            let mut p = Playout::new();
            p.set_experiments(e);
            p.set_render_period(144);
            let f = [100i16; FRAME_SAMPLES];
            let mut out = [0i16; 144];
            let (mut seq, mut held) = (0u64, 0usize);
            let mut headroom_after = 0;
            for n in 0..(240 * 1000 / 3) {
                let gap = (20_000..20_000 + 8 / 3 + 1).contains(&n);
                held += 3;
                if !gap {
                    for _ in 0..held {
                        p.push(seq, 144, &f);
                        seq += 1;
                    }
                    held = 0;
                }
                p.render(&mut out);
                if n == 21_000 {
                    headroom_after = p.stats.headroom;
                }
            }
            println!(
                "{name}: headroom after the dip {:.1} ms, 3 min later {:.1} ms, underruns {}",
                headroom_after as f64 / 48.0,
                p.stats.headroom as f64 / 48.0,
                p.stats.underruns
            );
            if e.stat_headroom {
                assert!(headroom_after > 0, "the dip must raise the headroom");
                assert_eq!(p.stats.headroom, 0, "and it must be forgotten");
            }
        }
    }

    /// Quietest 3 ms after 60 s of a steady voice with one 12 ms delivery
    /// gap, relative to the voice.
    fn dip_of_a_hole(e: crate::experiments::Experiments) -> (f32, PlayoutStats) {
        let mut p = Playout::new();
        p.set_experiments(e);
        p.set_render_period(144);
        let (mut out, mut played) = ([0i16; 144], Vec::new());
        let (mut seq, mut held) = (0u64, 0);
        for n in 0..25_000 {
            held += 3;
            if !(20_000..20_004).contains(&n) {
                for _ in 0..held {
                    let mut f = [0i16; FRAME_SAMPLES];
                    for (i, s) in f.iter_mut().enumerate() {
                        let t = (seq as usize * FRAME_SAMPLES + i) as f32 / SAMPLE_RATE as f32;
                        // One period = one render, so its level is steady.
                        *s = ((t * 1000.0 / 3.0).fract() * 16_000.0 - 8_000.0) as i16;
                    }
                    p.push(seq, 144, &f);
                    seq += 1;
                }
                held = 0;
            }
            p.render(&mut out);
            if n > 19_000 {
                played.push(crate::gate::rms(&out));
            }
        }
        let usual = played[0];
        let lowest = played.iter().copied().fold(f32::MAX, f32::min);
        (lowest / usual, p.stats)
    }

    #[test]
    fn conceal_pitch_fills_the_hole_and_counts_it() {
        let (plain, a) = dip_of_a_hole(Default::default());
        let (filled, b) = dip_of_a_hole(exp(|e| e.conceal_pitch = true));
        println!("lowest level: silence {plain:.2}, filled {filled:.2}");
        assert!(plain < 0.1 && filled > 0.9);
        // The silence of an underrun refills the buffer; no second helping.
        assert_eq!((a.stalled_frames, b.stalled_frames), (0, 0));
        // Only the sound differs, not the bookkeeping.
        assert_eq!((a.underruns, a.headroom), (b.underruns, b.headroom));
        assert!(b.underruns > 0);
    }

    #[test]
    fn three_hours_with_all_n4_experiments() {
        let all = exp(|e| {
            e.apply_list("lattice_reserve,stat_headroom");
        });
        let r = simulate_exp(200.0, 480, 1.0, 0.0, 480, false, THREE_HOURS, all);
        check("all N4: +200 ppm, 10 ms", &r, 200.0);
        let r = simulate_exp(-200.0, 240, 1.0, 0.0, 128, false, THREE_HOURS, all);
        check("all N4: -200 ppm, 5 ms -> 2.67 ms", &r, -200.0);
        let r = simulate_exp(20.0, 480, 0.5, 0.0, 480, false, THREE_HOURS, all);
        check("all N4: +20 ppm, 10 ms -> 10 ms", &r, 20.0);
        let r = simulate_exp(30.0, 240, 1.0, 0.0, 240, true, THREE_HOURS, all);
        check("all N4: +30 ppm, 5 ms -> 5 ms exclusive", &r, 30.0);
        let r = simulate_exp(40.0, 144, 1.0, 0.0, 144, true, THREE_HOURS, all);
        check("all N4: +40 ppm, 3 ms -> 3 ms exclusive", &r, 40.0);
        let r = simulate_exp(-40.0, 144, 1.0, 0.0, 480, false, THREE_HOURS, all);
        check("all N4: -40 ppm, 3 ms -> 10 ms shared", &r, -40.0);
        // Each experiment on its own, on the user's exclusive direction.
        for key in ["stat_headroom", "lattice_reserve"] {
            let one = exp(|e| {
                e.apply_list(key);
            });
            let r = simulate_exp(-40.0, 144, 1.0, 0.0, 144, true, THREE_HOURS, one);
            check(
                &format!("{key}: -40 ppm, 3 ms -> 3 ms exclusive"),
                &r,
                -40.0,
            );
        }
    }

    /// Without radio gaps: hardly any holes (they are filled, and there is
    /// no fixed reserve for the moments that a sender burst and a render
    /// event swap order), and never a buffer that runs away.
    #[test]
    fn three_hours_with_lean_reserve() {
        let lean = exp(|e| e.lean_reserve = true);
        for (ppm, burst, jitter, render, exclusive) in [
            (200.0, 480, 1.0, 480, false),
            (-200.0, 240, 1.0, 128, false),
            (20.0, 480, 0.5, 480, false),
            (30.0, 240, 1.0, 240, true),
            (40.0, 144, 1.0, 144, true),
            (-40.0, 144, 1.0, 480, false),
            (-40.0, 480, 1.0, 144, true),
        ] {
            let r = simulate_exp(
                ppm,
                burst,
                jitter,
                0.0,
                render,
                exclusive,
                THREE_HOURS,
                lean,
            );
            println!(
                "lean: {ppm} ppm, {burst} -> {render}, exclusive {exclusive}: {:.0} holes/h, \
                 correction {:.1} ppm, avg above target {:.2} ms, trough max {:.1} ms",
                r.underruns_after_warmup as f64 / 3.0,
                r.effective_ppm,
                r.avg_excess_ms,
                r.max_trough_ms_after_warmup
            );
            assert!(r.underruns_after_warmup < 3 * 120, "more than two a minute");
            assert!((r.effective_ppm - ppm).abs() < 10.0);
            assert!(r.avg_excess_ms < 4.0 && r.max_trough_ms_after_warmup < 25.0);
        }
    }

    #[test]
    fn packet_loss_with_all_n4_experiments() {
        let all = exp(|e| {
            e.apply_list("all");
        });
        let r = simulate_exp(100.0, 480, 1.0, 0.001, 480, false, 1800.0, all);
        let lost = 1800.0 * (SAMPLE_RATE as f64 / FRAME_SAMPLES as f64) * 0.001;
        println!(
            "all N4, loss 0.1%: underruns {} concealed {} trough max {:.2} ms",
            r.underruns_after_warmup, r.concealed, r.max_trough_ms_after_warmup
        );
        assert!(((r.underruns_after_warmup + r.concealed) as f64) < 1.4 * lost);
        assert!(r.max_trough_ms_after_warmup < 27.0);
    }
}
