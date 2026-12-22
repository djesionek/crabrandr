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
//!
//! # What resume owes
//!
//! While paused the state also tracks whether a look of the loop that the pause refused
//! is owed once the daemon is resumed (R-DMN-5). It keeps the fingerprints of the setups
//! whose layout on screen the user keeps, none replacing another: the setup last looked at
//! when the daemon was paused, the setup of the user's last apply while paused
//! ([`PauseState::chosen`]), and that of the last look that found nothing to do
//! ([`PauseState::looked`]), which a refused look at another setup forgets. A refused look
//! is owed only when its setup is none of them. The file keeps them next to the time, so a
//! daemon restarted while paused owes its first look only if the setup differs from all.
//! With none kept (paused before the first look, or a file with the time alone), the first
//! look the pause refuses is owed. A resume hands them to the loop
//! ([`PauseState::take_resumed`]), for a change that has not settled yet.
//!
//! A later rewrite of the file that fails does not undo the pause. It is logged, and the
//! next answer to `pause`, also one still waiting for an apply, tries again and reports a
//! failure ([`PauseError::NotKept`]).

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
    /// The state is paused (and stays so), but the file could not be brought up to date: a
    /// restarted daemon reads what was written before.
    NotKept {
        path: PathBuf,
        source: io::Error,
        /// An apply the daemon started by itself was still running after the wait, too.
        apply_running: bool,
    },
}

struct Inner {
    /// Unix seconds since when the daemon is paused, or `None` while active.
    since: Option<u64>,
    /// While paused, the setups whose layout on screen the user keeps.
    settled: Settled,
    /// A look the pause refused is to be made once the daemon is resumed.
    owed: bool,
    /// The settled setups of a pause that was resumed, until the loop takes them.
    resumed: Option<Settled>,
    /// The fingerprint of the setup the loop last looked at, paused or not.
    seen: Option<String>,
    /// The last rewrite of the file failed, so it lags behind this state.
    unsaved: bool,
}

/// The fingerprints of the setups a refused look is not owed for. None of them replaces
/// another, so what protects one setup is not lost to what happens on a second one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Settled {
    /// The setup the user paused on; when that was before the first look, the first one a
    /// look then found nothing to do for.
    paused_on: Option<String>,
    /// The setup of the user's last apply while paused.
    chosen: Option<String>,
    /// The setup of the last look that found nothing to do, until a look at another setup
    /// is refused.
    shown: Option<String>,
}

impl Settled {
    /// In the order the file keeps them.
    fn all(&self) -> [&Option<String>; 3] {
        [&self.paused_on, &self.chosen, &self.shown]
    }

    fn contains(&self, setup: &str) -> bool {
        self.all()
            .into_iter()
            .any(|kept| kept.as_deref() == Some(setup))
    }
}

/// What a resume leaves for the loop, from [`PauseState::take_resumed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resumed {
    /// A look the pause refused is to be made now.
    pub owed: bool,
    /// The setups the user settled on while paused: a change that has not settled yet and
    /// ends on one of them leads to no apply.
    pub kept: Vec<String>,
    /// Of those, the setups the user paused on or applied a layout to: what is on screen
    /// there is theirs.
    pub users: Vec<String>,
}

/// What a look of the loop found, for [`PauseState::looked`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookEnd {
    /// The pause refused its apply.
    Refused,
    /// The layout to apply is shown already, or there is none for the setup.
    Settled,
    /// Anything else.
    Other,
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
        let read = file.as_deref().and_then(|path| match fs::read_to_string(path) {
            Ok(text) => {
                let mut lines = text.lines();
                let since = lines.next().unwrap_or("").trim().parse().unwrap_or_else(|_| {
                    tracing::warn!(path = %path.display(), "unreadable pause file; staying paused");
                    now()
                });
                let mut next = || {
                    lines
                        .next()
                        .map(str::trim)
                        .filter(|line| is_fingerprint(line))
                        .map(str::to_owned)
                };
                let settled = Settled {
                    paused_on: next(),
                    chosen: next(),
                    shown: next(),
                };
                Some((since, settled))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "cannot read the pause file; staying paused");
                Some((now(), Settled::default()))
            }
        });
        if read.is_some() {
            tracing::info!("starting paused, as before the restart");
        }
        let (since, settled) = read.map_or((None, Settled::default()), |(since, settled)| {
            (Some(since), settled)
        });
        Self(Arc::new(Shared {
            inner: Mutex::new(Inner {
                since,
                settled,
                owed: false,
                resumed: None,
                seen: None,
                unsaved: false,
            }),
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
    /// running applies to finish. Pausing a paused daemon only waits, and writes the file
    /// again if a rewrite of it failed.
    pub async fn pause(&self, wait: Duration) -> Result<(), PauseError> {
        {
            let mut inner = self.0.inner.lock().unwrap();
            if inner.since.is_none() {
                let since = now();
                // The layout on screen now is the one the user keeps while paused.
                let settled = Settled {
                    paused_on: inner.seen.clone(),
                    ..Settled::default()
                };
                if let Some(path) = &self.0.file {
                    write_file(path, since, &settled).map_err(|source| PauseError::Persist {
                        path: path.clone(),
                        source,
                    })?;
                }
                inner.since = Some(since);
                inner.settled = settled;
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
        let rewritten = self.rewrite_unsaved();
        if drained.is_ok() {
            return rewritten;
        }
        match rewritten {
            Err(PauseError::NotKept { path, source, .. }) => Err(PauseError::NotKept {
                path,
                source,
                apply_running: true,
            }),
            _ => Err(PauseError::ApplyStillRunning),
        }
    }

    /// Writes the file once more if the last rewrite of it failed.
    fn rewrite_unsaved(&self) -> Result<(), PauseError> {
        let mut inner = self.0.inner.lock().unwrap();
        let (Some(path), Some(since), true) = (&self.0.file, inner.since, inner.unsaved) else {
            return Ok(());
        };
        write_file(path, since, &inner.settled).map_err(|source| PauseError::NotKept {
            path: path.clone(),
            source,
            apply_running: false,
        })?;
        inner.unsaved = false;
        Ok(())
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
            let settled = std::mem::take(&mut inner.settled);
            inner.resumed = Some(settled);
            inner.unsaved = false;
            tracing::info!("resumed");
            self.0.events.publish(&Event::Resumed);
        }
        Ok(())
    }

    /// Notes a look of the loop at the setup with fingerprint `setup`, and what it found.
    /// While paused, a refused look is owed unless its setup is a settled one, and a look
    /// that found nothing to do settles its setup beside the others.
    pub fn looked(&self, setup: &str, end: LookEnd) {
        let mut inner = self.0.inner.lock().unwrap();
        inner.seen = Some(setup.to_owned());
        if inner.since.is_none() {
            // Resumed between the refusal and now: the look is made again at once.
            inner.owed |= end == LookEnd::Refused;
            return;
        }
        let before = inner.settled.clone();
        match end {
            LookEnd::Refused => {
                if inner.settled.shown.as_deref() != Some(setup) {
                    inner.settled.shown = None;
                }
                inner.owed = !inner.settled.contains(setup);
            }
            LookEnd::Settled => {
                let settled = &mut inner.settled;
                let slot = if settled.paused_on.is_none() {
                    &mut settled.paused_on
                } else {
                    &mut settled.shown
                };
                *slot = Some(setup.to_owned());
                inner.owed = false;
            }
            LookEnd::Other => {}
        }
        self.keep(&mut inner, &before);
    }

    /// Notes an apply the user asked for (an `apply`, a confirmed trial) on the setup with
    /// fingerprint `setup`, or on the setup last looked at when `None`. While paused it
    /// settles that setup: resuming applies nothing over it.
    pub fn chosen(&self, setup: Option<&str>) {
        let mut inner = self.0.inner.lock().unwrap();
        if inner.since.is_none() {
            return;
        }
        let before = inner.settled.clone();
        inner.settled.chosen = setup.map(str::to_owned).or_else(|| inner.seen.clone());
        inner.owed = false;
        self.keep(&mut inner, &before);
    }

    /// What a resume left to do, once the daemon is active; it is told only once.
    pub fn take_resumed(&self) -> Option<Resumed> {
        let mut inner = self.0.inner.lock().unwrap();
        if inner.since.is_some() {
            return None;
        }
        let kept = inner.resumed.take();
        let owed = std::mem::take(&mut inner.owed);
        (owed || kept.is_some()).then(|| {
            let kept = kept.unwrap_or_default();
            Resumed {
                owed,
                kept: kept.all().into_iter().flatten().cloned().collect(),
                users: [&kept.paused_on, &kept.chosen]
                    .into_iter()
                    .flatten()
                    .cloned()
                    .collect(),
            }
        })
    }

    /// Writes the file again if the settled setups changed from `before`, or the last
    /// rewrite failed. A failure is logged and noted for the next answer to `pause`; the
    /// daemon stays paused.
    fn keep(&self, inner: &mut Inner, before: &Settled) {
        let (Some(path), Some(since)) = (&self.0.file, inner.since) else {
            return;
        };
        if !inner.unsaved && inner.settled == *before {
            return;
        }
        let written = write_file(path, since, &inner.settled);
        inner.unsaved = written.is_err();
        if let Err(error) = written {
            tracing::warn!(path = %path.display(), %error, "cannot update the pause file");
        }
    }
}

/// Whether `text` reads as a fingerprint: 64 lowercase hex digits.
fn is_fingerprint(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Writes the file whole or not at all: the time, then one line per settled setup
/// ([`Settled::all`]), `-` for one that is not known before one that is.
fn write_file(path: &std::path::Path, since: u64, settled: &Settled) -> io::Result<()> {
    let temp = path.with_extension("paused.tmp");
    let mut text = format!("{since}\n");
    let lines = settled.all();
    let known = lines
        .iter()
        .rposition(|line| line.is_some())
        .map_or(0, |last| last + 1);
    for line in &lines[..known] {
        text.push_str(line.as_deref().unwrap_or("-"));
        text.push('\n');
    }
    let result = fs::write(&temp, text).and_then(|()| fs::rename(&temp, path));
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
