//! Summary of one conversation: how long, how much delay, how many
//! dropouts. One line in the log and the window, so that after an evening
//! with other settings there is something to compare.

use std::time::Duration;

/// Collects while connected; see [`Tally::line`].
#[derive(Debug, Clone, Default)]
pub struct Tally {
    time: Duration,
    delay_sum: f64,
    readings: u32,
    lowest: f32,
    highest: f32,
    /// Moments with at least one dropout (one hiccup often counts several).
    dropouts: u32,
    last: Option<u64>,
    /// Sums of the reserve now and of what `stat_headroom` would have.
    reserve_sum: f64,
    forecast_sum: f64,
    underruns: Count,
    dry: Count,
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
    /// With experiment `stat_headroom` (see `PlayoutStats`).
    pub forecast_ms: f32,
    pub underruns: u64,
    /// Would-be underruns with that experiment.
    pub forecast_dry: u64,
}

/// Below this a shorter reserve is not worth mentioning.
const WORTH_MS: f64 = 0.5;

/// Right after connecting the buffer still fills: not counted.
const START_UP: Duration = Duration::from_secs(5);

impl Tally {
    /// Call regularly while connected. `glitches`: the engine's running
    /// count (may start again at zero after an audio restart).
    pub fn add(&mut self, step: Duration, delay_ms: f32, glitches: u64, r: Reserve) {
        self.time += step;
        let counts = self.time >= START_UP;
        self.underruns.add(r.underruns, counts);
        self.dry.add(r.forecast_dry, counts);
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
        self.forecast_sum += r.forecast_ms as f64;
    }

    /// What experiment `stat_headroom` would have done in this conversation;
    /// `None` if it would not have mattered (or is on).
    pub fn reserve_line(&self) -> Option<String> {
        let n = self.readings.max(1) as f64;
        let (now, then) = (self.reserve_sum / n, self.forecast_sum / n);
        (now - then >= WORTH_MS).then(|| {
            let mut text = format!(
                "Reserve voor haperingen gem. {now:.1} ms. Met het experiment \"{}\": gem. \
                 {then:.1} ms, dus {:.1} ms sneller, met naar schatting {} tikjes i.p.v. {}",
                crate::experiments::label("stat_headroom"),
                now - then,
                self.dry.total,
                self.underruns.total
            );
            if self.dry.total > self.underruns.total {
                let fill = crate::experiments::label("conceal_pitch");
                text.push_str(&format!(". Zet dan ook \"{fill}\" aan"));
            }
            text
        })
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
                forecast_ms: 2.0,
                underruns: 7 + i / 4000,
                forecast_dry: i / 2000,
            };
            t.add(STEP, 20.0, 0, r);
        }
        let line = t.reserve_line().unwrap();
        assert!(
            line.contains("gem. 6.0 ms") && line.contains("4.0 ms sneller"),
            "{line}"
        );
        assert!(line.contains("2 tikjes i.p.v. 1. Zet dan ook"), "{line}");
        // Hardly any difference: not worth a line.
        let mut t = Tally::default();
        for _ in 0..6000 {
            let r = Reserve {
                now_ms: 1.0,
                forecast_ms: 0.8,
                ..Default::default()
            };
            t.add(STEP, 20.0, 0, r);
        }
        assert_eq!(t.reserve_line(), None);
    }
}
