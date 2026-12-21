//! The window: its state, the messages that change it, and how it looks.
//!
//! The light or dark appearance follows the system's preference, which iced reads from the
//! desktop portal (`org.freedesktop.appearance color-scheme`) and reports on changes.
//! Without a preference the window is light.

use std::sync::Arc;

use iced::{
    Application, Element, Length, Program, Subscription, Task, Theme, system,
    theme::Mode as Appearance,
    widget::{container, text},
};

use crate::session::{Mode, Session};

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
}

#[derive(Debug)]
pub struct App {
    connection: Connection,
    appearance: Appearance,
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
        }
    }

    pub fn update(&mut self, message: Message) {
        match message {
            Message::Probed(Ok(mode)) => self.connection = Connection::Ready(mode),
            Message::Probed(Err(error)) => self.connection = Connection::Failed(error),
            Message::AppearanceChanged(appearance) => self.appearance = appearance,
        }
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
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

    fn view(&self) -> Element<'_, Message> {
        container(text(self.status_line()))
            .padding(16)
            .center(Length::Fill)
            .into()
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
/// preference and, with a session, where applies go.
fn boot(session: &Result<Arc<Session>, String>) -> (App, Task<Message>) {
    let appearance = system::theme().map(Message::AppearanceChanged);
    let probed = match session {
        Ok(session) => Task::perform(probe(Arc::clone(session)), Message::Probed),
        Err(_) => Task::none(),
    };
    (App::new(session), Task::batch([appearance, probed]))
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

    use iced::{futures::StreamExt, window};
    use iced_futures::{boxed_stream, subscription};
    use iced_runtime::Action;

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
