//! Snapshot tracking with the output guard (R-WM-1, R-WM-2).
//!
//! While a profile is active, every workspace or window change gives the daemon a new
//! [`WmState`]. [`update_snapshot`] decides whether that state may replace the profile's
//! [`WmSnapshot`]: only while the window manager's outputs are exactly the outputs the
//! active profile turns on. When an output disappears, i3 moves its workspaces to the
//! outputs that remain; that evacuated arrangement must not overwrite the snapshot, or the
//! restore after re-plugging would have nothing to put back.
//!
//! The function is pure: the daemon queries the window manager and the display backend,
//! hands the results in and keeps what comes back.

use std::collections::BTreeSet;

use super::{WmOutput, WmSnapshot, WmState, WorkspaceSnapshot};
use crate::model::{ConnectorName, Layout, MonitorId, Position, Setup};

/// What [`update_snapshot`] decided.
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

/// Decides whether `state` replaces the snapshot `previous` of the active profile
/// (R-WM-1, R-WM-2).
///
/// `outputs` and `state` are what the window manager reports; `setup` is the current
/// setup and `profile` the active profile's layout. The state is recorded only when all
/// of these hold:
///
/// - every monitor `profile` turns on is connected in `setup`;
/// - the window manager's active outputs are exactly those monitors' connectors, except
///   that of monitors placed at the same position (mirrored) exactly one is active: i3
///   treats outputs that share a top-left corner as clones and keeps only one of them;
/// - every workspace is on an active output, and each active output shows a workspace.
///
/// The last rule covers a window manager whose output list and workspaces were queried on
/// either side of an output change: a stale output list then still matches, but the
/// workspaces already show the evacuation.
///
/// In the snapshot each workspace is placed on the monitor its connector carries in
/// `setup`, so that a monitor that comes back on another connector still gets its
/// workspaces (SPEC §7 case 2). Windows are kept as reported.
///
/// The guard only sees the moment it is called. Once it has ignored a state because the
/// outputs changed, the caller must not track again until it has restored the snapshot
/// (R-WM-3), even when the outputs match again without any profile being applied: a
/// monitor that drops out and comes back on the same connector within the debounce leaves
/// the setup and the layout as they were, but i3 has moved its workspaces to the remaining
/// outputs, and that arrangement passes the guard.
pub fn update_snapshot(
    previous: &WmSnapshot,
    outputs: &[WmOutput],
    state: &WmState,
    setup: &Setup,
    profile: &Layout,
) -> SnapshotUpdate {
    match snapshot_of(outputs, state, setup, profile) {
        Err(reason) => SnapshotUpdate::Ignored(reason),
        Ok(snapshot) if &snapshot == previous => SnapshotUpdate::Unchanged,
        Ok(snapshot) => SnapshotUpdate::Updated(snapshot),
    }
}

/// The snapshot `state` gives for `profile`, or why it may not be taken.
fn snapshot_of(
    outputs: &[WmOutput],
    state: &WmState,
    setup: &Setup,
    profile: &Layout,
) -> Result<WmSnapshot, IgnoreReason> {
    // The connectors the profile turns on, grouped by position: of a group of mirrored
    // outputs, the window manager keeps one active.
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        LidState, OutputConfig, OutputSettings, Position, Reflection, RequestedMode, Rotation,
        Scale,
    };
    use crate::wm::{ContainerId, Window, WindowId, WorkspaceState, X11WindowId};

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
        // Mirror: both monitors at the origin. i3 treats them as clones and keeps one.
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

    /// One step of a recorded output change: what the daemon read from the display
    /// backend and the window manager in response to an event. The comment on each step
    /// names the event; [`update_snapshot`] does not look at events.
    struct Step {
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
            // 0: workspace event; docked and settled.
            Step {
                setup: docked_setup(),
                outputs: outputs(&[PANEL, DOCK], &[]),
                state: docked_state(),
            },
            // 1: workspace event: the user focuses workspace 4 on the external monitor.
            //    This is the arrangement the snapshot must keep.
            Step {
                setup: docked_setup(),
                outputs: outputs(&[PANEL, DOCK], &[]),
                state: focused_4.clone(),
            },
            // 2: workspace event, cable pulled. i3 handles the change in one go and
            //    moves workspaces 3 and 4 to the panel. The daemon was between its two
            //    queries for an earlier event: it read the output list before i3 handled
            //    the change and the workspaces after.
            Step {
                setup: docked_setup(),
                outputs: outputs(&[PANEL, DOCK], &[]),
                state: evacuated.clone(),
            },
            // 3: output event: i3 announces that DP-1 is gone.
            Step {
                setup: docked_setup(),
                outputs: outputs(&[PANEL], &[DOCK]),
                state: evacuated.clone(),
            },
            // 4: window event: i3 moved the focus with the evacuated workspace.
            Step {
                setup: docked_setup(),
                outputs: outputs(&[PANEL], &[DOCK]),
                state: evacuated.clone(),
            },
            // 5: workspace event, after the RandR change has reached the daemon. The
            //    docked profile is still the active one until the laptop profile has
            //    been applied.
            Step {
                setup: laptop_setup(),
                outputs: outputs(&[PANEL], &[DOCK]),
                state: evacuated.clone(),
            },
            // 6: window event: the user opens a window on the panel meanwhile.
            Step {
                setup: laptop_setup(),
                outputs: outputs(&[PANEL], &[]),
                state: {
                    evacuated.windows.push(window(4, "Thunderbird", "1"));
                    evacuated
                },
            },
        ]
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

        let pre_unplug = WmSnapshot {
            workspaces: vec![
                snap("1", MonitorId::Internal, "visible"),
                snap("2", MonitorId::Internal, ""),
                snap("3", external(), ""),
                snap("4", external(), "focused"),
            ],
            windows: windows(),
        };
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

    #[test]
    fn replug_on_the_same_connector_passes_the_guard() {
        // The external monitor drops out and comes back on DP-1 within the debounce. Setup
        // and layout are as before, but i3 has moved 3 and 4 to the panel and opened a new
        // workspace on DP-1. The guard alone accepts this; that is why the caller does not
        // track after an ignored state until it has restored (see `update_snapshot`).
        let mut workspaces = evacuated_workspaces();
        workspaces.push(ws("5", DOCK, "visible"));
        let result = update(
            &WmSnapshot::default(),
            &outputs(&[PANEL, DOCK], &[]),
            &state(workspaces),
        );
        assert!(matches!(result, SnapshotUpdate::Updated(_)), "{result:?}");
    }

    #[test]
    fn unplug_sequence_passes_the_guard_for_the_laptop_profile() {
        // From step 5 the setup is the laptop's, and the daemon switches to the laptop
        // profile: the guard accepts the evacuated arrangement for that profile. (The
        // daemon still restores the laptop profile's own snapshot before it tracks.)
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
}
