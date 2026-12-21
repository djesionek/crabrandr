//! ARandR import and export in the window (R-GUI-5): through the view, the update function
//! and the tasks it asks for, on a fake display and a private directory.

use std::{fs, os::unix::fs::symlink, path::PathBuf};

use crabrandr_core::{
    arandr::parse_script, backend::DisplayBackend, recovery::current_layout, store::ProfileStore,
};

use super::*;
use crate::{
    scripts::{Item, Kind, Message as Script},
    session::tests::Harness,
};

/// Matches the harness's one monitor, on `DP-1`; line 3 is not understood.
const SCRIPT: &str = "#!/bin/sh\n\
    xrandr --output DP-1 --mode 1920x1080 --pos 100x0 --rotate normal\n\
    notify-send done\n";

// Where the parts of the dialog lie in the window.
const ACCEPT: [usize; 3] = [0, 7, 0];
const EXPORT_ACCEPT: [usize; 3] = [0, 5, 0];
const REPLACE: [usize; 2] = [0, 6];

struct Window {
    h: Harness,
    session: Result<Arc<Session>, String>,
    app: App,
    exited: bool,
}

impl Window {
    fn new() -> Self {
        let h = harness();
        let display = h.display.clone();
        let session = Ok(Arc::new(Session {
            socket: h.session.socket.clone(),
            store_root: h.session.store_root.clone(),
            state_dir: h.session.state_dir.clone(),
            home: h.session.home.clone(),
            settings: h.session.settings.clone(),
            hooks: h.session.hooks.clone(),
            connect: Box::new(move || Ok(Box::new(display.backend()))),
            lid: Box::new(|| None),
            // Neither import nor export runs a hook.
            runner: Box::new(|| panic!("a hook was to be run")),
        }));
        let mut app = App::new(&session);
        app.update(Message::Loaded(Ok(vec![monitor("DP-1", 0)])));
        Self {
            h,
            session,
            app,
            exited: false,
        }
    }

    fn session(&self) -> &Session {
        self.session.as_ref().unwrap()
    }

    /// `~/.screenlayout`.
    fn folder(&self) -> PathBuf {
        self.h.dir.path().join("home/.screenlayout")
    }

    fn write(&self, name: &str, text: &str) {
        fs::create_dir_all(self.folder()).unwrap();
        fs::write(self.folder().join(name), text).unwrap();
    }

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

    async fn script(&mut self, message: Script) {
        self.send(Message::Scripts(message)).await;
    }

    async fn open(&mut self, kind: Kind) {
        self.send(Message::ShowScripts(kind)).await;
    }

    /// A click in the window, and everything it asks for.
    async fn press(&mut self, path: &[usize]) {
        let at = bounds_of(&self.app, path).center();
        let button = mouse::Button::Left;
        let mut messages = Vec::new();
        let mut renderer = renderer();
        let mut cache = Cache::new();
        for event in [
            mouse::Event::ButtonPressed(button),
            mouse::Event::ButtonReleased(button),
        ] {
            let mut window = UserInterface::build(self.app.view(), WINDOW, cache, &mut renderer);
            let _ = window.update(
                &[iced::Event::Mouse(event)],
                mouse::Cursor::Available(at),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            cache = window.into_cache();
        }
        for message in messages {
            self.send(message).await;
        }
    }

    fn notes(&self) -> &[String] {
        self.app.scripts().notes()
    }

    fn store(&self) -> ProfileStore {
        ProfileStore::new(&self.session().store_root)
    }

    /// Where the profiles put their monitor, by name.
    fn profiles(&self) -> Vec<(String, i32)> {
        let listed = self.store().profiles().list().unwrap();
        listed
            .items
            .into_iter()
            .map(|p| (p.value.name, x_of(&p.value.layout)))
            .collect()
    }

    fn layouts(&self) -> Vec<String> {
        let listed = self.store().layouts().list().unwrap();
        listed.items.into_iter().map(|l| l.value.name).collect()
    }
}

fn x_of(layout: &crabrandr_core::model::Layout) -> i32 {
    let config = layout.outputs.values().next().unwrap();
    config.settings().unwrap().position.x
}

#[tokio::test]
async fn an_import_from_the_window_shows_the_parser_warnings() {
    let mut w = Window::new();
    w.write("desk.sh", SCRIPT);

    // The "Import script…" button, the script in the list, the Import button.
    w.press(&[4, 2]).await;
    assert_eq!(w.app.scripts().kind(), Some(Kind::Import));
    assert_eq!(w.app.scripts().folder(), w.folder());
    w.press(&[0, 3, 0, 0]).await;
    assert_eq!(w.app.scripts().path(), "desk.sh");
    w.press(&ACCEPT).await;

    assert_eq!(w.app.dialog(), None);
    assert_eq!(w.notes().len(), 2, "{:?}", w.notes());
    assert!(w.notes()[0].contains("new profile"), "{:?}", w.notes());
    assert!(
        w.notes()[1].starts_with("Warning: line 3: "),
        "{:?}",
        w.notes()
    );
    let profiles = w.profiles();
    assert_eq!(profiles.len(), 1, "{profiles:?}");
    assert_eq!(profiles[0].1, 100);
    assert_eq!(
        w.h.display.backend().query().unwrap()[0]
            .current
            .settings()
            .unwrap()
            .position
            .x,
        0,
        "importing does not touch the screen"
    );
}

#[tokio::test]
async fn an_import_replaces_a_profile_only_when_the_box_is_ticked_and_only_once() {
    let mut w = Window::new();
    w.write("first.sh", SCRIPT);
    w.write("second.sh", &SCRIPT.replace("100x0", "200x0"));
    w.open(Kind::Import).await;
    w.script(Script::Script("first.sh".to_owned())).await;
    w.script(Script::Accept).await;
    let kept = w.profiles();

    w.script(Script::Script("second.sh".to_owned())).await;
    w.script(Script::Accept).await;
    assert_eq!(w.profiles(), kept);
    assert_eq!(w.layouts(), ["second"]);
    assert!(w.notes()[0].contains("tick \"Replace\""), "{:?}", w.notes());

    w.script(Script::Name("typed".to_owned())).await;
    w.press(&REPLACE).await;
    assert!(w.app.scripts().replace());
    w.press(&ACCEPT).await;
    assert_eq!(w.app.dialog(), None, "the typed name is dropped");
    assert_eq!(w.profiles(), [(kept[0].0.clone(), 200)]);
    assert!(!w.app.scripts().replace(), "asked for anew each time");
}

#[tokio::test]
async fn a_typed_name_names_the_layout_and_a_taken_one_is_refused() {
    let mut w = Window::new();
    w.write("other.sh", "xrandr --output HDMI-9 --mode 800x600\n");
    w.open(Kind::Import).await;
    w.script(Script::Script("other.sh".to_owned())).await;
    w.script(Script::Name("away".to_owned())).await;
    w.script(Script::Accept).await;
    assert_eq!(w.layouts(), ["away"]);
    assert!(w.notes()[0].contains("HDMI-9"), "{:?}", w.notes());

    w.script(Script::Accept).await;
    let dialog = w.app.dialog().unwrap();
    assert_eq!(dialog.title, "Not imported");
    assert!(dialog.lines[0].contains("exists already"), "{dialog:?}");
    assert_eq!(w.layouts(), ["away"]);
}

#[tokio::test]
async fn a_script_that_turns_nothing_on_is_refused_with_every_warning() {
    let mut w = Window::new();
    w.write("off.sh", "echo one\necho two\nxrandr --output DP-1 --off\n");
    w.open(Kind::Import).await;
    w.script(Script::Script("off.sh".to_owned())).await;
    w.script(Script::Accept).await;

    assert_eq!(w.app.dialog().unwrap().title, "Not imported");
    assert_eq!(w.notes().len(), 2, "{:?}", w.notes());
    assert!(w.notes()[1].starts_with("Warning: line 2: "));
    assert!(w.profiles().is_empty() && w.layouts().is_empty());
}

#[tokio::test]
async fn an_export_writes_the_screen_as_a_script_arandr_opens() {
    let mut w = Window::new();
    // Not what is on screen: edits that were not applied are not exported.
    w.app
        .update(Message::Loaded(Ok(vec![monitor("DP-1", 500)])));

    w.press(&[4, 3]).await;
    assert_eq!(w.app.scripts().kind(), Some(Kind::Export));
    w.script(Script::Path("mine".to_owned())).await;
    w.press(&EXPORT_ACCEPT).await;

    // ARandR's folder did not exist; its `*.sh` filter needs the ending.
    let file = w.folder().join("mine.sh");
    assert_eq!(w.app.dialog(), None);
    assert!(w.notes()[0].contains("mine.sh"), "{:?}", w.notes());
    let script = fs::read_to_string(&file).unwrap();
    assert!(script.starts_with("#!/bin/sh\nxrandr "), "{script}");
    let parsed = parse_script(&script);
    assert!(parsed.warnings.is_empty());
    let outputs = w.h.display.backend().query().unwrap();
    assert_eq!(parsed.layout, current_layout(&outputs));
    let mode = fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o100, 0o100, "{mode:o}");
}

#[tokio::test]
async fn an_export_never_overwrites_a_file_or_a_link() {
    let mut w = Window::new();
    w.write("kept.sh", "mine\n");
    symlink(w.folder().join("gone"), w.folder().join("link.sh")).unwrap();
    w.open(Kind::Export).await;
    for name in ["kept.sh", "link.sh"] {
        w.script(Script::Path(name.to_owned())).await;
        w.script(Script::Accept).await;
        let dialog = w.app.dialog().unwrap();
        assert_eq!(dialog.title, "Not exported");
        assert!(dialog.lines[0].contains("exists already"), "{dialog:?}");
        w.send(Message::Dismiss).await;
    }
    let kept = fs::read_to_string(w.folder().join("kept.sh")).unwrap();
    assert_eq!(kept, "mine\n");
    assert!(!w.folder().join("gone").exists());
}

#[tokio::test]
async fn the_dialog_lists_folders_and_scripts_and_takes_typed_paths() {
    let mut w = Window::new();
    let home = w.h.dir.path().join("home");
    w.write("b.sh", SCRIPT);
    w.write("a.sh", SCRIPT);
    w.write("notes.txt", "");
    fs::create_dir(w.folder().join("old")).unwrap();
    fs::create_dir(w.folder().join(".hidden")).unwrap();
    let items = |w: &Window| w.app.scripts().items().unwrap().clone().unwrap();
    let script = |name: &str| Item::Script(name.to_owned());

    w.open(Kind::Import).await;
    let old = Item::Folder("old".to_owned());
    assert_eq!(items(&w), [old, script("a.sh"), script("b.sh")]);

    // A chosen file does not follow to another folder.
    w.script(Script::Script("a.sh".to_owned())).await;
    w.script(Script::Up).await;
    assert_eq!(w.app.scripts().folder(), home);
    assert_eq!(w.app.scripts().path(), "");

    w.script(Script::Path("~/.screenlayout/b.sh".to_owned()))
        .await;
    w.script(Script::Accept).await;
    assert_eq!(w.app.dialog(), None);
    assert!(w.notes()[0].contains("new profile"), "{:?}", w.notes());

    // Somewhere else than ARandR's folder, a missing folder is not created.
    w.open(Kind::Export).await;
    w.script(Script::Path("no/such.sh".to_owned())).await;
    w.script(Script::Accept).await;
    assert_eq!(w.app.dialog().unwrap().title, "Not exported");
    assert!(!home.join("no").exists());
}

#[tokio::test]
async fn an_import_under_way_is_finished_before_the_window_closes() {
    let mut w = Window::new();
    w.write("desk.sh", SCRIPT);
    w.open(Kind::Import).await;
    w.script(Script::Script("desk.sh".to_owned())).await;
    let import = w.app.update(Message::Scripts(Script::Accept));

    assert!(matches!(
        w.app.update(Message::CloseRequested),
        Effect::Nothing
    ));
    w.app.update(Message::Escape);
    assert_eq!(w.app.scripts().kind(), Some(Kind::Import));
    w.run(import).await;

    assert!(w.exited);
    assert_eq!(w.profiles().len(), 1);
}

#[tokio::test]
async fn escape_leaves_the_dialog_and_a_trial_keeps_it_from_opening() {
    let mut w = Window::new();
    w.open(Kind::Export).await;
    w.send(Message::Escape).await;
    assert_eq!(w.app.scripts().kind(), None);

    assert!(matches!(w.app.update(Message::Apply), Effect::Start { .. }));
    w.open(Kind::Import).await;
    assert_eq!(w.app.scripts().kind(), None);
}

#[tokio::test]
async fn without_a_session_the_dialog_says_why() {
    let session = Err("no session".to_owned());
    let mut app = App::new(&session);
    let effect = app.update(Message::ShowScripts(Kind::Import));
    let mut actions = iced_runtime::task::into_stream(perform(effect, &session)).unwrap();
    let Some(Action::Output(message)) = actions.next().await else {
        panic!("no answer");
    };
    app.update(message);
    assert_eq!(app.scripts().items(), Some(&Err("no session".to_owned())));
}
