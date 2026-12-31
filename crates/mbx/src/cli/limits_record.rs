//! The record of the limits that a config file gave the action store.
//!
//! mbx finds the cache directory and the config file through different
//! variables, thus a process can use a store and miss the file that sizes it.
//! The store itself says that there is one, for those processes.

use crate::config::{Config, LimitsSource, RetentionSettings};
use jdx_err::Result;
use serde::Serialize;
use std::path::Path;

/// Where the record is in the action store.
const RECORD: &str = "gc/v1/limits.json";

/// The config file of a collection, and the limits in bytes that the
/// collection resolved, with `None` for a limit that is off.
#[derive(Serialize)]
struct Record<'a> {
    /// A path does not have to be valid text, and JSON does.
    config_file: std::borrow::Cow<'a, str>,
    gc_max_size: u64,
    gc_max_total_size: Option<u64>,
    target_max_size: Option<u64>,
}

/// Bring the record up to date after a collection. The caller holds the
/// collector lock.
///
/// A collection never fails because of the record: the disk that made it
/// necessary can be too full for one.
pub(super) fn settle(config: &Config, retention: &RetentionSettings) {
    let LimitsSource::File(path) = &retention.limits_source else {
        return;
    };
    if let Err(error) = write(config, retention, path) {
        log::debug!("the limits of the store are not in {RECORD}: {error:#}");
    }
}

fn write(config: &Config, retention: &RetentionSettings, config_file: &Path) -> Result<()> {
    let record = serde_json::to_vec(&Record {
        config_file: config_file.to_string_lossy(),
        gc_max_size: config.gc.max_bytes,
        gc_max_total_size: retention.max_total_bytes,
        target_max_size: retention.target_max_bytes,
    })?;
    crate::util::write_atomic_shared(&config.store_dir().join(RECORD), &record)
}
