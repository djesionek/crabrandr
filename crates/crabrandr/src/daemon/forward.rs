//! Hands what a subscription delivers to the runtime. The channel it arrives on is a plain
//! `std` one, which a task cannot wait on, so a thread does.
//!
//! The thread blocks until an item arrives or the channel closes; it never wakes to look
//! whether the task still listens (R-Q-1). The task's side holds the subscription's guard
//! instead: dropping it ends the subscription, which closes the channel and so wakes the
//! thread.

use std::{sync::mpsc::Receiver, thread};

use tokio::sync::mpsc;

/// The task's side of a subscription. Dropping it ends the subscription and its threads.
pub(super) struct Forwarded<T> {
    items: mpsc::UnboundedReceiver<T>,
    guard: Option<Box<dyn Send>>,
}

impl<T: Send + 'static> Forwarded<T> {
    /// Takes the two parts of a subscription. The thread is called `name`; the log calls
    /// what it watches `what`.
    pub(super) fn new(
        name: &str,
        what: &str,
        (receiver, guard): (Receiver<T>, Box<dyn Send>),
    ) -> Self {
        let (sender, items) = mpsc::unbounded_channel();
        let spawned = thread::Builder::new().name(name.to_owned()).spawn(move || {
            while let Ok(item) = receiver.recv() {
                if sender.send(item).is_err() {
                    return;
                }
            }
        });
        if let Err(error) = spawned {
            // The sender went with the closure: the task sees delivery end and tries again.
            tracing::error!(%error, "cannot start the thread that watches {what}");
        }
        Self {
            items,
            guard: Some(guard),
        }
    }

    /// Items a test sends itself, with no thread and nothing to end.
    #[cfg(test)]
    pub(super) fn from_items(items: mpsc::UnboundedReceiver<T>) -> Self {
        Self { items, guard: None }
    }

    /// The next item; `None` when delivery ended.
    pub(super) async fn recv(&mut self) -> Option<T> {
        self.items.recv().await
    }
}

impl<T> Drop for Forwarded<T> {
    fn drop(&mut self) {
        // On a thread of its own: a guard may wait for its backend's threads, and the
        // runtime's one thread must go on, for a trial's revert say.
        if let Some(guard) = self.guard.take()
            && let Err(error) = thread::Builder::new()
                .name("crabrandr-stop".to_owned())
                .spawn(move || drop(guard))
        {
            // The guard went with the closure, so the subscription has ended all the same.
            tracing::debug!(%error, "no thread to end a subscription on");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc as std_mpsc, time::Duration};

    use super::*;

    const HANG_GUARD: Duration = Duration::from_secs(10);

    /// The kernel keeps 15 characters of a thread's name.
    fn voluntary_switches(name: &str) -> Option<u64> {
        let name = &name[..name.len().min(15)];
        for task in std::fs::read_dir("/proc/self/task").unwrap().flatten() {
            let comm = std::fs::read_to_string(task.path().join("comm")).unwrap_or_default();
            if comm.trim() == name {
                let status = std::fs::read_to_string(task.path().join("status")).ok()?;
                let line = status
                    .lines()
                    .find_map(|l| l.strip_prefix("voluntary_ctxt_switches:"))?;
                return line.trim().parse().ok();
            }
        }
        None
    }

    type Parts = (Receiver<u32>, Box<dyn Send>);

    /// A subscription whose guard, as a backend's does, owns the sending side.
    fn subscription() -> (std_mpsc::Sender<u32>, Parts) {
        let (sender, receiver) = std_mpsc::channel();
        (sender.clone(), (receiver, Box::new(sender)))
    }

    #[test]
    fn the_thread_sleeps_until_an_item_comes() {
        let (sender, parts) = subscription();
        let mut forwarded = Forwarded::new("fwd-idle-test", "a test", parts);
        std::thread::sleep(Duration::from_millis(200));
        let before = voluntary_switches("fwd-idle-test").expect("the thread runs");
        std::thread::sleep(Duration::from_millis(1100));
        let woken = voluntary_switches("fwd-idle-test").expect("the thread runs") - before;
        // A look every 250 ms would wake it four times.
        assert!(woken <= 1, "the idle thread woke {woken} times");

        sender.send(7).unwrap();
        assert_eq!(forwarded.items.blocking_recv(), Some(7));
    }

    #[test]
    fn dropping_it_ends_the_thread_though_no_item_comes() {
        let (sender, parts) = subscription();
        drop(sender);
        let forwarded = Forwarded::new("fwd-drop-test", "a test", parts);
        std::thread::sleep(Duration::from_millis(100));
        assert!(voluntary_switches("fwd-drop-test").is_some());
        drop(forwarded);
        let dropped = std::time::Instant::now();
        while voluntary_switches("fwd-drop-test").is_some() {
            assert!(dropped.elapsed() < HANG_GUARD, "the thread still waits");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A guard that waits for its backend must not hold up the runtime.
    #[test]
    fn dropping_it_does_not_wait_for_the_guard() {
        struct Slow(std_mpsc::Receiver<()>, std_mpsc::Sender<()>);
        impl Drop for Slow {
            fn drop(&mut self) {
                let _ = self.0.recv_timeout(HANG_GUARD);
                let _ = self.1.send(());
            }
        }
        let (go, wait) = std_mpsc::channel();
        let (done, ended) = std_mpsc::channel();
        let (_sender, receiver) = std_mpsc::channel::<u32>();
        let guard: Box<dyn Send> = Box::new(Slow(wait, done));
        drop(Forwarded::new("fwd-slow-test", "a test", (receiver, guard)));
        assert!(ended.try_recv().is_err(), "the drop waited");
        go.send(()).unwrap();
        ended
            .recv_timeout(HANG_GUARD)
            .expect("the guard is dropped");
    }
}
