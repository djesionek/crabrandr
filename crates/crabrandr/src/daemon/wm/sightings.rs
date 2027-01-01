//! Which workspaces there have been in this session of the window manager, by profile
//! (R-WM-8): only one that appears for the first time while a profile is on screen is put on
//! the monitor that this profile remembers for it.
//!
//! A session is one window manager process ([`WmProcess`]): a restart in place goes on with
//! it, a window manager started anew begins another one. The names are kept in a small file
//! next to the daemon's socket, so that a daemon that restarts goes on as well.
//!
//! # Made by the window manager and not used
//!
//! The window manager makes a workspace for an output that has none. If nobody uses it before
//! it closes, it was not there as far as this module is concerned. Neither the window
//! manager's events nor its state name who made a workspace: i3 announces its own like the
//! user's. So one counts as made by the window manager only if it was empty and without the
//! focus at the look at which it appeared, with no gap in the looks before that, or at the
//! first look of a session; and as not used only if that was so at every look since. In
//! any other case it counts as used.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::PathBuf,
    time::Duration,
};

use crabrandr_core::{
    model::MonitorId,
    wm::{WmProcess, WmSnapshot, WmState, WorkspacePlace},
};
use serde::{Deserialize, Serialize};

/// A window manager that is older when the daemon first meets it has been used: what is there
/// then was arranged by the user. At login the daemon starts within seconds of it, and a
/// daemon that lost the previous one tries again after at most 30 s.
const SESSION_START: Duration = Duration::from_secs(60);

static NONE: BTreeSet<String> = BTreeSet::new();

/// What the file holds.
#[derive(Debug, Serialize, Deserialize)]
struct Session {
    /// [`WmProcess::id`] and [`WmProcess::started`].
    process: (u32, Option<u64>),
    /// By the name of the profile that was on screen.
    seen: BTreeMap<String, BTreeSet<String>>,
}

/// See the [module docs](self).
#[derive(Debug, Default)]
pub(super) struct Sightings {
    /// `None` keeps the names in memory only.
    file: Option<PathBuf>,
    session: Option<Session>,
    /// The session is the file's, and the window manager has not been met since.
    from_file: bool,
    /// The profile on screen, or the last one while that cannot be told; empty for none.
    profile: String,
    /// It has been told once what is on screen.
    watching: bool,
    /// The profile came on screen after that, and no window manager has been met since.
    arrived: bool,
    /// The profiles for which whatever is there at the next look is not new.
    adopt: BTreeSet<String>,
    /// The workspaces that were replaced, which are left alone when they come up again
    /// without the user.
    replaced: BTreeSet<String>,
    /// The session has just begun, and no restore has finished in it.
    fresh: bool,
    /// The workspaces at the last look; `None` if something may have been missed since.
    present: Option<BTreeSet<String>>,
    /// Those the window manager made and nobody used, with the monitor the snapshot had for
    /// them before.
    unused: BTreeMap<String, Option<MonitorId>>,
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

    /// `profile` is on screen, `None` if no profile matches. Returns whether that is another
    /// one than before.
    pub(super) fn show(&mut self, profile: Option<&str>) -> bool {
        let profile = profile.unwrap_or_default();
        let watching = std::mem::replace(&mut self.watching, true);
        if self.profile == profile {
            return false;
        }
        profile.clone_into(&mut self.profile);
        self.arrived = watching;
        self.missed();
        true
    }

    /// The profile on screen takes the place of `old`, without anything being moved: what
    /// that one had is not new.
    pub(super) fn take_over(&mut self, old: &str) {
        if self.adopt.contains(old) {
            self.adopt.insert(self.profile.clone());
        }
        if let Some(session) = &mut self.session
            && let Some(seen) = session.seen.get(old).cloned()
        {
            let own = session.seen.entry(self.profile.clone()).or_default();
            own.extend(seen);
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
        // What is there was arranged before the profile came on screen, not under it.
        let arrived = std::mem::take(&mut self.arrived);
        if self.session.as_ref().is_some_and(|s| s.process == process) {
            // What appeared while no daemon ran is not new either.
            if from_file && !arrived {
                self.adopt_next();
            }
            return true;
        }
        let begins = age.is_some_and(|age| age < SESSION_START);
        self.session = Some(Session {
            process,
            seen: BTreeMap::new(),
        });
        self.adopt.clear();
        self.replaced.clear();
        self.missed();
        if !begins && !arrived {
            self.adopt_next();
        }
        self.fresh = begins;
        if begins {
            self.present = Some(BTreeSet::new());
        }
        false
    }

    /// The workspaces seen in the session while the profile was on screen, if one that is not
    /// among them counts as new.
    pub(super) fn seen(&self) -> Option<&BTreeSet<String>> {
        self.session
            .as_ref()
            .filter(|_| !self.adopt.contains(&self.profile))
            .map(|s| s.seen.get(&self.profile).unwrap_or(&NONE))
    }

    /// The workspaces at the next look with this profile are not new: they came while nothing
    /// may be moved, or over a restart in place.
    pub(super) fn adopt_next(&mut self) {
        self.adopt.insert(self.profile.clone());
        self.missed();
    }

    /// Whether the first restore of the profile in this session is still to run.
    pub(super) fn is_first_restore(&self) -> bool {
        !self.adopt.contains(&self.profile)
            && self
                .session
                .as_ref()
                .is_some_and(|s| !s.seen.contains_key(&self.profile))
    }

    pub(super) fn restored(&mut self) {
        if let Some(session) = &mut self.session {
            session.seen.entry(self.profile.clone()).or_default();
        }
        // What was there when the session began is still what the window manager made.
        if !std::mem::take(&mut self.fresh) {
            self.missed();
        }
    }

    /// `names` are there and stay where they are.
    pub(super) fn saw<'a>(&mut self, names: impl IntoIterator<Item = &'a str>) {
        self.adopt.remove(&self.profile);
        let Some(session) = &mut self.session else {
            return;
        };
        let seen = session.seen.entry(self.profile.clone()).or_default();
        let before = seen.len();
        for name in names {
            if !seen.contains(name) {
                seen.insert(name.to_owned());
            }
        }
        if seen.len() != before {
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

    /// Something may have happened between the last look and the next.
    pub(super) fn missed(&mut self) {
        self.present = None;
        self.unused.clear();
    }

    /// `snapshot` as if the unused workspaces that are gone in `state` had never been there.
    pub(super) fn without_unused(&self, state: &WmState, snapshot: &WmSnapshot) -> WmSnapshot {
        let mut without = snapshot.clone();
        for (name, place) in &self.unused {
            if state.workspaces.iter().any(|w| w.name == *name) {
                continue;
            }
            let Some(at) = without.workspaces.iter().position(|w| w.name == *name) else {
                continue;
            };
            without.workspaces.remove(at);
            without
                .gone
                .extend(place.clone().map(|monitor| WorkspacePlace {
                    name: name.clone(),
                    monitor,
                }));
        }
        without
    }

    /// Looks for workspaces in `state` that the window manager made, and for those of them
    /// that are used. `snapshot` is the one before this look.
    pub(super) fn look(&mut self, state: &WmState, snapshot: &WmSnapshot) {
        let idle = |name: &str| {
            state
                .workspaces
                .iter()
                .any(|w| w.name == name && !w.focused)
                && !state.windows.iter().any(|w| w.workspace == name)
        };
        self.unused
            .retain(|name, _| idle(name) || state.workspaces.iter().all(|w| w.name != *name));
        if let (Some(present), Some(seen)) = (&self.present, self.seen()) {
            let made: Vec<_> = state
                .workspaces
                .iter()
                .map(|w| &w.name)
                .filter(|name| !present.contains(*name) && !seen.contains(*name) && idle(name))
                .map(|name| (name.clone(), place_of(snapshot, name)))
                .collect();
            for (name, place) in made {
                self.unused.entry(name).or_insert(place);
            }
        }
        self.present = Some(state.workspaces.iter().map(|w| w.name.clone()).collect());
    }

    /// The snapshot without the unused workspaces that are gone in `state` is the one that
    /// counts: the next one of such a name is new.
    pub(super) fn forget_unused(&mut self, state: &WmState) {
        let gone = |name: &String| state.workspaces.iter().all(|w| w.name != *name);
        let forgotten: Vec<String> = self.unused.keys().filter(|n| gone(n)).cloned().collect();
        if forgotten.is_empty() {
            return;
        }
        for name in &forgotten {
            self.unused.remove(name);
        }
        if let Some(session) = &mut self.session
            && let Some(seen) = session.seen.get_mut(&self.profile)
        {
            seen.retain(|name| !forgotten.contains(name));
            self.write();
        }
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

/// The monitor `snapshot` has for the workspace `name`.
fn place_of(snapshot: &WmSnapshot, name: &str) -> Option<MonitorId> {
    let there = snapshot.workspaces.iter().map(|w| (&w.name, &w.monitor));
    there
        .chain(snapshot.gone.iter().map(|w| (&w.name, &w.monitor)))
        .find(|(known, _)| *known == name)
        .map(|(_, monitor)| monitor.clone())
}

#[cfg(test)]
mod tests {
    use crabrandr_core::{
        model::ConnectorName,
        wm::{ContainerId, Window, WindowId, WorkspaceSnapshot, WorkspaceState, X11WindowId},
    };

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

    fn names(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn each_profile_has_its_own_names_also_after_a_restart_of_the_daemon() {
        let dir = TempDir::new();
        let file = Some(dir.path().join("crabrandr.session"));
        let mut sightings = Sightings::new(file.clone());
        sightings.show(Some("alone"));
        sightings.meet(process(7, 1), YOUNG);
        sightings.saw(["1", "2"]);
        assert!(sightings.show(Some("docked")));
        assert!(sightings.is_first_restore());
        assert_eq!(sightings.seen(), Some(&names(&[])));
        sightings.restored();
        assert!(!sightings.is_first_restore());
        sightings.saw(["2"]);
        assert!(!sightings.show(Some("docked")));
        sightings.show(Some("alone"));
        assert_eq!(sightings.seen(), Some(&names(&["1", "2"])));

        // What is there is adopted for the profile on screen alone.
        let mut again = Sightings::new(file);
        again.show(Some("alone"));
        again.meet(process(7, 1), OLD);
        assert_eq!(again.seen(), None);
        again.show(Some("docked"));
        again.meet(process(7, 1), OLD);
        assert_eq!(again.seen(), Some(&names(&["2"])));
        again.show(Some("third"));
        assert!(again.is_first_restore());
        again.take_over("docked");
        assert!(!again.is_first_restore());
        assert_eq!(again.seen(), Some(&names(&["2"])));
    }

    /// Without a profile the window manager is not connected to. One that is met only when a
    /// profile comes on screen was not used with it before.
    #[test]
    fn a_profile_that_comes_on_screen_later_adopts_nothing() {
        let mut sightings = Sightings::new(None);
        sightings.show(None);
        sightings.show(Some("docked"));
        sightings.meet(process(7, 1), OLD);
        assert_eq!(sightings.seen(), Some(&names(&[])));
        assert!(sightings.is_first_restore());
        // Another one met while it is on screen was.
        sightings.meet(process(8, 2), OLD);
        assert_eq!(sightings.seen(), None);
    }

    /// The names, each with whether it has the focus and a window.
    fn state(workspaces: &[(&str, bool, bool)]) -> WmState {
        let output = ConnectorName::new("DP-1");
        WmState {
            workspaces: workspaces
                .iter()
                .map(|(name, focused, _)| WorkspaceState {
                    name: (*name).to_owned(),
                    output: output.clone(),
                    visible: true,
                    focused: *focused,
                })
                .collect(),
            windows: workspaces
                .iter()
                .filter(|(.., window)| *window)
                .map(|(name, ..)| Window {
                    id: WindowId {
                        container: ContainerId::new(1),
                        x11: X11WindowId::new(1),
                    },
                    class: None,
                    instance: None,
                    workspace: (*name).to_owned(),
                })
                .collect(),
        }
    }

    const ONE: (&str, bool, bool) = ("1", true, true);

    /// Whether `2` is still new after the looks `looks`, in the last of which it is gone.
    fn unused_after(looks: &[&[(&str, bool, bool)]], between: fn(&mut Sightings)) -> bool {
        let mut sightings = Sightings::new(None);
        sightings.meet(process(7, 1), YOUNG);
        sightings.restored();
        for (n, look) in looks.iter().enumerate() {
            if n == 1 {
                between(&mut sightings);
            }
            let state = state(look);
            sightings.look(&state, &WmSnapshot::default());
            sightings.saw(look.iter().map(|(name, ..)| *name));
            sightings.forget_unused(&state);
        }
        !sightings.seen().unwrap().contains("2")
    }

    #[test]
    fn a_workspace_counts_as_used_unless_every_look_shows_that_it_was_not() {
        const IDLE: (&str, bool, bool) = ("2", false, false);
        let nothing = |_: &mut Sightings| {};
        assert!(unused_after(&[&[ONE, IDLE], &[ONE]], nothing));
        assert!(unused_after(&[&[ONE], &[ONE, IDLE], &[ONE]], nothing));
        // It had the focus, at the start or later, or a window.
        let focused = ("2", true, false);
        let window = ("2", false, true);
        assert!(!unused_after(&[&[focused], &[ONE]], nothing));
        for used in [focused, window] {
            let looks: [&[_]; 4] = [&[ONE, IDLE], &[used], &[ONE, IDLE], &[ONE]];
            assert!(!unused_after(&looks, nothing), "{used:?}");
        }
        // Something was missed, while it was there or before it came.
        let looks: [&[_]; 3] = [&[ONE, IDLE], &[ONE, IDLE], &[ONE]];
        assert!(!unused_after(&looks, Sightings::missed));
        assert!(!unused_after(
            &[&[ONE], &[ONE, IDLE], &[ONE]],
            Sightings::restored
        ));
        // Used and closed before the window manager made it again.
        let looks: [&[_]; 5] = [&[ONE], &[ONE, window], &[ONE], &[ONE, IDLE], &[ONE]];
        assert!(!unused_after(&looks, nothing));
    }

    /// Where the window manager made it is not remembered.
    #[test]
    fn an_unused_workspace_leaves_the_remembered_place_as_it_was() {
        let external: MonitorId = format!("edid:{}", "a".repeat(64)).parse().unwrap();
        let place = |name: &str, monitor: &MonitorId| WorkspacePlace {
            name: name.to_owned(),
            monitor: monitor.clone(),
        };
        let before = WmSnapshot {
            gone: vec![place("2", &external)],
            ..WmSnapshot::default()
        };
        let mut sightings = Sightings::new(None);
        sightings.meet(process(7, 1), YOUNG);
        let made = state(&[ONE, ("2", false, false), ("3", false, false)]);
        sightings.look(&made, &before);
        let recorded = WmSnapshot {
            workspaces: ["1", "2", "3"]
                .map(|name| WorkspaceSnapshot {
                    name: name.to_owned(),
                    monitor: MonitorId::Internal,
                    visible: false,
                    focused: false,
                })
                .into(),
            ..WmSnapshot::default()
        };
        assert_eq!(sightings.without_unused(&made, &recorded), recorded);
        let without = sightings.without_unused(&state(&[ONE]), &recorded);
        assert_eq!(without.workspaces, recorded.workspaces[..1]);
        assert_eq!(without.gone, before.gone);
    }
}
