use super::*;
use mbx_cache_core::{CacheDigest, LocalCas};
use serde_json::{Value, json};
use std::time::Duration;

const MBX_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Each line of the history of `store`, the oldest first.
fn history(store: &Path) -> Vec<Value> {
    std::fs::read_to_string(store.join("gc/v1/sweep-history.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// The bytes of the files on disk that the size of the action store counts.
fn bytes_on_disk(store: &Path) -> u64 {
    fn tree(path: &Path) -> u64 {
        let Ok(entries) = std::fs::read_dir(path) else {
            return 0;
        };
        entries
            .map(|entry| {
                let entry = entry.unwrap();
                match entry.metadata().unwrap() {
                    metadata if metadata.is_dir() => tree(&entry.path()),
                    metadata => metadata.len(),
                }
            })
            .sum()
    }
    tree(&store.join("cas/v1")) + tree(&store.join("action-results/v1"))
}

/// A configuration in `root` whose automatic sweep always is due.
fn swept_config(root: &Path) -> Config {
    let mut config = super::cargo_tests::managed_target_config(root);
    config.gc.auto = true;
    config.gc.interval = Duration::ZERO;
    config
}

fn store_objects(store: &Path, sizes: &[usize]) {
    for (index, size) in sizes.iter().enumerate() {
        let contents = vec![u8::try_from(index).unwrap(); *size];
        LocalCas::new(store)
            .store_bytes(&CacheDigest::blake3(&contents), &contents)
            .unwrap();
    }
}

/// The automatic sweep of a build, or `mbx gc` with no flag.
fn collect(config: &Config, retention: &RetentionSettings, automatic: bool) {
    if automatic {
        run_automatic(config, retention).unwrap();
    } else {
        gc::run(config, None, false, false, None, retention).unwrap();
    }
}

#[test]
fn each_collection_appends_a_line_with_what_it_removed_from_the_store() {
    for automatic in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let mut config = swept_config(directory.path());
        config.gc.max_bytes = 100;
        let store = config.store_dir();
        store_objects(&store, &[90, 60, 30]);
        let before = bytes_on_disk(&store);
        assert_eq!(before, 180);
        let retention = RetentionSettings {
            target_max_bytes: Some(4096),
            incremental_max_bytes: Some(2048),
            min_free: Some(crate::config::MinFree::Bytes(1)),
            ..RetentionSettings::default()
        };

        collect(&config, &retention, automatic);

        let after = bytes_on_disk(&store);
        assert!(after <= 100, "automatic={automatic}: {after} bytes remain");
        let lines = history(&store);
        assert_eq!(lines.len(), 1, "automatic={automatic}: {lines:?}");
        let line = &lines[0];
        assert_eq!(line["v"], 1);
        assert_eq!(line["mbx_version"], MBX_VERSION);
        assert_eq!(line["pid"], std::process::id());
        assert_eq!(
            line["trigger"],
            if automatic { "automatic" } else { "explicit" }
        );
        let [started, finished] = ["started", "finished"].map(|field| {
            let text = line[field].as_str().unwrap();
            assert!(text.ends_with('Z'), "{field} is in UTC: {text}");
            text.parse::<jiff::Timestamp>().unwrap()
        });
        assert!(started <= finished, "{started} {finished}");
        assert_eq!(
            line["settings"],
            json!({
                "gc_max_size": 100,
                "gc_max_total_size": null,
                "gc_min_free_size": 1,
                "target_max_size": 4096,
                "gc_incremental_max_size": 2048,
                "cache_executables": false,
            })
        );
        let action_store = &line["classes"]["action_store"];
        assert_eq!(action_store["before_bytes"], before);
        assert_eq!(action_store["after_bytes"], after);
        assert_eq!(action_store["removed_bytes"], before - after);
        assert!(action_store["removed_count"].as_u64().unwrap() > 0);
        let disks = line["free_space"].as_array().unwrap();
        assert_eq!(disks.len(), 1, "one disk holds the cache and the targets");
        assert_eq!(disks[0]["path"], config.cache_dir.to_str().unwrap());
        for field in ["before_bytes", "after_bytes"] {
            assert!(disks[0][field].as_u64().unwrap() > 0, "{field}: {line}");
        }

        // "The sweep ran and found nothing to do" is an answer too.
        collect(&config, &retention, automatic);
        let lines = history(&store);
        assert_eq!(lines.len(), 2, "automatic={automatic}");
        assert_eq!(&lines[0], line, "the first line stays as it was");
        assert_eq!(
            lines[1]["classes"]["action_store"],
            json!({
                "before_bytes": after,
                "after_bytes": after,
                "removed_count": 0,
                "removed_bytes": 0,
            })
        );
    }
}

#[test]
fn a_dry_run_appends_no_line() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = swept_config(directory.path());
    config.gc.max_bytes = 100;
    let store = config.store_dir();
    store_objects(&store, &[90, 60]);

    gc::run(
        &config,
        Some(0),
        true,
        false,
        None,
        &RetentionSettings::default(),
    )
    .unwrap();

    assert_eq!(bytes_on_disk(&store), 150);
    assert!(!store.join("gc/v1/sweep-history.jsonl").exists());
}
