use std::process::{Command, Output};

fn gc(cache: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mbx"))
        .env_clear()
        .env("HOME", cache)
        .env("MBX_CACHE_DIR", cache)
        .env("MBX_GC_AUTO", "0")
        .arg("gc")
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn the_automatic_sweep_rejects_a_named_compiler() {
    let cache = tempfile::tempdir().unwrap();

    let output = gc(cache.path(), &["--automatic", "--rustc-version", "1.97.1"]);

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("takes no other option"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_named_compiler_is_accepted_by_an_explicit_dry_run() {
    let cache = tempfile::tempdir().unwrap();

    let output = gc(cache.path(), &["--dry-run", "--rustc-version", "1.97.1"]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The history names the flags that change what a collection removes, and an
/// automatic sweep has none.
#[test]
fn the_history_names_the_flags_of_an_explicit_collection() {
    let cache = tempfile::tempdir().unwrap();
    let flags = ["--max-size", "3KiB", "--rustc-version", "1.97.1"];
    for (args, auto) in [(&flags[..], "0"), (&[], "0"), (&["--automatic"], "1")] {
        let output = Command::new(env!("CARGO_BIN_EXE_mbx"))
            .env_clear()
            .env("HOME", cache.path())
            .env("MBX_CACHE_DIR", cache.path())
            .env("MBX_GC_AUTO", auto)
            .env("MBX_GC_INTERVAL", "0")
            .env("MBX_GC_MAX_SIZE", "5KiB")
            .arg("gc")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
    }

    let history =
        std::fs::read_to_string(cache.path().join("actions/gc/v1/sweep-history.jsonl")).unwrap();
    let recorded = history
        .lines()
        .map(|line| {
            let line: serde_json::Value = serde_json::from_str(line).unwrap();
            serde_json::json!([
                line["trigger"],
                line["flags"],
                line["settings"]["gc_max_size"],
                line["store_budget"]["applied_bytes"],
            ])
        })
        .collect::<Vec<_>>();
    assert_eq!(
        recorded,
        [
            serde_json::json!([
                "explicit",
                { "max_size": 3072, "rustc_version": "1.97.1" },
                5120,
                3072,
            ]),
            serde_json::json!(["explicit", {}, 5120, 5120]),
            serde_json::json!(["automatic", null, 5120, 5120]),
        ]
    );
}
