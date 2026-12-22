//! The daemon's apply path against the fake display, in virtual time: no test sleeps in
//! real time, and every wait is bounded by [`VIRTUAL_LIMIT`] with a message.

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
};

use crabrandr_core::{
    backend::{
        ApplyStep,
        fake::{FakeDisplay, Step},
    },
    model::{ConnectorName, Layout, MonitorId, OutputConfig, ResolvedLayout},
    recovery::{self, JOURNAL_FILE},
    store::ProfileStore,
};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};

use super::*;
use crate::{
    client::{self, ApplyOutcome, Client, Direct, Refused, Route},
    protocol::{ErrorCode, PAUSE_WAIT},
    testutil::{
        HookRecorder, TempDir, TestDaemon, display_config, extended, extended_resolved,
        laptop_only, laptop_resolved, mode,
    },
};

/// How much virtual time a scenario may take before it counts as hung.
const VIRTUAL_LIMIT: Duration = Duration::from_secs(3600);

/// Runs `scenario` on a fresh runtime whose clock is paused: time moves only when every
/// task waits, straight to the next timer. Dropping the runtime at the end stops every task
/// it ran, as a crash of the daemon would.
fn in_virtual_time<F: Future>(scenario: F) -> F::Output {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        tokio::time::timeout(VIRTUAL_LIMIT, scenario)
            .await
            .unwrap_or_else(|_| {
                panic!("the scenario did not finish within {VIRTUAL_LIMIT:?} of virtual time")
            })
    })
}

/// A daemon's apply path on a fake display, with a subscriber listening to its events.
struct Daemon {
    applies: Applies,
    pause: PauseState,
    heard: mpsc::Receiver<Arc<[u8]>>,
}

impl Daemon {
    /// Starts the apply path on `display` with its directories in `dir`.
    async fn start(dir: &TempDir, display: &FakeDisplay) -> Self {
        Self::start_with(display_config(dir.path(), display)).await
    }

    async fn start_with(config: DisplayConfig) -> Self {
        let events = Events::default();
        let (queue, heard) = mpsc::channel(64);
        events.subscribe(queue, Arc::new(Notify::new()));
        let pause = PauseState::in_memory(events.clone());
        let applies = Applies::start(config, events, pause.clone()).await;
        Self {
            applies,
            pause,
            heard,
        }
    }

    /// The events published so far and not yet taken.
    fn events(&mut self) -> Vec<Value> {
        let mut events = Vec::new();
        while let Ok(line) = self.heard.try_recv() {
            events.push(serde_json::from_slice(&line).unwrap());
        }
        events
    }

    /// Waits for the next event.
    async fn next_event(&mut self) -> Value {
        let line = self.heard.recv().await.expect("the events closed");
        serde_json::from_slice(&line).unwrap()
    }

    async fn apply(&self, layout: Layout) -> Value {
        let params = ApplyParams {
            target: Target::Layout { layout },
            save: true,
        };
        json_of(self.applies.apply(1, params).await)
    }

    async fn trial(&self, timeout_secs: u32) -> Value {
        let params = TrialApplyParams {
            target: Target::Layout { layout: extended() },
            timeout_secs,
            expect: None,
        };
        json_of(self.applies.trial_apply(2, params).await)
    }
}

/// A response as the JSON a client reads.
fn json_of(response: Response) -> Value {
    serde_json::to_value(response).unwrap()
}

fn error_code(answer: &Value) -> &str {
    answer["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("not an error: {answer}"))
}

fn shows(display: &FakeDisplay, layout: &ResolvedLayout) -> bool {
    recovery::shows(&display.backend().query().unwrap(), layout)
}

fn profile_names(dir: &TempDir) -> Vec<String> {
    let listing = ProfileStore::new(dir.path().join("config"))
        .profiles()
        .list()
        .unwrap();
    listing.items.into_iter().map(|s| s.value.name).collect()
}

fn journal_exists(dir: &TempDir) -> bool {
    dir.path().join("state").join(JOURNAL_FILE).exists()
}

#[test]
fn an_apply_through_the_daemon_is_applied_saved_and_announced() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(&dir, &display).await;
        let answer = daemon.apply(extended()).await;
        let result = &answer["result"];
        assert_eq!(result["saved"], true, "{answer}");
        assert_eq!(result["save"], "created", "{answer}");
        let profile = result["profile"].as_str().unwrap().to_owned();
        assert!(!result["fingerprint"].as_str().unwrap().is_empty());
        assert!(shows(&display, &extended_resolved()));
        assert_eq!(profile_names(&dir), [profile]);
        assert!(!journal_exists(&dir));
        assert_eq!(
            daemon.events(),
            [json!({"event": "applied", "by": "client", "profile": null})]
        );
    });
}

#[test]
fn a_failed_apply_answers_apply_failed_with_where_it_failed() {
    let dir = TempDir::new();
    let display = laptop_only();
    display.fail_apply_at(
        Step::on(ConnectorName::new("DP-1"), ApplyStep::Primary),
        "bad match",
    );
    in_virtual_time(async {
        let mut daemon = Daemon::start(&dir, &display).await;
        let answer = daemon.apply(extended()).await;
        assert_eq!(error_code(&answer), "apply_failed");
        let failure = json!({"output": "DP-1", "step": "primary", "rollback": "succeeded"});
        assert_eq!(answer["error"]["data"], failure);
        let events = daemon.events();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0]["event"], "apply_failed");
        assert_eq!(events[0]["message"], answer["error"]["message"]);
        for key in ["output", "step", "rollback"] {
            assert_eq!(events[0][key], failure[key], "{key}");
        }
        assert!(shows(&display, &laptop_resolved()));
        assert!(profile_names(&dir).is_empty());

        // Refused before anything changed: no such profile.
        let params = ApplyParams {
            target: Target::Profile {
                name: "nowhere".into(),
            },
            save: true,
        };
        let answer = json_of(daemon.applies.apply(3, params).await);
        assert_eq!(error_code(&answer), "apply_failed");
        assert_eq!(
            answer["error"]["data"],
            json!({"output": null, "step": null, "rollback": "not_needed"})
        );
    });
}

#[test]
fn a_trial_longer_than_the_limit_is_refused_and_does_not_start() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(&dir, &display).await;
        for timeout_secs in [181, u32::MAX] {
            let answer = daemon.trial(timeout_secs).await;
            assert_eq!(error_code(&answer), "invalid_params", "{answer}");
            let message = answer["error"]["message"].as_str().unwrap();
            assert!(message.contains("limit of 180 seconds"), "{message}");
        }
        assert!(display.applied().is_empty());
        assert!(!journal_exists(&dir));
        assert!(daemon.events().is_empty());
        let answer = json_of(daemon.applies.confirm(3).await);
        assert_eq!(error_code(&answer), "invalid_state", "{answer}");
        assert_eq!(daemon.trial(180).await["result"]["timeout_secs"], 180);
    });
}

#[test]
fn a_trial_is_saved_only_once_confirmed() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(&dir, &display).await;
        let answer = daemon.trial(15).await;
        assert_eq!(answer["result"], json!({"timeout_secs": 15}));
        assert_eq!(
            daemon.events(),
            [json!({"event": "trial_started", "timeout_secs": 15})]
        );
        assert!(daemon.applies.trial_running());
        assert!(shows(&display, &extended_resolved()));
        assert!(profile_names(&dir).is_empty(), "saved before the confirm");
        assert!(journal_exists(&dir), "a trial keeps its record");

        let answer = json_of(daemon.applies.confirm(4).await);
        assert_eq!(answer["result"]["saved"], true, "{answer}");
        assert_eq!(answer["result"]["save"], "created", "{answer}");
        assert!(answer["result"]["fingerprint"].is_string(), "{answer}");
        assert_eq!(
            daemon.events(),
            [json!({"event": "trial_ended", "outcome": "confirmed"})]
        );
        assert!(!daemon.applies.trial_running());
        assert_eq!(profile_names(&dir).len(), 1);
        assert!(!journal_exists(&dir));

        // The timer of the confirmed trial is gone: its deadline passes without effect.
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(shows(&display, &extended_resolved()));
        assert_eq!(daemon.events(), Vec::<Value>::new());
    });
}

/// R-PROF-1: the client hears at the start of a trial that a panel mode was replaced, and
/// again with the confirmation.
#[test]
fn a_trial_of_a_profile_with_a_missing_panel_mode_says_so_as_it_starts() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let daemon = Daemon::start(&dir, &display).await;
        let answer = daemon.apply(extended()).await;
        let name = answer["result"]["profile"].as_str().unwrap().to_owned();
        // As made on a laptop with a 2560x1440 panel.
        let profiles = ProfileStore::new(dir.path().join("config"));
        let mut stored = profiles.profiles().load(&name).unwrap();
        for (id, config) in &mut stored.value.layout.outputs {
            if let OutputConfig::Enabled(settings) = config {
                if *id == MonitorId::Internal {
                    settings.mode = mode(2560, 1440).into();
                } else {
                    settings.position.x = 2560;
                }
            }
        }
        profiles.profiles().save(&mut stored).unwrap();

        let params = TrialApplyParams {
            target: Target::Profile { name },
            timeout_secs: 15,
            expect: None,
        };
        let answer = json_of(daemon.applies.trial_apply(2, params).await);
        let line = "eDP-1: mode 2560x1440 at 60 Hz is not offered, so the panel's preferred \
                    mode 1920x1080 at 60 Hz was used; the profile is unchanged";
        assert_eq!(
            answer["result"],
            json!({"timeout_secs": 15, "panel_modes": [line]})
        );
        let answer = json_of(daemon.applies.confirm(3).await);
        assert_eq!(answer["result"]["warnings"], json!([line]));
    });
}

#[test]
fn a_trial_is_reverted_when_its_time_is_up() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(&dir, &display).await;
        let start = tokio::time::Instant::now();
        daemon.trial(20).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        let ended = daemon.next_event().await;
        assert_eq!(
            ended,
            json!({"event": "trial_ended", "outcome": "timed_out"})
        );
        assert_eq!(start.elapsed(), Duration::from_secs(20));
        assert!(shows(&display, &laptop_resolved()));
        assert!(profile_names(&dir).is_empty());
        assert!(!journal_exists(&dir));
        assert!(!daemon.applies.trial_running());
    });
}

#[test]
fn a_confirmation_at_the_deadline_is_too_late() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(&dir, &display).await;
        daemon.trial(5).await;
        daemon.events();
        tokio::time::advance(Duration::from_secs(5)).await;
        // Whether the timer or the confirmation gets to the engine first, the trial is
        // taken back and the confirmation refused.
        let answer = json_of(daemon.applies.confirm(4).await);
        assert_eq!(error_code(&answer), "invalid_state", "{answer}");
        assert_eq!(
            daemon.next_event().await,
            json!({"event": "trial_ended", "outcome": "timed_out"})
        );
        // A revert after it is late too, but what it asks for holds.
        let answer = json_of(daemon.applies.revert(5).await);
        assert_eq!(
            answer["result"]["warnings"],
            json!(["the trial was already taken back: its time was up"]),
            "{answer}"
        );
        assert!(shows(&display, &laptop_resolved()));
        assert!(profile_names(&dir).is_empty());
        assert!(!daemon.applies.trial_running());
    });
}

#[test]
fn a_trial_can_be_reverted() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(&dir, &display).await;
        daemon.trial(15).await;
        daemon.events();
        let answer = json_of(daemon.applies.revert(5).await);
        assert_eq!(answer["result"], json!({}), "{answer}");
        assert_eq!(
            daemon.events(),
            [json!({"event": "trial_ended", "outcome": "reverted"})]
        );
        assert!(shows(&display, &laptop_resolved()));
        assert!(profile_names(&dir).is_empty());
        assert!(!journal_exists(&dir));
        assert!(!daemon.applies.trial_running());
    });
}

#[test]
fn one_trial_at_a_time_and_no_apply_beside_it() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let daemon = Daemon::start(&dir, &display).await;
        assert_eq!(
            error_code(&json_of(daemon.applies.confirm(1).await)),
            "invalid_state"
        );
        assert_eq!(
            error_code(&json_of(daemon.applies.revert(1).await)),
            "invalid_state"
        );
        daemon.trial(15).await;
        assert_eq!(error_code(&daemon.trial(15).await), "invalid_state");
        assert_eq!(error_code(&daemon.apply(extended()).await), "invalid_state");
        assert_eq!(display.applied().len(), 1);
    });
}

#[test]
fn a_paused_daemon_carries_out_the_applies_a_client_asks_for() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(&dir, &display).await;
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        daemon.events();
        assert_eq!(daemon.apply(extended()).await["result"]["saved"], true);
        assert!(shows(&display, &extended_resolved()));

        let undo = json_of(
            daemon
                .applies
                .apply(
                    3,
                    ApplyParams {
                        target: Target::Layout {
                            layout: crabrandr_core::model::Layout {
                                outputs: [(
                                    crabrandr_core::model::MonitorId::Internal,
                                    crate::testutil::enabled(0, true),
                                )]
                                .into(),
                            },
                        },
                        save: false,
                    },
                )
                .await,
        );
        assert!(undo["result"].is_object(), "{undo}");
        assert_eq!(daemon.trial(15).await["result"]["timeout_secs"], 15);
        assert_eq!(json_of(daemon.applies.revert(4).await)["result"], json!({}));
        daemon.trial(15).await;
        assert_eq!(
            json_of(daemon.applies.confirm(5).await)["result"]["saved"],
            true
        );
        assert!(shows(&display, &extended_resolved()));
        assert!(daemon.pause.is_paused());
        let events: Vec<Value> = daemon.events();
        assert_eq!(
            events
                .iter()
                .filter(|event| event["event"] == "trial_ended")
                .count(),
            2,
            "{events:?}"
        );
    });
}

#[test]
fn a_pause_during_a_trial_answers_at_once_and_the_trial_still_reverts() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(&dir, &display).await;
        let start = tokio::time::Instant::now();
        daemon.trial(10).await;
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        assert_eq!(
            start.elapsed(),
            Duration::ZERO,
            "pause waited for the trial"
        );
        assert!(daemon.applies.trial_running());
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        assert_eq!(daemon.next_event().await["event"], "paused");
        // Taking the trial back is part of the user's trial, paused or not.
        assert_eq!(
            daemon.next_event().await,
            json!({"event": "trial_ended", "outcome": "timed_out"})
        );
        assert_eq!(start.elapsed(), Duration::from_secs(10));
        assert!(shows(&display, &laptop_resolved()));
    });
}

#[test]
fn a_paused_daemon_applies_nothing_by_itself() {
    let dir = TempDir::new();
    let display = laptop_only();
    let hooks = HookRecorder::default();
    let mut config = display_config(dir.path(), &display);
    config.hooks.pre_apply = vec!["pre".to_owned()];
    config.hooks.post_apply = vec!["post".to_owned()];
    config.runner = Box::new(hooks.clone());
    in_virtual_time(async {
        let mut daemon = Daemon::start_with(config).await;
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        daemon.events();
        let applies = daemon.applies.clone();
        let automatic = || async {
            let what = Automatic::Layout {
                source: LayoutSource::Layout(extended()),
                save: true,
            };
            applies.apply_automatic(what).await.result
        };
        let refused = automatic().await.unwrap_err();
        assert!(
            matches!(refused, AutoApplyError::Engine(EngineError::NotStarted)),
            "{refused:?}"
        );
        assert!(display.applied().is_empty());
        assert!(profile_names(&dir).is_empty());
        // The pause gate is passed after `pre_apply`, so that hook ran; nothing followed.
        assert_eq!(hooks.calls(), [("pre".to_owned(), "pre_apply".to_owned())]);
        assert_eq!(daemon.events(), Vec::<Value>::new());

        daemon.pause.resume().unwrap();
        daemon.events();
        let applied = automatic().await.unwrap();
        assert!(
            matches!(&applied, Matched::Applied { applied, .. } if matches!(applied.saved, SaveResult::Created(_))),
            "{applied:?}"
        );
        assert!(shows(&display, &extended_resolved()));
        assert_eq!(
            daemon.events(),
            [json!({"event": "applied", "by": "daemon", "profile": null})]
        );

        // Nor beside a trial the user runs.
        daemon.trial(15).await;
        let refused = automatic().await.unwrap_err();
        assert!(
            matches!(
                refused,
                AutoApplyError::Engine(EngineError::TrialInProgress)
            ),
            "{refused:?}"
        );
    });
}

#[test]
fn the_daemon_runs_the_configured_hooks_around_the_applies_of_clients() {
    let dir = TempDir::new();
    let display = laptop_only();
    let hooks = HookRecorder::default();
    let mut config = display_config(dir.path(), &display);
    config.hooks.pre_apply = vec!["pre".to_owned()];
    config.hooks.post_apply = vec!["post".to_owned()];
    config.runner = Box::new(hooks.clone());
    in_virtual_time(async {
        let daemon = Daemon::start_with(config).await;
        let both = [
            ("pre".to_owned(), "pre_apply".to_owned()),
            ("post".to_owned(), "post_apply".to_owned()),
        ];
        daemon.apply(extended()).await;
        assert_eq!(hooks.calls(), both);
        // A trial runs both; confirming and reverting run none (R-DMN-4).
        daemon.trial(15).await;
        json_of(daemon.applies.confirm(4).await);
        daemon.trial(15).await;
        json_of(daemon.applies.revert(5).await);
        assert_eq!(hooks.calls(), [&both[..], &both[..], &both[..]].concat());
    });
}

#[test]
fn a_trial_cut_short_by_the_daemon_going_down_is_reverted_at_the_next_start() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let daemon = Daemon::start(&dir, &display).await;
        daemon.trial(15).await;
        assert!(shows(&display, &extended_resolved()));
    });
    // The runtime is gone with the timer: the daemon died mid-trial.
    assert!(journal_exists(&dir));
    in_virtual_time(async {
        let daemon = Daemon::start(&dir, &display).await;
        assert!(shows(&display, &laptop_resolved()));
        assert!(!daemon.applies.trial_running());
    });
    assert!(!journal_exists(&dir));
    assert!(profile_names(&dir).is_empty());
}

#[test]
fn a_daemon_leaves_a_trial_alone_while_another_process_holds_the_apply_lock() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        Daemon::start(&dir, &display).await.trial(15).await;
    });
    // The trial now stands for one an editor runs without the daemon, holding the lock.
    assert!(journal_exists(&dir));
    let lock = apply_lock::try_take(&dir.path().join("state"))
        .unwrap()
        .unwrap();
    in_virtual_time(async {
        let config = display_config(dir.path(), &display);
        let start = tokio::spawn(async move { Daemon::start_with(config).await.applies });
        // The wait runs on the blocking pool, under the engine's mutex, in real time: so
        // does this.
        tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_secs(1)))
            .await
            .unwrap();
        assert!(!start.is_finished(), "the daemon waits for the lock");
        assert!(
            shows(&display, &extended_resolved()),
            "the trial is left alone"
        );
        assert!(journal_exists(&dir));
        // The editor is gone: the daemon takes the lock and the trial back.
        drop(lock);
        let applies = start.await.unwrap();
        assert!(shows(&display, &laptop_resolved()));
        assert!(!applies.trial_running());
        // And keeps the lock while it runs.
        assert!(
            apply_lock::try_take(&dir.path().join("state"))
                .unwrap()
                .is_none()
        );
    });
    assert!(!journal_exists(&dir));
}

/// A display config whose connection fails while `reachable` is false, counting attempts.
fn flaky_config(
    dir: &TempDir,
    display: &FakeDisplay,
    reachable: Arc<AtomicBool>,
    attempts: Arc<AtomicUsize>,
) -> DisplayConfig {
    let mut config = display_config(dir.path(), display);
    let mut connect = config.connect;
    config.connect = Box::new(move || {
        attempts.fetch_add(1, SeqCst);
        if reachable.load(SeqCst) {
            connect()
        } else {
            anyhow::bail!("the test keeps the display away")
        }
    });
    config
}

#[test]
fn an_unreachable_display_leaves_the_daemon_answering_a_clear_error() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(false));
    let attempts = Arc::new(AtomicUsize::new(0));
    let config = flaky_config(&dir, &display, reachable.clone(), attempts.clone());
    in_virtual_time(async {
        let daemon = Daemon::start_with(config).await;
        let answer = daemon.apply(extended()).await;
        assert_eq!(error_code(&answer), "internal");
        let message = answer["error"]["message"].as_str().unwrap();
        assert!(message.contains("cannot reach the display"), "{message}");
        assert!(display.applied().is_empty());

        reachable.store(true, SeqCst);
        assert!(daemon.applies.reconnect().await);
        assert_eq!(daemon.apply(extended()).await["result"]["saved"], true);
        assert!(shows(&display, &extended_resolved()));
        assert_eq!(attempts.load(SeqCst), 3);
    });
}

#[test]
fn a_lost_connection_is_replaced_by_the_next_request() {
    let dir = TempDir::new();
    let display = laptop_only();
    let attempts = Arc::new(AtomicUsize::new(0));
    let config = flaky_config(
        &dir,
        &display,
        Arc::new(AtomicBool::new(true)),
        attempts.clone(),
    );
    in_virtual_time(async {
        let daemon = Daemon::start_with(config).await;
        display.drop_connection();
        let answer = daemon.apply(extended()).await;
        assert_eq!(error_code(&answer), "apply_failed", "{answer}");
        assert_eq!(answer["error"]["data"]["rollback"], "not_needed");
        assert_eq!(attempts.load(SeqCst), 1);

        assert_eq!(daemon.apply(extended()).await["result"]["saved"], true);
        assert_eq!(attempts.load(SeqCst), 2);
        assert!(shows(&display, &extended_resolved()));
    });
}

#[test]
fn a_trial_whose_revert_lost_the_connection_is_taken_back_once_the_display_is_back() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(&dir, &display).await;
        let start = tokio::time::Instant::now();
        daemon.trial(10).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        display.drop_connection();
        // The timer fires; taking the trial back fails with the connection.
        let failed = daemon.next_event().await;
        assert_eq!(failed["event"], "apply_failed", "{failed}");
        assert_eq!(failed["rollback"], "unknown");
        assert!(daemon.applies.trial_running());
        assert!(daemon.applies.revert_pending());
        assert!(shows(&display, &extended_resolved()));
        assert!(journal_exists(&dir));

        // The daemon connects again by itself, and the recovery takes the trial back.
        assert_eq!(
            daemon.next_event().await,
            json!({"event": "trial_ended", "outcome": "timed_out"})
        );
        assert_eq!(start.elapsed(), Duration::from_secs(10) + REVERT_RETRY);
        assert!(!daemon.applies.trial_running());
        assert!(!daemon.applies.revert_pending());
        assert!(shows(&display, &laptop_resolved()));
        assert!(!journal_exists(&dir));
        assert!(profile_names(&dir).is_empty());
    });
}

#[test]
fn a_trial_whose_time_is_up_while_the_display_is_away_is_reverted_once_it_is_back() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let attempts = Arc::new(AtomicUsize::new(0));
    let config = flaky_config(&dir, &display, reachable.clone(), attempts.clone());
    in_virtual_time(async {
        let mut daemon = Daemon::start_with(config).await;
        daemon.trial(10).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        reachable.store(false, SeqCst);
        display.drop_connection();
        assert_eq!(daemon.next_event().await["event"], "apply_failed");

        // Longer than the bound for a record that cannot be read, the display is still
        // away: the revert is pending, and a client asking to apply hears why nothing
        // happens. A display can come back, so there is no bound.
        tokio::time::sleep(UNREAD_LIMIT * 2).await;
        assert!(attempts.load(SeqCst) > 2, "no retries");
        assert!(daemon.applies.trial_running());
        assert!(daemon.applies.revert_pending());
        let answer = daemon.apply(extended()).await;
        assert!(
            answer["error"]["message"]
                .as_str()
                .unwrap()
                .contains("cannot reach the display"),
            "{answer}"
        );
        assert!(journal_exists(&dir));

        reachable.store(true, SeqCst);
        let back = tokio::time::Instant::now();
        assert_eq!(
            daemon.next_event().await,
            json!({"event": "trial_ended", "outcome": "timed_out"})
        );
        assert!(back.elapsed() <= REVERT_RETRY, "{:?}", back.elapsed());
        assert!(!daemon.applies.revert_pending());
        assert!(!daemon.applies.trial_running());
        assert!(shows(&display, &laptop_resolved()));
        assert!(!journal_exists(&dir));
    });
}

#[test]
fn a_revert_after_the_pending_revert_went_through_succeeds_and_says_so() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let attempts = Arc::new(AtomicUsize::new(0));
    let config = flaky_config(&dir, &display, reachable.clone(), attempts.clone());
    in_virtual_time(async {
        let mut daemon = Daemon::start_with(config).await;
        daemon.trial(10).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        reachable.store(false, SeqCst);
        display.drop_connection();
        assert_eq!(daemon.next_event().await["event"], "apply_failed");
        assert!(daemon.applies.revert_pending());
        reachable.store(true, SeqCst);
        assert_eq!(
            daemon.next_event().await,
            json!({"event": "trial_ended", "outcome": "timed_out"})
        );
        let applied = display.applied().len();

        // The user's revert comes after the daemon's went through: the trial is back.
        let answer = json_of(daemon.applies.revert(7).await);
        assert_eq!(
            answer["result"],
            json!({"warnings": ["the trial was already taken back: its time was up"]}),
            "{answer}"
        );
        assert_eq!(display.applied().len(), applied, "nothing applied again");
        assert_eq!(daemon.events(), Vec::<Value>::new());
        assert!(shows(&display, &laptop_resolved()));
    });
}

#[test]
fn a_revert_after_the_time_was_up_succeeds_until_something_else_is_applied() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(&dir, &display).await;
        daemon.trial(5).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        assert_eq!(
            daemon.next_event().await,
            json!({"event": "trial_ended", "outcome": "timed_out"})
        );
        for id in [5, 6] {
            let answer = json_of(daemon.applies.revert(id).await);
            assert_eq!(
                answer["result"]["warnings"],
                json!(["the trial was already taken back: its time was up"]),
                "{answer}"
            );
        }
        // A confirmation is too late all the same.
        let answer = json_of(daemon.applies.confirm(7).await);
        assert_eq!(error_code(&answer), "invalid_state", "{answer}");

        // Once something else is applied there is no trial to speak of.
        assert_eq!(daemon.apply(extended()).await["result"]["saved"], true);
        let answer = json_of(daemon.applies.revert(8).await);
        assert_eq!(error_code(&answer), "invalid_state", "{answer}");
        assert!(shows(&display, &extended_resolved()));
    });
}

/// A backend whose `query` fails with a request error (the connection stays up) when it is
/// the `fail_on`-th query on this connection; 0 fails none.
struct FailingQuery {
    inner: Box<dyn DisplayBackend>,
    queries: AtomicUsize,
    fail_on: Arc<AtomicUsize>,
}

impl DisplayBackend for FailingQuery {
    fn query(&self) -> Result<Vec<crabrandr_core::model::Output>, BackendError> {
        let number = self.queries.fetch_add(1, SeqCst) + 1;
        if number == self.fail_on.load(SeqCst) {
            return Err(BackendError::Request(
                "the test fails this query".to_owned(),
            ));
        }
        self.inner.query()
    }

    fn apply(&mut self, layout: &ResolvedLayout) -> Result<(), ApplyError> {
        self.inner.apply(layout)
    }

    fn subscribe(&self) -> Result<crabrandr_core::backend::EventReceiver, BackendError> {
        self.inner.subscribe()
    }
}

/// [`flaky_config`] whose connections fail the `fail_on`-th query ([`FailingQuery`]).
fn failing_query_config(
    dir: &TempDir,
    display: &FakeDisplay,
    reachable: Arc<AtomicBool>,
    fail_on: Arc<AtomicUsize>,
) -> DisplayConfig {
    let mut config = flaky_config(dir, display, reachable, Arc::default());
    let mut connect = config.connect;
    config.connect = Box::new(move || {
        let inner = connect()?;
        Ok(Box::new(FailingQuery {
            inner,
            queries: AtomicUsize::new(0),
            fail_on: fail_on.clone(),
        }) as Box<dyn DisplayBackend>)
    });
    config
}

/// Runs a trial whose time is up while the display is away, so its revert is pending, and
/// returns the daemon with the display reachable again (`reachable`).
async fn pending_revert(
    config: DisplayConfig,
    display: &FakeDisplay,
    reachable: &AtomicBool,
) -> Daemon {
    let mut daemon = Daemon::start_with(config).await;
    daemon.trial(10).await;
    assert_eq!(daemon.next_event().await["event"], "trial_started");
    reachable.store(false, SeqCst);
    display.drop_connection();
    assert_eq!(daemon.next_event().await["event"], "apply_failed");
    assert!(daemon.applies.revert_pending());
    daemon
}

/// After a pending revert's recovery did not bring the layout before back: the revert is
/// still pending and the daemon keeps trying, no `trial_ended` went out, and a `revert`
/// answers what is in the way (`why`) instead of "already taken back".
async fn assert_still_pending(daemon: &mut Daemon, why: &str) {
    tokio::time::sleep(REVERT_RETRY * 3).await;
    assert!(daemon.applies.revert_pending());
    assert!(daemon.applies.trial_running());
    let events = daemon.events();
    assert!(
        !events.iter().any(|event| event["event"] == "trial_ended"),
        "{events:?}"
    );
    let answer = json_of(daemon.applies.revert(7).await);
    assert_eq!(error_code(&answer), "internal", "{answer}");
    let message = answer["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with("the trial could not be taken back: ") && message.contains(why),
        "{message}"
    );
    assert!(daemon.applies.revert_pending());
}

/// Once the way is clear, the next try takes the trial back, and a late `revert` says so.
async fn assert_taken_back(daemon: &mut Daemon, display: &FakeDisplay) {
    assert_eq!(
        daemon.next_event().await,
        json!({"event": "trial_ended", "outcome": "timed_out"})
    );
    assert!(!daemon.applies.revert_pending());
    assert!(!daemon.applies.trial_running());
    assert!(shows(display, &laptop_resolved()));
    let answer = json_of(daemon.applies.revert(8).await);
    assert_eq!(
        answer["result"]["warnings"],
        json!([LATE_REVERT]),
        "{answer}"
    );
}

/// The panel alone, as [`laptop_resolved`] shows it.
fn laptop() -> Layout {
    Layout {
        outputs: [(
            crabrandr_core::model::MonitorId::Internal,
            crate::testutil::enabled(0, true),
        )]
        .into(),
    }
}

/// After a pending revert met a record that can never tell the layout before (`why`): the
/// trial ended unsaved with `revert_failed`, never `timed_out` or `reverted`, and `status`
/// and a later `revert` say its layout is still shown. Returns the event's message.
async fn assert_revert_failed(daemon: &mut Daemon, dir: &TempDir, why: &str) -> String {
    let event = daemon.next_event().await;
    assert_eq!(event["event"], "trial_ended", "{event}");
    assert_eq!(event["outcome"], "revert_failed", "{event}");
    let message = event["message"].as_str().unwrap().to_owned();
    assert!(message.contains(why), "{message}");
    tokio::time::sleep(REVERT_RETRY * 3).await;
    let events = daemon.events();
    assert!(
        !events.iter().any(|event| event["event"] == "trial_ended"),
        "{events:?}"
    );
    assert!(!daemon.applies.revert_pending());
    assert!(!daemon.applies.trial_running());
    assert_eq!(daemon.applies.revert_failed().as_deref(), Some(&*message));
    assert!(profile_names(dir).is_empty(), "the trial is not saved");

    // `confirm` says the same as `revert`: the trial's layout is on screen, unsaved.
    for answer in [
        json_of(daemon.applies.revert(7).await),
        json_of(daemon.applies.confirm(7).await),
    ] {
        assert_eq!(error_code(&answer), "internal", "{answer}");
        assert_eq!(
            answer["error"]["message"],
            format!("{REVERT_FAILED}: {message}"),
            "{answer}"
        );
    }
    assert!(daemon.applies.revert_failed().is_some());
    message
}

/// After [`assert_revert_failed`]: an apply is accepted, and ends what `revert` said.
async fn assert_applies_again(daemon: &Daemon, display: &FakeDisplay) {
    let answer = daemon.apply(laptop()).await;
    assert_eq!(answer["result"]["saved"], true, "{answer}");
    assert_eq!(daemon.applies.revert_failed(), None);
    let applied = display.applied();
    assert!(applied.last().is_some_and(|layout| shows(display, layout)));
    let answer = json_of(daemon.applies.revert(8).await);
    assert_eq!(error_code(&answer), "invalid_state", "{answer}");
}

/// A pending revert whose record `spoil` loses before the display is back: the trial is
/// taken back all the same, from the daemon's copy of the layout before.
fn a_pending_revert_with_a_lost_record_is_taken_back(spoil: impl FnOnce(&std::path::Path)) {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let config = flaky_config(&dir, &display, reachable.clone(), Arc::default());
    let journal = dir.path().join("state").join(JOURNAL_FILE);
    in_virtual_time(async {
        let mut daemon = pending_revert(config, &display, &reachable).await;
        spoil(&journal);
        reachable.store(true, SeqCst);

        assert_taken_back(&mut daemon, &display).await;
        assert_eq!(daemon.applies.revert_failed(), None);
        assert!(!journal.is_file(), "no record is left behind");
        assert!(profile_names(&dir).is_empty(), "the trial is not saved");
    });
}

#[test]
fn a_pending_revert_whose_record_is_gone_is_taken_back() {
    a_pending_revert_with_a_lost_record_is_taken_back(|journal| {
        std::fs::remove_file(journal).unwrap();
    });
}

#[test]
fn a_pending_revert_whose_record_is_not_parsable_is_taken_back() {
    a_pending_revert_with_a_lost_record_is_taken_back(|journal| {
        std::fs::write(journal, "not a record").unwrap();
    });
}

/// Puts a directory where the record was.
fn make_record_a_directory(journal: &std::path::Path) {
    std::fs::remove_file(journal).unwrap();
    std::fs::create_dir(journal).unwrap();
}

#[test]
fn a_pending_revert_whose_record_is_a_directory_is_taken_back() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let config = flaky_config(&dir, &display, reachable.clone(), Arc::default());
    let journal = dir.path().join("state").join(JOURNAL_FILE);
    in_virtual_time(async {
        let mut daemon = pending_revert(config, &display, &reachable).await;
        make_record_a_directory(&journal);
        reachable.store(true, SeqCst);

        assert_taken_back(&mut daemon, &display).await;
        // Without a record nothing more is applied (R-X11-3), and the answer says what
        // to do about what is in the way.
        let answer = daemon.apply(extended()).await;
        assert_eq!(error_code(&answer), "internal", "{answer}");
        assert_eq!(
            answer["error"]["message"],
            format!(
                "apply record: {}: it is a directory; remove it",
                journal.display()
            ),
            "{answer}"
        );
        assert!(shows(&display, &laptop_resolved()));

        std::fs::remove_dir(&journal).unwrap();
        assert_eq!(daemon.apply(extended()).await["result"]["saved"], true);
    });
}

#[test]
fn a_trial_whose_layout_before_fails_and_whose_record_is_a_directory_says_to_remove_it() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let config = flaky_config(&dir, &display, reachable.clone(), Arc::default());
    let journal = dir.path().join("state").join(JOURNAL_FILE);
    in_virtual_time(async {
        let mut daemon = pending_revert(config, &display, &reachable).await;
        make_record_a_directory(&journal);
        fail_the_layout_before(&display);
        reachable.store(true, SeqCst);

        // The layout before cannot be had: the trial ends, though the path cannot be
        // cleared, and the message says how to.
        let message = assert_revert_failed(
            &mut daemon,
            &dir,
            "the layout before it could not be applied again: ",
        )
        .await;
        assert!(
            message.contains(&format!(
                "{}: it is a directory; remove it",
                journal.display()
            )),
            "{message}"
        );
    });
}

#[test]
fn a_pending_revert_whose_record_is_a_fifo_is_taken_back() {
    // In a thread of its own: a read that blocks fails the test instead of hanging it.
    let (sender, receiver) = std::sync::mpsc::channel();
    let test = std::thread::spawn(move || {
        a_pending_revert_with_a_lost_record_is_taken_back(|journal| {
            std::fs::remove_file(journal).unwrap();
            rustix::fs::mkfifoat(rustix::fs::CWD, journal, rustix::fs::Mode::RWXU).unwrap();
        });
        sender.send(()).unwrap();
    });
    // A panic in the test drops the sender: that is reported by the join, not as a block.
    let waited = receiver.recv_timeout(std::time::Duration::from_secs(10));
    assert_ne!(
        waited,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout),
        "reading the record blocked"
    );
    test.join().unwrap();
}

#[test]
fn a_record_on_disk_counts_before_the_copy_in_memory() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let config = flaky_config(&dir, &display, reachable.clone(), Arc::default());
    let state = dir.path().join("state");
    // Not the layout before the trial: the external monitor alone.
    let newer = ResolvedLayout {
        outputs: [
            (ConnectorName::new("eDP-1"), OutputConfig::Disabled),
            (
                ConnectorName::new("DP-1"),
                crate::testutil::enabled(0, true),
            ),
        ]
        .into(),
    };
    in_virtual_time(async {
        let mut daemon = pending_revert(config, &display, &reachable).await;
        recovery::ApplyJournal::new(&state)
            .write(&ApplyRecord {
                kind: RecordKind::Trial,
                previous: newer.clone(),
                target: extended_resolved(),
            })
            .unwrap();
        reachable.store(true, SeqCst);

        assert_eq!(daemon.next_event().await["event"], "trial_ended");
        assert!(shows(&display, &newer), "the record on disk was not used");
    });
}

#[test]
fn the_copy_in_memory_is_of_the_trial_that_is_running() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let config = flaky_config(&dir, &display, reachable.clone(), Arc::default());
    let journal = dir.path().join("state").join(JOURNAL_FILE);
    in_virtual_time(async {
        // The first trial starts from the panel alone.
        let mut daemon = Daemon::start_with(config).await;
        daemon.trial(10).await;
        daemon.applies.confirm(3).await;
        // The second starts from both outputs, and tries the panel alone.
        let params = TrialApplyParams {
            target: Target::Layout { layout: laptop() },
            timeout_secs: 10,
            expect: None,
        };
        daemon.applies.trial_apply(4, params).await;
        daemon.events();
        reachable.store(false, SeqCst);
        display.drop_connection();
        assert_eq!(daemon.next_event().await["event"], "apply_failed");
        std::fs::remove_file(&journal).unwrap();
        reachable.store(true, SeqCst);

        assert_eq!(daemon.next_event().await["event"], "trial_ended");
        assert!(shows(&display, &extended_resolved()));
    });
}

#[test]
fn the_copy_in_memory_is_not_applied_once_the_layout_before_came_back() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let fail_on = Arc::new(AtomicUsize::new(0));
    let config = failing_query_config(&dir, &display, reachable.clone(), fail_on.clone());
    in_virtual_time(async {
        let mut daemon = pending_revert(config, &display, &reachable).await;
        fail_on.store(2, SeqCst);
        reachable.store(true, SeqCst);
        assert_still_pending(&mut daemon, "cannot check that an output is lit").await;
        // Someone else changes the screen; the record went with the layout before.
        display.backend().apply(&extended_resolved()).unwrap();
        fail_on.store(0, SeqCst);

        assert_eq!(daemon.next_event().await["event"], "trial_ended");
        assert!(shows(&display, &extended_resolved()));
    });
}

#[test]
fn a_trial_that_cannot_be_taken_back_still_gets_an_output_lit() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let config = flaky_config(&dir, &display, reachable.clone(), Arc::default());
    in_virtual_time(async {
        let mut daemon = pending_revert(config, &display, &reachable).await;
        // While the display is away, the panel goes off and the external monitor, then
        // the only output lit, goes: the layout before, which names it, cannot be had.
        let external_only = ResolvedLayout {
            outputs: [
                (ConnectorName::new("eDP-1"), OutputConfig::Disabled),
                (
                    ConnectorName::new("DP-1"),
                    crate::testutil::enabled(0, true),
                ),
            ]
            .into(),
        };
        display.backend().apply(&external_only).unwrap();
        display.remove(&ConnectorName::new("DP-1"));
        reachable.store(true, SeqCst);

        let message = assert_revert_failed(
            &mut daemon,
            &dir,
            "the layout before it could not be applied again: ",
        )
        .await;
        assert!(
            message.ends_with("; no output was lit; switched on eDP-1"),
            "{message}"
        );
        assert_applies_again(&daemon, &display).await;
    });
}

#[test]
fn a_pending_revert_whose_record_cannot_be_read_waits_and_refuses_applies() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let config = flaky_config(&dir, &display, reachable.clone(), Arc::default());
    let journal = dir.path().join("state").join(JOURNAL_FILE);
    in_virtual_time(async {
        let mut daemon = pending_revert(config, &display, &reachable).await;
        let record = std::fs::read(&journal).unwrap();
        // A link to itself: reading fails with an I/O error, as it does for root too.
        std::fs::remove_file(&journal).unwrap();
        std::os::unix::fs::symlink(&journal, &journal).unwrap();
        reachable.store(true, SeqCst);

        assert_still_pending(&mut daemon, "the apply record could not be read").await;
        assert!(
            shows(&display, &extended_resolved()),
            "the trial is still shown"
        );
        let answer = daemon.apply(laptop()).await;
        assert_eq!(error_code(&answer), "internal", "{answer}");
        let message = answer["error"]["message"].as_str().unwrap();
        assert!(
            message.starts_with("the trial could not be taken back: "),
            "{message}"
        );
        assert!(shows(&display, &extended_resolved()));
        assert_eq!(daemon.applies.revert_failed(), None);

        std::fs::remove_file(&journal).unwrap();
        std::fs::write(&journal, record).unwrap();
        assert_taken_back(&mut daemon, &display).await;
        assert!(!journal_exists(&dir));
    });
}

#[test]
fn a_pending_revert_whose_recovery_fails_stays_pending_and_is_tried_again() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let fail_on = Arc::new(AtomicUsize::new(0));
    let config = failing_query_config(&dir, &display, reachable.clone(), fail_on.clone());
    in_virtual_time(async {
        let mut daemon = pending_revert(config, &display, &reachable).await;
        fail_on.store(1, SeqCst);
        reachable.store(true, SeqCst);

        assert_still_pending(&mut daemon, "the test fails this query").await;
        assert!(
            shows(&display, &extended_resolved()),
            "the trial is still shown"
        );
        assert!(journal_exists(&dir));

        fail_on.store(0, SeqCst);
        assert_taken_back(&mut daemon, &display).await;
        assert!(!journal_exists(&dir));
    });
}

#[test]
fn a_pending_revert_is_over_only_once_an_output_is_known_lit() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let fail_on = Arc::new(AtomicUsize::new(0));
    let config = failing_query_config(&dir, &display, reachable.clone(), fail_on.clone());
    in_virtual_time(async {
        let mut daemon = pending_revert(config, &display, &reachable).await;
        // The record is used and removed; the check for a dark screen cannot query.
        fail_on.store(2, SeqCst);
        reachable.store(true, SeqCst);

        assert_still_pending(&mut daemon, "cannot check that an output is lit").await;
        assert!(
            shows(&display, &laptop_resolved()),
            "the layout before is back"
        );
        assert!(!journal_exists(&dir));

        // Without the record, the next try still knows the layout before came back.
        fail_on.store(0, SeqCst);
        assert_taken_back(&mut daemon, &display).await;
    });
}

#[test]
fn a_new_trial_ends_what_a_late_revert_may_take_back() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(&dir, &display).await;
        daemon.trial(5).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        assert_eq!(
            daemon.next_event().await,
            json!({"event": "trial_ended", "outcome": "timed_out"})
        );
        daemon.trial(5).await;
        let answer = json_of(daemon.applies.confirm(3).await);
        assert_eq!(answer["result"]["saved"], true, "{answer}");

        let answer = json_of(daemon.applies.revert(4).await);
        assert_eq!(error_code(&answer), "invalid_state", "{answer}");
        assert!(shows(&display, &extended_resolved()));
    });
}

#[test]
fn an_apply_of_the_daemon_ends_what_a_late_revert_may_take_back() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(&dir, &display).await;
        daemon.trial(5).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        assert_eq!(
            daemon.next_event().await,
            json!({"event": "trial_ended", "outcome": "timed_out"})
        );
        daemon
            .applies
            .apply_automatic(Automatic::Layout {
                source: LayoutSource::Layout(extended()),
                save: true,
            })
            .await
            .result
            .unwrap();

        let answer = json_of(daemon.applies.revert(4).await);
        assert_eq!(error_code(&answer), "invalid_state", "{answer}");
        assert!(shows(&display, &extended_resolved()));
    });
}

#[test]
fn a_pending_revert_whose_record_is_not_utf8_is_taken_back() {
    a_pending_revert_with_a_lost_record_is_taken_back(|journal| {
        std::fs::write(journal, [0xff, 0xfe, 0x00, 0xff]).unwrap();
    });
}

#[test]
fn a_pending_revert_whose_state_directory_is_a_file_is_taken_back() {
    a_pending_revert_with_a_lost_record_is_taken_back(|journal| {
        let state = journal.parent().unwrap();
        std::fs::remove_dir_all(state).unwrap();
        std::fs::write(state, "not a directory").unwrap();
    });
}

/// A pending revert whose record `spoil` keeps from being read (an I/O error, not a
/// verdict on the record): the revert stays pending and applies are refused, until
/// it stayed unread for [`UNREAD_LIMIT`]; then the trial ends unreverted, the file left
/// where it is. `restore` undoes `spoil`.
///
/// Root reads a file whatever its mode. Where `spoil` leaves the record readable, the
/// record becomes a link to `/proc/self/mem`, a regular file whose start no one can read,
/// so the test still sees an unreadable regular file and never passes without one.
fn a_pending_revert_whose_record_stays_unread_ends_after_the_bound(
    spoil: impl FnOnce(&std::path::Path),
    restore: impl FnOnce(&std::path::Path),
) {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let config = flaky_config(&dir, &display, reachable.clone(), Arc::default());
    let journal = dir.path().join("state").join(JOURNAL_FILE);
    in_virtual_time(async {
        let mut daemon = pending_revert(config, &display, &reachable).await;
        spoil(&journal);
        let restore = if std::fs::read(&journal).is_ok() {
            restore(&journal);
            std::fs::remove_file(&journal).unwrap();
            std::os::unix::fs::symlink("/proc/self/mem", &journal).unwrap();
            let read = std::fs::read(&journal);
            assert!(read.is_err(), "cannot make the record unreadable");
            assert!(std::fs::metadata(&journal).unwrap().is_file());
            None
        } else {
            Some(restore)
        };
        reachable.store(true, SeqCst);
        let start = tokio::time::Instant::now();

        assert_still_pending(&mut daemon, "the apply record could not be read").await;
        let answer = daemon.apply(laptop()).await;
        let message = answer["error"]["message"].as_str().unwrap();
        assert!(
            message.starts_with("the trial could not be taken back: "),
            "{message}"
        );

        assert_revert_failed(
            &mut daemon,
            &dir,
            &format!(
                "the layout before it is unknown: its record could not be read for {} s: ",
                UNREAD_LIMIT.as_secs()
            ),
        )
        .await;
        assert!(
            // The first try comes one retry after the display is back; the checks above
            // wait three more.
            start.elapsed() <= UNREAD_LIMIT + REVERT_RETRY * 4,
            "{:?}",
            start.elapsed()
        );
        assert!(
            shows(&display, &extended_resolved()),
            "the trial is still shown"
        );
        if let Some(restore) = restore {
            restore(&journal);
        }
        let left = std::fs::symlink_metadata(&journal).expect("the record is left where it is");
        // The engine cannot write its record through a link that leads nowhere it can
        // write: it would refuse to apply. The user removes it.
        if left.file_type().is_symlink() {
            std::fs::remove_file(&journal).unwrap();
        }
        assert_applies_again(&daemon, &display).await;
    });
}

#[test]
fn a_pending_revert_whose_record_may_not_be_read_ends_after_the_bound() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |mode| {
        move |journal: &std::path::Path| {
            std::fs::set_permissions(journal, std::fs::Permissions::from_mode(mode)).unwrap();
        }
    };
    a_pending_revert_whose_record_stays_unread_ends_after_the_bound(mode(0o000), mode(0o600));
}

#[test]
fn a_pending_revert_whose_state_directory_may_not_be_entered_ends_after_the_bound() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |mode| {
        move |journal: &std::path::Path| {
            let state = journal.parent().unwrap();
            std::fs::set_permissions(state, std::fs::Permissions::from_mode(mode)).unwrap();
        }
    };
    a_pending_revert_whose_record_stays_unread_ends_after_the_bound(mode(0o000), mode(0o700));
}

#[test]
fn a_pending_revert_whose_record_links_to_itself_ends_after_the_bound() {
    a_pending_revert_whose_record_stays_unread_ends_after_the_bound(
        |journal| {
            std::fs::remove_file(journal).unwrap();
            std::os::unix::fs::symlink(journal, journal).unwrap();
        },
        |_| {},
    );
}

#[test]
fn a_pending_revert_whose_layout_before_fails_ends_the_trial_with_why() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let config = flaky_config(&dir, &display, reachable.clone(), Arc::default());
    in_virtual_time(async {
        let mut daemon = pending_revert(config, &display, &reachable).await;
        let steps = display.steps(&laptop_resolved());
        display.fail_apply_at(steps[0].clone(), "the monitor says no");
        reachable.store(true, SeqCst);

        // The first try applies the layout before, which fails and is rolled back; the
        // engine removes the record, so the trial ends at once, with the real reason (not
        // "its record is gone", as the next try would find).
        let message = assert_revert_failed(
            &mut daemon,
            &dir,
            "the layout before it could not be applied again: ",
        )
        .await;
        assert!(message.contains("the monitor says no"), "{message}");
        assert!(!journal_exists(&dir));
        assert!(shows(&display, &extended_resolved()));
        assert_applies_again(&daemon, &display).await;
    });
}

#[test]
fn a_pending_revert_is_over_only_once_the_dark_screen_check_succeeded() {
    use crabrandr_core::lid::{LidReading, LidState};
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let closed = Arc::new(AtomicBool::new(false));
    let mut config = flaky_config(&dir, &display, reachable.clone(), Arc::default());
    let lid = closed.clone();
    config.lid = Box::new(move || {
        Some(LidReading::Lid(if lid.load(SeqCst) {
            LidState::Closed
        } else {
            LidState::Open
        }))
    });
    in_virtual_time(async {
        let mut daemon = pending_revert(config, &display, &reachable).await;
        // The lid is shut while the display is away: once the panel alone is back, the
        // external monitor must be switched on, and that fails once.
        closed.store(true, SeqCst);
        let dp1 = ConnectorName::new("DP-1");
        display.fail_apply_at(Step::on(dp1.clone(), ApplyStep::Configure), "no signal");
        reachable.store(true, SeqCst);

        let answer = json_of(daemon.applies.revert(7).await);
        assert_eq!(error_code(&answer), "internal", "{answer}");
        let message = answer["error"]["message"].as_str().unwrap();
        assert!(
            message.starts_with("the trial could not be taken back: ")
                && message.contains("switching on DP-1 failed"),
            "{message}"
        );
        assert!(daemon.applies.revert_pending());
        assert!(
            shows(&display, &laptop_resolved()),
            "the layout before is back"
        );

        // The next try switches the monitor on and the trial is over.
        assert_eq!(
            daemon.next_event().await,
            json!({"event": "trial_ended", "outcome": "timed_out"})
        );
        assert!(!daemon.applies.trial_running());
        let outputs = display.backend().query().unwrap();
        let lit = outputs
            .iter()
            .find(|output| output.connector == dp1)
            .unwrap();
        assert!(lit.current.is_enabled());
    });
}

#[test]
fn a_finished_revert_leaves_nothing_for_the_next_trial() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let fail_on = Arc::new(AtomicUsize::new(0));
    let config = failing_query_config(&dir, &display, reachable.clone(), fail_on.clone());
    let journal = dir.path().join("state").join(JOURNAL_FILE);
    in_virtual_time(async {
        // The first trial's layout before comes back in one try, the trial ends in the
        // next.
        let mut daemon = pending_revert(config, &display, &reachable).await;
        fail_on.store(2, SeqCst);
        reachable.store(true, SeqCst);
        assert_still_pending(&mut daemon, "cannot check that an output is lit").await;
        fail_on.store(0, SeqCst);
        assert_taken_back(&mut daemon, &display).await;

        // A second trial whose record is lost while its revert is pending: nothing of the
        // first one says its layout before is back.
        daemon.trial(10).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        reachable.store(false, SeqCst);
        display.drop_connection();
        assert_eq!(daemon.next_event().await["event"], "apply_failed");
        std::fs::remove_file(&journal).unwrap();
        reachable.store(true, SeqCst);
        assert_taken_back(&mut daemon, &display).await;
    });
}

#[test]
fn a_paused_apply_of_the_daemon_leaves_a_late_revert_its_answer() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(&dir, &display).await;
        daemon.trial(5).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        assert_eq!(
            daemon.next_event().await,
            json!({"event": "trial_ended", "outcome": "timed_out"})
        );
        daemon.pause.pause(PAUSE_WAIT).await.unwrap();
        let refused = daemon
            .applies
            .apply_automatic(Automatic::Layout {
                source: LayoutSource::Layout(extended()),
                save: true,
            })
            .await
            .result;
        assert!(matches!(
            refused,
            Err(AutoApplyError::Engine(EngineError::NotStarted))
        ));
        let answer = json_of(daemon.applies.revert(4).await);
        assert_eq!(
            answer["result"]["warnings"],
            json!([LATE_REVERT]),
            "{answer}"
        );
    });
}

// --- A revert that fails with the display reachable --------------------------------------

/// Makes the next apply of the layout before (the panel alone, from the trial) fail at its
/// first step; the backend rolls it back, so the trial's layout stays.
fn fail_the_layout_before(display: &FakeDisplay) {
    let steps = display.steps(&laptop_resolved());
    display.fail_apply_at(steps[0].clone(), "the monitor says no");
}

/// After a revert that failed with the display reachable: the `apply_failed` that says
/// why, then the trial ends unreverted, as in [`assert_revert_failed`]; an apply refused
/// before anything changed does not end that, an apply does.
async fn assert_failed_revert_ends_the_trial(
    daemon: &mut Daemon,
    dir: &TempDir,
    display: &FakeDisplay,
) {
    let failed = daemon.next_event().await;
    assert_eq!(failed["event"], "apply_failed", "{failed}");
    assert_eq!(failed["rollback"], "succeeded", "{failed}");
    assert_revert_failed(
        daemon,
        dir,
        "the layout before it could not be applied again: step",
    )
    .await;
    assert!(
        shows(display, &extended_resolved()),
        "the trial is still shown"
    );
    assert!(!journal_exists(dir));

    let params = ApplyParams {
        target: Target::Profile {
            name: "no-such-profile".into(),
        },
        save: false,
    };
    let answer = json_of(daemon.applies.apply(9, params).await);
    assert_eq!(error_code(&answer), "apply_failed", "{answer}");
    assert!(
        daemon.applies.revert_failed().is_some(),
        "nothing was applied"
    );
    let answer = json_of(daemon.applies.revert(10).await);
    assert!(
        answer["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with(REVERT_FAILED),
        "{answer}"
    );
    assert_applies_again(daemon, display).await;
}

#[test]
fn a_trial_whose_revert_fails_at_the_deadline_ends_unreverted() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(&dir, &display).await;
        daemon.trial(5).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        fail_the_layout_before(&display);
        assert_failed_revert_ends_the_trial(&mut daemon, &dir, &display).await;
    });
}

#[test]
fn a_trial_whose_requested_revert_fails_ends_unreverted() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(&dir, &display).await;
        daemon.trial(180).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        fail_the_layout_before(&display);
        let answer = json_of(daemon.applies.revert(5).await);
        assert_eq!(error_code(&answer), "apply_failed", "{answer}");
        assert_failed_revert_ends_the_trial(&mut daemon, &dir, &display).await;
    });
}

#[test]
fn a_trial_whose_revert_on_a_late_confirmation_fails_ends_unreverted() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(&dir, &display).await;
        daemon.trial(5).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        fail_the_layout_before(&display);
        tokio::time::advance(Duration::from_secs(5)).await;
        // The confirmation gets to the engine before the timer: it takes the trial back.
        let answer = json_of(daemon.applies.confirm(4).await);
        assert_eq!(error_code(&answer), "apply_failed", "{answer}");
        assert_failed_revert_ends_the_trial(&mut daemon, &dir, &display).await;
    });
}

#[test]
fn a_revert_whose_rollback_failed_is_over_once_the_recovery_brought_the_layout_before_back() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(&dir, &display).await;
        daemon.trial(180).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        fail_the_layout_before(&display);
        display.fail_rollback("the rollback says no");
        let answer = json_of(daemon.applies.revert(5).await);
        assert_eq!(error_code(&answer), "apply_failed", "{answer}");
        assert_eq!(answer["error"]["data"]["rollback"], "failed");
        // The engine's recovery applied the layout before again from the record.
        let events = daemon.events();
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0]["event"], "apply_failed");
        assert_eq!(
            events[1],
            json!({"event": "trial_ended", "outcome": "reverted"})
        );
        assert!(shows(&display, &laptop_resolved()));
        assert!(!daemon.applies.trial_running());
        assert_eq!(daemon.applies.revert_failed(), None);
        assert!(!journal_exists(&dir));
    });
}

// --- Review round 4 ------------------------------------------------------------------------

/// A backend that loses its connection at the first query after the layout before (the
/// panel alone) was applied successfully, while `armed`: the query of the check for a dark
/// screen, right after a recovery brought the layout before back. Fires once.
struct LoseAfterReapply {
    inner: Box<dyn DisplayBackend>,
    armed: Arc<AtomicBool>,
    reapplied: AtomicBool,
}

impl DisplayBackend for LoseAfterReapply {
    fn query(&self) -> Result<Vec<crabrandr_core::model::Output>, BackendError> {
        if self.reapplied.swap(false, SeqCst) && self.armed.swap(false, SeqCst) {
            return Err(BackendError::ConnectionLost(
                "the test loses the connection".to_owned(),
            ));
        }
        self.inner.query()
    }

    fn apply(&mut self, layout: &ResolvedLayout) -> Result<(), ApplyError> {
        self.inner.apply(layout)?;
        if self.armed.load(SeqCst) && recovery::shows(&self.inner.query()?, &laptop_resolved()) {
            self.reapplied.store(true, SeqCst);
        }
        Ok(())
    }

    fn subscribe(&self) -> Result<crabrandr_core::backend::EventReceiver, BackendError> {
        self.inner.subscribe()
    }
}

/// [`flaky_config`] whose connections are [`LoseAfterReapply`].
fn lose_after_reapply_config(
    dir: &TempDir,
    display: &FakeDisplay,
    reachable: Arc<AtomicBool>,
    armed: Arc<AtomicBool>,
) -> DisplayConfig {
    let mut config = flaky_config(dir, display, reachable, Arc::default());
    let mut connect = config.connect;
    config.connect = Box::new(move || {
        let inner = connect()?;
        Ok(Box::new(LoseAfterReapply {
            inner,
            armed: armed.clone(),
            reapplied: AtomicBool::new(false),
        }) as Box<dyn DisplayBackend>)
    });
    config
}

#[test]
fn a_pending_revert_that_loses_the_connection_after_the_layout_before_is_back_ends_timed_out() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let armed = Arc::new(AtomicBool::new(false));
    let config = lose_after_reapply_config(&dir, &display, reachable.clone(), armed.clone());
    in_virtual_time(async {
        let mut daemon = pending_revert(config, &display, &reachable).await;
        armed.store(true, SeqCst);
        reachable.store(true, SeqCst);

        // The recovery brings the layout before back and removes the record; the check for
        // a dark screen loses the connection. The next try finds no record, but knows.
        assert_taken_back(&mut daemon, &display).await;
        assert!(!armed.load(SeqCst), "the connection was not lost");
        assert!(!journal_exists(&dir));
        assert_eq!(daemon.applies.revert_failed(), None);
        let events = daemon.events();
        assert!(events.is_empty(), "{events:?}");
    });
}

#[test]
fn a_revert_whose_rollback_failed_and_that_loses_the_connection_after_the_layout_before_is_back_ends_reverted()
 {
    let dir = TempDir::new();
    let display = laptop_only();
    let armed = Arc::new(AtomicBool::new(false));
    let config = lose_after_reapply_config(
        &dir,
        &display,
        Arc::new(AtomicBool::new(true)),
        armed.clone(),
    );
    in_virtual_time(async {
        let mut daemon = Daemon::start_with(config).await;
        daemon.trial(180).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        fail_the_layout_before(&display);
        display.fail_rollback("the rollback says no");
        armed.store(true, SeqCst);
        let answer = json_of(daemon.applies.revert(5).await);
        assert_eq!(error_code(&answer), "apply_failed", "{answer}");
        assert_eq!(answer["error"]["data"]["rollback"], "failed");
        assert!(!armed.load(SeqCst), "the connection was not lost");
        assert_eq!(daemon.next_event().await["event"], "apply_failed");
        assert!(daemon.applies.revert_pending());
        assert!(shows(&display, &laptop_resolved()));
        assert!(!journal_exists(&dir));

        // The next try finds no record, but knows the layout before is back.
        assert_reverted_as_asked(&mut daemon, &display).await;
        assert_eq!(daemon.applies.revert_failed(), None);
        let events = daemon.events();
        assert!(events.is_empty(), "{events:?}");
    });
}

/// [`assert_taken_back`] for a revert the user asked for before the deadline: nothing
/// says the time was up.
async fn assert_reverted_as_asked(daemon: &mut Daemon, display: &FakeDisplay) {
    assert_eq!(
        daemon.next_event().await,
        json!({"event": "trial_ended", "outcome": "reverted"})
    );
    assert!(!daemon.applies.revert_pending());
    assert!(!daemon.applies.revert_asked());
    assert!(shows(display, &laptop_resolved()));
    let answer = json_of(daemon.applies.revert(8).await);
    assert_eq!(
        answer["result"]["warnings"],
        json!(["the trial was already taken back, as asked"]),
        "{answer}"
    );
}

#[test]
fn a_revert_asked_in_time_that_lost_the_connection_is_not_called_a_time_out() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let config = flaky_config(&dir, &display, reachable.clone(), Arc::default());
    in_virtual_time(async {
        let mut daemon = Daemon::start_with(config).await;
        daemon.trial(10).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        reachable.store(false, SeqCst);
        display.drop_connection();
        let answer = json_of(daemon.applies.revert(5).await);
        assert_eq!(error_code(&answer), "apply_failed", "{answer}");
        assert_eq!(daemon.next_event().await["event"], "apply_failed");
        assert!(daemon.applies.revert_pending());
        assert!(daemon.applies.revert_asked());
        // The deadline passing while it is pending changes nothing about that.
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert!(daemon.applies.revert_asked());
        reachable.store(true, SeqCst);
        assert_reverted_as_asked(&mut daemon, &display).await;

        // The next trial starts with nothing asked.
        daemon.trial(10).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        reachable.store(false, SeqCst);
        display.drop_connection();
        assert_eq!(daemon.next_event().await["event"], "apply_failed");
        assert!(daemon.applies.revert_pending());
        assert!(!daemon.applies.revert_asked());
        reachable.store(true, SeqCst);
        assert_taken_back(&mut daemon, &display).await;
    });
}

#[test]
fn a_revert_asked_in_time_with_the_display_away_is_not_called_a_time_out() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let config = flaky_config(&dir, &display, reachable.clone(), Arc::default());
    in_virtual_time(async {
        let mut daemon = Daemon::start_with(config).await;
        daemon.trial(10).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        reachable.store(false, SeqCst);
        display.drop_connection();
        // Something else finds the connection lost, so the revert has to connect.
        assert!(daemon.applies.subscribe().await.is_err());
        let answer = json_of(daemon.applies.revert(5).await);
        assert_eq!(error_code(&answer), "internal", "{answer}");
        assert!(!daemon.applies.revert_asked(), "nothing is pending yet");
        // The timer finds the display away.
        tokio::time::sleep(Duration::from_secs(11)).await;
        assert!(daemon.applies.revert_pending());
        assert!(daemon.applies.revert_asked());
        reachable.store(true, SeqCst);
        assert_reverted_as_asked(&mut daemon, &display).await;
    });
}

#[test]
fn a_trial_taken_back_early_with_nobody_asking_leaves_a_revert_refused() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(&dir, &display).await;
        daemon.trial(180).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        display.drop_connection();
        assert!(daemon.applies.subscribe().await.is_err());
        assert!(daemon.applies.reconnect().await);
        assert_eq!(
            daemon.next_event().await,
            json!({"event": "trial_ended", "outcome": "reverted"})
        );
        assert!(shows(&display, &laptop_resolved()));
        let answer = json_of(daemon.applies.revert(5).await);
        assert_eq!(error_code(&answer), "invalid_state", "{answer}");
    });
}

#[test]
fn a_dropped_record_is_not_replaced_by_the_copy_when_the_check_after_it_failed() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let fail_on = Arc::new(AtomicUsize::new(0));
    let config = failing_query_config(&dir, &display, reachable.clone(), fail_on.clone());
    in_virtual_time(async {
        let mut daemon = pending_revert(config, &display, &reachable).await;
        // Fails once: applying the layout before again would succeed.
        fail_the_layout_before(&display);
        fail_on.store(2, SeqCst);
        reachable.store(true, SeqCst);
        assert_still_pending(&mut daemon, "cannot check that an output is lit").await;
        assert!(!journal_exists(&dir));
        fail_on.store(0, SeqCst);

        let message = assert_revert_failed(
            &mut daemon,
            &dir,
            "the layout before it could not be applied again: ",
        )
        .await;
        assert!(message.contains("the monitor says no"), "{message}");
        assert!(shows(&display, &extended_resolved()));
        assert_applies_again(&daemon, &display).await;
    });
}

#[test]
fn a_revert_asked_after_the_deadline_leaves_a_time_out_a_time_out() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let config = flaky_config(&dir, &display, reachable.clone(), Arc::default());
    in_virtual_time(async {
        let mut daemon = pending_revert(config, &display, &reachable).await;
        let answer = json_of(daemon.applies.revert(5).await);
        assert_eq!(error_code(&answer), "internal", "{answer}");
        assert!(!daemon.applies.revert_asked());
        reachable.store(true, SeqCst);
        assert_taken_back(&mut daemon, &display).await;
    });
}

#[test]
fn a_requested_revert_that_fails_is_not_called_a_time_out_in_status() {
    let runtime = TempDir::new();
    let dir = TempDir::new();
    let display = laptop_only();
    let daemon =
        TestDaemon::start_with_display(&runtime.socket(), display_config(dir.path(), &display))
            .unwrap();
    let mut client = Client::connect(&runtime.socket()).unwrap().unwrap();
    client.hello().unwrap();
    client
        .trial_apply(Target::Layout { layout: extended() }, 180)
        .unwrap();
    assert!(!client.status().unwrap().revert_asked);
    fail_the_layout_before(&display);
    client.revert().unwrap_err();
    let status = client.status().unwrap();
    assert!(status.revert_failed.is_some(), "{status:?}");
    assert!(status.revert_asked, "{status:?}");
    drop(daemon);
}

/// Makes the record a link to itself, which no one can read, and returns what it held.
fn make_record_unreadable(journal: &std::path::Path) -> Vec<u8> {
    let record = std::fs::read(journal).unwrap();
    std::fs::remove_file(journal).unwrap();
    std::os::unix::fs::symlink(journal, journal).unwrap();
    record
}

/// Puts back the record [`make_record_unreadable`] took.
fn restore_record(journal: &std::path::Path, record: Vec<u8>) {
    std::fs::remove_file(journal).unwrap();
    std::fs::write(journal, record).unwrap();
}

#[test]
fn a_burst_of_requests_does_not_reach_the_bound_for_an_unread_record() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let config = flaky_config(&dir, &display, reachable.clone(), Arc::default());
    let journal = dir.path().join("state").join(JOURNAL_FILE);
    in_virtual_time(async {
        let mut daemon = pending_revert(config, &display, &reachable).await;
        let record = make_record_unreadable(&journal);
        reachable.store(true, SeqCst);

        // A hundred requests in no time: each tries, and each finds the record unread.
        for id in 0..100 {
            let answer = json_of(daemon.applies.revert(id).await);
            let message = answer["error"]["message"].as_str().unwrap();
            assert!(
                message.starts_with("the trial could not be taken back: "),
                "{message}"
            );
        }
        assert!(daemon.applies.revert_pending());
        assert_eq!(daemon.applies.revert_failed(), None);
        let events = daemon.events();
        assert!(
            !events.iter().any(|event| event["event"] == "trial_ended"),
            "{events:?}"
        );

        restore_record(&journal, record);
        assert_taken_back(&mut daemon, &display).await;
    });
}

#[test]
fn the_bound_for_an_unread_record_starts_again_with_each_trial() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let config = flaky_config(&dir, &display, reachable.clone(), Arc::default());
    let journal = dir.path().join("state").join(JOURNAL_FILE);
    in_virtual_time(async {
        // The first trial's record is unread for a while, then gone: the trial is taken
        // back from memory.
        let mut daemon = pending_revert(config, &display, &reachable).await;
        make_record_unreadable(&journal);
        reachable.store(true, SeqCst);
        assert_still_pending(&mut daemon, "the apply record could not be read").await;
        std::fs::remove_file(&journal).unwrap();
        assert_taken_back(&mut daemon, &display).await;
        tokio::time::sleep(UNREAD_LIMIT * 2).await;
        daemon.events();

        // The second trial's first unread try is not its last.
        daemon.trial(10).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        reachable.store(false, SeqCst);
        display.drop_connection();
        assert_eq!(daemon.next_event().await["event"], "apply_failed");
        let record = make_record_unreadable(&journal);
        reachable.store(true, SeqCst);
        assert_still_pending(&mut daemon, "the apply record could not be read").await;
        assert_eq!(daemon.applies.revert_failed(), None);

        restore_record(&journal, record);
        assert_taken_back(&mut daemon, &display).await;
    });
}

#[test]
fn a_record_left_after_a_failed_revert_and_used_on_reconnecting_ends_what_status_says() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let config = flaky_config(&dir, &display, reachable.clone(), Arc::default());
    let journal = dir.path().join("state").join(JOURNAL_FILE);
    in_virtual_time(async {
        let mut daemon = pending_revert(config, &display, &reachable).await;
        let record = make_record_unreadable(&journal);
        reachable.store(true, SeqCst);
        tokio::time::sleep(UNREAD_LIMIT).await;
        assert_revert_failed(&mut daemon, &dir, "could not be read for").await;
        assert!(shows(&display, &extended_resolved()));

        // The record is readable again, and the next connection's recovery uses it: the
        // trial is taken back, and nothing says its layout is still shown.
        restore_record(&journal, record);
        display.drop_connection();
        let answer = daemon.apply(laptop()).await;
        assert_eq!(error_code(&answer), "apply_failed", "{answer}");
        assert!(
            daemon.applies.revert_failed().is_some(),
            "nothing applied yet"
        );
        assert!(daemon.applies.reconnect().await);
        assert!(shows(&display, &laptop_resolved()));
        assert!(!journal_exists(&dir));
        assert_eq!(daemon.applies.revert_failed(), None);
        let answer = json_of(daemon.applies.revert(11).await);
        assert_eq!(error_code(&answer), "invalid_state", "{answer}");
        let answer = json_of(daemon.applies.confirm(12).await);
        assert_eq!(error_code(&answer), "invalid_state", "{answer}");
    });
}

// --- The client side ---------------------------------------------------------------------

/// The store and state directories in `dir`, as [`display_config`] places them.
fn dirs(dir: &TempDir) -> (std::path::PathBuf, std::path::PathBuf) {
    (dir.path().join("config"), dir.path().join("state"))
}

/// What an in-process apply works with, without hooks.
fn direct<'a>(
    (store, state): &'a (std::path::PathBuf, std::path::PathBuf),
    backend: &'a mut dyn crabrandr_core::backend::DisplayBackend,
) -> Direct<'a> {
    static NO_HOOKS: std::sync::LazyLock<HooksConfig> =
        std::sync::LazyLock::new(|| crabrandr_core::config::Config::default().hooks);
    Direct {
        backend,
        store_root: store,
        state_dir: state,
        settings: Settings::default(),
        hooks: &NO_HOOKS,
        runner: Box::new(HookRecorder::default()),
    }
}

fn request(layout: Layout) -> ApplyRequest {
    ApplyRequest {
        source: LayoutSource::Layout(layout),
        save: true,
        lid: None,
        expect: None,
    }
}

#[test]
fn without_a_daemon_the_client_applies_in_process() {
    let runtime = TempDir::new();
    let dir = TempDir::new();
    let display = laptop_only();
    assert!(matches!(
        client::route(Some(&runtime.socket())).unwrap(),
        Route::Direct
    ));
    assert!(matches!(client::route(None).unwrap(), Route::Direct));
    let mut backend = display.backend();
    let dirs = dirs(&dir);
    let direct = direct(&dirs, &mut backend);
    let outcome = Route::Direct.apply(&request(extended()), direct).unwrap();
    assert!(
        matches!(outcome.saved, SaveResult::Created(_)),
        "{outcome:?}"
    );
    assert!(!outcome.fingerprint.is_empty());
    assert!(outcome.warnings.is_empty(), "{outcome:?}");
    assert!(shows(&display, &extended_resolved()));
    assert_eq!(profile_names(&dir).len(), 1);
}

#[test]
fn the_in_process_path_settles_an_earlier_trial_first() {
    let dir = TempDir::new();
    let display = laptop_only();
    // A trial left behind by a process that died.
    in_virtual_time(async {
        Daemon::start(&dir, &display).await.trial(15).await;
    });
    let mut backend = display.backend();
    let dirs = dirs(&dir);
    let direct = direct(&dirs, &mut backend);
    let outcome: ApplyOutcome = client::apply_direct(&request(extended()), direct).unwrap();
    assert_eq!(outcome.warnings.len(), 1, "{outcome:?}");
    assert!(outcome.warnings[0].contains("cut short"), "{outcome:?}");
    // Back to the layout before the trial, then the new apply.
    let applied = display.applied();
    assert_eq!(
        &applied[applied.len() - 2..],
        [laptop_resolved(), extended_resolved()]
    );
    assert!(!journal_exists(&dir));
}

#[test]
fn with_a_daemon_running_the_client_applies_through_it() {
    let runtime = TempDir::new();
    let dir = TempDir::new();
    let display = laptop_only();
    let daemon =
        TestDaemon::start_with_display(&runtime.socket(), display_config(dir.path(), &display))
            .unwrap();
    let mut route = client::route(Some(&runtime.socket())).unwrap();
    assert!(matches!(route, Route::Daemon(_)));
    // The backend of the CLI stays unused: the daemon applies.
    let other = laptop_only();
    let mut unused = other.backend();
    let dirs = dirs(&dir);
    let direct = direct(&dirs, &mut unused);
    let outcome = route.apply(&request(extended()), direct).unwrap();
    assert!(
        matches!(outcome.saved, SaveResult::Created(_)),
        "{outcome:?}"
    );
    assert!(!outcome.fingerprint.is_empty());
    assert!(shows(&display, &extended_resolved()));
    assert!(other.applied().is_empty());

    // A refusal carries the code and, for apply_failed, where it failed.
    let Route::Daemon(client) = &mut route else {
        unreachable!()
    };
    let error = client
        .apply(
            Target::Profile {
                name: "nowhere".into(),
            },
            true,
        )
        .unwrap_err();
    let refused = error.downcast_ref::<Refused>().expect("a refusal");
    assert_eq!(refused.0.code, ErrorCode::ApplyFailed);
    assert_eq!(
        refused.0.data,
        Some(json!({"output": null, "step": null, "rollback": "not_needed"}))
    );
    daemon.stop();
}

#[test]
fn the_client_runs_a_trial_through_the_daemon() {
    let runtime = TempDir::new();
    let dir = TempDir::new();
    let display = laptop_only();
    let daemon =
        TestDaemon::start_with_display(&runtime.socket(), display_config(dir.path(), &display))
            .unwrap();
    let mut client = Client::connect(&runtime.socket()).unwrap().unwrap();
    client.hello().unwrap();
    let started = client
        .trial_apply(Target::Layout { layout: extended() }, 180)
        .unwrap();
    assert_eq!(started.timeout_secs, 180);
    assert!(client.status().unwrap().trial);
    assert!(profile_names(&dir).is_empty());
    client.revert().unwrap();
    assert!(shows(&display, &laptop_resolved()));
    assert!(!client.status().unwrap().trial);

    client
        .trial_apply(Target::Layout { layout: extended() }, 180)
        .unwrap();
    let confirmed = client.confirm().unwrap();
    assert!(confirmed.saved);
    assert_eq!(profile_names(&dir).len(), 1);
    assert!(shows(&display, &extended_resolved()));
    daemon.stop();
}

#[test]
fn a_socket_directory_open_to_others_is_no_reason_to_apply_in_process() {
    use std::os::unix::fs::PermissionsExt;
    let runtime = TempDir::new();
    std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(client::route(Some(&runtime.socket())).is_err());
}

/// Records every hook after `0` of real time: hooks that take their time but stay within
/// their timeout.
#[derive(Clone)]
struct SlowHooks(Duration, HookRecorder);

impl crate::hooks::ProcessRunner for SlowHooks {
    fn run(
        &self,
        spec: &crate::hooks::CommandSpec,
        timeout: Duration,
    ) -> std::io::Result<crate::hooks::ProcessResult> {
        std::thread::sleep(self.0);
        self.1.run(spec, timeout)
    }
}

#[test]
fn the_client_waits_for_the_hooks_the_daemon_runs() {
    let runtime = TempDir::new();
    let dir = TempDir::new();
    let display = laptop_only();
    let hooks = HooksConfig {
        pre_apply: vec!["slow-pre".into()],
        post_apply: vec!["slow-post".into()],
        hook_timeout_s: 1,
    };
    let recorder = HookRecorder::default();
    let mut config = display_config(dir.path(), &display);
    config.hooks = hooks.clone();
    config.runner = Box::new(SlowHooks(Duration::from_millis(600), recorder.clone()));
    let daemon = TestDaemon::start_with_display(&runtime.socket(), config).unwrap();
    let mut route =
        client::route_with_timeout(Some(&runtime.socket()), Duration::from_millis(200)).unwrap();
    let Route::Daemon(client) = &mut route else {
        panic!("the daemon should take the apply");
    };
    // As for a daemon that reports no bound. Without the hooks the client would wait
    // 0.2 s + 2 x 0.1 s; the hooks take 1.2 s.
    client.forget_reported_bound();
    client.set_apply_bound(Duration::from_millis(100));
    let other = laptop_only();
    let mut unused = other.backend();
    let dirs = dirs(&dir);
    let mut direct = direct(&dirs, &mut unused);
    direct.hooks = &hooks;
    let outcome = route.apply(&request(extended()), direct).unwrap();
    assert!(
        matches!(outcome.saved, SaveResult::Created(_)),
        "{outcome:?}"
    );
    assert_eq!(
        recorder.calls(),
        [
            ("slow-pre".to_owned(), "pre_apply".to_owned()),
            ("slow-post".to_owned(), "post_apply".to_owned()),
        ]
    );
    assert!(shows(&display, &extended_resolved()));
    daemon.stop();
}

#[test]
fn the_hook_wait_counts_the_global_hooks_and_the_profile_with_the_most() {
    use crabrandr_core::model::{Fingerprint, Hooks, Profile};
    let dir = TempDir::new();
    let store = ProfileStore::new(dir.path());
    let profile = |name: &str, hooks: Hooks| Profile {
        name: name.to_owned(),
        fingerprint: Fingerprint::new(format!("fp-{name}")),
        layout: extended(),
        hooks,
    };
    let global = HooksConfig {
        pre_apply: vec!["a".into()],
        post_apply: Vec::new(),
        hook_timeout_s: 3,
    };
    assert_eq!(
        client::hook_wait(&global, dir.path()),
        Duration::from_millis(3500)
    );
    store
        .profiles()
        .create(profile(
            "two",
            Hooks {
                pre_apply: vec!["b".into()],
                post_apply: vec!["c".into()],
            },
        ))
        .unwrap();
    store
        .profiles()
        .create(profile(
            "one",
            Hooks {
                pre_apply: Vec::new(),
                post_apply: vec!["d".into()],
            },
        ))
        .unwrap();
    assert_eq!(
        client::hook_wait(&global, dir.path()),
        Duration::from_millis(3 * 3500)
    );
    // A timeout of 0 runs as the shortest one, 1 s.
    let zero = HooksConfig {
        hook_timeout_s: 0,
        ..global
    };
    assert_eq!(
        client::hook_wait(&zero, dir.path()),
        Duration::from_millis(3 * 1500)
    );
    let none = crabrandr_core::config::Config::default().hooks;
    let empty = TempDir::new();
    assert_eq!(
        client::apply_timeout(
            Duration::from_secs(5),
            client::hook_wait(&none, empty.path()),
            PAUSE_WAIT
        ),
        Duration::from_secs(65),
        "without any hook the wait is the one before hooks counted"
    );
}

#[test]
fn a_client_that_stops_waiting_says_the_daemon_may_still_apply() {
    let runtime = TempDir::new();
    let dir = TempDir::new();
    let display = laptop_only();
    let recorder = HookRecorder::default();
    let mut config = display_config(dir.path(), &display);
    // The daemon runs hooks the client does not know of: its configuration changed since.
    config.hooks = HooksConfig {
        pre_apply: vec!["slow-pre".into()],
        post_apply: vec!["slow-post".into()],
        hook_timeout_s: 1,
    };
    config.runner = Box::new(SlowHooks(Duration::from_millis(600), recorder.clone()));
    let daemon = TestDaemon::start_with_display(&runtime.socket(), config).unwrap();
    let mut route =
        client::route_with_timeout(Some(&runtime.socket()), Duration::from_millis(200)).unwrap();
    let Route::Daemon(client) = &mut route else {
        panic!("the daemon should take the apply");
    };
    // As for a daemon that reports no bound: the client waits 0.2 s + 2 x 0.1 s; the
    // daemon's hooks take 1.2 s.
    client.forget_reported_bound();
    client.set_apply_bound(Duration::from_millis(100));
    let other = laptop_only();
    let mut unused = other.backend();
    let dirs = dirs(&dir);
    let error = route
        .apply(&request(extended()), direct(&dirs, &mut unused))
        .unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        "the daemon did not answer within 1 s; it may still apply the layout, \
         see `crabrandr status`"
    );

    // And it does.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while recorder.calls().len() < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "the daemon did not apply"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let running = client::daemon_state(&runtime.socket()).unwrap().unwrap();
    assert!(!running.status.trial);
    assert!(shows(&display, &extended_resolved()));
    assert_eq!(profile_names(&dir).len(), 1);
    daemon.stop();
}

/// The bound of one engine call of a daemon that runs one `pre_apply` and one `post_apply`
/// hook with a timeout of 1 s.
const WITH_TWO_HOOKS: Duration = Duration::from_millis(30_000 + 2 * 1500);

/// A daemon with two slow global hooks, which the client's configuration does not have.
fn slow_daemon(
    runtime: &TempDir,
    dir: &TempDir,
    display: &FakeDisplay,
    each: Duration,
) -> (TestDaemon, HookRecorder) {
    let recorder = HookRecorder::default();
    let mut config = display_config(dir.path(), display);
    config.hooks = HooksConfig {
        pre_apply: vec!["slow-pre".into()],
        post_apply: vec!["slow-post".into()],
        hook_timeout_s: 1,
    };
    config.runner = Box::new(SlowHooks(each, recorder.clone()));
    let daemon = TestDaemon::start_with_display(&runtime.socket(), config).unwrap();
    (daemon, recorder)
}

fn reported_bound(client: &mut Client) -> Duration {
    Duration::from_millis(client.hello().unwrap().apply_bound_ms.unwrap())
}

/// Applies as the CLI does, with hooks configured nowhere on its side and a usual wait of
/// 0.2 s. The estimate for an old daemon would be 0.2 s + 2 x 0.1 s.
fn apply_as_the_cli(runtime: &TempDir, dir: &TempDir) -> anyhow::Result<ApplyOutcome> {
    let mut route =
        client::route_with_timeout(Some(&runtime.socket()), Duration::from_millis(200)).unwrap();
    let Route::Daemon(client) = &mut route else {
        panic!("the daemon should take the apply");
    };
    client.set_apply_bound(Duration::from_millis(100));
    let other = laptop_only();
    let mut unused = other.backend();
    let dirs = dirs(dir);
    route.apply(&request(extended()), direct(&dirs, &mut unused))
}

#[test]
fn the_client_waits_as_long_as_the_daemon_says_its_longer_hooks_take() {
    let runtime = TempDir::new();
    let dir = TempDir::new();
    let display = laptop_only();
    let (daemon, recorder) = slow_daemon(&runtime, &dir, &display, Duration::from_millis(600));
    let mut client = Client::connect(&runtime.socket()).unwrap().unwrap();
    // Nothing queued: its own apply and one that may get in first.
    assert_eq!(reported_bound(&mut client), 2 * WITH_TWO_HOOKS);

    let outcome = apply_as_the_cli(&runtime, &dir).unwrap();

    assert!(
        matches!(outcome.saved, SaveResult::Created(_)),
        "{outcome:?}"
    );
    assert_eq!(recorder.calls().len(), 2);
    assert!(shows(&display, &extended_resolved()));
    daemon.stop();
}

/// A profile file that is a link to a FIFO would wait for a writer when read: `hello` must
/// not wait with it, nor `status` and `pause`, which a client asks for after it.
#[test]
fn a_profile_file_that_links_to_a_fifo_does_not_hold_up_hello() {
    let runtime = TempDir::new();
    let dir = TempDir::new();
    let display = laptop_only();
    let profiles = dir.path().join("config").join("profiles");
    std::fs::create_dir_all(&profiles).unwrap();
    let fifo = dir.path().join("fifo");
    rustix::fs::mkfifoat(rustix::fs::CWD, &fifo, rustix::fs::Mode::RWXU).unwrap();
    std::os::unix::fs::symlink(&fifo, profiles.join("pipe.toml")).unwrap();
    let (daemon, _) = slow_daemon(&runtime, &dir, &display, Duration::from_millis(300));

    let mut client = Client::connect(&runtime.socket()).unwrap().unwrap();
    client.set_timeout(Duration::from_secs(3)).unwrap();
    // The bound counts the profile as one without hooks.
    assert_eq!(reported_bound(&mut client), 2 * WITH_TWO_HOOKS);
    client.status().unwrap();
    daemon.stop();
}

#[test]
fn the_client_waits_for_two_applies_queued_ahead() {
    let runtime = TempDir::new();
    let dir = TempDir::new();
    let display = laptop_only();
    let (daemon, recorder) = slow_daemon(&runtime, &dir, &display, Duration::from_millis(300));
    let ahead: Vec<_> = (0..2)
        .map(|_| {
            let socket = runtime.socket();
            std::thread::spawn(move || {
                let mut client = Client::connect(&socket).unwrap().unwrap();
                client.hello().unwrap();
                client.apply(Target::Layout { layout: extended() }, false)
            })
        })
        .collect();
    let mut watcher = Client::connect(&runtime.socket()).unwrap().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while reported_bound(&mut watcher) != 4 * WITH_TWO_HOOKS {
        assert!(
            std::time::Instant::now() < deadline,
            "the two applies were never both counted"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    let outcome = apply_as_the_cli(&runtime, &dir).unwrap();

    // It was answered after both, and reports its own result: the one apply that saves.
    assert!(
        matches!(outcome.saved, SaveResult::Created(_)),
        "{outcome:?}"
    );
    assert_eq!(recorder.calls().len(), 6);
    for apply in ahead {
        assert!(!apply.join().unwrap().unwrap().saved);
    }
    // Answered calls are no longer counted.
    assert_eq!(reported_bound(&mut watcher), 2 * WITH_TWO_HOOKS);
    daemon.stop();
}

#[test]
fn the_reported_bound_counts_the_hooks_of_the_profile_with_the_most() {
    use crabrandr_core::model::{Fingerprint, Hooks, Profile};
    let dir = TempDir::new();
    let display = laptop_only();
    ProfileStore::new(dir.path().join("config"))
        .profiles()
        .create(Profile {
            name: "hooked".into(),
            fingerprint: Fingerprint::new("fp-hooked"),
            layout: extended(),
            hooks: Hooks {
                pre_apply: vec!["a".into()],
                post_apply: vec!["b".into()],
            },
        })
        .unwrap();
    let mut config = display_config(dir.path(), &display);
    config.hooks.hook_timeout_s = 7;
    in_virtual_time(async {
        let daemon = Daemon::start_with(config).await;
        assert_eq!(
            daemon.applies.apply_bound().await,
            2 * (PAUSE_WAIT + 2 * Duration::from_millis(7500))
        );
    });
}

/// A scripted daemon: it answers each `hello` with the next of `bounds` as its
/// `apply_bound_ms` (`None`: without the field, as an older daemon), and any other request
/// after `delay`. The thread returns the methods it was asked.
fn scripted_daemon(
    socket: &Path,
    bounds: Vec<Option<u64>>,
    delay: Duration,
) -> std::thread::JoinHandle<Vec<String>> {
    use std::io::{BufRead, Write};
    let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut bounds = bounds.into_iter();
        let mut methods = Vec::new();
        for line in std::io::BufReader::new(stream.try_clone().unwrap()).lines() {
            let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
            let method = request["method"].as_str().unwrap().to_owned();
            let result = if method == "hello" {
                let mut hello = json!({"version": 1, "daemon": "0.0.0"});
                if let Some(bound) = bounds.next().flatten() {
                    hello["apply_bound_ms"] = bound.into();
                }
                hello
            } else {
                std::thread::sleep(delay);
                json!({"saved": false})
            };
            methods.push(method);
            let answer = json!({"id": request["id"], "result": result});
            // The client may have gone.
            let _ = writeln!(stream, "{answer}");
        }
        methods
    })
}

/// A client with a usual wait of 0.2 s that has said `hello` to the daemon on `socket`.
fn impatient_client(socket: &Path) -> Client {
    let mut client = Client::connect_with_timeout(socket, Duration::from_millis(200))
        .unwrap()
        .unwrap();
    client.hello().unwrap();
    client
}

#[test]
fn a_daemon_that_reports_no_bound_gets_the_estimate() {
    for (hook_wait, waits) in [(Duration::from_secs(5), true), (Duration::ZERO, false)] {
        let runtime = TempDir::new();
        let asked = scripted_daemon(&runtime.socket(), vec![None], Duration::from_millis(1000));
        let mut client = impatient_client(&runtime.socket());
        client.set_apply_bound(Duration::from_millis(100));
        client.set_hook_wait(hook_wait);

        let result = client.apply(Target::Layout { layout: extended() }, false);

        assert_eq!(result.is_ok(), waits, "{result:?}");
        drop(client);
        // No second `hello`: there is nothing to ask an old daemon again.
        assert_eq!(asked.join().unwrap(), ["hello", "apply"]);
    }
}

#[test]
fn the_bound_is_asked_again_right_before_the_apply() {
    let runtime = TempDir::new();
    // Applies got queued between the first `hello` and the apply.
    let asked = scripted_daemon(
        &runtime.socket(),
        vec![Some(1), Some(30_000)],
        Duration::from_millis(1000),
    );
    let mut client = impatient_client(&runtime.socket());

    client
        .apply(Target::Layout { layout: extended() }, false)
        .unwrap();

    drop(client);
    assert_eq!(asked.join().unwrap(), ["hello", "hello", "apply"]);
}

#[test]
fn an_unanswered_second_hello_says_that_the_request_was_not_sent() {
    use std::io::{BufRead, Write};
    let runtime = TempDir::new();
    let listener = std::os::unix::net::UnixListener::bind(runtime.socket()).unwrap();
    let asked = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut methods = Vec::new();
        for line in std::io::BufReader::new(stream.try_clone().unwrap()).lines() {
            let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
            methods.push(request["method"].as_str().unwrap().to_owned());
            // The first `hello` is answered with a bound, the second one never.
            if methods.len() == 1 {
                let result = json!({"version": 1, "daemon": "0.0.0", "apply_bound_ms": 1});
                let _ = writeln!(stream, "{}", json!({"id": request["id"], "result": result}));
            }
        }
        methods
    });
    let mut client = impatient_client(&runtime.socket());

    let error = client
        .apply(Target::Layout { layout: extended() }, false)
        .unwrap_err();

    assert_eq!(
        format!("{error:#}"),
        "the daemon did not answer within 1 s; the request to apply was not sent, \
         so nothing was applied"
    );
    drop(client);
    assert_eq!(asked.join().unwrap(), ["hello", "hello"]);
}

#[test]
fn a_huge_hook_timeout_makes_a_long_wait_not_a_panic() {
    let dir = TempDir::new();
    let hooks = HooksConfig {
        pre_apply: vec!["one".into()],
        post_apply: Vec::new(),
        hook_timeout_s: u64::MAX,
    };
    let wait = client::hook_wait(&hooks, &dir.path().join("config"));
    assert!(wait >= Duration::from_secs(u64::MAX), "{wait:?}");
    assert_eq!(
        client::apply_timeout(client::IO_TIMEOUT, wait, PAUSE_WAIT),
        Duration::MAX
    );
    let hooks = HooksConfig {
        hook_timeout_s: i64::MAX as u64,
        ..hooks
    };
    let wait = client::hook_wait(&hooks, &dir.path().join("config"));
    assert_eq!(
        client::apply_timeout(client::IO_TIMEOUT, wait, PAUSE_WAIT),
        Duration::MAX
    );

    // A client with that wait still talks to the daemon.
    let runtime = TempDir::new();
    let display = laptop_only();
    let daemon =
        TestDaemon::start_with_display(&runtime.socket(), display_config(dir.path(), &display))
            .unwrap();
    let mut client = Client::connect(&runtime.socket()).unwrap().unwrap();
    client.hello().unwrap();
    client.set_hook_wait(Duration::MAX);
    let result = client
        .apply(Target::Layout { layout: extended() }, false)
        .unwrap();
    assert!(!result.saved);
    assert!(shows(&display, &extended_resolved()));
    daemon.stop();
}

#[test]
fn a_stopping_daemon_starts_no_apply_that_was_still_queued() {
    let dir = TempDir::new();
    let display = laptop_only();
    let entered = Arc::new(AtomicBool::new(false));
    let (open, release) = std::sync::mpsc::channel::<()>();
    let mut config = display_config(dir.path(), &display);
    config.hooks.pre_apply = vec!["wait".into()];
    config.runner = Box::new(HeldHook {
        entered: entered.clone(),
        release: Mutex::new(Some(release)),
        recorder: HookRecorder::default(),
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let daemon = Daemon::start_with(config).await;
        let request = || {
            let applies = daemon.applies.clone();
            let params = ApplyParams {
                target: Target::Layout { layout: extended() },
                save: false,
            };
            tokio::spawn(async move { applies.apply(1, params).await })
        };
        let running = request();
        while !entered.load(SeqCst) {
            tokio::task::yield_now().await;
        }
        let queued = request();
        // Enough turns for the second request to reach the queue for the engine.
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let applies = daemon.applies.clone();
        let stop = tokio::spawn(async move { applies.stop(VIRTUAL_LIMIT).await });
        tokio::task::yield_now().await;
        open.send(()).unwrap();
        assert!(stop.await.unwrap(), "the running apply was not waited for");
        let answer = json_of(running.await.unwrap());
        assert!(answer["result"].is_object(), "{answer}");
        // The queued apply has its turn at the engine now, and must not use it.
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(!queued.is_finished(), "the queued apply ran");
        assert_eq!(display.applied().len(), 1);
    });
}

/// A hook that says it runs and waits to be released, once.
struct HeldHook {
    entered: Arc<AtomicBool>,
    release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    recorder: HookRecorder,
}

impl crate::hooks::ProcessRunner for HeldHook {
    fn run(
        &self,
        spec: &crate::hooks::CommandSpec,
        timeout: Duration,
    ) -> std::io::Result<crate::hooks::ProcessResult> {
        self.entered.store(true, SeqCst);
        // Only the first run waits, so an apply that should not run is not held up too.
        let release = self.release.lock().unwrap().take();
        if let Some(release) = release {
            let _ = release.recv();
        }
        self.recorder.run(spec, timeout)
    }
}

/// What the daemon logs, warnings and above.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Warnings {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Warnings {
    /// Captures what this thread logs while the guard lives.
    fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        let log = Self::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        (log, crate::testutil::capture_log(subscriber))
    }

    fn lines_with(&self, part: &str) -> usize {
        let log = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        log.lines().filter(|line| line.contains(part)).count()
    }
}

const KEPT: &str = "its record is kept and the next start takes it back";

#[test]
fn stopping_takes_a_running_trial_back() {
    let dir = TempDir::new();
    let display = laptop_only();
    let (log, _guard) = Warnings::capture();
    in_virtual_time(async {
        let daemon = Daemon::start(&dir, &display).await;
        daemon.trial(60).await;
        assert!(daemon.applies.stop(VIRTUAL_LIMIT).await);
        assert_eq!(display.applied(), [extended_resolved(), laptop_resolved()]);
        assert!(shows(&display, &laptop_resolved()));
        assert!(!journal_exists(&dir));
        assert!(profile_names(&dir).is_empty());
    });
    assert_eq!(log.lines_with("could not be taken back"), 0);
}

#[test]
fn stopping_with_the_display_unreachable_keeps_the_record_for_the_next_start() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let attempts = Arc::new(AtomicUsize::new(0));
    let config = flaky_config(&dir, &display, reachable.clone(), attempts.clone());
    let (log, _guard) = Warnings::capture();
    in_virtual_time(async {
        let daemon = Daemon::start_with(config).await;
        daemon.trial(60).await;
        reachable.store(false, SeqCst);
        display.drop_connection();
        assert!(daemon.applies.stop(VIRTUAL_LIMIT).await);
        assert_eq!(attempts.load(SeqCst), 2, "one try to connect again");
    });
    assert_eq!(log.lines_with(KEPT), 1);
    assert!(shows(&display, &extended_resolved()));
    assert!(journal_exists(&dir));
    in_virtual_time(async {
        Daemon::start(&dir, &display).await;
        assert!(shows(&display, &laptop_resolved()));
    });
    assert!(!journal_exists(&dir));
    assert!(profile_names(&dir).is_empty());
}

#[test]
fn stopping_replaces_a_lost_connection_to_take_the_trial_back() {
    let dir = TempDir::new();
    let display = laptop_only();
    let (log, _guard) = Warnings::capture();
    in_virtual_time(async {
        let daemon = Daemon::start(&dir, &display).await;
        daemon.trial(60).await;
        display.drop_connection();
        assert!(daemon.applies.stop(VIRTUAL_LIMIT).await);
        assert!(shows(&display, &laptop_resolved()));
        assert!(!journal_exists(&dir));
    });
    assert_eq!(log.lines_with("could not be taken back"), 0);
}

#[test]
fn stopping_tries_a_pending_revert_once_more() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let attempts = Arc::new(AtomicUsize::new(0));
    let config = flaky_config(&dir, &display, reachable.clone(), attempts);
    in_virtual_time(async {
        let mut daemon = Daemon::start_with(config).await;
        daemon.trial(10).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        reachable.store(false, SeqCst);
        display.drop_connection();
        assert_eq!(daemon.next_event().await["event"], "apply_failed");
        assert!(daemon.applies.revert_pending());
        // Back, and the daemon is stopped before its next try.
        reachable.store(true, SeqCst);
        assert!(daemon.applies.stop(VIRTUAL_LIMIT).await);
        assert!(shows(&display, &laptop_resolved()));
        assert!(!journal_exists(&dir));
    });
}

#[test]
fn stopping_reports_a_revert_that_fails_with_the_display_there() {
    let dir = TempDir::new();
    let display = laptop_only();
    let (log, _guard) = Warnings::capture();
    in_virtual_time(async {
        let daemon = Daemon::start(&dir, &display).await;
        daemon.trial(60).await;
        fail_the_layout_before(&display);
        let applied = display.applied().len();
        assert!(daemon.applies.stop(VIRTUAL_LIMIT).await);
        assert_eq!(display.applied().len(), applied);
        assert!(!journal_exists(&dir));
    });
    assert_eq!(
        log.lines_with("could not be taken back; its layout stays"),
        1
    );
    assert_eq!(log.lines_with(KEPT), 0);
}

/// With little of the bound left the revert is not started, so exit cannot cut it between
/// two requests: the record is kept, and the log says so.
#[test]
fn stopping_with_too_little_time_left_starts_no_revert_and_keeps_the_record() {
    let dir = TempDir::new();
    let display = laptop_only();
    let (log, _guard) = Warnings::capture();
    in_virtual_time(async {
        let daemon = Daemon::start(&dir, &display).await;
        daemon.trial(60).await;
        // The margin is more than the bound there is.
        assert!(
            daemon
                .applies
                .stop_keeping(Duration::from_secs(30), Duration::from_secs(31))
                .await
        );
        assert_eq!(display.applied(), [extended_resolved()]);
        assert!(journal_exists(&dir));
    });
    assert_eq!(log.lines_with("too little time is left"), 1);
    assert_eq!(log.lines_with("its record is kept"), 1);
}

/// `stop` keeps a margin of two seconds of its bound, a fifteenth of a shorter one, and
/// never none: with none, a revert that exit cuts would start.
#[test]
fn stop_keeps_a_margin_of_its_bound() {
    assert_eq!(
        revert_margin(Duration::from_secs(30)),
        Duration::from_secs(2)
    );
    assert_eq!(
        revert_margin(Duration::from_secs(300)),
        Duration::from_secs(2)
    );
    assert_eq!(
        revert_margin(Duration::from_secs(15)),
        Duration::from_secs(1)
    );
    assert_eq!(
        revert_margin(Duration::from_secs(3)),
        Duration::from_millis(200)
    );
}

/// The message follows from why the revert failed: with the display away and no record on
/// disk it is not "its layout stays" (no try is ruled out), and not "its record is kept".
#[test]
fn stopping_says_what_failed_not_what_is_on_disk() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let config = flaky_config(&dir, &display, reachable.clone(), Arc::default());
    let (log, _guard) = Warnings::capture();
    in_virtual_time(async {
        let daemon = Daemon::start_with(config).await;
        daemon.trial(60).await;
        reachable.store(false, SeqCst);
        display.drop_connection();
        std::fs::remove_file(dir.path().join("state").join(JOURNAL_FILE)).unwrap();
        assert!(daemon.applies.stop(VIRTUAL_LIMIT).await);
    });
    assert_eq!(log.lines_with("no record of it is kept"), 1);
    assert_eq!(log.lines_with("its layout stays"), 0);
    assert_eq!(log.lines_with(KEPT), 0);
}

/// The connection is found lost while the trial is taken back, and the new connection's
/// recovery cannot bring the layout before back: that is a trial not taken back, said so
/// (and not a daemon that merely reconnected).
#[test]
fn stopping_reports_a_reconnect_whose_recovery_cannot_restore_the_layout() {
    let dir = TempDir::new();
    let display = laptop_only();
    let (log, _guard) = Warnings::capture();
    in_virtual_time(async {
        let daemon = Daemon::start(&dir, &display).await;
        daemon.trial(60).await;
        display.drop_connection();
        fail_the_layout_before(&display);
        assert!(daemon.applies.stop(VIRTUAL_LIMIT).await);
        assert!(shows(&display, &extended_resolved()), "the trial is shown");
    });
    assert_eq!(log.lines_with("could not be taken back"), 1);
}

#[test]
fn stopping_leaves_a_confirmed_or_ended_trial_alone() {
    for end in ["confirm", "revert", "timeout"] {
        let dir = TempDir::new();
        let display = laptop_only();
        in_virtual_time(async {
            let mut daemon = Daemon::start(&dir, &display).await;
            daemon.trial(10).await;
            match end {
                "confirm" => drop(daemon.applies.confirm(3).await),
                "revert" => drop(daemon.applies.revert(3).await),
                _ => while daemon.next_event().await["event"] != "trial_ended" {},
            }
            assert!(!daemon.applies.trial_running(), "{end}");
            let applied = display.applied();
            assert!(daemon.applies.stop(VIRTUAL_LIMIT).await);
            assert_eq!(display.applied(), applied, "{end}");
        });
    }
}

#[test]
fn stopping_takes_back_the_trial_of_the_apply_it_waited_for() {
    let dir = TempDir::new();
    let display = laptop_only();
    let entered = Arc::new(AtomicBool::new(false));
    let (open, release) = std::sync::mpsc::channel::<()>();
    let mut config = display_config(dir.path(), &display);
    config.hooks.pre_apply = vec!["wait".into()];
    config.runner = Box::new(HeldHook {
        entered: entered.clone(),
        release: Mutex::new(Some(release)),
        recorder: HookRecorder::default(),
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let daemon = Daemon::start_with(config).await;
        let applies = daemon.applies.clone();
        let params = TrialApplyParams {
            target: Target::Layout { layout: extended() },
            timeout_secs: 60,
            expect: None,
        };
        let running = tokio::spawn(async move { applies.trial_apply(1, params).await });
        while !entered.load(SeqCst) {
            tokio::task::yield_now().await;
        }
        let applies = daemon.applies.clone();
        let stop = tokio::spawn(async move { applies.stop(VIRTUAL_LIMIT).await });
        tokio::task::yield_now().await;
        open.send(()).unwrap();
        assert!(stop.await.unwrap());
        assert!(json_of(running.await.unwrap())["result"].is_object());
        assert_eq!(display.applied(), [extended_resolved(), laptop_resolved()]);
        assert!(!journal_exists(&dir));
    });
}

/// A backend that loses its connection at the query that follows a failed apply, while
/// `armed`: the query of the check for a dark screen, after the layout before could not be
/// applied again. Fires once.
struct LoseAfterFailedApply {
    inner: Box<dyn DisplayBackend>,
    armed: Arc<AtomicBool>,
    failed: AtomicBool,
}

impl DisplayBackend for LoseAfterFailedApply {
    fn query(&self) -> Result<Vec<crabrandr_core::model::Output>, BackendError> {
        if self.failed.swap(false, SeqCst) && self.armed.swap(false, SeqCst) {
            return Err(BackendError::ConnectionLost(
                "the test loses the connection".to_owned(),
            ));
        }
        self.inner.query()
    }

    fn apply(&mut self, layout: &ResolvedLayout) -> Result<(), ApplyError> {
        self.inner
            .apply(layout)
            .inspect_err(|_| self.failed.store(true, SeqCst))
    }

    fn subscribe(&self) -> Result<crabrandr_core::backend::EventReceiver, BackendError> {
        self.inner.subscribe()
    }
}

#[test]
fn a_dropped_record_is_not_replaced_by_the_copy_when_the_check_lost_the_connection() {
    let dir = TempDir::new();
    let display = laptop_only();
    let armed = Arc::new(AtomicBool::new(false));
    let mut config = display_config(dir.path(), &display);
    let mut connect = config.connect;
    let lose = armed.clone();
    config.connect = Box::new(move || {
        let inner = connect()?;
        Ok(Box::new(LoseAfterFailedApply {
            inner,
            armed: lose.clone(),
            failed: AtomicBool::new(false),
        }) as Box<dyn DisplayBackend>)
    });
    in_virtual_time(async {
        let mut daemon = Daemon::start_with(config).await;
        daemon.trial(180).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        // Fails once: applying the layout before again would succeed.
        fail_the_layout_before(&display);
        armed.store(true, SeqCst);
        let answer = json_of(daemon.applies.revert(5).await);
        assert_eq!(error_code(&answer), "apply_failed", "{answer}");
        assert!(!armed.load(SeqCst), "the connection was not lost");
        assert_eq!(daemon.next_event().await["event"], "apply_failed");
        assert!(daemon.applies.revert_pending());
        assert!(!journal_exists(&dir));

        let message = assert_revert_failed(
            &mut daemon,
            &dir,
            "the layout before it could not be applied again: ",
        )
        .await;
        assert!(message.contains("the monitor says no"), "{message}");
        assert!(shows(&display, &extended_resolved()));
    });
}

/// After the trial was taken back, a take-back that began before the deadline with nobody
/// asking: `reverted`, and a later `revert` is refused as one without a trial.
async fn assert_reverted_early(daemon: &mut Daemon, display: &FakeDisplay) {
    assert_eq!(
        daemon.next_event().await,
        json!({"event": "trial_ended", "outcome": "reverted"})
    );
    assert!(!daemon.applies.revert_pending());
    assert!(!daemon.applies.trial_running());
    assert!(shows(display, &laptop_resolved()));
    let answer = json_of(daemon.applies.revert(8).await);
    assert_eq!(error_code(&answer), "invalid_state", "{answer}");
}

/// A trial's connection is lost, and the recovery that takes it back before the deadline
/// fails at its first query; it succeeds `after` that.
fn a_first_recovery_failed_before_the_deadline_is_no_time_out(after: Duration) {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let fail_on = Arc::new(AtomicUsize::new(0));
    let config = failing_query_config(&dir, &display, reachable, fail_on.clone());
    in_virtual_time(async {
        let mut daemon = Daemon::start_with(config).await;
        daemon.trial(180).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        display.drop_connection();
        assert!(daemon.applies.subscribe().await.is_err());
        fail_on.store(1, SeqCst);
        assert!(daemon.applies.subscribe().await.is_err());
        assert!(daemon.applies.revert_pending());
        tokio::time::sleep(after).await;
        assert!(daemon.applies.revert_pending());
        fail_on.store(0, SeqCst);
        assert_reverted_early(&mut daemon, &display).await;

        // The next trial is timed out as ever.
        daemon.trial(5).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        assert_eq!(
            daemon.next_event().await,
            json!({"event": "trial_ended", "outcome": "timed_out"})
        );
    });
}

#[test]
fn a_take_back_that_first_failed_before_the_deadline_is_not_called_a_time_out() {
    a_first_recovery_failed_before_the_deadline_is_no_time_out(Duration::ZERO);
}

#[test]
fn a_take_back_begun_before_the_deadline_that_works_after_it_is_not_called_a_time_out() {
    a_first_recovery_failed_before_the_deadline_is_no_time_out(Duration::from_secs(200));
}

#[test]
fn a_take_back_that_lost_the_connection_before_the_deadline_is_not_called_a_time_out() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let mut daemon = Daemon::start(&dir, &display).await;
        daemon.trial(180).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        display.drop_connection();
        assert!(daemon.applies.subscribe().await.is_err());
        // The recovery on the new connection loses it too.
        let steps = display.steps(&laptop_resolved());
        display.drop_connection_at(steps[0].clone());
        assert!(daemon.applies.subscribe().await.is_err());
        assert!(daemon.applies.revert_pending());
        assert_reverted_early(&mut daemon, &display).await;
    });
}

#[test]
fn a_revert_that_itself_takes_back_an_early_pending_trial_succeeds() {
    let dir = TempDir::new();
    let display = laptop_only();
    let reachable = Arc::new(AtomicBool::new(true));
    let fail_on = Arc::new(AtomicUsize::new(0));
    let config = failing_query_config(&dir, &display, reachable, fail_on.clone());
    in_virtual_time(async {
        let mut daemon = Daemon::start_with(config).await;
        daemon.trial(180).await;
        assert_eq!(daemon.next_event().await["event"], "trial_started");
        display.drop_connection();
        assert!(daemon.applies.subscribe().await.is_err());
        fail_on.store(1, SeqCst);
        assert!(daemon.applies.subscribe().await.is_err());
        tokio::time::sleep(Duration::from_secs(201)).await;
        assert!(daemon.applies.revert_pending());
        fail_on.store(0, SeqCst);

        let answer = json_of(daemon.applies.revert(7).await);
        assert!(answer.get("error").is_none(), "{answer}");
        assert!(
            answer["result"]
                .get("warnings")
                .is_none_or(|w| w == &json!([]))
        );
        assert_reverted_early(&mut daemon, &display).await;
    });
}

/// `trial_apply` with `expect` (R-GUI-8): what the client saw of [`laptop_only`].
fn seen_expect() -> Vec<ExpectedMonitor> {
    vec![
        ExpectedMonitor {
            monitor: crabrandr_core::model::MonitorId::Internal,
            connector: ConnectorName::new("eDP-1"),
        },
        ExpectedMonitor {
            monitor: crate::testutil::external_monitor(),
            connector: ConnectorName::new("DP-1"),
        },
    ]
}

async fn trial_expecting(daemon: &Daemon, expect: Option<Vec<ExpectedMonitor>>) -> Value {
    let params = TrialApplyParams {
        target: Target::Layout { layout: extended() },
        timeout_secs: 15,
        expect,
    };
    json_of(daemon.applies.trial_apply(2, params).await)
}

#[test]
fn a_trial_for_the_monitors_the_client_saw_starts() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let daemon = Daemon::start(&dir, &display).await;
        let answer = trial_expecting(&daemon, Some(seen_expect())).await;
        assert_eq!(answer["result"]["timeout_secs"], 15, "{answer}");
        assert!(shows(&display, &extended_resolved()));
    });
}

/// A monitor plugged in after the client read the monitors: the layout made without it
/// would switch it off, so nothing is applied.
#[test]
fn a_trial_for_monitors_no_longer_connected_answers_setup_changed() {
    let dir = TempDir::new();
    let display = laptop_only();
    display.connect(crabrandr_core::model::Output {
        connector: ConnectorName::new("DP-2"),
        connection: crabrandr_core::model::Connection::Connected,
        modes: vec![crate::testutil::mode(1920, 1080)],
        preferred_mode: Some(crate::testutil::mode(1920, 1080)),
        current: OutputConfig::Disabled,
        edid: Some(crate::testutil::edid(2)),
    });
    in_virtual_time(async {
        let mut daemon = Daemon::start(&dir, &display).await;
        let answer = trial_expecting(&daemon, Some(seen_expect())).await;
        assert_eq!(error_code(&answer), "setup_changed", "{answer}");
        assert!(display.applied().is_empty());
        assert!(!journal_exists(&dir));
        assert!(daemon.events().is_empty());
        // No trial runs: another may start.
        let answer = trial_expecting(&daemon, None).await;
        assert_eq!(answer["result"]["timeout_secs"], 15, "{answer}");
    });
}

#[test]
fn an_expect_that_names_a_monitor_or_connector_twice_is_invalid() {
    let dir = TempDir::new();
    let display = laptop_only();
    in_virtual_time(async {
        let daemon = Daemon::start(&dir, &display).await;
        let mut twice = seen_expect();
        twice.push(ExpectedMonitor {
            monitor: crate::testutil::external_monitor(),
            connector: ConnectorName::new("DP-2"),
        });
        let mut same_connector = seen_expect();
        same_connector[1].connector = ConnectorName::new("eDP-1");
        for expect in [twice, same_connector] {
            let answer = trial_expecting(&daemon, Some(expect)).await;
            assert_eq!(error_code(&answer), "invalid_params", "{answer}");
        }
        assert!(display.applied().is_empty());
    });
}
