//! Bounded static dependency impact with shortest source-backed witnesses.

mod file_pages;
pub(super) mod semantic_pages;
mod sibling_pages;
mod static_pages;

use std::collections::{HashSet, VecDeque};

use serde_json::{json, Value};

use super::{bounded_limit, CodeFacts, RustImplProjection, SymbolResolution};
use crate::error::{CodeFactsError, Result};
use crate::graph::store::{detect_is_test_node, ImpactFileSnapshot};
use crate::types::{CodeEdge, CodeNode, EdgeKind, NodeKind};

pub(crate) const TRAVERSAL_NOTE: &str = "Impact follows stored confirmed static dependencies in reverse and container membership forward, counting every transition as one hop. Imports can reach indexed file snapshots; file anchors continue over stored Imports edges and file-to-symbol membership is not inferred. Heuristic and unresolved bindings are excluded; extraction gaps and runtime dispatch can omit dependencies. Tests are reachable test-associated symbols, not a runnable-test list.";
pub(crate) const REFERENCE_NOTE: &str = "Static sites are extra calls. Semantic sites match a Python call token or only a line elsewhere. Caller identifies the enclosing function or method. Heuristic sites lack a provider match. Runtime dispatch and test coverage remain unknown.";
pub(crate) const METHOD_CALLS_NOTE: &str = "Each target_id identifies a method in matches. A definition may have multiple implementations. No runtime dispatch is inferred. No selection, traversal or test inference. Missing sites do not exclude callers.";
pub(crate) const DEFINITION_NOTE: &str = "Static sites are additional calls. Each semantic token returned one definition. Implementation lookups count locations returned by the provider. Dispatch can vary, even with one result. No runtime or coverage guarantee.";

pub(crate) const CONSTRUCTED_CHECK: &str = "Check the indicated assignment or construction, import and actual receiver. Verify that the shown body runs and that no subclass or runtime replacement overrides the method. No graph or test expansion.";
pub(crate) const CONSTRUCTED_NOTE: &str = "receiver_line locates a class, import, assignment or inline constructor in the caller file. A constructor is conditional on normal lookup and successful initialization. Coverage is unknown.";
pub(crate) const PYTHON_CHECK: &str = "Conditional Python sites assume the shown imports, class and assignment hold, with no subclass, instance or dynamic override. Verify runtime dispatch. No graph or test expansion.";
pub(crate) const PYTHON_NOTE: &str = "receiver_line locates the class, base import or field assignment in the caller file. Only direct syntax in selected files was checked. Coverage is unknown.";

const DEFAULT_DEPTH: usize = 3;
const MAX_DEPTH: usize = 10;
const EDGE_WORK_LIMIT: usize = 5_000;

pub(super) fn same_method_language(a: &str, b: &str) -> bool {
    let script = |s: &str| matches!(s, "javascript" | "typescript" | "tsx" | "jsx");
    a == b || script(a) && script(b)
}

// Only decorate a returned call position. Keep the stored syntax out of
// reachability, caller identity, test classification and test selection.
fn test_context(edge: &CodeEdge, row: &mut Value) {
    let Some(meta) = &edge.metadata else { return };
    if let (Some(syntax), Some(line), Some(title)) = (
        meta.get("ts_test_syntax"),
        meta.get("ts_test_line").and_then(|v| v.parse::<u32>().ok()),
        meta.get("ts_test_title"),
    ) {
        row["test_context"] = json!({"syntax":syntax,"line":line,"title":title});
    }
}

#[derive(Debug)]
pub struct ImpactOptions<'a> {
    pub symbol: &'a str,
    pub file_path: Option<&'a str>,
    pub max_depth: Option<usize>,
    pub limit: Option<usize>,
}

#[derive(Clone)]
enum ImpactEndpoint {
    Symbol(CodeNode),
    File(ImpactFileSnapshot),
}

impl ImpactEndpoint {
    fn id(&self) -> &str {
        match self {
            Self::Symbol(node) => &node.id,
            Self::File(snapshot) => &snapshot.id,
        }
    }

    fn include_members(&self) -> bool {
        matches!(self, Self::Symbol(node) if matches!(node.kind,
            NodeKind::Class | NodeKind::Struct | NodeKind::Interface | NodeKind::Trait
                | NodeKind::Module | NodeKind::Namespace | NodeKind::Enum))
    }

    fn is_test(&self) -> bool {
        matches!(self, Self::Symbol(node) if detect_is_test_node(node))
    }
}

// Standard references use the Python called token or a line intersection.
// Definition-checked JS/TS sites below always require the exact token.
fn review_lines<'a>(
    calls: &'a [CodeEdge],
    locations: &'a Value,
) -> impl Iterator<Item = (&'a CodeEdge, Option<&'a Value>)> {
    review_matches(calls, locations, false)
}

fn review_matches<'a>(
    calls: impl IntoIterator<Item = &'a CodeEdge>,
    locations: &'a Value,
    checked: bool,
) -> impl Iterator<Item = (&'a CodeEdge, Option<&'a Value>)> {
    let mut matches = std::collections::HashMap::new();
    for location in locations.as_array().into_iter().flatten() {
        let e = &location["evidence"];
        let Some((path, line)) = e["file_path"].as_str().zip(e["start_line"].as_u64()) else {
            continue;
        };
        let columns = if checked || path.ends_with(".py") {
            let Some(range) = location["start_column"]
                .as_u64()
                .zip(location["end_column"].as_u64())
            else {
                continue;
            };
            if e["end_line"] != line {
                continue;
            }
            Some(range)
        } else {
            None
        };
        matches.entry((path, line, columns)).or_insert(location);
    }

    let mut seen = HashSet::new();
    let mut supported = Vec::new();
    let mut weak = Vec::new();
    for call in calls {
        let path = call.file_path.as_str();
        let (line, columns) = if checked || path.ends_with(".py") {
            let Some((line, col)) = call
                .metadata
                .as_ref()
                .and_then(|m| m.get("call_position"))
                .and_then(|s| s.split_once(':'))
                .and_then(|(l, c)| l.parse::<u64>().ok().zip(c.parse::<u64>().ok()))
            else {
                continue;
            };
            let Some(end) = call
                .target_name
                .as_ref()
                .and_then(|name| col.checked_add(name.encode_utf16().count() as u64))
            else {
                continue;
            };
            (line, Some((col, end)))
        } else {
            (u64::from(call.line), None)
        };
        // Consume each token once, including across overload siblings.
        // Keep separate exact matches on one line.
        if let Some(site) = matches.remove(&(path, line, columns)) {
            seen.insert((path, line));
            supported.push((call, Some(site)));
        } else if call.metadata.as_ref().is_some_and(|m| {
            m.get("resolution").map(String::as_str) == Some("unresolved_receiver")
                && m.get("candidate_count").map(String::as_str) == Some("1")
        }) {
            weak.push((call, line));
        }
    }
    // Suppress guesses on corroborated lines and on pages with no matches.
    if !checked && !supported.is_empty() {
        for (call, line) in weak {
            if seen.insert((call.file_path.as_str(), line)) {
                supported.push((call, None));
            }
        }
    }
    supported.into_iter()
}

#[derive(Default)]
struct DirectSites {
    repeated: Vec<CodeEdge>,
    overflow: Vec<CodeEdge>,
    witnesses: Vec<(String, u32)>,
}

fn constructor_seed(node: &CodeNode) -> bool {
    (node.kind == NodeKind::Class || (node.kind == NodeKind::Method && node.name == "constructor"))
        && matches!(
            node.language,
            crate::types::Language::JavaScript
                | crate::types::Language::TypeScript
                | crate::types::Language::Tsx
        )
}

impl DirectSites {
    // A single Go test can contain most of the repeated calls on a
    // page. Keep an example from each unseen file, then new callers
    // and lines outside *_test.go. The path is a presentation hint
    // only. Emit the selected tokens in the original graph order.
    fn go_lines(&self, limit: usize, overflow: usize) -> Vec<bool> {
        let mut files = HashSet::new();
        let mut lines = HashSet::new();
        for (path, line) in &self.witnesses {
            files.insert(path.as_str());
            lines.insert((path.as_str(), *line));
        }
        let mut callers = HashSet::new();
        let mut buckets: [Vec<usize>; 5] = Default::default();
        for (idx, edge) in self.repeated.iter().enumerate() {
            let path = edge.file_path.as_str();
            if !lines.insert((path, edge.line)) {
                continue;
            }
            let caller = idx >= overflow && callers.insert(edge.source.as_str());
            let priority = if files.insert(path) {
                0
            } else if !path.ends_with("_test.go") {
                if caller {
                    1
                } else {
                    2
                }
            } else if caller {
                3
            } else {
                4
            };
            if buckets[priority].len() < limit {
                buckets[priority].push(idx);
            }
        }
        let mut keep = vec![false; self.repeated.len()];
        for i in buckets.into_iter().flatten().take(limit) {
            keep[i] = true;
        }
        keep
    }

    // A long expression can call the same method repeatedly. On a clipped
    // page, prefer one exact token per fresh source line, then fill any
    // remaining slots with repeats. Preserve the original order of the
    // selected occurrences. The extra element signals a real cutoff.
    fn select(
        mut self,
        limit: usize,
        files: std::ops::Range<usize>,
        go: bool,
    ) -> (Vec<CodeEdge>, u64) {
        let overflow = self.repeated.len();
        self.repeated.append(&mut self.overflow);
        if self.repeated.len() > limit && !self.witnesses.is_empty() {
            let fresh = if go && self.repeated.len() > overflow {
                self.go_lines(limit, overflow)
            } else {
                let mut seen: HashSet<_> = self
                    .witnesses
                    .iter()
                    .map(|(f, l)| (f.as_str(), *l))
                    .collect();
                let mut left = limit;
                self.repeated
                    .iter()
                    .map(|e| {
                        let take = left > 0 && seen.insert((e.file_path.as_str(), e.line));
                        left -= usize::from(take);
                        take
                    })
                    .collect::<Vec<_>>()
            };
            let first = fresh.iter().filter(|&&keep| keep).count();
            let mut spare = limit + 1 - first;
            let mut skip = None;
            let mut kept = Vec::with_capacity(limit + 1);
            let mut shown = 0;
            for (index, (edge, unique)) in self.repeated.into_iter().zip(fresh).enumerate() {
                if unique || spare > 1 {
                    if files.contains(&index) {
                        shown |= 1u64 << (index - files.start);
                    }
                    if !unique {
                        spare -= 1;
                    }
                    kept.push(edge);
                } else if skip.is_none() {
                    skip = Some(edge);
                }
            }
            kept.extend(skip);
            return (kept, shown);
        }
        self.repeated.truncate(limit + 1);
        let n = files.end.min(limit).saturating_sub(files.start);
        (self.repeated, (1u64 << n) - 1)
    }
}

impl CodeFacts {
    /// Find reverse static dependencies and forward container members. Every
    /// transition costs one hop and carries a deterministic shortest witness
    /// with the relationship's original direction and extraction confidence.
    pub fn impact(&self, options: ImpactOptions<'_>) -> Result<Value> {
        self.impact_with_context(options, false)
    }

    pub(crate) fn impact_with_context(
        &self,
        options: ImpactOptions<'_>,
        context: bool,
    ) -> Result<Value> {
        self.impact_page(options, context, None, None)
    }

    pub(crate) fn impact_page(
        &self,
        options: ImpactOptions<'_>,
        context: bool,
        cursor: Option<&str>,
        line: Option<u32>,
    ) -> Result<Value> {
        let max_depth = options.max_depth.unwrap_or(DEFAULT_DEPTH);
        if !(1..=MAX_DEPTH).contains(&max_depth) {
            return Err(CodeFactsError::Other(
                "'max_depth' must be an integer from 1 to 10".into(),
            ));
        }
        let freshness = self.refresh()?;
        let _read = self.store.read_scope()?;
        let owners = &RustImplProjection::default();
        let result = (|| {
            let limit = bounded_limit(options.limit);
            let query = super::DefinitionQuery {
                symbol: options.symbol,
                file_path: options.file_path,
                line,
            };
            let (definition, decorator) = match self.resolve_symbol_at(owners, query)? {
                SymbolResolution::One(_, _)
                    if cursor.is_some_and(|s| {
                        sibling_pages::is_group(s) || static_pages::is_group(s)
                    }) =>
                {
                    return Ok(sibling_pages::stale(&freshness))
                }
                SymbolResolution::One(node, decorator) => (node, decorator),
                SymbolResolution::NotFound if cursor.is_some() => {
                    return Ok(
                        json!({"freshness":freshness,"status":"stale_cursor","message":"The selected definition is no longer unique. Restart impact without a cursor."}),
                    )
                }
                SymbolResolution::NotFound => {
                    return Ok(json!({
                        "freshness": freshness,
                        "status": "not_found",
                        "symbol": options.symbol,
                        "message": "No indexed symbol matches this identifier.",
                    }));
                }
                SymbolResolution::Ambiguous(matches) => {
                    let mut reply = json!({
                        "freshness": freshness,
                        "status": "ambiguous",
                        "symbol": options.symbol,
                        "matches": matches,
                        "message": super::ambiguity_hint(&matches),
                    });
                    // A name-only question does not select a declaration.
                    // Keep the default cheap. When the caller asks for context,
                    // a bounded group can share one site budget. On a partial
                    // script index, only rechecked definitions may appear.
                    let by_name = options.file_path.is_none();
                    if !by_name || context {
                        if let Some(calls) =
                            self.ambiguous_static_calls(&matches, limit, &freshness, query, cursor)?
                        {
                            reply["direct_calls"] = calls;
                        } else if match cursor {
                            None => matches!(freshness.status, "fresh" | "partial"),
                            Some(raw) => {
                                sibling_pages::is_group(raw)
                                    && line.is_none()
                                    && freshness.status == "fresh"
                            }
                        } {
                            self.ambiguous_method_sites(
                                &matches, limit, &freshness, &mut reply, cursor, query,
                            )?;
                        }
                        if cursor.is_none() && !by_name {
                            self.ambiguous_rust_tests(&matches, limit, &freshness, &mut reply)?;
                        }
                    }
                    if cursor.is_some() && reply.get("direct_calls").is_none() {
                        return Ok(sibling_pages::stale(&freshness));
                    }
                    if context && freshness.status == "fresh" {
                        if let Some(ctx) = self.sibling_context(
                            &matches,
                            &reply,
                            limit,
                            freshness.generation,
                            by_name,
                        )? {
                            reply["receiver_context"] = ctx;
                        }
                    }
                    return Ok(reply);
                }
            };

            if let Some(c) = cursor {
                if c.len() == file_pages::CURSOR_LEN {
                    return self.more_file_calls(owners, &definition, &freshness, limit, c);
                }
                return self.more_review(owners, &definition, &freshness, limit, c);
            }
            let mut queue = VecDeque::from([(
                ImpactEndpoint::Symbol(definition.clone()),
                0,
                super::go_scope::Scope::default(),
            )]);
            let mut skipped_builds = 0usize;
            let mut visited = HashSet::from([definition.id.clone()]);
            let mut extra = DirectSites::default();
            // The seed starts in visited and is not itself a caller witness.
            // Only attach more lines to a direct call already in affected.
            let mut direct_callers = HashSet::new();
            let mut import_slots = 0;
            // Precise Go and JS/TS method tokens beyond the first page or inside
            // the seed are useful without a new node. Keep them after the
            // existing witnesses and file calls. Never enqueue them.
            let class = definition.kind == NodeKind::Class && constructor_seed(&definition);
            let method = definition.kind == NodeKind::Method
                && matches!(
                    definition.language,
                    crate::types::Language::Go
                        | crate::types::Language::TypeScript
                        | crate::types::Language::Tsx
                        | crate::types::Language::JavaScript
                );
            let mut affected = Vec::new();
            let mut tests = Vec::new();
            let mut edges_examined = 0;
            let mut depth_limit_reached = false;
            let mut node_limit_reached = false;
            let mut edge_limit_reached = false;

            'traversal: while let Some((current, distance, condition)) = queue.pop_front() {
                let remaining = EDGE_WORK_LIMIT - edges_examined;
                if distance == max_depth {
                    let (count, deeper, more) = self.store.impact_frontier(
                        current.id(),
                        current.include_members(),
                        remaining,
                        |id| !visited.contains(id),
                    )?;
                    edges_examined += count;
                    depth_limit_reached |= deeper;
                    if more {
                        edge_limit_reached = true;
                        break;
                    }
                    continue;
                }
                let edges = self.store.get_confirmed_impact_edges(
                    current.id(),
                    current.include_members(),
                    remaining + 1,
                )?;
                let has_more_edges = edges.len() > remaining;
                for edge in edges.into_iter().take(remaining) {
                    edges_examined += 1;
                    let forward = edge.kind == EdgeKind::Contains;
                    let next_id = if forward { &edge.target } else { &edge.source };
                    let Some(next_condition) = condition.step(&edge) else {
                        skipped_builds += 1;
                        continue;
                    };
                    let positioned_call = (method || class)
                        && distance == 0
                        && edge.kind == EdgeKind::Calls
                        && edge.metadata.as_ref().is_some_and(|m| {
                            m.contains_key("call_position")
                                && m.get("confidence").is_none_or(|c| c == "static")
                        });
                    if visited.contains(next_id) {
                        // Keep additional direct occurrences without changing
                        // the canonical shortest witness or queue membership.
                        if distance == 0
                            && edge.kind == EdgeKind::Calls
                            && direct_callers.contains(next_id)
                            && (method || extra.repeated.len() <= limit)
                        {
                            extra.repeated.push(edge);
                        } else if class && positioned_call {
                            // A "contains" or type reference witness may have
                            // visited this caller before the actual new token.
                            extra.repeated.push(edge);
                        } else if positioned_call && next_id == &definition.id {
                            extra.overflow.push(edge);
                        }
                        continue;
                    }
                    // Filling the last output slot alone is not truncation. Only
                    // an additional distinct reachable symbol proves a cutoff.
                    if affected.len() == limit {
                        node_limit_reached = true;
                        // The direct caller may fall beyond a page filled
                        // with imports. Retain its call site in the separate
                        // bounded review, without expanding the graph or
                        // displacing an existing shortest witness.
                        if distance == 0 && import_slots > 0 && extra.repeated.len() <= limit {
                            if edge.kind == EdgeKind::Calls {
                                extra.repeated.push(edge);
                                import_slots -= 1;
                            }
                            continue;
                        }
                        // Only scan the direct edges already loaded under
                        // the shared work limit. No graph expansion here.
                        if (method || class) && distance == 0 {
                            if positioned_call {
                                extra.overflow.push(edge);
                            }
                            continue;
                        }
                        break 'traversal;
                    }
                    let reached = self.impact_endpoint(next_id, edge.kind == EdgeKind::Imports)?;
                    let (symbol, witness) =
                        self.impact_entry_facts(owners, &edge, &current, &reached)?;
                    let mut entry = json!({
                        "distance": distance + 1,
                        "witness_direction": if forward { "forward" } else { "reverse" },
                    });
                    entry["symbol"] = symbol;
                    entry["witness"] = witness;
                    if reached.is_test() {
                        tests.push(entry.clone());
                    }
                    if distance == 0 && edge.kind == EdgeKind::Calls {
                        direct_callers.insert(next_id.clone());
                        if positioned_call {
                            extra.witnesses.push((edge.file_path, edge.line));
                        }
                    }
                    if distance == 0 && edge.kind == EdgeKind::Imports {
                        import_slots += 1;
                    }
                    affected.push(entry);
                    visited.insert(reached.id().to_string());
                    queue.push_back((reached, distance + 1, next_condition));
                }
                if node_limit_reached {
                    edge_limit_reached = has_more_edges;
                    break;
                }
                if has_more_edges {
                    edge_limit_reached = true;
                    break;
                }
            }

            let exhausted = !depth_limit_reached && !node_limit_reached && !edge_limit_reached;
            let mut result = json!({
                "freshness": freshness,
                "status": "ok",
                "definition": self.symbol_fact(owners, &definition)?,
                "relationship_kinds": ["calls", "references", "extends", "implements", "imports", "contains"],
                "scope": {
                    "reverse_dependencies": ["calls", "references", "extends", "implements", "imports"],
                    "forward_container_members": "contains",
                    "hop_cost": 1,
                    "import_file_anchors": "indexed file snapshots; no inferred file-to-symbol membership",
                },
                "max_depth": max_depth,
                "bounded_by": limit,
                "truncated": !exhausted,
                "traversal": {
                    "exhausted": exhausted,
                    "depth_limit_reached": depth_limit_reached,
                    "node_limit_reached": node_limit_reached,
                    "edge_limit_reached": edge_limit_reached,
                    "edges_examined": edges_examined,
                    "edge_work_limit": EDGE_WORK_LIMIT,
                },
                "message": TRAVERSAL_NOTE,
            });
            if skipped_builds > 0 {
                result["traversal"]["build_combinations_skipped"] = json!(skipped_builds);
                result["scope"]["go_build"] = json!(
                    "Did not join different Go build tags on one path. Check the active build."
                );
            }
            if let Some(decorator) = decorator {
                result["method_decorator"] = json!(decorator);
            }
            for scope in ["rust_closure", "rust_async_block", "rust_const_block"] {
                if affected.iter().any(|e| e["witness"]["call_scope"] == scope) {
                    result["scope"][scope]=json!("Nested Rust syntax. Impact includes its lexical owner. Check when the nested body runs separately. Path skips these calls.");
                }
            }
            if affected
                .iter()
                .any(|e| e["witness"]["call_scope"] == "go_func_literal")
            {
                result["scope"]["go_func_literal"] = json!("The witness belongs to a nested function. Impact includes its lexical owner. Check invocation separately. Path skips these calls.");
            }
            if affected
                .iter()
                .any(|e| e["witness"]["call_scope"] == "script_callback")
            {
                result["scope"]["script_callback"]=json!("A nested callback contains the call. Impact includes the lexical owner. Check invocation separately. This binding cannot extend a path.");
            }
            result["affected"] = Value::Array(affected);
            result["tests"] = Value::Array(tests);
            if definition.language == crate::types::Language::JavaScript
                && definition.kind == NodeKind::Method
                && freshness.status == "fresh"
            {
                if let Some(delegation) = self.store.delegation(&definition, limit)? {
                    result["delegation"] = delegation;
                }
            }
            let method_context = context && definition.kind == NodeKind::Method;
            if let Some(review) =
                self.direct_review(&definition, limit, extra, &freshness, method_context)?
            {
                let mut review = review;
                if review["sites"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|site| site.get("test_context").is_some()))
                {
                    if let Some(note) = review["note"].as_str() {
                        review["note"]=json!(format!("{note} test_context locates an enclosing callback by syntax only. Verify the runner and title."));
                    }
                }
                if review.get("next_cursor").is_some() {
                    result["message"]=json!("The top-level cutoff describes static traversal only. Pass review.next_cursor with the same method to continue the bounded review. Review sites do not extend the graph or select tests. Imports stop at file anchors unless another import continues the path. Runtime coverage is unknown.");
                }
                if review.get("file_cursor").is_some() {
                    result["message"]=json!("Pass review.file_cursor as cursor for more file-scoped static calls. Continue review.next_cursor independently if present. Neither extends traversal or selects tests. Coverage is unknown.");
                }
                result["review"] = review;
            }
            if context
                && definition.kind == NodeKind::Method
                && matches!(
                    definition.language,
                    crate::types::Language::Python
                        | crate::types::Language::Go
                        | crate::types::Language::Rust
                        | crate::types::Language::JavaScript
                        | crate::types::Language::Jsx
                        | crate::types::Language::TypeScript
                        | crate::types::Language::Tsx
                )
            {
                result["receiver_context"] =
                    self.receiver_context(&definition, &result, freshness.generation)?;
            }
            Ok(result)
        })();
        result.map(|value| owners.finish(value))
    }

    // Restrict sibling declarations to the same verified overload family.
    // The semantic query still targets only the selected implementation.
    fn review_targets(&self, node: &CodeNode) -> Result<Vec<String>> {
        if node.language == crate::types::Language::Python
            && matches!(node.kind, NodeKind::Method | NodeKind::Function)
        {
            let mut family = self.store.get_nodes_by_name(&node.name)?;
            family.retain(|candidate| candidate.file_path == node.file_path);
            if let Some(i) = self.python_overload_implementation(&family)? {
                if family[i].id == node.id {
                    return Ok(family.into_iter().map(|n| n.id).collect());
                }
            }
        }
        Ok(vec![node.id.clone()])
    }

    fn take_static_sites(
        &self,
        groups: &mut [std::vec::IntoIter<CodeEdge>],
        limit: usize,
        slot: &mut usize,
    ) -> Result<(Vec<Value>, bool)> {
        let mut selected = Vec::new();
        while selected.len() < limit {
            let before = selected.len();
            for _ in 0..groups.len() {
                let i = *slot % groups.len();
                *slot += 1;
                if let Some(edge) = groups[i].next() {
                    selected.push(edge);
                    if selected.len() == limit {
                        break;
                    }
                }
            }
            if before == selected.len() {
                break;
            }
        }
        let ids = selected
            .iter()
            .map(|e| e.source.clone())
            .collect::<Vec<_>>();
        let owners = self.store.get_nodes_by_ids(&ids)?;
        let mut sites = Vec::with_capacity(selected.len());
        for edge in selected {
            let mut site = self.static_call_site(&edge)?;
            site["target_id"] = json!(edge.target);
            semantic_pages::attach_caller(&edge, &owners, &mut site);
            sites.push(site);
        }
        Ok((sites, groups.iter().any(|g| g.len() > 0)))
    }

    // Same spelling, but no declaration was selected. Report
    // occurrences against explicit method IDs without traversing a graph.
    fn ambiguous_method_sites(
        &self,
        members: &[super::SymbolFact],
        limit: usize,
        snapshot: &super::Freshness,
        reply: &mut Value,
        cursor: Option<&str>,
        query: super::DefinitionQuery<'_>,
    ) -> Result<()> {
        let by_name = query.file_path.is_none();
        let Some(first) = members.iter().find(|m| m.kind == "method") else {
            return Ok(());
        };
        let python = first.language == "python";
        let script_group =
            by_name && !python && first.name != "constructor" && query.line.is_none();
        if (!script_group && members.len() >= super::MAX_LIMIT)
            || !matches!(
                first.language.as_str(),
                "javascript" | "typescript" | "tsx" | "jsx" | "python"
            )
            || members.iter().any(|m| {
                m.name != first.name
                    || if by_name {
                        m.kind == "method" && !same_method_language(&first.language, &m.language)
                    } else {
                        m.language != first.language
                            || m.evidence.file_path != first.evidence.file_path
                    }
            })
            || python && snapshot.status != "fresh"
        {
            return Ok(());
        }
        let mut ids = members
            .iter()
            .filter(|m| m.kind == "method")
            .map(|m| m.id.clone())
            .collect::<Vec<_>>();
        // Skip a lone method beside a wrapper/variable. Only a group of
        // real methods can use Pyright's sibling-definition checks.
        // For script methods use the indexer's candidate bound. Static
        // rows and semantic checks still share one budget across all IDs.
        let allowed = if python {
            2..=16
        } else {
            1..=crate::indexer::pipeline::MAX_AMBIGUOUS_CALL_TARGETS
        };
        // The declaration cap limits the answer, not the validity of a
        // token checked against a visible method. Bound the group before
        // making the cursor so subsequent pages check the same IDs.
        let wide =
            script_group && (members.len() >= super::MAX_LIMIT || ids.len() > *allowed.end());
        if wide {
            ids.truncate(*allowed.end());
        }
        if !allowed.contains(&ids.len()) || (by_name && ids.len() < 2) {
            return Ok(());
        }
        let generation = snapshot.generation;
        let partial = snapshot.status == "partial";
        if wide {
            reply["message"] = json!(format!(
                "Only the first {} listed methods are in scope. The declaration list may be incomplete. Paging checks more calls for these methods only. {}",
                ids.len(),super::ambiguity_hint(members)
            ));
        }
        let mut continuation = if let Some(raw) = cursor {
            let Some(prior) = sibling_pages::Continuation::from_cursor(snapshot, query, &ids, raw)?
            else {
                return Ok(());
            };
            prior
        } else {
            sibling_pages::Continuation::default()
        };
        // A partial snapshot cannot establish a complete candidate set.
        // Only show tokens individually checked against one declaration.
        let mut groups = ids
            .iter()
            .filter(|_| !partial && cursor.is_none())
            .map(|id| {
                self.store
                    .static_calls_to(id, limit + 1)
                    .map(Vec::into_iter)
            })
            .collect::<Result<Vec<_>>>()?;
        let (mut sites, mut truncated) = self.take_static_sites(&mut groups, limit, &mut 0)?;
        let mut empty_hints = Vec::new();
        let report = if truncated {
            None
        } else {
            let (semantic, clipped) = self.review_ambiguous_methods(
                sibling_pages::Group {
                    ids: &ids,
                    first,
                    query,
                    snapshot,
                    continuation: &mut continuation,
                    wide,
                },
                &mut sites,
                limit,
                &mut empty_hints,
            )?;
            if continuation.stale {
                return Ok(());
            }
            truncated |= clipped;
            semantic
        };
        if partial {
            if let Some(semantic) = report {
                reply["direct_calls"] = json!({"sites":sites,"limit":limit,"truncated":true,
                    "semantic":semantic,"note":"Index is partial. A checked definition is a navigation target. Implementations can vary and runtime dispatch is unknown. Missing sites do not exclude callers. No selection, graph traversal or test inference."});
            }
            return Ok(());
        }
        let open = limit - sites.len();
        // Only a file-scoped query may explain an empty provider
        // lookup. Never replace a failed or conflicting definition with
        // a name-only guess.
        if !by_name && !empty_hints.is_empty() {
            if open == 0 {
                truncated = true;
            } else if let Some(rows) =
                self.ambiguous_conditions(&ids, open, generation, Some(empty_hints))?
            {
                reply["conditional_calls"] = rows;
            }
        } else if !python
            && !wide
            && cursor.is_none()
            && !truncated
            && open > 0
            && report
                .as_ref()
                .map_or(!by_name || self.lsp.disabled(), |s| {
                    if by_name {
                        s["status"] == "unavailable" || s["status"] == "disabled"
                    } else {
                        s["status"] != "ok" && s["status"] != "not_applicable"
                    }
                })
        {
            if let Some(conditions) = self.ambiguous_conditions(&ids, open, generation, None)? {
                reply["conditional_calls"] = conditions;
            }
        }
        if sites.is_empty() && report.is_none() {
            return Ok(());
        }
        let mut data = json!({"sites":sites,"limit":limit,"truncated":truncated || wide,
            "note":METHOD_CALLS_NOTE});
        if sites
            .iter()
            .any(|row| row.get("implementation_lines").is_some())
        {
            data["implementation_note"]=json!("implementation_lines are provider results by declaration line in matches. target_id is the definition result. Runtime dispatch is unknown.");
        }
        if let Some(semantic) = report {
            data["semantic"] = semantic;
        }
        if let Some(next) = continuation.next {
            data["next_cursor"] = json!(next);
            data["truncated"] = json!(true);
            data["continuation"] = json!({
                "matched_not_shown":continuation.overflow, "unchecked":continuation.unchecked,
                "note":if by_name {"Keep the same symbol and detail=context. Pass direct_calls.next_cursor as cursor to recheck overflow and remaining positions. Unchecked positions may yield no calls."}else{"This page only. Pass direct_calls.next_cursor as cursor with the same file and name to recheck overflow and inspect remaining positions. Unchecked positions may yield no calls."}
            });
        } else if cursor.is_some() && data["semantic"]["status"] != "ok" {
            data["truncated"] = json!(true);
        }
        reply["direct_calls"] = data;
        Ok(())
    }

    fn review_ambiguous_methods(
        &self,
        group: sibling_pages::Group<'_>,
        sites: &mut Vec<Value>,
        limit: usize,
        empty_hints: &mut Vec<CodeEdge>,
    ) -> Result<(Option<Value>, bool)> {
        let sibling_pages::Group {
            ids,
            first,
            query,
            snapshot,
            continuation,
            wide,
        } = group;
        let by_name = query.file_path.is_none();
        let partial = snapshot.status == "partial";
        let mut targets = self.store.get_nodes_by_ids(ids)?;
        targets.sort_by(|a, b| {
            (&a.file_path, a.start_line, a.start_column).cmp(&(
                &b.file_path,
                b.start_line,
                b.start_column,
            ))
        });
        let Some(anchor) = targets.first() else {
            return Ok((None, false));
        };
        if !self.lsp.needs_indexed_snapshot(anchor)
            || targets.len() != ids.len()
            || targets.iter().any(|n| {
                n.kind != NodeKind::Method
                    || (!by_name && n.file_path != first.evidence.file_path)
                    || n.name != first.name
                    || !same_method_language(&first.language, n.language.as_str())
            })
        {
            return Ok((None, false));
        }
        // Clipped tokens have no reliable candidate link to these IDs.
        // Read one row per position, without inheriting a stored target.
        // The provider must return exactly one definition in this group.
        if wide && !self.lsp.can_check_script_tokens(anchor) {
            return Ok((None, false));
        }
        let clipped = if wide {
            self.store
                .truncated_member_sites(&anchor.name, anchor.language, EDGE_WORK_LIMIT + 1)?
        } else {
            Vec::new()
        };
        let (mut calls, definition_only) = if clipped.is_empty() {
            self.review_candidates(anchor, ids, true)?
        } else {
            (clipped, true)
        };
        if anchor.language == crate::types::Language::Python {
            calls.retain(|e| {
                e.file_path.ends_with(".py")
                    && e.metadata
                        .as_ref()
                        .and_then(|m| m.get("call_form"))
                        .is_some_and(|s| s == "member")
            });
        }
        // A missing file rules out completeness, not a unique definition
        // at a call in an indexed file. Require the same provider and
        // source checks on both sides of the candidate storage limit.
        if partial && !self.lsp.can_check_script_tokens(anchor) {
            return Ok((None, false));
        }
        if calls.is_empty() || sites.len() == limit {
            return Ok((None, !calls.is_empty()));
        }
        let mut truncated = calls.len() > EDGE_WORK_LIMIT;
        calls.truncate(EDGE_WORK_LIMIT);
        let mut review = super::lsp::CallReview::new(&calls, &anchor.name);
        review.siblings = &targets;
        review.definition_only = definition_only;
        if !partial {
            review.sibling_page(
                anchor,
                continuation.offset,
                continuation.skip,
                limit - sites.len(),
            );
        }
        let mut semantic = self.semantic_evidence(anchor, usize::MAX, Some(&mut review))?;
        let locations = semantic
            .as_object_mut()
            .and_then(|o| o.remove("locations"))
            .unwrap_or_default();
        truncated |= semantic["truncated"] == true;
        if semantic["status"] == "ok" && semantic.get("definition_checks").is_some() {
            continuation.finish(self, snapshot, query, ids, &review)?;
            if continuation.stale {
                return Ok((None, true));
            }
            let room = limit - sites.len();
            let mut matched = review_matches(review.verified_siblings(), &locations, true)
                .filter_map(|(call, loc)| loc.map(|v| (call, v)));
            let selected = matched.by_ref().take(room).collect::<Vec<_>>();
            truncated |= matched.next().is_some();
            if !partial
                && !by_name
                && matches!(
                    anchor.language,
                    crate::types::Language::TypeScript | crate::types::Language::Tsx
                )
            {
                empty_hints.extend(review.partial_hints().cloned());
            }
            let ids = selected
                .iter()
                .map(|(e, _)| e.source.clone())
                .chain(empty_hints.iter().map(|e| e.source.clone()))
                .collect::<Vec<_>>();
            let owners = self.store.get_nodes_by_ids(&ids)?;
            empty_hints.retain(|e| {
                owners
                    .iter()
                    .any(|n| n.id == e.source && n.file_path == e.file_path)
            });
            for (call, loc) in selected {
                let mut row = semantic_pages::matched_site(call, loc, Some(&review), &owners);
                row["target_id"] = json!(call.target);
                if !partial {
                    if let Some(lines) = review.implementation_lines(call) {
                        row["implementation_lines"] = json!(lines);
                    }
                }
                sites.push(row);
            }
        } else if semantic["status"] == "ok" {
            semantic["status"] = json!("not_applicable");
            semantic["message"] = json!("A reference alone cannot distinguish these declarations.");
        }
        Ok((Some(semantic), truncated))
    }

    fn static_call_site(&self, edge: &CodeEdge) -> Result<Value> {
        let mut site = json!({"evidence":self.edge_evidence(edge)?});
        if let Some(metadata) = &edge.metadata {
            if let Some(position) = metadata.get("call_position") {
                site["call_position"] = json!(position);
            }
            if let Some(binding) = metadata.get("receiver_hint") {
                site["receiver_binding"] = json!(binding);
            }
            if let Some(scope) = metadata.get("call_scope") {
                site["call_scope"] = json!(scope);
            }
        }
        test_context(edge, &mut site);
        Ok(site)
    }

    // Only when no stored candidate addresses this method. Clipped source
    // tokens can be checked against the selected name by a definition
    // provider, but they cannot supply a relationship or a receiver hint.
    fn review_candidates(
        &self,
        node: &CodeNode,
        targets: &[String],
        group: bool,
    ) -> Result<(Vec<CodeEdge>, bool)> {
        let calls = self.store.candidate_calls(targets, EDGE_WORK_LIMIT + 1)?;
        if calls.is_empty()
            && node.kind == NodeKind::Method
            // A lone Python query uses references. Only sibling groups
            // require the exact definition at each call token.
            && (group || node.language != crate::types::Language::Python)
            && self.lsp.can_check_script_tokens(node)
        {
            return Ok((
                self.store.truncated_member_sites(
                    &node.name,
                    node.language,
                    EDGE_WORK_LIMIT + 1,
                )?,
                true,
            ));
        }
        Ok((calls, false))
    }

    // A line may contain multiple receivers or a non-call reference. Even a
    // matching provider range does not establish which call was dispatched.
    fn direct_review(
        &self,
        node: &CodeNode,
        limit: usize,
        mut extra: DirectSites,
        snapshot: &super::Freshness,
        context: bool,
    ) -> Result<Option<Value>> {
        // Keep existing caller occurrences first. File-scoped sites share
        // the review bound but never affect traversal or test selection.
        let start = extra.repeated.len();
        let room = limit.saturating_sub(start);
        let files =
            self.store
                .confirmed_file_calls(&node.id, room + 1, 0, constructor_seed(node))?;
        let count = files.len();
        if start <= limit {
            extra.repeated.extend(files);
        }
        let end = extra.repeated.len();
        let (selected, shown) = extra.select(
            limit,
            start..end,
            node.language == crate::types::Language::Go,
        );
        let clipped = selected.len() > limit;
        let mut sites = Vec::with_capacity(selected.len().min(limit));
        for edge in selected.into_iter().take(limit) {
            let mut site = self.static_call_site(&edge)?;
            if edge.source == node.id {
                site["recursive"] = Value::Bool(true);
            }
            sites.push(site);
        }
        let mut truncated = clipped;
        let mut review = json!({});
        if (shown.count_ones() as usize) < count
            && snapshot.status == "fresh"
            && self.store.generation()? == snapshot.generation
        {
            let pos = file_pages::FilePosition::start(shown);
            review["file_cursor"] =
                json!(pos.encode(snapshot, node, &self.store.review_snapshot()?)?);
            truncated = true;
        }
        let mut partial_hints = Vec::new();
        if self.lsp.needs_indexed_snapshot(node) {
            let (calls, definition_only) =
                self.review_candidates(node, &self.review_targets(node)?, false)?;
            if !calls.is_empty() {
                truncated |= calls.len() > EDGE_WORK_LIMIT
                    || (definition_only && snapshot.status != "fresh");
                let calls = &calls[..calls.len().min(EDGE_WORK_LIMIT)];
                let mut check = super::lsp::CallReview::new(calls, &node.name);
                check.definition_only = definition_only;
                let room = limit - sites.len();
                if node.kind == NodeKind::Method
                    && snapshot.status == "fresh"
                    && matches!(
                        node.language,
                        crate::types::Language::JavaScript
                            | crate::types::Language::TypeScript
                            | crate::types::Language::Tsx
                    )
                {
                    check.page_checks(0, room, node);
                    if context {
                        check.example_limit = limit.min(8);
                    }
                }
                let mut semantic = self.semantic_evidence(
                    node,
                    usize::MAX,
                    (node.kind == NodeKind::Method).then_some(&mut check),
                )?;
                let checked = semantic.get("definition_checks").is_some();
                truncated |= semantic["truncated"] == true;
                let locations = semantic
                    .as_object_mut()
                    .and_then(|object| object.remove("locations"))
                    .unwrap_or_default();
                let rows: Vec<_> = review_matches(calls, &locations, checked).collect();
                let strong = rows.partition_point(|(_, site)| site.is_some());
                if checked {
                    self.attach_check_cursor(&mut review, node, snapshot, &check)?;
                    truncated |= review.get("next_cursor").is_some();
                }
                // Never evict a precise called token to show an unverified
                // receiver. Line-only providers still reserve a few alternatives.
                let spare = room.saturating_sub(strong);
                let weak_budget = if checked || node.language == crate::types::Language::Python {
                    spare
                } else {
                    (room / 4).max(spare)
                };
                let weak = (rows.len() - strong).min(8).min(weak_budget);
                let keep = strong.min(room - weak);
                truncated |= rows.len() > keep + weak;
                // Hydrate only owners of exact call tokens, in one batch.
                // The provider location and the indexed owner share the same
                // file hash. A line-only match cannot identify a caller.
                let mut ids = rows[..keep]
                    .iter()
                    .filter(|(call, _)| checked || call.file_path.ends_with(".py"))
                    .map(|(call, _)| call.source.clone())
                    .collect::<Vec<_>>();
                if checked
                    && matches!(
                        node.language,
                        crate::types::Language::TypeScript | crate::types::Language::Tsx
                    )
                {
                    partial_hints.extend(check.partial_hints().cloned());
                    ids.extend(partial_hints.iter().map(|e| e.source.clone()));
                }
                let callers = self.store.get_nodes_by_ids(&ids)?;
                // candidate_calls allows file owners. Match the stricter
                // same-file symbol requirement of hinted_method_calls.
                partial_hints.retain(|e| {
                    callers
                        .iter()
                        .any(|o| o.id == e.source && o.file_path == e.file_path)
                });
                for (call, site) in &rows[..keep] {
                    sites.push(semantic_pages::matched_site(
                        call,
                        site.expect("matched provider site"),
                        checked.then_some(&check),
                        &callers,
                    ));
                }
                for (call, _) in &rows[strong..strong + weak] {
                    sites.push(json!({"evidence":self.edge_evidence(call)?, "resolution":"unresolved_receiver"}));
                }
                // Only spend a second provider query on an otherwise empty
                // method review. A reference to the parent is conditional.
                if sites.is_empty() && semantic["status"] == "ok" {
                    if let Some(contract) = self.python_parent_method(node)? {
                        let parent = contract.method;
                        let mut base_calls = Vec::new();
                        let mut refs = self.semantic_references(&parent, usize::MAX)?;
                        truncated |= refs["truncated"] == true;
                        let base_locations = refs
                            .as_object_mut()
                            .and_then(|r| r.remove("locations"))
                            .unwrap_or_default();
                        for (call, site) in review_lines(
                            &calls[..calls.len().min(EDGE_WORK_LIMIT)],
                            &base_locations,
                        ) {
                            let Some(site) = site else { continue };
                            let Some(pos) =
                                call.metadata.as_ref().and_then(|m| m.get("call_position"))
                            else {
                                continue;
                            };
                            let mut row = site.clone();
                            row["call_position"] = json!(pos);
                            // This reference belongs to the base. Under normal
                            // lookup super() in the child bypasses the override.
                            if call.file_path == node.file_path && contract.base_calls.contains(pos)
                            {
                                if base_calls.len() < limit {
                                    row["match_kind"] = json!("super_to_base");
                                    base_calls.push(row);
                                } else {
                                    truncated = true;
                                }
                                continue;
                            }
                            if sites.len() >= limit {
                                truncated = true;
                                break;
                            }
                            row["evidence"]["confidence"] = json!("conditional");
                            row["match_kind"] = json!("base_contract");
                            sites.push(row);
                        }
                        review["contract"] = json!({
                            "method": self.symbol_fact(&RustImplProjection::default(), &parent)?,
                            "semantic": refs,
                            "note": "Base references require receiver verification. Under normal Python lookup, base_calls use super() to bypass the selected override."
                        });
                        if !base_calls.is_empty() {
                            review["contract"]["base_calls"] = Value::Array(base_calls);
                        }
                    }
                }
                // A successful provider result for another token does not
                // rule out a self call inside an inherited method.
                if semantic["status"] == "ok"
                    && node.language == crate::types::Language::Python
                    && node.kind == NodeKind::Method
                    && calls.iter().take(EDGE_WORK_LIMIT).any(|call| {
                        call.file_path == node.file_path
                            && call
                                .metadata
                                .as_ref()
                                .and_then(|m| m.get("object"))
                                .is_some_and(|s| s == "self")
                    })
                    && self.store.generation()? == snapshot.generation
                {
                    truncated |= self.supplement_override(
                        node,
                        &mut sites,
                        &mut review,
                        limit,
                        snapshot.generation,
                    )?;
                }
                if let Some(base) = review
                    .get_mut("contract")
                    .and_then(|v| v.get_mut("base_calls"))
                    .and_then(Value::as_array_mut)
                {
                    let remaining = limit - sites.len();
                    truncated |= base.len() > remaining;
                    base.truncate(remaining);
                }
                review["semantic"] = semantic;
            }
        }
        if node.kind == NodeKind::Method
            && matches!(
                node.language,
                crate::types::Language::JavaScript
                    | crate::types::Language::TypeScript
                    | crate::types::Language::Tsx
            )
            && matches!(snapshot.status, "fresh" | "partial")
            && self.store.generation()? == snapshot.generation
        {
            self.initial_conditions(
                node,
                super::typescript_review::ReceiverPage {
                    review: &mut review,
                    sites: &mut sites,
                    truncated: &mut truncated,
                    limit,
                    snapshot,
                },
                partial_hints,
            )?;
            if review.get("condition").is_some() {
                if snapshot.status == "partial" {
                    truncated = true;
                    let note = review["note"].as_str().unwrap_or_default();
                    review["note"]=json!(format!("{note} Index is partial. Only verified file-local syntax is available for conditional review."));
                }
                review["sites"] = Value::Array(sites);
                review["truncated"] = json!(truncated);
                return Ok(Some(review));
            }
        }
        // Only fill an empty review without a successful provider result.
        // Partial repositories retain their warning. Recheck both source
        // hashes, including the selected method, before emitting any site.
        if node.language == crate::types::Language::Python
            && node.kind == NodeKind::Method
            && sites.is_empty()
            && review["semantic"]["status"] != "ok"
            && self.store.generation()? == snapshot.generation
        {
            truncated |= self.python_review_page(
                node,
                &mut sites,
                limit,
                snapshot.generation,
                context,
                snapshot.status == "fresh",
            )?;
            if !sites.is_empty() {
                if sites
                    .iter()
                    .any(|site| site["match_kind"] == "python_constructed")
                {
                    review["condition"] = json!(CONSTRUCTED_CHECK);
                    review["note"] = json!(CONSTRUCTED_NOTE);
                } else if sites[0]["match_kind"] == "python_override" {
                    review["condition"]=json!("Conditional Python override. Verify self is an instance of the selected class, the caller is inherited, and the method has no instance or dynamic replacement. No graph or test expansion.");
                    review["note"]=json!("receiver_line locates the subclass in the same file. A call on the parent or a sibling can dispatch elsewhere. Coverage is unknown.");
                } else {
                    review["condition"] = json!(PYTHON_CHECK);
                    review["note"] = json!(PYTHON_NOTE);
                }
                review["sites"] = Value::Array(sites);
                review["truncated"] = json!(truncated);
                return Ok(Some(review));
            }
        }
        // Review uncertain Rust dispatch only on a current snapshot. Keep
        // stronger evidence first and don't duplicate provider-backed rows.
        if node.language == crate::types::Language::Rust
            && node.rust_impl.is_some()
            && !sites
                .iter()
                .any(|s| s["evidence"]["confidence"] == "semantic")
        {
            let start = sites.len();
            // Only reuse hints after the normal full refresh. Read the
            // generation in this transaction, including other writers' edits.
            if snapshot.status == "fresh" {
                let generation = snapshot.generation;
                if self.store.generation()? == generation {
                    truncated |= self.rust_review(node, &mut sites, limit, generation)?;
                }
            }
            if sites.len() > start {
                if sites[start..]
                    .iter()
                    .any(|s| s["match_kind"] == "rust_cargo_path")
                {
                    review["condition"]=json!("Check each Cargo path against its listed build, macro or import conditions. Check any other Rust sites for cfg, receivers and macro expansion. Conditional sites never extend the graph or infer tests.");
                } else if sites[start..].iter().any(|s| s.get("assertion").is_some()) {
                    review["condition"]=json!("Conditional Rust sites assume the indexed types and methods are in scope. Assertion operands assume standard macros and are not expanded. Verify imports, traits and cfg. No graph or test expansion.");
                } else {
                    review["condition"]=json!("Conditional Rust sites assume the indexed types and methods are in scope. Verify imports, traits, overloads and cfg. No graph or test expansion.");
                }
            }
        }
        if !truncated && sites.is_empty() && review.get("semantic").is_none() {
            return Ok(None);
        }
        review["sites"] = Value::Array(sites);
        review["truncated"] = json!(truncated);
        if review.get("condition").is_some()
            && review["sites"]
                .as_array()
                .is_some_and(|rows| rows.iter().all(|s| s["match_kind"] == "rust_receiver"))
        {
            review["note"]=json!("receiver_line locates the initializer or inline adapter. Declaration alternatives do not establish runtime dispatch or test coverage.");
            return Ok(Some(review));
        }
        if review["sites"]
            .as_array()
            .is_some_and(|s| s.iter().any(|v| v["match_kind"] == "rust_cargo_path"))
        {
            review["note"]=json!("Conditional Rust calls name the library and owner at the call position. No runtime or coverage guarantee.");
            return Ok(Some(review));
        }
        if review.pointer("/semantic/definition_checks").is_some() {
            if snapshot.status == "partial" {
                review["note"]=json!("Index is partial. Each semantic token returned one checked definition. Other callers may be missing. No runtime or coverage guarantee.");
                return Ok(Some(review));
            }
            review["note"] = json!(DEFINITION_NOTE);
            return Ok(Some(review));
        }
        if clipped
            && node.kind == NodeKind::Method
            && matches!(
                node.language,
                crate::types::Language::Go
                    | crate::types::Language::TypeScript
                    | crate::types::Language::Tsx
                    | crate::types::Language::JavaScript
            )
        {
            review["note"] = json!("Static call sites are clipped. For symbol callers use expand with this ID and section=callers, following next.callers as cursor. Check confidence and runtime dispatch.");
            return Ok(Some(review));
        }
        review["note"] = json!(REFERENCE_NOTE);
        Ok(Some(review))
    }

    fn impact_endpoint(&self, id: &str, import_endpoint: bool) -> Result<ImpactEndpoint> {
        if let Some(node) = self.store.get_node(id)? {
            return Ok(ImpactEndpoint::Symbol(node));
        }
        if import_endpoint {
            if let Some(snapshot) = self.store.get_impact_file_snapshot(id)? {
                return Ok(ImpactEndpoint::File(snapshot));
            }
        }
        Err(CodeFactsError::Other(format!(
            "impact endpoint is missing: {id}"
        )))
    }

    fn impact_endpoint_fact(
        &self,
        owners: &RustImplProjection,
        endpoint: &ImpactEndpoint,
    ) -> Result<Value> {
        match endpoint {
            ImpactEndpoint::Symbol(node) => {
                Ok(serde_json::to_value(self.symbol_fact(owners, node)?)?)
            }
            ImpactEndpoint::File(snapshot) => Ok(json!({
                "id": snapshot.id, "name": snapshot.file_path, "qualified_name": null,
                "kind": "file", "language": snapshot.language,
                "evidence": {
                    "file_path": snapshot.file_path, "source_hash": snapshot.source_hash,
                    "extractor": "index-file-snapshot", "confidence": "confirmed",
                },
            })),
        }
    }

    fn impact_entry_facts(
        &self,
        owners: &RustImplProjection,
        edge: &CodeEdge,
        current: &ImpactEndpoint,
        reached: &ImpactEndpoint,
    ) -> Result<(Value, Value)> {
        if let (ImpactEndpoint::Symbol(parent), ImpactEndpoint::Symbol(child)) = (current, reached)
        {
            // Register the newly reached symbol first, including for forward
            // containment, to preserve response-local Rust owner numbering.
            let child = self.symbol_fact(owners, child)?;
            let symbol = serde_json::to_value(&child)?;
            let parent = self.symbol_fact(owners, parent)?;
            let (from, to) = if edge.kind == EdgeKind::Contains {
                (parent, child)
            } else {
                (child, parent)
            };
            let witness = self.relationship_from_facts(edge, from, to)?;
            return Ok((symbol, serde_json::to_value(witness)?));
        }
        // File anchors occur only on reverse import edges.
        let symbol = self.impact_endpoint_fact(owners, reached)?;
        let mut relationship = json!({
            "kind": edge.kind.as_str(), "from": symbol,
            "to": self.impact_endpoint_fact(owners, current)?, "evidence": self.edge_evidence(edge)?,
        });
        if let Some(resolution) = edge
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("resolution"))
        {
            relationship["resolution"] = json!(resolution);
        }
        Ok((symbol, relationship))
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, fs};

    use sha2::{Digest, Sha256};
    use tempfile::{tempdir, TempDir};

    use super::*;
    use crate::lsp::LspMode;
    use crate::types::{CodeEdge, CodeNode, Language};

    struct Fixture {
        repository: TempDir,
        _state: TempDir,
        facts: CodeFacts,
    }

    impl Fixture {
        fn new(files: &[(&str, &str)]) -> Self {
            let repository = tempdir().unwrap();
            let state = tempdir().unwrap();
            for (path, source) in files {
                fs::write(repository.path().join(path), source).unwrap();
            }
            let facts = CodeFacts::open_with_lsp(
                repository.path(),
                state.path().join("facts.sqlite"),
                LspMode::Off,
            )
            .unwrap();
            facts.refresh().unwrap();
            Self {
                repository,
                _state: state,
                facts,
            }
        }

        fn impact(&self, symbol: &str, depth: usize, limit: usize) -> Value {
            self.facts
                .impact(ImpactOptions {
                    symbol,
                    file_path: None,
                    max_depth: Some(depth),
                    limit: Some(limit),
                })
                .unwrap()
        }
    }

    fn names(result: &Value) -> Vec<&str> {
        result["affected"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["symbol"]["name"].as_str().unwrap())
            .collect()
    }

    fn synthetic() -> Fixture {
        Fixture::new(&[
            ("fixture.go", "package fixture\n"),
            ("fixture_test.go", "package fixture\n"),
        ])
    }

    fn node(id: &str, kind: NodeKind, file: &str) -> CodeNode {
        CodeNode {
            id: id.into(),
            name: id.into(),
            qualified_name: None,
            rust_impl: None,
            kind,
            file_path: file.into(),
            start_line: 1,
            end_line: 1,
            start_column: 0,
            end_column: 1,
            language: Language::Go,
            body: None,
            documentation: None,
            exported: None,
            is_local: false,
        }
    }

    fn edge(source: &str, target: &str, kind: EdgeKind, line: u32) -> CodeEdge {
        CodeEdge {
            source: source.into(),
            target: target.into(),
            kind,
            file_path: "fixture.go".into(),
            line,
            target_name: None,
            metadata: None,
        }
    }

    fn seed(fixture: &Fixture, ids: &[&str], edges: &[CodeEdge]) {
        let nodes = ids
            .iter()
            .map(|id| node(id, NodeKind::Function, "fixture.go"))
            .collect::<Vec<_>>();
        fixture.facts.store.upsert_nodes(&nodes).unwrap();
        fixture.facts.store.upsert_edges(edges).unwrap();
    }

    #[test]
    fn review_intersects_files_and_lines_and_separates_unresolved_receivers() {
        let mut single = edge("a", "b", EdgeKind::Calls, 4);
        single.metadata = Some(HashMap::from([
            ("candidate_count".into(), "1".into()),
            ("resolution".into(), "unresolved_receiver".into()),
        ]));
        let mut other = single.clone();
        other.line = 5;
        other
            .metadata
            .as_mut()
            .unwrap()
            .insert("candidate_count".into(), "2".into());
        let matched = edge("a", "b", EdgeKind::Calls, 3);
        let calls = [matched.clone(), matched, single, other];
        let loc = |path: &str, line: u32| serde_json::json!({"evidence":{"file_path":path,"start_line":line,"confidence":"semantic"}});
        let input = serde_json::json!([
            loc("other.go", 5),
            loc("fixture.go", 3),
            loc("fixture.go", 3)
        ]);
        let unrelated = serde_json::json!([loc("other.go", 3)]);
        assert_eq!(super::review_lines(&calls, &unrelated).count(), 0);
        let rows: Vec<_> = super::review_lines(&calls, &input)
            .map(|(c, s)| (c.line, s.is_some()))
            .collect();
        assert_eq!(rows, [(3, true), (4, false)]);
        assert_eq!(
            super::review_lines(&calls, &serde_json::Value::Null).count(),
            0
        );
    }

    #[test]
    fn python_review_checks_the_called_token_and_top_level_file() {
        let f = Fixture::new(&[(
            "m.py",
            "class A:\n    def run(self): pass\na = A()\n'🙂', a.run, a.run()\n",
        )]);
        let methods = f.facts.store.get_nodes_by_name("run").unwrap();
        let calls = f
            .facts
            .store
            .candidate_calls(&[methods[0].id.clone()], 10)
            .unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].source, "file:m.py");
        let loc = |start: u32, end: u32| {
            json!([{"start_column":start,"end_column":end,
            "evidence":{"file_path":"m.py","start_line":4,"end_line":4}}])
        };
        assert_eq!(review_lines(&calls, &loc(8, 11)).count(), 0);
        assert_eq!(review_lines(&calls, &loc(15, 17)).count(), 0);
        assert_eq!(review_lines(&calls, &loc(15, 18)).count(), 1);
    }

    #[test]
    fn python_review_keeps_each_distinct_called_token_and_suppresses_same_line_guesses() {
        let call = |col: u32| {
            let mut c = edge("caller", "target", EdgeKind::Calls, 6);
            c.file_path = "app.py".into();
            c.target_name = Some("run".into());
            c.metadata = Some(HashMap::from([
                ("call_position".into(), format!("7:{col}")),
                ("candidate_count".into(), "1".into()),
                ("resolution".into(), "unresolved_receiver".into()),
            ]));
            c
        };
        let token = |col: u32| {
            json!({"start_column":col,"end_column":col+3,
            "evidence":{"file_path":"app.py","start_line":7,"end_line":7}})
        };
        let calls = [call(7), call(7), call(19), call(32)];
        // An earlier same-start reference with another width must not hide
        // the exact match, even after sorting by the provider range.
        let mut shorter = token(7);
        shorter["end_column"] = json!(9);
        let locations = json!([shorter, token(7), token(7), token(32)]);
        let cols: Vec<_> = review_lines(&calls, &locations)
            .map(|(_, site)| site.unwrap()["start_column"].as_u64().unwrap())
            .collect();
        assert_eq!(cols, [7, 32]);
    }

    #[test]
    fn repeated_python_calls_on_one_line_retain_both_static_positions() {
        let f = Fixture::new(&[("m.py", "def go(): pass\ndef use(): go(), go()\n")]);
        let body = f.impact("go", 1, 5);
        let positions = [
            body["affected"][0]["witness"]["call_position"].as_str(),
            body["review"]["sites"][0]["call_position"].as_str(),
        ];
        assert!(
            positions.contains(&Some("2:11")) && positions.contains(&Some("2:17")),
            "{body}"
        );
    }

    #[test]
    fn python_review_keeps_ambiguous_bare_function_calls() {
        let f = Fixture::new(&[("m.py", "def escape(x): pass\nclass Item:\n    def escape(self): pass\ndef run(x): return escape(x)\n")]);
        let method = f
            .facts
            .store
            .get_nodes_by_name("escape")
            .unwrap()
            .into_iter()
            .find(|m| m.kind == NodeKind::Function)
            .unwrap();
        let calls = f.facts.store.candidate_calls(&[method.id], 10).unwrap();
        let loc = json!([{"start_column":19,"end_column":25,
            "evidence":{"file_path":"m.py","start_line":4,"end_line":4}}]);
        assert_eq!(review_lines(&calls, &loc).count(), 1);
    }

    #[test]
    fn parent_lookup_requires_unshadowed_single_inheritance() {
        for (source, ok) in [
            ("from .base import A\nclass B(A):", true),
            ("from .base import A\nclass C(A): pass\nclass B(A):", true),
            ("from .elsewhere import A\nclass B(A):", false),
            ("from .base import A\nA = another\nclass B(A):", false),
            ("from .base import A\nclass B(A, Other):", false),
            (
                "from .base import A\nfrom .more import *\nclass B(A):",
                false,
            ),
            ("from .base import A as Different\nclass B(A):", false),
        ] {
            let file = format!("{source}\n    def run(self): pass\n");
            let f = Fixture::new(&[
                ("base.py", "class A:\n    def run(self): pass\n"),
                ("b.py", &file),
            ]);
            let method = f
                .facts
                .store
                .get_nodes_by_name("run")
                .unwrap()
                .into_iter()
                .find(|m| m.file_path == "b.py")
                .unwrap();
            let parent = f.facts.python_parent_method(&method).unwrap();
            assert_eq!(parent.is_some(), ok, "{source}");
        }
    }

    #[test]
    fn seed_self_edge_is_not_an_additional_witness() {
        let fixture = synthetic();
        seed(
            &fixture,
            &["seed"],
            &[edge("seed", "seed", EdgeKind::Calls, 1)],
        );
        let result = fixture.impact("seed", 1, 5);
        assert!(names(&result).is_empty());
        assert!(result.get("review").is_none());
    }

    #[test]
    fn go_clipped_review_keeps_distinct_lines_before_repeat_columns() {
        let fixture = Fixture::new(&[(
            "a.go",
            r#"package fixture
type A struct{}
func (a A) Run() {}
func One(a A) {
    a.Run(); a.Run(); a.Run()
    a.Run()
    a.Run()
}
"#,
        )]);
        let page = |n| fixture.impact("method:a.go:Run:3", 1, n);
        let positions = |n| {
            page(n)["review"]["sites"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["call_position"].clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(positions(1), vec![json!("6:6")]);
        assert_eq!(positions(2), vec![json!("6:6"), json!("7:6")]);
        assert_eq!(
            positions(3),
            vec![json!("5:15"), json!("6:6"), json!("7:6")]
        );
        assert_eq!(
            positions(4),
            vec![json!("5:15"), json!("5:24"), json!("6:6"), json!("7:6")]
        );
        let small = page(2);
        assert_eq!(small["review"]["truncated"], true);
        assert_eq!(small["affected"], page(4)["affected"]);
        assert_eq!(small["affected"][0]["witness"]["call_position"], "5:6");
        assert!(small["review"]["note"]
            .as_str()
            .unwrap()
            .contains("next.callers"));
        assert_eq!(page(4)["review"]["truncated"], false);
    }

    #[test]
    fn go_clipped_sites_cover_distinct_files_without_moving_graph_witnesses() {
        let site = |file: &str, source: &str, line| CodeEdge {
            file_path: file.into(),
            ..edge(source, "Run", EdgeKind::Calls, line)
        };
        let page = || super::DirectSites {
            witnesses: vec![("a_test.go".into(), 2)],
            repeated: vec![
                site("a_test.go", "A", 3),
                site("a_test.go", "A", 4),
                site("a_test.go", "A", 5),
                site("a_test.go", "file:a_test.go", 6),
                site("init.go", "file:init.go", 7),
            ],
            overflow: vec![
                site("b_test.go", "B", 8),
                site("z.go", "First", 9),
                site("z.go", "First", 10),
                site("z.go", "Second", 11),
            ],
        };
        let (rows, shown) = page().select(4, 3..5, true);
        assert_eq!(shown, 0b10);
        assert_eq!(rows.len(), 5);
        assert_eq!(
            rows.iter().take(4).map(|e| e.line).collect::<Vec<_>>(),
            [7, 8, 9, 11]
        );
        let (rows, shown) = page().select(4, 3..5, false);
        assert_eq!(shown, 0b01);
        assert_eq!(
            rows.iter().take(4).map(|e| e.line).collect::<Vec<_>>(),
            [3, 4, 5, 6]
        );
        let (rows, shown) = page().select(9, 3..5, true);
        assert_eq!(shown, 0b11);
        assert_eq!(rows.len(), 9);

        let f=Fixture::new(&[("a_test.go","package fixture\nfunc TestOne(a A){\na.Run()\na.Run()\na.Run()\na.Run()\n}\nfunc TestTwo(a A){a.Run()}\n"),
              ("z.go","package fixture\ntype A struct{}\nfunc (a A) Run(){}\nfunc Read(a A){a.Run()}\n")]);
        let result = f.impact("method:z.go:Run:3", 1, 2);
        assert_eq!(names(&result), ["TestOne", "TestTwo"]);
        assert_eq!(result["tests"], result["affected"]);
        assert_eq!(result["review"]["truncated"], true);
        assert_eq!(
            result["review"]["sites"][1]["evidence"]["file_path"],
            "z.go"
        );
    }

    #[test]
    fn go_direct_tokens_fill_review_only_within_both_caps() {
        let fixture = Fixture::new(&[(
            "a.go",
            r#"package fixture
type A struct{}
func (a A) Run() {}
func One(a A) { a.Run() }
func TestTwo(a A) { a.Run() }
func TestZ(a A) { a.Run() }
type I interface { Run() }
func Unknown(i I) { i.Run() }
"#,
        )]);
        let page = fixture.impact("method:a.go:Run:3", 1, 1);
        assert_eq!(names(&page), vec!["One"]);
        assert_eq!(page["traversal"]["node_limit_reached"], true);
        assert_eq!(page["review"]["truncated"], true);
        assert_eq!(page["review"]["sites"].as_array().unwrap().len(), 1);
        assert_eq!(page["review"]["sites"][0]["call_position"], "5:22");
        assert_eq!(page["tests"], json!([]));
        let two = fixture.impact("method:a.go:Run:3", 1, 2);
        assert_eq!(two["review"]["truncated"], false);
        assert_eq!(two["review"]["sites"][0]["call_position"], "6:20");
        let all = fixture.impact("method:a.go:Run:3", 1, 3);
        assert!(all.get("review").is_none());
        assert_eq!(names(&all), vec!["One", "TestTwo", "TestZ"]);
    }

    #[test]
    fn recursive_js_ts_method_tokens_are_reviewed_without_adding_callers() {
        for path in ["worker.ts", "worker.js", "worker.tsx"] {
            let fixture = Fixture::new(&[(
                path,
                "class Worker {\n  run(n) { if(n) this.run(n-1); this.run(n); }\n}\n",
            )]);
            let page = fixture.impact("run", 1, 5);
            assert_eq!(page["affected"], json!([]), "{path}: {page}");
            assert_eq!(page["tests"], json!([]));
            assert_eq!(page["traversal"]["exhausted"], true);
            let sites = page["review"]["sites"]
                .as_array()
                .unwrap_or_else(|| panic!("{path}: {page}"));
            assert_eq!(sites.len(), 2, "{path}: {page}");
            assert_eq!(sites[0]["call_position"], "2:22");
            assert_eq!(sites[1]["call_position"], "2:37");
            for site in sites {
                assert_eq!(site["recursive"], true);
                assert_eq!(site["evidence"]["confidence"], "static");
            }
            let clipped = fixture.impact("run", 1, 1);
            assert_eq!(clipped["review"]["truncated"], true);
            assert_eq!(clipped["review"]["sites"].as_array().unwrap().len(), 1);
            assert_eq!(clipped["affected"], json!([]));
        }
    }

    #[test]
    fn go_self_call_with_a_proven_token_is_review_only() {
        let fixture = Fixture::new(&[(
            "a.go",
            r#"package fixture
type A struct{}
func (a A) Run() { a.Run() }
"#,
        )]);
        let page = fixture.impact("Run", 2, 5);
        assert_eq!(page["affected"], json!([]));
        assert_eq!(page["tests"], json!([]));
        assert_eq!(page["traversal"]["exhausted"], true);
        let row = &page["review"]["sites"][0];
        assert_eq!(row["call_position"], "3:21");
        assert_eq!(row["recursive"], true);
        assert_eq!(row["evidence"]["confidence"], "static");
    }

    #[test]
    fn go_constant_never_masks_or_receives_a_method_site() {
        let fixture = Fixture::new(&[(
            "a.go",
            r#"package fixture
const Run = "label"
type A struct{}
func (a A) Run() {}
func Use(a A) { a.Run() }
"#,
        )]);
        let page = fixture
            .facts
            .impact(ImpactOptions {
                symbol: "Run",
                file_path: Some("a.go"),
                max_depth: Some(1),
                limit: Some(1),
            })
            .unwrap();
        assert_eq!(page["status"], "ambiguous");
        assert!(page.get("affected").is_none() && page.get("tests").is_none());
        let sites = page["direct_calls"]["sites"].as_array().unwrap();
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0]["target_id"], "method:a.go:Run:4");
        assert_eq!(sites[0]["call_position"], "5:18");
    }

    #[test]
    fn impact_go_chain_branch_cycle_repeat_and_test_evidence() {
        let source = "package fixture\nfunc leaf() {}\nfunc middle() {\n leaf()\n leaf()\n}\nfunc branch() { leaf() }\nfunc entry() { middle(); branch() }\nfunc cycleA() { leaf(); cycleB() }\nfunc cycleB() { cycleA() }\nfunc disconnected() {}\n";
        let fixture = Fixture::new(&[
            ("fixture.go", source),
            (
                "fixture_test.go",
                "package fixture\nfunc helper() { entry() }\n",
            ),
        ]);
        let result = fixture.impact("leaf", 10, 50);
        let reached = names(&result);
        assert_eq!(reached.len(), 6);
        for name in ["middle", "branch", "entry", "cycleA", "cycleB", "helper"] {
            assert!(reached.contains(&name), "missing {name}: {result}");
        }
        assert!(!reached.contains(&"leaf"));
        assert!(!reached.contains(&"disconnected"));
        let middle = result["affected"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["symbol"]["name"] == "middle")
            .unwrap();
        assert_eq!(result["review"]["sites"][0]["evidence"]["start_line"], 5);
        assert_eq!(
            result["review"]["sites"][0]["evidence"]["confidence"],
            "static"
        );
        assert_eq!(middle["distance"], 1);
        assert_eq!(middle["witness"]["from"]["name"], "middle");
        assert_eq!(middle["witness"]["to"]["name"], "leaf");
        assert_eq!(middle["witness_direction"], "reverse");
        assert_eq!(middle["witness"]["evidence"]["start_line"], 4);
        assert_eq!(
            middle["witness"]["evidence"]["source_hash"],
            hex::encode(Sha256::digest(source))
        );
        assert_eq!(result["tests"][0]["symbol"]["name"], "helper");
        assert_eq!(result["tests"][0]["distance"], 3);
        assert_eq!(result["traversal"]["exhausted"], true);
        assert_eq!(result["truncated"], false);
        assert_eq!(
            result["affected"],
            fixture.impact("leaf", 10, 50)["affected"]
        );
    }

    #[test]
    fn rust_ambiguous_sites_keep_owners_distinct_and_skip_unresolved_paths() {
        let fixture = Fixture::new(&[(
            "lib.rs",
            r#"struct A;
struct B;
impl A { fn run(){} }
impl B { fn run(){} }
fn run(){}
fn first(){ A::run(); A::run(); }
fn second(){ B::run(); }
fn other(){ unrelated::run(); run(); }
"#,
        )]);
        let query = |limit| {
            fixture
                .facts
                .impact(ImpactOptions {
                    symbol: "run",
                    file_path: Some("lib.rs"),
                    max_depth: None,
                    limit: Some(limit),
                })
                .unwrap()
        };
        let page = query(2);
        assert_eq!(page["status"], "ambiguous");
        for key in ["definition", "affected", "tests", "traversal"] {
            assert!(page.get(key).is_none());
        }
        let rows = page["direct_calls"]["sites"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_ne!(rows[0]["target_id"], rows[1]["target_id"]);
        assert_eq!(page["direct_calls"]["truncated"], true);
        let all = query(8);
        let sites = all["direct_calls"]["sites"].as_array().unwrap();
        assert_eq!(sites.len(), 3);
        assert_eq!(&sites[..2], rows);
        assert_eq!(all["direct_calls"]["truncated"], false);
        for v in sites {
            let id = v["target_id"].as_str().unwrap();
            let decl = fixture.impact(id, 1, 5);
            let line = v["evidence"]["start_line"].as_u64().unwrap();
            assert!((6..=7).contains(&line));
            assert_eq!(decl["definition"]["evidence"]["start_line"], line - 3);
            assert_eq!(
                v["caller"]["name"],
                if line == 6 { "first" } else { "second" }
            );
            assert_eq!(v["evidence"]["confidence"], "static");
        }
        assert!(fixture.impact("run", 1, 10).get("direct_calls").is_none());
    }

    #[test]
    fn static_groups_continue_at_the_next_lane_even_when_sizes_change() {
        let go = "package demo
type A struct{}
type B struct{}
type C struct{}
func (A) Run() {}
func (B) Run() {}
func (C) Run() {}
func use(a A, b B, c C) {
 a.Run()
 a.Run()
 a.Run()
 a.Run()
 b.Run()
 c.Run()
 c.Run()
}
";
        let rust = "struct A;
struct B;
impl A {fn run() {}}
impl B {fn run() {}}
fn other() {A::run(); A::run(); B::run(); A::run();}
";
        for (file, name, source, count) in [("demo.go", "Run", go, 7), ("lib.rs", "run", rust, 4)] {
            let fixture = Fixture::new(&[(file, source)]);
            let page = |symbol: &str, limit, cursor: Option<&str>| {
                fixture
                    .facts
                    .impact_page(
                        ImpactOptions {
                            symbol,
                            file_path: Some(file),
                            max_depth: None,
                            limit: Some(limit),
                        },
                        false,
                        cursor,
                        None,
                    )
                    .unwrap()
            };
            let all = page(name, 50, None);
            let expected = all["direct_calls"]["sites"].as_array().unwrap();
            assert_eq!(expected.len(), count);
            for size in 1..count {
                let mut seen = Vec::new();
                let mut prior = None;
                for i in 0..=count {
                    let limit = if i == 0 { size } else { 1 + (size + i) % 3 };
                    let p = page(name, limit, prior.as_deref());
                    assert_eq!(p["status"], "ambiguous");
                    assert_eq!(p["matches"], all["matches"]);
                    for key in ["affected", "definition", "tests", "traversal"] {
                        assert!(p.get(key).is_none());
                    }
                    let calls = &p["direct_calls"];
                    let sites = calls["sites"].as_array().unwrap();
                    assert!(!sites.is_empty() && sites.len() <= limit);
                    seen.extend(sites.iter().cloned());
                    let more = seen.len() < count;
                    assert_eq!(calls["truncated"], more);
                    if !more {
                        assert!(calls.get("next_cursor").is_none());
                        break;
                    }
                    let token = calls["next_cursor"]
                        .as_str()
                        .expect("clipped static calls must be reachable");
                    assert!(token.len() <= 128);
                    assert!(crate::presentation::markdown(&p).contains(token));
                    prior = Some(token.to_owned());
                }
                assert_eq!(&seen, expected);
            }
            let p = page(name, 1, None);
            let c = p["direct_calls"]["next_cursor"].as_str().unwrap();
            let id = p["matches"][0]["id"].as_str().unwrap();
            assert_eq!(page(id, 1, Some(c))["status"], "stale_cursor");
            let mut bad = c.to_owned();
            bad.replace_range(11..12, if &c[11..12] == "B" { "C" } else { "B" });
            assert!(fixture
                .facts
                .impact_page(
                    ImpactOptions {
                        symbol: name,
                        file_path: Some(file),
                        limit: Some(1),
                        max_depth: None
                    },
                    false,
                    Some(&bad),
                    None
                )
                .is_err());
            fs::write(
                fixture.repository.path().join(file),
                format!("{source}\n// edit\n"),
            )
            .unwrap();
            let stale = page(name, 1, Some(c));
            assert_eq!(stale["status"], "stale_cursor");
            assert!(stale.get("direct_calls").is_none());
        }
    }

    #[test]
    fn go_ambiguous_calls_preserve_distinct_targets_and_share_one_budget() {
        let fixture = Fixture::new(&[(
            "calls.go",
            r#"package fixture
type Client struct{}
func (c Client) Run() {}
type Other struct{}; func (o Other) Run() {}
func Use(c Client, o Other) {
    c.Run()
    c.Run()
    o.Run()
}
type Runner interface { Run() }
func Unknown(x Runner) { x.Run() }
"#,
        )]);
        let query = |limit| {
            fixture
                .facts
                .impact(ImpactOptions {
                    symbol: "Run",
                    file_path: Some("calls.go"),
                    max_depth: None,
                    limit: Some(limit),
                })
                .unwrap()
        };
        let page = query(2);
        assert_eq!(page["status"], "ambiguous");
        assert!(page.get("affected").is_none() && page.get("tests").is_none());
        assert_eq!(page["direct_calls"]["truncated"], true);
        let first = page["direct_calls"]["sites"].as_array().unwrap();
        assert_eq!(first.len(), 2);
        assert_ne!(first[0]["target_id"], first[1]["target_id"]);
        let all = query(3);
        assert_eq!(all["direct_calls"]["truncated"], false);
        let sites = all["direct_calls"]["sites"].as_array().unwrap();
        assert_eq!(sites.len(), 3);
        for site in sites {
            let id = site["target_id"].as_str().unwrap();
            let decl = fixture.impact(id, 1, 5);
            assert_eq!(decl["definition"]["id"], id);
            assert_eq!(site["caller"]["name"], "Use");
            assert_eq!(site["caller"]["start_line"], 5);
            assert_eq!(site["test_associated"], false);
            let line = site["evidence"]["start_line"].as_u64().unwrap();
            assert!((6..=8).contains(&line));
            assert_eq!(site["evidence"]["confidence"], "static");
            assert_eq!(
                decl["definition"]["evidence"]["start_line"],
                if line == 8 { 4 } else { 3 }
            );
        }
        assert!(fixture.impact("Run", 1, 5).get("direct_calls").is_none());
    }

    #[test]
    fn impact_resolves_same_method_names_by_file_and_exact_id() {
        let fixture = Fixture::new(&[
            (
                "left.go",
                "package fixture\ntype Left struct{}\nfunc (l Left) Run() {}\ntype Other struct{}\nfunc (o Other) Run() {}\n",
            ),
            (
                "right.go",
                "package fixture\ntype Right struct{}\nfunc (r Right) Run() {}\n",
            ),
        ]);
        let ambiguous = fixture.impact("Run", 3, 20);
        assert_eq!(ambiguous["status"], "ambiguous");
        assert_eq!(ambiguous["matches"].as_array().unwrap().len(), 3);
        assert!(ambiguous["message"].as_str().unwrap().contains("file_path"));
        let id = ambiguous["matches"][0]["id"].as_str().unwrap();
        let exact = fixture.impact(id, 3, 20);
        assert_eq!(exact["definition"]["id"], id);
        let by_file = fixture
            .facts
            .impact(ImpactOptions {
                symbol: "Run",
                file_path: Some("right.go"),
                max_depth: None,
                limit: None,
            })
            .unwrap();
        assert_eq!(by_file["definition"]["evidence"]["file_path"], "right.go");
        let same_file = fixture
            .facts
            .impact(ImpactOptions {
                symbol: "Run",
                file_path: Some("left.go"),
                max_depth: None,
                limit: None,
            })
            .unwrap();
        assert_eq!(same_file["status"], "ambiguous");
        assert!(same_file.get("direct_calls").is_none());
        assert_eq!(same_file["matches"].as_array().unwrap().len(), 2);
        let hint = same_file["message"].as_str().unwrap();
        assert!(hint.contains("verbatim") && !hint.contains("file_path"));
        assert_eq!(
            fixture.facts.expand("Run", Some("left.go"), None).unwrap()["message"],
            hint
        );
        assert_eq!(fixture.impact("missing", 3, 20)["status"], "not_found");
    }

    #[test]
    fn impact_includes_dependency_kinds_and_preserves_confidence() {
        let fixture = synthetic();
        let mut semantic = edge("ref", "seed", EdgeKind::References, 1);
        semantic.metadata = Some(HashMap::from([
            ("confidence".into(), "semantic".into()),
            ("extractor".into(), "lsp:fixture".into()),
        ]));
        seed(
            &fixture,
            &["seed", "ref", "extends", "implements", "imports", "calls"],
            &[
                semantic,
                edge("extends", "seed", EdgeKind::Extends, 1),
                edge("implements", "seed", EdgeKind::Implements, 1),
                edge("imports", "seed", EdgeKind::Imports, 1),
                edge("calls", "seed", EdgeKind::Calls, 1),
            ],
        );
        let result = fixture.impact("seed", 3, 20);
        assert_eq!(
            names(&result),
            vec!["calls", "extends", "implements", "imports", "ref"]
        );
        let reference = result["affected"].as_array().unwrap().last().unwrap();
        assert_eq!(reference["witness"]["kind"], "references");
        assert_eq!(reference["witness"]["evidence"]["confidence"], "semantic");
        assert_eq!(reference["witness"]["evidence"]["extractor"], "lsp:fixture");
        assert_eq!(result["traversal"]["exhausted"], true);
    }

    #[test]
    fn impact_typescript_inheritance_and_implementation_are_source_backed() {
        let source = "interface Contract { run(): void; }\nclass Base { work() {} }\nclass Derived extends Base implements Contract { run() {} }\nfunction consume(value: Contract) {}\n";
        let fixture = Fixture::new(&[("fixture.ts", source)]);
        let base = fixture.impact("Base", 3, 20);
        let derived = base["affected"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["symbol"]["name"] == "Derived")
            .unwrap();
        assert_eq!(derived["witness"]["kind"], "extends");
        assert_eq!(derived["witness"]["from"]["name"], "Derived");
        assert_eq!(derived["witness"]["to"]["name"], "Base");
        assert_eq!(derived["witness"]["evidence"]["start_line"], 3);
        assert_eq!(
            derived["witness"]["evidence"]["source_hash"],
            hex::encode(Sha256::digest(source))
        );
        let contract = fixture.impact("Contract", 3, 20);
        let implementor = contract["affected"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["symbol"]["name"] == "Derived")
            .unwrap();
        assert_eq!(implementor["witness"]["kind"], "implements");
        assert_eq!(implementor["witness"]["to"]["name"], "Contract");
        assert_eq!(implementor["witness_direction"], "reverse");
        assert!(names(&contract).contains(&"run"));
        let reference = contract["affected"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["symbol"]["name"] == "consume")
            .unwrap();
        assert_eq!(reference["witness"]["kind"], "references");
        assert_eq!(reference["witness"]["evidence"]["start_line"], 4);
    }

    #[test]
    fn impact_diamond_chooses_a_shortest_canonical_witness() {
        let fixture = synthetic();
        seed(
            &fixture,
            &["seed", "a", "b", "outer"],
            &[
                edge("b", "seed", EdgeKind::Calls, 3),
                edge("a", "seed", EdgeKind::Calls, 9),
                edge("a", "seed", EdgeKind::Calls, 2),
                edge("outer", "b", EdgeKind::Calls, 1),
                edge("outer", "a", EdgeKind::Calls, 8),
            ],
        );
        let result = fixture.impact("seed", 3, 20);
        assert_eq!(names(&result), vec!["a", "b", "outer"]);
        assert_eq!(
            result["affected"][0]["witness"]["evidence"]["start_line"],
            2
        );
        assert_eq!(result["affected"][2]["distance"], 2);
        assert_eq!(result["affected"][2]["witness"]["to"]["id"], "a");
    }

    #[test]
    fn direct_call_is_visible_even_when_file_imports_fill_the_page() {
        let fixture = Fixture::new(&[
            ("a.ts", "export function leaf() {}"),
            ("b.ts", "import {leaf} from './a';"),
            (
                "c.ts",
                "import {leaf} from './a'; export function run(){leaf()}",
            ),
        ]);
        let first = fixture.impact("leaf", 3, 1);
        assert_eq!(names(&first), vec!["b.ts"]);
        assert_eq!(first["affected"][0]["witness"]["kind"], "imports");
        assert_eq!(first["review"]["sites"][0]["evidence"]["file_path"], "c.ts");
        assert_eq!(
            first["review"]["sites"][0]["evidence"]["confidence"],
            "static"
        );
        assert_eq!(first["traversal"]["node_limit_reached"], true);
        let whole = fixture.impact("leaf", 3, 20);
        assert_eq!(names(&whole), vec!["b.ts", "c.ts", "run"]);
        assert_eq!(whole["truncated"], false);
    }

    #[test]
    fn impact_named_import_returns_private_current_file_snapshot() {
        let before = "import { leaf } from './a';\nexport function other() {}\n";
        let fixture = Fixture::new(&[
            ("a.ts", "export function leaf() {}\n"),
            ("b.ts", before),
            (
                "c.ts",
                "import { other } from './b';\nexport function outer() {}\n",
            ),
        ]);
        let indexed_stats = fixture.facts.store.get_stats().unwrap();
        let first = fixture.impact("leaf", 3, 20);
        assert_eq!(names(&first), vec!["b.ts"]);
        let reached = &first["affected"][0];
        assert_eq!(reached["symbol"]["id"], "file:b.ts");
        assert_eq!(reached["symbol"]["kind"], "file");
        assert_eq!(reached["symbol"]["language"], "typescript");
        assert_eq!(
            reached["symbol"]["evidence"]["extractor"],
            "index-file-snapshot"
        );
        assert!(reached["symbol"]["evidence"].get("start_line").is_none());
        assert!(reached["symbol"]["evidence"].get("end_line").is_none());
        assert_eq!(
            reached["symbol"]["evidence"]["source_hash"],
            hex::encode(Sha256::digest(before))
        );
        assert_eq!(reached["witness_direction"], "reverse");
        assert_eq!(reached["witness"]["kind"], "imports");
        assert_eq!(reached["witness"]["from"], reached["symbol"]);
        assert_eq!(reached["witness"]["to"]["name"], "leaf");
        assert_eq!(reached["witness"]["evidence"]["start_line"], 1);
        assert_eq!(
            reached["witness"]["evidence"]["source_hash"],
            hex::encode(Sha256::digest(before))
        );
        assert!(fixture.facts.store.get_node("file:b.ts").unwrap().is_none());
        assert!(fixture
            .facts
            .store
            .get_nodes_by_name("b.ts")
            .unwrap()
            .is_empty());
        assert_eq!(fixture.facts.store.get_stats().unwrap(), indexed_stats);
        assert!(first["tests"].as_array().unwrap().is_empty());
        let unchanged = fixture.impact("leaf", 3, 20);
        assert_eq!(first["affected"], unchanged["affected"]);
        assert_eq!(
            first["freshness"]["generation"],
            unchanged["freshness"]["generation"]
        );
        // c.ts imports a symbol in b.ts, not b.ts itself. No unstored
        // membership transition is invented from the reached file anchor.
        assert_eq!(first["traversal"]["exhausted"], true);
        let after = before.replace("other", "after");
        assert_eq!(before.len(), after.len());
        let path = fixture.repository.path().join("b.ts");
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, &after).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let refreshed = fixture.impact("leaf", 3, 20);
        assert_eq!(names(&refreshed), vec!["b.ts"]);
        assert_ne!(
            first["freshness"]["generation"],
            refreshed["freshness"]["generation"]
        );
        assert_eq!(
            refreshed["affected"][0]["symbol"]["evidence"]["source_hash"],
            hex::encode(Sha256::digest(&after))
        );
    }

    #[test]
    fn impact_stored_file_import_chain_preserves_snapshot_endpoints() {
        let fixture = Fixture::new(&[
            ("a.ts", "export function seed() {}\n"),
            ("b.ts", "export const value = 1;\n"),
            ("c_test.ts", "export const other = 2;\n"),
        ]);
        let seed_node = fixture
            .facts
            .store
            .get_nodes_by_name("seed")
            .unwrap()
            .remove(0);
        fixture
            .facts
            .store
            .upsert_edges(&[
                CodeEdge {
                    file_path: "b.ts".into(),
                    ..edge("file:b.ts", &seed_node.id, EdgeKind::Imports, 1)
                },
                CodeEdge {
                    file_path: "c_test.ts".into(),
                    ..edge("file:c_test.ts", "file:b.ts", EdgeKind::Imports, 1)
                },
            ])
            .unwrap();
        let result = fixture.impact("seed", 3, 20);
        assert_eq!(names(&result), vec!["b.ts", "c_test.ts"]);
        assert_eq!(result["affected"][1]["distance"], 2);
        assert_eq!(
            result["affected"][1]["witness"]["from"]["id"],
            "file:c_test.ts"
        );
        assert_eq!(result["affected"][1]["witness"]["to"]["id"], "file:b.ts");
        assert_eq!(
            result["affected"][1]["witness"]["to"]["evidence"]["source_hash"],
            hex::encode(Sha256::digest("export const value = 1;\n"))
        );
        assert!(result["tests"].as_array().unwrap().is_empty());
        assert_eq!(result["traversal"]["exhausted"], true);
        let cutoff = fixture.impact("seed", 1, 20);
        assert_eq!(names(&cutoff), vec!["b.ts"]);
        assert_eq!(cutoff["traversal"]["depth_limit_reached"], true);
    }

    #[test]
    fn impact_file_anchors_require_real_snapshot_and_import_relationship() {
        let fixture = synthetic();
        let mut heuristic = edge("file:fixture_test.go", "seed", EdgeKind::Imports, 1);
        heuristic.metadata = Some(HashMap::from([("confidence".into(), "heuristic".into())]));
        seed(
            &fixture,
            &["seed"],
            &[
                heuristic,
                edge("file:missing.go", "seed", EdgeKind::Imports, 1),
                edge("fake:fixture.go", "seed", EdgeKind::Imports, 1),
                edge("file:fixture.go", "seed", EdgeKind::Calls, 1),
                // A real but mismatched file, an unindexed path, and a
                // non-call must not become direct source witnesses.
                edge("file:fixture_test.go", "seed", EdgeKind::Calls, 2),
                CodeEdge {
                    file_path: "absent.go".into(),
                    ..edge("file:absent.go", "seed", EdgeKind::Calls, 3)
                },
                edge("file:fixture.go", "seed", EdgeKind::References, 4),
                edge("file:fixture.go", "file:missing.go", EdgeKind::Imports, 1),
            ],
        );
        let result = fixture.impact("seed", 3, 20);
        assert!(names(&result).is_empty());
        assert_eq!(result["traversal"]["edges_examined"], 0);
        let sites = result["review"]["sites"].as_array().unwrap();
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0]["evidence"]["start_line"], 1);
        assert_eq!(sites[0]["evidence"]["file_path"], "fixture.go");
        assert!(fixture
            .facts
            .store
            .get_confirmed_impact_edges("file:missing.go", false, 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn impact_container_members_cost_one_hop_with_forward_witness() {
        for kind in [
            NodeKind::Class,
            NodeKind::Struct,
            NodeKind::Interface,
            NodeKind::Trait,
            NodeKind::Module,
            NodeKind::Namespace,
            NodeKind::Enum,
        ] {
            let fixture = synthetic();
            seed(
                &fixture,
                &["member", "caller", "unrelated"],
                &[
                    edge("container", "member", EdgeKind::Contains, 1),
                    edge("caller", "member", EdgeKind::Calls, 2),
                ],
            );
            fixture
                .facts
                .store
                .upsert_node(&node("container", kind, "fixture.go"))
                .unwrap();
            let result = fixture.impact("container", 2, 20);
            assert_eq!(names(&result), vec!["member", "caller"]);
            assert_eq!(result["affected"][0]["distance"], 1);
            assert_eq!(result["affected"][0]["witness_direction"], "forward");
            assert_eq!(result["affected"][0]["witness"]["from"]["id"], "container");
            assert_eq!(result["affected"][0]["witness"]["to"]["id"], "member");
            assert_eq!(result["affected"][1]["distance"], 2);
            assert_eq!(result["affected"][1]["witness_direction"], "reverse");
            assert_eq!(result["traversal"]["exhausted"], true);
        }
    }

    #[test]
    fn impact_excludes_heuristics_missing_endpoints_and_noncontainer_contains() {
        let fixture = synthetic();
        let mut heuristic = edge("guess", "seed", EdgeKind::Calls, 1);
        heuristic.metadata = Some(HashMap::from([("confidence".into(), "heuristic".into())]));
        seed(
            &fixture,
            &["seed", "guess", "contained", "confirmed"],
            &[
                heuristic,
                edge("missing", "seed", EdgeKind::Calls, 1),
                edge("confirmed", "missing-target", EdgeKind::Calls, 1),
                edge("seed", "contained", EdgeKind::Contains, 1),
            ],
        );
        let result = fixture.impact("seed", 3, 20);
        assert!(names(&result).is_empty());
        assert_eq!(result["traversal"]["exhausted"], true);
        assert_eq!(result["traversal"]["edges_examined"], 0);
    }

    #[test]
    fn impact_depth_cutoff_requires_an_actual_unvisited_dependency() {
        let fixture = synthetic();
        seed(
            &fixture,
            &["seed", "a", "b"],
            &[
                edge("a", "seed", EdgeKind::Calls, 1),
                edge("b", "a", EdgeKind::Calls, 2),
            ],
        );
        let cutoff = fixture.impact("seed", 1, 20);
        assert_eq!(names(&cutoff), vec!["a"]);
        assert_eq!(cutoff["traversal"]["depth_limit_reached"], true);
        assert_eq!(cutoff["traversal"]["exhausted"], false);
        let exhausted = fixture.impact("seed", 2, 20);
        assert_eq!(exhausted["traversal"]["depth_limit_reached"], false);
        assert_eq!(exhausted["traversal"]["exhausted"], true);
        fixture
            .facts
            .store
            .upsert_edge(&edge("seed", "b", EdgeKind::Calls, 3))
            .unwrap();
        assert_eq!(
            fixture.impact("seed", 2, 20)["traversal"]["exhausted"],
            true
        );
    }

    #[test]
    fn impact_node_cutoff_requires_an_additional_distinct_symbol() {
        let fixture = synthetic();
        seed(
            &fixture,
            &["seed", "a", "b"],
            &[
                edge("a", "seed", EdgeKind::Calls, 1),
                edge("a", "seed", EdgeKind::Calls, 2),
            ],
        );
        let exact = fixture.impact("seed", 3, 1);
        assert_eq!(names(&exact), vec!["a"]);
        assert_eq!(exact["traversal"]["exhausted"], true);
        fixture
            .facts
            .store
            .upsert_edge(&edge("b", "seed", EdgeKind::Calls, 3))
            .unwrap();
        let cutoff = fixture.impact("seed", 3, 1);
        assert_eq!(names(&cutoff), vec!["a"]);
        assert_eq!(cutoff["traversal"]["node_limit_reached"], true);
        assert_eq!(cutoff["traversal"]["edges_examined"], 3);
        assert_eq!(cutoff["truncated"], true);
    }

    #[test]
    fn impact_edge_work_limit_bounds_repeated_occurrences_and_exact_exhaustion() {
        let fixture = synthetic();
        let edges = (1..=EDGE_WORK_LIMIT as u32)
            .map(|line| edge("a", "seed", EdgeKind::Calls, line))
            .collect::<Vec<_>>();
        seed(&fixture, &["seed", "a", "b"], &edges);
        let exact = fixture.impact("seed", 3, 20);
        assert_eq!(exact["traversal"]["edges_examined"], EDGE_WORK_LIMIT);
        assert_eq!(exact["traversal"]["exhausted"], true);
        fixture
            .facts
            .store
            .upsert_edge(&edge("b", "seed", EdgeKind::Calls, 1))
            .unwrap();
        assert_eq!(
            fixture
                .facts
                .store
                .get_confirmed_impact_edges("seed", false, 11)
                .unwrap()
                .len(),
            11
        );
        let cutoff = fixture.impact("seed", 3, 20);
        assert_eq!(names(&cutoff), vec!["a"]);
        assert_eq!(cutoff["traversal"]["edges_examined"], EDGE_WORK_LIMIT);
        assert_eq!(cutoff["traversal"]["edge_limit_reached"], true);
        assert_eq!(cutoff["traversal"]["exhausted"], false);
        assert_eq!(cutoff["traversal"]["node_limit_reached"], false);
    }

    #[test]
    fn impact_high_fanout_clamps_and_reports_output_limit() {
        let fixture = synthetic();
        let nodes = (0..100)
            .map(|i| node(&format!("caller{i:03}"), NodeKind::Function, "fixture.go"))
            .collect::<Vec<_>>();
        let edges = nodes
            .iter()
            .map(|node| edge(&node.id, "seed", EdgeKind::Calls, 1))
            .collect::<Vec<_>>();
        seed(&fixture, &["seed"], &[]);
        fixture.facts.store.upsert_nodes(&nodes).unwrap();
        fixture.facts.store.upsert_edges(&edges).unwrap();
        let result = fixture.impact("seed", 10, usize::MAX);
        assert_eq!(names(&result).len(), 50);
        assert_eq!(result["max_depth"], 10);
        assert_eq!(result["bounded_by"], 50);
        assert_eq!(result["traversal"]["node_limit_reached"], true);
        assert_eq!(result["traversal"]["edges_examined"], 51);
        let minimum = fixture.impact("seed", 1, 0);
        assert_eq!(minimum["max_depth"], 1);
        assert_eq!(minimum["bounded_by"], 1);
    }

    #[test]
    fn impact_rejects_invalid_depth_before_indexing_or_refresh() {
        let repository = tempdir().unwrap();
        let state = tempdir().unwrap();
        fs::write(
            repository.path().join("fixture.go"),
            "package fixture\nfunc seed() {}\n",
        )
        .unwrap();
        let facts = CodeFacts::open_with_lsp(
            repository.path(),
            state.path().join("facts.sqlite"),
            LspMode::Off,
        )
        .unwrap();
        let unopened_generation = facts.store.generation().unwrap();
        for depth in [0, 11] {
            let error = facts
                .impact(ImpactOptions {
                    symbol: "seed",
                    file_path: None,
                    max_depth: Some(depth),
                    limit: None,
                })
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "'max_depth' must be an integer from 1 to 10"
            );
            assert!(facts.store.get_file_hashes().unwrap().is_empty());
            assert!(facts.store.get_nodes_by_name("seed").unwrap().is_empty());
            assert_eq!(facts.store.generation().unwrap(), unopened_generation);
        }
        let first = facts
            .impact(ImpactOptions {
                symbol: "seed",
                file_path: None,
                max_depth: None,
                limit: None,
            })
            .unwrap();
        let original_hash = facts.store.get_file_hash("fixture.go").unwrap();
        fs::write(
            repository.path().join("fixture.go"),
            "package fixture\nfunc seed() {}\nfunc added() {}\n",
        )
        .unwrap();
        let error = facts
            .impact(ImpactOptions {
                symbol: "seed",
                file_path: None,
                max_depth: Some(11),
                limit: None,
            })
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "'max_depth' must be an integer from 1 to 10"
        );
        assert_eq!(
            facts.store.get_file_hash("fixture.go").unwrap(),
            original_hash
        );
        assert!(facts.store.get_nodes_by_name("added").unwrap().is_empty());
        assert_eq!(
            facts.store.generation().unwrap(),
            first["freshness"]["generation"].as_i64().unwrap()
        );
        let refreshed = facts
            .impact(ImpactOptions {
                symbol: "seed",
                file_path: None,
                max_depth: Some(1),
                limit: None,
            })
            .unwrap();
        assert!(
            refreshed["freshness"]["generation"].as_i64().unwrap()
                > first["freshness"]["generation"].as_i64().unwrap()
        );
    }

    #[test]
    fn impact_refreshes_changed_source_hash_and_reachable_symbols() {
        let before = "package fixture\nfunc leaf() {}\nfunc from() { leaf() }\n";
        let after = "package fixture\nfunc leaf() {}\nfunc from() { nope() }\n";
        assert_eq!(before.len(), after.len());
        let fixture = Fixture::new(&[("fixture.go", before)]);
        let first = fixture.impact("leaf", 3, 20);
        let unchanged = fixture.impact("leaf", 3, 20);
        assert_eq!(
            first["freshness"]["generation"],
            unchanged["freshness"]["generation"]
        );
        let path = fixture.repository.path().join("fixture.go");
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, after).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let second = fixture.impact("leaf", 3, 20);
        assert_eq!(names(&first), vec!["from"]);
        assert!(names(&second).is_empty());
        assert_ne!(
            first["freshness"]["generation"],
            second["freshness"]["generation"]
        );
        assert_eq!(
            second["definition"]["evidence"]["source_hash"],
            hex::encode(Sha256::digest(after))
        );
    }
}
