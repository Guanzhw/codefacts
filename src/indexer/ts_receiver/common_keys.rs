//! CommonJS computed writes. An own named method can survive a write to
//! a Symbol slot, but only if the imported key is still a symbol at bind
//! time. A missing, ambiguous, shadowed or visibly mutable key is a veto.
use super::{has, named, relative_module, text, HashMap, HashSet, Node, Targets};
use serde::{Deserialize, Serialize};

#[derive(Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub(in crate::indexer) struct Facts {
    #[serde(default, skip_serializing_if = "super::common_class::Class::empty")]
    pub(super) class: super::common_class::Class,
    #[serde(default, skip_serializing_if = "super::factory::Facts::empty")]
    pub(super) factory: super::factory::Facts,
    symbols: Vec<String>,
    escaped: Vec<String>,
    uncertain: bool,
}

impl Facts {
    pub(in crate::indexer) fn needs_complete_graph(&self) -> bool {
        self.class.exported() || !self.symbols.is_empty()
    }

    pub(super) fn empty(&self) -> bool {
        self.class.empty()
            && self.factory.empty()
            && self.symbols.is_empty()
            && self.escaped.is_empty()
            && !self.uncertain
    }
}

fn single(n: Node<'_>) -> Option<Node<'_>> {
    let mut it = named(n);
    let first = it.next()?;
    it.next().is_none().then_some(first)
}

pub(super) fn spec<'a>(call: Node<'_>, s: &'a str) -> Option<&'a str> {
    if call.kind() != "call_expression"
        || text(call.child_by_field_name("function")?, s) != "require"
    {
        return None;
    }
    let arg = single(call.child_by_field_name("arguments")?)?;
    let value = single(arg)?;
    (arg.kind() == "string" && value.kind() == "string_fragment").then(|| text(value, s))
}

pub(super) fn path_for(path: &str, spec: &str) -> Option<String> {
    let leaf = spec.rsplit('/').next()?;
    // Resolve as a runtime JavaScript specifier even in a TS consumer.
    if leaf.ends_with(".js") && !leaf[..leaf.len() - 3].contains('.') {
        relative_module(&format!("{path}.js"), spec)
    } else if !leaf.contains('.') && !leaf.is_empty() {
        relative_module(&format!("{path}.js"), &format!("{spec}.js"))
    } else {
        None
    }
}

pub(super) fn destructured(call: Node<'_>) -> Option<Node<'_>> {
    let var = call.parent()?;
    let decl = var.parent()?;
    if var.kind() != "variable_declarator"
        || var.child_by_field_name("value") != Some(call)
        || decl.kind() != "lexical_declaration"
        || !has(decl, &["const"])
    {
        return None;
    }
    let pat = var.child_by_field_name("name")?;
    (pat.kind() == "object_pattern"
        && named(pat).all(|p| p.kind() == "shorthand_property_identifier_pattern"))
    .then_some(pat)
}

// A consumer retaining the export object can replace a slot without
// touching the defining module. Keep the veto for unchanged importers.
pub(super) fn facts(root: Node<'_>, path: &str, s: &str) -> Facts {
    let mut out = Facts {
        uncertain: root.has_error() && (s.contains("require") || s.contains("import")),
        ..Facts::default()
    };
    if path.ends_with(".js") && s.contains("module.exports") && s.contains("Symbol") {
        out.symbols = exports(root, s).unwrap_or_default();
    }
    if s.contains("require") || s.contains("import") || s.contains("from") {
        for (n, parent) in super::with_parent(root) {
            match n.kind() {
                "identifier"
                | "shorthand_property_identifier"
                | "shorthand_property_identifier_pattern"
                    if text(n, s) == "require" =>
                {
                    let Some(parent) = parent else {
                        continue;
                    };
                    if parent.kind() == "member_expression" && text(parent, s) == "require.main" {
                        continue;
                    }
                    if let Some(key) = spec(parent, s) {
                        if let Some(module) = path_for(path, key) {
                            if destructured(parent).is_none() {
                                out.escaped.push(module);
                            }
                        }
                    } else {
                        out.uncertain = true;
                    }
                }
                "property_identifier" if text(n, s) == "require" => out.uncertain = true,
                "import_statement" | "export_statement" => {
                    if let Some(lit) = n.child_by_field_name("source") {
                        if let Some(value) = single(lit).filter(|v| v.kind() == "string_fragment") {
                            if let Some(module) = path_for(path, text(value, s)) {
                                out.escaped.push(module);
                            }
                        } else {
                            out.uncertain = true;
                        }
                    }
                }
                "import" if parent.is_some_and(|v| v.kind() == "call_expression") => {
                    out.uncertain = true
                }
                _ => (),
            }
        }
        out.escaped.sort_unstable();
        out.escaped.dedup();
    }
    out
}

fn exports(root: Node<'_>, s: &str) -> Option<Vec<String>> {
    if root.has_error()
        || s.contains("\\u")
        || s.matches("module").count() != 1
        || s.matches("exports").count() != 1
        || s.contains("globalThis")
        || s.contains("eval")
        || s.contains("require")
        || s.contains("Reflect")
    {
        return None;
    }
    let expr = named(root)
        .filter(|n| n.kind() == "expression_statement")
        .filter_map(single)
        .find(|e| {
            e.kind() == "assignment_expression"
                && e.child_by_field_name("left")
                    .is_some_and(|x| text(x, s) == "module.exports")
        })?;
    let obj = expr.child_by_field_name("right")?;
    if obj.kind() != "object" {
        return None;
    }
    let mut seen = HashSet::new();
    let mut symbols = Vec::new();
    for item in named(obj) {
        let key = match item.kind() {
            "shorthand_property_identifier" => text(item, s),
            "pair" => text(
                item.child_by_field_name("key")
                    .filter(|k| k.kind() == "property_identifier")?,
                s,
            ),
            _ => return None,
        };
        if !seen.insert(key) || key == "__proto__" {
            return None;
        }
        if item.child_by_field_name("value").is_some_and(|v| {
            v.kind() == "call_expression"
                && v.child_by_field_name("function")
                    .is_some_and(|f| f.kind() == "identifier" && text(f, s) == "Symbol")
        }) {
            symbols.push(key.to_owned());
        }
    }
    if symbols.is_empty() || symbols.len() > 64 || s.matches("Symbol").count() != symbols.len() {
        return None;
    }
    symbols.sort_unstable();
    Some(symbols)
}

// A different binding with the same spelling could hide a module global.
// Permit the declaration itself and only the indicated uses.
fn only_uses(root: Node<'_>, s: &str, ids: &HashMap<&str, Node<'_>>, base: Option<&str>) -> bool {
    let mut todo = vec![root];
    while let Some(n) = todo.pop() {
        todo.extend(named(n));
        if !matches!(
            n.kind(),
            "identifier"
                | "shorthand_property_identifier_pattern"
                | "shorthand_property_identifier"
        ) {
            continue;
        }
        let id = text(n, s);
        let Some(parent) = n.parent() else {
            return false;
        };
        if id == "require" {
            if parent.child_by_field_name("function") != Some(n) || spec(parent, s).is_none() {
                return false;
            }
        } else if let Some(decl) = ids.get(id) {
            if n == *decl {
                continue;
            }
            if Some(id) == base {
                if parent.kind() != "class_heritage" {
                    return false;
                }
            } else if parent.kind() != "subscript_expression"
                || parent.child_by_field_name("index") != Some(n)
            {
                return false;
            }
        }
    }
    true
}

// Standard Node base classes only. Never infer an inherited method or
// transfer this rule to a local replacement or an arbitrary package.
fn core_base(name: &str, package: &str, destructure: bool) -> bool {
    let module = package.strip_prefix("node:").unwrap_or(package);
    match (module, name) {
        ("events", "EventEmitter") => true,
        ("stream", "Writable" | "Readable" | "Duplex" | "Transform" | "PassThrough") => destructure,
        _ => false,
    }
}

pub(super) fn proof(
    root: Node<'_>,
    path: &str,
    s: &str,
    base: Option<&str>,
    keys: &HashSet<&str>,
) -> Option<String> {
    if keys.len() > 8
        || s.contains("\\u")
        || s.contains("require.cache")
        || s.contains("module.require")
    {
        return None;
    }
    let mut bindings = HashMap::new();
    let mut required = Vec::new();
    let mut base_seen = false;
    for decl in named(root).filter(|n| n.kind() == "lexical_declaration" && has(*n, &["const"])) {
        for var in named(decl).filter(|n| n.kind() == "variable_declarator") {
            let call = var.child_by_field_name("value")?;
            let Some(spec) = spec(call, s) else { continue };
            let target = var.child_by_field_name("name")?;
            let pat = destructured(call);
            let names = match pat {
                Some(pat) => named(pat).collect(),
                None if target.kind() == "identifier" => vec![target],
                _ => continue,
            };
            for name in names {
                let id = text(name, s);
                if Some(id) == base && core_base(id, spec, pat.is_some()) {
                    base_seen = true;
                } else if keys.contains(id) && pat.is_some() {
                    required.push((path_for(path, spec)?, id));
                } else {
                    continue;
                }
                if bindings.insert(id, name).is_some() {
                    return None;
                }
            }
        }
    }
    if base.is_some() != base_seen
        || required.len() != keys.len()
        || !only_uses(root, s, &bindings, base)
    {
        return None;
    }
    required.sort_unstable();
    serde_json::to_string(&required).ok()
}

impl Targets {
    pub(super) fn current_keys(&self, encoded: &str) -> bool {
        serde_json::from_str::<Vec<(&str, &str)>>(encoded).is_ok_and(|keys| {
            keys.into_iter().all(|(module, name)| {
                !self.cjs_uncertain
                    && !self.cjs_veto.contains(module)
                    && self
                        .declarations
                        .get(module)
                        .is_some_and(|d| d.common.symbols.iter().any(|k| k == name))
            })
        })
    }
    pub(in crate::indexer) fn guard_commonjs(&mut self, bare: &[String], incomplete: bool) {
        self.guard_classes(bare, incomplete);
        self.guard_factories(bare);
        self.cjs_uncertain = incomplete;
        self.bare_supers
            .extend(bare.iter().map(|stem| format!("{stem}.js")));
        self.cjs_veto
            .extend(bare.iter().map(|stem| format!("{stem}.js")));
        for d in self.declarations.values() {
            self.cjs_uncertain |= d.common.uncertain;
            self.cjs_veto.extend(d.common.escaped.iter().cloned());
        }
    }
}

// Integer and arithmetic index writes cannot replace an ordinary named
// method. '+' can concatenate strings, so it is not included here.
pub(super) fn numeric(index: Node<'_>) -> bool {
    index.kind() == "number"
        || (index.kind() == "binary_expression"
            && has(
                index,
                &["-", "*", "/", "%", "<<", ">>", ">>>", "&", "|", "^"],
            ))
}

// Recognize just the built-in null-prototype factory. A second value use
// of Object may shadow the name, mutate create or pass it to other code.
fn null_dictionary(root: Node<'_>, expr: Node<'_>, s: &str) -> bool {
    if expr.kind() != "call_expression"
        || root.descendant_count() > 80_000
        || s.contains("\\u")
        || has(expr, &["optional_chain", "?."])
    {
        return false;
    }
    let Some(factory) = expr.child_by_field_name("function") else {
        return false;
    };
    let Some(obj) = factory.child_by_field_name("object") else {
        return false;
    };
    if factory.kind() != "member_expression"
        || text(factory, s) != "Object.create"
        || expr
            .child_by_field_name("arguments")
            .and_then(single)
            .is_none_or(|v| v.kind() != "null")
    {
        return false;
    }
    let mut todo = vec![root];
    while let Some(n) = todo.pop() {
        if n != obj
            && (n.kind() == "with_statement"
                || matches!(
                    n.kind(),
                    "identifier"
                        | "shorthand_property_identifier"
                        | "shorthand_property_identifier_pattern"
                        | "property_identifier"
                        | "string_fragment"
                ) && matches!(
                    text(n, s),
                    "Object" | "eval" | "globalThis" | "global" | "window" | "self"
                ))
        {
            return false;
        }
        todo.extend(named(n));
    }
    true
}

// A computed write to a separate record is not a write through a receiver
// alias. Allow just one store to a method-local empty const, followed only by
// argument uses. Scope changes, aliases and an exhausted budget fail closed.
pub(super) fn fresh_record(root: Node<'_>, lhs: Node<'_>, s: &str, remaining: &mut usize) -> bool {
    let Some(object) = lhs
        .child_by_field_name("object")
        .filter(|n| n.kind() == "identifier")
    else {
        return false;
    };
    let name = text(object, s);
    if matches!(name, "Object" | "Reflect" | "Symbol" | "arguments") || *remaining == 0 {
        return false;
    }
    *remaining -= 1;
    let Some(stmt) = lhs
        .parent()
        .and_then(|a| a.parent())
        .filter(|n| n.kind() == "expression_statement")
    else {
        return false;
    };
    let mut body = stmt;
    for _ in 0..16 {
        let Some(parent) = body.parent() else {
            return false;
        };
        match parent.kind() {
            "method_definition" if body.kind() == "statement_block" => break,
            "statement_block" | "if_statement" | "else_clause" | "try_statement"
            | "for_in_statement" => body = parent,
            _ => return false,
        }
    }
    if body
        .parent()
        .is_none_or(|p| p.kind() != "method_definition")
        || body.byte_range().len() > 16 * 1024
        || body.has_error()
        || text(body, s).contains("\\u")
    {
        return false;
    }
    let Some(boundary) = named(body).find(|n| n.byte_range().contains(&stmt.start_byte())) else {
        return false;
    };
    let Some(binding) = named(body)
        .take_while(|n| n.end_byte() <= stmt.start_byte())
        .filter(|n| n.kind() == "lexical_declaration" && has(*n, &["const"]))
        .filter_map(single)
        .filter(|v| {
            v.kind() == "variable_declarator"
                && v.child_by_field_name("name")
                    .is_some_and(|n| n.kind() == "identifier" && text(n, s) == name)
                && v.child_by_field_name("value").is_some_and(|v| {
                    (v.kind() == "object" && named(v).next().is_none())
                        || null_dictionary(root, v, s)
                })
        })
        .filter_map(|v| v.child_by_field_name("name"))
        .find(|n| n.kind() == "identifier" && text(*n, s) == name)
    else {
        return false;
    };
    let mut todo = vec![body];
    while let Some(n) = todo.pop() {
        if matches!(
            n.kind(),
            "identifier"
                | "shorthand_property_identifier"
                | "shorthand_property_identifier_pattern"
        ) && text(n, s) == name
            && n != object
            && n != binding
            && !(n.start_byte() >= boundary.end_byte()
                && n.parent().is_some_and(|p| {
                    p.kind() == "arguments"
                        || (p.kind() == "return_statement" && p.parent() == Some(body))
                }))
        {
            return false;
        }
        todo.extend(named(n));
    }
    true
}
