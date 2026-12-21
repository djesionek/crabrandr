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
        ["`b` was the profile of its setup; `a` is used for that setup now."]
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

    rename_profile(&dirs.store(), &dirs.snapshots(), "b", "z").unwrap();
    duplicate_profile(&dirs.store(), &dirs.snapshots(), "c", "a").unwrap();

    assert_eq!(dirs.preferred(), before);
}
