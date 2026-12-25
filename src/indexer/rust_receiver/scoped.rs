//! Scope-qualified Rust calls. Bind an inherent function only with a
//! matching declaration, receiver and module. Keep cfg and generic
//! assumptions separate from confirmed dependencies.
use super::{cargo::identifier, *};
pub(super) fn kids(n: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..n.named_child_count())
        .filter_map(move |i| n.named_child(i))
        .filter(|n| !n.is_extra())
}
fn public(n: Node<'_>, s: &[u8]) -> bool {
    kids(n).any(|v| v.kind() == "visibility_modifier" && v.utf8_text(s) == Ok("pub"))
}
pub(super) fn pos(n: Node<'_>) -> (u32, u32) {
    let p = n.start_position();
    (p.row as u32 + 1, p.column as u32)
}
/// Impl coordinates for unqualified, file-local nominal types. Different
/// spellings alone cannot rule out a type alias. Two distinct declarations
/// can, even when their names (and their method names) are identical.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Nominals {
    local: std::collections::BTreeMap<String, Vec<(u32, u32)>>,
    pub(in crate::indexer) siblings: field::Siblings,
}
impl Nominals {
    pub(in crate::indexer) fn remove(&mut self, path: &str) -> bool {
        self.local.remove(path).is_some() | self.siblings.remove(path)
    }

    pub(in crate::indexer) fn update(&mut self, path: &str, root: Node<'_>, s: &[u8]) -> bool {
        self.siblings.update(path, root, s) | self.update_local(path, root, s)
    }
    fn update_local(&mut self, path: &str, root: Node<'_>, s: &[u8]) -> bool {
        if !plain_consumer(root, s) {
            return self.local.remove(path).is_some();
        }
        let mut types = HashMap::new();
        for n in kids(root) {
            if let Some(name) = text(n, "name", s) {
                let decl = matches!(n.kind(), "struct_item" | "enum_item") && !conditional(n, s);
                types.entry(name).and_modify(|v| *v = false).or_insert(decl);
            }
        }
        let mut positions = Vec::new();
        for n in kids(root).filter(|n| n.kind() == "impl_item") {
            if n.child_by_field_name("trait").is_some() || conditional(n, s) {
                continue;
            }
            let Some(ty) = n.child_by_field_name("type") else {
                continue;
            };
            let name = match ty.kind() {
                "type_identifier" => ty.utf8_text(s).ok(),
                "generic_type" => text(ty, "type", s),
                _ => None,
            };
            if name.is_some_and(|name| {
                types.get(name) == Some(&true)
                    && !n
                        .child_by_field_name("type_parameters")
                        .is_some_and(|p| contains_ident(p, name, s))
            }) {
                positions.push(pos(n));
            }
        }
        if positions.is_empty() {
            self.local.remove(path).is_some()
        } else if self.local.get(path) == Some(&positions) {
            false
        } else {
            self.local.insert(path.to_owned(), positions);
            true
        }
    }

    pub(in crate::indexer) fn competes(
        &self,
        nodes: &[&CodeNode],
        file: &str,
        id: &str,
        name: &str,
    ) -> bool {
        nodes.iter().any(|n| {
            if n.id == id {
                return false;
            }
            n.rust_impl.as_ref().is_some_and(|o| {
                o.trait_name.is_none()
                    && ((n.file_path == file && type_name(&o.receiver) == name)
                        || !self.local.get(&n.file_path).is_some_and(|v| {
                            v.binary_search(&(o.start_line, o.start_column)).is_ok()
                        }))
            })
        })
    }
}
fn lifetime(item: Node<'_>, s: &[u8]) -> Option<bool> {
    let Some(list) = item.child_by_field_name("type_parameters") else {
        return Some(false);
    };
    let p = list.named_child(0)?;
    (list.named_child_count() == 1
        && p.kind() == "lifetime_parameter"
        && p.utf8_text(s)
            .ok()?
            .strip_prefix('\'')
            .is_some_and(identifier))
    .then_some(true)
}
fn plain_impl(item: Node<'_>, owner: &str, s: &[u8]) -> Option<bool> {
    let ty = text(item, "type", s)?;
    if item.child_by_field_name("trait").is_some() || kids(item).any(|n| n.kind() == "where_clause")
    {
        return None;
    }
    let lt = lifetime(item, s)?;
    if lt {
        if ty != format!("{owner}{}", text(item, "type_parameters", s)?) {
            return None;
        }
    } else if ty != owner {
        return None;
    }
    Some(lt)
}
fn root_type(root: Node<'_>, owner: &str, s: &[u8]) -> Option<NodeInfo> {
    let mut seen = None;
    for n in kids(root) {
        if text(n, "name", s) != Some(owner) {
            continue;
        }
        if !matches!(n.kind(), "struct_item" | "enum_item") || seen.is_some() {
            return None;
        }
        seen = Some(NodeInfo {
            cfg: conditional(n, s),
            lifetime: lifetime(n, s),
            public: public(n, s),
        });
    }
    seen
}
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Copy)]
struct NodeInfo {
    cfg: bool,
    lifetime: Option<bool>,
    public: bool,
}
#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Item {
    ty: String,
    method: String,
    line: u32,
    col: u32,
    cfg: bool,
    generic: bool,
}
#[derive(Serialize, Deserialize, PartialEq, Eq, Default)]
pub(super) struct Index {
    declarations: HashMap<String, NodeInfo>,
    guarded: HashSet<String>,
    hidden: bool,
    #[serde(default)]
    assertion_prelude: bool,
    functions: HashMap<String, Vec<Item>>,
}
impl Library {
    pub(in crate::indexer) fn replace_root(&mut self, tree: &tree_sitter::Tree, s: &str) {
        let old = std::mem::take(&mut self.index.functions);
        let free = std::mem::take(&mut self.free);
        let modules = std::mem::take(&mut self.test_modules);
        *self = Self::extract(tree, s);
        self.test_modules = modules;
        self.index.functions = old;
        self.free = free;
        let root = tree.root_node();
        let bytes = s.as_bytes();
        self.index.hidden = root.has_error();
        self.index.assertion_prelude = assertion_prelude(root, bytes);
        for n in kids(root) {
            match n.kind() {
                "struct_item" | "enum_item" => {
                    if let Some(name) = text(n, "name", bytes) {
                        if let Some(info) = root_type(root, name, bytes) {
                            self.index.declarations.insert(name.into(), info);
                        }
                    }
                }
                "mod_item" if conditional(n, bytes) => {
                    if let Some(name) = text(n, "name", bytes) {
                        self.index.guarded.insert(format!("src/{name}.rs"));
                    }
                }
                "macro_invocation" | "macro_definition" => self.index.hidden = true,
                _ => (),
            }
        }
    }
    pub(in crate::indexer) fn remove_exports(&mut self, path: &str) -> bool {
        self.free.remove(path) | self.index.functions.remove(path).is_some()
    }
    pub(in crate::indexer) fn update_exports(
        &mut self,
        path: &str,
        tree: &tree_sitter::Tree,
        s: &str,
    ) -> bool {
        let root = tree.root_node();
        let b = s.as_bytes();
        if !path.starts_with("src/") || path[4..].contains('/') || root.has_error() {
            return self.remove_exports(path);
        }
        let mut entries = vec![];
        let mut macro_before = false;
        for item in kids(root) {
            if matches!(item.kind(), "macro_invocation" | "macro_definition") {
                macro_before = true
            }
            if item.kind() != "impl_item" || item.child_by_field_name("trait").is_some() {
                continue;
            }
            let Some(ty) = text(item, "type", b) else {
                continue;
            };
            let name = ty.split('<').next().unwrap_or(ty);
            if !identifier(name) {
                continue;
            }
            if path != "src/lib.rs" && !root_import(root, name, "crate", b) {
                continue;
            }
            let Some(body) = item.child_by_field_name("body") else {
                continue;
            };
            for method in kids(body).filter(|n| {
                n.kind() == "function_item" && public(*n, b) && self_parameter(*n).is_none()
            }) {
                let Some(key) = text(method, "name", b) else {
                    continue;
                };
                let (line, col) = pos(method);
                entries.push(Item {
                    ty: name.into(),
                    method: key.into(),
                    line,
                    col,
                    cfg: macro_before || conditional(method, b) || conditional(item, b),
                    generic: plain_impl(item, name, b).is_none()
                        || kids(method)
                            .any(|m| matches!(m.kind(), "where_clause" | "type_parameters")),
                });
            }
        }
        let changed = self.free.index(path, root, b);
        if entries.is_empty() {
            return changed | self.index.functions.remove(path).is_some();
        }
        if self.index.functions.get(path) == Some(&entries) {
            return changed;
        }
        self.index.functions.insert(path.into(), entries);
        true
    }
    pub(in crate::indexer) fn parent_type(&self, path: &str, ty: &str, lifetime: bool) -> bool {
        !self.index.hidden
            && self.child_guard(path) == Some(false)
            && self
                .index
                .declarations
                .get(ty)
                .is_some_and(|n| !n.cfg && n.lifetime == Some(lifetime))
    }
    // Direct module items need only their declared path and cfg guard.
    // Macro definitions alone do not expand into module declarations.
    pub(super) fn plain_child(&self, path: &str) -> bool {
        self.modules.contains(path) && !self.index.guarded.contains(path)
    }
    pub(in crate::indexer) fn child_guard(&self, path: &str) -> Option<bool> {
        self.modules
            .contains(path)
            .then(|| self.index.guarded.contains(path) || self.index.hidden)
    }
    pub(in crate::indexer) fn macro_guard(&self, _name: &str) -> Option<bool> {
        Some(self.index.hidden)
    }
    pub(in crate::indexer) fn associated(&self, ty: &str, n: &CodeNode) -> Option<(bool, bool)> {
        let receiver = self.index.declarations.get(ty)?;
        if !receiver.public || n.rust_impl.as_ref()?.trait_name.is_some() {
            return None;
        }
        let child = if n.file_path == "src/lib.rs" {
            false
        } else {
            self.child_guard(&n.file_path)?
        };
        let found = self.index.functions.get(&n.file_path)?.iter().find(|a| {
            a.ty == ty && a.method == n.name && a.line == n.start_line && a.col == n.start_column
        })?;
        Some((
            found.cfg || receiver.cfg || child,
            found.generic || receiver.lifetime.is_none(),
        ))
    }
}
fn root_import(scope: Node<'_>, owner: &str, prefix: &str, s: &[u8]) -> bool {
    let mut found = false;
    for n in kids(scope) {
        if text(n, "name", s) == Some(owner) {
            return false;
        }
        if n.kind() != "use_declaration" {
            continue;
        }
        let Some(arg) = n.child_by_field_name("argument") else {
            return false;
        };
        let Some(value) = arg.utf8_text(s).ok() else {
            return false;
        };
        if !contains_ident(arg, owner, s) && !value.contains('*') {
            continue;
        }
        if found || conditional(n, s) || value != format!("{prefix}::{owner}") {
            return false;
        }
        found = true
    }
    found
}
pub(super) fn plain_consumer(scope: Node<'_>, s: &[u8]) -> bool {
    !scope.has_error()
        && kids(scope).all(|n| match n.kind() {
            "inner_attribute_item" => n.utf8_text(s).is_ok_and(|a| {
                !has_ident(a, "cfg")
                    && !has_ident(a, "cfg_attr")
                    && !has_ident(a, "no_implicit_prelude")
            }),
            // Module-level invocations can introduce imports or a new type.
            "macro_invocation" | "expression_statement" => false,
            _ => true,
        })
}

pub(super) fn plain_member(arg: Node<'_>, name: &str, s: &[u8]) -> bool {
    if arg.kind() == "scoped_identifier" {
        return text(arg, "name", s) == Some(name);
    }
    if arg.kind() != "scoped_use_list" {
        return false;
    }
    let Some(list) = arg.child_by_field_name("list") else {
        return false;
    };
    let mut names = HashSet::new();
    for member in kids(list) {
        let Ok(id) = member.utf8_text(s) else {
            return false;
        };
        if member.kind() != "identifier"
            || !identifier(id)
            || !names.insert(id)
            || Some(id) == text(arg, "path", s)
        {
            return false;
        }
    }
    names.contains(name)
}
fn import<'s>(scope: Node<'_>, owner: &str, s: &'s [u8]) -> Option<&'s str> {
    if !plain_consumer(scope, s) {
        return None;
    }
    let mut binding = None;
    for n in kids(scope) {
        if text(n, "name", s) == Some(owner) || text(n, "alias", s) == Some(owner) {
            return None;
        }
        if n.kind() != "use_declaration" {
            continue;
        }
        let arg = n.child_by_field_name("argument")?;
        if arg.utf8_text(s).ok()?.contains('*') {
            return None;
        }
        if !contains_ident(arg, owner, s) {
            continue;
        }
        if binding.is_some() || conditional(n, s) || !plain_member(arg, owner, s) {
            return None;
        }
        let base = text(arg, "path", s)?;
        if !identifier(base) {
            return None;
        }
        binding = Some((base, n));
    }
    let (base, decl) = binding?;
    // A prefix can resolve to a different crate or local module. A sibling
    // import of a different member from the same package is harmless.
    for n in kids(scope).filter(|n| *n != decl) {
        if text(n, "alias", s) == Some(base) {
            return None;
        }
        if text(n, "name", s) == Some(base)
            && !(n.kind() == "extern_crate_declaration"
                && n.child_by_field_name("alias").is_none()
                && !conditional(n, s))
        {
            return None;
        }
        if n.kind() == "use_declaration" {
            let arg = n.child_by_field_name("argument")?;
            if contains_ident(arg, base, s)
                && (text(arg, "path", s) != Some(base)
                    || arg.kind() != "scoped_identifier"
                    || text(arg, "name", s) == Some(base))
            {
                return None;
            }
        }
    }
    Some(base)
}
// An item-producing statement macro can shadow an earlier type use.
// Only the built-in assertions are known not to introduce block items.
// Require clear import and macro scopes in both the file and its parent.
fn assertion_prelude(root: Node<'_>, s: &[u8]) -> bool {
    clear_prelude(root, s, false)
}
pub(super) fn clear_prelude(root: Node<'_>, s: &[u8], allow_thread_local: bool) -> bool {
    !root.has_error()
        && kids(root).all(|item| match item.kind() {
            "macro_invocation" if allow_thread_local => {
                text(item, "macro", s) == Some("thread_local")
            }
            "macro_invocation" | "macro_definition" | "expression_statement" => false,
            "use_declaration" => item.utf8_text(s).is_ok_and(|t| {
                !t.contains('*')
                    && !has_ident(t, "assert")
                    && !has_ident(t, "debug_assert")
                    && !has_ident(t, "thread_local")
            }),
            "inner_attribute_item" | "attribute_item" => {
                let Ok(t) = item.utf8_text(s) else {
                    return false;
                };
                if item.kind() == "inner_attribute_item" && has_ident(t, "cfg") {
                    return false;
                }
                ![
                    "macro_use",
                    "macro_reexport",
                    "no_implicit_prelude",
                    "no_core",
                    "prelude_import",
                    "proc_macro",
                    "proc_macro_attribute",
                ]
                .iter()
                .any(|name| has_ident(t, name))
            }
            _ => true,
        })
}
impl Library {
    pub(in crate::indexer) fn assertion_visible(&self, path: &str) -> bool {
        self.index.assertion_prelude && self.unique_child(path)
    }
}
fn lexical_scope<'t>(call: Node<'t>, name: &str, s: &[u8]) -> Option<Node<'t>> {
    let (scope, assertion) = scope_and_assertion(call, name, s)?;
    (!assertion).then_some(scope)
}
// Recognize only inert, plain lint lists. In particular, neither a path
// ending in "allow" nor an attribute containing a macro qualifies. All
// neighboring items still pass through the normal shadow checks.
fn plain_lints(item: Node<'_>, s: &[u8]) -> bool {
    if item.kind() != "attribute_item" || item.has_error() {
        return false;
    }
    let Ok(text) = item.utf8_text(s) else {
        return false;
    };
    let Some((level, args)) = text
        .strip_prefix("#[")
        .and_then(|v| v.strip_suffix(")]"))
        .and_then(|v| v.split_once('('))
    else {
        return false;
    };
    matches!(level, "allow" | "warn" | "deny" | "forbid")
        && args
            .split(',')
            .all(|a| a.trim().split("::").all(identifier))
}

fn scope_and_assertion<'t>(call: Node<'t>, name: &str, s: &[u8]) -> Option<(Node<'t>, bool)> {
    let mut assertion = false;
    for n in std::iter::successors(Some(call), |n| n.parent()) {
        if n.kind() == "source_file"
            || n.kind() == "declaration_list" && n.parent()?.kind() == "mod_item"
        {
            return Some((n, assertion));
        }
        if n.kind() == "block" {
            for item in kids(n) {
                if plain_lints(item, s) {
                    continue;
                }
                if matches!(
                    item.kind(),
                    "use_declaration"
                        | "extern_crate_declaration"
                        | "macro_definition"
                        | "attribute_item"
                        | "inner_attribute_item"
                ) || (item.kind() != "struct_expression" && text(item, "name", s) == Some(name))
                {
                    return None;
                }
                let invocation = match item.kind() {
                    "macro_invocation" => Some(item),
                    "expression_statement" => kids(item).find(|m| m.kind() == "macro_invocation"),
                    _ => None,
                };
                if let Some(m) = invocation {
                    if !matches!(text(m, "macro", s), Some("assert" | "debug_assert")) {
                        return None;
                    }
                    assertion = true;
                }
            }
        }
        if let Some(t) = n.child_by_field_name("type_parameters") {
            if contains_ident(t, name, s) {
                return None;
            }
        }
    }
    None
}
// Self in an inherent impl denotes this very instantiation, including
// const arguments and bounds. A separate impl with similar type text is
// insufficient. A macro definition by itself does not introduce items.
fn same_impl<'a>(
    call: Node<'_>,
    from: &CodeNode,
    path: &str,
    spelling: &str,
    items: &[&'a CodeNode],
    s: &[u8],
) -> Option<(&'a str, bool)> {
    let owner = from.rust_impl.as_ref()?;
    if owner.trait_name.is_some() {
        return None;
    }
    let name = owner.receiver.split('<').next()?.trim();
    if !identifier(name) || (path != "Self" && path != name) {
        return None;
    }
    let body = std::iter::successors(call.parent(), |n| n.parent())
        .find(|n| n.kind() == "function_item")?;
    let members = body.parent()?;
    let implementation = members.parent()?;
    if implementation.kind() != "impl_item"
        || pos(implementation) != (owner.start_line, owner.start_column)
        || pos(body) != (from.start_line, from.start_column)
        || conditional(implementation, s)
        || conditional(body, s)
        || text(implementation, "type", s) != Some(owner.receiver.as_str())
        || implementation.child_by_field_name("trait").is_some()
    {
        return None;
    }
    let root = implementation.parent()?;
    let (scope, assertion) = if path == "Self" {
        (root, false)
    } else {
        scope_and_assertion(call, name, s)?
    };
    if root.kind() != "source_file"
        || assertion && (path != owner.receiver || !assertion_prelude(root, s))
        || path != "Self"
            && (scope != root
                // A concrete receiver has no alternative specialization.
                // Impl macros cannot add a second member of the same name
                // without a compile error. Require the stricter screen for
                // omitted generic arguments only.
                || (path != owner.receiver &&
                     (!plain_consumer(root, s) || !plain_consumer(members, s))))
        || root_type(root, name, s)?.cfg
        || kids(root).any(|n| {
            n.start_byte() < call.start_byte()
                && (n.kind() == "macro_invocation"
                    || (n.kind() == "expression_statement"
                        && kids(n).any(|k| k.kind() == "macro_invocation")))
        })
    {
        return None;
    }
    let mut defs = kids(members).filter(|n| text(*n, "name", s) == Some(spelling));
    let target = defs.next()?;
    if defs.next().is_some()
        || target.kind() != "function_item"
        || conditional(target, s)
        || target
            .child_by_field_name("parameters")
            .is_some_and(|params| {
                kids(params).any(|arg| {
                    matches!(arg.kind(), "attribute_item" | "self_parameter")
                        || text(arg, "pattern", s) == Some("self")
                })
            })
        || self_parameter(target).is_some()
    {
        return None;
    }
    let item = items.iter().copied().find(|n| {
        n.kind == NodeKind::Method
            && n.file_path == from.file_path
            && n.rust_impl == from.rust_impl
            && (n.start_line, n.start_column) == pos(target)
    })?;
    Some((&item.id, assertion))
}

pub(super) fn record(
    call: Node<'_>,
    from: &CodeNode,
    path: &str,
    items: &[&CodeNode],
    meta: &mut HashMap<String, String>,
    s: &[u8],
) {
    let Some(spelling) = call
        .child_by_field_name("function")
        .and_then(|f| text(f, "name", s))
    else {
        return;
    };
    if let Some((id, assertion)) = same_impl(call, from, path, spelling, items, s) {
        if assertion {
            meta.insert("rust_assertion".into(), "true".into());
        }
        if path != "Self" && from.rust_impl.as_ref().is_some_and(|o| path != o.receiver) {
            meta.insert("rust_inferred_owner".into(), path.into());
        }
        meta.insert("rust_qualifier".into(), path.into());
        meta.insert("rust_scoped_local".into(), id.into());
        meta.insert("receiver_hint".into(), "rust_same_impl".into());
        return;
    }
    let mut owner = path;
    if path == "Self" {
        let Some(implementation) =
            std::iter::successors(Some(call), |n| n.parent()).find(|n| n.kind() == "impl_item")
        else {
            return;
        };
        let Some(ty) = text(implementation, "type", s) else {
            return;
        };
        owner = type_name(ty);
        if plain_impl(implementation, owner, s).is_none() {
            return;
        }
    }
    if let Some((pkg, name)) = owner.split_once("::") {
        if !identifier(pkg) || !identifier(name) || !super::cargo_source(&from.file_path) {
            return;
        }
        let Some(scope) = lexical_scope(call, pkg, s).filter(|n| n.kind() == "source_file") else {
            return;
        };
        if !plain_consumer(scope, s) {
            return;
        }
        let mut explicit = false;
        for item in kids(scope) {
            if item.kind() == "extern_crate_declaration"
                && text(item, "name", s) == Some(pkg)
                && item.child_by_field_name("alias").is_none()
            {
                if explicit || conditional(item, s) {
                    return;
                }
                explicit = true;
                continue;
            }
            if text(item, "name", s) == Some(pkg) || text(item, "alias", s) == Some(pkg) {
                return;
            }
            if item.kind() == "use_declaration"
                && (contains_ident(item, pkg, s)
                    && !item.child_by_field_name("argument").is_some_and(|a| {
                        a.kind() == "scoped_identifier"
                            && text(a, "path", s) == Some(pkg)
                            && text(a, "name", s) != Some(pkg)
                    })
                    || item.utf8_text(s).is_ok_and(|v| v.contains('*')))
            {
                return;
            }
            if matches!(item.kind(), "macro_invocation" | "macro_definition")
                && item.start_byte() < call.start_byte()
            {
                meta.insert("rust_prior_macro".into(), "true".into());
            }
        }
        meta.insert(
            "rust_library_path".into(),
            if explicit { "extern" } else { "crate" }.into(),
        );
        meta.insert("rust_package_use".into(), pkg.into());
        meta.insert("rust_qualifier".into(), name.into());
        return;
    }
    if !identifier(owner) {
        return;
    }
    meta.insert("rust_qualifier".into(), owner.into());
    let Some(mut scope) = lexical_scope(call, owner, s) else {
        return;
    };
    let mut ty = root_type(scope, owner, s);
    if ty.is_none() && scope.kind() == "declaration_list" {
        let mut imports = kids(scope).filter(|n| n.kind() == "use_declaration");
        let Some(n) = imports.next() else { return };
        if imports.next().is_some()
            || text(n, "argument", s) != Some("super::*")
            || conditional(n, s)
            || kids(scope).any(|n| text(n, "name", s) == Some(owner))
        {
            return;
        }
        let Some(outer) = scope.parent().and_then(|m| m.parent()) else {
            return;
        };
        scope = outer;
        ty = root_type(scope, owner, s);
    }
    let mut choice = None;
    for item in kids(scope) {
        if matches!(item.kind(), "macro_invocation" | "macro_definition")
            && item.start_byte() < call.start_byte()
        {
            meta.insert("rust_prior_macro".into(), "true".into());
        }
        if item.kind() != "impl_item" {
            continue;
        }
        let Some(lt) = plain_impl(item, owner, s) else {
            continue;
        };
        let Some(body) = item.child_by_field_name("body") else {
            continue;
        };
        for method in kids(body)
            .filter(|n| n.kind() == "function_item" && text(*n, "name", s) == Some(spelling))
        {
            if self_parameter(method).is_some() || choice.is_some() {
                return;
            }
            let Some(target) = items.iter().find(|n| {
                n.kind == NodeKind::Method
                    && n.file_path == from.file_path
                    && (n.start_line, n.start_column) == pos(method)
            }) else {
                return;
            };
            choice = Some((
                &target.id,
                lt,
                conditional(item, s) || conditional(method, s),
            ));
        }
    }
    if let Some((id, lt, mut cfg)) = choice {
        if let Some(local) = ty {
            if local.lifetime != Some(lt) {
                return;
            }
            cfg |= local.cfg;
        } else if from.file_path.starts_with("src/") && root_import(scope, owner, "crate", s) {
            meta.insert("rust_parent_type".into(), lt.to_string());
        } else {
            return;
        }
        meta.insert("rust_scoped_local".into(), id.clone());
        if cfg {
            meta.insert("rust_local_guard".into(), "true".into());
        }
        meta.insert("receiver_hint".into(), "rust_inherent".into());
        return;
    }
    if ty.is_some() || scope.kind() != "source_file" {
        return;
    }
    if let Some(pkg) = import(scope, owner, s) {
        if pkg == "crate" && from.file_path.starts_with("src/") {
            meta.insert("rust_root_use".into(), "true".into());
        } else if super::cargo_source(&from.file_path) {
            meta.insert("rust_package_use".into(), pkg.into());
            if kids(scope).any(|n| {
                n.kind() == "extern_crate_declaration"
                    && text(n, "name", s) == Some(pkg)
                    && text(n, "alias", s).is_none()
            }) {
                meta.insert("rust_extern_import".into(), "true".into());
            }
        }
    }
}
