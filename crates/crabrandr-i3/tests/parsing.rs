//! Parsing against recorded i3 replies (fixtures written from the i3 IPC documentation).

use crabrandr_i3::{CommandOutcome, Event, Node, Output, Workspace};

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

#[test]
fn workspaces() {
    let ws: Vec<Workspace> = serde_json::from_str(&fixture("get_workspaces.json")).unwrap();
    assert_eq!(ws.len(), 2);
    assert_eq!(ws[0].name, "1: www");
    assert_eq!(ws[0].num, 1);
    assert!(ws[0].focused && ws[0].visible);
    assert_eq!(ws[0].output, "eDP-1");
    assert_eq!(ws[1].num, -1);
    assert!(ws[1].urgent);
    assert_eq!(ws[1].rect.width, 1920);
}

#[test]
fn outputs() {
    let outs: Vec<Output> = serde_json::from_str(&fixture("get_outputs.json")).unwrap();
    assert_eq!(outs.len(), 3);
    assert!(!outs[0].active);
    assert_eq!(outs[1].current_workspace.as_deref(), Some("1: www"));
    assert!(outs[1].primary);
    assert_eq!(outs[2].current_workspace, None);
}

#[test]
fn command_outcomes() {
    let o: Vec<CommandOutcome> = serde_json::from_str(&fixture("run_command.json")).unwrap();
    assert!(o[0].success && o[0].error.is_none() && !o[0].parse_error);
    assert!(!o[1].success && o[1].parse_error);
    assert!(o[1].error.as_deref().unwrap().starts_with("Expected"));
}

#[test]
fn tree() {
    let root: Node = serde_json::from_str(&fixture("get_tree.json")).unwrap();
    assert_eq!(root.kind, "root");
    let all = root.descendants();
    assert_eq!(all.len(), 6);
    let windows: Vec<_> = all.iter().filter(|n| n.window.is_some()).collect();
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0].window, Some(4194311));
    assert_eq!(
        windows[0]
            .window_properties
            .as_ref()
            .unwrap()
            .class
            .as_deref(),
        Some("Firefox")
    );
    // The floating window is found through floating_nodes.
    assert_eq!(windows[1].id, 8696000);
    assert_eq!(
        windows[1].window_properties.as_ref().unwrap().transient_for,
        Some(4194311)
    );
    let ws = all.iter().find(|n| n.kind == "workspace").unwrap();
    assert_eq!(ws.output.as_deref(), Some("eDP-1"));
    assert_eq!(ws.focus, vec![8695800, 8695900]);
}

#[test]
fn events() {
    let e = Event::parse(
        0x8000_0000,
        fixture("event_workspace_focus.json").as_bytes(),
    )
    .unwrap();
    let Event::Workspace {
        change,
        current,
        old,
    } = e
    else {
        panic!("not a workspace event");
    };
    assert_eq!(change, "focus");
    assert_eq!(current.unwrap().name.as_deref(), Some("2"));
    assert_eq!(old.unwrap().output.as_deref(), Some("eDP-1"));

    let e = Event::parse(0x8000_0003, fixture("event_window_new.json").as_bytes()).unwrap();
    let Event::Window { change, container } = e else {
        panic!("not a window event");
    };
    assert_eq!(change, "new");
    assert_eq!(container.window, Some(20971526));

    let e = Event::parse(0x8000_0001, fixture("event_output.json").as_bytes()).unwrap();
    assert_eq!(
        e,
        Event::Output {
            change: "unspecified".into()
        }
    );

    let e = Event::parse(0x8000_0006, fixture("event_shutdown.json").as_bytes()).unwrap();
    assert_eq!(
        e,
        Event::Shutdown {
            change: "restart".into()
        }
    );

    let e = Event::parse(0x8000_0007, br#"{"first":false,"payload":"x"}"#).unwrap();
    assert_eq!(
        e,
        Event::Tick {
            payload: "x".into()
        }
    );

    let e = Event::parse(0x8000_0009, b"{}").unwrap();
    assert_eq!(e, Event::Other { kind: 9 });
}
