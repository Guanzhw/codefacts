//! Capture both sides of an ES module import. A class import is a dependency
//! on the owner, never a call to any of its methods. The parser matches the
//! module literal separately from the individual specifiers, so collect the
//! entire clause from that same statement, including aliases and type imports.
use super::{
    has, named, text, CodeEdge, CodeNode, Deserialize, HashMap, Node, NodeKind, Serialize,
};

const CLAUSE: &str = "es_import";

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Clause {
    // false = ordinary import, true = explicitly type-only.
    names: HashMap<String, bool>,
    namespace: Option<bool>,
}

fn name<'s>(n: Node<'_>, s: &'s [u8]) -> Option<&'s str> {
    let token = n.utf8_text(s).ok()?;
    match n.kind() {
        "identifier" | "type_identifier" => Some(token),
        "string" if !token.contains('\\') => token.get(1..token.len().saturating_sub(1)),
        _ => None,
    }
}

impl Clause {
    fn add(&mut self, key: &str, type_only: bool) {
        self.names
            .entry(key.into())
            .and_modify(|ty| *ty &= type_only)
            .or_insert(type_only);
    }
    fn collect(&mut self, statement: Node<'_>, s: &[u8]) {
        if statement.has_error() {
            return;
        }
        let ty = has(statement, &["type"]);
        let Some(clause) = named(statement).find(|n| n.kind() == "import_clause") else {
            return;
        };
        for part in named(clause) {
            match part.kind() {
                "identifier" => self.add("default", ty),
                "namespace_import" => self.namespace = Some(self.namespace.unwrap_or(true) && ty),
                "named_imports" => {
                    for spec in named(part).filter(|n| n.kind() == "import_specifier") {
                        if let Some(key) = spec.child_by_field_name("name").and_then(|n| name(n, s))
                        {
                            self.add(key, ty || has(spec, &["type"]));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    pub(crate) fn read(edge: &CodeEdge) -> Option<Self> {
        // Do not reinterpret a damaged clause as a wildcard.
        Some(serde_json::from_str(edge.metadata.as_ref()?.get(CLAUSE)?).unwrap_or_default())
    }
}

/// Multiple statements on one line can share the same stored module key.
pub(in crate::indexer) fn record(
    edges: &mut Vec<CodeEdge>,
    mut edge: CodeEdge,
    statement: Node<'_>,
    s: &[u8],
) {
    // Import statements are visited in source order, with the literal's line
    // as the occurrence key. Only same-line duplicates can collide.
    let earlier = edges
        .iter_mut()
        .rev()
        .filter(|e| e.kind == edge.kind)
        .take_while(|e| e.line == edge.line)
        .find(|e| e.target == edge.target);
    let mut clause = earlier
        .as_deref()
        .and_then(Clause::read)
        .unwrap_or_default();
    clause.collect(statement, s);
    let metadata = Some(HashMap::from([(
        CLAUSE.into(),
        serde_json::to_string(&clause).expect("serializable import clause"),
    )]));
    if let Some(prev) = earlier {
        prev.metadata = metadata;
    } else {
        edge.metadata = metadata;
        edges.push(edge);
    }
}

type Point = (u32, u32);
fn start(n: Node<'_>) -> Point {
    (
        n.start_position().row as u32 + 1,
        n.start_position().column as u32,
    )
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Exports(HashMap<String, Option<Vec<Point>>>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Declaration {
    Class,
    Interface,
    Other,
}

struct Local {
    kind: Declaration,
    exported: bool,
    positions: Vec<Point>,
}
impl Local {
    fn merge(&mut self, mut other: Self) -> bool {
        // TypeScript allows multiple interface declarations and one
        // implementation in this module. Do not combine different scopes.
        if self.exported != other.exported {
            return false;
        }
        self.kind = match (self.kind, other.kind) {
            (Declaration::Interface, Declaration::Interface) => Declaration::Interface,
            (Declaration::Interface, Declaration::Class)
            | (Declaration::Class, Declaration::Interface) => Declaration::Class,
            _ => return false,
        };
        self.positions.append(&mut other.positions);
        true
    }
}

impl Exports {
    pub(in crate::indexer) fn empty(&self) -> bool {
        self.0.is_empty()
    }

    /// A unique class binding owns the first recorded source position.
    /// Its other positions are the members, not competing declarations.
    pub(super) fn default_class(&self, decl: Node<'_>) -> bool {
        decl.kind() == "class_declaration"
            && self
                .0
                .get("default")
                .and_then(Option::as_ref)
                .and_then(|points| points.first())
                == Some(&start(decl))
    }

    pub(super) fn is_default(&self, node: &CodeNode) -> bool {
        self.contains_declaration("default", node)
    }
    pub(super) fn contains_declaration(&self, key: &str, node: &CodeNode) -> bool {
        self.0
            .get(key)
            .and_then(Option::as_ref)
            .is_some_and(|spots| spots.as_slice() == [(node.start_line, node.start_column)])
    }

    pub(super) fn collect(root: Node<'_>, s: &str) -> Self {
        let mut local: HashMap<&str, Option<Local>> = HashMap::new();
        let mut slots = Vec::new();
        for stmt in named(root) {
            let exported = stmt.kind() == "export_statement";
            let default = exported && has(stmt, &["default"]);
            let decl = if exported {
                if stmt.child_by_field_name("source").is_some() {
                    continue;
                }
                if let Some(list) = named(stmt).find(|n| n.kind() == "export_clause") {
                    for spec in named(list).filter(|n| n.kind() == "export_specifier") {
                        if let Some(key) = spec
                            .child_by_field_name("name")
                            .and_then(|n| name(n, s.as_bytes()))
                        {
                            let public = spec
                                .child_by_field_name("alias")
                                .map_or(Some(key), |n| name(n, s.as_bytes()));
                            if let Some(alias) = public {
                                slots.push((alias, key))
                            }
                        }
                    }
                    continue;
                }
                if default {
                    if let Some(id) = stmt
                        .child_by_field_name("value")
                        .filter(|n| n.kind() == "identifier")
                    {
                        slots.push(("default", text(id, s)));
                        continue;
                    }
                }
                let Some(item) = stmt.child_by_field_name("declaration") else {
                    continue;
                };
                item
            } else {
                stmt
            };
            let mut bind = |item: Node<'_>| {
                let Some(key) = item
                    .child_by_field_name("name")
                    .and_then(|n| name(n, s.as_bytes()))
                else {
                    return;
                };
                let mut spots = vec![start(item)];
                let kind = match item.kind() {
                    "class_declaration" | "abstract_class_declaration" => Declaration::Class,
                    "interface_declaration" => Declaration::Interface,
                    _ => Declaration::Other,
                };
                if kind == Declaration::Class {
                    if let Some(body) = item.child_by_field_name("body") {
                        spots.extend(
                            named(body)
                                .filter(|m| {
                                    matches!(
                                        m.kind(),
                                        "method_definition"
                                            | "public_field_definition"
                                            | "field_definition"
                                    )
                                })
                                .map(start),
                        );
                    }
                }
                let new = Local {
                    kind,
                    exported,
                    positions: spots,
                };
                match local.entry(key) {
                    std::collections::hash_map::Entry::Vacant(v) => {
                        v.insert(Some(new));
                        if exported {
                            slots.push((if default { "default" } else { key }, key));
                        }
                    }
                    std::collections::hash_map::Entry::Occupied(mut e) => {
                        if default || !e.get_mut().as_mut().is_some_and(|prev| prev.merge(new)) {
                            e.insert(None);
                        }
                    }
                }
            };
            match decl.kind() {
                "class_declaration"
                | "abstract_class_declaration"
                | "function_declaration"
                | "generator_function_declaration"
                | "interface_declaration"
                | "enum_declaration"
                | "type_alias_declaration" => bind(decl),
                "lexical_declaration" | "variable_declaration" => {
                    for v in named(decl).filter(|n| n.kind() == "variable_declarator") {
                        bind(v)
                    }
                }
                _ => {}
            }
        }
        let mut out = Self::default();
        for (alias, key) in slots {
            if let Some(points) = local.get(key) {
                out.0
                    .entry(alias.to_string())
                    .and_modify(|v| *v = None)
                    .or_insert_with(|| points.as_ref().map(|v| v.positions.clone()));
            }
        }
        out
    }

    pub(crate) fn select<'a>(
        &self,
        clause: &Clause,
        nodes: &[&'a CodeNode],
    ) -> Vec<(&'a CodeNode, &'static str)> {
        let mut selected: HashMap<Point, (bool, bool)> = HashMap::new();
        for (key, spots) in &self.0 {
            let Some(spots) = spots else { continue };
            let explicit = clause.names.get(key).copied();
            let Some(ty) = explicit.or(clause.namespace) else {
                continue;
            };
            for pos in spots {
                let flags = (explicit.is_none(), ty);
                selected
                    .entry(*pos)
                    .and_modify(|old| *old = (*old).min(flags))
                    .or_insert(flags);
            }
        }
        nodes
            .iter()
            .copied()
            .filter_map(|node| {
                if !matches!(
                    node.kind,
                    NodeKind::Function
                        | NodeKind::Variable
                        | NodeKind::TypeAlias
                        | NodeKind::Enum
                        | NodeKind::Interface
                        | NodeKind::Class
                        | NodeKind::Method
                ) {
                    return None;
                }
                // An imported owner cannot expose its lexical #names.
                // Preserve ordinary member evidence and the class itself.
                if node.kind == NodeKind::Method && node.name.starts_with('#') {
                    return None;
                }
                let (ns, ty) = selected.get(&(node.start_line, node.start_column))?;
                let resolution = match (ns, ty, node.kind == NodeKind::Method) {
                    (true, true, true) => "es_type_namespace_imported_owner",
                    (true, false, true) => "es_namespace_imported_owner",
                    (false, true, true) => "es_type_imported_owner",
                    (false, false, true) => "es_imported_owner",
                    (true, true, false) => "es_type_namespace_import",
                    (true, false, false) => "es_namespace_import",
                    (false, true, false) => "es_type_import",
                    (false, false, false) => "es_import",
                };
                Some((node, resolution))
            })
            .collect()
    }
}
