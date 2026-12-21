//! Data model, fingerprinting, profile matching, presets, debounce, snapshot and
//! restore planning, ARandR script parse/emit, and config and profile file formats.
//!
//! All decisions are made here. This crate does no I/O to X11, i3 or D-Bus and
//! contains no X11 or i3 types.

pub mod arandr;
pub mod backend;
pub mod config;
pub mod debounce;
pub mod fingerprint;
pub mod identity;
pub mod internal;
pub mod lid;
pub mod manage;
pub mod model;
pub mod panel;
pub mod preset;
pub mod recovery;
pub mod store;
pub mod trial;
pub mod wm;

#[cfg(test)]
mod tests {
    #[test]
    fn crate_builds() {
        assert!(!env!("CARGO_PKG_VERSION").is_empty());
    }
}
