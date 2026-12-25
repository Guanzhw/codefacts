//! Guard JS and TS method proofs against cross-file replacements
//! that are not indexed as methods. Never infer a target from these names.
use super::{
    has,
    mutations::{self, stem, ImportedWrites, Mutations},
    named, text, HashMap, HashSet, Node,
};
use serde::{Deserialize, Serialize};

#[derive(Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(in crate::indexer) struct Overrides {
    pub(in crate::indexer) used: bool,
    names: Vec<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    owners: HashMap<String, Owner>,
    unknown: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    event_target_conflict: bool,
    // Exact IDs of own methods on one directly exported platform subclass.
    // A base or body edit must invalidate unchanged callers of a homonym.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) event_owner: Option<(String, Vec<String>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) incoming: Vec<ImportedWrites>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    local_resets_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    super_slots: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) super_used: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    new_escapes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) forwarded: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) local_base: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    ancestor_access: bool,
    #[serde(default, skip_serializing_if = "super::records::Inputs::empty")]
    pub(super) records: super::records::Inputs,
}

impl Overrides {
    pub(super) fn empty(&self) -> bool {
        !self.used
            && self.names.is_empty()
            && self.owners.is_empty()
            && !self.unknown
            && !self.event_target_conflict
            && self.event_owner.is_none()
            && self.incoming.is_empty()
            && !self.super_used
            && self.new_escapes.is_empty()
            && self.forwarded.is_empty()
            && !self.ancestor_access
            && self.local_base.is_none()
            && self.records.empty()
    }
    pub(super) fn inspect(&mut self, path: &str, root: Node<'_>, s: &str) {
        self.incoming = mutations::inspect(path, root, s);
        self.new_escapes = super::typed::common_new::escapes(root, path, s);
        self.local_resets_only = !self.incoming.is_empty()
            && self.incoming.iter().all(|row| !row.module.is_empty())
            && mutations::local_resets_only(root, s);
        if path.ends_with(".js")
            && self
                .incoming
                .iter()
                .any(|r| !r.module.is_empty() && r.prototype.iter().any(String::is_empty))
        {
            self.super_slots = super::typed::common_super::known_slots(root, s);
        }
        self.forwarded = mutations::forwarded(path, root, s);
        // A prototype walk (including an alias of a reflective helper)
        // can pass an ancestor rather than the subclass to a writer.
        // Retain the original forwarding veto in such projects.
        self.ancestor_access = (s.contains("import") || s.contains("require"))
            && (s.contains("__proto__")
                || s.contains("getPrototypeOf")
                || (!self.incoming.is_empty()
                    && (s.contains("\\u") || s.contains("\\x"))
                    && s.contains("prototype")));
        self.event_target_conflict = event_target_conflict(root, s);
        if s.contains("\\u") || s.contains("\\x") {
            self.unknown = true;
            return;
        }
        if !s.contains("extends")
            && !s.contains("prototype")
            && !s.contains("__proto__")
            && !s.contains("setPrototypeOf")
        {
            return;
        }
        let mut names = HashSet::new();
        self.unknown = scan(root, s, &mut names, true).is_none();
        if !self.unknown {
            self.names = names.into_iter().map(str::to_owned).collect();
            self.names.sort_unstable();
        }
    }
}

// A key can be blocked by a particular file, or by several. A proof
// already checked its own file, so only an external veto stops it.
#[derive(Default)]
pub(super) struct Guards {
    incomplete: bool,
    pub(super) event_target_conflict: bool,
    modules: HashMap<String, Mutations>,
    // A constructor setting its own instance prototype is still a veto
    // for confirmed edges. Only relax this for result review.
    result_writes: Option<Box<Guards>>,
    super_writes: Option<Box<Guards>>,
    any: Option<String>,
    names: HashMap<String, String>,
}
#[derive(Clone, Copy)]
struct Link<'a> {
    module: &'a str,
    inherits: bool,
}

impl Guards {
    // Propagate only vetoes, never methods. A write to a subclass prototype
    // can affect inherited `this` calls but not a freshly constructed base.
    // Each slot is visited at most once per module and kind, even in cycles.
    fn follow_exports(&mut self, refs: &HashMap<&str, Vec<Link<'_>>>) {
        const WORK_LIMIT: usize = 1_048_576;
        if refs.is_empty() || self.modules.is_empty() {
            return;
        }
        // An unknown slot vetoes every spelling of the same kind. Propagate
        // these first so redundant named vetoes cannot consume the bound
        // and erase unrelated proofs. Inheritance is still one-way.
        let mut wildcards = Vec::new();
        let mut todo = Vec::new();
        let mut cost = 0usize;
        for (source, edits) in &self.modules {
            if refs.contains_key(source.as_str()) {
                for (derived, slots) in [(true, &edits.derived), (false, &edits.prototype)] {
                    if slots.contains("") {
                        cost = cost.saturating_add(1 + source.len());
                        if cost > WORK_LIMIT {
                            self.incomplete = true;
                            return;
                        }
                        wildcards.push((source.clone(), derived, String::new()));
                        continue;
                    }
                    for slot in slots {
                        cost = cost.saturating_add(1 + source.len() + slot.len());
                        if cost > WORK_LIMIT {
                            self.incomplete = true;
                            return;
                        }
                        todo.push((source.clone(), derived, slot.clone()));
                    }
                }
            }
        }
        todo.append(&mut wildcards);
        while let Some((source, derived, slot)) = todo.pop() {
            if !slot.is_empty()
                && self.modules.get(&source).is_some_and(|m| {
                    if derived {
                        m.derived.contains("")
                    } else {
                        m.prototype.contains("")
                    }
                })
            {
                continue;
            }
            let Some(destinations) = refs.get(source.as_str()) else {
                continue;
            };
            for link in destinations {
                let dest = link.module;
                let derived = derived || link.inherits;
                cost = cost.saturating_add(1 + dest.len() + slot.len());
                if cost > WORK_LIMIT {
                    self.incomplete = true;
                    return;
                }
                let edits = self.modules.entry(dest.to_owned()).or_default();
                let names = if derived {
                    &mut edits.derived
                } else {
                    &mut edits.prototype
                };
                if !names.contains("") && names.insert(slot.clone()) && refs.contains_key(dest) {
                    todo.push((dest.to_owned(), derived, slot.clone()));
                }
            }
        }
    }

    pub(super) fn mutated(&self, path: &str, name: &str, inherited: bool) -> bool {
        if self.incomplete {
            return true;
        }
        let blocked = |m: &Mutations| {
            m.prototype.contains("")
                || m.prototype.contains(name)
                || inherited && (m.derived.contains("") || m.derived.contains(name))
        };
        let key = stem(path);
        self.modules.get("").is_some_and(blocked)
            || self.modules.get(key).is_some_and(blocked)
            || key
                .strip_suffix("/index")
                .and_then(|d| self.modules.get(d))
                .is_some_and(blocked)
    }

    pub(super) fn super_mutated(&self, path: &str, name: &str) -> bool {
        self.super_writes
            .as_deref()
            .unwrap_or(self)
            .mutated(path, name, false)
    }

    pub(super) fn result_mutated(&self, path: &str, name: &str) -> bool {
        self.incomplete
            || self
                .result_writes
                .as_deref()
                .unwrap_or(self)
                .mutated(path, name, false)
    }

    pub(super) fn blocks(&self, path: &str, name: &str) -> bool {
        self.any.as_ref().is_some_and(|p| p != path)
            || self.names.get(name).is_some_and(|p| p != path)
    }
}

impl super::Targets {
    pub(in crate::indexer) fn guard_overrides(&mut self, incomplete: bool) {
        if !self.declarations.values().any(|d| d.overrides.used) {
            return;
        }
        if incomplete {
            self.overrides.incomplete = true;
            self.overrides.any = Some(String::new());
            return;
        }
        let ancestor_access = self
            .declarations
            .values()
            .any(|d| d.overrides.ancestor_access);
        let mut refs = HashMap::<&str, Vec<Link<'_>>>::new();
        let mut super_refs = HashMap::<&str, Vec<Link<'_>>>::new();
        if self.declarations.values().any(|d| d.overrides.super_used) {
            self.overrides.super_writes = Some(Box::default());
        }
        if self
            .declarations
            .values()
            .any(|d| d.overrides.local_resets_only)
        {
            self.overrides.result_writes = Some(Box::default());
        }
        for (path, d) in &self.declarations {
            let key = stem(path);
            self.new_veto
                .extend(d.overrides.new_escapes.iter().cloned());
            let forwarded = d.overrides.forwarded.iter().map(|m| Link {
                module: m,
                // The sole export is a new subclass identity. A change to
                // its own slot still vetoes virtual calls on the base.
                inherits: !ancestor_access && d.overrides.local_base.as_ref() == Some(m),
            });
            let inherited = d
                .overrides
                .incoming
                .iter()
                .filter(|row| row.inherits)
                .map(|row| Link {
                    module: &row.module,
                    inherits: true,
                });
            for link in forwarded.chain(inherited) {
                if self.overrides.super_writes.is_some() && !link.inherits && !d.typed.isolated() {
                    super_refs.entry(key).or_default().push(link);
                    if let Some(dir) = key.strip_suffix("/index") {
                        super_refs.entry(dir).or_default().push(link);
                    }
                }
                refs.entry(key).or_default().push(link);
                if let Some(dir) = key.strip_suffix("/index") {
                    refs.entry(dir).or_default().push(link);
                }
            }
            self.overrides.event_target_conflict |= d.overrides.event_target_conflict;
            for row in &d.overrides.incoming {
                let entry = self
                    .overrides
                    .modules
                    .entry(row.module.clone())
                    .or_default();
                entry.derived.extend(row.derived.iter().cloned());
                entry.prototype.extend(row.prototype.iter().cloned());
                if let Some(g) = &mut self.overrides.super_writes {
                    if row.reflected {
                        g.modules
                            .entry(row.module.clone())
                            .or_default()
                            .prototype
                            .insert(String::new());
                    }
                    let keys = d
                        .overrides
                        .super_slots
                        .as_ref()
                        .filter(|_| {
                            !row.module.is_empty() && row.prototype.iter().any(String::is_empty)
                        })
                        .unwrap_or(&row.prototype);
                    if !keys.is_empty() {
                        g.modules
                            .entry(row.module.clone())
                            .or_default()
                            .prototype
                            .extend(keys.iter().cloned());
                    }
                }
                if let Some(g) = &mut self.overrides.result_writes {
                    if !d.overrides.local_resets_only {
                        g.modules
                            .entry(row.module.clone())
                            .or_default()
                            .prototype
                            .extend(row.prototype.iter().cloned());
                    }
                }
            }
            if d.overrides.unknown {
                if self.overrides.any.is_some() {
                    self.overrides.any = Some(String::new());
                    continue;
                }
                self.overrides.any = Some(path.clone());
            }
            for key in &d.overrides.names {
                self.overrides
                    .names
                    .entry(key.clone())
                    .and_modify(String::clear)
                    .or_insert_with(|| path.clone());
            }
        }
        self.overrides.follow_exports(&refs);
        if let Some(g) = &mut self.overrides.super_writes {
            g.follow_exports(&super_refs);
        }
        if let Some(g) = &mut self.overrides.result_writes {
            g.follow_exports(&refs);
        }
        self.record_veto.build(&self.declarations);
    }
}

pub(super) fn scan<'s>(
    root: Node<'_>,
    s: &'s str,
    names: &mut HashSet<&'s str>,
    global: bool,
) -> Option<()> {
    let mut pending = vec![(root, false)];
    while let Some((n, mut derived)) = pending.pop() {
        match n.kind() {
            "class_declaration" | "class" | "abstract_class_declaration" => {
                if named(n).any(|k| k.kind() == "class_heritage") {
                    derived = true;
                }
            }
            "property_identifier" | "identifier"
                if global && matches!(text(n, s), "__proto__" | "setPrototypeOf") =>
            {
                return None
            }
            "string_fragment"
                if global && matches!(text(n, s), "prototype" | "__proto__" | "setPrototypeOf") =>
            {
                return None
            }
            "property_identifier" if global && text(n, s) == "prototype" => {
                // Plain reads such as X.prototype.f do not change the slot.
                let read = n.parent()?.parent()?;
                if read.kind() != "member_expression" {
                    return None;
                }
                names.insert(text(read.child_by_field_name("property")?, s));
            }
            "computed_property_name" | "decorator" | "class_static_block" if derived => {
                return None
            }
            "subscript_expression"
                if derived
                    && n.child_by_field_name("object")
                        .is_some_and(|o| matches!(text(o, s), "Object" | "Reflect")) =>
            {
                return None
            }
            "method_definition" | "public_field_definition" | "field_definition" if derived => {
                let k = n
                    .child_by_field_name("name")
                    .or_else(|| n.child_by_field_name("property"))?;
                if k.kind() != "property_identifier" || text(k, s).contains('\\') {
                    return None;
                }
                names.insert(text(k, s));
            }
            "required_parameter" | "optional_parameter"
                if derived
                    && has(
                        n,
                        &["accessibility_modifier", "readonly", "override_modifier"],
                    ) =>
            {
                let k = n.child_by_field_name("pattern")?;
                if k.kind() != "identifier" || text(k, s).contains('\\') {
                    return None;
                }
                names.insert(text(k, s));
            }
            "property_identifier" | "identifier"
                if derived
                    && matches!(
                        text(n, s),
                        "assign"
                            | "defineProperty"
                            | "defineProperties"
                            | "Reflect"
                            | "eval"
                            | "__defineGetter__"
                            | "__defineSetter__"
                    ) =>
            {
                return None
            }
            "assignment_expression"
            | "augmented_assignment_expression"
            | "update_expression"
            | "for_in_statement"
            | "unary_expression"
                if derived =>
            {
                if n.kind() != "unary_expression" || has(n, &["delete"]) {
                    let k = n
                        .child_by_field_name("left")
                        .or_else(|| n.child_by_field_name("argument"))?;
                    match k.kind() {
                        "identifier" => (),
                        "member_expression" => {
                            let key = text(k.child_by_field_name("property")?, s);
                            if key.contains('\\') {
                                return None;
                            }
                            names.insert(key);
                        }
                        // A literal key still vetoes that slot even through an
                        // alias. Escapes and computed keys may spell anything.
                        "subscript_expression" => {
                            let index = k.child_by_field_name("index")?;
                            if index.kind() != "string" || has(k, &["optional_chain"]) {
                                return None;
                            }
                            let raw = text(index, s);
                            let key = raw.get(1..raw.len().checked_sub(1)?)?;
                            if key.contains('\\')
                                || matches!(key, "" | "__proto__" | "prototype" | "constructor")
                            {
                                return None;
                            }
                            names.insert(key);
                        }
                        _ => return None,
                    }
                }
            }
            _ => (),
        }
        if names.len() > 256 {
            return None;
        }
        pending.extend(named(n).map(|k| (k, derived)));
    }
    Some(())
}

// Use the platform base only in an ordinary direct extends clause. A
// definition, alias, computed reference or runtime use elsewhere may
// replace it. A TypeScript typeof query alone cannot modify the value.
fn event_target_conflict(root: Node<'_>, s: &str) -> bool {
    if ![
        "EventTarget",
        "global",
        "window",
        "self",
        "eval",
        "\\u",
        "\\x",
    ]
    .iter()
    .any(|token| s.contains(token))
    {
        return false;
    }
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        stack.extend(named(n));
        if !matches!(
            n.kind(),
            "identifier"
                | "type_identifier"
                | "property_identifier"
                | "shorthand_property_identifier"
                | "shorthand_property_identifier_pattern"
                | "string_fragment"
        ) {
            continue;
        }
        let key = text(n, s);
        // Even a computed or indirect write to a global object can
        // replace an ambient binding. Ignore ordinary text and comments.
        if n.kind() != "string_fragment"
            && (key.contains('\\')
                || matches!(key, "globalThis" | "window" | "global" | "self" | "eval"))
        {
            return true;
        }
        if key != "EventTarget"
            || n.parent().is_some_and(|p| {
                p.kind() == "extends_clause" && p.child_by_field_name("value") == Some(n)
            })
        {
            continue;
        }
        let mut t = n;
        while let Some(parent) = t
            .parent()
            .filter(|p| matches!(p.kind(), "member_expression" | "nested_type_identifier"))
        {
            t = parent;
        }
        if t.parent().is_none_or(|p| p.kind() != "type_query") {
            return true;
        }
    }
    root.has_error()
}
// Only use a known class hierarchy to rule out a competing method. This
// never supplies a target, resolves a base method or bypasses mutation checks.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Owner {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_base: Option<String>,
}

impl Overrides {
    pub(super) fn distinct(&self, id: &str, peer: &Self, other: &str) -> bool {
        let (Some(a), Some(b)) = (self.owners.get(id), peer.owners.get(other)) else {
            return false;
        };
        a.local_base.is_none() && a.name != b.name && b.local_base.as_ref() != Some(&a.name)
    }

    pub(super) fn classes(&mut self, root: Node<'_>, s: &str, nodes: &[super::CodeNode]) {
        if root.has_error()
            || s.contains("\\u")
            || s.contains("prototype")
            || s.contains("__proto__")
            || s.contains("setPrototypeOf")
        {
            return;
        }
        let mut exports = HashSet::new();
        let mut selected = Vec::new();
        let mut seen = HashSet::new();
        for stmt in named(root) {
            let exported = stmt.kind() == "export_statement";
            if exported && stmt.child_by_field_name("source").is_none() && !has(stmt, &["type"]) {
                for clause in named(stmt).filter(|n| n.kind() == "export_clause") {
                    for spec in named(clause)
                        .filter(|n| n.kind() == "export_specifier" && !has(*n, &["type"]))
                    {
                        if let Some(n) = spec.child_by_field_name("name") {
                            exports.insert(text(n, s));
                        }
                    }
                }
            }
            let class = stmt.child_by_field_name("declaration").unwrap_or(stmt);
            if class.kind() != "class_declaration"
                || has(class, &["decorator"])
                || has(stmt, &["decorator"])
            {
                continue;
            }
            let (Some(name), Some(body)) = (
                class.child_by_field_name("name"),
                class.child_by_field_name("body"),
            ) else {
                continue;
            };
            let name = text(name, s);
            if !seen.insert(name) {
                return;
            }
            if exported && !has(stmt, &["default"]) {
                exports.insert(name);
            }
            let parent = named(class)
                .find(|n| n.kind() == "class_heritage")
                .and_then(|h| named(h).find(|n| n.kind() == "extends_clause"));
            let base = if let Some(p) = parent {
                let Some(b) = p
                    .child_by_field_name("value")
                    .filter(|n| n.kind() == "identifier")
                else {
                    continue;
                };
                Some(text(b, s))
            } else {
                None
            };
            selected.push((name, base, body));
        }
        if selected.is_empty() {
            return;
        }
        let roots = selected
            .iter()
            .filter(|(n, b, _)| b.is_none() && exports.contains(n))
            .map(|(n, _, _)| *n)
            .collect::<HashSet<_>>();
        if roots.is_empty() {
            return;
        }
        let index: HashMap<_, _> = nodes
            .iter()
            .filter(|n| n.kind == super::NodeKind::Method)
            .map(|n| ((n.start_line, n.start_column), n))
            .collect();
        // A local base must still be the lexical class. Reject value uses
        // beyond the heritage clause (including reassignments and aliases).
        // Method IDs encode a line, so disallow same-line homonyms even if
        // the extractor coalesced one of the declarations.
        let mut safe_bases = roots;
        let mut unique = HashSet::new();
        let mut stack = vec![root];
        while let Some(n) = stack.pop() {
            match n.kind() {
                "method_definition" => {
                    if let Some(k) = n.child_by_field_name("name") {
                        if !unique.insert((n.start_position().row, text(k, s))) {
                            return;
                        }
                    }
                }
                "identifier"
                | "shorthand_property_identifier_pattern"
                | "shorthand_property_identifier" => {
                    if text(n, s) == "eval" {
                        return;
                    }
                    if !n.parent().is_some_and(|p| {
                        p.kind() == "extends_clause" && p.child_by_field_name("value") == Some(n)
                    }) {
                        safe_bases.remove(text(n, s));
                    }
                }
                _ => {}
            }
            stack.extend(named(n));
        }
        for (name, base, body) in selected {
            if !exports.contains(name) || base.is_some_and(|n| !safe_bases.contains(n)) {
                continue;
            }
            for item in named(body) {
                if item.kind() != "method_definition"
                    || has(
                        item,
                        &["static", "decorator", "get", "set", "override_modifier"],
                    )
                {
                    continue;
                }
                let Some(prop) = item
                    .child_by_field_name("name")
                    .filter(|n| n.kind() == "property_identifier")
                else {
                    continue;
                };
                let p = item.start_position();
                let Some(n) = index
                    .get(&(p.row as u32 + 1, p.column as u32))
                    .filter(|n| n.name == text(prop, s))
                else {
                    continue;
                };
                self.owners.insert(
                    n.id.clone(),
                    Owner {
                        name: name.to_owned(),
                        local_base: base.map(str::to_owned),
                    },
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn forwarded_wildcards_cover_only_their_slot_kind_even_on_a_cycle() {
        for derived in [true, false] {
            let mut guards = Guards::default();
            guards
                .modules
                .entry("start".into())
                .or_default()
                .prototype
                .insert(String::new());
            let child = guards.modules.entry("middle".into()).or_default();
            let set = if derived {
                &mut child.derived
            } else {
                &mut child.prototype
            };
            set.insert("p".repeat(2048));
            child.prototype.insert("always".into());
            let to = |module, inherits| Link { module, inherits };
            guards.follow_exports(&HashMap::from([
                ("start", vec![to("middle", derived)]),
                ("middle", vec![to("leaf", false); 600]),
                ("leaf", vec![to("middle", false), to("base", true)]),
            ]));
            assert!(!guards.incomplete);
            assert!(guards.mutated("leaf.js", "always", false));
            assert_eq!(guards.mutated("leaf.js", "unknown", false), !derived);
            assert!(guards.mutated("leaf.js", "unknown", true));
            assert!(!guards.mutated("base.js", "unknown", false));
            assert!(guards.mutated("base.js", "unknown", true));
            assert!(!guards.mutated("elsewhere.js", "unknown", true));
        }
    }

    #[test]
    fn forwarding_work_is_bounded_and_exhaustion_revokes_proofs() {
        let mut guards = Guards::default();
        let slot = "p".repeat(2048);
        let start = guards.modules.entry("via".into()).or_default();
        start.prototype.insert(slot);
        let leaf = Link {
            module: "base",
            inherits: false,
        };
        guards.follow_exports(&HashMap::from([("via", vec![leaf; 600])]));
        assert!(guards.mutated("other.ts", "untouched", false));
        assert!(guards.mutated("base.ts", "untouched", true));
    }
}
