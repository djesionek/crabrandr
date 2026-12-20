//! `import` and `export` against the fake display.

use std::{io::Cursor, os::unix::fs::PermissionsExt};

use crabrandr_core::{arandr::parse_script, backend::DisplayBackend, recovery::current_layout};

use super::*;

/// What ARandR writes for the desk: both monitors on, the third connector off.
const DESK_SCRIPT: &str = "#!/bin/sh\nxrandr --output eDP-1 --primary --mode 1920x1080 --rate 60 \
    --pos 0x0 --rotate normal --output DP-2 --mode 1920x1080 --rate 60 --pos 1920x0 \
    --rotate normal --output HDMI-1 --off\n";
/// The same with a connector the desk does not have, on.
const FOREIGN_SCRIPT: &str = "#!/bin/sh\nxrandr --output eDP-1 --primary --mode 1920x1080 \
    --pos 0x0 --rotate normal --output DP-9 --mode 1920x1080 --pos 1920x0 --rotate normal\n";

fn script_file(root: &std::path::Path, name: &str, text: &str) -> String {
    let path = root.join(name);
    fs::write(&path, text).unwrap();
    path.to_str().unwrap().to_owned()
}

#[test]
fn import_binds_a_script_for_the_connected_outputs_to_this_setup() {
    let tmp = TempDir::new();
    let display = desk();
    let file = script_file(&tmp.0, "layout.sh", DESK_SCRIPT);
    let (result, out) = run_cli(&["import", &file], &display, &tmp.0, OPEN);
    result.unwrap();
    assert!(
        out.starts_with("Imported the script as the new profile `"),
        "{out}"
    );
    assert!(!out.contains("Warning"));
    let profiles = ProfileStore::new(&tmp.0).profiles().list().unwrap().items;
    assert_eq!(profiles.len(), 1);
    let fp = current_fingerprint(&display, &tmp.0);
    assert_eq!(profiles[0].value.fingerprint.to_string(), fp);
    // It shows as the profile of the setup.
    let list = json(&["list", "--json"], &display, &tmp.0);
    assert_eq!(list["profiles"][0]["current"], true);
}

#[test]
fn import_stores_an_unbound_layout_and_says_so() {
    let tmp = TempDir::new();
    let display = desk();
    let file = script_file(&tmp.0, "travel.sh", FOREIGN_SCRIPT);
    let (result, out) = run_cli(&["import", &file], &display, &tmp.0, OPEN);
    result.unwrap();
    assert!(
        out.contains("does not match the connected monitors")
            && out.contains("DP-9 (enabled in the script but not connected)")
            && out.contains("DP-2 (connected but not in the script)")
            && out.contains("`travel`"),
        "{out}"
    );
    let store = ProfileStore::new(&tmp.0);
    assert!(store.layouts().contains("travel").unwrap());
    assert!(store.profiles().list().unwrap().items.is_empty());
    // `--name` wins over the file name.
    let (result, _) = run_cli(
        &["import", &file, "--name", "other"],
        &display,
        &tmp.0,
        OPEN,
    );
    result.unwrap();
    assert!(store.layouts().contains("other").unwrap());
    // Nothing is overwritten.
    let (result, out) = run_cli(&["import", &file], &display, &tmp.0, OPEN);
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("`travel` exists already"),
        "{out}"
    );
}

#[test]
fn import_reports_what_it_could_not_read() {
    let tmp = TempDir::new();
    let display = desk();
    let text = format!("{DESK_SCRIPT}sleep 1\n");
    let file = script_file(&tmp.0, "layout.sh", &text);
    let (result, out) = run_cli(&["import", &file], &display, &tmp.0, OPEN);
    result.unwrap();
    assert!(
        out.contains("Warning: line 3: not an xrandr command: sleep"),
        "{out}"
    );
    let v = json(&["import", &file, "--json"], &display, &tmp.0);
    assert_eq!(v["warnings"][0]["line"], 3);
    assert_eq!(v["result"], "unchanged");
}

#[test]
fn import_json_has_exactly_the_documented_keys() {
    let tmp = TempDir::new();
    let display = desk();
    let bound = script_file(&tmp.0, "a.sh", &format!("{DESK_SCRIPT}sleep 1\n"));
    let v = json(&["import", &bound, "--json"], &display, &tmp.0);
    assert_eq!(v["kind"], "profile");
    assert_eq!(v["result"], "created");
    assert_eq!(
        v["fingerprint"].as_str().unwrap(),
        current_fingerprint(&display, &tmp.0)
    );
    assert_documented_subset(&v, "## `import`", 0);
    assert_eq!(
        keys(&v),
        ["fingerprint", "kind", "name", "result", "warnings"]
    );
    assert_documented(&v["warnings"][0], "## `import`", 1);

    let foreign = script_file(&tmp.0, "b.sh", FOREIGN_SCRIPT);
    let v = json(&["import", &foreign, "--json"], &display, &tmp.0);
    assert_eq!(v["kind"], "layout");
    assert_eq!(v["name"], "b");
    assert_documented_subset(&v, "## `import`", 0);
    assert_eq!(keys(&v), ["kind", "name", "unmatched", "warnings"]);
    assert_documented(&v["unmatched"][0], "## `import`", 2);
    assert_eq!(v["unmatched"][0]["connector"], "DP-9");
    assert_eq!(v["unmatched"][0]["reason"], "not_connected");
    assert_eq!(v["unmatched"][1]["reason"], "not_in_script");

    // The setup has a profile now (`a.sh`), so a changed script is stored unbound.
    let changed = script_file(&tmp.0, "c.sh", &DESK_SCRIPT.replace("--primary ", ""));
    let v = json(&["import", &changed, "--json"], &display, &tmp.0);
    assert_eq!(v["kind"], "layout");
    assert_eq!(v["name"], "c");
    assert_eq!(v["existing_profile"], bound_name(&tmp.0));
    assert_documented_subset(&v, "## `import`", 0);
    assert_eq!(keys(&v), ["existing_profile", "kind", "name", "warnings"]);
    // `--replace` replaces it.
    let v = json(
        &["import", &changed, "--replace", "--json"],
        &display,
        &tmp.0,
    );
    assert_eq!(v["kind"], "profile");
    assert_eq!(v["result"], "replaced");
}

#[test]
fn import_without_replace_keeps_the_profile_and_says_how_to_replace_it() {
    let tmp = TempDir::new();
    let display = desk();
    let first = script_file(&tmp.0, "a.sh", DESK_SCRIPT);
    run_cli(
        &["import", &first, "--name", "desk"],
        &display,
        &tmp.0,
        OPEN,
    )
    .0
    .unwrap();
    let changed = script_file(&tmp.0, "b.sh", &DESK_SCRIPT.replace("--primary ", ""));
    let (result, out) = run_cli(&["import", &changed], &display, &tmp.0, OPEN);
    result.unwrap();
    assert!(
        out.contains("has the profile `desk` already")
            && out.contains("unbound layout `b`")
            && out.contains("--replace"),
        "{out}"
    );
    let store = ProfileStore::new(&tmp.0);
    assert!(store.layouts().contains("b").unwrap());
    let (result, out) = run_cli(
        &["import", &changed, "--name", "other"],
        &display,
        &tmp.0,
        OPEN,
    );
    result.unwrap();
    assert!(out.contains("unbound layout `other`"), "{out}");

    let (result, out) = run_cli(&["import", &changed, "--replace"], &display, &tmp.0, OPEN);
    result.unwrap();
    assert_eq!(
        out,
        "Replaced the layout of profile `desk` with the script's.\n"
    );
    let (result, _) = run_cli(
        &["import", &changed, "--replace", "--name", "x"],
        &display,
        &tmp.0,
        OPEN,
    );
    assert_eq!(
        error_line(&result.unwrap_err()),
        "crabrandr: --replace changes the profile of this setup and cannot be combined with --name"
    );
    assert_eq!(store.profiles().list().unwrap().items.len(), 1);
}

fn bound_name(root: &std::path::Path) -> String {
    ProfileStore::new(root).profiles().list().unwrap().items[0]
        .value
        .name
        .clone()
}

#[test]
fn import_fails_with_one_line_and_changes_nothing() {
    let tmp = TempDir::new();
    let display = desk();
    let nothing = script_file(&tmp.0, "empty.sh", "#!/bin/sh\necho hi\n");
    let error = run_cli(&["import", &nothing], &display, &tmp.0, OPEN)
        .0
        .unwrap_err();
    assert_eq!(
        error_line(&error),
        "crabrandr: the script configures no enabled output (line 2: not an xrandr command: echo)"
    );
    let missing = tmp.0.join("missing.sh");
    let error = run_cli(
        &["import", missing.to_str().unwrap()],
        &display,
        &tmp.0,
        OPEN,
    )
    .0
    .unwrap_err();
    assert!(
        error_line(&error).starts_with("crabrandr: cannot read "),
        "{error:#}"
    );
    let big = script_file(&tmp.0, "big.sh", &"#".repeat(1024 * 1024 + 1));
    let error = run_cli(&["import", &big], &display, &tmp.0, OPEN)
        .0
        .unwrap_err();
    assert!(format!("{error:#}").contains("larger than"), "{error:#}");
    let binary = tmp.0.join("bin.sh");
    fs::write(&binary, [0xff, 0xfe, 0x00]).unwrap();
    let error = run_cli(
        &["import", binary.to_str().unwrap()],
        &display,
        &tmp.0,
        OPEN,
    )
    .0
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("not valid UTF-8"),
        "{error:#}"
    );
    assert!(!tmp.0.join("profiles").exists() && !tmp.0.join("layouts").exists());
}

#[test]
fn a_script_is_read_up_to_the_size_cap_from_any_reader() {
    assert_eq!(
        crate::cli::migrate::read_script(Cursor::new("xrandr")).unwrap(),
        "xrandr"
    );
    let exactly = vec![b'#'; crate::cli::migrate::MAX_SCRIPT_BYTES as usize];
    assert!(crate::cli::migrate::read_script(Cursor::new(exactly)).is_ok());
    let over = vec![b'#'; crate::cli::migrate::MAX_SCRIPT_BYTES as usize + 1];
    assert!(crate::cli::migrate::read_script(Cursor::new(over)).is_err());
}

#[test]
fn export_prints_the_current_layout_as_a_script() {
    let tmp = TempDir::new();
    let display = desk();
    let (result, out) = run_cli(&["export"], &display, &tmp.0, OPEN);
    result.unwrap();
    assert!(out.starts_with("#!/bin/sh\nxrandr --output DP-2"), "{out}");
    let parsed = parse_script(&out);
    assert!(parsed.warnings.is_empty());
    assert_eq!(
        parsed.layout,
        current_layout(&display.backend().query().unwrap())
    );
    // Nothing was stored or changed.
    assert!(!tmp.0.join("profiles").exists());
}

#[test]
fn export_writes_a_named_profile_to_a_new_file_and_never_overwrites() {
    let tmp = TempDir::new();
    let display = desk();
    let file = script_file(&tmp.0, "in.sh", DESK_SCRIPT);
    run_cli(&["import", &file, "--name", "desk"], &display, &tmp.0, OPEN)
        .0
        .unwrap();

    let target = tmp.0.join("out.sh");
    let target_arg = target.to_str().unwrap();
    let (result, out) = run_cli(
        &["export", "desk", "-o", target_arg],
        &display,
        &tmp.0,
        OPEN,
    );
    result.unwrap();
    assert_eq!(out, format!("Wrote the script to {target_arg}.\n"));
    let written = fs::read_to_string(&target).unwrap();
    // HDMI-1 is not connected, so the import left it out.
    let mut expected = parse_script(DESK_SCRIPT).layout;
    expected.outputs.remove(&ConnectorName::new("HDMI-1"));
    assert_eq!(parse_script(&written).layout, expected);
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o755
    );

    let error = run_cli(
        &["export", "desk", "-o", target_arg],
        &display,
        &tmp.0,
        OPEN,
    )
    .0
    .unwrap_err();
    assert!(error_line(&error).contains("exists already"), "{error:#}");
    assert_eq!(fs::read_to_string(&target).unwrap(), written);

    // A symbolic link is not followed either.
    let link = tmp.0.join("link.sh");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let error = run_cli(
        &["export", "desk", "-o", link.to_str().unwrap()],
        &display,
        &tmp.0,
        OPEN,
    )
    .0
    .unwrap_err();
    assert!(error_line(&error).contains("exists already"), "{error:#}");
    assert_eq!(fs::read_to_string(&target).unwrap(), written);
}

#[test]
fn export_json_has_exactly_the_documented_keys() {
    let tmp = TempDir::new();
    let display = desk();
    let v = json(&["export", "--json"], &display, &tmp.0);
    assert!(v["script"].as_str().unwrap().starts_with("#!/bin/sh\n"));
    assert_documented_subset(&v, "## `export`", 0);
    assert_eq!(keys(&v), ["script"]);
    let target = tmp.0.join("o.sh");
    let v = json(
        &["export", "-o", target.to_str().unwrap(), "--json"],
        &display,
        &tmp.0,
    );
    assert_documented(&v, "## `export`", 0);
    assert_eq!(v["file"], target.to_str().unwrap());
}

#[test]
fn export_of_an_unknown_name_fails_with_one_line() {
    let tmp = TempDir::new();
    let (result, out) = run_cli(&["export", "nope"], &desk(), &tmp.0, OPEN);
    assert_eq!(
        error_line(&result.unwrap_err()),
        "crabrandr: no profile or layout named `nope`; see `crabrandr list`"
    );
    assert!(out.is_empty());
}

#[test]
fn a_failed_write_removes_the_file_this_run_created() {
    let tmp = TempDir::new();
    let target = tmp.0.join("partial.sh");
    let error = super::super::migrate::write_new_file(&target, |file| {
        use std::io::Write;
        file.write_all(b"#!/bin/sh\n")?;
        Err(std::io::Error::other("disk full"))
    })
    .unwrap_err();
    assert!(!target.exists());
    assert!(error_line(&error).contains("partial.sh"), "{error:#}");
}

#[test]
fn a_failed_write_never_removes_a_file_that_existed() {
    let tmp = TempDir::new();
    let target = tmp.0.join("mine.sh");
    fs::write(&target, "keep").unwrap();
    let error = super::super::migrate::write_new_file(&target, |_| {
        Err(std::io::Error::other("must not be called"))
    })
    .unwrap_err();
    assert!(error_line(&error).contains("exists already"), "{error:#}");
    assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
}
