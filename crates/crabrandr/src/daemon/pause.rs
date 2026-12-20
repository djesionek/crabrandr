//! The pause state (R-DMN-5) and the permit the daemon's own applies take from it.
//!
//! Pause stops only what the daemon applies **by itself** (the match-and-apply loop, M2-05,
//! issue #30, through [`Applies::apply_automatic`](super::Applies::apply_automatic)). An
//! apply a client asks for (`apply`, `trial_apply`, `confirm`, `revert`) is the user's own
//! choice: it runs while paused and takes no permit, so `pause` never waits for it, nor for
//! a running trial.
//!
//! # Contract for the daemon's own applies
//!
//! - Immediately before each apply they call [`PauseState::permit`] (the gate of
//!   [`Engine::apply_gated`](crate::engine::Engine::apply_gated), after the `pre_apply`
//!   hooks). `None` means paused: nothing is applied. `Some(permit)` means it may apply, and
//!   the permit is held until the layout is applied and saved (success, failure or
//!   rollback), then dropped, before the `post_apply` hooks.
//! - Pause takes effect for every apply that has not started: once [`PauseState::pause`]
//!   has set the state, `permit` answers `None`. An apply that already holds a permit runs
//!   to its end.
//! - The answer to `pause` is sent only after the paused state is in force: `pause` waits
//!   until every outstanding permit is back, at most [`PAUSE_WAIT`](crate::protocol::PAUSE_WAIT) (the bound that
//!   stands for the apply's own timeout). Reading a flag and applying afterwards would race
//!   with `pause`; the permit makes check and apply one step.
//!
//! A change of state and its event are one step under one lock, so subscribers see events
//! in the order the states were set, however many clients pause and resume at once.
//!
//! The state is kept in a small file next to the socket, so a restarted daemon is still
//! paused. That file lives in the runtime directory, which the system clears at logout.

use std::{
    fs, io,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::sync::watch;

use crate::protocol::Event;

use super::Events;

/// Why pausing or resuming did not complete.
#[derive(Debug)]
pub enum PauseError {
    /// The state file could not be written or removed; the state did not change.
    Persist { path: PathBuf, source: io::Error },
    /// The state is paused (and stays so), but an apply was still running after the wait.
    ApplyStillRunning,
    /// A `resume` came while `pause` waited: the daemon is active, not paused.
    ResumedMeanwhile,
}

struct Inner {
    /// Unix seconds since when the daemon is paused, or `None` while active.
    since: Option<u64>,
}

struct Shared {
    inner: Mutex<Inner>,
    /// How many permits are out.
    running: watch::Sender<usize>,
    events: Events,
    /// Where the state is kept; `None` keeps it in memory only.
    file: Option<PathBuf>,
}

/// A shared handle to the pause state. Cloning gives another handle to the same state.
#[derive(Clone)]
pub struct PauseState(Arc<Shared>);

/// Leave to apply, held for the duration of one apply. Dropping it tells `pause`.
#[must_use = "hold the permit until the apply has finished"]
pub struct ApplyPermit(Arc<Shared>);

impl Drop for ApplyPermit {
    fn drop(&mut self) {
        self.0.running.send_modify(|n| *n -= 1);
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl PauseState {
    /// Loads the state from `file` when given: a file that exists means paused. A file
    /// that cannot be read still means paused (a crash must not silently resume applying),
    /// with the time it was last written, or now.
    pub fn new(events: Events, file: Option<PathBuf>) -> Self {
        let since = file.as_deref().and_then(|path| match fs::read_to_string(path) {
            Ok(text) => Some(text.trim().parse().unwrap_or_else(|_| {
                tracing::warn!(path = %path.display(), "unreadable pause file; staying paused");
                now()
            })),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "cannot read the pause file; staying paused");
                Some(now())
            }
        });
        if since.is_some() {
            tracing::info!("starting paused, as before the restart");
        }
        Self(Arc::new(Shared {
            inner: Mutex::new(Inner { since }),
            running: watch::channel(0).0,
            events,
            file,
        }))
    }

    /// A state that is not kept in a file.
    pub fn in_memory(events: Events) -> Self {
        Self::new(events, None)
    }

    pub fn is_paused(&self) -> bool {
        self.since().is_some()
    }

    /// Unix seconds since when the daemon is paused.
    pub fn since(&self) -> Option<u64> {
        self.0.inner.lock().unwrap().since
    }

    /// Leave to apply now, or `None` while paused. See the contract in the module docs.
    pub fn permit(&self) -> Option<ApplyPermit> {
        let inner = self.0.inner.lock().unwrap();
        if inner.since.is_some() {
            return None;
        }
        // Counted while the lock is held, so `pause` sees every permit it did not stop.
        self.0.running.send_modify(|n| *n += 1);
        Some(ApplyPermit(self.0.clone()))
    }

    /// Pauses, publishes `paused` when that changed the state, and waits up to `wait` for
    /// running applies to finish. Pausing a paused daemon only waits.
    pub async fn pause(&self, wait: Duration) -> Result<(), PauseError> {
        {
            let mut inner = self.0.inner.lock().unwrap();
            if inner.since.is_none() {
                let since = now();
                if let Some(path) = &self.0.file {
                    write_file(path, since).map_err(|source| PauseError::Persist {
                        path: path.clone(),
                        source,
                    })?;
                }
                inner.since = Some(since);
                tracing::info!("paused");
                self.0.events.publish(&Event::Paused);
            }
        }
        let mut running = self.0.running.subscribe();
        let drained = tokio::time::timeout(wait, running.wait_for(|n| *n == 0)).await;
        // A resume may have come meanwhile: the answer is about the state now.
        if !self.is_paused() {
            return Err(PauseError::ResumedMeanwhile);
        }
        match drained {
            Ok(_) => Ok(()),
            Err(_) => Err(PauseError::ApplyStillRunning),
        }
    }

    /// Resumes and publishes `resumed` when that changed the state.
    pub fn resume(&self) -> Result<(), PauseError> {
        let mut inner = self.0.inner.lock().unwrap();
        if inner.since.is_some() {
            if let Some(path) = &self.0.file {
                remove_file(path).map_err(|source| PauseError::Persist {
                    path: path.clone(),
                    source,
                })?;
            }
            inner.since = None;
            tracing::info!("resumed");
            self.0.events.publish(&Event::Resumed);
        }
        Ok(())
    }
}

/// Writes the file whole or not at all.
fn write_file(path: &std::path::Path, since: u64) -> io::Result<()> {
    let temp = path.with_extension("paused.tmp");
    let result = fs::write(&temp, format!("{since}\n")).and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Removes whatever is at `path`: a file, a link, or an empty directory. Nothing there is
/// fine. A directory with content is left alone: it is not ours to delete.
fn remove_file(path: &std::path::Path) -> io::Result<()> {
    let is_dir = match fs::symlink_metadata(path) {
        Ok(meta) => meta.is_dir(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let removed = if is_dir {
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    };
    match removed {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}
