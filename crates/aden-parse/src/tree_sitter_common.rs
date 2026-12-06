// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later
//!
//! Generic tree-sitter extraction utilities used by all language adapters.
//!
//! Aden supports any language with a tree-sitter grammar. Adding a new
//! language requires ~50 lines: define tree-sitter queries for functions,
//! types, and modules, then wire into `parse_file` via the extension map.

use std::cell::RefCell;
use std::path::Path;

std::thread_local! {
    static TS_PARSER: RefCell<(Option<tree_sitter::Language>, tree_sitter::Parser)> =
        RefCell::new((None, tree_sitter::Parser::new()));
}

/// Parse `source` using a reusable per-thread Tree-sitter parser.
///
/// The `RefCell` borrow is released as soon as `Parser::parse` returns so
/// nested parses during AST inspection cannot trigger a double-borrow panic.
pub(crate) fn parse_with_ts_language(
    language: &tree_sitter::Language,
    source: &str,
) -> std::result::Result<Option<tree_sitter::Tree>, tree_sitter::LanguageError> {
    TS_PARSER.with(|slot| {
        let mut state = slot.borrow_mut();
        let (cached_lang, parser) = &mut *state;
        if cached_lang.as_ref() != Some(language) {
            parser.set_language(language)?;
            *cached_lang = Some(language.clone());
        } else {
            parser.reset();
        }
        Ok(parser.parse(source, None))
    })
}

/// Convert tree-sitter source text from a node.
pub fn node_text<'a>(node: tree_sitter::Node<'a>, source: &'a str) -> &'a str {
    &source[node.start_byte()..node.end_byte()]
}

/// Convert a tree-sitter node to a SourceSpan.
pub fn node_to_span(node: tree_sitter::Node, path: &Path) -> aden_core::SourceSpan {
    let start = node.start_position();
    let end = node.end_position();
    aden_core::SourceSpan {
        file: path.to_string_lossy().to_string(),
        start_line: start.row + 1,
        end_line: end.row + 1,
        start_byte: node.start_byte(),
        end_byte: node.end_byte(),
    }
}

/// Determine visibility from a node that optionally has visibility modifiers.
/// Default implementation: public if no modifier found.
pub fn infer_visibility_default(node: tree_sitter::Node, _source: &str) -> aden_core::Visibility {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        let kind = child.kind();
        if kind.contains("public") || kind == "pub" {
            return aden_core::Visibility::Public;
        }
        if kind.contains("private") || kind == "private" {
            return aden_core::Visibility::Private;
        }
    }
    aden_core::Visibility::Public
}

/// Extract doc comments from preceding sibling nodes.
pub fn extract_doc_comments(node: tree_sitter::Node, source: &str) -> Vec<String> {
    let mut comments = Vec::new();
    let mut current = node.prev_sibling();
    while let Some(sib) = current {
        if sib.kind() == "comment" || sib.kind().ends_with("comment") {
            let text = node_text(sib, source).trim();
            if text.starts_with("///") || text.starts_with("/**") || text.starts_with("##'") {
                comments.push(text.to_string());
            }
        } else {
            break;
        }
        current = sib.prev_sibling();
    }
    comments.reverse();
    comments
}

/// Pull plausible user/library type identifiers out of a type string (e.g.
/// `&HashMap<String, Vec<DocumentNode>>` → `DocumentNode`, `list[Schema]` →
/// `Schema`) so a symbol can be linked to the types it references via `Uses`
/// edges. This is the universal piece every extractor shares: it keeps
/// PascalCase names and skips ubiquitous std/builtin containers and primitives
/// (which rarely resolve to a repo symbol), keeping the store lean. Linking
/// stays language-agnostic — only names that match a stored symbol become edges.
/// The PascalCase convention holds across Rust, Go (exported), TypeScript, Java,
/// C#, Kotlin, and Python classes.
pub fn extract_type_idents(ty: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in ty.char_indices() {
        if ch.is_alphanumeric() || ch == '_' {
            if start.is_none() {
                start = Some(idx);
            }
        } else if let Some(s) = start.take() {
            push_type_ident(&mut out, &ty[s..idx]);
        }
    }
    if let Some(s) = start {
        push_type_ident(&mut out, &ty[s..]);
    }
    out
}

fn push_type_ident(out: &mut Vec<String>, ident: &str) {
    // Types are PascalCase by convention; a lowercase ident is a primitive,
    // keyword, or builtin (`str`, `int`, `usize`, `dyn`, `mut`, …) — skip it.
    if !ident.as_bytes().first().is_some_and(u8::is_ascii_uppercase) {
        return;
    }
    if matches!(
        ident,
        "String"
            | "Vec"
            | "Option"
            | "Result"
            | "Box"
            | "Rc"
            | "Arc"
            | "HashMap"
            | "HashSet"
            | "BTreeMap"
            | "BTreeSet"
            | "Cow"
            | "Path"
            | "PathBuf"
            | "Self"
            | "Ok"
            | "Err"
            | "Some"
            | "None"
            | "VecDeque"
            | "Cell"
            | "RefCell"
            | "Mutex"
            | "RwLock"
            | "Duration"
            | "Instant"
            | "List"
            | "Dict"
            | "Set"
            | "Map"
            | "Tuple"
            | "Any"
            | "Optional"
            | "Union"
            | "Array"
            | "Object"
            | "Promise"
            | "Number"
            | "Boolean"
            | "Void"
            | "Sequence"
            | "Iterable"
            | "Iterator"
            | "Callable"
            | "Type"
            | "True"
            | "False"
    ) {
        return;
    }
    if !out.iter().any(|x| x == ident) {
        out.push(ident.to_string());
    }
}
