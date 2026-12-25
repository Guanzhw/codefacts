//! Conditional CommonJS instances. A synchronous factory returning a new
//! instance of the export and a local subclass with an implicit constructor
//! share the same target and mutation checks. A loader can replace either.
use super::super::extractor::token_position;
use super::{
    common_class::{declaration, identifier, own, single},
    common_keys, has, named, receiver_method, returns_value, text,
    typed::Hint,
    CodeNode, HashMap, HashSet, Node, NodeKind, Targets,
};
use serde::{Deserialize, Serialize};

#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Facts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    export: Option<Export>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    writes: Vec<String>,
    // A closed subclass is acceptable for this specific receiver trail only.
    // Keep the existing, stricter ban on extensions for static factory calls.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    derived: Vec<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Export {
    class: String,
    methods: HashMap<String, String>,
    returns: HashMap<String, u32>,
}

#[derive(Serialize, Deserialize)]
struct Use<'s> {
    module: &'s str,
    local: &'s str,
    import: u32,
    #[serde(borrow)]
    source: Source<'s>,
    binding: &'s str,
    line: u32,
}

#[derive(Serialize, Deserialize)]
enum Source<'s> {
    Factory(&'s str),
    Inherited(&'s str, u32, u32),
}

fn line(n: Node<'_>) -> u32 {
    n.start_position().row as u32 + 1
}
fn factory<'a>(item: Node<'a>, class: &str, s: &str) -> Option<Node<'a>> {
    if has(item, &["async", "*"]) {
        return None;
    }
    let ret = single(item.child_by_field_name("body")?)?;
    if ret.kind() != "return_statement" {
        return None;
    }
    let value = single(ret)?;
    let name = value.child_by_field_name("constructor")?;
    (value.kind() == "new_expression" && name.kind() == "identifier" && text(name, s) == class)
        .then_some(name)
}

fn exported(root: Node<'_>, s: &str, nodes: &[CodeNode]) -> Option<Export> {
    let assign = single(named(root).last()?)?;
    if assign.kind() != "assignment_expression"
        || text(assign.child_by_field_name("left")?, s) != "module.exports"
    {
        return None;
    }
    let export = assign.child_by_field_name("right")?;
    if export.kind() != "identifier" {
        return None;
    }
    let name = text(export, s);
    if name == "require" {
        return None;
    }
    let mut declarations = named(root).filter(|n| n.kind() == "class_declaration");
    let class = declarations.next()?;
    let id = class.child_by_field_name("name")?;
    if declarations.next().is_some()
        || text(id, s) != name
        || has(class, &["decorator", "class_heritage"])
        || !own(name)
    {
        return None;
    }
    let mut out = Export {
        class: name.to_string(),
        methods: HashMap::new(),
        returns: HashMap::new(),
    };
    let mut seen = HashSet::new();
    let mut known = HashSet::from([export.id(), id.id()]);
    let methods: HashMap<_, _> = nodes
        .iter()
        .filter(|m| m.kind == NodeKind::Method)
        .map(|m| ((m.start_line, m.start_column), m))
        .collect();
    let body = class.child_by_field_name("body")?;
    for item in named(body) {
        let key = item.child_by_field_name("name")?;
        let k = text(key, s);
        if key.kind() != "property_identifier"
            || !seen.insert(k)
            || item.kind() != "method_definition"
            || has(item, &["decorator", "get", "set"])
        {
            return None;
        }
        if k == "constructor" {
            if returns_value(item) {
                return None;
            }
        } else if !own(k) {
            return None;
        } else if has(item, &["static"]) {
            let ctor = factory(item, name, s)?;
            known.insert(ctor.id());
            out.returns.insert(k.into(), line(ctor));
        } else {
            let method = methods.get(&(line(item), item.start_position().column as u32))?;
            if method.name != k {
                return None;
            }
            out.methods.insert(k.into(), method.id.clone());
        }
    }
    if out.methods.is_empty() {
        return None;
    }
    let mut pending = vec![root];
    while let Some(n) = pending.pop() {
        pending.extend(named(n));
        if identifier(n) {
            match text(n, s) {
                "module" if n.parent() != assign.child_by_field_name("left") => return None,
                "exports" | "eval" | "Reflect" | "Proxy" => return None,
                x if x == name && !known.contains(&n.id()) => return None,
                _ => (),
            }
        }
        if n.kind() == "this"
            && n.start_byte() >= body.start_byte()
            && n.end_byte() <= body.end_byte()
        {
            let member = n.parent()?;
            if member.kind() != "member_expression" || member.child_by_field_name("object")? != n {
                return None;
            }
            let slot = text(member.child_by_field_name("property")?, s);
            if !own(slot) || seen.contains(slot) && receiver_method(n).is_none() {
                return None;
            }
        }
    }
    Some(out)
}

// Reject visible writes and aliases of a literal require, including those
// in third files. Do not infer that unseen consumers are safe.
fn changed(id: Node<'_>, s: &str) -> bool {
    let Some(parent) = id.parent() else {
        return true;
    };
    if receiver_method(id).is_some() {
        return false;
    }
    match parent.kind() {
        "new_expression" if parent.child_by_field_name("constructor") == Some(id) => false,
        "arguments" => {
            let f = parent
                .parent()
                .and_then(|n| n.child_by_field_name("function"));
            f.is_none_or(|f| {
                matches!(
                    text(f, s).rsplit('.').next(),
                    Some(
                        "assign"
                            | "defineProperty"
                            | "defineProperties"
                            | "setPrototypeOf"
                            | "set"
                            | "apply"
                            | "bind"
                            | "call"
                    )
                )
            })
        }
        _ => true,
    }
}

type Names<'s, 'a> = HashMap<&'s str, Vec<Node<'a>>>;
fn calls(
    init: Node<'_>,
    local: Node<'_>,
    module: &str,
    uses: &Names<'_, '_>,
    s: &str,
    sites: &mut HashMap<String, String>,
) -> Option<()> {
    let factory = receiver_method(init)?;
    let call = factory.parent()?.parent()?;
    let decl = call.parent()?;
    let stmt = decl.parent()?;
    let block = stmt.parent()?;
    if decl.kind() != "variable_declarator"
        || decl.child_by_field_name("value")? != call
        || stmt.kind() != "lexical_declaration"
        || !has(stmt, &["const"])
        || single(stmt)? != decl
        || block.kind() != "statement_block"
        || call.start_byte() < local.end_byte()
    {
        return None;
    }
    let binding = decl.child_by_field_name("name")?;
    if binding.kind() != "identifier" || !own(text(binding, s)) {
        return None;
    }
    let mut positions = Vec::new();
    for &id in uses.get(text(binding, s))? {
        if id == binding {
            continue;
        }
        if id.start_byte() < stmt.end_byte() || id.end_byte() > block.end_byte() {
            return None;
        }
        let token = receiver_method(id)?;
        positions.push(token_position(token, s.as_bytes())?);
    }
    let trail = serde_json::to_string(&Use {
        module,
        local: text(local, s),
        import: line(local),
        source: Source::Factory(text(factory, s)),
        binding: text(binding, s),
        line: line(binding),
    })
    .ok()?;
    for pos in positions {
        sites.insert(pos, trail.clone());
    }
    Some(())
}

// Follow just one private derived class and one file-level new expression.
// Its receiver can live in closures. Every use must be a direct call.
// This is a conditional lead, not a proof of runtime dispatch.
fn inherited(
    base: Node<'_>,
    local: Node<'_>,
    module: &str,
    uses: &Names<'_, '_>,
    s: &str,
    sites: &mut HashMap<String, String>,
) -> Option<()> {
    let heritage = base.parent()?;
    let child = heritage.parent()?;
    let root = child.parent()?;
    if heritage.kind() != "class_heritage"
        || single(heritage)? != base
        || child.kind() != "class_declaration"
        || has(child, &["decorator"])
        || root.kind() != "program"
        || local.end_byte() > child.start_byte()
        || !own(text(local, s))
    {
        return None;
    }
    let name = child.child_by_field_name("name")?;
    let ids = uses.get(text(name, s))?;
    if !own(text(name, s)) || ids.len() != 2 {
        return None;
    }
    let id = *ids.iter().find(|&&n| n != name)?;
    let init = id.parent()?;
    if init.kind() != "new_expression"
        || init.child_by_field_name("constructor")? != id
        || init.start_byte() < child.end_byte()
    {
        return None;
    }
    let binding = declaration(init, root)?;
    if !own(text(binding, s)) {
        return None;
    }
    let body = child.child_by_field_name("body")?;
    let mut shadow = HashSet::new();
    for item in named(body) {
        let key = item.child_by_field_name("name")?;
        if item.kind() != "method_definition"
            || has(item, &["static", "decorator", "get", "set"])
            || key.kind() != "property_identifier"
            || !own(text(key, s))
            || !shadow.insert(text(key, s))
        {
            return None;
        }
    }
    let mut pending = vec![body];
    while let Some(n) = pending.pop() {
        pending.extend(named(n));
        if n.kind() == "this" || n.kind() == "super" {
            let member = n.parent()?;
            if member.kind() != "member_expression" || member.child_by_field_name("object")? != n {
                return None;
            }
            let slot = text(member.child_by_field_name("property")?, s);
            if !own(slot) {
                return None;
            }
            if receiver_method(n).is_none() {
                shadow.insert(slot);
            }
        }
    }
    let mut positions = Vec::new();
    let receivers = uses.get(text(binding, s))?;
    if receivers.len() > 128 {
        return None;
    }
    for &receiver in receivers {
        if receiver == binding {
            continue;
        }
        if receiver.start_byte() < init.end_byte() {
            return None;
        }
        let token = receiver_method(receiver)?;
        if token
            .parent()?
            .parent()?
            .child_by_field_name("arguments")?
            .kind()
            != "arguments"
        {
            return None;
        }
        let slot = text(token, s);
        if !own(slot) {
            return None;
        }
        if !shadow.contains(slot) {
            positions.push(token_position(token, s.as_bytes())?);
        }
    }
    if positions.is_empty() {
        return None;
    }
    let trail = serde_json::to_string(&Use {
        module,
        local: text(local, s),
        import: line(local),
        source: Source::Inherited(text(name, s), line(name), line(base)),
        binding: text(binding, s),
        line: line(binding),
    })
    .ok()?;
    for pos in positions {
        sites.insert(pos, trail.clone());
    }
    Some(())
}

impl Facts {
    pub(super) fn empty(&self) -> bool {
        self.export.is_none() && self.writes.is_empty() && self.derived.is_empty()
    }
    pub(super) fn inspect(
        &mut self,
        root: Node<'_>,
        s: &str,
        path: &str,
        nodes: &[CodeNode],
        sites: &mut HashMap<String, String>,
    ) {
        if root.has_error()
            || s.len() > 256 * 1024
            || root.descendant_count() > 80_000
            || !path.ends_with(".js")
        {
            return;
        }
        if s.contains("module.exports") && s.contains("class") && !s.contains("\\u") {
            self.export = exported(root, s, nodes)
        }
        if !s.contains("require") {
            return;
        }
        let mut pending = vec![root];
        let mut uses = Names::new();
        let mut imports = Vec::new();
        let mut inherit_ok = s.contains("extends") && s.contains("new");
        let mut altered = s.contains("\\u");
        while let Some(n) = pending.pop() {
            pending.extend(named(n));
            if matches!(
                n.kind(),
                "with_statement" | "import_statement" | "export_statement"
            ) {
                inherit_ok = false;
            }
            if !identifier(n) {
                continue;
            }
            let k = text(n, s);
            uses.entry(k).or_default().push(n);
            if matches!(k, "eval" | "createRequire" | "getBuiltinModule") {
                altered = true
            }
            if k != "require" {
                continue;
            }
            let Some(p) = n.parent() else { continue };
            if p.kind() == "member_expression" && text(p, s) == "require.resolve" {
                continue;
            }
            if p.kind() != "call_expression" || p.child_by_field_name("function") != Some(n) {
                altered = true;
                continue;
            }
            if let Some(module) =
                common_keys::spec(p, s).and_then(|v| common_keys::path_for(path, v))
            {
                imports.push((p, module))
            }
        }
        if imports.len() > 256 {
            return;
        }
        for (require, module) in imports {
            let Some(local) = declaration(require, root) else {
                if changed(require, s) {
                    self.writes.push(module)
                }
                continue;
            };
            let Some(ids) = uses.get(text(local, s)) else {
                continue;
            };
            if !altered
                && inherit_ok
                && ids.len() == 2
                && !has(require, &["?.", "optional_chain"])
                && ids.iter().any(|&base| {
                    base != local && inherited(base, local, &module, &uses, s, sites).is_some()
                })
            {
                self.derived.push(module);
                continue;
            }
            if altered || ids.len() > 128 || ids.iter().any(|&id| id != local && changed(id, s)) {
                self.writes.push(module);
                continue;
            }
            if ids
                .iter()
                .all(|&id| id == local || receiver_method(id).is_some())
            {
                for &id in ids.iter().filter(|&&n| n != local) {
                    calls(id, local, &module, &uses, s, sites);
                }
            }
        }
        self.derived.sort_unstable();
        self.derived.dedup();
        self.writes.sort_unstable();
        self.writes.dedup();
    }
}

impl Targets {
    pub(super) fn guard_factories(&mut self, bare: &[String]) {
        for stem in bare {
            self.factory_veto.insert(format!("{stem}.js"));
        }
        for d in self.declarations.values() {
            self.factory_veto
                .extend(d.common.factory.writes.iter().cloned());
            self.factory_derived
                .extend(d.common.factory.derived.iter().cloned());
        }
    }
    pub(in crate::indexer) fn factory_hint(&self, raw: &str, method: &CodeNode) -> Option<String> {
        let u: Use<'_> = serde_json::from_str(raw).ok()?;
        if method.file_path != u.module
            || self.factory_veto.contains(u.module)
            || self.overrides.mutated(u.module, &method.name, false)
        {
            return None;
        }
        let export = self
            .declarations
            .get(u.module)?
            .common
            .factory
            .export
            .as_ref()?;
        if export.methods.get(&method.name)? != &method.id {
            return None;
        }
        let (origin, binding) = match u.source {
            Source::Factory(factory) => {
                if self.factory_derived.contains(u.module) {
                    return None;
                }
                let at = export.returns.get(factory)?;
                (
                    super::typed::Origin::Factory,
                    format!(
                        "{} required L{}, {} = {}.{}(), returns new {} at {}:{}",
                        u.local, u.import, u.binding, u.local, factory, export.class, u.module, at
                    ),
                )
            }
            Source::Inherited(child, decl, base) => {
                if self.overrides.mutated(u.module, &method.name, true) {
                    return None;
                }
                (
                    super::typed::Origin::Inherited,
                    format!(
                    "{} = new {} (class L{}, extends {} L{}), {} required L{} from {} (exports {})",
                    u.binding,child,decl,u.local,base,u.local,u.import,u.module,export.class),
                )
            }
        };
        serde_json::to_string(&Hint {
            line: u.line,
            binding,
            field: None,
            origin,
            assigned: None,
        })
        .ok()
    }
}
