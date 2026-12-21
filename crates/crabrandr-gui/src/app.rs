//! The window: its state, the messages that change it, and how it looks.
//!
//! The light or dark appearance follows the system's preference, which iced reads from the
//! desktop portal (`org.freedesktop.appearance color-scheme`) and reports on changes.
//! Without a preference the window is light.

use std::sync::Arc;

use iced::{
    Application, Element, Length, Program, Subscription, Task, Theme, system,
    theme::Mode as Appearance,
    widget::{column, container, text},
};

use crate::{
    chooser::blocking,
    editor::{self, Edit, Editor, Input, Monitor},
    session::{Mode, Session},
};

/// What the window knows about where applies go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Connection {
    Checking,
    Ready(Mode),
    /// The reason, one line.
    Failed(String),
}

#[derive(Debug, Clone)]
pub enum Message {
    /// The answer to [`probe`].
    Probed(Result<Mode, String>),
    /// The system's light or dark preference, at the start and on every change.
    AppearanceChanged(Appearance),
    /// The connected monitors, read at the start.
    Loaded(Result<Vec<Monitor>, String>),
    /// The pointer on the canvas.
    Canvas(Input),
    /// A choice of output or of one of its settings.
    Setting(Edit),
}

#[derive(Debug)]
pub struct App {
    connection: Connection,
    appearance: Appearance,
    editor: Editor,
    /// Why the monitors could not be read.
    unread: Option<String>,
}

impl App {
    /// The state at the start: with a session, waiting for [`probe`]; without one, showing
    /// why there is none.
    pub fn new(session: &Result<Arc<Session>, String>) -> Self {
        let connection = match session {
            Ok(_) => Connection::Checking,
            Err(error) => Connection::Failed(error.clone()),
        };
        Self {
            connection,
            appearance: Appearance::None,
            editor: Editor::default(),
            unread: None,
        }
    }

    pub fn update(&mut self, message: Message) {
        match message {
            Message::Probed(Ok(mode)) => self.connection = Connection::Ready(mode),
            Message::Probed(Err(error)) => self.connection = Connection::Failed(error),
            Message::AppearanceChanged(appearance) => self.appearance = appearance,
            Message::Loaded(Ok(monitors)) => self.editor.load(monitors),
            Message::Loaded(Err(error)) => self.unread = Some(error),
            Message::Canvas(input) => self.editor.update(input),
            Message::Setting(edit) => self.editor.edit(edit),
        }
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    pub fn editor(&self) -> &Editor {
        &self.editor
    }

    pub fn theme(&self) -> Theme {
        theme_of(self.appearance)
    }

    /// The line the window shows. The daemon is looked for once, so the line says when:
    /// one may start or stop later, and every apply looks again.
    pub fn status_line(&self) -> String {
        match &self.connection {
            Connection::Checking => "Looking for the crabrandr daemon…".to_owned(),
            Connection::Ready(Mode::Daemon) => {
                "At start, the crabrandr daemon was running.".to_owned()
            }
            Connection::Ready(Mode::Direct) => {
                "At start, no crabrandr daemon was running.".to_owned()
            }
            Connection::Failed(error) => error.clone(),
        }
    }

    /// The text under the canvas.
    pub fn notes(&self) -> Vec<String> {
        let mut notes: Vec<String> = self.unread.iter().cloned().collect();
        notes.extend(self.editor.notes());
        notes
    }

    fn view(&self) -> Element<'_, Message> {
        let notes = self.notes().into_iter().map(|note| text(note).into());
        let column = column![
            text(self.status_line()),
            text("Drag an output to move it. Hold Shift to place it without snapping."),
            self.editor.view().map(Message::Canvas),
            self.editor.panel().map(Message::Setting),
        ]
        .extend(notes)
        .spacing(8);
        container(column).padding(16).center(Length::Fill).into()
    }

    fn subscription(&self) -> Subscription<Message> {
        system::theme_changes().map(Message::AppearanceChanged)
    }
}

/// The theme for the system's preference; light without one.
pub(crate) fn theme_of(appearance: Appearance) -> Theme {
    match appearance {
        Appearance::Dark => Theme::Dark,
        Appearance::Light | Appearance::None => Theme::Light,
    }
}

/// Asks where applies go, on a thread of its own: a daemon that does not answer must not
/// freeze the window.
pub async fn probe(session: Arc<Session>) -> Result<Mode, String> {
    tokio::task::spawn_blocking(move || session.mode().map_err(|error| format!("{error:#}")))
        .await
        .unwrap_or_else(|error| Err(format!("cannot look for the daemon: {error}")))
}

/// The state at the start, and what is asked for at once: the system's light or dark
/// preference and, with a session, where applies go and what is connected.
fn boot(session: &Result<Arc<Session>, String>) -> (App, Task<Message>) {
    let appearance = system::theme().map(Message::AppearanceChanged);
    let asked = match session {
        Ok(session) => Task::batch([
            Task::perform(probe(Arc::clone(session)), Message::Probed),
            Task::perform(blocking(Arc::clone(session), editor::read), Message::Loaded),
        ]),
        Err(_) => Task::none(),
    };
    (App::new(session), Task::batch([appearance, asked]))
}

/// Everything iced is told about the window. Building it opens nothing, so the tests
/// check this wiring itself.
fn application(
    session: Result<Arc<Session>, String>,
) -> Application<impl Program<State = App, Message = Message, Theme = Theme>> {
    iced::application(move || boot(&session), App::update, App::view)
        .title("crabrandr")
        .theme(App::theme)
        .subscription(App::subscription)
}

/// Opens the window and runs until it is closed.
pub fn run(session: Result<Arc<Session>, String>) -> iced::Result {
    application(session).run()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use crabrandr_core::model::{
        ConnectorName, EdidHash, Mode as VideoMode, MonitorId, OutputConfig, OutputSettings,
        Position, Reflection, RefreshRate, RequestedMode, Rotation, Scale,
    };
    use iced::{Rectangle, futures::StreamExt, mouse, window};
    use iced_core::{clipboard, layout::Limits, widget::Tree};
    use iced_futures::{boxed_stream, subscription};
    use iced_runtime::{
        Action,
        user_interface::{Cache, UserInterface},
    };

    use super::*;
    use crate::session::tests::{fake_daemon, harness};

    fn started() -> App {
        App::new(&Ok(Arc::new(harness().session)))
    }

    /// Runs the boot tasks as iced's runtime would, answering a request for the system's
    /// preference with `system`; the messages they produce.
    async fn run_boot(task: Task<Message>, system: Appearance) -> Vec<Message> {
        let mut actions = iced_runtime::task::into_stream(task).expect("no boot task");
        let mut messages = Vec::new();
        while let Some(action) = actions.next().await {
            match action {
                Action::System(iced_runtime::system::Action::GetTheme(reply)) => {
                    reply.send(system).unwrap();
                }
                Action::Output(message) => messages.push(message),
                _ => panic!("unexpected boot action"),
            }
        }
        messages
    }

    #[tokio::test]
    async fn at_start_the_window_asks_for_the_preference_and_for_the_daemon() {
        let h = harness();
        fake_daemon(h.session.socket.as_deref().unwrap(), None);
        let program = application(Ok(Arc::new(h.session)));
        let (mut app, task) = program.boot();
        let window = window::Id::unique();
        assert_eq!(Program::theme(&program, &app, window), Some(Theme::Light));

        for message in run_boot(task, Appearance::Dark).await {
            let _ = program.update(&mut app, message);
        }

        assert_eq!(Program::theme(&program, &app, window), Some(Theme::Dark));
        assert_eq!(app.connection(), &Connection::Ready(Mode::Daemon));
    }

    #[tokio::test]
    async fn without_a_session_only_the_preference_is_asked_for() {
        let program = application(Err("no session".to_owned()));
        let (_, task) = program.boot();
        let messages = run_boot(task, Appearance::Dark).await;
        assert!(
            matches!(messages[..], [Message::AppearanceChanged(Appearance::Dark)]),
            "{messages:?}"
        );
    }

    #[tokio::test]
    async fn a_change_of_the_system_preference_changes_the_theme() {
        let program = application(Err("no session".to_owned()));
        let (mut app, _) = program.boot();
        let window = window::Id::unique();

        for (preference, theme) in [
            (Appearance::Dark, Theme::Dark),
            (Appearance::Light, Theme::Light),
        ] {
            // What the runtime does with an event: every recipe gets it as its input.
            let recipes = subscription::into_recipes(Program::subscription(&program, &app));
            let mut messages = Vec::new();
            for recipe in recipes {
                let event = subscription::Event::SystemThemeChanged(preference);
                let events = boxed_stream(iced::futures::stream::iter([event]));
                messages.extend(recipe.stream(events).collect::<Vec<_>>().await);
            }
            assert!(!messages.is_empty(), "nothing listens for {preference:?}");
            for message in messages {
                let _ = program.update(&mut app, message);
            }
            assert_eq!(Program::theme(&program, &app, window), Some(theme));
        }
    }

    const WINDOW: iced::Size = iced::Size::new(1024.0, 768.0);

    /// With a font iced bundles (dev-only `fira-sans` feature), so that the text takes the
    /// same room on every machine.
    fn renderer() -> iced::Renderer {
        iced::Renderer::new(iced::Font::with_name("Fira Sans"), iced::Pixels(16.0))
    }

    /// Where the canvas lies in the window.
    fn canvas_bounds(app: &App) -> Rectangle {
        let mut view = app.view();
        let mut tree = Tree::new(view.as_widget());
        let limits = Limits::new(iced::Size::ZERO, WINDOW);
        let node = view.as_widget_mut().layout(&mut tree, &renderer(), &limits);
        // The status, the hint, then the canvas.
        node.children()[0].children()[2].bounds()
    }

    fn monitor(connector: &str, x: i32) -> Monitor {
        let id = format!("{x:064x}");
        Monitor {
            connector: ConnectorName::new(connector),
            monitor: MonitorId::Edid(EdidHash::from_hex(&id).unwrap()),
            config: OutputConfig::Enabled(OutputSettings {
                mode: RequestedMode {
                    width: 1920,
                    height: 1080,
                    refresh: None,
                    interlaced: false,
                },
                position: Position { x, y: 0 },
                rotation: Default::default(),
                reflection: Default::default(),
                scale: Default::default(),
                primary: false,
            }),
            modes: vec![VideoMode {
                width: 1920,
                height: 1080,
                refresh: None,
                interlaced: false,
            }],
            preferred_mode: None,
            capabilities: None,
        }
    }

    #[tokio::test]
    async fn at_start_the_monitors_are_read() {
        let program = application(Ok(Arc::new(harness().session)));
        let (mut app, task) = program.boot();
        for message in run_boot(task, Appearance::Light).await {
            let _ = program.update(&mut app, message);
        }
        assert_eq!(app.editor().layout().outputs.len(), 1);
        assert!(app.notes().is_empty());
    }

    /// Through the view and the program, as the runtime does it: the pointer reaches the
    /// canvas widget, and what that publishes goes to the update function.
    #[test]
    fn a_drag_on_the_canvas_moves_that_output_and_changes_nothing_else() {
        let program = application(Err("no session".to_owned()));
        let (mut app, _) = program.boot();
        let monitors = vec![monitor("eDP-1", 0), monitor("DP-1", 1920)];
        let _ = program.update(&mut app, Message::Loaded(Ok(monitors.clone())));
        let loaded = app.editor().layout();
        let (status, notes) = (app.status_line(), app.notes());

        let bounds = canvas_bounds(&app);
        let size = (bounds.width.into(), bounds.height.into());
        let right = app.editor().scene(size).boxes[1].area;
        let from = bounds.position() + (right.center() - iced::Point::ORIGIN);
        // Down and left by its size: it ends below the other one.
        let to = from + iced::Vector::new(-right.width, right.height);
        let button = mouse::Button::Left;
        for (event, at) in [
            (mouse::Event::ButtonPressed(button), from),
            (mouse::Event::CursorMoved { position: to }, to),
            (mouse::Event::ButtonReleased(button), to),
        ] {
            let mut messages = Vec::new();
            let mut renderer = renderer();
            let mut window = UserInterface::build(app.view(), WINDOW, Cache::new(), &mut renderer);
            let _ = window.update(
                &[iced::Event::Mouse(event)],
                mouse::Cursor::Available(at),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            drop(window);
            for message in messages {
                let _ = program.update(&mut app, message);
            }
        }

        let mut expected = loaded;
        let moved = expected.outputs.get_mut(&monitors[1].monitor).unwrap();
        let OutputConfig::Enabled(settings) = moved else {
            panic!("{moved:?}");
        };
        settings.position = Position { x: 0, y: 1080 };
        assert_eq!(app.editor().layout(), expected);
        assert_eq!((app.status_line(), app.notes()), (status, notes));
    }

    /// Where a part of the settings lies in the window: `path` leads down from the column
    /// holding the status, the hint, the canvas and the settings.
    fn bounds_of(app: &App, path: &[usize]) -> Rectangle {
        let mut view = app.view();
        let mut tree = Tree::new(view.as_widget());
        let limits = Limits::new(iced::Size::ZERO, WINDOW);
        let node = view.as_widget_mut().layout(&mut tree, &renderer(), &limits);
        let mut node = &node.children()[0];
        let mut origin = node.bounds().position() - iced::Point::ORIGIN;
        for &child in path {
            node = &node.children()[child];
            origin += node.bounds().position() - iced::Point::ORIGIN;
        }
        Rectangle::new(iced::Point::ORIGIN + origin, node.bounds().size())
    }

    /// Hands events to the window as the runtime does, with the pointer at `at`, and the
    /// messages they produce to the update function.
    fn send(app: &mut App, events: &[iced::Event], at: iced::Point) {
        let mut messages = Vec::new();
        let mut renderer = renderer();
        let mut cache = Cache::new();
        for event in events {
            let mut window = UserInterface::build(app.view(), WINDOW, cache, &mut renderer);
            let _ = window.update(
                std::slice::from_ref(event),
                mouse::Cursor::Available(at),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            cache = window.into_cache();
        }
        for message in messages {
            app.update(message);
        }
    }

    fn click(app: &mut App, path: &[usize]) {
        let at = bounds_of(app, path).center();
        let button = mouse::Button::Left;
        send(
            app,
            &[
                iced::Event::Mouse(mouse::Event::ButtonPressed(button)),
                iced::Event::Mouse(mouse::Event::ButtonReleased(button)),
            ],
            at,
        );
    }

    fn configs(app: &App) -> Vec<OutputConfig> {
        let layout = app.editor().layout();
        layout.outputs.into_values().collect()
    }

    #[test]
    fn an_output_that_is_off_is_selected_and_turned_on_in_the_window() {
        let mut app = started();
        let mut off = monitor("DP-1", 1920);
        off.config = OutputConfig::Disabled;
        app.update(Message::Loaded(Ok(vec![monitor("eDP-1", 0), off])));
        // The panel's column: the outputs, then the settings; "Enabled" comes first there.
        let (second, enabled) = ([3, 0, 1], [3, 1, 0]);

        // The only one on: the box is there and does nothing.
        click(&mut app, &enabled);
        assert!(configs(&app)[0].is_enabled());

        click(&mut app, &second);
        click(&mut app, &enabled);
        let on = configs(&app);
        assert_eq!(
            on[1].settings().unwrap().position,
            Position { x: 1920, y: 0 }
        );
        click(&mut app, &enabled);
        assert!(!configs(&app)[1].is_enabled());
    }

    #[test]
    fn a_press_on_the_canvas_selects_that_output() {
        let mut app = started();
        app.update(Message::Loaded(Ok(vec![
            monitor("eDP-1", 0),
            monitor("DP-1", 1920),
        ])));
        let canvas = canvas_bounds(&app);
        let size = (canvas.width.into(), canvas.height.into());
        let right = app.editor().scene(size).boxes[1].area;
        let button = mouse::Button::Left;
        send(
            &mut app,
            &[
                iced::Event::Mouse(mouse::Event::ButtonPressed(button)),
                iced::Event::Mouse(mouse::Event::ButtonReleased(button)),
            ],
            canvas.position() + (right.center() - iced::Point::ORIGIN),
        );
        let scene = app.editor().scene(size);
        assert!(!scene.boxes[0].selected && scene.boxes[1].selected);

        // Its box in the panel turns it off, not the other one.
        click(&mut app, &[3, 1, 0]);
        assert_eq!(configs(&app)[0].settings().map(|s| s.position.x), Some(0));
        assert!(!configs(&app)[1].is_enabled());
    }

    /// Each list and the primary box, through the window: a list takes Ctrl and the wheel
    /// to step to the entry below.
    #[test]
    fn every_setting_in_the_window_reaches_the_selected_output() {
        let mut app = started();
        let mut only = monitor("eDP-1", 0);
        let mode = |width, height, hz: f64| VideoMode {
            width,
            height,
            refresh: Some(RefreshRate::from_hz(hz).unwrap()),
            interlaced: false,
        };
        only.modes = vec![
            mode(1920, 1080, 75.0),
            mode(1920, 1080, 60.0),
            mode(1280, 720, 60.0),
        ];
        let OutputConfig::Enabled(settings) = &mut only.config else {
            panic!();
        };
        settings.mode = mode(1920, 1080, 75.0).into();
        app.update(Message::Loaded(Ok(vec![only])));

        let step = |app: &mut App, item: usize| {
            // The named row: the name, then the list.
            let at = bounds_of(app, &[3, 1, item, 1]).center();
            send(
                app,
                &[
                    iced::Event::Keyboard(iced::keyboard::Event::ModifiersChanged(
                        iced::keyboard::Modifiers::COMMAND,
                    )),
                    iced::Event::Mouse(mouse::Event::WheelScrolled {
                        delta: mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 },
                    }),
                ],
                at,
            );
        };
        let settings = |app: &App| *configs(app)[0].settings().unwrap();

        step(&mut app, 2);
        assert_eq!(settings(&app).mode, mode(1920, 1080, 60.0).into());
        step(&mut app, 1);
        assert_eq!(settings(&app).mode, mode(1280, 720, 60.0).into());
        step(&mut app, 3);
        assert_eq!(settings(&app).rotation, Rotation::Left);
        step(&mut app, 4);
        assert_eq!(settings(&app).reflection, Reflection::X);
        step(&mut app, 5);
        assert_eq!(settings(&app).scale, Scale::uniform(1.25).unwrap());
        click(&mut app, &[3, 1, 6]);
        assert!(settings(&app).primary);
    }

    #[test]
    fn the_canvas_gets_the_room_the_text_leaves() {
        let mut app = started();
        app.update(Message::Loaded(Err("no RandR".to_owned())));
        let renderer = renderer();
        let mut view = app.view();
        let mut tree = Tree::new(view.as_widget());
        let limits = Limits::new(iced::Size::ZERO, WINDOW);
        let node = view.as_widget_mut().layout(&mut tree, &renderer, &limits);
        let rows = node.children()[0].children();
        // The status, the hint, the canvas, the settings and the note.
        assert_eq!(rows.len(), 5);
        let canvas = rows[2].bounds();
        assert_eq!(canvas.width, 1024.0 - 32.0);
        assert!(canvas.height > 600.0, "{canvas:?}");
        let note = rows[4].bounds();
        assert!(note.y + note.height <= 768.0 - 32.0, "{note:?}");
    }

    #[test]
    fn monitors_that_cannot_be_read_are_said_so() {
        let mut app = started();
        app.update(Message::Loaded(Err("no RandR".to_owned())));
        assert_eq!(app.notes(), ["no RandR"]);
    }

    #[test]
    fn follows_the_light_or_dark_preference() {
        let mut app = started();
        assert_eq!(app.theme(), Theme::Light);
        for (preference, theme) in [
            (Appearance::Dark, Theme::Dark),
            (Appearance::Light, Theme::Light),
            (Appearance::Dark, Theme::Dark),
            (Appearance::None, Theme::Light),
        ] {
            app.update(Message::AppearanceChanged(preference));
            assert_eq!(app.theme(), theme, "{preference:?}");
        }
    }

    #[test]
    fn shows_where_applies_go_once_known() {
        let mut app = started();
        assert_eq!(app.connection(), &Connection::Checking);

        app.update(Message::Probed(Ok(Mode::Daemon)));
        assert_eq!(app.connection(), &Connection::Ready(Mode::Daemon));
        assert!(
            app.status_line()
                .contains("the crabrandr daemon was running")
        );

        app.update(Message::Probed(Ok(Mode::Direct)));
        assert!(
            app.status_line()
                .contains("no crabrandr daemon was running")
        );

        app.update(Message::Probed(Err("it broke".to_owned())));
        assert_eq!(app.status_line(), "it broke");
    }

    #[test]
    fn a_session_that_could_not_be_built_is_shown() {
        let app = App::new(&Err("cannot load config.toml".to_owned()));
        assert_eq!(app.status_line(), "cannot load config.toml");
    }

    #[tokio::test]
    async fn probe_reports_the_daemon_its_absence_and_why_it_cannot_tell() {
        let h = harness();
        assert_eq!(probe(Arc::new(h.session)).await, Ok(Mode::Direct));

        let h = harness();
        fake_daemon(h.session.socket.as_deref().unwrap(), None);
        assert_eq!(probe(Arc::new(h.session)).await, Ok(Mode::Daemon));

        let h = harness();
        std::fs::set_permissions(h.dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let error = probe(Arc::new(h.session)).await.unwrap_err();
        assert!(error.contains("must be 700"), "{error}");
    }
}
