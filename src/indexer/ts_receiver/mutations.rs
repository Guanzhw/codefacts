//! Cross-file edits which can replace an already resolved method. These
//! facts only veto a binding. They never supply a new method target.
use super::{named, text, HashMap, HashSet, Node};
use serde::{Deserialize, Serialize};
use std::rc::Rc;

#[derive(Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct ImportedWrites {
    pub(super) module: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) inherits: bool,
    // Exposure without an observed write still vetoes a CommonJS
    // parent, but is not a new mutation of every unrelated ES import.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) reflected: bool,
    pub(super) derived: Vec<String>,
    pub(super) prototype: Vec<String>,
}

#[derive(Default)]
pub(super) struct Mutations {
    pub(super) derived: HashSet<String>,
    pub(super) prototype: HashSet<String>,
}

// An empty module vetoes all ordinary receiver bindings. An empty
// slot vetoes only the corresponding kind of binding in its module.
// Neither sentinel is a valid module or callable property name here.
fn unknown() -> Vec<ImportedWrites> {
    vec![ImportedWrites {
        prototype: vec![String::new()],
        ..Default::default()
    }]
}

pub(super) fn stem(path: &str) -> &str {
    path.rsplit_once('.')
        .filter(|(_, ext)| matches!(*ext, "js" | "ts" | "mjs" | "tsx" | "cjs" | "jsx"))
        .map_or(path, |(p, _)| p)
}

pub(super) fn module_key(path: &str, raw: &str) -> Option<Rc<str>> {
    let spec = raw.get(1..raw.len().checked_sub(1)?)?;
    if spec.contains('\\') || spec.contains('%') {
        return Some(Rc::from(""));
    }
    if !spec.starts_with("./") && !spec.starts_with("../") {
        return None;
    }
    let mut parts = path.split('/').collect::<Vec<_>>();
    parts.pop();
    for part in spec.split('/') {
        match part {
            ".." => {
                parts.pop()?;
            }
            "." | "" => (),
            _ => parts.push(part),
        }
    }
    Some(Rc::from(stem(&parts.join("/"))))
}

pub(super) fn require<'t>(n: Node<'t>, s: &str) -> Option<Node<'t>> {
    if n.kind() != "call_expression"
        || !matches!(
            text(n.child_by_field_name("function")?, s),
            "require" | "import"
        )
    {
        return None;
    }
    named(n.child_by_field_name("arguments")?).find(|n| n.kind() == "string")
}

// Follow only aliases that can be spelled directly. A namespace-qualified
// base still belongs to the namespace's source module. A complex expression
// cannot disambiguate between the files directly imported here.
fn origin<'s>(mut n: Node<'_>, s: &'s str) -> Option<&'s str> {
    for _ in 0..12 {
        n = match n.kind() {
            "identifier" | "type_identifier" => return Some(text(n, s)),
            "member_expression" | "subscript_expression" => n.child_by_field_name("object")?,
            "parenthesized_expression" | "as_expression" | "non_null_expression" => {
                named(n).next()?
            }
            _ => return None,
        };
    }
    None
}

#[derive(Default)]
struct Modules<'a> {
    names: HashMap<&'a str, HashSet<Rc<str>>>,
    all: HashSet<Rc<str>>,
    aliases: HashMap<&'a str, HashSet<&'a str>>,
}

impl<'s> Modules<'s> {
    fn import(&mut self, path: &str, n: Node<'_>, s: &'s str) {
        let Some(spec) = n.child_by_field_name("source") else {
            return;
        };
        let Some(module) = module_key(path, text(spec, s)) else {
            return;
        };
        self.all.insert(module.clone());
        let mut todo = vec![n];
        while let Some(node) = todo.pop() {
            if node.kind() == "identifier" {
                self.names
                    .entry(text(node, s))
                    .or_default()
                    .insert(module.clone());
            } else {
                todo.extend(named(node));
            }
        }
    }
    fn bind(&mut self, path: &str, n: Node<'_>, s: &'s str) {
        let Some(lhs) = n
            .child_by_field_name("name")
            .or_else(|| n.child_by_field_name("left"))
        else {
            return;
        };
        let Some(rhs) = n
            .child_by_field_name("value")
            .or_else(|| n.child_by_field_name("right"))
        else {
            return;
        };
        let mut ids = Vec::new();
        let mut todo = vec![lhs];
        while let Some(v) = todo.pop() {
            match v.kind() {
                "identifier" | "shorthand_property_identifier_pattern" => ids.push(text(v, s)),
                "pair_pattern" => todo.extend(v.child_by_field_name("value")),
                "object_pattern" | "array_pattern" | "rest_pattern" => todo.extend(named(v)),
                "assignment_pattern" | "object_assignment_pattern" => {
                    todo.extend(v.child_by_field_name("left"))
                }
                _ => (),
            }
        }
        if ids.is_empty() {
            return;
        }
        let mut value = rhs;
        while let Some(obj) = value.child_by_field_name("object") {
            value = obj;
        }
        if let Some(spec) = require(value, s) {
            let Some(module) = module_key(path, text(spec, s)) else {
                return;
            };
            self.all.insert(module.clone());
            for id in ids {
                self.names.entry(id).or_default().insert(module.clone());
            }
        } else if let Some(alias) = origin(rhs, s) {
            for id in ids {
                self.aliases.entry(id).or_default().insert(alias);
            }
        } else if rhs.kind() == "object" && lhs.kind() == "object_pattern" {
            let values = named(rhs)
                .filter_map(|field| match field.kind() {
                    "shorthand_property_identifier" => Some(text(field, s)),
                    "pair" => field
                        .child_by_field_name("value")
                        .and_then(|v| origin(v, s)),
                    _ => None,
                })
                .take(33)
                .collect::<Vec<_>>();
            for id in ids {
                self.aliases.entry(id).or_default().extend(&values);
            }
        } else if let [id] = ids.as_slice() {
            // Keep a shallow namespace wrapper (const box = {Base}) as
            // a possible alias, including a later destructuring bind.
            if matches!(rhs.kind(), "object" | "array") {
                for field in named(rhs) {
                    let to = match field.kind() {
                        "shorthand_property_identifier" => Some(text(field, s)),
                        "pair" => field
                            .child_by_field_name("value")
                            .and_then(|v| origin(v, s)),
                        _ => origin(field, s),
                    };
                    if let Some(name) = to {
                        self.aliases.entry(id).or_default().insert(name);
                    }
                }
            }
        }
    }

    fn resolve(&self, owner: Option<&str>) -> HashSet<&str> {
        let Some(owner) = owner else {
            return self.all.iter().map(Rc::as_ref).collect();
        };
        let mut todo = vec![owner];
        let mut seen = HashSet::new();
        let mut matches = HashSet::new();
        while let Some(key) = todo.pop() {
            if !seen.insert(key) {
                continue;
            }
            if seen.len() > 32 {
                return self.all.iter().map(Rc::as_ref).collect();
            }
            if let Some(v) = self.names.get(key) {
                matches.extend(v.iter().map(Rc::as_ref));
            }
            if let Some(next) = self.aliases.get(key) {
                if next.len() > 32 {
                    return self.all.iter().map(Rc::as_ref).collect();
                }
                todo.extend(next);
            }
        }
        matches
    }
}

// A read of another object's prototype isn't a write to all imports.
// Only accept a block-local const whose entire use is to forward a
// method to the current receiver. Storing or passing it vetoes the proof.
fn forward(call: Node<'_>, s: &str) -> Option<()> {
    use super::common_class::{identifier, single};
    let arg = single(call.child_by_field_name("arguments")?)?;
    if arg.kind() != "this"
        || text(call.child_by_field_name("function")?, s) != "Object.getPrototypeOf"
    {
        return None;
    }
    let var = call.parent()?;
    let decl = var.parent()?;
    let block = decl.parent()?;
    let id = var.child_by_field_name("name")?;
    if var.kind() != "variable_declarator"
        || var.child_by_field_name("value")? != call
        || id.kind() != "identifier"
        || decl.kind() != "lexical_declaration"
        || !super::has(decl, &["const"])
        || block.kind() != "statement_block"
        || block.has_error()
        || block.descendant_count() > 4096
        || super::has(call, &["?.", "optional_chain"])
    {
        return None;
    }
    let mut used = false;
    for (n, up) in super::with_parent(block) {
        if n.kind() == "with_statement" {
            return None;
        }
        if !identifier(n) || n == id {
            continue;
        }
        let word = text(n, s);
        if matches!(word, "eval" | "Function") || word.contains('\\') {
            return None;
        }
        if word != text(id, s) {
            continue;
        }
        let member = up?;
        let bind = member.parent()?;
        let invoke = bind.parent()?;
        if !matches!(member.kind(), "member_expression" | "subscript_expression")
            || member.child_by_field_name("object")? != n
            || bind.kind() != "member_expression"
            || bind.child_by_field_name("object")? != member
            || !matches!(
                text(bind.child_by_field_name("property")?, s),
                "call" | "apply"
            )
            || invoke.kind() != "call_expression"
            || invoke.child_by_field_name("function")? != bind
            || named(invoke.child_by_field_name("arguments")?)
                .next()?
                .kind()
                != "this"
            || [member, bind, invoke]
                .iter()
                .any(|x| super::has(*x, &["?.", "optional_chain"]))
        {
            return None;
        }
        used = true;
    }
    used.then_some(())
}

// Only narrow a reflective write to a single import when the constructor
// is an unambiguous top-level require. A local factory need not return a
// local class. Limit the rescans per source file.
fn direct_import<'s>(id: Node<'_>, root: Node<'_>, s: &'s str) -> Option<&'s str> {
    if id.kind() != "identifier" || root.has_error() {
        return None;
    }
    let key = text(id, s);
    let mut found = false;
    for (n, up) in super::with_parent(root) {
        if n.kind() == "with_statement" {
            return None;
        }
        if !super::common_class::identifier(n) || n == id {
            continue;
        }
        let word = text(n, s);
        if word.contains('\\') || matches!(word, "eval" | "Function") {
            return None;
        }
        if word != key {
            continue;
        }
        let load = up?.child_by_field_name("value")?;
        let spec = super::common_keys::spec(load, s)?;
        if found
            || super::common_class::declaration(load, root)? != n
            || !(spec.starts_with("./") || spec.starts_with("../"))
        {
            return None;
        }
        found = true;
    }
    found.then_some(key)
}

// Equality checks read the prototype or one of its properties without
// passing that value to a writer. Unknown calls and escapes are still
// vetoes for the additional CommonJS super and construction proofs.
fn comparison(call: Node<'_>) -> bool {
    let Some(mut use_) = call.parent() else {
        return false;
    };
    if matches!(use_.kind(), "member_expression" | "subscript_expression")
        && use_.child_by_field_name("object") == Some(call)
    {
        let Some(above) = use_.parent() else {
            return false;
        };
        use_ = above;
    }
    use_.kind() == "binary_expression" && super::has(use_, &["===", "!=="])
}

// A direct write, a prototype alias or a known reflective writer affects
// existing receiver proofs too. In particular, just inspecting a constructor
// on a value of unknown provenance should not invalidate every imported
// module in the workspace. Never turn this distinction into a positive edge.
fn broad_write(member: Node<'_>, s: &str) -> bool {
    let Some(call) = member.parent() else {
        return true;
    };
    if call.kind() != "call_expression" || call.child_by_field_name("function") != Some(member) {
        return true;
    }
    let Some(use_) = call.parent() else {
        return true;
    };
    if use_.kind() == "arguments" {
        // Restrict an indirect exposure to the narrower CommonJS veto
        // only for a completed comparison-style chain f(proto).a.b(x).
        // Aliasing the returned value or assigning through it remains
        // a possible write to the imported prototype in every resolver.
        let Some(wrap) = use_.parent() else {
            return true;
        };
        let Some(first) = wrap.parent() else {
            return true;
        };
        let Some(second) = first.parent() else {
            return true;
        };
        if super::common_class::single(use_) == Some(call)
            && wrap.kind() == "call_expression"
            && wrap
                .child_by_field_name("function")
                .is_some_and(|v| v.kind() == "identifier")
            && first.kind() == "member_expression"
            && first.child_by_field_name("object") == Some(wrap)
            && second.kind() == "member_expression"
            && second.child_by_field_name("object") == Some(first)
            && second.parent().is_some_and(|v| {
                v.kind() == "call_expression"
                    && v.child_by_field_name("function") == Some(second)
                    && v.parent().is_some_and(|p| {
                        matches!(p.kind(), "expression_statement" | "return_statement")
                    })
            })
        {
            return false;
        }
    }
    if use_.kind() == "member_expression"
        && use_.child_by_field_name("object") == Some(call)
        && use_
            .child_by_field_name("property")
            .is_some_and(|p| text(p, s) == "constructor")
    {
        if let Some(var) = use_.parent().filter(|v| {
            v.kind() == "variable_declarator"
                && v.child_by_field_name("value") == Some(use_)
                && v.parent().is_some_and(|d| super::has(d, &["const"]))
        }) {
            let Some(id) = var
                .child_by_field_name("name")
                .filter(|i| i.kind() == "identifier")
            else {
                return true;
            };
            let Some(block) = var.parent().and_then(|d| d.parent()) else {
                return true;
            };
            if block.kind() != "statement_block"
                || block.has_error()
                || block.descendant_count() > 8192
            {
                return true;
            }
            for (n, up) in super::with_parent(block) {
                if n == id || !super::common_class::identifier(n) {
                    continue;
                }
                let word = text(n, s);
                if matches!(word, "eval" | "Function") || word.contains('\\') {
                    return true;
                }
                if word != text(id, s) {
                    continue;
                }
                let Some(p) = up else { return true };
                if p.kind() == "binary_expression" && super::has(p, &["===", "!=="]) {
                    continue;
                }
                if p.kind() == "member_expression"
                    && p.child_by_field_name("object") == Some(n)
                    && p.child_by_field_name("property")
                        .is_some_and(|v| text(v, s) == "name")
                {
                    continue;
                }
                if p.kind() == "arguments"
                    && p.parent()
                        .and_then(|v| v.child_by_field_name("function"))
                        .is_some_and(|x| {
                            matches!(x.kind(), "identifier" | "member_expression")
                                && !matches!(
                                    text(x, s).split('.').next_back(),
                                    Some(
                                        "defineProperty"
                                            | "defineProperties"
                                            | "set"
                                            | "setPrototypeOf"
                                            | "assign"
                                            | "deleteProperty"
                                            | "apply"
                                            | "call"
                                            | "bind"
                                    )
                                )
                        })
                {
                    continue;
                }
                return true;
            }
            return false;
        }
    }
    true
}

fn prototype<'s>(
    n: Node<'_>,
    s: &'s str,
    root: Node<'_>,
    scans: &mut u8,
) -> Option<(Option<&'s str>, &'s str)> {
    let key = n
        .child_by_field_name("property")
        .or_else(|| n.child_by_field_name("index"))?;
    let spelling = text(key, s).trim_matches(['\'', '"', '\x60']);
    // A prototype reached from an instance can be written without
    // ever spelling ".prototype". Treat aliases and unknown arguments
    // as a potential write to any local import. For a direct construction
    // use just the named binding, never resolve by the method's spelling.
    if spelling == "getPrototypeOf" {
        let call = n.parent()?;
        if call.kind() != "call_expression" || call.child_by_field_name("function") != Some(n) {
            return Some((None, ""));
        }
        if comparison(call) {
            return None;
        }
        if *scans == 0 || root.descendant_count() > 60_000 {
            return Some((None, ""));
        }
        *scans -= 1;
        if forward(call, s).is_some() {
            return None;
        }
        let first = call
            .child_by_field_name("arguments")
            .and_then(|args| named(args).next());
        let owner = first
            .filter(|v| v.kind() == "new_expression")
            .and_then(|v| v.child_by_field_name("constructor"))
            .and_then(|name| direct_import(name, root, s));
        return Some((owner, ""));
    }
    if !matches!(spelling, "prototype" | "__proto__" | "setPrototypeOf")
        && !spelling.contains("\\u")
        && !spelling.contains("\\x")
    {
        return None;
    }
    let object = n.child_by_field_name("object")?;
    if spelling == "setPrototypeOf" {
        return Some((None, ""));
    }
    let module = origin(object, s);
    let usage = n.parent()?;
    let slot = match usage.kind() {
        "member_expression" if usage.child_by_field_name("object") == Some(n) => {
            text(usage.child_by_field_name("property")?, s)
        }
        "arguments" => {
            // Named reflective writers, indirect calls and simple aliases
            // may replace any slot. Other named method calls alone do
            // not establish a write (e.g. a read via a reflection API).
            let function = usage.parent()?.child_by_field_name("function")?;
            let name = text(function, s);
            if !name.split('.').next_back().is_some_and(|v| {
                matches!(
                    v,
                    "assign"
                        | "defineProperty"
                        | "defineProperties"
                        | "set"
                        | "deleteProperty"
                        | "setPrototypeOf"
                        | "getPrototypeOf"
                        | "apply"
                        | "bind"
                        | "call"
                )
            }) && function.kind() == "member_expression"
            {
                return None;
            }
            ""
        }
        _ => "",
    };
    Some((
        module,
        if slot.contains('\\')
            || matches!(slot, "__defineGetter__" | "__defineSetter__" | "__proto__")
        {
            ""
        } else {
            slot
        },
    ))
}

// Detect the narrow downlevel Error-subclass idiom. Both tokens of
// Object.setPrototypeOf(this, Local.prototype) must belong to that exact
// expression in Local's own constructor. A second potential write,
// alias, indirect call, or computed key keeps the ordinary veto.
pub(super) fn local_resets_only(root: Node<'_>, s: &str) -> bool {
    if root.has_error()
        || root.descendant_count() > 60_000
        || !s.contains("setPrototypeOf")
        || s.contains("\\x")
        || s.contains("\\u")
    {
        return false;
    }
    let mut stack = vec![root];
    let mut found = false;
    while let Some(n) = stack.pop() {
        stack.extend(named(n));
        if (n.kind() == "type_identifier" || n.kind() == "shorthand_property_identifier_pattern")
            && text(n, s) == "Object"
        {
            return false;
        }
        if n.kind() == "identifier"
            && text(n, s) == "Object"
            && !n.parent().is_some_and(|p| {
                p.kind() == "member_expression" && p.child_by_field_name("object") == Some(n)
            })
        {
            return false;
        }
        if matches!(n.kind(), "member_expression" | "subscript_expression")
            && prototype(n, s, root, &mut 0).is_some()
        {
            if reset_constructor(n, s).is_none() {
                return false;
            }
            found = true;
        }
    }
    found
}
fn reset_constructor(n: Node<'_>, s: &str) -> Option<()> {
    let call = match n.parent()?.kind() {
        "call_expression" => n.parent()?,
        "arguments" => n.parent()?.parent()?,
        _ => return None,
    };
    let args = call.child_by_field_name("arguments")?;
    let mut values = named(args);
    let first = values.next()?;
    let second = values.next()?;
    if values.next().is_some()
        || first.kind() != "this"
        || second.kind() != "member_expression"
        || text(call.child_by_field_name("function")?, s) != "Object.setPrototypeOf"
        || text(second.child_by_field_name("property")?, s) != "prototype"
    {
        return None;
    }
    let stmt = call.parent()?;
    let method = stmt.parent()?.parent()?;
    let class = method.parent()?.parent()?;
    let id = second.child_by_field_name("object")?;
    (stmt.kind() == "expression_statement"
        && method.kind() == "method_definition"
        && text(method.child_by_field_name("name")?, s) == "constructor"
        && !super::has(method, &["static"])
        && class.kind() == "class_declaration"
        && id.kind() == "identifier"
        && text(id, s) == text(class.child_by_field_name("name")?, s))
    .then_some(())
}

// A write through a forwarding module may reach a class in another file.
// A source in this list only removes proof: import aliases, export lists and
// CommonJS object exports never establish a new positive receiver binding.
pub(super) fn forwarded(path: &str, root: Node<'_>, s: &str) -> Vec<String> {
    if !s.contains("export") {
        return Vec::new();
    }
    let mut paths = HashSet::new();
    let mut local = s.contains("exports") && (s.contains("require") || s.contains("import"));
    for n in named(root).filter(|n| n.kind() == "export_statement" && !super::has(*n, &["type"])) {
        if named(n)
            .any(|k| k.kind() == "export_clause" && named(k).all(|e| super::has(e, &["type"])))
        {
            continue;
        }
        if let Some(spec) = n.child_by_field_name("source") {
            if let Some(v) = module_key(path, text(spec, s)) {
                paths.insert(v);
            }
        } else if n
            .child_by_field_name("declaration")
            .is_none_or(|d| d.kind() == "lexical_declaration" || d.kind() == "variable_declaration")
        {
            local = true;
        }
    }
    // A locally re-exported value may have several import aliases. Restrict
    // the alternatives to relative value dependencies of this source file.
    if local {
        for n in
            named(root).filter(|n| n.kind() == "import_statement" && !super::has(*n, &["type"]))
        {
            if let Some(v) = n
                .child_by_field_name("source")
                .and_then(|spec| module_key(path, text(spec, s)))
            {
                paths.insert(v);
            }
        }
        if s.contains("require") || s.contains("import") {
            let mut stack = vec![root];
            while let Some(n) = stack.pop() {
                stack.extend(named(n));
                if let Some(v) = require(n, s).and_then(|spec| module_key(path, text(spec, s))) {
                    paths.insert(v);
                }
            }
        }
    }
    if paths.len() > 256 || paths.iter().any(|p| p.is_empty()) {
        return vec![String::new()];
    }
    let mut paths = paths.into_iter().map(|v| v.to_string()).collect::<Vec<_>>();
    paths.sort_unstable();
    paths
}

pub(super) fn inspect(path: &str, root: Node<'_>, s: &str) -> Vec<ImportedWrites> {
    if (!s.contains("import") && !s.contains("require"))
        || ![
            "extends",
            "prototype",
            "__proto__",
            "setPrototypeOf",
            "getPrototypeOf",
            "\\u",
            "\\x",
        ]
        .iter()
        .any(|key| s.contains(key))
    {
        return vec![];
    }
    let mut modules = Modules::default();
    let mut bases = vec![];
    let mut writes = vec![];
    let mut scans = 4;
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        // A TypeScript typeof in type position has no runtime effect.
        // Keep walking runtime typeof expressions (unary_expression).
        if n.kind() == "type_query" && !n.has_error() {
            continue;
        }
        stack.extend(named(n));
        match n.kind() {
            "import_statement" => modules.import(path, n, s),
            "variable_declarator" | "assignment_expression" => modules.bind(path, n, s),
            "call_expression" => {
                if let Some(spec) = require(n, s).and_then(|v| module_key(path, text(v, s))) {
                    modules.all.insert(spec);
                }
            }
            "class_heritage" => {
                let mut expr = named(n).find(|v| v.kind() != "comment");
                if expr.is_some_and(|x| x.kind() == "extends_clause") {
                    expr = expr.and_then(|x| x.child_by_field_name("value"));
                }
                if let Some(x) = expr.filter(|v| v.kind() != "implements_clause") {
                    let Some(class) = n.parent() else {
                        return unknown();
                    };
                    let base = origin(x, s);
                    bases.push((base, class));
                    if let Some(base) = base {
                        if let Some(name) = class.child_by_field_name("name") {
                            modules
                                .aliases
                                .entry(text(name, s))
                                .or_default()
                                .insert(base);
                        }
                        if let Some(decl) = class.parent().filter(|p| {
                            p.kind() == "variable_declarator" || p.kind() == "assignment_expression"
                        }) {
                            if let Some(id) = decl
                                .child_by_field_name("name")
                                .or_else(|| decl.child_by_field_name("left"))
                                .filter(|n| n.kind() == "identifier")
                            {
                                modules.aliases.entry(text(id, s)).or_default().insert(base);
                            }
                        }
                    }
                }
            }
            "member_expression" | "subscript_expression" => {
                if let Some(write) = prototype(n, s, root, &mut scans) {
                    let exposure = scans > 0
                        && n.child_by_field_name("property")
                            .is_some_and(|key| text(key, s) == "getPrototypeOf")
                        && !broad_write(n, s);
                    writes.push((write, exposure));
                }
            }
            _ => (),
        }
    }
    if modules.all.is_empty() || bases.is_empty() && writes.is_empty() {
        return vec![];
    }
    // Bound expansion across nested classes and fan-out to possible
    // imports. If a file exhausts either budget it can only remove proof.
    if modules.all.len() > 512 || writes.len() + bases.len() > 8192 {
        return unknown();
    }
    let mut remaining = s.len().saturating_mul(8);
    let mut projected = 0usize;
    let mut out = HashMap::<&str, ImportedWrites>::new();
    for (base, class) in bases {
        let linked = modules.resolve(base);
        if linked.is_empty() {
            continue;
        }
        let Some(left) = remaining.checked_sub(class.byte_range().len()) else {
            return unknown();
        };
        remaining = left;
        let mut names = HashSet::new();
        if super::overrides::scan(class, s, &mut names, false).is_none() {
            names = HashSet::from([""]);
        }
        projected += names.len().max(1) * linked.len();
        if projected > 8192 {
            return unknown();
        }
        let cost = names
            .iter()
            .map(|k| k.len())
            .sum::<usize>()
            .saturating_mul(linked.len());
        let Some(left) = remaining.checked_sub(cost) else {
            return unknown();
        };
        remaining = left;
        for module in linked {
            let row = out.entry(module).or_default();
            row.inherits = true;
            row.derived.extend(names.iter().copied().map(str::to_owned));
        }
    }
    for ((base, slot), exposure) in writes {
        let linked = modules.resolve(base);
        projected += linked.len();
        if projected > 8192 {
            return unknown();
        }
        let Some(left) = remaining.checked_sub(slot.len().saturating_mul(linked.len())) else {
            return unknown();
        };
        remaining = left;
        for module in linked {
            let row = out.entry(module).or_default();
            if exposure {
                row.reflected = true
            } else {
                row.prototype.push(slot.to_owned())
            }
        }
    }
    let mut rows = out
        .into_iter()
        .map(|(module, mut row)| {
            row.module = module.to_owned();
            for keys in [&mut row.derived, &mut row.prototype] {
                keys.sort_unstable();
                keys.dedup();
                if keys.len() > 256 || keys.first().is_some_and(String::is_empty) {
                    *keys = vec![String::new()];
                }
            }
            row
        })
        .collect::<Vec<_>>();
    rows.sort_unstable_by(|a, b| a.module.cmp(&b.module));
    rows
}
