//! The window when the monitors change while it is open (R-GUI-8).

use crabrandr_core::model::{Connection, Output};

use super::*;
use crate::{saving, trial::Control};

/// A window with a panel and a monitor right of it.
fn docked() -> App {
    let mut app = started();
    app.update(Message::Loaded(Ok(vec![
        monitor("eDP-1", 0),
        monitor("DP-1", 1920),
    ])));
    app
}

fn undocked() -> Vec<Monitor> {
    vec![monitor("eDP-1", 0)]
}

/// Turns the selected output, as the panel does.
fn turn(app: &mut App, which: usize) {
    app.update(Message::Setting(Edit::Select(which)));
    app.update(Message::Setting(Edit::Rotation(Rotation::Left)));
}

fn said(app: &App, part: &str) -> bool {
    app.notes().iter().any(|note| note.contains(part))
}

#[test]
fn a_change_is_read_again_and_said_without_a_dialog() {
    let mut app = docked();

    assert!(matches!(
        app.update(Message::Follow(follow::Event::Changed)),
        Effect::Reread(_)
    ));
    let effect = app.update(Message::Reread(app.rereads, Ok(undocked())));

    assert!(matches!(effect, Effect::Nothing), "{effect:?}");
    assert_eq!(app.editor().monitors(), undocked());
    assert!(
        said(&app, "The connected monitors changed (gone: DP-1)"),
        "{:?}",
        app.notes()
    );
    assert!(said(&app, "Save as new profile"), "{:?}", app.notes());
    assert!(app.dialog().is_none());
}

#[test]
fn a_change_of_settings_alone_says_nothing() {
    let mut app = docked();
    let mut now = vec![monitor("eDP-1", 0), monitor("DP-1", 1920)];
    now[1].config = OutputConfig::Disabled;

    app.update(Message::Reread(app.rereads, Ok(now.clone())));

    assert_eq!(app.editor().monitors(), now);
    assert!(
        app.notes().iter().all(|n| !n.contains("changed")),
        "{:?}",
        app.notes()
    );
}

#[test]
fn edits_are_kept_where_the_output_stays_and_set_aside_where_it_went_and_said() {
    let mut app = docked();
    turn(&mut app, 0);
    turn(&mut app, 1);

    app.update(Message::Reread(app.rereads, Ok(undocked())));

    let config = app.editor().monitors()[0].config;
    assert_eq!(config.settings().unwrap().rotation, Rotation::Left);
    assert!(
        said(&app, "Your edits of eDP-1 are kept, marked"),
        "{:?}",
        app.notes()
    );
    assert!(
        said(
            &app,
            "Your edits of DP-1 are set aside: it is no longer connected"
        ),
        "{:?}",
        app.notes()
    );
    // Whole lines, without runs of spaces from the source's line breaks.
    assert!(
        app.notes().iter().all(|n| !n.contains("  ")),
        "{:?}",
        app.notes()
    );
}

#[test]
fn edits_none_of_which_can_be_kept_are_said_so_and_come_back_with_the_monitor() {
    let mut app = docked();
    turn(&mut app, 1);

    app.update(Message::Reread(app.rereads, Ok(undocked())));

    assert!(
        said(
            &app,
            "Your edits of DP-1 are set aside: it is no longer connected"
        ),
        "{:?}",
        app.notes()
    );
    assert!(said(&app, "They come back if it is connected again"));

    app.update(Message::Reread(
        app.rereads,
        Ok(vec![monitor("eDP-1", 0), monitor("DP-1", 1920)]),
    ));
    let config = app.editor().monitors()[1].config;
    assert_eq!(config.settings().unwrap().rotation, Rotation::Left);
    assert!(said(
        &app,
        "Your edits of DP-1, set aside earlier, are back"
    ));
}

#[test]
fn an_apply_after_a_change_is_for_the_monitors_connected_now() {
    let mut app = docked();
    turn(&mut app, 0);
    app.update(Message::Reread(app.rereads, Ok(undocked())));

    match app.update(Message::Apply) {
        Effect::Start { seen, layout } => {
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0].monitor, undocked()[0].monitor);
            assert_eq!(
                layout.outputs.keys().collect::<Vec<_>>(),
                [&undocked()[0].monitor]
            );
        }
        other => panic!("{other:?}"),
    }
    // A new apply: what was said of the change is old.
    assert!(!said(&app, "changed"));
}

#[test]
fn a_change_during_a_trial_leaves_the_trial_and_its_layout_alone() {
    let mut app = docked();
    turn(&mut app, 1);
    let edited = app.editor().monitors().to_vec();
    let deadline = Instant::now() + Duration::from_secs(15);
    app.update(Message::Apply);
    app.update(Message::Trial(Update::Started {
        control: Control::ended(),
        deadline,
        timeout_secs: 15,
        warnings: Vec::new(),
    }));
    app.update(Message::Tick(Instant::now()));
    let line = app.trial_line();

    let effect = app.update(Message::Reread(app.rereads, Ok(undocked())));

    assert!(matches!(effect, Effect::Nothing), "{effect:?}");
    assert!(
        matches!(app.trial(), Trial::Running { deadline: d, asked: None, .. } if *d == deadline)
    );
    assert_eq!(app.trial_line(), line);
    assert_eq!(app.editor().monitors(), edited);
    assert!(
        said(&app, "during the trial (gone: DP-1)"),
        "{:?}",
        app.notes()
    );
    assert!(said(&app, "still shows the layout on trial"));
    assert!(
        !said(&app, "shows those connected now"),
        "{:?}",
        app.notes()
    );
    // Nothing is said of how it ends before that is reported.
    for word in ["taken back", "Taken back", "reverted", "kept", "Kept"] {
        assert!(!said(&app, word), "{word}: {:?}", app.notes());
    }
    assert!(app.dialog().is_none());
}

#[test]
fn after_a_trial_during_which_the_monitors_changed_they_are_read_again() {
    for ended in [
        Ended::Reverted(Vec::new()),
        Ended::TimedOut(Vec::new()),
        Ended::Confirmed,
    ] {
        let mut app = docked();
        app.update(Message::Apply);
        app.update(Message::Trial(Update::Started {
            control: Control::ended(),
            deadline: Instant::now() + Duration::from_secs(15),
            timeout_secs: 15,
            warnings: Vec::new(),
        }));
        app.update(Message::Reread(app.rereads, Ok(undocked())));

        let effect = app.update(Message::Trial(Update::Ended(ended.clone())));

        assert!(matches!(effect, Effect::Reread(_)), "{ended:?}: {effect:?}");
        // Without a change, a layout taken back leaves the edits as they are.
        let mut app = docked();
        app.update(Message::Apply);
        app.update(Message::Trial(Update::Started {
            control: Control::ended(),
            deadline: Instant::now() + Duration::from_secs(15),
            timeout_secs: 15,
            warnings: Vec::new(),
        }));
        let effect = app.update(Message::Trial(Update::Ended(Ended::Reverted(Vec::new()))));
        assert!(matches!(effect, Effect::Nothing), "{effect:?}");
    }
}

#[test]
fn a_trial_refused_for_a_changed_setup_keeps_the_edits_that_fit() {
    let mut app = docked();
    turn(&mut app, 0);
    app.update(Message::Apply);

    app.update(Message::Trial(Update::SetupChanged(undocked())));

    assert_eq!(app.dialog().unwrap().title, "Not applied");
    let config = app.editor().monitors()[0].config;
    assert_eq!(config.settings().unwrap().rotation, Rotation::Left);
    assert!(
        said(&app, "Your edits of eDP-1 are kept"),
        "{:?}",
        app.notes()
    );
}

#[test]
fn events_that_cannot_be_had_are_said_until_they_come() {
    let mut app = docked();
    app.update(Message::Follow(follow::Event::Failed(
        "no display".to_owned(),
    )));
    assert!(
        said(&app, "not followed now (no display)"),
        "{:?}",
        app.notes()
    );
    app.update(Message::Follow(follow::Event::Following));
    assert!(!said(&app, "not followed"));
}

#[test]
fn save_as_new_profile_asks_for_a_name_and_saves_what_the_engine_is_asked() {
    let mut app = docked();
    app.update(Message::Save(saving::Message::Open));
    assert!(app.saving().is_open());
    app.update(Message::Save(saving::Message::Name("home".to_owned())));

    match app.update(Message::Save(saving::Message::Accept)) {
        Effect::Save(request) => assert_eq!(
            request,
            saving::Request {
                name: "home".to_owned(),
                replace: None
            }
        ),
        other => panic!("{other:?}"),
    }
    // The setup has a profile: nothing is replaced until that is agreed to.
    app.update(Message::Saved(Ok(saving::Outcome::Asks("desk".to_owned()))));
    assert!(matches!(
        app.update(Message::Save(saving::Message::Accept)),
        Effect::Save(saving::Request { replace: None, .. })
    ));
    app.update(Message::Saved(Ok(saving::Outcome::Asks("desk".to_owned()))));
    // The monitors change: the question is asked again for the new setup.
    app.update(Message::Save(saving::Message::Replace(true)));
    app.update(Message::Reread(app.rereads, Ok(undocked())));
    assert_eq!(app.saving().asks(), None);
}

#[test]
fn nothing_is_saved_beside_a_trial() {
    let mut app = docked();
    app.update(Message::Save(saving::Message::Open));
    app.update(Message::Save(saving::Message::Name("home".to_owned())));
    app.update(Message::Apply);
    assert!(matches!(
        app.update(Message::Save(saving::Message::Accept)),
        Effect::Nothing
    ));
}

#[tokio::test]
async fn the_window_follows_the_display_it_shows() {
    let h = harness();
    let display = h.display.clone();
    let program = application(Ok(Arc::new(h.session)));
    let (app, _) = program.boot();
    let mut streams: Vec<_> = subscription::into_recipes(Program::subscription(&program, &app))
        .into_iter()
        .map(|recipe| recipe.stream(boxed_stream(iced::futures::stream::pending())))
        .collect();
    let mut all = iced::futures::stream::select_all(streams.drain(..));
    let mut next = async || {
        loop {
            let message = tokio::time::timeout(Duration::from_secs(10), all.next())
                .await
                .expect("nothing within the hang guard")
                .expect("the subscription ended");
            // What is said of the daemon comes in between, on its own.
            if !matches!(message, Message::Probed(_)) {
                return message;
            }
        }
    };
    assert!(matches!(
        next().await,
        Message::Follow(follow::Event::Following)
    ));
    // Whatever changed before the subscription.
    assert!(matches!(
        next().await,
        Message::Follow(follow::Event::Changed)
    ));

    display.connect(Output {
        connector: ConnectorName::new("HDMI-1"),
        connection: Connection::Connected,
        modes: Vec::new(),
        preferred_mode: None,
        current: OutputConfig::Disabled,
        edid: None,
    });

    assert!(matches!(
        next().await,
        Message::Follow(follow::Event::Changed)
    ));
}

#[test]
fn the_button_beside_apply_opens_the_question() {
    let mut app = docked();
    click_text(&mut app, "Save as new profile…");
    assert!(app.saving().is_open());
}

/// `m` at `x`: the same monitor elsewhere.
fn at(mut m: Monitor, x: i32) -> Monitor {
    if let OutputConfig::Enabled(settings) = &mut m.config {
        settings.position.x = x;
    }
    m
}

fn primary(mut m: Monitor) -> Monitor {
    if let OutputConfig::Enabled(settings) = &mut m.config {
        settings.primary = true;
    }
    m
}

/// The owner's case (#219): docked with the monitor left and primary, undocked, the
/// daemon's layout applied, docked again, all without an edit: the editor shows each time
/// what is on screen and never claims edits.
#[test]
fn without_edits_every_change_shows_what_is_on_screen_and_claims_no_edit() {
    let mut app = started();
    let panel = monitor("eDP-1", 1920);
    let dock = primary(monitor("DP-1", 0));
    app.update(Message::Loaded(Ok(vec![panel.clone(), dock.clone()])));

    // The monitor is gone; the panel is still where it was.
    app.update(Message::Reread(app.rereads, Ok(vec![panel.clone()])));
    assert_eq!(app.editor().monitors(), std::slice::from_ref(&panel));
    assert!(!app.editor().has_edits());
    // The daemon applies the profile of the panel alone.
    let alone = primary(at(panel.clone(), 0));
    app.update(Message::Reread(app.rereads, Ok(vec![alone.clone()])));
    assert_eq!(app.editor().monitors(), std::slice::from_ref(&alone));
    assert!(!app.editor().has_edits());
    // Docked again, the daemon's docked layout is shown.
    let docked = vec![panel.clone(), dock.clone()];
    app.update(Message::Reread(app.rereads, Ok(vec![alone, dock])));
    app.update(Message::Reread(app.rereads, Ok(docked.clone())));

    assert_eq!(app.editor().monitors(), docked);
    assert!(!app.editor().has_edits());
    assert!(app.editor().carried().is_empty());
    assert!(!said(&app, "Your edits"), "{:?}", app.notes());
}

/// Undocked, a layout applied and kept for the panel alone, docked again: the edits of the
/// monitor set aside when it went come back, as promised.
#[test]
fn edits_set_aside_survive_a_layout_kept_meanwhile() {
    let mut app = docked();
    turn(&mut app, 1);
    app.update(Message::Reread(app.rereads, Ok(undocked())));
    app.update(Message::Apply);
    app.update(Message::Trial(Update::Started {
        control: Control::ended(),
        deadline: Instant::now() + Duration::from_secs(15),
        timeout_secs: 15,
        warnings: Vec::new(),
    }));
    let effect = app.update(Message::Trial(Update::Ended(Ended::Confirmed)));
    assert!(matches!(effect, Effect::Reread(_)), "{effect:?}");
    app.update(Message::Reread(app.rereads, Ok(undocked())));
    assert_eq!(app.editor().aside().count(), 1);

    app.update(Message::Reread(
        app.rereads,
        Ok(vec![monitor("eDP-1", 0), monitor("DP-1", 1920)]),
    ));

    let config = app.editor().monitors()[1].config;
    assert_eq!(config.settings().unwrap().rotation, Rotation::Left);
    assert!(
        said(&app, "Your edits of DP-1, set aside earlier, are back"),
        "{:?}",
        app.notes()
    );
}

/// The monitor switched off in the editor, then the panel switched off by another program:
/// the edit would leave no output on, so it is dropped, and that is said although the
/// setup did not change.
#[test]
fn an_edit_dropped_on_a_change_of_settings_alone_is_said() {
    let mut app = docked();
    app.update(Message::Setting(Edit::Select(1)));
    app.update(Message::Setting(Edit::Enabled(false)));
    let mut now = vec![monitor("eDP-1", 0), monitor("DP-1", 1920)];
    now[0].config = OutputConfig::Disabled;

    app.update(Message::Reread(app.rereads, Ok(now.clone())));

    assert_eq!(app.editor().monitors(), now);
    assert!(
        said(
            &app,
            "Your edits of DP-1 are dropped: kept, they would leave no output on"
        ),
        "{:?}",
        app.notes()
    );
}

fn on_trial(app: &mut App) {
    app.update(Message::Apply);
    app.update(Message::Trial(Update::Started {
        control: Control::ended(),
        deadline: Instant::now() + Duration::from_secs(15),
        timeout_secs: 15,
        warnings: Vec::new(),
    }));
}

/// A monitor that goes and comes back during a trial: nothing is said of it once it is
/// back, nor after the trial.
#[test]
fn what_is_said_during_a_trial_follows_the_monitors_and_ends_with_it() {
    let mut app = docked();
    on_trial(&mut app);
    app.update(Message::Reread(app.rereads, Ok(undocked())));
    assert!(said(&app, "during the trial"), "{:?}", app.notes());

    app.update(Message::Reread(
        app.rereads,
        Ok(vec![monitor("eDP-1", 0), monitor("DP-1", 1920)]),
    ));
    assert!(!said(&app, "during the trial"), "{:?}", app.notes());
    assert!(!said(&app, "gone"), "{:?}", app.notes());

    app.update(Message::Reread(app.rereads, Ok(undocked())));
    let effect = app.update(Message::Trial(Update::Ended(Ended::Reverted(Vec::new()))));
    assert!(!said(&app, "during the trial"), "{:?}", app.notes());
    assert!(matches!(effect, Effect::Reread(_)), "{effect:?}");
}

/// Kept while the monitors changed: the trial's notice goes with it, and what changed is
/// said once the monitors are read anew.
#[test]
fn a_trial_kept_while_the_monitors_changed_says_the_change_after_it() {
    let mut app = docked();
    on_trial(&mut app);
    app.update(Message::Reread(app.rereads, Ok(undocked())));

    app.update(Message::Trial(Update::Ended(Ended::Confirmed)));
    assert!(!said(&app, "during the trial"), "{:?}", app.notes());
    app.update(Message::Reread(app.rereads, Ok(undocked())));

    assert!(
        said(&app, "The connected monitors changed (gone: DP-1)"),
        "{:?}",
        app.notes()
    );
    assert!(!app.editor().has_edits());
}

#[test]
fn a_reading_before_the_first_is_the_first_and_says_no_change() {
    let mut app = started();
    let docked = vec![monitor("eDP-1", 0), monitor("DP-1", 1920)];

    app.update(Message::Reread(app.rereads, Ok(docked.clone())));
    // The first reading, late.
    app.update(Message::Loaded(Ok(docked.clone())));

    assert_eq!(app.editor().monitors(), docked);
    assert!(!said(&app, "changed"), "{:?}", app.notes());
}

#[test]
fn only_the_last_reading_asked_for_counts() {
    let mut app = docked();
    let Effect::Reread(first) = app.update(Message::Follow(follow::Event::Changed)) else {
        panic!("not read again");
    };
    let Effect::Reread(second) = app.update(Message::Follow(follow::Event::Changed)) else {
        panic!("not read again");
    };
    app.update(Message::Reread(second, Ok(undocked())));

    // The older reading arrives last.
    app.update(Message::Reread(
        first,
        Ok(vec![monitor("eDP-1", 0), monitor("DP-1", 1920)]),
    ));

    assert_eq!(app.editor().monitors(), undocked());
}

#[test]
fn closing_waits_for_a_save_under_way() {
    let mut app = docked();
    app.update(Message::Save(saving::Message::Open));
    app.update(Message::Save(saving::Message::Name("home".to_owned())));
    assert!(matches!(
        app.update(Message::Save(saving::Message::Accept)),
        Effect::Save(_)
    ));

    assert!(matches!(
        app.update(Message::CloseRequested),
        Effect::Nothing
    ));
    let effect = app.update(Message::Saved(Ok(saving::Outcome::Saved(vec![
        "Saved.".to_owned(),
    ]))));

    assert!(matches!(effect, Effect::Exit), "{effect:?}");
}

/// DP-1 as it comes back with fewer modes than before.
fn fewer_modes() -> Vec<Monitor> {
    let mut dp = monitor("DP-1", 1920);
    dp.modes[0].height = 1200;
    vec![monitor("eDP-1", 0), dp]
}

/// Edited, gone, back offering something else: the window says the edits stay set aside,
/// and says which are the older ones once the output is edited again.
#[test]
fn edits_that_do_not_fit_the_monitor_are_said_to_stay_set_aside() {
    let mut app = docked();
    turn(&mut app, 1);
    app.update(Message::Reread(app.rereads, Ok(undocked())));

    app.update(Message::Reread(app.rereads, Ok(fewer_modes())));
    assert!(
        said(
            &app,
            "Your edits of DP-1 stay set aside: they do not fit the monitor"
        ),
        "{:?}",
        app.notes()
    );

    app.update(Message::Setting(Edit::Select(1)));
    app.update(Message::Setting(Edit::Rotation(Rotation::Inverted)));
    app.update(Message::Reread(app.rereads, Ok(fewer_modes())));
    assert!(
        said(&app, "Your earlier edits of DP-1 stay set aside"),
        "{:?}",
        app.notes()
    );
    assert!(!said(&app, "Your edits of DP-1 stay"), "{:?}", app.notes());
    assert_eq!(app.editor().aside().count(), 1);
}

#[test]
fn edits_replaced_by_newer_ones_are_said_to_be_dropped() {
    let lines = change_notice(&Followed {
        superseded: vec![ConnectorName::new("DP-1")],
        ..Followed::default()
    });
    assert_eq!(
        lines,
        [
            "Your earlier edits of DP-1, set aside, are dropped: those you made since take \
             their place."
        ]
    );
}

/// The reading asked for at the start arrives after a later one: it is older and changes
/// nothing, not even by failing.
#[test]
fn the_first_reading_asked_for_does_not_replace_a_newer_one() {
    let mut app = started();
    app.update(Message::Follow(follow::Event::Changed));
    app.update(Message::Reread(app.rereads, Ok(undocked())));

    app.update(Message::Loaded(Ok(vec![
        monitor("eDP-1", 0),
        monitor("DP-1", 1920),
    ])));
    assert_eq!(app.editor().monitors(), undocked());
    app.update(Message::Loaded(Err("too late".to_owned())));
    assert!(!said(&app, "too late"), "{:?}", app.notes());
}

/// While a later reading is still on its way, the first one is the only one there is.
#[test]
fn the_first_reading_counts_while_a_later_one_is_on_its_way() {
    let mut app = started();
    app.update(Message::Follow(follow::Event::Changed));

    app.update(Message::Loaded(Ok(undocked())));
    assert_eq!(app.editor().monitors(), undocked());

    app.update(Message::Reread(app.rereads, Err("gone".to_owned())));
    assert_eq!(app.editor().monitors(), undocked());
}

fn keep(app: &mut App) -> u64 {
    on_trial(app);
    match app.update(Message::Trial(Update::Ended(Ended::Confirmed))) {
        Effect::Reread(number) => number,
        other => panic!("{other:?}"),
    }
}

/// After Keep the monitors are read back; a change reported meanwhile asks again, and the
/// older answer, arriving late, replaces nothing.
#[test]
fn a_reading_after_keep_that_arrives_late_does_not_replace_a_newer_one() {
    let mut app = docked();
    let back = keep(&mut app);
    let Effect::Reread(change) = app.update(Message::Follow(follow::Event::Changed)) else {
        panic!("not read again");
    };
    app.update(Message::Reread(change, Ok(undocked())));

    app.update(Message::Reread(
        back,
        Ok(vec![monitor("eDP-1", 0), monitor("DP-1", 1920)]),
    ));

    assert_eq!(app.editor().monitors(), undocked());
}

/// What was kept is no edit, even when the monitor it was made for is gone by the time the
/// screen is read back.
#[test]
fn a_kept_layout_is_no_edit_when_the_screen_is_read_back() {
    let mut app = docked();
    turn(&mut app, 1);
    let number = keep(&mut app);

    app.update(Message::Reread(number, Ok(undocked())));

    assert_eq!(app.editor().aside().count(), 0);
    assert!(!said(&app, "Your edits"), "{:?}", app.notes());
}

/// An edit made after Keep and before the screen is read back is not dropped by that.
#[test]
fn an_edit_made_before_the_screen_is_read_back_after_keep_is_kept() {
    let mut app = docked();
    let number = keep(&mut app);
    turn(&mut app, 1);

    app.update(Message::Reread(
        number,
        Ok(vec![monitor("eDP-1", 0), monitor("DP-1", 1920)]),
    ));

    let config = app.editor().monitors()[1].config;
    assert_eq!(config.settings().unwrap().rotation, Rotation::Left);
    assert!(app.editor().has_edits());
}

#[tokio::test]
async fn the_window_says_so_when_a_daemon_starts_while_it_is_open() {
    let h = harness();
    let socket = h.session.socket.clone().unwrap();
    let program = application(Ok(Arc::new(h.session)));
    let (mut app, _) = program.boot();
    let mut all = iced::futures::stream::select_all(
        subscription::into_recipes(Program::subscription(&program, &app))
            .into_iter()
            .map(|recipe| recipe.stream(boxed_stream(iced::futures::stream::pending()))),
    );
    let mut probed = async || loop {
        let message = tokio::time::timeout(Duration::from_secs(10), all.next())
            .await
            .expect("nothing within the hang guard")
            .expect("the subscription ended");
        if matches!(message, Message::Probed(_)) {
            return message;
        }
    };
    for (daemon, said) in [(false, "No daemon"), (true, "Daemon running")] {
        if daemon {
            fake_daemon(&socket, None);
        }
        let _ = program.update(&mut app, probed().await);
        assert!(Shown::of(&app, WINDOW).has(said), "{said}");
    }
}
