use std::{
    io::{self, BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixListener},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use crabrandr::{
    hooks::{CommandSpec, Finish, ProcessResult},
    protocol::{
        ApplyResult, Call, ErrorBody, ErrorCode, HelloResult, PROTOCOL_VERSION, Request, Response,
    },
};
use crabrandr_core::{
    backend::fake::FakeDisplay,
    identity::identify,
    model::{
        Connection, ConnectorName, Layout, Mode as VideoMode, Output, OutputConfig, OutputSettings,
        Position,
    },
};

use super::*;

/// A directory of mode 700, removed on drop.
pub(crate) struct TempDir(PathBuf);

impl TempDir {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "cg-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn settings_at(x: i32) -> OutputConfig {
    OutputConfig::Enabled(OutputSettings {
        mode: video_mode().into(),
        position: Position { x, y: 0 },
        rotation: Default::default(),
        reflection: Default::default(),
        scale: Default::default(),
        primary: true,
    })
}

fn video_mode() -> VideoMode {
    VideoMode {
        width: 1920,
        height: 1080,
        refresh: None,
        interlaced: false,
    }
}

/// One monitor on `DP-1`, on at 0,0.
fn display() -> FakeDisplay {
    FakeDisplay::new([Output {
        connector: ConnectorName::new("DP-1"),
        connection: Connection::Connected,
        modes: vec![video_mode()],
        preferred_mode: Some(video_mode()),
        current: settings_at(0),
        edid: None,
    }])
}

/// A layout that moves that monitor to x = 100.
pub(crate) fn moved() -> LayoutSource {
    let connector = ConnectorName::new("DP-1");
    let monitor = identify(&connector, None, Some(&video_mode()), false).id;
    LayoutSource::Layout(Layout {
        outputs: [(monitor, settings_at(100))].into(),
    })
}

/// Records the commands it is handed and runs none of them.
struct RecordingRunner(Arc<Mutex<Vec<CommandSpec>>>);

impl ProcessRunner for RecordingRunner {
    fn run(&self, spec: &CommandSpec, _: Duration) -> io::Result<ProcessResult> {
        self.0.lock().unwrap().push(spec.clone());
        Ok(ProcessResult {
            finish: Finish::Exited(Some(0)),
            stdout: Vec::new(),
            stderr: Vec::new(),
            truncated: false,
        })
    }
}

pub(crate) struct Harness {
    pub(crate) dir: TempDir,
    pub(crate) session: Session,
    pub(crate) display: FakeDisplay,
    hooks_run: Arc<Mutex<Vec<CommandSpec>>>,
}

/// A session on a fake display, with its socket, store and state in a private directory.
pub(crate) fn harness() -> Harness {
    let dir = TempDir::new();
    let display = display();
    let hooks_run = Arc::new(Mutex::new(Vec::new()));
    let (backend, recorded) = (display.clone(), hooks_run.clone());
    let session = Session {
        socket: Some(dir.path().join("crabrandr.sock")),
        store_root: dir.path().join("config"),
        state_dir: dir.path().join("state"),
        home: Some(dir.path().join("home")),
        settings: Settings::default(),
        gui_scale: None,
        tray_icon_color: crabrandr_core::config::DEFAULT_TRAY_ICON_COLOR,
        hooks: HooksConfig {
            pre_apply: vec!["before-apply".to_owned()],
            post_apply: Vec::new(),
            hook_timeout_s: 5,
        },
        connect: Box::new(move || Ok(Box::new(backend.backend()))),
        lid: Box::new(|| None),
        runner: Box::new(move || Box::new(RecordingRunner(recorded.clone()))),
        watcher: idle_watcher(),
    };
    Harness {
        dir,
        session,
        display,
        hooks_run,
    }
}

/// A helper for a trial in this process that gets ready and then does nothing, however
/// its input ends: the tests that use it look at the trial in this process alone.
pub(crate) fn idle_watcher() -> WatcherCommand {
    Box::new(|| {
        let mut command = std::process::Command::new("sh");
        command.args([
            "-c",
            &format!("echo '{}' && exec cat >/dev/null", crate::watch::READY),
        ]);
        Ok(command)
    })
}

/// A stand-in daemon: answers `hello`, and `apply` with `refusal` or success. Returns the
/// calls it receives.
pub(crate) fn fake_daemon(socket: &Path, refusal: Option<&'static str>) -> Arc<Mutex<Vec<Call>>> {
    let listener = UnixListener::bind(socket).unwrap();
    // As the daemon does once it listens: that is what tells a window that it can connect
    // (`crate::daemon`). When the file appears it may be too early.
    std::fs::set_permissions(socket, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            for line in BufReader::new(stream.try_clone().unwrap()).lines() {
                let request: Request = serde_json::from_str(&line.unwrap()).unwrap();
                let response = match (&request.call, refusal) {
                    (Call::Hello(_), _) => Response::ok(
                        request.id,
                        &HelloResult {
                            version: PROTOCOL_VERSION,
                            daemon: "test".to_owned(),
                            apply_bound_ms: None,
                        },
                    ),
                    (Call::Apply(_), Some(message)) => Response::Err {
                        id: Some(request.id),
                        error: ErrorBody {
                            code: ErrorCode::ApplyFailed,
                            message: message.to_owned(),
                            data: None,
                        },
                    },
                    _ => Response::ok(
                        request.id,
                        &ApplyResult {
                            fingerprint: Some("from-the-daemon".to_owned()),
                            ..ApplyResult::default()
                        },
                    ),
                };
                seen.lock().unwrap().push(request.call);
                let mut line = serde_json::to_vec(&response).unwrap();
                line.push(b'\n');
                stream.write_all(&line).unwrap();
            }
        }
    });
    calls
}

/// Without it a window that looks before the fake listens would never look again, and the
/// tests of that would fail now and then.
#[test]
fn the_fake_daemon_sets_the_mode_of_its_socket_as_the_daemon_does() {
    use std::os::unix::fs::PermissionsExt;
    let h = harness();
    let socket = h.session.socket.as_deref().unwrap();
    fake_daemon(socket, None);
    let mode = std::fs::metadata(socket).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn without_a_daemon_the_engine_applies_in_this_process() {
    let h = harness();
    assert_eq!(h.session.mode().unwrap(), Mode::Direct);

    h.session.apply(moved(), false).unwrap();

    let applied = h.display.applied();
    assert_eq!(applied.len(), 1);
    assert_eq!(
        applied[0].outputs[&ConnectorName::new("DP-1")],
        settings_at(100)
    );
    assert_eq!(h.hooks_run.lock().unwrap().len(), 1);
}

#[test]
fn without_a_place_for_a_socket_the_engine_applies_in_this_process() {
    let mut h = harness();
    h.session.socket = None;
    assert_eq!(h.session.mode().unwrap(), Mode::Direct);
    h.session.apply(moved(), false).unwrap();
    assert_eq!(h.display.applied().len(), 1);
}

#[test]
fn with_a_daemon_the_apply_goes_to_it() {
    let h = harness();
    let calls = fake_daemon(h.session.socket.as_deref().unwrap(), None);
    assert_eq!(h.session.mode().unwrap(), Mode::Daemon);

    let outcome = h.session.apply(moved(), false).unwrap();

    assert_eq!(outcome.fingerprint, "from-the-daemon");
    assert!(
        matches!(calls.lock().unwrap().last(), Some(Call::Apply(params)) if !params.save),
        "{calls:?}"
    );
    assert!(h.display.applied().is_empty());
    assert!(h.hooks_run.lock().unwrap().is_empty());
}

#[test]
fn the_choice_is_made_again_for_every_apply() {
    let h = harness();
    h.session.apply(moved(), false).unwrap();
    let calls = fake_daemon(h.session.socket.as_deref().unwrap(), None);

    h.session.apply(moved(), false).unwrap();

    assert_eq!(h.display.applied().len(), 1);
    assert!(matches!(calls.lock().unwrap().last(), Some(Call::Apply(_))));
}

#[test]
fn a_refusal_by_the_daemon_is_its_message() {
    let h = harness();
    fake_daemon(h.session.socket.as_deref().unwrap(), Some("no such mode"));
    let error = h.session.apply(moved(), false).unwrap_err();
    assert_eq!(format!("{error:#}"), "no such mode");
}

#[test]
fn a_daemon_that_cannot_be_used_is_not_bypassed() {
    let h = harness();
    // Others can enter the socket's directory, so nobody may be trusted on the socket.
    std::fs::set_permissions(h.dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(h.session.mode().is_err());
    assert!(h.session.apply(moved(), false).is_err());
    assert!(h.display.applied().is_empty());
}

#[test]
fn load_takes_settings_and_hooks_from_the_configuration() {
    let dir = TempDir::new();
    std::fs::write(
        dir.path().join("config.toml"),
        "auto_save = false\nlid_aware = false\n[hooks]\npost_apply = [\"after\"]\n",
    )
    .unwrap();
    let session = Session::load(
        Some(dir.path().to_owned()),
        Some(dir.path().join("state")),
        None,
    )
    .unwrap();
    assert!(!session.settings.auto_save);
    assert!(!session.settings.lid_aware);
    assert_eq!(session.hooks.post_apply, ["after"]);
    assert_eq!(session.store_root, dir.path());
}

#[test]
fn load_takes_the_gui_scale_from_the_configuration() {
    let dir = TempDir::new();
    let load = |text: &str| {
        std::fs::write(dir.path().join("config.toml"), text).unwrap();
        Session::load(
            Some(dir.path().to_owned()),
            Some(dir.path().join("state")),
            None,
        )
    };
    assert_eq!(load("").unwrap().gui_scale, None);
    assert_eq!(load("gui_scale = 1.5\n").unwrap().gui_scale, Some(1.5));
    assert!(load("gui_scale = 9\n").is_err());
}

#[test]
fn load_refuses_a_broken_configuration_and_missing_directories() {
    let dir = TempDir::new();
    let here = || Some(dir.path().to_owned());
    assert!(Session::load(None, here(), None).is_err());
    assert!(Session::load(here(), None, None).is_err());
    std::fs::write(dir.path().join("config.toml"), "auto_save = ").unwrap();
    let error = Session::load(here(), here(), None).err().unwrap();
    assert!(format!("{error:#}").contains("config.toml"), "{error:#}");
}
