//! Lid changes for the match-and-apply loop (R-PROF-3): closing or opening the lid often
//! produces no RandR event, so a thread waits on the lid source and wakes the loop, which
//! debounces the change like one of the display's.
//!
//! It only says *that* the lid changed. The reading that is fingerprinted is read anew by
//! every look ([`ReadLid`](super::ReadLid)), so a lid that flaps within the debounce period
//! ends as whatever it is once quiet.

use std::thread;

use crabrandr_core::lid::{LidError, LidSource};
use tokio::sync::watch;

use super::matching::Backoff;

/// Holds a new value after every lid change; changes not yet taken are one. It closes when
/// the source will report no more.
pub type LidChanges = watch::Receiver<()>;

/// Starts watching the lid. `None` when there is nothing to watch: `lid_aware = false`
/// (`source` is then not even called), no lid source (no logind), or no thread for it.
pub fn watch_lid<S: LidSource + Send + 'static>(
    lid_aware: bool,
    source: impl FnOnce() -> Result<S, LidError>,
) -> Option<LidChanges> {
    if !lid_aware {
        return None;
    }
    let mut source = match source() {
        Ok(source) => source,
        Err(error) => {
            tracing::info!(%error, "lid changes are not watched");
            return None;
        }
    };
    let (sender, changes) = watch::channel(());
    let spawned = thread::Builder::new()
        .name("crabrandr-lid".to_owned())
        .spawn(move || {
            let mut backoff = Backoff::default();
            loop {
                match source.wait_for_change() {
                    Ok(reading) => {
                        tracing::debug!(?reading, "the lid changed");
                        backoff.reset();
                        if sender.send(()).is_err() {
                            return;
                        }
                    }
                    Err(LidError::Stopped) => {
                        tracing::debug!("the lid source reports no more changes");
                        return;
                    }
                    Err(error) => {
                        let wait = backoff.next();
                        tracing::warn!(%error, ?wait, "cannot watch the lid; trying again");
                        thread::sleep(wait);
                    }
                }
            }
        });
    match spawned {
        Ok(_) => Some(changes),
        Err(error) => {
            tracing::error!(%error, "cannot start the thread that watches the lid");
            None
        }
    }
}

/// Waits for the next lid change. Without one to come it waits for ever.
pub(super) async fn changed(changes: &mut Option<LidChanges>) {
    if let Some(receiver) = changes
        && receiver.changed().await.is_ok()
    {
        return;
    }
    *changes = None;
    std::future::pending().await
}
