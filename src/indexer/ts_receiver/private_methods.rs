//! Recover class-local calls to private TS implementations in a module that
//! also contains unrelated subclasses or dictionary writes. "private" alone
//! is not a proof. Require an unextended, directly exported class, no value
//! use of its constructor, and no write through the receiver or its aliases.
//! Reuse lexical token matching and the ordinary cross-module override gates.
use super::{common_keys, has, lexical, named, text, CodeNode, HashMap, HashSet, Node};

fn local_slots<'s>(
    body: Node<'_>,
    s: &'s str,
    methods: &HashMap<(u32, u32), &'s CodeNode>,
) -> Option<(HashSet<&'s str>, HashSet<&'s str>)> {
    let mut slots = HashSet::new();
    let mut dictionaries = HashSet::new();
    let mut seen = HashMap::new();
    for item in named(body) {
        let id = item.child_by_field_name("name")?;
        if id.kind() != "property_identifier" || has(item, &["decorator", "override_modifier"]) {
            return None;
        }
        if has(item, &["static"]) {
            continue;
        }
        let name = text(id, s);
        if name == "constructor" {
            if named(item.child_by_field_name("parameters")?).any(|p| {
                has(
                    p,
                    &[
                        "decorator",
                        "readonly",
                        "accessibility_modifier",
                        "override_modifier",
                    ],
                )
            }) {
                return None;
            }
            continue;
        }
        let accessor = has(item, &["get", "set"]);
        // A getter/setter pair can share a name. A field or method may not.
        if seen
            .insert(name, accessor)
            .is_some_and(|previous| !(previous && accessor))
        {
            return None;
        }
        if item.kind() == "public_field_definition"
            && has(item, &["readonly"])
            && item
                .child_by_field_name("value")
                .is_some_and(|v| v.kind() == "object" && named(v).next().is_none())
        {
            dictionaries.insert(name);
        }
        if item.kind() == "method_definition"
            && !accessor
            && !matches!(name, "Infinity" | "NaN")
            && !has(item, &["?", "abstract", "declare"])
            && named(item).any(|k| k.kind() == "accessibility_modifier" && text(k, s) == "private")
        {
            let at = item.start_position();
            if let Some(m) = methods
                .get(&(at.row as u32 + 1, at.column as u32))
                .filter(|m| m.name == name)
            {
                slots.insert(m.id.as_str());
            }
        }
    }
    (!slots.is_empty()).then_some((slots, dictionaries))
}

fn local_body(body: Node<'_>, s: &str, dictionaries: &HashSet<&str>) -> Option<()> {
    let mut todo = vec![body];
    while let Some(n) = todo.pop() {
        todo.extend(named(n));
        match n.kind() {
            "this" => {
                let p = n.parent()?;
                if p.kind() != "return_statement"
                    && !(p.kind() == "member_expression"
                        && p.child_by_field_name("object") == Some(n))
                {
                    return None;
                }
            }
            "class" | "class_declaration" | "class_static_block" | "decorator"
            | "with_statement" => return None,

            "assignment_expression"
            | "augmented_assignment_expression"
            | "for_in_statement"
            | "update_expression"
            | "unary_expression" => {
                if n.kind() == "unary_expression" && !has(n, &["delete"]) {
                    continue;
                }
                let lhs = n
                    .child_by_field_name("left")
                    .or_else(|| n.child_by_field_name("argument"))?;
                match lhs.kind() {
                    "identifier" => (),
                    "array_pattern"
                        if n.kind() == "for_in_statement"
                            && has(n, &["const", "let"])
                            && named(lhs).all(|k| k.kind() == "identifier") => {}
                    "member_expression"
                        if !dictionaries
                            .contains(text(lhs.child_by_field_name("property")?, s)) => {}
                    "subscript_expression" => {
                        if common_keys::numeric(lhs.child_by_field_name("index")?) {
                            continue;
                        }
                        let obj = lhs.child_by_field_name("object")?;
                        if obj.kind() != "member_expression"
                            || obj.child_by_field_name("object")?.kind() != "this"
                            || !dictionaries.contains(text(obj.child_by_field_name("property")?, s))
                        {
                            return None;
                        }
                    }
                    _ => return None,
                }
            }
            "call_expression"
                if n.child_by_field_name("function")
                    .is_some_and(|f| f.kind() == "subscript_expression") =>
            {
                return None
            }
            _ => (),
        }
    }
    Some(())
}

pub(super) fn recover(
    root: Node<'_>,
    s: &str,
    nodes: &[CodeNode],
    sites: &HashMap<String, lexical::Site>,
    out: &mut HashMap<String, String>,
) {
    if sites.is_empty()
        || !s.contains("private")
        || !s.contains("export")
        || s.len() > 256 * 1024
        || root.descendant_count() > 80_000
        || s.contains("\\u")
        || s.contains("\\x")
    {
        return;
    }
    let mut values = HashSet::new();
    let mut names = HashSet::new();
    let mut todo = vec![root];
    while let Some(n) = todo.pop() {
        if n.kind() == "type_query" {
            continue;
        }
        todo.extend(named(n));
        match n.kind() {
            "class_declaration" | "abstract_class_declaration" | "interface_declaration" => {
                if let Some(id) = n.child_by_field_name("name") {
                    if !names.insert(text(id, s)) {
                        values.insert(text(id, s));
                    }
                }
            }
            "decorator"
            | "with_statement"
            | "internal_module"
            | "ambient_declaration"
            | "class_static_block" => return,
            "subscript_expression"
                if n.child_by_field_name("object")
                    .is_some_and(|x| matches!(text(x, s), "Object" | "Reflect")) =>
            {
                return
            }
            "identifier"
            | "property_identifier"
            | "shorthand_property_identifier_pattern"
            | "shorthand_property_identifier"
            | "string_fragment" => {
                let key = text(n, s);
                if matches!(
                    key,
                    "eval"
                        | "prototype"
                        | "__proto__"
                        | "setPrototypeOf"
                        | "getPrototypeOf"
                        | "defineProperty"
                        | "defineProperties"
                        | "__defineGetter__"
                        | "__defineSetter__"
                        | "Reflect"
                        | "Proxy"
                ) || matches!(key, "assign" | "constructor")
                    && !n.parent().is_some_and(|p| {
                        p.kind() == "method_definition" && p.child_by_field_name("name") == Some(n)
                    })
                {
                    return;
                }
                if !matches!(n.kind(), "property_identifier" | "string_fragment") {
                    values.insert(key);
                }
            }
            _ => (),
        }
    }
    let methods = nodes
        .iter()
        .filter(|n| n.kind == super::NodeKind::Method)
        .map(|n| ((n.start_line, n.start_column), n))
        .collect();
    let mut allowed = HashSet::new();
    for exp in named(root).filter(|n| n.kind() == "export_statement") {
        let Some(class) = exp
            .child_by_field_name("declaration")
            .filter(|c| c.kind() == "class_declaration")
        else {
            continue;
        };
        let (Some(name), Some(body)) = (
            class.child_by_field_name("name"),
            class.child_by_field_name("body"),
        ) else {
            continue;
        };
        if values.contains(text(name, s))
            || named(class).any(|h| h.kind() == "class_heritage")
            || super::exposes_receiver(body, s)
        {
            continue;
        }
        if let Some((slots, dictionaries)) = local_slots(body, s, &methods) {
            if local_body(body, s, &dictionaries).is_some() {
                allowed.extend(slots);
            }
        }
    }
    for (pos, site) in sites {
        if site.doc_line.is_none() && allowed.contains(site.id.as_str()) {
            out.insert(pos.clone(), site.id.clone());
        }
    }
}
