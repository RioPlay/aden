// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later

use aden_parse::c_resolver::{C_FUNCTION_ROLE_ATTR, C_LOCAL_HEADERS_ATTR, CFunctionRole};
use aden_parse::typescript_resolver::TS_REEXPORTS_ATTR;
use aden_store::{GraphStorage, StoreError};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

/// Lookup abstraction over the symbol-name index so owned (`Cow`) and borrowed
/// (`&str`) maps work identically in production linking and unit tests.
trait NameLookup<'a> {
    fn get_cands(&self, key: &str) -> Option<&[&'a str]>;
    fn contains_name(&self, key: &str) -> bool {
        self.get_cands(key).is_some()
    }
}

impl<'a> NameLookup<'a> for HashMap<&str, Vec<&'a str>> {
    fn get_cands(&self, key: &str) -> Option<&[&'a str]> {
        self.get(key).map(Vec::as_slice)
    }
}

impl<'a> NameLookup<'a> for HashMap<Cow<'_, str>, Vec<&'a str>> {
    fn get_cands(&self, key: &str) -> Option<&[&'a str]> {
        self.get(key).map(Vec::as_slice)
    }
}

/// Strip balanced `<...>` generic argument/parameter lists from a symbol or
/// call path without consuming `->` arrows, and collapse turbofish `::::`
/// separators into `::` (e.g. `Vec::<i32>::new` → `Vec::new`,
/// `Boxed<T>::new` → `Boxed::new`).
fn strip_balanced_generics(input: &str) -> Cow<'_, str> {
    if !input.contains('<') {
        return Cow::Borrowed(input);
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let ch = input[i..].chars().next().unwrap();
        let len = ch.len_utf8();
        if ch == '<' {
            depth += 1;
        } else if ch == '>' && depth > 0 {
            // Do not treat the `>` of `->` as closing a generic list.
            let prev_is_dash = i > 0 && bytes[i - 1] == b'-';
            if !prev_is_dash {
                depth -= 1;
            }
        } else if depth == 0 {
            out.push(ch);
        }
        i += len;
    }
    while out.contains("::::") {
        out = out.replace("::::", "::");
    }
    Cow::Owned(out)
}

/// Normalize a Rust crate/module name for cross-crate comparison (`aden_store` ↔ `aden-store`).
fn crate_names_match(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes().zip(b.bytes()).all(|(x, y)| {
            let nx = if x == b'_' { b'-' } else { x };
            let ny = if y == b'_' { b'-' } else { y };
            nx.eq_ignore_ascii_case(&ny)
        })
}

/// The per-kind edge record slices `link_store_edges` writes, bundled into one
/// argument. Every record is the same shape (anchor -> target list); the field
/// name picks the EdgeType. `cochange` carries git co-change pairs and
/// `test_anchors` the set of test-symbol anchors (callers whose `Calls` are
/// reclassified as `Tests`).
pub(crate) struct EdgeRecords<'a> {
    pub(crate) calls: &'a [(String, Vec<String>)],
    pub(crate) uses: &'a [(String, Vec<String>)],
    pub(crate) refs: &'a [(String, Vec<String>)],
    pub(crate) implements: &'a [(String, Vec<String>)],
    pub(crate) mutates: &'a [(String, Vec<String>)],
    pub(crate) member_of: &'a [(String, Vec<String>)],
    pub(crate) mentions: &'a [(String, Vec<String>)],
    pub(crate) supersedes: &'a [(String, Vec<String>)],
    pub(crate) demonstrates: &'a [(String, Vec<String>)],
    pub(crate) terms: &'a [(String, Vec<String>)],
    pub(crate) cochange: &'a [crate::types::CochangePair],
    pub(crate) test_anchors: &'a std::collections::HashSet<String>,
}
/// The first nonempty path segment identifies the project or crate.
fn module_from_anchor(anchor: &str) -> Option<&str> {
    let rest = anchor.strip_prefix("aden://module/")?;
    let path = rest.split('#').next()?;
    path.split('/').find(|segment| !segment.is_empty())
}

/// Resolve `include::` directives (the `doc_includes` channel) into directional
/// `Requires` edges: an including document depends on each file it pulls in.
/// Resolution is file-wise by stem (an include names a file, not a fragment),
/// pointing at that file's representative (first) doc node. Runs as a separate
/// additive pass after `link_store_edges`; `put_edges_bulk` appends, so edges
/// already written are kept.
pub(crate) fn link_include_edges<S: GraphStorage>(
    storage: &S,
    include_records: &[(String, Vec<String>)],
) -> Result<(), Box<dyn std::error::Error>> {
    use aden_core::EdgeType;
    if include_records.is_empty() {
        return Ok(());
    }
    let anchors = storage.get_all_anchors()?;
    // File stem -> declaring doc anchors (sorted/deduped for deterministic picks).
    let mut stem_index: HashMap<&str, Vec<&str>> = HashMap::new();
    for anchor in &anchors {
        if let Some(file_key) = doc_anchor_file(anchor)
            && let Some(stem) = std::path::Path::new(file_key)
                .file_stem()
                .and_then(|s| s.to_str())
        {
            stem_index.entry(stem).or_default().push(anchor.as_str());
        }
    }
    for cands in stem_index.values_mut() {
        cands.sort_unstable();
        cands.dedup();
    }
    let mut edges: Vec<(String, String, EdgeType)> = Vec::new();
    for (referrer, targets) in include_records {
        let ref_file = doc_anchor_file(referrer);
        for target in targets {
            let Some(stem) = std::path::Path::new(target)
                .file_stem()
                .and_then(|s| s.to_str())
            else {
                continue;
            };
            let Some(cands) = stem_index.get(stem) else {
                continue;
            };
            // An include points at ANOTHER document: prefer a candidate in a
            // different file than the referrer; else the first (deterministic).
            let target_anchor = cands
                .iter()
                .copied()
                .find(|a| doc_anchor_file(a) != ref_file)
                .or_else(|| cands.first().copied());
            if let Some(ta) = target_anchor
                && ta != referrer.as_str()
            {
                edges.push((referrer.clone(), ta.to_string(), EdgeType::Requires));
            }
        }
    }
    if !edges.is_empty() {
        storage.put_edges_bulk(&edges)?;
    }
    Ok(())
}
/// True when a doc anchor belongs to an Architecture Decision Record: any
/// path segment of the `aden://doc/…` anchor is `adr` (an `adr/` directory)
/// or starts with `adr-` (an `adr-NNN-…` file or `[[adr-NNN]]` fragment).
/// ADR-ness licenses the `Justifies` reclassification — only decision
/// records justify code; ordinary docs merely mention it.
fn is_adr_doc_anchor(anchor: &str) -> bool {
    let Some(rest) = anchor.strip_prefix("aden://doc/") else {
        return false;
    };
    rest.split(['/', '#'])
        .any(|seg| seg == "adr" || seg.starts_with("adr-"))
}
/// Resolve a callee string to a single target anchor, or None if unknown.
/// Order: (1) self-receiver calls (`self.foo`, `this.foo`, `$this->foo`,
/// `Self::foo`) resolve exactly to a method on the caller's own enclosing type —
/// the one OOP case with zero ambiguity; (2) the full callee; (3) the trailing
/// segment after the last `.`/`:` so receiver/qualified calls link
/// (`c.ExecuteC` → `ExecuteC`, `click.echo` → `echo`).
/// When a name is ambiguous (defined in several
/// places) we disambiguate by locality: prefer a candidate in the caller's own
/// FILE, then in its crate. Most calls are intra-file/intra-crate, so this
/// resolves the common case (e.g. a private `node_text` helper copied into every
/// extractor file) instead of dropping the edge — without guessing across
/// modules, which would forge false edges.
///
/// Trailing-segment matches also require that locality. A unique-in-the-repo
/// `finalize` must not absorb `hasher.finalize()`: the stored symbol is often
/// an unrelated method (`Index::finalize`) while the call is an external trait
/// method. Bare exact names may still unique-win across crates (real public
/// API calls); only the `recv.method` / `Type::method` fallback is strict.
fn resolve_callee<'a, I: NameLookup<'a> + ?Sized>(
    callee: &str,
    caller: &str,
    name_index: &I,
) -> Option<&'a str> {
    // A language extractor may prove a lexical same-file target. An explicit
    // anchor is authoritative and must never fall back to a different symbol.
    if callee.starts_with("aden://module/") {
        return resolve_anchor_target(callee, name_index);
    }
    if let Some(import) = callee.strip_prefix("py-import:") {
        return resolve_python_import(import, caller, name_index);
    }
    let caller_file = anchor_file(caller);
    let caller_crate = module_from_anchor(caller);
    let pick = |cands: &[&'a str]| pick_local(cands, caller_file, caller_crate);
    // Self-receiver fast path (exact, zero false-edge risk): a call through the
    // caller's own instance — `self.foo()`, `this.foo()`, `$this->foo()`,
    // `Self::foo()` — provably targets a method of the caller's OWN enclosing
    // type, which we know from the caller anchor. This is precisely the OOP /
    // method-heavy case that base-name matching cannot disambiguate (e.g. a
    // `Command.invoke` call colliding with `OptParseCommand.invoke`). We only
    // handle a direct method (no further `.`/`::`/`->` in the remainder); a
    // field hop like `self.command.run` has an unknown intermediate type.
    if let Some(method) = strip_self_receiver(callee)
        && is_plain_ident(method)
        && let Some(qualified) = enclosing_qualified(caller, method)
        && let Some(t) = name_index.get_cands(qualified.as_str())
        && let Some(r) = pick(t)
    {
        return Some(r);
    }
    let norm = strip_balanced_generics(callee);
    let norm_ref = norm.as_ref();
    if let Some(t) = name_index.get_cands(norm_ref)
        && let Some(r) = pick(t)
    {
        return Some(r);
    }
    // Cross-crate / module-qualified Rust path resolution (e.g.
    // `aden_store::SqliteStorage::open_read_only_pinned_revision` or
    // `crate::sub::Widget::new`): match progressively shorter `::`-qualified
    // suffixes while scoping candidates to the leading crate so same-name
    // decoys in unrelated crates are never linked.
    if let Some((head, mut tail)) = norm_ref.split_once("::") {
        let target_crate = match head {
            "crate" | "self" | "super" => caller_crate,
            "" => None,
            other => Some(other),
        };
        while let Some(suffix) = Some(tail).filter(|s| s.contains("::")) {
            if let Some(cands) = name_index.get_cands(suffix)
                && let Some(expected_crate) = target_crate
            {
                let matched: Vec<&'a str> = cands
                    .iter()
                    .copied()
                    .filter(|c| {
                        module_from_anchor(c).is_some_and(|m| crate_names_match(m, expected_crate))
                    })
                    .collect();
                if matched.len() == 1 {
                    return Some(matched[0]);
                }
                if let Some(r) = pick(&matched) {
                    return Some(r);
                }
            }
            match suffix.split_once("::") {
                Some((_, next)) => tail = next,
                None => break,
            }
        }
        // Explicit static/type-qualified calls (`Vec::new`, `HashSet::new`,
        // `Other::foo`) must never fall back to a different type's same-file
        // method via bare trailing name.
        return None;
    }
    let base = norm_ref.rsplit('.').next().unwrap_or(norm_ref);
    if base != norm_ref
        && !base.is_empty()
        && let Some(t) = name_index.get_cands(base)
        && let Some(r) = pick_local_same_module(t, caller_file, caller_crate)
    {
        return Some(r);
    }
    None
}

/// Resolve a Python from-import that generation qualified against the project layout.
fn resolve_python_import<'a, I: NameLookup<'a> + ?Sized>(
    import: &str,
    caller: &str,
    name_index: &I,
) -> Option<&'a str> {
    let (project, _) = anchor_file(caller)?.split_once('/')?;
    let (path, symbol) = import.split_once('#')?;
    let package = match path.strip_suffix('/') {
        Some("") => format!("{project}/__init__.py"),
        Some(dir) => format!("{project}/{dir}"),
        None => format!("{project}/{path}"),
    };
    find_python_import(&package, !path.ends_with('/'), symbol, name_index)
}

fn find_python_import<'a, I: NameLookup<'a> + ?Sized>(
    package: &str,
    allow_module_file: bool,
    symbol: &str,
    name_index: &I,
) -> Option<&'a str> {
    let module_file = allow_module_file.then(|| format!("{package}.py"));
    let mut matches = name_index
        .get_cands(symbol)?
        .iter()
        .copied()
        .filter(|candidate| {
            anchor_file(candidate)
                .is_some_and(|file| file == package || module_file.as_deref() == Some(file))
                && candidate
                    .rsplit_once('#')
                    .is_some_and(|(_, fragment)| fragment == symbol)
        });
    let target = matches.next()?;
    matches.next().is_none().then_some(target)
}

const TS_EXTENSIONS: [&str; 6] = [".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs"];

fn ts_file_stem(path: &str) -> Option<&str> {
    [".d.ts"]
        .into_iter()
        .chain(TS_EXTENSIONS)
        .find_map(|extension| path.strip_suffix(extension))
}

fn has_explicit_ts_module_prefix(callee: &str) -> bool {
    callee.starts_with("./")
        || callee.starts_with("../")
        || callee.starts_with('@')
        || callee.starts_with("~/")
}

fn is_known_ts_external(callee: &str) -> bool {
    if callee.starts_with("node:") {
        return true;
    }
    let Some((qualifier, _)) = callee.split_once(['.', '/']) else {
        return false;
    };
    matches!(
        qualifier,
        "effect"
            | "Effect"
            | "react"
            | "fs"
            | "path"
            | "os"
            | "crypto"
            | "Array"
            | "Object"
            | "Promise"
            | "Map"
            | "Set"
            | "WeakMap"
            | "WeakSet"
            | "Math"
            | "JSON"
            | "Date"
            | "Number"
            | "String"
            | "Boolean"
            | "RegExp"
            | "Error"
            | "Symbol"
            | "URL"
            | "URLSearchParams"
            | "Reflect"
            | "Intl"
            | "console"
            | "process"
            | "Buffer"
            | "window"
            | "document"
            | "globalThis"
            | "navigator"
            | "fetch"
    )
}

fn ts_module_callee<'a, 'b, I: NameLookup<'b> + ?Sized>(
    callee: &'a str,
    name_index: &I,
) -> Option<(&'a str, &'a str)> {
    if callee.contains("::") {
        return None;
    }
    // Ignore dots in directory components, and retain a source extension if
    // present: `../shared/id.ts.Id.make` names the symbol `Id.make`.
    let tail = callee.rsplit('/').next()?;
    let mut dots = tail.match_indices('.').map(|(offset, _)| offset);
    let first_dot = dots.next()?;
    let boundary = dots
        .find(|&dot| ts_file_stem(&tail[..dot]).is_some())
        .unwrap_or(first_dot);
    let (specifier, suffix) = callee.split_at(callee.len() - tail.len() + boundary);
    let symbol = &suffix[1..];
    if specifier.is_empty() || symbol.is_empty() {
        return None;
    }
    if has_explicit_ts_module_prefix(callee) {
        return Some((specifier, symbol));
    }
    let package = specifier.split('/').next()?;
    let package = ts_file_stem(package).unwrap_or(package);
    if package.starts_with(|c: char| c.is_ascii_lowercase())
        && package
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c))
        && (specifier.contains('/')
            || is_known_ts_external(callee)
            || (!matches!(package, "this" | "super")
                && !name_index.contains_name(package)
                && !name_index.contains_name(callee)))
    {
        return Some((specifier, symbol));
    }
    None
}

const MAX_TS_REEXPORT_DEPTH: usize = 8;
const MAX_TSCONFIG_EXTENDS_DEPTH: usize = 4;
const MAX_TSCONFIG_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug)]
struct TsReexport {
    exported: String,
    specifier: String,
    original: String,
}

#[derive(Clone, Debug)]
struct TsConfigPaths {
    /// Project-relative directory (forward slashes, "" for root) that `paths` targets resolve against.
    paths_base_dir: String,
    /// Explicit `compilerOptions.baseUrl` resolved as a project-relative directory, if set.
    explicit_base_url: Option<String>,
    /// Ordered `(pattern, targets)` from `compilerOptions.paths`.
    paths: Vec<(String, Vec<String>)>,
}

/// Strip JSONC comments (`//`, `/* ... */`) and trailing commas before `}` or `]`
/// while preserving string literals.
fn strip_jsonc(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut no_comments = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            no_comments.push(b);
            if b == b'\\' && i + 1 < bytes.len() {
                i += 1;
                no_comments.push(bytes[i]);
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            no_comments.push(b);
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        no_comments.push(b);
        i += 1;
    }

    // Strip trailing commas before `}` or `]` outside strings.
    let mut out = Vec::with_capacity(no_comments.len());
    let mut j = 0;
    let mut in_str = false;
    while j < no_comments.len() {
        let b = no_comments[j];
        if in_str {
            out.push(b);
            if b == b'\\' && j + 1 < no_comments.len() {
                j += 1;
                out.push(no_comments[j]);
            } else if b == b'"' {
                in_str = false;
            }
            j += 1;
            continue;
        }
        if b == b'"' {
            in_str = true;
            out.push(b);
            j += 1;
            continue;
        }
        if b == b',' {
            let mut k = j + 1;
            while k < no_comments.len() && no_comments[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < no_comments.len() && matches!(no_comments[k], b'}' | b']') {
                j += 1;
                continue;
            }
        }
        out.push(b);
        j += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn normalize_rel_dir(base: &str, rel: &str) -> Option<String> {
    let normalized = rel.replace('\\', "/");
    let mut parts: Vec<&str> = base.split('/').filter(|s| !s.is_empty()).collect();
    for segment in normalized.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

fn project_relative_dir(path: &Path, project_root: &Path) -> Option<String> {
    let rel = path.strip_prefix(project_root).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(s) => parts.push(s.to_str()?),
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

fn load_tsconfig_paths(
    config_path: &Path,
    project_root: &Path,
    depth: usize,
    seen: &mut Vec<PathBuf>,
) -> Option<TsConfigPaths> {
    let canonical_root = std::fs::canonicalize(project_root).ok()?;
    load_tsconfig_paths_checked(config_path, &canonical_root, depth, seen)
        .ok()
        .flatten()
}

fn load_tsconfig_paths_checked(
    config_path: &Path,
    canonical_root: &Path,
    depth: usize,
    seen: &mut Vec<PathBuf>,
) -> std::io::Result<Option<TsConfigPaths>> {
    if depth > MAX_TSCONFIG_EXTENDS_DEPTH {
        return Ok(None);
    }
    let canonical_cfg = match std::fs::canonicalize(config_path) {
        Ok(path) => path,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !canonical_cfg.starts_with(canonical_root) || seen.contains(&canonical_cfg) {
        return Ok(None);
    }
    let meta = match std::fs::metadata(&canonical_cfg) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if meta.len() as usize > MAX_TSCONFIG_BYTES {
        return Ok(None);
    }
    seen.push(canonical_cfg.clone());

    let raw = match std::fs::read_to_string(&canonical_cfg) {
        Ok(raw) => raw,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidData
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let cleaned = strip_jsonc(raw.trim_start_matches('\u{feff}'));
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&cleaned) else {
        return Ok(None);
    };

    let Some(cfg_dir_abs) = canonical_cfg.parent() else {
        return Ok(None);
    };
    let Some(cfg_dir_rel) = project_relative_dir(cfg_dir_abs, canonical_root) else {
        return Ok(None);
    };

    let mut parent_cfg = None;
    if let Some(extends) = parsed.get("extends").and_then(|v| v.as_str())
        && (extends.starts_with("./") || extends.starts_with("../"))
    {
        let direct = cfg_dir_abs.join(extends);
        let candidate = if direct.is_file() {
            Some(direct)
        } else {
            let with_json = cfg_dir_abs.join(format!("{extends}.json"));
            with_json.is_file().then_some(with_json)
        };
        if let Some(parent_path) = candidate {
            parent_cfg =
                load_tsconfig_paths_checked(&parent_path, canonical_root, depth + 1, seen)?;
        }
    }

    let compiler_opts = parsed.get("compilerOptions").and_then(|v| v.as_object());
    let own_base_url = compiler_opts
        .and_then(|o| o.get("baseUrl"))
        .and_then(|v| v.as_str())
        .and_then(|base| normalize_rel_dir(&cfg_dir_rel, base));

    let own_paths = compiler_opts
        .and_then(|o| o.get("paths"))
        .and_then(|v| v.as_object())
        .map(|map| {
            let mut rules: Vec<(String, Vec<String>)> = map
                .iter()
                .filter_map(|(pattern, val)| {
                    let targets: Vec<String> = val
                        .as_array()?
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_string))
                        .collect();
                    (!targets.is_empty()).then_some((pattern.clone(), targets))
                })
                .collect();
            // Sort deterministically: exact matches first, then longest prefix.
            rules.sort_by(|(a, _), (b, _)| {
                let a_wild = a.contains('*');
                let b_wild = b.contains('*');
                a_wild.cmp(&b_wild).then_with(|| {
                    let a_prefix = a.split('*').next().unwrap_or(a).len();
                    let b_prefix = b.split('*').next().unwrap_or(b).len();
                    b_prefix.cmp(&a_prefix).then_with(|| a.cmp(b))
                })
            });
            rules
        });

    let explicit_base_url = own_base_url.clone().or_else(|| {
        parent_cfg
            .as_ref()
            .and_then(|p| p.explicit_base_url.clone())
    });

    let (paths, paths_base_dir) = match own_paths {
        Some(paths) => {
            let base = own_base_url
                .or_else(|| explicit_base_url.clone())
                .unwrap_or(cfg_dir_rel);
            (paths, base)
        }
        None => match parent_cfg {
            Some(parent) => {
                let base = own_base_url.unwrap_or(parent.paths_base_dir);
                (parent.paths, base)
            }
            None => (Vec::new(), explicit_base_url.clone().unwrap_or(cfg_dir_rel)),
        },
    };

    if paths.is_empty() && explicit_base_url.is_none() {
        return Ok(None);
    }
    Ok(Some(TsConfigPaths {
        paths_base_dir,
        explicit_base_url,
        paths,
    }))
}

impl TsConfigPaths {
    fn fingerprint(&self) -> String {
        use std::fmt::Write;
        let mut buf = String::new();
        let _ = write!(
            buf,
            "b:{}:{}",
            self.paths_base_dir.len(),
            self.paths_base_dir
        );
        match &self.explicit_base_url {
            Some(base) => {
                let _ = write!(buf, "|u:1:{}:{}", base.len(), base);
            }
            None => buf.push_str("|u:0"),
        }
        let _ = write!(buf, "|p:{}", self.paths.len());
        for (pattern, targets) in &self.paths {
            let _ = write!(buf, "|k:{}:{}:{}", pattern.len(), pattern, targets.len());
            for target in targets {
                let _ = write!(buf, "|t:{}:{}", target.len(), target);
            }
        }
        aden_core::hash_source(&buf)
    }

    fn map_specifier(&self, specifier: &str) -> Vec<(String, String)> {
        let mut mapped = Vec::new();
        // Match first (most specific) rule in `paths`.
        for (pattern, targets) in &self.paths {
            if let Some((prefix, suffix)) = pattern.split_once('*') {
                // Only single-wildcard patterns are valid in tsconfig `paths`.
                if suffix.contains('*') {
                    continue;
                }
                if specifier.len() >= prefix.len() + suffix.len()
                    && specifier.starts_with(prefix)
                    && specifier.ends_with(suffix)
                {
                    let middle = &specifier[prefix.len()..specifier.len() - suffix.len()];
                    for target in targets {
                        let replaced = if let Some((tp, ts)) = target.split_once('*') {
                            format!("{tp}{middle}{ts}")
                        } else {
                            target.clone()
                        };
                        mapped.push((self.paths_base_dir.clone(), replaced));
                    }
                    return mapped;
                }
            } else if specifier == pattern {
                for target in targets {
                    mapped.push((self.paths_base_dir.clone(), target.clone()));
                }
                return mapped;
            }
        }
        if let Some(ref base_url) = self.explicit_base_url {
            mapped.push((base_url.clone(), specifier.to_string()));
        }
        mapped
    }
}

#[derive(Default)]
pub(super) struct TsConfigFingerprints {
    by_parent: HashMap<PathBuf, String>,
}

fn is_ts_js_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| ts_file_stem(name).is_some())
}

impl TsConfigFingerprints {
    /// Resolve effective tsconfig/jsconfig path-alias fingerprints per TS/JS
    /// source directory under `project_root`. Directories with no applicable
    /// `paths` / `baseUrl` config are omitted so non-TS and unconfigured repos
    /// pay zero invalidation overhead.
    pub(super) fn load<'a>(
        project_root: &Path,
        sources: impl IntoIterator<Item = &'a Path>,
    ) -> std::io::Result<Self> {
        let mut parents: Vec<&Path> = Vec::new();
        let mut seen_parents: HashSet<&Path> = HashSet::new();
        for source in sources {
            if is_ts_js_path(source)
                && let Some(parent) = source.parent()
                && seen_parents.insert(parent)
            {
                parents.push(parent);
            }
        }
        if parents.is_empty() {
            return Ok(Self::default());
        }
        let canonical_root = match std::fs::canonicalize(project_root) {
            Ok(root) => root,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        };
        let mut parsed_configs: HashMap<PathBuf, Option<String>> = HashMap::new();
        let mut by_parent: HashMap<PathBuf, String> = HashMap::new();
        for parent in parents {
            let lookup_dir = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            let canonical_parent = match std::fs::canonicalize(lookup_dir) {
                Ok(dir) => dir,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if !canonical_parent.starts_with(&canonical_root) {
                continue;
            }
            let mut cur = canonical_parent.as_path();
            loop {
                let candidate = ["tsconfig.json", "jsconfig.json"]
                    .into_iter()
                    .map(|name| cur.join(name))
                    .find(|p| p.is_file());
                if let Some(cfg_path) = candidate {
                    let fp = if let Some(cached) = parsed_configs.get(&cfg_path) {
                        cached.clone()
                    } else {
                        let mut seen = Vec::new();
                        let loaded =
                            load_tsconfig_paths_checked(&cfg_path, &canonical_root, 0, &mut seen)?
                                .map(|cfg| cfg.fingerprint());
                        parsed_configs.insert(cfg_path, loaded.clone());
                        loaded
                    };
                    if let Some(fp) = fp {
                        by_parent.insert(parent.to_path_buf(), fp);
                    }
                    break;
                }
                if cur == canonical_root {
                    break;
                }
                let Some(next) = cur.parent() else {
                    break;
                };
                cur = next;
            }
        }
        Ok(Self { by_parent })
    }

    pub(super) fn for_source(&self, source: &Path) -> Option<&str> {
        if !is_ts_js_path(source) {
            return None;
        }
        self.by_parent.get(source.parent()?).map(String::as_str)
    }
}

/// Paths in module anchors already use forward slashes and include the project.
#[derive(Default)]
struct TsFileIndex<'a> {
    by_path: HashMap<&'a str, Vec<&'a str>>,
    by_package: HashMap<&'a str, HashMap<&'a str, Vec<&'a str>>>,
    reexports: HashMap<&'a str, Vec<TsReexport>>,
    tsconfig_by_dir: HashMap<String, Option<TsConfigPaths>>,
}

impl<'a> TsFileIndex<'a> {
    fn new(anchors: &'a HashSet<String>) -> Self {
        let mut index = Self::default();
        for anchor in anchors {
            if let Some(file) = anchor_file(anchor)
                && ts_file_stem(file).is_some()
            {
                index.by_path.entry(file).or_default().push(anchor);
            }
        }
        for &file in index.by_path.keys() {
            for (offset, _) in file.match_indices('/') {
                let (prefix, suffix) = file.split_at(offset);
                let (parent, package) = prefix.rsplit_once('/').unwrap_or(("", prefix));
                let subpath = &suffix[1..];
                let source_path = subpath.strip_prefix("src/");
                let package_path =
                    (parent.rsplit('/').next() == Some("packages")).then_some(subpath);
                for path in source_path.into_iter().chain(package_path) {
                    index
                        .by_package
                        .entry(package)
                        .or_default()
                        .entry(path)
                        .or_default()
                        .push(file);
                }
            }
        }
        index
    }

    fn with_storage_and_root<S: GraphStorage>(
        anchors: &'a HashSet<String>,
        storage: &S,
        project_root: Option<&Path>,
    ) -> Result<Self, StoreError> {
        let mut index = Self::new(anchors);
        // Load static re-exports from TS/JS Module documents (anchors with empty `#` fragment).
        for anchor in anchors {
            if anchor
                .rsplit_once('#')
                .is_some_and(|(_, sym)| !sym.is_empty())
            {
                continue;
            }
            let Some(file) = anchor_file(anchor) else {
                continue;
            };
            if ts_file_stem(file).is_none() {
                continue;
            }
            if let Some(doc) = storage.get_document(anchor)?
                && let Some(raw) = doc.attributes.get(TS_REEXPORTS_ATTR)
            {
                let entries: Vec<TsReexport> = raw
                    .lines()
                    .filter_map(|line| {
                        let mut parts = line.splitn(3, '\t');
                        let exported = parts.next()?.to_string();
                        let specifier = parts.next()?.to_string();
                        let original = parts.next()?.to_string();
                        (!exported.is_empty() && !specifier.is_empty() && !original.is_empty())
                            .then_some(TsReexport {
                                exported,
                                specifier,
                                original,
                            })
                    })
                    .collect();
                if !entries.is_empty() {
                    index.reexports.insert(file, entries);
                }
            }
        }

        // Load nearest tsconfig.json / jsconfig.json per TS source directory.
        if let Some(root) = project_root {
            let mut parsed_configs: HashMap<PathBuf, Option<TsConfigPaths>> = HashMap::new();
            let mut dirs: Vec<String> = index
                .by_path
                .keys()
                .filter_map(|file| {
                    let (_, rel_file) = file.split_once('/')?;
                    let dir = rel_file.rsplit_once('/').map_or("", |(d, _)| d);
                    Some(dir.to_string())
                })
                .collect();
            dirs.sort();
            dirs.dedup();
            for dir in dirs {
                let mut cur = dir.as_str();
                let mut found = None;
                loop {
                    let abs_dir = if cur.is_empty() {
                        root.to_path_buf()
                    } else {
                        root.join(cur)
                    };
                    let candidate = ["tsconfig.json", "jsconfig.json"]
                        .into_iter()
                        .map(|name| abs_dir.join(name))
                        .find(|p| p.is_file());
                    if let Some(cfg_path) = candidate {
                        found = parsed_configs
                            .entry(cfg_path.clone())
                            .or_insert_with(|| {
                                let mut seen = Vec::new();
                                load_tsconfig_paths(&cfg_path, root, 0, &mut seen)
                            })
                            .clone();
                        break;
                    }
                    match cur.rsplit_once('/') {
                        Some((parent, _)) => cur = parent,
                        None if !cur.is_empty() => cur = "",
                        None => break,
                    }
                }
                index.tsconfig_by_dir.insert(dir, found);
            }
        }

        Ok(index)
    }

    fn resolve(
        &self,
        specifier: &str,
        symbol: &str,
        caller_file: &str,
        is_callable: &mut impl FnMut(&'a str) -> Result<bool, StoreError>,
    ) -> Result<Option<&'a str>, StoreError> {
        let mut visited = Vec::new();
        self.resolve_specifier(specifier, symbol, caller_file, is_callable, 0, &mut visited)
    }

    fn resolve_candidate_file(&self, candidate: &str) -> Option<&'a str> {
        if let Some((&file, _)) = self.by_path.get_key_value(candidate) {
            return Some(file);
        }
        inferred_ts_paths(candidate)
            .find_map(|path| self.by_path.get_key_value(path.as_str()).map(|(&k, _)| k))
    }

    fn resolve_in_file(
        &self,
        target_file: &'a str,
        symbol: &str,
        is_callable: &mut impl FnMut(&'a str) -> Result<bool, StoreError>,
        depth: usize,
        visited: &mut Vec<(&'a str, String)>,
    ) -> Result<Option<&'a str>, StoreError> {
        if let Some(anchors) = self.by_path.get(target_file)
            && let Some(direct) =
                pick_imported_symbol(anchors.iter().copied(), symbol, is_callable)?
        {
            return Ok(Some(direct));
        }

        if depth >= MAX_TS_REEXPORT_DEPTH
            || visited
                .iter()
                .any(|(file, sym)| *file == target_file && sym == symbol)
        {
            return Ok(None);
        }
        let Some(reexports) = self.reexports.get(target_file) else {
            return Ok(None);
        };
        visited.push((target_file, symbol.to_string()));

        // Pass 1: explicit named or namespace re-exports take precedence over `export *`.
        let mut named_match: Option<&'a str> = None;
        let mut saw_named_rule = false;
        for re in reexports {
            if re.exported == "*" {
                continue;
            }
            let next_symbol = if re.exported == symbol && re.original != "*" {
                Some(re.original.clone())
            } else if let Some(rest) = symbol
                .strip_prefix(re.exported.as_str())
                .and_then(|s| s.strip_prefix('.'))
            {
                if re.original == "*" {
                    Some(rest.to_string())
                } else {
                    Some(format!("{}.{rest}", re.original))
                }
            } else {
                None
            };
            let Some(next_sym) = next_symbol else {
                continue;
            };
            saw_named_rule = true;
            if let Some(hit) = self.resolve_specifier(
                &re.specifier,
                &next_sym,
                target_file,
                is_callable,
                depth + 1,
                visited,
            )? {
                if named_match.is_some_and(|prev| prev != hit) {
                    visited.pop();
                    return Ok(None);
                }
                named_match = Some(hit);
            }
        }
        if saw_named_rule {
            visited.pop();
            return Ok(named_match);
        }

        // Pass 2: wildcard `export * from '...'` — link only when unambiguous.
        let mut star_match: Option<&'a str> = None;
        for re in reexports {
            if re.exported != "*" {
                continue;
            }
            if let Some(hit) = self.resolve_specifier(
                &re.specifier,
                symbol,
                target_file,
                is_callable,
                depth + 1,
                visited,
            )? {
                if star_match.is_some_and(|prev| prev != hit) {
                    visited.pop();
                    return Ok(None);
                }
                star_match = Some(hit);
            }
        }
        visited.pop();
        Ok(star_match)
    }

    fn resolve_specifier(
        &self,
        specifier: &str,
        symbol: &str,
        caller_file: &str,
        is_callable: &mut impl FnMut(&'a str) -> Result<bool, StoreError>,
        depth: usize,
        visited: &mut Vec<(&'a str, String)>,
    ) -> Result<Option<&'a str>, StoreError> {
        if specifier.starts_with("./") || specifier.starts_with("../") {
            let Some(path) = relative_ts_path(caller_file, specifier) else {
                return Ok(None);
            };
            // Choose the module before looking for its exports. A missing
            // symbol cannot make a lower-priority file shadow the first one.
            let Some(target_file) = self.resolve_candidate_file(&path) else {
                return Ok(None);
            };
            return self.resolve_in_file(target_file, symbol, is_callable, depth, visited);
        }

        // Try nearest tsconfig.json / jsconfig.json `paths` and `baseUrl`.
        if let Some((project, rel_file)) = caller_file.split_once('/') {
            let dir = rel_file.rsplit_once('/').map_or("", |(d, _)| d);
            if let Some(Some(tsconfig)) = self.tsconfig_by_dir.get(dir) {
                for (base_dir, mapped_rel) in tsconfig.map_specifier(specifier) {
                    let Some(joined) = normalize_rel_dir(&base_dir, &mapped_rel) else {
                        continue;
                    };
                    let anchored = if joined.is_empty() {
                        project.to_string()
                    } else {
                        format!("{project}/{joined}")
                    };
                    if let Some(target_file) = self.resolve_candidate_file(&anchored) {
                        return self.resolve_in_file(
                            target_file,
                            symbol,
                            is_callable,
                            depth,
                            visited,
                        );
                    }
                }
            }
        }

        let package_path = if specifier.starts_with('@') {
            let Some((_, unscoped)) = specifier.split_once('/') else {
                return Ok(None);
            };
            unscoped
        } else {
            specifier
        };
        let (package, subpath) = package_path.split_once('/').unwrap_or((package_path, ""));
        let Some(files) = self.by_package.get(package) else {
            return Ok(None);
        };
        let paths = files.get(subpath).cloned().unwrap_or_else(|| {
            inferred_ts_paths(subpath)
                .filter_map(|path| files.get(path.as_str()))
                .flatten()
                .copied()
                .collect()
        });
        let anchors = paths
            .iter()
            .filter_map(|path| self.by_path.get(*path))
            .flatten()
            .copied();
        if let Some(direct) = pick_imported_symbol(anchors, symbol, is_callable)? {
            return Ok(Some(direct));
        }
        // Follow barrel re-exports from matched package entry files.
        let mut target: Option<&'a str> = None;
        for file in paths {
            if let Some(hit) = self.resolve_in_file(file, symbol, is_callable, depth, visited)? {
                if target.is_some_and(|prev| prev != hit) {
                    return Ok(None);
                }
                target = Some(hit);
            }
        }
        Ok(target)
    }
}

fn relative_ts_path(caller_file: &str, specifier: &str) -> Option<String> {
    let (directory, _) = caller_file.rsplit_once('/')?;
    let mut path: Vec<_> = directory.split('/').collect();
    for component in specifier.split('/') {
        match component {
            "" | "." => {}
            ".." if path.len() > 1 => {
                path.pop();
            }
            ".." => return None,
            name => path.push(name),
        }
    }
    Some(path.join("/"))
}

fn inferred_ts_paths(path: &str) -> impl Iterator<Item = String> + '_ {
    let stem = ts_file_stem(path).unwrap_or(path);
    let index = if stem.is_empty() {
        "index".to_string()
    } else {
        format!("{stem}/index")
    };
    TS_EXTENSIONS
        .into_iter()
        .chain([".d.ts"])
        .filter(move |_| !stem.is_empty())
        .map(move |extension| format!("{stem}{extension}"))
        .chain(
            [".ts", ".tsx", ".js", ".jsx"]
                .into_iter()
                .map(move |extension| format!("{index}{extension}")),
        )
}

fn pick_imported_symbol<'a>(
    anchors: impl Iterator<Item = &'a str> + Clone,
    symbol: &str,
    is_callable: &mut impl FnMut(&'a str) -> Result<bool, StoreError>,
) -> Result<Option<&'a str>, StoreError> {
    let base = symbol.rsplit('.').next().unwrap_or(symbol);
    // Full symbol first, including a named import's type. Try the last
    // segment only when no exact callable was found in the module.
    for exact in [true, false] {
        let mut target = None;
        for anchor in anchors.clone() {
            let Some((_, name)) = anchor.rsplit_once('#') else {
                continue;
            };
            let matches = if exact {
                name == symbol
            } else {
                name.rsplit('.').next() == Some(base)
            };
            if matches && is_callable(anchor)? {
                if target.is_some_and(|previous| previous != anchor) {
                    return Ok(None);
                }
                target = Some(anchor);
            }
        }
        if target.is_some() {
            return Ok(target);
        }
    }
    Ok(None)
}

/// Extract a simple Rust type-path target from a `NodeType::Type` alias
/// document (`Kind = TypeAlias`, `Aliases = <rhs>`). Strips balanced `<...>`
/// generics and rejects non-path type expressions (tuples, references, `dyn`,
/// `fn(...)`, slices) so only deterministic type-path rewrites are attempted.
fn extract_simple_type_alias_target(doc: &aden_core::Document) -> Option<String> {
    if doc.node_type != aden_core::NodeType::Type {
        return None;
    }
    let mut is_type_alias = false;
    let mut alias_rhs: Option<&str> = None;
    for block in &doc.blocks {
        let aden_core::Block::Table(table) = block else {
            continue;
        };
        for row in &table.rows {
            if row.len() < 2 {
                continue;
            }
            if row[0] == "Kind" && row[1] == "TypeAlias" {
                is_type_alias = true;
            } else if row[0] == "Aliases" {
                alias_rhs = Some(row[1].as_str());
            }
        }
    }
    if !is_type_alias {
        return None;
    }
    let rhs = alias_rhs?;
    let stripped = strip_balanced_generics(rhs.trim());
    let trimmed = stripped.trim().trim_start_matches("::");
    if trimmed.is_empty()
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
        || trimmed.split("::").any(str::is_empty)
    {
        return None;
    }
    Some(trimmed.to_string())
}

/// Resolve a `::`-qualified static/associated call whose receiver is a Rust
/// `type Alias = Target;` (e.g. `Storage::open_read_only_pinned_revision` or
/// `aden_store::Storage::open_read_only_pinned_revision` where
/// `pub type Storage = SqliteStorage;`).
///
/// Follows up to `MAX_TYPE_ALIAS_HOPS` chained aliases, resolving each RHS in
/// the defining alias's own crate/file context so cross-crate decoys cannot
/// hijack resolution. Returns `Ok(None)` immediately (zero store reads) when
/// the receiver type is not an indexed symbol.
fn resolve_type_alias_callee<'a, I: NameLookup<'a> + ?Sized>(
    callee: &str,
    caller: &str,
    name_index: &I,
    lookup_alias: &mut impl FnMut(&'a str) -> Result<Option<String>, StoreError>,
) -> Result<Option<&'a str>, StoreError> {
    const MAX_TYPE_ALIAS_HOPS: usize = 3;
    if callee.starts_with("aden://module/") || !callee.contains("::") {
        return Ok(None);
    }
    let norm = strip_balanced_generics(callee);
    let Some((initial_type_path, method)) = norm.rsplit_once("::") else {
        return Ok(None);
    };
    if initial_type_path.is_empty() || !is_plain_ident(method) {
        return Ok(None);
    }

    let mut current_type_path = initial_type_path.to_string();
    let mut current_caller = caller;
    let mut visited: Vec<&'a str> = Vec::with_capacity(MAX_TYPE_ALIAS_HOPS);

    for _ in 0..MAX_TYPE_ALIAS_HOPS {
        let caller_file = anchor_file(current_caller);
        let caller_crate = module_from_anchor(current_caller);
        let alias_anchor = if let Some((head, _)) = current_type_path.split_once("::") {
            let type_name = current_type_path
                .rsplit("::")
                .next()
                .unwrap_or(current_type_path.as_str());
            let expected_crate = match head {
                "crate" | "self" | "super" => caller_crate,
                "" => None,
                other => Some(other),
            };
            let Some(cands) = name_index.get_cands(type_name) else {
                return Ok(None);
            };
            let Some(expected_crate) = expected_crate else {
                return Ok(None);
            };
            let matched: Vec<&'a str> = cands
                .iter()
                .copied()
                .filter(|c| {
                    module_from_anchor(c).is_some_and(|m| crate_names_match(m, expected_crate))
                })
                .collect();
            if matched.len() == 1 {
                Some(matched[0])
            } else {
                pick_local(&matched, caller_file, caller_crate)
            }
        } else {
            name_index
                .get_cands(current_type_path.as_str())
                .and_then(|cands| pick_local(cands, caller_file, caller_crate))
        };

        let Some(alias_anchor) = alias_anchor else {
            return Ok(None);
        };
        if visited.contains(&alias_anchor) {
            return Ok(None);
        }
        visited.push(alias_anchor);

        let Some(target_type) = lookup_alias(alias_anchor)? else {
            return Ok(None);
        };
        let rewritten = format!("{target_type}::{method}");
        if let Some(hit) = resolve_callee(&rewritten, alias_anchor, name_index) {
            return Ok(Some(hit));
        }
        current_type_path = target_type;
        current_caller = alias_anchor;
    }

    Ok(None)
}

fn resolve_callee_with_files<'a, I: NameLookup<'a> + ?Sized>(
    callee: &str,
    caller: &str,
    name_index: &I,
    files: &TsFileIndex<'a>,
    is_callable: &mut impl FnMut(&'a str) -> Result<bool, StoreError>,
) -> Result<Option<&'a str>, StoreError> {
    if let Some(file) = anchor_file(caller).filter(|file| ts_file_stem(file).is_some())
        && !callee.starts_with("aden://module/")
    {
        if let Some((specifier, symbol)) = ts_module_callee(callee, name_index) {
            return files.resolve(specifier, symbol, file, is_callable);
        }
        if has_explicit_ts_module_prefix(callee) || is_known_ts_external(callee) {
            return Ok(resolve_exact(callee, caller, name_index));
        }
    }
    Ok(resolve_callee(callee, caller, name_index))
}

#[derive(Default)]
struct CLinkEvidence {
    role: Option<CFunctionRole>,
    start_byte: Option<usize>,
    file: String,
    headers: Vec<String>,
}

/// Retain only the C linkage facts from a candidate document.
fn load_c_link_evidence<'a>(
    storage: &impl GraphStorage,
    cache: &mut HashMap<&'a str, CLinkEvidence>,
    anchor: &'a str,
) -> Result<(), StoreError> {
    if let std::collections::hash_map::Entry::Vacant(entry) = cache.entry(anchor) {
        let evidence =
            storage
                .get_document(anchor)?
                .map_or_else(CLinkEvidence::default, |mut doc| {
                    let file = doc.attributes.remove("source_file").unwrap_or_default();
                    let headers = doc
                        .attributes
                        .get(C_LOCAL_HEADERS_ATTR)
                        .into_iter()
                        .flat_map(|paths| paths.lines())
                        .filter_map(|header| c_header_path(&file, header))
                        .collect();
                    CLinkEvidence {
                        role: (doc.node_type == aden_core::NodeType::Function).then(|| {
                            CFunctionRole::from_attribute(
                                doc.attributes
                                    .get(C_FUNCTION_ROLE_ATTR)
                                    .map_or("", String::as_str),
                            )
                        }),
                        start_byte: doc.source_span.map(|span| span.start_byte),
                        file,
                        headers,
                    }
                });
        entry.insert(evidence);
    }
    Ok(())
}

/// Interpret a direct quoted include relative to the indexed source file.
fn c_header_path(file: &str, include: &str) -> Option<String> {
    let mut parts: Vec<_> = file
        .rsplit_once('/')
        .map(|(parent, _)| parent.split('/').collect())
        .unwrap_or_default();
    for part in include.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            _ => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

fn c_source_file(anchor: &str) -> Option<&str> {
    let file = anchor_file(anchor)?;
    is_c_path(file).then_some(file)
}

pub(super) fn is_c_path(file: &str) -> bool {
    file.ends_with(".c") || file.ends_with(".h")
}

/// Prefer a caller-local symbol. Promote an external declaration only when the
/// indexed project has one ordinary matching definition and no conflicting evidence.
fn resolve_c_call<'a>(
    storage: &impl GraphStorage,
    cache: &mut HashMap<&'a str, CLinkEvidence>,
    caller: &'a str,
    candidates: &[&'a str],
    fallback: Option<&'a str>,
) -> Result<Option<&'a str>, StoreError> {
    let Some(caller_file) = c_source_file(caller) else {
        return Ok(fallback);
    };
    if let [candidate] = candidates {
        if c_source_file(candidate).is_some_and(|file| file != caller_file && file.ends_with(".c"))
        {
            load_c_link_evidence(storage, cache, candidate)?;
            if matches!(
                cache[candidate].role,
                Some(CFunctionRole::Internal | CFunctionRole::PossiblyInternal)
            ) {
                return Ok(None);
            }
        }
        return Ok(fallback);
    }
    let c_files: Vec<_> = candidates
        .iter()
        .copied()
        .filter_map(|anchor| c_source_file(anchor).map(|file| (anchor, file)))
        .collect();
    if c_files.is_empty() {
        return Ok(fallback);
    }
    load_c_link_evidence(storage, cache, caller)?;
    for (anchor, _) in &c_files {
        load_c_link_evidence(storage, cache, anchor)?;
    }
    let caller_evidence = &cache[caller];
    let functions: Vec<_> = c_files
        .into_iter()
        .filter_map(|(anchor, file)| cache[anchor].role.map(|role| (anchor, file, role)))
        .collect();
    let local = functions.iter().find(|(_, file, _)| *file == caller_file);
    let local_anchor = local.map(|(anchor, _, _)| *anchor);
    if local.is_some_and(|(_, _, role)| *role != CFunctionRole::Declaration) {
        return Ok(local_anchor);
    }
    let mut visible_headers = functions.iter().filter(|(anchor, file, _)| {
        file.ends_with(".h") && caller_evidence.headers.contains(&cache[*anchor].file)
    });
    let visible_header = visible_headers.next();
    if visible_headers.next().is_some() {
        return Ok(local_anchor);
    }
    let visible_declaration = match visible_header {
        Some(&(header, _, CFunctionRole::Declaration)) => Some(header),
        Some(&(header, _, CFunctionRole::Internal)) => return Ok(local_anchor.or(Some(header))),
        Some(_) => return Ok(local_anchor),
        None => None,
    };
    let known_declaration = local_anchor.or(visible_declaration);
    if functions.iter().any(|(_, _, role)| {
        matches!(
            role,
            CFunctionRole::Uncertain | CFunctionRole::PossiblyInternal
        )
    }) {
        return Ok(known_declaration);
    }
    let mut bodies = functions.iter().filter(|(anchor, _, role)| {
        *role == CFunctionRole::Definition
            && !functions.iter().any(|(header, file, header_role)| {
                *header_role == CFunctionRole::Internal
                    && file.ends_with(".h")
                    && cache[*anchor].headers.contains(&cache[*header].file)
            })
    });
    let Some(&(body, _, _)) = bodies.next() else {
        return Ok(known_declaration);
    };
    if bodies.next().is_some() {
        return Ok(known_declaration);
    }
    let declared_here = local_anchor.is_some_and(|anchor| {
        cache[anchor]
            .start_byte
            .zip(caller_evidence.start_byte)
            .is_some_and(|(declaration, caller)| declaration < caller)
    });
    if declared_here || visible_declaration.is_some() {
        Ok(Some(body))
    } else {
        Ok(known_declaration)
    }
}

/// Disambiguate candidate anchors by locality: a unique candidate wins
/// outright; among several, prefer the caller's own file, then its crate;
/// otherwise give up (no edge beats a wrong edge). Extracted from
/// `resolve_callee` so the Wave-1 `Implements`/`Mutates` resolution shares
/// exactly the same tiebreak.
fn pick_local<'a>(
    cands: &[&'a str],
    caller_file: Option<&str>,
    caller_crate: Option<&str>,
) -> Option<&'a str> {
    match cands {
        [] => None,
        [one] => {
            if (caller_file.is_some() && anchor_file(one) == caller_file)
                || (caller_crate.is_some() && module_from_anchor(one) == caller_crate)
            {
                return Some(*one);
            }
            // Unique in the repo but not local. A free function is a plausible
            // public API call (`resolve_root` from another crate). A method
            // (`Index::finalize`) is almost always a bare `x.finalize()` whose
            // type the parser does not know — the rust extractor says those
            // "get dropped at link time" when the name is ambiguous; a unique
            // in-repo method must not resurrect them.
            if is_method_symbol(one) {
                None
            } else {
                Some(*one)
            }
        }
        many => pick_local_same_module(many, caller_file, caller_crate),
    }
}

fn is_method_symbol(anchor: &str) -> bool {
    anchor
        .rsplit('#')
        .next()
        .is_some_and(|frag| frag.contains("::") || frag.contains('.'))
}

/// Trailing-segment picker: keep [`pick_local`]'s file-then-crate tiebreak,
/// but never unique-win a candidate in another crate. `hasher.finalize()`
/// in `aden-paths` must not become a `Calls` edge to `Index::finalize`.
fn pick_local_same_module<'a>(
    cands: &[&'a str],
    caller_file: Option<&str>,
    caller_crate: Option<&str>,
) -> Option<&'a str> {
    fn unique<T>(mut matches: impl Iterator<Item = T>) -> Option<T> {
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }

    if let Some(file) = caller_file
        && let Some(target) = unique(
            cands
                .iter()
                .copied()
                .filter(|a| anchor_file(a) == Some(file)),
        )
    {
        return Some(target);
    }
    let module = caller_crate?;
    unique(
        cands
            .iter()
            .copied()
            .filter(|a| module_from_anchor(a) == Some(module)),
    )
}

/// Minimum name length for the Wave-2 prose-mention / listing-reference
/// channels (mirrors the parsers' extraction floor — short generic names like
/// `new`/`get`/`run` would flood the graph with wrong edges).
const UNAMBIGUOUS_NAME_FLOOR: usize = 4;

/// Strictest resolver in the linker, for the Wave-2 `Mentions`/`Demonstrates`
/// channels: a name links only when it resolves to exactly ONE code symbol.
/// No locality tiebreak — prose and listings have no meaningful "caller
/// locality", so a collision is genuine ambiguity and stays unlinked (the
/// false-positive guard validated in the prose-mention-autolink research).
/// Candidates are filtered to code-backed module anchors first, so a doc
/// heading that happens to share the name cannot create ambiguity.
fn resolve_unambiguous_code<'a, I: NameLookup<'a> + ?Sized>(
    name: &str,
    name_index: &I,
) -> Option<&'a str> {
    let lookup = |key: &str| -> Option<&'a str> {
        if key.len() < UNAMBIGUOUS_NAME_FLOOR {
            return None;
        }
        let mut code_cands = name_index
            .get_cands(key)?
            .iter()
            .copied()
            .filter(|a| is_code_module_anchor(a));
        let first = code_cands.next()?;
        // Qualified names index under both the full key and the trailing
        // segment, so the same anchor can appear twice — only a DIFFERENT
        // second anchor is real ambiguity.
        code_cands.all(|a| a == first).then_some(first)
    };
    // Exact name first (`Type::method` is an index key), then the trailing
    // member segment for qualified forms.
    lookup(name).or_else(|| {
        let segment = name.rsplit(['.', ':']).next()?;
        (segment != name).then(|| lookup(segment)).flatten()
    })
}

/// True for module anchors backed by CODE (not prose): doc files also emit
/// `aden://module/...` anchors (e.g. `…/guide.adoc#document`), which must not
/// be Mentions/Demonstrates targets.
fn is_code_module_anchor(anchor: &str) -> bool {
    let Some(rest) = anchor.strip_prefix("aden://module/") else {
        return false;
    };
    let path = rest.split('#').next().unwrap_or(rest);
    let lower = path.to_lowercase();
    !(lower.ends_with(".md")
        || lower.ends_with(".adoc")
        || lower.ends_with(".rst")
        || lower.ends_with(".txt")
        || lower.ends_with(".aden"))
}

/// Exact-name resolution with the locality tiebreak — deliberately NO
/// trailing-segment fallback (unlike `resolve_callee`): for `Implements`/
/// `Mutates` targets a bare-method fallback could forge an edge to an
/// unrelated same-named symbol, which is worse than no edge.
fn resolve_exact<'a, I: NameLookup<'a> + ?Sized>(
    name: &str,
    caller: &str,
    name_index: &I,
) -> Option<&'a str> {
    if name.starts_with("aden://module/") {
        return resolve_anchor_target(name, name_index);
    }
    let cands = name_index.get_cands(name)?;
    pick_local(cands, anchor_file(caller), module_from_anchor(caller))
}

fn resolve_anchor_target<'a, I: NameLookup<'a> + ?Sized>(
    target: &str,
    name_index: &I,
) -> Option<&'a str> {
    let (_, fragment) = target.rsplit_once('#')?;
    name_index
        .get_cands(fragment)?
        .iter()
        .copied()
        .find(|candidate| *candidate == target)
}

/// Resolve an `edge::implements[...]` target, emitted by the parser as
/// `Trait::method` (possibly path-scoped: `path::Trait::method`). Preference
/// order — method-level edges are strictly better for blast radius, but only
/// when the trait method is actually a stored symbol:
/// 1. the full qualified name (`Trait::method`) — today trait-body method
///    declarations are not extracted as symbols, so this is forward-compat;
/// 2. the trait itself (the qualified name minus its `::method` segment);
/// 3. the trait's bare name (last path segment) for scoped references.
///
/// Every step is an EXACT lookup via [`resolve_exact`]; an external trait
/// (`fmt::Display`) simply resolves nowhere and produces no edge.
fn resolve_implements<'a, I: NameLookup<'a> + ?Sized>(
    target: &str,
    caller: &str,
    name_index: &I,
) -> Option<&'a str> {
    if target.starts_with("aden://module/") {
        return resolve_anchor_target(target, name_index);
    }
    if let Some(hit) = resolve_exact(target, caller, name_index) {
        return Some(hit);
    }
    let trait_part = &target[..target.rfind("::")?];
    if trait_part.is_empty() {
        return None;
    }
    if let Some(hit) = resolve_exact(trait_part, caller, name_index) {
        return Some(hit);
    }
    let bare = trait_part.rsplit("::").next().unwrap_or(trait_part);
    if bare != trait_part && !bare.is_empty() {
        return resolve_exact(bare, caller, name_index);
    }
    None
}

/// The file portion of a module anchor: `aden://module/<file>#<sym>` → `<file>`
/// (e.g. `aden-parse/rust.rs`). Used to scope ambiguous-callee resolution to the
/// caller's own file. Returns `None` for non-module anchors (docs, etc.).
fn anchor_file(anchor: &str) -> Option<&str> {
    anchor.strip_prefix("aden://module/")?.split('#').next()
}

/// The file portion of a DOC anchor, for both stored shapes:
/// `aden://doc/<proj>/<file>#<frag>` (inline `[[frag]]` declarations) and
/// `aden://doc/<proj>/<file>/<frag>` (heading `h<level><slug>` / sectanchors
/// `_slug` forms) → `<proj>/<file>`. Returns `None` for non-doc anchors.
/// Shared with ask-routing (`query.rs`), which groups in-band prose candidates
/// by file and promotes thin section anchors to their file's canonical anchor.
pub(crate) fn doc_anchor_file(anchor: &str) -> Option<&str> {
    let rest = anchor.strip_prefix("aden://doc/")?;
    if let Some(h) = rest.find('#') {
        return Some(&rest[..h]);
    }
    rest.rfind('/').map(|s| &rest[..s])
}

/// True for heading/sectanchors section nodes (`…/h2slug`, `…/_slug`).
fn is_doc_heading_section(anchor: &str) -> bool {
    let Some(rest) = anchor.strip_prefix("aden://doc/") else {
        return false;
    };
    if rest.contains('#') {
        return false;
    }
    let Some(fragment) = rest.rsplit('/').next() else {
        return false;
    };
    if fragment.starts_with('_') && fragment.len() > 1 {
        return true;
    }
    let Some(level_digits) = fragment.strip_prefix('h') else {
        return false;
    };
    let (digits, slug) = level_digits.split_at(
        level_digits
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .count(),
    );
    !digits.is_empty() && !slug.is_empty()
}

/// Numeric heading level from `h<level><slug>` fragments; `None` for `_slug` forms.
fn doc_heading_level(anchor: &str) -> Option<u8> {
    let fragment = anchor.rsplit('/').next()?;
    let numbered = fragment.strip_prefix('h')?;
    let level_str: String = numbered
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    level_str.parse().ok()
}

/// Pick the file-level representative for heading containment edges.
fn doc_file_representative<'a>(cands: &[&'a str], file_key: &str) -> Option<&'a str> {
    let in_file: Vec<&str> = cands
        .iter()
        .copied()
        .filter(|a| doc_anchor_file(a) == Some(file_key))
        .collect();
    if in_file.is_empty() {
        return None;
    }
    // Inline `[[frag]]` declarations are the canonical file hub when present.
    if let Some(decl) = in_file.iter().copied().find(|a| a.contains('#')) {
        return Some(decl);
    }
    // Otherwise the shallowest heading section (usually h1) anchors the file.
    in_file
        .iter()
        .copied()
        .min_by_key(|a| doc_heading_level(a).unwrap_or(u8::MAX))
}

/// Resolve a prose cross-reference fragment (`ref:<frag>`, prefix already
/// stripped) to a doc anchor — format-neutrally, by EXACT match against the
/// fragment indexes built from doc anchors. Never consults the code-symbol
/// index: `resolve_callee`'s bare-name fallbacks could attach a doc ref to a
/// same-named code symbol, forging a doc→code edge out of prose.
///
/// Two tiers, never mixed (ADR: `<<anchor>>` is a GLOBAL reference to the
/// file that DECLARES `[[anchor]]`):
/// 1. exact anchor ids (`frags`) — inline `[[frag]]` declarations plus the
///    literal heading/sectanchors fragments (`h2slug`, `_slug`);
/// 2. derived bare heading slugs (`slugs`) — consulted only when no exact id
///    exists, so markdown `[text](#my-heading)` still resolves but a derived
///    slug can never shadow an explicit declaration.
///
/// Anchors are globally unique by contract, so a fragment declared in TWO
/// docs is the author's lint problem, not a crash: prefer a declaration in
/// the referrer's own file, else pick deterministically (candidate lists are
/// sorted; the first wins — same spirit as `pick_local`, but a collision
/// still yields an edge rather than dropping the reference).
fn resolve_doc_ref<'a>(
    frag: &str,
    referrer: &str,
    frags: &HashMap<&str, Vec<&'a str>>,
    slugs: &HashMap<&str, Vec<&'a str>>,
) -> Option<&'a str> {
    let cands = frags.get(frag).or_else(|| slugs.get(frag))?;
    match cands.as_slice() {
        [] => None,
        [one] => Some(one),
        many => {
            if let Some(rf) = doc_anchor_file(referrer)
                && let Some(same) = many.iter().find(|a| doc_anchor_file(a) == Some(rf))
            {
                return Some(same);
            }
            Some(many[0])
        }
    }
}

fn resolve_doc_file_ref<'a>(
    target: &str,
    referrer: &str,
    files: &HashMap<&str, Vec<&'a str>>,
) -> Option<&'a str> {
    let stem = std::path::Path::new(target)
        .file_stem()
        .and_then(|s| s.to_str())?;
    let cands = files.get(stem)?;
    let ref_file = doc_anchor_file(referrer);
    cands
        .iter()
        .copied()
        .find(|a| doc_anchor_file(a) != ref_file)
        .or_else(|| cands.first().copied())
}

/// If `callee` is a call through the current instance (`self.x`, `this.x`,
/// `$this->x`, `Self::x`), return the part after the receiver. Returns `None`
/// for everything else, so non-self calls fall through to ordinary resolution.
fn strip_self_receiver(callee: &str) -> Option<&str> {
    const PREFIXES: &[&str] = &["self.", "this.", "self::", "Self::", "$this->", "this->"];
    PREFIXES.iter().find_map(|p| callee.strip_prefix(p))
}

/// True if `s` is a single bare identifier — no member/path separators. Guards
/// the self-receiver path to direct method calls (`self.run`), excluding field
/// hops (`self.inner.run`) whose intermediate type we cannot know.
fn is_plain_ident(s: &str) -> bool {
    !s.is_empty() && !s.contains('.') && !s.contains(':') && !s.contains("->")
}

/// Given a caller anchor and a method name, build the fully-qualified symbol name
/// of that method ON THE CALLER'S OWN ENCLOSING TYPE, preserving the language's
/// member separator so it matches how the type's methods are stored:
/// `…#Command.main` + `invoke` → `Command.invoke` (Python `.`),
/// `…#SqliteStorage::open` + `flush` → `SqliteStorage::flush` (Rust `::`).
/// Returns `None` when the caller symbol is not itself a method (a free function
/// has no enclosing type, so `self` could not appear anyway).
fn enclosing_qualified(caller: &str, method: &str) -> Option<String> {
    let sym = caller.rsplit('#').next()?;
    let dot = sym.rfind('.');
    let colon = sym.rfind("::");
    let (idx, sep) = match (dot, colon) {
        (Some(d), Some(c)) if d > c => (d, "."),
        (Some(_), Some(c)) => (c, "::"),
        (Some(d), None) => (d, "."),
        (None, Some(c)) => (c, "::"),
        (None, None) => return None,
    };
    let ty = &sym[..idx];
    if ty.is_empty() {
        return None;
    }
    Some(format!("{ty}{sep}{method}"))
}

/// Tally of how the call-site callee references fared during resolution. Counts
/// are per callee reference, not per built edge — self-calls and several callee
/// strings collapsing onto one target are each counted once here, yet build zero
/// or deduped edges. Pure diagnostics: it never changes which edges are built, it
/// just explains where the call graph thins out (a dropped call site is either an
/// `Unresolved` name that matches no stored symbol, or an `Ambiguous` one that
/// matches several and couldn't be disambiguated by locality).
#[derive(Default)]
pub(crate) struct CalleeStats {
    pub(crate) resolved: usize,
    pub(crate) unresolved: usize,
    pub(crate) ambiguous: usize,
}

/// Why a callee did not produce a `Calls` edge — used to attribute drops to the
/// messiness they signal (no such symbol vs. a name shared across modules).
enum DropReason {
    Unresolved,
    Ambiguous,
}

/// Classify a callee that did not link. Import and builtin spellings should
/// never count an unrelated project symbol with the same trailing name.
fn classify_drop<'a, I: NameLookup<'a> + ?Sized>(
    callee: &str,
    caller_file: Option<&str>,
    name_index: &I,
) -> DropReason {
    let from_ts = caller_file.is_some_and(|file| ts_file_stem(file).is_some());
    if has_explicit_ts_module_prefix(callee) || (from_ts && is_known_ts_external(callee)) {
        return DropReason::Unresolved;
    }
    let count = |name: &str| name_index.get_cands(name).map(|c| c.len()).unwrap_or(0);
    if count(callee) > 0 {
        // The full (qualified) name itself is defined somewhere — a genuine
        // internal name collision the locality heuristic couldn't break.
        return DropReason::Ambiguous;
    }
    // Static path call `Qualifier::base` (Rust/C++/PHP `::`): the qualifier names
    // a *type*. If that type is not a project symbol, the call targets an external
    // type whose method name merely collides with a project name (e.g. `Vec::new`
    // colliding with the 24 internal `new`s) — external, not internal ambiguity.
    if let Some(pos) = callee.rfind("::") {
        let base = &callee[pos + 2..];
        // The immediate type segment directly before the called method.
        let qualifier = callee[..pos].rsplit(['.', ':']).next().unwrap_or("");
        if base.is_empty() || count(base) == 0 {
            return DropReason::Unresolved;
        }
        return if !qualifier.is_empty() && count(qualifier) == 0 {
            DropReason::Unresolved
        } else {
            DropReason::Ambiguous
        };
    }
    if from_ts
        && let Some((qualifier, _)) = callee.split_once('.')
        && qualifier.starts_with(|c: char| c.is_ascii_lowercase())
        && (qualifier.contains('/') || count(qualifier) == 0)
    {
        return DropReason::Unresolved;
    }
    // Receiver call `recv.base`: the qualifier is a *value* whose type we can't
    // know statically, so we cannot declare it external — fall back to the base
    // name. A receiver call to a name no project symbol carries is still external.
    let base = callee.rsplit('.').next().unwrap_or(callee);
    if base == callee || base.is_empty() || count(base) == 0 {
        DropReason::Unresolved
    } else {
        DropReason::Ambiguous
    }
}
fn build_symbol_name_index(anchors: &HashSet<String>) -> HashMap<Cow<'_, str>, Vec<&str>> {
    let mut name_index: HashMap<Cow<'_, str>, Vec<&str>> = HashMap::new();
    for anchor in anchors {
        if let Some(hash) = anchor.rfind('#') {
            let name = &anchor[hash + 1..];
            if name.starts_with("macro-api::") || name.is_empty() {
                continue;
            }
            name_index
                .entry(Cow::Borrowed(name))
                .or_default()
                .push(anchor.as_str());
            if name.contains('<') {
                let stripped = strip_balanced_generics(name);
                if stripped.as_ref() != name && !stripped.is_empty() {
                    name_index
                        .entry(Cow::Owned(stripped.into_owned()))
                        .or_default()
                        .push(anchor.as_str());
                }
            }
            if let Some(method) = name.rsplit(['.', ':']).next()
                && method != name
                && !method.is_empty()
            {
                name_index
                    .entry(Cow::Borrowed(method))
                    .or_default()
                    .push(anchor.as_str());
            }
        } else if anchor.starts_with("aden://doc/")
            && let Some(fragment) = anchor.rsplit('/').next()
            && !fragment.is_empty()
        {
            name_index
                .entry(Cow::Borrowed(fragment))
                .or_default()
                .push(anchor.as_str());
        }
    }
    name_index
}

/// Connect the stored symbols into a traversable graph by persisting edges,
/// with bounded memory so it scales to large repositories.
///
/// Critically this never calls `get_all_documents()` — loading every full
/// document into RAM is what made linking the Linux kernel (a 17 GB store)
/// OOM. Instead it:
/// 1. reads only the anchor *keys* (`get_all_anchors`) to build the name index
///    and the module containment edges, and
/// 2. takes call-site data as compact `(anchor, callees)` records collected
///    during the parse phase.
///
/// All edges are then written with a single `put_edges_bulk_iter` pass (O(E), not the
/// O(N^2) that per-edge writes incur on high-degree module nodes).
///
/// Edges built:
/// - Containment: `mod-<crate>` --Documents--> symbol, symbol --PartOf-->
///   `mod-<crate>`, `mod-project` --Documents--> each module. Module nodes are
///   synthesized here (they otherwise live only in ignored `.adoc` files).
/// - Calls: each resolved callee becomes a `Calls` edge. When the CALLER is a
///   test symbol (`test_anchors`), the same resolved call is ALSO emitted as a
///   `Tests` edge — reclassification, not new analysis (graph-type roadmap
///   Wave 1). The `Calls` edge is kept so call-graph consumers see no change.
/// - Implements: `edge::implements[Trait::method]` records become implementor
///   --Implements--> trait(-method) edges, so the Incoming blast-radius
///   traversal from a changed trait reaches its implementors.
/// - Mutates: `edge::mutates[Type]` records (`&mut self` receivers) become
///   method --Mutates--> parent-type edges.
/// - Member-of: `edge::member_of[Type]` records (impl methods) become
///   type --Contains--> method edges (reversed from the emit direction).
/// - Mentions (Wave 2): backtick prose mentions (`doc_mentions` records)
///   become doc --Mentions--> symbol edges, only when the name resolves to
///   exactly ONE code symbol.
#[cfg(test)]
pub(crate) fn link_store_edges<S: GraphStorage>(
    storage: &S,
    records: EdgeRecords<'_>,
) -> Result<CalleeStats, Box<dyn std::error::Error>> {
    link_store_edges_with_root(storage, records, None)
}

pub(crate) fn link_store_edges_with_root<S: GraphStorage>(
    storage: &S,
    records: EdgeRecords<'_>,
    project_root: Option<&Path>,
) -> Result<CalleeStats, Box<dyn std::error::Error>> {
    // Destructure back into the original per-kind bindings so the linking body
    // below is unchanged; only the call surface collapsed to one struct.
    let EdgeRecords {
        calls: link_records,
        uses: use_records,
        refs: ref_records,
        implements: impl_records,
        mutates: mutates_records,
        member_of: member_of_records,
        mentions: mention_records,
        supersedes: supersede_records,
        demonstrates: demo_records,
        terms: term_records,
        cochange: cochange_pairs,
        test_anchors,
    } = records;
    use aden_core::{Block, Document, EdgeType, NodeType};
    // Anchor keys only — cheap relative to full documents.
    let anchors = storage.get_all_anchors()?;

    // Skip the full anchor scan on warm generations with no name-resolving
    // records. Empty HashMap construction does not allocate.
    let needs_name_index = !link_records.is_empty()
        || !use_records.is_empty()
        || !impl_records.is_empty()
        || !mutates_records.is_empty()
        || !member_of_records.is_empty()
        || !mention_records.is_empty()
        || !demo_records.is_empty();
    let name_index = if needs_name_index {
        build_symbol_name_index(&anchors)
    } else {
        HashMap::new()
    };
    let ts_files = if link_records
        .iter()
        .any(|(caller, _)| anchor_file(caller).and_then(ts_file_stem).is_some())
    {
        TsFileIndex::with_storage_and_root(&anchors, storage, project_root)?
    } else {
        TsFileIndex::default()
    };

    // Prose cross-reference indexes: doc anchor FRAGMENT -> declaring doc
    // anchors. Strictly doc-side (never code symbols) so `ref:` records cannot
    // leak into the code-symbol fuzzy path. Two tiers (see `resolve_doc_ref`):
    // - `doc_frag_index` (exact anchor ids): the part after `#` for inline
    //   `[[frag]]` declarations (`aden://doc/<proj>/<file>#<frag>`) and the
    //   part after the last `/` for heading/sectanchors forms
    //   (`…/<file>/h2slug`, `…/<file>/_slug`);
    // - `doc_slug_index` (derived): a heading fragment `h<level><slug>` is
    //   additionally indexed by its bare slug so markdown `[text](#my-heading)`
    //   and AsciiDoc `<<my-heading>>` heading refs resolve — but only as a
    //   FALLBACK, so a derived slug never shadows an explicit `[[anchor]]`
    //   declaration (the ADR's global-anchor contract).
    // Candidate lists are sorted for deterministic collision picks.
    let mut doc_frag_index: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut doc_slug_index: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut doc_file_index: HashMap<&str, Vec<&str>> = HashMap::new();
    let needs_doc_refs = !ref_records.is_empty() || !supersede_records.is_empty();
    // Intern each synthesized hub once. Finish inserting before edges borrow
    // the hub strings so no edge needs its own copy of either endpoint.
    let mut modules = HashMap::new();
    for anchor in &anchors {
        if let Some(module) = module_from_anchor(anchor) {
            modules
                .entry(module)
                .or_insert_with(|| format!("mod-{module}"));
        }
        let Some(rest) = anchor.strip_prefix("aden://doc/") else {
            continue;
        };
        if let Some(file_key) = doc_anchor_file(anchor)
            && let Some(stem) = std::path::Path::new(file_key)
                .file_stem()
                .and_then(|s| s.to_str())
        {
            doc_file_index
                .entry(stem)
                .or_default()
                .push(anchor.as_str());
        }
        if !needs_doc_refs {
            continue;
        }
        let fragment = match rest.find('#') {
            Some(h) => &rest[h + 1..],
            None => match rest.rfind('/') {
                Some(s) => &rest[s + 1..],
                None => continue,
            },
        };
        // Skip the symbol-linked doc form whose "fragment" embeds a full code
        // anchor (`aden://doc/<file>#aden://module/...`): not a prose target.
        if fragment.is_empty() || fragment.contains("://") {
            continue;
        }
        doc_frag_index
            .entry(fragment)
            .or_default()
            .push(anchor.as_str());
        if !rest.contains('#')
            && let Some(numbered) = fragment.strip_prefix('h')
        {
            let slug = numbered.trim_start_matches(|c: char| c.is_ascii_digit());
            if slug.len() < numbered.len() && !slug.is_empty() {
                doc_slug_index
                    .entry(slug)
                    .or_default()
                    .push(anchor.as_str());
            }
        }
    }
    if needs_doc_refs {
        for cands in doc_frag_index
            .values_mut()
            .chain(doc_slug_index.values_mut())
        {
            cands.sort_unstable();
            cands.dedup();
        }
    }
    for cands in doc_file_index.values_mut() {
        cands.sort_unstable();
        cands.dedup();
    }

    let mut edges: Vec<(&str, &str, EdgeType)> = Vec::new();

    // Containment for every anchor.
    for anchor in &anchors {
        if let Some(module) = module_from_anchor(anchor) {
            let module_anchor = modules[module].as_str();
            edges.push((module_anchor, anchor, EdgeType::Contains));
            edges.push((anchor, module_anchor, EdgeType::PartOf));
        }
    }

    // Call edges from the compact per-symbol records. Tally each callee so the
    // gen summary can flag where the call graph silently thins out.
    // Module anchors contain names only. Cache the kind check for matching
    // imported symbols, without retaining their document bodies.
    let mut callable_anchors = HashMap::new();
    let mut is_callable = |anchor| {
        if let Some(&callable) = callable_anchors.get(anchor) {
            return Ok(callable);
        }
        let callable = storage
            .get_document(anchor)?
            .is_some_and(|doc| doc.node_type == NodeType::Function);
        callable_anchors.insert(anchor, callable);
        Ok(callable)
    };
    let mut type_alias_cache: HashMap<&str, Option<String>> = HashMap::new();
    let mut lookup_type_alias = |anchor| -> Result<Option<String>, StoreError> {
        if let Some(cached) = type_alias_cache.get(anchor) {
            return Ok(cached.clone());
        }
        let target = storage
            .get_document(anchor)?
            .as_ref()
            .and_then(extract_simple_type_alias_target);
        type_alias_cache.insert(anchor, target.clone());
        Ok(target)
    };
    let mut callee_stats = CalleeStats::default();
    let mut c_link_evidence = HashMap::new();
    // Pinned stores can contain owners outside this generation's cache and
    // cannot replace all affected outgoing C edges safely.
    let link_c = std::env::var_os("ADEN_STORE").is_none();
    for (anchor, callees) in link_records {
        for callee in callees {
            let resolved = if link_c && c_source_file(anchor).is_some() && is_plain_ident(callee) {
                resolve_c_call(
                    storage,
                    &mut c_link_evidence,
                    anchor,
                    name_index.get_cands(callee).unwrap_or_default(),
                    resolve_callee(callee, anchor, &name_index),
                )?
            } else {
                match resolve_callee_with_files(
                    callee,
                    anchor,
                    &name_index,
                    &ts_files,
                    &mut is_callable,
                )? {
                    Some(target) => Some(target),
                    None => resolve_type_alias_callee(
                        callee,
                        anchor,
                        &name_index,
                        &mut lookup_type_alias,
                    )?,
                }
            };
            match resolved {
                Some(target) if target != anchor.as_str() => {
                    callee_stats.resolved += 1;
                    edges.push((anchor, target, EdgeType::Calls));
                    // Wave 1: a resolved call FROM a test symbol is also a
                    // `Tests` edge (test → tested symbol). Emitted in addition
                    // to — never instead of — the `Calls` edge.
                    if test_anchors.contains(anchor.as_str()) {
                        edges.push((anchor, target, EdgeType::Tests));
                    }
                }
                // A self-call resolves but builds no edge (we skip self-loops);
                // count it as resolved so it isn't mistaken for a dropped edge.
                Some(_) => callee_stats.resolved += 1,
                None => match classify_drop(callee, anchor_file(anchor), &name_index) {
                    DropReason::Unresolved => callee_stats.unresolved += 1,
                    DropReason::Ambiguous => callee_stats.ambiguous += 1,
                },
            }
        }
    }

    // Type-usage edges: a symbol whose signature/fields name a stored type
    // `Uses` it. Keeps a type that is used (but never *called*) from looking like
    // dead code in graph-wide queries like `where callers=0`.
    for (anchor, used_types) in use_records {
        for used in used_types {
            if let Some(target) = resolve_callee(used, anchor, &name_index)
                && target != anchor.as_str()
            {
                edges.push((anchor, target, EdgeType::Uses));
            }
        }
    }

    // Implements edges (Wave 1): implementor method —Implements→ trait (or
    // trait method, when that is a stored symbol). Direction matters: the
    // blast-radius traversal walks Incoming edges, so a change to a trait
    // reaches its implementors' methods — closing the silent truncation
    // across trait-object dispatch.
    for (anchor, targets) in impl_records {
        for t in targets {
            if let Some(target) = resolve_implements(t, anchor, &name_index)
                && target != anchor.as_str()
            {
                edges.push((anchor, target, EdgeType::Implements));
            }
        }
    }

    // Mutates edges (Wave 1): a `&mut self` method —Mutates→ its parent type.
    // Exact resolution only — a fuzzy fallback could attach the edge to an
    // unrelated same-named type.
    for (anchor, targets) in mutates_records {
        for t in targets {
            if let Some(target) = resolve_exact(t, anchor, &name_index)
                && target != anchor.as_str()
            {
                edges.push((anchor, target, EdgeType::Mutates));
            }
        }
    }

    // Member-of edges: a Rust impl method is a member of its type, stored REVERSED as
    // `type —Contains→ method` so a type reaches the methods defined in its separate
    // impl blocks (a Python class nests its methods; a Rust type does not). Exact
    // resolution only, mirroring mutates.
    for (anchor, targets) in member_of_records {
        for t in targets {
            if let Some(target) = resolve_exact(t, anchor, &name_index)
                && target != anchor.as_str()
            {
                edges.push((target, anchor, EdgeType::Contains));
            }
        }
    }

    // Prose cross-reference edges (`ref:<fragment>` records from the parsers'
    // `<<target>>` / `xref:` / `[text](#frag)` extraction). Resolved ONLY via
    // the doc-fragment index — `resolve_callee` is off-limits here because its
    // bare-name fallbacks would attach a prose ref to a same-named code
    // symbol. Bidirectional so backlinks work (a doc and what it references
    // are mutually reachable).
    for (anchor, refs) in ref_records {
        for r in refs {
            let target = if let Some(frag) = r.strip_prefix("ref:") {
                resolve_doc_ref(frag, anchor, &doc_frag_index, &doc_slug_index)
            } else if let Some(file) = r.strip_prefix("file:") {
                resolve_doc_file_ref(file, anchor, &doc_file_index)
            } else {
                None
            };
            if let Some(target) = target
                && target != anchor.as_str()
            {
                edges.push((anchor, target, EdgeType::RelatesTo));
                edges.push((target, anchor, EdgeType::RelatesTo));
            }
        }
    }

    // Mentions edges (Wave 2): unmarked prose that names a symbol in backticks
    // gets a doc —Mentions→ code edge — deliberately weaker than `Documents`
    // so the intentional-contract signal stays undiluted. Precision over
    // recall: only names that resolve to exactly ONE code symbol link;
    // ambiguous and unknown names stay unlinked rather than guessing.
    for (anchor, names) in mention_records {
        // Justifies (Wave 3): an ADR's mention of a symbol is not casual prose —
        // it is the decision record naming what it decided about. Co-emitted
        // alongside Mentions (the Tests-alongside-Calls reclassification
        // pattern) so "why is this here" becomes a one-hop traversal while
        // Mentions consumers see no change.
        let from_adr = is_adr_doc_anchor(anchor);
        for name in names {
            if let Some(target) = resolve_unambiguous_code(name, &name_index)
                && target != anchor.as_str()
            {
                edges.push((anchor, target, EdgeType::Mentions));
                if from_adr {
                    edges.push((anchor, target, EdgeType::Justifies));
                }
            }
        }
    }

    // Supersedes edges (Wave 3, episodic layer): a cross-reference on a line
    // with supersede language becomes a directed NEW —Supersedes→ OLD edge.
    // The parser recorded which side the enclosing doc is on (`by:` = passive
    // "superseded by X", so the referenced doc is the new one; `of:` = active
    // "supersedes X", so the enclosing doc is). Resolution is doc-side only,
    // same as `ref_records` — and the plain bidirectional RelatesTo from the
    // same line is kept, so backlinks still work; Supersedes adds direction.
    for (anchor, entries) in supersede_records {
        for entry in entries {
            let Some((dir, r)) = entry.split_once(':') else {
                continue;
            };
            let Some(frag) = r.strip_prefix("ref:") else {
                continue;
            };
            if let Some(target) = resolve_doc_ref(frag, anchor, &doc_frag_index, &doc_slug_index)
                && target != anchor.as_str()
            {
                if dir == "by" {
                    edges.push((target, anchor, EdgeType::Supersedes));
                } else {
                    edges.push((anchor, target, EdgeType::Supersedes));
                }
            }
        }
    }

    // Demonstrates edges (Wave 2): a doc code listing that references a symbol
    // demonstrates it — turning `code_block_*` anchors from orphan noise into
    // the answer to "show me a working example of X". Records are `kind:name`
    // entries (declaration scan + neutral call-token scan); the same
    // unambiguous-only rule applies.
    for (anchor, entries) in demo_records {
        for entry in entries {
            let name = entry.split_once(':').map(|(_, n)| n).unwrap_or(entry);
            if let Some(target) = resolve_unambiguous_code(name, &name_index)
                && target != anchor.as_str()
            {
                edges.push((anchor, target, EdgeType::Demonstrates));
            }
        }
    }

    // Documentation edges: doc nodes whose anchor encodes a code-symbol anchor
    // in the form `aden://doc/<path>#<code-anchor>` (produced by asciidoc
    // `[[code-anchor]]` declarations) are linked to the symbol they document.
    // This makes doc nodes reachable from code traversals and vice-versa.
    for anchor in &anchors {
        let Some(rest) = anchor.strip_prefix("aden://doc/") else {
            continue;
        };
        // The embedded code anchor starts after the first `#` in the `rest`
        // portion.  A plain doc heading like `aden://doc/x/y.md/h1foo` has no
        // `#` in `rest`; a symbol-linked doc like
        // `aden://doc/aden-cli/generate.adoc#aden://module/aden-cli/generate.rs#fn`
        // has one.
        let Some(hash_pos) = rest.find('#') else {
            continue;
        };
        let code_anchor = &rest[hash_pos + 1..];
        if code_anchor.is_empty() || !anchors.contains(code_anchor) {
            continue;
        }
        edges.push((anchor, code_anchor, EdgeType::Documents));
        edges.push((code_anchor, anchor, EdgeType::PartOf));
    }

    // Doc-heading containment: section nodes (`h<level>slug`, `_slug`) gain
    // PartOf/Contains edges to their file's representative so they are no
    // longer zero-edge orphans in graph traversals and health scoring.
    for anchor in &anchors {
        if !is_doc_heading_section(anchor) {
            continue;
        }
        let Some(file_key) = doc_anchor_file(anchor) else {
            continue;
        };
        let Some(stem) = std::path::Path::new(file_key)
            .file_stem()
            .and_then(|s| s.to_str())
        else {
            continue;
        };
        let Some(cands) = doc_file_index.get(stem) else {
            continue;
        };
        let Some(rep) = doc_file_representative(cands, file_key) else {
            continue;
        };
        if rep == anchor.as_str() {
            continue;
        }
        edges.push((rep, anchor, EdgeType::Contains));
        edges.push((anchor, rep, EdgeType::PartOf));
    }

    // DefinesTerm edges (Wave 2 remainder): glossary section —DefinesTerm→
    // term node. Both anchors were constructed by the same parser pass, so
    // this is exact-match only — a record whose term node is missing from the
    // store (e.g. held back by the merge gate) simply emits no edge.
    for (anchor, targets) in term_records {
        for t in targets {
            if anchors.contains(t.as_str()) && t != anchor {
                edges.push((anchor, t, EdgeType::DefinesTerm));
            }
        }
    }

    // AssociatedWith edges (Wave 3, episodic layer): file-level git co-change
    // — the Hebbian "files that change together belong together" signal.
    // Pairs were thresholded upstream ([`cochange_pairs`]). The store has no
    // file-level nodes (symbols hang off `mod-<crate>` hubs), so the file
    // node is synthesized here for co-change participants only — the same
    // pattern as the module-hub synthesis below, bounded by the thresholded
    // pair count. Both directions are emitted (the type is bidirectional-feel
    // by definition). Deliberately NOT in `impact_edge_types`: co-change is
    // advisory association, not structural dependency, and must never
    // inflate a blast radius.
    let mut synthesized_docs: Vec<Document> = Vec::new();
    let mut synthesized_files: HashSet<String> = HashSet::new();
    for ((a, fa), (b, fb)) in cochange_pairs {
        for (anchor, file) in [(a, fa), (b, fb)] {
            if !anchors.contains(anchor.as_str()) && !synthesized_files.contains(anchor) {
                let mut attrs = HashMap::new();
                if !file.is_empty() {
                    attrs.insert("source_file".to_string(), file.clone());
                }
                synthesized_docs.push(Document {
                    anchor: anchor.clone(),
                    node_type: NodeType::Module,
                    attributes: attrs,
                    blocks: vec![Block::Paragraph(format!(
                        "Source file {}. Co-change hub: linked to the files that \
                         historically change together with it.",
                        if file.is_empty() {
                            anchor.as_str()
                        } else {
                            file.as_str()
                        }
                    ))],
                    source_span: None,
                    metadata: None,
                    confidence: 1.0,
                });
                synthesized_files.insert(anchor.clone());
            }
        }
        edges.push((a, b, EdgeType::AssociatedWith));
        edges.push((b, a, EdgeType::AssociatedWith));
    }

    // Synthesize module nodes + project root, and connect the project to each.
    if !modules.is_empty() {
        let make_module_doc = |anchor: &str, body: &str| Document {
            anchor: anchor.to_string(),
            node_type: NodeType::Module,
            attributes: HashMap::new(),
            blocks: vec![Block::Paragraph(body.to_string())],
            source_span: None,
            metadata: None,
            confidence: 1.0,
        };
        let project = "mod-project";
        if !anchors.contains(project) {
            synthesized_docs.push(make_module_doc(
                project,
                "Project root. Links to every crate/module in the project.",
            ));
        }
        for (module, module_anchor) in &modules {
            if !anchors.contains(module_anchor) {
                synthesized_docs.push(make_module_doc(
                    module_anchor,
                    &format!(
                        "Module {}. Contains the symbols extracted from its source.",
                        module
                    ),
                ));
            }
            edges.push((project, module_anchor, EdgeType::Contains));
            edges.push((module_anchor, project, EdgeType::PartOf));
        }
    }

    if !synthesized_docs.is_empty() {
        let _ = storage.put_documents_bulk_canonical(&synthesized_docs);
    }

    // Resolution is complete. Only the anchor strings and input records
    // back the edge list; release lookup tables before SQLite builds its ID map.
    drop((
        name_index,
        ts_files,
        callable_anchors,
        type_alias_cache,
        doc_frag_index,
        doc_slug_index,
        doc_file_index,
        synthesized_docs,
        synthesized_files,
    ));
    storage.put_edges_bulk_iter(&mut edges.into_iter())?;
    storage.flush()?;
    Ok(callee_stats)
}
#[cfg(test)]
mod link_tests {
    use super::*;
    use aden_store::Storage;
    use std::collections::HashMap;

    use crate::util::{extract_doc_includes, extract_doc_refs, extract_uses};

    #[test]
    fn explicit_scoped_targets_do_not_fall_back_to_same_named_symbols() {
        let root = "aden://module/c/src#helper";
        let nested = "aden://module/c/src#nested::helper";
        let foreign = "aden://module/other/src#nested::helper";
        let caller = "aden://module/c/src#nested::run";
        let mut index = HashMap::new();
        index.insert("helper", vec![root, nested, foreign]);
        index.insert("nested::helper", vec![nested, foreign]);
        for target in [root, nested, foreign] {
            assert_eq!(resolve_callee(target, caller, &index), Some(target));
            assert_eq!(resolve_exact(target, caller, &index), Some(target));
            assert_eq!(resolve_implements(target, caller, &index), Some(target));
        }
        for missing in [
            "aden://module/c/src#missing::helper",
            "aden://module/missing/src#nested::helper",
            "aden://module/c/src",
        ] {
            assert_eq!(resolve_callee(missing, caller, &index), None);
            assert_eq!(resolve_exact(missing, caller, &index), None);
            assert_eq!(resolve_implements(missing, caller, &index), None);
        }
    }

    #[test]
    fn anchor_file_extracts_path() {
        // New format: file component is the full project-relative path,
        // so the anchor now looks like aden://module/{project}/{rel/path}#symbol.
        // anchor_file strips "aden://module/" and the "#..." fragment, returning
        // the rest — which is "{project}/{rel/path}".
        assert_eq!(
            anchor_file("aden://module/aden-parse/src/rust.rs#node_text"),
            Some("aden-parse/src/rust.rs")
        );
        // Old bare-basename format still works (backward compat; no '#' or extra '/'):
        assert_eq!(
            anchor_file("aden://module/aden-parse/rust.rs#node_text"),
            Some("aden-parse/rust.rs")
        );
        assert_eq!(anchor_file("aden://doc/x/y.md/h1foo"), None);
    }

    #[test]
    fn resolve_unique_callee_links() {
        let mut idx: HashMap<&str, Vec<&str>> = HashMap::new();
        idx.insert("foo", vec!["aden://module/c/a.rs#foo"]);
        assert_eq!(
            resolve_callee("foo", "aden://module/c/b.rs#bar", &idx),
            Some("aden://module/c/a.rs#foo")
        );
    }

    #[test]
    fn trailing_segment_does_not_guess_unique_foreign_crate_method() {
        // The agent-facing failure: `hasher.finalize()` in aden-paths is the
        // only `finalize` in the repo *as a stored symbol*, so unique-win
        // forged a Calls edge to Index::finalize and asm/ask dragged in
        // aden-index.
        let mut idx: HashMap<&str, Vec<&str>> = HashMap::new();
        idx.insert(
            "finalize",
            vec!["aden://module/aden-index/src/lib.rs#Index::finalize"],
        );
        assert_eq!(
            resolve_callee(
                "hasher.finalize",
                "aden://module/aden-paths/src/lib.rs#project_key",
                &idx
            ),
            None
        );
        assert_eq!(
            resolve_callee(
                "Sha256::finalize",
                "aden://module/aden-paths/src/lib.rs#project_key",
                &idx
            ),
            None
        );
        // Same-crate receiver still links — this is a real intra-crate method.
        idx.insert(
            "compare_key",
            vec!["aden://module/aden-paths/src/lib.rs#compare_key"],
        );
        assert_eq!(
            resolve_callee(
                "paths.compare_key",
                "aden://module/aden-paths/src/lib.rs#project_key",
                &idx
            ),
            Some("aden://module/aden-paths/src/lib.rs#compare_key")
        );
        // Bare `finalize()` is how the rust extractor records `hasher.finalize()`
        // (no method_call_expression). Unique-win must not treat that as a
        // cross-crate call to Index::finalize.
        assert_eq!(
            resolve_callee(
                "finalize",
                "aden://module/aden-paths/src/lib.rs#project_key",
                &idx
            ),
            None
        );
        // Unique free functions may still link across crates (real public API).
        idx.insert(
            "resolve_root",
            vec!["aden://module/aden-paths/src/lib.rs#resolve_root"],
        );
        assert_eq!(
            resolve_callee(
                "resolve_root",
                "aden://module/aden-cli/src/util.rs#find_project_root",
                &idx
            ),
            Some("aden://module/aden-paths/src/lib.rs#resolve_root")
        );
    }

    #[test]
    fn enclosing_qualified_preserves_member_separator() {
        // Python dot-methods.
        assert_eq!(
            enclosing_qualified("aden://module/p/core.py#Command.main", "invoke"),
            Some("Command.invoke".to_string())
        );
        // Rust path-methods.
        assert_eq!(
            enclosing_qualified("aden://module/c/s.rs#SqliteStorage::open", "flush"),
            Some("SqliteStorage::flush".to_string())
        );
        // A free function has no enclosing type → None (self can't appear).
        assert_eq!(
            enclosing_qualified("aden://module/c/s.rs#free_fn", "x"),
            None
        );
    }

    #[test]
    fn strip_self_receiver_recognizes_instance_calls() {
        assert_eq!(strip_self_receiver("self.run"), Some("run"));
        assert_eq!(strip_self_receiver("this.run"), Some("run"));
        assert_eq!(strip_self_receiver("$this->run"), Some("run"));
        assert_eq!(strip_self_receiver("Self::run"), Some("run"));
        assert_eq!(strip_self_receiver("other.run"), None);
        assert_eq!(strip_self_receiver("run"), None);
        // Field hop is recognized as self-receiver but rejected by is_plain_ident.
        assert!(!is_plain_ident(
            strip_self_receiver("self.inner.run").unwrap()
        ));
        assert!(is_plain_ident(strip_self_receiver("self.run").unwrap()));
    }

    #[test]
    fn resolve_self_call_targets_callers_own_type() {
        // `Command.invoke` and a test class's `invoke` collide on the base name,
        // so base matching is ambiguous; the self path must pick the caller's own
        // type precisely.
        let mut idx: HashMap<&str, Vec<&str>> = HashMap::new();
        idx.insert(
            "Command.invoke",
            vec!["aden://module/p/core.py#Command.invoke"],
        );
        idx.insert(
            "invoke",
            vec![
                "aden://module/p/core.py#Command.invoke",
                "aden://module/p/test_commands.py#OptParseCommand.invoke",
            ],
        );
        assert_eq!(
            resolve_callee("self.invoke", "aden://module/p/core.py#Command.main", &idx),
            Some("aden://module/p/core.py#Command.invoke")
        );
        // A self-call to a method the enclosing type does NOT define (e.g.
        // inherited) must not be force-linked here; it falls through to base
        // resolution, which stays ambiguous and yields None.
        assert_eq!(
            resolve_callee("self.missing", "aden://module/p/core.py#Command.main", &idx),
            None
        );
    }

    #[test]
    fn ambiguous_callee_prefers_same_file() {
        let mut idx: HashMap<&str, Vec<&str>> = HashMap::new();
        idx.insert(
            "node_text",
            vec![
                "aden://module/aden-parse/rust.rs#node_text",
                "aden://module/aden-parse/tree_sitter_common.rs#node_text",
                "aden://module/aden-cli/x.rs#node_text",
            ],
        );
        // Caller in rust.rs → the rust.rs copy wins (same file), not the shared one.
        assert_eq!(
            resolve_callee(
                "node_text",
                "aden://module/aden-parse/rust.rs#extract_struct",
                &idx
            ),
            Some("aden://module/aden-parse/rust.rs#node_text")
        );
    }

    #[test]
    fn ambiguous_callee_falls_back_to_same_crate_then_gives_up() {
        let mut idx: HashMap<&str, Vec<&str>> = HashMap::new();
        idx.insert(
            "helper",
            vec![
                "aden://module/crate-a/x.rs#helper",
                "aden://module/crate-b/y.rs#helper",
            ],
        );
        // Different file but same crate → same-crate wins.
        assert_eq!(
            resolve_callee("helper", "aden://module/crate-a/z.rs#caller", &idx),
            Some("aden://module/crate-a/x.rs#helper")
        );
        // Caller in a third crate → genuinely ambiguous, do not guess.
        assert_eq!(
            resolve_callee("helper", "aden://module/crate-c/z.rs#caller", &idx),
            None
        );
    }

    #[test]
    fn relative_ts_calls_prefer_exact_files_and_symbols() {
        let caller = "aden://module/repo/apps/web/src/run.ts#run";
        let user = "aden://module/repo/apps/web/src/user.ts#User.make";
        let other_method = "aden://module/repo/apps/web/src/user.ts#Admin.make";
        let other_file = "aden://module/repo/apps/web/src/other.ts#User.make";
        let lower_case = "aden://module/repo/apps/web/src/user.ts#load";
        let upper_case = "aden://module/repo/apps/web/src/User.ts#load";
        let js_file = "aden://module/repo/apps/web/src/user.js#load";
        let jsx_index = "aden://module/repo/apps/web/shared/special.dir/tools/index.jsx#open";
        let declarations = "aden://module/repo/apps/web/src/types.d.ts#declareValue";
        let class_only = "aden://module/repo/apps/web/src/types.d.ts#OnlyType";
        let bare_fallback = "aden://module/repo/apps/web/src/layout.mjs#Other.read";
        let below_root = "aden://module/repo/never.ts#read";
        let anchors = [
            caller,
            user,
            other_method,
            other_file,
            lower_case,
            upper_case,
            js_file,
            jsx_index,
            declarations,
            class_only,
            bare_fallback,
            below_root,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let names = build_symbol_name_index(&anchors);
        let files = TsFileIndex::new(&anchors);
        for (callee, expected) in [
            ("./user.User.make", Some(user)),
            ("./user.make", None), // two methods named make in the target file
            ("./missing.User.make", None),
            ("./user.load", Some(lower_case)),
            ("./User.load", Some(upper_case)),
            ("./user.js.load", Some(js_file)),
            ("./user.js.User.make", None), // the exact file has no make
            ("./user.tsx.User.make", Some(user)),
            ("../shared/./special.dir/tools.open", Some(jsx_index)),
            ("./types.d.ts.declareValue", Some(declarations)),
            ("./types.d.ts.OnlyType", None),
            ("./layout.cjs.Editor.read", Some(bare_fallback)),
            ("../../../../repo/never.read", None),
        ] {
            assert_eq!(
                resolve_callee_with_files(callee, caller, &names, &files, &mut |anchor| {
                    Ok(anchor != class_only)
                })
                .unwrap(),
                expected,
                "{callee}"
            );
        }
    }

    #[test]
    fn package_ts_calls_only_link_unique_symbols_in_matching_packages() {
        let caller = "aden://module/app/src/run.tsx#run";
        let contracts = "aden://module/repo/packages/contracts/src/index.ts#Schema.make";
        let option = "aden://module/repo/packages/effect/src/Option.ts#map";
        let debounce = "aden://module/repo/packages/lodash/debounce/index.tsx#debounce";
        let vitest = "aden://module/vitest/src/index.ts#describe";
        let local = "aden://module/app/src/state.ts#State.make";
        let lowercase = "aden://module/app/src/state.ts#state.make";
        let first = "aden://module/repo/old/duplicate/src/tools.ts#run";
        let second = "aden://module/repo/new/duplicate/src/tools.ts#run";
        let anchors = [
            caller, contracts, option, debounce, vitest, local, lowercase, first, second,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let names = build_symbol_name_index(&anchors);
        let files = TsFileIndex::new(&anchors);
        for (callee, expected) in [
            ("@t3/contracts.Schema.make", Some(contracts)),
            ("@t3/contracts/src/index.js.Schema.make", Some(contracts)),
            ("effect/Option.js.map", Some(option)),
            ("lodash/debounce.debounce", Some(debounce)),
            ("vitest.describe", Some(vitest)),
            ("@t3/missing.make", None),
            ("duplicate/tools.run", None),
            ("State.make", Some(local)),
            ("state.make", Some(lowercase)),
        ] {
            assert_eq!(
                resolve_callee_with_files(callee, caller, &names, &files, &mut |_| Ok(true))
                    .unwrap(),
                expected,
                "{callee}"
            );
        }
    }

    #[test]
    fn external_ts_calls_do_not_resolve_or_count_as_polymorphic() {
        let caller = "aden://module/p/src/run.mjs#run";
        let other_file = "aden://module/p/src/other.ts#Other.map";
        let known = "aden://module/p/src/other.ts#known";
        let anchors = [caller, other_file, known]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let names = build_symbol_name_index(&anchors);
        let files = TsFileIndex::new(&anchors);
        for callee in [
            "./missing.map",
            "../missing.map",
            "@scope/pkg.map",
            "react.map",
            "effect.map",
            "Effect.map",
            "effect/Stream.map",
            "node:fs.map",
            "Array.map",
            "Promise.map",
            "Object.map",
            "vitest.map",
        ] {
            assert_eq!(
                resolve_callee_with_files(callee, caller, &names, &files, &mut |_| Ok(true))
                    .unwrap(),
                None,
                "{callee}"
            );
            assert!(
                matches!(
                    classify_drop(callee, anchor_file(caller), &names),
                    DropReason::Unresolved
                ),
                "{callee}"
            );
        }
        for callee in ["known.map", "State.map"] {
            assert!(matches!(
                classify_drop(callee, anchor_file(caller), &names),
                DropReason::Ambiguous
            ));
        }
        assert!(matches!(
            classify_drop("effect.map", Some("p/app.py"), &names),
            DropReason::Ambiguous
        ));
    }

    #[test]
    fn ts_imports_link_callable_store_targets_and_tally_external_drops() {
        use aden_core::{Document, EdgeType, NodeType};
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path().to_str().unwrap()).unwrap();
        let caller = "aden://module/p/src/main.ts#run";
        let callee = "aden://module/p/src/user.ts#User.make";
        for (anchor, node_type) in [
            (caller, NodeType::Function),
            (callee, NodeType::Function),
            (
                "aden://module/p/src/admin.ts#Admin.make",
                NodeType::Function,
            ),
            ("aden://module/p/src/user.ts#User", NodeType::Type),
        ] {
            storage
                .put_document(&Document {
                    anchor: anchor.into(),
                    node_type,
                    attributes: Default::default(),
                    blocks: vec![],
                    source_span: None,
                    metadata: None,
                    confidence: 1.0,
                })
                .unwrap();
        }
        let callees = ["./user.js.User.make", "./user.User", "effect.make"]
            .map(str::to_owned)
            .to_vec();
        let stats = link_store_edges(
            &storage,
            EdgeRecords {
                calls: &[(caller.to_owned(), callees)],
                uses: &[],
                refs: &[],
                implements: &[],
                mutates: &[],
                member_of: &[],
                mentions: &[],
                supersedes: &[],
                demonstrates: &[],
                terms: &[],
                cochange: &[],
                test_anchors: &HashSet::new(),
            },
        )
        .unwrap();
        assert_eq!(
            (stats.resolved, stats.unresolved, stats.ambiguous),
            (1, 2, 0)
        );
        let calls: Vec<_> = storage
            .get_outgoing_edges(caller)
            .unwrap()
            .into_iter()
            .filter(|(_, kind)| *kind == EdgeType::Calls)
            .collect();
        assert_eq!(calls, [(callee.to_owned(), EdgeType::Calls)]);
    }

    #[test]
    fn classify_drop_zero_candidates_is_unresolved() {
        // Empty index: nothing matches the callee at all.
        let idx: HashMap<&str, Vec<&str>> = HashMap::new();
        assert!(
            matches!(
                classify_drop("nonexistent", None, &idx),
                DropReason::Unresolved
            ),
            "a callee with zero candidates must be Unresolved"
        );
        // A name present but unrelated to the callee is still zero candidates.
        let mut idx2: HashMap<&str, Vec<&str>> = HashMap::new();
        idx2.insert(
            "something_else",
            vec!["aden://module/c/a.rs#something_else"],
        );
        assert!(matches!(
            classify_drop("missing", None, &idx2),
            DropReason::Unresolved
        ));
    }

    #[test]
    fn classify_drop_multiple_full_name_candidates_is_ambiguous() {
        // The full callee name itself resolves to >= 2 candidates.
        let mut idx: HashMap<&str, Vec<&str>> = HashMap::new();
        idx.insert(
            "helper",
            vec![
                "aden://module/crate-a/x.rs#helper",
                "aden://module/crate-b/y.rs#helper",
            ],
        );
        assert!(
            matches!(classify_drop("helper", None, &idx), DropReason::Ambiguous),
            ">=2 candidates for the full name must be Ambiguous"
        );
    }

    #[test]
    fn classify_drop_trailing_segment_with_multiple_candidates_is_ambiguous() {
        // Full qualified name has no candidates, but its trailing segment
        // (after '.' / ':') matches >= 2 — mirrors resolve_callee's fallback.
        let mut idx: HashMap<&str, Vec<&str>> = HashMap::new();
        idx.insert(
            "node_text",
            vec![
                "aden://module/aden-parse/rust.rs#node_text",
                "aden://module/aden-parse/python.rs#node_text",
            ],
        );
        // Dotted receiver call: `self.node_text` → base `node_text`. The receiver
        // is a value of unknown type, so we cannot call it external — the base
        // collides internally → Ambiguous.
        assert!(
            matches!(
                classify_drop("self.node_text", Some("p/src/lib.rs"), &idx),
                DropReason::Ambiguous
            ),
            "receiver call whose base has >=2 candidates must be Ambiguous"
        );
        // Path-qualified call to a type NOT in the index: `Parser::node_text`
        // where `Parser` is external → the method-name collision is incidental,
        // so this is External (Unresolved), not a true internal ambiguity.
        assert!(
            matches!(
                classify_drop("Parser::node_text", Some("p/src/lib.rs"), &idx),
                DropReason::Unresolved
            ),
            "static call to an unknown type must be External/Unresolved"
        );
    }

    #[test]
    fn classify_drop_static_call_to_known_project_type_is_ambiguous() {
        // `Parser` IS a project type and `node_text` collides across files → a
        // genuine internal ambiguity the locality heuristic couldn't break.
        let mut idx: HashMap<&str, Vec<&str>> = HashMap::new();
        idx.insert("Parser", vec!["aden://module/aden-parse/rust.rs#Parser"]);
        idx.insert(
            "node_text",
            vec![
                "aden://module/aden-parse/rust.rs#node_text",
                "aden://module/aden-parse/python.rs#node_text",
            ],
        );
        assert!(matches!(
            classify_drop("Parser::node_text", Some("p/src/lib.rs"), &idx),
            DropReason::Ambiguous
        ));
        // `Vec::new`-style external constructor colliding with project `new`s →
        // External, not ambiguous (the headline reclassification).
        idx.insert(
            "new",
            vec![
                "aden://module/a/x.rs#Foo::new",
                "aden://module/b/y.rs#Bar::new",
            ],
        );
        assert!(matches!(
            classify_drop("Vec::new", Some("p/src/lib.rs"), &idx),
            DropReason::Unresolved
        ));
    }

    /// Wave 1 (`Implements`) resolution order: method-level when the trait
    /// method is a stored symbol, else the trait itself, else the bare trait
    /// name of a scoped path — and NEVER a bare-method fallback (which would
    /// forge an edge to an unrelated same-named symbol).
    #[test]
    fn resolve_implements_prefers_method_then_trait_never_bare_method() {
        let caller = "aden://module/c/greeter.rs#English::greet";
        let mut idx: HashMap<&str, Vec<&str>> = HashMap::new();
        idx.insert("Greeter", vec!["aden://module/c/greeter.rs#Greeter"]);
        // Trait method not stored → trait-level fallback.
        assert_eq!(
            resolve_implements("Greeter::greet", caller, &idx),
            Some("aden://module/c/greeter.rs#Greeter")
        );
        // Trait method stored → method-level wins.
        idx.insert(
            "Greeter::greet",
            vec!["aden://module/c/greeter.rs#Greeter::greet"],
        );
        assert_eq!(
            resolve_implements("Greeter::greet", caller, &idx),
            Some("aden://module/c/greeter.rs#Greeter::greet")
        );
        // Scoped reference resolves through the bare trait name.
        let mut idx2: HashMap<&str, Vec<&str>> = HashMap::new();
        idx2.insert("Extractor", vec!["aden://module/c/x.rs#Extractor"]);
        assert_eq!(
            resolve_implements("parse::Extractor::run", caller, &idx2),
            Some("aden://module/c/x.rs#Extractor")
        );
        // External trait (`Display::fmt`): nothing resolves → no edge.
        assert_eq!(
            resolve_implements("Display::fmt", caller, &HashMap::<&str, Vec<&str>>::new()),
            None
        );
        // CRITICAL: a same-named method elsewhere must not be picked up.
        let mut idx3: HashMap<&str, Vec<&str>> = HashMap::new();
        idx3.insert("greet", vec!["aden://module/c/other.rs#Other::greet"]);
        assert_eq!(resolve_implements("Greeter::greet", caller, &idx3), None);
    }

    /// Wave 1 (`Tests`): a resolved call whose source anchor is in the
    /// test-anchor set is emitted as BOTH a `Calls` and a `Tests` edge; a
    /// non-test caller emits `Calls` only. Exercised through the real store
    /// so the bulk write path is covered too.
    #[test]
    fn test_callers_emit_tests_edges_alongside_calls() {
        use aden_core::{Block, Document, EdgeType, NodeType};
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path().to_str().unwrap()).unwrap();
        let mk = |anchor: &str| Document {
            anchor: anchor.into(),
            node_type: NodeType::Function,
            attributes: Default::default(),
            blocks: vec![Block::Paragraph("body".into())],
            source_span: None,
            metadata: None,
            confidence: 1.0,
        };
        let target = "aden://module/c/lib.rs#target";
        let test_fn = "aden://module/c/parity.rs#test_target";
        let caller = "aden://module/c/lib.rs#caller";
        for a in [target, test_fn, caller] {
            storage.put_document(&mk(a)).unwrap();
        }
        storage.flush().unwrap();

        let link_records = vec![
            (test_fn.to_string(), vec!["target".to_string()]),
            (caller.to_string(), vec!["target".to_string()]),
        ];
        // test-ness comes from the SOURCE PATH at collection time (the anchor
        // alone can hide it), modeled here by membership in the set.
        let test_anchors: std::collections::HashSet<String> =
            std::collections::HashSet::from([test_fn.to_string()]);
        link_store_edges(
            &storage,
            EdgeRecords {
                calls: &link_records,
                uses: &[],
                refs: &[],
                implements: &[],
                mutates: &[],
                member_of: &[],
                mentions: &[],
                supersedes: &[],
                demonstrates: &[],
                terms: &[],
                cochange: &[],
                test_anchors: &test_anchors,
            },
        )
        .unwrap();

        let out_test = storage.get_outgoing_edges(test_fn).unwrap();
        assert!(
            out_test.contains(&(target.to_string(), EdgeType::Calls)),
            "the Calls edge must be kept (reclassify ADDS, never replaces); got {out_test:?}"
        );
        assert!(
            out_test.contains(&(target.to_string(), EdgeType::Tests)),
            "a test source's resolved call must also be a Tests edge; got {out_test:?}"
        );
        let out_caller = storage.get_outgoing_edges(caller).unwrap();
        assert!(
            out_caller.contains(&(target.to_string(), EdgeType::Calls)),
            "non-test caller keeps its Calls edge; got {out_caller:?}"
        );
        assert!(
            !out_caller.iter().any(|(_, et)| *et == EdgeType::Tests),
            "non-test caller must NOT gain a Tests edge; got {out_caller:?}"
        );
    }

    /// Wave 1 (`Implements`/`Mutates`) through the store: impl/mutates
    /// records become edges with the documented direction.
    #[test]
    fn implements_and_mutates_records_become_edges() {
        use aden_core::{Block, Document, EdgeType, NodeType};
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path().to_str().unwrap()).unwrap();
        let mk = |anchor: &str| Document {
            anchor: anchor.into(),
            node_type: NodeType::Type,
            attributes: Default::default(),
            blocks: vec![Block::Paragraph("body".into())],
            source_span: None,
            metadata: None,
            confidence: 1.0,
        };
        let trait_a = "aden://module/c/greeter.rs#Greeter";
        let ty = "aden://module/c/greeter.rs#English";
        let method = "aden://module/c/greeter.rs#English::greet";
        for a in [trait_a, ty, method] {
            storage.put_document(&mk(a)).unwrap();
        }
        storage.flush().unwrap();

        let impl_records = vec![(method.to_string(), vec!["Greeter::greet".to_string()])];
        let mutates_records = vec![(method.to_string(), vec!["English".to_string()])];
        link_store_edges(
            &storage,
            EdgeRecords {
                calls: &[],
                uses: &[],
                refs: &[],
                implements: &impl_records,
                mutates: &mutates_records,
                member_of: &[],
                mentions: &[],
                supersedes: &[],
                demonstrates: &[],
                terms: &[],
                cochange: &[],
                test_anchors: &std::collections::HashSet::new(),
            },
        )
        .unwrap();

        let out = storage.get_outgoing_edges(method).unwrap();
        assert!(
            out.contains(&(trait_a.to_string(), EdgeType::Implements)),
            "implementor method —Implements→ trait (trait-level fallback); got {out:?}"
        );
        assert!(
            out.contains(&(ty.to_string(), EdgeType::Mutates)),
            "&mut self method —Mutates→ parent type; got {out:?}"
        );
    }

    /// Prose `ref:` records resolve format-neutrally against DOC anchor
    /// fragments only — bidirectional `RelatesTo` — and must NEVER attach to a
    /// same-named code symbol (the fuzzy code path is off-limits to prose).
    #[test]
    fn include_records_link_requires_edges() {
        use aden_core::{Block, Document, EdgeType, NodeType};
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path().to_str().unwrap()).unwrap();
        let mk = |anchor: &str| Document {
            anchor: anchor.into(),
            node_type: NodeType::Module,
            attributes: Default::default(),
            blocks: vec![Block::Paragraph("body".into())],
            source_span: None,
            metadata: None,
            confidence: 1.0,
        };
        // A master doc and a chapter it includes, each a heading-section node.
        let master = "aden://doc/p/master.adoc/h1master";
        let chapter = "aden://doc/p/chapter-one.adoc/h1chapter";
        for a in [master, chapter] {
            storage.put_document(&mk(a)).unwrap();
        }
        storage.flush().unwrap();

        let include_records = vec![(master.to_string(), vec!["chapter-one.adoc".to_string()])];
        link_include_edges(&storage, &include_records).unwrap();

        let out = storage.get_outgoing_edges(master).unwrap();
        assert!(
            out.contains(&(chapter.to_string(), EdgeType::Requires)),
            "master must Requires the included chapter doc node; got {out:?}"
        );
        // Directional: the chapter does not Requires the master.
        let back = storage.get_outgoing_edges(chapter).unwrap();
        assert!(
            !back.iter().any(|(t, _)| t == master),
            "include edge must be directional (master->chapter only); got {back:?}"
        );
    }

    #[test]
    fn prose_ref_records_link_doc_anchors_only() {
        use aden_core::{Block, Document, EdgeType, NodeType};
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path().to_str().unwrap()).unwrap();
        let mk = |anchor: &str| Document {
            anchor: anchor.into(),
            node_type: NodeType::Module,
            attributes: Default::default(),
            blocks: vec![Block::Paragraph("body".into())],
            source_span: None,
            metadata: None,
            confidence: 1.0,
        };
        // A glossary term (inline-anchor doc form), a SAME-NAMED code symbol,
        // a heading-form doc node, and the referencing post section.
        let term = "aden://doc/p/glossary.adoc#term";
        let code_term = "aden://module/c/lib.rs#term";
        let heading = "aden://doc/p/guide.md/h2setup-guide";
        let post = "aden://doc/p/post.adoc/h2intro";
        let code_only = "aden://module/c/lib.rs#onlycode";
        for a in [term, code_term, heading, post, code_only] {
            storage.put_document(&mk(a)).unwrap();
        }
        storage.flush().unwrap();

        let ref_records = vec![(
            post.to_string(),
            vec![
                "ref:term".to_string(),
                "ref:setup-guide".to_string(),
                "ref:onlycode".to_string(),
                "ref:missing_anchor".to_string(),
            ],
        )];
        link_store_edges(
            &storage,
            EdgeRecords {
                calls: &[],
                uses: &[],
                refs: &ref_records,
                implements: &[],
                mutates: &[],
                member_of: &[],
                mentions: &[],
                supersedes: &[],
                demonstrates: &[],
                terms: &[],
                cochange: &[],
                test_anchors: &std::collections::HashSet::new(),
            },
        )
        .unwrap();

        let out = storage.get_outgoing_edges(post).unwrap();
        assert!(
            out.contains(&(term.to_string(), EdgeType::RelatesTo)),
            "post must RelatesTo the glossary term doc node; got {out:?}"
        );
        assert!(
            out.contains(&(heading.to_string(), EdgeType::RelatesTo)),
            "a heading slug ref (#setup-guide) must resolve to the h2 doc node; got {out:?}"
        );
        assert!(
            !out.iter().any(|(t, _)| t == code_term || t == code_only),
            "a prose ref must NEVER link to a code symbol; got {out:?}"
        );
        // Bidirectional: backlink edge from the term to the post.
        let back = storage.get_outgoing_edges(term).unwrap();
        assert!(
            back.contains(&(post.to_string(), EdgeType::RelatesTo)),
            "RelatesTo must be emitted both ways; got {back:?}"
        );
    }

    #[test]
    fn file_level_prose_ref_links_representative_doc_node() {
        use aden_core::{Block, Document, EdgeType, NodeType};
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path().to_str().unwrap()).unwrap();
        let mk = |anchor: &str| Document {
            anchor: anchor.into(),
            node_type: NodeType::Module,
            attributes: Default::default(),
            blocks: vec![Block::Paragraph("body".into())],
            source_span: None,
            metadata: None,
            confidence: 1.0,
        };
        let post = "aden://doc/p/post.adoc/h2intro";
        let guide = "aden://doc/p/guide.adoc/h1guide";
        let other = "aden://doc/p/other.adoc/h1other";
        for a in [post, guide, other] {
            storage.put_document(&mk(a)).unwrap();
        }
        storage.flush().unwrap();

        let ref_records = vec![(
            post.to_string(),
            vec![
                "file:guide.adoc".to_string(),
                "file:missing.adoc".to_string(),
            ],
        )];
        link_store_edges(
            &storage,
            EdgeRecords {
                calls: &[],
                uses: &[],
                refs: &ref_records,
                implements: &[],
                mutates: &[],
                member_of: &[],
                mentions: &[],
                supersedes: &[],
                demonstrates: &[],
                terms: &[],
                cochange: &[],
                test_anchors: &std::collections::HashSet::new(),
            },
        )
        .unwrap();

        let out = storage.get_outgoing_edges(post).unwrap();
        assert!(
            out.contains(&(guide.to_string(), EdgeType::RelatesTo)),
            "file-level xref should RelatesTo the target file representative; got {out:?}"
        );
        assert!(
            !out.iter().any(|(t, _)| t == other),
            "file-level xref must not link unrelated files; got {out:?}"
        );
        let back = storage.get_outgoing_edges(guide).unwrap();
        assert!(
            back.contains(&(post.to_string(), EdgeType::RelatesTo)),
            "file-level RelatesTo must be bidirectional; got {back:?}"
        );
    }

    /// Anchor collisions (same fragment declared in two docs) prefer the
    /// referrer's own file, else pick deterministically — never drop or crash.
    #[test]
    fn prose_ref_collision_prefers_same_file_then_deterministic() {
        use aden_core::{Block, Document, EdgeType, NodeType};
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path().to_str().unwrap()).unwrap();
        let mk = |anchor: &str| Document {
            anchor: anchor.into(),
            node_type: NodeType::Module,
            attributes: Default::default(),
            blocks: vec![Block::Paragraph("body".into())],
            source_span: None,
            metadata: None,
            confidence: 1.0,
        };
        let in_a = "aden://doc/p/a.adoc#dup";
        let in_b = "aden://doc/p/b.adoc#dup";
        let ref_a = "aden://doc/p/a.adoc/h2intro"; // same file as in_a
        let ref_c = "aden://doc/p/c.adoc/h2intro"; // unrelated file
        for a in [in_a, in_b, ref_a, ref_c] {
            storage.put_document(&mk(a)).unwrap();
        }
        storage.flush().unwrap();

        let ref_records = vec![
            (ref_a.to_string(), vec!["ref:dup".to_string()]),
            (ref_c.to_string(), vec!["ref:dup".to_string()]),
        ];
        link_store_edges(
            &storage,
            EdgeRecords {
                calls: &[],
                uses: &[],
                refs: &ref_records,
                implements: &[],
                mutates: &[],
                member_of: &[],
                mentions: &[],
                supersedes: &[],
                demonstrates: &[],
                terms: &[],
                cochange: &[],
                test_anchors: &std::collections::HashSet::new(),
            },
        )
        .unwrap();

        let out_a = storage.get_outgoing_edges(ref_a).unwrap();
        assert!(
            out_a.contains(&(in_a.to_string(), EdgeType::RelatesTo)),
            "same-file declaration must win the collision; got {out_a:?}"
        );
        assert!(
            !out_a.iter().any(|(t, _)| t == in_b),
            "must not also link the foreign duplicate; got {out_a:?}"
        );
        // No locality signal: deterministic pick (first in sorted anchor order).
        let out_c = storage.get_outgoing_edges(ref_c).unwrap();
        assert!(
            out_c.contains(&(in_a.to_string(), EdgeType::RelatesTo)),
            "collision without locality resolves deterministically (sorted first); got {out_c:?}"
        );
    }

    /// ADR contract: `<<anchor>>` resolves to the file that DECLARES
    /// `[[anchor]]`. An explicit declaration must beat a same-named heading
    /// SLUG (derived, tier-2) everywhere — even when the heading sorts first.
    #[test]
    fn explicit_anchor_declaration_beats_heading_slug() {
        use aden_core::{Block, Document, EdgeType, NodeType};
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path().to_str().unwrap()).unwrap();
        let mk = |anchor: &str| Document {
            anchor: anchor.into(),
            node_type: NodeType::Module,
            attributes: Default::default(),
            blocks: vec![Block::Paragraph("body".into())],
            source_span: None,
            metadata: None,
            confidence: 1.0,
        };
        // The derived heading slug sorts BEFORE the explicit declaration, and
        // a same-file heading exists too — neither may shadow the declaration.
        let declared = "aden://doc/p/user-guide.adoc#faq";
        let heading_sorts_first = "aden://doc/p/aaa.adoc/h2faq";
        let referrer = "aden://doc/p/aaa.adoc/h2intro"; // same file as the heading!
        for a in [declared, heading_sorts_first, referrer] {
            storage.put_document(&mk(a)).unwrap();
        }
        storage.flush().unwrap();

        let ref_records = vec![(referrer.to_string(), vec!["ref:faq".to_string()])];
        link_store_edges(
            &storage,
            EdgeRecords {
                calls: &[],
                uses: &[],
                refs: &ref_records,
                implements: &[],
                mutates: &[],
                member_of: &[],
                mentions: &[],
                supersedes: &[],
                demonstrates: &[],
                terms: &[],
                cochange: &[],
                test_anchors: &std::collections::HashSet::new(),
            },
        )
        .unwrap();

        let out = storage.get_outgoing_edges(referrer).unwrap();
        assert!(
            out.contains(&(declared.to_string(), EdgeType::RelatesTo)),
            "<<faq>> must resolve to the [[faq]] declaration, not a heading slug; got {out:?}"
        );
        assert!(
            !out.iter()
                .any(|(t, et)| t == heading_sorts_first && *et == EdgeType::RelatesTo),
            "the derived heading slug must not shadow the explicit declaration via RelatesTo; got {out:?}"
        );
    }

    #[test]
    fn doc_heading_sections_gain_file_containment_edges() {
        use aden_core::{Block, Document, EdgeType, NodeType};
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path().to_str().unwrap()).unwrap();
        let mk = |anchor: &str| Document {
            anchor: anchor.into(),
            node_type: NodeType::Module,
            attributes: Default::default(),
            blocks: vec![Block::Paragraph("body".into())],
            source_span: None,
            metadata: None,
            confidence: 1.0,
        };
        let file_hub = "aden://doc/p/guide.adoc/h1guide";
        let section = "aden://doc/p/guide.adoc/h2setup";
        for a in [file_hub, section] {
            storage.put_document(&mk(a)).unwrap();
        }
        storage.flush().unwrap();

        link_store_edges(
            &storage,
            EdgeRecords {
                calls: &[],
                uses: &[],
                refs: &[],
                implements: &[],
                mutates: &[],
                member_of: &[],
                mentions: &[],
                supersedes: &[],
                demonstrates: &[],
                terms: &[],
                cochange: &[],
                test_anchors: &std::collections::HashSet::new(),
            },
        )
        .unwrap();

        let out = storage.get_outgoing_edges(section).unwrap();
        assert!(
            out.contains(&(file_hub.to_string(), EdgeType::PartOf)),
            "heading section must PartOf its file representative; got {out:?}"
        );
        let hub_out = storage.get_outgoing_edges(file_hub).unwrap();
        assert!(
            hub_out.contains(&(section.to_string(), EdgeType::Contains)),
            "file representative must Contains its sections; got {hub_out:?}"
        );
    }

    #[test]
    fn extract_doc_refs_reads_doc_refs_attribute() {
        use aden_core::{Block, Document, NodeType};
        let mut attrs = std::collections::HashMap::new();
        attrs.insert(
            "doc_refs".to_string(),
            "ref:_term_b,ref:_term_a,ref:_term_b".to_string(),
        );
        let doc = Document {
            anchor: "aden://doc/p/x.adoc/h2s".into(),
            node_type: NodeType::Module,
            attributes: attrs,
            // Blocks containing `<<not_extracted>>` must be ignored: extraction
            // happens in the parser (fence/backtick-aware), not here.
            blocks: vec![Block::Paragraph("prose <<not_extracted>>".into())],
            source_span: None,
            metadata: None,
            confidence: 1.0,
        };
        assert_eq!(
            extract_doc_refs(&doc),
            vec!["ref:_term_a".to_string(), "ref:_term_b".to_string()],
            "sorted, deduped, attribute-sourced"
        );
    }

    #[test]
    fn extract_doc_includes_reads_doc_includes_attribute() {
        use aden_core::{Block, Document, NodeType};
        let mut attrs = std::collections::HashMap::new();
        attrs.insert(
            "doc_includes".to_string(),
            "chapter-two.adoc,chapter-one.adoc,chapter-two.adoc".to_string(),
        );
        let doc = Document {
            anchor: "aden://doc/p/master.adoc/h2overview".into(),
            node_type: NodeType::Module,
            attributes: attrs,
            blocks: vec![Block::Paragraph("body".into())],
            source_span: None,
            metadata: None,
            confidence: 1.0,
        };
        assert_eq!(
            extract_doc_includes(&doc),
            vec![
                "chapter-one.adoc".to_string(),
                "chapter-two.adoc".to_string()
            ],
            "sorted, deduped, attribute-sourced"
        );
    }

    #[test]
    fn extract_uses_reads_edge_uses_listings() {
        use aden_core::{Block, Document, NodeType};
        let doc = Document {
            anchor: "x".into(),
            node_type: NodeType::Function,
            attributes: Default::default(),
            blocks: vec![Block::Listing {
                language: None,
                code: "edge::uses[EmittedSymbol]\nedge::uses[DocumentNode]".into(),
            }],
            source_span: None,
            metadata: None,
            confidence: 1.0,
        };
        // sorted + deduped
        assert_eq!(
            extract_uses(&doc),
            vec!["DocumentNode".to_string(), "EmittedSymbol".to_string()]
        );
    }
}
