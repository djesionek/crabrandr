//! The file that holds the [`ApplyRecord`] of an apply under way.
//!
//! An [`ApplyJournal`] works inside a state directory that the caller picks
//! (`$XDG_STATE_HOME/crabrandr` is the binary's decision). It holds at most one record, in
//! [`JOURNAL_FILE`]: a TOML file that starts with `version`, then `kind`, and the tables
//! `previous` and `target`, each a resolved layout. Writes are atomic, so a reader finds the
//! old record or the new one, never half. Unlike a profile write, a record write does not
//! follow a link at the record path: it replaces the link.

use std::{
    fs,
    io::{self, Read},
    os::fd::OwnedFd,
    path::{Path, PathBuf},
};

use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};

use super::{ApplyRecord, RecordKind};
use crate::model::ResolvedLayout;
use crate::store::write_atomic_no_follow;

/// Name of the record file inside the state directory.
pub const JOURNAL_FILE: &str = "apply-journal.toml";

/// The file format this program writes and reads.
pub const FORMAT_VERSION: u32 = 1;

/// Why the record could not be read, written or removed.
#[derive(Debug, thiserror::Error)]
pub enum JournalError {
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    /// The file is there but holds no record this program can use: not UTF-8 text, not
    /// valid TOML, a field missing or wrong, or another version.
    #[error("the apply record is not valid: {0}")]
    Invalid(String),
}

/// The record file in one state directory. See the [module docs](super).
#[derive(Debug, Clone)]
pub struct ApplyJournal {
    path: PathBuf,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    version: u32,
    kind: RecordKind,
    previous: ResolvedLayout,
    target: ResolvedLayout,
}

#[derive(Deserialize)]
struct Header {
    version: i64,
}

impl ApplyJournal {
    /// The journal in `state_dir`. Nothing is read or created until it is used; the
    /// directory is created on the first write.
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        Self {
            path: state_dir.as_ref().join(JOURNAL_FILE),
        }
    }

    /// Where the record is kept.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes `record`, replacing any record there.
    pub fn write(&self, record: &ApplyRecord) -> Result<(), JournalError> {
        let file = File {
            version: FORMAT_VERSION,
            kind: record.kind,
            previous: record.previous.clone(),
            target: record.target.clone(),
        };
        let text =
            toml_edit::ser::to_string(&file).map_err(|e| JournalError::Invalid(e.to_string()))?;
        write_atomic_no_follow(&self.path, &text).map_err(|e| self.io_error(e))
    }

    /// The record, or `None` if there is none. [`JournalError::Invalid`] means a file is
    /// there that cannot be used. Never blocks on something that is not a regular file (a
    /// FIFO, say): that is a [`JournalError::Io`] that says "not a file".
    pub fn read(&self) -> Result<Option<ApplyRecord>, JournalError> {
        let text = match read_text(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            // Bytes that are not UTF-8 are no record, as unparsable text is none.
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                return Err(JournalError::Invalid(format!("not UTF-8 text: {e}")));
            }
            Err(e) => return Err(self.io_error(e)),
        };
        let invalid = |e: toml_edit::de::Error| JournalError::Invalid(e.to_string());
        let header: Header = toml_edit::de::from_str(&text).map_err(invalid)?;
        if header.version != i64::from(FORMAT_VERSION) {
            return Err(JournalError::Invalid(format!(
                "version {} is not known; only version {FORMAT_VERSION} is",
                header.version
            )));
        }
        let file: File = toml_edit::de::from_str(&text).map_err(invalid)?;
        Ok(Some(ApplyRecord {
            kind: file.kind,
            previous: file.previous,
            target: file.target,
        }))
    }

    /// Removes the record. No record is not an error.
    pub fn remove(&self) -> Result<(), JournalError> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(self.io_error(e)),
        }
    }

    /// `source` with the record's path; for a directory there, what to do about it instead
    /// of what the system call said.
    fn io_error(&self, source: io::Error) -> JournalError {
        let source = if fs::metadata(&self.path).is_ok_and(|m| m.is_dir()) {
            io::Error::new(source.kind(), "it is a directory; remove it")
        } else {
            source
        };
        JournalError::Io {
            path: self.path.clone(),
            source,
        }
    }
}

/// The text of the regular file at `path`.
fn read_text(path: &Path) -> io::Result<String> {
    read_text_with(path, |path, flags| {
        rustix::fs::open(path, flags, Mode::empty())
    })
}

/// [`read_text`] with the `open` call passed in, so a test can interrupt it.
pub(super) fn read_text_with(
    path: &Path,
    mut open: impl FnMut(&Path, OFlags) -> rustix::io::Result<OwnedFd>,
) -> io::Result<String> {
    let not_a_file = || io::Error::other("not a file");
    // Without `NONBLOCK`, opening a FIFO waits for a writer. The type is asked of what was
    // opened, so nothing can swap the path in between.
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let mut file = match rustix::io::retry_on_intr(|| open(path, flags)) {
        Ok(fd) => fs::File::from(fd),
        // A socket, say, cannot be opened at all.
        Err(_) if fs::metadata(path).is_ok_and(|m| !m.is_file()) => return Err(not_a_file()),
        Err(e) => return Err(e.into()),
    };
    if !file.metadata()?.is_file() {
        return Err(not_a_file());
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}
