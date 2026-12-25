//! Presentation-only Python syntax for already selected member calls.
//! Never feed snippets or nearby calls into the graph or the site selector.
use super::{
    children_except_scopes, field,
    fields::{direct, unshadowed},
    kids, text, Scope,
};
use crate::indexer::extractor::token_position;
use std::collections::{BTreeMap, BTreeSet};
use tree_sitter::Node;

#[derive(Debug)]
pub(crate) struct Snippet {
    pub syntax: String,
    pub origin: Option<(usize, String)>,
    pub nearby: Option<String>,
    pub isinstance: Option<(u32, String)>,
}

// Accept names and simple dotted paths only. Never copy arguments, string
// contents, subscripts, continuations or comments from the surrounding line.
fn name<'a>(n: Node<'_>, s: &'a str) -> Option<&'a str> {
    let t = text(n, s);
    (matches!(n.kind(), "identifier" | "attribute")
        && t.len() <= 80
        && t.split('.').all(|v| {
            !v.is_empty()
                && !v.as_bytes()[0].is_ascii_digit()
                && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        }))
    .then_some(t)
}

fn origin(func: Node<'_>, call: Node<'_>, var: &str, s: &str) -> Option<(usize, String)> {
    let block = func.child_by_field_name("body")?;
    let mut scope = Scope::default();
    scope.invalidate(func.child_by_field_name("parameters")?, s);
    // An earlier direct store in an enclosing block. Veto competing
    // assignments anywhere in this function, even after the call.
    let store = std::iter::successors(call.parent(), |n| n.parent())
        .take_while(|n| *n != func)
        .filter(|n| n.kind() == "block")
        .flat_map(direct)
        .find(|n| {
            n.kind() == "assignment"
                && n.end_byte() <= call.start_byte()
                && field(*n, "left", s) == Some(var)
        })?;
    let rhs = store
        .child_by_field_name("right")
        .filter(|r| r.kind() == "call")?;
    let callee = name(rhs.child_by_field_name("function")?, s)?;
    let mut nested = false;
    let mut captures = std::collections::HashSet::new();
    children_except_scopes(block, |n| {
        if n.kind() == "lambda" {
            nested |= !super::review::independent_lambda(n, s, &mut captures);
        }
        nested |= matches!(
            n.kind(),
            "class_definition" | "function_definition" | "nonlocal_statement" | "global_statement"
        )
    });
    if nested || captures.contains(var) {
        return None;
    }
    scope.collect_except(block, s, Some(store));
    unshadowed(&scope, var).then(|| {
        (
            store.start_position().row + 1,
            format!("{var} = {callee}(…)"),
        )
    })
}

fn assertion(call: Node<'_>, obj: Node<'_>, s: &str) -> Option<(u32, String)> {
    if obj.kind() != "identifier" {
        return None;
    }
    let v = name(obj, s)?;
    let stmt = std::iter::successors(Some(call), |x| x.parent())
        .find(|n| n.parent().is_some_and(|p| p.kind() == "block"))?;
    let prev = stmt
        .prev_named_sibling()
        .filter(|n| n.kind() == "assert_statement")?;
    let check = prev
        .named_child(0)
        .filter(|n| n.kind() == "call" && field(*n, "function", s) == Some("isinstance"))?;
    let args = check.child_by_field_name("arguments")?;
    if args.named_child_count() != 2 || name(args.named_child(0)?, s)? != v {
        return None;
    }
    let class = name(args.named_child(1)?, s)?;
    Some((
        prev.start_position().row as u32 + 1,
        format!("isinstance({v}, {class})"),
    ))
}
fn snippet(
    func: Node<'_>,
    call: Node<'_>,
    obj: Node<'_>,
    method: &str,
    s: &str,
) -> Option<Snippet> {
    let (label, origin) = match obj.kind() {
        "identifier" => {
            let v = name(obj, s)?;
            (v.to_owned(), origin(func, call, v, s))
        }
        "call" => {
            let v = name(obj.child_by_field_name("function")?, s)?;
            let label = if text(obj, s) == "super()" {
                "super()".to_owned()
            } else {
                format!("{v}(…)")
            };
            (label, None)
        }
        _ => (
            name(obj, s)?.to_owned(),
            super::review::initializer(func, obj, call, s),
        ),
    };
    Some(Snippet {
        syntax: format!("{label}.{method}"),
        isinstance: assertion(call, obj, s),
        origin,
        nearby: None,
    })
}

fn member<'a>(call: Node<'a>, method: &str, s: &str) -> Option<(Node<'a>, Node<'a>)> {
    if call.kind() != "call" {
        return None;
    }
    let attr = call.child_by_field_name("function")?;
    let tok = attr.child_by_field_name("attribute")?;
    if text(tok, s) != method {
        return None;
    }
    Some((tok, attr.child_by_field_name("object")?))
}

fn unwrap_def(n: Node<'_>) -> Node<'_> {
    n.child_by_field_name("definition").unwrap_or(n)
}

pub(crate) fn extract(
    root: Node<'_>,
    s: &str,
    method: &str,
    wanted: &BTreeSet<String>,
) -> BTreeMap<String, Snippet> {
    let mut out = BTreeMap::new();
    if root.has_error() || method.len() > 80 {
        return out;
    }
    let mut scan = |func: Node<'_>| {
        if func.kind() != "function_definition" {
            return;
        }
        let Some(block) = func.child_by_field_name("body") else {
            return;
        };
        let mut calls = Vec::new();
        children_except_scopes(block, |n| {
            if let Some((tok, obj)) = member(n, method, s) {
                calls.push((tok, n, obj));
            }
        });
        calls.sort_unstable_by_key(|(tok, ..)| tok.start_byte());
        for &(tok, call, obj) in &calls {
            let Some(pos) = token_position(tok, s.as_bytes()).filter(|p| wanted.contains(p)) else {
                continue;
            };
            let Some(mut row) = snippet(func, call, obj, method, s) else {
                continue;
            };
            // One same-scope contrast for an inline receiver. A nearby call
            // may still be related, especially on a clipped review page.
            if obj.kind() == "call" && row.syntax.contains("(…)") {
                row.nearby = calls
                    .iter()
                    .filter(|(t, _, o)| {
                        o.kind() == "identifier"
                            && t.start_position().row.abs_diff(tok.start_position().row) <= 2
                    })
                    .min_by_key(|(t, ..)| t.start_byte().abs_diff(tok.start_byte()))
                    .and_then(|&(t, c, o)| {
                        let p = token_position(t, s.as_bytes()).filter(|p| !wanted.contains(p))?;
                        let other = snippet(func, c, o, method, s)?;
                        let (at, binding) = other.origin?;
                        Some(format!("{p} {} @{} {binding}", other.syntax, at))
                    });
            }
            out.insert(pos, row);
        }
    };
    for item in kids(root).map(unwrap_def) {
        if item.kind() == "class_definition" {
            if let Some(body) = item.child_by_field_name("body") {
                for child in kids(body).map(unwrap_def) {
                    scan(child);
                }
            }
        } else {
            scan(item);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{indexer::CodeParser, types::Language};
    #[test]
    fn lambda_default_can_rebind_a_local_before_invocation() {
        let src="def go():\n    c = Other()\n    f = lambda v=(c := Target()): None\n    return c.ping()\n";
        let tree = CodeParser::new().parse(src, Language::Python).unwrap();
        let rows = extract(
            tree.root_node(),
            src,
            "ping",
            &BTreeSet::from(["4:13".into()]),
        );
        assert_eq!(rows["4:13"].syntax, "c.ping");
        assert!(rows["4:13"].origin.is_none());
    }

    #[test]
    fn same_line_contrast_is_not_a_second_site_or_a_literal() {
        let src="def f():\r\n    v=Other('private')\r\n    '😀', v.ping(), Port('secret').ping() # hidden\r\n";
        let pos = format!(
            "3:{}",
            "    '😀', v.ping(), Port('secret').".encode_utf16().count()
        );
        let tree = CodeParser::new().parse(src, Language::Python).unwrap();
        let rows = extract(
            tree.root_node(),
            src,
            "ping",
            &BTreeSet::from([pos.clone()]),
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[&pos].syntax, "Port(…).ping");
        assert_eq!(
            rows[&pos].nearby.as_deref(),
            Some("3:12 v.ping @2 v = Other(…)")
        );
    }
}
