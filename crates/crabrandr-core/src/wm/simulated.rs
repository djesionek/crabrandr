//! The plans of [`restore`](super::restore) and [`places`](super::places) carried out on a
//! model of i3, from many made-up arrangements on three monitors.
//!
//! The model does what i3 4.25.1 was seen to do: an output whose only workspace is moved away
//! gets a new one with the lowest free number, and an empty workspace closes when it is hidden.
//! So the name of a workspace that a plan wants to show can turn up on another monitor.

use std::collections::{BTreeMap, BTreeSet};

use super::{
    ContainerId, Window, WindowId, WmCommand, WmOutput, WmSnapshot, WmState, WorkspacePlace,
    WorkspaceSnapshot, WorkspaceState, X11WindowId,
    places::{Session, plan_places},
    restore::{KeepFocus, plan_restore, plan_session_start},
};
use crate::{
    config::RestoreConfig,
    model::{
        ConnectorName, Layout, MonitorId, OutputConfig, OutputSettings, Position, Reflection,
        RequestedMode, Rotation, Scale, Setup,
    },
};

const OUTPUTS: [&str; 3] = ["left", "middle", "right"];
const RUNS: u64 = 20_000;
const ALL_ON: RestoreConfig = RestoreConfig {
    workspaces: true,
    windows: true,
    focus: true,
};

fn monitor(n: usize) -> MonitorId {
    format!("edid:{}", n.to_string().repeat(64))
        .parse()
        .unwrap()
}

fn setup() -> Setup {
    let connected = (0..3).map(|n| (monitor(n), ConnectorName::new(OUTPUTS[n])));
    Setup::new(connected, None).unwrap()
}

fn outputs() -> Vec<WmOutput> {
    let output = |name: &&str| WmOutput {
        name: ConnectorName::new(*name),
        active: true,
    };
    OUTPUTS.iter().map(output).collect()
}

fn profile() -> Layout {
    let output = |n: usize| {
        let settings = OutputSettings {
            mode: RequestedMode {
                width: 1000,
                height: 1000,
                refresh: None,
                interlaced: false,
            },
            position: Position {
                x: 1000 * i32::try_from(n).unwrap(),
                y: 0,
            },
            rotation: Rotation::Normal,
            reflection: Reflection::Normal,
            scale: Scale::ONE,
            primary: n == 0,
        };
        (monitor(n), OutputConfig::Enabled(settings))
    };
    Layout {
        outputs: (0..3).map(output).collect(),
    }
}

/// Numbers that are the same in each run.
struct Dice(u64);

impl Dice {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from((self.0 >> 33) % n as u64).unwrap()
    }

    /// `1` to `7` in any order.
    fn names(&mut self) -> Vec<String> {
        let mut names: Vec<String> = (1..=7).map(|n: u32| n.to_string()).collect();
        for n in (1..names.len()).rev() {
            names.swap(n, self.below(n + 1));
        }
        names
    }

    /// One to seven workspaces on the three monitors, at least one on each. The last one of
    /// each is visible. One monitor has the focus.
    fn arrangement(&mut self) -> I3 {
        let mut names = self.names();
        names.truncate(3 + self.below(5));
        let mut i3 = I3 {
            focused: self.below(3),
            ..I3::default()
        };
        for (n, name) in names.into_iter().enumerate() {
            let on = if n < 3 { n } else { self.below(3) };
            i3.on[on].push(name);
        }
        i3
    }
}

#[derive(Debug, Clone, Default)]
struct I3 {
    /// The workspaces of each output, the visible one last.
    on: [Vec<String>; 3],
    /// The output with the focus.
    focused: usize,
    /// The workspace of each window.
    windows: Vec<String>,
}

impl I3 {
    /// i3 after its start: one empty workspace on each output.
    fn started(dice: &mut Dice) -> Self {
        let turn = dice.below(3);
        let mut i3 = Self {
            on: [0, 1, 2].map(|n| vec![((n + turn) % 3 + 1).to_string()]),
            focused: dice.below(3),
            ..Self::default()
        };
        if dice.below(2) == 0 {
            i3.on.swap(0, 1);
        }
        i3
    }

    fn place_of(&self, name: &str) -> Option<usize> {
        (0..3).find(|n| self.on[*n].iter().any(|w| w == name))
    }

    fn visible(&self, output: usize) -> &str {
        self.on[output].last().unwrap()
    }

    fn has_windows(&self, name: &str) -> bool {
        self.windows.iter().any(|w| w == name)
    }

    /// Hidden empty ones close.
    fn close(&mut self) {
        let used: BTreeSet<&String> = self.windows.iter().collect();
        for names in &mut self.on {
            let Some(visible) = names.pop() else { continue };
            names.retain(|name| used.contains(name));
            names.push(visible);
        }
    }

    fn focus(&mut self, name: &str) {
        let on = self.place_of(name).unwrap_or(self.focused);
        self.on[on].retain(|w| w != name);
        self.on[on].push(name.to_owned());
        self.focused = on;
        self.close();
    }

    fn open_window(&mut self, name: &str) {
        self.focus(name);
        self.windows.push(name.to_owned());
    }

    fn execute(&mut self, command: &WmCommand) {
        let index = |output: &ConnectorName| OUTPUTS.iter().position(|o| *o == output.as_str());
        match command {
            WmCommand::FocusOutput { output } => self.focused = index(output).unwrap(),
            WmCommand::FocusWorkspace { workspace } => self.focus(workspace),
            WmCommand::MoveWorkspaceToOutput { workspace, output } => {
                self.focus(workspace);
                let (from, to) = (self.focused, index(output).unwrap());
                if from == to {
                    return;
                }
                if self.on[from].len() == 1 {
                    let free = (1..).map(|n: u32| n.to_string());
                    let free = { free }.find(|n| self.place_of(n).is_none()).unwrap();
                    self.on[from].insert(0, free);
                }
                let moved = self.on[from].pop().unwrap();
                self.on[to].push(moved);
                self.focused = to;
                self.close();
            }
            WmCommand::MoveWindowToWorkspace { window, workspace } => {
                if self.place_of(workspace).is_none() {
                    self.on[self.focused].insert(0, workspace.clone());
                }
                let n = usize::try_from(window.get()).unwrap() - 1;
                self.windows[n].clone_from(workspace);
                self.close();
            }
        }
    }

    fn state(&self) -> WmState {
        let mut state = WmState::default();
        for (n, names) in self.on.iter().enumerate() {
            for name in names {
                let visible = name == self.visible(n);
                state.workspaces.push(WorkspaceState {
                    name: name.clone(),
                    output: ConnectorName::new(OUTPUTS[n]),
                    visible,
                    focused: visible && n == self.focused,
                });
            }
        }
        state.windows = (1_u32..)
            .zip(&self.windows)
            .map(|(n, workspace)| Window {
                id: WindowId {
                    container: ContainerId::new(n.into()),
                    x11: X11WindowId::new(n),
                },
                class: None,
                instance: None,
                workspace: workspace.clone(),
            })
            .collect();
        state
    }

    /// What the daemon records of this arrangement.
    fn snapshot(&self) -> WmSnapshot {
        let state = self.state();
        let workspaces = state.workspaces.into_iter().map(|w| WorkspaceSnapshot {
            monitor: monitor(self.place_of(&w.name).unwrap()),
            name: w.name,
            visible: w.visible,
            focused: w.focused,
        });
        WmSnapshot {
            workspaces: workspaces.collect(),
            windows: state.windows,
            ..WmSnapshot::default()
        }
    }

    /// Carries out `commands`. Each workspace they show on an output must be there in the end.
    fn carry_out(&mut self, commands: &[WmCommand]) {
        let mut shown = BTreeMap::new();
        for command in commands {
            self.execute(command);
        }
        for pair in commands.windows(2) {
            if let (
                WmCommand::FocusOutput { output },
                WmCommand::FocusWorkspace { workspace }
                | WmCommand::MoveWorkspaceToOutput { workspace, .. },
            ) = (&pair[0], &pair[1])
            {
                shown.insert(output.as_str(), workspace.as_str());
            }
        }
        for (output, workspace) in shown {
            let n = OUTPUTS.iter().position(|o| *o == output).unwrap();
            assert_eq!(self.visible(n), workspace, "on {output}: {self:?}");
        }
    }
}

/// Runs `check` on many arrangements, and says which one failed.
fn many(check: impl Fn(&mut Dice) + std::panic::RefUnwindSafe) {
    for run in 0..RUNS {
        let result = std::panic::catch_unwind(|| check(&mut Dice(run)));
        assert!(result.is_ok(), "failed in run {run}");
    }
}

fn start(snapshot: &WmSnapshot, i3: &mut I3) {
    let made_up = ["1", "2", "3"].map(str::to_owned);
    let (outputs, state) = (outputs(), i3.state());
    let (setup, profile) = (setup(), profile());
    let plan = plan_session_start(
        snapshot, &outputs, &state, &setup, &profile, &ALL_ON, &made_up,
    );
    i3.carry_out(&plan.commands);
}

#[test]
fn a_session_with_nothing_opened_starts_with_what_the_last_one_showed() {
    many(|dice| {
        let before = dice.arrangement();
        let mut i3 = I3::started(dice);
        let snapshot = WmSnapshot {
            windows: Vec::new(),
            ..before.snapshot()
        };
        start(&snapshot, &mut i3);
        for n in 0..3 {
            assert_eq!(i3.on[n], [before.visible(n)], "{before:?} {i3:?}");
        }
        assert_eq!(i3.focused, before.focused);
    });
}

/// The user has opened up to three workspaces with a window before the first restore.
#[test]
fn a_session_with_some_opened_shows_those_and_elsewhere_what_the_last_one_showed() {
    many(|dice| {
        let before = dice.arrangement();
        let mut i3 = I3::started(dice);
        for name in &dice.names()[..=dice.below(3)] {
            i3.focused = dice.below(3);
            i3.open_window(name);
        }
        let focused = i3.visible(i3.focused).to_owned();
        let used = i3.windows.clone();
        let snapshot = WmSnapshot {
            windows: Vec::new(),
            ..before.snapshot()
        };
        // Empty ones with a name i3 would not make up cannot be there.
        start(&snapshot, &mut i3);
        assert_eq!(i3.visible(i3.focused), focused);
        for name in &used {
            if let Some(home) = before.place_of(name) {
                assert_eq!(i3.place_of(name), Some(home), "{name} in {i3:?}");
            }
        }
        for n in 0..3 {
            let windows = i3.on[n].iter().any(|name| i3.has_windows(name));
            let visible = i3.visible(n);
            assert!(
                if windows {
                    i3.has_windows(visible)
                } else {
                    visible == before.visible(n)
                },
                "{before:?} {i3:?}"
            );
        }
    });
}

/// The same windows, moved about and with some of the workspaces left empty or closed.
#[test]
fn an_ordinary_restore_puts_everything_that_is_there_back() {
    many(|dice| {
        let windows = 1 + dice.below(5);
        let filled = |dice: &mut Dice| {
            let mut i3 = dice.arrangement();
            let names = i3.on.concat();
            i3.windows = (0..windows)
                .map(|_| names[dice.below(names.len())].clone())
                .collect();
            i3.close();
            i3
        };
        let (before, mut i3) = (filled(dice), filled(dice));
        let there = i3.on.concat();
        let (setup, profile) = (setup(), profile());
        let plan = plan_restore(
            &before.snapshot(),
            &outputs(),
            &i3.state(),
            &setup,
            &profile,
            &ALL_ON,
            KeepFocus::Output,
        );
        i3.carry_out(&plan.commands);
        for (now, then) in i3.windows.iter().zip(&before.windows) {
            if there.contains(then) {
                assert_eq!(now, then);
                assert_eq!(i3.place_of(now), before.place_of(now), "{before:?} {i3:?}");
            }
        }
        for n in 0..3 {
            if there.iter().any(|name| name == before.visible(n)) {
                assert_eq!(i3.visible(n), before.visible(n), "{before:?} {i3:?}");
            }
        }
    });
}

/// The first look at workspaces that were opened anywhere, all of them remembered as gone.
#[test]
fn placing_puts_each_with_windows_on_its_monitor_and_keeps_the_focus() {
    many(|dice| {
        let before = dice.arrangement();
        let mut i3 = I3::started(dice);
        for name in &dice.names()[..=dice.below(4)] {
            i3.focused = dice.below(3);
            i3.open_window(name);
        }
        let focused = i3.visible(i3.focused).to_owned();
        let mut snapshot = WmSnapshot::default();
        for w in before.snapshot().workspaces {
            snapshot.gone.push(WorkspacePlace {
                name: w.name,
                monitor: w.monitor,
            });
        }
        let none = BTreeSet::new();
        let session = Session {
            seen: &none,
            assigned: &[],
            recorded: false,
            arranged: false,
            replaced: &none,
            opened: &none,
        };
        let (setup, profile) = (setup(), profile());
        let plan = plan_places(
            &snapshot,
            &outputs(),
            &i3.state(),
            &setup,
            &profile,
            &session,
        );
        i3.carry_out(&plan.commands);
        assert_eq!(i3.visible(i3.focused), focused);
        for name in &i3.windows {
            if let Some(home) = before.place_of(name) {
                assert_eq!(i3.place_of(name), Some(home), "{name} in {i3:?}");
            }
        }
    });
}

/// `9` on the left, `2` to `4` in the middle with `4` visible, and `10` on the right. `3`, which
/// i3 made on the right, belongs in the middle. It is covered where it is: to move it first
/// would have i3 make a `4` on the right.
#[test]
fn a_made_up_workspace_that_will_be_covered_is_not_moved() {
    let names = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
    let before = I3 {
        on: [names(&["9"]), names(&["2", "3", "4"]), names(&["10"])],
        focused: 2,
        windows: Vec::new(),
    };
    let i3 = I3 {
        on: [names(&["1"]), names(&["2"]), names(&["3"])],
        ..I3::default()
    };
    let (setup, profile) = (setup(), profile());
    let plan = plan_session_start(
        &before.snapshot(),
        &outputs(),
        &i3.state(),
        &setup,
        &profile,
        &ALL_ON,
        &["1", "2", "3"].map(str::to_owned),
    );
    let moves = |c: &WmCommand| matches!(c, WmCommand::MoveWorkspaceToOutput { .. });
    assert!(!plan.commands.iter().any(moves), "{:?}", plan.commands);
}
