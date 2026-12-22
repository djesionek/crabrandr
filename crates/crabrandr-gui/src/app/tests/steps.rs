//! Undo, redo and reset in the window (R-GUI-9).

use iced::keyboard::{
    Event as Keys, Location, Modifiers,
    key::{Code, Physical},
};

use super::*;
use crate::{
    repaint::tests::Surface,
    saving,
    trial::{Control, Failure},
};

fn two() -> Vec<Monitor> {
    vec![monitor("eDP-1", 0), monitor("DP-1", 1920)]
}

fn loaded() -> App {
    let mut app = started();
    app.update(Message::Loaded(Ok(two())));
    app
}

/// [`loaded`] with two edits, one of which was undone: there is a step either way.
fn edited() -> App {
    let mut app = loaded();
    app.update(Message::Setting(Edit::Rotation(Rotation::Left)));
    app.update(Message::Setting(Edit::Primary(true)));
    app.update(Message::Back(Back::Undo));
    assert!(app.editor().can_undo() && app.editor().can_redo());
    app
}

fn begin(app: &mut App) {
    assert!(matches!(app.update(Message::Apply), Effect::Start { .. }));
    app.update(Message::Trial(Update::Started {
        control: Control::ended(),
        deadline: Instant::now() + Duration::from_secs(15),
        timeout_secs: 15,
        warnings: Vec::new(),
    }));
}

fn end(app: &mut App, ended: Ended) -> Effect {
    app.update(Message::Trial(Update::Ended(ended)))
}

/// A press of the key that types `letter`, at the place `code` has on a US keyboard.
fn press(letter: &str, code: Code, modifiers: Modifiers) -> Keys {
    let key = Pressed::Character(letter.into());
    Keys::KeyPressed {
        key: key.clone(),
        modified_key: key,
        physical_key: Physical::Code(code),
        location: Location::Standard,
        modifiers,
        text: None,
        repeat: false,
    }
}

/// The messages the program's subscription makes of a key nothing in the window took.
async fn heard(app: &App, event: Keys) -> Vec<Message> {
    let program = application(Err("no session".to_owned()));
    let mut messages = Vec::new();
    for recipe in subscription::into_recipes(Program::subscription(&program, app)) {
        let event = subscription::Event::Interaction {
            window: window::Id::unique(),
            event: iced::Event::Keyboard(event.clone()),
            status: iced::event::Status::Ignored,
        };
        let events = boxed_stream(iced::futures::stream::iter([event]));
        messages.extend(recipe.stream(events).collect::<Vec<_>>().await);
    }
    messages
}

#[tokio::test]
async fn the_keys_are_known_by_the_letter_typed() {
    let ctrl = Modifiers::CTRL;
    let shift = ctrl | Modifiers::SHIFT;
    let app = App::new(&Err("no session".to_owned()));
    for (letter, code, modifiers, wanted) in [
        ("z", Code::KeyZ, ctrl, Some(Back::Undo)),
        ("z", Code::KeyZ, shift, Some(Back::Redo)),
        ("Z", Code::KeyZ, shift, Some(Back::Redo)),
        ("y", Code::KeyY, ctrl, Some(Back::Redo)),
        // A German keyboard: Y and Z have each other's place.
        ("z", Code::KeyY, ctrl, Some(Back::Undo)),
        ("z", Code::KeyY, shift, Some(Back::Redo)),
        ("y", Code::KeyZ, ctrl, Some(Back::Redo)),
        // A Russian one has neither letter.
        ("я", Code::KeyZ, ctrl, Some(Back::Undo)),
        ("z", Code::KeyZ, Modifiers::empty(), None),
        ("z", Code::KeyZ, ctrl | Modifiers::ALT, None),
        ("z", Code::KeyZ, ctrl | Modifiers::LOGO, None),
        ("y", Code::KeyY, shift, None),
        ("x", Code::KeyX, ctrl, None),
    ] {
        let messages = heard(&app, press(letter, code, modifiers)).await;
        let found = match messages[..] {
            [] => None,
            [Message::Key(back)] => Some(back),
            _ => panic!("{messages:?}"),
        };
        assert_eq!(found, wanted, "{letter} at {code:?} with {modifiers:?}");
    }
}

#[test]
fn the_keys_undo_and_redo() {
    let mut app = loaded();
    let before = app.editor().layout();
    app.update(Message::Setting(Edit::Rotation(Rotation::Left)));
    let after = app.editor().layout();
    app.update(Message::Key(Back::Undo));
    assert_eq!(app.editor().layout(), before);
    app.update(Message::Key(Back::Redo));
    assert_eq!(app.editor().layout(), after);
}

/// Carries out what a key asked for in the window kept in `cache`.
async fn carry_out(app: &mut App, cache: &mut Cache, effect: Effect) {
    let session = Err("no session".to_owned());
    let mut actions = iced_runtime::task::into_stream(perform(effect, &session)).unwrap();
    while let Some(action) = actions.next().await {
        match action {
            Action::Widget(mut operation) => in_window(app, WINDOW, cache, |window, renderer| {
                window.operate(renderer, operation.as_mut());
                // What it found is passed on, as the runtime does.
                let _ = operation.finish();
            }),
            Action::Output(message) => {
                app.update(message);
            }
            _ => panic!("unexpected action"),
        }
    }
}

#[tokio::test]
async fn in_a_text_field_the_keys_belong_to_the_field() {
    let mut app = edited();
    app.update(Message::Save(saving::Message::Open));
    let shown = app.editor().layout();
    let mut cache = Cache::new();
    let field = Shown::kept(&app, WINDOW, &mut cache).part(saving::NAME);
    let beside = Shown::kept(&app, WINDOW, &mut cache).part(MESSAGES);
    let click = |app: &App, cache: &mut Cache, at| {
        in_window(app, WINDOW, cache, |window, renderer| {
            let button = mouse::Button::Left;
            let _ = window.update(
                &[
                    iced::Event::Mouse(mouse::Event::ButtonPressed(button)),
                    iced::Event::Mouse(mouse::Event::ButtonReleased(button)),
                ],
                mouse::Cursor::Available(at),
                renderer,
                &mut clipboard::Null,
                &mut Vec::new(),
            );
        });
    };

    click(&app, &mut cache, field.center());
    for back in [Back::Undo, Back::Redo] {
        let effect = app.update(Message::Key(back));
        carry_out(&mut app, &mut cache, effect).await;
        assert_eq!(app.editor().layout(), shown, "{back:?} while typing");
    }

    // Out of the field, with the question still open.
    click(&app, &mut cache, beside.center());
    let effect = app.update(Message::Key(Back::Undo));
    carry_out(&mut app, &mut cache, effect).await;
    assert_ne!(app.editor().layout(), shown);
    assert!(!app.editor().can_undo());
}

#[test]
fn the_keys_change_nothing_that_is_not_seen() {
    for what in ["the list", "the scripts", "a dialog"] {
        let mut app = edited();
        let shown = app.editor().layout();
        match what {
            "the list" => drop(app.update(Message::ShowProfiles(true))),
            "the scripts" => {
                app.update(Message::ShowScripts(crate::scripts::Kind::Import));
            }
            _ => app.show(Dialog::new("Not imported", Vec::new())),
        }
        for back in [Back::Undo, Back::Redo] {
            let effect = app.update(Message::Key(back));
            assert!(matches!(effect, Effect::Nothing), "{what}");
            assert_eq!(app.editor().layout(), shown, "{what}");
        }
    }
}

#[test]
fn the_buttons_undo_redo_and_reset() {
    let mut app = loaded();
    let on_screen = app.editor().layout();
    // Nothing to do yet: they are there and do nothing.
    for label in ["Undo", "Redo", "Reset"] {
        click_text(&mut app, label);
        assert_eq!(app.rereads, 0, "{label}");
    }
    app.update(Message::Setting(Edit::Rotation(Rotation::Left)));
    app.update(Message::Setting(Edit::Primary(true)));
    let edited = app.editor().layout();

    click_text(&mut app, "Undo");
    assert_ne!(app.editor().layout(), edited);
    click_text(&mut app, "Redo");
    assert_eq!(app.editor().layout(), edited);
    click_text(&mut app, "Reset");
    assert_eq!(app.editor().layout(), on_screen);
    click_text(&mut app, "Undo");
    assert_eq!(app.editor().layout(), edited);
}

/// All a reset asks for is a new reading, which shows what the screen shows should that have
/// changed unnoticed.
#[test]
fn a_reset_reads_the_screen_again_and_never_changes_it() {
    let mut app = edited();
    let effect = app.update(Message::Back(Back::Reset));
    assert!(matches!(effect, Effect::Reread(_)), "{effect:?}");
    assert!(app.dialog().is_none() && matches!(app.trial(), Trial::None));
    assert_eq!(app.editor().monitors(), two());

    // The same as before: the reset can be undone.
    app.update(Message::Reread(app.rereads, Ok(two())));
    assert!(app.editor().can_undo());

    let mut now = two();
    now[1].config = OutputConfig::Disabled;
    app.update(Message::Back(Back::Reset));
    app.update(Message::Reread(app.rereads, Ok(now.clone())));
    assert_eq!(app.editor().monitors(), now);
    assert!(!app.editor().can_undo());
}

#[test]
fn during_a_trial_undo_redo_and_reset_do_nothing() {
    let mut app = edited();
    let on_trial = app.editor().layout();
    app.update(Message::Apply);
    for running in [false, true] {
        if running {
            app.update(Message::Trial(Update::Started {
                control: Control::ended(),
                deadline: Instant::now() + Duration::from_secs(15),
                timeout_secs: 15,
                warnings: Vec::new(),
            }));
        }
        for back in [Back::Undo, Back::Redo, Back::Reset] {
            for message in [Message::Back(back), Message::Key(back)] {
                let effect = app.update(message);
                assert!(matches!(effect, Effect::Nothing), "{effect:?}");
                assert_eq!(app.editor().layout(), on_trial, "{back:?}");
            }
        }
        for label in ["Undo", "Redo"] {
            click_text(&mut app, label);
            assert_eq!(app.editor().layout(), on_trial, "{label}");
        }
        assert!(!Shown::of(&app, WINDOW).has("Reset"));
    }
}

#[test]
fn a_trial_taken_back_leaves_the_edits_and_the_steps() {
    let ends: [fn(&mut App) -> Effect; 3] = [
        |app| end(app, Ended::Reverted(Vec::new())),
        |app| end(app, Ended::TimedOut(Vec::new())),
        |app| {
            let refused = Failure::plain("a hook refused it");
            app.update(Message::Trial(Update::Refused(refused)))
        },
    ];
    for ended in ends {
        let mut app = edited();
        let shown = app.editor().layout();
        begin(&mut app);
        // Its own change of the screen, read while it runs, and that of taking it back.
        app.update(Message::Follow(follow::Event::Changed));
        let mut on_trial = two();
        on_trial[0].config = app.editor().monitors()[0].config;
        app.update(Message::Reread(app.rereads, Ok(on_trial)));
        ended(&mut app);
        app.update(Message::Follow(follow::Event::Changed));
        app.update(Message::Reread(app.rereads, Ok(two())));

        assert_eq!(app.editor().layout(), shown);
        assert!(app.editor().can_undo() && app.editor().can_redo());
        app.update(Message::Dismiss);
        app.update(Message::Key(Back::Undo));
        assert_eq!(app.editor().monitors(), two());
    }
}

/// A reading asked for during the trial may be of the layout on trial, and come only after
/// its end: taken for the screen's, it would drop the edits and the steps.
#[test]
fn a_reading_from_the_trial_that_comes_late_does_not_count() {
    let mut app = edited();
    let shown = app.editor().layout();
    begin(&mut app);
    app.update(Message::Follow(follow::Event::Changed));
    let late = app.rereads;
    let mut on_trial = two();
    on_trial[0].config = app.editor().monitors()[0].config;

    let effect = end(&mut app, Ended::Reverted(Vec::new()));

    assert!(matches!(effect, Effect::Reread(_)), "{effect:?}");
    app.update(Message::Reread(late, Ok(on_trial)));
    app.update(Message::Reread(app.rereads, Ok(two())));
    assert_eq!(app.editor().layout(), shown);
    assert!(app.editor().can_undo() && app.editor().can_redo());
}

#[test]
fn after_a_kept_layout_the_steps_start_anew_and_reset_leads_to_it() {
    let mut app = edited();
    let kept = app.editor().monitors().to_vec();
    begin(&mut app);
    end(&mut app, Ended::Confirmed);
    for read in [false, true] {
        if read {
            app.update(Message::Reread(app.rereads, Ok(kept.clone())));
        }
        assert!(!app.editor().can_undo() && !app.editor().can_redo());
        app.update(Message::Key(Back::Undo));
        assert_eq!(app.editor().monitors(), kept);
    }
    app.update(Message::Setting(Edit::Primary(true)));
    app.update(Message::Back(Back::Reset));
    assert_eq!(app.editor().monitors(), kept);
}

#[test]
fn after_a_change_of_the_monitors_no_step_brings_back_what_is_gone() {
    let mut app = edited();
    app.update(Message::Reread(app.rereads, Ok(vec![monitor("eDP-1", 0)])));
    let kept = app.editor().layout();
    assert_eq!(kept.outputs.len(), 1);
    assert!(app.editor().has_edits());
    for back in [Back::Undo, Back::Redo] {
        app.update(Message::Key(back));
        assert_eq!(app.editor().layout(), kept);
    }
    app.update(Message::Back(Back::Reset));
    assert_eq!(app.editor().monitors(), [monitor("eDP-1", 0)]);
}

/// What was said of edits in the editor goes with them; the rest stays.
#[test]
fn a_reset_takes_what_was_said_of_the_edits_along() {
    let mut app = edited();
    begin(&mut app);
    end(&mut app, Ended::Reverted(Vec::new()));
    assert!(app.notes().iter().any(|note| note.ends_with(EDITS_LEFT)));
    app.update(Message::Back(Back::Reset));
    let taken_back = "Taken back: the layout from before is on screen again.";
    assert!(app.notes().contains(&taken_back.to_owned()));

    let mut app = edited();
    app.update(Message::Reread(app.rereads, Ok(vec![monitor("eDP-1", 0)])));
    assert!(app.notes().iter().any(|note| note.ends_with(MARKED)));
    app.update(Message::Back(Back::Reset));
    let notes = app.notes();
    assert!(
        !notes.iter().any(|note| note.ends_with(MARKED)),
        "{notes:?}"
    );
    assert!(notes[0].contains("gone: DP-1"), "{notes:?}");
}

/// A drag of DP-1 on the canvas, far down, still held.
fn hold_dp_1(app: &mut App) {
    let canvas = (800.0, 600.0);
    let at = app.editor().scene(canvas).boxes[1].area.center();
    let at = (at.x.into(), at.y.into());
    app.update(Message::Canvas(Input::Press { at, canvas }));
    app.update(Message::Canvas(move_to(10.0, 500.0)));
    assert!(app.editor().can_undo(), "no drag is under way");
}

fn move_to(x: f64, y: f64) -> Input {
    Input::Move {
        at: (x, y),
        snap: false,
    }
}

/// Where the drag of [`hold_dp_1`] leaves the outputs once it is let go.
fn released(mut app: App) -> crabrandr_core::model::Layout {
    hold_dp_1(&mut app);
    app.update(Message::Canvas(Input::Release));
    app.editor().layout()
}

#[test]
fn a_redo_during_a_drag_ends_the_drag_which_leaves_nothing_to_redo() {
    let mut app = edited();
    let dragged = released(edited());
    hold_dp_1(&mut app);

    app.update(Message::Back(Back::Redo));
    app.update(Message::Canvas(move_to(700.0, 10.0)));

    assert_eq!(app.editor().layout(), dragged);
    assert!(!app.editor().can_redo());
}

#[test]
fn a_reset_during_a_drag_ends_it_and_is_a_step_after_it() {
    let mut app = loaded();
    let read = app.editor().layout();
    let dragged = released(loaded());
    hold_dp_1(&mut app);

    app.update(Message::Back(Back::Reset));
    app.update(Message::Canvas(move_to(700.0, 10.0)));

    assert_eq!(app.editor().layout(), read);
    app.update(Message::Back(Back::Undo));
    assert_eq!(app.editor().layout(), dragged);
}

/// Narrower than one line of the bottom bar's buttons needs, they go on a second line.
#[test]
fn the_bottom_bar_wraps_instead_of_squeezing_its_buttons() {
    let app = edited();
    let full = Shown::of(&app, WINDOW);
    let size = iced::Size::new(260.0, 390.0);
    let shown = Shown::of(&app, size);
    for label in ["Reset", "Save as new profile…", "Apply"] {
        let (seen, whole) = (shown.text(label), full.text(label));
        let less = (whole.width - seen.width).max(whole.height - seen.height);
        assert!(less < 0.1, "{label}: {seen:?}");
    }
    assert!(shown.text("Apply").y > shown.text("Reset").y);
}

/// Whole and pressable at 640x480 pixels, at scale 1 and 2.
#[test]
fn apply_and_reset_are_whole_in_a_small_window() {
    let app = edited();
    let full = Shown::of(&app, WINDOW);
    for scale in [1.0, 2.0] {
        let size = iced::Size::new(640.0 / scale, 480.0 / scale);
        let shown = Shown::of(&app, size);
        for label in ["Reset", "Apply", "Undo", "Redo"] {
            let (seen, whole) = (shown.text(label), full.text(label));
            let less = (whole.width - seen.width).max(whole.height - seen.height);
            assert!(less < 0.1, "{label}: {seen:?} at scale {scale}");
        }
        // One line of buttons: the room is the canvas's.
        assert!(shown.part(BOTTOM).height < 60.0, "at scale {scale}");
    }
}

/// As drawn: muted text on the bar itself, and it can be read.
#[test]
fn the_state_of_the_daemon_is_muted_text_without_a_background() {
    for state in [Ok(Mode::Daemon), Ok(Mode::Direct), Err("why".to_owned())] {
        let mut app = loaded();
        app.update(Message::Probed(state));
        let at = Shown::of(&app, WINDOW).text(app.daemon_line());
        for (theme, colors) in [(Theme::Light, style::LIGHT), (Theme::Dark, style::DARK)] {
            let mut surface = Surface::themed(iced::Size::new(1024, 768), theme.clone());
            surface.present(app.view());
            let drawn: Vec<_> = surface
                .part(at.expand(4.0))
                .into_iter()
                // A window's buffer has blue first.
                .map(|p| iced::Color::from_rgb8(p.blue(), p.green(), p.red()))
                .collect();
            let bar = drawn.iter().filter(|c| **c == colors.surface).count();
            assert!(bar * 2 > drawn.len(), "{theme:?}: a background of its own");
            let most = drawn
                .iter()
                .map(|color| color.relative_contrast(colors.surface))
                .fold(1.0, f32::max);
            let muted = colors.muted.relative_contrast(colors.surface);
            assert!(most >= 4.5 && most <= muted + 0.1, "{theme:?}: {most:.2}");
        }
    }
}
