use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
};

use super::*;
use crate::{
    model::{Hooks, Layout, MonitorId, OutputConfig},
    store::PREFERRED_FILE,
    wm::{WmSnapshot, WorkspaceSnapshot, persist::StoredSnapshot},
};

/// A config and state directory, removed on drop.
struct Dirs(PathBuf);

impl Dirs {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "crabrandr-manage-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn store(&self) -> ProfileStore {
        ProfileStore::new(self.0.join("config"))
    }

    fn snapshots(&self) -> SnapshotStore {
        SnapshotStore::new(self.0.join("state"))
    }

    fn add(&self, name: &str) {
        let profile = Profile {
            name: name.to_owned(),
            fingerprint: fingerprint(),
            layout: Layout {
                outputs: [(MonitorId::Internal, OutputConfig::Disabled)].into(),
            },
            hooks: Hooks::default(),
        };
        self.store().profiles().create(profile).unwrap();
    }

    /// Gives `name` a snapshot with one workspace of that name.
    fn record(&self, name: &str, workspace: &str) {
        let snapshot = WmSnapshot {
            workspaces: vec![WorkspaceSnapshot {
                name: workspace.to_owned(),
                monitor: MonitorId::Internal,
                visible: true,
                focused: true,
            }],
            ..Default::default()
        };
        self.snapshots()
            .save(name, &mut StoredSnapshot::new(snapshot))
            .unwrap();
    }

    fn workspace(&self, name: &str) -> Option<String> {
        let stored = self.snapshots().load(name).unwrap()?;
        Some(stored.snapshot.workspaces[0].name.clone())
    }

    fn names(&self) -> Vec<String> {
        let listing = self.store().profiles().list().unwrap();
        listing.items.into_iter().map(|s| s.value.name).collect()
    }

    fn used(&self) -> Option<String> {
        in_use(&self.store(), &fingerprint()).unwrap().0
    }

    fn preferred(&self) -> String {
        fs::read_to_string(self.0.join("config").join(PREFERRED_FILE)).unwrap_or_default()
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fingerprint() -> Fingerprint {
    Fingerprint::new("setup")
}

fn exists_already(result: Result<Vec<String>, ManageError>) -> bool {
    matches!(
        result,
        Err(ManageError::Store(StoreError::AlreadyExists(_)))
    )
}

#[test]
fn a_rename_takes_the_snapshot_and_the_preference_along() {
    let dirs = Dirs::new();
    dirs.add("a");
    dirs.add("b");
    dirs.record("b", "web");
    dirs.store().choose(&fingerprint(), "b").unwrap();

    let notes = rename_profile(&dirs.store(), &dirs.snapshots(), "b", "c").unwrap();

    assert_eq!(notes, Vec::<String>::new());
    assert_eq!(dirs.names(), ["a", "c"]);
    assert_eq!(dirs.workspace("b"), None);
    assert_eq!(dirs.workspace("c").as_deref(), Some("web"));
    assert_eq!(dirs.used().as_deref(), Some("c"));
}

#[test]
fn a_rename_does_not_change_which_profile_the_setup_uses() {
    // Nothing recorded: the first by name is used, and `z` would no longer be first.
    let dirs = Dirs::new();
    dirs.add("a");
    dirs.add("b");
    rename_profile(&dirs.store(), &dirs.snapshots(), "a", "z").unwrap();
    assert_eq!(dirs.used().as_deref(), Some("z"));

    // Nor does another one that becomes the first take over.
    let dirs = Dirs::new();
    dirs.add("b");
    dirs.add("c");
    rename_profile(&dirs.store(), &dirs.snapshots(), "c", "a").unwrap();
    assert_eq!(dirs.used().as_deref(), Some("b"));
}

#[test]
fn a_rename_onto_an_existing_profile_changes_nothing() {
    let dirs = Dirs::new();
    dirs.add("a");
    dirs.add("b");
    dirs.record("a", "one");
    dirs.record("b", "two");

    assert!(exists_already(rename_profile(
        &dirs.store(),
        &dirs.snapshots(),
        "a",
        "b"
    )));

    assert_eq!(dirs.names(), ["a", "b"]);
    assert_eq!(dirs.workspace("a").as_deref(), Some("one"));
    assert_eq!(dirs.workspace("b").as_deref(), Some("two"));
}

#[test]
fn a_snapshot_no_profile_owns_does_not_pass_to_a_new_name() {
    let dirs = Dirs::new();
    dirs.add("a");
    dirs.record("left", "old");
    rename_profile(&dirs.store(), &dirs.snapshots(), "a", "left").unwrap();
    assert_eq!(dirs.workspace("left"), None);

    dirs.record("gone", "old");
    duplicate_profile(&dirs.store(), &dirs.snapshots(), "left", "gone").unwrap();
    assert_eq!(dirs.workspace("gone"), None);
}

#[test]
fn a_name_that_cannot_be_used_leaves_everything_as_it_was() {
    let dirs = Dirs::new();
    dirs.add("a");
    dirs.record("a", "one");
    for result in [
        rename_profile(&dirs.store(), &dirs.snapshots(), "a", "../up"),
        duplicate_profile(&dirs.store(), &dirs.snapshots(), "a", ""),
    ] {
        assert!(matches!(
            result,
            Err(ManageError::Store(StoreError::InvalidName { .. }))
        ));
    }
    assert_eq!(dirs.names(), ["a"]);
    assert_eq!(dirs.workspace("a").as_deref(), Some("one"));
}

#[test]
fn a_duplicate_gets_a_snapshot_of_its_own() {
    let dirs = Dirs::new();
    dirs.add("b");
    dirs.record("b", "web");

    // `a` sorts first: the setup stays with `b`.
    duplicate_profile(&dirs.store(), &dirs.snapshots(), "b", "a").unwrap();

    assert_eq!(dirs.names(), ["a", "b"]);
    assert_eq!(dirs.workspace("a").as_deref(), Some("web"));
    assert_eq!(dirs.workspace("b").as_deref(), Some("web"));
    assert_eq!(dirs.used().as_deref(), Some("b"));
    dirs.snapshots().delete("a").unwrap();
    assert_eq!(dirs.workspace("b").as_deref(), Some("web"));
}

#[test]
fn a_duplicate_onto_an_existing_profile_changes_nothing() {
    let dirs = Dirs::new();
    dirs.add("a");
    dirs.add("b");
    dirs.record("b", "two");
    assert!(exists_already(duplicate_profile(
        &dirs.store(),
        &dirs.snapshots(),
        "a",
        "b"
    )));
    assert_eq!(dirs.workspace("b").as_deref(), Some("two"));
}

#[test]
fn a_snapshot_that_cannot_be_read_stops_a_duplicate_but_not_a_rename() {
    let dirs = Dirs::new();
    dirs.add("a");
    let file = dirs.0.join("state/snapshots/a.toml");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "not a snapshot").unwrap();

    let copied = duplicate_profile(&dirs.store(), &dirs.snapshots(), "a", "b");
    assert!(matches!(copied, Err(ManageError::Snapshot(_))));
    assert_eq!(dirs.names(), ["a"]);

    rename_profile(&dirs.store(), &dirs.snapshots(), "a", "b").unwrap();
    let moved = dirs.0.join("state/snapshots/b.toml");
    assert_eq!(fs::read_to_string(moved).unwrap(), "not a snapshot");
}

#[test]
fn deleting_the_profile_in_use_deletes_its_snapshot_and_says_what_is_used_now() {
    let dirs = Dirs::new();
    dirs.add("a");
    dirs.add("b");
    dirs.record("a", "one");
    dirs.record("b", "two");
    dirs.store().choose(&fingerprint(), "b").unwrap();

    let notes = delete_profile(&dirs.store(), &dirs.snapshots(), "b").unwrap();

    assert_eq!(
        notes,
        [
            "`b` was the profile of its setup; `a` is used for that setup now.",
            HELD_NOTE
        ]
    );
    assert_eq!(dirs.names(), ["a"]);
    assert_eq!(dirs.workspace("b"), None);
    assert_eq!(dirs.workspace("a").as_deref(), Some("one"));
    assert!(!dirs.preferred().contains('b'), "{}", dirs.preferred());

    let notes = delete_profile(&dirs.store(), &dirs.snapshots(), "a").unwrap();
    assert_eq!(
        notes,
        ["`a` was the only profile of its setup; it has none now."]
    );
}

const HELD_NOTE: &str = "If that setup is connected now, later window arrangements are not \
                         recorded until the display changes or a layout is applied.";

#[test]
fn a_delete_says_that_recording_stops_only_when_the_successor_has_another_snapshot() {
    for (successor, held) in [(None, false), (Some("same"), false), (Some("other"), true)] {
        let dirs = Dirs::new();
        dirs.add("a");
        dirs.add("b");
        dirs.record("a", "same");
        if let Some(workspace) = successor {
            dirs.record("b", workspace);
        }
        let notes = delete_profile(&dirs.store(), &dirs.snapshots(), "a").unwrap();
        assert_eq!(
            notes.contains(&HELD_NOTE.to_owned()),
            held,
            "{successor:?}: {notes:?}"
        );
    }
}

#[test]
fn a_duplicate_that_fails_after_setting_a_snapshot_aside_says_where_it_is() {
    let dirs = Dirs::new();
    dirs.add("desk");
    fs::create_dir_all(dirs.0.join("state/snapshots")).unwrap();
    fs::write(dirs.0.join("state/snapshots/desk.toml"), "?").unwrap();
    dirs.record("copy", "orphan");

    let error = duplicate_profile(&dirs.store(), &dirs.snapshots(), "desk", "copy").unwrap_err();

    let aside = set_aside(&dirs);
    assert!(error.to_string().contains(&aside[0].0), "{error}");
    assert!(matches!(error, ManageError::After { .. }), "{error:?}");
}

#[cfg(unix)]
#[test]
fn a_rename_that_fails_after_setting_a_snapshot_aside_says_where_it_is() {
    let dirs = Dirs::new();
    dirs.add("desk");
    dirs.record("home", "orphan");
    let _locked = ReadOnly::new(dirs.0.join("config/profiles"));

    let error = rename_profile(&dirs.store(), &dirs.snapshots(), "desk", "home").unwrap_err();

    let aside = set_aside(&dirs);
    assert!(error.to_string().contains(&aside[0].0), "{error}");
}

#[test]
fn deleting_a_profile_that_is_not_in_use_says_nothing() {
    let dirs = Dirs::new();
    dirs.add("a");
    dirs.add("b");
    let notes = delete_profile(&dirs.store(), &dirs.snapshots(), "b").unwrap();
    assert_eq!(notes, Vec::<String>::new());
    assert_eq!(dirs.used().as_deref(), Some("a"));
}

#[test]
fn a_choice_that_cannot_be_followed_is_not_replaced() {
    let dirs = Dirs::new();
    dirs.add("b");
    dirs.add("c");
    dirs.store()
        .choose(&fingerprint(), "removed-by-hand")
        .unwrap();
    let before = dirs.preferred();

    // Neither changes that `b` is the first.
    rename_profile(&dirs.store(), &dirs.snapshots(), "c", "d").unwrap();
    duplicate_profile(&dirs.store(), &dirs.snapshots(), "b", "e").unwrap();

    assert_eq!(dirs.preferred(), before);
    assert_eq!(dirs.used().as_deref(), Some("b"));
}

#[test]
fn a_name_held_by_a_choice_that_cannot_be_followed_is_refused() {
    let dirs = Dirs::new();
    dirs.add("aa");
    dirs.add("cc");
    dirs.record("cc", "web");
    dirs.store().choose(&fingerprint(), "gone").unwrap();

    for result in [
        rename_profile(&dirs.store(), &dirs.snapshots(), "cc", "gone"),
        duplicate_profile(&dirs.store(), &dirs.snapshots(), "aa", "gone"),
    ] {
        assert!(
            matches!(result, Err(ManageError::ChosenName(_))),
            "{result:?}"
        );
    }

    assert_eq!(dirs.names(), ["aa", "cc"]);
    assert_eq!(dirs.used().as_deref(), Some("aa"));
    assert_eq!(dirs.workspace("cc").as_deref(), Some("web"));
}

#[test]
fn a_name_that_would_change_the_profile_used_without_the_choice_is_refused() {
    let dirs = Dirs::new();
    dirs.add("aa");
    dirs.add("bb");
    dirs.store().choose(&fingerprint(), "gone").unwrap();

    for result in [
        rename_profile(&dirs.store(), &dirs.snapshots(), "aa", "zz"),
        rename_profile(&dirs.store(), &dirs.snapshots(), "bb", "a"),
        duplicate_profile(&dirs.store(), &dirs.snapshots(), "bb", "a"),
    ] {
        assert!(
            matches!(result, Err(ManageError::WouldChangeUsed(_))),
            "{result:?}"
        );
    }
    assert_eq!(dirs.names(), ["aa", "bb"]);

    // The one used keeps its place under another name.
    rename_profile(&dirs.store(), &dirs.snapshots(), "aa", "ab").unwrap();
    assert_eq!(dirs.used().as_deref(), Some("ab"));
}

/// The snapshot files that no profile name reads.
fn set_aside(dirs: &Dirs) -> Vec<(String, String)> {
    let mut files: Vec<(String, String)> = fs::read_dir(dirs.0.join("state/snapshots"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e != "toml"))
        .map(|path| {
            (
                path.file_name().unwrap().to_string_lossy().into_owned(),
                fs::read_to_string(path).unwrap(),
            )
        })
        .collect();
    files.sort();
    files
}

#[test]
fn a_snapshot_left_by_a_rename_by_hand_is_kept_when_its_name_is_taken_again() {
    let dirs = Dirs::new();
    dirs.add("office");
    dirs.record("office", "newer");
    dirs.record("desk", "old");

    let notes = rename_profile(&dirs.store(), &dirs.snapshots(), "office", "desk").unwrap();

    assert_eq!(dirs.workspace("desk").as_deref(), Some("newer"));
    let aside = set_aside(&dirs);
    assert_eq!(aside.len(), 1);
    assert!(aside[0].1.contains("old"), "{aside:?}");
    assert!(notes[0].contains(&aside[0].0), "{notes:?}");

    // A second one does not replace the first.
    dirs.record("copy", "older");
    duplicate_profile(&dirs.store(), &dirs.snapshots(), "desk", "copy").unwrap();
    dirs.store().profiles().delete("copy").unwrap();
    duplicate_profile(&dirs.store(), &dirs.snapshots(), "desk", "copy").unwrap();
    assert_eq!(set_aside(&dirs).len(), 3);
}

#[test]
fn a_snapshot_saved_under_the_old_name_meanwhile_does_not_stop_putting_back() {
    let dirs = Dirs::new();
    dirs.record("new", "original");
    dirs.record("old", "stray");

    put_back(&dirs.snapshots(), "old", "new");

    assert_eq!(dirs.workspace("old").as_deref(), Some("original"));
    assert_eq!(dirs.workspace("new"), None);
    assert!(set_aside(&dirs)[0].1.contains("stray"));
}

/// Makes `dir` refuse new and renamed files until dropped. No use as root.
#[cfg(unix)]
struct ReadOnly(PathBuf);

#[cfg(unix)]
impl ReadOnly {
    fn new(dir: PathBuf) -> Self {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        Self(dir)
    }
}

#[cfg(unix)]
impl Drop for ReadOnly {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
    }
}

#[cfg(unix)]
#[test]
fn a_profile_that_cannot_be_written_leaves_the_snapshots_as_they_were() {
    let dirs = Dirs::new();
    dirs.add("a");
    dirs.record("a", "one");
    let _locked = ReadOnly::new(dirs.0.join("config/profiles"));

    assert!(rename_profile(&dirs.store(), &dirs.snapshots(), "a", "b").is_err());
    assert!(duplicate_profile(&dirs.store(), &dirs.snapshots(), "a", "c").is_err());

    assert_eq!(dirs.workspace("a").as_deref(), Some("one"));
    assert_eq!(dirs.workspace("b"), None);
    assert_eq!(dirs.workspace("c"), None);
}

#[cfg(unix)]
#[test]
fn a_rename_whose_name_key_cannot_be_rewritten_is_still_completed() {
    let dirs = Dirs::new();
    dirs.add("b");
    dirs.add("c");
    dirs.record("c", "web");
    let elsewhere = dirs.0.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    let file = dirs.0.join("config/profiles/c.toml");
    fs::rename(&file, elsewhere.join("c.toml")).unwrap();
    std::os::unix::fs::symlink(elsewhere.join("c.toml"), &file).unwrap();
    let _locked = ReadOnly::new(elsewhere);

    // `a` sorts before `b`, which stays the one used.
    let notes = rename_profile(&dirs.store(), &dirs.snapshots(), "c", "a").unwrap();

    assert!(notes[0].contains("`name` key"), "{notes:?}");
    assert_eq!(dirs.names(), ["a", "b"]);
    assert_eq!(dirs.workspace("a").as_deref(), Some("web"));
    assert_eq!(dirs.used().as_deref(), Some("b"));
}
