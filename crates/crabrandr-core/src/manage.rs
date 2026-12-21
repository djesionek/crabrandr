//! Renaming, duplicating and deleting profiles (R-GUI-4) together with what hangs on a
//! profile's name: its workspace snapshot (R-WM-7) and the user's choice among the
//! profiles of a setup (R-PROF-9). Only files are touched: nothing is applied.
//!
//! None of these replaces an existing profile. A snapshot left under a name no profile has
//! belongs to nothing and is removed when the name is taken.
//!
//! Renaming and duplicating never change which profile a setup uses: without a recorded
//! choice that is the first by name, so the one used before is then recorded. A choice
//! that cannot be followed is left alone, as it must not turn into one that can be saved
//! over (R-PROF-7).

use crate::{
    model::{Fingerprint, Profile},
    store::{ProfileStore, StoreError},
    wm::persist::{SnapshotError, SnapshotStore},
};

/// Why a profile was not renamed, duplicated or deleted.
#[derive(Debug, thiserror::Error)]
pub enum ManageError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
}

/// Gives the profile `from` the name `to`. The lines returned are what the user should
/// know although it was done.
pub fn rename_profile(
    store: &ProfileStore,
    snapshots: &SnapshotStore,
    from: &str,
    to: &str,
) -> Result<Vec<String>, ManageError> {
    let profiles = store.profiles();
    let fingerprint = profiles.load(from)?.value.fingerprint;
    if from == to {
        return Ok(Vec::new());
    }
    free(store, snapshots, to)?;
    let before = chosen_or_first(store, &fingerprint)?;
    // The snapshot goes first: a daemon must not find the new name without it.
    let moved = snapshots.rename(from, to)?;
    if let Err(error) = profiles.rename(from, to) {
        // Unless the file did move and only its `name` key could not be rewritten.
        if moved && profiles.contains(from)? {
            snapshots.rename(to, from)?;
        }
        return Err(error.into());
    }
    let keep = before.map(|name| if name == from { to.to_owned() } else { name });
    Ok(keep_in_use(store, &fingerprint, keep))
}

/// Copies the profile `from`, comments and unknown keys included, under the name `to`.
pub fn duplicate_profile(
    store: &ProfileStore,
    snapshots: &SnapshotStore,
    from: &str,
    to: &str,
) -> Result<Vec<String>, ManageError> {
    let profiles = store.profiles();
    let fingerprint = profiles.load(from)?.value.fingerprint;
    free(store, snapshots, to)?;
    let before = chosen_or_first(store, &fingerprint)?;
    // First, so that a snapshot that cannot be read leaves no copy without it (R-WM-7).
    let copied = snapshots.duplicate(from, to)?;
    if let Err(error) = profiles.duplicate(from, to) {
        if copied {
            snapshots.delete(to)?;
        }
        return Err(error.into());
    }
    Ok(keep_in_use(store, &fingerprint, before))
}

/// Deletes the profile `name` and its snapshot, and says which profile its setup uses now
/// if it was the one in use.
pub fn delete_profile(
    store: &ProfileStore,
    snapshots: &SnapshotStore,
    name: &str,
) -> Result<Vec<String>, ManageError> {
    let profiles = store.profiles();
    // A file that cannot be read can be deleted too; its setup is then unknown.
    let fingerprint = profiles.load(name).ok().map(|p| p.value.fingerprint);
    let used = match &fingerprint {
        Some(fingerprint) => in_use(store, fingerprint)?.0,
        None => None,
    };
    profiles.delete(name)?;
    let mut notes = Vec::new();
    if let Err(error) = snapshots.delete(name) {
        notes.push(format!("its workspace snapshot was not removed: {error}"));
    }
    if let Some(fingerprint) = fingerprint
        && used.as_deref() == Some(name)
    {
        notes.push(match in_use(store, &fingerprint)?.0 {
            Some(next) => format!(
                "`{name}` was the profile of its setup; `{next}` is used for that setup now."
            ),
            None => format!("`{name}` was the only profile of its setup; it has none now."),
        });
    }
    Ok(notes)
}

/// Fails if a profile called `to` exists, and removes a snapshot nothing owns.
fn free(store: &ProfileStore, snapshots: &SnapshotStore, to: &str) -> Result<(), ManageError> {
    if store.profiles().contains(to)? {
        return Err(StoreError::AlreadyExists(to.to_owned()).into());
    }
    snapshots.delete(to)?;
    Ok(())
}

/// The name of the profile the setup uses, and whether the user's choice was followed or
/// there is none.
fn in_use(
    store: &ProfileStore,
    fingerprint: &Fingerprint,
) -> Result<(Option<String>, bool), StoreError> {
    let listing = store.profiles().list()?;
    let found = store.match_setup(
        listing.items.iter().map(|stored| &stored.value),
        fingerprint,
    );
    let name = found.profile.map(|profile: &Profile| profile.name.clone());
    Ok((name, found.fallback.is_none()))
}

fn chosen_or_first(
    store: &ProfileStore,
    fingerprint: &Fingerprint,
) -> Result<Option<String>, StoreError> {
    let (name, followed) = in_use(store, fingerprint)?;
    Ok(name.filter(|_| followed))
}

/// Records `keep` as the setup's choice if the setup would use another profile now.
fn keep_in_use(
    store: &ProfileStore,
    fingerprint: &Fingerprint,
    keep: Option<String>,
) -> Vec<String> {
    let Some(keep) = keep else {
        return Vec::new();
    };
    let kept = in_use(store, fingerprint).and_then(|(now, _)| {
        if now.as_deref() == Some(keep.as_str()) {
            Ok(())
        } else {
            store.choose(fingerprint, &keep)
        }
    });
    match kept {
        Ok(()) => Vec::new(),
        Err(error) => vec![format!(
            "`{keep}` could not be recorded as the profile of its setup: {error}"
        )],
    }
}

#[cfg(test)]
mod tests;
