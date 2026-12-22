//! The tray icon and its menu (R-TRAY-1, R-TRAY-2): `crabrandr-gui tray`, a process of its
//! own that the daemon starts. It speaks XEmbed (the freedesktop System Tray protocol),
//! which i3bar takes, and draws its own menu (SPEC §8 Q1).
//!
//! A right click on the icon opens the menu, a left click the chooser (R-CHO-3). Layouts
//! are applied as the chooser applies them, and the daemon is paused and resumed as the
//! CLI does it.
//!
//! [`menu`] holds the entries and their placement, [`dock`] the docking decisions, [`icon`]
//! the hand-drawn icon and [`render`] the drawing of the menu; none of them needs a display.

pub mod dock;
pub mod icon;
pub mod menu;
pub mod render;
mod x11;

use std::{
    ffi::OsString,
    path::PathBuf,
    process::{Command, Stdio},
    sync::Arc,
    thread::{self, JoinHandle},
};

use anyhow::Context;
use crabrandr::client::{self, Route};
use crabrandr_core::{config::Config, model::Fingerprint};

use crate::{
    chooser::{self, Choices},
    session::Session,
};
use menu::{Action, Daemon};

/// What the menu is made from, read when it is opened.
#[derive(Debug, Clone)]
pub struct Listing {
    pub choices: Result<Choices, String>,
    pub daemon: Daemon,
}

impl Listing {
    pub fn read(session: &Session) -> Self {
        Self {
            choices: chooser::choices(session).map_err(|error| format!("{error:#}")),
            daemon: daemon_state(session),
        }
    }

    /// The setup the list was made for.
    pub fn setup(&self) -> Option<Fingerprint> {
        self.choices.as_ref().ok().map(|c| c.setup.clone())
    }
}

fn daemon_state(session: &Session) -> Daemon {
    let status = || match client::route(session.socket.as_deref())? {
        Route::Daemon(mut client) => client.status().map(Some),
        Route::Direct => Ok(None),
    };
    match status() {
        Ok(Some(status)) => Daemon::Running {
            paused: status.paused,
        },
        Ok(None) => Daemon::Absent,
        Err(error) => {
            eprintln!("crabrandr-gui: cannot ask the daemon: {error:#}");
            Daemon::Absent
        }
    }
}

/// Carries out an entry that talks to the display or the daemon; the warnings on success.
/// [`Action::OpenEditor`] starts a program instead ([`Programs`]).
pub fn perform(
    session: &Session,
    action: &Action,
    setup: Option<&Fingerprint>,
) -> Result<Vec<String>, String> {
    let done = || -> anyhow::Result<Vec<String>> {
        match action {
            Action::Apply(item) => {
                let setup = setup.context("the setup is unknown")?;
                Ok(chooser::apply_listed(session, item, setup)?.warnings)
            }
            Action::SetPaused(paused) => {
                let Route::Daemon(mut client) = client::route(session.socket.as_deref())? else {
                    anyhow::bail!("no daemon is running");
                };
                if *paused {
                    client.pause()?;
                } else {
                    client.resume()?;
                }
                Ok(Vec::new())
            }
            Action::OpenEditor => anyhow::bail!("the editor is not opened here"),
        }
    };
    done().map_err(|error| format!("{error:#}"))
}

/// The windows the tray opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Program {
    Editor,
    Chooser,
}

/// Starts the editor and the chooser, one of each at most.
#[derive(Debug)]
pub struct Programs {
    /// `crabrandr-gui`.
    program: PathBuf,
    /// The command it is started through ([`crabrandr::chooser::scope_wrapper`]).
    wrapper: Vec<OsString>,
    editor: Option<Started>,
    chooser: Option<Started>,
}

/// A program that was started. A thread waits for it, so that it is reaped as soon as it
/// ends and not left a zombie until something is opened again.
#[derive(Debug)]
struct Started {
    #[cfg(test)]
    pid: u32,
    reaper: JoinHandle<()>,
}

impl Started {
    fn runs(&self) -> bool {
        !self.reaper.is_finished()
    }
}

impl Programs {
    pub fn new(program: PathBuf, wrapper: Vec<OsString>) -> Self {
        Self {
            program,
            wrapper,
            editor: None,
            chooser: None,
        }
    }

    /// Starts `what`, unless the one started before still runs.
    pub fn open(&mut self, what: Program) -> Result<(), String> {
        let (child, args, name) = match what {
            Program::Editor => (&mut self.editor, &[][..], "editor"),
            Program::Chooser => (&mut self.chooser, &["chooser"][..], "chooser"),
        };
        if child.as_ref().is_some_and(Started::runs) {
            return Ok(());
        }
        let mut command = match self.wrapper.split_first() {
            None => Command::new(&self.program),
            Some((wrapper, options)) => {
                let mut command = Command::new(wrapper);
                command.args(options).arg(&self.program);
                command
            }
        };
        let mut started = command
            .args(args)
            .stdin(Stdio::null())
            .spawn()
            .map_err(|error| format!("cannot start the {name}: {error}"))?;
        *child = Some(Started {
            #[cfg(test)]
            pid: started.id(),
            reaper: thread::spawn(move || {
                // Fails only if it was waited for already, and nobody else does.
                let _ = started.wait();
            }),
        });
        Ok(())
    }
}

/// Puts the icon into the tray and serves it until the display goes away. With
/// `tray = false` it returns at once, without a connection to the display.
pub fn run(session: anyhow::Result<Session>, scale: Option<f64>) -> anyhow::Result<()> {
    run_with(session, |session, programs| {
        x11::run(session, programs, scale)
    })
}

/// [`run`] with what connects to the display and serves the icon, so that tests reach none.
fn run_with(
    session: anyhow::Result<Session>,
    serve: impl FnOnce(Arc<Session>, Programs) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let session = session?;
    let config =
        Config::load(&session.store_root.join("config.toml")).context("cannot load config.toml")?;
    if !config.tray {
        return Ok(());
    }
    let program = std::env::current_exe().context("cannot find this program")?;
    let programs = Programs::new(program, crabrandr::chooser::scope_wrapper());
    serve(session.into(), programs)
}

#[cfg(test)]
mod tests;
