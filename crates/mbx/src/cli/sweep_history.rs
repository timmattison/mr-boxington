//! The history of the collections: one JSON line for each of them.
//!
//! What a collection prints goes to a terminal or to the next build, and is
//! soon gone from both. The history stays, and tells later why a cache got
//! smaller: what each collection removed, and which limit made it do so.

use super::gc::FreeSpace;
use crate::config::{Config, RetentionSettings};
use crate::rotating_log::{MAX_BYTES, RotatingLog};
use crate::store;
use eyre::Result;
use serde::Serialize;
use std::path::Path;

/// Where the history is in the action store, beside the other records of the
/// collector.
const DIRECTORY: &str = "gc/v1";
const LOG: RotatingLog = RotatingLog {
    file: "sweep-history.jsonl",
    previous: "sweep-history.jsonl.1",
    // The writer holds the collector lock.
    lock: None,
    max_bytes: MAX_BYTES,
};
/// The `v` of each line. A change that breaks a reader increases it.
const VERSION: u8 = 1;

/// What started a collection.
#[derive(Debug, Serialize)]
#[serde(tag = "trigger", content = "flags", rename_all = "lowercase")]
pub(super) enum Trigger {
    /// The sweep that a build starts.
    Automatic,
    /// `mbx gc`, with the flags that change what it removes.
    Explicit(Flags),
}

#[derive(Debug, Serialize)]
pub(super) struct Flags {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) max_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) rustc_version: Option<String>,
}

/// The settings that decide what a collection removes, in bytes, with `None`
/// for a limit that is off.
#[derive(Debug, Serialize)]
struct Settings {
    gc_max_size: u64,
    gc_max_total_size: Option<u64>,
    /// For the disk of the cache, when the setting is a share of each disk.
    gc_min_free_size: Option<u64>,
    target_max_size: Option<u64>,
    gc_incremental_max_size: Option<u64>,
    cache_executables: bool,
}

impl Settings {
    fn new(config: &Config, retention: &RetentionSettings) -> Self {
        Self {
            gc_max_size: config.gc.max_bytes,
            gc_max_total_size: retention.max_total_bytes,
            gc_min_free_size: retention.min_free.and_then(|min_free| {
                crate::util::disk_space(&config.cache_dir).map(|space| min_free.bytes(space.total))
            }),
            target_max_size: retention.target_max_bytes,
            gc_incremental_max_size: retention.incremental_max_bytes,
            cache_executables: retention.cache_executables,
        }
    }
}

/// What one pass over a class removed, and what it left.
pub(super) struct Pass {
    removed_count: u64,
    removed_bytes: u64,
    remaining_bytes: u64,
}

impl From<&store::GcOutcome> for Pass {
    fn from(outcome: &store::GcOutcome) -> Self {
        Self {
            removed_count: outcome
                .removed_objects
                .saturating_add(outcome.removed_action_results),
            removed_bytes: outcome.removed_bytes,
            remaining_bytes: outcome.remaining_bytes,
        }
    }
}

/// What a collection did to one class of the data that mbx keeps.
///
/// The default is a class that the collection could not measure.
#[derive(Debug, Default, Serialize)]
pub(super) struct Class {
    before_bytes: Option<u64>,
    after_bytes: Option<u64>,
    removed_count: u64,
    removed_bytes: u64,
}

impl Class {
    /// Count a pass over the class, after those already counted.
    pub(super) fn add(&mut self, pass: impl Into<Pass>) {
        let pass = pass.into();
        self.count(pass.removed_count, pass.removed_bytes);
        self.after_bytes = Some(pass.remaining_bytes);
    }

    fn count(&mut self, removed: u64, bytes: u64) {
        self.removed_count = self.removed_count.saturating_add(removed);
        self.removed_bytes = self.removed_bytes.saturating_add(bytes);
    }
}

#[derive(Debug, Default, Serialize)]
pub(super) struct Classes {
    pub(super) action_store: Class,
}

/// The size that the collection held the action store to.
#[derive(Debug, Default, Serialize)]
pub(super) struct StoreBudget {
    applied_bytes: u64,
}

impl StoreBudget {
    pub(super) fn new(applied_bytes: u64) -> Self {
        Self { applied_bytes }
    }
}

/// What a disk had free before and after a collection; `None` when it could
/// not be measured.
#[derive(Debug, Serialize)]
struct DiskFreeSpace {
    path: String,
    before_bytes: Option<u64>,
    after_bytes: Option<u64>,
}

#[derive(Serialize)]
struct Line<'a> {
    v: u8,
    mbx_version: &'static str,
    pid: u32,
    started: String,
    finished: String,
    #[serde(flatten)]
    trigger: &'a Trigger,
    settings: Settings,
    store_budget: &'a StoreBudget,
    classes: &'a Classes,
    free_space: Vec<DiskFreeSpace>,
}

/// One collection, from its start until its line is written.
pub(super) struct Collection {
    trigger: Trigger,
    started: jiff::Timestamp,
    free_before: FreeSpace,
    pub(super) store_budget: StoreBudget,
    pub(super) classes: Classes,
}

impl Collection {
    /// Start to measure a collection that has the collector lock.
    pub(super) fn start(config: &Config, trigger: Trigger) -> Self {
        Self {
            trigger,
            started: jiff::Timestamp::now(),
            free_before: FreeSpace::measure(config, &crate::util::disk_space),
            store_budget: StoreBudget::default(),
            classes: Classes::default(),
        }
    }

    /// Count the results of whole compiler versions that the collection
    /// removed before it measured the store.
    pub(super) fn removed_compilers(&mut self, stale: &store::GcOutcome) {
        let Pass {
            removed_count,
            removed_bytes,
            ..
        } = stale.into();
        self.classes
            .action_store
            .count(removed_count, removed_bytes);
    }

    /// Count the sweep of the store to its budget.
    pub(super) fn swept_store(
        &mut self,
        outcome: &store::GcOutcome,
        detail: &store::CollectionDetail,
    ) {
        let action_store = &mut self.classes.action_store;
        // The compiler versions were gone when the sweep measured the store.
        action_store.before_bytes = Some(
            detail
                .bytes_before
                .saturating_add(action_store.removed_bytes),
        );
        action_store.add(outcome);
    }

    /// The sweep of the store failed, and `remaining` is what the store holds,
    /// if that can be told.
    pub(super) fn store_not_swept(&mut self, remaining: Option<u64>) {
        self.classes.action_store.after_bytes = remaining;
    }

    /// Append the line of this collection. The caller holds the collector
    /// lock.
    ///
    /// A collection never fails because of its line: the disk that made it
    /// necessary can be too full for one.
    pub(super) fn record(self, config: &Config, retention: &RetentionSettings) {
        if let Err(error) = self.append(config, retention) {
            log::debug!("the collection is not in the history: {error:#}");
        }
    }

    fn append(&self, config: &Config, retention: &RetentionSettings) -> Result<()> {
        let mut line = serde_json::to_vec(&Line {
            v: VERSION,
            mbx_version: env!("CARGO_PKG_VERSION"),
            pid: std::process::id(),
            started: utc(self.started),
            finished: utc(jiff::Timestamp::now()),
            trigger: &self.trigger,
            settings: Settings::new(config, retention),
            store_budget: &self.store_budget,
            classes: &self.classes,
            free_space: self.free_space(config),
        })?;
        line.push(b'\n');
        LOG.append(&config.store_dir().join(DIRECTORY), &line)
    }

    /// The disk of the cache, and that of the managed targets when it is a
    /// disk of its own.
    fn free_space(&self, config: &Config) -> Vec<DiskFreeSpace> {
        let before = self.free_before;
        let after = FreeSpace::measure(config, &crate::util::disk_space);
        let disk = |path: &Path, before_bytes, after_bytes| DiskFreeSpace {
            path: absolute(path),
            before_bytes,
            after_bytes,
        };
        let mut disks = vec![disk(&config.cache_dir, before.cache, after.cache)];
        if before.targets.or(after.targets).is_some() {
            disks.push(disk(&config.target.root, before.targets, after.targets));
        }
        disks
    }
}

/// ISO 8601 with milliseconds.
fn utc(time: jiff::Timestamp) -> String {
    time.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// `path` for a reader in another directory. A path does not have to be valid
/// text, and JSON does.
fn absolute(path: &Path) -> String {
    std::path::absolute(path)
        .as_deref()
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}
