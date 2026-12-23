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
}

/// Right after connecting the buffer still fills: not counted.
const START_UP: Duration = Duration::from_secs(5);

impl Tally {
    /// Call regularly while connected. `glitches`: the engine's running
    /// count (may start again at zero after an audio restart).
    pub fn add(&mut self, step: Duration, delay_ms: f32, glitches: u64) {
        self.time += step;
        let more = self.last.is_some_and(|l| glitches > l);
        self.last = Some(glitches);
        if self.time < START_UP {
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
            t.add(STEP, delay, glitches);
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
            t.add(STEP, 20.0, 0);
        }
        assert_eq!(
            t.line(),
            "45 s, vertraging gem. 20 ms (20-20), geen haperingen"
        );
    }
}
