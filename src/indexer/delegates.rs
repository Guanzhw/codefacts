//! Three independent CommonJS syntax witnesses. Only the query joins them;
//! a delegates declaration never becomes a graph edge.
use std::collections::{HashMap, HashSet};

use tree_sitter::{Node, Tree};

#[derive(Debug)]
pub(crate) enum Fact {
    Export {
        member: String,
        line: u32,
        column: u32,
    },
    Declaration {
        receiver: String,
        target: String,
        member: String,
        line: u32,
        anchors: [u32; 3],
    },
    Wiring {
        facade: String,
        implementation: String,
        target: String,
        line: u32,
        anchors: [u32; 5],
    },
}

fn line(node: Node<'_>) -> u32 {
    node.start_position().row as u32 + 1
}

fn children(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    node.named_children(&mut node.walk())
        .filter(|n| !n.is_extra())
        .collect::<Vec<_>>()
        .into_iter()
}

fn text<'a>(node: Node<'_>, src: &'a str) -> &'a str {
    &src[node.byte_range()]
}

fn field<'a>(node: Node<'_>, name: &str, src: &'a str) -> Option<&'a str> {
    node.child_by_field_name(name).map(|n| text(n, src))
}

fn literal<'a>(node: Node<'_>, src: &'a str) -> Option<&'a str> {
    let inner = node.named_child(0)?;
    (node.kind() == "string"
        && inner.kind() == "string_fragment"
        && node.named_child_count() == 1
        && inner.byte_range().len() <= 128)
        .then(|| text(inner, src))
}

// Reject shadowed module globals and constructor imports. Keep only simple
// parameter and binding shapes; don't try to resolve nested destructuring.
fn shadows(scope: Node<'_>, src: &str, reserved: impl Fn(&str) -> bool) -> bool {
    children(scope).any(|stmt| match stmt.kind() {
        "import_statement" => true,
        "lexical_declaration" | "variable_declaration" => children(stmt).any(|decl| {
            decl.child_by_field_name("name")
                .is_none_or(|name| match name.kind() {
                    "identifier" => reserved(text(name, src)),
                    "object_pattern" => children(name).any(|p| {
                        p.kind() != "shorthand_property_identifier_pattern"
                            || reserved(text(p, src))
                    }),
                    _ => true,
                })
        }),
        "function_declaration" | "class_declaration" => {
            field(stmt, "name", src).is_some_and(&reserved)
        }
        _ => false,
    })
}

fn const_binding<'n, 's>(stmt: Node<'n>, src: &'s str) -> Option<(&'s str, Node<'n>)> {
    let decl = stmt.named_child(0)?;
    let name = decl.child_by_field_name("name")?;
    (stmt.child(0)?.kind() == "const"
        && stmt.named_child_count() == 1
        && name.kind() == "identifier")
        .then_some((text(name, src), decl.child_by_field_name("value")?))
}

fn argument<'a>(expr: Node<'a>, function: &str, src: &str) -> Option<Node<'a>> {
    let args = expr.child_by_field_name("arguments")?;
    (expr.kind() == "call_expression"
        && field(expr, "function", src)? == function
        && args.named_child_count() == 1)
        .then_some(args.named_child(0)?)
}

fn expression(stmt: Node<'_>) -> Option<Node<'_>> {
    (stmt.kind() == "expression_statement").then_some(stmt.named_child(0)?)
}

// Follow one complete, top-level fluent chain backwards. Reject unknown
// transforms (which need not return the same delegate), and nonliteral names.
fn declarations(
    mut call: Node<'_>,
    src: &str,
    alias: &str,
    receiver: &str,
    import: u32,
    export: u32,
    facts: &mut Vec<Fact>,
) -> Option<()> {
    let mut methods = vec![];
    loop {
        let func = call.child_by_field_name("function")?;
        let args = call.child_by_field_name("arguments")?;
        if call.kind() != "call_expression" {
            return None;
        }
        if func.kind() == "identifier" {
            if text(func, src) != alias
                || args.named_child_count() != 2
                || text(args.named_child(0)?, src) != receiver
            {
                return None;
            }
            let target = literal(args.named_child(1)?, src)?;
            for (member, position) in methods {
                facts.push(Fact::Declaration {
                    receiver: receiver.into(),
                    target: target.into(),
                    member,
                    line: position,
                    anchors: [import, export, line(func)],
                });
            }
            return Some(());
        }
        let property = func.child_by_field_name("property")?;
        if args.named_child_count() != 1 {
            return None;
        }
        let member = literal(args.named_child(0)?, src)?;
        match text(property, src) {
            "method" => methods.push((member.to_owned(), line(property))),
            "access" | "getter" | "setter" => {}
            _ => return None,
        }
        call = func.child_by_field_name("object")?;
    }
}

fn plain_method<'a>(item: Node<'_>, src: &'a str) -> Option<&'a str> {
    let name = item.child_by_field_name("name")?;
    (item.kind() == "method_definition"
        && name.kind() == "property_identifier"
        && item.child(0)? == name)
        .then(|| text(name, src))
}

type Imports<'a> = HashMap<&'a str, (String, u32)>;

// Resolve a pair of prototype slots within one class. The constructor
// creates both slots from imports. A single method creates an instance and
// attaches a property created from the second slot to that same instance.
fn wiring(class: Node<'_>, src: &str, imports: &Imports<'_>) -> Option<Vec<Fact>> {
    let body = class.child_by_field_name("body")?;
    let ctor = children(body).find(|n| plain_method(*n, src) == Some("constructor"))?;
    let params = ctor.child_by_field_name("parameters")?;
    let ctor_body = ctor.child_by_field_name("body")?;
    let reserved = |n: &str| n == "Object" || imports.contains_key(n);
    if field(class, "name", src).is_some_and(reserved)
        || children(params).any(|p| p.kind() != "identifier" || reserved(text(p, src)))
        || shadows(ctor_body, src, reserved)
    {
        return None;
    }
    let mut slots = HashMap::new();
    for stmt in children(ctor_body) {
        let Some(assign) = expression(stmt).filter(|a| a.kind() == "assignment_expression") else {
            continue;
        };
        let left = assign.child_by_field_name("left")?;
        let slot = text(left, src);
        if field(left, "object", src) != Some("this") || left.kind() != "member_expression" {
            continue;
        }
        if slots.contains_key(slot) {
            return None;
        }
        if let Some(binding) = argument(assign.child_by_field_name("right")?, "Object.create", src)
            .and_then(|arg| imports.get(text(arg, src)))
        {
            slots.insert(slot, (binding, line(stmt)));
        }
    }
    if slots.len() < 2 {
        return None;
    }
    let mut facts = vec![];
    for method in children(body).filter(|m| *m != ctor && plain_method(*m, src).is_some()) {
        let method_body = method.child_by_field_name("body")?;
        if children(method.child_by_field_name("parameters")?)
            .any(|p| p.kind() != "identifier" || text(p, src) == "Object")
            || shadows(method_body, src, |n| n == "Object")
        {
            continue;
        }
        let mut instances = HashMap::new();
        let mut attached = HashSet::new();
        for stmt in children(method_body) {
            if expression(stmt)
                .and_then(|e| field(e, "left", src))
                .is_some_and(|key| attached.contains(key) || slots.contains_key(key))
            {
                return None;
            }
            let Some((name, value)) = const_binding(stmt, src) else {
                continue;
            };
            if let Some(arg) = argument(value, "Object.create", src) {
                if let Some(slot) = slots.get(text(arg, src)) {
                    instances.insert(name, (slot, line(stmt)));
                }
                continue;
            }
            if value.kind() != "assignment_expression" {
                continue;
            }
            let left = value.child_by_field_name("left")?;
            let Some((base, property)) =
                field(left, "object", src).zip(field(left, "property", src))
            else {
                continue;
            };
            let Some((((facade, f_import), f_ctor), creation)) = instances.get(base) else {
                continue;
            };
            let Some(arg) = argument(value.child_by_field_name("right")?, "Object.create", src)
            else {
                continue;
            };
            let Some(((implementation, t_import), t_ctor)) = slots.get(text(arg, src)) else {
                continue;
            };
            if facade != implementation {
                if !attached.insert(text(left, src)) {
                    return None;
                }
                facts.push(Fact::Wiring {
                    facade: facade.clone(),
                    implementation: implementation.clone(),
                    target: property.into(),
                    line: line(left),
                    anchors: [*f_import, *t_import, *f_ctor, *t_ctor, *creation],
                });
            }
        }
    }
    Some(facts)
}

pub(super) fn extract(path: &str, src: &str, tree: &Tree) -> Vec<Fact> {
    let root = tree.root_node();
    if !src.contains("module.exports")
        || root.has_error()
        || shadows(root, src, |n| matches!(n, "require" | "Object" | "module"))
    {
        return vec![];
    }
    let mut imports = Imports::new();
    let mut delegate = None;
    let mut export = None;
    let mut facts = vec![];
    let mut object_export = false;
    for stmt in children(root) {
        let var = const_binding(stmt, src);
        if let Some((name, expr)) = var {
            if let Some(package) =
                argument(expr, "require", src).and_then(|node| literal(node, src))
            {
                if package == "delegates" {
                    delegate = Some((name, line(stmt)));
                }
                if let Some(relative) = package
                    .strip_prefix("./")
                    .filter(|p| !p.contains(['/', '\\']))
                {
                    let file = if relative.ends_with(".js") {
                        relative.to_owned()
                    } else {
                        format!("{relative}.js")
                    };
                    let dir = &path[..path.rfind('/').map_or(0, |i| i + 1)];
                    imports.insert(name, (format!("{dir}{file}"), line(stmt)));
                }
            }
        }
        let Some(expr) = var.map(|(_, n)| n).or_else(|| expression(stmt)) else {
            continue;
        };
        if expr.kind() == "assignment_expression"
            && field(expr, "left", src) == Some("module.exports")
        {
            let Some(rhs) = expr.child_by_field_name("right") else {
                continue;
            };
            if export.is_some() {
                return vec![];
            }
            export = Some((
                var.filter(|(n, _)| rhs.kind() == "object" && n.len() <= 128)
                    .map(|(n, _)| n),
                line(stmt),
            ));
            match rhs.kind() {
                "object" => {
                    object_export = true;
                    // A spread, computed key or duplicate could replace the method.
                    let mut names = HashSet::new();
                    let mut duplicates = HashSet::new();
                    for item in children(rhs) {
                        let Some(key) = item
                            .child_by_field_name("name")
                            .or_else(|| item.child_by_field_name("key"))
                        else {
                            return vec![];
                        };
                        if key.kind() != "property_identifier" {
                            return vec![];
                        }
                        if !names.insert(text(key, src)) {
                            duplicates.insert(text(key, src));
                        }
                    }
                    for item in children(rhs) {
                        if let Some(member) =
                            plain_method(item, src).filter(|m| !duplicates.contains(m))
                        {
                            facts.push(Fact::Export {
                                member: member.into(),
                                line: line(item),
                                column: item.start_position().column as u32,
                            });
                        }
                    }
                }
                "class" if imports.len() >= 2 => {
                    facts.extend(wiring(rhs, src, &imports).unwrap_or_default())
                }
                _ => {}
            }
        } else if object_export
            && expr
                .child_by_field_name("left")
                .and_then(|left| field(left, "object", src))
                .is_some_and(|obj| {
                    obj == "module.exports" || Some(obj) == export.and_then(|(n, _)| n)
                })
        {
            return vec![];
        } else if let (None, Some((alias, import)), Some((Some(receiver), export))) =
            (var, delegate, export)
        {
            declarations(expr, src, alias, receiver, import, export, &mut facts);
        }
    }
    // A later same-named delegation could replace the target on this facade.
    let mut names = HashSet::new();
    if facts
        .iter()
        .any(|f| matches!(f, Fact::Declaration {member,..} if !names.insert(member)))
    {
        return vec![];
    }
    facts
}
