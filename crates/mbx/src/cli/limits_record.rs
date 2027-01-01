//! The record of the limits that a config file gave the action store.
//!
//! mbx finds the cache directory and the config file through different
//! variables, thus a process can use a store and miss the file that sizes it.
//! The store itself says that there is one, for those processes.

use crate::config::{Config, LimitsSource, RetentionSettings};
use bytesize::ByteSize;
use jdx_err::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};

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

/// The part of the record that makes a store a sized one. The limits are for a
/// person who reads the file.
#[derive(Deserialize)]
struct Sized {
    config_file: PathBuf,
}

/// Why a collection must not use its limits: they are the defaults, and the
/// store has a config file that this process did not find.
///
/// Its text is one line, and tells what to do about it.
pub(super) struct Refusal {
    looked_for: Option<PathBuf>,
    config_file: PathBuf,
    default_bytes: u64,
}

/// `None` when the collection can use its limits: they come from a config
/// file, or no config file sized the store.
pub(super) fn refusal(config: &Config, retention: &RetentionSettings) -> Option<Refusal> {
    let LimitsSource::Defaults { looked_for } = &retention.limits_source else {
        return None;
    };
    // An unreadable record is no record: it must not stop each collection of
    // a store until someone deletes it.
    let config_file = read(&config.store_dir())
        .inspect_err(|error| log::debug!("the limits of the store are not known: {error:#}"))
        .ok()
        .flatten()?;
    Some(Refusal {
        looked_for: looked_for.clone(),
        config_file,
        default_bytes: config.gc.max_bytes,
    })
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let config_file = self.config_file.display();
        match &self.looked_for {
            Some(path) if *path == self.config_file => write!(
                f,
                "{config_file} set the limits of this store and is gone, so nothing was removed for a size or an age. To collect with those limits, restore that file."
            )?,
            looked_for => {
                match looked_for {
                    Some(path) => write!(f, "there is no config file at {}", path.display())?,
                    None => write!(f, "there is no config directory")?,
                }
                write!(
                    f,
                    ", but {config_file} set the limits of this store, so nothing was removed for a size or an age. To collect with those limits, "
                )?;
                // The file is `mbx/config.toml` in the config directory, which
                // Windows does not take from the environment.
                match self.config_file.ancestors().nth(2).and_then(shell_word) {
                    Some(directory) if cfg!(not(windows)) => {
                        write!(f, "run mbx with XDG_CONFIG_HOME={directory}.")?
                    }
                    _ => write!(f, "run mbx where it finds that file.")?,
                }
            }
        }
        // `mbx gc` takes a size without the space that `ByteSize` prints.
        let default = ByteSize::b(self.default_bytes).display().iec().to_string();
        write!(
            f,
            " To collect with the default limits instead, run `mbx gc --max-size {}` in the environment without the config file",
            default.replace(' ', "")
        )
    }
}

/// `path` from the record as one word of a POSIX shell. `None` when the record
/// has U+FFFD in place of a part that is not valid text, thus not the path.
fn shell_word(path: &Path) -> Option<String> {
    let path = path
        .to_str()
        .filter(|path| !path.contains(char::REPLACEMENT_CHARACTER))?;
    Some(format!("'{}'", path.replace('\'', r"'\''")))
}

/// The config file that the record names, or `None` without a record.
fn read(store: &Path) -> Result<Option<PathBuf>> {
    let path = store.join(RECORD);
    let record = match std::fs::read(&path) {
        Ok(record) => record,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).wrap_err_with(|| path.display().to_string()),
    };
    let record: Sized =
        serde_json::from_slice(&record).wrap_err_with(|| path.display().to_string())?;
    Ok(Some(record.config_file).filter(|path| !path.as_os_str().is_empty()))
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

/// Bring the record up to date after a collection to a size that a person
/// stated. The caller holds the collector lock.
///
/// Without a config file, that size is the decision to collect this store
/// without the limits of the recorded one, thus the record goes.
pub(super) fn settle_after_stated_size(config: &Config, retention: &RetentionSettings) {
    if !matches!(retention.limits_source, LimitsSource::Defaults { .. }) {
        return settle(config, retention);
    }
    let record = config.store_dir().join(RECORD);
    match std::fs::remove_file(&record) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => log::warn!(
            "later collections without a config file will remove nothing, because {} is still there: {error}. Delete that file to collect with the default limits",
            record.display()
        ),
        _ => {}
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
