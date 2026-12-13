//! Disambiguate an explicitly file-scoped Python overload family. This selects
//! a definition only. It never rewrites graph edges or changes exact ID lookup.
use super::*;
use crate::indexer::parser::CodeParser;
use crate::types::Language;
use tree_sitter::{Node, Point};

impl CodeFacts {
    pub(super) fn python_overload_implementation(
        &self,
        matches: &[CodeNode],
    ) -> Result<Option<usize>> {
        let Some(first) = matches.first() else {
            return Ok(None);
        };
        if matches.len() < 3
            || first.language != Language::Python
            || !matches!(first.kind, NodeKind::Method | NodeKind::Function)
            || matches
                .iter()
                .any(|m| m.kind != first.kind || m.qualified_name != first.qualified_name)
        {
            return Ok(None);
        }
        let Some(hash) = self.source_hash(&first.file_path)? else {
            return Ok(None);
        };
        let Ok(source) = self.exploration_source(&first.file_path, Some(&hash)) else {
            return Ok(None);
        };
        let text = source.text;
        if !text.contains("overload") {
            return Ok(None);
        }
        let Ok(tree) = CodeParser::new().parse(&text, Language::Python) else {
            return Ok(None);
        };
        let root = tree.root_node();
        if root.has_error() {
            return Ok(None);
        }
        Ok(implementation(root, text.as_bytes(), matches))
    }
}

fn implementation(root: Node<'_>, source: &[u8], matches: &[CodeNode]) -> Option<usize> {
    let mut ordered: Vec<_> = matches.iter().enumerate().collect();
    ordered.sort_by_key(|(_, m)| m.start_line);
    let (index, body) = ordered.pop()?;
    let point = Point::new(
        body.start_line.checked_sub(1)? as usize,
        body.start_column as usize,
    );
    let mut function = root.named_descendant_for_point_range(point, point)?;
    while function.kind() != "function_definition" {
        function = function.parent()?;
    }
    let scope = function.parent()?;
    let top = match scope.kind() {
        "module" => function,
        "block" if scope.parent()?.kind() == "class_definition" => scope.parent()?,
        _ => return None,
    };
    if top.parent()? != root
        || function.start_position() != point
        || matches!(
            function
                .child_by_field_name("body")?
                .utf8_text(source)
                .ok()?,
            "..." | "pass"
        )
    {
        return None;
    }

    // Only contiguous, same-scope, ellipsis-only signatures under the standard
    // typing decorator qualify. Ordinary redefinitions stay ambiguous.
    let mut previous = function;
    let mut decorator = None;
    for (_, signature) in ordered.into_iter().rev() {
        previous = previous.prev_named_sibling()?;
        if previous.kind() != "decorated_definition" || previous.named_child_count() != 2 {
            return None;
        }
        let annotation = previous.named_child(0)?.utf8_text(source).ok()?;
        let definition = previous.child_by_field_name("definition")?;
        if definition.kind() != "function_definition"
            || definition.start_position().row + 1 != signature.start_line as usize
            || definition
                .child_by_field_name("name")?
                .utf8_text(source)
                .ok()?
                != body.name
            || definition
                .child_by_field_name("body")?
                .utf8_text(source)
                .ok()?
                != "..."
            || decorator.is_some_and(|name| name != annotation)
        {
            return None;
        }
        decorator = Some(annotation);
    }
    let (binding, import) = match decorator? {
        "@t.overload" => ("t", "import typing as t"),
        "@typing.overload" => ("typing", "import typing"),
        "@overload" => ("overload", "from typing import overload"),
        _ => return None,
    };
    let mut cursor = root.walk();
    let imported = root
        .named_children(&mut cursor)
        .take_while(|n| n.start_byte() < top.start_byte())
        .find(|n| {
            if binding == "overload"
                && n.kind() == "import_from_statement"
                && n.child_by_field_name("module_name")
                    .and_then(|m| m.utf8_text(source).ok())
                    == Some("typing")
            {
                // Allow a grouped typing import, but reject aliases that
                // might shadow the decorator within the same statement.
                let mut found = false;
                let mut cursor = n.walk();
                for item in n.children_by_field_name("name", &mut cursor) {
                    if item.kind() != "dotted_name" {
                        return false;
                    }
                    found |= item.utf8_text(source).ok() == Some("overload");
                }
                return found;
            }
            matches!(n.kind(), "import_statement" | "import_from_statement")
                && n.utf8_text(source).ok() == Some(import)
        })?;
    // Conservatively reject other uses that might rebind this spelling.
    if may_rebind(
        root,
        source,
        binding,
        imported.end_byte(),
        function.start_byte(),
    ) {
        return None;
    }
    Some(index)
}

fn may_rebind(node: Node<'_>, source: &[u8], binding: &str, start: usize, end: usize) -> bool {
    let mut pending = vec![node];
    while let Some(node) = pending.pop() {
        if node.end_byte() <= start || node.start_byte() >= end {
            continue;
        }
        if node.kind() == "wildcard_import" {
            return true;
        }
        if node.kind() == "identifier" && node.utf8_text(source).ok() == Some(binding) {
            let Some(parent) = node.parent() else {
                return true;
            };
            if parent.kind() == "decorator" {
                continue;
            }
            if parent.kind() == "attribute"
                && parent.child_by_field_name("object") == Some(node)
                && parent
                    .child_by_field_name("attribute")
                    .and_then(|name| name.utf8_text(source).ok())
                    != Some("overload")
            {
                continue;
            }
            if parent.kind() == "attribute"
                && parent.parent().is_some_and(|n| n.kind() == "decorator")
            {
                continue;
            }
            return true;
        }
        let mut cursor = node.walk();
        pending.extend(node.named_children(&mut cursor));
    }
    false
}
