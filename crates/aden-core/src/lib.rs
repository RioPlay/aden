// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later
//! Universal schema for the Aden referential context compiler.
//!
//! This crate defines the knowledge graph types used across all other crates.
//! It has no dependencies on parsing or emission logic.

pub mod contract;
pub mod filter;
pub mod lock;
pub mod overlay;
pub mod receipt;
pub mod source;

pub mod staging;
pub mod symbol;

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

/// Compute a stable non-cryptographic hash for change-detection.
pub fn stable_hash(bytes: &[u8]) -> String {
    let mut hasher = fnv::FnvHasher::default();
    bytes.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Compute a `stable_hash` of source text with line endings normalized to LF.
///
/// Source `source_hash` values are written at gen time and re-checked at heal/
/// check time. Without normalization a file checked out with CRLF on Windows
/// hashes differently from the same LF file on Linux, producing spurious
/// `StaleHash` drift on every Windows checkout. Both the writer
/// (`build_code_attributes`) and the reader (heal `Scanner`) MUST route source
/// text through this function so the hashes agree across platforms.
pub fn hash_source(text: &str) -> String {
    let Some(first_cr) = text.find('\r') else {
        return stable_hash(text.as_bytes());
    };
    let mut normalized = text.replace("\r\n", "\n").into_bytes();
    // Collapsing CRLF preserves every byte before the first CR.
    for byte in &mut normalized[first_cr..] {
        if *byte == b'\r' {
            *byte = b'\n';
        }
    }
    stable_hash(&normalized)
}

/// Current UTC time formatted as RFC 3339 (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn rfc3339_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock must be after epoch")
        .as_secs();
    rfc3339_from_secs(secs)
}

fn rfc3339_from_secs(secs: u64) -> String {
    let seconds_in_day = (secs % 86400) as u32;
    let hour = seconds_in_day / 3600;
    let minute = (seconds_in_day % 3600) / 60;
    let second = seconds_in_day % 60;
    let (year, month, day) = days_to_ymd(secs / 86400);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year, month, day, hour, minute, second
    )
}

fn days_to_ymd(mut days: u64) -> (u32, u32, u32) {
    // Algorithm from https://howardhinnant.github.io/date_algorithms.html
    days += 719468; // shift epoch from 1970-01-01 to 0000-03-01
    let era = days / 146097;
    let day_of_era = days % 146097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36524 - day_of_era / 146096) / 365;
    let mut y = (year_of_era + era * 400) as i64;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let d = day_of_year - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    (y as u32, m as u32, d as u32)
}

/// Unified error type for the Aden ecosystem.
#[derive(Debug, thiserror::Error, Serialize, Clone)]
pub enum Error {
    #[error("invalid anchor: {0}")]
    InvalidAnchor(String),
    #[error("missing mandatory attribute: {0}")]
    MissingAttribute(String),
    #[error("edge reference unresolved: {0} -> {1}")]
    UnresolvedEdge(String, String),
    #[error("IO error: {0}")]
    Io(String),
    #[error("parse error: {0}")]
    Parse(String),
    #[error("unsupported language: {0}")]
    UnsupportedLanguage(String),
    #[error("generic: {0}")]
    Generic(String),
}

/// Result alias for aden-core operations.
pub type Result<T> = std::result::Result<T, Error>;

/// File location within source text: 1-based line range, 0-based byte offsets.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SourceSpan {
    /// Absolute path to the source file.
    pub file: String,
    /// 1-based start line (inclusive).
    pub start_line: usize,
    /// 1-based end line (inclusive). May equal `start_line` for single-line spans.
    pub end_line: usize,
    /// 0-based start byte offset in the file.
    pub start_byte: usize,
    /// 0-based end byte offset (exclusive).
    pub end_byte: usize,
}

impl SourceSpan {
    /// Build a `:start_line:` / `:end_line:` attribute pair for emission.
    pub fn to_attributes(&self) -> HashMap<String, String> {
        let mut attrs = HashMap::new();
        attrs.insert("source_file".to_string(), self.file.clone());
        attrs.insert("start_line".to_string(), self.start_line.to_string());
        attrs.insert("end_line".to_string(), self.end_line.to_string());
        attrs
    }

    /// Parse back from attributes emitted by `to_attributes`.
    pub fn from_attributes(attrs: &HashMap<String, String>) -> Option<Self> {
        let file = attrs.get("source_file")?.clone();
        let start_line = attrs.get("start_line")?.parse().ok()?;
        let end_line = attrs.get("end_line")?.parse().ok()?;
        let start_byte = attrs
            .get("start_byte")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let end_byte = attrs
            .get("end_byte")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        Some(Self {
            file,
            start_line,
            end_line,
            start_byte,
            end_byte,
        })
    }

    /// Human-readable location string: `file.rs:42` or `file.rs:42–45`.
    pub fn display_location(&self) -> String {
        if self.start_line == self.end_line {
            format!("{}:{}", self.file, self.start_line)
        } else {
            format!("{}:{}–{}", self.file, self.start_line, self.end_line)
        }
    }
}

/// A node in the Aden knowledge graph.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Document {
    /// Globally unique anchor. Must match `^[a-z0-9_-]+$`.
    pub anchor: String,
    /// Semantic node type.
    pub node_type: NodeType,
    /// AsciiDoc-style `:key: value` metadata.
    pub attributes: HashMap<String, String>,
    /// Content blocks.
    pub blocks: Vec<Block>,
    /// Optional precise source location for this document.
    pub source_span: Option<SourceSpan>,
    /// Document-level metadata.
    pub metadata: Option<DocumentMetadata>,
    /// Confidence in this document's claims (0.0-1.0).
    pub confidence: f64,
}

/// Document-level metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct DocumentMetadata {
    pub author: Option<String>,
    pub email: Option<String>,
    pub revision: Option<String>,
    pub version: Option<String>,
    pub date: Option<String>,
    pub copyright: Option<String>,
    pub license: Option<String>,
}

impl Document {
    /// Merge source-span attributes into the attribute map.
    pub fn with_span(mut self, span: &SourceSpan) -> Self {
        for (k, v) in span.to_attributes() {
            self.attributes.insert(k, v);
        }
        self.source_span = Some(span.clone());
        self
    }

    /// Strip/redact sensitive attributes according to profile.
    pub fn sanitize(&mut self, config: &AdenConfig) {
        if config.profile.mode == ProfileMode::Internal {
            return;
        }
        for key in &config.profile.redact_fields {
            if self.attributes.contains_key(key) {
                self.attributes
                    .insert(key.clone(), "[REDACTED]".to_string());
            }
        }
    }

    /// Mark as self-reference if source path matches any pattern in config.
    /// Self-references get low confidence (0.1) to prevent self-bias.
    pub fn mark_self_reference(&mut self, config: &AdenConfig) {
        let source_file = match self.attributes.get("source_file") {
            Some(s) => s,
            None => return,
        };
        let is_self = config
            .profile
            .self_reference_patterns
            .iter()
            .any(|pattern| source_file.contains(pattern));
        if is_self {
            self.confidence = 0.1;
        }
    }
}

/// Runtime profile for Aden: controls what is emitted vs redacted.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub enum ProfileMode {
    /// Internal development — full fidelity, all contracts visible.
    #[default]
    Internal,
    /// Public-facing — sensitive fields redacted, private contracts hidden.
    Public,
}

impl std::str::FromStr for ProfileMode {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "internal" | "dev" | "developer" => Ok(ProfileMode::Internal),
            "public" | "open" | "external" => Ok(ProfileMode::Public),
            _ => Err(format!(
                "Unknown profile mode: {} (expected: internal, public)",
                s
            )),
        }
    }
}

/// Aden configuration loaded from `aden.toml`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AdenConfig {
    /// Profile controls redaction and private-directory visibility.
    #[serde(default)]
    pub profile: ProfileConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileConfig {
    pub mode: ProfileMode,
    /// Attribute keys to redact when mode == Public.
    #[serde(default = "default_redact_fields")]
    pub redact_fields: Vec<String>,
    /// Directories that are only visible in Internal mode.
    #[serde(default = "default_private_dirs")]
    pub private_dirs: Vec<String>,
    /// Document anchor patterns that are private (proposals, not implementation).
    /// ADRs, retrospectives, kickoffs, research notes are proposals - not reality.
    #[serde(default = "default_private_patterns")]
    pub private_patterns: Vec<String>,
    /// Patterns for the tool's own files. Documents matching these get low confidence (0.1)
    /// to prevent self-bias when the tool is used as a general-purpose knowledge compiler.
    #[serde(default = "default_self_reference_patterns")]
    pub self_reference_patterns: Vec<String>,
}

impl Default for ProfileConfig {
    fn default() -> Self {
        Self {
            mode: ProfileMode::default(),
            redact_fields: default_redact_fields(),
            private_dirs: default_private_dirs(),
            private_patterns: default_private_patterns(),
            self_reference_patterns: default_self_reference_patterns(),
        }
    }
}

fn default_private_patterns() -> Vec<String> {
    vec![
        "adr-*".to_string(),      // Architecture Decision Records
        "retro-*".to_string(),    // Incident retrospectives
        "kickoff-*".to_string(),  // Project kickoffs
        "research-*".to_string(), // Research notes
        "design-*".to_string(),   // Pre-implementation designs
    ]
}

fn default_self_reference_patterns() -> Vec<String> {
    vec![
        ".aden/contracts/".to_string(),
        ".aden/proposals/".to_string(),
        ".agent/".to_string(),
    ]
}

fn default_redact_fields() -> Vec<String> {
    vec![
        "source_file".to_string(),
        "author_email".to_string(),
        "author".to_string(),
        "commit".to_string(),
        "internal_url".to_string(),
    ]
}

fn default_private_dirs() -> Vec<String> {
    vec![
        ".aden/private".to_string(),
        ".ci".to_string(),
        "tools/internal".to_string(),
    ]
}

impl AdenConfig {
    /// Load `aden.toml` from the given directory, or return defaults if absent.
    pub fn load(dir: &std::path::Path) -> Self {
        let path = dir.join("aden.toml");
        if path.exists()
            && let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(config) = toml::from_str::<AdenConfig>(&text)
        {
            return config;
        }
        Self::default()
    }

    /// Is the given path inside a private directory?
    pub fn is_private(&self, path: &std::path::Path) -> bool {
        if self.profile.mode == ProfileMode::Internal {
            return false;
        }
        let path_str = path.to_string_lossy();
        // Check private directories
        if self
            .profile
            .private_dirs
            .iter()
            .any(|d| path_str.contains(d))
        {
            return true;
        }
        // Check private patterns (ADRs, retros, kickoffs, etc.)
        // These are proposals, not implementation - don't leak to public
        for pattern in &self.profile.private_patterns {
            if glob_match(&path_str, pattern) {
                return true;
            }
        }
        false
    }

    /// Is this anchor a private pattern (ADR, retro, etc.)?
    pub fn is_private_anchor(&self, anchor: &str) -> bool {
        if self.profile.mode == ProfileMode::Internal {
            return false;
        }
        for pattern in &self.profile.private_patterns {
            if glob_match(anchor, pattern) {
                return true;
            }
        }
        false
    }
}

/// Match a whole string with `*` standing for zero or more characters.
/// All other characters, including path separators and `?`, are literal.
pub fn glob_match(text: &str, pattern: &str) -> bool {
    let Some((prefix, remainder)) = pattern.split_once('*') else {
        return text == pattern;
    };
    let Some(mut rest) = text.strip_prefix(prefix) else {
        return false;
    };
    let mut parts = remainder.rsplitn(2, '*');
    let suffix = parts.next().unwrap_or_default();
    let Some(middle_text) = rest.strip_suffix(suffix) else {
        return false;
    };
    rest = middle_text;
    if let Some(middle) = parts.next() {
        for part in middle.split('*').filter(|part| !part.is_empty()) {
            let Some(pos) = rest.find(part) else {
                return false;
            };
            rest = &rest[pos + part.len()..];
        }
    }
    true
}

#[cfg(test)]
mod wildcard_tests {
    use super::*;

    #[test]
    fn wildcard_matching_handles_repetition_and_nonoverlapping_literals() {
        for (text, pattern, expected) in [
            ("", "", true),
            ("", "**", true),
            ("abc", "", false),
            ("abc", "a**c", true),
            ("foo::bar::bar", "*::bar", true),
            ("ababa", "a*ba", true),
            ("aba", "aba*aba", false),
            ("abc", "*b*b*", false),
            ("abc", "a?c", false),
            ("é/秘密/秘密", "é*秘密", true),
        ] {
            assert_eq!(
                glob_match(text, pattern),
                expected,
                "{text:?} / {pattern:?}"
            );
        }
    }

    #[test]
    fn private_patterns_support_multiple_wildcards() {
        let mut config = AdenConfig::default();
        config.profile.mode = ProfileMode::Public;
        config.profile.private_patterns = vec!["*private*notes*".to_string()];
        assert!(config.is_private(std::path::Path::new("docs/private/team/notes.adoc")));
        assert!(config.is_private_anchor("aden://doc/private/team/notes"));
        assert!(!config.is_private_anchor("aden://doc/public/notes"));
    }
}

/// The kind of node a Document represents.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub enum NodeType {
    #[default]
    Module,
    Function,
    Type,
    Script,
    Adr,
    Runbook,
    Plan,
    Context,
    Manifest,
    Spec,
    Note,
    /// A glossary term (`aden://term/<project>/<slug>`): the definition of a
    /// concept, extracted from glossary description lists (Wave 2 remainder).
    Term,
}

/// A content block inside a Document.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Block {
    Table(Table),
    Paragraph(String),
    Listing {
        language: Option<String>,
        code: String,
    },
    Admonition {
        kind: AdmonitionKind,
        text: String,
    },
    DescriptionList(Vec<(String, String)>),
    Checklist(Vec<ChecklistItem>),
    /// A block that requires human/AI completion before the contract is valid.
    /// The required_fields indicate what needs to be filled in.
    /// When this block has empty content, it signals the contract needs completion.
    Incomplete {
        required_fields: Vec<String>,
        hint: String,
    },
}

/// A checklist item.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChecklistItem {
    pub checked: bool,
    pub text: String,
}

/// Kinds of admonition blocks.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum AdmonitionKind {
    Note,
    Tip,
    Warning,
    Important,
    Caution,
}

/// A table block with optional header row.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Table {
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

/// Visibility qualifier.
///
/// Language-neutral: `Internal` covers Rust's `pub(crate)`, Java's package-private, etc.
/// `Restricted` covers Rust's `pub(super)`, C#'s `protected internal`, etc.
///
/// Serde wire names are stable: `Internal` serialises as `"Crate"` and `Restricted` as
/// `"Super"` to preserve backward compatibility with any previously stored documents.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Visibility {
    Public,
    #[serde(rename = "Crate")]
    Internal,
    Private,
    #[serde(rename = "Super")]
    Restricted,
}

/// A single parameter (function/method argument).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Parameter {
    pub name: String,
    pub ty: String,
    pub default_value: Option<String>,
}

/// Field inside a struct or enum variant.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FieldDef {
    pub name: String,
    pub ty: String,
    pub visibility: Visibility,
}

/// Semantic contract describing invariants, side effects, and error behavior.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Contract {
    pub name: String,
    pub invariants: Vec<String>,
    pub side_effects: Vec<String>,
    pub error_conditions: Vec<String>,
}

/// Typed edge between two Documents, optionally carrying a call-site location.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Edge {
    pub source_anchor: String,
    pub target_anchor: String,
    pub edge_type: EdgeType,
    /// Optional precise source location where this edge originates (e.g. a call site).
    pub source_span: Option<SourceSpan>,
}

/// Strict enumeration of edge types.
/// Code edges: structural relationships in source code.
/// Semantic edges: conceptual relationships (brain-like networks).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum EdgeType {
    // === Code Edges (structural) ===
    Uses,
    /// Inverse of Uses: target is pointed to by source.
    UsedBy,
    Implements,
    /// Class-level inheritance: `class Child extends Parent` in Java/TypeScript.
    /// Kept distinct from `Implements` (interface satisfaction) so inheritance
    /// hierarchies and interface contracts can be queried independently.
    /// Python class bases stay `Implements` — no syntactic distinction there.
    Extends,
    /// Module-level import/use declaration. Distinct from `Uses` so that
    /// circular-import analysis and unused-import analysis can operate without
    /// false positives from non-import `Uses` edges.
    Imports,
    Tests,
    Documents,
    /// Structural containment (a module CONTAINS its symbols; the project CONTAINS
    /// its modules). Kept distinct from `Documents` (which is prose→code) so the
    /// documentation signal isn't diluted by membership. The inverse is `PartOf`.
    Contains,
    Constrains,
    Justifies,
    Invokes,
    Requires,
    Mutates,
    Calls,
    Supersedes,
    Amends,
    Verifies,
    /// A doc code listing references a symbol (listing DEMONSTRATES code) —
    /// the "show me a working example of X" edge. Wave 2: resolved through
    /// the same name index as call sites, only for unambiguous names.
    Demonstrates,
    /// Unmarked prose names a symbol (doc MENTIONS code). Deliberately weaker
    /// than `Documents`, which stays reserved for intentional contracts so the
    /// documentation signal is not diluted (Wave 2; same reasoning as the
    /// 0.2.0 `Contains` split).
    Mentions,
    /// A glossary entry defines a term (doc section DEFINES-TERM term node).
    /// Wave 2 remainder: emitted only inside glossary-titled sections or
    /// glossary-titled documents, so ordinary description lists stay prose.
    DefinesTerm,
    // === Semantic Edges (conceptual/brain-like) ===
    /// Inheritance/subsumption (dog IS-A animal)
    IsA,
    /// Structural composition (wheel PART-OF car)
    PartOf,
    /// General relatedness (bidirectional feel)
    RelatesTo,
    /// Analogical relationship (similarTo)
    SimilarTo,
    /// Direct causation (cause EFFECT)
    Causes,
    /// Logical entailment (premise IMPLIES conclusion)
    Implies,
    /// Alternate naming (synonym)
    SynonymOf,
    /// Opposite concept (antonym)
    AntonymOf,
    /// Hebbian co-activation (frequently co-occur)
    AssociatedWith,
    /// Learning sequence (must-know before)
    PrerequisiteFor,
    /// Provides explanation for
    Explains,
    /// Deterministic equivalence (May IS-EQUIVALENT-TO 5, midnight IS-EQUIVALENT-TO 00:00)
    IsEquivalentTo,
}

/// Semantic layer an [`EdgeType`] belongs to, allowing structural containment,
/// test coverage, prose/ADR links, and git co-change to be separated cleanly from
/// code dependency edges in community detection, sizing, and viewers.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum EdgeLayer {
    CodeDeps,
    Structure,
    Tests,
    Docs,
    Cochange,
}

impl EdgeLayer {
    /// Short canonical identifier shared across CLI/JSON/viewer layers.
    pub fn as_str(&self) -> &'static str {
        match self {
            EdgeLayer::CodeDeps => "code",
            EdgeLayer::Structure => "structure",
            EdgeLayer::Tests => "tests",
            EdgeLayer::Docs => "docs",
            EdgeLayer::Cochange => "cochange",
        }
    }
}

impl EdgeType {
    /// Every variant, in declaration order — THE canonical list. Anything that
    /// enumerates edge types (the store load path, censuses, filters) must use
    /// this instead of a hand-written copy: a local list silently drops every
    /// edge of a type it forgot (Wave 2's `Mentions`/`Demonstrates` were
    /// written to the store but never loaded, because the graph bridge kept
    /// its own list). The exhaustive `match` in `aden-graph`'s `GraphEdge`
    /// impl breaks the build when a variant is added, and its fix points
    /// here; `all_variants_listed_in_all` asserts the two stay in sync.
    pub const ALL: [EdgeType; 32] = [
        EdgeType::Uses,
        EdgeType::UsedBy,
        EdgeType::Implements,
        EdgeType::Extends,
        EdgeType::Imports,
        EdgeType::Tests,
        EdgeType::Documents,
        EdgeType::Contains,
        EdgeType::Constrains,
        EdgeType::Justifies,
        EdgeType::Invokes,
        EdgeType::Requires,
        EdgeType::Mutates,
        EdgeType::Calls,
        EdgeType::Supersedes,
        EdgeType::Amends,
        EdgeType::Verifies,
        EdgeType::Demonstrates,
        EdgeType::Mentions,
        EdgeType::DefinesTerm,
        EdgeType::IsA,
        EdgeType::PartOf,
        EdgeType::RelatesTo,
        EdgeType::SimilarTo,
        EdgeType::Causes,
        EdgeType::Implies,
        EdgeType::SynonymOf,
        EdgeType::AntonymOf,
        EdgeType::AssociatedWith,
        EdgeType::PrerequisiteFor,
        EdgeType::Explains,
        EdgeType::IsEquivalentTo,
    ];

    /// Returns true if this is a semantic (conceptual) edge type.
    pub fn is_semantic(&self) -> bool {
        matches!(
            self,
            EdgeType::IsA
                | EdgeType::PartOf
                | EdgeType::Mentions
                | EdgeType::RelatesTo
                | EdgeType::SimilarTo
                | EdgeType::Causes
                | EdgeType::Implies
                | EdgeType::SynonymOf
                | EdgeType::AntonymOf
                | EdgeType::AssociatedWith
                | EdgeType::PrerequisiteFor
                | EdgeType::Explains
                | EdgeType::IsEquivalentTo
        )
    }

    /// Returns true if this is a code (structural) edge type.
    pub fn is_code(&self) -> bool {
        !self.is_semantic()
    }

    /// Canonical edge layer used to separate code dependencies from structural
    /// hubs, tests, documentation links, and git co-change signals.
    pub fn layer(&self) -> EdgeLayer {
        match self {
            EdgeType::Calls
            | EdgeType::Uses
            | EdgeType::UsedBy
            | EdgeType::Implements
            | EdgeType::Extends
            | EdgeType::Imports
            | EdgeType::Invokes
            | EdgeType::Mutates
            | EdgeType::Requires => EdgeLayer::CodeDeps,
            EdgeType::Contains | EdgeType::PartOf | EdgeType::IsA => EdgeLayer::Structure,
            EdgeType::Tests | EdgeType::Verifies => EdgeLayer::Tests,
            EdgeType::AssociatedWith => EdgeLayer::Cochange,
            EdgeType::Documents
            | EdgeType::Demonstrates
            | EdgeType::Mentions
            | EdgeType::DefinesTerm
            | EdgeType::Constrains
            | EdgeType::Justifies
            | EdgeType::Supersedes
            | EdgeType::Amends
            | EdgeType::Explains
            | EdgeType::RelatesTo
            | EdgeType::SimilarTo
            | EdgeType::Causes
            | EdgeType::Implies
            | EdgeType::SynonymOf
            | EdgeType::AntonymOf
            | EdgeType::PrerequisiteFor
            | EdgeType::IsEquivalentTo => EdgeLayer::Docs,
        }
    }

    /// True for static code dependency edges (`Calls`, `Uses`, `Implements`, etc.).
    pub fn is_code_dependency(&self) -> bool {
        self.layer() == EdgeLayer::CodeDeps
    }

    /// Returns true if this edge was *inferred* from embeddings (semantic
    /// similarity) rather than authored in source/markup or parsed from
    /// structure. Currently only `SimilarTo` (derived by the dense similarity
    /// pass). Distinct from [`is_semantic`](Self::is_semantic): authored
    /// conceptual edges like `Mentions`, `IsA`, and `PartOf` are semantic but NOT
    /// inferred. Used to flag derived relatedness in query provenance output.
    pub fn is_inferred(&self) -> bool {
        matches!(self, EdgeType::SimilarTo)
    }

    /// Weight for spreading activation (0.0-1.0).
    pub fn activation_weight(&self) -> f64 {
        match self {
            EdgeType::IsA => 1.0,
            EdgeType::PartOf => 0.9,
            EdgeType::Causes => 0.9,
            EdgeType::SimilarTo => 0.7,
            EdgeType::PrerequisiteFor => 0.7,
            EdgeType::Implies => 0.7,
            EdgeType::RelatesTo => 0.5,
            EdgeType::AssociatedWith => 0.5,
            EdgeType::Explains => 0.5,
            EdgeType::IsEquivalentTo => 0.95,
            EdgeType::SynonymOf => 0.8,
            EdgeType::AntonymOf => 0.4,
            // Code edges get medium weight in semantic context
            EdgeType::Uses => 0.8,
            EdgeType::UsedBy => 0.8,
            EdgeType::Calls => 0.8,
            EdgeType::Implements => 0.8,
            // Inheritance is as structurally strong as interface satisfaction.
            EdgeType::Extends => 0.8,
            // Import edges are navigation-weight, not semantic activation.
            EdgeType::Imports => 0.6,
            EdgeType::Tests => 0.6,
            EdgeType::Verifies => 0.6,
            EdgeType::Documents => 0.5,
            EdgeType::Demonstrates => 0.5,
            // Weaker than Documents/RelatesTo: an unmarked prose mention is a
            // hint, not a contract.
            EdgeType::Mentions => 0.3,
            // Definitional: a glossary entry is authored intent, like Documents.
            EdgeType::DefinesTerm => 0.6,
            // Containment inherits the forward edges' prior weight (they were
            // `Documents` before the split) so traversal behaviour is unchanged.
            EdgeType::Contains => 0.5,
            EdgeType::Constrains => 0.7,
            EdgeType::Justifies => 0.5,
            EdgeType::Invokes => 0.7,
            EdgeType::Requires => 0.6,
            EdgeType::Mutates => 0.6,
            EdgeType::Supersedes => 0.5,
            EdgeType::Amends => 0.5,
        }
    }
}

// ── Accreditation ────────────────────────────────────────

/// Third-party dependency and its license metadata.
/// Used by `aden licenses` to generate attribution.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LicenseInfo {
    pub name: String,
    pub version: String,
    pub license: Option<String>,
    pub repository: Option<String>,
    pub authors: Option<String>,
}

/// A machine-readable notice of all third-party dependencies.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ThirdPartyNotice {
    pub top_level: Vec<LicenseInfo>,
    pub transitive: Vec<LicenseInfo>,
}

impl ThirdPartyNotice {
    /// Render as Markdown — suitable for `NOTICE.md` or `THIRDPARTY.md`.
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str("# Third-Party Dependencies\n\n");
        out.push_str("This project uses the following open-source packages.\n");
        out.push_str("Generated by `aden licenses`.\n\n");

        if !self.top_level.is_empty() {
            out.push_str("## Direct Dependencies\n\n");
            out.push_str("| Package | Version | License |\n");
            out.push_str("|---------|---------|---------|\n");
            for dep in &self.top_level {
                let lic = dep.license.as_deref().unwrap_or("Unknown");
                out.push_str(&format!("| {} | {} | {} |\n", dep.name, dep.version, lic));
            }
            out.push('\n');
        }

        if !self.transitive.is_empty() {
            out.push_str("## Transitive Dependencies (selected)\n\n");
            out.push_str("| Package | Version | License |\n");
            out.push_str("|---------|---------|---------|\n");
            for dep in &self.transitive {
                let lic = dep.license.as_deref().unwrap_or("Unknown");
                out.push_str(&format!("| {} | {} | {} |\n", dep.name, dep.version, lic));
            }
            out.push('\n');
        }

        out.push_str("## License Notices\n\n");
        out.push_str("For full transitive dependency details, see `Cargo.lock`.\n");
        out.push_str("License texts are available in the respective package repositories.\n\n");
        out.push_str("---\n");
        out.push_str("Generated by Aden.\n");
        out
    }
}

#[cfg(test)]
mod crlf_tests {
    use super::*;

    #[test]
    fn hash_source_is_line_ending_agnostic() {
        // The same logical content with LF, CRLF, and CR must hash identically,
        // so a Windows CRLF checkout does not falsely drift against an LF contract.
        let lf = "fn main() {\n    let x = 1;\n}\n";
        let crlf = "fn main() {\r\n    let x = 1;\r\n}\r\n";
        let cr = "fn main() {\r    let x = 1;\r}\r";
        assert_eq!(hash_source(lf), hash_source(crlf));
        assert_eq!(hash_source(lf), hash_source(cr));
    }

    #[test]
    fn hash_source_still_detects_real_changes() {
        assert_ne!(hash_source("fn a() {}"), hash_source("fn b() {}"));
    }
}

#[cfg(test)]
mod edge_type_tests {
    use super::EdgeType;

    /// `EdgeType::ALL` must be duplicate-free. (Completeness is enforced at
    /// compile time: the exhaustive `kind()` match in `aden-graph` breaks the
    /// build when a variant is added, and the fix path includes extending
    /// `ALL` — see the const's doc.)
    #[test]
    fn all_is_duplicate_free() {
        let mut seen = std::collections::HashSet::new();
        for e in EdgeType::ALL {
            assert!(
                seen.insert(format!("{e:?}")),
                "duplicate {e:?} in EdgeType::ALL"
            );
        }
        assert_eq!(seen.len(), EdgeType::ALL.len());
    }

    /// `EdgeType::ALL` must contain exactly 32 variants (30 original + Extends + Imports).
    #[test]
    fn all_has_expected_count() {
        assert_eq!(
            EdgeType::ALL.len(),
            32,
            "expected 32 variants in EdgeType::ALL"
        );
    }

    /// `Extends` and `Imports` must be present in `ALL`.
    #[test]
    fn extends_and_imports_in_all() {
        assert!(
            EdgeType::ALL.contains(&EdgeType::Extends),
            "EdgeType::Extends must be in ALL"
        );
        assert!(
            EdgeType::ALL.contains(&EdgeType::Imports),
            "EdgeType::Imports must be in ALL"
        );
    }

    /// `Extends` and `Imports` are code edges (not semantic).
    #[test]
    fn extends_imports_are_code_edges() {
        assert!(
            EdgeType::Extends.is_code(),
            "EdgeType::Extends must be a code edge"
        );
        assert!(
            EdgeType::Imports.is_code(),
            "EdgeType::Imports must be a code edge"
        );
    }

    #[test]
    fn all_edge_types_map_to_expected_layers() {
        use super::EdgeLayer;
        for et in EdgeType::ALL {
            let layer = et.layer();
            assert!(!layer.as_str().is_empty());
            assert_eq!(et.is_code_dependency(), layer == EdgeLayer::CodeDeps);
        }
        assert_eq!(EdgeType::Calls.layer(), EdgeLayer::CodeDeps);
        assert_eq!(EdgeType::Contains.layer(), EdgeLayer::Structure);
        assert_eq!(EdgeType::Tests.layer(), EdgeLayer::Tests);
        assert_eq!(EdgeType::AssociatedWith.layer(), EdgeLayer::Cochange);
        assert_eq!(EdgeType::Documents.layer(), EdgeLayer::Docs);
    }
}
