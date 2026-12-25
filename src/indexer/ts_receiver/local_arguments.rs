//! Follow one fresh, module-local instance through private free functions.
//! All value uses of the constructor, the helpers and the instance must
//! be accounted for. An annotation only identifies a slot to check. Each
//! argument must be passed directly from the original const or a checked
//! slot, including at callers that occur later in the file.
use super::{
    has, named, receiver_method, returns_value, text, CodeNode, HashMap, HashSet, Node, NodeKind,
};
use crate::indexer::extractor::token_position;

pub(super) struct Site {
    pub(super) target: String,
    pub(super) binding: String,
}

fn value(n: Node<'_>) -> bool {
    matches!(
        n.kind(),
        "identifier" | "shorthand_property_identifier" | "shorthand_property_identifier_pattern"
    )
}

// A callback invoked as ctx.cb() would receive the instance as its
// implicit this argument. Allow ordinary reads, not calls through a
// property, casts, optional calls, or destructuring/assignment targets.
fn field_read(member: Node<'_>) -> bool {
    member.parent().is_some_and(|p| match p.kind() {
        "arguments" | "return_statement" | "member_expression" | "array" | "pair" => true,
        "variable_declarator" => p.child_by_field_name("value") == Some(member),
        "assignment_expression" | "for_in_statement" => {
            p.child_by_field_name("right") == Some(member)
        }
        _ => false,
    })
}

struct Instance<'s> {
    methods: HashMap<&'s str, &'s str>,
    fields: HashSet<&'s str>,
}

// No inheritance, constructor substitutes or receivers that escape their
// method. The only available slots are plain declared fields and methods.
fn instance<'s>(
    class: Node<'_>,
    s: &'s str,
    index: &HashMap<(u32, u32), &'s CodeNode>,
) -> Option<Instance<'s>> {
    if has(class, &["class_heritage", "decorator"]) {
        return None;
    }
    let body = class.child_by_field_name("body")?;
    let mut methods = HashMap::new();
    let mut fields = HashSet::new();
    let mut seen = HashSet::new();
    for item in named(body) {
        let key = item.child_by_field_name("name")?;
        let name = text(key, s);
        if key.kind() != "property_identifier"
            || !seen.insert(name)
            || matches!(name, "prototype" | "__proto__")
            || has(
                item,
                &[
                    "static",
                    "get",
                    "set",
                    "accessor",
                    "decorator",
                    "declare",
                    "abstract",
                    "override_modifier",
                    "?",
                ],
            )
        {
            return None;
        }
        match item.kind() {
            "public_field_definition"
                if item.child_by_field_name("value").is_none_or(|v| {
                    matches!(v.kind(), "number" | "null" | "true" | "false" | "string")
                        || matches!(v.kind(), "object" | "array") && named(v).next().is_none()
                }) =>
            {
                fields.insert(name);
            }
            "method_definition" => {
                if named(item.child_by_field_name("parameters")?).any(|p| {
                    has(
                        p,
                        &[
                            "decorator",
                            "accessibility_modifier",
                            "readonly",
                            "override_modifier",
                            "this",
                        ],
                    )
                }) {
                    return None;
                }
                if name == "constructor" {
                    if returns_value(item) {
                        return None;
                    }
                } else {
                    let at = item.start_position();
                    let method = index
                        .get(&(at.row as u32 + 1, at.column as u32))
                        .filter(|m| m.name == name)?;
                    methods.insert(name, method.id.as_str());
                }
            }
            _ => return None,
        }
    }
    let mut stack = vec![body];
    while let Some(n) = stack.pop() {
        // A super call has the same implicit receiver as this.
        if n.kind() == "super" {
            return None;
        }
        if n.kind() == "this" {
            let member = n.parent()?;
            let prop = member.child_by_field_name("property")?;
            if member.kind() != "member_expression"
                || member.child_by_field_name("object") != Some(n)
            {
                return None;
            }
            if fields.contains(text(prop, s)) {
                let assignment = member.parent().is_some_and(|a| {
                    matches!(
                        a.kind(),
                        "assignment_expression" | "augmented_assignment_expression"
                    ) && a.child_by_field_name("left") == Some(member)
                });
                if !assignment && !field_read(member) {
                    return None;
                }
            } else if !methods.contains_key(text(receiver_method(n)?, s)) {
                return None;
            }
        }
        stack.extend(named(n));
    }
    Some(Instance { methods, fields })
}

#[derive(Clone, Copy)]
struct Scope<'a> {
    region: Node<'a>,
    binding: Node<'a>,
    // The seed is a const. Every other scope has one checked parameter.
    parameter: Option<usize>,
}
fn scope<'a>(f: Node<'a>, s: &str, class: &str) -> Option<Scope<'a>> {
    let mut param = None;
    for (i, p) in named(f.child_by_field_name("parameters")?).enumerate() {
        let id = p.child_by_field_name("pattern")?;
        if id.kind() != "identifier" || has(p, &["decorator", "this"]) {
            return None;
        }
        if p.child_by_field_name("type")
            .and_then(|ty| named(ty).next())
            .is_some_and(|t| t.kind() == "type_identifier" && text(t, s) == class)
        {
            if param.is_some()
                || p.kind() != "required_parameter"
                || p.child_by_field_name("value").is_some()
            {
                return None;
            }
            param = Some(Scope {
                region: f,
                binding: id,
                parameter: Some(i),
            });
        }
    }
    param
}

fn seed<'a>(ctor: Node<'a>, root: Node<'a>) -> Option<Scope<'a>> {
    let new = ctor.parent()?;
    let decl = new.parent()?;
    let stmt = decl.parent()?;
    let body = stmt.parent()?;
    // Only a block-local const. Walk out to a top-level function or
    // method without crossing a deferred callback or a sibling helper.
    let mut block = body;
    loop {
        let p = block.parent()?;
        match p.kind() {
            "if_statement" | "else_clause" | "statement_block" => block = p,
            "method_definition"
                if p.child_by_field_name("body") == Some(block)
                    && p.parent()?.kind() == "class_body" =>
            {
                break
            }
            "function_declaration"
                if p.child_by_field_name("body") == Some(block)
                    && (p.parent() == Some(root)
                        || p.parent()?.kind() == "export_statement"
                            && p.parent()?.parent() == Some(root)) =>
            {
                break
            }
            _ => return None,
        }
    }
    let id = decl.child_by_field_name("name")?;
    if new.kind() != "new_expression"
        || new.child_by_field_name("constructor") != Some(ctor)
        || decl.kind() != "variable_declarator"
        || decl.child_by_field_name("value") != Some(new)
        || id.kind() != "identifier"
        || stmt.kind() != "lexical_declaration"
        || !has(stmt, &["const"])
        || named(stmt).count() != 1
        || body.kind() != "statement_block"
    {
        return None;
    }
    Some(Scope {
        region: body,
        binding: id,
        parameter: None,
    })
}

fn direct_arg<'a>(id: Node<'a>, position: usize) -> Option<Node<'a>> {
    let call = id.parent()?;
    if call.kind() != "call_expression"
        || call.child_by_field_name("function") != Some(id)
        || has(call, &["?.", "optional_chain"])
    {
        return None;
    }
    let args = call.child_by_field_name("arguments")?;
    if args.kind() != "arguments" || named(args).any(|v| v.kind() == "spread_element") {
        return None;
    }
    named(args)
        .nth(position)
        .filter(|n| n.kind() == "identifier")
}

// Build an acyclic proof from actual arguments. A cycle with no external
// inputs cannot establish a receiver. All other incomplete graphs fail too.
fn trace<'s>(
    class: Node<'_>,
    root: Node<'_>,
    s: &'s str,
    uses: &HashMap<&str, Vec<Node<'_>>>,
    functions: &[Node<'_>],
    index: &HashMap<(u32, u32), &'s CodeNode>,
) -> Option<Vec<(String, Site)>> {
    let name = text(class.child_by_field_name("name")?, s);
    let [ctor] = uses.get(name)?.as_slice() else {
        return None;
    };
    let first = seed(*ctor, root)?;
    let at = ctor.start_position().row + 1;
    let mut scopes = vec![first];
    scopes.extend(functions.iter().filter_map(|f| scope(*f, s, name)));
    if scopes.len() > 128
        || scopes[1..]
            .iter()
            .any(|p| p.region.byte_range().contains(&ctor.start_byte()))
    {
        return None;
    }
    let instance = instance(class, s, index)?;
    let mut sources = HashMap::new();
    let mut passed = HashSet::new();
    let mut sites = vec![];
    for (i, scope) in scopes.iter().enumerate() {
        let id = scope.binding;
        let key = text(id, s);
        let param = id.start_position().row + 1;
        let start = scope.region.start_byte();
        let end = scope.region.end_byte();
        // Parameter names are often reused in every helper. Scan just this
        // scope's interval, even when hundreds of them have the same spelling.
        let refs = uses.get(key)?;
        let from = refs.partition_point(|n| n.start_byte() < start);
        for &n in refs[from..].iter().take_while(|n| n.start_byte() < end) {
            if n == id {
                continue;
            }
            if n.kind() != "identifier" || n.start_byte() < id.end_byte() {
                return None;
            }
            let parent = n.parent()?;
            if parent.kind() == "arguments" {
                sources.insert(n.id(), i);
                continue;
            }
            if parent.kind() != "member_expression"
                || parent.child_by_field_name("object") != Some(n)
            {
                return None;
            }
            let prop = parent.child_by_field_name("property")?;
            if instance.fields.contains(text(prop, s)) {
                if !field_read(parent) {
                    return None;
                }
                continue;
            }
            let method = receiver_method(n)?;
            let target = instance.methods.get(text(method, s))?;
            sites.push((
                token_position(method, s.as_bytes())?,
                Site {
                    target: (*target).to_owned(),
                    binding: if scope.parameter.is_some() {
                        format!("typescript_local_argument [new@{at}, parameter@{param}]")
                    } else {
                        format!("typescript_local_constructor [new@{at}]")
                    },
                },
            ));
        }
    }
    // Every reference to a helper must be a plain invocation at the
    // correct argument index. In particular it cannot also be exported.
    let mut incoming = vec![0usize; scopes.len()];
    let mut edges = vec![Vec::new(); scopes.len()];
    for (i, scope) in scopes.iter().enumerate().skip(1) {
        let id = scope.region.child_by_field_name("name")?;
        for &n in uses.get(text(id, s))? {
            if n == id {
                continue;
            }
            let arg = direct_arg(n, scope.parameter?)?;
            let source = *sources.get(&arg.id())?;
            if !passed.insert(arg.id()) {
                return None;
            }
            incoming[i] += 1;
            edges[source].push(i);
        }
        if incoming[i] == 0 {
            return None;
        }
    }
    if passed.len() != sources.len() {
        return None;
    }
    let mut todo = vec![0];
    let mut visited = 0;
    while let Some(i) = todo.pop() {
        visited += 1;
        for &other in &edges[i] {
            incoming[other] -= 1;
            if incoming[other] == 0 {
                todo.push(other)
            }
        }
    }
    (visited == scopes.len()).then_some(sites)
}

pub(super) fn collect(root: Node<'_>, s: &str, nodes: &[CodeNode]) -> HashMap<String, Site> {
    let mut out = HashMap::new();
    if !s.contains("new ")
        || !s.contains("class ")
        || s.len() > 256 * 1024
        || root.descendant_count() > 60_000
        || s.contains("\\u")
        || !named(root).any(|n| matches!(n.kind(), "export_statement" | "import_statement"))
    {
        return out;
    }
    let classes: Vec<_> = named(root)
        .filter(|n| n.kind() == "class_declaration")
        .collect();
    if classes.is_empty() || classes.len() > 8 {
        return out;
    }
    let functions: Vec<_> = named(root)
        .filter(|n| n.kind() == "function_declaration")
        .collect();
    if functions.len() > 128 {
        return out;
    }
    let mut uses = HashMap::<_, Vec<_>>::new();
    let mut stack = vec![root];
    let mut names = HashSet::new();
    let mut positions = HashSet::new();
    while let Some(n) = stack.pop() {
        stack.extend(named(n));
        if matches!(
            n.kind(),
            "with_statement"
                | "ambient_declaration"
                | "internal_module"
                | "decorator"
                | "class_static_block"
                | "export_assignment"
                | "meta_property"
                | "enum_declaration"
        ) {
            return out;
        }
        if matches!(
            n.kind(),
            "class_declaration"
                | "abstract_class_declaration"
                | "class"
                | "interface_declaration"
                | "type_alias_declaration"
        ) {
            if let Some(id) = n.child_by_field_name("name") {
                // TS class names are type_identifiers that can shadow a value.
                if matches!(
                    n.kind(),
                    "class_declaration" | "class" | "abstract_class_declaration"
                ) && n.parent() != Some(root)
                    && !n
                        .parent()
                        .is_some_and(|p| p.kind() == "export_statement" && p.parent() == Some(root))
                {
                    return out;
                }
                if !names.insert(text(id, s)) {
                    return out;
                }
            }
        }
        if n.kind() == "method_definition" {
            if let Some(key) = n.child_by_field_name("name") {
                if !positions.insert((n.start_position().row, text(key, s))) {
                    return out;
                }
            }
        }
        if value(n) {
            let k = text(n, s);
            if matches!(k, "arguments" | "eval" | "Proxy" | "Reflect") {
                return out;
            }
            uses.entry(k).or_default().push(n);
        }
        if n.kind() == "property_identifier"
            && (matches!(
                text(n, s),
                "prototype" | "__proto__" | "caller" | "callee" | "arguments" | "setPrototypeOf"
            ) || text(n, s) == "constructor"
                && n.parent().is_none_or(|p| p.kind() != "method_definition"))
        {
            return out;
        }
    }
    // trace checks the single use of the candidate constructor itself.
    // An unrelated local class may escape without changing this binding.
    for refs in uses.values_mut() {
        refs.sort_unstable_by_key(Node::start_byte);
    }
    let index = nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Method)
        .map(|n| ((n.start_line, n.start_column), n))
        .collect();
    for class in classes {
        if let Some(sites) = trace(class, root, s, &uses, &functions, &index) {
            out.extend(sites)
        }
    }
    out
}
