//! Where crabrandr keeps its files. The environment is passed in, so the lookup is
//! testable. It is written by hand because the `directories` crate depends on an MPL-2.0
//! crate, which `deny.toml` does not allow.

use std::{ffi::OsString, path::PathBuf};

fn absolute(value: Option<OsString>) -> Option<PathBuf> {
    value.map(PathBuf::from).filter(|path| path.is_absolute())
}

/// `$XDG_CONFIG_HOME/crabrandr`, or `$HOME/.config/crabrandr`. A relative or empty value is
/// ignored, as the XDG specification says. `None` when neither variable gives an absolute
/// path.
pub fn config_dir(xdg_config_home: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let base = absolute(xdg_config_home).or_else(|| absolute(home).map(|h| h.join(".config")))?;
    Some(base.join("crabrandr"))
}

/// [`config_dir`] for the process environment.
pub fn config_dir_from_env() -> Option<PathBuf> {
    config_dir(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn dir(xdg: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
        config_dir(xdg.map(Into::into), home.map(Into::into))
    }

    #[test]
    fn absolute_xdg_config_home_wins() {
        assert_eq!(
            dir(Some("/cfg"), Some("/users/u")),
            Some(Path::new("/cfg/crabrandr").to_owned())
        );
    }

    #[test]
    fn relative_or_empty_xdg_config_home_is_ignored() {
        let expected = Some(Path::new("/users/u/.config/crabrandr").to_owned());
        assert_eq!(dir(Some("cfg"), Some("/users/u")), expected);
        assert_eq!(dir(Some(""), Some("/users/u")), expected);
        assert_eq!(dir(None, Some("/users/u")), expected);
    }

    #[test]
    fn missing_or_relative_home_without_xdg_gives_none() {
        assert_eq!(dir(None, None), None);
        assert_eq!(dir(Some("cfg"), None), None);
        assert_eq!(dir(None, Some("relative")), None);
    }
}
