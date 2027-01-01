//! `I3Wm` against an in-process fake i3 socket.

use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use crabrandr_core::model::ConnectorName;
use crabrandr_core::wm::{
    CommandOutcome, ContainerId, Unused, Window, WindowId, WmCommand, WmError, WmEvent,
    WmIntegration, WmOutput, WorkspaceState, X11WindowId,
};
use crabrandr_i3::I3Wm;

mod common;
use common::{HANG_GUARD, join, within_guard};

// The same framing as i3, written out independently of the crate's own code.
fn send(s: &mut UnixStream, kind: u32, payload: &str) {
    use std::io::Write;
    let mut buf = b"i3-ipc".to_vec();
    buf.extend((payload.len() as u32).to_ne_bytes());
    buf.extend(kind.to_ne_bytes());
    buf.extend(payload.as_bytes());
    s.write_all(&buf).unwrap();
}

fn recv(s: &mut UnixStream) -> Option<(u32, String)> {
    use std::io::Read;
    let mut h = [0u8; 14];
    s.read_exact(&mut h).ok()?;
    assert_eq!(&h[..6], b"i3-ipc");
    let len = u32::from_ne_bytes(h[6..10].try_into().unwrap());
    let kind = u32::from_ne_bytes(h[10..14].try_into().unwrap());
    let mut p = vec![0u8; len as usize];
    s.read_exact(&mut p).ok()?;
    Some((kind, String::from_utf8(p).unwrap()))
}

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let p = std::env::temp_dir().join(format!("crabrandr-i3-wm-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Dir(p)
    }

    fn socket(&self) -> PathBuf {
        self.0.join("i3.sock")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A fake i3 serving one request/reply connection; `reply` maps (type, payload) to the
/// reply payload. Ends when the client disconnects.
fn serve(dir: &Dir, mut reply: impl FnMut(u32, &str) -> String + Send + 'static) -> JoinHandle<()> {
    let listener = UnixListener::bind(dir.socket()).unwrap();
    thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        while let Some((kind, payload)) = recv(&mut s) {
            let body = reply(kind, &payload);
            send(&mut s, kind, &body);
        }
    })
}

fn fixtures_reply(kind: u32, _payload: &str) -> String {
    match kind {
        1 => fixture("get_workspaces.json"),
        3 => fixture("get_outputs.json"),
        4 => fixture("get_tree.json"),
        _ => panic!("unexpected request {kind}"),
    }
}

fn window(container: i64, x11: u32, class: &str, instance: &str, workspace: &str) -> Window {
    Window {
        id: WindowId {
            container: ContainerId::new(container),
            x11: X11WindowId::new(x11),
        },
        class: Some(class.into()),
        instance: Some(instance.into()),
        workspace: workspace.into(),
    }
}

fn connector(name: &str) -> ConnectorName {
    ConnectorName::new(name)
}

#[test]
fn state_has_every_r_wm_1_field() {
    let dir = Dir::new("state");
    let server = serve(&dir, fixtures_reply);
    let mut wm = I3Wm::connect_to(dir.socket()).unwrap();

    let state = wm.state().unwrap();
    assert_eq!(
        state.workspaces,
        [WorkspaceState {
            name: "1: www".into(),
            output: connector("eDP-1"),
            visible: true,
            focused: true,
        }]
    );
    // Tiled and floating windows; the workspace itself is not a window.
    assert_eq!(
        state.windows,
        [
            window(8695800, 4194311, "Firefox", "Navigator", "1: www"),
            window(8696000, 4194400, "URxvt", "urxvt", "1: www"),
        ]
    );
    drop(wm);
    join(server, "the fake i3 server thread");
}

#[test]
fn state_skips_bars_scratchpad_and_split_containers() {
    let tree = r#"{"id":1,"type":"root","nodes":[
      {"id":2,"type":"output","name":"__i3","nodes":[
        {"id":3,"type":"con","name":"content","nodes":[
          {"id":4,"type":"workspace","name":"__i3_scratch","floating_nodes":[
            {"id":5,"type":"floating_con","nodes":[
              {"id":6,"type":"con","window":600,"window_properties":{"class":"Hidden"}}]}]}]}]},
      {"id":10,"type":"output","name":"DP-1","nodes":[
        {"id":11,"type":"dockarea","nodes":[
          {"id":12,"type":"con","window":1200,"window_properties":{"class":"i3bar"}}]},
        {"id":13,"type":"con","name":"content","nodes":[
          {"id":14,"type":"workspace","name":"2","output":"DP-1","nodes":[
            {"id":15,"type":"con","layout":"splith","nodes":[
              {"id":16,"type":"con","window":1600}]}]}]}]}]}"#;
    let dir = Dir::new("tree");
    let server = serve(&dir, move |kind, _| match kind {
        4 => tree.into(),
        _ => panic!("unexpected request {kind}"),
    });
    let mut wm = I3Wm::connect_to(dir.socket()).unwrap();

    let state = wm.state().unwrap();
    assert_eq!(state.windows.len(), 1);
    let w = &state.windows[0];
    assert_eq!(w.id.container, ContainerId::new(16));
    assert_eq!(w.id.x11, X11WindowId::new(1600));
    assert_eq!((w.class.as_deref(), w.instance.as_deref()), (None, None));
    assert_eq!(w.workspace, "2");
    drop(wm);
    join(server, "the fake i3 server thread");
}

#[test]
fn workspaces_come_from_the_tree_with_visibility_and_focus() {
    // Two outputs; each shows the first workspace of its focus order. The focus is inside
    // workspace "3" (an empty, focused workspace); "__i3_scratch" is internal.
    let tree = r#"{"id":1,"type":"root","focus":[20,2],"nodes":[
      {"id":2,"type":"output","name":"__i3","focus":[3],"nodes":[
        {"id":3,"type":"con","name":"content","focus":[4],"nodes":[
          {"id":4,"type":"workspace","name":"__i3_scratch"}]}]},
      {"id":10,"type":"output","name":"eDP-1","focus":[11],"nodes":[
        {"id":11,"type":"con","name":"content","focus":[12,13],"nodes":[
          {"id":12,"type":"workspace","name":"1"},
          {"id":13,"type":"workspace","name":"2"}]}]},
      {"id":20,"type":"output","name":"HDMI-1","focus":[21],"nodes":[
        {"id":21,"type":"con","name":"content","focus":[22],"nodes":[
          {"id":22,"type":"workspace","name":"3","focused":true}]}]}]}"#;
    let dir = Dir::new("ws-tree");
    let server = serve(&dir, move |kind, _| match kind {
        4 => tree.into(),
        _ => panic!("unexpected request {kind}"),
    });
    let mut wm = I3Wm::connect_to(dir.socket()).unwrap();

    let ws = |name: &str, output: &str, visible, focused| WorkspaceState {
        name: name.into(),
        output: connector(output),
        visible,
        focused,
    };
    assert_eq!(
        wm.state().unwrap().workspaces,
        [
            ws("1", "eDP-1", true, false),
            ws("2", "eDP-1", false, false),
            ws("3", "HDMI-1", true, true),
        ]
    );
    drop(wm);
    join(server, "the fake i3 server thread");
}

#[test]
fn every_failure_message_of_a_command_is_reported() {
    let dir = Dir::new("failures");
    let server = serve(&dir, |_, _| {
        r#"[{"success":false,"error":"first"},{"success":true},{"success":false}]"#.into()
    });
    let mut wm = I3Wm::connect_to(dir.socket()).unwrap();

    assert_eq!(
        wm.execute(&[WmCommand::FocusOutput {
            output: connector("eDP-1")
        }])
        .unwrap(),
        [CommandOutcome::Failed {
            reason: "first; i3 reported a failure".into()
        }]
    );
    drop(wm);
    join(server, "the fake i3 server thread");
}

#[test]
fn the_process_is_the_peer_of_the_socket() {
    let dir = Dir::new("process");
    let server = serve(&dir, fixtures_reply);
    let mut wm = I3Wm::connect_to(dir.socket()).unwrap();
    wm.outputs().unwrap();
    // The fake i3 is a thread of this test.
    let process = wm.process().unwrap().unwrap();
    assert_eq!(process.id, std::process::id());
    assert!(process.started.is_some());
    assert!(wm.age().unwrap().is_some());
    drop(wm);
    join(server, "the fake i3");
}

#[test]
fn the_assigned_workspaces_come_from_the_configuration() {
    let dir = Dir::new("config");
    let server = serve(&dir, |kind, _| {
        assert_eq!(kind, 9);
        serde_json::json!({
            "config": "include *.conf",
            "included_configs": [
                {"path": "a", "raw_contents": "", "variable_replaced_contents": "include *.conf"},
                {"path": "b", "raw_contents": "", "variable_replaced_contents":
                    "workspace \"1: web\" output DP-1\nworkspace 2 gaps inner 3\n"},
            ],
        })
        .to_string()
    });
    let mut wm = I3Wm::connect_to(dir.socket()).unwrap();
    assert_eq!(wm.assigned_workspaces().unwrap(), ["1: web"]);
    drop(wm);
    join(server, "the fake i3 server thread");
}

#[test]
fn outputs_report_activity() {
    let dir = Dir::new("outputs");
    let server = serve(&dir, fixtures_reply);
    let mut wm = I3Wm::connect_to(dir.socket()).unwrap();

    let outputs = wm.outputs().unwrap();
    let active: Vec<_> = outputs
        .iter()
        .map(|o: &WmOutput| (o.name.as_str(), o.active))
        .collect();
    assert_eq!(
        active,
        [("xroot-0", false), ("eDP-1", true), ("HDMI-1", false)]
    );
    drop(wm);
    join(server, "the fake i3 server thread");
}

#[test]
fn commands_run_in_order_and_a_failure_does_not_stop_the_rest() {
    let dir = Dir::new("execute");
    let (log_tx, log_rx) = mpsc::channel();
    let server = serve(&dir, move |kind, payload| {
        assert_eq!(kind, 0);
        log_tx.send(payload.to_owned()).unwrap();
        if payload.starts_with("[con_id=\"7\"]") {
            r#"[{"success":false,"error":"No matching node."}]"#.into()
        } else {
            r#"[{"success":true}]"#.into()
        }
    });
    let mut wm = I3Wm::connect_to(dir.socket()).unwrap();

    let outcomes = wm
        .execute(&[
            WmCommand::MoveWorkspaceToOutput {
                workspace: "1: \"www\"".into(),
                output: connector("HDMI-1"),
            },
            WmCommand::MoveWindowToWorkspace {
                window: ContainerId::new(7),
                workspace: "2".into(),
            },
            WmCommand::MoveWindowToWorkspace {
                window: ContainerId::new(8),
                workspace: "a\\b".into(),
            },
            WmCommand::FocusWorkspace {
                workspace: "2".into(),
            },
            WmCommand::FocusOutput {
                output: connector("eDP-1"),
            },
        ])
        .unwrap();
    assert_eq!(
        outcomes,
        [
            CommandOutcome::Succeeded,
            CommandOutcome::Failed {
                reason: "No matching node.".into()
            },
            CommandOutcome::Succeeded,
            CommandOutcome::Succeeded,
            CommandOutcome::Succeeded,
        ]
    );
    drop(wm);
    join(server, "the fake i3 server thread");
    let sent: Vec<String> = log_rx.try_iter().collect();
    assert_eq!(
        sent,
        [
            r#"workspace --no-auto-back-and-forth "1: \"www\"""#,
            r#"move workspace to output "HDMI-1""#,
            r#"[con_id="7"] move container to workspace "2""#,
            r#"[con_id="8"] move container to workspace "a\\b""#,
            r#"workspace --no-auto-back-and-forth "2""#,
            r#"focus output "eDP-1""#,
        ]
    );
}

#[test]
fn a_workspace_that_cannot_be_focused_is_not_moved() {
    let dir = Dir::new("no-move");
    let (log_tx, log_rx) = mpsc::channel();
    let server = serve(&dir, move |_, payload| {
        log_tx.send(payload.to_owned()).unwrap();
        if payload.starts_with("workspace ") {
            r#"[{"success":false,"error":"nope"}]"#.into()
        } else {
            r#"[{"success":true}]"#.into()
        }
    });
    let mut wm = I3Wm::connect_to(dir.socket()).unwrap();

    let outcomes = wm
        .execute(&[
            WmCommand::MoveWorkspaceToOutput {
                workspace: "9".into(),
                output: connector("HDMI-1"),
            },
            WmCommand::FocusOutput {
                output: connector("eDP-1"),
            },
        ])
        .unwrap();
    assert_eq!(
        outcomes,
        [
            CommandOutcome::Failed {
                reason: "nope".into()
            },
            CommandOutcome::Succeeded
        ]
    );
    drop(wm);
    join(server, "the fake i3 server thread");
    // The failed focus left the focused workspace alone: no `move workspace` was sent.
    let sent: Vec<String> = log_rx.try_iter().collect();
    assert_eq!(
        sent,
        [
            r#"workspace --no-auto-back-and-forth "9""#,
            r#"focus output "eDP-1""#
        ]
    );
}

#[test]
fn missing_socket_means_not_running() {
    let dir = Dir::new("absent");
    assert_eq!(
        I3Wm::connect_to(dir.socket()).unwrap_err(),
        WmError::NotRunning
    );
}

#[test]
fn subscription_translates_events_and_stops_when_dropped() {
    let dir = Dir::new("sub");
    let server_path = dir.socket();
    let listener = UnixListener::bind(&server_path).unwrap();
    let server = thread::spawn(move || {
        // Connection 1: the client's. Connection 2: the subscription's.
        let (_client, _) = listener.accept().unwrap();
        let (mut s, _) = listener.accept().unwrap();
        let (kind, payload) = recv(&mut s).unwrap();
        assert_eq!(kind, 2);
        assert_eq!(
            payload,
            r#"["workspace","output","window","shutdown","tick"]"#
        );
        send(&mut s, 2, &fixture("subscribe_reply.json"));
        send(&mut s, 0x8000_0000, &fixture("event_workspace_focus.json"));
        send(&mut s, 0x8000_0000, r#"{"change":"move"}"#);
        send(&mut s, 0x8000_0000, r#"{"change":"rename"}"#);
        send(&mut s, 0x8000_0001, &fixture("event_output.json"));
        send(&mut s, 0x8000_0003, &fixture("event_window_new.json"));
        send(
            &mut s,
            0x8000_0003,
            r#"{"change":"title","container":{"id":1,"type":"con"}}"#,
        );
        send(&mut s, 0x8000_0003, r#"{"nonsense":true}"#);
        send(&mut s, 0x8000_0006, &fixture("event_shutdown.json"));
        send(&mut s, 0x8000_0006, r#"{"change":"exit"}"#);
        // Ends when the subscription is dropped and its connection closes.
        while recv(&mut s).is_some() {}
    });

    let wm = I3Wm::connect_to(&server_path).unwrap();
    let subscription = wm.subscribe().unwrap();
    let got: Vec<_> = (1..=8)
        .map(|number| {
            within_guard(
                subscription.recv_timeout(HANG_GUARD),
                &format!("event {number} of 8 from the subscription"),
            )
            .unwrap()
        })
        .collect();
    assert_eq!(
        got,
        [
            WmEvent::WorkspacesChanged,
            WmEvent::WorkspacesArranged,
            WmEvent::WorkspacesArranged,
            WmEvent::OutputsChanged,
            WmEvent::WindowsChanged,
            // The title change is dropped; the unparsable event asks for a resync.
            WmEvent::Resync,
            WmEvent::Restarting,
            WmEvent::Exiting,
        ]
    );
    drop(subscription);
    // The server loop only ends once i3's connection of the subscription was closed.
    join(server, "the fake i3 server thread");
}

/// i3 itself moves a workspace that its configuration assigns, when the output appears.
#[test]
fn a_move_of_an_assigned_workspace_is_not_told_as_an_arrangement() {
    let dir = Dir::new("assigned");
    let listener = UnixListener::bind(dir.socket()).unwrap();
    let server = thread::spawn(move || {
        let (_client, _) = listener.accept().unwrap();
        let (mut events, _) = listener.accept().unwrap();
        recv(&mut events).unwrap();
        send(&mut events, 2, &fixture("subscribe_reply.json"));
        // `None`: the configuration cannot be read.
        let mut moved = |name: &str, asked: Option<Option<&str>>| {
            let event = serde_json::json!({
                "change": "move",
                "current": {"id": 1, "type": "workspace", "name": name},
            });
            send(&mut events, 0x8000_0000, &event.to_string());
            let Some(config) = asked else { return };
            let (mut asks, _) = listener.accept().unwrap();
            assert_eq!(recv(&mut asks).unwrap().0, 9);
            let reply = config.map(|config| serde_json::json!({ "config": config }).to_string());
            send(&mut asks, 9, reply.as_deref().unwrap_or("nonsense"));
        };
        moved("7", Some(None));
        moved("7", Some(Some("workspace 7 output DP-1\n")));
        // Asked for once only.
        moved("7", None);
        moved("8", None);
        send(&mut events, 0x8000_0000, r#"{"change":"reload"}"#);
        let event = r#"{"change":"move","current":{"id":1,"type":"workspace","name":"7"}}"#;
        send(&mut events, 0x8000_0000, event);
        let (mut asks, _) = listener.accept().unwrap();
        assert_eq!(recv(&mut asks).unwrap().0, 9);
        send(&mut asks, 9, r#"{"config":""}"#);
        while recv(&mut events).is_some() {}
    });
    let wm = I3Wm::connect_to(dir.socket()).unwrap();
    let subscription = wm.subscribe().unwrap();
    for expected in [
        WmEvent::WorkspacesArranged,
        WmEvent::WorkspacesChanged,
        WmEvent::WorkspacesChanged,
        WmEvent::WorkspacesArranged,
        // The reload, after which `7` is not assigned any more.
        WmEvent::WorkspacesChanged,
        WmEvent::WorkspacesArranged,
    ] {
        let got = within_guard(subscription.recv_timeout(HANG_GUARD), "a move event");
        assert_eq!(got.unwrap(), expected);
    }
    drop(subscription);
    join(server, "the fake i3 server thread");
}

#[test]
fn barrier_is_announced_after_the_events_sent_before_it() {
    let dir = Dir::new("tick");
    let server_path = dir.socket();
    let listener = UnixListener::bind(&server_path).unwrap();
    let server = thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        let (mut events, _) = listener.accept().unwrap();
        let (kind, _) = recv(&mut events).unwrap();
        assert_eq!(kind, 2);
        send(&mut events, 2, &fixture("subscribe_reply.json"));
        // i3's tick on subscribing, and somebody else's: neither is a barrier.
        send(&mut events, 0x8000_0007, r#"{"first":true,"payload":""}"#);
        send(
            &mut events,
            0x8000_0007,
            r#"{"first":false,"payload":"crabrandr-barrier:0:1"}"#,
        );
        let (kind, payload) = recv(&mut client).unwrap();
        assert_eq!(kind, 10);
        send(&mut events, 0x8000_0001, &fixture("event_output.json"));
        send(
            &mut events,
            0x8000_0007,
            &format!(r#"{{"first":false,"payload":"{payload}"}}"#),
        );
        send(&mut client, 10, r#"{"success":true}"#);
        // Until the subscription is dropped.
        let _ = recv(&mut events);
    });

    let mut wm = I3Wm::connect_to(&server_path).unwrap();
    let subscription = wm.subscribe().unwrap();
    let token = wm.barrier().unwrap();
    let next = || {
        within_guard(
            subscription.recv_timeout(HANG_GUARD),
            "an event of the barrier",
        )
        .unwrap()
    };
    assert_eq!(next(), WmEvent::OutputsChanged);
    assert_eq!(next(), WmEvent::Barrier(token));
    drop(subscription);
    join(server, "the fake i3 server thread");
}

/// One of them has a window in the state read.
#[test]
fn a_watched_workspace_with_a_window_is_used() {
    let dir = Dir::new("watched");
    let listener = UnixListener::bind(dir.socket()).unwrap();
    let server = thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        let (mut events, _) = listener.accept().unwrap();
        recv(&mut events).unwrap();
        send(&mut events, 2, &fixture("subscribe_reply.json"));
        while let Some((kind, _)) = recv(&mut client) {
            assert_eq!(kind, 4);
            send(&mut client, 4, &fixture("get_tree.json"));
        }
    });
    let mut wm = I3Wm::connect_to(dir.socket()).unwrap();
    let names = ["1: www", "4"].map(str::to_owned);
    wm.watch_unused(&names);
    assert_eq!(wm.unused(), Unused::default(), "no events are followed");
    let subscription = wm.subscribe().unwrap();
    wm.watch_unused(&names);
    assert_eq!(wm.unused().open.len(), 2);
    wm.state().unwrap();
    let unused = wm.unused();
    assert_eq!(unused.open.iter().collect::<Vec<_>>(), ["4"]);
    assert!(unused.closed.is_empty());
    drop(wm);
    drop(subscription);
    join(server, "the fake i3 server thread");
}

#[test]
fn what_somebody_focuses_is_not_told_as_made_up_but_what_a_command_focuses_is() {
    let dir = Dir::new("made-up");
    let listener = UnixListener::bind(dir.socket()).unwrap();
    let server = thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        let (mut events, _) = listener.accept().unwrap();
        recv(&mut events).unwrap();
        send(&mut events, 2, &fixture("subscribe_reply.json"));
        let mut focused = Some("2");
        while let Some((kind, payload)) = recv(&mut client) {
            match kind {
                0 => focused = Some("1"),
                9 => send(&mut client, 9, r#"{"config":"bindsym a workspace 4\n"}"#),
                _ => {}
            }
            if kind == 0 {
                send(&mut client, 0, r#"[{"success":true}]"#);
            }
            if kind != 10 {
                continue;
            }
            if let Some(name) = focused.take() {
                let event = serde_json::json!({
                    "change": "focus",
                    "current": {"id": 1, "type": "workspace", "name": name},
                    "old": {"id": 2, "type": "workspace", "name": "9"},
                });
                send(&mut events, 0x8000_0000, &event.to_string());
            }
            let tick = serde_json::json!({"first": false, "payload": payload});
            send(&mut events, 0x8000_0007, &tick.to_string());
            send(&mut client, 10, r#"{"success":true}"#);
        }
    });
    let mut wm = I3Wm::connect_to(dir.socket()).unwrap();
    let subscription = wm.subscribe().unwrap();
    let heard = |wm: &mut I3Wm| {
        let token = wm.barrier().unwrap();
        loop {
            let event = within_guard(subscription.recv_timeout(HANG_GUARD), "the barrier");
            if event.unwrap() == WmEvent::Barrier(token) {
                break;
            }
        }
    };
    heard(&mut wm);
    assert_eq!(wm.made_up_workspaces(3).unwrap(), ["4", "1"]);
    let command = WmCommand::FocusWorkspace {
        workspace: "1".to_owned(),
    };
    wm.execute(&[command]).unwrap();
    heard(&mut wm);
    assert_eq!(wm.made_up_workspaces(3).unwrap(), ["4", "1"]);
    drop(wm);
    drop(subscription);
    join(server, "the fake i3 server thread");
}
