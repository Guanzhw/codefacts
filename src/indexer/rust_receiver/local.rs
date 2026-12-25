//! A bare call can name a local value, a nested item or an import.
//! Use only direct, unguarded functions in the same root for local proof.
//! Do not conflate a nested callback with an invocation by its owner.
use super::*;

pub(super) fn deferred_scope(call: Node<'_>) -> Option<&'static str> {
    for n in std::iter::successors(call.parent(), |n| n.parent()) {
        match n.kind() {
            "function_item" => break,
            "closure_expression" => return Some("rust_closure"),
            "async_block" => return Some("rust_async_block"),
            "const_block" | "const_item" | "static_item" => return Some("rust_const_block"),
            _ => {}
        }
    }
    None
}

#[derive(Default)]
pub(in crate::indexer) struct Locals {
    bodies: HashMap<usize, Shadows>,
    imports: HashMap<String, Option<String>>,
}

#[derive(Default)]
struct Shadows {
    names: HashSet<String>,
    unknown: bool,
}

// Scan once per function with a potential same-file target. Over-reject
// non-callee uses, including nested patterns, uses after the site and
// references taken as values. A macro or import can add names implicitly.
fn shadows(body: Node<'_>, source: &[u8]) -> Shadows {
    let mut hidden = Shadows::default();
    let mut cursor = body.walk();
    loop {
        let n = cursor.node();
        match n.kind() {
            "use_declaration" | "extern_crate_declaration" | "macro_definition" => {
                hidden.unknown = true;
            }
            "macro_invocation"
                if n.parent()
                    .is_some_and(|p| matches!(p.kind(), "block" | "expression_statement")) =>
            {
                hidden.unknown = true
            }
            "identifier" | "shorthand_field_identifier" | "type_identifier" => {
                let parent = n.parent();
                let invocation = parent.is_some_and(|p| {
                    p.kind() == "call_expression" && p.child_by_field_name("function") == Some(n)
                });
                if !invocation && body.child_by_field_name("name") != Some(n) {
                    if let Ok(name) = n.utf8_text(source) {
                        hidden
                            .names
                            .insert(name.strip_prefix("r#").unwrap_or(name).to_owned());
                    }
                }
            }
            _ => {}
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return hidden;
            }
        }
    }
}

// A child module does not inherit its parent's value namespace. Accept
// a top-level declaration only through super::name or one explicit,
// unguarded import. A sole super::* needs an otherwise clean child scope.
fn parent_import(scope: Node<'_>, name: &str, s: &[u8]) -> bool {
    let mut imports = 0;
    for item in scope.named_children(&mut scope.walk()) {
        match item.kind() {
            "use_declaration" => {
                let Some(path) = text(item, "argument", s) else {
                    return false;
                };
                if conditional(item, s)
                    || !(path == "super::*" || path.strip_prefix("super::") == Some(name))
                {
                    return false;
                }
                imports += 1;
            }
            "function_item" | "mod_item" | "struct_item" | "enum_item" | "const_item"
            | "static_item"
                if text(item, "name", s)
                    .is_some_and(|n| n.strip_prefix("r#").unwrap_or(n) == name) =>
            {
                return false
            }
            "macro_invocation"
            | "macro_definition"
            | "expression_statement"
            | "extern_crate_declaration"
            | "foreign_mod_item" => return false,
            _ => {}
        }
    }
    imports == 1
}

impl Locals {
    pub(super) fn record(
        &mut self,
        call: Node<'_>,
        caller: &CodeNode,
        candidates: &[&CodeNode],
        meta: &mut HashMap<String, String>,
        source: &[u8],
    ) {
        let Some(path) = text(call, "function", source) else {
            return;
        };
        let explicit = path.strip_prefix("super::");
        let name = explicit.unwrap_or(path);
        if !cargo::identifier(name.strip_prefix("r#").unwrap_or(name)) {
            return;
        }
        let Some(body) = std::iter::successors(call.parent(), |n| n.parent())
            .find(|n| n.kind() == "function_item")
        else {
            return;
        };
        let Some(scope) = body.parent() else { return };
        let child = scope.parent().is_some_and(|n| n.kind() == "mod_item");
        if explicit.is_some() && !child {
            return;
        }
        let root = match scope.kind() {
            "source_file" => scope,
            "declaration_list" => {
                let Some(i) = scope
                    .parent()
                    .filter(|n| matches!(n.kind(), "impl_item" | "mod_item"))
                else {
                    return;
                };
                let Some(r) = i.parent().filter(|n| n.kind() == "source_file") else {
                    return;
                };
                r
            }
            _ => return,
        };
        let simple = name.strip_prefix("r#").unwrap_or(name);
        if let Some(implementation) = scope.parent().filter(|i| i.kind() == "impl_item") {
            if implementation
                .child_by_field_name("type_parameters")
                .is_some_and(|n| contains_ident(n, simple, source))
            {
                meta.insert("rust_local_blocked".into(), "true".into());
                return;
            }
        }
        if child && explicit.is_none() && !parent_import(scope, simple, source) {
            return;
        }
        let mut targets = candidates.iter().copied().filter_map(|c| {
            if c.kind != NodeKind::Function || c.file_path != caller.file_path || c.name != name {
                return None;
            }
            let n = root.named_descendant_for_point_range(
                Point::new(
                    c.start_line.saturating_sub(1) as usize,
                    c.start_column as usize,
                ),
                Point::new(c.end_line.saturating_sub(1) as usize, c.end_column as usize),
            )?;
            (n.kind() == "function_item"
                && n.parent() == Some(root)
                && text(n, "name", source) == Some(name))
            .then_some((c, n))
        });
        let blocked = self
            .bodies
            .entry(body.start_byte())
            .or_insert_with(|| shadows(body, source));
        if explicit.is_none() && blocked.names.contains(simple) {
            meta.insert("rust_local_blocked".into(), "true".into());
            return;
        }
        if explicit.is_none() && blocked.unknown {
            return;
        }
        if let Some((target, def)) = targets.next() {
            if targets.next().is_some() || conditional(def, source) {
                meta.insert("rust_local_blocked".into(), "true".into());
            } else {
                meta.insert("rust_local_function".into(), target.id.clone());
            }
        } else if !child && caller.file_path.starts_with("src/") && name == simple {
            let entry = self
                .imports
                .entry(name.into())
                .or_insert_with(|| free::import(root, name, source));
            if let Some(path) = entry {
                meta.insert("rust_free_module".into(), path.clone());
            }
        }
    }
}
