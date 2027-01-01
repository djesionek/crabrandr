//! Which workspaces there have been in this session of the window manager (R-WM-8): only one
//! that appears for the first time is put on its remembered monitor.
//!
//! A session is one window manager process ([`WmProcess`]): a restart in place goes on with
//! it, a window manager started anew begins another one. The names are kept in a small file
//! next to the daemon's socket, so that a daemon that restarts goes on as well.

use std::{collections::BTreeSet, fs, io, path::PathBuf, time::Duration};

use crabrandr_core::wm::WmProcess;
use serde::{Deserialize, Serialize};

/// A window manager that is older when the daemon first meets it has been used: what is there
/// then was arranged by the user. At login the daemon starts within seconds of it, and a
/// daemon that lost the previous one tries again after at most 30 s.
const SESSION_START: Duration = Duration::from_secs(60);

/// What the file holds.
#[derive(Debug, Serialize, Deserialize)]
struct Session {
    /// [`WmProcess::id`] and [`WmProcess::started`].
    process: (u32, Option<u64>),
    seen: BTreeSet<String>,
}

/// See the [module docs](self).
#[derive(Debug, Default)]
pub(super) struct Sightings {
    /// `None` keeps the names in memory only.
    file: Option<PathBuf>,
    session: Option<Session>,
    /// The session is the file's, and the window manager has not been met since.
    from_file: bool,
    /// Whatever is there at the next look is not new.
    adopt: bool,
    /// No restore has finished since the session began.
    first_restore: bool,
    /// The workspaces that were replaced, which are left alone when they come up again
    /// without the user.
    replaced: BTreeSet<String>,
    reported: bool,
}

impl Sightings {
    pub(super) fn new(file: Option<PathBuf>) -> Self {
        let session = file.as_ref().and_then(|path| {
            let text = match fs::read_to_string(path) {
                Ok(text) => text,
                Err(error) => {
                    if error.kind() != io::ErrorKind::NotFound {
                        tracing::warn!(path = %path.display(), %error, "cannot read the session file");
                    }
                    return None;
                }
            };
            serde_json::from_str(&text)
                .inspect_err(|error| {
                    tracing::warn!(path = %path.display(), %error, "ignoring the session file");
                })
                .ok()
        });
        Self {
            file,
            from_file: session.is_some(),
            session,
            ..Self::default()
        }
    }

    /// Takes note of the window manager that answered, which started `age` ago. Returns
    /// whether it goes on with the session met before.
    pub(super) fn meet(&mut self, process: Option<WmProcess>, age: Option<Duration>) -> bool {
        let Some(process) = process.map(|p| (p.id, p.started)) else {
            self.session = None;
            return false;
        };
        let from_file = std::mem::take(&mut self.from_file);
        if self.session.as_ref().is_some_and(|s| s.process == process) {
            // What appeared while no daemon ran is not new either.
            self.adopt |= from_file;
            return true;
        }
        let begins = age.is_some_and(|age| age < SESSION_START);
        self.session = Some(Session {
            process,
            seen: BTreeSet::new(),
        });
        self.adopt = !begins;
        self.first_restore = begins;
        self.replaced.clear();
        false
    }

    /// The workspaces seen in the session, if one that is not among them counts as new.
    pub(super) fn seen(&self) -> Option<&BTreeSet<String>> {
        self.session
            .as_ref()
            .filter(|_| !self.adopt)
            .map(|s| &s.seen)
    }

    /// The workspaces at the next look are not new: they came while nothing may be moved, or
    /// over a restart in place.
    pub(super) fn adopt_next(&mut self) {
        self.adopt = true;
    }

    /// Whether the session has just begun and its first restore is still to run.
    pub(super) fn is_first_restore(&self) -> bool {
        self.first_restore
    }

    pub(super) fn restored(&mut self) {
        self.first_restore = false;
    }

    /// `names` are there and stay where they are.
    pub(super) fn saw<'a>(&mut self, names: impl IntoIterator<Item = &'a str>) {
        self.adopt = false;
        let Some(session) = &mut self.session else {
            return;
        };
        let before = session.seen.len();
        for name in names {
            if !session.seen.contains(name) {
                session.seen.insert(name.to_owned());
            }
        }
        if session.seen.len() != before {
            self.write();
        }
    }

    pub(super) fn replaced(&self) -> &BTreeSet<String> {
        &self.replaced
    }

    /// `names` were closed in favour of another workspace: they are still new.
    pub(super) fn replace(&mut self, names: Vec<String>) {
        self.replaced.extend(names);
    }

    fn write(&mut self) {
        let (Some(path), Some(session)) = (&self.file, &self.session) else {
            return;
        };
        let new = path.with_extension("session-new");
        let written = serde_json::to_string(session)
            .map_err(io::Error::from)
            .and_then(|text| fs::write(&new, text))
            .and_then(|()| fs::rename(&new, path));
        if let Err(error) = written
            && !std::mem::replace(&mut self.reported, true)
        {
            tracing::warn!(
                path = %path.display(), %error,
                "cannot keep which workspaces this session had; a daemon started again takes \
                 those that are there for old ones"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    fn process(id: u32, started: u64) -> Option<WmProcess> {
        Some(WmProcess {
            id,
            started: Some(started),
        })
    }

    const YOUNG: Option<Duration> = Some(Duration::from_secs(5));
    const OLD: Option<Duration> = Some(Duration::from_secs(3600));

    #[test]
    fn a_window_manager_met_late_was_used_before() {
        for (age, begins) in [(YOUNG, true), (OLD, false), (None, false)] {
            let mut sightings = Sightings::new(None);
            sightings.meet(process(7, 1), age);
            assert_eq!(sightings.seen().is_some(), begins, "{age:?}");
            assert_eq!(sightings.is_first_restore(), begins, "{age:?}");
            // Either way, what comes after the first look is new.
            sightings.saw(["1"]);
            assert_eq!(sightings.seen(), Some(&BTreeSet::from(["1".to_owned()])));
        }
    }

    #[test]
    fn a_restarted_daemon_goes_on_with_the_session_and_not_with_another_one() {
        let dir = TempDir::new();
        let file = Some(dir.path().join("crabrandr.session"));
        let mut sightings = Sightings::new(file.clone());
        sightings.meet(process(7, 1), YOUNG);
        sightings.saw(["1", "2"]);

        let mut again = Sightings::new(file.clone());
        again.meet(process(7, 1), YOUNG);
        assert_eq!(again.seen(), None, "what is there now is adopted");
        assert!(!again.is_first_restore());
        again.saw(["3"]);
        assert_eq!(again.seen().unwrap().len(), 3);

        // The same process id after a reboot.
        let mut other = Sightings::new(file.clone());
        other.meet(process(7, 2), YOUNG);
        assert_eq!(other.seen(), Some(&BTreeSet::new()));
        assert!(other.is_first_restore());

        fs::write(file.as_ref().unwrap(), "{").unwrap();
        let mut broken = Sightings::new(file);
        broken.meet(process(7, 1), OLD);
        assert_eq!(broken.seen(), None);
    }

    #[test]
    fn without_a_process_nothing_is_new() {
        let mut sightings = Sightings::new(None);
        sightings.meet(None, None);
        assert_eq!(sightings.seen(), None);
        sightings.saw(["1"]);
        assert_eq!(sightings.seen(), None);
    }
}
