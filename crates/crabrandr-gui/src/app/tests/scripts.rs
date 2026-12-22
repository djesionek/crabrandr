//! ARandR import and export in the window (R-GUI-5): through the view, the update function
//! and the tasks it asks for, on a fake display and a private directory.

use std::{
    ffi::OsStr,
    fs,
    os::unix::{ffi::OsStrExt, fs::symlink},
    path::PathBuf,
};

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

/// A script the parser has nothing to say about.
const PLAIN: &str = "xrandr --output DP-1 --mode 1920x1080 --pos 0x0 --primary\n";

// Where the parts of the dialog lie in the window.
const ACCEPT: [usize; 2] = [7, 0];
const EXPORT_ACCEPT: [usize; 2] = [5, 0];
const REPLACE: [usize; 1] = [6];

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
            gui_scale: None,
            tray_icon_color: crabrandr_core::config::DEFAULT_TRAY_ICON_COLOR,
            hooks: h.session.hooks.clone(),
            connect: Box::new(move || Ok(Box::new(display.backend()))),
            lid: Box::new(|| None),
            // Neither import nor export runs a hook.
            runner: Box::new(|| panic!("a hook was to be run")),
            watcher: Box::new(|| panic!("a trial was to be started")),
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
        self.press_at(bounds_of(&self.app, path).center()).await;
    }

    async fn press_text(&mut self, label: &str) {
        let at = Shown::of(&self.app, WINDOW).text(label).center();
        self.press_at(at).await;
    }

    async fn press_at(&mut self, at: iced::Point) {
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
    w.press_text("Import script…").await;
    assert_eq!(w.app.scripts().kind(), Some(Kind::Import));
    assert_eq!(w.app.scripts().folder(), w.folder());
    w.press(&[3, 0, 0, 0, 0]).await;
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
    // The top bar names it.
    assert_eq!(w.app.profile_line(), profiles[0].0);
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

    w.press_text("Export script…").await;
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
    let items = |w: &Window| w.app.scripts().listing().unwrap().clone().unwrap().items;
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
    w.write("desk.sh", PLAIN);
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
async fn an_import_with_warnings_keeps_a_window_asked_to_close() {
    let mut w = Window::new();
    w.write("desk.sh", SCRIPT);
    w.open(Kind::Import).await;
    w.script(Script::Script("desk.sh".to_owned())).await;
    let import = w.app.update(Message::Scripts(Script::Accept));
    assert!(matches!(
        w.app.update(Message::CloseRequested),
        Effect::Nothing
    ));
    w.run(import).await;

    assert!(!w.exited, "the warnings were not seen");
    assert!(w.app.scripts().has_warnings());
    assert!(w.notes().iter().any(|n| n.starts_with("Warning: ")));
    assert_eq!(w.profiles().len(), 1);
    // Asked anew, the window closes.
    assert!(matches!(
        w.app.update(Message::CloseRequested),
        Effect::Exit
    ));
}

#[tokio::test]
async fn an_import_without_warnings_closes_a_window_asked_to_close() {
    let mut w = Window::new();
    w.write("plain.sh", PLAIN);
    w.open(Kind::Import).await;
    w.script(Script::Script("plain.sh".to_owned())).await;
    let import = w.app.update(Message::Scripts(Script::Accept));
    w.app.update(Message::CloseRequested);
    w.run(import).await;
    assert!(!w.app.scripts().has_warnings(), "{:?}", w.notes());
    assert!(w.exited);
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
    assert_eq!(app.scripts().listing(), Some(&Err("no session".to_owned())));
}

#[tokio::test]
async fn an_import_of_a_pipe_is_refused_instead_of_waiting_for_it() {
    let mut w = Window::new();
    fs::create_dir_all(w.folder()).unwrap();
    let pipe = w.folder().join("pipe.sh");
    rustix::fs::mkfifoat(rustix::fs::CWD, &pipe, rustix::fs::Mode::RWXU).unwrap();
    // Feeds whoever opens the pipe, so that reading it fails the test rather than hanging it.
    let fed = pipe.clone();
    std::thread::spawn(move || fs::write(fed, SCRIPT));

    w.open(Kind::Import).await;
    w.script(Script::Path("pipe.sh".to_owned())).await;
    w.script(Script::Accept).await;

    let dialog = w.app.dialog().unwrap();
    assert!(dialog.lines[0].contains("is not a file"), "{dialog:?}");
    assert!(!w.app.scripts().working());
    assert!(w.profiles().is_empty() && w.layouts().is_empty());
}

#[tokio::test]
async fn an_export_needs_a_file_name() {
    let mut w = Window::new();
    fs::create_dir_all(w.folder().join("old")).unwrap();
    w.open(Kind::Export).await;
    for typed in [
        "old/",
        "~/.screenlayout/",
        "~",
        ".",
        "..",
        "old/.",
        "old/..",
        ".sh",
        "old/.sh",
        "..sh",
        " ",
        "   .sh",
        "old/  ",
        "old/ .sh",
    ] {
        w.script(Script::Path(typed.to_owned())).await;
        w.script(Script::Accept).await;
        let dialog = w.app.dialog().unwrap_or_else(|| panic!("{typed}: written"));
        assert_eq!(dialog.title, "Not exported");
        assert!(dialog.lines[0].contains("type a file name"), "{dialog:?}");
        w.send(Message::Dismiss).await;
    }
    let left: Vec<_> = fs::read_dir(w.folder()).unwrap().collect();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(fs::read_dir(w.folder().join("old")).unwrap().count(), 0);
}

#[tokio::test]
async fn a_failed_import_keeps_a_window_asked_to_close_and_unticks_replace() {
    let mut w = Window::new();
    w.write("off.sh", "echo one\nxrandr --output DP-1 --off\n");
    w.open(Kind::Import).await;
    w.script(Script::Script("off.sh".to_owned())).await;
    w.script(Script::Replace(true)).await;
    let import = w.app.update(Message::Scripts(Script::Accept));
    w.app.update(Message::CloseRequested);
    w.app.update(Message::Tick(Instant::now() + CLOSE_WAIT));
    assert_eq!(w.app.dialog().unwrap().title, "Still waiting");
    w.run(import).await;

    assert!(!w.exited);
    let dialog = w.app.dialog().unwrap();
    assert_eq!(dialog.title, "Not imported");
    for line in STILL_SCRIPT {
        assert!(!dialog.lines.iter().any(|said| said == line), "{dialog:?}");
    }
    assert!(!w.notes().is_empty());
    assert!(!w.app.scripts().replace());
    // The window works again, and closes when asked anew.
    w.send(Message::Dismiss).await;
    let again = w.app.update(Message::Scripts(Script::Accept));
    assert!(matches!(again, Effect::Scripts(_)));
    w.run(again).await;
    assert!(matches!(
        w.app.update(Message::CloseRequested),
        Effect::Exit
    ));
}

#[tokio::test]
async fn the_list_of_another_folder_is_ignored() {
    let mut w = Window::new();
    w.write("desk.sh", SCRIPT);
    w.open(Kind::Import).await;
    let shown = w.app.scripts().listing().cloned();
    let stale = Script::Browsed(PathBuf::from("/left"), Err("stale".to_owned()));
    w.script(stale).await;
    assert_eq!(w.app.scripts().listing().cloned(), shown);
}

#[tokio::test]
async fn nothing_is_typed_during_an_import_nor_started_in_a_closing_window() {
    let mut w = Window::new();
    w.open(Kind::Import).await;
    w.script(Script::Path("first.sh".to_owned())).await;
    let _import = w.app.update(Message::Scripts(Script::Accept));
    w.app
        .update(Message::Scripts(Script::Path("second.sh".to_owned())));
    assert_eq!(w.app.scripts().path(), "first.sh");

    let mut w = Window::new();
    w.open(Kind::Import).await;
    w.script(Script::Path("first.sh".to_owned())).await;
    assert!(matches!(
        w.app.update(Message::CloseRequested),
        Effect::Exit
    ));
    let accept = w.app.update(Message::Scripts(Script::Accept));
    assert!(matches!(accept, Effect::Nothing));
}

#[tokio::test]
async fn an_import_that_hangs_does_not_keep_the_window_open() {
    let mut w = Window::new();
    w.open(Kind::Import).await;
    w.script(Script::Path("first.sh".to_owned())).await;
    // Never carried out, as one that waits for a display that does not answer.
    let _import = w.app.update(Message::Scripts(Script::Accept));
    assert!(matches!(
        w.app.update(Message::CloseRequested),
        Effect::Nothing
    ));

    w.app.update(Message::Tick(Instant::now() + CLOSE_WAIT));

    assert_eq!(w.app.dialog().unwrap().lines, STILL_SCRIPT);
    assert!(matches!(
        w.app.update(Message::CloseRequested),
        Effect::Abandon
    ));
}

#[test]
fn up_from_a_relative_folder_goes_to_the_folder_around_it() {
    let mut panel = crate::scripts::Panel::new(None);
    panel.open(Kind::Import);
    let around = std::env::current_dir()
        .unwrap()
        .parent()
        .unwrap()
        .to_owned();
    let effect = panel.update(Script::Up);
    assert_eq!(effect, crate::scripts::Effect::Browse(around));
}

#[tokio::test]
async fn entries_that_cannot_be_listed_are_mentioned() {
    let mut w = Window::new();
    fs::create_dir_all(w.folder()).unwrap();
    symlink("gone", w.folder().join("dangling.sh")).unwrap();
    fs::write(w.folder().join(OsStr::from_bytes(b"\xff.txt")), "").unwrap();
    w.open(Kind::Import).await;
    assert_eq!(
        w.app.scripts().list_notes(),
        ["No folders or scripts here."]
    );

    let unlisted = ["Some entries could not be listed."];
    let odd = w.folder().join(OsStr::from_bytes(b"\xff.sh"));
    fs::write(&odd, SCRIPT).unwrap();
    w.open(Kind::Import).await;
    assert_eq!(w.app.scripts().list_notes(), unlisted);

    fs::remove_file(odd).unwrap();
    symlink("loop.sh", w.folder().join("loop.sh")).unwrap();
    w.open(Kind::Import).await;
    assert_eq!(w.app.scripts().list_notes(), unlisted);
}

#[tokio::test]
async fn a_long_list_is_cut_and_says_by_how_much() {
    let mut w = Window::new();
    for n in 0..502 {
        w.write(&format!("{n:03}.sh"), "");
    }
    w.open(Kind::Import).await;
    let notes = w.app.scripts().list_notes();
    assert_eq!(notes, ["2 more not shown: type the path."]);
    // After the 500th script comes the note, a line of text lower than a button.
    let script = bounds_of(&w.app, &[3, 0, 0, 0, 499]);
    let after = bounds_of(&w.app, &[3, 0, 0, 0, 500]);
    assert!(after.height < script.height, "{after:?} {script:?}");
}

#[tokio::test]
async fn the_dialogs_write_the_home_directory_as_a_tilde() {
    let mut w = Window::new();
    let home = w.h.dir.path().join("home").display().to_string();
    w.write("desk.sh", PLAIN);
    w.open(Kind::Import).await;
    let shown = Shown::of(&w.app, WINDOW);
    assert!(shown.has("Folder: ~/.screenlayout"), "{:?}", shown.texts());

    w.script(Script::Path("~/gone.sh".to_owned())).await;
    w.script(Script::Accept).await;
    let why = w.app.dialog().unwrap().lines[0].clone();
    assert!(why.starts_with("cannot read ~/gone.sh: "), "{why}");
    assert!(!why.contains(&home), "{why}");
    w.send(Message::Dismiss).await;

    w.open(Kind::Export).await;
    w.script(Script::Path("now".to_owned())).await;
    w.script(Script::Accept).await;
    assert_eq!(w.notes(), ["Wrote the script to ~/.screenlayout/now.sh."]);

    // The home directory itself, and a folder that cannot be read.
    w.script(Script::Up).await;
    let shown = Shown::of(&w.app, WINDOW);
    assert!(shown.has("Folder: ~"), "{:?}", shown.texts());
    w.script(Script::Folder("missing".to_owned())).await;
    let error = w.app.scripts().listing().unwrap().clone().unwrap_err();
    assert!(
        error.starts_with("cannot read the folder ~/missing: "),
        "{error}"
    );
}

#[tokio::test]
async fn a_folder_beside_the_home_directory_is_not_written_as_a_tilde() {
    let mut w = Window::new();
    for name in ["home copy", "home (old)"] {
        let beside = w.h.dir.path().join(name);
        fs::create_dir_all(&beside).unwrap();
        let beside = beside.display().to_string();

        w.open(Kind::Import).await;
        w.script(Script::Path(format!("{beside}/gone.sh"))).await;
        w.script(Script::Accept).await;
        let why = w.app.dialog().unwrap().lines[0].clone();
        assert!(
            why.starts_with(&format!("cannot read {beside}/gone.sh: ")),
            "{why}"
        );
        w.send(Message::Dismiss).await;

        w.open(Kind::Export).await;
        w.script(Script::Path(format!("{beside}/now.sh"))).await;
        w.script(Script::Accept).await;
        assert_eq!(w.notes(), [format!("Wrote the script to {beside}/now.sh.")]);

        w.script(Script::Up).await;
        w.script(Script::Up).await;
        w.script(Script::Folder(format!("../{name}"))).await;
        let shown = Shown::of(&w.app, WINDOW);
        let folder = w.app.scripts().folder_shown();
        assert!(folder.ends_with(name), "{folder} {:?}", shown.texts());
        assert!(!folder.starts_with('~'), "{folder}");
    }
}
