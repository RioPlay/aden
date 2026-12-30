// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later

// Integration tests for the aden CLI.
// These exercise the installed binary via std::process::Command.

mod temp_project {
    use std::path::Path;
    use std::process::Command;

    /// Own both paths for the entire test, including all child processes.
    /// Data lives outside the project so indexing never sees its own store.
    pub struct TempProject {
        project: tempfile::TempDir,
        data: tempfile::TempDir,
    }

    impl TempProject {
        pub fn new() -> Self {
            let project = tempfile::Builder::new()
                .prefix("aden-cli-test-")
                .tempdir()
                .unwrap();
            // Keep root discovery inside the fixture even when the runner's
            // temporary directory is nested in another repository.
            let init = Command::new("git")
                .args(["init", "--quiet", "--template="])
                .arg(project.path())
                .output()
                .expect("git must be available for CLI tests");
            assert!(
                init.status.success(),
                "fixture git init failed: {}",
                String::from_utf8_lossy(&init.stderr)
            );
            Self {
                project,
                data: tempfile::Builder::new()
                    .prefix("aden-cli-test-data-")
                    .tempdir()
                    .unwrap(),
            }
        }

        pub fn path(&self) -> &Path {
            self.project.path()
        }

        /// Publish fixtures for tests about an already-indexed graph. Cold
        /// generation and its pending response have their own integration tests.
        pub fn publish_graph(&self) {
            let output = self
                .command()
                .args(["gen", ".", "--quiet"])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "fixture generation failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        /// Bind every child to this fixture, including commands with no path
        /// argument. Never mutate the parallel test runner's environment.
        pub fn command(&self) -> Command {
            let mut command = Command::new(env!("CARGO_BIN_EXE_aden"));
            command
                .current_dir(self.path())
                .env("ADEN_DATA_DIR", self.data.path());
            command
        }
    }

    #[test]
    fn projects_own_distinct_paths_and_child_environments() {
        let first = TempProject::new();
        let second = TempProject::new();
        assert_ne!(first.path(), second.path());
        assert_ne!(first.data.path(), second.data.path());
        for project in [&first, &second] {
            assert!(project.path().join(".git").is_dir());
            assert!(!project.data.path().starts_with(project.path()));
            // Repeated commands must reuse this project's store.
            for _ in 0..2 {
                let command = project.command();
                assert_eq!(command.get_current_dir(), Some(project.path()));
                assert_eq!(
                    command.get_envs().find(|(key, _)| *key == "ADEN_DATA_DIR"),
                    Some((
                        std::ffi::OsStr::new("ADEN_DATA_DIR"),
                        Some(project.data.path().as_os_str())
                    ))
                );
            }
        }
        let first_path = first.path().to_path_buf();
        let first_data = first.data.path().to_path_buf();
        drop(first);
        assert!(!first_path.exists());
        assert!(!first_data.exists());
        assert!(second.path().exists());
        assert!(second.data.path().exists());
    }

    #[test]
    fn project_and_data_are_cleaned_up_on_unwind() {
        let mut paths = None;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let project = TempProject::new();
            paths = Some((
                project.path().to_path_buf(),
                project.data.path().to_path_buf(),
            ));
            std::fs::write(project.path().join("source.rs"), "fn example() {}").unwrap();
            std::fs::write(project.data.path().join("store"), "test data").unwrap();
            panic!("exercise fixture cleanup");
        }));
        assert!(result.is_err());
        let (project, data) = paths.unwrap();
        assert!(!project.exists());
        assert!(!data.exists());
    }

    pub fn scaffold(dir: &std::path::Path) {
        std::fs::write(
            dir.join("README.adoc"),
            r#"[[readme]]
= Test Project

Hello world.

<<module-a>>
"#,
        )
        .unwrap();

        std::fs::write(
            dir.join("module-a.adoc"),
            r#"[[module-a]]
= Module A

This is module a.

|===
|Name |Value
|foo |bar
|===

<<readme>>
"#,
        )
        .unwrap();
    }
}

#[test]
fn long_version_reports_reproducible_build_identity_and_formats() {
    let fixture = temp_project::TempProject::new();
    let output = fixture.command().arg("--version").output().unwrap();
    assert!(output.status.success());
    let version = String::from_utf8(output.stdout).unwrap();
    assert!(version.contains("Build:"), "{version}");
    assert!(version.contains("Features:"), "{version}");
    assert!(version.contains("snapshot-v1"), "{version}");
    assert!(version.contains("index-layout-v3"), "{version}");
    let generation_version = version
        .lines()
        .find_map(|line| line.strip_prefix("Formats: "))
        .and_then(|formats| {
            formats
                .split(", ")
                .find_map(|format| format.strip_prefix("gen-logic-v"))
        })
        .and_then(|number| number.parse::<u64>().ok())
        .unwrap_or_else(|| panic!("Missing generation logic version: {version}"));
    std::fs::write(fixture.path().join("lib.rs"), "pub fn format_probe() {}\n").unwrap();
    let generated = fixture.command().args(["gen", "."]).output().unwrap();
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let store = fixture.command().args(["store", "path"]).output().unwrap();
    assert!(store.status.success());
    let store_path = String::from_utf8(store.stdout).unwrap();
    let cache_path = std::path::Path::new(store_path.trim())
        .parent()
        .unwrap()
        .join("gen-cache.json");
    let cache: serde_json::Value =
        serde_json::from_slice(&std::fs::read(cache_path).unwrap()).unwrap();
    assert_eq!(cache["version"].as_u64(), Some(generation_version));
    assert!(version.contains("symbol-lexicon-v2"), "{version}");
    assert!(
        !version.contains("Built at:"),
        "timestamps break reproducibility: {version}"
    );
}

#[test]
fn core_navigation_commands_advertise_shorthand_flags() {
    let fixture = temp_project::TempProject::new();
    let cases: &[(&str, &[&str])] = &[
        ("grep", &["-r", "-s", "-n"]),
        ("locate", &["-s", "-c", "-F", "-C", "-n"]),
        ("understand", &["-b"]),
        ("ask", &["-f", "-b", "-i", "-d", "-e", "-s", "-x"]),
        ("asm", &["-f", "-d", "-b", "-e", "-o", "-F", "-s"]),
        ("query", &["-f", "-e", "-d", "-b", "-i", "-F"]),
    ];

    for (command, flags) in cases {
        let output = fixture
            .command()
            .args([*command, "--help"])
            .output()
            .expect("aden binary must be built");
        assert!(output.status.success(), "{command} --help failed");
        let help = String::from_utf8_lossy(&output.stdout);
        for flag in *flags {
            assert!(help.contains(flag), "{command} help lacks {flag}: {help}");
        }
    }
}

#[test]
fn top_level_help_is_focused_but_hidden_commands_remain_callable() {
    let fixture = temp_project::TempProject::new();
    let help = fixture.command().arg("--help").output().unwrap();
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout).unwrap();
    for core in ["tree", "grep", "locate", "understand", "ask", "impact-diff"] {
        assert!(help.contains(core), "core command {core} missing: {help}");
    }
    for optional in ["overlay", "kickoff", "workflow", "session", "audit"] {
        assert!(
            !help.contains(&format!("  {optional} ")),
            "{optional} leaked into focused help: {help}"
        );
    }
    assert!(
        help.lines().count() < 55,
        "top-level help regrew to {} lines",
        help.lines().count()
    );

    let catalog = fixture.command().arg("commands").output().unwrap();
    assert!(catalog.status.success());
    let catalog = String::from_utf8(catalog.stdout).unwrap();
    assert!(catalog.contains("Optional Aden methodology"));
    assert!(catalog.contains("Prefer native project tools"));

    for command in [
        "init",
        "new",
        "gen",
        "check",
        #[cfg(feature = "view")]
        "view",
        "doctor",
        "store",
        "agents-md",
        "overlay",
        "kickoff",
        "workflow",
        "complete",
        "heal",
        "review",
        "session",
        "federation",
        "emergency",
        "regen",
        "query-adq",
        "search",
        "list",
        "communities",
        "viz",
        "scope",
        "config",
        "sync",
        "watch",
        "suggest",
        "diagnose",
        #[cfg(feature = "view")]
        "timeline",
        "lint",
        "test",
        "audit",
        "ready",
        "ci-check",
        "licenses",
    ] {
        let hidden = fixture
            .command()
            .args([command, "--help"])
            .output()
            .unwrap();
        assert!(
            hidden.status.success(),
            "catalog command {command} stopped parsing"
        );
    }
}

#[test]
fn test_check_finds_no_issues() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);

    let output = fixture
        .command()
        .arg("check")
        .arg(dir)
        .output()
        .expect("aden binary must be installed for tests");

    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        output.status.success(),
        "aden check failed. stdout: {}\nstderr: {}",
        stdout,
        stderr
    );
}

#[test]
fn test_asm_assembles_nonempty_output() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);

    fixture.publish_graph();
    let output = fixture
        .command()
        .args([
            "asm",
            "--from",
            "readme",
            "--depth",
            "2",
            &dir.to_string_lossy(),
        ])
        .output()
        .expect("aden binary must be installed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "aden asm failed: {}", stdout);
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["context_receipt"]["schema_version"], 1);
    assert!(
        payload["documents"].to_string().contains("Hello world."),
        "Should contain the document body in the default agent response, got: {}",
        stdout
    );
}

#[test]
fn asm_output_modes_are_predictable_without_an_explicit_budget() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);

    fixture.publish_graph();
    let explicit_llm = fixture
        .command()
        .args([
            "asm",
            "--format",
            "llm",
            "--from",
            "readme",
            &dir.to_string_lossy(),
        ])
        .output()
        .expect("aden binary must be built");
    assert!(explicit_llm.status.success());
    let llm = String::from_utf8(explicit_llm.stdout).unwrap();
    assert!(llm.contains("Hello world."), "{llm}");
    assert!(serde_json::from_str::<serde_json::Value>(&llm).is_err());

    let human_default = fixture
        .command()
        .args(["--human", "asm", "--from", "readme", &dir.to_string_lossy()])
        .output()
        .expect("aden binary must be built");
    assert!(human_default.status.success());
    let human = String::from_utf8(human_default.stdout).unwrap();
    assert!(human.contains("Hello world."), "{human}");
    assert!(serde_json::from_str::<serde_json::Value>(&human).is_err());

    let help = fixture.command().args(["asm", "--help"]).output().unwrap();
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(help.contains("[default: json]"), "{help}");
    assert!(!help.contains("[default: llm]"), "{help}");
}

#[test]
fn test_ask_returns_context() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);

    fixture.publish_graph();
    let output = fixture
        .command()
        .args(["ask", "What is module a?", &dir.to_string_lossy()])
        .output()
        .expect("aden binary must be installed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "aden ask failed: {}", stdout);
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["context_receipt"]["schema_version"], 1);
    assert_eq!(payload["result_state"], "bounded");
    assert_eq!(payload["question_fit"], "bounded");
    assert_eq!(payload["budget"], 4096);
    assert_eq!(payload["expanded"], false);
    assert!(payload["routing_confidence"].is_string());
    assert!(
        payload["context"].as_str().is_some_and(
            |context| context.contains("module-a") && context.contains("This is module a.")
        ),
        "Should mention module-a and its body in the default agent response. stdout:\n{}",
        stdout
    );
}

#[test]
fn ask_human_warns_before_showing_ambiguous_caller_targets() {
    let fixture = temp_project::TempProject::new();
    std::fs::write(
        fixture.path().join("billing.py"),
        "def total(x): return x + 1\ndef invoice(x): return total(x)\n",
    )
    .unwrap();
    std::fs::write(
        fixture.path().join("shipping.py"),
        "def total(x): return x + 2\n",
    )
    .unwrap();
    fixture.publish_graph();

    let ask = |args: &[&str]| {
        let output = fixture.command().arg("ask").args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let question = "who calls total?";
    let json: serde_json::Value = serde_json::from_str(&ask(&[question, "--json"])).unwrap();
    assert_eq!(json["routing_confidence"], "ambiguous");
    let primary = json["anchor"].as_str().unwrap();
    let alternate = json["supporting_anchors"][0].as_str().unwrap();
    let human = ask(&[question, "--human"]);
    let (notice, _) = human.split_once("\n\n").unwrap();
    assert!(notice.starts_with("Ambiguous target."), "{human}");
    assert!(
        notice.contains(primary) && notice.contains(alternate),
        "{human}"
    );

    let pinned = ask(&[question, "--from", primary, "--human"]);
    assert!(!pinned.contains("Ambiguous target."), "{pinned}");
}

#[test]
fn class_members_remain_reachable_without_becoming_aggregate_callers() {
    for (filename, source) in [
        (
            "app.py",
            "def leaf():\n    return 1\nclass Example:\n    def method(self):\n        return leaf()\n",
        ),
        (
            "app.ts",
            "function leaf() { return 1; }\nclass Example { method() { return leaf(); } }\n",
        ),
    ] {
        let fixture = temp_project::TempProject::new();
        let dir = fixture.path();
        std::fs::write(dir.join(filename), source).unwrap();
        fixture.publish_graph();
        let run = |args: &[&str]| {
            let output = fixture.command().args(args).arg(dir).output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
        };
        let callers = run(&["locate", "--caller-of", "leaf"]);
        let items = callers["items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "{filename}: {callers}");
        assert!(
            items[0]["anchor"]
                .as_str()
                .unwrap()
                .ends_with("#Example.method"),
            "{callers}"
        );
        let context = run(&[
            "query",
            "--from",
            "Example",
            "--depth",
            "1",
            "--edge-type",
            "Contains",
        ]);
        assert!(
            context["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["anchor"]
                    .as_str()
                    .unwrap_or("")
                    .ends_with("#Example.method")),
            "{filename}: {context}"
        );
    }
}

#[test]
fn selection_questions_follow_callers_without_stealing_usage_questions() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    std::fs::write(
        dir.join("search.rs"),
        r#"
/// Fast search scans files with concurrent workers.
fn fast_search() { println!("fast"); }
/// Safe search scans files with a single worker.
fn safe_search() { println!("safe"); }
fn choose_backend(fast: bool) { if fast { fast_search(); } else { safe_search(); } }
fn wrapper() { fast_search(); }
"#,
    )
    .unwrap();
    std::fs::write(dir.join("README.md"), "# Choosing search modes\n\nTo choose between fast and safe search in Demo, use the fast or safe search setting. Fast search uses concurrent workers; safe search uses one worker. Choose fast search for speed and safe search for stable ordering.\n").unwrap();
    for (question, implementation) in [
        ("Where does Demo choose between fast and safe search?", true),
        ("How do I choose between fast and safe search?", false),
    ] {
        if !implementation {
            // Code matches must not crowd usage prose out of the mixed top ten.
            let distractors: String = (0..12)
                .map(|i| {
                    format!(
                        "/// Choose between fast and safe search.\nfn fast_safe_search_{i}() {{}}\n"
                    )
                })
                .collect();
            std::fs::write(dir.join("modes.rs"), distractors).unwrap();
        }
        fixture.publish_graph();
        let output = fixture
            .command()
            .args(["ask", question, &dir.to_string_lossy(), "--explain"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let anchor = payload["anchor"].as_str().unwrap();
        if implementation {
            assert!(anchor.ends_with("#choose_backend"), "{payload}");
            assert!(
                payload["supporting_anchors"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|v| v.as_str().unwrap_or("").ends_with("#fast_search")),
                "{payload}"
            );
        } else {
            assert!(anchor.contains("/README.md/"), "{payload}");
        }
    }
}

#[test]
fn ask_explain_keeps_json_parseable() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    std::fs::write(
        dir.join("app.py"),
        "def process_request():\n    return 'response'\n",
    )
    .unwrap();
    fixture.publish_graph();
    for flags in [
        vec!["--explain"],
        vec!["--json", "--explain"],
        vec!["--json", "--explain", "--strict"],
    ] {
        let output = fixture
            .command()
            .args([
                "ask",
                "Where is process_request defined?",
                &dir.to_string_lossy(),
            ])
            .args(flags)
            .output()
            .unwrap();
        assert!(output.status.success());
        let payload: serde_json::Value =
            serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
                panic!(
                    "invalid JSON: {error}: {}",
                    String::from_utf8_lossy(&output.stdout)
                )
            });
        assert!(payload["explain"].is_object(), "{payload}");
        assert!(
            payload["anchor"]
                .as_str()
                .unwrap()
                .ends_with("#process_request")
        );
    }
}

#[test]
fn ask_distinguishes_the_requested_operation_from_a_shared_topic() {
    for (file, code, expected) in [
        (
            "ledger.py",
            "def archive_invoice(invoice):\n    return invoice.archive()\n\ndef invoice_location(invoice):\n    return invoice.path\n",
            "archive_invoice",
        ),
        (
            "ledger.ts",
            "export function archiveInvoice(invoice: Invoice) { return invoice.archive(); }\nexport function invoiceLocation(invoice: Invoice) { return invoice.path; }\n",
            "archiveInvoice",
        ),
    ] {
        let fixture = temp_project::TempProject::new();
        std::fs::write(fixture.path().join(file), code).unwrap();
        fixture.publish_graph();
        let ask = |question| {
            let output = fixture
                .command()
                .args(["ask", question])
                .arg(fixture.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
        };
        let found = ask("Where does the application archive an invoice?");
        assert_eq!(
            found["anchor"]
                .as_str()
                .and_then(|a| a.split('#').next_back()),
            Some(expected),
            "{found}"
        );
        let absent = ask("Where does the application refund an invoice?");
        assert_eq!(absent["routing_confidence"], "ambiguous", "{absent}");
        assert!(
            absent["next_actions"]
                .as_array()
                .is_some_and(|a| !a.is_empty()),
            "{absent}"
        );
    }
}

#[test]
fn ask_definition_lookup_prefers_the_exact_production_symbol() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::create_dir_all(dir.join("tests")).unwrap();
    std::fs::write(
        dir.join("src/app.py"),
        "class Flask:\n    def open_resource(self):\n        pass\n",
    )
    .unwrap();
    std::fs::write(dir.join("tests/test_app.py"), "class Flask:\n    pass\n").unwrap();

    fixture.publish_graph();
    let output = fixture
        .command()
        .args(["ask", "Where is Flask defined?", &dir.to_string_lossy()])
        .output()
        .expect("aden binary must be built");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["result_state"], "bounded");
    assert_eq!(payload["routing_confidence"], "clear");
    assert_eq!(
        payload["depth"], 0,
        "definition lookup should avoid a graph-wide expansion"
    );
    let anchor = payload["anchor"].as_str().unwrap();
    assert!(
        anchor.ends_with("/src/app.py#Flask") && !anchor.contains("/tests/"),
        "definition lookup must not route to Flask.open_resource or the test fixture: {anchor}"
    );
}

#[test]
fn ask_definition_lookup_resolves_qualified_snake_case_methods() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    std::fs::write(
        dir.join("app.py"),
        "class Application:\n    def full_dispatch_request(self):\n        return self.dispatch_request()\n    def dispatch_request(self):\n        return 'response'\n",
    ).unwrap();
    fixture.publish_graph();
    let output = fixture
        .command()
        .args([
            "ask",
            "Where is full_dispatch_request defined?",
            &dir.to_string_lossy(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        payload["anchor"]
            .as_str()
            .is_some_and(|anchor| anchor.ends_with("/app.py#Application.full_dispatch_request")),
        "{payload}"
    );
    assert_eq!(payload["routing_confidence"], "clear", "{payload}");
}

#[test]
fn ask_definition_lookup_preserves_property_qualification() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    std::fs::write(dir.join("response.js"), "res.json = function (value) { return value; };\nexports.json = function (value) { return value; };\n").unwrap();
    fixture.publish_graph();
    let output = fixture
        .command()
        .args(["ask", "Where is res.json defined?", &dir.to_string_lossy()])
        .output()
        .unwrap();
    assert!(output.status.success());
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        payload["anchor"]
            .as_str()
            .is_some_and(|anchor| anchor.ends_with("/response.js#res.json")),
        "{payload}"
    );
    assert_eq!(payload["routing_confidence"], "clear", "{payload}");
}

#[test]
fn ask_definition_lookup_without_a_match_fails_small_instead_of_prose_routing() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    std::fs::write(dir.join("app.py"), "class Flask:\n    pass\n").unwrap();
    // A prose mention so the index has results for the term but no symbol
    // named `Controller` exists — the exact case where fuzzy routing used to
    // present a doc mention as the definition.
    std::fs::write(
        dir.join("README.md"),
        "# Guide\n\nThe Controller orchestrates incoming requests.\n",
    )
    .unwrap();

    fixture.publish_graph();
    let output = fixture
        .command()
        .args([
            "ask",
            "Where is Controller defined?",
            &dir.to_string_lossy(),
        ])
        .output()
        .expect("aden binary must be built");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["result_state"], "empty", "{payload}");
    assert!(payload["anchor"].is_null(), "{payload}");
    assert_eq!(
        payload["context"], "",
        "no context may be assembled: {payload}"
    );
    let recovery = payload["recovery"].as_array().unwrap();
    assert!(
        recovery
            .iter()
            .any(|tip| tip.as_str().unwrap_or("").contains("locate")),
        "recovery must point at `aden locate`: {recovery:?}"
    );
}

#[test]
fn ask_how_does_symbol_work_stays_on_the_definition() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    std::fs::write(
        dir.join("lib.rs"),
        "/// Open a resource file.\nfn open_resource() {}\nfn helper() { open_resource(); }\n",
    )
    .unwrap();

    fixture.publish_graph();
    let output = fixture
        .command()
        .args([
            "ask",
            "how does open_resource work?",
            &dir.to_string_lossy(),
        ])
        .output()
        .expect("aden binary must be built");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["result_state"], "bounded", "{payload}");
    assert_eq!(payload["depth"], 0, "{payload}");
    let anchor = payload["anchor"].as_str().unwrap();
    assert!(
        anchor.ends_with("#open_resource"),
        "should stay on the named symbol: {anchor}"
    );
    let context = payload["context"].as_str().unwrap_or("");
    assert!(
        !context.contains("supporting evidence"),
        "definition ask must not pad with callers: {context}"
    );
}

#[test]
fn ask_fails_small_for_repository_wide_questions() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);

    let output = fixture
        .command()
        .args([
            "ask",
            "Find all security issues across the repository",
            &dir.to_string_lossy(),
        ])
        .output()
        .expect("aden binary must be built");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["result_state"], "needs_narrowing");
    assert_eq!(payload["question_fit"], "repository_wide");
    assert_eq!(payload["context"], "");
    assert!(payload["anchor"].is_null());
    assert!(
        output.stdout.len() < 2_000,
        "narrowing response should fail small, got {} bytes",
        output.stdout.len()
    );
}

#[test]
fn ask_from_pin_allows_broad_wording_because_the_scope_is_bounded() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);

    fixture.publish_graph();
    let output = fixture
        .command()
        .args([
            "ask",
            "Audit the entire repository",
            "--from",
            "readme",
            &dir.to_string_lossy(),
        ])
        .output()
        .expect("aden binary must be built");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["result_state"], "bounded");
    assert_eq!(payload["routing_confidence"], "pinned");
    assert_eq!(payload["completeness"], "bounded");
}

/// The strict budget applies to the bytes actually returned to an agent, not
/// only to the internal assembly. This is deliberately black-box: command
/// headers and summaries used to make a small requested budget emit a much
/// larger stdout response.
#[test]
fn test_ask_strict_stdout_stays_within_serialized_budget() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);
    let budget = 32usize;

    fixture.publish_graph();
    let output = fixture
        .command()
        .args([
            "ask",
            "What is module a?",
            "--budget",
            &budget.to_string(),
            "--strict",
            &dir.to_string_lossy(),
        ])
        .output()
        .expect("aden binary must be installed");

    assert!(
        output.status.success(),
        "aden ask --strict failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.len().div_ceil(4) <= budget,
        "strict stdout estimated at {} tokens for {} budget: {}",
        output.stdout.len().div_ceil(4),
        budget,
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn test_asm_strict_stdout_stays_within_serialized_budget() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);
    let budget = 32usize;

    fixture.publish_graph();
    let output = fixture
        .command()
        .args([
            "asm",
            "--from",
            "readme",
            "--budget",
            &budget.to_string(),
            "--strict",
            &dir.to_string_lossy(),
        ])
        .output()
        .expect("aden binary must be built");

    assert!(
        output.status.success(),
        "aden asm --strict failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.len().div_ceil(4) <= budget,
        "strict stdout estimated at {} tokens for {} budget",
        output.stdout.len().div_ceil(4),
        budget
    );
}

#[test]
fn test_ask_strict_no_results_stays_within_serialized_budget() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    let budget = 15usize;

    let output = fixture
        .command()
        .args([
            "ask",
            "definitely-no-indexed-document-matches-this",
            "--budget",
            &budget.to_string(),
            "--strict",
            &dir.to_string_lossy(),
        ])
        .output()
        .expect("aden binary must be built");

    assert!(
        output.status.success(),
        "strict no-results response failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.len().div_ceil(4) <= budget,
        "no-results stdout exceeded strict budget: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        r#"{"context_receipt":{"schema_version":1},"incomplete":true}"#
    );
}

#[test]
fn test_asm_strict_all_formats_unicode_and_tiny_receipt_are_bounded() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);
    std::fs::write(
        dir.join("unicode.adoc"),
        "[[unicode]]\n= Unicode\n\ncafé 你好 🚀 context ".repeat(80),
    )
    .unwrap();

    fixture.publish_graph();
    for format in ["llm", "adg", "aden"] {
        let output = fixture
            .command()
            .args([
                "asm",
                "--from",
                "unicode",
                "--format",
                format,
                "--budget",
                "15",
                "--strict",
                &dir.to_string_lossy(),
            ])
            .output()
            .expect("aden binary must be built");
        assert!(
            output.status.success(),
            "{format}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            r#"{"context_receipt":{"schema_version":1},"incomplete":true}"#
        );
    }
}

#[test]
fn test_ask_strict_receipts_provenance_alternates_and_supplements_remain_bounded() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);
    std::fs::write(
        dir.join("module-b.adoc"),
        "[[module-b]]\n= Module B\n\nShared ambiguous module context.\n<<readme>>\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("module-c.adoc"),
        "[[module-c]]\n= Module C\n\nShared ambiguous module context.\n<<readme>>\n",
    )
    .unwrap();
    let budget = 24usize;
    fixture.publish_graph();
    let output = fixture
        .command()
        .args([
            "ask",
            "--human",
            "shared ambiguous module context",
            "--explain",
            "--strict",
            "--budget",
            &budget.to_string(),
            &dir.to_string_lossy(),
        ])
        .output()
        .expect("aden binary must be built");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.len().div_ceil(4) <= budget);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("routing ambiguous"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("Decision"));
}

#[test]
fn test_ask_default_surfaces_only_assembled_outcome() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);
    fixture.publish_graph();
    let output = fixture
        .command()
        .args(["ask", "What is this project?", &dir.to_string_lossy()])
        .output()
        .expect("aden binary must be built");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["schema_version"], 1);
    assert!(
        payload["context"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );
    assert!(
        payload["anchor"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("NOTE:"));
}

#[test]
fn test_asm_auto_plus_strict_uses_exact_serialized_budget() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);
    let budget = 16usize;
    fixture.publish_graph();
    let output = fixture
        .command()
        .args([
            "asm",
            "--from",
            "readme",
            "--auto",
            "--strict",
            "--budget",
            &budget.to_string(),
            &dir.to_string_lossy(),
        ])
        .output()
        .expect("aden binary must be built");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.len().div_ceil(4) <= budget);
}

#[test]
fn test_asm_strict_stale_hint_cannot_escape_budget() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);
    let generated = fixture
        .command()
        .args(["gen", &dir.to_string_lossy()])
        .output()
        .expect("aden binary must be built");
    assert!(generated.status.success());
    std::fs::write(dir.join("new.adoc"), "[[new]]\n= New\n\nstale marker\n").unwrap();

    let budget = 16usize;
    let output = fixture
        .command()
        .env("ADEN_SKIP_AUTO_GEN", "1")
        .args([
            "asm",
            "--from",
            "readme",
            "--strict",
            "--budget",
            &budget.to_string(),
            &dir.to_string_lossy(),
        ])
        .output()
        .expect("aden binary must be built");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.len().div_ceil(4) <= budget);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("NOTE: index may lag"));
}

#[test]
fn test_mcp_wrapper_strict_budget_transport_golden() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);
    let budget = 16usize;
    let mut args = serde_json::Map::new();
    args.insert("question".into(), serde_json::json!("What is module a?"));
    args.insert("path".into(), serde_json::json!(dir.to_string_lossy()));
    args.insert("budget".into(), serde_json::json!(budget));

    fixture.publish_graph();
    let argv = aden_mcp::prepare_cli_args_for_mcp("ask", &args).unwrap();
    assert!(argv.iter().any(|arg| arg == "-s"));
    let output = fixture
        .command()
        .args(&argv)
        .output()
        .expect("execute MCP-directed CLI command");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let raw = String::from_utf8(output.stdout).unwrap();
    let wrapped = aden_mcp::preserve_cli_output_for_mcp("ask", &raw);
    let transported = aden_mcp::enforce_mcp_response_budget("ask", &args, &wrapped);
    assert!(transported.len().div_ceil(4) <= budget);
    let payload: serde_json::Value = serde_json::from_str(&transported).unwrap();
    assert_eq!(payload["schema_version"], 1);
    assert_eq!(payload["truncated"], true);
    assert!(payload["context"].is_string());
}

#[test]
fn test_asm_strict_rejects_unbounded_inspect_and_out_modes() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);

    let inspect = fixture
        .command()
        .args([
            "asm",
            "--from",
            "readme",
            "--strict",
            "--inspect",
            &dir.to_string_lossy(),
        ])
        .output()
        .expect("aden binary must be built");
    assert!(!inspect.status.success());
    assert!(
        String::from_utf8_lossy(&inspect.stderr)
            .contains("--strict cannot be combined with --inspect")
    );

    let out_path = dir.join("assembly.txt");
    let out = fixture
        .command()
        .args([
            "asm",
            "--from",
            "readme",
            "--strict",
            "--out",
            &out_path.to_string_lossy(),
            &dir.to_string_lossy(),
        ])
        .output()
        .expect("aden binary must be built");
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--strict cannot be combined with --out")
    );
    assert!(
        !out_path.exists(),
        "rejected strict --out must not write a file"
    );
}

#[test]
fn test_ask_strict_rejects_model_output() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);

    let output = fixture
        .command()
        .args([
            "ask",
            "What is module a?",
            "--strict",
            "--model",
            "openai:irrelevant",
            &dir.to_string_lossy(),
        ])
        .output()
        .expect("aden binary must be built");

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("--strict cannot be combined with --model")
    );
}

#[test]
fn test_graph_outputs_neighborhood() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);

    fixture.publish_graph();
    let output = fixture
        .command()
        .args([
            "query",
            "--from",
            "readme",
            "--depth",
            "2",
            &dir.to_string_lossy(),
        ])
        .output()
        .expect("aden binary must be built");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "aden query failed: {}", stdout);
    assert!(
        stdout.contains("module-a"),
        "Should show module-a in graph. stdout:\n{}",
        stdout
    );
}

#[test]
fn grep_regex_shaped_literal_is_needs_regex() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    std::fs::write(dir.join("app.rs"), "fn ready() {}\n").unwrap();
    let output = fixture
        .command()
        .args(["grep", "ready|Ready", &dir.to_string_lossy()])
        .output()
        .expect("aden binary must be built");
    assert!(!output.status.success(), "regex-shaped literal must fail");
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("looks like a regex"), "{err}");
    assert!(
        err.contains("--regex") || err.contains("regex=true"),
        "{err}"
    );
}

#[test]
fn check_rejects_multiple_paths() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);
    let output = fixture
        .command()
        .args([
            "check",
            &dir.join("README.adoc").to_string_lossy(),
            &dir.join("module-a.adoc").to_string_lossy(),
        ])
        .output()
        .expect("aden binary must be built");
    assert!(!output.status.success());
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("one directory"), "{err}");
    assert!(!err.contains("unexpected argument"), "{err}");
}

#[test]
fn tree_default_json_is_the_symbol_outline() {
    // JSON is the global default. `aden tree` without --human must not dump
    // the graphical directory tree at an agent.
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    std::fs::write(dir.join("app.rs"), "fn parse_config() {}\n").unwrap();

    let output = fixture
        .command()
        .args(["tree", &dir.to_string_lossy()])
        .output()
        .expect("aden binary must be built");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim_start().starts_with('{'),
        "default tree must be JSON, got: {stdout}"
    );
    let payload: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(payload["format"], "symbol-outline-v1");
    assert!(
        payload["outline"]
            .as_str()
            .is_some_and(|o| o.contains("parse_config")),
        "{payload}"
    );

    let human = fixture
        .command()
        .args(["--human", "tree", &dir.to_string_lossy()])
        .output()
        .expect("aden binary must be built");
    assert!(human.status.success());
    let human_out = String::from_utf8_lossy(&human.stdout);
    assert!(
        !human_out.trim_start().starts_with('{'),
        "--human tree must stay graphical: {human_out}"
    );
}

#[test]
fn tree_symbols_is_a_compact_exact_codebase_outline() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    std::fs::write(
        dir.join("app.rs"),
        "fn parse_config() {\n    validate_input();\n}\n\nfn validate_input() {}\n",
    )
    .unwrap();
    std::fs::write(dir.join("main.go"), "package main\n\nfunc GoEntry() {}\n").unwrap();

    let output = fixture
        .command()
        .args(["tree", "--symbols", &dir.to_string_lossy()])
        .output()
        .expect("aden binary must be built");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["format"], "symbol-outline-v1");
    assert_eq!(payload["result_state"], "complete");
    assert_eq!(payload["truncated"], false);
    assert_eq!(payload["symbol_count"], payload["returned_symbol_count"]);
    assert_eq!(payload["context_receipt"]["freshness"], "current");
    let outline = payload["outline"].as_str().unwrap();
    assert!(outline.contains("app.rs:"), "{outline}");
    assert!(outline.contains("1-3 parse_config"), "{outline}");
    assert!(outline.contains("5-5 validate_input"), "{outline}");
    assert!(outline.contains("main.go:"), "{outline}");
    assert!(outline.contains("3-3 GoEntry"), "{outline}");
    assert!(
        !outline.contains("validate_input();"),
        "source bodies must not leak into the outline"
    );
}

#[test]
fn tree_symbols_honors_a_subtree_scope() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"tree-scope-qa\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::create_dir_all(dir.join("tests")).unwrap();
    std::fs::write(dir.join("src/lib.rs"), "pub fn included() {}\n").unwrap();
    std::fs::write(dir.join("tests/hidden.rs"), "fn excluded() {}\n").unwrap();

    let output = fixture
        .command()
        .args(["tree", "--symbols", &dir.join("src").to_string_lossy()])
        .output()
        .expect("aden binary must be built");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["scope"], "src");
    assert_eq!(payload["file_count"], 1);
    let outline = payload["outline"].as_str().unwrap();
    assert!(outline.contains("src/lib.rs:"), "{outline}");
    assert!(outline.contains("included"), "{outline}");
    assert!(!outline.contains("hidden.rs"), "{outline}");
    assert!(!outline.contains("excluded"), "{outline}");
}

#[test]
fn init_is_zero_footprint_by_default() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);

    let output = fixture
        .command()
        .args(["init", &dir.to_string_lossy()])
        .output()
        .expect("aden binary must be built");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "aden init failed: {stdout}");
    assert!(!dir.join(".agent").exists(), ".agent must be opt-in");
    assert!(!dir.join(".aden").exists(), ".aden must be opt-in");
    assert!(
        !dir.join(".adenignore").exists(),
        ".adenignore must be opt-in"
    );
    assert!(
        stdout.contains("no .aden directory is required"),
        "{stdout}"
    );
}

#[test]
fn init_templates_preserves_explicit_legacy_scaffolding() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();

    let output = fixture
        .command()
        .args(["init", "--templates", &dir.to_string_lossy()])
        .output()
        .expect("aden binary must be built");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "aden init --templates failed: {stdout}"
    );
    assert!(dir.join(".agent").is_dir());
    assert!(dir.join(".aden").is_dir());
    assert!(dir.join(".adenignore").exists());
}

#[test]
fn new_project_has_no_aden_specific_files_by_default() {
    let fixture = temp_project::TempProject::new();
    let parent = fixture.path();
    let output = fixture
        .command()
        .args(["new", "minimal-app", &parent.to_string_lossy()])
        .output()
        .expect("aden binary must be built");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let project = parent.join("minimal-app");
    assert!(project.join("Cargo.toml").exists());
    assert!(!project.join(".aden").exists());
    assert!(!project.join(".agent").exists());
    assert!(!project.join("AGENTS.md").exists());
    assert!(!project.join(".adenignore").exists());
}

#[test]
fn project_override_does_not_persist_state_in_the_working_tree() {
    let fixture = temp_project::TempProject::new();
    let working_directory = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);

    let output = fixture
        .command()
        .current_dir(working_directory.path())
        .args(["--project", &dir.to_string_lossy(), "grep", "Hello world"])
        .output()
        .expect("aden binary must be built");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !dir.join(".aden").exists(),
        "--project must not create .aden/project.conf"
    );
}

#[test]
fn test_search_finds_results() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);

    fixture.publish_graph();
    let output = fixture
        .command()
        .args(["search", "module", &dir.to_string_lossy()])
        .output()
        .expect("aden binary must be installed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "aden search failed: {}", stdout);
    assert!(
        stdout.contains("module-a"),
        "Should find module-a. stdout:\n{}",
        stdout
    );
}

#[test]
fn test_query_from_returns_json() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);

    fixture.publish_graph();
    let output = fixture
        .command()
        .args([
            "query",
            "--from",
            "readme",
            "--depth",
            "2",
            &dir.to_string_lossy(),
        ])
        .output()
        .expect("aden binary must be built");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "aden query failed: {}", stdout);
    // JSON output should start with [ or { depending on implementation
}

// Additional CLI command tests - verify commands run without crashing
#[test]
fn test_additional_commands() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    temp_project::scaffold(dir);

    // Test locate
    let _ = fixture
        .command()
        .args(["locate", "--symbol", "module-a", &dir.to_string_lossy()])
        .output();

    // Test gen (may have no source files)
    let _ = fixture
        .command()
        .args(["gen", "--auto", &dir.to_string_lossy()])
        .output();

    // Test lint
    let lint = fixture
        .command()
        .args(["lint", &dir.to_string_lossy()])
        .output()
        .expect("aden binary must be built");
    assert!(lint.status.success(), "lint should pass");

    // Test test --list
    let test = fixture
        .command()
        .args(["test", "--list", &dir.to_string_lossy()])
        .output()
        .expect("aden binary must be built");
    assert!(test.status.success(), "test --list should work");

    // Test heal
    let heal = fixture
        .command()
        .args(["heal", &dir.to_string_lossy()])
        .output()
        .expect("aden binary must be built");
    assert!(heal.status.success(), "heal should run");

    // Test list
    let list = fixture
        .command()
        .args(["list", &dir.to_string_lossy()])
        .output()
        .expect("aden binary must be built");
    assert!(list.status.success(), "list should work");
    assert!(
        String::from_utf8_lossy(&list.stdout).contains("readme"),
        "Should list readme anchor"
    );

    // Test mcp list
    let mcp = fixture
        .command()
        .args(["mcp", "list"])
        .output()
        .expect("aden binary must be built");
    assert!(mcp.status.success(), "mcp list should work");
}

/// `regen` must be a true from-scratch rebuild: a symbol that was renamed
/// between runs must NOT survive in the store. Previously regen deleted the
/// gen-cache (which prune needs to detect removed anchors) without clearing the
/// store, so the old anchor was orphaned forever.
#[test]
fn test_regen_prunes_renamed_symbol() {
    let fixture = temp_project::TempProject::new();
    let dir = fixture.path();
    let src = dir.join("m.go");
    std::fs::write(dir.join("go.mod"), "module m\n").unwrap();
    std::fs::write(
        &src,
        "package m\ntype Foo struct{}\nfunc (c *Foo) Bar() {}\n",
    )
    .unwrap();

    // Initial gen records Foo.Bar.
    let gen_out = fixture
        .command()
        .args(["gen", &dir.to_string_lossy()])
        .output()
        .expect("aden binary must be built");
    assert!(gen_out.status.success(), "initial gen should succeed");

    // Rename the method, then regen.
    std::fs::write(
        &src,
        "package m\ntype Foo struct{}\nfunc (c *Foo) Baz() {}\n",
    )
    .unwrap();
    let regen = fixture
        .command()
        .args(["regen", &dir.to_string_lossy()])
        .output()
        .expect("aden binary must be built");
    assert!(regen.status.success(), "regen should succeed");

    let list = fixture
        .command()
        .args(["list", "--unlimited", &dir.to_string_lossy()])
        .output()
        .expect("aden binary must be built");
    let anchors = String::from_utf8_lossy(&list.stdout);
    assert!(
        anchors.contains("Foo.Baz"),
        "regen should store the renamed symbol Foo.Baz; got: {anchors}"
    );
    assert!(
        !anchors.contains("Foo.Bar"),
        "regen must prune the stale Foo.Bar anchor; got: {anchors}"
    );
}

#[test]
fn short_verified_guide_section_survives_context_assembly() {
    let project = temp_project::TempProject::new();
    let handbook = format!(
        "# Handbook\n\n## Recall a receipt\n\nChoose **Recall receipt** to reopen a saved receipt.\n\n## Settings\n\n{}\n",
        "You can customize the appearance of every panel in Settings. ".repeat(30)
    );
    std::fs::write(project.path().join("handbook.md"), handbook).unwrap();
    std::fs::write(
        project.path().join("README.md"),
        "# Start\n\nSee [Settings](handbook.md#settings).\n",
    )
    .unwrap();
    project.publish_graph();
    let output = project
        .command()
        .args([
            "ask",
            "Which guide explains the `Recall receipt` action?",
            ".",
            "--explain",
            "--require-fresh",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["anchor"], response["explain"]["primary_anchor"]);
    assert!(
        response["anchor"]
            .as_str()
            .unwrap()
            .contains("recall-a-receipt")
    );
    assert!(
        response["context"]
            .as_str()
            .unwrap()
            .contains("reopen a saved receipt")
    );
}
