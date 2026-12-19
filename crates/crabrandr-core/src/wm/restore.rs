//! Restore planning (R-WM-3, R-WM-4, R-WM-5): from a profile's snapshot and what the window
//! manager shows now, the commands that put workspaces and windows back.
//!
//! [`plan_restore`] plans the steps of R-WM-3 in their order, each under its switch:
//!
//! 1. move each workspace to the connector of its monitor (`restore.workspaces`);
//! 2. move each window to its workspace (`restore.windows`);
//! 3. show the previously visible workspace on each monitor (`restore.workspaces`);
//! 4. focus the previously focused workspace (`restore.focus`).
//!
//! Executing a command can change what is visible and focused beyond what it names (see
//! [`WmCommand`]), so steps 3 and 4 come last. Step 3 focuses each monitor's output before
//! showing its workspace: an empty workspace that an earlier command hid no longer exists,
//! and showing it creates it again on the focused output. When a plan has commands but no
//! step 4 command, because `restore.focus` is off, the snapshot has no focused workspace or
//! the focused workspace was skipped, it ends with [`WmCommand::FocusOutput`] for the output
//! that has the focus now: the focus stays on that output, on the workspace step 3 left
//! visible there. If no workspace has the focus now, that command is left out.
//!
//! Workspaces are matched by name. Windows are matched by container id together with X11
//! window id, falling back to X11 window id alone when the container id changed, as after an
//! i3 restart (R-WM-4). A container id alone is not enough: i3 hands the container id of a
//! closed window to a new one. Only what the snapshot holds is acted on, so windows opened
//! after it was taken are not touched. A snapshot item that is gone, or whose monitor is not
//! connected, gets no command and is reported in [`RestorePlan::skipped`], as is one that is
//! already where the snapshot has it. A window whose workspace no longer exists stays where
//! it is: moving it there would create the workspace on whichever output has the focus.

use crate::config::RestoreConfig;
use crate::model::{ConnectorName, Setup};

use super::{Window, WindowId, WmCommand, WmSnapshot, WmState, WorkspaceSnapshot, WorkspaceState};

/// What a restore does: the commands to execute, and the snapshot items that need none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestorePlan {
    /// The planned commands, in the order they must be executed.
    pub commands: Vec<WmCommand>,
    /// The snapshot items no command was planned for, in step order.
    pub skipped: Vec<Skipped>,
}

/// A snapshot item that gets no command, by the step it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Skipped {
    /// Step 1: the workspace is not moved to its monitor.
    MoveWorkspace {
        workspace: String,
        reason: SkipReason,
    },
    /// Step 2: the window is not moved to its workspace. `window` is the id the snapshot has.
    MoveWindow {
        window: WindowId,
        reason: SkipReason,
    },
    /// Step 3: the workspace is not shown on its monitor.
    ShowWorkspace {
        workspace: String,
        reason: SkipReason,
    },
    /// Step 4: the workspace is not focused.
    FocusWorkspace {
        workspace: String,
        reason: SkipReason,
    },
}

/// Why a snapshot item gets no command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SkipReason {
    /// It is already where the snapshot has it.
    AlreadyInPlace,
    /// The workspace no longer exists. For a window: the workspace it belongs on.
    WorkspaceGone,
    /// No current window matches the snapshot's window.
    WindowGone,
    /// The monitor the snapshot has the workspace on is not connected.
    MonitorNotConnected,
}

/// Plans the restore of `snapshot` onto the window manager's current `state`, with the
/// monitors of `setup`. See the [module documentation](self) for the steps and rules.
pub fn plan_restore(
    snapshot: &WmSnapshot,
    state: &WmState,
    setup: &Setup,
    switches: &RestoreConfig,
) -> RestorePlan {
    let mut plan = RestorePlan::default();
    if switches.workspaces {
        move_workspaces(snapshot, state, setup, &mut plan);
    }
    if switches.windows {
        move_windows(snapshot, state, &mut plan);
    }
    if switches.workspaces {
        show_workspaces(snapshot, state, setup, &mut plan);
    }
    let focus_planned = switches.focus && focus_workspace(snapshot, state, setup, &mut plan);
    if !focus_planned
        && !plan.commands.is_empty()
        && let Some(focused) = state.workspaces.iter().find(|w| w.focused)
    {
        plan.commands.push(WmCommand::FocusOutput {
            output: focused.output.clone(),
        });
    }
    plan
}

/// The current state of a snapshot workspace and the connector its monitor is on now.
fn locate<'a>(
    workspace: &WorkspaceSnapshot,
    state: &'a WmState,
    setup: &'a Setup,
) -> Result<(&'a WorkspaceState, &'a ConnectorName), SkipReason> {
    let current = state
        .workspaces
        .iter()
        .find(|w| w.name == workspace.name)
        .ok_or(SkipReason::WorkspaceGone)?;
    let output = setup
        .connector_of(&workspace.monitor)
        .ok_or(SkipReason::MonitorNotConnected)?;
    Ok((current, output))
}

/// Step 1.
fn move_workspaces(snapshot: &WmSnapshot, state: &WmState, setup: &Setup, plan: &mut RestorePlan) {
    for workspace in &snapshot.workspaces {
        let reason = match locate(workspace, state, setup) {
            Ok((current, output)) if current.output == *output => SkipReason::AlreadyInPlace,
            Ok((_, output)) => {
                plan.commands.push(WmCommand::MoveWorkspaceToOutput {
                    workspace: workspace.name.clone(),
                    output: output.clone(),
                });
                continue;
            }
            Err(reason) => reason,
        };
        plan.skipped.push(Skipped::MoveWorkspace {
            workspace: workspace.name.clone(),
            reason,
        });
    }
}

/// The current window that is the snapshot's window `id`: by both ids, else by X11 window
/// id (R-WM-4). A container's X11 window never changes, so a window with the same container
/// id but another X11 id is a new window in a reused container.
fn find_window(id: WindowId, state: &WmState) -> Option<&Window> {
    let windows = &state.windows;
    windows
        .iter()
        .find(|w| w.id == id)
        .or_else(|| windows.iter().find(|w| w.id.x11 == id.x11))
}

/// Step 2.
fn move_windows(snapshot: &WmSnapshot, state: &WmState, plan: &mut RestorePlan) {
    for window in &snapshot.windows {
        let reason = match find_window(window.id, state) {
            None => SkipReason::WindowGone,
            Some(_) if !state.workspaces.iter().any(|w| w.name == window.workspace) => {
                SkipReason::WorkspaceGone
            }
            Some(current) if current.workspace == window.workspace => SkipReason::AlreadyInPlace,
            Some(current) => {
                plan.commands.push(WmCommand::MoveWindowToWorkspace {
                    window: current.id.container,
                    workspace: window.workspace.clone(),
                });
                continue;
            }
        };
        plan.skipped.push(Skipped::MoveWindow {
            window: window.id,
            reason,
        });
    }
}

/// Step 3. A workspace already visible on its monitor needs no command only if nothing was
/// planned before, because any earlier command may have changed what is visible.
fn show_workspaces(snapshot: &WmSnapshot, state: &WmState, setup: &Setup, plan: &mut RestorePlan) {
    let nothing_planned = plan.commands.is_empty();
    for workspace in snapshot.workspaces.iter().filter(|w| w.visible) {
        let reason = match locate(workspace, state, setup) {
            Ok((current, output))
                if nothing_planned && current.visible && current.output == *output =>
            {
                SkipReason::AlreadyInPlace
            }
            Ok((_, output)) => {
                plan.commands.push(WmCommand::FocusOutput {
                    output: output.clone(),
                });
                plan.commands.push(WmCommand::FocusWorkspace {
                    workspace: workspace.name.clone(),
                });
                continue;
            }
            Err(reason) => reason,
        };
        plan.skipped.push(Skipped::ShowWorkspace {
            workspace: workspace.name.clone(),
            reason,
        });
    }
}

/// Step 4. Returns whether a focus command was planned. Nothing is reported when the
/// snapshot has no focused workspace. A workspace whose monitor is not connected is skipped,
/// as in steps 1 and 3: it is not on a monitor the snapshot knows, and focusing it would
/// show it over whatever is visible on the output it sits on.
fn focus_workspace(
    snapshot: &WmSnapshot,
    state: &WmState,
    setup: &Setup,
    plan: &mut RestorePlan,
) -> bool {
    let Some(workspace) = snapshot.workspaces.iter().find(|w| w.focused) else {
        return false;
    };
    let reason = match locate(workspace, state, setup) {
        Ok((current, _)) if plan.commands.is_empty() && current.focused => {
            SkipReason::AlreadyInPlace
        }
        Ok(_) => {
            plan.commands.push(WmCommand::FocusWorkspace {
                workspace: workspace.name.clone(),
            });
            return true;
        }
        Err(reason) => reason,
    };
    plan.skipped.push(Skipped::FocusWorkspace {
        workspace: workspace.name.clone(),
        reason,
    });
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MonitorId;
    use crate::wm::{ContainerId, X11WindowId};

    const ALL_ON: RestoreConfig = RestoreConfig {
        workspaces: true,
        windows: true,
        focus: true,
    };

    fn external() -> MonitorId {
        format!("edid:{}", "a".repeat(64)).parse().unwrap()
    }

    fn connector(name: &str) -> ConnectorName {
        ConnectorName::new(name)
    }

    /// The laptop panel on eDP-1 and an external monitor on DP-1.
    fn docked() -> Setup {
        Setup::new(
            [
                (MonitorId::Internal, connector("eDP-1")),
                (external(), connector("DP-1")),
            ],
            None,
        )
        .unwrap()
    }

    fn id(container: i64, x11: u32) -> WindowId {
        WindowId {
            container: ContainerId::new(container),
            x11: X11WindowId::new(x11),
        }
    }

    fn window(id: WindowId, workspace: &str) -> Window {
        Window {
            id,
            class: None,
            instance: None,
            workspace: workspace.into(),
        }
    }

    fn snap_ws(name: &str, monitor: MonitorId, visible: bool, focused: bool) -> WorkspaceSnapshot {
        WorkspaceSnapshot {
            name: name.into(),
            monitor,
            visible,
            focused,
        }
    }

    fn ws(name: &str, output: &str, visible: bool, focused: bool) -> WorkspaceState {
        WorkspaceState {
            name: name.into(),
            output: connector(output),
            visible,
            focused,
        }
    }

    fn move_ws(workspace: &str, output: &str) -> WmCommand {
        WmCommand::MoveWorkspaceToOutput {
            workspace: workspace.into(),
            output: connector(output),
        }
    }

    fn move_win(container: i64, workspace: &str) -> WmCommand {
        WmCommand::MoveWindowToWorkspace {
            window: ContainerId::new(container),
            workspace: workspace.into(),
        }
    }

    fn focus_ws(workspace: &str) -> WmCommand {
        WmCommand::FocusWorkspace {
            workspace: workspace.into(),
        }
    }

    fn focus_out(output: &str) -> WmCommand {
        WmCommand::FocusOutput {
            output: connector(output),
        }
    }

    /// Taken while docked: "1" (focused) and "3" on the external monitor, "2" on the panel,
    /// and "9", which has since vanished.
    fn snapshot() -> WmSnapshot {
        WmSnapshot {
            workspaces: vec![
                snap_ws("1", external(), true, true),
                snap_ws("2", MonitorId::Internal, true, false),
                snap_ws("3", external(), false, false),
                snap_ws("9", external(), false, false),
            ],
            windows: vec![
                window(id(10, 100), "1"),
                window(id(11, 101), "3"),
                window(id(12, 102), "2"),
                // Closed since.
                window(id(13, 103), "1"),
                // Its workspace "9" is gone.
                window(id(14, 104), "9"),
            ],
        }
    }

    /// After undocking and docking again: i3 moved everything to the panel and made "4" on
    /// the external monitor; the user moved window 10 to "2", focused "2" and opened window
    /// 20.
    fn state() -> WmState {
        WmState {
            workspaces: vec![
                ws("1", "eDP-1", false, false),
                ws("2", "eDP-1", true, true),
                ws("3", "eDP-1", false, false),
                ws("4", "DP-1", true, false),
            ],
            windows: vec![
                window(id(10, 100), "2"),
                window(id(11, 101), "3"),
                window(id(12, 102), "2"),
                window(id(14, 104), "2"),
                window(id(20, 200), "4"),
            ],
        }
    }

    fn workspace_moves() -> Vec<WmCommand> {
        vec![move_ws("1", "DP-1"), move_ws("3", "DP-1")]
    }

    fn window_moves() -> Vec<WmCommand> {
        vec![move_win(10, "1")]
    }

    fn shows() -> Vec<WmCommand> {
        vec![
            focus_out("DP-1"),
            focus_ws("1"),
            focus_out("eDP-1"),
            focus_ws("2"),
        ]
    }

    fn workspace_skips() -> Vec<Skipped> {
        vec![
            skip_move_ws("2", SkipReason::AlreadyInPlace),
            skip_move_ws("9", SkipReason::WorkspaceGone),
        ]
    }

    fn window_skips() -> Vec<Skipped> {
        vec![
            skip_window(id(11, 101), SkipReason::AlreadyInPlace),
            skip_window(id(12, 102), SkipReason::AlreadyInPlace),
            skip_window(id(13, 103), SkipReason::WindowGone),
            skip_window(id(14, 104), SkipReason::WorkspaceGone),
        ]
    }

    fn skip_move_ws(workspace: &str, reason: SkipReason) -> Skipped {
        Skipped::MoveWorkspace {
            workspace: workspace.into(),
            reason,
        }
    }

    fn skip_show(workspace: &str, reason: SkipReason) -> Skipped {
        Skipped::ShowWorkspace {
            workspace: workspace.into(),
            reason,
        }
    }

    fn skip_focus(workspace: &str, reason: SkipReason) -> Skipped {
        Skipped::FocusWorkspace {
            workspace: workspace.into(),
            reason,
        }
    }

    fn skip_window(window: WindowId, reason: SkipReason) -> Skipped {
        Skipped::MoveWindow { window, reason }
    }

    fn plan(switches: RestoreConfig) -> RestorePlan {
        plan_restore(&snapshot(), &state(), &docked(), &switches)
    }

    #[test]
    fn plans_the_steps_in_the_order_of_r_wm_3() {
        let plan = plan(ALL_ON);
        assert_eq!(
            plan.commands,
            [
                move_ws("1", "DP-1"),
                move_ws("3", "DP-1"),
                move_win(10, "1"),
                focus_out("DP-1"),
                focus_ws("1"),
                focus_out("eDP-1"),
                focus_ws("2"),
                focus_ws("1"),
            ]
        );
        assert_eq!(plan.skipped, [workspace_skips(), window_skips()].concat());
    }

    #[test]
    fn leaves_windows_opened_after_the_snapshot_alone() {
        let plan = plan(ALL_ON);
        let touches_new_window = plan.commands.iter().any(
            |c| matches!(c, WmCommand::MoveWindowToWorkspace { window, .. } if window.get() == 20),
        );
        assert!(!touches_new_window, "{:?}", plan.commands);
        assert!(!plan.commands.iter().any(|c| matches!(
            c,
            WmCommand::MoveWorkspaceToOutput { workspace, .. } | WmCommand::FocusWorkspace { workspace }
                if workspace == "4"
        )));
    }

    #[test]
    fn matches_windows_by_x11_id_when_the_container_id_is_gone() {
        // i3 restarted in place: every container id changed, the X11 window ids did not.
        let mut state = state();
        for (i, window) in state.windows.iter_mut().enumerate() {
            window.id.container = ContainerId::new(500 + i as i64);
        }
        let plan = plan_restore(&snapshot(), &state, &docked(), &ALL_ON);
        assert!(plan.commands.contains(&move_win(500, "1")));
        assert!(plan.commands.iter().all(|c| *c != move_win(10, "1")));
        assert!(
            plan.skipped
                .contains(&skip_window(id(11, 101), SkipReason::AlreadyInPlace))
        );
    }

    #[test]
    fn leaves_a_new_window_in_a_reused_container_alone() {
        // Window 10/100 closed and i3 gave its container id to the new window 10/300.
        let snapshot = WmSnapshot {
            workspaces: vec![],
            windows: vec![window(id(10, 100), "1")],
        };
        let mut state = WmState {
            workspaces: vec![ws("1", "eDP-1", true, true), ws("2", "eDP-1", false, false)],
            windows: vec![window(id(10, 300), "2")],
        };
        let plan = plan_restore(&snapshot, &state, &docked(), &ALL_ON);
        assert_eq!(plan.commands, []);
        assert_eq!(
            plan.skipped,
            [skip_window(id(10, 100), SkipReason::WindowGone)]
        );

        // The snapshot's window is still there, in another container: it is the one moved.
        state.windows.push(window(id(30, 100), "2"));
        let plan = plan_restore(&snapshot, &state, &docked(), &ALL_ON);
        assert_eq!(plan.commands, [move_win(30, "1"), focus_out("eDP-1")]);
    }

    #[test]
    fn skips_workspaces_whose_monitor_is_not_connected() {
        let undocked = Setup::new([(MonitorId::Internal, connector("eDP-1"))], None).unwrap();
        let plan = plan_restore(&snapshot(), &state(), &undocked, &ALL_ON);
        assert_eq!(
            plan.commands,
            [
                move_win(10, "1"),
                focus_out("eDP-1"),
                focus_ws("2"),
                focus_out("eDP-1")
            ]
        );
        let not_connected = SkipReason::MonitorNotConnected;
        assert!(plan.skipped.contains(&skip_move_ws("1", not_connected)));
        assert!(plan.skipped.contains(&skip_move_ws("3", not_connected)));
        assert!(plan.skipped.contains(&skip_show("1", not_connected)));
        assert!(plan.skipped.contains(&skip_focus("1", not_connected)));
    }

    #[test]
    fn switching_off_workspaces_removes_exactly_the_workspace_steps() {
        let plan = plan(RestoreConfig {
            workspaces: false,
            ..ALL_ON
        });
        assert_eq!(
            plan.commands,
            [window_moves(), vec![focus_ws("1")]].concat()
        );
        assert_eq!(plan.skipped, window_skips());
    }

    #[test]
    fn switching_off_windows_removes_exactly_the_window_step() {
        let plan = plan(RestoreConfig {
            windows: false,
            ..ALL_ON
        });
        assert_eq!(
            plan.commands,
            [workspace_moves(), shows(), vec![focus_ws("1")]].concat()
        );
        assert_eq!(plan.skipped, workspace_skips());
    }

    #[test]
    fn switching_off_focus_keeps_the_focus_on_the_output_that_had_it() {
        let plan = plan(RestoreConfig {
            focus: false,
            ..ALL_ON
        });
        // "2" had the focus on eDP-1: the focus goes back to eDP-1, not to the snapshot's "1".
        assert_eq!(
            plan.commands,
            [
                workspace_moves(),
                window_moves(),
                shows(),
                vec![focus_out("eDP-1")]
            ]
            .concat()
        );
        assert_eq!(plan.skipped, [workspace_skips(), window_skips()].concat());
    }

    #[test]
    fn focus_off_goes_to_what_step_3_shows_on_the_output_that_had_focus() {
        // "1" had the focus on eDP-1 before the restore; step 3 shows "2" on eDP-1 again.
        let mut state = state();
        for workspace in &mut state.workspaces {
            workspace.focused = workspace.name == "1";
            workspace.visible = workspace.name == "1" || workspace.name == "4";
        }
        let switches = RestoreConfig {
            focus: false,
            ..ALL_ON
        };
        let plan = plan_restore(&snapshot(), &state, &docked(), &switches);
        // Not `FocusWorkspace "1"`: "1" is restored to DP-1, and focusing it would take the
        // focus away from eDP-1.
        assert_eq!(
            plan.commands,
            [
                workspace_moves(),
                window_moves(),
                shows(),
                vec![focus_out("eDP-1")]
            ]
            .concat()
        );
    }

    #[test]
    fn focus_alone_skips_a_workspace_whose_monitor_is_not_connected() {
        let undocked = Setup::new([(MonitorId::Internal, connector("eDP-1"))], None).unwrap();
        let switches = RestoreConfig {
            workspaces: false,
            ..ALL_ON
        };
        let plan = plan_restore(&snapshot(), &state(), &undocked, &switches);
        assert_eq!(plan.commands, [move_win(10, "1"), focus_out("eDP-1")]);
        assert_eq!(
            plan.skipped,
            [
                window_skips(),
                vec![skip_focus("1", SkipReason::MonitorNotConnected)]
            ]
            .concat()
        );
    }

    #[test]
    fn all_switches_off_plans_nothing() {
        let plan = plan(RestoreConfig {
            workspaces: false,
            windows: false,
            focus: false,
        });
        assert_eq!(plan, RestorePlan::default());
    }

    #[test]
    fn plans_nothing_when_everything_is_in_place() {
        let snapshot = snapshot();
        let state = WmState {
            workspaces: vec![
                ws("1", "DP-1", true, true),
                ws("2", "eDP-1", true, false),
                ws("3", "DP-1", false, false),
            ],
            windows: vec![
                window(id(10, 100), "1"),
                window(id(11, 101), "3"),
                window(id(12, 102), "2"),
            ],
        };
        let plan = plan_restore(&snapshot, &state, &docked(), &ALL_ON);
        assert_eq!(plan.commands, []);
        let in_place = SkipReason::AlreadyInPlace;
        assert!(plan.skipped.contains(&skip_show("1", in_place)));
        assert!(plan.skipped.contains(&skip_show("2", in_place)));
        assert!(plan.skipped.contains(&skip_focus("1", in_place)));
    }

    #[test]
    fn falls_back_to_the_focused_output_when_the_focused_workspace_is_gone() {
        let mut snapshot = snapshot();
        snapshot.workspaces[0].focused = false;
        snapshot.workspaces[3].focused = true;
        let plan = plan_restore(&snapshot, &state(), &docked(), &ALL_ON);
        assert_eq!(plan.commands.last(), Some(&focus_out("eDP-1")));
        assert!(
            plan.skipped
                .contains(&skip_focus("9", SkipReason::WorkspaceGone))
        );
    }

    #[test]
    fn an_empty_snapshot_plans_nothing() {
        let plan = plan_restore(&WmSnapshot::default(), &state(), &docked(), &ALL_ON);
        assert_eq!(plan, RestorePlan::default());
    }
}
