//! The timer of a trial apply (R-DMN-7, R-GUI-3): a layout that is applied but kept only
//! once the user confirms it, and reverted when they do not confirm in time.
//!
//! [`Trial`] is a state machine with time as an input: it owns no timer and never sleeps.
//! The caller passes the current time and arms its own timer from [`Trial::deadline`]. It
//! holds at most one trial at a time, with a payload of the caller's choosing (what to
//! revert to, what to save). Applying, reverting and saving are the caller's work.

use std::time::{Duration, Instant};

/// Why a [`Trial`] transition was refused. A refused transition changes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TrialError {
    /// A trial is running already; only one runs at a time.
    #[error("a trial is in progress")]
    InProgress,
    /// No trial is running.
    #[error("no trial is in progress")]
    NoTrial,
    /// The confirmation came at or after the deadline: the trial is due to be reverted,
    /// which [`Trial::poll`] does.
    #[error("the trial has expired")]
    Expired,
}

/// At most one running trial and its deadline. See the [module docs](self).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trial<P> {
    running: Option<(Instant, P)>,
}

impl<P> Default for Trial<P> {
    fn default() -> Self {
        Self { running: None }
    }
}

impl<P> Trial<P> {
    /// No trial running.
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts a trial at `now` that expires after `timeout`, and returns its deadline.
    /// Refused with [`TrialError::InProgress`] while another runs.
    pub fn start(
        &mut self,
        now: Instant,
        timeout: Duration,
        payload: P,
    ) -> Result<Instant, TrialError> {
        if self.running.is_some() {
            return Err(TrialError::InProgress);
        }
        let deadline = now + timeout;
        self.running = Some((deadline, payload));
        Ok(deadline)
    }

    /// When the running trial expires, or `None` when none runs. The caller arms its timer
    /// for this instant and then calls [`poll`](Self::poll).
    pub fn deadline(&self) -> Option<Instant> {
        self.running.as_ref().map(|(deadline, _)| *deadline)
    }

    /// The running trial's payload.
    pub fn payload(&self) -> Option<&P> {
        self.running.as_ref().map(|(_, payload)| payload)
    }

    pub fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// Ends the running trial as confirmed at `now`, giving back its payload to keep.
    ///
    /// A confirmation at or after the deadline is refused with [`TrialError::Expired`] and
    /// the trial stays, due for [`poll`](Self::poll): the deadline wins over a late
    /// confirmation, since the user may not have seen the layout by then.
    pub fn confirm(&mut self, now: Instant) -> Result<P, TrialError> {
        match &self.running {
            None => Err(TrialError::NoTrial),
            Some((deadline, _)) if now >= *deadline => Err(TrialError::Expired),
            Some(_) => Ok(self.end()),
        }
    }

    /// Ends the running trial as reverted at the user's request, whatever the time, giving
    /// back its payload to revert with.
    pub fn revert(&mut self) -> Result<P, TrialError> {
        if self.running.is_none() {
            return Err(TrialError::NoTrial);
        }
        Ok(self.end())
    }

    /// Ends the running trial if it expired by `now`, giving back its payload to revert
    /// with. `None` while it has time left or when none runs.
    pub fn poll(&mut self, now: Instant) -> Option<P> {
        match self.deadline() {
            Some(deadline) if now >= deadline => Some(self.end()),
            _ => None,
        }
    }

    fn end(&mut self) -> P {
        let (_, payload) = self.running.take().expect("a trial is running");
        payload
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(15);

    fn at(origin: Instant, secs: u64) -> Instant {
        origin + Duration::from_secs(secs)
    }

    #[test]
    fn starts_idle() {
        let trial: Trial<()> = Trial::new();
        assert!(!trial.is_running());
        assert_eq!(trial.deadline(), None);
        assert_eq!(trial.payload(), None);
    }

    #[test]
    fn start_sets_the_deadline() {
        let t0 = Instant::now();
        let mut trial = Trial::new();
        assert_eq!(trial.start(t0, TIMEOUT, "a"), Ok(at(t0, 15)));
        assert!(trial.is_running());
        assert_eq!(trial.deadline(), Some(at(t0, 15)));
        assert_eq!(trial.payload(), Some(&"a"));
    }

    #[test]
    fn only_one_trial_runs_at_a_time() {
        let t0 = Instant::now();
        let mut trial = Trial::new();
        trial.start(t0, TIMEOUT, "a").unwrap();
        assert_eq!(
            trial.start(at(t0, 1), TIMEOUT, "b"),
            Err(TrialError::InProgress)
        );
        assert_eq!(trial.payload(), Some(&"a"));
        assert_eq!(trial.deadline(), Some(at(t0, 15)));
    }

    #[test]
    fn confirm_before_the_deadline_keeps_the_trial() {
        let t0 = Instant::now();
        let mut trial = Trial::new();
        trial.start(t0, TIMEOUT, "a").unwrap();
        assert_eq!(trial.confirm(at(t0, 14)), Ok("a"));
        assert!(!trial.is_running());
        // A new trial may start once the last one ended.
        assert!(trial.start(at(t0, 20), TIMEOUT, "b").is_ok());
    }

    #[test]
    fn confirm_at_or_after_the_deadline_is_refused_and_the_trial_stays_due() {
        let t0 = Instant::now();
        let mut trial = Trial::new();
        trial.start(t0, TIMEOUT, "a").unwrap();
        assert_eq!(trial.confirm(at(t0, 15)), Err(TrialError::Expired));
        assert!(trial.is_running());
        assert_eq!(trial.poll(at(t0, 15)), Some("a"));
        assert!(!trial.is_running());
    }

    #[test]
    fn revert_ends_the_trial_whatever_the_time() {
        let t0 = Instant::now();
        let mut trial = Trial::new();
        trial.start(t0, TIMEOUT, "a").unwrap();
        assert_eq!(trial.revert(), Ok("a"));
        assert!(!trial.is_running());
    }

    #[test]
    fn poll_reverts_once_the_deadline_has_passed() {
        let t0 = Instant::now();
        let mut trial = Trial::new();
        trial.start(t0, TIMEOUT, "a").unwrap();
        assert_eq!(trial.poll(at(t0, 1)), None);
        assert_eq!(trial.poll(at(t0, 14)), None);
        assert!(trial.is_running());
        assert_eq!(trial.poll(at(t0, 16)), Some("a"));
        assert_eq!(trial.poll(at(t0, 17)), None);
    }

    #[test]
    fn ending_without_a_trial_is_refused() {
        let mut trial: Trial<()> = Trial::new();
        assert_eq!(trial.confirm(Instant::now()), Err(TrialError::NoTrial));
        assert_eq!(trial.revert(), Err(TrialError::NoTrial));
        assert_eq!(trial.poll(Instant::now()), None);
    }
}
