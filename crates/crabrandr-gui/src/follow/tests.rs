use std::sync::atomic::{AtomicU32, Ordering};

use crabrandr_core::model::{Connection, ConnectorName, Mode, Output, OutputConfig};
use iced::futures::StreamExt;

use super::*;
use crate::session::tests::harness;

/// Longer than anything here should take.
const HANG: Duration = Duration::from_secs(10);

async fn next(events: &mut (impl Stream<Item = Event> + Unpin)) -> Event {
    tokio::time::timeout(HANG, events.next())
        .await
        .expect("no event within the hang guard")
        .expect("the events ended")
}

/// Whether nothing comes for a while after a burst has been reported.
async fn quiet(events: &mut (impl Stream<Item = Event> + Unpin)) -> bool {
    tokio::time::timeout(SETTLE * 3, events.next())
        .await
        .is_err()
}

fn hdmi() -> Output {
    let mode = Mode {
        width: 1280,
        height: 720,
        refresh: None,
        interlaced: false,
    };
    Output {
        connector: ConnectorName::new("HDMI-1"),
        connection: Connection::Connected,
        modes: vec![mode],
        preferred_mode: Some(mode),
        current: OutputConfig::Disabled,
        edid: None,
    }
}

#[tokio::test]
async fn a_monitor_plugged_in_and_out_is_reported_once_per_burst() {
    let h = harness();
    let display = h.display.clone();
    let mut events = Box::pin(changes(Arc::new(h.session)));
    assert_eq!(next(&mut events).await, Event::Following);
    // What changed before the subscription is read.
    assert_eq!(next(&mut events).await, Event::Changed);
    assert!(quiet(&mut events).await);

    display.connect(hdmi());
    display.disconnect(&ConnectorName::new("HDMI-1"));
    display.connect(hdmi());

    assert_eq!(next(&mut events).await, Event::Changed);
    assert!(quiet(&mut events).await);

    display.disconnect(&ConnectorName::new("HDMI-1"));
    assert_eq!(next(&mut events).await, Event::Changed);
}

#[tokio::test]
async fn events_that_cannot_be_had_are_said_and_tried_again() {
    let mut h = harness();
    let display = h.display.clone();
    let tries = Arc::new(AtomicU32::new(0));
    h.session.connect = Box::new({
        let tries = Arc::clone(&tries);
        move || {
            if tries.fetch_add(1, Ordering::SeqCst) == 0 {
                anyhow::bail!("no display yet");
            }
            Ok(Box::new(display.backend()))
        }
    });
    let mut events = Box::pin(changes_every(
        Arc::new(h.session),
        Duration::from_millis(50),
    ));

    assert_eq!(
        next(&mut events).await,
        Event::Failed("no display yet".to_owned())
    );
    assert_eq!(next(&mut events).await, Event::Following);
    // What changed while nothing was followed is read.
    assert_eq!(next(&mut events).await, Event::Changed);
    assert_eq!(tries.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn lost_events_are_said_and_followed_again() {
    let h = harness();
    let display = h.display.clone();
    let mut events = Box::pin(changes_every(
        Arc::new(h.session),
        Duration::from_millis(50),
    ));
    assert_eq!(next(&mut events).await, Event::Following);
    assert_eq!(next(&mut events).await, Event::Changed);

    display.drop_connection();

    let mut seen = Vec::new();
    while !matches!(seen.last(), Some(Event::Failed(_))) {
        seen.push(next(&mut events).await);
    }
    assert!(
        seen.iter()
            .all(|e| matches!(e, Event::Changed | Event::Failed(_))),
        "{seen:?}"
    );
    assert_eq!(next(&mut events).await, Event::Following);
    assert_eq!(next(&mut events).await, Event::Changed);
}

#[test]
fn every_window_has_one_subscription() {
    use std::hash::{BuildHasher, RandomState};
    let state = RandomState::new();
    let one = follow_source();
    let other = follow_source();
    assert_eq!(state.hash_one(&one), state.hash_one(&other));
}

fn follow_source() -> Source {
    Source(Arc::new(harness().session))
}

/// A display whose events are the ones handed in, once.
struct Handed(Arc<std::sync::Mutex<Option<EventReceiver>>>);

impl crabrandr_core::backend::DisplayBackend for Handed {
    fn query(&self) -> Result<Vec<Output>, crabrandr_core::backend::BackendError> {
        Ok(Vec::new())
    }

    fn capabilities(
        &self,
    ) -> Result<
        std::collections::BTreeMap<ConnectorName, crabrandr_core::model::Capabilities>,
        crabrandr_core::backend::BackendError,
    > {
        Ok(Default::default())
    }

    fn apply(
        &mut self,
        _: &crabrandr_core::model::ResolvedLayout,
    ) -> Result<(), crabrandr_core::backend::ApplyError> {
        panic!("nothing is applied here")
    }

    fn subscribe(&self) -> Result<EventReceiver, crabrandr_core::backend::BackendError> {
        Ok(self.0.lock().unwrap().take().expect("subscribed once"))
    }
}

/// With no event at all, the thread still notices within [`CHECK`] that the window has
/// gone, and lets go of the display's events.
#[tokio::test]
async fn the_thread_ends_with_the_window_while_nothing_happens() {
    let mut h = harness();
    let (sender, receiver) = std::sync::mpsc::channel();
    let handed = Arc::new(std::sync::Mutex::new(Some(EventReceiver::new(
        receiver,
        (),
    ))));
    h.session.connect = Box::new(move || Ok(Box::new(Handed(Arc::clone(&handed)))));
    let mut events = Box::pin(changes(Arc::new(h.session)));
    assert_eq!(next(&mut events).await, Event::Following);
    assert_eq!(next(&mut events).await, Event::Changed);

    drop(events);
    tokio::time::sleep(CHECK * 2 + Duration::from_millis(500)).await;

    let event = crabrandr_core::backend::BackendEvent::Changed(ConnectorName::new("eDP-1"));
    assert!(sender.send(Ok(event)).is_err(), "the thread still listens");
}
