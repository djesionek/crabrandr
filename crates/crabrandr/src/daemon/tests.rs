use std::{
    fs,
    io::{BufRead, BufReader, ErrorKind, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::Path,
};

use serde_json::{Value, json};

use crate::{
    client::{Client, daemon_state},
    protocol::{ErrorCode, MAX_LINE_BYTES, PROTOCOL_VERSION},
    testutil::{HANG_GUARD, TempDir, TestDaemon},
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

    fn ask(&mut self, request: Value) -> Value {
        self.send_line(&request.to_string());
        self.recv().expect("the daemon closed the connection")
    }

    fn hello(&mut self) -> Value {
        self.ask(json!({"id": 1, "method": "hello", "params": {"version": PROTOCOL_VERSION}}))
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
    let answer = raw.ask(json!({"id": 1, "method": "hello", "params": {"version": 999}}));
    assert_eq!(error_code(&answer), "unsupported_version");
    // The refusal does not count as a greeting.
    let answer = raw.ask(json!({"id": 2, "method": "status"}));
    assert_eq!(error_code(&answer), "hello_required");
    daemon.stop();
}

#[test]
fn methods_the_skeleton_lacks_answer_not_implemented() {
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
        ("pause", json!({})),
        ("resume", json!({})),
        ("subscribe", json!({})),
    ] {
        let answer = raw.ask(json!({"id": 9, "method": method, "params": params}));
        assert_eq!(answer["id"], 9, "{method}");
        assert_eq!(error_code(&answer), "not_implemented", "{method}");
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
fn a_missing_directory_is_an_io_error() {
    let tmp = TempDir::new();
    let socket = tmp.path().join("missing").join("crabrandr.sock");
    assert!(matches!(
        TestDaemon::start(&socket),
        Err(StartError::Io { .. })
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
