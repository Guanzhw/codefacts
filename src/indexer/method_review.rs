//! Collect source locations for a requested manual review. No calls
//! or candidate edges are added to the index. Inheritance and instance
//! replacement still matter even at a bare self/this call.
use super::{extractor::token_position, python_receiver, ts_receiver, CodeParser};
use crate::types::{CodeNode, Language};
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

#[derive(Debug)]
pub(crate) struct Site {
    pub caller: (u32, u32),
    pub caller_name: String,
    pub declaration: (u32, u32),
    pub declared_name: String,
    pub position: String,
    pub line_start: usize,
    token_offset: usize,
}

fn kids(n: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..n.named_child_count())
        .filter_map(move |i| n.named_child(i))
        .filter(|v| !v.is_extra())
}
fn named<'s>(n: Node<'_>, source: &'s str) -> Option<&'s str> {
    source.get(n.child_by_field_name("name")?.byte_range())
}
fn location(n: Node<'_>) -> (u32, u32) {
    let p = n.start_position();
    (p.row as u32 + 1, p.column as u32)
}
fn top_class<'a>(root: Node<'a>, s: &str, owner: &str) -> Option<Node<'a>> {
    let mut classes = kids(root).filter_map(|n| {
        let d = if matches!(n.kind(), "export_statement" | "decorated_definition") {
            n.child_by_field_name("declaration")
                .or_else(|| n.child_by_field_name("definition"))?
        } else {
            n
        };
        (matches!(
            d.kind(),
            "class_declaration" | "abstract_class_declaration" | "class_definition"
        ) && named(d, s) == Some(owner))
        .then_some((n, d))
    });
    let (n, d) = classes.next()?;
    if classes.next().is_some()
        || n.kind() == "decorated_definition"
        || kids(n).chain(kids(d)).any(|c| c.kind() == "decorator")
    {
        return None;
    }
    Some(d)
}
fn token<'a>(n: Node<'a>, py: bool, s: &str) -> Option<Node<'a>> {
    let f = n.child_by_field_name("function")?;
    let r = f.child_by_field_name("object")?;
    let prop = f.child_by_field_name(if py { "attribute" } else { "property" })?;
    if r.start_position().row != prop.end_position().row
        || n.start_position().row != prop.end_position().row
    {
        return None;
    }
    if py {
        (n.kind() == "call"
            && f.kind() == "attribute"
            && r.kind() == "identifier"
            && s.get(r.byte_range()) == Some("self"))
        .then_some(prop)
    } else {
        (n.kind() == "call_expression"
            && f.kind() == "member_expression"
            && r.kind() == "this"
            && prop.kind() == "property_identifier")
            .then_some(prop)
    }
}

pub(crate) fn collect(
    s: &str,
    language: Language,
    owner: &str,
    methods: &[CodeNode],
) -> Option<Vec<Site>> {
    let tree = CodeParser::new().parse(s, language).ok()?;
    let root = tree.root_node();
    if root.has_error() || root.descendant_count() > 100_000 {
        return None;
    }
    let class = top_class(root, s, owner)?;
    let body = class.child_by_field_name("body")?;
    let py = language == Language::Python;
    let (allowed, mut blocked) = if py {
        python_receiver::review_sites::blocked(root, class, s, owner)?
    } else {
        (HashSet::new(), HashSet::new())
    };
    let this_sites = (!py).then(|| ts_receiver::review_this_sites(root, s, methods));
    let coords: HashMap<_, _> = methods
        .iter()
        .map(|m| ((m.start_line, m.start_column), m))
        .collect();
    let mut seen = HashSet::new();
    let mut decl = HashMap::new();
    let mut annotated = false;
    for n in kids(body) {
        if n.kind() == "decorator" {
            annotated = true;
            continue;
        }
        let decorated = std::mem::take(&mut annotated);
        let m = if n.kind() == "decorated_definition" {
            n.child_by_field_name("definition")?
        } else {
            n
        };
        let Some(key) = m
            .child_by_field_name("name")
            .or_else(|| m.child_by_field_name("property"))
        else {
            continue;
        };
        let name = s.get(key.byte_range())?;
        if !seen.insert(name) {
            blocked.insert(name);
        }
        if decorated
            || n != m
            || name.len() > 128
            || !matches!(key.kind(), "identifier" | "property_identifier")
            || (py && !allowed.contains(&m.start_byte()))
            || (!py
                && (m.kind() != "method_definition"
                    || m.children(&mut m.walk()).any(|x| {
                        matches!(
                            x.kind(),
                            "static" | "get" | "set" | "decorator" | "override_modifier"
                        )
                    })))
        {
            continue;
        }
        let Some(&node) = coords.get(&location(m)) else {
            continue;
        };
        if node.name == name
            && node
                .qualified_name
                .as_ref()
                .is_some_and(|q| q == &format!("{owner}.{name}"))
        {
            decl.insert(name, (node, m.child_by_field_name("body")?));
        }
    }
    decl.retain(|name, _| !blocked.contains(name));
    let mut out = Vec::new();
    for &(caller, start) in decl.values() {
        let mut work = vec![start];
        while let Some(n) = work.pop() {
            if (!py && n.kind() == "with_statement")
                || matches!(
                    n.kind(),
                    "function_definition"
                        | "class_definition"
                        | "lambda"
                        | "generator_expression"
                        | "list_comprehension"
                        | "set_comprehension"
                        | "dictionary_comprehension"
                        | "class"
                        | "class_body"
                        | "class_declaration"
                        | "abstract_class_declaration"
                        | "method_definition"
                        | "function_expression"
                        | "function_declaration"
                        | "arrow_function"
                        | "generator_function"
                        | "generator_function_declaration"
                )
            {
                continue;
            }
            work.extend(kids(n));
            if !matches!(n.kind(), "call" | "call_expression") {
                continue;
            }
            let Some(key) = token(n, py, s) else {
                continue;
            };
            let Some(&(declaration, _)) = decl.get(&s[key.byte_range()]) else {
                continue;
            };
            let Some(position) = token_position(key, s.as_bytes()) else {
                continue;
            };
            if this_sites
                .as_ref()
                .is_some_and(|sites| sites.get(&position) != Some(&declaration.id))
            {
                continue;
            }
            if out.len() >= 4096 {
                return None;
            }
            out.push(Site {
                caller: (caller.start_line, caller.start_column),
                caller_name: caller.name.clone(),
                declaration: (declaration.start_line, declaration.start_column),
                declared_name: declaration.name.clone(),
                position,
                line_start: key.start_byte() - key.start_position().column,
                token_offset: key.start_byte(),
            });
        }
    }
    out.sort_by_key(|v| v.token_offset);
    Some(out)
}
