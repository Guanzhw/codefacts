//! Bind lexical this, an unshadowed const constructed from a class,
//! or a named import's function or static method. Require the class's own declaration.
//! Runtime replacements outside the indexed binding remain possible.
mod bare;
mod common_class;
mod common_keys;
mod constructors;
mod data_property;
pub(crate) mod esm;
mod factory;
mod fields;
mod forwarding;
mod functions;
mod lexical;
pub(super) use lexical::generator_separators;
mod literal;
mod local_arguments;
pub(crate) mod module_sites;
mod mutations;
mod overrides;
mod private_methods;
pub(super) mod private_names;
mod prototype;
mod records;
pub(super) mod registration;
pub(crate) use registration::test_path;
mod super_calls;
mod symbol_keys;
pub(crate) mod typed;
use crate::types::{CodeEdge, CodeNode, EdgeKind, Language, NodeKind};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use tree_sitter::{Node, Tree};

fn javascript(path: &str) -> bool {
    path.ends_with(".js") || path.ends_with(".mjs")
}

pub(crate) fn tracks_bindings(path: &str) -> bool {
    supported(path) || path.ends_with(".cjs") || path.ends_with(".jsx")
}

pub(super) fn supported(path: &str) -> bool {
    javascript(path) || path.ends_with(".ts") || path.ends_with(".tsx")
}

#[derive(Default)]
pub(super) struct File {
    fields: HashMap<String, fields::Site>,
    named_constructions: HashMap<String, String>,
    returned: HashMap<String, String>,
    supers: HashMap<String, String>,
    imported_supers: HashMap<String, String>,
    required_supers: HashMap<String, String>,
    immediate_news: HashMap<String, String>,
    module_calls: HashMap<String, String>,
    targets: HashMap<String, String>,
    own_arrows: HashSet<String>,
    lexical: HashMap<String, lexical::Site>,
    // Class expressions have a home body but no stable declaration name.
    // Keep their review tokens out of record, symbol and private recovery.
    expression_sites: HashMap<String, (String, u32)>,
    typed: typed::chain::Sites,
    arguments: HashMap<String, local_arguments::Site>,
    symbols: symbol_keys::Calls,
    common_keys: Option<String>,
    factory_sites: HashMap<String, String>,
    cjs_sites: common_class::Sites,
    event_target: bool,
    record_fields: Option<String>,
    imported: HashMap<String, String>,
    constructed: HashMap<String, String>,
    static_calls: HashMap<String, (String, String)>,
    functions: HashMap<String, Option<String>>,
    defaults: HashMap<String, &'static str>,
    local_functions: HashMap<String, String>,
    package_imports: HashSet<String>,
    destructured: HashMap<String, String>,
    // A shadow only affects tokens in its scope. For an oversized line
    // without a column, fall back to vetoing that whole line.
    hidden: HashMap<String, HashSet<String>>,
    pub declarations: Declarations,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Instance {
    module: String,
    class: String,
    export: String,
}

// Only declarations implemented directly in the exporting file.
// Reuse its proof on rebind without having to reopen an unchanged file.
#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Declarations {
    #[serde(default, skip_serializing_if = "constructors::Facts::empty")]
    pub(in crate::indexer) constructors: constructors::Facts,
    #[serde(default, skip_serializing_if = "esm::Exports::empty")]
    pub(super) exports: esm::Exports,
    #[serde(default, skip_serializing_if = "prototype::Facts::empty")]
    pub(super) prototype: prototype::Facts,
    #[serde(default, skip_serializing_if = "typed::Facts::empty")]
    pub(super) typed: typed::Facts,
    methods: HashMap<String, String>,
    #[serde(default)]
    statics: HashMap<String, (String, String)>,
    // Named class exports are distinct from their static methods. A constant
    // instance export borrows the class declaration only during rebinding.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    instances: HashMap<String, (String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) instance: Option<Instance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) keys: Option<symbol_keys::Exports>,
    #[serde(default, skip_serializing_if = "common_keys::Facts::empty")]
    pub(super) common: common_keys::Facts,
    #[serde(default, skip_serializing_if = "fields::Facts::empty")]
    pub(super) fields: fields::Facts,
    #[serde(default, skip_serializing_if = "overrides::Overrides::empty")]
    pub(super) overrides: overrides::Overrides,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    functions: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    required: HashMap<String, String>,
    // Local spelling, declaration ID and CommonJS (as opposed to ESM).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default_function: Option<(String, String, bool)>,
    #[serde(default)]
    pub(super) reexports: bool,
    // An explicit name-preserving re-export needs a matching leaf.
    // Exports of replaceable method slots are always review leads.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    forwarded: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    exported_methods: HashMap<String, String>,
    // Local spelling -> imported spelling. Persist even when the exporter
    // is missing so incremental rebind can find the source-spelled edges.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    aliases: HashMap<String, String>,
}

#[derive(Default)]
pub(super) struct Targets {
    constructors: constructors::Modules,
    typed: typed::Modules,
    pub(in crate::indexer) shadowed_modules: HashSet<String>,
    prototypes: prototype::Modules,
    pub declarations: HashMap<String, Declarations>,
    factory_veto: HashSet<String>,
    factory_derived: HashSet<String>,
    cjs_veto: HashSet<String>,
    bare_supers: HashSet<String>,
    new_veto: HashSet<String>,
    cjs_uncertain: bool,
    class_uncertain: bool,
    class_veto: HashSet<String>,
    field_veto: bool,
    overrides: overrides::Guards,
    record_veto: records::Vetoes,
}

impl Targets {
    fn module(&self, stem: &str) -> Option<&Declarations> {
        if supported(stem) {
            self.declarations.get(stem)
        } else {
            self.declarations
                .get(&format!("{stem}.ts"))
                .or_else(|| self.declarations.get(&format!("{stem}.tsx")))
        }
    }

    pub(super) fn named_binding(&self, stem: &str) -> &'static str {
        if self.module(stem).is_some_and(|d| d.instance.is_some()) {
            "typescript_imported_instance"
        } else {
            "typescript_imported_static"
        }
    }
    fn function_module(&self, stem: &str) -> Option<&Declarations> {
        self.module(stem).or_else(|| {
            (!supported(stem))
                .then(|| self.declarations.get(&format!("{stem}.js")))
                .flatten()
        })
    }

    pub(super) fn function(&self, stem: &str, name: &str) -> Option<&str> {
        if stem.is_empty() {
            return None;
        }
        self.function_module(stem)?
            .functions
            .get(name)
            .map(String::as_str)
    }

    pub(super) fn changed_aliases(&self, changed: &mut HashSet<String>) {
        // Use the unfiltered importer facts: it need not export anything.
        let aliases: Vec<_> = self
            .declarations
            .values()
            .flat_map(|d| &d.aliases)
            .filter(|(_, export)| changed.contains(*export))
            .map(|(local, _)| local.clone())
            .collect();
        changed.extend(aliases);
    }

    pub fn exclude_ambiguous_modules(
        &mut self,
        paths: &HashSet<String>,
        changed: &mut HashSet<String>,
        reconsider: bool,
    ) {
        self.prepare_constructors(paths, changed, reconsider);
        self.prepare_prototypes();
        self.prepare_types(paths);
        self.declarations.retain(|path, d| {
            if reconsider {
                changed.extend(
                    d.methods
                        .keys()
                        .chain(d.statics.keys())
                        .chain(d.instances.keys())
                        .chain(d.functions.keys())
                        .cloned(),
                );
            }
            let Some(stem) = path
                .strip_suffix(".ts")
                .or_else(|| path.strip_suffix(".tsx"))
                .or_else(|| path.strip_suffix(".js"))
                .or_else(|| path.strip_suffix(".mjs"))
            else {
                return false;
            };
            if d.methods.is_empty()
                && d.statics.is_empty()
                && d.instances.is_empty()
                && d.instance.is_none()
                && d.keys.is_none()
                && d.common.empty()
                && d.fields.empty()
                && d.functions.is_empty()
                && d.default_function.is_none()
                && d.forwarded.is_empty()
                && d.exported_methods.is_empty()
                && !d.reexports
            {
                return false;
            }
            ![
                ".js",
                ".mjs",
                ".jsx",
                ".d.ts",
                ".ts",
                ".tsx",
                "/index.ts",
                "/index.tsx",
                "/index.js",
                "/index.jsx",
            ]
            .iter()
            .any(|ext| {
                // A declaration-only sibling is not an alternate runtime
                // file for an explicit native JavaScript import.
                if *ext == ".d.ts" && javascript(path) {
                    return false;
                }
                let alt = format!("{stem}{ext}");
                *path != alt && paths.contains(&alt)
            })
        });
    }
}

fn relative_module(file: &str, spec: &str) -> Option<String> {
    if !spec.starts_with("./") && !spec.starts_with("../") {
        return None;
    }
    let mut parts: Vec<_> = file.split('/').collect();
    parts.pop();
    for part in spec.split('/') {
        match part {
            "." => (),
            ".." => {
                parts.pop()?;
            }
            "" => return None,
            _ if part.contains(['\\', '?', '#', '%']) => return None,
            _ => parts.push(part),
        }
    }
    let leaf = parts.last_mut()?;
    // Keep explicit .ts/.tsx choices intact. Runtime .js imports and
    // extensionless specifiers may map to a unique TypeScript sibling.
    if spec.ends_with("/..") || spec.ends_with("/.") {
        return None;
    }
    if javascript(file) {
        return javascript(leaf).then(|| parts.join("/"));
    }
    if leaf.ends_with(".mjs") {
        return Some(parts.join("/"));
    }
    if let Some(stem) = leaf.strip_suffix(".js") {
        if supported(stem) {
            return None;
        }
        *leaf = stem;
    } else if leaf.contains('.') && !leaf.ends_with(".ts") && !leaf.ends_with(".tsx") {
        return None;
    }
    if leaf.is_empty() || leaf.ends_with(".d.ts") {
        return None;
    }
    Some(parts.join("/"))
}

// Constructors must refer to a single top-level value import. A second
// binding or any unsupported use of that identifier vetoes the import.
fn imports<'a>(
    root: Node<'_>,
    s: &'a str,
    path: &str,
) -> (HashMap<&'a str, String>, HashSet<&'a str>) {
    let mut modules = HashMap::new();
    let mut external = HashSet::new();
    let mut defaults = HashSet::new();
    for statement in named(root).filter(|n| n.kind() == "import_statement" && !has(*n, &["type"])) {
        let Some(source) = statement.child_by_field_name("source") else {
            continue;
        };
        let spec = text(source, s);
        if spec.len() < 3 {
            continue;
        }
        let spec = &spec[1..spec.len() - 1];
        let Some(clause) = named(statement).find(|n| n.kind() == "import_clause") else {
            continue;
        };
        for part in named(clause) {
            if part.kind() == "identifier" {
                if !defaults.insert(text(part, s)) {
                    return (HashMap::new(), HashSet::new());
                }
                if let Some(stem) = relative_module(path, spec) {
                    modules.insert(text(part, s), stem);
                } else if !spec.starts_with(['.', '/']) {
                    external.insert(text(part, s));
                }
            } else if part.kind() == "named_imports" && !spec.starts_with(['.', '/']) {
                for item in named(part).filter(|n| !has(*n, &["type"])) {
                    if let Some(name) = item
                        .child_by_field_name("alias")
                        .or_else(|| item.child_by_field_name("name"))
                    {
                        external.insert(text(name, s));
                    }
                }
            }
        }
    }
    (modules, external)
}

// Require the const and the invocation in the same lexical block. In
// particular, an inner callback's parameter can hide an outer variable.
fn local_call(call: Node<'_>) -> Option<(usize, Node<'_>, Node<'_>)> {
    let member = call.child_by_field_name("function")?;
    let property = member.child_by_field_name("property")?;
    let variable = member.child_by_field_name("object")?;
    if member.kind() != "member_expression"
        || variable.kind() != "identifier"
        || property.kind() != "property_identifier"
        || member.child_by_field_name("optional_chain").is_some()
        || has(call, &["?.", "optional_chain"])
    {
        return None;
    }
    let mut ancestor = call.parent()?;
    loop {
        match ancestor.kind() {
            "program" | "statement_block" => return Some((ancestor.id(), variable, property)),
            "lexical_declaration"
            | "variable_declarator"
            | "expression_statement"
            | "return_statement"
            | "await_expression"
            | "parenthesized_expression"
            | "arguments"
            | "call_expression" => ancestor = ancestor.parent()?,
            _ => return None,
        }
    }
}

fn event_body<'s>(root: Node<'_>, s: &'s str) -> Option<(usize, &'s str)> {
    let mut classes = named(root)
        .filter_map(|n| {
            if n.kind() == "export_statement" {
                n.child_by_field_name("declaration")
            } else {
                Some(n)
            }
        })
        .filter(|n| matches!(n.kind(), "class_declaration" | "abstract_class_declaration"));
    let class = classes.next()?;
    if classes.next().is_some()
        || class.kind() != "class_declaration"
        || class.parent()?.kind() != "export_statement"
    {
        return None;
    }
    let heritage = named(class).find(|n| n.kind() == "class_heritage")?;
    let clause = named(heritage).find(|n| n.kind() == "extends_clause")?;
    if text(clause.child_by_field_name("value")?, s) != "EventTarget" {
        return None;
    }
    Some((
        class.child_by_field_name("body")?.id(),
        text(class.child_by_field_name("name")?, s),
    ))
}

fn returns_value(method: Node<'_>) -> bool {
    let mut pending = vec![method];
    while let Some(node) = pending.pop() {
        if node.kind() == "return_statement" && named(node).next().is_some() {
            return true;
        }
        pending.extend(named(node));
    }
    false
}

fn named(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..node.named_child_count())
        .filter_map(move |i| node.named_child(i))
        .filter(|n| !n.is_extra())
}

// Tree-sitter finds a Node's parent by descending from the root.
// Keep the parent while scanning identifiers. A single cursor visits
// wide sibling lists linearly. Pushing in source order preserves the
// original right-to-left depth-first scan, including early vetoes.
fn with_parent(root: Node<'_>) -> impl Iterator<Item = (Node<'_>, Option<Node<'_>>)> {
    let mut pending = vec![(root, None)];
    let mut cursor = root.walk();
    std::iter::from_fn(move || {
        let (node, parent) = pending.pop()?;
        if node.named_child_count() != 0 {
            pending.extend(
                node.named_children(&mut cursor)
                    .filter(|n| !n.is_extra())
                    .map(|n| (n, Some(node))),
            );
        }
        Some((node, parent))
    })
}

fn has(node: Node<'_>, kinds: &[&str]) -> bool {
    node.children(&mut node.walk())
        .any(|n| kinds.contains(&n.kind()))
}

fn text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    &source[node.byte_range()]
}

// Ordinary callbacks and object methods rebind this. Arrow callbacks do not.
fn enclosing_method(call: Node<'_>) -> Option<Node<'_>> {
    let mut child = call;
    while let Some(n) = child.parent() {
        match n.kind() {
            "method_definition" => {
                return (n.child_by_field_name("body") == Some(child)
                    && !has(n, &["static"])
                    // An override changes virtual dispatch on this, but
                    // super still starts at the lexical parent's prototype.
                    && (call.kind() == "super" || !has(n, &["override_modifier"]))
                    && !named(n.child_by_field_name("parameters")?).any(|p| has(p, &["this"])))
                .then_some(n);
            }
            "function_expression"
            | "function_declaration"
            | "generator_function"
            | "generator_function_declaration"
            | "class_body"
            | "class"
            | "class_declaration" => return None,
            _ => child = n,
        }
    }
    None
}

// Object.prototype.valueOf returns its receiver. The same instance can
// escape through super.valueOf(), even in a class with no extends clause.
// Exclude that owner only, keeping other classes and normal base calls.
fn exposes_receiver(body: Node<'_>, s: &str) -> bool {
    let source = text(body, s);
    if !source.contains("valueOf") && !source.contains("super") {
        return false;
    }
    let mut todo = vec![body];
    while let Some(n) = todo.pop() {
        if matches!(
            n.kind(),
            "class" | "class_declaration" | "abstract_class_declaration"
        ) {
            continue;
        }
        if matches!(n.kind(), "this" | "super")
            && n.parent().is_some_and(|m| {
                m.child_by_field_name("object") == Some(n)
                    && (m
                        .child_by_field_name("property")
                        .is_some_and(|k| text(k, s) == "valueOf")
                        || n.kind() == "super" && m.kind() == "subscript_expression")
            })
        {
            return true;
        }
        todo.extend(named(n));
    }
    false
}

fn this_property(call: Node<'_>) -> Option<Node<'_>> {
    let member = call.child_by_field_name("function")?;
    let property = member.child_by_field_name("property")?;
    if member.kind() != "member_expression"
        || member.child_by_field_name("object")?.kind() != "this"
        || property.kind() != "property_identifier"
        || member.child_by_field_name("optional_chain").is_some()
        || has(call, &["?.", "optional_chain"])
    {
        return None;
    }
    Some(property)
}

/// The review needs only bare this.member calls, never documented
/// parameters or an inferred receiver from another class.
pub(crate) fn review_this_sites(
    root: Node<'_>,
    s: &str,
    nodes: &[CodeNode],
) -> HashMap<String, String> {
    lexical::inspect(root, s, nodes, false, None)
        .into_iter()
        .filter(|(_, site)| site.doc_line.is_none())
        .map(|(token, site)| (token, site.id))
        .collect()
}

fn this_call(call: Node<'_>) -> Option<(Node<'_>, Node<'_>)> {
    let property = this_property(call)?;
    let body = enclosing_method(call)?.parent()?;
    (body.kind() == "class_body").then_some((body, property))
}

// A narrow, checkable two-hop form: a module containing only one named
// value import and one exported const initialized with new C(). No barrels,
// destructuring, side effects in arguments, wrappers, alias escapes or writes.
fn instance_module(root: Node<'_>, path: &str, s: &str) -> Option<Instance> {
    let mut it = named(root);
    let import = it.next()?;
    let export = it.next()?;
    if it.next().is_some()
        || import.kind() != "import_statement"
        || has(import, &["type"])
        || export.kind() != "export_statement"
        || has(export, &["default"])
    {
        return None;
    }
    let spec = text(import.child_by_field_name("source")?, s);
    let module = relative_module(path, spec.get(1..spec.len().checked_sub(1)?)?)?;
    let clause = named(import).find(|n| n.kind() == "import_clause")?;
    let mut parts = named(clause);
    let list = parts.next()?;
    if list.kind() != "named_imports" || parts.next().is_some() {
        return None;
    }
    let mut names = named(list);
    let member = names.next()?;
    if member.kind() != "import_specifier" || has(member, &["type"]) || names.next().is_some() {
        return None;
    }
    let owner = member.child_by_field_name("name")?;
    let local = member.child_by_field_name("alias").unwrap_or(owner);
    let decl = export.child_by_field_name("declaration")?;
    if decl.kind() != "lexical_declaration" || !has(decl, &["const"]) {
        return None;
    }
    let mut bindings = named(decl);
    let var = bindings.next()?;
    if bindings.next().is_some()
        || var.kind() != "variable_declarator"
        || var.child_by_field_name("type").is_some()
    {
        return None;
    }
    let name = var.child_by_field_name("name")?;
    let new = var.child_by_field_name("value")?;
    let ctor = new.child_by_field_name("constructor")?;
    if new.kind() != "new_expression"
        || ctor.kind() != "identifier"
        || owner.kind() != "identifier"
        || name.kind() != "identifier"
        || text(ctor, s) != text(local, s)
        || text(ctor, s) == text(name, s)
        || named(new.child_by_field_name("arguments")?)
            .next()
            .is_some()
    {
        return None;
    }
    Some(Instance {
        module,
        class: text(owner, s).into(),
        export: text(name, s).into(),
    })
}

// A named class import is a value binding only if every use in the file
// is a direct method call on that binding. Reject even a potential shadow,
// escape, or write through that identifier. Static and instance members
// use separate proofs, so a factory object with the same API is unrelated.
fn named_receiver_calls(root: Node<'_>, path: &str, s: &str) -> HashMap<String, (String, String)> {
    let mut imports = HashMap::new();
    for stmt in named(root).filter(|n| n.kind() == "import_statement" && !has(*n, &["type"])) {
        let Some(source) = stmt.child_by_field_name("source") else {
            continue;
        };
        let spec = text(source, s);
        if spec.len() < 3 {
            continue;
        }
        let Some(module) = relative_module(path, &spec[1..spec.len() - 1]) else {
            continue;
        };
        let Some(clause) = named(stmt).find(|n| n.kind() == "import_clause") else {
            continue;
        };
        for specifier in named(clause)
            .filter(|n| n.kind() == "named_imports")
            .flat_map(named)
        {
            if has(specifier, &["type"]) {
                continue;
            }
            let Some(name) = specifier
                .child_by_field_name("name")
                .filter(|n| n.kind() == "identifier")
            else {
                continue;
            };
            let local = specifier.child_by_field_name("alias").unwrap_or(name);
            if imports
                .insert(text(local, s), (local, module.clone(), text(name, s)))
                .is_some()
            {
                return HashMap::new();
            }
        }
    }
    if imports.is_empty() {
        return HashMap::new();
    }
    let mut calls = Vec::new();
    let mut pending = vec![root];
    while let Some(n) = pending.pop() {
        pending.extend(named(n));
        if !matches!(
            n.kind(),
            "identifier"
                | "type_identifier"
                | "shorthand_property_identifier"
                | "shorthand_property_identifier_pattern"
        ) {
            continue;
        }
        let key = text(n, s);
        if key == "eval" || key.contains('\\') {
            return HashMap::new();
        }
        let Some((decl, _, _)) = imports.get(key) else {
            continue;
        };
        if *decl == n {
            continue;
        }
        if let Some(token) = receiver_method(n) {
            calls.push((key, token));
        } else {
            imports.remove(key);
        }
    }
    calls
        .into_iter()
        .filter_map(|(key, token)| {
            let (_, module, owner) = imports.get(key)?;
            Some((
                super::extractor::token_position(token, s.as_bytes())?,
                (module.clone(), owner.to_string()),
            ))
        })
        .collect()
}

fn receiver_method(n: Node<'_>) -> Option<Node<'_>> {
    let member = n.parent()?;
    let call = member.parent()?;
    let property = member.child_by_field_name("property")?;
    (member.kind() == "member_expression"
        && member.child_by_field_name("object") == Some(n)
        && member.child_by_field_name("optional_chain").is_none()
        && property.kind() == "property_identifier"
        && call.kind() == "call_expression"
        && call.child_by_field_name("function") == Some(member)
        && !has(call, &["?.", "optional_chain"]))
    .then_some(property)
}

// Permit a captured constructor result only in a closed lexical context.
// Each occurrence must be the initializer or an ordinary property read.
// No parameter shadow, alias, destructuring, or write to the binding.
fn own_instance_uses<'a>(root: Node<'a>, s: &str, owner: Node<'a>) -> Option<Vec<Node<'a>>> {
    let mut declarations = HashMap::new();
    let mut touched = HashSet::new();
    let mut calls = Vec::new();
    let mut pending = vec![root];
    while let Some(n) = pending.pop() {
        pending.extend(named(n));
        if n.kind() == "type_identifier"
            && n != owner
            && text(n, s) == text(owner, s)
            && n.parent().is_some_and(|p| {
                matches!(
                    p.kind(),
                    "class" | "class_declaration" | "abstract_class_declaration"
                )
            })
        {
            return None;
        }
        if !matches!(
            n.kind(),
            "identifier"
                | "shorthand_property_identifier"
                | "shorthand_property_identifier_pattern"
        ) {
            continue;
        }
        let name = text(n, s);
        let Some(parent) = n.parent() else {
            continue;
        };
        if name == text(owner, s) && n != owner && parent.kind() != "new_expression" {
            return None;
        }
        if parent.kind() == "variable_declarator"
            && parent.child_by_field_name("name") == Some(n)
            && parent
                .parent()
                .is_some_and(|p| p.kind() == "lexical_declaration" && has(p, &["const"]))
            && parent.child_by_field_name("value").is_some_and(|v| {
                v.kind() == "new_expression"
                    && v.child_by_field_name("constructor")
                        .is_some_and(|c| c.kind() == "identifier" && text(c, s) == text(owner, s))
            })
        {
            if let Some(scope) = parent
                .parent()
                .and_then(|stmt| stmt.parent())
                .filter(|p| matches!(p.kind(), "program" | "statement_block"))
            {
                if declarations
                    .insert(name, (scope, parent.end_byte()))
                    .is_some()
                {
                    touched.insert(name);
                }
                continue;
            }
        }
        if parent.kind() != "member_expression" || parent.child_by_field_name("object") != Some(n) {
            touched.insert(name);
        } else if let Some(token) = receiver_method(n) {
            calls.push((name, token));
        }
    }
    Some(
        calls
            .into_iter()
            .filter_map(|(name, token)| {
                let (scope, end) = declarations.get(name)?;
                (!touched.contains(name)
                    && token.start_byte() > *end
                    && token.end_byte() <= scope.end_byte())
                .then_some(token)
            })
            .collect(),
    )
}

// Separate top-level function bodies can reuse the same spelling for a
// local const. Require a direct call in the declaring body, no escaped
// instance or shadow, and the original, unaliased module constructor.
// This evidence is local only, even if a descriptor blocks another key.
fn function_instances<'a>(
    root: Node<'a>,
    owner: Node<'a>,
    body: Node<'a>,
    s: &str,
) -> Vec<Node<'a>> {
    // A constructor or field initializer can publish an instance before
    // the first call. Methods outside initialization have a separate this.
    for member in named(body) {
        if member.kind() == "method_definition"
            && member
                .child_by_field_name("name")
                .is_some_and(|k| text(k, s) != "constructor")
        {
            continue;
        }
        let mut pending = vec![member];
        while let Some(n) = pending.pop() {
            if n.kind() == "this"
                && !n.parent().is_some_and(|m| {
                    m.kind() == "member_expression"
                        && m.child_by_field_name("object") == Some(n)
                        && m.parent().is_some_and(|p| {
                            p.kind() == "assignment_expression"
                                && p.child_by_field_name("left") == Some(m)
                        })
                })
            {
                return Vec::new();
            }
            pending.extend(named(n));
        }
    }
    let mut found = Vec::new();
    for statement in named(root) {
        let f = statement
            .child_by_field_name("declaration")
            .unwrap_or(statement);
        if f.kind() != "function_declaration" {
            continue;
        }
        let Some(block) = f.child_by_field_name("body") else {
            continue;
        };
        if !text(block, s).contains("new") {
            continue;
        }
        let Some(tokens) = own_instance_uses(f, s, owner) else {
            continue;
        };
        for token in tokens {
            if token
                .parent()
                .and_then(|member| member.parent())
                .and_then(local_call)
                .is_some_and(|(scope, _, _)| scope == block.id())
            {
                found.push(token);
            }
        }
    }
    found
}

// Only allow a named, directly invoked read. Destructuring, a bare
// alias, Reflect.set, and Reflect[dynamic] still prevent a proof.
fn metadata_read(node: Node<'_>, s: &str) -> bool {
    let mut object = node;
    while let Some(p) = object.parent() {
        if matches!(p.kind(), "parenthesized_expression" | "as_expression")
            && named(p).next() == Some(object)
        {
            object = p;
            continue;
        }
        return p.kind() == "member_expression"
            && p.child_by_field_name("object") == Some(object)
            && p.child_by_field_name("property").is_some_and(|k| {
                matches!(
                    text(k, s),
                    "getMetadata" | "getOwnMetadata" | "hasMetadata" | "hasOwnMetadata"
                )
            })
            && p.parent().is_some_and(|call| {
                call.kind() == "call_expression" && call.child_by_field_name("function") == Some(p)
            });
    }
    false
}

// An unknown computed getter can shadow any method on its owner. It
// cannot shadow a method of an unrelated, module-local class whose only
// value use is construction into a private slot. Check all bindings in
// one scan and decline aliases, subclasses, export lists and rebindings.
fn local_owners(root: Node<'_>, s: &str, excluded: &HashSet<usize>) -> HashSet<usize> {
    let mut candidates = HashMap::new();
    for class in named(root).filter(|n| n.kind() == "class_declaration") {
        let (Some(id), Some(body)) = (
            class.child_by_field_name("name"),
            class.child_by_field_name("body"),
        ) else {
            continue;
        };
        if excluded.contains(&body.id()) || named(class).any(|n| n.kind() == "class_heritage") {
            continue;
        }
        candidates.insert(text(id, s), (id, body.id(), false));
    }
    let mut todo = vec![root];
    while let Some(n) = todo.pop() {
        if candidates.is_empty() {
            break;
        }
        todo.extend(named(n));
        if n.kind() == "member_expression"
            && n.child_by_field_name("property")
                .is_some_and(|p| matches!(text(p, s), "constructor" | "prototype" | "__proto__"))
        {
            return HashSet::new();
        }
        if !matches!(
            n.kind(),
            "identifier"
                | "type_identifier"
                | "shorthand_property_identifier"
                | "shorthand_property_identifier_pattern"
        ) {
            continue;
        }
        let name = text(n, s);
        let Some((decl, _, constructed)) = candidates.get_mut(name) else {
            continue;
        };
        if n == *decl
            || (n.kind() == "type_identifier"
                && n.parent().is_some_and(|p| p.kind() == "type_annotation"))
        {
            continue;
        }
        if let Some(new) = n.parent().filter(|p| {
            p.kind() == "new_expression" && p.child_by_field_name("constructor") == Some(n)
        }) {
            if new.parent().is_some_and(|p| {
                p.kind() == "assignment_expression"
                    && p.child_by_field_name("right") == Some(new)
                    && p.child_by_field_name("left").is_some_and(|lhs| {
                        lhs.kind() == "member_expression"
                            && lhs
                                .child_by_field_name("object")
                                .is_some_and(|obj| obj.kind() == "this")
                            && lhs
                                .child_by_field_name("property")
                                .is_some_and(|k| k.kind() == "private_property_identifier")
                    })
            }) {
                *constructed = true;
                continue;
            }
        }
        candidates.remove(name);
    }
    candidates
        .into_values()
        .filter_map(|(_, body, used)| used.then_some(body))
        .collect()
}

// A terminal dispatch on an otherwise unused parameter gives no proof
// about its target. It also supplies no write or alias for this class.
// Keep checking the complete subtree for writes and reflective operations.
fn isolated_dispatch(call: Node<'_>, sub: Node<'_>, s: &str, budget: &mut usize) -> Option<()> {
    let args = call.child_by_field_name("arguments")?;
    if named(args).next().is_some() || call.parent()?.kind() != "return_statement" {
        return None;
    }
    let mut object = sub.child_by_field_name("object")?;
    while matches!(object.kind(), "parenthesized_expression" | "as_expression") {
        object = named(object).next()?;
    }
    let key = text(object, s);
    if object.kind() != "identifier"
        || matches!(
            key,
            "Object" | "Reflect" | "Function" | "eval" | "globalThis" | "arguments" | "Proxy"
        )
    {
        return None;
    }
    let owner = enclosing_method(call).or_else(|| {
        // A top-level helper has no lexical method receiver. Match only
        // a return directly inside its body, never a nested closure.
        let body = call.parent()?.parent()?;
        let function = body.parent()?;
        if function.kind() != "function_declaration"
            || function.child_by_field_name("body") != Some(body)
        {
            return None;
        }
        let parent = function.parent()?;
        let scope = if parent.kind() == "export_statement" {
            parent.parent()?
        } else {
            parent
        };
        (scope.kind() == "program").then_some(function)
    })?;
    let params = owner.child_by_field_name("parameters")?;
    let mut matched = false;
    for param in named(params) {
        let name = param.child_by_field_name("pattern")?;
        if param.kind() != "required_parameter"
            || name.kind() != "identifier"
            || param.child_by_field_name("value").is_some()
            || has(param, &["decorator", "accessibility_modifier", "readonly"])
        {
            return None;
        }
        if text(name, s) == key {
            if matched {
                return None;
            }
            matched = true;
        }
    }
    if !matched {
        return None;
    }
    let mut stack = vec![owner.child_by_field_name("body")?];
    *budget = budget.checked_sub(stack[0].descendant_count())?;
    while let Some(n) = stack.pop() {
        if n == object {
            continue;
        }
        if (matches!(
            n.kind(),
            "identifier"
                | "shorthand_property_identifier"
                | "shorthand_property_identifier_pattern"
        ) && (text(n, s) == key || text(n, s) == "arguments"))
            || n.kind() == "arrow_function" && n.byte_range().contains(&call.start_byte())
        {
            return None;
        }
        stack.extend(named(n));
    }
    Some(())
}

impl File {
    pub(super) fn extract(path: &str, s: &str, tree: &Tree, nodes: &[CodeNode]) -> Self {
        let mut out = Self::default();
        let root = tree.root_node();
        out.declarations.common = common_keys::facts(root, path, s);
        out.declarations
            .common
            .class
            .extract(root, path, s, nodes, &mut out.cjs_sites);
        out.declarations
            .common
            .factory
            .inspect(root, s, path, nodes, &mut out.factory_sites);
        out.declarations.overrides.used |= !out.factory_sites.is_empty();
        out.declarations.fields.check_prototype(root, s);
        out.declarations.overrides.inspect(path, root, s);
        if root.has_error() {
            if let Some(mut scan) = records::Scan::new(root, s) {
                let mut pending = vec![root];
                while let Some(n) = pending.pop() {
                    scan.visit(n, s, path);
                    pending.extend(named(n));
                }
                scan.finish(&mut out.declarations.overrides.records);
            }
            if !supported(path) {
                return out;
            }
            if !javascript(path) && !path.ends_with(".d.ts") {
                out.declarations.keys = symbol_keys::exclusion(s);
                let gaps = lexical::generator_separators(root, s);
                if s.contains("this") && gaps.is_some() {
                    out.lexical = lexical::inspect(root, s, nodes, false, None);
                }
                out.recover_constructors(root, path, s, nodes, gaps.as_deref());
            }
            return out;
        }
        out.declarations.exports = esm::Exports::collect(root, s);
        out.declarations.prototype = prototype::Facts::inspect(path, root, s, nodes);
        out.collect_constructors(root, path, s, nodes);
        out.collect_functions(root, path, s, nodes);
        if !supported(path) {
            return out;
        }
        out.own_arrows = literal::exclude(root, s);
        out.lexical = lexical::inspect(
            root,
            s,
            nodes,
            javascript(path),
            Some(&mut out.expression_sites),
        );
        if !path.ends_with(".d.ts") {
            out.record_fields = records::recover(root, s, &out.lexical, &mut out.targets);
            out.declarations.overrides.records.recovers = out.record_fields.is_some();
            out.declarations.overrides.used |= out.record_fields.is_some();
        }
        if javascript(path) {
            out.inspect_js_classes(root, path, s, nodes);
        } else if !path.ends_with(".d.ts") {
            private_methods::recover(root, s, nodes, &out.lexical, &mut out.targets);
            out.declarations.overrides.used |= !out.targets.is_empty();
            out.supers = super_calls::inspect(root, s, nodes).unwrap_or_default();
            out.declarations.overrides.used |= !out.supers.is_empty();
            out.declarations.overrides.classes(root, s, nodes);
            out.inspect_types(root, path, s, nodes);
            out.arguments = local_arguments::collect(root, s, nodes);
            out.declarations.keys = symbol_keys::exports(root, path, s);
            out.symbols = symbol_keys::inspect(root, path, s, nodes).unwrap_or_default();
            if out.symbols.sites.is_empty() {
                out.module_calls =
                    symbol_keys::module_calls(root, path, s, &out.lexical).unwrap_or_default();
                out.declarations.overrides.used |= !out.module_calls.is_empty();
            }
        }
        if !(s.contains("this") || s.contains("new") || s.contains("class") || s.contains("import"))
        {
            return out;
        }
        if named(root)
            .filter(|n| n.kind() == "export_statement" && has(*n, &["default"]))
            .take(2)
            .count()
            > 1
        {
            return out;
        }
        let methods: HashMap<_, _> = nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Method && n.file_path == path)
            .map(|n| ((n.start_line, n.start_column), n))
            .collect();
        // A directly imported receiver cannot be rebound by a write to
        // an unrelated variable. Its own scope and every use, including
        // aliasing, are checked independently before examining the class.
        if !javascript(path) && !path.ends_with(".d.ts") {
            out.extract_fields(root, path, s, nodes);
            out.static_calls = named_receiver_calls(root, path, s);
            out.declarations.overrides.used |= !out.static_calls.is_empty();
            out.declarations.instance = instance_module(root, path, s);
        }
        let (mut modules, mut external) = imports(root, s, path);
        let mut bases = Vec::new();
        let mut js_base = false;
        let mut symbols = false;
        let mut computed_getters = HashSet::new();
        let mut shadowed = HashSet::new();
        let mut initialized = HashMap::new();
        let mut local_calls = Vec::new();
        let mut exported = None;
        let mut own = None;
        let mut multiple_named = false;
        let mut computed = false;
        let mut isolated = false;
        let mut required = HashSet::new();
        let mut direct_key = false;
        let mut uncertain_index = false;
        let mut record_checks = 8;
        let mut dispatch_budget = root.descendant_count().saturating_mul(2);
        let mut numeric = false;
        let mut escaped = false;
        let mut static_targets = HashMap::new();
        let mut targets = HashMap::new();
        let mut blocked = HashSet::new();
        let mut local_data_property = false;
        let mut calls = Vec::new();
        for (node, parent) in with_parent(root) {
            match node.kind() {
                // A write through an alias can invalidate a method elsewhere
                // in this file. A computed key defeats a spelling-level veto.
                "assignment_expression"
                | "augmented_assignment_expression"
                | "for_in_statement"
                | "update_expression"
                | "unary_expression" => {
                    if node.kind() == "unary_expression" && !has(node, &["delete"]) {
                        continue;
                    }
                    let Some(lhs) = node
                        .child_by_field_name("left")
                        .or_else(|| node.child_by_field_name("argument"))
                    else {
                        continue;
                    };
                    if node.kind() == "for_in_statement"
                        && has(node, &["const", "let"])
                        && lhs.kind() == "array_pattern"
                        && named(lhs).all(|n| n.kind() == "identifier")
                    {
                        continue;
                    }
                    if lhs.kind() == "subscript_expression" && path.ends_with(".js") {
                        if node.kind() == "assignment_expression"
                            && common_keys::fresh_record(root, lhs, s, &mut record_checks)
                        {
                            continue;
                        }
                        let Some(index) = lhs.child_by_field_name("index") else {
                            return out;
                        };
                        if common_keys::numeric(index) {
                            numeric = true;
                            continue;
                        }
                        if index.kind() == "identifier" {
                            required.insert(text(index, s));
                        }
                    }
                    match lhs.kind() {
                        "subscript_expression"
                            if path.ends_with(".js")
                                && lhs
                                    .child_by_field_name("object")
                                    .is_some_and(|o| o.kind() == "this")
                                && lhs
                                    .child_by_field_name("index")
                                    .is_some_and(|k| k.kind() == "identifier") =>
                        {
                            direct_key = true;
                        }
                        "subscript_expression"
                            if lhs
                                .child_by_field_name("object")
                                .is_some_and(|o| o.kind() == "identifier") =>
                        {
                            computed = true;
                            uncertain_index |= lhs
                                .child_by_field_name("index")
                                .is_none_or(|k| k.kind() != "identifier");
                        }
                        "identifier" | "private_property_identifier" => {
                            blocked.insert(text(lhs, s));
                        }
                        "member_expression" => {
                            if let Some(name) = lhs.child_by_field_name("property") {
                                let key = text(name, s);
                                if matches!(key, "prototype" | "__proto__") {
                                    return out;
                                }
                                blocked.insert(key);
                            }
                        }
                        _ => return out,
                    }
                }
                "decorator" | "class_static_block" => return out,
                "subscript_expression"
                    if node
                        .child_by_field_name("object")
                        .is_some_and(|obj| matches!(text(obj, s), "Object" | "Reflect")) =>
                {
                    return out
                }
                "this" => {
                    if !parent.is_some_and(|p| {
                        p.kind() == "member_expression"
                            && p.child_by_field_name("object") == Some(node)
                    }) {
                        escaped = true;
                    }
                }
                "class_heritage" if javascript(path) => {
                    let Some(base) = named(node).next().filter(|n| n.kind() == "identifier") else {
                        return out;
                    };
                    if matches!(text(base, s), "Map" | "Set") {
                        js_base = true;
                    } else {
                        bases.push(text(base, s));
                    }
                }
                "extends_clause" => {
                    // Only a simple imported base is tolerated. No parent
                    // member is ever promoted to a child declaration.
                    let Some(base) = node
                        .child_by_field_name("value")
                        .filter(|n| n.kind() == "identifier")
                    else {
                        return out;
                    };
                    bases.push(text(base, s));
                }
                "variable_declarator" => {
                    let Some(stmt) =
                        parent.filter(|n| n.kind() == "lexical_declaration" && has(*n, &["const"]))
                    else {
                        continue;
                    };
                    let Some(scope) = stmt
                        .parent()
                        .filter(|n| matches!(n.kind(), "program" | "statement_block"))
                    else {
                        continue;
                    };
                    let Some(name) = node
                        .child_by_field_name("name")
                        .filter(|n| n.kind() == "identifier")
                    else {
                        continue;
                    };
                    let Some(ctor) = node
                        .child_by_field_name("value")
                        .filter(|n| n.kind() == "new_expression")
                        .and_then(|n| n.child_by_field_name("constructor"))
                        .filter(|n| n.kind() == "identifier")
                    else {
                        continue;
                    };
                    initialized
                        .entry((scope.id(), text(name, s)))
                        .and_modify(|v| *v = None)
                        .or_insert(Some((text(ctor, s), node.end_byte())));
                }
                // Veto accesses to mutation primitives, including aliases
                // (const change = Object.assign), .call and destructuring.
                "property_identifier" | "shorthand_property_identifier_pattern" | "identifier" => {
                    let key = text(node, s);
                    if key == "Reflect"
                        && node.kind() == "identifier"
                        && path.ends_with(".js")
                        && parent.is_some_and(|m| {
                            m.kind() == "member_expression"
                                && text(m, s) == "Reflect.apply"
                                && m.parent().is_some_and(|c| {
                                    c.kind() == "call_expression"
                                        && c.child_by_field_name("function") == Some(m)
                                })
                        })
                    {
                        continue;
                    }
                    if node.kind() != "property_identifier" {
                        let context = parent.map(|n| n.kind());
                        if (key == "Reflect" && (javascript(path) || !metadata_read(node, s)))
                            || (key == "Symbol"
                                && context == Some("member_expression")
                                && parent.and_then(|m| m.parent()).is_some_and(|p| {
                                    p.kind() == "assignment_expression"
                                        && p.child_by_field_name("left") == parent
                                }))
                        {
                            return out;
                        }
                        if matches!(key, "Map" | "Set" | "Symbol")
                            && !matches!(
                                context,
                                Some("class_heritage" | "new_expression" | "member_expression")
                            )
                        {
                            shadowed.insert(key);
                        }
                        if !matches!(context, Some("import_clause" | "new_expression")) {
                            modules.remove(key);
                        }
                        if !matches!(
                            context,
                            Some("import_clause" | "import_specifier" | "extends_clause")
                        ) {
                            external.remove(key);
                        }
                    }
                    if key == "assign" && javascript(path) {
                        if !local_data_property {
                            let Some(keys) = data_property::assigned(root, s) else {
                                return out;
                            };
                            blocked.extend(keys);
                            local_data_property = true;
                        }
                        continue;
                    }
                    if key == "defineProperty" && path.ends_with(".ts") && !path.ends_with(".d.ts")
                    {
                        if !local_data_property {
                            let Some(keys) = data_property::blocked(root, s) else {
                                return out;
                            };
                            blocked.extend(keys);
                            local_data_property = true;
                        }
                        continue;
                    }
                    if key.contains('\\')
                        || matches!(
                            key,
                            "assign"
                                | "defineProperty"
                                | "defineProperties"
                                | "deleteProperty"
                                | "setPrototypeOf"
                                | "__defineGetter__"
                                | "__defineSetter__"
                                | "eval"
                        )
                    {
                        return out;
                    }
                }
                "type_identifier" => {
                    let key = text(node, s);
                    if parent.is_some_and(|p| {
                        matches!(
                            p.kind(),
                            "class_declaration"
                                | "class"
                                | "abstract_class_declaration"
                                | "enum_declaration"
                        )
                    }) {
                        modules.remove(key);
                        external.remove(key);
                    }
                }
                "call_expression" => {
                    if let Some(sub) = node
                        .child_by_field_name("function")
                        .filter(|n| n.kind() == "subscript_expression")
                    {
                        if !javascript(path)
                            && !path.ends_with(".d.ts")
                            && isolated_dispatch(node, sub, s, &mut dispatch_budget).is_some()
                        {
                            // Do not export a constructor or a module proof on
                            // the strength of this exception.
                            isolated = true;
                            continue;
                        }
                        if !sub.child_by_field_name("object").is_some_and(|n| {
                            n.kind() == "identifier" && !matches!(text(n, s), "Object" | "Reflect")
                        }) {
                            return out;
                        }
                        computed = true;
                        uncertain_index = true;
                    }
                    if let Some(site) = this_call(node) {
                        calls.push(site);
                    } else if !modules.is_empty() {
                        if let Some(site) = local_call(node) {
                            local_calls.push(site);
                        }
                    }
                }
                "class_declaration" | "abstract_class_declaration" => {
                    let abstract_class = node.kind() == "abstract_class_declaration";
                    let Some(body) = node.child_by_field_name("body") else {
                        continue;
                    };
                    let Some(parent) = parent else {
                        continue;
                    };
                    if parent != root
                        && !(parent.kind() == "export_statement" && parent.parent() == Some(root))
                    {
                        continue;
                    }
                    if !abstract_class
                        && parent.kind() == "export_statement"
                        && !has(parent, &["default"])
                        && !path.ends_with(".d.ts")
                    {
                        // The exported-instance table describes one class only.
                        // Keep same-class calls keyed by their actual class body.
                        if multiple_named || own.is_some() {
                            multiple_named = true;
                            own = None;
                            static_targets.clear();
                        } else {
                            own = node.child_by_field_name("name").map(|name| (name, body));
                        }
                    }
                    if !abstract_class
                        && parent.kind() == "export_statement"
                        && has(parent, &["default"])
                        && !path.ends_with(".d.ts")
                        && exported.replace(body.id()).is_some()
                    {
                        return out;
                    }
                    if exposes_receiver(body, s) {
                        // No targets from this body can support a caller proof.
                        continue;
                    }
                    for item in named(body) {
                        let Some(key) = item
                            .child_by_field_name("name")
                            .or_else(|| item.child_by_field_name("property"))
                        else {
                            continue;
                        };
                        if key.kind() == "private_property_identifier" {
                            continue;
                        }
                        // A well-known symbol cannot replace a named method.
                        if key.kind() == "computed_property_name" {
                            let key_text = text(key, s);
                            if matches!(
                                key_text,
                                "[Symbol.iterator]"
                                    | "[Symbol.toStringTag]"
                                    | "[Symbol.asyncIterator]"
                            ) || javascript(path)
                                && named(key).next().is_some_and(|expr| {
                                    expr.kind() == "call_expression"
                                        && expr
                                            .child_by_field_name("function")
                                            .is_some_and(|f| text(f, s) == "Symbol.for")
                                })
                            {
                                symbols = true;
                                continue;
                            }
                            if path.ends_with(".ts")
                                && !path.ends_with(".d.ts")
                                && item.kind() == "method_definition"
                                && has(item, &["get"])
                                && named(key).next().is_some_and(|n| n.kind() == "identifier")
                            {
                                computed_getters.insert(body.id());
                                continue;
                            }
                        }
                        if key.kind() != "property_identifier" {
                            return out;
                        }
                        let name = text(key, s);
                        if item.kind() == "method_signature" {
                            continue;
                        }
                        if name == "constructor" {
                            if returns_value(item) {
                                return out;
                            }
                            // A TypeScript parameter property creates a field
                            // on this instance. It can shadow this one method,
                            // not an unrelated property or another class.
                            if let Some(params) = item.child_by_field_name("parameters") {
                                for param in named(params).filter(|p| {
                                    has(
                                        *p,
                                        &[
                                            "accessibility_modifier",
                                            "readonly",
                                            "override_modifier",
                                        ],
                                    )
                                }) {
                                    let Some(field) = param
                                        .child_by_field_name("pattern")
                                        .filter(|f| f.kind() == "identifier")
                                    else {
                                        return out;
                                    };
                                    let key = text(field, s);
                                    if key.contains('\\')
                                        || matches!(key, "__proto__" | "prototype")
                                    {
                                        return out;
                                    }
                                    targets.insert((body.id(), key), None);
                                }
                            }
                            continue;
                        }
                        // An abstract class can be reached through subclasses.
                        // Only its declared private implementation is local.
                        if abstract_class
                            && !named(item).any(|n| {
                                n.kind() == "accessibility_modifier" && text(n, s) == "private"
                            })
                        {
                            targets.insert((body.id(), name), None);
                            continue;
                        }
                        let start = item.start_position();
                        if own.is_some_and(|(_, b)| b == body) && has(item, &["static"]) {
                            let selected = methods
                                .get(&(start.row as u32 + 1, start.column as u32))
                                .filter(|n| {
                                    n.name == name
                                        && item.kind() == "method_definition"
                                        && !has(item, &["get", "set", "override_modifier"])
                                });
                            static_targets
                                .entry(name)
                                .and_modify(|v| *v = None)
                                .or_insert(selected);
                            continue;
                        }
                        let target = methods
                            .get(&(start.row as u32 + 1, start.column as u32))
                            .filter(|n| {
                                n.name == name
                                    && item.kind() == "method_definition"
                                    && !has(item, &["get", "set", "static", "override_modifier"])
                            });
                        targets
                            .entry((body.id(), name))
                            .and_modify(|x| *x = None)
                            .or_insert(target);
                    }
                }
                _ => (),
            }
        }
        if (js_base && (shadowed.contains("Map") || shadowed.contains("Set")))
            || (symbols
                && (shadowed.contains("Symbol")
                    || (!javascript(path) && !symbol_keys::symbol_syntax(root, s))))
        {
            return out;
        }
        let mut unknown = bases.iter().copied().filter(|b| !external.contains(b));
        let base = unknown.next();
        if isolated && (computed || base.is_some() || symbols || !computed_getters.is_empty()) {
            return out;
        }
        if !computed_getters.is_empty() {
            if base.is_some() || computed || symbols || local_data_property {
                return out;
            }
            let local = local_owners(root, s, &computed_getters);
            calls.retain(|(body, _)| local.contains(&body.id()));
            own = None;
            exported = None;
            local_calls.clear();
        } else if base == Some("EventTarget")
            && path.ends_with(".ts")
            && !path.ends_with(".d.ts")
            && !computed
            && !symbols
            && bases.len() == 1
            && !multiple_named
        {
            // The platform base supplies no methods to the candidate set.
            // Permit only calls on the class's own lexical this. Do not
            // advertise an exported constructor proof to other modules.
            let Some((body, owner)) = event_body(root, s) else {
                return out;
            };
            calls.retain(|(b, _)| b.id() == body);
            out.event_target = true;
            // Keep this proof separate from constructor and instance exports.
            // Two direct subclasses of the platform cannot override each other.
            let mut ids: Vec<_> = targets
                .iter()
                .filter(|((b, name), _)| *b == body && !blocked.contains(name))
                .filter_map(|(_, target)| target.map(|method| method.id.clone()))
                .collect();
            ids.sort_unstable();
            out.declarations.overrides.event_owner = Some((owner.to_owned(), ids));
            own = None;
            exported = None;
            local_calls.clear();
        } else if base.is_some()
            || direct_key
            || (!required.is_empty() && (escaped || own.is_none()))
        {
            if !path.ends_with(".js") || unknown.next().is_some() {
                return out;
            }
            let Some(proof) = common_keys::proof(root, path, s, base, &required) else {
                return out;
            };
            if computed {
                // A second nonidentifier write or subscript call is
                // outside the proven symbol set.
                if uncertain_index {
                    return out;
                }
                computed = false;
            }
            out.common_keys = Some(proof);
            exported = None;
            own = None;
            local_calls.clear();
        }
        if numeric {
            blocked.extend(["Infinity", "NaN"]);
        }
        let scoped_owner = own.filter(|(owner, _)| {
            path.ends_with(".ts")
                && !path.ends_with(".d.ts")
                && !computed
                && !symbols
                && bases.is_empty()
                && !blocked.contains(text(*owner, s))
                && s.contains("new")
                && s.contains("function")
                && root.descendant_count() <= 80_000
        });
        // Neither a guarded property definition nor an isolated dispatch
        // can clear a proved, unescaped function-local const. Keep both
        // away from exports and cross-file constructor proofs.
        if isolated || local_data_property {
            if computed
                || symbols
                || !bases.is_empty()
                || !required.is_empty()
                || direct_key
                || (javascript(path) && escaped)
            {
                return out;
            }
            own = None;
            exported = None;
            local_calls.clear();
        }
        if multiple_named {
            // Do not widen module-level constructor proofs for this case.
            exported = None;
            local_calls.clear();
        }
        let exported_owner = own.filter(|_| !escaped);
        if let Some((owner, body)) = exported_owner.or(scoped_owner) {
            // Check module-wide constructor identity even for per-function
            // uses. A local proof must never enable cross-file construction.
            if let Some(mut uses) = own_instance_uses(root, s, owner) {
                if exported_owner.is_some() {
                    if !computed
                        && bases.is_empty()
                        && !javascript(path)
                        && !blocked.contains(text(owner, s))
                    {
                        for ((id, name), target) in &targets {
                            if *id == body.id() && !blocked.contains(name) {
                                if let Some(target) = target {
                                    out.declarations.instances.insert(
                                        (*name).to_owned(),
                                        (text(owner, s).to_owned(), target.id.clone()),
                                    );
                                }
                            }
                        }
                    }
                    for (name, target) in static_targets {
                        if let Some(target) = target.filter(|_| {
                            !blocked.contains(name) && !blocked.contains(text(owner, s))
                        }) {
                            out.declarations.statics.insert(
                                name.to_owned(),
                                (text(owner, s).to_owned(), target.id.clone()),
                            );
                        }
                    }
                } else {
                    uses.clear();
                }
                if scoped_owner.is_some() {
                    uses.extend(function_instances(root, owner, body, s));
                }
                for token in uses {
                    let name = text(token, s);
                    let Some(Some(target)) = targets.get(&(body.id(), name)) else {
                        continue;
                    };
                    if !blocked.contains(name) {
                        if let Some(pos) = super::extractor::token_position(token, s.as_bytes()) {
                            out.constructed.insert(pos, target.id.clone());
                        }
                    }
                }
            } else if exported_owner.is_some() {
                return out;
            }
        }
        if computed {
            // Do not infer an alias from a different spelling. Calls on
            // imports or local instances susceptible to a computed write
            // are retained only with the closed-use proofs above.
            exported = None;
            local_calls.clear();
            if own.is_none() || escaped {
                return out;
            }
        }
        for (&(body, name), target) in &targets {
            if Some(body) == exported && !blocked.contains(name) {
                if let Some(target) = target {
                    out.declarations
                        .methods
                        .insert(name.to_owned(), target.id.clone());
                }
            }
        }
        for (scope, variable, property) in local_calls {
            let name = text(variable, s);
            let Some(Some((ctor, end))) = initialized.get(&(scope, name)) else {
                continue;
            };
            if *end > variable.start_byte()
                || blocked.contains(name)
                || blocked.contains(text(property, s))
            {
                continue;
            }
            let Some(module) = modules.get(ctor) else {
                continue;
            };
            if let Some(position) = super::extractor::token_position(property, s.as_bytes()) {
                out.imported.insert(position, module.clone());
            }
        }
        for (body, property) in calls {
            let name = text(property, s);
            if blocked.contains(name) {
                continue;
            }
            let Some(Some(target)) = targets.get(&(body.id(), name)) else {
                continue;
            };
            if let Some(position) = super::extractor::token_position(property, s.as_bytes()) {
                out.targets.insert(position, target.id.clone());
            }
        }
        out.declarations.overrides.used |=
            !out.targets.is_empty() || !out.constructed.is_empty() || !out.imported.is_empty();
        out
    }

    pub(super) fn annotate(&self, edge: &mut CodeEdge) {
        if edge
            .metadata
            .as_ref()
            .is_some_and(|m| m.contains_key("ts_private_target"))
        {
            return;
        }
        // Callback provenance and the called-name position can be present
        // on a bare call. Parameter shadowing and imports still apply.
        if edge.kind == EdgeKind::Calls
            && edge
                .metadata
                .as_ref()
                .is_none_or(|m| !m.contains_key("call_form"))
        {
            if let Some(name) = edge.target_name.as_ref() {
                if self.hidden.get(name).is_some_and(|sites| {
                    if let Some(p) = edge.metadata.as_ref().and_then(|m| m.get("call_position")) {
                        sites.contains(p)
                    } else {
                        sites.contains(&edge.line.to_string())
                    }
                }) {
                    edge.metadata
                        .get_or_insert_with(HashMap::new)
                        .insert("ts_named_module".into(), String::new());
                } else if let Some(local) = self.local_functions.get(name) {
                    edge.metadata
                        .get_or_insert_with(HashMap::new)
                        .insert("ts_local_function".into(), local.clone());
                } else if self.package_imports.contains(name) {
                    edge.metadata
                        .get_or_insert_with(HashMap::new)
                        .insert("ts_package_import".into(), "true".into());
                } else if let Some(stem) = self.functions.get(name) {
                    let module = stem.clone().unwrap_or_default();
                    let meta = edge.metadata.get_or_insert_with(HashMap::new);
                    meta.insert("ts_named_module".into(), module);
                    if let Some(kind) = self.defaults.get(name) {
                        meta.insert("ts_default".into(), (*kind).into());
                    }
                    if let Some(export) = self.declarations.aliases.get(name) {
                        meta.insert("ts_named_export".into(), export.clone());
                    }
                } else if let Some(path) = self.destructured.get(name) {
                    edge.metadata
                        .get_or_insert_with(HashMap::new)
                        .insert("ts_destructured".into(), path.clone());
                }
            }
            return;
        }
        let Some(meta) = edge.metadata.as_mut() else {
            return;
        };
        if edge.kind == EdgeKind::Calls
            && meta.get("call_form").is_some_and(|form| form == "member")
        {
            if meta
                .get("call_position")
                .is_some_and(|p| self.own_arrows.contains(p))
            {
                meta.insert("js_own_arrow".into(), "true".into());
                return;
            }
            if let Some(site) = meta
                .get("call_position")
                .and_then(|p| self.factory_sites.get(p))
            {
                meta.insert("js_factory".into(), site.clone());
            }
            if let Some(site) = meta
                .get("call_position")
                .and_then(|p| self.typed.direct.get(p))
            {
                meta.insert("ts_annotation".into(), site.clone());
            } else if let Some(site) = meta
                .get("call_position")
                .and_then(|p| self.typed.chains.get(p))
            {
                meta.insert("ts_chain".into(), site.clone());
            } else if let Some(site) = meta.get("call_position").and_then(|p| self.returned.get(p))
            {
                meta.insert("ts_return".into(), site.clone());
            }
        }
        if let Some(target) = meta.get("call_position").and_then(|p| self.lexical.get(p)) {
            meta.insert("ts_lexical".into(), target.id.clone());
            if let Some(line) = target.doc_line {
                meta.insert("jsdoc_parameter".into(), line.to_string());
            }
        } else if let Some((id, line)) = meta
            .get("call_position")
            .and_then(|p| self.expression_sites.get(p))
        {
            meta.insert("ts_lexical".into(), id.clone());
            meta.insert("ts_class_expression".into(), line.to_string());
        }
        if let Some(kind) = meta
            .get("call_position")
            .and_then(|p| self.named_constructions.get(p))
        {
            meta.insert("ts_new_named".into(), kind.clone());
        } else if let Some(target) = meta.get("call_position").and_then(|p| self.supers.get(p)) {
            meta.insert("receiver_hint".into(), "typescript_super".into());
            meta.insert("ts_super_target".into(), target.clone());
        } else if let Some(binding) = meta
            .get("call_position")
            .and_then(|p| self.imported_supers.get(p))
        {
            meta.insert("ts_super_import".into(), binding.clone());
        } else if let Some(module) = meta
            .get("call_position")
            .and_then(|p| self.required_supers.get(p))
        {
            meta.insert("js_required_super".into(), module.clone());
        } else if let Some(module) = meta
            .get("call_position")
            .and_then(|p| self.immediate_news.get(p))
        {
            meta.insert("js_immediate_new".into(), module.clone());
        } else if let Some(module) = meta
            .get("call_position")
            .and_then(|p| self.cjs_sites.get(p))
        {
            let hint = if module == &edge.file_path {
                "javascript_this"
            } else {
                "javascript_commonjs_constructor"
            };
            meta.insert("receiver_hint".into(), hint.into());
            meta.insert("js_class_module".into(), module.clone());
        } else if let Some(site) = meta.get("call_position").and_then(|p| self.fields.get(p)) {
            let hint = if let Some(slot) = &site.slot {
                meta.insert("ts_field_slot".into(), slot.clone());
                "typescript_private_field_chain"
            } else {
                "typescript_private_field"
            };
            meta.insert("receiver_hint".into(), hint.into());
            meta.insert("ts_field_module".into(), site.module.clone());
        } else if let Some(id) = meta
            .get("call_position")
            .and_then(|p| self.symbols.sites.get(p))
        {
            meta.insert(
                "receiver_hint".into(),
                "typescript_local_symbol_class".into(),
            );
            meta.insert("ts_symbol_proof".into(), self.symbols.required.clone());
            meta.insert("ts_this_target".into(), id.clone());
        } else if let Some((module, owner)) = meta
            .get("call_position")
            .and_then(|pos| self.static_calls.get(pos))
        {
            meta.insert("receiver_hint".into(), "typescript_named_import".into());
            meta.insert("ts_default_module".into(), module.clone());
            meta.insert("ts_class".into(), owner.clone());
        } else if let Some(site) = meta
            .get("call_position")
            .and_then(|pos| self.arguments.get(pos))
        {
            meta.insert("ts_local_argument".into(), site.target.clone());
            meta.insert("receiver_hint".into(), site.binding.clone());
        } else if let Some(target) = meta
            .get("call_position")
            .and_then(|pos| self.constructed.get(pos))
        {
            meta.insert(
                "receiver_hint".into(),
                if javascript(&edge.file_path) {
                    "javascript_local_constructor"
                } else {
                    "typescript_local_constructor"
                }
                .into(),
            );
            meta.insert("ts_this_target".into(), target.clone());
        } else if let Some(target) = meta
            .get("call_position")
            .and_then(|key| self.targets.get(key))
        {
            meta.insert(
                "receiver_hint".into(),
                if javascript(&edge.file_path) {
                    "javascript_this"
                } else {
                    "typescript_this"
                }
                .into(),
            );
            if let Some(keys) = &self.record_fields {
                meta.insert("ts_record_fields".into(), keys.clone());
            }
            if self.event_target {
                meta.insert("ts_event_target".into(), "true".into());
            }
            if let Some(proof) = &self.common_keys {
                meta.insert("js_required_keys".into(), proof.clone());
            }
            meta.insert("ts_this_target".into(), target.clone());
        } else if let Some(target) = meta
            .get("call_position")
            .and_then(|key| self.module_calls.get(key))
        {
            meta.insert("receiver_hint".into(), "typescript_this".into());
            meta.insert("ts_module_keys".into(), "true".into());
            meta.insert("ts_this_target".into(), target.clone());
        } else if let Some(module) = meta
            .get("call_position")
            .and_then(|key| self.imported.get(key))
        {
            meta.insert(
                "receiver_hint".into(),
                if javascript(&edge.file_path) {
                    "javascript_imported_constructor"
                } else {
                    "typescript_imported_constructor"
                }
                .into(),
            );
            meta.insert("ts_default_module".into(), module.clone());
        }
    }
}

pub(super) fn bound_target<'a>(
    edge: &CodeEdge,
    candidates: &[&'a CodeNode],
    targets: &Targets,
) -> Option<&'a CodeNode> {
    let meta = edge.metadata.as_ref()?;
    if let Some(id) = meta.get("ts_local_argument") {
        return candidates
            .iter()
            .copied()
            .find(|n| n.kind == NodeKind::Method && n.file_path == edge.file_path && n.id == *id);
    }
    if let Some(ty) = meta.get("ts_new_named") {
        let id = targets.named_instance_method(&edge.file_path, ty, edge.target_name.as_ref()?)?;
        return candidates
            .iter()
            .copied()
            .find(|n| n.id == id && n.kind == NodeKind::Method);
    }
    if let Some(module) = meta.get("js_immediate_new") {
        let id = targets.new_method(&edge.file_path, module, edge.target_name.as_deref()?)?;
        return candidates
            .iter()
            .copied()
            .find(|n| n.kind == NodeKind::Method && n.id == id);
    }
    if let Some(raw) = meta.get("js_required_super") {
        let id = targets.super_id(&edge.file_path, raw, edge.target_name.as_deref()?, false)?;
        return candidates
            .iter()
            .copied()
            .find(|n| n.kind == NodeKind::Method && n.id == id);
    }
    if let Some(binding) = meta.get("ts_super_import") {
        let id = targets.imported_super_method(
            &edge.file_path,
            binding,
            edge.target_name.as_deref()?,
        )?;
        return candidates
            .iter()
            .copied()
            .find(|n| n.kind == NodeKind::Method && n.id == id);
    }
    if let Some(id) = meta.get("ts_super_target") {
        if targets
            .overrides
            .mutated(&edge.file_path, edge.target_name.as_ref()?, false)
        {
            return None;
        }
        return candidates
            .iter()
            .copied()
            .find(|n| n.kind == NodeKind::Method && n.id == *id && n.file_path == edge.file_path);
    }
    if let Some(module) = meta.get("js_class_module") {
        let id = targets.common_method(module, edge.target_name.as_deref()?)?;
        return candidates
            .iter()
            .copied()
            .find(|n| n.file_path == *module && n.id == id && n.kind == NodeKind::Method);
    }
    if let Some(module) = meta.get("ts_field_module") {
        let id = targets.field_method(
            module,
            meta.get("ts_field_slot").map(String::as_str),
            edge.target_name.as_ref()?,
        )?;
        return candidates
            .iter()
            .copied()
            .find(|n| n.id == id && n.kind == NodeKind::Method);
    }
    if let Some(stem) = meta.get("ts_default_module") {
        let d = targets.module(stem)?;
        let id = if let Some(owner) = meta.get("ts_class") {
            let name = edge.target_name.as_ref()?;
            let (class, id, expected) = if let Some(instance) = &d.instance {
                if instance.export != *owner {
                    return None;
                }
                let (class, id) = targets.module(&instance.module)?.instances.get(name)?;
                (class, id, &instance.class)
            } else {
                let (class, id) = d.statics.get(name)?;
                (class, id, owner)
            };
            if class != expected {
                return None;
            }
            id
        } else {
            d.methods.get(edge.target_name.as_ref()?)?
        };
        let target = candidates
            .iter()
            .copied()
            .find(|n| n.id == *id && n.kind == NodeKind::Method)?;
        if (!meta.contains_key("ts_class") || d.instance.is_some())
            && targets
                .overrides
                .mutated(&target.file_path, &target.name, false)
        {
            return None;
        }
        return Some(target);
    }
    let id = meta.get("ts_this_target")?;
    if let Some(keys) = meta.get("ts_record_fields") {
        if !targets
            .record_veto
            .allows(&edge.file_path, edge.target_name.as_ref()?, keys)
            || keys
                .split(',')
                .any(|key| targets.overrides.mutated(&edge.file_path, key, true))
        {
            return None;
        }
    }
    if meta.contains_key("ts_event_target") && targets.overrides.event_target_conflict {
        return None;
    }
    let event_owner = meta
        .contains_key("ts_event_target")
        .then(|| {
            targets
                .declarations
                .get(&edge.file_path)?
                .overrides
                .event_owner
                .as_ref()
        })
        .flatten()
        .filter(|(_, ids)| ids.binary_search(id).is_ok());
    let constructed = matches!(
        meta.get("receiver_hint").map(String::as_str),
        Some("javascript_local_constructor" | "typescript_local_constructor")
    );
    if !meta.contains_key("ts_symbol_proof")
        && targets
            .overrides
            .mutated(&edge.file_path, edge.target_name.as_ref()?, !constructed)
    {
        return None;
    }
    if meta.contains_key("ts_module_keys")
        && targets
            .overrides
            .blocks(&edge.file_path, edge.target_name.as_ref()?)
    {
        return None;
    }
    if meta
        .get("js_required_keys")
        .is_some_and(|proof| !targets.current_keys(proof))
    {
        return None;
    }
    // The candidate projection does not establish inheritance across
    // files. An external JS/TS method could override this declaration;
    // reconsider that veto on incremental additions and removals.
    if let Some(proof) = meta.get("ts_symbol_proof") {
        if !targets.confirms_keys(proof) {
            return None;
        }
    } else if !constructed
        && !meta.contains_key("ts_module_keys")
        && candidates.iter().any(|n| {
            n.kind == NodeKind::Method
                && n.file_path != edge.file_path
                && matches!(
                    n.language,
                    Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Jsx
                )
                && !targets
                    .declarations
                    .get(&edge.file_path)
                    .zip(targets.declarations.get(&n.file_path))
                    .is_some_and(|(a, b)| a.overrides.distinct(id, &b.overrides, &n.id))
                && !event_owner.is_some_and(|(owner, _)| {
                    targets
                        .declarations
                        .get(&n.file_path)
                        .and_then(|d| d.overrides.event_owner.as_ref())
                        .is_some_and(|(peer, ids)| {
                            peer != owner && ids.binary_search(&n.id).is_ok()
                        })
                })
        })
    {
        return None;
    }
    candidates
        .iter()
        .copied()
        .find(|n| n.id == *id && n.file_path == edge.file_path && n.kind == NodeKind::Method)
}

#[cfg(test)]
mod traversal_tests {
    use super::*;
    use crate::indexer::parser::CodeParser;

    #[test]
    fn scanner_preserves_sibling_order_and_exact_parents() {
        let wide = (0..160)
            .map(|i| format!("const x{i} = f({i}); /* {i} */\n"))
            .collect::<String>();
        for (lang, text) in [
            (Language::TypeScript, "import type { A } from './a'; function outer({n: [f = use]}, ...rest: A[]) { function g(f: A) { f(); } return rest.map(x=>g(x)) }"),
            (Language::JavaScript, "/* leading */ class C { #x = 0; go() { this.f?.(); const {run:r} = require('./a'); r('🌲') } }"),
            (Language::Tsx, "export const View = ({ x }: V) => <button onClick={() => go(x)}>link</button>;"),
            (Language::JavaScript, "function broken(arg{ const x = ; while( ! ) { f() } "),
            (Language::TypeScript, &wide),
        ] {
            let tree = CodeParser::new().parse(text, lang).unwrap();
            let root = tree.root_node();
            let mut old = vec![root];
            let mut visited = 0;
            for (node, parent) in with_parent(root) {
                assert_eq!(old.pop(), Some(node));
                assert_eq!(node.parent(), parent, "{}", node.kind());
                old.extend(named(node));
                visited += 1;
            }
            assert!(old.is_empty() && visited > 3);
        }
    }
}
