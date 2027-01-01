// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later
//!
//! Deep TypeScript / JavaScript resolver.
//!
//! Handles:
//!   • ES modules: `import { x } from './path'`, `import x from './path'`
//!   • CommonJS: `const x = require('./path')`
//!   • Function declarations, class declarations, method definitions
//!   • Cross-file call resolution (best-effort, extension inference)
//!
//! Phase 2 second pass (not yet implemented):
//!   • Path aliases from `tsconfig.json` / `jsconfig.json`
//!   • Dynamic imports `import('./path')`

use crate::extractor::{
    CodeSource, LanguageExtractor, infer_project_name_and_root, make_anchor, project_relative_file,
};
use crate::shadowing::{TsCallBindings, ts_call_bindings};
use aden_core::{Block, Document, NodeType, Parameter, Result};
use std::collections::HashMap;
use std::path::Path;

/// Module-document attribute encoding static TypeScript/JavaScript re-exports
/// (`export { orig as name } from './mod'`, `export * from './mod'`,
/// `export * as ns from './mod'`) as tab-separated lines:
/// `<exported>\t<specifier>\t<original>`.
pub const TS_REEXPORTS_ATTR: &str = "ts_reexports";

/// Deep TypeScript / JavaScript extractor.
pub struct TypeScriptResolver;

impl Default for TypeScriptResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl TypeScriptResolver {
    pub fn new() -> Self {
        Self
    }
}

impl LanguageExtractor for TypeScriptResolver {
    fn language_id(&self) -> &'static str {
        "typescript"
    }

    fn file_extensions(&self) -> &'static [&'static str] {
        &["ts", "tsx", "js", "jsx", "mjs", "cjs"]
    }

    fn extract_documents(&self, source: &str, path: &Path) -> Result<Vec<Document>> {
        // Try TypeScript parser first, fall back to JavaScript if TS fails.
        let language = crate::get_ts_language("typescript")
            .or_else(|_| crate::get_ts_language("javascript"))
            .map_err(|e| aden_core::Error::Parse(format!("language-pack: {}", e)))?;

        let tree = crate::tree_sitter_common::parse_with_ts_language(&language, source)
            .map_err(|e| aden_core::Error::Parse(e.to_string()))?
            .ok_or_else(|| aden_core::Error::Parse("tree-sitter returned None".to_string()))?;

        let (proj_name, project_root) = infer_project_name_and_root(path);
        let file_name_owned = project_relative_file(path, &project_root);
        let file_name = file_name_owned.as_str();

        let mut symbols: Vec<TsSymbol> = Vec::new();
        let mut imports: Vec<TsImport> = Vec::new();
        let mut reexports: Vec<TsReexport> = Vec::new();
        walk_program(
            tree.root_node(),
            source,
            &mut symbols,
            &mut imports,
            &mut reexports,
        );

        let resolve_const_aliases =
            path.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("ts")
                        || ext.eq_ignore_ascii_case("tsx")
                        || ext.eq_ignore_ascii_case("mts")
                        || ext.eq_ignore_ascii_case("cts")
                });
        let call_bindings = ts_call_bindings(
            tree.root_node(),
            source,
            resolve_const_aliases,
            |name| {
                imports
                    .iter()
                    .any(|import| import.local_name.as_deref() == Some(name))
            },
            |name| {
                symbols.iter().any(|symbol| {
                    symbol.name == name
                        && matches!(symbol.node.kind(), "arrow_function" | "function_expression")
                })
            },
            |node| {
                symbols
                    .iter()
                    .any(|symbol| symbol.kind == NodeType::Function && symbol.node == node)
            },
        );

        let mut docs = Vec::new();
        let file_source = CodeSource::new(source, path);
        for sym in &symbols {
            if let Some(doc) = emit_ts_symbol(
                sym,
                source,
                &file_source,
                &symbols,
                &imports,
                &call_bindings,
                make_anchor(&proj_name, file_name, &sym.name),
            ) {
                docs.push(doc);
            }
        }

        // Emit a file-level Module document carrying edge::imports for each
        // unique import source path found in the file.
        //
        // Target-string form: the raw module specifier string (quotes stripped).
        //   `import { x } from './mod'`  → `./mod`
        //   `import D from 'pkg'`        → `pkg`
        //   `const x = require('./lib')` → `./lib`
        // One edge per unique source path (multiple named imports from the same
        // module do not repeat the edge).
        if !imports.is_empty() || !reexports.is_empty() {
            let mut seen: Vec<String> = Vec::new();
            let mut import_edges: Vec<String> = Vec::new();
            for imp in &imports {
                if !imp.source_path.is_empty() && !seen.contains(&imp.source_path) {
                    seen.push(imp.source_path.clone());
                    import_edges.push(format!("edge::imports[{}]", imp.source_path));
                }
            }
            let mut attributes = HashMap::new();
            if !reexports.is_empty() {
                let mut encoded: Vec<String> = reexports
                    .iter()
                    .map(|re| {
                        format!(
                            "{}\t{}\t{}",
                            re.exported_name, re.source_path, re.original_name
                        )
                    })
                    .collect();
                encoded.sort();
                encoded.dedup();
                attributes.insert(TS_REEXPORTS_ATTR.to_string(), encoded.join("\n"));
            }
            if !import_edges.is_empty() || !attributes.is_empty() {
                let file_anchor = make_anchor(&proj_name, file_name, "");
                let blocks = if import_edges.is_empty() {
                    Vec::new()
                } else {
                    vec![Block::Listing {
                        language: None,
                        code: import_edges.join("\n"),
                    }]
                };
                let file_doc = Document {
                    anchor: file_anchor,
                    node_type: NodeType::Module,
                    attributes,
                    blocks,
                    source_span: None,
                    metadata: None,
                    confidence: 0.85,
                };
                docs.insert(0, file_doc);
            }
        }

        Ok(docs)
    }
}

#[derive(Debug)]
struct TsImport {
    local_name: Option<String>,    // None for side-effect requires
    source_path: String,           // the raw string literal from the import/require
    original_name: Option<String>, // None for default/namespace imports
}

#[derive(Debug)]
struct TsReexport {
    exported_name: String, // "*" for wildcard `export * from '...'`
    source_path: String,   // raw module specifier
    original_name: String, // "*" for wildcard / `export * as ns from '...'`
}

#[derive(Debug)]
struct TsSymbol<'a> {
    name: String,
    kind: NodeType,
    node: tree_sitter::Node<'a>,
    params: Vec<Parameter>,
    doc_comment: Option<String>,
    is_async: bool,
    is_export: bool,
}

fn walk_program<'a>(
    node: tree_sitter::Node<'a>,
    source: &str,
    symbols: &mut Vec<TsSymbol<'a>>,
    imports: &mut Vec<TsImport>,
    reexports: &mut Vec<TsReexport>,
) {
    // A flat generated union can be tens of thousands of AST levels deep.
    // Keep both walks off the native stack, including on Rayon parser threads.
    let mut pending = vec![node];
    while let Some(node) = pending.pop() {
        let start = pending.len();
        visit_program_node(node, source, symbols, imports, reexports, &mut pending);
        // Pop the newly scheduled children in their original source order.
        pending[start..].reverse();
    }
}

fn visit_program_node<'a>(
    node: tree_sitter::Node<'a>,
    source: &str,
    symbols: &mut Vec<TsSymbol<'a>>,
    imports: &mut Vec<TsImport>,
    reexports: &mut Vec<TsReexport>,
    pending: &mut Vec<tree_sitter::Node<'a>>,
) {
    if !node.is_named() {
        return;
    }

    match node.kind() {
        "function_declaration" | "function" => {
            if let Some(sym) = extract_function_symbol(node, source, false) {
                symbols.push(sym);
            }
        }
        "function_expression" | "arrow_function" => {
            // CommonJS APIs commonly assign functions to properties, e.g.
            // `res.json = function json(...) { ... }`.
            if let Some(sym) = extract_assigned_function_symbol(node, source) {
                symbols.push(sym);
            }
        }
        "class_declaration" | "class" => {
            if let Some(sym) = extract_class_symbol(node, source) {
                symbols.push(sym);
            }
        }
        "interface_declaration" | "type_alias_declaration" | "enum_declaration" => {
            if let Some(sym) = extract_type_symbol(node, source) {
                symbols.push(sym);
            }
        }
        "method_definition" => {
            if let Some(sym) = extract_method_symbol(node, source) {
                symbols.push(sym);
            }
        }
        "import_statement" | "import_declaration" => {
            extract_import_statement(node, source, imports);
        }
        "expression_statement" | "variable_declarator" => {
            extract_require_statement(node, source, imports);
        }
        "export_statement" | "export_declaration" => {
            extract_reexport_statement(node, source, reexports);
            // If the export wraps a declaration, unwrap and mark as exported.
            // We extract the declaration here and then visit its *children*
            // (not the declaration node itself) to catch nested symbols such as
            // methods inside an exported class.  Without this guard the plain
            // `_ => {}` traversal below would visit the `function_declaration` /
            // `class_declaration` node a second time and emit a duplicate symbol.
            if let Some(declaration) = node.child_by_field_name("declaration") {
                if let Some(mut sym) = extract_function_symbol(declaration, source, true) {
                    sym.is_export = true;
                    symbols.push(sym);
                } else if let Some(mut sym) = extract_class_symbol(declaration, source) {
                    sym.is_export = true;
                    symbols.push(sym);
                } else if matches!(
                    declaration.kind(),
                    "interface_declaration" | "type_alias_declaration" | "enum_declaration"
                ) && let Some(mut sym) = extract_type_symbol(declaration, source)
                {
                    sym.is_export = true;
                    symbols.push(sym);
                }
                // Visit the declaration's children (e.g. class body for
                // methods) but NOT into the declaration node itself — that was
                // already handled above and re-entering it would produce duplicates.
                pending.extend(declaration.named_children(&mut declaration.walk()));
            }
            // Also visit any non-declaration children of the export node
            // (e.g. export-list clauses, `from` specifiers that carry imports).
            let decl_id = node.child_by_field_name("declaration").map(|d| d.id());
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if decl_id != Some(child.id()) {
                    pending.push(child);
                }
            }
            return;
        }
        _ => {}
    }

    pending.extend(node.named_children(&mut node.walk()));
}

fn extract_function_symbol<'a>(
    node: tree_sitter::Node<'a>,
    source: &str,
    exported: bool,
) -> Option<TsSymbol<'a>> {
    let name_node = node.child_by_field_name("name")?;
    let name = node_text(name_node, source).to_string();
    // A `function_declaration` is async iff the node carries an unnamed child
    // token with kind "async" (the `async` keyword that precedes `function`).
    // Using `node.kind() == "function_declaration"` was always true and wrongly
    // marked every function as async.
    let is_async = {
        let mut cur = node.walk();
        node.children(&mut cur).any(|c| c.kind() == "async")
    };
    let params = extract_ts_params(node, source);
    let doc = extract_ts_doc_comment(node, source);

    Some(TsSymbol {
        name,
        kind: NodeType::Function,
        node,
        params,
        doc_comment: doc,
        is_async,
        is_export: exported,
    })
}

fn extract_assigned_function_symbol<'a>(
    node: tree_sitter::Node<'a>,
    source: &str,
) -> Option<TsSymbol<'a>> {
    // Only a direct binding names the function. Never promote callbacks nested
    // inside factory calls (`const Schema = build(() => {})`) into API symbols.
    let parent = node.parent()?;
    let (value_field, name_field) = match parent.kind() {
        "variable_declarator" => ("value", "name"),
        "assignment_expression" => ("right", "left"),
        _ => return None,
    };
    match parent.child_by_field_name(value_field) {
        Some(v) if v.id() == node.id() => {}
        _ => return None,
    }
    let name_node = parent.child_by_field_name(name_field)?;
    if !matches!(name_node.kind(), "identifier" | "member_expression") {
        return None;
    }
    let name = node_text(name_node, source).to_string();
    let params = extract_ts_params(node, source);
    let doc = extract_ts_doc_comment(parent.parent().unwrap_or(parent), source);
    let is_async = {
        let mut cursor = node.walk();
        node.children(&mut cursor)
            .any(|child| child.kind() == "async")
    };
    Some(TsSymbol {
        name,
        kind: NodeType::Function,
        node,
        params,
        doc_comment: doc,
        is_async,
        is_export: false,
    })
}

fn extract_class_symbol<'a>(node: tree_sitter::Node<'a>, source: &str) -> Option<TsSymbol<'a>> {
    let name_node = node.child_by_field_name("name")?;
    let name = node_text(name_node, source).to_string();
    let doc = extract_ts_doc_comment(node, source);

    Some(TsSymbol {
        name,
        kind: NodeType::Type,
        node,
        params: Vec::new(),
        doc_comment: doc,
        is_async: false,
        is_export: false,
    })
}

/// Extract a TypeScript type-level declaration — `interface`, `type` alias, or
/// `enum`. These are all `NodeType::Type`; previously they were not extracted at
/// all (so an interface used only as a type annotation looked like dead code, and
/// nothing pointed back at it).
fn extract_type_symbol<'a>(node: tree_sitter::Node<'a>, source: &str) -> Option<TsSymbol<'a>> {
    let name_node = node.child_by_field_name("name")?;
    let name = node_text(name_node, source).to_string();
    let doc = extract_ts_doc_comment(node, source);

    Some(TsSymbol {
        name,
        kind: NodeType::Type,
        node,
        params: Vec::new(),
        doc_comment: doc,
        is_async: false,
        is_export: false,
    })
}

fn extract_method_symbol<'a>(node: tree_sitter::Node<'a>, source: &str) -> Option<TsSymbol<'a>> {
    let name_node = node.child_by_field_name("name")?;
    let name = node_text(name_node, source).to_string();
    let is_async = node.kind().contains("async") || node_text(node, source).contains("async");
    let params = extract_ts_params(node, source);
    let doc = extract_ts_doc_comment(node, source);

    // Qualify with the enclosing class name. A method_definition's parent is the
    // `class_body`, not the class declaration, so the old `parent().name` lookup
    // always failed and every method collapsed to a bare, colliding name (e.g.
    // 49 different `getSizing`s). Walk up to the class declaration instead.
    let class_name = {
        let mut cur = node.parent();
        let mut found = None;
        while let Some(n) = cur {
            if matches!(
                n.kind(),
                "class_declaration" | "class" | "abstract_class_declaration"
            ) {
                found = n
                    .child_by_field_name("name")
                    .map(|x| node_text(x, source).to_string());
                break;
            }
            cur = n.parent();
        }
        found
    };
    let qualified = class_name
        .map(|c| format!("{}.{}", c, name))
        .unwrap_or(name);

    Some(TsSymbol {
        name: qualified,
        kind: NodeType::Function,
        node,
        params,
        doc_comment: doc,
        is_async,
        is_export: false,
    })
}

fn extract_ts_params(node: tree_sitter::Node, source: &str) -> Vec<Parameter> {
    let mut params = Vec::new();
    if let Some(params_node) = node.child_by_field_name("parameters") {
        let mut cursor = params_node.walk();
        for child in params_node.children(&mut cursor) {
            if matches!(
                child.kind(),
                "formal_parameter" | "required_parameter" | "optional_parameter"
            ) {
                // Capture the TS type annotation (the `type` field holds a
                // `type_annotation` node like `: MyType`) so type-usage edges can
                // be emitted from it. Falls back to "Unknown" for untyped params.
                let ty = child
                    .child_by_field_name("type")
                    .map(|t| {
                        node_text(t, source)
                            .trim_start_matches(':')
                            .trim()
                            .to_string()
                    })
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| "Unknown".to_string());
                let mut p_cursor = child.walk();
                for p_child in child.children(&mut p_cursor) {
                    if p_child.kind() == "identifier" {
                        let name = node_text(p_child, source).to_string();
                        params.push(Parameter {
                            name,
                            ty: ty.clone(),
                            default_value: None,
                        });
                    }
                }
            } else if child.kind() == "identifier" {
                let name = node_text(child, source).to_string();
                params.push(Parameter {
                    name,
                    ty: "Unknown".to_string(),
                    default_value: None,
                });
            }
        }
    }
    params
}

fn extract_reexport_statement(
    node: tree_sitter::Node,
    source: &str,
    reexports: &mut Vec<TsReexport>,
) {
    let Some(source_node) = node.child_by_field_name("source") else {
        return;
    };
    let source_path = node_text(source_node, source)
        .trim_matches('"')
        .trim_matches('\'')
        .to_string();
    if source_path.is_empty() {
        return;
    }
    // Skip `export type { ... } from '...'` and `export type * from '...'`.
    let mut cursor = node.walk();
    let is_type_only = node.children(&mut cursor).any(|c| c.kind() == "type")
        || node_text(node, source)
            .trim_start()
            .strip_prefix("export")
            .map(str::trim_start)
            .and_then(|rest| rest.strip_prefix("type"))
            .is_some_and(|after| {
                after.starts_with(|c: char| c.is_ascii_whitespace() || matches!(c, '{' | '*'))
            });
    if is_type_only {
        return;
    }

    let mut has_star = false;
    let mut has_clause_or_ns = false;
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "*" => {
                has_star = true;
            }
            "namespace_export" => {
                has_clause_or_ns = true;
                let mut ns_cursor = child.walk();
                if let Some(id) = child
                    .named_children(&mut ns_cursor)
                    .find(|n| n.kind() == "identifier")
                {
                    reexports.push(TsReexport {
                        exported_name: node_text(id, source).to_string(),
                        source_path: source_path.clone(),
                        original_name: "*".to_string(),
                    });
                }
            }
            "export_clause" => {
                has_clause_or_ns = true;
                let mut clause_cursor = child.walk();
                for spec in child.children(&mut clause_cursor) {
                    if spec.kind() != "export_specifier" {
                        continue;
                    }
                    let mut spec_cursor = spec.walk();
                    if spec.children(&mut spec_cursor).any(|c| c.kind() == "type") {
                        continue;
                    }
                    let Some(orig_node) = spec.child_by_field_name("name") else {
                        continue;
                    };
                    let original = node_text(orig_node, source).to_string();
                    let exported = spec
                        .child_by_field_name("alias")
                        .map(|n| node_text(n, source).to_string())
                        .unwrap_or_else(|| original.clone());
                    if !original.is_empty() && !exported.is_empty() {
                        reexports.push(TsReexport {
                            exported_name: exported,
                            source_path: source_path.clone(),
                            original_name: original,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    if has_star && !has_clause_or_ns {
        reexports.push(TsReexport {
            exported_name: "*".to_string(),
            source_path,
            original_name: "*".to_string(),
        });
    }
}

fn extract_import_statement(node: tree_sitter::Node, source: &str, imports: &mut Vec<TsImport>) {
    let source_node = node.child_by_field_name("source");
    let source_path = source_node
        .map(|n| {
            node_text(n, source)
                .trim_matches('"')
                .trim_matches('\'')
                .to_string()
        })
        .unwrap_or_default();
    if source_path.is_empty() {
        return;
    }

    // import { a, b } from './path'
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "import_clause" {
            let mut inner = child.walk();
            for inner_child in child.children(&mut inner) {
                if inner_child.kind() == "named_imports" {
                    // { a, b }
                    let mut named_cursor = inner_child.walk();
                    for spec in inner_child.children(&mut named_cursor) {
                        if spec.kind() == "import_specifier" {
                            let Some(orig_node) = spec.child_by_field_name("name") else {
                                continue;
                            };
                            let original = node_text(orig_node, source).to_string();
                            let local = spec
                                .child_by_field_name("alias")
                                .map(|n| node_text(n, source).to_string())
                                .unwrap_or_else(|| original.clone());
                            imports.push(TsImport {
                                local_name: Some(local),
                                source_path: source_path.clone(),
                                original_name: Some(original),
                            });
                        }
                    }
                } else if inner_child.kind() == "identifier" {
                    // default import: import x from './path'
                    let name = node_text(inner_child, source).to_string();
                    imports.push(TsImport {
                        local_name: Some(name),
                        source_path: source_path.clone(),
                        original_name: None,
                    });
                } else if inner_child.kind() == "namespace_import" {
                    // import * as x from './path'
                    let mut namespace_cursor = inner_child.walk();
                    if let Some(name) = inner_child
                        .named_children(&mut namespace_cursor)
                        .find(|n| n.kind() == "identifier")
                    {
                        let local = node_text(name, source).to_string();
                        imports.push(TsImport {
                            local_name: Some(local),
                            source_path: source_path.clone(),
                            original_name: None,
                        });
                    }
                }
            }
        }
    }
}

fn extract_require_statement(node: tree_sitter::Node, source: &str, imports: &mut Vec<TsImport>) {
    if node.kind() == "expression_statement" {
        let mut cursor = node.walk();
        if let Some(path) = node
            .named_children(&mut cursor)
            .find_map(|child| require_path(child, source))
        {
            imports.push(TsImport {
                local_name: None,
                source_path: path.to_string(),
                original_name: None,
            });
        }
        return;
    }

    // Both lexical declarations (let/const) and var declarations wrap each
    // binding in a variable_declarator, including exported declarations.
    let Some(path) = node
        .child_by_field_name("value")
        .and_then(|value| require_path(value, source))
    else {
        return;
    };
    let Some(binding) = node.child_by_field_name("name") else {
        return;
    };
    let mut add_binding = |local: tree_sitter::Node, original: Option<tree_sitter::Node>| {
        imports.push(TsImport {
            local_name: Some(node_text(local, source).to_string()),
            source_path: path.to_string(),
            original_name: original
                .map(|key| node_text(key, source).trim_matches(['"', '\'']).to_string()),
        });
    };
    match binding.kind() {
        "identifier" => add_binding(binding, None),
        "object_pattern" => {
            let mut cursor = binding.walk();
            for child in binding.named_children(&mut cursor) {
                match child.kind() {
                    "shorthand_property_identifier_pattern" => add_binding(child, Some(child)),
                    "pair_pattern" => {
                        if let (Some(key), Some(value)) = (
                            child.child_by_field_name("key"),
                            child.child_by_field_name("value"),
                        ) && matches!(key.kind(), "property_identifier" | "string")
                            && value.kind() == "identifier"
                        {
                            add_binding(value, Some(key));
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn require_path<'a>(call: tree_sitter::Node<'a>, source: &'a str) -> Option<&'a str> {
    if call.kind() != "call_expression" {
        return None;
    }
    let func = call.child_by_field_name("function")?;
    if func.kind() != "identifier" || node_text(func, source) != "require" {
        return None;
    }
    let args = call.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    let mut arguments = args
        .named_children(&mut cursor)
        .filter(|arg| arg.kind() != "comment");
    let path = arguments.next()?;
    (path.kind() == "string" && arguments.next().is_none())
        .then(|| node_text(path, source).trim_matches(['"', '\'']))
        .filter(|path| !path.is_empty())
}

fn extract_ts_doc_comment(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut current = node.prev_named_sibling();
    while let Some(sib) = current {
        if sib.kind() == "comment" {
            let text = node_text(sib, source).trim();
            if text.starts_with("/**") || text.starts_with("///") || text.starts_with("/*") {
                return Some(text.to_string());
            }
        } else {
            break;
        }
        current = sib.prev_named_sibling();
    }
    None
}

fn emit_ts_symbol<'a>(
    sym: &TsSymbol<'a>,
    source: &str,
    file_source: &CodeSource<'_>,
    all_symbols: &[TsSymbol<'a>],
    imports: &[TsImport],
    call_bindings: &TsCallBindings,
    anchor: String,
) -> Option<Document> {
    let span = node_to_span(sym.node, file_source.path);
    let attrs = file_source.attributes(&format!("{:?}", sym.kind).to_lowercase(), &span);
    let mut blocks = Vec::new();

    if sym.is_export {
        blocks.push(Block::Paragraph("Exported symbol.".to_string()));
    }

    if let Some(ref doc) = sym.doc_comment {
        blocks.push(Block::Paragraph(doc.clone()));
    }

    let mut sig_rows = Vec::new();
    for p in &sym.params {
        // Drop "Unknown" type noise; key already carries the param name.
        let ty = if p.ty == "Unknown" {
            String::new()
        } else {
            p.ty.clone()
        };
        sig_rows.push(vec![format!("param {}", p.name), ty]);
    }
    if sym.is_async {
        sig_rows.push(vec!["Async".to_string(), "true".to_string()]);
    }
    if !sig_rows.is_empty() {
        blocks.push(Block::Paragraph("== Signature".to_string()));
        blocks.push(Block::Table(aden_core::Table {
            headers: vec!["Property".to_string(), "Value".to_string()],
            rows: sig_rows,
        }));
    }

    // Implements / extends edges for class declarations.
    //
    // `class Foo implements IBar, IBaz` → class_heritage → implements_clause →
    //   type_identifier children → emit edge::implements[IBar], edge::implements[IBaz].
    //
    // `class Foo extends Base` → class_heritage → extends_clause →
    //   type_identifier child → emit edge::extends[Base].
    //
    // `class_heritage` has no field name in the TypeScript grammar; it is located
    // by scanning the class_declaration's named children for kind "class_heritage",
    // then scanning *its* children for the appropriate clause kind.
    if sym.kind == NodeType::Type {
        let mut implements_targets: Vec<String> = Vec::new();
        let mut extends_targets: Vec<String> = Vec::new();
        let mut heritage_cursor = sym.node.walk();
        for heritage_child in sym.node.children(&mut heritage_cursor) {
            if heritage_child.kind() == "class_heritage" {
                let mut hc = heritage_child.walk();
                for clause in heritage_child.children(&mut hc) {
                    if clause.kind() == "implements_clause" {
                        let mut ic = clause.walk();
                        for item in clause.children(&mut ic) {
                            if item.kind() == "type_identifier" {
                                implements_targets.push(node_text(item, source).to_string());
                            }
                        }
                    } else if clause.kind() == "extends_clause" {
                        // `extends Base` — in the TS grammar the superclass appears
                        // as an "identifier" (not "type_identifier") directly under
                        // extends_clause.
                        let mut ec = clause.walk();
                        for item in clause.children(&mut ec) {
                            if item.kind() == "identifier" || item.kind() == "type_identifier" {
                                extends_targets.push(node_text(item, source).to_string());
                            }
                        }
                    }
                }
            }
        }
        if !implements_targets.is_empty() {
            let edge_code = implements_targets
                .iter()
                .map(|t| format!("edge::implements[{t}]"))
                .collect::<Vec<_>>()
                .join("\n");
            blocks.push(Block::Listing {
                language: None,
                code: edge_code,
            });
        }
        if !extends_targets.is_empty() {
            let edge_code = extends_targets
                .iter()
                .map(|t| format!("edge::extends[{t}]"))
                .collect::<Vec<_>>()
                .join("\n");
            blocks.push(Block::Listing {
                language: None,
                code: edge_code,
            });
        }
    }

    let mut ancestor = sym.node.parent();
    while let Some(node) = ancestor {
        if let Some(owner) = all_symbols.iter().find(|candidate| candidate.node == node) {
            blocks.push(Block::Listing {
                language: None,
                code: format!("edge::member_of[{}]", owner.name),
            });
            break;
        }
        ancestor = node.parent();
    }

    // Resolve call sites. Methods are named `Class.method`; the part before the
    // last `.` is the enclosing class, used to resolve `this.x()` → `Class.x`.
    let enclosing_class = if sym.node.kind() == "arrow_function" {
        None // Arrow functions keep lexical `this`, even when assigned to a property.
    } else {
        sym.name.rsplit_once('.').map(|(c, _)| c)
    };
    let calls = resolve_ts_call_sites(
        sym.node,
        source,
        all_symbols,
        imports,
        enclosing_class,
        call_bindings,
    );
    if !calls.is_empty() {
        let call_rows: Vec<Vec<String>> = calls
            .iter()
            .map(|c| vec![c.callee.clone(), c.line.to_string()])
            .collect();
        blocks.push(Block::Table(aden_core::Table {
            headers: vec!["Callee".to_string(), "Line".to_string()],
            rows: call_rows,
        }));
        let edge_code = calls
            .iter()
            .map(|c| format!("edge::calls[{}]", c.callee))
            .collect::<Vec<_>>()
            .join("\n");
        blocks.push(Block::Listing {
            language: None,
            code: edge_code,
        });
    }

    // Type-usage edges: types named in parameter annotations are `Uses`d, so a
    // type used only as an annotation (never "called") is not a false dead-code
    // candidate. Skip the "Unknown" placeholder used for untyped params. Only
    // names that resolve to a stored symbol actually become edges.
    {
        let mut type_uses: Vec<String> = Vec::new();
        for p in &sym.params {
            if p.ty == "Unknown" {
                continue;
            }
            for t in crate::tree_sitter_common::extract_type_idents(&p.ty) {
                if !type_uses.contains(&t) {
                    type_uses.push(t);
                }
            }
        }
        if !type_uses.is_empty() {
            let uses_code = type_uses
                .iter()
                .map(|t| format!("edge::uses[{}]", t))
                .collect::<Vec<_>>()
                .join("\n");
            blocks.push(Block::Listing {
                language: None,
                code: uses_code,
            });
        }
    }

    Some(Document {
        anchor,
        node_type: sym.kind.clone(),
        attributes: attrs,
        blocks,
        source_span: Some(span),
        metadata: None,
        confidence: 0.9,
    })
}

struct TsCallSite {
    callee: String,
    line: usize,
}

fn resolve_ts_call_sites<'a>(
    node: tree_sitter::Node<'a>,
    source: &str,
    all_symbols: &[TsSymbol<'a>],
    imports: &[TsImport],
    enclosing_class: Option<&str>,
    call_bindings: &TsCallBindings,
) -> Vec<TsCallSite> {
    let mut calls = Vec::new();
    enum Step<'a> {
        Visit(tree_sitter::Node<'a>),
        Call(tree_sitter::Node<'a>),
    }
    let mut pending = vec![Step::Visit(node)];
    while let Some(step) = pending.pop() {
        let node = match step {
            Step::Visit(node) => node,
            Step::Call(func) => {
                let callee =
                    resolve_ts_callee(func, source, imports, enclosing_class, call_bindings);
                if callee.len() >= 2 && !is_ts_std_noise(&callee) {
                    let line = func.start_position().row + 1;
                    calls.push(TsCallSite { callee, line });
                }
                continue;
            }
        };
        // Preserve postorder: nested calls precede the enclosing call.
        if node.kind() == "call_expression"
            && let Some(func) = node.child_by_field_name("function")
        {
            pending.push(Step::Call(func));
        }
        let start = pending.len();
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if matches!(
                child.kind(),
                "method_definition"
                    | "class_declaration"
                    | "class"
                    | "function_declaration"
                    | "function"
                    | "function_expression"
                    | "arrow_function"
            ) && all_symbols.iter().any(|symbol| symbol.node == child)
            {
                // Separately indexed methods, functions, and classes own their
                // calls. Anonymous callbacks still contribute to their enclosing
                // symbol until the graph has a distinct owner for them.
                if child.kind() == "method_definition"
                    && let Some(name) = child.child_by_field_name("name")
                    && name.kind() == "computed_property_name"
                {
                    pending.push(Step::Visit(name));
                }
                continue;
            }
            pending.push(Step::Visit(child));
        }
        pending[start..].reverse();
    }
    calls
}

fn resolve_ts_callee(
    mut node: tree_sitter::Node,
    source: &str,
    imports: &[TsImport],
    enclosing_class: Option<&str>,
    call_bindings: &TsCallBindings,
) -> String {
    while node.kind() == "call_expression" {
        let Some(func) = node.child_by_field_name("function") else {
            return String::new();
        };
        node = func;
    }
    match node.kind() {
        "identifier" => {
            let name = node_text(node, source);
            if call_bindings.shadowed.contains(&node.start_byte()) {
                return String::new();
            }
            if let Some(target) = call_bindings.aliases.get(&node.start_byte()) {
                return target.clone();
            }
            // Try import resolution
            for imp in imports {
                if imp.local_name.as_deref() == Some(name) {
                    return format!(
                        "{}.{}",
                        imp.source_path,
                        imp.original_name.as_deref().unwrap_or(name)
                    );
                }
            }
            name.to_string()
        }
        "member_expression" => {
            let obj = node
                .child_by_field_name("object")
                .map(|n| node_text(n, source).trim().to_string());
            let prop = node
                .child_by_field_name("property")
                .map(|n| node_text(n, source).trim().to_string());
            match (obj, prop) {
                (Some(o), Some(p)) => {
                    // `this.x()` / `super.x()` are calls to the enclosing class's
                    // own method, which we can resolve exactly to `Class.x`.
                    if (o == "this" || o == "super")
                        && let Some(cls) = enclosing_class
                    {
                        return format!("{}.{}", cls, p);
                    }
                    for imp in imports {
                        if imp.local_name.as_deref() == Some(o.as_str()) {
                            if let Some(orig) = &imp.original_name
                                && orig != &p
                            {
                                return format!("{}.{}.{}", imp.source_path, orig, p);
                            }
                            return format!("{}.{}", imp.source_path, p);
                        }
                    }
                    // Could be a method on a local class instance
                    format!("{}.{}", o, p)
                }
                (Some(o), None) => o,
                (None, Some(p)) => p,
                _ => node_text(node, source).trim().to_string(),
            }
        }
        _ => node_text(node, source).trim().to_string(),
    }
}

fn is_ts_std_noise(name: &str) -> bool {
    matches!(
        name,
        "console.log"
            | "console.error"
            | "console.warn"
            | "console.info"
            | "console.debug"
            | "console.assert"
            | "console.trace"
            | "Math.abs"
            | "Math.floor"
            | "Math.ceil"
            | "Math.round"
            | "Math.random"
            | "Math.max"
            | "Math.min"
            | "Math.pow"
            | "Math.sqrt"
            | "Array.from"
            | "Array.isArray"
            | "Array.of"
            | "Object.keys"
            | "Object.values"
            | "Object.entries"
            | "Object.assign"
            | "JSON.parse"
            | "JSON.stringify"
            | "setTimeout"
            | "setInterval"
            | "clearTimeout"
            | "clearInterval"
            | "parseInt"
            | "parseFloat"
            | "isNaN"
            | "isFinite"
            | "String.prototype.trim"
            | "String.prototype.split"
            | "String.prototype.slice"
            | "toString"
            | "valueOf"
            | "hasOwnProperty"
            | "require"
            | "module.exports"
            | "exports"
            | "process.exit"
            | "process.nextTick"
            | "Buffer.from"
            | "Buffer.alloc"
            | "Buffer.allocUnsafe"
            | "Date.now"
            | "Date.parse"
    )
}

fn node_text<'a>(node: tree_sitter::Node<'a>, source: &'a str) -> &'a str {
    &source[node.start_byte()..node.end_byte()]
}

fn node_to_span<'a>(node: tree_sitter::Node<'a>, path: &Path) -> aden_core::SourceSpan {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_union_keeps_export_and_following_calls_on_a_worker_stack() {
        let source = format!(
            "export type Action = {} 'last';\nexport function run() {{ outer(inner(), next()); }}",
            "'action' | ".repeat(20_000)
        );
        let docs = TypeScriptResolver::new()
            .extract_documents(&source, Path::new("src/generated.ts"))
            .unwrap();
        assert_eq!(docs.len(), 2);
        assert!(docs[0].anchor.ends_with("#Action"));
        assert!(docs[1].anchor.ends_with("#run"));
        assert!(docs[1].blocks.iter().any(|block| matches!(
            block, Block::Listing { code, .. }
            if code == "edge::calls[inner]\nedge::calls[next]\nedge::calls[outer]"
        )));
    }

    fn emitted_edges(source: &str) -> Vec<String> {
        TypeScriptResolver::new()
            .extract_documents(source, Path::new("src/caller.ts"))
            .unwrap()
            .into_iter()
            .flat_map(|doc| doc.blocks)
            .filter_map(|block| match block {
                Block::Listing { code, .. } => Some(code),
                _ => None,
            })
            .flat_map(|code| code.lines().map(str::to_owned).collect::<Vec<_>>())
            .collect()
    }

    #[test]
    fn es_imports_keep_exported_names_and_member_qualifiers() {
        let edges = emitted_edges(
            r#"
            import { make as makeUser, User as U, Admin } from './user.js';
            import { Method } from './method';
            import * as helpers from './helpers';
            import Default from './default';
            function run() {
                makeUser();
                U.make();
                Admin.make();
                Method.Method();
                helpers.make();
                Default.make();
            }
            "#,
        );
        let calls: Vec<_> = edges
            .iter()
            .filter(|edge| edge.starts_with("edge::calls["))
            .map(String::as_str)
            .collect();
        assert_eq!(
            calls,
            [
                "edge::calls[./user.js.make]",
                "edge::calls[./user.js.User.make]",
                "edge::calls[./user.js.Admin.make]",
                "edge::calls[./method.Method]",
                "edge::calls[./helpers.make]",
                "edge::calls[./default.make]",
            ]
        );
    }

    #[test]
    fn require_bindings_and_side_effects_emit_imports() {
        let edges = emitted_edges(
            r#"
            const lib = require('./lib'), unused = require('./unused');
            var { decode, encode: pack, 'Factory': F } = require("./codec");
            export const helpers = require('./helpers');
            require('./setup');
            const dynamic = require(moduleName);
            const other = client.require('./other');
            function run() {
                lib.make();
                decode();
                pack();
                F.make();
                helpers.make();
                dynamic.make();
                other.make();
                require('./setup');
            }
            "#,
        );
        let imports: Vec<_> = edges
            .iter()
            .filter(|edge| edge.starts_with("edge::imports["))
            .map(String::as_str)
            .collect();
        assert_eq!(
            imports,
            [
                "edge::imports[./lib]",
                "edge::imports[./unused]",
                "edge::imports[./codec]",
                "edge::imports[./helpers]",
                "edge::imports[./setup]",
            ]
        );
        let calls: Vec<_> = edges
            .iter()
            .filter(|edge| edge.starts_with("edge::calls["))
            .map(String::as_str)
            .collect();
        assert_eq!(
            calls,
            [
                "edge::calls[./lib.make]",
                "edge::calls[./codec.decode]",
                "edge::calls[./codec.encode]",
                "edge::calls[./codec.Factory.make]",
                "edge::calls[./helpers.make]",
                "edge::calls[dynamic.make]",
                "edge::calls[other.make]",
            ]
        );
    }
}
