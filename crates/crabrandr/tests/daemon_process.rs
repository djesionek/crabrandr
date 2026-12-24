//! `crabrandr daemon` as a real process: logging, signals, the socket's life cycle.
//! No display, no i3, no network. Waits are readiness signals (a log line) and process
//! exits; the timeouts are hang guards only.

use std::{
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc::{self, Receiver},
    },
    thread,
    time::Duration,
};

const HANG_GUARD: Duration = Duration::from_secs(60);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "crabrandr-process-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // The daemon refuses a runtime directory that others can enter.
        std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Keeps a daemon under test away from the display and the user's files: it connects to
/// the display at start and would take back an apply it finds recorded there. Its home and
/// XDG directories are `home`, in the test's own directory.
fn isolate<'a>(command: &'a mut Command, home: &Path) -> &'a mut Command {
    command
        .env_remove("DISPLAY")
        .env_remove("I3SOCK")
        // No daemon under test reaches the machine's logind or notification service.
        .env(
            "DBUS_SYSTEM_BUS_ADDRESS",
            format!("unix:path={}", home.join("no-bus").display()),
        )
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}", home.join("no-bus").display()),
        )
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("XDG_STATE_HOME", home)
}

/// The home of the daemons a test in `tmp` starts.
fn home_in(tmp: &Path) -> PathBuf {
    tmp.join("home")
}

fn daemon_command(home: &Path, runtime_dir: Option<&Path>) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_crabrandr"));
    isolate(&mut command, home)
        .arg("daemon")
        .env_remove("XDG_RUNTIME_DIR")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(dir) = runtime_dir {
        command.env("XDG_RUNTIME_DIR", dir);
    }
    command
}

/// A running daemon process, killed on drop if a test failed before it stopped it.
struct Process {
    child: Child,
    lines: Receiver<String>,
}

impl Process {
    fn spawn(runtime_dir: &Path) -> Self {
        Self::start(daemon_command(&home_in(runtime_dir), Some(runtime_dir)))
    }

    fn start(mut command: Command) -> Self {
        let mut child = command.spawn().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self { child, lines }
    }

    /// Blocks until a stderr line contains `needle`, and returns that line.
    fn wait_for_log(&self, needle: &str) -> String {
        let mut seen = Vec::new();
        loop {
            match self.lines.recv_timeout(HANG_GUARD) {
                Ok(line) if line.contains(needle) => return line,
                Ok(line) => seen.push(line),
                Err(error) => panic!("no log line with `{needle}` ({error}); stderr: {seen:?}"),
            }
        }
    }

    fn terminate(&self) {
        self.signal("-TERM");
    }

    fn signal(&self, signal: &str) {
        let status = Command::new("kill")
            .args([signal, &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success(), "kill failed");
    }

    /// Waits for the exit; the hang guard kills the process and fails the test.
    fn wait(mut self) -> std::process::ExitStatus {
        let (tx, rx) = mpsc::channel();
        let pid = self.child.id();
        thread::spawn(move || {
            if rx.recv_timeout(HANG_GUARD).is_err() {
                let _ = Command::new("kill")
                    .args(["-KILL", &pid.to_string()])
                    .status();
            }
        });
        let status = self.child.wait().unwrap();
        let _ = tx.send(());
        assert!(
            status.code().is_some(),
            "the daemon was killed by a signal: {status}"
        );
        status
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn serves_until_sigterm_then_removes_its_socket() {
    let tmp = TempDir::new();
    let socket = tmp.0.join("crabrandr.sock");
    let daemon = Process::spawn(&tmp.0);
    daemon.wait_for_log("listening");
    assert!(socket.exists());
    assert_eq!(
        std::fs::metadata(&socket)
            .unwrap()
            .permissions()
            .mode_bits()
            & 0o777,
        0o600
    );

    daemon.terminate();
    let status = daemon.wait();
    assert!(status.success(), "{status}");
    assert!(!socket.exists(), "the socket outlived the daemon");
}

#[test]
fn without_a_display_it_says_why_once() {
    let tmp = TempDir::new();
    let daemon = Process::spawn(&tmp.0);
    let line = daemon.wait_for_log("no display");
    // The reason comes after the last ": ", and only there.
    let reason = line.rsplit(": ").next().unwrap();
    assert!(
        line.contains("cannot reach the display: cannot connect to the X server: ")
            && line.matches(reason).count() == 1,
        "{line}"
    );
    daemon.terminate();
    assert!(daemon.wait().success());
}

trait ModeBits {
    fn mode_bits(&self) -> u32;
}

impl ModeBits for std::fs::Permissions {
    fn mode_bits(&self) -> u32 {
        std::os::unix::fs::PermissionsExt::mode(self)
    }
}

#[test]
fn a_second_daemon_exits_with_an_error_and_leaves_the_first_alone() {
    let tmp = TempDir::new();
    let socket = tmp.0.join("crabrandr.sock");
    let first = Process::spawn(&tmp.0);
    first.wait_for_log("listening");

    let mut second = daemon_command(&home_in(&tmp.0), Some(&tmp.0))
        .spawn()
        .unwrap();
    let mut stderr = String::new();
    second
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    let status = second.wait().unwrap();
    assert_eq!(
        status.code(),
        Some(crabrandr::daemon::EXIT_ALREADY_RUNNING.into()),
        "{status}"
    );
    assert!(stderr.contains("already running"), "{stderr}");
    assert!(socket.exists(), "the refused daemon removed the socket");

    first.terminate();
    assert!(first.wait().success());
}

#[test]
fn a_stale_socket_is_taken_over() {
    let tmp = TempDir::new();
    let socket = tmp.0.join("crabrandr.sock");
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    let daemon = Process::spawn(&tmp.0);
    daemon.wait_for_log("listening");
    daemon.terminate();
    assert!(daemon.wait().success());
    assert!(!socket.exists());
}

#[test]
fn without_a_runtime_directory_it_says_so() {
    let tmp = TempDir::new();
    let mut daemon = daemon_command(&home_in(&tmp.0), None).spawn().unwrap();
    let mut stderr = String::new();
    daemon
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    let status = daemon.wait().unwrap();
    assert_eq!(status.code(), Some(1), "{status}");
    assert!(stderr.contains("XDG_RUNTIME_DIR"), "{stderr}");
}

#[test]
fn a_broken_config_file_stops_the_daemon_with_its_own_status() {
    let tmp = TempDir::new();
    let config_home = tmp.0.join("config");
    std::fs::create_dir_all(config_home.join("crabrandr")).unwrap();
    std::fs::write(
        config_home.join("crabrandr").join("config.toml"),
        "auto_save = \"maybe\"\n",
    )
    .unwrap();
    let mut daemon = daemon_command(&home_in(&tmp.0), Some(&tmp.0))
        .env("XDG_CONFIG_HOME", &config_home)
        .spawn()
        .unwrap();
    let mut stderr = String::new();
    daemon
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    let status = daemon.wait().unwrap();
    assert_eq!(
        status.code(),
        Some(crabrandr::daemon::EXIT_BAD_CONFIG.into()),
        "{status}"
    );
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(
        stderr.starts_with("crabrandr: cannot load ")
            && stderr.contains("config.toml")
            && stderr.contains("auto_save"),
        "{stderr}"
    );
    assert!(
        !tmp.0.join("crabrandr.sock").exists(),
        "it took the socket first"
    );
}

/// With very few file descriptors the daemon runs out of them while accepting. It must log
/// that, keep running, and serve again once clients leave.
#[test]
fn running_out_of_file_descriptors_does_not_stop_the_daemon() {
    use std::{io::Write, os::unix::net::UnixStream};
    let tmp = TempDir::new();
    let socket = tmp.0.join("crabrandr.sock");
    let mut child = isolate(&mut Command::new("sh"), &home_in(&tmp.0))
        .arg("-c")
        .arg(format!(
            "ulimit -n 32 && exec {} daemon",
            env!("CARGO_BIN_EXE_crabrandr")
        ))
        .env("XDG_RUNTIME_DIR", &tmp.0)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let (tx, lines) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let daemon = Process { child, lines };
    daemon.wait_for_log("listening");

    // More idle clients than the daemon has descriptors for.
    let clients: Vec<UnixStream> = (0..80)
        .map(|_| UnixStream::connect(&socket).unwrap())
        .collect();
    daemon.wait_for_log("accept failed");
    drop(clients);

    // Once the clients are gone it serves a new one.
    let mut client = UnixStream::connect(&socket).unwrap();
    client.set_read_timeout(Some(HANG_GUARD)).unwrap();
    writeln!(
        client,
        r#"{{"id": 1, "method": "hello", "params": {{"min_version": 1, "max_version": 1}}}}"#
    )
    .unwrap();
    let mut answer = String::new();
    BufReader::new(client)
        .read_line(&mut answer)
        .expect("no answer within the hang guard");
    assert!(answer.contains(r#""result""#), "{answer}");

    daemon.terminate();
    assert!(daemon.wait().success());
}

#[test]
fn a_stop_while_the_daemon_waits_for_the_apply_lock_ends_that_wait() {
    let tmp = TempDir::new();
    // An editor's trial without the daemon, say.
    let state_dir = home_in(&tmp.0).join("crabrandr");
    let lock = crabrandr::apply_lock::try_take(&state_dir)
        .unwrap()
        .expect("nobody holds it");
    let daemon = Process::spawn(&tmp.0);
    daemon.wait_for_log("waiting until it is done");

    let stopped = std::time::Instant::now();
    daemon.terminate();

    // The wait is an engine call like any other: the stop waits for it, and it gives up.
    daemon.wait_for_log("waiting for the running apply");
    assert!(daemon.wait().success());
    // A daemon that does not give up waits the 30 seconds a stop may take.
    assert!(
        stopped.elapsed() < Duration::from_secs(10),
        "{:?}",
        stopped.elapsed()
    );
    drop(lock);
}

#[test]
fn a_second_signal_ends_the_wait_for_an_apply_that_hangs() {
    let tmp = TempDir::new();
    // An X server that never answers: the connection is made by the listener's backlog,
    // and the daemon's first connection and recovery hang on it.
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let display = server.local_addr().unwrap().port() - 6000;
    let mut command = daemon_command(&home_in(&tmp.0), Some(&tmp.0));
    command
        .env("DISPLAY", format!("127.0.0.1:{display}"))
        .env_remove("XAUTHORITY");
    let daemon = Process::start(command);
    daemon.wait_for_log("listening");

    daemon.terminate();
    daemon.wait_for_log("waiting for the running apply");
    let again = std::time::Instant::now();
    daemon.signal("-INT");
    daemon.wait_for_log("if it wrote one");
    assert!(daemon.wait().success());
    // Without the second signal the daemon waits 30 seconds.
    assert!(
        again.elapsed() < Duration::from_secs(20),
        "{:?}",
        again.elapsed()
    );
}

#[test]
fn a_socket_path_as_the_display_is_refused_by_name() {
    // Nothing is below /dev/null: no display can be opened for this path, even by a daemon
    // that does not refuse it (R-X11-6).
    let display = "/dev/null/no-x-server:0";
    assert!(!Path::new(display).exists());
    let tmp = TempDir::new();
    let mut command = daemon_command(&home_in(&tmp.0), Some(&tmp.0));
    command.env("DISPLAY", display);
    let daemon = Process::start(command);
    let line = daemon.wait_for_log("cannot reach the display");
    assert!(
        line.contains(&format!("{display:?} is a socket path")),
        "{line}"
    );
}
