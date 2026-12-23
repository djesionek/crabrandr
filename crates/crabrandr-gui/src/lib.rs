//! The graphical application: the shell the chooser and the editor live in.
//!
//! [`session`] is how the GUI reaches the apply engine; [`app`] is the main window's state
//! and how it changes, [`chooser`] the same for the chooser popup, [`editor`] the canvas of
//! the main window, [`profiles`] its list of saved profiles, [`daemon`] and [`follow`] how it
//! learns of a daemon that starts or stops and of a change of the monitors, [`saving`] its
//! "Save as new profile…", [`scripts`] its ARandR import and export, [`scale`] the size of
//! what is drawn and [`screen`] how it fits the screen, [`style`] the colours, spacing and
//! text sizes of the windows, [`tray`] the tray icon and its menu, [`geometry`] the
//! arithmetic under the canvas, [`trial`] how the window applies a layout and [`watch`] the
//! helper that takes a trial back when the window is gone. None needs a window to be tested,
//! so none needs a display.

pub mod app;
pub mod chooser;
pub mod daemon;
pub mod editor;
pub mod follow;
pub mod geometry;
mod held;
mod icon;
pub mod profiles;
mod repaint;
pub mod saving;
pub mod scale;
pub mod screen;
pub mod scripts;
pub mod session;
pub mod style;
pub mod tray;
pub mod trial;
pub mod watch;
