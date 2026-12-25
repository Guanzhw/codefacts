//! Resolve only the method accessed on an immediate new expression.
//! No flow through instance variables or a constructor's return value.
use super::super::{
    common_class::{identifier, own, single},
    common_keys::{path_for, spec},
    with_parent,
};
use super::{has, named, receiver_method, text, token_position, HashMap, HashSet, Node, Targets};

// The constructor can store ordinary values in separate data fields.
// Nothing can escape, replace the instance, invoke a setter or hide a
// declared method before the call. Do not rely on type annotations.
pub(super) fn plain(class: Node<'_>, s: &str) -> bool {
    fn check(class: Node<'_>, s: &str) -> Option<()> {
        if named(class).any(|n| n.kind() == "class_heritage") || has(class, &["decorator"]) {
            return None;
        }
        let mut names = HashSet::new();
        let mut constructor = None;
        for member in named(class.child_by_field_name("body")?) {
            let prop = member.child_by_field_name("name")?;
            if member.kind() != "method_definition"
                || prop.kind() != "property_identifier"
                || has(member, &["static", "get", "set", "decorator"])
            {
                return None;
            }
            let key = text(prop, s);
            if !names.insert(key) {
                return None;
            }
            if key == "constructor" {
                constructor = Some(member);
            } else if !own(key) {
                return None;
            }
        }
        let Some(ctor) = constructor else {
            return Some(());
        };
        let mut args = HashSet::new();
        for arg in named(ctor.child_by_field_name("parameters")?) {
            if arg.kind() != "identifier" || !args.insert(text(arg, s)) {
                return None;
            }
        }
        for stmt in named(ctor.child_by_field_name("body")?) {
            let a = single(stmt)?;
            if stmt.kind() != "expression_statement" || a.kind() != "assignment_expression" {
                return None;
            }
            let field = a.child_by_field_name("left")?;
            let property = field.child_by_field_name("property")?;
            let key = text(property, s);
            if field.kind() != "member_expression"
                || field.child_by_field_name("object")?.kind() != "this"
                || property.kind() != "property_identifier"
                || !own(key)
                || names.contains(key)
            {
                return None;
            }
            let value = a.child_by_field_name("right")?;
            match value.kind() {
                "identifier" if args.contains(text(value, s)) => (),
                "null" | "number" | "true" | "false" | "string" => (),
                _ => return None,
            }
        }
        Some(())
    }
    check(class, s).is_some()
}

// Other literal spellings can invalidate evidence, even when they
// cannot establish the import identity needed for a new edge.
fn literal_load(call: Node<'_>, path: &str, s: &str) -> Option<String> {
    let first = named(call.child_by_field_name("arguments")?).next()?;
    if !matches!(first.kind(), "string" | "template_string") {
        return None;
    }
    let fragment = single(first)?;
    if fragment.kind() != "string_fragment" {
        return None;
    }
    path_for(path, text(fragment, s))
}

// An unrelated file may expose the constructor or its prototype even
// when its own calls are not resolvable. Record only vetoes here. A
// changed consumer must invalidate existing calls in other files.
pub(in crate::indexer::ts_receiver) fn escapes(root: Node<'_>, path: &str, s: &str) -> Vec<String> {
    if !s.contains("require") && !s.contains("import") && !s.contains("from") {
        return Vec::new();
    }
    // Cap the serialized paths as well as traversal. A single
    // empty module is a veto for the proof, never a resolution.
    const LIMIT: usize = 1 << 20;
    if root.descendant_count() > 240_000 || s.len() > LIMIT {
        return vec![String::new()];
    }
    let mut budget = LIMIT;
    let mut imports = HashMap::<&str, Vec<(usize, String)>>::new();
    let mut blocked = HashSet::new();
    let mut uncertain = root.has_error() || s.contains("\\u") || s.contains("\\x");
    for (n, up) in with_parent(root) {
        if matches!(
            n.kind(),
            "import_statement" | "export_statement" | "call_expression"
        ) {
            let Some(remaining) = budget.checked_sub(path.len() + 8) else {
                return vec![String::new()];
            };
            budget = remaining;
        }
        match n.kind() {
            "import_statement" | "export_statement" => {
                if let Some(file) = n
                    .child_by_field_name("source")
                    .and_then(single)
                    .and_then(|q| path_for(path, text(q, s)))
                {
                    blocked.insert(file);
                }
            }
            "call_expression" => {
                let Some(func) = n.child_by_field_name("function") else {
                    continue;
                };
                if func.kind() == "import"
                    || func
                        .child_by_field_name("property")
                        .is_some_and(|q| text(q, s) == "require")
                    || matches!(text(func, s), "module['require']" | "module[\"require\"]")
                {
                    if let Some(file) = literal_load(n, path, s) {
                        blocked.insert(file);
                    }
                }
            }
            "property_identifier"
                if matches!(
                    text(n, s),
                    "getPrototypeOf" | "setPrototypeOf" | "__proto__" | "require" | "createRequire"
                ) =>
            {
                uncertain = true
            }
            "with_statement" => uncertain = true,
            _ if identifier(n)
                && matches!(
                    text(n, s),
                    "Function" | "eval" | "arguments" | "createRequire" | "mainModule"
                ) =>
            {
                uncertain = true
            }
            "identifier" if text(n, s) == "require" => {
                let Some(call) = up else {
                    continue;
                };
                if resolver(n, call, s) {
                    continue;
                }
                let Some(raw) = spec(call, s) else {
                    if let Some(module) = literal_load(call, path, s) {
                        blocked.insert(module);
                    }
                    uncertain = true;
                    continue;
                };
                let Some(module) = path_for(path, raw) else {
                    continue;
                };
                if let Some((id, _)) = binding(call) {
                    imports
                        .entry(text(id, s))
                        .or_default()
                        .push((id.start_byte(), module))
                } else {
                    blocked.insert(module);
                }
            }
            _ => (),
        }
    }
    if !imports.is_empty() {
        let mut deny = HashSet::new();
        if !uncertain {
            for (n, parent) in with_parent(root) {
                if !identifier(n) {
                    continue;
                }
                let key = text(n, s);
                let Some(entries) = imports.get(key) else {
                    continue;
                };
                if deny.contains(key) {
                    continue;
                }
                if entries.len() > 32 {
                    deny.insert(key);
                    continue;
                }
                if entries.iter().any(|(at, _)| *at == n.start_byte()) {
                    continue;
                }
                if let Some(new) = parent.filter(|v| {
                    v.kind() == "new_expression" && v.child_by_field_name("constructor") == Some(n)
                }) {
                    if receiver_method(new).is_some() {
                        continue;
                    }
                }
                // Direct prototype writes to a different named slot are
                // decided by the existing per-key mutation check.
                if named_write(n, s) {
                    continue;
                }
                deny.insert(key);
            }
        }
        for (key, values) in imports {
            if uncertain || deny.contains(key) {
                blocked.extend(values.into_iter().map(|(_, module)| module));
            }
        }
    }
    let mut out = blocked.into_iter().collect::<Vec<_>>();
    out.sort_unstable();
    out
}

fn named_write(n: Node<'_>, s: &str) -> bool {
    let Some(proto) = n.parent() else {
        return false;
    };
    let Some(member) = proto.parent() else {
        return false;
    };
    let Some(assign) = member.parent() else {
        return false;
    };
    proto.kind() == "member_expression"
        && proto.child_by_field_name("object") == Some(n)
        && proto
            .child_by_field_name("property")
            .is_some_and(|p| text(p, s) == "prototype")
        && member.kind() == "member_expression"
        && member.child_by_field_name("object") == Some(proto)
        && member
            .child_by_field_name("property")
            .is_some_and(|p| own(text(p, s)))
        && assign.kind() == "assignment_expression"
        && assign.child_by_field_name("left") == Some(member)
}

fn binding(call: Node<'_>) -> Option<(Node<'_>, Node<'_>)> {
    let var = call.parent()?;
    if var.kind() != "variable_declarator" || var.child_by_field_name("value") != Some(call) {
        return None;
    }
    let decl = var.parent()?;
    if decl.kind() != "lexical_declaration" || !has(decl, &["const"]) {
        return None;
    }
    let scope = decl.parent()?;
    if !matches!(scope.kind(), "program" | "statement_block") {
        return None;
    }
    let name = var
        .child_by_field_name("name")
        .filter(|id| id.kind() == "identifier")?;
    Some((name, scope))
}

fn resolver(n: Node<'_>, call: Node<'_>, s: &str) -> bool {
    call.kind() == "member_expression"
        && call.child_by_field_name("object") == Some(n)
        && call
            .child_by_field_name("property")
            .is_some_and(|p| text(p, s) == "resolve")
        && receiver_method(n).is_some()
}

#[derive(Default)]
struct Uses<'t> {
    imports: Vec<(Node<'t>, usize, String)>,
    calls: Vec<Node<'t>>,
    blocked: bool,
}

// A local const is usable only inside its own block, after its
// declaration. Reused identifiers in disjoint blocks are independent.
// A competing binding, write or escape vetoes the spelling.
pub(super) fn sites(root: Node<'_>, path: &str, s: &str) -> Option<HashMap<String, String>> {
    if !path.ends_with(".js")
        || !s.contains("new")
        || !s.contains("require")
        || s.contains("\\u")
        || s.contains("\\x")
        || s.len() > 256 * 1024
        || root.descendant_count() > 60_000
        || root.has_error()
    {
        return None;
    }
    let mut uses = HashMap::<&str, Uses<'_>>::new();
    for (n, parent) in with_parent(root) {
        if matches!(
            n.kind(),
            "import_statement" | "export_statement" | "with_statement"
        ) {
            return None;
        }
        if !identifier(n) {
            continue;
        }
        let word = text(n, s);
        if word == "module"
            && !parent
                .is_some_and(|p| p.kind() == "member_expression" && text(p, s) == "module.exports")
        {
            return None;
        }
        if matches!(
            word,
            "eval" | "Function" | "createRequire" | "mainModule" | "arguments"
        ) {
            return None;
        }
        if word != "require" {
            continue;
        }
        let call = parent?;
        // Only the invocation of Node's path resolver is independent
        // of the loaded value. Assigning, aliasing or using require.cache
        // still makes the loader uncertain.
        if resolver(n, call, s) {
            continue;
        }
        if call.child_by_field_name("function") != Some(n) || has(call, &["optional_chain", "?."]) {
            return None;
        }
        let raw = spec(call, s)?;
        let Some(module) = path_for(path, raw) else {
            continue;
        };
        // A single const statement may initialize independent bindings.
        // Match the exact declarator, never another entry to its left.
        let Some((name, scope)) = binding(call) else {
            continue;
        };
        let entry = uses.entry(text(name, s)).or_default();
        if entry.imports.len() >= 32 {
            entry.blocked = true;
            continue;
        }
        entry.imports.push((scope, name.start_byte(), module));
    }
    if uses.is_empty() {
        return None;
    }
    for (n, parent) in with_parent(root) {
        if !identifier(n) {
            continue;
        }
        let Some(entry) = uses.get_mut(text(n, s)) else {
            continue;
        };
        if entry.blocked
            || entry
                .imports
                .iter()
                .any(|(_, pos, _)| *pos == n.start_byte())
        {
            continue;
        }
        let new = parent?;
        if new.kind() != "new_expression" || new.child_by_field_name("constructor") != Some(n) {
            entry.blocked = true;
            continue;
        }
        if let Some(prop) = receiver_method(new).filter(|q| own(text(*q, s))) {
            entry.calls.push(prop);
        } else {
            entry.blocked = true;
        }
    }
    let mut out = HashMap::new();
    let mut bytes = 1_usize << 20;
    for mut entry in uses
        .into_values()
        .filter(|u| !u.blocked && !u.calls.is_empty())
    {
        entry
            .imports
            .sort_unstable_by_key(|(scope, _, _)| scope.start_byte());
        if entry
            .imports
            .windows(2)
            .any(|pair| pair[0].0.end_byte() > pair[1].0.start_byte())
        {
            continue;
        }
        for prop in entry.calls {
            let Some((_, _, module)) = entry.imports.iter().find(|(scope, pos, _)| {
                *pos < prop.start_byte() && scope.end_byte() >= prop.end_byte()
            }) else {
                continue;
            };
            if let Some(key) = token_position(prop, s.as_bytes()) {
                bytes = bytes.checked_sub(module.len() + key.len())?;
                out.insert(key, module.clone());
            }
        }
    }
    Some(out)
}

impl Targets {
    pub(in crate::indexer::ts_receiver) fn new_method(
        &self,
        caller: &str,
        module: &str,
        method: &str,
    ) -> Option<&str> {
        if self.new_veto.contains("") || self.new_veto.contains(module) {
            return None;
        }
        let (id, _, owner) = self.common_owner(caller, module, method)?;
        (owner.constructible && owner.helper.is_none()).then_some(id)
    }
}
