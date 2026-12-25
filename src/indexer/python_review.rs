//! Source-local witnesses and shared class shape checks. Only the narrow
//! own-initializer proof is exported for binding, never review results.
use super::{
    children_except_scopes, field,
    fields::{collect_writes, direct, field_constructor, self_attr, unshadowed},
    first_self, kids, module_path, text, Scope,
};
use crate::indexer::extractor::token_position;
use crate::types::CodeNode;
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

fn line(n: Node<'_>) -> u32 {
    n.start_position().row as u32 + 1
}

/// Scope excluding exactly one top-level declaration. A conflicting import,
/// assignment, wildcard or class declaration invalidates that name.
fn outside<'s>(item: Node<'_>, s: &'s str) -> Option<Scope<'s>> {
    let mut scope = Scope::default();
    let root = item.parent()?;
    if root.kind() != "module" {
        return None;
    }
    for stmt in kids(root).filter(|n| *n != item) {
        // A from-import binds only its local name. In particular,
        // "from .base import Client as Parent" leaves Client free
        // for the new class definition.
        if stmt.kind() == "import_from_statement"
            && !kids(stmt).any(|n| n.kind() == "wildcard_import")
        {
            let mut cursor = stmt.walk();
            for item in stmt.children_by_field_name("name", &mut cursor) {
                scope
                    .invalid
                    .insert(field(item, "alias", s).unwrap_or_else(|| text(item, s)));
            }
        } else {
            scope.collect(stmt, s);
        }
    }
    Some(scope)
}

fn import(
    owner: Node<'_>,
    s: &str,
    path: &str,
    local: &str,
    target: &CodeNode,
    class: &str,
) -> Option<u32> {
    import_from(
        owner,
        s,
        path,
        local,
        target.file_path.strip_suffix(".py")?,
        class,
    )
}

fn import_from(
    owner: Node<'_>,
    s: &str,
    path: &str,
    local: &str,
    file: &str,
    class: &str,
) -> Option<u32> {
    if field(owner, "name", s) == Some(local) {
        return None;
    }
    for stmt in kids(owner.parent()?)
        .filter(|n| n.kind() == "import_from_statement" && n.end_byte() <= owner.start_byte())
    {
        let m = field(stmt, "module_name", s)?;
        let origin = module_path(path, m)?;
        if origin != format!("relative:{file}")
            && origin != format!("import:{}", file.strip_prefix("src/").unwrap_or(file))
        {
            continue;
        }
        let mut cursor = stmt.walk();
        let mut items = stmt
            .children_by_field_name("name", &mut cursor)
            .filter_map(|item| {
                let actual = field(item, "name", s).unwrap_or_else(|| text(item, s));
                (field(item, "alias", s).unwrap_or(actual) == local).then_some(actual)
            });
        if items.next() == Some(class) && items.next().is_none() {
            let scope = outside(stmt, s)?;
            if unshadowed(&scope, local)
                && !scope.mutations.iter().any(|(obj, _)| {
                    obj.strip_prefix(local)
                        .is_some_and(|tail| tail.starts_with('.'))
                })
                && !scope.aliases.iter().any(|(_, rhs)| *rhs == local)
            {
                return Some(line(stmt));
            }
        }
    }
    None
}

pub(super) fn local_scope<'s>(func: Node<'_>, s: &'s str) -> Option<Scope<'s>> {
    if func.kind() != "function_definition" || !first_self(func, s) {
        return None;
    }
    let mut scope = Scope::default();
    for p in kids(func.child_by_field_name("parameters")?).skip(1) {
        scope.invalidate(p, s);
    }
    scope.collect(func.child_by_field_name("body")?, s);
    (!scope.dynamic
        && !scope.invalid.contains("self")
        && !scope.names.contains_key("self")
        && !scope.with_aliases.contains_key("self"))
    .then_some(scope)
}

pub(super) struct Owner<'t, 's> {
    body: Node<'t>,
    name: &'s str,
    base: Option<&'s str>,
    members: HashMap<&'s str, Node<'t>>,
    disabled: HashSet<&'s str>,
    writes: HashMap<&'s str, Node<'t>>,
}
impl<'t, 's> Owner<'t, 's> {
    fn inspect(class: Node<'t>, s: &'s str) -> Option<Self> {
        let name = field(class, "name", s)?;
        if class.kind() != "class_definition" || !unshadowed(&outside(class, s)?, name) {
            return None;
        }
        Self::body(class, s, true)
    }
    fn body(class: Node<'t>, s: &'s str, qualified_base: bool) -> Option<Self> {
        let name = field(class, "name", s)?;
        let base = if let Some(bases) = class.child_by_field_name("superclasses") {
            let mut iter = kids(bases);
            let first = iter.next()?;
            // A single module-qualified base is enough to inspect a declared
            // method for conditional review. It cannot prove static dispatch.
            let mut base = first;
            if qualified_base {
                while base.kind() == "attribute" {
                    base = base.child_by_field_name("object")?;
                }
            }
            if base.kind() != "identifier" || iter.next().is_some() {
                return None;
            }
            Some(text(first, s))
        } else {
            None
        };
        let body = class.child_by_field_name("body")?;
        let mut members = HashMap::new();
        let mut disabled = HashSet::new();
        let mut writes = HashMap::new();
        for item in kids(body) {
            let def = item.child_by_field_name("definition").unwrap_or(item);
            if let Some(key) = field(def, "name", s) {
                if matches!(
                    key,
                    "__new__" | "__getattr__" | "__getattribute__" | "__setattr__" | "__delattr__"
                ) {
                    return None;
                }
                if members.insert(key, item).is_some() || item.kind() != "function_definition" {
                    disabled.insert(key);
                }
            } else {
                let mut scope = Scope::default();
                scope.collect(item, s);
                if scope.dynamic {
                    return None;
                }
                disabled.extend(scope.invalid);
                disabled.extend(scope.names.keys().copied());
            }
        }
        if !collect_writes(body, s, &mut disabled, &mut writes) {
            return None;
        }
        Some(Self {
            body,
            name,
            base,
            members,
            disabled,
            writes,
        })
    }
    fn method(&self, key: &str) -> Option<Node<'t>> {
        if self.disabled.contains(key) || self.writes.contains_key(key) {
            return None;
        }
        self.members.get(key).copied()
    }
    fn field_origin(&self, attr: &str, call: Node<'_>, s: &str) -> Option<(&str, u32)> {
        if self.disabled.contains(attr) || self.members.contains_key(attr) {
            return None;
        }
        let write = *self.writes.get(attr)?;
        let (_, constructor) = field_constructor(write, s)?;
        let method = self.assignment_method(write, constructor, s)?;
        if method.byte_range().contains(&call.start_byte()) && call.start_byte() < write.end_byte()
        {
            return None;
        }
        let name = field(method, "name", s)?;
        Some((self.members.get_key_value(name)?.0, line(write)))
    }
    fn assignment_method(&self, write: Node<'t>, constructor: &str, s: &str) -> Option<Node<'t>> {
        let block = write.parent()?.parent()?;
        let func = block.parent()?;
        let method = field(func, "name", s)?;
        if self.method(method) != Some(func)
            || func.parent() != Some(self.body)
            || block.kind() != "block"
            || !direct(block).any(|x| x == write)
            || !unshadowed(&local_scope(func, s)?, constructor)
        {
            return None;
        }
        // A plain early exit makes this assignment unreachable. A guard
        // inside an if/except is allowed only under the explicit condition
        // that the assignment ran.
        if direct(block)
            .take_while(|stmt| *stmt != write)
            .any(|stmt| matches!(stmt.kind(), "return_statement" | "raise_statement"))
        {
            return None;
        }
        let mut generator = false;
        children_except_scopes(block, |n| generator |= n.kind() == "yield");
        if generator {
            return None;
        }
        Some(func)
    }
}
// Reject indirect writes even if they occur in a sibling method. Looking
// at the final attribute alone misses aliases like update=object.__setattr__.
fn opaque_body(body: Node<'_>, s: &str) -> bool {
    let mut stack = vec![body];
    while let Some(n) = stack.pop() {
        match n.kind() {
            "identifier" => match text(n, s) {
                "__dict__" | "__slots__" | "__setattr__" | "__delattr__" | "__init_subclass__"
                | "vars" | "locals" | "globals" | "type" | "setattr" | "delattr" | "eval"
                | "exec" => return true,
                // A stored, captured or rebound self could mask an own method.
                "self"
                    if !matches!(
                        n.parent().map(|p| p.kind()),
                        Some("parameters" | "attribute" | "argument_list" | "typed_parameter")
                    ) =>
                {
                    return true
                }
                "__class__" => {
                    let read = n
                        .parent()
                        .and_then(|p| p.parent())
                        .filter(|a| a.kind() == "attribute")
                        .and_then(|a| field(a, "attribute", s));
                    if !matches!(read, Some("__name__" | "__module__")) {
                        return true;
                    }
                }
                _ => {}
            },
            "yield" => return true,
            "parenthesized_expression" if kids(n).any(|k| text(k, s) == "self") => return true,
            "function_definition"
                if field(n, "name", s) == Some("__init__")
                    && n.child(0).is_some_and(|k| k.kind() == "async") =>
            {
                return true
            }
            _ => {}
        }
        stack.extend(kids(n));
    }
    false
}

// These checks only describe an ordinary class body. Callers computing
// persisted facts have already checked the module namespace in one pass.
pub(super) fn plain_class<'t, 's>(class: Node<'t>, s: &'s str) -> Option<Owner<'t, 's>> {
    let owner = Owner::body(class, s, false)?;
    if opaque_body(owner.body, s)
        || owner
            .members
            .values()
            .any(|n| n.kind() != "function_definition")
        || owner.disabled.iter().any(|k| k.starts_with("__"))
        || owner.writes.keys().any(|k| k.starts_with("__"))
    {
        return None;
    }
    for item in kids(owner.body) {
        if !matches!(
            item.kind(),
            "function_definition" | "expression_statement" | "pass_statement"
        ) {
            return None;
        }
        if item.kind() == "expression_statement" {
            let v = item.named_child(0)?;
            if !matches!(v.kind(), "string" | "assignment") {
                return None;
            }
            if v.kind() == "assignment"
                && (v.child_by_field_name("left")?.kind() != "identifier"
                    || !matches!(
                        v.child_by_field_name("right")?.kind(),
                        "dictionary"
                            | "list"
                            | "tuple"
                            | "string"
                            | "integer"
                            | "float"
                            | "true"
                            | "false"
                            | "none"
                    ))
            {
                return None;
            }
        }
        if item.kind() == "function_definition"
            && (replaced(item, s)
                || !first_self(item, s)
                || (field(item, "name", s) == Some("__init__") && local_scope(item, s).is_none()))
        {
            return None;
        }
    }
    Some(owner)
}
impl Owner<'_, '_> {
    pub(super) fn base_name(&self) -> Option<&str> {
        self.base
    }
    pub(super) fn occupied(&self) -> Vec<String> {
        let mut names: Vec<_> = self
            .disabled
            .iter()
            .chain(self.members.keys())
            .chain(self.writes.keys())
            .map(|n| n.to_string())
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    pub(super) fn initial_calls<'s>(&self, s: &'s str) -> Option<Vec<(String, &'s str, u32)>> {
        let init = self.method("__init__")?;
        let scope = local_scope(init, s)?;
        let mut calls = Vec::new();
        for stmt in direct(init.child_by_field_name("body")?) {
            if matches!(stmt.kind(), "return_statement" | "raise_statement") {
                break;
            }
            if stmt.kind() != "call" {
                continue;
            }
            let Some(attr) = stmt.child_by_field_name("function") else {
                continue;
            };
            let Some(name) = self_attr(attr, s) else {
                continue;
            };
            if name.starts_with("__") || scope.mutated("self", name) {
                continue;
            }
            let Some(method) = self.method(name) else {
                continue;
            };
            let pos = token_position(attr.child_by_field_name("attribute")?, s.as_bytes())?;
            calls.push((pos, name, line(method)));
        }
        Some(calls)
    }
}

pub(crate) fn target_valid(root: Node<'_>, s: &str, node: &CodeNode, class: &str) -> bool {
    kids(root)
        .filter(|item| field(*item, "name", s) == Some(class))
        .any(|item| {
            Owner::inspect(item, s)
                .and_then(|owner| owner.method(&node.name))
                .is_some_and(|f| line(f) == node.start_line && first_self(f, s))
        })
}

// A decorator may replace the callable. Only inspect local constructions
// *inside* the declared body, conditional on that body running. Do not use
// decorated methods as evidence about class members, self, or inheritance.
fn decorated_body(item: Node<'_>) -> Option<Node<'_>> {
    if item.kind() != "decorated_definition" {
        return None;
    }
    for decorator in kids(item).filter(|c| c.kind() == "decorator") {
        let call = decorator.named_child(0)?;
        if call.kind() != "call" || call.child_by_field_name("function")?.kind() != "identifier" {
            return None;
        }
        let mut args = vec![call.child_by_field_name("arguments")?];
        while let Some(arg) = args.pop() {
            match arg.kind() {
                "argument_list" | "list" | "tuple" | "string" => args.extend(kids(arg)),
                "keyword_argument" => args.push(arg.child_by_field_name("value")?),
                "string_start" | "string_content" | "string_end" | "integer" | "true" | "false"
                | "none" => (),
                _ => return None,
            }
        }
    }
    item.child_by_field_name("definition")
}

// Ignore the lambda's calls, but veto any captured receiver or import.
// Parameter defaults can write the enclosing scope even without invocation.
pub(super) fn independent_lambda<'s>(
    lambda: Node<'_>,
    s: &'s str,
    escapes: &mut HashSet<&'s str>,
) -> bool {
    let mut todo = vec![lambda];
    while let Some(n) = todo.pop() {
        match n.kind() {
            "default_parameter" | "named_expression" => return false,
            "identifier" => {
                let key = text(n, s);
                if matches!(key, "globals" | "locals" | "exec" | "setattr" | "delattr") {
                    return false;
                }
                escapes.insert(key);
            }
            _ => (),
        }
        todo.extend(kids(n));
    }
    true
}

// The exit statement itself can contain a call (e.g. return C().run()).
fn block_end(block: Node<'_>) -> usize {
    direct(block)
        .find(|stmt| {
            matches!(
                stmt.kind(),
                "return_statement" | "raise_statement" | "continue_statement" | "break_statement"
            )
        })
        .map_or(block.end_byte(), |stmt| stmt.end_byte())
}

fn inline_reachable(block: Node<'_>, access: Node<'_>) -> bool {
    let Some(inner) = std::iter::successors(Some(access), |node| node.parent())
        .find(|node| node.kind() == "block")
    else {
        return false;
    };
    access.start_byte() < block_end(block)
        && (inner == block
            || (inner.parent().is_some_and(|parent| {
                matches!(parent.kind(), "with_statement" | "for_statement")
                    && parent.parent() == Some(block)
            }) && access.start_byte() < block_end(inner)))
}

// A module imported via "from package import module" is eligible only
// when the service has checked the empty package initializer as well.
fn constructed_locals(
    owner: Node<'_>,
    func: Node<'_>,
    s: &str,
    path: &str,
    target: &CodeNode,
    class: &str,
    package: bool,
) -> (Witnesses, Witnesses) {
    let mut out = (Witnesses::new(), Witnesses::new());
    let Some(block) = func.child_by_field_name("body") else {
        return out;
    };
    let Some(file) = target.file_path.strip_suffix(".py") else {
        return out;
    };
    // A nested scope can write a nonlocal receiver or the imported class.
    // Reject escapes to other names even via parentheses. Do not treat
    // "result = receiver.method(...)" as an alias of the receiver.
    let Some(params) = func.child_by_field_name("parameters") else {
        return out;
    };
    let decorated = func
        .parent()
        .is_some_and(|p| p.kind() == "decorated_definition");
    let mut nested = false;
    let mut lambda = false;
    let mut inline = Vec::new();
    let mut receivers = HashSet::new();
    let mut escapes = HashSet::new();
    children_except_scopes(block, |n| match n.kind() {
        "function_definition" | "class_definition" | "global_statement" | "nonlocal_statement" => {
            nested = true
        }
        "lambda" => {
            lambda = true;
            nested |= !independent_lambda(n, s, &mut escapes);
        }
        "call" => {
            if let Some(access) = n.child_by_field_name("function").filter(|a| {
                a.kind() == "attribute" && field(*a, "attribute", s) == Some(&target.name)
            }) {
                if let Some(receiver) = access.child_by_field_name("object") {
                    match receiver.kind() {
                        "call" => inline.push((receiver, access)),
                        "identifier" => {
                            receivers.insert(text(receiver, s));
                        }
                        _ => (),
                    }
                }
            }
        }
        "assignment" => {
            if let Some(mut rhs) = n.child_by_field_name("right") {
                while rhs.kind() == "parenthesized_expression" && rhs.named_child_count() == 1 {
                    let Some(child) = rhs.named_child(0) else {
                        break;
                    };
                    rhs = child;
                }
                if matches!(rhs.kind(), "identifier" | "attribute") {
                    escapes.insert(text(rhs, s));
                }
            }
        }
        _ => {}
    });
    if nested {
        return out;
    }
    let mut origins = HashMap::new();
    let mut origin = |ctor: Node<'_>| {
        let spelling = text(ctor, s);
        let (local, source, declared) = match ctor.kind() {
            "identifier" => (spelling, file, class),
            "attribute" if package && field(ctor, "attribute", s) == Some(class) => {
                let (pkg, module) = file.rsplit_once('/')?;
                let alias = ctor
                    .child_by_field_name("object")
                    .filter(|n| n.kind() == "identifier")?;
                let alias = text(alias, s);
                if spelling.len() != alias.len() + 1 + class.len() {
                    return None;
                }
                (alias, pkg, module)
            }
            _ => return None,
        };
        if escapes.contains(local) || escapes.contains(spelling) {
            return None;
        }
        let at = (*origins
            .entry((local, source, declared))
            .or_insert_with(|| import_from(owner, s, path, local, source, declared)))?;
        Some((local, spelling, at))
    };
    if !inline.is_empty() {
        let mut scope = Scope::default();
        scope.invalidate(params, s);
        scope.collect(block, s);
        for (receiver, access) in inline {
            let Some((local, spelling, at)) = receiver
                .child_by_field_name("function")
                .and_then(&mut origin)
            else {
                continue;
            };
            if !unshadowed(&scope, local) || !unshadowed(&scope, spelling) {
                continue;
            }
            let Some(pos) = access
                .child_by_field_name("attribute")
                .and_then(|t| token_position(t, s.as_bytes()))
            else {
                continue;
            };
            if inline_reachable(block, access) {
                let proof = format!("{spelling}(...) -> {class} (import line {at})");
                out.1.insert(pos, (line(receiver), proof, line(func)));
            }
        }
    }
    let end = block_end(block);
    let blocks = std::iter::once(block).chain(
        direct(block)
            .take_while(|n| n.start_byte() < end)
            .filter(|n| matches!(n.kind(), "with_statement" | "for_statement"))
            .filter_map(|n| n.child_by_field_name("body")),
    );
    for b in blocks {
        let loop_body = b.parent().is_some_and(|p| p.kind() == "for_statement");
        let stop = block_end(b);
        // A with binding can outlive its block. A loop may execute zero times.
        let end = if loop_body { stop } else { end };
        for store in direct(b).take_while(|n| n.start_byte() < stop) {
            if store.kind() != "assignment" || store.child_by_field_name("type").is_some() {
                continue;
            }
            let Some(var) = store
                .child_by_field_name("left")
                .filter(|n| n.kind() == "identifier")
            else {
                continue;
            };
            let name = text(var, s);
            // Only the new top-level path needs this filter. The older
            // method path can also see calls inside comprehensions.
            if name == "self" || (owner == func && !receivers.contains(name)) {
                continue;
            }
            let Some(ctor) = store
                .child_by_field_name("right")
                .filter(|n| n.kind() == "call")
                .and_then(|n| n.child_by_field_name("function"))
            else {
                continue;
            };
            let Some((local, spelling, at)) = origin(ctor) else {
                continue;
            };
            if name == local || escapes.contains(name) {
                continue;
            }
            let mut scope = Scope::default();
            scope.invalidate(params, s);
            scope.collect_except(block, s, Some(store));
            if !unshadowed(&scope, name)
                || !unshadowed(&scope, local)
                || !unshadowed(&scope, spelling)
            {
                continue;
            }
            for call in &scope.calls {
                if call.at >= store.end_byte()
                    && call.at < end
                    && call.object == name
                    && call.method == target.name
                {
                    let proof = format!("{name} = {spelling}(...) -> {class} (import line {at})");
                    let dest = if loop_body || lambda || decorated {
                        &mut out.1
                    } else {
                        &mut out.0
                    };
                    dest.insert(call.position.clone(), (line(store), proof, line(func)));
                }
            }
        }
    }
    out
}

// One class declared in this file, or a single direct subclass that
// inherits the selected method without defining or assigning the name.
fn local_field(root: Node<'_>, s: &str, ctor: &str, class: &str, method: &str) -> Option<u32> {
    let item = kids(root)
        .find(|n| n.kind() == "class_definition" && field(*n, "name", s) == Some(ctor))?;
    if ctor != class {
        let child = Owner::inspect(item, s)?;
        if child.base != Some(class)
            || child.members.contains_key(method)
            || child.disabled.contains(method)
            || child.writes.contains_key(method)
            || !kids(root).any(|n| {
                n.kind() == "class_definition"
                    && n.end_byte() <= item.start_byte()
                    && field(n, "name", s) == Some(class)
            })
        {
            return None;
        }
    }
    Some(line(item))
}

// Suppress the extra opt-in hints on visible replacements. This is a
// conservative local veto, not a model of patching or Python dispatch.
pub(super) fn replaced(func: Node<'_>, s: &str) -> bool {
    let mut changes = false;
    children_except_scopes(func.child_by_field_name("body").unwrap_or(func), |n| {
        if n.kind() == "call" {
            if let Some(f) = field(n, "function", s) {
                changes |= matches!(f, "patch" | "patch.object")
                    || f.ends_with(".patch.object")
                    || f.ends_with(".setattr")
                    || f.ends_with(".delattr");
            }
        }
    });
    changes
}

// Reuse the same class-wide vetoes as field review. An assignment is
// displayed as syntax even when its constructor resolves to another class.
pub(super) fn initializer(
    func: Node<'_>,
    obj: Node<'_>,
    call: Node<'_>,
    s: &str,
) -> Option<(usize, String)> {
    let attr = self_attr(obj, s)?;
    let owner = Owner::inspect(func.parent()?.parent()?, s)?;
    if owner.method(field(func, "name", s)?) != Some(func) || local_scope(func, s).is_none() {
        return None;
    }
    let ("__init__", at) = owner.field_origin(attr, call, s)? else {
        return None;
    };
    let (_, ctor) = field_constructor(*owner.writes.get(attr)?, s)?;
    (ctor.len() <= 80).then(|| (at as usize, format!("self.{attr} = {ctor}(…)")))
}

type Witnesses = HashMap<String, (u32, String, u32)>;
#[derive(Default)]
pub(crate) struct Positions {
    pub receiver: Witnesses,
    pub constructed: Witnesses,
    pub context: Witnesses,
    pub local_super: Witnesses,
    pub functions: Witnesses,
}

pub(crate) fn witnesses(
    root: Node<'_>,
    s: &str,
    path: &str,
    node: &CodeNode,
    class: &str,
    package: bool,
    extended: bool,
) -> Positions {
    let mut found = Positions::default();
    if extended && path != node.file_path {
        for func in kids(root)
            .filter(|n| n.kind() == "function_definition" && text(*n, s).contains(&node.name))
        {
            if replaced(func, s) {
                continue;
            }
            let (local, extra) = constructed_locals(func, func, s, path, node, class, package);
            found.functions.extend(local);
            found.functions.extend(extra);
        }
    }
    let out = &mut found.receiver;
    for item in
        kids(root).filter(|n| n.kind() == "class_definition" && text(*n, s).contains(&node.name))
    {
        let Some(owner) = Owner::inspect(item, s) else {
            continue;
        };
        let same = path == node.file_path && owner.name == class;
        let base = owner
            .base
            .and_then(|b| import(item, s, path, b, node, class));
        // Only an earlier, direct base in the same module. target_valid has
        // checked the unique ordinary target definition and its binding.
        let local_base = extended
            && path == node.file_path
            && owner.base == Some(class)
            && node.start_line < line(item);
        let builtin = owner.name != "super"
            && outside(item, s).is_some_and(|scope| unshadowed(&scope, "super"));
        let mut fields = HashMap::new();
        for (&attr, &write) in &owner.writes {
            if let Some((_, ctor)) = field_constructor(write, s) {
                if let Some(at) = import(item, s, path, ctor, node, class) {
                    fields.insert(attr, (ctor, at, false));
                } else if path == node.file_path {
                    if let Some(at) = local_field(root, s, ctor, class, &node.name) {
                        fields.insert(attr, (ctor, at, true));
                    }
                }
            }
        }
        for (&name, &member) in &owner.members {
            let method = owner.method(name);
            let Some(func) = method.or_else(|| decorated_body(member)) else {
                continue;
            };
            if !text(func, s).contains(&node.name) {
                continue;
            }
            let Some(scope) = local_scope(func, s) else {
                continue;
            };
            if path != node.file_path {
                let (ordinary, extra) =
                    constructed_locals(item, func, s, path, node, class, package);
                found.constructed.extend(ordinary);
                found.context.extend(extra);
            }
            if method.is_none() || (!same && base.is_none() && !local_base && fields.is_empty()) {
                continue;
            }
            let Some(block) = func.child_by_field_name("body") else {
                continue;
            };
            // Scope has already checked receiver shadowing, including the
            // first iterable of a comprehension. Only reuse direct self calls.
            if same {
                for call in &scope.calls {
                    if call.object == "self" && call.method == node.name {
                        out.insert(
                            call.position.clone(),
                            (line(item), format!("self -> {class}"), line(func)),
                        );
                    }
                }
            }
            children_except_scopes(block, |n| {
                if n.kind() != "call" {
                    return;
                }
                let Some(access) = n
                    .child_by_field_name("function")
                    .filter(|f| f.kind() == "attribute")
                else {
                    return;
                };
                let Some(token) = access
                    .child_by_field_name("attribute")
                    .filter(|t| text(*t, s) == node.name)
                else {
                    return;
                };
                let Some(receiver) = access.child_by_field_name("object") else {
                    return;
                };
                let witness = match text(receiver, s) {
                    "super()"
                        if builtin
                            && unshadowed(&scope, "super")
                            && unshadowed(&scope, "__class__") =>
                    {
                        if local_base {
                            if !unshadowed(&scope, class) || replaced(func, s) {
                                return;
                            }
                            if let Some(pos) = token_position(token, s.as_bytes()) {
                                found.local_super.insert(
                                    pos,
                                    (
                                        line(item),
                                        format!("super() in {}({class}) -> {class}", owner.name),
                                        line(func),
                                    ),
                                );
                            }
                            return;
                        }
                        let Some(at) = base else { return };
                        (
                            at,
                            format!("super() -> {} -> {class}", owner.base.unwrap_or_default()),
                        )
                    }
                    _ => {
                        let Some(attr) = self_attr(receiver, s) else {
                            return;
                        };
                        let Some((ctor, at, local)) = fields.get(attr) else {
                            return;
                        };
                        let Some((init, decl)) = owner.field_origin(attr, n, s) else {
                            return;
                        };
                        if *local {
                            if let Some(pos) = token_position(token, s.as_bytes()) {
                                let proof = format!(
                                    "{}.{}: self.{attr} = {ctor}(...) -> {class} (class line {at})",
                                    owner.name, init
                                );
                                found.constructed.insert(pos, (decl, proof, line(func)));
                            }
                            return;
                        }
                        (
                            decl,
                            format!(
                                "{}.{}: self.{attr} = {ctor}(...) -> {class} (import line {at})",
                                owner.name, init
                            ),
                        )
                    }
                };
                if let Some(pos) = token_position(token, s.as_bytes()) {
                    out.insert(pos, (witness.0, witness.1, line(func)));
                }
            });
        }
    }
    found
}

/// Supply a conditional site only for an actual inherited method. If the
/// selected class hides the caller too, normal instance lookup won't use it.
pub(crate) fn inherited(
    root: Node<'_>,
    s: &str,
    node: &CodeNode,
    class: &str,
) -> HashMap<String, (u32, String, u32)> {
    let mut out = HashMap::new();
    let Some(item) =
        kids(root).find(|n| n.kind() == "class_definition" && field(*n, "name", s) == Some(class))
    else {
        return out;
    };
    if item.child_by_field_name("superclasses").is_none() {
        return out;
    }
    let Some(child) = Owner::inspect(item, s) else {
        return out;
    };
    let Some(parent_name) = child.base else {
        return out;
    };
    let Some(base) = kids(root).find(|n| {
        n.kind() == "class_definition"
            && n.end_byte() <= item.start_byte()
            && field(*n, "name", s) == Some(parent_name)
    }) else {
        return out;
    };
    let Some(parent) = Owner::inspect(base, s) else {
        return out;
    };
    if parent.base.is_some() || !parent.method(&node.name).is_some_and(|f| first_self(f, s)) {
        return out;
    }
    for &name in parent.members.keys() {
        if child.members.contains_key(name)
            || child.disabled.contains(name)
            || child.writes.contains_key(name)
        {
            continue;
        }
        let Some(func) = parent.method(name) else {
            continue;
        };
        if !text(func, s).contains(&node.name) {
            continue;
        }
        let Some(scope) = local_scope(func, s) else {
            continue;
        };
        for call in scope.calls {
            if call.object == "self" && call.method == node.name {
                let binding = format!(
                    "if self is {class} (line {}), inherited {parent_name}.{name} (line {}) may call {class}.{}",
                    line(item), line(func), node.name
                );
                out.insert(call.position, (line(item), binding, line(func)));
            }
        }
    }
    out
}

/// Builtin super() starts lookup past the selected class. Limit this
/// distinction to unshadowed calls in ordinary child methods.
pub(crate) fn base_call_tokens(
    root: Node<'_>,
    s: &str,
    class_line: u32,
    method: &str,
) -> HashSet<String> {
    let mut out = HashSet::new();
    let Some(item) = kids(root).find(|n| n.kind() == "class_definition" && line(*n) == class_line)
    else {
        return out;
    };
    let Some(owner) = Owner::inspect(item, s) else {
        return out;
    };
    if owner.name == "super" || !outside(item, s).is_some_and(|scope| unshadowed(&scope, "super")) {
        return out;
    }
    for &name in owner.members.keys() {
        let Some(func) = owner.method(name) else {
            continue;
        };
        let Some(scope) = local_scope(func, s) else {
            continue;
        };
        if !unshadowed(&scope, "super") || !unshadowed(&scope, "__class__") {
            continue;
        }
        let Some(block) = func.child_by_field_name("body") else {
            continue;
        };
        children_except_scopes(block, |call| {
            if call.kind() != "call" {
                return;
            }
            let Some(access) = call
                .child_by_field_name("function")
                .filter(|a| a.kind() == "attribute")
            else {
                return;
            };
            if field(access, "object", s) != Some("super()")
                || field(access, "attribute", s) != Some(method)
            {
                return;
            }
            if let Some(pos) = access
                .child_by_field_name("attribute")
                .and_then(|token| token_position(token, s.as_bytes()))
            {
                out.insert(pos);
            }
        });
    }
    out
}

#[path = "python_field_copy.rs"]
mod field_copy;
pub(super) use field_copy::projected_calls;

#[path = "python_package.rs"]
pub(super) mod package;
