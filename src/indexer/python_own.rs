//! A single ordinary mixin or a stdlib Generic parameter does not
//! necessarily hide a child's own method. Only admit literal self calls
//! inside the child. Do not extend this proof to constructed or annotated
//! receivers, superclass lookups, inherited methods, or initializers.
use super::{
    field,
    fields::{collect_writes, direct, unshadowed},
    first_self, kids, module_path, review, text, CodeNode, Scope, Targets,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use tree_sitter::Node;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
enum Base {
    Generic,
    Mixin { module: String, name: String },
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Derived {
    base: Base,
    methods: BTreeMap<String, u32>,
}

impl Targets {
    pub(super) fn own_method(
        &self,
        path: &str,
        class: &str,
        target: &CodeNode,
        hint: &str,
    ) -> bool {
        if self.own_incomplete
            || self.patched_class(class)
            || self.derived_blocks.contains(class)
            || self.derived_writes.contains(class)
        {
            return false;
        }
        let Some(key) = self.derived.get(&(path.into(), class.into())) else {
            return false;
        };
        if key.methods.get(&target.name) != Some(&target.start_line) {
            return false;
        }
        match &key.base {
            Base::Generic => {
                hint == "python_generic_self"
                    && !self.shadows_typing()
                    && !self.derived_writes.contains("Generic")
                    && !self.derived_writes.contains("TypeVar")
            }
            Base::Mixin { module, name } => {
                if hint != "python_own_method"
                    || self.patched_class(name)
                    || self.derived_writes.contains(name)
                {
                    return false;
                }
                let Some(base) = self.module_file(module) else {
                    return false;
                };
                if base != path
                    && (base.ends_with("/__init__.py")
                        || base == "__init__.py"
                        || (!base.contains('/')
                            && module.starts_with("relative:")
                            && !self.paths.contains("__init__.py")))
                {
                    return false;
                }
                self.mixins
                    .get(&(base, name.clone()))
                    .is_some_and(|occupied| !occupied.contains(&target.name))
            }
        }
    }
}

fn only_child(n: Node<'_>) -> Option<Node<'_>> {
    let mut c = kids(n);
    let first = c.next()?;
    c.next().is_none().then_some(first)
}

// Check one direct, prior top-level declaration while ruling out every
// other binding of the same local name, including conditional stores.
fn unique<'t>(
    owner: Node<'t>,
    s: &str,
    name: &str,
    select: impl Fn(Node<'t>) -> bool,
) -> Option<Node<'t>> {
    let mut found = None;
    let mut scope = Scope::default();
    for stmt in kids(owner.parent()?) {
        if !text(stmt, s).contains(name) {
            continue;
        }
        if stmt.end_byte() <= owner.start_byte() && select(stmt) {
            if found.replace(stmt).is_some() {
                return None;
            }
        } else {
            scope.collect(stmt, s);
        }
    }
    (unshadowed(&scope, name) && !scope.aliases.iter().any(|(_, n)| *n == name)).then_some(found)?
}

fn generic(owner: Node<'_>, base: Node<'_>, s: &str) -> Option<Base> {
    let sub = base.child_by_field_name("subscript")?;
    let value = base.child_by_field_name("value")?;
    if value.kind() != "attribute"
        || field(value, "attribute", s) != Some("Generic")
        || sub.kind() != "identifier"
        || kids(base).count() != 2
    {
        return None;
    }
    let ns = value
        .child_by_field_name("object")
        .filter(|n| n.kind() == "identifier")?;
    let alias = text(ns, s);
    let imported = unique(owner, s, alias, |stmt| {
        if stmt.kind() != "import_statement" {
            return false;
        }
        let Some(item) = only_child(stmt) else {
            return false;
        };
        field(item, "name", s).unwrap_or_else(|| text(item, s)) == "typing"
            && field(item, "alias", s).unwrap_or("typing") == alias
    })?;
    let name = text(sub, s);
    let constructor = format!("{alias}.TypeVar");
    unique(owner, s, name, |stmt| {
        if stmt.kind() != "expression_statement" || stmt.start_byte() < imported.end_byte() {
            return false;
        }
        let Some(store) = only_child(stmt).filter(|n| n.kind() == "assignment") else {
            return false;
        };
        let Some(rhs) = store
            .child_by_field_name("right")
            .filter(|n| n.kind() == "call")
        else {
            return false;
        };
        field(store, "left", s) == Some(name)
            && field(rhs, "function", s) == Some(&constructor)
            && rhs
                .child_by_field_name("arguments")
                .and_then(only_child)
                .is_some_and(|arg| {
                    text(arg, s) == format!("'{name}'") || text(arg, s) == format!("\"{name}\"")
                })
    })?;
    Some(Base::Generic)
}

fn one_base(owner: Node<'_>, s: &str, path: &str) -> Option<Base> {
    let base = only_child(owner.child_by_field_name("superclasses")?)?;
    if base.kind() == "subscript" {
        return generic(owner, base, s);
    }
    if base.kind() != "identifier" {
        return None;
    }
    let key = text(base, s);
    let origin = unique(owner, s, key, |stmt| match stmt.kind() {
        "class_definition" => field(stmt, "name", s) == Some(key),
        "import_from_statement" => {
            let mut cursor = stmt.walk();
            let mut items = stmt.children_by_field_name("name", &mut cursor);
            items
                .next()
                .is_some_and(|i| field(i, "alias", s).unwrap_or_else(|| text(i, s)) == key)
                && items.next().is_none()
        }
        _ => false,
    })?;
    if origin.kind() == "class_definition" {
        return Some(Base::Mixin {
            module: path.into(),
            name: key.into(),
        });
    }
    let item = origin.child_by_field_name("name")?;
    let name = field(item, "name", s).unwrap_or_else(|| text(item, s));
    let m = field(origin, "module_name", s)?;
    let module = module_path(path, m).or_else(|| {
        // The checkout itself can be a package. Require an actual package
        // initializer and one sibling file at resolution time.
        let local = m.strip_prefix('.')?;
        (!local.is_empty() && !local.contains('.') && !path.contains('/'))
            .then(|| format!("relative:{local}"))
    })?;
    Some(Base::Mixin {
        module,
        name: name.into(),
    })
}

fn opaque(body: Node<'_>, s: &str) -> bool {
    let mut nodes = vec![body];
    while let Some(n) = nodes.pop() {
        if n.kind() == "identifier"
            && text(n, s) == "self"
            && !matches!(
                n.parent().map(|p| p.kind()),
                Some(
                    "parameters"
                        | "typed_parameter"
                        | "attribute"
                        | "argument_list"
                        | "return_statement"
                        | "keyword_argument"
                )
            )
        {
            return true;
        }
        if n.kind() == "identifier"
            && matches!(
                text(n, s),
                "__dict__"
                    | "__class__"
                    | "__getattribute__"
                    | "__getattr__"
                    | "__setattr__"
                    | "__delattr__"
                    | "__init_subclass__"
                    | "__new__"
                    | "__set_name__"
                    | "__bases__"
                    | "__class_getitem__"
                    | "exec"
                    | "eval"
                    | "vars"
                    | "locals"
                    | "globals"
                    | "setattr"
                    | "delattr"
            )
        {
            return true;
        }
        if n.kind() == "call"
            && field(n, "function", s) == Some("type")
            && n.child_by_field_name("arguments")
                .and_then(only_child)
                .is_some_and(|arg| text(arg, s) == "self")
        {
            return true;
        }
        nodes.extend(kids(n));
    }
    false
}

fn value<'s>(n: Node<'_>, s: &'s str) -> Option<&'s str> {
    let k = n
        .child_by_field_name("left")
        .filter(|k| k.kind() == "identifier")?;
    let name = text(k, s);
    match n.child_by_field_name("right") {
        None if n.child_by_field_name("type").is_some() => Some(name),
        Some(rhs) if name == "__slots__" && text(rhs, s) == "()" => Some(name),
        Some(rhs)
            if !name.starts_with("__")
                && matches!(
                    rhs.kind(),
                    "true" | "false" | "none" | "integer" | "float" | "string"
                ) =>
        {
            Some(name)
        }
        _ => None,
    }
}

// Accept a base with methods and immutable constants only. Reject
// constructors, decorators, descriptor factories and instance writes.
pub(super) fn mixin(owner: Node<'_>, s: &str) -> Option<Vec<String>> {
    let body = owner.child_by_field_name("body")?;
    let mut names = Vec::new();
    for item in direct(body) {
        match item.kind() {
            "string" | "pass_statement" => continue,
            "assignment" => names.push(value(item, s)?.to_owned()),
            "function_definition" => {
                let name = field(item, "name", s)?;
                if name.starts_with("__") || review::replaced(item, s) {
                    return None;
                }
                let param = item.child_by_field_name("parameters")?.named_child(0)?;
                if !(first_self(item, s)
                    || param.kind() == "typed_parameter"
                        && param.named_child(0).is_some_and(|p| text(p, s) == "self"))
                {
                    return None;
                }
                names.push(name.to_owned());
            }
            _ => return None,
        }
    }
    let mut disabled = HashSet::new();
    let mut writes = HashMap::new();
    if opaque(body, s)
        || !collect_writes(body, s, &mut disabled, &mut writes)
        || !writes.is_empty()
        || !disabled.is_empty()
    {
        return None;
    }
    names.sort_unstable();
    Some(names)
}

type Calls = HashMap<String, (String, String, &'static str)>;
// Include nested classes, local imports, grouped expressions and
// module-qualified patch targets. Aliases are evidence against a
// binding only. A subclass of the mixin does not disable its siblings.
#[derive(Default)]
pub(super) struct Vetoes<'s> {
    imports: Vec<(&'s str, &'s str)>,
    children: HashSet<&'s str>,
    writes: HashSet<&'s str>,
}

impl<'s> Vetoes<'s> {
    pub(super) fn observe(&mut self, n: Node<'_>, s: &'s str) {
        match n.kind() {
            "import_from_statement" => {
                let mut cursor = n.walk();
                for item in n.children_by_field_name("name", &mut cursor) {
                    if let (Some(alias), Some(name)) =
                        (field(item, "alias", s), field(item, "name", s))
                    {
                        self.imports.push((alias, name));
                    }
                }
            }
            "class_definition" => {
                if let Some(bases) = n.child_by_field_name("superclasses") {
                    identifiers(bases, s, &mut self.children);
                }
            }
            "assignment"
            | "augmented_assignment"
            | "named_expression"
            | "for_statement"
            | "for_in_clause"
            | "delete_statement"
            | "type_alias_statement" => {
                if let Some(lhs) = n.child_by_field_name("left").or_else(|| n.named_child(0)) {
                    if lhs.kind() != "identifier" {
                        identifiers(lhs, s, &mut self.writes);
                    }
                }
                if let Some(rhs) = n
                    .child_by_field_name("right")
                    .or_else(|| n.child_by_field_name("value"))
                {
                    let v = super::mutations::ungroup(rhs);
                    if matches!(v.kind(), "identifier" | "attribute") {
                        let key = field(v, "attribute", s).unwrap_or_else(|| text(v, s));
                        if key.starts_with(char::is_uppercase) {
                            self.writes.insert(key);
                        }
                    }
                }
            }
            "call"
                if field(n, "function", s).is_some_and(|f| {
                    matches!(
                        f.rsplit('.').next(),
                        Some("setattr" | "delattr" | "__setattr__" | "__delattr__" | "patch")
                    ) || f.ends_with("patch.object")
                }) =>
            {
                if let Some(first) = n
                    .child_by_field_name("arguments")
                    .and_then(|a| a.named_child(0))
                {
                    identifiers(first, s, &mut self.writes);
                }
            }
            _ => {}
        }
    }

    pub(super) fn finish(mut self, d: &mut super::Declarations) {
        for (alias, key) in self.imports {
            if self.writes.contains(alias) {
                self.writes.insert(key);
            }
            if self.children.contains(alias) {
                self.children.insert(key);
            }
        }
        d.derived_blocks = self.children.into_iter().map(str::to_string).collect();
        d.derived_blocks.sort_unstable();
        d.derived_writes = self.writes.into_iter().map(str::to_string).collect();
        d.derived_writes.sort_unstable();
    }
}

fn identifiers<'s>(node: Node<'_>, s: &'s str, keys: &mut HashSet<&'s str>) {
    let mut pending = vec![node];
    while let Some(n) = pending.pop() {
        if n.kind() == "identifier" {
            let name = text(n, s);
            if name != "self" && name != "cls" {
                keys.insert(name);
            }
        } else {
            pending.extend(kids(n));
        }
    }
}

pub(super) fn child(
    owner: Node<'_>,
    s: &str,
    path: &str,
    name: &str,
    (module, classes): (&Scope<'_>, &HashMap<&str, (String, &str)>),
    calls: &mut Calls,
) -> Option<Derived> {
    let body = owner.child_by_field_name("body")?;
    if !text(body, s).contains("self") {
        return None;
    }
    let base = one_base(owner, s, path)?;
    let mut funcs = Vec::new();
    let mut methods = BTreeMap::new();
    let mut disabled = HashSet::new();
    for item in direct(body) {
        match item.kind() {
            "string" | "pass_statement" => continue,
            "assignment" => {
                disabled.insert(value(item, s)?);
            }
            "decorated_definition" => {
                let def = item.child_by_field_name("definition")?;
                let mut ds = kids(item).filter(|n| n.kind() == "decorator");
                let dec = text(ds.next()?, s).strip_prefix('@')?;
                if ds.next().is_some()
                    || !matches!(dec, "property" | "classmethod" | "staticmethod")
                    || !unshadowed(module, dec)
                    || classes.contains_key(dec)
                    || disabled.contains(dec)
                    || methods.contains_key(dec)
                    || (dec == "property" && !first_self(def, s))
                    || (dec == "classmethod"
                        && def
                            .child_by_field_name("parameters")
                            .and_then(|p| p.named_child(0))
                            .is_none_or(|p| text(p, s) != "cls"))
                    || def.kind() != "function_definition"
                    || review::replaced(def, s)
                {
                    return None;
                }
                let mut scope = Scope::default();
                scope.collect(def.child_by_field_name("body")?, s);
                if scope.dynamic
                    || scope
                        .mutations
                        .iter()
                        .any(|(obj, key)| *obj == "cls" || *obj == "self" && *key == "*")
                {
                    return None;
                }
                disabled.insert(field(def, "name", s)?);
            }
            "function_definition" => {
                let key = field(item, "name", s)?;
                if review::replaced(item, s) || !first_self(item, s) {
                    return None;
                }
                if !key.starts_with("__")
                    && methods
                        .insert(key.to_owned(), item.start_position().row as u32 + 1)
                        .is_some()
                {
                    return None;
                }
                if key != "__init__" {
                    funcs.push(item);
                }
            }
            _ => return None,
        }
    }
    if methods.is_empty() || funcs.is_empty() || opaque(body, s) {
        return None;
    }
    let mut writes = HashMap::new();
    if !collect_writes(body, s, &mut disabled, &mut writes) {
        return None;
    }
    methods.retain(|k, _| !disabled.contains(k.as_str()) && !writes.contains_key(k.as_str()));
    let mut sites = Vec::new();
    for item in funcs {
        let scope = review::local_scope(item, s)?;
        if scope
            .mutations
            .iter()
            .any(|(obj, key)| *obj == "self" && (*key == "*" || methods.contains_key(*key)))
        {
            return None;
        }
        for call in scope.calls {
            if call.object == "self" && methods.contains_key(call.method) {
                sites.push(call.position);
            }
        }
    }
    if sites.is_empty() {
        return None;
    }
    let hint = match base {
        Base::Generic => "python_generic_self",
        Base::Mixin { .. } => "python_own_method",
    };
    for at in sites {
        calls
            .entry(at)
            .or_insert_with(|| (path.into(), name.into(), hint));
    }
    Some(Derived { base, methods })
}
