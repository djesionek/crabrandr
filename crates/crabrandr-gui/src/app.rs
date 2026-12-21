//! The window: its state, the messages that change it, and how it looks.
//!
//! The light or dark appearance follows the system's preference, which iced reads from the
//! desktop portal (`org.freedesktop.appearance color-scheme`) and reports on changes.
//! Without a preference the window is light.

use std::sync::Arc;

use iced::{
    Element, Length, Subscription, Task, Theme, system,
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
        match self.appearance {
            Appearance::Dark => Theme::Dark,
            Appearance::Light | Appearance::None => Theme::Light,
        }
    }

    /// The line the window shows.
    pub fn status_line(&self) -> String {
        match &self.connection {
            Connection::Checking => "Looking for the crabrandr daemon…".to_owned(),
            Connection::Ready(Mode::Daemon) => {
                "The crabrandr daemon is running: layouts are applied through it.".to_owned()
            }
            Connection::Ready(Mode::Direct) => {
                "No daemon is running: layouts are applied directly.".to_owned()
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

/// Asks where applies go, on a thread of its own: a daemon that does not answer must not
/// freeze the window.
pub async fn probe(session: Arc<Session>) -> Result<Mode, String> {
    tokio::task::spawn_blocking(move || session.mode().map_err(|error| format!("{error:#}")))
        .await
        .unwrap_or_else(|error| Err(format!("cannot look for the daemon: {error}")))
}

/// Opens the window and runs until it is closed.
pub fn run(session: Result<Arc<Session>, String>) -> iced::Result {
    let boot = move || {
        let appearance = system::theme().map(Message::AppearanceChanged);
        let probed = match &session {
            Ok(session) => Task::perform(probe(Arc::clone(session)), Message::Probed),
            Err(_) => Task::none(),
        };
        (App::new(&session), Task::batch([appearance, probed]))
    };
    iced::application(boot, App::update, App::view)
        .title("crabrandr")
        .theme(App::theme)
        .subscription(App::subscription)
        .run()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::session::tests::{fake_daemon, harness};

    fn started() -> App {
        App::new(&Ok(Arc::new(harness().session)))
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
        assert!(app.status_line().contains("daemon is running"));

        app.update(Message::Probed(Ok(Mode::Direct)));
        assert!(app.status_line().contains("applied directly"));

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
