//! Graphical application: editor, chooser popup and tray icon.

use std::{process::ExitCode, sync::Arc};

use crabrandr_gui::{app, session::Session};
use crabrandr_x11::X11Backend;

fn main() -> ExitCode {
    // iced panics when it cannot open the display, so this is found out first.
    if let Err(error) = X11Backend::connect(None) {
        eprintln!("crabrandr-gui: cannot open the X display: {error}");
        return ExitCode::FAILURE;
    }
    // A broken configuration is shown in the window: started from a menu, stderr is unseen.
    let session = Session::from_env()
        .map(Arc::new)
        .map_err(|error| format!("{error:#}"));
    match app::run(session) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("crabrandr-gui: {error}");
            ExitCode::FAILURE
        }
    }
}
