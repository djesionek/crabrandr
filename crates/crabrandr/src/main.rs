//! Command-line interface and daemon entry point.

use std::{io::Write, process::ExitCode};

use anyhow::Context;
use clap::Parser;
use crabrandr::{
    cli::{self, Cli, Command, DaemonArgs, Env},
    daemon,
    lid::LogindLidSource,
    paths,
};
use crabrandr_core::{
    config::Config,
    lid::{LidReading, LidSource},
};
use crabrandr_x11::X11Backend;

/// `crabrandr debug dump` is handled before the clap tree sees the arguments, until it
/// joins the tree.
fn debug_dump(args: &[String]) -> Option<ExitCode> {
    let [debug, dump, rest @ ..] = args else {
        return None;
    };
    if debug != "debug" || dump != "dump" {
        return None;
    }
    Some(match crabrandr::debug_dump::run(rest) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("crabrandr: {error}");
            ExitCode::FAILURE
        }
    })
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = debug_dump(&args) {
        return code;
    }
    let cli = Cli::parse();
    if let Command::Daemon(daemon_args) = &cli.command {
        return finish_daemon(run_daemon(daemon_args));
    }
    if !cli.command.needs_display() {
        return finish(daemon_control(&cli));
    }
    finish(real_main(&cli))
}

/// `pause` and `resume` talk to the daemon only, so they work without a display.
fn daemon_control(cli: &Cli) -> anyhow::Result<()> {
    let socket = paths::socket_path_from_env();
    let mut stdout = std::io::stdout().lock();
    cli::run_daemon_control(cli, socket.as_deref(), &mut stdout)?;
    stdout.flush()?;
    Ok(())
}

fn finish(result: anyhow::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{}", cli::error_line(&error));
            ExitCode::FAILURE
        }
    }
}

/// Like `finish`, but a second daemon gets its own status (see `daemon::EXIT_ALREADY_RUNNING`).
fn finish_daemon(result: anyhow::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{}", cli::error_line(&error));
            match error.downcast_ref::<daemon::StartError>() {
                Some(daemon::StartError::AlreadyRunning(_)) => {
                    ExitCode::from(daemon::EXIT_ALREADY_RUNNING)
                }
                _ => ExitCode::FAILURE,
            }
        }
    }
}

fn run_daemon(args: &DaemonArgs) -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_max_level(args.log_level)
        .with_writer(std::io::stderr)
        .init();
    let socket = paths::socket_path_from_env()
        .context("cannot place the daemon socket: set XDG_RUNTIME_DIR to an absolute path")?;
    daemon::run(&socket)
}

fn real_main(cli: &Cli) -> anyhow::Result<()> {
    let root =
        paths::config_dir_from_env().context("cannot find the config directory: set HOME")?;
    let config = Config::load(&root.join("config.toml")).context("cannot load config.toml")?;
    // Only `apply` and `save` need it, and they say so when it is missing.
    let state_dir = paths::state_dir_from_env();
    let mut backend = X11Backend::connect(None).context("cannot connect to the X server")?;
    // Without logind the lid state is unknown, which is not an error.
    let lid: Option<LidReading> = LogindLidSource::connect()
        .and_then(|source| source.current())
        .ok();
    let socket = paths::socket_path_from_env();
    let mut env = Env {
        backend: &mut backend,
        store_root: &root,
        state_dir: state_dir.as_deref(),
        auto_save: config.auto_save,
        lid,
        lid_aware: config.lid_aware,
        socket: socket.as_deref(),
        hooks: config.hooks.clone(),
        hook_runner: None,
    };
    let mut stdout = std::io::stdout().lock();
    cli::run(cli, &mut env, &mut stdout)?;
    stdout.flush()?;
    Ok(())
}
