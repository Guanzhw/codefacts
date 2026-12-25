//! A bare call needs an in-scope value declaration. Spelling alone cannot
//! distinguish files, import kinds, reassignments or shadowing parameters.
use super::{has, named, text, Node, Targets};

/// Only declarations whose body can be paired with an indexed token.
/// Do not guess at aliases, factory results or a mutable variable.
pub(super) fn local_name(decl: Node<'_>) -> Option<Node<'_>> {
    if matches!(
        decl.kind(),
        "function_declaration" | "generator_function_declaration"
    ) {
        return decl.child_by_field_name("name");
    }
    if decl.kind() != "lexical_declaration" || !has(decl, &["const"]) {
        return None;
    }
    let mut vars = named(decl).filter(|n| n.kind() == "variable_declarator");
    let var = vars.next()?;
    if vars.next().is_some()
        || !matches!(
            var.child_by_field_name("value")?.kind(),
            "arrow_function" | "function_expression"
        )
    {
        return None;
    }
    var.child_by_field_name("name")
        .filter(|n| n.kind() == "identifier")
}

/// Callers of `require('./x')` and `require('./x').f` select different
/// values. Require the exporter to use a single top-level assignment.
pub(super) fn common_default<'s>(root: Node<'_>, s: &'s str) -> Option<&'s str> {
    let item = named(root)
        .filter(|n| n.kind() == "expression_statement")
        .filter_map(|n| n.named_child(0))
        .find(|n| {
            n.kind() == "assignment_expression"
                && n.child_by_field_name("left")
                    .is_some_and(|n| text(n, s) == "module.exports")
        })?;
    let id = item.child_by_field_name("right")?;
    (id.kind() == "identifier").then(|| text(id, s))
}

impl Targets {
    pub(in crate::indexer) fn default_target(
        &self,
        stem: &str,
        name: &str,
        kind: &str,
    ) -> Option<&str> {
        if stem.is_empty() {
            return None;
        }
        let (local, id, require) = self.function_module(stem)?.default_function.as_ref()?;
        (local == name && *require == (kind == "require")).then_some(id)
    }

    pub(in crate::indexer) fn required_member(&self, path: &str, name: &str) -> Option<&str> {
        if self.cjs_uncertain || self.cjs_veto.contains(path) {
            return None;
        }
        self.required_export(path, name)
    }

    pub(in crate::indexer) fn required_export(&self, path: &str, name: &str) -> Option<&str> {
        self.declarations
            .get(path)?
            .required
            .get(name)
            .map(String::as_str)
    }

    pub(in crate::indexer) fn forwarded_function(&self, stem: &str, name: &str) -> Option<&str> {
        if stem.is_empty() {
            return None;
        }
        let leaf = self.named_leaf(stem, name)?;
        let source = self.declarations.get(leaf)?;
        match source.forwarded.get(name) {
            Some(module) => self.function(module, name),
            None => source.functions.get(name).map(String::as_str),
        }
    }
}
