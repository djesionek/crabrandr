//! The command-line interface (R-CLI-1, R-CLI-2).
//!
//! Every command is a function over a [`Env`] (a display backend, the store and state
//! directories and the lid reading) and a writer, so tests run it against the fake backend and a temporary
//! directory. Only `main` wires the real backend, the lid source and the XDG directories.
//!
//! To add a command: write a module with `pub fn run(env: &Env, ..., out: &mut dyn Write)`,
//! add a variant to [`Command`] and one arm to [`run`].
//!
//! The JSON output of each command is documented in `docs/CLI.md`.

mod apply;
mod current;
mod json;
mod list;
mod migrate;
mod pause;
mod preset;
mod save;
mod status;

use std::{io::Write, path::Path};

use clap::{Parser, Subcommand};
use crabrandr_core::{backend::DisplayBackend, config::HooksConfig, lid::LidReading};

use crate::hooks::ProcessRunner;

pub use current::{Connected, Current};
// The file side of `import` and `export`, which the GUI does the same way (R-GUI-5).
pub use migrate::{read_script_file, write_new_file};

/// Everything a command may touch.
pub struct Env<'a> {
    pub backend: &'a mut dyn DisplayBackend,
    /// The directory holding `profiles/` and `layouts/`.
    pub store_root: &'a Path,
    /// The directory of the engine's record of applies under way (SPEC §7 case 11); `None`
    /// when `HOME` and `XDG_STATE_HOME` give none. Only `apply` and `save` need it.
    pub state_dir: Option<&'a Path>,
    /// `auto_save` from the configuration (R-PROF-7).
    pub auto_save: bool,
    /// What the lid source reported; `None` when it could not be read (no logind). An
    /// unknown lid counts as no lid for the fingerprint.
    pub lid: Option<LidReading>,
    pub lid_aware: bool,
    /// The daemon's socket; `None` when `XDG_RUNTIME_DIR` gives no place for it.
    pub socket: Option<&'a Path>,
    /// The `[hooks]` table of the configuration: the global hooks `apply` runs (R-DMN-4).
    pub hooks: HooksConfig,
    /// What runs the hooks; `None` runs real processes. Taken by the first `apply`.
    pub hook_runner: Option<Box<dyn ProcessRunner>>,
}

/// The end of `--help` and of the man page.
const AFTER_HELP: &str = "\
Configuration: config.toml, profiles/ and layouts/ (the unbound layouts) are in
$XDG_CONFIG_HOME/crabrandr, by default ~/.config/crabrandr.

State: the daemon and every apply keep their records in $XDG_STATE_HOME/crabrandr, by
default ~/.local/state/crabrandr.

Socket: the daemon listens on $XDG_RUNTIME_DIR/crabrandr.sock.

Exit status: 0 on success, 1 on failure, 2 for a usage error. The daemon also exits with 3
when another daemon is running and with 4 when config.toml cannot be loaded.

Bug reports: `crabrandr debug dump --help` describes how to record the display state.";

#[derive(Debug, Parser)]
#[command(
    name = "crabrandr",
    version,
    about = "Display layout manager for X11",
    after_long_help = AFTER_HELP
)]
pub struct Cli {
    /// Print machine-readable JSON instead of text; `daemon` and `chooser` ignore it.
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
    /// Apply a saved profile or an unbound layout.
    Apply(ApplyArgs),
    /// Apply a built-in preset generated for the connected monitors.
    Preset(PresetArgs),
    /// Save the layout on screen as the profile for the connected setup.
    Save(SaveArgs),
    /// Open the chooser popup (`crabrandr-gui chooser`).
    Chooser,
    /// Import an ARandR script as a profile for the connected setup, or as an unbound layout.
    Import(ImportArgs),
    /// Write the layout on screen, or a saved profile or layout, as an ARandR script.
    Export(ExportArgs),
    /// Run the daemon in the foreground until interrupted.
    Daemon(DaemonArgs),
    /// Stop the daemon applying layouts by itself, until `resume`.
    Pause,
    /// Let the daemon apply layouts by itself again.
    Resume,
    /// Record the display state for a bug report (`debug dump`).
    Debug(DebugArgs),
}

#[derive(Debug, clap::Args)]
pub struct DebugArgs {
    /// Hidden like the one of [`DumpArgs`].
    #[arg(long, hide = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: DebugCommand,
}

#[derive(Debug, Subcommand)]
pub enum DebugCommand {
    /// Write the RandR state to a JSON file, for bug reports and test fixtures.
    #[command(long_about = DUMP_ABOUT)]
    Dump(DumpArgs),
}

/// `debug dump --help` and its man page.
const DUMP_ABOUT: &str = "\
Write the RandR state (outputs, CRTCs, modes, EDID, screen size) as JSON to a file, or to
crabrandr-dump.json. `-o -` writes to standard output. An existing file is not
overwritten.

Monitor serial numbers are removed from the EDIDs unless --no-redact is given.
An unredacted dump identifies your monitors: do not attach it to a public issue.
A redacted dump has different EDID bytes, so the monitor identities computed from it
differ from the ones computed on your machine.";

#[derive(Debug, clap::Args)]
pub struct DumpArgs {
    /// Keep the monitor serial numbers in the EDIDs.
    #[arg(long)]
    pub no_redact: bool,
    /// The new file to write; `-` writes to standard output.
    #[arg(
        short,
        long,
        value_name = "FILE",
        default_value = "crabrandr-dump.json"
    )]
    pub output: std::path::PathBuf,
    /// Takes the place of the global `--json` so that the help does not offer it: the dump
    /// is a file, and `main` refuses the flag (R-CLI-1).
    #[arg(long, hide = true)]
    pub json: bool,
}

#[derive(Debug, clap::Args)]
pub struct ApplyArgs {
    /// Name of a profile or, when there is none of that name, of an unbound layout.
    pub name: String,
    /// Do not save the layout as the profile for the connected setup.
    #[arg(long)]
    pub no_save: bool,
}

#[derive(Debug, clap::Args)]
pub struct PresetArgs {
    /// extend-right, extend-left, extend-above, mirror, external-only or internal-only.
    pub name: crabrandr_core::preset::Preset,
    /// Do not save the layout as the profile for the connected setup.
    #[arg(long)]
    pub no_save: bool,
}

#[derive(Debug, clap::Args)]
pub struct SaveArgs {
    /// Name for the profile; by default the name of the profile this setup already has, or
    /// one made from the monitors' models.
    pub name: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct ImportArgs {
    /// The script to read; `-` reads standard input. The script is parsed, never run.
    pub script: String,
    /// Name for the new profile or, if the script is stored as an unbound layout, for that
    /// (default for the layout: the script's file name without extension). Cannot be
    /// combined with `--replace`.
    #[arg(long)]
    pub name: Option<String>,
    /// If the setup has a profile already, replace its layout instead of storing the script
    /// as an unbound layout.
    #[arg(long)]
    pub replace: bool,
}

#[derive(Debug, clap::Args)]
pub struct ExportArgs {
    /// A saved profile or, when there is none of that name, an unbound layout; by default
    /// the layout on screen.
    pub profile: Option<String>,
    /// Write the script to this new file instead of standard output; an existing file is
    /// never overwritten.
    #[arg(short, long)]
    pub output: Option<std::path::PathBuf>,
}

#[derive(Debug, clap::Args)]
pub struct DaemonArgs {
    /// Most detailed log level to print on stderr: error, warn, info, debug or trace.
    #[arg(long, default_value = "info")]
    pub log_level: tracing::Level,
}

/// Runs the command, writing its result to `out`. An error is for stderr, one line.
pub fn run(cli: &Cli, env: &mut Env, out: &mut dyn Write) -> anyhow::Result<()> {
    match &cli.command {
        Command::Status => status::run(&*env, cli.json, out),
        Command::List => list::run(&*env, cli.json, out),
        Command::Apply(args) => apply::run(args, cli.json, env, out),
        Command::Preset(args) => preset::run(args, cli.json, env, out),
        Command::Save(args) => save::run(args, cli.json, &*env, out),
        Command::Import(args) => migrate::run_import(args, cli.json, &*env, out),
        Command::Export(args) => migrate::run_export(args, cli.json, &*env, out),
        Command::Pause | Command::Resume => pause::run(cli, env.socket, out),
        // Long-running, so `main` starts it before any display connection.
        Command::Chooser => anyhow::bail!("`chooser` is not run through the command runner"),
        Command::Daemon(_) => anyhow::bail!("`daemon` is not run through the command runner"),
        Command::Debug(_) => anyhow::bail!("`debug` is not run through the command runner"),
    }
}

impl Command {
    /// False for the commands that need no display connection: `pause` and `resume` talk to
    /// the daemon only, `daemon` is started before any connection, and `chooser` is another
    /// program.
    pub fn needs_display(&self) -> bool {
        !matches!(
            self,
            Self::Pause | Self::Resume | Self::Daemon(_) | Self::Chooser
        )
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

impl<'a> Env<'a> {
    /// The state directory, for the commands that need it.
    fn state_dir(&self) -> anyhow::Result<&'a Path> {
        self.state_dir
            .ok_or_else(|| anyhow::anyhow!("cannot find the state directory: set HOME"))
    }
}

/// The error as the single line printed to stderr.
pub fn error_line(error: &anyhow::Error) -> String {
    format!("crabrandr: {error:#}").replace('\n', " ")
}

#[cfg(test)]
mod tests;
