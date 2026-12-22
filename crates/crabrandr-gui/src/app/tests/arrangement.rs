//! What the window shows and where, in the sizes it is used at (R-GUI-1 to R-GUI-8).

use crabrandr_core::store::ProfileStore;

use iced_core::renderer::{Headless, Style};

use super::*;
use crate::{repaint::tests::Surface, saving, trial::NO_DAEMON_NOTE};

/// 1024x768 and 640x480 pixels, each drawn at scale 1, 1.5 and 2: the logical sizes.
fn sizes() -> Vec<iced::Size> {
    let mut sizes = Vec::new();
    for (width, height) in [(1024.0, 768.0), (640.0, 480.0)] {
        for scale in [1.0, 1.5, 2.0] {
            sizes.push(iced::Size::new(width / scale, height / scale));
        }
    }
    sizes
}

/// Three outputs, of which one is off and two are apart.
fn three() -> App {
    let mut app = started();
    let mut off = monitor("HDMI-1", 0);
    off.monitor = MonitorId::Edid(EdidHash::from_hex(&"a".repeat(64)).unwrap());
    off.config = OutputConfig::Disabled;
    app.update(Message::Loaded(Ok(vec![
        monitor("eDP-1", 0),
        monitor("DP-1", 2500),
        off,
    ])));
    app
}

fn begin(app: &mut App) {
    app.update(Message::Apply);
    app.update(Message::Trial(Update::Started {
        control: Control::ended(),
        deadline: Instant::now() + Duration::from_secs(15),
        timeout_secs: 15,
        warnings: vec!["a hook failed".to_owned(), NO_DAEMON_NOTE.to_owned()],
    }));
}

/// A line of text, all of it in view.
#[track_caller]
fn in_view(shown: &Shown, text: &str, size: iced::Size) {
    let at = shown.text(text);
    assert!(
        at.width > 10.0 && at.height > 15.0,
        "{text:?}: {at:?} in {size:?}"
    );
}

#[test]
fn every_action_and_setting_is_in_the_window_at_every_size() {
    let app = three();
    for size in sizes() {
        let shown = Shown::of(&app, size);
        for wanted in [
            // The outputs, the one that is off too, and what is done with them.
            "eDP-1",
            "DP-1",
            "HDMI-1 (off)",
            "Drag an output to move it. Hold Shift to place it without snapping.",
            "Enabled",
            "Resolution",
            "Rate",
            "Rotation",
            "Reflection",
            "Scale",
            "Primary output",
            "Apply",
            "Profiles…",
            "Import script…",
            "Export script…",
            "Save as new profile…",
            "Looking for the daemon…",
            "Undo",
            "Redo",
            "Reset",
        ] {
            assert!(shown.has(wanted), "{wanted:?} in {size:?}");
        }
        for always in ["Apply", "Reset", "Save as new profile…", "Profiles…"] {
            in_view(&shown, always, size);
        }
    }
}

#[test]
fn keep_and_take_back_stay_in_view_whatever_is_said() {
    let mut app = three();
    begin(&mut app);
    app.outcome
        .extend((0..30).map(|i| warning(format!("warning {i}"))));
    app.update(Message::Save(saving::Message::Open));
    for listing in [false, true] {
        app.listing = listing;
        for size in sizes() {
            let shown = Shown::of(&app, size);
            in_view(&shown, "Keep", size);
            in_view(&shown, "Take back (Esc)", size);
            let countdown = app.trial_line();
            in_view(&shown, &countdown, size);
            // They take the place of what cannot be used now.
            assert!(!shown.has("Apply") || listing);
            assert!(!shown.has("Import script…"));
        }
    }
}

#[test]
fn a_trial_is_kept_and_taken_back_with_its_buttons() {
    for (label, wanted) in [("Keep", Ask::Keep), ("Take back (Esc)", Ask::TakeBack)] {
        let mut app = three();
        begin(&mut app);
        click_text(&mut app, label);
        let Trial::Running { asked, .. } = app.trial() else {
            panic!("no trial");
        };
        assert_eq!(*asked, Some(wanted));
    }
}

/// However much there is to say, the canvas keeps its room and the messages theirs.
#[test]
fn many_messages_scroll_and_leave_the_canvas_its_room() {
    let mut app = three();
    let quiet = Shown::of(&app, WINDOW).part(CANVAS);
    assert!(quiet.width > 700.0 && quiet.height > 500.0, "{quiet:?}");
    app.outcome = (0..30).map(|i| warning(format!("warning {i}"))).collect();
    app.update(Message::Save(saving::Message::Open));

    for size in [WINDOW, iced::Size::new(640.0, 480.0)] {
        let shown = Shown::of(&app, size);
        let (canvas, messages) = (shown.part(CANVAS), shown.part(MESSAGES));
        assert!(canvas.height >= 80.0, "{canvas:?} in {size:?}");
        assert!(messages.y >= canvas.y + canvas.height, "{messages:?}");
        assert!(messages.height <= notices_room(size.height), "{messages:?}");
        assert!(messages.y + messages.height <= shown.part(BOTTOM).y);
        assert!(shown.text("warning 0").height > 15.0);
        assert_eq!(shown.text("warning 29").height, 0.0);
    }
}

/// A large window gives the messages more room, up to a quarter of its height, and the
/// question to answer before keeping is near the top (#234).
#[test]
fn a_large_window_shows_more_messages_and_the_question_first() {
    let mut app = three();
    begin(&mut app);
    app.outcome = (0..30).map(|i| warning(format!("warning {i}"))).collect();
    app.keeping = Some(profiles::Entry::Layout("wall".to_owned()));
    app.profiles.listed(Ok(profiles::Listing {
        on_keep: Some("keeping it replaces the profile `desk`".to_owned()),
        ..profiles::Listing::default()
    }));

    let large = Shown::of(&app, iced::Size::new(1024.0, 1000.0));
    assert!(large.part(MESSAGES).height > 2.0 * NOTICES);
    let small = Shown::of(&app, iced::Size::new(640.0, 400.0));
    let question = "Before you choose: keeping it replaces the profile `desk`.";
    for shown in [&large, &small] {
        assert!(shown.text(question).height > 15.0, "{:?}", shown.texts());
    }
}

/// Each thing the window says without a dialog, whatever it comes from.
#[test]
fn every_message_is_shown_with_how_serious_it_is() {
    let mut app = three();
    begin(&mut app);
    app.connection = Connection::Failed("no socket".to_owned());
    app.unread = Some("no RandR".to_owned());
    app.unfollowed = Some("no events".to_owned());
    app.trial_notice = vec!["changed in the trial".to_owned()];
    app.notice = vec!["changed".to_owned()];
    app.keeping = Some(profiles::Entry::Layout("wall".to_owned()));
    app.profiles.listed(Ok(profiles::Listing {
        on_keep: Some("keeping it replaces the profile `desk`".to_owned()),
        ..profiles::Listing::default()
    }));

    let messages = app.messages();
    let unfollowed = "Changes of the monitors are not followed now (no events); tried again \
                      every 5 s.";
    for (tone, wanted) in [
        (Tone::Error, "no socket"),
        (Tone::Error, "no RandR"),
        (Tone::Warning, unfollowed),
        (Tone::Warning, "changed in the trial"),
        (Tone::Info, "changed"),
        (
            Tone::Warning,
            "Before you choose: keeping it replaces the profile `desk`.",
        ),
        (Tone::Warning, "a hook failed"),
        (Tone::Info, NO_DAEMON_NOTE),
        (
            Tone::Warning,
            "Gap: eDP-1 and DP-1 are 580 pixels apart across",
        ),
    ] {
        assert!(
            messages.contains(&(tone, wanted.to_owned())),
            "{wanted:?} in {messages:?}"
        );
    }
    for size in sizes() {
        let shown = Shown::of(&app, size);
        for (_, message) in &messages {
            assert!(shown.has(message), "{message:?} in {size:?}");
        }
    }
}

#[test]
fn what_came_of_a_save_is_among_the_messages() {
    let mut app = three();
    app.update(Message::Save(saving::Message::Open));
    app.update(Message::Save(saving::Message::Name("work".to_owned())));
    assert!(matches!(
        app.update(Message::Save(saving::Message::Accept)),
        Effect::Save(_)
    ));
    app.update(Message::Saved(Err("the disk is full".to_owned())));
    let full = (Tone::Error, "the disk is full".to_owned());
    assert!(app.messages().contains(&full));
    assert!(Shown::of(&app, WINDOW).has("the disk is full"));

    let done = saving::Outcome::Saved(vec!["Saved it.".to_owned()]);
    app.update(Message::Saved(Ok(done)));
    assert!(!app.saving().is_open());
    assert!(
        app.messages()
            .contains(&(Tone::Info, "Saved it.".to_owned()))
    );
    assert!(Shown::of(&app, WINDOW).has("Saved it."));
}

#[test]
fn the_question_of_a_save_fits_beside_the_rest_at_every_size() {
    let mut app = three();
    app.update(Message::Save(saving::Message::Open));
    app.update(Message::Save(saving::Message::Name("desk".to_owned())));
    app.update(Message::Save(saving::Message::Accept));
    let asks = saving::Outcome::Asks("desk".to_owned());
    app.update(Message::Saved(Ok(asks)));
    for size in sizes() {
        let shown = Shown::of(&app, size);
        assert!(shown.has("Save") && shown.has("Cancel"), "{size:?}");
        in_view(&shown, "Apply", size);
    }
    let small = iced::Size::new(640.0, 480.0);
    in_view(&Shown::of(&app, small), "Cancel", small);
}

/// "Save as new profile…" at its tallest: with edits, a long name and "replace?".
fn asking() -> App {
    let mut app = three();
    app.update(Message::Setting(Edit::Scale(Scale::uniform(2.0).unwrap())));
    assert!(app.editor().has_edits());
    let long = "a name of many words ".repeat(12).trim().to_owned();
    app.update(Message::Save(saving::Message::Open));
    app.update(Message::Save(saving::Message::Name(long.clone())));
    app.update(Message::Save(saving::Message::Accept));
    app.update(Message::Saved(Ok(saving::Outcome::Asks(long))));
    app
}

#[test]
fn the_sidebar_scrolls_to_its_last_setting_beside_the_question_of_a_save() {
    let app = asking();
    let size = iced::Size::new(640.0, 480.0);
    let mut cache = Cache::new();
    let before = Shown::kept(&app, size, &mut cache);
    assert_eq!(
        before.text("Primary output").height,
        0.0,
        "no need to scroll"
    );
    in_view(&before, "Apply", size);

    scroll_down(&app, size, &mut cache, before.part(SIDEBAR).center());

    let after = Shown::kept(&app, size, &mut cache);
    in_view(&after, "Primary output", size);
    in_view(&after, "Apply", size);
}

/// However long it is, the question of a save leaves the canvas its room.
#[test]
fn a_tall_question_scrolls_and_leaves_the_canvas_its_room() {
    let shown = Shown::of(&asking(), iced::Size::new(640.0, 480.0));
    let canvas = shown.part(CANVAS);
    assert!(canvas.height >= 60.0, "{canvas:?}");
}

/// A small window has the question at the top of what scrolls.
#[tokio::test]
async fn opening_the_question_of_a_save_shows_it_in_a_small_window_scrolled_down() {
    let session = Ok(Arc::new(harness().session));
    for size in sizes().into_iter().filter(|size| compact(*size)) {
        let mut app = three();
        let mut cache = Cache::new();
        let middle = iced::Point::new(size.width / 2.0, size.height / 2.0);
        scroll_down(&app, size, &mut cache, middle);
        let down = Shown::kept(&app, size, &mut cache);
        assert_eq!(down.text("eDP-1").height, 0.0, "not scrolled in {size:?}");

        let effect = app.update(Message::Save(saving::Message::Open));
        // The window is laid out anew before what was asked for is carried out.
        Shown::kept(&app, size, &mut cache);
        let mut actions = iced_runtime::task::into_stream(perform(effect, &session)).unwrap();
        while let Some(action) = actions.next().await {
            let Action::Widget(mut operation) = action else {
                panic!("unexpected action");
            };
            in_window(&app, size, &mut cache, |window, renderer| {
                window.operate(renderer, operation.as_mut());
            });
        }

        let shown = Shown::kept(&app, size, &mut cache);
        let (_, question) = shown
            .texts
            .iter()
            .find(|(text, _)| text.starts_with("Save the layout on screen"))
            .unwrap();
        assert!(question.height > 30.0, "{question:?} in {size:?}");
    }
}

/// As drawn, not only as the style has it: with the toolkit's own the text is too pale.
#[test]
fn the_empty_name_field_of_a_save_can_be_read() {
    let mut app = three();
    app.update(Message::Save(saving::Message::Open));
    let field = Shown::of(&app, WINDOW).part(saving::NAME);
    let inside = Rectangle {
        x: field.x + 2.0,
        y: field.y + 2.0,
        width: field.width - 4.0,
        height: field.height - 4.0,
    };
    for (theme, colors) in [(Theme::Light, style::LIGHT), (Theme::Dark, style::DARK)] {
        let mut surface = Surface::themed(iced::Size::new(1024, 768), theme.clone());
        surface.present(app.view());
        let best = surface
            .part(inside)
            .into_iter()
            .map(|p| iced::Color::from_rgb8(p.red(), p.green(), p.blue()))
            .map(|color| color.relative_contrast(colors.window))
            .fold(1.0, f32::max);
        assert!(best >= 4.5, "{theme:?}: {best:.2}");
    }
}

/// The list cannot be used beside a trial, so a trial started in the editor stays there.
#[test]
fn the_profiles_are_not_opened_while_a_trial_runs() {
    let mut app = three();
    app.update(Message::Apply);
    click_text(&mut app, "Profiles…");
    assert!(!app.listing(), "while it starts");
    begin(&mut app);
    // The button itself is off: a click on it says nothing.
    let at = Shown::of(&app, WINDOW).text("Profiles…").center();
    let button = mouse::Button::Left;
    let mut messages = Vec::new();
    in_window(&app, WINDOW, &mut Cache::new(), |window, renderer| {
        let _ = window.update(
            &[
                iced::Event::Mouse(mouse::Event::ButtonPressed(button)),
                iced::Event::Mouse(mouse::Event::ButtonReleased(button)),
            ],
            mouse::Cursor::Available(at),
            renderer,
            &mut clipboard::Null,
            &mut messages,
        );
    });
    assert!(messages.is_empty(), "{messages:?}");
    assert!(matches!(
        app.update(Message::ShowProfiles(true)),
        Effect::Nothing
    ));
    assert!(!app.listing());

    app.update(Message::Trial(Update::Ended(Ended::Reverted(Vec::new()))));
    click_text(&mut app, "Profiles…");
    assert!(app.listing());
}

#[test]
fn a_long_profile_name_leaves_the_bar_its_buttons() {
    let mut app = three();
    let long = "a name that never ends ".repeat(12);
    app.update(Message::InUse(Instant::now(), Ok(Some(long))));
    for size in sizes() {
        in_view(&Shown::of(&app, size), "Profiles…", size);
    }
}

#[test]
fn only_the_last_answer_on_the_profile_in_use_counts() {
    let mut app = three();
    assert_eq!(app.profile_line(), "Reading the profiles…");
    let first = Instant::now();
    let second = first + Duration::from_secs(1);
    app.update(Message::InUse(second, Ok(Some("desk".to_owned()))));
    app.update(Message::InUse(first, Ok(None)));
    assert_eq!(app.profile_line(), "desk");
    assert!(Shown::of(&app, WINDOW).has("desk"));
    app.update(Message::InUse(second, Ok(None)));
    assert_eq!(app.profile_line(), "No profile for this setup");
    app.update(Message::InUse(second, Err("unreadable".to_owned())));
    assert_eq!(app.profile_line(), "Profile not known");
    // And why, once: what kept the monitors from being read too is said of them.
    let why = "Which profile is in use is not known: unreadable".to_owned();
    assert!(app.messages().contains(&(Tone::Error, why.clone())));
    app.unread = Some("unreadable".to_owned());
    assert!(!app.notes().contains(&why));
}

/// The name follows the start, a save, a rename and a new reading of the monitors.
#[tokio::test]
async fn the_bar_names_the_profile_the_setup_uses() {
    async fn run(app: &mut App, task: Task<Message>) {
        for message in run_boot(task, Appearance::Light).await {
            app.update(message);
        }
    }
    let h = harness();
    let session = Ok(Arc::new(h.session));
    let (mut app, task) = boot(&session);
    run(&mut app, task).await;
    assert_eq!(app.profile_line(), "No profile for this setup");

    let save = Effect::Save(saving::Request {
        name: "desk".to_owned(),
        replace: None,
    });
    run(&mut app, perform(save, &session)).await;
    assert_eq!(app.profile_line(), "desk");

    let rename = Effect::Change(profiles::Change::Rename {
        from: "desk".to_owned(),
        to: "work".to_owned(),
    });
    run(&mut app, perform(rename, &session)).await;
    assert_eq!(app.profile_line(), "work");

    // Deleted by another program: known once the monitors are read again.
    let store = ProfileStore::new(&session.as_ref().unwrap().store_root);
    store.profiles().delete("work").unwrap();
    let again = app.update(Message::Follow(follow::Event::Changed));
    run(&mut app, perform(again, &session)).await;
    assert_eq!(app.profile_line(), "No profile for this setup");
}

/// The colour of a button, taken left of its label.
pub(super) fn fill_of(app: &App, label: &str) -> [u8; 3] {
    fill_left_of(app, Shown::of(app, WINDOW).text(label))
}

/// The colour left of the text at `at`.
pub(super) fn fill_left_of(app: &App, at: Rectangle) -> [u8; 3] {
    let size = WINDOW;
    let mut renderer = renderer();
    let mut window = UserInterface::build(app.view(), size, Cache::new(), &mut renderer);
    // A button knows whether it can be pressed once it has had an event.
    let _ = window.update(
        &[iced::Event::Window(window::Event::RedrawRequested(
            Instant::now(),
        ))],
        mouse::Cursor::Unavailable,
        &mut renderer,
        &mut clipboard::Null,
        &mut Vec::new(),
    );
    window.draw(
        &mut renderer,
        &Theme::Light,
        &Style {
            text_color: iced::Color::BLACK,
        },
        mouse::Cursor::Unavailable,
    );
    let pixels = renderer.screenshot(
        iced::Size::new(size.width as u32, size.height as u32),
        1.0,
        iced::Color::WHITE,
    );
    let at = (at.center_y() as usize * size.width as usize + (at.x - 5.0) as usize) * 4;
    [pixels[at], pixels[at + 1], pixels[at + 2]]
}

#[test]
fn while_a_trial_runs_keep_is_the_button_that_stands_out() {
    let mut app = three();
    let stands_out = fill_of(&app, "Apply");
    let normal = fill_of(&app, "Profiles…");
    assert_ne!(stands_out, normal);
    begin(&mut app);
    assert_eq!(fill_of(&app, "Keep"), stands_out);
    assert_ne!(fill_of(&app, "Take back (Esc)"), stands_out);
}

#[test]
fn a_dialog_is_a_panel_in_the_window_at_every_size() {
    let mut app = three();
    app.show(crate::app::Dialog::new(
        "Not imported",
        vec!["the script configures no enabled output".to_owned()],
    ));
    for size in sizes() {
        let shown = Shown::of(&app, size);
        let panel = shown.part(DIALOG);
        assert!(panel.width <= DIALOG_WIDTH, "{panel:?} in {size:?}");
        assert!(
            panel.x > 0.0 && panel.x + panel.width < size.width,
            "{size:?}"
        );
        in_view(&shown, "Not imported", size);
        let ok = shown.text("OK");
        assert!(panel.contains(ok.center()), "{ok:?} in {panel:?}");
    }
}
