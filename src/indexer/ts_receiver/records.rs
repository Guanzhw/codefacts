//! Recover only lexical calls in a single plain class. A bracket write to
//! a fresh record held in a field need not replace the method on its owner.
//! The field itself is a dependency, including when another module writes it.
use super::{common_keys, enclosing_method, has, lexical, named, text, HashMap, HashSet, Node};

fn own<'s>(n: Node<'_>, s: &'s str) -> Option<&'s str> {
    (n.kind() == "member_expression" && n.child_by_field_name("object")?.kind() == "this")
        .then(|| n.child_by_field_name("property"))
        .flatten()
        .filter(|v| v.kind() == "property_identifier")
        .map(|k| text(k, s))
}

fn fresh(n: Node<'_>, s: &str) -> bool {
    (n.kind() == "object" && named(n).next().is_none())
        || (n.kind() == "call_expression"
            && !has(n, &["?.", "optional_chain"])
            && n.child_by_field_name("function")
                .is_some_and(|f| text(f, s) == "Object.create")
            && n.child_by_field_name("arguments").is_some_and(|a| {
                a.named_child_count() == 1 && named(a).next().is_some_and(|k| k.kind() == "null")
            }))
}

// Local construction must be an unconditional statement, before any use.
// Reject a competing declaration, setter, write or receiver escape.
fn collect<'s>(root: Node<'_>, s: &'s str) -> Option<Vec<&'s str>> {
    let mut classes = named(root)
        .map(|n| n.child_by_field_name("declaration").unwrap_or(n))
        .filter(|n| n.kind() == "class_declaration");
    let class = classes.next()?;
    if classes.next().is_some() {
        return None;
    }
    let body = class.child_by_field_name("body")?;
    let mut props = HashSet::new();
    let mut init = HashMap::new();
    let mut statements = HashSet::new();
    let mut constructor = None;
    for d in named(body) {
        let key = d
            .child_by_field_name("name")
            .or_else(|| d.child_by_field_name("property"))?;
        if has(
            d,
            &[
                "static",
                "override_modifier",
                "decorator",
                "abstract",
                "declare",
                "accessor",
                "?",
            ],
        ) {
            return None;
        }
        if key.kind() == "computed_property_name"
            && text(key, s) == "[Symbol.toStringTag]"
            && has(d, &["get"])
            && super::symbol_keys::symbol_syntax(root, s)
        {
            continue;
        }
        if key.kind() != "property_identifier"
            || !props.insert(text(key, s))
            || has(d, &["get", "set"])
        {
            return None;
        }
        if d.kind() == "public_field_definition" && d.child_by_field_name("value").is_none() {
            continue;
        }
        if d.kind() != "method_definition" {
            return None;
        }
        if text(key, s) != "constructor" {
            continue;
        }
        constructor = Some(d);
        if super::returns_value(d)
            || named(d.child_by_field_name("parameters")?).any(|a| {
                has(
                    a,
                    &[
                        "readonly",
                        "override_modifier",
                        "accessibility_modifier",
                        "decorator",
                    ],
                )
            })
        {
            return None;
        }
        let block = d.child_by_field_name("body")?;
        for stmt in named(block).filter(|n| n.kind() == "expression_statement") {
            let Some(a) = named(stmt)
                .next()
                .filter(|x| x.kind() == "assignment_expression")
            else {
                continue;
            };
            let Some(k) = own(a.child_by_field_name("left")?, s) else {
                continue;
            };
            if fresh(a.child_by_field_name("right")?, s) {
                if k.len() > 128 || init.len() >= 16 || init.insert(k, a.end_byte()).is_some() {
                    return None;
                }
                statements.insert(a.id());
            }
        }
    }
    if init.is_empty() {
        return None;
    }
    let ctor = constructor?;
    let ready = *init.values().max()?;
    let mut required = HashSet::new();
    let mut todo = vec![root];
    let mut budget = 8;
    while let Some(n) = todo.pop() {
        todo.extend(named(n));
        match n.kind() {
            "class"
            | "class_heritage"
            | "abstract_class_declaration"
            | "with_statement"
            | "decorator"
            | "class_static_block"
            | "internal_module"
            | "ambient_declaration"
            | "super" => return None,
            "class_declaration" if n != class => return None,
            "return_statement" if n.start_byte() < ready && n.start_byte() > ctor.start_byte() => {
                return None
            }
            "this" => {
                let m = n.parent()?;
                let k = own(m, s)?;
                let method = enclosing_method(m)?;
                if method.parent() != Some(body) || k == "valueOf" {
                    return None;
                }
                if method == ctor && m.start_byte() < ready {
                    let a = m.parent()?;
                    if a.kind() != "assignment_expression"
                        || a.child_by_field_name("left") != Some(m)
                    {
                        return None;
                    }
                }
            }
            "identifier"
            | "property_identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern"
            | "string_fragment" => match text(n, s) {
                "eval" | "__proto__" | "prototype" | "Proxy" | "Reflect" | "setPrototypeOf"
                | "defineProperties" | "defineProperty" | "__defineGetter__"
                | "__defineSetter__" | "globalThis" | "global" | "window" | "call" | "apply"
                | "bind" => return None,
                "Object" => {
                    let m = n.parent()?;
                    let call = m.parent()?;
                    if n.kind() != "identifier"
                        || m.child_by_field_name("object") != Some(n)
                        || call.kind() != "call_expression"
                        || call.child_by_field_name("function") != Some(m)
                        || has(call, &["?.", "optional_chain"])
                    {
                        return None;
                    }
                    match text(m, s) {
                        "Object.keys" | "Object.values" | "Object.create" => (),
                        "Object.assign" => {
                            let field = named(call.child_by_field_name("arguments")?).next()?;
                            required.insert(own(field, s)?);
                        }
                        _ => return None,
                    }
                }
                "assign"
                    if n.kind() != "property_identifier"
                        || text(n.parent()?, s) != "Object.assign" =>
                {
                    return None
                }
                "constructor"
                    if n.parent().is_none_or(|p| {
                        p.kind() != "method_definition" || p.child_by_field_name("name") != Some(n)
                    }) =>
                {
                    return None
                }
                _ => (),
            },
            "assignment_expression"
            | "augmented_assignment_expression"
            | "update_expression"
            | "for_in_statement"
            | "unary_expression" => {
                if n.kind() == "unary_expression" && !has(n, &["delete"]) {
                    continue;
                }
                let dest = n
                    .child_by_field_name("left")
                    .or_else(|| n.child_by_field_name("argument"))?;
                match dest.kind() {
                    "identifier" => (),
                    "object_pattern"
                        if named(dest)
                            .all(|k| k.kind() == "shorthand_property_identifier_pattern") => {}
                    "member_expression"
                        if statements.contains(&n.id())
                            || !init
                                .contains_key(text(dest.child_by_field_name("property")?, s)) => {}
                    "subscript_expression" if n.kind() == "assignment_expression" => {
                        if let Some(k) = own(dest.child_by_field_name("object")?, s) {
                            required.insert(k);
                        } else if !common_keys::fresh_record(root, dest, s, &mut budget) {
                            return None;
                        }
                    }
                    _ => return None,
                }
            }
            "call_expression"
                if n.child_by_field_name("function")
                    .is_some_and(|k| k.kind() == "subscript_expression") =>
            {
                return None
            }
            _ => (),
        }
    }
    if required.is_empty() || !required.iter().all(|k| init.contains_key(k)) {
        return None;
    }
    let mut slots = required.into_iter().collect::<Vec<_>>();
    slots.sort_unstable();
    Some(slots)
}

pub(super) fn recover(
    root: Node<'_>,
    s: &str,
    sites: &HashMap<String, lexical::Site>,
    out: &mut HashMap<String, String>,
) -> Option<String> {
    if sites.is_empty()
        || !s.contains('[')
        || !s.contains("constructor")
        || root.descendant_count() > 80_000
        || s.len() > 256 * 1024
        || s.contains("\\u")
        || s.contains("\\x")
    {
        return None;
    }
    let keys = collect(root, s)?;
    for (at, site) in sites {
        if site.doc_line.is_none() {
            out.insert(at.clone(), site.id.clone());
        }
    }
    Some(keys.join(","))
}

// Collect compact vetoes only. The owner is not necessarily edited when
// a consumer overwrites a slot of an instance returned through a factory.
// Include aliases by treating a write as relevant to all local dependencies
// of that consumer. Restrict *positive* proof to the owner file.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(super) struct Inputs {
    pub(super) recovers: bool,
    paths: Vec<String>,
    keys: Vec<String>,
}

impl Inputs {
    pub(super) fn empty(&self) -> bool {
        !self.recovers && self.paths.is_empty()
    }
}

// Share collect_functions' walk. Store a sorted list of dependency paths
// and literal property writes, never their Cartesian product.
#[derive(Default)]
pub(super) struct Scan<'a> {
    paths: HashSet<std::rc::Rc<str>>,
    keys: HashSet<&'a str>,
    unknown: bool,
}

impl<'a> Scan<'a> {
    pub(super) fn new(root: Node<'_>, s: &str) -> Option<Self> {
        (s.contains('.') && (s.contains("import") || s.contains("require"))).then(|| Self {
            unknown: root.has_error() || s.contains("\\u") || s.contains("\\x"),
            ..Self::default()
        })
    }
    pub(super) fn visit(&mut self, n: Node<'_>, s: &'a str, path: &str) {
        let source = match n.kind() {
            "import_statement" => n.child_by_field_name("source"),
            "call_expression" => super::mutations::require(n, s),
            _ => None,
        };
        if let Some(m) = source.and_then(|v| super::mutations::module_key(path, text(v, s))) {
            if self.paths.len() <= 256 {
                self.paths.insert(m);
            }
        }
        if self.unknown {
            return;
        }
        match n.kind() {
            "property_identifier"
            | "identifier"
            | "shorthand_property_identifier_pattern"
            | "string_fragment"
                if matches!(
                    text(n, s),
                    "eval"
                        | "assign"
                        | "defineProperty"
                        | "defineProperties"
                        | "setPrototypeOf"
                        | "Reflect"
                        | "__defineSetter__"
                        | "__defineGetter__"
                        | "call"
                        | "apply"
                        | "bind"
                ) =>
            {
                self.unknown = true
            }
            "assignment_expression"
            | "augmented_assignment_expression"
            | "for_in_statement"
            | "unary_expression"
            | "update_expression" => {
                if n.kind() == "unary_expression" && !has(n, &["delete"]) {
                    return;
                }
                let Some(lhs) = n
                    .child_by_field_name("left")
                    .or_else(|| n.child_by_field_name("argument"))
                else {
                    self.unknown = true;
                    return;
                };
                if lhs.kind() == "identifier"
                    || (n.kind() == "for_in_statement" && has(n, &["const", "let"]))
                {
                    return;
                }
                if let Some(key) =
                    lexical::written_name(lhs, s).filter(|k| k.len() <= 128 && !k.contains('\\'))
                {
                    self.keys.insert(key);
                    self.unknown = self.keys.len() > 128
                        || matches!(key, "__proto__" | "prototype" | "constructor");
                } else {
                    self.unknown = true
                }
            }
            _ => (),
        }
    }
    pub(super) fn finish(self, out: &mut Inputs) {
        if self.paths.is_empty() || self.keys.is_empty() && !self.unknown {
            return;
        }
        if self.paths.len() > 256 || self.paths.iter().any(|m| m.len() > 512) {
            out.paths.push(String::new());
        } else {
            out.paths = self.paths.into_iter().map(|m| m.to_string()).collect();
            out.paths.sort_unstable();
        }
        if self.unknown {
            out.keys.push(String::new())
        } else {
            out.keys = self.keys.into_iter().map(str::to_owned).collect();
            out.keys.sort_unstable();
        }
    }
}

#[derive(Default)]
pub(super) struct Vetoes {
    affected: HashMap<String, HashSet<String>>,
    incomplete: bool,
}

impl Vetoes {
    pub(super) fn build(&mut self, files: &HashMap<String, super::Declarations>) {
        if !files.values().any(|d| d.overrides.records.recovers) {
            return;
        }
        let mut remaining = 1024 * 1024usize;
        let mut consumers = HashMap::<&str, Vec<&Inputs>>::new();
        let mut via = HashMap::<&str, Vec<&str>>::new();
        for (path, d) in files {
            let from = super::mutations::stem(path);
            let r = &d.overrides.records;
            for module in &r.paths {
                consumers.entry(module).or_default().push(r);
            }
            for module in d.overrides.forwarded.iter().map(String::as_str).chain(
                d.overrides
                    .incoming
                    .iter()
                    .filter(|v| v.inherits)
                    .map(|v| v.module.as_str()),
            ) {
                via.entry(module).or_default().push(from);
            }
        }
        for (path, d) in files {
            if !d.overrides.records.recovers {
                continue;
            }
            let mut todo = vec![super::mutations::stem(path), ""];
            let mut seen = HashSet::new();
            let mut bad = HashSet::new();
            while let Some(module) = todo.pop() {
                if !seen.insert(module) {
                    continue;
                }
                if let Some(dir) = module.strip_suffix("/index") {
                    todo.push(dir);
                }
                if let Some(forward) = via.get(module) {
                    let Some(left) = remaining.checked_sub(forward.len()) else {
                        self.incomplete = true;
                        return;
                    };
                    remaining = left;
                    todo.extend(forward);
                }
                if let Some(rows) = consumers.get(module) {
                    for row in rows {
                        for k in &row.keys {
                            let Some(left) = remaining.checked_sub(k.len() + 1) else {
                                self.incomplete = true;
                                return;
                            };
                            remaining = left;
                            if k.is_empty() {
                                bad.clear();
                                bad.insert(String::new());
                                break;
                            }
                            bad.insert(k.clone());
                        }
                        if bad.contains("") {
                            break;
                        }
                    }
                    if bad.contains("") {
                        break;
                    }
                }
            }
            self.affected.insert(path.clone(), bad);
        }
    }
    pub(super) fn allows(&self, path: &str, name: &str, fields: &str) -> bool {
        !self.incomplete
            && self.affected.get(path).is_some_and(|bad| {
                !bad.contains("")
                    && !bad.contains(name)
                    && !fields.split(',').any(|k| bad.contains(k))
            })
    }
}
