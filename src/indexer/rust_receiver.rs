//! Recover a dot receiver only when a local inherent method is identifiable.
//! Same-file method IDs and direct crate imports are tracked separately.
//! Rebinding checks the current library declarations and trait impls again.
mod cargo;
mod field;
mod free;
mod local;
pub(super) use local::Locals;
mod scoped;
pub(crate) use cargo::CargoTargets;
pub(super) use cargo::{cargo_source, package};
pub(crate) use scoped::Nominals;
use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::types::{CodeEdge, CodeNode, NodeKind};
use tree_sitter::{Node, Point};

/// The single conventional library root. Persist only declarations that
/// allow direct child modules to resolve a crate-qualified import.
#[derive(Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Library {
    #[serde(default)]
    index: scoped::Index,
    #[serde(default)]
    free: free::Exports,
    #[serde(default)]
    clean_modules: bool,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    test_modules: HashMap<String, Vec<String>>,
    modules: HashSet<String>,
    methods: HashMap<String, HashMap<String, (u32, u32)>>,
}

impl Library {
    pub(super) fn extract(tree: &tree_sitter::Tree, source: &str) -> Self {
        let root = tree.root_node();
        let source = source.as_bytes();
        let mut result = Self {
            clean_modules: Self::scope_clear(root),
            ..Self::default()
        };
        let mut modules = HashSet::new();
        for item in root.named_children(&mut root.walk()) {
            if item.kind() == "mod_item" {
                let Some(name) = text(item, "name", source) else {
                    continue;
                };
                // A cfg-gated declaration still specifies the same source
                // whenever compiled. A path override or a second declaration
                // can point the same module name at a different source.
                let path = format!("src/{name}.rs");
                if !modules.insert(name) {
                    result.modules.remove(&path);
                } else if item.child_by_field_name("body").is_none()
                    && !has_attribute(item, source, &["path", "cfg_attr"])
                {
                    result.modules.insert(path);
                }
                continue;
            }
            if item.kind() != "impl_item" || item.child_by_field_name("trait").is_some() {
                continue;
            }
            let Some(receiver) = text(item, "type", source) else {
                continue;
            };
            let name = type_name(receiver);
            let Some(body) = item.child_by_field_name("body") else {
                continue;
            };
            if !returns_self(body, receiver, source)
                || !general_impl(root, item, name, receiver, source)
            {
                continue;
            }
            for method in body.named_children(&mut body.walk()) {
                let Some(param) = self_parameter(method) else {
                    continue;
                };
                let Some(method_name) = text(method, "name", source) else {
                    continue;
                };
                if !mutable_borrow(param)
                    || conditional(method, source)
                    || method
                        .named_children(&mut method.walk())
                        .any(|n| n.kind() == "where_clause")
                {
                    continue;
                }
                let pos = method.start_position();
                result.methods.entry(name.to_owned()).or_default().insert(
                    method_name.to_owned(),
                    (pos.row as u32 + 1, pos.column as u32),
                );
            }
        }
        result
    }

    fn imported<'a>(
        &self,
        edge: &CodeEdge,
        name: &str,
        candidates: &[&'a CodeNode],
    ) -> Option<&'a CodeNode> {
        if !self.modules.contains(&edge.file_path) {
            return None;
        }
        let pos = self.methods.get(name)?.get(edge.target_name.as_deref()?)?;
        let mut targets = candidates.iter().copied().filter(|n| {
            n.file_path == "src/lib.rs"
                && n.rust_impl
                    .as_ref()
                    .is_some_and(|o| o.trait_name.is_none() && type_name(&o.receiver) == name)
        });
        let target = targets.next()?;
        (targets.next().is_none() && (target.start_line, target.start_column) == *pos)
            .then_some(target)
    }
}

pub(super) fn annotate(
    locals: &mut Locals,
    call: Node<'_>,
    caller: Option<&CodeNode>,
    candidates: &[&CodeNode],
    metadata: &mut HashMap<String, String>,
    source: &[u8],
) {
    if let Some(scope) = local::deferred_scope(call) {
        metadata.insert("call_scope".into(), scope.into());
    }
    if call.kind() == "macro_invocation" {
        // Macros have their own namespace. A function with the same
        // spelling (possibly even in another language) is not a macro.
        metadata.insert("call_form".into(), "rust_macro".into());
        if let Some(id) = local_macro(call, caller, candidates, source) {
            metadata.insert("rust_macro_target".into(), id.into());
        }
        return;
    }
    if let Some(function) = call
        .child_by_field_name("function")
        .filter(|n| n.kind() == "scoped_identifier")
    {
        let Some(path) = text(function, "path", source) else {
            return;
        };
        metadata.insert("call_form".into(), "rust_scoped".into());
        let Some(from) = caller else { return };
        if path == "super" {
            locals.record(call, from, candidates, metadata, source);
            return;
        }
        if from.file_path.starts_with("src/")
            && path != "Self"
            && (path.starts_with("crate::")
                || from.file_path == "src/lib.rs"
                    && path.as_bytes().first().is_some_and(u8::is_ascii_lowercase))
        {
            if let Some(file) = free::scoped(call, from, path, source) {
                metadata.insert("rust_free_module".into(), file);
            }
        }
        scoped::record(call, from, path, candidates, metadata, source);
        return;
    }
    if !metadata.contains_key("call_form") {
        if let Some(owner) = caller {
            locals.record(call, owner, candidates, metadata, source);
        }
        return;
    }
    let Some(value) = call
        .child_by_field_name("function")
        .map(|function| function.child_by_field_name("function").unwrap_or(function))
        .and_then(|field| field.child_by_field_name("value"))
    else {
        return;
    };
    if value.kind() == "self" {
        metadata.insert("object".into(), "self".into());
    } else if !matches!(value.kind(), "identifier" | "field_expression") {
        return;
    }
    let Some(caller) = caller else { return };
    if let Some((target, hint, proof)) = resolve(value, caller, candidates, source) {
        metadata.insert("receiver_hint".into(), hint.into());
        metadata.insert("rust_receiver_target".into(), target.id.clone());
        if let Some(key) = proof {
            metadata.insert(key.into(), "true".into());
        }
    } else if let Some((module, ty)) = field::imported(value, caller, source) {
        metadata.insert("receiver_hint".into(), "rust_sibling_field".into());
        metadata.insert("rust_field_module".into(), module.into());
        metadata.insert("rust_field_type".into(), ty.into());
    } else if let Some(name) = imported_constructor(caller, value, source) {
        metadata.insert("receiver_hint".into(), "rust_crate_constructor".into());
        metadata.insert("rust_import".into(), name.to_owned());
    }
}

/// Require both a direct, unconditional import and an explicit type
/// annotation on a locally constructed variable. Store this proof even if
/// the definition has not been added to the library yet.
fn imported_constructor<'s>(
    caller: &CodeNode,
    value: Node<'_>,
    source: &'s [u8],
) -> Option<&'s str> {
    let path = caller.file_path.strip_prefix("src/")?;
    if path == "lib.rs" || path.contains('/') || value.kind() != "identifier" {
        return None;
    }
    let function =
        std::iter::successors(Some(value), |n| n.parent()).find(|n| n.kind() == "function_item")?;
    let root = function.parent().filter(|n| n.kind() == "source_file")?;
    let (name, binding) = constructor_binding(value, function, source)?;
    if !mutable(binding) || binding.child_by_field_name("type").is_none() {
        return None;
    }
    let mut imported = false;
    for item in root.named_children(&mut root.walk()) {
        if item.kind() != "use_declaration" {
            if text(item, "name", source) == Some(name) {
                return None;
            }
            continue;
        }
        let arg = item.child_by_field_name("argument")?;
        if arg.utf8_text(source).ok()?.contains('*') {
            return None;
        }
        if !contains_ident(arg, name, source) {
            continue;
        }
        if imported || conditional(item, source) || text(arg, "path", source)? != "crate" {
            return None;
        }
        imported = match arg.kind() {
            "scoped_identifier" => text(arg, "name", source) == Some(name),
            "scoped_use_list" => {
                let list = arg.child_by_field_name("list")?;
                let mut hits = 0;
                for n in list.named_children(&mut list.walk()) {
                    if n.kind() != "identifier" {
                        return None;
                    }
                    hits += usize::from(n.utf8_text(source).ok()? == name);
                }
                hits == 1
            }
            _ => false,
        };
        if !imported {
            return None;
        }
    }
    imported.then_some(name)
}

fn local_macro<'a>(
    call: Node<'_>,
    caller: Option<&CodeNode>,
    candidates: &[&'a CodeNode],
    source: &[u8],
) -> Option<&'a str> {
    let caller = caller?;
    let name = call.child_by_field_name("macro")?;
    if name.kind() != "identifier" {
        return None;
    }
    let mut root = call;
    while let Some(parent) = root.parent() {
        if parent.kind() == "mod_item" {
            return None;
        }
        root = parent;
    }
    let mut defs = candidates
        .iter()
        .copied()
        .filter(|n| n.file_path == caller.file_path && n.kind == NodeKind::Function);
    let def = defs.next()?;
    if defs.next().is_some() {
        return None;
    }
    let node = root.named_descendant_for_point_range(
        Point::new(
            def.start_line.saturating_sub(1) as usize,
            def.start_column as usize,
        ),
        Point::new(
            def.end_line.saturating_sub(1) as usize,
            def.end_column as usize,
        ),
    )?;
    (node.kind() == "macro_definition"
        && node.parent() == Some(root)
        && node.end_byte() < call.start_byte()
        && !conditional(node, source))
    .then_some(def.id.as_str())
}

/// For self.field.method(), require both nominal types to be simple root
/// structs in this file. The only supported generic is one lifetime shared
/// verbatim by each declaration and impl. References, aliases, conditional
/// fields and specialization are deliberately excluded.
fn field_struct<'t>(
    root: Node<'t>,
    implementation: Node<'t>,
    receiver: &str,
    source: &[u8],
) -> Option<Node<'t>> {
    let name = type_name(receiver);
    if implementation.kind() != "impl_item"
        || implementation.parent()? != root
        || root.kind() != "source_file"
        || implementation.child_by_field_name("trait").is_some()
        || conditional(implementation, source)
        || implementation
            .named_children(&mut implementation.walk())
            .any(|n| n.kind() == "where_clause")
    {
        return None;
    }
    if let Some(params) = implementation.child_by_field_name("type_parameters") {
        let lt = params.named_child(0)?;
        if params.named_child_count() != 1
            || lt.kind() != "lifetime_parameter"
            || lt.child_by_field_name("bounds").is_some()
            || receiver != format!("{name}<{}>", text(lt, "name", source)?)
        {
            return None;
        }
    } else if receiver != name {
        return None;
    }
    let mut cursor = root.walk();
    let mut declarations = root.named_children(&mut cursor).filter(|n| {
        matches!(n.kind(), "struct_item" | "enum_item" | "type_item")
            && text(*n, "name", source) == Some(name)
    });
    let decl = declarations.next()?;
    (declarations.next().is_none()
        && decl.kind() == "struct_item"
        && !conditional(decl, source)
        && text(decl, "type_parameters", source) == text(implementation, "type_parameters", source))
    .then_some(decl)
}

fn self_field<'s>(
    value: Node<'_>,
    function: Node<'_>,
    caller: &CodeNode,
    source: &'s [u8],
) -> Option<&'s str> {
    if value.child_by_field_name("value")?.kind() != "self" {
        return None;
    }
    let name = text(value, "field", source)?;
    let implementation = function.parent()?.parent()?;
    let owner = caller.rust_impl.as_ref()?;
    let decl = field_struct(
        implementation.parent()?,
        implementation,
        &owner.receiver,
        source,
    )?;
    let body = decl.child_by_field_name("body")?;
    let mut cursor = body.walk();
    let mut fields = body
        .named_children(&mut cursor)
        .filter(|n| n.kind() == "field_declaration" && text(*n, "name", source) == Some(name));
    let field = fields.next()?;
    if fields.next().is_some() || conditional(field, source) {
        return None;
    }
    let ty = field.child_by_field_name("type")?;
    if !matches!(ty.kind(), "type_identifier" | "generic_type") {
        return None;
    }
    ty.utf8_text(source).ok()
}

fn resolve<'a>(
    value: Node<'_>,
    caller: &CodeNode,
    candidates: &[&'a CodeNode],
    source: &[u8],
) -> Option<(&'a CodeNode, &'static str, Option<&'static str>)> {
    let local = candidates.iter().copied().filter(|node| {
        node.kind == NodeKind::Method
            && node.file_path == caller.file_path
            && node
                .rust_impl
                .as_ref()
                .is_some_and(|o| o.trait_name.is_none())
    });
    local.clone().next()?;
    let function =
        std::iter::successors(Some(value), |n| n.parent()).find(|n| n.kind() == "function_item")?;
    let parent = function.parent()?;
    let is_self = value.kind() == "self";
    let field = if value.kind() == "field_expression" {
        Some(self_field(value, function, caller, source)?)
    } else {
        None
    };
    let (name, binding, hint) = if let Some(ty) = field {
        (type_name(ty), self_parameter(function)?, "rust_self_field")
    } else if is_self {
        let owner = caller.rust_impl.as_ref()?;
        (
            type_name(&owner.receiver),
            self_parameter(function)?,
            "rust_self",
        )
    } else {
        let (name, binding) = constructor_binding(value, function, source)?;
        (name, binding, "rust_constructor")
    };

    // Preserve the exact impl match even in nested modules with identical names.
    let mut same = local
        .clone()
        .filter(|n| is_self && n.rust_impl == caller.rust_impl);
    let target = if let Some(target) = same.next() {
        if same.next().is_some() {
            return None;
        }
        target
    } else {
        let mut matching = local.filter(|n| {
            n.rust_impl
                .as_ref()
                .is_some_and(|o| type_name(&o.receiver) == name)
        });
        let target = matching.next()?;
        if matching.next().is_some() {
            return None;
        }
        target
    };
    let owner = target.rust_impl.as_ref()?;
    let same_impl = is_self && target.rust_impl == caller.rust_impl;
    let scope = if same_impl || parent.kind() == "source_file" {
        parent
    } else {
        let enclosing = parent.parent()?;
        if enclosing.kind() != "impl_item"
            || enclosing.parent()?.kind() != "source_file"
            || enclosing
                .child_by_field_name("type_parameters")
                .is_some_and(|p| contains_ident(p, name, source))
        {
            return None;
        }
        enclosing.parent()?
    };
    let method = scope.named_descendant_for_point_range(
        Point::new(
            target.start_line.saturating_sub(1) as usize,
            target.start_column as usize,
        ),
        Point::new(
            target.end_line.saturating_sub(1) as usize,
            target.end_column as usize,
        ),
    )?;
    let to = self_parameter(method)?;
    let implementation = method.parent()?.parent()?;
    if conditional(method, source) || (mutable_borrow(to) && !mutable(binding)) {
        return None;
    }
    if let Some(ty) = field {
        if owner.receiver != ty || to.utf8_text(source).ok()? != "&self" {
            return None;
        }
        field_struct(scope, implementation, ty, source)?;
    } else if same_impl {
        if method.parent() != Some(parent) {
            return None;
        }
    } else {
        // Moving between impl blocks requires one local declaration and a
        // non-specialized target valid for every instance of that type.
        if implementation.parent()? != scope
            || !general_impl(scope, implementation, name, &owner.receiver, source)
            || (is_self && caller.rust_impl.as_ref()?.receiver != owner.receiver)
            || (!is_self && !returns_self(method.parent()?, &owner.receiver, source))
        {
            return None;
        }
    }
    let generic = if is_self {
        single_type_parameter(parent.parent()?, name, &owner.receiver, source)
    } else {
        field.is_none() && generic_return(function, value, name, source).is_some()
    };
    // The first lookup candidate is Self for a value parameter and
    // &Self for a shared reference. A mut binding still owns its value.
    // Do not generalize this to dereferences, reborrows or typed self.
    let exact = same_impl
        && matches!(
            (binding.utf8_text(source), to.utf8_text(source)),
            (Ok("&self"), Ok("&self")) | (Ok("self" | "mut self"), Ok("self" | "mut self"))
        )
        && !conditional(implementation, source)
        && !conditional(function, source)
        && !method
            .named_children(&mut method.walk())
            .any(|n| n.kind() == "where_clause");
    let proof = if exact {
        Some("rust_exact_self")
    } else {
        generic.then_some("rust_generic_receiver")
    };
    Some((target, hint, proof))
}

/// A constructor can infer a particular specialization. Only suppress
/// array-specific competitors when the same local flows unchanged into
/// a generic associated return type, as in Ok(buffer) in a visitor.
fn generic_return(function: Node<'_>, value: Node<'_>, name: &str, source: &[u8]) -> Option<()> {
    let members = function.parent()?;
    let owner = members.parent().filter(|n| n.kind() == "impl_item")?;
    let result = function.child_by_field_name("return_type")?;
    if text(result, "type", source)? != "Result" {
        return None;
    }
    let output = result
        .child_by_field_name("type_arguments")?
        .named_child(0)?;
    if text(output, "path", source)? != "Self" {
        return None;
    }
    let alias = text(output, "name", source)?;
    let mut cursor = members.walk();
    let mut aliases = members
        .named_children(&mut cursor)
        .filter(|n| n.kind() == "type_item" && text(*n, "name", source) == Some(alias));
    let declaration = aliases.next()?;
    if aliases.next().is_some() || conditional(declaration, source) {
        return None;
    }
    let ty = declaration.child_by_field_name("type")?;
    if text(ty, "type", source)? != name {
        return None;
    }
    let args = ty.child_by_field_name("type_arguments")?;
    let arg = args.named_child(0)?.utf8_text(source).ok()?;
    let params = owner.child_by_field_name("type_parameters")?;
    if args.named_child_count() != 1
        || !params
            .named_children(&mut params.walk())
            .any(|p| p.kind() == "type_parameter" && text(p, "name", source) == Some(arg))
        || function
            .child_by_field_name("type_parameters")
            .is_some_and(|p| contains_ident(p, arg, source))
    {
        return None;
    }
    let body = function.child_by_field_name("body")?;
    let tail = body.named_child(body.named_child_count().checked_sub(1)?)?;
    let returned = tail.child_by_field_name("arguments")?.named_child(0)?;
    let variable = value.utf8_text(source).ok()?;
    if tail.kind() != "call_expression"
        || text(tail, "function", source)? != "Ok"
        || text(tail, "arguments", source)? != format!("({variable})")
        || returned.start_byte() <= value.end_byte()
        || has_ident(
            std::str::from_utf8(&source[value.end_byte()..returned.start_byte()]).ok()?,
            variable,
        )
    {
        return None;
    }
    // Reject local redeclarations of the prelude result constructor.
    for scope in [
        owner.parent()?,
        body,
        function.child_by_field_name("parameters")?,
    ] {
        for item in scope.named_children(&mut scope.walk()) {
            if matches!(text(item, "name", source), Some("Ok" | "Result"))
                || item
                    .child_by_field_name("pattern")
                    .is_some_and(|p| contains_ident(p, "Ok", source))
                || (item.kind() == "use_declaration"
                    && (contains_ident(item, "Ok", source)
                        || contains_ident(item, "Result", source)
                        || item.utf8_text(source).ok()?.contains('*')))
            {
                return None;
            }
        }
    }
    Some(())
}

fn text<'a>(node: Node<'_>, field: &str, source: &'a [u8]) -> Option<&'a str> {
    node.child_by_field_name(field)?.utf8_text(source).ok()
}

// A single unconcretized type parameter, e.g. impl<T: Bound> Container<T>.
// Do not treat impl Container<Item> as generic just because the name is short.
fn single_type_parameter(
    implementation: Node<'_>,
    name: &str,
    receiver: &str,
    source: &[u8],
) -> bool {
    let Some(params) = implementation.child_by_field_name("type_parameters") else {
        return false;
    };
    let Some(param) = params
        .named_child(0)
        .filter(|p| p.kind() == "type_parameter")
    else {
        return false;
    };
    params.named_child_count() == 1
        && text(param, "name", source).is_some_and(|p| receiver == format!("{name}<{p}>"))
}

fn general_impl(
    root: Node<'_>,
    implementation: Node<'_>,
    name: &str,
    receiver: &str,
    source: &[u8],
) -> bool {
    if conditional(implementation, source)
        || implementation
            .named_children(&mut implementation.walk())
            .any(|n| n.kind() == "where_clause")
        || !(receiver == name || single_type_parameter(implementation, name, receiver, source))
    {
        return false;
    }
    let mut cursor = root.walk();
    let mut types = root.named_children(&mut cursor).filter(|n| {
        matches!(n.kind(), "struct_item" | "enum_item" | "type_item")
            && text(*n, "name", source) == Some(name)
    });
    let Some(decl) = types.next() else {
        return false;
    };
    types.next().is_none()
        && decl.kind() != "type_item"
        && !conditional(decl, source)
        && text(decl, "type_parameters", source) == text(implementation, "type_parameters", source)
}

fn returns_self(body: Node<'_>, receiver: &str, source: &[u8]) -> bool {
    let mut cursor = body.walk();
    let mut constructors = body
        .named_children(&mut cursor)
        .filter(|n| n.kind() == "function_item" && text(*n, "name", source) == Some("new"));
    let Some(new) = constructors.next() else {
        return false;
    };
    constructors.next().is_none()
        && !conditional(new, source)
        && !new.named_children(&mut new.walk()).any(|n| {
            matches!(
                n.kind(),
                "where_clause" | "type_parameters" | "function_modifiers"
            )
        })
        && text(new, "parameters", source) == Some("()")
        && text(new, "return_type", source).is_some_and(|r| r == "Self" || r == receiver)
}

fn has_ident(text: &str, name: &str) -> bool {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .any(|s| s == name)
}

fn contains_ident(node: Node<'_>, name: &str, source: &[u8]) -> bool {
    node.utf8_text(source).is_ok_and(|s| has_ident(s, name))
}

// Only direct function-body let bindings. Over-reject other uses before
// the site, except earlier member access on the same value. This rules out
// reassignment, destructuring, nested patterns and closure parameters.
fn constructor_binding<'a, 's>(
    value: Node<'a>,
    function: Node<'a>,
    source: &'s [u8],
) -> Option<(&'s str, Node<'a>)> {
    if function.has_error() || function.end_byte() - function.start_byte() > 16 * 1024 {
        return None;
    }
    let variable = value.utf8_text(source).ok()?;
    if variable.starts_with("r#") {
        return None;
    }
    let body = function.child_by_field_name("body")?;
    let binding = body.named_children(&mut body.walk()).find(|n| {
        n.kind() == "let_declaration"
            && n.end_byte() <= value.start_byte()
            && text(*n, "pattern", source) == Some(variable)
    })?;
    let call = binding.child_by_field_name("value")?;
    let constructor = call.child_by_field_name("function")?;
    let path = constructor.child_by_field_name("path")?;
    let name = path.utf8_text(source).ok()?;
    if name.starts_with("r#")
        || conditional(binding, source)
        || call.kind() != "call_expression"
        || constructor.kind() != "scoped_identifier"
        || path.kind() != "identifier"
        || text(constructor, "name", source)? != "new"
        || text(call, "arguments", source)? != "()"
        || binding.child_by_field_name("type").is_some_and(|ty| {
            let simple = ty
                .child_by_field_name("type")
                .filter(|_| ty.kind() == "generic_type")
                .unwrap_or(ty);
            simple.kind() != "type_identifier" || simple.utf8_text(source).ok() != Some(name)
        })
    {
        return None;
    }
    let mut stack = vec![function];
    while let Some(n) = stack.pop() {
        if n == binding {
            continue;
        }
        match n.kind() {
            "use_wildcard" => return None,
            "macro_invocation" if n.start_byte() < value.start_byte() => return None,
            "use_declaration" | "type_parameter" | "type_item" | "struct_item" | "enum_item"
            | "mod_item"
                if contains_ident(n, name, source) =>
            {
                return None
            }
            "identifier" | "shorthand_field_identifier"
                if n.start_byte() < value.start_byte()
                    && n.utf8_text(source).ok()?.trim_start_matches("r#") == variable =>
            {
                let parent = n.parent()?;
                if parent.kind() != "field_expression" || parent.child_by_field_name("value")? != n
                {
                    return None;
                }
            }
            _ => {}
        }
        stack.extend(n.named_children(&mut n.walk()));
    }
    Some((name, binding))
}

fn self_parameter(method: Node<'_>) -> Option<Node<'_>> {
    let parameter = method.child_by_field_name("parameters")?.named_child(0)?;
    (method.kind() == "function_item" && parameter.kind() == "self_parameter").then_some(parameter)
}

fn mutable(parameter: Node<'_>) -> bool {
    parameter
        .named_children(&mut parameter.walk())
        .any(|n| n.kind() == "mutable_specifier")
}

fn mutable_borrow(parameter: Node<'_>) -> bool {
    parameter.child(0).is_some_and(|n| n.kind() == "&") && mutable(parameter)
}

// A cfg-gated method may be absent in a valid build. Look past doc comments
// and attributes such as #[inline] when checking its full attribute list.
fn conditional(method: Node<'_>, source: &[u8]) -> bool {
    has_attribute(method, source, &["cfg", "cfg_attr"])
}

fn has_attribute(method: Node<'_>, source: &[u8], names: &[&str]) -> bool {
    let mut sibling = method.prev_named_sibling();
    while let Some(prev) = sibling {
        match prev.kind() {
            "attribute_item" => {
                let name = prev
                    .named_child(0)
                    .and_then(|a| a.named_child(0))
                    .and_then(|n| n.utf8_text(source).ok());
                if name.is_some_and(|s| names.contains(&s)) {
                    return true;
                }
            }
            "line_comment" | "block_comment" => {}
            _ => break,
        }
        sibling = prev.prev_named_sibling();
    }
    false
}

pub(super) fn bound_target<'a>(
    edge: &CodeEdge,
    candidates: &[&'a CodeNode],
    library: &Library,
) -> Option<&'a CodeNode> {
    let metadata = edge.metadata.as_ref()?;
    let target = if let Some(imported) = metadata.get("rust_import") {
        library.imported(edge, imported, candidates)?
    } else {
        let id = metadata.get("rust_receiver_target")?;
        candidates
            .iter()
            .copied()
            .find(|node| node.id == *id && node.file_path == edge.file_path)?
    };
    let owner = target.rust_impl.as_ref()?;
    if owner.trait_name.is_some() {
        return None;
    }
    if metadata.contains_key("rust_exact_self") {
        return Some(target);
    }
    // An in-scope trait can win method lookup before a different autoref.
    // Different impls can use different names for the same type parameter.
    // Check the full index again when another file adds a trait impl.
    // A generic impl body must type-check for every T. A trait restricted
    // to Container<[U; N]> cannot supply a method on generic Container<T>.
    // For an inferred local or specialized impl, keep that conflict.
    let generic = edge
        .metadata
        .as_ref()?
        .contains_key("rust_generic_receiver");
    if candidates.iter().any(|n| {
        n.rust_impl.as_ref().is_some_and(|o| {
            o.trait_name.is_some()
                && type_name(&o.receiver) == type_name(&owner.receiver)
                && !(generic
                    && o.receiver
                        .split_once('<')
                        .is_some_and(|(_, args)| args.trim_start().starts_with('[')))
        })
    }) {
        return None;
    }
    Some(target)
}

fn type_name(receiver: &str) -> &str {
    let path = receiver.split('<').next().unwrap_or(receiver);
    path.rsplit("::").next().unwrap_or(path).trim()
}
