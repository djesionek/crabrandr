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
//! events of the display, applying a layout, or moving workspaces between two outputs.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, BufReader, Read},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use crabrandr_core::{backend::DisplayBackend as _, wm::persist::SnapshotStore};
use crabrandr_i3::Client;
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

/// Everything the test runs. Fields drop in this order: clients before their servers, and
/// the directory last.
struct Session {
    daemon: Option<Process>,
    i3: Client,
    i3_process: Process,
    x: RustConnection,
    screen: usize,
    display: String,
    xvfb: Process,
    tmp: TempDir,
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
            screen,
            display,
            xvfb,
            tmp,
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
