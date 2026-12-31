//! A store whose limits come from a config file, collected by processes that
//! find that file and by processes that do not.

use super::*;
use mbx_cache_core::{CacheDigest, LocalCas};

const GIB: u64 = 1024 * 1024 * 1024;
/// More than the largest default of `gc.max_size` and of `target.max_size`,
/// whatever the size of the disk that runs the test. The file is sparse, and a
/// collection counts logical bytes.
const OVER_EACH_DEFAULT: u64 = 600 * GIB;
/// Limits that the fixture stays below.
const CONFIG: &str = "[gc]\nmax_size = \"700GiB\"\nmax_total_size = \"1500GiB\"\n\n[target]\nmax_size = \"800GiB\"\n";

/// A cache directory with one object and two managed targets, and two config
/// directories: one with a config file, and an empty one.
struct SizedStore {
    root: tempfile::TempDir,
    object: PathBuf,
    /// The managed target of a checkout that exists.
    live_target: PathBuf,
    /// The managed target of a checkout that is gone.
    abandoned_target: PathBuf,
}

impl SizedStore {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        // macOS reaches the temporary directory through a symbolic link.
        let path = root.path().canonicalize().unwrap();
        for directory in ["configured/mbx", "unconfigured"] {
            std::fs::create_dir_all(path.join(directory)).unwrap();
        }
        std::fs::write(path.join("configured/mbx/config.toml"), CONFIG).unwrap();

        let contents = b"an object of the action store";
        let digest = CacheDigest::blake3(contents);
        let object = LocalCas::new(path.join("cache/actions"))
            .store_bytes(&digest, contents)
            .unwrap();
        let mut permissions = std::fs::metadata(&object).unwrap().permissions();
        permissions.set_mode(0o644);
        std::fs::set_permissions(&object, permissions).unwrap();
        grow(&object);

        let [live_target, abandoned_target] = ["live", "abandoned"].map(|name| {
            let checkout = path.join(name);
            write_named_project(&checkout, name);
            std::fs::create_dir_all(checkout.join("target/debug")).unwrap();
            std::fs::write(checkout.join("target/debug/output"), name).unwrap();
            let output = mbx_command()
                .arg("adopt")
                .arg(&checkout)
                .env("MBX_CACHE_DIR", path.join("cache"))
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            checkout
                .join("target")
                .canonicalize()
                .unwrap()
                .join("debug/output")
        });
        grow(&live_target);
        std::fs::remove_dir_all(path.join("abandoned")).unwrap();

        Self {
            root,
            object,
            live_target,
            abandoned_target,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(name)
    }

    fn cache(&self) -> PathBuf {
        self.path("cache")
    }

    /// A file of the collector.
    fn state(&self, name: &str) -> PathBuf {
        self.cache().join("actions/gc/v1").join(name)
    }

    /// The settings of a process that has `config` as its `XDG_CONFIG_HOME`.
    /// Whether the disk that runs the test is short must not matter.
    fn settings(&self, config: &str) -> Vec<(&'static str, String)> {
        vec![
            ("XDG_CONFIG_HOME", self.path(config).display().to_string()),
            ("MBX_CACHE_DIR", self.cache().display().to_string()),
            ("MBX_GC_AUTO", "1".into()),
            ("MBX_GC_INTERVAL", "0".into()),
            ("MBX_GC_MIN_FREE_SIZE", "none".into()),
        ]
    }

    /// Run `mbx gc` with `args` in a process that has `config` as its
    /// `XDG_CONFIG_HOME`.
    fn gc(&self, config: &str, args: &[&str]) -> Output {
        self.gc_with(config, args, &[])
    }

    fn gc_with(&self, config: &str, args: &[&str], settings: &[(&str, &str)]) -> Output {
        mbx_command()
            .arg("gc")
            .args(args)
            .envs(self.settings(config))
            .envs(settings.iter().copied())
            .output()
            .unwrap()
    }

    /// What is there of the object, the live target and the abandoned one.
    fn holds(&self) -> [bool; 3] {
        [&self.object, &self.live_target, &self.abandoned_target].map(|path| path.exists())
    }

    fn limits_record(&self) -> Option<serde_json::Value> {
        std::fs::read(self.state("limits.json"))
            .ok()
            .map(|record| serde_json::from_slice(&record).unwrap())
    }
}

/// Make the file larger than each default limit, without a use of the disk.
fn grow(path: &Path) {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(OVER_EACH_DEFAULT)
        .unwrap();
}

#[track_caller]
fn assert_success(output: &Output) {
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn a_collection_that_read_a_config_file_records_its_limits() {
    let store = SizedStore::new();

    assert_success(&store.gc("configured", &["--dry-run"]));
    assert_eq!(store.limits_record(), None, "a dry run changes no file");

    for args in [&[][..], &["--automatic"]] {
        let _ = std::fs::remove_file(store.state("limits.json"));
        assert_success(&store.gc("configured", args));
        assert_eq!(
            store.limits_record(),
            Some(serde_json::json!({
                "config_file": store.path("configured/mbx/config.toml"),
                "gc_max_size": 700 * GIB,
                "gc_max_total_size": 1500 * GIB,
                "target_max_size": 800 * GIB,
            })),
            "{args:?}"
        );
    }
}

#[test]
fn a_collection_does_not_fail_because_its_limits_cannot_be_recorded() {
    for args in [&[][..], &["--automatic"]] {
        let store = SizedStore::new();
        // No file can replace a directory that is not empty.
        std::fs::create_dir_all(store.state("limits.json").join("occupied")).unwrap();

        let output = store.gc_with("configured", args, &[("MBX_LOG", "mbx::cli=debug")]);

        assert_success(&output);
        assert_eq!(
            store.holds(),
            [true, true, false],
            "{args:?}: the target of the checkout that is gone goes, as before"
        );
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(log.contains("limits.json"), "{args:?}: {log}");
    }
}
