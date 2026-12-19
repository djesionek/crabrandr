//! Helpers shared by the socket tests: bounds that only stop a broken run from hanging,
//! and that say what the run was waiting for when they trip.

use std::fmt::Debug;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long a test waits for something that must happen. It only stops a broken run from
/// hanging: a passing run returns as soon as the event arrives and never approaches it.
/// The scenarios need a few milliseconds of work, but on a machine under heavy load the
/// scheduler alone can delay a thread or a spawned `i3` stand-in by seconds, so a tight
/// bound would measure the load, not the code.
pub const HANG_GUARD: Duration = Duration::from_secs(60);

/// The value of a wait that was bounded by [`HANG_GUARD`] (a `recv_timeout`, say). Panics
/// with `awaited` in the message if it ran out or the sender is gone.
#[track_caller]
pub fn within_guard<T, E: Debug>(result: Result<T, E>, awaited: &str) -> T {
    result.unwrap_or_else(|error| {
        panic!("gave up after {HANG_GUARD:?} (or lost the sender) waiting for {awaited}: {error:?}")
    })
}

/// Joins a fake-server thread, and panics with `what` in the message if it has not ended
/// within [`HANG_GUARD`], as when the client under test never closed its connection. The
/// stuck thread is left behind; the test has failed anyway.
#[track_caller]
pub fn join<T>(handle: JoinHandle<T>, what: &str) -> T {
    let start = Instant::now();
    while !handle.is_finished() {
        assert!(
            start.elapsed() < HANG_GUARD,
            "{what} did not end within {HANG_GUARD:?}: the client probably kept its connection open"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    handle.join().expect("the fake server thread panicked")
}
