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
    /// The managed target of a checkout that [`Self::abandon`] deletes.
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
            let view = checkout.join("target").canonicalize().unwrap();
            // A collection spares what a command claimed a moment ago.
            let record = view.with_extension("json");
            let mut claim: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
            claim["updated_secs"] = (claim["updated_secs"].as_u64().unwrap() - 86_400).into();
            std::fs::write(&record, claim.to_string()).unwrap();
            view.join("debug/output")
        });
        grow(&live_target);

        Self {
            root,
            object,
            live_target,
            abandoned_target,
        }
    }

    /// Delete the checkout of the abandoned target.
    fn abandon(&self) {
        std::fs::remove_dir_all(self.path("abandoned")).unwrap();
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

    /// The last line of the history of the collections.
    fn last_collection(&self) -> serde_json::Value {
        let history = std::fs::read_to_string(self.state("sweep-history.jsonl")).unwrap();
        serde_json::from_str(history.lines().last().unwrap()).unwrap()
    }

    /// `text` tells what this process missed, and what to do.
    #[track_caller]
    fn assert_refusal(&self, text: &str) {
        for part in [
            self.path("unconfigured/mbx/config.toml")
                .display()
                .to_string(),
            self.path("configured/mbx/config.toml")
                .display()
                .to_string(),
            format!("XDG_CONFIG_HOME=\"{}\"", self.path("configured").display()),
            "`mbx gc --max-size ".to_owned(),
        ] {
            assert!(text.contains(&part), "no {part} in: {text}");
        }
        assert_eq!(text.lines().count(), 1, "{text}");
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
        store.abandon();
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

/// A test harness often gives its children a temporary `XDG_CONFIG_HOME` and
/// keeps `HOME`, thus also the cache directory.
#[test]
fn an_automatic_sweep_that_missed_the_config_file_removes_nothing_for_a_limit() {
    let store = SizedStore::new();
    assert_success(&store.gc("configured", &["--automatic"]));
    assert_eq!(store.holds(), [true; 3], "all of it is below the limits");
    store.abandon();

    let output = store.gc("unconfigured", &["--automatic"]);

    assert_success(&output);
    assert_eq!(store.holds(), [true; 3]);
    let line = store.last_collection();
    assert_eq!(line["trigger"], "automatic");
    let refused = line["refused"].as_str().expect("the line has the reason");
    store.assert_refusal(refused);
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(log.contains(refused), "the sweep warns: {log}");
    assert_eq!(
        line["store_budget"],
        serde_json::Value::Null,
        "the sweep held the store to no size"
    );

    let project = tempfile::tempdir().unwrap();
    write_project(project.path());
    let (_, stderr) = build_with(
        project.path(),
        &store.cache(),
        &project.path().join("report.json"),
        &[],
    );
    assert!(
        stderr
            .lines()
            .any(|line| line.starts_with("mbx[gc]: ") && line.ends_with(refused)),
        "the next build says it: {stderr}"
    );

    // The disk needs the space, whoever sized the store.
    let output = store.gc_with(
        "unconfigured",
        &["--automatic"],
        &[("MBX_GC_MIN_FREE_SIZE", "1PiB")],
    );
    assert_success(&output);
    assert_eq!(store.holds(), [false; 3]);
    let line = store.last_collection();
    assert!(line["refused"].is_string(), "{line}");
    assert_eq!(line["short_disks"].as_array().unwrap().len(), 1, "{line}");
    let report = std::fs::read_to_string(store.state("last-sweep-report")).unwrap();
    assert!(
        report.contains("because the disk was under gc.min_free_size"),
        "{report}"
    );
}
