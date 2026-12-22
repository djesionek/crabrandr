//! What the daemon tells the desktop about while the loop runs (R-Q-6).

use std::sync::mpsc::Receiver;

use super::*;
use crate::daemon::notify::{Notice, Notices};

const DP1: &str = "DP-1";

fn config(dir: &TempDir, display: &FakeDisplay) -> (DisplayConfig, Receiver<Notice>) {
    let (notices, received) = Notices::queued();
    let mut config = display_config(dir.path(), display);
    config.notices = notices;
    (config, received)
}

fn fail_next_apply(display: &FakeDisplay) {
    display.fail_apply_at(Step::global(ApplyStep::ScreenSize), "boom");
}

fn replug(display: &FakeDisplay) {
    display.disconnect(&ConnectorName::new(DP1));
    display.connect(monitor_1());
}

/// Looks until one tried to apply a profile to the docked setup.
async fn docked_look(daemon: &mut Daemon) -> Look {
    loop {
        match daemon.look().await {
            Ok(Matched::Unknown { .. } | Matched::SameSetup) => {}
            look => return look,
        }
    }
}

#[test]
fn a_failed_automatic_apply_is_told_once_until_the_setup_has_its_layout() {
    let dir = TempDir::new();
    let display = laptop_only();
    let docked = save_profile(&dir, &display, extended());
    // The panel alone again, as before the save.
    let display = laptop_only();
    let (config, received) = config(&dir, &display);
    in_virtual_time(async {
        fail_next_apply(&display);
        let mut daemon = Daemon::start(config).await;
        assert!(docked_look(&mut daemon).await.is_err());
        let notice = received.try_recv().expect("the failure is told");
        assert_eq!(
            notice.summary,
            format!("Profile `{docked}` was not applied")
        );
        assert!(notice.body.contains("boom"), "{}", notice.body);

        // The same failure again, after a replug.
        fail_next_apply(&display);
        replug(&display);
        assert!(docked_look(&mut daemon).await.is_err());
        assert_eq!(received.try_recv().ok(), None);

        replug(&display);
        assert!(matches!(
            docked_look(&mut daemon).await,
            Ok(Matched::Applied { .. })
        ));
        assert_eq!(received.try_recv().ok(), None);

        fail_next_apply(&display);
        replug(&display);
        assert!(docked_look(&mut daemon).await.is_err());
        assert!(received.try_recv().is_ok(), "news after a success");
        daemon.stop();
    });
}

#[test]
fn a_client_apply_that_fails_is_told_to_the_client_only() {
    let dir = TempDir::new();
    let display = laptop_only();
    let (config, received) = config(&dir, &display);
    in_virtual_time(async {
        let mut daemon = Daemon::start(config).await;
        daemon.look().await.unwrap();
        fail_next_apply(&display);
        let params = ApplyParams {
            target: Target::Layout { layout: extended() },
            save: false,
        };
        let response = daemon.applies.apply(1, params).await;
        assert!(
            matches!(response, crate::protocol::Response::Err { .. }),
            "{response:?}"
        );
        assert_eq!(received.try_recv().ok(), None);
        daemon.stop();
    });
}

#[test]
fn a_trial_that_cannot_be_taken_back_is_told() {
    let dir = TempDir::new();
    let display = laptop_only();
    let (config, received) = config(&dir, &display);
    in_virtual_time(async {
        let mut daemon = Daemon::start(config).await;
        daemon.look().await.unwrap();
        let params = TrialApplyParams {
            target: Target::Layout { layout: extended() },
            timeout_secs: 5,
            expect: None,
        };
        daemon.applies.trial_apply(1, params).await;
        assert_eq!(received.try_recv().ok(), None);
        fail_next_apply(&display);
        // The trial's time runs out.
        tokio::time::sleep(QUIET).await;
        let notice = received.try_recv().expect("the failed revert is told");
        assert_eq!(notice.summary, "The trial layout could not be taken back");
        assert!(notice.body.contains("boom"), "{}", notice.body);
        daemon.stop();
    });
}

/// The docked setup, whose automatic apply failed and was told.
async fn told_failure(dir: &TempDir) -> (FakeDisplay, Daemon, Receiver<Notice>) {
    let display = laptop_only();
    save_profile(dir, &display, extended());
    let display = laptop_only();
    let (config, received) = config(dir, &display);
    fail_next_apply(&display);
    let mut daemon = Daemon::start(config).await;
    assert!(docked_look(&mut daemon).await.is_err());
    received.try_recv().expect("the failure is told");
    (display, daemon, received)
}

async fn fails_and_is_told(
    display: &FakeDisplay,
    daemon: &mut Daemon,
    received: &Receiver<Notice>,
) {
    fail_next_apply(display);
    replug(display);
    assert!(docked_look(daemon).await.is_err());
    assert!(
        received.try_recv().is_ok(),
        "news after the client's layout"
    );
}

#[test]
fn a_clients_apply_makes_the_next_failure_news() {
    let dir = TempDir::new();
    in_virtual_time(async {
        let (display, mut daemon, received) = told_failure(&dir).await;
        let params = ApplyParams {
            target: Target::Layout { layout: extended() },
            save: false,
        };
        let response = daemon.applies.apply(1, params).await;
        assert!(
            matches!(response, crate::protocol::Response::Ok { .. }),
            "{response:?}"
        );
        fails_and_is_told(&display, &mut daemon, &received).await;
        daemon.stop();
    });
}

#[test]
fn a_confirmed_trial_makes_the_next_failure_news() {
    let dir = TempDir::new();
    in_virtual_time(async {
        let (display, mut daemon, received) = told_failure(&dir).await;
        let params = TrialApplyParams {
            target: Target::Layout { layout: extended() },
            timeout_secs: 30,
            expect: None,
        };
        daemon.applies.trial_apply(1, params).await;
        let response = daemon.applies.confirm(2).await;
        assert!(
            matches!(response, crate::protocol::Response::Ok { .. }),
            "{response:?}"
        );
        fails_and_is_told(&display, &mut daemon, &received).await;
        daemon.stop();
    });
}
