//! Debounce state machine for change events (R-X11-4).
//!
//! Docks report outputs one after another, so a burst of events must collapse into one
//! settled change. The machine owns no timer and never sleeps: the caller passes the
//! current time with every call and arms its own timer from [`Debouncer::deadline`].

use std::time::{Duration, Instant};

/// Collapses bursts of events into one settled result.
///
/// Every event restarts the quiet period. Once `delay` has passed without a new event,
/// [`Debouncer::poll`] reports the change as settled, exactly once per burst.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Debouncer {
    delay: Duration,
    deadline: Option<Instant>,
}

impl Debouncer {
    /// Creates an idle debouncer. A zero `delay` settles on the first poll after an event.
    pub fn new(delay: Duration) -> Self {
        Self {
            delay,
            deadline: None,
        }
    }

    /// Creates an idle debouncer from the `debounce_ms` config value.
    pub fn from_millis(ms: u64) -> Self {
        Self::new(Duration::from_millis(ms))
    }

    /// The configured quiet period.
    pub fn delay(&self) -> Duration {
        self.delay
    }

    /// Changes the quiet period. A pending burst keeps its current deadline.
    pub fn set_delay(&mut self, delay: Duration) {
        self.delay = delay;
    }

    /// Records a change event at `now` and restarts the quiet period.
    pub fn event(&mut self, now: Instant) {
        self.deadline = Some(now + self.delay);
    }

    /// When the pending burst settles, or `None` when idle. The caller arms its timer
    /// for this instant.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Returns `true` once, when a burst has settled by `now`, and returns to idle.
    pub fn poll(&mut self, now: Instant) -> bool {
        match self.deadline {
            Some(deadline) if now >= deadline => {
                self.deadline = None;
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fake clock: a fixed origin plus a manually advanced offset.
    struct Clock(Instant);

    impl Clock {
        fn new() -> Self {
            Self(Instant::now())
        }
        fn at(&self, ms: u64) -> Instant {
            self.0 + Duration::from_millis(ms)
        }
    }

    #[test]
    fn idle_never_settles() {
        let c = Clock::new();
        let mut d = Debouncer::from_millis(500);
        assert_eq!(d.deadline(), None);
        assert!(!d.poll(c.at(10_000)));
    }

    #[test]
    fn burst_yields_one_result() {
        let c = Clock::new();
        let mut d = Debouncer::from_millis(500);
        for t in [0, 100, 250, 400] {
            d.event(c.at(t));
            assert!(!d.poll(c.at(t)));
        }
        assert_eq!(d.deadline(), Some(c.at(900)));
        assert!(!d.poll(c.at(899)));
        assert!(d.poll(c.at(900)));
        assert!(!d.poll(c.at(901)), "settles exactly once");
        assert_eq!(d.deadline(), None);
    }

    #[test]
    fn separate_bursts_yield_separate_results() {
        let c = Clock::new();
        let mut d = Debouncer::from_millis(500);
        d.event(c.at(0));
        assert!(d.poll(c.at(500)));
        d.event(c.at(2_000));
        assert!(!d.poll(c.at(2_499)));
        assert!(d.poll(c.at(2_500)));
    }

    #[test]
    fn delay_is_configurable() {
        let c = Clock::new();
        let mut d = Debouncer::from_millis(100);
        assert_eq!(d.delay(), Duration::from_millis(100));
        d.event(c.at(0));
        assert!(d.poll(c.at(100)));

        d.set_delay(Duration::from_secs(2));
        d.event(c.at(1_000));
        assert!(!d.poll(c.at(2_999)));
        assert!(d.poll(c.at(3_000)));
    }

    #[test]
    fn zero_delay_means_no_debounce() {
        let c = Clock::new();
        let mut d = Debouncer::from_millis(0);
        d.event(c.at(5));
        assert!(d.poll(c.at(5)));
        assert!(!d.poll(c.at(5)));
    }

    #[test]
    fn set_delay_keeps_pending_deadline() {
        let c = Clock::new();
        let mut d = Debouncer::from_millis(500);
        d.event(c.at(0));
        assert_eq!(d.deadline(), Some(c.at(500)));

        d.set_delay(Duration::from_secs(2));
        assert_eq!(
            d.deadline(),
            Some(c.at(500)),
            "pending burst keeps its deadline"
        );
        assert!(!d.poll(c.at(499)));
        assert!(d.poll(c.at(500)));
    }

    #[test]
    fn same_instant_zero_delay_settles_once_per_burst() {
        let c = Clock::new();
        let mut d = Debouncer::from_millis(0);
        d.event(c.at(7));
        d.event(c.at(7));
        assert!(
            d.poll(c.at(7)),
            "two events at one instant settle as one burst"
        );
        assert!(!d.poll(c.at(7)), "no second settle for the same burst");

        d.event(c.at(7));
        assert!(d.poll(c.at(7)), "a later burst at the same instant settles");
        assert!(!d.poll(c.at(7)));
    }
}
