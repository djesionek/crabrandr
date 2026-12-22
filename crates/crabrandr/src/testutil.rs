//! Helpers for tests that need a temporary directory or a running daemon.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use crabrandr_core::{
    backend::fake::FakeDisplay,
    identity::identify,
    model::{
        Connection, ConnectorName, Edid, Layout, Mode, MonitorId, Output, OutputConfig,
        OutputSettings, Position, RefreshRate, ResolvedLayout,
    },
};

use tracing::{Dispatch, dispatcher::DefaultGuard};

use crate::{
    daemon::{DisplayConfig, Events, MatchConfig, PauseState, Server, StartError, run_server},
    engine::Settings,
    hooks::{CommandSpec, Finish, ProcessResult, ProcessRunner},
};

/// Longest a test waits for the daemon thread. Only a hang guard: a healthy run takes
/// milliseconds, a starved machine may take far longer.
pub const HANG_GUARD: Duration = Duration::from_secs(60);

pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "crabrandr-daemon-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        // The daemon refuses a runtime directory that others can enter.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        Self(dir)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn socket(&self) -> PathBuf {
        self.0.join("crabrandr.sock")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Sends what this thread logs to `subscriber` while the guard lives.
///
/// Every test that reads the log captures it with this. `tracing` remembers for the whole
/// process whether a log line is wanted. With a single dispatcher it asks only the thread
/// that reaches the line first, and if that is another test's, which wants none, the line
/// is lost here too. So a second dispatcher that wants every line stays for good.
pub fn capture_log(subscriber: impl Into<Dispatch>) -> DefaultGuard {
    static OTHER: OnceLock<Dispatch> = OnceLock::new();
    OTHER.get_or_init(|| {
        Dispatch::new(
            tracing_subscriber::fmt()
                .with_writer(std::io::sink)
                .with_max_level(tracing::Level::TRACE)
                .finish(),
        )
    });
    tracing::dispatcher::set_default(&subscriber.into())
}

/// A daemon on its own thread and runtime. `start` returns once the socket is bound, so
/// clients can connect at once.
pub struct TestDaemon {
    pub events: Events,
    pub pause: PauseState,
    /// Stands for a second signal to the daemon.
    pub abandon: Arc<tokio::sync::Notify>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    done: mpsc::Receiver<std::io::Result<()>>,
}

impl TestDaemon {
    pub fn start(socket: &Path) -> Result<Self, StartError> {
        Self::start_with(socket, None, None, None)
    }

    /// A daemon that applies to the display `display` connects to.
    pub fn start_with_display(socket: &Path, display: DisplayConfig) -> Result<Self, StartError> {
        Self::start_with(socket, Some(display), None, None)
    }

    /// A daemon that applies to `display` and runs the match-and-apply loop, as
    /// `crabrandr daemon` does.
    pub fn start_matching(
        socket: &Path,
        display: DisplayConfig,
        matching: MatchConfig,
    ) -> Result<Self, StartError> {
        Self::start_with(socket, Some(display), Some(matching), None)
    }

    /// A daemon with a display that waits only `wait` for a running apply when stopped.
    pub fn start_with_shutdown_wait(
        socket: &Path,
        display: DisplayConfig,
        wait: Duration,
    ) -> Result<Self, StartError> {
        Self::start_with(socket, Some(display), None, Some(wait))
    }

    fn start_with(
        socket: &Path,
        display: Option<DisplayConfig>,
        matching: Option<MatchConfig>,
        shutdown_wait: Option<Duration>,
    ) -> Result<Self, StartError> {
        let socket = socket.to_owned();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let mut server = match runtime.block_on(async { Server::bind(&socket) }) {
                Ok(server) => server,
                Err(error) => {
                    let _ = ready_tx.send(Err(error));
                    return;
                }
            };
            if let Some(wait) = shutdown_wait {
                server.set_shutdown_wait(wait);
            }
            let shutdown = async {
                let _ = stop_rx.await;
            };
            let ready = |server: &Server| {
                let _ = ready_tx.send(Ok((
                    server.events(),
                    server.pause_state(),
                    server.abandon_handle(),
                )));
            };
            let result = runtime
                .block_on(run_server(server, display, matching, shutdown, ready))
                .map(|stopped| stopped.shut_down(runtime));
            let _ = done_tx.send(result);
        });
        let (events, pause, abandon) = ready_rx
            .recv_timeout(HANG_GUARD)
            .expect("the daemon thread did not report within the hang guard")?;
        Ok(Self {
            events,
            pause,
            abandon,
            stop: Some(stop_tx),
            done: done_rx,
        })
    }

    /// Asks the daemon to shut down, without waiting for it.
    pub fn begin_stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }

    /// Whether the daemon has finished shutting down.
    pub fn stopped(&self) -> bool {
        match self.done.try_recv() {
            Ok(result) => {
                result.expect("serve failed");
                true
            }
            Err(mpsc::TryRecvError::Empty) => false,
            Err(mpsc::TryRecvError::Disconnected) => panic!("the daemon thread is gone"),
        }
    }

    /// Asks the daemon to shut down and waits until it has, socket file removed.
    pub fn stop(mut self) {
        self.begin_stop();
        self.done
            .recv_timeout(HANG_GUARD)
            .expect("the daemon did not stop within the hang guard")
            .expect("serve failed");
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

/// A valid EDID base block whose bytes differ per `seed`.
pub fn edid(seed: u8) -> Edid {
    let mut b = vec![0u8; 128];
    b[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
    b[8] = 0x10;
    b[9] = 0xac;
    b[12] = seed;
    Edid::new(b)
}

pub fn mode(width: u32, height: u32) -> Mode {
    Mode {
        width,
        height,
        refresh: RefreshRate::from_millihertz(60_000),
        interlaced: false,
    }
}

/// 1920x1080 at `x`, 0.
pub fn enabled(x: i32, primary: bool) -> OutputConfig {
    OutputConfig::Enabled(OutputSettings {
        mode: mode(1920, 1080).into(),
        position: Position { x, y: 0 },
        rotation: Default::default(),
        reflection: Default::default(),
        scale: Default::default(),
        primary,
    })
}

fn output(name: &str, edid: Option<Edid>, current: OutputConfig) -> Output {
    Output {
        connector: ConnectorName::new(name),
        connection: Connection::Connected,
        modes: vec![mode(1280, 720), mode(1920, 1080)],
        preferred_mode: Some(mode(1920, 1080)),
        current,
        edid,
    }
}

/// Laptop panel `eDP-1` alone on, external monitor `DP-1` connected but off.
pub fn laptop_only() -> FakeDisplay {
    FakeDisplay::new([
        output("eDP-1", None, enabled(0, true)),
        output("DP-1", Some(edid(1)), OutputConfig::Disabled),
    ])
}

/// The monitor on `DP-1` in [`laptop_only`].
pub fn external_monitor() -> MonitorId {
    identify(
        &ConnectorName::new("DP-1"),
        Some(&edid(1)),
        Some(&mode(1920, 1080)),
        false,
    )
    .id
}

/// Panel left, external monitor right and primary.
pub fn extended() -> Layout {
    Layout {
        outputs: [
            (MonitorId::Internal, enabled(0, false)),
            (external_monitor(), enabled(1920, true)),
        ]
        .into(),
    }
}

/// What [`laptop_only`] shows at first.
pub fn laptop_resolved() -> ResolvedLayout {
    ResolvedLayout {
        outputs: [
            (ConnectorName::new("eDP-1"), enabled(0, true)),
            (ConnectorName::new("DP-1"), OutputConfig::Disabled),
        ]
        .into(),
    }
}

/// [`extended`] on [`laptop_only`].
pub fn extended_resolved() -> ResolvedLayout {
    ResolvedLayout {
        outputs: [
            (ConnectorName::new("eDP-1"), enabled(0, false)),
            (ConnectorName::new("DP-1"), enabled(1920, true)),
        ]
        .into(),
    }
}

/// A [`ProcessRunner`] that starts nothing: it records the program and `CRABRANDR_HOOK` of
/// every hook, and reports each as exited with 0.
#[derive(Clone, Default)]
pub struct HookRecorder(pub Arc<Mutex<Vec<(String, String)>>>);

impl HookRecorder {
    /// The hooks run so far, as (program, `CRABRANDR_HOOK`).
    pub fn calls(&self) -> Vec<(String, String)> {
        self.0.lock().unwrap().clone()
    }
}

impl ProcessRunner for HookRecorder {
    fn run(&self, spec: &CommandSpec, _timeout: Duration) -> std::io::Result<ProcessResult> {
        self.0
            .lock()
            .unwrap()
            .push((spec.program.clone(), spec.env["CRABRANDR_HOOK"].clone()));
        Ok(ProcessResult {
            finish: Finish::Exited(Some(0)),
            stdout: Vec::new(),
            stderr: Vec::new(),
            truncated: false,
        })
    }
}

/// A daemon display on `display`, with the store and state directories inside `dir`, the
/// lid open, default settings and no hooks. Every connection is a new backend of the same
/// display.
pub fn display_config(dir: &Path, display: &FakeDisplay) -> DisplayConfig {
    let display = display.clone();
    DisplayConfig {
        store_root: dir.join("config"),
        state_dir: dir.join("state"),
        settings: Settings::default(),
        hooks: crabrandr_core::config::Config::default().hooks,
        runner: Box::new(HookRecorder::default()),
        connect: Box::new(move || Ok(Box::new(display.backend()))),
        lid: Box::new(|| {
            Some(crabrandr_core::lid::LidReading::Lid(
                crabrandr_core::lid::LidState::Open,
            ))
        }),
        notices: Default::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Set in the environment of the re-run test binary.
    const MARKER: &str = "CRABRANDR_TESTUTIL_LOG_HELPER";

    fn say() {
        tracing::warn!("said");
    }

    /// Runs again in a process of its own: here a capture of another test could hide the
    /// fault.
    #[test]
    fn a_line_another_thread_reached_first_is_captured() {
        if std::env::var_os(MARKER).is_none() {
            let name = "testutil::tests::a_line_another_thread_reached_first_is_captured";
            let run = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name])
                .env(MARKER, "1")
                .output()
                .unwrap();
            let out = String::from_utf8_lossy(&run.stdout);
            assert!(run.status.success() && out.contains("1 passed"), "{out}");
            return;
        }
        let (sender, lines) = mpsc::channel::<()>();
        let _guard = capture_log(
            tracing_subscriber::fmt()
                .with_writer(move || {
                    sender.send(()).unwrap();
                    std::io::sink()
                })
                .finish(),
        );
        thread::spawn(say).join().unwrap();
        assert!(lines.try_recv().is_err(), "another thread's line");
        say();
        lines.try_recv().expect("this thread's line was lost");
    }
}
