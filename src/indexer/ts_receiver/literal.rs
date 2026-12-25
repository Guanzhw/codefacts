//! Exclude foreign method names for calls to fresh arrow properties. Retain
//! the source call and token as unresolved. No arrow symbol or graph target
//! is inferred. Only a literal or an unescaped const whose *every* use is a
//! direct call through an own arrow can exclude a homonym.
use super::{
    common_class::{identifier, own, single},
    has, named, receiver_method, text, HashMap, HashSet, Node,
};
use crate::indexer::extractor::token_position;

fn unwrap(mut value: Node<'_>) -> Option<Node<'_>> {
    for _ in 0..8 {
        if value.kind() != "parenthesized_expression" {
            return Some(value);
        }
        value = single(value)?;
    }
    None
}

fn fields<'s>(object: Node<'_>, s: &'s str) -> Option<HashSet<&'s str>> {
    let mut keys = HashSet::new();
    for item in named(object) {
        if item.kind() != "pair" || keys.len() >= 32 {
            return None;
        }
        let id = item.child_by_field_name("key")?;
        if id.kind() != "property_identifier"
            || !own(text(id, s))
            || !keys.insert(text(id, s))
            || unwrap(item.child_by_field_name("value")?)?.kind() != "arrow_function"
        {
            return None;
        }
    }
    (!keys.is_empty()).then_some(keys)
}

pub(super) fn exclude(root: Node<'_>, s: &str) -> HashSet<String> {
    let mut sites = HashSet::new();
    if !s.contains("=>")
        || !s.contains(':')
        || !s.contains('.')
        || s.contains("\\u")
        || s.len() > 256 * 1024
        || root.descendant_count() > 65_536
    {
        return sites;
    }
    let mut todo = vec![root];
    let mut uses = HashMap::<_, Vec<_>>::new();
    let mut declared = Vec::new();
    let mut escapes = false;
    while let Some(n) = todo.pop() {
        todo.extend(named(n));
        if identifier(n) {
            let k = text(n, s);
            if k == "eval" {
                escapes = true;
            }
            uses.entry(k).or_default().push(n);
        }
        match n.kind() {
            "with_statement" | "internal_module" | "ambient_declaration" => escapes = true,
            "object" => {
                let Some(keys) = fields(n, s) else {
                    continue;
                };
                let mut obj = n;
                while let Some(p) = obj
                    .parent()
                    .filter(|p| p.kind() == "parenthesized_expression")
                {
                    obj = p;
                }
                if let Some(token) = receiver_method(obj).filter(|v| keys.contains(text(*v, s))) {
                    if let Some(pos) = token_position(token, s.as_bytes()) {
                        sites.insert(pos);
                    }
                    continue;
                }
                let Some(v) = obj.parent().filter(|p| {
                    p.kind() == "variable_declarator"
                        && p.child_by_field_name("value") == Some(obj)
                        && p.child_by_field_name("type").is_none()
                }) else {
                    continue;
                };
                let Some(id) = v
                    .child_by_field_name("name")
                    .filter(|id| id.kind() == "identifier")
                else {
                    continue;
                };
                let Some(stmt) = v.parent().filter(|p| {
                    p.kind() == "lexical_declaration"
                        && has(*p, &["const"])
                        && single(*p) == Some(v)
                }) else {
                    continue;
                };
                if let Some(scope) = stmt
                    .parent()
                    .filter(|p| matches!(p.kind(), "statement_block" | "program"))
                {
                    declared.push((scope, id, obj.end_byte(), keys));
                }
            }
            _ => (),
        }
    }
    if escapes || declared.len() > 64 {
        return sites;
    }
    for (scope, id, after, keys) in declared {
        let Some(ids) = uses.get(text(id, s)).filter(|ids| ids.len() <= 128) else {
            continue;
        };
        let mut calls = Vec::new();
        let closed = ids.iter().all(|&use_id| {
            if use_id == id {
                return true;
            }
            if use_id.start_byte() < after || !scope.byte_range().contains(&use_id.start_byte()) {
                return false;
            }
            let Some(token) = receiver_method(use_id).filter(|v| keys.contains(text(*v, s))) else {
                return false;
            };
            calls.push(token);
            true
        });
        if closed {
            sites.extend(
                calls
                    .into_iter()
                    .filter_map(|k| token_position(k, s.as_bytes())),
            );
        }
    }
    sites
}
