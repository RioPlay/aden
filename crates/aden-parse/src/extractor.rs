// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later
//!
//! The `LanguageExtractor` trait abstracts over per-language AST traversal.
//!
//! Any language — deep or shallow — implements this trait so that `aden gen`
//! and `aden parse_directory` can remain language-agnostic.

use aden_core::{Document, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

struct ParseSessionCache {
    verified_at: String,
    dir_canonical: RwLock<HashMap<PathBuf, PathBuf>>,
    project_by_dir: RwLock<HashMap<PathBuf, (String, PathBuf)>>,
    rust_crate_by_dir: RwLock<HashMap<PathBuf, (String, PathBuf)>>,
}

struct ActiveParseCache {
    depth: usize,
    cache: Arc<ParseSessionCache>,
}

static ACTIVE_PARSE_CACHE: RwLock<Option<ActiveParseCache>> = RwLock::new(None);

/// Scoped cache for batch parse passes (`aden gen`): shares directory canonicalization,
/// manifest walks, and verification timestamps across parallel worker threads, and frees
/// all retained paths when the guard drops.
#[must_use]
pub struct ParseCacheGuard(());

impl Drop for ParseCacheGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = ACTIVE_PARSE_CACHE.write()
            && let Some(active) = guard.as_mut()
        {
            if active.depth <= 1 {
                *guard = None;
            } else {
                active.depth -= 1;
            }
        }
    }
}

/// Enable the process-scoped parse session cache until the returned guard drops.
pub fn enter_parse_cache() -> ParseCacheGuard {
    let mut guard = ACTIVE_PARSE_CACHE
        .write()
        .unwrap_or_else(|e| e.into_inner());
    match guard.as_mut() {
        Some(active) => {
            active.depth += 1;
        }
        None => {
            *guard = Some(ActiveParseCache {
                depth: 1,
                cache: Arc::new(ParseSessionCache {
                    verified_at: aden_core::rfc3339_now(),
                    dir_canonical: RwLock::new(HashMap::new()),
                    project_by_dir: RwLock::new(HashMap::new()),
                    rust_crate_by_dir: RwLock::new(HashMap::new()),
                }),
            });
        }
    }
    ParseCacheGuard(())
}

fn active_parse_cache() -> Option<Arc<ParseSessionCache>> {
    ACTIVE_PARSE_CACHE
        .read()
        .ok()
        .and_then(|guard| guard.as_ref().map(|active| Arc::clone(&active.cache)))
}

pub(crate) fn cached_verified_at() -> String {
    if let Some(cache) = active_parse_cache() {
        return cache.verified_at.clone();
    }
    aden_core::rfc3339_now()
}

pub(crate) fn cached_canonical_dir(dir: &Path) -> PathBuf {
    if let Some(cache) = active_parse_cache() {
        if let Ok(map) = cache.dir_canonical.read()
            && let Some(canon) = map.get(dir)
        {
            return canon.clone();
        }
        let canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if let Ok(mut map) = cache.dir_canonical.write() {
            return map.entry(dir.to_path_buf()).or_insert(canon).clone();
        }
        return canon;
    }
    std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
}

pub(crate) fn cached_rust_crate_for_dir(
    path: &Path,
    compute: impl FnOnce() -> (String, PathBuf),
) -> (String, PathBuf) {
    let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return compute();
    };
    let Some(cache) = active_parse_cache() else {
        return compute();
    };
    if let Ok(map) = cache.rust_crate_by_dir.read()
        && let Some(hit) = map.get(dir)
    {
        return hit.clone();
    }
    let val = compute();
    if let Ok(mut map) = cache.rust_crate_by_dir.write() {
        return map.entry(dir.to_path_buf()).or_insert(val).clone();
    }
    val
}

/// A language-specific extraction engine.
///
/// Implementors parse source text into a tree-sitter AST (or other
/// representation) and emit Aden `Document` records.  Deep resolvers
/// (e.g. Rust) additionally produce call-graph edges; shallow/generic
/// extractors may return no edges and only populate symbols.
pub trait LanguageExtractor: Send + Sync {
    /// Canonical language name (e.g. `"rust"`, `"python"`).
    fn language_id(&self) -> &'static str;

    /// File extensions this extractor handles, *without* the leading dot.
    fn file_extensions(&self) -> &'static [&'static str];

    /// Parse `source` at `path` and emit zero or more `Document`s.
    fn extract_documents(&self, source: &str, path: &Path) -> Result<Vec<Document>>;
}

/// Build a safe anchor fragment from crate/file/symbol components.
///
/// The `symbol` argument may use language-native separators (`::` for Rust,
/// `.` for Python/Go/TypeScript/etc.).  Normalization, if ever needed, must
/// occur at query time — never at emit time, to avoid requiring a store
/// migration.
pub(crate) fn make_anchor(crate_name: &str, file_name: &str, symbol: &str) -> String {
    format!("aden://module/{crate_name}/{file_name}#{symbol}")
}

const MANIFEST_FILES: &[&str] = &[
    "Cargo.toml",
    "package.json",
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "go.mod",
    "tsconfig.json",
    "jsconfig.json",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "Gemfile",
];

fn is_manifest_filename(name: &str) -> bool {
    #[cfg(windows)]
    {
        MANIFEST_FILES
            .iter()
            .any(|candidate| name.eq_ignore_ascii_case(candidate))
            || name.to_ascii_lowercase().ends_with(".gemspec")
    }
    #[cfg(not(windows))]
    {
        MANIFEST_FILES.contains(&name) || name.ends_with(".gemspec")
    }
}

/// Detect whether `p` is a project manifest root in a single directory read.
fn is_manifest_root(p: &Path) -> bool {
    let Ok(entries) = p.read_dir() else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if is_manifest_filename(name) && (name.ends_with(".gemspec") || entry.path().exists()) {
            return true;
        }
    }
    false
}

/// Request-scoped memoization for ancestor manifest/VCS checks during
/// multi-directory project root inference (e.g. Python layout preparation).
#[derive(Default)]
pub struct ProjectRootCache {
    manifest_dir: HashMap<PathBuf, Option<PathBuf>>,
    git_dir: HashMap<PathBuf, Option<PathBuf>>,
    canonical_dir: HashMap<PathBuf, PathBuf>,
}

impl ProjectRootCache {
    fn canonical(&mut self, dir: &Path) -> PathBuf {
        if let Some(hit) = self.canonical_dir.get(dir) {
            return hit.clone();
        }
        let canon = cached_canonical_dir(dir);
        self.canonical_dir.insert(dir.to_path_buf(), canon.clone());
        canon
    }

    fn nearest_manifest(&mut self, dir: &Path) -> Option<PathBuf> {
        let mut chain = Vec::new();
        let mut found = None;
        for ancestor in dir.ancestors() {
            if let Some(hit) = self.manifest_dir.get(ancestor) {
                found = hit.clone();
                break;
            }
            if is_manifest_root(ancestor) {
                found = Some(ancestor.to_path_buf());
                self.manifest_dir
                    .insert(ancestor.to_path_buf(), found.clone());
                break;
            }
            chain.push(ancestor.to_path_buf());
        }
        for visited in chain {
            self.manifest_dir.insert(visited, found.clone());
        }
        found
    }

    fn nearest_git(&mut self, dir: &Path) -> Option<PathBuf> {
        let mut chain = Vec::new();
        let mut found = None;
        for ancestor in dir.ancestors() {
            if let Some(hit) = self.git_dir.get(ancestor) {
                found = hit.clone();
                break;
            }
            if ancestor.join(".git").exists() {
                found = Some(ancestor.to_path_buf());
                self.git_dir.insert(ancestor.to_path_buf(), found.clone());
                break;
            }
            chain.push(ancestor.to_path_buf());
        }
        for visited in chain {
            self.git_dir.insert(visited, found.clone());
        }
        found
    }

    /// Equivalent to [`infer_project_root`] for a source file path, reusing
    /// ancestor manifest, `.git`, and canonicalization results across files.
    pub fn infer_project_root_for_file(&mut self, path: &Path) -> PathBuf {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(path);
        if let Some(root) = self.nearest_manifest(parent) {
            return self.canonical(&root);
        }
        if let Some(repo) = self.nearest_git(parent)
            && let Ok(rel) = path.strip_prefix(&repo)
            && rel.components().count() > 1
            && let Some(std::path::Component::Normal(top)) = rel.components().next()
        {
            let root = repo.join(top);
            return self.canonical(&root);
        }
        self.canonical(parent)
    }
}

/// Infer the **project root directory** for `path` — the directory that
/// contains the nearest language manifest (Cargo.toml, package.json, etc.),
/// or the VCS-root-relative top-level directory for manifest-less repos, or
/// the file's own parent as a last resort.
///
/// This is the canonical half of anchor construction: the project root lets us
/// compute project-root-relative file paths, eliminating basename collisions
/// between files like `src/commands/heal.rs` and `src/util/heal.rs`.
pub fn infer_project_root(path: &Path) -> std::path::PathBuf {
    infer_project_name_and_root(path).1
}

fn format_rel_components(rel: &Path) -> String {
    let mut s = String::new();
    for (i, c) in rel.components().enumerate() {
        if i > 0 {
            s.push('/');
        }
        s.push_str(&c.as_os_str().to_string_lossy());
    }
    s
}

/// Compute the project-root-relative path of `file` using forward slashes.
///
/// This is the file component used in module anchors:
/// `aden://module/{project}/{project_relative_file(path, root)}#{symbol}`.
///
/// Centralised here so every resolver calls ONE function rather than each
/// recomputing `path.file_name()` (which collapses `src/commands/heal.rs`
/// and `src/util/heal.rs` to the same bare name, causing anchor collisions).
///
/// Fallback: if `file` cannot be stripped of `root` (path not under root, or
/// different canonicalization), returns the bare filename as before so existing
/// single-file fixture anchors remain stable.
pub(crate) fn project_relative_file(file: &Path, root: &Path) -> String {
    let canon_root = cached_canonical_dir(root);
    if active_parse_cache().is_some()
        && let (Some(parent), Some(fname)) = (
            file.parent().filter(|p| !p.as_os_str().is_empty()),
            file.file_name().filter(|n| *n != "." && *n != ".."),
        )
    {
        let canon_file = cached_canonical_dir(parent).join(fname);
        if let Ok(rel) = canon_file.strip_prefix(&canon_root) {
            let s = format_rel_components(rel);
            if !s.is_empty() {
                return s;
            }
        }
    }
    // Canonicalize both sides so symlinks and `.` components resolve cleanly.
    let canon_file = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    if let Ok(rel) = canon_file.strip_prefix(&canon_root) {
        let s = format_rel_components(rel);
        if !s.is_empty() {
            return s;
        }
    }
    // Fallback: bare filename (preserves pre-existing behaviour for edge cases).
    file.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// Combined manifest/VCS project inference returning `(project_name, project_root)`
/// in a single ancestor walk and directory cache lookup.
pub(crate) fn infer_project_name_and_root(path: &Path) -> (String, std::path::PathBuf) {
    if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty())
        && let Some(cache) = active_parse_cache()
    {
        if let Ok(map) = cache.project_by_dir.read()
            && let Some(hit) = map.get(dir)
        {
            return hit.clone();
        }
        let val = infer_project_name_and_root_uncached(path);
        if let Ok(mut map) = cache.project_by_dir.write() {
            return map.entry(dir.to_path_buf()).or_insert(val).clone();
        }
        return val;
    }
    infer_project_name_and_root_uncached(path)
}

fn infer_project_name_and_root_uncached(path: &Path) -> (String, std::path::PathBuf) {
    // Manifest walk.
    if let Some(root) = path.ancestors().find(|p| is_manifest_root(p)) {
        let canon_root = cached_canonical_dir(root);
        let name = dir_name(root).unwrap_or_else(|| vcs_or_parent_name(path));
        return (name, canon_root);
    }
    // VCS root, manifest-less: the top-level directory under the git root is
    // the "project" (e.g. `mm/` or `src/`). The project root IS that directory.
    if let Some(repo) = path.ancestors().find(|p| p.join(".git").exists())
        && let Ok(rel) = path.strip_prefix(repo)
        && rel.components().count() > 1
        && let Some(std::path::Component::Normal(top)) = rel.components().next()
    {
        let root = repo.join(top);
        return (
            top.to_string_lossy().into_owned(),
            cached_canonical_dir(&root),
        );
    }
    // Tarball / no-VCS fallback: the file's own parent directory.
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(path);
    let name = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .and_then(dir_name)
        .filter(|n| n != "." && n != "..")
        .unwrap_or_else(|| "unknown".to_string());
    (name, cached_canonical_dir(parent))
}

fn vcs_or_parent_name(path: &Path) -> String {
    if let Some(repo) = path.ancestors().find(|p| p.join(".git").exists())
        && let Ok(rel) = path.strip_prefix(repo)
        && rel.components().count() > 1
        && let Some(std::path::Component::Normal(top)) = rel.components().next()
    {
        return top.to_string_lossy().into_owned();
    }
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .and_then(dir_name)
        .filter(|n| n != "." && n != "..")
        .unwrap_or_else(|| "unknown".to_string())
}

/// Infer the owning project name for `path` by walking up to the nearest
/// language manifest. Shared by every shallow extractor so a file's anchor is
/// identical no matter which one parses it.
pub(crate) fn infer_project_name(path: &Path) -> String {
    infer_project_name_and_root(path).0
}

fn dir_name(p: &Path) -> Option<String> {
    if let Some(name) = p.file_name() {
        return Some(name.to_string_lossy().to_string());
    }
    cached_canonical_dir(p)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
}

/// Span for a node that owns its ENTIRE file — a plain-text doc, a CSV table, or
/// a heading-less doc-root. These genuinely cover lines `1..=N`, so the span is
/// accurate (not a placeholder): every location consumer (`viz`/`grep`/`asm`)
/// needs the `start_line`/`end_line` attributes, and without them the node has a
/// file but renders with no code link.
pub(crate) fn whole_file_span(source: &str, path: &std::path::Path) -> aden_core::SourceSpan {
    aden_core::SourceSpan {
        file: path.to_string_lossy().to_string(),
        start_line: 1,
        end_line: source.lines().count().max(1),
        start_byte: 0,
        end_byte: source.len(),
    }
}

/// Build mandatory attributes for a code-emitted Document, optionally including source span.
#[cfg(test)]
pub(crate) fn build_code_attributes(
    source: &str,
    node_type: &str,
    source_file: Option<&std::path::Path>,
    span: Option<&aden_core::SourceSpan>,
) -> std::collections::HashMap<String, String> {
    let hash_source = if let Some(path) = source_file {
        let read = std::fs::read_to_string(path);
        metadata_counts::record_read(read.as_ref().map_or(0, String::len));
        read.unwrap_or_else(|e| {
            if e.kind() == std::io::ErrorKind::InvalidData {
                String::new()
            } else {
                source.to_string()
            }
        })
    } else {
        source.to_string()
    };
    metadata_counts::record_hash(hash_source.len());
    let verified_at = cached_verified_at();
    let sf = source_file.map(|p| p.to_string_lossy().into_owned());
    build_code_attributes_hashed(
        &aden_core::hash_source(&hash_source),
        &verified_at,
        node_type,
        sf.as_deref(),
        span,
    )
}

/// Metadata for one complete parser input. Reuse its hash, verification timestamp,
/// and formatted path across symbols rather than reopening/hashing/allocating per symbol.
pub(crate) struct CodeSource<'a> {
    pub path: &'a Path,
    hash: String,
    verified_at: String,
    source_file: String,
}

impl<'a> CodeSource<'a> {
    pub fn new(source: &str, path: &'a Path) -> Self {
        #[cfg(test)]
        metadata_counts::record_hash(source.len());
        Self {
            path,
            hash: aden_core::hash_source(source),
            verified_at: cached_verified_at(),
            source_file: path.to_string_lossy().into_owned(),
        }
    }

    pub fn attributes_without_span(
        &self,
        node_type: &str,
    ) -> std::collections::HashMap<String, String> {
        build_code_attributes_hashed(
            &self.hash,
            &self.verified_at,
            node_type,
            Some(&self.source_file),
            None,
        )
    }

    pub fn attributes(
        &self,
        node_type: &str,
        span: &aden_core::SourceSpan,
    ) -> std::collections::HashMap<String, String> {
        build_code_attributes_hashed(
            &self.hash,
            &self.verified_at,
            node_type,
            Some(&self.source_file),
            Some(span),
        )
    }
}

fn build_code_attributes_hashed(
    source_hash: &str,
    verified_at: &str,
    node_type: &str,
    source_file: Option<&str>,
    span: Option<&aden_core::SourceSpan>,
) -> std::collections::HashMap<String, String> {
    let mut attrs = std::collections::HashMap::with_capacity(if span.is_some() { 9 } else { 4 });
    attrs.insert("source_hash".to_string(), source_hash.to_string());
    attrs.insert("last-verified".to_string(), verified_at.to_string());
    attrs.insert("node-type".to_string(), node_type.to_string());
    if let Some(sf) = source_file {
        attrs.insert("source_file".to_string(), sf.to_string());
    }
    if let Some(s) = span {
        attrs.insert("start_line".to_string(), s.start_line.to_string());
        attrs.insert("end_line".to_string(), s.end_line.to_string());
        attrs.insert("start_byte".to_string(), s.start_byte.to_string());
        attrs.insert("end_byte".to_string(), s.end_byte.to_string());
    }
    attrs
}

/// Per-language declaration references (`fn:`/`struct:`/`class:`/`type:`/
/// `use:`/`mod:` prefixed) extracted from a doc code listing — the typed half
/// of the `symbol_references` attribute (the language-neutral half is
/// `listing_call_tokens`). One shared implementation: this used to live as an
/// identical copy in BOTH the markdown and asciidoc parsers.
pub(crate) fn extract_code_references(code: &str, lang: &str) -> Vec<String> {
    let mut refs = Vec::new();
    let lang_lower = lang.to_lowercase();
    match lang_lower.as_str() {
        "rust" => {
            for line in code.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with("fn ") {
                    if let Some(name) = trimmed.strip_prefix("fn ") {
                        let name = name
                            .split('(')
                            .next()
                            .unwrap_or(name)
                            .split('{')
                            .next()
                            .unwrap_or(name);
                        refs.push(format!("fn:{}", name.trim()));
                    }
                } else if trimmed.starts_with("struct ") {
                    if let Some(name) = trimmed.strip_prefix("struct ") {
                        let name = name.split_whitespace().next().unwrap_or(name);
                        refs.push(format!("struct:{}", name));
                    }
                } else if trimmed.starts_with("enum ") {
                    if let Some(name) = trimmed.strip_prefix("enum ") {
                        let name = name.split_whitespace().next().unwrap_or(name);
                        refs.push(format!("enum:{}", name));
                    }
                } else if trimmed.starts_with("impl ") || trimmed.starts_with("trait ") {
                    if let Some(name) = trimmed.split_whitespace().nth(1) {
                        refs.push(format!("type:{}", name));
                    }
                } else if trimmed.starts_with("use ") {
                    if let Some(name) = trimmed.strip_prefix("use ") {
                        let name = name.split_whitespace().next().unwrap_or(name);
                        let name = name.trim_end_matches(';');
                        refs.push(format!("use:{}", name));
                    }
                } else if trimmed.contains("::") {
                    let parts: Vec<&str> = trimmed.split("::").collect();
                    if parts.len() >= 2 {
                        refs.push(format!("mod:{}", parts[0]));
                    }
                }
            }
        }
        "python" => {
            for line in code.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with("def ") {
                    if let Some(name) = trimmed.strip_prefix("def ") {
                        let name = name.split('(').next().unwrap_or(name);
                        refs.push(format!("fn:{}", name.trim()));
                    }
                } else if trimmed.starts_with("class ") {
                    if let Some(name) = trimmed.strip_prefix("class ") {
                        let name = name.split('(').next().unwrap_or(name);
                        refs.push(format!("class:{}", name.trim()));
                    }
                } else if trimmed.starts_with("import ") || trimmed.starts_with("from ") {
                    let name = trimmed.split_whitespace().nth(1).unwrap_or(trimmed);
                    refs.push(format!("use:{}", name));
                }
            }
        }
        "javascript" | "typescript" | "js" | "ts" => {
            for line in code.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with("function ") {
                    if let Some(name) = trimmed.strip_prefix("function ") {
                        let name = name.split('(').next().unwrap_or(name);
                        refs.push(format!("fn:{}", name.trim()));
                    }
                } else if trimmed.starts_with("const ") && trimmed.contains("=>") {
                    if let Some(name) = trimmed.strip_prefix("const ") {
                        let name = name.split('=').next().unwrap_or(name);
                        refs.push(format!("fn:{}", name.trim()));
                    }
                } else if trimmed.starts_with("class ") {
                    if let Some(name) = trimmed.strip_prefix("class ") {
                        let name = name.split('{').next().unwrap_or(name);
                        refs.push(format!("class:{}", name.trim()));
                    }
                } else if (trimmed.starts_with("interface ") || trimmed.starts_with("type "))
                    && let Some(name) = trimmed.split_whitespace().nth(1)
                {
                    let name = name.split('{').next().unwrap_or(name);
                    refs.push(format!("type:{}", name));
                }
            }
        }
        "go" => {
            for line in code.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with("func ") {
                    if let Some(name) = trimmed.strip_prefix("func ") {
                        let name = name.split('(').next().unwrap_or(name);
                        refs.push(format!("fn:{}", name.trim()));
                    }
                } else if trimmed.starts_with("type ") {
                    if let Some(name) = trimmed.strip_prefix("type ") {
                        let name = name.split_whitespace().next().unwrap_or(name);
                        refs.push(format!("type:{}", name));
                    }
                } else if trimmed.starts_with("import ")
                    && let Some(name) = trimmed.strip_prefix("import ")
                {
                    let name = name.trim_matches('"');
                    refs.push(format!("use:{}", name));
                }
            }
        }
        "java" => {
            for line in code.lines() {
                let trimmed = line.trim();
                // Strip visibility/modifier prefixes so we can match bare keywords.
                let bare = trimmed
                    .trim_start_matches("public ")
                    .trim_start_matches("private ")
                    .trim_start_matches("protected ")
                    .trim_start_matches("static ")
                    .trim_start_matches("final ")
                    .trim_start_matches("abstract ");
                if bare.starts_with("class ") {
                    if let Some(name) = bare.strip_prefix("class ") {
                        let name = name
                            .split_whitespace()
                            .next()
                            .unwrap_or(name)
                            .split('{')
                            .next()
                            .unwrap_or(name);
                        refs.push(format!("type:{}", name.trim()));
                    }
                } else if bare.starts_with("interface ") {
                    if let Some(name) = bare.strip_prefix("interface ") {
                        let name = name
                            .split_whitespace()
                            .next()
                            .unwrap_or(name)
                            .split('{')
                            .next()
                            .unwrap_or(name);
                        refs.push(format!("type:{}", name.trim()));
                    }
                } else {
                    // Method declarations: `ReturnType methodName(` — capture the
                    // token immediately before `(` when multiple whitespace-separated
                    // tokens precede the paren.
                    if let Some(paren_pos) = bare.find('(') {
                        let before = bare[..paren_pos].trim();
                        if let Some(name) = before.split_whitespace().last()
                            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                            && name.len() >= MENTION_MIN_LEN
                            && !matches!(
                                name,
                                "if" | "for"
                                    | "while"
                                    | "switch"
                                    | "catch"
                                    | "class"
                                    | "interface"
                                    | "void"
                                    | "int"
                                    | "long"
                                    | "boolean"
                                    | "String"
                                    | "Object"
                            )
                        {
                            refs.push(format!("fn:{}", name));
                        }
                    }
                }
            }
        }
        "kotlin" => {
            for line in code.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with("fun ") {
                    if let Some(name) = trimmed.strip_prefix("fun ") {
                        let name = name.split('(').next().unwrap_or(name);
                        refs.push(format!("fn:{}", name.trim()));
                    }
                } else if (trimmed.starts_with("class ")
                    || trimmed.starts_with("object ")
                    || trimmed.starts_with("interface "))
                    && let Some(name) = trimmed.split_whitespace().nth(1)
                {
                    let name = name
                        .split('(')
                        .next()
                        .unwrap_or(name)
                        .split('{')
                        .next()
                        .unwrap_or(name);
                    refs.push(format!("type:{}", name.trim()));
                }
            }
        }
        "csharp" | "cs" => {
            for line in code.lines() {
                let trimmed = line.trim();
                // Strip common modifiers.
                let bare = trimmed
                    .trim_start_matches("public ")
                    .trim_start_matches("private ")
                    .trim_start_matches("protected ")
                    .trim_start_matches("internal ")
                    .trim_start_matches("static ")
                    .trim_start_matches("abstract ")
                    .trim_start_matches("sealed ");
                if bare.starts_with("namespace ") {
                    if let Some(name) = bare.strip_prefix("namespace ") {
                        let name = name
                            .split_whitespace()
                            .next()
                            .unwrap_or(name)
                            .split('{')
                            .next()
                            .unwrap_or(name);
                        refs.push(format!("mod:{}", name.trim()));
                    }
                } else if bare.starts_with("class ") {
                    if let Some(name) = bare.strip_prefix("class ") {
                        let name = name
                            .split_whitespace()
                            .next()
                            .unwrap_or(name)
                            .split('{')
                            .next()
                            .unwrap_or(name);
                        refs.push(format!("type:{}", name.trim()));
                    }
                } else if bare.starts_with("interface ")
                    && let Some(name) = bare.strip_prefix("interface ")
                {
                    let name = name
                        .split_whitespace()
                        .next()
                        .unwrap_or(name)
                        .split('{')
                        .next()
                        .unwrap_or(name);
                    refs.push(format!("type:{}", name.trim()));
                }
            }
        }
        "ruby" | "rb" => {
            for line in code.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with("def ") {
                    if let Some(name) = trimmed.strip_prefix("def ") {
                        // Handle `def self.method_name` → strip the `self.` receiver.
                        let name = name
                            .trim_start_matches("self.")
                            .split('(')
                            .next()
                            .unwrap_or(name)
                            .split_whitespace()
                            .next()
                            .unwrap_or(name);
                        refs.push(format!("fn:{}", name.trim()));
                    }
                } else if trimmed.starts_with("class ") {
                    if let Some(name) = trimmed.strip_prefix("class ") {
                        let name = name
                            .split_whitespace()
                            .next()
                            .unwrap_or(name)
                            .split('<')
                            .next()
                            .unwrap_or(name);
                        refs.push(format!("type:{}", name.trim()));
                    }
                } else if trimmed.starts_with("module ")
                    && let Some(name) = trimmed.strip_prefix("module ")
                {
                    let name = name.split_whitespace().next().unwrap_or(name);
                    refs.push(format!("mod:{}", name.trim()));
                }
            }
        }
        "php" => {
            for line in code.lines() {
                let trimmed = line.trim();
                // Strip visibility modifiers.
                let bare = trimmed
                    .trim_start_matches("public ")
                    .trim_start_matches("private ")
                    .trim_start_matches("protected ")
                    .trim_start_matches("static ")
                    .trim_start_matches("abstract ")
                    .trim_start_matches("final ");
                if bare.starts_with("function ") {
                    if let Some(name) = bare.strip_prefix("function ") {
                        let name = name.split('(').next().unwrap_or(name);
                        refs.push(format!("fn:{}", name.trim()));
                    }
                } else if bare.starts_with("class ") {
                    if let Some(name) = bare.strip_prefix("class ") {
                        let name = name
                            .split_whitespace()
                            .next()
                            .unwrap_or(name)
                            .split('{')
                            .next()
                            .unwrap_or(name);
                        refs.push(format!("type:{}", name.trim()));
                    }
                } else if bare.starts_with("interface ")
                    && let Some(name) = bare.strip_prefix("interface ")
                {
                    let name = name
                        .split_whitespace()
                        .next()
                        .unwrap_or(name)
                        .split('{')
                        .next()
                        .unwrap_or(name);
                    refs.push(format!("type:{}", name.trim()));
                }
            }
        }
        "c" | "cpp" | "c++" => {
            const C_KEYWORDS: &[&str] = &[
                "if", "else", "for", "while", "do", "switch", "return", "break", "continue",
                "case", "default", "sizeof", "typedef", "extern", "static", "inline", "const",
                "volatile", "register", "auto",
            ];
            for line in code.lines() {
                let trimmed = line.trim();
                if let Some(after_include) = trimmed.strip_prefix("#include") {
                    // Extract the header name from `#include <name>` or `#include "name"`.
                    let rest = after_include.trim();
                    let name = rest
                        .trim_start_matches('<')
                        .trim_end_matches('>')
                        .trim_start_matches('"')
                        .trim_end_matches('"');
                    if !name.is_empty() {
                        refs.push(format!("mod:{}", name));
                    }
                } else if trimmed.starts_with("class ") {
                    // C++ class declaration.
                    if let Some(name) = trimmed.strip_prefix("class ") {
                        let name = name
                            .split_whitespace()
                            .next()
                            .unwrap_or(name)
                            .split('{')
                            .next()
                            .unwrap_or(name)
                            .split(':')
                            .next()
                            .unwrap_or(name);
                        if !name.trim().is_empty() {
                            refs.push(format!("type:{}", name.trim()));
                        }
                    }
                } else if let Some(paren_pos) = trimmed.find('(') {
                    // Function definition/declaration heuristic:
                    // `ReturnType function_name(` — last whitespace-delimited token before `(`.
                    let before = trimmed[..paren_pos].trim();
                    // Reject lines that are clearly not declarations (comments, macros, calls
                    // inside control flow).
                    if !before.starts_with("//")
                        && !before.starts_with("/*")
                        && !before.starts_with('#')
                        && let Some(name) = before.split_whitespace().last()
                    {
                        // Strip pointer/reference decorators.
                        let name = name.trim_start_matches('*').trim_start_matches('&');
                        if name.len() >= MENTION_MIN_LEN
                            && !C_KEYWORDS.contains(&name)
                            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                        {
                            refs.push(format!("fn:{}", name));
                        }
                    }
                }
            }
        }
        _ => {
            // Generic fallback: call-shaped `identifier(` patterns as fn refs so
            // unknown languages degrade gracefully instead of to nothing.
            // Conservative: requires >= MENTION_MIN_LEN chars and skips universal keywords.
            const FALLBACK_KEYWORDS: &[&str] = &[
                "if", "for", "while", "match", "switch", "return", "catch", "print", "println",
                "assert", "panic", "format", "main", "else", "elif",
            ];
            for line in code.lines() {
                let bytes = line.as_bytes();
                let mut start: Option<usize> = None;
                for (i, &b) in bytes.iter().enumerate() {
                    let is_ident = b.is_ascii_alphanumeric() || b == b'_';
                    match (start, is_ident) {
                        (None, true) if b.is_ascii_alphabetic() || b == b'_' => {
                            start = Some(i);
                        }
                        (Some(s), false) => {
                            if b == b'(' {
                                let tok = &line[s..i];
                                if tok.len() >= MENTION_MIN_LEN && !FALLBACK_KEYWORDS.contains(&tok)
                                {
                                    refs.push(format!("fn:{}", tok));
                                }
                            }
                            start = None;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    refs
}

/// Floor on mention/call-token name length: below this, prose words and
/// generic identifiers (`new`, `get`, `run`) flood the channel with noise.
pub(crate) const MENTION_MIN_LEN: usize = 4;

/// Collect backtick-span symbol mentions from one PROSE line, as
/// (0-based line index, name) pairs — the per-format half of the Wave-2
/// `Mentions` channel (graph-type roadmap). Callers are the doc parsers'
/// line loops, which know listing/literal fence state, so a backtick span
/// inside a code example never reaches here (the same division of labor as
/// `doc_refs`: extraction per-format, resolution format-neutral in the
/// linker).
///
/// Precision guards live on both sides. Here: the span must be
/// identifier-shaped (starts `[A-Za-z_]`, only `[A-Za-z0-9_:.]` after an
/// optional trailing `()`), at least `MENTION_MIN_LEN` chars, and a single
/// token (no spaces — `aden gen .` is a command, not a symbol). At link
/// time: the name must resolve to exactly ONE code anchor.
pub(crate) fn collect_backtick_mentions(line: &str, idx: usize, out: &mut Vec<(usize, String)>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'`' {
            i += 1;
            continue;
        }
        let Some(close) = line[i + 1..].find('`') else {
            return;
        };
        let span = &line[i + 1..i + 1 + close];
        i += close + 2;
        if let Some(name) = mention_candidate(span) {
            out.push((idx, name.to_string()));
        }
    }
}

/// Supersede-context detection for prose cross-references (Wave 3
/// `Supersedes`). A ref on a line with supersede language becomes a directed
/// NEW —Supersedes→ OLD edge; this returns which side the enclosing doc is on:
/// - `Some("by")` — passive ("Superseded … by <<X>>"): the REFERENCED doc
///   supersedes the enclosing one;
/// - `Some("of")` — active ("supersedes <<X>>"): the enclosing doc supersedes
///   the referenced one;
/// - `None` — no supersede language; the ref stays an ordinary cross-reference.
///
/// `"superseded" + "by"` is checked first so the passive form wins when a line
/// somehow carries both phrasings (the rarer, more specific pattern).
fn contains_ascii_icase(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    haystack.windows(needle_lower.len()).any(|w| {
        w.iter()
            .zip(needle_lower)
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
    })
}

pub(crate) fn supersede_direction(line: &str) -> Option<&'static str> {
    let bytes = line.as_bytes();
    if !contains_ascii_icase(bytes, b"supersed") {
        return None;
    }
    if contains_ascii_icase(bytes, b"superseded") && contains_ascii_icase(bytes, b"by") {
        Some("by")
    } else {
        Some("of")
    }
}

/// A glossary entry found by a format parser: the per-format half of Term
/// extraction. `slug` is the explicit `[[anchor]]` when the author declared
/// one, else `term_slug(name)`.
pub(crate) struct GlossaryEntry {
    pub name: String,
    pub slug: String,
    pub definition: String,
}

/// Build the Term node for a glossary entry — the format-neutral half. The
/// term's own `doc_mentions` attribute carries the term name (when
/// identifier-shaped) plus any backticked names in the definition, so terms
/// link to the code they define through the ordinary Mentions channel with
/// its unambiguous-only guard — no new resolution machinery.
pub(crate) fn build_term_document(
    project: &str,
    file_source: &CodeSource<'_>,
    entry: &GlossaryEntry,
) -> Document {
    let mut attrs = file_source.attributes_without_span("term");
    attrs.insert("term_name".to_string(), entry.name.clone());
    let mut mentions: Vec<(usize, String)> = Vec::new();
    if let Some(n) = mention_candidate(&entry.name) {
        mentions.push((0, n.to_string()));
    }
    for (i, line) in entry.definition.lines().enumerate() {
        collect_backtick_mentions(line, i, &mut mentions);
    }
    let mut names: Vec<String> = mentions.into_iter().map(|(_, n)| n).collect();
    names.sort();
    names.dedup();
    if !names.is_empty() {
        attrs.insert("doc_mentions".to_string(), names.join(","));
    }
    Document {
        anchor: make_term_anchor(project, &entry.slug),
        node_type: aden_core::NodeType::Term,
        attributes: attrs,
        blocks: vec![
            aden_core::Block::Paragraph(entry.name.clone()),
            aden_core::Block::Paragraph(entry.definition.clone()),
        ],
        source_span: None,
        metadata: None,
        confidence: 0.9,
    }
}

/// True when a title marks glossary content — the gate for Term-node
/// extraction (Wave 2 remainder). Ordinary description lists are prose; only
/// a glossary-titled section, or any section of a glossary-titled document,
/// emits `aden://term/` nodes.
pub(crate) fn is_glossary_title(title: &str) -> bool {
    title.to_lowercase().contains("glossary")
}

/// Slug for a term anchor: lowercase, alphanumerics kept, every other run
/// collapsed to one `-` (matches the doc-heading slug discipline).
pub(crate) fn term_slug(name: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

/// Anchor for a glossary term node.
pub(crate) fn make_term_anchor(project: &str, slug: &str) -> String {
    format!("aden://term/{project}/{slug}")
}

/// The identifier-shaped core of a backtick span, or None if the span is not
/// a plausible symbol mention (commands, flags, paths, prose).
pub(crate) fn mention_candidate(span: &str) -> Option<&str> {
    let name = span.trim().trim_end_matches("()");
    if name.len() < MENTION_MIN_LEN {
        return None;
    }
    let mut chars = name.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '.')) {
        return None;
    }
    Some(name)
}

/// Call-shaped identifiers in a doc code listing — the language-NEUTRAL half
/// of the Wave-2 `Demonstrates` channel: any `[A-Za-z_][A-Za-z0-9_]*` token
/// immediately followed by `(`, at least `MENTION_MIN_LEN` chars, minus
/// universal keywords. Works for every language the listing might hold (the
/// per-language `extract_code_references` declarations remain a parallel,
/// richer signal where the language is known). Deduped + sorted for
/// deterministic attribute output.
pub(crate) fn listing_call_tokens(code: &str) -> Vec<String> {
    const KEYWORDS: &[&str] = &[
        "if", "for", "while", "match", "switch", "return", "catch", "print", "println", "assert",
        "panic", "format", "main",
    ];
    let mut out: Vec<String> = Vec::new();
    for line in code.lines() {
        let bytes = line.as_bytes();
        let mut start: Option<usize> = None;
        for (i, &b) in bytes.iter().enumerate() {
            let is_ident = b.is_ascii_alphanumeric() || b == b'_';
            match (start, is_ident) {
                (None, true) if b.is_ascii_alphabetic() || b == b'_' => start = Some(i),
                (Some(s), false) => {
                    if b == b'(' {
                        let tok = &line[s..i];
                        if tok.len() >= MENTION_MIN_LEN && !KEYWORDS.contains(&tok) {
                            out.push(tok.to_string());
                        }
                    }
                    start = None;
                }
                _ => {}
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::extract_code_references;
    use super::infer_project_name;
    use super::{
        collect_backtick_mentions, infer_project_root, listing_call_tokens, project_relative_file,
    };
    use std::fs;

    #[test]
    fn backtick_mentions_extract_identifiers_only() {
        let mut out = Vec::new();
        collect_backtick_mentions(
            "The `helper_fn` routine (also `Type::method()` and `pkg.attr`) beats `aden gen .`, `--fix`, and `ab`.",
            7,
            &mut out,
        );
        let names: Vec<&str> = out.iter().map(|(_, n)| n.as_str()).collect();
        assert_eq!(names, vec!["helper_fn", "Type::method", "pkg.attr"]);
        assert!(out.iter().all(|(i, _)| *i == 7));
    }

    #[test]
    fn call_tokens_are_neutral_and_guarded() {
        let toks = listing_call_tokens(
            "let s = helper_fn(\"hi\");\nif check(x) { obj.method_name(1) }\nfor(;;) {}\nab(1);",
        );
        // `check` passes (>=4, not a keyword); `if`/`for` keywords and the
        // short `ab` do not; method calls extract their bare name.
        assert_eq!(toks, vec!["check", "helper_fn", "method_name"]);
    }

    #[test]
    fn project_name_is_consistent_for_absolute_and_relative_paths() {
        // A manifest-bearing dir; a file whose nearest marker is that dir.
        let base = std::env::temp_dir().join("aden_infer_test_proj");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("sub")).unwrap();
        fs::write(base.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        fs::write(base.join("sub/script.ps1"), "function Foo {}\n").unwrap();

        // Absolute path resolves to the manifest dir's name.
        let abs = base.join("sub/script.ps1");
        let from_abs = infer_project_name(&abs);
        assert_eq!(from_abs, "aden_infer_test_proj");

        // Relative path whose manifest sits at cwd must resolve to the SAME name,
        // not "unknown" (the M10 regression: gen used absolute, heal used relative).
        let prev = std::env::current_dir().unwrap();
        std::env::set_current_dir(&base).unwrap();
        let from_rel = infer_project_name(std::path::Path::new("./sub/script.ps1"));
        std::env::set_current_dir(&prev).unwrap();
        assert_eq!(from_rel, from_abs, "relative path must match absolute");

        let _ = fs::remove_dir_all(&base);
    }

    /// Manifest-less tree with a VCS root (the Linux-kernel layout): the
    /// module name is the top-level directory under the repo root, NOT a
    /// global "unknown" bucket — `mm/page_alloc.c` → `mm`,
    /// `net/core/sock.c` → `net`.
    #[test]
    fn manifestless_repo_uses_top_level_dir_as_module() {
        let base = std::env::temp_dir().join("aden_infer_test_kernel");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join(".git")).unwrap();
        fs::create_dir_all(base.join("mm")).unwrap();
        fs::create_dir_all(base.join("net/core")).unwrap();
        fs::write(base.join("mm/page_alloc.c"), "int x;\n").unwrap();
        fs::write(base.join("net/core/sock.c"), "int y;\n").unwrap();
        fs::write(base.join("main.c"), "int z;\n").unwrap();

        assert_eq!(infer_project_name(&base.join("mm/page_alloc.c")), "mm");
        assert_eq!(
            infer_project_name(&base.join("net/core/sock.c")),
            "net",
            "nested files group by TOP-level subsystem, not their leaf dir"
        );
        // A root-level file has no top-level subdir — its parent (the repo
        // dir itself) is the honest group.
        assert_eq!(
            infer_project_name(&base.join("main.c")),
            "aden_infer_test_kernel"
        );

        let _ = fs::remove_dir_all(&base);
    }

    /// No manifest AND no VCS root (tarball checkout): the file's own
    /// directory still beats a global "unknown".
    #[test]
    fn manifestless_no_vcs_falls_back_to_parent_dir() {
        let base = std::env::temp_dir().join("aden_infer_test_tarball");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("drivers")).unwrap();
        fs::write(base.join("drivers/thing.c"), "int x;\n").unwrap();

        assert_eq!(infer_project_name(&base.join("drivers/thing.c")), "drivers");

        let _ = fs::remove_dir_all(&base);
    }

    /// Git-only repo (no manifest): Python and generic (PowerShell) files under
    /// src/ must resolve to the SAME project component — both use the
    /// VCS-root top-level-dir fallback, which is "src" for src/foo.py.
    #[test]
    fn git_only_repo_python_and_generic_same_project_component() {
        let base = std::env::temp_dir().join("aden_infer_test_gitonly");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join(".git")).unwrap();
        fs::create_dir_all(base.join("src")).unwrap();
        fs::write(
            base.join("src/module.py"),
            "def compute_checksum(data): pass\n",
        )
        .unwrap();
        fs::write(base.join("src/utils.ps1"), "function Get-Foo {}\n").unwrap();

        let py = infer_project_name(&base.join("src/module.py"));
        let ps1 = infer_project_name(&base.join("src/utils.ps1"));
        assert_eq!(
            py, ps1,
            "Python and PowerShell files under src/ must share the same project component; \
             got py={py:?} ps1={ps1:?}"
        );
        assert_eq!(py, "src", "git-only src/ files must resolve to 'src'");

        let _ = fs::remove_dir_all(&base);
    }

    /// pom.xml manifest: project name = directory containing pom.xml.
    #[test]
    fn pom_xml_inferred_as_project_name() {
        let base = std::env::temp_dir().join("aden_infer_test_pom");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("src/main/java")).unwrap();
        fs::write(base.join("pom.xml"), "<project/>\n").unwrap();
        fs::write(base.join("src/main/java/Foo.java"), "public class Foo {}\n").unwrap();

        assert_eq!(
            infer_project_name(&base.join("src/main/java/Foo.java")),
            "aden_infer_test_pom",
            "pom.xml ancestor must be used as project root"
        );

        let _ = fs::remove_dir_all(&base);
    }

    /// build.gradle manifest: project name = directory containing build.gradle.
    #[test]
    fn build_gradle_inferred_as_project_name() {
        let base = std::env::temp_dir().join("aden_infer_test_gradle");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("src/main")).unwrap();
        fs::write(base.join("build.gradle"), "// gradle\n").unwrap();
        fs::write(base.join("src/main/Foo.kt"), "fun foo() {}\n").unwrap();

        assert_eq!(
            infer_project_name(&base.join("src/main/Foo.kt")),
            "aden_infer_test_gradle",
            "build.gradle ancestor must be used as project root"
        );

        let _ = fs::remove_dir_all(&base);
    }

    /// build.gradle.kts manifest: project name = directory containing build.gradle.kts.
    #[test]
    fn build_gradle_kts_inferred_as_project_name() {
        let base = std::env::temp_dir().join("aden_infer_test_gradle_kts");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("src")).unwrap();
        fs::write(base.join("build.gradle.kts"), "// gradle kts\n").unwrap();
        fs::write(base.join("src/Bar.kt"), "fun bar() {}\n").unwrap();

        assert_eq!(
            infer_project_name(&base.join("src/Bar.kt")),
            "aden_infer_test_gradle_kts",
            "build.gradle.kts ancestor must be used as project root"
        );

        let _ = fs::remove_dir_all(&base);
    }

    /// Gemfile manifest: project name = directory containing Gemfile,
    /// NOT a lib/-derived dotted path.
    #[test]
    fn gemfile_inferred_as_project_name_not_lib_path() {
        let base = std::env::temp_dir().join("aden_infer_test_gemfile");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("lib/my_gem")).unwrap();
        fs::write(base.join("Gemfile"), "source 'https://rubygems.org'\n").unwrap();
        fs::write(base.join("lib/my_gem/client.rb"), "class Client; end\n").unwrap();

        assert_eq!(
            infer_project_name(&base.join("lib/my_gem/client.rb")),
            "aden_infer_test_gemfile",
            "Gemfile ancestor must be used as project root (not lib/-derived path)"
        );

        let _ = fs::remove_dir_all(&base);
    }

    /// setup.cfg manifest: project name = directory containing setup.cfg.
    #[test]
    fn setup_cfg_inferred_as_project_name() {
        let base = std::env::temp_dir().join("aden_infer_test_setup_cfg");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("src/mypackage")).unwrap();
        fs::write(base.join("setup.cfg"), "[metadata]\nname = mypackage\n").unwrap();
        fs::write(base.join("src/mypackage/mod.py"), "def foo(): pass\n").unwrap();

        assert_eq!(
            infer_project_name(&base.join("src/mypackage/mod.py")),
            "aden_infer_test_setup_cfg",
            "setup.cfg ancestor must be used as project root"
        );

        let _ = fs::remove_dir_all(&base);
    }

    // ── extract_code_references per-language tests ─────────────────────────

    #[test]
    fn java_extracts_class_interface_and_method_refs() {
        let code = "public class OrderService {\n    public void processOrder(Order o) {}\n    private String formatId(int id) { return \"\"; }\n}\npublic interface Repository {}\n";
        let refs = extract_code_references(code, "java");
        assert!(
            refs.contains(&"type:OrderService".to_string()),
            "class decl → type ref; got {:?}",
            refs
        );
        assert!(
            refs.contains(&"type:Repository".to_string()),
            "interface decl → type ref; got {:?}",
            refs
        );
        assert!(
            refs.contains(&"fn:processOrder".to_string()),
            "method decl → fn ref; got {:?}",
            refs
        );
        assert!(
            refs.contains(&"fn:formatId".to_string()),
            "private method → fn ref; got {:?}",
            refs
        );
    }

    #[test]
    fn kotlin_extracts_fun_class_object_interface() {
        let code = "fun computeTotal(items: List<Item>): Int {\n    return 0\n}\nclass CartService\nobject Singleton\ninterface Validator\n";
        let refs = extract_code_references(code, "kotlin");
        assert!(
            refs.contains(&"fn:computeTotal".to_string()),
            "fun decl → fn ref; got {:?}",
            refs
        );
        assert!(
            refs.contains(&"type:CartService".to_string()),
            "class → type ref; got {:?}",
            refs
        );
        assert!(
            refs.contains(&"type:Singleton".to_string()),
            "object → type ref; got {:?}",
            refs
        );
        assert!(
            refs.contains(&"type:Validator".to_string()),
            "interface → type ref; got {:?}",
            refs
        );
    }

    #[test]
    fn csharp_extracts_class_interface_namespace() {
        let code = "namespace MyApp.Services\npublic class UserService {}\npublic interface IUserRepo {}\n";
        let refs = extract_code_references(code, "csharp");
        assert!(
            refs.contains(&"mod:MyApp.Services".to_string()),
            "namespace → mod ref; got {:?}",
            refs
        );
        assert!(
            refs.contains(&"type:UserService".to_string()),
            "class → type ref; got {:?}",
            refs
        );
        assert!(
            refs.contains(&"type:IUserRepo".to_string()),
            "interface → type ref; got {:?}",
            refs
        );
        // "cs" alias must produce identical output.
        let refs2 = extract_code_references(code, "cs");
        assert_eq!(refs, refs2, "\"cs\" alias must produce identical output");
    }

    #[test]
    fn ruby_extracts_def_class_module() {
        let code = "module Billing\n  class Invoice\n    def calculate_total(items)\n    end\n    def self.create(attrs)\n    end\n  end\nend\n";
        let refs = extract_code_references(code, "ruby");
        assert!(
            refs.contains(&"mod:Billing".to_string()),
            "module → mod ref; got {:?}",
            refs
        );
        assert!(
            refs.contains(&"type:Invoice".to_string()),
            "class → type ref; got {:?}",
            refs
        );
        assert!(
            refs.contains(&"fn:calculate_total".to_string()),
            "def → fn ref; got {:?}",
            refs
        );
        // "rb" alias must produce identical output.
        let refs2 = extract_code_references(code, "rb");
        assert_eq!(refs, refs2, "\"rb\" alias must produce identical output");
    }

    #[test]
    fn php_extracts_function_class_interface() {
        let code = "<?php\nclass PaymentGateway {}\ninterface Billable {}\nfunction process_payment($amount) {}\n";
        let refs = extract_code_references(code, "php");
        assert!(
            refs.contains(&"type:PaymentGateway".to_string()),
            "class → type ref; got {:?}",
            refs
        );
        assert!(
            refs.contains(&"type:Billable".to_string()),
            "interface → type ref; got {:?}",
            refs
        );
        assert!(
            refs.contains(&"fn:process_payment".to_string()),
            "function → fn ref; got {:?}",
            refs
        );
    }

    #[test]
    fn c_extracts_function_defs_and_includes() {
        let code = "#include <stdio.h>\n#include \"mylib.h\"\nint compute_sum(int a, int b) {\n    return a + b;\n}\nvoid reset_state(void) {}\n";
        let refs = extract_code_references(code, "c");
        assert!(
            refs.contains(&"mod:stdio.h".to_string()),
            "system include → mod ref; got {:?}",
            refs
        );
        assert!(
            refs.contains(&"mod:mylib.h".to_string()),
            "local include → mod ref; got {:?}",
            refs
        );
        assert!(
            refs.contains(&"fn:compute_sum".to_string()),
            "int fn → fn ref; got {:?}",
            refs
        );
        assert!(
            refs.contains(&"fn:reset_state".to_string()),
            "void fn → fn ref; got {:?}",
            refs
        );
    }

    #[test]
    fn cpp_extracts_function_defs_class_and_includes() {
        let code = "#include <vector>\nclass Matrix {\npublic:\n    double determinant() const;\n};\nvoid transform(Matrix& m) {}\n";
        let refs = extract_code_references(code, "cpp");
        assert!(
            refs.contains(&"mod:vector".to_string()),
            "system include → mod ref; got {:?}",
            refs
        );
        assert!(
            refs.contains(&"type:Matrix".to_string()),
            "class → type ref; got {:?}",
            refs
        );
        assert!(
            refs.contains(&"fn:transform".to_string()),
            "fn def → fn ref; got {:?}",
            refs
        );
        // "c++" alias must produce identical output.
        let refs2 = extract_code_references(code, "c++");
        assert_eq!(refs, refs2, "\"c++\" alias must produce identical output");
    }

    #[test]
    fn generic_fallback_extracts_call_shaped_identifiers() {
        // Unknown language: call-shaped `identifier(` tokens must not be silently dropped.
        let code = "send_request(payload)\nparse_response(data)\nif x { }\nab(1)\n";
        let refs = extract_code_references(code, "someunknownlang");
        assert!(
            refs.contains(&"fn:send_request".to_string()),
            "call → fn ref in fallback; got {:?}",
            refs
        );
        assert!(
            refs.contains(&"fn:parse_response".to_string()),
            "call → fn ref in fallback; got {:?}",
            refs
        );
        // Short names (< MENTION_MIN_LEN = 4) must be excluded.
        assert!(
            !refs.contains(&"fn:ab".to_string()),
            "short token must be excluded; got {:?}",
            refs
        );
    }

    // ── project_relative_file + infer_project_root tests ──────────────────────

    /// Gap 11: two files with the same basename in different subdirs of one project
    /// must produce DISTINCT project-relative paths and therefore distinct anchors.
    #[test]
    fn project_relative_file_distinguishes_same_basename_in_different_dirs() {
        let base = std::env::temp_dir().join("aden_prf_collision_test");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("src/commands")).unwrap();
        fs::create_dir_all(base.join("src/util")).unwrap();
        fs::write(base.join("Cargo.toml"), "[package]\nname = \"mycrate\"\n").unwrap();
        fs::write(base.join("src/commands/heal.rs"), "pub fn heal() {}").unwrap();
        fs::write(base.join("src/util/heal.rs"), "pub fn heal_util() {}").unwrap();

        let root = infer_project_root(&base.join("src/commands/heal.rs"));
        let rel_commands = project_relative_file(&base.join("src/commands/heal.rs"), &root);
        let rel_util = project_relative_file(&base.join("src/util/heal.rs"), &root);

        assert_ne!(
            rel_commands, rel_util,
            "same-basename files in different subdirs must have distinct project-relative paths; \
             got commands={rel_commands:?} util={rel_util:?}"
        );
        assert_eq!(rel_commands, "src/commands/heal.rs");
        assert_eq!(rel_util, "src/util/heal.rs");

        let _ = fs::remove_dir_all(&base);
    }

    /// Invariant: for a git-only repo with a single file at src/lib.rs, the
    /// project root is the `src/` dir (VCS first-component logic) and the
    /// project-relative file is just `lib.rs`.  The resulting anchor
    /// `aden://module/src/lib.rs#symbol` is UNCHANGED from the pre-refactor
    /// value — the merge_engine_integration test constants must stay valid.
    #[test]
    fn git_only_src_lib_rs_anchor_invariant() {
        let base = std::env::temp_dir().join("aden_prf_git_only_invariant");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join(".git")).unwrap();
        fs::create_dir_all(base.join("src")).unwrap();
        fs::write(base.join("src/lib.rs"), "pub fn alpha() {}").unwrap();

        let path = base.join("src/lib.rs");
        let proj_name = infer_project_name(&path);
        let root = infer_project_root(&path);
        let rel = project_relative_file(&path, &root);

        assert_eq!(
            proj_name, "src",
            "project name must be 'src' for git-only src/lib.rs"
        );
        assert_eq!(
            rel, "lib.rs",
            "project-relative file for src/lib.rs in git-only repo must be 'lib.rs'"
        );
        // The full anchor format:
        let anchor = super::make_anchor(&proj_name, &rel, "alpha");
        assert_eq!(
            anchor, "aden://module/src/lib.rs#alpha",
            "anchor must match merge_engine_integration constant"
        );

        let _ = fs::remove_dir_all(&base);
    }

    /// Manifest-bearing repo: project root is the Cargo.toml directory, and
    /// project-relative file includes the subdirectory path.
    #[test]
    fn manifest_bearing_project_relative_file_includes_subdir() {
        let base = std::env::temp_dir().join("aden_prf_manifest_test");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("src/commands")).unwrap();
        fs::write(base.join("Cargo.toml"), "[package]\nname = \"aden-cli\"\n").unwrap();
        fs::write(base.join("src/commands/heal.rs"), "pub fn heal() {}").unwrap();

        let path = base.join("src/commands/heal.rs");
        let root = infer_project_root(&path);
        let rel = project_relative_file(&path, &root);

        assert_eq!(rel, "src/commands/heal.rs");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn project_root_cache_matches_infer_project_root_across_layouts() {
        let base = std::env::temp_dir().join(format!(
            "aden_project_root_cache_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);

        // 1. Manifest root with sibling packages + a nested sub-package manifest.
        let mono = base.join("mono");
        fs::create_dir_all(mono.join("src/pkg_a")).unwrap();
        fs::create_dir_all(mono.join("src/pkg_b")).unwrap();
        fs::create_dir_all(mono.join("subpkg/mod")).unwrap();
        fs::write(mono.join("pyproject.toml"), "[project]\nname='mono'\n").unwrap();
        fs::write(
            mono.join("subpkg/pyproject.toml"),
            "[project]\nname='sub'\n",
        )
        .unwrap();
        let f_a = mono.join("src/pkg_a/a.py");
        let f_b = mono.join("src/pkg_b/b.py");
        let f_sub = mono.join("subpkg/mod/c.py");
        fs::write(&f_a, "x = 1\n").unwrap();
        fs::write(&f_b, "y = 2\n").unwrap();
        fs::write(&f_sub, "z = 3\n").unwrap();

        // 2. Gemspec-only manifest root.
        let gem = base.join("gem");
        fs::create_dir_all(gem.join("lib")).unwrap();
        fs::write(gem.join("demo.gemspec"), "").unwrap();
        let f_gem = gem.join("lib/app.rb");
        fs::write(&f_gem, "def hi; end\n").unwrap();

        // 3. Manifest-less git repo (subdir vs root-level file).
        let git_repo = base.join("git_only");
        fs::create_dir_all(git_repo.join(".git")).unwrap();
        fs::create_dir_all(git_repo.join("pkg/deep")).unwrap();
        let f_git_sub = git_repo.join("pkg/deep/m.py");
        let f_git_root = git_repo.join("top.py");
        fs::write(&f_git_sub, "a = 1\n").unwrap();
        fs::write(&f_git_root, "b = 2\n").unwrap();

        // 4. Negative control: plain directory with no manifest or .git.
        let plain = base.join("plain/inner");
        fs::create_dir_all(&plain).unwrap();
        let f_plain = plain.join("lonely.py");
        fs::write(&f_plain, "c = 3\n").unwrap();

        let mut cache = super::ProjectRootCache::default();
        for file in [
            &f_a,
            &f_b,
            &f_sub,
            &f_gem,
            &f_git_sub,
            &f_git_root,
            &f_plain,
        ] {
            assert_eq!(
                cache.infer_project_root_for_file(file),
                infer_project_root(file),
                "mismatch for {}",
                file.display()
            );
        }
        assert_eq!(
            cache.infer_project_root_for_file(&f_plain),
            fs::canonicalize(&plain).unwrap()
        );
        assert_ne!(
            cache.infer_project_root_for_file(&f_sub),
            cache.infer_project_root_for_file(&f_a)
        );

        let _ = fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
pub(crate) mod metadata_counts {
    use std::cell::Cell;
    // Counts only metadata work within an explicitly activated test scope.
    // No production state or cache is involved.
    thread_local! {
        static COUNTS: Cell<Option<(usize, usize, usize, usize)>> = const { Cell::new(None) };
    }
    pub struct Scope;
    impl Drop for Scope {
        fn drop(&mut self) {
            COUNTS.with(|c| c.set(None));
        }
    }
    impl Scope {
        pub fn start() -> Self {
            COUNTS.with(|c| {
                assert!(c.get().is_none(), "metadata counting scope already active");
                c.set(Some((0, 0, 0, 0)));
            });
            Self
        }
        pub fn counts(&self) -> (usize, usize) {
            let (reads, _, hashes, _) = self.totals();
            (reads, hashes)
        }
        pub fn totals(&self) -> (usize, usize, usize, usize) {
            COUNTS.with(|c| c.get().unwrap())
        }
    }
    pub fn record_read(bytes: usize) {
        COUNTS.with(|c| {
            if let Some((reads, read_bytes, hashes, hash_bytes)) = c.get() {
                c.set(Some((reads + 1, read_bytes + bytes, hashes, hash_bytes)));
            }
        });
    }
    pub fn record_hash(bytes: usize) {
        COUNTS.with(|c| {
            if let Some((reads, read_bytes, hashes, hash_bytes)) = c.get() {
                c.set(Some((reads, read_bytes, hashes + 1, hash_bytes + bytes)));
            }
        });
    }
}
