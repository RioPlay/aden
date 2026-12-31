// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later
//! Focused positive & negative regression fixtures for Rust call-edge accuracy:
//! - External static type calls (`Vec::new`, `HashSet::new`) never hijack a
//!   same-file method (`Widget::new`).
//! - Generic impl calls (`Boxed::<i32>::new`) resolve to `Boxed<T>::new` while
//!   `Vec::<i32>::new` stays unlinked.
//! - Cross-crate `use path as Alias` calls (`use store_pkg::SqliteStorage as
//!   Storage; Storage::open_read_only_pinned_revision(...)`) resolve to the
//!   aliased crate across both fresh and incremental `gen`, while a same-name
//!   decoy in an unrelated crate stays unlinked.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn unique_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "aden-edge-accuracy-{label}-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn scaffold_files(label: &str, files: &[(&str, &str)]) -> (PathBuf, PathBuf) {
    let root = unique_dir(label);
    let project = root.join("project");
    let data = root.join("data");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    for (rel, body) in files {
        let p = project.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&p, body).unwrap();
    }
    (project, data)
}

fn run_gen(project: &Path, data: &Path) {
    let out = Command::new(env!("CARGO_BIN_EXE_aden"))
        .args(["gen", "."])
        .current_dir(project)
        .env("ADEN_DATA_DIR", data)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "aden gen failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn direct_call_backlinks(project: &Path, data: &Path, symbol: &str) -> BTreeSet<String> {
    let out = Command::new(env!("CARGO_BIN_EXE_aden"))
        .args([
            "query",
            "--backlinks",
            symbol,
            "--depth",
            "1",
            "--format",
            "json",
        ])
        .current_dir(project)
        .env("ADEN_DATA_DIR", data)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "aden query failed for {symbol}:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    val["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["depth"].as_u64() == Some(1))
        .filter(|item| {
            item["via_edge_types"]
                .as_array()
                .is_some_and(|edges| edges.iter().any(|e| e.as_str() == Some("Calls")))
        })
        .filter_map(|item| item["anchor"].as_str().map(str::to_string))
        .collect()
}

#[test]
fn external_type_static_calls_do_not_link_to_same_file_method() {
    let src = r#"
use std::collections::HashSet;

pub struct Widget;
impl Widget {
    pub fn new() -> Self {
        Widget
    }
}

pub fn make_widget() -> Widget {
    Widget::new()
}

pub fn uses_std() {
    let _v: Vec<i32> = Vec::new();
    let _s: HashSet<i32> = HashSet::new();
}
"#;
    let (project, data) = scaffold_files("std-static", &[("src/lib.rs", src)]);
    run_gen(&project, &data);

    let callers = direct_call_backlinks(&project, &data, "Widget::new");
    assert!(
        callers.iter().any(|a| a.ends_with("#make_widget")),
        "expected make_widget to call Widget::new; got {callers:?}"
    );
    assert!(
        !callers.iter().any(|a| a.ends_with("#uses_std")),
        "Vec::new / HashSet::new must NOT link to Widget::new; got {callers:?}"
    );
}

#[test]
fn generic_impl_static_call_resolves_to_generic_method() {
    let src = r#"
pub struct Boxed<T>(pub T);
impl<T> Boxed<T> {
    pub fn new(v: T) -> Self {
        Boxed(v)
    }
}

pub fn build_boxed() -> Boxed<i32> {
    Boxed::<i32>::new(42)
}

pub fn uses_vec() {
    let _v = Vec::<i32>::new();
}
"#;
    let (project, data) = scaffold_files("generic-static", &[("src/lib.rs", src)]);
    run_gen(&project, &data);

    let callers = direct_call_backlinks(&project, &data, "Boxed<T>::new");
    assert!(
        callers.iter().any(|a| a.ends_with("#build_boxed")),
        "expected build_boxed to call Boxed<T>::new; got {callers:?}"
    );
    assert!(
        !callers.iter().any(|a| a.ends_with("#uses_vec")),
        "Vec::<i32>::new must NOT link to Boxed<T>::new; got {callers:?}"
    );
}

#[test]
fn rust_use_alias_links_cross_crate_caller_and_rejects_same_name_decoy() {
    let store_toml = "[package]\nname = \"store-pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let store_rs = r#"
pub struct SqliteStorage;
impl SqliteStorage {
    pub fn open_read_only_pinned_revision(_path: &str, _rev: &str) -> Self {
        SqliteStorage
    }
}
"#;
    let decoy_toml = "[package]\nname = \"decoy-pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let decoy_rs = r#"
pub struct SqliteStorage;
impl SqliteStorage {
    pub fn open_read_only_pinned_revision(_path: &str, _rev: &str) -> Self {
        SqliteStorage
    }
}
"#;
    let graph_toml = "[package]\nname = \"graph-pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let graph_rs = r#"
use store_pkg::SqliteStorage as Storage;

pub fn open_store_with_revision(path: &str, rev: &str) -> Storage {
    Storage::open_read_only_pinned_revision(path, rev)
}
"#;
    let (project, data) = scaffold_files(
        "rust-use-alias",
        &[
            ("crates/store-pkg/Cargo.toml", store_toml),
            ("crates/store-pkg/src/lib.rs", store_rs),
            ("crates/decoy-pkg/Cargo.toml", decoy_toml),
            ("crates/decoy-pkg/src/lib.rs", decoy_rs),
            ("crates/graph-pkg/Cargo.toml", graph_toml),
            ("crates/graph-pkg/src/lib.rs", graph_rs),
        ],
    );

    // 1. Fresh index
    run_gen(&project, &data);
    let real_anchor = "aden://module/store-pkg/src#SqliteStorage::open_read_only_pinned_revision";
    let decoy_anchor = "aden://module/decoy-pkg/src#SqliteStorage::open_read_only_pinned_revision";

    let real_callers = direct_call_backlinks(&project, &data, real_anchor);
    assert!(
        real_callers
            .iter()
            .any(|a| a.ends_with("#open_store_with_revision")),
        "expected aliased caller to link to store-pkg; got {real_callers:?}"
    );
    let decoy_callers = direct_call_backlinks(&project, &data, decoy_anchor);
    assert!(
        decoy_callers.is_empty(),
        "same-name decoy in decoy-pkg must stay unlinked; got {decoy_callers:?}"
    );

    // 2. Incremental refresh after editing the caller file
    let updated_graph_rs = format!(
        "{graph_rs}\npub fn second_caller(p: &str, r: &str) -> Storage {{\n    Storage::open_read_only_pinned_revision(p, r)\n}}\n"
    );
    std::fs::write(
        project.join("crates/graph-pkg/src/lib.rs"),
        updated_graph_rs,
    )
    .unwrap();
    run_gen(&project, &data);

    let real_callers_after = direct_call_backlinks(&project, &data, real_anchor);
    assert!(
        real_callers_after
            .iter()
            .any(|a| a.ends_with("#open_store_with_revision"))
            && real_callers_after
                .iter()
                .any(|a| a.ends_with("#second_caller")),
        "expected both aliased callers after incremental gen; got {real_callers_after:?}"
    );
    let decoy_callers_after = direct_call_backlinks(&project, &data, decoy_anchor);
    assert!(
        decoy_callers_after.is_empty(),
        "decoy must stay unlinked after incremental gen; got {decoy_callers_after:?}"
    );
}

#[test]
fn rust_pub_type_alias_links_cross_crate_caller_and_rejects_decoy() {
    let store_toml = "[package]\nname = \"store-pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let store_lib = r#"
pub mod sqlite_store;
pub use sqlite_store::SqliteStorage;

pub type Storage = SqliteStorage;
"#;
    let store_sqlite = r#"
pub struct SqliteStorage;
impl SqliteStorage {
    pub fn open_read_only_pinned_revision(_path: &str, _rev: &str) -> Self {
        SqliteStorage
    }
}
"#;
    let decoy_toml = "[package]\nname = \"decoy-pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let decoy_rs = r#"
pub struct SqliteStorage;
impl SqliteStorage {
    pub fn open_read_only_pinned_revision(_path: &str, _rev: &str) -> Self {
        SqliteStorage
    }
}
"#;
    let graph_toml = "[package]\nname = \"graph-pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let graph_rs = r#"
use store_pkg::Storage;

pub fn open_via_bare_alias(path: &str, rev: &str) -> Storage {
    Storage::open_read_only_pinned_revision(path, rev)
}

pub fn open_via_qualified_alias(path: &str, rev: &str) -> store_pkg::Storage {
    store_pkg::Storage::open_read_only_pinned_revision(path, rev)
}
"#;
    let (project, data) = scaffold_files(
        "rust-pub-type-alias",
        &[
            ("crates/store-pkg/Cargo.toml", store_toml),
            ("crates/store-pkg/src/lib.rs", store_lib),
            ("crates/store-pkg/src/sqlite_store.rs", store_sqlite),
            ("crates/decoy-pkg/Cargo.toml", decoy_toml),
            ("crates/decoy-pkg/src/lib.rs", decoy_rs),
            ("crates/graph-pkg/Cargo.toml", graph_toml),
            ("crates/graph-pkg/src/lib.rs", graph_rs),
        ],
    );

    // 1. Fresh index
    run_gen(&project, &data);
    let real_anchor =
        "aden://module/store-pkg/src/sqlite_store.rs#SqliteStorage::open_read_only_pinned_revision";
    let decoy_anchor = "aden://module/decoy-pkg/src#SqliteStorage::open_read_only_pinned_revision";

    let real_callers = direct_call_backlinks(&project, &data, real_anchor);
    assert!(
        real_callers
            .iter()
            .any(|a| a.ends_with("#open_via_bare_alias"))
            && real_callers
                .iter()
                .any(|a| a.ends_with("#open_via_qualified_alias")),
        "expected both pub-type alias callers to link to store-pkg; got {real_callers:?}"
    );
    let decoy_callers = direct_call_backlinks(&project, &data, decoy_anchor);
    assert!(
        decoy_callers.is_empty(),
        "decoy SqliteStorage must stay unlinked; got {decoy_callers:?}"
    );

    // 2. Incremental refresh: edit only graph-pkg (store-pkg stays skipped in cache)
    let updated_graph_rs = format!(
        "{graph_rs}\npub fn third_caller(p: &str, r: &str) -> Storage {{\n    Storage::open_read_only_pinned_revision(p, r)\n}}\n"
    );
    std::fs::write(
        project.join("crates/graph-pkg/src/lib.rs"),
        updated_graph_rs,
    )
    .unwrap();
    run_gen(&project, &data);

    let real_callers_after = direct_call_backlinks(&project, &data, real_anchor);
    assert!(
        real_callers_after
            .iter()
            .any(|a| a.ends_with("#open_via_bare_alias"))
            && real_callers_after
                .iter()
                .any(|a| a.ends_with("#open_via_qualified_alias"))
            && real_callers_after
                .iter()
                .any(|a| a.ends_with("#third_caller")),
        "expected all three pub-type alias callers after incremental gen; got {real_callers_after:?}"
    );
    let decoy_callers_after = direct_call_backlinks(&project, &data, decoy_anchor);
    assert!(
        decoy_callers_after.is_empty(),
        "decoy must stay unlinked after incremental gen; got {decoy_callers_after:?}"
    );
}

#[test]
fn rust_chained_type_alias_resolves_and_ambiguous_bare_alias_stays_unlinked() {
    let a_toml = "[package]\nname = \"crate-a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let a_rs = r#"
pub struct Real;
impl Real {
    pub fn run() {}
}
pub type Middle = Real;
pub type Outer = Middle;
pub type SharedAlias = Real;
"#;
    let b_toml = "[package]\nname = \"crate-b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let b_rs = r#"
pub struct Other;
impl Other {
    pub fn run() {}
}
pub type SharedAlias = Other;
"#;
    let c_toml = "[package]\nname = \"crate-c\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let c_rs = r#"
pub fn call_chained() {
    Outer::run();
}
pub fn call_ambiguous() {
    SharedAlias::run();
}
"#;
    let (project, data) = scaffold_files(
        "rust-chained-ambiguous-type-alias",
        &[
            ("crates/crate-a/Cargo.toml", a_toml),
            ("crates/crate-a/src/lib.rs", a_rs),
            ("crates/crate-b/Cargo.toml", b_toml),
            ("crates/crate-b/src/lib.rs", b_rs),
            ("crates/crate-c/Cargo.toml", c_toml),
            ("crates/crate-c/src/lib.rs", c_rs),
        ],
    );
    run_gen(&project, &data);

    let real_callers =
        direct_call_backlinks(&project, &data, "aden://module/crate-a/src#Real::run");
    assert!(
        real_callers.iter().any(|a| a.ends_with("#call_chained")),
        "chained Outer -> Middle -> Real must resolve; got {real_callers:?}"
    );
    assert!(
        !real_callers.iter().any(|a| a.ends_with("#call_ambiguous")),
        "ambiguous bare SharedAlias must NOT guess crate-a; got {real_callers:?}"
    );
    let other_callers =
        direct_call_backlinks(&project, &data, "aden://module/crate-b/src#Other::run");
    assert!(
        !other_callers.iter().any(|a| a.ends_with("#call_ambiguous")),
        "ambiguous bare SharedAlias must NOT guess crate-b; got {other_callers:?}"
    );
}

#[test]
fn typescript_tsconfig_paths_and_barrel_reexports_link_unambiguous_callers_only() {
    let tsconfig_base = r#"{
  // Base config with JSONC comment and trailing comma
  "compilerOptions": {
    "baseUrl": ".",
    "paths": {
      "@/*": ["./src/*"],
      "~/*": ["./src/*"],
    },
  },
}
"#;
    let tsconfig = r#"{
  /* Child config inheriting paths from base */
  "extends": "./tsconfig.base.json",
  "compilerOptions": {
    "strict": true,
  },
}
"#;
    let (project, data) = scaffold_files(
        "ts-tsconfig-barrel",
        &[
            ("package.json", "{\"name\":\"ts-tsconfig-barrel\"}\n"),
            ("tsconfig.base.json", tsconfig_base),
            ("tsconfig.json", tsconfig),
            (
                "src/worker.ts",
                "export function runTask(): number { return 42; }\n",
            ),
            (
                "src/wild.ts",
                "export function wildTask(): number { return 7; }\n",
            ),
            (
                "src/ns.ts",
                "export function nsTask(): number { return 9; }\n",
            ),
            (
                "src/dup_a.ts",
                "export function collide(): number { return 1; }\n",
            ),
            (
                "src/dup_b.ts",
                "export function collide(): number { return 2; }\n",
            ),
            ("src/cycle_a.ts", "export * from './cycle_b';\n"),
            ("src/cycle_b.ts", "export * from './cycle_a';\n"),
            (
                "src/local_wins_decoy.ts",
                "export function shadowedByBarrel(): number { return 0; }\n",
            ),
            (
                "decoy/worker.ts",
                "export function runTask(): number { return -1; }\n",
            ),
            (
                "src/reexport.ts",
                "export { runTask as aliasedRun } from './worker';\n",
            ),
            (
                "src/index.ts",
                concat!(
                    "export { runTask } from './worker';\n",
                    "export { aliasedRun } from './reexport';\n",
                    "export * from './wild';\n",
                    "export * as ns from './ns';\n",
                    "export * from './dup_a';\n",
                    "export * from './dup_b';\n",
                    "export * from './cycle_a';\n",
                    "export * from './local_wins_decoy';\n",
                    "export type { runTask as typeOnlyTask } from '../decoy/worker';\n",
                    "export function shadowedByBarrel(): number { return 100; }\n",
                ),
            ),
            (
                "src/app.ts",
                concat!(
                    "import { runTask, aliasedRun, wildTask, ns, collide, shadowedByBarrel } from '@/index';\n",
                    "import { runTask as tildeRun } from '~/worker';\n",
                    "import { missingCycle } from '@/cycle_a';\n",
                    "\n",
                    "export function callViaBarrel(): number { return runTask(); }\n",
                    "export function callViaAliasedBarrel(): number { return aliasedRun(); }\n",
                    "export function callViaTildeAlias(): number { return tildeRun(); }\n",
                    "export function callViaWildcardBarrel(): number { return wildTask(); }\n",
                    "export function callViaNamespaceBarrel(): number { return ns.nsTask(); }\n",
                    "export function callViaAmbiguousWildcard(): number { return collide(); }\n",
                    "export function callViaCyclicWildcard(): number { return missingCycle(); }\n",
                    "export function callLocalWinsBarrel(): number { return shadowedByBarrel(); }\n",
                ),
            ),
        ],
    );
    run_gen(&project, &data);

    assert_eq!(
        direct_call_backlinks(
            &project,
            &data,
            "aden://module/project/src/worker.ts#runTask"
        ),
        BTreeSet::from([
            "aden://module/project/src/app.ts#callViaAliasedBarrel".to_string(),
            "aden://module/project/src/app.ts#callViaBarrel".to_string(),
            "aden://module/project/src/app.ts#callViaTildeAlias".to_string(),
        ]),
        "src/worker.ts#runTask callers mismatch"
    );
    assert_eq!(
        direct_call_backlinks(
            &project,
            &data,
            "aden://module/project/src/wild.ts#wildTask"
        ),
        BTreeSet::from(["aden://module/project/src/app.ts#callViaWildcardBarrel".to_string()]),
    );
    assert_eq!(
        direct_call_backlinks(&project, &data, "aden://module/project/src/ns.ts#nsTask"),
        BTreeSet::from(["aden://module/project/src/app.ts#callViaNamespaceBarrel".to_string()]),
    );
    assert_eq!(
        direct_call_backlinks(
            &project,
            &data,
            "aden://module/project/src/index.ts#shadowedByBarrel"
        ),
        BTreeSet::from(["aden://module/project/src/app.ts#callLocalWinsBarrel".to_string()]),
    );
    // Negative controls: decoys and ambiguous wildcard collisions must NOT link.
    for decoy in [
        "aden://module/project/decoy/worker.ts#runTask",
        "aden://module/project/src/dup_a.ts#collide",
        "aden://module/project/src/dup_b.ts#collide",
        "aden://module/project/src/local_wins_decoy.ts#shadowedByBarrel",
    ] {
        let callers = direct_call_backlinks(&project, &data, decoy);
        assert!(
            callers.is_empty(),
            "expected no callers for {decoy}; got {callers:?}"
        );
    }
}

fn query_backlinks_normal(project: &Path, data: &Path, symbol: &str) -> serde_json::Value {
    let out = Command::new(env!("CARGO_BIN_EXE_aden"))
        .args([
            "query",
            "--backlinks",
            symbol,
            "--edge-type",
            "Calls",
            "--depth",
            "1",
            "--format",
            "json",
        ])
        .current_dir(project)
        .env("ADEN_DATA_DIR", data)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "normal aden query failed for {symbol}:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn extract_callers(json: &serde_json::Value) -> BTreeSet<String> {
    json["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["depth"].as_u64() == Some(1))
        .filter_map(|item| item["anchor"].as_str().map(str::to_string))
        .collect()
}

#[test]
fn typescript_tsconfig_only_edit_refreshes_callers_and_stays_stable_when_unchanged() {
    let tsconfig_v1 = r#"{
  "compilerOptions": {
    "baseUrl": ".",
    "paths": {
      "@lib/*": ["src/v1/*"]
    }
  }
}
"#;
    let tsconfig_v2 = r#"{
  "compilerOptions": {
    "baseUrl": ".",
    "paths": {
      "@lib/*": ["src/v2/*"]
    }
  }
}
"#;
    let (project, data) = scaffold_files(
        "ts-tsconfig-refresh",
        &[
            ("package.json", "{\"name\":\"ts-tsconfig-refresh\"}\n"),
            ("tsconfig.json", tsconfig_v1),
            (
                "src/v1/helper.ts",
                "export function compute(): number { return 1; }\n",
            ),
            (
                "src/v2/helper.ts",
                "export function compute(): number { return 2; }\n",
            ),
            (
                "src/app.ts",
                "import { compute } from '@lib/helper';\nexport function runApp(): number { return compute(); }\n",
            ),
        ],
    );
    run_gen(&project, &data);

    let v1_anchor = "aden://module/project/src/v1/helper.ts#compute";
    let v2_anchor = "aden://module/project/src/v2/helper.ts#compute";
    let app_anchor = "aden://module/project/src/app.ts#runApp";

    // 1. Old alias resolves before edit.
    let before_v1 = query_backlinks_normal(&project, &data, v1_anchor);
    assert_eq!(before_v1["freshness"], "current");
    assert_eq!(before_v1["context_receipt"]["refresh_cause"], "none");
    assert_eq!(
        extract_callers(&before_v1),
        BTreeSet::from([app_anchor.to_string()])
    );
    let before_v2 = query_backlinks_normal(&project, &data, v2_anchor);
    assert!(extract_callers(&before_v2).is_empty());
    let rev_before = before_v1["context_receipt"]["graph_revision"]
        .as_str()
        .unwrap()
        .to_string();

    // 2. Config-only edit (no TS source touched, no manual `aden gen`):
    //    normal CLI lookup detects staleness, refreshes, links v2, and clears v1.
    std::fs::write(project.join("tsconfig.json"), tsconfig_v2).unwrap();

    let after_v2 = query_backlinks_normal(&project, &data, v2_anchor);
    assert_eq!(after_v2["freshness"], "current");
    assert_eq!(after_v2["index_stale"], false);
    assert_eq!(
        after_v2["context_receipt"]["refresh_cause"],
        "source_changed"
    );
    assert_eq!(
        extract_callers(&after_v2),
        BTreeSet::from([app_anchor.to_string()]),
        "config-only edit must link new alias target"
    );
    let rev_after = after_v2["context_receipt"]["graph_revision"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(rev_before, rev_after);

    let after_v1 = query_backlinks_normal(&project, &data, v1_anchor);
    assert_eq!(after_v1["freshness"], "current");
    assert_eq!(after_v1["context_receipt"]["refresh_cause"], "none");
    assert!(
        extract_callers(&after_v1).is_empty(),
        "old alias target must not retain stale caller edge"
    );

    // 3. Unchanged config stays stable: subsequent lookup does not refresh,
    //    and explicit `aden gen` skips all unchanged files.
    let stable_v2 = query_backlinks_normal(&project, &data, v2_anchor);
    assert_eq!(stable_v2["freshness"], "current");
    assert_eq!(stable_v2["context_receipt"]["refresh_cause"], "none");
    assert_eq!(
        stable_v2["context_receipt"]["graph_revision"].as_str(),
        Some(rev_after.as_str())
    );

    let noop_gen = Command::new(env!("CARGO_BIN_EXE_aden"))
        .args(["gen", "."])
        .current_dir(&project)
        .env("ADEN_DATA_DIR", &data)
        .output()
        .unwrap();
    assert!(noop_gen.status.success());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&noop_gen.stdout),
        String::from_utf8_lossy(&noop_gen.stderr)
    );
    assert!(
        combined.contains("Stored 0 contracts."),
        "unchanged config must not force re-index; output:\n{combined}"
    );
}
