//! Reads the store totals for the dashboard.

use crate::store::StoreStats;
use std::path::Path;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// What the dashboard knows about the totals of the store.
#[derive(Debug)]
pub(crate) enum StoreUsage {
    /// No walk ended yet.
    Reading,
    /// The last walk failed.
    Unavailable,
    /// What the last walk found.
    Known(StoreStats),
}

impl StoreUsage {
    /// The totals, or the text that a screen shows in their place.
    pub(crate) fn totals(&self) -> Result<&StoreStats, &'static str> {
        match self {
            Self::Reading => Err("Reading the store…"),
            Self::Unavailable => Err("Store usage unavailable"),
            Self::Known(stats) => Ok(stats),
        }
    }
}

/// Reads the totals of the store at a path, or gives `None` when it cannot.
type ReadStore = dyn Fn(&Path) -> Option<StoreStats> + Send + Sync;

/// Tells the time.
type Clock = dyn Fn() -> Instant + Send + Sync;

/// A thread that walks the store. It gives the totals and the time of its end.
type Worker = JoinHandle<(Option<StoreStats>, Instant)>;

/// How long the store rests after a walk that took `walk`.
///
/// A store that is slow to walk is slow because of its disk, which the builds
/// need too. Ten times the walk keeps the dashboard at about a tenth of it.
fn rest_after(walk: Duration) -> Duration {
    walk.saturating_mul(10).max(super::STORE_REFRESH)
}

/// The walk over every file of the store that finds its totals.
///
/// A large store takes many seconds to walk, so the walk runs on a worker
/// thread and only [`Self::wait`] waits for it. At most one walk runs at a
/// time, and the store rests between two walks.
pub(crate) struct StoreWalk {
    read: Arc<ReadStore>,
    now: Arc<Clock>,
    /// The walk that runs, and when it started.
    running: Option<(Instant, Worker)>,
    /// When the last walk ended, and how long the store rests after it.
    rest: Option<(Instant, Duration)>,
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
            running: None,
            rest: None,
            ended: None,
        }
    }

    /// Start a walk of `store`, unless one runs or the store still rests.
    pub(crate) fn start_if_due(&mut self, store: &Path) {
        let started = (self.now)();
        let rests = self
            .rest
            .is_some_and(|(since, rest)| started.saturating_duration_since(since) < rest);
        if self.running.is_some() || rests {
            return;
        }
        let read = Arc::clone(&self.read);
        let now = Arc::clone(&self.now);
        let store = store.to_path_buf();
        let worker = std::thread::Builder::new()
            .name("tui-store".into())
            .spawn(move || {
                let stats = read(&store);
                // Read here, because the dashboard looks only once per tick.
                (stats, now())
            });
        self.follow(started, worker);
    }

    /// Take over a worker that just started, or that could not start.
    fn follow(&mut self, started: Instant, worker: std::io::Result<Worker>) {
        match worker {
            Ok(worker) => self.running = Some((started, worker)),
            Err(_) => self.end(started, None, started),
        }
    }

    fn end(&mut self, started: Instant, stats: Option<StoreStats>, ended: Instant) {
        self.rest = Some((ended, rest_after(ended.saturating_duration_since(started))));
        self.ended = Some(stats.map_or(StoreUsage::Unavailable, StoreUsage::Known));
    }

    /// Wait for the end of the walk that runs, if one runs.
    pub(crate) fn wait(&mut self) {
        if let Some((started, worker)) = self.running.take() {
            // A worker that panicked found no totals, like a walk that failed.
            let (stats, ended) = worker.join().unwrap_or_else(|_| (None, (self.now)()));
            self.end(started, stats, ended);
        }
    }

    /// The result of a walk that ended since the last call. Never waits.
    pub(crate) fn take(&mut self) -> Option<StoreUsage> {
        if self
            .running
            .as_ref()
            .is_some_and(|(_, worker)| worker.is_finished())
        {
            self.wait();
        }
        self.ended.take()
    }
}

#[cfg(test)]
#[path = "store_walk_tests.rs"]
pub(crate) mod tests;
