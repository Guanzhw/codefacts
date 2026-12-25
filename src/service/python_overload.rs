//! Disambiguate file-scoped Python overloads and decorated methods. This selects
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
        let Some(first) = matches
            .iter()
            .max_by_key(|m| (m.start_line, m.start_column))
        else {
            return Ok(None);
        };
        if matches.len() < 3
            || first.language != Language::Python
            || !matches!(first.kind, NodeKind::Method | NodeKind::Function)
            || matches.iter().any(|m| {
                m.language != Language::Python
                    || m.file_path != first.file_path
                    || m.name != first.name
                    || !(same_kind(m, first) || is_wrapper(m))
            })
        {
            return Ok(None);
        }
        self.select_in_python_file(first, "overload", |root, source| {
            implementation(root, source, matches)
        })
    }

    /// Tree-sitter indexes a Python decorated method twice, once for the
    /// outer syntax and once for the method. Select only the method here.
    /// The wrapper is never a second target for semantic checks or traversal.
    pub(super) fn python_method_pair(
        &self,
        matches: &[CodeNode],
    ) -> Result<Option<(usize, MethodDecorator)>> {
        let [a, b] = matches else {
            return Ok(None);
        };
        let (wrapper, body, index) = if is_wrapper(a) { (a, b, 1) } else { (b, a, 0) };
        if !is_wrapper(wrapper)
            || body.kind != NodeKind::Method
            || body.language != Language::Python
            || wrapper.language != Language::Python
            || wrapper.file_path != body.file_path
            || wrapper.name != body.name
            || wrapper.start_line >= body.start_line
            || wrapper.start_column != body.start_column
            || wrapper.end_line != body.end_line
            || wrapper.end_column != body.end_column
        {
            return Ok(None);
        }
        self.select_in_python_file(body, "@", |root, source| {
            descriptor(root, source, wrapper, body).map(|decorator| (index, decorator))
        })
    }

    fn select_in_python_file<T>(
        &self,
        first: &CodeNode,
        marker: &str,
        select: impl FnOnce(Node<'_>, &[u8]) -> Option<T>,
    ) -> Result<Option<T>> {
        let Some(hash) = self.source_hash(&first.file_path)? else {
            return Ok(None);
        };
        let Ok(source) = self.exploration_source(&first.file_path, Some(&hash)) else {
            return Ok(None);
        };
        let text = source.text;
        if !text.contains(marker) {
            return Ok(None);
        }
        let Ok(tree) = CodeParser::new().parse(&text, Language::Python) else {
            return Ok(None);
        };
        let root = tree.root_node();
        if root.has_error() {
            return Ok(None);
        }
        Ok(select(root, text.as_bytes()))
    }
}

fn same_kind(a: &CodeNode, b: &CodeNode) -> bool {
    a.kind == b.kind && a.qualified_name == b.qualified_name
}

fn is_wrapper(record: &CodeNode) -> bool {
    record.kind == NodeKind::Function && record.qualified_name.is_none()
}

fn same_range(node: Node<'_>, record: &CodeNode) -> bool {
    let start = node.start_position();
    let end = node.end_position();
    (start.row + 1, start.column, end.row + 1, end.column)
        == (
            record.start_line as usize,
            record.start_column as usize,
            record.end_line as usize,
            record.end_column as usize,
        )
}

fn descriptor(
    root: Node<'_>,
    source: &[u8],
    outer: &CodeNode,
    body: &CodeNode,
) -> Option<MethodDecorator> {
    let function = method_definition(root, source, body)?;
    let wrapper = function.parent()?;
    if wrapper.kind() != "decorated_definition"
        || !same_range(wrapper, outer)
        || wrapper.named_child_count() != 2
        || wrapper.child_by_field_name("definition")? != function
    {
        return None;
    }
    let (syntax, binding) = match wrapper.named_child(0)?.utf8_text(source).ok()? {
        "@classmethod" => ("@classmethod", "classmethod"),
        "@staticmethod" => ("@staticmethod", "staticmethod"),
        _ => return None,
    };
    let block = wrapper.parent()?;
    let class = block.parent()?;
    if block.kind() != "block" || class.kind() != "class_definition" {
        return None;
    }
    let parent = class.parent()?;
    if parent != root && !(parent.kind() == "decorated_definition" && parent.parent()? == root) {
        return None;
    }
    let owner = class.child_by_field_name("name")?.utf8_text(source).ok()?;
    if body.qualified_name.as_deref()? != format!("{owner}.{}", body.name)
        || may_rebind(root, source, binding, 0, wrapper.start_byte())
    {
        return None;
    }
    Some(MethodDecorator {
        syntax,
        line: outer.start_line,
    })
}

fn method_definition<'a>(root: Node<'a>, source: &[u8], body: &CodeNode) -> Option<Node<'a>> {
    let point = Point::new(
        body.start_line.checked_sub(1)? as usize,
        body.start_column as usize,
    );
    let mut function = root.named_descendant_for_point_range(point, point)?;
    while function.kind() != "function_definition" {
        function = function.parent()?;
    }
    if !same_range(function, body)
        || function
            .child_by_field_name("name")?
            .utf8_text(source)
            .ok()?
            != body.name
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

    Some(function)
}

fn implementation(root: Node<'_>, source: &[u8], matches: &[CodeNode]) -> Option<usize> {
    let mut ordered: Vec<_> = matches.iter().enumerate().collect();
    ordered.sort_by_key(|(_, m)| (m.start_line, m.start_column));
    let (index, body) = ordered.pop()?;
    let function = method_definition(root, source, body)?;
    let scope = function.parent()?;
    let top = match scope.kind() {
        "module" => function,
        "block" if scope.parent()?.kind() == "class_definition" => scope.parent()?,
        _ => return None,
    };
    // A bare, imported @final on a class does not replace its methods.
    // Reject other class decorators, nested classes and decorated bodies.
    let top = if top.kind() == "class_definition" && top.parent()?.kind() == "decorated_definition"
    {
        let wrapper = top.parent()?;
        if wrapper.parent()? != root
            || wrapper.named_child_count() != 2
            || wrapper.named_child(0)?.utf8_text(source).ok()? != "@final"
        {
            return None;
        }
        typing_binding(
            root,
            source,
            wrapper.start_byte(),
            wrapper.start_byte(),
            "final",
            "from typing import final",
        )?;
        wrapper
    } else {
        top
    };
    if top.parent()? != root {
        return None;
    }

    // Only contiguous, same-scope, ellipsis-only signatures under the standard
    // typing decorator qualify. Ordinary redefinitions stay ambiguous.
    let mut previous = function;
    let mut decorator = None;
    let mut count = 0;
    while let Some((_, signature)) = ordered.pop() {
        previous = previous.prev_named_sibling()?;
        while previous.kind() == "comment" {
            previous = previous.prev_named_sibling()?;
        }
        if previous.kind() != "decorated_definition" || previous.named_child_count() != 2 {
            return None;
        }
        let annotation = previous.named_child(0)?.utf8_text(source).ok()?;
        let definition = previous.child_by_field_name("definition")?;
        if definition.kind() != "function_definition"
            || !same_kind(signature, body)
            || !same_range(definition, signature)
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
        count += 1;
        // A bare @overload can produce both a decorator-range Function
        // record and a definition record. Consume the former only when
        // the reparsed wrapper matches its entire span, never by name.
        if annotation == "@overload"
            && ordered
                .last()
                .is_some_and(|(_, row)| is_wrapper(row) && same_range(previous, row))
        {
            ordered.pop();
        }
    }
    if count < 2 {
        return None;
    }
    let (binding, import) = match decorator? {
        "@t.overload" => ("t", "import typing as t"),
        "@typing.overload" => ("typing", "import typing"),
        "@overload" => ("overload", "from typing import overload"),
        _ => return None,
    };
    typing_binding(
        root,
        source,
        top.start_byte(),
        function.start_byte(),
        binding,
        import,
    )?;
    Some(index)
}

fn typing_binding(
    root: Node<'_>,
    source: &[u8],
    before: usize,
    until: usize,
    binding: &str,
    import: &str,
) -> Option<()> {
    let mut cursor = root.walk();
    let imported = root
        .named_children(&mut cursor)
        .take_while(|n| n.start_byte() < before)
        .find(|n| {
            if matches!(binding, "overload" | "final")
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
                    found |= item.utf8_text(source).ok() == Some(binding);
                }
                return found;
            }
            matches!(n.kind(), "import_statement" | "import_from_statement")
                && n.utf8_text(source).ok() == Some(import)
        })?;
    // Conservatively reject other uses that might rebind this spelling.
    if may_rebind(root, source, binding, imported.end_byte(), until) {
        return None;
    }
    Some(())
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
            // A direct call like factory = staticmethod(fn) and the
            // operands of an expression like isinstance(obj, A | B)
            // are reads. Assignment and named-expression targets have
            // distinct parents. Do not relax the typing import guard.
            if matches!(binding, "classmethod" | "staticmethod")
                && ((parent.kind() == "call"
                    && parent.child_by_field_name("function") == Some(node))
                    || parent.kind() == "binary_operator")
            {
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
