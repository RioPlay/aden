// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later

use serde_json::Value;
use std::process::{Command, Output};

struct Fixture {
    root: tempfile::TempDir,
    data: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("Cargo.toml"),
            "[package]\nname='trace-fixture'\nversion='0.1.0'\n",
        )
        .unwrap();
        std::fs::write(root.path().join("lib.rs"), "pub fn trace_fixture() {}\n").unwrap();
        Self { root, data }
    }

    fn run(&self, args: &[&str], enabled: bool, machine: bool) -> Output {
        self.run_with_store(args, enabled, machine, None)
    }

    fn run_with_store(
        &self,
        args: &[&str],
        enabled: bool,
        machine: bool,
        store: Option<&std::path::Path>,
    ) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_aden"));
        command
            .args(args)
            .current_dir(self.root.path())
            .env("ADEN_DATA_DIR", self.data.path())
            .env("ADEN_READ_TRACE", if enabled { "1" } else { "0" })
            .env("ADEN_MCP_MACHINE_ERRORS", if machine { "1" } else { "0" })
            .env("ADEN_MCP_VERSION", env!("CARGO_PKG_VERSION"))
            .env_remove("ADEN_STORE")
            .env_remove("ADEN_SKIP_AUTO_GEN");
        if let Some(store) = store {
            command.env("ADEN_STORE", store);
        }
        command.output().unwrap()
    }
}

fn trace(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let traces: Vec<_> = String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|value| value["type"] == "aden_read_trace")
        .collect();
    assert_eq!(
        traces.len(),
        1,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    traces.into_iter().next().unwrap()
}

#[test]
fn spans_are_loaded_only_for_results_that_use_symbols() {
    let fixture = Fixture::new();
    for (args, calls) in [
        (vec!["tree", "--files"], 0),
        (vec!["tree", "--symbols"], 1),
        (vec!["grep", "no_such_symbol_here"], 0),
        (vec!["grep", "--symbol-only", "no_such_symbol_here"], 0),
        (vec!["grep", "--limit", "0", "trace_fixture"], 0),
        (
            vec!["grep", "--symbol-only", "--limit", "0", "trace_fixture"],
            1,
        ),
        (vec!["grep", "trace_fixture"], 1),
    ] {
        let output = fixture.run(&args, true, false);
        assert_eq!(
            trace(&output)["stages"]["source_spans"]["calls"],
            calls,
            "{args:?}"
        );
        let data: Value = serde_json::from_slice(&output.stdout).unwrap();
        if args == ["grep", "trace_fixture"] {
            assert!(
                data["matches"][0]["anchor"]
                    .as_str()
                    .unwrap()
                    .ends_with("#trace_fixture")
            );
        } else if args == ["tree", "--files"] {
            assert!(data["outline"].as_str().unwrap().contains("lib.rs"));
            assert_eq!(data["returned_symbol_count"], 0);
        }
    }

    let mut invalid = "trace_fixture\n".repeat(9_000).into_bytes();
    invalid.push(0xff);
    std::fs::write(fixture.root.path().join("invalid.bin"), invalid).unwrap();
    let output = fixture.run(&["grep", "trace_fixture", "invalid.bin"], true, false);
    assert_eq!(trace(&output)["stages"]["source_spans"]["calls"], 0);
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["total"], 0);
}

#[test]
fn grep_trace_distinguishes_text_work_from_fingerprinting() {
    let fixture = Fixture::new();
    assert!(fixture.run(&["gen", "."], false, false).status.success());

    // Warm root literal grep shares the single fingerprint pass (no separate
    // grep discovery or file-scan pass when there are no grep-only secret files).
    for (args, grep_discovery, grep_scan) in [
        (vec!["grep", "trace_fixture", ".", "--json"], 0, 0),
        (vec!["grep", "trace_fixture", "lib.rs", "--json"], 0, 1),
        (
            vec!["grep", "trace_fixture", ".", "--regex", "--json"],
            1,
            1,
        ),
    ] {
        let plain = fixture.run(&args, false, false);
        let traced = fixture.run(&args, true, false);
        let stages = &trace(&traced)["stages"];
        assert!(plain.status.success());
        assert!(plain.stderr.is_empty());
        assert_eq!(plain.stdout, traced.stdout);
        assert_eq!(
            stages["grep_discovery"]["calls"], grep_discovery,
            "{args:?}"
        );
        assert_eq!(stages["grep_scan"]["calls"], grep_scan, "{args:?}");
        assert_eq!(stages["fingerprint_discovery"]["calls"], 1, "{args:?}");
        assert_eq!(stages["fingerprint_layout"]["calls"], 1, "{args:?}");
        assert_eq!(
            trace(&traced)["counters"]["fingerprint_scans"],
            1,
            "{args:?}"
        );
    }
}

#[test]
fn shared_warm_grep_detects_same_size_restored_mtime_edit_in_streamed_file() {
    let fixture = Fixture::new();
    let large = fixture.root.path().join("large.rs");
    let mut content = format!("// {}\n", "s".repeat(1024 * 1024 + 128)); // > 1 MiB
    content.push_str("pub fn alpha_streamed_symbol() {}\n");
    std::fs::write(&large, &content).unwrap();

    assert!(fixture.run(&["gen", "."], false, false).status.success());
    let before = fixture.run(
        &["grep", "alpha_streamed_symbol", ".", "--json"],
        true,
        false,
    );
    let before_json: Value = serde_json::from_slice(&before.stdout).unwrap();
    assert_eq!(before_json["total"], 1);
    assert_eq!(before_json["freshness"], "current");
    assert!(
        before_json["matches"][0]["anchor"]
            .as_str()
            .unwrap()
            .ends_with("#alpha_streamed_symbol")
    );
    let before_rev = before_json["context_receipt"]["graph_revision"]
        .as_str()
        .unwrap()
        .to_string();
    let before_trace = trace(&before);
    assert_eq!(before_trace["stages"]["grep_discovery"]["calls"], 0);
    assert_eq!(before_trace["stages"]["grep_scan"]["calls"], 0);
    assert_eq!(before_trace["counters"]["fingerprint_scans"], 1);

    // Equal-size edit with exact mtime preserved on the >1 MiB streamed file.
    let mtime = std::fs::metadata(&large).unwrap().modified().unwrap();
    let edited = content.replace("alpha_streamed_symbol", "bravo_streamed_symbol");
    assert_eq!(edited.len(), content.len());
    std::fs::write(&large, &edited).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&large)
        .unwrap()
        .set_modified(mtime)
        .unwrap();

    // First verify frozen mode sees the new text hit AND reports lagging/frozen.
    let frozen = Command::new(env!("CARGO_BIN_EXE_aden"))
        .args(["grep", "bravo_streamed_symbol", ".", "--json"])
        .current_dir(fixture.root.path())
        .env("ADEN_DATA_DIR", fixture.data.path())
        .env("ADEN_SKIP_AUTO_GEN", "1")
        .env_remove("ADEN_STORE")
        .output()
        .unwrap();
    assert!(frozen.status.success());
    let frozen_json: Value = serde_json::from_slice(&frozen.stdout).unwrap();
    assert_eq!(frozen_json["total"], 1);
    assert_ne!(frozen_json["freshness"], "current");
    assert_eq!(frozen_json["context_receipt"]["refresh_cause"], "frozen");

    // Normal mode must auto-refresh, update revision, and attribute the new anchor.
    let after = fixture.run(
        &["grep", "bravo_streamed_symbol", ".", "--json"],
        false,
        false,
    );
    assert!(after.status.success());
    let after_json: Value = serde_json::from_slice(&after.stdout).unwrap();
    assert_eq!(after_json["total"], 1);
    assert_eq!(after_json["freshness"], "current");
    assert_ne!(
        after_json["context_receipt"]["graph_revision"].as_str(),
        Some(before_rev.as_str())
    );
    assert!(
        after_json["matches"][0]["anchor"]
            .as_str()
            .unwrap()
            .ends_with("#bravo_streamed_symbol")
    );
}

#[test]
fn disabled_trace_leaves_source_output_and_stderr_unchanged() {
    let fixture = Fixture::new();
    let plain = fixture.run(&["read", "lib.rs"], false, false);
    assert!(plain.status.success());
    assert!(plain.stderr.is_empty());
    let enabled = fixture.run(&["read", "lib.rs"], true, false);
    assert_eq!(plain.stdout, enabled.stdout);
    let telemetry = trace(&enabled);
    assert_eq!(telemetry["schema_version"], 1);
    assert_eq!(telemetry["command"], "read");
    assert_eq!(telemetry["counters"]["fingerprint_scans"], 0);
    assert_eq!(telemetry["counters"]["index_cache_misses"], 0);
    assert!(telemetry["total_elapsed_us"].as_u64().is_some());
    let diagnostic = telemetry.to_string();
    assert!(!diagnostic.contains("trace_fixture"));
    assert!(!diagnostic.contains("lib.rs"));
    assert!(!diagnostic.contains(fixture.root.path().to_string_lossy().as_ref()));
}

#[test]
fn warm_graph_reads_report_repeated_fingerprints_and_cache_reuse() {
    let fixture = Fixture::new();
    let first = fixture.run(&["search", "trace_fixture", ".", "--json"], true, false);
    let cold = trace(&first);
    let second = fixture.run(&["search", "trace_fixture", ".", "--json"], true, false);
    let warm = trace(&second);
    let receipt: Value = serde_json::from_slice(&second.stdout).unwrap();
    assert_eq!(receipt["context_receipt"]["freshness"], "current");
    assert!(cold["stages"]["refresh"]["calls"].as_u64().unwrap() >= 1);
    assert!(cold["counters"]["index_cache_misses"].as_u64().unwrap() >= 1);
    assert_eq!(warm["stages"]["refresh"]["calls"], 0);
    // Stage telemetry must remain valid even when an optimization eliminates
    // or consolidates setup work. Independent freshness observations below
    // are the safety contract, not a fixed number of helper invocations.
    for stage in [
        "root_resolve",
        "store_resolve",
        "store_compatibility",
        "manifest_load",
    ] {
        assert!(warm["stages"][stage]["calls"].as_u64().is_some());
        assert!(warm["stages"][stage]["elapsed_us"].as_u64().is_some());
    }
    assert_eq!(warm["counters"]["compatibility_store_opens"], 0);
    assert_eq!(warm["counters"]["fingerprint_scans"], 1);
    assert!(warm["counters"]["fingerprint_files"].as_u64().unwrap() >= 1);
    assert!(warm["counters"]["fingerprint_bytes"].as_u64().unwrap() >= 26);
    assert!(warm["counters"]["index_cache_hits"].as_u64().unwrap() >= 1);
    assert!(
        warm["timing_semantics"]
            .as_str()
            .unwrap()
            .contains("must not be summed")
    );

    let locate = fixture.run(
        &["locate", "--symbol", "trace_fixture", ".", "--json"],
        true,
        false,
    );
    let locate_trace = trace(&locate);
    assert_eq!(locate_trace["counters"]["fingerprint_scans"], 1);
}

#[test]
fn incompatible_markers_keep_engine_classification_and_recovery() {
    let fixture = Fixture::new();
    let first = fixture.run(&["search", "trace_fixture", ".", "--json"], true, false);
    trace(&first);
    let project = std::fs::read_dir(fixture.data.path().join("projects"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::write(project.join("store/version"), b"FJL\x02").unwrap();
    let repaired = fixture.run(&["search", "trace_fixture", ".", "--json"], true, false);
    let telemetry = trace(&repaired);
    assert_eq!(telemetry["counters"]["compatibility_store_opens"], 1);
    assert!(telemetry["stages"]["refresh"]["calls"].as_u64().unwrap() >= 1);
    let result: Value = serde_json::from_slice(&repaired.stdout).unwrap();
    assert_eq!(result["context_receipt"]["freshness"], "current");
    assert_eq!(
        result["context_receipt"]["refresh_cause"],
        "store_incompatible"
    );
    assert_eq!(
        std::fs::read(project.join("store/version")).unwrap()[..5],
        *b"ADNS\x01"
    );
}

#[test]
fn incompatible_pinned_store_is_never_wiped_for_recovery() {
    let fixture = Fixture::new();
    let store = fixture.data.path().join("shared-store");
    let args = ["search", "trace_fixture", ".", "--json"];
    trace(&fixture.run_with_store(&args, true, false, Some(&store)));
    std::fs::write(store.join("version"), b"FJL\x02").unwrap();
    std::fs::write(store.join("shared-sentinel"), b"preserve shared data").unwrap();
    let refused = fixture.run_with_store(&args, true, false, Some(&store));
    // A current search cache can still answer the read after recovery is
    // refused. The contract here is preservation and actionable diagnostics,
    // not that every snapshot/cache-backed read must fail.
    assert!(String::from_utf8_lossy(&refused.stderr).contains("pinned/shared"));
    assert_eq!(std::fs::read(store.join("version")).unwrap(), b"FJL\x02");
    assert_eq!(
        std::fs::read(store.join("shared-sentinel")).unwrap(),
        b"preserve shared data"
    );
}

#[test]
fn tracing_cannot_append_diagnostics_to_machine_errors() {
    let fixture = Fixture::new();
    let output = fixture.run(&["read", "missing.rs"], true, true);
    assert!(!output.status.success());
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "source_unavailable");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("aden_read_trace"));
}

#[test]
fn query_trace_attributes_resolution_and_graph_loading_without_evidence_text() {
    let fixture = Fixture::new();
    let args = [
        "query",
        "--from",
        "trace_fixture",
        "--depth",
        "1",
        "--edge-type",
        "Calls",
        "--format",
        "json",
    ];
    let plain = fixture.run(&args, false, false);
    assert!(
        plain.status.success(),
        "{}",
        String::from_utf8_lossy(&plain.stderr)
    );
    assert!(!String::from_utf8_lossy(&plain.stderr).contains("aden_read_trace"));
    let output = fixture.run(&args, true, false);
    let telemetry = trace(&output);
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["context_receipt"]["freshness"], "current");
    assert_eq!(result["items"].as_array().unwrap().len(), 1);
    for stage in ["anchor_resolve", "graph_load"] {
        assert_eq!(telemetry["stages"][stage]["calls"], 1);
        assert!(telemetry["stages"][stage]["elapsed_us"].as_u64().unwrap() > 0);
    }
    let diagnostic = telemetry.to_string();
    assert!(!diagnostic.contains("trace_fixture"));
    assert!(!diagnostic.contains("lib.rs"));
    assert!(!diagnostic.contains(fixture.root.path().to_string_lossy().as_ref()));
}
