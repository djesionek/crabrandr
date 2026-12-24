//! Graphical application: editor, chooser popup and tray icon.

use std::{ffi::OsString, process::ExitCode, sync::Arc};

use crabrandr::lid::LogindLidSource;
use crabrandr_core::{backend::DisplayBackend, lid::LidSource};
use crabrandr_gui::{app, chooser, scale, screen, session::Session, tray, watch};
use crabrandr_x11::X11Backend;

fn main() -> ExitCode {
    let all: Vec<OsString> = std::env::args_os().skip(1).collect();
    let (cli_scale, args) = match scale::split_option(&all) {
        Ok(split) => split,
        Err(message) => {
            report(&message);
            return ExitCode::from(2);
        }
    };
    let popup = match args {
        [] => false,
        [command] if command == "chooser" => true,
        [command] if command == "tray" => return run_tray(cli_scale),
        // Started by the editor itself, never by hand: no window (crabrandr_gui::watch).
        [command, rest @ ..] if command == watch::COMMAND => return watch_trial(rest),
        _ => {
            eprintln!("usage: crabrandr-gui [--scale <factor>] [chooser|tray]");
            return ExitCode::from(2);
        }
    };
    // iced panics when it cannot open the display, so this is found out first.
    if let Err(error) = X11Backend::connect(None) {
        report(&format!("cannot open the X display: {error}"));
        return ExitCode::FAILURE;
    }
    // A broken configuration is shown in the window: started from a menu, stderr is unseen.
    let session = Session::from_env()
        .map(Arc::new)
        .map_err(|error| format!("{error:#}"));
    // R-GUI-7: the toolkit's own scale, which can come from RandR's millimetres, is pinned
    // to 1 and the chosen one is applied on top of it.
    if let Some(error) = scale::pin_toolkit_scale() {
        // Going on would multiply the toolkit's own scale with the chosen one.
        report(&scale::pin_failure(&error));
        return ExitCode::FAILURE;
    }
    let config_scale = session.as_ref().ok().and_then(|session| session.gui_scale);
    let factor = scale::current(cli_scale, config_scale);

    // Read beside what follows: the popup's window is sized to the list.
    let ahead = popup.then(|| chooser::read_ahead(&session));
    let result = match ahead {
        Some(ahead) => {
            let spot = chooser::spot(&session);
            chooser::run(session, factor, spot, ahead)
        }
        None => app::run(session, factor, screen::opening().and_then(screen::size_of)),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            report(&error.to_string());
            ExitCode::FAILURE
        }
    }
}

/// A failure on one line of stderr (R-CLI-2): an X server's reason can end in a newline.
fn report(message: &str) {
    eprintln!("crabrandr-gui: {}", message.replace('\n', " "));
}

/// The tray icon (R-TRAY-1). No window of its own, so nothing of iced is started.
fn run_tray(scale: Option<f64>) -> ExitCode {
    match tray::run(Session::from_env(), scale) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            report(&format!("{error:#}"));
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
