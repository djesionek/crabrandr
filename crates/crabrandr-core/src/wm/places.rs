//! Where a workspace goes that is there for the first time in a session of the window manager
//! with the active profile on screen (R-WM-8).
//!
//! The window manager creates a workspace on the focused output. [`plan_places`] moves one
//! that is new in the session to the monitor the active profile's snapshot has it on,
//! whether it was there when the snapshot was last updated ([`WmSnapshot::workspaces`]) or
//! went before that ([`WmSnapshot::gone`]).
//!
//! What the user sees stays: the focused workspace keeps the focus, also on another monitor,
//! and a monitor whose visible workspace is moved away shows the one it showed before. i3
//! closes a workspace that is empty and hidden, and makes up one for an output that has none
//! left. So the plan shows that earlier workspace again, which creates it if it was closed.
//! A workspace the window manager made up by itself, empty and without the focus, is not
//! moved but replaced in this way, if the monitor has a workspace to show instead.

use std::collections::{BTreeMap, BTreeSet};

use crate::model::{ConnectorName, Layout, MonitorId, Setup};

use super::{WmCommand, WmOutput, WmSnapshot, WmState, WorkspaceState, restore::active_output_of};

/// What [`plan_places`] planned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Placement {
    /// In the order they must be executed; empty when every workspace may stay.
    pub commands: Vec<WmCommand>,
    /// The workspaces the commands move.
    pub moved: Vec<String>,
    /// The workspaces the commands replace by another one, which closes them.
    pub replaced: Vec<String>,
}

/// What is known about the workspaces next to what the window manager shows.
pub struct Session<'a> {
    /// The workspaces that are not new: they were there before in this session, with this
    /// profile on screen.
    pub seen: &'a BTreeSet<String>,
    /// [`WmIntegration::assigned_workspaces`](super::WmIntegration::assigned_workspaces).
    /// Where the configuration puts a workspace wins.
    pub assigned: &'a [String],
    /// The snapshot was recorded since the last restore, in this session: what it shows was on
    /// screen at the last look.
    pub recorded: bool,
    /// The user may have moved or renamed workspaces since the last look: only those the
    /// window manager made up by itself are taken for new.
    pub arranged: bool,
    /// Workspaces that were replaced before and are there again. They stay.
    pub replaced: &'a BTreeSet<String>,
    /// Empty workspaces that the user may have opened before the first look of the session.
    /// They stay, and stay in front.
    pub opened: &'a BTreeSet<String>,
}

/// Whether one of the `assigned` names covers the workspace `name`. As in i3, a name that is
/// a number covers every workspace with that number, such as `5: web` for `5`.
pub fn is_assigned(assigned: &[String], name: &str) -> bool {
    let number = |text: &str| {
        let digits = text.len() - text.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        text[..digits].parse::<u32>().ok()
    };
    assigned.iter().any(|assigned| {
        assigned == name
            || (assigned.bytes().all(|b| b.is_ascii_digit())
                && number(assigned).is_some()
                && number(assigned) == number(name))
    })
}

/// A new workspace that is not on its monitor.
struct Stray<'a> {
    workspace: &'a WorkspaceState,
    /// The output it belongs on.
    home: &'a ConnectorName,
    /// Without windows and without the focus: made up by the window manager.
    idle: bool,
}

/// Plans where the workspaces of `state` go that are new in the session. See the
/// [module documentation](self). `snapshot` is the active profile's as last recorded,
/// `profile` its layout. A workspace without a remembered monitor, or whose monitor is off or
/// not connected, stays where it is.
pub fn plan_places(
    snapshot: &WmSnapshot,
    outputs: &[WmOutput],
    state: &WmState,
    setup: &Setup,
    profile: &Layout,
    session: &Session<'_>,
) -> Placement {
    let home = |monitor: &MonitorId| active_output_of(monitor, outputs, setup, profile).ok();
    // The one a monitor showed last comes first, then those that were there last.
    let remembered: Vec<(&str, &ConnectorName)> = {
        let (shown, hidden): (Vec<_>, Vec<_>) = snapshot.workspaces.iter().partition(|w| w.visible);
        shown
            .into_iter()
            .chain(hidden)
            .map(|w| (w.name.as_str(), &w.monitor))
            .chain(
                snapshot
                    .gone
                    .iter()
                    .rev()
                    .map(|place| (place.name.as_str(), &place.monitor)),
            )
            .filter_map(|(name, monitor)| Some((name, home(monitor)?)))
            .collect()
    };
    let strays: Vec<Stray> = state
        .workspaces
        .iter()
        .filter(|w| !session.seen.contains(&w.name) && !is_assigned(session.assigned, &w.name))
        .filter_map(|workspace| {
            let (_, home) = remembered
                .iter()
                .find(|(name, _)| *name == workspace.name)?;
            let empty = !state.windows.iter().any(|w| w.workspace == workspace.name);
            let idle = empty && !workspace.focused;
            let stays = (session.arranged && !idle)
                || (idle
                    && (session.replaced.contains(&workspace.name)
                        || session.opened.contains(&workspace.name)));
            (workspace.output != **home && !stays).then_some(Stray {
                workspace,
                home,
                idle,
            })
        })
        .collect();
    // Whether a hidden workspace is left on `output` when its visible one is moved away. The
    // window manager shows it then, the one visible last if there are several.
    let hides_one = |output: &ConnectorName| {
        state.workspaces.iter().any(|w| {
            !w.visible && w.output == *output && strays.iter().all(|s| s.workspace.name != w.name)
        })
    };
    // Whether `name` was visible at the last look.
    let was_shown = |name: &str| {
        session.recorded
            && snapshot
                .workspaces
                .iter()
                .any(|w| w.visible && w.name == name)
    };
    // What `output` shows once its visible workspace is moved away. One that is
    // closed and was not visible at the last look does not hide what is there.
    let instead = |output: &ConnectorName| {
        remembered.iter().find(|(name, home)| {
            *home == output
                && !is_assigned(session.assigned, name)
                && (was_shown(name)
                    || !hides_one(output)
                    || state.workspaces.iter().any(|w| w.name == *name))
                && state
                    .workspaces
                    .iter()
                    .all(|w| w.name != *name || w.output == *output)
        })
    };
    // Empty, so the window manager closed it when it was hidden and would show another one.
    let closed_while_shown =
        |name: &str| was_shown(name) && state.workspaces.iter().all(|w| w.name != name);
    let leaves = |output: &ConnectorName| {
        strays
            .iter()
            .any(|s| s.workspace.visible && s.workspace.output == *output)
    };
    // An idle workspace is moved only to take the place of one that is moved away, where
    // nothing else was shown before.
    let free = |output: &ConnectorName| {
        leaves(output)
            && !hides_one(output)
            && !instead(output).is_some_and(|(name, _)| was_shown(name))
    };
    let (moves, rest): (Vec<&Stray>, Vec<&Stray>) =
        strays.iter().partition(|s| !s.idle || free(s.home));
    let replaced: Vec<&Stray> = rest
        .into_iter()
        .filter(|s| instead(&s.workspace.output).is_some())
        .collect();
    if moves.is_empty() && replaced.is_empty() {
        return Placement::default();
    }

    let mut plan = Placement {
        commands: moves
            .iter()
            .map(|s| WmCommand::MoveWorkspaceToOutput {
                workspace: s.workspace.name.clone(),
                output: s.home.clone(),
            })
            .collect(),
        moved: moves.iter().map(|s| s.workspace.name.clone()).collect(),
        replaced: replaced.iter().map(|s| s.workspace.name.clone()).collect(),
    };
    if let ([only], []) = (&moves[..], &replaced[..])
        && only.workspace.focused
        && state
            .workspaces
            .iter()
            .any(|w| w.output == only.workspace.output && w.name != only.workspace.name)
        && !instead(&only.workspace.output).is_some_and(|(name, _)| closed_while_shown(name))
    {
        // The window manager shows the hidden workspace that was visible before.
        return plan;
    }

    // One with windows that comes to `output`, where the window manager shows it then.
    let arriving = |output: &ConnectorName| {
        let here = moves.iter().rfind(|s| !s.idle && s.home == output);
        here.map(|s| s.workspace.name.as_str())
    };
    // Empty and without the focus at the first look: made up by the window manager.
    let made_up = |w: &WorkspaceState| {
        !session.recorded
            && !w.focused
            && !session.opened.contains(&w.name)
            && !state
                .windows
                .iter()
                .any(|window| window.workspace == w.name)
    };
    // What each output that the commands touch shows in the end.
    let mut shown: BTreeMap<&ConnectorName, &str> = BTreeMap::new();
    for stray in moves.iter().chain(&replaced) {
        for output in [&stray.workspace.output, stray.home] {
            let moved_here = moves
                .iter()
                .filter(|s| s.workspace.visible && s.home == output)
                .max_by_key(|s| s.workspace.focused);
            let stays = state
                .workspaces
                .iter()
                .find(|w| w.visible && w.output == *output)
                .filter(|w| !leaves(output) && !(made_up(w) && arriving(output).is_some()));
            let name = match (moved_here, stays) {
                (Some(here), _) if here.workspace.focused => Some(here.workspace.name.as_str()),
                (_, Some(stays)) => Some(stays.name.as_str()),
                (Some(here), None) => Some(here.workspace.name.as_str()),
                (None, None) => {
                    // One that is closed does not come up in front of one with windows,
                    // unless it was visible at the last look.
                    let exists = |name: &str| state.workspaces.iter().any(|w| w.name == name);
                    let arriving = arriving(output);
                    instead(output)
                        .map(|(name, _)| *name)
                        .filter(|name| match arriving {
                            Some(_) => was_shown(name) || exists(name),
                            None => !hides_one(output) || was_shown(name),
                        })
                        .or(arriving)
                }
            };
            if let Some(name) = name {
                shown.insert(output, name);
            }
        }
    }
    // The focused workspace comes last.
    let focused = state.workspaces.iter().find(|w| w.focused).map(|w| {
        let moved = moves.iter().find(|s| s.workspace.name == w.name);
        (moved.map_or(&w.output, |s| s.home), w.name.as_str())
    });
    if let Some((output, _)) = focused {
        shown.remove(output);
    }
    for (output, name) in shown.into_iter().chain(focused) {
        plan.commands.extend([
            WmCommand::FocusOutput {
                output: output.clone(),
            },
            WmCommand::FocusWorkspace {
                workspace: name.to_owned(),
            },
        ]);
    }
    plan
}

#[cfg(test)]
mod tests;
