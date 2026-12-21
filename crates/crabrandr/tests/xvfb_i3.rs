//! The daemon against a real X server and a real i3 (R-Q-4): windows on several
//! workspaces, an output change, and the restore that follows (R-WM-2, R-WM-3).
//!
//! Needs `Xvfb`, `i3` and `xrandr`, so it is ignored by default. CI runs it in a job of its
//! own; by hand:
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
    io::{BufRead, BufReader},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use crabrandr_core::wm::persist::SnapshotStore;
use crabrandr_i3::Client;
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
        let dir = std::env::temp_dir().join(format!("crabrandr-x-{}", std::process::id()));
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
    _i3: Process,
    x: RustConnection,
    screen: usize,
    display: String,
    _xvfb: Process,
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
        let mut i3 = command(&tmp.0, "i3");
        i3.arg("-c").arg(&i3_config).env("DISPLAY", &display);
        let i3 = Process::spawn(i3, tmp.0.join("i3.log"));
        wait_for("i3 to listen", &true, || {
            Client::connect_to(&socket).is_ok_and(|mut client| client.get_outputs().is_ok())
        });
        let (x, screen) = x11rb::connect(Some(&display)).unwrap();
        Self {
            daemon: None,
            i3: Client::connect_to(&socket).unwrap(),
            _i3: i3,
            x,
            screen,
            display,
            _xvfb: xvfb,
            tmp,
        }
    }

    fn run(&self, program: &str, args: &[&str]) {
        let output = command(&self.tmp.0, program)
            .args(args)
            .env("DISPLAY", &self.display)
            .output()
            .unwrap_or_else(|error| panic!("cannot run {program}: {error}"));
        assert!(
            output.status.success(),
            "{program} {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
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
}
