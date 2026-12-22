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
        Effect::Reread
    ));
    let effect = app.update(Message::Reread(Ok(undocked())));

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

    app.update(Message::Reread(Ok(now.clone())));

    assert_eq!(app.editor().monitors(), now);
    assert!(
        app.notes().iter().all(|n| !n.contains("changed")),
        "{:?}",
        app.notes()
    );
}

#[test]
fn edits_are_kept_where_the_output_stays_and_dropped_where_it_went_and_said() {
    let mut app = docked();
    turn(&mut app, 0);
    turn(&mut app, 1);

    app.update(Message::Reread(Ok(undocked())));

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
            "Your edits of DP-1 are dropped: it is no longer connected"
        ),
        "{:?}",
        app.notes()
    );
    assert!(!said(&app, "None of your edits"));
}

#[test]
fn edits_none_of_which_can_be_kept_are_said_so_and_come_back_with_the_monitor() {
    let mut app = docked();
    turn(&mut app, 1);

    app.update(Message::Reread(Ok(undocked())));

    assert!(
        said(&app, "None of your edits could be kept."),
        "{:?}",
        app.notes()
    );
    assert!(said(&app, "They come back if it is connected again"));

    app.update(Message::Reread(Ok(vec![
        monitor("eDP-1", 0),
        monitor("DP-1", 1920),
    ])));
    let config = app.editor().monitors()[1].config;
    assert_eq!(config.settings().unwrap().rotation, Rotation::Left);
    assert!(said(
        &app,
        "Your edits of DP-1, set aside when it went, are back"
    ));
}

#[test]
fn an_apply_after_a_change_is_for_the_monitors_connected_now() {
    let mut app = docked();
    turn(&mut app, 0);
    app.update(Message::Reread(Ok(undocked())));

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

    let effect = app.update(Message::Reread(Ok(undocked())));

    assert!(matches!(effect, Effect::Nothing), "{effect:?}");
    assert!(
        matches!(app.trial(), Trial::Running { deadline: d, asked: None, .. } if *d == deadline)
    );
    assert_eq!(app.trial_line(), line);
    assert_eq!(app.editor().monitors(), edited);
    assert!(said(&app, "gone: DP-1"), "{:?}", app.notes());
    assert!(said(&app, "The trial goes on"));
    // Nothing is said of how it ends before that is reported.
    for word in ["taken back", "Taken back", "reverted", "kept", "Kept"] {
        assert!(!said(&app, word), "{word}: {:?}", app.notes());
    }
    assert!(app.dialog().is_none());
}

#[test]
fn after_a_trial_during_which_the_monitors_changed_they_are_read_again() {
    for (ended, expected) in [
        (Ended::Reverted(Vec::new()), "reread"),
        (Ended::TimedOut(Vec::new()), "reread"),
        (Ended::Confirmed, "reload"),
    ] {
        let mut app = docked();
        app.update(Message::Apply);
        app.update(Message::Trial(Update::Started {
            control: Control::ended(),
            deadline: Instant::now() + Duration::from_secs(15),
            timeout_secs: 15,
            warnings: Vec::new(),
        }));
        app.update(Message::Reread(Ok(undocked())));

        let effect = app.update(Message::Trial(Update::Ended(ended.clone())));

        match expected {
            "reread" => assert!(matches!(effect, Effect::Reread), "{ended:?}: {effect:?}"),
            _ => assert!(matches!(effect, Effect::Reload), "{ended:?}: {effect:?}"),
        }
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
    app.update(Message::Reread(Ok(undocked())));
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
        tokio::time::timeout(Duration::from_secs(10), all.next())
            .await
            .expect("nothing within the hang guard")
            .expect("the subscription ended")
    };
    assert!(matches!(
        next().await,
        Message::Follow(follow::Event::Following)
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
    // The controls under the panel; the button comes after Export.
    click(&mut app, &[4, 4]);
    assert!(app.saving().is_open());
}
