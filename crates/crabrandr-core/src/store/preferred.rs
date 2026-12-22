//! The profile chosen last for each setup, of those that share its fingerprint (R-PROF-9).
//!
//! The file is a TOML table that the user may read and edit:
//!
//! ```toml
//! [setups]
//! "<fingerprint>" = "<profile name>"
//!
//! [times_chosen]
//! "<fingerprint>" = 3
//!
//! [kept_at]
//! "<fingerprint>" = 3
//! ```
//!
//! `times_chosen` counts the user's choices for a setup, so that a running daemon notices a
//! choice that changes no name. `kept_at` is that count when crabrandr last
//! [recorded](ProfileStore::keep_choice) a name of its own accord: the name in `setups` is
//! the user's choice only if the count has grown since.

use std::{fs, io, path::Path};

use toml_edit::{DocumentMut, Item, TableLike, Value};

use super::{ProfileStore, StoreError, io_error, match_profile, write_atomic};
use crate::model::{Fingerprint, Profile};

/// The file of the choices, in the store directory.
pub const PREFERRED_FILE: &str = "preferred.toml";

const SETUPS: &str = "setups";
const TIMES_CHOSEN: &str = "times_chosen";
const KEPT_AT: &str = "kept_at";

/// What [`ProfileStore::match_setup`] found.
#[derive(Debug)]
pub struct SetupMatch<'a> {
    /// The profile of the setup.
    pub profile: Option<&'a Profile>,
    /// Set when the user's choice could not be followed, for the caller to say so.
    pub fallback: Option<Fallback>,
}

/// Why the profile of a setup is the first one instead of the chosen one.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Fallback {
    /// The chosen profile is not among the readable profiles of the setup.
    #[error(
        "the profile chosen for this setup, `{0}`, is gone, unreadable or bound to another setup"
    )]
    Unavailable(String),
    /// The file of the choices cannot be read; the message says why.
    #[error("the profile chosen for this setup is unknown: {0}")]
    Unreadable(String),
}

impl ProfileStore {
    /// The profile of the setup with `fingerprint` among `profiles`, a listing of this
    /// store: the one [chosen](Self::choose) last if it is there, else the first
    /// ([`match_profile`]).
    pub fn match_setup<'a>(
        &self,
        profiles: impl IntoIterator<Item = &'a Profile>,
        fingerprint: &Fingerprint,
    ) -> SetupMatch<'a> {
        let (chosen, mut fallback) = match read(&self.root) {
            Ok(doc) => match chosen(&doc, fingerprint) {
                Ok(chosen) => (chosen, None),
                Err(error) => (None, Some(Fallback::Unreadable(error.to_string()))),
            },
            Err(error) => (None, Some(Fallback::Unreadable(error.to_string()))),
        };
        let profile = match_profile(profiles, fingerprint, chosen.as_deref());
        if let Some(chosen) = chosen
            && profile.is_none_or(|profile| profile.name != chosen)
        {
            fallback = Some(Fallback::Unavailable(chosen));
        }
        SetupMatch { profile, fallback }
    }

    /// The name recorded as [chosen](Self::choose) for the setup with `fingerprint`;
    /// `None` also when the file of choices cannot be read.
    pub fn choice(&self, fingerprint: &Fingerprint) -> Option<String> {
        chosen(&read(&self.root).ok()?, fingerprint).ok()?
    }

    /// How often the user has [chosen](Self::choose) a profile for the setup with
    /// `fingerprint`; `None` when the file of choices cannot be read.
    pub fn times_chosen(&self, fingerprint: &Fingerprint) -> Option<i64> {
        let doc = read(&self.root).ok()?;
        Some(count(&doc, TIMES_CHOSEN, fingerprint))
    }

    /// [`times_chosen`](Self::times_chosen) as it was when a name was last
    /// [kept](Self::keep_choice) for the setup; 0 if never, or when the file of choices
    /// cannot be read.
    pub fn kept_at(&self, fingerprint: &Fingerprint) -> i64 {
        read(&self.root).map_or(0, |doc| count(&doc, KEPT_AT, fingerprint))
    }

    /// Remembers `name` as the profile the user chose for the setup with `fingerprint`,
    /// and counts the choice. Writes no profile. A file of choices that cannot be read is
    /// left as it is.
    pub fn choose(&self, fingerprint: &Fingerprint, name: &str) -> Result<(), StoreError> {
        let mut doc = read(&self.root)?;
        chosen(&doc, fingerprint)?;
        set(&mut doc, SETUPS, fingerprint, name.into());
        let before = count(&doc, TIMES_CHOSEN, fingerprint);
        // Only an edit by hand leaves it above the count; this choice must count anyway.
        if count(&doc, KEPT_AT, fingerprint) > before {
            set(&mut doc, KEPT_AT, fingerprint, before.into());
        }
        let times = before.saturating_add(1);
        set(&mut doc, TIMES_CHOSEN, fingerprint, times.into());
        write(&self.root, &doc)
    }

    /// Records `name` for the setup so that it stays the one in use, which is no choice of
    /// the user's: nothing is counted.
    pub fn keep_choice(&self, fingerprint: &Fingerprint, name: &str) -> Result<(), StoreError> {
        let mut doc = read(&self.root)?;
        if chosen(&doc, fingerprint)?.as_deref() == Some(name) {
            return Ok(());
        }
        set(&mut doc, SETUPS, fingerprint, name.into());
        let times = count(&doc, TIMES_CHOSEN, fingerprint);
        if times > 0 {
            set(&mut doc, KEPT_AT, fingerprint, times.into());
        }
        write(&self.root, &doc)
    }
}

/// Sets the setup's entry in `table`. Something else than a table under that name is the
/// user's and left alone.
fn set(doc: &mut DocumentMut, table: &str, fingerprint: &Fingerprint, new: Value) {
    if doc.get(table).is_none() {
        doc[table] = toml_edit::table();
    }
    if let Some(table) = doc.get_mut(table).and_then(Item::as_table_like_mut) {
        put(table, fingerprint.as_str(), new);
    }
}

/// Sets `key` to `new`, keeping the comment on the line of the value it replaces.
fn put(table: &mut dyn TableLike, key: &str, mut new: Value) {
    if let Some(old) = table.get_mut(key).and_then(Item::as_value_mut) {
        *new.decor_mut() = old.decor().clone();
        *old = new;
    } else {
        table.insert(key, Item::Value(new));
    }
}

fn count(doc: &DocumentMut, table: &str, fingerprint: &Fingerprint) -> i64 {
    doc.get(table)
        .and_then(Item::as_table_like)
        .and_then(|table| table.get(fingerprint.as_str()))
        .and_then(Item::as_integer)
        .unwrap_or(0)
}

/// Points the choices of the profile `from` in the profile directory `dir` at `to`, or
/// drops them. Best effort: the profile is renamed or deleted already, and a choice left
/// behind is reported by the next match.
pub(super) fn follow(dir: &Path, from: &str, to: Option<&str>) {
    let Some(root) = dir.parent() else { return };
    let Ok(mut doc) = read(root) else { return };
    let Some(setups) = doc.get_mut(SETUPS).and_then(Item::as_table_like_mut) else {
        return;
    };
    let keys: Vec<String> = setups
        .iter()
        .filter(|(_, item)| item.as_str() == Some(from))
        .map(|(key, _)| key.to_owned())
        .collect();
    if keys.is_empty() {
        return;
    }
    for key in &keys {
        match to {
            Some(to) => put(setups, key, to.into()),
            None => {
                setups.remove(key);
            }
        }
    }
    let _ = write(root, &doc);
}

/// The name chosen for the setup; an error if its entry is not a name.
fn chosen(doc: &DocumentMut, fingerprint: &Fingerprint) -> Result<Option<String>, StoreError> {
    let setups: Option<&dyn TableLike> = doc.get(SETUPS).and_then(Item::as_table_like);
    let Some(entry) = setups.and_then(|setups| setups.get(fingerprint.as_str())) else {
        return Ok(None);
    };
    match entry.as_str() {
        Some(name) => Ok(Some(name.to_owned())),
        None => Err(invalid(format!(
            "the entry of `{fingerprint}` is not a profile name"
        ))),
    }
}

fn invalid(message: String) -> StoreError {
    StoreError::Invalid {
        name: PREFERRED_FILE.to_owned(),
        message,
    }
}

/// The file of choices in `root`; empty when there is none.
fn read(root: &Path) -> Result<DocumentMut, StoreError> {
    let path = root.join(PREFERRED_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        // A link to nowhere is not "no file": writing would replace the link.
        Err(e) if e.kind() == io::ErrorKind::NotFound => match fs::symlink_metadata(&path) {
            Ok(_) => return Err(StoreError::BrokenLink(PREFERRED_FILE.to_owned())),
            Err(_) => String::new(),
        },
        Err(e) => return Err(io_error(&path, e)),
    };
    let doc: DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| invalid(e.to_string().replace('\n', " ")))?;
    if doc.get(SETUPS).is_some_and(|item| !item.is_table_like()) {
        return Err(invalid(format!("`{SETUPS}` is not a table")));
    }
    Ok(doc)
}

fn write(root: &Path, doc: &DocumentMut) -> Result<(), StoreError> {
    let path = root.join(PREFERRED_FILE);
    write_atomic(&path, &doc.to_string()).map_err(|e| io_error(&path, e))
}
