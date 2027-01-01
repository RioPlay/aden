// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later
//! Focused positive and negative regression fixtures for call-edge accuracy:
//! - External static type calls (`Vec::new`, `HashSet::new`) never hijack a
//!   same-file method (`Widget::new`).
//! - Generic impl calls (`Boxed::<i32>::new`) resolve to `Boxed<T>::new` while
//!   `Vec::<i32>::new` stays unlinked.
//! - Cross-crate `use path as Alias` calls (`use store_pkg::SqliteStorage as
//!   Storage; Storage::open_read_only_pinned_revision(...)`) resolve to the
//!   aliased crate across both fresh and incremental `gen`, while a same-name
//!   decoy in an unrelated crate stays unlinked.
//! - Python from-imports link through an unambiguous defining module and
//!   respect parameters that shadow the imported names.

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

fn query_backlinks(project: &Path, data: &Path, symbol: &str) -> serde_json::Value {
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
        .env("ADEN_SKIP_AUTO_GEN", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "aden query failed for {symbol}:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn direct_call_backlinks(project: &Path, data: &Path, symbol: &str) -> BTreeSet<String> {
    let val = query_backlinks(project, data, symbol);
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
fn python_from_import_links_only_unshadowed_callers_to_unique_modules() {
    let (project, data) = scaffold_files(
        "python-from-import",
        &[
            ("pyproject.toml", "[project]\nname = 'alias-fixture'\n"),
            ("helpers.py", "def target(): pass\n"),
            ("decoy.py", "def target(): pass\ndef run(): pass\n"),
            ("overlap.py", "def choose(): pass\n"),
            ("overlap/__init__.py", "def choose(): pass\n"),
            (
                "app.py",
                "from helpers import target as run\n\
                 from helpers import target\n\
                 from overlap import choose\n\n\
                 def first(): return run()\n\
                 def shadowed_alias(run): return run()\n\
                 def sibling(): return run()\n\
                 def plain(): return target()\n\
                 def shadowed_plain(target): return target()\n\
                 def ambiguous(): return choose()\n",
            ),
            (
                "rebound.py",
                "from helpers import target as run\n\
                 from decoy import target as run\n\
                 def rebound(): return run()\n",
            ),
            (
                "conditional.py",
                concat!(
                    "from helpers import target as run\n",
                    "if enabled:\n    from decoy import target as run\n",
                    "def conditional(): return run()\n",
                ),
            ),
        ],
    );
    run_gen(&project, &data);

    let real = direct_call_backlinks(&project, &data, "aden://module/project/helpers.py#target");
    assert_eq!(
        real,
        BTreeSet::from([
            "aden://module/project/app.py#first".to_string(),
            "aden://module/project/app.py#sibling".to_string(),
            "aden://module/project/app.py#plain".to_string(),
        ]),
    );
    for decoy in ["target", "run"] {
        let anchor = format!("aden://module/project/decoy.py#{decoy}");
        assert!(direct_call_backlinks(&project, &data, &anchor).is_empty());
    }
    for file in ["overlap.py", "overlap"] {
        let anchor = format!("aden://module/project/{file}#choose");
        assert!(direct_call_backlinks(&project, &data, &anchor).is_empty());
    }
}

#[test]
fn python_relative_from_imports_link_inside_the_callers_package() {
    let (project, data) = scaffold_files(
        "python-relative-from-import",
        &[
            ("pyproject.toml", "[project]\nname = 'relative-fixture'\n"),
            ("helpers.py", "def target(): pass\n"),
            ("src/pkg.py", "def package_target(): pass\n"),
            (
                "src/pkg/__init__.py",
                "from .helpers import target\n\
                 def package_target(): pass\n\
                 def from_initializer(): return target()\n",
            ),
            ("src/pkg/helpers.py", "def target(): pass\n"),
            (
                "src/pkg/app.py",
                concat!(
                    "from .helpers import target as run\n",
                    "from . import package_target\n",
                    "def sibling(): return run()\n",
                    "def shadowed_parameter(run): return run()\n",
                    "def shadowed_local():\n    run = lambda: None\n    return run()\n",
                    "def from_package(): return package_target()\n",
                ),
            ),
            ("src/pkg/nested/__init__.py", ""),
            (
                "src/pkg/nested/app.py",
                "from ..helpers import target\ndef parent(): return target()\n",
            ),
        ],
    );
    run_gen(&project, &data);

    assert_eq!(
        direct_call_backlinks(
            &project,
            &data,
            "aden://module/project/src/pkg/helpers.py#target"
        ),
        BTreeSet::from([
            "aden://module/project/src/pkg#from_initializer".to_string(),
            "aden://module/project/src/pkg/app.py#sibling".to_string(),
            "aden://module/project/src/pkg/nested/app.py#parent".to_string(),
        ]),
    );
    assert_eq!(
        direct_call_backlinks(
            &project,
            &data,
            "aden://module/project/src/pkg#package_target"
        ),
        BTreeSet::from(["aden://module/project/src/pkg/app.py#from_package".to_string()]),
    );
    for anchor in [
        "aden://module/project/helpers.py#target",
        "aden://module/project/src/pkg.py#package_target",
    ] {
        assert!(direct_call_backlinks(&project, &data, anchor).is_empty());
    }
}

fn check_python_import_root_change(
    initial_config: &str,
    updated_config: &str,
    original: &str,
    updated: &str,
) {
    let original_helpers = format!("{original}/helpers.py");
    let updated_helpers = format!("{updated}/helpers.py");
    let app = format!("{original}/app.py");
    let (project, data) = scaffold_files(
        "python-import-root",
        &[
            ("pyproject.toml", initial_config),
            (&original_helpers, "def target(): pass\n"),
            (&updated_helpers, "def target(): pass\n"),
            ("decoy/helpers.py", "def target(): pass\n"),
            (
                &app,
                "from pkg.helpers import target as absolute\n\
                 from .helpers import target as relative\n\
                 def use_absolute(): return absolute()\n\
                 def use_relative(): return relative()\n\
                 def shadowed(absolute): return absolute()\n",
            ),
        ],
    );
    let abs_caller = format!("aden://module/project/{app}#use_absolute");
    let rel_caller = format!("aden://module/project/{app}#use_relative");
    let original_anchor = format!("aden://module/project/{original_helpers}#target");
    let updated_anchor = format!("aden://module/project/{updated_helpers}#target");
    let decoy = "aden://module/project/decoy/helpers.py#target";

    let git = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&project)
        .output()
        .unwrap();
    assert!(
        git.status.success(),
        "{}",
        String::from_utf8_lossy(&git.stderr)
    );
    run_gen(&project, &data);
    assert_eq!(
        direct_call_backlinks(&project, &data, &original_anchor),
        BTreeSet::from([abs_caller.clone(), rel_caller.clone()]),
    );
    assert!(direct_call_backlinks(&project, &data, &updated_anchor).is_empty());
    assert!(direct_call_backlinks(&project, &data, decoy).is_empty());

    // Both targets and the calling file stay byte-for-byte identical.
    let config = std::fs::OpenOptions::new()
        .write(true)
        .open(project.join("pyproject.toml"))
        .unwrap();
    let original_mtime = config.metadata().unwrap().modified().unwrap();
    std::fs::write(project.join("pyproject.toml"), updated_config).unwrap();
    config.set_modified(original_mtime).unwrap();
    assert_eq!(
        query_backlinks(&project, &data, &original_anchor)["freshness"],
        "lagging",
    );
    run_gen(&project, &data);
    assert_eq!(
        query_backlinks(&project, &data, &original_anchor)["freshness"],
        "current",
    );
    assert_eq!(
        direct_call_backlinks(&project, &data, &original_anchor),
        BTreeSet::from([rel_caller]),
    );
    assert_eq!(
        direct_call_backlinks(&project, &data, &updated_anchor),
        BTreeSet::from([abs_caller]),
    );
    assert!(direct_call_backlinks(&project, &data, decoy).is_empty());
}

#[test]
fn python_src_layout_relinks_when_the_search_root_changes() {
    check_python_import_root_change(
        "[project]\nname = 'src-layout'\n",
        "[tool.setuptools.packages.find]\nwhere = ['alt']\n",
        "src/pkg",
        "alt/pkg",
    );
}

#[test]
fn python_package_dir_mapping_relinks_when_a_named_package_moves() {
    check_python_import_root_change(
        "[tool.setuptools.package-dir]\n'' = 'src'\npkg = 'lib/old'\n",
        "[tool.setuptools.package-dir]\n'' = 'src'\npkg = 'lib/new'\n",
        "lib/old",
        "lib/new",
    );
}

#[test]
fn python_imports_deduplicate_bindings_and_follow_static_reexports() {
    let (project, data) = scaffold_files(
        "python-reexports",
        &[
            ("pyproject.toml", "[project]\nname = 'reexports'\n"),
            (
                "pkg/__init__.py",
                concat!(
                    "from __future__ import annotations\n",
                    "from .helpers import (\n    target as public,  # * is documentation\n)\n",
                    "import logging\n",
                    "def other(): pass\n",
                    "log = logging.getLogger(__name__)\n",
                    "log.addHandler(logging.NullHandler())\n",
                    "MAJOR, MINOR = 1, 0\n",
                    "if TYPE_CHECKING:\n    from typing import Any\n",
                    "__author__ = 'example'\n",
                    "__all__ = ['public']\n",
                    "__version__ = '1.0'\n",
                ),
            ),
            (
                "pkg/helpers.py",
                "def target(): pass\ndef alternate(): pass\n",
            ),
            ("decoy.py", "def missing(): pass\n"),
            (
                "pkg/app.py",
                concat!(
                    "from pkg import public\n",
                    "from .absent import missing\n",
                    "def first():\n    from pkg.helpers import target\n    return target()\n",
                    "def second():\n    from pkg.helpers import target\n    return target()\n",
                    "def reexport(): return public()\n",
                    "def unresolved(): return missing()\n",
                ),
            ),
            (
                "pkg/retry.py",
                concat!(
                    "try:\n    from pkg.helpers import target\n",
                    "except ImportError:\n    from pkg.helpers import target\n",
                    "def call_after_retry(): return target()\n",
                ),
            ),
        ],
    );
    let target = "aden://module/project/pkg/helpers.py#target";
    let alternate = "aden://module/project/pkg/helpers.py#alternate";
    let via_reexport = "aden://module/project/pkg/app.py#reexport".to_owned();
    let repeated = BTreeSet::from([
        "aden://module/project/pkg/app.py#first".to_owned(),
        "aden://module/project/pkg/app.py#second".to_owned(),
        "aden://module/project/pkg/retry.py#call_after_retry".to_owned(),
    ]);
    run_gen(&project, &data);
    let mut initial = repeated.clone();
    initial.insert(via_reexport.clone());
    assert_eq!(direct_call_backlinks(&project, &data, target), initial);
    assert!(direct_call_backlinks(&project, &data, alternate).is_empty());
    assert!(
        direct_call_backlinks(&project, &data, "aden://module/project/decoy.py#missing").is_empty()
    );

    std::fs::write(
        project.join("pkg/__init__.py"),
        "from .helpers import alternate as public\n",
    )
    .unwrap();
    run_gen(&project, &data);
    assert_eq!(direct_call_backlinks(&project, &data, target), repeated);
    assert_eq!(
        direct_call_backlinks(&project, &data, alternate),
        BTreeSet::from([via_reexport]),
    );
    std::fs::write(
        project.join("pkg/__init__.py"),
        "import sys\nfrom .helpers import alternate as public\nsys.modules[__name__].__dict__.update(public=None)\n",
    )
    .unwrap();
    run_gen(&project, &data);
    assert!(direct_call_backlinks(&project, &data, alternate).is_empty());
}

#[test]
fn python_explicit_uv_and_hatch_roots_take_precedence_over_stale_src() {
    for (backend, layout) in [
        ("uv_build", "[tool.uv.build-backend]\nmodule-root = 'lib'\n"),
        (
            "hatchling.build",
            "[tool.hatch.build.targets.wheel]\npackages = ['lib/pkg']\n",
        ),
        (
            "hatchling.build",
            "[tool.hatch.build.targets.wheel]\nonly-include = ['lib/pkg']\nsources = ['lib']\n",
        ),
    ] {
        let config = format!("[build-system]\nbuild-backend = '{backend}'\n");
        let (project, data) = scaffold_files(
            backend,
            &[
                ("pyproject.toml", &config),
                ("lib/pkg/helpers.py", "def target(): pass\n"),
                ("src/pkg/helpers.py", "def target(): pass\n"),
                (
                    "app.py",
                    "from pkg.helpers import target\ndef entry(): return target()\n",
                ),
            ],
        );
        let caller = BTreeSet::from(["aden://module/project/app.py#entry".to_owned()]);
        let src = "aden://module/project/src/pkg/helpers.py#target";
        let lib = "aden://module/project/lib/pkg/helpers.py#target";
        run_gen(&project, &data);
        assert_eq!(direct_call_backlinks(&project, &data, src), caller);
        assert!(direct_call_backlinks(&project, &data, lib).is_empty());

        std::fs::write(project.join("pyproject.toml"), config + layout).unwrap();
        run_gen(&project, &data);
        assert_eq!(direct_call_backlinks(&project, &data, lib), caller);
        assert!(direct_call_backlinks(&project, &data, src).is_empty());
    }
}

#[test]
fn python_root_imports_ignore_an_unrelated_src_directory() {
    let (project, data) = scaffold_files(
        "python-flat-project",
        &[
            ("package.json", "{}"),
            ("src/lib.rs", "pub fn other_language() {}"),
            ("__init__.py", ""),
            ("helpers.py", "def target(): pass\n"),
            (
                "app.py",
                concat!(
                    "from helpers import target as absolute\n",
                    "from .helpers import target as relative\n",
                    "def root_absolute(): return absolute()\n",
                    "def root_relative(): return relative()\n",
                ),
            ),
        ],
    );
    run_gen(&project, &data);
    assert_eq!(
        direct_call_backlinks(&project, &data, "aden://module/project/helpers.py#target"),
        BTreeSet::from([
            "aden://module/project/app.py#root_absolute".to_owned(),
            "aden://module/project/app.py#root_relative".to_owned(),
        ]),
    );
}

#[test]
fn python_hatch_poetry_and_legacy_setup_import_roots_link_exactly() {
    for (label, config_file, config) in [
        (
            "hatch",
            "pyproject.toml",
            "[build-system]\nbuild-backend = 'hatchling.build'\n",
        ),
        (
            "uv",
            "pyproject.toml",
            "[build-system]\nbuild-backend = 'uv_build'\n",
        ),
        (
            "poetry-inferred",
            "pyproject.toml",
            "[build-system]\nbuild-backend = 'poetry.core.masonry.api'\n",
        ),
        (
            "flit",
            "pyproject.toml",
            "[build-system]\nbuild-backend = 'flit_core.buildapi'\n",
        ),
        (
            "poetry",
            "pyproject.toml",
            "[tool.poetry]\npackages = [{include = 'pkg', from = 'src'}]\n",
        ),
        (
            "legacy-setup",
            "setup.py",
            "from setuptools import setup\nsetup(package_dir={'': 'src'})\n",
        ),
    ] {
        let decoy_file = if matches!(label, "poetry" | "legacy-setup") {
            "pkg/helpers.py"
        } else {
            "decoy.py"
        };
        let decoy = format!("aden://module/project/{decoy_file}#target");
        let (project, data) = scaffold_files(
            label,
            &[
                (config_file, config),
                ("src/pkg/helpers.py", "def target(): pass\n"),
                (decoy_file, "def target(): pass\n"),
                (
                    "app.py",
                    "from pkg.helpers import target\ndef entry(): return target()\n",
                ),
            ],
        );
        run_gen(&project, &data);
        assert_eq!(
            direct_call_backlinks(
                &project,
                &data,
                "aden://module/project/src/pkg/helpers.py#target"
            ),
            BTreeSet::from(["aden://module/project/app.py#entry".to_owned()]),
            "{label}",
        );
        assert!(
            direct_call_backlinks(&project, &data, &decoy).is_empty(),
            "{label}"
        );
        if label == "legacy-setup" {
            std::fs::write(
                project.join(config_file),
                "from setuptools import setup\nsetup(package_dir={'': '.'})\n",
            )
            .unwrap();
            run_gen(&project, &data);
            assert!(
                direct_call_backlinks(
                    &project,
                    &data,
                    "aden://module/project/src/pkg/helpers.py#target"
                )
                .is_empty()
            );
            assert_eq!(
                direct_call_backlinks(
                    &project,
                    &data,
                    "aden://module/project/pkg/helpers.py#target"
                ),
                BTreeSet::from(["aden://module/project/app.py#entry".to_owned()]),
            );
        }
    }
}

#[test]
fn python_scripts_link_sibling_imports_before_same_name_root_modules() {
    let (project, data) = scaffold_files(
        "python-script",
        &[
            ("pyproject.toml", "[project]\nname = 'fixture'\n"),
            ("scripts/helpers.py", "def target(): pass\n"),
            ("helpers.py", "def target(): pass\n"),
            ("a/scripts/helpers.py", "def target(): pass\n"),
            (
                "a/scripts/app.py",
                "from helpers import target\ndef nested(): return target()\n",
            ),
            ("tools/helpers.py", "def target(): pass\n"),
            ("tools/local.py", "def lone(): pass\n"),
            (
                "tools/app.py",
                "from helpers import target\nfrom local import lone\ndef tool(): return target()\ndef use_lone(): return lone()\n",
            ),
            (
                "scripts/app.py",
                "from helpers import target\ndef entry(): return target()\n",
            ),
        ],
    );
    run_gen(&project, &data);
    assert_eq!(
        direct_call_backlinks(
            &project,
            &data,
            "aden://module/project/scripts/helpers.py#target"
        ),
        BTreeSet::from(["aden://module/project/scripts/app.py#entry".to_owned()]),
    );
    assert!(
        direct_call_backlinks(&project, &data, "aden://module/project/helpers.py#target")
            .is_empty()
    );
    for path in ["a/scripts", "tools"] {
        let anchor = format!("aden://module/project/{path}/helpers.py#target");
        assert!(direct_call_backlinks(&project, &data, &anchor).is_empty());
    }
    assert_eq!(
        direct_call_backlinks(&project, &data, "aden://module/project/tools/local.py#lone"),
        BTreeSet::from(["aden://module/project/tools/app.py#use_lone".to_owned()]),
    );
}

#[test]
fn python_inferred_src_resolves_each_module_and_rejects_duplicate_locations() {
    let (project, data) = scaffold_files(
        "python-inferred-src",
        &[
            ("pyproject.toml", "[project]\nname = 'fixture'\n"),
            ("src/tool.py", "def tool(): pass\n"),
            ("pkg/helpers.py", "def target(): pass\n"),
            ("tests/helpers.py", "def target(): pass\n"),
            (
                "tests/test_a.py",
                "from tests.helpers import target\ndef use_test_helper(): return target()\n",
            ),
            (
                "app.py",
                "from pkg.helpers import target\ndef use_flat_helper(): return target()\n",
            ),
            ("decoy.py", "def target(): pass\n"),
        ],
    );
    let flat = "aden://module/project/pkg/helpers.py#target";
    let tests = "aden://module/project/tests/helpers.py#target";
    run_gen(&project, &data);
    assert_eq!(
        direct_call_backlinks(&project, &data, flat),
        BTreeSet::from(["aden://module/project/app.py#use_flat_helper".to_owned()]),
    );
    let test_caller =
        BTreeSet::from(["aden://module/project/tests/test_a.py#use_test_helper".to_owned()]);
    assert_eq!(direct_call_backlinks(&project, &data, tests), test_caller);
    assert!(
        direct_call_backlinks(&project, &data, "aden://module/project/decoy.py#target").is_empty()
    );

    let competing = project.join("src/pkg/helpers.py");
    std::fs::create_dir_all(competing.parent().unwrap()).unwrap();
    std::fs::write(competing, "def target(): pass\n").unwrap();
    run_gen(&project, &data);
    assert!(direct_call_backlinks(&project, &data, flat).is_empty());
    assert!(
        direct_call_backlinks(
            &project,
            &data,
            "aden://module/project/src/pkg/helpers.py#target"
        )
        .is_empty()
    );
    assert_eq!(direct_call_backlinks(&project, &data, tests), test_caller);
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
fn typescript_const_function_alias_links_only_immutable_in_scope_same_file_callers() {
    let worker_ts = r#"
export function runTask(): number {
    return 42;
}

export function run(): number {
    return 0;
}

const topRun = runTask;

const earlyConstRun = constTask;
export const constTask = (): number => 7;
const lateConstRun = constTask;

export function direct(): number {
    return runTask();
}

export function directDecoyRun(): number {
    return run();
}

export function viaAlias(): number {
    const run = runTask;
    return run();
}

export function viaTopLevelAlias(): number {
    return topRun();
}

export function viaConstArrowAlias(): number {
    const run = constTask;
    return run();
}

export function viaLateTopLevelConstAlias(): number {
    return lateConstRun();
}

export function shadowedParam(runTask: () => number): number {
    return runTask();
}

export function mutableLetAlias(): number {
    let run = runTask;
    return run();
}

export function mutableVarAlias(): number {
    var run = runTask;
    return run();
}

export function chainedAlias(): number {
    const first = runTask;
    const second = first;
    return second();
}

export function callBeforeAlias(): number {
    const out = run();
    const run = runTask;
    return out;
}

export function shadowedAliasBlock(other: () => number): number {
    const run = runTask;
    {
        const run = other;
        run();
    }
    return 0;
}

export function shadowedTargetParam(runTask: () => number): number {
    const run = runTask;
    return run();
}

export function shadowedTargetLater(): number {
    const run = runTask;
    const runTask = (): number => 1;
    return run();
}

export function earlyTopLevelConstAlias(): number {
    return earlyConstRun();
}
"#;
    let decoy_ts = r#"
export function runTask(): number {
    return -1;
}

export function run(): number {
    return -2;
}
"#;
    let (project, data) = scaffold_files(
        "ts-const-alias",
        &[
            ("package.json", "{\"name\":\"ts-const-alias\"}\n"),
            ("worker.ts", worker_ts),
            ("decoy.ts", decoy_ts),
        ],
    );
    run_gen(&project, &data);

    let run_task_callers =
        direct_call_backlinks(&project, &data, "aden://module/project/worker.ts#runTask");
    assert_eq!(
        run_task_callers,
        BTreeSet::from([
            "aden://module/project/worker.ts#direct".to_string(),
            "aden://module/project/worker.ts#viaAlias".to_string(),
            "aden://module/project/worker.ts#viaTopLevelAlias".to_string(),
        ]),
        "worker.ts#runTask callers mismatch"
    );

    let const_task_callers =
        direct_call_backlinks(&project, &data, "aden://module/project/worker.ts#constTask");
    assert_eq!(
        const_task_callers,
        BTreeSet::from([
            "aden://module/project/worker.ts#viaConstArrowAlias".to_string(),
            "aden://module/project/worker.ts#viaLateTopLevelConstAlias".to_string(),
        ]),
        "worker.ts#constTask callers mismatch"
    );

    let worker_run_callers =
        direct_call_backlinks(&project, &data, "aden://module/project/worker.ts#run");
    assert_eq!(
        worker_run_callers,
        BTreeSet::from(["aden://module/project/worker.ts#directDecoyRun".to_string()]),
        "same-file decoy worker.ts#run must only be called by directDecoyRun"
    );

    let decoy_run_task_callers =
        direct_call_backlinks(&project, &data, "aden://module/project/decoy.ts#runTask");
    assert!(
        decoy_run_task_callers.is_empty(),
        "cross-file decoy decoy.ts#runTask must have no callers; got {decoy_run_task_callers:?}"
    );

    let decoy_run_callers =
        direct_call_backlinks(&project, &data, "aden://module/project/decoy.ts#run");
    assert!(
        decoy_run_callers.is_empty(),
        "cross-file decoy decoy.ts#run must have no callers; got {decoy_run_callers:?}"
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
