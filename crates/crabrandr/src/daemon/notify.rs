//! Desktop notifications for what the daemon failed to do on its own (R-Q-6):
//! `org.freedesktop.Notifications` on the session bus.
//!
//! What is told: an automatic apply that failed or did not start (the profile of the setup,
//! or the preset for an unknown one; one that is tried again, only after the last try), profile files that cannot be read when that leaves a
//! setup without a layout, a preset that cannot be made for the setup, and a trial that
//! could not be taken back. What a client asked for is answered to the client, and an
//! unreachable display is only logged.
//!
//! One thing that is no failure is told too: an automatic apply that used the internal
//! panel's preferred mode in place of the profile's (R-PROF-1), every time.
//!
//! Each cause is told once: the same failure of the same profile on the same setup again is
//! not, until that setup has got its layout, by the daemon or by a client. A notice that
//! surely was not shown does not count as told.
//!
//! The daemon never waits for the notification service. A notice goes into a bounded queue
//! that a thread of its own empties; when the service does not answer and the queue is
//! full, further notices are dropped. With `notifications = false` there is no thread and
//! the session bus is never contacted.

use std::{
    collections::{HashMap, HashSet},
    mem,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::Duration,
};

use tokio::time::timeout;
use zbus::{Connection, Variant, connection};

use super::applies::connection_lost;
use crate::{
    client::error_message,
    engine::{EngineError, MatchAttempt, Matched, NoLayout, RecordProblem},
    protocol::ApplyFailure,
};

const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

/// How long connecting to the notification service, and then its answer to a notice, may
/// take.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// How many notices may wait for the service.
const QUEUE: usize = 16;

/// One notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Notice {
    pub(crate) summary: String,
    pub(crate) body: String,
    /// Forgotten again when the notice surely was not shown.
    cause: Option<Cause>,
}

/// A cause already told.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Cause {
    setup: Option<String>,
    profile: Option<String>,
    /// The kind of failure, not its text, which may differ from one try to the next.
    kind: String,
}

/// The causes already told.
type Told = Arc<Mutex<HashSet<Cause>>>;

/// How the kind of a cause begins when profile files cannot be read.
const UNREADABLE: &str = "unreadable";

/// Where the daemon reports its failures. Cloning gives another handle to the same queue
/// and memory of what was told. The default tells nobody.
#[derive(Clone, Default)]
pub struct Notices(Option<Arc<Inner>>);

struct Inner {
    queue: SyncSender<Notice>,
    told: Told,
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
        let told = notices
            .0
            .as_ref()
            .map(|inner| inner.told.clone())
            .unwrap_or_default();
        let spawned = thread::Builder::new()
            .name("crabrandr-notify".to_owned())
            .spawn(move || deliver(&queue, &told, connect));
        if let Err(error) = spawned {
            tracing::warn!(%error, "cannot start the thread for desktop notifications");
        }
        notices
    }

    /// Whether notices are delivered at all (`notifications` in the configuration).
    pub fn is_enabled(&self) -> bool {
        self.0.is_some()
    }

    /// Notices and the queue they arrive in.
    pub(crate) fn queued() -> (Self, Receiver<Notice>) {
        let (queue, received) = mpsc::sync_channel(QUEUE);
        let inner = Inner {
            queue,
            told: Told::default(),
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
        let mut told = lock(&inner.told);

        if let Ok(Matched::Applied { applied, .. }) = &attempt.result {
            for problem in &applied.problems {
                if let RecordProblem::PanelMode(message) = problem {
                    inner.send(Notice {
                        summary: "Another panel mode was used".to_owned(),
                        body: message.clone(),
                        cause: None,
                    });
                }
            }
        }

        inner.tell_unavailable(&mut told, attempt, &setup, profile);
        // With `unavailable`, what else failed is the preset that stood in.
        let profile = profile.filter(|_| attempt.unavailable.is_none());

        match &attempt.result {
            Ok(
                Matched::Applied { .. }
                | Matched::AlreadyShown { .. }
                | Matched::PresetShown { .. },
            ) if attempt.unavailable.is_none() => {
                // The setup has its layout: the next failure on it is news.
                forget(&mut told, setup.as_deref());
            }
            Ok(Matched::Unknown {
                unreadable,
                fallback,
            }) => {
                if unreadable.is_empty() {
                    // Readable again: broken once more, they are news.
                    told.retain(|cause| {
                        cause.setup != setup || !cause.kind.starts_with(UNREADABLE)
                    });
                } else {
                    let files: Vec<String> = unreadable
                        .iter()
                        .map(|name| format!("`{name}.toml`"))
                        .collect();
                    let notice = Notice {
                        summary: "No profile was applied".to_owned(),
                        body: format!("Cannot read {}", files.join(", ")),
                        cause: None,
                    };
                    let kind = format!("{UNREADABLE} {unreadable:?}");
                    inner.tell(&mut told, &setup, None, &kind, notice);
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
            Err(EngineError::Save(_)) => forget(&mut told, setup.as_deref()),
            // The loop connects again; there may be no screen to show anything on.
            Err(error) if connection_lost(error) => {}
            Err(error) => {
                let notice = not_applied(profile, error_message(error));
                inner.tell(&mut told, &setup, profile, &kind(error), notice);
            }
        }
    }

    /// [`attempted`](Self::attempted) for an apply that failed and may be tried again: only
    /// that the profile of the setup gave way to a preset, which no other try changes.
    pub(super) fn attempted_first(&self, attempt: &MatchAttempt) {
        if let Some(inner) = &self.0 {
            let seen = attempt.setup.as_ref();
            let setup = seen.map(|seen| seen.fingerprint.to_string());
            let profile = seen.and_then(|seen| seen.profile.as_deref());
            inner.tell_unavailable(&mut lock(&inner.told), attempt, &setup, profile);
        }
    }

    /// The setup with the fingerprint `setup` has got a layout that a client asked for:
    /// the next failure on it is news.
    pub(super) fn laid_out(&self, setup: &str) {
        if let Some(inner) = &self.0 {
            forget(&mut lock(&inner.told), Some(setup));
        }
    }

    /// Tells that a trial could not be taken back (`why`). A trial ends only once, so this
    /// is not held against earlier causes.
    pub(super) fn unreverted(&self, why: &str) {
        if let Some(inner) = &self.0 {
            inner.send(Notice {
                summary: "The trial layout could not be taken back".to_owned(),
                body: why.to_owned(),
                cause: None,
            });
        }
    }
}

impl Inner {
    /// Tells that the profile of the setup asks for a mode that is not offered, if so.
    fn tell_unavailable(
        &self,
        told: &mut HashSet<Cause>,
        attempt: &MatchAttempt,
        setup: &Option<String>,
        profile: Option<&str>,
    ) {
        if let Some(error) = &attempt.unavailable {
            let notice = not_applied(profile, error_message(error));
            self.tell(told, setup, profile, "unavailable", notice);
        }
    }

    /// Sends `notice` unless its cause was told.
    fn tell(
        &self,
        told: &mut HashSet<Cause>,
        setup: &Option<String>,
        profile: Option<&str>,
        kind: &str,
        mut notice: Notice,
    ) {
        let cause = Cause {
            setup: setup.clone(),
            profile: profile.map(str::to_owned),
            kind: kind.to_owned(),
        };
        if told.insert(cause.clone()) {
            notice.cause = Some(cause.clone());
            if !self.send(notice) {
                told.remove(&cause);
            }
        }
    }

    /// Queues `notice` without waiting. Returns whether there was room.
    fn send(&self, notice: Notice) -> bool {
        let sent = self.queue.try_send(notice);
        if let Err(error) = &sent {
            tracing::debug!(%error, "a desktop notification is dropped");
        }
        sent.is_ok()
    }
}

fn lock(told: &Told) -> MutexGuard<'_, HashSet<Cause>> {
    told.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Forgets the causes of `setup`, and those of no particular setup.
fn forget(told: &mut HashSet<Cause>, setup: Option<&str>) {
    told.retain(|cause| cause.setup.is_some() && cause.setup.as_deref() != setup);
}

fn not_applied(profile: Option<&str>, reason: String) -> Notice {
    let summary = match profile {
        Some(profile) => format!("Profile `{profile}` was not applied"),
        None => "The layout for this setup was not applied".to_owned(),
    };
    Notice {
        summary,
        body: reason,
        cause: None,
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
/// something to show, and again after a failure. A cause whose notice surely was not shown
/// is forgotten, so that it is told the next time.
fn deliver(
    queue: &Receiver<Notice>,
    told: &Told,
    mut connect: impl FnMut() -> zbus::Result<connection::Builder<'static>>,
) {
    // Only for the time limits.
    let timer = match tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
    {
        Ok(timer) => timer,
        Err(error) => {
            tracing::warn!(%error, "cannot show desktop notifications");
            return;
        }
    };
    let mut bus: Option<Connection> = None;
    while let Ok(notice) = queue.recv() {
        let shown = timer.block_on(async {
            // Nothing is on screen until `Notify`, so a limit passed here loses nothing.
            let prepared = timeout(CALL_TIMEOUT, async {
                let connection = match bus.take() {
                    Some(connection) => connection,
                    None => connect()?.build().await?,
                };
                let markup = reads_markup(&connection).await;
                zbus::Result::Ok((connection, markup))
            })
            .await
            .map_err(|late| (late.to_string(), false))?;
            let (connection, markup) = prepared.map_err(|error| (error.to_string(), false))?;
            match timeout(CALL_TIMEOUT, show(&connection, &notice, markup)).await {
                Ok(Ok(())) => Ok(connection),
                Ok(Err(error)) => Err((error.to_string(), false)),
                // It may be on screen all the same: told, not to be repeated.
                Err(late) => Err((late.to_string(), true)),
            }
        });
        match shown {
            Ok(connection) => bus = Some(connection),
            Err((error, maybe_shown)) => {
                tracing::warn!(%error, summary = %notice.summary, "cannot show a desktop notification");
                if let Some(cause) = notice.cause.filter(|_| !maybe_shown) {
                    lock(told).remove(&cause);
                }
            }
        }
    }
}

/// Whether the server reads markup in the body.
async fn reads_markup(connection: &Connection) -> bool {
    connection
        .call_method(Some(SERVICE), PATH, Some(SERVICE), "GetCapabilities", &())
        .await
        .and_then(|reply| reply.body().deserialize::<Vec<String>>())
        .is_ok_and(|capabilities| capabilities.iter().any(|name| name == "body-markup"))
}

async fn show(connection: &Connection, notice: &Notice, markup: bool) -> zbus::Result<()> {
    // A server that reads markup in the body must get the text's own `<` and `&` escaped;
    // any other would show the escapes.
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
