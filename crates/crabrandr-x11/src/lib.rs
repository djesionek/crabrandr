//! RandR backend: implements the core's `DisplayBackend` trait by querying
//! outputs, modes and EDID, applying a layout, and subscribing to hotplug events.

mod backend;
mod display;
pub mod dump;
pub mod events;
pub mod exec;
pub mod plan;
pub mod route;
pub mod shown;
pub mod size_check;
pub mod state;
mod subscription;
pub mod translate;

pub use backend::{X11Backend, X11ConnectError};
pub use display::connect;

#[cfg(test)]
mod tests {
    #[test]
    fn crate_builds() {
        assert!(!env!("CARGO_PKG_VERSION").is_empty());
    }
}
