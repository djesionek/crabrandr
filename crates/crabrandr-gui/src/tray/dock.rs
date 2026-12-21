//! When to ask a tray manager to take the icon (freedesktop System Tray protocol), with no
//! X connection involved.

use std::time::{Duration, Instant};

/// A window id.
pub type Window = u32;

/// How often the icon is docked again within [`PERIOD`] before the next announcement of a
/// manager is waited for: a manager that hands the icon back at once would otherwise be
/// asked without end.
const LIMIT: usize = 5;
const PERIOD: Duration = Duration::from_secs(10);

/// What the connection is asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Destroy the icon window.
    Drop,
    /// Make an icon window and ask this manager to take it.
    Dock(Window),
}

/// Which manager the icon was last given to.
#[derive(Debug, Default)]
pub struct Dock {
    manager: Option<Window>,
    /// The manager took the icon into a window of its own.
    embedded: bool,
    recent: Vec<Instant>,
}

impl Dock {
    pub fn manager(&self) -> Option<Window> {
        self.manager
    }

    /// The manager took the icon.
    pub fn embedded(&mut self) {
        self.embedded = true;
    }

    /// A manager announced itself with a `MANAGER` message. One that was asked and never
    /// took the icon is asked again.
    pub fn announced(&mut self, manager: Window) -> Vec<Step> {
        if self.manager == Some(manager) && self.embedded {
            return Vec::new();
        }
        self.recent.clear();
        self.embedded = false;
        let mut steps = Vec::new();
        if self.manager.replace(manager).is_some() {
            steps.push(Step::Drop);
        }
        steps.push(Step::Dock(manager));
        steps
    }

    /// The icon was handed back to the root window or destroyed, or the manager's window
    /// is gone: `owner` holds the tray selection now.
    pub fn lost(&mut self, owner: Option<Window>, now: Instant) -> Vec<Step> {
        let mut steps = Vec::new();
        self.embedded = false;
        if self.manager.take().is_some() {
            steps.push(Step::Drop);
        }
        self.recent.retain(|at| now.duration_since(*at) < PERIOD);
        if let Some(owner) = owner
            && self.recent.len() < LIMIT
        {
            self.recent.push(now);
            self.manager = Some(owner);
            steps.push(Step::Dock(owner));
        }
        steps
    }

    /// The first look, at the start: ask the current owner, if there is one.
    pub fn start(&mut self, owner: Option<Window>) -> Vec<Step> {
        self.manager = owner;
        owner.map(Step::Dock).into_iter().collect()
    }
}
