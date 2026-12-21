//! Desktop notifications for what the daemon failed to do on its own (R-Q-6):
//! `org.freedesktop.Notifications` on the session bus.
//!
//! What is told: an automatic apply that failed or did not start (the profile of the setup,
//! or the preset for an unknown one), profile files that cannot be read when that leaves a
//! setup without a layout, a preset that cannot be made for the setup, and a trial that
//! could not be taken back. What a client asked for is answered to the client, and an
//! unreachable display is only logged.
//!
//! Each cause is told once: the same failure of the same profile on the same setup again is
//! not, until that setup has got its layout.
//!
//! The daemon never waits for the notification service. A notice goes into a bounded queue
//! that a thread of its own empties; when the service does not answer and the queue is
//! full, further notices are dropped. With `notifications = false` there is no thread and
//! the session bus is never contacted.

use std::{
    collections::{HashMap, HashSet},
    mem,
    sync::{
        Arc, Mutex, PoisonError,
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::Duration,
};

use zbus::{Connection, Variant, connection};

use super::applies::connection_lost;
use crate::{
    client::error_message,
    engine::{EngineError, MatchAttempt, Matched, NoLayout},
    protocol::ApplyFailure,
};

const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

/// How long a call to the notification service may stay unanswered.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// How many notices may wait for the service.
const QUEUE: usize = 16;

/// One notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Notice {
    pub(crate) summary: String,
    pub(crate) body: String,
}

/// A cause already told.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Cause {
    setup: Option<String>,
    profile: Option<String>,
    /// The kind of failure, not its text, which may differ from one try to the next.
    kind: String,
}

#[derive(Default)]
struct Told {
    causes: HashSet<Cause>,
    /// The unreadable profile files last seen.
    unreadable: Vec<String>,
}

/// Where the daemon reports its failures. Cloning gives another handle to the same queue
/// and memory of what was told. The default tells nobody.
#[derive(Clone, Default)]
pub struct Notices(Option<Arc<Inner>>);

struct Inner {
    queue: SyncSender<Notice>,
    told: Mutex<Told>,
}

impl Notices {
    /// Notices for the session bus. When not `enabled`, the bus is never contacted.
    pub fn start(enabled: bool) -> Self {
        Self::start_with(enabled, || Ok(connection::Builder::session()))
    }

    /// [`start`](Self::start) over the connections `connect` makes.
    fn start_with<C>(enabled: bool, connect: C) -> Self
    where
        C: FnMut() -> zbus::Result<connection::Builder<'static>> + Send + 'static,
    {
        if !enabled {
            return Self::default();
        }
        let (notices, queue) = Self::queued();
        let spawned = thread::Builder::new()
            .name("crabrandr-notify".to_owned())
            .spawn(move || deliver(&queue, connect));
        if let Err(error) = spawned {
            tracing::warn!(%error, "cannot start the thread for desktop notifications");
        }
        notices
    }

    /// Notices and the queue they arrive in.
    pub(crate) fn queued() -> (Self, Receiver<Notice>) {
        let (queue, received) = mpsc::sync_channel(QUEUE);
        let inner = Inner {
            queue,
            told: Mutex::default(),
        };
        (Self(Some(Arc::new(inner))), received)
    }

    /// Tells what an automatic apply failed at, if anything. `named` is the profile a
    /// caller asked for, where the attempt did not look for one.
    pub(super) fn attempted(&self, attempt: &MatchAttempt, named: Option<&str>) {
        let Some(inner) = &self.0 else {
            return;
        };
        let setup = attempt
            .setup
            .as_ref()
            .map(|seen| seen.fingerprint.to_string());
        let profile = attempt
            .setup
            .as_ref()
            .and_then(|seen| seen.profile.as_deref())
            .or(named);
        let mut told = inner.told.lock().unwrap_or_else(PoisonError::into_inner);

        if let Some(error) = &attempt.unavailable {
            let notice = not_applied(profile, error_message(error));
            inner.tell(&mut told, &setup, profile, "unavailable", notice);
        }
        // With `unavailable`, what else failed is the preset that stood in.
        let profile = profile.filter(|_| attempt.unavailable.is_none());

        match &attempt.result {
            Ok(
                Matched::Applied { .. }
                | Matched::AlreadyShown { .. }
                | Matched::PresetShown { .. },
            ) if attempt.unavailable.is_none() => {
                // The setup has its layout: the next failure on it is news.
                told.causes
                    .retain(|cause| cause.setup.is_some() && cause.setup != setup);
            }
            Ok(Matched::Unknown {
                unreadable,
                fallback,
            }) => {
                if *unreadable != told.unreadable {
                    told.unreadable.clone_from(unreadable);
                    if !unreadable.is_empty() {
                        let files: Vec<String> = unreadable
                            .iter()
                            .map(|name| format!("`{name}.toml`"))
                            .collect();
                        inner.send(Notice {
                            summary: "No profile was applied".to_owned(),
                            body: format!("Cannot read {}", files.join(", ")),
                        });
                    }
                }
                if let NoLayout::PresetRefused { preset, error } = fallback {
                    let notice = not_applied(
                        None,
                        format!("the preset `{preset}` cannot be used: {error}"),
                    );
                    inner.tell(&mut told, &setup, None, "preset refused", notice);
                }
            }
            Ok(_) => {}
            // Not failures: paused, or a trial runs.
            Err(EngineError::NotStarted | EngineError::TrialInProgress) => {}
            // The layout is on screen.
            Err(EngineError::Save(_)) => {}
            // The loop connects again; there may be no screen to show anything on.
            Err(error) if connection_lost(error) => {}
            Err(error) => {
                let notice = not_applied(profile, error_message(error));
                inner.tell(&mut told, &setup, profile, &kind(error), notice);
            }
        }
    }

    /// Tells that a trial could not be taken back (`why`). A trial ends only once, so this
    /// is not held against earlier causes.
    pub(super) fn unreverted(&self, why: &str) {
        if let Some(inner) = &self.0 {
            inner.send(Notice {
                summary: "The trial layout could not be taken back".to_owned(),
                body: why.to_owned(),
            });
        }
    }
}

impl Inner {
    /// Sends `notice` unless its cause was told.
    fn tell(
        &self,
        told: &mut Told,
        setup: &Option<String>,
        profile: Option<&str>,
        kind: &str,
        notice: Notice,
    ) {
        let cause = Cause {
            setup: setup.clone(),
            profile: profile.map(str::to_owned),
            kind: kind.to_owned(),
        };
        if told.causes.insert(cause) {
            self.send(notice);
        }
    }

    /// Queues `notice` without waiting.
    fn send(&self, notice: Notice) {
        if let Err(error) = self.queue.try_send(notice) {
            tracing::debug!(%error, "a desktop notification is dropped");
        }
    }
}

fn not_applied(profile: Option<&str>, reason: String) -> Notice {
    let summary = match profile {
        Some(profile) => format!("Profile `{profile}` was not applied"),
        None => "The layout for this setup was not applied".to_owned(),
    };
    Notice {
        summary,
        body: reason,
    }
}

/// The variant of the error, with where an apply failed.
fn kind(error: &EngineError) -> String {
    let failure = match error {
        EngineError::Apply { error, .. } => Some(ApplyFailure::from(error)),
        _ => None,
    };
    format!("{:?} {failure:?}", mem::discriminant(error))
}

/// Shows the notices of `queue`, one at a time, until it closes. Connects when there is
/// something to show, and again after a failure.
fn deliver(
    queue: &Receiver<Notice>,
    mut connect: impl FnMut() -> zbus::Result<connection::Builder<'static>>,
) {
    let mut bus: Option<Connection> = None;
    while let Ok(notice) = queue.recv() {
        let shown = zbus::block_on(async {
            let connection = match bus.take() {
                Some(connection) => connection,
                None => connect()?.method_timeout(CALL_TIMEOUT).build().await?,
            };
            show(&connection, &notice).await?;
            zbus::Result::Ok(connection)
        });
        match shown {
            Ok(connection) => bus = Some(connection),
            Err(error) => {
                tracing::warn!(%error, summary = %notice.summary, "cannot show a desktop notification");
            }
        }
    }
}

async fn show(connection: &Connection, notice: &Notice) -> zbus::Result<()> {
    // A server that reads markup in the body must get the text's own `<` and `&` escaped;
    // any other would show the escapes.
    let markup = connection
        .call_method(Some(SERVICE), PATH, Some(SERVICE), "GetCapabilities", &())
        .await
        .and_then(|reply| reply.body().deserialize::<Vec<String>>())
        .is_ok_and(|capabilities| capabilities.iter().any(|name| name == "body-markup"));
    let body = if markup {
        notice
            .body
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    } else {
        notice.body.clone()
    };
    let no_actions: &[&str] = &[];
    let no_hints: HashMap<&str, Variant<'_>> = HashMap::new();
    connection
        .call_method(
            Some(SERVICE),
            PATH,
            Some(SERVICE),
            "Notify",
            &(
                "crabrandr",
                0u32,
                "",
                notice.summary.as_str(),
                body.as_str(),
                no_actions,
                no_hints,
                -1i32,
            ),
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
