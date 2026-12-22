//! [`Editor::follow`]: edits not applied across a change of the monitors (R-GUI-8).

use super::*;

fn config_of<'a>(editor: &'a Editor, connector: &str) -> &'a OutputConfig {
    &editor
        .monitors()
        .iter()
        .find(|m| m.connector.as_str() == connector)
        .unwrap_or_else(|| panic!("no {connector}"))
        .config
}

fn names(list: &[ConnectorName]) -> Vec<&str> {
    list.iter().map(ConnectorName::as_str).collect()
}

/// Edits `connector`'s settings as the panel would.
fn edit(editor: &mut Editor, connector: &str, change: impl FnOnce(&mut OutputConfig)) {
    let m = editor
        .monitors
        .iter_mut()
        .find(|m| m.connector.as_str() == connector)
        .unwrap();
    change(&mut m.config);
}

fn turned(config: &mut OutputConfig) {
    if let OutputConfig::Enabled(settings) = config {
        settings.rotation = Rotation::Left;
    }
}

#[test]
fn an_undock_keeps_the_edits_of_the_panel_marked_and_drops_those_of_the_monitor_gone() {
    let mut editor = two();
    edit(&mut editor, "eDP-1", turned);
    edit(&mut editor, "DP-1", |config| {
        *config = OutputConfig::Disabled
    });

    let followed = editor.follow(vec![on("eDP-1", 0, 0)]);

    assert!(followed.setup_changed);
    assert_eq!(names(&followed.went), ["DP-1"]);
    assert_eq!(names(&followed.kept), ["eDP-1"]);
    assert_eq!(
        followed.dropped,
        [(ConnectorName::new("DP-1"), Dropped::Gone)]
    );
    assert_eq!(editor.monitors().len(), 1);
    assert_eq!(
        config_of(&editor, "eDP-1").settings().unwrap().rotation,
        Rotation::Left
    );
    assert_eq!(editor.carried(), [&ConnectorName::new("eDP-1")]);
    assert!(editor.has_edits());
    let label = &editor.scene(CANVAS).labels[0].1;
    assert!(label.ends_with(CARRIED_MARK), "{label}");
}

#[test]
fn without_edits_the_editor_shows_what_is_connected_now() {
    let mut editor = two();

    let followed = editor.follow(vec![on("eDP-1", 0, 0)]);

    assert!(followed.setup_changed);
    assert!(followed.kept.is_empty() && followed.dropped.is_empty());
    assert_eq!(editor.layout(), super::editor([on("eDP-1", 0, 0)]).layout());
    assert!(!editor.has_edits());
    assert!(editor.carried().is_empty());
}

#[test]
fn the_edits_of_a_monitor_that_went_come_back_with_it() {
    let mut editor = two();
    edit(&mut editor, "DP-1", turned);
    editor.follow(vec![on("eDP-1", 0, 0)]);

    let followed = editor.follow(vec![on("eDP-1", 0, 0), on("DP-1", 1920, 0)]);

    assert_eq!(names(&followed.came), ["DP-1"]);
    assert_eq!(names(&followed.restored), ["DP-1"]);
    assert_eq!(
        config_of(&editor, "DP-1").settings().unwrap().rotation,
        Rotation::Left
    );
    assert_eq!(editor.carried(), [&ConnectorName::new("DP-1")]);

    // Read anew, as after an apply: nothing is set aside any more.
    editor.load(vec![on("eDP-1", 0, 0)]);
    let followed = editor.follow(vec![on("eDP-1", 0, 0), on("DP-1", 1920, 0)]);
    assert!(followed.restored.is_empty());
    assert!(!editor.has_edits());
}

#[test]
fn edits_of_an_output_that_offers_other_modes_now_are_set_aside() {
    let mut editor = two();
    edit(&mut editor, "DP-1", turned);
    let mut other = on("DP-1", 1920, 0);
    other.modes = vec![Mode {
        width: 1280,
        height: 720,
        refresh: None,
        interlaced: false,
    }];

    let followed = editor.follow(vec![on("eDP-1", 0, 0), other.clone()]);

    assert_eq!(names(&followed.changed), ["DP-1"]);
    assert_eq!(
        followed.dropped,
        [(ConnectorName::new("DP-1"), Dropped::Changed)]
    );
    assert_eq!(config_of(&editor, "DP-1"), &other.config);
    assert!(!editor.has_edits());
    assert_eq!(editor.aside().count(), 1);
}

#[test]
fn edits_that_would_leave_no_output_on_are_dropped() {
    let mut editor = two();
    edit(&mut editor, "eDP-1", |config| {
        *config = OutputConfig::Disabled
    });

    let followed = editor.follow(vec![on("eDP-1", 0, 0)]);

    assert!(followed.kept.is_empty());
    assert_eq!(
        followed.dropped,
        [(ConnectorName::new("eDP-1"), Dropped::NothingOn)]
    );
    assert!(config_of(&editor, "eDP-1").is_enabled());
    assert!(editor.carried().is_empty());
}

#[test]
fn kept_edits_off_the_origin_are_moved_back_to_it() {
    let mut editor = two();
    edit(&mut editor, "eDP-1", turned);
    // The panel was right of the monitor that goes.
    edit(&mut editor, "eDP-1", |config| {
        if let OutputConfig::Enabled(settings) = config {
            settings.position = Position { x: 1920, y: 0 };
        }
    });

    editor.follow(vec![on("eDP-1", 0, 0)]);

    assert_eq!(positions(&editor), [(0, 0)]);
}

#[test]
fn a_change_of_settings_alone_keeps_the_edits_unmarked_and_takes_the_rest() {
    let mut editor = two();
    edit(&mut editor, "eDP-1", turned);
    // Something else moved the monitor on the screen.
    let now = vec![on("eDP-1", 0, 0), on("DP-1", 1920, 500)];

    let followed = editor.follow(now);

    assert!(!followed.setup_changed);
    assert_eq!(
        config_of(&editor, "eDP-1").settings().unwrap().rotation,
        Rotation::Left
    );
    assert_eq!(
        config_of(&editor, "DP-1").settings().unwrap().position,
        Position { x: 1920, y: 500 }
    );
    assert!(editor.carried().is_empty());
}

#[test]
fn the_selected_output_stays_selected_where_it_is_still_connected() {
    let mut editor = editor([on("eDP-1", 0, 0), on("DP-1", 1920, 0), on("DP-2", 3840, 0)]);
    editor.edit(Edit::Select(2));

    editor.follow(vec![on("eDP-1", 0, 0), on("DP-2", 1920, 0)]);

    assert!(
        editor
            .scene(CANVAS)
            .boxes
            .iter()
            .filter(|b| b.selected)
            .count()
            == 1
    );
    assert_eq!(
        editor.monitors()[editor.selected].connector.as_str(),
        "DP-2"
    );
}

/// The same monitor on another connector: its edits are its own, wherever it is plugged in.
#[test]
fn edits_set_aside_come_back_with_the_monitor_on_another_connector() {
    let mut editor = two();
    edit(&mut editor, "DP-1", turned);
    editor.follow(vec![on("eDP-1", 0, 0)]);
    let mut moved = on("DP-3", 1920, 0);
    moved.monitor = on("DP-1", 0, 0).monitor;

    let followed = editor.follow(vec![on("eDP-1", 0, 0), moved]);

    assert_eq!(names(&followed.restored), ["DP-3"]);
    assert_eq!(
        config_of(&editor, "DP-3").settings().unwrap().rotation,
        Rotation::Left
    );
    assert_eq!(editor.carried(), [&ConnectorName::new("DP-3")]);
    assert_eq!(editor.aside().count(), 0);
}

/// A monitor that comes back first without its modes and complete a moment later: the
/// edits wait, are said to, and come back once it is complete.
#[test]
fn edits_set_aside_wait_for_the_monitor_to_offer_what_it_did() {
    let mode = Mode {
        width: 1920,
        height: 1080,
        refresh: None,
        interlaced: false,
    };
    let complete = |mut m: Monitor| {
        m.modes = vec![mode];
        m.preferred_mode = Some(mode);
        m
    };
    let mut editor = editor([complete(on("eDP-1", 0, 0)), complete(on("DP-1", 1920, 0))]);
    edit(&mut editor, "DP-1", turned);
    editor.follow(vec![complete(on("eDP-1", 0, 0))]);

    let followed = editor.follow(vec![complete(on("eDP-1", 0, 0)), on("DP-1", 1920, 0)]);

    assert!(followed.restored.is_empty());
    assert_eq!(names(&followed.waiting), ["DP-1"]);
    assert!(followed.is_news());
    assert!(!editor.has_edits());
    assert_eq!(editor.aside().count(), 1);

    let followed = editor.follow(vec![
        complete(on("eDP-1", 0, 0)),
        complete(on("DP-1", 1920, 0)),
    ]);

    assert_eq!(names(&followed.restored), ["DP-1"]);
    assert!(followed.waiting.is_empty());
    assert_eq!(
        config_of(&editor, "DP-1").settings().unwrap().rotation,
        Rotation::Left
    );
}

/// Read anew, as after a layout was applied: edits set aside stay set aside, and come back
/// with the monitor.
#[test]
fn a_new_reading_keeps_the_edits_set_aside() {
    let mut editor = two();
    edit(&mut editor, "DP-1", turned);
    editor.follow(vec![on("eDP-1", 0, 0)]);

    let followed = editor.load(vec![on("eDP-1", 0, 0)]);
    assert!(!followed.is_news());
    assert_eq!(editor.aside().count(), 1);

    let followed = editor.follow(vec![on("eDP-1", 0, 0), on("DP-1", 1920, 0)]);
    assert_eq!(names(&followed.restored), ["DP-1"]);
}

/// Without edits nothing is moved: after an undock the panel stays where the display shows
/// it, off 0,0 and all, and no edit is claimed.
#[test]
fn without_edits_a_layout_off_the_origin_is_shown_as_it_is() {
    let mut editor = editor([on("DP-1", 0, 0), on("eDP-1", 1920, 0)]);

    let followed = editor.follow(vec![on("eDP-1", 1920, 0)]);

    assert_eq!(positions(&editor), [(1920, 0)]);
    assert!(!editor.has_edits());
    assert!(followed.kept.is_empty() && followed.restored.is_empty());

    let followed = editor.follow(vec![on("DP-1", 0, 0), on("eDP-1", 1920, 0)]);
    assert!(followed.kept.is_empty() && followed.restored.is_empty());
    assert!(!editor.has_edits());
}

/// `monitor` offering only 1280x720, as it may for a moment after a dock comes back.
fn smaller(mut monitor: Monitor) -> Monitor {
    monitor.modes = vec![Mode {
        width: 1280,
        height: 720,
        refresh: None,
        interlaced: false,
    }];
    monitor
}

fn rotation_of(editor: &Editor, connector: &str) -> Rotation {
    config_of(editor, connector).settings().unwrap().rotation
}

fn set_rotation(editor: &mut Editor, connector: &str, rotation: Rotation) {
    edit(editor, connector, |config| {
        if let OutputConfig::Enabled(settings) = config {
            settings.rotation = rotation;
        }
    });
}

/// A monitor edited, gone, back offering something else and edited again: both edits are
/// held, each comes back with what it was made under, and none is dropped.
#[test]
fn edits_made_while_older_ones_wait_drop_none_of_them() {
    let mut editor = two();
    set_rotation(&mut editor, "DP-1", Rotation::Left);
    editor.follow(vec![on("eDP-1", 0, 0)]);
    let other = vec![on("eDP-1", 0, 0), smaller(on("DP-1", 1920, 0))];
    editor.follow(other.clone());
    set_rotation(&mut editor, "DP-1", Rotation::Right);

    // Read again as it is: the new edit is kept, the older one still waits.
    let followed = editor.follow(other.clone());
    assert_eq!(names(&followed.kept), ["DP-1"]);
    assert_eq!(names(&followed.waiting), ["DP-1"]);
    assert!(followed.superseded.is_empty());
    assert_eq!(rotation_of(&editor, "DP-1"), Rotation::Right);
    assert_eq!(editor.aside().count(), 1);

    let followed = editor.follow(vec![on("eDP-1", 0, 0), on("DP-1", 1920, 0)]);
    assert_eq!(names(&followed.restored), ["DP-1"]);
    assert_eq!(rotation_of(&editor, "DP-1"), Rotation::Left);
    assert_eq!(editor.aside().count(), 1);
    assert!(followed.superseded.is_empty());

    let followed = editor.follow(other);
    assert_eq!(names(&followed.restored), ["DP-1"]);
    assert_eq!(rotation_of(&editor, "DP-1"), Rotation::Right);
}

/// Set aside, because bringing them back would leave no output on, then edited anew under
/// the same offer: the newer edits replace them, and that is reported.
#[test]
fn newer_edits_of_the_same_offer_replace_those_set_aside_and_that_is_reported() {
    let mut editor = two();
    edit(&mut editor, "DP-1", |config| {
        *config = OutputConfig::Disabled
    });
    editor.follow(vec![on("eDP-1", 0, 0)]);
    let mut panel_off = on("eDP-1", 0, 0);
    panel_off.config = OutputConfig::Disabled;
    let now = vec![panel_off, on("DP-1", 1920, 0)];
    let followed = editor.follow(now.clone());
    assert_eq!(names(&followed.waiting), ["DP-1"]);
    set_rotation(&mut editor, "DP-1", Rotation::Left);

    let followed = editor.follow(now);

    assert_eq!(names(&followed.superseded), ["DP-1"]);
    assert!(followed.is_news());
    assert_eq!(editor.aside().count(), 0);
    assert_eq!(rotation_of(&editor, "DP-1"), Rotation::Left);
}

/// The newer edits would leave no output on and are dropped: the older ones they would have
/// replaced stay set aside.
#[test]
fn older_edits_are_not_replaced_by_newer_ones_that_are_dropped() {
    let mut editor = two();
    let mut older = on("DP-1", 1920, 0);
    turned(&mut older.config);
    editor.aside.push(older.clone());
    edit(&mut editor, "DP-1", |config| {
        *config = OutputConfig::Disabled
    });
    let mut panel_off = on("eDP-1", 0, 0);
    panel_off.config = OutputConfig::Disabled;

    let followed = editor.follow(vec![panel_off, on("DP-1", 1920, 0)]);

    assert_eq!(
        followed.dropped,
        [(ConnectorName::new("DP-1"), Dropped::NothingOn)]
    );
    assert!(followed.superseded.is_empty());
    assert_eq!(names(&followed.waiting), ["DP-1"]);
    assert_eq!(editor.aside, [older]);
}
