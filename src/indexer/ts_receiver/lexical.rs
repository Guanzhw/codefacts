//! Same-class this.member() is a useful review location even when writes,
//! decorators, inheritance or other declarations preclude static dispatch.
//! Keep it separate from File::targets, even for a unique spelling.
use super::{has, named, text, this_call, CodeNode, HashMap, HashSet, Node, NodeKind};

// The TypeScript grammar can insert a missing comma for the newline
// between an overload and its generator implementation. Only that shape
// is safe to inspect for review. Return the generator offsets so the
// constructor collector can independently check a clean, aligned parse.
pub(in crate::indexer) fn generator_separators(root: Node<'_>, s: &str) -> Option<Vec<usize>> {
    let mut pending = vec![root];
    let mut gaps = Vec::new();
    while let Some(node) = pending.pop() {
        if node.is_error() {
            return None;
        }
        if !node.is_missing() {
            pending.extend(node.children(&mut node.walk()).filter(|n| n.has_error()));
            continue;
        }
        if node.kind() != "," || node.parent().is_none_or(|p| p.kind() != "class_body") {
            return None;
        }
        let (Some(sig), Some(implementation)) =
            (node.prev_named_sibling(), node.next_named_sibling())
        else {
            return None;
        };
        if sig.kind() != "method_signature"
            || implementation.kind() != "method_definition"
            || !has(implementation, &["*"])
            || sig.end_position().row >= implementation.start_position().row
            || !s[sig.end_byte()..implementation.start_byte()]
                .trim()
                .is_empty()
        {
            return None;
        }
        let (Some(a), Some(b)) = (
            sig.child_by_field_name("name"),
            implementation.child_by_field_name("name"),
        ) else {
            return None;
        };
        if a.kind() != "property_identifier" || b.kind() != a.kind() || text(a, s) != text(b, s) {
            return None;
        }
        gaps.push(implementation.start_byte());
    }
    (!gaps.is_empty()).then_some(gaps)
}

fn member_name<'a>(key: Node<'_>, source: &'a str) -> Option<&'a str> {
    let key = if key.kind() == "computed_property_name" {
        named(key).next()?
    } else {
        key
    };
    match key.kind() {
        "property_identifier" => Some(text(key, source)),
        "string" => {
            let s = text(key, source);
            s.get(1..s.len().checked_sub(1)?)
        }
        _ => None,
    }
}

pub(super) fn written_name<'a>(lhs: Node<'_>, s: &'a str) -> Option<&'a str> {
    match lhs.kind() {
        "member_expression" => member_name(lhs.child_by_field_name("property")?, s),
        "subscript_expression" => member_name(lhs.child_by_field_name("index")?, s),
        _ => None,
    }
}

pub(super) struct Site {
    pub id: String,
    pub doc_line: Option<u32>,
}

// A nearby @param {ClassName} name is a review anchor, never a type
// assertion. Only handle a single, simple parameter of the enclosing
// class's type. Ignore a conflicting tag, binding, write or shadow.
fn documented_calls<'t>(member: Node<'t>, class: &str, s: &str) -> Option<(u32, Vec<Node<'t>>)> {
    if member.kind() != "method_definition" {
        return None;
    }
    let doc = member.prev_named_sibling()?;
    if doc.kind() != "comment"
        || !text(doc, s).starts_with("/**")
        || doc.end_position().row + 2 < member.start_position().row
        || !s[doc.end_byte()..member.start_byte()].trim().is_empty()
    {
        return None;
    }
    let mut types = HashSet::new();
    let mut tag = None;
    for (idx, line) in text(doc, s).lines().enumerate() {
        let mut tokens = line
            .trim_start_matches(['/', '*', ' ', '\t'])
            .split_whitespace();
        if tokens.next() != Some("@param") {
            continue;
        }
        let ty = tokens.next()?.strip_prefix('{')?.strip_suffix('}')?;
        let id = tokens.next()?;
        if !types.insert(id) {
            return None;
        }
        if ty == class {
            if tag.is_some() {
                return None;
            }
            tag = Some((id, (doc.start_position().row + idx + 1) as u32));
        }
    }
    let (name, line) = tag?;
    let args = member.child_by_field_name("parameters")?;
    let mut params = named(args);
    if !params.all(|n| n.kind() == "identifier")
        || named(args).filter(|n| text(*n, s) == name).count() != 1
    {
        return None;
    }
    let body = member.child_by_field_name("body")?;
    if text(body, s).contains("\\u") {
        return None;
    }
    let mut stack = vec![body];
    let mut calls = Vec::new();
    while let Some(n) = stack.pop() {
        if matches!(
            n.kind(),
            "class" | "class_declaration" | "method_definition" | "with_statement"
        ) {
            return None;
        }
        if n.kind() == "identifier" && text(n, s) == "eval" {
            return None;
        }
        if matches!(
            n.kind(),
            "identifier" | "shorthand_property_identifier_pattern"
        ) && text(n, s) == name
        {
            let p = n.parent()?;
            if p.kind() == "arguments" {
                continue;
            }
            if p.kind() != "member_expression" || p.child_by_field_name("object") != Some(n) {
                return None;
            }
            if let Some(key) = super::receiver_method(n) {
                calls.push(key);
            }
        }
        stack.extend(named(n));
    }
    Some((line, calls))
}

// A top-level CommonJS function assignment can share a spelling with
// a method in a different class expression. Exempt only that particular
// assignment from the expression review veto. Keep every ordinary write
// veto and never change the inputs for declaration-based recovery.
fn export_functions(root: Node<'_>, s: &str) -> Option<HashSet<usize>> {
    if !s.contains("exports")
        || s.len() > 256 * 1024
        || root.descendant_count() > 60_000
        || s.contains("\\u")
        || s.contains("\\x")
    {
        return None;
    }
    let mut exports = HashSet::new();
    for (n, up) in super::with_parent(root) {
        if n.kind() == "with_statement" {
            return None;
        }
        if !super::common_class::identifier(n) {
            continue;
        }
        match text(n, s) {
            "module" | "eval" | "Function" => return None,
            "exports" => {}
            _ => continue,
        }
        let left = up?;
        let a = left.parent()?;
        let statement = a.parent()?;
        if left.kind() != "member_expression"
            || left.child_by_field_name("object")? != n
            || !super::common_class::own(text(left.child_by_field_name("property")?, s))
            || a.kind() != "assignment_expression"
            || a.child_by_field_name("left")? != left
            || !matches!(
                a.child_by_field_name("right")?.kind(),
                "function_expression" | "arrow_function"
            )
            || statement.kind() != "expression_statement"
            || statement.parent()? != root
            || !exports.insert(a.id())
        {
            return None;
        }
    }
    Some(exports)
}

pub(super) fn inspect(
    root: Node<'_>,
    s: &str,
    nodes: &[CodeNode],
    js: bool,
    mut expressions: Option<&mut HashMap<String, (String, u32)>>,
) -> HashMap<String, Site> {
    let mut sites = HashMap::new();
    let docs = js && s.contains("@param");
    if !docs && !s.contains("this") {
        return sites;
    }
    let methods: HashMap<_, _> = nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Method)
        .map(|n| ((n.start_line, n.start_column), n))
        .collect();
    if methods.is_empty() {
        return sites;
    }
    let mut blocked = HashSet::new();
    let mut expression_lines = HashMap::new();
    let exports = std::cell::OnceCell::new();
    let mut export_names = HashSet::new();
    let mut decl = HashMap::new();
    let mut calls = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        stack.extend(named(node));
        match node.kind() {
            "class_body" => {
                let Some(class) = node.parent() else { continue };
                let expression = class.kind() == "class";
                match class.kind() {
                    "class_declaration" | "abstract_class_declaration" => (),
                    "class" if expressions.is_some() => {
                        expression_lines.insert(node.id(), class.start_position().row as u32 + 1);
                    }
                    _ => continue,
                }
                let owner = node
                    .parent()
                    .and_then(|p| p.child_by_field_name("name"))
                    .map(|n| text(n, s));
                for member in named(node) {
                    if has(member, &["static"]) || member.kind() == "method_signature" {
                        continue;
                    }
                    let Some(name) = member
                        .child_by_field_name("name")
                        .or_else(|| member.child_by_field_name("property"))
                        .and_then(|n| member_name(n, s))
                    else {
                        continue;
                    };
                    if docs && !expression {
                        if let Some((line, sites)) =
                            owner.and_then(|class| documented_calls(member, class, s))
                        {
                            calls.extend(sites.into_iter().map(|key| (node.id(), key, Some(line))));
                        }
                    }
                    if name == "constructor" {
                        if let Some(args) = member.child_by_field_name("parameters") {
                            for p in named(args).filter(|p| {
                                has(
                                    *p,
                                    &["accessibility_modifier", "readonly", "override_modifier"],
                                )
                            }) {
                                if let Some(id) = p.child_by_field_name("pattern") {
                                    if expression {
                                        decl.insert((node.id(), text(id, s)), None);
                                    } else {
                                        blocked.insert(text(id, s));
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    let at = member.start_position();
                    let method = methods
                        .get(&(at.row as u32 + 1, at.column as u32))
                        .filter(|n| {
                            n.name == name
                                && member.kind() == "method_definition"
                                && !has(member, &["get", "set", "override_modifier"])
                        });
                    decl.entry((node.id(), name))
                        .and_modify(|v| *v = None)
                        .or_insert(method);
                }
            }
            "assignment_expression"
            | "augmented_assignment_expression"
            | "for_in_statement"
            | "update_expression"
            | "unary_expression" => {
                if node.kind() == "unary_expression" && !has(node, &["delete"]) {
                    continue;
                }
                if let Some(key) = node
                    .child_by_field_name("left")
                    .or_else(|| node.child_by_field_name("argument"))
                    .and_then(|lhs| written_name(lhs, s))
                {
                    if js
                        && expressions.is_some()
                        && node.kind() == "assignment_expression"
                        && node
                            .child_by_field_name("left")
                            .and_then(|m| m.child_by_field_name("object"))
                            .is_some_and(|v| text(v, s) == "exports")
                        && exports
                            .get_or_init(|| export_functions(root, s))
                            .as_ref()
                            .is_some_and(|a| a.contains(&node.id()))
                        && export_names.insert(key)
                    {
                        continue;
                    }
                    blocked.insert(key);
                }
            }
            "call_expression" => {
                if let Some((class, key)) = this_call(node) {
                    calls.push((class.id(), key, None));
                }
                // Exclude direct replacement using a known key. Other
                // computed writes are the reason these remain conditional.
                let Some(f) = node.child_by_field_name("function") else {
                    continue;
                };
                let Some(args) = node.child_by_field_name("arguments") else {
                    continue;
                };
                match text(f, s) {
                    "Object.defineProperty"
                    | "Reflect.defineProperty"
                    | "Reflect.set"
                    | "Reflect.deleteProperty" => {
                        if let Some(k) = named(args).nth(1).and_then(|v| member_name(v, s)) {
                            blocked.insert(k);
                        }
                    }
                    "Object.assign" | "Object.defineProperties" => {
                        for obj in named(args).skip(1).filter(|v| v.kind() == "object") {
                            for k in named(obj).filter_map(|p| {
                                p.child_by_field_name("key")
                                    .or_else(|| p.child_by_field_name("name"))
                            }) {
                                if let Some(name) = member_name(k, s) {
                                    blocked.insert(name);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    for (body, key, doc_line) in calls {
        let name = text(key, s);
        if blocked.contains(name) {
            continue;
        }
        let Some(Some(method)) = decl.get(&(body, name)) else {
            continue;
        };
        if let Some(token) = crate::indexer::extractor::token_position(key, s.as_bytes()) {
            if let Some(line) = expression_lines.get(&body) {
                if let Some(out) = expressions.as_deref_mut() {
                    out.insert(token, (method.id.clone(), *line));
                }
                continue;
            }
            if export_names.contains(name) {
                continue;
            }
            sites.insert(
                token,
                Site {
                    id: method.id.clone(),
                    doc_line,
                },
            );
        }
    }
    sites
}
