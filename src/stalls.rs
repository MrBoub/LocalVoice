//! Where does it stutter? Counts the moments at which something that should
//! happen every few milliseconds came late, at the three places that matter:
//! our mic delivering, our headset asking for sound, packets of the other PC
//! arriving. With the counts of both PCs side by side the cause of a dropout
//! is known: mic late there and packets late here means the (wireless) mic,
//! only packets late means the network, headset late means a busy PC.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// Later than this counts. Windows wakes threads up to 1-2 ms late all the
/// time; the buffer covers that.
const LATE: Duration = Duration::from_millis(3);
/// Longer is not a stutter but a restart, standby or lost connection.
const TOO_LONG: Duration = Duration::from_millis(500);

/// The three places, in the order of [`STALL_NAMES`].
#[derive(Debug, Clone, Copy)]
pub enum Place {
    Mic,
    Headset,
    Packets,
}

const STALL_NAMES: [&str; 3] = [
    "microfoon van deze pc",
    "koptelefoon van deze pc",
    "pakketten van de andere pc",
];

/// Written by the audio and network threads, emptied by the control thread.
#[derive(Debug, Default)]
pub struct Counters([(AtomicU32, AtomicU32); 3]);

impl Counters {
    pub fn take(&self) -> Stalls {
        Stalls([0, 1, 2].map(|i| Stall {
            count: self.0[i].0.swap(0, Ordering::Relaxed),
            worst_us: self.0[i].1.swap(0, Ordering::Relaxed),
        }))
    }
}

/// One regular event, kept by the thread that sees it.
#[derive(Debug, Clone, Copy, Default)]
pub struct Ticker {
    last: Option<Duration>,
}

impl Ticker {
    /// It happened at `now`; it should happen every `period`.
    pub fn tick(&mut self, now: Duration, period: Duration, place: Place, to: &Counters) {
        let Some(last) = self.last.replace(now) else {
            return;
        };
        let late = now.saturating_sub(last).saturating_sub(period);
        if late > LATE && late < TOO_LONG {
            let (count, worst) = &to.0[place as usize];
            count.fetch_add(1, Ordering::Relaxed);
            worst.fetch_max(late.as_micros() as u32, Ordering::Relaxed);
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Stall {
    count: u32,
    worst_us: u32,
}

/// Stutters in some stretch of time.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Stalls([Stall; 3]);

impl Stalls {
    pub fn add(&mut self, more: &Stalls) {
        for (a, b) in self.0.iter_mut().zip(&more.0) {
            a.count += b.count;
            a.worst_us = a.worst_us.max(b.worst_us);
        }
    }

    pub fn line(&self) -> String {
        if self.0.iter().all(|s| s.count == 0) {
            return "Niets kwam meer dan 3 ms te laat.".into();
        }
        let parts: Vec<String> = (STALL_NAMES.iter().zip(&self.0))
            .map(|(name, s)| match s.count {
                0 => format!("{name} 0x"),
                n => format!("{name} {n}x (langste {:.0} ms)", s.worst_us as f32 / 1000.0),
            })
            .collect();
        format!("Meer dan 3 ms te laat: {}.", parts.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_only_what_came_late() {
        let c = Counters::default();
        let ms = Duration::from_millis;
        let mut t = Ticker::default();
        // On time, 2 ms late, 12 ms late, burst after it, standby.
        for at in [100, 110, 122, 144, 144, 150, 9000, 9010] {
            t.tick(ms(at), ms(10), Place::Packets, &c);
        }
        let mut sum = c.take();
        assert_eq!(c.take(), Stalls::default(), "emptied");
        assert_eq!(
            sum.line(),
            "Meer dan 3 ms te laat: microfoon van deze pc 0x, koptelefoon van deze pc 0x, \
             pakketten van de andere pc 1x (langste 12 ms)."
        );
        t.tick(ms(9040), ms(10), Place::Packets, &c);
        sum.add(&c.take());
        assert!(sum.line().contains("2x (langste 20 ms)"));
        assert!(Stalls::default().line().starts_with("Niets"));
    }
}
