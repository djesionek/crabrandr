//! Framing, request/reply and reconnect against an in-process fake i3.

use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::time::Duration;

use crabrandr_i3::{Client, Event, EventKind, Subscription};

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

fn sock_path(dir: &tempdir::Dir) -> PathBuf {
    dir.0.join("i3.sock")
}

/// Minimal temp dir without extra dependencies.
mod tempdir {
    use std::path::PathBuf;
    pub struct Dir(pub PathBuf);
    impl Dir {
        pub fn new(tag: &str) -> Dir {
            let p = std::env::temp_dir().join(format!("crabrandr-i3-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Dir(p)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

fn answer(kind: u32, payload: &str) -> String {
    match kind {
        0 => {
            assert_eq!(payload, "workspace 3");
            fixture("run_command.json")
        }
        1 => fixture("get_workspaces.json"),
        3 => fixture("get_outputs.json"),
        4 => fixture("get_tree.json"),
        _ => panic!("unexpected request {kind}"),
    }
}

#[test]
fn client_requests() {
    let dir = tempdir::Dir::new("client");
    let path = sock_path(&dir);
    let listener = UnixListener::bind(&path).unwrap();
    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        while let Some((kind, payload)) = recv(&mut s) {
            // An event interleaved before the reply must be skipped by the client.
            if kind == 4 {
                send(&mut s, 0x8000_0001, r#"{"change":"unspecified"}"#);
            }
            send(&mut s, kind, &answer(kind, &payload));
        }
    });

    let mut c = Client::connect_to(&path).unwrap();
    assert_eq!(c.get_workspaces().unwrap().len(), 2);
    assert_eq!(c.get_outputs().unwrap().len(), 3);
    assert_eq!(c.get_tree().unwrap().kind, "root");
    let outcomes = c.run_command("workspace 3").unwrap();
    assert!(outcomes[0].success && !outcomes[1].success);
    drop(c);
    server.join().unwrap();
}

#[test]
fn client_reconnects_after_restart() {
    let dir = tempdir::Dir::new("client-restart");
    let path = sock_path(&dir);
    let listener = UnixListener::bind(&path).unwrap();
    let server = thread::spawn(move || {
        // First connection: answer once, then "i3 restarts".
        let (mut s, _) = listener.accept().unwrap();
        let (kind, payload) = recv(&mut s).unwrap();
        send(&mut s, kind, &answer(kind, &payload));
        drop(s);
        let (mut s, _) = listener.accept().unwrap();
        let (kind, payload) = recv(&mut s).unwrap();
        send(&mut s, kind, &answer(kind, &payload));
        let _ = recv(&mut s);
    });
    let mut c = Client::connect_to(&path).unwrap();
    assert_eq!(c.get_workspaces().unwrap().len(), 2);
    // The old connection is dead; the query is retried on a new one.
    assert_eq!(c.get_workspaces().unwrap().len(), 2);
    drop(c);
    server.join().unwrap();
}

fn subscribe_reply(s: &mut UnixStream) {
    let (kind, payload) = recv(s).unwrap();
    assert_eq!(kind, 2);
    assert_eq!(payload, r#"["workspace","shutdown"]"#);
    send(s, 2, &fixture("subscribe_reply.json"));
}

#[test]
fn subscription_delivers_events_and_reconnects() {
    let dir = tempdir::Dir::new("sub");
    let path = sock_path(&dir);
    let listener = UnixListener::bind(&path).unwrap();
    let server_path = path.clone();
    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        subscribe_reply(&mut s);
        send(&mut s, 0x8000_0000, &fixture("event_workspace_focus.json"));
        send(&mut s, 0x8000_0006, &fixture("event_shutdown.json"));
        // i3 restarts in place: the socket disappears for a while.
        drop(s);
        drop(listener);
        std::fs::remove_file(&server_path).unwrap();
        thread::sleep(Duration::from_millis(150));
        let listener = UnixListener::bind(&server_path).unwrap();
        let (mut s, _) = listener.accept().unwrap();
        subscribe_reply(&mut s);
        send(&mut s, 0x8000_0001, &fixture("event_output.json"));
        // Keep the connection until the subscription is dropped.
        while recv(&mut s).is_some() {}
    });

    let sub =
        Subscription::subscribe_at(&path, &[EventKind::Workspace, EventKind::Shutdown]).unwrap();
    let rx = sub.events();
    let wait = Duration::from_secs(5);
    assert!(matches!(
        rx.recv_timeout(wait).unwrap(),
        Event::Workspace { .. }
    ));
    assert_eq!(
        rx.recv_timeout(wait).unwrap(),
        Event::Shutdown {
            change: "restart".into()
        }
    );
    assert_eq!(rx.recv_timeout(wait).unwrap(), Event::Reconnected);
    assert_eq!(
        rx.recv_timeout(wait).unwrap(),
        Event::Output {
            change: "unspecified".into()
        }
    );
    assert_eq!(
        rx.recv_timeout(Duration::from_millis(100)),
        Err(RecvTimeoutError::Timeout)
    );
    drop(sub); // stops the thread and closes the connection, which ends the server loop
    server.join().unwrap();
}

#[test]
fn subscribe_fails_without_i3() {
    let dir = tempdir::Dir::new("none");
    assert!(Subscription::subscribe_at(sock_path(&dir), &[EventKind::Window]).is_err());
}
