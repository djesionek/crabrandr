//! Starting the chooser (R-CHO-3): the popup is `crabrandr-gui chooser`, a program of its
//! own. `crabrandr chooser` becomes it ([`exec`]); the daemon starts it beside itself
//! ([`SystemChooser`], R-DMN-2).

use std::{
    ffi::OsString,
    fmt,
    os::unix::process::CommandExt,
    path::PathBuf,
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

/// Becomes the chooser: its exit status and its error line are the command's. Returns only
/// when it cannot be started.
pub fn exec() -> anyhow::Error {
    let program = gui_program();
    let error = Command::new(&program).arg(ARGUMENT).exec();
    anyhow::anyhow!("cannot start {}: {error}", program.display())
}

/// Opens the chooser for the daemon. Behind a trait so that tests start no program.
pub trait OpenChooser: Send + Sync + fmt::Debug {
    /// Opens the chooser without waiting for it. A chooser opened before that still runs
    /// is closed: it lists a setup that is gone. `Err` says why none can be opened.
    fn open(&self) -> Result<(), String>;
}

/// The chooser as a process of the daemon's session. Needs a tokio runtime, which reaps it.
#[derive(Debug)]
pub struct SystemChooser {
    program: PathBuf,
    args: Vec<OsString>,
    /// The session's `DISPLAY`; without one there is nowhere to open a window.
    display: Option<OsString>,
    /// Closes the chooser opened last.
    last: Mutex<Option<oneshot::Sender<()>>>,
}

impl SystemChooser {
    /// The installed graphical program on the display of this process's environment, which
    /// it inherits whole (`XAUTHORITY`, the runtime directory of the daemon's socket).
    pub fn from_env() -> Self {
        Self::new(
            gui_program(),
            vec![ARGUMENT.into()],
            std::env::var_os("DISPLAY"),
        )
    }

    /// Runs `program` with `args` on `display`.
    pub fn new(program: PathBuf, args: Vec<OsString>, display: Option<OsString>) -> Self {
        Self {
            program,
            args,
            display: display.filter(|display| !display.is_empty()),
            last: Mutex::new(None),
        }
    }

    fn command(&self) -> Result<Command, String> {
        let Some(display) = &self.display else {
            return Err("there is no display (DISPLAY is not set)".to_owned());
        };
        let mut command = Command::new(&self.program);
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
    fn open(&self) -> Result<(), String> {
        let mut child = tokio::process::Command::from(self.command()?)
            .spawn()
            .map_err(|error| format!("cannot start {}: {error}", self.program.display()))?;
        let (close, closed) = oneshot::channel();
        if let Some(previous) = self.last.lock().unwrap().replace(close) {
            // Fails when that one is gone already.
            let _ = previous.send(());
        }
        tokio::spawn(async move {
            tokio::select! {
                // A dropped sender (the daemon is exiting) is no request to close.
                Ok(()) = closed => {
                    if let Err(error) = child.start_kill() {
                        tracing::warn!(%error, "cannot close the earlier chooser");
                    }
                }
                _ = child.wait() => return,
            }
            let _ = child.wait().await;
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests;
