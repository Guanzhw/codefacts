//! Direct lexical super calls on a relative ES class import.
//!
//! An instance's dynamic type does not choose the home object of a super
//! access. Only bind the immediate parent and its own plain method. Recheck
//! the source module, export and known prototype writes at materialization.
use super::super::{enclosing_method, esm, javascript};
use super::{
    has, named, receiver_method, relative_module, text, token_position, Facts, HashMap, HashSet,
    Node, Targets,
};

type Imports<'s> = HashMap<&'s str, (usize, String, &'s str)>;

fn imports<'s>(root: Node<'_>, path: &str, s: &'s str) -> Imports<'s> {
    let mut out = Imports::new();
    for stmt in named(root).filter(|n| n.kind() == "import_statement" && !has(*n, &["type"])) {
        if javascript(path) && named(stmt).any(|n| n.kind() == "import_attribute") {
            continue;
        }
        let Some(stem) = stmt
            .child_by_field_name("source")
            .filter(|v| v.named_child_count() == 1)
            .and_then(|v| v.named_child(0))
            .filter(|n| n.kind() == "string_fragment")
            .and_then(|v| relative_module(path, text(v, s)))
            .filter(|m| {
                javascript(path) || !m.rsplit('/').next().unwrap_or_default().contains('.')
            })
        else {
            continue;
        };
        for n in named(stmt)
            .filter(|n| n.kind() == "import_clause")
            .flat_map(named)
        {
            if n.kind() == "identifier" {
                out.insert(text(n, s), (n.id(), stem.clone(), "default"));
            } else if n.kind() == "named_imports" {
                for spec in
                    named(n).filter(|n| n.kind() == "import_specifier" && !has(*n, &["type"]))
                {
                    let Some(key) = spec
                        .child_by_field_name("name")
                        .filter(|v| v.kind() == "identifier")
                    else {
                        continue;
                    };
                    let local = spec.child_by_field_name("alias").unwrap_or(key);
                    out.insert(text(local, s), (local.id(), stem.clone(), text(key, s)));
                }
            }
        }
    }
    out
}

// Ignore a literal CommonJS module marker, never arbitrary property writes.
fn marker(n: Node<'_>, s: &str) -> bool {
    let Some(parent) = n.parent() else {
        return false;
    };
    let Some(call) = parent.parent() else {
        return false;
    };
    if call.kind() != "call_expression" || text(parent, s) != "Object.defineProperty" {
        return false;
    }
    let Some(args) = call.child_by_field_name("arguments") else {
        return false;
    };
    let mut args = named(args);
    args.next()
        .is_some_and(|arg| arg.kind() == "identifier" && text(arg, s) == "exports")
        && args.next().is_some_and(|arg| {
            arg.kind() == "string" && matches!(text(arg, s), "'__esModule'" | "\"__esModule\"")
        })
        && args.next().is_some_and(|arg| {
            arg.kind() == "object"
                && arg.named_child_count() == 1
                && arg
                    .named_child(0)
                    .filter(|n| n.kind() == "pair")
                    .is_some_and(|pair| {
                        pair.child_by_field_name("key")
                            .is_some_and(|v| text(v, s) == "value")
                            && pair
                                .child_by_field_name("value")
                                .is_some_and(|v| v.kind() == "true")
                    })
        })
        && args.next().is_none()
}

fn exported_class(stmt: Node<'_>) -> Option<Node<'_>> {
    (stmt.kind() == "export_statement").then_some(())?;
    stmt.child_by_field_name("declaration")
        .filter(|d| matches!(d.kind(), "class_declaration" | "abstract_class_declaration"))
}

// Reading class metadata via this.constructor.NAME does not expose the
// constructor itself. Keep aliases, computed keys and possible writes out.
fn class_metadata(n: Node<'_>, s: &str) -> bool {
    let Some(ctor) = n.parent() else {
        return false;
    };
    let Some(read) = ctor.parent() else {
        return false;
    };
    if ctor.kind() != "member_expression"
        || ctor.child_by_field_name("property") != Some(n)
        || ctor
            .child_by_field_name("object")
            .is_none_or(|v| v.kind() != "this")
        || read.kind() != "member_expression"
        || read.child_by_field_name("object") != Some(ctor)
        || !read.child_by_field_name("property").is_some_and(|v| {
            v.kind() == "property_identifier"
                && !matches!(text(v, s), "constructor" | "__proto__" | "prototype")
        })
    {
        return false;
    }
    read.parent().is_some_and(|p| match p.kind() {
        "arguments" | "spread_element" | "template_substitution" => true,
        "assignment_pattern" => p.child_by_field_name("right") == Some(read),
        "member_expression" => p.child_by_field_name("object") == Some(read),
        _ => false,
    })
}

// Calling a property of a local class does not reassign the binding.
// This exception applies only to identifying a subclass for propagation,
// never to choosing a new method on the class.
fn own_class_use(n: Node<'_>, s: &str) -> bool {
    n.parent().is_some_and(|p| {
        p.kind() == "member_expression"
            && p.child_by_field_name("object") == Some(n)
            && p.child_by_field_name("property").is_some_and(|prop| {
                prop.kind() == "property_identifier"
                    && !matches!(text(prop, s), "constructor" | "prototype" | "__proto__")
            })
            && p.parent().is_some_and(|call| {
                call.kind() == "call_expression" && call.child_by_field_name("function") == Some(p)
            })
    })
}

/// Record lexical sites. If a module's sole export is a stable local
/// subclass, also return its parent module for the mutation guard.
pub(super) fn collect(
    root: Node<'_>,
    path: &str,
    s: &str,
    facts: &mut Facts,
    sites: &mut HashMap<String, String>,
    js_exports: Option<&esm::Exports>,
) -> Option<String> {
    if facts.owners.is_empty()
        || !s.contains("export")
        || !s.contains("class")
        || root.descendant_count() > 60_000
        || s.contains("\\x")
    {
        return None;
    }
    let js = js_exports.is_some();
    let imports = if (js || s.contains("super")) && s.contains("extends") {
        imports(root, path, s)
    } else {
        Imports::new()
    };
    let mut bases = HashMap::new();
    let mut bodies = HashMap::new();
    let mut exports = HashSet::new();
    let mut stable = true;
    for stmt in named(root).filter(|n| n.kind() == "export_statement") {
        if has(stmt, &["=", "*"]) {
            stable = false;
        }
        if has(stmt, &["default"]) && !exports.insert("default") {
            stable = false;
        }
        for spec in named(stmt)
            .filter(|v| v.kind() == "export_clause")
            .flat_map(named)
        {
            let Some(key) = spec
                .child_by_field_name("alias")
                .or_else(|| spec.child_by_field_name("name"))
            else {
                stable = false;
                continue;
            };
            if key.kind() != "identifier" || !exports.insert(text(key, s)) {
                stable = false;
            }
        }
    }
    // Work from the exporter's existing declaration table. An identifier
    // export and the class can be separate top-level statements.
    let detached = js_exports.and_then(|_| {
        named(root)
            .find(|stmt| stmt.kind() == "export_statement" && has(*stmt, &["default"]))
            .and_then(|stmt| stmt.child_by_field_name("value"))
            .filter(|id| id.kind() == "identifier")
    });
    let single_export = js
        && detached.is_some()
        && named(root)
            .filter(|n| n.kind() == "export_statement")
            .take(2)
            .count()
            == 1;
    let mut standalone = None;
    for stmt in named(root) {
        let direct = exported_class(stmt);
        let Some(class) = direct.or_else(|| {
            (stmt.kind() == "class_declaration"
                && detached.is_some_and(|id| id.start_byte() >= stmt.end_byte())
                && js_exports.is_some_and(|table| table.default_class(stmt)))
            .then_some(stmt)
        }) else {
            continue;
        };
        let Some(name) = class.child_by_field_name("name") else {
            continue;
        };
        let local = text(name, s);
        if !facts.owners.contains_key(local) {
            continue;
        }
        let export = if direct.is_none() || has(stmt, &["default"]) {
            "default"
        } else {
            local
        };
        let Some(h) = named(class).find(|v| v.kind() == "class_heritage") else {
            if export != "default" && !exports.insert(local) {
                stable = false;
            }
            bases.insert(local, export);
            continue;
        };
        let base = if js {
            // JS has a direct expression here. TS wraps it in extends_clause.
            named(h).find(|v| v.kind() != "comment")
        } else {
            named(h)
                .find(|v| v.kind() == "extends_clause")
                .and_then(|v| v.child_by_field_name("value"))
        };
        let Some(base) = base.filter(|v| v.kind() == "identifier") else {
            continue;
        };
        let key = text(base, s);
        if imports.contains_key(key) {
            if single_export && direct.is_none() {
                standalone = Some((local, key));
            }
            // An own method on the immediate prototype still wins when that
            // class extends another import. Never search past the first class.
            if js {
                if export != "default" && !exports.insert(local) {
                    stable = false;
                }
                bases.insert(local, export);
            }
            if let Some(body) = class.child_by_field_name("body") {
                bodies.insert(body.id(), key);
            }
        }
    }
    if bases.is_empty() && bodies.is_empty() {
        return None;
    }
    let mut pending = vec![root];
    let mut blocked = HashSet::new();
    let mut calls = Vec::new();
    while let Some(n) = pending.pop() {
        pending.extend(named(n));
        match n.kind() {
            "import" if js => {
                standalone = None;
            }
            "decorator"
            | "class_static_block"
            | "internal_module"
            | "ambient_declaration"
            | "with_statement" => return None,
            "type_identifier"
                if imports.contains_key(text(n, s))
                    && n.parent()
                        .is_some_and(|p| p.child_by_field_name("name") == Some(n)) =>
            {
                blocked.insert(text(n, s));
            }
            "identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern"
            | "property_identifier"
            | "string_fragment" => {
                let k = text(n, s);
                match k {
                    "prototype" | "__proto__" | "setPrototypeOf" | "getPrototypeOf"
                    | "__defineGetter__" | "__defineSetter__" | "eval" | "Reflect" | "Proxy"
                    | "defineProperties" => return None,
                    "defineProperty" if !marker(n, s) => return None,
                    "constructor"
                        if n.parent().is_none_or(|v| v.kind() != "method_definition")
                            && !(js && class_metadata(n, s)) =>
                    {
                        return None
                    }
                    "exports" | "module" => stable = false,
                    _ => (),
                }
                if matches!(n.kind(), "string_fragment" | "property_identifier") {
                    continue;
                }
                let own_name = js
                    && (Some(n) == detached
                        || n.parent().is_some_and(|p| {
                            p.kind() == "class_declaration"
                                && p.child_by_field_name("name") == Some(n)
                                && p.parent()
                                    .is_some_and(|q| q.kind() == "export_statement" || q == root)
                        }));
                if bases.contains_key(k) && !own_name {
                    if standalone.is_some_and(|(x, _)| x == k) && !own_class_use(n, s) {
                        standalone = None;
                    }
                    blocked.insert(k);
                }
                if let Some((id, _, _)) = imports.get(k) {
                    if n.id() != *id
                        && !n.parent().is_some_and(|p| {
                            if js {
                                p.kind() == "class_heritage"
                            } else {
                                p.kind() == "extends_clause"
                                    && p.child_by_field_name("value") == Some(n)
                            }
                        })
                    {
                        blocked.insert(k);
                    }
                }
            }
            "super" => {
                let Some(member) = receiver_method(n) else {
                    continue;
                };
                let Some(body) = enclosing_method(n).and_then(|m| m.parent()) else {
                    continue;
                };
                if let Some(&key) = bodies.get(&body.id()) {
                    calls.push((key, member))
                }
            }
            _ => (),
        }
    }
    if stable {
        for (name, export) in bases {
            if !blocked.contains(name) {
                if let Some(owner) = facts.owners.get_mut(name) {
                    owner.super_export = Some(export.into());
                }
            }
        }
    }
    // Mixed CommonJS assignments make the ES module identity uncertain.
    if js && !stable {
        return None;
    }
    for (key, member) in calls {
        if blocked.contains(key) {
            continue;
        }
        let Some((_, stem, export)) = imports.get(key) else {
            continue;
        };
        let Some(pos) = token_position(member, s.as_bytes()) else {
            continue;
        };
        if let Ok(ty) = serde_json::to_string(&(stem, export)) {
            sites.insert(pos, ty);
        }
    }
    let (_, base) = standalone?;
    let (_, module, _) = imports.get(base)?;
    // Preserve conservative forwarding for actual re-exports, aliases,
    // namespace imports and any additional use of this base.
    if !stable
        || blocked.contains(base)
        || s.contains("require")
        || s.contains("import(")
        || !javascript(module)
        || imports.values().filter(|(_, m, _)| m == module).count() != 1
        || named(root)
            .filter(|n| n.kind() == "import_statement")
            .any(|n| {
                named(n).any(|c| {
                    c.kind() == "import_clause" && named(c).any(|i| i.kind() == "namespace_import")
                })
            })
    {
        return None;
    }
    Some(super::super::mutations::stem(module).to_owned())
}

impl Targets {
    pub(in crate::indexer::ts_receiver) fn imported_super_method(
        &self,
        caller: &str,
        raw: &str,
        name: &str,
    ) -> Option<&str> {
        let (stem, export): (&str, &str) = serde_json::from_str(raw).ok()?;
        let file = if javascript(caller) {
            javascript(stem).then_some(stem)?
        } else {
            let path = self.typed.paths.get(stem)?;
            if path
                .strip_suffix(".ts")
                .or_else(|| path.strip_suffix(".tsx"))
                != Some(stem)
                || self.shadowed_modules.contains(stem)
            {
                return None;
            }
            path.as_str()
        };

        if file == caller
            || self.overrides.mutated(file, name, false)
            || self.overrides.mutated(caller, name, false)
        {
            return None;
        }
        self.super_slot(file, export, name)
    }
    pub(super) fn super_slot(&self, file: &str, export: &str, name: &str) -> Option<&str> {
        let mut found = self
            .typed
            .owners
            .get(file)?
            .owners
            .values()
            .filter(|o| o.super_export.as_deref() == Some(export));
        let owner = found.next()?;
        if found.next().is_some() {
            return None;
        }
        owner.methods.get(name).map(String::as_str)
    }
}
