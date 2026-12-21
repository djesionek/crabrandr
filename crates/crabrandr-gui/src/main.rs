//! Graphical application: editor, chooser popup and tray icon.

use std::{process::ExitCode, sync::Arc};

use crabrandr_gui::{app, session::Session};

fn main() -> ExitCode {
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
