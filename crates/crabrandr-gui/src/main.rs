//! Graphical application: editor, chooser popup and tray icon.

use std::{ffi::OsString, process::ExitCode, sync::Arc};

use crabrandr::lid::LogindLidSource;
use crabrandr_core::{backend::DisplayBackend, lid::LidSource};
use crabrandr_gui::{app, chooser, session::Session, tray, watch};
use crabrandr_x11::X11Backend;

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let popup = match args.as_slice() {
        [] => false,
        [command] if command == "chooser" => true,
        [command] if command == "tray" => return run_tray(),
        // Started by the editor itself, never by hand: no window (crabrandr_gui::watch).
        [command, rest @ ..] if command == watch::COMMAND => return watch_trial(rest),
        _ => {
            eprintln!("usage: crabrandr-gui [chooser|tray]");
            return ExitCode::from(2);
        }
    };
    // iced panics when it cannot open the display, so this is found out first.
    if let Err(error) = X11Backend::connect(None) {
        eprintln!("crabrandr-gui: cannot open the X display: {error}");
        return ExitCode::FAILURE;
    }
    // A broken configuration is shown in the window: started from a menu, stderr is unseen.
    let session = Session::from_env()
        .map(Arc::new)
        .map_err(|error| format!("{error:#}"));
    let result = if popup {
        chooser::run(session)
    } else {
        app::run(session)
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("crabrandr-gui: {error}");
            ExitCode::FAILURE
        }
    }
}

/// The tray icon (R-TRAY-1). No window of its own, so nothing of iced is started.
fn run_tray() -> ExitCode {
    match tray::run(Session::from_env()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("crabrandr-gui: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// The helper that takes back the editor's trial should the editor be gone.
fn watch_trial(args: &[OsString]) -> ExitCode {
    let connect = || {
        let backend = X11Backend::connect(None).map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(Box::new(backend) as Box<dyn DisplayBackend>)
    };
    // Without logind the lid state is unknown, which is not an error.
    let lid = || {
        LogindLidSource::connect()
            .and_then(|source| source.current())
            .ok()
    };
    watch::main(args, &connect, &lid)
}
