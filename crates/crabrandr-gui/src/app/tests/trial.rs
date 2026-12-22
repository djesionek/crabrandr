//! The window around a trial apply (R-GUI-3): what each message does, and the whole of it
//! through the program on a fake display.

use iced::keyboard::{Location, Modifiers, key::Physical};
use iced_runtime::task::into_stream;

use super::*;
use crate::{
    session::tests::Harness,
    trial::{Failure, MAX_TIMEOUT_SECS, Record},
};
use crabrandr::protocol::{ApplyFailure, Rollback};

/// A window with two monitors loaded.
fn loaded() -> App {
    let mut app = started();
    app.update(Message::Loaded(Ok(vec![
        monitor("eDP-1", 0),
        monitor("DP-1", 1920),
    ])));
    app
}

/// `app` with a trial running that ends at `deadline`.
fn running(app: &mut App, deadline: Instant) {
    assert!(matches!(app.update(Message::Apply), Effect::Start { .. }));
    let effect = app.update(Message::Trial(Update::Started {
        control: Control::ended(),
        deadline,
        timeout_secs: 15,
        warnings: Vec::new(),
    }));
    assert!(matches!(effect, Effect::Nothing), "{effect:?}");
}

fn is_ask(effect: &Effect, ask: Ask) -> bool {
    matches!(effect, Effect::Ask(asked, _) if *asked == ask)
}

#[test]
fn apply_starts_a_trial_of_the_edited_layout_for_the_monitors_shown() {
    let mut app = loaded();
    app.update(Message::Setting(Edit::Select(1)));
    app.update(Message::Setting(Edit::Primary(true)));
    let edited = app.editor().layout();

    match app.update(Message::Apply) {
        Effect::Start { seen, layout } => {
            assert_eq!(layout, edited);
            assert_eq!(seen, app.editor().monitors());
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(app.trial_line(), "Applying…");
    // One at a time.
    assert!(matches!(app.update(Message::Apply), Effect::Nothing));
}

#[test]
fn nothing_is_applied_before_the_monitors_are_read() {
    let mut app = started();
    assert!(matches!(app.update(Message::Apply), Effect::Nothing));
    assert!(matches!(app.trial(), Trial::None));
}

#[test]
fn while_a_trial_runs_the_editor_takes_no_edits() {
    let mut app = loaded();
    let before = app.editor().layout();
    running(&mut app, Instant::now() + Duration::from_secs(15));

    app.update(Message::Setting(Edit::Enabled(false)));
    let canvas = (800.0, 600.0);
    let right = app.editor().scene(canvas).boxes[1].area.center();
    for input in [
        Input::Press {
            at: (right.x.into(), right.y.into()),
            canvas,
        },
        Input::Move {
            at: (10.0, 500.0),
            snap: false,
        },
        Input::Release,
    ] {
        app.update(Message::Canvas(input));
    }

    assert_eq!(app.editor().layout(), before);
}

#[test]
fn the_countdown_runs_down_to_the_deadline_and_claims_nothing_after() {
    let mut app = loaded();
    let deadline = Instant::now() + Duration::from_secs(15);
    running(&mut app, deadline);
    assert_eq!(
        app.trial_line(),
        "Keep this layout? It is taken back in 15 s."
    );

    app.update(Message::Tick(deadline - Duration::from_millis(3500)));
    assert_eq!(
        app.trial_line(),
        "Keep this layout? It is taken back in 4 s."
    );

    app.update(Message::Tick(deadline));
    assert_eq!(
        app.trial_line(),
        "Time is up: waiting for the layout to be taken back…"
    );
    // Only the end the trial reports says what happened.
    assert!(matches!(app.trial(), Trial::Running { .. }));
}

#[test]
fn the_countdown_is_the_one_of_the_trial() {
    let mut app = loaded();
    app.update(Message::Apply);
    let deadline = Instant::now() + Duration::from_secs(MAX_TIMEOUT_SECS.into());
    app.update(Message::Trial(Update::Started {
        control: Control::ended(),
        deadline,
        timeout_secs: MAX_TIMEOUT_SECS,
        warnings: vec!["an earlier apply was cut short".to_owned()],
    }));
    assert_eq!(
        app.trial_line(),
        "Keep this layout? It is taken back in 180 s."
    );
    assert!(
        app.notes()
            .contains(&"an earlier apply was cut short".to_owned())
    );
}

#[test]
fn without_a_daemon_the_window_says_a_kill_leaves_the_layout_while_the_trial_runs() {
    let note = crate::trial::NO_DAEMON_NOTE.to_owned();
    let mut app = loaded();
    app.update(Message::Apply);
    app.update(Message::Trial(Update::Started {
        control: Control::ended(),
        deadline: Instant::now() + Duration::from_secs(15),
        timeout_secs: 15,
        warnings: vec![note.clone()],
    }));
    assert!(app.notes().contains(&note), "{:?}", app.notes());

    app.update(Message::Trial(Update::Ended(Ended::Reverted(Vec::new()))));

    assert!(!app.notes().contains(&note), "{:?}", app.notes());
}

#[test]
fn escape_takes_the_trial_back_at_once_and_only_once() {
    let mut app = loaded();
    running(&mut app, Instant::now() + Duration::from_secs(15));

    assert!(is_ask(&app.update(Message::Escape), Ask::TakeBack));
    assert_eq!(app.trial_line(), "Taking the layout back…");
    assert!(matches!(app.update(Message::Escape), Effect::Nothing));
    assert!(matches!(
        app.update(Message::Ask(Ask::Keep)),
        Effect::Nothing
    ));
}

#[test]
fn keep_confirms_the_trial() {
    let mut app = loaded();
    running(&mut app, Instant::now() + Duration::from_secs(15));
    assert!(is_ask(&app.update(Message::Ask(Ask::Keep)), Ask::Keep));
    assert_eq!(app.trial_line(), "Keeping the layout…");
}

#[test]
fn a_confirmation_does_not_say_again_what_the_start_said() {
    let mut app = loaded();
    app.update(Message::Apply);
    app.update(Message::Trial(Update::Started {
        control: Control::ended(),
        deadline: Instant::now() + Duration::from_secs(15),
        timeout_secs: 15,
        warnings: vec!["eDP-1: replaced".to_owned()],
    }));
    let said = |app: &App| {
        let notes = app.messages();
        notes
            .iter()
            .filter(|(_, note)| note == "eDP-1: replaced")
            .count()
    };
    assert_eq!(said(&app), 1);

    app.update(Message::Ask(Ask::Keep));
    let warnings = vec!["eDP-1: replaced".to_owned()];
    app.update(Message::Answered(Ask::Keep, Ok(warnings)));
    app.update(Message::Trial(Update::Ended(Ended::Confirmed)));

    assert_eq!(said(&app), 1);
}

#[test]
fn a_request_that_failed_while_the_trial_runs_can_be_made_again() {
    let mut app = loaded();
    running(&mut app, Instant::now() + Duration::from_secs(15));
    app.update(Message::Ask(Ask::Keep));

    app.update(Message::Answered(
        Ask::Keep,
        Err(Failure::plain("the record could not be removed")),
    ));

    let dialog = app.dialog().unwrap();
    assert_eq!(dialog.title, "Not kept");
    assert_eq!(dialog.lines, ["the record could not be removed"]);
    assert!(is_ask(&app.update(Message::Escape), Ask::TakeBack));
}

#[test]
fn closing_the_window_takes_a_running_trial_back_and_closes_once_it_ended() {
    let mut app = loaded();
    running(&mut app, Instant::now() + Duration::from_secs(15));

    assert!(is_ask(&app.update(Message::CloseRequested), Ask::TakeBack));
    assert!(matches!(
        app.update(Message::Answered(Ask::TakeBack, Ok(Vec::new()))),
        Effect::Nothing
    ));
    assert!(matches!(
        app.update(Message::Trial(Update::Ended(Ended::Reverted(Vec::new())))),
        Effect::Exit
    ));
}

#[test]
fn closing_while_a_trial_starts_takes_it_back_as_soon_as_it_runs() {
    let mut app = loaded();
    app.update(Message::Apply);
    assert!(matches!(
        app.update(Message::CloseRequested),
        Effect::Nothing
    ));

    let effect = app.update(Message::Trial(Update::Started {
        control: Control::ended(),
        deadline: Instant::now() + Duration::from_secs(15),
        timeout_secs: 15,
        warnings: Vec::new(),
    }));

    assert!(is_ask(&effect, Ask::TakeBack));
}

#[test]
fn a_window_asked_to_close_stays_when_the_trial_never_started() {
    for (update, title) in [
        (Update::Refused(Failure::plain("no")), "Apply failed"),
        (
            Update::SetupChanged(vec![monitor("eDP-1", 0)]),
            "Not applied",
        ),
    ] {
        for late in [false, true] {
            let mut app = loaded();
            app.update(Message::Apply);
            app.update(Message::CloseRequested);
            if late {
                waited(&mut app);
            }

            let effect = app.update(Message::Trial(update.clone()));

            assert!(matches!(effect, Effect::Nothing), "{title}: {effect:?}");
            let dialog = app.dialog().unwrap();
            assert_eq!(dialog.title, title);
            no_waiting_lines(dialog);
            assert!(matches!(app.update(Message::CloseRequested), Effect::Exit));
        }
    }
}

fn no_waiting_lines(dialog: &Dialog) {
    for line in STILL_TRIAL.iter().chain(&STILL_SCRIPT).chain(&STILL_KEEP) {
        assert!(!dialog.lines.iter().any(|said| said == line), "{dialog:?}");
    }
}

#[test]
fn a_trial_that_starts_after_the_wait_gets_a_wait_of_its_own() {
    let mut app = loaded();
    app.update(Message::Apply);
    app.update(Message::CloseRequested);
    waited(&mut app);
    // As long ago as the wait took.
    app.close_asked = Instant::now().checked_sub(CLOSE_WAIT);

    let effect = app.update(Message::Trial(Update::Started {
        control: Control::ended(),
        deadline: Instant::now() + Duration::from_secs(15),
        timeout_secs: 15,
        warnings: Vec::new(),
    }));

    assert!(is_ask(&effect, Ask::TakeBack));
    assert_eq!(app.dialog(), None);
    app.update(Message::Tick(Instant::now()));
    assert_eq!(app.dialog(), None);
    assert!(matches!(
        app.update(Message::CloseRequested),
        Effect::Nothing
    ));
    waited(&mut app);
    assert!(matches!(
        app.update(Message::CloseRequested),
        Effect::Abandon
    ));
}

#[test]
fn a_window_closing_while_keeping_hears_whether_the_layout_was_saved() {
    let failed = || Err(Failure::plain("the profile was not saved"));
    for answer_first in [true, false] {
        for answer in [failed(), Ok(Vec::new())] {
            let kept = answer.is_ok();
            let mut app = loaded();
            running(&mut app, Instant::now() + Duration::from_secs(15));
            app.update(Message::Ask(Ask::Keep));
            app.update(Message::CloseRequested);
            let answered = Message::Answered(Ask::Keep, answer);
            let ended = Message::Trial(Update::Ended(Ended::Confirmed));
            let (first, second) = if answer_first {
                (answered, ended)
            } else {
                (ended, answered)
            };

            let early = app.update(first);
            assert!(matches!(early, Effect::Nothing), "{early:?}");
            let effect = app.update(second);

            if kept {
                assert!(matches!(effect, Effect::Exit), "{effect:?}");
            } else {
                assert!(matches!(effect, Effect::Reread(_)), "{effect:?}");
                let dialog = app.dialog().unwrap();
                assert_eq!(dialog.title, "Not kept");
                assert_eq!(dialog.lines, ["the profile was not saved"]);
            }
        }
    }
}

/// A window asked to close with Keep asked and its trial ended, the answer not come.
fn awaiting_the_answer_to_keep() -> App {
    let mut app = loaded();
    running(&mut app, Instant::now() + Duration::from_secs(15));
    app.update(Message::Ask(Ask::Keep));
    app.update(Message::CloseRequested);
    app.update(Message::Trial(Update::Ended(Ended::Confirmed)));
    app
}

#[test]
fn an_answer_to_keep_that_never_comes_is_waited_for_and_then_said_so() {
    let mut app = awaiting_the_answer_to_keep();
    // Asking again does not quit at once.
    assert!(matches!(
        app.update(Message::CloseRequested),
        Effect::Nothing
    ));
    waited(&mut app);
    assert_eq!(app.dialog().unwrap().lines, STILL_KEEP);
    assert!(matches!(
        app.update(Message::CloseRequested),
        Effect::Abandon
    ));
}

#[test]
fn a_notice_of_a_trial_that_has_not_ended_goes_when_the_trial_ends_awaiting_keep() {
    let mut app = loaded();
    running(&mut app, Instant::now() + Duration::from_secs(15));
    app.update(Message::Ask(Ask::Keep));
    app.update(Message::CloseRequested);
    waited(&mut app);
    assert_eq!(app.dialog().unwrap().lines, STILL_TRIAL);

    app.update(Message::Trial(Update::Ended(Ended::Confirmed)));

    assert_eq!(app.dialog(), None);
    // The wait for the answer is a new one, with its own notice.
    assert!(matches!(
        app.update(Message::CloseRequested),
        Effect::Nothing
    ));
    waited(&mut app);
    assert_eq!(app.dialog().unwrap().lines, STILL_KEEP);
}

#[test]
fn a_take_back_answered_already_ended_is_no_failure() {
    let mut app = loaded();
    running(&mut app, Instant::now() + Duration::from_secs(15));
    app.update(Message::Ask(Ask::TakeBack));
    let late = Failure::plain(crate::trial::ALREADY_ENDED);
    app.update(Message::Answered(Ask::TakeBack, Err(late.clone())));
    assert_eq!(app.dialog(), None);
    app.update(Message::Trial(Update::Ended(Ended::Reverted(Vec::new()))));
    assert_eq!(app.dialog(), None);

    // Any other failure of a take-back, and the same words for a Keep, are said.
    for (ask, failure) in [
        (Ask::TakeBack, Failure::plain("the display is gone")),
        (Ask::Keep, late),
    ] {
        let mut app = loaded();
        running(&mut app, Instant::now() + Duration::from_secs(15));
        app.update(Message::Ask(ask));
        app.update(Message::Answered(ask, Err(failure)));
        assert!(app.dialog().is_some(), "{ask:?}");
    }
}

#[test]
fn after_a_refused_apply_that_could_not_roll_back_the_monitors_are_read_again() {
    for (rollback, reads) in [
        (Rollback::Failed, true),
        (Rollback::Unknown, true),
        (Rollback::Succeeded, false),
        (Rollback::NotNeeded, false),
    ] {
        let mut app = loaded();
        app.update(Message::Apply);
        let failure = Failure {
            message: "step 'configure' failed on DP-1: gone".to_owned(),
            detail: Some(ApplyFailure {
                output: Some("DP-1".to_owned()),
                step: Some("configure".to_owned()),
                rollback,
            }),
            screen: None,
        };
        let effect = app.update(Message::Trial(Update::Refused(failure)));
        assert_eq!(matches!(effect, Effect::Reread(_)), reads, "{rollback:?}");
        assert_eq!(app.dialog().unwrap().title, "Apply failed");
    }
}

/// What was on trial was the saved profile, so the edits in the editor are not what to
/// forget (#234).
#[test]
fn a_saved_profile_refused_without_a_rollback_leaves_the_edits() {
    for rollback in [Rollback::Failed, Rollback::Unknown] {
        let mut app = loaded();
        let screen = app.editor().monitors().to_vec();
        app.update(Message::Setting(Edit::Rotation(Rotation::Left)));
        let edited = app.editor().layout();
        let wall = profiles::Entry::Layout("wall".to_owned());
        let effect = app.update(Message::Profiles(profiles::Message::Apply(wall)));
        assert!(matches!(effect, Effect::StartSaved { .. }), "{effect:?}");
        let failure = Failure {
            message: "gone".to_owned(),
            detail: Some(ApplyFailure {
                output: None,
                step: None,
                rollback,
            }),
            screen: None,
        };
        let effect = app.update(Message::Trial(Update::Refused(failure)));
        assert!(matches!(effect, Effect::Reread(_)), "{effect:?}");

        app.update(Message::Reread(app.rereads, Ok(screen.clone())));

        assert!(app.editor().has_edits(), "{rollback:?}");
        assert_eq!(app.editor().layout(), edited, "{rollback:?}");
    }
}

#[test]
fn a_refused_apply_that_could_not_roll_back_leaves_no_edit_to_send_again() {
    for rollback in [Rollback::Failed, Rollback::Unknown] {
        let mut app = loaded();
        let screen = app.editor().monitors().to_vec();
        app.update(Message::Setting(Edit::Rotation(Rotation::Left)));
        assert!(app.editor().has_edits());
        app.update(Message::Apply);
        let failure = Failure {
            message: "gone".to_owned(),
            detail: Some(ApplyFailure {
                output: None,
                step: None,
                rollback,
            }),
            screen: None,
        };
        app.update(Message::Trial(Update::Refused(failure)));

        app.update(Message::Reread(app.rereads, Ok(screen.clone())));

        assert!(!app.editor().has_edits(), "{rollback:?}");
        assert_eq!(app.editor().monitors(), screen, "{rollback:?}");
    }
}

#[test]
fn a_keep_that_fails_on_a_layout_taken_back_leaves_the_edits() {
    for ended in [Ended::TimedOut(Vec::new()), Ended::Reverted(Vec::new())] {
        let mut app = loaded();
        running(&mut app, Instant::now() + Duration::from_secs(15));
        app.update(Message::Ask(Ask::Keep));
        app.update(Message::CloseRequested);
        app.update(Message::Trial(Update::Ended(ended)));

        let late = Err(Failure::plain("too late: the time was up"));
        let effect = app.update(Message::Answered(Ask::Keep, late));

        assert!(matches!(effect, Effect::Nothing), "{effect:?}");
        assert_eq!(app.dialog().unwrap().title, "Not kept");
    }
}

#[test]
fn a_keep_that_fails_after_the_wait_keeps_the_window_open_on_a_running_trial() {
    let mut app = loaded();
    running(&mut app, Instant::now() + Duration::from_secs(15));
    app.update(Message::Ask(Ask::Keep));
    app.update(Message::CloseRequested);
    waited(&mut app);

    app.update(Message::Answered(Ask::Keep, Err(Failure::plain("no"))));

    let dialog = app.dialog().unwrap();
    assert_eq!(dialog.title, "Not kept");
    assert_eq!(dialog.lines, ["no"]);
    let ended = Update::Ended(Ended::TimedOut(Vec::new()));
    assert!(!matches!(app.update(Message::Trial(ended)), Effect::Exit));
}

#[test]
fn closing_without_a_trial_closes_at_once() {
    let mut app = loaded();
    assert!(matches!(app.update(Message::CloseRequested), Effect::Exit));
}

/// The window is past its wait for what a close request waits for.
fn waited(app: &mut App) {
    app.update(Message::Tick(Instant::now() + CLOSE_WAIT));
}

#[test]
fn a_close_that_hangs_says_what_happens_and_the_next_one_quits() {
    // Starting, taking back, and keeping: none of them answers.
    for state in ["starting", "taking back", "keeping"] {
        let mut app = loaded();
        match state {
            "starting" => {
                app.update(Message::Apply);
            }
            _ => running(&mut app, Instant::now() + Duration::from_secs(15)),
        }
        if state == "keeping" {
            app.update(Message::Ask(Ask::Keep));
        }
        app.update(Message::CloseRequested);
        // Not before the wait is over, and never by itself.
        app.update(Message::Tick(Instant::now() + CLOSE_WAIT / 2));
        assert!(app.dialog().is_none(), "{state}");
        assert!(matches!(
            app.update(Message::CloseRequested),
            Effect::Nothing
        ));

        waited(&mut app);

        let lines = &app.dialog().expect(state).lines;
        assert_eq!(*lines, STILL_TRIAL, "{state}");
        assert!(matches!(
            app.update(Message::CloseRequested),
            Effect::Abandon
        ));
    }
}

#[test]
fn a_trial_that_ends_after_the_wait_still_closes_the_window() {
    let mut app = loaded();
    running(&mut app, Instant::now() + Duration::from_secs(15));
    app.update(Message::CloseRequested);
    waited(&mut app);

    let ended = Update::Ended(Ended::Reverted(Vec::new()));
    assert!(matches!(app.update(Message::Trial(ended)), Effect::Exit));
}

#[test]
fn a_window_asked_to_close_stays_when_the_trial_was_not_surely_kept_or_taken_back() {
    let why = || "why".to_owned();
    for ended in [
        Ended::RevertFailed(why()),
        Ended::RevertPending(why()),
        Ended::RevertUnsure(why(), Record::Stays),
        Ended::Unknown,
        Ended::Lost(why()),
    ] {
        let mut app = loaded();
        running(&mut app, Instant::now() + Duration::from_secs(15));
        app.update(Message::CloseRequested);
        waited(&mut app);

        let effect = app.update(Message::Trial(Update::Ended(ended.clone())));

        assert!(matches!(effect, Effect::Reread(_)), "{ended:?}: {effect:?}");
        let dialog = app.dialog().expect("a dialog");
        let title = match ended {
            Ended::Unknown => "Trial ended",
            Ended::Lost(_) => "Trial lost",
            _ => "Not taken back",
        };
        assert_eq!(dialog.title, title);
        no_waiting_lines(dialog);
        // Read, the window closes as usual.
        assert!(matches!(app.update(Message::CloseRequested), Effect::Exit));
    }
}

#[test]
fn an_unsure_screen_says_whether_the_record_stays() {
    for (record, said) in [
        (Record::Stays, "The record of the trial stays"),
        (Record::Gone, "No usable record of the trial is left"),
        (Record::Unknown, "The record of the trial cannot be read"),
    ] {
        let (_, dialog, ..) = after(Ended::RevertUnsure("why".to_owned(), record));
        let lines = dialog.unwrap().lines;
        assert!(
            lines.iter().any(|line| line.starts_with(said)),
            "{record:?}: {lines:?}"
        );
    }
}

#[tokio::test]
async fn a_hung_close_is_woken_by_ticks_without_a_countdown() {
    let program = application(Err("no session".to_owned()));
    let mut app = loaded();
    app.update(Message::Apply);
    let ticks = |app: &App| subscription::into_recipes(Program::subscription(&program, app)).len();
    let quiet = ticks(&app);

    app.update(Message::CloseRequested);
    assert_eq!(ticks(&app), quiet + 1);
    waited(&mut app);
    assert_eq!(ticks(&app), quiet);
}

#[test]
fn closing_quits_without_waiting_for_a_call_that_hangs() {
    let (release, held) = std::sync::mpsc::channel::<()>();
    let (dropped, gone) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (began, begun) = std::sync::mpsc::channel();
        runtime.block_on(async {
            let call = detached(move || {
                let _ = began.send(());
                let _ = held.recv();
            });
            tokio::spawn(call);
            tokio::task::yield_now().await;
        });
        begun.recv().unwrap();
        drop(runtime);
        let _ = dropped.send(());
    });

    let ended = gone.recv_timeout(Duration::from_secs(10));

    drop(release);
    assert!(ended.is_ok(), "the runtime waited for the hung call");
}

/// What the window shows after `ended`: the notes, the dialog and whether it reads the
/// monitors again.
fn after(ended: Ended) -> (Vec<String>, Option<Dialog>, bool, App) {
    let mut app = loaded();
    app.update(Message::Setting(Edit::Select(1)));
    app.update(Message::Setting(Edit::Primary(true)));
    running(&mut app, Instant::now() + Duration::from_secs(15));
    let effect = app.update(Message::Trial(Update::Ended(ended)));
    assert!(matches!(app.trial(), Trial::None));
    let reload = match effect {
        Effect::Reread(_) => true,
        Effect::Nothing => false,
        other => panic!("{other:?}"),
    };
    (app.notes(), app.dialog().cloned(), reload, app)
}

#[test]
fn a_layout_taken_back_leaves_the_edits_to_try_again() {
    for (ended, said) in [
        (
            Ended::Reverted(Vec::new()),
            "Taken back: the layout from before is on screen again.",
        ),
        (
            Ended::TimedOut(Vec::new()),
            "Not kept in time: the layout from before is on screen again.",
        ),
    ] {
        let (notes, dialog, reload, app) = after(ended);
        assert!(notes[0].starts_with(said), "{notes:?}");
        assert!(notes[0].ends_with("Your changes are still in the editor."));
        assert_eq!((dialog, reload), (None, false));
        let primary = app.editor().monitors()[1]
            .config
            .settings()
            .unwrap()
            .primary;
        assert!(primary, "the edit was lost");
    }
}

#[test]
fn what_did_not_stop_a_take_back_is_said_with_it() {
    let warning = "taking the layout back failed at first; it was applied again".to_owned();
    for ended in [
        Ended::Reverted(vec![warning.clone()]),
        Ended::TimedOut(vec![warning.clone()]),
    ] {
        let (notes, dialog, reload, _) = after(ended);
        assert!(notes.contains(&warning), "{notes:?}");
        assert_eq!((dialog, reload), (None, false));
    }
}

#[test]
fn a_kept_layout_is_read_back() {
    let (notes, dialog, reload, _) = after(Ended::Confirmed);
    assert_eq!(notes[0], "Kept the new layout.");
    assert_eq!((dialog, reload), (None, true));
}

#[test]
fn an_end_other_than_taken_back_is_never_shown_as_one() {
    for (ended, title, line) in [
        (
            Ended::RevertFailed("DP-2 is gone".to_owned()),
            "Not taken back",
            "DP-2 is gone",
        ),
        (
            Ended::Unknown,
            "Trial ended",
            "`crabrandr status` tells more.",
        ),
        (
            Ended::Lost("the daemon closed the connection".to_owned()),
            "Trial lost",
            "The trial could not be followed to its end: the daemon closed the connection",
        ),
        (
            Ended::RevertUnsure("recovery failed: DP-1 is gone".to_owned(), Record::Gone),
            "Not taken back",
            "recovery failed: DP-1 is gone",
        ),
        (
            Ended::RevertPending("the connection to the display was lost".to_owned()),
            "Not taken back",
            "The connection to the display was lost while taking the layout back: what the \
             screen shows is unknown.",
        ),
    ] {
        let (notes, dialog, reload, _) = after(ended.clone());
        let dialog = dialog.unwrap_or_else(|| panic!("no dialog for {ended:?}"));
        assert_eq!(dialog.title, title);
        assert!(dialog.lines.contains(&line.to_owned()), "{dialog:?}");
        let said = notes.join(" ") + &dialog.lines.join(" ");
        for claim in [
            "Taken back",
            "taken back:",
            "from before is on screen",
            "Kept",
        ] {
            assert!(!said.contains(claim), "{ended:?} said {said:?}");
        }
        // Lost on the way back: nobody knows what the screen shows.
        if matches!(ended, Ended::RevertPending(_) | Ended::RevertUnsure(..)) {
            assert!(!said.contains("still shown"), "{said:?}");
        }
        assert!(reload, "{ended:?}");
    }
}

#[test]
fn the_answer_and_the_end_of_a_trial_never_hide_each_other() {
    let failure = Failure {
        message: "step 'configure' failed on DP-1: gone".to_owned(),
        detail: Some(ApplyFailure {
            output: Some("DP-1".to_owned()),
            step: Some("configure".to_owned()),
            rollback: Rollback::Failed,
        }),
        screen: None,
    };
    let answered = Message::Answered(Ask::TakeBack, Err(failure.clone()));
    let ended = || {
        Message::Trial(Update::Ended(Ended::RevertFailed(
            "DP-1 is gone".to_owned(),
        )))
    };
    for answer_first in [true, false] {
        let mut app = loaded();
        running(&mut app, Instant::now() + Duration::from_secs(15));
        app.update(Message::Ask(Ask::TakeBack));
        if answer_first {
            app.update(answered.clone());
            app.update(ended());
        } else {
            app.update(ended());
            app.update(answered.clone());
        }

        let lines = &app.dialog().unwrap().lines;
        for line in failure.lines().iter().chain([&"DP-1 is gone".to_owned()]) {
            assert!(
                lines.contains(line),
                "{answer_first}: {line:?} lost: {lines:?}"
            );
        }
    }
}

#[test]
fn a_failed_apply_is_a_dialog_naming_the_output_and_the_step() {
    let mut app = loaded();
    app.update(Message::Apply);
    let failure = Failure {
        message: "step 'configure' failed on DP-1: no CRTC".to_owned(),
        detail: Some(ApplyFailure {
            output: Some("DP-1".to_owned()),
            step: Some("configure".to_owned()),
            rollback: Rollback::Succeeded,
        }),
        screen: None,
    };

    app.update(Message::Trial(Update::Refused(failure.clone())));

    let dialog = app.dialog().unwrap();
    assert_eq!(dialog.title, "Apply failed");
    assert_eq!(dialog.lines, failure.lines());
    assert!(dialog.lines.contains(&"Output: DP-1".to_owned()));
    assert!(dialog.lines.contains(&"Step: configure".to_owned()));
    assert!(matches!(app.trial(), Trial::None));

    // Shown in the window, over the editor, until dismissed.
    let mut view = app.view();
    let mut tree = Tree::new(view.as_widget());
    let limits = Limits::new(iced::Size::ZERO, WINDOW);
    let node = view.as_widget_mut().layout(&mut tree, &renderer(), &limits);
    assert_eq!(
        node.children()[1].children().len(),
        2,
        "no dialog over the window"
    );
    drop(view);
    app.update(Message::Escape);
    assert!(app.dialog().is_none());
    app.update(Message::Trial(Update::Refused(failure)));
    app.update(Message::Dismiss);
    assert!(app.dialog().is_none());
}

#[test]
fn a_setup_that_changed_is_shown_and_nothing_applied() {
    let mut app = loaded();
    app.update(Message::Apply);
    let now = vec![monitor("eDP-1", 0)];

    app.update(Message::Trial(Update::SetupChanged(now.clone())));

    assert_eq!(app.editor().monitors(), now);
    let dialog = app.dialog().unwrap();
    assert_eq!(dialog.title, "Not applied");
    assert!(matches!(app.trial(), Trial::None));
}

#[test]
fn closing_the_main_window_is_a_message() {
    assert!(!window_settings().exit_on_close_request);
}

/// The messages the program's subscription makes of `event`.
async fn messages_of(
    program: &impl Program<State = App, Message = Message>,
    app: &App,
    event: iced::Event,
) -> Vec<Message> {
    let mut messages = Vec::new();
    for recipe in subscription::into_recipes(Program::subscription(program, app)) {
        let event = subscription::Event::Interaction {
            window: window::Id::unique(),
            event: event.clone(),
            status: iced::event::Status::Ignored,
        };
        let events = boxed_stream(iced::futures::stream::iter([event]));
        // The countdown's ticks never end: what comes within a moment is enough.
        let moment = tokio::time::sleep(Duration::from_millis(300));
        let stream = recipe.stream(events).take_until(moment);
        messages.extend(stream.collect::<Vec<_>>().await);
    }
    messages
        .into_iter()
        .filter(|message| !matches!(message, Message::Tick(_)))
        .collect()
}

/// Runs `task` and what follows from it, as the runtime would; whether it asked to exit.
async fn drive(
    program: &impl Program<State = App, Message = Message>,
    app: &mut App,
    task: Task<Message>,
) -> bool {
    let mut tasks = vec![task];
    let mut exited = false;
    while let Some(task) = tasks.pop() {
        let Some(mut actions) = into_stream(task) else {
            continue;
        };
        while let Some(action) = actions.next().await {
            match action {
                Action::Output(message) => tasks.push(program.update(app, message)),
                Action::Exit => exited = true,
                _ => panic!("unexpected action"),
            }
        }
    }
    exited
}

fn escape_key() -> iced::Event {
    let key = keyboard::Key::Named(keyboard::key::Named::Escape);
    iced::Event::Keyboard(keyboard::Event::KeyPressed {
        key: key.clone(),
        modified_key: key,
        physical_key: Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
        location: Location::Standard,
        modifiers: Modifiers::empty(),
        text: None,
        repeat: false,
    })
}

/// Where `DP-1` of the harness's display is now.
fn shown_at(display: &crabrandr_core::backend::fake::FakeDisplay) -> i32 {
    use crabrandr_core::backend::DisplayBackend;
    let outputs = display.backend().query().unwrap();
    outputs[0].current.settings().unwrap().position.x
}

/// Escape, or a request to close, through the program while a trial runs on a fake
/// display without a daemon: the layout before is back once the answer is in.
#[tokio::test]
async fn escape_or_closing_puts_the_layout_before_back_through_the_program() {
    for (event, closes) in [
        (escape_key(), false),
        (iced::Event::Window(window::Event::CloseRequested), true),
    ] {
        let Harness {
            dir: _dir,
            session,
            display,
            ..
        } = harness();
        let program = application(Ok(Arc::new(session)));
        let (mut app, boot) = program.boot();
        for message in run_boot(boot, Appearance::Light).await {
            let _ = program.update(&mut app, message);
        }
        let mut moved = app.editor().monitors().to_vec();
        if let OutputConfig::Enabled(settings) = &mut moved[0].config {
            settings.position.x = 100;
        }
        let asked = app.rereads;
        let _ = program.update(&mut app, Message::Reread(asked, Ok(moved)));

        let mut trial = into_stream(program.update(&mut app, Message::Apply)).unwrap();
        let Some(Action::Output(message)) = trial.next().await else {
            panic!("no message");
        };
        let task = program.update(&mut app, message);
        assert!(!drive(&program, &mut app, task).await);
        assert_eq!(shown_at(&display), 100);
        assert!(matches!(app.trial(), Trial::Running { .. }));

        for message in messages_of(&program, &app, event.clone()).await {
            let task = program.update(&mut app, message);
            assert!(!drive(&program, &mut app, task).await);
        }
        assert_eq!(shown_at(&display), 0, "{event:?}");

        let Some(Action::Output(message)) = trial.next().await else {
            panic!("no end");
        };
        let task = program.update(&mut app, message);
        assert_eq!(drive(&program, &mut app, task).await, closes, "{event:?}");
        assert!(
            app.notes()[0].starts_with("Taken back"),
            "{:?}",
            app.notes()
        );
    }
}

/// Keep through the program while a trial runs on a fake display without a daemon: the
/// layout stays, and the monitors are read back.
#[tokio::test]
async fn keep_through_the_program_keeps_the_layout() {
    let Harness {
        dir: _dir,
        session,
        display,
        ..
    } = harness();
    let program = application(Ok(Arc::new(session)));
    let (mut app, boot) = program.boot();
    for message in run_boot(boot, Appearance::Light).await {
        let _ = program.update(&mut app, message);
    }
    let mut moved = app.editor().monitors().to_vec();
    if let OutputConfig::Enabled(settings) = &mut moved[0].config {
        settings.position.x = 100;
    }
    let asked = app.rereads;
    let _ = program.update(&mut app, Message::Reread(asked, Ok(moved)));
    let mut trial = into_stream(program.update(&mut app, Message::Apply)).unwrap();
    let Some(Action::Output(message)) = trial.next().await else {
        panic!("no message");
    };
    let task = program.update(&mut app, message);
    assert!(!drive(&program, &mut app, task).await);

    let task = program.update(&mut app, Message::Ask(Ask::Keep));
    assert!(!drive(&program, &mut app, task).await);
    let Some(Action::Output(message)) = trial.next().await else {
        panic!("no end");
    };
    let task = program.update(&mut app, message);
    assert!(!drive(&program, &mut app, task).await);

    assert_eq!(shown_at(&display), 100);
    assert_eq!(app.notes()[0], "Kept the new layout.");
    let x = app.editor().monitors()[0]
        .config
        .settings()
        .unwrap()
        .position
        .x;
    assert_eq!(x, 100);
}
