//! Value imports only. An immediately invoked member on a new unaliased
//! local has stronger evidence than a type annotation. Keep this check
//! separate from the conditional review and from ordinary file imports.
use super::{has, named, text, token_position, HashMap, HashSet, Names, Node, Targets, TypeRef};

pub(super) fn runtime_name(n: Node<'_>) -> bool {
    matches!(
        n.kind(),
        "identifier" | "shorthand_property_identifier" | "shorthand_property_identifier_pattern"
    )
}

// Only an unambiguous, direct export can be used as a constructor. Reject
// inheritance, decorators, custom construction, instance escapes before
// initialization and any parameter property hiding an own method.
pub(super) fn stable_classes<'s>(root: Node<'_>, s: &'s str) -> HashSet<&'s str> {
    let mut classes = HashSet::new();
    let mut rejected = HashSet::new();
    if [
        "defineProperty",
        "defineProperties",
        "setPrototypeOf",
        "__defineGetter__",
        "__defineSetter__",
    ]
    .iter()
    .any(|word| s.contains(word))
    {
        return classes;
    }
    if !s.contains("class") || !s.contains("export") || root.descendant_count() > 60_000 {
        return classes;
    }
    for stmt in named(root)
        .filter(|n| n.kind() == "export_statement" && !has(*n, &["decorator", "default"]))
    {
        if let Some(class) = stmt
            .child_by_field_name("declaration")
            .filter(|n| n.kind() == "class_declaration")
        {
            if let Some(name) = stable_class(class, s) {
                classes.insert(name);
            }
        }
    }
    if classes.is_empty() {
        return classes;
    }
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        stack.extend(named(n));
        if matches!(
            n.kind(),
            "with_statement" | "internal_module" | "class_static_block"
        ) {
            return HashSet::new();
        }
        if !runtime_name(n) {
            continue;
        }
        let k = text(n, s);
        if k == "eval" || k.contains('\\') {
            return HashSet::new();
        }
        if classes.contains(k)
            && n.parent().is_none_or(|p| {
                p.kind() != "new_expression" || p.child_by_field_name("constructor") != Some(n)
            })
        {
            rejected.insert(k);
        }
    }
    classes.retain(|k| !rejected.contains(k));
    classes
}

fn stable_class<'s>(class: Node<'_>, s: &'s str) -> Option<&'s str> {
    if has(class, &["decorator", "class_heritage"]) {
        return None;
    }
    let mut keys = HashSet::new();
    for item in named(class.child_by_field_name("body")?) {
        let key = item.child_by_field_name("name")?;
        if key.kind() != "property_identifier"
            || has(item, &["decorator", "static", "accessor", "get", "set"])
        {
            return None;
        }
        let name = text(key, s);
        if !keys.insert(name) || matches!(name, "prototype" | "__proto__") {
            return None;
        }
        match item.kind() {
            "method_definition" if name == "constructor" => {
                if named(item.child_by_field_name("body")?).next().is_some() {
                    return None;
                }
                for p in named(item.child_by_field_name("parameters")?) {
                    let id = p.child_by_field_name("pattern")?;
                    if id.kind() != "identifier"
                        || p.child_by_field_name("value").is_some()
                        || has(p, &["decorator", "override_modifier"])
                    {
                        return None;
                    }
                    if has(p, &["accessibility_modifier", "readonly"])
                        && (!keys.insert(text(id, s))
                            || matches!(text(id, s), "__proto__" | "prototype"))
                    {
                        return None;
                    }
                }
            }
            "method_definition" => {}
            "public_field_definition" => {
                let mut stack = vec![item];
                while let Some(n) = stack.pop() {
                    if matches!(n.kind(), "this" | "super" | "class" | "decorator") {
                        return None;
                    }
                    stack.extend(named(n));
                }
            }
            _ => return None,
        }
    }
    Some(text(class.child_by_field_name("name")?, s))
}

// Admit only the next return/expression statement in the same block.
// This avoids copying a proof past callbacks, reassignment or async gaps.
fn next_call<'a>(init: Node<'a>, s: &str) -> Option<Node<'a>> {
    let decl = init.parent()?;
    let stmt = decl.parent()?;
    let local = decl.child_by_field_name("name")?;
    if decl.kind() != "variable_declarator"
        || decl.child_by_field_name("value")? != init
        || decl.child_by_field_name("type").is_some()
        || local.kind() != "identifier"
        || stmt.kind() != "lexical_declaration"
        || !has(stmt, &["const"])
        || named(stmt).count() != 1
        || stmt.parent()?.kind() != "statement_block"
    {
        return None;
    }
    let mut next = stmt.next_named_sibling()?;
    while next.is_extra() {
        next = next.next_named_sibling()?;
    }
    if !matches!(next.kind(), "return_statement" | "expression_statement") {
        return None;
    }
    let call = named(next).next()?;
    if call.kind() != "call_expression" {
        return None;
    }
    let id = call
        .child_by_field_name("function")?
        .child_by_field_name("object")?;
    if id.kind() != "identifier" || text(id, s) != text(local, s) {
        return None;
    }
    let token = super::super::receiver_method(id)?;
    let mut stack = vec![call.child_by_field_name("arguments")?];
    while let Some(n) = stack.pop() {
        if runtime_name(n) && text(n, s) == text(id, s) {
            return None;
        }
        stack.extend(named(n));
    }
    Some(token)
}

pub(super) fn collect(
    root: Node<'_>,
    s: &str,
    names: &Names<'_>,
    sites: &mut HashMap<String, String>,
    returned: &mut HashMap<String, String>,
) {
    if !s.contains("import") || root.descendant_count() > 60_000 {
        return;
    }
    let mut imports = HashMap::new();
    for stmt in named(root).filter(|n| n.kind() == "import_statement" && !has(*n, &["type"])) {
        for spec in named(stmt)
            .filter(|n| n.kind() == "import_clause")
            .flat_map(named)
            .filter(|n| n.kind() == "named_imports")
            .flat_map(named)
            .filter(|n| n.kind() == "import_specifier" && !has(*n, &["type"]))
        {
            let Some(id) = spec
                .child_by_field_name("alias")
                .or_else(|| spec.child_by_field_name("name"))
            else {
                continue;
            };
            let key = text(id, s);
            if let Some(Some(ty)) = names.get(key) {
                if ty.module.is_some() {
                    imports.insert(key, (id, ty));
                }
            }
        }
    }
    if imports.is_empty() {
        return;
    }
    let mut stack = vec![root];
    // Apply the same binding vetoes to constructors and ordinary calls.
    // Mixing the two syntaxes invalidates either proof for that import.
    let mut uses = Vec::new();
    let mut factories = HashSet::new();
    let mut constructors = HashSet::new();
    while let Some(n) = stack.pop() {
        stack.extend(named(n));
        if matches!(
            n.kind(),
            "with_statement"
                | "internal_module"
                | "ambient_declaration"
                | "decorator"
                | "class_static_block"
        ) {
            return;
        }
        if n.kind() == "type_identifier"
            && n.parent().is_some_and(|p| {
                matches!(
                    p.kind(),
                    "class"
                        | "class_declaration"
                        | "abstract_class_declaration"
                        | "enum_declaration"
                )
            })
        {
            imports.remove(text(n, s));
            continue;
        }
        if !runtime_name(n) {
            continue;
        }
        let key = text(n, s);
        if key == "eval" || key.contains('\\') {
            return;
        }
        let Some(&(id, _)) = imports.get(key) else {
            continue;
        };
        if n == id {
            continue;
        }
        if let Some(call) = n.parent().filter(|p| {
            p.kind() == "call_expression" && p.child_by_field_name("function") == Some(n)
        }) {
            factories.insert(key);
            // A write through another call may change a shared result.
            if !super::safe_read(call, s) {
                imports.remove(key);
                continue;
            }
            if let Some(token) = super::result::direct(call) {
                uses.push((key, token, true));
            }
            continue;
        }
        let Some(init) = n.parent().filter(|p| {
            p.kind() == "new_expression" && p.child_by_field_name("constructor") == Some(n)
        }) else {
            imports.remove(key);
            continue;
        };
        constructors.insert(key);
        // A direct call on the allocation has no intervening use. Require
        // explicit constructor arguments to exclude JS new-precedence traps.
        let direct = init
            .child_by_field_name("arguments")
            .and_then(|_| super::super::receiver_method(init));
        if let Some(token) = direct.or_else(|| next_call(init, s)) {
            uses.push((key, token, false))
        }
    }
    for (key, token, result) in uses {
        if factories.contains(key) && constructors.contains(key) {
            continue;
        }
        let Some((_, ty)) = imports.get(key) else {
            continue;
        };
        if let (Some(pos), Ok(raw)) = (
            token_position(token, s.as_bytes()),
            serde_json::to_string(ty),
        ) {
            if result {
                returned.insert(pos, raw);
            } else {
                sites.insert(pos, raw);
            }
        }
    }
}

impl Targets {
    pub(in crate::indexer::ts_receiver) fn named_instance_method(
        &self,
        path: &str,
        raw: &str,
        name: &str,
    ) -> Option<&str> {
        let ty: TypeRef = serde_json::from_str(raw).ok()?;
        let (file, owner) = self.declared_type(path, &ty)?;
        if ty.import.is_none() || !owner.constructible || self.overrides.mutated(file, name, false)
        {
            return None;
        }
        owner.methods.get(name).map(String::as_str)
    }
}
