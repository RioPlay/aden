// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later
//!
//! Deep Python resolver — full import + call-site analysis.
//!
//! Handles:
//!   • `import foo`, `from foo import bar`, relative imports
//!   • Intra-file and cross-module call resolution (best-effort)
//!   • Emits `edge::calls[]` macros for graph ingestion

use crate::extractor::{
    CodeSource, LanguageExtractor, infer_project_name_and_root, make_anchor, project_relative_file,
};
use crate::shadowing::python_shadowed_calls;
use crate::tree_sitter_common::node_to_span;
use aden_core::{Block, Document, NodeType, Parameter, Result};
use std::collections::HashSet;
use std::path::Path;

/// Deep Python extractor.
pub struct PythonResolver;

impl Default for PythonResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl PythonResolver {
    pub fn new() -> Self {
        Self
    }
}

impl LanguageExtractor for PythonResolver {
    fn language_id(&self) -> &'static str {
        "python"
    }

    fn file_extensions(&self) -> &'static [&'static str] {
        &["py"]
    }

    fn extract_documents(&self, source: &str, path: &Path) -> Result<Vec<Document>> {
        let language = crate::get_ts_language("python")
            .map_err(|e| aden_core::Error::Parse(format!("language-pack: {}", e)))?;
        let tree = crate::tree_sitter_common::parse_with_ts_language(&language, source)
            .map_err(|e| aden_core::Error::Parse(e.to_string()))?
            .ok_or_else(|| aden_core::Error::Parse("tree-sitter returned None".to_string()))?;

        let (proj_name, project_root) = infer_project_name_and_root(path);
        let raw_rel = project_relative_file(path, &project_root);
        // Gap 7: __init__.py represents its parent package directory.
        let file_name_owned = apply_module_entry_mapping_python(&raw_rel);
        let file_name = file_name_owned.as_str();

        // Phase 1: collect local symbols + imports.
        let mut ctx = ExtractionContext {
            symbols: Vec::new(),
            imports: Vec::new(),
            shadowed_calls: HashSet::new(),
        };
        collect_module_items(tree.root_node(), source, &mut ctx, "");
        ctx.shadowed_calls = python_shadowed_calls(tree.root_node(), source, |name| {
            ctx.imports.iter().any(|import| import.local_name == name)
        });

        // Phase 2: emit Documents with call-site resolution.
        let mut docs = Vec::new();
        let file_source = CodeSource::new(source, path);
        for sym in &ctx.symbols {
            if let Some(doc) =
                emit_symbol_document(sym, source, &file_source, &ctx, &proj_name, file_name)
            {
                docs.push(doc);
            }
        }

        // Phase 3: emit a file-level Module document carrying edge::imports for
        // each import statement found at module scope.
        //
        // Target-string form:
        //   `import os`                        → `os`
        //   `import os.path`                   → `os.path`
        //   `from collections import OrderedDict` → `collections.OrderedDict`
        //   `from . import x`                  → `.x`
        if !ctx.imports.is_empty() {
            let mut import_edges: Vec<String> = Vec::new();
            for imp in &ctx.imports {
                let target = match &imp.original_name {
                    Some(name) => {
                        if imp.module_path.is_empty() || imp.module_path == "." {
                            format!(".{}", name)
                        } else {
                            format!("{}.{}", imp.module_path, name)
                        }
                    }
                    None => imp.module_path.clone(),
                };
                if !target.is_empty() && !import_edges.contains(&format!("edge::imports[{target}]"))
                {
                    import_edges.push(format!("edge::imports[{target}]"));
                }
            }
            if !import_edges.is_empty() {
                let file_anchor = make_anchor(&proj_name, file_name, "");
                let file_doc = Document {
                    anchor: file_anchor,
                    node_type: NodeType::Module,
                    attributes: Default::default(),
                    blocks: vec![Block::Listing {
                        language: None,
                        code: import_edges.join("\n"),
                    }],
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

/// Information about a single local symbol.
#[derive(Debug)]
struct SymbolInfo<'a> {
    name: String,
    qualified_name: String,
    kind: NodeType,
    node: tree_sitter::Node<'a>,
    params: Vec<Parameter>,
    /// Return-type annotation text, when present (`def f() -> T`).
    return_type: Option<String>,
    /// Extra type strings to feed `edge::uses` — e.g. the right-hand side of a
    /// `type X = ...` alias, which has no params/return to carry the reference.
    extra_type_strings: Vec<String>,
    doc_comment: Option<String>,
    is_async: bool,
}

/// An import binding: the local name maps to a (module_path, original_name) pair.
#[derive(Debug)]
struct ImportBinding {
    local_name: String,
    module_path: String,
    original_name: Option<String>, // Some for `from x import y`, None for `import x`
}

struct ExtractionContext<'a> {
    symbols: Vec<SymbolInfo<'a>>,
    imports: Vec<ImportBinding>,
    /// Start bytes of callees that name a local value instead of a function.
    shadowed_calls: HashSet<usize>,
}

/// Walk a module-level AST and populate symbols + imports.
fn collect_module_items<'a>(
    node: tree_sitter::Node<'a>,
    source: &str,
    ctx: &mut ExtractionContext<'a>,
    prefix: &str,
) {
    if !node.is_named() {
        return;
    }
    match node.kind() {
        "function_definition" | "async_function_definition" => {
            // `prefix` is the enclosing scope (the class name for a method), so a
            // method's qualified_name becomes `Class.method` and two same-named
            // methods in different classes no longer collapse to one anchor.
            let sym = extract_function_symbol(node, source, prefix);
            ctx.symbols.push(sym);
        }
        "class_definition" => {
            let sym = extract_class_symbol(node, source);
            ctx.symbols.push(sym);
        }
        "type_alias_statement" => {
            // PEP 695 `type X = ...` — a named type. (Enum/TypedDict classes
            // are already handled as `class_definition` → NodeType::Type.)
            if let Some(sym) = extract_type_alias_symbol(node, source) {
                ctx.symbols.push(sym);
            }
        }
        "import_statement" => {
            extract_import_statement(node, source, ctx);
        }
        "import_from_statement" => {
            extract_import_from_statement(node, source, ctx);
        }
        "expression_statement" => {
            // Could be a @decorator applied to a class/function; skip for now.
        }
        _ => {}
    }

    // Members of a class are qualified by the class name (compounded for nested
    // classes); every other node keeps the current prefix. Recurse into children
    // (functions/classes handled above, but we still catch nested siblings).
    let child_prefix: String = if node.kind() == "class_definition" {
        node.child_by_field_name("name")
            .map(|n| {
                let c = node_text(n, source);
                if prefix.is_empty() {
                    c.to_string()
                } else {
                    format!("{prefix}.{c}")
                }
            })
            .unwrap_or_else(|| prefix.to_string())
    } else {
        prefix.to_string()
    };
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_module_items(child, source, ctx, &child_prefix);
    }
}

fn extract_function_symbol<'a>(
    node: tree_sitter::Node<'a>,
    source: &str,
    prefix: &str,
) -> SymbolInfo<'a> {
    let is_async = node.kind() == "async_function_definition";
    let name_node = node.child_by_field_name("name");
    let name = name_node
        .map(|n| node_text(n, source).to_string())
        .unwrap_or_else(|| "<anon>".to_string());
    let qualified = if prefix.is_empty() {
        name.clone()
    } else {
        format!("{}.{}", prefix, name)
    };

    let mut params = Vec::new();
    if let Some(params_node) = node.child_by_field_name("parameters") {
        let mut pc = params_node.walk();
        for param in params_node.children(&mut pc) {
            if param.kind() == "identifier" {
                params.push(Parameter {
                    name: node_text(param, source).to_string(),
                    ty: "Unknown".to_string(),
                    default_value: None,
                });
            } else if param.kind() == "typed_parameter" {
                // `typed_parameter` has no `name` field; the parameter name is a
                // bare `identifier` child, and the annotation lives in `type`.
                let p_name = param
                    .named_child(0)
                    .filter(|n| n.kind() == "identifier")
                    .map(|n| node_text(n, source).to_string())
                    .unwrap_or_else(|| node_text(param, source).to_string());
                let p_ty = param
                    .child_by_field_name("type")
                    .map(|n| node_text(n, source).to_string())
                    .unwrap_or_else(|| "Unknown".to_string());
                params.push(Parameter {
                    name: p_name,
                    ty: p_ty,
                    default_value: None,
                });
            }
        }
    }

    // `def f(...) -> T` — annotation lives in the `return_type` field.
    let return_type = node
        .child_by_field_name("return_type")
        .map(|n| node_text(n, source).to_string());

    let doc_comment = extract_preceding_docstring(node, source);

    SymbolInfo {
        name,
        qualified_name: qualified,
        kind: NodeType::Function,
        node,
        params,
        return_type,
        extra_type_strings: Vec::new(),
        doc_comment,
        is_async,
    }
}

/// Extract a PEP 695 `type X = ...` alias as a `NodeType::Type` symbol. The
/// right-hand side is captured so the types it references become `edge::uses`.
fn extract_type_alias_symbol<'a>(
    node: tree_sitter::Node<'a>,
    source: &str,
) -> Option<SymbolInfo<'a>> {
    // `type_alias_statement` fields: `left` (the alias name), `right` (value).
    let left = node.child_by_field_name("left")?;
    let name = node_text(left, source).trim().to_string();
    let value = node
        .child_by_field_name("right")
        .map(|n| node_text(n, source).to_string());

    let doc_comment = extract_preceding_docstring(node, source);

    Some(SymbolInfo {
        name: name.clone(),
        qualified_name: name,
        kind: NodeType::Type,
        node,
        params: Vec::new(),
        return_type: None,
        extra_type_strings: value.into_iter().collect(),
        doc_comment,
        is_async: false,
    })
}

fn extract_class_symbol<'a>(node: tree_sitter::Node<'a>, source: &str) -> SymbolInfo<'a> {
    let name_node = node.child_by_field_name("name");
    let name = name_node
        .map(|n| node_text(n, source).to_string())
        .unwrap_or_else(|| "<anon>".to_string());

    // Collect methods in the body
    let mut params = Vec::new();
    if let Some(body) = node.child_by_field_name("body") {
        let mut cursor = body.walk();
        for child in body.children(&mut cursor) {
            if child.kind() == "function_definition" || child.kind() == "async_function_definition"
            {
                let method = extract_function_symbol(child, source, &name);
                params.push(Parameter {
                    name: method.qualified_name.clone(),
                    ty: format!("{:?}", method.kind),
                    default_value: None,
                });
            }
        }
    }

    let doc_comment = extract_preceding_docstring(node, source);

    SymbolInfo {
        name: name.clone(),
        qualified_name: name,
        kind: NodeType::Type,
        node,
        params,
        return_type: None,
        extra_type_strings: Vec::new(),
        doc_comment,
        is_async: false,
    }
}

/// Parse `import foo` and `import foo.bar`.
fn extract_import_statement<'a>(
    node: tree_sitter::Node<'a>,
    source: &str,
    ctx: &mut ExtractionContext<'a>,
) {
    if let Some(dotted) = node.child_by_field_name("name") {
        let path = node_text(dotted, source).to_string();
        // `import foo.bar as baz`  →  alias is "baz"
        let alias = find_alias(node, source);
        let local = alias
            .as_deref()
            .unwrap_or_else(|| path.split('.').next().unwrap_or(&path));
        ctx.imports.push(ImportBinding {
            local_name: local.to_string(),
            module_path: path,
            original_name: None,
        });
    }
}

/// Parse `from foo import bar`, `from foo import bar as baz`, `from . import x`.
fn extract_import_from_statement<'a>(
    node: tree_sitter::Node<'a>,
    source: &str,
    ctx: &mut ExtractionContext<'a>,
) {
    let module_path = if let Some(module_node) = node.child_by_field_name("module_name") {
        node_text(module_node, source).to_string()
    } else {
        // relative import: from . import x
        let mut rel_parts = Vec::new();
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "relative_import" {
                let text = node_text(child, source);
                let dots = text.chars().filter(|c| *c == '.').count();
                rel_parts.push(".".repeat(dots));
            }
        }
        rel_parts.join("")
    };

    let mut cursor = node.walk();
    for child in node.children_by_field_name("name", &mut cursor) {
        let (name, alias) = if child.kind() == "aliased_import" {
            let Some(name) = child.child_by_field_name("name") else {
                continue;
            };
            (name, child.child_by_field_name("alias"))
        } else {
            (child, None)
        };
        let original_name = node_text(name, source);
        let local_name = alias
            .map(|alias| node_text(alias, source))
            .unwrap_or_else(|| original_name.split('.').next().unwrap_or(original_name));
        ctx.imports.push(ImportBinding {
            local_name: local_name.to_string(),
            module_path: module_path.clone(),
            original_name: Some(original_name.to_string()),
        });
    }
}

/// Read explicit re-exports whose names have no other static module bindings.
/// A wildcard import makes the initializer opaque because it can rebind any name.
/// Runtime mutations from imported helpers are outside this static analysis.
/// Direct access to the current module through sys.modules is opaque, as are calls
/// named like namespace builtins, including qualified calls and calls with arguments.
/// General control flow, including top-level try blocks and type-checking else blocks, is opaque.
pub fn static_package_reexports(source: &str) -> Result<Vec<(String, String)>> {
    // Re-exports can only originate from an `import` statement; skip tree-sitter
    // setup for empty or comment-only package initializers.
    if !source.contains("import") {
        return Ok(Vec::new());
    }
    let language =
        crate::get_ts_language("python").map_err(|e| aden_core::Error::Parse(e.to_string()))?;
    let Some(tree) = crate::tree_sitter_common::parse_with_ts_language(&language, source)
        .map_err(|e| aden_core::Error::Parse(e.to_string()))?
    else {
        return Ok(Vec::new());
    };
    let root = tree.root_node();
    let mut cursor = root.walk();
    let mut other_bindings = HashSet::new();
    if !scan_initializer_mutations(root, source, &mut other_bindings) {
        return Ok(Vec::new());
    }
    let mut ctx = ExtractionContext {
        symbols: Vec::new(),
        imports: Vec::new(),
        shadowed_calls: HashSet::new(),
    };
    let mut statements: Vec<_> = root
        .named_children(&mut cursor)
        .map(|node| (node, true))
        .collect();
    while let Some((statement, unconditional)) = statements.pop() {
        let statement = if statement.kind() == "expression_statement" {
            statement.named_child(0).unwrap_or(statement)
        } else {
            statement
        };
        let kind = statement.kind();
        if kind == "import_from_statement"
            && statement
                .named_children(&mut statement.walk())
                .any(|node| node.kind() == "wildcard_import")
        {
            return Ok(Vec::new());
        }
        match kind {
            "import_from_statement" if unconditional => {
                extract_import_from_statement(statement, source, &mut ctx);
            }
            "future_import_statement" | "import_statement" | "import_from_statement" => {
                let mut cursor = statement.walk();
                for imported in statement.children_by_field_name("name", &mut cursor) {
                    let binding = if imported.kind() == "aliased_import" {
                        imported
                            .child_by_field_name("alias")
                            .map(|name| node_text(name, source))
                    } else {
                        node_text(imported, source).split('.').next()
                    };
                    other_bindings.extend(binding);
                }
            }
            "comment" => {}
            "string" if plain_string(statement) => {}
            "call" => {}
            "if_statement"
                if statement
                    .child_by_field_name("condition")
                    .is_some_and(|condition| {
                        matches!(
                            node_text(condition, source),
                            "TYPE_CHECKING" | "typing.TYPE_CHECKING"
                        )
                    })
                    && statement.child_by_field_name("alternative").is_none() =>
            {
                let Some(block) = statement.child_by_field_name("consequence") else {
                    return Ok(Vec::new());
                };
                statements.extend(
                    block
                        .named_children(&mut block.walk())
                        .map(|node| (node, false)),
                );
            }
            "assignment" | "augmented_assignment" => {
                let mut assignment = statement;
                loop {
                    let Some(left) = assignment.child_by_field_name("left") else {
                        return Ok(Vec::new());
                    };
                    if !add_assignment_bindings(left, source, &mut other_bindings) {
                        return Ok(Vec::new());
                    }
                    let Some(next) = assignment
                        .child_by_field_name("right")
                        .filter(|right| right.kind() == "assignment")
                    else {
                        break;
                    };
                    assignment = next;
                }
            }
            "function_definition" | "class_definition" | "decorated_definition" => {
                let definition = statement
                    .child_by_field_name("definition")
                    .unwrap_or(statement);
                let Some(name) = definition.child_by_field_name("name") else {
                    return Ok(Vec::new());
                };
                if node_text(name, source) == "__getattr__" {
                    return Ok(Vec::new());
                }
                other_bindings.insert(node_text(name, source));
            }
            _ => return Ok(Vec::new()),
        }
    }
    ctx.imports
        .sort_unstable_by(|a, b| a.local_name.cmp(&b.local_name));
    Ok(ctx
        .imports
        .chunk_by(|a, b| a.local_name == b.local_name)
        .filter_map(|bindings| {
            let unique = unique_import(bindings, &bindings[0].local_name).ok()??;
            if other_bindings.contains(unique.local_name.as_str()) {
                return None;
            }
            let original = unique.original_name.as_deref()?;
            Some((
                unique.local_name.clone(),
                import_target(&unique.module_path, original),
            ))
        })
        .collect())
}

fn add_assignment_bindings<'a>(
    target: tree_sitter::Node<'a>,
    source: &'a str,
    bindings: &mut HashSet<&'a str>,
) -> bool {
    let mut pending = vec![target];
    while let Some(node) = pending.pop() {
        match node.kind() {
            "identifier" => {
                bindings.insert(node_text(node, source));
            }
            "pattern_list" | "tuple_pattern" | "list_pattern" | "list_splat_pattern" => {
                pending.extend(node.named_children(&mut node.walk()));
            }
            "comment" => {}
            _ => return false,
        }
    }
    true
}

/// Find bindings and opaque namespace access even inside an expression or nested definition.
fn scan_initializer_mutations<'a>(
    root: tree_sitter::Node<'a>,
    source: &'a str,
    bindings: &mut HashSet<&'a str>,
) -> bool {
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        match node.kind() {
            "global_statement" => bindings.extend(
                node.named_children(&mut node.walk())
                    .filter(|name| name.kind() == "identifier")
                    .map(|name| node_text(name, source)),
            ),
            "named_expression" => {
                let Some(name) = node.child_by_field_name("name") else {
                    return false;
                };
                bindings.insert(node_text(name, source));
            }
            "subscript" if accesses_current_module(node, source) => return false,
            "call" => {
                if let Some(function) = node.child_by_field_name("function") {
                    let callee = function
                        .child_by_field_name("attribute")
                        .unwrap_or(function);
                    if matches!(
                        node_text(callee, source),
                        "globals" | "vars" | "locals" | "setattr" | "delattr" | "exec" | "eval"
                    ) {
                        return false;
                    }
                }
            }
            _ => {}
        }
        pending.extend(node.named_children(&mut node.walk()));
    }
    true
}

fn accesses_current_module(node: tree_sitter::Node<'_>, source: &str) -> bool {
    let Some(value) = node
        .child_by_field_name("value")
        .filter(|value| value.kind() == "attribute")
    else {
        return false;
    };
    value
        .child_by_field_name("object")
        .is_some_and(|object| node_text(object, source) == "sys")
        && value
            .child_by_field_name("attribute")
            .is_some_and(|name| node_text(name, source) == "modules")
        && node
            .child_by_field_name("subscript")
            .is_some_and(|key| node_text(key, source) == "__name__")
}

fn plain_string(node: tree_sitter::Node<'_>) -> bool {
    node.kind() == "string"
        && node
            .named_children(&mut node.walk())
            .all(|part| part.kind() != "interpolation")
}

/// Read a single literal default package directory from a top-level setup() call.
pub fn static_setup_package_root(source: &str) -> Result<Option<String>> {
    let language =
        crate::get_ts_language("python").map_err(|e| aden_core::Error::Parse(e.to_string()))?;
    let Some(tree) = crate::tree_sitter_common::parse_with_ts_language(&language, source)
        .map_err(|e| aden_core::Error::Parse(e.to_string()))?
        .filter(|tree| !tree.root_node().has_error())
    else {
        return Ok(None);
    };
    let root = tree.root_node();
    let mut cursor = root.walk();
    let mut setups = root.named_children(&mut cursor).filter_map(|statement| {
        let call = if statement.kind() == "expression_statement" {
            statement.named_child(0)?
        } else {
            statement
        };
        if call.kind() != "call" {
            return None;
        }
        let function = node_text(call.child_by_field_name("function")?, source);
        matches!(function, "setup" | "setuptools.setup")
            .then(|| call.child_by_field_name("arguments"))
            .flatten()
    });
    let Some(arguments) = setups.next().filter(|_| setups.next().is_none()) else {
        return Ok(None);
    };
    let mut cursor = arguments.walk();
    let mut mappings = arguments
        .named_children(&mut cursor)
        .filter_map(|argument| {
            let name = argument.child_by_field_name("name")?;
            (argument.kind() == "keyword_argument" && node_text(name, source) == "package_dir")
                .then(|| argument.child_by_field_name("value"))
                .flatten()
        });
    let Some(mapping) = mappings
        .next()
        .filter(|mapping| mapping.kind() == "dictionary" && mappings.next().is_none())
    else {
        return Ok(None);
    };
    let mut cursor = mapping.walk();
    let mut pairs = mapping
        .named_children(&mut cursor)
        .filter(|node| node.kind() != "comment");
    let Some(pair) = pairs.next().filter(|_| pairs.next().is_none()) else {
        return Ok(None);
    };
    let key = pair
        .child_by_field_name("key")
        .map(|key| node_text(key, source));
    if !matches!(key, Some("''" | "\"\"")) {
        return Ok(None);
    }
    let Some(value) = pair
        .child_by_field_name("value")
        .filter(|value| value.kind() == "string")
    else {
        return Ok(None);
    };
    let literal = node_text(value, source);
    let path = literal
        .strip_prefix('\'')
        .and_then(|value| value.strip_suffix('\''))
        .or_else(|| {
            literal
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
        });
    Ok(path
        .filter(|path| !path.contains(['\'', '"', '\\', '\n', '\r']))
        .map(str::to_owned))
}

#[derive(Debug, PartialEq, Eq)]
struct ConflictingImports;

/// Identical imports agree across scopes and branches. Different targets remain ambiguous.
fn unique_import<'a>(
    imports: &'a [ImportBinding],
    name: &str,
) -> std::result::Result<Option<&'a ImportBinding>, ConflictingImports> {
    let mut matches = imports.iter().filter(|binding| binding.local_name == name);
    let Some(first) = matches.next() else {
        return Ok(None);
    };
    if matches.any(|other| {
        other.module_path != first.module_path || other.original_name != first.original_name
    }) {
        return Err(ConflictingImports);
    }
    Ok(Some(first))
}

fn import_target(module: &str, original: &str) -> String {
    let separator = if module.ends_with('.') { "" } else { "." };
    format!("{module}{separator}{original}")
}

fn find_alias(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "identifier" {
            return Some(node_text(child, source).to_string());
        }
    }
    None
}

/// Emit a Document for a symbol, including resolved call sites.
fn emit_symbol_document<'a>(
    sym: &SymbolInfo<'a>,
    source: &str,
    file_source: &CodeSource<'_>,
    ctx: &ExtractionContext<'a>,
    proj_name: &str,
    file_name: &str,
) -> Option<Document> {
    // Anchor on the QUALIFIED name (`Class.method`), not the bare name, so two
    // methods named the same in different classes of one file (e.g. two
    // `__init__`) get distinct anchors instead of collapsing — the second
    // silently overwrote the first in the store (data loss). Top-level functions
    // have `qualified_name == name`, so their anchors are unchanged.
    let anchor = make_anchor(proj_name, file_name, &sym.qualified_name);
    let span = node_to_span(sym.node, file_source.path);
    let attrs = file_source.attributes(&format!("{:?}", sym.kind).to_lowercase(), &span);
    let mut blocks = Vec::new();

    let mut ancestor = sym.node.parent();
    while let Some(node) = ancestor {
        if let Some(owner) = ctx.symbols.iter().find(|candidate| candidate.node == node) {
            blocks.push(Block::Listing {
                language: None,
                code: format!("edge::member_of[{}]", owner.qualified_name),
            });
            break;
        }
        ancestor = node.parent();
    }

    if let Some(ref doc) = sym.doc_comment {
        blocks.push(Block::Paragraph(doc.clone()));
    }

    // Signature table
    let mut sig_rows = Vec::new();
    for p in &sym.params {
        // Key already carries the param name; value is just the type.
        // Python is frequently untyped — omit the type rather than emitting "Unknown".
        let ty = if p.ty.is_empty() || p.ty == "Unknown" {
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

    // Implements edges for class definitions.
    //
    // Python has no syntactic interface/class distinction, so ALL plain identifier
    // bases are treated uniformly as `edge::implements[Base]`. This is the same
    // semantic treatment as TypeScript/Java — the linker will promote or demote the
    // edge when the target symbol's NodeType is known.
    //
    // `class Foo(Bar, Baz, metaclass=Meta)` → field "superclasses" (argument_list)
    //   → identifier children → emit edge::implements[Bar], edge::implements[Baz].
    //   keyword_argument children (e.g. `metaclass=Meta`) are skipped.
    //   `object` is skipped — it is Python's universal implicit base and carries
    //   no meaningful graph edge.
    if sym.kind == NodeType::Type {
        let mut implements_targets: Vec<String> = Vec::new();
        if let Some(superclasses) = sym.node.child_by_field_name("superclasses") {
            let mut cursor = superclasses.walk();
            for child in superclasses.children(&mut cursor) {
                if child.kind() == "identifier" {
                    let name = node_text(child, source);
                    if name != "object" {
                        implements_targets.push(name.to_string());
                    }
                }
                // keyword_argument (e.g. metaclass=Meta) is intentionally skipped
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
    }

    // Resolve call sites inside the symbol body
    // Function defaults/decorators execute in the defining scope, not when
    // this function is called. A class retains its initialization statements.
    let call_root = if sym.kind == NodeType::Function {
        sym.node.child_by_field_name("body").unwrap_or(sym.node)
    } else {
        sym.node
    };
    let calls = resolve_call_sites(call_root, source, ctx);
    if !calls.is_empty() {
        let call_rows: Vec<Vec<String>> = calls
            .iter()
            .map(|c| {
                let callee = c.callee.strip_prefix("py-import:").unwrap_or(&c.callee);
                vec![callee.to_string(), c.line.to_string()]
            })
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

    // Type-usage edges: types named in the signature (param/return annotations)
    // and in a type-alias's right-hand side are `Used`, so a type that is used
    // but never "called" is not a false dead-code candidate. Class symbols reuse
    // `params` to carry method names (not types), so only Functions draw on
    // `params`/`return_type`; `extra_type_strings` (the type-alias RHS) always
    // counts. Only names matching a stored symbol actually become edges.
    {
        let mut type_uses: Vec<String> = Vec::new();
        if sym.kind == NodeType::Function {
            for p in &sym.params {
                for t in crate::tree_sitter_common::extract_type_idents(&p.ty) {
                    if !type_uses.contains(&t) {
                        type_uses.push(t);
                    }
                }
            }
            if let Some(ref rt) = sym.return_type {
                for t in crate::tree_sitter_common::extract_type_idents(rt) {
                    if !type_uses.contains(&t) {
                        type_uses.push(t);
                    }
                }
            }
        }
        for s in &sym.extra_type_strings {
            for t in crate::tree_sitter_common::extract_type_idents(s) {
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

/// A resolved call site.
struct CallSite {
    callee: String,
    line: usize,
}

/// Recursively find call expressions and attempt to resolve them.
fn resolve_call_sites<'a>(
    node: tree_sitter::Node<'a>,
    source: &str,
    ctx: &ExtractionContext<'a>,
) -> Vec<CallSite> {
    let mut calls = Vec::new();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if matches!(
            child.kind(),
            "function_definition" | "async_function_definition" | "class_definition"
        ) {
            // Nested definitions own their bodies. Keep definition-time
            // expressions (defaults, bases, annotations) in this scope.
            let body = child.child_by_field_name("body");
            let mut definition_cursor = child.walk();
            for expression in child.children(&mut definition_cursor) {
                if Some(expression) != body {
                    calls.extend(resolve_call_sites(expression, source, ctx));
                }
            }
        } else {
            calls.extend(resolve_call_sites(child, source, ctx));
        }
    }

    if node.kind() == "call"
        && let Some(func) = node.child_by_field_name("function")
    {
        let callee = resolve_callee(func, source, ctx);
        if !callee.is_empty() && callee.len() >= 3 && !is_std_noise(&callee) {
            let line = func.start_position().row + 1;
            calls.push(CallSite { callee, line });
        }
    }
    calls
}

fn resolve_callee<'a>(
    node: tree_sitter::Node<'a>,
    source: &str,
    ctx: &ExtractionContext<'a>,
) -> String {
    match node.kind() {
        "identifier" => {
            if ctx.shadowed_calls.contains(&node.start_byte()) {
                return String::new();
            }
            let name = node_text(node, source).trim().to_string();
            let Ok(import) = unique_import(&ctx.imports, &name) else {
                return String::new();
            };
            if let Some(imp) = import {
                if let Some(original) = &imp.original_name {
                    return format!("py-import:{}", import_target(&imp.module_path, original));
                }
                return format!(
                    "{}.{}",
                    imp.module_path,
                    imp.original_name.as_ref().unwrap_or(&imp.local_name)
                );
            }
            // Local symbol?
            if ctx.symbols.iter().any(|s| s.name == name) {
                return name;
            }
            name
        }
        "attribute" => {
            // e.g. `module.func` → try to resolve module prefix
            let obj = node
                .child_by_field_name("object")
                .map(|n| node_text(n, source).trim().to_string());
            let attr = node
                .child_by_field_name("attribute")
                .map(|n| node_text(n, source).trim().to_string());
            match (obj, attr) {
                (Some(o), Some(a)) => {
                    for imp in &ctx.imports {
                        if imp.local_name == o {
                            return format!("{}.{}", imp.module_path, a);
                        }
                    }
                    format!("{}.{}", o, a)
                }
                _ => node_text(node, source).trim().to_string(),
            }
        }
        "call" => resolve_callee(
            node.child_by_field_name("function").unwrap_or(node),
            source,
            ctx,
        ),
        _ => node_text(node, source).trim().to_string(),
    }
}

/// Standard-library and common utility functions to skip.
fn is_std_noise(name: &str) -> bool {
    matches!(
        name,
        "print"
            | "len"
            | "range"
            | "str"
            | "int"
            | "float"
            | "list"
            | "dict"
            | "set"
            | "tuple"
            | "map"
            | "filter"
            | "sorted"
            | "sum"
            | "min"
            | "max"
            | "isinstance"
            | "hasattr"
            | "getattr"
            | "setattr"
            | "delattr"
            | "open"
            | "read"
            | "write"
            | "close"
            | "join"
            | "split"
            | "strip"
            | "append"
            | "extend"
            | "insert"
            | "remove"
            | "pop"
            | "clear"
            | "keys"
            | "values"
            | "items"
            | "get"
            | "update"
            | "add"
            | "discard"
            | "copy"
            | "deepcopy"
            | "clone"
            | "format"
            | "repr"
            | "ascii"
            | "ord"
            | "chr"
            | "bin"
            | "hex"
            | "oct"
            | "abs"
            | "round"
            | "pow"
            | "divmod"
            | "complex"
            | "bool"
            | "enumerate"
            | "zip"
            | "reversed"
            | "iter"
            | "next"
            | "any"
            | "all"
            | "bytes"
            | "bytearray"
            | "memoryview"
            | "super"
            | "self"
            | "cls"
    )
}

fn extract_preceding_docstring<'a>(node: tree_sitter::Node<'a>, source: &str) -> Option<String> {
    // In Python, docstrings are the first string literal in a function/class body.
    //
    // Depending on the tree-sitter-python grammar version, a bare triple-quoted
    // string statement may be represented as:
    //   • `block > expression_statement > string`  (older grammars / full parse)
    //   • `block > string`                         (some grammar versions)
    //
    // We check both: look at the first named child of the body. If it is a
    // `string`, return its text. If it is an `expression_statement`, recurse into
    // its children to find a `string`.
    let body = node.child_by_field_name("body")?;
    let mut cursor = body.walk();
    // Iterate named children only so anonymous punctuation/newlines are skipped.
    let first = body.named_children(&mut cursor).next()?;
    match first.kind() {
        "string" => {
            let text = node_text(first, source).trim();
            if text.is_empty() {
                None
            } else {
                Some(text.to_string())
            }
        }
        "expression_statement" => {
            let mut inner = first.walk();
            for inner_child in first.named_children(&mut inner) {
                if inner_child.kind() == "string" {
                    let text = node_text(inner_child, source).trim();
                    if !text.is_empty() {
                        return Some(text.to_string());
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn node_text<'a>(node: tree_sitter::Node<'a>, source: &'a str) -> &'a str {
    &source[node.start_byte()..node.end_byte()]
}

/// Gap 7 — module-entry mapping for Python.
///
/// When the project-root-relative file path ends with `__init__.py`, the file
/// IS its parent package directory, so the file component of the anchor should
/// be that parent directory path rather than the file name.
///
/// Examples (with forward-slash paths):
/// - `pkg/foo/__init__.py` → `pkg/foo`
/// - `__init__.py` at project root (no parent) → unchanged
/// - `pkg/utils.py` → unchanged
fn apply_module_entry_mapping_python(rel: &str) -> String {
    let last = rel.rsplit('/').next().unwrap_or(rel);
    if last == "__init__.py"
        && let Some(parent) = rel.rsplit_once('/').map(|(p, _)| p)
        && !parent.is_empty()
    {
        return parent.to_string();
    }
    rel.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn python_static_reexports_reject_initializer_overwrites() {
        for overwrite in [
            "globals().update(target=replacement)",
            "globals().__setitem__('target', replacement)",
            "setattr(sys.modules[__name__], 'target', replacement)",
            "def _patch():\n    global target\n    target = replacement\n_patch()",
            "builtins.exec('target = replacement')",
            "_x = (target := replacement)",
            "_x = globals().update(target=replacement)",
            "builtins.vars().update(target=replacement)",
            "builtins.locals().update(target=replacement)",
            "builtins.eval('globals().clear()')",
            "sys.modules[__name__].__dict__.update(target=None)",
            "def patch():\n    sys.modules[__name__].target = None\npatch()",
            "def patch():\n    sys.modules[__name__].__dict__['target'] = None\npatch()",
        ] {
            let source = format!("from .helpers import target\n{overwrite}\n");
            assert!(
                static_package_reexports(&source).unwrap().is_empty(),
                "{overwrite}"
            );
        }
        assert_eq!(
            static_package_reexports(
                "from .helpers import target, keep\n_x = (target := replacement)\n"
            )
            .unwrap(),
            [("keep".to_owned(), ".helpers.keep".to_owned())],
        );
    }

    #[test]
    fn python_static_layout_and_export_metadata() {
        let setup = "from setuptools import setup\nsetup(package_dir={'': 'src'})\n";
        let exports = "from __future__ import annotations\nfrom .helpers import target\n__all__ = ['target']\n__version__ = '1.0'\n";
        assert_eq!(
            static_setup_package_root(setup).unwrap().as_deref(),
            Some("src")
        );
        assert_eq!(
            static_package_reexports(exports).unwrap(),
            [("target".to_owned(), ".helpers.target".to_owned())]
        );
        assert_eq!(
            static_setup_package_root("setup(package_dir=get_layout())\n").unwrap(),
            None
        );
        assert!(
            static_package_reexports("from .helpers import target\ntarget = other\n")
                .unwrap()
                .is_empty()
        );
        assert!(
            static_package_reexports("from .helpers import target\nfrom .other import *\n")
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            static_package_reexports(concat!(
                "from .helpers import target, keep\n",
                "target, extra = 1, 2\n",
                "if TYPE_CHECKING:\n    from typing import Any\n",
            ))
            .unwrap(),
            [("keep".to_owned(), ".helpers.keep".to_owned())],
        );
    }

    #[test]
    fn python_import_call_records_are_independent_of_package_layout() {
        let project = tempfile::tempdir().unwrap();
        let config = project.path().join("pyproject.toml");
        let source = "from pkg.helpers import target as absolute\n\
                      from .helpers import target as relative\n\
                      def run(): return absolute(), relative()\n\
                      def shadowed(absolute): return absolute()\n";
        for (layout, manifest) in [
            ("src/pkg", "[project]\nname = 'src-layout'\n"),
            (
                "vendor/actual",
                "[tool.setuptools.package-dir]\npkg = 'vendor/actual'\n",
            ),
        ] {
            fs::write(&config, manifest).unwrap();
            let path = project.path().join(layout).join("app.py");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, source).unwrap();
            let docs = PythonResolver::new()
                .extract_documents(source, &path)
                .unwrap();
            let calls: Vec<_> = docs
                .iter()
                .flat_map(|doc| &doc.blocks)
                .filter_map(|block| match block {
                    Block::Listing { code, .. } => Some(code.lines()),
                    _ => None,
                })
                .flatten()
                .filter(|line| line.starts_with("edge::calls["))
                .collect();
            assert_eq!(
                calls,
                [
                    "edge::calls[py-import:pkg.helpers.target]",
                    "edge::calls[py-import:.helpers.target]",
                ],
            );
        }
    }

    /// Gap 7: __init__.py should map its file component to the parent directory
    /// path, representing the Python package it defines.
    ///
    /// A function in `pkg/foo/__init__.py` under a project with pyproject.toml at
    /// the root must produce anchor `aden://module/<proj>/pkg/foo#fn_name`,
    /// NOT `aden://module/<proj>/__init__.py#fn_name`.
    #[test]
    fn init_py_anchor_maps_to_parent_package() {
        let base = std::env::temp_dir().join("aden_py_initpy_test");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("pkg/foo")).unwrap();
        fs::write(
            base.join("pyproject.toml"),
            "[tool.poetry]\nname = \"mypkg\"\n",
        )
        .unwrap();
        let init_py = base.join("pkg/foo/__init__.py");
        fs::write(&init_py, "def create():\n    pass\n").unwrap();

        let extractor = PythonResolver::new();
        let docs = extractor
            .extract_documents("def create():\n    pass\n", &init_py)
            .unwrap();
        assert!(
            !docs.is_empty(),
            "must extract at least one document from __init__.py"
        );
        let anchor = &docs[0].anchor;
        // infer_project_name returns the directory name of the pyproject.toml ancestor,
        // which is "aden_py_initpy_test" (the temp dir name), not the poetry package name.
        assert!(
            anchor.contains("/pkg/foo#create"),
            "__init__.py in pkg/foo/ must produce file component 'pkg/foo', got {anchor:?}"
        );
        assert!(
            !anchor.contains("__init__.py"),
            "__init__.py must NOT appear literally in the anchor, got {anchor:?}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    /// Gap 11: two .py files with the same basename in different subdirs must
    /// produce distinct anchors via project-relative paths.
    #[test]
    fn python_distinct_anchors_for_same_basename_in_different_dirs() {
        let base = std::env::temp_dir().join("aden_py_collision_test");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("pkg/a")).unwrap();
        fs::create_dir_all(base.join("pkg/b")).unwrap();
        fs::write(
            base.join("pyproject.toml"),
            "[tool.poetry]\nname = \"mypkg\"\n",
        )
        .unwrap();
        let utils_a = base.join("pkg/a/utils.py");
        let utils_b = base.join("pkg/b/utils.py");
        fs::write(&utils_a, "def helper_a():\n    pass\n").unwrap();
        fs::write(&utils_b, "def helper_b():\n    pass\n").unwrap();

        let extractor = PythonResolver::new();
        let docs_a = extractor
            .extract_documents("def helper_a():\n    pass\n", &utils_a)
            .unwrap();
        let docs_b = extractor
            .extract_documents("def helper_b():\n    pass\n", &utils_b)
            .unwrap();

        assert!(!docs_a.is_empty());
        assert!(!docs_b.is_empty());
        let anchor_a = &docs_a[0].anchor;
        let anchor_b = &docs_b[0].anchor;
        assert_ne!(
            anchor_a, anchor_b,
            "same-basename Python files in different dirs must produce distinct anchors; \
             got a={anchor_a:?} b={anchor_b:?}"
        );
        assert!(
            anchor_a.contains("pkg/a/utils.py"),
            "anchor_a must contain 'pkg/a/utils.py', got {anchor_a:?}"
        );
        assert!(
            anchor_b.contains("pkg/b/utils.py"),
            "anchor_b must contain 'pkg/b/utils.py', got {anchor_b:?}"
        );
    }
}
