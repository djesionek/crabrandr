//! The tray icon against a real X server, i3 and i3bar (R-TRAY-1, R-TRAY-2, R-CHO-3).
//!
//! Needs `Xvfb`, `i3`, `i3bar` and `xrandr`, and the `crabrandr` binary beside this crate's,
//! so it is ignored by default. CI runs it in the job of the other X tests; by hand:
//!
//! ```text
//! cargo build -p crabrandr
//! cargo test -p crabrandr-gui --test tray_xvfb -- --ignored
//! ```
//!
//! It never touches a display it did not start: it refuses to run with `DISPLAY` or
//! `WAYLAND_DISPLAY` set, and gives every process an empty environment with home, XDG
//! directories, i3 socket and D-Bus addresses inside a private temporary directory.

use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use crabrandr::client::Client;
use x11rb::{
    connection::Connection as _,
    protocol::{
        xproto::{self, AtomEnum, ConnectionExt as _, MapState, Window},
        xtest::ConnectionExt as _,
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

const HANG_GUARD: Duration = Duration::from_secs(30);
/// Long enough for something that must not happen to have happened.
const SETTLE: Duration = Duration::from_millis(800);

const UP: u32 = 0xff52;
const DOWN: u32 = 0xff54;
const RETURN: u32 = 0xff0d;
const ESCAPE: u32 = 0xff1b;

struct TempDir(PathBuf);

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

    fn exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + HANG_GUARD;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "the process did not exit");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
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

fn command(tmp: &Path, program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    command.env_clear();
    // A `systemd-run` of our own comes first, so that no run of this test starts a unit,
    // wherever it runs from: it only runs what it is given.
    let path = std::env::var_os("PATH").unwrap_or_default();
    let first = [tmp.join("bin")].into_iter();
    let path = std::env::join_paths(first.chain(std::env::split_paths(&path))).unwrap();
    command.env("PATH", path);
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

fn wait_until<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + HANG_GUARD;
    loop {
        if let Some(found) = probe() {
            return found;
        }
        assert!(Instant::now() < deadline, "waited for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// A window of the tray: the icon or the menu.
#[derive(Debug, Clone, Copy)]
struct Seen {
    window: Window,
    depth: u8,
    parent: Window,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    override_redirect: bool,
    mapped: bool,
}

struct Session {
    x: RustConnection,
    root: Window,
    display: String,
    _xvfb: Process,
    tmp: TempDir,
}

impl Session {
    fn start(name: &str) -> Self {
        for name in ["DISPLAY", "WAYLAND_DISPLAY"] {
            assert!(
                std::env::var_os(name).is_none(),
                "{name} is set; this test only runs with it unset, so that it cannot reach a \
                 real display"
            );
        }
        let tmp = TempDir(std::env::temp_dir().join(format!("cg-{name}-{}", std::process::id())));
        for dir in [
            "",
            "bin",
            "home",
            "config/crabrandr",
            "data",
            "state",
            "run",
        ] {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(tmp.0.join(dir))
                .unwrap();
        }
        let fake = tmp.0.join("bin/systemd-run");
        let script = "#!/bin/sh\nwhile [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n";
        fs::write(&fake, script).unwrap();
        fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let mut xvfb = command(&tmp.0, "Xvfb");
        xvfb.args(["-displayfd", "1", "-screen", "0", "1280x720x24"])
            .args(["-nolisten", "tcp"])
            .stdout(Stdio::piped());
        let mut xvfb = Process::spawn(xvfb, tmp.0.join("xvfb.log"));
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
        let display = format!(":{}", number.trim());
        let (x, screen) = x11rb::connect(Some(&display)).unwrap();
        let root = x.setup().roots[screen].root;
        Self {
            x,
            root,
            display,
            _xvfb: xvfb,
            tmp,
        }
    }

    fn config(&self, text: &str) {
        let text = format!("on_unknown_setup = \"nothing\"\n{text}");
        fs::write(self.tmp.0.join("config/crabrandr/config.toml"), text).unwrap();
    }

    fn spawn(&self, program: impl AsRef<std::ffi::OsStr>, args: &[&str], log: &str) -> Process {
        let mut command = command(&self.tmp.0, program);
        command.args(args).env("DISPLAY", &self.display);
        Process::spawn(command, self.tmp.0.join(log))
    }

    fn tray(&self, log: &str) -> Process {
        self.spawn(env!("CARGO_BIN_EXE_crabrandr-gui"), &["tray"], log)
    }

    fn daemon(&self) -> Process {
        let daemon = Path::new(env!("CARGO_BIN_EXE_crabrandr-gui")).with_file_name("crabrandr");
        assert!(
            daemon.is_file(),
            "build the daemon first: cargo build -p crabrandr"
        );
        self.spawn(daemon, &["daemon"], "daemon.log")
    }

    /// i3 with a bar at the bottom that has a tray.
    fn i3(&self, tray_output: &str) -> Process {
        self.i3_with(tray_output, "")
    }

    /// The same, with `more` in the bar block.
    fn i3_with(&self, tray_output: &str, more: &str) -> Process {
        let socket = self.tmp.0.join("i3.sock");
        let config = self.tmp.0.join("i3.conf");
        fs::write(
            &config,
            format!(
                "# i3 config file (v4)\nfont fixed\nipc-socket {}\n\
                 bar {{\n  position bottom\n  tray_output {tray_output}\n  font fixed\n{more}}}\n",
                socket.display()
            ),
        )
        .unwrap();
        let i3 = self.spawn("i3", &["-c", config.to_str().unwrap()], "i3.log");
        wait_until("i3 to listen", || {
            crabrandr_i3::Client::connect_to(&socket)
                .ok()?
                .get_outputs()
                .ok()
        });
        i3
    }

    fn run(&self, program: &str, args: &[&str]) {
        let status = self.spawn(program, args, "run.log").exit();
        assert!(status.success(), "{program} {args:?}: {status}");
    }

    fn atom(&self, name: &str) -> u32 {
        let cookie = self.x.intern_atom(false, name.as_bytes()).unwrap();
        cookie.reply().unwrap().atom
    }

    fn owner(&self, selection: &str) -> Window {
        let atom = self.atom(selection);
        self.x
            .get_selection_owner(atom)
            .unwrap()
            .reply()
            .unwrap()
            .owner
    }

    /// Every window whose class is `class`, wherever it is in the tree.
    fn windows(&self, class: &str) -> Vec<Seen> {
        let mut found = Vec::new();
        let mut stack = vec![self.root];
        while let Some(parent) = stack.pop() {
            let Ok(tree) = self.x.query_tree(parent).unwrap().reply() else {
                continue;
            };
            for window in tree.children {
                stack.push(window);
                if self.class_is(window, class)
                    && let Some(seen) = self.seen(window, parent)
                {
                    found.push(seen);
                }
            }
        }
        found
    }

    fn class_is(&self, window: Window, class: &str) -> bool {
        self.x
            .get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 64)
            .unwrap()
            .reply()
            .is_ok_and(|p| {
                p.value
                    .split(|&b| b == 0)
                    .any(|part| part == class.as_bytes())
            })
    }

    fn seen(&self, window: Window, parent: Window) -> Option<Seen> {
        let size = self.x.get_geometry(window).unwrap().reply().ok()?;
        let attributes = self.x.get_window_attributes(window).unwrap().reply().ok()?;
        let at = self
            .x
            .translate_coordinates(window, self.root, 0, 0)
            .unwrap()
            .reply()
            .ok()?;
        Some(Seen {
            window,
            depth: size.depth,
            parent,
            x: at.dst_x.into(),
            y: at.dst_y.into(),
            width: size.width.into(),
            height: size.height.into(),
            override_redirect: attributes.override_redirect,
            mapped: attributes.map_state == MapState::VIEWABLE,
        })
    }

    /// The icon once it is inside a tray.
    fn docked(&self) -> Option<Seen> {
        self.windows("crabrandr-tray")
            .into_iter()
            .find(|w| !w.override_redirect && w.mapped && w.parent != self.root)
    }

    fn icon(&self) -> Seen {
        let icon = wait_until("the icon to dock", || self.docked());
        // The bar lays its clients out after it has taken them.
        thread::sleep(Duration::from_millis(200));
        self.docked().unwrap_or(icon)
    }

    fn menu(&self) -> Option<Seen> {
        self.windows("crabrandr-tray")
            .into_iter()
            .find(|w| w.override_redirect && w.mapped)
    }

    fn fake(&self, kind: u8, detail: u8, x: i32, y: i32) {
        self.x
            .xtest_fake_input(kind, detail, 0, self.root, x as i16, y as i16, 0)
            .unwrap();
        self.x.flush().unwrap();
        thread::sleep(Duration::from_millis(30));
    }

    fn click(&self, button: u8, x: i32, y: i32) {
        self.fake(xproto::MOTION_NOTIFY_EVENT, 0, x, y);
        self.fake(xproto::BUTTON_PRESS_EVENT, button, x, y);
        self.fake(xproto::BUTTON_RELEASE_EVENT, button, x, y);
    }

    fn key(&self, keysym: u32) {
        let setup = self.x.setup();
        let (first, count) = (setup.min_keycode, setup.max_keycode - setup.min_keycode + 1);
        let map = self
            .x
            .get_keyboard_mapping(first, count)
            .unwrap()
            .reply()
            .unwrap();
        let index = map
            .keysyms
            .chunks(usize::from(map.keysyms_per_keycode))
            .position(|syms| syms.first() == Some(&keysym))
            .expect("the key is on the keyboard");
        let code = first + u8::try_from(index).unwrap();
        self.fake(xproto::KEY_PRESS_EVENT, code, 0, 0);
        self.fake(xproto::KEY_RELEASE_EVENT, code, 0, 0);
    }

    fn open_menu(&self) -> Seen {
        let icon = self.icon();
        self.click(3, icon.x + icon.width / 2, icon.y + icon.height / 2);
        let menu = wait_until("the menu", || self.menu());
        thread::sleep(Duration::from_millis(100));
        menu
    }

    fn menu_closes(&self) {
        wait_until("the menu to close", || self.menu().is_none().then_some(()));
    }

    fn paused(&self) -> Option<bool> {
        let mut client = Client::connect(&self.tmp.0.join("run/crabrandr.sock")).ok()??;
        client.hello().ok()?;
        Some(client.status().ok()?.paused)
    }

    fn profiles(&self) -> usize {
        fs::read_dir(self.tmp.0.join("config/crabrandr/profiles"))
            .map_or(0, |entries| entries.count())
    }
}

#[test]
#[ignore = "needs Xvfb, i3, i3bar and a built crabrandr"]
fn the_daemons_tray_icon_serves_its_menu_in_i3bar() {
    let session = Session::start("menu");
    session.config("");
    let _i3 = session.i3("screen");
    let _daemon = session.daemon();
    wait_until("the daemon", || session.paused());

    let icon = session.icon();
    // One icon, however often the program is started.
    let status = session.tray("second.log").exit();
    assert!(status.success(), "{status}");
    assert_eq!(session.windows("crabrandr-tray").len(), 1);

    // The bar is at the bottom and the tray at its right: the menu opens up and leftwards,
    // wholly on the screen.
    let menu = session.open_menu();
    assert!(menu.y + menu.height <= icon.y, "{menu:?} {icon:?}");
    assert!(
        menu.x >= 0 && menu.x + menu.width <= 1280 && menu.y >= 0,
        "{menu:?}"
    );

    // A click elsewhere closes it, and so does Escape.
    session.click(1, 5, 5);
    session.menu_closes();
    session.open_menu();
    session.key(ESCAPE);
    session.menu_closes();

    // Up from nothing is the last entry, the editor; up again is pause.
    session.open_menu();
    session.key(UP);
    session.key(UP);
    session.key(RETURN);
    session.menu_closes();
    wait_until("the pause", || session.paused()?.then_some(()));
    session.open_menu();
    session.key(UP);
    session.key(UP);
    session.key(RETURN);
    wait_until("the resume", || (!session.paused()?).then_some(()));

    // The first entry that can be picked is a preset: it is applied and saved.
    assert_eq!(session.profiles(), 0);
    session.open_menu();
    session.key(DOWN);
    session.key(RETURN);
    wait_until("the profile", || (session.profiles() == 1).then_some(()));
    let log = fs::read_to_string(session.tmp.0.join("daemon.log")).unwrap();
    assert!(!log.contains("panicked"), "{log}");

    // A left click opens the chooser, one of it however often.
    let click = || {
        let icon = session.icon();
        session.click(1, icon.x + icon.width / 2, icon.y + icon.height / 2);
    };
    let choosers = || {
        let found = session.windows("crabrandr-chooser");
        found.into_iter().filter(|w| w.mapped).count()
    };
    click();
    wait_until("the chooser", || (choosers() == 1).then_some(()));
    click();
    thread::sleep(SETTLE * 2);
    assert_eq!(choosers(), 1);
}

#[test]
#[ignore = "needs Xvfb, i3, i3bar and xrandr"]
fn the_icon_follows_the_tray_and_ends_with_the_display() {
    let session = Session::start("life");
    session.config("");
    // No tray yet: the program waits.
    let mut tray = session.tray("tray.log");
    wait_until("the tray's marker", || {
        (session.owner("_CRABRANDR_TRAY_S0") != 0).then_some(())
    });
    thread::sleep(SETTLE);
    assert!(tray.running());

    let _i3 = session.i3("primary");
    session.run("xrandr", &["--output", "screen", "--primary"]);
    session.icon();

    // Without a primary output i3bar has no tray.
    session.run("xrandr", &["--noprimary"]);
    wait_until("the icon to go", || {
        session.docked().is_none().then_some(())
    });
    thread::sleep(SETTLE);
    assert!(tray.running());
    session.run("xrandr", &["--output", "screen", "--primary"]);
    session.icon();

    // An i3 restart takes the bar and its tray along.
    let before = session.owner("_NET_SYSTEM_TRAY_S0");
    let socket = session.tmp.0.join("i3.sock");
    let _ = crabrandr_i3::Client::connect_to(&socket)
        .unwrap()
        .run_command("restart");
    wait_until("another tray", || {
        let owner = session.owner("_NET_SYSTEM_TRAY_S0");
        (owner != 0 && owner != before).then_some(())
    });
    session.icon();
    assert_eq!(session.windows("crabrandr-tray").len(), 1);
    assert!(tray.running());

    // The menu still works, without a daemon too.
    session.open_menu();
    session.key(ESCAPE);
    session.menu_closes();

    let log = tray.log.clone();
    drop(session);
    tray.exit();
    let log = fs::read_to_string(log).unwrap_or_default();
    assert!(!log.contains("panicked"), "{log}");
}

#[test]
#[ignore = "needs Xvfb, i3, i3bar and a built crabrandr"]
fn tray_false_puts_nothing_on_the_display() {
    let session = Session::start("off");
    session.config("tray = false\n");
    let _i3 = session.i3("screen");
    let _daemon = session.daemon();
    wait_until("the daemon", || session.paused());
    let status = session.tray("tray.log").exit();
    assert!(status.success(), "{status}");
    thread::sleep(SETTLE);
    assert_eq!(session.owner("_CRABRANDR_TRAY_S0"), 0);
    assert!(session.windows("crabrandr-tray").is_empty());
}

#[test]
#[ignore = "needs Xvfb, i3, i3bar and xrandr"]
fn a_tray_killed_with_its_menu_open_lets_go_of_the_grabs() {
    let session = Session::start("grab");
    session.config("");
    let _i3 = session.i3("screen");
    let mut tray = session.tray("tray.log");
    session.open_menu();

    // The menu holds the pointer and the keyboard: nobody else gets them.
    let grab = || {
        let pointer = session
            .x
            .grab_pointer(
                true,
                session.root,
                xproto::EventMask::BUTTON_PRESS,
                xproto::GrabMode::ASYNC,
                xproto::GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .unwrap()
            .reply()
            .unwrap()
            .status;
        let keyboard = session
            .x
            .grab_keyboard(
                true,
                session.root,
                x11rb::CURRENT_TIME,
                xproto::GrabMode::ASYNC,
                xproto::GrabMode::ASYNC,
            )
            .unwrap()
            .reply()
            .unwrap()
            .status;
        (pointer, keyboard)
    };
    let held = (
        xproto::GrabStatus::ALREADY_GRABBED,
        xproto::GrabStatus::ALREADY_GRABBED,
    );
    assert_eq!(grab(), held, "the menu does not hold the grabs");

    // Killed outright, it cannot let go itself: the server does.
    tray.child.kill().unwrap();
    tray.exit();
    session.menu_closes();
    wait_until("the grabs to be let go", || {
        let got = grab();
        session.x.ungrab_pointer(x11rb::CURRENT_TIME).unwrap();
        session.x.ungrab_keyboard(x11rb::CURRENT_TIME).unwrap();
        session.x.flush().unwrap();
        (got == (xproto::GrabStatus::SUCCESS, xproto::GrabStatus::SUCCESS)).then_some(())
    });
}

#[test]
#[ignore = "needs Xvfb, i3 and i3bar"]
fn a_row_wheeled_out_of_sight_with_the_pointer_elsewhere_is_not_picked_by_return() {
    let session = Session::start("wheel");
    // Taller than the screen at this scale, so that it scrolls.
    session.config("gui_scale = 4.0\n");
    let _i3 = session.i3("screen");
    let _tray = session.tray("tray.log");
    let menu = session.open_menu();
    assert_eq!(menu.height, 720, "the menu does not scroll: {menu:?}");

    // The pointer off the menu, the last row (the editor) by the keys, then the menu
    // wheeled back to its top without the pointer moving.
    assert!(menu.x > 0, "{menu:?}");
    session.fake(xproto::MOTION_NOTIFY_EVENT, 0, 0, 0);
    session.key(UP);
    for _ in 0..40 {
        session.fake(xproto::BUTTON_PRESS_EVENT, 4, 0, 0);
        session.fake(xproto::BUTTON_RELEASE_EVENT, 4, 0, 0);
    }
    session.key(RETURN);
    thread::sleep(SETTLE);
    assert!(session.menu().is_some(), "an unseen row was picked");
}

/// Without a window manager a window keeps the size it asks for.
#[test]
#[ignore = "needs Xvfb"]
fn no_window_is_larger_than_the_screen_it_opens_on() {
    for (name, args) in [
        ("editor", &["--scale", "4"][..]),
        ("chooser", &["--scale", "4", "chooser"][..]),
    ] {
        let session = Session::start(name);
        session.config("");
        let _program = session.spawn(env!("CARGO_BIN_EXE_crabrandr-gui"), args, "gui.log");
        // The only window shown; the editor's has no class to look for.
        let window = wait_until("the window", || {
            let tree = session.x.query_tree(session.root).unwrap().reply().unwrap();
            tree.children
                .into_iter()
                .filter_map(|window| session.seen(window, session.root))
                .find(|w| w.mapped)
        });
        assert!(
            window.width <= 1280 && window.height <= 720,
            "{name}: {window:?}"
        );
    }
}

/// The editor and the popup start again with the toolkit's scale pinned to 1 (R-GUI-7),
/// and their windows have the class that i3 rules match.
#[test]
#[ignore = "needs Xvfb"]
fn the_windows_are_pinned_to_scale_1_and_have_a_class() {
    for (name, args, class) in [
        ("pin-editor", &[][..], "crabrandr-editor"),
        ("pin-chooser", &["chooser"][..], "crabrandr-chooser"),
    ] {
        let session = Session::start(name);
        session.config("");
        let program = session.spawn(env!("CARGO_BIN_EXE_crabrandr-gui"), args, "gui.log");
        let window = wait_until("the window", || {
            let tree = session.x.query_tree(session.root).unwrap().reply().unwrap();
            tree.children
                .into_iter()
                .filter_map(|window| session.seen(window, session.root))
                .find(|w| w.mapped)
        });
        let property = session
            .x
            .get_property(
                false,
                window.window,
                xproto::AtomEnum::WM_CLASS,
                xproto::AtomEnum::STRING,
                0,
                64,
            )
            .unwrap()
            .reply()
            .unwrap();
        let classes: Vec<_> = property.value.split(|&b| b == 0).collect();
        assert!(classes.contains(&class.as_bytes()), "{name}: {classes:?}");
        // The environment the program was last started with.
        let environment = fs::read(format!("/proc/{}/environ", program.child.id())).unwrap();
        assert!(
            environment
                .split(|&b| b == 0)
                .any(|variable| variable == b"WINIT_X11_SCALE_FACTOR=1"),
            "{name}: the scale is not pinned"
        );
    }
}

/// The pixels of the icon as the screen shows them, as `0xrrggbb`.
fn shown(session: &Session, icon: &Seen) -> Vec<u32> {
    let image = session
        .x
        .get_image(
            xproto::ImageFormat::Z_PIXMAP,
            session.root,
            icon.x.try_into().unwrap(),
            icon.y.try_into().unwrap(),
            icon.width.try_into().unwrap(),
            icon.height.try_into().unwrap(),
            !0,
        )
        .unwrap()
        .reply()
        .unwrap();
    image
        .data
        .chunks(4)
        .map(|p| u32::from_le_bytes([p[0], p[1], p[2], 0]))
        .collect()
}

#[test]
#[ignore = "needs Xvfb, i3, i3bar and a built crabrandr"]
fn the_icon_has_the_configured_colour_over_the_bar_without_a_compositor() {
    let session = Session::start("colour");
    session.config("tray_icon_color = \"#ff8000\"\n");
    let _i3 = session.i3_with("screen", "  colors {\n    background #204060\n  }\n");
    let _tray = session.tray("tray.log");
    let icon = session.icon();
    let seen = wait_until("the icon to be drawn", || {
        let pixels = shown(&session, &icon);
        pixels.contains(&0xff8000).then_some(pixels)
    });
    // Nothing of the icon's own black behind it: the bar's colour, in the corners and in
    // the gap between the screens.
    let at = |x: i32, y: i32| seen[(y * icon.width + x) as usize];
    assert_eq!(at(0, 0), 0x204060, "{icon:?}");
    assert_eq!(at(icon.width - 1, icon.height - 1), 0x204060, "{icon:?}");
    assert!(!seen.contains(&0), "black pixels in {seen:x?}");
    // Drawn once more (the bar resizes the icon, or the window is exposed): the same
    // pixels, and not a second layer over the first.
    session
        .x
        .configure_window(
            icon.window,
            &xproto::ConfigureWindowAux::new().width(icon.width as u32),
        )
        .unwrap();
    session.x.flush().unwrap();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(shown(&session, &icon), seen);
}

/// What a stub tray manager of a test's own made: i3bar names the visual of the root window
/// as its tray visual, so a stub is what offers one with an alpha channel.
struct Stub {
    icon: Seen,
    _tray: Process,
}

impl Stub {
    /// Takes the tray selection and offers a 32 bit visual; `compositor` says whether
    /// anyone owns `_NET_WM_CM_S0`. With `bar`, the icon is put into a 32 bit window of that
    /// background pixel, as a bar would, and mapped; else it is only mapped.
    fn start(session: &Session, compositor: bool, bar: Option<u32>) -> Self {
        let x = &session.x;
        let new_window = || {
            let window = x.generate_id().unwrap();
            x.create_window(
                0,
                window,
                session.root,
                0,
                0,
                1,
                1,
                0,
                xproto::WindowClass::INPUT_ONLY,
                0,
                &xproto::CreateWindowAux::new(),
            )
            .unwrap();
            window
        };
        let manager = new_window();
        let visual = x.setup().roots[0]
            .allowed_depths
            .iter()
            .filter(|d| d.depth == 32)
            .flat_map(|d| &d.visuals)
            .find(|v| v.class == xproto::VisualClass::TRUE_COLOR && v.red_mask == 0xff0000)
            .expect("a 32 bit visual")
            .visual_id;
        x.change_property32(
            xproto::PropMode::REPLACE,
            manager,
            session.atom("_NET_SYSTEM_TRAY_VISUAL"),
            AtomEnum::VISUALID,
            &[visual],
        )
        .unwrap();
        let mut owners = vec![(manager, "_NET_SYSTEM_TRAY_S0")];
        if compositor {
            owners.push((new_window(), "_NET_WM_CM_S0"));
        }
        for (window, selection) in owners {
            x.set_selection_owner(window, session.atom(selection), x11rb::CURRENT_TIME)
                .unwrap();
        }
        x.flush().unwrap();
        let tray = session.tray("tray.log");
        let icon = wait_until("the icon window", || {
            session.windows("crabrandr-tray").into_iter().next()
        });
        assert_eq!(icon.depth, 32, "{icon:?}");
        if let Some(pixel) = bar {
            let (parent, colormap) = (x.generate_id().unwrap(), x.generate_id().unwrap());
            x.create_colormap(xproto::ColormapAlloc::NONE, colormap, session.root, visual)
                .unwrap();
            x.create_window(
                32,
                parent,
                session.root,
                0,
                0,
                40,
                40,
                0,
                xproto::WindowClass::INPUT_OUTPUT,
                visual,
                &xproto::CreateWindowAux::new()
                    .border_pixel(0)
                    .colormap(colormap)
                    .background_pixel(pixel),
            )
            .unwrap();
            x.reparent_window(icon.window, parent, 0, 0).unwrap();
            x.map_window(parent).unwrap();
        }
        x.map_window(icon.window).unwrap();
        x.flush().unwrap();
        Self { icon, _tray: tray }
    }

    /// The icon window's own pixels as `0xaarrggbb`, once the icon is drawn in `colour`.
    fn pixels(&self, session: &Session, colour: u32) -> Vec<u32> {
        let icon = self.icon;
        wait_until("the icon to be drawn", || {
            let image = session
                .x
                .get_image(
                    xproto::ImageFormat::Z_PIXMAP,
                    icon.window,
                    0,
                    0,
                    icon.width.try_into().unwrap(),
                    icon.height.try_into().unwrap(),
                    !0,
                )
                .unwrap()
                .reply()
                .ok()?;
            let pixels: Vec<u32> = image
                .data
                .chunks(4)
                .map(|p| u32::from_le_bytes([p[0], p[1], p[2], p[3]]))
                .collect();
            pixels.contains(&colour).then_some(pixels)
        })
    }
}

#[test]
#[ignore = "needs Xvfb, i3, i3bar and a built crabrandr"]
fn with_a_compositor_the_icon_window_has_an_alpha_channel_and_a_clear_background() {
    let session = Session::start("alpha");
    session.config("tray_icon_color = \"#ff8000\"\n");
    let stub = Stub::start(&session, true, None);
    let pixels = stub.pixels(&session, 0xffff8000);
    // Premultiplied, the alpha in the top byte: nothing at all in the corners, the colour
    // itself on the strokes and a translucent glass.
    assert_eq!(pixels[0], 0);
    assert_eq!(pixels[pixels.len() - 1], 0);
    assert!(pixels.iter().any(|p| p >> 24 == 56), "{pixels:x?}");
}

#[test]
#[ignore = "needs Xvfb, i3, i3bar and a built crabrandr"]
fn a_32_bit_tray_visual_without_a_compositor_shows_the_bar_behind_the_icon() {
    let session = Session::start("flat32");
    session.config("tray_icon_color = \"#ff8000\"\n");
    let stub = Stub::start(&session, false, Some(0xff204060));
    let pixels = stub.pixels(&session, 0xffff8000);
    // The bar's pixel in the corners, and every pixel opaque: no alpha for a server
    // without a compositor to misread.
    assert_eq!(pixels[0], 0xff204060);
    assert_eq!(pixels[pixels.len() - 1], 0xff204060);
    assert!(pixels.iter().all(|p| p >> 24 == 0xff), "{pixels:x?}");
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

/// R-Q-1: the daemon, its tray icon and an editor window that is only open, all threads.
#[test]
#[ignore = "needs Xvfb, i3, i3bar and a built crabrandr"]
fn the_daemon_the_tray_and_an_open_editor_sleep_while_nothing_happens() {
    const IDLE: Duration = Duration::from_secs(5);
    let session = Session::start("idle");
    // There is no logind here, and the tries to reach it are waits that remain on purpose.
    session.config("tray = false\nlid_aware = false\n");
    let _i3 = session.i3("screen");
    session.run(
        Path::new(env!("CARGO_BIN_EXE_crabrandr-gui"))
            .with_file_name("crabrandr")
            .to_str()
            .unwrap(),
        &["save", "desk"],
    );
    let daemon = session.daemon();
    wait_until("the daemon", || session.paused());
    // Started here instead of by the daemon, to know its process.
    session.config("lid_aware = false\n");
    let tray = session.tray("tray.log");
    session.icon();
    let editor = session.spawn(env!("CARGO_BIN_EXE_crabrandr-gui"), &[], "editor.log");
    wait_until("the editor to show and follow the daemon", || {
        voluntary_switches(editor.child.id())
            .values()
            .any(|(name, _)| name == "crabrandr-daemo")
            .then_some(())
    });
    thread::sleep(Duration::from_secs(3));

    let processes = [("daemon", &daemon), ("tray", &tray), ("editor", &editor)]
        .map(|(name, process)| (name, process.child.id()));
    let before = processes.map(|(_, pid)| voluntary_switches(pid));
    thread::sleep(IDLE);
    for ((name, pid), before) in processes.iter().zip(&before) {
        let mut woken = woken(*pid, before);
        // Idle threads of the `blocking` crate, which iced reads the theme with, look
        // around twice a second and never end. Not ours to change.
        woken.retain(|(thread, _)| !thread.starts_with("blocking-"));
        let total: u64 = woken.iter().map(|(_, times)| times).sum();
        // A look once every 2 s, as the editor once took, is two in each of its threads.
        assert!(total <= 1, "the idle {name} woke {total} times: {woken:?}");
    }
}
