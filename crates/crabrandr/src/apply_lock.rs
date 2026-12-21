//! The lock that lets one process at a time apply layouts with the record of a state
//! directory (SPEC §7 case 11, R-GUI-6).
//!
//! Whoever applies runs the recovery first, which takes back any trial it finds recorded.
//! Without a lock, a CLI apply or a daemon that starts would take back the trial an editor
//! runs in its own process while the editor still counts down, and the editor's helper
//! that takes the trial back when the editor is killed could take back a trial that is not
//! its own. So whoever applies with the engine holds this lock: an in-process apply while
//! it runs, an editor's in-process trial until it ends, the daemon from before its first
//! recovery until it exits, and the editor's helper while it takes a trial back. Whoever
//! takes the lock settles a record left behind before anything else, as the recovery does.
//!
//! The lock is an `flock` on `apply.lock` in the state directory: the system lets go of it
//! when its holder ends, however it ends.

use std::{
    fs::{DirBuilder, File, OpenOptions, TryLockError},
    io,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

/// The lock file's name in the state directory.
pub const LOCK_FILE: &str = "apply.lock";

/// Said when the lock is held elsewhere.
pub const BUSY: &str = "another crabrandr process is applying a layout or running a trial \
                        (an editor without the daemon, say); try again once it has ended";

/// Where the lock of `state_dir` is.
pub fn path(state_dir: &Path) -> PathBuf {
    state_dir.join(LOCK_FILE)
}

/// Opens the lock file of `state_dir`, creating the directory (mode 700) and the file
/// (mode 600) if needed. Takes nothing yet: see [`try_lock`].
pub fn open(state_dir: &Path) -> io::Result<File> {
    if !state_dir.is_dir() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(state_dir)?;
    }
    let path = path(state_dir);
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        // Never waits on a FIFO put in its place.
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits().cast_signed())
        .open(&path)
        .and_then(|file| {
            // A lock on something that is no file would not be one.
            if file.metadata()?.is_file() {
                Ok(file)
            } else {
                Err(io::Error::other(format!(
                    "{} is not a file",
                    path.display()
                )))
            }
        })
}

/// Takes the lock on `file`, opened by [`open`], if nobody holds it: `true` when it is
/// taken. It is held until `file` is closed.
pub fn try_lock(file: &File) -> io::Result<bool> {
    #[cfg(test)]
    wait_out_forks(file);
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// Unit tests only. Other tests of the same binary start processes, and between fork and
/// exec a child holds a copy of every descriptor, so a lock just released stays taken for
/// that instant. Waits for it to come free, for a bounded time.
#[cfg(test)]
fn wait_out_forks(file: &File) {
    let start = std::time::Instant::now();
    while start.elapsed() < std::time::Duration::from_secs(1) {
        match file.try_lock() {
            // Taken here; taking it again with the same file succeeds.
            Err(TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            _ => return,
        }
    }
}

/// [`open`] and [`try_lock`]: the lock file, held until it is closed, or `None` when
/// someone else holds the lock.
pub fn try_take(state_dir: &Path) -> io::Result<Option<File>> {
    let file = open(state_dir)?;
    Ok(try_lock(&file)?.then_some(file))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    #[test]
    fn one_holder_at_a_time_until_it_lets_go() {
        let dir = TempDir::new();
        let state = dir.path().join("state");
        let held = try_take(&state).unwrap().expect("nobody holds it");
        assert!(try_take(&state).unwrap().is_none());
        drop(held);
        assert!(try_take(&state).unwrap().is_some());
    }

    #[test]
    fn a_lock_let_go_an_instant_later_is_taken() {
        let dir = TempDir::new();
        // As a child another test forked holds it until its exec.
        let held = try_take(dir.path()).unwrap().expect("nobody holds it");
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(held);
        });
        assert!(try_take(dir.path()).unwrap().is_some());
        release.join().unwrap();
    }

    #[test]
    fn something_that_is_no_file_in_its_place_is_an_error() {
        let dir = TempDir::new();
        std::fs::create_dir_all(path(dir.path())).unwrap();
        assert!(try_take(dir.path()).is_err());
        // A device opens, but a lock on it would be no lock on crabrandr's file.
        let other = TempDir::new();
        std::os::unix::fs::symlink("/dev/null", path(other.path())).unwrap();
        let error = try_take(other.path()).unwrap_err();
        assert!(error.to_string().ends_with("is not a file"), "{error}");
    }
}
