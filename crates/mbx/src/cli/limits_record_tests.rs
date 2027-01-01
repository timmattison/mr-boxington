use super::gc_tests::{
    TestCollector, always_short, build_server_input, has_outputs, low_disk_view, stale_sweep_store,
    swept,
};
use super::sweep_history_tests::{
    break_class, bytes_on_disk, fill_other_classes, history, incremental_unit, other_classes,
    store_objects, swept_config,
};
use super::*;
use crate::config::{LimitsSource, MinFree};
use crate::store;
use crate::test_disk::TestDisk;
use serde_json::Value;
use std::time::Duration;

const CONFIG_FILE: &str = "/home/me/.config/mbx/config.toml";

/// The settings of a collection that read [`CONFIG_FILE`].
fn configured() -> RetentionSettings {
    RetentionSettings {
        limits_source: LimitsSource::File(CONFIG_FILE.into()),
        ..RetentionSettings::default()
    }
}

/// The settings of a collection that found no config file, with defaults that
/// keep nothing.
fn unconfigured() -> RetentionSettings {
    RetentionSettings {
        target_max_bytes: Some(0),
        target_max_age: Some(Duration::ZERO),
        incremental_max_bytes: Some(0),
        incremental_max_age: Some(Duration::ZERO),
        build_server_max_bytes: Some(0),
        target_max_executable_builds: Some(0),
        events_max_age: Some(Duration::ZERO),
        events_max_sessions: Some(0),
        limits_source: LimitsSource::Defaults {
            looked_for: Some("/tmp/test/mbx/config.toml".into()),
        },
        ..RetentionSettings::default()
    }
}

/// What each class holds.
fn held(config: &Config) -> Vec<(&'static str, u64)> {
    let mut held = other_classes(config).to_vec();
    held.push(("action_store", bytes_on_disk(&config.store_dir())));
    held
}

#[test]
fn a_sweep_that_missed_the_config_file_collects_no_class_of_a_sized_store() {
    for sized in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let mut config = swept_config(directory.path());
        config.gc.max_bytes = 0;
        let store = config.store_dir();
        store_objects(&store, &[90, 60]);
        fill_other_classes(&config, directory.path());
        if sized {
            limits_record::settle(&config, &configured());
        }
        let before = held(&config);

        run_automatic(&config, &unconfigured()).unwrap();

        let after = held(&config);
        let line = &history(&store)[0];
        if sized {
            assert_eq!(after, before);
            assert!(line["refused"].is_string(), "{line}");
            for (class, _) in before {
                assert_eq!(line["classes"][class]["removed_count"], 0, "{class}");
                assert_eq!(line["classes"][class]["removed_bytes"], 0, "{class}");
                assert_eq!(
                    line["classes"][class]["after_bytes"],
                    Value::Null,
                    "{class}"
                );
            }
        } else {
            for ((class, before), (_, after)) in before.into_iter().zip(after) {
                assert!(after < before, "{class} is collected as before: {after}");
            }
            assert_eq!(line.get("refused"), None);
        }
    }
}

/// The command stops before the first collector, also on a short disk, and a
/// stated size makes it go through all of them.
#[test]
fn an_explicit_collection_that_missed_the_config_file_reaches_no_collector() {
    let directory = tempfile::tempdir().unwrap();
    let config = sized_store(directory.path());
    store_objects(&config.store_dir(), &[90, 60]);
    fill_other_classes(&config, directory.path());
    let before = held(&config);
    let short = RetentionSettings {
        min_free: always_short().min_free,
        ..unconfigured()
    };

    for dry_run in [false, true] {
        let error = gc::run(&config, None, dry_run, false, None, &short).unwrap_err();
        assert!(error.to_string().contains("`mbx gc --max-size "), "{error}");
        assert_eq!(held(&config), before, "dry_run={dry_run}");
    }

    gc::run(&config, Some(0), false, false, None, &unconfigured()).unwrap();

    for ((class, before), (_, after)) in before.into_iter().zip(held(&config)) {
        assert!(after < before, "{class} still holds {after}");
    }
    assert_eq!(refusal_text(&config, None), None, "the record is gone");
}

/// The other classes were collected to the limits of the file before the sweep
/// of the store failed.
#[test]
fn a_collection_whose_store_sweep_fails_records_its_limits() {
    let directory = tempfile::tempdir().unwrap();
    let config = swept_config(directory.path());
    break_class(&config, "action_store");

    gc::run(&config, None, false, false, None, &configured()).unwrap_err();

    let refusal = refusal_text(&config, None).expect("the store has a record");
    assert!(refusal.contains(CONFIG_FILE), "{refusal}");
}

const HOUR: Duration = Duration::from_secs(60 * 60);

/// A configuration with the usual interval, for a store that a config file
/// sized.
fn sized_store(root: &Path) -> Config {
    let mut config = swept_config(root);
    config.gc.interval = HOUR;
    limits_record::settle(&config, &configured());
    config
}

/// Whether each collection in the history of `config` was refused.
fn refused(config: &Config) -> Vec<bool> {
    history(&config.store_dir())
        .iter()
        .map(|line| line.get("refused").is_some())
        .collect()
}

#[test]
fn a_refused_sweep_delays_only_the_sweeps_that_would_be_refused() {
    let directory = tempfile::tempdir().unwrap();
    let config = sized_store(directory.path());
    let store = config.store_dir();

    run_automatic(&config, &unconfigured()).unwrap();
    run_automatic(&config, &unconfigured()).unwrap();

    assert_eq!(refused(&config), [true], "the second one waits an hour");
    assert!(store::sweep_is_due(&store, HOUR));
    assert_eq!(
        FreeSpace::recorded(&store, &config.target.root),
        None,
        "growth is measured from the last sweep that collected"
    );

    run_automatic(&config, &configured()).unwrap();
    assert_eq!(refused(&config), [true, false]);
    assert!(!store::sweep_is_due(&store, HOUR));
}

/// Growth asks for a collection to the limits, and a refused sweep does none.
/// The growth would also stay, because that sweep does not measure it again.
#[test]
fn a_short_disk_brings_a_refused_sweep_forward_and_growth_does_not() {
    let directory = tempfile::tempdir().unwrap();
    let config = sized_store(directory.path());
    swept(&config.store_dir(), LOW_DISK_INTERVAL * 2, u64::MAX / 2);
    let grown = |retention| RetentionSettings {
        max_growth_bytes: Some(1),
        ..retention
    };

    run_automatic(&config, &grown(unconfigured())).unwrap();
    assert_eq!(refused(&config), [false; 0]);

    let short = RetentionSettings {
        min_free: always_short().min_free,
        ..unconfigured()
    };
    run_automatic(&config, &short).unwrap();
    assert_eq!(refused(&config), [true]);

    run_automatic(&config, &grown(configured())).unwrap();
    assert_eq!(refused(&config), [true, false]);
}

/// How many collectors a process with `retention` starts after a compilation,
/// and after a build. The session of the compilation has the triggers of
/// `retention`, and finds 10 free bytes on the disk.
fn collectors_started(config: &Config, retention: &RetentionSettings) -> [u32; 2] {
    let started = std::cell::Cell::new(0);
    let spawn = |_: &Config| {
        started.set(started.get() + 1);
        Ok(())
    };
    let space = crate::util::DiskSpace {
        total: 1000,
        available: 10,
    };
    let triggers = retention.sweep_triggers();
    schedule_sweep_after_compile(config, retention, triggers, &|_| Some(space), &spawn);
    let after_compilation = started.take();
    schedule_sweep(config, retention, &spawn);
    [after_compilation, started.take()]
}

/// A refused sweep leaves the stamp of the sweeps that collect, thus each
/// compilation on a short disk and each build could start one more collector.
#[test]
fn nothing_starts_a_collector_after_a_refused_sweep() {
    let directory = tempfile::tempdir().unwrap();
    let config = sized_store(directory.path());
    let short = |retention| RetentionSettings {
        min_free: always_short().min_free,
        ..retention
    };
    assert_eq!(collectors_started(&config, &short(unconfigured())), [1, 1]);

    run_automatic(&config, &unconfigured()).unwrap();

    assert_eq!(refused(&config), [true]);
    assert_eq!(collectors_started(&config, &short(unconfigured())), [0, 0]);
    assert_eq!(collectors_started(&config, &short(configured())), [1, 1]);
}

/// Growth asks for a collection to the limits, and a refused sweep does none.
#[test]
fn growth_starts_no_collector_that_would_be_refused() {
    let directory = tempfile::tempdir().unwrap();
    let config = sized_store(directory.path());
    swept(&config.store_dir(), LOW_DISK_INTERVAL * 2, u64::MAX / 2);
    let grown = |retention| RetentionSettings {
        max_growth_bytes: Some(1),
        ..retention
    };

    assert_eq!(collectors_started(&config, &grown(unconfigured())), [0, 0]);
    assert_eq!(collectors_started(&config, &grown(configured())), [1, 1]);
}

#[test]
fn a_refused_sweep_that_panics_delays_only_the_sweeps_that_would_be_refused() {
    let root = tempfile::tempdir().unwrap();
    let store = stale_sweep_store(root.path());
    let config = sized_store(root.path());
    // The child has the default settings, thus no config file.
    let mut collector = TestCollector::start(root.path(), true);
    collector.entered();
    collector.release(b"panic\n");
    assert!(!collector.wait().success());

    assert!(store::sweep_is_due(&store, HOUR));
    assert!(!store.join(SWEEP_FREE_SPACE).exists());
    run_automatic(&config, &unconfigured()).unwrap();
    assert_eq!(refused(&config), [false; 0], "the next one waits its turn");
}

/// What a collection in `config` says when it looked for its config file at
/// `looked_for`, or `None` when it can use its limits.
fn refusal_text(config: &Config, looked_for: Option<&str>) -> Option<String> {
    let retention = RetentionSettings {
        limits_source: LimitsSource::Defaults {
            looked_for: looked_for.map(Into::into),
        },
        ..RetentionSettings::default()
    };
    limits_record::refusal(config, &retention).map(|refusal| refusal.to_string())
}

#[test]
fn a_refusal_gives_the_step_for_what_this_process_missed() {
    let directory = tempfile::tempdir().unwrap();
    let config = sized_store(directory.path());
    let advice = if cfg!(windows) {
        "run mbx where it finds that file."
    } else {
        "run mbx with XDG_CONFIG_HOME='/home/me/.config'."
    };

    for (looked_for, start, step) in [
        (
            Some("/tmp/test/mbx/config.toml"),
            "there is no config file at /tmp/test/mbx/config.toml, but ",
            advice,
        ),
        (None, "there is no config directory, but ", advice),
        // The variables are correct, thus they get no advice.
        (Some(CONFIG_FILE), CONFIG_FILE, "restore that file."),
    ] {
        let text = refusal_text(&config, looked_for).unwrap();
        assert!(text.starts_with(start), "{text}");
        assert!(text.contains(CONFIG_FILE), "{text}");
        assert!(text.contains(step), "{text}");
        assert!(text.contains("`mbx gc --max-size "), "{text}");
        assert_eq!(text.lines().count(), 1, "{text}");
    }
}

/// A person copies the advice into a shell. The record has U+FFFD in place of
/// what is not valid text, and that directory does not exist.
#[test]
fn the_directory_in_the_advice_is_one_word_of_a_shell() {
    let directory = tempfile::tempdir().unwrap();
    let config = swept_config(directory.path());
    let elsewhere = "run mbx where it finds that file.";

    for (config_home, step) in [
        (
            "/home/$USER/`id` \"a\\b\"",
            "run mbx with XDG_CONFIG_HOME='/home/$USER/`id` \"a\\b\"'.",
        ),
        (
            "/home/o'neil",
            r"run mbx with XDG_CONFIG_HOME='/home/o'\''neil'.",
        ),
        ("/home/caf\u{fffd}", elsewhere),
    ] {
        let file = LimitsSource::File(Path::new(config_home).join("mbx/config.toml"));
        let retention = RetentionSettings {
            limits_source: file,
            ..configured()
        };
        limits_record::settle(&config, &retention);

        let text = refusal_text(&config, None).unwrap();

        let step = if cfg!(windows) { elsewhere } else { step };
        assert!(text.contains(step), "no {step} in: {text}");
    }
}

#[test]
fn a_record_that_names_no_config_file_refuses_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let config = sized_store(directory.path());
    let record = config.store_dir().join("gc/v1/limits.json");
    assert!(refusal_text(&config, None).is_some());

    for contents in ["", "not a record", "{}", r#"{"config_file":""}"#] {
        std::fs::write(&record, contents).unwrap();
        assert_eq!(refusal_text(&config, None), None, "{contents}");
    }
    // A later version can add a field.
    std::fs::write(&record, r#"{"config_file":"/etc/mbx.toml","new":1}"#).unwrap();
    assert!(refusal_text(&config, None).is_some());
}

/// A unit of the target at `view`: an executable of a version of `dep` that the
/// lockfile of `workspace` replaced, not used for three days. The executable
/// limit and the rule for outdated dependencies each remove it.
fn old_unit(view: &Path, workspace: &Path) -> PathBuf {
    let unit = view.join("debug/build/dep/old");
    let fingerprint = unit.join("fingerprint");
    let executable = unit.join("out/dep.exe");
    std::fs::create_dir_all(&fingerprint).unwrap();
    std::fs::create_dir_all(unit.join("out")).unwrap();
    for (file, contents) in [
        (view.join("debug/.cargo-lock"), ""),
        (fingerprint.join("bin-dep"), "0100000000000000"),
        (fingerprint.join("bin-dep.json"), "{}"),
        (executable.clone(), "program"),
        (
            unit.join("out/dep.d"),
            "out: /cargo/registry/src/index/dep-1.0.0/src/lib.rs\n",
        ),
        (
            workspace.join("Cargo.lock"),
            "[[package]]\nname = \"dep\"\nversion = \"2.0.0\"\n",
        ),
    ] {
        std::fs::write(file, contents).unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let lockfile = crate::target_outdated::lockfile_digest(workspace).unwrap();
    crate::target_outdated::record_build(view, &lockfile).unwrap();
    let old = filetime::FileTime::from_system_time(std::time::SystemTime::now() - 72 * HOUR);
    crate::filetime_compat::set_file_mtime(view.join(".mbx-built-lockfile"), old).unwrap();
    // The directory comes last.
    for file in ["bin-dep", "bin-dep.json", ""] {
        crate::filetime_compat::set_file_times(fingerprint.join(file), old, old).unwrap();
    }
    unit
}

/// Two things of `class` in a cache at `root`, each one past a limit of
/// [`unconfigured`]. A short disk takes the first one first.
fn two_past_a_limit(class: &str, config: &Config, root: &Path) -> [PathBuf; 2] {
    let used = [1_u32, 2];
    match class {
        "incremental" => {
            used.map(|used| incremental_unit(config, root, &used.to_string(), 64, used.into()))
        }
        "generated" => used.map(|used| {
            let name = used.to_string().repeat(64);
            let tree = config.cache_dir.join(crate::out_dir::ROOT).join(name);
            std::fs::create_dir_all(&tree).unwrap();
            std::fs::write(tree.join("generated.rs"), [0; 64]).unwrap();
            let used = filetime::FileTime::from_unix_time(used.into(), 0);
            crate::filetime_compat::set_file_mtime(&tree, used).unwrap();
            tree
        }),
        "targets" | "targets of gone checkouts" => used.map(|used| {
            let files = [("artifact", 64)];
            let gone = class != "targets";
            low_disk_view(config, root, &used.to_string(), used.into(), &files, gone)
        }),
        "build_server" => used.map(|used| {
            let ago = crate::build_server::inputs::INPUT_RETENTION + HOUR / used;
            build_server_input(config, &format!("aa-{used}"), 64, ago)
        }),
        "units of a target" => {
            let [first, second] = used.map(|used| {
                let files = [("artifact", 64)];
                low_disk_view(config, root, &used.to_string(), used.into(), &files, false)
            });
            [first, old_unit(&second, &root.join("2"))]
        }
        "session streams" => {
            let store = config.store_dir();
            let object = store_objects(&store, &[64]).remove(0);
            let stream = crate::events::session_paths(&store, "100-1-aaaa").events;
            std::fs::create_dir_all(stream.parent().unwrap()).unwrap();
            let line = "{\"type\":\"truncated\",\"v\":1,\"ts_ms\":1}\n";
            std::fs::write(&stream, line).unwrap();
            let written = filetime::FileTime::from_unix_time(1, 0);
            crate::filetime_compat::set_file_mtime(&stream, written).unwrap();
            [object, stream]
        }
        _ => unreachable!("{class}"),
    }
}

/// The default limits of a sweep that missed the config file are not those of
/// the store, thus they remove nothing beside what the disk needs. Nor does a
/// checkout that is gone.
#[test]
fn a_refused_sweep_of_a_short_disk_takes_only_what_the_disk_needs() {
    let classes = [
        "build_server",
        "incremental",
        "generated",
        "targets",
        "targets of gone checkouts",
        "units of a target",
        "session streams",
    ];
    let stays = classes.map(|class| {
        let directory = tempfile::tempdir().unwrap();
        let config = sized_store(directory.path());
        let things = two_past_a_limit(class, &config, directory.path());
        // One byte short until one of the two is gone.
        let _disk = TestDisk::with_available({
            let things = things.clone();
            move || things.iter().filter(|thing| !has_outputs(thing)).count() as u64
        });
        let retention = RetentionSettings {
            min_free: Some(MinFree::Bytes(1)),
            ..unconfigured()
        };

        run_automatic(&config, &retention).unwrap();

        assert_eq!(refused(&config), [true], "{class}");
        (class, things.map(|thing| has_outputs(&thing)))
    });

    assert_eq!(stays, classes.map(|class| (class, [false, true])));
}

/// Nobody builds in that checkout again, thus its target is the first to go,
/// also when it was used last and `target.keep` names it.
#[test]
fn a_refused_sweep_of_a_short_disk_takes_the_target_of_a_gone_checkout_first() {
    for keep in [vec![], vec![PathBuf::from("gone")]] {
        let directory = tempfile::tempdir().unwrap();
        let config = sized_store(directory.path());
        let [live, gone] = [("live", 1, false), ("gone", 2, true)].map(|(name, used, gone)| {
            let files = [("artifact", 64)];
            low_disk_view(&config, directory.path(), name, used, &files, gone)
        });
        let _disk = TestDisk::with_available({
            let things = [live.clone(), gone.clone()];
            move || things.iter().filter(|thing| !has_outputs(thing)).count() as u64
        });
        let retention = RetentionSettings {
            min_free: Some(MinFree::Bytes(1)),
            target_precedence: crate::target::Precedence {
                keep: keep.clone(),
                ..Default::default()
            },
            ..unconfigured()
        };

        run_automatic(&config, &retention).unwrap();

        assert_eq!(
            [live, gone].map(|view| has_outputs(&view)),
            [true, false],
            "{keep:?}"
        );
    }
}

/// A refused sweep has no pass over a class before the one for the free space,
/// thus that one tells what the class held.
#[test]
fn a_refused_sweep_of_a_short_disk_gives_the_size_before_its_removals() {
    let directory = tempfile::tempdir().unwrap();
    let config = sized_store(directory.path());
    store_objects(&config.store_dir(), &[90, 60]);
    fill_other_classes(&config, directory.path());
    let before = held(&config);
    let short = RetentionSettings {
        min_free: always_short().min_free,
        ..unconfigured()
    };

    run_automatic(&config, &short).unwrap();

    let line = &history(&config.store_dir())[0];
    assert!(line["refused"].is_string(), "{line}");
    let sizes = |field: &str| {
        let size =
            |(class, _): &(&'static str, u64)| (*class, line["classes"][class][field].as_u64());
        before.iter().map(size).collect::<Vec<_>>()
    };
    let known = |held: Vec<(&'static str, u64)>| {
        held.into_iter()
            .map(|(class, bytes)| (class, Some(bytes)))
            .collect::<Vec<_>>()
    };
    assert_eq!(sizes("before_bytes"), known(before.clone()));
    assert_eq!(sizes("after_bytes"), known(held(&config)));
}
