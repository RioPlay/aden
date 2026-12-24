// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later
//!
//! Lexical scope pass that finds calls through local values.
//!
//! A bare call such as `target()` normally links to a function of that name.
//! When the nearest binding of the name is a parameter or local value, that
//! link would be false. Each `*_shadowed_calls` function walks a file once and
//! returns the start bytes of those callee identifiers, for the resolver to skip.
//!
//! Names bound to something a resolver can link (nested functions, classes and
//! local imports) are never reported. The walk keeps its own stack because
//! generated sources can nest tens of thousands of levels deep.

use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

/// What the nearest binding of a name refers to.
#[derive(Clone, Copy, PartialEq)]
enum Binding {
    /// A runtime value whose target is unknown.
    Value,
    /// A function, class or import that name-based linking may resolve.
    Definition,
}

type Scope<'a> = HashMap<&'a str, Binding>;

enum Step<'a> {
    Visit(Node<'a>),
    Enter(Scope<'a>),
    /// Add names to the current scope, for languages that bind in statement order.
    Bind(Vec<&'a str>),
    Exit,
}

/// Walk `root`, letting `expand` schedule each node's children and scopes in
/// source order.
fn shadowed_calls<'a>(
    root: Node<'a>,
    source: &'a str,
    mut expand: impl FnMut(Node<'a>, &mut Vec<Step<'a>>),
) -> HashSet<usize> {
    let mut shadowed = HashSet::new();
    let mut scopes: Vec<Scope<'a>> = Vec::new();
    let mut pending = vec![Step::Visit(root)];
    while let Some(step) = pending.pop() {
        match step {
            Step::Enter(scope) => scopes.push(scope),
            Step::Exit => {
                scopes.pop();
            }
            Step::Bind(names) => {
                if let Some(scope) = scopes.last_mut() {
                    scope.extend(names.into_iter().map(|name| (name, Binding::Value)));
                }
            }
            Step::Visit(node) => {
                if matches!(node.kind(), "call" | "call_expression")
                    && let Some(callee) = node.child_by_field_name("function")
                    && callee.kind() == "identifier"
                {
                    let name = text(callee, source);
                    let nearest = scopes.iter().rev().find_map(|scope| scope.get(name));
                    if nearest == Some(&Binding::Value) {
                        shadowed.insert(callee.start_byte());
                    }
                }
                if node.named_child_count() == 0 {
                    continue;
                }
                let start = pending.len();
                expand(node, &mut pending);
                pending[start..].reverse();
            }
        }
    }
    shadowed
}

fn text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    &source[node.start_byte()..node.end_byte()]
}

fn children<'a>(node: Node<'a>) -> Vec<Node<'a>> {
    node.named_children(&mut node.walk()).collect()
}

fn visit_all<'a>(nodes: impl IntoIterator<Item = Node<'a>>, steps: &mut Vec<Step<'a>>) {
    steps.extend(nodes.into_iter().map(Step::Visit));
}

/// Schedule every named child without collecting them first.
fn visit_children<'a>(node: Node<'a>, steps: &mut Vec<Step<'a>>) {
    steps.extend(node.named_children(&mut node.walk()).map(Step::Visit));
}

fn bind_values<'a>(scope: &mut Scope<'a>, names: impl IntoIterator<Item = &'a str>) {
    for name in names {
        // A definition of the same name in this scope keeps its link.
        scope.entry(name).or_insert(Binding::Value);
    }
}

// ── Python ───────────────────────────────────────────────────────────────────

/// Python binds a name for the whole function that assigns it.
pub(crate) fn python_shadowed_calls<'a>(
    root: Node<'a>,
    source: &'a str,
    is_import: impl Fn(&str) -> bool,
) -> HashSet<usize> {
    shadowed_calls(root, source, |node, steps| {
        match node.kind() {
            "function_definition" | "async_function_definition" | "lambda" => {
                // Defaults and annotations run in the defining scope.
                let body = node.child_by_field_name("body");
                visit_all(
                    children(node)
                        .into_iter()
                        .filter(|child| Some(*child) != body),
                    steps,
                );
                let Some(body) = body else { return };
                let mut scope = Scope::new();
                if node.kind() != "lambda" {
                    python_function_bindings(body, source, &is_import, &mut scope);
                }
                if let Some(parameters) = node.child_by_field_name("parameters") {
                    let mut names = Vec::new();
                    for parameter in children(parameters) {
                        let pattern = match parameter.kind() {
                            "default_parameter" | "typed_default_parameter" => {
                                parameter.child_by_field_name("name")
                            }
                            "typed_parameter" => parameter.named_child(0),
                            _ => Some(parameter),
                        };
                        if let Some(pattern) = pattern {
                            python_pattern_names(pattern, source, &mut names);
                        }
                    }
                    bind_values(&mut scope, names);
                }
                steps.extend([Step::Enter(scope), Step::Visit(body), Step::Exit]);
            }
            "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression" => {
                let parts = children(node);
                let mut names = Vec::new();
                let mut first_iterable = None;
                let clauses = parts.iter().filter(|part| part.kind() == "for_in_clause");
                for (index, clause) in clauses.enumerate() {
                    if let Some(left) = clause.child_by_field_name("left") {
                        python_pattern_names(left, source, &mut names);
                    }
                    // Only the first iterable is evaluated outside the comprehension.
                    if index == 0 {
                        first_iterable = clause.child_by_field_name("right");
                        visit_all(first_iterable, steps);
                    }
                }
                let mut scope = Scope::new();
                bind_values(&mut scope, names);
                steps.push(Step::Enter(scope));
                for part in parts {
                    if part.kind() == "for_in_clause" {
                        visit_all(
                            children(part)
                                .into_iter()
                                .filter(|child| Some(*child) != first_iterable),
                            steps,
                        );
                    } else {
                        steps.push(Step::Visit(part));
                    }
                }
                steps.push(Step::Exit);
            }
            _ => visit_children(node, steps),
        }
    })
}

/// Collect the names a function body binds, without entering nested scopes.
fn python_function_bindings<'a>(
    body: Node<'a>,
    source: &'a str,
    is_import: &impl Fn(&str) -> bool,
    scope: &mut Scope<'a>,
) {
    let mut values = Vec::new();
    let mut outer = Vec::new();
    let mut pending = vec![body];
    while let Some(node) = pending.pop() {
        match node.kind() {
            "function_definition" | "async_function_definition" | "class_definition" => {
                if let Some(name) = node.child_by_field_name("name") {
                    scope.insert(text(name, source), Binding::Definition);
                }
                continue;
            }
            "lambda" => continue,
            "import_statement" | "import_from_statement" => {
                for name in node.children_by_field_name("name", &mut node.walk()) {
                    let local = name.child_by_field_name("alias").unwrap_or(name);
                    let local = text(local, source).split('.').next().unwrap_or_default();
                    scope.insert(local, Binding::Definition);
                }
                continue;
            }
            "global_statement" => {
                for name in children(node) {
                    scope.insert(text(name, source), Binding::Definition);
                }
                continue;
            }
            "nonlocal_statement" => {
                outer.extend(children(node).into_iter().map(|name| text(name, source)));
                continue;
            }
            "assignment" | "augmented_assignment" | "for_statement" => {
                if let Some(left) = node.child_by_field_name("left") {
                    let alias = left.kind() == "identifier"
                        && node.child_by_field_name("right").is_some_and(|right| {
                            is_imported_member(right, text(left, source), source, is_import)
                        });
                    if alias {
                        scope.insert(text(left, source), Binding::Definition);
                    } else {
                        python_pattern_names(left, source, &mut values);
                    }
                }
            }
            "named_expression" => {
                values.extend(
                    node.child_by_field_name("name")
                        .map(|name| text(name, source)),
                );
            }
            "as_pattern" => {
                if let Some(alias) = node.child_by_field_name("alias") {
                    python_pattern_names(alias, source, &mut values);
                }
            }
            _ => {}
        }
        if node.named_child_count() > 0 {
            pending.extend(node.named_children(&mut node.walk()));
        }
    }
    bind_values(scope, values);
    for name in outer {
        scope.remove(name);
    }
}

/// Names bound by an assignment target. `a.b` and `a[b]` bind nothing.
fn python_pattern_names<'a>(pattern: Node<'a>, source: &'a str, names: &mut Vec<&'a str>) {
    let mut pending = vec![pattern];
    while let Some(node) = pending.pop() {
        match node.kind() {
            "identifier" => names.push(text(node, source)),
            "pattern_list"
            | "tuple_pattern"
            | "list_pattern"
            | "list_splat_pattern"
            | "dictionary_splat_pattern"
            | "as_pattern_target"
            | "tuple"
            | "list" => pending.extend(children(node)),
            _ => {}
        }
    }
}

// ── Go ───────────────────────────────────────────────────────────────────────

/// Go binds a name from its declaration to the end of the enclosing block.
pub(crate) fn go_shadowed_calls<'a>(root: Node<'a>, source: &'a str) -> HashSet<usize> {
    let names = move |nodes: Vec<Node<'a>>| -> Step<'a> {
        Step::Bind(
            nodes
                .into_iter()
                .filter(|node| node.kind() == "identifier")
                .map(|node| text(node, source))
                .collect(),
        )
    };
    shadowed_calls(root, source, |node, steps| match node.kind() {
        "function_declaration" | "method_declaration" | "func_literal" => {
            let Some(body) = node.child_by_field_name("body") else {
                return;
            };
            let mut scope = Scope::new();
            for field in ["receiver", "parameters", "result"] {
                let Some(list) = node.child_by_field_name(field) else {
                    continue;
                };
                if list.kind() != "parameter_list" {
                    continue;
                }
                for declaration in children(list) {
                    let bound = declaration
                        .children_by_field_name("name", &mut declaration.walk())
                        .map(|name| text(name, source))
                        .collect::<Vec<_>>();
                    bind_values(&mut scope, bound);
                }
            }
            steps.extend([Step::Enter(scope), Step::Visit(body), Step::Exit]);
        }
        "block"
        | "if_statement"
        | "for_statement"
        | "expression_switch_statement"
        | "select_statement"
        | "expression_case"
        | "type_case"
        | "default_case"
        | "communication_case" => {
            steps.push(Step::Enter(Scope::new()));
            visit_children(node, steps);
            steps.push(Step::Exit);
        }
        "type_switch_statement" => {
            let alias = node.child_by_field_name("alias");
            let value = node.child_by_field_name("value");
            steps.push(Step::Enter(Scope::new()));
            for child in children(node) {
                if Some(child) == alias {
                    continue;
                }
                steps.push(Step::Visit(child));
                if Some(child) == value
                    && let Some(alias) = alias
                {
                    steps.push(names(children(alias)));
                }
            }
            steps.push(Step::Exit);
        }
        "short_var_declaration" | "range_clause" | "receive_statement" => {
            // The right side is evaluated before the names come into scope.
            visit_children(node, steps);
            let declares = node.kind() == "short_var_declaration"
                || node
                    .children(&mut node.walk())
                    .any(|child| child.kind() == ":=");
            if declares && let Some(left) = node.child_by_field_name("left") {
                steps.push(names(children(left)));
            }
        }
        "var_spec" | "const_spec" => {
            visit_children(node, steps);
            steps.push(names(
                node.children_by_field_name("name", &mut node.walk())
                    .collect(),
            ));
        }
        _ => visit_children(node, steps),
    })
}

// ── JavaScript and TypeScript ────────────────────────────────────────────────

/// `let` and `const` bind for a whole block, `var` for a whole function.
///
/// `is_assigned_function` reports names of indexed functions that were assigned
/// after an empty declaration, as in `let run; run = () => {}`.
pub(crate) fn ts_shadowed_calls<'a>(
    root: Node<'a>,
    source: &'a str,
    is_import: impl Fn(&str) -> bool,
    is_assigned_function: impl Fn(&str) -> bool,
) -> HashSet<usize> {
    let declare = |declarator: Node<'a>, scope: &mut Scope<'a>| {
        let Some(pattern) = declarator.child_by_field_name("name") else {
            return;
        };
        let mut names = Vec::new();
        ts_pattern_names(pattern, source, &mut names);
        let value = declarator.child_by_field_name("value").map(ts_unwrap);
        for name in names {
            let definition = match value {
                None => is_assigned_function(name),
                Some(value) if matches!(value.kind(), "null" | "undefined") => {
                    is_assigned_function(name)
                }
                Some(value) => match value.kind() {
                    "arrow_function" | "function_expression" => pattern.kind() == "identifier",
                    "call_expression" => {
                        value.child_by_field_name("function").is_some_and(|callee| {
                            callee.kind() == "import" || text(callee, source) == "require"
                        })
                    }
                    "identifier" => {
                        pattern.kind() == "object_pattern" && is_import(text(value, source))
                    }
                    _ => is_imported_member(value, name, source, &is_import),
                },
            };
            if definition {
                scope.insert(name, Binding::Definition);
            } else {
                bind_values(scope, [name]);
            }
        }
    };
    shadowed_calls(root, source, |node, steps| match node.kind() {
        kind if is_ts_function(kind) => {
            // A computed method name is evaluated outside the method.
            let name = node.child_by_field_name("name");
            let mut scope = Scope::new();
            if kind == "method_definition" {
                visit_all(name, steps);
            } else if let Some(name) = name {
                scope.insert(text(name, source), Binding::Definition);
            }
            let mut names = Vec::new();
            for field in ["parameters", "parameter"] {
                if let Some(parameters) = node.child_by_field_name(field) {
                    ts_pattern_names(parameters, source, &mut names);
                }
            }
            // A parameter hides the function's own name.
            scope.extend(names.into_iter().map(|name| (name, Binding::Value)));
            let mut pending: Vec<_> = node.child_by_field_name("body").into_iter().collect();
            while let Some(inner) = pending.pop() {
                if is_ts_function(inner.kind()) {
                    continue;
                }
                if inner.kind() == "variable_declaration" {
                    for declarator in children(inner) {
                        declare(declarator, &mut scope);
                    }
                } else if inner.kind() == "for_in_statement"
                    && inner
                        .child_by_field_name("kind")
                        .is_some_and(|kind| text(kind, source) == "var")
                    && let Some(left) = inner.child_by_field_name("left")
                {
                    let mut names = Vec::new();
                    ts_pattern_names(left, source, &mut names);
                    bind_values(&mut scope, names);
                }
                if inner.named_child_count() > 0 {
                    pending.extend(inner.named_children(&mut inner.walk()));
                }
            }
            steps.push(Step::Enter(scope));
            visit_all(
                children(node)
                    .into_iter()
                    .filter(|child| Some(*child) != name),
                steps,
            );
            steps.push(Step::Exit);
        }
        "statement_block" | "switch_body" | "for_statement" | "for_in_statement"
        | "catch_clause" => {
            let mut scope = Scope::new();
            let mut names = Vec::new();
            let mut statements = children(node);
            if node.kind() == "switch_body" {
                statements = statements.into_iter().flat_map(children).collect();
            }
            for statement in statements {
                match statement.kind() {
                    "lexical_declaration" => {
                        for declarator in children(statement) {
                            declare(declarator, &mut scope);
                        }
                    }
                    "function_declaration"
                    | "generator_function_declaration"
                    | "class_declaration"
                    | "abstract_class_declaration" => {
                        if let Some(name) = statement.child_by_field_name("name") {
                            scope.insert(text(name, source), Binding::Definition);
                        }
                    }
                    _ => {}
                }
            }
            let pattern = match node.kind() {
                "for_in_statement" => node
                    .child_by_field_name("kind")
                    .filter(|kind| text(*kind, source) != "var")
                    .and_then(|_| node.child_by_field_name("left")),
                "catch_clause" => node.child_by_field_name("parameter"),
                _ => None,
            };
            if let Some(pattern) = pattern {
                ts_pattern_names(pattern, source, &mut names);
            }
            bind_values(&mut scope, names);
            steps.push(Step::Enter(scope));
            visit_children(node, steps);
            steps.push(Step::Exit);
        }
        _ => visit_children(node, steps),
    })
}

fn is_ts_function(kind: &str) -> bool {
    matches!(
        kind,
        "method_definition"
            | "function_declaration"
            | "generator_function_declaration"
            | "function"
            | "function_expression"
            | "generator_function"
            | "arrow_function"
    )
}

/// Strip wrappers that leave the underlying value unchanged for linking.
fn ts_unwrap(mut node: Node<'_>) -> Node<'_> {
    while matches!(
        node.kind(),
        "await_expression"
            | "parenthesized_expression"
            | "as_expression"
            | "satisfies_expression"
            | "non_null_expression"
    ) && let Some(inner) = node.named_child(0)
    {
        node = inner;
    }
    node
}

/// Names bound by a pattern, without property keys, defaults or types.
fn ts_pattern_names<'a>(pattern: Node<'a>, source: &'a str, names: &mut Vec<&'a str>) {
    let mut pending = vec![pattern];
    while let Some(node) = pending.pop() {
        match node.kind() {
            "identifier" | "shorthand_property_identifier_pattern" => {
                names.push(text(node, source));
            }
            "required_parameter" | "optional_parameter" | "formal_parameter" => {
                pending.extend(node.child_by_field_name("pattern"));
            }
            "assignment_pattern" | "object_assignment_pattern" => {
                pending.extend(node.child_by_field_name("left"));
            }
            "pair_pattern" => pending.extend(node.child_by_field_name("value")),
            "rest_pattern" => pending.extend(node.named_child(0)),
            "formal_parameters" | "array_pattern" | "object_pattern" => {
                pending.extend(children(node));
            }
            _ => {}
        }
    }
}

/// Whether `value` is `module.name` for an imported module, as in
/// `run = helpers.run`. The local name then still identifies its target.
fn is_imported_member(
    value: Node<'_>,
    name: &str,
    source: &str,
    is_import: &impl Fn(&str) -> bool,
) -> bool {
    let member = value
        .child_by_field_name("attribute")
        .or_else(|| value.child_by_field_name("property"));
    matches!(value.kind(), "attribute" | "member_expression")
        && member.is_some_and(|member| text(member, source) == name)
        && value
            .child_by_field_name("object")
            .is_some_and(|object| object.kind() == "identifier" && is_import(text(object, source)))
}
