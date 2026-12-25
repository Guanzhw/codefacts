//! Collect one ordinary class per CommonJS module. Follow only a
//! bounded chain of explicit, unique local exports in lineage.
mod lineage;
use super::super::{
    common_class::{declaration, identifier, own, single},
    common_keys::{path_for, spec},
    enclosing_method, with_parent,
};
use super::{
    has, line, named, receiver_method, text, token_position, CodeNode, Facts, HashMap, HashSet,
    Node, NodeKind, Owner, Targets,
};

// Cannot collide with an ES identifier. Only explicit CommonJS exports qualify.
const SLOT: &str = "module.exports";

// A literal property on a required module is not a direct class export.
// Keep it as a terminal boundary. It can explain the review of an own
// slot, never the class it denotes, a constructor or a further hop.
fn terminal_parent(root: Node<'_>, class: Node<'_>, path: &str, s: &str) -> Option<u32> {
    let base = single(named(class).find(|n| n.kind() == "class_heritage")?)?;
    if base.kind() != "identifier" {
        return None;
    }
    let mut found = None;
    for (id, up) in with_parent(root) {
        if id == base || !identifier(id) || text(id, s) != text(base, s) {
            continue;
        }
        let var = up?;
        let rhs = var.child_by_field_name("value")?;
        if found.is_some()
            || var.end_byte() > class.start_byte()
            || declaration(rhs, root)? != id
            || rhs.kind() != "member_expression"
            || !own(text(rhs.child_by_field_name("property")?, s))
            || has(rhs, &["optional_chain", "?."])
        {
            return None;
        }
        let raw = spec(rhs.child_by_field_name("object")?, s)?;
        if path_for(path, raw)? == path {
            return None;
        }
        found = Some(line(var.parent()?));
    }
    found
}

// A registration may receive a named flag or a flat list of flags.
// Do not use a member read as evidence that the helper is harmless.
fn flag_value(n: Node<'_>, s: &str) -> bool {
    n.kind() == "member_expression"
        && !has(n, &["optional_chain", "?."])
        && n.child_by_field_name("object")
            .is_some_and(|v| v.kind() == "identifier" && own(text(v, s)))
        && n.child_by_field_name("property")
            .is_some_and(|v| own(text(v, s)))
}

// Preserve a source trail when a named local class was passed to an
// ordinary helper. A helper can change the prototype, so this evidence
// can never create a static relationship.
fn passed_to(class: Node<'_>, token: Node<'_>, s: &str) -> Option<(String, u32)> {
    let args = token.parent()?;
    let call = args.parent()?;
    let function = call.child_by_field_name("function")?;
    let helper = text(function, s);
    if args.kind() != "arguments"
        || named(args).next()? != token
        || call.kind() != "call_expression"
        || function.kind() != "identifier"
        || has(call, &["?.", "optional_chain"])
        || call.parent()?.kind() != "expression_statement"
        || call.parent()?.parent()?.kind() != "program"
        || call.start_byte() < class.end_byte()
        || helper.len() > 128
        || !own(helper)
        || matches!(
            helper,
            "require" | "eval" | "Function" | "setPrototypeOf" | "defineProperty" | "assign"
        )
        || !named(args).skip(1).all(|n| {
            matches!(n.kind(), "string" | "number" | "null" | "true" | "false")
                || flag_value(n, s)
                || n.kind() == "array"
                    && n.named_child_count() <= 32
                    && named(n).all(|v| flag_value(v, s))
        })
    {
        return None;
    }
    Some((helper.to_owned(), line(function)))
}
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(in crate::indexer::ts_receiver) struct Site {
    module: String,
    child: String,
    base: String,
    import: u32,
    extends: u32,
    helper: Option<(String, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exposed: Option<u32>,
}
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Parent {
    link: Site,
    shadow: Vec<String>,
}

// The spelling of a parameter does not by itself refer to the loader.
// Only allow a plain parameter, or a simple shorthand in the formal list,
// and uses inside that function's body. This never enables a static edge.
fn parameter_use(mut n: Node<'_>, s: &str) -> bool {
    let word = text(n, s);
    for _ in 0..24 {
        let Some(p) = n.parent() else { return false };
        if matches!(
            p.kind(),
            "method_definition" | "arrow_function" | "function_expression" | "function_declaration"
        ) {
            let Some(args) = p.child_by_field_name("parameters") else {
                return false;
            };
            if args.named_child_count() > 24
                || (n != args && p.child_by_field_name("body") != Some(n))
            {
                return false;
            }
            return named(args).any(|param| {
                param.kind() == "identifier" && text(param, s) == word
                    || param.kind() == "object_pattern"
                        && param.named_child_count() <= 24
                        && named(param).any(|key| {
                            key.kind() == "shorthand_property_identifier_pattern"
                                && text(key, s) == word
                        })
            });
        }
        n = p;
    }
    false
}

// The only other use may be an unrelated static property in the base
// expression for a different class, as in Child.Meta = class extends
// (Base.Meta) {}. A computed property or alias is not accepted.
fn secondary_heritage(n: Node<'_>, s: &str) -> bool {
    let Some(member) = n.parent() else {
        return false;
    };
    if member.kind() != "member_expression"
        || member.child_by_field_name("object") != Some(n)
        || !member
            .child_by_field_name("property")
            .is_some_and(|v| own(text(v, s)))
    {
        return false;
    }
    let mut p = member.parent();
    if let Some(q) = p.filter(|q| q.kind() == "parenthesized_expression") {
        p = q.parent();
    }
    p.is_some_and(|v| v.kind() == "class_heritage")
}

fn prototype_check(n: Node<'_>, class: Node<'_>, s: &str) -> bool {
    let Some(proto) = n.parent() else {
        return false;
    };
    let Some(slot) = proto.parent() else {
        return false;
    };
    proto.kind() == "member_expression"
        && proto
            .child_by_field_name("object")
            .is_some_and(|x| text(x, s) == text(class, s))
        && slot.kind() == "member_expression"
        && slot.child_by_field_name("object") == Some(proto)
        && slot
            .child_by_field_name("property")
            .is_some_and(|v| own(text(v, s)))
        && slot
            .parent()
            .is_some_and(|cmp| cmp.kind() == "binary_expression" && has(cmp, &["===", "!=="]))
}

struct Export<'t> {
    class: Node<'t>,
    left: Node<'t>,
    value: Node<'t>,
}

fn exported<'t>(root: Node<'t>, s: &str) -> Option<Export<'t>> {
    let assign = named(root)
        .filter(|n| n.kind() == "expression_statement")
        .filter_map(single)
        .find(|n| {
            n.kind() == "assignment_expression"
                && n.child_by_field_name("left")
                    .is_some_and(|v| text(v, s) == SLOT)
        })?;
    let left = assign.child_by_field_name("left")?;
    let value = assign.child_by_field_name("right")?;
    let class = match value.kind() {
        "class" => value,
        "identifier" => named(root).find(|n| {
            n.kind() == "class_declaration"
                && n.end_byte() <= assign.start_byte()
                && n.child_by_field_name("name")
                    .is_some_and(|k| text(k, s) == text(value, s))
        })?,
        _ => return None,
    };
    Some(Export { class, left, value })
}

// A mutable lexical name can still have a single immutable use. The
// complete identifier pass below rejects every other occurrence (including
// writes, shadows, updates, destructuring, aliases and shorthand captures).
// Do not use this exception for constructor or factory value propagation.
fn base_alias<'t>(call: Node<'t>, root: Node<'t>) -> Option<Node<'t>> {
    if let Some(id) = declaration(call, root) {
        return Some(id);
    }
    let var = call.parent()?;
    let statement = var.parent()?;
    if var.kind() != "variable_declarator"
        || var.child_by_field_name("value")? != call
        || statement.kind() != "lexical_declaration"
        || !has(statement, &["let"])
        || statement.parent()? != root
        || single(statement)? != var
    {
        return None;
    }
    var.child_by_field_name("name")
        .filter(|id| id.kind() == "identifier")
}

fn parent_binding<'t>(
    root: Node<'t>,
    class: Node<'t>,
    path: &str,
    s: &str,
) -> Option<(Node<'t>, Node<'t>, String)> {
    let parent = single(named(class).find(|n| n.kind() == "class_heritage")?)?;
    if parent.kind() != "identifier" {
        return None;
    }
    for v in named(root)
        .take_while(|n| n.end_byte() <= class.start_byte())
        .filter_map(single)
    {
        let Some(call) = v.child_by_field_name("value") else {
            continue;
        };
        let Some(alias) = base_alias(call, root) else {
            continue;
        };
        if text(alias, s) == text(parent, s) {
            let module = path_for(path, spec(call, s)?)?;
            return Some((parent, alias, module));
        }
    }
    None
}

// A class can carry static metadata without exposing its prototype.
// Keep only a top-level assignment and a plain return of a named value.
fn metadata(n: Node<'_>, s: &str) -> bool {
    n.parent().is_some_and(|p| {
        p.kind() == "member_expression"
            && p.child_by_field_name("object") == Some(n)
            && p.child_by_field_name("property")
                .is_some_and(|v| own(text(v, s)))
            && p.parent().is_some_and(|a| {
                a.kind() == "return_statement"
                    || a.kind() == "assignment_expression"
                        && a.child_by_field_name("left") == Some(p)
                        && a.parent().is_some_and(|stmt| {
                            stmt.kind() == "expression_statement"
                                && stmt.parent().is_some_and(|r| r.kind() == "program")
                        })
            })
    })
}

// A static data table is on the constructor, not the instance prototype.
// Its values must be scalar literals. A second declaration, an accessor,
// computed key, spread, alias or write does not qualify.
fn data_literal(v: Node<'_>, s: &str) -> bool {
    let scalar = |n: Node<'_>| matches!(n.kind(), "string" | "number" | "true" | "false" | "null");
    match v.kind() {
        "array" => named(v).all(scalar),
        "object" => named(v).all(|pair| {
            pair.kind() == "pair"
                && pair.child_by_field_name("key").is_some_and(|k| {
                    matches!(k.kind(), "property_identifier" | "string" | "number")
                        && own(text(k, s).trim_matches(['\'', '"']))
                })
                && pair.child_by_field_name("value").is_some_and(scalar)
        }),
        _ => false,
    }
}

fn literal_tables<'s>(root: Node<'_>, name: Node<'_>, s: &'s str) -> HashSet<&'s str> {
    let mut seen = HashSet::new();
    let mut tables = HashSet::new();
    for assign in named(root)
        .filter(|stmt| stmt.kind() == "expression_statement")
        .filter_map(single)
    {
        if assign.kind() != "assignment_expression" {
            continue;
        }
        let Some(lhs) = assign.child_by_field_name("left") else {
            continue;
        };
        if lhs.kind() != "member_expression"
            || !lhs
                .child_by_field_name("object")
                .is_some_and(|v| v.kind() == "identifier" && text(v, s) == text(name, s))
        {
            continue;
        }
        let Some(field) = lhs.child_by_field_name("property") else {
            continue;
        };
        let field = text(field, s);
        if !own(field) || !seen.insert(field) {
            tables.remove(field);
        } else if assign
            .child_by_field_name("right")
            .is_some_and(|v| data_literal(v, s))
        {
            tables.insert(field);
        }
    }
    tables
}

fn data_read(id: Node<'_>, s: &str, tables: &HashSet<&str>) -> bool {
    let Some(member) = id.parent() else {
        return false;
    };
    if member.kind() != "member_expression"
        || member.child_by_field_name("object") != Some(id)
        || !member
            .child_by_field_name("property")
            .is_some_and(|v| tables.contains(text(v, s)))
    {
        return false;
    }
    let Some(use_) = member.parent() else {
        return false;
    };
    match use_.kind() {
        "for_in_statement" => {
            use_.child_by_field_name("right") == Some(member) && has(use_, &["of"])
        }
        "subscript_expression" => {
            use_.child_by_field_name("object") == Some(member)
                && use_.parent().is_some_and(|p| match p.kind() {
                    "binary_expression" => has(p, &["||", "&&", "??"]),
                    "assignment_expression" if p.child_by_field_name("right") == Some(use_) => {
                        p.child_by_field_name("left").is_some_and(|lhs| {
                            lhs.kind() == "member_expression"
                                && lhs
                                    .child_by_field_name("object")
                                    .is_some_and(|v| v.kind() == "this")
                                && lhs
                                    .child_by_field_name("property")
                                    .is_some_and(|v| own(text(v, s)))
                        })
                    }
                    _ => false,
                })
        }
        _ => false,
    }
}

// Inspecting enumerable keys or copying into a fresh literal is not a
// direct write to an imported prototype. This exception affects super
// only. The full scan still rejects shadowed builtins and class escapes.
fn local_object_use(member: Node<'_>, s: &str) -> bool {
    let Some(call) = member.parent() else {
        return false;
    };
    if member.kind() != "member_expression"
        || call.kind() != "call_expression"
        || call.child_by_field_name("function") != Some(member)
        || has(call, &["?.", "optional_chain"])
    {
        return false;
    }
    let Some(args) = call.child_by_field_name("arguments") else {
        return false;
    };
    let Some(dst) = named(args).next() else {
        return false;
    };
    match text(member, s) {
        "Object.keys" => single(args) == Some(dst) && dst.kind() == "identifier",
        "Object.assign" if dst.kind() == "object" => named(dst).all(|p| {
            p.kind() == "pair"
                && p.child_by_field_name("key")
                    .is_some_and(|k| match k.kind() {
                        "computed_property_name" => true,
                        "property_identifier" | "string" => {
                            own(text(k, s).trim_matches(['\'', '"']))
                        }
                        _ => false,
                    })
        }),
        _ => false,
    }
}

// Literal reflective writes can only veto slots. Never use their descriptor
// to infer a method. Computed names and exposed prototypes veto the owner.
fn definition<'s>(n: Node<'_>, class: Node<'_>, s: &'s str) -> Option<&'s str> {
    let proto = n.parent()?;
    let args = proto.parent()?;
    let call = args.parent()?;
    if proto.kind() != "member_expression"
        || proto.child_by_field_name("property")? != n
        || text(proto.child_by_field_name("object")?, s) != text(class, s)
        || args.kind() != "arguments"
        || call.kind() != "call_expression"
        || text(call.child_by_field_name("function")?, s) != "Object.defineProperty"
        || has(call, &["optional_chain", "?."])
        || call.parent()?.kind() != "expression_statement"
        || call.parent()?.parent()?.kind() != "program"
    {
        return None;
    }
    let mut a = named(args);
    if a.next()? != proto {
        return None;
    }
    let k = a.next()?;
    let key = text(single(k)?, s);
    if k.kind() != "string" || !own(key) || a.next()?.kind() != "object" || a.next().is_some() {
        return None;
    }
    Some(key)
}

// Object.defineProperty with a literal property on a local class
// cannot replace every method in every module it imports. Restrict this
// refinement to standalone statements and exact comparison reads, leaving
// every other kind of prototype access with the ordinary veto.
pub(in crate::indexer::ts_receiver) fn known_slots(root: Node<'_>, s: &str) -> Option<Vec<String>> {
    if !s.contains(SLOT)
        || root.has_error()
        || root.descendant_count() > 60_000
        || !s.contains("Object.defineProperty")
        || s.contains("getPrototypeOf")
        || s.contains("\\u")
        || s.contains("\\x")
        || s.contains("setPrototypeOf")
        || s.contains("__proto__")
    {
        return None;
    }
    let Export { class, .. } = exported(root, s)?;
    let name = class.child_by_field_name("name")?;
    if class.kind() != "class_declaration" {
        return None;
    }
    let mut slots = HashSet::new();
    for (n, up) in with_parent(root) {
        if identifier(n) {
            let p = up?;
            match text(n, s) {
                "Object"
                    if p.kind() == "member_expression"
                        && text(p, s) == "Object.defineProperty"
                        && p.parent().is_some_and(|call| {
                            call.kind() == "call_expression"
                                && call.child_by_field_name("function") == Some(p)
                        }) => {}
                "Object" | "eval" | "Proxy" | "Reflect" | "Function" => return None,
                _ => (),
            }
        }
        if n.kind() == "with_statement"
            || n.kind() == "subscript_expression"
                && text(n.child_by_field_name("index")?, s).contains("prototype")
        {
            return None;
        }
        if n.kind() != "property_identifier" || text(n, s) != "prototype" {
            continue;
        }
        let proto = up?;
        let usage = proto.parent()?;
        if usage.kind() == "member_expression"
            && usage.child_by_field_name("object") == Some(proto)
            && usage
                .parent()
                .is_some_and(|cmp| cmp.kind() == "binary_expression" && has(cmp, &["===", "!=="]))
        {
            let key = text(usage.child_by_field_name("property")?, s);
            if !own(key) {
                return None;
            }
            slots.insert(key);
        } else {
            slots.insert(definition(n, name, s)?);
        }
        if slots.len() > 64 {
            return None;
        }
    }
    let mut out = slots.into_iter().map(str::to_owned).collect::<Vec<_>>();
    out.sort_unstable();
    Some(out)
}

// Only instance access and its declaration. Never permit the loader
// cache, a computed property, or the cache on an unknown receiver.
fn local_cache(key: Node<'_>) -> bool {
    key.parent().is_some_and(|p| {
        p.kind() == "method_definition" && !has(p, &["static"])
            || p.kind() == "member_expression"
                && p.child_by_field_name("object")
                    .is_some_and(|v| v.kind() == "this")
    })
}
fn ordinary_argument(node: Node<'_>) -> bool {
    node.parent().is_some_and(|args| {
        args.kind() == "arguments"
            && args
                .parent()
                .is_some_and(|call| matches!(call.kind(), "call_expression" | "new_expression"))
    })
}
// A direct constructor argument, optionally selected via a key and
// nullish fallback, can expose the class. Keep only conditional sites.
fn constructor_argument(mut expr: Node<'_>, s: &str) -> bool {
    if let Some(index) = expr.parent().filter(|p| p.kind() == "subscript_expression") {
        if index.child_by_field_name("object") != Some(expr)
            || !index
                .child_by_field_name("index")
                .is_some_and(|k| k.kind() == "identifier" && own(text(k, s)))
        {
            return false;
        }
        expr = index;
    }
    if let Some(parent) = expr
        .parent()
        .filter(|p| p.kind() == "binary_expression" && has(*p, &["??"]))
    {
        expr = parent;
    }
    ordinary_argument(expr)
}

pub(super) fn collect(
    root: Node<'_>,
    path: &str,
    s: &str,
    nodes: &[CodeNode],
    sites: &mut HashMap<String, String>,
) -> Option<Facts> {
    if !path.ends_with(".js") || !s.contains(SLOT) || root.has_error() {
        return None;
    }
    let Export { class, left, value } = exported(root, s)?;
    let name = class.child_by_field_name("name")?;
    let key = text(name, s);
    let body = class.child_by_field_name("body")?;
    let parent = parent_binding(root, class, path, s);
    let unresolved = if parent.is_none() && named(class).any(|n| n.kind() == "class_heritage") {
        Some(terminal_parent(root, class, path, s)?)
    } else {
        None
    };
    let methods = nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Method)
        .map(|n| ((n.start_line, n.start_column), n))
        .collect::<HashMap<_, _>>();
    let mut owner = Owner {
        line: line(class),
        super_only: true,
        super_export: Some(SLOT.into()),
        unresolved,
        ..Owner::default()
    };
    let mut statics = HashSet::new();
    let mut distinct = true;
    let mut seen = HashSet::new();
    for item in named(body) {
        let prop = item.child_by_field_name("name")?;
        if item.kind() != "method_definition"
            || prop.kind() != "property_identifier"
            || has(item, &["decorator"])
        {
            return None;
        }
        let k = text(prop, s);
        if has(item, &["static"]) {
            if !own(k) {
                return None;
            }
            distinct &= statics.insert(k) && !has(item, &["get", "set"]);
            continue;
        }
        if !seen.insert(k) || !own(k) || has(item, &["get", "set"]) {
            owner.methods.remove(k);
            continue;
        }
        if let Some(node) = methods
            .get(&(line(item), item.start_position().column as u32))
            .filter(|n| n.name == k)
        {
            owner.methods.insert(k.to_owned(), node.id.clone());
        }
    }
    let mut calls = Vec::new();
    let mut review_only = false;
    let mut prototype_access = false;
    let tables = literal_tables(root, name, s);
    let mut reads_data = false;
    let mut self_call = false;
    let mut separate = parent.is_none() && unresolved.is_none() && distinct;
    for (n, up) in with_parent(root) {
        match n.kind() {
            "import_statement" | "export_statement" | "decorator" | "with_statement" => {
                return None
            }
            "property_identifier" => match text(n, s) {
                "prototype" => {
                    prototype_access = true;
                    if prototype_check(n, name, s) {
                        review_only = true;
                    } else {
                        let slot = definition(n, name, s)?;
                        seen.insert(slot);
                        owner.methods.remove(slot);
                    }
                }
                "setPrototypeOf" | "getPrototypeOf" | "__proto__" | "__defineGetter__"
                | "__defineSetter__" => return None,
                "cache" if !local_cache(n) => return None,
                "constructor" if up?.kind() != "method_definition" => {
                    let ctor = up?;
                    if ctor.kind() != "member_expression"
                        || ctor.child_by_field_name("object")?.kind() != "this"
                    {
                        return None;
                    }
                    let read = ctor.parent()?;
                    if read.kind() == "member_expression"
                        && text(read.child_by_field_name("property")?, s) == "name"
                    {
                        if read.parent()?.kind() == "template_substitution" {
                            review_only = true;
                        } else if !ordinary_argument(read) {
                            return None;
                        }
                    } else if constructor_argument(ctor, s) {
                        owner.exposed = Some(line(n));
                        review_only = true;
                    } else {
                        return None;
                    }
                }
                _ => (),
            },
            "this" => separate = false,
            "super" if parent.is_some() => {
                if let Some(member) = receiver_method(n) {
                    if enclosing_method(n).and_then(|m| m.parent()) == Some(body)
                        && own(text(member, s))
                    {
                        calls.push(member);
                    }
                }
            }
            _ if identifier(n) => {
                let p = up?;
                let word = text(n, s);
                match word {
                    "module" if p == left && left.child_by_field_name("object") == Some(n) => (),
                    "module" | "exports" if parameter_use(n, s) => {
                        review_only = true;
                    }
                    "require" => {
                        if p.child_by_field_name("function") != Some(n)
                            || has(p, &["?.", "optional_chain"])
                        {
                            return None;
                        }
                        let raw = spec(p, s)?;
                        if raw.contains('\\') {
                            return None;
                        }
                        if let Some((_, alias, module)) = &parent {
                            if path_for(path, raw).as_ref() == Some(module)
                                && base_alias(p, root) != Some(*alias)
                            {
                                return None;
                            }
                        }
                    }
                    "Object"
                        if p.kind() == "member_expression"
                            && matches!(text(p, s), "Object.defineProperty" | "Object.create")
                            && p.parent().is_some_and(|call| {
                                call.kind() == "call_expression"
                                    && call.child_by_field_name("function") == Some(p)
                            }) => {}
                    "Object" if local_object_use(p, s) => {
                        reads_data = true;
                        separate = false;
                    }
                    "module" | "exports" | "eval" | "Object" | "arguments" | "Reflect"
                    | "Proxy" | "Function" => return None,
                    _ if word == key && n != name && n != value => {
                        if parent.is_some() && data_read(n, s, &tables) {
                            separate = false;
                            reads_data = true;
                            continue;
                        }
                        if metadata(n, s) {
                            separate = false;
                            continue;
                        }
                        if p.kind() == "member_expression"
                            && p.child_by_field_name("object") == Some(n)
                            && p.child_by_field_name("property")
                                .is_some_and(|k| statics.contains(text(k, s)))
                            && p.parent().is_some_and(|c| {
                                c.kind() == "call_expression"
                                    && c.child_by_field_name("function") == Some(p)
                            })
                            && n.start_byte() > body.start_byte()
                            && n.end_byte() < body.end_byte()
                        {
                            self_call = true;
                            continue;
                        }
                        if let Some(helper) = passed_to(class, n, s) {
                            if owner.helper.replace(helper).is_some() {
                                return None;
                            }
                            continue;
                        }
                        // A prototype access is checked separately at its property.
                        if p.kind() != "member_expression"
                            || p.child_by_field_name("object") != Some(n)
                            || text(p.child_by_field_name("property")?, s) != "prototype"
                        {
                            return None;
                        }
                    }
                    _ => (),
                }
                if let Some((base, alias, _)) = &parent {
                    if word == text(*base, s) && n != *base && n != *alias {
                        if has(alias.parent()?.parent()?, &["let"]) || !secondary_heritage(n, s) {
                            return None;
                        }
                        review_only = true;
                    }
                }
            }
            _ => (),
        }
    }
    // A newly declared base that only names itself to invoke its own
    // static methods is not a forwarding module. No aliases, escapes,
    // metadata, dynamic receivers or prototype access qualify.
    separate &= !prototype_access
        && !review_only
        && owner.helper.is_none()
        && owner.exposed.is_none()
        && !s.contains("\\u")
        && !s.contains("\\x");
    if self_call && !separate {
        return None;
    }
    owner.constructible = unresolved.is_none()
        && !reads_data
        && owner.helper.is_none()
        && !review_only
        && !prototype_access
        && super::common_new::plain(class, s);
    if review_only && owner.helper.is_none() && owner.exposed.is_none() {
        return None;
    }
    if let Some((base, alias, module)) = parent {
        let link = Site {
            module,
            child: key.into(),
            base: text(base, s).into(),
            import: line(alias.parent()?.parent()?),
            extends: line(base),
            helper: owner.helper.clone(),
            exposed: owner.exposed,
        };
        if !calls.is_empty() {
            let site = serde_json::to_string(&link).ok()?;
            if site.len().saturating_mul(calls.len()) > 1 << 20 {
                return None;
            }
            for member in calls {
                if let Some(pos) = token_position(member, s.as_bytes()) {
                    sites.insert(pos, site.clone());
                }
            }
        }
        // Failed declaration lookups still mask inherited methods.
        let mut shadow = seen
            .into_iter()
            .filter(|k| !owner.methods.contains_key(*k))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        shadow.sort_unstable();
        owner.lineage = Some(Box::new(Parent { link, shadow }));
    }
    let mut facts = Facts::default();
    // An inline class with no base, no static keys and no external
    // assignment is a new identity, never one of its imports.
    if separate
        || class.kind() == "class"
            && owner.helper.is_none()
            && owner.exposed.is_none()
            && !named(class).any(|n| n.kind() == "class_heritage")
            && named(body).all(|n| !has(n, &["static"]))
    {
        owner.isolated = true;
    }
    if !owner.methods.is_empty() || owner.lineage.is_some() {
        facts.owners.insert(key.to_owned(), owner);
    }
    Some(facts)
}
