//! Helpers for tests that need a temporary directory or a running daemon.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use crate::daemon::{Events, Server, StartError};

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

/// A daemon on its own thread and runtime. `start` returns once the socket is bound, so
/// clients can connect at once.
pub struct TestDaemon {
    pub events: Events,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    done: mpsc::Receiver<std::io::Result<()>>,
}

impl TestDaemon {
    pub fn start(socket: &Path) -> Result<Self, StartError> {
        Self::start_with_idle_timeout(socket, crate::protocol::IDLE_TIMEOUT)
    }

    pub fn start_with_idle_timeout(
        socket: &Path,
        idle_timeout: Duration,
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
            runtime.block_on(async {
                let server = match Server::bind(&socket) {
                    Ok(server) => server.with_idle_timeout(idle_timeout),
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(server.events()));
                let result = server
                    .serve(async {
                        let _ = stop_rx.await;
                    })
                    .await;
                let _ = done_tx.send(result);
            });
        });
        let events = ready_rx
            .recv_timeout(HANG_GUARD)
            .expect("the daemon thread did not report within the hang guard")?;
        Ok(Self {
            events,
            stop: Some(stop_tx),
            done: done_rx,
        })
    }

    /// Asks the daemon to shut down and waits until it has, socket file removed.
    pub fn stop(mut self) {
        self.stop.take().unwrap().send(()).ok();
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
