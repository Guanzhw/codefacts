//! Bind an ECMAScript private name by its class body, never by spelling
//! across classes. A field, accessor, alternate receiver or scope change
//! cannot prove that a method value is invoked.
use super::{has, named, CodeNode, Node, NodeKind};
pub(in crate::indexer) fn target<'a>(
    name: Node<'_>,
    caller: &CodeNode,
    items: &[&'a CodeNode],
    bytes: &[u8],
) -> Option<(&'a CodeNode, bool)> {
    let member = name.parent()?;
    let call = member.parent()?;
    if member.kind() != "member_expression"
        || member.child_by_field_name("object")?.kind() != "this"
        || member.child_by_field_name("property")? != name
        || call.kind() != "call_expression"
        || call.child_by_field_name("function")? != member
        || member.has_error()
        || has(member, &["?.", "optional_chain"])
        || has(call, &["?.", "optional_chain"])
    {
        return None;
    }
    let mut n = call;
    while let Some(up) = n.parent() {
        if up.kind() == "class_body" {
            break;
        }
        if matches!(
            up.kind(),
            "function_declaration"
                | "function_expression"
                | "function"
                | "generator_function"
                | "generator_function_declaration"
                | "object"
                | "decorator"
                | "class_static_block"
                | "computed_property_name"
        ) {
            return None;
        }
        n = up;
    }
    let body = n.parent()?;
    if body.kind() != "class_body"
        || body.has_error()
        || !matches!(
            n.kind(),
            "method_definition" | "field_definition" | "public_field_definition"
        )
    {
        return None;
    }
    let field = n.kind() != "method_definition";
    let value = n.child_by_field_name(if field { "value" } else { "body" })?;
    if (field && value.kind() != "arrow_function")
        || value.start_byte() > call.start_byte()
        || value.end_byte() < call.end_byte()
    {
        return None;
    }
    let spelling = bytes.get(name.byte_range())?;
    if spelling.contains(&b'\\') {
        return None;
    }
    let mut matches = named(body).filter(|m| {
        m.child_by_field_name("name")
            .or_else(|| m.child_by_field_name("property"))
            .is_some_and(|k| {
                k.kind() == "private_property_identifier"
                    && bytes.get(k.byte_range()) == Some(spelling)
            })
    });
    let target = matches.next()?;
    if matches.next().is_some()
        || target.kind() != "method_definition"
        || has(target, &["get", "set"])
        || has(target, &["static"]) != has(n, &["static"])
    {
        return None;
    }
    let mut candidates = items.iter().copied().filter(|c| {
        c.kind == NodeKind::Method
            && c.file_path == caller.file_path
            && c.start_line == target.start_position().row as u32 + 1
            && c.start_column == target.start_position().column as u32
    });
    let picked = candidates.next()?;
    let decorated = has(target, &["decorator"])
        || target
            .prev_named_sibling()
            .is_some_and(|s| s.kind() == "decorator");
    candidates.next().is_none().then_some((picked, decorated))
}
