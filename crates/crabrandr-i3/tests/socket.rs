//! Framing, request/reply and reconnect against an in-process fake i3.

use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::time::Duration;

use crabrandr_i3::{Client, DEFAULT_TIMEOUT, Error, Event, EventKind, Subscription};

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
    join(server, "the fake i3 server thread");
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
    join(server, "the fake i3 server thread");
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
    assert!(matches!(
        within_guard(rx.recv_timeout(HANG_GUARD), "the workspace event"),
        Event::Workspace { .. }
    ));
    assert_eq!(
        within_guard(rx.recv_timeout(HANG_GUARD), "the shutdown event"),
        Event::Shutdown {
            change: "restart".into()
        }
    );
    assert_eq!(
        within_guard(rx.recv_timeout(HANG_GUARD), "the reconnect event"),
        Event::Reconnected
    );
    assert_eq!(
        within_guard(
            rx.recv_timeout(HANG_GUARD),
            "the output event after the reconnect"
        ),
        Event::Output {
            change: "unspecified".into()
        }
    );
    assert_eq!(
        rx.recv_timeout(Duration::from_millis(100)),
        Err(RecvTimeoutError::Timeout)
    );
    drop(sub); // stops the thread and closes the connection, which ends the server loop
    join(server, "the fake i3 server thread");
}

/// `Client::connect` has no `I3SOCK` to fall back on, so it must look the path up again
/// on reconnect, as the subscription test above does. Runs in a child process like
/// `discovered_path_is_looked_up_again_on_reconnect`.
#[test]
fn client_path_is_looked_up_again_on_reconnect() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    if let Some(dir) = std::env::var_os("CRABRANDR_I3_TEST_DIR") {
        let dir = PathBuf::from(dir);
        let path_file = dir.join("socket-path");
        let a = dir.join("a.sock");
        let b = dir.join("b.sock");
        std::fs::write(&path_file, a.to_str().unwrap()).unwrap();
        let la = UnixListener::bind(&a).unwrap();
        let server = thread::spawn(move || {
            let (mut s, _) = la.accept().unwrap();
            let (kind, payload) = recv(&mut s).unwrap();
            send(&mut s, kind, &answer(kind, &payload));
            // i3 restarted with a different socket path. The new path is published before
            // the old connection closes, so the retry cannot read the stale one.
            let lb = UnixListener::bind(&b).unwrap();
            std::fs::write(&path_file, b.to_str().unwrap()).unwrap();
            drop(s);
            drop(la);
            let (mut s, _) = lb.accept().unwrap();
            let (kind, payload) = recv(&mut s).unwrap();
            send(&mut s, kind, &answer(kind, &payload));
            let _ = recv(&mut s);
        });
        let mut c = Client::connect().unwrap();
        assert_eq!(c.get_workspaces().unwrap().len(), 2);
        // The old connection is dead; the retry connects to the newly discovered socket.
        assert_eq!(c.get_workspaces().unwrap().len(), 2);
        drop(c);
        join(server, "the fake i3 server thread");
        return;
    }

    let dir = tempdir::Dir::new("client-discover");
    let script = dir.0.join("i3");
    std::fs::write(
        &script,
        "#!/bin/sh\ncat \"$CRABRANDR_I3_TEST_DIR/socket-path\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let old_path = std::env::var("PATH").unwrap_or_default();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "client_path_is_looked_up_again_on_reconnect"])
        .env_remove("I3SOCK")
        .env("PATH", format!("{}:{old_path}", dir.0.display()))
        .env("CRABRANDR_I3_TEST_DIR", &dir.0)
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn subscribe_fails_without_i3() {
    let dir = tempdir::Dir::new("none");
    assert!(Subscription::subscribe_at(sock_path(&dir), &[EventKind::Window]).is_err());
}

#[test]
fn drop_returns_promptly_while_handshake_hangs() {
    let dir = tempdir::Dir::new("hang");
    let path = sock_path(&dir);
    let listener = UnixListener::bind(&path).unwrap();
    let (blocked_tx, blocked_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        subscribe_reply(&mut s);
        drop(s);
        // The reconnect is accepted but never answered. Once its request has arrived, the
        // worker has sent it and is blocked waiting for the reply.
        let (mut s2, _) = listener.accept().unwrap();
        assert_eq!(recv(&mut s2).unwrap().0, 2);
        blocked_tx.send(()).unwrap();
        let _ = done_rx.recv();
        drop(s2);
    });
    let sub =
        Subscription::subscribe_at(&path, &[EventKind::Workspace, EventKind::Shutdown]).unwrap();
    within_guard(
        blocked_rx.recv_timeout(HANG_GUARD),
        "the fake server to receive the reconnect's subscribe request",
    );
    let start = std::time::Instant::now();
    drop(sub);
    // Without the interrupt, drop waits for the handshake read to time out, so it takes
    // DEFAULT_TIMEOUT and a little more. With it, drop needs only a shutdown and a thread
    // wake-up. The bound is the full timeout, not a fraction of it: a client that is
    // correct but starved by load may need much more than a fraction, and only one that
    // really waits for the read timeout cannot finish below it.
    assert!(
        start.elapsed() < DEFAULT_TIMEOUT,
        "drop took {:?}",
        start.elapsed()
    );
    done_tx.send(()).unwrap();
    join(server, "the fake i3 server thread");
}

#[test]
fn client_times_out_when_i3_hangs() {
    let dir = tempdir::Dir::new("timeout");
    let path = sock_path(&dir);
    let listener = UnixListener::bind(&path).unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        let _ = done_rx.recv();
        drop(s);
    });
    let mut c = Client::connect_to(&path).unwrap();
    c.set_timeout(Duration::from_millis(100));
    assert!(matches!(c.get_tree(), Err(Error::Timeout)));
    done_tx.send(()).unwrap();
    join(server, "the fake i3 server thread");
}

#[test]
fn run_command_is_not_retried_after_connection_drop() {
    let dir = tempdir::Dir::new("noretry");
    let path = sock_path(&dir);
    let listener = UnixListener::bind(&path).unwrap();
    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let (kind, payload) = recv(&mut s).unwrap();
        send(&mut s, kind, &answer(kind, &payload));
        drop(s);
        listener.set_nonblocking(true).unwrap();
        thread::sleep(Duration::from_millis(300));
        // True if the client reconnected, i.e. retried.
        listener.accept().is_ok()
    });
    let mut c = Client::connect_to(&path).unwrap();
    c.get_workspaces().unwrap();
    thread::sleep(Duration::from_millis(50));
    assert!(matches!(c.run_command("workspace 3"), Err(Error::Io(_))));
    assert!(
        !join(server, "the fake i3 server thread"),
        "run_command was retried"
    );
}

#[test]
fn frame_split_across_writes_is_read() {
    use std::io::Write;
    let dir = tempdir::Dir::new("split");
    let path = sock_path(&dir);
    let listener = UnixListener::bind(&path).unwrap();
    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let (kind, _) = recv(&mut s).unwrap();
        let body = fixture("get_outputs.json");
        let mut buf = b"i3-ipc".to_vec();
        buf.extend((body.len() as u32).to_ne_bytes());
        buf.extend(kind.to_ne_bytes());
        buf.extend(body.as_bytes());
        // Cuts inside the magic, inside the length, between header and payload and
        // inside the payload.
        let mut start = 0;
        for end in [3, 8, 14, 40, buf.len()] {
            s.write_all(&buf[start..end]).unwrap();
            s.flush().unwrap();
            start = end;
            thread::sleep(Duration::from_millis(20));
        }
        let _ = recv(&mut s);
    });
    let mut c = Client::connect_to(&path).unwrap();
    assert_eq!(c.get_outputs().unwrap().len(), 3);
    drop(c);
    join(server, "the fake i3 server thread");
}

#[test]
fn unparsable_event_asks_for_resync() {
    let dir = tempdir::Dir::new("unparsed");
    let path = sock_path(&dir);
    let listener = UnixListener::bind(&path).unwrap();
    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        subscribe_reply(&mut s);
        send(&mut s, 0x8000_0003, "not json");
        while recv(&mut s).is_some() {}
    });
    let sub =
        Subscription::subscribe_at(&path, &[EventKind::Workspace, EventKind::Shutdown]).unwrap();
    assert_eq!(
        within_guard(
            sub.events().recv_timeout(HANG_GUARD),
            "the Unparsed event for the broken payload"
        ),
        Event::Unparsed { kind: 3 }
    );
    drop(sub);
    join(server, "the fake i3 server thread");
}

/// Without `I3SOCK`, the path is looked up again on every reconnect. The scenario runs
/// in a child process (setting environment variables in-process needs `unsafe`) with a
/// fake `i3` executable on `PATH` that prints whatever path a file currently names.
#[test]
fn discovered_path_is_looked_up_again_on_reconnect() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    if let Some(dir) = std::env::var_os("CRABRANDR_I3_TEST_DIR") {
        let dir = PathBuf::from(dir);
        let path_file = dir.join("socket-path");
        let a = dir.join("a.sock");
        let b = dir.join("b.sock");
        std::fs::write(&path_file, a.to_str().unwrap()).unwrap();
        let la = UnixListener::bind(&a).unwrap();
        let server = thread::spawn(move || {
            let (mut s, _) = la.accept().unwrap();
            subscribe_reply(&mut s);
            drop(s);
            drop(la);
            // i3 restarted with a different socket path.
            let lb = UnixListener::bind(&b).unwrap();
            std::fs::write(&path_file, b.to_str().unwrap()).unwrap();
            let (mut s, _) = lb.accept().unwrap();
            subscribe_reply(&mut s);
            while recv(&mut s).is_some() {}
        });
        let sub = Subscription::subscribe(&[EventKind::Workspace, EventKind::Shutdown]).unwrap();
        assert_eq!(
            within_guard(
                sub.events().recv_timeout(HANG_GUARD),
                "the reconnect event on the second socket path"
            ),
            Event::Reconnected
        );
        drop(sub);
        join(server, "the fake i3 server thread");
        return;
    }

    let dir = tempdir::Dir::new("discover");
    let script = dir.0.join("i3");
    std::fs::write(
        &script,
        "#!/bin/sh\ncat \"$CRABRANDR_I3_TEST_DIR/socket-path\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let old_path = std::env::var("PATH").unwrap_or_default();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "discovered_path_is_looked_up_again_on_reconnect"])
        .env_remove("I3SOCK")
        .env("PATH", format!("{}:{old_path}", dir.0.display()))
        .env("CRABRANDR_I3_TEST_DIR", &dir.0)
        .status()
        .unwrap();
    assert!(status.success());
}
