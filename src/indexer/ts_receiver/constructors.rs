//! Resolve `new Name` through its value binding. A class use and a
//! call to an explicit constructor are two views of one source token.
//! Dynamic receivers and reassignments never inherit a global name match.
use super::{
    has, named, relative_module, supported, text, CodeNode, Deserialize, File, HashMap, HashSet,
    Node, NodeKind, Serialize, Targets,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::indexer) struct Class {
    pub(in crate::indexer) id: String,
    pub(in crate::indexer) constructor: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Binding {
    Local(Class),
    Import { stem: String, name: String },
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::indexer) struct Facts {
    locals: HashMap<String, Binding>,
    exports: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    forwarded: HashMap<String, Binding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    surface: Option<Surface>,
}
impl Facts {
    pub(super) fn empty(&self) -> bool {
        self.locals.is_empty()
            && self.exports.is_empty()
            && self.forwarded.is_empty()
            && self.surface.is_none()
    }
}

#[derive(Default)]
pub(super) struct Modules {
    files: HashMap<String, Facts>,
    paths: HashMap<String, String>,
}

type Map<'a> = HashMap<&'a str, Option<Binding>>;
fn unique<'s, T>(map: &mut HashMap<&'s str, Option<T>>, k: &'s str, v: Option<T>) {
    map.entry(k).and_modify(|e| *e = None).or_insert(v);
}
fn spec(stmt: Node<'_>, path: &str, s: &str) -> Option<String> {
    let literal = text(stmt.child_by_field_name("source")?, s);
    if literal.len() < 3 || has(stmt, &["import_attribute", "assert_clause"]) {
        return None;
    }
    let arg = &literal[1..literal.len() - 1];
    // JS imports require the exact suffix. A TS runtime .js specifier
    // cannot choose a directory or a competing source at the same stem.
    if super::javascript(path) {
        return relative_module(path, arg);
    }
    if matches!(arg, "." | ".." | "./" | "../")
        || arg.ends_with('/')
        || arg.ends_with("/.")
        || arg.ends_with("/..")
    {
        let dir = arg.strip_suffix('/').unwrap_or(arg);
        return relative_module(path, &format!("{dir}/index")).map(|p| format!("{p}/"));
    }
    if arg.ends_with(".js") {
        return relative_module(path, arg).map(|p| format!("{p}.js"));
    }
    relative_module(path, arg).or_else(|| {
        super::typed::dotted_stem(arg)
            .then(|| relative_module(path, &format!("{arg}.js")))
            .flatten()
    })
}
fn imports<'a>(stmt: Node<'_>, path: &str, s: &'a str, locals: &mut Map<'a>) {
    let Some(clause) = named(stmt).find(|n| n.kind() == "import_clause") else {
        return;
    };
    let stem = (!has(stmt, &["type"]))
        .then(|| spec(stmt, path, s))
        .flatten();
    let bind = |name: &str| {
        stem.as_ref().map(|stem| Binding::Import {
            stem: stem.clone(),
            name: name.to_owned(),
        })
    };
    for part in named(clause) {
        match part.kind() {
            "identifier" => unique(locals, text(part, s), bind("default")),
            "namespace_import" => {
                if let Some(id) = named(part).find(|n| n.kind() == "identifier") {
                    unique(locals, text(id, s), None)
                }
            }
            "named_imports" => {
                for it in named(part) {
                    let Some(key) = it.child_by_field_name("name") else {
                        continue;
                    };
                    let k = text(it.child_by_field_name("alias").unwrap_or(key), s);
                    let slot = if has(it, &["type"]) || key.kind() != "identifier" {
                        None
                    } else {
                        bind(text(key, s))
                    };
                    unique(locals, k, slot);
                }
            }
            _ => (),
        }
    }
}

fn location(n: Node<'_>) -> (u32, u32) {
    let p = n.start_position();
    (p.row as u32 + 1, p.column as u32)
}
pub(super) fn value_binding(id: Node<'_>) -> bool {
    let mut n = id;
    while let Some(p) = n.parent() {
        return match p.kind() {
            "shorthand_property_identifier_pattern"
            | "using_declaration"
            | "variable_declarator"
            | "class"
            | "class_declaration"
            | "function_expression"
            | "generator_function"
            | "function_declaration"
            | "generator_function_declaration"
            | "enum_declaration"
            | "abstract_class_declaration"
            | "import_require_clause"
            | "import_alias" => {
                p.child_by_field_name("name") == Some(n) || p.kind().starts_with("import_")
            }
            "internal_module" | "module" => p.child_by_field_name("name") == Some(n),
            "required_parameter" | "optional_parameter" => {
                p.child_by_field_name("pattern") == Some(n)
            }
            "formal_parameters" | "update_expression" => true,
            "catch_clause" | "arrow_function" => p.child_by_field_name("parameter") == Some(n),
            "for_in_statement" | "assignment_expression" | "augmented_assignment_expression" => {
                p.child_by_field_name("left") == Some(n)
            }
            "assignment_pattern" | "object_assignment_pattern"
                if p.child_by_field_name("left") == Some(n) =>
            {
                n = p;
                continue;
            }
            "pair_pattern" if p.child_by_field_name("value") == Some(n) => {
                n = p;
                continue;
            }
            "object_pattern"
            | "rest_pattern"
            | "array_pattern"
            | "parenthesized_expression"
            | "as_expression"
            | "type_assertion"
            | "non_null_expression"
            | "satisfies_expression" => {
                n = p;
                continue;
            }
            _ => false,
        };
    }
    false
}

/// Narrow workarounds for missing productions in the TS grammar. Reparse
/// a byte- and line-aligned view and require it to be completely clean.
/// Never index an inferred symbol or use a repaired call position.
pub(super) fn checked_view(
    root: Node<'_>,
    s: &str,
    separators: Option<&[usize]>,
) -> Option<tree_sitter::Tree> {
    let mut bytes = s.as_bytes().to_vec();
    if let Some(gaps) = separators {
        // Insert an ASI separator in existing indentation, not a newline.
        for &pos in gaps {
            let at = pos.checked_sub(1)?;
            if !matches!(bytes[at], b' ' | b'\t') {
                return None;
            }
            bytes[at] = b';';
        }
    } else {
        // A type-only wildcard exports no values. Keep the module and
        // literal intact. Reject every other malformed top-level statement.
        for n in named(root).filter(|n| n.has_error()) {
            if n.kind() != "export_statement" || n.start_position().row != n.end_position().row {
                return None;
            }
            let literal = n.child_by_field_name("source")?;
            let tail = s.get(literal.end_byte()..n.end_byte())?;
            let prefix = s.get(n.start_byte()..literal.start_byte())?;
            if prefix != "export type * from "
                || !matches!(tail, "" | ";")
                || literal.has_error()
                || literal.kind() != "string"
            {
                return None;
            }
            let start = n.start_byte() + "export ".len();
            bytes[start..start + 6].copy_from_slice(b"{    }");
        }
    }
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
        .ok()?;
    let tree = parser.parse(&bytes, None)?;
    (!tree.root_node().has_error()).then_some(tree)
}

/// A type ending in an identifier followed by a generic overload on a
/// new line can be parsed as a single (broken) generic type. Only resolve
/// this ambiguity to inventory competing names on a star-export sibling.
fn overload_surface(root: Node<'_>, path: &str, s: &str) -> Option<Surface> {
    if s.len() > 256 * 1024 || !s.contains("export interface ") {
        return None;
    }
    let gaps: Vec<_> = s
        .match_indices('\n')
        .filter_map(|(nl, _)| {
            let tail = &s[nl + 1..];
            let trimmed = tail.trim_start_matches([' ', '\t']);
            (trimmed.len() < tail.len() && trimmed.starts_with('<'))
                .then_some(s.len() - trimmed.len())
        })
        .take(129)
        .collect();
    if !(2..=128).contains(&gaps.len()) {
        return None;
    }
    // First locate boundaries, discarding separators before the first
    // signature. Validate the final view with *only* internal separators.
    let check = |tree: &tree_sitter::Tree, at: usize| -> Option<bool> {
        let sep = tree.root_node().descendant_for_byte_range(at - 1, at)?;
        let body = sep.parent()?;
        let interface = body.parent()?;
        let next = sep.next_named_sibling()?;
        if sep.kind() != ";"
            || sep.byte_range() != (at - 1..at)
            || body.kind() != "interface_body"
            || interface.kind() != "interface_declaration"
            || interface.parent()?.kind() != "export_statement"
            || next.kind() != "call_signature"
            || next.start_byte() != at
        {
            return None;
        }
        let mut prev = sep.prev_named_sibling();
        while let Some(p) = prev {
            if p.kind() != "comment" {
                return (p.kind() == "call_signature"
                    && p.end_position().row < sep.start_position().row)
                    .then_some(true);
            }
            prev = p.prev_named_sibling();
        }
        Some(false)
    };
    let probe = checked_view(root, s, Some(&gaps))?;
    let mut internal = Vec::new();
    for at in gaps {
        if check(&probe, at)? {
            internal.push(at);
        }
    }
    if internal.is_empty() {
        return None;
    }
    let tree = checked_view(root, s, Some(&internal))?;
    for at in internal {
        if !check(&tree, at)? {
            return None;
        }
    }
    let mut surface = Surface::collect(tree.root_node(), path, s)?;
    if !surface.stars.is_empty() {
        return None;
    }
    surface.inventory_only = true;
    Some(surface)
}

impl File {
    pub(super) fn recover_constructors(
        &mut self,
        root: Node<'_>,
        path: &str,
        s: &str,
        nodes: &[CodeNode],
        separators: Option<&[usize]>,
    ) {
        if !path.ends_with(".ts") {
            return;
        }
        if separators.is_some() || s.contains("export type * from ") {
            if let Some(tree) = checked_view(root, s, separators) {
                self.collect_constructors(tree.root_node(), path, s, nodes);
                return;
            }
        }
        self.declarations.constructors.surface = overload_surface(root, path, s);
    }
    pub(super) fn collect_constructors(
        &mut self,
        root: Node<'_>,
        path: &str,
        s: &str,
        nodes: &[CodeNode],
    ) {
        if !supported(path)
            || path.ends_with(".d.ts")
            || root.has_error()
            || !s.contains("class") && !s.contains("new") && !s.contains("export")
        {
            return;
        }
        self.declarations.constructors.surface = Surface::collect(root, path, s);
        let mut locals = Map::new();
        let mut exports = HashMap::new();
        let mut forwarded = HashMap::new();
        let mut decls = HashSet::new();
        let mut positions = HashMap::new();
        let mut ctor_rows = HashMap::<u32, usize>::new();
        let mut lines = HashMap::new();
        for item in nodes {
            if item.kind == NodeKind::Class
                || item.kind == NodeKind::Method && item.name == "constructor"
            {
                positions.insert((item.start_line, item.start_column), item);
            }
        }
        // A factory can return a closure over a class declared in its
        // body. Accept a file-wide spelling only if every occurrence of
        // new Name falls within that block, after the declaration. A
        // second value binding still vetoes the entire spelling.
        let mut blocks = HashMap::new();
        let nested = named(root)
            .filter_map(|stmt| {
                let f = stmt.child_by_field_name("declaration").unwrap_or(stmt);
                matches!(
                    f.kind(),
                    "function_declaration" | "generator_function_declaration"
                )
                .then(|| f.child_by_field_name("body"))
                .flatten()
            })
            .flat_map(named)
            .filter(|n| n.kind() == "class_declaration");
        for stmt in named(root).chain(nested) {
            if stmt.kind() == "import_statement" {
                imports(stmt, path, s, &mut locals);
                continue;
            }
            let exported = stmt.kind() == "export_statement";
            if exported && !has(stmt, &["type"]) {
                if let Some(list) = named(stmt).find(|n| n.kind() == "export_clause") {
                    let source = stmt.child_by_field_name("source").is_some();
                    let stem = source.then(|| spec(stmt, path, s)).flatten();
                    for it in named(list).filter(|n| !has(*n, &["type"])) {
                        let Some(key) = it.child_by_field_name("name") else {
                            continue;
                        };
                        let name = text(key, s);
                        let alias = text(it.child_by_field_name("alias").unwrap_or(key), s);
                        if source {
                            let binding = stem.as_ref().map(|p| Binding::Import {
                                stem: p.clone(),
                                name: name.to_owned(),
                            });
                            unique(&mut forwarded, alias, binding);
                        } else {
                            unique(&mut exports, alias, Some(name));
                        }
                    }
                }
                if has(stmt, &["default"]) {
                    if let Some(id) = stmt
                        .child_by_field_name("value")
                        .filter(|n| n.kind() == "identifier")
                    {
                        unique(&mut exports, "default", Some(text(id, s)));
                    }
                }
            }
            let cl = if exported {
                let Some(c) = stmt.child_by_field_name("declaration") else {
                    continue;
                };
                c
            } else {
                stmt
            };
            if cl.kind() != "class_declaration" {
                continue;
            }
            let Some(id) = cl.child_by_field_name("name") else {
                continue;
            };
            let name = text(id, s);
            decls.insert(id.id());
            if stmt.parent().is_some_and(|n| n.kind() == "statement_block") {
                blocks.insert(name, cl.end_byte()..stmt.parent().unwrap().end_byte());
            }
            if exported {
                unique(
                    &mut exports,
                    if has(stmt, &["default"]) {
                        "default"
                    } else {
                        name
                    },
                    Some(name),
                );
            }
            let owner = positions
                .get(&location(cl))
                .filter(|n| n.kind == NodeKind::Class && n.name == name);
            let class = owner
                .filter(|_| !has(cl, &["decorator", "declare"]) && !has(stmt, &["decorator"]))
                .map(|owner| {
                    let constructor = cl.child_by_field_name("body").and_then(|body| {
                        let mut methods = named(body).filter(|m| {
                            m.child_by_field_name("name")
                                .is_some_and(|n| text(n, s) == "constructor")
                        });
                        let ctor = methods.next()?;
                        if methods.next().is_some()
                            || ctor.kind() != "method_definition"
                            || has(ctor, &["static", "get", "set", "decorator"])
                            || ctor.child_by_field_name("body").is_none()
                        {
                            return None;
                        }
                        let m = positions.get(&location(ctor))?;
                        if m.kind != NodeKind::Method || m.name != "constructor" {
                            return None;
                        }
                        lines.insert(name, m.start_line);
                        Some(m.id.clone())
                    });
                    Binding::Local(Class {
                        id: owner.id.clone(),
                        constructor,
                    })
                });
            unique(&mut locals, name, class);
        }
        let facts = &mut self.declarations.constructors;
        for (name, slot) in forwarded {
            if exports.remove(name).is_none() {
                if let Some(binding) = slot {
                    facts.forwarded.insert(name.to_owned(), binding);
                }
            }
        }
        if locals.is_empty() {
            return;
        }
        let mut calls = HashSet::new();
        for (n, parent) in super::with_parent(root) {
            match n.kind() {
                "with_statement" => return,
                "method_definition"
                    if n.child_by_field_name("name")
                        .is_some_and(|k| text(k, s) == "constructor") =>
                {
                    *ctor_rows.entry(location(n).0).or_default() += 1;
                }
                "identifier" | "type_identifier" | "shorthand_property_identifier_pattern" => {
                    let k = text(n, s);
                    if k.contains('\\') || k == "eval" {
                        return;
                    }
                    if decls.contains(&n.id()) {
                        continue;
                    }
                    if parent.is_some_and(|p| {
                        p.kind() == "new_expression"
                            && p.child_by_field_name("constructor") == Some(n)
                    }) {
                        if blocks
                            .get(k)
                            .is_some_and(|scope| !scope.contains(&n.start_byte()))
                        {
                            locals.remove(k);
                        } else {
                            calls.insert(k);
                        }
                    } else if locals.contains_key(k)
                        && (n.kind() == "shorthand_property_identifier_pattern" || value_binding(n))
                    {
                        locals.remove(k);
                    }
                }
                _ => (),
            }
        }
        for (export, local) in exports {
            if let Some(local) = local
                .filter(|k| !blocks.contains_key(k) && locals.get(k).is_some_and(Option::is_some))
            {
                facts.exports.insert(export.to_owned(), local.to_owned());
                calls.insert(local);
            }
        }
        for (k, v) in locals {
            if !calls.contains(k) {
                continue;
            }
            if let Some(mut binding) = v {
                if let Binding::Local(c) = &mut binding {
                    // Method IDs collide for two constructors on the same line.
                    if lines.get(k).is_none_or(|n| ctor_rows.get(n) != Some(&1)) {
                        c.constructor = None;
                    }
                }
                facts.locals.insert(k.into(), binding);
            }
        }
    }
}

/// Only traverse a wildcard if every sibling export can be inspected.
/// A known constant, an unsupported class or an explicit alias may hide
/// the wanted value even when that name has no callable entry here.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Surface {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    inventory_only: bool,
    names: Vec<String>,
    stars: Vec<String>,
}
impl Surface {
    fn collect(root: Node<'_>, path: &str, s: &str) -> Option<Self> {
        let mut out = Self::default();
        for stmt in named(root).filter(|n| n.kind() == "export_statement") {
            if has(stmt, &["*"]) && named(stmt).all(|n| n.kind() == "string") {
                if out.stars.len() >= 128 || has(stmt, &["type"]) {
                    return None;
                }
                out.stars.push(spec(stmt, path, s)?);
                continue;
            }
            if has(stmt, &["default"]) {
                out.names.push("default".into());
                continue;
            }
            let mut add = |id: Node<'_>| -> Option<()> {
                if !matches!(id.kind(), "identifier" | "type_identifier")
                    || text(id, s).contains('\\')
                {
                    return None;
                }
                out.names.push(text(id, s).into());
                Some(())
            };
            if let Some(list) = named(stmt).find(|n| n.kind() == "export_clause") {
                for item in named(list).filter(|n| n.kind() != "comment") {
                    if item.kind() != "export_specifier" {
                        return None;
                    }
                    add(item
                        .child_by_field_name("alias")
                        .or_else(|| item.child_by_field_name("name"))?)?;
                }
                continue;
            }
            let decl = stmt.child_by_field_name("declaration")?;
            match decl.kind() {
                "lexical_declaration" | "variable_declaration" => {
                    for it in named(decl).filter(|n| n.kind() != "comment") {
                        if it.kind() != "variable_declarator" {
                            return None;
                        }
                        add(it.child_by_field_name("name")?)?;
                    }
                }
                "class_declaration"
                | "abstract_class_declaration"
                | "function_declaration"
                | "function_signature"
                | "generator_function_declaration"
                | "interface_declaration"
                | "enum_declaration"
                | "type_alias_declaration" => add(decl.child_by_field_name("name")?)?,
                _ => return None,
            }
        }
        if out.names.is_empty() && out.stars.is_empty() {
            return None;
        }
        out.names.sort_unstable();
        Some(out)
    }
    fn contains(&self, name: &str) -> bool {
        self.names
            .binary_search_by(|n| n.as_str().cmp(name))
            .is_ok()
    }
}

impl Modules {
    fn file<'a>(&'a self, current: &str, stem: &str) -> Option<(&'a str, &'a Facts)> {
        let path = if let Some(base) = stem.strip_suffix('/').or_else(|| {
            stem.strip_suffix(".js")
                .filter(|_| !super::javascript(current))
        }) {
            let chosen = self.paths.get(base)?;
            if chosen
                .strip_suffix(".ts")
                .or_else(|| chosen.strip_suffix(".tsx"))
                != Some(base)
            {
                return None;
            }
            chosen.as_str()
        } else if supported(stem) {
            stem
        } else {
            self.paths.get(stem)?.as_str()
        };
        self.files
            .get_key_value(path)
            .map(|(path, facts)| (path.as_str(), facts))
    }

    fn star(&self, path: &str, module: &Facts, name: &str) -> Option<&Class> {
        let surface = module.surface.as_ref()?;
        if name == "default" || surface.contains(name) {
            return None;
        }
        let mut found = None;
        for source in &surface.stars {
            let (_, leaf) = self.file(path, source)?;
            let exports = leaf.surface.as_ref()?;
            if !exports.stars.is_empty() {
                return None;
            }
            if !exports.contains(name) {
                continue;
            }
            if found.is_some() {
                return None;
            }
            let Binding::Local(class) = leaf.locals.get(leaf.exports.get(name)?)? else {
                return None;
            };
            found = Some(class);
        }
        found
    }
}

impl Targets {
    pub(super) fn prepare_constructors(
        &mut self,
        paths: &HashSet<String>,
        changed: &mut HashSet<String>,
        reconsider: bool,
    ) {
        for (p, decl) in &mut self.declarations {
            let facts = std::mem::take(&mut decl.constructors);
            if facts.empty() {
                continue;
            }
            if reconsider {
                changed.extend(facts.locals.keys().cloned());
            }
            self.constructors.files.insert(p.clone(), facts);
            if let Some(stem) = p.strip_suffix(".ts").or_else(|| p.strip_suffix(".tsx")) {
                if p.ends_with(".d.ts") {
                    continue;
                }
                for alias in [Some(stem), stem.strip_suffix("/index")]
                    .into_iter()
                    .flatten()
                {
                    if !self.shadowed_modules.contains(alias)
                        && stem
                            .strip_suffix("/index")
                            .is_none_or(|parent| !self.shadowed_modules.contains(parent))
                        && super::typed::unique_path(paths, p, alias)
                    {
                        self.constructors.paths.insert(alias.to_owned(), p.clone());
                    }
                }
            }
        }
    }
    // Reuse the constructor resolver's inventory of *all* value slots,
    // including uncallable and type-only declarations. Require the exact
    // index path or a unique wildcard leaf with no conflicting siblings.
    pub(super) fn named_leaf(&self, stem: &str, name: &str) -> Option<&str> {
        if stem.is_empty() || name == "default" {
            return None;
        }
        let modules = &self.constructors;
        let (path, file) = modules.file(stem, stem)?;
        let surface = file.surface.as_ref()?;
        if surface.inventory_only {
            return None;
        }
        if surface.contains(name) {
            return Some(path);
        }
        let mut found = None;
        for source in &surface.stars {
            let (target, leaf) = modules.file(path, source)?;
            let exports = leaf.surface.as_ref()?;
            if !exports.stars.is_empty() {
                return None;
            }
            if exports.contains(name) {
                if exports.inventory_only || found.is_some() {
                    return None;
                }
                found = Some(target);
            }
        }
        found
    }
    pub(in crate::indexer) fn constructed_class(
        &self,
        caller: &str,
        name: &str,
    ) -> Option<(&Class, &'static str)> {
        let modules = &self.constructors;
        let mut current = caller;
        let mut file = modules.files.get(caller)?;
        let mut value = file.locals.get(name)?;
        let mut proof = "local_new";
        for _ in 0..=2 {
            match value {
                Binding::Local(c) => return Some((c, proof)),
                Binding::Import { stem, name } => {
                    (current, file) = modules.file(current, stem)?;
                    value = if let Some(forward) = file.forwarded.get(name) {
                        forward
                    } else if let Some(local) = file.exports.get(name) {
                        file.locals.get(local)?
                    } else if proof == "local_new" {
                        return modules
                            .star(current, file, name)
                            .map(|c| (c, "reexported_new"));
                    } else {
                        return None;
                    };
                    proof = if proof == "local_new" {
                        "imported_new"
                    } else {
                        "reexported_new"
                    };
                }
            }
        }
        None
    }
}
