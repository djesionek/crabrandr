use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
};

use super::*;
use crate::identity::{EdidInfo, MonitorIdentity};
use crate::model::{Hooks, MonitorId, OutputConfig, OutputSettings, Position, RequestedMode};

/// A directory of its own, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "crabrandr-store-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn store(&self) -> ProfileStore {
        ProfileStore::new(&self.0)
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

fn enabled(width: u32, x: i32) -> OutputConfig {
    OutputConfig::Enabled(OutputSettings {
        mode: RequestedMode {
            width,
            height: 1080,
            refresh: None,
            interlaced: false,
        },
        position: Position { x, y: 0 },
        rotation: Default::default(),
        reflection: Default::default(),
        scale: Default::default(),
        primary: false,
    })
}

fn profile(name: &str, fingerprint: &str) -> Profile {
    Profile {
        name: name.to_owned(),
        fingerprint: Fingerprint::new(fingerprint),
        layout: Layout {
            outputs: [
                (MonitorId::Internal, enabled(1920, 0)),
                (edid_id('a'), enabled(2560, 1920)),
            ]
            .into(),
        },
        hooks: Hooks::default(),
    }
}

fn monitor(id: MonitorId, model: Option<&str>) -> MonitorIdentity {
    MonitorIdentity {
        id,
        info: Some(EdidInfo {
            manufacturer: "DEL".to_owned(),
            product_code: 0xa0c4,
            serial: None,
            serial_text: None,
            model_name: model.map(str::to_owned),
            checksum_ok: true,
        }),
    }
}

fn names(listing: &Listing<Profile>) -> Vec<&str> {
    listing
        .items
        .iter()
        .map(|s| s.value.name.as_str())
        .collect()
}

fn files_in(dir: &Path) -> Vec<String> {
    let mut files: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    files.sort();
    files
}

#[test]
fn one_file_per_profile_and_layouts_listed_separately() {
    let tmp = TempDir::new();
    let store = tmp.store();
    assert!(store.profiles().list().unwrap().items.is_empty());
    assert!(store.layouts().list().unwrap().items.is_empty());

    store.profiles().create(profile("desk", "fp-desk")).unwrap();
    store.profiles().create(profile("away", "fp-away")).unwrap();
    store
        .layouts()
        .create(UnboundLayout {
            name: "imported".to_owned(),
            layout: profile("x", "y").layout,
        })
        .unwrap();

    assert_eq!(
        files_in(&tmp.0.join("profiles")),
        ["away.toml", "desk.toml"]
    );
    assert_eq!(files_in(&tmp.0.join("layouts")), ["imported.toml"]);
    let profiles = store.profiles().list().unwrap();
    assert_eq!(names(&profiles), ["away", "desk"]);
    assert!(profiles.problems.is_empty());
    let layouts = store.layouts().list().unwrap();
    assert_eq!(layouts.items.len(), 1);
    assert_eq!(layouts.items[0].value.name, "imported");
    assert_eq!(layouts.items[0].value.layout, profile("x", "y").layout);

    let loaded = store.profiles().load("desk").unwrap();
    assert_eq!(loaded.value, profile("desk", "fp-desk"));
}

#[test]
fn writes_leave_no_temporary_files() {
    let tmp = TempDir::new();
    let store = tmp.store();
    store.profiles().create(profile("desk", "fp")).unwrap();
    let mut stored = store.profiles().load("desk").unwrap();
    stored.value.hooks.post_apply = vec!["true".to_owned()];
    store.profiles().save(&mut stored).unwrap();
    assert_eq!(files_in(&tmp.0.join("profiles")), ["desk.toml"]);
}

const HAND_EDITED: &str = r#"# My desk at work. Keep this comment.
name = "desk"
fingerprint = "fp-desk" # trailing note
future_key = { nested = 1 }

[layout.outputs.internal]
# the laptop panel
state = "enabled"
mode = { width = 1920, height = 1080 }
position = { x = 0, y = 0 }
primary = true
vendor_note = "kept"

[layout.outputs."edid:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]
state = "enabled"
mode = { width = 2560, height = 1080 }
position = { x = 1920, y = 0 }

[extras]
# a table this program has never heard of
answer = 42
"#;

fn write_profile_file(tmp: &TempDir, name: &str, text: &str) {
    let dir = tmp.0.join("profiles");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(format!("{name}.toml")), text).unwrap();
}

fn read_profile_file(tmp: &TempDir, name: &str) -> String {
    fs::read_to_string(tmp.0.join("profiles").join(format!("{name}.toml"))).unwrap()
}

#[test]
fn comments_and_unknown_keys_survive_load_modify_save() {
    let tmp = TempDir::new();
    write_profile_file(&tmp, "desk", HAND_EDITED);
    let store = tmp.store();

    let mut stored = store.profiles().load("desk").unwrap();
    stored.value.hooks.post_apply = vec!["notify-send done".to_owned()];
    stored.value.layout.outputs.remove(&edid_id('a'));
    stored
        .value
        .layout
        .outputs
        .insert(edid_id('b'), enabled(1280, 1920));
    if let Some(OutputConfig::Enabled(s)) =
        stored.value.layout.outputs.get_mut(&MonitorId::Internal)
    {
        s.position.x = 5;
    }
    store.profiles().save(&mut stored).unwrap();

    let text = read_profile_file(&tmp, "desk");
    for kept in [
        "# My desk at work. Keep this comment.",
        "# trailing note",
        "future_key = { nested = 1 }",
        "# the laptop panel",
        "vendor_note = \"kept\"",
        "# a table this program has never heard of",
        "answer = 42",
    ] {
        assert!(text.contains(kept), "lost `{kept}` in:\n{text}");
    }

    let reread = store.profiles().load("desk").unwrap();
    assert_eq!(reread.value, stored.value);
    assert!(reread.value.layout.outputs.contains_key(&edid_id('b')));
    assert!(!reread.value.layout.outputs.contains_key(&edid_id('a')));
    assert!(
        !text.contains("aaaaaaaa"),
        "removed output is still in:\n{text}"
    );
    assert_eq!(reread.value.hooks.post_apply, ["notify-send done"]);
}

#[test]
fn saving_an_unchanged_value_keeps_the_file_as_it_was() {
    let tmp = TempDir::new();
    write_profile_file(&tmp, "desk", HAND_EDITED);
    let store = tmp.store();
    let mut stored = store.profiles().load("desk").unwrap();
    store.profiles().save(&mut stored).unwrap();
    assert_eq!(read_profile_file(&tmp, "desk"), HAND_EDITED);
}

#[test]
fn removing_an_optional_known_key_removes_it() {
    let tmp = TempDir::new();
    write_profile_file(
        &tmp,
        "desk",
        "name = \"desk\"\nfingerprint = \"fp\"\nhooks = { pre_apply = [\"a\"], post_apply = [] }\n[layout.outputs.internal]\nstate = \"disabled\"\nnote = 1\n",
    );
    let store = tmp.store();
    let mut stored = store.profiles().load("desk").unwrap();
    stored.value.hooks.pre_apply.clear();
    stored
        .value
        .layout
        .outputs
        .insert(edid_id('b'), enabled(1280, 0));
    stored.value.layout.outputs.remove(&MonitorId::Internal);
    store.profiles().save(&mut stored).unwrap();
    let text = read_profile_file(&tmp, "desk");
    assert!(
        !text.contains("internal") && !text.contains("note"),
        "{text}"
    );
    assert!(!text.contains("pre_apply = [\"a\"]"), "{text}");
    assert_eq!(store.profiles().load("desk").unwrap().value, stored.value);
}

#[test]
fn a_value_that_would_not_read_back_is_not_written() {
    let tmp = TempDir::new();
    write_profile_file(&tmp, "desk", HAND_EDITED);
    let store = tmp.store();
    let mut stored = store.profiles().load("desk").unwrap();
    stored.value.layout.outputs.clear();
    assert!(matches!(
        store.profiles().save(&mut stored),
        Err(StoreError::NoOutputs(n)) if n == "desk"
    ));
    assert_eq!(read_profile_file(&tmp, "desk"), HAND_EDITED);
}

#[test]
fn a_layout_without_outputs_is_rejected_on_create_too() {
    let tmp = TempDir::new();
    let store = tmp.store();
    let mut empty = profile("empty", "fp");
    empty.layout.outputs.clear();
    assert!(matches!(
        store.profiles().create(empty),
        Err(StoreError::NoOutputs(_))
    ));
    let unbound = UnboundLayout {
        name: "empty".to_owned(),
        layout: Layout::default(),
    };
    assert!(matches!(
        store.layouts().create(unbound),
        Err(StoreError::NoOutputs(_))
    ));
    assert!(!tmp.0.join("profiles").join("empty.toml").exists());
    assert!(!tmp.0.join("layouts").join("empty.toml").exists());

    let mut stored = Stored::new(UnboundLayout {
        name: "ok".to_owned(),
        layout: profile("x", "y").layout,
    });
    store.layouts().save(&mut stored).unwrap();
    stored.value.layout.outputs.clear();
    assert!(matches!(
        store.layouts().save(&mut stored),
        Err(StoreError::NoOutputs(_))
    ));
}

#[test]
fn listing_is_sorted_by_name_not_by_file_name() {
    let tmp = TempDir::new();
    let store = tmp.store();
    for name in ["laptop-2", "laptop+x", "laptop", "laptop a"] {
        store.profiles().create(profile(name, "fp")).unwrap();
    }
    let listing = store.profiles().list().unwrap();
    assert_eq!(
        names(&listing),
        ["laptop", "laptop a", "laptop+x", "laptop-2"]
    );
    let found = match_profile(
        listing.items.iter().map(|s| &s.value),
        &Fingerprint::new("fp"),
        None,
    );
    assert_eq!(found.unwrap().name, "laptop");
}

#[test]
fn a_save_refreshes_the_document() {
    let tmp = TempDir::new();
    write_profile_file(&tmp, "desk", HAND_EDITED);
    let store = tmp.store();
    let mut stored = store.profiles().load("desk").unwrap();
    let panel = stored
        .value
        .layout
        .outputs
        .remove(&MonitorId::Internal)
        .unwrap();
    store.profiles().save(&mut stored).unwrap();
    assert!(!read_profile_file(&tmp, "desk").contains("vendor_note"));
    stored
        .value
        .layout
        .outputs
        .insert(MonitorId::Internal, panel);
    store.profiles().save(&mut stored).unwrap();
    let text = read_profile_file(&tmp, "desk");
    assert!(!text.contains("vendor_note"), "{text}");
    assert!(text.contains("answer = 42"));
}

#[test]
fn a_file_changed_since_it_was_read_is_not_overwritten() {
    let tmp = TempDir::new();
    write_profile_file(&tmp, "desk", HAND_EDITED);
    let store = tmp.store();
    let mut stored = store.profiles().load("desk").unwrap();
    let edited = HAND_EDITED.replace("answer = 42", "answer = 43");
    write_profile_file(&tmp, "desk", &edited);
    stored.value.hooks.pre_apply = vec!["x".to_owned()];
    assert!(matches!(
        store.profiles().save(&mut stored),
        Err(StoreError::Changed(n)) if n == "desk"
    ));
    assert_eq!(read_profile_file(&tmp, "desk"), edited);

    let mut fresh = store.profiles().load("desk").unwrap();
    store.profiles().save(&mut fresh).unwrap();
    // A value with no file yet never replaces one that appeared.
    let mut new = Stored::new(profile("desk", "fp"));
    assert!(matches!(
        store.profiles().save(&mut new),
        Err(StoreError::AlreadyExists(_))
    ));
    // A file deleted since it was read is a change too.
    fs::remove_file(tmp.0.join("profiles/desk.toml")).unwrap();
    assert!(matches!(
        store.profiles().save(&mut fresh),
        Err(StoreError::Changed(_))
    ));
}

#[cfg(unix)]
#[test]
fn saving_writes_through_a_symlink_and_keeps_the_mode() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let tmp = TempDir::new();
    let real = tmp.0.join("elsewhere");
    fs::create_dir_all(&real).unwrap();
    fs::write(real.join("desk.toml"), HAND_EDITED).unwrap();
    fs::set_permissions(real.join("desk.toml"), fs::Permissions::from_mode(0o600)).unwrap();
    fs::create_dir_all(tmp.0.join("profiles")).unwrap();
    let link = tmp.0.join("profiles/desk.toml");
    symlink(real.join("desk.toml"), &link).unwrap();

    let store = tmp.store();
    let mut stored = store.profiles().load("desk").unwrap();
    stored.value.hooks.post_apply = vec!["true".to_owned()];
    store.profiles().save(&mut stored).unwrap();

    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let target = fs::read_to_string(real.join("desk.toml")).unwrap();
    assert!(target.contains("post_apply = [\"true\"]") && target.contains("answer = 42"));
    let mode = fs::metadata(real.join("desk.toml"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(files_in(&real), ["desk.toml"]);
}

#[test]
fn rename_moves_the_file_and_never_leaves_both() {
    let tmp = TempDir::new();
    write_profile_file(&tmp, "desk", HAND_EDITED);
    let store = tmp.store();
    store.profiles().rename("desk", "home").unwrap();
    assert_eq!(files_in(&tmp.0.join("profiles")), ["home.toml"]);
    let text = read_profile_file(&tmp, "home");
    assert!(text.contains("name = \"home\"") && text.contains("# My desk at work"));
    assert!(store.profiles().rename("home", "home").is_ok());
    assert!(matches!(
        store.profiles().rename("nope", "nope"),
        Err(StoreError::NotFound(_))
    ));
}

#[test]
fn rejects_invisible_and_direction_characters_in_names() {
    let tmp = TempDir::new();
    let profiles = tmp.store().profiles().clone();
    for bad in [
        "a\u{202e}b",
        "a\u{200b}b",
        "a\u{2066}b",
        "a\u{feff}b",
        "a\u{200f}b",
        "a\u{2028}b",
        "a\u{0085}b",
        "a\nb",
    ] {
        assert!(
            matches!(
                profiles.create(profile(bad, "fp")),
                Err(StoreError::InvalidName { .. })
            ),
            "accepted {bad:?}"
        );
    }
    profiles.create(profile("büro", "fp")).unwrap();
}

#[test]
fn rename_delete_and_duplicate() {
    let tmp = TempDir::new();
    write_profile_file(&tmp, "desk", HAND_EDITED);
    let store = tmp.store();
    let profiles = store.profiles();

    profiles.duplicate("desk", "desk-copy").unwrap();
    let copy = read_profile_file(&tmp, "desk-copy");
    assert!(copy.contains("# My desk at work. Keep this comment."));
    assert!(copy.contains("name = \"desk-copy\""));
    assert!(copy.contains("answer = 42"));
    assert_eq!(profiles.load("desk-copy").unwrap().value.name, "desk-copy");
    assert_eq!(profiles.load("desk").unwrap().value.name, "desk");

    profiles.rename("desk-copy", "home").unwrap();
    assert!(matches!(
        profiles.load("desk-copy"),
        Err(StoreError::NotFound(_))
    ));
    assert_eq!(profiles.load("home").unwrap().value.name, "home");
    assert!(read_profile_file(&tmp, "home").contains("answer = 42"));

    assert!(matches!(
        profiles.rename("home", "desk"),
        Err(StoreError::AlreadyExists(n)) if n == "desk"
    ));
    assert!(matches!(
        profiles.duplicate("home", "desk"),
        Err(StoreError::AlreadyExists(_))
    ));
    assert!(matches!(
        profiles.rename("missing", "other"),
        Err(StoreError::NotFound(_))
    ));
    assert!(matches!(
        profiles.create(profile("desk", "fp")),
        Err(StoreError::AlreadyExists(_))
    ));

    profiles.delete("home").unwrap();
    assert!(matches!(
        profiles.delete("home"),
        Err(StoreError::NotFound(_))
    ));
    assert_eq!(names(&profiles.list().unwrap()), ["desk"]);
}

#[test]
fn file_name_wins_over_a_stale_name_key() {
    let tmp = TempDir::new();
    write_profile_file(&tmp, "renamed", HAND_EDITED);
    let loaded = tmp.store().profiles().load("renamed").unwrap();
    assert_eq!(loaded.value.name, "renamed");
}

#[test]
fn rejects_names_that_are_not_safe_file_names() {
    let tmp = TempDir::new();
    let profiles = tmp.store().profiles().clone();
    for bad in [
        "",
        ".hidden",
        "a/b",
        "a\\b",
        " pad",
        "pad ",
        "tab\there",
        "../x",
    ] {
        assert!(
            matches!(
                profiles.create(profile(bad, "fp")),
                Err(StoreError::InvalidName { .. })
            ),
            "accepted {bad:?}"
        );
        assert!(matches!(
            profiles.load(bad),
            Err(StoreError::InvalidName { .. })
        ));
    }
    assert!(matches!(
        profiles.create(profile(&"x".repeat(MAX_NAME_LEN + 1), "fp")),
        Err(StoreError::InvalidName { .. })
    ));
    profiles.create(profile("my desk (2)", "fp")).unwrap();
    assert!(
        !tmp.0
            .join("profiles")
            .read_dir()
            .unwrap()
            .any(|e| { e.unwrap().file_name().to_string_lossy().starts_with("..") })
    );
}

#[test]
fn a_broken_file_is_reported_and_does_not_hide_the_others() {
    let tmp = TempDir::new();
    let store = tmp.store();
    store.profiles().create(profile("good", "fp")).unwrap();
    write_profile_file(&tmp, "syntax", "name = [");
    write_profile_file(&tmp, "schema", "name = \"schema\"\n");
    fs::write(tmp.0.join("profiles").join("notes.txt"), "ignored").unwrap();
    fs::create_dir(tmp.0.join("profiles").join("dir.toml")).unwrap();

    let listing = store.profiles().list().unwrap();
    assert_eq!(names(&listing), ["good"]);
    let broken: Vec<&str> = listing.problems.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(broken, ["schema", "syntax"]);
    assert!(matches!(
        store.profiles().load("syntax"),
        Err(StoreError::Invalid { .. })
    ));
}

#[test]
fn unique_name_appends_a_counter() {
    let tmp = TempDir::new();
    let store = tmp.store();
    let profiles = store.profiles();
    assert_eq!(profiles.unique_name("laptop").unwrap(), "laptop");
    profiles.create(profile("laptop", "a")).unwrap();
    assert_eq!(profiles.unique_name("laptop").unwrap(), "laptop-2");
    profiles.create(profile("laptop-2", "b")).unwrap();
    assert_eq!(profiles.unique_name("laptop").unwrap(), "laptop-3");
}

#[test]
fn generated_names_follow_the_monitor_models() {
    let laptop = monitor(MonitorId::Internal, Some("Built-in Panel"));
    let dell = monitor(edid_id('a'), Some("DELL U2720Q"));
    assert_eq!(
        generated_name(&[laptop.clone(), dell.clone()]),
        "laptop+dell-u2720q"
    );
    assert_eq!(
        generated_name(&[dell.clone(), laptop.clone()]),
        "laptop+dell-u2720q"
    );
    assert_eq!(generated_name(std::slice::from_ref(&laptop)), "laptop");

    let lg = monitor(edid_id('b'), Some("LG ULTRAWIDE"));
    assert_eq!(
        generated_name(&[lg.clone(), laptop.clone(), dell.clone()]),
        "laptop+dell-u2720q+lg-ultrawide"
    );
    assert_eq!(
        generated_name(&[lg, dell.clone(), laptop]),
        "laptop+dell-u2720q+lg-ultrawide"
    );

    let unnamed = monitor(edid_id('c'), None);
    assert_eq!(generated_name(&[unnamed]), "del-a0c4");
    let unreadable = MonitorIdentity {
        id: edid_id('d'),
        info: None,
    };
    assert_eq!(generated_name(&[unreadable]), "monitor");
    assert_eq!(generated_name(&[]), "no-monitors");
    assert_eq!(
        generated_name(&[monitor(edid_id('e'), Some("  Odd / Name!! "))]),
        "odd-name"
    );
}

#[test]
fn generated_names_are_always_valid_file_names() {
    let many: Vec<MonitorIdentity> = (0..30)
        .map(|_| monitor(edid_id('a'), Some("A Very Long Monitor Model Name")))
        .collect();
    let name = generated_name(&many);
    assert!(name.len() <= MAX_NAME_LEN);
    name::validate(&name).unwrap();
}

#[test]
fn matches_the_profile_with_the_fingerprint() {
    let profiles = [profile("desk", "fp-desk"), profile("away", "fp-away")];
    let found = match_profile(&profiles, &Fingerprint::new("fp-away"), None).unwrap();
    assert_eq!(found.name, "away");
    assert!(match_profile(&profiles, &Fingerprint::new("fp-other"), None).is_none());
    assert!(match_profile(&profiles[..0], &Fingerprint::new("fp-away"), None).is_none());

    let twins = [profile("a", "same"), profile("b", "same")];
    assert_eq!(
        match_profile(&twins, &Fingerprint::new("same"), None)
            .unwrap()
            .name,
        "a"
    );
}

#[test]
fn matches_over_a_store_listing() {
    let tmp = TempDir::new();
    let store = tmp.store();
    store.profiles().create(profile("desk", "fp-desk")).unwrap();
    store.profiles().create(profile("away", "fp-away")).unwrap();
    let listing = store.profiles().list().unwrap();
    let found = match_profile(
        listing.items.iter().map(|s| &s.value),
        &Fingerprint::new("fp-desk"),
        None,
    );
    assert_eq!(found.map(|p| p.name.as_str()), Some("desk"));
}

#[test]
fn a_rename_that_cannot_succeed_leaves_the_file_where_it_is() {
    let tmp = TempDir::new();
    let no_outputs = "name = \"bare\"\nfingerprint = \"fp\"\n[layout.outputs]\n";
    write_profile_file(&tmp, "bare", no_outputs);
    write_profile_file(&tmp, "taken", HAND_EDITED);
    let store = tmp.store();
    assert!(store.profiles().load("bare").is_ok());
    assert!(matches!(
        store.profiles().rename("bare", "other"),
        Err(StoreError::NoOutputs(_))
    ));
    assert_eq!(
        files_in(&tmp.0.join("profiles")),
        ["bare.toml", "taken.toml"]
    );
    assert_eq!(read_profile_file(&tmp, "bare"), no_outputs);
    assert!(matches!(
        store.profiles().rename("taken", "bad/name"),
        Err(StoreError::InvalidName { .. })
    ));
    assert!(matches!(
        store.profiles().rename("taken", "bare"),
        Err(StoreError::AlreadyExists(_))
    ));
    assert_eq!(read_profile_file(&tmp, "taken"), HAND_EDITED);
}

#[cfg(unix)]
#[test]
fn a_link_to_what_is_not_a_regular_file_is_a_problem_and_never_waited_for() {
    let tmp = TempDir::new();
    let store = tmp.store();
    store.profiles().create(profile("good", "fp")).unwrap();
    let fifo = tmp.0.join("fifo");
    rustix::fs::mkfifoat(rustix::fs::CWD, &fifo, rustix::fs::Mode::RWXU).unwrap();
    std::os::unix::fs::symlink(&fifo, tmp.0.join("profiles/pipe.toml")).unwrap();
    std::os::unix::fs::symlink(&tmp.0, tmp.0.join("profiles/dir.toml")).unwrap();

    // In a thread of its own: a read that blocks fails the test instead of hanging it.
    let (sender, receiver) = std::sync::mpsc::channel();
    let reader = store.clone();
    std::thread::spawn(move || {
        let listing = reader.profiles().list();
        let load = reader.profiles().load("pipe");
        let save = reader.profiles().create(profile("pipe", "fp"));
        let _ = sender.send((listing, load, save));
    });
    let (listing, load, save) = receiver
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("reading a link to a FIFO blocked");
    let listing = listing.unwrap();
    assert_eq!(names(&listing), ["good"]);
    let [(first, _), (second, _)] = listing.problems.as_slice() else {
        panic!("{:?}", listing.problems);
    };
    assert_eq!((first.as_str(), second.as_str()), ("dir", "pipe"));
    assert!(
        matches!(&load, Err(StoreError::Io { source, .. }) if source.to_string() == "not a file"),
        "{load:?}"
    );
    assert!(matches!(save, Err(StoreError::Io { .. })), "{save:?}");
}

#[cfg(unix)]
#[test]
fn a_symlink_to_a_missing_file_is_reported_and_its_name_is_taken() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new();
    let store = tmp.store();
    store.profiles().create(profile("good", "fp")).unwrap();
    store.profiles().create(profile("other", "fp2")).unwrap();
    let link = tmp.0.join("profiles/ghost.toml");
    symlink(tmp.0.join("missing.toml"), &link).unwrap();

    let listing = store.profiles().list().unwrap();
    assert_eq!(names(&listing), ["good", "other"]);
    assert!(matches!(
        listing.problems.as_slice(),
        [(n, StoreError::BrokenLink(_))] if n == "ghost"
    ));
    assert!(store.profiles().contains("ghost").unwrap());
    assert!(matches!(
        store.profiles().load("ghost"),
        Err(StoreError::BrokenLink(_))
    ));
    assert!(matches!(
        store.profiles().create(profile("ghost", "fp")),
        Err(StoreError::AlreadyExists(_))
    ));
    assert!(matches!(
        store.profiles().rename("good", "ghost"),
        Err(StoreError::AlreadyExists(_))
    ));
    assert!(matches!(
        store.profiles().duplicate("good", "ghost"),
        Err(StoreError::AlreadyExists(_))
    ));
    assert!(matches!(
        store.profiles().rename("ghost", "x"),
        Err(StoreError::BrokenLink(_))
    ));
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(!tmp.0.join("missing.toml").exists());
    assert_eq!(store.profiles().unique_name("ghost").unwrap(), "ghost-2");
    store.profiles().delete("ghost").unwrap();
    assert!(!store.profiles().contains("ghost").unwrap());
}

#[test]
fn rejects_other_invisible_and_formatting_characters_in_names() {
    let tmp = TempDir::new();
    let profiles = tmp.store().profiles().clone();
    for bad in [
        "a\u{034f}b",
        "a\u{3164}b",
        "a\u{115f}b",
        "a\u{2800}b",
        "a\u{fff9}b",
        "a\u{fffb}b",
        "a\u{fe0f}b",
        "a\u{e0100}b",
        "a\u{e0041}b",
        "a\u{00a0}b",
        "a\u{3000}b",
        "a\u{e000}b",
        "a\u{0378}b",
        "a\u{ffa0}b",
        "a\u{17b4}b",
    ] {
        assert!(
            matches!(
                profiles.create(profile(bad, "fp")),
                Err(StoreError::InvalidName { .. })
            ),
            "accepted {bad:?}"
        );
    }
    for good in ["büro", "我的", "a b", "e\u{0301}", "x+y-z_(1)"] {
        profiles.create(profile(good, "fp")).unwrap();
    }
}

// --- The chosen profile of a setup (R-PROF-9) --------------------------------------------

/// The profiles `desk` and `work` for the setup `fp`, and `away` for another.
fn two_for_one_setup() -> (TempDir, ProfileStore) {
    let tmp = TempDir::new();
    let store = tmp.store();
    for (name, fingerprint) in [("desk", "fp"), ("work", "fp"), ("away", "other")] {
        store.profiles().create(profile(name, fingerprint)).unwrap();
    }
    (tmp, store)
}

/// The match for `fp` in a store reopened from disk, as after a restart.
fn matched(tmp: &TempDir) -> (Option<String>, Option<Fallback>) {
    let store = tmp.store();
    let listing = store.profiles().list().unwrap();
    let found = store.match_setup(
        listing.items.iter().map(|s| &s.value),
        &Fingerprint::new("fp"),
    );
    (found.profile.map(|p| p.name.clone()), found.fallback)
}

fn follows(name: &str) -> (Option<String>, Option<Fallback>) {
    (Some(name.to_owned()), None)
}

#[test]
fn the_chosen_profile_matches_and_no_profile_file_is_written() {
    let (tmp, store) = two_for_one_setup();
    assert_eq!(matched(&tmp), follows("desk"));
    let files = |tmp: &TempDir| ["desk", "work", "away"].map(|name| read_profile_file(tmp, name));
    let before = files(&tmp);

    store.choose(&Fingerprint::new("fp"), "work").unwrap();

    assert_eq!(matched(&tmp), follows("work"));
    assert_eq!(files(&tmp), before);
    let text = fs::read_to_string(tmp.0.join(PREFERRED_FILE)).unwrap();
    assert_eq!(text, "[setups]\nfp = \"work\"\n\n[times_chosen]\nfp = 1\n");
}

#[test]
fn every_choice_is_counted_also_one_that_changes_no_name() {
    let (tmp, store) = two_for_one_setup();
    let setup = Fingerprint::new("fp");
    assert_eq!(store.times_chosen(&setup), Some(0));
    store.choose(&setup, "work").unwrap();
    store.choose(&setup, "work").unwrap();
    assert_eq!(store.times_chosen(&setup), Some(2));

    // Not a table of counts: left as it is.
    let other = "times_chosen = \"mine\"\n";
    fs::write(tmp.0.join(PREFERRED_FILE), other).unwrap();
    store.choose(&setup, "work").unwrap();
    assert_eq!(matched(&tmp), follows("work"));
    let text = fs::read_to_string(tmp.0.join(PREFERRED_FILE)).unwrap();
    assert!(text.contains(other), "{text}");
}

#[test]
fn the_choice_survives_a_rewrite_of_the_profile_and_keeps_hand_written_comments() {
    let (tmp, store) = two_for_one_setup();
    fs::write(tmp.0.join(PREFERRED_FILE), "# mine\n[setups]\nx = \"y\"\n").unwrap();
    store.choose(&Fingerprint::new("fp"), "work").unwrap();

    let mut stored = store.profiles().load("work").unwrap();
    stored.value.layout.outputs.remove(&MonitorId::Internal);
    store.profiles().save(&mut stored).unwrap();

    assert_eq!(matched(&tmp), follows("work"));
    let text = fs::read_to_string(tmp.0.join(PREFERRED_FILE)).unwrap();
    assert!(text.starts_with("# mine\n"), "{text}");
    assert!(text.contains("x = \"y\""), "{text}");
}

#[test]
fn rewriting_a_line_of_the_choices_keeps_its_comment() {
    let (tmp, store) = two_for_one_setup();
    let setup = Fingerprint::new("fp");
    let path = tmp.0.join(PREFERRED_FILE);
    fs::write(
        &path,
        "[setups]\nfp = \"desk\" # at home\n\n[times_chosen]\nfp = 1 # counted\n",
    )
    .unwrap();
    store.choose(&setup, "work").unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("fp = \"work\" # at home\n"), "{text}");
    assert!(text.contains("fp = 2 # counted\n"), "{text}");

    store.profiles().rename("work", "office").unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("fp = \"office\" # at home\n"), "{text}");
}

#[test]
fn a_name_recorded_without_a_choice_keeps_the_count_it_was_recorded_at() {
    let (tmp, store) = two_for_one_setup();
    let setup = Fingerprint::new("fp");
    // Nothing counted yet: nothing to mark.
    store.keep_choice(&setup, "desk").unwrap();
    let text = fs::read_to_string(tmp.0.join(PREFERRED_FILE)).unwrap();
    assert_eq!(text, "[setups]\nfp = \"desk\"\n");

    store.choose(&setup, "work").unwrap();
    store.choose(&setup, "work").unwrap();
    // The name in use already: nothing is recorded.
    store.keep_choice(&setup, "work").unwrap();
    assert_eq!(store.kept_at(&setup), 0);
    store.keep_choice(&setup, "desk").unwrap();
    assert_eq!(store.kept_at(&setup), 2);
    assert_eq!(store.times_chosen(&setup), Some(2));
}

#[test]
fn a_choice_counts_also_after_the_counts_were_removed_by_hand() {
    let (tmp, store) = two_for_one_setup();
    let setup = Fingerprint::new("fp");
    fs::write(tmp.0.join(PREFERRED_FILE), "[kept_at]\nfp = 7\n").unwrap();
    store.choose(&setup, "work").unwrap();
    assert!(store.times_chosen(&setup).unwrap() > store.kept_at(&setup));
}

#[test]
fn an_unreadable_file_of_choices_has_no_count() {
    let (tmp, store) = two_for_one_setup();
    let setup = Fingerprint::new("fp");
    assert_eq!(store.times_chosen(&setup), Some(0));
    fs::write(tmp.0.join(PREFERRED_FILE), "[").unwrap();
    assert_eq!(store.times_chosen(&setup), None);
}

#[test]
fn a_rename_takes_the_choice_along_and_a_delete_drops_it() {
    let (tmp, store) = two_for_one_setup();
    store.choose(&Fingerprint::new("fp"), "work").unwrap();

    store.profiles().rename("work", "zulu").unwrap();
    assert_eq!(matched(&tmp), follows("zulu"));

    store.profiles().delete("zulu").unwrap();
    assert_eq!(matched(&tmp), follows("desk"));
}

#[test]
fn a_chosen_profile_that_cannot_be_used_falls_back_to_the_first_and_says_so() {
    let (tmp, store) = two_for_one_setup();
    let unavailable = |name: &str| {
        (
            Some("desk".to_owned()),
            Some(Fallback::Unavailable(name.to_owned())),
        )
    };
    // Gone, or bound to another setup.
    for name in ["gone", "away"] {
        store.choose(&Fingerprint::new("fp"), name).unwrap();
        assert_eq!(matched(&tmp), unavailable(name));
    }
    // Unreadable.
    store.choose(&Fingerprint::new("fp"), "work").unwrap();
    write_profile_file(&tmp, "work", "not toml [");
    assert_eq!(matched(&tmp), unavailable("work"));
}

#[test]
fn an_unreadable_file_of_choices_is_reported_and_not_overwritten() {
    let (tmp, store) = two_for_one_setup();
    for broken in ["not toml [", "setups = 1\n"] {
        fs::write(tmp.0.join(PREFERRED_FILE), broken).unwrap();
        let (name, fallback) = matched(&tmp);
        assert_eq!(name.as_deref(), Some("desk"));
        assert!(
            matches!(fallback, Some(Fallback::Unreadable(_))),
            "{fallback:?}"
        );
        assert!(store.choose(&Fingerprint::new("fp"), "work").is_err());
        assert_eq!(
            fs::read_to_string(tmp.0.join(PREFERRED_FILE)).unwrap(),
            broken
        );
    }
}

#[test]
fn a_choice_that_is_not_a_name_is_reported_and_not_overwritten() {
    let (tmp, store) = two_for_one_setup();
    let broken = "[setups]\nfp = 7\n";
    fs::write(tmp.0.join(PREFERRED_FILE), broken).unwrap();

    let (name, fallback) = matched(&tmp);

    assert_eq!(name.as_deref(), Some("desk"));
    assert!(
        matches!(fallback, Some(Fallback::Unreadable(_))),
        "{fallback:?}"
    );
    assert!(store.choose(&Fingerprint::new("fp"), "work").is_err());
    assert_eq!(
        fs::read_to_string(tmp.0.join(PREFERRED_FILE)).unwrap(),
        broken
    );
}

#[test]
fn a_link_of_choices_to_a_missing_file_is_not_replaced() {
    use std::os::unix::fs::symlink;
    let (tmp, store) = two_for_one_setup();
    let link = tmp.0.join(PREFERRED_FILE);
    symlink(tmp.0.join("missing.toml"), &link).unwrap();

    assert!(matches!(matched(&tmp).1, Some(Fallback::Unreadable(_))));
    assert!(matches!(
        store.choose(&Fingerprint::new("fp"), "work"),
        Err(StoreError::BrokenLink(_))
    ));
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}
