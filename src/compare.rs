//! "Automatisch vergelijken": tries the experiments that can lower the delay
//! on this PC one after the other and measures the real round trip each time.
//!
//! ```text
//!  this PC (tester)                          other PC (helper)
//!  switch experiment, let the buffer settle
//!  MeasureAsk{id} ─────────────────────────► allowed? then it measures *us*
//!       ◄── MeasureStart ... chirps ... MeasureStop ──   (see `measure`)
//!       ◄──────────────────────────────────  MeasureResult{id, ...}
//!  next experiment; at the end: back to how it was, show the table
//! ```
//!
//! The *other* PC has to measure: its chirps go through our playback, our
//! headset, our microphone and back, and that is the part our experiments
//! change. Experiments are only ever switched on the PC where the test was
//! started, and never saved: the user decides afterwards.
//!
//! The first configuration (everything off) is measured again at the end.
//! The difference between those two is how repeatable the measurement is;
//! only a gain larger than that counts.

use std::time::{Duration, Instant};

use crate::engine::Engine;
use crate::experiments::Experiments;
use crate::link::LinkStatus;
use crate::measure::{Initiator, Progress};
use crate::remote::{self, RemoteMsg};
use crate::roundtrip;

/// Least time for the buffers and the clock correction to settle after a
/// switch. Measuring starts once the delay on both PCs also stands still
/// ([`STEADY_MS`]), or after three times this.
pub const SETTLE: Duration = Duration::from_secs(10);
/// "Stands still": moved less than this over the last [`STEADY_FOR`].
const STEADY_MS: f32 = 1.5;
const STEADY_FOR: Duration = Duration::from_secs(4);
/// Glitches right after a switch belong to the restart, not to the setting.
const GRACE: Duration = Duration::from_secs(4);
/// The helper needs about 6 s; longer means that something is wrong.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(14);
/// Attempts per configuration (a bump against the headset spoils one); the
/// one with the least spread counts.
const ATTEMPTS: u32 = 2;
/// Good enough at once: the chirps of one measurement agree this well (ms).
const GOOD_SPREAD_MS: f64 = 2.0;
/// Beyond this a measurement says nothing (ms).
const MAX_SPREAD_MS: f64 = 8.0;
/// Gains below this are not worth a setting, however repeatable (ms).
const MIN_GAIN_MS: f64 = 1.0;
/// Bases that differ more than this make the whole run inconclusive (ms).
const UNSTEADY_MS: f64 = 4.0;

/// What this PC looks like, to pick the experiments that can do anything.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Setup {
    pub render_exclusive: bool,
    /// Device periods in samples: our headset, the other PC's microphone.
    pub render_period: usize,
    pub remote_period: usize,
}

/// One configuration to try.
#[derive(Debug, Clone, PartialEq)]
pub struct Variant {
    pub label: &'static str,
    pub experiments: Experiments,
}

fn gcd(a: usize, b: usize) -> usize {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

/// The configurations worth trying: everything off, the candidates, and
/// everything off again. Empty if nothing can help on this PC.
pub fn variants(s: &Setup) -> Vec<Variant> {
    let off = Experiments::default();
    let mut list = Vec::new();
    // Below 5 ms there is nothing to gain by writing late.
    let late = !s.render_exclusive && s.render_period >= 240;
    let lattice = gcd(s.remote_period, s.render_period) < s.remote_period.min(s.render_period);
    if late {
        list.push(Variant {
            label: "Later afleveren",
            experiments: Experiments {
                nova_shared_late_write: true,
                ..off
            },
        });
    }
    if lattice {
        list.push(Variant {
            label: if late {
                "Later afleveren + kleinere reserve"
            } else {
                "Kleinere reserve"
            },
            experiments: Experiments {
                nova_shared_late_write: late,
                lattice_reserve: true,
                ..off
            },
        });
    }
    if !s.render_exclusive {
        list.push(Variant {
            label: "Zonder Windows-effecten",
            experiments: Experiments {
                nova_shared_raw: true,
                ..off
            },
        });
    }
    if !list.is_empty() {
        let base = |label| Variant {
            label,
            experiments: off,
        };
        list.insert(0, base("Alles uit"));
        list.push(base("Alles uit (controle)"));
    }
    list
}

/// The helper's answer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Measured {
    pub ms: Option<f64>,
    pub spread_ms: f64,
    /// Enough chirps clearly recognised. (How much they differ is `spread_ms`:
    /// the buffer control may still be moving the delay a little.)
    pub reliable: bool,
    /// The other PC does not allow it, or is busy.
    pub declined: bool,
}

impl Measured {
    const NONE: Measured = Measured {
        ms: None,
        spread_ms: 0.0,
        reliable: false,
        declined: false,
    };

    fn usable(&self) -> bool {
        self.ms.is_some() && self.reliable && self.spread_ms <= MAX_SPREAD_MS
    }
}

/// One line of the result.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub variant: Variant,
    /// Median round trip; `None` = could not be measured reliably.
    pub ms: Option<f64>,
    pub spread_ms: f64,
    /// Dropouts while this configuration ran.
    pub glitches: u64,
}

/// Result of a whole comparison.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub rows: Vec<Row>,
    /// Mean of the measurements with everything off.
    pub base_ms: Option<f64>,
    /// Difference between those: how repeatable the measurement is.
    pub repeat_ms: Option<f64>,
    /// Index of the configuration that is clearly faster, if any.
    pub best: Option<usize>,
}

impl Outcome {
    /// Example values for the UI demo.
    pub fn demo() -> Self {
        let setup = Setup {
            render_exclusive: false,
            render_period: 480,
            remote_period: 144,
        };
        let ms = [82.4, 75.1, 73.0, 81.9, 82.9];
        let rows = variants(&setup).into_iter().zip(ms);
        Outcome::new(
            rows.map(|(variant, ms)| Row {
                variant,
                ms: Some(ms),
                spread_ms: 0.8,
                glitches: 0,
            })
            .collect(),
        )
    }

    fn new(rows: Vec<Row>) -> Self {
        let off = Experiments::default();
        let bases: Vec<&Row> = rows
            .iter()
            .filter(|r| r.variant.experiments == off)
            .collect();
        let ms: Vec<f64> = bases.iter().filter_map(|r| r.ms).collect();
        let base_ms = (!ms.is_empty()).then(|| ms.iter().sum::<f64>() / ms.len() as f64);
        let repeat_ms = (ms.len() == 2).then(|| (ms[0] - ms[1]).abs());
        let base_spread = bases.iter().map(|r| r.spread_ms).fold(0.0, f64::max);
        let base_glitches = bases.iter().map(|r| r.glitches).max().unwrap_or(0);
        // Faster than the *best* run with everything off, by more than those
        // runs differ. (One dropout right after a restart makes the buffer
        // larger for minutes, so a single comparison is partly luck.)
        // Without a second base there is no way to tell gain from luck.
        let fastest_base = ms.iter().copied().fold(f64::MAX, f64::min);
        let best = repeat_ms.and_then(|repeat| {
            rows.iter()
                .enumerate()
                .filter(|(_, r)| r.variant.experiments != off && r.glitches <= base_glitches + 1)
                .filter_map(|(i, r)| {
                    // The delay moved during a measurement: its median is
                    // that much less certain.
                    let doubt = r.spread_ms.max(base_spread) / 2.0;
                    let ms = r.ms?;
                    let gain = fastest_base - ms;
                    (gain > repeat.max(doubt).max(MIN_GAIN_MS)).then_some((i, ms))
                })
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(i, _)| i)
        });
        Outcome {
            rows,
            base_ms,
            repeat_ms,
            best,
        }
    }

    /// Change against everything off, in ms (negative = faster).
    pub fn change_ms(&self, row: &Row) -> Option<f64> {
        Some(row.ms? - self.base_ms?)
    }

    /// Dutch conclusion under the table.
    pub fn conclusion(&self) -> String {
        match (self.best, self.repeat_ms) {
            (Some(i), _) => {
                let r = &self.rows[i];
                format!(
                    "Snelste: {} (ongeveer {:.1} ms minder). Er is maar kort geluisterd: zet het aan en \
                     let een avond op tikjes.",
                    r.variant.label,
                    -self.change_ms(r).unwrap_or(0.0)
                )
            }
            (None, Some(repeat)) if repeat > UNSTEADY_MS => format!(
                "Geen conclusie: met alles uit scheelden twee metingen al {repeat:.1} ms. Laat \
                 alles uit, of probeer het nog eens als er verder niets draait."
            ),
            (None, Some(repeat)) => format!(
                "Geen instelling is duidelijk sneller (dezelfde instelling twee keer meten \
                 scheelt al {repeat:.1} ms). Laat alles uit."
            ),
            (None, None) => "Te weinig goede metingen voor een conclusie. Houd de microfoon de \
                             hele tijd stil tegen de oorschelp en probeer het opnieuw."
                .into(),
        }
    }

    /// Plain text for the log and "Statistieken kopiëren".
    pub fn report(&self) -> String {
        let mut out = String::from("Automatisch vergelijken (rondetijd):\n");
        for r in &self.rows {
            let ms = match (r.ms, self.change_ms(r)) {
                (Some(ms), Some(d)) => format!(
                    "{ms:.1} ms ({d:+.1}, spreiding {:.1}, haperingen {})",
                    r.spread_ms, r.glitches
                ),
                _ => "niet betrouwbaar gemeten".into(),
            };
            out.push_str(&format!("- {}: {ms}\n", r.variant.label));
        }
        out.push_str(&self.conclusion());
        out
    }
}

/// What the caller has to do now.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Nothing,
    /// Switch to these experiments and restart the audio.
    Apply(Experiments),
    /// Send `MeasureAsk` with this id.
    Ask(u32),
    /// Over. Put [`Comparison::original`] back.
    Finished(Outcome),
    /// Over (Dutch reason). Put [`Comparison::original`] back.
    Failed(String),
}

/// What the engine reports, for [`Comparison::poll`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Health {
    pub connected: bool,
    /// Total dropouts counted so far.
    pub glitches: u64,
    /// Current delay estimate of both directions (this PC's and the other
    /// PC's own number).
    pub delays_ms: [f32; 2],
}

/// Remembers how much the delay moved lately.
#[derive(Debug, Default)]
struct Steady {
    seen: std::collections::VecDeque<(Instant, [f32; 2])>,
}

impl Steady {
    /// Adds a reading; true once [`STEADY_FOR`] went by without movement.
    fn add(&mut self, now: Instant, delays: [f32; 2]) -> bool {
        self.seen.push_back((now, delays));
        let age = |t: Instant| now.saturating_duration_since(t);
        // Keep one reading older than the period: that proves its length.
        while self.seen.get(1).is_some_and(|(t, _)| age(*t) >= STEADY_FOR) {
            self.seen.pop_front();
        }
        let long_enough = self
            .seen
            .front()
            .is_some_and(|(t, _)| age(*t) >= STEADY_FOR);
        long_enough
            && (0..2).all(|k| {
                let v = self.seen.iter().map(|(_, d)| d[k]);
                v.clone().fold(f32::MIN, f32::max) - v.fold(f32::MAX, f32::min) <= STEADY_MS
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    Switch,
    Settle { since: Instant },
    Asked { since: Instant },
    Over,
}

/// The tester's side: a state machine without I/O.
#[derive(Debug)]
pub struct Comparison {
    /// To restore at the end.
    pub original: Experiments,
    plan: Vec<Variant>,
    rows: Vec<Row>,
    phase: Phase,
    settle: Duration,
    /// Id of the last question; answers to older ones are ignored.
    ask_id: u32,
    attempt: u32,
    /// Glitch counter after the grace time of this configuration.
    glitches_from: Option<u64>,
    answer: Option<Measured>,
    /// Best attempt so far of this configuration.
    kept: Option<Measured>,
    steady: Steady,
}

/// For the window.
#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub step: usize,
    pub steps: usize,
    pub label: &'static str,
    pub measuring: bool,
    /// Rough time left, all steps.
    pub seconds_left: u32,
}

impl Comparison {
    /// `first_id` starts the question numbers (use something that differs
    /// between runs). `None` if no experiment can help on this PC.
    pub fn new(
        original: Experiments,
        setup: &Setup,
        settle: Duration,
        first_id: u32,
    ) -> Option<Self> {
        let plan = variants(setup);
        (!plan.is_empty()).then(|| Comparison {
            original,
            plan,
            rows: Vec::new(),
            phase: Phase::Switch,
            settle,
            ask_id: first_id,
            attempt: 0,
            glitches_from: None,
            answer: None,
            kept: None,
            steady: Steady::default(),
        })
    }

    pub fn status(&self, now: Instant) -> Status {
        const MEASURE_S: f32 = 7.0;
        let i = self.rows.len().min(self.plan.len() - 1);
        let settle = self.settle.as_secs_f32();
        let this = match self.phase {
            Phase::Settle { since } => {
                // Longer than planned if the delay does not stand still yet.
                let settled = now.saturating_duration_since(since).as_secs_f32();
                (settle - settled).max(1.0) + MEASURE_S
            }
            Phase::Asked { since } => {
                MEASURE_S - now.saturating_duration_since(since).as_secs_f32()
            }
            _ => settle + MEASURE_S,
        };
        let later = (self.plan.len() - 1 - i) as f32 * (settle + MEASURE_S);
        Status {
            step: i + 1,
            steps: self.plan.len(),
            label: self.plan[i].label,
            measuring: matches!(self.phase, Phase::Asked { .. }),
            seconds_left: (this.max(0.0) + later).ceil() as u32,
        }
    }

    /// The helper's answer to question `id`.
    pub fn on_result(&mut self, id: u32, m: Measured) {
        if id == self.ask_id && matches!(self.phase, Phase::Asked { .. }) {
            self.answer = Some(m);
        }
    }

    fn over(&mut self, a: Action) -> Action {
        self.phase = Phase::Over;
        a
    }

    fn ask(&mut self, now: Instant) -> Action {
        self.attempt += 1;
        self.ask_id = self.ask_id.wrapping_add(1);
        self.answer = None;
        self.phase = Phase::Asked { since: now };
        Action::Ask(self.ask_id)
    }

    /// Call about ten times per second.
    pub fn poll(&mut self, now: Instant, h: Health) -> Action {
        let glitches = h.glitches;
        if self.phase == Phase::Over {
            return Action::Nothing;
        }
        if !h.connected {
            return self.over(Action::Failed("Verbinding verbroken".into()));
        }
        match self.phase {
            Phase::Over => Action::Nothing,
            Phase::Switch => {
                self.attempt = 0;
                self.glitches_from = None;
                self.kept = None;
                self.steady = Steady::default();
                self.phase = Phase::Settle { since: now };
                Action::Apply(self.plan[self.rows.len()].experiments)
            }
            Phase::Settle { since } => {
                let t = now.saturating_duration_since(since);
                if self.glitches_from.is_none() && t >= GRACE.min(self.settle) {
                    self.glitches_from = Some(glitches);
                }
                let steady = self.steady.add(now, h.delays_ms);
                if t < self.settle || (!steady && t < self.settle * 3) {
                    return Action::Nothing;
                }
                self.ask(now)
            }
            Phase::Asked { since } => {
                let m = match self.answer.take() {
                    Some(m) => m,
                    None if now.saturating_duration_since(since) < ANSWER_TIMEOUT => {
                        return Action::Nothing
                    }
                    None if self.rows.is_empty() && self.attempt >= ATTEMPTS => {
                        return self.over(Action::Failed(
                            "Geen antwoord van de andere pc (werk beide pc's bij naar dezelfde \
                             versie)"
                                .into(),
                        ))
                    }
                    None => Measured::NONE,
                };
                if m.declined {
                    return self.over(Action::Failed(crate::measure::DECLINED.into()));
                }
                let better = self.kept.is_none_or(|k| m.spread_ms < k.spread_ms);
                if m.usable() && better {
                    self.kept = Some(m);
                }
                let good = m.usable() && m.spread_ms <= GOOD_SPREAD_MS;
                if !good && self.attempt < ATTEMPTS {
                    return self.ask(now);
                }
                let m = self.kept.unwrap_or(Measured::NONE);
                let from = self.glitches_from.unwrap_or(glitches);
                self.rows.push(Row {
                    variant: self.plan[self.rows.len()].clone(),
                    ms: m.ms,
                    spread_ms: m.spread_ms,
                    glitches: glitches.saturating_sub(from),
                });
                if self.rows.len() == self.plan.len() {
                    let rows = std::mem::take(&mut self.rows);
                    return self.over(Action::Finished(Outcome::new(rows)));
                }
                self.phase = Phase::Switch;
                Action::Nothing
            }
        }
    }
}

/// The other PC's side: measures on request and sends the result back.
#[derive(Debug)]
pub struct Helper {
    ask_id: u32,
    pub initiator: Initiator,
}

fn send(engine: &Engine, msg: &RemoteMsg) {
    if let Some(body) = remote::encode(msg) {
        engine.send_control(body);
    }
}

fn answer(engine: &Engine, id: u32, m: Measured) {
    send(
        engine,
        &RemoteMsg::MeasureResult {
            id,
            ms: m.ms.map(|v| v as f32),
            spread_ms: m.spread_ms as f32,
            reliable: m.reliable,
            declined: m.declined,
        },
    );
}

impl Helper {
    /// Handles `MeasureAsk{id}`. `allowed`: the "Op afstand" box is ticked
    /// and nothing else is being measured. Our microphone carries chirps
    /// instead of our voice for about 5 s.
    pub fn start(engine: &Engine, allowed: bool, id: u32) -> Option<Helper> {
        if !allowed || engine.state().link != LinkStatus::Connected {
            let declined = Measured {
                declined: true,
                ..Measured::NONE
            };
            answer(engine, id, declined);
            return None;
        }
        Some(Helper {
            ask_id: id,
            initiator: Initiator::start(engine, id),
        })
    }

    /// Returns false when done (the result has been sent).
    pub fn poll(&mut self, engine: &Engine) -> bool {
        let m = match self.initiator.poll(engine) {
            Progress::Waiting | Progress::Running(_) => return true,
            Progress::Finished(r) => Measured {
                ms: r.median_ms,
                spread_ms: r.spread_ms,
                reliable: r.found >= roundtrip::MIN_FOUND && r.ncc >= roundtrip::WEAK_NCC,
                declined: false,
            },
            Progress::Failed(_) => Measured::NONE,
        };
        answer(engine, self.ask_id, m);
        false
    }
}

/// Sends the tester's question.
pub fn send_ask(engine: &Engine, id: u32) {
    send(engine, &RemoteMsg::MeasureAsk { id });
}

#[cfg(test)]
mod tests {
    use super::*;

    const PC2: Setup = Setup {
        render_exclusive: false,
        render_period: 480,
        remote_period: 144,
    };

    fn good(ms: f64) -> Measured {
        Measured {
            ms: Some(ms),
            spread_ms: 0.3,
            reliable: true,
            declined: false,
        }
    }

    const BAD: Measured = Measured {
        ms: Some(400.0),
        spread_ms: 90.0,
        reliable: true,
        declined: false,
    };

    fn health(glitches: u64) -> Health {
        Health {
            connected: true,
            glitches,
            delays_ms: [20.0, 15.0],
        }
    }

    /// Runs a comparison; `answers(experiments, nth question)` is the other
    /// PC. Returns the final action, what was applied, and the time taken.
    fn play(
        setup: Setup,
        mut answers: impl FnMut(Experiments, u32) -> Option<Measured>,
        glitch: impl Fn(Experiments) -> bool,
    ) -> (Action, Vec<Experiments>, f32) {
        let t0 = Instant::now();
        let mut c = Comparison::new(Experiments::default(), &setup, SETTLE, 100).unwrap();
        let (mut applied, mut asked, mut glitches) = (Vec::new(), 0, 0);
        let mut pending: Option<(u32, Measured, u64)> = None;
        for tick in 0..10_000u64 {
            let now = t0 + Duration::from_millis(tick * 100);
            if applied.last().is_some_and(|e| glitch(*e)) && tick % 20 == 0 {
                glitches += 1;
            }
            if let Some((id, m, _)) = pending.filter(|p| tick >= p.2) {
                c.on_result(id, m);
                pending = None;
            }
            match c.poll(now, health(glitches)) {
                Action::Nothing => {}
                Action::Apply(e) => applied.push(e),
                Action::Ask(id) => {
                    asked += 1;
                    pending = answers(*applied.last().unwrap(), asked).map(|m| (id, m, tick + 60));
                }
                end => return (end, applied, tick as f32 / 10.0),
            }
        }
        panic!("never ended");
    }

    #[test]
    fn only_tries_what_can_help() {
        let labels = |s: Setup| variants(&s).iter().map(|v| v.label).collect::<Vec<_>>();
        assert_eq!(
            labels(PC2),
            [
                "Alles uit",
                "Later afleveren",
                "Later afleveren + kleinere reserve",
                "Zonder Windows-effecten",
                "Alles uit (controle)"
            ]
        );
        // Exclusive at 3 ms, both the same: nothing to try.
        let excl = Setup {
            render_exclusive: true,
            render_period: 144,
            remote_period: 144,
        };
        assert!(variants(&excl).is_empty());
        assert!(
            Comparison::new(Experiments::default(), &excl, SETTLE, 1).is_none(),
            "nothing to compare"
        );
    }

    #[test]
    fn finds_the_faster_setting() {
        let (end, applied, secs) = play(
            PC2,
            |e, _| {
                let mut ms = 90.0;
                if e.nova_shared_late_write {
                    ms -= 7.0;
                }
                if e.lattice_reserve {
                    ms -= 2.0;
                }
                Some(good(ms))
            },
            |_| false,
        );
        let Action::Finished(o) = end else {
            panic!("{end:?}")
        };
        assert_eq!(o.rows.len(), 5);
        assert_eq!(o.best, Some(2));
        assert_eq!(o.change_ms(&o.rows[2]), Some(-9.0));
        assert_eq!(applied.len(), 5);
        assert!(secs < 95.0, "took {secs} s");
        println!("{}", o.report());
    }

    #[test]
    fn a_gain_within_the_repeatability_does_not_count() {
        // The base itself drifts by 3 ms during the test.
        let (end, ..) = play(
            PC2,
            |e, n| {
                Some(good(match (e == Experiments::default(), n) {
                    (true, 1) => 90.0,
                    (true, _) => 87.0,
                    _ => 86.5,
                }))
            },
            |_| false,
        );
        let Action::Finished(o) = end else {
            panic!("{end:?}")
        };
        assert_eq!(o.repeat_ms, Some(3.0));
        assert_eq!(o.best, None);
        assert!(o.conclusion().contains("3.0 ms"));
    }

    #[test]
    fn unsteady_bases_give_no_winner() {
        // Seen in the simulation: 52.1 / 38.6 / 43.9 ms.
        let setup = Setup {
            render_exclusive: true,
            ..PC2
        };
        let mut ms = [52.1, 38.6, 43.9].into_iter();
        let (end, ..) = play(setup, |_, _| ms.next().map(good), |_| false);
        let Action::Finished(o) = end else {
            panic!("{end:?}")
        };
        assert_eq!(o.best, None);
        assert!(o.conclusion().contains("Geen conclusie"));
    }

    #[test]
    fn a_setting_that_crackles_is_not_the_best() {
        let (end, ..) = play(
            PC2,
            |e, _| Some(good(if e.nova_shared_late_write { 80.0 } else { 90.0 })),
            |e| e.nova_shared_late_write && !e.lattice_reserve,
        );
        let Action::Finished(o) = end else {
            panic!("{end:?}")
        };
        assert!(o.rows[1].glitches > 3);
        assert_eq!(o.best, Some(2));
    }

    #[test]
    fn retries_once_and_survives_a_bad_measurement() {
        let mut first = true;
        let (end, ..) = play(
            PC2,
            |e, _| {
                if e.nova_shared_raw {
                    return Some(BAD); // never works
                }
                if std::mem::take(&mut first) {
                    return Some(BAD); // works the second time
                }
                Some(good(90.0))
            },
            |_| false,
        );
        let Action::Finished(o) = end else {
            panic!("{end:?}")
        };
        assert_eq!(o.rows[0].ms, Some(90.0));
        assert_eq!(o.rows[3].ms, None);
        assert_eq!(o.best, None);
        assert!(o.report().contains("niet betrouwbaar gemeten"));
    }

    #[test]
    fn stops_when_refused_or_not_understood() {
        let refused = Measured {
            declined: true,
            ..BAD
        };
        let (end, applied, _) = play(PC2, |_, _| Some(refused), |_| false);
        assert_eq!(end, Action::Failed(crate::measure::DECLINED.into()));
        assert_eq!(applied.len(), 1);
        // An older version on the other PC never answers.
        let (end, _, secs) = play(PC2, |_, _| None, |_| false);
        assert!(matches!(end, Action::Failed(why) if why.contains("Geen antwoord")));
        assert!(secs < 50.0, "{secs}");
    }

    #[test]
    fn link_loss_ends_it_and_late_answers_are_ignored() {
        let t0 = Instant::now();
        let mut c = Comparison::new(Experiments::default(), &PC2, SETTLE, 5).unwrap();
        assert!(matches!(c.poll(t0, health(0)), Action::Apply(_)));
        let later = t0 + SETTLE * 3;
        let gone = Health {
            connected: false,
            ..health(0)
        };
        assert_eq!(c.poll(later, health(0)), Action::Ask(6));
        c.on_result(5, good(1.0)); // an older question
        assert_eq!(c.poll(later, health(0)), Action::Nothing);
        assert!(c.status(later).measuring);
        assert!(matches!(c.poll(later, gone), Action::Failed(_)));
        assert_eq!(c.poll(later, gone), Action::Nothing);
    }

    #[test]
    fn waits_until_the_delay_stands_still() {
        let t0 = Instant::now();
        let mut c = Comparison::new(Experiments::default(), &PC2, SETTLE, 5).unwrap();
        // The other PC's buffer shrinks 1 ms per second for the first 14 s.
        let asked_at = (0..400)
            .map(|i| i as f32 / 10.0)
            .find(|t| {
                let h = Health {
                    delays_ms: [20.0, 30.0 - t.min(14.0)],
                    ..health(0)
                };
                matches!(c.poll(t0 + Duration::from_secs_f32(*t), h), Action::Ask(_))
            })
            .unwrap();
        assert!((16.0..18.5).contains(&asked_at), "{asked_at}");
    }

    #[test]
    fn keeps_the_steadiest_attempt() {
        let m = |ms, spread_ms| Measured {
            spread_ms,
            ..good(ms)
        };
        let (end, ..) = play(
            PC2,
            |_, n| {
                Some(if n % 2 == 1 {
                    m(90.0, 3.0)
                } else {
                    m(95.0, 5.0)
                })
            },
            |_| false,
        );
        let Action::Finished(o) = end else {
            panic!("{end:?}")
        };
        assert!(o.rows.iter().all(|r| r.ms == Some(90.0)));
    }
}
