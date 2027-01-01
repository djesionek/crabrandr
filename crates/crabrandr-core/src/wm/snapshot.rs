//! Snapshot tracking with the output guard (R-WM-1, R-WM-2).
//!
//! While a profile is active, every workspace or window change gives the daemon a new
//! [`WmState`]. [`SnapshotTracker::update`] decides whether that state may replace the
//! profile's [`WmSnapshot`]. Its guard takes a state only while the window manager's outputs
//! are exactly the outputs the active profile turns on. When an output disappears, i3 moves
//! its workspaces to the outputs that remain; that evacuated arrangement must not overwrite
//! the snapshot, or the restore after re-plugging would have nothing to put back.
//!
//! The guard judges a single moment. When an output drops out and comes back before the
//! daemon looks, i3's outputs match the profile again while the workspaces are still
//! evacuated. [`SnapshotTracker`] therefore latches the guard: it suspends updates on every
//! output change, setup change and apply, says when a restore is due, and resumes only once
//! a restore has put the snapshot's arrangement back (R-WM-2, R-WM-3). The guard is not
//! public, so nothing can record a state past the latch.
//!
//! The tracker is pure: the daemon queries the window manager and the display backend,
//! hands the results in and keeps what comes back. It also states what the daemon must
//! deliver before an update: see [Reading the state](SnapshotTracker#reading-the-state).

use std::collections::BTreeSet;

use super::{
    CommandOutcome, WmError, WmEvent, WmOutput, WmSnapshot, WmState, WorkspacePlace,
    WorkspaceSnapshot,
};
use crate::model::{ConnectorName, Layout, MonitorId, Position, Setup};

/// How many workspaces that do not exist at the moment a snapshot remembers (R-WM-8).
pub const MAX_GONE: usize = 100;

/// What [`SnapshotTracker::update`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotUpdate {
    /// The state is the profile's and differs from the previous snapshot: keep this one.
    Updated(WmSnapshot),
    /// The state is the profile's and gives the same snapshot as before.
    Unchanged,
    /// The state may not be recorded for the profile; the previous snapshot stays.
    Ignored(IgnoreReason),
}

/// Why a window manager state was not recorded (R-WM-2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IgnoreReason {
    /// The [`SnapshotTracker`] is suspended: the outputs, the setup or the layout changed
    /// and no restore has completed since.
    AwaitingRestore,
    /// The tracker was suspended or a restore finished after the state was read: the state
    /// may show an output change the tracker had not yet heard of, or the arrangement a
    /// restore has changed since.
    StaleRead,
    /// A monitor the profile turns on is not in the current setup: the setup has changed
    /// and the profile is no longer the one that fits it.
    ProfileMonitorNotConnected(MonitorId),
    /// The profile turns no monitor on, so there is no arrangement to record.
    NoProfileOutputs,
    /// The outputs the window manager places workspaces on are not the profile's.
    OutputsDiffer {
        /// Connectors of the monitors the profile turns on, mirrored ones included.
        profile: BTreeSet<ConnectorName>,
        /// Connectors the window manager reports as active.
        active: BTreeSet<ConnectorName>,
    },
    /// A workspace is on an output the profile does not turn on. The window manager's
    /// output list and its workspaces were read at different moments, around an output
    /// change.
    WorkspaceOffProfile {
        workspace: String,
        output: ConnectorName,
    },
    /// An output of the profile shows no workspace, as when the window manager has already
    /// moved its workspaces away but its output list was read before that.
    OutputWithoutWorkspace(ConnectorName),
}

/// The guard of [`SnapshotTracker::update`], without the latch (R-WM-1, R-WM-2).
///
/// Crate-private: the guard only sees the moment it is called, and a monitor that drops out
/// and comes back before the caller looks leaves the outputs matching and the workspaces
/// evacuated, which passes. Only the tracker may call it.
pub(crate) fn update_snapshot(
    previous: &WmSnapshot,
    outputs: &[WmOutput],
    state: &WmState,
    setup: &Setup,
    profile: &Layout,
) -> SnapshotUpdate {
    match snapshot_of(outputs, state, setup, profile) {
        Err(reason) => SnapshotUpdate::Ignored(reason),
        Ok(mut snapshot) => {
            snapshot.gone = gone(previous, &snapshot.workspaces);
            if &snapshot == previous {
                SnapshotUpdate::Unchanged
            } else {
                SnapshotUpdate::Updated(snapshot)
            }
        }
    }
}

/// The places to remember next to the workspaces `now` there: those of `previous` that are
/// not among them, the newest [`MAX_GONE`].
fn gone(previous: &WmSnapshot, now: &[WorkspaceSnapshot]) -> Vec<WorkspacePlace> {
    let just_gone = previous.workspaces.iter().map(|w| WorkspacePlace {
        name: w.name.clone(),
        monitor: w.monitor.clone(),
    });
    let mut gone: Vec<WorkspacePlace> = previous
        .gone
        .iter()
        .cloned()
        .chain(just_gone)
        .filter(|place| !now.iter().any(|w| w.name == place.name))
        .collect();
    gone.drain(..gone.len().saturating_sub(MAX_GONE));
    gone
}

/// The latch over the output guard (R-WM-2): whether the arrangement i3 shows may still be
/// the user's, or may be one i3 made by itself.
///
/// When an output disappears, i3 moves its workspaces to the outputs that remain. If the
/// output comes back before the daemon looks (a dock that flickers within the debounce,
/// a monitor that returns on another connector), or while an apply waits for its restore,
/// i3's outputs match the profile again and the evacuated arrangement passes the guard.
/// The tracker therefore suspends updates whenever the arrangement may have been changed
/// for the user:
///
/// - on [`WmEvent::OutputsChanged`], and on [`WmEvent::Resync`] because the missed events
///   may include an output change, through [`on_wm_event`](Self::on_wm_event);
/// - on every change the display backend reports, as it arrives and before the debounce
///   settles, through [`on_setup_change`](Self::on_setup_change);
/// - before every apply touches the display, through [`on_apply`](Self::on_apply).
///
/// While suspended, [`restore_due`](Self::restore_due) tells the daemon when to restore
/// (R-WM-3) and hands out a [`RestoreTicket`] for that restore. The tracker resumes when
/// [`finish_restore`](Self::finish_restore) takes the ticket back with the restore's
/// result, provided the restore ran to the end and, since the ticket was issued, nothing
/// suspended the tracker and no other restore finished. A restore that began earlier was
/// planned for an arrangement that has changed since, and does not count; one cut off
/// because the window manager could not be reached does not count either, so a
/// half-restored arrangement is never recorded. Only a due restore yields a ticket, so
/// nothing else can resume the tracker. For restores that overlap, see "Overlapping
/// restores" under [`finish_restore`](Self::finish_restore).
///
/// A new tracker is suspended, so the daemon restores before it first tracks.
///
/// # Reading the state
///
/// i3 sends its workspace events for an evacuation before its output event, and the
/// daemon reads the state when it handles an event, not as it was when the event was sent.
/// After an output drops out and comes back, the first evacuation event can therefore meet
/// a state that is already back to the profile's outputs, with the workspaces still
/// evacuated, while the output events that will suspend the tracker are still queued. A
/// state read while the tracker is suspended can be the same evacuated arrangement, and a
/// restore may replace it before the update is applied. To keep such states out:
///
/// 1. take a [`ReadTicket`] with [`begin_read`](Self::begin_read) before reading the
///    outputs and the state;
/// 2. before passing them to [`update`](Self::update), hand every event the window manager
///    sent before the read to [`on_wm_event`](Self::on_wm_event), and every display change
///    received by then to [`on_setup_change`](Self::on_setup_change). For i3 this needs a
///    barrier, such as a tick event sent after the read: once it arrives, every earlier
///    event has been delivered;
/// 3. pass the ticket to [`update`](Self::update). Any suspension or finished restore
///    since the ticket was issued invalidates it, and the state is ignored.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotTracker {
    /// Advanced on every suspension and every finished restore, so that a ticket tells
    /// whether either happened after it was issued.
    generation: u64,
    tracking: bool,
    /// The window manager announced a restart while tracking, and nothing but missed
    /// events has suspended since.
    restarted: bool,
}

/// Taken before the window manager's state is read; see [`SnapshotTracker::begin_read`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "pass the ticket to update with the state read after it"]
pub struct ReadTicket(u64);

/// Proof that a due restore began at a given point; see [`SnapshotTracker::restore_due`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "run the restore, then hand the ticket back to finish_restore"]
pub struct RestoreTicket(u64);

impl SnapshotTracker {
    /// A suspended tracker: nothing is recorded until a restore has finished.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether [`update`](Self::update) currently passes states to the guard.
    pub fn is_tracking(&self) -> bool {
        self.tracking
    }

    /// Whether the tracker is suspended only because the window manager restarted in
    /// place: it announced the restart while updates were on, and since then nothing has
    /// suspended but the events missed over it. The restart alone is no reason to move
    /// anything (R-WM-4), so the daemon then finishes the due restore without commands.
    pub fn only_restarted(&self) -> bool {
        !self.tracking && self.restarted
    }

    /// Takes note of a window manager event. [`WmEvent::OutputsChanged`] and
    /// [`WmEvent::Resync`] suspend, [`WmEvent::Restarting`] is remembered for
    /// [`only_restarted`](Self::only_restarted); other events change nothing here.
    pub fn on_wm_event(&mut self, event: WmEvent) {
        match event {
            WmEvent::OutputsChanged => self.suspend_for_change(),
            WmEvent::Resync => self.suspend(),
            WmEvent::Restarting => self.restarted |= self.tracking,
            _ => {}
        }
    }

    /// Suspends: the display backend reported a change. Call it for every change as it
    /// arrives, not only when the debounce settles, and also when the burst ends in the
    /// setup it started from.
    pub fn on_setup_change(&mut self) {
        self.suspend_for_change();
    }

    /// Suspends: a layout is about to be applied.
    pub fn on_apply(&mut self) {
        self.suspend_for_change();
    }

    /// Whether the active profile's snapshot should be restored now (R-WM-3), and if so the
    /// ticket for that restore: the tracker is suspended, the display has settled, a
    /// profile is active, and the window manager is reachable and reports that profile's
    /// outputs as active.
    ///
    /// - `display_settled`: no display change is waiting for the debounce.
    /// - `setup`: the current setup.
    /// - `profile`: the active profile's layout, or `None` if no profile is active.
    /// - `wm_outputs`: the window manager's outputs, or `None` if it cannot be reached.
    ///
    /// The profile's outputs are active under the same rule the guard of
    /// [`update`](Self::update) applies, mirrored monitors included. Whether a layout had
    /// to be applied does not matter. The daemon asks again whenever one of these may have
    /// changed: when the debounce settles, after an apply, on window manager events and
    /// when it connects to the window manager. The answer stays `Some` until a restore has
    /// finished. Run the restore, then hand the ticket to
    /// [`finish_restore`](Self::finish_restore) with its result.
    pub fn restore_due(
        &self,
        display_settled: bool,
        setup: &Setup,
        profile: Option<&Layout>,
        wm_outputs: Option<&[WmOutput]>,
    ) -> Option<RestoreTicket> {
        match (self.tracking, display_settled, profile, wm_outputs) {
            (false, true, Some(profile), Some(outputs)) => {
                profile_outputs_active(outputs, setup, profile)
                    .ok()
                    .map(|_| RestoreTicket(self.generation))
            }
            _ => None,
        }
    }

    /// Ends a restore and resumes tracking if it ran to the end and, since `ticket` was
    /// issued, nothing suspended the tracker and no other restore finished. Returns whether
    /// tracking resumed.
    ///
    /// `executed` is what [`WmIntegration::execute`](super::WmIntegration::execute)
    /// returned for the restore's commands; a restore with nothing to do passes `Ok` with
    /// no outcomes. Single failed commands, as for a workspace or window that is gone
    /// (R-WM-4), still count as run, and so do restore parts that are switched off
    /// (R-WM-5). An `Err` means the window manager could not be reached and some commands
    /// may not have run: the arrangement may be half restored, so the tracker stays
    /// suspended and [`restore_due`](Self::restore_due) asks for the restore again.
    ///
    /// Every finished restore, whether it ran or was cut off and whether it resumes
    /// tracking or not, invalidates every [`ReadTicket`] and [`RestoreTicket`] issued
    /// before it: a state read earlier may show the arrangement the restore has just
    /// changed.
    ///
    /// # Overlapping restores
    ///
    /// [`restore_due`](Self::restore_due) keeps handing out tickets until a restore has
    /// finished, so the daemon should run one restore at a time. If restores overlap
    /// anyway, the first to finish decides: if it ran, tracking resumes; if it was cut
    /// off, the others no longer resume either and the next call to
    /// [`restore_due`](Self::restore_due) asks for a new restore. Each later one still
    /// invalidates the states read before it ended, so a state read between two finishing
    /// restores is never recorded.
    pub fn finish_restore(
        &mut self,
        ticket: RestoreTicket,
        executed: &Result<Vec<CommandOutcome>, WmError>,
    ) -> bool {
        let resumed = executed.is_ok() && ticket.0 == self.generation;
        self.generation = self.generation.wrapping_add(1);
        if resumed {
            self.tracking = true;
            self.restarted = false;
        }
        resumed
    }

    /// Starts reading the window manager's outputs and state for [`update`](Self::update).
    /// Take the ticket before the read; see [Reading the state](Self#reading-the-state).
    pub fn begin_read(&self) -> ReadTicket {
        ReadTicket(self.generation)
    }

    /// Decides whether `state`, read after `ticket` was issued, replaces the snapshot
    /// `previous` of the active profile (R-WM-1, R-WM-2).
    ///
    /// Ignored with [`IgnoreReason::AwaitingRestore`] while suspended, and with
    /// [`IgnoreReason::StaleRead`] when the tracker was suspended or a restore finished
    /// after `ticket` was issued. The caller must have handed every window manager event sent
    /// before the read to [`on_wm_event`](Self::on_wm_event) first; see
    /// [Reading the state](Self#reading-the-state).
    ///
    /// Otherwise the guard decides. `outputs` and `state` are what the window manager
    /// reports; `setup` is the current setup and `profile` the active profile's layout.
    /// The state is recorded only when all of these hold:
    ///
    /// - every monitor `profile` turns on is connected in `setup`;
    /// - the window manager's active outputs are exactly those monitors' connectors, except
    ///   that monitors the profile places at the same position mirror each other, and of
    ///   their outputs exactly one is active: i3 keeps only one output of them;
    /// - every workspace is on an active output, and each active output shows a workspace.
    ///
    /// The last rule covers a window manager whose output list and workspaces were queried
    /// on either side of an output change: a stale output list then still matches, but the
    /// workspaces already show the evacuation.
    ///
    /// In the snapshot each workspace is placed on the monitor its connector carries in
    /// `setup`, so that a monitor that comes back on another connector still gets its
    /// workspaces (SPEC §7 case 2). A workspace of `previous` that is not in `state` is kept
    /// with its monitor in [`WmSnapshot::gone`] (R-WM-8). When monitors mirror each other, the workspaces are
    /// placed on the monitor whose output the window manager kept active. Windows are kept
    /// as reported.
    pub fn update(
        &self,
        ticket: ReadTicket,
        previous: &WmSnapshot,
        outputs: &[WmOutput],
        state: &WmState,
        setup: &Setup,
        profile: &Layout,
    ) -> SnapshotUpdate {
        if !self.tracking {
            SnapshotUpdate::Ignored(IgnoreReason::AwaitingRestore)
        } else if ticket.0 != self.generation {
            SnapshotUpdate::Ignored(IgnoreReason::StaleRead)
        } else {
            update_snapshot(previous, outputs, state, setup, profile)
        }
    }

    /// Suspends for a change that may have rearranged the windows.
    fn suspend_for_change(&mut self) {
        self.restarted = false;
        self.suspend();
    }

    fn suspend(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.tracking = false;
    }
}

/// The snapshot `state` gives for `profile`, or why it may not be taken.
fn snapshot_of(
    outputs: &[WmOutput],
    state: &WmState,
    setup: &Setup,
    profile: &Layout,
) -> Result<WmSnapshot, IgnoreReason> {
    let active = profile_outputs_active(outputs, setup, profile)?;

    let mut workspaces = Vec::with_capacity(state.workspaces.len());
    for workspace in &state.workspaces {
        let monitor = active
            .contains(&workspace.output)
            .then(|| setup.monitor_of(&workspace.output))
            .flatten()
            .ok_or_else(|| IgnoreReason::WorkspaceOffProfile {
                workspace: workspace.name.clone(),
                output: workspace.output.clone(),
            })?;
        workspaces.push(WorkspaceSnapshot {
            name: workspace.name.clone(),
            monitor: monitor.clone(),
            visible: workspace.visible,
            focused: workspace.focused,
        });
    }

    if let Some(bare) = active.iter().find(|connector| {
        !state
            .workspaces
            .iter()
            .any(|workspace| workspace.visible && &workspace.output == *connector)
    }) {
        return Err(IgnoreReason::OutputWithoutWorkspace(bare.clone()));
    }

    Ok(WmSnapshot {
        workspaces,
        windows: state.windows.clone(),
        gone: Vec::new(),
    })
}

/// The window manager's active outputs, if they are the ones `profile` turns on in `setup`:
/// one connector per enabled monitor, except that monitors placed at the same position
/// mirror each other and i3 keeps only one output of them active.
fn profile_outputs_active(
    outputs: &[WmOutput],
    setup: &Setup,
    profile: &Layout,
) -> Result<BTreeSet<ConnectorName>, IgnoreReason> {
    // The connectors the profile turns on, grouped by position: a group holds the outputs
    // of monitors that mirror each other.
    let mut connectors = BTreeSet::new();
    let mut groups: Vec<(Position, BTreeSet<ConnectorName>)> = Vec::new();
    for (monitor, config) in &profile.outputs {
        let Some(settings) = config.settings() else {
            continue;
        };
        let connector = setup
            .connector_of(monitor)
            .ok_or_else(|| IgnoreReason::ProfileMonitorNotConnected(monitor.clone()))?;
        connectors.insert(connector.clone());
        match groups.iter_mut().find(|(at, _)| *at == settings.position) {
            Some((_, group)) => {
                group.insert(connector.clone());
            }
            None => groups.push((settings.position, [connector.clone()].into())),
        }
    }
    if groups.is_empty() {
        return Err(IgnoreReason::NoProfileOutputs);
    }

    let active: BTreeSet<ConnectorName> = outputs
        .iter()
        .filter(|output| output.active)
        .map(|output| output.name.clone())
        .collect();
    let one_active_per_group = groups
        .iter()
        .all(|(_, group)| group.intersection(&active).count() == 1);
    if !active.is_subset(&connectors) || !one_active_per_group {
        return Err(IgnoreReason::OutputsDiffer {
            profile: connectors,
            active,
        });
    }
    Ok(active)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        LidState, OutputConfig, OutputSettings, Position, Reflection, RequestedMode, Rotation,
        Scale,
    };
    use crate::wm::fake::{Call, FakeWm};
    use crate::wm::{
        ContainerId, Window, WindowId, WmCommand, WmIntegration, WorkspaceState, X11WindowId,
    };

    const PANEL: &str = "eDP-1";
    const DOCK: &str = "DP-1";

    fn external() -> MonitorId {
        format!("edid:{}", "a".repeat(64)).parse().unwrap()
    }

    fn connector(name: &str) -> ConnectorName {
        ConnectorName::new(name)
    }

    fn enabled(x: i32) -> OutputConfig {
        OutputConfig::Enabled(OutputSettings {
            mode: RequestedMode {
                width: 1920,
                height: 1080,
                refresh: None,
                interlaced: false,
            },
            position: Position { x, y: 0 },
            rotation: Rotation::Normal,
            reflection: Reflection::Normal,
            scale: Scale::ONE,
            primary: x == 0,
        })
    }

    /// Panel on the left, external monitor on the right.
    fn docked_profile() -> Layout {
        Layout {
            outputs: [
                (MonitorId::Internal, enabled(0)),
                (external(), enabled(1920)),
            ]
            .into(),
        }
    }

    fn laptop_profile() -> Layout {
        Layout {
            outputs: [(MonitorId::Internal, enabled(0))].into(),
        }
    }

    fn docked_setup() -> Setup {
        Setup::new(
            [
                (MonitorId::Internal, connector(PANEL)),
                (external(), connector(DOCK)),
            ],
            Some(LidState::Open),
        )
        .unwrap()
    }

    fn laptop_setup() -> Setup {
        Setup::new(
            [(MonitorId::Internal, connector(PANEL))],
            Some(LidState::Open),
        )
        .unwrap()
    }

    fn outputs(active: &[&str], inactive: &[&str]) -> Vec<WmOutput> {
        let output = |name: &&str, active| WmOutput {
            name: connector(name),
            active,
        };
        active
            .iter()
            .map(|name| output(name, true))
            .chain(inactive.iter().map(|name| output(name, false)))
            .collect()
    }

    /// Workspace `name` on `output`; `shown` is "visible" or "focused" or "".
    fn ws(name: &str, output: &str, shown: &str) -> WorkspaceState {
        WorkspaceState {
            name: name.to_owned(),
            output: connector(output),
            visible: !shown.is_empty(),
            focused: shown == "focused",
        }
    }

    fn window(id: i64, class: &str, workspace: &str) -> Window {
        Window {
            id: WindowId {
                container: ContainerId::new(id),
                x11: X11WindowId::new(0x0040_0000 + id as u32),
            },
            class: Some(class.to_owned()),
            instance: Some(class.to_lowercase()),
            workspace: workspace.to_owned(),
        }
    }

    fn windows() -> Vec<Window> {
        vec![
            window(1, "Alacritty", "1"),
            window(2, "Firefox", "3"),
            window(3, "Code", "4"),
        ]
    }

    fn state(workspaces: Vec<WorkspaceState>) -> WmState {
        WmState {
            workspaces,
            windows: windows(),
        }
    }

    /// Docked, workspace 3 focused on the external monitor.
    fn docked_state() -> WmState {
        state(vec![
            ws("1", PANEL, "visible"),
            ws("2", PANEL, ""),
            ws("3", DOCK, "focused"),
            ws("4", DOCK, ""),
        ])
    }

    fn snap(name: &str, monitor: MonitorId, shown: &str) -> WorkspaceSnapshot {
        WorkspaceSnapshot {
            name: name.to_owned(),
            monitor,
            visible: !shown.is_empty(),
            focused: shown == "focused",
        }
    }

    fn update(previous: &WmSnapshot, outputs: &[WmOutput], state: &WmState) -> SnapshotUpdate {
        update_snapshot(previous, outputs, state, &docked_setup(), &docked_profile())
    }

    #[test]
    fn records_workspaces_on_monitors_and_windows_as_reported() {
        let result = update(
            &WmSnapshot::default(),
            &outputs(&[PANEL, DOCK], &[]),
            &docked_state(),
        );
        assert_eq!(
            result,
            SnapshotUpdate::Updated(WmSnapshot {
                workspaces: vec![
                    snap("1", MonitorId::Internal, "visible"),
                    snap("2", MonitorId::Internal, ""),
                    snap("3", external(), "focused"),
                    snap("4", external(), ""),
                ],
                windows: windows(),
                gone: Vec::new(),
            })
        );
    }

    #[test]
    fn same_state_twice_is_unchanged() {
        let outputs = outputs(&[PANEL, DOCK], &[]);
        let SnapshotUpdate::Updated(first) =
            update(&WmSnapshot::default(), &outputs, &docked_state())
        else {
            panic!("first state was not recorded");
        };
        assert_eq!(
            update(&first, &outputs, &docked_state()),
            SnapshotUpdate::Unchanged
        );
    }

    fn recorded(previous: &WmSnapshot, state: &WmState) -> WmSnapshot {
        match update(previous, &outputs(&[PANEL, DOCK], &[]), state) {
            SnapshotUpdate::Updated(snapshot) => snapshot,
            other => panic!("not recorded: {other:?}"),
        }
    }

    fn places(snapshot: &WmSnapshot) -> Vec<(&str, &MonitorId)> {
        snapshot
            .gone
            .iter()
            .map(|place| (place.name.as_str(), &place.monitor))
            .collect()
    }

    #[test]
    fn a_workspace_that_goes_is_remembered_with_its_last_monitor() {
        let there = recorded(&WmSnapshot::default(), &docked_state());
        assert_eq!(places(&there), []);

        // `2` and `4` closed; `4` later than `2`.
        let mut state = docked_state();
        state.workspaces.remove(1);
        let without_2 = recorded(&there, &state);
        state.workspaces.pop();
        let without_4 = recorded(&without_2, &state);
        let external = external();
        assert_eq!(
            places(&without_4),
            [("2", &MonitorId::Internal), ("4", &external)]
        );
        assert_eq!(
            update(&without_4, &outputs(&[PANEL, DOCK], &[]), &state),
            SnapshotUpdate::Unchanged
        );

        // `2` is back, on the other monitor, and goes again.
        let closed = state.clone();
        state.workspaces.push(ws("2", DOCK, ""));
        let back = recorded(&without_4, &state);
        assert_eq!(places(&back), [("4", &external)]);
        let again = recorded(&back, &closed);
        assert_eq!(places(&again), [("4", &external), ("2", &external)]);
    }

    #[test]
    fn an_evacuated_arrangement_changes_no_remembered_place() {
        let mut previous = recorded(&WmSnapshot::default(), &docked_state());
        previous.gone.push(WorkspacePlace {
            name: "9".to_owned(),
            monitor: external(),
        });
        let evacuated = state(vec![ws("3", PANEL, "focused"), ws("9", PANEL, "")]);
        let result = update(&previous, &outputs(&[PANEL], &[DOCK]), &evacuated);
        assert!(matches!(result, SnapshotUpdate::Ignored(_)), "{result:?}");
    }

    #[test]
    fn the_workspaces_gone_longest_are_forgotten_first() {
        let mut previous = recorded(&WmSnapshot::default(), &docked_state());
        previous.gone = (0..MAX_GONE)
            .map(|n| WorkspacePlace {
                name: format!("old {n}"),
                monitor: external(),
            })
            .collect();
        let mut state = docked_state();
        state.workspaces.pop();
        let next = recorded(&previous, &state);
        assert_eq!(next.gone.len(), MAX_GONE);
        assert_eq!(next.gone[0].name, "old 1");
        assert_eq!(next.gone[MAX_GONE - 1].name, "4");
    }

    #[test]
    fn follows_the_monitor_when_it_comes_back_on_another_connector() {
        let setup = Setup::new(
            [
                (MonitorId::Internal, connector(PANEL)),
                (external(), connector("HDMI-1")),
            ],
            None,
        )
        .unwrap();
        let state = state(vec![
            ws("1", PANEL, "focused"),
            ws("3", "HDMI-1", "visible"),
        ]);
        let result = update_snapshot(
            &WmSnapshot::default(),
            &outputs(&[PANEL, "HDMI-1"], &[DOCK]),
            &state,
            &setup,
            &docked_profile(),
        );
        let SnapshotUpdate::Updated(snapshot) = result else {
            panic!("not recorded: {result:?}");
        };
        assert_eq!(
            snapshot.workspaces,
            [
                snap("1", MonitorId::Internal, "focused"),
                snap("3", external(), "visible"),
            ]
        );
    }

    #[test]
    fn inactive_outputs_do_not_count() {
        // i3 lists disconnected and disabled outputs as inactive; only active ones count.
        let result = update(
            &WmSnapshot::default(),
            &outputs(&[PANEL, DOCK], &["HDMI-1", "xroot-0"]),
            &docked_state(),
        );
        assert!(matches!(result, SnapshotUpdate::Updated(_)), "{result:?}");
    }

    #[test]
    fn disabled_profile_monitor_must_be_inactive() {
        // Lid closed while docked: the profile turns the panel off.
        let mut profile = docked_profile();
        profile
            .outputs
            .insert(MonitorId::Internal, OutputConfig::Disabled);
        let state = state(vec![ws("3", DOCK, "focused")]);

        let matching = update_snapshot(
            &WmSnapshot::default(),
            &outputs(&[DOCK], &[PANEL]),
            &state,
            &docked_setup(),
            &profile,
        );
        assert!(
            matches!(matching, SnapshotUpdate::Updated(_)),
            "{matching:?}"
        );

        let panel_still_on = update_snapshot(
            &WmSnapshot::default(),
            &outputs(&[PANEL, DOCK], &[]),
            &state,
            &docked_setup(),
            &profile,
        );
        assert_eq!(
            panel_still_on,
            SnapshotUpdate::Ignored(IgnoreReason::OutputsDiffer {
                profile: [connector(DOCK)].into(),
                active: [connector(PANEL), connector(DOCK)].into(),
            })
        );
    }

    #[test]
    fn mirrored_monitors_need_exactly_one_active_output() {
        // Both monitors at the origin mirror each other; i3 keeps only one output of them.
        let profile = Layout {
            outputs: [(MonitorId::Internal, enabled(0)), (external(), enabled(0))].into(),
        };
        let mirror = |outputs: &[WmOutput], on: &str| {
            update_snapshot(
                &WmSnapshot::default(),
                outputs,
                &state(vec![ws("1", on, "focused"), ws("2", on, "")]),
                &docked_setup(),
                &profile,
            )
        };

        let panel_kept = mirror(&outputs(&[PANEL], &[DOCK]), PANEL);
        let SnapshotUpdate::Updated(snapshot) = panel_kept else {
            panic!("not recorded: {panel_kept:?}");
        };
        assert_eq!(
            snapshot.workspaces,
            [
                snap("1", MonitorId::Internal, "focused"),
                snap("2", MonitorId::Internal, ""),
            ]
        );

        let dock_kept = mirror(&outputs(&[DOCK], &[PANEL]), DOCK);
        assert!(
            matches!(dock_kept, SnapshotUpdate::Updated(_)),
            "{dock_kept:?}"
        );

        for outputs in [outputs(&[PANEL, DOCK], &[]), outputs(&[], &[PANEL, DOCK])] {
            let result = mirror(&outputs, PANEL);
            assert!(
                matches!(
                    result,
                    SnapshotUpdate::Ignored(IgnoreReason::OutputsDiffer { .. })
                ),
                "{outputs:?}: {result:?}"
            );
        }
    }

    #[test]
    fn ignores_an_extra_active_output() {
        let result = update(
            &WmSnapshot::default(),
            &outputs(&[PANEL, DOCK, "HDMI-1"], &[]),
            &docked_state(),
        );
        assert!(
            matches!(
                result,
                SnapshotUpdate::Ignored(IgnoreReason::OutputsDiffer { .. })
            ),
            "{result:?}"
        );
    }

    #[test]
    fn ignores_a_workspace_on_an_output_outside_the_profile() {
        let mut state = docked_state();
        state.workspaces.push(ws("9", "HDMI-1", ""));
        let result = update(
            &WmSnapshot::default(),
            &outputs(&[PANEL, DOCK], &[]),
            &state,
        );
        assert_eq!(
            result,
            SnapshotUpdate::Ignored(IgnoreReason::WorkspaceOffProfile {
                workspace: "9".to_owned(),
                output: connector("HDMI-1"),
            })
        );
    }

    #[test]
    fn ignores_a_profile_without_enabled_monitors() {
        let profile = Layout {
            outputs: [(MonitorId::Internal, OutputConfig::Disabled)].into(),
        };
        let result = update_snapshot(
            &WmSnapshot::default(),
            &outputs(&[], &[PANEL]),
            &WmState::default(),
            &laptop_setup(),
            &profile,
        );
        assert_eq!(
            result,
            SnapshotUpdate::Ignored(IgnoreReason::NoProfileOutputs)
        );
    }

    /// What made the daemon look again.
    #[derive(Debug, Clone, Copy)]
    enum Cause {
        Wm(WmEvent),
        /// The display backend reported a change.
        SetupChange,
    }

    /// One step of a recorded output change: the cause, and what the daemon read from the
    /// display backend and the window manager in response.
    struct Step {
        cause: Cause,
        setup: Setup,
        outputs: Vec<WmOutput>,
        state: WmState,
    }

    /// Workspaces after i3 moved 3 and 4 from the unplugged monitor to the panel. The
    /// panel keeps showing workspace 1; i3 focuses it, as the focused workspace went away.
    fn evacuated_workspaces() -> Vec<WorkspaceState> {
        vec![
            ws("1", PANEL, "focused"),
            ws("2", PANEL, ""),
            ws("3", PANEL, ""),
            ws("4", PANEL, ""),
        ]
    }

    /// The external monitor of the docked profile is unplugged while workspace 4 is
    /// focused on it. The steps are in the order the daemon handles them; the daemon only
    /// learns of the RandR change at step 5, after i3 has already reacted to it.
    fn unplug_sequence() -> Vec<Step> {
        let focused_4 = state(vec![
            ws("1", PANEL, "visible"),
            ws("2", PANEL, ""),
            ws("3", DOCK, ""),
            ws("4", DOCK, "focused"),
        ]);
        let mut evacuated = state(evacuated_workspaces());
        vec![
            // 0: docked and settled.
            Step {
                cause: Cause::Wm(WmEvent::WorkspacesChanged),
                setup: docked_setup(),
                outputs: outputs(&[PANEL, DOCK], &[]),
                state: docked_state(),
            },
            // 1: the user focuses workspace 4 on the external monitor.
            //    This is the arrangement the snapshot must keep.
            Step {
                cause: Cause::Wm(WmEvent::WorkspacesChanged),
                setup: docked_setup(),
                outputs: outputs(&[PANEL, DOCK], &[]),
                state: focused_4.clone(),
            },
            // 2: cable pulled. i3 handles the change in one go, moves workspaces 3 and 4
            //    to the panel and sends workspace events before its output event. The
            //    daemon was between its two queries for an earlier workspace event: it
            //    read the output list before i3 handled the change and the workspaces
            //    after.
            Step {
                cause: Cause::Wm(WmEvent::WorkspacesChanged),
                setup: docked_setup(),
                outputs: outputs(&[PANEL, DOCK], &[]),
                state: evacuated.clone(),
            },
            // 3: i3 announces that DP-1 is gone.
            Step {
                cause: Cause::Wm(WmEvent::OutputsChanged),
                setup: docked_setup(),
                outputs: outputs(&[PANEL], &[DOCK]),
                state: evacuated.clone(),
            },
            // 4: i3 moved the focus with the evacuated workspace.
            Step {
                cause: Cause::Wm(WmEvent::WindowsChanged),
                setup: docked_setup(),
                outputs: outputs(&[PANEL], &[DOCK]),
                state: evacuated.clone(),
            },
            // 5: the RandR change reaches the daemon. The
            //    docked profile is still the active one until the laptop profile has
            //    been applied.
            Step {
                cause: Cause::SetupChange,
                setup: laptop_setup(),
                outputs: outputs(&[PANEL], &[DOCK]),
                state: evacuated.clone(),
            },
            // 6: the user opens a window on the panel meanwhile.
            Step {
                cause: Cause::Wm(WmEvent::WindowsChanged),
                setup: laptop_setup(),
                outputs: outputs(&[PANEL], &[]),
                state: {
                    evacuated.windows.push(window(4, "Thunderbird", "1"));
                    evacuated
                },
            },
        ]
    }

    /// The snapshot after step 1 of [`unplug_sequence`].
    fn pre_unplug_snapshot() -> WmSnapshot {
        WmSnapshot {
            workspaces: vec![
                snap("1", MonitorId::Internal, "visible"),
                snap("2", MonitorId::Internal, ""),
                snap("3", external(), ""),
                snap("4", external(), "focused"),
            ],
            windows: windows(),
            gone: Vec::new(),
        }
    }

    /// Feeds `steps` to [`update_snapshot`] for `profile`, starting from `snapshot`, and
    /// returns the decisions and the snapshot kept at the end.
    fn replay(
        steps: &[Step],
        profile: &Layout,
        mut snapshot: WmSnapshot,
    ) -> (Vec<SnapshotUpdate>, WmSnapshot) {
        let mut decisions = Vec::new();
        for step in steps {
            let decision =
                update_snapshot(&snapshot, &step.outputs, &step.state, &step.setup, profile);
            if let SnapshotUpdate::Updated(next) = &decision {
                snapshot = next.clone();
            }
            decisions.push(decision);
        }
        (decisions, snapshot)
    }

    #[test]
    fn unplug_sequence_leaves_the_pre_unplug_snapshot_untouched() {
        let steps = unplug_sequence();
        let (decisions, snapshot) = replay(&steps, &docked_profile(), WmSnapshot::default());

        let pre_unplug = pre_unplug_snapshot();
        assert_eq!(decisions[1], SnapshotUpdate::Updated(pre_unplug.clone()));
        assert_eq!(snapshot, pre_unplug);

        assert_eq!(
            decisions[2],
            SnapshotUpdate::Ignored(IgnoreReason::OutputWithoutWorkspace(connector(DOCK)))
        );
        for decision in &decisions[3..5] {
            assert_eq!(
                decision,
                &SnapshotUpdate::Ignored(IgnoreReason::OutputsDiffer {
                    profile: [connector(PANEL), connector(DOCK)].into(),
                    active: [connector(PANEL)].into(),
                })
            );
        }
        for decision in &decisions[5..] {
            assert_eq!(
                decision,
                &SnapshotUpdate::Ignored(IgnoreReason::ProfileMonitorNotConnected(external()))
            );
        }
    }

    /// What a restore whose commands all ran returns from `execute`.
    fn ran() -> Result<Vec<CommandOutcome>, WmError> {
        Ok(vec![CommandOutcome::Succeeded])
    }

    /// The ticket [`SnapshotTracker::restore_due`] hands out docked, for the docked profile.
    fn due_restore(tracker: &SnapshotTracker) -> RestoreTicket {
        tracker
            .restore_due(
                true,
                &docked_setup(),
                Some(&docked_profile()),
                Some(&outputs(&[PANEL, DOCK], &[])),
            )
            .expect("restore due")
    }

    /// A tracker that has finished a restore, as after the daemon's start.
    fn tracking() -> SnapshotTracker {
        let mut tracker = SnapshotTracker::new();
        let ticket = due_restore(&tracker);
        assert!(tracker.finish_restore(ticket, &ran()));
        tracker
    }

    /// The snapshot taken docked, before anything happened.
    fn docked_snapshot() -> WmSnapshot {
        let tracker = tracking();
        let SnapshotUpdate::Updated(snapshot) = tracker.update(
            tracker.begin_read(),
            &WmSnapshot::default(),
            &outputs(&[PANEL, DOCK], &[]),
            &docked_state(),
            &docked_setup(),
            &docked_profile(),
        ) else {
            panic!("docked state not recorded");
        };
        snapshot
    }

    #[test]
    fn new_tracker_waits_for_a_restore() {
        let mut tracker = SnapshotTracker::new();
        assert!(!tracker.is_tracking());
        let docked = |tracker: &SnapshotTracker| {
            tracker.update(
                tracker.begin_read(),
                &WmSnapshot::default(),
                &outputs(&[PANEL, DOCK], &[]),
                &docked_state(),
                &docked_setup(),
                &docked_profile(),
            )
        };
        assert_eq!(
            docked(&tracker),
            SnapshotUpdate::Ignored(IgnoreReason::AwaitingRestore)
        );

        let ticket = due_restore(&tracker);
        assert!(tracker.finish_restore(ticket, &ran()));
        assert!(tracker.is_tracking());
        assert!(matches!(docked(&tracker), SnapshotUpdate::Updated(_)));
    }

    #[test]
    fn tracker_still_applies_the_guard() {
        let tracker = tracking();
        let result = tracker.update(
            tracker.begin_read(),
            &docked_snapshot(),
            &outputs(&[PANEL], &[DOCK]),
            &docked_state(),
            &docked_setup(),
            &docked_profile(),
        );
        assert!(
            matches!(
                result,
                SnapshotUpdate::Ignored(IgnoreReason::OutputsDiffer { .. })
            ),
            "{result:?}"
        );
    }

    #[test]
    fn output_events_setup_changes_and_applies_suspend() {
        type Suspend = fn(&mut SnapshotTracker);
        let suspensions: [(&str, Suspend); 4] = [
            ("output event", |t| t.on_wm_event(WmEvent::OutputsChanged)),
            ("resync", |t| t.on_wm_event(WmEvent::Resync)),
            ("setup change", SnapshotTracker::on_setup_change),
            ("apply", SnapshotTracker::on_apply),
        ];
        for (what, suspend) in suspensions {
            let mut tracker = tracking();
            suspend(&mut tracker);
            assert!(!tracker.is_tracking(), "{what}");
        }

        let mut tracker = tracking();
        for event in [
            WmEvent::WorkspacesChanged,
            WmEvent::WindowsChanged,
            WmEvent::Restarting,
            WmEvent::Exiting,
        ] {
            tracker.on_wm_event(event);
            assert!(tracker.is_tracking(), "{event:?}");
        }
    }

    #[test]
    fn restore_begun_before_a_suspension_does_not_resume() {
        // Profile A is restored; while its restore runs, the user applies profile B.
        let mut tracker = SnapshotTracker::new();
        let restore_a = due_restore(&tracker);
        tracker.on_apply();
        assert!(!tracker.finish_restore(restore_a, &ran()));
        assert!(!tracker.is_tracking());

        let restore_b = due_restore(&tracker);
        assert!(tracker.finish_restore(restore_b, &ran()));
        assert!(tracker.is_tracking());
    }

    #[test]
    fn quick_replug_keeps_the_snapshot() {
        // The external monitor drops out and comes back on DP-1 within the debounce. i3
        // sends, in this order: workspace events for moving 3 and 4 to the panel, the
        // output event for DP-1 going, a workspace event for workspace 5 on DP-1 and the
        // output event for DP-1 coming back. The daemon handles the first workspace event
        // when all of this has already happened: the state it reads has the profile's
        // outputs and the evacuated workspaces, and the output events are still queued.
        let mut workspaces = evacuated_workspaces();
        workspaces.push(ws("5", DOCK, "visible"));
        let replugged = state(workspaces);
        let docked_outputs = outputs(&[PANEL, DOCK], &[]);
        let snapshot = docked_snapshot();
        let queued_behind_the_read = [
            WmEvent::WorkspacesChanged,
            WmEvent::OutputsChanged,
            WmEvent::WorkspacesChanged,
            WmEvent::OutputsChanged,
        ];

        // The guard alone takes the state.
        assert!(matches!(
            update(&snapshot, &docked_outputs, &replugged),
            SnapshotUpdate::Updated(_)
        ));

        let mut tracker = tracking();
        tracker.on_wm_event(WmEvent::WorkspacesChanged);
        let read = tracker.begin_read();
        // `replugged` is read here. The barrier then delivers the events i3 sent before the
        // read, before the update is applied.
        for event in queued_behind_the_read {
            tracker.on_wm_event(event);
        }
        assert_eq!(
            tracker.update(
                read,
                &snapshot,
                &docked_outputs,
                &replugged,
                &docked_setup(),
                &docked_profile(),
            ),
            SnapshotUpdate::Ignored(IgnoreReason::AwaitingRestore)
        );

        // The debounce settles on the setup it started from; the docked profile is still
        // active, so the daemon restores it, and only then tracks again.
        tracker.on_setup_change();
        tracker.on_setup_change();
        let ticket = due_restore(&tracker);
        assert!(tracker.finish_restore(ticket, &ran()));
        assert_eq!(
            tracker.update(
                tracker.begin_read(),
                &snapshot,
                &docked_outputs,
                &docked_state(),
                &docked_setup(),
                &docked_profile()
            ),
            SnapshotUpdate::Unchanged
        );
    }

    #[test]
    fn without_the_barrier_the_evacuated_state_would_be_recorded() {
        // The caller contract, shown by breaking it: applying the update before the queued
        // output event has reached the tracker records the evacuated arrangement.
        let mut workspaces = evacuated_workspaces();
        workspaces.push(ws("5", DOCK, "visible"));
        let mut tracker = tracking();
        tracker.on_wm_event(WmEvent::WorkspacesChanged);
        let read = tracker.begin_read();
        let decision = tracker.update(
            read,
            &docked_snapshot(),
            &outputs(&[PANEL, DOCK], &[]),
            &state(workspaces),
            &docked_setup(),
            &docked_profile(),
        );
        assert!(
            matches!(decision, SnapshotUpdate::Updated(_)),
            "{decision:?}"
        );
    }

    #[test]
    fn read_before_a_suspension_is_stale_even_after_a_restore() {
        // The state is read, an output event suspends the tracker, and a restore finishes,
        // all before the update is applied: the state predates the restore.
        let mut tracker = tracking();
        let read = tracker.begin_read();
        tracker.on_wm_event(WmEvent::OutputsChanged);
        let ticket = due_restore(&tracker);
        assert!(tracker.finish_restore(ticket, &ran()));
        assert!(tracker.is_tracking());
        assert_eq!(
            tracker.update(
                read,
                &WmSnapshot::default(),
                &outputs(&[PANEL, DOCK], &[]),
                &docked_state(),
                &docked_setup(),
                &docked_profile(),
            ),
            SnapshotUpdate::Ignored(IgnoreReason::StaleRead)
        );
    }

    #[test]
    fn read_while_suspended_is_stale_after_the_restore() {
        // After an unplug and replug the tracker is suspended. The daemon handles a
        // workspace event and reads the evacuated state with the profile's outputs back;
        // the restore then runs and finishes before that update is applied. The state shows
        // the arrangement the restore has just replaced.
        let mut workspaces = evacuated_workspaces();
        workspaces.push(ws("5", DOCK, "visible"));
        let evacuated = state(workspaces);
        let docked_outputs = outputs(&[PANEL, DOCK], &[]);
        let snapshot = docked_snapshot();

        let mut tracker = tracking();
        tracker.on_wm_event(WmEvent::OutputsChanged);
        tracker.on_wm_event(WmEvent::WorkspacesChanged);
        let read = tracker.begin_read();
        let ticket = due_restore(&tracker);
        assert!(tracker.finish_restore(ticket, &ran()));
        assert!(tracker.is_tracking());
        assert_eq!(
            tracker.update(
                read,
                &snapshot,
                &docked_outputs,
                &evacuated,
                &docked_setup(),
                &docked_profile(),
            ),
            SnapshotUpdate::Ignored(IgnoreReason::StaleRead)
        );

        // A state read after the restore is taken.
        assert_eq!(
            tracker.update(
                tracker.begin_read(),
                &snapshot,
                &docked_outputs,
                &docked_state(),
                &docked_setup(),
                &docked_profile(),
            ),
            SnapshotUpdate::Unchanged
        );
    }

    #[test]
    fn a_due_restore_resumes_once() {
        // Two overlapping restores: the first to finish resumes. The second, finishing
        // while tracking, does not resume again, but a state read before it ended is
        // stale: its commands may have moved workspaces after the read.
        let mut tracker = SnapshotTracker::new();
        let first = due_restore(&tracker);
        let second = due_restore(&tracker);
        assert!(tracker.finish_restore(first, &ran()));
        let read = tracker.begin_read();
        assert!(!tracker.finish_restore(second, &ran()));
        assert!(tracker.is_tracking());
        let docked = |tracker: &SnapshotTracker, read| {
            tracker.update(
                read,
                &WmSnapshot::default(),
                &outputs(&[PANEL, DOCK], &[]),
                &docked_state(),
                &docked_setup(),
                &docked_profile(),
            )
        };
        assert_eq!(
            docked(&tracker, read),
            SnapshotUpdate::Ignored(IgnoreReason::StaleRead)
        );
        assert!(matches!(
            docked(&tracker, tracker.begin_read()),
            SnapshotUpdate::Updated(_)
        ));
        assert!(!due(&tracker, true, Some(&outputs(&[PANEL, DOCK], &[]))));
    }

    #[test]
    fn a_cut_off_restore_stops_an_overlapping_one_from_resuming() {
        let mut tracker = SnapshotTracker::new();
        let first = due_restore(&tracker);
        let second = due_restore(&tracker);
        let cut_off = Err(WmError::Connection("broken pipe".to_owned()));
        assert!(!tracker.finish_restore(first, &cut_off));
        assert!(!tracker.finish_restore(second, &ran()));
        assert!(!tracker.is_tracking());
        let third = due_restore(&tracker);
        assert!(tracker.finish_restore(third, &ran()));
    }

    /// One thing the daemon does, as [`every_ordering_keeps_stale_reads_out`] enumerates them.
    #[derive(Debug, Clone, Copy)]
    enum Op {
        /// An output event, setup change or apply.
        Suspend,
        /// `restore_due` hands out a ticket (only taken while one is due).
        BeginRestore,
        /// The restore with this ticket finishes: `true` ran, `false` was cut off. The same
        /// restore can finish again.
        FinishRestore(usize, bool),
        /// A read ticket is taken and the state read.
        Read,
        /// The update for this read is applied. The same read can be applied again.
        Update(usize),
    }

    /// What has happened so far in one ordering, with the time of each step.
    #[derive(Clone)]
    struct History {
        tracker: SnapshotTracker,
        now: usize,
        last_suspension: usize,
        last_finished_restore: Option<usize>,
        /// Whether tracking is on, by the rule of the spec and not by the tracker's
        /// counter: only a restore that ran and began after the last suspension and the
        /// last finished restore resumes it (R-WM-2).
        tracking: bool,
        /// Each restore's ticket and the time it began.
        restores: Vec<(RestoreTicket, usize)>,
        /// Each read's ticket and the time it was taken.
        reads: Vec<(ReadTicket, usize)>,
        steps: Vec<Op>,
    }

    /// The window manager's outputs, its state, the setup and the profile, all docked:
    /// every update the tracker lets through reaches the guard and is recorded.
    struct Docked {
        outputs: Vec<WmOutput>,
        state: WmState,
        setup: Setup,
        profile: Layout,
    }

    /// Runs every ordering of at most `depth` more steps after `history`. Returns how many
    /// updates were recorded, and checks each: no update records a state read before the
    /// last suspension or before the last finished restore.
    fn explore(history: &History, depth: usize, docked: &Docked) -> usize {
        if depth == 0 {
            return 0;
        }
        let mut next = vec![Op::Suspend, Op::Read];
        let due = history.tracker.restore_due(
            true,
            &docked.setup,
            Some(&docked.profile),
            Some(&docked.outputs),
        );
        if due.is_some() {
            next.push(Op::BeginRestore);
        }
        for i in 0..history.restores.len() {
            next.push(Op::FinishRestore(i, true));
            next.push(Op::FinishRestore(i, false));
        }
        next.extend((0..history.reads.len()).map(Op::Update));

        let mut recorded = 0;
        for op in next {
            let mut h = history.clone();
            h.now += 1;
            h.steps.push(op);
            match op {
                Op::Suspend => {
                    h.tracker.on_apply();
                    h.last_suspension = h.now;
                    h.tracking = false;
                }
                Op::BeginRestore => h.restores.push((due.unwrap(), h.now)),
                Op::FinishRestore(i, ran_to_the_end) => {
                    let executed = if ran_to_the_end {
                        ran()
                    } else {
                        Err(WmError::Connection("broken pipe".to_owned()))
                    };
                    let (ticket, began_at) = h.restores[i];
                    let resumes = ran_to_the_end
                        && began_at > h.last_suspension
                        && h.last_finished_restore.is_none_or(|f| began_at > f);
                    assert_eq!(
                        h.tracker.finish_restore(ticket, &executed),
                        resumes,
                        "{:?}",
                        h.steps
                    );
                    h.tracking |= resumes;
                    h.last_finished_restore = Some(h.now);
                }
                Op::Read => h.reads.push((h.tracker.begin_read(), h.now)),
                Op::Update(i) => {
                    let (ticket, read_at) = h.reads[i];
                    let decision = h.tracker.update(
                        ticket,
                        &WmSnapshot::default(),
                        &docked.outputs,
                        &docked.state,
                        &docked.setup,
                        &docked.profile,
                    );
                    match decision {
                        SnapshotUpdate::Updated(_) | SnapshotUpdate::Unchanged => {
                            assert!(
                                read_at > h.last_suspension
                                    && h.last_finished_restore.is_none_or(|f| read_at > f),
                                "stale read recorded: {:?}",
                                h.steps
                            );
                            recorded += 1;
                        }
                        SnapshotUpdate::Ignored(
                            IgnoreReason::AwaitingRestore | IgnoreReason::StaleRead,
                        ) => {}
                        other => panic!("{other:?} after {:?}", h.steps),
                    }
                }
            }
            assert_eq!(h.tracker.is_tracking(), h.tracking, "{:?}", h.steps);
            recorded += explore(&h, depth - 1, docked);
        }
        recorded
    }

    #[test]
    fn every_ordering_keeps_stale_reads_out() {
        // From a new tracker (suspended at time 0), every ordering of up to seven steps.
        let docked = Docked {
            outputs: outputs(&[PANEL, DOCK], &[]),
            state: docked_state(),
            setup: docked_setup(),
            profile: docked_profile(),
        };
        let start = History {
            tracker: SnapshotTracker::new(),
            now: 0,
            last_suspension: 0,
            last_finished_restore: None,
            tracking: false,
            restores: Vec::new(),
            reads: Vec::new(),
            steps: Vec::new(),
        };
        // Some orderings do record: the check is not vacuous.
        assert!(explore(&start, 7, &docked) > 0);
    }

    #[test]
    fn monitor_back_on_another_connector_keeps_the_snapshot() {
        // The external monitor comes back on HDMI-1. The profile's layout is by monitor, so
        // it is unchanged; i3 has evacuated DP-1 and opened workspace 5 on HDMI-1.
        let setup = Setup::new(
            [
                (MonitorId::Internal, connector(PANEL)),
                (external(), connector("HDMI-1")),
            ],
            Some(LidState::Open),
        )
        .unwrap();
        let mut workspaces = evacuated_workspaces();
        workspaces.push(ws("5", "HDMI-1", "visible"));
        let moved = state(workspaces);
        let moved_outputs = outputs(&[PANEL, "HDMI-1"], &[DOCK]);
        let snapshot = docked_snapshot();

        assert!(matches!(
            update_snapshot(&snapshot, &moved_outputs, &moved, &setup, &docked_profile()),
            SnapshotUpdate::Updated(_)
        ));

        let mut tracker = tracking();
        tracker.on_setup_change();
        tracker.on_wm_event(WmEvent::OutputsChanged);
        assert_eq!(
            tracker.update(
                tracker.begin_read(),
                &snapshot,
                &moved_outputs,
                &moved,
                &setup,
                &docked_profile()
            ),
            SnapshotUpdate::Ignored(IgnoreReason::AwaitingRestore)
        );
    }

    #[test]
    fn nothing_is_recorded_between_an_apply_and_its_restore() {
        // Back from the laptop profile: the docked profile is applied, i3 activates DP-1
        // and opens workspace 5 there, all before the restore has moved 3 and 4 back.
        let mut workspaces = evacuated_workspaces();
        workspaces.push(ws("5", DOCK, "visible"));
        let before_restore = state(workspaces);
        let docked_outputs = outputs(&[PANEL, DOCK], &[]);
        let snapshot = docked_snapshot();

        let mut tracker = tracking();
        tracker.on_setup_change();
        tracker.on_apply();
        let ticket = due_restore(&tracker);
        tracker.on_wm_event(WmEvent::OutputsChanged);
        tracker.on_wm_event(WmEvent::WorkspacesChanged);
        assert_eq!(
            tracker.update(
                tracker.begin_read(),
                &snapshot,
                &docked_outputs,
                &before_restore,
                &docked_setup(),
                &docked_profile()
            ),
            SnapshotUpdate::Ignored(IgnoreReason::AwaitingRestore)
        );
        // i3 only reported DP-1 after this restore was planned: it does not release.
        assert!(!tracker.finish_restore(ticket, &ran()));
        let ticket = due_restore(&tracker);
        assert!(tracker.finish_restore(ticket, &ran()));
        assert!(tracker.is_tracking());
    }

    #[test]
    fn tracker_keeps_the_pre_unplug_snapshot_through_the_unplug_sequence() {
        let mut tracker = tracking();
        let mut snapshot = WmSnapshot::default();
        let mut decisions = Vec::new();
        for step in unplug_sequence() {
            match step.cause {
                Cause::Wm(event) => tracker.on_wm_event(event),
                Cause::SetupChange => tracker.on_setup_change(),
            }
            let decision = tracker.update(
                tracker.begin_read(),
                &snapshot,
                &step.outputs,
                &step.state,
                &step.setup,
                &docked_profile(),
            );
            if let SnapshotUpdate::Updated(next) = &decision {
                snapshot = next.clone();
            }
            decisions.push(decision);
        }

        assert_eq!(snapshot, pre_unplug_snapshot());
        // Step 2 comes before i3's output event: the guard catches it.
        assert_eq!(
            decisions[2],
            SnapshotUpdate::Ignored(IgnoreReason::OutputWithoutWorkspace(connector(DOCK)))
        );
        for decision in &decisions[3..] {
            assert_eq!(
                decision,
                &SnapshotUpdate::Ignored(IgnoreReason::AwaitingRestore)
            );
        }
    }

    #[test]
    fn unplug_sequence_passes_the_guard_for_the_laptop_profile() {
        // From step 5 the setup is the laptop's, and the daemon switches to the laptop
        // profile: the guard accepts the evacuated arrangement for that profile. (The
        // daemon still restores the laptop profile's own snapshot before it tracks; see
        // `SnapshotTracker`.)
        let steps = unplug_sequence();
        let (decisions, snapshot) = replay(&steps[5..], &laptop_profile(), WmSnapshot::default());

        assert!(
            decisions
                .iter()
                .all(|d| matches!(d, SnapshotUpdate::Updated(_))),
            "{decisions:?}"
        );
        assert_eq!(snapshot.workspaces.len(), 4);
        assert!(
            snapshot
                .workspaces
                .iter()
                .all(|w| w.monitor == MonitorId::Internal)
        );
        assert_eq!(snapshot.windows.len(), 4);
    }

    /// Asks [`SnapshotTracker::restore_due`] for the docked profile and setup.
    fn due(tracker: &SnapshotTracker, settled: bool, wm: Option<&[WmOutput]>) -> bool {
        tracker
            .restore_due(settled, &docked_setup(), Some(&docked_profile()), wm)
            .is_some()
    }

    #[test]
    fn restore_is_due_only_when_every_condition_holds() {
        let docked = outputs(&[PANEL, DOCK], &[]);
        let tracker = SnapshotTracker::new();
        assert!(due(&tracker, true, Some(&docked)));

        assert!(!due(&tracking(), true, Some(&docked)), "already tracking");
        assert!(!due(&tracker, false, Some(&docked)), "display not settled");
        assert!(
            tracker
                .restore_due(true, &docked_setup(), None, Some(&docked))
                .is_none(),
            "no profile active"
        );
        assert!(!due(&tracker, true, None), "window manager not reachable");
        assert!(
            !due(&tracker, true, Some(&outputs(&[PANEL], &[DOCK]))),
            "profile's outputs not active yet"
        );
        assert!(
            tracker
                .restore_due(
                    true,
                    &laptop_setup(),
                    Some(&docked_profile()),
                    Some(&docked)
                )
                .is_none(),
            "profile monitor not connected"
        );
    }

    #[test]
    fn restore_is_due_for_mirrored_monitors_with_one_output_active() {
        let profile = Layout {
            outputs: [(MonitorId::Internal, enabled(0)), (external(), enabled(0))].into(),
        };
        let tracker = SnapshotTracker::new();
        let due = |wm: &[WmOutput]| {
            tracker
                .restore_due(true, &docked_setup(), Some(&profile), Some(wm))
                .is_some()
        };
        assert!(due(&outputs(&[PANEL], &[DOCK])));
        assert!(!due(&outputs(&[PANEL, DOCK], &[])));
    }

    #[test]
    fn restore_on_start_waits_for_the_window_manager() {
        // The service starts before i3: nothing to restore yet, and nothing is recorded.
        let tracker = SnapshotTracker::new();
        assert!(!due(&tracker, true, None));
        assert_eq!(
            tracker.update(
                tracker.begin_read(),
                &WmSnapshot::default(),
                &outputs(&[PANEL, DOCK], &[]),
                &docked_state(),
                &docked_setup(),
                &docked_profile()
            ),
            SnapshotUpdate::Ignored(IgnoreReason::AwaitingRestore)
        );
        // i3 comes up with the profile's outputs: the restore is due.
        assert!(due(&tracker, true, Some(&outputs(&[PANEL, DOCK], &[]))));
    }

    #[test]
    fn output_event_without_a_display_change_makes_a_restore_due() {
        // i3 also reports output property changes (a backlight change, say) with no
        // display event. Nothing settles, as nothing was pending; the restore is due.
        let mut tracker = tracking();
        tracker.on_wm_event(WmEvent::OutputsChanged);
        let docked = outputs(&[PANEL, DOCK], &[]);
        assert!(due(&tracker, true, Some(&docked)));

        let ticket = due_restore(&tracker);
        assert!(tracker.finish_restore(ticket, &ran()));
        assert!(!due(&tracker, true, Some(&docked)));
    }

    #[test]
    fn restore_cut_off_by_a_connection_error_has_not_run() {
        let snapshot = pre_unplug_snapshot();
        let docked = outputs(&[PANEL, DOCK], &[]);
        let fake = FakeWm::with_state(docked.clone(), state(evacuated_workspaces()));
        let mut wm = fake.clone();
        let restore = [
            WmCommand::MoveWorkspaceToOutput {
                workspace: "3".to_owned(),
                output: connector(DOCK),
            },
            WmCommand::MoveWorkspaceToOutput {
                workspace: "4".to_owned(),
                output: connector(DOCK),
            },
        ];

        // Back in the dock: the restore is due and starts, but the connection to i3 breaks
        // in the middle. Workspace 3 has moved back, workspace 4 has not.
        let mut tracker = SnapshotTracker::new();
        tracker.on_apply();
        assert!(due(&tracker, true, Some(&docked)));
        let ticket = due_restore(&tracker);
        fake.fail_next(Call::Execute, WmError::Connection("broken pipe".to_owned()));
        let executed = wm.execute(&restore);
        assert!(executed.is_err());
        assert!(!tracker.finish_restore(ticket, &executed));
        assert!(!tracker.is_tracking());

        let half_restored = state(vec![
            ws("1", PANEL, "visible"),
            ws("2", PANEL, ""),
            ws("3", DOCK, "focused"),
            ws("4", PANEL, ""),
        ]);
        assert_eq!(
            tracker.update(
                tracker.begin_read(),
                &snapshot,
                &docked,
                &half_restored,
                &docked_setup(),
                &docked_profile()
            ),
            SnapshotUpdate::Ignored(IgnoreReason::AwaitingRestore)
        );

        // Not due while i3 is unreachable; due again once it answers, and that restore
        // releases the latch.
        assert!(!due(&tracker, true, None));
        assert!(due(&tracker, true, Some(&docked)));
        let ticket = due_restore(&tracker);
        let executed = wm.execute(&restore);
        assert!(tracker.finish_restore(ticket, &executed));
        assert!(tracker.is_tracking());
    }

    #[test]
    fn restore_with_failed_commands_has_run() {
        // A workspace that is gone makes its command fail (R-WM-4); the restore still ran.
        let mut tracker = SnapshotTracker::new();
        let ticket = due_restore(&tracker);
        let executed = Ok(vec![
            CommandOutcome::Succeeded,
            CommandOutcome::Failed {
                reason: "no such workspace".to_owned(),
            },
        ]);
        assert!(tracker.finish_restore(ticket, &executed));
        assert!(tracker.is_tracking());
    }

    /// A tracker that records, after one finished restore.
    fn recording() -> SnapshotTracker {
        let mut tracker = SnapshotTracker::new();
        let ticket = tracker
            .restore_due(
                true,
                &docked_setup(),
                Some(&docked_profile()),
                Some(&outputs(&[PANEL, DOCK], &[])),
            )
            .unwrap();
        assert!(tracker.finish_restore(ticket, &Ok(Vec::new())));
        tracker
    }

    #[test]
    fn a_restart_announced_while_tracking_is_the_only_reason_to_suspend() {
        let mut tracker = recording();
        tracker.on_wm_event(WmEvent::Restarting);
        assert!(tracker.is_tracking() && !tracker.only_restarted());
        tracker.on_wm_event(WmEvent::Resync);
        assert!(tracker.only_restarted());

        let ticket = tracker
            .restore_due(
                true,
                &docked_setup(),
                Some(&docked_profile()),
                Some(&outputs(&[PANEL, DOCK], &[])),
            )
            .unwrap();
        assert!(tracker.finish_restore(ticket, &Ok(Vec::new())));
        tracker.on_wm_event(WmEvent::Resync);
        assert!(!tracker.only_restarted(), "the restart is over");
    }

    #[test]
    fn a_change_around_a_restart_is_more_than_the_restart() {
        let changes: [fn(&mut SnapshotTracker); 3] = [
            |tracker| tracker.on_wm_event(WmEvent::OutputsChanged),
            SnapshotTracker::on_setup_change,
            SnapshotTracker::on_apply,
        ];
        for change in changes {
            let mut tracker = recording();
            tracker.on_wm_event(WmEvent::Restarting);
            change(&mut tracker);
            tracker.on_wm_event(WmEvent::Resync);
            assert!(!tracker.only_restarted(), "change after the announcement");

            let mut tracker = recording();
            change(&mut tracker);
            tracker.on_wm_event(WmEvent::Restarting);
            tracker.on_wm_event(WmEvent::Resync);
            assert!(!tracker.only_restarted(), "a restore was due already");
        }
    }
}
