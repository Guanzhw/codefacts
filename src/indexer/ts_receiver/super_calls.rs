//! A direct super call starts at the enclosing class's parent, regardless
//! of the concrete instance's overrides. Only use local, unexported chains
//! of plain class declarations. A field or accessor hides deeper methods.
use super::{
    enclosing_method, has, named, receiver_method, text, CodeNode, HashMap, HashSet, Node, NodeKind,
};
use crate::indexer::extractor::token_position;

struct Class<'a> {
    at: usize,
    base: Option<&'a str>,
    slots: HashMap<&'a str, Option<&'a str>>,
}

fn inspect_class<'a>(
    class: Node<'_>,
    s: &'a str,
    methods: &HashMap<(u32, u32), &'a CodeNode>,
) -> Option<Class<'a>> {
    if has(class, &["decorator"]) {
        return None;
    }
    let mut base = None;
    for clause in named(class)
        .filter(|h| h.kind() == "class_heritage")
        .flat_map(named)
    {
        if clause.kind() != "extends_clause" || base.is_some() {
            return None;
        }
        let id = clause.child_by_field_name("value")?;
        if id.kind() != "identifier" {
            return None;
        }
        base = Some(text(id, s));
    }
    let mut slots = HashMap::new();
    for item in named(class.child_by_field_name("body")?) {
        let id = item.child_by_field_name("name")?;
        if id.kind() != "property_identifier" || has(item, &["decorator"]) {
            return None;
        }
        if has(item, &["static"]) {
            continue;
        }
        let name = text(id, s);
        if name == "constructor" {
            for p in named(item.child_by_field_name("parameters")?) {
                if has(
                    p,
                    &["accessibility_modifier", "readonly", "override_modifier"],
                ) {
                    slots.insert(text(p.child_by_field_name("pattern")?, s), None);
                }
            }
            continue;
        }
        let pos = item.start_position();
        let implementation = methods
            .get(&(pos.row as u32 + 1, pos.column as u32))
            .filter(|m| {
                m.name == name
                    && item.kind() == "method_definition"
                    && !has(item, &["get", "set", "?", "abstract", "declare"])
                    && !named(item)
                        .any(|n| n.kind() == "accessibility_modifier" && text(n, s) == "private")
            })
            .map(|m| m.id.as_str());
        slots
            .entry(name)
            .and_modify(|p| *p = None)
            .or_insert(implementation);
    }
    Some(Class {
        at: class.start_byte(),
        base,
        slots,
    })
}

fn resolve<'a>(
    mut owner: &'a str,
    key: &str,
    classes: &HashMap<&str, Class<'a>>,
    blocked: &HashSet<&str>,
) -> Option<&'a str> {
    let mut last = usize::MAX;
    let mut result = None;
    for _ in 0..16 {
        if blocked.contains(owner) {
            return None;
        }
        let class = classes.get(owner)?;
        if class.at >= last {
            return None;
        }
        if last != usize::MAX && result.is_none() {
            if let Some(slot) = class.slots.get(key) {
                result = Some((*slot)?);
            }
        }
        last = class.at;
        let Some(parent) = class.base else {
            return result;
        };
        owner = parent;
    }
    None
}

pub(super) fn inspect(
    root: Node<'_>,
    s: &str,
    nodes: &[CodeNode],
) -> Option<HashMap<String, String>> {
    if !s.contains("super")
        || !s.contains("extends")
        || s.len() > 256 * 1024
        || root.descendant_count() > 80_000
        || !named(root).any(|d| matches!(d.kind(), "export_statement" | "import_statement"))
    {
        return None;
    }
    let methods = nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Method)
        .map(|n| ((n.start_line, n.start_column), n))
        .collect();
    let mut classes = HashMap::new();
    let mut bodies = HashMap::new();
    let mut blocked = HashSet::new();
    for stmt in named(root) {
        let class = stmt.child_by_field_name("declaration").unwrap_or(stmt);
        if let Some(id) = class.child_by_field_name("name") {
            let owner = text(id, s);
            if stmt == class
                && matches!(
                    class.kind(),
                    "class_declaration" | "abstract_class_declaration"
                )
            {
                if let Some(def) = inspect_class(class, s, &methods) {
                    bodies.insert(class.child_by_field_name("body")?.id(), owner);
                    if classes.insert(owner, def).is_none() {
                        continue;
                    }
                }
            }
            blocked.insert(owner);
        }
    }
    if classes.len() < 2 {
        return None;
    }
    let mut pending = vec![root];
    let mut calls = Vec::new();
    while let Some(n) = pending.pop() {
        pending.extend(named(n));
        match n.kind() {
            "class_static_block"
            | "with_statement"
            | "decorator"
            | "internal_module"
            | "ambient_declaration" => return None,
            "identifier"
            | "type_identifier"
            | "property_identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern" => {
                let k = text(n, s);
                if k.contains('\\')
                    || matches!(
                        k,
                        "prototype"
                            | "__proto__"
                            | "eval"
                            | "Reflect"
                            | "Proxy"
                            | "setPrototypeOf"
                            | "defineProperty"
                            | "defineProperties"
                            | "getPrototypeOf"
                            | "__defineGetter__"
                            | "__defineSetter__"
                    )
                {
                    return None;
                }
                if n.kind() == "property_identifier" {
                    if k == "constructor" && n.parent()?.kind() != "method_definition" {
                        return None;
                    }
                    continue;
                }
                if n.kind() == "type_identifier" || !classes.contains_key(k) {
                    continue;
                }
                let p = n.parent()?;
                if !((p.kind() == "new_expression"
                    && p.child_by_field_name("constructor") == Some(n))
                    || (p.kind() == "extends_clause" && p.child_by_field_name("value") == Some(n))
                    || (p.kind() == "binary_expression"
                        && has(p, &["instanceof"])
                        && p.child_by_field_name("right") == Some(n))
                    || p.kind() == "type_query")
                {
                    blocked.insert(k);
                }
            }
            "string_fragment"
                if matches!(text(n, s), "prototype" | "__proto__" | "constructor") =>
            {
                return None
            }
            "super" => {
                let Some(key) = receiver_method(n) else {
                    continue;
                };
                let Some(body) = enclosing_method(n).and_then(|p| p.parent()) else {
                    continue;
                };
                if let Some(&owner) = bodies.get(&body.id()) {
                    calls.push((owner, key))
                }
            }
            _ => (),
        }
    }
    let mut sites = HashMap::new();
    for (owner, token) in calls {
        if let Some(target) = resolve(owner, text(token, s), &classes, &blocked) {
            sites.insert(token_position(token, s.as_bytes())?, target.to_owned());
        }
    }
    Some(sites)
}
