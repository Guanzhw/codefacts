//! Literal module syntax for the file-only impact query. These are not call
//! edges. In particular, a type import need not generate any JavaScript.
use super::{has, named, text, Node};
use tree_sitter::Tree;

use crate::indexer::module_sites::{Site, Syntax};

fn literal(node: Node<'_>, src: &str, kind: &'static str) -> Option<Site> {
    if node.kind() != "string" {
        return None;
    }
    let raw = text(node, src);
    let specifier = raw.get(1..raw.len().checked_sub(1)?)?;
    if !(matches!(specifier, "." | "..")
        || specifier.starts_with("./")
        || specifier.starts_with("../"))
        || specifier.contains(['\\', '\0', '\n', '\r'])
    {
        return None;
    }
    Some(Site {
        specifier: specifier.into(),
        line: node.start_position().row + 1,
        kind,
    })
}

fn site(node: Node<'_>, src: &str) -> Option<Site> {
    match node.kind() {
        "import_statement" | "export_statement" => {
            let source = node.child_by_field_name("source")?;
            let type_only =
                has(node, &["type"]) || text(node, src).starts_with("export type * from ");
            let kind = match (node.kind(), type_only) {
                ("import_statement", false) => "import",
                ("import_statement", true) => "type_import",
                (_, false) => "export",
                (_, true) => "type_export",
            };
            literal(source, src, kind)
        }
        "call_expression" => {
            let callee = node.child_by_field_name("function")?;
            if callee.kind() != "identifier"
                || text(callee, src) != "require"
                || has(node, &["optional_chain", "?."])
            {
                return None;
            }
            let args = node.child_by_field_name("arguments")?;
            let mut values = named(args);
            let only = values.next()?;
            if values.next().is_some() {
                return None;
            }
            literal(only, src, "require")
        }
        _ => None,
    }
}

// A require binding anywhere in this file is sufficient to abstain. A common
// false alarm would be require.resolve(), which is a use, not a definition.
pub(super) fn shadows_require(node: Node<'_>, src: &str) -> bool {
    if !matches!(
        node.kind(),
        "identifier" | "shorthand_property_identifier_pattern"
    ) {
        return false;
    }
    let id = text(node, src);
    if id != "require" && !id.contains('\\') {
        return false;
    }
    if node.kind() == "shorthand_property_identifier_pattern" {
        return true;
    }
    let Some(p) = node.parent() else { return true };
    match p.kind() {
        "variable_declarator"
        | "function_declaration"
        | "function_expression"
        | "generator_function"
        | "generator_function_declaration"
        | "class"
        | "class_declaration" => p.child_by_field_name("name") == Some(node),
        "assignment_expression"
        | "augmented_assignment_expression"
        | "assignment_pattern"
        | "for_in_statement" => p.child_by_field_name("left") == Some(node),
        "arrow_function" => p.child_by_field_name("parameter") == Some(node),
        "catch_clause" => p.child_by_field_name("parameter") == Some(node),
        "formal_parameters"
        | "required_parameter"
        | "optional_parameter"
        | "import_clause"
        | "import_specifier"
        | "namespace_import"
        | "import_require_clause"
        | "import_alias"
        | "rest_pattern"
        | "array_pattern"
        | "pair_pattern"
        | "update_expression"
        | "parenthesized_expression" => true,
        _ => false,
    }
}

// Some grammars reject an invalid escape in a tagged template even
// though the tag can inspect its raw value. TypeScript type templates
// can also contain escaped braces. For module syntax only, require every
// parse error to be one of these literal fragments and parse an aligned
// view again. Never substitute a delimiter, expression or module token.
fn template_view(root: Node<'_>, path: &str, src: &str) -> Option<Tree> {
    let mut stack = vec![root];
    let mut data = src.as_bytes().to_vec();
    let mut edits = 0;
    while let Some(n) = stack.pop() {
        if n.is_missing() {
            return None;
        }
        if !n.is_error() {
            stack.extend(n.children(&mut n.walk()).filter(|c| c.has_error()));
            continue;
        }
        let parent = n.parent()?;
        let fragment = text(n, src);
        match parent.kind() {
            "template_string" => {
                let call = parent.parent()?;
                if call.kind() != "call_expression"
                    || call.child_by_field_name("arguments") != Some(parent)
                    || !(fragment.starts_with("\\u") || fragment.starts_with("\\x"))
                    || !fragment.as_bytes()[2..]
                        .iter()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'{' | b'}'))
                {
                    return None;
                }
            }
            "template_literal_type" if matches!(fragment, "\\{" | "\\}") => (),
            _ => return None,
        }
        edits += 1;
        if edits > 256 || fragment.len() > 32 {
            return None;
        }
        data[n.byte_range()].fill(b'_');
    }
    if edits == 0 {
        return None;
    }
    use crate::indexer::CodeParser;
    CodeParser::new()
        .parse(
            std::str::from_utf8(&data).ok()?,
            CodeParser::detect_language(path)?,
        )
        .ok()
        .filter(|t| !t.root_node().has_error())
}

pub(crate) fn extract(tree: Tree, path: &str, src: &str, limit: usize) -> Option<Syntax> {
    let root = tree.root_node();
    let tree = if !root.has_error() {
        tree
    } else if let Some(view) = template_view(root, path, src) {
        view
    } else if path.ends_with(".ts") {
        let gaps = super::lexical::generator_separators(root, src);
        super::constructors::checked_view(root, src, gaps.as_deref())?
    } else {
        return None;
    };
    let mut cursor = tree.walk();
    let mut sites = Vec::new();
    let mut shadow = false;
    let mut truncated = false;
    'visit: loop {
        let node = cursor.node();
        shadow |= shadows_require(node, src);
        if let Some(site) = site(node, src) {
            if sites.len() == limit {
                truncated = true;
            } else {
                sites.push(site);
            }
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                break 'visit;
            }
        }
    }
    let before = sites.len();
    if shadow {
        sites.retain(|s| s.kind != "require");
    }
    let suppressed = before - sites.len();
    Some(Syntax {
        sites,
        shadowed: suppressed,
        truncated,
    })
}
