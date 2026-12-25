//! Narrow field bindings. Work within ordinary classes and follow at most
//! one unconditional initializer call and one single-return factory.
use super::{children_except_scopes, field, first_self, kids, text, File, Scope};
use crate::indexer::extractor::token_position;
use std::collections::{BTreeMap, HashMap, HashSet};
use tree_sitter::Node;

type Imports<'s> = HashMap<&'s str, (String, &'s str)>;
pub(super) type Factories = BTreeMap<String, (String, String, u32)>;

pub(super) fn direct(body: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    kids(body).filter_map(|n| {
        if n.kind() == "expression_statement" {
            n.named_child(0)
        } else {
            Some(n)
        }
    })
}
pub(super) fn unshadowed(scope: &Scope<'_>, name: &str) -> bool {
    !scope.dynamic
        && !scope.invalid.contains(name)
        && !scope.names.contains_key(name)
        && !scope.with_aliases.contains_key(name)
        && !scope.mutations.iter().any(|(obj, _)| *obj == name)
}

// Require a concrete declared result AND the same constructor at its only
// return. In particular, an annotation on an abstract factory is insufficient.
fn factory<'s>(func: Node<'_>, s: &'s str) -> Option<&'s str> {
    if func.child(0)?.kind() != "def" {
        return None;
    }
    let result = field(func, "return_type", s)?;
    let body = func.child_by_field_name("body")?;
    let tail = kids(body)
        .last()
        .filter(|n| n.kind() == "return_statement")?;
    let value = tail.named_child(0)?;
    let mut scope = Scope::default();
    scope.invalidate(func.child_by_field_name("parameters")?, s);
    scope.collect(body, s);
    if !unshadowed(&scope, result) {
        return None;
    }
    let mut uncertain = false;
    children_except_scopes(body, |n| {
        if (n.kind() == "return_statement" && n != tail)
            || matches!(
                n.kind(),
                "yield" | "global_statement" | "nonlocal_statement"
            )
        {
            uncertain = true
        }
    });
    if uncertain {
        return None;
    }
    match value.kind() {
        "call" if field(value, "function", s) == Some(result) => Some(result),
        "identifier" => {
            let local = text(value, s);
            let (class, _, kind) = scope.names.get(local)?;
            (*class == result
                && *kind == "python_constructor"
                && !scope.invalid.contains(local)
                && !scope.with_aliases.contains_key(local)
                && !scope.mutations.iter().any(|(obj, _)| *obj == local))
            .then_some(result)
        }
        _ => None,
    }
}

pub(super) fn self_attr<'s>(node: Node<'_>, s: &'s str) -> Option<&'s str> {
    if node.kind() != "attribute" || field(node, "object", s)? != "self" {
        return None;
    }
    field(node, "attribute", s)
}

pub(super) fn collect<'s>(
    out: &mut File,
    root: Node<'_>,
    s: &'s str,
    classes: &Imports<'s>,
    module: &Scope<'s>,
) {
    if module.dynamic {
        return;
    }
    // Scan other module bindings only once. A second declaration, import,
    // wildcard or reassignment makes the factory ineligible.
    let mut rest = Scope::default();
    let mut seen = HashSet::new();
    let mut functions = Vec::new();
    for stmt in kids(root) {
        if stmt.kind() == "function_definition" {
            if let Some(name) = field(stmt, "name", s) {
                if !seen.insert(name) {
                    rest.invalid.insert(name);
                }
                if stmt.child_by_field_name("return_type").is_some() {
                    functions.push((name, stmt));
                }
            }
        } else {
            rest.collect(stmt, s);
        }
    }
    for (name, func) in functions {
        if classes.contains_key(name) || !unshadowed(&rest, name) || module.mutated(name, "*") {
            continue;
        }
        let Some(ty) = factory(func, s) else { continue };
        let Some((origin, class)) = classes.get(ty) else {
            continue;
        };
        if unshadowed(module, ty) {
            out.declarations.factories.insert(
                name.into(),
                (
                    origin.clone(),
                    class.to_string(),
                    func.start_position().row as u32 + 1,
                ),
            );
        }
    }
    let initializers: HashSet<_> = out
        .declarations
        .methods
        .iter()
        .filter(|(_, method, _)| method == "__init__")
        .map(|(class, _, _)| class.clone())
        .collect();
    for owner in kids(root).filter(|n| {
        n.kind() == "class_definition" && n.child_by_field_name("superclasses").is_none()
    }) {
        let Some(name) = field(owner, "name", s) else {
            continue;
        };
        if !initializers.contains(name) || !text(owner, s).contains("self.") {
            continue;
        }
        if let Some(body) = owner.child_by_field_name("body") {
            collect_class(out, body, s, name, classes, module);
        }
    }
}

fn collect_class<'s>(
    out: &mut File,
    body: Node<'_>,
    s: &'s str,
    owner: &str,
    classes: &Imports<'s>,
    module: &Scope<'s>,
) {
    let members: Vec<_> = kids(body)
        .filter(|n| n.kind() == "function_definition")
        .collect();
    let Some(init) = members
        .iter()
        .find(|n| field(**n, "name", s) == Some("__init__"))
        .filter(|n| first_self(**n, s) && n.child(0).is_some_and(|v| v.kind() == "def"))
        .and_then(|n| n.child_by_field_name("body"))
    else {
        return;
    };
    let mut names = HashSet::new();
    let mut repeated = HashSet::new();
    let mut disabled = HashSet::new();
    let mut starts = HashMap::new();
    let mut writes = HashMap::new();
    let mut calls = Vec::new();
    for item in kids(body) {
        let def = item.child_by_field_name("definition").unwrap_or(item);
        if let Some(name) = field(def, "name", s) {
            if !names.insert(name) {
                repeated.insert(name);
            }
            if matches!(
                name,
                "__new__" | "__getattribute__" | "__setattr__" | "__delattr__"
            ) {
                return;
            }
        }
        if item.kind() != "function_definition" && item.kind() != "decorated_definition" {
            let mut scope = Scope::default();
            scope.collect(item, s);
            disabled.extend(scope.invalid);
            disabled.extend(scope.names.keys().copied());
        }
    }
    let mut generator = false;
    children_except_scopes(init, |n| generator |= n.kind() == "yield");
    if generator || repeated.contains("__init__") || disabled.contains("__init__") {
        return;
    }
    for call in direct(init) {
        let mut early = false;
        children_except_scopes(call, |n| {
            early |= matches!(n.kind(), "return_statement" | "raise_statement")
        });
        if early {
            break;
        }
        if call.kind() != "call" {
            continue;
        }
        if let Some(method) = call
            .child_by_field_name("function")
            .and_then(|n| self_attr(n, s))
        {
            if names.contains(method) && !repeated.contains(method) && !disabled.contains(method) {
                starts.insert(method, call.end_byte());
            }
        }
    }
    if !collect_writes(body, s, &mut disabled, &mut writes) {
        return;
    }
    if writes.is_empty() {
        return;
    }
    let mut initialized = HashMap::new();
    let mut origins = BTreeMap::new();
    for func in members {
        if !first_self(func, s) || func.child(0).is_none_or(|n| n.kind() != "def") {
            continue;
        }
        let Some(method) = field(func, "name", s) else {
            continue;
        };
        let Some(block) = func.child_by_field_name("body") else {
            continue;
        };
        if !text(block, s).contains("self.") {
            continue;
        }
        let mut local = Scope::default();
        if let Some(params) = func.child_by_field_name("parameters") {
            for p in kids(params).skip(1) {
                local.invalidate(p, s);
            }
        }
        local.collect(block, s);
        if local.dynamic
            || local.invalid.contains("self")
            || local.names.contains_key("self")
            || local.with_aliases.contains_key("self")
        {
            if block == init {
                return;
            }
            continue;
        }
        if block == init || starts.contains_key(method) {
            let mut generator = false;
            children_except_scopes(block, |n| generator |= n.kind() == "yield");
            if generator {
                continue;
            }
            let mut early = false;
            for n in direct(block) {
                if let Some((attr, ty)) = field_constructor(n, s) {
                    if !early
                        && !disabled.contains(attr)
                        && !names.contains(attr)
                        && !disabled.contains(method)
                        && writes.get(attr) == Some(&n)
                        && unshadowed(&local, ty)
                        && unshadowed(module, ty)
                    {
                        if let Some((origin, class)) = classes.get(ty) {
                            initialized.insert(attr, (origin, class, method, n.end_byte()));
                            if !repeated.contains(method)
                                && !names.contains("__getattr__")
                                && !disabled.contains("__getattr__")
                                && !disabled.contains("__slots__")
                            {
                                origins.insert(
                                    attr.into(),
                                    super::projection::Origin {
                                        module: origin.clone(),
                                        constructor: class.to_string(),
                                        initializer: method.into(),
                                        line: n.start_position().row as u32 + 1,
                                    },
                                );
                            }
                        }
                    }
                }
                children_except_scopes(n, |x| {
                    early |= matches!(x.kind(), "return_statement" | "raise_statement")
                });
            }
        }
        children_except_scopes(block, |n| {
            if n.kind() != "call" {
                return;
            }
            let Some(access) = n
                .child_by_field_name("function")
                .filter(|x| x.kind() == "attribute")
            else {
                return;
            };
            let Some(attr) = access
                .child_by_field_name("object")
                .and_then(|x| self_attr(x, s))
            else {
                return;
            };
            let Some(token) = access.child_by_field_name("attribute") else {
                return;
            };
            if let Some(position) = token_position(token, s.as_bytes()) {
                calls.push((attr, method, n.start_byte(), position));
            }
        });
    }
    if !origins.is_empty() {
        out.declarations.origins.insert(owner.into(), origins);
    }
    for (attr, method, at, position) in calls {
        let Some(&(path, class, initializer, from)) = initialized.get(attr) else {
            continue;
        };
        if (method == initializer && at < from)
            || (method == "__init__" && initializer != method && at < starts[initializer])
        {
            continue;
        }
        out.field_owners.insert(
            position.clone(),
            (owner.to_owned(), initializer.to_string()),
        );
        out.calls
            .insert(position, (path.clone(), class.to_string(), "python_field"));
    }
}

pub(super) fn field_constructor<'s>(n: Node<'_>, s: &'s str) -> Option<(&'s str, &'s str)> {
    if n.kind() != "assignment" {
        return None;
    }
    let attr = self_attr(n.child_by_field_name("left")?, s)?;
    let ctor = n
        .child_by_field_name("right")
        .filter(|r| r.kind() == "call")?
        .child_by_field_name("function")
        .filter(|x| x.kind() == "identifier")?;
    let ty = text(ctor, s);
    field(n, "type", s)
        .is_none_or(|t| t == ty)
        .then_some((attr, ty))
}

pub(super) fn collect_writes<'a, 's>(
    body: Node<'a>,
    s: &'s str,
    disabled: &mut HashSet<&'s str>,
    writes: &mut HashMap<&'s str, Node<'a>>,
) -> bool {
    // Count stores across the entire class, including nested bodies and
    // decorated methods. A second store is a veto even if it looks similar.
    let mut pending = vec![body];
    while let Some(n) = pending.pop() {
        pending.extend(kids(n));
        match n.kind() {
            "assignment"
            | "augmented_assignment"
            | "for_statement"
            | "for_in_clause"
            | "delete_statement"
            | "as_pattern" => {
                let Some(target) = n
                    .child_by_field_name("left")
                    .or_else(|| n.child_by_field_name("alias"))
                    .or_else(|| n.named_child(0))
                else {
                    continue;
                };
                if let Some(attr) = self_attr(target, s) {
                    if matches!(attr, "__class__" | "__dict__") {
                        return false;
                    }
                    if n.kind() != "assignment" || writes.insert(attr, n).is_some() {
                        disabled.insert(attr);
                    }
                } else if text(target, s).contains("self") {
                    // Nested method edits, tuple stores and dictionary writes.
                    let mut todo = vec![target];
                    while let Some(x) = todo.pop() {
                        if let Some(attr) = self_attr(x, s) {
                            if attr == "__dict__" {
                                return false;
                            }
                            disabled.insert(attr);
                        }
                        todo.extend(kids(x));
                    }
                }
                if let Some(rhs) = n.child_by_field_name("right") {
                    if let Some(attr) = self_attr(rhs, s) {
                        disabled.insert(attr);
                    }
                    if text(rhs, s) == "self" {
                        return false;
                    }
                }
            }
            "call"
                if matches!(
                    field(n, "function", s),
                    Some(
                        "setattr"
                            | "delattr"
                            | "exec"
                            | "object.__setattr__"
                            | "object.__delattr__"
                    )
                ) =>
            {
                return false
            }
            _ => {}
        }
    }
    true
}
