//! The command-line interface (R-CLI-1, R-CLI-2).
//!
//! Every command is a function over a [`Env`] (a display backend, the store directory and
//! the lid reading) and a writer, so tests run it against the fake backend and a temporary
//! directory. Only `main` wires the real backend, the lid source and the XDG directories.
//!
//! To add a command: write a module with `pub fn run(env: &Env, ..., out: &mut dyn Write)`,
//! add a variant to [`Command`] and one arm to [`run`].
//!
//! The JSON output of each command is documented in `docs/CLI.md`.

mod current;
mod json;
mod list;
mod pause;
mod status;

use std::{io::Write, path::Path};

use clap::{Parser, Subcommand};
use crabrandr_core::{backend::DisplayBackend, lid::LidReading};

pub use current::{Connected, Current};

/// Everything a command may touch.
pub struct Env<'a> {
    pub backend: &'a dyn DisplayBackend,
    /// The directory holding `profiles/` and `layouts/`.
    pub store_root: &'a Path,
    /// What the lid source reported; `None` when it could not be read (no logind). An
    /// unknown lid counts as no lid for the fingerprint.
    pub lid: Option<LidReading>,
    pub lid_aware: bool,
    /// The daemon's socket; `None` when `XDG_RUNTIME_DIR` gives no place for it.
    pub socket: Option<&'a Path>,
}

#[derive(Debug, Parser)]
#[command(name = "crabrandr", version, about = "Display layout manager for X11")]
pub struct Cli {
    /// Print machine-readable JSON on stdout instead of text.
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Show the connected monitors, the setup fingerprint and the matching profile.
    Status,
    /// List saved profiles and unbound layouts.
    List,
    /// Run the daemon in the foreground until interrupted.
    Daemon(DaemonArgs),
    /// Stop the daemon applying layouts by itself, until `resume`.
    Pause,
    /// Let the daemon apply layouts by itself again.
    Resume,
}

#[derive(Debug, clap::Args)]
pub struct DaemonArgs {
    /// Most detailed log level to print on stderr: error, warn, info, debug or trace.
    #[arg(long, default_value = "info")]
    pub log_level: tracing::Level,
}

/// Runs the command, writing its result to `out`. An error is for stderr, one line.
pub fn run(cli: &Cli, env: &Env, out: &mut dyn Write) -> anyhow::Result<()> {
    match &cli.command {
        Command::Status => status::run(env, cli.json, out),
        Command::List => list::run(env, cli.json, out),
        Command::Pause | Command::Resume => pause::run(cli, env.socket, out),
        // Long-running, so `main` starts it before any display connection.
        Command::Daemon(_) => anyhow::bail!("`daemon` is not run through the command runner"),
    }
}

impl Command {
    /// False for the commands that need no display connection: `pause` and `resume` talk to
    /// the daemon only, and `daemon` is started before any connection.
    pub fn needs_display(&self) -> bool {
        !matches!(self, Self::Pause | Self::Resume | Self::Daemon(_))
    }
}

/// Runs `pause` or `resume` without a display connection.
pub fn run_daemon_control(
    cli: &Cli,
    socket: Option<&Path>,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    pause::run(cli, socket, out)
}

/// The error as the single line printed to stderr.
pub fn error_line(error: &anyhow::Error) -> String {
    format!("crabrandr: {error:#}").replace('\n', " ")
}

#[cfg(test)]
mod tests;
