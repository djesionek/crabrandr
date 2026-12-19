//! Profile and layout files (R-PROF-5, R-PROF-6, R-MIG-3).
//!
//! A [`ProfileStore`] works inside one directory that the caller picks; where that is
//! (`$XDG_CONFIG_HOME/crabrandr`) is the binary's decision. Inside it:
//!
//! - `profiles/<name>.toml`: one file per [`Profile`].
//! - `layouts/<name>.toml`: one file per [`UnboundLayout`], a layout not yet bound to a
//!   setup (R-MIG-3). They are in a directory of their own so that listing profiles never
//!   meets them, and listed separately.
//!
//! Files are human-editable. Reading keeps the TOML document next to the parsed value, and
//! saving writes the value back into that document, so comments, formatting and keys this
//! program does not know survive a load-modify-save cycle (R-PROF-5). Writes are atomic: a
//! temporary file in the same directory, then a rename.
//!
//! The file name is the name of the item. If a file's `name` key disagrees with its file
//! name, as after renaming the file by hand, the file name wins when it is read.
//!
//! Matching a setup to a profile is [`match_profile`], a pure function (R-DMN-1).

mod merge;
mod name;

use std::{
    fs, io,
    marker::PhantomData,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use toml_edit::DocumentMut;

use crate::model::{Fingerprint, Layout, Profile};

pub use name::{MAX_NAME_LEN, generated_name};

/// Directory of profile files inside the store directory.
pub const PROFILES_DIR: &str = "profiles";
/// Directory of unbound layout files inside the store directory.
pub const LAYOUTS_DIR: &str = "layouts";

const EXTENSION: &str = "toml";

/// Why a store operation failed.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("`{name}` is not valid: {message}")]
    Invalid { name: String, message: String },
    #[error("`{name}` cannot be used as a name: {reason}")]
    InvalidName { name: String, reason: &'static str },
    #[error("`{0}` already exists")]
    AlreadyExists(String),
    #[error("`{0}` does not exist")]
    NotFound(String),
}

/// Something with a name that the store keeps in a file of that name.
pub trait Record: Serialize + DeserializeOwned {
    fn name(&self) -> &str;
    fn set_name(&mut self, name: String);
}

impl Record for Profile {
    fn name(&self) -> &str {
        &self.name
    }
    fn set_name(&mut self, name: String) {
        self.name = name;
    }
}

/// A layout that belongs to no setup yet, for example an imported ARandR script that does
/// not fit the connected monitors (R-MIG-3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnboundLayout {
    pub name: String,
    pub layout: Layout,
}

impl Record for UnboundLayout {
    fn name(&self) -> &str {
        &self.name
    }
    fn set_name(&mut self, name: String) {
        self.name = name;
    }
}

/// A value read from a file, with the document it came from. Change [`Stored::value`] and
/// hand the whole thing to [`Collection::save`] to keep everything else in the file.
#[derive(Debug, Clone)]
pub struct Stored<T> {
    pub value: T,
    doc: DocumentMut,
}

impl<T> Stored<T> {
    /// A value that has no file yet.
    pub fn new(value: T) -> Self {
        Self {
            value,
            doc: DocumentMut::new(),
        }
    }
}

/// The result of listing a collection: what could be read, and what could not. A file that
/// is broken does not hide the others.
#[derive(Debug)]
pub struct Listing<T> {
    /// Sorted by name.
    pub items: Vec<Stored<T>>,
    /// Name and error of each file that could not be read, sorted by name.
    pub problems: Vec<(String, StoreError)>,
}

/// The files of one kind in one directory.
#[derive(Debug, Clone)]
pub struct Collection<T> {
    dir: PathBuf,
    kind: PhantomData<fn() -> T>,
}

impl<T: Record> Collection<T> {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            kind: PhantomData,
        }
    }

    fn path_of(&self, name: &str) -> Result<PathBuf, StoreError> {
        name::validate(name)?;
        Ok(self.dir.join(format!("{name}.{EXTENSION}")))
    }

    /// Whether an item called `name` exists.
    pub fn contains(&self, name: &str) -> Result<bool, StoreError> {
        let path = self.path_of(name)?;
        path.try_exists().map_err(|e| io_error(&path, e))
    }

    /// Reads every item. A missing directory is an empty collection.
    pub fn list(&self) -> Result<Listing<T>, StoreError> {
        let mut listing = Listing {
            items: Vec::new(),
            problems: Vec::new(),
        };
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(listing),
            Err(e) => return Err(io_error(&self.dir, e)),
        };
        let mut files = Vec::new();
        for entry in entries {
            let path = entry.map_err(|e| io_error(&self.dir, e))?.path();
            if path.extension().is_some_and(|e| e == EXTENSION) && path.is_file() {
                files.push(path);
            }
        }
        files.sort();
        for path in files {
            let Some(name) = path.file_stem().map(|s| s.to_string_lossy().into_owned()) else {
                continue;
            };
            match self.read(&name, &path) {
                Ok(stored) => listing.items.push(stored),
                Err(e) => listing.problems.push((name, e)),
            }
        }
        Ok(listing)
    }

    /// Reads the item called `name`.
    pub fn load(&self, name: &str) -> Result<Stored<T>, StoreError> {
        let path = self.path_of(name)?;
        self.read(name, &path)
    }

    fn read(&self, name: &str, path: &Path) -> Result<Stored<T>, StoreError> {
        name::validate(name)?;
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(StoreError::NotFound(name.to_owned()));
            }
            Err(e) => return Err(io_error(path, e)),
        };
        let invalid = |message: String| StoreError::Invalid {
            name: name.to_owned(),
            message,
        };
        let doc: DocumentMut = text
            .parse()
            .map_err(|e: toml_edit::TomlError| invalid(e.to_string()))?;
        let mut value: T =
            toml_edit::de::from_document(doc.clone()).map_err(|e| invalid(e.to_string()))?;
        value.set_name(name.to_owned());
        Ok(Stored { value, doc })
    }

    /// Writes a new item. Fails if one of that name exists.
    pub fn create(&self, value: T) -> Result<(), StoreError> {
        let name = value.name().to_owned();
        if self.contains(&name)? {
            return Err(StoreError::AlreadyExists(name));
        }
        self.save(&Stored::new(value))
    }

    /// Writes `stored` to the file named by its value, replacing the file's content but
    /// keeping the comments and unknown keys it was read with. Writing a value under a new
    /// name makes a copy; use [`Collection::rename`] to move one.
    pub fn save(&self, stored: &Stored<T>) -> Result<(), StoreError> {
        let name = stored.value.name();
        let path = self.path_of(name)?;
        let text =
            merge::render(&stored.value, &stored.doc).map_err(|message| StoreError::Invalid {
                name: name.to_owned(),
                message,
            })?;
        write_atomic(&self.dir, &path, &text).map_err(|e| io_error(&path, e))
    }

    /// Gives the item `from` the name `to`. Fails if `to` exists.
    pub fn rename(&self, from: &str, to: &str) -> Result<(), StoreError> {
        if from == to {
            self.load(from)?;
            return Ok(());
        }
        self.duplicate(from, to)?;
        self.delete(from)
    }

    /// Copies the item `from` under the name `to`, comments and unknown keys included.
    /// Fails if `to` exists.
    pub fn duplicate(&self, from: &str, to: &str) -> Result<Stored<T>, StoreError> {
        let mut copy = self.load(from)?;
        if self.contains(to)? {
            return Err(StoreError::AlreadyExists(to.to_owned()));
        }
        copy.value.set_name(to.to_owned());
        self.save(&copy)?;
        Ok(copy)
    }

    /// Deletes the item called `name`.
    pub fn delete(&self, name: &str) -> Result<(), StoreError> {
        let path = self.path_of(name)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Err(StoreError::NotFound(name.to_owned()))
            }
            Err(e) => Err(io_error(&path, e)),
        }
    }

    /// `base` if no item has that name, else `base-2`, `base-3`, and so on.
    pub fn unique_name(&self, base: &str) -> Result<String, StoreError> {
        if !self.contains(base)? {
            return Ok(base.to_owned());
        }
        for n in 2u32.. {
            let candidate = format!("{base}-{n}");
            if !self.contains(&candidate)? {
                return Ok(candidate);
            }
        }
        unreachable!("an unused suffix exists")
    }
}

/// Profiles and unbound layouts in one directory.
#[derive(Debug, Clone)]
pub struct ProfileStore {
    profiles: Collection<Profile>,
    layouts: Collection<UnboundLayout>,
}

impl ProfileStore {
    /// A store in `root`. Nothing is read or created until it is used; directories are
    /// created on the first write.
    pub fn new(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref();
        Self {
            profiles: Collection::new(root.join(PROFILES_DIR)),
            layouts: Collection::new(root.join(LAYOUTS_DIR)),
        }
    }

    pub fn profiles(&self) -> &Collection<Profile> {
        &self.profiles
    }

    /// Layouts not bound to a setup (R-MIG-3).
    pub fn layouts(&self) -> &Collection<UnboundLayout> {
        &self.layouts
    }
}

/// The profile for `fingerprint`, or `None` (R-DMN-1). Fingerprints are compared whole.
///
/// If several profiles carry the fingerprint, which can happen after a profile is
/// duplicated, the first in iteration order wins; a listing is sorted by name.
pub fn match_profile<'a>(
    profiles: impl IntoIterator<Item = &'a Profile>,
    fingerprint: &Fingerprint,
) -> Option<&'a Profile> {
    profiles
        .into_iter()
        .find(|profile| &profile.fingerprint == fingerprint)
}

fn io_error(path: &Path, source: io::Error) -> StoreError {
    StoreError::Io {
        path: path.to_owned(),
        source,
    }
}

/// Writes `text` to `target` through a temporary file in `dir`, so a reader sees the old
/// file or the new one, never half of it.
fn write_atomic(dir: &Path, target: &Path, text: &str) -> io::Result<()> {
    use io::Write;
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".write-{}-{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&tmp, target)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests;
