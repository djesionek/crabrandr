//! `apply` and `save` against the fake display.

use crabrandr_core::{
    backend::DisplayBackend,
    model::{Hooks, ResolvedLayout},
    recovery::{ApplyJournal, ApplyRecord, RecordKind, current_layout},
};

use super::*;
use crabrandr_core::config::Config;

/// Runs a command with the given `auto_save` and socket; the state directory is in `root`.
fn run_with(
    args: &[&str],
    display: &FakeDisplay,
    root: &std::path::Path,
    auto_save: bool,
    socket: Option<&std::path::Path>,
) -> (anyhow::Result<()>, String) {
    let cli =
        Cli::try_parse_from(std::iter::once("crabrandr").chain(args.iter().copied())).unwrap();
    let mut backend = display.backend();
    let state = root.join("state");
    let mut env = Env {
        backend: &mut backend,
        store_root: root,
        state_dir: Some(&state),
        auto_save,
        lid: OPEN,
        lid_aware: true,
        socket,
        hooks: Config::default().hooks,
        hook_runner: None,
    };
    let mut out = Vec::new();
    let result = run(&cli, &mut env, &mut out);
    (result, String::from_utf8(out).unwrap())
}

fn ok_json(args: &[&str], display: &FakeDisplay, root: &std::path::Path) -> Value {
    let (result, out) = run_with(args, display, root, true, None);
    result.unwrap();
    serde_json::from_str(&out).unwrap()
}

fn on_screen(display: &FakeDisplay) -> ResolvedLayout {
    current_layout(&display.backend().query().unwrap())
}

fn enabled(x: i32, primary: bool) -> OutputConfig {
    output("any", None, x, primary).current
}

/// The identities of the desk's two monitors: the internal panel and DP-2.
fn dp2(display: &FakeDisplay, root: &std::path::Path) -> MonitorId {
    let status = json(&["status", "--json"], display, root);
    let monitors = status["monitors"].as_array().unwrap();
    let found = monitors.iter().find(|m| m["connector"] == "DP-2").unwrap();
    found["monitor"].as_str().unwrap().parse().unwrap()
}

/// A layout with the internal panel alone, at the origin.
fn panel_only(display: &FakeDisplay, root: &std::path::Path) -> Layout {
    Layout {
        outputs: [
            (MonitorId::Internal, enabled(0, true)),
            (dp2(display, root), OutputConfig::Disabled),
        ]
        .into(),
    }
}

fn panel_only_on_screen() -> ResolvedLayout {
    ResolvedLayout {
        outputs: [
            (ConnectorName::new("eDP-1"), enabled(0, true)),
            (ConnectorName::new("DP-2"), OutputConfig::Disabled),
        ]
        .into(),
    }
}

fn create_layout(root: &std::path::Path, name: &str, layout: Layout) {
    ProfileStore::new(root)
        .layouts()
        .create(UnboundLayout {
            name: name.to_owned(),
            layout,
        })
        .unwrap();
}

fn create_profile(root: &std::path::Path, name: &str, fingerprint: &str, layout: Layout) {
    ProfileStore::new(root)
        .profiles()
        .create(Profile {
            name: name.to_owned(),
            fingerprint: Fingerprint::new(fingerprint),
            layout,
            hooks: Hooks::default(),
        })
        .unwrap();
}

fn profiles(root: &std::path::Path) -> Vec<Profile> {
    ProfileStore::new(root)
        .profiles()
        .list()
        .unwrap()
        .items
        .into_iter()
        .map(|stored| stored.value)
        .collect()
}

fn journal_path(root: &std::path::Path) -> PathBuf {
    ApplyJournal::new(root.join("state")).path().to_owned()
}

/// Program, `CRABRANDR_HOOK`, `CRABRANDR_PROFILE` and `CRABRANDR_FINGERPRINT` of one hook.
type HookCall = (String, String, String, String);

/// Records every hook command the CLI runs, in order, with the environment it got.
#[derive(Clone, Default)]
struct HookLog {
    calls: std::sync::Arc<std::sync::Mutex<Vec<HookCall>>>,
    exit_code: i32,
}

impl crate::hooks::ProcessRunner for HookLog {
    fn run(
        &self,
        spec: &crate::hooks::CommandSpec,
        _timeout: std::time::Duration,
    ) -> std::io::Result<crate::hooks::ProcessResult> {
        self.calls.lock().unwrap().push((
            spec.program.clone(),
            spec.env["CRABRANDR_HOOK"].clone(),
            spec.env["CRABRANDR_PROFILE"].clone(),
            spec.env["CRABRANDR_FINGERPRINT"].clone(),
        ));
        Ok(crate::hooks::ProcessResult {
            finish: crate::hooks::Finish::Exited(Some(self.exit_code)),
            stdout: Vec::new(),
            stderr: Vec::new(),
            truncated: false,
        })
    }
}

/// Runs a command with global hooks `pre-global` and `post-global` run by `log`.
fn run_with_hooks(
    args: &[&str],
    display: &FakeDisplay,
    root: &std::path::Path,
    log: &HookLog,
) -> (anyhow::Result<()>, String) {
    let cli =
        Cli::try_parse_from(std::iter::once("crabrandr").chain(args.iter().copied())).unwrap();
    let mut backend = display.backend();
    let state = root.join("state");
    let mut hooks = Config::default().hooks;
    hooks.pre_apply = vec!["pre-global".to_owned()];
    hooks.post_apply = vec!["post-global".to_owned()];
    let mut env = Env {
        backend: &mut backend,
        store_root: root,
        state_dir: Some(&state),
        auto_save: true,
        lid: OPEN,
        lid_aware: true,
        socket: None,
        hooks,
        hook_runner: Some(Box::new(log.clone())),
    };
    let mut out = Vec::new();
    let result = run(&cli, &mut env, &mut out);
    (result, String::from_utf8(out).unwrap())
}

#[test]
fn apply_runs_the_global_and_the_profile_hooks_around_the_layout() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    ProfileStore::new(&tmp.0)
        .profiles()
        .create(Profile {
            name: "solo".to_owned(),
            fingerprint: Fingerprint::new(&fp),
            layout: panel_only(&display, &tmp.0),
            hooks: Hooks {
                pre_apply: vec!["pre-own".to_owned()],
                post_apply: vec!["post-own".to_owned()],
            },
        })
        .unwrap();
    let log = HookLog::default();
    let (result, _) = run_with_hooks(&["apply", "solo"], &display, &tmp.0, &log);
    result.unwrap();
    let expected = |program: &str, event: &str| {
        (
            program.to_owned(),
            event.to_owned(),
            "solo".to_owned(),
            fp.clone(),
        )
    };
    assert_eq!(
        *log.calls.lock().unwrap(),
        [
            expected("pre-global", "pre_apply"),
            expected("pre-own", "pre_apply"),
            expected("post-global", "post_apply"),
            expected("post-own", "post_apply"),
        ]
    );
    assert_eq!(on_screen(&display), panel_only_on_screen());
}

#[test]
fn a_skipped_save_is_a_warning_in_text_and_in_json() {
    let tmp = TempDir::new();
    let display = desk();
    create_layout(&tmp.0, "wide", panel_only(&display, &tmp.0));
    let dir = tmp.0.join("profiles");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("broken.toml"), "this is not a profile").unwrap();
    let (result, text) = run_with(&["apply", "wide"], &display, &tmp.0, true, None);
    result.unwrap();
    assert!(
        text.contains("Warning: the layout was applied but not saved: cannot read broken.toml"),
        "{text}"
    );
    let v = ok_json(&["apply", "wide", "--json"], &display, &tmp.0);
    let warnings = v["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].as_str().unwrap().contains("broken.toml"));
}

#[test]
fn a_failing_hook_does_not_fail_the_apply() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    create_profile(&tmp.0, "solo", &fp, panel_only(&display, &tmp.0));
    let log = HookLog {
        exit_code: 3,
        ..HookLog::default()
    };
    let (result, _) = run_with_hooks(&["apply", "solo"], &display, &tmp.0, &log);
    result.unwrap();
    assert_eq!(log.calls.lock().unwrap().len(), 2, "both global hooks ran");
    assert_eq!(on_screen(&display), panel_only_on_screen());
}

#[test]
fn save_runs_no_hooks() {
    let tmp = TempDir::new();
    let display = desk();
    let log = HookLog::default();
    let (result, _) = run_with_hooks(&["save"], &display, &tmp.0, &log);
    result.unwrap();
    assert!(log.calls.lock().unwrap().is_empty());
}

// ---- save ----

#[test]
fn save_binds_the_screen_to_the_current_fingerprint_under_a_generated_name() {
    let tmp = TempDir::new();
    let display = desk();
    let v = ok_json(&["save", "--json"], &display, &tmp.0);
    assert_eq!(v["result"], "created");
    assert_eq!(v["profile"], "laptop+del-0000");
    assert_eq!(
        v["fingerprint"],
        current_fingerprint(&display, &tmp.0).as_str()
    );
    let saved = profiles(&tmp.0);
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].fingerprint.as_str(), v["fingerprint"]);
    assert_eq!(
        saved[0].layout.outputs,
        [
            (MonitorId::Internal, enabled(0, true)),
            (dp2(&display, &tmp.0), enabled(1920, false)),
        ]
        .into()
    );
    // `status` now finds it.
    assert_eq!(
        json(&["status", "--json"], &display, &tmp.0)["profile"],
        "laptop+del-0000"
    );
    assert!(display.applied().is_empty(), "save changes nothing");
}

#[test]
fn save_with_a_name_names_the_profile_of_the_setup() {
    let tmp = TempDir::new();
    let display = desk();
    let v = ok_json(&["save", "office", "--json"], &display, &tmp.0);
    assert_eq!(
        (&v["result"], &v["profile"]),
        (&"created".into(), &"office".into())
    );
    assert!(v.get("renamed_from").is_none());

    // The setup has a profile: the name renames it, there is no second one.
    let v = ok_json(&["save", "work", "--json"], &display, &tmp.0);
    assert_eq!(v["profile"], "work");
    assert_eq!(v["renamed_from"], "office");
    assert_eq!(v["result"], "unchanged");
    let names: Vec<_> = profiles(&tmp.0).into_iter().map(|p| p.name).collect();
    assert_eq!(names, ["work"]);
}

#[test]
fn save_ignores_auto_save() {
    let tmp = TempDir::new();
    let (result, _) = run_with(&["save"], &desk(), &tmp.0, false, None);
    result.unwrap();
    assert_eq!(profiles(&tmp.0).len(), 1);
}

#[test]
fn save_says_in_words_what_it_did() {
    let tmp = TempDir::new();
    let display = desk();
    let (result, text) = run_with(&["save", "office"], &display, &tmp.0, true, None);
    result.unwrap();
    assert!(text.contains("new profile `office`"), "{text}");
    let (_, text) = run_with(&["save", "work"], &display, &tmp.0, true, None);
    assert!(
        text.contains("Renamed profile `office` to `work`"),
        "{text}"
    );
}

#[test]
fn save_refuses_while_an_apply_record_exists() {
    let tmp = TempDir::new();
    let display = desk();
    let record = ApplyRecord {
        kind: RecordKind::Apply,
        previous: on_screen(&display),
        target: panel_only_on_screen(),
    };
    ApplyJournal::new(tmp.0.join("state"))
        .write(&record)
        .unwrap();
    let (result, out) = run_with(&["save"], &display, &tmp.0, true, None);
    let line = error_line(&result.unwrap_err());
    assert!(line.contains("crabrandr apply"), "{line}");
    assert!(out.is_empty() && profiles(&tmp.0).is_empty());
}

#[test]
fn save_names_the_profile_file_it_cannot_read() {
    let tmp = TempDir::new();
    let dir = tmp.0.join("profiles");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("broken.toml"), "nonsense").unwrap();
    let (result, _) = run_with(&["save"], &desk(), &tmp.0, true, None);
    let line = error_line(&result.unwrap_err());
    assert!(line.contains("broken.toml"), "{line}");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
}

#[test]
fn commands_that_need_the_state_directory_say_so_and_the_others_do_not() {
    let tmp = TempDir::new();
    let display = desk();
    let run_without_state = |args: &[&str]| {
        let cli =
            Cli::try_parse_from(std::iter::once("crabrandr").chain(args.iter().copied())).unwrap();
        let mut backend = display.backend();
        let mut env = Env {
            backend: &mut backend,
            store_root: &tmp.0,
            state_dir: None,
            auto_save: true,
            lid: OPEN,
            lid_aware: true,
            socket: None,
            hooks: Config::default().hooks,
            hook_runner: None,
        };
        let mut out = Vec::new();
        run(&cli, &mut env, &mut out)
    };
    run_without_state(&["status"]).unwrap();
    run_without_state(&["list"]).unwrap();
    let line = error_line(&run_without_state(&["save"]).unwrap_err());
    assert!(line.contains("state directory"), "{line}");
    assert!(profiles(&tmp.0).is_empty());
}

#[test]
fn a_daemon_that_never_answers_fails_the_apply_within_the_timeout() {
    use std::{os::unix::net::UnixListener, time::Duration};
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    create_profile(&tmp.0, "solo", &fp, panel_only(&display, &tmp.0));
    let sockets = crate::testutil::TempDir::new();
    let listener = UnixListener::bind(sockets.socket()).unwrap();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (done, finished) = std::sync::mpsc::channel::<()>();
    let wedged = std::thread::spawn(move || {
        // Accepts and keeps the connection open, never answering, until the test says so.
        let held = listener.accept().unwrap();
        let _ = released.recv_timeout(Duration::from_secs(30));
        drop(held);
        let _ = done.send(());
    });
    let before = on_screen(&display);

    let cli = Cli::try_parse_from(["crabrandr", "apply", "solo"]).unwrap();
    let Command::Apply(args) = &cli.command else {
        panic!("not an apply")
    };
    let mut backend = display.backend();
    let state = tmp.0.join("state");
    let socket = sockets.socket();
    let mut env = Env {
        backend: &mut backend,
        store_root: &tmp.0,
        state_dir: Some(&state),
        auto_save: true,
        lid: OPEN,
        lid_aware: true,
        socket: Some(&socket),
        hooks: Config::default().hooks,
        hook_runner: None,
    };
    let mut out = Vec::new();
    let result = super::super::apply::run_within(
        args,
        false,
        &mut env,
        &mut out,
        Duration::from_millis(100),
    );
    let line = error_line(&result.unwrap_err());
    assert!(
        line.contains("cannot tell whether a daemon is running") && line.contains("did not answer"),
        "{line}"
    );
    assert!(out.is_empty());
    assert_eq!(on_screen(&display), before);
    assert!(display.applied().is_empty());
    assert!(!journal_path(&tmp.0).exists());
    release.send(()).unwrap();
    finished
        .recv_timeout(Duration::from_secs(10))
        .expect("the fake daemon thread did not finish after it was released");
    wedged.join().unwrap();
}

// ---- apply ----

#[test]
fn apply_a_profile_puts_its_layout_on_screen() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    create_profile(&tmp.0, "solo", &fp, panel_only(&display, &tmp.0));

    let v = ok_json(&["apply", "solo", "--json"], &display, &tmp.0);
    assert_eq!(on_screen(&display), panel_only_on_screen());
    assert_eq!(
        v["source"],
        serde_json::json!({"kind": "profile", "name": "solo"})
    );
    assert_eq!(v["fingerprint"], fp.as_str());
    assert_eq!(
        v["saved"],
        serde_json::json!({"result": "unchanged", "profile": "solo"})
    );
    assert_eq!(v["warnings"], serde_json::json!([]));
    assert!(!journal_path(&tmp.0).exists(), "the apply record is gone");
    assert_eq!(profiles(&tmp.0).len(), 1);
}

#[test]
fn apply_is_refused_while_another_process_holds_the_apply_lock() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    create_profile(&tmp.0, "solo", &fp, panel_only(&display, &tmp.0));
    // As an editor's trial without the daemon holds it, with its record on disk.
    let lock = crate::apply_lock::try_take(&tmp.0.join("state"))
        .unwrap()
        .unwrap();
    let previous = on_screen(&display);
    let record = ApplyRecord {
        kind: RecordKind::Trial,
        previous: panel_only_on_screen(),
        target: previous.clone(),
    };
    ApplyJournal::new(tmp.0.join("state"))
        .write(&record)
        .unwrap();

    let (result, out) = run_with(&["apply", "solo"], &display, &tmp.0, true, None);
    let line = error_line(&result.unwrap_err());
    assert!(line.contains("another crabrandr process"), "{line}");
    assert!(out.is_empty() && display.applied().is_empty());
    // The trial is not the CLI's to take back.
    assert!(journal_path(&tmp.0).exists());

    drop(lock);
    let (result, _) = run_with(&["apply", "solo"], &display, &tmp.0, true, None);
    result.unwrap();
    assert_eq!(on_screen(&display), panel_only_on_screen());
}

#[test]
fn apply_an_unbound_layout_binds_it_to_the_current_setup() {
    let tmp = TempDir::new();
    let display = desk();
    create_layout(&tmp.0, "imported", panel_only(&display, &tmp.0));

    let (result, text) = run_with(&["apply", "imported"], &display, &tmp.0, true, None);
    result.unwrap();
    assert!(text.contains("Applied layout `imported`."), "{text}");
    assert!(text.contains("new profile `laptop+del-0000`"), "{text}");
    assert_eq!(on_screen(&display), panel_only_on_screen());
    let saved = profiles(&tmp.0);
    assert_eq!(saved.len(), 1);
    assert_eq!(
        saved[0].fingerprint.as_str(),
        current_fingerprint(&display, &tmp.0)
    );
    assert_eq!(saved[0].layout, panel_only(&display, &tmp.0));
    // The layout file stays: applying binds, it does not move.
    assert!(
        ProfileStore::new(&tmp.0)
            .layouts()
            .contains("imported")
            .unwrap()
    );
}

#[test]
fn apply_replaces_the_profile_of_the_setup() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    create_profile(&tmp.0, "mine", &fp, layout_of(&[MonitorId::Internal]));
    create_layout(&tmp.0, "imported", panel_only(&display, &tmp.0));

    let v = ok_json(&["apply", "imported", "--json"], &display, &tmp.0);
    assert_eq!(
        v["saved"],
        serde_json::json!({"result": "replaced", "profile": "mine"})
    );
    let saved = profiles(&tmp.0);
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].layout, panel_only(&display, &tmp.0));
}

#[test]
fn no_save_and_auto_save_off_apply_without_saving() {
    let display = desk();
    for (args, auto_save) in [
        (&["apply", "imported", "--no-save", "--json"][..], true),
        (&["apply", "--no-save", "imported", "--json"][..], true),
        (&["apply", "imported", "--json"][..], false),
    ] {
        let tmp = TempDir::new();
        create_layout(&tmp.0, "imported", panel_only(&display, &tmp.0));
        let (result, out) = run_with(args, &display, &tmp.0, auto_save, None);
        result.unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v["saved"],
            serde_json::json!({"result": "off", "profile": null})
        );
        assert_eq!(on_screen(&display), panel_only_on_screen());
        assert!(profiles(&tmp.0).is_empty(), "{args:?}");
        let (_, text) = run_with(
            &["apply", "imported", "--no-save"],
            &display,
            &tmp.0,
            true,
            None,
        );
        assert!(text.contains("Not saved."), "{text}");
    }
}

#[test]
fn a_profile_wins_over_a_layout_of_the_same_name() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    create_profile(&tmp.0, "same", &fp, panel_only(&display, &tmp.0));
    create_layout(&tmp.0, "same", layout_of(&[MonitorId::Internal]));
    let v = ok_json(&["apply", "same", "--json"], &display, &tmp.0);
    assert_eq!(v["source"]["kind"], "profile");
}

#[test]
fn apply_of_an_unknown_name_fails_and_changes_nothing() {
    let tmp = TempDir::new();
    let display = desk();
    let (result, out) = run_with(&["apply", "nope"], &display, &tmp.0, true, None);
    let line = error_line(&result.unwrap_err());
    assert!(line.contains("no profile or layout named `nope`"), "{line}");
    assert!(out.is_empty() && display.applied().is_empty());
}

#[test]
fn a_layout_for_other_monitors_is_refused_before_anything_changes() {
    let tmp = TempDir::new();
    let display = desk();
    let unplugged: MonitorId = format!("edid:{}", "e".repeat(64)).parse().unwrap();
    create_layout(
        &tmp.0,
        "elsewhere",
        Layout {
            outputs: [
                (MonitorId::Internal, enabled(0, true)),
                (unplugged, enabled(1920, false)),
            ]
            .into(),
        },
    );
    let before = on_screen(&display);
    let (result, out) = run_with(&["apply", "elsewhere"], &display, &tmp.0, true, None);
    let line = error_line(&result.unwrap_err());
    assert!(
        line.contains("is in the layout but not connected"),
        "{line}"
    );
    assert!(!line.contains('\n') && out.is_empty());
    assert_eq!(on_screen(&display), before);
    assert!(display.applied().is_empty());
    assert!(profiles(&tmp.0).is_empty());
}

#[test]
fn a_failed_step_is_one_error_line_and_the_screen_is_back() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    create_profile(&tmp.0, "solo", &fp, panel_only(&display, &tmp.0));
    let before = on_screen(&display);
    display.fail_apply_at(
        crabrandr_core::backend::fake::Step::on(
            ConnectorName::new("DP-2"),
            crabrandr_core::backend::ApplyStep::Disable,
        ),
        "refused",
    );
    let (result, out) = run_with(&["apply", "solo"], &display, &tmp.0, true, None);
    let line = error_line(&result.unwrap_err());
    assert!(
        line.contains("refused") && line.contains("previous layout restored"),
        "{line}"
    );
    assert!(!line.contains('\n') && out.is_empty());
    assert_eq!(on_screen(&display), before);
    assert!(!journal_path(&tmp.0).exists());
}

#[test]
fn an_interrupted_apply_is_settled_before_the_new_one() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    create_profile(&tmp.0, "solo", &fp, panel_only(&display, &tmp.0));
    // An earlier process died halfway: the screen shows neither its layout before nor its
    // target.
    let before = on_screen(&display);
    let mut half = before.clone();
    half.outputs
        .insert(ConnectorName::new("DP-2"), enabled(5000, false));
    display.backend().apply(&half).unwrap();
    let target = ResolvedLayout {
        outputs: [(ConnectorName::new("eDP-1"), enabled(0, true))].into(),
    };
    ApplyJournal::new(tmp.0.join("state"))
        .write(&ApplyRecord {
            kind: RecordKind::Apply,
            previous: before.clone(),
            target,
        })
        .unwrap();
    let applied_before = display.applied().len();

    let v = ok_json(&["apply", "solo", "--json"], &display, &tmp.0);
    let applied = display.applied();
    assert_eq!(
        applied[applied_before], before,
        "the old layout comes back first"
    );
    assert_eq!(applied.last().unwrap(), &panel_only_on_screen());
    assert_eq!(applied.len(), applied_before + 2);
    let warnings = v["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].as_str().unwrap().contains("cut short"));
    assert!(!journal_path(&tmp.0).exists());
}

#[test]
fn an_apply_that_cannot_settle_the_old_one_stops() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    create_profile(&tmp.0, "solo", &fp, panel_only(&display, &tmp.0));
    let before = on_screen(&display);
    // The layout before names an output that is gone: it cannot be had again.
    let mut previous = before.clone();
    previous
        .outputs
        .insert(ConnectorName::new("GONE-1"), enabled(5000, false));
    ApplyJournal::new(tmp.0.join("state"))
        .write(&ApplyRecord {
            kind: RecordKind::Apply,
            previous,
            target: ResolvedLayout {
                outputs: [(ConnectorName::new("eDP-1"), enabled(10, true))].into(),
            },
        })
        .unwrap();
    let (result, _) = run_with(&["apply", "solo"], &display, &tmp.0, true, None);
    let line = error_line(&result.unwrap_err());
    assert!(line.contains("could not be restored"), "{line}");
    assert_eq!(on_screen(&display), before);
}

#[test]
fn with_a_daemon_running_apply_goes_through_it_with_the_same_output() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    create_profile(&tmp.0, "solo", &fp, panel_only(&display, &tmp.0));
    let unplugged: MonitorId = format!("edid:{}", "e".repeat(64)).parse().unwrap();
    create_layout(
        &tmp.0,
        "elsewhere",
        Layout {
            outputs: [
                (MonitorId::Internal, enabled(0, true)),
                (unplugged, enabled(1920, false)),
            ]
            .into(),
        },
    );
    let sockets = crate::testutil::TempDir::new();
    let socket = sockets.socket();
    let mut config = crate::testutil::display_config(&tmp.0, &display);
    config.store_root = tmp.0.clone();
    config.state_dir = tmp.0.join("state");
    let daemon = crate::testutil::TestDaemon::start_with_display(&socket, config).unwrap();
    // The CLI's own display connection stays unused while the daemon applies.
    let unused = desk();
    let commands: [&[&str]; 3] = [
        &["apply", "solo"],
        &["apply", "solo", "--json"],
        &["apply", "elsewhere"],
    ];
    let outputs = |display: &FakeDisplay| {
        commands.map(|args| {
            let (result, out) = run_with(args, display, &tmp.0, true, Some(&socket));
            (result.map_err(|error| error_line(&error)), out)
        })
    };
    let through_daemon = outputs(&unused);
    assert!(unused.applied().is_empty());
    assert_eq!(on_screen(&display), panel_only_on_screen());
    assert_eq!(
        display.applied().len(),
        2,
        "the daemon applied `solo` twice"
    );
    daemon.stop();

    let direct = outputs(&display);
    assert_eq!(display.applied().len(), 4, "applied in-process");
    assert_eq!(through_daemon, direct);
    assert_eq!(
        direct[0],
        (
            Ok(()),
            "Applied profile `solo`.\nProfile for this setup: `solo`.\n".to_owned()
        )
    );
    let json: Value = serde_json::from_str(&direct[1].1).unwrap();
    assert_eq!(json["fingerprint"], fp.as_str());
    let line = direct[2].0.as_ref().unwrap_err();
    assert!(
        line.contains("is in the layout but not connected"),
        "{line}"
    );
    assert!(direct[2].1.is_empty());
}

#[test]
fn save_works_beside_a_running_daemon() {
    let tmp = TempDir::new();
    let display = desk();
    let sockets = crate::testutil::TempDir::new();
    let daemon = crate::testutil::TestDaemon::start(&sockets.socket()).unwrap();
    let (result, out) = run_with(&["save"], &display, &tmp.0, true, Some(&sockets.socket()));
    result.unwrap();
    assert!(out.contains("Saved the current layout"), "{out}");
    assert_eq!(profiles(&tmp.0).len(), 1);
    assert!(display.applied().is_empty());
    daemon.stop();
}

#[test]
fn apply_and_save_parse_as_documented() {
    let parse = |args: &[&str]| {
        Cli::try_parse_from(std::iter::once("crabrandr").chain(args.iter().copied()))
    };
    assert!(parse(&["apply"]).is_err());
    assert!(parse(&["apply", "a", "b"]).is_err());
    assert!(parse(&["save", "a", "b"]).is_err());
    let cli = parse(&["apply", "--json", "x", "--no-save"]).unwrap();
    assert!(cli.json && cli.command.needs_display());
    let Command::Apply(args) = cli.command else {
        panic!("not an apply")
    };
    assert_eq!((args.name.as_str(), args.no_save), ("x", true));
    let Command::Save(args) = parse(&["save"]).unwrap().command else {
        panic!("not a save")
    };
    assert_eq!(args.name, None);
}

#[test]
fn json_keys_are_exactly_the_documented_ones() {
    let tmp = TempDir::new();
    let display = desk();
    create_layout(&tmp.0, "imported", panel_only(&display, &tmp.0));
    let applied = ok_json(&["apply", "imported", "--json"], &display, &tmp.0);
    assert_documented(&applied, "## `apply`", 0);
    assert_documented(&applied["source"], "## `apply`", 1);
    assert_documented(&applied["saved"], "## `apply`", 2);

    let saved = ok_json(&["save", "renamed", "--json"], &display, &tmp.0);
    assert_eq!(saved["renamed_from"], "laptop+del-0000");
    assert_documented(&saved, "## `save`", 0);
    let plain = ok_json(&["save", "--json"], &display, &tmp.0);
    assert_documented_subset(&plain, "## `save`", 0);
}

// ---- several profiles for one setup (R-PROF-9) ----

/// The name `status` tells and the names `list` marks.
fn told(display: &FakeDisplay, root: &std::path::Path) -> (Value, Vec<String>) {
    let status = ok_json(&["status", "--json"], display, root);
    let list = ok_json(&["list", "--json"], display, root);
    let marked = list["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["current"] == true)
        .map(|p| p["name"].as_str().unwrap().to_owned())
        .collect();
    (status, marked)
}

#[test]
fn the_profile_applied_last_is_the_one_status_and_list_tell() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    create_profile(&tmp.0, "desk", &fp, layout_of(&[MonitorId::Internal]));
    create_profile(&tmp.0, "work", &fp, panel_only(&display, &tmp.0));
    create_layout(&tmp.0, "imported", panel_only(&display, &tmp.0));

    ok_json(&["apply", "work", "--json"], &display, &tmp.0);
    let (status, marked) = told(&display, &tmp.0);
    assert_eq!(status["profile"], "work");
    assert_eq!(status["profile_warning"], Value::Null);
    assert_eq!(marked, ["work"]);

    let v = ok_json(&["apply", "imported", "--json"], &display, &tmp.0);
    assert_eq!(v["saved"]["profile"], "work");

    std::fs::remove_file(tmp.0.join("profiles/work.toml")).unwrap();
    let (status, marked) = told(&display, &tmp.0);
    assert_eq!(status["profile"], "desk");
    assert_eq!(marked, ["desk"]);
    let (result, text) = run_with(&["status"], &display, &tmp.0, true, None);
    result.unwrap();
    assert_eq!(text.matches("`work`, is gone").count(), 1, "{text}");
}
