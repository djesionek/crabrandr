use std::sync::atomic::{AtomicU32, Ordering};

use super::*;

/// A directory of its own, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "crabrandr-snapshot-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn store(&self) -> SnapshotStore {
        SnapshotStore::new(&self.0)
    }

    fn file(&self, profile: &str) -> PathBuf {
        self.0.join(SNAPSHOTS_DIR).join(format!("{profile}.toml"))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn edid_id(digit: char) -> MonitorId {
    format!("edid:{}", digit.to_string().repeat(64))
        .parse()
        .unwrap()
}

fn window(container: i64, x11: u32, class: Option<&str>, workspace: &str) -> Window {
    Window {
        id: WindowId {
            container: ContainerId::new(container),
            x11: X11WindowId::new(x11),
        },
        class: class.map(str::to_owned),
        instance: class.map(|c| c.to_lowercase()),
        workspace: workspace.to_owned(),
    }
}

fn snapshot() -> WmSnapshot {
    WmSnapshot {
        workspaces: vec![
            WorkspaceSnapshot {
                name: "1: web".to_owned(),
                monitor: MonitorId::Internal,
                visible: true,
                focused: false,
            },
            WorkspaceSnapshot {
                name: "2".to_owned(),
                monitor: edid_id('a'),
                visible: true,
                focused: true,
            },
        ],
        windows: vec![
            window(94_000_000_001, 0x0420_0007, Some("Firefox"), "1: web"),
            window(-3, u32::MAX, None, "2"),
        ],
        gone: Vec::new(),
    }
}

fn save(store: &SnapshotStore, profile: &str, snapshot: WmSnapshot) {
    store
        .save(profile, &mut StoredSnapshot::new(snapshot))
        .unwrap();
}

fn load(store: &SnapshotStore, profile: &str) -> WmSnapshot {
    store.load(profile).unwrap().unwrap().snapshot
}

#[test]
fn a_snapshot_survives_a_new_store_on_the_same_directory() {
    let dir = TempDir::new();
    save(&dir.store(), "docked", snapshot());
    assert!(dir.file("docked").is_file());
    assert_eq!(load(&dir.store(), "docked"), snapshot());
}

#[test]
fn an_empty_snapshot_round_trips() {
    let dir = TempDir::new();
    save(&dir.store(), "empty", WmSnapshot::default());
    assert_eq!(load(&dir.store(), "empty"), WmSnapshot::default());
}

#[test]
fn each_profile_has_its_own_file() {
    let dir = TempDir::new();
    let store = dir.store();
    save(&store, "docked", snapshot());
    save(&store, "laptop", WmSnapshot::default());
    assert_eq!(load(&store, "docked"), snapshot());
    assert_eq!(load(&store, "laptop"), WmSnapshot::default());
    assert!(dir.file("docked").is_file() && dir.file("laptop").is_file());
}

#[test]
fn only_the_snapshots_fields_reach_the_disk() {
    let dir = TempDir::new();
    save(&dir.store(), "docked", snapshot());
    let expected = r#"version = 1

[[workspaces]]
name = "1: web"
monitor = "internal"
visible = true
focused = false

[[workspaces]]
name = "2"
monitor = "edid:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
visible = true
focused = true

[[windows]]
container = 94000000001
x11 = 69206023
class = "Firefox"
instance = "firefox"
workspace = "1: web"

[[windows]]
container = -3
x11 = 4294967295
workspace = "2"
"#;
    assert_eq!(fs::read_to_string(dir.file("docked")).unwrap(), expected);
}

#[test]
fn a_write_leaves_only_the_file() {
    let dir = TempDir::new();
    let store = dir.store();
    let mut stored = StoredSnapshot::new(snapshot());
    store.save("docked", &mut stored).unwrap();
    stored.snapshot = WmSnapshot::default();
    store.save("docked", &mut stored).unwrap();
    let names: Vec<_> = fs::read_dir(dir.file("docked").parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, ["docked.toml"]);
    assert_eq!(load(&store, "docked"), WmSnapshot::default());
}

#[test]
fn a_profile_without_a_snapshot_has_none() {
    let dir = TempDir::new();
    assert!(dir.store().load("docked").unwrap().is_none());
    save(&dir.store(), "laptop", snapshot());
    assert!(dir.store().load("docked").unwrap().is_none());
}

#[test]
fn a_file_of_another_version_is_reported_and_left_alone() {
    let dir = TempDir::new();
    let store = dir.store();
    save(&store, "docked", snapshot());
    let text = fs::read_to_string(dir.file("docked"))
        .unwrap()
        .replace("version = 1", "version = 2\nsomething_new = true");
    fs::write(dir.file("docked"), &text).unwrap();

    assert!(matches!(
        store.load("docked"),
        Err(SnapshotError::UnsupportedVersion { version: 2, .. })
    ));
    assert!(matches!(
        store.save("docked", &mut StoredSnapshot::new(snapshot())),
        Err(SnapshotError::AlreadyExists(_))
    ));
    assert_eq!(fs::read_to_string(dir.file("docked")).unwrap(), text);
}

#[test]
fn a_future_file_that_is_not_toml_is_still_reported_by_its_version() {
    let dir = TempDir::new();
    let store = dir.store();
    fs::create_dir_all(dir.file("docked").parent().unwrap()).unwrap();
    for (text, version) in [
        ("version = 7\n{ not toml at all\n", Some(7)),
        ("# note\n\nversion = 3 # next\n<<<<\n", Some(3)),
        // The known version, or no readable version: invalid, not unsupported.
        ("version = 1\n{ not toml\n", None),
        ("{ not toml\nversion = 7\n", None),
        ("version = x\n{ not toml\n", None),
    ] {
        fs::write(dir.file("docked"), text).unwrap();
        match (store.load("docked"), version) {
            (Err(SnapshotError::UnsupportedVersion { version: got, .. }), Some(want)) => {
                assert_eq!(got, want);
            }
            (Err(SnapshotError::Invalid { .. }), None) => {}
            (other, _) => panic!("{text:?}: {other:?}"),
        }
        assert_eq!(fs::read_to_string(dir.file("docked")).unwrap(), text);
    }
}

#[test]
fn a_corrupt_file_is_an_error_not_a_panic() {
    let dir = TempDir::new();
    let store = dir.store();
    let good = {
        save(&store, "good", snapshot());
        fs::read_to_string(dir.file("good")).unwrap()
    };
    let cases = [
        ("", "no version"),
        ("version = ", "cut off"),
        ("not toml at all [[[", "not toml"),
        ("version = \"1\"\n", "version of the wrong type"),
        ("version = 1\n", "fields missing"),
        ("\0\0\0", "binary"),
        (&good.replace("visible = true", "visible = 7"), "wrong type"),
        (&good.replace("edid:aaaa", "edid:zzzz"), "bad monitor id"),
        (
            &good.replace("x11 = 4294967295", "x11 = -1"),
            "id out of range",
        ),
        (&format!("{good}title = \"x\"\n"), "extra field"),
        (
            &good.replace("focused = true", "title = \"x\""),
            "extra field",
        ),
    ];
    for (text, what) in cases {
        fs::write(dir.file("bad"), text).unwrap();
        let err = store.load("bad").expect_err(what);
        assert!(
            matches!(err, SnapshotError::Invalid { .. }),
            "{what}: {err}"
        );
        assert_eq!(fs::read_to_string(dir.file("bad")).unwrap(), text, "{what}");
    }
    fs::write(dir.file("bad"), [0xff, 0xfe, 0x00]).unwrap();
    assert!(matches!(store.load("bad"), Err(SnapshotError::Io { .. })));
}

#[test]
fn an_unreadable_file_is_replaced_only_after_an_explicit_delete() {
    let dir = TempDir::new();
    let store = dir.store();
    fs::create_dir_all(dir.file("docked").parent().unwrap()).unwrap();
    fs::write(dir.file("docked"), "garbage").unwrap();

    assert!(store.load("docked").is_err());
    assert!(matches!(
        store.save("docked", &mut StoredSnapshot::new(snapshot())),
        Err(SnapshotError::AlreadyExists(_))
    ));
    assert_eq!(fs::read_to_string(dir.file("docked")).unwrap(), "garbage");

    assert!(store.delete("docked").unwrap());
    save(&store, "docked", snapshot());
    assert_eq!(load(&store, "docked"), snapshot());
}

#[test]
fn a_file_changed_since_it_was_read_is_not_overwritten() {
    let dir = TempDir::new();
    let store = dir.store();
    save(&store, "docked", snapshot());
    let mut stored = store.load("docked").unwrap().unwrap();

    // The daemon's own writes in a row are fine.
    stored.snapshot.workspaces.pop();
    store.save("docked", &mut stored).unwrap();
    stored.snapshot.windows.pop();
    store.save("docked", &mut stored).unwrap();

    // Someone else's are not.
    let mut other = store.load("docked").unwrap().unwrap();
    other.snapshot = WmSnapshot::default();
    store.save("docked", &mut other).unwrap();
    stored.snapshot.windows.clear();
    assert!(matches!(
        store.save("docked", &mut stored),
        Err(SnapshotError::Changed(_))
    ));
    assert_eq!(load(&store, "docked"), WmSnapshot::default());

    // A file that vanished is a change too.
    store.delete("docked").unwrap();
    assert!(matches!(
        store.save("docked", &mut other),
        Err(SnapshotError::Changed(_))
    ));
    assert!(store.load("docked").unwrap().is_none());
}

#[test]
fn a_new_snapshot_does_not_replace_an_existing_one() {
    let dir = TempDir::new();
    let store = dir.store();
    save(&store, "docked", snapshot());
    assert!(matches!(
        store.save("docked", &mut StoredSnapshot::new(WmSnapshot::default())),
        Err(SnapshotError::AlreadyExists(_))
    ));
    // Nor does one read for another profile.
    let mut other = store.load("docked").unwrap().unwrap();
    save(&store, "laptop", WmSnapshot::default());
    assert!(matches!(
        store.save("laptop", &mut other),
        Err(SnapshotError::AlreadyExists(_))
    ));
    assert_eq!(load(&store, "laptop"), WmSnapshot::default());
}

#[test]
fn renaming_a_profile_moves_its_snapshot() {
    let dir = TempDir::new();
    let store = dir.store();
    save(&store, "docked", snapshot());
    assert!(store.rename("docked", "office").unwrap());
    assert!(store.load("docked").unwrap().is_none());
    assert_eq!(load(&store, "office"), snapshot());
    assert!(store.rename("office", "office").unwrap());
    assert_eq!(load(&store, "office"), snapshot());
}

#[test]
fn renaming_a_profile_without_a_snapshot_is_a_no_op() {
    let dir = TempDir::new();
    let store = dir.store();
    assert!(!store.rename("docked", "office").unwrap());
    save(&store, "laptop", snapshot());
    assert!(!store.rename("docked", "office").unwrap());
    assert!(store.load("office").unwrap().is_none());
}

#[test]
fn renaming_onto_an_existing_snapshot_fails_and_keeps_both() {
    let dir = TempDir::new();
    let store = dir.store();
    save(&store, "docked", snapshot());
    save(&store, "office", WmSnapshot::default());
    assert!(matches!(
        store.rename("docked", "office"),
        Err(SnapshotError::AlreadyExists(_))
    ));
    assert_eq!(load(&store, "docked"), snapshot());
    assert_eq!(load(&store, "office"), WmSnapshot::default());
}

#[test]
fn a_snapshot_that_cannot_be_read_still_follows_its_profile() {
    let dir = TempDir::new();
    let store = dir.store();
    fs::create_dir_all(dir.file("docked").parent().unwrap()).unwrap();
    fs::write(dir.file("docked"), "garbage").unwrap();
    assert!(store.rename("docked", "office").unwrap());
    assert_eq!(fs::read_to_string(dir.file("office")).unwrap(), "garbage");
    assert!(store.delete("office").unwrap());
    assert!(!dir.file("office").exists());
}

#[test]
fn deleting_a_profile_deletes_its_snapshot() {
    let dir = TempDir::new();
    let store = dir.store();
    save(&store, "docked", snapshot());
    save(&store, "laptop", snapshot());
    assert!(store.delete("docked").unwrap());
    assert!(store.load("docked").unwrap().is_none());
    assert!(!dir.file("docked").exists());
    assert_eq!(load(&store, "laptop"), snapshot());
    assert!(!store.delete("docked").unwrap());
}

#[test]
fn duplicating_a_profile_copies_its_snapshot() {
    let dir = TempDir::new();
    let store = dir.store();
    save(&store, "docked", snapshot());
    assert!(store.duplicate("docked", "docked-2").unwrap());
    assert_eq!(load(&store, "docked"), snapshot());
    assert_eq!(load(&store, "docked-2"), snapshot());

    // The copy is its own file.
    assert!(store.delete("docked").unwrap());
    assert_eq!(load(&store, "docked-2"), snapshot());
}

#[test]
fn duplicating_needs_a_snapshot_and_a_free_name() {
    let dir = TempDir::new();
    let store = dir.store();
    assert!(!store.duplicate("docked", "copy").unwrap());
    assert!(store.load("copy").unwrap().is_none());

    save(&store, "docked", snapshot());
    save(&store, "copy", WmSnapshot::default());
    assert!(matches!(
        store.duplicate("docked", "copy"),
        Err(SnapshotError::AlreadyExists(_))
    ));
    assert_eq!(load(&store, "copy"), WmSnapshot::default());

    fs::write(dir.file("docked"), "garbage").unwrap();
    assert!(store.duplicate("docked", "other").is_err());
    assert!(store.load("other").unwrap().is_none());
}

#[test]
fn names_that_are_not_file_names_are_refused() {
    let dir = TempDir::new();
    let store = dir.store();
    for name in ["", "../x", "a/b", ".hidden", " x"] {
        assert!(
            matches!(store.load(name), Err(SnapshotError::InvalidName { .. })),
            "{name:?}"
        );
        assert!(matches!(
            store.save(name, &mut StoredSnapshot::new(snapshot())),
            Err(SnapshotError::InvalidName { .. })
        ));
        assert!(matches!(
            store.rename("docked", name),
            Err(SnapshotError::InvalidName { .. })
        ));
        assert!(matches!(
            store.delete(name),
            Err(SnapshotError::InvalidName { .. })
        ));
    }
    assert!(!dir.0.join(SNAPSHOTS_DIR).exists());
}

#[test]
fn the_state_directory_is_created_on_the_first_write() {
    let dir = TempDir::new();
    let store = SnapshotStore::new(dir.0.join("state").join("crabrandr"));
    assert!(store.load("docked").unwrap().is_none());
    assert!(!dir.0.join("state").exists());
    save(&store, "docked", snapshot());
    assert_eq!(load(&store, "docked"), snapshot());
}

/// A snapshot with remembered places keeps them, in their order, and they go where the
/// snapshot goes: with a rename, a copy and a delete (R-WM-7, R-WM-8).
#[test]
fn remembered_places_are_kept_and_follow_the_profile() {
    let dir = TempDir::new();
    let store = dir.store();
    let mut with_places = snapshot();
    with_places.gone = ["9", "3"]
        .map(|name| WorkspacePlace {
            name: name.to_owned(),
            monitor: edid_id('b'),
        })
        .to_vec();
    save(&store, "docked", with_places.clone());
    assert_eq!(load(&store, "docked"), with_places);

    assert!(store.duplicate("docked", "copy").unwrap());
    assert!(store.rename("docked", "desk").unwrap());
    assert!(store.load("docked").unwrap().is_none());
    assert_eq!(load(&store, "desk"), with_places);
    assert!(store.delete("desk").unwrap());
    assert!(store.load("desk").unwrap().is_none());
    assert_eq!(load(&store, "copy"), with_places);
}

/// As written before places were remembered.
#[test]
fn a_file_without_remembered_places_is_read() {
    let dir = TempDir::new();
    save(&dir.store(), "docked", snapshot());
    let text = fs::read_to_string(dir.file("docked")).unwrap();
    assert!(!text.contains("gone"), "{text}");
    assert_eq!(load(&dir.store(), "docked").gone, []);
}
