// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::path::Path;

use crate::util::find_project_root;

fn coverage_summary(root: &Path) -> serde_json::Value {
    let (cache, _) =
        crate::util::load_gen_cache(&aden_paths::gen_cache_file(root)).unwrap_or_default();
    let mut dispositions = serde_json::Map::new();
    dispositions.insert("indexed".into(), serde_json::json!(cache.entries.len()));
    for entry in cache.dispositions.values() {
        let key = match entry.disposition {
            aden_core::filter::FileDisposition::Indexed => "indexed",
            aden_core::filter::FileDisposition::Ignored => "ignored",
            aden_core::filter::FileDisposition::Redacted => "redacted",
            aden_core::filter::FileDisposition::SecretPath => "secret_path",
            aden_core::filter::FileDisposition::SecretContent => "secret_content",
            aden_core::filter::FileDisposition::Unsupported => "unsupported",
            aden_core::filter::FileDisposition::InvalidEncoding => "invalid_encoding",
            aden_core::filter::FileDisposition::ParseFailed => "parse_failed",
            aden_core::filter::FileDisposition::IoFailed => "io_failed",
        };
        let count = dispositions
            .entry(key)
            .or_insert_with(|| serde_json::json!(0));
        *count = serde_json::json!(count.as_u64().unwrap_or(0) + 1);
    }
    serde_json::Value::Object(dispositions)
}

/// `aden status`: a quick health + orphan snapshot. Health is the share of
/// distinct anchors not classified as actionable orphans; expected metadata
/// orphans are excluded by the same classifier used by `check`.
/// Honors the global `-j/--json` flag.
pub fn cmd_status(path: &Path, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let root = find_project_root(path);
    let aden_path = root.join(".aden");
    let store_path = aden_paths::store_dir(&root);
    let lock_path = aden_paths::store_lock_file(&root);
    let snapshot_path = aden_paths::graph_snapshot_file(&root);
    let lock_state = aden_core::lock::inspect_lock(&lock_path);
    let store_writer_state = match lock_state {
        aden_core::lock::LockState::Missing => "none",
        aden_core::lock::LockState::Active(_) => "active",
        aden_core::lock::LockState::Stale(_) => "stale",
        aden_core::lock::LockState::Malformed => "malformed",
        aden_core::lock::LockState::Unreadable(_) => "unreadable",
    };
    let store_writer = match lock_state {
        aden_core::lock::LockState::Active(holder) | aden_core::lock::LockState::Stale(holder) => {
            Some(serde_json::json!({
                "pid": holder.pid,
                "held_secs": std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_secs().saturating_sub(holder.acquired_secs))
                    .unwrap_or(0),
            }))
        }
        aden_core::lock::LockState::Missing
        | aden_core::lock::LockState::Malformed
        | aden_core::lock::LockState::Unreadable(_) => None,
    };
    let coverage = coverage_summary(&root);
    let indexed = snapshot_path.is_file() || aden_paths::gen_cache_file(&root).is_file();

    // Load once for both the shared health formula and orphan breakdown. On a
    // failed graph load, preserve the existing health and orphan fallbacks.
    let (health, expected_n, actionable) =
        match aden_graph::cache::build_from_directory_cached(&root) {
            Ok(graph) => {
                let (expected, actionable) = crate::util::classify_orphans(&graph);
                let health = crate::util::health_score_from_counts(
                    graph.anchor_to_index.len(),
                    actionable.len(),
                );
                (health, expected.len(), actionable)
            }
            Err(_) => (0.0, 0, Vec::new()),
        };
    let health_pct = (health * 100.0).round() as i32;

    // Machine-readable for the global `-j/--json` flag (MCP Phase 2B envelope).
    if json {
        let ok = indexed && health >= 0.8 && actionable.is_empty();
        let top_issues: Vec<String> = actionable
            .iter()
            .take(20)
            .map(|a| format!("orphan: {a}"))
            .collect();
        let policy = aden_policy::audit_policy(&root);
        let mut outcome = crate::commands::outcome::OutcomeEnvelope::evaluated(
            if health < 0.8 { 1 } else { 0 },
            actionable.len() + policy.violations.len(),
            if health < 0.8 { "unhealthy" } else { "healthy" },
            crate::commands::outcome::policy_label(policy.violations.len(), policy.unwired),
            "not_evaluated",
        );
        if !indexed {
            outcome.graph_health = "not_evaluated";
            outcome.complete = false;
            outcome.outcome = crate::commands::outcome::Outcome::Incomplete;
        }
        let env = serde_json::json!({
            "ok": ok,
            "counts": {
                "errors": if health < 0.8 { 1usize } else { 0usize },
                "warnings": actionable.len(),
                "info": expected_n,
            },
            "top_issues": top_issues,
            "truncated": actionable.len() > 20,
            "path": path.display().to_string(),
            "aden_dir": aden_path.display().to_string(),
            "aden_dir_exists": aden_path.is_dir(),
            "project_footprint": if aden_path.is_dir() { "opt_in" } else { "none" },
            "store": store_path.display().to_string(),
            "store_writer": store_writer,
            "store_writer_state": store_writer_state,
            "read_snapshot": snapshot_path
                .is_file()
                .then(|| snapshot_path.display().to_string()),
            "health_score": indexed.then_some(health),
            "health": indexed.then_some(health_pct),
            "orphans": {
                "expected": expected_n,
                "actionable_count": actionable.len(),
            },
            "policy_mode": policy.mode,
            "policy_violations": policy.violations,
            "coverage": coverage,
            "result": outcome,
        });
        println!("{}", serde_json::to_string(&env)?);
        return Ok(());
    }

    println!("Aden Status: {}", path.display());
    if !indexed {
        println!(
            "No graph indexed yet. Run `aden tree --human --symbols` in the project to build it."
        );
    }
    if aden_path.is_dir() {
        println!("Optional project state: {}", aden_path.display());
    } else {
        println!("Project footprint: none");
    }
    println!("Per-user store: {}", store_path.display());
    println!("Coverage: {}", coverage);
    match lock_state {
        aden_core::lock::LockState::Missing => {}
        aden_core::lock::LockState::Active(holder) => println!(
            "Store writer: active ({})",
            aden_core::lock::describe_holder(holder)
        ),
        aden_core::lock::LockState::Stale(holder) => println!(
            "Store writer: stale ({})",
            aden_core::lock::describe_holder(holder)
        ),
        aden_core::lock::LockState::Malformed | aden_core::lock::LockState::Unreadable(_) => {
            println!(
                "Store writer: unknown ({})",
                aden_core::lock::describe_lock_state(lock_state)
            )
        }
    }
    if snapshot_path.is_file() {
        println!("Read snapshot: {}", snapshot_path.display());
    }
    if !indexed {
        return Ok(());
    }
    let emoji = if health >= 0.95 {
        "✅"
    } else if health >= 0.8 {
        "⚠️"
    } else {
        "❌"
    };
    println!("{} Health: {}/100", emoji, health_pct);

    if actionable.is_empty() {
        if expected_n == 0 {
            println!("✅ No orphan documents");
        } else {
            println!(
                "✅ No actionable orphans ({} expected metadata doc(s), which is normal)",
                expected_n
            );
        }
    } else {
        println!(
            "⚠️ {} actionable orphan document(s) (run 'aden heal . --gc' to remove if deleted)",
            actionable.len()
        );
        if expected_n > 0 {
            println!("   (plus {} expected metadata doc(s) — normal)", expected_n);
        }
    }

    Ok(())
}
