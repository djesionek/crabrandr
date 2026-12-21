//! Renaming, duplicating and deleting profiles (R-GUI-4) together with what hangs on a
//! profile's name: its workspace snapshot (R-WM-7) and the user's choice among the
//! profiles of a setup (R-PROF-9). Only files are touched: nothing is applied.
//!
//! None of these replaces an existing profile. A snapshot left under a name no profile has,
//! as after a rename by hand, is kept when the name is taken: it is set aside under a file
//! name no profile reads, and is not restored for the new owner of the name.
//!
//! Renaming and duplicating never change which profile a setup uses: without a recorded
//! choice that is the first by name, so the one used before is then recorded. A choice
//! that cannot be followed is left alone, as it must not turn into one that can be saved
//! over (R-PROF-7); a name that it holds, or that would change the profile used in its
//! place, is refused.

use crate::{
    model::{Fingerprint, Profile},
    store::{Fallback, ProfileStore, StoreError, match_profile},
    wm::persist::{SnapshotError, SnapshotStore},
};

/// Why a profile was not renamed, duplicated or deleted.
#[derive(Debug, thiserror::Error)]
pub enum ManageError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
    #[error(
        "`{0}` is the profile recorded as chosen for this setup, which is gone or \
         unreadable; taking the name would make the setup use this one: choose another"
    )]
    ChosenName(String),
    #[error(
        "`{0}` would change which profile this setup uses, and the recorded choice cannot \
         be followed: choose another name"
    )]
    WouldChangeUsed(String),
    /// It failed after a snapshot was set aside, which `notes` say.
    #[error("{error}. {notes}")]
    After {
        error: Box<ManageError>,
        notes: String,
    },
}

/// `result`, its error saying what `notes` say was done before it failed.
fn telling<T>(notes: &[String], result: Result<T, ManageError>) -> Result<T, ManageError> {
    result.map_err(|error| {
        if notes.is_empty() {
            error
        } else {
            ManageError::After {
                error: Box::new(error),
                notes: notes.join(" "),
            }
        }
    })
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
    free(store, to)?;
    keeps_used(store, &fingerprint, Some(from), to)?;
    let before = chosen_or_first(store, &fingerprint)?;
    let mut notes = clear(snapshots, to)?;
    // The snapshot goes first: a daemon must not find the new name without it.
    let moved = telling(&notes, snapshots.rename(from, to).map_err(Into::into))?;
    if let Err(error) = profiles.rename(from, to) {
        // The file may have moved, with only its `name` key left to rewrite.
        let unmoved = profiles
            .contains(from)
            .and_then(|old| Ok(old || !profiles.contains(to)?));
        if telling(&notes, unmoved.map_err(Into::into))? {
            if moved {
                put_back(snapshots, from, to);
            }
            return telling(&notes, Err(error.into()));
        }
        notes.push(format!(
            "it was renamed, but the `name` key in its file was not rewritten: {error}"
        ));
    }
    let keep = before.map(|name| if name == from { to.to_owned() } else { name });
    notes.extend(keep_in_use(store, &fingerprint, keep));
    Ok(notes)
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
    free(store, to)?;
    keeps_used(store, &fingerprint, None, to)?;
    let before = chosen_or_first(store, &fingerprint)?;
    let mut notes = clear(snapshots, to)?;
    // First, so that a snapshot that cannot be read leaves no copy without it (R-WM-7).
    let copied = telling(&notes, snapshots.duplicate(from, to).map_err(Into::into))?;
    if let Err(error) = profiles.duplicate(from, to) {
        if copied {
            telling(&notes, snapshots.delete(to).map_err(Into::into))?;
        }
        return telling(&notes, Err(error.into()));
    }
    notes.extend(keep_in_use(store, &fingerprint, before));
    Ok(notes)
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
    // As the daemon compares them: no snapshot is an empty one.
    let recorded = snapshots.load(name).ok().flatten().map(|s| s.snapshot);
    let recorded = recorded.unwrap_or_default();
    profiles.delete(name)?;
    let mut notes = Vec::new();
    if let Err(error) = snapshots.delete(name) {
        notes.push(format!("its workspace snapshot was not removed: {error}"));
    }
    if let Some(fingerprint) = fingerprint
        && used.as_deref() == Some(name)
    {
        let Some(next) = in_use(store, &fingerprint)?.0 else {
            notes.push(format!(
                "`{name}` was the only profile of its setup; it has none now."
            ));
            return Ok(notes);
        };
        notes.push(format!(
            "`{name}` was the profile of its setup; `{next}` is used for that setup now."
        ));
        // A running daemon then holds recording (R-GUI-4).
        let holds = match snapshots.load(&next) {
            Ok(None) => false,
            Ok(Some(stored)) => stored.snapshot != recorded,
            Err(_) => true,
        };
        if holds {
            notes.push(
                "If that setup is connected now, later window arrangements are not recorded \
                 until the display changes or a layout is applied."
                    .to_owned(),
            );
        }
    }
    Ok(notes)
}

/// Fails if a profile called `to` exists.
fn free(store: &ProfileStore, to: &str) -> Result<(), ManageError> {
    if store.profiles().contains(to)? {
        return Err(StoreError::AlreadyExists(to.to_owned()).into());
    }
    Ok(())
}

/// Sets aside a snapshot under the free name `to`, and says so.
fn clear(snapshots: &SnapshotStore, to: &str) -> Result<Vec<String>, SnapshotError> {
    Ok(snapshots
        .set_aside(to)?
        .map(|aside| {
            format!(
                "A workspace snapshot of an earlier `{to}` was kept as {}.",
                aside.display()
            )
        })
        .into_iter()
        .collect())
}

/// Gives `from` its snapshot back after a rename that failed. One saved under `from` in the
/// meantime, as by a daemon, is set aside. Best effort: the caller reports why the rename
/// failed.
fn put_back(snapshots: &SnapshotStore, from: &str, to: &str) {
    let _ = snapshots
        .set_aside(from)
        .and_then(|_| snapshots.rename(to, from));
}

/// With a recorded choice that cannot be followed, nothing may be recorded in its place
/// (R-PROF-7), so a new name `to` is refused if the choice holds it or the setup would use
/// another profile with it. `renamed` is the profile that gives up its name.
fn keeps_used(
    store: &ProfileStore,
    fingerprint: &Fingerprint,
    renamed: Option<&str>,
    to: &str,
) -> Result<(), ManageError> {
    let mut profiles: Vec<Profile> = store
        .profiles()
        .list()?
        .items
        .into_iter()
        .map(|stored| stored.value)
        .collect();
    let found = store.match_setup(&profiles, fingerprint);
    let Some(fallback) = found.fallback else {
        return Ok(());
    };
    if matches!(&fallback, Fallback::Unavailable(chosen) if chosen == to) {
        return Err(ManageError::ChosenName(to.to_owned()));
    }
    let Some(used) = found.profile.cloned() else {
        return Ok(());
    };
    let expected = if Some(used.name.as_str()) == renamed {
        to
    } else {
        &used.name
    };
    let mut new = used.clone();
    new.name = to.to_owned();
    new.fingerprint = match renamed {
        Some(from) => match profiles.iter().position(|p| p.name == from) {
            Some(at) => profiles.remove(at).fingerprint,
            None => return Ok(()),
        },
        None => fingerprint.clone(),
    };
    profiles.push(new);
    profiles.sort_by(|a, b| a.name.cmp(&b.name));
    match match_profile(&profiles, fingerprint, None) {
        Some(now) if now.name != expected => Err(ManageError::WouldChangeUsed(to.to_owned())),
        _ => Ok(()),
    }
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
            store.keep_choice(fingerprint, &keep)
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
