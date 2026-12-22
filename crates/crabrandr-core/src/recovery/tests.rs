use std::{
    fs,
    os::unix::fs::{FileTypeExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
};

use super::journal::read_text_with;
use super::*;
use crate::backend::{ApplyStep, BackendError};
use crate::lid::{LidReading, LidState};
use crate::model::{ConnectorName, Mode, RefreshRate, RequestedMode};

fn connector(name: &str) -> ConnectorName {
    ConnectorName::new(name)
}

fn mode(width: u32, height: u32) -> Mode {
    Mode {
        width,
        height,
        refresh: RefreshRate::from_millihertz(60_000),
        interlaced: false,
    }
}

fn enabled(x: i32, primary: bool) -> OutputConfig {
    OutputConfig::Enabled(OutputSettings {
        mode: mode(1920, 1080).into(),
        position: Position { x, y: 0 },
        rotation: Default::default(),
        reflection: Default::default(),
        scale: Default::default(),
        primary,
    })
}

fn output(name: &str, current: OutputConfig) -> Output {
    Output {
        connector: connector(name),
        connection: Connection::Connected,
        modes: vec![mode(1280, 720), mode(1920, 1080)],
        preferred_mode: Some(mode(1920, 1080)),
        current,
        edid: None,
    }
}

fn disconnected(name: &str, current: OutputConfig) -> Output {
    Output {
        connection: Connection::Disconnected,
        modes: Vec::new(),
        preferred_mode: None,
        ..output(name, current)
    }
}

fn layout<const N: usize>(outputs: [(&str, OutputConfig); N]) -> ResolvedLayout {
    ResolvedLayout {
        outputs: outputs
            .into_iter()
            .map(|(name, config)| (connector(name), config))
            .collect(),
    }
}

/// Panel on the left, external monitor primary on the right.
fn docked() -> ResolvedLayout {
    layout([("eDP-1", enabled(0, false)), ("DP-1", enabled(1920, true))])
}

/// External monitor only.
fn external_only() -> ResolvedLayout {
    layout([
        ("eDP-1", OutputConfig::Disabled),
        ("DP-1", enabled(0, true)),
    ])
}

fn showing(layout: &ResolvedLayout) -> Vec<Output> {
    layout
        .outputs
        .iter()
        .map(|(name, config)| output(name.as_str(), *config))
        .collect()
}

fn record(kind: RecordKind) -> ApplyRecord {
    ApplyRecord {
        kind,
        previous: docked(),
        target: external_only(),
    }
}

#[test]
fn current_layout_lists_connected_outputs_as_they_are() {
    let outputs = vec![
        output("eDP-1", enabled(0, false)),
        output("DP-1", enabled(1920, true)),
        disconnected("HDMI-1", enabled(3840, false)),
    ];
    assert_eq!(current_layout(&outputs), docked());
}

#[test]
fn shows_a_layout_that_is_on_screen() {
    assert!(shows(&showing(&docked()), &docked()));
    assert!(!shows(&showing(&docked()), &external_only()));
}

#[test]
fn outputs_a_layout_does_not_list_must_be_off() {
    let mut outputs = showing(&docked());
    outputs.push(disconnected("HDMI-1", OutputConfig::Disabled));
    assert!(shows(&outputs, &docked()));
    outputs.push(disconnected("HDMI-2", enabled(3840, false)));
    assert!(!shows(&outputs, &docked()));
}

#[test]
fn an_output_the_layout_lists_must_exist() {
    let outputs = vec![output("eDP-1", enabled(0, false))];
    assert!(!shows(&outputs, &docked()));
}

#[test]
fn an_open_refresh_rate_matches_any_rate() {
    let mut open = docked();
    if let Some(OutputConfig::Enabled(settings)) = open.outputs.get_mut(&connector("DP-1")) {
        settings.mode.refresh = None;
    }
    assert!(shows(&showing(&docked()), &open));

    let mut other_rate = docked();
    if let Some(OutputConfig::Enabled(settings)) = other_rate.outputs.get_mut(&connector("DP-1")) {
        settings.mode.refresh = RefreshRate::from_millihertz(50_000);
    }
    assert!(!shows(&showing(&docked()), &other_rate));
}

#[test]
fn every_setting_counts() {
    let mut moved = docked();
    if let Some(OutputConfig::Enabled(settings)) = moved.outputs.get_mut(&connector("DP-1")) {
        settings.position.y = 10;
    }
    assert!(!shows(&showing(&docked()), &moved));

    let mut not_primary = docked();
    if let Some(OutputConfig::Enabled(settings)) = not_primary.outputs.get_mut(&connector("DP-1")) {
        settings.primary = false;
    }
    assert!(!shows(&showing(&docked()), &not_primary));
}

#[test]
fn an_apply_whose_target_is_on_screen_is_done() {
    let outputs = showing(&external_only());
    assert_eq!(
        decide(&record(RecordKind::Apply), &outputs),
        Decision::TargetShown
    );
}

#[test]
fn an_apply_that_never_started_needs_nothing() {
    let outputs = showing(&docked());
    assert_eq!(
        decide(&record(RecordKind::Apply), &outputs),
        Decision::PreviousShown
    );
}

#[test]
fn a_partly_applied_layout_is_taken_back() {
    // Cut short after turning the panel off: the external monitor is still at 1920.
    let outputs = vec![
        output("eDP-1", OutputConfig::Disabled),
        output("DP-1", enabled(1920, true)),
    ];
    assert_eq!(
        decide(&record(RecordKind::Apply), &outputs),
        Decision::ReapplyPrevious
    );
    // Cut short with everything off: a black screen.
    let dark = vec![
        output("eDP-1", OutputConfig::Disabled),
        output("DP-1", OutputConfig::Disabled),
    ];
    assert_eq!(
        decide(&record(RecordKind::Apply), &dark),
        Decision::ReapplyPrevious
    );
}

#[test]
fn an_unconfirmed_trial_is_always_taken_back() {
    let outputs = showing(&external_only());
    assert_eq!(
        decide(&record(RecordKind::Trial), &outputs),
        Decision::ReapplyPrevious
    );
    assert_eq!(
        decide(&record(RecordKind::Trial), &showing(&docked())),
        Decision::PreviousShown
    );
}

#[test]
fn no_rescue_while_a_connected_output_is_on() {
    assert_eq!(rescue_layout(&showing(&docked()), None), None);
}

fn rescued(connector_name: &str, mode: Mode) -> ResolvedLayout {
    layout([(
        connector_name,
        OutputConfig::Enabled(OutputSettings {
            mode: RequestedMode::from(mode),
            position: Position::default(),
            rotation: Default::default(),
            reflection: Default::default(),
            scale: Default::default(),
            primary: true,
        }),
    )])
}

#[test]
fn rescue_enables_the_internal_panel_at_its_preferred_mode() {
    let mut panel = output("eDP-1", OutputConfig::Disabled);
    panel.preferred_mode = Some(mode(1280, 720));
    let outputs = vec![
        output("DP-1", OutputConfig::Disabled),
        panel,
        // An output left enabled without a monitor lights nothing.
        disconnected("HDMI-1", enabled(0, false)),
    ];
    assert_eq!(
        rescue_layout(&outputs, None),
        Some(rescued("eDP-1", mode(1280, 720)))
    );
}

#[test]
fn rescue_without_a_panel_enables_the_first_connected_output() {
    let mut first = output("DP-2", OutputConfig::Disabled);
    first.preferred_mode = None;
    let outputs = vec![
        output("HDMI-1", OutputConfig::Disabled),
        first,
        disconnected("DP-1", OutputConfig::Disabled),
    ];
    // No preferred mode: the first mode it offers.
    assert_eq!(
        rescue_layout(&outputs, None),
        Some(rescued("DP-2", mode(1280, 720)))
    );
}

#[test]
fn rescue_skips_outputs_without_modes() {
    let mut panel = output("eDP-1", OutputConfig::Disabled);
    panel.modes.clear();
    panel.preferred_mode = None;
    let outputs = vec![panel, output("DP-1", OutputConfig::Disabled)];
    assert_eq!(
        rescue_layout(&outputs, None),
        Some(rescued("DP-1", mode(1920, 1080)))
    );
    assert_eq!(
        rescue_layout(&[disconnected("DP-1", OutputConfig::Disabled)], None),
        None
    );
}

const CLOSED: Option<LidReading> = Some(LidReading::Lid(LidState::Closed));
const OPEN: Option<LidReading> = Some(LidReading::Lid(LidState::Open));

#[test]
fn rescue_with_the_lid_closed_lights_an_external_output() {
    let outputs = vec![
        output("eDP-1", OutputConfig::Disabled),
        output("HDMI-1", OutputConfig::Disabled),
        output("DP-1", OutputConfig::Disabled),
    ];
    let panel = Some(rescued("eDP-1", mode(1920, 1080)));
    assert_eq!(rescue_layout(&outputs, OPEN), panel);
    assert_eq!(rescue_layout(&outputs, Some(LidReading::NoLid)), panel);
    // An unknown lid counts as open.
    assert_eq!(rescue_layout(&outputs, None), panel);
    assert_eq!(
        rescue_layout(&outputs, CLOSED),
        Some(rescued("DP-1", mode(1920, 1080)))
    );
}

#[test]
fn rescue_with_the_lid_closed_and_nothing_else_lights_the_panel() {
    let outputs = vec![
        output("eDP-1", OutputConfig::Disabled),
        disconnected("DP-1", OutputConfig::Disabled),
    ];
    assert_eq!(
        rescue_layout(&outputs, CLOSED),
        Some(rescued("eDP-1", mode(1920, 1080)))
    );
}

#[test]
fn a_panel_behind_a_closed_lid_does_not_count_as_lit() {
    let outputs = vec![
        output("eDP-1", enabled(0, true)),
        output("DP-1", OutputConfig::Disabled),
    ];
    assert_eq!(
        rescue_layout(&outputs, CLOSED),
        Some(rescued("DP-1", mode(1920, 1080)))
    );
    assert_eq!(rescue_layout(&outputs, OPEN), None);
    assert_eq!(rescue_layout(&outputs, None), None);

    // With no external output that offers a mode, the closed panel is all there is.
    let mut no_modes = output("DP-1", OutputConfig::Disabled);
    no_modes.modes.clear();
    no_modes.preferred_mode = None;
    let alone = vec![output("eDP-1", enabled(0, true)), no_modes];
    assert_eq!(rescue_layout(&alone, CLOSED), None);
    // An enabled external output is lit whatever the lid.
    let both = vec![
        output("eDP-1", enabled(0, false)),
        output("DP-1", enabled(1920, true)),
    ];
    assert_eq!(rescue_layout(&both, CLOSED), None);
}

#[test]
fn only_an_unknown_screen_keeps_the_record() {
    let rollback_failed = ApplyError::RollbackFailed {
        output: None,
        step: ApplyStep::ScreenSize,
        reason: "a".into(),
        rollback_reason: "b".into(),
    };
    assert!(keeps_record(&rollback_failed));
    assert!(keeps_record(&ApplyError::Backend(
        BackendError::ConnectionLost("gone".into())
    )));
    let known = [
        ApplyError::NoEnabledOutput,
        ApplyError::Rejected {
            output: None,
            reason: "too big".into(),
        },
        ApplyError::StepFailed {
            output: Some(connector("DP-1")),
            step: ApplyStep::Configure,
            reason: "bad match".into(),
            retryable: false,
        },
        ApplyError::Backend(BackendError::Request("refused".into())),
    ];
    for error in known {
        assert!(!keeps_record(&error), "{error:?}");
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "crabrandr-journal-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn journal_round_trips_a_record_and_creates_its_directory() {
    let dir = TempDir::new();
    let journal = ApplyJournal::new(dir.0.join("state"));
    assert!(journal.read().unwrap().is_none());
    for kind in [RecordKind::Apply, RecordKind::Trial] {
        journal.write(&record(kind)).unwrap();
        assert_eq!(journal.read().unwrap(), Some(record(kind)));
    }
    let text = fs::read_to_string(journal.path()).unwrap();
    assert!(text.starts_with("version = 1\n"), "{text}");
    journal.remove().unwrap();
    assert!(journal.read().unwrap().is_none());
    // Removing what is not there is fine.
    journal.remove().unwrap();
}

#[test]
fn journal_keeps_an_empty_layout() {
    let dir = TempDir::new();
    let journal = ApplyJournal::new(&dir.0);
    let empty = ApplyRecord {
        kind: RecordKind::Apply,
        previous: ResolvedLayout::default(),
        target: docked(),
    };
    journal.write(&empty).unwrap();
    assert_eq!(journal.read().unwrap(), Some(empty));
}

#[test]
fn journal_reports_a_file_it_cannot_use() {
    let dir = TempDir::new();
    let journal = ApplyJournal::new(&dir.0);
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(journal.path(), "not toml [").unwrap();
    assert!(matches!(journal.read(), Err(JournalError::Invalid(_))));

    journal.write(&record(RecordKind::Apply)).unwrap();
    let text = fs::read_to_string(journal.path()).unwrap();
    fs::write(journal.path(), text.replace("version = 1", "version = 7")).unwrap();
    let error = journal.read().unwrap_err();
    assert!(error.to_string().contains("version 7"), "{error}");

    fs::write(journal.path(), "version = 1\nkind = \"apply\"\n").unwrap();
    assert!(matches!(journal.read(), Err(JournalError::Invalid(_))));
}

#[test]
fn journal_reads_bytes_that_are_not_utf8_as_no_record() {
    let dir = TempDir::new();
    let journal = ApplyJournal::new(&dir.0);
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(journal.path(), [0xff, 0xfe, 0x00, 0xff]).unwrap();
    let error = journal.read().unwrap_err();
    assert!(matches!(error, JournalError::Invalid(_)), "{error}");
    assert!(error.to_string().contains("not UTF-8"), "{error}");
}

#[test]
fn journal_does_not_block_on_what_is_not_a_file() {
    let dir = TempDir::new();
    fs::create_dir_all(&dir.0).unwrap();
    let journal = ApplyJournal::new(&dir.0);
    let fifo = dir.0.join("fifo");
    rustix::fs::mkfifoat(rustix::fs::CWD, &fifo, rustix::fs::Mode::RWXU).unwrap();

    let check = |what: &str, ends: &str| {
        // In a thread of its own: a read that blocks fails the test instead of hanging it.
        let (sender, receiver) = std::sync::mpsc::channel();
        let reader = journal.clone();
        std::thread::spawn(move || sender.send(reader.read()));
        let error = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap_or_else(|_| panic!("reading {what} blocked"))
            .unwrap_err();
        assert!(matches!(error, JournalError::Io { .. }), "{what}: {error}");
        assert!(error.to_string().ends_with(ends), "{what}: {error}");
    };

    fs::rename(&fifo, journal.path()).unwrap();
    check("a FIFO", ": not a file");

    fs::rename(journal.path(), &fifo).unwrap();
    std::os::unix::fs::symlink(&fifo, journal.path()).unwrap();
    check("a link to a FIFO", ": not a file");

    fs::remove_file(journal.path()).unwrap();
    fs::create_dir(journal.path()).unwrap();
    check("a directory", ": it is a directory; remove it");

    fs::remove_dir(journal.path()).unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(journal.path()).unwrap();
    check("a socket", ": not a file");
}

#[test]
fn a_directory_at_the_record_path_is_said_to_need_removing() {
    let dir = TempDir::new();
    let journal = ApplyJournal::new(&dir.0);
    fs::create_dir_all(journal.path()).unwrap();
    let told = format!("{}: it is a directory; remove it", journal.path().display());
    assert_eq!(journal.read().unwrap_err().to_string(), told);
    let written = journal.write(&record(RecordKind::Apply)).unwrap_err();
    assert_eq!(written.to_string(), told);
    assert_eq!(journal.remove().unwrap_err().to_string(), told);
}

/// Writes a record in a thread of its own: a write that blocks fails the test.
fn write_in_time(journal: &ApplyJournal) {
    let (sender, receiver) = std::sync::mpsc::channel();
    let writer = journal.clone();
    std::thread::spawn(move || sender.send(writer.write(&record(RecordKind::Apply))));
    receiver
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("writing the record blocked")
        .unwrap();
}

/// The journal of a state directory, and a directory outside it.
fn state_and_outside() -> (TempDir, PathBuf, ApplyJournal) {
    let dir = TempDir::new();
    let outside = dir.0.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(dir.0.join("state")).unwrap();
    let journal = ApplyJournal::new(dir.0.join("state"));
    (dir, outside, journal)
}

fn mode_of(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

/// The record at the journal's path is a regular file, readable, with the mode a new file
/// gets here.
fn assert_fresh_record(journal: &ApplyJournal, outside: &Path) {
    let meta = fs::symlink_metadata(journal.path()).unwrap();
    assert!(meta.is_file(), "{:?}", meta.file_type());
    let plain = outside.join("plain");
    fs::write(&plain, "").unwrap();
    assert_eq!(mode_of(journal.path()), mode_of(&plain));
    assert_eq!(journal.read().unwrap(), Some(record(RecordKind::Apply)));
}

#[test]
fn journal_replaces_a_link_to_a_file_outside_and_leaves_that_file() {
    let (_dir, outside, journal) = state_and_outside();
    let victim = outside.join("victim");
    fs::write(&victim, "keep me").unwrap();
    fs::set_permissions(&victim, fs::Permissions::from_mode(0o400)).unwrap();
    symlink(&victim, journal.path()).unwrap();

    write_in_time(&journal);

    assert_eq!(fs::read_to_string(&victim).unwrap(), "keep me");
    assert_eq!(mode_of(&victim), 0o400);
    assert_fresh_record(&journal, &outside);
}

#[test]
fn journal_replaces_a_link_that_leads_nowhere() {
    let (_dir, outside, journal) = state_and_outside();
    // To a file that is not there, and to itself.
    for target in [outside.join("missing"), journal.path().to_owned()] {
        let _ = fs::remove_file(journal.path());
        symlink(&target, journal.path()).unwrap();
        write_in_time(&journal);
        assert!(!outside.join("missing").exists());
        assert_fresh_record(&journal, &outside);
    }
}

#[test]
fn journal_replaces_a_fifo_and_a_link_to_one_without_taking_the_mode() {
    let (_dir, outside, journal) = state_and_outside();
    let fifo = |path: &Path| {
        rustix::fs::mkfifoat(rustix::fs::CWD, path, rustix::fs::Mode::WUSR).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o200)).unwrap();
    };

    fifo(journal.path());
    write_in_time(&journal);
    assert_fresh_record(&journal, &outside);

    let elsewhere = outside.join("fifo");
    fifo(&elsewhere);
    fs::remove_file(journal.path()).unwrap();
    symlink(&elsewhere, journal.path()).unwrap();
    write_in_time(&journal);
    assert_fresh_record(&journal, &outside);
    let kept = fs::symlink_metadata(&elsewhere).unwrap();
    assert!(kept.file_type().is_fifo());
    assert_eq!(mode_of(&elsewhere), 0o200);
}

#[test]
fn journal_keeps_the_mode_of_a_record_but_not_one_the_owner_cannot_use() {
    let (_dir, _outside, journal) = state_and_outside();
    journal.write(&record(RecordKind::Apply)).unwrap();
    for (before, after) in [(0o640, 0o640), (0o000, 0o600), (0o200, 0o600)] {
        fs::set_permissions(journal.path(), fs::Permissions::from_mode(before)).unwrap();
        journal.write(&record(RecordKind::Trial)).unwrap();
        assert_eq!(mode_of(journal.path()), after, "from {before:o}");
        assert_eq!(journal.read().unwrap(), Some(record(RecordKind::Trial)));
    }
}

#[test]
fn opening_the_record_is_retried_when_interrupted() {
    let dir = TempDir::new();
    let journal = ApplyJournal::new(&dir.0);
    journal.write(&record(RecordKind::Apply)).unwrap();
    let mut calls = 0;
    let text = read_text_with(journal.path(), |path, flags| {
        calls += 1;
        if calls < 3 {
            return Err(rustix::io::Errno::INTR);
        }
        rustix::fs::open(path, flags, rustix::fs::Mode::empty())
    })
    .unwrap();
    assert_eq!(calls, 3);
    assert_eq!(text, fs::read_to_string(journal.path()).unwrap());
}

fn at(x: i32, y: i32, primary: bool) -> OutputConfig {
    OutputConfig::Enabled(OutputSettings {
        mode: mode(1920, 1080).into(),
        position: Position { x, y },
        rotation: Default::default(),
        reflection: Default::default(),
        scale: Default::default(),
        primary,
    })
}

#[test]
fn a_gone_output_still_enabled_is_switched_off_and_the_panel_made_primary() {
    // Undocked: the monitor on DP-1 is gone, its output still on.
    let outputs = vec![
        output("eDP-1", enabled(0, false)),
        disconnected("DP-1", enabled(1920, true)),
    ];
    let (gone, layout) = gone_outputs_off(&outputs).unwrap();
    assert_eq!(gone, [connector("DP-1")]);
    assert_eq!(layout, self::layout([("eDP-1", enabled(0, true))]));

    // The panel before another output whose name comes first.
    let outputs = vec![
        output("DP-2", enabled(1920, false)),
        output("eDP-1", enabled(0, false)),
        disconnected("DP-1", enabled(3840, true)),
    ];
    let (_, layout) = gone_outputs_off(&outputs).unwrap();
    assert_eq!(
        layout,
        self::layout([("DP-2", enabled(1920, false)), ("eDP-1", enabled(0, true))])
    );
}

#[test]
fn what_is_left_moves_to_the_origin_and_keeps_its_primary() {
    let outputs = vec![
        disconnected("DP-1", at(0, 0, false)),
        output("eDP-1", at(1920, 360, false)),
        output("HDMI-1", at(3840, 0, true)),
        output("DP-2", OutputConfig::Disabled),
    ];
    let (gone, layout) = gone_outputs_off(&outputs).unwrap();
    assert_eq!(gone, [connector("DP-1")]);
    assert_eq!(
        layout,
        self::layout([
            ("DP-2", OutputConfig::Disabled),
            ("HDMI-1", at(1920, 0, true)),
            ("eDP-1", at(0, 360, false)),
        ])
    );
}

#[test]
fn without_a_lit_panel_the_first_lit_output_becomes_primary() {
    let outputs = vec![
        output("eDP-1", OutputConfig::Disabled),
        output("HDMI-1", enabled(1920, false)),
        output("DP-2", enabled(0, false)),
        disconnected("DP-1", enabled(3840, true)),
    ];
    let (_, layout) = gone_outputs_off(&outputs).unwrap();
    assert_eq!(
        layout,
        self::layout([
            ("DP-2", enabled(0, true)),
            ("HDMI-1", enabled(1920, false)),
            ("eDP-1", OutputConfig::Disabled),
        ])
    );
}

#[test]
fn nothing_to_switch_off_without_a_gone_output_or_a_lit_one() {
    // Nothing is gone; a gone output that is off already.
    let outputs = vec![
        output("eDP-1", enabled(0, true)),
        disconnected("DP-1", OutputConfig::Disabled),
    ];
    assert_eq!(gone_outputs_off(&outputs), None);
    // No connected output lit: that is for the rescue.
    let outputs = vec![
        output("eDP-1", OutputConfig::Disabled),
        disconnected("DP-1", enabled(0, true)),
    ];
    assert_eq!(gone_outputs_off(&outputs), None);
    assert!(rescue_layout(&outputs, None).is_some());
}

#[test]
fn an_output_of_unknown_connection_is_not_gone_and_keeps_what_it_shows() {
    // Some drivers report a working VGA or virtual output with an unknown connection.
    let unknown = |name: &str, current: OutputConfig| Output {
        connection: Connection::Unknown,
        ..output(name, current)
    };
    let outputs = vec![
        output("eDP-1", enabled(0, true)),
        unknown("VGA-1", enabled(1920, false)),
        disconnected("DP-1", enabled(3840, false)),
    ];
    let (gone, layout) = gone_outputs_off(&outputs).unwrap();
    assert_eq!(gone, [connector("DP-1")]);
    assert_eq!(
        layout,
        self::layout([("VGA-1", enabled(1920, false)), ("eDP-1", enabled(0, true))])
    );
    // Alone, it is nothing to switch off.
    let outputs = vec![
        output("eDP-1", enabled(0, true)),
        unknown("VGA-1", enabled(1920, false)),
    ];
    assert_eq!(gone_outputs_off(&outputs), None);
}

#[test]
fn a_panel_below_the_gone_output_moves_up_to_the_origin() {
    let outputs = vec![
        disconnected("DP-1", at(0, 0, true)),
        output("eDP-1", at(320, 1080, false)),
    ];
    let (_, layout) = gone_outputs_off(&outputs).unwrap();
    assert_eq!(layout, self::layout([("eDP-1", at(0, 0, true))]));
}
