//! Where crabrandr keeps its files. The environment is passed in, so the lookup is
//! testable. It is written by hand because the `directories` crate depends on an MPL-2.0
//! crate, which `deny.toml` does not allow.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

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

/// `$XDG_STATE_HOME/crabrandr`, or `$HOME/.local/state/crabrandr`: where the apply record
/// (SPEC §7 case 11) and the window state live. Relative or empty values are ignored, as
/// for [`config_dir`].
pub fn state_dir(xdg_state_home: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let base =
        absolute(xdg_state_home).or_else(|| absolute(home).map(|h| h.join(".local/state")))?;
    Some(base.join("crabrandr"))
}

/// [`state_dir`] for the process environment.
pub fn state_dir_from_env() -> Option<PathBuf> {
    state_dir(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))
}

/// `$XDG_RUNTIME_DIR/crabrandr.sock`, the daemon's socket. A relative or empty value is
/// ignored; `None` then, because there is no safe place for the socket.
pub fn socket_path(xdg_runtime_dir: Option<OsString>) -> Option<PathBuf> {
    Some(absolute(xdg_runtime_dir)?.join("crabrandr.sock"))
}

/// [`socket_path`] for the process environment.
pub fn socket_path_from_env() -> Option<PathBuf> {
    socket_path(std::env::var_os("XDG_RUNTIME_DIR"))
}

/// Why a directory is not fit to hold the daemon's socket.
#[derive(Debug)]
pub enum RuntimeDirError {
    Unreadable {
        dir: PathBuf,
        source: std::io::Error,
    },
    NotADirectory(PathBuf),
    /// Owned by someone else.
    WrongOwner {
        dir: PathBuf,
        owner: u32,
        expected: u32,
    },
    /// Group or others have some access.
    AccessibleToOthers {
        dir: PathBuf,
        mode: u32,
    },
}

impl std::fmt::Display for RuntimeDirError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable { dir, .. } => write!(f, "cannot inspect {}", dir.display()),
            Self::NotADirectory(dir) => write!(f, "{} is not a directory", dir.display()),
            Self::WrongOwner {
                dir,
                owner,
                expected,
            } => write!(
                f,
                "refusing to use {}: it belongs to user id {owner}, not to you ({expected})",
                dir.display()
            ),
            Self::AccessibleToOthers { dir, mode } => write!(
                f,
                "refusing to use {}: mode {:03o} gives access to others; it must be 700",
                dir.display(),
                mode & 0o777
            ),
        }
    }
}

impl std::error::Error for RuntimeDirError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unreadable { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// `dir` must be a directory owned by `uid` that group and others cannot enter, read or
/// write. The daemon's socket is only as private as the directory around it.
pub fn check_private_dir(dir: &Path, uid: u32) -> Result<(), RuntimeDirError> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(dir).map_err(|source| RuntimeDirError::Unreadable {
        dir: dir.to_owned(),
        source,
    })?;
    if !meta.is_dir() {
        return Err(RuntimeDirError::NotADirectory(dir.to_owned()));
    }
    if meta.uid() != uid {
        return Err(RuntimeDirError::WrongOwner {
            dir: dir.to_owned(),
            owner: meta.uid(),
            expected: uid,
        });
    }
    if meta.mode() & 0o077 != 0 {
        return Err(RuntimeDirError::AccessibleToOthers {
            dir: dir.to_owned(),
            mode: meta.mode(),
        });
    }
    Ok(())
}

/// [`check_private_dir`] for the directory of `socket`, for the current user. The daemon
/// and the client both run it before touching the socket.
pub fn check_socket_dir(socket: &Path) -> Result<(), RuntimeDirError> {
    let dir = socket.parent().unwrap_or(Path::new("/"));
    check_private_dir(dir, rustix::process::getuid().as_raw())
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

    #[test]
    fn a_missing_home_leaves_the_config_dir_when_xdg_config_home_is_set() {
        assert_eq!(
            config_dir(Some("/xdg".into()), None),
            Some(PathBuf::from("/xdg/crabrandr"))
        );
        // The state directory is looked up apart, and is the one that is missing.
        assert_eq!(state_dir(None, None), None);
    }

    #[test]
    fn state_dir_follows_xdg_state_home_then_home() {
        let dir = |xdg: Option<&str>, home: Option<&str>| {
            state_dir(xdg.map(Into::into), home.map(Into::into))
        };
        assert_eq!(
            dir(Some("/st"), Some("/users/u")),
            Some(Path::new("/st/crabrandr").to_owned())
        );
        let fallback = Some(Path::new("/users/u/.local/state/crabrandr").to_owned());
        assert_eq!(dir(Some("st"), Some("/users/u")), fallback);
        assert_eq!(dir(Some(""), Some("/users/u")), fallback);
        assert_eq!(dir(None, Some("/users/u")), fallback);
        assert_eq!(dir(None, None), None);
        assert_eq!(dir(None, Some("relative")), None);
    }

    #[test]
    fn socket_lives_in_the_absolute_runtime_dir() {
        assert_eq!(
            socket_path(Some("/run/user/1000".into())),
            Some(Path::new("/run/user/1000/crabrandr.sock").to_owned())
        );
        assert_eq!(socket_path(Some("run".into())), None);
        assert_eq!(socket_path(Some("".into())), None);
        assert_eq!(socket_path(None), None);
    }

    fn private_dir(mode: u32) -> crate::testutil::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::testutil::TempDir::new();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode)).unwrap();
        dir
    }

    fn me() -> u32 {
        rustix::process::getuid().as_raw()
    }

    #[test]
    fn a_private_own_directory_passes() {
        let dir = private_dir(0o700);
        check_private_dir(dir.path(), me()).unwrap();
        check_socket_dir(&dir.socket()).unwrap();
    }

    #[test]
    fn a_directory_open_to_group_or_others_is_refused() {
        for mode in [0o750, 0o705, 0o770, 0o755, 0o777, 0o710] {
            let dir = private_dir(mode);
            let error = check_private_dir(dir.path(), me()).unwrap_err();
            assert!(
                matches!(error, RuntimeDirError::AccessibleToOthers { .. }),
                "{mode:o}"
            );
            assert!(error.to_string().contains("must be 700"), "{error}");
            assert!(check_socket_dir(&dir.socket()).is_err(), "{mode:o}");
        }
    }

    #[test]
    fn a_directory_of_another_user_is_refused() {
        let dir = private_dir(0o700);
        let error = check_private_dir(dir.path(), me() + 1).unwrap_err();
        assert!(
            matches!(error, RuntimeDirError::WrongOwner { .. }),
            "{error}"
        );
    }

    #[test]
    fn a_missing_directory_or_a_file_is_refused() {
        let dir = private_dir(0o700);
        let missing = dir.path().join("missing");
        assert!(matches!(
            check_private_dir(&missing, me()),
            Err(RuntimeDirError::Unreadable { .. })
        ));
        std::fs::write(&missing, "x").unwrap();
        assert!(matches!(
            check_private_dir(&missing, me()),
            Err(RuntimeDirError::NotADirectory(_))
        ));
    }
}
