//! A class field with a single constructor assignment can point to a
//! declared type. Neither its type nor the assignment proves dispatch.
use super::super::enclosing_method;
use super::{
    annotation, has, line, named, receiver_method, safe_read, text, token_position, HashMap,
    HashSet, Names, Node, Use,
};

fn assignment<'t>(n: Node<'t>, body: Node<'t>) -> Option<Node<'t>> {
    let p = n.parent()?;
    let stmt = p.parent()?;
    (p.kind() == "assignment_expression"
        && p.child_by_field_name("left") == Some(n)
        && stmt.kind() == "expression_statement"
        && stmt.parent() == Some(body))
    .then_some(p)
}

fn method(n: Node<'_>) -> Option<Node<'_>> {
    let f = enclosing_method(n)?;
    let params = f.child_by_field_name("parameters")?;
    if named(params).any(|v| {
        v.child_by_field_name("pattern")
            .is_some_and(|id| id.kind() == "this")
    }) {
        return None;
    }
    Some(f)
}

pub(super) fn collect(
    class: Node<'_>,
    s: &str,
    names: &Names<'_>,
    sites: &mut super::chain::Sites,
) -> Option<()> {
    if class.descendant_count() > 32 * 1024
        || class.child_by_field_name("type_parameters").is_some()
        || has(class, &["decorator", "class_heritage"])
        || class.parent().is_some_and(|n| has(n, &["decorator"]))
    {
        return None;
    }
    let body = class.child_by_field_name("body")?;
    let mut ctor = None;
    let mut fields = HashMap::new();
    let mut seen = HashSet::new();
    let mut blocked = HashSet::new();
    for item in named(body) {
        let key = item.child_by_field_name("name")?;
        if key.kind() != "property_identifier" {
            return None;
        }
        let k = text(key, s);
        if !seen.insert(k) {
            blocked.insert(k);
        }
        if k == "constructor" {
            if ctor.is_some()
                || item.kind() != "method_definition"
                || has(item, &["static", "decorator"])
            {
                return None;
            }
            ctor = item.child_by_field_name("body");
            for p in named(item.child_by_field_name("parameters")?) {
                if has(
                    p,
                    &["accessibility_modifier", "readonly", "override_modifier"],
                ) {
                    blocked.insert(text(p.child_by_field_name("pattern")?, s));
                }
            }
        } else if item.kind() == "public_field_definition"
            && !has(
                item,
                &[
                    "static",
                    "?",
                    "!",
                    "override_modifier",
                    "declare",
                    "accessor",
                    "abstract",
                    "decorator",
                ],
            )
            && item.child_by_field_name("value").is_none()
        {
            let Some(id) = annotation(item) else {
                continue;
            };
            if let Some(Some(ty)) = names.get(text(id, s)) {
                fields.insert(k, (ty, line(id)));
            }
        }
    }
    if fields.is_empty() {
        return None;
    }
    let ctor = ctor?;
    let mut assignments = HashMap::new();
    let mut writes = HashSet::new();
    let mut calls = Vec::new();
    let mut pending = vec![body];
    while let Some(n) = pending.pop() {
        pending.extend(named(n));
        match n.kind() {
            "class" | "class_declaration" | "decorator" | "class_static_block"
            | "with_statement" => return None,
            "identifier" | "property_identifier"
                if matches!(
                    text(n, s),
                    "eval"
                        | "Reflect"
                        | "Proxy"
                        | "__proto__"
                        | "prototype"
                        | "setPrototypeOf"
                        | "defineProperty"
                        | "defineProperties"
                        | "assign"
                        | "__defineGetter__"
                        | "__defineSetter__"
                ) =>
            {
                return None
            }
            "this" => {}
            _ => continue,
        }
        let m = n.parent()?;
        if m.kind() == "subscript_expression" && m.child_by_field_name("object") == Some(n) {
            return None;
        }
        if m.kind() != "member_expression" || m.child_by_field_name("object") != Some(n) {
            // Storing a back-reference or passing the owner to a callback
            // cannot establish any other site. Only report the direct syntax.
            if matches!(
                m.kind(),
                "as_expression"
                    | "type_assertion"
                    | "parenthesized_expression"
                    | "non_null_expression"
                    | "satisfies_expression"
                    | "variable_declarator"
            ) {
                return None;
            }
            continue;
        }
        let slot = text(m.child_by_field_name("property")?, s);
        let Some(&(ty, at)) = fields.get(slot) else {
            continue;
        };
        if let Some(expr) = assignment(m, ctor) {
            if assignments.insert(slot, expr).is_some() {
                blocked.insert(slot);
            }
            continue;
        }
        if let Some(token) = receiver_method(m).filter(|_| !has(m, &["?.", "optional_chain"])) {
            if method(m).is_some_and(|f| f.parent() == Some(body)) {
                calls.push((slot, ty, at, token));
            }
            continue;
        }
        let p = m.parent()?;
        if p.kind() == "member_expression" && p.child_by_field_name("object") == Some(m) {
            // A direct assignment to another property (options, owner,
            // etc.) cannot overwrite the named method.
            if safe_read(m, s) {
                continue;
            }
            if assignment(p, ctor).is_some() {
                let other = text(p.child_by_field_name("property")?, s);
                writes.insert((slot, other));
                continue;
            }
        } else if p.kind() == "required_parameter" && p.child_by_field_name("value") == Some(m) {
            // A default argument only supplies a value, not a receiver proof.
            continue;
        }
        blocked.insert(slot);
    }
    for (slot, ty, at, token) in calls {
        let Some(expr) = assignments.get(slot) else {
            continue;
        };
        if blocked.contains(slot)
            || writes.contains(&(slot, text(token, s)))
            || token.start_byte() <= expr.end_byte() && token.start_byte() >= ctor.start_byte()
        {
            continue;
        }
        let usage = Use {
            via: vec![],
            ty: ty.clone(),
            parameter: at,
            field: None,
            injected: Some(slot.into()),
            assigned: Some(line(*expr)),
        };
        if let (Some(pos), Ok(raw)) = (
            token_position(token, s.as_bytes()),
            serde_json::to_string(&usage),
        ) {
            sites.direct.entry(pos).or_insert(raw);
            sites.extend(token, s, usage);
        }
    }
    Some(())
}
