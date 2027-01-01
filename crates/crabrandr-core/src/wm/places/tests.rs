use super::*;
use crate::model::{
    OutputConfig, OutputSettings, Position, Reflection, RequestedMode, Rotation, Scale,
};
use crate::wm::{ContainerId, Window, WindowId, WorkspacePlace, WorkspaceSnapshot, X11WindowId};

const PANEL: &str = "eDP-1";
const DOCK: &str = "DP-1";

fn external() -> MonitorId {
    format!("edid:{}", "a".repeat(64)).parse().unwrap()
}

fn connector(name: &str) -> ConnectorName {
    ConnectorName::new(name)
}

fn setup() -> Setup {
    Setup::new(
        [
            (MonitorId::Internal, connector(PANEL)),
            (external(), connector(DOCK)),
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

fn profile(external_x: i32) -> Layout {
    Layout {
        outputs: [
            (MonitorId::Internal, enabled(0)),
            (external(), enabled(external_x)),
        ]
        .into(),
    }
}

fn outputs(active: &[&str]) -> Vec<WmOutput> {
    [PANEL, DOCK]
        .iter()
        .map(|name| WmOutput {
            name: connector(name),
            active: active.contains(name),
        })
        .collect()
}

/// `shown` is "visible", "focused" or "".
fn ws(name: &str, output: &str, shown: &str) -> WorkspaceState {
    WorkspaceState {
        name: name.to_owned(),
        output: connector(output),
        visible: !shown.is_empty(),
        focused: shown == "focused",
    }
}

/// The `workspaces`, with a window on each of `used`.
fn state(workspaces: Vec<WorkspaceState>, used: &[&str]) -> WmState {
    WmState {
        workspaces,
        windows: (1..)
            .zip(used)
            .map(|(n, name)| Window {
                id: WindowId {
                    container: ContainerId::new(n),
                    x11: X11WindowId::new(n as u32),
                },
                class: None,
                instance: None,
                workspace: (*name).to_owned(),
            })
            .collect(),
    }
}

/// `1` and `6` were shown on the panel and the dock; `2` and, not there at the moment, `5`
/// belong on the dock, `3` on the panel.
fn snapshot() -> WmSnapshot {
    let there = |name: &str, monitor, visible| WorkspaceSnapshot {
        name: name.to_owned(),
        monitor,
        visible,
        focused: false,
    };
    let gone = |name: &str, monitor| WorkspacePlace {
        name: name.to_owned(),
        monitor,
    };
    WmSnapshot {
        workspaces: vec![
            there("2", external(), false),
            there("1", MonitorId::Internal, true),
            there("6", external(), true),
        ],
        windows: Vec::new(),
        gone: vec![gone("3", MonitorId::Internal), gone("5", external())],
    }
}

fn move_ws(name: &str, output: &str) -> WmCommand {
    WmCommand::MoveWorkspaceToOutput {
        workspace: name.to_owned(),
        output: connector(output),
    }
}

/// The same once another output may have got a workspace of that name.
fn show_moved(output: &str, workspace: &str) -> [WmCommand; 2] {
    let [focus, _] = show(output, workspace);
    [focus, move_ws(workspace, output)]
}

/// Shows `name` on `output`.
fn show(output: &str, name: &str) -> [WmCommand; 2] {
    [
        WmCommand::FocusOutput {
            output: connector(output),
        },
        WmCommand::FocusWorkspace {
            workspace: name.to_owned(),
        },
    ]
}

#[derive(Default)]
struct Known {
    recorded: bool,
    seen: BTreeSet<String>,
    assigned: Vec<String>,
    arranged: bool,
    replaced: BTreeSet<String>,
}

fn names(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn seen(seen: &[&str]) -> Known {
    Known {
        recorded: true,
        seen: names(seen),
        ..Known::default()
    }
}

fn plan_on(active: &[&str], external_x: i32, state: &WmState, known: &Known) -> Placement {
    plan_places(
        &snapshot(),
        &outputs(active),
        state,
        &setup(),
        &profile(external_x),
        &Session {
            seen: &known.seen,
            assigned: &known.assigned,
            recorded: known.recorded,
            arranged: known.arranged,
            replaced: &known.replaced,
            opened: &BTreeSet::new(),
        },
    )
}

fn plan(state: &WmState, known: &Known) -> Placement {
    plan_on(&[PANEL, DOCK], 1920, state, known)
}

/// `5` opened by key on the panel, which has `1` with a window.
fn opened() -> WmState {
    state(
        vec![
            ws("1", PANEL, ""),
            ws("5", PANEL, "focused"),
            ws("6", DOCK, "visible"),
        ],
        &["1"],
    )
}

#[test]
fn a_new_workspace_goes_to_its_monitor_and_keeps_the_focus() {
    let plan = plan(&opened(), &seen(&["1", "6"]));
    // The window manager shows `1` again by itself, and `5` with the focus where it goes.
    assert_eq!(plan.commands, [move_ws("5", DOCK)]);
    assert_eq!(plan.moved, ["5"]);
    assert_eq!(plan.replaced, [] as [&str; 0]);
}

#[test]
fn the_workspace_the_new_one_hid_is_shown_again_though_it_was_closed() {
    // `1` was empty.
    let state = state(
        vec![ws("5", PANEL, "focused"), ws("6", DOCK, "visible")],
        &["5"],
    );
    let mut expected = vec![move_ws("5", DOCK)];
    expected.extend(show(PANEL, "1"));
    expected.extend(show(DOCK, "5"));
    assert_eq!(plan(&state, &seen(&["1", "6"])).commands, expected);
}

/// i3 would show `2` instead, which was hidden all the time.
#[test]
fn the_closed_workspace_is_shown_again_though_another_one_is_hidden_there() {
    let mut snapshot = snapshot();
    snapshot.workspaces[0].monitor = MonitorId::Internal;
    let known = seen(&["1", "2", "6"]);
    let plan = |one: Option<WorkspaceState>| {
        let mut state = state(
            vec![
                ws("2", PANEL, ""),
                ws("5", PANEL, "focused"),
                ws("6", DOCK, "visible"),
            ],
            &["2", "5"],
        );
        state.workspaces.extend(one);
        let session = Session {
            seen: &known.seen,
            assigned: &known.assigned,
            recorded: known.recorded,
            arranged: false,
            replaced: &known.replaced,
            opened: &BTreeSet::new(),
        };
        plan_places(
            &snapshot,
            &outputs(&[PANEL, DOCK]),
            &state,
            &setup(),
            &profile(1920),
            &session,
        )
        .commands
    };
    let mut expected = vec![move_ws("5", DOCK)];
    expected.extend(show(PANEL, "1"));
    expected.extend(show(DOCK, "5"));
    assert_eq!(plan(None), expected);
    // Still there: i3 shows it by itself.
    assert_eq!(plan(Some(ws("1", PANEL, ""))), [move_ws("5", DOCK)]);
}

/// At the first look the snapshot is the last session's, in which the panel showed `1`: that
/// one does not come up in place of what the panel showed in this session.
#[test]
fn what_the_last_session_showed_does_not_hide_what_is_there_in_this_one() {
    let first_look = |workspaces: Vec<WorkspaceState>, used: &[&str]| {
        plan(&state(workspaces, used), &Known::default()).commands
    };
    let opened = vec![
        ws("3", PANEL, ""),
        ws("5", PANEL, "focused"),
        ws("6", DOCK, "visible"),
    ];
    assert_eq!(
        first_look(opened.clone(), &["3", "5"]),
        [move_ws("5", DOCK)]
    );
    // Two that are moved, and two that the panel hides, `1` among them: i3 knows which of
    // them was visible.
    let mut more = opened.clone();
    more.insert(1, ws("2", PANEL, ""));
    more.insert(1, ws("1", PANEL, ""));
    let mut expected = vec![move_ws("2", DOCK), move_ws("5", DOCK)];
    expected.extend(show(DOCK, "5"));
    assert_eq!(first_look(more, &["3", "1", "2", "5"]), expected);
    // Nothing else is there: better than what i3 makes up.
    let mut expected = vec![move_ws("5", DOCK)];
    expected.extend(show(PANEL, "1"));
    expected.extend(show(DOCK, "5"));
    assert_eq!(first_look(opened[1..].to_vec(), &["5"]), expected);
}

/// `3` is empty and nobody opened it. It goes to the panel only if the panel has nothing else
/// to show.
#[test]
fn a_made_up_workspace_does_not_cover_what_a_monitor_showed() {
    let look = |hidden: Option<WorkspaceState>, known: &Known| {
        let mut state = state(
            vec![ws("5", PANEL, "focused"), ws("3", DOCK, "visible")],
            &["5", "8"],
        );
        state.workspaces.extend(hidden);
        plan(&state, known).commands
    };
    let moves_3 = |commands: &[WmCommand]| commands.contains(&move_ws("3", PANEL));
    assert!(moves_3(&look(None, &Known::default())));

    // i3 shows `8` again, which has a window.
    let mut expected = vec![move_ws("5", DOCK)];
    expected.extend(show(DOCK, "5"));
    let hidden = Some(ws("8", PANEL, ""));
    assert_eq!(look(hidden, &Known::default()), expected);

    // `1` was visible and is closed.
    let mut expected = vec![move_ws("5", DOCK)];
    expected.extend(show(PANEL, "1"));
    expected.extend(show(DOCK, "5"));
    assert_eq!(look(None, &seen(&["1"])), expected);
}

/// A hidden one that is moved to a monitor whose visible one leaves does not show up there,
/// and neither does `6`, which the last session showed.
#[test]
fn a_hidden_workspace_that_arrives_does_not_hide_what_is_there() {
    let state = state(
        vec![
            ws("2", PANEL, ""),
            ws("1", DOCK, "focused"),
            ws("5", DOCK, ""),
            ws("8", PANEL, "visible"),
        ],
        &["1", "2", "5", "8"],
    );
    let mut expected = vec![move_ws("2", DOCK), move_ws("1", PANEL)];
    expected.extend(show(DOCK, "5"));
    expected.extend(show(PANEL, "1"));
    assert_eq!(plan(&state, &Known::default()).commands, expected);
}

#[test]
fn a_hidden_new_workspace_changes_neither_what_is_shown_nor_the_focus() {
    // A window was sent to `5`, by a rule say.
    let state = state(
        vec![
            ws("1", PANEL, "focused"),
            ws("5", PANEL, ""),
            ws("6", DOCK, "visible"),
        ],
        &["5"],
    );
    let mut expected = vec![move_ws("5", DOCK)];
    // `1` and `6` are empty and may be closed.
    expected.extend(show_moved(DOCK, "6"));
    expected.extend(show_moved(PANEL, "1"));
    assert_eq!(plan(&state, &seen(&["1", "6"])).commands, expected);
}

#[test]
fn seen_assigned_unknown_and_placed_workspaces_stay() {
    let stays = |state: &WmState, known: &Known, why: &str| {
        assert_eq!(plan(state, known), Placement::default(), "{why}");
    };
    stays(&opened(), &seen(&["1", "5", "6"]), "seen before");
    let assigned = Known {
        assigned: vec!["5".to_owned()],
        ..seen(&["1", "6"])
    };
    stays(&opened(), &assigned, "assigned by the configuration");
    let arranged = Known {
        arranged: true,
        ..seen(&["1", "6"])
    };
    stays(&opened(), &arranged, "moved by the user");

    let on = |name, output| {
        state(
            vec![ws("1", PANEL, ""), ws(name, output, "focused")],
            &["1"],
        )
    };
    stays(&on("8", PANEL), &seen(&["1"]), "never seen");
    stays(&on("5", DOCK), &seen(&["1"]), "in place");
}

#[test]
fn a_monitor_that_is_off_has_no_places_and_a_mirrored_one_those_of_its_group() {
    let here = state(
        vec![ws("1", PANEL, ""), ws("5", PANEL, "focused")],
        &["1", "5"],
    );
    let known = seen(&["1"]);
    assert_eq!(plan_on(&[PANEL], 1920, &here, &known), Placement::default());
    // Mirrored, and i3 keeps the panel: that is where `5` is already.
    assert_eq!(plan_on(&[PANEL], 0, &here, &known), Placement::default());
    // The other way round, `3` of the panel goes to the dock.
    let there = state(vec![ws("3", PANEL, "focused"), ws("1", PANEL, "")], &["1"]);
    assert_eq!(
        plan_on(&[DOCK], 0, &there, &known).commands,
        [move_ws("3", DOCK)]
    );
}

#[test]
fn a_workspace_made_up_for_a_bare_output_gives_way_to_a_remembered_one() {
    // `5` belongs on the dock; nobody opened it.
    let state = state(
        vec![ws("5", PANEL, "visible"), ws("6", DOCK, "focused")],
        &["6"],
    );
    let mut known = seen(&["6"]);
    let mut expected = show(PANEL, "1").to_vec();
    expected.extend(show(DOCK, "6"));
    let placement = plan(&state, &known);
    assert_eq!(placement.commands, expected);
    assert_eq!(placement.replaced, ["5"]);
    assert_eq!(placement.moved, [] as [&str; 0]);

    // Also after the user moved something, which is what leaves an output bare.
    known.arranged = true;
    assert_eq!(plan(&state, &known).commands, expected);
    // Once only.
    known.replaced = names(&["5"]);
    assert_eq!(plan(&state, &known), Placement::default());
}

#[test]
fn two_new_workspaces_that_are_on_each_others_monitor_change_places() {
    // As i3 makes them at the start, both empty.
    let state = state(
        vec![ws("5", PANEL, "focused"), ws("3", DOCK, "visible")],
        &[],
    );
    let mut expected = vec![move_ws("5", DOCK), move_ws("3", PANEL)];
    expected.extend(show(PANEL, "3"));
    expected.extend(show_moved(DOCK, "5"));
    let placement = plan(&state, &Known::default());
    assert_eq!(placement.commands, expected);
    assert_eq!(placement.moved, ["5", "3"]);
}

#[test]
fn an_assignment_covers_its_name_and_a_number_every_name_with_it() {
    let assigned = |names: &[&str], name: &str| {
        let names: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
        is_assigned(&names, name)
    };
    assert!(assigned(&["web"], "web"));
    assert!(assigned(&["5"], "5"));
    assert!(assigned(&["5"], "5: web"));
    assert!(!assigned(&["5"], "51"));
    assert!(!assigned(&["5: web"], "5"));
    assert!(!assigned(&["5: web"], "5: mail"));
    assert!(!assigned(&["web", ""], "mail"));
    assert!(!assigned(&[], "5"));
}

/// At the first dock, with nothing of the dock's own there: `2` is moved to the dock, which
/// showed `6` in the last session. Neither that one nor what i3 made covers the window of `2`.
#[test]
fn a_closed_or_made_up_workspace_does_not_cover_windows_that_arrive() {
    let look = |made: &str, opened: &[&str]| {
        let state = state(
            vec![
                ws("2", PANEL, ""),
                ws("8", PANEL, "focused"),
                ws(made, DOCK, "visible"),
            ],
            &["2", "8"],
        );
        let (seen, opened) = (BTreeSet::new(), names(opened));
        let session = Session {
            seen: &seen,
            assigned: &[],
            recorded: false,
            arranged: false,
            replaced: &seen,
            opened: &opened,
        };
        plan_places(
            &snapshot(),
            &outputs(&[PANEL, DOCK]),
            &state,
            &setup(),
            &profile(1920),
            &session,
        )
        .commands
    };
    let shows = |on_dock: &str| {
        let mut commands = vec![move_ws("2", DOCK)];
        commands.extend(show(DOCK, on_dock));
        commands.extend(show(PANEL, "8"));
        commands
    };
    // `3` belongs on the panel, `9` nowhere.
    assert_eq!(look("3", &[]), shows("2"));
    assert_eq!(look("9", &[]), shows("2"));
    // Opened by the user, perhaps.
    assert_eq!(look("9", &["9"]), shows("9"));
    assert_eq!(look("3", &["3"]), shows("3"));
}
