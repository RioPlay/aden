// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::path::Path;

use crate::util::quiet;
use crate::util::validate_name;

/// Create a minimal project from a language template and index it externally.
pub fn cmd_new(name: &str, lang: &str, parent: &Path) -> Result<(), Box<dyn std::error::Error>> {
    validate_name(name)?;
    let project_dir = parent.join(name);
    if project_dir.exists() {
        return Err(format!("Directory {} already exists", project_dir.display()).into());
    }
    std::fs::create_dir_all(&project_dir)?;

    let lang_lower = lang.to_lowercase();
    match lang_lower.as_str() {
        "rust" | "rs" => scaffold_rust(&project_dir, name)?,
        "go" | "golang" => scaffold_go(&project_dir, name)?,
        "ts" | "typescript" | "js" | "javascript" => scaffold_js(&project_dir, name)?,
        _ => {
            return Err(format!(
                "Language '{}' not yet supported. Try: rust, go, typescript",
                lang
            )
            .into());
        }
    }

    // A new language project needs no Aden-specific files. Build only the
    // per-user index; guidance/templates remain explicit opt-ins.
    cmd_init(&project_dir, false, false, false)?;

    if !quiet::is_quiet() {
        println!("✓ Created project {} in {}", name, project_dir.display());
    }
    println!("✓ Language: {}", lang_lower);
    println!("✓ Aden index: per-user (no .aden directory created)");
    println!("  Next steps:");
    println!("    cd {}", project_dir.display());
    println!("    aden kickoff --interactive --name {}", name);
    println!("    aden workflow design --from docs/kickoff.adoc");
    Ok(())
}

// ADR-004: marker sentinels. Aden owns ONLY the text between these; everything
// else in AGENTS.md belongs to the user and is never touched.
const AGENTS_BEGIN: &str =
    "<!-- BEGIN aden:guidance (managed by `aden init` — edit outside this block) -->";
const AGENTS_END: &str = "<!-- END aden:guidance -->";

/// The short, behavior-changing usage block. Kept minimal on purpose — the deep
/// reference lives in `.agent/templates/aden-guide.adoc`.
const AGENTS_GUIDANCE: &str = r#"## Using aden

Choose the smallest retrieval that supplies the evidence you need. Use `read`
for a known file/range, `grep` for literal/regex discovery, and graph tools for
explicit symbols and relationships. Use native Git/build/test tools for history
and verification. Tell subagents which checkout and evidence scope to use.

**Graph reads auto-refresh.** Tools (`ask`, `search`, `grep`,
`locate`, `query`, `asm`) auto-reindex any file changed since the last run. You do
**not** need `gen` before a session or after your own edits — only after large
*external* changes (cloning, a big merge, generated code).
`read` observes file bytes without indexing and makes no graph-freshness claim.

| Goal | Tool |
| --- | --- |
| Known file and inclusive line range | `read <file> --start-line <n> --end-line <n>` |
| Structure-aware search (returns enclosing symbol = anchor) | `grep "pattern"` |
| Optional heuristic discovery when the target is unknown | `ask "how does X work?"` |
| Find a symbol's definition | `locate --symbol <name>` |
| Find direct caller definitions | `locate --caller-of <anchor>` |
| Token-budgeted context around a unique symbol or anchor | `asm --from <name-or-anchor>` |
| Blast radius — what references this | `query --backlinks <name-or-anchor>` |
| Outgoing dependencies | `query --impact <name-or-anchor>` |

Unique natural symbol names work directly in `asm` and `query`. Exact anchors
remain available for repeated names; ambiguity returns sorted candidates and
Aden never guesses from fuzzy/substring suggestions.

**Flow:** retrieve known source with `read`; resolve explicit symbols with
`locate`, `understand`, `asm`, or `query`; use `grep` for discovery. `ask` is an
optional conceptual route: verify its selected anchors. Missing, clipped, or
incomplete results do not establish absence. Validate graph references with
`check . --severity Forbid`; resync drift with `heal`.

Over MCP, `ask` requires the Standard or Full surface. Essential excludes it;
use `grep`/`locate` for discovery and explicit source or graph tools for evidence.

If the optional templates are installed, see `.agent/templates/aden-guide.adoc`."#;

/// `aden agents-md [DIR]` — seed/refresh ONLY the append-only aden usage block in
/// `<DIR>/AGENTS.md`, without the full `init` scaffolding. Used by the installer
/// prompt and runnable any time against any project (ADR-004).
pub fn cmd_agents_md(target: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let action = seed_agents_md(target)?;
    println!("{action}");
    Ok(())
}

/// Seed/refresh the append-only aden block in `<target>/AGENTS.md` (ADR-004).
///
/// Guest rules: create the file if absent; if the markers already exist, replace
/// ONLY the text between them; otherwise append the block. Never touch a byte
/// outside the markers. Returns a human-readable description of what happened.
fn seed_agents_md(target: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let path = target.join("AGENTS.md");
    let block = format!("{AGENTS_BEGIN}\n{AGENTS_GUIDANCE}\n{AGENTS_END}\n");

    if !path.exists() {
        std::fs::write(&path, &block)?;
        return Ok(
            "Wrote AGENTS.md with the aden:guidance block (remove the block to opt out).".into(),
        );
    }

    let existing = std::fs::read_to_string(&path)?;
    match (existing.find(AGENTS_BEGIN), existing.find(AGENTS_END)) {
        (Some(start), Some(end_marker)) if end_marker > start => {
            // Replace in place — preserve everything outside the markers verbatim.
            let end = end_marker + AGENTS_END.len();
            let mut updated = String::with_capacity(existing.len());
            updated.push_str(&existing[..start]);
            updated.push_str(block.trim_end_matches('\n'));
            updated.push_str(&existing[end..]);
            if updated == existing {
                return Ok("AGENTS.md aden:guidance block already current — no change.".into());
            }
            std::fs::write(&path, updated)?;
            Ok("Refreshed the aden:guidance block in AGENTS.md (other content untouched).".into())
        }
        _ => {
            // No (well-formed) markers — append, separated by a blank line.
            let sep = if existing.ends_with('\n') {
                "\n"
            } else {
                "\n\n"
            };
            std::fs::write(&path, format!("{existing}{sep}{block}"))?;
            Ok(
                "Appended the aden:guidance block to AGENTS.md (remove the block to opt out)."
                    .into(),
            )
        }
    }
}

fn scaffold_rust(dir: &Path, name: &str) -> Result<(), Box<dyn std::error::Error>> {
    let cargo_toml = format!(
        r####"[package]
name = "{name}"
version = "0.1.0"
edition = "2024"
authors = [""]
license = "AGPL-3.0-or-later"
description = "{name} — Add your project description here"
repository = "https://github.com/<user>/{name}"

[dependencies]
thiserror = "2"
serde = {{ version = "1", features = ["derive"] }}

[[bin]]
name = "{name}"
path = "src/main.rs"
"####,
        name = name
    );
    std::fs::write(dir.join("Cargo.toml"), cargo_toml)?;

    let src_dir = dir.join("src");
    std::fs::create_dir_all(&src_dir)?;
    std::fs::write(
        src_dir.join("main.rs"),
        "fn main() {\n    println!(\"Hello from {}!\");\n}\n".replace("{}", name),
    )?;

    std::fs::write(dir.join(".gitignore"), "/target/\nCargo.lock\n")?;
    Ok(())
}

fn scaffold_go(dir: &Path, _name: &str) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::write(
        dir.join("go.mod"),
        "module example.com/project\n\ngo 1.24\n",
    )?;
    let main_go = r##"package main

import "fmt"

func main() {
    fmt.Println("Hello, World!")
}
"##;
    std::fs::create_dir_all(dir.join("cmd").join("server"))?;
    std::fs::write(dir.join("cmd").join("server").join("main.go"), main_go)?;
    std::fs::write(dir.join(".gitignore"), "*.exe\n*.dll\n*.so\ndist/\n")?;
    Ok(())
}

fn scaffold_js(dir: &Path, name: &str) -> Result<(), Box<dyn std::error::Error>> {
    let pkg = format!(
        r###"{{
  "name": "{name}",
  "version": "0.1.0",
  "description": "",
  "main": "src/index.ts",
  "scripts": {{
    "build": "tsc",
    "dev": "tsx watch src/index.ts"
  }},
  "devDependencies": {{
    "typescript": "^5.8"
  }}
}}"###,
        name = name
    );
    std::fs::write(dir.join("package.json"), pkg)?;
    std::fs::create_dir_all(dir.join("src"))?;
    std::fs::write(
        dir.join("src").join("index.ts"),
        "console.log('Hello, World!');\n",
    )?;
    std::fs::write(dir.join("tsconfig.json"), "\n")?;
    std::fs::write(dir.join(".gitignore"), "node_modules/\ndist/\n*.log\n")?;
    Ok(())
}

/// Initialize Aden for a target repository. The default writes only the
/// per-user index; `templates=true` opts into the legacy project scaffolding.
///
/// IMPORTANT: Templates are embedded via `include_str!`. If you modify
/// any template file under `.agent/templates/`, you MUST rebuild the
/// binary (`cargo build --workspace --release`), install it as stable
/// (`cp target/release/aden ~/.cargo/bin/aden-stable`), then re-run
/// `aden init` to propagate changes to the local workspace.
/// See CONTRIBUTING.md for the full stable binary ritual.
pub fn cmd_init(
    target: &Path,
    templates: bool,
    with_secure_refs: bool,
    agents_md: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if !templates {
        if with_secure_refs {
            return Err("--with-secure-refs requires --templates".into());
        }
        if agents_md {
            println!("{}", seed_agents_md(target)?);
        }
        println!("Initializing Aden's per-user index (no project files will be created)...");
        crate::commands::generate::cmd_gen(target, false)?;
        println!("Project ready. Normal reads auto-refresh; no .aden directory is required.");
        return Ok(());
    }

    let agent_dir = target.join(".agent");
    let templates_dir = agent_dir.join("templates");
    std::fs::create_dir_all(&templates_dir)?;

    // Reference templates (user-editable starting points — do NOT put live
    // files like context.adoc / session.adoc here; they are generated below).
    for (name, content) in [
        (
            "plan.adoc",
            include_str!("../../../../.agent/templates/plan.adoc"),
        ),
        (
            "module.adoc",
            include_str!("../../../../.agent/templates/module.adoc"),
        ),
        (
            "aden-guide.adoc",
            include_str!("../../../../.agent/templates/aden-guide.adoc"),
        ),
        (
            "style-guide.adoc",
            include_str!("../../../../.agent/templates/style-guide.adoc"),
        ),
        (
            "research.adoc",
            include_str!("../../../../.agent/templates/research.adoc"),
        ),
        (
            "constraints.adoc",
            include_str!("../../../../.agent/templates/constraints.adoc"),
        ),
        (
            "onboarding.adoc",
            include_str!("../../../../.agent/templates/onboarding.adoc"),
        ),
        (
            "protocol.adoc",
            include_str!("../../../../.agent/templates/protocol.adoc"),
        ),
        (
            "glossary.adoc",
            include_str!("../../../../.agent/templates/glossary.adoc"),
        ),
        (
            "policy.adoc",
            include_str!("../../../../.agent/templates/policy.adoc"),
        ),
        (
            "kickoff.adoc",
            include_str!("../../../../.agent/templates/kickoff.adoc"),
        ),
        (
            "design.adoc",
            include_str!("../../../../.agent/templates/design.adoc"),
        ),
        (
            "spec.adoc",
            include_str!("../../../../.agent/templates/spec.adoc"),
        ),
        (
            "task.adoc",
            include_str!("../../../../.agent/templates/task.adoc"),
        ),
        (
            "adr.adoc",
            include_str!("../../../../.agent/templates/adr.adoc"),
        ),
        (
            "runbook.adoc",
            include_str!("../../../../.agent/templates/runbook.adoc"),
        ),
        (
            "retrospective.adoc",
            include_str!("../../../../.agent/templates/retrospective.adoc"),
        ),
    ] {
        std::fs::write(templates_dir.join(name), content)?;
    }

    std::fs::write(
        agent_dir.join("README.adoc"),
        include_str!("../../../../.agent/README.adoc"),
    )?;

    // Generate live context.adoc and session.adoc from templates
    let project_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown");

    let context_tpl = include_str!("../../../../.agent/templates/context.adoc");
    let context_content = context_tpl
        .replace("{project}", project_name)
        .replace("{lang}", "unknown")
        .replace("{ai_name}", "agent")
        .replace("{standard}", "unknown")
        .replace("{edition}", "2024")
        .replace("{dependencies}", "| | |")
        .replace("agent-context-template", "agent-context");
    std::fs::write(agent_dir.join("context.adoc"), context_content)?;

    let session_tpl = include_str!("../../../../.agent/templates/session.adoc");
    let session_content = session_tpl
        .replace("{project}", project_name)
        .replace("agent-session-template", "agent-session");
    std::fs::write(agent_dir.join("session.adoc"), session_content)?;

    let onboarding_tpl = include_str!("../../../../.agent/templates/onboarding.adoc");
    let onboarding_content = onboarding_tpl
        .replace("{project}", project_name)
        .replace("agent-onboarding-template", "agent-onboarding")
        .replace("agent-context-template", "agent-context")
        .replace("agent-session-template", "agent-session");
    std::fs::write(agent_dir.join("onboarding.adoc"), onboarding_content)?;

    // Aden's built-in secure-coding constitution (ADR-002). Original AGPL text —
    // aden's own standard — written as a live `.agent` doc so every project
    // inherits it. NOT a copy of any third-party guide.
    std::fs::write(
        agent_dir.join("secure-coding.adoc"),
        include_str!("../../../../.agent/templates/secure-coding.adoc"),
    )?;

    // Optional (--with-secure-refs): scaffold secure-coding REFERENCE stubs.
    // LICENSING (ADR-002): these embedded templates contain only aden-authored
    // text — uncopyrightable facts (CWE IDs/names) and aden's own category
    // glosses — plus citations and canonical fetch URLs. They deliberately do
    // NOT bundle OWASP/MITRE prose, so no third-party copyleft text is compiled
    // into the binary. The full documents are fetched by the user from the URLs
    // in SOURCES and remain under their own licenses.
    if with_secure_refs {
        let refs_dir = agent_dir.join("secure-coding-refs");
        std::fs::create_dir_all(&refs_dir)?;
        for (name, content) in [
            (
                "cwe-top25.adoc",
                include_str!("../../../../.agent/templates/secure-refs-cwe.adoc"),
            ),
            (
                "owasp-scp.adoc",
                include_str!("../../../../.agent/templates/secure-refs-scp.adoc"),
            ),
            (
                "SOURCES.adoc",
                include_str!("../../../../.agent/templates/secure-refs-sources.adoc"),
            ),
        ] {
            std::fs::write(refs_dir.join(name), content)?;
        }
    }

    // Security-first scaffolding: contracts are build artifacts
    let aden_dir = target.join(".aden");
    std::fs::create_dir_all(&aden_dir)?;

    // ADR-003: keep the project tree correct by construction. The rebuildable
    // graph store/caches now live in the per-user data dir, but a legacy in-tree
    // store may appear (old aden, or a migration in progress) — ignore those,
    // while tracking the durable repo-coupled intent (overlays, constitution,
    // hooks, project.conf) so it travels with the repository.
    let aden_gitignore = "\
# Rebuildable artifacts — regenerated by 'aden gen', never commit (ADR-003).
store/
cache/
gen-cache.json
scan-cache.json
staging/

# Durable, repo-coupled intent — DO commit these.
!overlays/
!constitution.adoc
!hooks/
!project.conf
";
    std::fs::write(aden_dir.join(".gitignore"), aden_gitignore)?;

    // Bootstrap constitution — intentionally minimal and project-neutral.
    // Teams fill in their own CI tools, rules, and precedence. Aden is listed
    // as an available tool, not a mandatory gate.
    let constitution = r###":status: draft
:version: 1.0
:precedence: 100

[[project-constitution]]
= Project Constitution

[constitution]
== Core Directives

[rule="Forbid"]
- Never expose secrets, keys, or tokens in committed files
- Never commit generated build artifacts (contracts/, .aden/, node_modules/, target/)

[rule="Warn"]
- All code must build before commit
- All tests must pass before commit
- No TODO/unimplemented stubs in production paths

[rule="Suggest"]
- Run your project's test suite before committing
- Use aden to explore and validate context before large refactors

== Agent Hierarchy
| Human | Highest | Can override all |
| Constitution | Fixed | Defines project norms |
| Agent | Lowest | Limited scope |

== Tools Available
Aden is installed and available for context assembly and graph queries.
It is not a required CI gate unless this project explicitly adds it.

== Related
. <<project-context>>
"###;
    std::fs::write(aden_dir.join("constitution.adoc"), constitution)?;

    let aden_manifest = r###"[[manifest]]
= Aden Workspace — Private by Default

== Security Posture
Contract files (`.aden`, `.adoc` in `contracts/`) are *build artifacts*,
not source code. They must never be committed to version control.
They contain derived code signatures, source paths, and architecture metadata
that could be weaponized if exposed.

== Generated Contract Policy
. `contracts/` is always excluded from git via `.gitignore`.
. Contracts are local-only unless explicitly exported with `aden export`.
. Never share `.aden/` or `contracts/` directories.
. If a contract leaks, treat it as a credential rotation event for the repo.

== Why This Matters
A malicious actor who can modify or inject contracts can silently
redirect every downstream developer toward insecure patterns.
Contracts are part of the software supply chain. Guard them accordingly.
"###;
    std::fs::write(aden_dir.join("README.adoc"), aden_manifest)?;

    // Default exclusion rules (.adenignore)
    let adenignore = r###"# Aden Ignore — Security-first defaults
# Contracts are build artifacts; never commit them.
contracts/
.aden/
target/
.git/

# Secrets (never process)
*.pem
*.key
*.p8
*.env
.env.local
.env.*

# Editor debris
*.swp
*.swo
.vscode/
.idea/

# Build outputs (cargo/node)
node_modules/
dist/
build/

# OS files
.DS_Store
Thumbs.db
"###;
    std::fs::write(target.join(".adenignore"), adenignore)?;

    // Scaffold hooks directory with samples
    let hooks_dir = aden_dir.join("hooks");
    std::fs::create_dir_all(&hooks_dir)?;

    // Hooks are sample templates — commented out so they do not run automatically.
    // Copy to .git/hooks/ and uncomment the commands that fit your project.
    let pre_commit = r#"#!/bin/sh
# Sample Pre-Commit Hook
# Copy to .git/hooks/pre-commit and make executable: chmod +x .git/hooks/pre-commit
# Uncomment and adapt the commands that apply to your project.
#
# set -e
# <your-test-command>          # e.g. cargo test / npm test / pytest
# aden check .                 # validate knowledge graph refs (if using aden)
"#;
    std::fs::write(hooks_dir.join("pre-commit"), pre_commit)?;

    let pre_push = r#"#!/bin/sh
# Sample Pre-Push Hook
# Copy to .git/hooks/pre-push and make executable: chmod +x .git/hooks/pre-push
# Uncomment and adapt the commands that apply to your project.
#
# set -e
# <your-build-command>         # e.g. cargo build / npm run build
# <your-lint-command>          # e.g. cargo clippy / eslint / flake8
# aden gen src/ --auto         # regenerate knowledge graph contracts (if using aden)
"#;
    std::fs::write(hooks_dir.join("pre-push"), pre_push)?;

    // Scaffold a starter NOTICE.md for accreditation — language-agnostic
    let notice = r###"# Third-Party Dependencies

This project uses open-source packages. Keep this file current whenever
dependencies change so consumers can verify license compatibility.

## Generating Attribution

Depending on your project's language/package manager:

- **Rust/Cargo:**   `aden licenses --out NOTICE.md` (reads Cargo.lock)
- **Node/npm:**     `npx license-checker --out NOTICE.md`
- **Python:**       `pip-licenses --format=markdown > NOTICE.md`
- **Go:**           `go-licenses save ./... --save_path=NOTICE.md`

Always verify that third-party licenses are compatible with your project's license.
"###;
    std::fs::write(target.join(".aden").join("NOTICE.md"), notice)?;

    println!("Initialized .agent/ in {}", target.display());
    println!("Generated .adenignore with security-first defaults.");
    println!(
        "Generated {} template files.",
        templates_dir.read_dir()?.count()
    );
    println!("Wrote .agent/secure-coding.adoc — aden's built-in secure-coding standard.");
    if with_secure_refs {
        println!(
            "Wrote .agent/secure-coding-refs/ — CWE/OWASP reference stubs + citations (fetch full text from the URLs in SOURCES.adoc)."
        );
    }
    println!("Sample hooks: .aden/hooks/pre-commit, .aden/hooks/pre-push");

    // ADR-004: opt-in, append-only aden guidance block in the repo-root AGENTS.md.
    if agents_md {
        match seed_agents_md(target) {
            Ok(action) => println!("{action}"),
            Err(e) => eprintln!("Note: could not update AGENTS.md: {e}"),
        }
    }

    // Compile the project into the knowledge graph (the per-user store)
    println!("\nBuilding the knowledge graph...");
    match crate::commands::generate::cmd_gen(target, false) {
        Ok(_) => {
            println!("✅ Knowledge graph built (per-user store; see `aden store path`).");
            println!("✅ Project is ready. Run 'aden status' to check health.");
        }
        Err(e) => {
            eprintln!("Note: Could not build the knowledge graph: {}", e);
            println!("You can run 'aden gen' later to build it.");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::AGENTS_GUIDANCE;

    #[test]
    fn generated_agent_guidance_prefers_direct_safe_symbol_navigation() {
        assert!(AGENTS_GUIDANCE.contains("asm --from <name-or-anchor>"));
        assert!(AGENTS_GUIDANCE.contains("query --impact <name-or-anchor>"));
        assert!(AGENTS_GUIDANCE.contains("Unique natural symbol names work directly"));
        assert!(AGENTS_GUIDANCE.contains("ambiguity returns sorted candidates"));
        assert!(AGENTS_GUIDANCE.contains("never guesses"));
        assert!(!AGENTS_GUIDANCE.contains("take the enclosing symbol →"));
    }
}
