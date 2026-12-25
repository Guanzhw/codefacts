//! An ES prototype assignment can explain a dynamic receiver without
//! proving dispatch. These facts never enter call resolution or traversal.
use super::{
    has, javascript, lexical, named, relative_module, text, this_property, CodeNode, HashMap,
    HashSet, Node, NodeKind,
};
use crate::indexer::extractor::token_position;
use serde::{Deserialize, Serialize};

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::indexer) struct Facts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    class: Option<Export>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    install: Option<Install>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Export {
    class: String,
    // Require the exact node, not a different overload or a static namesake.
    methods: HashMap<String, String>,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Install {
    module: String,
    class: String,
    prefix: String,
    assigned: Vec<String>,
    sites: HashMap<String, (String, String, u32)>,
}

fn line(n: Node<'_>) -> u32 {
    n.start_position().row as u32 + 1
}
fn name<'s>(n: Node<'_>, s: &'s str) -> Option<&'s str> {
    let id = text(n, s);
    (id.len() <= 128 && !id.contains('\\')).then_some(id)
}

// Track literal writes to any receiver conservatively. A computed slot
// cannot establish or disprove a runtime binding.
fn writes<'s>(
    root: Node<'_>,
    s: &'s str,
    mut allowed: impl FnMut(Node<'_>) -> bool,
) -> Option<HashSet<&'s str>> {
    let mut pending = vec![root];
    let mut keys = HashSet::new();
    let mut prototype_seen = false;
    while let Some(n) = pending.pop() {
        pending.extend(named(n));
        match n.kind() {
            "identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern"
                if matches!(text(n, s), "eval" | "Object" | "Reflect") || !allowed(n) =>
            {
                return None
            }
            "with_statement" | "class_static_block" | "decorator" => return None,
            // For an installation we can account for just the one
            // prototype read through its unshadowed alias.
            "property_identifier" if text(n, s) == "prototype" => {
                if prototype_seen {
                    return None;
                }
                prototype_seen = true;
            }
            "string" | "template_string"
                if matches!(
                    text(n, s).trim_matches(['\'', '"', '`']),
                    "prototype" | "__proto__"
                ) =>
            {
                return None
            }
            "property_identifier"
                if matches!(
                    text(n, s),
                    "defineProperty"
                        | "defineProperties"
                        | "setPrototypeOf"
                        | "__proto__"
                        | "assign"
                        | "deleteProperty"
                        | "__defineGetter__"
                        | "__defineSetter__"
                ) =>
            {
                return None
            }
            "unary_expression" if !has(n, &["delete"]) => continue,
            "assignment_expression"
            | "augmented_assignment_expression"
            | "for_in_statement"
            | "update_expression"
            | "unary_expression" => {
                let lhs = n
                    .child_by_field_name("left")
                    .or_else(|| n.child_by_field_name("argument"))?;
                if matches!(
                    lhs.kind(),
                    "array_pattern" | "object_pattern" | "parenthesized_expression"
                ) {
                    return None;
                }
                if let Some(key) = lexical::written_name(lhs, s) {
                    keys.insert(key);
                }
            }
            _ => (),
        }
    }
    Some(keys)
}

fn export(root: Node<'_>, s: &str, nodes: &[CodeNode]) -> Option<Export> {
    let mut classes = named(root)
        .filter(|v| v.kind() == "export_statement" && !has(*v, &["default"]))
        .filter_map(|v| v.child_by_field_name("declaration"))
        .filter(|v| v.kind() == "class_declaration");
    let class = classes.next()?;
    if classes.next().is_some() || named(class).any(|n| n.kind() == "class_heritage") {
        return None;
    }
    let id = class.child_by_field_name("name")?;
    let owner = name(id, s)?;
    let blocked = writes(root, s, |n| {
        n == id
            || text(n, s) != owner
            || n.parent().is_some_and(|p| {
                p.kind() == "new_expression"
                    || (p.kind() == "member_expression"
                        && p.child_by_field_name("object") == Some(n)
                        && p.child_by_field_name("property")
                            .is_some_and(|v| text(v, s) != "prototype"))
            })
    })?;
    let methods: HashMap<_, _> = nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Method)
        .map(|n| ((n.start_line, n.start_column), n))
        .collect();
    let mut seen = HashSet::new();
    let mut out = HashMap::new();
    for item in named(class.child_by_field_name("body")?) {
        if has(item, &["static"]) {
            continue;
        }
        let key = item
            .child_by_field_name("name")
            .or_else(|| item.child_by_field_name("property"))?;
        let k = name(key, s)?;
        if key.kind() != "property_identifier" || !seen.insert(k) {
            return None;
        }
        if item.kind() != "method_definition"
            || k == "constructor"
            || blocked.contains(k)
            || has(item, &["get", "set"])
        {
            continue;
        }
        let Some(target) = methods.get(&(line(item), item.start_position().column as u32)) else {
            continue;
        };
        if target.name == k
            && target
                .qualified_name
                .as_deref()
                .and_then(|v| v.split_once('.'))
                == Some((owner, k))
        {
            out.insert(k.to_owned(), target.id.clone());
        }
    }
    (!out.is_empty()).then(|| Export {
        class: owner.to_owned(),
        methods: out,
    })
}

// One local alias to an explicitly imported named class, e.g.
// import {Store as Local} from './store.js'; const p = Local.prototype
fn install(path: &str, root: Node<'_>, s: &str) -> Option<Install> {
    let mut alias = None;
    for decl in named(root)
        .filter(|n| n.kind() == "lexical_declaration" && has(*n, &["const"]))
        .flat_map(named)
    {
        let Some(expr) = decl
            .child_by_field_name("value")
            .filter(|n| n.kind() == "member_expression" && !has(*n, &["optional_chain"]))
        else {
            continue;
        };
        let obj = expr.child_by_field_name("object")?;
        if obj.kind() == "identifier"
            && text(expr.child_by_field_name("property")?, s) == "prototype"
        {
            let id = decl.child_by_field_name("name")?;
            if id.kind() != "identifier" || alias.replace((id, obj)).is_some() {
                return None;
            }
        }
    }
    let (id, obj) = alias?;
    let var = name(id, s)?;
    let local = name(obj, s)?;
    if var == local {
        return None;
    }
    let mut import = None;
    for stmt in named(root).filter(|n| n.kind() == "import_statement") {
        for spec in named(stmt)
            .filter(|n| n.kind() == "import_clause")
            .flat_map(named)
            .filter(|n| n.kind() == "named_imports")
            .flat_map(named)
        {
            let owner = spec.child_by_field_name("name")?;
            let imported = spec.child_by_field_name("alias").unwrap_or(owner);
            if text(imported, s) != local {
                continue;
            }
            let lit = stmt.child_by_field_name("source")?;
            let src = named(lit).next()?;
            if owner.kind() != "identifier"
                || imported.kind() != "identifier"
                || lit.named_child_count() != 1
                || src.kind() != "string_fragment"
                || import.is_some()
            {
                return None;
            }
            import = Some((
                imported,
                name(owner, s)?,
                relative_module(path, text(src, s))?,
            ));
        }
    }
    let (imported, owner, module) = import?;
    if module == path {
        return None;
    }
    let mut uses = HashSet::from([id.id(), obj.id(), imported.id()]);
    let mut assigned = HashSet::new();
    let mut sites = HashMap::new();
    for statement in
        named(root).filter(|n| n.kind() == "expression_statement" && n.start_byte() > id.end_byte())
    {
        let Some(expr) = named(statement)
            .next()
            .filter(|n| n.kind() == "assignment_expression")
        else {
            continue;
        };
        let lhs = expr.child_by_field_name("left")?;
        if lhs.kind() != "member_expression" {
            continue;
        }
        let receiver = lhs.child_by_field_name("object")?;
        if receiver.kind() != "identifier" || text(receiver, s) != var {
            continue;
        }
        let key = lhs.child_by_field_name("property")?;
        let method = name(key, s)?;
        let rhs = expr.child_by_field_name("right")?;
        if key.kind() != "property_identifier"
            || rhs.kind() != "function_expression"
            || !assigned.insert(method)
        {
            return None;
        }
        if assigned.len() > 512 {
            return None;
        }
        uses.insert(receiver.id());
        let mut pending = vec![rhs.child_by_field_name("body")?];
        while let Some(node) = pending.pop() {
            match node.kind() {
                "function_expression"
                | "function_declaration"
                | "generator_function"
                | "generator_function_declaration"
                | "method_definition"
                | "class"
                | "class_declaration" => continue,
                "call_expression" => {
                    if let Some(p) = this_property(node) {
                        if sites.len() >= 2048 {
                            return None;
                        }
                        sites.insert(
                            token_position(p, s.as_bytes())?,
                            (name(p, s)?.to_owned(), method.to_owned(), line(expr)),
                        );
                    }
                }
                _ => (),
            }
            pending.extend(named(node));
        }
    }
    if assigned.is_empty() {
        return None;
    }
    let blocked = writes(root, s, |n| {
        let v = text(n, s);
        (v != var && v != local) || uses.contains(&n.id())
    })?;
    sites.retain(|_, (slot, _, _)| !blocked.contains(slot.as_str()));
    let mut assigned: Vec<_> = assigned.into_iter().map(str::to_owned).collect();
    assigned.sort_unstable();
    Some(Install {
        assigned,
        module,
        class: owner.to_owned(),
        prefix: format!(
            "{owner} imported as {local} L{}, {var} = {local}.prototype L{}, {var}",
            line(imported),
            line(id)
        ),
        sites,
    })
}

impl Facts {
    pub(super) fn empty(&self) -> bool {
        self.class.is_none() && self.install.is_none()
    }
    pub(super) fn inspect(path: &str, root: Node<'_>, s: &str, nodes: &[CodeNode]) -> Self {
        if !javascript(path) || s.len() > 256 * 1024 || s.contains("\\u") || s.contains("\\x") {
            return Self::default();
        }
        Self {
            class: if s.contains("export") && s.contains("class") {
                export(root, s, nodes)
            } else {
                None
            },
            install: if s.contains("prototype") && s.contains("import") {
                install(path, root, s)
            } else {
                None
            },
        }
    }
}

// Record already matched usage tokens only. Resolving an import is
// insufficient for static dispatch. Mutations can only veto a trail.
#[derive(Default)]
pub(super) struct Modules(HashMap<String, HashMap<String, Trail>>);
struct Trail {
    id: String,
    hint: super::typed::Hint,
}

impl super::Targets {
    pub(super) fn prepare_prototypes(&mut self) {
        use super::mutations::stem;
        if !self
            .declarations
            .values()
            .any(|d| d.prototype.install.is_some())
        {
            return;
        }
        // An alias by itself normally vetoes every slot. For a verified
        // local installer each use is accounted for, so record the slots
        // instead. Two installers writing the same slot conflict.
        let mut writes = HashMap::<&str, HashMap<&str, &str>>::new();
        for (file, d) in &self.declarations {
            let local = d.prototype.install.as_ref();
            for row in &d.overrides.incoming {
                if row.prototype.is_empty() {
                    continue;
                }
                if row.module.is_empty() {
                    return;
                }
                if local.is_some_and(|s| stem(&s.module) == row.module) {
                    continue;
                }
                let slots = writes.entry(&row.module).or_default();
                for name in &row.prototype {
                    slots.insert(name, "");
                }
            }
            if let Some(s) = local {
                let slots = writes.entry(stem(&s.module)).or_default();
                for name in &s.assigned {
                    slots.entry(name).and_modify(|x| *x = "").or_insert(file);
                }
            }
        }
        for (file, d) in &self.declarations {
            let Some(s) = &d.prototype.install else {
                continue;
            };
            let Some(c) = self
                .declarations
                .get(&s.module)
                .and_then(|m| m.prototype.class.as_ref())
            else {
                continue;
            };
            let Some(slots) = writes.get(stem(&s.module)) else {
                continue;
            };
            if slots.contains_key("") || c.class != s.class {
                continue;
            }
            let mut valid = HashMap::new();
            for (pos, (slot, method, at)) in &s.sites {
                if slots.contains_key(slot.as_str())
                    || slots.get(method.as_str()).copied() != Some(file.as_str())
                {
                    continue;
                }
                let Some(id) = c.methods.get(slot) else {
                    continue;
                };
                valid.insert(
                    pos.clone(),
                    Trail {
                        id: id.clone(),
                        hint: super::typed::Hint {
                            origin: super::typed::Origin::Prototype,
                            assigned: None,
                            line: *at,
                            binding: format!("{}.{method}", s.prefix),
                            field: None,
                        },
                    },
                );
            }
            if !valid.is_empty() {
                self.prototypes.0.insert(file.clone(), valid);
            }
        }
    }

    pub(in crate::indexer) fn prototype_hint(
        &self,
        file: &str,
        pos: &str,
        target: &CodeNode,
    ) -> Option<String> {
        let trail = self.prototypes.0.get(file)?.get(pos)?;
        if trail.id != target.id {
            return None;
        }
        serde_json::to_string(&trail.hint).ok()
    }
}
