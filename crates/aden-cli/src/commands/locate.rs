// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::{HashSet, VecDeque};
use std::path::Path;

use aden_graph::Direction;

use crate::util::{fmt_score, load_or_build_index, node_to_json, query_index};

fn locate_envelope(
    mode: &str,
    match_kind: &str,
    total: usize,
    items: Vec<serde_json::Value>,
    query: &str,
    path: &Path,
) -> serde_json::Value {
    let returned = items.len();
    let next_actions: Vec<_> = if items.is_empty() {
        super::next_actions::search(
            query,
            path,
            "Search source text for references outside the graph",
        )
        .into_iter()
        .collect()
    } else {
        items
            .iter()
            .take(3)
            .filter_map(|item| {
                super::next_actions::inspect(
                    item["anchor"].as_str()?,
                    path,
                    "Inspect this exact result",
                )
            })
            .collect()
    };
    serde_json::json!({
        "mode": mode,
        "match_kind": match_kind,
        "total": total,
        "returned": returned,
        "truncated": returned < total,
        // `items` remains for compatibility; new consumers use the explicit
        // result metadata plus this stable collection field.
        "items": items,
        "next_actions": next_actions,
    })
}

fn with_anchor_resolution(
    mut envelope: serde_json::Value,
    resolution: &aden_graph::cache::AnchorResolution,
    symbol: &str,
    path: &Path,
) -> serde_json::Value {
    use aden_graph::cache::AnchorResolution;
    envelope["resolution"] = match resolution {
        AnchorResolution::Exact(anchor) => serde_json::json!({
            "state": "exact",
            "complete": true,
            "anchor": anchor,
        }),
        AnchorResolution::Unique { anchor } => serde_json::json!({
            "state": "unique",
            "complete": true,
            "anchor": anchor,
        }),
        AnchorResolution::Ambiguous { candidates } => serde_json::json!({
            "state": "ambiguous",
            "complete": false,
            "candidates": candidates,
            "recovery": "retry with one exact candidate anchor",
        }),
        AnchorResolution::NotFound { suggestions } => serde_json::json!({
            "state": "not_found",
            "complete": false,
            "suggestions": suggestions,
            "recovery": "inspect suggestions or broaden the search; suggestions are never selected automatically",
        }),
    };
    envelope["next_actions"] = serde_json::json!(resolution_actions(resolution, symbol, path));
    envelope
}

fn resolution_actions(
    resolution: &aden_graph::cache::AnchorResolution,
    symbol: &str,
    path: &Path,
) -> Vec<serde_json::Value> {
    use aden_graph::cache::AnchorResolution;
    match resolution {
        AnchorResolution::Exact(anchor) | AnchorResolution::Unique { anchor } => {
            super::next_actions::inspect(anchor, path, "Read the definition and its relationships")
                .into_iter()
                .collect()
        }
        AnchorResolution::Ambiguous { candidates } => candidates
            .iter()
            .take(3)
            .filter_map(|anchor| {
                super::next_actions::inspect(anchor, path, "Inspect this exact candidate")
            })
            .collect(),
        AnchorResolution::NotFound { .. } => [
            super::next_actions::search(
                symbol,
                path,
                "Search source text; no indexed symbol does not prove absence",
            ),
            super::next_actions::tree(path, "Choose a narrower source scope"),
        ]
        .into_iter()
        .flatten()
        .collect(),
    }
}

/// Other store anchors that share `symbol`'s trailing `#symbol` segment, excluding
/// `chosen` (the anchor `understand` resolved to). Non-empty means the name is
/// defined in more than one place, so the single resolved view is incomplete — the
/// siblings carry their own backlinks/impact (M16). Case-insensitive match, sorted
/// + deduped for deterministic output.
fn alternate_anchors<'a>(
    symbol: &str,
    chosen: &str,
    anchors: impl Iterator<Item = &'a str>,
) -> Vec<String> {
    let sym_suffix = format!("#{}", symbol.to_lowercase());
    let mut v: Vec<String> = anchors
        .filter(|a| *a != chosen && a.to_lowercase().ends_with(&sym_suffix))
        .map(|a| a.to_string())
        .collect();
    v.sort();
    v.dedup();
    v
}

/// Resolve a bare symbol name to a single full store anchor (the `understand`
/// resolver). Filters to anchors that contain the symbol, then picks the best by
/// [`aden_graph::cache::anchor_match_rank`] (exact fragment > exact method-name > member > substring),
/// tie-broken by anchor. `None` when nothing matches — callers turn that into a
/// helpful "not found" message. Factored out so it is unit-testable without a live
/// store. Shares its ranking with `cmd_locate` so the two resolvers never disagree.
pub(crate) fn pick_symbol_anchor(symbol: &str, anchors: &[String]) -> Option<String> {
    ranked_symbol_candidates(symbol, anchors).into_iter().next()
}

/// Return every equally-best canonical anchor for a natural symbol spelling.
/// Callers that need a definitive target (notably `understand`) must treat more
/// than one candidate as ambiguity instead of silently choosing lexical order.
fn ranked_symbol_candidates(symbol: &str, anchors: &[String]) -> Vec<String> {
    aden_graph::cache::ranked_anchor_candidates(symbol, anchors)
}

/// Definitive natural-name matches only. Rank-5 substring hits remain useful
/// locate suggestions but must never become structural query targets.
#[cfg(test)]
fn definitive_symbol_candidates(symbol: &str, anchors: &[String]) -> Vec<String> {
    let candidates = ranked_symbol_candidates(symbol, anchors);
    if candidates
        .first()
        .is_some_and(|anchor| aden_graph::cache::anchor_match_rank(anchor, symbol) < 5)
    {
        candidates
    } else {
        Vec::new()
    }
}

/// Backlinks of `anchor` (incoming references) as JSON nodes, one entry per
/// distinct referencer in iteration order. petgraph is a multigraph, so
/// `neighbors_directed` yields a neighbor once per parallel edge (e.g. a module
/// that both Contains and Calls the symbol); without the dedup `understand`
/// listed the same backlink multiple times.
fn collect_unique_backlinks(
    graph: &aden_graph::AdenGraph<aden_graph::DocumentNode, aden_graph::AdenEdge>,
    anchor: &str,
) -> Vec<serde_json::Value> {
    let Some(idx) = graph.get_index(anchor) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut rows: Vec<(bool, String, serde_json::Value)> = Vec::new();
    for neighbor in graph.graph.neighbors_directed(idx, Direction::Incoming) {
        if seen.insert(neighbor) {
            let doc = &graph.graph[neighbor].doc;
            let mut node = node_to_json(&graph.graph[neighbor], 1);
            let mut via: Vec<_> = graph
                .graph
                .edges_connecting(neighbor, idx)
                .map(|edge| edge.weight().edge_type)
                .collect();
            via.sort_by_key(|edge| format!("{edge:?}"));
            via.dedup();
            super::query::annotate_edge_provenance(&mut node, &via);
            let is_test = super::query::is_test_document(doc);
            if is_test {
                node["is_test"] = serde_json::json!(true);
            }
            rows.push((is_test, doc.anchor.clone(), node));
        }
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    rows.into_iter().map(|(_, _, node)| node).collect()
}

/// `aden understand <symbol>` — one-shot symbol comprehension.
///
/// Bundles what previously took four separate invocations (`locate`,
/// `query --backlinks`, `query --impact`, `asm`) into a single coherent report:
///
/// 1. resolve the symbol to its store anchor + definition location,
/// 2. list backlinks (incoming references — who calls/references it),
/// 3. list dependencies (outgoing reach over the shared impact edge set),
/// 4. assemble a context block from that anchor within `budget` tokens.
///
/// Reuses the shared `resolve_anchor_in_store` resolution and the same graph
/// traversal / assembly internals the individual commands use.
/// Downstream-impact reach: BFS over OUTGOING edges from `start`, keeping a
/// neighbor when ANY parallel edge between the pair is an impact edge. Returns
/// `(node, depth)` in BFS order, limited to `max_depth`. Multigraph-correct —
/// `find_edge` returns one arbitrary edge and would drop a neighbor whose
/// impact edge (e.g. `Calls`) coexists with a non-impact one (e.g. `Contains`).
/// Mirrors the bounded `query --impact` traversal.
fn impact_reachable(
    graph: &aden_graph::AdenGraph<aden_graph::DocumentNode, aden_graph::AdenEdge>,
    start: aden_graph::NodeIndex,
    impact_types: &[aden_core::EdgeType],
    max_depth: usize,
) -> Vec<(aden_graph::NodeIndex, usize)> {
    let mut out = Vec::new();
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    visited.insert(start);
    queue.push_back((start, 0usize));
    while let Some((node, d)) = queue.pop_front() {
        if d >= max_depth {
            continue;
        }
        for neighbor in graph.graph.neighbors_directed(node, Direction::Outgoing) {
            let is_impact = graph
                .graph
                .edges_connecting(node, neighbor)
                .any(|e| impact_types.contains(&e.weight().edge_type));
            if is_impact && visited.insert(neighbor) {
                out.push((neighbor, d + 1));
                queue.push_back((neighbor, d + 1));
            }
        }
    }
    out
}

const MAX_DOCUMENTATION_ITEMS: usize = 3;
const MAX_COMMENT_REFERENCES: usize = 4;
const MAX_COMMENT_DOCUMENTS: usize = 16;

type UnderstandGraph = aden_graph::AdenGraph<aden_graph::DocumentNode, aden_graph::AdenEdge>;

fn documentation_file(anchor: &str) -> Option<&str> {
    let (_, location) = anchor.strip_prefix("aden://doc/")?.split_once('/')?;
    let file = location.split('#').next()?;
    [".adoc", ".asciidoc", ".md", ".markdown"]
        .into_iter()
        .find_map(|extension| {
            if file.ends_with(extension) {
                Some(file)
            } else {
                let (prefix, _) = file.split_once(&format!("{extension}/"))?;
                Some(&file[..prefix.len() + extension.len()])
            }
        })
}

fn comment_references<'a>(
    document: &'a aden_core::Document,
    impact: &'a UnderstandGraph,
    reachable: &[(aden_graph::NodeIndex, usize)],
) -> Vec<(String, &'a str, usize)> {
    static CITATION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i:\bADR-[0-9]{1,8}\b)|",
            r"docs/(?:[A-Za-z0-9_.-]+/)*[A-Za-z0-9_.-]+\.(?:markdown|md)",
            r"(?:#[A-Za-z0-9_-]+)?"
        ))
        .unwrap()
    });

    let Some(file) = document.attributes.get("source_file") else {
        return Vec::new();
    };
    let mut references = Vec::new();
    let mut seen = HashSet::new();
    for (doc, depth) in std::iter::once((document, 0))
        .chain(
            reachable
                .iter()
                .map(|&(idx, depth)| (&impact.graph[idx].doc, depth)),
        )
        .filter(|(doc, _)| {
            doc.anchor.starts_with("aden://module/")
                && doc.attributes.get("source_file") == Some(file)
        })
        .take(MAX_COMMENT_DOCUMENTS)
    {
        // Code resolvers place source commentary before generated signature
        // blocks. Inspect the leading paragraph only and keep no comment text.
        if let Some(aden_core::Block::Paragraph(comment)) = doc.blocks.first() {
            let mut end = comment.len().min(2048);
            while !comment.is_char_boundary(end) {
                end -= 1;
            }
            for found in CITATION.find_iter(&comment[..end]) {
                let citation = found.as_str();
                let citation = if citation.starts_with("docs/") {
                    let before = comment[..found.start()].chars().next_back();
                    let after = &comment[found.end()..];
                    let delimiter = |c: char| c.is_whitespace() || "`'\"[]()<>,;".contains(c);
                    if citation.len() > 256
                        || before.is_some_and(|c| !delimiter(c))
                        || after
                            .strip_prefix('.')
                            .unwrap_or(after)
                            .chars()
                            .next()
                            .is_some_and(|c| !delimiter(c))
                    {
                        continue;
                    }
                    citation.to_owned()
                } else {
                    citation.to_ascii_lowercase()
                };
                if seen.insert(citation.clone()) {
                    references.push((citation, doc.anchor.as_str(), depth));
                    if references.len() == MAX_COMMENT_REFERENCES {
                        return references;
                    }
                }
            }
        }
    }
    references
}

fn understand_documentation(
    path: &Path,
    document: &aden_core::Document,
    backlinks: &UnderstandGraph,
    impact: &UnderstandGraph,
    reachable: &[(aden_graph::NodeIndex, usize)],
    max_tokens: usize,
    resolve: impl Fn(&str) -> Option<aden_graph::cache::AnchorResolution>,
) -> Vec<serde_json::Value> {
    use aden_graph::cache::AnchorResolution;
    use serde_json::json;

    if max_tokens == 0 || !document.anchor.starts_with("aden://module/") {
        return Vec::new();
    }
    let mut explicit = Vec::new();
    if let Some(index) = backlinks.get_index(&document.anchor) {
        for neighbor in backlinks
            .graph
            .neighbors_directed(index, Direction::Incoming)
        {
            let anchor = backlinks.graph[neighbor].doc.anchor.as_str();
            if anchor.starts_with("aden://doc/")
                && backlinks
                    .graph
                    .edges_connecting(neighbor, index)
                    .any(|edge| edge.weight().edge_type == aden_core::EdgeType::Documents)
            {
                explicit.push(anchor);
            }
        }
    }
    explicit.sort_unstable();
    explicit.dedup();
    let references = comment_references(document, impact, reachable);
    if explicit.is_empty() && references.is_empty() {
        return Vec::new();
    }
    let Ok(root) = std::fs::canonicalize(crate::util::find_project_root(path)) else {
        return Vec::new();
    };
    let config = aden_core::AdenConfig::load(&root);
    let filter = aden_core::filter::AdenFilter::from_directory(&root);
    let allowed_file = |file: &str| {
        let relative = Path::new(file);
        if relative
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
        {
            return None;
        }
        let real_path = std::fs::canonicalize(root.join(relative)).ok()?;
        let resolved = real_path.strip_prefix(&root).ok()?;
        let allowed = |path: &Path| {
            !config.is_private(path)
                && !config.is_private(Path::new(&crate::util::normalize_sep(path)))
                && !path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| config.is_private_anchor(name))
                && !aden_core::filter::is_secret_path(path)
                && !path
                    .ancestors()
                    .any(|part| !part.as_os_str().is_empty() && filter.should_skip(part))
        };
        (real_path.is_file() && allowed(relative) && allowed(resolved)).then(|| file.to_owned())
    };
    let allowed_anchor = |anchor: &str| {
        if config.is_private_anchor(anchor)
            || anchor
                .rsplit_once('#')
                .is_some_and(|(_, fragment)| config.is_private_anchor(fragment))
        {
            return None;
        }
        allowed_file(documentation_file(anchor)?)
    };
    let mut candidates: Vec<_> = explicit
        .into_iter()
        .take(MAX_COMMENT_DOCUMENTS)
        .filter_map(|anchor| {
            Some(json!({
                "anchor": anchor,
                "file": allowed_anchor(anchor)?,
                "provenance": "explicit_documentation_backlink",
            }))
        })
        .collect();
    if candidates.is_empty() {
        candidates.extend(references.into_iter().filter_map(|(id, source, depth)| {
            let evidence = json!({ "reference": id, "anchor": source, "dependency_depth": depth });
            if id.starts_with("docs/") {
                let (file, fragment) = id.split_once('#').unwrap_or((&id, ""));
                if config.is_private_anchor(fragment) {
                    return None;
                }
                return Some(json!({
                    "file": allowed_file(file)?,
                    "provenance": "source_comment_file_reference",
                    "evidence": evidence,
                }));
            }
            let AnchorResolution::Unique { anchor } = resolve(&id)? else {
                return None;
            };
            // Definitive natural matches alone are insufficient: require
            // the exact cited fragment on an authored document.
            if !anchor
                .rsplit_once('#')
                .is_some_and(|(_, fragment)| fragment.eq_ignore_ascii_case(&id))
            {
                return None;
            }
            Some(json!({
                "anchor": anchor,
                "file": allowed_anchor(&anchor)?,
                "provenance": "source_comment_reference",
                "evidence": evidence,
            }))
        }));
    }
    let mut bytes_remaining = max_tokens.saturating_mul(4);
    candidates
        .into_iter()
        .filter(|candidate| {
            let size = candidate.to_string().len() + 1;
            if size > bytes_remaining {
                return false;
            }
            bytes_remaining -= size;
            true
        })
        .take(MAX_DOCUMENTATION_ITEMS)
        .collect()
}

fn check_publication_revision(
    expected: Option<&str>,
    observed: Option<&str>,
) -> Result<(), &'static str> {
    if expected.is_some() && expected != observed {
        return Err("graph publication changed during understand; retry the read");
    }
    Ok(())
}

pub fn cmd_understand(
    symbol: &str,
    path: &Path,
    budget: usize,
    json: bool,
    compact: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use aden_asm::traverse::{AssemblyOptions, assemble};
    use serde_json::json;

    if !path.is_dir() {
        return Err("understand requires a directory path".into());
    }
    let _stale_hint = super::StaleHintGuard::new(path, json);
    let machine_body = super::generate::run_with_optimistic_freshness(
        path,
        super::generate::FreshPolicy::Decision,
        json,
        || -> Result<_, Box<dyn std::error::Error>> {
            super::generate::require_graph_ready(path)?;

            // Share one storage observation across resolution, relationships and context.
            // Exhaustive anchor keys also preserve alternate definitions and recovery
            // candidates without loading unrelated document bodies.
            let revision = if std::env::var_os("ADEN_STORE").is_some()
                || aden_paths::resolve_read_store(path).1
            {
                None
            } else {
                crate::indexer::fresh::published_revision(path)
            };
            let augment_observed = |value| -> Result<
                (serde_json::Value, super::generate::ReadObservation),
                Box<dyn std::error::Error>,
            > {
                let obs = super::generate::observe_read_freshness(path);
                let env = super::analysis::augment_observed(value, &obs);
                check_publication_revision(
                    revision.as_deref(),
                    env["context_receipt"]["graph_revision"].as_str(),
                )?;
                Ok((env, obs))
            };
            let check_human_revision = || {
                if let Some(expected) = revision.as_deref() {
                    check_publication_revision(
                        Some(expected),
                        crate::indexer::fresh::published_revision(path).as_deref(),
                    )?;
                }
                Ok::<(), &'static str>(())
            };
            let (reader, resolution) = {
                let _trace = crate::read_trace::span(crate::read_trace::Stage::AnchorResolve);
                let reader = match revision.as_deref() {
                    Some(expected) => {
                        aden_graph::cache::GraphReadSession::open_for_revision_verified(
                            path,
                            expected,
                            |bytes| {
                                crate::indexer::fresh::snapshot_matches_revision(bytes, expected)
                            },
                        )
                    }
                    None => aden_graph::cache::GraphReadSession::open(path),
                };
                let resolution = reader.resolve_anchor_exhaustive(symbol)?;
                (reader, resolution)
            };
            let anchor = match resolution {
                aden_graph::cache::AnchorResolution::Exact(anchor)
                | aden_graph::cache::AnchorResolution::Unique { anchor } => anchor,
                aden_graph::cache::AnchorResolution::NotFound { suggestions } => {
                    drop(reader);
                    let actions = resolution_actions(
                        &aden_graph::cache::AnchorResolution::NotFound {
                            suggestions: suggestions.clone(),
                        },
                        symbol,
                        path,
                    );
                    let msg = format!(
                        "No symbol found matching '{}'. Try 'aden locate --symbol {} .' for ranked recovery candidates.",
                        symbol, symbol
                    );
                    if json {
                        let (env, obs) = augment_observed(json!({
                            "symbol": symbol,
                            "anchor": null,
                            "next_actions": actions,
                            "error": msg,
                            "resolution": {
                                "state": "not_indexed",
                                "complete": false,
                                "suggestions": suggestions,
                                "limitations": "nested/local/test symbols, generated code, macros, and dynamic definitions may not have graph anchors",
                                "recovery": [
                                    format!("run locate(symbol={symbol:?}) to inspect full-text fallback candidates"),
                                    format!("run grep(pattern={symbol:?}) because no graph result does not prove absence"),
                                ],
                            },
                        }))?;
                        return Ok((Some(serde_json::to_string(&env)?), Some(obs)));
                    } else {
                        check_human_revision()?;
                        println!("{}", msg);
                        super::next_actions::print(&actions);
                    }
                    return Ok((None, None));
                }
                aden_graph::cache::AnchorResolution::Ambiguous { candidates } => {
                    drop(reader);
                    let actions = resolution_actions(
                        &aden_graph::cache::AnchorResolution::Ambiguous {
                            candidates: candidates.clone(),
                        },
                        symbol,
                        path,
                    );
                    let recovery = format!(
                        "Ambiguous symbol '{}'; use an exact anchor or run 'aden locate --symbol {} .' to choose a candidate.",
                        symbol, symbol
                    );
                    if json {
                        let (env, obs) = augment_observed(json!({
                            "symbol": symbol,
                            "anchor": null,
                            "next_actions": actions,
                            "resolution": {
                                "state": "ambiguous",
                                "complete": false,
                                "candidates": candidates,
                                "recovery": recovery,
                            },
                        }))?;
                        return Ok((Some(serde_json::to_string(&env)?), Some(obs)));
                    } else {
                        check_human_revision()?;
                        println!("{recovery}");
                        for candidate in candidates {
                            println!("  - {candidate}");
                        }
                        super::next_actions::print(&actions);
                    }
                    return Ok((None, None));
                }
            };

            let (document, alternates, backlink_graph, impact, source_files, documentation, neigh) = {
                let _trace = crate::read_trace::span(crate::read_trace::Stage::GraphLoad);
                let document = reader.document(&anchor)?.ok_or_else(|| {
            format!("Anchor '{anchor}' has no stored definition; refresh the index before retrying")
        })?;
                let anchors = reader.anchors()?;
                let alternates =
                    alternate_anchors(symbol, &anchor, anchors.iter().map(String::as_str));
                let backlink_graph = reader.query_neighborhood(
                    &anchor,
                    1,
                    Direction::Incoming,
                    &[],
                    false,
                    usize::MAX,
                )?;
                let impact_types = crate::util::impact_edge_types();
                let impact_graph = reader.query_neighborhood(
                    &anchor,
                    2,
                    Direction::Outgoing,
                    &impact_types,
                    false,
                    usize::MAX,
                )?;
                let impact_idx = impact_graph
                    .get_index(&anchor)
                    .ok_or("resolved impact seed is unavailable")?;
                let reachable = impact_reachable(&impact_graph, impact_idx, &impact_types, 2);
                let documentation = understand_documentation(
                    path,
                    &document,
                    &backlink_graph,
                    &impact_graph,
                    &reachable,
                    (budget / 8).min(256),
                    |id| reader.resolve_anchor_exhaustive(id).ok(),
                );
                let mut source_files = std::collections::HashMap::new();
                for n in backlink_graph.graph.node_indices() {
                    let d = &backlink_graph.graph[n].doc;
                    if let Some(sf) = d.attributes.get("source_file") {
                        source_files.insert(d.anchor.clone(), sf.clone());
                    }
                }
                let mut impact_rows: Vec<(usize, bool, String, serde_json::Value)> = reachable
                    .into_iter()
                    .map(|(n, d)| {
                        let doc = &impact_graph.graph[n].doc;
                        if let Some(sf) = doc.attributes.get("source_file") {
                            source_files.insert(doc.anchor.clone(), sf.clone());
                        }
                        let mut nj = node_to_json(&impact_graph.graph[n], d);
                        let is_test = super::query::is_test_document(doc);
                        if is_test {
                            nj["is_test"] = serde_json::json!(true);
                        }
                        (d, is_test, doc.anchor.clone(), nj)
                    })
                    .collect();
                impact_rows.sort_by(|a, b| {
                    a.0.cmp(&b.0)
                        .then_with(|| a.1.cmp(&b.1))
                        .then_with(|| a.2.cmp(&b.2))
                });
                let impact: Vec<_> = impact_rows.into_iter().map(|(_, _, _, nj)| nj).collect();
                let neigh = reader.assembly_neighborhood(&anchor, 2, &[])?;
                // Storage must close before source reads, assembly and the independent
                // final freshness observation. Its close cost stays in graph_load.
                drop(reader);
                (
                    document,
                    alternates,
                    backlink_graph,
                    impact,
                    source_files,
                    documentation,
                    neigh,
                )
            };

            // Definition location from the node's attributes.
            let def = {
                let attrs = &document.attributes;
                json!({
                    "anchor": anchor,
                    "node_type": attrs.get("node-type").cloned()
                        .unwrap_or_else(|| format!("{:?}", document.node_type)),
                    "file": attrs.get("source_file").cloned().unwrap_or_default(),
                    "start_line": attrs.get("start_line").cloned().unwrap_or_default(),
                    "end_line": attrs.get("end_line").cloned().unwrap_or_default(),
                })
            };

            // Step 2: backlinks — incoming references (mirrors `query --backlinks`).
            let backlinks = collect_unique_backlinks(&backlink_graph, &anchor);

            // Reserve a bounded share of the content budget for the exact root source.
            // It is verified against the indexed hash before trusting the line range.
            let source = understand_source(path, &document, (budget / 2).min(2048));
            let source_tokens = source["text"]
                .as_str()
                .unwrap_or_default()
                .len()
                .div_ceil(4);
            let documentation_tokens = documentation
                .iter()
                .map(|item| item.to_string().len() + 1)
                .sum::<usize>()
                .div_ceil(4);
            let context_budget = budget.saturating_sub(source_tokens + documentation_tokens);

            // Step 4: assemble a context block from the anchor within budget, via the
            // same neighborhood-stream + assemble path `asm` uses.
            // Depth 2 matches ask's explain default: definition + direct callees,
            // not a three-hop walk that climbs the crate hub.
            let edge_types: Vec<aden_core::EdgeType> = Vec::new();
            let asm_opts = AssemblyOptions {
                start_anchor: anchor.clone(),
                max_depth: 2,
                token_budget: context_budget,
                edge_types,
                block_filter: Vec::new(),
                include_tags: Vec::new(),
                exclude_tags: Vec::new(),
                attributes: Vec::new(),
                llm_mode: true,
                // Root source is returned separately, with a verifiable range and state.
                hydrate_root: None,
                relevance: None,
                relevance_select: false,
                relevance_confidence: None,
            };
            let context = assemble(&neigh, &asm_opts)?;
            let actions: Vec<_> = if source["state"] == "clipped" {
                let name = anchor.split('#').next_back().unwrap_or(symbol);
                let name = name.rsplit([':', '.']).next().unwrap_or(name);
                let source_path =
                    crate::util::find_project_root(path).join(def["file"].as_str().unwrap_or(""));
                super::next_actions::search(
                    name,
                    &source_path,
                    "Search within the source file for a narrower excerpt",
                )
                .into_iter()
                .collect()
            } else {
                Vec::new()
            };

            if json {
                let (mut env, obs) = augment_observed(json!({
                    "symbol": symbol,
                    "anchor": anchor,
                    "alternates": alternates,
                    "definition": def,
                    "source": source,
                    "documentation": documentation,
                    "next_actions": actions,
                    "content_budget": { "tokens": budget, "source_tokens": source_tokens, "documentation_tokens": documentation_tokens, "context_tokens_available": context_budget },
                    "backlinks": backlinks,
                    "impact": impact,
                    "relationships": {
                        "backlinks": { "direction": "incoming", "label": "Used by / potentially affected", "max_depth": 1 },
                        "impact": { "direction": "outgoing", "label": "Depends on", "max_depth": 2 },
                    },
                    "context": context,
                    "analysis": super::analysis::scope(Some(&document)),
                }))?;
                if compact {
                    compact_understand_json_with_files(&mut env, &source_files);
                }
                let body = serde_json::to_string(&env)?;
                return Ok((Some(body), Some(obs)));
            }

            // Human report.
            check_human_revision()?;
            println!("{}\n", super::analysis::SUMMARY);
            println!("# Understanding '{}'", symbol);
            println!();
            println!("## Definition");
            let file = def["file"].as_str().unwrap_or("");
            let line = def["start_line"].as_str().unwrap_or("");
            let nt = def["node_type"].as_str().unwrap_or("");
            if file.is_empty() {
                println!("  {} [{}]", nt, anchor);
            } else {
                println!("  {} {} ({}:{})", anchor, nt, file, line);
            }
            println!();

            if !alternates.is_empty() {
                println!(
                    "## Other definitions ({}) — '{}' is defined in more than one place",
                    alternates.len(),
                    symbol
                );
                for a in &alternates {
                    println!("  {}", a);
                }
                println!(
                    "  (showing the first above; re-run with a fuller anchor to inspect another)"
                );
                println!();
            }

            println!(
                "## Source ({})",
                source["state"].as_str().unwrap_or("unavailable")
            );
            if let Some(text) = source["text"].as_str().filter(|text| !text.is_empty()) {
                let start = source["start_line"].as_u64().unwrap_or(1);
                println!(
                    "  {}:{}-{}",
                    source["file"].as_str().unwrap_or(""),
                    start,
                    source["end_line"]
                );
                for (offset, line) in text.lines().enumerate() {
                    println!(
                        "{:5}: {}",
                        start + offset as u64,
                        crate::util::sanitize_terminal(line)
                    );
                }
                if source["state"] == "clipped" {
                    println!(
                        "  (clipped; indexed span ends at line {})",
                        source["indexed_end_line"]
                    );
                }
            } else if source["state"] == "clipped" {
                println!("  (no source text fits the content budget)");
            } else {
                println!(
                    "  {}",
                    source["reason"].as_str().unwrap_or("source unavailable")
                );
            }
            println!();

            println!(
                "## Used by / potentially affected (incoming; {} reference(s))",
                backlinks.len()
            );
            if backlinks.is_empty() {
                println!("  (none — unused, an entry point, or invoked via dynamic dispatch)");
            } else {
                for line in super::query::format_grouped_relations_human_with_files(
                    &backlinks,
                    None,
                    false,
                    &source_files,
                ) {
                    println!("{line}");
                }
            }
            println!();

            println!("## Depends on (outgoing; {} node(s))", impact.len());
            if impact.is_empty() {
                println!("  (none)");
            } else {
                for line in super::query::format_grouped_relations_human_with_files(
                    &impact,
                    None,
                    true,
                    &source_files,
                ) {
                    println!("{line}");
                }
            }
            println!();

            if !documentation.is_empty() {
                println!("## Authored documentation");
                for item in &documentation {
                    let target = crate::util::sanitize_terminal(
                        item["anchor"]
                            .as_str()
                            .or_else(|| item["file"].as_str())
                            .unwrap_or(""),
                    );
                    if item["evidence"].is_object() {
                        let source = crate::util::sanitize_terminal(
                            item["evidence"]["anchor"].as_str().unwrap_or(""),
                        );
                        println!("  {target} (lead from source commentary in {source})");
                    } else {
                        println!("  {target} (explicit documentation backlink)");
                    }
                }
                println!();
            }

            println!(
                "## Graph context, including indexed source commentary ({} tokens available)",
                context_budget
            );
            println!();
            println!("{}", context);
            super::next_actions::print(&actions);
            Ok((None, None))
        },
    )?;
    if let Some(body) = machine_body {
        crate::read_worker::emit_machine_body(body);
    }
    Ok(())
}

/// Apply the opt-in `compact-v2` profile to a healthy resolved response.
///
/// Unresolved, ambiguous, stale, and incomplete results retain full diagnostics.
/// The compact receipt still proves currentness and identifies the graph revision.
#[cfg(test)]
#[allow(dead_code)]
fn compact_understand_json(value: &mut serde_json::Value) {
    compact_understand_json_with_files(value, &std::collections::HashMap::new());
}

fn compact_relation_groups(
    items: &[serde_json::Value],
    include_depth: bool,
    files: &std::collections::HashMap<String, String>,
) -> (serde_json::Value, Option<serde_json::Value>) {
    use serde_json::{Map, Value, json};
    use std::collections::BTreeMap;

    let mut prod: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut tests: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut test_total = 0usize;

    for item in items {
        let Some(anchor) = item.get("anchor").and_then(Value::as_str) else {
            continue;
        };
        let file = item
            .get("file")
            .and_then(Value::as_str)
            .or_else(|| files.get(anchor).map(String::as_str));
        let is_test = item.get("is_test").and_then(Value::as_bool) == Some(true)
            || super::query::is_test_node(anchor, file);
        let fkey = super::query::compact_file_key(anchor, file);
        let mut sym = super::query::compact_display_symbol(anchor);
        if include_depth
            && let Some(d) = item.get("depth").and_then(Value::as_u64)
            && d > 1
        {
            sym.push_str(&format!(" [d{d}]"));
        } else if let Some(via) = item.get("via_edge_types").and_then(Value::as_array) {
            let labels: Vec<&str> = via.iter().filter_map(Value::as_str).collect();
            if !labels.is_empty() && !labels.contains(&"Calls") {
                sym.push_str(&format!(" ({})", labels.join("+")));
            }
        }
        let bucket = if is_test {
            test_total += 1;
            &mut tests
        } else {
            &mut prod
        };
        let entries = bucket.entry(fkey).or_default();
        if !entries.contains(&sym) {
            entries.push(sym);
        }
    }

    let prod_obj = Value::Object(
        prod.into_iter()
            .map(|(k, v)| (k, Value::Array(v.into_iter().map(Value::String).collect())))
            .collect(),
    );

    let test_summary = if test_total > 0 {
        const CAP: usize = 12;
        let mut kept = 0usize;
        let mut by_file = Map::new();
        for (f, syms) in tests {
            if kept >= CAP {
                break;
            }
            let take_n = syms.len().min(CAP - kept);
            kept += take_n;
            by_file.insert(
                f,
                Value::Array(syms.into_iter().take(take_n).map(Value::String).collect()),
            );
        }
        let mut summary = json!({
            "count": test_total,
            "by_file": Value::Object(by_file),
        });
        if test_total > kept {
            summary["omitted"] = json!(test_total - kept);
        }
        Some(summary)
    } else {
        None
    };

    (prod_obj, test_summary)
}

fn compact_understand_json_with_files(
    value: &mut serde_json::Value,
    files: &std::collections::HashMap<String, String>,
) {
    use serde_json::{Map, Value, json};

    let Some(report) = value.as_object_mut() else {
        return;
    };
    let healthy = report.get("freshness").and_then(Value::as_str) == Some("current")
        && report.get("index_stale").and_then(Value::as_bool) == Some(false);
    if !healthy {
        return;
    }

    for key in ["alternates", "next_actions", "documentation"] {
        if report
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        {
            report.remove(key);
        }
    }
    report.remove("symbol");
    report.remove("content_budget");
    report.insert("output_profile".into(), json!("compact-v2"));

    let has_source_location = report
        .get("source")
        .and_then(Value::as_object)
        .is_some_and(|source| source.contains_key("file"));
    if let Some(definition) = report.get_mut("definition").and_then(Value::as_object_mut) {
        definition.remove("anchor");
        if has_source_location {
            for key in ["file", "start_line", "end_line"] {
                definition.remove(key);
            }
        }
    }
    if let Some(source) = report.get_mut("source").and_then(Value::as_object_mut) {
        source.remove("indexed_start_line");
        source.remove("last_line_complete");
        if source.get("state").and_then(Value::as_str) == Some("complete") {
            source.remove("indexed_end_line");
        }
    }
    if let Some(backlinks) = report.get("backlinks").and_then(Value::as_array).cloned() {
        let (prod, tests) = compact_relation_groups(&backlinks, false, files);
        report.insert("backlinks".into(), prod);
        if let Some(test_summary) = tests {
            report.insert("test_backlinks".into(), test_summary);
        }
    }
    if let Some(impact) = report.get("impact").and_then(Value::as_array).cloned() {
        let (prod, tests) = compact_relation_groups(&impact, true, files);
        report.insert("impact".into(), prod);
        if let Some(test_summary) = tests {
            report.insert("test_impact".into(), test_summary);
        }
    }

    let original_receipt = report
        .get("context_receipt")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut receipt = Map::new();
    receipt.insert(
        "schema_version".into(),
        original_receipt
            .get("schema_version")
            .cloned()
            .unwrap_or_else(|| json!(1)),
    );
    receipt.insert("freshness".into(), json!("current"));
    if let Some(revision) = original_receipt.get("graph_revision") {
        receipt.insert("graph_revision".into(), revision.clone());
    }
    report.remove("freshness");
    report.remove("index_stale");
    report.remove("stale_hint");
    report.insert("context_receipt".into(), Value::Object(receipt));
}

/// Read only a verified, policy-allowed source span. Graph freshness and source
/// verification are separate: a stale snapshot must never attach current file
/// contents to obsolete line numbers.
fn understand_source(path: &Path, doc: &aden_core::Document, budget: usize) -> serde_json::Value {
    use serde_json::json;
    use std::io::Read;
    use std::path::Component;

    let attrs = &doc.attributes;
    let unavailable =
        |reason: &str| json!({ "state": "unavailable", "reason": reason, "hash_verified": false });
    let (Some(file), Some(start), Some(end)) = (
        attrs.get("source_file"),
        attrs
            .get("start_line")
            .and_then(|s| s.parse::<usize>().ok()),
        attrs.get("end_line").and_then(|s| s.parse::<usize>().ok()),
    ) else {
        return unavailable("no indexed source span");
    };
    if file.is_empty() || start == 0 || end < start {
        return unavailable("invalid indexed source span");
    }
    let Some(expected_hash) = attrs.get("source_hash") else {
        return unavailable("no indexed source hash; source range cannot be verified");
    };
    let Ok(root) = std::fs::canonicalize(crate::util::find_project_root(path)) else {
        return unavailable("project root is unavailable");
    };
    let indexed = Path::new(file);
    if indexed
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
        return unavailable("source path escapes the project");
    }
    let candidate = root.join(indexed);
    let Ok(real_path) = std::fs::canonicalize(&candidate) else {
        return unavailable("source file is unavailable");
    };
    let Ok(relative) = real_path.strip_prefix(&root) else {
        return unavailable("source path escapes the project");
    };
    let filter = aden_core::filter::AdenFilter::from_directory(&root);
    let ignored = |p: &Path| {
        p.ancestors()
            .any(|part| !part.as_os_str().is_empty() && filter.should_skip(part))
    };
    // Check the indexed path as well as the real path: symlinks must not bypass
    // either an ignored directory or the project boundary.
    if ignored(relative) || candidate.strip_prefix(&root).is_ok_and(ignored) {
        return unavailable("source file is excluded by project policy");
    }
    let Ok(source_file) = std::fs::File::open(real_path) else {
        return unavailable("source file is unreadable");
    };
    const MAX_SOURCE_BYTES: u64 = 16 * 1024 * 1024;
    let mut content = String::new();
    if source_file
        .take(MAX_SOURCE_BYTES + 1)
        .read_to_string(&mut content)
        .is_err()
    {
        return unavailable("source file is not readable UTF-8");
    }
    if content.len() as u64 > MAX_SOURCE_BYTES {
        return unavailable("source file exceeds the verification size limit");
    }
    if aden_core::hash_source(&content) != *expected_hash {
        return unavailable("source changed since indexing; source range cannot be verified");
    }
    let mut lines = content.split_inclusive('\n').skip(start - 1);
    let mut text = String::new();
    let max_bytes = budget.saturating_mul(4);
    let span_start_byte = content
        .split_inclusive('\n')
        .take(start - 1)
        .map(str::len)
        .sum::<usize>();
    let mut actual_end = None;
    let mut clipped = false;
    let mut last_line_complete = true;
    for line_number in start..=end {
        let Some(line) = lines.next() else {
            return unavailable("indexed source span exceeds the verified file");
        };
        if clipped {
            continue; // Still verify that the indexed end is inside the file.
        }
        let remaining = max_bytes.saturating_sub(text.len());
        if line.len() <= remaining {
            text.push_str(line);
            actual_end = Some(line_number);
        } else {
            let mut cut = remaining;
            while !line.is_char_boundary(cut) {
                cut -= 1;
            }
            if cut > 0 {
                text.push_str(&line[..cut]);
                actual_end = Some(line_number);
                last_line_complete = false;
            }
            clipped = true;
        }
    }
    let continuation = if clipped {
        Some(json!({
            "file": file,
            "path": aden_paths::strip_verbatim(&root).to_string_lossy(),
            "start_byte": span_start_byte + text.len(),
            "end_line": end,
            "expected_hash": aden_core::stable_hash(content.as_bytes()),
            "max_bytes": max_bytes.clamp(4, 8192),
        }))
    } else {
        None
    };
    json!({
        "state": if clipped { "clipped" } else { "complete" },
        "file": file,
        "start_line": actual_end.map(|_| start),
        "end_line": actual_end,
        "indexed_start_line": start,
        "indexed_end_line": end,
        "last_line_complete": last_line_complete,
        "hash_verified": true,
        "text": text,
        "continuation": continuation,
    })
}

fn print_locate_results(hits: &[serde_json::Value], format: &str, context: Option<usize>) {
    if format == "json" {
        crate::read_worker::emit_machine_body(
            serde_json::to_string_pretty(&hits).unwrap_or_default(),
        );
        return;
    }
    let ctx = context.unwrap_or(0);
    for h in hits {
        let file = h["file"].as_str().unwrap_or("");
        let start = h["start_line"].as_str().unwrap_or("");
        let end = h["end_line"].as_str().unwrap_or("");
        let anchor = h["anchor"].as_str().unwrap_or("");
        let nt = h["node_type"].as_str().unwrap_or("");

        // Extract symbol name from anchor for brevity
        let symbol = anchor.split('#').next_back().unwrap_or(anchor);

        if file.is_empty() || start.is_empty() {
            println!("{} {} [{}]", symbol, nt, anchor);
        } else {
            println!("{} {} {}:{}", symbol, nt, file, start);
        }

        // Show context if requested
        if ctx > 0
            && !file.is_empty()
            && let Ok(lines) = std::fs::read_to_string(file)
        {
            let start_num: usize = start.parse().unwrap_or(1);
            let end_num: usize = end.parse().unwrap_or(start_num);
            let before = start_num.saturating_sub(ctx);
            let after = end_num + ctx;
            let all_lines: Vec<&str> = lines.lines().collect();
            if before < all_lines.len() && before < after {
                println!(
                    "  Context (lines {}-{}):",
                    before + 1,
                    after.min(all_lines.len())
                );
                for (i, line) in all_lines.iter().enumerate().take(after).skip(before) {
                    let line_num = i + 1;
                    let marker = if line_num >= start_num && line_num <= end_num {
                        ">"
                    } else {
                        " "
                    };
                    println!("{}{:4}: {}", marker, line_num, line);
                }
            }
        }
    }
    // Self-document the discovery→assembly loop: the symbol shown is exactly the
    // anchor `asm`/`understand` take, so the agent can pivot from a locate hit
    // straight to full context without a second lookup.
    if let Some(first) = hits.first() {
        let anchor = first["anchor"].as_str().unwrap_or("");
        let symbol = anchor.split('#').next_back().unwrap_or(anchor);
        if !symbol.is_empty() {
            println!(
                "  ↳ expand into full context: `asm --from {symbol}` (or `understand {symbol}`)"
            );
        }
    }
}

pub fn cmd_locate(
    path: &Path,
    symbol: Option<&str>,
    caller_of: Option<&str>,
    format: &str,
    limit: usize,
    context: Option<usize>,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use serde_json::json;

    if !path.is_dir() {
        // The positional argument is the project DIR (default "."); the symbol
        // goes in `--symbol`. A user who typed `aden locate myFn` lands here with
        // a non-directory positional and no flag — point them at the right form
        // instead of the bare "requires a directory path".
        if symbol.is_none() && caller_of.is_none() {
            return Err(format!(
                "'{}' is not a directory. To find a symbol use:\n  \
                 aden locate --symbol {} [DIR]\n  \
                 aden locate --caller-of {} [DIR]",
                path.display(),
                path.display(),
                path.display(),
            )
            .into());
        }
        return Err(format!("locate: '{}' is not a directory", path.display()).into());
    }
    let target = symbol
        .or(caller_of)
        .ok_or("locate requires one of --symbol or --caller-of")?;
    let want_json = json || format == "json";
    let _stale_hint = super::StaleHintGuard::new(path, want_json);

    let machine_body = super::generate::run_with_optimistic_freshness(
        path,
        super::generate::FreshPolicy::Explore,
        want_json,
        || -> Result<
            (Option<String>, Option<super::generate::ReadObservation>),
            Box<dyn std::error::Error>,
        > {
            super::generate::require_graph_ready(path)?;
            let expected_revision = if std::env::var_os("ADEN_STORE").is_some()
                || aden_paths::resolve_read_store(path).1
            {
                None
            } else {
                crate::indexer::fresh::published_revision(path)
            };

            // If --symbol is given, find the definition.
            if let Some(sym) = symbol {
                // Preserve every ranked match and the complete count. Prefer the faster
                // snapshot path; a store fallback fetches only the requested documents.
                let (reader, analysis) = {
                    let _trace = crate::read_trace::span(crate::read_trace::Stage::AnchorResolve);
                    let reader = aden_graph::cache::GraphReadSession::open_selective_or_snapshot(
                        path,
                        expected_revision.as_deref(),
                    );
                    let analysis = reader.analyze_anchor(sym)?;
                    (reader, analysis)
                };
                let aden_graph::cache::AnchorResolutionAnalysis {
                    resolution,
                    ranked_matches: matched,
                } = analysis;

                let hits = {
                    let _trace = crate::read_trace::span(crate::read_trace::Stage::GraphLoad);
                    let mut hits = Vec::new();
                    for a in matched.iter().take(limit) {
                        let doc = reader.document(a)?.ok_or_else(|| {
                            format!("Indexed anchor '{a}' has no stored document; refresh the index before retrying")
                        })?;
                        let attrs = &doc.attributes;
                        hits.push(json!({
                            "anchor": a,
                            "node_type": attrs.get("node-type").cloned()
                                .unwrap_or_else(|| format!("{:?}", doc.node_type)),
                            "file": attrs.get("source_file").cloned().unwrap_or_default(),
                            "start_line": attrs.get("start_line").cloned().unwrap_or_default(),
                            "end_line": attrs.get("end_line").cloned().unwrap_or_default(),
                        }));
                        super::analysis::add_origin(hits.last_mut().unwrap(), &doc);
                    }
                    drop(reader);
                    hits
                };

                if matched.is_empty() {
                    // Fall back to the full-text search index.
                    let index = load_or_build_index(path)?;
                    let search_results = query_index(&index, sym);
                    if want_json {
                        // Machine-readable: emit the (possibly empty) full-text hits as a
                        // JSON array, never the human "Found … / No symbol found" prose.
                        let arr: Vec<serde_json::Value> = search_results
                            .iter()
                            .take(limit)
                            .map(|r| json!({ "anchor": r.anchor, "score": r.score, "snippet": r.snippet }))
                            .collect();
                        let obs = super::generate::observe_read_freshness(path);
                        let env = super::analysis::augment_observed(
                            with_anchor_resolution(
                                locate_envelope(
                                    "symbol",
                                    "full_text_fallback",
                                    search_results.len(),
                                    arr,
                                    sym,
                                    path,
                                ),
                                &resolution,
                                sym,
                                path,
                            ),
                            &obs,
                        );
                        return Ok((Some(serde_json::to_string_pretty(&env)?), Some(obs)));
                    }
                    if !search_results.is_empty() {
                        println!(
                            "Found {} match(es) in full-text index for '{}':",
                            search_results.len(),
                            sym
                        );
                        println!("| Anchor | Score | Snippet |");
                        println!("|=== |");
                        for r in search_results.iter().take(limit) {
                            let snippet = if r.snippet.len() > 60 {
                                format!("{}...", &r.snippet[..60])
                            } else {
                                r.snippet.clone()
                            };
                            println!("| {} | {} | {} |", r.anchor, fmt_score(r.score), snippet);
                        }
                        super::next_actions::print(&resolution_actions(&resolution, sym, path));
                        return Ok((None, None));
                    }
                    println!("No symbol found matching '{}'", sym);
                    if let aden_graph::cache::AnchorResolution::NotFound { suggestions } = &resolution
                        && !suggestions.is_empty()
                    {
                        println!("Did you mean one of these canonical anchors?");
                        for suggestion in suggestions {
                            println!("  - {suggestion}");
                        }
                        println!("Suggestions are recovery hints only and were not selected.");
                    }
                    println!(
                        "Hint: Try 'aden search \"{}\"' to find related anchors",
                        sym
                    );
                    super::next_actions::print(&resolution_actions(&resolution, sym, path));
                    return Ok((None, None));
                }

                if want_json {
                    let match_kind = match &resolution {
                        aden_graph::cache::AnchorResolution::Ambiguous { .. } => {
                            "ambiguous_definitions"
                        }
                        aden_graph::cache::AnchorResolution::NotFound { .. } => {
                            "symbol_suggestions"
                        }
                        _ => "definition",
                    };
                    let obs = super::generate::observe_read_freshness(path);
                    let env = super::analysis::augment_observed(
                        with_anchor_resolution(
                            locate_envelope("symbol", match_kind, matched.len(), hits, sym, path),
                            &resolution,
                            sym,
                            path,
                        ),
                        &obs,
                    );
                    return Ok((Some(serde_json::to_string_pretty(&env)?), Some(obs)));
                }
                if matches!(
                    resolution,
                    aden_graph::cache::AnchorResolution::NotFound { .. }
                ) {
                    println!(
                        "Found {} suggestion(s) for '{}'; no definitive symbol was selected:",
                        matched.len(),
                        sym
                    );
                } else {
                    println!("Found {} match(es) for '{}':", matched.len(), sym);
                }
                print_locate_results(&hits, format, context);
                super::next_actions::print(&resolution_actions(&resolution, sym, path));
                return Ok((None, None));
            }

            // Caller mode follows incoming Calls edges and includes each caller's
            // stored source location, as in query --backlinks.
            let (reader, target_anchors) = {
                let _trace = crate::read_trace::span(crate::read_trace::Stage::AnchorResolve);
                let reader = aden_graph::cache::GraphReadSession::open_selective_or_snapshot(
                    path,
                    expected_revision.as_deref(),
                );
                let targets = match reader.analyze_anchor(target)?.resolution {
                    aden_graph::cache::AnchorResolution::Exact(anchor)
                    | aden_graph::cache::AnchorResolution::Unique { anchor } => vec![anchor],
                    aden_graph::cache::AnchorResolution::Ambiguous { candidates } => candidates,
                    aden_graph::cache::AnchorResolution::NotFound { .. } => Vec::new(),
                };
                (reader, targets.into_iter().collect::<HashSet<_>>())
            };

            if target_anchors.is_empty() {
                drop(reader);
                if want_json {
                    let obs = super::generate::observe_read_freshness(path);
                    let env = super::analysis::augment_observed(
                        locate_envelope("callers", "target_not_found", 0, Vec::new(), target, path),
                        &obs,
                    );
                    return Ok((Some(serde_json::to_string_pretty(&env)?), Some(obs)));
                }
                println!("No symbol found matching '{}'", target);
                println!(
                    "Hint: Try 'aden locate . --symbol {}' to confirm it is indexed.",
                    target
                );
                super::next_actions::print(
                    &super::next_actions::search(
                        target,
                        path,
                        "Search source text for this target",
                    )
                    .into_iter()
                    .collect::<Vec<_>>(),
                );
                return Ok((None, None));
            }

            // Read each target's keyed incoming edges. Sort production callers ahead
            // of test callers before applying `limit`.
            let (callers, hits) = {
                let _trace = crate::read_trace::span(crate::read_trace::Stage::GraphLoad);
                let known_anchors: HashSet<_> =
                    reader.anchors()?.iter().map(String::as_str).collect();
                let mut callers = std::collections::BTreeSet::new();
                for target_anchor in &target_anchors {
                    for (anchor, edge_type) in reader.incoming_edges(target_anchor)? {
                        if edge_type != aden_core::EdgeType::Calls
                            || target_anchors.contains(&anchor)
                            || !known_anchors.contains(anchor.as_str())
                        {
                            continue;
                        }
                        callers.insert(anchor);
                    }
                }
                let mut ordered_callers: Vec<String> = callers.iter().cloned().collect();
                ordered_callers.sort_by(|a, b| {
                    super::query::is_test_anchor(a)
                        .cmp(&super::query::is_test_anchor(b))
                        .then_with(|| a.cmp(b))
                });
                let mut rows: Vec<(bool, String, serde_json::Value)> = Vec::new();
                for anchor in ordered_callers.iter().take(limit) {
                    let doc = reader.document(anchor)?.ok_or_else(|| {
                        format!("Indexed caller '{anchor}' has no stored document; refresh the index before retrying")
                    })?;
                    let file = doc.attributes.get("source_file").map(String::as_str);
                    let is_test = super::query::is_test_node(anchor, file);
                    let mut entry = json!({
                        "anchor": anchor,
                        "file": file.unwrap_or_default(),
                        "start_line": doc.attributes.get("start_line").cloned().unwrap_or_default(),
                    });
                    if is_test {
                        entry["is_test"] = json!(true);
                    }
                    rows.push((is_test, anchor.clone(), entry));
                }
                rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                let hits: Vec<_> = rows.into_iter().map(|(_, _, entry)| entry).collect();
                drop(known_anchors);
                drop(reader);
                (callers, hits)
            };

            if callers.is_empty() {
                if want_json {
                    let obs = super::generate::observe_read_freshness(path);
                    let env = super::analysis::augment_observed(
                        locate_envelope("callers", "call_edges", 0, Vec::new(), target, path),
                        &obs,
                    );
                    return Ok((Some(serde_json::to_string_pretty(&env)?), Some(obs)));
                }
                println!(
                    "No callers found for '{}' (unused, an entry point, or invoked via dynamic dispatch).",
                    target
                );
                super::next_actions::print(
                    &super::next_actions::search(
                        target,
                        path,
                        "Search source text for references outside the graph",
                    )
                    .into_iter()
                    .collect::<Vec<_>>(),
                );
                return Ok((None, None));
            }

            if want_json {
                let obs = super::generate::observe_read_freshness(path);
                let env = super::analysis::augment_observed(
                    locate_envelope("callers", "call_edges", callers.len(), hits, target, path),
                    &obs,
                );
                return Ok((Some(serde_json::to_string_pretty(&env)?), Some(obs)));
            }
            println!("Found {} caller(s) of '{}':", callers.len(), target);
            for h in &hits {
                let file = h["file"].as_str().unwrap_or("");
                let line = h["start_line"].as_str().unwrap_or("");
                let loc = if file.is_empty() {
                    String::new()
                } else {
                    format!("  ({}:{})", file, line)
                };
                println!("  {}{}", h["anchor"].as_str().unwrap_or(""), loc);
            }
            let env = locate_envelope("callers", "call_edges", callers.len(), hits, target, path);
            super::next_actions::print(env["next_actions"].as_array().unwrap());
            Ok((None, None))
        },
    )?;
    if let Some(body) = machine_body {
        crate::read_worker::emit_machine_body(body);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn changed_or_withdrawn_publication_cannot_label_a_bound_read() {
        assert!(check_publication_revision(Some("v1"), Some("v1")).is_ok());
        assert!(check_publication_revision(Some("v1"), Some("v2")).is_err());
        assert!(check_publication_revision(Some("v1"), None).is_err());
    }

    fn source_fixture(
        content: &str,
        start: usize,
        end: usize,
    ) -> (tempfile::TempDir, aden_core::Document) {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("source.rs"), content).unwrap();
        let mut doc = backlink_fixture_node("source").doc;
        for (key, value) in [
            ("source_file", "source.rs".to_string()),
            ("start_line", start.to_string()),
            ("end_line", end.to_string()),
            ("source_hash", aden_core::hash_source(content)),
        ] {
            doc.attributes.insert(key.to_string(), value);
        }
        (root, doc)
    }

    #[test]
    fn understand_source_is_exact_and_reports_actual_lines() {
        let (root, doc) = source_fixture(
            "// before\r\nfn target() {\r\n    work();\r\n}\r\n// after\r\n",
            2,
            4,
        );
        let source = understand_source(root.path(), &doc, 100);
        assert_eq!(source["state"], "complete");
        assert_eq!(source["text"], "fn target() {\r\n    work();\r\n}\r\n");
        assert_eq!(source["start_line"], 2);
        assert_eq!(source["end_line"], 4);
        assert_eq!(source["hash_verified"], true);
    }

    #[test]
    fn understand_source_clips_unicode_on_character_boundaries_and_reports_range() {
        let (root, doc) = source_fixture("first\n日本語🙂\nlast\n", 1, 3);
        let source = understand_source(root.path(), &doc, 3);
        assert_eq!(source["state"], "clipped");
        assert_eq!(source["text"], "first\n日本");
        assert_eq!(source["end_line"], 2);
        assert_eq!(source["indexed_end_line"], 3);
        assert_eq!(source["last_line_complete"], false);
        assert!(source["text"].as_str().unwrap().len() <= 12);
        let zero = understand_source(root.path(), &doc, 0);
        assert_eq!(zero["state"], "clipped");
        assert_eq!(zero["text"], "");
        assert!(zero["start_line"].is_null());
        assert!(zero["end_line"].is_null());
    }

    #[test]
    fn understand_source_refuses_stale_missing_hash_and_invalid_ranges() {
        let (root, mut doc) = source_fixture("fn old() {}\n", 1, 1);
        std::fs::write(root.path().join("source.rs"), "// shifted\nfn old() {}\n").unwrap();
        let stale = understand_source(root.path(), &doc, 100);
        assert_eq!(stale["state"], "unavailable");
        assert!(
            stale["reason"]
                .as_str()
                .unwrap()
                .contains("changed since indexing")
        );
        assert!(stale["text"].is_null());
        doc.attributes.remove("source_hash");
        assert_eq!(
            understand_source(root.path(), &doc, 100)["hash_verified"],
            false
        );
        let (root, doc) = source_fixture("fn old() {}\n", 1, 9);
        assert_eq!(
            understand_source(root.path(), &doc, 100)["state"],
            "unavailable"
        );
    }

    #[test]
    fn understand_source_obeys_ignore_policy_and_project_boundary() {
        let (root, mut doc) = source_fixture("fn secret() {}\n", 1, 1);
        std::fs::write(root.path().join(".adenignore"), "source.rs\n").unwrap();
        let ignored = understand_source(root.path(), &doc, 100);
        assert_eq!(ignored["state"], "unavailable");
        assert!(ignored["reason"].as_str().unwrap().contains("policy"));
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("external.rs"), "fn secret() {}\n").unwrap();
        doc.attributes.insert(
            "source_file".to_string(),
            outside
                .path()
                .join("external.rs")
                .to_string_lossy()
                .into_owned(),
        );
        let escaped = understand_source(root.path(), &doc, 100);
        assert_eq!(escaped["state"], "unavailable");
        assert!(escaped["reason"].as_str().unwrap().contains("escapes"));
    }

    #[cfg(unix)]
    #[test]
    fn understand_source_refuses_symlinks_outside_project() {
        let (root, doc) = source_fixture("fn target() {}\n", 1, 1);
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("source.rs"), "fn target() {}\n").unwrap();
        std::fs::remove_file(root.path().join("source.rs")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("source.rs"),
            root.path().join("source.rs"),
        )
        .unwrap();
        assert_eq!(
            understand_source(root.path(), &doc, 100)["state"],
            "unavailable"
        );
    }

    // ---- understand: backlink listing dedups parallel-edge referencers.

    fn backlink_fixture_node(anchor: &str) -> aden_graph::DocumentNode {
        aden_graph::DocumentNode {
            doc: aden_core::Document {
                anchor: anchor.to_string(),
                node_type: aden_core::NodeType::Function,
                attributes: std::collections::HashMap::new(),
                blocks: Vec::new(),
                source_span: None,
                metadata: None,
                confidence: 0.9,
            },
            parsed: None,
            source_path: PathBuf::from(format!("{anchor}.adoc")),
        }
    }

    #[test]
    fn understand_documentation_requires_an_exact_reference_or_explicit_backlink() {
        let workspace = tempfile::tempdir().unwrap();
        let path = workspace.path();
        for file in ["source.rs", "decision.adoc", "related.adoc"] {
            std::fs::write(path.join(file), "").unwrap();
        }
        let mut graph = UnderstandGraph::new();
        let mut root = backlink_fixture_node("aden://module/example/source.rs#publish");
        root.doc
            .attributes
            .insert("source_file".into(), "source.rs".into());
        root.doc.blocks.push(aden_core::Block::Paragraph(
            "Publish the store snapshot.".into(),
        ));
        let root_index = graph.add_node(root.clone()).unwrap();
        let mut callee = root.clone();
        callee.doc.anchor = "aden://module/example/source.rs#prepare".into();
        callee.doc.blocks[0] = aden_core::Block::Paragraph("See ADR-011 and ADR-404.".into());
        let callee_index = graph.add_node(callee).unwrap();
        let decision = "aden://doc/example/decision.adoc#adr-011";
        let related = "aden://doc/example/related.adoc#snapshot";
        let anchors = vec![decision.into(), related.into()];
        let leads =
            |graph: &UnderstandGraph, reachable: &[(aden_graph::NodeIndex, usize)], budget| {
                understand_documentation(path, &root.doc, graph, graph, reachable, budget, |id| {
                    Some(aden_graph::cache::resolve_anchor_from_list(id, &anchors))
                })
            };
        // "Snapshot" alone does not give the related document evidence.
        assert!(leads(&graph, &[], 256).is_empty());
        let inferred = leads(&graph, &[(callee_index, 1)], 256);
        assert_eq!(inferred.len(), 1);
        assert_eq!(inferred[0]["anchor"], decision);
        assert_eq!(inferred[0]["provenance"], "source_comment_reference");
        assert_eq!(inferred[0]["evidence"]["dependency_depth"], 1);
        assert!(leads(&graph, &[(callee_index, 1)], 1).is_empty());

        let config = path.join("aden.toml");
        std::fs::write(&config, "[profile]\nmode = 'Public'\n").unwrap();
        assert!(leads(&graph, &[(callee_index, 1)], 256).is_empty());
        std::fs::remove_file(config).unwrap();

        let related_index = graph.add_node(backlink_fixture_node(related)).unwrap();
        // An ADR's inferred mention can be incidental to the implementation.
        graph.graph.add_edge(
            related_index,
            root_index,
            aden_graph::AdenEdge {
                edge_type: aden_core::EdgeType::Justifies,
            },
        );
        assert_eq!(
            leads(&graph, &[(callee_index, 1)], 256)[0]["anchor"],
            decision
        );
        graph.graph.add_edge(
            related_index,
            root_index,
            aden_graph::AdenEdge {
                edge_type: aden_core::EdgeType::Documents,
            },
        );
        let linked = leads(&graph, &[(callee_index, 1)], 256);
        assert_eq!(linked.len(), 1);
        assert_eq!(linked[0]["anchor"], related);
        assert_eq!(linked[0]["provenance"], "explicit_documentation_backlink");

        std::fs::write(path.join(".adenignore"), "related.adoc\ndecision.adoc\n").unwrap();
        assert!(leads(&graph, &[(callee_index, 1)], 256).is_empty());
    }

    #[test]
    fn understand_documentation_keeps_literal_markdown_citations_as_file_leads() {
        let workspace = tempfile::tempdir().unwrap();
        let path = workspace.path();
        std::fs::create_dir(path.join("docs")).unwrap();
        for file in ["docs/transactions.md", "docs/ignored.md", "outside.md"] {
            std::fs::write(path.join(file), "# An authored document\n").unwrap();
        }
        std::fs::write(path.join(".adenignore"), "docs/ignored.md\n").unwrap();
        let graph = UnderstandGraph::new();
        let mut root = backlink_fixture_node("aden://module/example/source.rs#publish");
        root.doc
            .attributes
            .insert("source_file".into(), "source.rs".into());
        root.doc.blocks.push(aden_core::Block::Paragraph(
            "See [rollback](docs/transactions.md#rollback), /docs/transactions.md, \
             https://example.com/docs/transactions.md, ../docs/transactions.md, \
             docs/../outside.md, docs/ignored.md, or docs/missing.md."
                .into(),
        ));
        let leads = understand_documentation(path, &root.doc, &graph, &graph, &[], 256, |_| {
            panic!("file-only leads should not need graph anchor resolution")
        });
        assert_eq!(leads.len(), 1);
        assert_eq!(leads[0]["file"], "docs/transactions.md");
        assert_eq!(leads[0]["provenance"], "source_comment_file_reference");
        assert_eq!(
            leads[0]["evidence"]["reference"],
            "docs/transactions.md#rollback"
        );
        assert!(leads[0].get("anchor").is_none());
    }

    /// Regression: `understand` printed the same backlink once per parallel
    /// edge (observed: `mod-aden-mcp` listed twice). A referencer connected by
    /// several edge types (Contains + Calls + Uses) must appear exactly once,
    /// and distinct referencers must all survive the dedup.
    #[test]
    fn understand_backlinks_dedup_parallel_edges() {
        let mut g = aden_graph::AdenGraph::<aden_graph::DocumentNode, aden_graph::AdenEdge>::new();
        let target = g
            .add_node(backlink_fixture_node("target"))
            .expect("unique fixture anchor");
        let module = g
            .add_node(backlink_fixture_node("mod-caller"))
            .expect("unique fixture anchor");
        let other = g
            .add_node(backlink_fixture_node("other-caller"))
            .expect("unique fixture anchor");
        // Use raw petgraph add_edge: AdenGraph::add_edge skips duplicates, but
        // real builds create parallel edges of different types directly.
        for et in [
            aden_core::EdgeType::Contains,
            aden_core::EdgeType::Calls,
            aden_core::EdgeType::Uses,
        ] {
            g.graph
                .add_edge(module, target, aden_graph::AdenEdge { edge_type: et });
        }
        g.graph.add_edge(
            other,
            target,
            aden_graph::AdenEdge {
                edge_type: aden_core::EdgeType::Calls,
            },
        );

        let backlinks = collect_unique_backlinks(&g, "target");
        let anchors: Vec<&str> = backlinks
            .iter()
            .map(|b| b["anchor"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(
            anchors.len(),
            2,
            "each referencer must appear exactly once, got {anchors:?}"
        );
        assert!(anchors.contains(&"mod-caller"), "got {anchors:?}");
        assert!(anchors.contains(&"other-caller"), "got {anchors:?}");
        let module = backlinks
            .iter()
            .find(|b| b["anchor"] == "mod-caller")
            .unwrap();
        assert_eq!(
            module["via_edge_types"],
            serde_json::json!(["Calls", "Contains", "Uses"])
        );
        assert_eq!(module["inferred"], false);
    }

    /// `understand`'s downstream impact must keep a neighbor reachable via a
    /// `Calls` edge even when a NON-impact edge (`Documents`/`Contains`) runs in
    /// parallel between the same pair. The old `find_edge` could return the
    /// non-impact edge and silently drop the neighbor; `impact_reachable` checks
    /// all parallel edges. New method-call edges make this collision more common.
    #[test]
    fn understand_impact_keeps_neighbor_with_parallel_non_impact_edge() {
        let mut g = aden_graph::AdenGraph::<aden_graph::DocumentNode, aden_graph::AdenEdge>::new();
        let caller = g
            .add_node(backlink_fixture_node("caller"))
            .expect("unique fixture anchor");
        let callee = g
            .add_node(backlink_fixture_node("callee"))
            .expect("unique fixture anchor");
        // Non-impact edge added FIRST, then the real Calls edge.
        for et in [aden_core::EdgeType::Documents, aden_core::EdgeType::Calls] {
            g.graph
                .add_edge(caller, callee, aden_graph::AdenEdge { edge_type: et });
        }
        let impact_types = crate::util::impact_edge_types();
        let reached: Vec<String> = super::impact_reachable(&g, caller, &impact_types, 3)
            .into_iter()
            .map(|(n, _)| g.graph[n].doc.anchor.clone())
            .collect();
        assert!(
            reached.contains(&"callee".to_string()),
            "impact must include the callee reachable via a parallel Calls edge; got: {reached:?}"
        );
    }

    #[test]
    fn understand_impact_respects_depth_bound() {
        let mut g = aden_graph::AdenGraph::<aden_graph::DocumentNode, aden_graph::AdenEdge>::new();
        let root = g.add_node(backlink_fixture_node("root")).unwrap();
        let middle = g.add_node(backlink_fixture_node("middle")).unwrap();
        let leaf = g.add_node(backlink_fixture_node("leaf")).unwrap();
        for (from, to) in [(root, middle), (middle, leaf)] {
            g.graph.add_edge(
                from,
                to,
                aden_graph::AdenEdge {
                    edge_type: aden_core::EdgeType::Calls,
                },
            );
        }

        let impact_types = crate::util::impact_edge_types();
        let reached = super::impact_reachable(&g, root, &impact_types, 1);
        assert_eq!(reached.len(), 1);
        assert_eq!(g.graph[reached[0].0].doc.anchor, "middle");
        assert_eq!(reached[0].1, 1);
    }

    /// An anchor missing from the graph yields no backlinks (and no panic).
    #[test]
    fn understand_backlinks_unknown_anchor_is_empty() {
        let g = aden_graph::AdenGraph::<aden_graph::DocumentNode, aden_graph::AdenEdge>::new();
        assert!(collect_unique_backlinks(&g, "nope").is_empty());
    }

    // ---- understand: symbol -> anchor resolution.

    /// An exact `#symbol` suffix wins over a looser tail match, so `parse`
    /// resolves to `…#parse` and never to `…#reparse`.
    #[test]
    fn understand_picks_exact_symbol_suffix() {
        let anchors = vec![
            "src/a.rs#reparse".to_string(),
            "src/b.rs#parse".to_string(),
            "src/c.rs#parser".to_string(),
        ];
        assert_eq!(
            super::pick_symbol_anchor("parse", &anchors),
            Some("src/b.rs#parse".to_string())
        );
    }

    /// A bare method name must resolve to the symbol whose LAST component matches
    /// exactly (`Scaffold.errorhandler`), not a substring superset that merely ends
    /// with the query (`Blueprint.app_errorhandler`). Regression for the external
    /// blast-radius eval, where `understand errorhandler` mis-resolved.
    #[test]
    fn understand_prefers_exact_method_name_over_substring_superset() {
        let anchors = vec![
            "src/blueprints.rs#Blueprint.app_errorhandler".to_string(),
            "src/scaffold.rs#Scaffold.errorhandler".to_string(),
        ];
        assert_eq!(
            super::pick_symbol_anchor("errorhandler", &anchors),
            Some("src/scaffold.rs#Scaffold.errorhandler".to_string())
        );
        // And a whole-fragment exact match still beats a method-name match.
        let anchors2 = vec![
            "src/a.rs#Scaffold.errorhandler".to_string(),
            "src/b.rs#errorhandler".to_string(),
        ];
        assert_eq!(
            super::pick_symbol_anchor("errorhandler", &anchors2),
            Some("src/b.rs#errorhandler".to_string())
        );
    }

    /// Case-insensitive match, and an unknown symbol yields None so the caller
    /// can emit the "run aden list" hint.
    #[test]
    fn understand_resolution_is_case_insensitive_and_missing_is_none() {
        let anchors = vec!["crates/x.rs#AssembleContext".to_string()];
        assert_eq!(
            super::pick_symbol_anchor("assemblecontext", &anchors),
            Some("crates/x.rs#AssembleContext".to_string())
        );
        assert_eq!(super::pick_symbol_anchor("nope_not_here", &anchors), None);
    }

    #[test]
    fn understand_resolves_qualified_generic_shorthand_without_whitespace_sensitivity() {
        let anchors = vec!["src/graph.rs#AdenGraph<N, E>::bfs".to_string()];
        for spelling in ["AdenGraph::bfs", "AdenGraph <N,E> :: bfs", "adengraph::bfs"] {
            assert_eq!(
                super::pick_symbol_anchor(spelling, &anchors),
                Some("src/graph.rs#AdenGraph<N, E>::bfs".to_string()),
                "{spelling}"
            );
        }
    }

    #[test]
    fn equally_ranked_natural_symbols_remain_explicitly_ambiguous() {
        let anchors = vec![
            "src/a.rs#AdenGraph<N, E>::bfs".to_string(),
            "src/b.rs#AdenGraph<T, U>::bfs".to_string(),
        ];
        assert_eq!(
            super::ranked_symbol_candidates("AdenGraph::bfs", &anchors),
            anchors
        );
    }

    #[test]
    fn caller_targets_require_symbol_boundaries() {
        let anchors = vec![
            "src/a.rs#parse".to_string(),
            "src/b.rs#reparse".to_string(),
            "src/c.rs#unparse".to_string(),
        ];
        assert_eq!(
            super::definitive_symbol_candidates("parse", &anchors),
            vec!["src/a.rs#parse".to_string()]
        );
    }

    #[test]
    fn caller_targets_keep_duplicate_exact_definitions() {
        let anchors = vec![
            "src/b.rs#Parse".to_string(),
            "src/a.rs#parse".to_string(),
            "src/c.rs#parse_document".to_string(),
        ];
        assert_eq!(
            super::definitive_symbol_candidates("parse", &anchors),
            vec!["src/a.rs#parse".to_string()]
        );
        assert_eq!(
            super::definitive_symbol_candidates("PARSE", &anchors),
            vec!["src/a.rs#parse".to_string(), "src/b.rs#Parse".to_string()]
        );
    }

    #[test]
    fn understand_alternates_surface_duplicate_symbol_definitions() {
        let anchors = [
            "aden://module/aden-cli/src/util.rs#is_expected_metadata",
            "aden://module/aden-heal/src/drift.rs#is_expected_metadata",
            "aden://module/aden-cli/src/util.rs#classify_orphans",
        ];
        let chosen = "aden://module/aden-cli/src/util.rs#is_expected_metadata";
        let alts =
            super::alternate_anchors("is_expected_metadata", chosen, anchors.iter().copied());
        assert_eq!(
            alts,
            vec!["aden://module/aden-heal/src/drift.rs#is_expected_metadata".to_string()]
        );
    }

    #[test]
    fn understand_alternates_empty_for_unique_symbol_and_case_insensitive() {
        let anchors = ["crates/x.rs#AssembleContext", "crates/y.rs#other"];
        assert!(
            super::alternate_anchors(
                "assemblecontext",
                "crates/z.rs#nope",
                anchors.iter().copied()
            )
            .contains(&"crates/x.rs#AssembleContext".to_string())
        );
        assert_eq!(
            super::alternate_anchors(
                "AssembleContext",
                "crates/x.rs#AssembleContext",
                anchors.iter().copied()
            ),
            Vec::<String>::new()
        );
    }

    #[test]
    fn understand_alternates_preserve_canonical_input_suffix_matches() {
        let chosen = "aden://module/demo/lib.rs#leaf";
        let other = "aden://doc/guide.adoc#aden://module/demo/lib.rs#LEAF";
        let anchors = [chosen, other, "aden://module/other.rs#leaf"];
        assert_eq!(
            super::alternate_anchors(chosen, chosen, anchors.into_iter()),
            [other]
        );
    }
}
