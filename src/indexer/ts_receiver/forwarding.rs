//! Import review hints. A named alias of a static method can survive a
//! barrel. A CommonJS property can be replaced conditionally. Neither
//! syntax proves a runtime target. A forwarded function can be resolved
//! separately when both the export and its local declaration are known.
use super::{has, named, relative_module, text, CodeNode, Declarations, Node, NodeKind, Targets};

impl Declarations {
    pub(in crate::indexer) fn has_required(&self) -> bool {
        !self.required.is_empty()
    }
    pub(in crate::indexer) fn forwarding_changed(&self, other: &Self) -> bool {
        self.forwarded != other.forwarded
            || self.exported_methods != other.exported_methods
            || self.default_function != other.default_function
            || self.required != other.required
    }

    // Only explicit re-exports retaining the original name. An export
    // list alone is not evidence that a particular method is callable.
    pub(super) fn forward(&mut self, stmt: Node<'_>, path: &str, s: &str) {
        let Some(lit) = stmt.child_by_field_name("source") else {
            return;
        };
        let Some(spec) = named(lit)
            .next()
            .filter(|v| v.kind() == "string_fragment" && lit.named_child_count() == 1)
        else {
            return;
        };
        let Some(module) = relative_module(path, text(spec, s)) else {
            return;
        };
        if has(stmt, &["type"]) {
            return;
        }
        for item in named(stmt)
            .filter(|n| n.kind() == "export_clause")
            .flat_map(named)
        {
            if item.child_by_field_name("alias").is_none() && !has(item, &["type"]) {
                if let Some(name) = item.child_by_field_name("name") {
                    self.forwarded.insert(text(name, s).into(), module.clone());
                }
            }
        }
    }

    pub(super) fn exported_alias(&mut self, decl: Node<'_>, s: &str, nodes: &[CodeNode]) {
        if decl.kind() != "lexical_declaration" || !has(decl, &["const"]) {
            return;
        }
        for var in named(decl).filter(|n| n.kind() == "variable_declarator") {
            let Some(ident) = var
                .child_by_field_name("name")
                .filter(|v| v.kind() == "identifier")
            else {
                continue;
            };
            let name = text(ident, s);
            let Some(value) = var
                .child_by_field_name("value")
                .filter(|v| v.kind() == "member_expression")
            else {
                continue;
            };
            let Some(class) = value
                .child_by_field_name("object")
                .filter(|n| n.kind() == "identifier")
            else {
                continue;
            };
            if value
                .child_by_field_name("property")
                .is_none_or(|k| text(k, s) != name)
            {
                continue;
            }
            let Some(root) = decl.parent().and_then(|v| v.parent()) else {
                continue;
            };
            for owner in named(root)
                .filter_map(|e| e.child_by_field_name("declaration"))
                .filter(|n| {
                    n.kind() == "class_declaration"
                        && n.child_by_field_name("name")
                            .is_some_and(|id| text(id, s) == text(class, s))
                })
            {
                let Some(body) = owner.child_by_field_name("body") else {
                    continue;
                };
                for method in named(body).filter(|n| {
                    n.kind() == "method_definition"
                        && has(*n, &["static"])
                        && n.child_by_field_name("name")
                            .is_some_and(|k| text(k, s) == name)
                }) {
                    self.remember_method(name, method, nodes);
                }
            }
        }
    }

    pub(super) fn exported_slot(&mut self, assignment: Node<'_>, s: &str, nodes: &[CodeNode]) {
        let Some(left) = assignment
            .child_by_field_name("left")
            .filter(|n| n.kind() == "member_expression")
        else {
            return;
        };
        if !assignment
            .child_by_field_name("right")
            .is_some_and(|v| matches!(v.kind(), "function_expression" | "arrow_function"))
        {
            return;
        }
        if left
            .child_by_field_name("object")
            .is_some_and(|o| text(o, s) == "module.exports")
        {
            if let Some(key) = left.child_by_field_name("property") {
                self.remember_method(text(key, s), assignment, nodes);
            }
        }
    }

    fn remember_method(&mut self, name: &str, at: Node<'_>, nodes: &[CodeNode]) {
        let pos = at.start_position();
        if let Some(n) = nodes.iter().find(|n| {
            n.name == name
                && n.kind == NodeKind::Method
                && n.start_line == pos.row as u32 + 1
                && n.start_column == pos.column as u32
        }) {
            self.exported_methods.insert(name.into(), n.id.clone());
        }
    }
}

impl Targets {
    pub(in crate::indexer) fn forwarded_method(&self, stem: &str, name: &str) -> Option<&str> {
        if stem.is_empty() {
            return None;
        }
        let d = self
            .function_module(stem)
            .or_else(|| self.function_module(&format!("{stem}/index")))?;
        let source = match d.forwarded.get(name) {
            Some(module) => self.function_module(module)?,
            None => d,
        };
        source.exported_methods.get(name).map(String::as_str)
    }
    pub(in crate::indexer) fn exports_slot(&self, path: &str, name: &str, id: &str) -> bool {
        self.declarations
            .get(path)
            .and_then(|d| d.exported_methods.get(name))
            .is_some_and(|s| s == id)
    }
}
