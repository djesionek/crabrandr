//! The apply engine (resolve, validate, hooks, apply, save), the daemon protocol
//! and its client, and the lid state source. The `crabrandr` binary is the CLI
//! and daemon (`crabrandr daemon`).

pub mod apply_lock;
pub mod chooser;
pub mod cli;
pub mod client;
pub mod daemon;
pub mod debug_dump;
pub mod engine;
pub mod hooks;
pub mod lid;
pub mod paths;
pub mod protocol;

#[cfg(test)]
pub(crate) mod testutil;

#[cfg(test)]
mod tests {
    #[test]
    fn crate_builds() {
        assert!(!env!("CARGO_PKG_VERSION").is_empty());
    }
}
