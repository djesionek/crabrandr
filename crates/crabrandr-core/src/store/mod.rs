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
//! Matching a setup to a profile is [`ProfileStore::match_setup`] (R-DMN-1): among the
//! profiles of the setup, the one the user chose last, else the first. The choices are kept
//! in [`PREFERRED_FILE`], next to the two directories and apart from the profile files, so
//! rewriting a profile cannot lose them.

mod merge;
mod name;
mod preferred;

use std::{
    fs, io,
    marker::PhantomData,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use toml_edit::DocumentMut;

use crate::model::{Fingerprint, Layout, Profile};

pub(crate) use name::validate as validate_name;
pub use name::{MAX_NAME_LEN, generated_name};
pub use preferred::{Fallback, PREFERRED_FILE, SetupMatch};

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
    #[error("`{0}` is a symbolic link to a file that does not exist")]
    BrokenLink(String),
    #[error("`{0}` has no outputs; a layout needs at least one")]
    NoOutputs(String),
    #[error("`{0}` was changed on disk since it was read; read it again")]
    Changed(String),
}

/// Something with a name that the store keeps in a file of that name.
pub trait Record: Serialize + DeserializeOwned {
    fn name(&self) -> &str;
    fn set_name(&mut self, name: String);
    /// Whether the layout configures no output at all. Such a value is never written.
    fn has_no_outputs(&self) -> bool;
    /// Called once the file of the item `from` in `dir` has become that of `to`.
    fn renamed(_dir: &Path, _from: &str, _to: &str) {}
    /// Called once the file of the item `name` in `dir` was deleted.
    fn deleted(_dir: &Path, _name: &str) {}
}

impl Record for Profile {
    fn name(&self) -> &str {
        &self.name
    }
    fn set_name(&mut self, name: String) {
        self.name = name;
    }
    fn has_no_outputs(&self) -> bool {
        self.layout.outputs.is_empty()
    }
    fn renamed(dir: &Path, from: &str, to: &str) {
        preferred::follow(dir, from, Some(to));
    }
    fn deleted(dir: &Path, name: &str) {
        preferred::follow(dir, name, None);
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
    fn has_no_outputs(&self) -> bool {
        self.layout.outputs.is_empty()
    }
}

/// A value read from a file, with the document it came from. Change [`Stored::value`] and
/// hand the whole thing to [`Collection::save`] to keep everything else in the file. A save
/// refreshes the document, and fails if the file changed on disk since it was read.
#[derive(Debug, Clone)]
pub struct Stored<T> {
    pub value: T,
    doc: DocumentMut,
    /// The file's text as last read or written, and the name of that file. `None` for a
    /// value that has no file yet.
    on_disk: Option<(String, String)>,
}

impl<T> Stored<T> {
    /// A value that has no file yet.
    pub fn new(value: T) -> Self {
        Self {
            value,
            doc: DocumentMut::new(),
            on_disk: None,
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
        exists(&path).map_err(|e| io_error(&path, e))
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
            // A symbolic link counts even when its target is missing: it is reported as a
            // problem by `read`, not left out.
            let is_item = path.extension().is_some_and(|e| e == EXTENSION)
                && fs::symlink_metadata(&path)
                    .is_ok_and(|m| m.file_type().is_file() || m.file_type().is_symlink());
            if let (true, Some(name)) = (is_item, path.file_stem()) {
                files.push((name.to_string_lossy().into_owned(), path.clone()));
            }
        }
        // By name, not by path: the extension must not take part in the order.
        files.sort();
        for (name, path) in files {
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
        let text = match read_text(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(if exists(path).unwrap_or(false) {
                    StoreError::BrokenLink(name.to_owned())
                } else {
                    StoreError::NotFound(name.to_owned())
                });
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
        Ok(Stored {
            value,
            doc,
            on_disk: Some((name.to_owned(), text)),
        })
    }

    /// Writes a new item. Fails if one of that name exists.
    pub fn create(&self, value: T) -> Result<(), StoreError> {
        self.save(&mut Stored::new(value))
    }

    /// Writes `stored` to the file named by its value, replacing the file's content but
    /// keeping the comments and unknown keys it was read with. A symlink is written
    /// through to its target, and the file's mode is kept.
    ///
    /// Fails with [`StoreError::Changed`] if the file is no longer what was read, with
    /// [`StoreError::AlreadyExists`] if the value has no file yet (or was read under
    /// another name) and one of that name exists, and with [`StoreError::NoOutputs`] if
    /// the layout has no outputs. On success `stored` matches the file again.
    pub fn save(&self, stored: &mut Stored<T>) -> Result<(), StoreError> {
        let name = stored.value.name();
        let expected = match &stored.on_disk {
            Some((read_as, text)) if read_as == name => Some(text.clone()),
            _ => None,
        };
        self.write(stored, expected.as_deref())
    }

    fn write(&self, stored: &mut Stored<T>, expected: Option<&str>) -> Result<(), StoreError> {
        let name = stored.value.name().to_owned();
        let path = self.path_of(&name)?;
        let text = self.render(stored)?;
        let current = match read_text(&path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(io_error(&path, e)),
        };
        // A link to a missing file reads as absent but is not free: writing would replace
        // the link.
        let taken = current.is_some() || exists(&path).map_err(|e| io_error(&path, e))?;
        match (expected, current.as_deref()) {
            (None, _) if taken => return Err(StoreError::AlreadyExists(name)),
            (None, _) => {}
            (Some(a), Some(b)) if a == b => {}
            _ => return Err(StoreError::Changed(name)),
        }
        write_atomic(&path, &text).map_err(|e| io_error(&path, e))?;
        stored.doc = text
            .parse()
            .map_err(|e: toml_edit::TomlError| StoreError::Invalid {
                name: name.clone(),
                message: e.to_string(),
            })?;
        stored.on_disk = Some((name, text));
        Ok(())
    }

    /// Checks that `stored` can be written and gives its text.
    fn render(&self, stored: &Stored<T>) -> Result<String, StoreError> {
        let name = stored.value.name();
        if stored.value.has_no_outputs() {
            return Err(StoreError::NoOutputs(name.to_owned()));
        }
        merge::render(&stored.value, &stored.doc).map_err(|message| StoreError::Invalid {
            name: name.to_owned(),
            message,
        })
    }

    /// Gives the item `from` the name `to`. Fails if `to` exists.
    ///
    /// Everything that can fail is checked before the file moves. The file is then renamed
    /// in one step, so the item is never in both places, and never replaces a file that
    /// appeared in the meantime where the system can refuse that (Linux, on file systems
    /// that support it; elsewhere there is a short window between the check and the
    /// rename). Its `name` key is rewritten afterwards; until then the file name already
    /// decides the name.
    pub fn rename(&self, from: &str, to: &str) -> Result<(), StoreError> {
        let mut item = self.load(from)?;
        if from == to {
            return Ok(());
        }
        let (from_path, to_path) = (self.path_of(from)?, self.path_of(to)?);
        let read_text = item.on_disk.as_ref().map(|(_, text)| text.clone());
        item.value.set_name(to.to_owned());
        self.render(&item)?;
        if self.contains(to)? {
            return Err(StoreError::AlreadyExists(to.to_owned()));
        }
        rename_no_replace(&from_path, &to_path).map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => StoreError::AlreadyExists(to.to_owned()),
            _ => io_error(&from_path, e),
        })?;
        T::renamed(&self.dir, from, to);
        self.write(&mut item, read_text.as_deref())
    }

    /// Copies the item `from` under the name `to`, comments and unknown keys included.
    /// Fails if `to` exists.
    pub fn duplicate(&self, from: &str, to: &str) -> Result<Stored<T>, StoreError> {
        let mut copy = self.load(from)?;
        copy.value.set_name(to.to_owned());
        copy.on_disk = None;
        self.save(&mut copy)?;
        Ok(copy)
    }

    /// Deletes the item called `name`.
    pub fn delete(&self, name: &str) -> Result<(), StoreError> {
        let path = self.path_of(name)?;
        match fs::remove_file(&path) {
            Ok(()) => {
                T::deleted(&self.dir, name);
                Ok(())
            }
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
    root: PathBuf,
    profiles: Collection<Profile>,
    layouts: Collection<UnboundLayout>,
}

impl ProfileStore {
    /// A store in `root`. Nothing is read or created until it is used; directories are
    /// created on the first write.
    pub fn new(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref();
        Self {
            root: root.to_owned(),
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
/// Several profiles may carry the fingerprint. The one called `preferred` wins if it is
/// among them, else the first in iteration order; a listing is sorted by name.
pub fn match_profile<'a>(
    profiles: impl IntoIterator<Item = &'a Profile>,
    fingerprint: &Fingerprint,
    preferred: Option<&str>,
) -> Option<&'a Profile> {
    let mut first = None;
    for profile in profiles {
        if &profile.fingerprint != fingerprint {
            continue;
        }
        if preferred == Some(profile.name.as_str()) {
            return Some(profile);
        }
        first.get_or_insert(profile);
    }
    first
}

fn io_error(path: &Path, source: io::Error) -> StoreError {
    StoreError::Io {
        path: path.to_owned(),
        source,
    }
}

/// The text of the regular file at `path`, a link to one followed. Anything else, a FIFO
/// or a link to one included, is an error and not waited for: the daemon reads every
/// profile to bound its answers, and opening a FIFO without `NONBLOCK` would wait for a
/// writer. The type is asked of what was opened, so nothing can swap the path in between.
fn read_text(path: &Path) -> io::Result<String> {
    use rustix::fs::{Mode, OFlags};
    use std::io::Read;
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let mut file = match rustix::io::retry_on_intr(|| rustix::fs::open(path, flags, Mode::empty()))
    {
        Ok(fd) => fs::File::from(fd),
        // A socket, say, cannot be opened at all.
        Err(_) if fs::metadata(path).is_ok_and(|m| !m.is_file()) => {
            return Err(io::Error::other("not a file"));
        }
        Err(e) => return Err(e.into()),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a file"));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

/// Whether something, a dangling symbolic link included, is at `path`.
pub(crate) fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Renames `from` to `to`, failing with `AlreadyExists` instead of replacing `to`.
pub(crate) fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use rustix::{
            fs::{CWD, RenameFlags, renameat_with},
            io::Errno,
        };
        match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
            Ok(()) => return Ok(()),
            // The file system cannot refuse to replace: check first instead.
            Err(Errno::INVAL | Errno::NOSYS) => {}
            Err(e) => return Err(e.into()),
        }
    }
    if exists(to)? {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    fs::rename(from, to)
}

/// Writes `text` to `target` through a temporary file next to it, so a reader sees the old
/// file or the new one, never half of it. A symlink is followed and its target replaced;
/// the mode of an existing file is kept.
pub(crate) fn write_atomic(target: &Path, text: &str) -> io::Result<()> {
    let target = match fs::canonicalize(target) {
        Ok(real) => real,
        Err(e) if e.kind() == io::ErrorKind::NotFound => target.to_owned(),
        Err(e) => return Err(e),
    };
    let permissions = fs::metadata(&target).ok().map(|meta| meta.permissions());
    replace_file(&target, text, permissions)
}

/// [`write_atomic`] for a file that is this program's own: whatever is at `target` is
/// replaced, a symlink included, and nothing it points to is touched. Only a regular file
/// hands its permission bits on, with read and write for the owner added.
pub(crate) fn write_atomic_no_follow(target: &Path, text: &str) -> io::Result<()> {
    let permissions = match fs::symlink_metadata(target) {
        Ok(meta) if meta.is_file() => Some(fs::Permissions::from_mode(
            meta.permissions().mode() & 0o777 | 0o600,
        )),
        Ok(_) => None,
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    replace_file(target, text, permissions)
}

/// Renames a new file holding `text` over `target`, giving it `permissions` if any.
fn replace_file(target: &Path, text: &str, permissions: Option<fs::Permissions>) -> io::Result<()> {
    use io::Write;
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let dir = target.parent().unwrap_or(Path::new("."));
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
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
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
