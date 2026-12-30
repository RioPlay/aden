// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use aden_graph::Direction;
use aden_graph::cache::GraphReadSession;

use super::analysis::augment as augment_read_json;
use crate::types::{AnchorPattern, QueryIntent};
use crate::util::{
    find_project_root, fmt_score, load_or_build_index, node_to_json, parse_single_edge_type,
    perform_check, query_index, query_relevance_confidence, valid_edge_types,
};
#[cfg(feature = "watch")]
use crate::util::{sanitize_anchor, sanitize_source_file};
use aden_index::SearchResult;

#[path = "query_operation.rs"]
mod query_operation;

/// Words too common in natural-language questions to be treated as symbol names.
/// "include", "output", "context", "decide" would match struct/function names
/// spuriously in many codebases.
const SYMBOL_STOP_WORDS: &[&str] = &[
    // question words
    "how", "what", "why", "when", "where", "which", "does", "do", "did", "is", "are", "was", "were",
    "will", "would", "can", "could", "should", // connectives
    "the", "an", "in", "to", "of", "and", "or", "not", "that", "this", "with", "for", "from",
    "into", "on", "by", "at", "its", "it", "a",
    // common verbs that collide with symbol names in many codebases
    "include", "output", "input", "get", "set", "new", "add", "find", "build", "make", "run", "use",
    "put", "take", "call", "handle", "process", "check", "update", "create", "delete", "remove",
    "read", "write", "send", "receive", "parse", "emit", "render", "load", "save", "open", "close",
    "start", "stop", "init", "reset", "fetch", "log", "print", "format", "encode", "decode",
    "next", "map", "list", "count",
    // generic nouns that are often symbol names *and* common English words
    "context", "result", "error", "data", "value", "node", "graph", "block", "item", "type", "name",
    "path", "file", "line", "text", "token", "key", "time", "index", "state", "kind", "source",
    "target", "mode", "level",
];

/// Deterministically decompose a multi-part question into evidence-role search
/// queries. This is intentionally lexical: routing never depends on an LLM.
fn evidence_facet_queries(question: &str) -> Vec<String> {
    let lower = question.to_lowercase();
    let repeated_interrogative = ["how", "what", "which", "where", "who", "when", "why"]
        .iter()
        .any(|word| lower.contains(&format!(" and {word} ")));
    if !lower.contains(',') && !repeated_interrogative {
        return Vec::new();
    }
    let normalized = lower.replace(" and ", "|").replace(',', "|");
    let facets: Vec<String> = normalized
        .split('|')
        .filter_map(|facet| {
            let terms: BTreeSet<String> = facet
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .filter(|word| word.len() >= 3 && !SYMBOL_STOP_WORDS.contains(word))
                .map(str::to_string)
                .collect();
            (terms.len() >= 3).then(|| terms.into_iter().collect::<Vec<_>>().join(" "))
        })
        .collect();
    if (2..=3).contains(&facets.len()) {
        facets
    } else {
        Vec::new()
    }
}

/// Bound source I/O before allocation, including when a stale graph names a
/// file that has since grown. Callers enforce the repository boundary.
fn read_bounded_evidence_source(target: &Path) -> Option<String> {
    use std::io::Read;
    const LIMIT: u64 = 16 * 1024 * 1024;
    let metadata = std::fs::metadata(target).ok()?;
    if !metadata.is_file() || metadata.len() > LIMIT {
        return None;
    }
    let source = std::fs::File::open(target).ok()?;
    let metadata = source.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > LIMIT {
        return None;
    }
    let mut bytes = Vec::new();
    source.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > LIMIT {
        return None;
    }
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod bounded_evidence_source_tests {
    use super::read_bounded_evidence_source;

    #[test]
    fn rejects_oversized_nonregular_and_invalid_utf8_sources() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.rs");
        std::fs::write(&path, "fn sample() {}\n").unwrap();
        assert_eq!(
            read_bounded_evidence_source(&path).as_deref(),
            Some("fn sample() {}\n")
        );
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(16 * 1024 * 1024 + 1).unwrap();
        drop(file);
        assert!(read_bounded_evidence_source(&path).is_none());
        assert!(read_bounded_evidence_source(dir.path()).is_none());
        std::fs::write(&path, [0xff]).unwrap();
        assert!(read_bounded_evidence_source(&path).is_none());
    }
}

/// High-risk boundary questions need failure-path evidence even when phrased
/// as one intent. The exact/pinned-symbol gate lives at the call site; this
/// lexical predicate only classifies the question and never chooses a target.
fn asks_for_risk_boundary_evidence(question: &str) -> bool {
    let words: Vec<String> = question
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|word| !word.contains('_'))
        .map(str::to_ascii_lowercase)
        .collect();
    let risk = words.iter().any(|word| {
        matches!(
            word.as_str(),
            "security"
                | "safety"
                | "isolation"
                | "risk"
                | "risks"
                | "boundary"
                | "boundaries"
                | "failure"
                | "failures"
        )
    });
    let relationship = words.iter().any(|word| {
        matches!(
            word.as_str(),
            "boundary"
                | "boundaries"
                | "enforce"
                | "enforces"
                | "protect"
                | "protects"
                | "guard"
                | "guards"
                | "control"
                | "controls"
                | "handle"
                | "handles"
                | "failure"
                | "failures"
                | "risk"
                | "risks"
        )
    });
    risk && relationship
}

/// Reusable evidence roles for a safety boundary. Terms are intentionally
/// language- and repository-neutral; graph reachability supplies the scope.
const RISK_BOUNDARY_ROLES: &[(&str, &[&str])] = &[
    (
        "validation",
        &[
            "confine",
            "validat",
            "permission",
            "authoriz",
            "workspace",
            "reject",
        ],
    ),
    (
        "environment",
        &[
            "env_clear",
            "allowlist",
            "allowed_env",
            "environment",
            "inherit",
        ],
    ),
    (
        "cleanup",
        &[
            "kill_on_drop",
            "timeout",
            "deadline",
            "terminate",
            "cancel",
            "cleanup",
        ],
    ),
    (
        "error handling",
        &[
            "redact",
            "backtrace",
            "sanitiz",
            "sensitive",
            "disclosure",
            "leak",
        ],
    ),
];

#[derive(Clone, Debug, Eq, PartialEq)]
struct RiskBoundaryCandidate {
    role: usize,
    specificity: usize,
    distance: usize,
    anchor: String,
    file: String,
    line: usize,
    text: String,
}

/// Pick exactly one distinct source line for every required role. Sorting is
/// explicit all the way through, so graph iteration order cannot affect output.
fn select_risk_boundary_candidates(
    mut candidates: Vec<RiskBoundaryCandidate>,
) -> Option<Vec<RiskBoundaryCandidate>> {
    candidates.sort_by(|a, b| {
        a.role
            .cmp(&b.role)
            .then_with(|| b.specificity.cmp(&a.specificity))
            .then_with(|| a.distance.cmp(&b.distance))
            .then_with(|| a.anchor.cmp(&b.anchor))
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.text.cmp(&b.text))
    });
    let mut selected = Vec::with_capacity(RISK_BOUNDARY_ROLES.len());
    let mut source_lines = HashSet::new();
    for role in 0..RISK_BOUNDARY_ROLES.len() {
        let candidate = candidates
            .iter()
            .find(|candidate| {
                candidate.role == role
                    && !source_lines.contains(&(candidate.file.clone(), candidate.line))
            })?
            .clone();
        source_lines.insert((candidate.file.clone(), candidate.line));
        selected.push(candidate);
    }
    Some(selected)
}

/// Do not attribute an entire surrounding subsystem's safety posture to a
/// leaf helper. The exact target must itself contain evidence for at least two
/// independent roles before callers/callees may complete the packet.
fn has_risk_boundary_core(candidates: &[RiskBoundaryCandidate]) -> bool {
    candidates
        .iter()
        .filter(|candidate| candidate.distance == 0)
        .map(|candidate| candidate.role)
        .collect::<HashSet<_>>()
        .len()
        >= 2
}

fn render_risk_boundary_evidence(
    selected: &[RiskBoundaryCandidate],
    budget: usize,
) -> Option<(String, Vec<String>)> {
    if selected.len() != RISK_BOUNDARY_ROLES.len() {
        return None;
    }
    let mut context = format!(
        "// deterministic evidence-role routing selected {} distinct source facets from {} distinct source lines.\n",
        selected.len(),
        selected.len()
    );
    let mut supporting = BTreeSet::new();
    for candidate in selected {
        context.push_str(&format!(
            "\n// {}: {}:{} [[{}]]\n{}\n",
            RISK_BOUNDARY_ROLES[candidate.role].0,
            candidate.file,
            candidate.line,
            candidate.anchor,
            candidate.text
        ));
        supporting.insert(candidate.anchor.clone());
    }
    (context.len().div_ceil(4) <= budget).then(|| (context, supporting.into_iter().collect()))
}

/// Build a compact exact-source packet from a bounded call neighborhood. Both
/// incoming and outgoing Calls edges are needed: admission checks commonly live
/// in callers, while sanitizers and cleanup helpers commonly live in callees.
fn risk_boundary_evidence_context(
    path: &Path,
    reader: &GraphReadSession<'_>,
    anchor: &str,
    budget: usize,
) -> Option<(String, Vec<String>)> {
    use aden_core::{EdgeType, NodeType};
    use aden_graph::EdgeRef;

    let graph = reader.full_graph().ok()?;
    let seed = graph.get_index(anchor)?;
    let mut queue = VecDeque::from([(seed, 0usize)]);
    let mut seen = HashSet::new();
    let mut nodes = Vec::new();
    while let Some((node, distance)) = queue.pop_front() {
        if !seen.insert(node) || seen.len() > 64 {
            continue;
        }
        let doc = &graph.graph[node].doc;
        if doc.node_type != NodeType::Function
            || is_test_anchor(&doc.anchor)
            || doc
                .attributes
                .get("source_file")
                .is_some_and(|source| is_test_source_path(source))
        {
            continue;
        }
        nodes.push((node, distance));
        if distance >= 2 {
            continue;
        }
        let mut neighbors = Vec::new();
        for direction in [Direction::Outgoing, Direction::Incoming] {
            neighbors.extend(
                graph
                    .graph
                    .edges_directed(node, direction)
                    .filter(|edge| edge.weight().edge_type == EdgeType::Calls)
                    .map(|edge| {
                        if direction == Direction::Outgoing {
                            edge.target()
                        } else {
                            edge.source()
                        }
                    }),
            );
        }
        neighbors.sort_by(|a, b| graph.graph[*a].doc.anchor.cmp(&graph.graph[*b].doc.anchor));
        neighbors.dedup();
        queue.extend(
            neighbors
                .into_iter()
                .map(|neighbor| (neighbor, distance + 1)),
        );
    }
    nodes.sort_by(|a, b| {
        a.1.cmp(&b.1).then_with(|| {
            graph.graph[a.0]
                .doc
                .anchor
                .cmp(&graph.graph[b.0].doc.anchor)
        })
    });

    let root = find_project_root(path).canonicalize().ok()?;
    let mut sources: std::collections::BTreeMap<String, Option<String>> = Default::default();
    let mut candidates = Vec::new();
    for (node, distance) in nodes {
        let doc = &graph.graph[node].doc;
        let attributes = &doc.attributes;
        let (Some(file), Some(hash), Some(start), Some(end)) = (
            attributes.get("source_file"),
            attributes.get("source_hash"),
            attributes
                .get("start_line")
                .and_then(|value| value.parse::<usize>().ok()),
            attributes
                .get("end_line")
                .and_then(|value| value.parse::<usize>().ok()),
        ) else {
            continue;
        };
        let source = sources.entry(file.clone()).or_insert_with(|| {
            let target = root.join(file).canonicalize().ok()?;
            if !target.starts_with(&root) {
                return None;
            }
            read_bounded_evidence_source(&target)
        });
        let Some(source) = source.as_ref() else {
            continue;
        };
        if aden_core::hash_source(source) != *hash {
            continue;
        }
        let lines: Vec<_> = source.lines().collect();
        if start == 0 || end < start || end > lines.len() {
            continue;
        }
        for (offset, text) in lines[start - 1..end].iter().enumerate() {
            let text = text.trim();
            let lower = text.to_ascii_lowercase();
            if text.is_empty()
                || text.len() > 180
                || text.starts_with("//")
                || text.starts_with('#')
                || lower.starts_with("fn ")
                || lower.contains(" fn ")
            {
                continue;
            }
            for (role, (_, terms)) in RISK_BOUNDARY_ROLES.iter().enumerate() {
                let matches: Vec<_> = terms
                    .iter()
                    .enumerate()
                    .filter(|(_, term)| lower.contains(**term))
                    .collect();
                let Some((best_rank, _)) = matches.first() else {
                    continue;
                };
                candidates.push(RiskBoundaryCandidate {
                    role,
                    specificity: (terms.len() - *best_rank) * 16 + matches.len(),
                    distance,
                    anchor: doc.anchor.clone(),
                    file: file.clone(),
                    line: start + offset,
                    text: text.to_string(),
                });
            }
        }
    }
    if !has_risk_boundary_core(&candidates) {
        return None;
    }
    let selected = select_risk_boundary_candidates(candidates)?;
    render_risk_boundary_evidence(&selected, budget)
}

fn explicit_symbol_token(question: &str) -> Option<String> {
    question
        .split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '.' | ':'))
        .map(|word| word.trim_matches(['.', ':']))
        .find(|word| {
            (word.contains('_') || word.contains('.') || word.contains("::")) && word.len() >= 3
        })
        .map(str::to_string)
}

/// Normative workflow questions are usually answered by usage contracts, not
/// the implementation of the named command. Keep lexical document ranking in
/// charge instead of forcing a `cmd_*`/`run_*` handler merely because a command
/// name appears in the sentence.
fn prefers_usage_contract_prose(question: &str) -> bool {
    let lower = question.to_ascii_lowercase();
    [
        "when should",
        "when do i",
        "when does",
        "should i",
        "do i need",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
}

/// A named implementation detail can be the topic of a guide request. Only
/// recognize documentation as the requested object, before interpreting the
/// topic's punctuation or identifiers as signs of a source-code lookup.
fn guide_topic(question: &str) -> Option<&str> {
    let mut rest = question.trim_start();
    let phrasing = rest.trim_end_matches(['?', '.', ' ']);
    let lower = phrasing.to_ascii_lowercase();
    if lower.starts_with("where is ") && lower.ends_with(" documented") {
        let topic = phrasing
            .get("where is ".len()..phrasing.len().checked_sub(" documented".len())?)?
            .trim();
        return (!topic.is_empty()).then_some(topic);
    }
    for prefix in ["show me the docs for ", "find the guide for "] {
        if lower.starts_with(prefix) {
            return Some(phrasing[prefix.len()..].trim());
        }
    }
    let mut next = || {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let (word, tail) = rest.split_at(end);
        rest = tail.trim_start();
        word.to_ascii_lowercase()
    };
    if !matches!(next().as_str(), "which" | "what") {
        return None;
    }
    let mut noun = next();
    if matches!(noun.as_str(), "user" | "user-facing" | "official") {
        noun = next();
    }
    let name = noun.trim_end_matches(':');
    if !matches!(name, "guide" | "manual" | "documentation" | "docs") {
        return None;
    }
    if !noun.ends_with(':')
        && !matches!(
            next().as_str(),
            "explains" | "covers" | "documents" | "describes" | "shows" | "includes"
        )
    {
        return None;
    }
    (!rest.is_empty()).then_some(rest)
}

// Procedural requests can use an authored walkthrough. Preserve the ordinary
// route for implementation names and when no passage supports the procedure.
fn procedural_guide_topic(question: &str) -> Option<&str> {
    let question = question.trim();
    let prefixes = [
        "how do i ",
        "how can i ",
        "explain how to ",
        "please explain how to ",
    ];
    let topic = prefixes.iter().find_map(|prefix| {
        let opening = question.get(..prefix.len())?;
        opening
            .eq_ignore_ascii_case(prefix)
            .then(|| &question[prefix.len()..])
    })?;
    let verb = topic.split_whitespace().next()?;
    let implementation = ["implement", "refactor", "debug", "override"]
        .iter()
        .any(|v| verb.eq_ignore_ascii_case(v));
    (!implementation && !has_symbolish_token(topic)).then_some(topic)
}

fn guide_words(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

// Markdown and AsciiDoc sections can arrive as a single raw Paragraph block.
// Keep adjacent prose lines together, while keeping code examples and section
// headings from serving as evidence for a guide request.
fn guide_paragraphs(text: &str, asciidoc: bool, mut assess: impl FnMut(&str)) {
    let mut paragraph = String::new();
    let mut fence: Option<(u8, usize)> = None;
    for line in text.lines() {
        let line = line.trim();
        let marker = line
            .as_bytes()
            .first()
            .copied()
            .filter(|b| matches!(b, b'`' | b'~' | b'-' | b'.'));
        let count = marker.map_or(0, |first| line.bytes().take_while(|&b| b == first).count());
        if let Some((first, width)) = fence {
            if marker == Some(first) && count >= width && count == line.len() {
                fence = None;
            }
            continue;
        }
        let opens = matches!(marker, Some(b'`' | b'~')) && count >= 3
            || asciidoc && matches!(marker, Some(b'-' | b'.')) && count >= 4 && count == line.len();
        if opens {
            fence = marker.map(|first| (first, count));
        }
        let heading = line.trim_start_matches(['#', '=']).len() < line.len()
            && line.trim_start_matches(['#', '=']).starts_with(' ');
        let reference = line.starts_with("See: <<")
            || line.starts_with('[') && (line.ends_with(']') || line.ends_with(')'))
            || line.starts_with("<<") && line.ends_with(">>");
        if line.is_empty() || opens || heading || reference || line.starts_with(':') {
            if !paragraph.is_empty() {
                assess(&paragraph);
                paragraph.clear();
            }
        } else {
            // Only visible Markdown link text can support a guide question.
            let mut rest = line;
            while let Some((visible, destination)) = rest.split_once("](") {
                paragraph.push_str(visible);
                let Some((_, next)) = destination.split_once(')') else {
                    break;
                };
                rest = next;
            }
            if !rest.contains("](") {
                paragraph.push_str(rest);
            }
            paragraph.push(' ');
        }
    }
    if !paragraph.is_empty() {
        assess(&paragraph);
    }
}

// Search drops negation as a stop word. Keep it when comparing conditions:
// an active transfer and a transfer that is not active are different states.
fn condition_tokens<'a>(words: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut tokens = Vec::new();
    for word in words {
        match word {
            "no" | "not" | "before" | "after" => tokens.push(word.to_owned()),
            _ => tokens.extend(aden_index::tokenize(word)),
        }
    }
    tokens
}

// A trailing condition distinguishes questions about the same action under
// different circumstances. Keep its content words in order for passage ranking.
fn guide_condition(topic_words: &str) -> Vec<String> {
    let mut words = topic_words.split_whitespace();
    if !words.any(|word| matches!(word, "while" | "when" | "if")) {
        return Vec::new();
    }
    let tokens = condition_tokens(words);
    if tokens.len() >= 2 {
        tokens
    } else {
        Vec::new()
    }
}

fn guide_body_support(
    document: &aden_core::Document,
    terms: &HashSet<String>,
    quoted_phrases: &[String],
    condition: &[String],
) -> Option<usize> {
    use aden_core::Block;
    let mut best = None;
    let mut assess = |passage: &str| {
        let words = guide_words(passage);
        if !quoted_phrases.is_empty() {
            let padded = format!(" {words} ");
            if !quoted_phrases.iter().all(|phrase| padded.contains(phrase)) {
                return;
            }
        }
        let tokens = if condition.is_empty() {
            aden_index::tokenize(&words)
        } else {
            condition_tokens(words.split_whitespace())
        };
        let matched: HashSet<_> = tokens.iter().filter(|t| terms.contains(*t)).collect();
        let count = matched.len();
        if count >= terms.len().div_ceil(2).clamp(2, 4).min(terms.len()) {
            let matches_condition = !condition.is_empty()
                && tokens
                    .windows(condition.len())
                    .any(|span| span == condition)
                && matched.iter().any(|term| !condition.contains(term));
            let score = count
                + if matches_condition {
                    condition.len()
                } else {
                    0
                };
            best = Some(score.max(best.unwrap_or(0)));
        }
    };
    let asciidoc = document
        .attributes
        .get("source_file")
        .is_some_and(|f| f.ends_with(".adoc") || f.ends_with(".asciidoc"));
    for (i, block) in document.blocks.iter().enumerate() {
        if i == 0
            && document
                .attributes
                .get("node-type")
                .is_some_and(|s| s == "heading")
        {
            continue;
        }
        match block {
            Block::Paragraph(text) | Block::Admonition { text, .. } => {
                guide_paragraphs(text, asciidoc, &mut assess);
            }
            Block::DescriptionList(entries) => {
                for (name, description) in entries {
                    assess(&format!("{name} {description}"));
                }
            }
            Block::Table(table) => {
                for row in &table.rows {
                    assess(&row.join(" "));
                }
            }
            Block::Checklist(items) => {
                for item in items {
                    assess(&item.text);
                }
            }
            Block::Incomplete { .. } | Block::Listing { .. } => {}
        }
    }
    best
}

fn route_guide<'a>(
    idx: &aden_index::Index,
    topic: &str,
    procedural: bool,
    read_session: impl FnOnce() -> &'a GraphReadSession<'a>,
) -> Option<SearchResult> {
    let topic_words = guide_words(topic);
    let terms: HashSet<_> = aden_index::tokenize(&topic_words)
        .into_iter()
        .filter(|term| term.len() >= 3)
        .collect();
    if terms.is_empty() {
        return None;
    }
    // A quoted label such as `archive-workspace` also occurs in manuals
    // as rendered UI text. Require that label in the prose itself, since
    // index matches can come from generated attributes or cross-references.
    let quoted_phrases: Vec<_> = topic
        .split('`')
        .skip(1)
        .step_by(2)
        .map(guide_words)
        .filter(|phrase| !phrase.is_empty())
        .map(|phrase| format!(" {phrase} "))
        .collect();
    let condition = guide_condition(&topic_words);
    let mut candidates = idx
        .query(&topic_words)
        .into_iter()
        .filter(|result| AnchorPattern::is_prose_doc(&result.anchor) && !is_test_result(result))
        .take(24)
        .peekable();
    candidates.peek()?;
    let reader = read_session();
    let best = candidates
        .filter_map(|result| {
            let document = reader.document(&result.anchor).ok()??;
            let score = guide_body_support(&document, &terms, &quoted_phrases, &condition)?;
            if procedural && score < terms.len().div_ceil(2).max(3) {
                return None;
            }
            Some((score, result))
        })
        .reduce(|best, current| if current.0 > best.0 { current } else { best })?;
    Some(best.1)
}

#[cfg(test)]
mod explicit_guide_tests {
    use super::{guide_body_support, guide_condition, guide_topic, procedural_guide_topic};
    use aden_core::{Block, Document};
    use std::collections::HashSet;

    #[test]
    fn walkthroughs_preserve_named_code_routes() {
        assert_eq!(
            procedural_guide_topic("Please explain how to move a tab"),
            Some("move a tab")
        );
        assert_eq!(procedural_guide_topic("How do I call Tab::move_tab?"), None);
        assert_eq!(procedural_guide_topic("Which function moves a tab?"), None);
        assert_eq!(
            procedural_guide_topic("How do I refactor the parser?"),
            None
        );
    }

    #[test]
    fn condition_needs_ordered_words_and_support_for_the_subject() {
        let condition = guide_condition("cancel the upload while a transfer is active");
        let terms = aden_index::tokenize("cancel upload transfer active")
            .into_iter()
            .collect();
        let score = |passage: &str| {
            let mut doc = Document::default();
            doc.blocks.push(Block::Paragraph(passage.into()));
            guide_body_support(&doc, &terms, &[], &condition)
        };
        assert_eq!(
            score("Cancel upload while the transfer is active."),
            Some(6)
        );
        assert_eq!(score("Cancel upload for an active transfer."), Some(4));
        assert_eq!(score("The transfer is active."), Some(2));
        assert_eq!(
            score("Cancel upload if the transfer is not active."),
            Some(4)
        );
    }

    #[test]
    fn recognizes_documentation_as_the_requested_object() {
        assert_eq!(
            guide_topic("Where is archive setup documented?"),
            Some("archive setup")
        );
        assert_eq!(
            guide_topic("Show me the docs for draft mode."),
            Some("draft mode")
        );
        assert_eq!(guide_topic("Where is this function implemented?"), None);
        assert_eq!(
            guide_topic("Which user-facing guide explains the `archive-workspace` action?"),
            Some("the `archive-workspace` action?")
        );
        assert_eq!(
            guide_topic("What documentation: thread retention?"),
            Some("thread retention?")
        );
        for question in [
            "Which function reads guide.md: parse_guide?",
            "Which guide parser handles Markdown?",
            "Which test covers guide.md?",
            "How does Workspace::archive work?",
        ] {
            assert_eq!(guide_topic(question), None, "{question}");
        }
    }

    #[test]
    fn requires_topic_support_in_an_authored_passage() {
        let terms: HashSet<_> = aden_index::tokenize("archive workspace action")
            .into_iter()
            .collect();
        let mut document = Document::default();
        document
            .attributes
            .insert("doc_mentions".into(), "archive-workspace, action".into());
        document.blocks.push(Block::Paragraph(
            "Archive this thread.\n\nThe workspace picker opens.".into(),
        ));
        assert_eq!(
            guide_body_support(&document, &terms, &[" archive workspace ".into()], &[]),
            None
        );
        assert_eq!(guide_body_support(&document, &terms, &[], &[]), None);
        document.blocks.push(Block::Paragraph(
            "Choose **Archive\nworkspace** from the action menu.".into(),
        ));
        assert_eq!(
            guide_body_support(&document, &terms, &[" archive workspace ".into()], &[]),
            Some(3)
        );
        let mut navigation = Document::default();
        navigation
            .attributes
            .insert("node-type".into(), "heading".into());
        navigation
            .blocks
            .push(Block::Paragraph("Archive workspace action".into()));
        navigation.blocks.push(Block::Paragraph("[elsewhere](archive-workspace.md)\nSee: <<archive-workspace>>\n\n```sh\narchive workspace action\n```".into()));
        assert_eq!(
            guide_body_support(&navigation, &terms, &[" archive workspace ".into()], &[]),
            None
        );
        let labels = [" archive workspace ".into(), " restore session ".into()];
        assert_eq!(guide_body_support(&document, &terms, &labels, &[]), None);
        document.blocks.push(Block::DescriptionList(vec![(
            "Archive workspace".into(),
            "Use the Restore session action to undo it.".into(),
        )]));
        assert_eq!(guide_body_support(&document, &terms, &labels, &[]), Some(3));
    }
}

fn is_definition_lookup(question: &str) -> bool {
    let normalized = question.to_lowercase();
    let classic = ["where is", "defined", "definition", "located", "find the"]
        .iter()
        .any(|phrase| normalized.contains(phrase));
    if classic {
        return true;
    }
    // "what is project_key?" / "how does resolve_anchor work?" are the same
    // user intent as "where is X defined". The old phrase list missed them, so
    // ask walked depth-2 and padded leftover budget with callers.
    let naming = [
        "what is ",
        "what's ",
        "what does ",
        "how does ",
        "how do ",
        "how is ",
    ]
    .iter()
    .any(|phrase| normalized.contains(phrase));
    naming && has_symbolish_token(question)
}

fn prose_bridge_score(overlap: usize, edge_bonus: usize) -> usize {
    // Documents/Explains provide explicit evidence even without shared terms.
    // Mere mentions or general relatedness cannot justify an unrelated neighbor.
    if overlap == 0 && edge_bonus < 2 {
        0
    } else {
        overlap * 3 + edge_bonus
    }
}

fn is_selection_implementation_query(question: &str) -> bool {
    let lower = question.to_lowercase();
    let words: HashSet<&str> = lower.split(|c: char| !c.is_alphanumeric()).collect();
    let implementation = lower.starts_with("where ")
        || lower.starts_with("how does ")
        || lower.starts_with("which function ")
        || lower.starts_with("which method ");
    implementation
        && (words.contains("between") || words.contains("whether"))
        && [
            "choose", "chooses", "decide", "decides", "select", "selects", "switch", "switches",
        ]
        .iter()
        .any(|word| words.contains(word))
        && ![
            "flag",
            "flags",
            "option",
            "options",
            "guide",
            "documentation",
            "example",
        ]
        .iter()
        .any(|word| words.contains(word))
}

/// Selection logic often lives one call above the operation named in prose.
/// Preserve that evidence chain instead of globally boosting all code results.
fn selection_caller_seeds(reader: &GraphReadSession<'_>, results: &[SearchResult]) -> Vec<String> {
    use aden_core::{EdgeType, NodeType};
    use aden_graph::EdgeRef;
    let seeds: Vec<_> = results
        .iter()
        .take(10)
        .filter(|r| {
            !AnchorPattern::is_prose_doc(&r.anchor) && r.anchor.contains('#') && !is_test_result(r)
        })
        .take(3)
        .collect();
    if seeds.is_empty() {
        return Vec::new();
    }
    let Ok(graph) = reader.full_graph() else {
        return Vec::new();
    };
    let mut candidates: std::collections::BTreeMap<String, (usize, usize, Vec<String>)> =
        Default::default();
    for seed in seeds {
        let Some(index) = graph.get_index(&seed.anchor) else {
            continue;
        };
        if graph.graph[index].doc.node_type != NodeType::Function {
            continue;
        }
        let mut callers: Vec<_> = graph
            .graph
            .edges_directed(index, Direction::Incoming)
            .filter(|edge| edge.weight().edge_type == EdgeType::Calls)
            .map(|edge| edge.source())
            .collect();
        callers.sort_by(|a, b| graph.graph[*a].doc.anchor.cmp(&graph.graph[*b].doc.anchor));
        callers.dedup();
        for caller in callers.into_iter().take(32) {
            let doc = &graph.graph[caller].doc;
            if doc.node_type != NodeType::Function
                || is_test_anchor(&doc.anchor)
                || doc.anchor == seed.anchor
            {
                continue;
            }
            let source = doc.attributes.get("source_file");
            if source.is_some_and(|s| is_test_source_path(s)) {
                continue;
            }
            // A wrapper with one outgoing operation provides no evidence of a choice.
            let targets: HashSet<_> = graph
                .graph
                .edges_directed(caller, Direction::Outgoing)
                .filter(|edge| edge.weight().edge_type == EdgeType::Calls)
                .map(|edge| edge.target())
                .collect();
            if targets.len() < 2 {
                continue;
            }
            let row = candidates.entry(doc.anchor.clone()).or_default();
            row.0 += 1;
            row.1 += usize::from(
                doc.anchor.split_once('#').map(|v| v.0) == seed.anchor.split_once('#').map(|v| v.0),
            );
            row.2.push(seed.anchor.clone());
        }
    }
    let mut ranked: Vec<_> = candidates.into_iter().collect();
    ranked.sort_by(|a, b| {
        b.1.0
            .cmp(&a.1.0)
            .then_with(|| b.1.1.cmp(&a.1.1))
            .then_with(|| a.0.cmp(&b.0))
    });
    let Some((caller, (_, _, operations))) = ranked.into_iter().next() else {
        return Vec::new();
    };
    std::iter::once(caller).chain(operations).take(3).collect()
}

fn exact_symbol_anchors(idx: &aden_index::Index, question: &str) -> Vec<String> {
    let definition_lookup = is_definition_lookup(question);
    let explicit_symbol = explicit_symbol_token(question);
    let candidates: Vec<String> = if let Some(symbol) = explicit_symbol.as_ref() {
        vec![symbol.clone()]
    } else if definition_lookup {
        question
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|word| word.len() >= 3)
            .filter(|word| {
                let lower = word.to_lowercase();
                !SYMBOL_STOP_WORDS.contains(&lower.as_str())
                    && !matches!(
                        lower.as_str(),
                        "where" | "defined" | "definition" | "located" | "find" | "the"
                    )
            })
            .map(str::to_string)
            .collect()
    } else {
        Vec::new()
    };

    for symbol in candidates {
        let results = if explicit_symbol.as_deref() == Some(symbol.as_str()) {
            idx.exact_or_extension_symbol_matches(&symbol)
        } else {
            idx.exact_symbol_matches(&symbol)
        };
        let mut anchors: Vec<String> = results
            .into_iter()
            .filter(|result| !is_test_result(result))
            .map(|result| result.anchor)
            .collect();
        anchors.dedup();
        if !anchors.is_empty() {
            return anchors;
        }
    }
    Vec::new()
}

/// Route a natural-language query that names a CLI command to its handler
/// symbol. BM25 ranks prose mentions of the command ("runs `aden grep` in a
/// shell") above the handler itself, so the handler must be queried for
/// directly, not searched for within the results. Detection is generic: any
/// non-stop-word query word W is tried against the project's handler naming
/// conventions (`cmd_W`, `run_W`) via the lexical index — nothing is
/// aden-specific. Returns empty when no handler anchor exists (or the query
/// has a symbol-like token, which means routing already has a precise target).
fn command_handler_anchors(idx: &aden_index::Index, question: &str) -> Vec<String> {
    if has_symbolish_token(question) {
        return Vec::new();
    }
    let words: Vec<String> = question
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|s| s.len() >= 3)
        .map(str::to_lowercase)
        .filter(|s| !SYMBOL_STOP_WORDS.contains(&s.as_str()))
        .collect();
    for word in words {
        for prefix in ["cmd_", "run_"] {
            let candidate = format!("{prefix}{word}");
            // Most words in a question have no corresponding command. Only rank
            // documents if at least one can survive the suffix filter below.
            if !idx.contains_anchor_suffix(&candidate) {
                continue;
            }
            let anchors: Vec<String> = query_index(idx, &candidate)
                .into_iter()
                .filter(|result| !is_test_result(result))
                .filter(|result| {
                    result.anchor.rsplit('#').next().is_some_and(|fragment| {
                        fragment == candidate || fragment.ends_with(&candidate)
                    })
                })
                .map(|result| result.anchor)
                .collect();
            if !anchors.is_empty() {
                return anchors;
            }
        }
    }
    Vec::new()
}

fn search_result_role(result: &SearchResult) -> String {
    result
        .source_path
        .components()
        .take(5)
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn facet_anchor_score(facet: &str, result: &SearchResult) -> usize {
    let terms: HashSet<&str> = facet.split_whitespace().collect();
    let anchor = result.anchor.to_lowercase();
    let overlap = anchor
        .split(|c: char| !c.is_alphanumeric())
        .filter(|token| terms.contains(token))
        .count();
    let section_specificity = if anchor.contains("/h3") || anchor.contains("/h4") {
        2
    } else if anchor.contains("/h2") {
        1
    } else {
        0
    };
    overlap * 4 + section_specificity
}

/// Select one source per question facet, preferring distinct architectural
/// layers. Three seeds cover the common entry/component/contract shape while
/// keeping assembly bounded.
fn evidence_facet_seeds(idx: &aden_index::Index, question: &str) -> Vec<String> {
    let mut selected = Vec::new();
    let mut files = HashSet::new();
    let mut roles = HashSet::new();
    let facets = evidence_facet_queries(question);
    let rankings = std::thread::scope(|scope| {
        let handles: Vec<_> = facets
            .iter()
            .map(|facet| scope.spawn(move || query_index(idx, facet)))
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap_or_default())
            .collect::<Vec<_>>()
    });
    for (facet, results) in facets.iter().zip(&rankings) {
        let allow_prose = facet.split_whitespace().any(|term| term == "adr");
        let eligible = |result: &&SearchResult| {
            !is_test_result(result)
                && (allow_prose || !AnchorPattern::is_prose_doc(&result.anchor))
                && !files.contains(&result.source_path)
                && !roles.contains(&search_result_role(result))
        };
        let candidate = if allow_prose {
            results
                .iter()
                .filter(eligible)
                .max_by_key(|result| facet_anchor_score(facet, result))
        } else {
            results.iter().find(eligible)
        };
        if let Some(result) = candidate.or_else(|| {
            results.iter().find(|result| {
                !is_test_result(result)
                    && (allow_prose || !AnchorPattern::is_prose_doc(&result.anchor))
                    && !files.contains(&result.source_path)
            })
        }) {
            files.insert(result.source_path.clone());
            roles.insert(search_result_role(result));
            selected.push(result.anchor.clone());
            if selected.len() >= 3 {
                break;
            }
        }
    }
    // Cross-boundary lifecycle questions often name two facets but require a
    // third integration/component layer. Fill it from the facet rankings while
    // preserving source-role diversity.
    if selected.len() >= 2 && selected.len() < 3 {
        'fill: for results in rankings.iter().rev() {
            for result in results {
                let role = search_result_role(result);
                if is_test_result(result)
                    || AnchorPattern::is_prose_doc(&result.anchor)
                    || files.contains(&result.source_path)
                    || roles.contains(&role)
                {
                    continue;
                }
                files.insert(result.source_path.clone());
                roles.insert(role);
                selected.push(result.anchor.clone());
                break 'fill;
            }
        }
    }
    selected
}

/// Split an explicit prose conjunction into same-file section searches. This is
/// Restricted to thin primaries: it addresses questions whose answer-bearing
/// facts live in sibling sections without increasing the serialized budget.
fn prose_same_file_facet_seeds(
    idx: &aden_index::Index,
    question: &str,
    source: &Path,
) -> Vec<String> {
    let facets = prose_conjunction_facets(question);
    if facets.len() < 2 || facets.len() > 3 {
        return Vec::new();
    }
    let mut selected = Vec::new();
    for facet in facets {
        if let Some(result) = query_index(idx, facet).into_iter().find(|result| {
            AnchorPattern::is_prose_doc(&result.anchor)
                && result.source_path == source
                && !selected.contains(&result.anchor)
        }) {
            selected.push(result.anchor);
        }
    }
    if selected.len() >= 2 {
        selected
    } else {
        Vec::new()
    }
}

fn prose_conjunction_facets(question: &str) -> Vec<&str> {
    question
        .split(" and ")
        .map(str::trim)
        .filter(|facet| facet.split_whitespace().count() >= 3)
        .collect()
}

/// Rank short paragraph passages across one already-selected prose file.
/// This is deliberately a *post-file-selection* operation: it cannot pull in
/// another file or change navigation, and its fixed four-window cap prevents a
/// long paragraph from consuming the whole context budget. Evidence-role terms
/// make interrogatives concrete without an LLM (preparation → prerequisites,
/// danger → risks, "when does it stop" → boundaries/tradeoffs).
fn focused_prose_passages(source: &str, question: &str, budget: usize) -> Option<String> {
    use std::collections::{HashMap, HashSet};

    fn terms(text: &str) -> HashSet<String> {
        const STOP: &[&str] = &[
            "the", "and", "for", "from", "with", "into", "what", "when", "where", "which", "does",
            "should", "would", "could", "this", "that", "about", "versus", "how", "why", "your",
            "have", "stay",
        ];
        text.split(|c: char| !c.is_ascii_alphanumeric())
            .filter_map(|raw| {
                let mut term = raw.to_ascii_lowercase();
                if term.ends_with("ily") && term.len() > 5 {
                    term.truncate(term.len() - 3);
                    term.push('y');
                } else if term.ends_with("ly") && term.len() > 5 {
                    term.truncate(term.len() - 2);
                }
                if term.ends_with('s') && term.len() > 4 {
                    term.pop();
                }
                (term.len() > 2 && !STOP.contains(&term.as_str())).then_some(term)
            })
            .collect()
    }

    let mut query_terms = terms(question);
    let q = question.to_ascii_lowercase();
    let roles: &[&str] = if q.contains("prepare") {
        &["before", "prerequisite", "ensure", "clean", "ready"]
    } else if q.contains("danger") || q.contains("risk") {
        &[
            "danger",
            "destroy",
            "overwrite",
            "cannot",
            "unrecoverable",
            "risk",
        ]
    } else if q.contains("when") || q.contains("stop helping") {
        &[
            "threshold",
            "below",
            "above",
            "limit",
            "tradeoff",
            "advantage",
            "disadvantage",
        ]
    } else if q.contains("fail") || q.contains("failure") {
        &[
            "failure",
            "fail",
            "collapse",
            "unbalanced",
            "imbalance",
            "limitation",
            "disappear",
        ]
    } else if q.contains("waste") || q.contains("efficien") {
        &[
            "waste",
            "fragmentation",
            "eliminate",
            "packing",
            "utilization",
            "overhead",
        ]
    } else if q.contains("install") || q.contains("setup") || q.contains("set up") {
        &[
            "install",
            "setup",
            "component",
            "add",
            "configure",
            "rustup",
        ]
    } else {
        &[]
    };
    query_terms.extend(roles.iter().map(|term| (*term).to_string()));
    // Preparation and execution commonly appear as two halves of one question
    // ("prepare for and manually resolve ..."). Keep the primary evidence role
    // above, but also reserve lexical weight for hands-on resolution evidence.
    // This is deliberately narrower than accumulating every matching role.
    if q.contains("manual") && (q.contains("resolve") || q.contains("merge")) {
        query_terms.extend(["manual", "fix", "command"].map(str::to_string));
    }

    let mut passages = Vec::new();
    let mut pending_heading: Option<String> = None;
    for raw in source.split("\n\n") {
        let clean = aden_asm::traverse::strip_asciidoc_markup(raw)
            .trim()
            .to_string();
        let is_heading = raw
            .lines()
            .any(|line| line.trim_start().starts_with('=') || line.trim_start().starts_with("# "));
        if is_heading && clean.len() < 120 {
            pending_heading = Some(clean);
            continue;
        }
        if clean.len() < 20 {
            continue;
        }
        passages.push(match pending_heading.take() {
            Some(heading) => format!("{heading}\n{clean}"),
            None => clean,
        });
    }
    if passages.len() < 4 || query_terms.is_empty() {
        return None;
    }
    let mut df: HashMap<String, usize> = HashMap::new();
    let passage_terms: Vec<HashSet<String>> = passages
        .iter()
        .map(|passage| {
            let found = terms(passage);
            for term in query_terms.intersection(&found) {
                *df.entry(term.clone()).or_default() += 1;
            }
            found
        })
        .collect();
    let mut ranked: Vec<(f64, usize)> = passage_terms
        .iter()
        .enumerate()
        .map(|(i, found)| {
            let score = query_terms
                .intersection(found)
                .map(|term| ((passages.len() + 1) as f64 / (df[term] + 1) as f64).ln() + 1.0)
                .sum();
            (score, i)
        })
        .filter(|(score, _)| *score > 0.0)
        .collect();
    ranked.sort_by(|(sa, ia), (sb, ib)| sb.total_cmp(sa).then_with(|| ia.cmp(ib)));

    let max_bytes = budget.saturating_mul(4);
    let per_passage = max_bytes / 4;
    let separator = "\n\n---\n\n";
    let mut output = String::new();
    let coverage_stop = std::env::var_os("ADEN_PROSE_COVERAGE_STOP_OFF").is_none();
    let mut uncovered: HashSet<String> = if coverage_stop {
        passage_terms
            .iter()
            .flat_map(|found| query_terms.intersection(found).cloned())
            .collect()
    } else {
        HashSet::new()
    };
    let mut required_facet_passages: HashSet<usize> = if coverage_stop {
        prose_conjunction_facets(question)
            .into_iter()
            .filter_map(|facet| {
                let facet_terms = terms(facet);
                passage_terms
                    .iter()
                    .enumerate()
                    .map(|(i, found)| {
                        let score: f64 = facet_terms
                            .intersection(found)
                            .filter_map(|term| df.get(term).map(|count| (term, count)))
                            .map(|(_, count)| {
                                ((passages.len() + 1) as f64 / (*count + 1) as f64).ln() + 1.0
                            })
                            .sum();
                        (score, i)
                    })
                    .filter(|(score, _)| *score > 0.0)
                    .max_by(|(sa, ia), (sb, ib)| sa.total_cmp(sb).then_with(|| ib.cmp(ia)))
                    .map(|(_, i)| i)
            })
            .collect()
    } else {
        HashSet::new()
    };
    for (_, i) in ranked.into_iter().take(4) {
        let overhead = if !output.is_empty() {
            separator.len()
        } else {
            0
        };
        let remaining = max_bytes.saturating_sub(output.len() + overhead);
        if remaining < 64 {
            break;
        }
        let passage = &passages[i];
        let mut take = passage.len().min(per_passage).min(remaining);
        while take > 0 && !passage.is_char_boundary(take) {
            take -= 1;
        }
        if !output.is_empty() {
            output.push_str(separator);
        }
        output.push_str(passage[..take].trim_end());
        if coverage_stop {
            uncovered.retain(|term| !passage_terms[i].contains(term));
            required_facet_passages.remove(&i);
            if uncovered.is_empty() && required_facet_passages.is_empty() {
                break;
            }
        }
    }
    (!output.is_empty()).then_some(output)
}

/// Extract explicit `func()` or `Type::method()` references from a query.
/// These are unambiguous intent signals — the user told us exactly what they
/// want to know about.
fn extract_explicit_symbols(query: &str) -> Vec<String> {
    let mut symbols = Vec::new();
    // Match word characters immediately followed by `(`
    let chars = query.char_indices().peekable();
    for (i, c) in chars {
        if c == '(' {
            // Walk backwards to collect the symbol name
            let before = &query[..i];
            let sym: String = before
                .chars()
                .rev()
                .take_while(|ch| ch.is_alphanumeric() || *ch == '_')
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            if sym.len() >= 2 {
                symbols.push(sym.to_lowercase());
            }
        }
    }
    symbols
}

/// BM25-score window, below the top score, treated as "effectively tied" with
/// the leader. Used both by [`resolve_anchor_fuzzy`] (structural tiebreak) and by
/// `cmd_ask` (to decide whether routing is ambiguous enough to seed alternates).
const ANCHOR_NOISE_BAND: f64 = 5.0;
const ALTERNATE_RELATIVE_BAND: f64 = 0.05;

/// True if an anchor points at a test/spec file. Such symbols (test fixtures,
/// `callback` helpers, assertion-message strings) routinely share a name with
/// the user's query word yet carry almost no explanatory content, so they must
/// not win `ask` routing over the production symbol they exercise. Detection is
/// language-agnostic: it keys off the conventional test path/name markers shared
/// across Python, Go, JS/TS, Rust, Java, Ruby, etc. The match is gated so that a
/// query genuinely about the test suite can still reach these via the relaxation
/// fallback when *every* candidate is a test symbol.
pub(crate) fn is_test_anchor(anchor: &str) -> bool {
    let a = anchor.to_lowercase();
    const MARKERS: &[&str] = &[
        "/test/",
        "/tests/",
        "/spec/",
        "/specs/",
        "/__tests__/",
        // A file literally named `tests.<ext>` (Rust's conventional split-out
        // test module, `src/tests.rs`) — matched with the leading separator so
        // a `my_tests.rs` production file is NOT swept in (that case is the
        // `_tests.` marker's, which requires the underscore).
        "/tests.",
        "/test_",
        "_test.",
        "_tests.",
        ".test.",
        ".spec.",
        "_spec.",
        "spec_",
        "#tests::",
        "::tests::",
        "#test::",
        "::test::",
    ];
    MARKERS.iter().any(|m| a.contains(m))
}

/// True if a root-relative source path is a test/spec file, by the same
/// conventional markers as [`is_test_anchor`]. The path is relative
/// (`tests/type_check/foo.py`), so a slash is prepended before the marker
/// check — several markers (`/tests/`, `/spec/`) are anchored on a leading
/// separator that a relative path lacks at its first segment. `gen` uses this
/// to classify a symbol's call sites as `Tests` edges (graph-type roadmap
/// Wave 1): the module-form anchor flattens the directory, so test-ness must
/// be derived from the real source path, exactly as in [`is_test_result`].
pub(crate) fn is_test_source_path(rel_path: &str) -> bool {
    !rel_path.is_empty() && is_test_anchor(&format!("/{rel_path}"))
}

/// True when either the anchor or its indexed `source_file` matches test/spec markers.
pub(crate) fn is_test_node(anchor: &str, file: Option<&str>) -> bool {
    is_test_anchor(anchor) || file.is_some_and(is_test_source_path)
}

/// True when a `Document` belongs to a test or spec symbol/file.
pub(crate) fn is_test_document(doc: &aden_core::Document) -> bool {
    is_test_node(
        &doc.anchor,
        doc.attributes.get("source_file").map(String::as_str),
    )
}

/// Strip balanced `<...>` generic lists when attached to a type or path token,
/// preserving `->` arrows in closure/trait return types.
pub(crate) fn strip_generic_angle_noise(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut depth = 0usize;
    let mut prev = 0u8;
    for (i, ch) in input.char_indices() {
        if depth > 0 {
            match ch {
                '<' => depth += 1,
                '>' if prev != b'-' => depth -= 1,
                _ => {}
            }
        } else if ch == '<'
            && i > 0
            && (prev.is_ascii_alphanumeric() || matches!(prev, b'_' | b':' | b'>'))
        {
            depth = 1;
        } else {
            out.push(ch);
        }
        prev = bytes[i];
    }
    out
}

/// Compact symbol display name with generic parameter noise removed.
pub(crate) fn compact_display_symbol(anchor: &str) -> String {
    let raw = anchor
        .rsplit('#')
        .next()
        .and_then(|frag| (!frag.is_empty()).then_some(frag))
        .unwrap_or_else(|| anchor.rsplit('/').next().unwrap_or(anchor));
    let cleaned = strip_generic_angle_noise(raw);
    if cleaned.is_empty() {
        raw.to_string()
    } else {
        cleaned
    }
}

/// Compact normalized project file key for grouping relationships in CLI/MCP views.
pub(crate) fn compact_file_key(anchor: &str, file: Option<&str>) -> String {
    if let Some(f) = file.filter(|f| !f.trim().is_empty()) {
        return f.replace('\\', "/");
    }
    if anchor.starts_with("mod-") {
        return "modules".to_string();
    }
    if anchor.starts_with("aden://term/") {
        return "terms".to_string();
    }
    let stripped = anchor
        .strip_prefix("aden://module/")
        .or_else(|| anchor.strip_prefix("aden://doc/"))
        .or_else(|| anchor.strip_prefix("aden://"))
        .unwrap_or(anchor);
    stripped
        .split('#')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("other")
        .to_string()
}

/// Render relationship items grouped by file with production items first and a
/// separate, bounded `Tests (N):` section underneath.
pub(crate) fn format_grouped_relations_human_with_files(
    items: &[serde_json::Value],
    skip_anchor: Option<&str>,
    show_depth: bool,
    files: &std::collections::HashMap<String, String>,
) -> Vec<String> {
    let mut prod_by_file: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut test_by_file: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut test_count = 0usize;

    for item in items {
        let Some(anchor) = item.get("anchor").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if skip_anchor == Some(anchor) {
            continue;
        }
        let file = item
            .get("file")
            .and_then(serde_json::Value::as_str)
            .or_else(|| files.get(anchor).map(String::as_str));
        let is_test = item
            .get("is_test")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or_else(|| is_test_node(anchor, file));
        let fkey = compact_file_key(anchor, file);
        let mut sym = compact_display_symbol(anchor);
        if show_depth
            && let Some(d) = item.get("depth").and_then(serde_json::Value::as_u64)
            && d > 1
        {
            sym.push_str(&format!(" [d{d}]"));
        }
        let target = if is_test {
            test_count += 1;
            &mut test_by_file
        } else {
            &mut prod_by_file
        };
        let list = target.entry(fkey).or_default();
        if !list.contains(&sym) {
            list.push(sym);
        }
    }

    let mut lines = Vec::new();
    for (file, syms) in prod_by_file {
        lines.push(format!("  {file}: {}", syms.join(", ")));
    }
    if test_count > 0 {
        lines.push(format!("  Tests ({test_count}):"));
        const MAX_HUMAN_TESTS: usize = 12;
        let mut shown = 0usize;
        for (file, syms) in test_by_file {
            if shown >= MAX_HUMAN_TESTS {
                break;
            }
            let remaining = MAX_HUMAN_TESTS - shown;
            let take_n = syms.len().min(remaining);
            lines.push(format!("    {file}: {}", syms[..take_n].join(", ")));
            shown += take_n;
        }
        if test_count > shown {
            lines.push(format!("    ... +{} more tests", test_count - shown));
        }
    }
    lines
}

/// True if a search result points at a test/spec file, checking BOTH the anchor
/// AND its real `source_path`. The module-form anchor flattens the directory
/// (`aden://module/flask/typing_route.py#…` for a file that actually lives at
/// `tests/type_check/typing_route.py`), so the anchor alone can hide a fixture's
/// test-ness — the `source_path` is where the `tests/` marker survives. Routing
/// must use this, not bare `is_test_anchor`, so dir-only test files can't win.
fn is_test_result(result: &SearchResult) -> bool {
    if is_test_anchor(&result.anchor) {
        return true;
    }
    // The source_path is relative (`tests/type_check/foo.py`), so prepend a slash
    // before the marker check — several markers (`/tests/`, `/spec/`) are anchored
    // on a leading separator that a relative path lacks at its first segment.
    let src = result.source_path.to_string_lossy();
    if src.is_empty() {
        return false;
    }
    is_test_anchor(&format!("/{src}"))
}

/// A result carrying fewer indexed tokens than this is a thin stub (abstract
/// base method, one-line shim) — real but near-contentless. Routing prefers a
/// substantive symbol over a thin one within the score noise band so `ask`
/// lands on the dispatcher that actually does the work, not its 17-token
/// abstract declaration, before the post-assembly thin-stub guard has to
/// broaden all the way to `mod-project`.
const SUBSTANTIVE_TOKEN_FLOOR: usize = 40;

/// Collect up to `max` distinct anchors that sit within [`ANCHOR_NOISE_BAND`] of
/// the top score and are *not* the already-chosen `primary` (a near-tie set). The
/// list is in rank order, deduped, and excludes the primary so callers can treat
/// it as shallow "also consider" seeds. Returns empty when there is a clear winner.
fn inband_alternate_candidates(primary: &str, results: &[SearchResult], max: usize) -> Vec<String> {
    if results.is_empty() {
        return Vec::new();
    }
    let top_score = results[0].score;
    let alternate_band = ANCHOR_NOISE_BAND.max(top_score.abs() * ALTERNATE_RELATIVE_BAND);
    let primary_source = results
        .iter()
        .find(|result| result.anchor == primary)
        .map(|result| result.source_path.clone());
    let mut sources = HashSet::new();
    if let Some(source) = primary_source.filter(|source| !source.as_os_str().is_empty()) {
        sources.insert(source);
    }
    let mut out: Vec<String> = Vec::new();
    for r in results {
        if (top_score - r.score) > alternate_band {
            break; // results are score-ordered; nothing past here is in-band
        }
        // Skip the primary, dupes, and test fixtures — alternates seed extra
        // context, so a dir-only test file shouldn't pad the answer either.
        if r.anchor == primary
            || out.contains(&r.anchor)
            || is_test_result(r)
            || (!r.source_path.as_os_str().is_empty() && sources.contains(&r.source_path))
        {
            continue;
        }
        out.push(r.anchor.clone());
        if !r.source_path.as_os_str().is_empty() {
            sources.insert(r.source_path.clone());
        }
        if out.len() >= max {
            break;
        }
    }
    out
}

// ── Conceptual / overview routing ───────────────────────────────────────────
//
// Broad questions ("What is X?", "philosophy", "high-level architecture") are
// answered by curated prose, not by whichever implementation symbol happens to
// echo a query token. The signal below is computed BEFORE anchor selection and,
// when it fires, routing prefers substantive prose/doc anchors within the BM25
// noise band. When it does not fire, selection is byte-identical to the default
// path. Everything here is structural (anchor scheme, graph in-degree, token
// counts) — nothing is aden-specific or format-specific.

/// Phrasings that mark a question as a high-level/conceptual one. Matched as
/// substrings of the lowercased question; `("how does", "work")` style pairs
/// are handled separately in [`is_overview_query`].
const OVERVIEW_PHRASES: &[&str] = &[
    "what is",
    "what's",
    "philosophy",
    "overview",
    "high level",
    "high-level",
    "architecture",
    "design",
    "core idea",
    "big picture",
    // problem-statement questions ("what problem does X solve") are identity/
    // motivation questions — answered by prose, not by a symbol named "solve".
    "what problem",
];

/// True if the question contains a token that looks like a concrete code
/// symbol or path: explicit call syntax, snake_case, `::` paths, file paths,
/// dotted attribute access, or interior capitals (camelCase/PascalCase). Such
/// a token is a precise target — the overview preference must stand down and
/// let exact symbol matching win (e.g. "how does resolve_anchor_fuzzy work").
fn has_symbolish_token(question: &str) -> bool {
    if !extract_explicit_symbols(question).is_empty() {
        return true;
    }
    question.split_whitespace().any(|w| {
        let w = w.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != ':' && c != '.');
        w.contains('_')
            || w.contains("::")
            || w.contains('/')
            || (w.contains('.') && !w.ends_with('.'))
            // Interior capitals: "AdenConfig", "dispatchRequest" — but not a
            // capitalized first letter ("Aden"), which is just English.
            || (w.chars().any(|c| c.is_ascii_lowercase())
                && w.chars().skip(1).any(|c| c.is_ascii_uppercase()))
    })
}

/// The overview-question signal: broad intent (General/Explain/Compare), no
/// symbol-like token, and conceptual phrasing. Computed BEFORE anchor
/// selection; when false, routing behavior is unchanged.
pub(crate) fn is_overview_query(question: &str, intent: &QueryIntent) -> bool {
    if !matches!(
        intent,
        QueryIntent::General | QueryIntent::Explain | QueryIntent::Compare
    ) {
        return false;
    }
    if has_symbolish_token(question) {
        return false;
    }
    let q = question.to_lowercase();
    OVERVIEW_PHRASES.iter().any(|p| q.contains(p)) || (q.contains("how does") && q.contains("work"))
}

/// The `<proj>` segment of a scheme-form anchor (`aden://doc/<proj>/…`,
/// `aden://module/<proj>/…`). `None` for legacy short anchors (`mod-*`, …).
fn anchor_project_segment(anchor: &str) -> Option<&str> {
    anchor
        .strip_prefix("aden://doc/")
        .or_else(|| anchor.strip_prefix("aden://module/"))
        .and_then(|r| r.split('/').next())
}

/// Tokens of the dominant (most frequent) project segment across the results —
/// a derivation of "what this project is called" from the corpus itself, with
/// no configuration. Ties break to the lexicographically smaller segment for
/// determinism.
fn dominant_project_tokens(results: &[SearchResult]) -> HashSet<String> {
    let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for r in results {
        if let Some(seg) = anchor_project_segment(&r.anchor) {
            *counts.entry(seg).or_insert(0) += 1;
        }
    }
    let Some((seg, _)) = counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(a.0)))
    else {
        return HashSet::new();
    };
    seg.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_lowercase())
        .collect()
}

/// True when every substantive query token is part of the project's own name
/// ("What is Aden?" reduces to the single token "aden"). For such a question
/// lexical retrieval carries no information — every anchor mentions the project
/// name — so routing should head for the corpus's front door instead of
/// whichever section BM25-noise ranked first.
fn query_is_project_identity(query: &str, results: &[SearchResult]) -> bool {
    let toks: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|s| s.len() >= 3)
        .map(|s| s.to_lowercase())
        .filter(|s| !SYMBOL_STOP_WORDS.contains(&s.as_str()))
        .collect();
    if toks.is_empty() {
        return false;
    }
    let proj = dominant_project_tokens(results);
    !proj.is_empty() && toks.iter().all(|t| proj.contains(t))
}

/// True for the conventional entry-point documents of a corpus: a file whose
/// stem is `readme` or `index` (any extension, any case). The same class of
/// cross-ecosystem convention as the test-path markers in [`is_test_anchor`]:
/// GitHub renders README as the project's front page; `index.*` is the root of
/// virtually every docs tree. `file` is the `<proj>/<relpath>` form returned by
/// [`super::generate::doc_anchor_file`].
fn is_entry_doc_file(file: &str) -> bool {
    let name = file.rsplit('/').next().unwrap_or(file);
    let stem = name.split('.').next().unwrap_or(name).to_ascii_lowercase();
    matches!(stem.as_str(), "readme" | "index")
}

/// Overview-mode anchor selection. Within the BM25 noise band, prefer prose
/// document anchors (`aden://doc/…` scheme) over code symbols:
///
/// 1. Collect the in-band, non-test prose candidates (rank order, deduped).
///    None ⇒ return `None`, and the caller falls through to the default path
///    unchanged.
/// 2. For a project-identity question (every substantive token is the project
///    name), prefer the conventional entry docs (README/index) among them,
///    picking by (cross-reference in-degree, token substance, rank). For any
///    other overview question the top-ranked in-band prose anchor wins — BM25
///    is trusted, only the doc-vs-code preference is applied.
///
/// If the chosen anchor turns out to be a thin structural shell (a bare
/// heading node), the post-assembly fallback in `cmd_ask` broadens WITHIN the
/// document — see the prose-doc arm of the thin-stub handling there.
///
/// Returns `(anchor, reason)`; the reason feeds `--explain`.
fn resolve_anchor_overview(
    query: &str,
    results: &[SearchResult],
    token_count: &dyn Fn(&str) -> usize,
    doc_indegree: &std::collections::HashMap<String, usize>,
) -> Option<(String, String)> {
    if results.is_empty() {
        return None;
    }

    let top_score = results[0].score;

    let mut docs: Vec<&SearchResult> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for r in results {
        if (top_score - r.score) > ANCHOR_NOISE_BAND {
            break; // score-ordered; nothing past here is in-band
        }
        if is_test_result(r) || !AnchorPattern::is_prose_doc(&r.anchor) {
            continue;
        }
        if seen.insert(r.anchor.as_str()) {
            docs.push(r);
        }
    }
    if docs.is_empty() {
        return None;
    }

    let indeg = |anchor: &str| doc_indegree.get(anchor).copied().unwrap_or(0);

    let identity = query_is_project_identity(query, results);
    let (candidate, reason) = if identity {
        let entries: Vec<&&SearchResult> = docs
            .iter()
            .filter(|r| {
                super::generate::doc_anchor_file(&r.anchor)
                    .map(is_entry_doc_file)
                    .unwrap_or(false)
            })
            .collect();
        let (pool, pool_label): (Vec<&&SearchResult>, &str) = if entries.is_empty() {
            (docs.iter().collect(), "in-band prose docs")
        } else {
            (entries, "entry docs (README/index)")
        };
        // Best by (in-degree, substance); earliest (highest score) wins ties —
        // candidates are iterated in rank order and replaced only on a
        // strictly-greater key, mirroring `selection_key`'s tie handling.
        let mut best: Option<&&SearchResult> = None;
        for r in pool {
            let key = |x: &SearchResult| (indeg(&x.anchor), token_count(&x.anchor));
            if best.map(|b| key(r) > key(b)).unwrap_or(true) {
                best = Some(r);
            }
        }
        let chosen = *best?;
        (
            chosen,
            format!(
                "overview: project-identity question; best of {} by (in-degree, substance)",
                pool_label
            ),
        )
    } else {
        (
            docs[0],
            "overview: top-ranked prose doc within the noise band".to_string(),
        )
    };

    Some((candidate.anchor.clone(), reason))
}

/// The canonical anchor of the document containing `anchor`: the SAME-FILE doc
/// anchor with the highest incoming `RelatesTo`/`Documents` in-degree (ties →
/// lexicographically smaller anchor). This is the node the rest of the corpus
/// actually cross-references — prose refs are real graph edges — so it sits
/// inside the reference web and assembles connected context where a bare
/// heading shell assembles almost nothing. `None` when no same-file anchor is
/// referenced at all (or `anchor` itself is already the canonical one).
fn same_file_canonical_anchor(
    anchor: &str,
    doc_indegree: &std::collections::HashMap<String, usize>,
) -> Option<(String, usize)> {
    let file = super::generate::doc_anchor_file(anchor)?;
    // Only an anchor MORE referenced than the current one is "the" canonical
    // node — if the routed anchor already is the file's most-referenced one,
    // there is nothing better within the document.
    let own = doc_indegree.get(anchor).copied().unwrap_or(0);
    doc_indegree
        .iter()
        .filter(|(a, d)| {
            **d > own && a.as_str() != anchor && super::generate::doc_anchor_file(a) == Some(file)
        })
        .max_by(|(a1, d1), (a2, d2)| d1.cmp(d2).then_with(|| a2.cmp(a1)))
        .map(|(a, d)| (a.clone(), *d))
}

/// Incoming `RelatesTo`/`Documents` in-degree for every prose doc anchor — the
/// live "explanatory importance" signal: heavily-referenced documents are the
/// pillar overviews a conceptual question wants. Count edges from the same
/// store or snapshot used by routing and assembly.
fn doc_reference_indegree(
    reader: &GraphReadSession<'_>,
) -> std::collections::HashMap<String, usize> {
    let edge_types = [
        aden_core::EdgeType::RelatesTo,
        aden_core::EdgeType::Documents,
    ];
    let mut counts = reader
        .incoming_counts_by_target(&edge_types)
        .unwrap_or_default();
    counts.retain(|anchor, _| AnchorPattern::is_prose_doc(anchor));
    counts
}

/// Resolve a natural-language query to the best matching anchor.
///
/// Strategy (in order):
///
/// 1. **Explicit call syntax** — `func()` or `Type::method()` in the query
///    is an unambiguous signal.  Match against `#symbol` anchors first.
///
/// 2. **Qualified symbol token match** — query tokens that are ≥3 chars,
///    not in the stop-word list, and exactly match a `#symbol` name in the
///    top results.  Requires the match to appear in a top-20 result.
///
/// 3. **Score-driven selection with tiebreaker** — pick the highest-scoring
///    result.  Within a 5-point noise band, prefer by `AnchorPattern`
///    (Symbol > Adr > Plan > Module > …).
///
/// No hardcoded word→module mappings.  The search index is the source of
/// truth; this function only applies generic structural preferences on top.
fn resolve_anchor_fuzzy(
    query: &str,
    results: &[SearchResult],
    token_count: impl Fn(&str) -> usize,
) -> String {
    resolve_anchor_fuzzy_with_reason(query, results, token_count).0
}

/// [`resolve_anchor_fuzzy`] plus a human-readable label of WHICH selection
/// step produced the anchor — surfaced by `ask --explain`. Identical logic;
/// the wrapper above keeps the established signature for `asm` and the tests.
fn resolve_anchor_fuzzy_with_reason(
    query: &str,
    results: &[SearchResult],
    token_count: impl Fn(&str) -> usize,
) -> (String, &'static str) {
    if results.is_empty() {
        return ("readme".to_string(), "no search results; default readme");
    }

    // Step 1: explicit `func()` syntax — highest confidence.

    let explicit = extract_explicit_symbols(query);
    if !explicit.is_empty() {
        // Search all results (not just top-10) for an exact symbol name match.
        for sym in &explicit {
            if let Some(hit) = results.iter().find(|r| {
                r.anchor
                    .rsplit('#')
                    .next()
                    .map(|fragment| {
                        let lower = fragment.to_lowercase();
                        lower == *sym
                            || lower.rsplit(['.', ':']).find(|part| !part.is_empty())
                                == Some(sym.as_str())
                    })
                    .unwrap_or(false)
            }) {
                return (
                    hit.anchor.clone(),
                    "explicit call syntax in query matched a symbol anchor exactly",
                );
            }
        }
    }

    // Step 2: qualified token match — tokens that are specific enough to be
    // symbol names (≥3 chars, not a stop word, not a single common letter).
    // Tokens are STEMMED (via the same stemmer the BM25 index uses) before the
    // symbol-name comparison so "how does the indexing work" fast-paths to a
    // symbol named `index`, consistent with the BM25 stem path. We keep both the
    // raw lowercase form and its stem, so an exact symbol match still wins even
    // when the symbol name itself doesn't stem cleanly.
    let query_tokens: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|s| s.len() >= 3 && !SYMBOL_STOP_WORDS.contains(&s.to_lowercase().as_str()))
        .flat_map(|s| {
            let lower = s.to_lowercase();
            let stemmed = aden_index::tokenize(s);
            std::iter::once(lower).chain(stemmed)
        })
        .collect();

    // Selection key shared by Step 2 (symbol-token matches) and Step 3 (score
    // band), most-significant first:
    //   1. structural pattern (Symbol > Module > …) — a real symbol always beats
    //      a module overview;
    //   2. substantiveness — among same-pattern candidates, a symbol with real
    //      content beats a thin stub (17-token abstract base method), so `ask`
    //      lands on the dispatcher rather than its abstract declaration.
    // Candidates are iterated in score-descending order and replaced only on a
    // strictly-greater key, so the earliest (highest BM25 score) wins ties.
    let selection_key = |r: &SearchResult| {
        (
            AnchorPattern::from_anchor(&r.anchor).tiebreak(),
            (token_count(&r.anchor) >= SUBSTANTIVE_TOKEN_FLOOR) as u8,
        )
    };
    let pick_best = |best: Option<&SearchResult>, r: &SearchResult| -> bool {
        match best {
            // keep existing on tie (earlier == higher score); replace on greater
            Some(b) => selection_key(r) > selection_key(b),
            None => true,
        }
    };

    // Step 2 selection: among the (non-test) results whose symbol name matches a
    // query token, choose by `selection_key` rather than taking the first hit —
    // otherwise a thin abstract `View.dispatch_request` short-circuits routing
    // before the substantive `Flask.dispatch_request` is ever considered. A
    // test-file symbol must not win here just because its name echoes a query
    // word; it falls through to the relaxation fallback if nothing better exists.
    let symbol_token_match = |result: &SearchResult| -> bool {
        if is_test_result(result) || AnchorPattern::is_prose_doc(&result.anchor) {
            return false;
        }
        // A generic word that happens to occur in a symbol name must not
        // override a clearly winning prose document ("format a project" used
        // to jump from README#Running to convert_message_format_to_*). Explicit
        // call syntax was handled above; implicit matches only arbitrate an
        // actual score ambiguity.
        if AnchorPattern::is_prose_doc(&results[0].anchor)
            && !AnchorPattern::is_prose_doc(&result.anchor)
            && !has_symbolish_token(query)
            && (results[0].score - result.score)
                > ANCHOR_NOISE_BAND.max(results[0].score.abs() * ALTERNATE_RELATIVE_BAND)
        {
            return false;
        }
        let Some((_, sym)) = result.anchor.split_once('#') else {
            return false;
        };
        if sym.len() < 3 {
            return false;
        }
        let sym_lower = sym.to_lowercase();
        if SYMBOL_STOP_WORDS.contains(&sym_lower.as_str()) {
            return false;
        }
        let sym_stem = aden_index::tokenize(&sym_lower);
        query_tokens.contains(&sym_lower)
            || sym_stem.iter().any(|st| query_tokens.contains(st))
            || sym_lower
                .split(['.', ':'])
                .filter(|part| part.len() >= 3)
                .any(|part| query_tokens.iter().any(|token| token == part))
    };
    let mut step2_best: Option<&SearchResult> = None;
    for result in results.iter().take(20).filter(|r| symbol_token_match(r)) {
        if pick_best(step2_best, result) {
            step2_best = Some(result);
        }
    }
    if let Some(hit) = step2_best {
        return (
            hit.anchor.clone(),
            "query token matched a symbol name (structural tiebreak among matches)",
        );
    }

    // Step 3: score-driven selection with structural tiebreaker.
    // Within a 5-point noise band of the top score, prefer Symbol over Module.
    // Exception: do NOT select a symbol anchor whose bare name is a stop word
    // (e.g. the query "How does error handling work?" must not route to `#Error`
    // just because BM25 ranked it highest — "error" is a stop word and the user
    // was asking a general question, not asking about a specific Error type).
    let top_score = results[0].score;
    let noise_band = ANCHOR_NOISE_BAND;

    // Helper: true if anchor is a symbol whose bare name is a stop word.
    let is_stopword_symbol = |anchor: &str| -> bool {
        if let Some(sym) = anchor.rsplit('#').next()
            && anchor.contains('#')
        {
            return SYMBOL_STOP_WORDS.contains(&sym.to_lowercase().as_str());
        }
        false
    };

    // First pass: pick best within noise band (by the shared `selection_key`),
    // excluding stop-word symbols and test-file symbols (which carry a name but
    // little explanatory content).
    let mut best: Option<&SearchResult> = None;
    for r in results
        .iter()
        .filter(|r| (top_score - r.score) <= noise_band)
        .filter(|r| !is_stopword_symbol(&r.anchor))
        .filter(|r| !is_test_result(r))
    {
        if pick_best(best, r) {
            best = Some(r);
        }
    }

    // Fallback: if every in-band candidate was a stop-word or test symbol, relax
    // and take the structurally-preferred top result (the query may genuinely be
    // about the test suite, or there may simply be nothing else to offer).
    if let Some(best) = best {
        return (
            best.anchor.clone(),
            "best within score noise band (structural tiebreak + substantiveness)",
        );
    }
    let relaxed = results
        .iter()
        .max_by_key(|r| AnchorPattern::from_anchor(&r.anchor).tiebreak())
        .unwrap_or(&results[0]);
    (
        relaxed.anchor.clone(),
        "all in-band candidates were test/stop-word symbols; relaxed to structurally-best result",
    )
}

pub fn cmd_check(
    path: &Path,
    severity: &str,
    json: bool,
    max_issues: Option<usize>,
) -> Result<(), Box<dyn std::error::Error>> {
    if !path.is_dir() {
        return Err(Box::new(super::AgentCliError::new(
            "invalid_args",
            "check takes a directory (the project), not a file",
            "run `aden check .` — check validates the project graph, not individual files",
        )));
    }

    let min_severity = match severity.to_lowercase().as_str() {
        "suggest" => 0,
        "warn" => 1,
        "forbid" => 2,
        _ => {
            return Err(format!(
                "Invalid severity '{}': use Suggest, Warn, or Forbid",
                severity
            )
            .into());
        }
    };

    let messages = perform_check(path)?;
    let (errors, warnings, info) = crate::util::classify_check_messages(&messages);
    let policy = aden_policy::audit_policy(path);
    let fails = !errors.is_empty() || (!warnings.is_empty() && min_severity <= 1);

    // Machine-readable for the global `-j/--json` flag (MCP Phase 2B envelope).
    if json {
        let cap = max_issues.unwrap_or(20);
        let summary = crate::util::build_gate_summary(&errors, &warnings, &info, !fails, cap);
        let outcome = crate::commands::outcome::OutcomeEnvelope::evaluated(
            errors.len() + if min_severity <= 1 { warnings.len() } else { 0 },
            if min_severity <= 1 { 0 } else { warnings.len() },
            if errors.is_empty() {
                "healthy"
            } else {
                "unhealthy"
            },
            crate::commands::outcome::policy_label(policy.violations.len(), policy.unwired),
            "not_evaluated",
        );
        let env = serde_json::json!({
            "ok": summary.ok,
            "counts": summary.counts,
            "top_issues": summary.top_issues,
            "truncated": summary.truncated,
            "policy_mode": policy.mode,
            "policy_violations": policy.violations,
            "policy_unwired": policy.unwired,
            "result": outcome,
        });
        println!("{}", serde_json::to_string(&env)?);
        if fails {
            std::process::exit(1);
        }
        return Ok(());
    }

    if let Some(cap) = max_issues {
        let summary = crate::util::build_gate_summary(&errors, &warnings, &info, !fails, cap);
        println!("{}", crate::util::gate_summary_line(&summary));
        for issue in &summary.top_issues {
            println!("{issue}");
        }
        if fails {
            std::process::exit(1);
        }
        return Ok(());
    }

    let mut exit_code = 0i32;
    for msg in &messages {
        if msg.starts_with("ERROR:") {
            // ERROR maps to Forbid (severity 2)
            if min_severity <= 2 {
                eprintln!("{msg}");
                exit_code = 1;
            } else {
                println!("{msg}");
            }
        } else if msg.starts_with("WARNING:") {
            // WARNING maps to Warn (severity 1)
            if min_severity <= 1 {
                eprintln!("{msg}");
                exit_code = 1;
            } else {
                println!("{msg}");
            }
        } else {
            println!("{msg}");
        }
    }

    if exit_code != 0 {
        std::process::exit(exit_code);
    }
    Ok(())
}

#[derive(Clone)]
pub struct AsmOptions {
    pub path: PathBuf,
    pub from: String,
    pub depth: usize,
    pub budget: usize,
    pub edge_types: Vec<aden_core::EdgeType>,
    pub out: Option<PathBuf>,
    pub format: String,
    pub silent: bool,
    pub auto: bool,
    pub strict: bool,
    pub inspect: bool,
    pub select: bool,
    pub include_tags: Vec<String>,
    pub exclude_tags: Vec<String>,
    pub attributes: Vec<String>,
}

/// Scales `avg_score` into the additive budget multiplier for `--auto`.
const AUTO_BOOST_SCALE: f64 = 2.0;
/// Ceiling on the boost; with scale 2.0 the effective budget tops out at ×4.
const AUTO_BOOST_MAX: f64 = 3.0;
/// Hard cap on the auto-scaled budget, in tokens.
const AUTO_BUDGET_CAP: usize = 32_000;

/// Compute the `--auto` effective token budget from a base budget and the
/// average search relevance.
///
/// Smooth (un-truncated) boost: intermediate relevance scales continuously
/// instead of snapping to integer buckets. The boost is `avg_score * SCALE`
/// clamped to `[0, AUTO_BOOST_MAX]`, the budget is multiplied by `1 + boost`,
/// rounded once, and capped at [`AUTO_BUDGET_CAP`]. With the default scale of
/// 2.0 and max of 3.0 the effective budget tops out at ×4 of the base.
fn auto_boosted_budget(base: usize, avg_score: f64) -> usize {
    let boost = (avg_score * AUTO_BOOST_SCALE).clamp(0.0, AUTO_BOOST_MAX);
    ((base as f64 * (1.0 + boost)).round() as usize).min(AUTO_BUDGET_CAP)
}

#[derive(Debug)]
pub(crate) enum SymbolResolutionError {
    Ambiguous {
        input: String,
        candidates: Vec<String>,
        path: std::path::PathBuf,
    },
    NotFound {
        input: String,
        suggestions: Vec<String>,
        path: std::path::PathBuf,
    },
}

impl SymbolResolutionError {
    fn next_actions(&self) -> Vec<serde_json::Value> {
        match self {
            Self::Ambiguous {
                candidates, path, ..
            } => candidates
                .iter()
                .take(3)
                .filter_map(|anchor| {
                    super::next_actions::inspect(
                        anchor,
                        path,
                        "Inspect this candidate before choosing a target",
                    )
                })
                .collect(),
            Self::NotFound { input, path, .. } => {
                super::next_actions::search(input, path, "Search source for the unresolved target")
                    .into_iter()
                    .collect()
            }
        }
    }

    pub(crate) fn machine_json(&self) -> serde_json::Value {
        match self {
            Self::Ambiguous {
                input, candidates, ..
            } => serde_json::json!({
                "schema_version": 1,
                "next_actions": self.next_actions(),
                "error": {
                    "code": "ambiguous_symbol",
                    "input": input,
                    "message": self.to_string(),
                    "candidates": candidates,
                }
            }),
            Self::NotFound {
                input, suggestions, ..
            } => serde_json::json!({
                "schema_version": 1,
                "next_actions": self.next_actions(),
                "error": {
                    "code": "anchor_not_found",
                    "input": input,
                    "message": self.to_string(),
                    "suggestions": suggestions,
                }
            }),
        }
    }
}

impl std::fmt::Display for SymbolResolutionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ambiguous {
                input, candidates, ..
            } => {
                let listed = candidates
                    .iter()
                    .map(|candidate| format!("  - {candidate}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                write!(
                    formatter,
                    "Ambiguous symbol '{input}'.\nCandidates:\n{listed}\nRecovery: inspect the candidates before retrying with one exact anchor."
                )
            }
            Self::NotFound {
                input, suggestions, ..
            } => {
                let hint = if suggestions.is_empty() {
                    String::new()
                } else {
                    format!(
                        "\nSuggestions:\n{}",
                        suggestions
                            .iter()
                            .map(|candidate| format!("  - {candidate}"))
                            .collect::<Vec<_>>()
                            .join("\n")
                    )
                };
                write!(
                    formatter,
                    "Symbol or anchor '{input}' not found.{hint}\nRecovery: search source to identify a canonical target."
                )
            }
        }?;
        for action in self.next_actions() {
            if let Some(command) = action["command"].as_str() {
                write!(formatter, "\n  {}", crate::util::sanitize_terminal(command))?;
            }
        }
        Ok(())
    }
}

impl std::error::Error for SymbolResolutionError {}

fn check_publication_revision(
    expected: Option<&str>,
    observed: Option<&str>,
) -> Result<(), &'static str> {
    if expected.is_some() && expected != observed {
        return Err("graph publication changed during the command; retry the read");
    }
    Ok(())
}

fn open_verified_read_session(path: &Path) -> (Option<String>, GraphReadSession<'_>) {
    if std::env::var_os("ADEN_STORE").is_some() || aden_paths::resolve_read_store(path).1 {
        return (None, GraphReadSession::open(path));
    }
    if let Some(expected) = crate::indexer::fresh::published_revision(path) {
        let reader = GraphReadSession::open_for_revision_verified(path, &expected, |bytes| {
            crate::indexer::fresh::snapshot_matches_revision(bytes, &expected)
        });
        (Some(expected), reader)
    } else {
        (None, GraphReadSession::open(path))
    }
}

fn verify_read_publication(path: &Path, expected: Option<&str>) -> Result<(), &'static str> {
    if expected.is_some() {
        let observed = crate::indexer::fresh::published_revision(path);
        check_publication_revision(expected, observed.as_deref())?;
    }
    Ok(())
}

fn augment_verified_read_json_observed(
    value: serde_json::Value,
    expected: Option<&str>,
    obs: &super::generate::ReadObservation,
) -> Result<serde_json::Value, &'static str> {
    let value = super::analysis::augment_observed(value, obs);
    check_publication_revision(
        expected,
        value["context_receipt"]["graph_revision"].as_str(),
    )?;
    Ok(value)
}

fn augment_verified_read_json(
    path: &Path,
    value: serde_json::Value,
    expected: Option<&str>,
) -> Result<serde_json::Value, &'static str> {
    let value = augment_read_json(path, value);
    check_publication_revision(
        expected,
        value["context_receipt"]["graph_revision"].as_str(),
    )?;
    Ok(value)
}

fn required_anchor_result(
    path: &Path,
    input: &str,
    resolution: aden_graph::cache::AnchorResolution,
) -> Result<String, Box<dyn std::error::Error>> {
    use aden_graph::cache::AnchorResolution;

    match resolution {
        AnchorResolution::Exact(anchor) | AnchorResolution::Unique { anchor } => Ok(anchor),
        AnchorResolution::Ambiguous { candidates } => Err(SymbolResolutionError::Ambiguous {
            input: input.to_string(),
            candidates,
            path: path.to_path_buf(),
        }
        .into()),
        AnchorResolution::NotFound { suggestions } => Err(SymbolResolutionError::NotFound {
            input: input.to_string(),
            suggestions,
            path: path.to_path_buf(),
        }
        .into()),
    }
}

fn symbolish_tokens(question: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for token in question.split_whitespace().map(|word| {
        // Strip sentence punctuation at the edges while preserving symbol
        // separators inside the token (`Type::method`, `path/file`, `a.b`).
        word.trim_matches(|c: char| !c.is_alphanumeric() && c != '_')
    }) {
        if token.len() >= 3
            && (token.contains('_')
                || token.contains("::")
                || token.contains('/')
                || (token.contains('.') && !token.ends_with('.')))
            && !tokens.iter().any(|known| known == token)
        {
            tokens.push(token.to_string());
        }
    }
    tokens
}

fn render_not_found_advisory(input: &str, suggestions: &[String]) -> String {
    let suggestions = suggestions.iter().take(8).cloned().collect::<Vec<_>>();
    format!(
        "// Symbol resolution advisory (not a traversal target)\n\
         // Input [[{input}]] was not found exactly. Suggestions are bounded to up to 8 and ranked deterministically by edit distance, then canonical anchor.\n\
         // Suggestions are never selected automatically as structural traversal targets; inspect one before retrying.\n\
         // Resolver implementation: crates/aden-graph/src/cache.rs (analyze_anchor_list / typo_anchor_suggestions).\n\
         // Suggested canonical anchors: {}",
        suggestions.join(", ")
    )
}

fn asks_about_symbol_recovery(question: &str) -> bool {
    let lower = question.to_ascii_lowercase();
    [
        "misspell",
        "typo",
        "not found",
        "unknown symbol",
        "suggestion",
        "did you mean",
    ]
    .iter()
    .any(|signal| lower.contains(signal))
}

/// A pinned exact symbol normally expands through its implementation. Questions
/// about downstream behavior also need the bounded incoming side of the graph:
/// callers and users that depend on the symbol's contract. This is deliberately
/// phrasing-based and only affects an already exact/unique `--from` target; it
/// never turns an ambiguous or fuzzy candidate into a traversal seed.
fn asks_for_consumer_context(question: &str) -> bool {
    let lower = question.to_ascii_lowercase();
    [
        "caller",
        "calls ",
        "called by",
        "consumer",
        "used by",
        "depend on",
        "depends on",
        "impact",
        "affected by",
        "affect ",
        "protect ",
        "guard ",
    ]
    .iter()
    .any(|signal| lower.contains(signal))
}

fn resolution_advisory(reader: &GraphReadSession<'_>, question: &str) -> Option<String> {
    use aden_graph::cache::AnchorResolution;

    if !asks_about_symbol_recovery(question) {
        return None;
    }
    symbolish_tokens(question)
        .into_iter()
        .find_map(|input| match reader.resolve_anchor(&input) {
            AnchorResolution::NotFound { suggestions } if !suggestions.is_empty() => {
                Some(render_not_found_advisory(&input, &suggestions))
            }
            _ => None,
        })
}

fn prepend_bounded_advisory(body: &str, advisory: &str, budget: usize) -> String {
    let separator = "\n\n---\n\n";
    let max_bytes = budget.saturating_mul(4);
    if advisory.len() >= max_bytes {
        let mut end = max_bytes;
        while end > 0 && !advisory.is_char_boundary(end) {
            end -= 1;
        }
        return advisory[..end].to_string();
    }
    let available = max_bytes.saturating_sub(advisory.len() + separator.len());
    let mut end = body.len().min(available);
    while end > 0 && !body.is_char_boundary(end) {
        end -= 1;
    }
    if end == 0 {
        advisory.to_string()
    } else {
        format!("{advisory}{separator}{}", &body[..end])
    }
}

pub fn cmd_asm(opts: AsmOptions) -> Result<(), Box<dyn std::error::Error>> {
    use aden_asm::traverse::{AssemblyOptions, assemble, assemble_adg};

    if !opts.path.is_dir() {
        return Err("asm requires a directory path".into());
    }
    if opts.strict && opts.inspect {
        return Err("--strict cannot be combined with --inspect: inspection output is not a context assembly and has no bounded serialization contract".into());
    }
    if opts.strict && opts.out.is_some() {
        return Err("--strict cannot be combined with --out: strict mode bounds the serialized stdout response; omit --out and capture stdout instead".into());
    }
    validate_strict_budget(opts.strict, opts.budget)?;
    let machine_format = !opts.inspect && matches!(opts.format.as_str(), "adg" | "json");
    let _stale_hint = super::StaleHintGuard::new(&opts.path, opts.strict || machine_format);
    let use_optimistic = opts.format == "json" && !opts.inspect;

    let outcome = super::generate::run_with_optimistic_freshness(
        &opts.path,
        super::generate::FreshPolicy::Explore,
        use_optimistic,
        || -> Result<_, Box<dyn std::error::Error>> {
            super::generate::require_graph_ready(&opts.path)?;

            let auto_index = (opts.auto && !opts.strict)
                .then(|| load_or_build_index(&opts.path))
                .transpose()?;
            let (expected_revision, reader, initial_resolution) = {
                let _trace = crate::read_trace::span(crate::read_trace::Stage::AnchorResolve);
                let (expected_revision, reader) = open_verified_read_session(&opts.path);
                let resolution = reader.resolve_anchor(&opts.from);
                (expected_revision, reader, resolution)
            };
            let (from_anchor, effective_budget, info_msg) = if let Some(index) = auto_index {
                let results = query_index(&index, &opts.from);
                // Exact anchors and unique natural names both take precedence over
                // fuzzy routing. The lexical results still feed the budget boost.
                use aden_graph::cache::AnchorResolution;
                let resolved = if matches!(
                    initial_resolution,
                    AnchorResolution::Exact(_) | AnchorResolution::Unique { .. }
                ) {
                    opts.from.clone()
                } else {
                    resolve_anchor_fuzzy(&opts.from, &results, |a| index.doc_token_count(a))
                };
                let info_msg = (resolved != opts.from)
                    .then(|| format!("INFO: Resolved '{}' → '{}'", opts.from, resolved));
                let budget = if results.is_empty() {
                    opts.budget
                } else {
                    let avg_score: f64 =
                        results.iter().map(|r| r.score).sum::<f64>() / results.len() as f64;
                    // Smooth (un-truncated) boost: intermediate relevance scales
                    // continuously instead of snapping to integer buckets. The ×4
                    // high-relevance ceiling is preserved via AUTO_BOOST_MAX.
                    auto_boosted_budget(opts.budget, avg_score)
                };
                (resolved, budget, info_msg)
            } else {
                (opts.from.clone(), opts.budget, None)
            };

            // Resolve the anchor against the store (cheap — no full-graph load). A bare
            // symbol/module name resolves to a single full anchor by `#suffix` match;
            // unknown/ambiguous is a hard error. We never silently substitute a fuzzy
            // match — emitting an unrelated node is the worst failure mode for an LLM.
            let resolution = if from_anchor == opts.from {
                initial_resolution
            } else {
                let _trace = crate::read_trace::span(crate::read_trace::Stage::AnchorResolve);
                reader.resolve_anchor(&from_anchor)
            };
            let resolved_anchor = required_anchor_result(&opts.path, &from_anchor, resolution)?;

            // Stream the read path: load only the neighborhood reachable from the start
            // within depth, not the entire graph. At kernel scale a full load OOMs / takes
            // tens of seconds; this fetches just the documents it actually traverses.
            let graph = {
                let _trace = crate::read_trace::span(crate::read_trace::Stage::GraphLoad);
                reader.assembly_neighborhood(&resolved_anchor, opts.depth, &opts.edge_types)?
            };
            drop(reader);

            if opts.inspect {
                verify_read_publication(&opts.path, expected_revision.as_deref())?;
                println!("=== Context Assembly Inspection ===");
                println!("Start: {}", resolved_anchor.clone());
                println!("Depth: {}", opts.depth);
                println!(
                    "Budget: {} tokens (auto={}, strict={})",
                    effective_budget, opts.auto, opts.strict
                );
                println!("\n=== Nodes to be included ===");

                let mut visited = std::collections::HashSet::new();
                let mut queue = std::collections::VecDeque::new();
                if let Some(start_idx) = graph.get_index(&resolved_anchor) {
                    queue.push_back((start_idx, 0usize));
                    while let Some((node, d)) = queue.pop_front() {
                        if visited.contains(&node) || d > opts.depth {
                            continue;
                        }
                        visited.insert(node);
                        println!("  [{}] {}", d, graph.graph[node].doc.anchor);
                        for neighbor in graph.graph.neighbors_directed(node, Direction::Outgoing) {
                            if !visited.contains(&neighbor) {
                                queue.push_back((neighbor, d + 1));
                            }
                        }
                    }
                }
                if let Some(msg) = info_msg {
                    eprintln!("{msg}");
                }
                return Ok((None, None));
            }

            // llm_mode=true is the default. Only raw AsciiDoc (--format aden) disables it.
            let llm_mode = opts.format != "aden";

            // Opt-in query-aware selection (`--select`): gather the neighborhood, then
            // select to budget by relevance to `--from` rather than walking by structural
            // priority. Benched (assembly_ab harness) to pull query-relevant deep nodes
            // into tight budgets that the structural walk never reaches (Go: 0/3 -> 3/3),
            // signal-agnostic so the cheap BM25 score is enough. Default OFF: the off-topic
            // safety gate is the open rank-calibration problem, so this stays explicit.
            // Compute the relevance map AND its cross-query calibrated confidence together
            // (one index load, one query). The confidence is the off-topic safety gate: when
            // the query has no good match (low best-cosine), gather-then-select defers to the
            // structural walk instead of churning the bundle on noise. `None` (BM25-only / no
            // model) leaves the gate at full strength, the prior behavior.
            let (relevance, relevance_confidence) = if opts.select {
                let index = load_or_build_index(&opts.path)?;
                let map: std::collections::HashMap<String, f32> = query_index(&index, &opts.from)
                    .into_iter()
                    .map(|r| (r.anchor, r.score as f32))
                    .collect();
                let conf = query_relevance_confidence(&index, &opts.from);
                ((!map.is_empty()).then_some(map), conf)
            } else {
                (None, None)
            };
            let relevance_select = relevance.is_some();

            let assembly_budget = if opts.strict && opts.format == "json" {
                // Leave room for the versioned freshness receipt and JSON envelope.
                // The final serializer still enforces the exact caller budget; this
                // reserve prevents a normal full assembly from collapsing to the tiny
                // incomplete receipt merely because trustworthy metadata was added.
                effective_budget.saturating_sub(128)
            } else {
                effective_budget
            };
            let asm_opts = AssemblyOptions {
                start_anchor: resolved_anchor,
                max_depth: opts.depth,
                token_budget: assembly_budget,
                edge_types: opts.edge_types.clone(),
                block_filter: Vec::new(),
                include_tags: opts.include_tags.clone(),
                exclude_tags: opts.exclude_tags.clone(),
                attributes: opts.attributes.clone(),
                llm_mode,
                hydrate_root: Some(find_project_root(&opts.path)),
                relevance,
                relevance_select,
                // Off-topic safety gate, validated on the assembly_ab harness (two languages,
                // recall-neutral) before wiring here. `--select` stays opt-in until a broader
                // multi-language eval justifies flipping the default.
                relevance_confidence,
            };

            let (output, obs) = match opts.format.as_str() {
                "adg" => (assemble_adg(&graph, &asm_opts)?, None),
                "json" => {
                    let documents: serde_json::Value =
                        serde_json::from_str(&assemble_adg(&graph, &asm_opts)?)?;
                    let payload = serde_json::json!({
                        "schema_version": 1,
                        "documents": documents,
                    });
                    let obs = super::generate::observe_read_freshness(&opts.path);
                    let env = augment_verified_read_json_observed(
                        payload,
                        expected_revision.as_deref(),
                        &obs,
                    )?;
                    (serde_json::to_string(&env)?, Some(obs))
                }
                "aden" | "llm" => (assemble(&graph, &asm_opts)?, None),
                _ => {
                    return Err(format!(
                "Unknown format: '{}'. Use 'json' (default), 'llm', 'adg', or 'aden' (raw AsciiDoc).",
                opts.format
            )
            .into());
                }
            };

            if opts.format != "json" {
                verify_read_publication(&opts.path, expected_revision.as_deref())?;
            }
            Ok((Some((output, effective_budget, info_msg)), obs))
        },
    )?;

    let Some((output, effective_budget, info_msg)) = outcome else {
        return Ok(());
    };
    if let Some(msg) = info_msg {
        eprintln!("{msg}");
    }
    if let Some(out_path) = &opts.out {
        std::fs::write(out_path, &output)?;
        println!("Written assembly to {}", out_path.display());
    } else if opts.format == "json" {
        // JSON is the only asm shape a resident read worker may capture.
        if opts.strict {
            crate::read_worker::emit_machine_body_raw(strict_serialized_response(
                &output,
                effective_budget,
            ));
        } else if opts.silent {
            crate::read_worker::emit_machine_body_raw(output);
        } else {
            crate::read_worker::emit_machine_body(output);
        }
    } else if opts.strict {
        print!("{}", strict_serialized_response(&output, effective_budget));
    } else if opts.silent {
        print!("{output}");
    } else {
        println!("{output}");
    }
    // ADG keeps its bare array. The JSON envelope already carries freshness.
    if opts.format == "adg" && super::generate::read_index_stale(&opts.path) {
        eprintln!("{}", super::generate::STALE_HINT);
    }
    Ok(())
}

/// Phase 6 (provenance): annotate a query-result node with the edge type(s) that
/// reached it and whether any is *inferred* — an embedding-derived edge
/// (`SimilarTo`, from the dense similarity pass, per Phase 2) rather than an edge
/// authored in source/markup or parsed from structure. Note `inferred` is
/// narrower than "semantic": authored conceptual edges (`Mentions`, `IsA`,
/// `PartOf`) are semantic but NOT inferred, so they read as hard facts here.
/// Purely additive: only inserts keys, so existing JSON consumers are unaffected.
pub(crate) fn annotate_edge_provenance(node: &mut serde_json::Value, via: &[aden_core::EdgeType]) {
    if let Some(obj) = node.as_object_mut() {
        let names: Vec<serde_json::Value> = via
            .iter()
            .map(|e| serde_json::Value::String(format!("{:?}", e)))
            .collect();
        let inferred = via.iter().any(|e| e.is_inferred());
        obj.insert(
            "via_edge_types".to_string(),
            serde_json::Value::Array(names),
        );
        obj.insert("inferred".to_string(), serde_json::Value::Bool(inferred));
    }
}

pub struct QueryOptions<'a> {
    pub path: &'a Path,
    pub from: Option<&'a str>,
    pub edge_type: Option<&'a str>,
    pub depth: usize,
    pub backlinks: Option<&'a str>,
    pub impact: Option<&'a str>,
    pub format: &'a str,
    pub max_results: Option<usize>,
    pub exclude_tests: bool,
}

pub fn cmd_query(opts: QueryOptions) -> Result<(), Box<dyn std::error::Error>> {
    let QueryOptions {
        path,
        from,
        edge_type,
        depth,
        backlinks,
        impact,
        format,
        max_results,
        exclude_tests,
    } = opts;
    if !path.is_dir() {
        return Err("query requires a directory path".into());
    }
    let _stale_hint = super::StaleHintGuard::new(path, format == "json");

    let mode_count = from.is_some() as u8 + backlinks.is_some() as u8 + impact.is_some() as u8;
    if mode_count != 1 {
        return Err("exactly one of --from, --backlinks, or --impact must be specified".into());
    }

    let machine_body = super::generate::run_with_optimistic_freshness(
        path,
        super::generate::FreshPolicy::Explore,
        format == "json",
        || -> Result<_, Box<dyn std::error::Error>> {
            super::generate::require_graph_ready(path)?;

            // Resolve exact anchors and unique natural symbol names before loading a
            // graph. Ambiguity is a hard error with deterministic recovery candidates.
            let (expected_revision, reader, from, backlinks, impact) = {
                let _trace = crate::read_trace::span(crate::read_trace::Stage::AnchorResolve);
                let (expected_revision, reader) = open_verified_read_session(path);
                let resolve =
                    |input| required_anchor_result(path, input, reader.resolve_anchor(input));
                let from = from.map(resolve).transpose()?;
                let backlinks = backlinks.map(resolve).transpose()?;
                let impact = impact.map(resolve).transpose()?;
                (expected_revision, reader, from, backlinks, impact)
            };

            let mut results = Vec::new();
            let result_limit = max_results.unwrap_or(usize::MAX);
            let mut truncated = false;

            // Parse the --edge-type filter once up front so every mode (--from,
            // --backlinks, --impact) can honor it.
            let filter_type = if let Some(et) = edge_type {
                let valid = valid_edge_types().join(", ");
                Some(
                    parse_single_edge_type(et)
                        .ok_or_else(|| format!("invalid edge type: '{}'. Valid: {}", et, valid))?,
                )
            } else {
                None
            };

            // Resolution and traversal share one request-scoped store handle. Reverse
            // and impact queries use keyed adjacency reads too; loading a whole graph
            // merely to answer a bounded neighborhood scales with unrelated code.
            let graph = {
                let _trace = crate::read_trace::span(crate::read_trace::Stage::GraphLoad);
                let impact_types = crate::util::impact_edge_types();
                let edge_types: Vec<_> = match (&impact, filter_type) {
                    (_, Some(edge_type)) => vec![edge_type],
                    (Some(_), None) => impact_types.to_vec(),
                    (None, None) => Vec::new(),
                };
                let traversal_depth = if impact.is_some()
                    && filter_type.is_some_and(|edge_type| !impact_types.contains(&edge_type))
                {
                    0
                } else {
                    depth
                };
                reader.into_query_neighborhood(
                    from.as_deref()
                        .or(backlinks.as_deref())
                        .or(impact.as_deref())
                        .unwrap(),
                    traversal_depth,
                    if backlinks.is_some() {
                        Direction::Incoming
                    } else {
                        Direction::Outgoing
                    },
                    &edge_types,
                    backlinks.is_some() && filter_type.is_none(),
                    result_limit,
                )?
            };

            // Collect the edge types of ALL parallel edges from `a` to `b`. petgraph is a
            // multigraph, so a single (a -> b) pair may carry several edges of different
            // types; `find_edge` would return an arbitrary one. Callers test whether ANY
            // edge matches the desired type/filter (mirrors `traverse::ordered_neighbors`).
            let edges_between = |a, b| -> Vec<aden_core::EdgeType> {
                graph
                    .graph
                    .edges_connecting(a, b)
                    .map(|e| e.weight().edge_type)
                    .collect()
            };

            if let Some(anchor) = &from {
                let start_idx = graph.get_index(anchor).ok_or_else(|| {
                    format!(
                        "Anchor '{}' not found. Run 'aden list .' to see available anchors.",
                        anchor
                    )
                })?;

                let mut visited = HashSet::new();
                let mut queue = VecDeque::new();
                visited.insert(start_idx);
                queue.push_back((start_idx, 0usize));
                if result_limit == 0 {
                    truncated = true;
                } else {
                    results.push(node_to_json(&graph.graph[start_idx], 0));
                }

                'from_traversal: while let Some((node, d)) = queue.pop_front() {
                    // Do not discover a node beyond the requested hop limit. Checking
                    // `d > depth` here was one hop too late: a depth-N node still
                    // enqueued and emitted all of its depth-(N+1) neighbors.
                    if d >= depth {
                        continue;
                    }
                    let mut neighbors: Vec<_> = graph
                        .graph
                        .neighbors_directed(node, Direction::Outgoing)
                        .collect();
                    neighbors.sort_by(|&a, &b| {
                        is_test_document(&graph.graph[a].doc)
                            .cmp(&is_test_document(&graph.graph[b].doc))
                            .then_with(|| graph.graph[a].doc.anchor.cmp(&graph.graph[b].doc.anchor))
                    });
                    for neighbor in neighbors {
                        let is_test = is_test_document(&graph.graph[neighbor].doc);
                        if exclude_tests && is_test {
                            continue;
                        }
                        // A (node -> neighbor) pair may carry several parallel edges of
                        // different types (e.g. Calls AND Documents). `find_edge` returns
                        // an arbitrary one, so a node could be wrongly skipped. Check ALL
                        // edges between the pair and keep the neighbor if ANY edge matches
                        // the filter (mirrors `traverse::ordered_neighbors`).
                        let via = edges_between(node, neighbor);
                        let passes = match filter_type {
                            Some(ft) => via.contains(&ft),
                            None => true,
                        };
                        if !passes {
                            continue;
                        }
                        if visited.insert(neighbor) {
                            if results.len() >= result_limit {
                                truncated = true;
                                break 'from_traversal;
                            }
                            let mut nj = node_to_json(&graph.graph[neighbor], d + 1);
                            if is_test {
                                nj["is_test"] = serde_json::json!(true);
                            }
                            annotate_edge_provenance(&mut nj, &via);
                            results.push(nj);
                            queue.push_back((neighbor, d + 1));
                        }
                    }
                }
            } else if let Some(anchor) = &backlinks {
                let target_idx = graph.get_index(anchor).ok_or_else(|| {
                    format!(
                        "Anchor '{}' not found. Run 'aden list .' to see available anchors.",
                        anchor
                    )
                })?;
                let mut visited = HashSet::new();
                let mut queue = VecDeque::new();
                visited.insert(target_idx);
                queue.push_back((target_idx, 0usize));
                if result_limit == 0 {
                    truncated = true;
                } else {
                    results.push(node_to_json(&graph.graph[target_idx], 0));
                }

                // `--backlinks` is the reverse-direction counterpart to `--from`.
                // Honor the same depth contract instead of silently returning exactly
                // one hop regardless of the caller's requested limit.
                'backlinks_traversal: while let Some((node, d)) = queue.pop_front() {
                    if d >= depth {
                        continue;
                    }
                    let mut neighbors: Vec<_> = graph
                        .graph
                        .neighbors_directed(node, Direction::Incoming)
                        .collect();
                    neighbors.sort_by(|&a, &b| {
                        is_test_document(&graph.graph[a].doc)
                            .cmp(&is_test_document(&graph.graph[b].doc))
                            .then_with(|| graph.graph[a].doc.anchor.cmp(&graph.graph[b].doc.anchor))
                    });
                    for neighbor in neighbors {
                        let is_test = is_test_document(&graph.graph[neighbor].doc);
                        if exclude_tests && is_test {
                            continue;
                        }
                        // Honor --edge-type: keep an incoming neighbor only if at least one
                        // edge from it to the target matches the requested type. Check ALL
                        // parallel edges (a source may link via several edge types).
                        let via = edges_between(neighbor, node);
                        if let Some(ft) = filter_type
                            && !via.contains(&ft)
                        {
                            continue;
                        }
                        // Default backlinks answer "what references this?", not "what
                        // container owns this?" Following containment from a symbol to
                        // its module and project makes depth-3 MCP calls fan out across
                        // nearly the entire repository. Keep structural membership
                        // available when the caller explicitly requests that edge type.
                        if filter_type.is_none()
                            && !via.is_empty()
                            && via.iter().all(|edge| {
                                matches!(
                                    edge,
                                    aden_core::EdgeType::Contains | aden_core::EdgeType::PartOf
                                )
                            })
                        {
                            continue;
                        }
                        if visited.insert(neighbor) {
                            if results.len() >= result_limit {
                                truncated = true;
                                break 'backlinks_traversal;
                            }
                            let mut nj = node_to_json(&graph.graph[neighbor], d + 1);
                            if is_test {
                                nj["is_test"] = serde_json::json!(true);
                            }
                            annotate_edge_provenance(&mut nj, &via);
                            results.push(nj);
                            queue.push_back((neighbor, d + 1));
                        }
                    }
                }
            } else if let Some(anchor) = &impact {
                let start_idx = graph.get_index(anchor).ok_or_else(|| {
                    format!(
                        "Anchor '{}' not found. Run 'aden list .' to see available anchors.",
                        anchor
                    )
                })?;
                // The one shared impact SET (util.rs) — local copies of this list have
                // drifted twice (viz, understand); never inline it again.
                let impact_types = crate::util::impact_edge_types();

                let mut visited = HashSet::new();
                let mut queue = VecDeque::new();
                visited.insert(start_idx);
                queue.push_back((start_idx, 0usize));
                if result_limit == 0 {
                    truncated = true;
                } else {
                    results.push(node_to_json(&graph.graph[start_idx], 0));
                }

                'impact_traversal: while let Some((node, d)) = queue.pop_front() {
                    // Keep impact reach bounded too. Previously this branch did not
                    // inspect `depth` at all, so a depth-1 MCP request could traverse
                    // the entire downstream graph.
                    if d >= depth {
                        continue;
                    }
                    let mut neighbors: Vec<_> = graph
                        .graph
                        .neighbors_directed(node, Direction::Outgoing)
                        .collect();
                    neighbors.sort_by(|&a, &b| {
                        is_test_document(&graph.graph[a].doc)
                            .cmp(&is_test_document(&graph.graph[b].doc))
                            .then_with(|| graph.graph[a].doc.anchor.cmp(&graph.graph[b].doc.anchor))
                    });
                    for neighbor in neighbors {
                        let is_test = is_test_document(&graph.graph[neighbor].doc);
                        if exclude_tests && is_test {
                            continue;
                        }
                        // Parallel edges: keep the neighbor if ANY edge between the pair
                        // is an impact edge, instead of testing only `find_edge`'s
                        // arbitrary pick.
                        let via = edges_between(node, neighbor);
                        // An explicit filter narrows impact dependencies; it must not
                        // be ignored or expand this mode to non-impact edge types.
                        let passes = match filter_type {
                            Some(ft) => impact_types.contains(&ft) && via.contains(&ft),
                            None => via.iter().any(|et| impact_types.contains(et)),
                        };
                        if !passes {
                            continue;
                        }
                        if visited.insert(neighbor) {
                            if results.len() >= result_limit {
                                truncated = true;
                                break 'impact_traversal;
                            }
                            let mut nj = node_to_json(&graph.graph[neighbor], d + 1);
                            if is_test {
                                nj["is_test"] = serde_json::json!(true);
                            }
                            annotate_edge_provenance(&mut nj, &via);
                            results.push(nj);
                            queue.push_back((neighbor, d + 1));
                        }
                    }
                }
            }

            let mut source_files = std::collections::HashMap::new();
            for item in &results {
                if let Some(a) = item["anchor"].as_str()
                    && let Some(idx) = graph.get_index(a)
                    && let Some(sf) = graph.graph[idx].doc.attributes.get("source_file")
                {
                    source_files.insert(a.to_string(), sf.clone());
                }
            }
            drop(graph);
            let relationship = if backlinks.is_some() {
                serde_json::json!({"direction": "incoming", "label": "Used by / potentially affected"})
            } else if from.is_some() {
                serde_json::json!({"direction": "outgoing", "label": "Outgoing relationships"})
            } else {
                serde_json::json!({"direction": "outgoing", "label": "Depends on"})
            };
            let mut next_actions: Vec<_> = if truncated {
                results
            .iter()
            .filter_map(|item| item["anchor"].as_str())
            .filter(|anchor| {
                Some(*anchor)
                    != from
                        .as_deref()
                        .or(backlinks.as_deref())
                        .or(impact.as_deref())
            })
            .take(3)
            .filter_map(|anchor| {
                super::next_actions::inspect(
                    anchor,
                    path,
                    "Inspect a returned relationship; this does not enumerate omitted results",
                )
            })
            .collect()
            } else if results.is_empty() {
                from.as_deref().or(backlinks.as_deref()).or(impact.as_deref())
            .and_then(|anchor| super::next_actions::inspect(anchor, path, "Inspect the target and its source; an empty graph result does not prove absence"))
            .into_iter().collect()
            } else {
                Vec::new()
            };
            if truncated && next_actions.is_empty() {
                next_actions.extend(
                    from.as_deref()
                        .or(backlinks.as_deref())
                        .or(impact.as_deref())
                        .and_then(|anchor| {
                            super::next_actions::inspect(
                                anchor,
                                path,
                                "Inspect the target; the query result limit omitted relationships",
                            )
                        }),
                );
            }
            let seed_anchor = from
                .as_deref()
                .or(backlinks.as_deref())
                .or(impact.as_deref());
            match format {
                "table" => {
                    verify_read_publication(path, expected_revision.as_deref())?;
                    println!("{}", super::analysis::SUMMARY);
                    println!(
                        "{} ({})",
                        relationship["label"].as_str().unwrap_or_default(),
                        relationship["direction"].as_str().unwrap_or_default()
                    );
                    let lines = format_grouped_relations_human_with_files(
                        &results,
                        seed_anchor,
                        true,
                        &source_files,
                    );
                    if lines.is_empty() {
                        println!("  (none)");
                    } else {
                        for line in lines {
                            println!("{line}");
                        }
                    }
                    super::next_actions::print(&next_actions);
                }
                "json" => {
                    let returned = results.len();
                    let mut prod_count = 0usize;
                    let mut test_count = 0usize;
                    for item in &results {
                        if item.get("depth").and_then(serde_json::Value::as_u64) == Some(0) {
                            continue;
                        }
                        if item.get("is_test").and_then(serde_json::Value::as_bool) == Some(true) {
                            test_count += 1;
                        } else {
                            prod_count += 1;
                        }
                    }
                    let mut payload = serde_json::json!({
                        "schema_version": 1,
                        "items": results,
                        "returned": returned,
                        "limit": max_results,
                        "truncated": truncated,
                        "result_state": if truncated { "truncated" } else { "complete" },
                        "relationship": relationship,
                        "next_actions": next_actions,
                    });
                    if test_count > 0 {
                        payload["counts"] = serde_json::json!({
                            "prod": prod_count,
                            "test": test_count,
                        });
                    }
                    let obs = super::generate::observe_read_freshness(path);
                    let env = augment_verified_read_json_observed(
                        payload,
                        expected_revision.as_deref(),
                        &obs,
                    )?;
                    return Ok((Some(serde_json::to_string_pretty(&env)?), Some(obs)));
                }
                _ => {
                    verify_read_publication(path, expected_revision.as_deref())?;
                    println!("{}", serde_json::to_string_pretty(&results)?);
                }
            }
            Ok((None, None))
        },
    )?;
    if let Some(body) = machine_body {
        crate::read_worker::emit_machine_body(body);
    }
    Ok(())
}

/// Intent classification helpers.
///
/// Scores EVERY [`QueryIntent`] against the question and picks the highest,
/// rather than first-match. This fixes two defects of the old chain: missing
/// synonyms (e.g. "impact", "what breaks", "callers") and greedy shadowing
/// (a generic "what is" no longer beats a specific "what is affected by …").
///
/// Single-word keywords match whole words in the question's token set, with a
/// stem-lite `starts_with` for keywords ≥4 chars (so `fail`→`fails`/`failing`,
/// `break`→`breaks`). Multi-word phrases (containing a space) match as
/// substrings of the full lowercased question.
/// True if query word `word` is the short keyword `kw` (`<4` chars) or one of
/// its common inflected forms (`-s`, `-es`, `-ed`, `-d`, `-ing`, with a doubled
/// final consonant variant). Deliberately conservative: it matches `use`→`uses`/
/// `used`/`using` but NOT unrelated longer words like `user` or `useful`.
fn is_short_inflection(word: &str, kw: &str) -> bool {
    if word == kw {
        return true;
    }
    if !word.starts_with(kw) {
        return false;
    }
    let suffix = &word[kw.len()..];
    matches!(suffix, "s" | "es" | "ed" | "d" | "ing")
        // doubled-consonant forms: run→running, sum→summed
        || (kw.chars().last().is_some_and(|c| c.is_ascii_alphabetic())
            && suffix.len() >= 4
            && suffix.starts_with(kw.chars().last().unwrap())
            && matches!(&suffix[1..], "ed" | "ing"))
}

pub fn classify_intent(question: &str) -> QueryIntent {
    use QueryIntent::*;

    let q = question.to_lowercase();
    let words: HashSet<&str> = q
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();

    // (single-word keywords, multi-word phrases) per intent. Phrases are
    // matched by substring on the full string; single words by whole-word
    // (with a stem-lite prefix match for words ≥4 chars).
    let intents: &[(QueryIntent, &[&str], &[&str])] = &[
        (
            Debug,
            &[
                "fail",
                "error",
                "panic",
                "crash",
                "broken",
                "break",
                "bug",
                "wrong",
                "overshoot",
                "hang",
                "debug",
                "troubleshoot",
                "diagnose",
            ],
            &["doesn't work", "not working", "why is", "why does"],
        ),
        (
            Usage,
            &["usage", "example"],
            &["how do i", "how to", "how can i", "how should i use"],
        ),
        (
            Refactor,
            &[
                "refactor",
                "rewrite",
                "rename",
                "restructure",
                "extract",
                "simplify",
            ],
            &["clean up", "move ", "split "],
        ),
        (
            Impact,
            &[
                "depend",
                "dependency",
                "caller",
                "consumer",
                "affected",
                "affect",
                "impact",
                "downstream",
                "references",
                "ripple",
            ],
            &[
                "blast radius",
                "what uses",
                "who calls",
                "what calls",
                "what breaks",
                "what is affected",
                "if i change",
                "if i modify",
            ],
        ),
        (
            Explain,
            &["explain", "describe", "overview", "purpose"],
            &["what is", "what does", "how does", "what's"],
        ),
        (
            List,
            &["list", "enumerate"],
            &["show me all", "give me a list", "what are all"],
        ),
        (
            Compare,
            &["compare", "versus", "differ"],
            &["vs ", "difference between"],
        ),
        (
            // Count's signal is the leading phrase ("how many", "number of",
            // "count of"). The bare word "total" was dropped: it is far more
            // often incidental English ("the total impact of X") than a counting
            // request, and as a single-word tie it wrongly pulled Impact/Debug
            // questions into a depth-1 tally.
            Count,
            &[],
            &["how many", "number of", "count of"],
        ),
    ];

    // Score every intent.
    let scores: Vec<usize> = intents
        .iter()
        .map(|(_, keywords, phrases)| {
            let mut score = 0usize;
            for kw in *keywords {
                let hit = words.contains(kw)
                    || (kw.len() >= 4 && words.iter().any(|w| w.starts_with(kw)))
                    // Short keywords (<4 chars) only got an exact-word match, so
                    // `use` missed `uses`/`used`/`using`. Allow the keyword plus a
                    // small set of inflectional suffixes — tight enough to avoid
                    // matching unrelated longer words (`user`, `useful`).
                    || (kw.len() < 4
                        && words.iter().any(|w| is_short_inflection(w, kw)));
                if hit {
                    score += 1;
                }
            }
            for phrase in *phrases {
                if q.contains(phrase) {
                    score += 1;
                }
            }
            score
        })
        .collect();

    let max_score = scores.iter().copied().max().unwrap_or(0);
    // General is the only intent chosen when nothing matched.
    if max_score == 0 {
        return General;
    }

    // Tie/fallback priority order. Among intents tied for the highest score,
    // pick the one earliest here. Count precedes Impact so a counting question
    // that co-mentions an Impact word ("how many callers does X have") resolves
    // to Count (a depth-1 tally) rather than a depth-3 blast-radius traversal;
    // pure Impact questions ("blast radius of X", no Count phrase) outscore Count
    // and are unaffected by the relative order.
    const PRIORITY: &[QueryIntent] = &[
        Debug, Count, Impact, Refactor, Usage, Compare, List, Explain,
    ];
    let tied = |variant: &QueryIntent| -> bool {
        intents.iter().zip(scores.iter()).any(|((iv, ..), s)| {
            *s == max_score && std::mem::discriminant(iv) == std::mem::discriminant(variant)
        })
    };
    for variant in PRIORITY {
        if tied(variant) {
            return variant.clone();
        }
    }
    General
}

pub fn edge_types_for_intent(intent: &QueryIntent) -> Vec<aden_core::EdgeType> {
    use aden_core::EdgeType::*;
    // Include both code edges AND semantic edges for all intents.
    // NOTE: `PartOf` is deliberately excluded — it is the symbol->module
    // containment edge, and traversing it turns every module into a hub that
    // drags in all sibling symbols (and their doc code-blocks), flooding the
    // context. Module-level overviews are still available via
    // `aden asm --from mod-<name>` (which traverses all edges by default).
    // `Mentions` rides with the semantic set: from a prose anchor it hops to
    // the code symbols the prose names (Wave 2) — exactly the doc→code bridge
    // conceptual answers need, and harmless from code anchors (no outgoing
    // Mentions there).
    let semantic = vec![
        IsA,
        RelatesTo,
        SimilarTo,
        AssociatedWith,
        Explains,
        Mentions,
    ];
    let mut edges: Vec<aden_core::EdgeType> = match intent {
        // Emitter-less edge types (Constrains/Invokes) were trimmed from every
        // intent set (ADR-007 §1): naming a type with zero live edges filters
        // nothing and reads like coverage.
        QueryIntent::Debug => vec![Documents, Calls, Requires]
            .into_iter()
            .chain(semantic.clone())
            .collect(),
        // `Demonstrates` on usage/explain intents pulls a doc listing that
        // exercises the symbol into context — the "working example" payoff.
        QueryIntent::Usage => vec![Uses, Requires, Documents, Demonstrates]
            .into_iter()
            .chain(semantic.clone())
            .collect(),
        QueryIntent::Explain => vec![Uses, Calls, Implements, Documents, Demonstrates]
            .into_iter()
            .chain(semantic.clone())
            .collect(),
        QueryIntent::Refactor => vec![Calls, Uses, Mutates, Supersedes, Amends]
            .into_iter()
            .chain(semantic.clone())
            .collect(),
        QueryIntent::Impact => vec![Uses, Calls]
            .into_iter()
            .chain(semantic.clone())
            .collect(),
        QueryIntent::List => vec![Uses, Documents]
            .into_iter()
            .chain(semantic.clone())
            .collect(),
        QueryIntent::Compare => vec![Uses, Documents]
            .into_iter()
            .chain(semantic.clone())
            .collect(),
        QueryIntent::Count => vec![Documents, Uses]
            .into_iter()
            .chain(semantic.clone())
            .collect(),
        QueryIntent::General => vec![Uses, Documents].into_iter().chain(semantic).collect(),
    };
    // Module containment used to ride on `Documents` edges (module→symbol); those are
    // now typed `Contains`. Any intent that traversed `Documents` to reach a module's
    // members must also traverse `Contains`, or top-down overviews would go dark.
    if edges.contains(&Documents) && !edges.contains(&Contains) {
        edges.push(Contains);
    }
    // The call graph is the densest, most useful relationship for code questions,
    // so it must be traversable for EVERY intent — not just Explain/Refactor.
    if !edges.contains(&Calls) {
        edges.push(Calls);
    }
    edges
}

pub fn depth_for_intent(intent: &QueryIntent) -> usize {
    // Depths match the documented strategy table (docs/commands.adoc). Shallow
    // traversal keeps the assembled context dense and on-topic; budget still
    // bounds total size, but a tight depth keeps what's included relevant.
    match intent {
        QueryIntent::Debug => 3,
        QueryIntent::Usage => 2,
        QueryIntent::Explain => 2,
        QueryIntent::Refactor => 4,
        QueryIntent::Impact => 3,
        QueryIntent::List => 2,
        QueryIntent::Compare => 3,
        QueryIntent::Count => 1,
        QueryIntent::General => 2,
    }
}

pub fn block_filter_for_intent(intent: &QueryIntent) -> Vec<aden_asm::traverse::BlockKind> {
    use aden_asm::traverse::BlockKind::*;
    match intent {
        QueryIntent::Debug => vec![Table, Admonition, Paragraph],
        QueryIntent::Usage => vec![Listing, Table, DescriptionList],
        QueryIntent::Explain => vec![Paragraph, Table, Listing],
        QueryIntent::Refactor => vec![Table, Admonition, Paragraph],
        QueryIntent::Impact => vec![Table, Listing],
        QueryIntent::List => vec![Table, Listing, DescriptionList],
        QueryIntent::Compare => vec![Paragraph, Table],
        QueryIntent::Count => vec![Table, Listing],
        QueryIntent::General => vec![Paragraph, Table, Listing, Admonition, DescriptionList],
    }
}

/// Assembled output below this substantive-token estimate is treated as a thin
/// stub — the anchor resolved to a bare declaration with no useful content.
/// `ask` escalates through the rendering/topology ladder (see `cmd_ask`) when
/// this threshold is not met; the effective floor scales with the budget as
/// `max(THIN_STUB_TOKEN_THRESHOLD, budget / 10)`.
const THIN_STUB_TOKEN_THRESHOLD: usize = 150;

/// Substantive-token estimate of an assembled body: the byte-based estimator
/// (`bytes.div_ceil(4)`, the same one the assembler budgets with) applied to
/// the body MINUS the line classes that carry no explanatory value — blank
/// lines, `---` separators, `//` header/meta lines, bare-title lines (a line
/// that is only a symbol/module name), and `calls:` scaffolding. Raw byte
/// length rewarded callee tables and bare titles (the bulk-as-substance trap),
/// letting a near-empty assembly pass for substantial. Mirrors the density
/// eval's definition (`scripts/eval_ask_density.py`) so the floor checked here
/// is the metric the gates measure.
fn substantive_token_estimate(body: &str) -> usize {
    let is_bare_title = |t: &str| {
        !t.is_empty()
            && t.chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | ':' | '-' | '.' | '#' | '/'))
    };
    let bytes: usize = body
        .lines()
        .filter(|line| {
            let t = line.trim();
            !(t.is_empty()
                || t == "---"
                || t.starts_with("//")
                || t.starts_with("calls:")
                || is_bare_title(t))
        })
        .map(|line| line.len() + 1)
        .sum();
    bytes.div_ceil(4)
}

/// Clamp an already-rendered response to Aden's public byte-based token budget.
///
/// Assembly accounts for its own separators, but command-level framing and
/// future supplements are independent producers. This boundary helper is the
/// last line of defense for `ask --strict`: it preserves UTF-8 validity and
/// guarantees `response.len().div_ceil(4) <= budget`.
const MINIMAL_INCOMPLETE_RECEIPT: &str =
    r#"{"context_receipt":{"schema_version":1},"incomplete":true}"#;
const MIN_STRICT_BUDGET: usize = 15;

fn validate_strict_budget(strict: bool, budget: usize) -> Result<(), Box<dyn std::error::Error>> {
    if strict && budget < MIN_STRICT_BUDGET {
        return Err(format!(
            "--strict requires --budget >= {MIN_STRICT_BUDGET} so the minimal incomplete receipt can fit"
        )
        .into());
    }
    Ok(())
}

/// Serialize an agent-facing strict response at the final boundary.
///
/// Never cut a UTF-8/JSON/ADG/AsciiDoc response at an arbitrary byte. When an
/// upstream producer exceeds its contract (or has no useful result), return a
/// complete, machine-readable incomplete receipt instead.
fn strict_serialized_response(response: &str, budget: usize) -> String {
    // At the minimum budget only the receipt is guaranteed meaningful. A
    // renderer may otherwise emit a syntactically complete but semantically
    // empty shell (`[\n\n]`, a title, or separators) and imply completeness.
    if budget > MIN_STRICT_BUDGET
        && !response.trim().is_empty()
        && response.len().div_ceil(4) <= budget
    {
        response.to_string()
    } else {
        debug_assert!(MINIMAL_INCOMPLETE_RECEIPT.len().div_ceil(4) <= budget);
        MINIMAL_INCOMPLETE_RECEIPT.to_string()
    }
}

fn prepend_provenance_if_fits(response: &str, source: &str, budget: usize) -> String {
    if source.is_empty() || response.contains(source) {
        return response.to_string();
    }
    let header = format!("// source: {source}\n");
    if (header.len() + response.len()).div_ceil(4) <= budget {
        return format!("{header}{response}");
    }

    // Prose aliases can render twice at the front (`alias\n\nalias\nTitle`).
    // Replace only that redundant chrome with compact provenance when a normal
    // header has no headroom. The replacement must not grow the response.
    let Some(first_end) = response.find('\n') else {
        return response.to_string();
    };
    let leader = &response[..first_end];
    let duplicate = format!("\n{leader}\n");
    let remainder = &response[first_end + 1..];
    if leader.is_empty() || !remainder.starts_with(&duplicate) {
        return response.to_string();
    }
    let consumed = first_end + 1 + duplicate.len();
    let basename = Path::new(source)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(source);
    let compact = format!("@{basename}\n\n");
    if compact.len() > consumed {
        return response.to_string();
    }
    let candidate = format!("{compact}{}", &response[consumed..]);
    if candidate.len().div_ceil(4) <= budget {
        candidate
    } else {
        response.to_string()
    }
}

/// For a thin-routed anchor, find its functional community and return richer
/// replacement-seed candidates: `(seeds, label, member_count)`, with `seeds`
/// ranked by RELEVANCE to the question (BM25-scored against it), never by
/// degree: degree ≠ relevance, and picking the cluster's highest-degree hub
/// (its center of gravity) re-created the M14 hub-over-leaf bias at the
/// fallback layer — swapping a correctly-routed leaf for whatever
/// `mod-`adjacent giant anchors the community. Synthetic `mod-*` hub nodes,
/// test anchors, and the anchor itself are excluded; unranked members score 0
/// and lose ties lexicographically, so the ranking is deterministic. The
/// caller tries seeds in order and keeps the first whose assembly is actually
/// substantive. Returns `None` when the anchor isn't in a multi-member
/// community.
fn community_seeds_for(
    path: &Path,
    reader: &GraphReadSession<'_>,
    anchor: &str,
    question: &str,
    max_seeds: usize,
) -> Option<(Vec<String>, String, usize)> {
    let communities = {
        let graph = reader.full_graph().ok()?;
        aden_graph::community::detect_communities(&graph, 1.0)
    };
    let group = communities
        .into_iter()
        .find(|c| c.iter().any(|a| a == anchor))?;
    if group.len() < 2 {
        return None;
    }
    let idx = load_or_build_index(path).ok()?;
    let results = query_index(&idx, question);
    let score_of = |a: &str| {
        results
            .iter()
            .find(|r| r.anchor == a)
            .map(|r| r.score)
            .unwrap_or(0.0)
    };
    // Test-ness must be judged by the real source path too: the module-form
    // anchor flattens the directory (`…/mcp_flag_parity.rs#…` for a file in
    // `tests/`), exactly the [`is_test_result`] caveat.
    let is_test_member = |a: &str| {
        is_test_anchor(a)
            || anchor_source_file(reader, a)
                .map(|f| is_test_source_path(&f))
                .unwrap_or(false)
    };
    let mut members: Vec<&String> = group
        .iter()
        .filter(|a| !a.starts_with("mod-") && a.as_str() != anchor && !is_test_member(a))
        .collect();
    members.sort_by(|a, b| {
        score_of(b)
            .partial_cmp(&score_of(a))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.cmp(b))
    });
    let seeds: Vec<String> = members.into_iter().take(max_seeds).cloned().collect();
    if seeds.is_empty() {
        return None;
    }
    let label = crate::commands::communities::dominant_module(&group);
    let n = group.len();
    Some((seeds, label, n))
}

/// The real source file of an anchor, from the store document's `source_file`
/// attribute (best-effort; `None` when the store/document/attribute is absent).
/// `ask --explain` uses it so a bare doc anchor can be judged by the file it
/// lives in (e.g. `…#philosophy` → `docs/philosophy.adoc`).
fn anchor_source_file(reader: &GraphReadSession<'_>, anchor: &str) -> Option<String> {
    reader
        .document(anchor)
        .ok()??
        .attributes
        .remove("source_file")
}

/// Routing transparency payload for `ask --explain`: top candidates with the
/// signals selection actually used, which path decided, and whether the
/// thin-stub fallback swapped (or was suppressed). Printed in the same `// `
/// comment style as the summary block (`asm --inspect` is the model).
#[derive(Default)]
struct AskExplain {
    overview_engaged: bool,
    overview_note: String,
    decision: String,
    fallback: String,
    candidates: Vec<String>,
}

/// Assembles a seed anchor's neighborhood at a given depth/budget/block filter,
/// optionally folding in the seed's callers (incoming Calls/Uses). Holds the
/// per-`ask` invariants (edge types, default block filter, hydration root,
/// search relevance) so the thin-stub escalation ladder can re-assemble a seed
/// many ways without re-threading them. Hydration is always on: `ask` answers
/// from real source bodies, not just stored summaries (the store never holds
/// function bodies).
struct AskAssembler<'a> {
    reader: &'a GraphReadSession<'a>,
    edge_types: Vec<aden_core::EdgeType>,
    block_filter: Vec<aden_asm::traverse::BlockKind>,
    hydrate_root: PathBuf,
    relevance: Option<std::collections::HashMap<String, f32>>,
}

impl AskAssembler<'_> {
    /// Core assembly helper — returns (text, included_anchors) so callers can
    /// resolve source files for baseline estimation without a second traversal.
    fn assemble_seed_with(
        &self,
        seed: &str,
        seed_depth: usize,
        seed_budget: usize,
        filter: &[aden_asm::traverse::BlockKind],
        with_callers: bool,
    ) -> Result<(String, Vec<String>), Box<dyn std::error::Error>> {
        use aden_asm::traverse::{AssemblyOptions, assemble_with_anchors_mmr};
        let graph = if with_callers {
            self.reader.assembly_neighborhood_with_callers(
                seed,
                seed_depth,
                &self.edge_types,
                // Incoming context worth folding in: callers/users, plus doc
                // listings that exercise the seed (Demonstrates runs
                // listing→symbol, so a symbol's working examples sit on its
                // incoming side — Wave 2's "show me an example" payoff).
                // `Mentions` is deliberately NOT folded: a prose name-drop is
                // a hint, and 16 caller slots are better spent on real code.
                &[
                    aden_core::EdgeType::Calls,
                    aden_core::EdgeType::Uses,
                    aden_core::EdgeType::Demonstrates,
                ],
                // Test fixtures assert, they don't explain — same policy that
                // keeps them from winning routing, judged by BOTH the anchor
                // and the real source path (anchors flatten `tests/` away).
                &|a, src| !is_test_anchor(a) && !src.map(is_test_source_path).unwrap_or(false),
            )?
        } else {
            self.reader
                .assembly_neighborhood(seed, seed_depth, &self.edge_types)?
        };
        let opts = AssemblyOptions {
            start_anchor: seed.to_string(),
            max_depth: seed_depth,
            token_budget: seed_budget,
            edge_types: self.edge_types.clone(),
            block_filter: filter.to_vec(),
            include_tags: Vec::new(),
            exclude_tags: Vec::new(),
            attributes: Vec::new(),
            llm_mode: true, // aden ask always targets an LLM — emit clean prose
            hydrate_root: Some(self.hydrate_root.clone()),
            relevance: self.relevance.clone(),
            relevance_select: false,
            relevance_confidence: None,
        };
        // Prune near-duplicate neighbors before they spend budget. τ=0.8 skips
        // only genuine near-dups (≥80% token overlap); the headroom probe showed
        // this alters 42–100% of hubs, trading redundant context for distinct.
        Ok(assemble_with_anchors_mmr(&graph, &opts, Some(0.8))?)
    }

    /// Convenience wrapper for callers that only need the assembled text.
    fn assemble_seed_str(
        &self,
        seed: &str,
        seed_depth: usize,
        seed_budget: usize,
        filter: &[aden_asm::traverse::BlockKind],
        with_callers: bool,
    ) -> Result<String, Box<dyn std::error::Error>> {
        self.assemble_seed_with(seed, seed_depth, seed_budget, filter, with_callers)
            .map(|(text, _)| text)
    }

    /// Assemble at the intent's default block filter with callers off.
    fn assemble_seed(
        &self,
        seed: &str,
        seed_depth: usize,
        seed_budget: usize,
    ) -> Result<String, Box<dyn std::error::Error>> {
        self.assemble_seed_str(seed, seed_depth, seed_budget, &self.block_filter, false)
    }
}

/// Render the `--explain` routing trace: the signals selection used, which path
/// decided, and whether the thin-stub fallback swapped or was suppressed. The
/// `Primary` line is the routed anchor BEFORE any fallback; the summary's
/// `Anchor` line is the FINAL anchor — when they differ, `Fallback` says why.
/// (Format consumed by scripts/eval_corpus.py --mode ask.)
fn print_ask_explain(
    xp: &AskExplain,
    intent: &QueryIntent,
    intent_was_overridden: bool,
    primary_anchor: &str,
    primary_source: Option<&str>,
) {
    println!("// ── Ask Routing Explain ─────────────────────────");
    println!(
        "//   Intent   : {:?}{}",
        intent,
        if intent_was_overridden {
            " (override)"
        } else {
            ""
        }
    );
    println!("//   Overview : {}", xp.overview_note);
    if !xp.candidates.is_empty() {
        println!(
            "//   Candidates (top {}, * = within alternate band max({}, {:.0}% of top score)):",
            xp.candidates.len(),
            ANCHOR_NOISE_BAND,
            ALTERNATE_RELATIVE_BAND * 100.0
        );
        for line in &xp.candidates {
            println!("//     {}", line);
        }
    }
    println!("//   Decision : {}", xp.decision);
    println!("//   Fallback : {}", xp.fallback);
    match primary_source {
        Some(src) if !src.is_empty() => {
            println!("//   Primary  : {} (source: {})", primary_anchor, src)
        }
        _ => println!("//   Primary  : {}", primary_anchor),
    }
}

/// Reject question shapes that a one-anchor retrieval primitive cannot answer
/// honestly. `ask` is intentionally a bounded context router, not a repository
/// auditor. Failing small here avoids spending thousands of tokens on a locally
/// relevant answer that looks like evidence for a global conclusion.
fn ask_scope_mismatch(question: &str) -> Option<(&'static str, &'static str)> {
    let normalized = question
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();

    let repository_wide = [
        "repository-wide",
        "repo-wide",
        "codebase-wide",
        "across the repository",
        "across the repo",
        "across the codebase",
        "entire repository",
        "entire repo",
        "entire codebase",
        "whole repository",
        "whole repo",
        "whole codebase",
        "overall architecture",
    ];
    if repository_wide
        .iter()
        .any(|phrase| normalized.contains(phrase))
    {
        return Some((
            "repository_wide",
            "ask retrieves a bounded neighborhood around one primary anchor, so it cannot support repository-wide conclusions",
        ));
    }

    let exhaustive = [
        "find all ",
        "list all ",
        "show all ",
        "every issue",
        "every problem",
        "every vulnerability",
        "complete list",
        "all security issues",
        "all vulnerabilities",
        "all performance issues",
        "remaining work",
        "work remains",
        "what remains",
        "what is left to do",
        "list the public api",
    ];
    if exhaustive.iter().any(|phrase| normalized.contains(phrase)) {
        return Some((
            "exhaustive",
            "ask cannot prove completeness from a bounded graph neighborhood",
        ));
    }

    let ranking_or_audit = [
        "security audit",
        "performance audit",
        "architecture audit",
        "audit the ",
        "most complex",
        "most complexity",
        "biggest problem",
        "biggest issue",
        "weakest part",
        "best part",
        "worst part",
    ];
    if ranking_or_audit
        .iter()
        .any(|phrase| normalized.contains(phrase))
    {
        return Some((
            "comparative_audit",
            "ask cannot rank or audit a repository from one routed anchor",
        ));
    }

    None
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_ask(
    path: &Path,
    question: &str,
    from_override: Option<&str>,
    budget: usize,
    model: Option<&str>,
    intent_override: Option<QueryIntent>,
    depth_override: Option<usize>,
    edge_types_override: Option<Vec<aden_core::EdgeType>>,
    expand: bool,
    strict: bool,
    explain: bool,
    json_output: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if !path.is_dir() {
        return Err("ask requires a directory path".into());
    }
    if strict && model.is_some() {
        return Err("--strict cannot be combined with --model: model output is generated outside Aden's serialized context budget".into());
    }
    validate_strict_budget(strict, budget)?;

    // A pinned anchor makes even a broadly-worded question bounded. Without a
    // pin, reject question shapes that would turn one local retrieval into a
    // misleading global claim. Do this before auto-indexing: narrowing guidance
    // should be immediate and cheap even in a cold repository.
    if from_override.is_none()
        && let Some((kind, reason)) = ask_scope_mismatch(question)
    {
        let recovery = [
            "Ask about one named symbol, file, subsystem, or relationship.",
            "Use `aden grep <pattern>` for independent evidence, then `aden locate`/`aden query` for each anchor.",
            "Pin a known anchor with `aden ask --from <anchor> <question>` when one bounded neighborhood is intended.",
        ];
        let next_actions: Vec<_> = super::next_actions::tree(
            path,
            "Choose a source file or symbol to narrow this question",
        )
        .into_iter()
        .collect();
        if json_output {
            let payload = augment_read_json(
                path,
                serde_json::json!({
                    "schema_version": 1,
                    "result_state": "needs_narrowing",
                    "question": question,
                    "question_fit": kind,
                    "reason": reason,
                    "context": "",
                    "recovery": recovery,
                    "next_actions": next_actions,
                    "strict": strict,
                }),
            );
            let serialized = serde_json::to_string(&payload)?;
            if strict && serialized.len() > budget.saturating_mul(4) {
                print!("{MINIMAL_INCOMPLETE_RECEIPT}");
            } else {
                print!("{serialized}");
            }
        } else {
            println!("This question needs narrowing ({kind}).");
            println!("{reason}.");
            println!("Try:");
            for tip in recovery {
                println!("  - {tip}");
            }
            super::next_actions::print(&next_actions);
        }
        return Ok(());
    }

    super::ensure_fresh(path);
    super::generate::require_graph_ready(path)?;
    let json_context = json_output && model.is_none();
    let _stale_hint = super::StaleHintGuard::new(path, strict || json_output);

    // Intent is classified up front so the overview signal can feed ANCHOR
    // SELECTION (the historical gap: intent only shaped traversal AFTER the
    // anchor was already chosen). Pure function — computing it earlier changes
    // nothing else.
    let intent_was_overridden = intent_override.is_some();
    let intent = intent_override.unwrap_or_else(|| classify_intent(question));

    let mut xp = AskExplain::default();

    // Step 1: Resolve question to an anchor via search, or use override.
    // `ask` is the fuzzy "answer my question well" path. Capture average search
    // relevance so an explicit --expand can scale the budget; unlike historical
    // behavior, normal calls keep the requested token ceiling.
    // A pinned --from anchor has no search relevance, so it stays at base.
    // `alt_candidates` are near-tie runner-up anchors (search-space names, not yet
    // store-resolved). They stay empty for a clear winner or a pinned `--from`, so
    // those paths assemble exactly as before. When routing is ambiguous they let us
    // seed shallow context from the alternates rather than betting the whole budget
    // on a single, possibly-misranked anchor.
    let empty_route = |recovery: &[&str],
                       expected: Option<&str>|
     -> Result<(), Box<dyn std::error::Error>> {
        let next_actions: Vec<_> =
            super::next_actions::tree(path, "Browse indexed source to choose a concrete target")
                .into_iter()
                .collect();
        if json_output {
            let payload = serde_json::json!({
                "schema_version": 1,
                "result_state": "empty",
                "question": question,
                "anchor": null,
                "context": "",
                "recovery": recovery,
                "next_actions": next_actions,
                "strict": strict,
            });
            let payload = augment_verified_read_json(path, payload, expected)?;
            let serialized = serde_json::to_string(&payload)?;
            if strict && serialized.len() > budget.saturating_mul(4) {
                print!("{MINIMAL_INCOMPLETE_RECEIPT}");
            } else {
                print!("{serialized}");
            }
        } else {
            verify_read_publication(path, expected)?;
            println!("No relevant documents found for: {question}");
            println!("Tips:");
            for tip in recovery {
                println!("  - {tip}");
            }
            super::next_actions::print(&next_actions);
        }
        Ok(())
    };
    let requested_guide = guide_topic(question);
    let guide_subject = requested_guide.or_else(|| procedural_guide_topic(question));
    let idx = from_override
        .is_none()
        .then(|| load_or_build_index(path))
        .transpose()?;
    let operation_reader = std::cell::OnceCell::new();
    let read_session = || {
        &operation_reader
            .get_or_init(|| open_verified_read_session(path))
            .1
    };
    let mut verified_guide = false;
    let (
        start_anchor,
        avg_score,
        alt_candidates,
        relevance,
        routing_note,
        ambiguous_route,
        evidence_routed,
        precise_definition_routed,
        exact_symbol_routed,
        operation_confidence,
    ) = if let Some(anchor) = from_override {
        // An explicit pin is a structural target, not fuzzy question routing.
        // Apply the same exact/unique/ambiguous/suggestion contract as asm and
        // query; never hide a bad pin behind the project-root fallback below.
        let anchor = {
            let _trace = crate::read_trace::span(crate::read_trace::Stage::AnchorResolve);
            required_anchor_result(path, anchor, read_session().resolve_anchor(anchor))?
        };
        xp.decision = "pinned by --from (no search routing)".to_string();
        (
            anchor,
            None,
            Vec::new(),
            None,
            None,
            false,
            false,
            false,
            false,
            None,
        )
    } else if let Some(guide) = idx
        .as_ref()
        .and_then(|idx| route_guide(idx, guide_subject?, requested_guide.is_none(), read_session))
    {
        verified_guide = true;
        xp.decision = "guide passage matched the requested topic".to_string();
        if explain {
            xp.candidates = vec![format!("1. * {} (authored prose)", guide.anchor)];
        }
        (
            guide.anchor.clone(),
            Some(guide.score),
            Vec::new(),
            Some(std::collections::HashMap::from([(
                guide.anchor,
                guide.score as f32,
            )])),
            None,
            false,
            false,
            false,
            false,
            None,
        )
    } else {
        if requested_guide.is_some() {
            let expected = operation_reader
                .into_inner()
                .and_then(|(expected, _)| expected);
            return empty_route(
                &[
                    "The candidate guide passages did not verify this topic and its quoted labels.",
                    "Search for a distinctive term with aden grep, or pin a known guide with --from.",
                ],
                expected.as_deref(),
            );
        }
        let idx = idx.expect("an unpinned question has a search index");
        let lower_question = question.to_lowercase();
        let relationship_query = [" call", "caller", "request path", "impact", "depend"]
            .iter()
            .any(|signal| lower_question.contains(signal));
        let operation = (!relationship_query
            && !matches!(intent, QueryIntent::Usage)
            && !prefers_usage_contract_prose(question))
        .then(|| query_operation::Operation::parse(question))
        .flatten();
        let has_explicit_target = has_symbolish_token(question)
            && !operation
                .as_ref()
                .is_some_and(|operation| operation.passive);
        let exact_anchors = if relationship_query {
            Vec::new()
        } else if has_explicit_target {
            exact_symbol_anchors(&idx, question)
        } else if operation.is_some() {
            // In a passive operation request the named noun is the object,
            // even when a symbol happens to share its spelling.
            Vec::new()
        } else {
            // No symbol-like token: a fuzzy natural-language question. Try the
            // handler-convention lookup first (queries naming a CLI command
            // route to its handler, which BM25 prose mentions drown out), then
            // fall back to the general exact-symbol path.
            let exact = exact_symbol_anchors(&idx, question);
            if exact.is_empty()
                && !matches!(intent, QueryIntent::Usage)
                && !prefers_usage_contract_prose(question)
            {
                command_handler_anchors(&idx, question)
            } else {
                exact
            }
        };
        let mut results = crate::util::query_index_with_navigation(&idx, question, path);
        // Exact definitions must survive an empty lexical result set too.
        if results.is_empty() {
            results.extend(exact_anchors.iter().map(|anchor| SearchResult {
                anchor: anchor.clone(),
                source_path: std::path::PathBuf::new(),
                score: 1.0,
                snippet: String::new(),
            }));
        }
        if results.is_empty() {
            // A definition-shaped question that the index cannot see at all
            // gets symbol-hunting advice, not generic keyword advice.
            let recovery: &[&str] = if is_definition_lookup(question) {
                &[
                    "No symbol matched the name in this question.",
                    "Run `aden locate <symbol>` for ranked candidates and typo suggestions.",
                    "Use `aden grep <term>` to find where the concept is discussed.",
                ]
            } else {
                &[
                    "Use more specific keywords from the codebase.",
                    "Try `aden search <term>` to see available anchors.",
                    "Pin an anchor with --from <anchor>.",
                ]
            };
            let expected = operation_reader
                .into_inner()
                .and_then(|(expected, _)| expected);
            return empty_route(recovery, expected.as_deref());
        }
        let avg: f64 = results.iter().map(|r| r.score).sum::<f64>() / results.len() as f64;

        // Conceptual routing: when the question is a broad/overview one, prefer
        // substantive prose docs within the noise band (see the module-level
        // block comment above `OVERVIEW_PHRASES`). A miss (no prose in band)
        // falls through to the default selection unchanged.
        let overview = is_overview_query(question, &intent);
        xp.overview_engaged = overview;
        xp.overview_note = if overview {
            "engaged (broad intent + overview phrasing, no symbol-like token)".to_string()
        } else {
            "not engaged".to_string()
        };
        let token_count = |a: &str| idx.doc_token_count(a);
        // True when overview routing deliberately promoted a prose doc over the
        // (in-band) rank-1 result. In that case the in-band "alternates" below are
        // that intentional bypass, not a near-tie — so the user-facing note must
        // not cry "ambiguous".
        let mut overview_promoted = false;
        let usage_document = if matches!(intent, QueryIntent::Usage) && exact_anchors.is_empty() {
            // Rank within the retrieved prose candidates. Numerous matching
            // code symbols must not crowd usage documentation out of a mixed
            // top-ten window (for example Flask's logging guide).
            results
                .iter()
                .find(|result| AnchorPattern::is_prose_doc(&result.anchor))
        } else {
            None
        };
        let usage_promoted = usage_document.is_some();
        let mut primary = if let Some(document) = usage_document {
            xp.decision =
                "explicit usage intent selected a retrieved documentation candidate".to_string();
            document.anchor.clone()
        } else if overview {
            // Cross-reference in-degree only participates in project-identity
            // tie-breaking. Other overview questions trust BM25's top in-band
            // prose result, so scanning every edge would add work with no
            // possible effect on selection.
            let indegree = if query_is_project_identity(question, &results) {
                doc_reference_indegree(read_session())
            } else {
                std::collections::HashMap::new()
            };
            match resolve_anchor_overview(question, &results, &token_count, &indegree) {
                Some((anchor, why)) => {
                    xp.decision = why;
                    overview_promoted = true;
                    anchor
                }
                None => {
                    let (anchor, why) =
                        resolve_anchor_fuzzy_with_reason(question, &results, token_count);
                    xp.decision =
                        format!("overview engaged but no prose doc in score band; {}", why);
                    anchor
                }
            }
        } else {
            let (anchor, why) = resolve_anchor_fuzzy_with_reason(question, &results, token_count);
            xp.decision = why.to_string();
            anchor
        };

        // Prose-to-Code Linkage: If the primary result is a prose document,
        // look for an outbound edge (RelatesTo, Documents) to a code symbol
        // to augment the assembly context.
        let mut prose_bridge: Option<String> = None;
        if AnchorPattern::is_prose_doc(&primary)
            && let Ok(graph) = read_session().query_neighborhood(
                &primary,
                1,
                Direction::Outgoing,
                &[],
                false,
                usize::MAX,
            )
            && let Some(node) = graph.get_index(&primary)
        {
            // Rank outbound code neighbors by how well they answer the
            // question: symbol-name token overlap with the question
            // first, semantic doc→code edges (Documents/Explains) as a
            // bonus, RelatesTo as a lesser one. (Longest-anchor-name
            // was the previous proxy — it picked whichever symbol had
            // the most verbose path, not the relevant one.)
            let question_terms: HashSet<String> = question
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .filter(|s| s.len() >= 3)
                .map(|s| s.to_lowercase())
                .filter(|s| !SYMBOL_STOP_WORDS.contains(&s.as_str()))
                .collect();
            let mut best: Option<(usize, String)> = None;
            for neighbor in graph.graph.neighbors_directed(node, Direction::Outgoing) {
                let anchor = graph.graph[neighbor].doc.anchor.clone();
                if AnchorPattern::is_prose_doc(&anchor) {
                    continue;
                }
                let fragment = anchor.rsplit('#').next().unwrap_or(&anchor).to_lowercase();
                let overlap = fragment
                    .split(|c: char| !c.is_alphanumeric())
                    .filter(|t| question_terms.contains(*t))
                    .count();
                let edge_bonus = graph
                    .graph
                    .find_edge(node, neighbor)
                    .map(|e| match graph.graph[e].edge_type {
                        aden_core::EdgeType::Documents | aden_core::EdgeType::Explains => 2,
                        aden_core::EdgeType::RelatesTo => 1,
                        _ => 0,
                    })
                    .unwrap_or(0);
                let score = prose_bridge_score(overlap, edge_bonus);
                if score > 0
                    && best.as_ref().is_none_or(|(top, previous)| {
                        score > *top || (score == *top && anchor < *previous)
                    })
                {
                    best = Some((score, anchor));
                }
            }
            if let Some((_, code_anchor)) = best {
                prose_bridge = read_session().resolve_anchor(&code_anchor).resolved();
            }
        }
        let exact_routed = !exact_anchors.is_empty();
        let operation_route = operation.as_ref().and_then(|operation| {
            (!exact_routed && !overview_promoted && evidence_facet_queries(question).is_empty())
                .then(|| operation.route(&idx, path, read_session(), &results))
                .flatten()
        });
        // A definition-shaped question ("Where is X defined?", "How does X
        // work?" with a symbolish X) that matched NO symbol is a misroute
        // waiting to happen: falling through to fuzzy selection returns the
        // top prose document that merely mentions the term, presented as the
        // answer. Fail small instead — point at the tools that rank
        // candidates and typo suggestions.
        if !exact_routed
            && !relationship_query
            && operation_route.is_none()
            && (operation.is_none() || has_explicit_target)
            && is_definition_lookup(question)
        {
            let expected = operation_reader
                .into_inner()
                .and_then(|(expected, _)| expected);
            let recovery = [
                "No symbol matched the name in this question.",
                "Run `aden locate <symbol>` for ranked candidates and typo suggestions.",
                "Use `aden grep <term>` to find where the concept is discussed.",
            ];
            let next_actions: Vec<_> = super::next_actions::tree(
                path,
                "Browse indexed source to choose a concrete target",
            )
            .into_iter()
            .collect();
            if json_output {
                let payload = augment_verified_read_json(
                    path,
                    serde_json::json!({
                        "schema_version": 1,
                        "result_state": "empty",
                        "question": question,
                        "anchor": null,
                        "context": "",
                    "recovery": recovery,
                    "next_actions": next_actions,
                        "strict": strict,
                    }),
                    expected.as_deref(),
                )?;
                let serialized = serde_json::to_string(&payload)?;
                if strict && serialized.len() > budget.saturating_mul(4) {
                    print!("{MINIMAL_INCOMPLETE_RECEIPT}");
                } else {
                    print!("{serialized}");
                }
            } else {
                verify_read_publication(path, expected.as_deref())?;
                println!("No symbol matched the name in: {question}");
                println!("Tips:");
                for tip in recovery {
                    println!("  - {tip}");
                }
                super::next_actions::print(&next_actions);
            }
            return Ok(());
        }
        let exact_alternates: Vec<String> = exact_anchors.iter().skip(1).cloned().collect();
        if let Some(anchor) = exact_anchors.first() {
            xp.decision = if exact_alternates.is_empty() {
                "exact symbol token".to_string()
            } else {
                format!(
                    "exact symbol token with {} alternate definition(s)",
                    exact_alternates.len()
                )
            };
            primary = anchor.clone();
        }
        if explain {
            let top_score = results[0].score;
            xp.candidates = results
                .iter()
                .take(8)
                .enumerate()
                .map(|(i, r)| {
                    format!(
                        "{}. {} {} score={} pattern={:?} class={} tokens={} test={}",
                        i + 1,
                        if (top_score - r.score)
                            <= ANCHOR_NOISE_BAND.max(top_score.abs() * ALTERNATE_RELATIVE_BAND)
                        {
                            "*"
                        } else {
                            " "
                        },
                        r.anchor,
                        fmt_score(r.score),
                        AnchorPattern::from_anchor(&r.anchor),
                        if AnchorPattern::is_prose_doc(&r.anchor) {
                            "doc"
                        } else {
                            "code"
                        },
                        idx.doc_token_count(&r.anchor),
                        if is_test_result(r) { "yes" } else { "no" },
                    )
                })
                .collect();
        }
        // Multi-part questions need distinct evidence roles, not merely BM25
        // near-ties. Facet seeds replace the primary only when at least two
        // independent roles were found; otherwise preserve existing routing.
        let precise_routed = exact_routed;
        let prose_facet_seeds = if !precise_routed
            && std::env::var_os("ADEN_PROSE_FACETS_OFF").is_none()
            && AnchorPattern::is_prose_doc(&primary)
            && idx.doc_token_count(&primary) <= THIN_STUB_TOKEN_THRESHOLD
        {
            results
                .iter()
                .find(|result| result.anchor == primary)
                .map(|result| prose_same_file_facet_seeds(&idx, question, &result.source_path))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let selection_seeds = if !precise_routed && is_selection_implementation_query(question) {
            selection_caller_seeds(read_session(), &results)
        } else {
            Vec::new()
        };
        let selection_routed = selection_seeds.first().is_some_and(|anchor| {
            operation_route
                .as_ref()
                .is_none_or(|route| &route.anchor == anchor)
        });
        let facet_seeds = if selection_routed {
            selection_seeds
        } else if !prose_facet_seeds.is_empty() {
            prose_facet_seeds
        } else if precise_routed {
            Vec::new()
        } else {
            evidence_facet_seeds(&idx, question)
        };
        let evidence_routed =
            (selection_routed || operation_route.is_none()) && facet_seeds.len() >= 2;
        let operation_confidence = operation_route
            .as_ref()
            .map(|route| route.confidence)
            .or_else(|| (operation.is_some() && !precise_routed).then_some("ambiguous"));
        let alts = if evidence_routed {
            primary = facet_seeds[0].clone();
            xp.decision = if selection_routed {
                "bounded caller exploration for an implementation-selection question".to_string()
            } else {
                format!(
                    "deterministic evidence-role routing across {} facets",
                    facet_seeds.len()
                )
            };
            let mut a: Vec<String> = facet_seeds.into_iter().skip(1).take(2).collect();
            if let Some(bridge) = prose_bridge
                && !a.contains(&bridge)
            {
                a.insert(0, bridge);
            }
            a
        } else if let Some(route) = operation_route {
            primary = route.anchor;
            xp.decision = route.reason.to_string();
            route.support
        } else if precise_routed {
            let mut a: Vec<String> = exact_alternates.into_iter().take(2).collect();
            if let Some(bridge) = prose_bridge
                && !a.contains(&bridge)
            {
                a.insert(0, bridge);
            }
            a
        } else {
            // Up to 2 in-band alternates, deduped against the (possibly
            // non-rank-1) primary. Empty means a clear winner.
            let mut a = inband_alternate_candidates(&primary, &results, 1);
            if let Some(bridge) = prose_bridge
                && !a.contains(&bridge)
            {
                a.insert(0, bridge);
            }
            a
        };
        // Decide the honest low-confidence note here, where we know whether the
        // alternates are a genuine near-tie or the deliberate overview bypass.
        let (routing_note, ambiguous_route) = if operation_confidence == Some("ambiguous")
            && !evidence_routed
        {
            (Some(
                "// note: routing ambiguous — the requested operation is not uniquely supported by the retrieved candidates."
                    .to_string(),
            ), true)
        } else if operation_confidence == Some("clear") || alts.is_empty() {
            (None, false)
        } else if evidence_routed {
            (
                Some(format!(
                    "// note: evidence-role routing selected {} distinct source facets.",
                    alts.len() + 1
                )),
                false,
            )
        } else if usage_promoted {
            (
                Some(
                    "// note: usage intent selected documentation; showing supporting evidence."
                        .to_string(),
                ),
                false,
            )
        } else if overview_promoted {
            (
                Some(format!(
                    "// note: overview routing chose a prose doc over {} in-band result(s) \
                 (an intentional pick, not a tie); showing it plus shallow alternates. Pin a \
                 specific anchor with --from <anchor>.",
                    alts.len()
                )),
                false,
            )
        } else {
            (
                Some(format!(
                    "// note: routing ambiguous — {} near-tie candidate(s); showing the primary plus \
                 shallow alternates at a reduced budget. Re-run with --explain for scores, or pin \
                 with --from <anchor>.",
                    alts.len()
                )),
                true,
            )
        };
        // Forward the search relevance into assembly frontier ordering: the same
        // hybrid (dense+BM25) scores that routed the seed now break structural
        // ties toward query-relevant neighbors. Anchors absent from the map score
        // 0.0 in `ordered_neighbors`, so an unmatched neighborhood degrades
        // exactly to the prior structural (edge_priority, anchor) order.
        let relevance: std::collections::HashMap<String, f32> = results
            .iter()
            .map(|r| (r.anchor.to_owned(), r.score as f32))
            .collect();
        (
            primary,
            Some(avg),
            alts,
            Some(relevance),
            routing_note,
            ambiguous_route,
            evidence_routed,
            exact_routed && is_definition_lookup(question),
            exact_routed,
            operation_confidence,
        )
    };

    // Less is the default: the requested budget bounds context unless the
    // caller explicitly opts into relevance-based expansion. `--strict` is
    // stronger still and caps the complete serialized response.
    let effective_budget = match (expand, strict, avg_score) {
        (true, false, Some(avg)) => {
            let boosted = auto_boosted_budget(budget, avg);
            // Confidence gating: in-band alternates mean routing is ambiguous —
            // there is no clear winner. Betting a fully-boosted budget on a
            // single, possibly-misranked anchor is the "fail big" failure mode
            // (a wrong primary balloons into a huge, confident-looking block).
            // Instead pull the budget halfway back toward the base; the reclaimed
            // tokens are spent on the shallow alternates below, so we fail small.
            if alt_candidates.is_empty() {
                boosted
            } else {
                (budget + boosted) / 2
            }
        }
        _ => budget,
    };

    let explained_route = (explain && !strict && !json_output).then(|| start_anchor.clone());

    // Step 2: Route assembly strategy from the (already classified) intent.
    // Any of intent, depth, or edge types may be pinned by the caller to bypass
    // automatic routing (`aden ask --intent/--depth/--edge-types`).
    let edge_types = edge_types_override.unwrap_or_else(|| edge_types_for_intent(&intent));
    let depth = depth_override.unwrap_or_else(|| {
        if precise_definition_routed {
            0
        } else {
            depth_for_intent(&intent)
        }
    });

    // Step 3: Resolve the starting anchor against the store (no full-graph
    // load). Explicit --from pins were already resolved above. If a
    // search-derived anchor cannot be resolved, fall back to the deterministic
    // project root rather than a random node, so the agent gets a coherent
    // overview.
    let resolve_routed_anchor = |candidate: &str| {
        let _trace = crate::read_trace::span(crate::read_trace::Stage::AnchorResolve);
        read_session().resolve_anchor(candidate).resolved()
    };
    let start_anchor = if from_override.is_some() {
        // Already canonicalized by the explicit pin above.
        start_anchor
    } else {
        match resolve_routed_anchor(&start_anchor) {
            Some(a) => a,
            None => {
                if resolve_routed_anchor("mod-project").is_some() {
                    if explain {
                        eprintln!(
                            "NOTE: '{}' is not a graph anchor; using project root 'mod-project'.",
                            start_anchor
                        );
                    }
                    "mod-project".to_string()
                } else {
                    return Err(format!(
                        "Anchor '{}' not found. Run 'aden list .' to see available anchors.",
                        start_anchor
                    )
                    .into());
                }
            }
        }
    };

    // The store-resolved PRIMARY, captured before any thin-stub fallback can
    // swap the final anchor — `--explain` reports both so a swap is never
    // silent (`// Primary :` vs the summary's `// Anchor :`).
    let primary_anchor = start_anchor.clone();

    // Resolve the near-tie alternates against the store, using the same validator
    // as the primary. Skip any that don't resolve, collapse onto the primary, or
    // duplicate each other. We deliberately do NOT fall back to `mod-project` for
    // alternates — an alternate that doesn't resolve is simply dropped.
    let resolved_alts: Vec<String> = {
        let mut seen = vec![start_anchor.clone()];
        let mut out = Vec::new();
        for cand in &alt_candidates {
            if let Some(a) = resolve_routed_anchor(cand)
                && !seen.contains(&a)
            {
                seen.push(a.clone());
                out.push(a);
            }
        }
        out
    };

    let block_filter = block_filter_for_intent(&intent);
    let edge_types_str = edge_types
        .iter()
        .map(|e| format!("{:?}", e))
        .collect::<Vec<_>>()
        .join(", ");

    // Source-span hydration root: node `source_file` attributes are
    // project-root-relative, so spans must be resolved against the real root
    // even when `path` is a subdirectory of the project.
    let hydrate_root = find_project_root(path);

    // Bundle the per-`ask` invariants so the thin-stub escalation ladder can
    // re-assemble a seed many ways without re-threading them (see AskAssembler).
    let asm = AskAssembler {
        reader: read_session(),
        edge_types: edge_types.clone(),
        block_filter: block_filter.clone(),
        hydrate_root: hydrate_root.clone(),
        relevance: relevance.clone(),
    };

    // Clear winner ⇒ today's behavior exactly: one seed, full budget. Ambiguous ⇒
    // primary takes the majority of the budget at full depth, and each shallow
    // alternate gets an even slice of the remainder, appended with a brief header.
    // This is paid for ONLY on near-ties, and the total stays within the budget.
    // `primary_text` tracks the body contributed by the PRIMARY anchor alone,
    // so the thin-stub check below can't be fooled by a fat alternate padding
    // the combined output past the threshold.
    let primary_text;
    let assembled = if resolved_alts.is_empty() {
        let with_callers = (from_override.is_some() || precise_definition_routed)
            && asks_for_consumer_context(question);
        let assembly_depth = if with_callers { depth.max(1) } else { depth };
        let (seed_text, _) = asm.assemble_seed_with(
            &start_anchor,
            assembly_depth,
            effective_budget,
            &block_filter,
            with_callers,
        )?;
        primary_text = seed_text.clone();
        seed_text
    } else {
        let role_budget = effective_budget / (resolved_alts.len() + 1);
        let primary_budget = if evidence_routed {
            role_budget
        } else {
            effective_budget * 60 / 100
        };
        let shallow_depth = depth.min(1);
        let (primary_seed_text, _) =
            asm.assemble_seed_with(&start_anchor, depth, primary_budget, &block_filter, false)?;
        let mut combined = primary_seed_text;
        primary_text = combined.clone();
        let mut used = combined.len().div_ceil(4);
        for alt in &resolved_alts {
            let sep = "\n\n---\n\n";
            let header = format!("// supporting evidence: [[{}]]\n", alt);
            let overhead = sep.len().div_ceil(4) + header.len().div_ceil(4);
            let remaining = effective_budget.saturating_sub(used + overhead);
            if remaining < 32 {
                break;
            }
            let alt_budget = if evidence_routed {
                remaining.min(role_budget)
            } else {
                remaining
            };
            let alt_text = asm.assemble_seed(alt, shallow_depth, alt_budget)?;
            if alt_text.trim().is_empty() {
                continue;
            }
            combined.push_str(sep);
            combined.push_str(&header);
            combined.push_str(&alt_text);
            used += overhead + alt_text.len().div_ceil(4);
        }
        combined
    };

    // Thin-stub handling: if the resolved anchor assembled almost nothing
    // (bare declaration, empty node), broaden — but never by silently swapping
    // a correctly-routed anchor for a community hub (the defect that replaced
    // `tool_from_spec` with `AdenMcpServer::new` after routing was RIGHT).
    //
    // Prose document anchors keep their dedicated path: a document the router
    // chose deliberately IS the answer to the question (especially a
    // conceptual one); a thin doc broadens WITHIN its own document or stays.
    //
    // CODE anchors go through a floor-checked escalation ladder instead:
    // rendering is broadened before topology, the anchor only ever changes on
    // the final community rung, and only for a replacement that itself clears
    // the floor — otherwise the routed anchor is kept with an explicit NOTE.
    let (assembled, start_anchor) = {
        let est = primary_text.len().div_ceil(4);
        if est < THIN_STUB_TOKEN_THRESHOLD
            && !verified_guide
            && from_override.is_none()
            && AnchorPattern::is_prose_doc(&start_anchor)
        {
            // Broaden WITHIN the document, never away from it: the routed file
            // IS the answer; the canonical (most cross-referenced) same-file
            // anchor sits in the prose reference web and assembles connected
            // context where a bare heading shell yields ~17 tokens. Used only
            // when it actually assembles more than the shell did.
            let broadened = same_file_canonical_anchor(&start_anchor, &doc_reference_indegree(read_session()))
                .and_then(|(canon, d)| {
                    let body = asm.assemble_seed(&canon, depth, effective_budget).ok()?;
                    if body.len().div_ceil(4) <= est {
                        return None;
                    }
                    if explain {
                        eprintln!(
                            "NOTE: '{}' assembled thin (~{} tokens); broadening within the document to its canonical anchor [[{}]] (cross-reference in-degree {}).",
                            start_anchor, est, canon, d
                        );
                    }
                    xp.fallback = format!(
                        "thin (~{} tokens); broadened WITHIN the document to [[{}]] (cross-reference in-degree {})",
                        est, canon, d
                    );
                    Some((body, canon))
                });
            match broadened {
                Some(pair) => pair,
                None => {
                    if explain {
                        eprintln!(
                            "NOTE: '{}' assembled thin (~{} tokens) but is a prose document; keeping it (fallback swap suppressed).",
                            start_anchor, est
                        );
                    }
                    xp.fallback = format!(
                        "suppressed: primary assembled thin (~{} tokens) but is a prose document — kept",
                        est
                    );
                    (assembled, start_anchor)
                }
            }
        } else if resolved_alts.is_empty()
            && !precise_definition_routed
            && from_override.is_none()
            && !AnchorPattern::is_prose_doc(&start_anchor)
            && substantive_token_estimate(&primary_text)
                < THIN_STUB_TOKEN_THRESHOLD.max(effective_budget * 15 / 100)
        {
            // F3 — escalation ladder for underfull/thin CODE anchors, driven
            // by SUBSTANTIVE tokens (not raw bytes — bare titles and `calls:`
            // scaffolding don't count). Two thresholds:
            //   target (50% of budget) — the densify goal: below it the
            //     non-anchor-changing rungs run, in order:
            //       (a) re-render without the intent block filter;
            //       (b) fold in the seed's callers (incoming Calls/Uses) —
            //           outgoing-only traversal starves at leaves;
            //       (c) deepen the traversal by 1;
            //     keeping the best body seen, stopping early at the target.
            //   floor (max(150, 15% of budget)) — the thin bar: only below it
            //     may rung (d) community-broaden, seeded by the most
            //     query-relevant member (never by degree), never for a pinned
            //     `--from`, and only when the replacement itself clears the
            //     floor — otherwise the routed anchor is kept, with a NOTE.
            let target = effective_budget / 2;
            let floor = THIN_STUB_TOKEN_THRESHOLD.max(effective_budget * 15 / 100);
            let subst = substantive_token_estimate(&primary_text);
            let unfiltered: Vec<aden_asm::traverse::BlockKind> = Vec::new();
            let rungs: [(&str, usize, bool); 3] = [
                ("unfiltered rendering", depth, false),
                ("callers added", depth, true),
                ("depth +1", depth + 1, true),
            ];
            let mut best_body = assembled;
            let mut best_subst = subst;
            let mut best_rung: Option<&str> = None;
            for (label, d, with_callers) in rungs {
                if let Ok(body) = asm.assemble_seed_str(
                    &start_anchor,
                    d,
                    effective_budget,
                    &unfiltered,
                    with_callers,
                ) {
                    let s = substantive_token_estimate(&body);
                    if s > best_subst {
                        best_body = body;
                        best_subst = s;
                        best_rung = Some(label);
                    }
                    if best_subst >= target {
                        break;
                    }
                }
            }
            if best_subst >= floor {
                if let Some(label) = best_rung {
                    if explain {
                        eprintln!(
                            "NOTE: '{}' assembled underfull (~{} substantive tokens of {} budget); escalated without changing the anchor ({}).",
                            start_anchor, subst, effective_budget, label
                        );
                    }
                    xp.fallback = format!(
                        "underfull (~{} substantive tokens of {} budget); escalated WITHOUT changing the anchor ({})",
                        subst, effective_budget, label
                    );
                }
                (best_body, start_anchor)
            } else {
                // (d) Explicit community supplement — the routed anchor's own
                // neighborhood is exhausted below the floor. Whole-project
                // community detection is intentionally gated by `--expand`:
                // on very large repositories it is the only unbounded-compute
                // rung and can cost minutes merely to pad a truthful thin result.
                // When requested, the remaining budget is packed with the
                // assemblies of the community's most
                // QUERY-RELEVANT members (never its highest-degree hub: degree
                // ≠ relevance, and a degree pick re-created the M14
                // hub-over-leaf bias here, swapping a correct anchor for a
                // `mod-`adjacent giant). The routed anchor is KEPT — its body
                // stays first and the summary anchor stays truthful; the
                // members ride behind explicit `// community member:` markers.
                // Every appended byte (headers and separators included) is
                // charged against the budget before assembling each member, so
                // the combined body stays within it.
                let supplemented = if from_override.is_none() && expand {
                    community_seeds_for(path, read_session(), &start_anchor, question, 3).and_then(
                        |(seeds, label, n)| {
                            let mut combined = best_body.clone();
                            let mut used = combined.len().div_ceil(4);
                            let header = format!(
                                "\n\n---\n\n// Functional community supplement: {} ({} symbols, most query-relevant members; anchor [[{}]] kept)",
                                label, n, start_anchor
                            );
                            let mut header_pending = Some(header);
                            for seed in seeds {
                                let marker = format!("\n\n// community member: [[{}]]\n", seed);
                                let overhead = header_pending.as_ref().map_or(0, |h| h.len())
                                    + marker.len();
                                let remaining = effective_budget
                                    .saturating_sub(used + overhead.div_ceil(4));
                                if remaining < 64 {
                                    break;
                                }
                                let Ok(body) = asm.assemble_seed_str(
                                    &seed,
                                    depth.min(2),
                                    remaining,
                                    &unfiltered,
                                    true,
                                ) else {
                                    continue;
                                };
                                if body.trim().is_empty() {
                                    continue;
                                }
                                if let Some(h) = header_pending.take() {
                                    combined.push_str(&h);
                                    used += h.len().div_ceil(4);
                                }
                                combined.push_str(&marker);
                                combined.push_str(&body);
                                used += marker.len().div_ceil(4) + body.len().div_ceil(4);
                            }
                            if substantive_token_estimate(&combined) < floor {
                                return None;
                            }
                            if explain {
                                eprintln!(
                                    "NOTE: '{}' stayed thin through escalation (~{} substantive tokens); kept, supplemented with community '{}' ({} symbols, members by query relevance).",
                                    start_anchor, best_subst, label, n
                                );
                            }
                            Some(combined)
                        },
                    )
                } else {
                    None
                };
                match supplemented {
                    Some(body) => {
                        xp.fallback = format!(
                            "thin after full escalation; kept [[{}]] and supplemented with its community's most query-relevant members",
                            start_anchor
                        );
                        (body, start_anchor)
                    }
                    None => {
                        if explain {
                            eprintln!(
                                "NOTE: '{}' assembled thin (~{} substantive tokens) and nothing cleared the floor ({}); keeping the routed anchor.",
                                start_anchor, best_subst, floor
                            );
                        }
                        xp.fallback = format!(
                            "thin; escalation exhausted — kept [[{}]] (nothing cleared floor {})",
                            start_anchor, floor
                        );
                        (best_body, start_anchor)
                    }
                }
            }
        } else {
            (assembled, start_anchor)
        }
    };

    // Truthful fallback record for --explain (the suppressed case set its own).
    if xp.fallback.is_empty() {
        xp.fallback = if start_anchor == primary_anchor {
            "none".to_string()
        } else {
            format!(
                "thin-stub fallback swapped [[{}]] → [[{}]]",
                primary_anchor, start_anchor
            )
        };
    }

    let source_file = std::cell::OnceCell::new();
    let final_source_file = || {
        source_file
            .get_or_init(|| anchor_source_file(read_session(), &start_anchor))
            .as_deref()
    };

    // Passage-granular path for thick, explicitly multi-facet prose. File
    // selection remains authoritative; only the bytes chosen from that one
    // source file change. The external passage and routing matrices establish
    // a net quality+cost win; retain an OFF switch for diagnostic A/B runs.
    let assembled = if std::env::var_os("ADEN_PROSE_PASSAGES_OFF").is_none()
        && from_override.is_none()
        && AnchorPattern::is_prose_doc(&start_anchor)
        && prose_conjunction_facets(question).len() >= 2
    {
        final_source_file()
            .and_then(|source_path| {
                super::read::read_stored_source(&hydrate_root, Path::new(source_path))
                    .ok()
                    .map(|source| (source_path, source))
            })
            // Passage selection pays only when the file is larger than four
            // complete context windows. Below that, normal section assembly is
            // already selective enough and preserves useful local continuity.
            .filter(|(_, source)| source.len() > effective_budget.saturating_mul(4 * 4))
            .and_then(|(source_path, source)| {
                let provenance_tokens = format!("// source: {source_path}\n").len().div_ceil(4);
                focused_prose_passages(
                    &source,
                    question,
                    effective_budget.saturating_sub(provenance_tokens),
                )
            })
            .unwrap_or(assembled)
    } else {
        assembled
    };

    // A misspelled explicit identifier is useful evidence even when the user
    // pinned a separate prose anchor. Surface the resolver's bounded suggestion
    // contract without changing the chosen anchor or traversing a suggestion.
    // Put the advisory first so a tight strict budget cannot trim away the
    // safety boundary while retaining lower-priority context.
    let assembled = resolution_advisory(read_session(), question)
        .map(|advisory| prepend_bounded_advisory(&assembled, &advisory, effective_budget))
        .unwrap_or(assembled);

    // A single high-risk intent can require several independent failure-path
    // facts even without an explicit conjunction. Only an already exact/pinned
    // code target may open this bounded call-neighborhood route. If any role is
    // missing or the complete packet does not fit, preserve normal assembly.
    let boundary_evidence = ((from_override.is_some() || exact_symbol_routed)
        && !AnchorPattern::is_prose_doc(&start_anchor)
        && asks_for_risk_boundary_evidence(question))
    .then(|| risk_boundary_evidence_context(path, read_session(), &start_anchor, effective_budget))
    .flatten();
    let boundary_routed = boundary_evidence.is_some();
    let (assembled, boundary_supporting) =
        boundary_evidence.unwrap_or_else(|| (assembled, Vec::new()));

    let final_source_file = (json_context || strict).then(final_source_file).flatten();
    let primary_source = (explain && (model.is_some() || (!strict && !json_output)))
        .then(|| anchor_source_file(read_session(), &primary_anchor))
        .flatten();
    let (expected_revision, reader) = operation_reader
        .into_inner()
        .expect("ask assembly uses the graph read session");
    drop(reader);
    if !json_context {
        verify_read_publication(path, expected_revision.as_deref())?;
    }
    if let Some(routed_anchor) = explained_route {
        println!("// Aden Ask: '{}' → [[{}]]", question, routed_anchor);
        if from_override.is_some() {
            println!("// (pinned by --from)");
        }
        if let Some(note) = &routing_note {
            println!("{note}");
        }
        let strategy_label = if intent_was_overridden {
            format!("{:?} (override)", intent)
        } else {
            format!("{:?}", intent)
        };
        println!(
            "\n// Strategy: {} | Depth: {} | Edges: {:?}\n",
            strategy_label, depth, edge_types_str
        );
    }

    // Step 4: Send to LLM or print raw context. Strict stdout is bounded body
    // plus an opportunistic source header only when existing headroom pays for it.
    if let Some(model_spec) = model {
        let _model_stale_hint = json_output.then(|| super::StaleHintGuard::new(path, false));
        if explain {
            print_ask_explain(
                &xp,
                &intent,
                intent_was_overridden,
                &primary_anchor,
                primary_source.as_deref(),
            );
            println!("// ────────────────────────────────────────────────");
        }
        query_llm(model_spec, question, &assembled, &start_anchor)?;
    } else if json_output {
        let context = if strict {
            final_source_file
                .map(|source| prepend_provenance_if_fits(&assembled, source, effective_budget))
                .map(|body| strict_serialized_response(&body, effective_budget))
                .unwrap_or_else(|| strict_serialized_response(&assembled, effective_budget))
        } else {
            assembled.clone()
        };
        let routing_confidence = if from_override.is_some() {
            "pinned"
        } else if evidence_routed || boundary_routed {
            "multi_anchor"
        } else if let Some(confidence) = operation_confidence {
            confidence
        } else if routing_note
            .as_deref()
            .is_some_and(|note| note.contains("overview routing"))
        {
            "overview"
        } else if exact_symbol_routed
            && (precise_definition_routed || explicit_symbol_token(question).is_some())
            && start_anchor == primary_anchor
            && resolved_alts.is_empty()
        {
            "clear"
        } else {
            "ambiguous"
        };
        let next_actions: Vec<_> = if routing_confidence == "ambiguous" {
            std::iter::once(&start_anchor)
                .chain(resolved_alts.iter())
                .take(3)
                .filter_map(|anchor| {
                    super::next_actions::inspect(
                        anchor,
                        path,
                        "Inspect this candidate before choosing a target",
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        let payload = augment_verified_read_json(
            path,
            serde_json::json!({
                "schema_version": 1,
                "result_state": "bounded",
                "question": question,
                "question_fit": "bounded",
                "routing_confidence": routing_confidence,
                "anchor": start_anchor,
                "source_file": final_source_file,
                "context": context,
                "intent": format!("{:?}", intent).to_lowercase(),
                "depth": depth,
                "budget": effective_budget,
                "expanded": effective_budget > budget,
                "strict": strict,
                "supporting_anchors": if boundary_routed { boundary_supporting } else { resolved_alts },
                "completeness": "bounded",
                "next_actions": next_actions,
                "explain": explain.then_some(serde_json::json!({
                    "decision": xp.decision,
                    "fallback": xp.fallback,
                    "primary_anchor": primary_anchor,
                })),
            }),
            expected_revision.as_deref(),
        )?;
        if strict {
            let max_bytes = effective_budget.saturating_mul(4);
            let full = serde_json::to_string(&payload)?;
            if full.len() <= max_bytes {
                print!("{full}");
            } else {
                // At tight budgets the envelope itself competes with evidence.
                // Preserve valid, versioned JSON and the largest context prefix;
                // omit optional routing metadata rather than violating --strict.
                let mut bounded_context = payload["context"].as_str().unwrap_or_default();
                loop {
                    let compact = serde_json::to_string(&serde_json::json!({
                        "schema_version": 1,
                        "context_receipt": payload["context_receipt"].clone(),
                        "anchor": payload["anchor"].clone(),
                        "context": bounded_context,
                        "truncated": true,
                        "incomplete": true,
                        "next_actions": payload["next_actions"].clone(),
                    }))?;
                    if compact.len() <= max_bytes || bounded_context.is_empty() {
                        if compact.len() <= max_bytes {
                            print!("{compact}");
                        } else {
                            // The receipt itself may exceed an extremely small
                            // transport budget; preserve the stable minimal envelope.
                            let minimal = serde_json::json!({
                                "schema_version": 1,
                                "context": "",
                                "truncated": true,
                            });
                            print!("{}", serde_json::to_string(&minimal)?);
                        }
                        break;
                    }
                    let next = bounded_context
                        .char_indices()
                        .rev()
                        .nth(15)
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                    bounded_context = &bounded_context[..next];
                }
            }
        } else {
            println!("{}", serde_json::to_string_pretty(&payload)?);
        }
    } else if strict {
        // Assembly normally maintains this invariant. The final serializer
        // protects the public boundary from future receipts/supplements.
        let strict_body = final_source_file
            .map(|source| prepend_provenance_if_fits(&assembled, source, effective_budget))
            .unwrap_or_else(|| assembled.clone());
        print!(
            "{}",
            strict_serialized_response(&strict_body, effective_budget)
        );
    } else if !explain {
        if ambiguous_route && !resolved_alts.is_empty() {
            println!("Ambiguous target. Inspect the candidate anchors and pin one with --from.");
            for anchor in std::iter::once(&primary_anchor).chain(&resolved_alts) {
                println!("  - {anchor}");
            }
            println!();
        }
        print!("{}", assembled);
    } else {
        // Explain mode shows context with routing metadata and receipts.
        println!("<!-- ADEN CONTEXT ASSEMBLY -->");
        println!("<!-- Question: {} -->", question);
        // Note an explicitly requested expansion when relevance scaling raised
        // the budget, so the effective cap remains transparent.
        let boosted = effective_budget > budget;
        let budget_note = if boosted {
            format!("{} (boosted from {})", effective_budget, budget)
        } else {
            format!("{}", effective_budget)
        };
        println!(
            "<!-- Anchor: {} | Depth: {} | Budget: {} -->",
            start_anchor, depth, budget_note
        );
        if !resolved_alts.is_empty() {
            // Make the ambiguity-driven seeding transparent: these shallow seeds
            // were appended because routing was a near-tie.
            println!(
                "<!-- Supporting evidence (shallow): {} -->",
                resolved_alts.join(", ")
            );
        }
        let strategy = format!("{:?}", intent);
        println!("<!-- Strategy: {} -->", strategy);
        println!("<!-- Edge Types: {} -->", edge_types_str);
        println!();

        let bytes = assembled.len();
        // Tokens estimated with the same ~4-bytes/token heuristic the assembler
        // budgets against, so the label compares like with like.
        let est_tokens = bytes.div_ceil(4);
        let budget_label = if est_tokens > effective_budget {
            "OVER BUDGET"
        } else {
            "on budget"
        };
        // llm_mode joins documents with "\n\n---\n\n"; count those to get nodes.
        let node_count = if assembled.is_empty() {
            0
        } else {
            assembled.matches("\n\n---\n\n").count() + 1
        };

        println!("{}", assembled);
        println!();
        if explain {
            print_ask_explain(
                &xp,
                &intent,
                intent_was_overridden,
                &primary_anchor,
                primary_source.as_deref(),
            );
        }
        println!("// ────────────────────────────────────────────────");
        println!("// Aden Ask Summary");
        println!("//   Question: {}", question);
        println!("//   Anchor  : [[{}]]", start_anchor);
        if !resolved_alts.is_empty() {
            println!("//   Evidence: {} (shallow)", resolved_alts.join(", "));
        }
        println!("//   Strategy: {} | Depth: {}", strategy, depth);
        println!(
            "//   Nodes   : {} | ~{} tokens ({} bytes) / {} budget ({})",
            node_count, est_tokens, bytes, budget_note, budget_label
        );
        println!("// ────────────────────────────────────────────────");
    }

    Ok(())
}

fn query_llm(
    model_spec: &str,
    question: &str,
    context: &str,
    anchor: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let system_prompt = format!(
        r#"You are an expert software engineering assistant analyzing a codebase.
The user asked: "{}"
I have retrieved the relevant context starting from anchor [[{}]].
Please answer the question based ONLY on the provided context. If the context does not contain enough information, say so explicitly.

Context begins below (--- separates different documents):
"#,
        question, anchor
    );

    let full_prompt = format!("{}\n{}\n", system_prompt, context);

    let (provider, model_name) = if let Some(pos) = model_spec.find(':') {
        (&model_spec[..pos], &model_spec[pos + 1..])
    } else {
        // Auto-detect: try ollama first
        if std::process::Command::new("ollama")
            .arg("list")
            .output()
            .is_ok()
        {
            ("ollama", model_spec)
        } else {
            return Err(
                "No LLM provider prefix given (e.g., ollama:llama3) and ollama is not available"
                    .into(),
            );
        }
    };

    match provider {
        "ollama" => {
            println!("Asking ollama ({}) via stdin...", model_name);
            let mut child = std::process::Command::new("ollama")
                .args(["run", model_name])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()?;

            if let Some(stdin) = child.stdin.take() {
                use std::io::Write;
                let mut stdin = stdin;
                stdin.write_all(full_prompt.as_bytes())?;
                // drop stdin to signal EOF
            }

            let output = child.wait_with_output()?;
            if output.status.success() {
                let response = String::from_utf8_lossy(&output.stdout);
                println!("\n=== LLM Response ===\n{}", response);
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(format!("ollama run failed: {}", stderr).into());
            }
        }
        "openai" => {
            let api_key = std::env::var("OPENAI_API_KEY")
                .map_err(|_| "OPENAI_API_KEY not set. Export it to use --model openai:<name>")?;
            println!("QueryingOpenAI ({})...", model_name);

            let payload = serde_json::json!({
                "model": model_name,
                "messages": [
                    { "role": "system", "content": &system_prompt },
                    { "role": "user", "content": context }
                ],
                "temperature": 0.3,
                "max_tokens": 2048
            });

            let output = std::process::Command::new("curl")
                .args([
                    "-sS",
                    "https://api.openai.com/v1/chat/completions",
                    "-H",
                    &format!("Authorization: Bearer {}", api_key),
                    "-H",
                    "Content-Type: application/json",
                    "-d",
                    &payload.to_string(),
                ])
                .output()?;

            if output.status.success() {
                let json: serde_json::Value = serde_json::from_slice(&output.stdout)?;
                if let Some(content) = json["choices"][0]["message"]["content"].as_str() {
                    println!("\n=== LLM Response ===\n{}", content);
                } else {
                    println!(
                        "Unexpected OpenAI response: {}",
                        String::from_utf8_lossy(&output.stdout)
                    );
                }
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(format!("OpenAI API call failed: {}", stderr).into());
            }
        }
        other => {
            return Err(format!(
                "Unknown LLM provider '{}'. Supported: ollama:<model>, openai:<model>",
                other
            )
            .into());
        }
    }

    Ok(())
}

pub fn cmd_query_adq(path: &Path, script: &str) -> Result<(), Box<dyn std::error::Error>> {
    if !path.is_dir() {
        return Err("query-adq requires a directory path".into());
    }

    let graph = aden_graph::cache::build_from_directory_cached(path)?;
    let result = aden_graph::query::execute_adq(&graph, script)?;

    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

#[cfg(feature = "watch")]
pub fn cmd_watch(
    path: &Path,
    graph_sync: bool,
    restore: bool,
    sync_all: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use notify::{Config, RecommendedWatcher, RecursiveMode, Watcher};
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::channel;
    use std::time::{Duration, Instant};

    if !path.is_dir() {
        return Err("watch requires a directory path".into());
    }

    let running = Arc::new(AtomicBool::new(true));
    let r = running.clone();

    // Setup ctrl-c handler
    ctrlc::set_handler(move || {
        r.store(false, Ordering::SeqCst);
    })
    .expect("Error setting Ctrl-C handler");

    // Optional: Restore graph from cache for faster startup
    let mut graph: Option<aden_graph::AdenGraph<aden_graph::DocumentNode, aden_graph::AdenEdge>> =
        None;
    if graph_sync && restore {
        println!("Restoring graph from cache...");
        match aden_graph::cache::build_from_directory_cached(path) {
            Ok(g) => {
                let anchor_count = g.graph.node_indices().count();
                println!("Restored graph ({} anchors)", anchor_count);
                graph = Some(g);
            }
            Err(e) => {
                println!("Note: Could not restore graph (will build fresh): {}", e);
            }
        }
    }

    let (tx, rx) = channel();
    let mut watcher = RecommendedWatcher::new(
        move |res: Result<notify::Event, notify::Error>| {
            if let Ok(event) = res {
                let _ = tx.send(event);
            }
        },
        Config::default(),
    )?;

    watcher.watch(path, RecursiveMode::Recursive)?;
    println!(
        "Watching {} for changes... Press Ctrl+C to stop.",
        path.display()
    );

    // Supported source extensions that parse_file can handle
    let source_exts = [
        "rs",
        "py",
        "js",
        "ts",
        "tsx",
        "jsx",
        "mjs",
        "cjs",
        "go",
        "java",
        "c",
        "cpp",
        "cc",
        "cxx",
        "h",
        "hpp",
        "rb",
        "cs",
        "swift",
        "kt",
        "scala",
        "zig",
        "lua",
        "hs",
        "ml",
        "php",
        "ex",
        "exs",
        "erl",
        "gleam",
        "sh",
        "bash",
        "dockerfile",
        "html",
        "css",
        "scss",
        "vue",
        "svelte",
        "proto",
        "tf",
        "cmake",
    ];

    // Contracts directory
    let contracts_dir = path.join("contracts");
    std::fs::create_dir_all(&contracts_dir)?;

    // Debounce state
    let debounce_duration = Duration::from_millis(100);
    let mut pending_paths: HashSet<std::path::PathBuf> = HashSet::new();
    let mut last_process_time = Instant::now();

    // Graph sync state
    let _graph_arc = if graph_sync {
        graph.map(|g| std::sync::Arc::new(std::sync::Mutex::new(g)))
    } else {
        None
    };

    if graph_sync {
        println!("Graph sync enabled - contracts and graph stay current.");
    }

    // Main event loop
    while running.load(Ordering::SeqCst) {
        // Process events with debouncing
        for event in rx.try_iter() {
            for p in &event.paths {
                if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
                    let ext = ext.to_lowercase();
                    if source_exts.contains(&ext.as_str()) || ext == "adoc" || ext == "aden" {
                        pending_paths.insert(p.clone());
                    }
                }
            }
        }

        // Only process if debounce window passed
        if !pending_paths.is_empty() && last_process_time.elapsed() >= debounce_duration {
            let paths_to_process: Vec<_> = pending_paths.drain().collect();
            last_process_time = Instant::now();
            let mut contracts_regenerated = 0usize;

            // Process each changed file
            for p in &paths_to_process {
                if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
                    let ext = ext.to_lowercase();

                    if source_exts.contains(&ext.as_str()) {
                        // Source file change - regenerate contract
                        println!(
                            "INFO: Source change: {}",
                            p.file_name().unwrap_or_default().to_string_lossy()
                        );
                        if let Ok(source) = std::fs::read_to_string(p) {
                            match aden_parse::parse_file(p, &source) {
                                Ok(mut docs) if !docs.is_empty() => {
                                    let watch_root = find_project_root(path);
                                    for doc in &mut docs {
                                        sanitize_source_file(doc, &watch_root);
                                        let safe_anchor = sanitize_anchor(&doc.anchor);
                                        let out_path =
                                            contracts_dir.join(format!("{}.adoc", safe_anchor));
                                        if std::fs::write(&out_path, aden_emit::emit_document(doc))
                                            .is_ok()
                                        {
                                            contracts_regenerated += 1;
                                        }
                                    }
                                }
                                Ok(_) => {}
                                Err(aden_core::Error::UnsupportedLanguage(_)) => {}
                                Err(e) => eprintln!("ERROR: Parse failed: {}", e),
                            }
                        }
                    } else if ext == "adoc" || ext == "aden" {
                        // Doc file change - validate
                        if let Err(e) = perform_check(path) {
                            eprintln!("ERROR: Check failed: {}", e);
                        }
                    }
                }
            }

            // Summary
            if contracts_regenerated > 0 {
                println!("INFO: Regenerated {} contract(s)", contracts_regenerated);
            }

            // Graph sync: keep the store-first knowledge graph current. The
            // per-file .adoc emit above does not touch .aden/store, so without
            // this `query`/`asm`/`locate` would serve a stale graph. Re-running
            // the gen path indexes changed files, prunes deleted symbols, and
            // re-links edges — the same logic `aden gen` uses — so the graph
            // stays consistent (not just the contract files).
            if graph_sync && !paths_to_process.is_empty() {
                match crate::commands::generate::cmd_gen(path, true) {
                    Ok(()) => println!("INFO: Graph synced ({})", path.display()),
                    Err(e) => eprintln!("ERROR: Graph sync failed: {}", e),
                }
            }

            // Unified sync mode: run gen + check + heal
            if sync_all && !paths_to_process.is_empty() {
                println!("INFO: Running unified sync...");

                // Run check
                if let Err(e) = crate::util::perform_check(path) {
                    let has_errors = format!("{:?}", e).contains("ERROR:");
                    if has_errors {
                        eprintln!("CHECK: {}", e);
                    }
                } else {
                    println!("CHECK: All references valid");
                }

                // Run heal scan (summary only)
                #[cfg(feature = "watch")]
                {
                    use aden_heal::{Scanner, generate};
                    let scanner = Scanner::new(path);
                    if let Ok(events) = scanner.scan() {
                        let report = generate(events.clone(), path);
                        println!("HEAL: Health score = {:.2}", report.overall_score);
                        if !events.is_empty() {
                            println!("HEAL: {} drift event(s) detected", events.len());
                        }
                    }
                }
            }
        }

        // Small sleep to prevent CPU spinning
        std::thread::sleep(Duration::from_millis(10));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typo_advisory_is_bounded_deterministic_and_non_traversing() {
        let suggestions = (0..12)
            .map(|index| format!("aden://module/project/src/lib.rs#candidate_{index}"))
            .collect::<Vec<_>>();
        let advisory = render_not_found_advisory("canddiate_0", &suggestions);
        assert!(advisory.contains("up to 8"));
        assert!(advisory.contains("ranked deterministically by edit distance"));
        assert!(advisory.contains("never selected automatically as structural traversal targets"));
        assert!(advisory.contains("crates/aden-graph/src/cache.rs"));
        assert!(!advisory.contains("candidate_8"));
    }

    #[test]
    fn symbolish_tokens_strip_sentence_punctuation() {
        assert_eq!(
            symbolish_tokens("Explain resovle_anchor_detailed. Then inspect Type::method()."),
            vec!["resovle_anchor_detailed", "Type::method"]
        );
    }

    #[test]
    fn typo_advisory_requires_explicit_recovery_intent() {
        assert!(asks_about_symbol_recovery(
            "What does the misspelled symbol do?"
        ));
        assert!(asks_about_symbol_recovery(
            "Did you mean another identifier?"
        ));
        assert!(!asks_about_symbol_recovery(
            "How does resolve_anchor_detailed protect callers?"
        ));
    }

    #[test]
    fn consumer_context_requires_relationship_language() {
        for question in [
            "Who calls this function?",
            "Which commands depend on this contract?",
            "How does this guard downstream queries?",
            "How does this protect consumers from ambiguous input?",
        ] {
            assert!(asks_for_consumer_context(question), "{question}");
        }
        assert!(!asks_for_consumer_context(
            "How does resolve_anchor_detailed resolve an exact symbol?"
        ));
    }

    #[test]
    fn typo_advisory_precedes_context_and_respects_budget() {
        let advisory = render_not_found_advisory(
            "resovle_anchor_detailed",
            &["aden://module/aden-graph/src/cache.rs#resolve_anchor_detailed".to_string()],
        );
        let body = "body ".repeat(2_000);
        let combined = prepend_bounded_advisory(&body, &advisory, 512);
        assert!(combined.starts_with("// Symbol resolution advisory"));
        assert!(combined.len() <= 512 * 4);
        assert!(combined.contains("resolve_anchor_detailed"));
    }

    #[test]
    fn selection_routing_requires_implementation_and_alternatives() {
        for question in [
            "Where does Engine choose between fast and safe search?",
            "Which function decides whether to use buffered output?",
            "How does Engine switch between workers?",
        ] {
            assert!(is_selection_implementation_query(question), "{question}");
        }
        for question in [
            "How do I choose between fast and safe search?",
            "Which flag selects between modes?",
            "Where does the guide explain whether to select a mode?",
            "Where is select_backend defined?",
            "How does Engine search files?",
        ] {
            assert!(!is_selection_implementation_query(question), "{question}");
        }
    }

    #[test]
    fn prose_bridges_require_query_overlap_or_explicit_documentation() {
        assert_eq!(prose_bridge_score(0, 0), 0);
        assert_eq!(prose_bridge_score(0, 1), 0);
        assert!(prose_bridge_score(1, 0) > 0);
        assert!(prose_bridge_score(0, 2) > 0);
    }

    #[test]
    fn repository_name_in_document_uri_is_not_a_symbol_match() {
        let results = [result("aden://doc/demo/GUIDE.md/overview", 100.0)];
        let (_, reason) =
            resolve_anchor_fuzzy_with_reason("How does demo work?", &results, |_| 200);
        assert!(!reason.contains("symbol name"), "{reason}");
    }
    use crate::types::QueryIntent;

    #[test]
    fn symbol_resolution_errors_keep_human_and_machine_contracts() {
        let error = SymbolResolutionError::Ambiguous {
            input: "parse".into(),
            path: ".".into(),
            candidates: vec![
                "aden://module/a.rs#parse".into(),
                "aden://module/b.rs#parse".into(),
            ],
        };
        assert!(
            error
                .to_string()
                .contains("Candidates:\n  - aden://module/a.rs#parse")
        );
        let machine = error.machine_json();
        assert_eq!(machine["error"]["code"], "ambiguous_symbol");
        assert_eq!(machine["error"]["candidates"].as_array().unwrap().len(), 2);

        let boxed: Box<dyn std::error::Error> = Box::new(error);
        assert!(boxed.downcast_ref::<SymbolResolutionError>().is_some());
    }

    #[test]
    fn ask_scope_guard_rejects_global_claims_but_keeps_bounded_questions() {
        assert_eq!(
            ask_scope_mismatch("Find all security issues across the repository")
                .map(|(kind, _)| kind),
            Some("repository_wide")
        );
        assert_eq!(
            ask_scope_mismatch("Which part of the CLI has the most complexity?")
                .map(|(kind, _)| kind),
            Some("comparative_audit")
        );
        assert_eq!(
            ask_scope_mismatch("What work remains before release?").map(|(kind, _)| kind),
            Some("exhaustive")
        );
        assert!(ask_scope_mismatch("Where is session authentication enforced?").is_none());
        assert!(ask_scope_mismatch("How does the whole authentication flow work?").is_none());
        assert!(ask_scope_mismatch("What calls MergeProposal::apply?").is_none());
    }

    #[test]
    fn evidence_facets_split_explicit_independent_roles_without_an_llm() {
        let facets = evidence_facet_queries(
            "Which services validate incoming requests, and which workers persist accepted records?",
        );
        assert_eq!(facets.len(), 2);
        assert!(facets[0].contains("validate"));
        assert!(facets[1].contains("persist"));
    }

    #[test]
    fn evidence_facets_leave_single_intent_questions_alone() {
        assert!(evidence_facet_queries("What does parse_file do?").is_empty());
    }

    #[test]
    fn risk_boundary_route_requires_relationship_language() {
        assert!(asks_for_risk_boundary_evidence(
            "What security and execution boundaries does dispatch_request enforce?"
        ));
        assert!(asks_for_risk_boundary_evidence(
            "Which failures does launch_worker handle?"
        ));
        assert!(!asks_for_risk_boundary_evidence(
            "How does dispatch_request work?"
        ));
        assert!(!asks_for_risk_boundary_evidence(
            "Where is security_policy defined?"
        ));
    }

    fn risk_candidate(role: usize, anchor: &str, line: usize, text: &str) -> RiskBoundaryCandidate {
        RiskBoundaryCandidate {
            role,
            specificity: 32,
            distance: 1,
            anchor: anchor.into(),
            file: "src/boundary.rs".into(),
            line,
            text: text.into(),
        }
    }

    #[test]
    fn risk_boundary_selection_requires_four_distinct_source_lines() {
        let shared = risk_candidate(0, "a#validate", 10, "validate(environment);");
        let candidates = vec![
            shared.clone(),
            RiskBoundaryCandidate { role: 1, ..shared },
            risk_candidate(1, "a#spawn", 20, "child.env_clear();"),
            risk_candidate(2, "a#spawn", 30, "child.kill_on_drop(true);"),
            risk_candidate(3, "b#sanitize", 40, "sanitize(message);"),
        ];
        let selected = select_risk_boundary_candidates(candidates).unwrap();
        assert_eq!(selected.len(), 4);
        assert_eq!(selected[1].line, 20);
        let unique: HashSet<_> = selected
            .iter()
            .map(|candidate| (&candidate.file, candidate.line))
            .collect();
        assert_eq!(unique.len(), 4);
        assert!(select_risk_boundary_candidates(selected[..3].to_vec()).is_none());
    }

    #[test]
    fn risk_boundary_core_prevents_attributing_subsystem_roles_to_a_leaf() {
        let leaf_only = vec![
            RiskBoundaryCandidate {
                distance: 0,
                ..risk_candidate(3, "b#sanitize", 40, "redact(message);")
            },
            risk_candidate(0, "a#validate", 10, "confine(input);"),
            risk_candidate(1, "a#spawn", 20, "child.env_clear();"),
            risk_candidate(2, "a#spawn", 30, "child.kill_on_drop(true);"),
        ];
        assert!(!has_risk_boundary_core(&leaf_only));

        let mut boundary = leaf_only;
        boundary.push(RiskBoundaryCandidate {
            distance: 0,
            ..risk_candidate(2, "b#sanitize", 41, "timeout(child);")
        });
        assert!(has_risk_boundary_core(&boundary));
    }

    #[test]
    fn risk_boundary_selection_and_receipt_are_deterministic_and_bounded() {
        let candidates = vec![
            risk_candidate(0, "a#validate", 10, "confine(input);"),
            risk_candidate(1, "a#spawn", 20, "child.env_clear();"),
            risk_candidate(2, "a#spawn", 30, "child.kill_on_drop(true);"),
            risk_candidate(3, "b#sanitize", 40, "redact(message);"),
        ];
        let expected = select_risk_boundary_candidates(candidates.clone()).unwrap();
        let mut reversed = candidates;
        reversed.reverse();
        assert_eq!(expected, select_risk_boundary_candidates(reversed).unwrap());
        let (context, anchors) = render_risk_boundary_evidence(&expected, 512).unwrap();
        assert!(context.contains(
            "evidence-role routing selected 4 distinct source facets from 4 distinct source lines"
        ));
        assert!(context.contains("validation:"));
        assert!(context.contains("environment:"));
        assert!(context.contains("cleanup:"));
        assert!(context.contains("error handling:"));
        assert_eq!(anchors, vec!["a#spawn", "a#validate", "b#sanitize"]);
        assert!(render_risk_boundary_evidence(&expected, 16).is_none());
    }

    #[test]
    fn prose_facets_split_explicit_conjunction_without_an_llm() {
        assert_eq!(
            prose_conjunction_facets(
                "How were token savings calculated and what did the timeline viewer add"
            ),
            vec![
                "How were token savings calculated",
                "what did the timeline viewer add"
            ]
        );
        assert!(prose_conjunction_facets("How does reset work?").len() < 2);
    }

    #[test]
    fn focused_prose_passages_cover_distinct_evidence_roles_within_budget() {
        let source = [
            "Overview\n\nA long generic introduction about the operation and its history.",
            "Preparation\n\nBefore starting, ensure the workspace is clean and ready.",
            "Resolution\n\nManually resolve the conflict with the merge tool.",
            "Background\n\nUnrelated implementation history and acknowledgements.",
            "Appendix\n\nMore unrelated notes to make this a multi-passage document.",
        ]
        .join("\n\n");
        let output = focused_prose_passages(
            &source,
            "How should I prepare and manually resolve the conflict?",
            128,
        )
        .expect("focused passages");
        assert!(output.contains("workspace is clean"));
        assert!(output.contains("Manually resolve"));
        assert!(output.len() <= 128 * 4);
    }

    #[test]
    fn focused_prose_passages_return_none_for_tiny_sources() {
        assert!(focused_prose_passages("one short paragraph", "when does it stop?", 128).is_none());
    }

    #[test]
    fn focused_prose_passages_keep_headings_and_route_failure_evidence() {
        let source = [
            "== Overview\n\nA general introduction to sparse routing.",
            "== Normal path\n\nTokens select experts using learned scores.",
            "== Failure boundary\n\nAt batch size 1 the balancing signal disappears and routing becomes unbalanced.",
            "== Appendix\n\nAdditional unrelated implementation notes.",
        ]
        .join("\n\n");
        let output = focused_prose_passages(&source, "Why can expert load balancing fail?", 128)
            .expect("focused passages");
        assert!(output.contains("Failure boundary"));
        assert!(output.contains("signal disappears"));
        assert!(output.len() <= 128 * 4);
    }

    #[test]
    fn focused_prose_passages_cover_preparation_and_manual_resolution() {
        let filler = "Complex merge conflicts can have many causes and require careful review.";
        let source = format!(
            "==== Merge Conflicts\n\nFirst make sure your working directory is clean before starting.\n\n{}\n\n{}\n\n{}\n\n===== Manual File Re-merging\n\nExtract all three stages into the working directory.\n\nNow manually fix the whitespace issue and re-merge with the git merge-file command.",
            filler, filler, filler
        );
        let output = focused_prose_passages(
            &source,
            "How should I prepare for and manually resolve a complex merge conflict?",
            256,
        )
        .expect("long prose should be passage-ranked");

        assert!(output.contains("working directory is clean"));
        assert!(output.contains("git merge-file command"));
    }

    #[test]
    fn focused_prose_passages_stop_after_proving_term_coverage() {
        let source = "==== Credential helpers\n\nCache keeps credentials in memory while store saves them on disk.\n\nAn unrelated historical paragraph supplies enough source length for passage selection.\n\nAnother unrelated implementation paragraph discusses portability concerns.\n\nA final unrelated paragraph discusses configuration syntax and examples.";
        let output = focused_prose_passages(
            source,
            "How do credential cache and store helpers differ?",
            256,
        )
        .expect("long prose should be passage-ranked");

        assert!(output.contains("Cache keeps credentials"));
        assert!(!output.contains("---"));
    }

    #[test]
    fn focused_prose_passages_retain_each_conjunction_facet_winner() {
        let source = "==== Serving\n\nPagedAttention avoids fragmentation in the KV cache.\n\nA generic serving overview mentions batching and waste.\n\nContinuous batching reconfigures the live batch after each decoding step.\n\nAn unrelated paragraph discusses deployment topology and monitoring.";
        let output = focused_prose_passages(
            source,
            "How do PagedAttention and continuous batching reduce serving waste?",
            256,
        )
        .expect("long prose should be passage-ranked");

        assert!(output.contains("PagedAttention avoids fragmentation"));
        assert!(output.contains("Continuous batching reconfigures"));
    }

    #[test]
    fn evidence_facets_do_not_split_generic_conjunctions() {
        assert!(
            evidence_facet_queries("How are transactions committed and conflicts reported?")
                .is_empty()
        );
    }

    #[test]
    fn evidence_facets_split_balanced_conjunction_roles() {
        let facets = evidence_facet_queries(
            "How do concurrent consumers load snapshots and how do serialized producers publish updates?",
        );
        assert_eq!(facets.len(), 2);
    }

    #[test]
    fn evidence_facets_do_not_inject_domain_vocabulary() {
        let facets = evidence_facet_queries(
            "Where are request handlers registered, which registry lists available handlers, and which runtime handlers become active?",
        );
        assert_eq!(facets.len(), 3);
        assert!(facets.iter().all(|facet| !facet.contains("tool")));
        assert!(facets.iter().all(|facet| !facet.contains("session")));
    }

    #[test]
    fn explicit_symbols_preserve_qualification_without_call_syntax() {
        assert_eq!(
            explicit_symbol_token("What boundaries does run_aden_command enforce?"),
            Some("run_aden_command".to_string())
        );
        assert_eq!(
            explicit_symbol_token("Where is `res.json` defined?"),
            Some("res.json".into())
        );
        assert_eq!(
            explicit_symbol_token("Find Application.full_dispatch_request."),
            Some("Application.full_dispatch_request".into())
        );
        assert_eq!(
            explicit_symbol_token("Where is FileLock::acquire_timeout defined?"),
            Some("FileLock::acquire_timeout".into())
        );
    }

    #[test]
    fn normative_workflow_questions_prefer_usage_contracts() {
        assert!(prefers_usage_contract_prose(
            "When should an agent run aden gen during the normal edit loop?"
        ));
        assert!(prefers_usage_contract_prose(
            "Do I need to run the formatter?"
        ));
        assert!(!prefers_usage_contract_prose(
            "How does FileLock::acquire_timeout work?"
        ));
    }

    // ---- classify_intent: previously-misrouting phrasings now route correctly.

    /// "what breaks if I change X" used to fall through to General (the old
    /// first-match chain had no "what breaks"/"if i change" signal). It must
    /// now route to an actionable intent (Debug via "break"/"breaks", or Impact
    /// via the "what breaks"/"if i change" phrases) — never General.
    #[test]
    fn classify_what_breaks_if_i_change_not_general() {
        let intent = classify_intent("what breaks if I change parse_file");
        assert!(
            matches!(intent, QueryIntent::Debug | QueryIntent::Impact),
            "expected Debug or Impact, got {:?}",
            intent
        );
        assert!(
            !matches!(intent, QueryIntent::General),
            "must not route to General"
        );
    }

    /// "what is affected by modifying X": the generic Explain "what is" phrase
    /// used to shadow this. Score-and-max gives Impact (affected + what is
    /// affected = 2) the win over Explain ("what is" = 1).
    #[test]
    fn classify_what_is_affected_routes_impact_not_explain() {
        let intent = classify_intent("what is affected by modifying the scanner");
        assert!(
            matches!(intent, QueryIntent::Impact),
            "expected Impact, got {:?}",
            intent
        );
        assert!(
            !matches!(intent, QueryIntent::Explain),
            "must not route to Explain"
        );
    }

    #[test]
    fn classify_what_is_the_impact_routes_impact() {
        let intent = classify_intent("what is the impact of changing the store");
        assert!(
            matches!(intent, QueryIntent::Impact),
            "expected Impact, got {:?}",
            intent
        );
    }

    #[test]
    fn classify_blast_radius_routes_impact() {
        let intent = classify_intent("blast radius of resolve_anchor");
        assert!(
            matches!(intent, QueryIntent::Impact),
            "expected Impact, got {:?}",
            intent
        );
    }

    #[test]
    fn classify_how_do_i_use_routes_usage() {
        let intent = classify_intent("how do I use the assembler");
        assert!(
            matches!(intent, QueryIntent::Usage),
            "expected Usage, got {:?}",
            intent
        );
    }

    #[test]
    fn classify_how_does_work_routes_explain() {
        let intent = classify_intent("how does the cache work");
        assert!(
            matches!(intent, QueryIntent::Explain),
            "expected Explain, got {:?}",
            intent
        );
    }

    /// "how to use X" (the imperative phrasing, distinct from "how do I use X")
    /// also routes to Usage via the "how to" phrase.
    #[test]
    fn classify_how_to_use_routes_usage() {
        let intent = classify_intent("how to use the assembler");
        assert!(
            matches!(intent, QueryIntent::Usage),
            "expected Usage, got {:?}",
            intent
        );
    }

    #[test]
    fn classify_how_many_routes_count() {
        let intent = classify_intent("how many edge types are there");
        assert!(
            matches!(intent, QueryIntent::Count),
            "expected Count, got {:?}",
            intent
        );
    }

    /// "how many callers does X have" ties Count ("how many") with Impact
    /// ("caller"); Count must win now that it precedes Impact in PRIORITY,
    /// so a counting question is a depth-1 tally, not a blast-radius traversal.
    #[test]
    fn classify_how_many_callers_routes_count() {
        let intent = classify_intent("how many callers does parse_file have");
        assert!(
            matches!(intent, QueryIntent::Count),
            "expected Count, got {:?}",
            intent
        );
    }

    /// "how many functions depend on X" likewise resolves to Count, not Impact.
    #[test]
    fn classify_how_many_depend_routes_count() {
        let intent = classify_intent("how many functions depend on the store");
        assert!(
            matches!(intent, QueryIntent::Count),
            "expected Count, got {:?}",
            intent
        );
    }

    /// "how do I debug X" ties Debug ("debug") with Usage ("how do i"); Debug
    /// wins because it leads PRIORITY.
    #[test]
    fn classify_how_do_i_debug_routes_debug() {
        let intent = classify_intent("how do I debug the assembler");
        assert!(
            matches!(intent, QueryIntent::Debug),
            "expected Debug, got {:?}",
            intent
        );
    }

    #[test]
    fn classify_refactor_routes_refactor() {
        let intent = classify_intent("refactor the traverse module");
        assert!(
            matches!(intent, QueryIntent::Refactor),
            "expected Refactor, got {:?}",
            intent
        );
    }

    /// Empty/no-signal questions fall back to General.
    #[test]
    fn classify_no_signal_routes_general() {
        let intent = classify_intent("the quick brown fox");
        assert!(
            matches!(intent, QueryIntent::General),
            "expected General, got {:?}",
            intent
        );
    }

    // ---- auto_boosted_budget: float boost math.

    /// Boost is monotonically non-decreasing in avg_score.
    #[test]
    fn auto_boost_monotonic_in_avg_score() {
        let base = 1_000usize;
        let mut prev = 0usize;
        let mut score = 0.0f64;
        while score <= 2.0 {
            let b = auto_boosted_budget(base, score);
            assert!(
                b >= prev,
                "budget decreased at score {}: {} < {}",
                score,
                b,
                prev
            );
            prev = b;
            score += 0.05;
        }
    }

    /// Very high relevance is capped at AUTO_BUDGET_CAP, and the ×4 ceiling from
    /// AUTO_BOOST_MAX holds for a base small enough not to hit the cap first.
    #[test]
    fn auto_boost_capped() {
        // Huge avg_score: boost clamps to AUTO_BOOST_MAX (3.0) → ×4 of base.
        let base = 1_000usize;
        assert_eq!(auto_boosted_budget(base, 1_000.0), 4_000);
        // A base large enough that ×4 would exceed the hard cap is clamped.
        assert_eq!(auto_boosted_budget(100_000, 1_000.0), AUTO_BUDGET_CAP);
        // zero relevance leaves the budget untouched.
        assert_eq!(auto_boosted_budget(base, 0.0), base);
    }

    /// A mid relevance produces a non-integer-multiple boost, proving the old
    /// integer truncation is gone. avg_score 0.3 → boost 0.6 → 1.6× base.
    #[test]
    fn auto_boost_mid_relevance_is_fractional() {
        // 1000 * (1 + 0.3*2.0) = 1000 * 1.6 = 1600 — not a clean integer
        // multiple of base, which the old `(score as usize)`-style truncation
        // could never produce (it would have snapped to 1000 or 2000).
        assert_eq!(auto_boosted_budget(1_000, 0.3), 1_600);
        assert_ne!(auto_boosted_budget(1_000, 0.3), 1_000);
        assert_ne!(auto_boosted_budget(1_000, 0.3), 2_000);
        // 1234 * (1 + 0.25*2.0) = 1234 * 1.5 = 1851 (rounded from 1851.0).
        assert_eq!(auto_boosted_budget(1_234, 0.25), 1_851);
    }

    // ---- ask budget selection: bounded by default, expansion is opt-in.
    fn select_ask_budget(
        expand: bool,
        strict: bool,
        budget: usize,
        avg_score: Option<f64>,
    ) -> usize {
        match (expand, strict, avg_score) {
            (true, false, Some(avg)) => auto_boosted_budget(budget, avg),
            _ => budget,
        }
    }

    #[test]
    fn ask_keeps_base_budget_by_default_and_expands_only_when_requested() {
        let base = 1_000usize;
        let avg = 0.3f64;
        assert_eq!(select_ask_budget(false, false, base, Some(avg)), base);
        assert_eq!(
            select_ask_budget(true, false, base, Some(avg)),
            auto_boosted_budget(base, avg)
        );
        assert!(select_ask_budget(true, false, base, Some(avg)) > base);
    }

    #[test]
    fn ask_strict_uses_exact_budget() {
        let base = 1_000usize;
        assert_eq!(select_ask_budget(true, true, base, Some(0.3)), base);
        assert_eq!(select_ask_budget(true, true, base, Some(1_000.0)), base);
        // A pinned --from anchor has no search relevance (None) → base.
        assert_eq!(select_ask_budget(true, false, base, None), base);
    }

    #[test]
    fn strict_serialized_response_never_exceeds_budget_and_preserves_utf8() {
        let input = "café 你好 🚀 ".repeat(80);
        for budget in [15, 16, 64] {
            let output = strict_serialized_response(&input, budget);
            assert!(
                output.len().div_ceil(4) <= budget,
                "{} tokens exceeded strict budget {}",
                output.len().div_ceil(4),
                budget
            );
            assert_eq!(output, MINIMAL_INCOMPLETE_RECEIPT);
        }
        assert!(validate_strict_budget(true, 14).is_err());
        assert!(validate_strict_budget(true, 15).is_ok());
    }

    #[test]
    fn provenance_uses_only_existing_budget_headroom() {
        let body = "useful context";
        let with_source = prepend_provenance_if_fits(body, "src/main.rs", 32);
        assert!(with_source.starts_with("// source: src/main.rs\n"));
        assert!(with_source.ends_with(body));

        let full = "x".repeat(128);
        assert_eq!(prepend_provenance_if_fits(&full, "src/main.rs", 32), full);
        assert_eq!(prepend_provenance_if_fits(body, "", 32), body);
        assert_eq!(
            prepend_provenance_if_fits("source: src/main.rs", "src/main.rs", 32),
            "source: src/main.rs"
        );

        let prose = format!("_alias\n\n_alias\nTitle\n{}", "x".repeat(96));
        let compact = prepend_provenance_if_fits(
            &prose,
            "book/sections/aliases.adoc",
            prose.len().div_ceil(4),
        );
        assert!(compact.starts_with("@aliases.adoc\n\nTitle\n"));
        assert!(compact.len() <= prose.len());
        assert!(compact.ends_with(&"x".repeat(96)));
    }

    fn result(anchor: &str, score: f64) -> SearchResult {
        SearchResult {
            anchor: anchor.to_string(),
            source_path: std::path::PathBuf::new(),
            score,
            snippet: String::new(),
        }
    }

    #[test]
    fn test_anchor_detection_is_language_agnostic() {
        assert!(is_test_anchor("aden://module/p/test_context.py#callback"));
        assert!(is_test_anchor("aden://module/p/command_test.go#TestRun"));
        assert!(is_test_anchor("aden://module/p/test/main.ts#run"));
        assert!(is_test_anchor("aden://module/p/foo.test.ts#x"));
        assert!(is_test_anchor("aden://module/p/foo.spec.js#x"));
        assert!(is_test_anchor("aden://module/p/__tests__/foo.js#x"));
        assert!(is_test_anchor(
            "aden://module/aden-mcp/src/resident.rs#tests::cancellation_leaves_no_worker_or_stale_response_for_next_call"
        ));
        assert!(is_test_anchor("aden://module/p/foo.rs#sub::tests::case"));
        // Production code must NOT be flagged.
        assert!(!is_test_anchor("aden://module/p/src/click/core.py#Command"));
        assert!(!is_test_anchor("aden://module/p/command.go#Execute"));
        assert!(!is_test_anchor("aden://module/p/latest.ts#x"));
        assert!(!is_test_anchor(
            "aden://module/aden-mcp/src/resident.rs#ResidentSession::open"
        ));
        assert!(!is_test_anchor("aden://module/p/foo.rs#attestation_verify"));
    }

    #[test]
    fn ask_routing_skips_test_fixture_for_production_symbol() {
        // The Python-click repro: query word "callback" matches a test fixture
        // symbol, but the production symbol must win.
        let results = vec![
            result("aden://module/p/test_context.py#callback", 30.0),
            result("aden://module/p/core.py#Command", 29.0),
        ];
        let chosen =
            resolve_anchor_fuzzy("how does a command invoke the callback", &results, |_| 100);
        assert_eq!(chosen, "aden://module/p/core.py#Command");
    }

    #[test]
    fn ask_routing_does_not_let_generic_symbol_word_override_clear_prose_winner() {
        let results = vec![
            result("aden://doc/rustfmt/README.md/h2running", 40.0),
            result(
                "aden://module/rustfmt/src/main.rs#convert_message_format_to_args",
                23.0,
            ),
        ];
        let chosen = resolve_anchor_fuzzy(
            "How do I install rustfmt and format an entire project?",
            &results,
            |_| 100,
        );
        assert_eq!(chosen, "aden://doc/rustfmt/README.md/h2running");
    }

    #[test]
    fn explicit_call_matches_final_component_of_qualified_symbol() {
        let results = vec![
            result("aden://doc/kin/.github/docs/openapi3.txt#p315", 49.0),
            result(
                "aden://module/kin/openapi3/license.go#License.MarshalYAML",
                44.0,
            ),
        ];
        let chosen = resolve_anchor_fuzzy("Fix License MarshalYAML()", &results, |_| 100);
        assert_eq!(
            chosen,
            "aden://module/kin/openapi3/license.go#License.MarshalYAML"
        );
    }

    #[test]
    fn camelcase_target_matches_component_of_qualified_method() {
        let results = vec![
            result("aden://doc/pi/docs/extensions.md/h1extensions", 82.0),
            result(
                "aden://module/pi/src/agent-session.ts#AgentSession._installAgentToolHooks",
                43.0,
            ),
        ];
        let chosen = resolve_anchor_fuzzy(
            "How does AgentSession intercept extension tool calls?",
            &results,
            |_| 100,
        );
        assert_eq!(
            chosen,
            "aden://module/pi/src/agent-session.ts#AgentSession._installAgentToolHooks"
        );
    }

    #[test]
    fn all_caps_document_acronym_is_not_a_camelcase_symbol_target() {
        assert!(!has_symbolish_token(
            "What README sequence validates a request?"
        ));
        assert!(has_symbolish_token(
            "How does AgentSession validate a request?"
        ));
    }

    fn result_with_path(anchor: &str, source: &str, score: f64) -> SearchResult {
        SearchResult {
            anchor: anchor.to_string(),
            source_path: std::path::PathBuf::from(source),
            score,
            snippet: String::new(),
        }
    }

    #[test]
    fn ask_routing_skips_dir_only_test_fixture_via_source_path() {
        // The module-form anchor flattens the directory, so `typing_route.py`
        // hides that it lives under tests/. With source_path-aware detection the
        // production symbol must still win even though the fixture scores higher.
        let results = vec![
            result_with_path(
                "aden://module/flask/typing_route.py#View.dispatch_request",
                "tests/type_check/typing_route.py",
                30.0,
            ),
            result_with_path(
                "aden://module/flask/app.py#Flask.dispatch_request",
                "src/flask/app.py",
                28.0,
            ),
        ];
        let chosen = resolve_anchor_fuzzy("how is dispatching handled", &results, |_| 100);
        assert_eq!(chosen, "aden://module/flask/app.py#Flask.dispatch_request");
    }

    /// Wave 1 (`Tests` edges): gen classifies a symbol's source file with the
    /// SAME markers ask-routing uses — relative paths gain a leading slash so
    /// the first segment can match `/tests/`-style markers.
    #[test]
    fn test_source_path_matches_relative_first_segment() {
        assert!(is_test_source_path("tests/greeter_test.rs"));
        assert!(is_test_source_path(
            "crates/aden-cli/tests/mcp_flag_parity.rs"
        ));
        assert!(is_test_source_path("src/__tests__/app.spec.ts"));
        // Rust's conventional split-out test module file.
        assert!(is_test_source_path("crates/aden-parse/src/tests.rs"));
        assert!(is_test_source_path("tests.rs"));
        assert!(!is_test_source_path("src/lib.rs"));
        // A production file that merely ENDS in "tests" must not be swept in.
        assert!(!is_test_source_path("src/mytests.rs"));
        assert!(!is_test_source_path(""));
    }

    #[test]
    fn ask_routing_prefers_substantive_symbol_over_thin_stub() {
        // Two production symbols in-band; the thin abstract method scores higher
        // but the substantive dispatcher (more indexed tokens) must win.
        let results = vec![
            result("aden://module/flask/views.py#View.dispatch_request", 30.0),
            result("aden://module/flask/app.py#Flask.dispatch_request", 28.0),
        ];
        let token_count = |a: &str| {
            if a.contains("app.py") { 200 } else { 10 }
        };
        let chosen = resolve_anchor_fuzzy("how are views dispatched", &results, token_count);
        assert_eq!(chosen, "aden://module/flask/app.py#Flask.dispatch_request");
    }

    #[test]
    fn ask_routing_relaxes_when_only_test_symbols_exist() {
        // If every candidate is a test symbol, routing must still return one
        // rather than nothing (query may genuinely be about the test suite).
        let results = vec![
            result("aden://module/p/test_a.py#helper", 30.0),
            result("aden://module/p/test_b.py#other", 29.0),
        ];
        let chosen = resolve_anchor_fuzzy("explain the helper test", &results, |_| 100);
        assert!(is_test_anchor(&chosen));
    }

    #[test]
    fn inband_alternates_empty_for_clear_winner() {
        // Runner-up is more than the noise band below the leader → no alternates.
        let results = vec![
            result("a", 30.0),
            result("b", 30.0 - ANCHOR_NOISE_BAND - 0.1),
            result("c", 5.0),
        ];
        assert!(inband_alternate_candidates("a", &results, 2).is_empty());
    }

    #[test]
    fn inband_alternates_collects_near_ties_excluding_primary() {
        // b and c are within the band; a (the primary) is excluded; d is out of band.
        let results = vec![
            result("a", 30.0),
            result("b", 28.0),
            result("c", 26.0),
            result("d", 10.0),
        ];
        assert_eq!(
            inband_alternate_candidates("a", &results, 2),
            vec!["b", "c"]
        );
        // `max` caps the count and rank order is preserved.
        assert_eq!(inband_alternate_candidates("a", &results, 1), vec!["b"]);
        // When the primary is the rank-2 anchor, it is still excluded.
        assert_eq!(
            inband_alternate_candidates("b", &results, 2),
            vec!["a", "c"]
        );
    }

    #[test]
    fn inband_alternates_dedupes_repeated_anchors() {
        let results = vec![result("a", 30.0), result("b", 29.0), result("b", 28.0)];
        assert_eq!(inband_alternate_candidates("a", &results, 5), vec!["b"]);
    }

    #[test]
    fn inband_alternates_use_relative_band_and_distinct_files() {
        let results = vec![
            result_with_path("a", "generated/maps.sh", 1500.0),
            result_with_path("a-helper", "generated/maps.sh", 1475.0),
            result_with_path("b", "src/maplike.go", 1429.0),
            result_with_path("c", "src/unrelated.go", 1300.0),
        ];
        assert_eq!(inband_alternate_candidates("a", &results, 1), vec!["b"]);
    }

    // ---- conceptual/overview routing: broad questions prefer curated prose.

    /// The polyglot proof: a mixed Go+Markdown corpus — nothing aden-specific.
    /// A broad conceptual question routes to the prose overview even though
    /// code symbols outscore it within the noise band; the discrimination is
    /// purely the anchor SCHEME (`aden://doc/…`), never a filename or format.
    #[test]
    fn ask_routing_overview_prefers_prose_over_code() {
        let q = "what is the design philosophy of widgetd";
        let intent = classify_intent(q);
        assert!(
            is_overview_query(q, &intent),
            "signal must engage for {q:?}"
        );
        let results = vec![
            result_with_path(
                "aden://module/widgetd/server.go#Server.Run",
                "internal/server.go",
                30.0,
            ),
            result_with_path(
                "aden://doc/widgetd/docs/design.md/h1widgetd-design",
                "docs/design.md",
                29.0,
            ),
            result_with_path("aden://module/widgetd/main.go#main", "cmd/main.go", 28.0),
        ];
        let chosen =
            resolve_anchor_overview(q, &results, &|_| 100, &std::collections::HashMap::new());
        assert_eq!(
            chosen.expect("prose doc in band must be chosen").0,
            "aden://doc/widgetd/docs/design.md/h1widgetd-design"
        );
    }

    /// A project-identity question ("what is <project>?") carries no lexical
    /// signal — every anchor mentions the project name — so routing heads for
    /// the corpus front door (README/index) rather than whichever section
    /// BM25-noise ranked first.
    #[test]
    fn ask_routing_identity_question_prefers_entry_doc() {
        let q = "what is widgetd";
        let intent = classify_intent(q);
        assert!(is_overview_query(q, &intent));
        let results = vec![
            result("aden://doc/widgetd/guide.md/h2advanced-usage", 9.5),
            result("aden://doc/widgetd/README.md/h2quick-start", 9.0),
            result("aden://module/widgetd/main.go#main", 8.9),
        ];
        let chosen =
            resolve_anchor_overview(q, &results, &|_| 100, &std::collections::HashMap::new());
        assert_eq!(
            chosen.expect("entry doc must be chosen").0,
            "aden://doc/widgetd/README.md/h2quick-start"
        );
    }

    /// The overview preference must stand down for queries that name a code
    /// symbol (snake_case / PascalCase / call syntax) and for non-broad intents
    /// — those keep today's routing byte-identically.
    #[test]
    fn overview_signal_stands_down_for_precise_or_narrow_queries() {
        for q in [
            "how does resolve_anchor_fuzzy work", // snake_case symbol
            "what is AdenConfig",                 // PascalCase symbol
            "what does parse_file() return",      // explicit call syntax
            "how do I use the assembler",         // Usage intent, not broad
        ] {
            let intent = classify_intent(q);
            assert!(
                !is_overview_query(q, &intent),
                "signal must NOT engage for {q:?}"
            );
        }
        // …and a question with no overview phrasing stays off too.
        let q = "how does aden integrate with AI agents";
        assert!(!is_overview_query(q, &classify_intent(q)));
    }

    /// No prose doc within the noise band ⇒ the overview resolver yields None
    /// and the caller falls through to the default selection unchanged.
    #[test]
    fn overview_falls_through_when_no_prose_in_band() {
        let results = vec![
            result("aden://module/p/core.py#Engine", 30.0),
            result("aden://doc/p/manual.md/h1manual", 20.0), // out of band
        ];
        assert!(
            resolve_anchor_overview(
                "what is the architecture",
                &results,
                &|_| 100,
                &std::collections::HashMap::new()
            )
            .is_none()
        );
    }

    /// Within-document broadening: the canonical anchor is the SAME-FILE doc
    /// anchor with the highest cross-reference in-degree; anchors of other
    /// files never qualify, and an anchor that already is the most-referenced
    /// one has nothing better.
    #[test]
    fn same_file_canonical_prefers_most_referenced_same_file_anchor() {
        let mut indeg = std::collections::HashMap::new();
        indeg.insert(
            "aden://doc/p/philosophy.adoc#philosophy".to_string(),
            6usize,
        );
        indeg.insert("aden://doc/p/other.adoc#other".to_string(), 9usize);
        assert_eq!(
            same_file_canonical_anchor("aden://doc/p/philosophy.adoc/h1aden-philosophy", &indeg),
            Some(("aden://doc/p/philosophy.adoc#philosophy".to_string(), 6))
        );
        // Already the canonical one — no better same-file target exists.
        assert_eq!(
            same_file_canonical_anchor("aden://doc/p/philosophy.adoc#philosophy", &indeg),
            None
        );
    }
}
