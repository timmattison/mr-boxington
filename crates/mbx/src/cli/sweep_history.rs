//! The history of the collections: one JSON line for each of them.
//!
//! What a collection prints goes to a terminal or to the next build, and is
//! soon gone from both. The history stays, and tells later why a cache got
//! smaller: what each collection removed, and which limit made it do so.

use super::gc::{FreeSpace, LowDisk, ShortDisks};
use super::limits_record::Refusal;
use crate::build_server::inputs as build_server;
use crate::config::{Config, RetentionSettings};
use crate::rotating_log::{MAX_BYTES, RotatingLog};
use crate::{incremental, out_dir, store, target};
use jdx_err::Result;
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

/// A number of things that a collection removed, and their bytes. `None` when
/// a pass failed, because it can remove things before it fails.
#[derive(Debug, Serialize)]
pub(super) struct Removed {
    removed_count: Option<u64>,
    removed_bytes: Option<u64>,
}

/// Nothing was removed.
impl Default for Removed {
    fn default() -> Self {
        Self::known(0, 0)
    }
}

impl Removed {
    const UNKNOWN: Self = Self {
        removed_count: None,
        removed_bytes: None,
    };

    fn known(count: u64, bytes: u64) -> Self {
        Self {
            removed_count: Some(count),
            removed_bytes: Some(bytes),
        }
    }

    /// A sum with an unknown part is unknown.
    pub(super) fn add(&mut self, other: &Self) {
        let sum = |a: Option<u64>, b: Option<u64>| a.zip(b).map(|(a, b)| a.saturating_add(b));
        self.removed_count = sum(self.removed_count, other.removed_count);
        self.removed_bytes = sum(self.removed_bytes, other.removed_bytes);
    }
}

/// The objects that the store gave up before all others, which are those of
/// test binaries and executables while `cache_executables` is off.
impl From<&store::CollectionDetail> for Removed {
    fn from(detail: &store::CollectionDetail) -> Self {
        Self::known(detail.evicted_first_objects, detail.evicted_first_bytes)
    }
}

/// What one pass over a class found, removed, and left.
pub(super) struct Pass {
    /// `None` when the pass does not tell, or could not see all of the class.
    before_bytes: Option<u64>,
    removed: Removed,
    /// `None` when the pass could not see all of the class.
    remaining_bytes: Option<u64>,
}

impl Pass {
    /// A pass that failed. It can remove things before it fails, thus only
    /// what the class holds now can be told, in `remaining_bytes`.
    pub(super) fn failed(remaining_bytes: Option<u64>) -> Self {
        Self {
            before_bytes: None,
            removed: Removed::UNKNOWN,
            remaining_bytes,
        }
    }

    /// This pass, over a class that held `bytes` before it.
    pub(super) fn over(self, bytes: Option<u64>) -> Self {
        Self {
            before_bytes: bytes,
            ..self
        }
    }
}

/// What the store held before is in its [`store::CollectionDetail`], thus a
/// caller gives it to [`Pass::over`].
impl From<&store::GcOutcome> for Pass {
    fn from(outcome: &store::GcOutcome) -> Self {
        Self {
            before_bytes: None,
            removed: Removed::known(
                outcome
                    .removed_objects
                    .saturating_add(outcome.removed_action_results),
                outcome.removed_bytes,
            ),
            remaining_bytes: Some(outcome.remaining_bytes),
        }
    }
}

/// Whole target directories, and unused units of those that stay.
impl From<&target::CollectionOutcome> for Pass {
    fn from(outcome: &target::CollectionOutcome) -> Self {
        Self {
            before_bytes: Some(outcome.bytes_before),
            removed: Removed::known(
                outcome.removed_views.saturating_add(outcome.removed_units),
                outcome.freed_bytes(),
            ),
            remaining_bytes: Some(outcome.remaining_bytes),
        }
    }
}

/// Whole units, and finished sessions of the units that stay.
impl From<&incremental::PruneOutcome> for Pass {
    fn from(outcome: &incremental::PruneOutcome) -> Self {
        Self {
            before_bytes: Some(
                outcome
                    .remaining_bytes
                    .saturating_add(outcome.removed_bytes),
            ),
            removed: Removed::known(
                outcome
                    .removed_units
                    .saturating_add(outcome.removed_sessions),
                outcome.removed_bytes,
            ),
            remaining_bytes: Some(outcome.remaining_bytes),
        }
    }
}

impl From<&out_dir::PruneOutcome> for Pass {
    fn from(outcome: &out_dir::PruneOutcome) -> Self {
        Self {
            before_bytes: Some(
                outcome
                    .remaining_bytes
                    .saturating_add(outcome.removed_bytes),
            ),
            removed: Removed::known(outcome.removed_directories, outcome.removed_bytes),
            remaining_bytes: Some(outcome.remaining_bytes),
        }
    }
}

/// Inputs of other machines, and abandoned sandboxes.
impl From<&build_server::PruneOutcome> for Pass {
    fn from(outcome: &build_server::PruneOutcome) -> Self {
        let listed_whole = outcome.unlisted == 0;
        Self {
            before_bytes: listed_whole.then_some(outcome.bytes_before),
            removed: Removed::known(
                outcome
                    .removed_inputs
                    .saturating_add(outcome.removed_sandboxes),
                outcome.removed_bytes,
            ),
            remaining_bytes: listed_whole.then_some(outcome.remaining_bytes),
        }
    }
}

/// What a collection did to one class of the data that mbx keeps.
#[derive(Debug, Default, Serialize)]
pub(super) struct Class {
    before_bytes: Option<u64>,
    after_bytes: Option<u64>,
    #[serde(flatten)]
    removed: Removed,
    /// Whether a pass is counted. Only the first one finds what the class held
    /// before the collection.
    #[serde(skip)]
    passed: bool,
}

impl Class {
    /// The first pass over a class.
    pub(super) fn first(pass: impl Into<Pass>) -> Self {
        let mut class = Self::default();
        class.add(pass);
        class
    }

    /// The first pass over the inputs of a build server. A machine that never
    /// was one has none, and no pass.
    pub(super) fn build_server(
        config: &Config,
        outcome: Option<&build_server::PruneOutcome>,
    ) -> Self {
        match outcome {
            Some(outcome) => Self::first(outcome),
            None if build_server::state_dir(&config.cache_dir).is_dir() => {
                Self::first(Pass::failed(None))
            }
            None => Self::first(&build_server::PruneOutcome::default()),
        }
    }

    /// Whether what the class holds after its passes could be measured.
    pub(super) fn has_size(&self) -> bool {
        self.after_bytes.is_some()
    }

    /// A second measurement of what the class holds, when the first one after
    /// its passes did not succeed.
    pub(super) fn holds(&mut self, bytes: Option<u64>) {
        self.after_bytes = bytes;
    }

    /// Count a pass over the class, after those already counted.
    pub(super) fn add(&mut self, pass: impl Into<Pass>) {
        let pass = pass.into();
        if !std::mem::replace(&mut self.passed, true) {
            self.before_bytes = pass.before_bytes;
        }
        self.removed.add(&pass.removed);
        self.after_bytes = pass.remaining_bytes;
    }
}

#[derive(Debug, Default, Serialize)]
pub(super) struct Classes {
    pub(super) action_store: Class,
    pub(super) targets: Class,
    pub(super) incremental: Class,
    pub(super) generated: Class,
    pub(super) build_server: Class,
}

/// The size that the collection held the action store to.
#[derive(Debug, Serialize)]
pub(super) struct StoreBudget {
    /// `--max-size`, or else `gc.max_size`.
    max_bytes: u64,
    applied_bytes: u64,
    /// What `gc.max_total_size` counts beside the store, when that made
    /// `applied_bytes` less than `max_bytes`.
    lowered_by: Option<OtherClasses>,
}

/// The bytes of each class that shares `gc.max_total_size` with the store.
/// One that could not be measured is `None`, and leaves no room for the store.
#[derive(Debug, Serialize)]
struct OtherClasses {
    targets: Option<u64>,
    incremental: Option<u64>,
    generated: Option<u64>,
}

impl StoreBudget {
    /// The budget that follows from what the other classes hold after their
    /// first pass, which is what `classes` has counted so far.
    pub(super) fn new(max_bytes: u64, applied_bytes: u64, classes: &Classes) -> Self {
        Self {
            max_bytes,
            applied_bytes,
            lowered_by: (applied_bytes < max_bytes).then_some(OtherClasses {
                targets: classes.targets.after_bytes,
                incremental: classes.incremental.after_bytes,
                generated: classes.generated.after_bytes,
            }),
        }
    }
}

/// A disk that had less free space than `gc.min_free_size` asks for.
#[derive(Debug, Serialize)]
struct ShortDisk {
    path: String,
    free_bytes: u64,
    min_free_bytes: u64,
    shortfall_bytes: u64,
}

impl From<&LowDisk> for ShortDisk {
    fn from(disk: &LowDisk) -> Self {
        Self {
            path: absolute(&disk.path),
            free_bytes: disk.available,
            min_free_bytes: disk.min_free,
            shortfall_bytes: disk.shortfall(),
        }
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
    /// Why the collection did not use the settings, when it did not.
    #[serde(skip_serializing_if = "Option::is_none")]
    refused: Option<&'a str>,
    store_budget: Option<&'a StoreBudget>,
    short_disks: Vec<ShortDisk>,
    classes: &'a Classes,
    executables_first: &'a Removed,
    free_space: Vec<DiskFreeSpace>,
}

/// One collection, from its start until its line is written.
pub(super) struct Collection {
    trigger: Trigger,
    started: jiff::Timestamp,
    free_before: FreeSpace,
    refused: Option<String>,
    /// `None` until the collection holds the store to a size.
    pub(super) store_budget: Option<StoreBudget>,
    pub(super) short_disks: ShortDisks,
    pub(super) classes: Classes,
    pub(super) executables_first: Removed,
}

impl Collection {
    /// Start to measure a collection that has the collector lock.
    pub(super) fn start(config: &Config, trigger: Trigger) -> Self {
        Self {
            trigger,
            started: jiff::Timestamp::now(),
            free_before: FreeSpace::measure(config, &crate::util::disk_space),
            refused: None,
            store_budget: None,
            short_disks: ShortDisks::default(),
            classes: Classes::default(),
            executables_first: Removed::default(),
        }
    }

    /// Say that the collection does not use its limits, and why.
    pub(super) fn refuse(&mut self, refusal: &Refusal) {
        self.refused = Some(refusal.to_string());
    }

    /// Count the results of whole compiler versions that the collection
    /// removed before it measured the store. `None` for a pass that failed.
    pub(super) fn removed_compilers(&mut self, stale: Option<&store::GcOutcome>) {
        let removed = stale.map_or(Removed::UNKNOWN, |stale| Pass::from(stale).removed);
        self.classes.action_store.removed.add(&removed);
    }

    /// Count the sweep of the store to its budget.
    pub(super) fn swept_store(
        &mut self,
        outcome: &store::GcOutcome,
        detail: &store::CollectionDetail,
    ) {
        let action_store = &mut self.classes.action_store;
        // The compiler versions were gone when the sweep measured the store.
        let before = action_store
            .removed
            .removed_bytes
            .map(|removed| detail.bytes_before.saturating_add(removed));
        action_store.add(Pass::from(outcome).over(before));
        self.executables_first.add(&detail.into());
    }

    /// Count a sweep of the store that failed, and left `remaining` bytes if
    /// that can be told. What went first is in that sweep, thus not known.
    pub(super) fn store_sweep_failed(&mut self, remaining: Option<u64>) {
        self.classes.action_store.add(Pass::failed(remaining));
        self.executables_first = Removed::UNKNOWN;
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
            refused: self.refused.as_deref(),
            store_budget: self.store_budget.as_ref(),
            short_disks: self.short_disks.iter().map(ShortDisk::from).collect(),
            classes: &self.classes,
            executables_first: &self.executables_first,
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
