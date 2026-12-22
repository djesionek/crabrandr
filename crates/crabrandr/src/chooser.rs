//! Starting the chooser (R-CHO-3): the popup is `crabrandr-gui chooser`, a program of its
//! own. `crabrandr chooser` becomes it ([`exec`]); the daemon starts it beside itself
//! ([`SystemChooser`], R-DMN-2).

use std::{
    ffi::{OsStr, OsString},
    fmt, fs,
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Mutex,
};

use tokio::sync::oneshot;

/// The graphical program's file name.
const GUI: &str = "crabrandr-gui";
/// Its argument for the popup.
const ARGUMENT: &str = "chooser";

/// The graphical program: the one installed beside this program, else the one on `PATH`.
pub fn gui_program() -> PathBuf {
    std::env::current_exe()
        .ok()
        .map(|exe| exe.with_file_name(GUI))
        .filter(|beside| beside.is_file())
        .unwrap_or_else(|| PathBuf::from(GUI))
}

/// Puts what follows it in a systemd scope of its own, outside the daemon's service: the
/// same process, with the same environment.
const SCOPE: [&str; 6] = [
    "systemd-run",
    "--user",
    "--scope",
    "--collect",
    "--quiet",
    "--",
];

/// Whether `cgroup` (the text of `/proc/self/cgroup`) is that of a service of the user's
/// systemd, which takes every process of the service with it when it stops.
fn in_user_service(cgroup: &str) -> bool {
    cgroup
        .lines()
        .filter_map(|line| {
            let (_, rest) = line.split_once(':')?;
            let (controller, path) = rest.split_once(':')?;
            matches!(controller, "" | "name=systemd").then_some(path)
        })
        .any(|path| path.contains("/user@") && path.ends_with(".service"))
}

/// The file `program` stands for, looked up in `path` when it is a bare name.
fn find_program(program: &Path, path: Option<&OsStr>) -> Option<PathBuf> {
    let runs = |file: &Path| {
        fs::metadata(file)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    if program.components().count() > 1 {
        return runs(program).then(|| program.to_owned());
    }
    std::env::split_paths(path?)
        .map(|dir| dir.join(program))
        .find(|file| runs(file))
}

/// What the chooser of a daemon in `cgroup` is started through; empty for directly.
fn wrapper_for(cgroup: &str, path: Option<&OsStr>) -> Vec<OsString> {
    if !in_user_service(cgroup) {
        return Vec::new();
    }
    if find_program(Path::new(SCOPE[0]), path).is_none() {
        tracing::warn!(
            "systemd-run is not found: the chooser closes when the daemon's service stops"
        );
        return Vec::new();
    }
    SCOPE.iter().map(Into::into).collect()
}

/// What a long-lived program of the daemon's session starts a window through, so that the
/// window outlives the daemon's service; empty for directly.
pub fn scope_wrapper() -> Vec<OsString> {
    let cgroup = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    wrapper_for(&cgroup, std::env::var_os("PATH").as_deref())
}

/// Starts the tray icon (`crabrandr-gui tray`, R-TRAY-1) on the session's display and does
/// not wait for it. Under the systemd unit it stays in the daemon's service and ends with it;
/// started any other way it is not tied to the daemon and outlives it. Without a display
/// there is nothing to start; one that runs already makes the new one leave.
pub fn start_tray(enabled: bool) {
    let display = std::env::var_os("DISPLAY");
    let Some(mut command) = tray_command(enabled, gui_program(), display) else {
        return;
    };
    match command.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || match child.wait() {
                Ok(status) if !status.success() => {
                    tracing::warn!(%status, "the tray icon stopped");
                }
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "cannot wait for the tray icon"),
            });
        }
        Err(error) => tracing::warn!(%error, "cannot start the tray icon"),
    }
}

fn tray_command(enabled: bool, program: PathBuf, display: Option<OsString>) -> Option<Command> {
    // `tray = false` (R-TRAY-2) starts nothing.
    let display = display.filter(|display| enabled && !display.is_empty())?;
    let mut command = Command::new(program);
    command
        .arg("tray")
        .env("DISPLAY", display)
        // Its windows belong on the X display, as the chooser's do.
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .stdin(Stdio::null())
        // What stops the daemon from a terminal does not take the icon with it.
        .process_group(0);
    Some(command)
}

/// Becomes the chooser: its exit status and its error line are the command's. Returns only
/// when it cannot be started.
pub fn exec() -> anyhow::Error {
    let program = gui_program();
    let error = Command::new(&program).arg(ARGUMENT).exec();
    anyhow::anyhow!("cannot start {}: {error}", program.display())
}

/// A chooser that was opened.
#[derive(Debug)]
pub struct Opened(oneshot::Receiver<()>);

impl Opened {
    /// A chooser whose end [`closed`](Self::closed) tells once the sender is used; a dropped
    /// sender stands for any other end.
    pub fn new(ended: oneshot::Receiver<()>) -> Self {
        Self(ended)
    }

    /// Waits for its end. Whether the user ended it: closed it, or made a choice in it that
    /// was carried out. `false` when it failed, was killed, or was closed for the next one.
    /// Dropping the future loses nothing; not to be called again once it returned.
    pub async fn closed(&mut self) -> bool {
        (&mut self.0).await.is_ok()
    }
}

/// Opens the chooser for the daemon. Behind a trait so that tests start no program.
pub trait OpenChooser: Send + Sync + fmt::Debug {
    /// Opens the chooser without waiting for it. A chooser opened before that still runs
    /// is closed: the setup changed since. `Err` says why none can be opened.
    fn open(&self) -> Result<Opened, String>;
}

/// The chooser as a process of the daemon's session. Needs a tokio runtime, which reaps it.
#[derive(Debug)]
pub struct SystemChooser {
    program: PathBuf,
    args: Vec<OsString>,
    /// The session's `DISPLAY`; without one there is nowhere to open a window.
    display: Option<OsString>,
    /// The command the program is started through; empty for directly.
    wrapper: Vec<OsString>,
    /// Closes the chooser opened last.
    last: Mutex<Option<oneshot::Sender<()>>>,
}

impl SystemChooser {
    /// The installed graphical program on the display of this process's environment, which
    /// it inherits whole (`XAUTHORITY`, the runtime directory of the daemon's socket). A
    /// daemon that is a systemd user service starts it in a scope of its own.
    pub fn from_env() -> Self {
        let cgroup = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        Self::installed(
            &cgroup,
            std::env::var_os("PATH").as_deref(),
            std::env::var_os("DISPLAY"),
        )
    }

    fn installed(cgroup: &str, path: Option<&OsStr>, display: Option<OsString>) -> Self {
        Self::new(gui_program(), vec![ARGUMENT.into()], display).through(wrapper_for(cgroup, path))
    }

    /// Runs `program` with `args` on `display`.
    pub fn new(program: PathBuf, args: Vec<OsString>, display: Option<OsString>) -> Self {
        Self {
            program,
            args,
            display: display.filter(|display| !display.is_empty()),
            wrapper: Vec::new(),
            last: Mutex::new(None),
        }
    }

    /// Starts the program through `wrapper`, a command that becomes what follows it.
    pub fn through(mut self, wrapper: Vec<OsString>) -> Self {
        self.wrapper = wrapper;
        self
    }

    fn command(&self) -> Result<Command, String> {
        let Some(display) = &self.display else {
            return Err("there is no display (DISPLAY is not set)".to_owned());
        };
        let mut command = match self.wrapper.split_first() {
            None => Command::new(&self.program),
            Some((wrapper, options)) => {
                // The wrapper starts whatever it is given, and a missing program would
                // only be its failure, later: say it now.
                let path = std::env::var_os("PATH");
                let program = find_program(&self.program, path.as_deref())
                    .ok_or_else(|| format!("cannot start {}: not found", self.program.display()))?;
                let mut command = Command::new(wrapper);
                command.args(options).arg(program);
                command
            }
        };
        command
            .args(&self.args)
            .env("DISPLAY", display)
            // The window belongs on the X display the daemon manages.
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .stdin(Stdio::null())
            // What stops the daemon from a terminal does not take the window with it.
            .process_group(0);
        Ok(command)
    }
}

impl OpenChooser for SystemChooser {
    fn open(&self) -> Result<Opened, String> {
        let mut child = tokio::process::Command::from(self.command()?)
            .spawn()
            .map_err(|error| format!("cannot start {}: {error}", self.program.display()))?;
        let (close, closed) = oneshot::channel();
        if let Some(previous) = self.last.lock().unwrap().replace(close) {
            // Fails when that one is gone already.
            let _ = previous.send(());
        }
        let (ended, end) = oneshot::channel();
        tokio::spawn(async move {
            tokio::select! {
                // A dropped sender (the daemon is exiting) is no request to close.
                Ok(()) = closed => {
                    if let Err(error) = child.start_kill() {
                        tracing::warn!(%error, "cannot close the earlier chooser");
                    }
                }
                status = child.wait() => {
                    // What it, or the wrapper before it, had to say is on stderr.
                    match status {
                        Ok(status) if !status.success() => {
                            tracing::warn!(%status, "the chooser failed");
                        }
                        Ok(_) => {
                            // The daemon may not want to know any more.
                            let _ = ended.send(());
                        }
                        Err(error) => tracing::warn!(%error, "cannot wait for the chooser"),
                    }
                    return;
                }
            }
            let _ = child.wait().await;
        });
        Ok(Opened::new(end))
    }
}

#[cfg(test)]
mod tests;
