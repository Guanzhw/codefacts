//! On-demand review of Rust trait-method candidates. Work on bounded indexed
//! bodies in the same read transaction as impact. Never modify graph bindings.
use super::CodeFacts;
use crate::error::Result;
use crate::graph::store::detect_is_test_node;
use crate::indexer::CodeParser;
use crate::types::{CodeEdge, CodeNode, Language, NodeKind};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

mod assertions;

const CALLS: usize = 64;
const PRODUCERS: usize = 12;
const DISPLAY: usize = 8;
const MAX_METHODS: usize = 16;

/// Owned by a single repository service. Store only the review supplement,
/// never a query result, source freshness decision, or provider output.
#[derive(Debug, Default)]
pub(super) struct Hints {
    generation: Option<i64>,
    methods: HashMap<String, (Vec<Value>, bool)>,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
enum Origin {
    Associated(String),
    Adapter(String, String, String),
    FreeAdapter(String, String),
}

fn field<'s>(node: Node<'_>, name: &str, bytes: &'s [u8]) -> Option<&'s str> {
    node.child_by_field_name(name)?.utf8_text(bytes).ok()
}

// Do not strip paths, references, wrappers, or aliases to force a match.
fn nominal(s: &str) -> Option<&str> {
    let head = s.split('<').next()?.trim();
    (head.len() <= 100
        && head.starts_with(char::is_uppercase)
        && head.chars().all(|c| c.is_alphanumeric() || c == '_'))
    .then_some(head)
}

fn parse(node: &CodeNode) -> Option<tree_sitter::Tree> {
    let src = node.body.as_deref()?;
    if src.ends_with("...") {
        return None;
    }
    let tree = CodeParser::new().parse(src, Language::Rust).ok()?;
    (!tree.root_node().has_error()).then_some(tree)
}

fn function<'t>(tree: &'t tree_sitter::Tree, node: &CodeNode) -> Option<Node<'t>> {
    let item = tree
        .root_node()
        .named_children(&mut tree.root_node().walk())
        .find(|n| n.kind() == "function_item")?;
    let bytes = node.body.as_deref()?.as_bytes();
    (field(item, "name", bytes)? == node.name
        && item.end_position().row - item.start_position().row
            == node.end_line.checked_sub(node.start_line)? as usize)
        .then_some(item)
}

// The stored body may start with test attributes, joined with newlines.
// Anchor positions at the function token, not the start of that prefix.
fn expression<'t>(func: Node<'t>, caller: &CodeNode, call: &CodeEdge) -> Option<Node<'t>> {
    let src = caller.body.as_deref()?;
    let meta = call.metadata.as_ref()?;
    if meta.get("call_form")? != "member" || call.file_path != caller.file_path {
        return None;
    }
    let (line, col) = meta.get("call_position")?.split_once(':')?;
    if line.parse::<u32>().ok()? != call.line {
        return None;
    }
    let rel = call.line.checked_sub(caller.start_line)?;
    // Indentation before the first token is not part of the indexed body.
    // On that line the original UTF-16 prefix is unknown.
    if rel == 0 && caller.start_column != 0 {
        return None;
    }
    let row = func.start_position().row + rel as usize;
    let mut units = col.parse::<usize>().ok()?;
    let mut byte = 0;
    for c in src.split('\n').nth(row)?.chars() {
        if units == 0 {
            break;
        }
        units = units.checked_sub(c.len_utf16())?;
        byte += c.len_utf8();
    }
    let pos = tree_sitter::Point::new(row, byte);
    let name = func.named_descendant_for_point_range(pos, pos)?;
    if units != 0
        || name.start_position() != pos
        || name.kind() != "field_identifier"
        || name.utf8_text(src.as_bytes()).ok()? != call.target_name.as_deref()?
    {
        return None;
    }
    let field = name.parent()?.child_by_field_name("value")?;
    Some(field)
}

fn local_initializer<'t>(
    func: Node<'t>,
    receiver: Node<'t>,
    bytes: &[u8],
    assertion: bool,
) -> Option<Node<'t>> {
    let body = func.child_by_field_name("body")?;
    if receiver.kind() != "identifier" {
        return None;
    }
    let var = receiver.utf8_text(bytes).ok()?;
    if var.starts_with("r#")
        || body.named_children(&mut body.walk()).any(|n| {
            matches!(
                n.kind(),
                "use_declaration"
                    | "type_item"
                    | "mod_item"
                    | "struct_item"
                    | "enum_item"
                    | "union_item"
                    | "trait_item"
                    | "impl_item"
            )
        })
    {
        return None;
    }
    // For an assertion operand the receiver is a direct local in the
    // function block. The latest completed plain let ends the earlier
    // binding's lifetime. Never fall back past an unsupported initializer.
    let mut cursor = body.walk();
    let mut bindings = body.named_children(&mut cursor).filter(|q| {
        q.kind() == "let_declaration"
            && q.end_byte() <= receiver.start_byte()
            && field(*q, "pattern", bytes) == Some(var)
    });
    let binding = if assertion {
        bindings.last()
    } else {
        bindings.next()
    }?;
    if binding.child_by_field_name("type").is_some()
        || binding
            .prev_named_sibling()
            .is_some_and(|n| n.kind() == "attribute_item")
    {
        return None;
    }
    // Earlier uses as a method receiver are OK. A shadow, re-assignment,
    // destructure, or a macro introducing bindings invalidates this hint.
    let mut stack = vec![func];
    while let Some(n) = stack.pop() {
        if n == binding || n.start_byte() >= receiver.start_byte() {
            continue;
        }
        match n.kind() {
            "macro_invocation" | "use_declaration" | "type_item" | "mod_item" | "struct_item"
            | "enum_item" | "type_parameter" => return None,
            "identifier" | "shorthand_field_identifier"
                if n.utf8_text(bytes).ok()?.trim_start_matches("r#") == var =>
            {
                let parent = n.parent()?;
                if assertion
                    && (n.end_byte() <= binding.start_byte() || assertions::call_borrow(n, body))
                {
                    continue;
                }
                if parent.kind() != "field_expression" || parent.child_by_field_name("value")? != n
                {
                    return None;
                }
            }
            _ => {}
        }
        stack.extend(n.named_children(&mut n.walk()));
    }
    binding.child_by_field_name("value")
}

fn origin(func: Node<'_>, receiver: Node<'_>, bytes: &[u8], ty: &str) -> Option<(Origin, usize)> {
    let body = func.child_by_field_name("body")?;
    let mut p = receiver;
    while p != body {
        if matches!(
            p.kind(),
            "closure_expression" | "async_block" | "function_item" | "match_arm" | "block"
        ) {
            return None;
        }
        p = p.parent()?;
    }
    let expr = if receiver.kind() == "identifier" {
        local_initializer(func, receiver, bytes, false)?
    } else {
        receiver
    };
    if expr.kind() != "call_expression" {
        return None;
    }
    let producer = expr.child_by_field_name("function")?;
    let origin = match producer.kind() {
        "scoped_identifier" if field(producer, "path", bytes)? == ty => {
            Some(Origin::Associated(field(producer, "name", bytes)?.into()))
        }
        "field_expression" => {
            let mut value = producer.child_by_field_name("value")?;
            if value.kind() == "parenthesized_expression" {
                value = value.named_child(0)?;
            }
            if value.kind() == "reference_expression" {
                value = value.child_by_field_name("value")?;
            }
            let init = local_initializer(func, value, bytes, false)?;
            if init.kind() != "call_expression" {
                return None;
            }
            let factory = init.child_by_field_name("function")?;
            if factory.kind() != "scoped_identifier" {
                return None;
            }
            let base = field(factory, "path", bytes)?;
            if nominal(base) != Some(base) {
                return None;
            }
            Some(Origin::Adapter(
                field(producer, "field", bytes)?.into(),
                base.into(),
                field(factory, "name", bytes)?.into(),
            ))
        }
        _ => None,
    }?;
    Some((
        origin,
        producer.start_position().row - func.start_position().row,
    ))
}

// A repeated nominal name can be reviewed only inside one file's outer
// module. A path match alone is insufficient (inline modules share files).
type Roots = HashSet<(u32, u32, &'static str)>;
fn outer_items(src: &[u8], ty: &str) -> Option<Roots> {
    let source = std::str::from_utf8(src).ok()?;
    let tree = CodeParser::new().parse(source, Language::Rust).ok()?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let mut items = Roots::new();
    for item in root.named_children(&mut root.walk()) {
        let kind = match item.kind() {
            "struct_item" | "enum_item" if field(item, "name", src) == Some(ty) => "type",
            "impl_item" if nominal(field(item, "type", src)?) == Some(ty) => "impl",
            "function_item" => "fn",
            "use_declaration" => {
                let decl = item.utf8_text(src).ok()?;
                if decl.contains('*')
                    || decl
                        .split(|c: char| !c.is_alphanumeric() && c != '_')
                        .any(|word| word == ty)
                {
                    return None;
                }
                continue;
            }
            "type_item" | "mod_item" | "union_item" | "trait_item"
                if field(item, "name", src) == Some(ty) =>
            {
                return None
            }
            _ => continue,
        };
        if kind != "fn" {
            let mut prev = item.prev_named_sibling();
            while let Some(attr) = prev {
                match attr.kind() {
                    "attribute_item" => return None,
                    "line_comment" | "block_comment" => prev = attr.prev_named_sibling(),
                    _ => break,
                }
            }
        }
        let pos = item.start_position();
        items.insert((pos.row as u32 + 1, pos.column as u32, kind));
    }
    Some(items)
}

impl CodeFacts {
    fn outer_rust_items(&self, path: &str, ty: &str) -> Result<Option<Roots>> {
        Ok(self
            .review_source(path)?
            .and_then(|data| outer_items(&data, ty)))
    }

    fn rust_producer(
        &self,
        origin: &Origin,
        ty: &str,
        contract: &str,
        same: &[CodeNode],
        scope: Option<(&str, &Roots)>,
    ) -> Result<Option<String>> {
        let adapter = !matches!(origin, Origin::Associated(_));
        let mut base_proof = String::new();
        let name = match origin {
            Origin::Associated(n) => n,
            Origin::Adapter(n, ..) | Origin::FreeAdapter(n, _) => {
                let (base, proof) = match origin {
                    Origin::Adapter(_, base, init) => {
                        if self
                            .rust_producer(
                                &Origin::Associated(init.clone()),
                                base,
                                contract,
                                same,
                                None,
                            )?
                            .is_none()
                        {
                            return Ok(None);
                        }
                        (base.clone(), format!("{base}::{init}"))
                    }
                    Origin::FreeAdapter(_, factory) => {
                        let Some(pair) = self.free_factory(factory)? else {
                            return Ok(None);
                        };
                        pair
                    }
                    _ => unreachable!(),
                };
                base_proof = proof;
                let Some(types) = self.store.rust_review_nodes(&base)? else {
                    return Ok(None);
                };
                if !matches!(types.as_slice(), [t] if matches!(t.kind,NodeKind::Struct|NodeKind::Enum))
                {
                    return Ok(None);
                }
                let mut owners = same
                    .iter()
                    .filter_map(|m| m.rust_impl.as_ref())
                    .filter(|o| nominal(&o.receiver) == Some(base.as_str()));
                if owners.next().and_then(|o| o.trait_name.as_deref()) != Some(contract)
                    || owners.next().is_some()
                {
                    return Ok(None);
                }
                n
            }
        };
        if name.len() > 100 {
            return Ok(None);
        }
        let Some(defs) = self.store.rust_review_nodes(name)? else {
            return Ok(None);
        };
        let contract_node = if adapter {
            let Some(nodes) = self.store.rust_review_nodes(contract)? else {
                return Ok(None);
            };
            let mut it = nodes.into_iter().filter(|n| n.kind == NodeKind::Interface);
            let Some(single) = it.next() else {
                return Ok(None);
            };
            if it.next().is_some() {
                return Ok(None);
            }
            Some(single)
        } else {
            None
        };
        let mut anchors = Vec::new();
        for f in &defs {
            if let Some((path, items)) = scope {
                if f.file_path != path {
                    continue;
                }
                if let Some(owner) = &f.rust_impl {
                    if nominal(&owner.receiver) == Some(ty)
                        && !items.contains(&(owner.start_line, owner.start_column, "impl"))
                    {
                        return Ok(None);
                    }
                }
            }
            if let Some(tr) = &contract_node {
                // Only a default method in the indexed trait can supply the
                // adapter return. An inherent method with the same name could
                // win lookup, so a competing method prevents this suggestion.
                if f.kind == NodeKind::Method {
                    return Ok(None);
                }
                if f.file_path != tr.file_path
                    || f.start_line < tr.start_line
                    || f.end_line > tr.end_line
                {
                    continue;
                }
            } else if f.rust_impl.as_ref().and_then(|o| nominal(&o.receiver)) != Some(ty) {
                continue;
            }
            let Some(tree) = parse(f) else {
                return Ok(None);
            };
            let Some(item) = function(&tree, f) else {
                return Ok(None);
            };
            let src = f.body.as_deref().unwrap().as_bytes();
            let Some(params) = item.child_by_field_name("parameters") else {
                return Ok(None);
            };
            let has_self = params
                .named_child(0)
                .is_some_and(|n| n.kind() == "self_parameter");
            let Some(ret) = field(item, "return_type", src) else {
                return Ok(None);
            };
            if adapter != has_self || !(nominal(ret) == Some(ty) || (!adapter && ret == "Self")) {
                return Ok(None);
            }
            if adapter
                && !ret.split_once('<').is_some_and(|(_, args)| {
                    args.split([',', '>'])
                        .next()
                        .is_some_and(|arg| arg.trim() == "Self")
                })
            {
                return Ok(None);
            }
            anchors.push(format!("{}:{}", f.file_path, f.start_line));
        }
        if anchors.is_empty() {
            return Ok(None);
        }
        let symbol = match origin {
            Origin::Adapter(..) | Origin::FreeAdapter(..) => {
                format!("{base_proof} via {contract}::{name}")
            }
            Origin::Associated(_) => format!("{ty}::{name}"),
        };
        // Show the complete set of compatible declarations, never choose an overload.
        let choices = anchors.join(" or ");
        if choices.len() > 384 {
            return Ok(None);
        }
        Ok(Some(format!("{symbol} -> {ty} @ {choices}")))
    }

    pub(super) fn rust_review(
        &self,
        node: &CodeNode,
        sites: &mut Vec<Value>,
        limit: usize,
        generation: i64,
    ) -> Result<bool> {
        let mut hints = self.rust_hints.borrow_mut();
        if hints.generation != Some(generation) {
            hints.methods.clear();
            hints.generation = Some(generation);
        }
        if !hints.methods.contains_key(&node.id) {
            let mut supplement = Vec::new();
            let mut clipped = self.cargo_hints(node, &mut supplement)?;
            clipped |= self.collect_rust_hints(node, &mut supplement)?;
            clipped |= self.assertion_hints(node, &mut supplement)?;
            if hints.methods.len() >= MAX_METHODS {
                hints.methods.clear();
            }
            hints.methods.insert(node.id.clone(), (supplement, clipped));
        }
        let (rows, clipped) = &hints.methods[&node.id];
        let available = limit.saturating_sub(sites.len());
        sites.extend(rows.iter().take(available).cloned());
        Ok(*clipped || rows.len() > available)
    }

    /// A singleton Cargo candidate can still depend on cfg, import lookup
    /// or type arguments. Publish the source position and the exact veto, but
    /// do not add edges or mark tests as affected.
    fn cargo_hints(&self, node: &CodeNode, sites: &mut Vec<Value>) -> Result<bool> {
        if node
            .rust_impl
            .as_ref()
            .is_none_or(|i| i.trait_name.is_some())
        {
            return Ok(false);
        }
        let edges = self.store.candidate_calls_by_reason(
            std::slice::from_ref(&node.id),
            DISPLAY + 1,
            Some("rust_cargo_condition"),
        )?;
        for e in edges.iter().take(DISPLAY) {
            let Some(meta) = e.metadata.as_ref() else {
                continue;
            };
            let (Some(owner), Some(position)) =
                (meta.get("rust_qualifier"), meta.get("call_position"))
            else {
                continue;
            };
            let Some(caller) = self.store.get_node(&e.source)?.filter(|c| {
                c.file_path == e.file_path && (c.start_line..=c.end_line).contains(&e.line)
            }) else {
                continue;
            };
            let mut verify = vec![];
            for (key, needed) in [
                ("rust_guarded_item", "active cfg and module declarations"),
                ("rust_generic_item", "applicable type arguments and bounds"),
                ("rust_prior_macro", "earlier macro expansions"),
                ("rust_macro_namespace", "crate macro namespace"),
                ("rust_glob", "glob import and local shadowing"),
            ] {
                if meta.contains_key(key) {
                    verify.push(needed)
                }
            }
            if verify.is_empty() {
                verify.push("module visibility and build conditions")
            }
            let mut ev = self.edge_evidence(e)?;
            ev.confidence = "conditional".into();
            let path = meta.get("rust_package_use").map_or_else(
                || format!("{owner}::{}", node.name),
                |pkg| format!("{pkg}::{owner}::{}", node.name),
            );
            sites.push(json!({"evidence":ev,"call_position":position,"match_kind":"rust_cargo_path","verify":verify,
                "receiver_binding":path,"caller":{"id":caller.id,"name":caller.name,"start_line":caller.start_line},
                "test_associated":detect_is_test_node(&caller)}));
        }
        Ok(edges.len() > DISPLAY)
    }

    fn collect_rust_hints(&self, node: &CodeNode, sites: &mut Vec<Value>) -> Result<bool> {
        let Some(owner) = node.rust_impl.as_ref() else {
            return Ok(false);
        };
        let Some(ty) = nominal(&owner.receiver) else {
            return Ok(false);
        };
        let Some(contract) = owner.trait_name.as_deref().and_then(nominal) else {
            return Ok(false);
        };
        let calls = self
            .store
            .candidate_calls(std::slice::from_ref(&node.id), CALLS + 1)?;
        if calls.is_empty() {
            return Ok(false);
        }
        // Distinct crates or modules can repeat the same short type name.
        let Some(types) = self.store.rust_review_nodes(ty)? else {
            return Ok(true);
        };
        let scope = if types.len() > 1 {
            let mut local = types.iter().filter(|t| t.file_path == node.file_path);
            let Some(only) = local.next() else {
                return Ok(false);
            };
            if local.next().is_some() || !matches!(only.kind, NodeKind::Struct | NodeKind::Enum) {
                return Ok(false);
            }
            let Some(items) = self.outer_rust_items(&node.file_path, ty)? else {
                return Ok(false);
            };
            if !items.contains(&(only.start_line, only.start_column, "type"))
                || !items.contains(&(owner.start_line, owner.start_column, "impl"))
            {
                return Ok(false);
            }
            Some(items)
        } else if matches!(types.as_slice(), [t] if matches!(t.kind,NodeKind::Struct|NodeKind::Enum))
        {
            None
        } else {
            return Ok(false);
        };
        let Some(same) = self.store.rust_review_nodes(&node.name)? else {
            return Ok(true);
        };
        if same
            .iter()
            .filter(|m| scope.is_none() || m.file_path == node.file_path)
            .filter(|m| m.rust_impl.as_ref().and_then(|o| nominal(&o.receiver)) == Some(ty))
            .count()
            != 1
        {
            return Ok(false);
        }
        let mut truncated = calls.len() > CALLS;
        let calls = &calls[..calls.len().min(CALLS)];
        let ids = calls.iter().map(|c| c.source.clone()).collect::<Vec<_>>();
        let callers = self.store.get_nodes_by_ids(&ids)?;
        let mut cache = HashMap::new();
        let mut bodies = HashMap::new();
        let mut seen = HashSet::new();
        for call in calls {
            let Some(caller) = callers.iter().find(|n| {
                n.id == call.source
                    && n.language == Language::Rust
                    && matches!(n.kind, NodeKind::Method | NodeKind::Function)
            }) else {
                continue;
            };
            let Some(tree) = bodies.entry(&caller.id).or_insert_with(|| parse(caller)) else {
                continue;
            };
            let Some(func) = function(tree, caller) else {
                continue;
            };
            let Some(value) = expression(func, caller, call) else {
                continue;
            };
            let Some((origin, initializer)) =
                origin(func, value, caller.body.as_deref().unwrap().as_bytes(), ty)
            else {
                continue;
            };
            if let Some(items) = &scope {
                if !matches!(origin, Origin::Associated(_))
                    || caller.file_path != node.file_path
                    || !items.contains(&(caller.start_line, caller.start_column, "fn"))
                {
                    continue;
                }
            }
            if !cache.contains_key(&origin) {
                if cache.len() >= PRODUCERS {
                    truncated = true;
                    continue;
                }
                cache.insert(
                    origin.clone(),
                    self.rust_producer(
                        &origin,
                        ty,
                        contract,
                        &same,
                        scope.as_ref().map(|items| (node.file_path.as_str(), items)),
                    )?,
                );
            }
            let Some(proof) = &cache[&origin] else {
                continue;
            };
            let pos = &call.metadata.as_ref().unwrap()["call_position"];
            if !seen.insert((&call.file_path, pos)) {
                continue;
            }
            if sites.len() >= DISPLAY {
                truncated = true;
                break;
            }
            let mut ev = self.edge_evidence(call)?;
            ev.confidence = "conditional".into();
            let binding_line = caller.start_line + initializer as u32;
            sites.push(json!({
                "evidence":ev,"call_position":pos,"match_kind":"rust_receiver",
                "receiver_binding":proof, "receiver_line":binding_line,
                "caller":{"id":caller.id,"name":caller.name,"start_line":caller.start_line},
                "test_associated":detect_is_test_node(caller)
            }));
        }
        Ok(truncated)
    }
}
