//! Attach a conditional return annotation to a directly called import.
//! A declared result type is not an implementation or dispatch proof.
use super::{
    has, line, named, receiver_method, text, CodeNode, Facts, Hint, Names, Node, NodeKind, Origin,
    Targets, TypeRef,
};
pub(super) fn direct(n: Node<'_>) -> Option<Node<'_>> {
    if n.kind() != "call_expression"
        || n.has_error()
        || has(n, &["?.", "optional_chain", "type_arguments"])
    {
        return None;
    }
    receiver_method(n)
}
pub(super) fn exports(root: Node<'_>, s: &str, names: &Names<'_>, facts: &mut Facts) {
    for stmt in
        named(root).filter(|n| n.kind() == "export_statement" && !has(*n, &["default", "declare"]))
    {
        let Some(func) = stmt.child_by_field_name("declaration") else {
            continue;
        };
        if func.kind() != "function_declaration"
            || has(func, &["async", "*", "type_parameters"])
            || func.has_error()
        {
            continue;
        }
        let (Some(id), Some(ann)) = (
            func.child_by_field_name("name"),
            func.child_by_field_name("return_type"),
        ) else {
            continue;
        };
        let mut list = named(ann);
        let Some(ty) = list.next().filter(|v| v.kind() == "type_identifier") else {
            continue;
        };
        if list.next().is_some() {
            continue;
        }
        let key = text(id, s);
        if named(root)
            .filter(|n| {
                n.child_by_field_name("declaration")
                    .unwrap_or(*n)
                    .child_by_field_name("name")
                    .is_some_and(|name| text(name, s) == key)
            })
            .nth(1)
            .is_some()
        {
            continue;
        }
        if let Some(Some(target)) = names.get(text(ty, s)) {
            facts.returns.insert(key.into(), (target.clone(), line(ty)));
        }
    }
}
impl Targets {
    pub(in crate::indexer) fn return_hint(
        &self,
        path: &str,
        raw: &str,
        target: &CodeNode,
    ) -> Option<String> {
        if target.kind != NodeKind::Method {
            return None;
        }
        let fun: TypeRef = serde_json::from_str(raw).ok()?;
        let import = fun.import?;
        let (file, decl) = self.declared_file(path, &fun)?;
        let (ty, at) = decl.returns.get(&fun.name)?;
        let (owner, cls) = self.declared_type(file, ty)?;
        if owner != target.file_path || cls.methods.get(&target.name)? != &target.id {
            return None;
        }
        serde_json::to_string(&Hint {
            origin: Origin::Return,
            assigned: None,
            line: import,
            binding: format!(
                "{} imported at L{import}, declared return {} at {file}:{at}, type at {owner}:{}",
                fun.name, ty.name, cls.line
            ),
            field: Some((file.into(), *at)),
        })
        .ok()
    }
}
