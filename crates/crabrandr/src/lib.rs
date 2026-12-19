//! The apply engine (resolve, validate, hooks, apply, save), the daemon protocol
//! and its client, and the lid state source. The `crabrandr` binary is the CLI
//! and daemon (`crabrandr daemon`).

pub mod cli;
pub mod debug_dump;
pub mod lid;
pub mod paths;

#[cfg(test)]
mod tests {
    #[test]
    fn crate_builds() {
        assert!(!env!("CARGO_PKG_VERSION").is_empty());
    }
}
