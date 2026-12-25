//! Direct, owned fields imported from a sibling library module. Persist
//! declarations, never an answer, so root and target edits invalidate calls.
use super::{
    cargo::identifier,
    scoped::{kids, plain_member, pos},
    *,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default, Serialize, Deserialize, PartialEq, Eq)]
struct Facts {
    modules: BTreeSet<String>,
    methods: BTreeSet<(u32, u32)>,
    traits: BTreeSet<String>,
}

fn visible(n: Node<'_>, s: &[u8]) -> bool {
    kids(n).any(|k| {
        k.kind() == "visibility_modifier"
            && matches!(k.utf8_text(s), Ok("pub" | "pub(super)" | "pub(crate)"))
    })
}

fn child(path: &str) -> Option<(&str, &str)> {
    let (dir, name) = path.strip_suffix(".rs")?.rsplit_once('/')?;
    (dir.rsplit('/').next() == Some("src")
        && identifier(name)
        && !matches!(name, "lib" | "main" | "mod"))
    .then_some((dir, name))
}

fn modules(root: Node<'_>, s: &[u8]) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut seen = HashSet::new();
    if !scoped::clear_prelude(root, s, false) {
        return found;
    }
    for item in kids(root).filter(|n| n.kind() == "mod_item") {
        let Some(name) = text(item, "name", s) else {
            continue;
        };
        if !seen.insert(name) {
            found.remove(name);
        } else if item.child_by_field_name("body").is_none()
            && !has_attribute(item, s, &["path", "cfg", "cfg_attr"])
        {
            found.insert(name.into());
        }
    }
    found
}

impl Facts {
    fn collect(path: &str, root: Node<'_>, s: &[u8]) -> Self {
        let mut out = Self::default();
        if path == "src/lib.rs" || path.ends_with("/src/lib.rs") {
            out.modules = modules(root, s);
        }
        let export = child(path).is_some() && scoped::plain_consumer(root, s);
        // Even a trait default with no override can win before autoref.
        // Include nested and blanket impls. An alias is not a distinct type.
        // Avoid allocating a Rust stack frame per syntax node or
        // walking a flat sibling list through named_child(i) repeatedly.
        let mut stack = vec![root];
        while let Some(n) = stack.pop() {
            if n.kind() == "trait_item"
                || n.kind() == "impl_item" && n.child_by_field_name("trait").is_some()
            {
                if let Some(members) = n.child_by_field_name("body") {
                    for m in kids(members)
                        .filter(|m| matches!(m.kind(), "function_item" | "function_signature_item"))
                    {
                        if let Some(t) = text(m, "name", s) {
                            out.traits.insert(t.into());
                        }
                    }
                }
            }
            if n.kind() != "token_tree" {
                stack.extend(n.named_children(&mut n.walk()));
            }
        }
        if !export {
            return out;
        }
        for item in kids(root).filter(|n| n.kind() == "impl_item") {
            let Some(ty) = text(item, "type", s).filter(|t| identifier(t)) else {
                continue;
            };
            let Some(decl) = field_struct(root, item, ty, s) else {
                continue;
            };
            if !visible(decl, s) || item.child_by_field_name("type_parameters").is_some() {
                continue;
            }
            let Some(body) = item.child_by_field_name("body") else {
                continue;
            };
            for method in kids(body) {
                if self_parameter(method).is_some_and(|v| v.utf8_text(s) == Ok("&self"))
                    && visible(method, s)
                    && !conditional(method, s)
                    && !kids(method).any(|v| v.kind() == "where_clause")
                {
                    out.methods.insert(pos(method));
                }
            }
        }
        out
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(in crate::indexer) struct Siblings(BTreeMap<String, Facts>);
impl Siblings {
    pub(super) fn remove(&mut self, path: &str) -> bool {
        self.0.remove(path).is_some()
    }
    pub(super) fn update(&mut self, path: &str, root: Node<'_>, s: &[u8]) -> bool {
        let facts = Facts::collect(path, root, s);
        if facts == Facts::default() {
            self.remove(path)
        } else if self.0.get(path) == Some(&facts) {
            false
        } else {
            self.0.insert(path.to_owned(), facts);
            true
        }
    }

    pub(in crate::indexer) fn target<'a>(
        &self,
        edge: &CodeEdge,
        candidates: &[&'a CodeNode],
        paths: &HashSet<String>,
    ) -> Option<&'a CodeNode> {
        let meta = edge.metadata.as_ref()?;
        let module = meta.get("rust_field_module")?;
        let ty = meta.get("rust_field_type")?;
        let (dir, caller) = child(&edge.file_path)?;
        let main = format!("{dir}/lib.rs");
        let root = self.0.get(&main)?;
        let name = edge.target_name.as_ref()?;
        let file = format!("{dir}/{module}.rs");
        if !paths.contains(&main)
            || !paths.contains(&file)
            || paths.contains(&format!("{dir}/main.rs"))
            || !root.modules.contains(caller)
            || !root.modules.contains(module)
            || paths.contains(&format!("{dir}/{module}/mod.rs"))
            || paths.contains(&format!("{dir}/{caller}/mod.rs"))
            || self.0.values().any(|f| f.traits.contains(name))
        {
            return None;
        }
        let mut same = candidates.iter().copied().filter(|n| {
            n.file_path == file
                && n.rust_impl
                    .as_ref()
                    .is_some_and(|o| o.trait_name.is_none() && &o.receiver == ty)
        });
        let target = same.next()?;
        (same.next().is_none()
            && self
                .0
                .get(&file)?
                .methods
                .contains(&(target.start_line, target.start_column)))
        .then_some(target)
    }
}

pub(super) fn imported<'s>(
    value: Node<'_>,
    caller: &CodeNode,
    s: &'s [u8],
) -> Option<(&'s str, &'s str)> {
    if value.kind() != "field_expression" {
        return None;
    }
    let (_, from) = child(&caller.file_path)?;
    let fun = std::iter::successors(value.parent(), |n| n.parent())
        .find(|n| n.kind() == "function_item")?;
    if pos(fun) != (caller.start_line, caller.start_column)
        || conditional(fun, s)
        || self_parameter(fun)?.utf8_text(s).ok()? != "&self"
    {
        return None;
    }
    let owner = caller.rust_impl.as_ref()?;
    if !identifier(&owner.receiver) {
        return None;
    }
    let ty = self_field(value, fun, caller, s)?;
    if !identifier(ty) {
        return None;
    }
    let root = fun.parent()?.parent()?.parent()?;
    if !scoped::clear_prelude(root, s, true) {
        return None;
    }
    for scope in std::iter::successors(value.parent(), |v| v.parent()).take_while(|v| *v != fun) {
        if scope.kind() == "block"
            && kids(scope).any(|k| {
                matches!(
                    k.kind(),
                    "use_declaration"
                        | "trait_item"
                        | "impl_item"
                        | "macro_invocation"
                        | "macro_definition"
                ) || k.kind() == "expression_statement"
                    && kids(k).any(|m| m.kind() == "macro_invocation")
            })
        {
            return None;
        }
    }
    let mut found = None;
    for item in kids(root) {
        if text(item, "name", s) == Some(ty) || text(item, "alias", s) == Some(ty) {
            return None;
        }
        if item.kind() != "use_declaration" {
            continue;
        }
        let arg = item.child_by_field_name("argument")?;
        if !contains_ident(arg, ty, s) {
            continue;
        }
        if found.is_some() || conditional(item, s) || !plain_member(arg, ty, s) {
            return None;
        }
        let module = text(arg, "path", s)?.strip_prefix("crate::")?;
        if !identifier(module) || module == from {
            return None;
        }
        found = Some((module, ty));
    }
    found
}
