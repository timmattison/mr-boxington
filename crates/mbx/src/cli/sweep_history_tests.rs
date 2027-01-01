use super::gc_tests::{always_short, build_server_input, low_disk_view};
use super::sweep_history::{Class, Collection, Trigger};
use super::*;
use crate::build_server::inputs as build_server;
use crate::pass_failure::Failing;
use mbx_cache_core::{CacheDigest, LocalCas};
use serde_json::{Value, json};
use std::time::Duration;

const MBX_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Each line of the history of `store`, the oldest first.
pub(super) fn history(store: &Path) -> Vec<Value> {
    std::fs::read_to_string(store.join("gc/v1/sweep-history.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// The bytes of the files on disk that the size of the action store counts.
pub(super) fn bytes_on_disk(store: &Path) -> u64 {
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
pub(super) fn swept_config(root: &Path) -> Config {
    let mut config = super::cargo_tests::managed_target_config(root);
    config.gc.auto = true;
    config.gc.interval = Duration::ZERO;
    config
}

/// Store an object of each size, the first one used the longest ago. Returns
/// the path of each object, in the order of `sizes`.
pub(super) fn store_objects(store: &Path, sizes: &[usize]) -> Vec<PathBuf> {
    let cas = LocalCas::new(store);
    let objects = (0_u8..).zip(sizes).map(|(index, size)| {
        let contents = vec![index; *size];
        let digest = CacheDigest::blake3(&contents);
        cas.store_bytes(&digest, &contents).unwrap();
        let used = filetime::FileTime::from_unix_time(i64::from(index) + 1, 0);
        let object = cas.path_for(&digest).unwrap();
        crate::filetime_compat::set_file_times(&object, used, used).unwrap();
        object
    });
    objects.collect()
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

/// [`collect`], for a collection that reports the failure of a part of it.
fn collect_with_failures(config: &Config, retention: &RetentionSettings, automatic: bool) {
    if automatic {
        run_automatic(config, retention).unwrap();
    } else {
        assert!(gc::run(config, None, false, false, None, retention).is_err());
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

/// What each class but the action store holds, by its own measurement.
pub(super) fn other_classes(config: &Config) -> [(&'static str, u64); 4] {
    let state = build_server::state_dir(&config.cache_dir);
    [
        (
            "targets",
            crate::target::stats(&config.target.root).unwrap().bytes,
        ),
        (
            "incremental",
            crate::incremental::stats(&config.cache_dir.join("incremental"))
                .unwrap()
                .bytes,
        ),
        (
            "generated",
            crate::out_dir::stats(&config.cache_dir.join(crate::out_dir::ROOT))
                .unwrap()
                .remaining_bytes,
        ),
        (
            "build_server",
            build_server::stats(&state).unwrap().remaining_bytes,
        ),
    ]
}

/// Learned incremental state of `bytes` bytes and its bookkeeping, for a
/// checkout in `root`.
fn incremental_session(config: &Config, root: &Path, bytes: usize) {
    incremental_unit(config, root, "unit", bytes, 1);
}

/// The learned incremental state of the unit `name`, last used at the Unix time
/// `used`. All units are of one checkout in `root`.
pub(super) fn incremental_unit(
    config: &Config,
    root: &Path,
    name: &str,
    bytes: usize,
    used: i64,
) -> PathBuf {
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let checkout =
        crate::incremental::touch(&config.cache_dir.join("incremental"), &workspace).unwrap();
    let unit = checkout.directory.join("blake3").join(name);
    let session = unit.join("widget-0abc/s-1-a-finished");
    std::fs::create_dir_all(&session).unwrap();
    std::fs::write(session.join("dep-graph.bin"), vec![0; bytes]).unwrap();
    crate::filetime_compat::set_file_mtime(&session, filetime::FileTime::from_unix_time(used, 0))
        .unwrap();
    unit
}

/// Something that [`retention_under_other_classes`] removes in each class but
/// the action store.
pub(super) fn fill_other_classes(config: &Config, root: &Path) {
    for (name, updated) in [("older", 1), ("newer", 2)] {
        low_disk_view(config, root, name, updated, &[("artifact", 64)], false);
    }
    incremental_session(config, root, 200);
    for name in ["1".repeat(64), "2".repeat(64)] {
        let tree = config.cache_dir.join(crate::out_dir::ROOT).join(name);
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("generated.rs"), [0; 4]).unwrap();
    }
    for (name, hours) in [("aa-oldest", 3), ("bb-older", 2), ("cc-newest", 1)] {
        build_server_input(config, name, 100, Duration::from_secs(hours * 60 * 60));
    }
    // A server that died left it. The size of the class leaves it out.
    let sandbox =
        build_server::work_dir(&build_server::state_dir(&config.cache_dir)).join("abandoned");
    std::fs::create_dir_all(&sandbox).unwrap();
    std::fs::write(sandbox.join("source.rs"), [0; 50]).unwrap();
    crate::filetime_compat::set_file_mtime(&sandbox, filetime::FileTime::from_unix_time(1, 0))
        .unwrap();
}

fn retention_under_other_classes() -> RetentionSettings {
    RetentionSettings {
        target_max_bytes: Some(64),
        // A tenth of it is for the generated trees.
        incremental_max_bytes: Some(40),
        build_server_max_bytes: Some(150),
        min_free: None,
        ..always_short()
    }
}

#[test]
fn a_line_gives_what_each_other_class_lost() {
    for automatic in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let config = swept_config(directory.path());
        fill_other_classes(&config, directory.path());
        let retention = retention_under_other_classes();
        let before = other_classes(&config);

        collect(&config, &retention, automatic);

        let after = other_classes(&config);
        let line = &history(&config.store_dir())[0];
        for (((class, before), (_, after)), (count, uncounted)) in before
            .into_iter()
            .zip(after)
            .zip([(1, 0), (1, 0), (1, 0), (3, 50)])
        {
            assert!(before > after, "{class} lost something");
            assert_eq!(
                line["classes"][class],
                json!({
                    "before_bytes": before,
                    "after_bytes": after,
                    "removed_count": count,
                    "removed_bytes": before - after + uncounted,
                }),
                "{class}, automatic={automatic}"
            );
        }
    }
}

/// Make `class` impossible to list, thus also to measure and to collect.
pub(super) fn break_class(config: &Config, class: &str) {
    let broken = match class {
        "targets" => config.target.root.join("v1"),
        "incremental" => config.cache_dir.join("incremental"),
        "generated" => config.cache_dir.join(crate::out_dir::ROOT),
        "build_server" => build_server::inputs_dir(&build_server::state_dir(&config.cache_dir)),
        "action_store" => config.store_dir().join("cas/v1"),
        _ => unreachable!("{class}"),
    };
    // A file where a directory is required fails listing on every platform,
    // including when the tests run with root privileges.
    std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
    std::fs::write(&broken, b"not a directory").unwrap();
}

#[test]
fn a_class_that_cannot_be_measured_has_no_size() {
    for automatic in [false, true] {
        for class in [
            "targets",
            "incremental",
            "generated",
            "build_server",
            "action_store",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let config = swept_config(directory.path());
            break_class(&config, class);
            let retention = RetentionSettings::default();

            if automatic {
                run_automatic(&config, &retention).unwrap();
            } else {
                let result = gc::run(&config, None, false, false, None, &retention);
                assert_eq!(
                    result.is_err(),
                    ["targets", "action_store"].contains(&class),
                    "{class}: {result:?}"
                );
            }

            let line = &history(&config.store_dir())[0];
            for name in [
                "targets",
                "incremental",
                "generated",
                "build_server",
                "action_store",
            ] {
                // A pass over a class that cannot be listed fails, and what
                // it removed before that is not known.
                let value = if name == class { json!(null) } else { json!(0) };
                assert_eq!(
                    line["classes"][name],
                    json!({
                        "before_bytes": value,
                        "after_bytes": value,
                        "removed_count": value,
                        "removed_bytes": value,
                    }),
                    "{name} with broken {class}, automatic={automatic}"
                );
            }
        }
    }
}

/// A build server can hold inputs that the collection cannot list beside
/// those that it removed. Their size is not known, thus neither is that of the
/// class.
#[test]
fn a_part_of_the_build_server_is_not_given_as_the_whole() {
    let pass = |unlisted| build_server::PruneOutcome {
        removed_inputs: 1,
        removed_bytes: 100,
        bytes_before: 400,
        remaining_bytes: 300,
        unlisted,
        ..Default::default()
    };
    let removed_once = |before: Value, after: Value| {
        json!({
            "before_bytes": before,
            "after_bytes": after,
            "removed_count": 1,
            "removed_bytes": 100,
        })
    };

    let [whole, part] =
        [0, 1].map(|unlisted| serde_json::to_value(Class::first(&pass(unlisted))).unwrap());

    assert_eq!(whole, removed_once(json!(400), json!(300)));
    assert_eq!(part, removed_once(json!(null), json!(null)));
}

#[test]
fn a_line_gives_the_lowered_budget_of_the_store_and_what_lowered_it() {
    for automatic in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let mut config = swept_config(directory.path());
        config.gc.max_bytes = 160;
        let store = config.store_dir();
        store_objects(&store, &[64]);
        for (name, updated) in [("older", 1), ("newer", 2)] {
            low_disk_view(
                &config,
                directory.path(),
                name,
                updated,
                &[("artifact", 64)],
                false,
            );
        }
        let budget_under = |total: Option<u64>| {
            let retention = RetentionSettings {
                max_total_bytes: total,
                min_free: None,
                ..always_short()
            };
            collect(&config, &retention, automatic);
            let line = history(&store).pop().unwrap();
            assert_eq!(line["settings"]["gc_max_total_size"], json!(total));
            line["store_budget"].clone()
        };

        assert_eq!(
            budget_under(None),
            json!({ "max_bytes": 160, "applied_bytes": 160, "lowered_by": null }),
            "automatic={automatic}"
        );
        // The store holds 64 bytes, thus one of the two targets goes, and the
        // other leaves 96 bytes for the store.
        assert_eq!(
            budget_under(Some(160)),
            json!({
                "max_bytes": 160,
                "applied_bytes": 96,
                "lowered_by": { "targets": 64, "incremental": 0, "generated": 0 },
            }),
            "automatic={automatic}"
        );
        assert_eq!(
            budget_under(Some(4096)),
            json!({ "max_bytes": 160, "applied_bytes": 160, "lowered_by": null }),
            "automatic={automatic}: the other classes leave room for all of it"
        );
    }
}

/// The store gets no room beside a class of unknown size, and the line tells
/// which class that is.
#[test]
fn a_line_names_the_class_that_left_the_store_no_budget() {
    for automatic in [false, true] {
        for class in ["targets", "incremental", "generated"] {
            let directory = tempfile::tempdir().unwrap();
            let mut config = swept_config(directory.path());
            config.gc.max_bytes = 160;
            let store = config.store_dir();
            store_objects(&store, &[64]);
            break_class(&config, class);
            let retention = RetentionSettings {
                max_total_bytes: Some(160),
                min_free: None,
                ..always_short()
            };

            if automatic {
                run_automatic(&config, &retention).unwrap();
            } else {
                let _ = gc::run(&config, None, false, false, None, &retention);
            }

            let line = &history(&store)[0];
            let mut others = json!({ "targets": 0, "incremental": 0, "generated": 0 });
            others[class] = json!(null);
            assert_eq!(
                line["store_budget"],
                json!({ "max_bytes": 160, "applied_bytes": 0, "lowered_by": others }),
                "{class}, automatic={automatic}"
            );
            assert_eq!(line["classes"]["action_store"]["removed_bytes"], 64);
        }
    }
}

/// A collection can fail and leave a class that still can be measured. Its size
/// then counts as that of any other class does.
#[test]
fn a_failed_collection_does_not_hide_the_size_that_lowered_the_budget() {
    for automatic in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let mut config = swept_config(directory.path());
        config.gc.max_bytes = 4096;
        incremental_session(&config, directory.path(), 200);
        let retention = RetentionSettings {
            max_total_bytes: Some(4096),
            min_free: None,
            ..always_short()
        };
        let _failing = Failing::collections_of("incremental");

        collect(&config, &retention, automatic);

        let [_, (_, held), ..] = other_classes(&config);
        assert!(held >= 200, "the state is still there: {held}");
        let line = &history(&config.store_dir())[0];
        assert_eq!(
            line["store_budget"],
            json!({
                "max_bytes": 4096,
                "applied_bytes": 4096 - held,
                "lowered_by": { "targets": 0, "incremental": held, "generated": 0 },
            }),
            "automatic={automatic}"
        );
        assert_eq!(line["classes"]["incremental"]["after_bytes"], held);
    }
}

/// `null` is for a class that mbx could not measure, not for one that no
/// budget made it measure.
#[test]
fn targets_that_were_not_collected_are_measured_without_a_combined_budget() {
    for automatic in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let config = swept_config(directory.path());
        low_disk_view(
            &config,
            directory.path(),
            "checkout",
            1,
            &[("artifact", 64)],
            false,
        );
        let _failing = Failing::collections_of("targets");
        let retention = RetentionSettings {
            min_free: None,
            ..always_short()
        };

        collect_with_failures(&config, &retention, automatic);

        let line = &history(&config.store_dir())[0];
        assert_eq!(line["settings"]["gc_max_total_size"], json!(null));
        assert_eq!(
            line["classes"]["targets"]["after_bytes"], 64,
            "automatic={automatic}"
        );
    }
}

#[test]
fn a_line_names_a_disk_that_was_short_of_space() {
    for automatic in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let mut config = swept_config(directory.path());
        config.gc.max_bytes = 100;
        let store = config.store_dir();
        store_objects(&store, &[90, 60, 30]);
        let short = always_short();
        let Some(crate::config::MinFree::Bytes(min_free)) = short.min_free else {
            unreachable!("the fixture asks for a number of bytes")
        };
        let roomy = RetentionSettings {
            min_free: Some(crate::config::MinFree::Bytes(0)),
            ..always_short()
        };

        collect(&config, &short, automatic);
        collect(&config, &roomy, automatic);

        let lines = history(&store);
        let disks = lines[0]["short_disks"].as_array().unwrap();
        assert_eq!(disks.len(), 1, "one disk holds the cache and the targets");
        let free = disks[0]["free_bytes"].as_u64().unwrap();
        assert!(free > 0);
        assert_eq!(
            disks[0],
            json!({
                "path": config.cache_dir.to_str().unwrap(),
                "free_bytes": free,
                "min_free_bytes": min_free,
                "shortfall_bytes": min_free - free,
            }),
            "automatic={automatic}"
        );
        // The budget took a part of the store, and the short disk the rest.
        assert_eq!(
            lines[0]["classes"]["action_store"],
            json!({
                "before_bytes": 180,
                "after_bytes": 0,
                "removed_count": 3,
                "removed_bytes": 180,
            }),
            "automatic={automatic}"
        );
        assert_eq!(lines[1]["short_disks"], json!([]), "automatic={automatic}");
    }
}

/// One disk counts once, under the path and with the shortfall that the
/// collection found first.
#[cfg(target_os = "linux")]
#[test]
fn a_short_disk_is_remembered_once_as_it_was_first_found() {
    let directory = tempfile::tempdir().unwrap();
    let disk = |path: &Path, available| LowDisk {
        path: path.to_owned(),
        available,
        min_free: 10,
    };
    // procfs is a filesystem of its own.
    let found = [
        disk(directory.path(), 1),
        disk(&directory.path().join("not/created/yet"), 2),
        disk(Path::new("/proc"), 3),
        disk(directory.path(), 4),
    ];
    let mut disks = ShortDisks::default();

    for disk in &found {
        disks.note(disk);
    }

    assert_eq!(disks.iter().collect::<Vec<_>>(), [&found[0], &found[2]]);
}

/// Store a compilation of rustc with one output of `size` bytes, and return the
/// number and the bytes of the objects that it takes.
fn store_compilation(store: &Path, arguments: &[&str], size: usize) -> (u64, u64) {
    use mbx_cache_core::{CacheDirectory, CacheFileNode, LocalActionCache, RemoteActionResult};
    let mut objects = (0, 0);
    let mut put = |contents: &[u8]| {
        let digest = CacheDigest::blake3(contents);
        LocalCas::new(store).store_bytes(&digest, contents).unwrap();
        objects = (objects.0 + 1, objects.1 + contents.len() as u64);
        digest
    };
    let output = put(&vec![7; size]);
    let tree = CacheDirectory {
        directories: Vec::new(),
        files: vec![CacheFileNode {
            digest: output,
            executable: true,
            mode: 0o755,
            name: "output".into(),
        }],
        symlinks: Vec::new(),
        version: 1,
    };
    let output_root = put(&serde_json::to_vec(&tree).unwrap());
    let descriptor = json!({
        "kind": "rustc",
        "arguments": arguments,
        "compiler": { "rustc_version": "rustc 1.97.1 (abc123def 2026-09-01)" },
    });
    let action = put(&serde_json::to_vec(&descriptor).unwrap());
    LocalActionCache::new(store)
        .store(&RemoteActionResult {
            version: 1,
            action,
            metadata: None,
            output_root: Some(output_root),
        })
        .unwrap();
    objects
}

const PROGRAM: [&str; 5] = [
    "--crate-name",
    "program",
    "--crate-type",
    "bin",
    "--emit=dep-info,link",
];
const LIBRARY: [&str; 5] = [
    "--crate-name",
    "library",
    "--crate-type",
    "lib",
    "--emit=dep-info,metadata,link",
];

/// The results of a compiler version go before the store is measured for its
/// budget, and they were in it before the collection all the same.
#[test]
fn a_line_counts_the_results_of_a_removed_compiler_version() {
    let directory = tempfile::tempdir().unwrap();
    let config = swept_config(directory.path());
    let store = config.store_dir();
    let (objects, _) = store_compilation(&store, &LIBRARY, 5000);
    let compiled = bytes_on_disk(&store);
    store_objects(&store, &[90]);

    gc::run(
        &config,
        None,
        false,
        false,
        Some("1.97.1"),
        &RetentionSettings::default(),
    )
    .unwrap();

    assert_eq!(bytes_on_disk(&store), 90);
    assert_eq!(
        history(&store)[0]["classes"]["action_store"],
        json!({
            "before_bytes": compiled + 90,
            "after_bytes": 90,
            "removed_count": objects + 1,
            "removed_bytes": compiled,
        })
    );
}

#[test]
fn a_line_gives_the_executables_that_went_first() {
    for automatic in [false, true] {
        for first in [false, true] {
            for short in [false, true] {
                let directory = tempfile::tempdir().unwrap();
                let mut config = swept_config(directory.path());
                let store = config.store_dir();
                let (objects, bytes) = store_compilation(&store, &PROGRAM, 4096);
                store_compilation(&store, &LIBRARY, 5000);
                // Either the budget or the short disk takes all of the store.
                config.gc.max_bytes = if short { u64::MAX } else { 0 };
                let retention = RetentionSettings {
                    cache_executables: !first,
                    evict_executables_first: first,
                    min_free: always_short().min_free.filter(|_| short),
                    ..always_short()
                };

                collect(&config, &retention, automatic);

                assert_eq!(bytes_on_disk(&store), 0);
                let line = &history(&store)[0];
                assert_eq!(line["settings"]["cache_executables"], !first);
                let (count, bytes) = if first { (objects, bytes) } else { (0, 0) };
                assert_eq!(
                    line["executables_first"],
                    json!({ "removed_count": count, "removed_bytes": bytes }),
                    "automatic={automatic} first={first} short={short}"
                );
            }
        }
    }
}

const LIMIT: u64 = 8 * 1024 * 1024;

#[test]
fn a_full_history_makes_room_for_the_next_line() {
    for automatic in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let config = swept_config(directory.path());
        let store = config.store_dir();
        let [current, previous] = ["sweep-history.jsonl", "sweep-history.jsonl.1"]
            .map(|name| store.join("gc/v1").join(name));
        std::fs::create_dir_all(current.parent().unwrap()).unwrap();
        std::fs::File::create(&current)
            .unwrap()
            .set_len(LIMIT + 1)
            .unwrap();
        std::fs::write(&previous, "an older generation\n").unwrap();

        collect(&config, &RetentionSettings::default(), automatic);

        let [current, previous] = [&current, &previous].map(|path| path.metadata().unwrap().len());
        assert_eq!(previous, LIMIT + 1, "it replaces the older generation");
        assert_eq!(history(&store).len(), 1, "automatic={automatic}");
        assert!(current + previous < 2 * LIMIT, "{current} and {previous}");
    }
}

/// The disk that makes a collection necessary can also be too full for the
/// line about it.
#[test]
fn a_history_that_cannot_be_opened_changes_nothing_else() {
    for automatic in [false, true] {
        let left = [false, true].map(|broken| {
            let directory = tempfile::tempdir().unwrap();
            let mut config = swept_config(directory.path());
            config.gc.max_bytes = 100;
            let store = config.store_dir();
            store_objects(&store, &[90, 60, 30]);
            let path = store.join("gc/v1/sweep-history.jsonl");
            if broken {
                // A directory in its place fails the open on every platform.
                std::fs::create_dir_all(&path).unwrap();
            }

            // Each of the two fails this test when its collection fails.
            collect(&config, &RetentionSettings::default(), automatic);

            assert_eq!(path.is_file(), !broken);
            bytes_on_disk(&store)
        });
        assert!(left[0] <= 100, "automatic={automatic}: {left:?}");
        assert_eq!(left[0], left[1], "automatic={automatic}");
    }
}

/// What a line says of a class after a pass over it failed. The pass can have
/// removed things before that, thus its removals are not known.
fn failed_class(before: Value, after: Value) -> Value {
    json!({
        "before_bytes": before,
        "after_bytes": after,
        "removed_count": null,
        "removed_bytes": null,
    })
}

// Only Linux refuses to unlink a directory with `EISDIR`.
#[cfg(target_os = "linux")]
#[test]
fn a_store_pass_that_fails_after_an_eviction_has_unknown_removals() {
    for automatic in [false, true] {
        for short in [false, true] {
            let case = format!("automatic={automatic} short={short}");
            let directory = tempfile::tempdir().unwrap();
            let mut config = swept_config(directory.path());
            config.gc.max_bytes = 100;
            let store = config.store_dir();
            store_objects(&store, &[90, 60, 30]);
            // The sweep removes old event streams after its evictions, and
            // cannot remove this one.
            std::fs::create_dir_all(store.join("sessions/v1/stuck.jsonl")).unwrap();
            let retention = RetentionSettings {
                events_max_sessions: Some(0),
                min_free: always_short().min_free.filter(|_| short),
                ..always_short()
            };

            collect_with_failures(&config, &retention, automatic);

            let left = bytes_on_disk(&store);
            assert!(left < 180, "{case}: nothing was evicted");
            let line = &history(&store)[0];
            assert_eq!(
                line["classes"]["action_store"],
                failed_class(json!(null), json!(left)),
                "{case}"
            );
            assert_eq!(
                line["executables_first"],
                json!({ "removed_count": null, "removed_bytes": null }),
                "{case}"
            );
        }
    }
}

#[test]
fn a_failed_pass_over_compiler_versions_leaves_the_removals_unknown() {
    for automatic in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let mut config = swept_config(directory.path());
        config.gc.max_bytes = u64::MAX;
        let store = config.store_dir();
        store_objects(&store, &[90]);
        // Only the pass over compiler versions reads the export groups while
        // the store is below its budget.
        std::fs::create_dir_all(store.join("build-receipts/v1")).unwrap();
        std::fs::write(store.join("build-receipts/v1/groups"), b"not a directory").unwrap();
        let retention = RetentionSettings {
            rustc_max_age: Some(Duration::from_secs(86_400)),
            min_free: None,
            ..always_short()
        };

        collect(&config, &retention, automatic);

        let line = &history(&store)[0];
        assert_eq!(
            line["classes"]["action_store"],
            failed_class(json!(null), json!(90)),
            "automatic={automatic}"
        );
    }
}

#[test]
fn a_failed_pass_over_another_class_has_unknown_removals() {
    for automatic in [false, true] {
        for failing in ["targets", "incremental", "generated"] {
            let directory = tempfile::tempdir().unwrap();
            let config = swept_config(directory.path());
            fill_other_classes(&config, directory.path());
            let retention = retention_under_other_classes();
            let before = other_classes(&config);
            let _failing = Failing::collections_of(failing);

            if failing == "targets" {
                collect_with_failures(&config, &retention, automatic);
            } else {
                collect(&config, &retention, automatic);
            }

            let after = other_classes(&config);
            let line = &history(&config.store_dir())[0];
            for (((class, before), (_, after)), (count, uncounted)) in before
                .into_iter()
                .zip(after)
                .zip([(1, 0), (1, 0), (1, 0), (3, 50)])
            {
                assert!(before > after, "{class} lost something");
                let expected = if class == failing {
                    failed_class(json!(null), json!(after))
                } else {
                    json!({
                        "before_bytes": before,
                        "after_bytes": after,
                        "removed_count": count,
                        "removed_bytes": before - after + uncounted,
                    })
                };
                assert_eq!(
                    line["classes"][class], expected,
                    "{class} with failing {failing}, automatic={automatic}"
                );
            }
        }
    }
}

#[test]
fn a_failed_low_disk_round_measures_its_class_again() {
    for failing in ["targets", "incremental", "generated", "build_server"] {
        let directory = tempfile::tempdir().unwrap();
        let config = swept_config(directory.path());
        let _failing = if failing == "build_server" {
            // A directory of inputs that cannot be listed fails the round
            // without the hook.
            break_class(&config, failing);
            std::fs::create_dir_all(build_server::work_dir(&build_server::state_dir(
                &config.cache_dir,
            )))
            .unwrap();
            None
        } else {
            fill_other_classes(&config, directory.path());
            Some(Failing::collections_of(failing))
        };
        let earlier = crate::incremental::PruneOutcome {
            removed_units: 1,
            removed_bytes: 100,
            remaining_bytes: 500,
            ..Default::default()
        };
        let mut history = Collection::start(&config, Trigger::Automatic);
        history.classes.targets = Class::first(&earlier);
        history.classes.incremental = Class::first(&earlier);
        history.classes.generated = Class::first(&earlier);
        history.classes.build_server = Class::first(&earlier);

        gc::collect_low_disk(&config, &always_short()).add_to(&mut history);

        let held = held_by(&config, failing);
        assert_eq!(
            serde_json::to_value(&history.classes).unwrap()[failing],
            failed_class(json!(600), json!(held)),
            "{failing}"
        );
    }
}

/// What `class` holds now, or `None` for a build server that cannot be listed.
fn held_by(config: &Config, class: &str) -> Option<u64> {
    if class == "build_server" {
        return build_server::stats(&build_server::state_dir(&config.cache_dir))
            .map(|stats| stats.remaining_bytes);
    }
    other_classes(config)
        .into_iter()
        .find_map(|(name, bytes)| (name == class).then_some(bytes))
}
