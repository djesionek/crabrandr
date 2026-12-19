//! Lid state and the source it comes from (R-PROF-3).
//!
//! Lid state is not RandR data. Core only defines the types and the [`LidSource`] trait;
//! the implementation that talks to logind lives in the `crabrandr` library crate, so core
//! stays free of I/O.

/// Whether a lid is open or closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LidState {
    Open,
    Closed,
}

/// What a [`LidSource`] knows about the machine's lid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LidReading {
    /// The machine has no lid (a desktop, a tower, a server).
    NoLid,
    Lid(LidState),
}

impl LidReading {
    /// The reading to fingerprint when the lid source could not be read (`None`, for
    /// example because logind is missing): the machine is treated as having no lid
    /// (R-PROF-3). Every caller maps an unavailable source through this function.
    pub fn or_unavailable(reading: Option<LidReading>) -> LidReading {
        reading.unwrap_or(LidReading::NoLid)
    }

    /// The lid state that belongs in a setup fingerprint (R-PROF-3), if any.
    ///
    /// A machine without a lid, or a configuration with `lid_aware = false`, has none: the
    /// setup then behaves as if the lid did not exist.
    pub fn for_fingerprint(self, lid_aware: bool) -> Option<LidState> {
        match self {
            LidReading::Lid(state) if lid_aware => Some(state),
            _ => None,
        }
    }
}

/// A [`LidSource`] could not deliver a reading.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LidError {
    /// The underlying service failed or could not be reached.
    #[error("lid state unavailable: {0}")]
    Unavailable(String),
    /// The source will report no more changes.
    #[error("the lid source stopped delivering changes")]
    Stopped,
}

/// Where lid state comes from. Implementations must not poll.
pub trait LidSource {
    /// The state right now.
    fn current(&self) -> Result<LidReading, LidError>;

    /// Blocks until the state differs from the last one reported, then returns it.
    ///
    /// Returns [`LidError::Stopped`] when no further change can arrive.
    fn wait_for_change(&mut self) -> Result<LidReading, LidError>;
}

/// A scripted [`LidSource`] for tests: it starts at one reading and then plays back the
/// given changes in order.
#[derive(Debug, Clone)]
pub struct FakeLidSource {
    current: LidReading,
    pending: std::collections::VecDeque<LidReading>,
}

impl FakeLidSource {
    pub fn new(initial: LidReading) -> Self {
        Self {
            current: initial,
            pending: std::collections::VecDeque::new(),
        }
    }

    /// A source for a machine without a lid.
    pub fn no_lid() -> Self {
        Self::new(LidReading::NoLid)
    }

    /// Queues a change that [`wait_for_change`](LidSource::wait_for_change) will deliver.
    pub fn with_change(mut self, next: LidReading) -> Self {
        self.pending.push_back(next);
        self
    }
}

impl LidSource for FakeLidSource {
    fn current(&self) -> Result<LidReading, LidError> {
        Ok(self.current)
    }

    fn wait_for_change(&mut self) -> Result<LidReading, LidError> {
        let next = self.pending.pop_front().ok_or(LidError::Stopped)?;
        self.current = next;
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_uses_lid_only_when_aware() {
        let closed = LidReading::Lid(LidState::Closed);
        assert_eq!(closed.for_fingerprint(true), Some(LidState::Closed));
        assert_eq!(closed.for_fingerprint(false), None);
    }

    #[test]
    fn an_unavailable_source_counts_as_no_lid() {
        assert_eq!(LidReading::or_unavailable(None), LidReading::NoLid);
        let open = LidReading::Lid(LidState::Open);
        assert_eq!(LidReading::or_unavailable(Some(open)), open);
    }

    #[test]
    fn no_lid_behaves_as_if_lid_aware_were_off() {
        assert_eq!(LidReading::NoLid.for_fingerprint(true), None);
        assert_eq!(LidReading::NoLid.for_fingerprint(false), None);
    }

    #[test]
    fn fake_reports_current_and_scripted_changes() {
        let mut fake = FakeLidSource::new(LidReading::Lid(LidState::Open))
            .with_change(LidReading::Lid(LidState::Closed))
            .with_change(LidReading::Lid(LidState::Open));
        assert_eq!(fake.current(), Ok(LidReading::Lid(LidState::Open)));
        assert_eq!(
            fake.wait_for_change(),
            Ok(LidReading::Lid(LidState::Closed))
        );
        assert_eq!(fake.current(), Ok(LidReading::Lid(LidState::Closed)));
        assert_eq!(fake.wait_for_change(), Ok(LidReading::Lid(LidState::Open)));
        assert_eq!(fake.wait_for_change(), Err(LidError::Stopped));
    }

    #[test]
    fn fake_without_lid_reports_no_lid() {
        assert_eq!(FakeLidSource::no_lid().current(), Ok(LidReading::NoLid));
    }
}
