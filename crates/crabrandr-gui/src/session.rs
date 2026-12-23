//! How the GUI applies layouts (R-DMN-7, R-GUI-6): through the daemon when one runs,
//! otherwise with the engine in this process. The choice is [`client::route`]'s and is made
//! again for every apply, because a daemon may start or stop while the window is open.
//!
//! Everything here blocks; the window calls it off the UI thread.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::Context;
use crabrandr::{
    client::{self, ApplyOutcome, Client, Direct, Refused, Route},
    engine::{ApplyRequest, LayoutSource, Settings},
    hooks::{ProcessRunner, SystemRunner},
    lid::LogindLidSource,
    paths,
};
use crabrandr_core::{
    backend::DisplayBackend,
    config::{Config, HooksConfig},
    lid::{LidReading, LidSource},
};
use crabrandr_x11::X11Backend;

/// Opens a connection to the display system.
pub type Connect = Box<dyn Fn() -> anyhow::Result<Box<dyn DisplayBackend>> + Send + Sync>;
/// Reads the lid; `None` when it cannot be read.
pub type Lid = Box<dyn Fn() -> Option<LidReading> + Send + Sync>;
/// Makes what runs the hooks of one apply.
pub type Runner = Box<dyn Fn() -> Box<dyn ProcessRunner> + Send + Sync>;
/// Makes the command that starts the helper of a trial in this process
/// ([`watch`](crate::watch)).
pub type WatcherCommand = Box<dyn Fn() -> std::io::Result<Command> + Send + Sync>;

/// Where an apply would go right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A daemon runs; it applies.
    Daemon,
    /// No daemon runs; the engine runs in this process.
    Direct,
}

/// What an apply needs, whichever way it goes.
pub struct Session {
    /// The daemon's socket; `None` when `XDG_RUNTIME_DIR` gives no place for it.
    pub socket: Option<PathBuf>,
    /// The directory holding `profiles/` and `layouts/`.
    pub store_root: PathBuf,
    /// Where the engine keeps its record of an apply under way.
    pub state_dir: PathBuf,
    /// The user's home directory, where ARandR keeps its scripts; `None` when unknown.
    pub home: Option<PathBuf>,
    pub settings: Settings,
    /// `gui_scale` of the configuration (R-GUI-7).
    pub gui_scale: Option<f64>,
    /// `tray_icon_color` of the configuration (R-TRAY-3).
    pub tray_icon_color: [u8; 3],
    /// The `[hooks]` table of the configuration (R-DMN-4).
    pub hooks: HooksConfig,
    pub connect: Connect,
    pub lid: Lid,
    pub runner: Runner,
    pub watcher: WatcherCommand,
}

impl Session {
    /// The session on the X display, with the user's directories and configuration.
    pub fn from_env() -> anyhow::Result<Self> {
        let session = Self::load(
            paths::config_dir_from_env(),
            paths::state_dir_from_env(),
            paths::socket_path_from_env(),
        )?;
        let home = std::env::var_os("HOME").map(PathBuf::from);
        Ok(Self {
            home: home.filter(|home| home.is_absolute()),
            ..session
        })
    }

    /// [`Session::from_env`] with the places given. A configuration that cannot be loaded is
    /// an error, never replaced by the defaults.
    pub fn load(
        config_dir: Option<PathBuf>,
        state_dir: Option<PathBuf>,
        socket: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        let store_root = config_dir.context("cannot find the config directory: set HOME")?;
        let state_dir = state_dir.context("cannot find the state directory: set HOME")?;
        let config = load_config(&store_root)?;
        let watcher = {
            let (store_root, state_dir) = (store_root.clone(), state_dir.clone());
            Box::new(move || {
                let mut command = Command::new(std::env::current_exe()?);
                command
                    .arg(crate::watch::COMMAND)
                    .arg(&store_root)
                    .arg(&state_dir);
                Ok(command)
            })
        };
        Ok(Self {
            socket,
            settings: Settings::from_config(&config),
            gui_scale: config.gui_scale,
            tray_icon_color: config.tray_icon_color,
            hooks: config.hooks,
            store_root,
            state_dir,
            home: None,
            connect: Box::new(|| {
                // The error's own line says why; its source would repeat it.
                let backend =
                    X11Backend::connect(None).map_err(|error| anyhow::anyhow!("{error}"))?;
                Ok(Box::new(backend) as Box<dyn DisplayBackend>)
            }),
            // Without logind the lid state is unknown, which is not an error.
            lid: Box::new(|| {
                LogindLidSource::connect()
                    .and_then(|source| source.current())
                    .ok()
            }),
            runner: Box::new(|| Box::new(SystemRunner)),
            watcher,
        })
    }

    /// Where an apply would go now. An error when a daemon may run but cannot be used.
    pub fn mode(&self) -> anyhow::Result<Mode> {
        Ok(match self.daemon()? {
            Some(_) => Mode::Daemon,
            None => Mode::Direct,
        })
    }

    /// The daemon, if one runs. An error as for [`mode`](Self::mode).
    pub fn daemon(&self) -> anyhow::Result<Option<Client>> {
        Ok(match client::route(self.socket.as_deref())? {
            Route::Daemon(client) => Some(client),
            Route::Direct => None,
        })
    }

    /// Applies `source` and, with `save`, saves it for the setup (R-PROF-7). A daemon's
    /// refusal is reported with its message alone, which is the engine's own.
    pub fn apply(&self, source: LayoutSource, save: bool) -> anyhow::Result<ApplyOutcome> {
        let mut route = client::route(self.socket.as_deref())?;
        let mut backend = (self.connect)()?;
        let request = ApplyRequest {
            source,
            save,
            lid: (self.lid)(),
            expect: None,
        };
        let direct = Direct {
            backend: backend.as_mut(),
            store_root: &self.store_root,
            state_dir: &self.state_dir,
            settings: self.settings.clone(),
            hooks: &self.hooks,
            runner: (self.runner)(),
        };
        route
            .apply(&request, direct)
            .map_err(|error| match error.downcast_ref::<Refused>() {
                Some(refused) => anyhow::anyhow!(refused.0.message.clone()),
                None => error,
            })
    }
}

fn load_config(store_root: &Path) -> anyhow::Result<Config> {
    Config::load(&store_root.join("config.toml")).context("cannot load config.toml")
}

#[cfg(test)]
pub(crate) mod tests;
