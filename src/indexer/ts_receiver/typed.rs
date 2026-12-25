//! Annotations can only supply conditional review sites. The construction
//! submodule shares module resolution but requires a separate value proof.
pub(super) mod chain;
pub(super) mod common_new;
pub(super) mod common_super;
mod construction;
mod declared;
mod imported_super;
mod result;
use super::{
    has, named, receiver_method, relative_module, text, CodeNode, Deserialize, File, HashMap,
    HashSet, Node, NodeKind, Serialize, Targets,
};
use crate::indexer::extractor::token_position;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct TypeRef {
    // None means a declaration in the referring file.
    module: Option<String>,
    name: String,
    import: Option<u32>,
}
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct Owner {
    line: u32,
    exported: bool,
    // Concrete methods on a TS or JS export may be reached via super.
    // A plain JS constructor requires a separate check. In either
    // case these facts cannot identify a type-annotated instance.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    super_only: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    isolated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    helper: Option<(String, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    super_export: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lineage: Option<Box<common_super::Parent>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exposed: Option<u32>,
    // Terminal require(...).Base boundary. Never follow the property.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unresolved: Option<u32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    constructible: bool,
    methods: HashMap<String, String>,
    // Outer presence is a stable own slot. Inner presence also
    // supplies an explicit declaration that returns this.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    fluent: HashMap<String, Option<chain::Returns>>,
    fields: HashMap<String, (TypeRef, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inherited: Option<(String, Vec<String>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    interface: Option<(String, Vec<String>)>,
}
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(in crate::indexer) struct Facts {
    owners: HashMap<String, Owner>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    returns: HashMap<String, (TypeRef, u32)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    writes: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unknown_writes: bool,
}
impl Facts {
    pub(super) fn isolated(&self) -> bool {
        self.owners.len() == 1 && self.owners.values().any(|o| o.isolated)
    }
    pub(super) fn empty(&self) -> bool {
        self.owners.is_empty() && self.returns.is_empty()
    }
}

// Keep caller syntax on the template. Rebuild the derived hint when
// another file changes the field type, class, or method declaration.
#[derive(Serialize, Deserialize)]
struct Use {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    via: Vec<(String, String)>,
    ty: TypeRef,
    parameter: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    injected: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assigned: Option<u32>,
    field: Option<(String, u32)>,
}
#[derive(Serialize, Deserialize)]
pub(crate) enum Origin {
    Annotation,
    Chain(Vec<Step>),
    Return,
    Prototype,
    Factory,
    Inherited,
    SuperHelper,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Step {
    method: String,
    call_position: String,
    return_line: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    helper: Option<(String, u32)>,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Hint {
    pub(crate) origin: Origin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) assigned: Option<u32>,
    pub(crate) line: u32,
    pub(crate) binding: String,
    // Source anchor for a field or the intermediate return annotation.
    pub(crate) field: Option<(String, u32)>,
}

// Find the first relative directory hop of an existing receiver hint.
// For a field use the annotation's module, not the method's module.
pub(crate) fn directory_hint(
    edge: &crate::types::CodeEdge,
    selected: &str,
) -> Option<(String, String, u32, String)> {
    let meta = edge.metadata.as_ref()?;
    let usage: Use = serde_json::from_str(meta.get("ts_annotation")?).ok()?;
    let dir = usage.ty.module?;
    let import = usage.ty.import?;
    let hint: Hint = serde_json::from_str(meta.get("ts_hint")?).ok()?;
    let file = hint
        .field
        .map_or_else(|| selected.to_owned(), |(file, _)| file);
    let (base, leaf) = file.rsplit_once('/')?;
    (dir == base && matches!(leaf, "index.ts" | "index.tsx")).then_some((
        file,
        dir,
        import,
        usage.ty.name,
    ))
}

// Use the named import and its AST string token. Never guess a position
// from a line containing unrelated imports, comments or escaped text.
pub(crate) fn import_token<'a>(
    root: Node<'_>,
    s: &'a str,
    path: &str,
    dir: &str,
    at: u32,
    name: &str,
) -> Option<(&'a str, usize)> {
    let mut hits = named(root)
        .filter(|stmt| stmt.kind() == "import_statement")
        .filter_map(|stmt| {
            let lit = stmt.child_by_field_name("source")?;
            if lit.named_child_count() != 1 {
                return None;
            }
            let token = named(lit)
                .next()
                .filter(|v| v.kind() == "string_fragment")?;
            let spec = text(token, s);
            if spec.len() > 256
                || spec.contains(char::is_control)
                || type_module(path, spec)?.as_str() != dir
            {
                return None;
            }
            let found = named(stmt)
                .filter(|n| n.kind() == "import_clause")
                .flat_map(named)
                .filter(|n| n.kind() == "named_imports")
                .flat_map(named)
                .any(|n| {
                    line(n) == at
                        && n.child_by_field_name("name")
                            .is_some_and(|k| k.kind() == "identifier" && text(k, s) == name)
                });
            found.then_some((spec, token.start_byte()))
        });
    hits.next().filter(|_| hits.next().is_none())
}

fn line(n: Node<'_>) -> u32 {
    n.start_position().row as u32 + 1
}
type Names<'a> = HashMap<&'a str, Option<TypeRef>>;

fn unique<'s>(map: &mut Names<'s>, name: &'s str, entry: Option<TypeRef>) {
    map.entry(name).and_modify(|v| *v = None).or_insert(entry);
}

// Type-only lookup can check an extensionless dotted basename against
// the actual files. Keep runtime import resolution unchanged. A relative
// directory here is a reference to its index, never to a sibling file.
fn type_module(path: &str, spec: &str) -> Option<String> {
    if spec == "." || spec == ".." || spec.ends_with("/.") || spec.ends_with("/..") {
        let index = relative_module(path, &format!("{spec}/index"))?;
        return Some(format!("{index}/"));
    }
    if let Some(mut stem) = relative_module(path, spec) {
        if spec.ends_with(".js") {
            stem.push_str(".js");
        }
        return Some(stem);
    }
    if !dotted_stem(spec) {
        return None;
    }
    relative_module(path, &format!("{spec}.js"))
}

pub(crate) fn dotted_stem(spec: &str) -> bool {
    let Some(name) = spec.rsplit('/').next() else {
        return false;
    };
    let Some((base, suffix)) = name.rsplit_once('.') else {
        return false;
    };
    if base.is_empty()
        || suffix.is_empty()
        || matches!(
            suffix,
            "ts" | "tsx"
                | "js"
                | "jsx"
                | "mts"
                | "cts"
                | "mjs"
                | "cjs"
                | "json"
                | "node"
                | "d"
                | "dts"
        )
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
    {
        return false;
    }
    true
}

fn names<'s>(root: Node<'_>, path: &str, s: &'s str) -> Names<'s> {
    let mut map = Names::new();
    for stmt in named(root) {
        if stmt.kind() == "import_statement" {
            let module = stmt
                .child_by_field_name("source")
                .filter(|lit| lit.named_child_count() == 1)
                .and_then(|lit| named(lit).next())
                .filter(|v| v.kind() == "string_fragment")
                .and_then(|v| type_module(path, text(v, s)));
            for n in named(stmt)
                .filter(|n| n.kind() == "import_clause")
                .flat_map(named)
            {
                if n.kind() == "named_imports" {
                    for item in named(n) {
                        let Some(key) = item.child_by_field_name("name") else {
                            continue;
                        };
                        let local = item.child_by_field_name("alias").unwrap_or(key);
                        let ty = module
                            .as_ref()
                            .filter(|_| key.kind() == "identifier")
                            .map(|m| TypeRef {
                                module: Some(m.clone()),
                                name: text(key, s).into(),
                                import: Some(line(item)),
                            });
                        unique(&mut map, text(local, s), ty);
                    }
                } else if n.kind() == "identifier" {
                    unique(&mut map, text(n, s), None);
                } else if n.kind() == "namespace_import" {
                    for id in named(n) {
                        unique(&mut map, text(id, s), None);
                    }
                }
            }
            continue;
        }
        let item = stmt.child_by_field_name("declaration").unwrap_or(stmt);
        if let Some(n) = item.child_by_field_name("name") {
            let name = text(n, s);
            let local = matches!(
                item.kind(),
                "class_declaration" | "abstract_class_declaration" | "interface_declaration"
            ) && item.child_by_field_name("type_parameters").is_none();
            unique(
                &mut map,
                name,
                local.then(|| TypeRef {
                    module: None,
                    name: name.into(),
                    import: None,
                }),
            );
        }
    }
    map
}
fn annotation(n: Node<'_>) -> Option<Node<'_>> {
    let ty = n.child_by_field_name("type")?;
    let mut kids = named(ty);
    let t = kids.next()?;
    (ty.kind() == "type_annotation" && t.kind() == "type_identifier" && kids.next().is_none())
        .then_some(t)
}

// Keep one same-module extends step as evidence about a parameter's
// declared type, never as a graph binding. Collect visible writes once
// per file. Unknown writes to this or its prototype revoke the trail.
fn inheritance_vetoes<'s>(
    root: Node<'_>,
    s: &'s str,
    result_only: bool,
) -> Option<HashSet<&'s str>> {
    let mut blocked = HashSet::new();
    let mut pending = vec![root];
    while let Some(n) = pending.pop() {
        pending.extend(named(n));
        match n.kind() {
            "decorator" | "class_static_block" | "with_statement" => return None,
            "this"
                if !n.parent().is_some_and(|p| {
                    p.kind() == "member_expression" && p.child_by_field_name("object") == Some(n)
                }) =>
            {
                return None
            }
            // A plain property read in a type test cannot replace a slot.
            "property_identifier"
                if result_only
                    && text(n, s) == "prototype"
                    && n.parent().is_some_and(|p| {
                        p.kind() == "member_expression"
                            && p.parent().is_some_and(|test| {
                                test.kind() == "binary_expression" && has(test, &["instanceof"])
                            })
                    }) => {}
            "property_identifier" | "identifier" | "string_fragment"
                if matches!(
                    text(n, s),
                    "assign"
                        | "defineProperty"
                        | "defineProperties"
                        | "prototype"
                        | "__proto__"
                        | "setPrototypeOf"
                        | "eval"
                        | "Reflect"
                        | "__defineGetter__"
                        | "__defineSetter__"
                ) =>
            {
                return None
            }
            "method_definition"
                if n.child_by_field_name("name")
                    .is_some_and(|id| text(id, s) == "constructor")
                    && super::returns_value(n) =>
            {
                return None
            }
            "required_parameter" | "optional_parameter"
                if has(
                    n,
                    &["accessibility_modifier", "readonly", "override_modifier"],
                ) =>
            {
                blocked.insert(text(n.child_by_field_name("pattern")?, s));
            }
            "unary_expression" if !has(n, &["delete"]) => (),
            "for_in_statement"
                if result_only
                    && has(n, &["const", "let"])
                    && n.child_by_field_name("left").is_some_and(|p| {
                        p.kind() == "array_pattern" && named(p).all(|x| x.kind() == "identifier")
                    }) => {}
            "assignment_expression"
            | "augmented_assignment_expression"
            | "update_expression"
            | "for_in_statement"
            | "unary_expression" => {
                let lhs = n
                    .child_by_field_name("left")
                    .or_else(|| n.child_by_field_name("argument"))?;
                if let Some(k) = super::lexical::written_name(lhs, s) {
                    blocked.insert(k);
                } else if lhs.kind() == "identifier" {
                    blocked.insert(text(lhs, s));
                } else if lhs.kind() != "subscript_expression"
                    || lhs
                        .child_by_field_name("object")
                        .is_none_or(|o| o.kind() != "identifier")
                {
                    return None;
                }
            }
            _ => (),
        }
    }
    Some(blocked)
}

fn owners(root: Node<'_>, s: &str, nodes: &[CodeNode], names: &Names<'_>, js: bool) -> Facts {
    let methods: HashMap<_, _> = nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Method)
        .map(|n| ((n.start_line, n.start_column), n))
        .collect();
    let mut facts = Facts::default();
    let constructors = if js {
        HashSet::new()
    } else {
        construction::stable_classes(root, s)
    };
    let mut symbol_syntax = None;
    let mut roots = HashSet::new();
    let mut links = Vec::new();
    let mut interface_roots = HashSet::new();
    let mut interface_links = Vec::new();
    for stmt in named(root) {
        let decl = stmt.child_by_field_name("declaration").unwrap_or(stmt);
        if js && decl.kind() != "class_declaration" {
            continue;
        }
        let super_only = js
            || (decl.kind() == "abstract_class_declaration" && stmt.kind() == "export_statement");
        if !super_only && !matches!(decl.kind(), "class_declaration" | "interface_declaration") {
            continue;
        }
        let (Some(name), Some(body)) = (
            decl.child_by_field_name("name"),
            decl.child_by_field_name("body"),
        ) else {
            continue;
        };
        let key = text(name, s);
        if !matches!(names.get(key),Some(Some(x)) if x.module.is_none()) {
            continue;
        }
        if named(body).filter(|m| !has(*m, &["static"])).any(|m| {
            let Some(key) = m
                .child_by_field_name("name")
                .or_else(|| m.child_by_field_name("property"))
            else {
                return false;
            };
            match key.kind() {
                "string" => true,
                // Only these well-known keys, with the same shadow and
                // write veto used for this.method(). No dynamic names.
                "computed_property_name" => {
                    js || !matches!(
                        text(key, s),
                        "[Symbol.iterator]" | "[Symbol.asyncIterator]" | "[Symbol.toStringTag]"
                    ) || !*symbol_syntax
                        .get_or_insert_with(|| super::symbol_keys::symbol_syntax(root, s))
                }
                _ => false,
            }
        }) {
            continue;
        }
        let mut owner = Owner {
            line: line(decl),
            super_only,
            constructible: !super_only && constructors.contains(key),
            exported: stmt.kind() == "export_statement" && !has(stmt, &["default"]),
            ..Owner::default()
        };
        let mut seen = HashSet::new();
        for item in named(body) {
            if has(item, &["static"]) {
                continue;
            }
            let Some(member) = item
                .child_by_field_name("name")
                .or_else(|| item.child_by_field_name("property"))
            else {
                continue;
            };
            if member.kind() != "property_identifier" {
                continue;
            }
            let k = text(member, s);
            if !seen.insert(k) {
                owner.methods.remove(k);
                owner.fields.remove(k);
                continue;
            }
            if has(
                item,
                &[
                    "?",
                    "decorator",
                    "get",
                    "set",
                    "override_modifier",
                    "declare",
                    "accessor",
                    "abstract",
                ],
            ) || named(item)
                .any(|n| n.kind() == "accessibility_modifier" && text(n, s) != "public")
            {
                continue;
            }
            if item.kind() == "method_definition" && k != "constructor" {
                if let Some(n) = methods
                    .get(&(line(item), item.start_position().column as u32))
                    .filter(|n| n.name == k)
                {
                    owner.methods.insert(k.into(), n.id.clone());
                }
            } else if matches!(
                item.kind(),
                "property_signature" | "public_field_definition"
            ) && has(item, &["readonly"])
            {
                if let Some(ty) = annotation(item)
                    .and_then(|t| names.get(text(t, s)))
                    .and_then(Option::as_ref)
                {
                    owner.fields.insert(k.into(), (ty.clone(), line(item)));
                }
            }
        }
        if super_only {
            // A child may call super only from its constructor.
            if js || !owner.methods.is_empty() {
                owner.fields.clear();
                facts.owners.insert(key.into(), owner);
            }
            continue;
        }
        let parent = named(decl).find(|n| n.kind() == "class_heritage");
        if decl.kind() == "class_declaration" {
            if let Some(heritage) = parent {
                if let Some(base) = named(heritage)
                    .find(|v| v.kind() == "extends_clause")
                    .and_then(|n| n.child_by_field_name("value"))
                    .filter(|n| n.kind() == "identifier")
                {
                    links.push((key, text(base, s), seen));
                }
            } else {
                roots.insert(key);
            }
        }
        // Follow a single local interface, preserving the base's own
        // field declaration as evidence. Reject index signatures and
        // unknown keys that could shadow a field under another spelling.
        if decl.kind() == "interface_declaration"
            && named(body).all(|item| {
                matches!(item.kind(), "property_signature" | "method_signature")
                    && item
                        .child_by_field_name("name")
                        .is_some_and(|k| k.kind() == "property_identifier")
            })
        {
            let parent = named(decl).find(|n| n.kind() == "extends_type_clause");
            if let Some(ext) = parent {
                if ext.named_child_count() == 1 {
                    if let Some(base) = ext
                        .child_by_field_name("type")
                        .filter(|n| n.kind() == "type_identifier")
                    {
                        let mut declared: Vec<_> = named(body)
                            .filter_map(|v| v.child_by_field_name("name"))
                            .map(|v| text(v, s).to_owned())
                            .collect();
                        declared.sort_unstable();
                        interface_links.push((key, text(base, s), declared));
                    }
                }
            } else {
                interface_roots.insert(key);
            }
        }
        if !owner.fields.is_empty()
            || !owner.methods.is_empty()
            || parent.is_some()
            || interface_links
                .last()
                .is_some_and(|(child, _, _)| *child == key)
        {
            chain::collect(decl, body, key, s, &mut owner);
            facts.owners.insert(key.into(), owner);
        }
    }
    if js {
        return facts;
    }
    for (child, base, slots) in interface_links {
        if interface_roots.contains(base)
            && facts.owners.get(base).is_some_and(|p| !p.fields.is_empty())
        {
            if let Some(row) = facts.owners.get_mut(child) {
                row.interface = Some((base.to_owned(), slots));
            }
        }
    }
    let inherits = !links.is_empty() && !roots.is_empty();
    if !inherits && !facts.owners.values().any(|v| !v.methods.is_empty()) {
        return facts;
    }
    let Some(blocked) = inheritance_vetoes(root, s, !inherits) else {
        facts.unknown_writes = true;
        return facts;
    };
    // Store only the direct link and local shadow set. An exported
    // method table can be large and shared by many different subclasses.
    for (name, parent, shadowed) in links {
        if roots.contains(parent) && !blocked.contains(parent) && !blocked.contains(name) {
            if let Some(derived) = facts.owners.get_mut(name) {
                let mut slots: Vec<String> = shadowed.into_iter().map(str::to_owned).collect();
                slots.sort_unstable();
                derived.inherited = Some((parent.into(), slots));
            }
        }
    }
    facts.writes = blocked.into_iter().map(str::to_owned).collect();
    facts.writes.sort_unstable();
    facts
}

fn property(key: Node<'_>) -> Option<(Node<'_>, Node<'_>)> {
    match key.kind() {
        "shorthand_property_identifier_pattern" => Some((key, key)),
        "pair_pattern" => {
            let k = key.child_by_field_name("key")?;
            let v = key.child_by_field_name("value")?;
            (k.kind() == "property_identifier" && v.kind() == "identifier").then_some((k, v))
        }
        _ => None,
    }
}
struct Parameter<'t> {
    ty: TypeRef,
    line: u32,
    binding: Node<'t>,
    parent: Option<Node<'t>>,
    field: Option<Node<'t>>,
}

// On a typed context we can keep a conditional lead via a readonly
// field if the only other writes set different, literal fields. A
// mutation below a slot, a dynamic key or a change to the object itself
// still blocks the whole receiver. This is never a graph proof.
fn context_write<'a>(id: Node<'_>, s: &'a str) -> Option<&'a str> {
    let access = id.parent()?;
    let parent = access.parent()?;
    if access.kind() != "member_expression"
        || access.child_by_field_name("object")? != id
        || has(access, &["optional_chain", "?."])
        || parent.kind() != "assignment_expression"
        || parent.child_by_field_name("left")? != access
    {
        return None;
    }
    let key = access.child_by_field_name("property")?;
    let name = text(key, s);
    (key.kind() == "property_identifier"
        && !matches!(name, "__proto__" | "prototype" | "constructor"))
    .then_some(name)
}

// Reject rebindings, direct property writes and a shadowing declaration
// even in a nested callback. Calls through aliases remain outside scope.
fn safe_read(id: Node<'_>, s: &str) -> bool {
    let mut value = id;
    while let Some(parent) = value.parent() {
        match parent.kind() {
            "arguments" => {
                return parent
                    .parent()
                    .and_then(|p| p.child_by_field_name("function"))
                    .is_some_and(|f| {
                        !matches!(
                            text(f, s),
                            "Object.assign"
                                | "Object.defineProperty"
                                | "Object.defineProperties"
                                | "Reflect.set"
                                | "Reflect.defineProperty"
                                | "Reflect.deleteProperty"
                                | "Object.setPrototypeOf"
                        )
                    })
            }
            "variable_declarator"
                if value == id && parent.child_by_field_name("value") == Some(id) =>
            {
                return parent
                    .child_by_field_name("name")
                    .is_some_and(|p| p.kind() == "object_pattern")
            }
            "member_expression" if parent.child_by_field_name("object") == Some(value) => {
                value = parent
            }
            _ if value == id => return false,
            "update_expression"
            | "for_in_statement"
            | "object_pattern"
            | "array_pattern"
            | "pair_pattern"
            | "parenthesized_expression"
            | "as_expression"
            | "non_null_expression"
            | "type_assertion"
            | "satisfies_expression"
            | "subscript_expression" => return false,
            "assignment_expression" | "augmented_assignment_expression" => {
                return parent.child_by_field_name("left") != Some(value)
            }
            "unary_expression" => return !has(parent, &["delete"]),
            _ => return true,
        }
    }
    false
}

// Copying the context into a fresh object argument does not rebind
// a field already read by const destructuring. The copy is shallow:
// the field remains conditional and we do not follow any copy or alias.
fn context_argument(id: Node<'_>) -> bool {
    let Some(spread) = id.parent().filter(|p| p.kind() == "spread_element") else {
        return false;
    };
    let Some(object) = spread.parent().filter(|p| p.kind() == "object") else {
        return false;
    };
    object
        .parent()
        .filter(|a| a.kind() == "arguments")
        .and_then(|a| a.parent())
        .is_some_and(|c| {
            c.kind() == "call_expression"
                && c.child_by_field_name("function")
                    .is_some_and(|f| f.kind() == "identifier")
                && !has(c, &["optional_chain", "?."])
        })
}

fn parameters<'t>(function: Node<'t>, s: &str, names: &Names<'_>) -> Vec<Parameter<'t>> {
    let mut params = Vec::new();
    let Some(args) = function.child_by_field_name("parameters") else {
        return params;
    };
    let Some(body) = function.child_by_field_name("body") else {
        return params;
    };
    if args.named_child_count() > 32 {
        return params;
    }
    for arg in named(args)
        .filter(|a| a.kind() == "required_parameter" && a.child_by_field_name("value").is_none())
    {
        let (Some(pattern), Some(t)) = (arg.child_by_field_name("pattern"), annotation(arg)) else {
            continue;
        };
        let Some(Some(ty)) = names.get(text(t, s)) else {
            continue;
        };
        let mut parent = None;
        let mut patterns = Vec::new();
        match pattern.kind() {
            "identifier" => {
                params.push(Parameter {
                    ty: ty.clone(),
                    line: line(t),
                    binding: pattern,
                    parent: None,
                    field: None,
                });
                parent = Some(pattern);
                for v in named(body)
                    .filter(|n| n.kind() == "lexical_declaration" && has(*n, &["const"]))
                    .flat_map(named)
                {
                    if v.child_by_field_name("type").is_some() {
                        continue;
                    }
                    if v.child_by_field_name("value").is_some_and(|id| {
                        id.kind() == "identifier" && text(id, s) == text(pattern, s)
                    }) {
                        if let Some(obj) = v
                            .child_by_field_name("name")
                            .filter(|n| n.kind() == "object_pattern")
                        {
                            patterns.push(obj);
                        }
                    }
                }
            }
            "object_pattern" => patterns.push(pattern),
            _ => continue,
        }
        for (key, binding) in patterns.into_iter().flat_map(named).filter_map(property) {
            params.push(Parameter {
                ty: ty.clone(),
                line: line(t),
                binding,
                parent,
                field: Some(key),
            });
        }
    }
    params
}

// Accept a single plain property on a typed parameter. The owner and its
// readonly declaration are checked against the current generation in type_hint.
// Do not compose another projection on an already destructured receiver.
fn receiver_site<'t>(
    id: Node<'t>,
    field: Option<Node<'t>>,
) -> Option<(Node<'t>, Option<Node<'t>>)> {
    if let Some(method) = receiver_method(id) {
        return Some((method, field));
    }
    let member = id.parent()?;
    if field.is_some()
        || member.kind() != "member_expression"
        || member.child_by_field_name("object") != Some(id)
        || has(member, &["optional_chain", "?."])
    {
        return None;
    }
    let key = member.child_by_field_name("property")?;
    (key.kind() == "property_identifier").then_some((receiver_method(member)?, Some(key)))
}

fn annotate(
    function: Node<'_>,
    s: &str,
    names: &Names<'_>,
    sites: &mut chain::Sites,
    budget: &mut usize,
) {
    let Some(body) = function.child_by_field_name("body") else {
        return;
    };
    if function.descendant_count() > 15000
        || function.child_by_field_name("type_parameters").is_some()
    {
        return;
    }
    let params = parameters(function, s, names);
    if params.is_empty() || params.len() > 64 {
        return;
    }
    let mut reads: HashMap<&str, Vec<Node<'_>>> = HashMap::new();
    let mut pending = vec![function];
    while let Some(n) = pending.pop() {
        if *budget == 0 {
            return;
        }
        *budget -= 1;
        match n.kind() {
            "class"
            | "class_declaration"
            | "with_statement"
            | "internal_module"
            | "type_alias_declaration"
            | "interface_declaration"
            | "type_parameter" => return,
            "identifier" | "shorthand_property_identifier_pattern" => {
                let id = text(n, s);
                if id == "eval" {
                    return;
                }
                reads.entry(id).or_default().push(n);
            }
            _ => (),
        }
        pending.extend(named(n));
    }
    for p in params {
        let Some(occurrences) = reads.get(text(p.binding, s)) else {
            continue;
        };
        let mut writes = HashSet::new();
        if ![Some(p.binding), p.parent].into_iter().flatten().all(|v| {
            reads.get(text(v, s)).is_some_and(|r| {
                r.iter().all(|&n| {
                    if n == v
                        || safe_read(n, s)
                        || (p.parent == Some(v)
                            && n.start_byte() > p.binding.end_byte()
                            && context_argument(n))
                    {
                        return true;
                    }
                    if p.field.is_none() || p.parent == Some(v) {
                        if let Some(key) = context_write(n, s) {
                            writes.insert(key);
                            return true;
                        }
                    }
                    false
                })
            })
        }) {
            continue;
        }
        for &id in occurrences {
            if id.start_byte() < body.start_byte() || id.start_byte() < p.binding.end_byte() {
                continue;
            }
            let Some((token, field)) = receiver_site(id, p.field) else {
                continue;
            };
            if !writes.is_empty() && field.is_none_or(|f| writes.contains(text(f, s))) {
                continue;
            }
            let Some(pos) = token_position(token, s.as_bytes()) else {
                continue;
            };
            let use_site = Use {
                via: vec![],
                ty: p.ty.clone(),
                parameter: p.line,
                injected: None,
                assigned: None,
                field: field.map(|k| (text(k, s).into(), line(k))),
            };
            if let Ok(raw) = serde_json::to_string(&use_site) {
                sites.direct.insert(pos, raw);
                sites.extend(token, s, use_site);
            }
        }
    }
}

// Constructor parameter properties provide a field declaration and an
// annotation. They say nothing about a container's runtime provider.
// Only describe direct calls, and abandon a field on writes and escapes.
fn injected(class: Node<'_>, s: &str, names: &Names<'_>, sites: &mut chain::Sites) -> Option<()> {
    let body = class.child_by_field_name("body")?;
    if class.child_by_field_name("type_parameters").is_some()
        || class.descendant_count() > 32 * 1024
        || named(class).any(|heritage| {
            heritage.kind() == "class_heritage"
                && named(heritage).any(|v| v.kind() == "extends_clause")
        })
    {
        return None;
    }
    let mut fields = HashMap::new();
    let mut blocked = HashSet::new();
    let mut seen = false;
    for item in named(body) {
        let id = item.child_by_field_name("name")?;
        if id.kind() != "property_identifier" {
            return None;
        }
        let key = text(id, s);
        if key != "constructor" {
            blocked.insert(key);
            continue;
        }
        if seen || item.kind() != "method_definition" || has(item, &["static", "decorator"]) {
            return None;
        }
        seen = true;
        for p in named(item.child_by_field_name("parameters")?) {
            if p.kind() != "required_parameter"
                || !has(p, &["readonly"])
                || has(p, &["override_modifier", "decorator", "?"])
                || p.child_by_field_name("value").is_some()
            {
                continue;
            }
            let Some(binding) = p
                .child_by_field_name("pattern")
                .filter(|v| v.kind() == "identifier")
            else {
                continue;
            };
            let name = text(binding, s);
            let Some(ty) = annotation(p) else {
                continue;
            };
            if let Some(Some(owner)) = names.get(text(ty, s)) {
                if fields.insert(name, (owner, line(ty))).is_some() {
                    blocked.insert(name);
                }
            }
        }
    }
    if fields.is_empty() {
        return None;
    }
    let mut pending = vec![body];
    let mut reads = Vec::new();
    while let Some(n) = pending.pop() {
        pending.extend(named(n));
        match n.kind() {
            "class" | "class_declaration" | "with_statement" | "class_static_block" => return None,
            "identifier" if text(n, s) == "eval" => return None,
            "this" => {
                let m = n.parent()?;
                if m.kind() != "member_expression" || m.child_by_field_name("object")? != n {
                    return None;
                }
                let slot = text(m.child_by_field_name("property")?, s);
                let Some(&(ty, at)) = fields.get(slot) else {
                    continue;
                };
                let Some(token) = receiver_method(m).filter(|_| !has(m, &["optional_chain", "?."]))
                else {
                    blocked.insert(slot);
                    continue;
                };
                let Some(owner) = super::enclosing_method(m) else {
                    continue;
                };
                if owner.parent() != Some(body)
                    || has(owner, &["static"])
                    || named(owner.child_by_field_name("parameters")?).any(|p| {
                        p.child_by_field_name("pattern")
                            .is_some_and(|n| text(n, s) == "this")
                    })
                {
                    continue;
                }
                reads.push((slot, ty, at, token));
            }
            _ => (),
        }
    }
    for (slot, ty, at, token) in reads {
        if blocked.contains(slot) {
            continue;
        }
        let site = Use {
            via: vec![],
            ty: ty.clone(),
            parameter: at,
            field: None,
            injected: Some(slot.to_owned()),
            assigned: None,
        };
        let (Some(key), Ok(raw)) = (
            token_position(token, s.as_bytes()),
            serde_json::to_string(&site),
        ) else {
            continue;
        };
        sites.direct.insert(key, raw);
        sites.extend(token, s, site);
    }
    Some(())
}

impl File {
    /// Reuse the exact exported class identity for lexical super and
    /// for immediate construction. Neither implies a virtual dispatch rule.
    pub(super) fn inspect_js_classes(
        &mut self,
        root: Node<'_>,
        path: &str,
        s: &str,
        nodes: &[CodeNode],
    ) {
        if let Some(calls) = common_new::sites(root, path, s) {
            self.declarations.overrides.super_used |= !calls.is_empty();
            self.declarations.overrides.used |= !calls.is_empty();
            self.immediate_news = calls;
        }
        if !s.contains("class")
            || !s.contains("export")
            || s.len() > 256 * 1024
            || s.contains("\\u")
            || s.contains("\\x")
            || root.descendant_count() > 60_000
        {
            return;
        }
        if self.declarations.exports.empty() {
            if let Some(facts) =
                common_super::collect(root, path, s, nodes, &mut self.required_supers)
            {
                self.declarations.typed = facts;
                self.declarations.overrides.super_used |= !self.required_supers.is_empty();
                self.declarations.overrides.used |= self.declarations.overrides.super_used;
            }
            return;
        }
        let mut facts = owners(root, s, nodes, &names(root, path, s), true);
        self.declarations.overrides.local_base = imported_super::collect(
            root,
            path,
            s,
            &mut facts,
            &mut self.imported_supers,
            Some(&self.declarations.exports),
        );
        facts
            .owners
            .retain(|_, o| o.super_export.is_some() && !o.methods.is_empty());
        self.declarations.typed = facts;
        self.declarations.overrides.used |= !self.imported_supers.is_empty();
    }

    pub(super) fn inspect_types(
        &mut self,
        root: Node<'_>,
        path: &str,
        s: &str,
        nodes: &[CodeNode],
    ) {
        if s.len() > 256 * 1024
            || !(s.contains(':')
                || s.contains("class")
                || s.contains("new")
                || s.contains("import") && s.contains(')'))
            || s.contains("\\u")
        {
            return;
        }
        let names = names(root, path, s);
        if names.is_empty() {
            return;
        }
        construction::collect(
            root,
            s,
            &names,
            &mut self.named_constructions,
            &mut self.returned,
        );
        self.declarations.overrides.used |=
            !self.named_constructions.is_empty() || !self.returned.is_empty();
        self.declarations.typed = owners(root, s, nodes, &names, false);
        result::exports(root, s, &names, &mut self.declarations.typed);
        let _ = imported_super::collect(
            root,
            path,
            s,
            &mut self.declarations.typed,
            &mut self.imported_supers,
            None,
        );
        self.declarations.overrides.used |= !self.imported_supers.is_empty();
        if s.contains("this") && s.contains("constructor") {
            let before = self.typed.direct.len();
            for stmt in named(root) {
                let cls = stmt.child_by_field_name("declaration").unwrap_or(stmt);
                if cls.kind() == "class_declaration" {
                    if s.contains("readonly") {
                        injected(cls, s, &names, &mut self.typed);
                    }
                    declared::collect(cls, s, &names, &mut self.typed);
                }
            }
            self.declarations.overrides.used |= self.typed.direct.len() > before;
        }
        self.typed.lexical(root, s, &self.declarations.typed.owners);
        self.declarations.overrides.used |= !self.typed.chains.is_empty();
        // A closure may capture an outer parameter. Never resolve a new
        // annotation without checking every enclosing type scope.
        let mut pending = vec![root];
        let mut budget = 64 * 1024;
        while let Some(n) = pending.pop() {
            if budget == 0 {
                return;
            }
            match n.kind() {
                "method_definition"
                | "function_declaration"
                | "function_expression"
                | "arrow_function" => {
                    annotate(n, s, &names, &mut self.typed, &mut budget);
                    self.declarations.overrides.used |= !self.typed.chains.is_empty();
                    continue;
                }
                "class" | "class_declaration"
                    if n.child_by_field_name("type_parameters").is_some() =>
                {
                    continue
                }
                "internal_module"
                | "namespace_declaration"
                | "statement_block"
                | "module"
                | "ambient_declaration" => continue,
                _ => (),
            }
            pending.extend(named(n));
        }
    }
}
#[derive(Default)]
pub(super) struct Modules {
    root_package: bool,
    owners: HashMap<String, Facts>,
    // Only unambiguous TS extensionless aliases, including directory indexes.
    paths: HashMap<String, String>,
}

pub(super) fn unique_path(paths: &HashSet<String>, file: &str, stem: &str) -> bool {
    [
        ".ts",
        ".tsx",
        ".js",
        ".jsx",
        ".d.ts",
        ".mjs",
        ".cjs",
        ".mts",
        ".cts",
        "/index.ts",
        "/index.tsx",
        "/index.js",
        "/index.jsx",
        "/index.d.ts",
        "/package.json",
    ]
    .into_iter()
    .all(|suffix| {
        let candidate = format!("{stem}{suffix}");
        candidate == file || !paths.contains(&candidate)
    })
}

impl Targets {
    pub(super) fn prepare_types(&mut self, paths: &HashSet<String>) {
        self.typed.root_package = paths.contains("package.json");
        for (file, d) in &mut self.declarations {
            if d.typed.empty() {
                continue;
            }
            if super::javascript(file) {
                // Explicit JS imports never populate TS extensionless aliases.
                if file
                    .rsplit_once('.')
                    .is_some_and(|(stem, _)| unique_path(paths, file, stem))
                {
                    self.typed
                        .owners
                        .insert(file.clone(), std::mem::take(&mut d.typed));
                }
                continue;
            }
            let Some(stem) = file
                .strip_suffix(".ts")
                .or_else(|| file.strip_suffix(".tsx"))
            else {
                continue;
            };
            self.typed
                .owners
                .insert(file.clone(), std::mem::take(&mut d.typed));
            for alias in [Some(stem), stem.strip_suffix("/index")]
                .into_iter()
                .flatten()
            {
                if unique_path(paths, file, alias) {
                    self.typed.paths.insert(alias.into(), file.clone());
                }
            }
        }
    }
    fn declared_file<'a>(&'a self, caller: &str, ty: &TypeRef) -> Option<(&'a str, &'a Facts)> {
        let path = match ty.module.as_deref() {
            None => caller,
            Some(file) if file.ends_with(".ts") || file.ends_with(".tsx") => file,
            Some(file) if file.ends_with(".js") => {
                let stem = file.strip_suffix(".js")?;
                let path = self.typed.paths.get(stem)?;
                if path
                    .strip_suffix(".ts")
                    .or_else(|| path.strip_suffix(".tsx"))
                    != Some(stem)
                {
                    return None;
                }
                path
            }
            Some(dir) if dir.ends_with('/') => {
                let stem = dir.strip_suffix('/')?;
                let chosen = self.typed.paths.get(stem)?;
                if chosen
                    .strip_suffix(".ts")
                    .or_else(|| chosen.strip_suffix(".tsx"))
                    != Some(stem)
                {
                    return None;
                }
                let folder = stem.strip_suffix("/index").unwrap_or("");
                if (!folder.is_empty() && !self.typed.paths.contains_key(folder))
                    || (folder.is_empty() && self.typed.root_package)
                {
                    return None;
                }
                chosen
            }
            Some(stem) => self.typed.paths.get(stem)?,
        };
        let (file, facts) = self.typed.owners.get_key_value(path)?;
        Some((file, facts))
    }

    fn declared_type<'a>(&'a self, caller: &str, ty: &TypeRef) -> Option<(&'a str, &'a Owner)> {
        let (file, facts) = self.declared_file(caller, ty)?;
        let owner = facts.owners.get(&ty.name)?;
        (!owner.super_only && (ty.module.is_none() || owner.exported)).then_some((file, owner))
    }

    // Never supplies a target to the resolver. Label a previously selected
    // heuristic occurrence only if the chain ends at this exact method ID.
    pub(in crate::indexer) fn type_hint(
        &self,
        path: &str,
        raw: &str,
        target: &CodeNode,
    ) -> Option<String> {
        if target.kind != NodeKind::Method {
            return None;
        }
        let use_site: Use = serde_json::from_str(raw).ok()?;
        let (file, owner) = self.declared_type(path, &use_site.ty)?;
        let mut label = format!("{} at {file}:{}", use_site.ty.name, owner.line);
        if let Some(i) = use_site.ty.import {
            label.push_str(&format!(" (caller import L{i})"));
        }
        let (target_file, receiver, field) = if let Some((key, destructure)) = use_site.field {
            let (ty, at) = if let Some(field) = owner.fields.get(&key) {
                field
            } else {
                let (base, slots) = owner.interface.as_ref()?;
                if slots.binary_search(&key).is_ok() {
                    return None;
                }
                let ancestor = self.typed.owners.get(file)?.owners.get(base)?;
                label.push_str(&format!(" extends {base} at {file}:{}", ancestor.line));
                ancestor.fields.get(&key)?
            };
            let (leaf, direct) = self.declared_type(file, ty)?;
            label.push_str(&format!(
                ", caller L{destructure} reads {key} at {file}:{at} as {} at {leaf}:{}",
                ty.name, direct.line
            ));
            if let Some(i) = ty.import {
                label.push_str(&format!(" (field import L{i})"));
            }
            (leaf, direct, Some((file.to_owned(), *at)))
        } else if let Some(name) = use_site.injected {
            label = if let Some(at) = use_site.assigned {
                if self.overrides.mutated(file, &target.name, false) {
                    return None;
                }
                format!(
                    "this.{name} at {path}:{} as {label}, constructor assignment L{at}",
                    use_site.parameter
                )
            } else {
                format!(
                    "readonly this.{name} at {path}:{} as {label}",
                    use_site.parameter
                )
            };
            (file, owner, Some((path.to_owned(), use_site.parameter)))
        } else {
            (file, owner, None)
        };
        if target_file != target.file_path {
            return None;
        }
        if receiver.methods.get(&target.name) != Some(&target.id) {
            let (base, slots) = receiver.inherited.as_ref()?;
            let facts = self.typed.owners.get(target_file)?;
            let parent = facts.owners.get(base)?;
            if slots.binary_search(&target.name).is_ok()
                || facts.writes.binary_search(&target.name).is_ok()
                || parent.methods.get(&target.name)? != &target.id
            {
                return None;
            }
            label.push_str(&format!(" extends {base} at {target_file}:{}", parent.line));
        }
        let origin = if use_site.via.is_empty() {
            Origin::Annotation
        } else {
            if receiver.methods.get(&target.name) != Some(&target.id)
                || !receiver.fluent.contains_key(&target.name)
                || self.overrides.result_mutated(target_file, &target.name)
            {
                return None;
            }
            let mut via = Vec::new();
            for (method, call_position) in use_site.via {
                let trail = receiver.fluent.get(&method)?.as_ref()?;
                if self.overrides.result_mutated(target_file, &method) {
                    return None;
                }
                label.push_str(&format!(
                    ", via {method}@{call_position} (return L{}",
                    trail.line
                ));
                if let Some((h, at)) = &trail.helper {
                    if self.overrides.result_mutated(target_file, h) {
                        return None;
                    }
                    label.push_str(&format!(", {h} L{at}"));
                }
                label.push(')');
                via.push(Step {
                    method,
                    call_position,
                    return_line: trail.line,
                    helper: trail.helper.clone(),
                });
            }
            Origin::Chain(via)
        };
        serde_json::to_string(&Hint {
            origin,
            assigned: use_site.assigned,
            line: use_site.parameter,
            binding: label,
            field,
        })
        .ok()
    }
}
