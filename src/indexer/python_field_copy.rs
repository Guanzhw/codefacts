use super::{
    children_except_scopes, field, kids, line, local_scope, outside, replaced, self_attr, text,
    token_position, unshadowed, HashMap, Node, Owner,
};
use crate::indexer::python_receiver::projection::FieldCopy;

/// Record the syntax of a field copy separately from static calls. The
/// initializer might be a test fixture or another externally invoked method.
pub(in crate::indexer::python_receiver) fn projected_calls(
    root: Node<'_>,
    s: &str,
) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if !s.contains("().") || !s.contains("self.") || !s.contains("import ") || s.len() > 64 * 1024 {
        return out;
    }
    for item in kids(root).filter(|n| n.kind() == "class_definition" && text(*n, s).contains("()."))
    {
        let Some(owner) = Owner::inspect(item, s) else {
            continue;
        };
        if owner.disabled.contains("__slots__") {
            continue;
        }
        let copies: HashMap<_, _> = owner
            .writes
            .iter()
            .filter_map(|(&key, &write)| {
                let copy = projection(item, &owner, key, write, s)?;
                let raw = serde_json::to_string(&copy).ok()?;
                Some((key, (copy.setup, raw)))
            })
            .collect();
        if copies.is_empty() {
            continue;
        }
        for &name in owner.members.keys() {
            let Some(func) = owner.method(name) else {
                continue;
            };
            if local_scope(func, s).is_none() || replaced(func, s) {
                continue;
            }
            let Some(body) = func.child_by_field_name("body") else {
                continue;
            };
            children_except_scopes(body, |call| {
                if call.kind() != "call" {
                    return;
                }
                let Some(access) = call
                    .child_by_field_name("function")
                    .filter(|n| n.kind() == "attribute")
                else {
                    return;
                };
                let Some((setup, raw)) = access
                    .child_by_field_name("object")
                    .and_then(|v| self_attr(v, s))
                    .and_then(|k| copies.get(k))
                else {
                    return;
                };
                if name == setup {
                    return;
                }
                if let Some(pos) = access
                    .child_by_field_name("attribute")
                    .and_then(|n| token_position(n, s.as_bytes()))
                {
                    out.insert(pos, raw.clone());
                }
            });
        }
    }
    out
}

fn projection<'t, 's>(
    item: Node<'t>,
    owner: &Owner<'t, 's>,
    key: &'s str,
    write: Node<'t>,
    s: &'s str,
) -> Option<FieldCopy> {
    if owner.disabled.contains(key)
        || owner.members.contains_key(key)
        || write.child_by_field_name("type").is_some()
    {
        return None;
    }
    let rhs = write
        .child_by_field_name("right")
        .filter(|n| n.kind() == "attribute")?;
    let attr = field(rhs, "attribute", s)?;
    let ctor = rhs
        .child_by_field_name("object")
        .filter(|n| n.kind() == "call")?;
    if ctor.child_by_field_name("arguments")?.named_child_count() != 0 {
        return None;
    }
    let cls = ctor
        .child_by_field_name("function")
        .filter(|n| n.kind() == "attribute")?;
    let local = cls
        .child_by_field_name("object")
        .filter(|n| n.kind() == "identifier")?;
    let alias = text(local, s);
    let class = field(cls, "attribute", s)?;
    if text(rhs, s) != format!("{alias}.{class}().{attr}")
        || attr.starts_with("__")
        || [key, class, attr, alias].iter().any(|x| x.len() > 96)
    {
        return None;
    }
    let func = owner.assignment_method(write, alias, s)?;
    if func.child(0)?.kind() != "def" || replaced(func, s) {
        return None;
    }
    let scope = local_scope(func, s)?;
    if scope
        .mutations
        .iter()
        .any(|(obj, _)| obj.strip_prefix(alias).is_some_and(|v| v.starts_with('.')))
        || scope.aliases.iter().any(|(_, rhs)| *rhs == alias)
    {
        return None;
    }
    let setup = field(func, "name", s)?;
    let module = module_import(item, alias, s)?;
    Some(FieldCopy {
        module: module.into(),
        class: class.into(),
        attr: attr.into(),
        setup: setup.into(),
        field: key.into(),
        rhs: text(rhs, s).into(),
        owner: owner.name.into(),
        line: line(write),
    })
}

fn module_import<'s>(item: Node<'_>, alias: &str, s: &'s str) -> Option<&'s str> {
    for stmt in kids(item.parent()?)
        .filter(|n| n.kind() == "import_statement" && n.end_byte() <= item.start_byte())
    {
        // Reject same-statement collisions and submodule attribute imports.
        let mut cur = stmt.walk();
        let mut parts = stmt.children_by_field_name("name", &mut cur);
        let part = parts.next()?;
        if parts.next().is_some() {
            continue;
        }
        let name = field(part, "name", s).unwrap_or_else(|| text(part, s));
        let local = field(part, "alias", s).unwrap_or(name);
        if local != alias || name.contains('.') {
            continue;
        }
        let scope = outside(stmt, s)?;
        if unshadowed(&scope, alias)
            && !scope.aliases.iter().any(|(_, x)| *x == alias)
            && !scope.mutations.iter().any(|(v, _)| {
                v.strip_prefix(alias)
                    .is_some_and(|tail| tail.starts_with('.'))
            })
        {
            return Some(name);
        }
    }
    None
}
