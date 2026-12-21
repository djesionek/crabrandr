//! Graphical application: editor, chooser popup and tray icon.

use std::{process::ExitCode, sync::Arc};

use crabrandr_gui::{app, chooser, session::Session};
use crabrandr_x11::X11Backend;

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let popup = match (args.next(), args.next()) {
        (None, _) => false,
        (Some(command), None) if command == "chooser" => true,
        _ => {
            eprintln!("usage: crabrandr-gui [chooser]");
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
