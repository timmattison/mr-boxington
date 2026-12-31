use super::sweep_history_tests::{
    bytes_on_disk, fill_other_classes, history, other_classes, store_objects, swept_config,
};
use super::*;
use crate::config::LimitsSource;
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
        limits_source: LimitsSource::Defaults {
            looked_for: Some("/tmp/test/mbx/config.toml".into()),
        },
        ..RetentionSettings::default()
    }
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
        let held = || {
            let mut held = other_classes(&config).to_vec();
            held.push(("action_store", bytes_on_disk(&store)));
            held
        };
        let before = held();

        run_automatic(&config, &unconfigured()).unwrap();

        let after = held();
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
