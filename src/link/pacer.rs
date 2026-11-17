//! A tiny periodic timer driven by an injected clock.

use std::time::Duration;

/// Fires at most once per `interval` on a fixed grid, driven by the caller's
/// clock (a `Duration` since some start point).
///
/// * A new (or [`fire_now`](Pacer::fire_now)-ed) pacer is due immediately.
/// * After firing it stays on its grid (`t, t+1s, t+2s, …`) even if `poll`
///   is called a little late, so the average rate stays exact.
/// * If the caller was away for longer than one interval (e.g. the PC was
///   asleep) it does **not** fire a burst of catch-up ticks; it simply
///   starts a new grid at `now`.
#[derive(Debug, Clone)]
pub struct Pacer {
    interval: Duration,
    /// When the next tick is due; `None` = due right away.
    next: Option<Duration>,
}

impl Pacer {
    /// A pacer that is due on the first [`poll`](Pacer::poll).
    pub fn new(interval: Duration) -> Self {
        assert!(!interval.is_zero(), "pacer interval must be > 0");
        Pacer {
            interval,
            next: None,
        }
    }

    /// Returns `true` (once) when a tick is due at `now`, and schedules the
    /// next one.
    pub fn poll(&mut self, now: Duration) -> bool {
        match self.next {
            Some(next) if now < next => false,
            Some(next) if now < next + self.interval => {
                self.next = Some(next + self.interval);
                true
            }
            _ => {
                self.next = Some(now + self.interval);
                true
            }
        }
    }

    /// Makes the pacer due at the next `poll`, whatever its schedule.
    pub fn fire_now(&mut self) {
        self.next = None;
    }

    /// When the next tick is due (`Duration::ZERO` = right away).
    pub fn next_due(&self) -> Duration {
        self.next.unwrap_or(Duration::ZERO)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    #[test]
    fn fires_immediately_then_on_grid() {
        let mut p = Pacer::new(ms(1000));
        assert_eq!(p.next_due(), ms(0));
        assert!(p.poll(ms(5)));
        assert!(!p.poll(ms(5)));
        assert_eq!(p.next_due(), ms(1005));
        assert!(!p.poll(ms(1004)));
        // Late poll: next tick stays on the grid (2005, not 2010+1000).
        assert!(p.poll(ms(1010)));
        assert_eq!(p.next_due(), ms(2005));
    }

    #[test]
    fn no_burst_after_long_gap() {
        let mut p = Pacer::new(ms(1000));
        assert!(p.poll(ms(0)));
        assert!(p.poll(ms(60_000)));
        assert!(!p.poll(ms(60_000)));
        assert_eq!(p.next_due(), ms(61_000));
    }

    #[test]
    fn fire_now_resets() {
        let mut p = Pacer::new(ms(1000));
        assert!(p.poll(ms(0)));
        p.fire_now();
        assert!(p.poll(ms(10)));
        assert_eq!(p.next_due(), ms(1010));
    }
}
