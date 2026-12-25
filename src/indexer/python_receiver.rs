//! Narrow Python receiver bindings. Compute syntax facts once per changed
//! file. A receiver hint becomes static only against a still-eligible direct
//! method of that exact file/class. Runtime dispatch remains outside the graph.
use crate::types::{CodeEdge, CodeNode, NodeKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use tree_sitter::{Node, Tree};

#[path = "python_annotations.rs"]
mod annotations;
#[path = "python_context.rs"]
pub(crate) mod context;
#[path = "python_copies.rs"]
mod copies;
#[path = "python_dataclasses.rs"]
mod dataclasses;
#[path = "python_fields.rs"]
mod fields;
#[path = "python_mutations.rs"]
mod mutations;
#[path = "python_own.rs"]
mod own;
#[path = "python_projection.rs"]
pub(crate) mod projection;
#[path = "python_review.rs"]
pub(crate) mod review;
#[path = "python_review_sites.rs"]
pub(crate) mod review_sites;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ChildInit {
    module: String,
    parent: String,
    methods: BTreeMap<String, u32>,
}

#[derive(Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Declarations {
    // A declaration is usable only if its class binding is unique and
    // neither it nor the method is a decorated/dynamic replacement.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    factories: fields::Factories,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    origins: projection::Origins,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    mixins: BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    derived: BTreeMap<String, own::Derived>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    syntax_gap: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    derived_blocks: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    derived_writes: Vec<String>,
    // A separate proof avoids making child methods generally eligible.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    plain: BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    initializers: BTreeMap<String, ChildInit>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    patched: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    package_rewrites: Vec<(String, String)>,
    // The stdlib decorator leaves a class object intact. Revalidate
    // against the complete repository module set after every refresh.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    typing_final: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    dataclasses: Vec<String>,
    methods: Vec<(String, String, u32)>,
    blocked: Vec<(String, String)>,
    // Public name -> (module locator, original name). Only explicit, unique
    // top-level from-imports in a package initializer are eligible.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    export_lines: BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    package_exports: BTreeMap<String, (String, String)>,
}

impl Declarations {
    pub(super) fn needs_complete_graph(&self) -> bool {
        !self.derived.is_empty()
    }
}

#[derive(Default)]
pub(super) struct File {
    pub declarations: Declarations,
    projections: HashMap<String, String>,
    packages: HashMap<String, String>,
    field_owners: HashMap<String, (String, String)>,
    calls: HashMap<String, (String, String, &'static str)>,
}

#[derive(Default)]
pub(super) struct Targets {
    pub(super) own_incomplete: bool,
    derived_blocks: HashSet<String>,
    derived_writes: HashSet<String>,
    mixins: HashMap<(String, String), Vec<String>>,
    derived: HashMap<(String, String), own::Derived>,
    typing_final: HashSet<(String, String)>,
    dataclasses: HashSet<(String, String)>,
    allowed: HashSet<(String, String, u32)>,
    plain: HashMap<(String, String), Vec<String>>,
    initializers: HashMap<(String, String), ChildInit>,
    patched: HashSet<String>,
    package_rewrites: HashSet<(String, String)>,
    blocked: HashSet<(String, String)>,
    paths: HashSet<String>,
    factories: HashMap<String, fields::Factories>,
    origins: HashMap<String, projection::Origins>,
    export_lines: HashMap<String, BTreeMap<String, u32>>,
    exports: HashMap<String, BTreeMap<String, (String, String)>>,
    public_names: HashMap<String, HashSet<String>>,
}

impl Targets {
    pub fn add(&mut self, path: &str, d: &Declarations) {
        self.own_incomplete |= d.syntax_gap;
        self.derived_blocks.extend(d.derived_blocks.iter().cloned());
        self.derived_writes.extend(d.derived_writes.iter().cloned());
        self.mixins.extend(
            d.mixins
                .iter()
                .map(|(k, v)| ((path.to_string(), k.clone()), v.clone())),
        );
        self.derived.extend(
            d.derived
                .iter()
                .map(|(k, v)| ((path.to_string(), k.clone()), v.clone())),
        );
        self.typing_final.extend(
            d.typing_final
                .iter()
                .map(|name| (path.to_owned(), name.clone())),
        );
        self.dataclasses.extend(
            d.dataclasses
                .iter()
                .map(|name| (path.to_owned(), name.clone())),
        );
        for (class, method, line) in &d.methods {
            self.allowed
                .insert((path.to_owned(), format!("{class}.{method}"), *line));
        }
        self.blocked.extend(d.blocked.iter().cloned());
        self.patched.extend(d.patched.iter().cloned());
        self.package_rewrites
            .extend(d.package_rewrites.iter().cloned());
        self.plain.extend(
            d.plain
                .iter()
                .map(|(k, v)| ((path.to_string(), k.clone()), v.clone())),
        );
        self.initializers.extend(
            d.initializers
                .iter()
                .map(|(k, v)| ((path.to_string(), k.clone()), v.clone())),
        );
        self.paths.insert(path.to_owned());
        if !d.origins.is_empty() {
            self.origins.insert(path.into(), d.origins.clone());
        }
        if !d.factories.is_empty() {
            self.factories.insert(path.to_owned(), d.factories.clone());
        }
        if !d.export_lines.is_empty() {
            self.export_lines
                .insert(path.into(), d.export_lines.clone());
        }
        if !d.package_exports.is_empty() {
            self.exports
                .insert(path.to_owned(), d.package_exports.clone());
            for (public, (_, declared)) in &d.package_exports {
                if public != declared {
                    self.public_names
                        .entry(declared.clone())
                        .or_default()
                        .insert(public.clone());
                }
            }
        }
    }

    fn shadows_typing(&self) -> bool {
        [
            "typing.py",
            "src/typing.py",
            "typing/__init__.py",
            "src/typing/__init__.py",
        ]
        .iter()
        .any(|path| self.paths.contains(*path))
    }
    fn module_file(&self, file: &str) -> Option<String> {
        // Resolve absolute modules against the two supported roots. Relative
        // modules already have a path anchored at the importing package.
        if let Some(parent) = file.strip_prefix("package:") {
            // A bare relative import ('from . import Name') must name a
            // package, never the adjacent same-named module.
            if self.paths.contains(&format!("{parent}.py")) {
                return None;
            }
            return self.paths.get(&format!("{parent}/__init__.py")).cloned();
        }
        let (stem, absolute) = if let Some(m) = file.strip_prefix("import:") {
            (m, true)
        } else if let Some(m) = file.strip_prefix("relative:") {
            (m, false)
        } else {
            return self.paths.get(file).cloned();
        };
        let mut known = ["", "src/"]
            .into_iter()
            .take(if absolute { 2 } else { 1 })
            .flat_map(|root| {
                [
                    format!("{root}{stem}.py"),
                    format!("{root}{stem}/__init__.py"),
                ]
            })
            .filter(|p| self.paths.contains(p));
        let first = known.next()?;
        known.next().is_none().then_some(first)
    }

    fn resolve_class<'a>(&'a self, file: &str, class: &'a str) -> Option<(String, &'a str)> {
        let path = self.module_file(file)?;
        if path == file {
            // A declaration in the current file can be a package-local class.
            return Some((path, class));
        }
        let Some(package) = path.strip_suffix("/__init__.py") else {
            return Some((path, class));
        };
        // A submodule of the same name may replace the package attribute.
        if self.paths.contains(&format!("{package}/{class}.py"))
            || self
                .paths
                .contains(&format!("{package}/{class}/__init__.py"))
        {
            return None;
        }
        let (module, actual) = self.exports.get(&path)?.get(class)?;
        let source = self.module_file(module)?;
        // Never chase transitive re-exports, including cycles.
        (!source.ends_with("/__init__.py")).then_some((source, actual))
    }

    fn patched_class(&self, class: &str) -> bool {
        self.patched.contains(class)
            || self
                .public_names
                .get(class)
                .is_some_and(|aliases| aliases.iter().any(|name| self.patched.contains(name)))
    }

    fn blocked_method(&self, class: &str, method: &str) -> bool {
        let blocked = |class: &str| {
            self.blocked.contains(&(class.to_owned(), "*".into()))
                || self
                    .blocked
                    .contains(&(class.to_owned(), method.to_owned()))
        };
        // A subclass or write through the public alias also affects callers
        // that imported the underlying class directly.
        blocked(class)
            || self
                .public_names
                .get(class)
                .is_some_and(|names| names.iter().any(|name| blocked(name)))
    }

    pub fn resolve<'a>(
        &self,
        edge: &CodeEdge,
        candidates: &[&'a CodeNode],
    ) -> Option<&'a CodeNode> {
        let m = edge.metadata.as_ref()?;
        let file = m.get("python_module")?;
        if m.get("receiver_hint")
            .is_some_and(|v| v.starts_with("python_type_checking"))
            && self.shadows_typing()
        {
            return None;
        }
        let class = m.get("python_class")?;
        let name = edge.target_name.as_ref()?;
        let (mut path, mut class) = self.resolve_class(file, class)?;
        if let Some(owner) = m.get("python_field_owner") {
            let initializer = m.get("python_initializer")?;
            if self.blocked_method(owner, initializer) || self.blocked_method(owner, "__init__") {
                return None;
            }
            if let Some((origin, ty, _)) = self.factories.get(&path).and_then(|f| f.get(class)) {
                (path, class) = self.resolve_class(origin, ty)?;
            }
        }
        if self.shadows_typing() && self.typing_final.contains(&(path.clone(), class.into())) {
            return None;
        }
        if !self.dataclasses.is_empty()
            && self.dataclasses.contains(&(path.clone(), class.into()))
            && [
                "dataclasses.py",
                "src/dataclasses.py",
                "dataclasses/__init__.py",
                "src/dataclasses/__init__.py",
            ]
            .iter()
            .any(|path| self.paths.contains(*path))
        {
            return None;
        }
        if self.blocked_method(class, name) {
            return None;
        }
        let qualified = format!("{class}.{name}");
        let mut exact = candidates.iter().copied().filter(|n| {
            n.kind == NodeKind::Method
                && n.file_path == path
                && n.qualified_name.as_deref() == Some(&qualified)
        });
        let target = exact.next()?;
        if exact.next().is_some() {
            return None;
        }
        if m.get("receiver_hint")
            .is_some_and(|v| v == "python_own_initializer")
        {
            let init = self.initializers.get(&(path, class.into()))?;
            let base = self.module_file(&init.module)?;
            let parent = &init.parent;
            if let Some(pkg) = base.strip_suffix("/__init__.py") {
                if self.paths.contains(&format!("{pkg}/{parent}.py"))
                    || self.paths.contains(&format!("{pkg}/{parent}/__init__.py"))
                {
                    return None;
                }
            }
            let occupied = self.plain.get(&(base, parent.clone()))?;
            if self.patched_class(parent)
                || self.patched_class(class)
                || occupied.iter().any(|n| n == name)
                || init.methods.get(name) != Some(&target.start_line)
            {
                return None;
            }
        } else if let Some(hint) = m
            .get("receiver_hint")
            .filter(|h| matches!(h.as_str(), "python_generic_self" | "python_own_method"))
        {
            if file != &edge.file_path
                || m.get("object").map(String::as_str) != Some("self")
                || !self.own_method(&path, class, target, hint)
            {
                return None;
            }
        } else if !self.allowed.contains(&(path, qualified, target.start_line)) {
            return None;
        }
        Some(target)
    }
}

fn text<'s>(n: Node<'_>, s: &'s str) -> &'s str {
    &s[n.byte_range()]
}
fn kids(n: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..n.named_child_count())
        .filter_map(move |i| n.named_child(i))
        .filter(|c| !c.is_extra())
}
fn field<'s>(n: Node<'_>, k: &str, s: &'s str) -> Option<&'s str> {
    n.child_by_field_name(k).map(|x| text(x, s))
}
fn children_except_scopes<'a>(root: Node<'a>, mut visit: impl FnMut(Node<'a>)) {
    let mut pending = vec![root];
    while let Some(n) = pending.pop() {
        visit(n);
        if !matches!(
            n.kind(),
            "function_definition"
                | "class_definition"
                | "lambda"
                | "generator_expression"
                | "list_comprehension"
                | "set_comprehension"
                | "dictionary_comprehension"
        ) {
            pending.extend(kids(n));
        }
    }
}

struct Call<'s> {
    at: usize,
    position: String,
    object: &'s str,
    constructed: Option<&'s str>,
    method: &'s str,
}

#[derive(Default)]
struct Scope<'s> {
    names: HashMap<&'s str, (&'s str, usize, &'static str)>,
    invalid: HashSet<&'s str>,
    mutations: HashSet<(&'s str, &'s str)>,
    mapping_writes: HashSet<&'s str>,
    calls: Vec<Call<'s>>,
    with_aliases: HashMap<&'s str, Vec<usize>>,
    aliases: Vec<(&'s str, &'s str)>,
    copies: Option<Vec<copies::CopyBinding<'s>>>,
    dynamic: bool,
}
impl<'s> Scope<'s> {
    fn bind(&mut self, key: &'s str, class: &'s str, at: usize, kind: &'static str) {
        // Multiple unconditional assignments to the same simple constructor
        // preserve the declared receiver. Keep the earliest definite store.
        if let Some((previous, start, source)) = self.names.get_mut(key) {
            if kind == "python_constructor" && kind == *source && class == *previous {
                *start = (*start).min(at);
            } else {
                self.invalid.insert(key);
            }
        } else {
            self.names.insert(key, (class, at, kind));
        }
    }
    fn invalidate(&mut self, n: Node<'_>, s: &'s str) {
        let mut pending = vec![n];
        while let Some(n) = pending.pop() {
            match n.kind() {
                "identifier" => {
                    self.invalid.insert(text(n, s));
                }
                "attribute" => self.write_attribute(n, s),
                "subscript" => self.write_subscript(n, s),
                _ => pending.extend(kids(n)),
            }
        }
    }
    fn mutated(&self, obj: &str, method: &str) -> bool {
        self.mutations.contains(&(obj, method)) || self.mutations.contains(&(obj, "*"))
    }
    fn collect_class_changes(
        &self,
        classes: &HashMap<&str, (String, &str)>,
        out: &mut Declarations,
    ) {
        for (obj, method) in &self.mutations {
            if let Some((_, class)) = classes.get(obj) {
                out.blocked.push((class.to_string(), method.to_string()));
                out.patched.push(class.to_string());
            }
        }
    }
    fn collect_call(&mut self, n: Node<'_>, s: &'s str, shadowed: &[&str]) {
        let Some(func) = n.child_by_field_name("function") else {
            return;
        };
        if matches!(
            text(func, s),
            "setattr" | "delattr" | "exec" | "globals" | "locals" | "object.__setattr__"
        ) {
            self.dynamic = true;
            if let Some(arg) = n
                .child_by_field_name("arguments")
                .and_then(|args| args.named_child(0))
            {
                self.mutations.insert((text(arg, s), "*"));
            }
        }
        if func.kind() != "attribute" {
            return;
        }
        self.method_write(func, s);
        let Some(obj) = func.child_by_field_name("object") else {
            return;
        };
        let Some(token) = func.child_by_field_name("attribute") else {
            return;
        };
        let (object, constructed) = match obj.kind() {
            "identifier" => (text(obj, s), None),
            "call" => {
                let Some(c) = obj
                    .child_by_field_name("function")
                    .filter(|c| c.kind() == "identifier")
                else {
                    return;
                };
                ("", Some(text(c, s)))
            }
            _ => return,
        };
        if shadowed.contains(&constructed.unwrap_or(object)) {
            return;
        }
        if let Some(position) = super::extractor::token_position(token, s.as_bytes()) {
            self.calls.push(Call {
                at: n.start_byte(),
                position,
                object,
                constructed,
                method: text(token, s),
            });
        }
    }

    // A single eager comprehension has one local target pattern. Keep its
    // stores out of the enclosing function and discard shadowed calls. A
    // generator only evaluates its first iterable at construction time.
    fn collect_comprehension(&mut self, n: Node<'_>, s: &'s str) {
        let mut clauses = kids(n).filter(|c| c.kind() == "for_in_clause");
        let Some(clause) = clauses.next() else { return };
        if clauses.next().is_some() || clause.child(0).is_some_and(|c| c.kind() == "async") {
            return;
        }
        let Some(left) = clause.child_by_field_name("left") else {
            return;
        };
        let mut names = Vec::new();
        let mut pending = vec![left];
        while let Some(target) = pending.pop() {
            match target.kind() {
                "identifier" => names.push(text(target, s)),
                "pattern_list" | "tuple_pattern" | "list_pattern" => pending.extend(kids(target)),
                _ => return,
            }
        }
        let start = self.calls.len();
        let Some(iterable) = clause.child_by_field_name("right") else {
            return;
        };
        if n.kind() == "generator_expression" {
            pending.push(iterable);
        } else {
            pending.extend(kids(n));
        }
        while let Some(inner) = pending.pop() {
            match inner.kind() {
                // The iterable sees the enclosing scope, even for "for x in x.f()".
                // In the body and filters, ignore only the rebound receivers.
                "call" => {
                    let shadowed = if iterable.byte_range().contains(&inner.start_byte()) {
                        &[][..]
                    } else {
                        names.as_slice()
                    };
                    self.collect_call(inner, s, shadowed);
                }
                "lambda"
                | "generator_expression"
                | "list_comprehension"
                | "set_comprehension"
                | "dictionary_comprehension" => {
                    self.calls.truncate(start);
                    return;
                }
                _ => {}
            }
            pending.extend(kids(inner));
        }
    }

    fn collect(&mut self, body: Node<'_>, s: &'s str) {
        self.collect_except(body, s, None);
    }

    // Receiver review can validate one constructor store separately.
    // Visit its RHS and every other store with normal shadowing rules.
    fn collect_except(&mut self, body: Node<'_>, s: &'s str, store: Option<Node<'_>>) {
        self.walk_scope(body, s, store, 0)
    }
    fn walk_scope(&mut self, body: Node<'_>, s: &'s str, store: Option<Node<'_>>, depth: u8) {
        children_except_scopes(body, |n| {
            if Some(n) == store {
                return;
            }
            if matches!(
                n.kind(),
                "assignment" | "named_expression" | "for_statement"
            ) {
                self.link_store(n, s);
            }
            if body.kind() == "block"
                && matches!(
                    n.kind(),
                    "function_definition" | "class_definition" | "lambda"
                )
            {
                self.captured_writes(n, s, depth);
            }
            match n.kind() {
                "assignment" => {
                    let Some(left) = n.child_by_field_name("left") else {
                        return;
                    };
                    if left.kind() == "identifier"
                        && n.parent().and_then(|p| p.parent()) == Some(body)
                    {
                        if let Some(ctor) = n
                            .child_by_field_name("right")
                            .filter(|x| x.kind() == "call")
                            .and_then(|x| x.child_by_field_name("function"))
                            .filter(|x| x.kind() == "identifier")
                        {
                            if field(n, "type", s).is_some_and(|ty| ty != text(ctor, s)) {
                                self.invalidate(left, s);
                                return;
                            }
                            self.bind(
                                text(left, s),
                                text(ctor, s),
                                n.end_byte(),
                                "python_constructor",
                            );
                            return;
                        }
                    }
                    if !self.record_copy(body, n, left, s) {
                        self.invalidate(left, s);
                    }
                }
                "function_definition" | "class_definition" | "named_expression" => {
                    if let Some(name) = field(n, "name", s) {
                        self.invalid.insert(name);
                    }
                }
                "for_statement" | "for_in_clause" | "augmented_assignment" => {
                    if let Some(x) = n.child_by_field_name("left") {
                        self.invalidate(x, s)
                    }
                }
                "as_pattern" => {
                    if let Some(x) = n.child_by_field_name("alias") {
                        // A top-level with-as is a definite store. An explicit
                        // constructor after it supersedes this binding. Another
                        // with-as ends that interval, even after the block exits.
                        if let Some(block) = n
                            .parent()
                            .and_then(|item| item.parent())
                            .and_then(|clause| clause.parent())
                            .filter(|stmt| {
                                stmt.kind() == "with_statement" && stmt.parent() == Some(body)
                            })
                        {
                            let key = text(x, s);
                            if key.chars().all(|ch| ch.is_alphanumeric() || ch == '_') {
                                self.with_aliases
                                    .entry(key)
                                    .or_default()
                                    .push(block.start_byte());
                                return;
                            }
                        }
                        self.invalidate(x, s)
                    }
                }
                "global_statement" => {
                    for key in kids(n) {
                        self.mutations.insert((text(key, s), "*"));
                    }
                    self.invalidate(n, s);
                }
                // The Python grammar also accepts `type(obj).method = ...`
                // as the soft keyword followed by a type attribute. Check
                // the target in either parse, never the alias value.
                "type_alias_statement" => {
                    if let Some(lhs) = n.child_by_field_name("left") {
                        self.invalidate(lhs, s);
                    }
                }
                "nonlocal_statement" | "delete_statement" | "case_pattern" => self.invalidate(n, s),
                "import_from_statement" if kids(n).any(|c| c.kind() == "wildcard_import") => {
                    // Conditional wildcard imports can overwrite earlier bindings.
                    self.dynamic = true;
                }
                "import_statement" | "import_from_statement" => self.invalidate(n, s),
                "call" => self.collect_call(n, s, &[]),
                // A walrus in a comprehension can bind in the outer scope.
                "generator_expression"
                | "list_comprehension"
                | "set_comprehension"
                | "dictionary_comprehension" => {
                    if text(n, s).contains(":=") {
                        self.dynamic = true;
                    } else {
                        self.collect_comprehension(n, s);
                    }
                }
                _ => {}
            }
        });
        self.propagate_writes();
    }
}

/// Canonical module key for the bounded Python candidate-file lookup.
/// Do not turn a package import into a dependency on each exported symbol.
pub(super) fn module_key(path: &str, specifier: &str) -> Option<String> {
    if !specifier.starts_with('.') {
        return Some(specifier.to_owned());
    }
    let module = module_path(path, specifier)?;
    let (_, stem) = module.split_once(':')?;
    if stem == "src" {
        return None;
    }
    Some(stem.strip_prefix("src/").unwrap_or(stem).replace('/', "."))
}

fn module_path(path: &str, module: &str) -> Option<String> {
    if module.starts_with('.') {
        let leaf = module.trim_start_matches('.');
        let mut parent = path.rsplit_once('/')?.0;
        // Each extra leading dot ascends exactly one package, never above
        // the repository or the conventional src import root.
        for _ in 1..(module.len() - leaf.len()) {
            parent = parent.rsplit_once('/')?.0;
            if parent == "src" {
                return None;
            }
        }
        return Some(if leaf.is_empty() {
            format!("package:{parent}")
        } else {
            format!("relative:{parent}/{}", leaf.replace('.', "/"))
        });
    }
    Some(format!("import:{}", module.replace('.', "/")))
}

// Class-object escapes invalidate the initializer proof independently of
// ordinary call-site scope. Include nested stores and syntax like (C).m = x.
// Treat an alias as an escape instead of attempting whole-program alias flow.
fn class_escapes(
    root: Node<'_>,
    s: &str,
    classes: &HashMap<&str, (String, &str)>,
    out: &mut Declarations,
) {
    let mut vetoes = own::Vetoes::default();
    let mut pending = vec![root];
    while let Some(n) = pending.pop() {
        pending.extend(kids(n));
        vetoes.observe(n, s);
        let target = match n.kind() {
            "assignment" | "augmented_assignment" | "named_expression" => {
                if let Some(rhs) = n
                    .child_by_field_name("right")
                    .or_else(|| n.child_by_field_name("value"))
                {
                    if let Some((_, key)) = classes.get(text(rhs, s)) {
                        out.patched.push(key.to_string());
                    }
                }
                n.child_by_field_name("left")
            }
            "delete_statement" => Some(n),
            "for_statement" | "for_in_clause" => n.child_by_field_name("left"),
            "call" => n
                .child_by_field_name("arguments")
                .and_then(|args| args.named_child(0))
                .filter(|arg| arg.kind() == "identifier"),
            _ => None,
        };
        if let Some(node) = target {
            let mut lhs = vec![node];
            while let Some(k) = lhs.pop() {
                if k.kind() == "identifier"
                    && k.parent()
                        .is_none_or(|p| p.child_by_field_name("attribute") != Some(k))
                {
                    if let Some((_, key)) = classes.get(text(k, s)) {
                        out.patched.push(key.to_string());
                    }
                }
                lhs.extend(kids(k));
            }
        }
    }
    vetoes.finish(out);
}

// Resolve only the syntactic self sites collected from this initializer.
// The imported parent and its namespace are checked later by Targets.
impl ChildInit {
    fn extract(
        class: &review::Owner<'_, '_>,
        source: &str,
        parent: (&str, &str),
        file: &str,
        name: &str,
        calls: &mut HashMap<String, (String, String, &'static str)>,
    ) -> Option<Self> {
        let sites = class.initial_calls(source)?;
        if sites.is_empty() {
            return None;
        }
        let mut methods = BTreeMap::new();
        for (pos, key, line) in sites {
            methods.insert(key.to_string(), line);
            calls.insert(
                pos,
                (file.to_owned(), name.to_owned(), "python_own_initializer"),
            );
        }
        Some(Self {
            module: parent.0.to_owned(),
            parent: parent.1.to_owned(),
            methods,
        })
    }
}

impl File {
    pub fn extract(path: &str, s: &str, tree: &Tree) -> Self {
        let mut out = Self::default();
        let root = tree.root_node();
        if root.has_error() {
            out.declarations.syntax_gap = true;
            return out;
        }
        let mut classes = HashMap::new();
        let mut module = Scope::default();
        let mut functions = Vec::new();
        let mut owners = Vec::new();
        let mut finals = HashSet::new();
        let mut data_classes = HashSet::new();
        let dataclasses_import = dataclasses::module_import(root, s);
        let mut star_import = false;
        for stmt in kids(root) {
            match stmt.kind() {
                "class_definition" => {
                    let Some(name) = field(stmt, "name", s) else {
                        continue;
                    };
                    if classes.insert(name, (path.to_owned(), name)).is_some() {
                        module.invalid.insert(name);
                    }
                    owners.push((stmt, name));
                }
                "decorated_definition" => {
                    if let Some(def) = stmt
                        .child_by_field_name("definition")
                        .filter(|n| n.kind() == "class_definition")
                    {
                        if let Some(name) = field(def, "name", s) {
                            owners.push((def, name));
                            let qualified = dataclasses_import
                                .is_some_and(|end| end <= stmt.start_byte())
                                && kids(stmt)
                                    .map(|n| text(n, s))
                                    .eq(["@dataclasses.dataclass", text(def, s)]);
                            let direct =
                                classes.get("dataclass").is_some_and(|(module, actual)| {
                                    module == "import:dataclasses" && *actual == "dataclass"
                                }) && kids(stmt)
                                    .map(|n| text(n, s))
                                    .eq(["@dataclass", text(def, s)]);
                            if (qualified || direct)
                                && def.child_by_field_name("superclasses").is_none()
                                && dataclasses::ordinary_slots(def, s, qualified)
                            {
                                if classes.insert(name, (path.to_owned(), name)).is_some() {
                                    module.invalid.insert(name);
                                }
                                data_classes.insert(name);
                                continue;
                            }
                            // @typing.final is not a proof of closed-world
                            // dispatch. Keep every ordinary write and subclass veto.
                            if classes.get("final").is_some_and(|(module, actual)| {
                                module == "import:typing" && *actual == "final"
                            }) && def.child_by_field_name("superclasses").is_none()
                                && kids(stmt).map(|n| text(n, s)).eq(["@final", text(def, s)])
                            {
                                if classes.insert(name, (path.to_owned(), name)).is_some() {
                                    module.invalid.insert(name);
                                }
                                finals.insert(name);
                                continue;
                            }
                        }
                    }
                    module.collect(stmt, s);
                }
                "function_definition" => {
                    functions.push((stmt, None));
                    module.collect(stmt, s);
                }
                "import_from_statement" => {
                    if kids(stmt).any(|c| c.kind() == "wildcard_import") {
                        // A star import may hide every name already in scope,
                        // but cannot replace a later explicit declaration.
                        star_import = true;
                        module.invalid.extend(classes.keys().copied());
                        continue;
                    }
                    let Some(origin) =
                        field(stmt, "module_name", s).and_then(|m| module_path(path, m))
                    else {
                        module.invalidate(stmt, s);
                        continue;
                    };
                    let mut cursor = stmt.walk();
                    for item in stmt.children_by_field_name("name", &mut cursor) {
                        let actual = field(item, "name", s).unwrap_or_else(|| text(item, s));
                        let local = field(item, "alias", s).unwrap_or(actual);
                        if classes.insert(local, (origin.clone(), actual)).is_some() {
                            module.invalid.insert(local);
                        }
                    }
                }
                _ => module.collect(stmt, s),
            }
        }
        if !finals.is_empty() {
            if star_import
                || !fields::unshadowed(&module, "final")
                || module.aliases.iter().any(|(_, n)| *n == "final")
            {
                module.invalid.extend(finals);
            } else {
                out.declarations.typing_final = finals.into_iter().map(str::to_owned).collect();
                out.declarations.typing_final.sort_unstable();
            }
        }
        if !data_classes.is_empty() {
            if star_import
                || ["property", "dict", "list", "set"]
                    .iter()
                    .any(|n| classes.contains_key(n) || !fields::unshadowed(&module, n))
                || !fields::unshadowed(&module, "dataclass")
                || module.aliases.iter().any(|(_, n)| *n == "dataclass")
            {
                module.invalid.extend(data_classes.drain());
            } else {
                out.declarations.dataclasses =
                    data_classes.iter().map(|s| (*s).to_owned()).collect();
                out.declarations.dataclasses.sort_unstable();
            }
        }
        let types = annotations::Annotations::collect(path, root, s);
        let d = &mut out.declarations;
        d.package_rewrites = review::package::replacements(path, root, s);
        module.collect_class_changes(&classes, d);
        class_escapes(root, s, &classes, d);
        if path.ends_with("/__init__.py") && !module.dynamic {
            for (&name, (origin, actual)) in &classes {
                if origin != path
                    && !module.invalid.contains(name)
                    && !module.names.contains_key(name)
                    && !module.with_aliases.contains_key(name)
                {
                    d.package_exports
                        .insert(name.to_owned(), (origin.clone(), actual.to_string()));
                }
            }
            d.export_lines = review::package::export_lines(root, s, &d.package_exports);
        }
        for (owner, name) in owners {
            if owner.parent() == Some(root) && fields::unshadowed(&module, name) {
                if !star_import {
                    if owner.child_by_field_name("superclasses").is_none() {
                        if let Some(mixin) = own::mixin(owner, s) {
                            d.mixins.insert(name.into(), mixin);
                        }
                    } else if let Some(child) =
                        own::child(owner, s, path, name, (&module, &classes), &mut out.calls)
                    {
                        d.derived.insert(name.into(), child);
                    }
                }
                if let Some(class) = review::plain_class(owner, s) {
                    if let Some(base) = class.base_name() {
                        if let Some((origin, parent)) = classes.get(base).filter(|(origin, _)| {
                            origin != path && fields::unshadowed(&module, base)
                        }) {
                            if let Some(init) = ChildInit::extract(
                                &class,
                                s,
                                (origin, parent),
                                path,
                                name,
                                &mut out.calls,
                            ) {
                                d.initializers.insert(name.to_string(), init);
                            }
                        }
                    } else {
                        d.plain.insert(name.to_string(), class.occupied());
                    }
                }
            }
            if let Some(bases) = owner.child_by_field_name("superclasses") {
                for base in kids(bases) {
                    let spelling = text(base, s)
                        .split('[')
                        .next()
                        .unwrap_or_default()
                        .rsplit('.')
                        .next()
                        .unwrap_or_default();
                    let class = classes
                        .get(spelling)
                        .or_else(|| types.imports.get(spelling))
                        .map_or(spelling, |c| c.1);
                    d.blocked.push((class.into(), "*".into()));
                }
                // Inheritance does not change the lexical origin of local
                // constructors. General self dispatch remains unbound here.
                if let Some(body) = owner.child_by_field_name("body") {
                    for member in kids(body).filter(|n| n.kind() == "function_definition") {
                        functions.push((member, None));
                    }
                }
                continue;
            }
            let Some(body) = owner.child_by_field_name("body") else {
                continue;
            };
            let mut class_body = Scope::default();
            let mut methods = Vec::new();
            for member in kids(body) {
                if member.kind() == "function_definition" {
                    if let Some(method) = field(member, "name", s) {
                        methods.push((member, method));
                        functions.push((member, Some(name)));
                    }
                } else {
                    if data_classes.contains(name) && member.kind() == "decorated_definition" {
                        if let Some(getter) = member.child_by_field_name("definition") {
                            functions.push((getter, Some(name)));
                        }
                    }
                    class_body.collect(member, s);
                }
            }
            if !classes.contains_key(name)
                || module.dynamic
                || module.invalid.contains(name)
                || module.names.contains_key(name)
                || module.with_aliases.contains_key(name)
                || class_body.dynamic
                || methods
                    .iter()
                    .any(|(_, m)| matches!(*m, "__getattribute__" | "__new__" | "__setattr__"))
            {
                continue;
            }
            for (func, method) in methods {
                if class_body.invalid.contains(method) || class_body.names.contains_key(method) {
                    continue;
                }
                if first_self(func, s) {
                    d.methods.push((
                        name.into(),
                        method.into(),
                        func.start_position().row as u32 + 1,
                    ));
                }
            }
        }
        let mut owner_shadows = HashMap::new();
        for (func, owner) in functions {
            let Some(body) = func.child_by_field_name("body") else {
                continue;
            };
            let mut scope = Scope::default();
            let Some(params) = func.child_by_field_name("parameters") else {
                continue;
            };
            let mut shadows = None;
            for param in kids(params) {
                if param.kind() == "typed_parameter"
                    && param
                        .named_child(0)
                        .is_some_and(|n| n.kind() == "identifier")
                {
                    let Some(class) = field(param, "type", s) else {
                        continue;
                    };
                    let Some(key) = param.named_child(0) else {
                        continue;
                    };
                    if text(key, s) == "self" {
                        scope.invalidate(key, s);
                        continue;
                    }
                    types.parameter(&mut scope, text(key, s), class);
                } else if param.kind() == "identifier"
                    && text(param, s) == "self"
                    && owner.is_some()
                    && first_self(func, s)
                {
                    scope.bind("self", owner.unwrap(), 0, "python_self");
                } else {
                    scope.invalidate(param, s);
                }
            }
            scope.copies = Some(Vec::new());
            scope.collect(body, s);
            scope.resolve_copies();
            scope.collect_class_changes(&classes, d);
            scope.collect_class_changes(&types.imports, d);
            if let Some(class) = owner {
                for (obj, method) in &scope.mutations {
                    if *obj == "self" {
                        d.blocked.push((class.into(), method.to_string()));
                    }
                }
                if scope.dynamic {
                    d.blocked.push((class.into(), "*".into()));
                }
            }
            if scope.dynamic || module.dynamic {
                continue;
            }
            for Call {
                at,
                position,
                object: obj,
                constructed,
                method,
            } in &scope.calls
            {
                if scope.invalid.contains(obj) || scope.mutated(obj, method) {
                    continue;
                }
                let (name, from, kind) = if let Some(ctor) = constructed {
                    (*ctor, 0, "python_constructor")
                } else if let Some(binding) = scope.names.get(obj) {
                    *binding
                } else {
                    continue;
                };
                let type_only =
                    matches!(kind, "python_type_checking" | "python_type_checking_alias");
                if (type_only || kind.starts_with("python_forward_annotation"))
                    && annotations::shadowed(func, s, name, &mut shadows, &mut owner_shadows)
                {
                    continue;
                }
                if *at < from
                    || scope.invalid.contains(name)
                    || scope.names.contains_key(name)
                    || scope.mutated(name, method)
                    || scope.with_aliases.contains_key(name)
                    || scope
                        .with_aliases
                        .get(obj)
                        .is_some_and(|stores| stores.iter().any(|t| *t >= from && t <= at))
                    || (!type_only && module.invalid.contains(name))
                    || module.names.contains_key(name)
                    || module.with_aliases.contains_key(name)
                {
                    continue;
                }
                let source = if type_only {
                    types.imports.get(name)
                } else {
                    classes.get(name)
                };
                if let Some((module, class)) = source {
                    out.calls
                        .insert(position.clone(), (module.clone(), class.to_string(), kind));
                }
            }
        }
        d.patched.sort_unstable();
        d.patched.dedup();
        d.blocked.sort_unstable();
        d.blocked.dedup();
        fields::collect(&mut out, root, s, &classes, &module);
        out.projections = review::projected_calls(root, s);
        out.packages = review::package::collect(root, s);
        out
    }
    pub fn annotate(&self, edge: &mut CodeEdge) {
        let Some(metadata) = edge.metadata.as_mut() else {
            return;
        };
        if let Some(raw) = metadata
            .get("call_position")
            .and_then(|at| self.projections.get(at))
        {
            metadata.insert("python_projection".into(), raw.clone());
        }
        if let Some(raw) = metadata
            .get("call_position")
            .and_then(|p| self.packages.get(p))
        {
            metadata.insert("python_package".into(), raw.clone());
        }
        if let Some((path, class, hint)) = metadata
            .get("call_position")
            .and_then(|at| self.calls.get(at))
        {
            if let Some((owner, initializer)) = metadata
                .get("call_position")
                .and_then(|p| self.field_owners.get(p))
            {
                metadata.insert("python_field_owner".into(), owner.clone());
                metadata.insert("python_initializer".into(), initializer.clone());
            }
            metadata.insert("receiver_hint".into(), (*hint).into());
            metadata.insert("python_module".into(), path.clone());
            metadata.insert("python_class".into(), class.clone());
        }
    }
}

fn first_self(func: Node<'_>, s: &str) -> bool {
    func.child_by_field_name("parameters")
        .and_then(|p| p.named_child(0))
        .is_some_and(|p| p.kind() == "identifier" && text(p, s) == "self")
}
