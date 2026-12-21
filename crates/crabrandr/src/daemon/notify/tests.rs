//! The notices against a fake notification service on a private peer-to-peer connection,
//! and what an attempt leads to. No test talks to the session bus.

use std::{
    collections::HashMap,
    os::unix::net::UnixStream,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use crabrandr_core::{
    backend::{ApplyError, BackendError},
    model::Fingerprint,
    preset::{Preset, PresetError},
};
use zbus::{OwnedVariant, connection};

use super::*;
use crate::engine::{Applied, SaveResult, SeenSetup};

const WAIT: Duration = Duration::from_secs(10);

/// What the service was asked to show: application, summary, body.
type Shown = (String, String, String);

struct Service {
    shown: mpsc::Sender<Shown>,
    capabilities: Vec<String>,
    /// `Notify` gets no reply.
    hung: bool,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Service {
    fn get_capabilities(&self) -> Vec<String> {
        self.capabilities.clone()
    }

    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        app_name: String,
        _replaces: u32,
        _icon: String,
        summary: String,
        body: String,
        _actions: Vec<String>,
        _hints: HashMap<String, OwnedVariant>,
        _expire: i32,
    ) -> u32 {
        let _ = self.shown.send((app_name, summary, body));
        if self.hung {
            std::future::pending::<()>().await;
        }
        1
    }
}

/// A service of its own: the client's end of the connection, and what it is asked to show.
fn serve(capabilities: &[&str], hung: bool) -> (UnixStream, mpsc::Receiver<Shown>) {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let (shown, received) = mpsc::channel();
    let service = Service {
        shown,
        capabilities: capabilities.iter().map(ToString::to_string).collect(),
        hung,
    };
    thread::spawn(move || {
        let server = zbus::block_on(
            connection::Builder::unix_stream(theirs)
                .server(zbus::Guid::generate())
                .p2p()
                .serve_at(PATH, service)
                .build(),
        )
        .unwrap();
        // Serves until the test process ends.
        loop {
            thread::park();
            let _ = &server;
        }
    });
    (ours, received)
}

/// Connections to the fake service, the first `failing` of them refused.
fn connect_to(
    stream: UnixStream,
    mut failing: usize,
) -> impl FnMut() -> zbus::Result<connection::Builder<'static>> + Send + 'static {
    let mut stream = Some(stream);
    move || {
        if failing > 0 {
            failing -= 1;
            return Err(zbus::Error::Failure("no bus".to_owned()));
        }
        let stream = stream
            .take()
            .ok_or_else(|| zbus::Error::Failure("gone".to_owned()))?;
        Ok(connection::Builder::unix_stream(stream).p2p())
    }
}

#[test]
fn the_service_is_given_the_summary_and_the_reason() {
    let (stream, shown) = serve(&[], false);
    let notices = Notices::start_with(true, connect_to(stream, 0));
    notices.unreverted("a <b> & c");
    let (app, summary, body) = shown.recv_timeout(WAIT).unwrap();
    assert_eq!(app, "crabrandr");
    assert_eq!(summary, "The trial layout could not be taken back");
    assert_eq!(body, "a <b> & c");
    notices.unreverted("again");
    assert_eq!(shown.recv_timeout(WAIT).unwrap().2, "again");
}

#[test]
fn a_server_that_reads_markup_gets_the_reason_escaped() {
    let (stream, shown) = serve(&["body", "body-markup"], false);
    let notices = Notices::start_with(true, connect_to(stream, 0));
    notices.unreverted("a <b> & c");
    assert_eq!(shown.recv_timeout(WAIT).unwrap().2, "a &lt;b&gt; &amp; c");
}

#[test]
fn a_bus_that_cannot_be_reached_is_tried_again_for_the_next_notice() {
    let (stream, shown) = serve(&[], false);
    let notices = Notices::start_with(true, connect_to(stream, 1));
    notices.unreverted("lost");
    notices.unreverted("shown");
    assert_eq!(shown.recv_timeout(WAIT).unwrap().2, "shown");
}

#[test]
fn a_service_that_does_not_answer_holds_nothing_back() {
    let (stream, shown) = serve(&[], true);
    let notices = Notices::start_with(true, connect_to(stream, 0));
    notices.unreverted("first");
    shown.recv_timeout(WAIT).unwrap();
    let (done, finished) = mpsc::channel();
    thread::spawn(move || {
        for _ in 0..QUEUE * 4 {
            notices.unreverted("more");
        }
        done.send(()).unwrap();
    });
    // Well within the call's timeout.
    finished
        .recv_timeout(CALL_TIMEOUT / 2)
        .expect("telling waited for the service");
}

#[test]
fn disabled_notices_never_connect() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let notices = Notices::start_with(false, move || {
        counted.fetch_add(1, SeqCst);
        Err(zbus::Error::Failure("must not be asked".to_owned()))
    });
    notices.unreverted("why");
    notices.attempted(&failed(Some("a"), "one", refused("x")), None);
    // Enabled ones connect at once; give a thread that should not exist the time to.
    thread::sleep(Duration::from_millis(200));
    assert_eq!(calls.load(SeqCst), 0);
    assert!(notices.0.is_none());
}

/// Waits until the delivery thread has forgotten what it could not show.
fn wait_until_forgotten(notices: &Notices) {
    let told = &notices.0.as_ref().unwrap().told;
    let deadline = Instant::now() + WAIT;
    while !lock(told).is_empty() {
        assert!(Instant::now() < deadline, "the cause is still told");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_cause_whose_notice_could_not_be_delivered_is_told_again() {
    let (stream, shown) = serve(&[], false);
    let notices = Notices::start_with(true, connect_to(stream, 1));
    let attempt = || failed(Some("a"), "one", refused("x"));
    notices.attempted(&attempt(), None);
    wait_until_forgotten(&notices);
    notices.attempted(&attempt(), None);
    assert_eq!(shown.recv_timeout(WAIT).unwrap().1, A);
}

#[test]
fn a_cause_dropped_for_a_full_queue_is_told_again() {
    let (notices, received) = Notices::queued();
    for _ in 0..QUEUE {
        notices.unreverted("fill");
    }
    notices.attempted(&failed(Some("a"), "one", refused("x")), None);
    assert_eq!(told(&received).len(), QUEUE);
    notices.attempted(&failed(Some("a"), "one", refused("x")), None);
    assert_eq!(told(&received), [A]);
}

#[test]
fn a_bus_that_never_answers_the_handshake_is_given_up() {
    let (silent, _peer) = UnixStream::pair().unwrap();
    let (stream, shown) = serve(&[], false);
    let mut streams = vec![stream, silent];
    let notices = Notices::start_with(true, move || {
        let stream = streams
            .pop()
            .ok_or_else(|| zbus::Error::Failure("gone".to_owned()))?;
        Ok(connection::Builder::unix_stream(stream).p2p())
    });
    notices.unreverted("lost");
    notices.unreverted("shown");
    assert_eq!(shown.recv_timeout(WAIT).unwrap().2, "shown");
}

#[test]
fn a_notice_left_unanswered_counts_as_told_and_does_not_stop_the_next() {
    let (hung, first) = serve(&[], true);
    let (working, second) = serve(&[], false);
    let mut streams = vec![working, hung];
    let notices = Notices::start_with(true, move || {
        let stream = streams
            .pop()
            .ok_or_else(|| zbus::Error::Failure("gone".to_owned()))?;
        Ok(connection::Builder::unix_stream(stream).p2p())
    });
    notices.attempted(&failed(Some("a"), "one", refused("x")), None);
    first.recv_timeout(WAIT).unwrap();
    notices.unreverted("next");
    assert_eq!(second.recv_timeout(WAIT).unwrap().2, "next");
    // It may have been shown, so it is not repeated.
    notices.attempted(&failed(Some("a"), "one", refused("x")), None);
    assert!(second.recv_timeout(Duration::from_millis(200)).is_err());
}

// --- What an attempt leads to -------------------------------------------------------------

fn seen(profile: Option<&str>, setup: &str) -> Option<SeenSetup> {
    Some(SeenSetup {
        fingerprint: Fingerprint::new(setup.to_owned()),
        connectors: Vec::new(),
        profile: profile.map(str::to_owned),
    })
}

fn attempt(setup: Option<SeenSetup>, result: Result<Matched, EngineError>) -> MatchAttempt {
    MatchAttempt {
        setup,
        unavailable: None,
        started: true,
        result,
    }
}

fn failed(profile: Option<&str>, setup: &str, error: EngineError) -> MatchAttempt {
    attempt(seen(profile, setup), Err(error))
}

fn shown_already(setup: &str) -> MatchAttempt {
    let result = Ok(Matched::AlreadyShown {
        profile: "a".to_owned(),
    });
    attempt(seen(Some("a"), setup), result)
}

fn refused(reason: &str) -> EngineError {
    EngineError::Apply {
        error: ApplyError::Rejected {
            output: None,
            reason: reason.to_owned(),
        },
        recovery: None,
        record_problem: None,
    }
}

fn told(received: &mpsc::Receiver<Notice>) -> Vec<String> {
    received.try_iter().map(|notice| notice.summary).collect()
}

const A: &str = "Profile `a` was not applied";

#[test]
fn a_cause_is_told_once_until_its_setup_has_its_layout() {
    let (notices, received) = Notices::queued();
    let tell = |attempt: MatchAttempt| {
        notices.attempted(&attempt, None);
        told(&received)
    };
    assert_eq!(tell(failed(Some("a"), "one", refused("x"))), [A]);
    // A retry, whose message differs.
    assert!(tell(failed(Some("a"), "one", refused("y"))).is_empty());
    // Another kind of failure, another setup, another profile.
    let query = EngineError::Query(BackendError::Request("x".to_owned()));
    assert_eq!(tell(failed(Some("a"), "one", query)), [A]);
    assert_eq!(tell(failed(Some("a"), "two", refused("x"))), [A]);
    assert_eq!(
        tell(failed(Some("b"), "one", refused("x"))),
        ["Profile `b` was not applied"]
    );
    // The layout of another setup says nothing about this one.
    assert!(tell(shown_already("two")).is_empty());
    assert!(tell(failed(Some("a"), "one", refused("x"))).is_empty());
    assert!(tell(shown_already("one")).is_empty());
    assert_eq!(tell(failed(Some("a"), "one", refused("x"))), [A]);
}

#[test]
fn what_is_no_failure_is_not_told() {
    let (notices, received) = Notices::queued();
    let lost = EngineError::Query(BackendError::ConnectionLost("gone".to_owned()));
    for result in [
        Err(EngineError::NotStarted),
        Err(EngineError::TrialInProgress),
        Err(lost),
        Ok(Matched::SameSetup),
        Ok(Matched::Unknown {
            unreadable: Vec::new(),
            fallback: NoLayout::NoChooser,
        }),
    ] {
        notices.attempted(&attempt(seen(Some("a"), "one"), result), None);
    }
    assert!(told(&received).is_empty());
}

#[test]
fn an_apply_in_the_panels_preferred_mode_is_told_every_time() {
    let (notices, received) = Notices::queued();
    let applied = || {
        let result = Ok(Matched::Applied {
            profile: Some("a".to_owned()),
            applied: Applied {
                fingerprint: Fingerprint::new("one".to_owned()),
                layout: Default::default(),
                saved: SaveResult::Off,
                problems: vec![
                    RecordProblem::NotRemoved("x".to_owned()),
                    RecordProblem::PanelMode("eDP-1: another mode".to_owned()),
                ],
            },
        });
        attempt(seen(Some("a"), "one"), result)
    };
    for _ in 0..2 {
        notices.attempted(&applied(), None);
        let notices: Vec<_> = received
            .try_iter()
            .map(|notice| (notice.summary, notice.body))
            .collect();
        assert_eq!(
            notices,
            [(
                "Another panel mode was used".to_owned(),
                "eDP-1: another mode".to_owned()
            )]
        );
    }
}

#[test]
fn a_profile_that_gave_way_to_the_preset_is_told_once() {
    let (notices, received) = Notices::queued();
    let gave_way = || MatchAttempt {
        unavailable: Some(refused("no such mode")),
        ..attempt(
            seen(Some("a"), "one"),
            Ok(Matched::PresetShown {
                preset: Preset::Mirror,
            }),
        )
    };
    notices.attempted(&gave_way(), None);
    let notice = received.try_recv().unwrap();
    assert_eq!(notice.summary, A);
    assert!(notice.body.contains("no such mode"), "{}", notice.body);
    notices.attempted(&gave_way(), None);
    assert!(told(&received).is_empty());

    // The preset failing too is the preset's failure, not the profile's.
    let both = MatchAttempt {
        result: Err(refused("the preset")),
        ..gave_way()
    };
    notices.attempted(&both, None);
    assert_eq!(
        told(&received),
        ["The layout for this setup was not applied"]
    );
}

#[test]
fn unreadable_files_and_a_refused_preset_are_told_once() {
    let (notices, received) = Notices::queued();
    let unknown = |setup: &str, files: &[&str], fallback: NoLayout| {
        let result = Ok(Matched::Unknown {
            unreadable: files.iter().map(ToString::to_string).collect(),
            fallback,
        });
        notices.attempted(&attempt(seen(None, setup), result), None);
        received.try_iter().collect::<Vec<_>>()
    };
    let first = unknown("one", &["desk"], NoLayout::UnreadableProfiles);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].body, "Cannot read `desk.toml`");
    assert!(unknown("one", &["desk"], NoLayout::UnreadableProfiles).is_empty());
    // Once for each setup.
    assert_eq!(
        unknown("two", &["desk"], NoLayout::UnreadableProfiles).len(),
        1
    );
    assert!(unknown("two", &[], NoLayout::Nothing).is_empty());
    assert_eq!(unknown("two", &["desk"], NoLayout::Nothing).len(), 1);
    assert!(unknown("one", &["desk"], NoLayout::Nothing).is_empty());

    let refused = || NoLayout::PresetRefused {
        preset: Preset::Mirror,
        error: PresetError::NoCommonResolution,
    };
    let preset = unknown("three", &[], refused());
    assert_eq!(preset.len(), 1);
    assert!(preset[0].body.contains("mirror"), "{}", preset[0].body);
    assert!(unknown("three", &[], refused()).is_empty());
}

#[test]
fn unreadable_files_are_news_again_once_their_setup_has_had_its_layout() {
    let (notices, received) = Notices::queued();
    let broken = || {
        let result = Ok(Matched::Unknown {
            unreadable: vec!["desk".to_owned()],
            fallback: NoLayout::UnreadableProfiles,
        });
        notices.attempted(&attempt(seen(None, "one"), result), None);
        told(&received).len()
    };
    assert_eq!(broken(), 1);
    // By the daemon.
    notices.attempted(&shown_already("one"), None);
    assert_eq!(broken(), 1);
    // By a client; that of another setup says nothing.
    notices.laid_out("two");
    assert_eq!(broken(), 0);
    notices.laid_out("one");
    assert_eq!(broken(), 1);
}
