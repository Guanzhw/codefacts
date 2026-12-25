//! A literal data property can shadow a method of that spelling. Permit only
//! lexical this calls on other keys, without enabling constructor exports.
use super::{has, named, text, HashSet, Node};

fn direct(n: Node<'_>) -> bool {
    n.parent().is_some_and(|p| {
        p.kind() == "call_expression" && p.child_by_field_name("function") == Some(n)
    })
}

fn object_use(mut n: Node<'_>, s: &str) -> bool {
    // Permit a direct own-property check alongside the data write. Any
    // shadow, alias, indirect call or assignment to the intrinsic vetoes it.
    for _ in 0..3 {
        let Some(p) = n.parent().filter(|p| {
            p.kind() == "member_expression" && p.child_by_field_name("object") == Some(n)
        }) else {
            return false;
        };
        if direct(p) {
            return matches!(
                text(p, s),
                "Object.defineProperty" | "Object.prototype.hasOwnProperty.call"
            );
        }
        n = p;
    }
    false
}

fn descriptor(n: Node<'_>, s: &str) -> Option<()> {
    if n.kind() != "object" {
        return None;
    }
    let mut seen = HashSet::new();
    for pair in named(n) {
        if pair.kind() != "pair" {
            return None;
        }
        let name = text(pair.child_by_field_name("key")?, s);
        if !seen.insert(name) {
            return None;
        }
        let v = pair.child_by_field_name("value")?;
        match name {
            "enumerable" | "writable" | "configurable" if matches!(v.kind(), "true" | "false") => {}
            "value"
                if matches!(
                    v.kind(),
                    "number" | "true" | "false" | "string" | "null" | "identifier"
                ) => {}
            "value"
                if v.kind() == "member_expression"
                    && v.child_by_field_name("object")?.kind() == "identifier"
                    && v.child_by_field_name("property")?.kind() == "property_identifier" => {}
            _ => return None,
        }
    }
    seen.contains("value").then_some(())
}

fn key<'s>(n: Node<'_>, s: &'s str) -> Option<&'s str> {
    let f = n.parent()?;
    if n.kind() != "property_identifier"
        || f.kind() != "member_expression"
        || text(f, s) != "Object.defineProperty"
        || !direct(f)
    {
        return None;
    }
    let call = f.parent()?;
    if call
        .parent()
        .is_none_or(|p| p.kind() != "expression_statement")
    {
        return None;
    }
    let mut args = named(call.child_by_field_name("arguments")?);
    let object = args.next()?;
    let name = args.next()?;
    let desc = args.next()?;
    if args.next().is_some() || object.kind() != "identifier" || name.kind() != "string" {
        return None;
    }
    let quoted = text(name, s);
    let k = quoted.get(1..quoted.len().checked_sub(1)?)?;
    if k.is_empty()
        || !k
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$'))
        || matches!(
            k,
            "__proto__"
                | "prototype"
                | "constructor"
                | "defineProperty"
                | "hasOwnProperty"
                | "call"
        )
    {
        return None;
    }
    descriptor(desc, s)?;
    Some(k)
}

pub(super) fn blocked<'s>(root: Node<'_>, s: &'s str) -> Option<HashSet<&'s str>> {
    if root.descendant_count() > 80_000
        || !named(root).any(|n| matches!(n.kind(), "import_statement" | "export_statement"))
    {
        return None;
    }
    let mut stack = vec![root];
    let mut names = HashSet::new();
    while let Some(n) = stack.pop() {
        stack.extend(named(n));
        match n.kind() {
            "identifier"
            | "property_identifier"
            | "type_identifier"
            | "namespace_identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern" => match text(n, s) {
                "Object" if n.kind() != "identifier" || !object_use(n, s) => return None,
                "defineProperty" => {
                    names.insert(key(n, s)?);
                }
                "Reflect" | "Proxy" | "eval" | "Function" | "window" | "globalThis" | "global"
                | "self" | "__proto__" => return None,
                "prototype" if n.parent().is_none_or(|p| text(p, s) != "Object.prototype") => {
                    return None
                }
                name if name.contains('\\') => return None,
                _ => (),
            },
            "with_statement" | "ambient_declaration" | "internal_module" => return None,
            _ => (),
        }
    }
    (!names.is_empty()).then_some(names)
}
// Object.assign(options, {onDone: callback}) mutates a named parameter.
// Keep every possible written key blocked across the class, even when
// aliasing might make the parameter the current receiver. Do not relax
// arbitrary sources, assignment targets, accessors or constructor uses.
fn assignment<'s>(key: Node<'_>, s: &'s str, blocked: &mut HashSet<&'s str>) -> Option<()> {
    let member = key.parent()?;
    if key.kind() != "property_identifier"
        || member.kind() != "member_expression"
        || text(member, s) != "Object.assign"
        || !direct(member)
    {
        return None;
    }
    let call = member.parent()?;
    if has(call, &["?.", "optional_chain"]) {
        return None;
    }
    let method = super::enclosing_method(call)?;
    let mut args = named(call.child_by_field_name("arguments")?);
    let target = args.next()?;
    let source = args.next()?;
    if target.kind() != "identifier" || source.kind() != "object" || args.next().is_some() {
        return None;
    }
    let mut params = named(method.child_by_field_name("parameters")?);
    let id = params.next()?;
    if id.kind() != "identifier" || text(id, s) != text(target, s) || params.next().is_some() {
        return None;
    }
    for item in named(source) {
        if item.kind() != "pair" {
            return None;
        }
        let k = item.child_by_field_name("key")?;
        if k.kind() != "property_identifier"
            || matches!(
                text(k, s),
                "__proto__" | "constructor" | "prototype" | "assign"
            )
        {
            return None;
        }
        blocked.insert(text(k, s));
    }
    Some(())
}

pub(super) fn assigned<'s>(root: Node<'_>, s: &'s str) -> Option<HashSet<&'s str>> {
    if root.descendant_count() > 80_000 {
        return None;
    }
    let mut todo = vec![root];
    let mut blocked = HashSet::new();
    let mut classes = 0;
    while let Some(n) = todo.pop() {
        todo.extend(named(n));
        match n.kind() {
            "class_declaration" => {
                classes += 1;
                if classes > 1 {
                    return None;
                }
            }
            "class"
            | "with_statement"
            | "class_heritage"
            | "decorator"
            | "computed_property_name"
            | "class_static_block" => return None,
            "method_definition" if has(n, &["get", "set"]) => return None,
            "identifier"
            | "property_identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern" => match text(n, s) {
                "Object"
                    if n.kind() != "identifier"
                        || n.parent()
                            .is_none_or(|p| text(p, s) != "Object.assign" || !direct(p)) =>
                {
                    return None
                }
                "assign" => assignment(n, s, &mut blocked)?,
                "Reflect" | "Proxy" | "eval" | "window" | "globalThis" | "global" | "self"
                | "prototype" | "__proto__" | "__defineGetter__" | "__defineSetter__" => {
                    return None
                }
                id if id.contains('\\') => return None,
                _ => (),
            },
            _ => (),
        }
    }
    (classes == 1 && !blocked.is_empty()).then_some(blocked)
}
