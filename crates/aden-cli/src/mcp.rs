// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later
//! MCP (Model Context Protocol) integration installer and stdio entry.
//!
//! Hosts should launch this same `aden` binary as `aden mcp stdio`. Standalone
//! `aden-mcp` remains valid when `--binary` points at it. Configures Amp,
//! Antigravity, opencode, Claude Code, Cursor, Codex, Zed, Windsurf, and Grok.

use serde_json::Value;
use std::path::{Path, PathBuf};
use toml_edit::{
    Array as TomlArray, DocumentMut, Item as TomlItem, Table as TomlTable, value as toml_value,
};

const DEFAULT_SERVER_NAME: &str = "aden";

/// Supported MCP platforms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Platform {
    Amp,
    Antigravity,
    OpenCode,
    ClaudeCode,
    Cursor,
    Codex,
    Zed,
    Windsurf,
    Grok,
}

impl Platform {
    pub fn all() -> &'static [Platform] {
        &[
            Platform::Amp,
            Platform::Antigravity,
            Platform::OpenCode,
            Platform::ClaudeCode,
            Platform::Cursor,
            Platform::Codex,
            Platform::Zed,
            Platform::Windsurf,
            Platform::Grok,
        ]
    }

    pub fn from_name(name: &str) -> Option<Platform> {
        match name.to_lowercase().as_str() {
            "amp" | "ampcode" | "amp-code" => Some(Platform::Amp),
            "antigravity" | "anti-gravity" => Some(Platform::Antigravity),
            "opencode" | "open-code" | "open_code" => Some(Platform::OpenCode),
            "claude" | "claude-code" | "claudecode" => Some(Platform::ClaudeCode),
            "cursor" => Some(Platform::Cursor),
            "codex" | "openai-codex" | "openai_codex" => Some(Platform::Codex),
            "zed" => Some(Platform::Zed),
            "windsurf" | "windsurf-editor" => Some(Platform::Windsurf),
            "grok" | "grok-tui" | "grok-build" => Some(Platform::Grok),
            _ => None,
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Platform::Amp => "Amp",
            Platform::Antigravity => "Antigravity",
            Platform::OpenCode => "opencode",
            Platform::ClaudeCode => "Claude Code",
            Platform::Cursor => "Cursor",
            Platform::Codex => "Codex (OpenAI)",
            Platform::Zed => "Zed",
            Platform::Windsurf => "Windsurf",
            Platform::Grok => "Grok",
        }
    }

    /// Config file locations, ordered by preference (project-local first).
    pub fn config_paths(&self) -> Vec<PathBuf> {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("~"));
        match self {
            // Amp stores MCP servers in its normal user/workspace settings,
            // under the literal `amp.mcpServers` setting key. JSONC is also
            // supported by Amp; plain JSON is the safe write target because
            // Aden's config merger preserves JSON values, not comments.
            // User scope: XDG `~/.config/amp` plus Windows `%APPDATA%\amp`.
            Platform::Amp => {
                let mut paths = vec![
                    PathBuf::from(".amp/settings.json"),
                    PathBuf::from(".amp/settings.jsonc"),
                ];
                paths.extend(user_config_candidates(
                    &home,
                    &["amp", "settings.json"],
                    &["amp", "settings.jsonc"],
                ));
                paths
            }
            // Current Antigravity App, IDE, and CLI share the user config.
            // Workspace configuration is opt-in through --scope project.
            // https://antigravity.google/docs/mcp
            Platform::Antigravity => vec![
                PathBuf::from(".agents/mcp_config.json"),
                home.join(".gemini/config/mcp_config.json"),
            ],
            Platform::OpenCode => {
                let mut paths = vec![
                    PathBuf::from(".opencode/opencode.json"),
                    PathBuf::from(".opencode/opencode.jsonc"),
                ];
                paths.extend(user_config_candidates(
                    &home,
                    &["opencode", "opencode.json"],
                    &["opencode", "opencode.jsonc"],
                ));
                paths
            }
            // Claude Code reads MCP servers from a project-scoped `.mcp.json`
            // (committed, discoverable) — NOT `~/.claude/settings.json`. We write
            // only the project file and never rewrite the user's `~/.claude.json`
            // state; for a user-scoped install use `claude mcp add aden -s user
            // -- aden mcp stdio`.
            Platform::ClaudeCode => vec![PathBuf::from(".mcp.json")],
            Platform::Cursor => vec![
                PathBuf::from(".cursor/mcp.json"),
                home.join(".cursor/mcp.json"),
            ],
            // Codex reads MCP servers from a TOML config (`[mcp_servers.<id>]`),
            // not JSON. Project-scoped `.codex/config.toml` is honored in trusted
            // projects; the user file is `~/.codex/config.toml`.
            Platform::Codex => vec![
                PathBuf::from(".codex/config.toml"),
                home.join(".codex/config.toml"),
            ],
            Platform::Zed => {
                let mut paths = vec![PathBuf::from(".zed/settings.json")];
                paths.extend(user_config_candidates(
                    &home,
                    &["zed", "settings.json"],
                    &[],
                ));
                paths
            }
            // Windsurf (Cascade) reads only a single user-global config at
            // `~/.codeium/windsurf/mcp_config.json` — there is no project scope.
            Platform::Windsurf => vec![home.join(".codeium/windsurf/mcp_config.json")],
            // Grok reads `[mcp_servers.<id>]` from TOML. Project-scoped
            // `.grok/config.toml` wins; the user file is `~/.grok/config.toml`.
            Platform::Grok => vec![
                PathBuf::from(".grok/config.toml"),
                home.join(".grok/config.toml"),
            ],
        }
    }

    /// True if the platform appears installed. For Claude Code this means the
    /// user-global signal (`~/.claude.json` / `~/.claude/`) — NOT a project
    /// `.mcp.json`, which is the file the installer itself creates and so can
    /// never be a reliable "is it installed" probe. Other platforms detect via
    /// their config files/directories existing.
    pub fn is_detected(&self) -> bool {
        match self {
            Platform::Amp => {
                executable_on_path("amp").is_some()
                    || self.config_paths().iter().any(|p| p.exists())
            }
            Platform::ClaudeCode => {
                claude_code_installed() || self.config_paths().iter().any(|p| p.exists())
            }
            _ => self.config_paths().iter().any(|p| p.exists()),
        }
    }

    /// True if this platform's config file is TOML rather than JSON.
    pub fn is_toml(&self) -> bool {
        matches!(self, Platform::Codex | Platform::Grok)
    }

    /// The config key/table under which MCP servers live for this platform.
    /// For TOML platforms (Codex) this is the table name (`mcp_servers`).
    pub fn server_config_key(&self) -> &'static str {
        match self {
            Platform::Amp => "amp.mcpServers",
            Platform::OpenCode => "mcp",
            Platform::Antigravity
            | Platform::ClaudeCode
            | Platform::Cursor
            | Platform::Windsurf => "mcpServers",
            Platform::Codex | Platform::Grok => "mcp_servers",
            Platform::Zed => "context_servers",
        }
    }

    /// The JSON value to insert for the aden MCP server. Only valid for
    /// JSON-config platforms; TOML platforms (Codex) are handled separately.
    ///
    /// Project path is **not** baked into args: the server auto-detects the open
    /// workspace via MCP Roots / host env (zero-friction). `project` is retained
    /// for API compatibility with callers but unused for launch args.
    pub fn aden_config(&self, binary: &str, _project: &str, surface: Option<&str>) -> Value {
        // Bake the requested tool surface into the launch ARGS (cross-platform;
        // not every client passes an `env` block). The stdio server is either
        // `aden mcp stdio` (same CLI binary) or standalone `aden-mcp`.
        // Omitted surface => server default. No project path — roots auto-detect.
        let args = mcp_stdio_args(binary, surface);
        match self {
            Platform::Amp => serde_json::json!({
                "command": binary,
                "args": args,
            }),
            Platform::OpenCode => {
                let mut command = vec![binary.to_string()];
                command.extend(args.iter().cloned());
                serde_json::json!({
                    "type": "local",
                    "command": command,
                    "enabled": true,
                })
            }
            Platform::Antigravity
            | Platform::ClaudeCode
            | Platform::Cursor
            | Platform::Windsurf => serde_json::json!({
                "command": binary,
                "args": args,
            }),
            // Zed requires `source: "custom"` for manually-declared servers.
            Platform::Zed => serde_json::json!({
                "source": "custom",
                "command": binary,
                "args": args,
            }),
            Platform::Codex | Platform::Grok => {
                unreachable!("TOML platforms are handled by the TOML install path")
            }
        }
    }
}

/// True when `binary` is the Aden CLI (`aden` / `aden.exe`), not the standalone
/// `aden-mcp` director.
fn is_aden_cli_name(binary: &str) -> bool {
    // Configuration may refer to a Windows executable from a Unix host (WSL,
    // imported settings). Native Path parsing would treat backslashes as part
    // of the filename there and omit the CLI's required `mcp stdio` arguments.
    let name = binary.rsplit(['/', '\\']).next().unwrap_or(binary);
    name.eq_ignore_ascii_case("aden") || name.eq_ignore_ascii_case("aden.exe")
}

/// Launch args for an MCP stdio server. The CLI binary needs `mcp stdio`;
/// standalone `aden-mcp` takes only optional `--surface`.
fn mcp_stdio_args(binary: &str, surface: Option<&str>) -> Vec<String> {
    let mut args = Vec::new();
    if is_aden_cli_name(binary) {
        args.push("mcp".to_string());
        args.push("stdio".to_string());
    }
    if let Some(s) = surface {
        args.push("--surface".to_string());
        args.push(s.to_string());
    }
    args
}

/// Install scope: user-global vs project-local.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    User,
    Project,
}

impl Scope {
    pub fn from_name(name: &str) -> Option<Scope> {
        match name.to_lowercase().as_str() {
            "user" | "global" | "u" => Some(Scope::User),
            "project" | "local" | "p" => Some(Scope::Project),
            _ => None,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Scope::User => "user",
            Scope::Project => "project",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Preset {
    Explore,
    Verify,
    Admin,
}

impl Preset {
    fn from_name(name: &str) -> Option<Preset> {
        match name.to_lowercase().as_str() {
            "explore" | "plan" | "read" | "nav" | "navigate" => Some(Preset::Explore),
            "verify" | "validate" | "change" | "implement" | "impl" => Some(Preset::Verify),
            "admin" | "ops" | "full" => Some(Preset::Admin),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Preset::Explore => "explore",
            Preset::Verify => "verify",
            Preset::Admin => "admin",
        }
    }

    fn default_name(self) -> &'static str {
        match self {
            Preset::Explore => "aden-explore",
            Preset::Verify => "aden-verify",
            Preset::Admin => "aden-admin",
        }
    }

    fn default_surface(self) -> &'static str {
        match self {
            Preset::Explore => "essential",
            Preset::Verify => "standard",
            Preset::Admin => "full",
        }
    }
}

/// The default is one user-global server. `aden-mcp` selects the active
/// repository from MCP Roots or the host workspace at runtime, so a global
/// registration works across folders without baking a project path into config.
/// `--scope project` remains available for an explicitly repository-bound setup.
fn default_scope(_platform: &Platform) -> Scope {
    Scope::User
}

/// True if Claude Code appears installed on this machine — the user-global
/// signal (`~/.claude.json` or `~/.claude/`), independent of any project
/// `.mcp.json`. This is what lets `aden mcp install`/`list` recognize Claude
/// Code even before a project file exists.
fn claude_code_installed() -> bool {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("~"));
    home.join(".claude.json").exists() || home.join(".claude").is_dir()
}

/// True if a JSON config object holds a server named `name` under `key`.
fn json_has_server(cfg: &Value, key: &str, name: &str) -> bool {
    cfg.get(key)
        .and_then(|v| v.as_object())
        .map(|m| m.contains_key(name))
        .unwrap_or(false)
}

/// True if a server is registered as a user-scoped MCP server in `~/.claude.json`.
/// Read-only — never rewrites the file.
fn claude_user_configured(server_name: &str) -> bool {
    let Some(home) = dirs::home_dir() else {
        return false;
    };
    let path = home.join(".claude.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return false;
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(cfg) => json_has_server(&cfg, "mcpServers", server_name),
        Err(_) => false,
    }
}

/// Run the `claude` CLI with the given args. Returns a friendly error if the
/// binary is missing or the command fails.
fn run_claude_cli(args: &[&str]) -> Result<(), String> {
    let output = std::process::Command::new("claude")
        .args(args)
        .output()
        .map_err(|e| {
            format!(
                "could not run the `claude` CLI ({e}). Install Claude Code (or add it to PATH), \
                 or pass --scope project to write a local .mcp.json instead."
            )
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`claude {}` failed: {}",
            args.join(" "),
            stderr.trim()
        ));
    }
    Ok(())
}

/// Install aden as a user-scoped Claude Code MCP server via the `claude` CLI.
/// We shell out rather than hand-edit the large, stateful `~/.claude.json`.
fn install_claude_user(
    binary: &str,
    surface: Option<&str>,
    server_name: &str,
    dry_run: bool,
) -> Result<(), String> {
    if claude_user_configured(server_name) {
        println!("  ✓ {server_name} already configured (user scope) in ~/.claude.json");
        println!(
            "    To re-add: aden mcp uninstall --platform claude --scope user --name {server_name}, then install again."
        );
        return Ok(());
    }
    let mut owned = vec![
        "mcp".to_string(),
        "add".to_string(),
        server_name.to_string(),
        "-s".to_string(),
        "user".to_string(),
        "--".to_string(),
        binary.to_string(),
    ];
    owned.extend(mcp_stdio_args(binary, surface));
    let args: Vec<_> = owned.iter().map(String::as_str).collect();
    if dry_run {
        println!("  [dry-run] Would run: claude {}", owned.join(" "));
        return Ok(());
    }
    run_claude_cli(&args)?;
    println!(
        "  ✓ Configured (user scope) via: claude {}",
        owned.join(" ")
    );
    Ok(())
}

/// Remove the user-scoped Claude Code MCP server via the `claude` CLI.
fn uninstall_claude_user(server_name: &str, dry_run: bool) -> Result<(), String> {
    if !claude_user_configured(server_name) {
        println!("  ✗ {server_name} was not configured (user scope) in ~/.claude.json");
        return Ok(());
    }
    if dry_run {
        println!("  [dry-run] Would run: claude mcp remove {server_name} -s user");
        return Ok(());
    }
    run_claude_cli(&["mcp", "remove", server_name, "-s", "user"])?;
    println!("  ✓ Removed {server_name} (user scope) via: claude mcp remove {server_name} -s user");
    Ok(())
}

/// Pick the config file path for an explicit scope: project = first relative
/// path, user = first absolute (home) path. Falls back to the platform's
/// primary path when one form is unavailable.
fn config_path_for_scope(platform: &Platform, scope: Scope) -> PathBuf {
    let paths = platform.config_paths();
    let pick = |abs: bool| paths.iter().find(|p| p.is_absolute() == abs).cloned();
    match scope {
        Scope::Project => pick(false).or_else(|| pick(true)),
        Scope::User => pick(true).or_else(|| pick(false)),
    }
    .unwrap_or_else(|| paths[0].clone())
}

fn config_path_for_install(platform: &Platform, scope: Scope, project: &Path) -> PathBuf {
    let selected = config_path_for_scope(platform, scope);
    if selected.is_relative() {
        project.join(selected)
    } else {
        selected
    }
}

/// Make a path absolute without requiring it to exist.
fn absolute_path(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|e| e.to_string())
    }
}

/// Resolve an executable through PATH without adding a dependency.
fn executable_on_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    })
}

/// Read a JSON config file, or return an empty object.
fn read_config(path: &Path) -> Result<Value, String> {
    if !path.exists() {
        return Ok(Value::Object(Default::default()));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("Failed to read {}: {}", path.display(), e))?;

    serde_json::from_str(&text).map_err(|e| {
        format!(
            "Invalid JSON in {}: {}\n\
            Note: JSONC files (with comments) are not supported. \
            Please convert to plain JSON or edit manually.",
            path.display(),
            e
        )
    })
}

/// Write a JSON config file atomically (temp + rename).
fn write_config(path: &Path, value: &Value) -> Result<(), String> {
    let json = serde_json::to_string_pretty(value)
        .map_err(|e| format!("JSON serialization failed: {}", e))?;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create directory {}: {}", parent.display(), e))?;
    }

    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, json + "\n")
        .map_err(|e| format!("Failed to write temp file {}: {}", tmp.display(), e))?;

    std::fs::rename(&tmp, path).map_err(|e| {
        format!(
            "Failed to rename {} to {}: {}",
            tmp.display(),
            path.display(),
            e
        )
    })?;

    Ok(())
}

/// Read a TOML config file as an editable document, or return an empty one.
/// `toml_edit` preserves the user's existing keys, comments, and formatting.
fn read_toml(path: &Path) -> Result<DocumentMut, String> {
    if !path.exists() {
        return Ok(DocumentMut::new());
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("Failed to read {}: {}", path.display(), e))?;
    text.parse::<DocumentMut>()
        .map_err(|e| format!("Invalid TOML in {}: {}", path.display(), e))
}

/// Write a TOML document atomically (temp + rename).
fn write_toml(path: &Path, doc: &DocumentMut) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create directory {}: {}", parent.display(), e))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, doc.to_string())
        .map_err(|e| format!("Failed to write temp file {}: {}", tmp.display(), e))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        format!(
            "Failed to rename {} to {}: {}",
            tmp.display(),
            path.display(),
            e
        )
    })?;
    Ok(())
}

/// User-scope config candidates: XDG `~/.config/...` first, then Windows
/// `%APPDATA%\...` when distinct. Existing files win via [`active_config_path`].
fn user_config_candidates(home: &Path, primary: &[&str], alternate: &[&str]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let push_under = |base: PathBuf, segments: &[&str], out: &mut Vec<PathBuf>| {
        if segments.is_empty() {
            return;
        }
        let mut path = base;
        for segment in segments {
            path = path.join(segment);
        }
        if !out.iter().any(|existing| existing == &path) {
            out.push(path);
        }
    };
    push_under(home.join(".config"), primary, &mut out);
    if !alternate.is_empty() {
        push_under(home.join(".config"), alternate, &mut out);
    }
    if let Some(appdata) = std::env::var_os("APPDATA").map(PathBuf::from) {
        push_under(appdata.clone(), primary, &mut out);
        if !alternate.is_empty() {
            push_under(appdata, alternate, &mut out);
        }
    }
    out
}

/// Build one `[mcp_servers.<name>]` TOML table for Codex.
/// Project path is not baked — workspace auto-detect (see [`Platform::aden_config`]).
fn codex_server_table(binary: &str, _project: &str, surface: Option<&str>) -> TomlTable {
    let mut tbl = TomlTable::new();
    tbl["command"] = toml_value(binary);
    let mut args = TomlArray::new();
    for arg in mcp_stdio_args(binary, surface) {
        args.push(arg);
    }
    tbl["args"] = toml_value(args);
    tbl
}

/// Return the first existing config path, or the first config path if none exist.
fn active_config_path(platform: &Platform) -> PathBuf {
    platform
        .config_paths()
        .into_iter()
        .find(|p| p.exists())
        .unwrap_or_else(|| platform.config_paths()[0].clone())
}

/// Check whether aden is already configured at the given path.
fn is_configured_at(path: &Path, platform: &Platform, server_name: &str) -> Result<bool, String> {
    if !path.exists() {
        return Ok(false);
    }
    let key = platform.server_config_key();
    if platform.is_toml() {
        let doc = read_toml(path)?;
        return Ok(doc
            .get(key)
            .and_then(|t| t.as_table())
            .map(|t| t.contains_key(server_name))
            .unwrap_or(false));
    }
    let cfg = read_config(path)?;
    Ok(json_has_server(&cfg, key, server_name))
}

/// Install aden MCP into one platform.
fn install_platform(
    platform: &Platform,
    binary: &Path,
    project: &Path,
    requested_scope: Option<Scope>,
    surface: Option<&str>,
    server_name: &str,
    dry_run: bool,
) -> Result<(), String> {
    let binary = binary.to_string_lossy();
    let project = project.to_string_lossy();

    // Claude Code, user scope: register globally via the `claude` CLI rather
    // than writing a project file (the canonical, common-case install).
    let scope = requested_scope.unwrap_or_else(|| default_scope(platform));
    if matches!(platform, Platform::ClaudeCode) && scope == Scope::User {
        return install_claude_user(&binary, surface, server_name, dry_run);
    }

    // Scope is a policy decision, not "whichever config happens to exist".
    // Resolve project-local paths against --project rather than process CWD.
    let config_path = config_path_for_install(platform, scope, Path::new(project.as_ref()));
    let key = platform.server_config_key();

    if platform.is_toml() {
        let mut doc = read_toml(&config_path)?;
        // Ensure the [mcp_servers] table exists, then set [mcp_servers.<name>].
        // Mark the parent implicit so a fresh config renders just the
        // `[mcp_servers.<name>]` subtable, not a redundant empty `[mcp_servers]`.
        if !doc.get(key).map(|t| t.is_table()).unwrap_or(false) {
            let mut parent = TomlTable::new();
            parent.set_implicit(true);
            doc[key] = TomlItem::Table(parent);
        }
        doc[key][server_name] = TomlItem::Table(codex_server_table(&binary, &project, surface));

        if dry_run {
            println!("  [dry-run] Would write: {}", config_path.display());
            return Ok(());
        }
        write_toml(&config_path, &doc)?;
        println!("  ✓ Configured: {}", config_path.display());
        return Ok(());
    }

    let mut cfg = read_config(&config_path)?;

    // Ensure the server config key exists as an object
    if !cfg.get(key).map(|v| v.is_object()).unwrap_or(false) {
        cfg[key] = Value::Object(Default::default());
    }

    // Merge or create the requested server entry.
    if let Some(Value::Object(servers)) = cfg.get_mut(key) {
        let aden_value = platform.aden_config(&binary, &project, surface);
        servers.insert(server_name.to_string(), aden_value);
    }

    if dry_run {
        println!("  [dry-run] Would write: {}", config_path.display());
        return Ok(());
    }

    write_config(&config_path, &cfg)?;
    println!("  ✓ Configured: {}", config_path.display());
    Ok(())
}

/// Remove aden MCP from one platform.
fn uninstall_platform(
    platform: &Platform,
    project: Option<&Path>,
    requested_scope: Option<Scope>,
    server_name: &str,
    dry_run: bool,
) -> Result<(), String> {
    let scope = requested_scope.unwrap_or_else(|| default_scope(platform));
    if matches!(platform, Platform::ClaudeCode) && scope == Scope::User {
        return uninstall_claude_user(server_name, dry_run);
    }

    // Project-scoped uninstall must resolve relative client config paths
    // against the same `--project` directory used by install, never CWD.
    let config_path = match (scope, project) {
        (Scope::Project, Some(project)) => config_path_for_install(platform, scope, project),
        _ => config_path_for_scope(platform, scope),
    };
    if !config_path.exists() {
        println!("  ✗ No config file: {}", config_path.display());
        return Ok(());
    }

    let key = platform.server_config_key();

    if platform.is_toml() {
        let mut doc = read_toml(&config_path)?;
        let changed = doc
            .get_mut(key)
            .and_then(|t| t.as_table_mut())
            .map(|t| t.remove(server_name).is_some())
            .unwrap_or(false);
        if !changed {
            println!(
                "  ✗ {server_name} was not configured in: {}",
                config_path.display()
            );
            return Ok(());
        }
        if dry_run {
            println!("  [dry-run] Would update: {}", config_path.display());
            return Ok(());
        }
        write_toml(&config_path, &doc)?;
        println!("  ✓ Removed {server_name} from: {}", config_path.display());
        return Ok(());
    }

    let mut cfg = read_config(&config_path)?;

    let changed = match cfg.get_mut(key) {
        Some(Value::Object(servers)) => servers.remove(server_name).is_some(),
        _ => false,
    };

    if !changed {
        println!(
            "  ✗ {server_name} was not configured in: {}",
            config_path.display()
        );
        return Ok(());
    }

    if dry_run {
        println!("  [dry-run] Would update: {}", config_path.display());
        return Ok(());
    }

    write_config(&config_path, &cfg)?;
    println!("  ✓ Removed {server_name} from: {}", config_path.display());
    Ok(())
}

// ── Public commands ──────────────────────────────────────────────

/// Parse an optional `--scope` value, exiting with a clear message on a bad value.
fn parse_scope(scope_name: Option<&str>) -> Option<Scope> {
    match scope_name {
        None => None,
        Some(s) => match Scope::from_name(s) {
            Some(scope) => Some(scope),
            None => {
                eprintln!("Unknown scope '{s}'. Use 'user' (global) or 'project' (local).");
                std::process::exit(1);
            }
        },
    }
}

fn parse_preset(preset_name: Option<&str>) -> Result<Option<Preset>, String> {
    match preset_name {
        None => Ok(None),
        Some(s) => Preset::from_name(s)
            .map(Some)
            .ok_or_else(|| format!("invalid --preset '{s}'; expected explore | verify | admin")),
    }
}

fn validate_server_name(name: Option<&str>) -> Result<String, String> {
    let name = name.unwrap_or(DEFAULT_SERVER_NAME);
    if name.is_empty() {
        return Err("--name cannot be empty".to_string());
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "invalid --name '{name}'; use only ASCII letters, numbers, '-' or '_'"
        ));
    }
    Ok(name.to_string())
}

fn validate_surface(surface: Option<&str>) -> Result<Option<&str>, String> {
    if let Some(s) = surface
        && !matches!(s, "essential" | "standard" | "full")
    {
        return Err(format!(
            "invalid --surface '{s}'; expected essential | standard | full"
        ));
    }
    Ok(surface)
}

fn resolve_install_profile<'a>(
    preset: Option<Preset>,
    surface: Option<&'a str>,
    server_name: Option<&str>,
) -> Result<(String, Option<&'a str>), String> {
    let name = server_name.or_else(|| preset.map(Preset::default_name));
    let surface = surface.or_else(|| preset.map(Preset::default_surface));
    Ok((validate_server_name(name)?, validate_surface(surface)?))
}

fn resolve_server_name(
    preset: Option<Preset>,
    server_name: Option<&str>,
) -> Result<String, String> {
    validate_server_name(server_name.or_else(|| preset.map(Preset::default_name)))
}

/// Install aden MCP into selected platforms.
#[allow(clippy::too_many_arguments)] // CLI install flags map 1:1 to subcommand args
pub fn run_install(
    names: &[String],
    binary_override: Option<&Path>,
    project_override: Option<&Path>,
    scope_name: Option<&str>,
    surface: Option<&str>,
    preset_name: Option<&str>,
    server_name: Option<&str>,
    all: bool,
    dry_run: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let scope = parse_scope(scope_name);
    let preset = parse_preset(preset_name)?;
    let (server_name, surface) = resolve_install_profile(preset, surface, server_name)?;

    // Resolve platforms
    let platforms: Vec<Platform> = if names.is_empty() {
        if all {
            Platform::all().to_vec()
        } else {
            Platform::all()
                .iter()
                .copied()
                .filter(|p| p.is_detected())
                .collect()
        }
    } else {
        let mut out = Vec::new();
        for name in names {
            match Platform::from_name(name) {
                Some(p) => out.push(p),
                None => {
                    eprintln!("Unknown platform '{}'. Supported:", name);
                    for p in Platform::all() {
                        eprintln!("  - {}", p.display_name());
                    }
                    std::process::exit(1);
                }
            }
        }
        out
    };

    if platforms.is_empty() {
        println!("No platforms detected. Use --all to install for all supported platforms.");
        println!("Supported platforms:");
        for p in Platform::all() {
            println!(
                "  - {} (config: {})",
                p.display_name(),
                p.config_paths()[0].display()
            );
        }
        return Ok(());
    }

    // Prefer this `aden` binary as the stdio server so hosts launch the same
    // exe we just installed. Standalone `aden-mcp` remains valid via --binary
    // or as a fallback when current_exe is not the CLI.
    let binary = if let Some(b) = binary_override {
        let resolved = absolute_path(b)?;
        if !resolved.is_file() {
            return Err(format!("MCP binary does not exist: {}", resolved.display()).into());
        }
        resolved
    } else {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        if is_aden_cli_name(&exe.to_string_lossy()) {
            exe
        } else {
            let mcp_name = if cfg!(windows) {
                "aden-mcp.exe"
            } else {
                "aden-mcp"
            };
            exe.parent()
                .map(|d| d.join(mcp_name))
                .filter(|p| p.is_file())
                .or_else(|| executable_on_path(mcp_name))
                .ok_or_else(|| {
                    format!("Could not find aden or {mcp_name} to register as the MCP server.")
                })?
        }
    };

    // Resolve project
    let project = if let Some(p) = project_override {
        p.to_path_buf()
    } else {
        std::env::current_dir()?
    };
    let project = absolute_path(&project)?;

    println!("Installing aden MCP server...");
    println!("  Name   : {server_name}");
    if let Some(preset) = preset {
        println!("  Preset : {}", preset.label());
    }
    println!("  Binary : {}", binary.display());
    println!("  Project: {}", project.display());
    println!("  Surface: {}", surface.unwrap_or("essential (default)"));
    if dry_run {
        println!("  Mode   : dry-run (no changes written)");
    }
    println!();

    let mut ok = 0;
    let mut fail = 0;

    for platform in &platforms {
        let eff = scope.unwrap_or_else(|| default_scope(platform));
        println!(
            "Platform: {} ({} scope)",
            platform.display_name(),
            eff.label()
        );
        match install_platform(
            platform,
            &binary,
            &project,
            scope,
            surface,
            &server_name,
            dry_run,
        ) {
            Ok(()) => ok += 1,
            Err(e) => {
                eprintln!("  Error: {}", e);
                fail += 1;
            }
        }
    }

    println!();
    if dry_run {
        println!("Dry-run complete. {} platform(s) would be configured.", ok);
    } else {
        println!("Done. Configured {} platform(s). {} failed.", ok, fail);
        if ok > 0 {
            println!();
            println!("Important: Restart your AI agent platform for changes to take effect.");
        }
    }

    if fail > 0 {
        return Err(std::io::Error::other(format!(
            "MCP installation failed for {fail} platform(s)"
        ))
        .into());
    }
    Ok(())
}

/// Remove aden MCP from selected platforms.
pub fn run_uninstall(
    names: &[String],
    project: Option<&Path>,
    scope_name: Option<&str>,
    preset_name: Option<&str>,
    server_name: Option<&str>,
    all: bool,
    dry_run: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let scope = parse_scope(scope_name);
    let project = project.map(absolute_path).transpose()?;
    let preset = parse_preset(preset_name)?;
    let server_name = resolve_server_name(preset, server_name)?;
    let platforms: Vec<Platform> = if names.is_empty() {
        if all {
            Platform::all().to_vec()
        } else {
            let detected: Vec<_> = Platform::all()
                .iter()
                .copied()
                .filter(|p| p.is_detected())
                .collect();
            if detected.is_empty() {
                println!(
                    "No platforms detected. Use --all to uninstall from all supported platforms."
                );
                return Ok(());
            }
            detected
        }
    } else {
        let mut out = Vec::new();
        for name in names {
            match Platform::from_name(name) {
                Some(p) => out.push(p),
                None => {
                    eprintln!("Unknown platform '{}'.", name);
                    std::process::exit(1);
                }
            }
        }
        out
    };

    if dry_run {
        println!("Uninstalling aden MCP (dry-run)...\n");
    } else {
        println!("Uninstalling aden MCP...\n");
    }

    let mut ok = 0;
    let mut fail = 0;

    for platform in &platforms {
        let eff = scope.unwrap_or_else(|| default_scope(platform));
        println!(
            "Platform: {} ({} scope)",
            platform.display_name(),
            eff.label()
        );
        match uninstall_platform(platform, project.as_deref(), scope, &server_name, dry_run) {
            Ok(()) => ok += 1,
            Err(e) => {
                eprintln!("  Error: {}", e);
                fail += 1;
            }
        }
    }

    println!();
    if dry_run {
        println!("Dry-run complete. {} platform(s) would be updated.", ok);
    } else {
        println!("Done. Updated {} platform(s). {} failed.", ok, fail);
    }

    if fail > 0 {
        return Err(
            std::io::Error::other(format!("MCP uninstall failed for {fail} platform(s)")).into(),
        );
    }
    Ok(())
}

/// List all supported platforms and their status.
pub fn run_list(
    preset_name: Option<&str>,
    server_name: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let preset = parse_preset(preset_name)?;
    let server_name = resolve_server_name(preset, server_name)?;
    println!("Supported MCP Platforms");
    println!("Server name: {server_name}");
    if let Some(preset) = preset {
        println!("Preset: {}", preset.label());
    }
    println!("══════════════════════════════════════════════════════════════════");
    println!(
        "{:<18} {:<10} {:<12} Config Path",
        "Platform", "Detected", "Configured"
    );
    println!("──────────────────────────────────────────────────────────────────");

    for platform in Platform::all() {
        let detected = platform.is_detected();

        // Claude Code is normally user-scoped (`~/.claude.json` via
        // `claude mcp add`); fall back to a project `.mcp.json` if present.
        let (configured, path_str) = if matches!(platform, Platform::ClaudeCode) {
            let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("~"));
            let user_json = home.join(".claude.json");
            let project_cfg = active_config_path(platform);
            let project_configured = project_cfg.exists()
                && is_configured_at(&project_cfg, platform, &server_name).unwrap_or(false);
            if claude_user_configured(&server_name) {
                (true, format!("{} (user scope)", user_json.display()))
            } else if project_configured {
                (true, format!("{} (project scope)", project_cfg.display()))
            } else {
                (
                    false,
                    format!("{} (user scope via `claude mcp add`)", user_json.display()),
                )
            }
        } else {
            // List the same user-global location that a default install writes.
            // Do not let an unrelated project config make a global installation
            // look absent when the command is run from another folder.
            let config_path = config_path_for_scope(platform, default_scope(platform));
            let configured = config_path.exists()
                && is_configured_at(&config_path, platform, &server_name).unwrap_or(false);
            let path_str = if config_path.exists() {
                config_path.display().to_string()
            } else {
                format!("{} (not yet created)", config_path.display())
            };
            (configured, path_str)
        };

        let det_str = if detected { "✓" } else { "✗" };
        let cfg_str = if configured { "✓" } else { "✗" };

        println!(
            "{:<18} {:<10} {:<12} {}",
            platform.display_name(),
            det_str,
            cfg_str,
            path_str
        );
    }

    println!();
    println!("Legend:");
    println!("  Detected   – config file or directory exists for this platform");
    println!("  Configured – named MCP server is present in the config");
    println!();
    println!(
        "To install:   aden mcp install [--platform <platform>] [--scope user|project] [--preset explore|verify|admin] [--name {server_name}] [--all]"
    );
    println!(
        "To uninstall: aden mcp uninstall [--platform <platform>] [--scope user|project] [--preset explore|verify|admin] [--name {server_name}] [--all]"
    );
    println!();
    println!("Scope: every platform defaults to one user/global server that follows MCP Roots.");
    println!("       Use `--scope project` only for an intentionally repository-local server.");
    println!(
        "       Amp project config lives in `.amp/settings.json` and may require Amp approval."
    );
    println!("       Claude Code uses `claude mcp add -s user` for its global server.");
    println!("       Use `--preset explore|verify|admin` for token-scoped local profiles.");
    println!("       Use `--name` and `--surface` only when overriding a preset.");

    Ok(())
}

/// Speak MCP JSON-RPC on stdio from this `aden` binary.
pub fn run_stdio(
    surface: Option<&str>,
    project: Option<PathBuf>,
) -> Result<(), Box<dyn std::error::Error>> {
    let surface = validate_surface(surface)?;
    if let Some(level) = surface {
        // SAFETY: process startup, before the stdio server and before any
        // child `aden` spawn. Matches standalone `aden-mcp` main.
        unsafe { std::env::set_var("ADEN_MCP_SURFACE", level) };
    }
    let pinned = project.is_some() || std::env::var_os("ADEN_PROJECT").is_some();
    let project_dir = project
        .or_else(|| std::env::var_os("ADEN_PROJECT").map(PathBuf::from))
        .unwrap_or(std::env::current_dir()?);
    aden_mcp::serve_blocking(project_dir, pinned)?;
    Ok(())
}

/// Start a simple HTTP server for CI/agent integration.
/// Exposes core aden commands via HTTP JSON-RPC.
pub fn run_http_server(_project_dir: &Path, port: u16) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    let addr = format!("127.0.0.1:{}", port);
    let listener = TcpListener::bind(&addr)?;

    println!("Aden HTTP Server");
    println!("================");
    println!(
        "Listening on port {}",
        addr.split(':').next_back().unwrap_or(&addr)
    );
    println!("Endpoints:");
    println!("  GET  /health          - Health check");
    println!("  GET  /api             - Service + version discovery");
    println!();
    println!("Note: this is a health/discovery server only. Tool access (check/heal/");
    println!("asm/query) is provided over the supported stdio MCP transport — run");
    println!("`aden mcp` and connect your MCP client to it.");
    println!();

    for stream in listener.incoming() {
        let mut stream = stream?;
        let mut reader = BufReader::new(&stream);
        let mut request_line = String::new();
        reader.read_line(&mut request_line)?;

        let parts: Vec<&str> = request_line.split_whitespace().collect();
        if parts.len() >= 2 {
            let method = parts[0];
            let path = parts[1];

            let (status_line, body) = match (method, path) {
                ("GET", "/health") => ("200 OK", r#"{"status":"ok","service":"aden"}"#.to_string()),
                ("GET", "/") | ("GET", "/api") => (
                    "200 OK",
                    format!(
                        r#"{{"service":"aden","version":"{}","endpoints":["/health","/api"],"tools":"use the stdio MCP transport (`aden mcp`)"}}"#,
                        env!("CARGO_PKG_VERSION")
                    ),
                ),
                _ => ("404 Not Found", r#"{"error":"not found"}"#.to_string()),
            };

            let response = format!(
                "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                status_line,
                body.len(),
                body
            );
            stream.write_all(response.as_bytes())?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_codex_and_grok_are_toml() {
        assert!(Platform::Codex.is_toml());
        assert!(Platform::Grok.is_toml());
        for p in [
            Platform::Amp,
            Platform::Antigravity,
            Platform::ClaudeCode,
            Platform::Cursor,
            Platform::OpenCode,
            Platform::Zed,
            Platform::Windsurf,
        ] {
            assert!(!p.is_toml(), "{} should be JSON", p.display_name());
        }
    }

    #[test]
    fn amp_uses_settings_mcp_namespace() {
        assert_eq!(Platform::from_name("amp"), Some(Platform::Amp));
        assert_eq!(Platform::from_name("ampcode"), Some(Platform::Amp));
        let paths = Platform::Amp.config_paths();
        assert!(
            paths
                .iter()
                .any(|p| p == &PathBuf::from(".amp/settings.json"))
        );
        assert!(
            paths
                .iter()
                .any(|p| p.ends_with(".config/amp/settings.json")
                    || p.ends_with(r"AppData\Roaming\amp\settings.json")
                    || p.components().any(|c| c.as_os_str() == "amp")),
            "expected an XDG or AppData amp settings path, got {paths:?}"
        );
        assert_eq!(Platform::Amp.server_config_key(), "amp.mcpServers");
        assert_eq!(default_scope(&Platform::Amp), Scope::User);

        let value = Platform::Amp.aden_config("aden-mcp", "/proj", Some("standard"));
        assert_eq!(value["command"], "aden-mcp");
        assert_eq!(value["args"], serde_json::json!(["--surface", "standard"]));
    }

    #[test]
    fn antigravity_uses_current_shared_and_workspace_configs() {
        for name in ["antigravity", "anti-gravity", "Antigravity"] {
            assert_eq!(Platform::from_name(name), Some(Platform::Antigravity));
        }
        assert!(Platform::all().contains(&Platform::Antigravity));
        assert_eq!(Platform::Antigravity.display_name(), "Antigravity");
        assert_eq!(Platform::Antigravity.server_config_key(), "mcpServers");
        assert_eq!(default_scope(&Platform::Antigravity), Scope::User);

        let home = dirs::home_dir().expect("test host has a home directory");
        let global = home.join(".gemini/config/mcp_config.json");
        assert_eq!(
            Platform::Antigravity.config_paths(),
            vec![PathBuf::from(".agents/mcp_config.json"), global.clone()]
        );
        assert_eq!(
            config_path_for_scope(&Platform::Antigravity, Scope::User),
            global
        );

        let project = home.join("antigravity-project");
        assert_eq!(
            config_path_for_install(&Platform::Antigravity, Scope::Project, &project),
            project.join(".agents/mcp_config.json")
        );
    }

    #[test]
    fn antigravity_launches_stdio_without_pinning_a_workspace_or_permissions() {
        for binary in ["/usr/local/bin/aden", r"C:\Program Files\Aden\aden.exe"] {
            assert_eq!(
                Platform::Antigravity.aden_config(binary, "/install-time-project", None),
                serde_json::json!({
                    "command": binary,
                    "args": ["mcp", "stdio"],
                })
            );
        }
        assert_eq!(
            Platform::Antigravity.aden_config("aden", "/install-time-project", Some("essential")),
            serde_json::json!({
                "command": "aden",
                "args": ["mcp", "stdio", "--surface", "essential"],
            })
        );
        assert_eq!(
            Platform::Antigravity.aden_config("aden-mcp", "/install-time-project", None),
            serde_json::json!({ "command": "aden-mcp", "args": [] })
        );
    }

    #[test]
    fn windsurf_path_is_codeium_mcp_config() {
        // Windsurf reads only ~/.codeium/windsurf/mcp_config.json (user-global).
        let paths = Platform::Windsurf.config_paths();
        assert_eq!(paths.len(), 1);
        assert!(
            paths[0].ends_with(".codeium/windsurf/mcp_config.json"),
            "got {:?}",
            paths[0]
        );
        assert_eq!(Platform::Windsurf.server_config_key(), "mcpServers");
    }

    #[test]
    fn codex_path_is_toml_with_mcp_servers_table() {
        let paths = Platform::Codex.config_paths();
        assert!(
            paths
                .iter()
                .all(|p| p.extension().and_then(|e| e.to_str()) == Some("toml")),
            "codex must use .toml files: {paths:?}"
        );
        assert_eq!(Platform::Codex.server_config_key(), "mcp_servers");
    }

    #[test]
    fn grok_path_is_toml_with_mcp_servers_table() {
        assert_eq!(Platform::from_name("grok"), Some(Platform::Grok));
        assert_eq!(Platform::from_name("grok-build"), Some(Platform::Grok));
        let paths = Platform::Grok.config_paths();
        assert!(
            paths
                .iter()
                .all(|p| p.extension().and_then(|e| e.to_str()) == Some("toml")),
            "grok must use .toml files: {paths:?}"
        );
        assert!(
            paths
                .iter()
                .any(|p| p == &PathBuf::from(".grok/config.toml")),
            "expected project .grok/config.toml, got {paths:?}"
        );
        assert_eq!(Platform::Grok.server_config_key(), "mcp_servers");
        assert_eq!(default_scope(&Platform::Grok), Scope::User);
    }

    #[test]
    fn zed_requires_source_custom() {
        let v = Platform::Zed.aden_config("aden-mcp", "/proj", None);
        assert_eq!(v["source"], "custom");
        assert_eq!(v["command"], "aden-mcp");
        // No baked project path — workspace auto-detect.
        assert!(v["args"].as_array().unwrap().is_empty());
        assert_eq!(Platform::Zed.server_config_key(), "context_servers");
    }

    #[test]
    fn claude_cursor_windsurf_use_command_args() {
        for p in [Platform::ClaudeCode, Platform::Cursor, Platform::Windsurf] {
            let v = p.aden_config("aden-mcp", "/proj", None);
            assert_eq!(v["command"], "aden-mcp", "{}", p.display_name());
            assert!(
                v["args"].as_array().unwrap().is_empty(),
                "{} must not bake project path",
                p.display_name()
            );
        }
    }

    #[test]
    fn opencode_uses_local_command_array() {
        let v = Platform::OpenCode.aden_config("aden-mcp", "/proj", None);
        assert_eq!(v["type"], "local");
        assert_eq!(v["command"][0], "aden-mcp");
        assert_eq!(v["command"].as_array().unwrap().len(), 1);
        assert_eq!(v["enabled"], true);
        assert_eq!(Platform::OpenCode.server_config_key(), "mcp");
    }

    #[test]
    fn surface_is_baked_into_launch_args() {
        // JSON platforms: `args` carries `--surface <level>` only (no project).
        let v = Platform::Cursor.aden_config("aden-mcp", "/proj", Some("standard"));
        assert_eq!(v["args"][0], "--surface");
        assert_eq!(v["args"][1], "standard");
        // OpenCode folds it into the single `command` array.
        let oc = Platform::OpenCode.aden_config("aden-mcp", "/proj", Some("full"));
        assert_eq!(oc["command"][1], "--surface");
        assert_eq!(oc["command"][2], "full");
        // Codex (TOML) likewise.
        let tbl = codex_server_table("aden-mcp", "/proj", Some("essential"));
        let args = tbl["args"].as_array().unwrap();
        assert_eq!(args.get(0).and_then(|v| v.as_str()), Some("--surface"));
        assert_eq!(args.get(1).and_then(|v| v.as_str()), Some("essential"));
        // None => no args (server default surface; workspace auto-detect).
        let bare = Platform::Cursor.aden_config("aden-mcp", "/proj", None);
        assert!(bare["args"].as_array().unwrap().is_empty());
    }

    #[test]
    fn is_aden_cli_name_does_not_match_director() {
        assert!(is_aden_cli_name("aden"));
        assert!(is_aden_cli_name("aden.exe"));
        assert!(is_aden_cli_name("C:/bin/aden.exe"));
        assert!(is_aden_cli_name(r"C:\Users\me\.local\bin\aden.exe"));
        assert!(is_aden_cli_name(r"\\server\tools\ADEN.EXE"));
        assert!(is_aden_cli_name("/usr/local/bin/aden"));
        assert!(!is_aden_cli_name("aden-mcp"));
        assert!(!is_aden_cli_name("aden-mcp.exe"));
        assert!(!is_aden_cli_name("C:/bin/aden-mcp.exe"));
        assert!(!is_aden_cli_name(r"C:\aden.exe\aden-mcp.exe"));
        assert!(!is_aden_cli_name("/opt/aden/bin/not-aden"));
    }

    #[test]
    fn aden_config_for_cli_binary_uses_mcp_stdio() {
        for binary in [
            r"C:\tools\aden.exe",
            r"\\server\tools\ADEN.EXE",
            "/usr/bin/aden",
        ] {
            let config = Platform::Cursor.aden_config(binary, "/proj", None);
            assert_eq!(config["command"], binary);
            assert_eq!(config["args"], serde_json::json!(["mcp", "stdio"]));
        }
        let v = Platform::Cursor.aden_config("C:/bin/aden.exe", "/proj", Some("standard"));
        assert_eq!(v["command"], "C:/bin/aden.exe");
        assert_eq!(
            v["args"],
            serde_json::json!(["mcp", "stdio", "--surface", "standard"])
        );

        let bare = Platform::Cursor.aden_config("aden", "/proj", None);
        assert_eq!(bare["args"], serde_json::json!(["mcp", "stdio"]));

        let mcp = Platform::Cursor.aden_config("aden-mcp", "/proj", Some("standard"));
        assert_eq!(mcp["args"], serde_json::json!(["--surface", "standard"]));

        let tbl = codex_server_table("C:/bin/aden.exe", "/proj", None);
        let args = tbl["args"].as_array().unwrap();
        assert_eq!(args.get(0).and_then(|v| v.as_str()), Some("mcp"));
        assert_eq!(args.get(1).and_then(|v| v.as_str()), Some("stdio"));
    }

    #[test]
    fn run_install_rejects_invalid_surface() {
        let err = run_install(
            &[],
            None,
            None,
            None,
            Some("turbo"),
            None,
            None,
            false,
            true,
        )
        .expect_err("invalid surface must error");
        assert!(err.to_string().contains("invalid --surface"));
    }

    #[test]
    fn codex_table_has_command_and_args() {
        let tbl = codex_server_table("aden-mcp", "/proj", None);
        assert_eq!(tbl["command"].as_str(), Some("aden-mcp"));
        // Empty args when no surface — project is not baked.
        assert!(
            tbl["args"]
                .as_array()
                .map(|a| a.is_empty())
                .unwrap_or(false)
        );
        let tbl2 = codex_server_table("aden-mcp", "/proj", Some("full"));
        assert_eq!(
            tbl2["args"]
                .as_array()
                .and_then(|a| a.get(0))
                .and_then(|v| v.as_str()),
            Some("--surface")
        );
        assert_eq!(
            tbl2["args"]
                .as_array()
                .and_then(|a| a.get(1))
                .and_then(|v| v.as_str()),
            Some("full")
        );
    }

    #[test]
    fn codex_toml_merge_preserves_existing_content() {
        // A realistic existing ~/.codex/config.toml with a user setting and
        // another MCP server. Installing aden must not clobber either.
        let existing =
            "model = \"gpt-5-codex\"\n\n[mcp_servers.other]\ncommand = \"other-mcp\"\nargs = []\n";
        let mut doc = existing.parse::<DocumentMut>().unwrap();
        let key = "mcp_servers";
        if !doc.get(key).map(|t| t.is_table()).unwrap_or(false) {
            doc[key] = TomlItem::Table(TomlTable::new());
        }
        doc[key]["aden"] = TomlItem::Table(codex_server_table("aden-mcp", "/proj", None));
        doc[key]["aden-plan"] =
            TomlItem::Table(codex_server_table("aden-mcp", "/proj", Some("essential")));

        let out = doc.to_string();
        assert!(
            out.contains("model = \"gpt-5-codex\""),
            "lost user key:\n{out}"
        );
        assert!(
            out.contains("[mcp_servers.other]"),
            "lost other server:\n{out}"
        );
        assert!(
            out.contains("command = \"other-mcp\""),
            "lost other cmd:\n{out}"
        );
        assert!(
            out.contains("[mcp_servers.aden]"),
            "missing aden table:\n{out}"
        );
        assert!(
            out.contains("[mcp_servers.aden-plan]"),
            "missing named aden table:\n{out}"
        );
        assert!(
            out.contains("command = \"aden-mcp\""),
            "missing aden cmd:\n{out}"
        );
    }

    #[test]
    fn toml_roundtrip_via_files_is_idempotent() {
        // read_toml on a missing file yields empty; write+read round-trips.
        let dir = std::env::temp_dir().join("aden_mcp_toml_test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("config.toml");
        let _ = std::fs::remove_file(&path);

        let mut doc = read_toml(&path).unwrap(); // empty
        doc["mcp_servers"] = TomlItem::Table(TomlTable::new());
        doc["mcp_servers"]["aden"] = TomlItem::Table(codex_server_table("aden-mcp", "/proj", None));
        write_toml(&path, &doc).unwrap();

        let reloaded = read_toml(&path).unwrap();
        assert!(
            reloaded
                .get("mcp_servers")
                .and_then(|t| t.as_table())
                .map(|t| t.contains_key("aden"))
                .unwrap_or(false)
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn scope_parses_aliases() {
        assert_eq!(Scope::from_name("user"), Some(Scope::User));
        assert_eq!(Scope::from_name("global"), Some(Scope::User));
        assert_eq!(Scope::from_name("Project"), Some(Scope::Project));
        assert_eq!(Scope::from_name("local"), Some(Scope::Project));
        assert_eq!(Scope::from_name("nonsense"), None);
    }

    #[test]
    fn server_name_validation_allows_portable_profile_names() {
        assert_eq!(validate_server_name(None).unwrap(), "aden");
        assert_eq!(
            validate_server_name(Some("aden-plan")).unwrap(),
            "aden-plan"
        );
        assert_eq!(
            validate_server_name(Some("aden_impl")).unwrap(),
            "aden_impl"
        );
        assert!(validate_server_name(Some("")).is_err());
        assert!(validate_server_name(Some("aden plan")).is_err());
        assert!(validate_server_name(Some("aden.plan")).is_err());
    }

    #[test]
    fn presets_resolve_to_workflow_names_and_surfaces() {
        let explore = Preset::from_name("plan").unwrap();
        assert_eq!(explore, Preset::Explore);
        assert_eq!(explore.default_name(), "aden-explore");
        assert_eq!(explore.default_surface(), "essential");

        let verify = Preset::from_name("implement").unwrap();
        assert_eq!(verify, Preset::Verify);
        assert_eq!(verify.default_name(), "aden-verify");
        assert_eq!(verify.default_surface(), "standard");

        let admin = Preset::from_name("ops").unwrap();
        assert_eq!(admin, Preset::Admin);
        assert_eq!(admin.default_name(), "aden-admin");
        assert_eq!(admin.default_surface(), "full");
        assert!(Preset::from_name("unknown").is_none());
    }

    #[test]
    fn preset_defaults_can_be_overridden() {
        let (name, surface) = resolve_install_profile(Some(Preset::Verify), None, None).unwrap();
        assert_eq!(name, "aden-verify");
        assert_eq!(surface, Some("standard"));

        let (name, surface) =
            resolve_install_profile(Some(Preset::Verify), Some("essential"), Some("aden-fast"))
                .unwrap();
        assert_eq!(name, "aden-fast");
        assert_eq!(surface, Some("essential"));

        let name = resolve_server_name(Some(Preset::Admin), None).unwrap();
        assert_eq!(name, "aden-admin");
    }

    #[test]
    fn every_platform_defaults_to_one_user_scoped_server() {
        for platform in Platform::all() {
            assert_eq!(
                default_scope(platform),
                Scope::User,
                "{}",
                platform.display_name()
            );
        }
    }

    #[test]
    fn config_path_for_scope_picks_relative_or_absolute() {
        // Claude Code only has a project-relative path; project scope yields it.
        assert_eq!(
            config_path_for_scope(&Platform::ClaudeCode, Scope::Project),
            PathBuf::from(".mcp.json")
        );
        // Cursor has both: project scope is relative, user scope is absolute.
        let cursor_project = config_path_for_scope(&Platform::Cursor, Scope::Project);
        assert!(cursor_project.is_relative(), "got {cursor_project:?}");
        let cursor_user = config_path_for_scope(&Platform::Cursor, Scope::User);
        assert!(cursor_user.is_absolute(), "got {cursor_user:?}");
    }

    #[test]
    fn project_install_path_is_resolved_against_project_not_cwd() {
        let project = Path::new("/chosen/repository");
        assert_eq!(
            config_path_for_install(&Platform::Cursor, Scope::Project, project),
            project.join(".cursor/mcp.json")
        );
        assert_eq!(
            config_path_for_install(&Platform::Codex, Scope::Project, project),
            project.join(".codex/config.toml")
        );
        assert!(
            config_path_for_install(&Platform::Cursor, Scope::User, project).is_absolute(),
            "user scope must not be rebased under --project"
        );
    }

    #[test]
    fn default_global_configs_are_not_project_relative() {
        for platform in [
            Platform::Amp,
            Platform::OpenCode,
            Platform::Cursor,
            Platform::Codex,
            Platform::Zed,
            Platform::Windsurf,
            Platform::Grok,
        ] {
            assert!(
                config_path_for_scope(&platform, default_scope(&platform)).is_absolute(),
                "{} default must use its global configuration",
                platform.display_name()
            );
        }
    }

    #[test]
    fn project_uninstall_uses_the_requested_project_directory() {
        let project =
            std::env::temp_dir().join(format!("aden-mcp-uninstall-project-{}", std::process::id()));
        let config = project.join(".amp/settings.json");
        let _ = std::fs::remove_dir_all(&project);
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(
            &config,
            r#"{"amp.mcpServers":{"aden":{"command":"aden-mcp"},"other":{}}}"#,
        )
        .unwrap();

        uninstall_platform(
            &Platform::Amp,
            Some(&project),
            Some(Scope::Project),
            "aden",
            false,
        )
        .unwrap();

        let config = read_config(&config).unwrap();
        assert!(!json_has_server(&config, "amp.mcpServers", "aden"));
        assert!(json_has_server(&config, "amp.mcpServers", "other"));
        std::fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn json_has_server_detects_aden() {
        let cfg = serde_json::json!({
            "mcpServers": { "aden": { "command": "aden-mcp" }, "other": {} }
        });
        assert!(json_has_server(&cfg, "mcpServers", "aden"));
        let amp = serde_json::json!({
            "amp.mcpServers": { "aden": { "command": "aden-mcp" } }
        });
        assert!(json_has_server(&amp, "amp.mcpServers", "aden"));
        assert!(!json_has_server(&cfg, "mcpServers", "missing"));
        assert!(!json_has_server(&cfg, "wrongKey", "aden"));
        let empty = serde_json::json!({});
        assert!(!json_has_server(&empty, "mcpServers", "aden"));
    }
}
