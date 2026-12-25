//! Restricted CommonJS constructor proofs. Never infer a class from the
//! spelling of a local name. A visible escape in any consumer vetoes the
//! entire module, including its self calls, on incremental rebind.
use super::super::extractor::token_position;
use super::{
    common_keys, has, named, returns_value, text, this_call, CodeNode, HashMap, HashSet, Node,
    NodeKind, Targets,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct Class {
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    methods: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    consumers: HashMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unsafe_loader: bool,
}

pub(super) type Sites = HashMap<String, String>;

pub(super) fn single(n: Node<'_>) -> Option<Node<'_>> {
    let mut children = named(n);
    let only = children.next()?;
    children.next().is_none().then_some(only)
}
pub(super) fn identifier(n: Node<'_>) -> bool {
    matches!(
        n.kind(),
        "identifier" | "shorthand_property_identifier" | "shorthand_property_identifier_pattern"
    )
}
pub(super) fn own(name: &str) -> bool {
    !matches!(
        name,
        "constructor"
            | "prototype"
            | "__proto__"
            | "__defineGetter__"
            | "__defineSetter__"
            | "__lookupGetter__"
            | "__lookupSetter__"
            | "then"
    ) && !name.contains('\\')
        && name.len() <= 128
}
fn plain_call(n: Node<'_>) -> bool {
    n.parent().is_some_and(|p| {
        p.kind() == "call_expression"
            && p.child_by_field_name("function") == Some(n)
            && !has(p, &["?.", "optional_chain"])
    }) && !has(n, &["?.", "optional_chain"])
}
fn exporter(
    root: Node<'_>,
    path: &str,
    s: &str,
    nodes: &[CodeNode],
) -> Option<(HashMap<String, String>, Sites)> {
    if !path.ends_with(".js")
        || path == "index.js"
        || path.ends_with("/index.js")
        || !s.contains("module.exports")
        || !s.contains("class")
        || root.has_error()
    {
        return None;
    }
    let mut statements = named(root).filter(|n| {
        !matches!(
            text(*n, s).trim_end_matches(';'),
            "'use strict'" | "\"use strict\""
        )
    });
    let assign = single(statements.next()?)?;
    if statements.next().is_some()
        || assign.kind() != "assignment_expression"
        || text(assign.child_by_field_name("left")?, s) != "module.exports"
    {
        return None;
    }
    let class = assign.child_by_field_name("right")?;
    if class.kind() != "class"
        || named(class).any(|n| n.kind() == "class_heritage")
        || has(class, &["decorator"])
    {
        return None;
    }
    let name = class.child_by_field_name("name")?;
    let body = class.child_by_field_name("body")?;
    if text(name, s) == "require" {
        return None;
    }
    let mut methods = HashMap::new();
    let mut fields = HashSet::new();
    let by_start = nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Method)
        .map(|n| ((n.start_line, n.start_column), n))
        .collect::<HashMap<_, _>>();
    let mut constructor = None;
    for item in named(body) {
        let prop = item.child_by_field_name("name")?;
        if item.kind() != "method_definition"
            || prop.kind() != "property_identifier"
            || has(item, &["static", "get", "set", "decorator"])
        {
            return None;
        }
        let key = text(prop, s);
        if key == "constructor" {
            if constructor.replace(item).is_some() || returns_value(item) {
                return None;
            }
            continue;
        }
        let p = item.start_position();
        let n = by_start
            .get(&(p.row as u32 + 1, p.column as u32))
            .filter(|n| n.name == key)?;
        if !own(key) || methods.insert(key.to_owned(), n.id.clone()).is_some() {
            return None;
        }
    }
    let mut sites = Sites::new();
    let mut reads = Vec::new();
    let mut todo = vec![body];
    while let Some(n) = todo.pop() {
        todo.extend(named(n));
        if identifier(n)
            && (text(n, s) == text(name, s)
                || matches!(text(n, s), "exports" | "module" | "arguments"))
        {
            return None;
        }
        if matches!(
            n.kind(),
            "class" | "class_declaration" | "class_static_block" | "decorator" | "super"
        ) {
            return None;
        }
        if n.kind() != "this" {
            continue;
        }
        let m = n.parent()?;
        let key = m.child_by_field_name("property")?;
        if m.kind() != "member_expression"
            || m.child_by_field_name("object") != Some(n)
            || key.kind() != "property_identifier"
        {
            return None;
        }
        let k = text(key, s);
        let parent = m.parent()?;
        if plain_call(m) && this_call(parent) == Some((body, key)) && methods.contains_key(k) {
            sites.insert(token_position(key, s.as_bytes())?, path.to_owned());
        } else if parent.kind() == "assignment_expression"
            && parent.child_by_field_name("left") == Some(m)
            && own(k)
            && !methods.contains_key(k)
            && parent.child_by_field_name("right")?.kind() == "identifier"
            && parent.parent()?.kind() == "expression_statement"
            && parent.parent()?.parent()? == constructor?.child_by_field_name("body")?
        {
            fields.insert(k);
        } else if parent.kind() == "member_expression"
            && parent.child_by_field_name("object") == Some(m)
        {
            reads.push(k);
        } else {
            return None;
        }
    }
    if reads.iter().any(|k| !fields.contains(k)) {
        return None;
    }
    Some((methods, sites))
}

pub(super) fn declaration<'t>(n: Node<'t>, root: Node<'t>) -> Option<Node<'t>> {
    let var = n.parent()?;
    let decl = var.parent()?;
    if var.kind() != "variable_declarator"
        || var.child_by_field_name("value")? != n
        || decl.kind() != "lexical_declaration"
        || !has(decl, &["const"])
        || decl.parent()? != root
        || single(decl)? != var
    {
        return None;
    }
    var.child_by_field_name("name")
        .filter(|n| n.kind() == "identifier")
}

// Reject loader escapes even outside the immediate importer. Package
// boundaries are not followed. Only a literal relative specifier can
// establish a local class.
fn module_key(path: &str, raw: &str) -> Option<Option<String>> {
    if raw.is_empty()
        || raw.contains(['\\', '?', '#', '%'])
        || raw.contains("//")
        || raw.starts_with('/')
        || raw.starts_with("file:")
        || matches!(raw, "node:module" | "module")
    {
        return None;
    }
    if !raw.starts_with('.') {
        return Some(None);
    }
    if raw.ends_with(".json")
        || raw.ends_with(".mjs")
        || raw.ends_with(".cjs")
        || raw.ends_with(".ts")
        || raw.ends_with(".tsx")
        || raw.ends_with(".jsx")
    {
        return Some(None);
    }
    common_keys::path_for(path, raw).map(Some)
}

type Uses<'s, 't> = HashMap<&'s str, Vec<Node<'t>>>;
fn consumer<'t>(
    root: Node<'t>,
    s: &str,
    module: &str,
    require: Node<'t>,
    uses: &Uses<'_, 't>,
    sites: &mut Sites,
) -> Option<Vec<String>> {
    let local = declaration(require, root)?;
    let names = uses.get(text(local, s))?;
    if names.len() > 64 {
        return None;
    }
    let mut slots = Vec::new();
    for &id in names {
        if id == local {
            continue;
        }
        let init = id.parent()?;
        if init.kind() != "new_expression"
            || init.child_by_field_name("constructor")? != id
            || init.start_byte() < local.end_byte()
        {
            return None;
        }
        if init.parent()?.kind() == "assignment_expression" {
            slots.extend(table_guard(root, s, init, uses)?);
            continue;
        }
        let recv = declaration(init, root)?;
        for &reference in uses.get(text(recv, s))? {
            if reference == recv {
                continue;
            }
            let m = reference.parent()?;
            if m.kind() != "member_expression"
                || m.child_by_field_name("object")? != reference
                || !plain_call(m)
                || reference.start_byte() < init.end_byte()
            {
                return None;
            }
            let key = m.child_by_field_name("property")?;
            if key.kind() != "property_identifier" || !own(text(key, s)) {
                return None;
            }
            slots.push(text(key, s).to_owned());
            sites.insert(token_position(key, s.as_bytes())?, module.to_owned());
        }
    }
    Some(slots)
}

impl Class {
    pub(super) fn exported(&self) -> bool {
        !self.methods.is_empty()
    }
    pub(super) fn empty(&self) -> bool {
        self.methods.is_empty() && self.consumers.is_empty() && !self.unsafe_loader
    }
    pub(super) fn extract(
        &mut self,
        root: Node<'_>,
        path: &str,
        s: &str,
        nodes: &[CodeNode],
        sites: &mut Sites,
    ) {
        if !([
            "module",
            "require",
            "import",
            "from",
            "eval",
            "mainModule",
            "\\u",
            "arguments",
            "createRequire",
            "getBuiltinModule",
            "Function",
        ]
        .iter()
        .any(|k| s.contains(k)))
        {
            return;
        }
        if root.has_error() || root.descendant_count() > 200_000 {
            self.unsafe_loader = true;
            return;
        }
        if let Some((methods, calls)) = exporter(root, path, s, nodes) {
            self.methods = methods;
            sites.extend(calls);
        }
        self.unsafe_loader = self.importers(root, path, s, sites).is_none();
    }
    fn importers(&mut self, root: Node<'_>, path: &str, s: &str, sites: &mut Sites) -> Option<()> {
        let mut todo = vec![(root, false)];
        let mut links = Vec::new();
        let mut uses = Uses::new();
        let candidate = path.ends_with(".js") && s.contains("new") && s.contains("require");
        while let Some((n, inside)) = todo.pop() {
            let in_fn = inside
                || matches!(
                    n.kind(),
                    "method_definition"
                        | "function_declaration"
                        | "function_expression"
                        | "generator_function"
                        | "generator_function_declaration"
                );
            todo.extend(named(n).map(|c| (c, in_fn)));
            if identifier(n) {
                let key = text(n, s);
                if candidate {
                    uses.entry(key).or_default().push(n);
                }
                match key {
                    "require" => {
                        let call = n.parent()?;
                        let raw = common_keys::spec(call, s)?;
                        if let Some(m) = module_key(path, raw)? {
                            links.push((m, call));
                        }
                    }
                    "module" => {
                        let p = n.parent()?;
                        if p.kind() == "unary_expression" && has(p, &["typeof"]) {
                            continue;
                        }
                        if p.kind() != "member_expression" || text(p, s) != "module.exports" {
                            return None;
                        }
                    }
                    "arguments" if !inside => return None,
                    "eval" | "createRequire" | "getBuiltinModule" => return None,
                    _ if key.contains('\\') => return None,
                    _ => {}
                }
            }
            match n.kind() {
                "with_statement" => return None,
                "identifier"
                    if text(n, s) == "Function"
                        && n.parent().is_some_and(|p| {
                            matches!(p.kind(), "call_expression" | "new_expression")
                        }) =>
                {
                    return None
                }
                "property_identifier"
                    if matches!(
                        text(n, s),
                        "require" | "mainModule" | "createRequire" | "getBuiltinModule"
                    ) =>
                {
                    return None
                }
                "string_fragment"
                    if matches!(
                        text(n, s),
                        "require" | "mainModule" | "createRequire" | "getBuiltinModule"
                    ) =>
                {
                    return None
                }
                "export_statement" | "import_statement" | "import" => {
                    let Some(src) = (if n.kind() == "import" {
                        if n.parent()?.kind() != "call_expression" {
                            continue;
                        }
                        Some(single(n.parent()?.child_by_field_name("arguments")?)?)
                    } else {
                        n.child_by_field_name("source")
                    }) else {
                        continue;
                    };
                    if src.kind() != "string" {
                        return None;
                    }
                    if let Some(m) = module_key(path, text(single(src)?, s))? {
                        self.consumers.insert(m, vec![String::new()]);
                    }
                }
                _ => {}
            }
        }
        if links.len() > 512 {
            return None;
        }
        for (module, require) in links {
            if module.len() > 1024 {
                return None;
            }
            let slots = if candidate {
                consumer(root, s, &module, require, &uses, sites)
            } else {
                None
            };
            // An empty key cannot denote an eligible own method.
            self.consumers
                .entry(module)
                .or_default()
                .extend(slots.unwrap_or_else(|| vec![String::new()]));
        }
        for keys in self.consumers.values_mut() {
            keys.sort_unstable();
            keys.dedup();
        }
        Some(())
    }
}

impl Targets {
    pub(super) fn guard_classes(&mut self, bare: &[String], incomplete: bool) {
        self.class_uncertain = incomplete
            || self
                .declarations
                .values()
                .any(|d| d.common.class.unsafe_loader);
        if self.class_uncertain {
            return;
        }
        self.class_veto
            .extend(bare.iter().map(|stem| format!("{stem}.js")));
        for d in self.declarations.values() {
            for (module, keys) in &d.common.class.consumers {
                if self.declarations.get(module).is_some_and(|src| {
                    src.common.class.exported()
                        && keys
                            .iter()
                            .any(|k| !src.common.class.methods.contains_key(k))
                }) {
                    self.class_veto.insert(module.clone());
                }
            }
        }
    }
    pub(super) fn common_method(&self, module: &str, name: &str) -> Option<&str> {
        if self.class_uncertain || self.class_veto.contains(module) {
            return None;
        }
        Some(
            self.declarations
                .get(module)?
                .common
                .class
                .methods
                .get(name)?,
        )
    }
}
// A dynamic call is never emitted. It need not veto *other* sites if a
// closed, literal table limits it to plain own methods. Account for every
// occurrence of the instance, the table, and its callback parameter.
fn table_guard<'t>(
    root: Node<'t>,
    s: &str,
    init: Node<'t>,
    uses: &Uses<'_, 't>,
) -> Option<Vec<String>> {
    let assign = init.parent()?;
    let local = assign.child_by_field_name("left")?;
    if assign.kind() != "assignment_expression"
        || assign.child_by_field_name("right")? != init
        || assign.parent()?.kind() != "expression_statement"
        || local.kind() != "identifier"
    {
        return None;
    }
    let refs = uses.get(text(local, s))?;
    if refs.len() > 32 {
        return None;
    }
    let mut decl = None;
    let mut index = None;
    for &id in refs {
        if id == local {
            continue;
        }
        let p = id.parent()?;
        if p.kind() == "variable_declarator"
            && p.child_by_field_name("name") == Some(id)
            && p.child_by_field_name("value").is_none()
            && has(p.parent()?, &["let"])
        {
            let scope = p.parent()?.parent()?;
            if scope.kind() == "statement_block"
                && scope.byte_range().contains(&init.start_byte())
                && decl.replace((scope, id)).is_some()
            {
                return None;
            }
        }
    }
    let (scope, binding) = decl?;
    if binding.start_byte() >= local.start_byte() {
        return None;
    }
    for &id in refs {
        if id == local || id == binding {
            continue;
        }
        if !scope.byte_range().contains(&id.start_byte()) {
            // Disjoint blocks with their own initializer are checked separately.
            let mut ancestor = id;
            loop {
                let p = ancestor.parent()?;
                if p == root {
                    return None;
                }
                if p.kind() == "statement_block"
                    && !p.byte_range().contains(&scope.start_byte())
                    && named(p).filter_map(single).any(|v| {
                        v.kind() == "variable_declarator"
                            && v.child_by_field_name("name")
                                .is_some_and(|x| text(x, s) == text(local, s))
                    })
                {
                    break;
                }
                ancestor = p;
            }
            continue;
        }
        let m = id.parent()?;
        if m.kind() != "subscript_expression"
            || m.child_by_field_name("object")? != id
            || !plain_call(m)
            || id.start_byte() < init.end_byte()
            || index.replace(m.child_by_field_name("index")?).is_some()
        {
            return None;
        }
    }
    let index = index?;
    let row = index.child_by_field_name("object")?;
    if index.kind() != "member_expression" || row.kind() != "identifier" {
        return None;
    }
    let field = text(index.child_by_field_name("property")?, s);
    let mut cb = index;
    loop {
        cb = cb.parent()?;
        if cb == scope {
            return None;
        }
        if matches!(cb.kind(), "function_expression" | "arrow_function")
            && cb
                .child_by_field_name("parameters")
                .and_then(single)
                .is_some_and(|n| n.kind() == "identifier" && text(n, s) == text(row, s))
        {
            break;
        }
    }
    let arg = single(cb.child_by_field_name("parameters")?)?;
    if uses.get(text(row, s))?.len() > 128 {
        return None;
    }
    for &r in uses.get(text(row, s))? {
        if r == arg || !cb.byte_range().contains(&r.start_byte()) {
            continue;
        }
        let m = r.parent()?;
        if m.kind() != "member_expression"
            || m.child_by_field_name("object")? != r
            || (m != index && !matches!(m.parent()?.kind(), "arguments" | "template_substitution"))
        {
            return None;
        }
    }
    let args = cb.parent()?;
    let call = args.parent()?;
    let member = call.child_by_field_name("function")?;
    let table = member.child_by_field_name("object")?;
    if args.kind() != "arguments"
        || single(args)? != cb
        || call.kind() != "call_expression"
        || member.kind() != "member_expression"
        || text(member.child_by_field_name("property")?, s) != "forEach"
        || table.kind() != "identifier"
    {
        return None;
    }
    if uses.get(text(table, s))?.len() > 16 {
        return None;
    }
    let mut literal = None;
    for &reference in uses.get(text(table, s))? {
        let p = reference.parent()?;
        if p.kind() == "variable_declarator" && p.child_by_field_name("name") == Some(reference) {
            let init = p.child_by_field_name("value")?;
            if init.kind() != "array"
                || declaration(init, root)? != reference
                || init.end_byte() > table.start_byte()
                || literal.replace(init).is_some()
            {
                return None;
            }
        } else if p.kind() != "member_expression"
            || p.child_by_field_name("object")? != reference
            || text(p.child_by_field_name("property")?, s) != "forEach"
            || !plain_call(p)
        {
            return None;
        } else {
            // Every iteration must itself use the same isolated receiver
            // pattern. No callback may retain or modify the entries.
            let callback = single(p.parent()?.child_by_field_name("arguments")?)?;
            let param = single(callback.child_by_field_name("parameters")?)?;
            if !matches!(callback.kind(), "arrow_function" | "function_expression")
                || param.kind() != "identifier"
            {
                return None;
            }
            if uses.get(text(param, s))?.len() > 128 {
                return None;
            }
            for &r in uses.get(text(param, s))? {
                if r == param || !callback.byte_range().contains(&r.start_byte()) {
                    continue;
                }
                let m = r.parent()?;
                if m.kind() != "member_expression"
                    || m.child_by_field_name("object")? != r
                    || !matches!(
                        m.parent()?.kind(),
                        "arguments" | "template_substitution" | "subscript_expression"
                    )
                {
                    return None;
                }
            }
        }
    }
    let mut slots = Vec::new();
    for item in named(literal?) {
        if item.kind() != "object" || slots.len() >= 64 {
            return None;
        }
        let mut key = None;
        for prop in named(item) {
            let k = prop.child_by_field_name("key")?;
            let v = prop.child_by_field_name("value")?;
            if prop.kind() != "pair"
                || k.kind() != "property_identifier"
                || !matches!(v.kind(), "string" | "number" | "true" | "false" | "null")
                || text(k, s) == "__proto__"
            {
                return None;
            }
            if text(k, s) == field {
                let plain = single(v)?;
                if v.kind() != "string"
                    || plain.kind() != "string_fragment"
                    || !own(text(plain, s))
                    || key.replace(text(plain, s)).is_some()
                {
                    return None;
                }
            }
        }
        slots.push(key?.to_owned());
    }
    (!slots.is_empty()).then_some(slots)
}
