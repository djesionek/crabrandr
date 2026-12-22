//! The list of profiles in the window (R-GUI-4): through the update function and the tasks
//! it asks for, on a fake display and a private directory.

use std::fs;

use crabrandr::hooks::{CommandSpec, ProcessResult, ProcessRunner};
use crabrandr_core::{
    backend::DisplayBackend,
    model::{Fingerprint, Hooks, Layout, Profile},
    store::{ProfileStore, UnboundLayout},
    wm::{
        WmSnapshot, WorkspaceSnapshot,
        persist::{SnapshotStore, StoredSnapshot},
    },
};

use super::*;
use crate::{
    chooser::current,
    profiles::{Change, Entry, Listing, Message as List, Prompt, Row},
    session::tests::Harness,
};

/// Runs no hook: none is configured, and a test must never run a real one.
struct NoHooks;

impl ProcessRunner for NoHooks {
    fn run(&self, spec: &CommandSpec, _: Duration) -> std::io::Result<ProcessResult> {
        panic!("a hook was run: {spec:?}");
    }
}

/// The window on a harness, with its monitors read.
struct Window {
    h: Harness,
    session: Result<Arc<Session>, String>,
    app: App,
    exited: bool,
}

impl Window {
    async fn new() -> Self {
        let h = harness();
        let display = h.display.clone();
        let session = Session {
            socket: h.session.socket.clone(),
            store_root: h.session.store_root.clone(),
            state_dir: h.session.state_dir.clone(),
            home: h.session.home.clone(),
            settings: h.session.settings.clone(),
            gui_scale: None,
            tray_icon_color: crabrandr_core::config::DEFAULT_TRAY_ICON_COLOR,
            hooks: crabrandr_core::config::HooksConfig {
                pre_apply: Vec::new(),
                post_apply: Vec::new(),
                hook_timeout_s: 5,
            },
            connect: Box::new(move || Ok(Box::new(display.backend()))),
            lid: Box::new(|| None),
            runner: Box::new(|| Box::new(NoHooks)),
            watcher: crate::session::tests::idle_watcher(),
        };
        let mut app = started();
        app.update(Message::Loaded(
            editor::read(&session).map_err(|e| e.to_string()),
        ));
        Self {
            h,
            session: Ok(Arc::new(session)),
            app,
            exited: false,
        }
    }

    fn session(&self) -> &Session {
        self.session.as_ref().unwrap()
    }

    /// Carries out `effect` and everything its messages ask for.
    async fn run(&mut self, effect: Effect) {
        let mut effects = vec![effect];
        while let Some(effect) = effects.pop() {
            let Some(mut actions) = iced_runtime::task::into_stream(perform(effect, &self.session))
            else {
                continue;
            };
            while let Some(action) = actions.next().await {
                match action {
                    Action::Output(message) => effects.push(self.app.update(message)),
                    Action::Exit => self.exited = true,
                    _ => panic!("unexpected action"),
                }
            }
        }
    }

    async fn send(&mut self, message: Message) {
        let effect = self.app.update(message);
        self.run(effect).await;
    }

    async fn list(&mut self, message: List) {
        self.send(Message::Profiles(message)).await;
    }

    async fn open(&mut self) {
        self.send(Message::ShowProfiles(true)).await;
    }

    fn store(&self) -> ProfileStore {
        ProfileStore::new(&self.session().store_root)
    }

    fn snapshots(&self) -> SnapshotStore {
        SnapshotStore::new(&self.session().state_dir)
    }

    fn setup(&self) -> Fingerprint {
        current(self.session()).unwrap().fingerprint.fingerprint
    }

    /// The layout on screen with the monitor at `x`.
    fn layout_at(&self, x: i32) -> Layout {
        let mut layout = self.app.editor().layout();
        for config in layout.outputs.values_mut() {
            if let OutputConfig::Enabled(settings) = config {
                settings.position = Position { x, y: 0 };
            }
        }
        layout
    }

    fn add(&self, name: &str, fingerprint: Fingerprint, x: i32) {
        let profile = Profile {
            name: name.to_owned(),
            fingerprint,
            layout: self.layout_at(x),
            hooks: Hooks::default(),
        };
        self.store().profiles().create(profile).unwrap();
    }

    fn file(&self, name: &str) -> String {
        let path = self.session().store_root.join("profiles");
        fs::read_to_string(path.join(format!("{name}.toml"))).unwrap()
    }

    fn record(&self, name: &str) {
        let snapshot = WmSnapshot {
            workspaces: vec![WorkspaceSnapshot {
                name: name.to_owned(),
                monitor: self.layout_at(0).outputs.into_keys().next().unwrap(),
                visible: true,
                focused: true,
            }],
            ..Default::default()
        };
        self.snapshots()
            .save(name, &mut StoredSnapshot::new(snapshot))
            .unwrap();
    }

    /// Which profile's snapshot is under `name`.
    fn recorded(&self, name: &str) -> Option<String> {
        let stored = self.snapshots().load(name).unwrap()?;
        Some(stored.snapshot.workspaces[0].name.clone())
    }

    fn listing(&self) -> Listing {
        self.app.profiles().listing().unwrap().clone().unwrap()
    }

    fn names(&self) -> Vec<String> {
        self.listing()
            .profiles
            .into_iter()
            .map(|r| r.name)
            .collect()
    }

    fn marked(&self) -> Vec<String> {
        let rows = self.listing().profiles.into_iter();
        rows.filter(|row| row.used).map(|row| row.name).collect()
    }

    fn shown_at(&self) -> i32 {
        let outputs = self.h.display.backend().query().unwrap();
        outputs[0].current.settings().unwrap().position.x
    }

    /// Asks for `entry`, and keeps or takes back the trial of it.
    async fn try_out(&mut self, entry: Entry, ask: Ask) {
        let effect = self.app.update(Message::Profiles(List::Apply(entry)));
        assert!(matches!(effect, Effect::StartSaved { .. }), "{effect:?}");
        let task = perform(effect, &self.session);
        let mut updates = iced_runtime::task::into_stream(task).unwrap();
        let Some(Action::Output(started)) = updates.next().await else {
            panic!("no answer to the trial");
        };
        self.app.update(started);
        assert!(
            matches!(self.app.trial(), super::super::Trial::Running { .. }),
            "{:?}",
            self.app.dialog()
        );
        assert_eq!(self.shown_at(), 100, "the profile is on screen");
        let effect = self.app.update(Message::Ask(ask));
        self.run(effect).await;
        let Some(Action::Output(ended)) = updates.next().await else {
            panic!("no end of the trial");
        };
        self.send(ended).await;
    }
}

fn row(name: &str, this_setup: bool, used: bool) -> Row {
    Row {
        name: name.to_owned(),
        this_setup,
        used,
    }
}

#[tokio::test]
async fn the_list_marks_the_profile_of_the_current_setup_and_shows_unbound_layouts() {
    let mut w = Window::new().await;
    w.add("away", Fingerprint::new("another"), 0);
    w.add("desk", w.setup(), 0);
    w.add("work", w.setup(), 100);
    w.store().choose(&w.setup(), "work").unwrap();
    let layout = UnboundLayout {
        name: "imported".to_owned(),
        layout: w.layout_at(100),
    };
    w.store().layouts().create(layout).unwrap();
    fs::write(w.session().store_root.join("profiles/bad.toml"), "?").unwrap();

    w.open().await;

    let listing = w.listing();
    assert_eq!(
        listing.profiles,
        [
            row("away", false, false),
            row("desk", true, false),
            row("work", true, true)
        ]
    );
    assert_eq!(listing.layouts, ["imported"]);
    assert_eq!(listing.notices, ["cannot read the profile file bad.toml"]);
    let marks: Vec<_> = listing.profiles.iter().map(Row::setup_note).collect();
    assert_eq!(
        marks,
        [
            None,
            Some("current setup too, not the one used"),
            Some("matches the current setup")
        ]
    );
}

#[tokio::test]
async fn a_choice_that_cannot_be_followed_is_said_with_the_mark() {
    let mut w = Window::new().await;
    w.add("desk", w.setup(), 0);
    w.store().choose(&w.setup(), "gone").unwrap();
    w.open().await;
    assert_eq!(w.marked(), ["desk"]);
    let notices = w.listing().notices;
    assert!(notices[0].contains("`gone`"), "{notices:?}");
}

#[tokio::test]
async fn profiles_are_listed_without_a_mark_when_the_display_cannot_be_read() {
    let mut w = Window::new().await;
    w.add("desk", w.setup(), 0);
    let mut session = harness().session;
    session.store_root = w.session().store_root.clone();
    session.connect = Box::new(|| anyhow::bail!("no display"));
    w.session = Ok(Arc::new(session));

    w.open().await;

    let listing = w.listing();
    assert_eq!(listing.profiles, [row("desk", false, false)]);
    assert_eq!(
        listing.notices,
        ["cannot tell the current setup: no display"]
    );
}

#[tokio::test]
async fn a_rename_moves_the_file_the_snapshot_and_the_mark() {
    let mut w = Window::new().await;
    w.add("desk", w.setup(), 0);
    w.record("desk");
    w.store().choose(&w.setup(), "desk").unwrap();
    w.open().await;

    w.list(List::Rename("desk".to_owned())).await;
    w.list(List::Name("home".to_owned())).await;
    w.list(List::Accept).await;

    assert_eq!(w.names(), ["home"]);
    assert_eq!(w.marked(), ["home"]);
    assert_eq!(w.recorded("home").as_deref(), Some("desk"));
    assert_eq!(w.recorded("desk"), None);
    assert_eq!(w.app.profiles().prompt(), None);
    assert!(w.h.display.applied().is_empty());
}

#[tokio::test]
async fn a_name_that_is_taken_is_refused_and_asked_again() {
    for duplicate in [false, true] {
        let mut w = Window::new().await;
        w.add("desk", w.setup(), 0);
        w.add("work", w.setup(), 100);
        let before = [w.file("desk"), w.file("work")];
        w.open().await;

        w.list(if duplicate {
            List::Duplicate("desk".to_owned())
        } else {
            List::Rename("desk".to_owned())
        })
        .await;
        w.list(List::Name("work".to_owned())).await;
        w.list(List::Accept).await;

        assert_eq!([w.file("desk"), w.file("work")], before);
        assert_eq!(w.app.profiles().notes(), ["`work` already exists"]);
        assert!(w.app.profiles().prompt().is_some());
    }
}

#[tokio::test]
async fn a_duplicate_is_offered_a_free_name_and_gets_a_snapshot() {
    let mut w = Window::new().await;
    w.add("desk", w.setup(), 0);
    w.add("desk-2", w.setup(), 0);
    w.record("desk");
    w.open().await;

    w.list(List::Duplicate("desk".to_owned())).await;
    let offered = Prompt::Duplicate {
        from: "desk".to_owned(),
        to: "desk-3".to_owned(),
    };
    assert_eq!(w.app.profiles().prompt(), Some(&offered));
    w.list(List::Accept).await;

    assert_eq!(w.names(), ["desk", "desk-2", "desk-3"]);
    assert_eq!(w.marked(), ["desk"]);
    assert_eq!(w.recorded("desk-3").as_deref(), Some("desk"));
    assert_eq!(w.recorded("desk").as_deref(), Some("desk"));
}

#[tokio::test]
async fn deleting_the_profile_on_screen_asks_first_and_applies_nothing() {
    let mut w = Window::new().await;
    w.add("desk", w.setup(), 0);
    w.add("work", w.setup(), 100);
    w.record("desk");
    w.store().choose(&w.setup(), "desk").unwrap();
    w.open().await;

    w.list(List::Delete("desk".to_owned())).await;
    assert_eq!(w.names(), ["desk", "work"], "not before it is confirmed");
    w.list(List::Cancel).await;
    w.list(List::Accept).await;
    assert_eq!(w.names(), ["desk", "work"], "nothing is asked any more");

    w.list(List::Delete("desk".to_owned())).await;
    w.list(List::Accept).await;

    assert_eq!(w.names(), ["work"]);
    assert_eq!(w.marked(), ["work"]);
    assert_eq!(w.recorded("desk"), None);
    assert_eq!(
        w.app.profiles().notes(),
        ["`desk` was the profile of its setup; `work` is used for that setup now."]
    );
    assert!(w.h.display.applied().is_empty());
    assert_eq!(w.shown_at(), 0);
}

#[tokio::test]
async fn a_profile_applied_from_the_list_is_tried_and_when_kept_chosen_not_rewritten() {
    let mut w = Window::new().await;
    w.add("desk", w.setup(), 0);
    w.add("work", w.setup(), 100);
    w.store().choose(&w.setup(), "desk").unwrap();
    let before = [w.file("desk"), w.file("work")];
    w.open().await;

    w.try_out(Entry::Profile("work".to_owned()), Ask::Keep)
        .await;

    assert_eq!(w.shown_at(), 100);
    assert_eq!([w.file("desk"), w.file("work")], before);
    // The list was read again.
    assert_eq!(w.marked(), ["work"]);
    assert!(w.app.listing());
}

#[tokio::test]
async fn what_keeping_another_setups_profile_replaces_is_said_before_apply_and_keep() {
    let mut w = Window::new().await;
    w.add("desk", w.setup(), 0);
    w.add("travel", Fingerprint::new("elsewhere"), 100);
    w.open().await;

    let entry = Entry::Profile("travel".to_owned());
    let said = "keeping it replaces the profile `desk`";
    assert_eq!(w.app.profiles().keep_note(&entry), Some(said));
    assert_eq!(
        w.app.profiles().keep_note(&Entry::Layout("any".to_owned())),
        Some(said)
    );
    // One of this setup is only chosen.
    let own = Entry::Profile("desk".to_owned());
    assert_eq!(w.app.profiles().keep_note(&own), None);

    let effect = w.app.update(Message::Profiles(List::Apply(entry)));
    let task = perform(effect, &w.session);
    let mut updates = iced_runtime::task::into_stream(task).unwrap();
    let Some(Action::Output(started)) = updates.next().await else {
        panic!("no answer to the trial");
    };
    let effect = w.app.update(started);
    w.run(effect).await;
    let line = format!("Before you choose: {said}.");
    assert!(w.app.notes().contains(&line), "{:?}", w.app.notes());

    w.send(Message::Ask(Ask::Keep)).await;
    let Some(Action::Output(ended)) = updates.next().await else {
        panic!("no end of the trial");
    };
    w.send(ended).await;
    assert!(!w.app.notes().contains(&line), "{:?}", w.app.notes());
    let desk = w.store().profiles().load("desk").unwrap().value;
    assert_eq!(desk.layout, w.layout_at(100), "what was announced happened");
}

#[tokio::test]
async fn the_rows_say_what_keeping_replaces() {
    let mut w = Window::new().await;
    w.add("desk", w.setup(), 0);
    w.add("travel", Fingerprint::new("elsewhere"), 100);
    w.open().await;

    let listing = w.listing();
    let notes: Vec<(&str, Option<String>)> = listing
        .profiles
        .iter()
        .map(|row| (row.name.as_str(), w.app.profiles().row_note(row)))
        .collect();
    assert_eq!(
        notes,
        [
            ("desk", Some("matches the current setup".to_owned())),
            (
                "travel",
                Some("keeping it replaces the profile `desk`".to_owned())
            ),
        ]
    );
    // The list shows each name with its note.
    let shown = Shown::of(&w.app, WINDOW);
    for text in [
        "desk",
        "In use",
        "matches the current setup",
        "travel",
        "keeping it replaces the profile `desk`",
    ] {
        assert!(shown.has(text), "{text:?} in {:?}", shown.texts());
    }
}

#[tokio::test]
async fn the_list_is_read_again_when_a_trial_starts_from_it() {
    let mut w = Window::new().await;
    w.add("desk", w.setup(), 0);
    w.add("travel", Fingerprint::new("elsewhere"), 100);
    w.open().await;
    // What keeping replaces is another profile by now.
    w.store().profiles().rename("desk", "office").unwrap();

    let entry = Entry::Profile("travel".to_owned());
    let effect = w.app.update(Message::Profiles(List::Apply(entry)));
    let task = perform(effect, &w.session);
    let mut updates = iced_runtime::task::into_stream(task).unwrap();
    let Some(Action::Output(started)) = updates.next().await else {
        panic!("no answer to the trial");
    };
    let effect = w.app.update(started);
    w.run(effect).await;

    let line = "Before you choose: keeping it replaces the profile `office`.".to_owned();
    assert!(w.app.notes().contains(&line), "{:?}", w.app.notes());

    w.send(Message::Ask(Ask::TakeBack)).await;
    let Some(Action::Output(ended)) = updates.next().await else {
        panic!("no end of the trial");
    };
    w.send(ended).await;
}

#[tokio::test]
async fn the_question_about_a_profile_that_is_gone_is_dropped() {
    let mut w = Window::new().await;
    w.add("desk", w.setup(), 0);
    w.add("work", w.setup(), 100);
    w.open().await;
    w.list(List::Delete("work".to_owned())).await;
    assert!(w.app.profiles().prompt().is_some());

    w.store().profiles().delete("work").unwrap();
    let listing = crate::profiles::list(w.session()).map_err(|e| e.to_string());
    w.send(Message::Listed(listing)).await;

    assert_eq!(w.app.profiles().prompt(), None);
}

#[tokio::test]
async fn a_profile_applied_from_the_list_and_taken_back_changes_nothing() {
    let mut w = Window::new().await;
    w.add("desk", w.setup(), 0);
    w.add("work", w.setup(), 100);
    w.store().choose(&w.setup(), "desk").unwrap();
    w.open().await;

    w.try_out(Entry::Profile("work".to_owned()), Ask::TakeBack)
        .await;

    assert_eq!(w.shown_at(), 0);
    assert_eq!(w.marked(), ["desk"]);
}

#[tokio::test]
async fn an_unbound_layout_applied_from_the_list_is_tried_and_saved_for_the_setup() {
    let mut w = Window::new().await;
    let layout = UnboundLayout {
        name: "imported".to_owned(),
        layout: w.layout_at(100),
    };
    w.store().layouts().create(layout).unwrap();
    w.open().await;

    w.try_out(Entry::Layout("imported".to_owned()), Ask::Keep)
        .await;

    assert_eq!(w.shown_at(), 100);
    assert_eq!(w.marked().len(), 1, "the setup has a profile now");
}

#[tokio::test]
async fn when_the_monitors_changed_the_list_is_read_again() {
    let mut w = Window::new().await;
    w.open().await;
    let effect = w
        .app
        .update(Message::Trial(Update::SetupChanged(Vec::new())));
    assert!(matches!(effect, Effect::List), "{effect:?}");
}

#[tokio::test]
async fn while_a_trial_runs_or_without_monitors_the_list_does_nothing() {
    let mut w = Window::new().await;
    w.add("desk", w.setup(), 0);
    w.open().await;
    let work = Entry::Profile("desk".to_owned());

    assert!(matches!(w.app.update(Message::Apply), Effect::Start { .. }));
    for message in [List::Delete("desk".to_owned()), List::Apply(work.clone())] {
        let effect = w.app.update(Message::Profiles(message));
        assert!(matches!(effect, Effect::Nothing), "{effect:?}");
    }
    assert_eq!(w.app.profiles().prompt(), None);

    let mut unread = started();
    let effect = unread.update(Message::Profiles(List::Apply(work)));
    assert!(matches!(effect, Effect::Nothing), "{effect:?}");
}

#[tokio::test]
async fn while_a_profile_is_changed_nothing_else_starts_and_closing_waits() {
    let mut w = Window::new().await;
    w.add("desk", w.setup(), 0);
    w.open().await;
    w.list(List::Delete("desk".to_owned())).await;
    let change = w.app.update(Message::Profiles(List::Accept));
    assert!(
        matches!(&change, Effect::Change(Change::Delete(name)) if name == "desk"),
        "{change:?}"
    );

    for message in [
        Message::Apply,
        Message::Profiles(List::Accept),
        Message::Profiles(List::Apply(Entry::Profile("desk".to_owned()))),
        Message::CloseRequested,
    ] {
        let effect = w.app.update(message);
        assert!(matches!(effect, Effect::Nothing), "{effect:?}");
    }

    w.run(change).await;
    assert!(w.exited, "closed once the change was made");
}

#[tokio::test]
async fn escape_drops_the_question_and_then_leaves_the_list() {
    let mut w = Window::new().await;
    w.add("desk", w.setup(), 0);
    w.open().await;
    w.list(List::Rename("desk".to_owned())).await;

    w.send(Message::Escape).await;
    assert_eq!(w.app.profiles().prompt(), None);
    assert!(w.app.listing());
    w.send(Message::Escape).await;
    assert!(!w.app.listing());
}

#[tokio::test]
async fn the_buttons_of_the_window_reach_the_list() {
    let mut w = Window::new().await;
    w.add("desk", w.setup(), 0);
    click_text(&mut w.app, "Profiles…");
    assert!(w.app.listing());
    w.run(Effect::List).await;

    click_text(&mut w.app, "Rename");
    assert!(matches!(
        w.app.profiles().prompt(),
        Some(Prompt::Rename { .. })
    ));
    click_text(&mut w.app, "Duplicate");
    assert!(matches!(
        w.app.profiles().prompt(),
        Some(Prompt::Duplicate { .. })
    ));
    click_text(&mut w.app, "Delete");
    assert!(matches!(w.app.profiles().prompt(), Some(Prompt::Delete(_))));
    click_text(&mut w.app, "Apply");
    assert!(matches!(w.app.trial(), super::super::Trial::Starting));
    click_text(&mut w.app, "Back to the editor");
    assert!(!w.app.listing());
}

#[tokio::test]
async fn in_the_list_only_the_profile_in_use_has_an_apply_that_stands_out() {
    let mut w = Window::new().await;
    // Listed by name: another setup's, the one in use, one more of this setup, a layout.
    w.add("a-elsewhere", Fingerprint::new("elsewhere"), 100);
    w.add("desk", w.setup(), 0);
    w.add("work", w.setup(), 0);
    w.store()
        .layouts()
        .create(UnboundLayout {
            name: "script".to_owned(),
            layout: w.layout_at(0),
        })
        .unwrap();
    w.record("desk");
    w.open().await;
    assert_eq!(w.marked(), ["desk"]);

    let normal = super::arrangement::fill_of(&w.app, "Rename");
    let fills: Vec<[u8; 3]> = Shown::of(&w.app, WINDOW)
        .texts
        .iter()
        .filter(|(text, _)| text == "Apply")
        .map(|(_, at)| super::arrangement::fill_left_of(&w.app, *at))
        .collect();
    assert_eq!(fills.len(), 4);
    assert_ne!(fills[1], normal);
    assert_eq!([fills[0], fills[2], fills[3]], [normal; 3]);
}

#[tokio::test]
async fn in_the_list_delete_is_apart_at_every_size() {
    let mut w = Window::new().await;
    w.add("desk", w.setup(), 0);
    let long = "a-profile-with-a-very-long-name-".repeat(4);
    w.add(&long, Fingerprint::new("elsewhere"), 100);
    w.open().await;
    for size in [
        WINDOW,
        iced::Size::new(640.0, 480.0),
        iced::Size::new(427.0, 320.0),
    ] {
        let shown = Shown::of(&w.app, size);
        let buttons = ["Apply", "Rename", "Duplicate", "Delete"].map(|label| shown.text(label));
        for button in buttons {
            assert!(
                button.width > 10.0 && button.x + button.width <= size.width,
                "{size:?}"
            );
        }
        let [_, rename, duplicate, delete] = buttons;
        let between = |a: Rectangle, b: Rectangle| b.x - (a.x + a.width);
        assert!(
            between(duplicate, delete) > between(rename, duplicate) + style::PAD,
            "{size:?}: {buttons:?}"
        );
    }
}
