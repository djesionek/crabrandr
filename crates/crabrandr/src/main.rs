//! Command-line interface and daemon entry point.

use std::{io::Write, process::ExitCode};

use anyhow::Context;
use clap::{CommandFactory, Parser, error::ErrorKind};
use crabrandr::{
    chooser::{self, SystemChooser},
    cli::{self, Cli, Command, DaemonArgs, DebugCommand, DumpArgs, Env},
    daemon,
    lid::LogindLidSource,
    paths,
};
use crabrandr_core::{
    config::Config,
    lid::{LidReading, LidSource},
};
use crabrandr_i3::I3Wm;
use crabrandr_x11::X11Backend;

/// `crabrandr debug dump`. It reads no configuration: a broken one must not stop a bug report.
fn debug_dump(json: bool, args: &DumpArgs) -> ExitCode {
    // The one command without `--json`: a usage error like any other (exit status 2).
    if json || args.json {
        let mut command = Cli::command();
        command.build();
        command
            .find_subcommand_mut("debug")
            .and_then(|debug| debug.find_subcommand_mut("dump"))
            .expect("`debug dump` is in the command tree")
            .error(
                ErrorKind::ArgumentConflict,
                "`debug dump` writes a file and does not take --json",
            )
            .exit();
    }
    match crabrandr::debug_dump::run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // One line, whatever the X server put into its reason (R-CLI-2).
            eprintln!("{}", cli::error_line(&anyhow::anyhow!(error)));
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Command::Debug(debug) = &cli.command {
        let DebugCommand::Dump(args) = &debug.command;
        return debug_dump(cli.json || debug.json, args);
    }
    if let Command::Daemon(daemon_args) = &cli.command {
        return finish_daemon(run_daemon(daemon_args));
    }
    if let Command::Chooser = cli.command {
        return finish(Err(chooser::exec()));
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

/// Like `finish`, but a second daemon and a broken configuration get their own status (see
/// `daemon::EXIT_ALREADY_RUNNING` and `daemon::EXIT_BAD_CONFIG`).
fn finish_daemon(result: anyhow::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{}", cli::error_line(&error));
            match error.downcast_ref::<daemon::StartError>() {
                Some(daemon::StartError::AlreadyRunning(_)) => {
                    ExitCode::from(daemon::EXIT_ALREADY_RUNNING)
                }
                Some(daemon::StartError::Config { .. }) => ExitCode::from(daemon::EXIT_BAD_CONFIG),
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
    let (display, matching, mut wm, tray) = display_config()?;
    wm.session_file = Some(socket.with_extension("session"));
    daemon::run(&socket, display, matching, wm, move || {
        chooser::start_tray(tray)
    })
}

/// What the daemon applies with: the X display, logind's lid state, the user's directories,
/// and the configuration. A configuration that cannot be loaded stops the daemon before it
/// takes the socket; it never starts with the defaults instead.
fn display_config() -> anyhow::Result<(
    daemon::DisplayConfig,
    daemon::MatchConfig,
    daemon::WmConfig,
    bool,
)> {
    let store_root =
        paths::config_dir_from_env().context("cannot find the config directory: set HOME")?;
    let state_dir =
        paths::state_dir_from_env().context("cannot find the state directory: set HOME")?;
    let path = store_root.join("config.toml");
    let config =
        Config::load(&path).map_err(|source| daemon::StartError::Config { path, source })?;
    let nudge = daemon::LidNudge::default();
    let matching = match_for(&config, LogindLidSource::connect, nudge.clone());
    let wm = daemon::WmConfig {
        connect: Box::new(|| Ok(Box::new(I3Wm::connect()?) as daemon::Wm)),
        state_dir: state_dir.clone(),
        session_file: None,
        restore: config.restore.clone(),
        settle: matching.debounce,
    };
    // Without logind the lid state is unknown, which is not an error.
    let lid = daemon::lid_reader(LogindLidSource::connect, nudge);
    let display = display_for(&config, store_root, state_dir, lid);
    Ok((display, matching, wm, config.tray))
}

/// How the daemon follows the display's changes, from the configuration. `lid_source` opens
/// the lid source on the watcher's own thread, and only with `lid_aware`.
fn match_for<S: crabrandr_core::lid::LidSource + 'static>(
    config: &Config,
    lid_source: impl FnMut() -> Result<S, crabrandr_core::lid::LidError> + Send + 'static,
    nudge: daemon::LidNudge,
) -> daemon::MatchConfig {
    daemon::MatchConfig {
        debounce: std::time::Duration::from_millis(config.debounce_ms),
        // A source of its own: waiting for a change blocks it.
        lid: daemon::watch_lid(config.lid_aware, lid_source, nudge),
        chooser: Some(std::sync::Arc::new(SystemChooser::from_env())),
    }
}

/// What the daemon applies with, from the configuration. `lid` reads the lid state.
fn display_for(
    config: &Config,
    store_root: std::path::PathBuf,
    state_dir: std::path::PathBuf,
    lid: daemon::ReadLid,
) -> daemon::DisplayConfig {
    daemon::DisplayConfig {
        store_root,
        state_dir,
        settings: crabrandr::engine::Settings::from_config(config),
        hooks: config.hooks.clone(),
        runner: Box::new(crabrandr::hooks::SystemRunner),
        // The error says what failed ("cannot connect to the X server: …"); the daemon puts
        // "cannot reach the display" before it.
        connect: Box::new(|| {
            let backend = X11Backend::connect(None)?;
            Ok(Box::new(backend) as Box<dyn crabrandr_core::backend::DisplayBackend>)
        }),
        lid,
        notices: daemon::Notices::start(config.notifications),
    }
}

fn real_main(cli: &Cli) -> anyhow::Result<()> {
    let root =
        paths::config_dir_from_env().context("cannot find the config directory: set HOME")?;
    let config = Config::load(&root.join("config.toml")).context("cannot load config.toml")?;
    // Only `apply` and `save` need it, and they say so when it is missing.
    let state_dir = paths::state_dir_from_env();
    // The error's own line says what failed and why ("cannot connect to the X server: …");
    // it also carries the reason as its source, which `{:#}` would print a second time.
    let mut backend = X11Backend::connect(None).map_err(|error| anyhow::anyhow!("{error}"))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn display(config: &str) -> daemon::DisplayConfig {
        let config = Config::parse(config).unwrap();
        display_for(&config, "store".into(), "state".into(), Box::new(|| None))
    }

    /// A lid source that has nothing to report.
    struct Silent;

    impl crabrandr_core::lid::LidSource for Silent {
        fn current(&self) -> Result<LidReading, crabrandr_core::lid::LidError> {
            Err(crabrandr_core::lid::LidError::Stopped)
        }

        fn wait_for_change(&mut self) -> Result<LidReading, crabrandr_core::lid::LidError> {
            Err(crabrandr_core::lid::LidError::Stopped)
        }
    }

    #[test]
    fn the_lid_aware_setting_reaches_the_lid_watcher() {
        let matching = |config: &str| {
            let config = Config::parse(config).unwrap();
            match_for(&config, || Ok(Silent), daemon::LidNudge::default())
        };
        assert!(matching("lid_aware = true").lid.is_some());
        assert!(matching("lid_aware = false").lid.is_none());
    }

    #[test]
    fn the_notifications_setting_reaches_the_daemon() {
        assert!(display("notifications = true").notices.is_enabled());
        assert!(!display("notifications = false").notices.is_enabled());
    }
}
