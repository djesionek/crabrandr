//! The daemon against a real X server and a real i3 (R-Q-4): windows on several
//! workspaces, an output change, and the restore that follows (R-WM-2, R-WM-3).
//!
//! Needs `Xvfb`, `i3` and `xrandr`, so it is ignored by default (all but the test of the
//! helper that runs commands). CI runs it in a job of its own; by hand:
//!
//! ```text
//! cargo test -p crabrandr --test xvfb_i3 -- --ignored
//! ```
//!
//! It never touches a display it did not start: it refuses to run with `DISPLAY` or
//! `WAYLAND_DISPLAY` set, asks its own Xvfb for a free display number, and gives every
//! process an empty environment with home, XDG directories, i3 socket and D-Bus addresses
//! inside a private temporary directory.
//!
//! # The simulated output change
//!
//! Xvfb has one RandR output, `screen`, and cannot hotplug. i3 takes its outputs from the
//! RandR 1.5 monitors, so `xrandr --setmonitor away … screen`, a virtual monitor that takes
//! over `screen`, makes i3 drop its output `screen`, add `away` and move every workspace
//! there, as an undock does. `xrandr --delmonitor away` brings `screen` back. The test
//! waits for i3's outputs to show each step, so it fails if i3 stops reacting.
//!
//! crabrandr reads outputs and CRTCs, not monitors: its setup and profile stay the same
//! throughout. It learns of the change from i3 alone, so nothing here covers hotplug
//! events of the display or applying a layout.
//!
//! # Two monitors
//!
//! For workspaces on two outputs ([`TwoMonitors`]) the one screen is split into two virtual
//! monitors. i3 takes them for outputs. The daemon would still see one, so it runs inside
//! the test, with the i3 backend and a fake display that has two outputs of these names.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, BufReader, Read},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        PoisonError, RwLock, RwLockReadGuard,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use crabrandr::{
    daemon::{DisplayConfig, MatchConfig, MatchLoop, Server, Wm, WmConfig, WmLoop},
    engine::{Engine, Settings, SystemClock},
    hooks::SystemRunner,
};
use crabrandr_core::{
    backend::{DisplayBackend as _, fake::FakeDisplay},
    config::Config,
    identity::identify,
    lid::{LidReading, LidState},
    model::{
        Connection, ConnectorName, Mode, MonitorId, Output, OutputConfig, OutputSettings, Position,
        RefreshRate,
    },
    wm::{WmEvent, WmIntegration, persist::SnapshotStore},
};
use crabrandr_i3::{Client, I3Wm};
use crabrandr_x11::X11Backend;
use x11rb::{
    COPY_DEPTH_FROM_PARENT,
    connection::Connection as _,
    protocol::xproto::{AtomEnum, ConnectionExt as _, CreateWindowAux, PropMode, WindowClass},
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

const HANG_GUARD: Duration = Duration::from_secs(30);
const PROFILE: &str = "desk";
/// The profile of [`TwoMonitors`] with [`LEFT`] alone.
const UNDOCKED: &str = "alone";
const DEBOUNCE: Duration = Duration::from_millis(100);

/// Workspaces with their windows' X11 ids, and which one is visible and focused.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Arrangement {
    windows: BTreeMap<u32, String>,
    /// Name, visible, focused.
    workspaces: BTreeSet<(String, bool, bool)>,
}

struct TempDir(PathBuf);

impl TempDir {
    /// A new directory only this user can enter. Its path is short: sockets go in it.
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "crabrandr-x-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A child process, killed on drop. Its log is printed when the test is failing.
struct Process {
    child: Child,
    log: PathBuf,
}

impl Process {
    fn spawn(mut command: Command, log: PathBuf) -> Self {
        let program = command.get_program().to_owned();
        let child = command
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap_or_else(|error| panic!("cannot start {program:?}: {error}"));
        Self { child, log }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if thread::panicking() {
            let log = fs::read_to_string(&self.log).unwrap_or_default();
            eprintln!("--- {} ---\n{log}", self.log.display());
        }
    }
}

/// Held for reading by every [`Session`], and for writing by a test that looks at the sockets
/// of the whole process, which the tests share.
static SOCKETS: RwLock<()> = RwLock::new(());

/// Everything the test runs. Fields drop in this order: clients before their servers, the
/// directory after them, and the lock last.
struct Session {
    daemon: Option<Process>,
    i3: Client,
    i3_process: Process,
    x: RustConnection,
    /// The windows opened in the session of i3.
    windows: Vec<u32>,
    screen: usize,
    display: String,
    xvfb: Process,
    tmp: TempDir,
    _sockets: RwLockReadGuard<'static, ()>,
}

/// A command with nothing of the caller's environment but `PATH`: home, the XDG
/// directories and the D-Bus addresses are private to `tmp`.
fn command(tmp: &Path, program: &str) -> Command {
    let mut command = Command::new(program);
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    let no_bus = format!("unix:path={}", tmp.join("no-bus").display());
    command
        .env("LC_ALL", "C.UTF-8")
        .env("HOME", tmp.join("home"))
        .env("XDG_CONFIG_HOME", tmp.join("config"))
        .env("XDG_DATA_HOME", tmp.join("data"))
        .env("XDG_STATE_HOME", tmp.join("state"))
        .env("XDG_RUNTIME_DIR", tmp.join("run"))
        .env("I3SOCK", tmp.join("i3.sock"))
        .env("DBUS_SESSION_BUS_ADDRESS", &no_bus)
        .env("DBUS_SYSTEM_BUS_ADDRESS", &no_bus)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    command
}

/// Runs `command` to the end, within [`HANG_GUARD`]; it is killed and the test fails when
/// it takes longer. Its standard error is read while it runs: a child that writes more than
/// the pipe holds would otherwise wait for a reader for ever.
fn run_to_end(mut command: Command) {
    // Not the whole command, whose `Debug` form lists the environment.
    let what = format!("{:?} {:?}", command.get_program(), command.get_args());
    let mut child = command
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("cannot run {what}: {error}"));
    let mut pipe = child.stderr.take().expect("piped");
    let reader = thread::spawn(move || {
        let mut stderr = Vec::new();
        let _ = pipe.read_to_end(&mut stderr);
        String::from_utf8_lossy(&stderr).into_owned()
    });
    let deadline = Instant::now() + HANG_GUARD;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{what} did not finish within {HANG_GUARD:?}");
        }
        thread::sleep(Duration::from_millis(20));
    };
    let stderr = reader.join().unwrap();
    assert!(status.success(), "{what}: {stderr}");
}

/// Polls `probe` until it gives `expected`.
fn wait_for<T: PartialEq + std::fmt::Debug>(
    what: &str,
    expected: &T,
    mut probe: impl FnMut() -> T,
) {
    let deadline = Instant::now() + HANG_GUARD;
    loop {
        let seen = probe();
        if seen == *expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "waited for {what}\nexpected: {expected:?}\n    seen: {seen:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// Starts Xvfb on a display number it picks among the free ones.
fn start_xvfb(tmp: &Path) -> (Process, String) {
    let mut xvfb = command(tmp, "Xvfb");
    xvfb.args(["-displayfd", "1", "-screen", "0", "1280x720x24"])
        .args(["-nolisten", "tcp"])
        .stdout(Stdio::piped());
    let mut xvfb = Process::spawn(xvfb, tmp.join("xvfb.log"));
    let stdout = xvfb.child.stdout.take().unwrap();
    let (sender, number) = mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        let read = BufReader::new(stdout).read_line(&mut line);
        let _ = sender.send(read.map(|_| line));
    });
    let number = number
        .recv_timeout(HANG_GUARD)
        .expect("Xvfb did not say its display number")
        .unwrap();
    let number: u32 = number.trim().parse().expect("Xvfb gave no display number");
    (xvfb, format!(":{number}"))
}

/// Starts i3 with the session's configuration and waits until it answers.
fn start_i3(tmp: &Path, display: &str) -> Process {
    let mut i3 = command(tmp, "i3");
    i3.arg("-c")
        .arg(tmp.join("i3.conf"))
        .env("DISPLAY", display);
    let i3 = Process::spawn(i3, tmp.join("i3.log"));
    wait_for("i3 to listen", &true, || {
        Client::connect_to(tmp.join("i3.sock")).is_ok_and(|mut client| client.get_outputs().is_ok())
    });
    i3
}

/// How often each thread of process `pid` was switched out by waiting so far, with its name.
fn voluntary_switches(pid: u32) -> BTreeMap<String, (String, u64)> {
    let mut threads = BTreeMap::new();
    for task in fs::read_dir(format!("/proc/{pid}/task")).unwrap().flatten() {
        // A thread may end meanwhile.
        let Ok(status) = fs::read_to_string(task.path().join("status")) else {
            continue;
        };
        let field = |name: &str| {
            let line = status.lines().find_map(|line| line.strip_prefix(name));
            line.unwrap().trim().to_owned()
        };
        let count = field("voluntary_ctxt_switches:").parse().unwrap();
        let id = task.file_name().into_string().unwrap();
        threads.insert(id, (field("Name:"), count));
    }
    threads
}

/// How often the threads of `pid` woke since `before`, by thread. A thread that ended is
/// not counted.
fn woken(pid: u32, before: &BTreeMap<String, (String, u64)>) -> Vec<(String, u64)> {
    voluntary_switches(pid)
        .into_iter()
        .map(|(id, (name, now))| (name, now - before.get(&id).map_or(0, |(_, then)| *then)))
        .filter(|(_, woken)| *woken > 0)
        .collect()
}

impl Session {
    fn start() -> Self {
        for name in ["DISPLAY", "WAYLAND_DISPLAY"] {
            assert!(
                std::env::var_os(name).is_none(),
                "{name} is set; this test only runs with it unset, so that it cannot reach a \
                 real display"
            );
        }
        let sockets = SOCKETS.read().unwrap_or_else(PoisonError::into_inner);
        let tmp = TempDir::new();
        for dir in ["home", "config/crabrandr", "data", "state", "run"] {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(tmp.0.join(dir))
                .unwrap();
        }
        fs::write(
            tmp.0.join("config/crabrandr/config.toml"),
            format!(
                "debounce_ms = {}\non_unknown_setup = \"nothing\"\n",
                DEBOUNCE.as_millis()
            ),
        )
        .unwrap();
        let socket = tmp.0.join("i3.sock");
        let i3_config = tmp.0.join("i3.conf");
        fs::write(
            &i3_config,
            format!(
                "# i3 config file (v4)\nfont fixed\nfocus_follows_mouse no\n\
                 ipc-socket {}\n",
                socket.display()
            ),
        )
        .unwrap();

        let (xvfb, display) = start_xvfb(&tmp.0);
        let i3 = start_i3(&tmp.0, &display);
        let (x, screen) = x11rb::connect(Some(&display)).unwrap();
        Self {
            daemon: None,
            i3: Client::connect_to(&socket).unwrap(),
            i3_process: i3,
            x,
            windows: Vec::new(),
            screen,
            display,
            xvfb,
            tmp,
            _sockets: sockets,
        }
    }

    /// Runs `program` on the session's display, as [`run_to_end`] does.
    fn run(&self, program: &str, args: &[&str]) {
        let mut command = command(&self.tmp.0, program);
        command.args(args).env("DISPLAY", &self.display);
        run_to_end(command);
    }

    fn i3_command(&mut self, command: &str) {
        for outcome in self.i3.run_command(command).unwrap() {
            assert!(outcome.success, "i3 `{command}`: {:?}", outcome.error);
        }
    }

    /// Maps a window on the focused workspace and waits until i3 manages it there.
    fn open_window(&mut self, workspace: &str) -> u32 {
        self.i3_command(&format!("workspace {workspace}"));
        let window = self.x.generate_id().unwrap();
        let root = self.x.setup().roots[self.screen].root;
        self.x
            .create_window(
                COPY_DEPTH_FROM_PARENT,
                window,
                root,
                0,
                0,
                100,
                100,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        self.x
            .change_property8(
                PropMode::REPLACE,
                window,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                b"probe\0Probe\0",
            )
            .unwrap();
        self.x.map_window(window).unwrap();
        self.x.flush().unwrap();
        wait_for(
            "a window to be managed",
            &Some(workspace.to_owned()),
            || self.arrangement().windows.remove(&window),
        );
        self.windows.push(window);
        window
    }

    /// The i3 container id of each window; empty while i3 does not answer.
    fn containers(&mut self) -> BTreeMap<u32, i64> {
        let Ok(tree) = self.i3.get_tree() else {
            return BTreeMap::new();
        };
        tree.descendants()
            .into_iter()
            .filter_map(|node| Some((node.window?, node.id)))
            .collect()
    }

    /// Runs `command`, which restarts i3 in place, and waits until i3 answers again, with
    /// every window in a new container.
    fn restart_i3(&mut self, command: &str) {
        let before = self.containers();
        // i3 may close the connection before it answers.
        let _ = self.i3.run_command(command);
        wait_for("i3 to restart", &true, || {
            let now = self.containers();
            now.keys().eq(before.keys()) && now.iter().all(|(window, id)| before[window] != *id)
        });
    }

    /// What i3 shows now.
    fn arrangement(&mut self) -> Arrangement {
        let mut arrangement = Arrangement::default();
        let tree = self.i3.get_tree().unwrap();
        for workspace in tree.descendants() {
            if workspace.kind != "workspace" {
                continue;
            }
            let name = workspace.name.clone().unwrap_or_default();
            for node in workspace.descendants() {
                if let Some(window) = node.window {
                    arrangement.windows.insert(window, name.clone());
                }
            }
        }
        arrangement.workspaces = self
            .i3
            .get_workspaces()
            .unwrap()
            .into_iter()
            .map(|w| (w.name, w.visible, w.focused))
            .collect();
        arrangement
    }

    /// What the daemon has recorded for the profile; empty while there is nothing.
    fn snapshot(&self) -> Arrangement {
        let store = SnapshotStore::new(self.tmp.0.join("state/crabrandr"));
        let Some(stored) = store.load(PROFILE).unwrap() else {
            return Arrangement::default();
        };
        Arrangement {
            windows: stored
                .snapshot
                .windows
                .into_iter()
                .map(|w| (w.id.x11.get(), w.workspace))
                .collect(),
            workspaces: stored
                .snapshot
                .workspaces
                .into_iter()
                .map(|w| (w.name, w.visible, w.focused))
                .collect(),
        }
    }

    fn active_outputs(&mut self) -> BTreeSet<String> {
        self.i3
            .get_outputs()
            .unwrap()
            .into_iter()
            .filter(|output| output.active)
            .map(|output| output.name)
            .collect()
    }

    fn wait_for_outputs(&mut self, name: &str) {
        wait_for(
            "i3 to react to the monitor change",
            &BTreeSet::from([name.to_owned()]),
            || self.active_outputs(),
        );
    }

    /// Saves the layout on screen as the setup's profile and starts the daemon on it.
    fn start_daemon(&mut self) {
        let crabrandr = env!("CARGO_BIN_EXE_crabrandr");
        self.run(crabrandr, &["save", PROFILE]);
        let mut daemon = command(&self.tmp.0, crabrandr);
        daemon
            .args(["daemon", "--log-level", "debug"])
            .env("DISPLAY", &self.display);
        self.daemon = Some(Process::spawn(daemon, self.tmp.0.join("daemon.log")));
    }
}

impl Session {
    fn daemon_id(&self) -> u32 {
        self.daemon.as_ref().unwrap().child.id()
    }

    /// Waits until the daemon's log says `needle`.
    fn wait_for_log(&self, needle: &str) {
        let log = &self.daemon.as_ref().unwrap().log;
        wait_for(needle, &true, || {
            fs::read_to_string(log).unwrap().contains(needle)
        });
    }
}

/// Needs no X server, so it runs with the other tests.
#[test]
fn a_child_that_fills_the_stderr_pipe_is_not_blocked() {
    let tmp = TempDir::new();
    let mut shell = command(&tmp.0, "sh");
    // Far more than a pipe holds, also one that was enlarged to the usual limit of 1 MiB.
    shell.args(["-c", "head -c 8388608 /dev/zero >&2"]);
    run_to_end(shell);
}

#[test]
#[ignore = "needs Xvfb, i3 and xrandr; CI runs it in its own job"]
fn an_output_change_is_followed_by_a_restore() {
    let mut session = Session::start();
    let first = session.open_window("1");
    session.open_window("1");
    session.open_window("2");
    session.open_window("3");
    let last = session.open_window("3");
    session.i3_command("workspace 2");
    let before = session.arrangement();
    assert_eq!(before.windows.len(), 5, "{before:?}");
    assert!(before.workspaces.contains(&("2".to_owned(), true, true)));

    session.start_daemon();
    wait_for("the daemon to record the arrangement", &before, || {
        session.snapshot()
    });

    session.run(
        "xrandr",
        &["--setmonitor", "away", "800/200x600/150+0+0", "screen"],
    );
    session.wait_for_outputs("away");

    // What only a restore undoes: i3 keeps these when the output comes back.
    session.i3_command(&format!("[id={first}] move container to workspace 3"));
    session.i3_command(&format!("[id={last}] move container to workspace 2"));
    session.i3_command("workspace 3");
    let away = session.arrangement();
    assert_ne!(away, before);

    // Nothing to wait for: the daemon must do nothing here. Give it time to do it wrongly.
    thread::sleep(DEBOUNCE * 10);
    assert_eq!(
        session.arrangement(),
        away,
        "moved while the output was away"
    );
    assert_eq!(
        session.snapshot(),
        before,
        "recorded while the output was away"
    );

    session.run("xrandr", &["--delmonitor", "away"]);
    session.wait_for_outputs("screen");
    wait_for("the restore", &before, || session.arrangement());
    wait_for("the snapshot after the restore", &before, || {
        session.snapshot()
    });

    // The snapshot above equals what it was before the restore, so it proves nothing by
    // itself. A move after the restore has to be recorded: the snapshot changes.
    session.i3_command(&format!("[id={first}] move container to workspace 3"));
    let moved = session.arrangement();
    assert_ne!(moved, before);
    wait_for(
        "the snapshot to record a move after the restore",
        &moved,
        || session.snapshot(),
    );
}

#[test]
#[ignore = "needs Xvfb, i3 and xrandr; CI runs it in its own job"]
fn tracking_goes_on_after_an_i3_restart() {
    let mut session = Session::start();
    let first = session.open_window("1");
    session.open_window("1");
    let second = session.open_window("2");
    session.open_window("3");
    session.i3_command("workspace 2");
    let before = session.arrangement();
    session.start_daemon();
    wait_for("the daemon to record the arrangement", &before, || {
        session.snapshot()
    });

    session.restart_i3("restart");
    thread::sleep(DEBOUNCE * 10);
    assert_eq!(session.arrangement(), before, "moved by the restart");
    assert_eq!(session.snapshot(), before, "snapshot lost by the restart");

    // Recording goes on. A window moved in the same breath as the restart, which the
    // daemon may not have recorded before it, stays where the user put it.
    session.restart_i3(&format!(
        "[id={first}] move container to workspace 3; restart"
    ));
    let moved = session.arrangement();
    assert_eq!(moved.windows[&first], "3");
    wait_for("the daemon to record after the restart", &moved, || {
        session.snapshot()
    });
    thread::sleep(DEBOUNCE * 10);
    assert_eq!(session.arrangement(), moved, "moved back after the restart");

    // A restore that is due over a restart: the containers are new, the X11 ids are not.
    session.run(
        "xrandr",
        &["--setmonitor", "away", "800/200x600/150+0+0", "screen"],
    );
    session.wait_for_outputs("away");
    session.restart_i3("restart");
    session.i3_command(&format!("[id={second}] move container to workspace 3"));
    session.run("xrandr", &["--delmonitor", "away"]);
    // i3 4.25 does not take up this removal by itself after a restart; a restart does.
    session.restart_i3("restart");
    session.wait_for_outputs("screen");
    wait_for("the restore", &moved, || session.arrangement());
    wait_for("the snapshot after the restore", &moved, || {
        session.snapshot()
    });
}

/// R-Q-1: with a display, a window manager and windows, and nothing happening, no thread of
/// the daemon wakes, and nothing is written.
#[test]
#[ignore = "needs Xvfb, i3 and xrandr; CI runs it in its own job"]
fn an_idle_daemon_sleeps() {
    const IDLE: Duration = Duration::from_secs(5);
    let mut session = Session::start();
    // There is no logind here, and the tries to reach it are waits that remain on purpose.
    let config = session.tmp.0.join("config/crabrandr/config.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("{text}lid_aware = false\n")).unwrap();
    let window = session.open_window("1");
    session.open_window("2");
    let before = session.arrangement();
    session.start_daemon();
    wait_for("the daemon to record the arrangement", &before, || {
        session.snapshot()
    });
    thread::sleep(DEBOUNCE * 10);

    let snapshot = session
        .tmp
        .0
        .join(format!("state/crabrandr/snapshots/{PROFILE}.toml"));
    let written = || fs::metadata(&snapshot).unwrap().modified().unwrap();
    let (file, threads) = (written(), voluntary_switches(session.daemon_id()));
    assert!(threads.len() >= 5, "not all threads run: {threads:?}");
    thread::sleep(IDLE);
    let woken = woken(session.daemon_id(), &threads);
    let total: u64 = woken.iter().map(|(_, times)| times).sum();
    // A look once a second is five.
    assert!(total <= 2, "the idle daemon woke {total} times: {woken:?}");
    assert_eq!(written(), file, "the snapshot was written while idle");

    // It sleeps, but it listens.
    session.i3_command(&format!("[id={window}] move container to workspace 2"));
    let moved = session.arrangement();
    wait_for("the daemon to record a move", &moved, || session.snapshot());
}

/// Its threads wait without a limit, and still learn at once that what they wait on is gone.
#[test]
#[ignore = "needs Xvfb, i3 and xrandr; CI runs it in its own job"]
fn a_lost_i3_and_a_lost_x_server_are_noticed() {
    let mut session = Session::start();
    session.open_window("1");
    let before = session.arrangement();
    session.start_daemon();
    wait_for("the daemon to record the arrangement", &before, || {
        session.snapshot()
    });

    // i3 killed, so that it announces nothing, and started anew. The daemon connects again
    // and restores; what is arranged before that is done would be moved back.
    let log = session.daemon.as_ref().unwrap().log.clone();
    let restores = || {
        let log = fs::read_to_string(&log).unwrap();
        log.matches("restore done").count()
    };
    thread::sleep(DEBOUNCE * 10);
    let done = restores();
    session.i3_process.child.kill().unwrap();
    session.i3_process.child.wait().unwrap();
    session.i3_process = start_i3(&session.tmp.0, &session.display);
    session.i3 = Client::connect_to(session.tmp.0.join("i3.sock")).unwrap();
    wait_for("the daemon to follow the new i3", &true, || {
        restores() > done
    });
    thread::sleep(DEBOUNCE * 10);
    session.i3_command("workspace 5");
    session.open_window("5");
    let after = session.arrangement();
    assert!(after.workspaces.iter().any(|(name, ..)| name == "5"));
    wait_for("the daemon to record the new i3", &after, || {
        session.snapshot()
    });

    // i3 that exits says so.
    let _ = session.i3.run_command("exit");
    session.wait_for_log("lost the window manager");

    let killed = Instant::now();
    session.xvfb.child.kill().unwrap();
    session.wait_for_log("the display's changes cannot be followed");
    assert!(
        killed.elapsed() < Duration::from_secs(2),
        "{:?}",
        killed.elapsed()
    );
}

/// The display's subscription, on a real connection: idle it sleeps, and dropping it ends its
/// thread and closes the connection at once, though no event comes.
#[test]
#[ignore = "needs Xvfb, i3 and xrandr; CI runs it in its own job"]
fn a_dropped_subscription_closes_its_x_connection_at_once() {
    const THREAD: &str = "crabrandr-x11-e";
    let _alone = SOCKETS.write().unwrap_or_else(PoisonError::into_inner);
    let tmp = TempDir::new();
    let (_xvfb, display) = start_xvfb(&tmp.0);
    // Nothing else in this process subscribes. The kernel keeps 15 characters of the name.
    let threads = || {
        let mut threads = voluntary_switches(std::process::id());
        threads.retain(|_, (name, _)| name == THREAD);
        threads
    };
    let clients = || {
        fs::read_dir("/proc/self/fd")
            .unwrap()
            .flatten()
            .filter_map(|fd| fs::read_link(fd.path()).ok())
            .filter(|link| link.to_string_lossy().starts_with("socket:"))
            .collect::<BTreeSet<_>>()
    };
    let backend = X11Backend::connect(Some(&display)).unwrap();
    let mut before = clients();
    let events = backend.subscribe().unwrap();
    let mut opened = clients();
    opened.retain(|socket| !before.contains(socket));
    assert!(!opened.is_empty(), "no connection of its own");
    wait_for("the thread", &1, || threads().len());
    thread::sleep(Duration::from_millis(200));
    let idle = threads();
    thread::sleep(Duration::from_secs(1));
    assert_eq!(threads(), idle, "it woke while idle");

    let dropped = Instant::now();
    drop(events);
    wait_for("the thread to end", &0, || threads().len());
    before = clients();
    assert!(
        opened.is_disjoint(&before),
        "the connection is still open: {opened:?}"
    );
    assert!(
        dropped.elapsed() < Duration::from_millis(500),
        "{:?}",
        dropped.elapsed()
    );
}

/// Two monitors, [`LEFT`] and [`RIGHT`]: virtual RandR monitors for i3, and a fake display with
/// outputs of the same names for the daemon, which runs inside the test.
struct TwoMonitors {
    daemon: Option<InProcess>,
    session: Session,
    display: FakeDisplay,
    /// The monitor on each output.
    monitors: BTreeMap<String, MonitorId>,
}

/// The daemon's tasks on a thread of their own, until it is dropped.
struct InProcess {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for InProcess {
    fn drop(&mut self) {
        drop(self.stop.take());
        let ended = self.thread.take().unwrap().join();
        if !thread::panicking() {
            ended.unwrap();
        }
    }
}

/// Not `left` and `right`: in i3 commands these are directions, not names.
const LEFT: &str = "one";
const RIGHT: &str = "two";
const THIRD: &str = "three";

impl TwoMonitors {
    /// `i3_config` is added to the configuration of i3.
    fn start(i3_config: &str) -> Self {
        let session = Session::start();
        let config = session.tmp.0.join("i3.conf");
        let text = fs::read_to_string(&config).unwrap();
        // As a default configuration has it, out of which i3 takes the names of the
        // workspaces it makes by itself.
        let keys: String = (1..10)
            .map(|n| format!("bindsym Mod1+{n} workspace {n}\n"))
            .collect();
        fs::write(&config, format!("{text}{keys}{i3_config}")).unwrap();
        session.run(
            "xrandr",
            &["--setmonitor", LEFT, "640/200x720/200+0+0", "screen"],
        );
        session.run(
            "xrandr",
            &["--setmonitor", RIGHT, "640/200x720/200+640+0", "none"],
        );
        let display = FakeDisplay::new([Self::output(LEFT, 0), Self::output(RIGHT, 640)]);
        let monitors = [LEFT, RIGHT].map(|name| {
            let monitor = identify(&ConnectorName::new(name), None, Some(&Self::mode()), false);
            (name.to_owned(), monitor.id)
        });
        let mut two = Self {
            daemon: None,
            session,
            display,
            monitors: monitors.into(),
        };
        two.new_i3();
        two
    }

    fn mode() -> Mode {
        Mode {
            width: 640,
            height: 720,
            refresh: RefreshRate::from_millihertz(60_000),
            interlaced: false,
        }
    }

    /// A lit output of the fake display.
    fn output(name: &str, x: i32) -> Output {
        Output {
            connector: ConnectorName::new(name),
            connection: Connection::Connected,
            modes: vec![Self::mode()],
            preferred_mode: Some(Self::mode()),
            current: OutputConfig::Enabled(OutputSettings {
                mode: Self::mode().into(),
                position: Position { x, y: 0 },
                rotation: Default::default(),
                reflection: Default::default(),
                scale: Default::default(),
                primary: x == 0,
            }),
            edid: None,
        }
    }

    /// The same with a third monitor, [`THIRD`], right of the others.
    fn start_with_three() -> Self {
        let mut three = Self::start("");
        three.session.run(
            "xrandr",
            &["--setmonitor", THIRD, "640/200x720/200+1280+0", "none"],
        );
        three.display.connect(Self::output(THIRD, 1280));
        let monitor = identify(&ConnectorName::new(THIRD), None, Some(&Self::mode()), false);
        three.monitors.insert(THIRD.to_owned(), monitor.id);
        three.new_i3();
        three
    }

    /// Takes [`RIGHT`] away, from i3 and from the display.
    fn undock(&mut self) {
        self.display.remove(&ConnectorName::new(RIGHT));
        self.session.run("xrandr", &["--delmonitor", RIGHT]);
        self.session.wait_for_outputs(LEFT);
    }

    /// Adds [`RIGHT`] again.
    fn dock(&mut self) {
        self.session.run(
            "xrandr",
            &["--setmonitor", RIGHT, "640/200x720/200+640+0", "none"],
        );
        let both = BTreeSet::from([LEFT.to_owned(), RIGHT.to_owned()]);
        wait_for("i3 to have both outputs", &both, || {
            self.session.active_outputs()
        });
        self.display.connect(Self::output(RIGHT, 640));
    }

    /// Saves what the display shows as the profile `name`.
    fn save(&self, name: &str) {
        let tmp = &self.session.tmp.0;
        let engine = Engine::new(
            tmp.join("config/crabrandr"),
            tmp.join("scratch"),
            Settings::default(),
            Box::new(SystemClock),
        );
        let outputs = self.display.backend().query().unwrap();
        let lid = Some(LidReading::Lid(LidState::Open));
        engine.save_current(&outputs, lid, Some(name)).unwrap();
    }

    /// Starts the daemon with a profile for both monitors and one for [`LEFT`] alone.
    fn start_daemon_with_both_profiles(&mut self) {
        self.save(PROFILE);
        self.display.remove(&ConnectorName::new(RIGHT));
        self.save(UNDOCKED);
        self.display.connect(Self::output(RIGHT, 640));
        self.start_daemon();
    }

    /// Ends i3, takes [`RIGHT`] away and starts a new i3 on [`LEFT`] alone.
    fn new_i3_undocked(&mut self) {
        self.end_i3();
        self.display.remove(&ConnectorName::new(RIGHT));
        self.session.run("xrandr", &["--delmonitor", RIGHT]);
        self.begin_i3();
        self.session.wait_for_outputs(LEFT);
    }

    /// Ends i3 and starts a new one, as a logout or a reboot does, and waits for both outputs.
    fn new_i3(&mut self) {
        self.end_i3();
        self.begin_i3();
        let all: BTreeSet<String> = self.monitors.keys().cloned().collect();
        wait_for("i3 to have its outputs", &all, || {
            self.session.active_outputs()
        });
    }

    fn end_i3(&mut self) {
        let _ = self.session.i3.run_command("exit");
        let _ = self.session.i3_process.child.wait();
        for window in self.session.windows.drain(..) {
            self.session.x.destroy_window(window).unwrap();
        }
        // Answered once they are gone.
        self.session.x.get_input_focus().unwrap().reply().unwrap();
    }

    fn begin_i3(&mut self) {
        self.session.i3_process = start_i3(&self.session.tmp.0, &self.session.display);
        self.session.i3 = Client::connect_to(self.session.tmp.0.join("i3.sock")).unwrap();
    }

    fn start_daemon(&mut self) {
        let tmp = self.session.tmp.0.clone();
        let (store_root, state_dir) = (tmp.join("config/crabrandr"), tmp.join("state/crabrandr"));
        let socket = tmp.join("run/crabrandr.sock");
        let i3 = tmp.join("i3.sock");
        let display = self.display.clone();
        let lid = || Some(LidReading::Lid(LidState::Open));
        if !store_root.join("profiles").exists() {
            let engine = Engine::new(
                store_root.clone(),
                tmp.join("scratch"),
                Settings::default(),
                Box::new(SystemClock),
            );
            let outputs = display.backend().query().unwrap();
            engine.save_current(&outputs, lid(), Some(PROFILE)).unwrap();
        }
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let (ready, is_ready) = mpsc::channel();
        let thread = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let mut server = Server::bind(&socket).unwrap();
                let applies = server
                    .attach_display(DisplayConfig {
                        store_root,
                        state_dir: state_dir.clone(),
                        settings: Settings::default(),
                        hooks: Config::default().hooks,
                        runner: Box::new(SystemRunner),
                        connect: Box::new(move || Ok(Box::new(display.backend()))),
                        lid: Box::new(lid),
                        notices: Default::default(),
                    })
                    .await;
                let matching = MatchConfig {
                    debounce: DEBOUNCE,
                    lid: None,
                    chooser: None,
                };
                tokio::spawn(MatchLoop::new(applies.clone(), server.events(), matching).run());
                let wm = WmConfig {
                    connect: Box::new(move || Ok(Box::new(I3Wm::connect_to(&i3)?) as Wm)),
                    state_dir,
                    session_file: Some(socket.with_extension("session")),
                    restore: Config::default().restore,
                    settle: DEBOUNCE,
                };
                tokio::spawn(WmLoop::new(applies, server.events(), wm).run());
                ready.send(()).unwrap();
                let stopped = async {
                    let _ = stopped.await;
                };
                let _held = server.serve(stopped).await.unwrap();
            });
        });
        is_ready.recv_timeout(HANG_GUARD).expect("no daemon");
        self.daemon = Some(InProcess {
            stop: Some(stop),
            thread: Some(thread),
        });
    }

    fn i3(&mut self, command: &str) {
        self.session.i3_command(command);
    }

    /// The output each workspace is on, and whether it is visible and focused.
    fn places(&mut self) -> BTreeMap<String, (String, bool, bool)> {
        let workspaces = self.session.i3.get_workspaces().unwrap();
        workspaces
            .into_iter()
            .map(|w| (w.name, (w.output, w.visible, w.focused)))
            .collect()
    }

    /// Gives the daemon time for whatever it does about the last change.
    fn settled(&mut self) -> BTreeMap<String, (String, bool, bool)> {
        thread::sleep(DEBOUNCE * 6);
        self.places()
    }

    /// The output workspace `n` is arranged on: the other way round from where i3 puts its
    /// first two.
    fn home(n: u32) -> &'static str {
        if n.is_multiple_of(2) { LEFT } else { RIGHT }
    }

    /// Opens workspace `name` with a window on `output`. It waits for the daemon after each
    /// step: both act on what has the focus.
    fn put(&mut self, name: &str, output: &str) -> u32 {
        let window = self.session.open_window(name);
        self.recorded(&[name]);
        self.i3(&format!("move workspace to output {output}"));
        let places = self.recorded(&[name]);
        assert_eq!(places[name].0, output, "{places:?}");
        window
    }

    /// Closes `windows` and waits until only the workspaces `left` are there and recorded.
    fn close(&mut self, windows: &[u32], left: &[&str]) {
        for window in windows {
            self.session.x.destroy_window(*window).unwrap();
        }
        self.session.x.flush().unwrap();
        let expected: BTreeSet<String> = left.iter().map(|name| (*name).to_owned()).collect();
        wait_for("the others to close", &expected, || {
            self.places().into_keys().collect()
        });
        self.recorded(left);
    }

    /// Opens workspaces 1 to 6 with a window each, each on its [`home`](Self::home).
    fn arrange(&mut self) -> Vec<u32> {
        (1..=6)
            .map(|n| self.put(&n.to_string(), Self::home(n)))
            .collect()
    }

    /// Waits until the daemon has recorded what i3 shows, with `names` among it, and gives
    /// that. A workspace that is to be moved is recorded only once it is in its place.
    fn recorded(&mut self, names: &[&str]) -> BTreeMap<String, (String, bool, bool)> {
        self.recorded_for(PROFILE, names)
    }

    /// [`recorded`](Self::recorded) for `profile`.
    fn recorded_for(
        &mut self,
        profile: &str,
        names: &[&str],
    ) -> BTreeMap<String, (String, bool, bool)> {
        let store = SnapshotStore::new(self.session.tmp.0.join("state/crabrandr"));
        let deadline = Instant::now() + HANG_GUARD;
        loop {
            let places = self.places();
            let stored = store.load(profile).unwrap();
            let workspaces = stored.map(|s| s.snapshot.workspaces).unwrap_or_default();
            let same = workspaces.len() == places.len()
                && workspaces.iter().all(|w| {
                    places
                        .get(&w.name)
                        .is_some_and(|(output, visible, focused)| {
                            self.monitors[output] == w.monitor
                                && (w.visible, w.focused) == (*visible, *focused)
                        })
                });
            if same && names.iter().all(|name| places.contains_key(*name)) {
                return places;
            }
            assert!(
                Instant::now() < deadline,
                "waited for {names:?}\n   in i3: {places:?}\nrecorded: {workspaces:?}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// R-WM-8, the fault of #290: in a new i3 session a workspace opened by key goes to the
/// monitor it was on, also one whose windows closed at the logout.
#[test]
#[ignore = "needs Xvfb, i3 and xrandr; CI runs it in its own job"]
fn workspaces_opened_in_a_new_session_go_to_their_monitors() {
    let mut two = TwoMonitors::start("");
    two.start_daemon();
    two.recorded(&["1"]);
    let windows = two.arrange();
    two.recorded(&["1", "2", "3", "4", "5", "6"]);
    // `5` and `6` are visible, `1` to `4` close with their windows.
    two.close(&windows[..4], &["5", "6"]);

    two.new_i3();
    // i3 made `1` and `2`. The monitors show what they showed last instead.
    let expected = BTreeMap::from([
        ("5".to_owned(), (RIGHT.to_owned(), true, false)),
        ("6".to_owned(), (LEFT.to_owned(), true, true)),
    ]);
    wait_for("the first restore", &expected, || two.places());
    assert_eq!(two.recorded(&["5", "6"]), expected);

    let mut shown = BTreeMap::from([(LEFT, "6".to_owned()), (RIGHT, "5".to_owned())]);
    for n in 1..=4 {
        let (name, home) = (n.to_string(), TwoMonitors::home(n));
        // Opened on the other monitor, which goes on showing what it did.
        let other = if home == LEFT { RIGHT } else { LEFT };
        two.i3(&format!("focus output {other}"));
        two.session.open_window(&name);
        let places = two.recorded(&[&name]);
        assert_eq!(places[&name], (home.to_owned(), true, true), "{places:?}");
        let still = &shown[other];
        assert_eq!(places[still], (other.to_owned(), true, false), "{places:?}");
        shown.insert(home, name);
    }

    // It happens once: what the user moves stays, over restarts of i3 and the daemon and
    // when it is opened again.
    two.i3("workspace 3");
    two.i3(&format!("move workspace to output {LEFT}"));
    let moved = two.recorded(&["3"]);
    assert_eq!(moved["3"].0, LEFT);
    two.session.restart_i3("restart");
    assert_eq!(two.settled(), moved, "moved by a restart of i3");
    two.daemon = None;
    two.start_daemon();
    thread::sleep(DEBOUNCE * 5);
    assert_eq!(two.settled(), moved, "moved by a restart of the daemon");
    assert!(!moved.contains_key("5"));
    two.i3(&format!("focus output {LEFT}"));
    two.i3("workspace 5");
    // After the login the daemon showed it, and nobody used it before it closed.
    assert_eq!(two.settled()["5"].0, RIGHT, "opened for the first time");
    // It closes behind `1`.
    two.i3("workspace 1");
    assert!(!two.settled().contains_key("5"));
    two.i3(&format!("focus output {LEFT}"));
    two.i3("workspace 5");
    assert_eq!(two.settled()["5"].0, LEFT, "opened a second time");
}

/// #293: after the login the daemon shows an empty `4` in the middle. It closes behind `2`. If
/// nobody has used it, it still has its placement when it is opened on the left.
#[test]
#[ignore = "needs Xvfb, i3 and xrandr; CI runs it in its own job"]
fn a_workspace_the_daemon_showed_and_nobody_used_keeps_its_placement() {
    let mut three = TwoMonitors::start_with_three();
    three.start_daemon();
    three.recorded(&["1"]);
    for (name, output) in [
        ("9", LEFT),
        ("2", RIGHT),
        ("3", RIGHT),
        ("4", RIGHT),
        ("1", THIRD),
        ("10", THIRD),
    ] {
        three.put(name, output);
    }
    let login = BTreeMap::from([
        ("9".to_owned(), (LEFT.to_owned(), true, false)),
        ("4".to_owned(), (RIGHT.to_owned(), true, false)),
        ("10".to_owned(), (THIRD.to_owned(), true, true)),
    ]);
    for (used, expected) in [(false, RIGHT), (true, LEFT)] {
        three.new_i3();
        wait_for("the first restore", &login, || three.places());
        assert_eq!(three.settled(), login);
        if used {
            three.i3("workspace 4");
        }
        for name in ["9", "2"] {
            three.session.open_window(name);
            let places = three.recorded(&[name]);
            assert_eq!(places[name].0, if name == "9" { LEFT } else { RIGHT });
        }
        assert!(!three.places().contains_key("4"));
        three.i3("workspace 9");
        three.i3("workspace 4");
        let places = three.settled();
        assert_eq!(places["4"], (expected.to_owned(), true, true), "{places:?}");
        // `10` had the focus after the login, so it was used. It closes behind `1`.
        three.i3("workspace 9");
        three.session.open_window("1");
        assert_eq!(three.recorded(&["1"])["1"].0, THIRD);
        assert!(!three.places().contains_key("10"));
        three.i3("workspace 9");
        three.i3("workspace 10");
        assert_eq!(three.settled()["10"].0, LEFT);
        // For the next login.
        three.i3(&format!("move workspace to output {THIRD}"));
        if expected == RIGHT {
            three.i3("workspace 4");
            three.i3("workspace 10");
        }
        three.recorded(&["10"]);
    }
}

/// i3 makes up a workspace for an output whose only one is moved away, and takes the first
/// free name, which may belong elsewhere. The output shows what it showed last instead.
#[test]
#[ignore = "needs Xvfb, i3 and xrandr; CI runs it in its own job"]
fn an_output_left_bare_shows_the_workspace_it_had_last() {
    let mut two = TwoMonitors::start("");
    two.start_daemon();
    two.recorded(&["1"]);
    for (name, output) in [("1", RIGHT), ("2", RIGHT), ("3", RIGHT), ("6", LEFT)] {
        two.put(name, output);
    }
    two.recorded(&["1", "2", "3", "6"]);
    two.new_i3();
    let expected = BTreeMap::from([
        ("3".to_owned(), (RIGHT.to_owned(), true, false)),
        ("6".to_owned(), (LEFT.to_owned(), true, true)),
    ]);
    // `1` belongs on the other monitor, so the first one is bare for a moment.
    wait_for("the first restore", &expected, || two.places());
    assert_eq!(two.settled(), expected);
}

/// An assignment in the configuration of i3 wins over the remembered monitor, for a workspace
/// i3 makes at the start and for one that is opened later.
#[test]
#[ignore = "needs Xvfb, i3 and xrandr; CI runs it in its own job"]
fn an_i3_assignment_wins_in_a_new_session() {
    let mut two = TwoMonitors::start(&format!(
        "set $five 5\nworkspace 1 output {LEFT}\nworkspace $five output {LEFT}\n"
    ));
    two.start_daemon();
    two.recorded(&["1"]);
    two.arrange();
    two.recorded(&["1", "2", "3", "4", "5", "6"]);
    // The daemon starts after the first window, as at a login: an empty workspace i3 would
    // close and make again where it is assigned.
    two.daemon = None;
    two.new_i3();
    two.session.open_window("1");
    two.start_daemon();
    thread::sleep(DEBOUNCE * 10);
    assert_eq!(two.recorded(&["1"])["1"].0, LEFT);
    two.i3(&format!("focus output {RIGHT}"));
    two.session.open_window("5");
    let places = two.recorded(&["5"]);
    assert_eq!(places["5"], (LEFT.to_owned(), true, true), "{places:?}");
    // The daemon does follow this session: `6` is not there yet, and it is placed.
    two.i3(&format!("focus output {RIGHT}"));
    assert!(!two.places().contains_key("6"));
    two.session.open_window("6");
    let places = two.recorded(&["6"]);
    assert_eq!(places["6"], (LEFT.to_owned(), true, true), "{places:?}");
}

/// A monitor goes on showing its workspace when a new one is moved away from it, also if that
/// one was empty and another one is hidden there, which i3 would show.
#[test]
#[ignore = "needs Xvfb, i3 and xrandr; CI runs it in its own job"]
fn a_monitor_shows_its_empty_workspace_again() {
    let mut two = TwoMonitors::start("");
    two.start_daemon();
    two.recorded(&["1"]);
    two.arrange();
    two.new_i3();
    let expected = BTreeMap::from([
        ("5".to_owned(), (RIGHT.to_owned(), true, false)),
        ("6".to_owned(), (LEFT.to_owned(), true, true)),
    ]);
    wait_for("the first restore", &expected, || two.places());
    two.recorded(&["5", "6"]);
    two.session.open_window("2");
    two.recorded(&["2"]);
    two.i3("workspace 4");
    let places = two.recorded(&["2", "4"]);
    assert_eq!(places["4"], (LEFT.to_owned(), true, true), "{places:?}");
    two.session.open_window("3");
    let places = two.recorded(&["2", "3", "4"]);
    assert_eq!(places["3"], (RIGHT.to_owned(), true, true), "{places:?}");
    assert_eq!(places["4"], (LEFT.to_owned(), true, false), "{places:?}");
}

/// What a monitor showed when the last session ended does not come up in place of the windows
/// that were opened there before the daemon's first look.
#[test]
#[ignore = "needs Xvfb, i3 and xrandr; CI runs it in its own job"]
fn a_monitor_goes_on_showing_what_was_opened_before_the_first_look() {
    let mut two = TwoMonitors::start("");
    two.start_daemon();
    two.recorded(&["1"]);
    let windows = two.arrange();
    for window in [windows[0], windows[2]] {
        two.session.x.destroy_window(window).unwrap();
    }
    two.session.x.flush().unwrap();
    two.i3("workspace 4");
    let places = two.recorded(&["4"]);
    assert_eq!(places["4"], (LEFT.to_owned(), true, true), "{places:?}");
    assert!(!places.contains_key("1") && !places.contains_key("3"));

    two.daemon = None;
    two.new_i3();
    two.session.open_window("1");
    two.session.open_window("3");
    // `1` is the user's, and not to be moved by the rule under test.
    two.i3("rename workspace 1 to mine");
    let places = two.places();
    assert_eq!(places["3"], (LEFT.to_owned(), true, true), "{places:?}");
    two.start_daemon();
    let places = loop {
        let places = two.recorded(&["3", "mine"]);
        if places["3"].0 == RIGHT {
            break places;
        }
    };
    assert_eq!(places["3"], (RIGHT.to_owned(), true, true), "{places:?}");
    assert_eq!(places["mine"], (LEFT.to_owned(), true, false), "{places:?}");
    assert!(!places.contains_key("4"), "{places:?}");
}

/// The workspace i3 made for the other monitor is not put over the user's windows, though it
/// belongs there.
#[test]
#[ignore = "needs Xvfb, i3 and xrandr; CI runs it in its own job"]
fn a_workspace_i3_made_does_not_cover_the_windows_of_the_user() {
    let mut two = TwoMonitors::start("");
    two.start_daemon();
    two.recorded(&["1"]);
    let windows = two.arrange();
    two.close(&windows[..4], &["5", "6"]);

    two.daemon = None;
    two.new_i3();
    two.session.open_window("4");
    two.session.open_window("3");
    let places = two.places();
    assert_eq!(places["2"], (RIGHT.to_owned(), true, false), "{places:?}");
    assert_eq!(places["3"], (LEFT.to_owned(), true, true), "{places:?}");
    two.start_daemon();
    let places = loop {
        let places = two.recorded(&["3", "4"]);
        if places["3"].0 == RIGHT {
            break places;
        }
    };
    assert_eq!(places["3"], (RIGHT.to_owned(), true, true), "{places:?}");
    assert_eq!(places["4"], (LEFT.to_owned(), true, false), "{places:?}");
}

/// i3 sends no `move` for what it does itself when an output goes or comes, but for a
/// workspace its configuration assigns to that output. The daemon takes none of it for the
/// user's (R-WM-8).
#[test]
#[ignore = "needs Xvfb, i3 and xrandr; CI runs it in its own job"]
fn moves_i3_makes_when_an_output_changes_are_not_the_users() {
    let mut two = TwoMonitors::start(&format!("workspace 7 output {RIGHT}\n"));
    two.session.open_window("7");
    two.session.open_window("8");
    two.i3(&format!("move workspace to output {RIGHT}"));
    let mut wm = I3Wm::connect_to(two.session.tmp.0.join("i3.sock")).unwrap();
    let events = wm.subscribe().unwrap();
    // Whether there was a `WorkspacesArranged` among the events up to now.
    let mut arranged = || {
        let token = wm.barrier().unwrap();
        let mut seen = false;
        loop {
            match events.recv_timeout(HANG_GUARD).unwrap().unwrap() {
                WmEvent::Barrier(at) if at == token => return seen,
                event => seen |= event == WmEvent::WorkspacesArranged,
            }
        }
    };
    let one = BTreeSet::from([LEFT.to_owned()]);
    let both = BTreeSet::from([LEFT.to_owned(), RIGHT.to_owned()]);
    two.session.run("xrandr", &["--delmonitor", RIGHT]);
    wait_for("the output to go", &one, || two.session.active_outputs());
    assert!(!arranged(), "told when the output went");
    assert_eq!(two.places()["7"].0, LEFT);
    two.session.run(
        "xrandr",
        &["--setmonitor", RIGHT, "640/200x720/200+640+0", "none"],
    );
    wait_for("the output to come", &both, || two.session.active_outputs());
    assert!(!arranged(), "told when the output came");
    assert_eq!(two.places()["7"].0, RIGHT, "not moved by i3");
    two.i3("workspace 8");
    two.i3(&format!("move workspace to output {RIGHT}"));
    assert!(arranged(), "a move by the user is not told");

    // Once the configuration does not assign it any more, a move of `7` is the user's too.
    let config = two.session.tmp.0.join("i3.conf");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(&config, text.replace("workspace 7 output", "# ")).unwrap();
    two.i3("reload");
    two.i3("workspace 7");
    two.i3(&format!("move workspace to output {LEFT}"));
    assert!(arranged(), "the old configuration counts after a reload");
}

/// #293: a session that starts undocked, with workspaces opened there. The first dock puts
/// each on its docked monitor, also one that the docked snapshot no longer lists; a later one
/// is the ordinary restore.
#[test]
#[ignore = "needs Xvfb, i3 and xrandr; CI runs it in its own job"]
fn the_first_dock_of_a_session_puts_workspaces_opened_undocked_on_their_monitors() {
    let mut two = TwoMonitors::start("");
    two.start_daemon_with_both_profiles();
    two.recorded(&["1"]);
    let windows = two.arrange();
    // The snapshot lists `5` and `6` at the logout and remembers the others.
    two.close(&windows[..4], &["5", "6"]);

    two.new_i3_undocked();
    for n in 1..=6 {
        two.session.open_window(&n.to_string());
    }
    let all = ["1", "2", "3", "4", "5", "6"];
    let places = two.recorded_for(UNDOCKED, &all);
    assert!(places.values().all(|(output, ..)| output == LEFT));

    two.dock();
    let on = |places: &BTreeMap<String, (String, bool, bool)>| -> BTreeMap<String, String> {
        let places = places.iter();
        places
            .map(|(n, (output, ..))| (n.clone(), output.clone()))
            .collect()
    };
    let homes: BTreeMap<String, String> = (1..=6)
        .map(|n| (n.to_string(), TwoMonitors::home(n).to_owned()))
        .collect();
    thread::sleep(DEBOUNCE * 10);
    assert_eq!(on(&two.recorded(&all)), homes, "the first dock");

    // By hand, while docked: that is where it is from now on.
    two.i3("workspace 3");
    two.i3(&format!("move workspace to output {LEFT}"));
    let docked = two.recorded(&all);
    assert_eq!(docked["3"].0, LEFT);
    for _ in 0..2 {
        two.undock();
        let places = two.recorded_for(UNDOCKED, &all);
        assert!(places.values().all(|(output, ..)| output == LEFT));
        two.dock();
        wait_for("the restore", &docked, || two.places());
        assert_eq!(two.settled(), docked, "a later dock");
    }
    two.daemon = None;
    two.start_daemon();
    thread::sleep(DEBOUNCE * 5);
    assert_eq!(two.settled(), docked, "moved by a restart of the daemon");
}

/// How a session of i3 ends.
#[derive(Debug, Clone, Copy)]
enum End {
    Exit,
    Terminate,
    /// The windows close one after another first.
    CloseThenExit,
}

/// #293, on three monitors: after a new login with nothing opened each shows the workspace it
/// showed last, and the last one focused has the focus, however i3 ended. What i3 made closes,
/// and has its own placement still.
#[test]
#[ignore = "needs Xvfb, i3 and xrandr; CI runs it in its own job"]
fn every_monitor_shows_its_last_workspace_at_the_start_of_a_session() {
    let mut three = TwoMonitors::start_with_three();
    three.start_daemon();
    three.recorded(&["1"]);
    let homes = [
        ("1", THIRD),
        ("4", THIRD),
        ("3", LEFT),
        ("9", LEFT),
        ("10", THIRD),
        ("2", RIGHT),
    ];
    let mut windows: Vec<u32> = homes.map(|(name, output)| three.put(name, output)).into();
    let shown =
        |name: &str, output: &str, focused| (name.to_owned(), (output.to_owned(), true, focused));
    for (end, focus) in [
        (End::Exit, "2"),
        (End::Terminate, "10"),
        (End::CloseThenExit, "9"),
    ] {
        three.i3(&format!("workspace {focus}"));
        let places = three.recorded(&["2", "9", "10"]);
        assert!(places[focus].2, "{places:?}");
        match end {
            End::Exit => {}
            End::Terminate => {
                let pid = three.session.i3_process.child.id().to_string();
                let mut kill = command(&three.session.tmp.0, "sh");
                kill.args(["-c", "kill -TERM $0", &pid]);
                run_to_end(kill);
                three.session.i3_process.child.wait().unwrap();
            }
            End::CloseThenExit => {
                for window in windows.drain(..) {
                    three.session.x.destroy_window(window).unwrap();
                    three.session.x.flush().unwrap();
                    thread::sleep(DEBOUNCE);
                }
                three.session.windows.clear();
            }
        }
        three.new_i3();
        let expected = BTreeMap::from([
            shown("9", LEFT, focus == "9"),
            shown("2", RIGHT, focus == "2"),
            shown("10", THIRD, focus == "10"),
        ]);
        wait_for(&format!("the restore after {end:?}"), &expected, || {
            three.places()
        });
        assert_eq!(three.recorded(&["9", "2", "10"]), expected, "{end:?}");
        windows.clear();
        if !matches!(end, End::CloseThenExit) {
            // For the next end, one window on each and a hidden `4`.
            for name in ["4", "10", "9", "2"] {
                windows.push(three.session.open_window(name));
                three.recorded(&[name]);
            }
        }
    }
    three.i3(&format!("focus output {LEFT}"));
    three.session.open_window("1");
    let places = three.recorded(&["1"]);
    assert_eq!(places["1"], (THIRD.to_owned(), true, true), "{places:?}");
}

/// #293: i3 gives an output that is left bare the lowest free number, which may be the name of
/// what another monitor is to show. Each layout is a list of the workspaces on the three
/// monitors, the visible one last; the last monitor has the focus.
#[test]
#[ignore = "needs Xvfb, i3 and xrandr; CI runs it in its own job"]
fn a_name_i3_makes_up_for_a_bare_monitor_comes_up_on_its_own() {
    let layouts: [[&[&str]; 3]; 5] = [
        // i3 makes `3` on the last monitor, and `4` once that is bare.
        [&["9"], &["2", "3", "4"], &["10"]],
        [&["2", "3", "4"], &["9"], &["10"]],
        [&["1", "3", "5"], &["2", "4"], &["10"]],
        // All that i3 makes belongs elsewhere.
        [&["2"], &["3"], &["1"]],
        [&["3", "4"], &["1", "5"], &["2", "6"]],
    ];
    for layout in layouts {
        let mut three = TwoMonitors::start_with_three();
        three.start_daemon();
        three.recorded(&["1"]);
        let mut expected = BTreeMap::new();
        for (names, output) in layout.iter().zip([LEFT, RIGHT, THIRD]) {
            for name in *names {
                three.put(name, output);
            }
            let shown = (output.to_owned(), true, output == THIRD);
            expected.insert((*names.last().unwrap()).to_owned(), shown);
        }
        three.new_i3();
        let what = format!("the first restore of {layout:?}");
        wait_for(&what, &expected, || three.places());
        assert_eq!(three.settled(), expected, "{layout:?}");
    }
}

/// #293: what the user opened before the daemon looked is not covered, with windows or
/// without, and keeps the focus.
#[test]
#[ignore = "needs Xvfb, i3 and xrandr; CI runs it in its own job"]
fn the_first_restore_covers_nothing_the_user_opened() {
    let mut two = TwoMonitors::start("");
    two.start_daemon();
    two.recorded(&["1"]);
    // Next time `7` is opened on the other monitor.
    two.put("7", LEFT);
    two.arrange();
    // `6` is shown on the first monitor and has the focus, `5` is shown on the second.
    two.daemon = None;
    two.new_i3();
    two.session.open_window("6");
    two.i3(&format!("focus output {RIGHT}"));
    two.i3("workspace 7");
    two.i3(&format!("focus output {LEFT}"));
    two.session.open_window("4");
    two.start_daemon();
    let places = two.recorded(&["4", "6", "7"]);
    assert_eq!(two.settled(), places);
    assert_eq!(places["4"], (LEFT.to_owned(), true, true), "{places:?}");
    assert_eq!(places["7"], (RIGHT.to_owned(), true, false), "{places:?}");

    // `7` was there and is at home on the second monitor now. Closed and opened again it stays where it is opened.
    two.i3(&format!("focus output {RIGHT}"));
    two.session.open_window("8");
    two.recorded(&["8"]);
    two.i3(&format!("focus output {LEFT}"));
    two.i3("workspace 7");
    assert_eq!(two.settled()["7"].0, LEFT);
}

/// #293: a workspace counts as used however briefly it was there, as i3's events are not
/// enough to tell who made it.
#[test]
#[ignore = "needs Xvfb, i3 and xrandr; CI runs it in its own job"]
fn a_workspace_that_was_there_for_a_moment_was_used() {
    let mut two = TwoMonitors::start("");
    two.start_daemon();
    two.recorded(&["1"]);
    // All but `1` are remembered on the second monitor, which shows `9` in the new session.
    for (name, output) in [("7", RIGHT), ("8", RIGHT), ("9", RIGHT), ("1", LEFT)] {
        two.put(name, output);
    }
    two.new_i3();
    two.settled();
    two.i3(&format!("focus output {RIGHT}"));
    two.i3("workspace 9");
    two.i3(&format!("focus output {LEFT}"));
    two.session.open_window("1");
    two.recorded(&["1", "9"]);
    for (name, opened) in [
        (
            "7",
            format!("focus output {RIGHT}; workspace 7; focus output {LEFT}"),
        ),
        (
            "8",
            format!(
                "focus output {RIGHT}; workspace 6; rename workspace 6 to 8; focus output {LEFT}"
            ),
        ),
    ] {
        two.i3(&opened);
        let places = two.recorded(&[name]);
        assert_eq!(places[name].0, RIGHT, "{places:?}");
        two.i3(&format!("focus output {RIGHT}"));
        two.i3("workspace 9");
        two.recorded(&["9"]);
        two.i3(&format!("focus output {LEFT}"));
        two.i3(&format!("workspace {name}"));
        assert_eq!(two.settled()[name].0, LEFT);
        two.i3("workspace 1");
        two.recorded(&["1"]);
    }
}

/// #293: at the first dock a workspace with windows is moved to the second monitor, which
/// showed `4` in the last session. `4` is closed and stays so.
#[test]
#[ignore = "needs Xvfb, i3 and xrandr; CI runs it in its own job"]
fn the_first_dock_opens_no_empty_workspace_in_front_of_windows() {
    let mut two = TwoMonitors::start("");
    two.start_daemon_with_both_profiles();
    two.recorded(&["1"]);
    let mut windows = Vec::new();
    for (name, output) in [
        ("1", LEFT),
        ("2", RIGHT),
        ("3", LEFT),
        ("4", RIGHT),
        ("5", LEFT),
    ] {
        windows.push(two.put(name, output));
    }
    two.close(&windows[..3], &["4", "5"]);
    two.new_i3_undocked();
    two.session.open_window("2");
    two.session.open_window("3");
    two.recorded_for(UNDOCKED, &["2", "3"]);
    two.dock();
    wait_for("the first dock", &RIGHT.to_owned(), || {
        two.places()["2"].0.clone()
    });
    thread::sleep(DEBOUNCE * 5);
    let expected = BTreeMap::from([
        ("2".to_owned(), (RIGHT.to_owned(), true, false)),
        ("3".to_owned(), (LEFT.to_owned(), true, true)),
    ]);
    assert_eq!(two.recorded(&["2", "3"]), expected);
}

/// #293: the first restore moves `2`, which i3 made, to the monitor that has the window of
/// `4`, and what this monitor showed last is not there any more. It shows `4`.
#[test]
#[ignore = "needs Xvfb, i3 and xrandr; CI runs it in its own job"]
fn a_first_restore_leaves_no_empty_workspace_in_front_of_windows() {
    let mut two = TwoMonitors::start("");
    two.start_daemon();
    two.recorded(&["1"]);
    two.arrange();
    two.daemon = None;
    two.new_i3();
    two.session.open_window("4");
    two.session.open_window("3");
    let places = two.places();
    assert_eq!(places["2"], (RIGHT.to_owned(), true, false), "{places:?}");
    assert_eq!(places["3"], (LEFT.to_owned(), true, true), "{places:?}");
    two.start_daemon();
    wait_for("the first restore", &RIGHT.to_owned(), || {
        two.places()["3"].0.clone()
    });
    two.settled();
    let places = two.recorded(&["3", "4"]);
    assert_eq!(places["3"], (RIGHT.to_owned(), true, true), "{places:?}");
    assert_eq!(places["4"], (LEFT.to_owned(), true, false), "{places:?}");
}
