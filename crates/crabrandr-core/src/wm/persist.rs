//! Snapshots on disk, one file per profile (SPEC §4.4, R-WM-1).
//!
//! A [`SnapshotStore`] works inside one directory that the caller picks; where that is
//! (`$XDG_STATE_HOME/crabrandr`) is the binary's decision. Snapshots are state, not
//! configuration, and are not meant to be edited. Inside the directory,
//! `snapshots/<profile>.toml` holds the [`WmSnapshot`] of the profile of that name, so a
//! snapshot outlives the daemon and follows its profile: [`SnapshotStore::rename`],
//! [`SnapshotStore::delete`] and [`SnapshotStore::duplicate`] do to a snapshot what the
//! profile store did to its profile. The caller makes both calls. A snapshot that belongs
//! to no profile when its name is taken is kept, moved out of the way by
//! [`SnapshotStore::set_aside`].
//!
//! The file starts with `version`. Only the fields of [`WmSnapshot`] are written, as they
//! are recorded (R-WM-1): window titles are not among them. A file that cannot be read,
//! because it is corrupt or from another version of the program, is an error value, and
//! the caller treats it as "no snapshot". A file whose first line is `version = N` with an
//! `N` this program does not know is reported as that version even when the rest is not
//! valid TOML; a file without such a line, or of the known version, that does not parse is
//! reported as invalid. It is never replaced silently: saving fails
//! while that file exists, and [`SnapshotStore::delete`] is the explicit way to clear it.
//! Writes are atomic, by the same helper the profile store uses.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use super::{
    ContainerId, Window, WindowId, WmSnapshot, WorkspacePlace, WorkspaceSnapshot, X11WindowId,
};
use crate::model::MonitorId;
use crate::store::{StoreError, exists, rename_no_replace, validate_name, write_atomic};

/// Directory of snapshot files inside the state directory.
pub const SNAPSHOTS_DIR: &str = "snapshots";

/// The file format this program writes and reads.
pub const FORMAT_VERSION: u32 = 1;

const EXTENSION: &str = "toml";

/// Why a snapshot could not be read, written or moved.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    /// The file is not a snapshot: it is not valid TOML, or a field is missing, of the
    /// wrong type or unknown.
    #[error("the snapshot of `{profile}` is not valid: {message}")]
    Invalid { profile: String, message: String },
    /// The file says it is of a version this program does not know, as after a downgrade.
    #[error(
        "the snapshot of `{profile}` is of version {version}, and only version {FORMAT_VERSION} is known"
    )]
    UnsupportedVersion { profile: String, version: i64 },
    #[error("`{name}` cannot be used as a profile name: {reason}")]
    InvalidName { name: String, reason: &'static str },
    /// A file of that profile exists, and the snapshot to write is not the one read from it.
    #[error("a snapshot of `{0}` already exists")]
    AlreadyExists(String),
    #[error("the snapshot of `{0}` was changed on disk since it was read; read it again")]
    Changed(String),
}

/// A snapshot with the file text it was read from or written as, so that a save can tell
/// whether the file changed in between.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSnapshot {
    pub snapshot: WmSnapshot,
    /// The profile and the text of the file as last read or written. `None` for a snapshot
    /// that has no file yet.
    on_disk: Option<(String, String)>,
}

impl StoredSnapshot {
    /// A snapshot that has no file yet.
    pub fn new(snapshot: WmSnapshot) -> Self {
        Self {
            snapshot,
            on_disk: None,
        }
    }
}

/// The snapshot files in one directory.
#[derive(Debug, Clone)]
pub struct SnapshotStore {
    dir: PathBuf,
}

impl SnapshotStore {
    /// A store in `root`. Nothing is read or created until it is used; the directory is
    /// created on the first write.
    pub fn new(root: impl AsRef<Path>) -> Self {
        Self {
            dir: root.as_ref().join(SNAPSHOTS_DIR),
        }
    }

    /// Reads the snapshot of `profile`; `None` if it has none. An error means there is a
    /// file that cannot be used: treat it as no snapshot, and say so.
    pub fn load(&self, profile: &str) -> Result<Option<StoredSnapshot>, SnapshotError> {
        let path = self.path_of(profile)?;
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound && !is_present(&path)? => {
                return Ok(None);
            }
            Err(e) => return Err(io_error(&path, e)),
        };
        let snapshot = parse(profile, &text)?;
        Ok(Some(StoredSnapshot {
            snapshot,
            on_disk: Some((profile.to_owned(), text)),
        }))
    }

    /// Writes `stored` as the snapshot of `profile`, atomically. A symbolic link is
    /// written through to its target.
    ///
    /// Fails with [`SnapshotError::Changed`] if the file is no longer what `stored` was
    /// read as, and with [`SnapshotError::AlreadyExists`] if `stored` has no file yet, or
    /// was read for another profile, and a file of that profile exists, readable or not.
    /// On success `stored` matches the file again.
    pub fn save(&self, profile: &str, stored: &mut StoredSnapshot) -> Result<(), SnapshotError> {
        let path = self.path_of(profile)?;
        let text = render(&stored.snapshot)?;
        let expected = match &stored.on_disk {
            Some((read_as, text)) if read_as == profile => Some(text.as_str()),
            _ => None,
        };
        let current = match fs::read_to_string(&path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(io_error(&path, e)),
        };
        // A link to a missing file reads as absent but is not free: writing would replace
        // the link.
        let taken = current.is_some() || is_present(&path)?;
        match (expected, current.as_deref()) {
            (None, _) if taken => return Err(SnapshotError::AlreadyExists(profile.to_owned())),
            (None, _) => {}
            (Some(a), Some(b)) if a == b => {}
            _ => return Err(SnapshotError::Changed(profile.to_owned())),
        }
        write_atomic(&path, &text).map_err(|e| io_error(&path, e))?;
        stored.on_disk = Some((profile.to_owned(), text));
        Ok(())
    }

    /// Gives the snapshot of `from` to `to`, for a renamed profile. Returns whether there
    /// was one. Fails with [`SnapshotError::AlreadyExists`] if `to` has one.
    ///
    /// The file is moved as it is, so a snapshot that cannot be read moves too.
    pub fn rename(&self, from: &str, to: &str) -> Result<bool, SnapshotError> {
        let (from_path, to_path) = (self.path_of(from)?, self.path_of(to)?);
        if !is_present(&from_path)? {
            return Ok(false);
        }
        if from == to {
            return Ok(true);
        }
        if is_present(&to_path)? {
            return Err(SnapshotError::AlreadyExists(to.to_owned()));
        }
        match rename_no_replace(&from_path, &to_path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                Err(SnapshotError::AlreadyExists(to.to_owned()))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(io_error(&from_path, e)),
        }
    }

    /// Copies the snapshot of `from` to `to`, for a duplicated profile. Returns whether
    /// there was one. Fails with [`SnapshotError::AlreadyExists`] if `to` has one, and
    /// with the error of [`load`](Self::load) if the snapshot of `from` cannot be read.
    pub fn duplicate(&self, from: &str, to: &str) -> Result<bool, SnapshotError> {
        let Some(source) = self.load(from)? else {
            return Ok(false);
        };
        self.save(to, &mut StoredSnapshot::new(source.snapshot))?;
        Ok(true)
    }

    /// Deletes the snapshot of `profile`, readable or not. Returns whether there was one.
    pub fn delete(&self, profile: &str) -> Result<bool, SnapshotError> {
        let path = self.path_of(profile)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(io_error(&path, e)),
        }
    }

    /// Moves the snapshot of `profile` to a file no profile name reads, so that it is
    /// kept although its name is taken. Returns that file, if there was a snapshot.
    pub fn set_aside(&self, profile: &str) -> Result<Option<PathBuf>, SnapshotError> {
        let path = self.path_of(profile)?;
        if !is_present(&path)? {
            return Ok(None);
        }
        let mut n = 1u32;
        loop {
            let aside = self.dir.join(format!("{profile}.{EXTENSION}.aside-{n}"));
            if !is_present(&aside)? {
                match rename_no_replace(&path, &aside) {
                    Ok(()) => return Ok(Some(aside)),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(io_error(&path, e)),
                }
            }
            n += 1;
        }
    }

    fn path_of(&self, profile: &str) -> Result<PathBuf, SnapshotError> {
        match validate_name(profile) {
            Ok(()) => Ok(self.dir.join(format!("{profile}.{EXTENSION}"))),
            Err(StoreError::InvalidName { name, reason }) => {
                Err(SnapshotError::InvalidName { name, reason })
            }
            Err(_) => unreachable!("validating a name only fails with InvalidName"),
        }
    }
}

fn io_error(path: &Path, source: io::Error) -> SnapshotError {
    SnapshotError::Io {
        path: path.to_owned(),
        source,
    }
}

/// Whether something, a dangling symbolic link included, is at `path`.
fn is_present(path: &Path) -> Result<bool, SnapshotError> {
    exists(path).map_err(|e| io_error(path, e))
}

/// What is written, and all that is written. Kept apart from [`WmSnapshot`] so that the
/// format does not change when the types do. A new field is a new version, unless a file
/// without it is complete: `gone` came later, and is left out while it is empty.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    version: u32,
    workspaces: Vec<WorkspaceEntry>,
    windows: Vec<WindowEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    gone: Vec<PlaceEntry>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceEntry {
    name: String,
    monitor: MonitorId,
    visible: bool,
    focused: bool,
}

/// A workspace that does not exist at the moment, with the monitor it was on last.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlaceEntry {
    name: String,
    monitor: MonitorId,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WindowEntry {
    container: i64,
    x11: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    instance: Option<String>,
    workspace: String,
}

/// Only the version: read first, so that a file of another version is reported as that
/// whatever else is in it.
#[derive(Deserialize)]
struct Header {
    version: i64,
}

/// The number of a first line of the form `version = <integer>`, comments and blank lines
/// before it skipped, for a file that is not valid TOML.
fn first_line_version(text: &str) -> Option<i64> {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))?;
    let value = line
        .strip_prefix("version")?
        .trim_start()
        .strip_prefix('=')?;
    let value = value.split('#').next()?.trim();
    value.parse().ok()
}

fn render(snapshot: &WmSnapshot) -> Result<String, SnapshotError> {
    let file = File {
        version: FORMAT_VERSION,
        workspaces: snapshot
            .workspaces
            .iter()
            .map(|w| WorkspaceEntry {
                name: w.name.clone(),
                monitor: w.monitor.clone(),
                visible: w.visible,
                focused: w.focused,
            })
            .collect(),
        windows: snapshot
            .windows
            .iter()
            .map(|w| WindowEntry {
                container: w.id.container.get(),
                x11: w.id.x11.get(),
                class: w.class.clone(),
                instance: w.instance.clone(),
                workspace: w.workspace.clone(),
            })
            .collect(),
        gone: snapshot
            .gone
            .iter()
            .map(|place| PlaceEntry {
                name: place.name.clone(),
                monitor: place.monitor.clone(),
            })
            .collect(),
    };
    let mut doc = toml_edit::ser::to_document(&file).map_err(|e| SnapshotError::Invalid {
        profile: String::new(),
        message: e.to_string(),
    })?;
    // One `[[table]]` per entry instead of one long inline array, so that the file reads
    // and diffs line by line. An empty list stays `key = []`: it must still be there.
    for key in ["workspaces", "windows", "gone"] {
        if let Some(item) = doc.get_mut(key)
            && item.as_array().is_some_and(|a| !a.is_empty())
        {
            *item = match std::mem::take(item).into_array_of_tables() {
                Ok(tables) => toml_edit::Item::ArrayOfTables(tables),
                Err(unchanged) => unchanged,
            };
        }
    }
    Ok(doc.to_string())
}

fn parse(profile: &str, text: &str) -> Result<WmSnapshot, SnapshotError> {
    let invalid = |message: String| SnapshotError::Invalid {
        profile: profile.to_owned(),
        message,
    };
    let version = match toml_edit::de::from_str::<Header>(text) {
        Ok(header) => header.version,
        // A file of a later version may not be TOML any more as this version reads it. If
        // its first line still says which version it is, report that instead.
        Err(error) => match first_line_version(text) {
            Some(version) if version != i64::from(FORMAT_VERSION) => version,
            _ => return Err(invalid(error.to_string())),
        },
    };
    if version != i64::from(FORMAT_VERSION) {
        return Err(SnapshotError::UnsupportedVersion {
            profile: profile.to_owned(),
            version,
        });
    }
    let file: File = toml_edit::de::from_str(text).map_err(|e| invalid(e.to_string()))?;
    Ok(WmSnapshot {
        workspaces: file
            .workspaces
            .into_iter()
            .map(|w| WorkspaceSnapshot {
                name: w.name,
                monitor: w.monitor,
                visible: w.visible,
                focused: w.focused,
            })
            .collect(),
        windows: file
            .windows
            .into_iter()
            .map(|w| Window {
                id: WindowId {
                    container: ContainerId::new(w.container),
                    x11: X11WindowId::new(w.x11),
                },
                class: w.class,
                instance: w.instance,
                workspace: w.workspace,
            })
            .collect(),
        gone: file
            .gone
            .into_iter()
            .map(|place| WorkspacePlace {
                name: place.name,
                monitor: place.monitor,
            })
            .collect(),
    })
}

#[cfg(test)]
mod tests;
