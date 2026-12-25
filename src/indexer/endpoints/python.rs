//! Python HTTP evidence is syntactic. Bind each decorator to its own function,
//! never by looking for a similarly named handler elsewhere in the repository.
use super::{Node, RouteCandidate};
use std::collections::{BTreeMap, BTreeSet};
use tree_sitter::Tree;
mod mount;
pub(crate) use mount::{request_sites, Include};

#[derive(Debug, Clone, Default)]
pub(crate) struct Module {
    pub imports: BTreeMap<String, String>,
    pub owners: BTreeMap<String, Owner>,
    pub declarations: Vec<Declaration>,
    pub includes: Vec<Include>,
    pub names: BTreeSet<String>,
    pub defaults: BTreeMap<String, (String, u32)>,
    pub instances: BTreeMap<String, String>,
}
#[derive(Debug, Clone)]
pub(crate) struct Owner {
    pub kind: String,
    pub prefix: String,
    pub line: u32,
}
#[derive(Debug, Clone)]
pub(crate) struct Declaration {
    pub owner: String,
    pub pattern: String,
    pub verb: &'static str,
    pub line: u32,
    pub handler: String,
    pub handler_line: u32,
    pub receiver: Owner,
    pub module: bool,
    end: u32,
    col: u32,
    end_col: u32,
}

fn children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|c| c.kind() != "comment")
        .collect()
}
fn row(n: Node<'_>) -> u32 {
    n.start_position().row as u32 + 1
}
fn text<'s>(s: &'s str, n: Node<'_>) -> &'s str {
    &s[n.byte_range()]
}
fn literal<'s>(s: &'s str, node: Node<'_>) -> Option<&'s str> {
    if node.kind() != "string" {
        return None;
    }
    let value = text(s, node);
    let q = value.chars().next()?;
    if !matches!(q, '\'' | '"') {
        return None;
    }
    let inner = value.strip_prefix(q)?.strip_suffix(q)?;
    (!inner.contains(['\\', q]) && !inner.chars().any(char::is_control) && inner.len() <= 1024)
        .then_some(inner)
}
pub(crate) fn verb(s: &str) -> Option<&'static str> {
    Some(match s.to_ascii_uppercase().as_str() {
        "GET" => "GET",
        "PUT" => "PUT",
        "POST" => "POST",
        "PATCH" => "PATCH",
        "HEAD" => "HEAD",
        "OPTIONS" => "OPTIONS",
        "DELETE" => "DELETE",
        "TRACE" => "TRACE",
        "CONNECT" => "CONNECT",
        _ => return None,
    })
}
fn arg<'a>(call: Node<'a>, s: &str, key: &str, position: Option<usize>) -> Option<Node<'a>> {
    for (i, n) in children(call.child_by_field_name("arguments")?)
        .into_iter()
        .enumerate()
    {
        if n.kind() == "keyword_argument" {
            if text(s, n.child_by_field_name("name")?) == key {
                return n.child_by_field_name("value");
            }
        } else if position == Some(i) {
            return Some(n);
        }
    }
    None
}
fn simple(call: Node<'_>) -> bool {
    call.child_by_field_name("arguments").is_some_and(|a| {
        !children(a)
            .iter()
            .any(|c| matches!(c.kind(), "dictionary_splat" | "list_splat"))
    })
}

fn imported(stmt: Node<'_>, s: &str) -> Vec<(String, String)> {
    let module = stmt.child_by_field_name("module_name");
    let parent = module.map_or("", |n| text(s, n));
    let mut out = vec![];
    let mut c = stmt.walk();
    for n in stmt.children_by_field_name("name", &mut c) {
        let name = text(s, n.child_by_field_name("name").unwrap_or(n));
        let short = n
            .child_by_field_name("alias")
            .map(|a| text(s, a))
            .unwrap_or_else(|| name.split('.').next().unwrap_or(name));
        let path = if module.is_some() {
            format!(
                "{parent}{}{name}",
                if parent.ends_with('.') { "" } else { "." }
            )
        } else if n.kind() == "aliased_import" {
            name.into()
        } else {
            short.into()
        };
        out.push((short.into(), path));
    }
    out
}
fn assign<'a>(n: Node<'a>, s: &'a str) -> Option<(&'a str, Node<'a>)> {
    if n.kind() != "expression_statement" {
        return None;
    }
    let a = n
        .named_child(0)
        .filter(|child| child.kind() == "assignment")?;
    let var = a
        .child_by_field_name("left")
        .filter(|t| t.kind() == "identifier")?;
    Some((text(s, var), a.child_by_field_name("right")?))
}
fn receiver(call: Node<'_>, s: &str, imports: &BTreeMap<String, String>) -> Option<Owner> {
    if call.kind() != "call" || !simple(call) {
        return None;
    }
    let ctor = text(s, call.child_by_field_name("function")?);
    let (head, tail) = ctor.split_once('.').unwrap_or((ctor, ""));
    let mut kind = imports.get(head)?.clone();
    if !tail.is_empty() {
        kind.push('.');
        kind.push_str(tail)
    }
    let prefix = match kind.as_str() {
        "flask.Flask" | "quart.Quart" | "fastapi.FastAPI" | "aiohttp.web.RouteTableDef" => "",
        "flask.Blueprint" | "quart.Blueprint" => "url_prefix",
        "fastapi.APIRouter" | "fastapi.routing.APIRouter" => "prefix",
        _ => return None,
    };
    let literal = match arg(call, s, prefix, None) {
        Some(n) => literal(s, n)?,
        None => "",
    };
    if !literal.is_empty() && !literal.starts_with('/') {
        return None;
    }
    Some(Owner {
        kind,
        prefix: literal.to_owned(),
        line: row(call),
    })
}
fn declaration(node: Node<'_>, s: &str, module: &Module, global: bool) -> Option<Vec<Declaration>> {
    let f = node
        .child_by_field_name("definition")
        .filter(|n| n.kind() == "function_definition")?;
    let name = text(s, f.child_by_field_name("name")?);
    let mut result = vec![];
    for dec in children(node)
        .into_iter()
        .filter(|n| n.kind() == "decorator")
    {
        let Some(call) = dec
            .named_child(0)
            .filter(|n| n.kind() == "call" && simple(*n))
        else {
            continue;
        };
        let Some(func) = call.child_by_field_name("function") else {
            continue;
        };
        let Some((obj, method)) = text(s, func).split_once('.') else {
            continue;
        };
        let Some(owner) = module.owners.get(obj).filter(|o| o.line < row(dec)) else {
            continue;
        };
        let aio = owner.kind.starts_with("aiohttp.");
        let fast = owner.kind.starts_with("fastapi.");
        let mut methods = Vec::new();
        let mut i = 0;
        if method == "route" && aio {
            i = 1;
            if let Some(v) = arg(call, s, "method", Some(0))
                .and_then(|n| literal(s, n))
                .and_then(verb)
            {
                methods.push(v)
            }
        } else if method == "route" || method == "api_route" && fast {
            if let Some(list) = arg(call, s, "methods", None) {
                if matches!(list.kind(), "list" | "tuple" | "set") {
                    for n in children(list) {
                        if let Some(v) = literal(s, n).and_then(verb) {
                            methods.push(v)
                        }
                    }
                }
            } else {
                methods.push("GET")
            }
        } else if let Some(v) = verb(method).filter(|v| v.to_ascii_lowercase() == method) {
            methods.push(v)
        }
        let key = if fast || aio { "path" } else { "rule" };
        let Some(pattern) = arg(call, s, key, Some(i)).and_then(|n| literal(s, n)) else {
            continue;
        };
        if !pattern.starts_with('/') && (!pattern.is_empty() || owner.prefix.is_empty()) {
            continue;
        }
        methods.sort_unstable();
        methods.dedup();
        for verb in methods {
            result.push(Declaration {
                owner: obj.into(),
                pattern: format!("{}{pattern}", owner.prefix.trim_end_matches('/')),
                verb,
                line: row(dec),
                handler: name.into(),
                handler_line: row(f),
                receiver: owner.clone(),
                module: global,
                end: dec.end_position().row as u32 + 1,
                col: dec.start_position().column as u32,
                end_col: dec.end_position().column as u32,
            })
        }
    }
    Some(result)
}

fn scan(root: Node<'_>, s: &str, m: &mut Module, global: bool) {
    let mut duplicates = BTreeSet::new();
    let mut bound = BTreeSet::new();
    let statements = children(root);
    for &stmt in &statements {
        let mut names = vec![];
        if matches!(stmt.kind(), "import_statement" | "import_from_statement") {
            for (name, _) in imported(stmt, s) {
                names.push(name)
            }
        } else if let Some((name, _)) = assign(stmt, s) {
            names.push(name.to_owned())
        } else if let Some(name) = stmt
            .child_by_field_name("definition")
            .unwrap_or(stmt)
            .child_by_field_name("name")
        {
            names.push(text(s, name).to_owned());
        }
        for name in names {
            if !bound.insert(name.clone()) {
                duplicates.insert(name.clone());
            }
            m.names.insert(name);
        }
    }
    for key in &bound {
        m.imports.remove(key);
        m.owners.remove(key);
    }
    for n in statements {
        match n.kind() {
            "import_statement" | "import_from_statement" => {
                for (name, value) in imported(n, s) {
                    if !duplicates.contains(&name) {
                        m.imports.insert(name, value);
                    }
                }
            }
            "expression_statement" => {
                if let Some((name, call)) = assign(n, s) {
                    if duplicates.contains(name) {
                        continue;
                    }
                    if let Some(owner) = receiver(call, s, &m.imports) {
                        m.owners.insert(name.into(), owner);
                    }
                    if global && call.kind() == "call" {
                        if let Some(f) = call
                            .child_by_field_name("function")
                            .filter(|x| x.kind() == "identifier")
                        {
                            m.instances.insert(name.into(), text(s, f).into());
                        }
                    }
                } else if global {
                    if let Some(include) = mount::registration(n, s, m) {
                        m.includes.push(include)
                    }
                }
            }
            "class_definition" if global => mount::settings(n, s, m),
            "decorated_definition" => {
                if let Some(items) = declaration(n, s, m, global) {
                    m.declarations.extend(items)
                }
            }
            "function_definition" if global => {
                if let Some(body) = n.child_by_field_name("body") {
                    let mut local = Module {
                        imports: m.imports.clone(),
                        ..Module::default()
                    };
                    if let Some(args) = n.child_by_field_name("parameters") {
                        for a in children(args) {
                            if let Some(arg) = a
                                .child_by_field_name("name")
                                .or_else(|| a.named_child(0))
                                .or(Some(a))
                            {
                                local.imports.remove(text(s, arg));
                            }
                        }
                    }
                    scan(body, s, &mut local, false);
                    m.declarations.extend(local.declarations);
                }
            }
            _ => {}
        }
    }
}
pub(crate) fn module(tree: &Tree, s: &str) -> Module {
    let mut out = Module::default();
    if !tree.root_node().has_error() {
        scan(tree.root_node(), s, &mut out, true)
    }
    out
}
pub(super) fn collect(tree: &Tree, s: &str, out: &mut Vec<RouteCandidate>) {
    if !s.contains('@') {
        return;
    }
    for d in module(tree, s).declarations {
        out.push(RouteCandidate {
            verb: d.verb,
            path: d.pattern,
            start_line: d.line,
            end_line: d.end,
            start_column: d.col,
            end_column: d.end_col,
            handler_names: vec![],
        })
    }
}
