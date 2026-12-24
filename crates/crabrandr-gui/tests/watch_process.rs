//! A trial in the editor's process, without a daemon, whose process is killed outright
//! (R-GUI-6, SPEC §7 case 11): the helper takes the trial back, and leaves a kept layout
//! alone.
//!
//! The editor is played by this test binary started again as a process of its own, which
//! runs a trial as the window does ([`trial::start`]); its helper is this binary too, run
//! through [`watch::main`] as `crabrandr-gui watch-trial` runs it. Both see one fake
//! display kept in a file, so no display is needed. No window is opened, no hook is run.
//!
//! The binary has its own `main` (no test harness), so that the processes it plays print
//! nothing but what is asked of them.
//!
//! # Under Xvfb
//!
//! One more test, ignored unless `--ignored` or `--include-ignored` is given, runs the
//! editor on a private Xvfb with the X11 backend and the `crabrandr-gui` binary as its
//! helper:
//!
//! ```text
//! cargo test -p crabrandr-gui --test watch_process -- --ignored
//! ```
//!
//! It needs `Xvfb`, refuses to run with `DISPLAY` or `WAYLAND_DISPLAY` set, and gives
//! every process an empty environment with home, XDG directories and D-Bus addresses in a
//! private directory. Xvfb accepts RandR changes of mode and position but ignores them;
//! the primary output it does keep. The trial there puts on screen the layout already
//! shown; the test then changes the layout from before in the trial's record (the output
//! made primary), so that once the editor is killed the helper finds neither layout of the
//! record shown and must apply the layout from before again on the real server. It asserts
//! that the helper said it did, that the record is gone, and that the output is primary.
//!
//! Xvfb runs with `-noreset`: by default it resets when its last client disconnects, which
//! happens between the steps here. A reset drops connections made meanwhile and forgets
//! the primary output.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::DirBuilderExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, ExitCode, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use crabrandr::{
    engine::Settings,
    hooks::{CommandSpec, ProcessResult, ProcessRunner},
};
use crabrandr_core::{
    backend::{ApplyError, BackendError, DisplayBackend, EventReceiver, fake::FakeDisplay},
    config::Config,
    model::{
        Connection, ConnectorName, Mode, Output, OutputConfig, OutputSettings, Position,
        ResolvedLayout,
    },
    recovery::{ApplyJournal, JOURNAL_FILE},
};
use crabrandr_gui::{
    editor::{self, Editor},
    session::Session,
    trial::{self, Ended, Update},
    watch,
};
use crabrandr_x11::X11Backend;
use iced::futures::StreamExt;

/// Which part this process plays; unset in the test itself.
const ROLE: &str = "CRABRANDR_WATCH_TEST_ROLE";
/// Set for an editor that keeps the layout before it is killed.
const CONFIRM: &str = "CRABRANDR_WATCH_TEST_CONFIRM";
/// The bound, in milliseconds, the helper uses instead of the editor's.
const BOUND: &str = "CRABRANDR_WATCH_TEST_BOUND";
/// Longest a test waits for anything. Only a hang guard.
const HANG: Duration = Duration::from_secs(30);

fn main() -> ExitCode {
    let dir = std::env::args_os().nth(1).map(PathBuf::from);
    match (std::env::var(ROLE).ok().as_deref(), dir) {
        (Some("editor"), Some(dir)) => editor_role(&dir),
        (Some("helper"), Some(dir)) => helper_role(&dir),
        (Some("x-editor"), Some(dir)) => x_editor_role(&dir),
        _ => tests(),
    }
}

fn tests() -> ExitCode {
    let tests: [(&str, fn()); 5] = [
        (
            "a_trial_of_an_editor_killed_outright_is_taken_back",
            a_trial_of_an_editor_killed_outright_is_taken_back,
        ),
        (
            "killing_the_editor_with_its_process_group_does_not_kill_the_helper",
            killing_the_editor_with_its_process_group_does_not_kill_the_helper,
        ),
        (
            "a_layout_kept_before_the_editor_is_killed_stays",
            a_layout_kept_before_the_editor_is_killed_stays,
        ),
        (
            "a_stopped_editor_is_killed_once_the_bound_has_passed_and_its_trial_taken_back",
            a_stopped_editor_is_killed_once_the_bound_has_passed_and_its_trial_taken_back,
        ),
        (
            "a_helper_given_a_pid_that_did_not_start_it_kills_nobody_and_is_not_ready",
            a_helper_given_a_pid_that_did_not_start_it_kills_nobody_and_is_not_ready,
        ),
    ];
    // As the test harness takes them: a name filter, and `--ignored`.
    let filter = std::env::args()
        .skip(1)
        .find(|arg| !arg.starts_with('-'))
        .unwrap_or_default();
    let with_ignored = std::env::args().any(|arg| arg == "--ignored" || arg == "--include-ignored");
    let xvfb: (&str, fn()) = (
        "under_xvfb_a_trial_of_an_editor_killed_outright_is_settled_by_its_helper",
        under_xvfb_a_trial_of_an_editor_killed_outright_is_settled_by_its_helper,
    );
    let (mut passed, mut ignored) = (0, 0);
    for (name, test) in tests.into_iter().chain([xvfb]) {
        if !name.contains(&filter) {
            continue;
        }
        if name == xvfb.0 && !with_ignored {
            ignored += 1;
            println!("test {name} ... ignored, needs Xvfb");
            continue;
        }
        test();
        passed += 1;
        println!("test {name} ... ok");
    }
    println!("test result: ok. {passed} passed; {ignored} ignored");
    ExitCode::SUCCESS
}

// ---- The fake display in a file ----

fn video_mode() -> Mode {
    Mode {
        width: 1920,
        height: 1080,
        refresh: None,
        interlaced: false,
    }
}

/// One monitor on `DP-1`, on at `x`, 0.
fn output_at(x: i32) -> Output {
    Output {
        connector: ConnectorName::new("DP-1"),
        connection: Connection::Connected,
        modes: vec![video_mode()],
        preferred_mode: Some(video_mode()),
        current: OutputConfig::Enabled(OutputSettings {
            mode: video_mode().into(),
            position: Position { x, y: 0 },
            rotation: Default::default(),
            reflection: Default::default(),
            scale: Default::default(),
            primary: true,
        }),
        edid: None,
    }
}

/// A display whose outputs are kept in a file, so that several processes share it. Every
/// apply is the fake display's, on the outputs read from the file.
struct FileDisplay(PathBuf);

impl FileDisplay {
    fn read(&self) -> Vec<Output> {
        serde_json::from_slice(&fs::read(&self.0).unwrap()).unwrap()
    }

    fn write(path: &Path, outputs: &[Output]) {
        let new = path.with_extension("new");
        fs::write(&new, serde_json::to_vec(outputs).unwrap()).unwrap();
        fs::rename(new, path).unwrap();
    }
}

impl DisplayBackend for FileDisplay {
    fn query(&self) -> Result<Vec<Output>, BackendError> {
        Ok(self.read())
    }

    fn apply(&mut self, layout: &ResolvedLayout) -> Result<(), ApplyError> {
        let display = FakeDisplay::new(self.read());
        let mut backend = display.backend();
        backend.apply(layout)?;
        Self::write(&self.0, &backend.query()?);
        Ok(())
    }

    fn subscribe(&self) -> Result<EventReceiver, BackendError> {
        Err(BackendError::Request(
            "the file display has no events".to_owned(),
        ))
    }
}

fn display_file(dir: &Path) -> PathBuf {
    dir.join("display.json")
}

fn connect_to(dir: &Path) -> impl Fn() -> anyhow::Result<Box<dyn DisplayBackend>> + use<> {
    let file = display_file(dir);
    move || Ok(Box::new(FileDisplay(file.clone())) as Box<dyn DisplayBackend>)
}

// ---- The processes ----

/// Runs no hook: none is configured, and a test must never run a real one.
struct NoHooks;

impl ProcessRunner for NoHooks {
    fn run(&self, spec: &CommandSpec, _: Duration) -> std::io::Result<ProcessResult> {
        panic!("a hook was run: {spec:?}");
    }
}

/// Starts a trial that moves `DP-1` to x = 100, as the window does, says `started`, keeps
/// it with `CONFIRM` and says `confirmed`, then waits to be killed.
fn editor_role(dir: &Path) -> ExitCode {
    let helper_dir = dir.to_owned();
    let session = Session {
        connect: Box::new(connect_to(dir)),
        watcher: Box::new(move || {
            let mut command = Command::new(std::env::current_exe()?);
            command.env(ROLE, "helper").arg(&helper_dir);
            Ok(command)
        }),
        ..session_in(dir)
    };
    run_trial(session, 100)
}

/// The editor on the X display its environment names, with `crabrandr-gui watch-trial` as
/// its helper: a trial of the layout on screen.
fn x_editor_role(dir: &Path) -> ExitCode {
    let (store_root, state_dir) = (dir.join("config"), dir.join("state"));
    let session = Session {
        connect: Box::new(|| {
            let backend = X11Backend::connect(None).map_err(|error| anyhow::anyhow!("{error}"))?;
            Ok(Box::new(backend) as Box<dyn DisplayBackend>)
        }),
        watcher: Box::new(move || {
            let mut command = Command::new(env!("CARGO_BIN_EXE_crabrandr-gui"));
            command.arg(watch::COMMAND).arg(&store_root).arg(&state_dir);
            Ok(command)
        }),
        ..session_in(dir)
    };
    run_trial(session, 0)
}

/// A session without a daemon, with its directories in `dir`, that runs no hooks; on no
/// display and with no helper yet.
fn session_in(dir: &Path) -> Session {
    Session {
        // No daemon: the trial runs in this process.
        socket: None,
        store_root: dir.join("config"),
        state_dir: dir.join("state"),
        home: None,
        settings: Settings {
            // Far beyond the test: only the helper may take the trial back.
            confirm_timeout: Duration::from_secs(180),
            ..Settings::default()
        },
        gui_scale: None,
        tray_icon_color: crabrandr_core::config::DEFAULT_TRAY_ICON_COLOR,
        hooks: Config::default().hooks,
        connect: Box::new(|| anyhow::bail!("no display yet")),
        lid: Box::new(|| None),
        runner: Box::new(|| Box::new(NoHooks)),
        watcher: Box::new(|| Err(std::io::Error::other("no helper yet"))),
    }
}

/// Starts a trial of the layout on screen with every output moved to `x`, as the window
/// does, says `started`, keeps it with `CONFIRM` and says `confirmed`, then waits to be
/// killed.
fn run_trial(session: Session, x: i32) -> ExitCode {
    let seen = editor::read(&session).unwrap();
    let mut editor = Editor::default();
    editor.load(seen.clone());
    let mut layout = editor.layout();
    for config in layout.outputs.values_mut() {
        if let OutputConfig::Enabled(settings) = config {
            settings.position = Position { x, y: 0 };
        }
    }
    let mut updates = Box::pin(trial::start(Arc::new(session), seen, layout));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut next = || runtime.block_on(updates.next()).expect("the updates ended");
    let control = match next() {
        Update::Started { control, .. } => control,
        other => panic!("not started: {other:?}"),
    };
    say("started");
    if std::env::var_os(CONFIRM).is_some() {
        assert_eq!(control.confirm(), Ok(Vec::new()));
        assert!(matches!(next(), Update::Ended(Ended::Confirmed)));
        say("confirmed");
    }
    loop {
        thread::sleep(HANG);
    }
}

fn say(line: &str) {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{line}").unwrap();
    out.flush().unwrap();
}

/// The helper, as `crabrandr-gui watch-trial` runs it, on the file display, with the bound
/// the editor gave unless `BOUND` replaces it. Notes its exit in `helper.log`.
fn helper_role(dir: &Path) -> ExitCode {
    let connect = connect_to(dir);
    let editor = std::env::args_os()
        .nth(2)
        .expect("the editor gives its pid");
    let bound = std::env::var_os(BOUND)
        .or_else(|| std::env::args_os().nth(3))
        .expect("the editor gives a bound");
    let code = watch::main(
        &[
            dir.join("config").into(),
            dir.join("state").into(),
            editor,
            bound,
        ],
        &connect,
        &|| None,
    );
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("helper.log"))
        .unwrap();
    writeln!(log, "exit {code:?}").unwrap();
    code
}

// ---- The tests ----

/// What `helper.log` says of a helper that succeeded.
fn succeeded() -> String {
    format!("exit {:?}\n", ExitCode::SUCCESS)
}

/// A private directory with the file display, `DP-1` at 0; removed on drop.
struct Scene {
    dir: PathBuf,
    editor: Option<Child>,
}

impl Scene {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("cw-{}-{name}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        FileDisplay::write(&display_file(&dir), &[output_at(0)]);
        Self { dir, editor: None }
    }

    /// Starts the editor on the file display, in a process group of its own with
    /// `own_group`, and waits until it says `until`.
    fn start_editor(&mut self, confirm: bool, own_group: bool, until: &str) {
        let mut command = self.editor_command();
        if confirm {
            command.env(CONFIRM, "1");
        }
        if own_group {
            command.process_group(0);
        }
        self.start(command, until);
    }

    /// The editor on the file display.
    fn editor_command(&self) -> Command {
        let mut command = private_command(&self.dir, std::env::current_exe().unwrap());
        command.env(ROLE, "editor").arg(&self.dir);
        command
    }

    /// Starts `command` as the editor and waits until it says `until`. Its error output,
    /// which its helper shares, goes to `stderr` in the directory.
    fn start(&mut self, mut command: Command, until: &str) {
        let stderr = fs::File::create(self.dir.join("stderr")).unwrap();
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        self.editor = Some(child);
        let until = until.to_owned();
        let (said, heard) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let seen = lines.any(|line| line.is_ok_and(|line| line == until));
            let _ = said.send(seen);
        });
        assert_eq!(
            heard.recv_timeout(HANG),
            Ok(true),
            "the editor did not get there"
        );
    }

    fn editor_pid(&self) -> i32 {
        i32::try_from(self.editor.as_ref().unwrap().id()).unwrap()
    }

    /// Kills the editor with SIGKILL and reaps it.
    fn kill_editor(&mut self) {
        let mut editor = self.editor.take().unwrap();
        editor.kill().unwrap();
        editor.wait().unwrap();
    }

    fn shown_at(&self) -> i32 {
        let outputs = FileDisplay(display_file(&self.dir)).read();
        outputs[0].current.settings().unwrap().position.x
    }

    fn record_left(&self) -> bool {
        self.dir.join("state").join(JOURNAL_FILE).exists()
    }

    /// What the editor and its helper wrote on their error output.
    fn stderr(&self) -> String {
        fs::read_to_string(self.dir.join("stderr")).unwrap()
    }

    /// The names of the editor's children: its helper's.
    fn children_names(&self) -> Vec<String> {
        let parent = self.editor_pid().to_string();
        let mut names = Vec::new();
        for entry in fs::read_dir("/proc").unwrap().map_while(Result::ok) {
            // Gone meanwhile, or no process: not one of them.
            let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            // `pid (name) state ppid ...`; the name may hold anything but ends at the last
            // `)`.
            let Some((name, rest)) = stat
                .split_once(" (")
                .and_then(|(_, rest)| rest.rsplit_once(") "))
            else {
                continue;
            };
            if rest.split(' ').nth(1) == Some(parent.as_str()) {
                names.push(name.to_owned());
            }
        }
        names
    }

    /// Waits until the helper has exited, and returns what it noted.
    fn helper_exit(&self) -> String {
        let until = Instant::now() + HANG;
        loop {
            let log = fs::read_to_string(self.dir.join("helper.log")).unwrap_or_default();
            if log.ends_with('\n') {
                return log;
            }
            assert!(Instant::now() < until, "the helper did not exit");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Scene {
    fn drop(&mut self) {
        if let Some(mut editor) = self.editor.take() {
            let _ = editor.kill();
            let _ = editor.wait();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn a_trial_of_an_editor_killed_outright_is_taken_back() {
    let mut scene = Scene::new("kill");
    scene.start_editor(false, false, "started");
    assert_eq!(scene.shown_at(), 100);
    assert!(scene.record_left());
    // So that `pkill crabrandr-gui` or `killall crabrandr-gui` leaves it alone.
    assert_eq!(scene.children_names(), [watch::PROCESS_NAME]);

    scene.kill_editor();

    assert_eq!(scene.helper_exit(), succeeded());
    assert_eq!(scene.shown_at(), 0, "the layout from before is back");
    assert!(!scene.record_left());
}

fn killing_the_editor_with_its_process_group_does_not_kill_the_helper() {
    let mut scene = Scene::new("group");
    scene.start_editor(false, true, "started");
    assert_eq!(scene.shown_at(), 100);

    // As a terminal's hangup or ^C reaches its foreground group, only harder.
    let group = rustix::process::Pid::from_raw(scene.editor_pid()).unwrap();
    rustix::process::kill_process_group(group, rustix::process::Signal::KILL).unwrap();
    scene.editor.take().unwrap().wait().unwrap();

    assert_eq!(scene.helper_exit(), succeeded());
    assert_eq!(scene.shown_at(), 0);
    assert!(!scene.record_left());
}

fn a_stopped_editor_is_killed_once_the_bound_has_passed_and_its_trial_taken_back() {
    let mut scene = Scene::new("stop");
    let mut editor = scene.editor_command();
    // The editor's own bound is minutes; the test's stands for it having passed.
    editor.env(BOUND, "4000");
    scene.start(editor, "started");
    assert_eq!(scene.shown_at(), 100);

    // As Ctrl-Z in its terminal stops it, only harder: it cannot be caught.
    let pid = rustix::process::Pid::from_raw(scene.editor_pid()).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::STOP).unwrap();

    let mut editor = scene.editor.take().unwrap();
    let until = Instant::now() + HANG;
    let status = loop {
        if let Some(status) = editor.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= until {
            let _ = editor.kill();
            let _ = editor.wait();
            panic!("the helper did not kill the stopped editor");
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&status),
        Some(9),
        "killed by its helper"
    );
    assert_eq!(scene.helper_exit(), succeeded());
    assert_eq!(scene.shown_at(), 0, "the layout from before is back");
    assert!(!scene.record_left());
    let said = scene.stderr();
    assert!(said.contains("did not end its trial in time"), "{said}");
    assert!(
        said.contains("the layout from before is applied again"),
        "{said}"
    );
}

fn a_layout_kept_before_the_editor_is_killed_stays() {
    let mut scene = Scene::new("kept");
    scene.start_editor(true, false, "confirmed");
    // Told the trial is over, the helper exits before the editor is killed.
    assert_eq!(scene.helper_exit(), succeeded());

    scene.kill_editor();

    assert_eq!(scene.shown_at(), 100);
    assert!(!scene.record_left());
}

/// Kills and reaps its process on drop.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// As by hand: the helper's parent, this process, is not the one the pid names, or there is
/// no process to open a pidfd for, which fails as a system without pidfds does.
fn a_helper_given_a_pid_that_did_not_start_it_kills_nobody_and_is_not_ready() {
    let scene = Scene::new("stranger");
    let mut bystander = Killed(
        private_command(&scene.dir, "sleep")
            .arg("600")
            .spawn()
            .unwrap(),
    );
    // Above the largest pid Linux gives out.
    let nobody = i32::MAX.to_string();
    for editor in [bystander.0.id().to_string(), nobody] {
        let mut helper = Killed(
            private_command(&scene.dir, std::env::current_exe().unwrap())
                .env(ROLE, "helper")
                .arg(&scene.dir)
                // The pid, then a bound that passes at once.
                .args([editor.as_str(), "100"])
                // Held open, as a terminal is.
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let until = Instant::now() + HANG;
        let status = loop {
            if let Some(status) = helper.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < until, "the helper stayed for {editor}");
            thread::sleep(Duration::from_millis(20));
        };
        assert!(!status.success(), "{editor}: {status}");
        let said = std::io::read_to_string(helper.0.stdout.take().unwrap()).unwrap();
        assert_eq!(said, "", "{editor}");
        let said = std::io::read_to_string(helper.0.stderr.take().unwrap()).unwrap();
        assert!(said.contains("could not watch the trial"), "{said}");
    }
    assert!(bystander.0.try_wait().unwrap().is_none(), "it was killed");
}

// ---- Under Xvfb ----

/// Xvfb on a display number it picks, killed on drop.
struct Xvfb {
    child: Child,
    display: String,
}

impl Drop for Xvfb {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `program` with nothing of the caller's environment but `PATH`: home, the XDG
/// directories and the D-Bus addresses are in `dir`.
fn private_command(dir: &Path, program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    let no_bus = format!("unix:path={}", dir.join("no-bus").display());
    command
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join("xdg-config"))
        .env("XDG_DATA_HOME", dir.join("xdg-data"))
        .env("XDG_STATE_HOME", dir.join("xdg-state"))
        .env("XDG_RUNTIME_DIR", dir)
        .env("DBUS_SESSION_BUS_ADDRESS", &no_bus)
        .env("DBUS_SYSTEM_BUS_ADDRESS", &no_bus)
        .stdin(Stdio::null());
    command
}

fn start_xvfb(dir: &Path) -> Xvfb {
    let mut command = private_command(dir, "Xvfb");
    command
        .args([
            "-displayfd",
            "1",
            "-screen",
            "0",
            "1280x720x24",
            "-nolisten",
            "tcp",
            // A reset would fail whoever connects meanwhile, and undo the take-back.
            "-noreset",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().expect("cannot start Xvfb");
    let stdout = child.stdout.take().unwrap();
    let (said, number) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(stdout).read_line(&mut line);
        let _ = said.send(line);
    });
    let number = number
        .recv_timeout(HANG)
        .expect("Xvfb gave no display number");
    let number: u32 = number.trim().parse().expect("Xvfb gave no display number");
    Xvfb {
        child,
        display: format!(":{number}"),
    }
}

fn under_xvfb_a_trial_of_an_editor_killed_outright_is_settled_by_its_helper() {
    for name in ["DISPLAY", "WAYLAND_DISPLAY"] {
        assert!(
            std::env::var_os(name).is_none(),
            "{name} is set; this test only runs with it unset, so that it cannot reach a real \
             display"
        );
    }
    let mut scene = Scene::new("xvfb");
    let xvfb = start_xvfb(&scene.dir);
    let screen = || {
        X11Backend::connect(Some(&xvfb.display))
            .unwrap()
            .query()
            .unwrap()
    };
    let before = screen();

    let mut editor = private_command(&scene.dir, std::env::current_exe().unwrap());
    editor
        .env(ROLE, "x-editor")
        .env("DISPLAY", &xvfb.display)
        .arg(&scene.dir);
    scene.start(editor, "started");
    assert!(scene.record_left(), "the trial is on");
    // Xvfb cannot show another mode or position: the record says the one before differed
    // in the primary output, so that the layout shown is neither and the helper has to
    // apply the one before again.
    let journal = ApplyJournal::new(scene.dir.join("state"));
    let mut record = journal.read().unwrap().expect("the trial's record");
    for config in record.previous.outputs.values_mut() {
        if let OutputConfig::Enabled(settings) = config {
            settings.primary = !settings.primary;
        }
    }
    journal.write(&record).unwrap();

    scene.kill_editor();

    let until = Instant::now() + HANG;
    while scene.record_left() {
        assert!(
            Instant::now() < until,
            "the helper did not settle the trial"
        );
        thread::sleep(Duration::from_millis(20));
    }
    let until = Instant::now() + HANG;
    let said = loop {
        let said = scene.stderr();
        if said.contains("crabrandr-gui watch-trial:") || Instant::now() >= until {
            break said;
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert!(
        said.contains(
            "crabrandr-gui watch-trial: took the trial back: the layout from before is applied \
             again"
        ),
        "{said}"
    );
    // The layout of the record is on the server: the output primary, and still lit.
    let mut taken_back = before;
    for output in &mut taken_back {
        if let OutputConfig::Enabled(settings) = &mut output.current {
            settings.primary = !settings.primary;
        }
    }
    assert_eq!(screen(), taken_back);
}
