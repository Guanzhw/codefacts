//! A private field initialized with a default import can identify an exact
//! receiver. Do not generalize to parameter types, returned values, public
//! fields alone, general inheritance or arbitrary property chains.
use super::{
    enclosing_method, has, imports, named, receiver_method, text, CodeNode, HashMap, HashSet, Node,
    NodeKind, Targets,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
enum Export {
    Direct {
        abstract_class: bool,
        methods: HashMap<String, String>,
    },
    // A single empty subclass with no constructor and no overrides.
    Inherits(String),
}

#[derive(Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub(in crate::indexer) struct Facts {
    export: Option<Export>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    container: HashMap<String, String>,
    pub(in crate::indexer) used: bool,
    veto: bool,
}

impl Facts {
    pub(super) fn empty(&self) -> bool {
        self.export.is_none() && self.container.is_empty() && !self.veto && !self.used
    }

    pub(super) fn check_prototype(&mut self, root: Node<'_>, s: &str) {
        // Another file can modify an imported class without changing its
        // declaration. Even a possible prototype alias precludes this proof.
        self.veto = s.contains("prototype")
            || s.contains("__proto__")
            || s.contains("\\u")
            || s.contains("\\x");
        if !self.veto && s.contains("setPrototypeOf") {
            // A quoted key in an unrelated array is not a prototype change.
            let mut stack = vec![root];
            while let Some(n) = stack.pop() {
                if matches!(
                    n.kind(),
                    "property_identifier"
                        | "identifier"
                        | "shorthand_property_identifier"
                        | "subscript_expression"
                ) && text(n, s).contains("setPrototypeOf")
                {
                    self.veto = true;
                    break;
                }
                stack.extend(named(n));
            }
        }
    }
}

impl Targets {
    pub(in crate::indexer) fn guard_fields(&mut self, incomplete: bool) {
        self.field_veto = incomplete || self.declarations.values().any(|d| d.fields.veto);
    }

    pub(super) fn field_method(
        &self,
        module: &str,
        slot: Option<&str>,
        name: &str,
    ) -> Option<&str> {
        if self.field_veto {
            return None;
        }
        let fields = &self.module(module)?.fields;
        if let Some(slot) = slot {
            let base = fields.container.get(slot)?;
            let Export::Direct { methods, .. } = self.module(base)?.fields.export.as_ref()? else {
                return None;
            };
            return methods.get(name).map(String::as_str);
        }
        let class = fields.export.as_ref()?;
        let methods = match class {
            Export::Direct {
                abstract_class: false,
                methods,
            } => methods,
            Export::Inherits(base) => {
                let Export::Direct { methods, .. } = self.module(base)?.fields.export.as_ref()?
                else {
                    return None;
                };
                methods
            }
            _ => return None,
        };
        methods.get(name).map(String::as_str)
    }
}

fn private(n: Node<'_>, s: &str) -> bool {
    named(n).any(|v| v.kind() == "accessibility_modifier" && text(v, s) == "private")
}

// A unique value reference prevents shadowing, constructor aliases
// and non-construction uses. Ignore only the import's own declaration.
#[derive(Default)]
struct Bindings<'s> {
    imports: HashMap<&'s str, String>,
    uses: HashMap<&'s str, usize>,
}

impl Bindings<'_> {
    fn value_import(&self, name: &str) -> Option<String> {
        (self.uses.get(name) == Some(&1)).then(|| self.imports.get(name).cloned())?
    }
}

fn exported(
    bindings: &Bindings<'_>,
    s: &str,
    nodes: &[CodeNode],
    class: Node<'_>,
) -> Option<Export> {
    let parent = class.parent()?;
    if parent.kind() != "export_statement" || !has(parent, &["default"]) {
        return None;
    }
    let body = class.child_by_field_name("body")?;
    let abstract_class = class.kind() == "abstract_class_declaration";
    if let Some(heritage) = named(class).find(|n| n.kind() == "class_heritage") {
        if abstract_class || named(body).next().is_some() {
            return None;
        }
        let base = named(heritage)
            .find(|n| n.kind() == "extends_clause")?
            .child_by_field_name("value")?;
        if base.kind() != "identifier" {
            return None;
        }
        return bindings.value_import(text(base, s)).map(Export::Inherits);
    }
    let mut methods = HashMap::new();
    let mut slots = HashSet::new();
    for item in named(body) {
        let key = item.child_by_field_name("name")?;
        let name = text(key, s);
        if key.kind() != "property_identifier" || name == "constructor" || !slots.insert(name) {
            return None;
        }
        if item.kind() != "method_definition"
            || has(item, &["static", "get", "set", "override_modifier"])
            || named(item).any(|m| m.kind() == "accessibility_modifier" && text(m, s) != "public")
        {
            continue;
        }
        let pos = item.start_position();
        let node = nodes.iter().find(|v| {
            v.kind == NodeKind::Method
                && v.name == name
                && v.start_line == pos.row as u32 + 1
                && v.start_column == pos.column as u32
        })?;
        methods.insert(name.to_owned(), node.id.clone());
    }
    (!methods.is_empty()).then_some(Export::Direct {
        abstract_class,
        methods,
    })
}

// A data-only holder is a default export whose fields are initialized
// with new, empty subclasses declared here. A direct call through one
// of those fields can reuse the original base class method proof.
fn container(root: Node<'_>, path: &str, s: &str) -> Option<HashMap<String, String>> {
    if !s.contains("extends") || !s.contains("default") || !s.contains("new") || s.contains('\\') {
        return None;
    }
    let imports = imports(root, s, path).0;
    if imports.is_empty() {
        return None;
    }
    let mut holder = None;
    let mut bound = HashSet::new();
    let mut forwarding = HashMap::new();
    for stmt in named(root) {
        let item = match stmt.kind() {
            "comment" | "empty_statement" => continue,
            "import_statement" => {
                let clause = named(stmt).find(|n| n.kind() == "import_clause")?;
                for part in named(clause) {
                    match part.kind() {
                        "identifier" if bound.insert(text(part, s)) => (),
                        "named_imports" => {
                            for spec in named(part).filter(|n| n.kind() != "comment") {
                                let id = spec
                                    .child_by_field_name("alias")
                                    .or_else(|| spec.child_by_field_name("name"))?;
                                if !bound.insert(text(id, s)) {
                                    return None;
                                }
                            }
                        }
                        "comment" => (),
                        _ => return None,
                    }
                }
                continue;
            }
            "export_statement" if !has(stmt, &["decorator"]) => {
                stmt.child_by_field_name("declaration")?
            }
            _ => stmt,
        };
        let id = text(item.child_by_field_name("name")?, s);
        if !bound.insert(id) || has(item, &["decorator"]) {
            return None;
        }
        if item.kind() == "type_alias_declaration" && !has(stmt, &["default"]) {
            continue;
        }
        if item.kind() != "class_declaration" {
            return None;
        }
        let body = item.child_by_field_name("body")?;
        let parent = named(item).find(|n| n.kind() == "class_heritage");
        if has(stmt, &["default"]) {
            if holder.replace(body).is_some() || parent.is_some() {
                return None;
            }
        } else {
            if named(body).any(|n| n.kind() != "comment") {
                return None;
            }
            let base = named(parent?)
                .find(|n| n.kind() == "extends_clause")?
                .child_by_field_name("value")?;
            if base.kind() != "identifier" {
                return None;
            }
            forwarding.insert(id, imports.get(text(base, s))?);
        }
    }
    let mut map = HashMap::new();
    for field in named(holder?).filter(|v| v.kind() != "comment") {
        if field.kind() != "public_field_definition"
            || has(
                field,
                &[
                    "static",
                    "declare",
                    "override_modifier",
                    "decorator",
                    "accessor",
                ],
            )
            || named(field).any(|v| v.kind() == "accessibility_modifier" && text(v, s) != "public")
        {
            return None;
        }
        let key = field.child_by_field_name("name")?;
        let new = field.child_by_field_name("value")?;
        if key.kind() != "property_identifier"
            || matches!(text(key, s), "constructor" | "__proto__")
            || new.kind() != "new_expression"
            || named(new.child_by_field_name("arguments")?)
                .next()
                .is_some()
        {
            return None;
        }
        let ctor = new.child_by_field_name("constructor")?;
        if ctor.kind() != "identifier" {
            return None;
        }
        let target = forwarding.get(text(ctor, s))?;
        if map.len() >= 32
            || map
                .insert(text(key, s).to_owned(), (*target).clone())
                .is_some()
        {
            return None;
        }
    }
    (!map.is_empty()).then_some(map)
}

pub(super) struct Site {
    pub(super) module: String,
    pub(super) slot: Option<String>,
}

fn field_call<'a>(member: Node<'a>) -> Option<(Option<Node<'a>>, Node<'a>)> {
    if let Some(property) = receiver_method(member) {
        return Some((None, property));
    }
    let inner = member.parent()?;
    if inner.kind() != "member_expression"
        || inner.child_by_field_name("object") != Some(member)
        || inner.child_by_field_name("optional_chain").is_some()
    {
        return None;
    }
    let slot = inner.child_by_field_name("property")?;
    if slot.kind() != "property_identifier" {
        return None;
    }
    Some((Some(slot), receiver_method(inner)?))
}

// Only direct calls on this.field and this.field.slot. A non-call use of
// the field can store the receiver elsewhere or change one of its methods.
fn private_calls(
    root: Node<'_>,
    bindings: &Bindings<'_>,
    s: &str,
    class: Node<'_>,
    written: &HashSet<&str>,
    calls: &mut HashMap<String, Site>,
) -> Option<()> {
    if class.kind() != "class_declaration"
        || class.parent()? != root
        || named(class)
            .any(|n| n.kind() == "class_heritage" && named(n).any(|c| c.kind() == "extends_clause"))
    {
        return None;
    }
    let body = class.child_by_field_name("body")?;
    let mut fields = HashMap::new();
    let mut slots = HashSet::new();
    for item in named(body) {
        let key = item.child_by_field_name("name")?;
        let name = text(key, s);
        if key.kind() != "property_identifier" {
            return None;
        }
        if item.kind() == "method_signature" {
            continue;
        }
        if !slots.insert(name) {
            return None;
        }
        if name == "constructor" {
            if super::returns_value(item) {
                return None;
            }
            for param in named(item.child_by_field_name("parameters")?) {
                if has(
                    param,
                    &["accessibility_modifier", "readonly", "override_modifier"],
                ) {
                    let pat = param.child_by_field_name("pattern")?;
                    if pat.kind() != "identifier" || !slots.insert(text(pat, s)) {
                        return None;
                    }
                }
            }
        }
        if item.kind() != "public_field_definition"
            || !private(item, s)
            || has(item, &["static", "declare", "override_modifier"])
        {
            continue;
        }
        let Some(new) = item
            .child_by_field_name("value")
            .filter(|v| v.kind() == "new_expression")
        else {
            continue;
        };
        if named(new.child_by_field_name("arguments")?)
            .next()
            .is_some()
        {
            continue;
        }
        let ctor = new.child_by_field_name("constructor")?;
        if ctor.kind() == "identifier" {
            if let Some(module) = bindings.value_import(text(ctor, s)) {
                fields.insert(name, module);
            }
        }
    }
    if fields.is_empty() {
        return None;
    }
    let owner = text(class.child_by_field_name("name")?, s);
    let mut stack = vec![root];
    let mut uses = Vec::new();
    while let Some(n) = stack.pop() {
        stack.extend(named(n));
        if matches!(n.kind(), "identifier" | "shorthand_property_identifier")
            && text(n, s) == owner
            && !(n.parent()?.kind() == "new_expression"
                && n.parent()?.child_by_field_name("constructor") == Some(n))
        {
            return None;
        }
        if n.kind() == "shorthand_property_identifier_pattern" {
            fields.remove(text(n, s));
        }
        if n.kind() != "property_identifier" || !fields.contains_key(text(n, s)) {
            continue;
        }
        let member = n.parent()?;
        if member.kind() == "public_field_definition"
            && member.child_by_field_name("name") == Some(n)
        {
            continue;
        }
        let Some((slot, property)) = field_call(member) else {
            fields.remove(text(n, s));
            continue;
        };
        if slot.is_some_and(|key| {
            written.contains(text(key, s))
                || matches!(text(key, s), "__proto__" | "constructor" | "prototype")
        }) || matches!(
            text(property, s),
            "constructor" | "__defineGetter__" | "__defineSetter__"
        ) {
            fields.remove(text(n, s));
            continue;
        }
        if member.kind() == "member_expression"
            && member.child_by_field_name("object")?.kind() == "this"
            && member.child_by_field_name("optional_chain").is_none()
            && enclosing_method(member).and_then(|m| m.parent()) == Some(body)
        {
            uses.push((text(n, s), slot, property));
        }
    }
    for (key, slot, property) in uses {
        if written.contains(key) || written.contains(text(property, s)) {
            continue;
        }
        if let Some(module) = fields.get(key) {
            if let Some(pos) = crate::indexer::extractor::token_position(property, s.as_bytes()) {
                calls.insert(
                    pos,
                    Site {
                        module: module.clone(),
                        slot: slot.map(|k| text(k, s).to_owned()),
                    },
                );
            }
        }
    }
    Some(())
}

impl super::File {
    pub(super) fn extract_fields(
        &mut self,
        root: Node<'_>,
        path: &str,
        s: &str,
        nodes: &[CodeNode],
    ) {
        if !(s.contains("private") && s.contains("new") || s.contains("default"))
            || !s.contains("class")
        {
            return;
        }
        if let Some(fields) = container(root, path, s) {
            self.declarations.fields.container = fields;
            return;
        }
        let mut bindings = Bindings {
            imports: imports(root, s, path).0,
            ..Default::default()
        };
        let mut written = HashSet::new();
        let mut class = None;
        let mut pending = vec![root];
        while let Some(n) = pending.pop() {
            pending.extend(named(n));
            if matches!(
                n.kind(),
                "identifier"
                    | "type_identifier"
                    | "shorthand_property_identifier"
                    | "shorthand_property_identifier_pattern"
            ) && n.parent().is_none_or(|p| p.kind() != "import_clause")
                && bindings.imports.contains_key(text(n, s))
            {
                *bindings.uses.entry(text(n, s)).or_default() += 1;
            }
            match n.kind() {
                "ambient_declaration" | "internal_module" | "module" => return,
                "export_clause" if text(n, s).contains("default") => return,
                "identifier" if matches!(text(n, s), "module" | "exports") => return,
                "class_declaration" | "abstract_class_declaration" => {
                    if class.replace(n).is_some()
                        || !n.parent().is_some_and(|p| {
                            p == root || p.kind() == "export_statement" && p.parent() == Some(root)
                        })
                    {
                        return;
                    }
                }
                // An array read such as xs[xs.length-1] has a numeric
                // key. It cannot name a normal method or a private field.
                "subscript_expression"
                    if n.child_by_field_name("object")
                        .is_some_and(|v| v.kind() == "identifier")
                        && (n
                            .parent()
                            .is_some_and(|p| p.kind() == "template_substitution")
                            || n.child_by_field_name("index")
                                .is_some_and(super::common_keys::numeric)) =>
                {
                    written.extend(["NaN", "Infinity"]);
                }
                // A shorthand callback parameter can hide a local name,
                // not this.field. Reject an escape of the field below.
                "object_pattern"
                    if n.parent().is_some_and(|v| v.kind() == "required_parameter")
                        && named(n)
                            .all(|k| k.kind() == "shorthand_property_identifier_pattern") => {}
                "class"
                | "decorator"
                | "class_static_block"
                | "computed_property_name"
                | "subscript_expression"
                | "update_expression"
                | "augmented_assignment_expression"
                | "object_pattern" => return,
                "unary_expression" if has(n, &["delete"]) => return,
                "assignment_expression" | "for_in_statement" => {
                    let Some(lhs) = n.child_by_field_name("left") else {
                        return;
                    };
                    if lhs.kind() == "identifier" {
                        written.insert(text(lhs, s));
                        continue;
                    }
                    if n.kind() == "for_in_statement"
                        && has(n, &["const", "let"])
                        && lhs.kind() == "array_pattern"
                        && named(lhs).all(|p| p.kind() == "identifier")
                    {
                        continue;
                    }
                    // Assignment to a property, even via a different name,
                    // can replace a method. Check written names below.
                    if lhs.kind() != "member_expression" {
                        return;
                    }
                    let Some(key) = lhs.child_by_field_name("property") else {
                        return;
                    };
                    written.insert(text(key, s));
                }
                "identifier"
                | "property_identifier"
                | "shorthand_property_identifier"
                | "shorthand_property_identifier_pattern"
                    if text(n, s).contains('\\')
                        || matches!(
                            text(n, s),
                            "assign"
                                | "defineProperty"
                                | "defineProperties"
                                | "Reflect"
                                | "eval"
                                | "__defineGetter__"
                                | "__defineSetter__"
                                | "__proto__"
                                | "prototype"
                        ) =>
                {
                    return
                }
                _ => {}
            }
        }
        let Some(class) = class else {
            return;
        };
        if class
            .child_by_field_name("name")
            .is_some_and(|v| written.contains(text(v, s)))
        {
            return;
        }
        self.declarations.fields.export = exported(&bindings, s, nodes, class);
        private_calls(root, &bindings, s, class, &written, &mut self.fields);
        if let Some(Export::Direct { methods, .. }) = &mut self.declarations.fields.export {
            methods.retain(|k, _| !written.contains(k.as_str()));
        }
        self.declarations.fields.used = !self.fields.is_empty();
    }
}
