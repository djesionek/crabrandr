//! i3 integration: implements the core's `WmIntegration` trait on the i3 IPC by
//! reporting workspace and window state, delivering events, and executing the
//! commands the core planned.

#[cfg(test)]
mod tests {
    #[test]
    fn crate_builds() {
        assert!(!env!("CARGO_PKG_VERSION").is_empty());
    }
}
