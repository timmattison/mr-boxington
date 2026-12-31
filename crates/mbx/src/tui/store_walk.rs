//! Reads the store totals for the dashboard.

use crate::store::StoreStats;
use std::path::Path;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// What the dashboard knows about the totals of the store.
#[derive(Debug)]
pub(crate) enum StoreUsage {
    /// The last walk failed.
    Unavailable,
    /// What the last walk found.
    Known(StoreStats),
}

impl StoreUsage {
    /// The totals, or the text that a screen shows in their place.
    pub(crate) fn totals(&self) -> Result<&StoreStats, &'static str> {
        match self {
            Self::Unavailable => Err("Store usage unavailable"),
            Self::Known(stats) => Ok(stats),
        }
    }
}

/// Reads the totals of the store at a path, or gives `None` when it cannot.
type ReadStore = dyn Fn(&Path) -> Option<StoreStats> + Send + Sync;

/// A thread that walks the store.
type Worker = JoinHandle<Option<StoreStats>>;

/// Tells the time.
type Clock = dyn Fn() -> Instant + Send + Sync;

/// How long the store rests after a walk that took `walk`.
fn rest_after(_walk: Duration) -> Duration {
    Duration::ZERO
}

/// The walk over every file of the store that finds its totals.
///
/// A large store takes many seconds to walk, so the walk runs on a worker
/// thread and only [`Self::wait`] waits for it.
pub(crate) struct StoreWalk {
    read: Arc<ReadStore>,
    now: Arc<Clock>,
    worker: Option<Worker>,
    /// The result of a walk that ended, until [`Self::take`] gives it away.
    ended: Option<StoreUsage>,
}

impl StoreWalk {
    /// A walk that finds the totals with `read` and tells the time with `now`.
    pub(crate) fn new(
        read: impl Fn(&Path) -> Option<StoreStats> + Send + Sync + 'static,
        now: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> Self {
        Self {
            read: Arc::new(read),
            now: Arc::new(now),
            worker: None,
            ended: None,
        }
    }

    pub(crate) fn start_if_due(&mut self, store: &Path) {
        let read = Arc::clone(&self.read);
        let store = store.to_path_buf();
        let worker = std::thread::Builder::new()
            .name("tui-store".into())
            .spawn(move || read(&store));
        self.follow(worker);
    }

    /// Take over a worker that just started, or that could not start.
    fn follow(&mut self, worker: std::io::Result<Worker>) {
        self.worker = worker.ok();
    }

    /// Wait for the end of the walk that runs, if one runs.
    pub(crate) fn wait(&mut self) {
        if let Some(worker) = self.worker.take() {
            // A worker that panicked found no totals, like a walk that failed.
            let stats = worker.join().ok().flatten();
            self.ended = Some(stats.map_or(StoreUsage::Unavailable, StoreUsage::Known));
        }
    }

    /// The result of a walk that ended since the last call. Never waits.
    pub(crate) fn take(&mut self) -> Option<StoreUsage> {
        if self.worker.as_ref().is_some_and(JoinHandle::is_finished) {
            self.wait();
        }
        self.ended.take()
    }
}

#[cfg(test)]
#[path = "store_walk_tests.rs"]
pub(crate) mod tests;
