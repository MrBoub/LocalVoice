//! Summary of one conversation: how long, how much delay, how many
//! dropouts. One line in the log and the window, so that after an evening
//! with other settings there is something to compare.

use std::time::Duration;

use crate::experiments::Experiments;
use crate::playout::Would;
use crate::protocol::SAMPLE_RATE;
use crate::stalls::Stalls;

/// Collects while connected; see [`Tally::line`].
#[derive(Debug, Clone, Default)]
pub struct Tally {
    stalls: Stalls,
    time: Duration,
    delay_sum: f64,
    readings: u32,
    lowest: f32,
    highest: f32,
    /// Moments with at least one dropout (one hiccup often counts several).
    dropouts: u32,
    last: Option<u64>,
    /// Sums of the reserve now, and of what [`FORECASTS`] would have.
    reserve_sum: f64,
    forecast_sum: [f64; 2],
    underruns: Count,
    dry: [Count; 2],
}

/// Increases of a running count that may start again at zero.
#[derive(Debug, Clone, Default)]
struct Count {
    last: Option<u64>,
    total: u64,
}

impl Count {
    fn add(&mut self, now: u64, counts: bool) {
        if let (Some(last), true) = (self.last, counts) {
            self.total += now.saturating_sub(last);
        }
        self.last = Some(now);
    }
}

/// Reserve in the receive buffer, from the engine's statistics.
#[derive(Debug, Clone, Copy, Default)]
pub struct Reserve {
    pub now_ms: f32,
    pub underruns: u64,
    /// With the experiments of [`FORECASTS`] (see `PlayoutStats`).
    pub forecast: [Would; 2],
}

/// The experiments of `PlayoutStats::forecast`.
const FORECASTS: [&str; 2] = ["stat_headroom", "lean_reserve"];

/// Below this a shorter reserve is not worth mentioning.
const WORTH_MS: f64 = 0.5;

/// Advice needs a clear gain, measured for a while.
const ADVICE_MS: f64 = 1.5;
const ADVICE_AFTER: Duration = Duration::from_secs(120);

/// Right after connecting the buffer still fills: not counted.
const START_UP: Duration = Duration::from_secs(5);

impl Tally {
    /// Call regularly while connected. `glitches`: the engine's running
    /// count (may start again at zero after an audio restart).
    pub fn add(&mut self, step: Duration, delay_ms: f32, glitches: u64, r: Reserve) {
        self.time += step;
        let counts = self.time >= START_UP;
        self.underruns.add(r.underruns, counts);
        for (dry, w) in self.dry.iter_mut().zip(&r.forecast) {
            dry.add(w.dry, counts);
        }
        let more = self.last.is_some_and(|l| glitches > l);
        self.last = Some(glitches);
        if !counts {
            return;
        }
        self.dropouts += more as u32;
        if self.readings == 0 {
            (self.lowest, self.highest) = (delay_ms, delay_ms);
        }
        self.lowest = self.lowest.min(delay_ms);
        self.highest = self.highest.max(delay_ms);
        self.delay_sum += delay_ms as f64;
        self.readings += 1;
        self.reserve_sum += r.now_ms as f64;
        for (sum, w) in self.forecast_sum.iter_mut().zip(&r.forecast) {
            *sum += w.headroom as f64 * 1000.0 / SAMPLE_RATE as f64;
        }
    }

    /// What came late since the previous call. Not while still starting up.
    pub fn add_stalls(&mut self, more: &Stalls) {
        if self.time >= START_UP {
            self.stalls.add(more);
        }
    }

    /// Where it stuttered, see [`crate::stalls`].
    pub fn stalls_line(&self) -> String {
        self.stalls.line()
    }

    /// Average reserve now, and how much less each of [`FORECASTS`] needs.
    fn gains(&self) -> (f64, [f64; 2]) {
        let n = self.readings.max(1) as f64;
        let now = self.reserve_sum / n;
        (now, self.forecast_sum.map(|s| now - s / n))
    }

    /// The experiment that this conversation would have gained most from
    /// (key, ms), if it is worth a button.
    pub fn advice(&self, on: &Experiments) -> Option<(&'static str, f64)> {
        if on.stat_headroom || on.lean_reserve || self.time < ADVICE_AFTER {
            return None;
        }
        let gain = self.gains().1;
        let best = usize::from(gain[1] > gain[0]);
        (gain[best] >= ADVICE_MS).then_some((FORECASTS[best], gain[best]))
    }

    /// What a shorter reserve ([`FORECASTS`]) would have done in this
    /// conversation; `None` if it would not have mattered. `on`: the
    /// experiments used, because with one of these on there is no forecast.
    pub fn reserve_line(&self, on: &Experiments) -> Option<String> {
        if on.stat_headroom || on.lean_reserve {
            return None;
        }
        let (now, gain) = self.gains();
        if gain.iter().all(|g| *g < WORTH_MS) {
            return None;
        }
        let mut text = format!(
            "Reserve voor haperingen gem. {now:.1} ms, {} tikjes. Geschat met een experiment:",
            self.underruns.total
        );
        for ((key, gain), (dry, what)) in FORECASTS
            .iter()
            .zip(gain)
            .zip(self.dry.iter().zip(["tikjes", "opgevulde gaatjes"]))
        {
            text.push_str(&format!(
                " \"{}\" {:.1} ms sneller, {} {what}.",
                crate::experiments::label(key),
                gain.max(0.0),
                dry.total
            ));
        }
        Some(text)
    }

    /// Nothing worth telling yet.
    pub fn is_short(&self) -> bool {
        self.time < Duration::from_secs(30) || self.readings == 0
    }

    /// "1 u 12 min, vertraging gem. 21 ms (19-34), 3 haperingen (2,5 per uur)"
    pub fn line(&self) -> String {
        let s = self.time.as_secs();
        let time = match (s / 3600, s / 60 % 60) {
            (0, 0) => format!("{s} s"),
            (0, m) => format!("{m} min"),
            (h, m) => format!("{h} u {m} min"),
        };
        let dropouts = match self.dropouts {
            0 => "geen haperingen".to_string(),
            n => {
                let word = if n == 1 { "hapering" } else { "haperingen" };
                if s < 600 {
                    format!("{n} {word}")
                } else {
                    let per_hour = n as f32 * 3600.0 / s as f32;
                    format!("{n} {word} ({per_hour:.1} per uur)").replace('.', ",")
                }
            }
        };
        format!(
            "{time}, vertraging gem. {:.0} ms ({:.0}-{:.0}), {dropouts}",
            self.delay_sum / self.readings.max(1) as f64,
            self.lowest,
            self.highest
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEP: Duration = Duration::from_millis(100);

    #[test]
    fn an_evening() {
        let mut t = Tally::default();
        let mut glitches = 7; // from before this conversation
        for i in 0..72 * 600 {
            if i == 10 {
                glitches += 5; // while starting: not counted
            }
            if i == 10_000 || i == 30_000 {
                glitches += 3; // one hiccup, three frames
            }
            if i == 20_000 {
                glitches = 0; // audio restarted
            }
            let delay = if i < 30 { 80.0 } else { 20.0 + (i % 3) as f32 };
            t.add(STEP, delay, glitches, Reserve::default());
        }
        assert!(!t.is_short());
        assert_eq!(
            t.line(),
            "1 u 12 min, vertraging gem. 21 ms (20-22), 2 haperingen (1,7 per uur)"
        );
    }

    #[test]
    fn short_and_clean() {
        let mut t = Tally::default();
        assert!(t.is_short());
        for _ in 0..450 {
            t.add(STEP, 20.0, 0, Reserve::default());
        }
        assert_eq!(
            t.line(),
            "45 s, vertraging gem. 20 ms (20-20), geen haperingen"
        );
    }

    #[test]
    fn tells_what_a_shorter_reserve_would_do() {
        let mut t = Tally::default();
        for i in 0..6000u64 {
            let r = Reserve {
                now_ms: 6.0,
                underruns: 7 + i / 4000,
                forecast: [
                    Would {
                        headroom: 96, // 2 ms
                        dry: i / 2000,
                    },
                    Would {
                        headroom: 24,
                        dry: i / 500,
                    },
                ],
            };
            t.add(STEP, 20.0, 0, r);
            // Not before there is something to go on.
            assert_eq!(t.advice(&Experiments::default()).is_some(), i >= 1199);
        }
        let off = Experiments::default();
        let line = t.reserve_line(&off).unwrap();
        assert!(line.contains("gem. 6.0 ms, 1 tikjes"), "{line}");
        assert!(line.contains("4.0 ms sneller, 2 tikjes"), "{line}");
        assert!(line.contains("5.5 ms sneller, 11 opgevulde"), "{line}");
        let on = Experiments {
            lean_reserve: true,
            ..off
        };
        assert_eq!(t.reserve_line(&on), None);
        let (key, ms) = t.advice(&off).unwrap();
        assert_eq!((key, ms.round()), ("lean_reserve", 6.0));
        assert_eq!(t.advice(&on), None);
        // Hardly any reserve: not worth a line.
        let mut t = Tally::default();
        for _ in 0..6000 {
            let r = Reserve {
                now_ms: 0.4,
                ..Default::default()
            };
            t.add(STEP, 20.0, 0, r);
        }
        assert_eq!(t.reserve_line(&off), None);
        assert_eq!(t.advice(&off), None);
    }
}
