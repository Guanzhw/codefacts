//! Redact call arguments. Only display syntax for the exact called name
//! in a requested, hash-verified position.
use super::{extractor::token_position, python_receiver::context::Snippet};
use std::collections::{BTreeMap, BTreeSet};
use tree_sitter::Node;
fn label(n: Node<'_>, src: &str, depth: usize) -> Option<String> {
    if depth == 0 {
        return None;
    }
    let t = &src[n.byte_range()];
    match n.kind() {
        "identifier"
        | "this"
        | "super"
        | "self"
        | "type_identifier"
        | "field_identifier"
        | "property_identifier"
        | "private_property_identifier"
        | "crate" => (t.len() <= 80
            && t.chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '#' | '$')))
        .then(|| t.to_owned()),
        "member_expression" | "selector_expression" | "field_expression" | "scoped_identifier" => {
            let (base, key, sep) = parts(n)?;
            Some(format!(
                "{}{sep}{}",
                label(base, src, depth - 1)?,
                label(key, src, 1)?
            ))
        }
        "call_expression" | "new_expression" => {
            let f = n
                .child_by_field_name("function")
                .or_else(|| n.child_by_field_name("constructor"))?;
            if n.child_by_field_name("optional_chain").is_some()
                || src[f.end_byte()..n.end_byte()]
                    .trim_start()
                    .starts_with("?.")
            {
                return None;
            }
            Some(format!(
                "{}{}(…)",
                if n.kind() == "new_expression" {
                    "new "
                } else {
                    ""
                },
                label(f, src, depth - 1)?
            ))
        }
        _ => None,
    }
}
fn parts(n: Node<'_>) -> Option<(Node<'_>, Node<'_>, &'static str)> {
    if n.child_by_field_name("optional_chain").is_some() {
        return None;
    }
    let (k, v, sep) = match n.kind() {
        "member_expression" => ("object", "property", "."),
        "selector_expression" => ("operand", "field", "."),
        "field_expression" => ("value", "field", "."),
        "scoped_identifier" => ("path", "name", "::"),
        _ => return None,
    };
    Some((n.child_by_field_name(k)?, n.child_by_field_name(v)?, sep))
}
pub(crate) fn extract(
    root: Node<'_>,
    src: &str,
    method: &str,
    wanted: &BTreeSet<String>,
) -> BTreeMap<String, Snippet> {
    let mut out = BTreeMap::new();
    // The TS grammar can insert a missing comma between a method
    // signature and its generator body. Permit only those gaps already
    // validated by receiver review, without changing the call tree.
    if method.len() > 80
        || (root.has_error() && super::ts_receiver::generator_separators(root, src).is_none())
    {
        return out;
    }
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        stack.extend(n.named_children(&mut n.walk()));
        if n.kind() != "call_expression" {
            continue;
        }
        let Some(f) = n.child_by_field_name("function") else {
            continue;
        };
        let Some((_, key, _)) = parts(f) else {
            continue;
        };
        if &src[key.byte_range()] != method
            || src[f.end_byte()..n.end_byte()]
                .trim_start()
                .starts_with("?.")
        {
            continue;
        }
        let Some(pos) = token_position(key, src.as_bytes()).filter(|p| wanted.contains(p)) else {
            continue;
        };
        let Some(syntax) = label(f, src, 6).filter(|v| v.len() <= 160) else {
            continue;
        };
        out.insert(
            pos,
            Snippet {
                syntax,
                origin: None,
                nearby: None,
                isinstance: None,
            },
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{indexer::CodeParser, types::Language};

    #[test]
    fn exact_member_syntax_survives_only_known_ts_overload_gaps() {
        let src = "class Owner {\n put() {}\n iter(n:number): Generator<number, void, void>\n *iter(n:number) {\n  this.put('hidden')\n  yield n\n }\n}\n";
        let check = |text: &str| {
            let tree = CodeParser::new().parse(text, Language::TypeScript).unwrap();
            let hits = extract(
                tree.root_node(),
                text,
                "put",
                &BTreeSet::from(["5:7".to_string()]),
            );
            hits.get("5:7").map(|s| s.syntax.clone())
        };
        assert_eq!(check(src).as_deref(), Some("this.put"));
        assert!(check(&src.replace("*iter", "*other")).is_none());
        assert!(check(&src.replace("yield n", "yield (")).is_none());
        assert!(check(&src.replace("this.put", "this?.put")).is_none());
    }
}
