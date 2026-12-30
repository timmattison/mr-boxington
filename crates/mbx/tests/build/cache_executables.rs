//! `cache_executables`: test binaries and executables stay out of the store,
//! while proc macros and build scripts obey only `cache_links`.

use super::shared_state::Bucket;
use super::*;

const SETTING: &str = "cache_executables";
const VARIABLE: &str = support::CACHE_EXECUTABLES;

/// `mbx` with no answer for the setting in its environment, which is what a
/// machine with no configuration has.
fn unconfigured_mbx() -> Command {
    let mut command = mbx_command();
    command.env_remove(VARIABLE);
    command
}

/// What `command`, given `mbx settings get`, prints for the setting.
fn setting_value(mut command: Command) -> String {
    let output = command
        .args(["settings", "get", SETTING])
        .output()
        .expect("mbx should run");
    assert!(
        output.status.success(),
        "`mbx settings get {SETTING}` failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[test]
fn the_setting_is_off_by_default() {
    assert_eq!(setting_value(unconfigured_mbx()), "false");
}

#[test]
fn the_environment_turns_the_setting_on_and_off() {
    for (value, expected) in [("1", "true"), ("0", "false")] {
        let mut command = unconfigured_mbx();
        command.env(VARIABLE, value);
        assert_eq!(setting_value(command), expected, "{VARIABLE}={value}");
    }
}

/// `mbx` whose global configuration is in `home`, on Linux and on macOS.
#[cfg(unix)]
fn mbx_configured_in(home: &Path) -> Command {
    let mut command = unconfigured_mbx();
    command
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"));
    command
}

/// Write `value` for the setting to the global configuration in `home`.
#[cfg(unix)]
fn configure(home: &Path, value: &str) {
    let output = mbx_configured_in(home)
        .args(["settings", "set", SETTING, value])
        .output()
        .expect("mbx should run");
    assert!(
        output.status.success(),
        "`mbx settings set {SETTING} {value}` failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn the_configuration_file_holds_the_setting_and_the_environment_wins() {
    let home = tempfile::tempdir().unwrap();
    for (value, opposite) in [("true", "0"), ("false", "1")] {
        configure(home.path(), value);
        assert_eq!(setting_value(mbx_configured_in(home.path())), value);

        let mut command = mbx_configured_in(home.path());
        command.env(VARIABLE, opposite);
        assert_ne!(
            setting_value(command),
            value,
            "{VARIABLE}={opposite} should win over `{SETTING} = {value}`"
        );
    }
}

/// The bypass kind and the skip reason of a unit the setting keeps out.
const REASON: &str = "executables-not-cached";

/// The crates of the fixture that Cargo links as executables, by the names of
/// their files: a program, an example, a benchmark without a harness, an
/// integration test, and the harness of the library.
const EXECUTABLES: [&str; 5] = ["program", "sample", "speed", "integration", "fixture"];

/// A package with one unit of each linked kind: a library with a proc macro and
/// a build script, a program, an example, an integration test, and a benchmark
/// for which Cargo names no crate type.
fn write_every_kind(directory: &Path) {
    let write = |path: &str, contents: &str| {
        let path = directory.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    };
    // Without debug info, mbx has no debug map to change on macOS after a link,
    // so an executable and its object in the store have the same bytes.
    write(
        "Cargo.toml",
        r#"[package]
name = "fixture"
version = "0.0.0"
edition = "2021"

[dependencies]
answer = { path = "answer" }

[[bin]]
name = "program"
path = "src/main.rs"

[[bench]]
name = "speed"
harness = false

[profile.dev]
debug = false
"#,
    );
    write(
        "answer/Cargo.toml",
        "[package]\nname = \"answer\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[lib]\nproc-macro = true\n",
    );
    write(
        "answer/src/lib.rs",
        "#[proc_macro]\npub fn answer(_: proc_macro::TokenStream) -> proc_macro::TokenStream {\n    \"42\".parse().unwrap()\n}\n",
    );
    write(
        "build.rs",
        "fn main() { println!(\"cargo:rerun-if-changed=build.rs\"); }\n",
    );
    write(
        "src/lib.rs",
        "pub fn answer() -> u32 { answer::answer!() }\n\n#[test]\nfn is_known() { assert_eq!(answer(), 42); }\n",
    );
    let prints = "fn main() { println!(\"{}\", fixture::answer()); }\n";
    write("src/main.rs", prints);
    write("examples/sample.rs", prints);
    write("benches/speed.rs", prints);
    write(
        "tests/integration.rs",
        "#[test]\nfn is_known() { assert_eq!(fixture::answer(), 42); }\n",
    );
    generate_lockfile(directory);
}

/// What the cache did with one unit of the fixture.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Unit {
    krate: String,
    kind: Option<String>,
    outcome: String,
    bypass: Option<String>,
    skip_reason: Option<String>,
}

impl Unit {
    /// Whether Cargo links the unit as a program, a test, or a benchmark. It
    /// names no crate type for a benchmark without a harness, so that unit has
    /// no kind.
    fn is_executable(&self) -> bool {
        matches!(self.kind.as_deref(), Some("bin" | "test"))
            || (self.kind.is_none() && self.krate == "speed")
    }
}

/// Every unit of the latest session in `store`, sorted.
fn latest_units(store: &Path) -> Vec<Unit> {
    let mut streams = find_files(&store.join("actions/sessions/v1"), |path| {
        path.extension()
            .is_some_and(|extension| extension == "jsonl")
    });
    streams.sort();
    let text = |value: &serde_json::Value| value.as_str().map(str::to_string);
    let mut units: Vec<Unit> =
        std::fs::read_to_string(streams.pop().expect("a build should record a session"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|event| event["type"] == "action")
            .filter_map(|event| {
                Some(Unit {
                    // `___` is the name in Cargo's own questions to rustc.
                    krate: text(&event["crate_name"]).filter(|name| name != "___")?,
                    kind: text(&event["unit_kind"]),
                    outcome: text(&event["outcome"]["kind"])?,
                    bypass: text(&event["outcome"]["reason"]),
                    skip_reason: text(&event["skip_reason"]),
                })
            })
            .collect();
    units.sort();
    units
}

/// Whether Cargo or rustc keeps a file of the target directory for itself.
fn is_bookkeeping(path: &Path) -> bool {
    path.components()
        .any(|part| part.as_os_str() == ".fingerprint" || part.as_os_str() == "incremental")
}

/// The executables that a build of every target left in `project`. Cargo gives
/// some of them two names, and both are here.
fn linked_executables(project: &Path) -> Vec<PathBuf> {
    let found = find_files(&project.join("target/debug"), |path| {
        let extension = path.extension().unwrap_or_default();
        !is_bookkeeping(path)
            && extension == std::env::consts::EXE_EXTENSION
            && path.file_stem().is_some_and(|stem| {
                let stem = stem.to_string_lossy();
                EXECUTABLES
                    .iter()
                    .any(|name| stem == *name || stem.starts_with(&format!("{name}-")))
            })
    });
    for name in EXECUTABLES {
        assert!(
            found
                .iter()
                .any(|path| file_name_is(path, |file| file.starts_with(name))),
            "the build should link {name}: {found:#?}"
        );
    }
    found
}

/// Which of `executables` the store holds, found by the hash of each file.
fn stored<'a>(store: &Path, executables: &'a [PathBuf]) -> Vec<&'a PathBuf> {
    let objects = find_files(&store.join("actions/cas"), |_| true);
    assert!(!objects.is_empty(), "the store should hold the libraries");
    executables
        .iter()
        .filter(|executable| {
            let digest = mbx_cache_core::CacheDigest::blake3_file(executable).unwrap();
            objects
                .iter()
                .any(|object| file_name_is(object, |name| name.starts_with(&digest.hash)))
        })
        .collect()
}

/// A store and two checkouts of the fixture.
struct Checkouts {
    store: tempfile::TempDir,
    first: tempfile::TempDir,
    second: tempfile::TempDir,
    reports: tempfile::TempDir,
}

impl Checkouts {
    fn new() -> Self {
        let checkouts = Self {
            store: tempfile::tempdir().unwrap(),
            first: tempfile::tempdir().unwrap(),
            second: tempfile::tempdir().unwrap(),
            reports: tempfile::tempdir().unwrap(),
        };
        write_every_kind(checkouts.first.path());
        write_every_kind(checkouts.second.path());
        checkouts
    }

    /// Run `arguments` in the first checkout and then in the second, each with
    /// a new command from `mbx`, and return what each of the two recorded.
    fn run(
        &self,
        mbx: &dyn Fn() -> Command,
        arguments: &[&str],
        settings: &[(&str, &str)],
    ) -> [Vec<Unit>; 2] {
        [self.first.path(), self.second.path()].map(|project| {
            cargo_with_command(
                mbx(),
                project,
                self.store.path(),
                &self.reports.path().join("report.json"),
                arguments,
                settings,
            );
            latest_units(self.store.path())
        })
    }

    fn executables(&self) -> Vec<PathBuf> {
        let mut executables = linked_executables(self.first.path());
        executables.extend(linked_executables(self.second.path()));
        executables
    }
}

const EVERY_TARGET: [&str; 3] = ["build", "--all-targets", "--offline"];

/// Assert that `units` has a unit of each of `kinds` and the benchmark, so that
/// a claim about all units of a kind is a claim about something.
fn assert_has_kinds(units: &[Unit], kinds: &[&str]) {
    for kind in kinds {
        assert!(
            units.iter().any(|unit| unit.kind.as_deref() == Some(kind)),
            "no {kind} unit: {units:#?}"
        );
    }
    assert!(
        units
            .iter()
            .any(|unit| unit.krate == "speed" && unit.is_executable()),
        "no benchmark: {units:#?}"
    );
}

const EVERY_KIND: [&str; 5] = ["lib", "proc-macro", "build-script", "bin", "test"];

/// Build every target in two checkouts, and assert that only the test binaries
/// and the executables stay out of the store.
fn assert_executables_stay_out(mbx: &dyn Fn() -> Command) {
    let checkouts = Checkouts::new();
    let builds = checkouts.run(mbx, &EVERY_TARGET, &[]);
    for units in &builds {
        assert_has_kinds(units, &EVERY_KIND);
        for unit in units.iter().filter(|unit| unit.is_executable()) {
            assert_eq!(
                (
                    unit.outcome.as_str(),
                    unit.bypass.as_deref(),
                    unit.skip_reason.as_deref()
                ),
                ("bypass", Some(REASON), Some(REASON)),
                "{unit:?}"
            );
        }
    }
    let [_, second] = builds;
    for unit in second.iter().filter(|unit| !unit.is_executable()) {
        assert_eq!(unit.outcome, "hit", "{unit:?} in {second:#?}");
    }
    let executables = checkouts.executables();
    assert_eq!(
        stored(checkouts.store.path(), &executables),
        Vec::<&PathBuf>::new(),
        "the store should hold no executable"
    );
}

#[test]
fn executables_stay_out_of_the_store_by_default() {
    assert_executables_stay_out(&unconfigured_mbx);
}

#[test]
fn executables_stay_out_of_the_store_with_the_setting_off() {
    assert_executables_stay_out(&|| {
        let mut command = unconfigured_mbx();
        command.env(VARIABLE, "0");
        command
    });
}

#[cfg(unix)]
#[test]
fn executables_stay_out_of_the_store_with_the_setting_off_in_the_configuration() {
    let home = tempfile::tempdir().unwrap();
    configure(home.path(), "false");
    assert_executables_stay_out(&|| mbx_configured_in(home.path()));
}

/// Build every target in two checkouts, and assert that the second restores
/// every unit and that the store holds every executable.
fn assert_executables_are_cached(mbx: &dyn Fn() -> Command) {
    let checkouts = Checkouts::new();
    let [first, second] = checkouts.run(mbx, &EVERY_TARGET, &[]);
    for units in [&first, &second] {
        assert_has_kinds(units, &EVERY_KIND);
        for unit in units {
            assert_ne!(unit.outcome, "bypass", "{unit:?}");
        }
    }
    for unit in &second {
        assert_eq!(unit.outcome, "hit", "{unit:?} in {second:#?}");
    }
    let executables = checkouts.executables();
    assert_eq!(
        stored(checkouts.store.path(), &executables),
        executables.iter().collect::<Vec<_>>(),
        "the store should hold each executable"
    );
}

#[test]
fn executables_are_cached_with_the_setting_on() {
    assert_executables_are_cached(&|| {
        let mut command = unconfigured_mbx();
        command.env(VARIABLE, "1");
        command
    });
}

#[cfg(unix)]
#[test]
fn executables_are_cached_with_the_setting_on_in_the_configuration() {
    let home = tempfile::tempdir().unwrap();
    configure(home.path(), "true");
    assert_executables_are_cached(&|| mbx_configured_in(home.path()));
}

#[test]
fn the_setting_changes_nothing_while_links_are_not_cached() {
    let [off, on] = ["0", "1"].map(|value| {
        Checkouts::new().run(
            &unconfigured_mbx,
            &EVERY_TARGET,
            &[("MBX_CACHE_LINKS", "0"), (VARIABLE, value)],
        )
    });
    assert_eq!(off, on);
    for units in &off {
        // The session has no row for a proc macro or a build script here.
        assert_has_kinds(units, &["lib", "bin", "test"]);
        for unit in units.iter().filter(|unit| unit.is_executable()) {
            assert_eq!(unit.outcome, "bypass", "{unit:?}");
            assert_ne!(unit.bypass.as_deref(), Some(REASON), "{unit:?}");
            assert_eq!(unit.skip_reason, None, "{unit:?}");
        }
    }
}

/// `cargo check` compiles each program and test too, but it links none of them,
/// so there is no executable to keep out.
#[test]
fn a_check_of_programs_and_tests_stays_cached_with_the_setting_off() {
    let checkouts = Checkouts::new();
    let [_, second] = checkouts.run(
        &unconfigured_mbx,
        &["check", "--all-targets", "--offline"],
        &[(VARIABLE, "0")],
    );
    assert!(
        second
            .iter()
            .any(|unit| unit.kind.as_deref() == Some("bin"))
            && second
                .iter()
                .any(|unit| unit.kind.as_deref() == Some("test")),
        "{second:#?}"
    );
    for unit in &second {
        assert_eq!(unit.outcome, "hit", "{unit:?} in {second:#?}");
    }
}

/// The setting takes a program out of the store, and with it the incremental
/// state that mbx learns to keep for a stored one. mbx told Cargo not to compile
/// incrementally, so without state of its own each edit would compile the whole
/// crate again.
#[test]
fn an_edited_program_starts_from_its_own_state_with_the_setting_off() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    let settings = [(VARIABLE, "0")];
    for (index, number) in [1, 2].into_iter().enumerate() {
        std::fs::write(
            project.path().join("src/main.rs"),
            format!("fn main() {{\n    println!(\"{{}}\", fixture::double({number}));\n}}\n"),
        )
        .unwrap();
        build_with(
            project.path(),
            store.path(),
            &reports.path().join(format!("{index}.json")),
            &settings,
        );
    }
    assert_eq!(
        bypassed_incremental_states(store.path()),
        [
            ("cold".to_string(), Some("no-earlier-state".to_string())),
            ("existing".to_string(), None),
        ]
    );
}

/// A linked executable is large, and it goes to the target directory whether or
/// not the store gets a copy. A disk that is short of space afterwards needs a
/// collection before the build ends.
#[cfg(unix)]
#[test]
fn a_low_disk_starts_collection_after_a_link_with_either_value() {
    let claimed = ["1", "0"].map(|value| (value, a_link_starts_collection(value)));
    assert_eq!(claimed, [("1", true), ("0", true)]);
}

/// Whether a collector claims the store of a build on a low disk after the
/// first of its two programs is linked.
#[cfg(unix)]
fn a_link_starts_collection(cache_executables: &str) -> bool {
    use std::os::unix::fs::PermissionsExt as _;

    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    // Two programs and nothing else, so that no other compilation can look at
    // the disk.
    let sources = project.path().join("src/bin");
    std::fs::create_dir_all(&sources).unwrap();
    std::fs::write(
        project.path().join("Cargo.toml"),
        "[package]\nname = \"programs\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    for name in ["one", "two"] {
        std::fs::write(sources.join(format!("{name}.rs")), "fn main() {}\n").unwrap();
    }
    generate_lockfile(project.path());

    // The second compiler waits until a collector claims the store. The limit
    // of a minute only ends a build in which none does.
    let wrapper = project.path().join("waiting-rustc");
    let linked = project.path().join("linked");
    let claimed = project.path().join("claimed");
    let stamp = store.path().join("actions/gc/v1/last-sweep");
    std::fs::write(
        &wrapper,
        r#"#!/bin/sh
case " $* " in
  *" --crate-name one "*|*" --crate-name two "*)
    if [ -e "$TEST_LINKED" ]; then
      attempts=0
      while [ ! -e "$TEST_STAMP" ] && [ "$attempts" -lt 600 ]; do
        sleep 0.1
        attempts=$((attempts + 1))
      done
      if [ -e "$TEST_STAMP" ]; then : > "$TEST_CLAIMED"; fi
    else
      : > "$TEST_LINKED"
    fi
    ;;
esac
exec "$TEST_REAL_RUSTC" "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    let real_rustc = which::which("rustc").unwrap();
    build_with(
        project.path(),
        store.path(),
        &reports.path().join("build.json"),
        &[
            (VARIABLE, cache_executables),
            ("CARGO_BUILD_JOBS", "1"),
            ("MBX_GC_AUTO", "1"),
            ("MBX_GC_MIN_FREE_SIZE", "1PiB"),
            ("MBX_GC_INTERVAL", "1h"),
            ("RUSTC", wrapper.to_str().unwrap()),
            ("TEST_REAL_RUSTC", real_rustc.to_str().unwrap()),
            ("TEST_LINKED", linked.to_str().unwrap()),
            ("TEST_CLAIMED", claimed.to_str().unwrap()),
            ("TEST_STAMP", stamp.to_str().unwrap()),
        ],
    );
    assert!(linked.exists(), "no program was compiled");
    claimed.exists()
}

/// Both reports about the last build name the reason, and `mbx analyze`, which
/// gives advice, names the setting that decides it.
#[test]
fn explain_and_analyze_show_that_the_setting_kept_an_executable_out() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_every_kind(project.path());
    build_with(
        project.path(),
        store.path(),
        &reports.path().join("build.json"),
        &[(VARIABLE, "0")],
    );
    let report = |arguments: &[&str]| {
        let output = unconfigured_mbx()
            .current_dir(project.path())
            .args(arguments)
            .env("MBX_CACHE_DIR", store.path())
            .output()
            .expect("mbx should run");
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        [output.stdout, output.stderr]
            .map(|text| String::from_utf8_lossy(&text).into_owned())
            .concat()
    };
    let explained = report(&["explain", "--last"]);
    assert!(explained.contains(REASON), "{explained}");
    assert!(
        !explained.contains("rerun the command above"),
        "{explained}"
    );
    let analyzed = report(&["analyze"]);
    assert!(analyzed.contains(REASON), "{analyzed}");
    assert!(analyzed.contains(SETTING), "{analyzed}");
}

/// The libraries that a build of every target left in `project`.
fn linked_libraries(project: &Path) -> Vec<PathBuf> {
    let found = find_files(&project.join("target/debug"), |path| {
        path.extension()
            .is_some_and(|extension| extension == "rlib")
    });
    assert!(!found.is_empty(), "the build should link the library");
    found
}

/// Run `mbx prefetch` for `project` into `store`. The command returns after
/// its downloads.
fn prefetch(project: &Path, store: &Path, settings: &[(&str, &str)]) {
    let reports = tempfile::tempdir().unwrap();
    let output = isolated_cargo_command(
        mbx_command(),
        project,
        store,
        &reports.path().join("report.json"),
        &["prefetch", "build", "--all-targets"],
        settings,
    )
    .output()
    .expect("mbx should run");
    assert!(
        output.status.success(),
        "`mbx prefetch` failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A machine that stores executables records a prediction for each of them. A
/// machine that does not look them up must not download them.
#[test]
fn a_prefetch_leaves_out_executables_that_a_build_does_not_look_up() {
    let bucket = Bucket::start();
    let project = tempfile::tempdir().unwrap();
    let seeded = tempfile::tempdir().unwrap();
    let reader = tempfile::tempdir().unwrap();
    let control = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_every_kind(project.path());
    cargo_with_command(
        mbx_command(),
        project.path(),
        seeded.path(),
        &reports.path().join("seed.json"),
        &EVERY_TARGET,
        &bucket.settings("read-write", &[(VARIABLE, "1")]),
    );
    let executables = linked_executables(project.path());
    let libraries = linked_libraries(project.path());

    prefetch(
        project.path(),
        reader.path(),
        &bucket.settings("read-only", &[(VARIABLE, "0")]),
    );
    assert_eq!(
        stored(reader.path(), &executables),
        Vec::<&PathBuf>::new(),
        "the prefetch should download no executable"
    );
    assert_eq!(
        stored(reader.path(), &libraries),
        libraries.iter().collect::<Vec<_>>(),
        "the prefetch should download the library"
    );

    // The bucket holds each executable, and a prefetch can download it.
    prefetch(
        project.path(),
        control.path(),
        &bucket.settings("read-only", &[(VARIABLE, "1")]),
    );
    assert_eq!(
        stored(control.path(), &executables),
        executables.iter().collect::<Vec<_>>(),
        "with the setting on, the prefetch should download each executable"
    );
}

/// The library, the proc macro, and the build script that a build of every
/// target left in `project`: what stays in the store with the setting off.
fn linked_dependencies(project: &Path) -> Vec<PathBuf> {
    let found_by = |matches: &dyn Fn(&Path, &str) -> bool| {
        let found = find_files(&project.join("target/debug"), |path| {
            let extension = path.extension().unwrap_or_default().to_string_lossy();
            !is_bookkeeping(path) && matches(path, &extension)
        });
        assert!(!found.is_empty(), "the build should link each dependency");
        found
    };
    let mut dependencies = found_by(&|_, extension| extension == "rlib");
    dependencies.extend(found_by(&|_, extension| {
        extension == std::env::consts::DLL_EXTENSION
    }));
    // mbx puts a launcher at the path of a build script and keeps the program
    // that rustc linked beside it.
    dependencies.extend(found_by(&|_, extension| extension == "mbx-real"));
    dependencies
}

/// The objects that hold `files` in `store`.
fn objects_of(store: &Path, files: &[PathBuf]) -> std::collections::BTreeSet<PathBuf> {
    let hashes = files
        .iter()
        .map(|file| mbx_cache_core::CacheDigest::blake3_file(file).unwrap().hash)
        .collect::<Vec<_>>();
    find_files(&store.join("actions/cas"), |object| {
        file_name_is(object, |name| {
            hashes.iter().any(|hash| name.starts_with(hash))
        })
    })
    .into_iter()
    .collect()
}

/// A store from before the setting was off, and the checkout whose latest build
/// filled it.
struct FilledStore {
    store: tempfile::TempDir,
    _project: tempfile::TempDir,
    executables: Vec<PathBuf>,
    dependencies: Vec<PathBuf>,
}

/// Which files of [`FilledStore`] a collection left in the store.
#[derive(Debug, PartialEq, Eq)]
struct Left<'a> {
    executables: Vec<&'a PathBuf>,
    dependencies: Vec<&'a PathBuf>,
}

impl FilledStore {
    fn new() -> Self {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_every_kind(project.path());
        cargo_with_command(
            mbx_command(),
            project.path(),
            store.path(),
            &reports.path().join("report.json"),
            &EVERY_TARGET,
            &[(VARIABLE, "1")],
        );
        let filled = Self {
            executables: linked_executables(project.path()),
            dependencies: linked_dependencies(project.path()),
            store,
            _project: project,
        };
        assert_eq!(
            filled.left(filled.store.path()),
            Left {
                executables: filled.executables.iter().collect(),
                dependencies: filled.dependencies.iter().collect(),
            },
            "the build should store each file"
        );
        filled
    }

    fn left(&self, store: &Path) -> Left<'_> {
        Left {
            executables: stored(store, &self.executables),
            dependencies: stored(store, &self.dependencies),
        }
    }

    /// A copy of the store in which the dependencies are the oldest objects and
    /// the executables come next. The latest build used all of them, so the
    /// usual order removes the dependencies first.
    fn copy(&self) -> tempfile::TempDir {
        let copy = tempfile::tempdir().unwrap();
        for file in find_files(self.store.path(), |_| true) {
            let to = copy
                .path()
                .join(file.strip_prefix(self.store.path()).unwrap());
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(&file, &to).unwrap();
        }
        for (files, days) in [(&self.executables, 1), (&self.dependencies, 2)] {
            let used = filetime::FileTime::from_system_time(
                std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86_400),
            );
            for object in objects_of(copy.path(), files) {
                filetime_compat::set_file_times(object, used, used).unwrap();
            }
        }
        copy
    }

    /// The size of the store without its executables.
    fn budget(&self) -> String {
        let executables: u64 = objects_of(self.store.path(), &self.executables)
            .iter()
            .map(|object| object.metadata().unwrap().len())
            .sum();
        (store_bytes(self.store.path()) - executables).to_string()
    }

    /// Assert that a collection with the setting off took the executables and
    /// left the dependencies, and that one with the setting on did not.
    fn assert_order(&self, value: &str, left: &Left<'_>) {
        if value == "0" {
            assert_eq!(left.executables, Vec::<&PathBuf>::new(), "{left:#?}");
            assert_eq!(
                left.dependencies.len(),
                self.dependencies.len(),
                "{left:#?}"
            );
        } else {
            assert!(
                left.dependencies.len() < self.dependencies.len(),
                "{left:#?}"
            );
        }
    }
}

/// Run a collection of `store`, on a disk that is not short of space unless
/// `settings` tells otherwise, and return its output.
fn collection(store: &Path, value: &str, arguments: &[&str], settings: &[(&str, &str)]) -> String {
    let output = unconfigured_mbx()
        .arg("gc")
        .args(arguments)
        .env("MBX_CACHE_DIR", store)
        .env(VARIABLE, value)
        .env("MBX_GC_MIN_FREE_SIZE", "none")
        .envs(settings.iter().copied())
        .output()
        .expect("mbx should run");
    assert!(output.status.success(), "{arguments:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// Both ways to preview a collection: alone, and after the pass that removes
/// the results of idle compiler versions.
#[test]
fn a_collection_removes_executables_first_only_with_the_setting_off() {
    let filled = FilledStore::new();
    let budget = filled.budget();
    for (value, compiler_age) in [("0", "none"), ("0", "90d"), ("1", "none")] {
        let store = filled.copy();
        let action_store = |arguments: &[&str]| {
            let report = collection(
                store.path(),
                value,
                &[&["--json", "--max-size", &budget], arguments].concat(),
                &[("MBX_GC_RUSTC_MAX_AGE", compiler_age)],
            );
            serde_json::from_str::<serde_json::Value>(&report).unwrap()["action_store"].clone()
        };
        let preview = action_store(&["--dry-run"]);
        let collected = action_store(&[]);
        assert_eq!(preview, collected, "{VARIABLE}={value} {compiler_age}");
        filled.assert_order(value, &filled.left(store.path()));
    }
}

/// `mbx gc --automatic` is what a build starts in the background. The shim that
/// compiles a program can start it too, and then it inherits the variable that
/// Cargo sets for that program.
#[test]
fn an_automatic_sweep_removes_executables_first_only_with_the_setting_off() {
    let filled = FilledStore::new();
    let budget = filled.budget();
    let sweep = [
        ("MBX_GC_MAX_SIZE", budget.as_str()),
        ("MBX_GC_INTERVAL", "0"),
    ];
    let from_a_shim = [&sweep[..], &[("CARGO_BIN_NAME", "program")]].concat();
    for (value, settings) in [("0", &sweep[..]), ("0", &from_a_shim), ("1", &sweep)] {
        let store = filled.copy();
        collection(store.path(), value, &["--automatic"], settings);
        filled.assert_order(value, &filled.left(store.path()));
    }
}

/// No disk has the free space that this sweep asks for, so it tries to remove
/// each object. One executable cannot be removed. The order then decides what
/// that costs: an executable that goes first keeps what a live checkout needs
/// in the store, and one that goes with the rest does not.
#[cfg(unix)]
#[test]
fn a_sweep_for_free_space_removes_executables_first_only_with_the_setting_off() {
    use std::os::unix::fs::PermissionsExt as _;

    // Permissions do not stop root.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let filled = FilledStore::new();
    for value in ["0", "1"] {
        let store = filled.copy();
        let blocked = objects_of(store.path(), &filled.executables)
            .pop_first()
            .unwrap();
        let shard = blocked.parent().unwrap();
        let writable = std::fs::metadata(shard).unwrap().permissions();
        std::fs::set_permissions(shard, std::fs::Permissions::from_mode(0o555)).unwrap();
        collection(
            store.path(),
            value,
            &["--max-size", "1TiB"],
            &[("MBX_GC_MIN_FREE_SIZE", "1PiB")],
        );
        std::fs::set_permissions(shard, writable).unwrap();

        assert!(blocked.exists(), "{VARIABLE}={value}");
        let mut left = filled.left(store.path());
        left.executables.retain(|file| {
            objects_of(store.path(), std::slice::from_ref(file))
                .iter()
                .any(|object| object.parent() != Some(shard))
        });
        filled.assert_order(value, &left);
    }
}
