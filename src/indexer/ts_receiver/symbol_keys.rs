//! A computed member can hide any named method. A symbol key cannot.
//! Prove the key's value from a const initializer, not its annotation.
//! A missing or competing export invalidates that proof on the next bind.
use super::{
    has, named, relative_module, returns_value, text, this_call, CodeNode, HashMap, HashSet, Node,
    NodeKind, Targets,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(in crate::indexer) struct Exports {
    // Keep only proven symbol exports and a compact veto for *other*
    // names. A hash collision can only reject an otherwise valid key.
    keys: Vec<String>,
    stars: Vec<String>,
    veto: Vec<u64>,
}

impl Exports {
    fn slot(name: &str) -> (usize, u64) {
        let k = name.bytes().fold(2166136261u32, |h, c| {
            (h ^ u32::from(c)).wrapping_mul(16777619)
        }) as usize;
        ((k >> 6) & 31, 1u64 << (k & 63))
    }
    fn exclude(&mut self, name: &str) {
        let (word, bit) = Self::slot(name);
        self.veto.resize(32, 0);
        self.veto[word] |= bit;
    }
    fn excludes(&self, name: &str) -> bool {
        let (word, bit) = Self::slot(name);
        self.veto.get(word).is_some_and(|v| v & bit != 0)
    }
}

fn builtin_symbol(n: Node<'_>, s: &str) -> bool {
    if n.kind() != "call_expression" {
        return false;
    }
    let Some(f) = n.child_by_field_name("function") else {
        return false;
    };
    matches!(
        (f.kind(), text(f, s)),
        ("identifier", "Symbol") | ("member_expression", "Symbol.for")
    )
}

// No aliases, rebinding or shadowing of the global Symbol. Reject even
// unused competing names instead of trying to model hoisting.
pub(super) fn symbol_syntax(root: Node<'_>, s: &str) -> bool {
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        stack.extend(named(n));
        if n.kind() == "property_identifier"
            && (text(n, s) == "Symbol" || text(n, s).contains('\\'))
        {
            return false;
        }
        if matches!(n.kind(), "subscript_expression")
            && n.child_by_field_name("object")
                .is_some_and(|o| text(o, s) == "Object")
        {
            return false;
        }
        if matches!(
            n.kind(),
            "identifier"
                | "type_identifier"
                | "shorthand_property_identifier_pattern"
                | "shorthand_property_identifier"
        ) {
            let name = text(n, s);
            if matches!(
                name,
                "Reflect" | "eval" | "globalThis" | "exports" | "module"
            ) || name.contains('\\')
            {
                return false;
            }
            if name == "Symbol" {
                let Some(p) = n.parent() else { return false };
                let allowed = builtin_symbol(p, s)
                    || (p.kind() == "member_expression"
                        && p.child_by_field_name("object") == Some(n)
                        && (matches!(
                            text(p, s),
                            "Symbol.iterator" | "Symbol.asyncIterator" | "Symbol.toStringTag"
                        ) && p
                            .parent()
                            .is_some_and(|v| v.kind() == "computed_property_name")
                            || p.parent().is_some_and(|v| {
                                v.child_by_field_name("function") == Some(p) && builtin_symbol(v, s)
                            })));
                if !allowed {
                    return false;
                }
            }
        }
    }
    true
}

fn spec(n: Node<'_>, path: &str, s: &str) -> Option<String> {
    let src = text(n.child_by_field_name("source")?, s);
    relative_module(path, src.get(1..src.len().checked_sub(1)?)?)
}

// Some valid overloads produce a tree-sitter error. An unparsed
// module can never supply a positive key. For a small, plain ES leaf
// we can still prove the *absence* of a conflicting export: no export
// star or export assignment, no module interop or escapes, and the name
// must be absent even as a token in comments or strings.
pub(super) fn exclusion(s: &str) -> Option<Exports> {
    if s.len() > 32 * 1024
        || !s.is_ascii()
        || s.contains('\\')
        || s.contains("module")
        || s.contains("exports")
        || s.split("export").skip(1).any(|tail| {
            !tail
                .trim_start()
                .starts_with(|c: char| c.is_ascii_alphabetic())
        })
    {
        return None;
    }
    let mut result = Exports::default();
    for n in s
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '$' || c == '_'))
        .filter(|x| !x.is_empty())
    {
        result.exclude(n);
    }
    Some(result)
}

pub(super) fn exports(root: Node<'_>, path: &str, s: &str) -> Option<Exports> {
    if !s.contains("export") {
        return None;
    }
    if s.contains("\\u") || s.contains("module.exports") || s.contains("exports.") {
        return None;
    }
    let mut result = Exports::default();
    for stmt in named(root).filter(|n| n.kind() == "export_statement") {
        if has(stmt, &["default"]) {
            continue;
        }
        if has(stmt, &["*"]) && !has(stmt, &["type"]) && named(stmt).all(|n| n.kind() == "string") {
            if result.stars.len() >= 32 {
                return None;
            }
            result.stars.push(spec(stmt, path, s)?);
            continue;
        }
        let d = stmt.child_by_field_name("declaration")?;
        match d.kind() {
            "lexical_declaration" | "variable_declaration" => {
                for v in named(d).filter(|v| v.kind() == "variable_declarator") {
                    let id = v.child_by_field_name("name")?;
                    if id.kind() != "identifier" {
                        return None;
                    }
                    let symbol = has(d, &["const"])
                        && v.child_by_field_name("value")
                            .is_some_and(|init| builtin_symbol(init, s));
                    let name = text(id, s);
                    if symbol {
                        if result.keys.len() >= 64 || result.keys.iter().any(|k| k == name) {
                            return None;
                        }
                        result.keys.push(name.into());
                    } else {
                        result.exclude(name);
                    }
                }
            }
            "function_declaration"
            | "class_declaration"
            | "function_signature"
            | "type_alias_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "abstract_class_declaration" => {
                let name = text(d.child_by_field_name("name")?, s);
                result.exclude(name);
            }
            _ => return None,
        }
    }
    if !result.keys.is_empty() && !symbol_syntax(root, s) {
        return None;
    }
    Some(result)
}

impl Targets {
    fn valid_key(&self, module: &str, key: &str) -> Option<bool> {
        let d = self.module(module)?.keys.as_ref()?;
        if d.excludes(key) {
            return None;
        }
        if d.stars.is_empty() {
            return Some(d.keys.iter().any(|s| s == key));
        }
        if !d.keys.is_empty() {
            return None;
        }
        let mut found = false;
        for stem in &d.stars {
            let leaf = self.module(stem)?.keys.as_ref()?;
            if !leaf.stars.is_empty() || leaf.excludes(key) {
                return None;
            }
            if leaf.keys.iter().any(|s| s == key) {
                if found {
                    return None;
                }
                found = true;
            }
        }
        Some(found)
    }
    pub(super) fn confirms_keys(&self, encoded: &str) -> bool {
        serde_json::from_str::<Vec<(&str, &str)>>(encoded)
            .is_ok_and(|keys| keys.iter().all(|(m, k)| self.valid_key(m, k) == Some(true)))
    }
}

type Key<'a> = (Node<'a>, Option<(String, String)>);

fn keys<'a, 's>(root: Node<'a>, path: &str, s: &'s str) -> Option<HashMap<&'s str, Key<'a>>> {
    let mut out = HashMap::new();
    for mut stmt in named(root) {
        if stmt.kind() == "export_statement" {
            let Some(v) = stmt.child_by_field_name("declaration") else {
                continue;
            };
            stmt = v;
        }
        if stmt.kind() == "lexical_declaration" && has(stmt, &["const"]) {
            for v in named(stmt).filter(|v| v.kind() == "variable_declarator") {
                if v.child_by_field_name("value")
                    .is_some_and(|n| builtin_symbol(n, s))
                {
                    let id = v.child_by_field_name("name")?;
                    if id.kind() == "identifier" && out.insert(text(id, s), (id, None)).is_some() {
                        return None;
                    }
                }
            }
        } else if stmt.kind() == "import_statement" && !has(stmt, &["type"]) {
            let Some(module) = spec(stmt, path, s) else {
                continue;
            };
            for item in named(stmt)
                .filter(|n| n.kind() == "import_clause")
                .flat_map(named)
                .filter(|n| n.kind() == "named_imports")
                .flat_map(named)
            {
                if has(item, &["type"]) {
                    continue;
                }
                let export = item.child_by_field_name("name")?;
                if export.kind() != "identifier" {
                    continue;
                }
                let id = item.child_by_field_name("alias").unwrap_or(export);
                if out
                    .insert(
                        text(id, s),
                        (id, Some((module.clone(), text(export, s).into()))),
                    )
                    .is_some()
                {
                    return None;
                }
            }
        }
    }
    Some(out)
}

#[derive(Default)]
pub(super) struct Calls {
    pub sites: HashMap<String, String>,
    pub required: String,
}

// A local class declaration inside a function can share method spellings
// with unrelated exported classes. Do not extend this rule to an exported
// constructor or a class used as a value, including as a subclass base.
pub(super) fn inspect(root: Node<'_>, path: &str, s: &str, nodes: &[CodeNode]) -> Option<Calls> {
    if !(s.contains("class")
        && s.contains("this[")
        && s.contains("this.")
        && symbol_syntax(root, s))
    {
        return None;
    }
    let mut candidates = keys(root, path, s)?;
    if candidates.is_empty() {
        return None;
    }
    let methods: HashMap<_, _> = nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Method)
        .map(|n| ((n.start_line, n.start_column), n))
        .collect();
    let mut owners = HashMap::new();
    let mut uses = HashSet::new();
    let mut names = HashMap::new();
    let mut required = HashSet::new();
    let mut written = HashSet::new();
    let mut calls = Vec::new();
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        stack.extend(named(n));
        match n.kind() {
            "identifier"
            | "type_identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern" => {
                let id = text(n, s);
                let p = n.parent()?;
                if matches!(
                    id,
                    "assign"
                        | "defineProperty"
                        | "defineProperties"
                        | "setPrototypeOf"
                        | "__defineGetter__"
                        | "__defineSetter__"
                ) {
                    return None;
                }
                if matches!(id, "Map" | "Set")
                    && !matches!(
                        p.kind(),
                        "new_expression" | "extends_clause" | "generic_type"
                    )
                {
                    return None;
                }
                if !matches!(p.kind(), "new_expression" | "class_declaration")
                    || (p.kind() == "new_expression"
                        && p.child_by_field_name("constructor") != Some(n))
                {
                    uses.insert(id);
                }
                if let Some((definition, _)) = candidates.get(id) {
                    if n != *definition
                        && !(p.kind() == "computed_property_name"
                            || (p.kind() == "subscript_expression"
                                && p.child_by_field_name("index") == Some(n)))
                    {
                        candidates.remove(id);
                    }
                }
            }
            "class"
            | "abstract_class_declaration"
            | "decorator"
            | "class_static_block"
            | "with_statement" => return None,
            "property_identifier"
                if matches!(
                    text(n, s),
                    "prototype"
                        | "__proto__"
                        | "assign"
                        | "defineProperty"
                        | "defineProperties"
                        | "setPrototypeOf"
                        | "__defineGetter__"
                        | "__defineSetter__"
                ) =>
            {
                return None
            }
            "class_declaration" => {
                let body = n.child_by_field_name("body")?;
                if n.parent()?.kind() != "statement_block"
                    || n.parent()?.parent()?.kind() != "function_declaration"
                {
                    return None;
                }
                let owner = text(n.child_by_field_name("name")?, s);
                if super::exposes_receiver(body, s) {
                    uses.insert(owner);
                }
                owners.insert(body.id(), owner);
                if let Some(h) = named(n).find(|h| h.kind() == "class_heritage") {
                    let base = named(h)
                        .find(|x| x.kind() == "extends_clause")?
                        .child_by_field_name("value")?;
                    if base.kind() != "identifier" || !matches!(text(base, s), "Map" | "Set") {
                        return None;
                    }
                }
                for item in named(body) {
                    let key = item
                        .child_by_field_name("name")
                        .or_else(|| item.child_by_field_name("property"))?;
                    if key.kind() == "computed_property_name" {
                        let key = named(key).next()?;
                        if key.kind() == "identifier" {
                            required.insert(text(key, s));
                        } else if !matches!(
                            text(key, s),
                            "Symbol.iterator" | "Symbol.asyncIterator" | "Symbol.toStringTag"
                        ) {
                            return None;
                        }
                        continue;
                    }
                    if key.kind() != "property_identifier" {
                        return None;
                    }
                    let name = text(key, s);
                    if name == "constructor" {
                        if returns_value(item)
                            || named(item.child_by_field_name("parameters")?).any(|p| {
                                has(
                                    p,
                                    &["accessibility_modifier", "readonly", "override_modifier"],
                                )
                            })
                        {
                            return None;
                        }
                        continue;
                    }
                    let start = item.start_position();
                    let target = methods
                        .get(&(start.row as u32 + 1, start.column as u32))
                        .filter(|m| {
                            m.name == name
                                && item.kind() == "method_definition"
                                && !has(item, &["static", "override_modifier", "get", "set"])
                        });
                    names
                        .entry((body.id(), name))
                        .and_modify(|v| *v = None)
                        .or_insert(target);
                }
            }
            "assignment_expression"
            | "augmented_assignment_expression"
            | "update_expression"
            | "unary_expression"
            | "for_in_statement" => {
                if n.kind() == "unary_expression" && !has(n, &["delete"]) {
                    continue;
                }
                let left = n
                    .child_by_field_name("left")
                    .or_else(|| n.child_by_field_name("argument"))?;
                match left.kind() {
                    "identifier" => (),
                    "member_expression" => {
                        written.insert(text(left.child_by_field_name("property")?, s));
                    }
                    "subscript_expression" => {
                        let key = left.child_by_field_name("index")?;
                        if key.kind() != "identifier" {
                            return None;
                        }
                        required.insert(text(key, s));
                    }
                    _ => return None,
                }
            }
            "call_expression" => {
                if n.child_by_field_name("function")?.kind() == "subscript_expression" {
                    return None;
                }
                if let Some((body, key)) = this_call(n) {
                    calls.push((body.id(), key));
                }
            }
            _ => (),
        }
    }
    if required.is_empty() || required.len() > 64 {
        return None;
    }
    let mut imports = Vec::new();
    for key in required {
        if let Some(item) = &candidates.get(key)?.1 {
            if imports.len() >= 8 || item.0.len() + item.1.len() > 256 {
                return None;
            }
            imports.push(item);
        }
    }
    imports.sort_unstable();
    let mut proof = Calls {
        required: serde_json::to_string(&imports).ok()?,
        ..Default::default()
    };
    for (body, key) in calls {
        let name = text(key, s);
        if uses.contains(owners.get(&body)?) || written.contains(name) {
            continue;
        }
        if let Some(Some(method)) = names.get(&(body, name)) {
            proof.sites.insert(
                crate::indexer::extractor::token_position(key, s.as_bytes())?,
                method.id.clone(),
            );
        }
    }
    Some(proof)
}

// Prove a module-local key by its const initializer. A Symbol can be
// compared or passed as a value without turning a write into a string
// slot. A binding, alias of a mutator or unknown computed key stops us.
// Keep the external-override veto used for ordinary this calls.
pub(super) fn module_calls(
    root: Node<'_>,
    path: &str,
    s: &str,
    sites: &HashMap<String, super::lexical::Site>,
) -> Option<HashMap<String, String>> {
    if sites.is_empty()
        || !s.contains("Symbol")
        || !s.contains("this[")
        || !symbol_syntax(root, s)
        || s.contains("\\u")
        || s.contains("\\x")
    {
        return None;
    }
    let mut keys = keys(root, path, s)?;
    keys.retain(|_, (_, foreign)| foreign.is_none());
    if keys.is_empty() {
        return None;
    }
    let (classes, emitters) = class_names(root, s)?;
    if classes.is_empty() || !classes.is_disjoint(&emitters) {
        return None;
    }
    let mut required = HashSet::new();
    let mut blocked = HashSet::new();
    let mut shadowed = HashSet::new();
    let mut owners = HashMap::new();
    let mut calls = Vec::new();
    let mut todo = vec![root];
    while let Some(n) = todo.pop() {
        todo.extend(named(n));
        match n.kind() {
            "class"
            | "abstract_class_declaration"
            | "decorator"
            | "class_static_block"
            | "with_statement"
            | "ambient_declaration" => return None,
            "identifier"
            | "type_identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern" => {
                let id = text(n, s);
                let parent = n.parent()?;
                if classes.contains(id)
                    && n.kind() == "identifier"
                    && matches!(
                        parent.kind(),
                        "variable_declarator"
                            | "assignment_expression"
                            | "required_parameter"
                            | "optional_parameter"
                            | "import_specifier"
                            | "import_clause"
                    )
                {
                    return None;
                }
                if let Some((binding, _)) = keys.get(id) {
                    if n != *binding
                        && !(parent.kind() == "computed_property_name"
                            || (parent.kind() == "subscript_expression"
                                && parent.child_by_field_name("index") == Some(n))
                            || matches!(parent.kind(), "arguments" | "binary_expression"))
                    {
                        return None;
                    }
                }
                if emitters.contains(id)
                    && !matches!(
                        parent.kind(),
                        "import_specifier"
                            | "extends_clause"
                            | "binary_expression"
                            | "intersection_type"
                    )
                {
                    return None;
                }
                if matches!(
                    id,
                    "assign"
                        | "defineProperty"
                        | "setPrototypeOf"
                        | "defineProperties"
                        | "__proto__"
                        | "__defineGetter__"
                        | "__defineSetter__"
                ) || id == "Object"
                    && !(parent.kind() == "member_expression"
                        && parent.child_by_field_name("object") == Some(n))
                    || id == "Error"
                        && !(parent.kind() == "new_expression"
                            && parent.child_by_field_name("constructor") == Some(n))
                {
                    return None;
                }
            }
            "string_fragment"
                if matches!(
                    text(n, s),
                    "__proto__" | "prototype" | "assign" | "defineProperty" | "setPrototypeOf"
                ) =>
            {
                return None
            }
            "class_declaration" => {
                let p = n.parent()?;
                if p != root && !(p.kind() == "export_statement" && p.parent() == Some(root)) {
                    return None;
                }
                let body = n.child_by_field_name("body")?;
                let name = text(n.child_by_field_name("name")?, s);
                if let Some(base) = named(n)
                    .find(|n| n.kind() == "class_heritage")
                    .and_then(|h| named(h).find(|n| n.kind() == "extends_clause"))
                {
                    let base = base.child_by_field_name("value")?;
                    if base.kind() != "identifier" {
                        return None;
                    }
                    let inherited = text(base, s);
                    if classes.contains(inherited) {
                        shadowed.extend([name, inherited]);
                    } else if !emitters.contains(inherited) {
                        return None;
                    }
                }
                if super::exposes_receiver(body, s) {
                    shadowed.insert(name);
                }
                owners.insert(body.id(), name);
                for item in named(body) {
                    let key = item
                        .child_by_field_name("name")
                        .or_else(|| item.child_by_field_name("property"))?;
                    if key.kind() == "computed_property_name" {
                        let k = named(key).next()?;
                        match k.kind() {
                            "identifier" => {
                                required.insert(text(k, s));
                            }
                            "string" => {
                                blocked.insert(literal(k, s)?);
                            }
                            "member_expression"
                                if matches!(
                                    text(k, s),
                                    "Symbol.iterator"
                                        | "Symbol.toStringTag"
                                        | "Symbol.asyncIterator"
                                ) => {}
                            _ => return None,
                        }
                    } else if key.kind() != "property_identifier" || text(key, s).contains('\\') {
                        return None;
                    }
                    if text(key, s) == "__proto__" {
                        return None;
                    }
                    if text(key, s) == "constructor"
                        && (returns_value(item)
                            || named(item.child_by_field_name("parameters")?).any(|p| {
                                has(
                                    p,
                                    &["accessibility_modifier", "readonly", "override_modifier"],
                                )
                            }))
                    {
                        return None;
                    }
                }
            }
            "assignment_expression"
            | "augmented_assignment_expression"
            | "for_in_statement"
            | "update_expression"
            | "unary_expression" => {
                if n.kind() == "unary_expression" && !has(n, &["delete"]) {
                    continue;
                }
                let left = n
                    .child_by_field_name("left")
                    .or_else(|| n.child_by_field_name("argument"))?;
                match left.kind() {
                    "identifier" if !classes.contains(text(left, s)) => (),
                    "member_expression" => {
                        blocked.insert(text(left.child_by_field_name("property")?, s));
                    }
                    "subscript_expression" => {
                        let key = left.child_by_field_name("index")?;
                        if key.kind() == "number" {
                            blocked.extend(["Infinity", "NaN"]);
                            continue;
                        }
                        if key.kind() != "identifier" {
                            return None;
                        }
                        required.insert(text(key, s));
                    }
                    _ => return None,
                }
            }
            "property_identifier" => match text(n, s) {
                "assign" | "defineProperty" => {
                    let f = n.parent()?;
                    let call = f.parent()?;
                    if !matches!(text(f, s), "Object.assign" | "Object.defineProperty")
                        || call.kind() != "call_expression"
                        || call.child_by_field_name("function") != Some(f)
                    {
                        return None;
                    }
                    let mut args = named(call.child_by_field_name("arguments")?);
                    let dest = args.next()?;
                    if text(n, s) == "defineProperty" {
                        if dest.kind() != "this" {
                            return None;
                        }
                        blocked.insert(literal(args.next()?, s)?);
                    } else if dest.kind() != "array"
                        && !(dest.kind() == "new_expression"
                            && text(dest.child_by_field_name("constructor")?, s) == "Error")
                    {
                        return None;
                    }
                }
                "prototype" => {
                    // Reading an inherited property in an equality check
                    // does not expose the prototype object for mutation.
                    let member = n.parent()?.parent()?;
                    let comparison = member.parent()?;
                    if member.kind() != "member_expression"
                        || comparison.kind() != "binary_expression"
                        || !has(comparison, &["===", "!=="])
                    {
                        return None;
                    }
                }
                "__proto__" | "setPrototypeOf" | "defineProperties" | "__defineGetter__"
                | "__defineSetter__" => return None,
                _ => (),
            },
            "call_expression" => {
                let f = n.child_by_field_name("function")?;
                if f.kind() == "subscript_expression" {
                    let k = f.child_by_field_name("index")?;
                    if k.kind() != "identifier" {
                        return None;
                    }
                    required.insert(text(k, s));
                }
                if let Some((body, key)) = this_call(n) {
                    calls.push((body.id(), key));
                }
            }
            _ => (),
        }
    }
    if required.is_empty() || !required.iter().all(|id| keys.contains_key(id)) {
        return None;
    }
    let mut out = HashMap::new();
    for (body, property) in calls {
        let Some(owner) = owners.get(&body) else {
            continue;
        };
        if shadowed.contains(owner) || blocked.contains(text(property, s)) {
            continue;
        }
        let pos = crate::indexer::extractor::token_position(property, s.as_bytes())?;
        if let Some(site) = sites.get(&pos) {
            out.insert(pos, site.id.clone());
        }
    }
    Some(out)
}

fn literal<'s>(n: Node<'_>, s: &'s str) -> Option<&'s str> {
    let raw = text(n, s);
    if n.kind() != "string" || raw.contains('\\') {
        return None;
    }
    let key = raw.get(1..raw.len().checked_sub(1)?)?;
    (!matches!(key, "prototype" | "__proto__")).then_some(key)
}

fn class_names<'s>(root: Node<'_>, s: &'s str) -> Option<(HashSet<&'s str>, HashSet<&'s str>)> {
    let mut classes = HashSet::new();
    let mut emitters = HashSet::new();
    for mut stmt in named(root) {
        if stmt.kind() == "export_statement" {
            let Some(d) = stmt.child_by_field_name("declaration") else {
                continue;
            };
            stmt = d;
        }
        if stmt.kind() == "class_declaration"
            && !classes.insert(text(stmt.child_by_field_name("name")?, s))
        {
            return None;
        }
        if stmt.kind() == "import_statement"
            && !has(stmt, &["type"])
            && matches!(
                text(stmt.child_by_field_name("source")?, s),
                "'node:events'" | "\"node:events\""
            )
        {
            for item in named(stmt)
                .filter(|n| n.kind() == "import_clause")
                .flat_map(named)
                .filter(|n| n.kind() == "named_imports")
                .flat_map(named)
            {
                let name = item.child_by_field_name("name")?;
                if !has(item, &["type"]) && text(name, s) == "EventEmitter" {
                    emitters.insert(text(item.child_by_field_name("alias").unwrap_or(name), s));
                }
            }
        }
    }

    Some((classes, emitters))
}
