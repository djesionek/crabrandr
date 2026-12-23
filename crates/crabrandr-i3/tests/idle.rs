//! An idle `I3Wm` subscription does not wake its forwarding thread, and one that lost i3
//! wakes only to connect again (R-Q-1).
//!
//! This is its own test binary so that no other test's forwarding thread, which has the
//! same name, is counted.

use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::thread;
use std::time::Duration;

use crabrandr_core::wm::{WmEvent, WmIntegration};
use crabrandr_i3::I3Wm;

mod common;
use common::{HANG_GUARD, join, within_guard};

/// How often the thread named `name` was switched out by waiting, from `/proc`.
fn voluntary_switches(name: &str) -> u64 {
    for task in std::fs::read_dir("/proc/self/task").unwrap().flatten() {
        let comm = std::fs::read_to_string(task.path().join("comm")).unwrap_or_default();
        // The kernel keeps 15 characters of a thread name.
        if !name.starts_with(comm.trim()) || comm.trim().len() < 15 {
            continue;
        }
        let status = std::fs::read_to_string(task.path().join("status")).unwrap();
        let line = status
            .lines()
            .find_map(|l| l.strip_prefix("voluntary_ctxt_switches:"))
            .unwrap();
        return line.trim().parse().unwrap();
    }
    panic!("no thread named {name}");
}

fn send(s: &mut impl Write, kind: u32, payload: &[u8]) {
    let mut buf = b"i3-ipc".to_vec();
    buf.extend((payload.len() as u32).to_ne_bytes());
    buf.extend(kind.to_ne_bytes());
    buf.extend(payload);
    s.write_all(&buf).unwrap();
}

fn read_frame(s: &mut impl Read) -> Option<()> {
    let mut h = [0u8; 14];
    s.read_exact(&mut h).ok()?;
    let len = u32::from_ne_bytes(h[6..10].try_into().unwrap());
    let mut p = vec![0u8; len as usize];
    s.read_exact(&mut p).ok()
}

#[test]
fn the_forwarding_thread_sleeps_until_an_event_comes() {
    let dir = std::env::temp_dir().join(format!("crabrandr-i3-idle-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("i3.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let (wake, go) = std::sync::mpsc::channel::<()>();
    let (hang_up, end) = std::sync::mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (_client, _) = listener.accept().unwrap();
        let (mut s, _) = listener.accept().unwrap();
        read_frame(&mut s).unwrap();
        send(&mut s, 2, br#"{"success":true}"#);
        go.recv().unwrap();
        send(
            &mut s,
            0x8000_0003,
            br#"{"change":"new","container":{"id":1,"type":"con"}}"#,
        );
        end.recv().unwrap();
    });

    let wm = I3Wm::connect_to(&path).unwrap();
    let subscription = wm.subscribe().unwrap();
    // Let the thread settle into its wait.
    thread::sleep(Duration::from_millis(100));
    let before = voluntary_switches("crabrandr-i3-forward");
    thread::sleep(Duration::from_millis(500));
    let woken = voluntary_switches("crabrandr-i3-forward") - before;
    // A 20 ms poll would wake it about 25 times in this time.
    assert!(woken <= 2, "the idle forwarding thread woke {woken} times");
    // It still wakes for an event.
    wake.send(()).unwrap();
    let event = within_guard(subscription.recv_timeout(HANG_GUARD), "the window event");
    assert_eq!(event.unwrap(), WmEvent::WindowsChanged);

    // i3 goes. While it is away only the tries to connect wake the reading thread: after
    // 20, 40, 80, 160 ms and so on.
    std::fs::remove_file(&path).unwrap();
    hang_up.send(()).unwrap();
    join(server, "the fake i3 server thread");
    thread::sleep(Duration::from_millis(50));
    let before = voluntary_switches("crabrandr-i3-events");
    thread::sleep(Duration::from_millis(750));
    let woken = voluntary_switches("crabrandr-i3-events") - before;
    // A look every 10 ms whether to stop would wake it about 75 times.
    assert!(woken <= 10, "the reconnecting thread woke {woken} times");
    // It does not sit out the wait before the next try, about 1.3 s after i3 went.
    let dropped = std::time::Instant::now();
    drop(subscription);
    assert!(dropped.elapsed() < Duration::from_millis(200));
    let _ = std::fs::remove_dir_all(&dir);
}
