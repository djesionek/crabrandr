//! Restore planning (R-WM-3, R-WM-4, R-WM-5): from a profile's snapshot and what the window
//! manager shows now, the commands that put workspaces and windows back.
//!
//! [`plan_restore`] plans the steps of R-WM-3 in their order, each under its switch:
//!
//! 1. move each workspace to the output of its monitor (`restore.workspaces`);
//! 2. move each window to its workspace (`restore.windows`);
//! 3. show the previously visible workspace on each monitor (`restore.workspaces`);
//! 4. focus the previously focused workspace (`restore.focus`).
//!
//! A workspace belongs on the output its snapshot monitor is connected to. Monitors the
//! profile places at the same position mirror each other, and i3 keeps only one output of
//! such a group active. A snapshot names whichever monitor's output was the active one, so
//! the workspace goes to the active output of its monitor's group.
//!
//! Executing a command can change what is visible and focused beyond what it names (see
//! [`WmCommand`]):
//!
//! - Steps 3 and 4 come last.
//! - i3 closes a workspace that is hidden and empty. Showing a workspace that does not exist,
//!   or moving a window into one, creates it on the focused output. So the plan focuses the
//!   output a workspace belongs on before it shows the workspace in step 3, before step 2
//!   moves a window into a workspace that earlier commands may have emptied, and before
//!   step 4 focuses a workspace after earlier commands.
//! - When a plan has commands but no step 4 command, because `restore.focus` is off, the
//!   snapshot has no focused workspace or the focused workspace was skipped, it ends with
//!   [`WmCommand::FocusOutput`] for the output that has the focus now. The focus stays on
//!   that output, on the workspace step 3 left visible there. If no workspace has the focus
//!   now, that command is left out.
//!
//! The first restore of a session ([`KeepFocus::Workspace`]) works with workspaces that the
//! window manager has just made, and with a snapshot from an earlier session. In it step 3
//! also decides for a monitor that gets a workspace and whose previously visible one is gone:
//! if one with windows is there, it goes on showing that, or shows what was visible where it
//! comes from. An empty workspace is not put in front of one with windows, neither by step 3
//! nor by step 4; only the one that has the focus and keeps it stays in front.
//!
//! Workspaces are matched by name. Windows are matched by X11 window id, which no two live
//! windows share and which survives an i3 restart (R-WM-4). Container ids are not used for
//! matching, since i3 can give the container id of a closed window to a new one. A window
//! with the snapshot's X11 id but another class is a new window that reuses the id, and it
//! is skipped. Only what the snapshot holds is acted on, so windows opened after it was
//! taken are not touched. A window whose workspace no longer exists stays where it is:
//! moving it there would create the workspace on whichever output has the focus.
//!
//! A snapshot item that gets no command is reported in [`RestorePlan::skipped`] with the
//! reason: it is gone, its monitor is not connected or not active, or it is already where
//! the snapshot has it.

use std::collections::HashMap;

use crate::config::RestoreConfig;
use crate::model::{ConnectorName, Layout, MonitorId, OutputConfig, Setup};

use super::{
    Window, WindowId, WmCommand, WmOutput, WmSnapshot, WmState, WorkspaceSnapshot, WorkspaceState,
};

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
    /// No current window has the snapshot window's X11 window id.
    WindowGone,
    /// The window with the snapshot window's X11 window id has another class: a new window
    /// that got the id of a closed one.
    ClassChanged,
    /// The monitor the snapshot has the workspace on is not connected.
    MonitorNotConnected,
    /// Neither the monitor's output nor any output mirroring it is active in the window
    /// manager.
    OutputNotActive,
    /// The workspace is empty, and its monitor has one with windows to show.
    CoversWindows,
}

/// The active output a workspace on `monitor` belongs on: the monitor's own, or that of a
/// monitor the profile places at the same position (a mirror).
pub(super) fn active_output_of<'a>(
    monitor: &MonitorId,
    outputs: &[WmOutput],
    setup: &'a Setup,
    profile: &Layout,
) -> Result<&'a ConnectorName, SkipReason> {
    let is_active = |connector: &ConnectorName| {
        outputs
            .iter()
            .any(|output| output.active && output.name == *connector)
    };
    let connector = setup
        .connector_of(monitor)
        .ok_or(SkipReason::MonitorNotConnected)?;
    if is_active(connector) {
        return Ok(connector);
    }
    let position = |config: &OutputConfig| config.settings().map(|s| s.position);
    let Some(at) = profile.outputs.get(monitor).and_then(position) else {
        return Err(SkipReason::OutputNotActive);
    };
    profile
        .outputs
        .iter()
        .filter(|(_, config)| position(config) == Some(at))
        .filter_map(|(other, _)| setup.connector_of(other))
        .find(|other| is_active(other))
        .ok_or(SkipReason::OutputNotActive)
}

/// What has the focus after a restore whose fourth step plans no command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepFocus {
    /// The output that has it now.
    Output,
    /// The workspace that has it now, also when it is moved: in the first restore of a
    /// session it is what the user looks at (R-WM-8). That restore also puts no empty
    /// workspace in front of one with windows.
    Workspace,
}

/// Plans the restore of `snapshot` onto the window manager's current `outputs` and `state`,
/// with the monitors of `setup` and the active profile's layout `profile`. See the
/// [module documentation](self) for the steps and rules.
pub fn plan_restore(
    snapshot: &WmSnapshot,
    outputs: &[WmOutput],
    state: &WmState,
    setup: &Setup,
    profile: &Layout,
    switches: &RestoreConfig,
    keep_focus: KeepFocus,
) -> RestorePlan {
    let mut planner = Planner {
        snapshot,
        outputs,
        state,
        setup,
        profile,
        begins: keep_focus == KeepFocus::Workspace,
        windows_on: HashMap::new(),
        plan: RestorePlan::default(),
    };
    for window in &state.windows {
        let count = planner.windows_on.entry(window.workspace.as_str());
        *count.or_default() += 1;
    }
    if switches.workspaces {
        planner.move_workspaces();
    }
    if switches.windows {
        planner.move_windows(switches.workspaces);
    }
    if switches.workspaces {
        planner.show_workspaces();
    }
    let focus_planned = switches.focus && planner.focus_workspace(switches.workspaces);
    if !focus_planned
        && !planner.plan.commands.is_empty()
        && let Some(focused) = state.workspaces.iter().find(|w| w.focused)
    {
        let moved_to = planner.home_of(&focused.name, switches.workspaces);
        let commands = &mut planner.plan.commands;
        match (keep_focus, moved_to) {
            (KeepFocus::Workspace, Some(output)) => commands.extend([
                WmCommand::FocusOutput {
                    output: output.clone(),
                },
                WmCommand::FocusWorkspace {
                    workspace: focused.name.clone(),
                },
            ]),
            _ => commands.push(WmCommand::FocusOutput {
                output: focused.output.clone(),
            }),
        }
    }
    planner.plan
}

/// The inputs of [`plan_restore`] and the plan built so far.
struct Planner<'a> {
    snapshot: &'a WmSnapshot,
    outputs: &'a [WmOutput],
    state: &'a WmState,
    setup: &'a Setup,
    profile: &'a Layout,
    /// This is the first restore of a session.
    begins: bool,
    /// How many windows each workspace has, as the planned moves leave them.
    windows_on: HashMap<&'a str, usize>,
    plan: RestorePlan,
}

impl<'a> Planner<'a> {
    fn output_of(&self, monitor: &MonitorId) -> Result<&'a ConnectorName, SkipReason> {
        active_output_of(monitor, self.outputs, self.setup, self.profile)
    }

    /// The current state of a snapshot workspace and the output it belongs on.
    fn locate(
        &self,
        workspace: &WorkspaceSnapshot,
    ) -> Result<(&'a WorkspaceState, &'a ConnectorName), SkipReason> {
        let state: &'a WmState = self.state;
        let current = state
            .workspaces
            .iter()
            .find(|w| w.name == workspace.name)
            .ok_or(SkipReason::WorkspaceGone)?;
        Ok((current, self.output_of(&workspace.monitor)?))
    }

    /// Step 1.
    fn move_workspaces(&mut self) {
        for workspace in &self.snapshot.workspaces {
            let reason = match self.locate(workspace) {
                Ok((current, output)) if current.output == *output => SkipReason::AlreadyInPlace,
                Ok((_, output)) => {
                    self.plan.commands.push(WmCommand::MoveWorkspaceToOutput {
                        workspace: workspace.name.clone(),
                        output: output.clone(),
                    });
                    continue;
                }
                Err(reason) => reason,
            };
            self.plan.skipped.push(Skipped::MoveWorkspace {
                workspace: workspace.name.clone(),
                reason,
            });
        }
    }

    /// The output the workspace `name`, which exists now, is on once step 1 has run.
    fn home_of(&self, name: &str, workspaces_restored: bool) -> Option<&'a ConnectorName> {
        let state: &'a WmState = self.state;
        let moved = workspaces_restored
            .then(|| self.snapshot.workspaces.iter().find(|w| w.name == name))
            .flatten()
            .and_then(|w| self.locate(w).ok())
            .map(|(_, output)| output);
        moved.or_else(|| {
            state
                .workspaces
                .iter()
                .find(|w| w.name == name)
                .map(|w| &w.output)
        })
    }

    fn has_windows(&self, workspace: &str) -> bool {
        self.windows_on.get(workspace).is_some_and(|n| *n > 0)
    }

    /// In the first restore of a session, the workspace with windows that `output` shows
    /// though the snapshot does not say so: its `visible` one is gone or empty. `None` also
    /// when no workspace comes to `output`, which then goes on showing what it shows. If the
    /// user looks at an empty one, the command that keeps the focus there shows it again.
    fn instead_of(
        &self,
        visible: Option<&WorkspaceState>,
        output: &ConnectorName,
    ) -> Option<&'a WorkspaceState> {
        let gets_one = self.plan.commands.iter().any(|command| {
            matches!(command, WmCommand::MoveWorkspaceToOutput { output: to, .. } if to == output)
        });
        let has_windows = |w: &WorkspaceState| self.has_windows(&w.name);
        if !self.begins || !gets_one || visible.is_some_and(has_windows) {
            return None;
        }
        let state: &'a WmState = self.state;
        state
            .workspaces
            .iter()
            .filter(|w| has_windows(w) && self.home_of(&w.name, true) == Some(output))
            .max_by_key(|w| (w.focused, w.visible, w.output == *output))
    }

    /// Step 2. Keeps the count of windows on each workspace: a move into a workspace that has
    /// none left after earlier commands is preceded by focusing the workspace's output, since
    /// i3 may have closed it and the move then creates it again on the focused output.
    fn move_windows(&mut self, workspaces_restored: bool) {
        let state: &'a WmState = self.state;
        let snapshot: &'a WmSnapshot = self.snapshot;
        for window in &snapshot.windows {
            let target = window.workspace.as_str();
            let reason = match find_window(window, state) {
                Err(reason) => reason,
                Ok(_) if !state.workspaces.iter().any(|w| w.name == target) => {
                    SkipReason::WorkspaceGone
                }
                Ok(current) if current.workspace == target => SkipReason::AlreadyInPlace,
                Ok(current) => {
                    let may_be_closed = !self.has_windows(target) && !self.plan.commands.is_empty();
                    if may_be_closed && let Some(output) = self.home_of(target, workspaces_restored)
                    {
                        self.plan.commands.push(WmCommand::FocusOutput {
                            output: output.clone(),
                        });
                    }
                    if let Some(count) = self.windows_on.get_mut(current.workspace.as_str()) {
                        *count -= 1;
                    }
                    *self.windows_on.entry(target).or_default() += 1;
                    self.plan.commands.push(WmCommand::MoveWindowToWorkspace {
                        window: current.id.container,
                        workspace: window.workspace.clone(),
                    });
                    continue;
                }
            };
            self.plan.skipped.push(Skipped::MoveWindow {
                window: window.id,
                reason,
            });
        }
    }

    /// Step 3. A workspace already visible on its monitor needs no command only if nothing
    /// was planned before, because any earlier command may have changed what is visible.
    fn show_workspaces(&mut self) {
        let nothing_planned = self.plan.commands.is_empty();
        let instead = self.shown_instead();
        for workspace in self.snapshot.workspaces.iter().filter(|w| w.visible) {
            let reason = match self.locate(workspace) {
                Ok((current, output))
                    if nothing_planned && current.visible && current.output == *output =>
                {
                    SkipReason::AlreadyInPlace
                }
                Ok((_, output)) if instead.iter().any(|(on, _)| *on == output) => {
                    SkipReason::CoversWindows
                }
                Ok((_, output)) => {
                    self.show(output, &workspace.name);
                    continue;
                }
                Err(reason) => reason,
            };
            self.plan.skipped.push(Skipped::ShowWorkspace {
                workspace: workspace.name.clone(),
                reason,
            });
        }
        for (output, workspace) in instead {
            self.show(output, &workspace.name);
        }
    }

    fn show(&mut self, output: &ConnectorName, workspace: &str) {
        self.plan.commands.extend([
            WmCommand::FocusOutput {
                output: output.clone(),
            },
            WmCommand::FocusWorkspace {
                workspace: workspace.to_owned(),
            },
        ]);
    }

    /// The outputs that show another workspace than the snapshot says, and which
    /// ([`instead_of`](Self::instead_of)).
    fn shown_instead(&self) -> Vec<(&'a ConnectorName, &'a WorkspaceState)> {
        let outputs: &'a [WmOutput] = self.outputs;
        outputs
            .iter()
            .filter_map(|output| {
                let visible = self
                    .snapshot
                    .workspaces
                    .iter()
                    .filter(|w| w.visible)
                    .filter_map(|w| self.locate(w).ok())
                    .find(|(_, on)| **on == output.name)
                    .map(|(current, _)| current);
                Some((&output.name, self.instead_of(visible, &output.name)?))
            })
            .collect()
    }

    /// Step 4. Returns whether a focus command was planned. Nothing is reported when the
    /// snapshot has no focused workspace. A workspace whose monitor is not connected or not
    /// active is skipped, as in steps 1 and 3: it is not on a monitor of the snapshot, and
    /// focusing it would show it over whatever is visible on the output it sits on. After
    /// earlier commands, the workspace's output is focused first: a command may have emptied
    /// and so closed the workspace, and focusing it then creates it on the focused output.
    fn focus_workspace(&mut self, workspaces_restored: bool) -> bool {
        let Some(workspace) = self.snapshot.workspaces.iter().find(|w| w.focused) else {
            return false;
        };
        let reason = match self.locate(workspace) {
            Ok((current, _)) if self.plan.commands.is_empty() && current.focused => {
                SkipReason::AlreadyInPlace
            }
            Ok((current, output))
                if workspaces_restored && self.instead_of(Some(current), output).is_some() =>
            {
                SkipReason::CoversWindows
            }
            Ok(_) => {
                if !self.plan.commands.is_empty()
                    && let Some(output) = self.home_of(&workspace.name, workspaces_restored)
                {
                    self.plan.commands.push(WmCommand::FocusOutput {
                        output: output.clone(),
                    });
                }
                self.plan.commands.push(WmCommand::FocusWorkspace {
                    workspace: workspace.name.clone(),
                });
                return true;
            }
            Err(reason) => reason,
        };
        self.plan.skipped.push(Skipped::FocusWorkspace {
            workspace: workspace.name.clone(),
            reason,
        });
        false
    }
}

/// The current window that is the snapshot's `window`: the one with its X11 window id,
/// if it has the same class (R-WM-4).
fn find_window<'s>(window: &Window, state: &'s WmState) -> Result<&'s Window, SkipReason> {
    let current = state
        .windows
        .iter()
        .find(|w| w.id.x11 == window.id.x11)
        .ok_or(SkipReason::WindowGone)?;
    if current.class != window.class {
        return Err(SkipReason::ClassChanged);
    }
    Ok(current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{OutputSettings, Position, Reflection, RequestedMode, Rotation, Scale};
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

    /// The panel on the left, the external monitor on the right.
    fn docked_profile() -> Layout {
        Layout {
            outputs: [
                (MonitorId::Internal, enabled(0)),
                (external(), enabled(1920)),
            ]
            .into(),
        }
    }

    fn output(name: &str, active: bool) -> WmOutput {
        WmOutput {
            name: connector(name),
            active,
        }
    }

    /// Plans with the docked profile's layout and every connected monitor's output active.
    fn plan_with(
        snapshot: &WmSnapshot,
        state: &WmState,
        setup: &Setup,
        switches: &RestoreConfig,
    ) -> RestorePlan {
        let outputs: Vec<WmOutput> = setup
            .monitors()
            .map(|(_, connector)| output(connector.as_str(), true))
            .collect();
        plan_restore(
            snapshot,
            &outputs,
            state,
            setup,
            &docked_profile(),
            switches,
            KeepFocus::Output,
        )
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
            gone: Vec::new(),
        }
    }

    /// After undocking and docking again: i3 moved everything to the panel and made "4" on
    /// the external monitor; the user moved window 10 to "2", focused "2" and opened windows
    /// 20 on "4" and 21 on "1".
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
                window(id(21, 201), "1"),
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
        plan_with(&snapshot(), &state(), &docked(), &switches)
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
                focus_out("DP-1"),
                focus_ws("1"),
            ]
        );
        assert_eq!(plan.skipped, [workspace_skips(), window_skips()].concat());
    }

    #[test]
    fn leaves_windows_opened_after_the_snapshot_alone() {
        let plan = plan(ALL_ON);
        let touches_new_window = plan.commands.iter().any(
            |c| matches!(c, WmCommand::MoveWindowToWorkspace { window, .. } if window.get() >= 20),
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
        let plan = plan_with(&snapshot(), &state, &docked(), &ALL_ON);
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
            gone: Vec::new(),
        };
        let mut state = WmState {
            workspaces: vec![ws("1", "eDP-1", true, true), ws("2", "eDP-1", false, false)],
            windows: vec![window(id(10, 300), "2")],
        };
        let plan = plan_with(&snapshot, &state, &docked(), &ALL_ON);
        assert_eq!(plan.commands, []);
        assert_eq!(
            plan.skipped,
            [skip_window(id(10, 100), SkipReason::WindowGone)]
        );

        // The snapshot's window is still there, in another container: it is the one moved.
        state.windows.push(window(id(30, 100), "2"));
        let plan = plan_with(&snapshot, &state, &docked(), &ALL_ON);
        assert_eq!(plan.commands, [move_win(30, "1"), focus_out("eDP-1")]);
    }

    #[test]
    fn skips_workspaces_whose_monitor_is_not_connected() {
        let undocked = Setup::new([(MonitorId::Internal, connector("eDP-1"))], None).unwrap();
        let plan = plan_with(&snapshot(), &state(), &undocked, &ALL_ON);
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
            [window_moves(), vec![focus_out("eDP-1"), focus_ws("1")]].concat()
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
            [
                workspace_moves(),
                shows(),
                vec![focus_out("DP-1"), focus_ws("1")]
            ]
            .concat()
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
        let plan = plan_with(&snapshot(), &state, &docked(), &switches);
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
        let plan = plan_with(&snapshot(), &state(), &undocked, &switches);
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
    fn swapped_windows_recreate_a_closed_workspace_on_its_output() {
        // X belongs on "2", Y on "5"; the user swapped them. Moving X to "2" empties "5",
        // which i3 closes because it is hidden: moving Y there creates it on the focused
        // output, so DP-1 is focused first.
        let (x, y) = (id(30, 300), id(31, 301));
        let snapshot = WmSnapshot {
            workspaces: vec![
                snap_ws("1", MonitorId::Internal, true, true),
                snap_ws("2", MonitorId::Internal, false, false),
                snap_ws("4", external(), true, false),
                snap_ws("5", external(), false, false),
            ],
            windows: vec![window(x, "2"), window(y, "5")],
            gone: Vec::new(),
        };
        let state = WmState {
            workspaces: vec![
                ws("1", "eDP-1", true, true),
                ws("2", "eDP-1", false, false),
                ws("4", "DP-1", true, false),
                ws("5", "DP-1", false, false),
            ],
            windows: vec![window(x, "5"), window(y, "2")],
        };
        let plan = plan_with(&snapshot, &state, &docked(), &ALL_ON);
        assert_eq!(
            plan.commands,
            [
                move_win(30, "2"),
                focus_out("DP-1"),
                move_win(31, "5"),
                focus_out("eDP-1"),
                focus_ws("1"),
                focus_out("DP-1"),
                focus_ws("4"),
                focus_out("eDP-1"),
                focus_ws("1"),
            ]
        );

        // Without workspace restore, "5" is recreated on the output it is on now.
        let switches = RestoreConfig {
            workspaces: false,
            ..ALL_ON
        };
        let plan = plan_with(&snapshot, &state, &docked(), &switches);
        assert_eq!(
            plan.commands,
            [
                move_win(30, "2"),
                focus_out("DP-1"),
                move_win(31, "5"),
                focus_out("eDP-1"),
                focus_ws("1"),
            ]
        );
    }

    #[test]
    fn focuses_the_output_before_a_workspace_earlier_commands_may_have_closed() {
        // "3" had the focus and is hidden on DP-1 now, holding only W, which belongs on
        // "1". Moving W empties "3" and i3 closes it: focusing "3" then creates it again on
        // the focused output, so DP-1 is focused first.
        let w = id(30, 300);
        let snapshot = WmSnapshot {
            workspaces: vec![
                snap_ws("1", MonitorId::Internal, true, false),
                snap_ws("3", external(), true, true),
            ],
            windows: vec![window(w, "1")],
            gone: Vec::new(),
        };
        let state = WmState {
            workspaces: vec![
                ws("1", "eDP-1", true, true),
                ws("3", "DP-1", false, false),
                ws("4", "DP-1", true, false),
            ],
            windows: vec![window(w, "3"), window(id(31, 301), "4")],
        };
        let switches = RestoreConfig {
            workspaces: false,
            ..ALL_ON
        };
        let plan = plan_with(&snapshot, &state, &docked(), &switches);
        assert_eq!(
            plan.commands,
            [move_win(30, "1"), focus_out("DP-1"), focus_ws("3")]
        );
        assert_eq!(plan.skipped, []);
    }

    #[test]
    fn skips_a_window_whose_class_changed() {
        // Window 100 closed and its X11 id went to a new window of another class.
        let mut old = window(id(10, 100), "1");
        old.class = Some("Firefox".into());
        let mut new = window(id(40, 100), "2");
        new.class = Some("XTerm".into());
        let snapshot = WmSnapshot {
            workspaces: vec![],
            windows: vec![old],
            gone: Vec::new(),
        };
        let state = WmState {
            workspaces: vec![ws("1", "eDP-1", true, true), ws("2", "eDP-1", false, false)],
            windows: vec![new],
        };
        let plan = plan_with(&snapshot, &state, &docked(), &ALL_ON);
        assert_eq!(plan.commands, []);
        assert_eq!(
            plan.skipped,
            [skip_window(id(10, 100), SkipReason::ClassChanged)]
        );
    }

    /// Panel and external monitor mirrored: both at the origin.
    fn mirror_profile() -> Layout {
        Layout {
            outputs: [(MonitorId::Internal, enabled(0)), (external(), enabled(0))].into(),
        }
    }

    #[test]
    fn maps_a_mirrored_monitor_to_the_active_output_of_its_group() {
        // The snapshot was taken while i3 kept DP-1 of the mirror; now it keeps eDP-1.
        let snapshot = WmSnapshot {
            workspaces: vec![snap_ws("1", external(), true, true)],
            windows: vec![],
            gone: Vec::new(),
        };
        let state = WmState {
            workspaces: vec![ws("1", "eDP-1", true, true)],
            windows: vec![],
        };
        let outputs = [output("eDP-1", true), output("DP-1", false)];
        let plan = plan_restore(
            &snapshot,
            &outputs,
            &state,
            &docked(),
            &mirror_profile(),
            &ALL_ON,
            KeepFocus::Output,
        );
        assert_eq!(plan.commands, []);
        assert_eq!(
            plan.skipped,
            [
                skip_move_ws("1", SkipReason::AlreadyInPlace),
                skip_show("1", SkipReason::AlreadyInPlace),
                skip_focus("1", SkipReason::AlreadyInPlace),
            ]
        );

        // Workspace "2" sits elsewhere: it goes to the active output of the mirror.
        let snapshot = WmSnapshot {
            workspaces: vec![snap_ws("2", external(), false, false)],
            windows: vec![],
            gone: Vec::new(),
        };
        let state = WmState {
            workspaces: vec![ws("1", "eDP-1", true, true), ws("2", "HDMI-1", true, false)],
            windows: vec![],
        };
        let plan = plan_restore(
            &snapshot,
            &outputs,
            &state,
            &docked(),
            &mirror_profile(),
            &ALL_ON,
            KeepFocus::Output,
        );
        assert_eq!(plan.commands, [move_ws("2", "eDP-1"), focus_out("eDP-1")]);
    }

    #[test]
    fn skips_a_workspace_whose_outputs_are_all_inactive() {
        let snapshot = WmSnapshot {
            workspaces: vec![snap_ws("1", external(), true, true)],
            windows: vec![],
            gone: Vec::new(),
        };
        let state = WmState {
            workspaces: vec![ws("1", "eDP-1", true, true)],
            windows: vec![],
        };
        let outputs = [output("eDP-1", true), output("DP-1", false)];
        let plan = plan_restore(
            &snapshot,
            &outputs,
            &state,
            &docked(),
            &docked_profile(),
            &ALL_ON,
            KeepFocus::Output,
        );
        assert_eq!(plan.commands, []);
        let inactive = SkipReason::OutputNotActive;
        assert_eq!(
            plan.skipped,
            [
                skip_move_ws("1", inactive),
                skip_show("1", inactive),
                skip_focus("1", inactive),
            ]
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
        let plan = plan_with(&snapshot, &state, &docked(), &ALL_ON);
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
        let plan = plan_with(&snapshot, &state(), &docked(), &ALL_ON);
        assert_eq!(plan.commands.last(), Some(&focus_out("eDP-1")));
        assert!(
            plan.skipped
                .contains(&skip_focus("9", SkipReason::WorkspaceGone))
        );
    }

    #[test]
    fn an_empty_snapshot_plans_nothing() {
        let plan = plan_with(&WmSnapshot::default(), &state(), &docked(), &ALL_ON);
        assert_eq!(plan, RestorePlan::default());
    }

    /// At the start of a session the focus stays with the workspace, in others with the
    /// output (R-WM-8, R-WM-5).
    #[test]
    fn a_first_restore_keeps_the_focus_on_the_workspace_it_moves() {
        let mut snapshot = snapshot();
        snapshot.windows.clear();
        // The one focused before is gone.
        snapshot.workspaces[0].focused = false;
        snapshot.workspaces[3].focused = true;
        let state = WmState {
            workspaces: vec![ws("3", "eDP-1", true, true), ws("2", "DP-1", true, false)],
            windows: Vec::new(),
        };
        let outputs = [output("eDP-1", true), output("DP-1", true)];
        let end = |keep| {
            let plan = plan_restore(
                &snapshot,
                &outputs,
                &state,
                &docked(),
                &docked_profile(),
                &ALL_ON,
                keep,
            );
            assert!(plan.commands.contains(&move_ws("3", "DP-1")));
            plan.commands[plan.commands.len() - 2..].to_vec()
        };
        assert_eq!(
            end(KeepFocus::Workspace),
            [focus_out("DP-1"), focus_ws("3")]
        );
        assert_eq!(end(KeepFocus::Output)[1], focus_out("eDP-1"));
    }

    /// The plan of the first restore of a session, with `1` and `2` shown on the panel and the
    /// external monitor in the snapshot and `3` and `4` hidden behind them.
    fn first_plan(state: &WmState, keep_focus: KeepFocus) -> RestorePlan {
        let snapshot = WmSnapshot {
            workspaces: vec![
                snap_ws("1", MonitorId::Internal, true, false),
                snap_ws("2", external(), true, true),
                snap_ws("3", MonitorId::Internal, false, false),
                snap_ws("4", external(), false, false),
            ],
            ..WmSnapshot::default()
        };
        let outputs = [output("eDP-1", true), output("DP-1", true)];
        plan_restore(
            &snapshot,
            &outputs,
            state,
            &docked(),
            &docked_profile(),
            &ALL_ON,
            keep_focus,
        )
    }

    /// The workspace each output is told to show last.
    fn shown_last(plan: &RestorePlan) -> HashMap<String, String> {
        let mut shown = HashMap::new();
        for pair in plan.commands.windows(2) {
            if let [
                WmCommand::FocusOutput { output },
                WmCommand::FocusWorkspace { workspace },
            ] = pair
            {
                shown.insert(output.as_str().to_owned(), workspace.clone());
            }
        }
        shown
    }

    /// i3 made `2` for the panel, where nobody used it. The user opened `4`, which belongs on
    /// the same monitor.
    #[test]
    fn a_first_restore_puts_no_empty_workspace_in_front_of_windows() {
        let state = WmState {
            workspaces: vec![
                ws("3", "DP-1", true, true),
                ws("4", "DP-1", false, false),
                ws("2", "eDP-1", true, false),
            ],
            windows: vec![window(id(1, 1), "3"), window(id(2, 2), "4")],
        };
        let plan = first_plan(&state, KeepFocus::Workspace);
        let expected = [("eDP-1", "3"), ("DP-1", "4")];
        let expected = expected.map(|(o, w)| (o.to_owned(), w.to_owned())).into();
        assert_eq!(shown_last(&plan), expected, "{plan:?}");
        for skipped in [
            skip_show("2", SkipReason::CoversWindows),
            skip_focus("2", SkipReason::CoversWindows),
        ] {
            assert!(plan.skipped.contains(&skipped), "{skipped:?} in {plan:?}");
        }
        // Any other restore goes by the snapshot.
        let plan = first_plan(&state, KeepFocus::Output);
        assert_eq!(shown_last(&plan)["DP-1"], "2", "{plan:?}");
    }

    /// The same when the snapshot does not say what the monitor shows: it goes on showing
    /// `4`, and not `2`, which is moved there last.
    #[test]
    fn a_first_restore_leaves_a_monitor_its_windows_when_what_it_showed_is_gone() {
        let state = WmState {
            workspaces: vec![
                ws("1", "eDP-1", true, true),
                ws("3", "DP-1", true, false),
                ws("2", "eDP-1", false, false),
            ],
            windows: vec![window(id(1, 1), "3"), window(id(2, 2), "1")],
        };
        let mut snapshot = WmSnapshot {
            workspaces: vec![
                snap_ws("3", external(), false, false),
                snap_ws("2", external(), false, false),
            ],
            ..WmSnapshot::default()
        };
        let plan = |snapshot: &WmSnapshot| {
            plan_restore(
                snapshot,
                &[output("eDP-1", true), output("DP-1", true)],
                &state,
                &docked(),
                &docked_profile(),
                &ALL_ON,
                KeepFocus::Workspace,
            )
        };
        let expected = [("eDP-1", "1"), ("DP-1", "3")];
        let expected = expected.map(|(o, w)| (o.to_owned(), w.to_owned())).into();
        assert_eq!(shown_last(&plan(&snapshot)), expected);
        // Nothing comes to a monitor: it is left alone.
        snapshot.workspaces.pop();
        assert_eq!(plan(&snapshot).commands, []);
    }
}
