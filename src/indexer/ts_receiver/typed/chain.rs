//! Bounded fluent calls. Keep caller syntax separate from declaration
//! checks so changing a class invalidates untouched importers as well.
use super::super::{lexical::written_name, this_call, this_property};
use super::{
    has, line, named, receiver_method, text, token_position, Deserialize, HashMap, HashSet, Node,
    Owner, Serialize, TypeRef, Use,
};

#[derive(Default)]
pub(in crate::indexer::ts_receiver) struct Sites {
    pub(in crate::indexer::ts_receiver) direct: HashMap<String, String>,
    pub(in crate::indexer::ts_receiver) chains: HashMap<String, String>,
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Returns {
    pub(super) line: u32,
    pub(super) helper: Option<(String, u32)>,
}

impl Sites {
    pub(super) fn extend(&mut self, mut token: Node<'_>, s: &str, mut usage: Use) -> Option<()> {
        for _ in 0..3 {
            let member = token.parent()?;
            let call = member.parent()?;
            if member.kind() != "member_expression"
                || call.kind() != "call_expression"
                || call.child_by_field_name("arguments")?.kind() != "arguments"
                || call.child_by_field_name("function") != Some(member)
                || call.child_by_field_name("type_arguments").is_some()
            {
                break;
            }
            let next = receiver_method(call)?;
            if next
                .parent()?
                .parent()?
                .child_by_field_name("arguments")?
                .kind()
                != "arguments"
                || text(token, s).len() > 128
                || self.chains.len() >= 2048
            {
                break;
            }
            usage
                .via
                .push((text(token, s).into(), token_position(token, s.as_bytes())?));
            self.chains.insert(
                token_position(next, s.as_bytes())?,
                serde_json::to_string(&usage).ok()?,
            );
            token = next;
        }
        Some(())
    }
    pub(super) fn lexical(&mut self, root: Node<'_>, s: &str, owners: &HashMap<String, Owner>) {
        for stmt in named(root) {
            let class = stmt.child_by_field_name("declaration").unwrap_or(stmt);
            if class.kind() != "class_declaration" {
                continue;
            }
            let (Some(id), Some(body)) = (
                class.child_by_field_name("name"),
                class.child_by_field_name("body"),
            ) else {
                continue;
            };
            let key = text(id, s);
            if owners.get(key).is_none_or(|o| o.fluent.is_empty()) {
                continue;
            }
            let mut todo = vec![body];
            while let Some(n) = todo.pop() {
                todo.extend(named(n));
                if n.kind() != "call_expression" || receiver_method(n).is_none() {
                    continue;
                }
                let Some((b, token)) = this_call(n) else {
                    continue;
                };
                if b != body {
                    continue;
                }
                self.extend(
                    token,
                    s,
                    Use {
                        ty: TypeRef {
                            module: None,
                            name: key.into(),
                            import: None,
                        },
                        parameter: line(class),
                        field: None,
                        assigned: None,
                        injected: None,
                        via: Vec::new(),
                    },
                );
            }
        }
    }
}

// Inspect only the owned class. A write to this.foo in an unrelated
// sibling is not evidence about this class. Do not accept dynamic writes,
// class decoration or a visible escape of this except a direct return.
fn writes<'s>(body: Node<'_>, s: &'s str) -> Option<HashSet<&'s str>> {
    let mut blocked = HashSet::new();
    let mut todo = vec![body];
    while let Some(n) = todo.pop() {
        todo.extend(named(n));
        match n.kind() {
            "decorator" | "class_static_block" | "with_statement" | "class"
            | "class_declaration" => return None,
            "this"
                if !n.parent().is_some_and(|p| {
                    p.kind() == "return_statement"
                        || p.kind() == "member_expression"
                            && p.child_by_field_name("object") == Some(n)
                }) =>
            {
                return None
            }
            "identifier" | "property_identifier" | "string_fragment"
                if matches!(
                    text(n, s),
                    "defineProperty"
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
            "required_parameter" | "optional_parameter"
                if has(
                    n,
                    &["accessibility_modifier", "readonly", "override_modifier"],
                ) =>
            {
                blocked.insert(text(n.child_by_field_name("pattern")?, s));
            }
            // A fresh local binding cannot assign a receiver slot.
            "for_in_statement"
                if has(n, &["const", "let"])
                    && n.child_by_field_name("left").is_some_and(|p| {
                        p.kind() == "array_pattern" && named(p).all(|id| id.kind() == "identifier")
                    }) => {}
            "unary_expression" if !has(n, &["delete"]) => (),
            "assignment_expression"
            | "augmented_assignment_expression"
            | "update_expression"
            | "for_in_statement"
            | "unary_expression" => {
                let lhs = n
                    .child_by_field_name("left")
                    .or_else(|| n.child_by_field_name("argument"))?;
                if lhs.kind() == "identifier" {
                    continue;
                }
                let obj = lhs.child_by_field_name("object")?;
                if obj.kind() == "this" {
                    blocked.insert(written_name(lhs, s)?);
                } else if lhs.kind() == "member_expression" && obj.kind() == "call_expression" {
                    return None;
                }
            }
            _ => (),
        }
    }
    Some(blocked)
}

// Require an explicit local self type and a terminal return or throw.
// A wrapper may forward to one private helper with the same checks.
// No recursion through the graph, no inference from a method name.
fn returns<'s>(item: Node<'_>, key: &str, s: &'s str) -> Option<(u32, Option<&'s str>)> {
    if item.kind() != "method_definition"
        || has(
            item,
            &[
                "async",
                "*",
                "get",
                "set",
                "static",
                "override_modifier",
                "?",
                "decorator",
                "type_parameters",
            ],
        )
    {
        return None;
    }
    let ty = item.child_by_field_name("return_type")?;
    let t = named(ty).next()?;
    if ty.named_child_count() != 1
        || !(t.kind() == "this_type" || t.kind() == "type_identifier" && text(t, s) == key)
    {
        return None;
    }
    let body = item.child_by_field_name("body")?;
    let last = named(body).filter(|n| n.kind() != "comment").last()?;
    if !matches!(last.kind(), "return_statement" | "throw_statement") {
        return None;
    }
    let mut todo = vec![body];
    let mut result = None;
    while let Some(n) = todo.pop() {
        match n.kind() {
            "function_declaration"
            | "function_expression"
            | "arrow_function"
            | "generator_function"
            | "generator_function_declaration"
            | "method_definition" => continue,
            "return_statement" => {
                let val = named(n).next()?;
                if n.named_child_count() != 1 {
                    return None;
                }
                let next = match val.kind() {
                    "this" => None,
                    "call_expression" if val.child_by_field_name("type_arguments").is_none() => {
                        Some(text(this_property(val)?, s))
                    }
                    _ => return None,
                };
                if result.replace(next).is_some_and(|r| r != next) {
                    return None;
                }
            }
            _ => todo.extend(named(n)),
        }
    }
    Some((line(t), result?))
}

pub(super) fn collect(decl: Node<'_>, body: Node<'_>, key: &str, s: &str, owner: &mut Owner) {
    if decl.kind() != "class_declaration"
        || owner.methods.is_empty()
        || body.descendant_count() > 32 * 1024
        || decl.has_error()
        || has(decl, &["type_parameters", "decorator", "class_heritage"])
        || decl.parent().is_some_and(|p| has(p, &["decorator"]))
        || !text(body, s).contains("this")
        || s.contains("prototype")
        || s.contains("__proto__")
        || s.contains("setPrototypeOf")
        || s.contains("\\x")
    {
        return;
    }
    let mut seen = HashSet::new();
    let mut dup = HashSet::new();
    let mut candidates = HashMap::new();
    for item in named(body) {
        let Some(id) = item.child_by_field_name("name") else {
            continue;
        };
        let name = text(id, s);
        if !seen.insert(name) {
            dup.insert(name);
            continue;
        }
        if let Some((at, helper)) = returns(item, key, s) {
            let private = named(item)
                .any(|n| n.kind() == "accessibility_modifier" && text(n, s) == "private");
            candidates.insert(name, (at, helper, private));
        }
    }
    if candidates.is_empty() {
        return;
    }
    let Some(blocked) = writes(body, s) else {
        return;
    };
    let valid = |n: &str| !blocked.contains(n) && !dup.contains(n);
    for name in owner.methods.keys().filter(|n| valid(n)) {
        let trail = candidates
            .get(name.as_str())
            .and_then(|&(line, helper, _)| {
                let helper = if let Some(h) = helper {
                    let &(at, None, true) = candidates.get(h)? else {
                        return None;
                    };
                    if !valid(h) {
                        return None;
                    }
                    Some((h.to_owned(), at))
                } else {
                    None
                };
                Some(Returns { line, helper })
            });
        owner.fluent.insert(name.clone(), trail);
    }
    if owner.fluent.values().all(Option::is_none) {
        owner.fluent.clear()
    }
}
