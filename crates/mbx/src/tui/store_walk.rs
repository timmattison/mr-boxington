//! Reads the store totals for the dashboard.

use crate::store::StoreStats;
use std::path::Path;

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

/// The walk over every file of the store that finds its totals.
pub(crate) struct StoreWalk {
    read: Box<ReadStore>,
    /// The result of a walk that ended, until [`Self::take`] gives it away.
    ended: Option<StoreUsage>,
}

impl StoreWalk {
    pub(crate) fn new(read: impl Fn(&Path) -> Option<StoreStats> + Send + Sync + 'static) -> Self {
        Self {
            read: Box::new(read),
            ended: None,
        }
    }

    pub(crate) fn start_if_due(&mut self, store: &Path) {
        self.ended = Some((self.read)(store).map_or(StoreUsage::Unavailable, StoreUsage::Known));
    }

    /// Wait for the end of the walk that runs, if one runs.
    pub(crate) fn wait(&mut self) {}

    /// The result of a walk that ended since the last call.
    pub(crate) fn take(&mut self) -> Option<StoreUsage> {
        self.ended.take()
    }
}

#[cfg(test)]
#[path = "store_walk_tests.rs"]
pub(crate) mod tests;
