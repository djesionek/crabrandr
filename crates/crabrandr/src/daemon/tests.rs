use std::{
    fs,
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::Path,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

use crabrandr_core::{
    backend::{ApplyError, BackendError, DisplayBackend, EventReceiver, fake::FakeDisplay},
    model::{Output, ResolvedLayout},
    recovery::JOURNAL_FILE,
};
use serde_json::{Value, json};

use crate::{
    apply_lock,
    client::{Client, daemon_state, route_with_timeout},
    protocol::{
        ApplyFailure, ErrorCode, Event, IDLE_TIMEOUT, MAX_CONNECTIONS, MAX_LINE_BYTES,
        MIN_PROTOCOL_VERSION, OUTBOUND_QUEUE, PROTOCOL_VERSION, Rollback,
    },
    testutil::{
        HANG_GUARD, TempDir, TestDaemon, capture_log, display_config, extended, extended_resolved,
        laptop_only, laptop_resolved,
    },
};

use super::*;

/// A raw connection: lines out, lines in, with a hang guard on every read.
struct Raw {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl Raw {
    fn connect(socket: &Path) -> Self {
        let stream = UnixStream::connect(socket).expect("connect to the daemon");
        stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
        Self {
            reader: BufReader::new(stream.try_clone().unwrap()),
            writer: stream,
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).unwrap();
    }

    fn send_line(&mut self, line: &str) {
        self.send(format!("{line}\n").as_bytes());
    }

    /// The next line, or `None` at end of stream.
    fn recv(&mut self) -> Option<Value> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(serde_json::from_str(&line).expect("daemon sent invalid JSON")),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                panic!("no answer from the daemon within the hang guard")
            }
            Err(e) => panic!("read failed: {e}"),
        }
    }

    /// Like `recv`, for a line that may not be JSON-shaped as an answer; at the end of the
    /// stream (or a reset) `None`.
    fn recv_raw(&mut self) -> Option<String> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(line),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                panic!("no answer from the daemon within the hang guard")
            }
            // A reset after the daemon dropped the connection counts as its end.
            Err(_) => None,
        }
    }

    /// Sends `hello` and reads the first line, which is the refusal for a client over
    /// the limit.
    fn recv_or_hello(&mut self) -> Option<Value> {
        let hello = json!({"id": 1, "method": "hello",
            "params": {"min_version": MIN_PROTOCOL_VERSION, "max_version": PROTOCOL_VERSION}});
        // The daemon may have closed already; the refusal is still waiting to be read.
        let _ = self.writer.write_all(format!("{hello}\n").as_bytes());
        self.recv()
    }

    fn ask(&mut self, request: Value) -> Value {
        self.send_line(&request.to_string());
        self.recv().expect("the daemon closed the connection")
    }

    fn hello(&mut self) -> Value {
        self.ask(json!({"id": 1, "method": "hello",
            "params": {"min_version": MIN_PROTOCOL_VERSION, "max_version": PROTOCOL_VERSION}}))
    }
}

fn error_code(answer: &Value) -> &str {
    answer["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("not an error: {answer}"))
}

#[test]
fn hello_then_status() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    let answer = raw.hello();
    assert_eq!(answer["id"], 1);
    assert_eq!(answer["result"]["version"], PROTOCOL_VERSION);
    assert_eq!(answer["result"]["daemon"], env!("CARGO_PKG_VERSION"));
    let answer = raw.ask(json!({"id": 2, "method": "status"}));
    assert_eq!(
        answer,
        json!({"id": 2, "result": {"setup": null, "paused": false, "trial": false}})
    );
    daemon.stop();
}

#[test]
fn other_methods_need_hello_first() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    let answer = raw.ask(json!({"id": 4, "method": "status"}));
    assert_eq!(answer["id"], 4);
    assert_eq!(error_code(&answer), "hello_required");
    raw.hello();
    assert!(raw.ask(json!({"id": 5, "method": "status"}))["result"].is_object());
    daemon.stop();
}

#[test]
fn hello_refuses_a_version_it_does_not_speak() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    let answer = raw
        .ask(json!({"id": 1, "method": "hello", "params": {"min_version": 7, "max_version": 9}}));
    assert_eq!(error_code(&answer), "unsupported_version");
    // The error says what the daemon speaks.
    assert_eq!(
        answer["error"]["data"],
        json!({"min": MIN_PROTOCOL_VERSION, "max": PROTOCOL_VERSION})
    );
    let answer = raw.ask(json!({"id": 2, "method": "hello",
                                "params": {"min_version": 3, "max_version": 2}}));
    assert_eq!(error_code(&answer), "invalid_params");
    // The refusal does not count as a greeting.
    let answer = raw.ask(json!({"id": 3, "method": "status"}));
    assert_eq!(error_code(&answer), "hello_required");
    daemon.stop();
}

#[test]
fn hello_picks_the_highest_common_version() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    let answer = raw.ask(json!({"id": 1, "method": "hello",
                                "params": {"min_version": 0, "max_version": 99}}));
    assert_eq!(answer["result"]["version"], PROTOCOL_VERSION);
    daemon.stop();
}

#[test]
fn unknown_params_are_refused_even_after_hello() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    let answer = raw.ask(json!({"id": 2, "method": "status", "params": {"verbose": true}}));
    assert_eq!(error_code(&answer), "invalid_params");
    let answer = raw.ask(json!({"id": 3, "method": "from_the_future"}));
    assert_eq!(error_code(&answer), "unknown_method");
    daemon.stop();
}

#[test]
fn a_daemon_without_a_display_refuses_to_apply() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    let target = json!({"kind": "profile", "name": "desk"});
    for (method, params) in [
        ("apply", json!({"target": target, "save": true})),
        ("trial_apply", json!({"target": target, "timeout_secs": 10})),
        ("confirm", json!({})),
        ("revert", json!({})),
    ] {
        let answer = raw.ask(json!({"id": 9, "method": method, "params": params}));
        assert_eq!(answer["id"], 9, "{method}");
        assert_eq!(error_code(&answer), "internal", "{method}");
        let message = answer["error"]["message"].as_str().unwrap();
        assert!(message.contains("no display"), "{method}: {message}");
    }
    daemon.stop();
}

#[test]
fn bad_lines_get_errors_and_the_connection_survives() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();

    raw.send_line("this is not json");
    let answer = raw.recv().unwrap();
    assert_eq!(error_code(&answer), "bad_request");
    assert_eq!(answer["id"], Value::Null);

    let answer = raw.ask(json!({"id": 3, "method": "reboot"}));
    assert_eq!(
        (answer["id"].clone(), error_code(&answer)),
        (json!(3), "unknown_method")
    );

    let answer = raw.ask(json!({"id": 4, "method": "apply", "params": {"target": 1}}));
    assert_eq!(
        (answer["id"].clone(), error_code(&answer)),
        (json!(4), "invalid_params")
    );

    raw.send(&[0xff, 0xfe, b'\n']);
    assert_eq!(error_code(&raw.recv().unwrap()), "bad_request");

    // Still usable, and CRLF line ends are fine.
    raw.send(b"{\"id\": 6, \"method\": \"status\"}\r\n");
    assert_eq!(raw.recv().unwrap()["id"], 6);
    daemon.stop();
}

#[test]
fn a_line_over_the_limit_is_refused_and_skipped() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    let mut long = vec![b'a'; MAX_LINE_BYTES * 2 + 17];
    long.push(b'\n');
    raw.send(&long);
    let answer = raw.recv().unwrap();
    assert_eq!(error_code(&answer), "line_too_long");
    // The next request is read as a fresh line.
    assert_eq!(raw.ask(json!({"id": 8, "method": "status"}))["id"], 8);

    // A line of exactly the limit is not too long.
    let mut exact = vec![b' '; MAX_LINE_BYTES - 2];
    exact.extend_from_slice(b"{}");
    exact.push(b'\n');
    raw.send(&exact);
    assert_eq!(error_code(&raw.recv().unwrap()), "bad_request");
    daemon.stop();
}

#[test]
fn clients_are_served_side_by_side() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut first = Raw::connect(&tmp.socket());
    let mut second = Raw::connect(&tmp.socket());
    // The first client is greeted, the second is not.
    first.hello();
    assert_eq!(
        error_code(&second.ask(json!({"id": 1, "method": "status"}))),
        "hello_required"
    );
    assert!(first.ask(json!({"id": 2, "method": "status"}))["result"].is_object());
    daemon.stop();
}

#[test]
fn the_socket_is_private() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mode = fs::metadata(tmp.socket()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "mode is {mode:o}");
    daemon.stop();
}

#[test]
fn a_second_daemon_refuses_to_start_and_the_first_keeps_serving() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    match TestDaemon::start(&tmp.socket()) {
        Err(StartError::AlreadyRunning(path)) => assert_eq!(path, tmp.socket()),
        Err(other) => panic!("wrong error: {other}"),
        Ok(_) => panic!("a second daemon started"),
    }
    assert!(
        tmp.socket().exists(),
        "the refusal removed the first daemon's socket"
    );
    let mut raw = Raw::connect(&tmp.socket());
    assert!(raw.hello()["result"].is_object());
    daemon.stop();
}

#[test]
fn a_stale_socket_is_replaced() {
    let tmp = TempDir::new();
    // A socket file nobody listens on, as a crashed daemon leaves it.
    drop(UnixListener::bind(tmp.socket()).unwrap());
    assert!(tmp.socket().exists());
    let daemon = TestDaemon::start(&tmp.socket()).expect("a stale socket must not block the start");
    let mut raw = Raw::connect(&tmp.socket());
    assert!(raw.hello()["result"].is_object());
    daemon.stop();
}

#[test]
fn a_file_that_is_not_a_socket_is_left_alone() {
    let tmp = TempDir::new();
    fs::write(tmp.socket(), "precious").unwrap();
    match TestDaemon::start(&tmp.socket()) {
        Err(StartError::NotASocket(_)) => {}
        Err(other) => panic!("wrong error: {other}"),
        Ok(_) => panic!("started over a regular file"),
    }
    assert_eq!(fs::read_to_string(tmp.socket()).unwrap(), "precious");
}

#[test]
fn a_missing_directory_is_refused() {
    let tmp = TempDir::new();
    let socket = tmp.path().join("missing").join("crabrandr.sock");
    assert!(matches!(
        TestDaemon::start(&socket),
        Err(StartError::RuntimeDir(_))
    ));
}

#[test]
fn a_clean_exit_removes_the_socket_and_closes_clients() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    daemon.stop();
    assert!(!tmp.socket().exists(), "the socket file is still there");
    assert!(raw.recv().is_none(), "the client connection stayed open");
    // And a new daemon can start in its place.
    TestDaemon::start(&tmp.socket()).unwrap().stop();
}

#[test]
fn the_client_reports_a_running_daemon() {
    let tmp = TempDir::new();
    assert_eq!(
        daemon_state(&tmp.socket()).unwrap(),
        None,
        "no socket, no daemon"
    );

    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let state = daemon_state(&tmp.socket()).unwrap().expect("a daemon runs");
    assert_eq!(state.version, env!("CARGO_PKG_VERSION"));
    assert!(!state.status.paused && !state.status.trial);
    daemon.stop();

    assert_eq!(daemon_state(&tmp.socket()).unwrap(), None, "stopped again");
}

#[test]
fn a_stale_socket_counts_as_no_daemon_for_the_client() {
    let tmp = TempDir::new();
    drop(UnixListener::bind(tmp.socket()).unwrap());
    assert_eq!(daemon_state(&tmp.socket()).unwrap(), None);
}

#[test]
fn the_client_turns_an_error_answer_into_an_error() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut client = Client::connect(&tmp.socket()).unwrap().unwrap();
    // No hello yet.
    let error = client.status().unwrap_err().to_string();
    assert!(error.contains("hello"), "{error}");
    client.hello().unwrap();
    assert!(!client.status().unwrap().paused);
    daemon.stop();
}

#[test]
fn error_codes_in_answers_match_the_protocol() {
    // The strings the daemon sends are the serialised `ErrorCode`s.
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    let answer = raw.ask(json!({"id": 1, "method": "status"}));
    assert_eq!(
        answer["error"]["code"],
        serde_json::to_value(ErrorCode::HelloRequired).unwrap()
    );
    daemon.stop();
}

fn stale_socket(path: &Path) {
    drop(UnixListener::bind(path).unwrap());
}

#[test]
fn simultaneous_starts_over_a_stale_socket_leave_exactly_one_daemon() {
    const STARTERS: usize = 8;
    for round in 0..25 {
        let tmp = TempDir::new();
        stale_socket(&tmp.socket());
        let barrier = Arc::new(std::sync::Barrier::new(STARTERS));
        let starters: Vec<_> = (0..STARTERS)
            .map(|_| {
                let (socket, barrier) = (tmp.socket(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    TestDaemon::start(&socket)
                })
            })
            .collect();
        let results: Vec<_> = starters.into_iter().map(|t| t.join().unwrap()).collect();
        let (started, refused): (Vec<_>, Vec<_>) = results.into_iter().partition(Result::is_ok);
        assert_eq!(
            started.len(),
            1,
            "round {round}: {} daemons started",
            started.len()
        );
        for refusal in refused {
            assert!(
                matches!(refusal, Err(StartError::AlreadyRunning(_))),
                "round {round}: {}",
                refusal.err().unwrap()
            );
        }
        // Losing the race must not have touched the winner's socket.
        let mut raw = Raw::connect(&tmp.socket());
        assert!(raw.hello()["result"].is_object(), "round {round}");
        started.into_iter().next().unwrap().ok().unwrap().stop();
        assert!(!tmp.socket().exists(), "round {round}: socket left behind");
    }
}

#[test]
fn the_lock_alone_keeps_a_second_daemon_out() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    // Even with the socket file gone, the first daemon still holds the lock.
    fs::remove_file(tmp.socket()).unwrap();
    assert!(matches!(
        TestDaemon::start(&tmp.socket()),
        Err(StartError::AlreadyRunning(_))
    ));
    daemon.stop();
    // The lock goes with the daemon.
    TestDaemon::start(&tmp.socket()).unwrap().stop();
}

#[test]
fn a_lock_let_go_is_free_although_a_child_being_started_has_a_copy() {
    let tmp = TempDir::new();
    let lock = take_lock(&tmp.socket()).unwrap();
    // What a fork on another thread leaves in the child until its exec.
    let copy = lock.0.try_clone().unwrap();
    assert!(matches!(
        take_lock(&tmp.socket()),
        Err(StartError::AlreadyRunning(_))
    ));
    drop(lock);
    take_lock(&tmp.socket()).expect("the lock was let go");
    drop(copy);
}

#[test]
fn a_daemon_removes_only_the_socket_it_created() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    fs::remove_file(tmp.socket()).unwrap();
    let foreign = UnixListener::bind(tmp.socket()).unwrap();
    daemon.stop();
    let meta = fs::symlink_metadata(tmp.socket()).expect("the foreign socket was removed");
    assert!(std::os::unix::fs::FileTypeExt::is_socket(&meta.file_type()));
    drop(foreign);
}

#[test]
fn a_directory_open_to_others_is_refused_by_daemon_and_client() {
    let tmp = TempDir::new();
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o755)).unwrap();
    match TestDaemon::start(&tmp.socket()) {
        Err(StartError::RuntimeDir(error)) => assert!(error.to_string().contains("must be 700")),
        Err(other) => panic!("wrong error: {other}"),
        Ok(_) => panic!("started in an open directory"),
    }
    assert!(!tmp.socket().exists());
    // A socket that is there anyway is not connected to.
    let listener = UnixListener::bind(tmp.socket()).unwrap();
    let error = Client::connect(&tmp.socket())
        .err()
        .expect("connected")
        .to_string();
    assert!(error.contains("must be 700"), "{error}");
    let error = daemon_state(&tmp.socket()).unwrap_err().to_string();
    assert!(error.contains("must be 700"), "{error}");
    drop(listener);
}

#[test]
fn a_client_over_the_connection_limit_is_refused_cleanly() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut held: Vec<Raw> = (0..MAX_CONNECTIONS)
        .map(|_| {
            let mut raw = Raw::connect(&tmp.socket());
            // The answer proves the daemon has taken the connection.
            assert!(raw.hello()["result"].is_object());
            raw
        })
        .collect();

    let mut extra = Raw::connect(&tmp.socket());
    let answer = extra.recv().expect("no refusal sent");
    assert_eq!(error_code(&answer), "too_many_connections");
    assert!(extra.recv().is_none(), "the refused connection stayed open");

    // A freed slot is reused. The daemon notices the close asynchronously, so a client
    // that arrives too early is refused again and tries once more.
    held.pop();
    loop {
        let mut raw = Raw::connect(&tmp.socket());
        let Some(answer) = raw.recv_or_hello() else {
            continue;
        };
        if answer["result"].is_object() {
            break;
        }
        assert_eq!(error_code(&answer), "too_many_connections");
        std::thread::yield_now();
    }
    daemon.stop();
}

#[test]
fn subscribe_answers_before_events_and_requests_stay_allowed() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let events = daemon.events.clone();
    let publisher = std::thread::spawn(move || {
        for _ in 0..40 {
            events.publish(&Event::Paused);
            std::thread::yield_now();
        }
    });
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    raw.send_line(&json!({"id": 2, "method": "subscribe"}).to_string());
    let first = raw.recv().unwrap();
    assert_eq!(
        first,
        json!({"id": 2, "result": {}}),
        "an event came before the answer"
    );

    // A request on the subscribed connection; events may come before its answer.
    raw.send_line(&json!({"id": 3, "method": "status"}).to_string());
    loop {
        let line = raw.recv().expect("connection closed");
        if line.get("id").is_some() {
            assert_eq!(line["id"], 3);
            assert_eq!(line["result"]["paused"], false);
            break;
        }
        assert_eq!(line, json!({"event": "paused"}));
    }
    publisher.join().unwrap();
    daemon.stop();
}

#[test]
fn events_go_to_subscribers_only() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut subscriber = Raw::connect(&tmp.socket());
    let mut bystander = Raw::connect(&tmp.socket());
    subscriber.hello();
    bystander.hello();
    assert!(subscriber.ask(json!({"id": 2, "method": "subscribe"}))["result"].is_object());
    // A second subscribe changes nothing: one event, not two.
    assert!(subscriber.ask(json!({"id": 3, "method": "subscribe"}))["result"].is_object());
    assert_eq!(daemon.events.subscribers(), 1);

    daemon
        .events
        .publish(&Event::TrialStarted { timeout_secs: 9 });
    assert_eq!(
        subscriber.recv().unwrap(),
        json!({"event": "trial_started", "timeout_secs": 9})
    );
    // The bystander's next line is its own answer.
    assert_eq!(bystander.ask(json!({"id": 4, "method": "status"}))["id"], 4);
    daemon.events.publish(&Event::Resumed);
    assert_eq!(subscriber.recv().unwrap(), json!({"event": "resumed"}));
    daemon.stop();
}

#[test]
fn a_subscriber_that_falls_behind_is_disconnected_and_nobody_else_waits() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut stuck = Raw::connect(&tmp.socket());
    stuck.hello();
    assert!(stuck.ask(json!({"id": 2, "method": "subscribe"}))["result"].is_object());

    // Big events, and the client reads none of them: its socket buffer and then its queue
    // fill up.
    let big = Event::ApplyFailed {
        message: "x".repeat(64 * 1024),
        failure: ApplyFailure {
            output: None,
            step: None,
            rollback: Rollback::NotNeeded,
        },
    };
    let mut published = 0;
    while daemon.events.subscribers() > 0 {
        assert!(
            published < 100_000,
            "the stuck subscriber was never dropped"
        );
        daemon.events.publish(&big);
        published += 1;
    }
    assert!(
        published > OUTBOUND_QUEUE,
        "dropped after only {published} events"
    );

    // Another client is served as if nothing happened.
    let mut other = Raw::connect(&tmp.socket());
    assert!(other.hello()["result"].is_object());

    // The stuck client sees what was buffered, then the end of the connection.
    let mut lines = 0;
    while stuck.recv_raw().is_some() {
        lines += 1;
    }
    assert!(lines > 0);
    daemon.stop();
}

#[test]
fn a_client_that_never_reads_answers_is_disconnected() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut mute = Raw::connect(&tmp.socket());
    // A block of requests, each answered with a short error.
    let request = b"{\"id\": 1, \"method\": \"status\"}\n";
    let block: Vec<u8> = request
        .iter()
        .copied()
        .cycle()
        .take(request.len() * 2000)
        .collect();
    let mut writes = 0;
    loop {
        assert!(
            writes < 100_000,
            "the daemon kept a client that never reads"
        );
        if mute.writer.write_all(&block).is_err() {
            break;
        }
        writes += 1;
        // Each round trip of a second client shows the loop is not stuck on the first.
        if writes % 16 == 0 {
            let mut other = Raw::connect(&tmp.socket());
            assert!(other.hello()["result"].is_object());
        }
    }
    let mut other = Raw::connect(&tmp.socket());
    assert!(other.hello()["result"].is_object());
    daemon.stop();
}

#[test]
fn the_client_reads_events_and_tells_unknown_ones_apart() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut client = Client::connect(&tmp.socket()).unwrap().unwrap();
    client.hello().unwrap();
    client.subscribe().unwrap();
    daemon.events.publish(&Event::Paused);
    daemon.events.publish(&Event::Unknown);
    // An event that arrives while the client waits for an answer is kept for later.
    assert!(!client.status().unwrap().trial);
    assert_eq!(client.next_event().unwrap(), Event::Paused);
    assert_eq!(client.next_event().unwrap(), Event::Unknown);
    daemon.stop();
}

/// A one-connection stand-in for a daemon: it reads one line, then runs `reply`.
fn stub_daemon(
    socket: &Path,
    reply: impl FnOnce(&mut UnixStream) + Send + 'static,
) -> std::thread::JoinHandle<()> {
    let listener = UnixListener::bind(socket).unwrap();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        reply(&mut stream);
    })
}

#[test]
fn the_client_checks_the_id_of_error_answers() {
    let tmp = TempDir::new();
    let stub = stub_daemon(&tmp.socket(), |stream| {
        let answer = json!({"id": 99, "error": {"code": "internal", "message": "not yours"}});
        writeln!(stream, "{answer}").unwrap();
    });
    let mut client = Client::connect(&tmp.socket()).unwrap().unwrap();
    let error = client.hello().unwrap_err().to_string();
    assert!(error.contains("different request"), "{error}");
    stub.join().unwrap();
}

#[test]
fn the_client_survives_error_codes_it_does_not_know() {
    let tmp = TempDir::new();
    let stub = stub_daemon(&tmp.socket(), |stream| {
        let answer = json!({"id": 1, "error": {"code": "from_the_future", "message": "new"}});
        writeln!(stream, "{answer}").unwrap();
    });
    let mut client = Client::connect(&tmp.socket()).unwrap().unwrap();
    let error = client.hello().unwrap_err().to_string();
    assert!(error.contains("new"), "{error}");
    stub.join().unwrap();
}

#[test]
fn the_client_gives_up_on_a_daemon_that_never_answers() {
    let tmp = TempDir::new();
    let (release, hold) = std::sync::mpsc::channel::<()>();
    let stub = stub_daemon(&tmp.socket(), move |_stream| {
        // Keep the connection open and silent until the test is done.
        let _ = hold.recv_timeout(HANG_GUARD);
    });
    let error = crate::client::daemon_state_with_timeout(&tmp.socket(), Duration::from_millis(200))
        .unwrap_err()
        .to_string();
    assert!(error.contains("did not answer"), "{error}");
    release.send(()).unwrap();
    stub.join().unwrap();
}

#[test]
fn an_answer_survives_a_client_that_closes_its_sending_side() {
    const CLIENTS: usize = 8;
    const ROUNDS: usize = 100;
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let hello = json!({"id": 1, "method": "hello",
        "params": {"min_version": MIN_PROTOCOL_VERSION, "max_version": PROTOCOL_VERSION}});
    let status = json!({"id": 2, "method": "status"});
    let workers: Vec<_> = (0..CLIENTS)
        .map(|worker| {
            let (socket, hello, status) = (tmp.socket(), hello.clone(), status.clone());
            std::thread::spawn(move || {
                for round in 0..ROUNDS {
                    let mut stream = UnixStream::connect(&socket).unwrap();
                    stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
                    write!(stream, "{hello}\n{status}\n").unwrap();
                    stream.shutdown(std::net::Shutdown::Write).unwrap();
                    let mut answers = String::new();
                    stream
                        .read_to_string(&mut answers)
                        .unwrap_or_else(|e| panic!("worker {worker} round {round}: {e}"));
                    assert_eq!(
                        answers.lines().count(),
                        2,
                        "worker {worker} round {round} lost an answer: {answers:?}"
                    );
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    daemon.stop();
}

#[test]
fn a_request_without_a_newline_before_the_close_is_still_answered() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut stream = UnixStream::connect(tmp.socket()).unwrap();
    stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
    write!(stream, r#"{{"id": 5, "method": "status"}}"#).unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let mut answers = String::new();
    stream.read_to_string(&mut answers).unwrap();
    assert!(answers.contains("hello_required"), "{answers:?}");
    daemon.stop();
}

/// The request and the end of the stream are both there before the daemon first reads, so
/// the outcome does not depend on timing: the answers must still be written.
#[test]
fn answers_are_written_when_the_end_of_the_stream_is_already_there() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (mut client, server_end) = tokio::net::UnixStream::pair().unwrap();
        let hello = json!({"id": 1, "method": "hello",
            "params": {"min_version": MIN_PROTOCOL_VERSION, "max_version": PROTOCOL_VERSION}});
        client
            .write_all(format!("{hello}\n{}\n", json!({"id": 2, "method": "status"})).as_bytes())
            .await
            .unwrap();
        client.shutdown().await.unwrap();
        let permit = Arc::new(tokio::sync::Semaphore::new(1))
            .acquire_owned()
            .await
            .unwrap();
        let served = tokio::spawn(connection(
            server_end,
            detached_shared(),
            Duration::from_secs(60),
            permit,
        ));
        let mut answers = String::new();
        tokio::time::timeout(HANG_GUARD, client.read_to_string(&mut answers))
            .await
            .expect("no end of stream within the hang guard")
            .unwrap();
        assert_eq!(answers.lines().count(), 2, "answers lost: {answers:?}");
        served.await.unwrap();
    });
}

/// Shared state that is not kept in a file.
fn detached_shared() -> Shared {
    let events = Events::default();
    Shared {
        pause: PauseState::in_memory(events.clone()),
        events,
        applies: None,
    }
}

/// Runs `scenario` on a runtime whose clock is paused: time moves only when every task is
/// waiting, by exactly as much as the next timer needs. The client is a task of the same
/// runtime, so it cannot be slow in real time; no machine load changes the outcome.
fn in_virtual_time<F: std::future::Future>(
    scenario: impl FnOnce(UnixStreamPair) -> F,
) -> F::Output {
    in_virtual_time_with(detached_shared(), scenario)
}

/// [`in_virtual_time`] with the connection's shared state given.
fn in_virtual_time_with<F: std::future::Future>(
    shared: Shared,
    scenario: impl FnOnce(UnixStreamPair) -> F,
) -> F::Output {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        let (client, server_end) = tokio::net::UnixStream::pair().unwrap();
        let permit = Arc::new(tokio::sync::Semaphore::new(1))
            .acquire_owned()
            .await
            .unwrap();
        // The deadline starts at accept, which is now.
        let served = tokio::spawn(connection(
            server_end,
            shared,
            IDLE_TIMEOUT,
            permit,
        ));
        // A bound in virtual time, so a daemon that never closes fails the test instead of
        // hanging it. The longest scenario sleeps 100 deadlines.
        let limit = IDLE_TIMEOUT * 1000;
        tokio::time::timeout(limit, async {
            let out = scenario(UnixStreamPair { client }).await;
            served.await.unwrap();
            out
        })
        .await
        .unwrap_or_else(|_| {
            panic!("the scenario did not finish within {limit:?} of virtual time: the daemon kept a connection it should have closed")
        })
    })
}

struct UnixStreamPair {
    client: tokio::net::UnixStream,
}

impl UnixStreamPair {
    async fn send(&mut self, request: Value) {
        use tokio::io::AsyncWriteExt;
        self.client
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
    }

    /// One answer line, or `None` at the end of the stream.
    async fn answer(&mut self) -> Option<Value> {
        use tokio::io::AsyncBufReadExt;
        let mut line = String::new();
        match tokio::io::BufReader::new(&mut self.client)
            .read_line(&mut line)
            .await
        {
            Ok(read) if read > 0 => Some(serde_json::from_str(&line).unwrap()),
            // The end of the stream, or a reset by the daemon closing it.
            _ => None,
        }
    }
}

fn hello_request() -> Value {
    json!({"id": 1, "method": "hello",
        "params": {"min_version": MIN_PROTOCOL_VERSION, "max_version": PROTOCOL_VERSION}})
}

#[test]
fn a_connection_that_stays_silent_before_hello_is_closed_at_the_deadline() {
    in_virtual_time(|mut conn| async move {
        let start = tokio::time::Instant::now();
        assert!(
            conn.answer().await.is_none(),
            "the silent connection stayed open"
        );
        assert_eq!(start.elapsed(), IDLE_TIMEOUT);
    });
}

#[test]
fn requests_without_hello_do_not_move_the_deadline() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    in_virtual_time(|conn| async move {
        let start = tokio::time::Instant::now();
        let (reader, mut writer) = conn.client.into_split();
        // One request every 20 seconds, none of them a hello, for as long as the daemon
        // lets it.
        let sender = tokio::spawn(async move {
            loop {
                let line = format!("{}\n", json!({"id": 3, "method": "status"}));
                if writer.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(20)).await;
            }
        });
        let mut reader = tokio::io::BufReader::new(reader);
        let mut answers = 0;
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line).await {
                Ok(read) if read > 0 => {
                    assert_eq!(
                        error_code(&serde_json::from_str(&line).unwrap()),
                        "hello_required"
                    );
                    answers += 1;
                }
                _ => break,
            }
        }
        // Requests at 0 s and 20 s were answered; the 40 s one never was.
        assert_eq!(answers, 2);
        assert_eq!(
            start.elapsed(),
            IDLE_TIMEOUT,
            "closed at the deadline from accept"
        );
        sender.abort();
    });
}

#[test]
fn a_refused_hello_does_not_end_the_deadline() {
    in_virtual_time(|mut conn| async move {
        let start = tokio::time::Instant::now();
        conn.send(json!({"id": 1, "method": "hello",
            "params": {"min_version": 7, "max_version": 9}}))
            .await;
        assert_eq!(
            error_code(&conn.answer().await.unwrap()),
            "unsupported_version"
        );
        assert!(conn.answer().await.is_none());
        assert_eq!(start.elapsed(), IDLE_TIMEOUT);
    });
}

#[test]
fn a_good_hello_ends_the_deadline_for_good() {
    in_virtual_time(|mut conn| async move {
        // Late, but before the deadline.
        tokio::time::sleep(IDLE_TIMEOUT - Duration::from_secs(1)).await;
        conn.send(hello_request()).await;
        assert!(conn.answer().await.unwrap()["result"].is_object());
        // Far past the deadline the connection is still served.
        tokio::time::sleep(IDLE_TIMEOUT * 100).await;
        conn.send(json!({"id": 2, "method": "status"})).await;
        assert_eq!(conn.answer().await.unwrap()["id"], 2);
        // Dropping the client ends the connection.
        drop(conn);
    });
}

/// Sends `method` with empty params and returns the answer.
fn call(raw: &mut Raw, id: u64, method: &str) -> Value {
    raw.ask(json!({"id": id, "method": method, "params": {}}))
}

fn status_paused(raw: &mut Raw, id: u64) -> bool {
    raw.ask(json!({"id": id, "method": "status"}))["result"]["paused"]
        .as_bool()
        .expect("`paused` is a bool")
}

#[test]
fn pause_and_resume_change_status_and_the_flag_the_loop_reads() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    assert!(!daemon.pause.is_paused());
    assert_eq!(call(&mut raw, 2, "pause"), json!({"id": 2, "result": {}}));
    assert!(daemon.pause.is_paused());
    assert!(status_paused(&mut raw, 3));
    assert_eq!(call(&mut raw, 4, "resume"), json!({"id": 4, "result": {}}));
    assert!(!daemon.pause.is_paused());
    assert!(!status_paused(&mut raw, 5));
    daemon.stop();
}

#[test]
fn the_paused_state_is_shared_by_all_clients() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut one = Raw::connect(&tmp.socket());
    let mut two = Raw::connect(&tmp.socket());
    one.hello();
    two.hello();
    call(&mut one, 2, "pause");
    assert!(status_paused(&mut two, 2));
    call(&mut two, 3, "resume");
    assert!(!status_paused(&mut one, 3));
    daemon.stop();
}

#[test]
fn pause_and_resume_publish_one_event_per_change() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut watcher = Raw::connect(&tmp.socket());
    watcher.hello();
    watcher.send_line(&json!({"id": 2, "method": "subscribe"}).to_string());
    assert_eq!(watcher.recv().unwrap(), json!({"id": 2, "result": {}}));
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    // Repeating a request changes nothing and says nothing.
    call(&mut raw, 2, "pause");
    call(&mut raw, 3, "pause");
    call(&mut raw, 4, "resume");
    call(&mut raw, 5, "resume");
    // A marker after the last change: everything before it was already queued.
    daemon
        .events
        .publish(&Event::TrialStarted { timeout_secs: 1 });
    assert_eq!(watcher.recv().unwrap(), json!({"event": "paused"}));
    assert_eq!(watcher.recv().unwrap(), json!({"event": "resumed"}));
    assert_eq!(
        watcher.recv().unwrap(),
        json!({"event": "trial_started", "timeout_secs": 1})
    );
    daemon.stop();
}

#[test]
fn pause_and_resume_refuse_params_and_need_hello() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    let answer = call(&mut raw, 1, "pause");
    assert_eq!(error_code(&answer), "hello_required");
    assert!(!daemon.pause.is_paused());
    raw.hello();
    for method in ["pause", "resume"] {
        let answer = raw.ask(json!({"id": 9, "method": method, "params": {"for": 5}}));
        assert_eq!(error_code(&answer), "invalid_params", "{method}");
    }
    assert!(!daemon.pause.is_paused());
    // Without a params object, as `status` allows.
    assert!(raw.ask(json!({"id": 10, "method": "pause"}))["result"].is_object());
    assert!(daemon.pause.is_paused());
    daemon.stop();
}

#[test]
fn a_restarted_daemon_is_still_paused_and_says_since_when() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    assert!(raw.ask(json!({"id": 2, "method": "status"}))["result"]["paused_since"].is_null());
    call(&mut raw, 3, "pause");
    let since = raw.ask(json!({"id": 4, "method": "status"}))["result"]["paused_since"].clone();
    assert!(since.as_u64().is_some_and(|s| s > 0), "{since}");
    daemon.stop();

    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    assert!(daemon.pause.is_paused());
    assert!(daemon.pause.permit().is_none());
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    let status = raw.ask(json!({"id": 2, "method": "status"}));
    assert_eq!(status["result"]["paused"], true);
    assert_eq!(status["result"]["paused_since"], since);

    call(&mut raw, 3, "resume");
    daemon.stop();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    assert!(
        !daemon.pause.is_paused(),
        "a resumed daemon restarts active"
    );
    assert!(daemon.pause.permit().is_some());
    daemon.stop();
}

#[test]
fn a_restart_after_a_crash_stays_paused() {
    // A crash leaves the file and a stale socket behind; the lock is gone with the process.
    let tmp = TempDir::new();
    fs::write(tmp.path().join("crabrandr.paused"), "1700000000\n").unwrap();
    stale_socket(&tmp.socket());
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    assert_eq!(daemon.pause.since(), Some(1_700_000_000));
    daemon.stop();
}

#[test]
fn an_unreadable_pause_file_means_paused() {
    let tmp = TempDir::new();
    fs::write(tmp.path().join("crabrandr.paused"), "garbage").unwrap();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    assert!(daemon.pause.is_paused());
    daemon.stop();
}

#[test]
fn an_empty_directory_at_the_pause_file_path_does_not_block_resume() {
    let tmp = TempDir::new();
    fs::create_dir(tmp.path().join("crabrandr.paused")).unwrap();
    // The unreadable path counts as paused; resume clears the empty directory.
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    assert!(daemon.pause.is_paused());
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    assert!(call(&mut raw, 2, "resume")["result"].is_object());
    assert!(!status_paused(&mut raw, 3));
    assert!(!tmp.path().join("crabrandr.paused").exists());
    // And pausing works again, with a file.
    call(&mut raw, 4, "pause");
    assert!(tmp.path().join("crabrandr.paused").is_file());
    daemon.stop();
}

#[test]
fn a_directory_with_content_at_the_pause_file_path_is_named_in_the_error() {
    let tmp = TempDir::new();
    let path = tmp.path().join("crabrandr.paused");
    fs::create_dir(&path).unwrap();
    fs::write(path.join("keep"), "mine").unwrap();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    let answer = call(&mut raw, 2, "resume");
    assert_eq!(error_code(&answer), "internal");
    let message = answer["error"]["message"].as_str().unwrap();
    assert!(message.contains(path.to_str().unwrap()), "{message}");
    assert!(status_paused(&mut raw, 3), "the state did not change");
    assert!(
        path.join("keep").exists(),
        "someone else's files are left alone"
    );
    daemon.stop();
}

#[test]
fn a_failed_save_names_the_path_and_leaves_no_temporary_file() {
    let tmp = TempDir::new();
    let path = tmp.path().join("crabrandr.paused");
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    // A non-empty directory where the file goes makes the rename fail.
    fs::create_dir(&path).unwrap();
    fs::write(path.join("keep"), "mine").unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    let answer = call(&mut raw, 2, "pause");
    assert_eq!(error_code(&answer), "internal");
    assert!(
        answer["error"]["message"]
            .as_str()
            .unwrap()
            .contains(path.to_str().unwrap())
    );
    assert!(!status_paused(&mut raw, 3), "the state did not change");
    assert!(!tmp.path().join("crabrandr.paused.tmp").exists());
    daemon.stop();
}

/// Puts a non-empty directory where the pause file is, so that writing it fails.
fn block_pause_file(path: &std::path::Path) {
    fs::remove_file(path).unwrap();
    fs::create_dir(path).unwrap();
    fs::write(path.join("keep"), "mine").unwrap();
}

#[test]
fn a_pause_gives_both_a_stuck_apply_and_a_failed_update_of_the_file() {
    let tmp = TempDir::new();
    let path = tmp.path().join("crabrandr.paused");
    virtual_runtime().block_on(async {
        let state = PauseState::new(Events::default(), Some(path.clone()));
        let _stuck = state.permit().unwrap();
        let pausing = tokio::spawn({
            let state = state.clone();
            async move { state.pause(Duration::from_secs(30)).await }
        });
        tokio::task::yield_now().await;
        block_pause_file(&path);
        state.chosen(Some(&"a".repeat(64)));
        let result = pausing.await.unwrap();
        assert!(
            matches!(
                result,
                Err(PauseError::NotKept {
                    apply_running: true,
                    ..
                })
            ),
            "{result:?}"
        );
    });
}

#[test]
fn a_setup_shown_already_is_not_owed_until_another_setup_is_held_back() {
    let state = PauseState::in_memory(Events::default());
    let [panel, docked, other] = ["a", "b", "c"].map(|digit| digit.repeat(64));
    state.looked(&panel, LookEnd::Settled);
    virtual_runtime().block_on(async { state.pause(Duration::ZERO).await.unwrap() });
    state.looked(&docked, LookEnd::Settled);
    // The same setup again, changed by hand.
    state.looked(&docked, LookEnd::Refused);
    state.resume().unwrap();
    assert!(!state.take_resumed().unwrap().owed);

    virtual_runtime().block_on(async { state.pause(Duration::ZERO).await.unwrap() });
    state.looked(&other, LookEnd::Settled);
    state.looked(&panel, LookEnd::Refused);
    state.looked(&other, LookEnd::Refused);
    state.resume().unwrap();
    assert!(state.take_resumed().unwrap().owed);
}

#[test]
fn a_failed_update_of_the_pause_file_is_told_to_the_next_pause() {
    let tmp = TempDir::new();
    let path = tmp.path().join("crabrandr.paused");
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    assert!(call(&mut raw, 2, "pause")["result"].is_object());
    block_pause_file(&path);
    // An apply of the user's while paused changes what the file is to keep.
    let setup = "a".repeat(64);
    daemon.pause.chosen(Some(&setup));

    let answer = call(&mut raw, 3, "pause");
    assert_eq!(error_code(&answer), "internal");
    let message = answer["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("paused, but cannot save"), "{message}");
    assert!(message.contains(path.to_str().unwrap()), "{message}");
    assert!(
        message.contains("remove that path if it is not a file"),
        "{message}"
    );
    assert!(status_paused(&mut raw, 4), "the pause stays");

    // With the way clear, pausing again writes what was not saved.
    fs::remove_dir_all(&path).unwrap();
    assert!(call(&mut raw, 5, "pause")["result"].is_object());
    let kept = fs::read_to_string(&path).unwrap();
    assert_eq!(kept.lines().nth(2), Some(setup.as_str()));
    daemon.stop();
}

#[test]
fn a_pause_waiting_for_an_apply_is_told_when_the_file_cannot_be_updated() {
    let tmp = TempDir::new();
    let path = tmp.path().join("crabrandr.paused");
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    let permit = daemon.pause.permit().unwrap();
    raw.send_line(&json!({"id": 2, "method": "pause"}).to_string());
    let start = std::time::Instant::now();
    while !daemon.pause.is_paused() {
        assert!(start.elapsed() < std::time::Duration::from_secs(10));
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    block_pause_file(&path);
    daemon.pause.chosen(Some(&"a".repeat(64)));
    drop(permit);

    let answer = raw.recv().unwrap();
    assert_eq!(error_code(&answer), "internal");
    let message = answer["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("paused, but cannot save"), "{message}");
    daemon.stop();
}

#[test]
fn concurrent_pauses_and_resumes_leave_every_subscriber_with_the_final_state() {
    const CLIENTS: usize = 6;
    const ROUNDS: u64 = 25;
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut watchers: Vec<Raw> = (0..3)
        .map(|_| {
            let mut raw = Raw::connect(&tmp.socket());
            raw.hello();
            raw.send_line(&json!({"id": 2, "method": "subscribe"}).to_string());
            assert_eq!(raw.recv().unwrap(), json!({"id": 2, "result": {}}));
            raw
        })
        .collect();
    let socket = tmp.socket();
    let workers: Vec<_> = (0..CLIENTS)
        .map(|n| {
            let socket = socket.clone();
            std::thread::spawn(move || {
                let mut raw = Raw::connect(&socket);
                raw.hello();
                for round in 0..ROUNDS {
                    let method = if (n as u64 + round).is_multiple_of(2) {
                        "pause"
                    } else {
                        "resume"
                    };
                    let answer = call(&mut raw, 10 + round, method);
                    assert!(answer["result"].is_object(), "{answer}");
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    let final_paused = daemon.pause.is_paused();
    // Every change is queued before its answer, so all events are in each queue now; the
    // marker ends the read.
    daemon
        .events
        .publish(&Event::TrialStarted { timeout_secs: 1 });
    for watcher in &mut watchers {
        let mut last = None;
        let mut previous = None;
        loop {
            let event = watcher.recv().expect("connection closed");
            match event["event"].as_str().unwrap() {
                "trial_started" => break,
                name @ ("paused" | "resumed") => {
                    assert_ne!(previous, Some(name.to_owned()), "an event repeated: {name}");
                    previous = Some(name.to_owned());
                    last = Some(name == "paused");
                }
                other => panic!("unexpected event {other}"),
            }
        }
        assert_eq!(last.unwrap_or(false), final_paused);
    }
    daemon.stop();
}

#[test]
fn the_client_pauses_and_resumes() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let mut client = Client::connect(&tmp.socket()).unwrap().unwrap();
    client.hello().unwrap();
    client.pause().unwrap();
    assert!(client.status().unwrap().paused);
    client.resume().unwrap();
    assert!(!client.status().unwrap().paused);
    daemon.stop();
}

fn virtual_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
}

#[test]
fn a_permit_is_refused_while_paused_and_pause_waits_for_a_running_apply() {
    virtual_runtime().block_on(async {
        let state = PauseState::in_memory(Events::default());
        let permit = state.permit().expect("active: leave to apply");
        let pausing = tokio::spawn({
            let state = state.clone();
            async move { state.pause(Duration::from_secs(30)).await }
        });
        // The state is in force for applies that have not started, at once.
        tokio::task::yield_now().await;
        assert!(state.is_paused());
        assert!(state.permit().is_none());
        // The answer waits for the running apply.
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert!(
            !pausing.is_finished(),
            "answered while an apply was running"
        );
        drop(permit);
        pausing.await.unwrap().unwrap();
        assert!(state.permit().is_none());
        state.resume().unwrap();
        assert!(state.permit().is_some());
    });
}

#[test]
fn pause_gives_up_waiting_for_an_apply_that_does_not_end() {
    virtual_runtime().block_on(async {
        let state = PauseState::in_memory(Events::default());
        let _stuck = state.permit().unwrap();
        let result = state.pause(Duration::from_secs(30)).await;
        assert!(matches!(result, Err(PauseError::ApplyStillRunning)));
        assert!(state.is_paused(), "paused all the same");
        assert!(state.permit().is_none());
    });
}

#[test]
fn the_answer_to_pause_waits_for_the_running_apply() {
    let tmp = TempDir::new();
    let daemon = TestDaemon::start(&tmp.socket()).unwrap();
    let permit = daemon.pause.permit().unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    raw.send_line(&json!({"id": 2, "method": "pause"}).to_string());
    // Paused for new applies as soon as the request is taken up.
    let paused_at = std::time::Instant::now();
    while daemon.pause.permit().is_some() {
        assert!(paused_at.elapsed() < HANG_GUARD, "pause never took effect");
        std::thread::yield_now();
    }
    // A second connection answers meanwhile, and shows paused.
    let mut other = Raw::connect(&tmp.socket());
    other.hello();
    assert!(status_paused(&mut other, 2));
    drop(permit);
    assert_eq!(raw.recv().unwrap(), json!({"id": 2, "result": {}}));
    daemon.stop();
}

#[test]
fn a_resume_during_a_pause_wait_is_not_answered_with_a_pause() {
    virtual_runtime().block_on(async {
        let state = PauseState::in_memory(Events::default());
        let permit = state.permit().unwrap();
        let pausing = tokio::spawn({
            let state = state.clone();
            async move { state.pause(Duration::from_secs(30)).await }
        });
        tokio::task::yield_now().await;
        assert!(state.is_paused());
        state.resume().unwrap();
        drop(permit);
        let result = pausing.await.unwrap();
        assert!(
            matches!(result, Err(PauseError::ResumedMeanwhile)),
            "{result:?}"
        );
        assert!(!state.is_paused());
    });
}

#[test]
fn a_pause_held_back_by_a_running_apply_is_answered_after_the_usual_client_timeout() {
    // The client waits `pause_timeout` for this answer, more than the daemon's cap.
    assert!(crate::client::pause_timeout(crate::client::IO_TIMEOUT) > PAUSE_WAIT);
    let shared = detached_shared();
    let pause = shared.pause.clone();
    in_virtual_time_with(shared, |mut conn| async move {
        let permit = pause.permit().expect("active");
        conn.send(hello_request()).await;
        conn.answer().await.unwrap();
        conn.send(json!({"id": 2, "method": "pause"})).await;
        // Past the usual 5 s of the client, the apply still runs: no answer yet.
        let early = tokio::time::timeout(crate::client::IO_TIMEOUT * 2, conn.answer()).await;
        assert!(early.is_err(), "answered while an apply was running");
        assert!(pause.is_paused());
        drop(permit);
        let answer = conn.answer().await.unwrap();
        assert_eq!(answer, json!({"id": 2, "result": {}}));
    });
}

/// The next event on `raw`, skipping answers.
fn next_event(raw: &mut Raw) -> Value {
    loop {
        let line = raw.recv().expect("the daemon closed the connection");
        if line.get("event").is_some() {
            return line;
        }
    }
}

/// The match-and-apply loop over the socket: `status` tells the setup it last saw, and
/// every settled setup change sends one `setup_changed`, before the daemon's own apply.
#[test]
fn status_and_setup_changed_follow_the_setup_the_loop_sees() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

    use crabrandr_core::model::{Connection, ConnectorName, Output, OutputConfig};

    use crate::testutil::{display_config, edid, laptop_only, mode};

    let runtime = TempDir::new();
    let dir = TempDir::new();
    let display = laptop_only();
    let mut config = display_config(dir.path(), &display);
    // The display is out of reach until the client listens, so it misses nothing.
    let reachable = Arc::new(AtomicBool::new(false));
    let (open, backend) = (reachable.clone(), display.clone());
    config.connect = Box::new(move || {
        anyhow::ensure!(open.load(SeqCst), "not yet");
        Ok(Box::new(backend.backend()))
    });
    let matching = MatchConfig {
        debounce: Duration::from_millis(20),
        lid: None,
        chooser: None,
    };
    let daemon = TestDaemon::start_matching(&runtime.socket(), config, matching).unwrap();
    let mut raw = Raw::connect(&runtime.socket());
    raw.hello();
    assert!(raw.ask(json!({"id": 2, "method": "subscribe"}))["result"].is_object());
    let status = raw.ask(json!({"id": 3, "method": "status"}));
    assert_eq!(status["result"]["setup"], Value::Null, "{status}");

    reachable.store(true, SeqCst);
    let event = next_event(&mut raw);
    assert_eq!(event["event"], "setup_changed", "{event}");
    let first = event["setup"].clone();
    assert_eq!(first["connectors"], json!(["DP-1", "eDP-1"]));
    assert_eq!(first["profile"], Value::Null);
    let status = raw.ask(json!({"id": 4, "method": "status"}));
    assert_eq!(status["result"]["setup"], first);

    display.connect(Output {
        connector: ConnectorName::new("DP-2"),
        connection: Connection::Connected,
        modes: vec![mode(1920, 1080)],
        preferred_mode: Some(mode(1920, 1080)),
        current: OutputConfig::Disabled,
        edid: Some(edid(2)),
    });
    let event = next_event(&mut raw);
    assert_eq!(event["event"], "setup_changed", "{event}");
    let second = event["setup"].clone();
    assert_ne!(second["fingerprint"], first["fingerprint"]);
    assert_eq!(second["connectors"], json!(["DP-1", "DP-2", "eDP-1"]));
    let status = raw.ask(json!({"id": 5, "method": "status"}));
    assert_eq!(status["result"]["setup"], second);
    // No profile for either setup: nothing applied, nothing more said.
    assert!(display.applied().is_empty());
    daemon.stop();
}

// --- Shutdown with an apply under way (R-DMN-8) ---------------------------------------------

/// A backend whose first apply says it has started and then waits to be released, as a
/// slow or hanging X server would hold it.
struct Gated {
    inner: Box<dyn DisplayBackend>,
    gate: Arc<Mutex<Option<Gate>>>,
}

struct Gate {
    entered: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
}

impl Gate {
    fn pass(self) {
        self.entered.send(()).unwrap();
        // Ends when released, or when the test is over and the sender is gone.
        let _ = self.release.recv();
    }
}

impl DisplayBackend for Gated {
    fn query(&self) -> Result<Vec<Output>, BackendError> {
        self.inner.query()
    }

    fn apply(&mut self, layout: &ResolvedLayout) -> Result<(), ApplyError> {
        let gate = self.gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.pass();
        }
        self.inner.apply(layout)
    }

    fn subscribe(&self) -> Result<EventReceiver, BackendError> {
        self.inner.subscribe()
    }
}

/// A gate, the news that it was reached, and the way to open it.
fn gate() -> (Gate, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered, reached) = mpsc::channel();
    let (open, release) = mpsc::channel();
    (Gate { entered, release }, reached, open)
}

/// The display config of a daemon whose first apply waits at `gate`.
fn gated_config(dir: &TempDir, display: &FakeDisplay, gate: Gate) -> DisplayConfig {
    gated_config_armed_by(dir, display, Arc::new(Mutex::new(Some(gate))))
}

/// The display config of a daemon whose next apply waits at the gate in `gate`, if one is
/// there by then.
fn gated_config_armed_by(
    dir: &TempDir,
    display: &FakeDisplay,
    gate: Arc<Mutex<Option<Gate>>>,
) -> DisplayConfig {
    let mut config = display_config(dir.path(), display);
    let display = display.clone();
    config.connect = Box::new(move || {
        Ok(Box::new(Gated {
            inner: Box::new(display.backend()),
            gate: gate.clone(),
        }) as Box<dyn DisplayBackend>)
    });
    config
}

fn apply_request(id: u64) -> Value {
    json!({"id": id, "method": "apply",
        "params": {"target": {"kind": "layout", "layout": extended()}}})
}

fn journal(dir: &TempDir) -> std::path::PathBuf {
    dir.path().join("state").join(JOURNAL_FILE)
}

/// Neither a second daemon nor a CLI apply gets past the daemon on `socket`.
fn assert_still_locked(socket: &Path) {
    assert!(matches!(
        TestDaemon::start(socket),
        Err(StartError::AlreadyRunning(_))
    ));
    // A route to `Direct` is what would let a CLI apply run recovery.
    let routed = route_with_timeout(Some(socket), Duration::from_millis(100));
    assert!(routed.is_err(), "a CLI apply would run beside the daemon's");
}

#[test]
fn a_stopping_daemon_keeps_its_lock_until_the_running_apply_has_ended() {
    let tmp = TempDir::new();
    let display = laptop_only();
    let (gate, reached, open) = gate();
    let config = gated_config(&tmp, &display, gate);
    let mut daemon = TestDaemon::start_with_display(&tmp.socket(), config).unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    raw.send_line(&apply_request(2).to_string());
    reached.recv_timeout(HANG_GUARD).expect("no apply started");

    daemon.begin_stop();
    // The daemon drops its connections once it is shutting down.
    assert!(raw.recv_raw().is_none());
    assert_still_locked(&tmp.socket());
    assert!(!daemon.stopped(), "stopped with the apply under way");
    assert!(journal(&tmp).exists(), "the apply has no record");

    open.send(()).unwrap();
    daemon.stop();
    // The apply ran to its end before the daemon let go.
    assert_eq!(display.applied(), [extended_resolved()]);
    assert!(!journal(&tmp).exists());
    assert!(!tmp.socket().exists());
    TestDaemon::start(&tmp.socket()).unwrap().stop();
}

#[test]
fn a_stopping_daemon_closes_a_subscriber_while_the_apply_is_still_running() {
    let tmp = TempDir::new();
    let display = laptop_only();
    let (gate, reached, open) = gate();
    let config = gated_config(&tmp, &display, gate);
    let mut daemon = TestDaemon::start_with_display(&tmp.socket(), config).unwrap();
    let mut subscriber = Raw::connect(&tmp.socket());
    subscriber.hello();
    call(&mut subscriber, 2, "subscribe");
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    raw.send_line(&apply_request(2).to_string());
    reached.recv_timeout(HANG_GUARD).expect("no apply started");

    daemon.begin_stop();
    // The end of the stream, with no event before it, and none can follow it.
    assert_eq!(subscriber.recv_raw(), None);
    assert_eq!(daemon.events.subscribers(), 0);
    assert!(!daemon.stopped(), "stopped with the apply under way");

    open.send(()).unwrap();
    daemon.stop();
}

#[test]
fn a_second_signal_abandons_the_apply_without_waiting() {
    let tmp = TempDir::new();
    let display = laptop_only();
    let (gate, reached, _open) = gate();
    let config = gated_config(&tmp, &display, gate);
    // A wait longer than the hang guard: only the second signal can end it in time.
    let mut daemon =
        TestDaemon::start_with_shutdown_wait(&tmp.socket(), config, HANG_GUARD * 10).unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    raw.send_line(&apply_request(2).to_string());
    reached.recv_timeout(HANG_GUARD).expect("no apply started");

    daemon.begin_stop();
    assert!(raw.recv_raw().is_none());
    assert!(!daemon.stopped(), "stopped with the apply under way");
    daemon.abandon.notify_one();
    daemon.stop();
    assert!(display.applied().is_empty());
    assert!(journal(&tmp).exists(), "the abandoned apply has no record");
    assert!(matches!(
        TestDaemon::start(&tmp.socket()),
        Err(StartError::AlreadyRunning(_))
    ));
}

#[test]
fn a_hanging_apply_is_abandoned_and_leaves_its_record_and_the_lock() {
    let tmp = TempDir::new();
    let display = laptop_only();
    let (gate, reached, _open) = gate();
    let config = gated_config(&tmp, &display, gate);
    let daemon =
        TestDaemon::start_with_shutdown_wait(&tmp.socket(), config, Duration::from_millis(100))
            .unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    raw.send_line(&apply_request(2).to_string());
    reached.recv_timeout(HANG_GUARD).expect("no apply started");

    // Returns although the apply is never released.
    daemon.stop();
    assert!(display.applied().is_empty());
    assert!(journal(&tmp).exists(), "the abandoned apply has no record");
    // The lock stays until the process ends, which here is the test's: the apply's thread
    // still runs and may still write.
    assert!(tmp.socket().exists());
    assert!(matches!(
        TestDaemon::start(&tmp.socket()),
        Err(StartError::AlreadyRunning(_))
    ));
}

#[test]
fn a_shutdown_during_the_first_connection_is_bounded_too() {
    let tmp = TempDir::new();
    let display = laptop_only();
    let (gate, reached, _open) = gate();
    let mut config = display_config(tmp.path(), &display);
    let mut gate = Some(gate);
    let mut connect = config.connect;
    config.connect = Box::new(move || {
        if let Some(gate) = gate.take() {
            gate.pass();
        }
        connect()
    });
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let (done, finished) = mpsc::channel();
    let socket = tmp.socket();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let held = runtime.block_on(async {
            let mut server = Server::bind(&socket).unwrap();
            server.set_shutdown_wait(Duration::from_millis(100));
            let shutdown = async {
                let _ = stopped.await;
            };
            run_server(server, Some(config), None, shutdown, |_| {
                panic!("served although it was told to stop")
            })
            .await
            .unwrap()
        });
        held.shut_down(runtime);
        done.send(()).unwrap();
    });
    reached.recv_timeout(HANG_GUARD).expect("never connected");
    stop.send(()).unwrap();
    finished
        .recv_timeout(HANG_GUARD)
        .expect("the daemon waits for a connection that hangs");
    assert!(matches!(
        TestDaemon::start(&tmp.socket()),
        Err(StartError::AlreadyRunning(_))
    ));
}

/// What the daemon logs, as text.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

/// A shutdown wait that runs out during the revert of a trial ends the daemon with no
/// second signal, says that the revert was abandoned, and leaves the record.
#[test]
fn a_revert_that_outlasts_the_shutdown_wait_is_abandoned_and_logged_as_such() {
    let tmp = TempDir::new();
    let display = laptop_only();
    let slot = Arc::new(Mutex::new(None));
    let config = gated_config_armed_by(&tmp, &display, slot.clone());
    let log = Log::default();
    let (ready, listening) = mpsc::channel();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let (done, finished) = mpsc::channel();
    let socket = tmp.socket();
    let writer = log.clone();
    std::thread::spawn(move || {
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let _guard = capture_log(subscriber);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let held = runtime.block_on(async {
            let mut server = Server::bind(&socket).unwrap();
            // Far less than the revert takes: nothing but this bound ends it.
            server.set_shutdown_wait(Duration::from_millis(300));
            let shutdown = async {
                let _ = stopped.await;
            };
            run_server(server, Some(config), None, shutdown, |_| {
                ready.send(()).unwrap();
            })
            .await
            .unwrap()
        });
        held.shut_down(runtime);
        done.send(()).unwrap();
    });
    listening.recv_timeout(HANG_GUARD).expect("not listening");
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    start_trial(&mut raw);
    let (gate, reached, _open) = gate();
    *slot.lock().unwrap() = Some(gate);

    stop.send(()).unwrap();
    reached.recv_timeout(HANG_GUARD).expect("no revert started");
    finished
        .recv_timeout(HANG_GUARD)
        .expect("the daemon waits for a revert that hangs");
    assert_eq!(display.applied(), [extended_resolved()]);
    assert!(journal(&tmp).exists(), "the trial has no record");
    let text = log.text();
    assert!(
        text.contains("the revert of the trial has not finished"),
        "{text}"
    );
    assert!(!text.contains("an apply has not finished"), "{text}");
}

/// Starts a trial of the extended layout on the daemon `raw` is connected to.
fn start_trial(raw: &mut Raw) {
    raw.send_line(
        &json!({"id": 2, "method": "trial_apply",
            "params": {"target": {"kind": "layout", "layout": extended()}, "timeout_secs": 180}})
        .to_string(),
    );
    let answer = raw.recv_raw().expect("no answer to the trial");
    assert!(answer.contains("timeout_secs"), "{answer}");
}

#[test]
fn a_stopping_daemon_takes_the_running_trial_back_before_it_lets_go() {
    let tmp = TempDir::new();
    let display = laptop_only();
    let slot = Arc::new(Mutex::new(None));
    let config = gated_config_armed_by(&tmp, &display, slot.clone());
    let mut daemon = TestDaemon::start_with_display(&tmp.socket(), config).unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    start_trial(&mut raw);
    assert_eq!(display.applied(), [extended_resolved()]);
    let (gate, reached, open) = gate();
    *slot.lock().unwrap() = Some(gate);

    daemon.begin_stop();
    reached.recv_timeout(HANG_GUARD).expect("no revert started");
    assert_still_locked(&tmp.socket());
    assert!(!daemon.stopped(), "stopped with the revert under way");

    open.send(()).unwrap();
    daemon.stop();
    assert_eq!(display.applied(), [extended_resolved(), laptop_resolved()]);
    assert!(!journal(&tmp).exists());
    assert!(!tmp.socket().exists());
}

#[test]
fn a_second_signal_abandons_the_revert_of_a_trial_and_leaves_its_record() {
    let tmp = TempDir::new();
    let display = laptop_only();
    let slot = Arc::new(Mutex::new(None));
    let config = gated_config_armed_by(&tmp, &display, slot.clone());
    // A wait longer than the hang guard: only the second signal can end it in time.
    let mut daemon =
        TestDaemon::start_with_shutdown_wait(&tmp.socket(), config, HANG_GUARD * 10).unwrap();
    let mut raw = Raw::connect(&tmp.socket());
    raw.hello();
    start_trial(&mut raw);
    let (gate, reached, _open) = gate();
    *slot.lock().unwrap() = Some(gate);

    daemon.begin_stop();
    reached.recv_timeout(HANG_GUARD).expect("no revert started");
    daemon.abandon.notify_one();
    daemon.stop();
    assert_eq!(display.applied(), [extended_resolved()]);
    assert!(journal(&tmp).exists(), "the trial has no record");
    assert!(matches!(
        TestDaemon::start(&tmp.socket()),
        Err(StartError::AlreadyRunning(_))
    ));
}

/// A daemon started on a display while the test holds the apply lock, as an editor does for
/// its trial without the daemon.
struct HeldUp {
    lock: fs::File,
    stop: tokio::sync::oneshot::Sender<()>,
    finished: mpsc::Receiver<()>,
}

impl HeldUp {
    fn start(tmp: &TempDir) -> Self {
        let lock = apply_lock::try_take(&tmp.path().join("state"))
            .unwrap()
            .unwrap();
        let config = display_config(tmp.path(), &laptop_only());
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let (bound, listening) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        let socket = tmp.socket();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let held = runtime.block_on(async {
                let server = Server::bind(&socket).unwrap();
                bound.send(()).unwrap();
                let shutdown = async {
                    let _ = stopped.await;
                };
                run_server(server, Some(config), None, shutdown, |_| {})
                    .await
                    .unwrap()
            });
            held.shut_down(runtime);
            done.send(()).unwrap();
        });
        listening.recv_timeout(HANG_GUARD).expect("not listening");
        Self {
            lock,
            stop,
            finished,
        }
    }

    fn stop(self) {
        self.stop.send(()).unwrap();
        self.finished
            .recv_timeout(HANG_GUARD)
            .expect("the daemon does not stop");
    }
}

#[test]
fn a_client_asking_while_the_daemon_waits_for_the_lock_is_told_why() {
    let tmp = TempDir::new();
    let daemon = HeldUp::start(&tmp);
    let mut raw = Raw::connect(&tmp.socket());
    let answer = raw.ask(json!({"id": 1, "method": "hello",
        "params": {"min_version": 1, "max_version": 1}}));
    assert_eq!(error_code(&answer), "invalid_state", "{answer}");
    let message = answer["error"]["message"].as_str().unwrap();
    assert!(message.contains("trial without the daemon"), "{message}");
    // What a client that knows nothing of this says of it, as the CLI does.
    let refused = route_with_timeout(Some(&tmp.socket()), HANG_GUARD)
        .map(|_| ())
        .unwrap_err();
    assert!(format!("{refused:#}").contains(message), "{refused:#}");

    // The editor is gone: the same connection is served.
    drop(daemon.lock);
    let deadline = std::time::Instant::now() + HANG_GUARD;
    loop {
        let answer = raw.ask(json!({"id": 2, "method": "hello",
            "params": {"min_version": 1, "max_version": 1}}));
        if answer.get("result").is_some() {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{answer}");
        std::thread::sleep(Duration::from_millis(20));
    }
    daemon.stop.send(()).unwrap();
    daemon
        .finished
        .recv_timeout(HANG_GUARD)
        .expect("the daemon does not stop");
}

#[test]
fn a_short_wait_for_the_lock_refuses_nobody() {
    let tmp = TempDir::new();
    let daemon = HeldUp::start(&tmp);
    let mut raw = Raw::connect(&tmp.socket());
    raw.send_line(
        &json!({"id": 1, "method": "hello", "params": {"min_version": 1, "max_version": 1}})
            .to_string(),
    );
    // Longer than a unit test's own wait in `try_lock` (1 s), so that the daemon has
    // begun to wait, and short of the grace after that.
    std::thread::sleep(Duration::from_millis(1500));
    drop(daemon.lock);
    let answer = raw.recv_raw().expect("no answer");
    assert!(answer.contains("result"), "{answer}");
    daemon.stop.send(()).unwrap();
    daemon
        .finished
        .recv_timeout(HANG_GUARD)
        .expect("the daemon does not stop");
}

#[test]
fn a_daemon_held_up_stops_and_closes_its_clients() {
    let tmp = TempDir::new();
    let daemon = HeldUp::start(&tmp);
    let mut raw = Raw::connect(&tmp.socket());
    let answer = raw.ask(json!({"id": 1, "method": "status", "params": {}}));
    assert_eq!(error_code(&answer), "invalid_state", "{answer}");
    daemon.stop();
    assert!(raw.recv_raw().is_none());
}
