use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
};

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

    let check = |what: &str| {
        // In a thread of its own: a read that blocks fails the test instead of hanging it.
        let (sender, receiver) = std::sync::mpsc::channel();
        let reader = journal.clone();
        std::thread::spawn(move || sender.send(reader.read()));
        let error = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap_or_else(|_| panic!("reading {what} blocked"))
            .unwrap_err();
        assert!(matches!(error, JournalError::Io { .. }), "{what}: {error}");
        assert!(
            error.to_string().ends_with(": not a file"),
            "{what}: {error}"
        );
    };

    fs::rename(&fifo, journal.path()).unwrap();
    check("a FIFO");

    fs::rename(journal.path(), &fifo).unwrap();
    std::os::unix::fs::symlink(&fifo, journal.path()).unwrap();
    check("a link to a FIFO");

    fs::remove_file(journal.path()).unwrap();
    fs::create_dir(journal.path()).unwrap();
    check("a directory");

    fs::remove_dir(journal.path()).unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(journal.path()).unwrap();
    check("a socket");
}
