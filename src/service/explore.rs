//! Budgeted repository orientation and task-to-source evidence for agents.
//!
//! Retrieval is lexical candidate selection. Source excerpts remain attributable
//! to current file hashes; ranking never changes relationship confidence.

mod definitions;
mod sites;
mod state;
mod test_scopes;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{path_matches_prefix, CodeFacts, Freshness};
use crate::error::{CodeFactsError, Result};
use crate::graph::retrieval::{query_terms, SourceMatch, MAX_QUERY_CHARS};
use crate::graph::store::{detect_is_test_node, GraphStore};
use crate::types::{CodeNode, EdgeKind, Language, NodeKind, RustImplOwnerKey};

const DEFAULT_BYTES: usize = 24_000;
const MIN_BYTES: usize = 2_000;
const MAX_BYTES: usize = 32_000;
const MAX_MANIFEST_BYTES: u64 = 128 * 1024;

#[derive(Debug, Default)]
pub struct ExploreOptions<'a> {
    pub query: Option<&'a str>,
    pub path_prefix: Option<&'a str>,
    pub file_path: Option<&'a str>,
    pub start_line: Option<u32>,
    pub reads: Option<&'a [ExploreRead]>,
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExploreRead {
    pub file_path: String,
    pub start_line: Option<u32>,
    pub end_line: Option<u32>,
}

pub(super) struct Source {
    hash: String,
    pub(super) text: String,
}

#[derive(Clone)]
struct Excerpt {
    path: String,
    start: u32,
    end: u32,
    reason: String,
    node_id: Option<String>,
    focus: u32,
}

/// A rendering range, never a graph node or a symbol selector. Only the
/// already-admitted members contribute source shares to an impl card.
struct SourceCard {
    anchor: Excerpt,
    additional_anchors: Vec<Excerpt>,
    deferred: bool,
    impl_range: Option<(u32, u32, u32, u32)>,
    weight: usize,
}

fn plan_source_cards(
    cards: Vec<(Excerpt, bool)>,
    by_id: &HashMap<&str, &CodeNode>,
) -> Vec<SourceCard> {
    let mut planned = Vec::<SourceCard>::new();
    let mut owners = HashMap::<RustImplOwnerKey, usize>::new();
    for (anchor, deferred) in cards {
        let owner = anchor
            .node_id
            .as_deref()
            .and_then(|id| by_id.get(id))
            .and_then(|node| node.rust_impl.as_ref().map(|owner| (node, owner)));
        let impl_range = owner.map(|(_, owner)| {
            (
                owner.start_line,
                owner.start_column,
                owner.end_line,
                owner.end_column,
            )
        });
        if let Some((node, owner)) = owner {
            let key = owner.owner_key(&node.file_path);
            if let Some(&index) = owners.get(&key) {
                planned[index].additional_anchors.push(anchor);
                planned[index].weight += 1;
                planned[index].deferred &= deferred;
                continue;
            }
            owners.insert(key, planned.len());
        }
        planned.push(SourceCard {
            anchor,
            additional_anchors: Vec::new(),
            deferred,
            impl_range,
            weight: 1,
        });
    }
    planned
}

/// One exploration request's hydrated graph; complete files preserve owner checks.
#[derive(Default)]
struct NodeCatalog {
    nodes: Vec<CodeNode>,
    by_id: HashMap<String, usize>,
    loaded_files: HashSet<String>,
    #[cfg(test)]
    hydrated_rows: usize,
}

impl NodeCatalog {
    /// The store's complete snapshot already has canonical order and unique IDs.
    fn from_all_nodes(nodes: Vec<CodeNode>) -> Self {
        let by_id = nodes
            .iter()
            .enumerate()
            .map(|(index, node)| (node.id.clone(), index))
            .collect();
        let loaded_files = nodes.iter().map(|node| node.file_path.clone()).collect();
        Self {
            #[cfg(test)]
            hydrated_rows: nodes.len(),
            nodes,
            by_id,
            loaded_files,
        }
    }

    fn insert(&mut self, nodes: Vec<CodeNode>) {
        #[cfg(test)]
        {
            self.hydrated_rows += nodes.len();
        }
        for node in nodes {
            if !self.by_id.contains_key(&node.id) {
                self.by_id.insert(node.id.clone(), self.nodes.len());
                self.nodes.push(node);
            }
        }
        self.nodes.sort_by(|a, b| {
            (&a.file_path, a.start_line, a.start_column, &a.id).cmp(&(
                &b.file_path,
                b.start_line,
                b.start_column,
                &b.id,
            ))
        });
        self.by_id = self
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.id.clone(), i))
            .collect();
    }

    fn load_ids(&mut self, store: &GraphStore, ids: &[String]) -> Result<()> {
        let missing: Vec<_> = ids
            .iter()
            .filter(|id| !self.by_id.contains_key(*id))
            .cloned()
            .collect();
        if !missing.is_empty() {
            self.insert(store.get_nodes_by_ids(&missing)?);
        }
        Ok(())
    }

    fn load_files(&mut self, store: &GraphStore, files: &[String]) -> Result<()> {
        let missing: Vec<_> = files
            .iter()
            .filter(|file| !self.loaded_files.contains(*file))
            .cloned()
            .collect();
        if !missing.is_empty() {
            self.insert(store.get_nodes_by_files(&missing)?);
            self.loaded_files.extend(missing);
        }
        Ok(())
    }

    fn get(&self, id: &str) -> Option<&CodeNode> {
        self.by_id.get(id).map(|index| &self.nodes[*index])
    }
}

impl CodeFacts {
    /// A single text response avoids serializing the same source into both MCP
    /// text and structuredContent. max_bytes bounds the rendered UTF-8 response.
    pub fn explore(&self, options: ExploreOptions<'_>) -> Result<String> {
        let budget = options.max_bytes.unwrap_or(DEFAULT_BYTES);
        if !(MIN_BYTES..=MAX_BYTES).contains(&budget) {
            return Err(CodeFactsError::Mcp(format!(
                "max_bytes must be between {MIN_BYTES} and {MAX_BYTES}"
            )));
        }
        if options.start_line.is_some() && options.file_path.is_none() {
            return Err(CodeFactsError::Mcp("start_line requires file_path".into()));
        }
        if options.start_line == Some(0) {
            return Err(CodeFactsError::Mcp("start_line must be positive".into()));
        }
        if options.file_path.is_some() && (options.query.is_some() || options.path_prefix.is_some())
        {
            return Err(CodeFactsError::Mcp(explore_mode_conflict(&options)));
        }
        if let Some(reads) = options.reads {
            if reads.is_empty() || reads.len() > 8 {
                return Err(CodeFactsError::Mcp(
                    "reads must contain 1 to 8 ranges".into(),
                ));
            }
            if options.query.is_some()
                || options.path_prefix.is_some()
                || options.file_path.is_some()
                || options.start_line.is_some()
            {
                return Err(CodeFactsError::Mcp(explore_mode_conflict(&options)));
            }
        }
        let scope = options
            .path_prefix
            .map(|p| self.normalized_path_prefix(p))
            .transpose()?
            .flatten();
        let freshness = self.refresh()?;
        let hashes = self.store.get_file_hashes()?;
        let mut output = header(&freshness, budget);
        let mut sources = HashMap::<String, Source>::new();
        let mut gaps = Vec::new();

        let single_read = options.file_path.map(|file| ExploreRead {
            file_path: file.into(),
            start_line: options.start_line,
            end_line: None,
        });
        let reads_are_batch = options.reads.is_some();
        if let Some(reads) = options
            .reads
            .or_else(|| single_read.as_ref().map(std::slice::from_ref))
        {
            let mut excerpts = Vec::new();
            let mut eof_notes = Vec::new();
            let mut unindexed_notes = Vec::new();
            let mut unavailable = Vec::new();
            for (index, read) in reads.iter().enumerate() {
                let path = self.relative_path(&read.file_path)?;
                let start = read.start_line.unwrap_or(1);
                if start == 0 || read.end_line.is_some_and(|end| end == 0 || start > end) {
                    return Err(CodeFactsError::Mcp(
                        format!("invalid source range for {path}: use positive start_line and end_line with start_line <= end_line"),
                    ));
                }
                if !hashes.contains_key(&path) && !is_manifest(&path) {
                    let field = if reads_are_batch {
                        format!("reads[{index}].file_path")
                    } else {
                        "file_path".to_string()
                    };
                    if reads.len() == 1 {
                        return Err(CodeFactsError::Mcp(format!(
                            "{field} ({path:?}) must name indexed source or a package manifest"
                        )));
                    }
                    unavailable.push(index);
                    unindexed_notes.push(format!("{field} ({path:?})"));
                    continue;
                }
                let source =
                    self.exploration_source(&path, hashes.get(&path).map(String::as_str))?;
                let file_end = source.text.lines().count() as u32;
                if start > file_end {
                    unavailable.push(index);
                    eof_notes.push(format!(
                        "{path}: start_line {start} is past EOF {file_end}; requested range unavailable"
                    ));
                    continue;
                }
                let requested_end = read.end_line.unwrap_or(file_end);
                let end = requested_end.min(file_end);
                if requested_end > file_end {
                    eof_notes.push(format!(
                        "{path}: requested end_line {requested_end} clipped to EOF {file_end}; available range {start}-{end}"
                    ));
                }
                sources.insert(path.clone(), source);
                excerpts.push(Excerpt {
                    path,
                    start,
                    end,
                    reason: "focused source".into(),
                    node_id: None,
                    focus: start,
                });
            }
            if excerpts.is_empty() {
                let mut reasons = eof_notes;
                if !unindexed_notes.is_empty() {
                    reasons.push(format!(
                        "{} must name indexed source or a package manifest",
                        unindexed_notes.join(", ")
                    ));
                }
                return Err(CodeFactsError::Mcp(format!(
                    "no readable source ranges: {}",
                    reasons.join("; ")
                )));
            }
            if reads_are_batch && reads.len() > 1 && !unavailable.is_empty() {
                let _ = writeln!(
                    output,
                    "Batch reads: {} requested; {} verified ranges; unavailable indexes: {unavailable:?}.",
                    reads.len(), excerpts.len()
                );
            }
            render_read_notes(
                &mut output,
                "Unavailable input paths (must name indexed source or a package manifest)",
                &unindexed_notes,
                budget,
            );
            render_read_notes(&mut output, "EOF notes", &eof_notes, budget);
            render_excerpts(&mut output, excerpts, &sources, budget, false);
            return Ok(finish(output, budget));
        }

        let mut catalog = NodeCatalog::default();
        let manifests = self.exploration_manifests(&hashes)?;
        let scoped_files: BTreeSet<_> = hashes
            .keys()
            .chain(manifests.iter())
            .filter(|p| {
                scope
                    .as_deref()
                    .is_none_or(|scope| path_matches_prefix(p, scope))
            })
            .cloned()
            .collect();
        let _ = writeln!(
            output,
            "Scope: {} | {} indexed source/manifest files",
            scope.as_deref().unwrap_or("."),
            scoped_files.len()
        );

        let mut ranked_candidates = Vec::new();
        // Retrieval maintenance may write. Begin one shared owner-hydration
        // snapshot only after those writes, and retain it through rendering.
        let _read_scope;
        let excerpts = if let Some(query) = options.query {
            let terms = query_terms(query);
            if terms.is_empty() {
                return Err(CodeFactsError::Mcp(
                    "query needs at least one searchable code or behavior term".into(),
                ));
            }
            let indexed = self.store.retrieval_hashes()?;
            let current: HashSet<_> = hashes.keys().chain(manifests.iter()).cloned().collect();
            for path in indexed.keys().filter(|p| !current.contains(*p)) {
                self.store.delete_retrieval_source(path)?;
            }
            // Refresh canonical source facts first. Only changed source is read
            // again to update this derived index; manifests are read directly.
            for path in &current {
                if !is_manifest(path) && indexed.get(path) == hashes.get(path) {
                    continue;
                }
                match self.exploration_source(path, hashes.get(path).map(String::as_str)) {
                    Ok(source) => {
                        if indexed.get(path) != Some(&source.hash) {
                            self.store
                                .upsert_retrieval_source(path, &source.hash, &source.text)?;
                        }
                        if is_manifest(path) {
                            sources.insert(path.clone(), source);
                        }
                    }
                    Err(error) => {
                        self.store.delete_retrieval_source(path)?;
                        gaps.push(format!("{path}: {error}"));
                    }
                }
            }
            let hits = self.store.search_retrieval(query, scope.as_deref(), 96)?;
            _read_scope = self.store.read_scope()?;
            catalog.load_files(
                &self.store,
                &hits
                    .iter()
                    .map(|hit| hit.file_path.clone())
                    .collect::<Vec<_>>(),
            )?;
            self.task_excerpts(
                &hits,
                &terms,
                &query_identifiers(query),
                &catalog.nodes,
                &hashes,
                &mut sources,
                &mut gaps,
                &mut ranked_candidates,
            )?
        } else {
            _read_scope = self.store.read_scope()?;
            catalog = NodeCatalog::from_all_nodes(self.store.get_all_nodes()?);
            self.orientation_excerpts(
                &catalog.nodes,
                &scoped_files,
                &hashes,
                &mut sources,
                &mut output,
                &mut gaps,
            )?
        };
        let excerpts = self.related_excerpts(
            excerpts,
            &mut catalog,
            &scoped_files,
            &query_terms(options.query.unwrap_or("")),
            &hashes,
            &mut sources,
            &mut gaps,
        )?;
        if !gaps.is_empty() {
            let _ = writeln!(
                output,
                "Source gaps ({}): {}",
                gaps.len(),
                gaps.iter().take(3).cloned().collect::<Vec<_>>().join("; ")
            );
        }
        if excerpts.is_empty() {
            let message = "No matching verified source excerpts. Refine the query or path scope; this does not establish absence.\n";
            if let Some(query) = options.query {
                card_query_echo(&mut output, &query_terms(query), budget, message.len());
            }
            output.push_str(message);
        } else if let Some(query) = options.query {
            render_cards(
                &mut output,
                card_sequence(excerpts, ranked_candidates),
                &catalog.nodes,
                &query_terms(query),
                &sources,
                budget,
            )?;
        } else {
            render_excerpts(&mut output, excerpts, &sources, budget, true);
        }
        Ok(finish(output, budget))
    }

    pub(super) fn exploration_source(
        &self,
        path: &str,
        expected_hash: Option<&str>,
    ) -> Result<Source> {
        let canonical = self.root.join(path).canonicalize()?;
        if !canonical.starts_with(&self.root) {
            return Err(CodeFactsError::Other(
                "source resolves outside the selected repository".into(),
            ));
        }
        if is_manifest(path) && fs::metadata(&canonical)?.len() > MAX_MANIFEST_BYTES {
            return Err(CodeFactsError::Other(
                "package manifest exceeds 128 KiB".into(),
            ));
        }
        let text = fs::read_to_string(canonical)?;
        let hash = hex::encode(Sha256::digest(text.as_bytes()));
        if expected_hash.is_some_and(|expected| expected != hash) {
            return Err(CodeFactsError::Other(
                "source changed after refresh; retry the query".into(),
            ));
        }
        Ok(Source { hash, text })
    }

    fn exploration_manifests(&self, hashes: &HashMap<String, String>) -> Result<BTreeSet<String>> {
        let mut directories = BTreeSet::from([String::new()]);
        for path in hashes.keys() {
            let mut directory = std::path::Path::new(path).parent();
            while let Some(parent) = directory {
                directories.insert(parent.to_string_lossy().replace('\\', "/"));
                directory = parent.parent();
            }
        }
        let mut manifests = BTreeSet::new();
        for directory in directories {
            for name in ["package.json", "Cargo.toml"] {
                let path = if directory.is_empty() {
                    name.to_string()
                } else {
                    format!("{directory}/{name}")
                };
                if self.root.join(&path).is_file() {
                    manifests.insert(path);
                }
            }
        }
        Ok(manifests)
    }

    #[allow(clippy::too_many_arguments)] // Shares one verified source and selection state.
    fn task_excerpts(
        &self,
        hits: &[SourceMatch],
        terms: &[String],
        mentioned_identifiers: &HashSet<String>,
        nodes: &[CodeNode],
        hashes: &HashMap<String, String>,
        sources: &mut HashMap<String, Source>,
        gaps: &mut Vec<String>,
        ranked_candidates: &mut Vec<Excerpt>,
    ) -> Result<Vec<Excerpt>> {
        let mut ranked = Vec::new();
        let mut seen = HashSet::new();
        let mut by_file = HashMap::<&str, Vec<&CodeNode>>::new();
        for node in nodes {
            by_file.entry(&node.file_path).or_default().push(node);
        }
        // Recall windows nominate whole owners; overlapping hits never multiply
        // the rank or source payload of one definition.
        for (rank, hit) in hits.iter().enumerate() {
            if !self.load_exploration_source(&hit.file_path, hashes, sources, gaps) {
                continue;
            }
            // Parser columns include CR bytes and can end on the final empty row.
            let lines: Vec<_> = sources[&hit.file_path].text.split('\n').collect();
            let file_nodes = by_file
                .get(hit.file_path.as_str())
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let owners = file_nodes.iter().filter(|n| {
                if n.start_line > hit.end_line || n.end_line < hit.start_line {
                    return false;
                }
                if explicit_variable_container(n, mentioned_identifiers) {
                    return true;
                }
                !matches!(
                    n.kind,
                    NodeKind::Variable | NodeKind::Module | NodeKind::Namespace
                ) && (matches!(n.kind, NodeKind::Function | NodeKind::Method)
                    || !file_nodes.iter().any(|child| {
                        child.id != n.id
                            && child.start_line >= n.start_line
                            && child.end_line <= n.end_line
                            && (matches!(child.kind, NodeKind::Function | NodeKind::Method)
                                || (n.kind == NodeKind::Heading && child.kind == NodeKind::Heading))
                            && child.start_line <= hit.end_line
                            && child.end_line >= hit.start_line
                    }))
            });
            let mut found = false;
            for node in owners {
                let Some(body) = owner_source(&lines, node) else {
                    gaps.push(format!(
                        "{}:{}-{}: invalid source span for {} {}",
                        node.file_path,
                        node.start_line,
                        node.end_line,
                        node.kind.as_str(),
                        node.name
                    ));
                    continue;
                };
                let score = line_score(&body, terms);
                if score == 0 {
                    continue;
                }
                found = true;
                if !seen.insert(node.id.clone()) {
                    continue;
                }
                let focus = best_line(&lines, node.start_line, node.end_line, terms);
                let role = if detect_is_test_node(node) {
                    "test"
                } else {
                    source_role(&node.file_path)
                };
                let named = line_score(&node.name, terms);
                ranked.push((
                    role != "implementation",
                    score + named,
                    rank,
                    Excerpt {
                        path: node.file_path.clone(),
                        start: node.start_line,
                        end: node.end_line,
                        focus,
                        node_id: Some(node.id.clone()),
                        reason: format!(
                            "{role}; complete {} {}; lexical candidate",
                            node.kind.as_str(),
                            node.name
                        ),
                    },
                ));
            }
            if !found && seen.insert(format!("{}:{}", hit.file_path, hit.start_line)) {
                ranked.push((
                    source_role(&hit.file_path) != "implementation",
                    0,
                    rank,
                    Excerpt {
                        path: hit.file_path.clone(),
                        start: hit.start_line,
                        end: hit.end_line,
                        focus: best_line(&lines, hit.start_line, hit.end_line, terms),
                        node_id: None,
                        reason: format!(
                            "{}; lexical range (owner unavailable)",
                            source_role(&hit.file_path)
                        ),
                    },
                ));
            }
        }
        ranked.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        ranked_candidates.extend(ranked.iter().map(|(_, _, _, e)| e.clone()));
        let mut per_file = HashMap::<String, usize>::new();
        let mut per_role = HashMap::<String, usize>::new();
        Ok(ranked
            .into_iter()
            .filter_map(|(_, _, _, excerpt)| {
                let role = if excerpt.reason.starts_with("test") {
                    "test"
                } else {
                    source_role(&excerpt.path)
                };
                let role_count = per_role.entry(role.into()).or_default();
                let cap = if role == "implementation" { 12 } else { 2 };
                if *role_count >= cap {
                    return None;
                }
                let count = per_file.entry(excerpt.path.clone()).or_default();
                if *count >= 8 {
                    None
                } else {
                    *count += 1;
                    *role_count += 1;
                    Some(excerpt)
                }
            })
            .take(24)
            .collect())
    }

    fn load_exploration_source(
        &self,
        path: &str,
        hashes: &HashMap<String, String>,
        sources: &mut HashMap<String, Source>,
        gaps: &mut Vec<String>,
    ) -> bool {
        if sources.contains_key(path) {
            return true;
        }
        match self.exploration_source(path, hashes.get(path).map(String::as_str)) {
            Ok(source) => {
                sources.insert(path.into(), source);
                true
            }
            Err(error) => {
                gaps.push(format!("{path}: {error}"));
                false
            }
        }
    }

    #[allow(clippy::too_many_arguments)] // Shares one refreshed source snapshot and selection state.
    fn related_excerpts(
        &self,
        seeds: Vec<Excerpt>,
        catalog: &mut NodeCatalog,
        files: &BTreeSet<String>,
        terms: &[String],
        hashes: &HashMap<String, String>,
        sources: &mut HashMap<String, Source>,
        gaps: &mut Vec<String>,
    ) -> Result<Vec<Excerpt>> {
        let mut selected = Vec::new();
        let mut seen = HashSet::new();
        // Leading implementation owners plus bounded two-step source context.
        // Other recalled owners remain available after connected candidates.
        let (primary, remaining): (Vec<_>, Vec<_>) =
            seeds.into_iter().enumerate().partition(|(i, e)| {
                *i < 4 && !e.reason.starts_with("test") && !e.reason.starts_with("documentation")
            });
        for (_, excerpt) in primary {
            add_excerpt(&mut selected, &mut seen, excerpt);
        }
        let mut frontier: Vec<_> = selected.iter().filter_map(|e| e.node_id.clone()).collect();
        for _ in 0..2 {
            if selected.len() >= 12 || frontier.is_empty() {
                break;
            }
            catalog.load_ids(&self.store, &frontier)?;
            let owner_files: Vec<_> = frontier
                .iter()
                .filter_map(|id| catalog.get(id).map(|node| node.file_path.clone()))
                .collect();
            catalog.load_files(&self.store, &owner_files)?;
            let mut calls = HashMap::new();
            let mut target_ids = Vec::new();
            for id in &frontier {
                let edges = self
                    .store
                    .get_out_edges(id, Some(EdgeKind::Calls.as_str()))?;
                target_ids.extend(
                    edges
                        .iter()
                        .filter(|edge| {
                            edge.metadata
                                .as_ref()
                                .and_then(|m| m.get("confidence"))
                                .is_none_or(|c| c != "heuristic")
                        })
                        .map(|edge| edge.target.clone()),
                );
                calls.insert(id.clone(), edges);
            }
            catalog.load_ids(&self.store, &target_ids)?;
            let mut next = Vec::new();
            for id in frontier {
                if selected.len() >= 12 {
                    break;
                }
                let Some(owner) = catalog.get(&id) else {
                    continue;
                };
                let mut neighbors = Vec::new();
                for edge in &calls[&id] {
                    let heuristic = edge
                        .metadata
                        .as_ref()
                        .and_then(|m| m.get("confidence"))
                        .is_some_and(|c| c == "heuristic");
                    if !heuristic {
                        if let Some(node) = catalog.get(&edge.target).filter(|n| {
                            matches!(
                                n.kind,
                                NodeKind::Function | NodeKind::Method | NodeKind::Class
                            )
                        }) {
                            neighbors.push((
                                false,
                                edge.line,
                                node,
                                format!("direct static callee at {}:{}", edge.file_path, edge.line),
                            ));
                            continue;
                        }
                    }
                    if edge
                        .metadata
                        .as_ref()
                        .and_then(|m| m.get("call_form"))
                        .is_none_or(|r| r != "member")
                    {
                        continue;
                    }
                    if let Some(name) = edge.target_name.as_deref() {
                        let name = name
                            .rsplit(['.', ':'])
                            .find(|part| !part.is_empty())
                            .unwrap_or(name);
                        for node in catalog.nodes.iter().filter(|n| {
                            n.file_path == owner.file_path
                                && n.name == name
                                && matches!(n.kind, NodeKind::Function | NodeKind::Method)
                        }) {
                            neighbors.push((
                                true,
                                edge.line,
                                node,
                                format!(
                                    "name-matched source candidate at {}:{}; receiver unresolved",
                                    edge.file_path, edge.line
                                ),
                            ));
                        }
                    }
                }
                neighbors.sort_by(|a, b| {
                    let relevance = |n: &CodeNode| {
                        line_score(
                            &format!(
                                "{} {} {}",
                                n.name,
                                n.file_path,
                                n.body.as_deref().unwrap_or("")
                            ),
                            terms,
                        )
                    };
                    relevance(b.2)
                        .cmp(&relevance(a.2))
                        .then_with(|| a.0.cmp(&b.0))
                        .then_with(|| a.1.cmp(&b.1))
                        .then_with(|| a.2.id.cmp(&b.2.id))
                });
                let mut unique_neighbors = HashSet::new();
                for (_, _, node, reason) in neighbors
                    .into_iter()
                    .filter(|(_, _, node, _)| {
                        !seen.contains(&node.id) && unique_neighbors.insert(node.id.clone())
                    })
                    .take(3)
                    .collect::<Vec<_>>()
                {
                    if selected.len() >= 12 {
                        break;
                    }
                    if !files.contains(&node.file_path)
                        || detect_is_test_node(node)
                        || !self.load_exploration_source(&node.file_path, hashes, sources, gaps)
                    {
                        continue;
                    }
                    if add_excerpt(&mut selected, &mut seen, node_excerpt(node, reason)) {
                        next.push(node.id.clone());
                    }
                }
            }
            frontier = next;
        }
        let (support, implementation): (Vec<_>, Vec<_>) =
            remaining.into_iter().partition(|(_, e)| {
                e.reason.starts_with("test") || e.reason.starts_with("documentation")
            });
        for (_, excerpt) in support.into_iter().take(3).chain(implementation) {
            add_excerpt(&mut selected, &mut seen, excerpt);
        }
        selected.truncate(36);
        Ok(selected)
    }

    fn orientation_excerpts(
        &self,
        nodes: &[CodeNode],
        files: &BTreeSet<String>,
        hashes: &HashMap<String, String>,
        sources: &mut HashMap<String, Source>,
        output: &mut String,
        gaps: &mut Vec<String>,
    ) -> Result<Vec<Excerpt>> {
        let mut modules = BTreeMap::<String, usize>::new();
        for file in files {
            let parent = file
                .rsplit_once('/')
                .map(|(parent, _)| parent)
                .unwrap_or(".");
            *modules.entry(parent.into()).or_default() += 1;
        }
        let mut modules: Vec<_> = modules.into_iter().collect();
        modules.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        output.push_str("\nDirectories (structural groups, not inferred responsibilities):\n");
        for (directory, count) in modules.iter().take(6) {
            let _ = writeln!(output, "{directory}/: {count} files");
        }
        if modules.len() > 6 {
            let _ = writeln!(
                output,
                "... {} more directories; narrow path_prefix.",
                modules.len() - 6
            );
        }

        let mut ranked: Vec<_> = files
            .iter()
            .map(|path| (entry_priority(path), path))
            .collect();
        ranked.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.matches('/').count().cmp(&b.1.matches('/').count()))
                .then_with(|| a.1.cmp(b.1))
        });
        let mut selected = Vec::new();
        let mut role_counts = HashMap::<&str, usize>::new();
        for (priority, path) in ranked {
            if priority == 0 || selected.len() == 8 {
                break;
            }
            let role = source_role(path);
            let cap = if role == "manifest" {
                2
            } else if role == "documentation" {
                1
            } else {
                5
            };
            let count = role_counts.entry(role).or_default();
            if *count < cap {
                selected.push(path.clone());
                *count += 1;
            }
        }
        let mut excerpts = Vec::new();
        output.push_str("\nReading map (entry conventions and manifest evidence):\n");
        for path in &selected {
            let _ = writeln!(output, "{path} [{}]", source_role(path));
            match self.exploration_source(path, hashes.get(path).map(String::as_str)) {
                Ok(source) => {
                    let line_count = source.text.lines().count() as u32;
                    sources.insert(path.clone(), source);
                    let entry_nodes: Vec<_> = nodes
                        .iter()
                        .filter(|n| {
                            &n.file_path == path
                                && matches!(n.kind, NodeKind::Function | NodeKind::Method)
                                && !n.is_local
                                && !detect_is_test_node(n)
                        })
                        .take(3)
                        .collect();
                    if source_role(path) == "implementation" && !entry_nodes.is_empty() {
                        for node in entry_nodes {
                            excerpts.push(node_excerpt(
                                node,
                                "entry convention; complete source definition".into(),
                            ));
                        }
                    } else if line_count > 0 {
                        excerpts.push(Excerpt {
                            path: path.clone(),
                            start: 1,
                            end: line_count.min(if is_manifest(path) { 45 } else { 36 }),
                            reason: format!("{}; entry/overview source range", source_role(path)),
                            node_id: None,
                            focus: 1,
                        });
                    }
                }
                Err(error) => gaps.push(format!("{path}: {error}")),
            }
        }
        let node_files: HashMap<_, _> = nodes
            .iter()
            .map(|n| (n.id.as_str(), n.file_path.as_str()))
            .collect();
        let selected_set: HashSet<_> = selected.iter().map(String::as_str).collect();
        let mut dependencies = BTreeSet::new();
        for edge in self
            .store
            .get_all_edges()?
            .iter()
            .filter(|e| e.kind == EdgeKind::Imports)
        {
            let Some(target) = node_files.get(edge.target.as_str()) else {
                continue;
            };
            if edge.file_path != *target && selected_set.contains(edge.file_path.as_str()) {
                dependencies.insert(format!("{}:{} -> {}", edge.file_path, edge.line, target));
            }
        }
        if !dependencies.is_empty() {
            output.push_str("\nIndexed import destinations (static):\n");
            for dependency in dependencies.iter().take(12) {
                let _ = writeln!(output, "{dependency}");
            }
            if dependencies.len() > 12 {
                output.push_str("... more imports omitted.\n");
            }
        }
        excerpts.sort_by_key(|e| match source_role(&e.path) {
            "implementation" => 0,
            "manifest" => 1,
            _ => 2,
        });
        Ok(excerpts)
    }
}

fn header(freshness: &Freshness, budget: usize) -> String {
    let mut output = format!("CodeFacts exploration\nRoot: {}\nFreshness: {} | generation {} | UTF-8 response budget {} bytes\n", freshness.repository_root, freshness.status, freshness.generation, budget);
    if freshness.status == "partial" {
        let omitted = freshness.files_too_large
            + freshness.files_unreadable
            + freshness.files_parse_failed
            + freshness.files_extract_failed;
        writeln!(
            output,
            "Index omissions: {omitted} files | too_large={} | unreadable={} | parse_failed={} | extract_failed={}",
            freshness.files_too_large,
            freshness.files_unreadable,
            freshness.files_parse_failed,
            freshness.files_extract_failed,
        )
        .unwrap();
    }
    output
}

fn explore_mode_conflict(options: &ExploreOptions<'_>) -> String {
    let fields = [
        (options.query.is_some(), "query"),
        (options.path_prefix.is_some(), "path_prefix"),
        (options.file_path.is_some(), "file_path"),
        (options.start_line.is_some(), "start_line"),
        (options.reads.is_some(), "reads"),
    ]
    .into_iter()
    .filter_map(|(supplied, field)| supplied.then_some(field))
    .collect::<Vec<_>>()
    .join(", ");

    format!(
        "Choose one explore mode: discovery (query/path_prefix), focused read (file_path with optional start_line), or batch read (reads). Supplied: {fields}."
    )
}

fn is_manifest(path: &str) -> bool {
    matches!(path.rsplit('/').next(), Some("package.json" | "Cargo.toml"))
}

fn source_role(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if is_manifest(path) {
        "manifest"
    } else if lower.ends_with(".md") || lower.ends_with(".mdx") {
        "documentation"
    } else if lower
        .split('/')
        .any(|part| matches!(part, "test" | "tests" | "__tests__" | "spec" | "specs"))
        || lower.contains(".test.")
        || lower.contains(".spec.")
        || lower.contains("_test.")
    {
        "test"
    } else {
        "implementation"
    }
}

fn entry_priority(path: &str) -> usize {
    let name = path.rsplit('/').next().unwrap_or(path);
    if is_manifest(path) {
        100
    } else if name.eq_ignore_ascii_case("README.md") {
        90
    } else if matches!(
        name,
        "lib.rs" | "main.rs" | "index.ts" | "index.js" | "index.mjs" | "mod.rs"
    ) && source_role(path) == "implementation"
    {
        80
    } else if source_role(path) == "implementation" {
        10
    } else {
        0
    }
}

fn line_score(line: &str, terms: &[String]) -> usize {
    let lower = crate::graph::retrieval::normalize_words(line);
    let words: HashSet<_> = lower.split_whitespace().collect();
    terms
        .iter()
        .filter(|term| words.contains(term.as_str()))
        .count()
}

fn best_line(lines: &[&str], start: u32, end: u32, terms: &[String]) -> u32 {
    (start..=end)
        .filter_map(|line| {
            lines
                .get(line.saturating_sub(1) as usize)
                .map(|text| (line, line_score(text, terms)))
        })
        .max_by(|(a, sa), (b, sb)| sa.cmp(sb).then_with(|| b.cmp(a)))
        .map_or(start, |(line, _)| line)
}

fn node_excerpt(node: &CodeNode, reason: String) -> Excerpt {
    Excerpt {
        path: node.file_path.clone(),
        start: node.start_line,
        end: node.end_line,
        focus: node.start_line,
        node_id: Some(node.id.clone()),
        reason: format!("{reason}; {} {}", node.kind.as_str(), node.name),
    }
}

/// Conservative, case-sensitive mentions from the bounded original query.
/// ASCII whitespace/punctuation delimit tokens except `_`, `$` and backslash.
/// Keep non-ASCII and escapes attached so Unicode identifier continuations never
/// create false mentions. Unicode punctuation/whitespace adjacency may therefore
/// withhold variable eligibility; lexical scoring still uses expanded terms.
fn query_identifiers(query: &str) -> HashSet<String> {
    let identifier_char = |ch: char| {
        !ch.is_ascii_whitespace() && (!ch.is_ascii_punctuation() || matches!(ch, '_' | '$' | '\\'))
    };
    let mut chars = query.chars();
    let mut bounded: String = chars.by_ref().take(MAX_QUERY_CHARS).collect();
    // A query cutoff cannot turn a prefix of a longer identifier into a mention.
    if chars.next().is_some_and(identifier_char) {
        while bounded.ends_with(identifier_char) {
            bounded.pop();
        }
    }
    bounded
        .split(|ch| !identifier_char(ch))
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect()
}

fn explicit_variable_container(node: &CodeNode, mentions: &HashSet<String>) -> bool {
    node.kind == NodeKind::Variable
        && matches!(
            node.language,
            Language::JavaScript | Language::Jsx | Language::TypeScript | Language::Tsx
        )
        // is_local records function ancestry, including anonymous callbacks;
        // declarations inside a module-level block can still be eligible.
        && !node.is_local
        && mentions.contains(&node.name)
}

fn owner_source(lines: &[&str], node: &CodeNode) -> Option<String> {
    let columns = (node.kind != NodeKind::Heading).then_some((node.start_column, node.end_column));
    source_span(lines, node.start_line, node.end_line, columns)
}

fn source_span(
    lines: &[&str],
    first: u32,
    last: u32,
    columns: Option<(u32, u32)>,
) -> Option<String> {
    if first > last {
        return None;
    }
    let start = first.checked_sub(1)? as usize;
    let owner_lines = lines.get(start..last as usize)?;
    // Markdown headings are line-based owners; their extractor has no column spans.
    let Some((start_column, end_column)) = columns else {
        return Some(owner_lines.join("\n"));
    };
    owner_lines
        .iter()
        .enumerate()
        .map(|(index, text)| {
            let start = if index == 0 { start_column as usize } else { 0 };
            let end = if index + 1 == owner_lines.len() {
                end_column as usize
            } else {
                text.len()
            };
            text.get(start..end)
        })
        .collect::<Option<Vec<_>>>()
        .map(|lines| lines.join("\n"))
}

fn add_excerpt(selected: &mut Vec<Excerpt>, seen: &mut HashSet<String>, excerpt: Excerpt) -> bool {
    let key = excerpt_key(&excerpt);
    if !seen.insert(key) {
        return false;
    }
    selected.push(excerpt);
    true
}

fn excerpt_key(excerpt: &Excerpt) -> String {
    excerpt
        .node_id
        .clone()
        .unwrap_or_else(|| format!("{}:{}:{}", excerpt.path, excerpt.start, excerpt.end))
}

// Keep input status ahead of source without allowing long path details to
// consume the response. The batch summary retains every unavailable index.
fn render_read_notes(output: &mut String, label: &str, notes: &[String], budget: usize) {
    if notes.is_empty() {
        return;
    }
    let _ = writeln!(output, "{label} ({}):", notes.len());
    let omitted = "- Additional read details omitted by byte budget.\n";
    for note in notes {
        if output.len() + note.len() + 3 + omitted.len() > budget / 2 {
            output.push_str(omitted);
            break;
        }
        let _ = writeln!(output, "- {note}");
    }
}

fn render_excerpts(
    output: &mut String,
    excerpts: Vec<Excerpt>,
    sources: &HashMap<String, Source>,
    budget: usize,
    discovery: bool,
) {
    let reserve = 600.min(budget / 4);
    let mut delivered = Vec::<(&str, u32, u32)>::new();
    let mut omitted = Vec::new();
    for (index, excerpt) in excerpts.iter().enumerate() {
        if delivered.iter().any(|(path, start, end)| {
            *path == excerpt.path && *start <= excerpt.start && *end >= excerpt.end
        }) {
            continue;
        }
        let source = &sources[&excerpt.path];
        let heading = format!(
            "\n## {}:{}-{} | {}\n",
            excerpt.path, excerpt.start, excerpt.end, excerpt.reason
        );
        let lines: Vec<_> = source.text.split('\n').collect();
        let body = (excerpt.start..=excerpt.end)
            .map(|line| {
                let text = lines[(line - 1) as usize];
                format!("{line}: {}\n", text.strip_suffix('\r').unwrap_or(text))
            })
            .collect::<String>();
        if output.len() + heading.len() + body.len() + reserve <= budget {
            output.push_str(&heading);
            output.push_str(&body);
            delivered.push((&excerpt.path, excerpt.start, excerpt.end));
            continue;
        }
        // Only an oversized first owner gets a partial range. Remaining owners
        // are admitted whole or retained as exact omitted locators.
        if delivered.is_empty() && output.len() + heading.len() + 300 + reserve < budget {
            let start = excerpt.focus.saturating_sub(8).max(excerpt.start);
            let mut end = start.saturating_sub(1);
            // Discovery leaves equal capacity for the remaining candidates.
            // Explicit reads and a sole owner retain their natural budget.
            let partial_cap = (discovery && index + 1 < excerpts.len())
                .then(|| (budget - output.len() - reserve) / 2);
            let partial_frame = |end: u32| {
                (
                    format!(
                        "\n## {}:{}-{} | partial source; requested range {}-{}\n",
                        excerpt.path, start, end, excerpt.start, excerpt.end
                    ),
                    format!(
                        "[excerpt incomplete; continue explore(file_path={:?}, start_line={})]\n",
                        excerpt.path,
                        end + 1
                    ),
                )
            };
            let partial_heading = format!(
                "\n## {}:{}-{} | partial source; requested range {}-{}\n",
                excerpt.path, start, excerpt.end, excerpt.start, excerpt.end
            );
            let mut partial = String::new();
            for line in start..=excerpt.end {
                let text = lines[(line - 1) as usize];
                let rendered = format!("{line}: {}\n", text.strip_suffix('\r').unwrap_or(text));
                if output.len()
                    + partial_heading.len()
                    + partial.len()
                    + rendered.len()
                    + reserve
                    + 180
                    > budget
                {
                    break;
                }
                if let Some(cap) = partial_cap {
                    let (prefix, continuation) = partial_frame(line);
                    if prefix.len() + partial.len() + rendered.len() + continuation.len() > cap {
                        break;
                    }
                }
                partial.push_str(&rendered);
                end = line;
            }
            if end >= start {
                let (prefix, continuation) = partial_frame(end);
                output.push_str(&prefix);
                output.push_str(&partial);
                output.push_str(&continuation);
                delivered.push((&excerpt.path, start, end));
                continue;
            } else {
                let message = format!(
                    "\n{}:{}: line does not fit; read the cited file directly.\n",
                    excerpt.path, start
                );
                if output.len() + message.len() + reserve <= budget {
                    output.push_str(&message);
                }
            }
        }
        omitted.push(format!(
            "{}:{}-{}",
            excerpt.path, excerpt.start, excerpt.end
        ));
    }
    if !omitted.is_empty() {
        let _ = writeln!(output, "\nNot fully returned ({} ranges):", omitted.len());
        for locator in omitted {
            if output.len() + locator.len() + 130 > budget {
                output.push_str("... additional candidates omitted.\n");
                break;
            }
            let _ = writeln!(output, "{locator}");
        }
    }
    if discovery {
        output.push_str("\nSource candidates; relationships retain stated uncertainty. Use reads for exact follow-up ranges.\n");
    }
}

fn finish(mut output: String, budget: usize) -> String {
    if output.len() > budget {
        let suffix = "\n[response truncated by byte budget; narrow scope or increase max_bytes]\n";
        output.truncate(output.floor_char_boundary(budget - suffix.len()));
        output.push_str(suffix);
    }
    output
}

const CARD_FOOTER: &str = "\nLexical candidates; symbol ranges cover full owners. [complete] covers the range; [preview] omits context. [source omitted] has no fitting whole line. Use reads for full ranges.\n";
const IMPL_CARD_FOOTER: &str = "\nLexical candidates; symbol ranges cover full owners. Rust impl source groups pool only admitted members; whole boundary lines can include adjacent context. [complete] covers the range; [preview] omits context. [source omitted] has no fitting whole line. Use reads for full ranges.\n";

fn card_omission(count: usize) -> String {
    if count == 0 {
        String::new()
    } else {
        format!("\n{count} additional cards omitted by metadata byte budget.\n")
    }
}

fn card_query_echo(output: &mut String, terms: &[String], budget: usize, mandatory_bytes: usize) {
    let echo = format!("Lexical candidates for: {}\n\n", terms.join(", "));
    let omitted = "Lexical candidate term echo omitted by byte budget.\n";
    if output.len() + echo.len() + mandatory_bytes <= budget {
        output.push_str(&echo);
    } else if output.len() + omitted.len() + mandatory_bytes <= budget {
        output.push_str(omitted);
    }
}

fn card_sequence(selected: Vec<Excerpt>, ranked: Vec<Excerpt>) -> Vec<(Excerpt, bool)> {
    let mut sequence = Vec::new();
    let mut seen = HashSet::new();
    for (excerpts, deferred) in [(selected, false), (ranked, true)] {
        for excerpt in excerpts {
            if sequence.len() == 36 {
                break;
            }
            if seen.insert(excerpt_key(&excerpt)) {
                sequence.push((excerpt, deferred));
            }
        }
    }
    sequence
}

fn single_line_card_fragment(excerpt: &Excerpt, node: &CodeNode, lines: &[&str]) -> Option<String> {
    // Keep whole-line reads and previews intact. Only a real single-line owner
    // can attribute omitted boundary context to exact parser byte columns.
    if node.kind == NodeKind::Heading
        || node.file_path != excerpt.path
        || node.start_line != excerpt.start
        || node.end_line != excerpt.end
        || excerpt.start != excerpt.end
    {
        return None;
    }
    let line = lines.get(excerpt.start.checked_sub(1)? as usize)?;
    let start = node.start_column as usize;
    let end = node.end_column as usize;
    if start >= end || (start == 0 && end == line.len()) {
        return None;
    }
    let source = line.get(start..end)?;
    // This is deliberately distinct from `N: whole line`, including for
    // consumers that recognize only exact, numbered source-line exposure.
    Some(format!(
        "{}:{start}..{end} [column fragment; UTF-8 byte columns, 0-based, end-exclusive; surrounding line context omitted]: {source}\n",
        excerpt.start
    ))
}

fn render_cards(
    output: &mut String,
    cards: Vec<(Excerpt, bool)>,
    nodes: &[CodeNode],
    terms: &[String],
    sources: &HashMap<String, Source>,
    budget: usize,
) -> Result<()> {
    let by_id: HashMap<_, _> = nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let cards = plan_source_cards(cards, &by_id);
    let grouped = cards.iter().any(|card| card.impl_range.is_some());
    let footer = if grouped {
        IMPL_CARD_FOOTER
    } else {
        CARD_FOOTER
    };
    let omission = |retained: usize| {
        if !grouped {
            return card_omission(cards.len() - retained);
        }
        let omitted = &cards[retained..];
        if omitted.is_empty() {
            String::new()
        } else {
            format!(
                "\n{} additional source cards ({} admitted candidates) omitted by metadata byte budget.\n",
                omitted.len(),
                omitted.iter().map(|card| card.weight).sum::<usize>()
            )
        }
    };
    let mandatory_bytes = footer.len() + omission(0).len();
    // Query echo is optional; decide only after the actual source-card plan
    // has established its mandatory footer and omission format.
    card_query_echo(output, terms, budget, mandatory_bytes);
    if output.len() + mandatory_bytes > budget {
        return Err(CodeFactsError::Mcp(
            "mandatory exploration metadata exceeds max_bytes; narrow scope or increase max_bytes"
                .into(),
        ));
    }
    let mut frames = Vec::new();
    for card in &cards {
        let excerpt = &card.anchor;
        let node = excerpt.node_id.as_deref().and_then(|id| by_id.get(id));
        let derivation = if excerpt.reason.starts_with("direct static callee at ")
            || excerpt
                .reason
                .starts_with("name-matched source candidate at ")
        {
            // node_excerpt appends the target identity for range reads. The
            // card heading already presents that same typed identity.
            node.map_or_else(
                || excerpt.reason.clone(),
                |n| {
                    excerpt
                        .reason
                        .strip_suffix(&format!("; {} {}", n.kind.as_str(), n.name))
                        .unwrap_or(&excerpt.reason)
                        .to_string()
                },
            )
        } else {
            let role = if node.is_some_and(|n| detect_is_test_node(n)) {
                "test"
            } else {
                source_role(&excerpt.path)
            };
            format!("{role}{}", if card.deferred { "; deferred" } else { "" })
        };
        let (prefix, suffix) = if let Some((start, start_column, end, end_column)) = card.impl_range
        {
            let node = node.expect("impl source cards retain their anchor node");
            // Names are useful anchors, but are not an unbounded mandatory
            // copy of the receiver, trait, signature, or impl header.
            let name_end = node.name.floor_char_boundary(80.min(node.name.len()));
            let name = &node.name[..name_end];
            let ellipsis = if name_end < node.name.len() {
                "..."
            } else {
                ""
            };
            (
                format!(
                    "\n## {}:{start}:{start_column}-{end}:{end_column} | Rust impl source\n",
                    excerpt.path
                ),
                format!(
                    "] same-impl source context via method {name}{ellipsis} at {}:{}-{}:{}; {derivation}; {} admitted candidates\n",
                    node.start_line, node.start_column, node.end_line, node.end_column, card.weight
                ),
            )
        } else {
            let identity = node.map_or_else(
                || "lexical source range".to_string(),
                |n| format!("{} {}", n.kind.as_str(), n.name),
            );
            (
                format!(
                    "\n## {}:{}-{} | {identity}\n",
                    excerpt.path, excerpt.start, excerpt.end
                ),
                format!("] {derivation}\n"),
            )
        };
        frames.push((prefix, suffix));
    }
    let mut retained = 0;
    let mut metadata_bytes = output.len() + footer.len();
    for (index, (prefix, suffix)) in frames.iter().enumerate() {
        let bytes = prefix.len() + "[source omitted".len() + suffix.len();
        if metadata_bytes + bytes + omission(index + 1).len() > budget {
            break;
        }
        metadata_bytes += bytes;
        retained = index + 1;
    }
    metadata_bytes += omission(retained).len();
    let total_weight: usize = cards.iter().take(retained).map(|card| card.weight).sum();
    let unit = (budget - metadata_bytes)
        .checked_div(total_weight)
        .unwrap_or(0);
    for (index, card) in cards.iter().take(retained).enumerate() {
        let excerpt = &card.anchor;
        let allocation = unit * card.weight;
        let source = &sources[&excerpt.path];
        let lines: Vec<_> = source.text.split('\n').collect();
        let focus = best_line(&lines, excerpt.start, excerpt.end, terms);
        let (start, end) = card
            .impl_range
            .map_or((excerpt.start, excerpt.end), |(start, _, end, _)| {
                (start, end)
            });
        let mut preview = String::new();
        let mut delivered = Vec::new();
        // Count until the range exceeds its share before allocating source.
        // A huge impl/header is therefore never copied merely to reject it.
        let complete = (start..=end)
            .try_fold(0, |bytes, line| {
                let bytes = bytes + numbered_line_bytes(line, &lines);
                (bytes <= allocation).then_some(bytes)
            })
            .is_some();
        if complete {
            for line in start..=end {
                let text = lines[(line - 1) as usize];
                let _ = writeln!(
                    preview,
                    "{line}: {}",
                    text.strip_suffix('\r').unwrap_or(text)
                );
            }
        } else {
            // Keep every admitted member's identity and strongest lexical
            // evidence before spending its pooled share on impl context.
            let initial = if card.impl_range.is_some() {
                std::iter::once(excerpt)
                    .chain(&card.additional_anchors)
                    .flat_map(|member| {
                        [
                            best_line(&lines, member.start, member.end, terms),
                            member.start,
                        ]
                    })
                    .collect()
            } else {
                vec![excerpt.start, focus]
            };
            let mut initial = initial.into_iter();
            let mut context = card
                .impl_range
                .map(|_| start)
                .into_iter()
                .chain(focus + 1..=excerpt.end)
                .chain((excerpt.start + 1..focus).rev())
                .chain(excerpt.end + 1..=end)
                .chain((start + 1..excerpt.start).rev());
            let mut fragments = String::new();
            let mut fragment_lines = HashSet::new();
            let mut source_bytes = 0;
            for (required, candidates) in [
                (true, &mut initial as &mut dyn Iterator<Item = u32>),
                (false, &mut context as &mut dyn Iterator<Item = u32>),
            ] {
                for line in candidates {
                    if delivered.contains(&line) || fragment_lines.contains(&line) {
                        continue;
                    }
                    let mut candidate_lines = delivered.clone();
                    candidate_lines.push(line);
                    candidate_lines.sort_unstable();
                    let candidate_bytes = candidate_lines
                        .iter()
                        .map(|&line| numbered_line_bytes(line, &lines))
                        .sum::<usize>()
                        + candidate_lines
                            .windows(2)
                            .filter(|pair| pair[1] > pair[0] + 1)
                            .count()
                            * "[... source lines omitted ...]\n".len()
                        + fragments.len();
                    if candidate_bytes <= allocation {
                        delivered = candidate_lines;
                        source_bytes = candidate_bytes;
                    } else if !required && line != start {
                        break;
                    }
                }
                if required {
                    for member in std::iter::once(excerpt).chain(&card.additional_anchors) {
                        if delivered.contains(&member.start) {
                            continue;
                        }
                        let Some(node) = member.node_id.as_deref().and_then(|id| by_id.get(id))
                        else {
                            continue;
                        };
                        if let Some(fragment) = single_line_card_fragment(member, node, &lines)
                            .filter(|fragment| source_bytes + fragment.len() <= allocation)
                        {
                            source_bytes += fragment.len();
                            fragments.push_str(&fragment);
                            fragment_lines.insert(member.start);
                        }
                    }
                }
            }
            for (index, &line) in delivered.iter().enumerate() {
                if index > 0 && line > delivered[index - 1] + 1 {
                    preview.push_str("[... source lines omitted ...]\n");
                }
                let text = lines[(line - 1) as usize];
                let _ = writeln!(
                    preview,
                    "{line}: {}",
                    text.strip_suffix('\r').unwrap_or(text)
                );
            }
            preview.push_str(&fragments);
        }
        output.push_str(&frames[index].0);
        output.push_str(if preview.is_empty() {
            "[source omitted"
        } else if complete {
            "[complete"
        } else {
            "[preview"
        });
        output.push_str(&frames[index].1);
        output.push_str(&preview);
    }
    output.push_str(&omission(retained));
    output.push_str(footer);
    assert!(
        output.len() <= budget,
        "card metadata/source accounting exceeded budget"
    );
    Ok(())
}

fn numbered_line_bytes(line: u32, lines: &[&str]) -> usize {
    let text = lines[(line - 1) as usize];
    (line.ilog10() + 1) as usize + 3 + text.strip_suffix('\r').unwrap_or(text).len()
}

#[cfg(test)]
#[path = "explore_hydration_tests.rs"]
mod hydration_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::LspMode;
    use tempfile::tempdir;

    #[test]
    fn mixed_modes_report_supplied_fields_before_indexing() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("facts.sqlite"), LspMode::Off)
                .unwrap();
        let unopened_generation = facts.store.generation().unwrap();
        let read = ExploreRead {
            file_path: "src/private.rs".into(),
            start_line: Some(3),
            end_line: None,
        };

        for (options, expected) in [
            (
                ExploreOptions {
                    query: Some("needle value"),
                    path_prefix: Some("src/private"),
                    file_path: Some("src/private.rs"),
                    start_line: Some(3),
                    reads: Some(std::slice::from_ref(&read)),
                    max_bytes: Some(10_000),
                },
                "Choose one explore mode: discovery (query/path_prefix), focused read (file_path with optional start_line), or batch read (reads). Supplied: query, path_prefix, file_path, start_line, reads.",
            ),
            (
                ExploreOptions {
                    query: Some("needle value"),
                    file_path: Some("src/private.rs"),
                    ..Default::default()
                },
                "Choose one explore mode: discovery (query/path_prefix), focused read (file_path with optional start_line), or batch read (reads). Supplied: query, file_path.",
            ),
            (
                ExploreOptions {
                    file_path: Some("src/private.rs"),
                    start_line: Some(3),
                    reads: Some(std::slice::from_ref(&read)),
                    ..Default::default()
                },
                "Choose one explore mode: discovery (query/path_prefix), focused read (file_path with optional start_line), or batch read (reads). Supplied: file_path, start_line, reads.",
            ),
        ] {
            let error = facts.explore(options).unwrap_err();
            let message = match error {
                CodeFactsError::Mcp(message) => message,
                other => panic!("mixed modes returned a non-MCP error: {other}"),
            };
            assert_eq!(message, expected);
            assert!(!message.contains("needle value"));
            assert!(!message.contains("src/private"));
            assert!(!message.contains("max_bytes"));
            assert!(facts.store.get_file_hashes().unwrap().is_empty());
            assert!(facts.store.get_all_nodes().unwrap().is_empty());
            assert_eq!(facts.store.generation().unwrap(), unopened_generation);
        }
    }

    #[test]
    fn parser_owner_source_preserves_crlf_and_terminal_rows() {
        for source in [
            "def userid():\n    return \"中文\" # request headers\n    # userid\n",
            "def userid():\r\n    return \"中文\" # request headers\r\n    # userid\r\n",
            "def userid():\n    return \"中文\" # request headers\r\n    # userid\r\n",
        ] {
            let root = tempdir().unwrap();
            let state = tempdir().unwrap();
            fs::write(root.path().join("headers.py"), source).unwrap();
            let facts = CodeFacts::open_with_lsp(
                root.path(),
                state.path().join("facts.sqlite"),
                LspMode::Off,
            )
            .unwrap();
            facts.refresh().unwrap();
            let nodes = facts.store.get_all_nodes().unwrap();
            let owner = nodes.iter().find(|node| node.name == "userid").unwrap();
            assert_eq!(owner.kind, NodeKind::Function);
            assert_eq!(owner.end_line, 3);
            assert_eq!(
                owner.end_column as usize,
                source.split('\n').nth(2).unwrap().len()
            );
            assert_eq!(
                owner_source(&source.split('\n').collect::<Vec<_>>(), owner).unwrap(),
                source.strip_suffix('\n').unwrap()
            );
            let response = facts
                .explore(ExploreOptions {
                    query: Some("userid,userId,user_id,DI headers,request headers"),
                    ..Default::default()
                })
                .unwrap();
            assert!(
                response.contains("headers.py:1-3 | function userid"),
                "{response}"
            );
            assert!(response.contains("2:     return \"中文\" # request headers"));
            assert!(!response.contains("Source gaps"), "{response}");
            assert_eq!(
                serde_json::to_value(nodes).unwrap(),
                serde_json::to_value(facts.store.get_all_nodes().unwrap()).unwrap()
            );
        }

        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let source = "#define userid(x) ((x)+1)\n";
        fs::write(root.path().join("headers.c"), source).unwrap();
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("facts.sqlite"), LspMode::Off)
                .unwrap();
        facts.refresh().unwrap();
        let nodes = facts.store.get_all_nodes().unwrap();
        let owner = nodes.iter().find(|node| node.name == "userid").unwrap();
        assert_eq!(
            (owner.start_line, owner.end_line, owner.end_column),
            (1, 2, 0)
        );
        assert_eq!(
            owner_source(&source.split('\n').collect::<Vec<_>>(), owner).unwrap(),
            source
        );
    }

    #[test]
    fn invalid_owner_spans_report_a_source_gap() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let source = "def userid():\n    return \"中文\"\n";
        fs::write(root.path().join("headers.py"), source).unwrap();
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("facts.sqlite"), LspMode::Off)
                .unwrap();
        facts.refresh().unwrap();
        let nodes = facts.store.get_all_nodes().unwrap();
        let owner = nodes.iter().find(|node| node.name == "userid").unwrap();
        let hashes = facts.store.get_file_hashes().unwrap();
        for invalid in [
            "utf8",
            "past_column",
            "reverse_columns",
            "zero_line",
            "past_line",
            "reverse_lines",
        ] {
            let mut node = owner.clone();
            match invalid {
                "utf8" => node.end_column = 13,
                "past_column" => node.end_column = 100,
                "reverse_columns" => {
                    node.end_line = node.start_line;
                    node.start_column = 5;
                    node.end_column = 4;
                }
                "zero_line" => node.start_line = 0,
                "past_line" => node.end_line = 100,
                "reverse_lines" => {
                    node.start_line = 2;
                    node.end_line = 1;
                }
                _ => unreachable!(),
            }
            let mut gaps = Vec::new();
            let excerpts = facts
                .task_excerpts(
                    &[SourceMatch {
                        file_path: "headers.py".into(),
                        start_line: 1,
                        end_line: 2,
                        score: 1.0,
                    }],
                    &query_terms("userid"),
                    &query_identifiers("userid"),
                    &[node],
                    &hashes,
                    &mut HashMap::new(),
                    &mut gaps,
                    &mut Vec::new(),
                )
                .unwrap();
            assert_eq!(gaps.len(), 1, "{invalid}: {gaps:?}");
            assert!(gaps[0].contains("invalid source span for function userid"));
            assert_eq!(excerpts.len(), 1);
            assert!(excerpts[0].node_id.is_none());
            assert!(excerpts[0].reason.contains("owner unavailable"));
        }
    }

    #[test]
    fn explicit_variable_mentions_preserve_whole_identifiers_case_and_query_bound() {
        let mentions = query_identifiers("`SelectInput`, (_name); obj.$name selectInput");
        for name in ["SelectInput", "_name", "$name", "selectInput"] {
            assert!(mentions.contains(name));
        }
        for name in ["Input", "name", "SelectInputExtra", "SELECTINPUT"] {
            assert!(!mentions.contains(name));
        }
        assert!(!query_identifiers("SelectInputExtra").contains("SelectInput"));
        assert!(!query_identifiers("selectInput").contains("SelectInput"));
        let prefix = " ".repeat(MAX_QUERY_CHARS - "SelectInput".len());
        for suffix in [
            "Extra",
            "\u{200c}Extra",
            "\u{200d}Extra",
            "\u{0301}Extra",
            r"\u200CExtra",
        ] {
            assert!(!query_identifiers(&format!("SelectInput{suffix}")).contains("SelectInput"));
            assert!(
                !query_identifiers(&format!("{prefix}SelectInput{suffix}")).contains("SelectInput")
            );
        }
        assert!(query_identifiers("Select\u{200c}Input").contains("Select\u{200c}Input"));
        for separator in ["，", "\u{00a0}"] {
            assert!(
                !query_identifiers(&format!("SelectInput{separator}Menu")).contains("SelectInput")
            );
        }
        assert!(query_identifiers(&format!("{prefix}SelectInput ignored")).contains("SelectInput"));
        assert!(
            !query_identifiers(&format!("{}SelectInput", " ".repeat(MAX_QUERY_CHARS)))
                .contains("SelectInput")
        );
    }

    #[test]
    fn explicit_variable_containers_are_limited_to_js_family_outside_functions() {
        let mentions = query_identifiers("SelectInput");
        let mut node = card_node("variable", "SelectInput", "entry", 1, 1);
        node.kind = NodeKind::Variable;
        for language in [
            Language::JavaScript,
            Language::Jsx,
            Language::TypeScript,
            Language::Tsx,
            Language::Python,
            Language::Rust,
        ] {
            node.language = language;
            let expected = matches!(
                language,
                Language::JavaScript | Language::Jsx | Language::TypeScript | Language::Tsx
            );
            assert_eq!(explicit_variable_container(&node, &mentions), expected);
            node.is_local = true;
            assert!(!explicit_variable_container(&node, &mentions));
            node.is_local = false;
        }
    }

    #[test]
    fn compound_explore_returns_explicit_variable_source_in_js_ts_jsx_and_tsx() {
        for (extension, annotation, returned) in [
            ("js", "", "[Menu, props.anchorEl]"),
            ("ts", ": any", "[Menu, props.anchorEl]"),
            ("jsx", "", "<Menu anchorEl={props.anchorEl} />"),
            ("tsx", ": any", "<Menu anchorEl={props.anchorEl} />"),
        ] {
            let root = tempdir().unwrap();
            let state = tempdir().unwrap();
            let path = format!("entry.{extension}");
            let source = format!(
                "const Direct = function Direct(props{annotation}) {{\n  const DirectMenu = props.Menu;\n  return [DirectMenu, props.anchorEl];\n}};\nconst SelectInput = React.forwardRef(function SelectInput(props{annotation}, ref{annotation}) {{\n  const Menu = props.Menu;\n  return {returned};\n}});\n"
            );
            fs::write(root.path().join(&path), &source).unwrap();
            let facts = CodeFacts::open_with_lsp(
                root.path(),
                state.path().join("facts.sqlite"),
                LspMode::Off,
            )
            .unwrap();
            let before = ["Direct", "SelectInput"]
                .map(|name| facts.expand(name, Some(&path), None).unwrap());
            let nodes = serde_json::to_value(facts.store.get_all_nodes().unwrap()).unwrap();
            let edges = serde_json::to_value(facts.store.get_all_edges().unwrap()).unwrap();
            assert_eq!(before[0]["definition"]["kind"], "function");
            assert_eq!(before[1]["definition"]["kind"], "variable");
            let response = facts
                .explore(ExploreOptions {
                    query: Some("SelectInput Menu anchorEl"),
                    ..Default::default()
                })
                .unwrap();
            assert!(
                response.contains(&format!("{path}:1-4 | function Direct\n")),
                "{response}"
            );
            assert!(
                response.contains(&format!("{path}:5-8 | variable SelectInput\n")),
                "{response}"
            );
            assert!(!response.contains("| function SelectInput\n"), "{response}");
            for (index, line) in source.lines().enumerate() {
                assert!(
                    response.contains(&format!("{}: {line}\n", index + 1)),
                    "{response}"
                );
            }
            for (index, name) in ["Direct", "SelectInput"].iter().enumerate() {
                let after = facts.expand(name, Some(&path), None).unwrap();
                assert_eq!(before[index]["definition"], after["definition"]);
                assert_eq!(before[index]["source"], after["source"]);
            }
            assert_eq!(
                nodes,
                serde_json::to_value(facts.store.get_all_nodes().unwrap()).unwrap()
            );
            assert_eq!(
                edges,
                serde_json::to_value(facts.store.get_all_edges().unwrap()).unwrap()
            );
        }
    }

    #[test]
    fn explicit_variable_owners_keep_child_preference_and_honest_value_kinds() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let source = "const Public = wrap(function Inner() {\n  function nested() { return 'Menu anchorEl'; }\n  const Local = 1;\n  return nested();\n});\nfunction Outer() { const FunctionLocal = 1; }\nconst Anonymous = wrap(function() { const CallbackLocal = 1; });\nconst Arrow = wrap(() => { const ArrowLocal = 1; });\nconst ReturnValue = arbitraryFactory();\nconst Settings = { anchorEl: true };\nif (enabled) { const Scoped = 1; }\nconst Input = '中文'; const SelectInput = arbitraryFactory();\nconst _name = 1; const $name = 2;\n";
        fs::write(root.path().join("entry.js"), source).unwrap();
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("facts.sqlite"), LspMode::Off)
                .unwrap();
        facts.refresh().unwrap();
        let nodes = facts.store.get_all_nodes().unwrap();
        let hashes = facts.store.get_file_hashes().unwrap();
        for name in ["Local", "FunctionLocal", "CallbackLocal", "ArrowLocal"] {
            assert!(
                nodes
                    .iter()
                    .find(|node| node.name == name)
                    .unwrap()
                    .is_local
            );
        }
        assert!(
            !nodes
                .iter()
                .find(|node| node.name == "Scoped")
                .unwrap()
                .is_local
        );
        let selected_input = nodes
            .iter()
            .find(|node| node.name == "SelectInput")
            .unwrap();
        assert_eq!(
            owner_source(&source.split('\n').collect::<Vec<_>>(), selected_input).unwrap(),
            "SelectInput = arbitraryFactory()"
        );
        let candidates = |query: &str| {
            facts
                .task_excerpts(
                    &[SourceMatch {
                        file_path: "entry.js".into(),
                        start_line: 1,
                        end_line: source.lines().count() as u32,
                        score: 1.0,
                    }],
                    &query_terms(query),
                    &query_identifiers(query),
                    &nodes,
                    &hashes,
                    &mut HashMap::new(),
                    &mut Vec::new(),
                    &mut Vec::new(),
                )
                .unwrap()
        };
        for (query, expected) in [
            ("Public Menu anchorEl", Some("Public")),
            ("Menu anchorEl", None),
            ("Inner", None),
            ("Local FunctionLocal CallbackLocal ArrowLocal", None),
            ("Anonymous", Some("Anonymous")),
            ("Arrow", Some("Arrow")),
            ("ReturnValue", Some("ReturnValue")),
            ("Settings", Some("Settings")),
            ("Scoped", Some("Scoped")),
            ("SelectInput", Some("SelectInput")),
            ("SelectInputExtra", None),
            ("SelectInput\u{200c}Extra", None),
            ("SelectInput\u{200d}Extra", None),
            ("SelectInput\u{0301}Extra", None),
            (r"SelectInput\u200CExtra", None),
            ("selectInput", None),
            ("`_name`", Some("_name")),
            ("($name)", Some("$name")),
        ] {
            let selected = candidates(query);
            let variables: Vec<_> = selected
                .iter()
                .filter_map(|excerpt| {
                    nodes
                        .iter()
                        .find(|n| Some(&n.id) == excerpt.node_id.as_ref())
                })
                .filter(|node| node.kind == NodeKind::Variable)
                .map(|node| node.name.as_str())
                .collect();
            assert_eq!(
                variables,
                expected.into_iter().collect::<Vec<_>>(),
                "{query}"
            );
        }
        let public = candidates("Public Menu anchorEl");
        assert_eq!(
            public
                .iter()
                .filter(|e| e.reason.contains("complete variable Public;"))
                .count(),
            1
        );
        assert!(public
            .iter()
            .any(|e| e.reason.contains("complete function nested;")));
        assert!(!candidates("Menu anchorEl")
            .iter()
            .any(|e| e.reason.contains("complete variable")));
    }

    #[test]
    fn query_cards_preserve_owner_ranges_for_complete_followup_reads() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let padding = (0..75)
            .map(|i| format!("  // implementation line {i}\n"))
            .collect::<String>();
        fs::write(root.path().join("entry.ts"), format!("import {{ finish }} from './helper';\nexport function reconnect() {{\n  // exponential jitter\n{padding}  return finish();\n}}\n")).unwrap();
        fs::write(
            root.path().join("helper.ts"),
            "export function finish() {\n  return 'done';\n}\n",
        )
        .unwrap();
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("facts.sqlite"), LspMode::Off)
                .unwrap();
        let response = facts
            .explore(ExploreOptions {
                query: Some("exponential jitter reconnect"),
                max_bytes: Some(2000),
                ..Default::default()
            })
            .unwrap();
        assert!(response.contains("entry.ts:2-80"), "{response}");
        assert!(response.contains("[preview] implementation"), "{response}");
        assert!(response.contains("2: export function reconnect() {"));
        assert!(response.contains("3:   // exponential jitter"));
        assert!(!response.contains("79:   return finish();"));
        let full_source = facts
            .explore(ExploreOptions {
                reads: Some(&[
                    ExploreRead {
                        file_path: "entry.ts".into(),
                        start_line: Some(2),
                        end_line: Some(80),
                    },
                    ExploreRead {
                        file_path: "helper.ts".into(),
                        start_line: Some(1),
                        end_line: Some(3),
                    },
                ]),
                ..Default::default()
            })
            .unwrap();
        assert!(
            full_source.contains("79:   return finish();"),
            "{full_source}"
        );
        assert!(full_source.contains("80: }"));
        assert!(full_source.contains("2:   return 'done';"));
        assert!(!full_source.contains("excerpt incomplete"));
        assert!(response.contains("helper.ts:1-3"), "{response}");
        assert!(response.contains("direct static callee at entry.ts:79"));
        assert!(!response.contains("excerpt incomplete"));
    }

    #[test]
    fn mixed_reads_preserve_source_order_and_locate_unindexed_inputs() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        fs::write(root.path().join("first.js"), "export const first = 1;\n").unwrap();
        fs::write(
            root.path().join("unsupported.json"),
            "{\"secret_fixture\":true}\n",
        )
        .unwrap();
        fs::write(root.path().join("last.js"), "export const last = 1;\n").unwrap();
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("facts.sqlite"), LspMode::Off)
                .unwrap();

        for bad_index in 0..3 {
            let mut reads =
                ["first.js", "unsupported.json", "last.js"].map(|file_path| ExploreRead {
                    file_path: file_path.into(),
                    start_line: None,
                    end_line: None,
                });
            reads.swap(1, bad_index);
            let output = facts
                .explore(ExploreOptions {
                    reads: Some(&reads),
                    ..Default::default()
                })
                .unwrap();
            assert!(
                output.contains("3 requested; 2 verified ranges"),
                "{output}"
            );
            assert!(
                output.contains(&format!("unavailable indexes: [{bad_index}]")),
                "{output}"
            );
            assert!(
                output.contains(&format!(
                    "reads[{bad_index}].file_path (\"unsupported.json\")"
                )),
                "{output}"
            );
            assert!(
                output.contains("must name indexed source or a package manifest"),
                "{output}"
            );
            assert!(output.contains("Freshness: fresh"), "{output}");
            assert!(!output.contains("secret_fixture"), "{output}");
            let code: Vec<_> = reads
                .iter()
                .filter(|read| read.file_path.ends_with(".js"))
                .map(|read| {
                    if read.file_path == "first.js" {
                        "1: export const first = 1;"
                    } else {
                        "1: export const last = 1;"
                    }
                })
                .collect();
            assert!(
                output.find(code[0]).unwrap() < output.find(code[1]).unwrap(),
                "{output}"
            );
        }

        for paths in [
            vec!["unsupported.json"],
            vec!["unsupported.json", "absent.json"],
        ] {
            let reads: Vec<_> = paths
                .into_iter()
                .map(|path| ExploreRead {
                    file_path: path.into(),
                    start_line: None,
                    end_line: None,
                })
                .collect();
            let error = facts
                .explore(ExploreOptions {
                    reads: Some(&reads),
                    ..Default::default()
                })
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("reads[0].file_path (\"unsupported.json\")"),
                "{error}"
            );
            assert!(
                error.contains("must name indexed source or a package manifest"),
                "{error}"
            );
            if reads.len() == 2 {
                assert!(error.contains("no readable source ranges"), "{error}");
                assert!(
                    error.contains("reads[1].file_path (\"absent.json\")"),
                    "{error}"
                );
            }
        }
        for (start, end) in [(0, 1), (2, 1), (1, 0)] {
            let reads = [
                ExploreRead {
                    file_path: "first.js".into(),
                    start_line: None,
                    end_line: None,
                },
                ExploreRead {
                    file_path: "unsupported.json".into(),
                    start_line: Some(start),
                    end_line: Some(end),
                },
            ];
            let error = facts
                .explore(ExploreOptions {
                    reads: Some(&reads),
                    ..Default::default()
                })
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("invalid source range for unsupported.json"),
                "{error}"
            );
        }
        let unsupported_path = root
            .path()
            .join("unsupported.json")
            .to_string_lossy()
            .into_owned();
        let error = facts
            .explore(ExploreOptions {
                file_path: Some(&unsupported_path),
                ..Default::default()
            })
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("file_path (\"unsupported.json\")"),
            "{error}"
        );
        assert!(!error.contains("reads["), "{error}");
        assert!(
            error.contains("must name indexed source or a package manifest"),
            "{error}"
        );
    }

    #[test]
    fn mixed_read_status_survives_long_details_and_utf8_source_budgets() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let source = (1..=5000)
            .map(|line| format!("// 中文 evidence {line}\n"))
            .collect::<String>();
        fs::write(root.path().join("large.rs"), source).unwrap();
        fs::write(root.path().join("small.rs"), "// overlap evidence\n").unwrap();
        fs::write(
            root.path().join("giant.rs"),
            format!("// {}\n", "文".repeat(12000)),
        )
        .unwrap();
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("facts.sqlite"), LspMode::Off)
                .unwrap();
        let long_path = format!("{}fixture.json", "目录/".repeat(1200));
        let reads: Vec<_> = [
            long_path.as_str(),
            "large.rs",
            "absent.json",
            "small.rs",
            "small.rs",
            "small.rs",
            long_path.as_str(),
            long_path.as_str(),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, path)| ExploreRead {
            file_path: path.into(),
            start_line: Some(if index == 3 { 2 } else { 1 }),
            end_line: None,
        })
        .collect();
        for budget in [2000, 24000, 32000] {
            let output = facts
                .explore(ExploreOptions {
                    reads: Some(&reads),
                    max_bytes: Some(budget),
                    ..Default::default()
                })
                .unwrap();
            assert!(output.len() <= budget, "{} > {budget}", output.len());
            assert!(
                output.contains(
                    "8 requested; 3 verified ranges; unavailable indexes: [0, 2, 3, 6, 7]"
                ),
                "{output}"
            );
            assert!(
                output.contains("must name indexed source or a package manifest"),
                "{output}"
            );
            assert!(
                output.contains("details omitted by byte budget"),
                "{output}"
            );
            assert!(output.contains("start_line 2 is past EOF 1"), "{output}");
            assert!(output.contains("1: // 中文 evidence 1"), "{output}");
            assert!(output.contains("excerpt incomplete"), "{output}");
            assert!(output.contains("Freshness: fresh"), "{output}");
        }
        let reads = ["absent.json", "giant.rs", "small.rs"].map(|path| ExploreRead {
            file_path: path.into(),
            start_line: None,
            end_line: None,
        });
        let output = facts
            .explore(ExploreOptions {
                reads: Some(&reads),
                max_bytes: Some(2000),
                ..Default::default()
            })
            .unwrap();
        assert!(output.len() <= 2000, "{output}");
        assert!(output.contains("unavailable indexes: [0]"), "{output}");
        assert!(output.contains("giant.rs:1: line does not fit"), "{output}");
        assert!(
            output.contains("Not fully returned (1 ranges):\ngiant.rs:1-1"),
            "{output}"
        );
        assert!(output.contains("1: // overlap evidence"), "{output}");
    }

    #[test]
    fn packing_skips_nonfitting_owner_and_keeps_small_complete_dependency() {
        let sources = HashMap::from([(
            "a.rs".into(),
            Source {
                hash: "hash".into(),
                text: format!("first\n{}last\n", "long line of source\n".repeat(150)),
            },
        )]);
        let excerpt = |start, end| Excerpt {
            path: "a.rs".into(),
            start,
            end,
            focus: start,
            node_id: None,
            reason: "complete fixture".into(),
        };
        let mut output = String::new();
        render_excerpts(
            &mut output,
            vec![excerpt(1, 1), excerpt(2, 151), excerpt(152, 152)],
            &sources,
            2000,
            true,
        );
        assert!(output.contains("1: first"));
        assert!(output.contains("152: last"));
        assert!(!output.contains("long line of source"));
        assert!(output.contains("a.rs:2-151"));
        assert!(!output.contains("SHA256:"));
        assert!(output.len() <= 2000);
    }

    #[test]
    fn whole_source_renderer_shares_oversized_owner_capacity_with_sibling() {
        let sources = HashMap::from([
            (
                "entry.rs".into(),
                Source {
                    hash: "entry-hash".into(),
                    text: (1..=200)
                        .map(|i| format!("// line {i}: 中文 source evidence {}\n", "x".repeat(30)))
                        .collect(),
                },
            ),
            (
                "helper.rs".into(),
                Source {
                    hash: "helper-hash".into(),
                    text: "pub fn helper() {\n    finish();\n}\n".into(),
                },
            ),
        ]);
        let excerpt = |path: &str, start, end, focus| Excerpt {
            path: path.into(),
            start,
            end,
            focus,
            node_id: None,
            reason: "implementation".into(),
        };
        let render = |discovery, sibling, end| {
            let mut excerpts = vec![excerpt("entry.rs", 1, end, 80.min(end))];
            if sibling {
                excerpts.push(excerpt("helper.rs", 1, 3, 1));
            }
            let mut output = "Discovery\n".to_string();
            render_excerpts(&mut output, excerpts, &sources, 4000, discovery);
            output
        };
        let response = render(true, true, 200);
        let first_start = response.find("\n## entry.rs:72-").unwrap();
        let continuation = response.find("[excerpt incomplete;").unwrap();
        let first_end = continuation + response[continuation..].find('\n').unwrap() + 1;
        assert!(first_end - first_start <= (4000 - "Discovery\n".len() - 600) / 2);
        assert!(response.contains("72: // line 72: 中文 source evidence"));
        assert!(response.contains("helper.rs:1-3 | implementation\n"));
        assert!(response.contains("2:     finish();"));
        assert!(response.contains("requested range 1-200"));
        assert!(response.len() <= 4000);

        let focused = render(false, true, 200);
        assert!(
            focused.matches("中文 source evidence").count()
                > response.matches("中文 source evidence").count()
        );
        for (sibling, end) in [(false, 200), (true, 3)] {
            assert!(render(true, sibling, end).starts_with(&render(false, sibling, end)));
        }

        let mut long_line_sources = sources;
        long_line_sources.get_mut("entry.rs").unwrap().text =
            format!("{}\n{}\n", "中文".repeat(500), "中文".repeat(500));
        let mut output = String::new();
        render_excerpts(
            &mut output,
            vec![excerpt("entry.rs", 1, 2, 1), excerpt("helper.rs", 1, 3, 1)],
            &long_line_sources,
            4000,
            true,
        );
        assert!(output.contains("line does not fit; read the cited file directly"));
        assert!(output.contains("helper.rs:1-3 | implementation"));
        assert!(!output.contains("excerpt incomplete"));
        assert!(output.len() <= 4000);
    }

    #[test]
    fn ambiguous_receiver_neighbors_are_labeled_candidates() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        fs::write(root.path().join("entry.ts"), "class A {\n run = () => { /* nectar retry */ this.work(); };\n work = () => 'a';\n}\nclass B {\n work = () => 'b';\n}\n").unwrap();
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("facts.sqlite"), LspMode::Off)
                .unwrap();
        let response = facts
            .explore(ExploreOptions {
                query: Some("nectar retry"),
                ..Default::default()
            })
            .unwrap();
        assert!(response.contains("receiver unresolved"), "{response}");
        assert!(!response.contains("direct static callee"), "{response}");
    }

    #[test]
    fn shared_line_query_uses_owner_columns_for_related_source() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        fs::write(root.path().join("entry.ts"), "class C { same = () => first(); } class D { same = () => second(); }\nfunction first() { return 'wrong'; }\nfunction second() { return 'right'; }\n").unwrap();
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("facts.sqlite"), LspMode::Off)
                .unwrap();
        let response = facts
            .explore(ExploreOptions {
                query: Some("second"),
                ..Default::default()
            })
            .unwrap();
        assert!(response.contains("return 'right'"), "{response}");
        assert!(!response.contains("return 'wrong'"), "{response}");
    }

    #[test]
    fn task_exploration_returns_body_evidence_and_refreshes_changed_sources() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        fs::create_dir(root.path().join("src")).unwrap();
        fs::create_dir(root.path().join("tests")).unwrap();
        let implementation = "export function reconnectSocket() {\n  // exponential jitter avoids synchronized reconnection\n  return computeDelay();\n}\n";
        fs::write(root.path().join("src/retry.ts"), implementation).unwrap();
        fs::write(root.path().join("tests/retry.test.ts"), "test('jitter delays socket reconnection', () => expect(reconnectSocket()).toBeDefined());\n").unwrap();
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("facts.sqlite"), LspMode::Off)
                .unwrap();
        let response = facts
            .explore(ExploreOptions {
                query: Some("where is exponential jitter before reconnecting the socket"),
                ..Default::default()
            })
            .unwrap();
        assert!(response.contains("src/retry.ts:1-4"), "{response}");
        assert!(response.contains("2:   // exponential jitter"));
        assert!(!response.contains(&hex::encode(Sha256::digest(implementation.as_bytes()))));
        assert!(response.contains("tests/retry.test.ts"));
        fs::write(
            root.path().join("src/retry.ts"),
            "export function connectOnce() { return true; }\n",
        )
        .unwrap();
        let changed = facts
            .explore(ExploreOptions {
                query: Some("exponential"),
                ..Default::default()
            })
            .unwrap();
        assert!(!changed.contains("exponential jitter"));
        assert!(changed.contains("No matching verified source"));
        assert!(changed.contains("generation 2"));
    }

    #[test]
    fn orientation_keeps_code_entries_when_many_manifests_exist() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        fs::create_dir(root.path().join("src")).unwrap();
        fs::write(
            root.path().join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            root.path().join("src/lib.rs"),
            "pub mod network;\npub use network::connect;\n",
        )
        .unwrap();
        fs::write(root.path().join("src/network.rs"), "pub fn connect() {}\n").unwrap();
        for index in 0..12 {
            let directory = root.path().join(format!("packages/p{index}"));
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("package.json"), "{\"main\":\"index.js\"}\n").unwrap();
            fs::write(directory.join("index.js"), "export function helper() {}\n").unwrap();
        }
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("facts.sqlite"), LspMode::Off)
                .unwrap();
        let response = facts.explore(ExploreOptions::default()).unwrap();
        assert!(response.contains("src/lib.rs"), "{response}");
        assert!(response.contains("Cargo.toml"));
        assert!(response.contains("Directories"));
        assert!(response.len() <= DEFAULT_BYTES);
    }

    #[test]
    fn focused_continuation_and_utf8_budget_preserve_line_locations() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let source = (1..=200)
            .map(|i| format!("// line {i}: 中文 evidence {}\n", "x".repeat(50)))
            .collect::<String>();
        fs::write(root.path().join("lib.rs"), source).unwrap();
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("facts.sqlite"), LspMode::Off)
                .unwrap();
        let response = facts
            .explore(ExploreOptions {
                file_path: Some("lib.rs"),
                start_line: Some(20),
                max_bytes: Some(2000),
                ..Default::default()
            })
            .unwrap();
        assert!(response.len() <= 2000, "{}", response.len());
        assert!(response.contains("20: // line 20:"));
        assert!(!response.contains("19: // line 19:"));
        assert!(response.contains("excerpt incomplete"));
        assert!(!response.contains("SHA256:"));
        assert!(!response.contains("Not fully returned"));
        assert!(response.contains("requested range 20-200"));
        let next = response
            .split("start_line=")
            .nth(1)
            .unwrap()
            .split(')')
            .next()
            .unwrap()
            .parse::<u32>()
            .unwrap();
        let continued = facts
            .explore(ExploreOptions {
                reads: Some(&[ExploreRead {
                    file_path: "lib.rs".into(),
                    start_line: Some(next),
                    end_line: Some(next),
                }]),
                max_bytes: Some(2000),
                ..Default::default()
            })
            .unwrap();
        assert!(continued.contains(&format!("{next}: // line {next}: 中文 evidence")));
        let batch = facts
            .explore(ExploreOptions {
                reads: Some(&[
                    ExploreRead {
                        file_path: "lib.rs".into(),
                        start_line: Some(201),
                        end_line: Some(240),
                    },
                    ExploreRead {
                        file_path: "lib.rs".into(),
                        start_line: Some(20),
                        end_line: Some(240),
                    },
                ]),
                max_bytes: Some(2000),
                ..Default::default()
            })
            .unwrap();
        assert!(batch.len() <= 2000, "{}", batch.len());
        assert!(batch.contains("start_line 201 is past EOF 200"), "{batch}");
        assert!(batch.contains("end_line 240 clipped to EOF 200"), "{batch}");
        assert!(batch.contains("20: // line 20: 中文 evidence"), "{batch}");
        assert!(batch.contains("excerpt incomplete"), "{batch}");
        let follow = facts
            .explore(ExploreOptions {
                file_path: Some("lib.rs"),
                start_line: Some(80),
                ..Default::default()
            })
            .unwrap();
        assert!(follow.contains("80: // line 80:"));
        assert!(facts
            .explore(ExploreOptions {
                file_path: Some("../outside.rs"),
                ..Default::default()
            })
            .is_err());
        assert!(facts
            .explore(ExploreOptions {
                start_line: Some(1),
                ..Default::default()
            })
            .is_err());
    }

    #[test]
    fn verified_source_rejects_post_refresh_changes() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        fs::write(root.path().join("lib.rs"), "pub fn before() {}\n").unwrap();
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("facts.sqlite"), LspMode::Off)
                .unwrap();
        facts.refresh().unwrap();
        let hashes = facts.store.get_file_hashes().unwrap();
        fs::write(root.path().join("lib.rs"), "pub fn after() {}\n").unwrap();
        assert!(facts
            .exploration_source("lib.rs", Some(&hashes["lib.rs"]))
            .err()
            .unwrap()
            .to_string()
            .contains("changed after refresh"));
    }

    #[test]
    fn lexical_focus_uses_words_and_long_lines_have_explicit_nonprogress() {
        assert_eq!(
            line_score(
                "const unrelated = \"repayment_retryless\";",
                &["payment".into(), "retry".into()]
            ),
            0
        );
        assert_eq!(
            line_score("// payment retry", &["payment".into(), "retry".into()]),
            2
        );
        assert_eq!(source_role("src/inspector.ts"), "implementation");
        assert_eq!(source_role("src/latest.rs"), "implementation");
        assert_eq!(source_role("tests/network.rs"), "test");
        let source = Source {
            hash: "hash".into(),
            text: format!("{}\n", "x".repeat(40_000)),
        };
        let mut output = String::new();
        render_excerpts(
            &mut output,
            vec![Excerpt {
                path: "long.js".into(),
                start: 1,
                end: 1,
                reason: "focused source".into(),
                node_id: None,
                focus: 1,
            }],
            &HashMap::from([("long.js".into(), source)]),
            MAX_BYTES,
            false,
        );
        assert!(output.contains("read the cited file directly"));
        assert!(!output.contains("start_line=1"));
        assert!(output.len() <= MAX_BYTES);
    }
    fn card_excerpt(path: &str, start: u32, end: u32, id: Option<&str>) -> Excerpt {
        Excerpt {
            path: path.into(),
            start,
            end,
            reason: "implementation; lexical candidate".into(),
            node_id: id.map(str::to_string),
            focus: start,
        }
    }

    fn card_node(id: &str, name: &str, path: &str, start: u32, end: u32) -> CodeNode {
        CodeNode {
            id: id.into(),
            name: name.into(),
            qualified_name: None,
            rust_impl: None,
            kind: NodeKind::Function,
            file_path: path.into(),
            start_line: start,
            end_line: end,
            start_column: 0,
            end_column: 1,
            language: crate::types::Language::Rust,
            body: None,
            documentation: None,
            exported: None,
            is_local: false,
        }
    }

    fn card_source(path: &str, text: &str) -> HashMap<String, Source> {
        HashMap::from([(
            path.into(),
            Source {
                hash: hex::encode(Sha256::digest(text.as_bytes())),
                text: text.into(),
            },
        )])
    }

    #[test]
    fn cards_preserve_selected_and_ranked_order_and_distinct_contained_owners() {
        let parent = card_excerpt("fixture.rs", 1, 8, Some("parent"));
        let child = card_excerpt("fixture.rs", 2, 3, Some("child"));
        let fallback = card_excerpt("fixture.rs", 5, 6, None);
        let cards = card_sequence(
            vec![parent.clone(), child.clone(), parent.clone()],
            vec![child, fallback, parent],
        );
        assert_eq!(cards.len(), 3);
        assert_eq!(cards[0].0.node_id.as_deref(), Some("parent"));
        assert_eq!(cards[1].0.node_id.as_deref(), Some("child"));
        assert_eq!(cards[2].0.start, 5);
        assert_eq!(
            cards
                .iter()
                .map(|(_, deferred)| *deferred)
                .collect::<Vec<_>>(),
            vec![false, false, true]
        );
        let nodes = vec![
            card_node("parent", "parent", "fixture.rs", 1, 8),
            card_node("child", "child", "fixture.rs", 2, 3),
        ];
        let sources = card_source(
            "fixture.rs",
            "fn parent() {\nfn child() {\n}\nplain\nfallback\nneedle\nplain\n}\n",
        );
        let mut response = String::new();
        render_cards(
            &mut response,
            cards,
            &nodes,
            &["needle".into()],
            &sources,
            2000,
        )
        .unwrap();
        for range in ["fixture.rs:1-8", "fixture.rs:2-3", "fixture.rs:5-6"] {
            assert_eq!(response.matches(range).count(), 1);
        }
        assert_eq!(response.matches("[complete] implementation").count(), 3);
        assert!(response.contains("implementation; deferred"));
    }

    #[test]
    fn cards_keep_36_selected_owners_without_overflow() {
        let selected = (0..36)
            .map(|i| card_excerpt("fixture.rs", i + 1, i + 1, None))
            .collect();
        let cards = card_sequence(selected, vec![card_excerpt("fixture.rs", 37, 37, None)]);
        assert_eq!(cards.len(), 36);
        assert_eq!(cards.last().unwrap().0.start, 36);
        assert!(cards.iter().all(|(_, deferred)| !deferred));
    }

    #[test]
    fn cards_show_numbered_first_and_best_lines_with_an_explicit_gap() {
        let text = format!(
            "identity\n{}\n{}\nneedle\nneedle\n",
            "plain".repeat(500),
            "plain".repeat(500)
        );
        let sources = card_source("fixture.rs", &text);
        let mut response = String::new();
        render_cards(
            &mut response,
            card_sequence(vec![card_excerpt("fixture.rs", 1, 5, None)], vec![]),
            &[],
            &["needle".into()],
            &sources,
            2000,
        )
        .unwrap();
        assert!(response
            .contains("1: identity\n[... source lines omitted ...]\n4: needle\n5: needle\n"));
        assert!(!response.contains("2: plain"));
        assert!(!response.contains("complete function"));
    }

    #[test]
    fn cards_show_an_identical_start_and_focus_line_once() {
        let sources = card_source("fixture.rs", "needle\nplain\n");
        let mut response = String::new();
        render_cards(
            &mut response,
            card_sequence(vec![card_excerpt("fixture.rs", 1, 2, None)], vec![]),
            &[],
            &["needle".into()],
            &sources,
            2000,
        )
        .unwrap();
        assert_eq!(response.matches("1: needle\n").count(), 1);
        assert!(!response.contains("source lines omitted"));
    }

    #[test]
    fn cards_with_no_matching_line_return_a_complete_fitting_range() {
        let sources = card_source("fixture.rs", "identity\nplain\n");
        let mut response = String::new();
        render_cards(
            &mut response,
            card_sequence(vec![card_excerpt("fixture.rs", 1, 2, None)], vec![]),
            &[],
            &["absent".into()],
            &sources,
            2000,
        )
        .unwrap();
        assert_eq!(response.matches("1: identity\n").count(), 1);
        assert!(response.contains("2: plain"));
        assert!(response.contains("[complete] implementation"));
    }

    #[test]
    fn card_metadata_budget_keeps_a_whole_prefix_and_reports_omissions() {
        let text = (1..=36).map(|i| format!("line_{i}\n")).collect::<String>();
        let sources = card_source("fixture.rs", &text);
        let cards = card_sequence(
            (1..=36)
                .map(|i| card_excerpt("fixture.rs", i, i, None))
                .collect(),
            vec![],
        );
        let mut response = String::new();
        render_cards(&mut response, cards, &[], &[], &sources, 2000).unwrap();
        let returned = response.matches("\n## fixture.rs:").count();
        assert!((1..36).contains(&returned));
        for line in 1..=returned {
            assert_eq!(
                response
                    .matches(&format!("fixture.rs:{line}-{line} |"))
                    .count(),
                1
            );
        }
        assert!(!response.contains(&format!("## fixture.rs:{}-{}", returned + 1, returned + 1)));
        assert!(response.contains(&format!("{} additional cards omitted", 36 - returned)));
        assert!(response.len() <= 2000);
        assert!(!response.contains("[response truncated"));
    }

    #[test]
    fn cards_with_no_fitting_metadata_emit_only_an_explicit_omission() {
        let path = "x".repeat(2000);
        let sources = card_source(&path, "identity\n");
        let mut response = String::new();
        render_cards(
            &mut response,
            card_sequence(vec![card_excerpt(&path, 1, 1, None)], vec![]),
            &[],
            &[],
            &sources,
            2000,
        )
        .unwrap();
        assert!(response.contains("1 additional cards omitted by metadata byte budget"));
        assert!(!response.contains("## "));
        assert!(!response.contains("SHA256:"));
        assert!(response.len() <= 2000);
    }

    #[test]
    fn cards_omit_whole_long_utf8_lines_and_mark_source_omitted() {
        let text = format!("{}\n", "中文".repeat(1000));
        let sources = card_source("fixture.rs", &text);
        let mut response = String::new();
        render_cards(
            &mut response,
            card_sequence(vec![card_excerpt("fixture.rs", 1, 1, None)], vec![]),
            &[],
            &[],
            &sources,
            2000,
        )
        .unwrap();
        assert!(response.contains("[source omitted] implementation"));
        assert!(!response.contains("1: 中文"));
        assert!(response.len() <= 2000);
    }

    #[test]
    fn cards_reject_invalid_utf8_columns_and_keep_headings_line_based() {
        let prefix = "中文".repeat(1000);
        let definition = "fn needle() {}";
        let text = format!("{prefix}{definition}\n");
        let sources = card_source("fixture.rs", &text);
        let mut node = card_node("owner", "needle", "fixture.rs", 1, 1);
        node.start_column = prefix.len() as u32;
        node.end_column = (prefix.len() + definition.len()) as u32;
        for invalid in ["utf8", "past_end", "reversed", "heading"] {
            let mut node = node.clone();
            match invalid {
                "utf8" => node.start_column = 1,
                "past_end" => node.end_column += 1,
                "reversed" => node.end_column = node.start_column,
                "heading" => node.kind = NodeKind::Heading,
                _ => unreachable!(),
            }
            let mut response = String::new();
            render_cards(
                &mut response,
                card_sequence(
                    vec![card_excerpt("fixture.rs", 1, 1, Some("owner"))],
                    vec![],
                ),
                &[node],
                &[],
                &sources,
                2000,
            )
            .unwrap();
            assert!(response.contains("[source omitted] implementation"));
            assert!(!response.contains("column fragment"));
            assert!(!response.contains(definition));
            assert!(response.len() <= 2000);
        }
    }

    #[test]
    fn column_previews_keep_each_cards_original_source_share() {
        let prefix = " ".repeat(3000);
        let small = "fn small() {}";
        let large = format!("fn large() {{ /*{}*/ }}", "x".repeat(1300));
        let sources = card_source("fixture.rs", &format!("{prefix}{small}\n{prefix}{large}\n"));
        let nodes = [small, &large]
            .into_iter()
            .enumerate()
            .map(|(index, definition)| {
                let name = if index == 0 { "small" } else { "large" };
                let mut node =
                    card_node(name, name, "fixture.rs", index as u32 + 1, index as u32 + 1);
                node.start_column = prefix.len() as u32;
                node.end_column = (prefix.len() + definition.len()) as u32;
                node
            })
            .collect::<Vec<_>>();
        let mut alone = String::new();
        render_cards(
            &mut alone,
            card_sequence(
                vec![card_excerpt("fixture.rs", 2, 2, Some("large"))],
                vec![],
            ),
            &nodes,
            &[],
            &sources,
            2000,
        )
        .unwrap();
        assert!(alone.contains(&large));
        let mut shared = String::new();
        render_cards(
            &mut shared,
            card_sequence(
                vec![
                    card_excerpt("fixture.rs", 1, 1, Some("small")),
                    card_excerpt("fixture.rs", 2, 2, Some("large")),
                ],
                vec![],
            ),
            &nodes,
            &[],
            &sources,
            2000,
        )
        .unwrap();
        assert!(shared.contains(small));
        assert!(shared.contains("[source omitted] implementation"));
        assert!(!shared.contains(&large));
        assert!(shared.len() <= 2000);
    }

    #[test]
    fn cards_do_not_borrow_unused_preview_bytes_from_another_card() {
        let text = format!("short\n{}\n", "x".repeat(1400));
        let sources = card_source("fixture.rs", &text);
        let mut response = String::new();
        render_cards(
            &mut response,
            card_sequence(
                vec![
                    card_excerpt("fixture.rs", 1, 1, None),
                    card_excerpt("fixture.rs", 2, 2, None),
                ],
                vec![],
            ),
            &[],
            &[],
            &sources,
            2000,
        )
        .unwrap();
        assert!(response.contains("1: short\n"));
        assert!(response
            .contains("fixture.rs:2-2 | lexical source range\n[source omitted] implementation"));
        assert!(!response.contains("2: x"));
    }

    #[test]
    fn cards_keep_verified_hashes_internal() {
        let sources = card_source("fixture.rs", "first\nsecond\n");
        let mut response = String::new();
        render_cards(
            &mut response,
            card_sequence(
                vec![
                    card_excerpt("fixture.rs", 1, 1, None),
                    card_excerpt("fixture.rs", 2, 2, None),
                ],
                vec![],
            ),
            &[],
            &[],
            &sources,
            2000,
        )
        .unwrap();
        assert!(!response.contains("SHA256:"));
        assert!(!response.contains(&sources["fixture.rs"].hash));
        assert!(response.contains("1: first\n"));
        assert!(response.contains("2: second\n"));
    }

    #[test]
    fn cards_spend_removed_metadata_bytes_on_complete_source() {
        let text = (1..=4)
            .map(|line| format!("// needle {line}: {}\n", "x".repeat(412)))
            .collect::<String>();
        let sources = card_source("fixture.rs", &text);
        let node = card_node("owner", "needle", "fixture.rs", 1, 4);
        let mut response = String::new();
        render_cards(
            &mut response,
            card_sequence(
                vec![card_excerpt("fixture.rs", 1, 4, Some("owner"))],
                vec![],
            ),
            &[node],
            &["needle".into()],
            &sources,
            2000,
        )
        .unwrap();
        assert!(response.contains("[complete] implementation"), "{response}");
        for (index, line) in text.lines().enumerate() {
            assert!(response.contains(&format!("{}: {line}\n", index + 1)));
        }
        assert_eq!(response.matches("fixture.rs:1-4").count(), 1);
        assert!(!response.contains(&sources["fixture.rs"].hash));
        assert!(response.len() <= 2000);
    }

    #[test]
    fn card_previews_use_remaining_capacity_and_preserve_utf8_lines() {
        let text = (1..=200)
            .map(|line| format!("// needle {line}: {}\n", "中文".repeat(25)))
            .collect::<String>();
        let sources = card_source("fixture.rs", &text);
        for budget in [2000, 4000, 24_000, 32_000] {
            let mut response = String::new();
            render_cards(
                &mut response,
                card_sequence(vec![card_excerpt("fixture.rs", 1, 200, None)], vec![]),
                &[],
                &["needle".into()],
                &sources,
                budget,
            )
            .unwrap();
            assert!(response.contains("[preview] implementation"));
            let returned = response
                .lines()
                .filter_map(|line| line.split_once(": "))
                .filter_map(|(number, source)| {
                    number.parse::<usize>().ok().map(|line| (line, source))
                })
                .collect::<Vec<_>>();
            assert!(returned.len() > 2, "budget {budget}: {response}");
            for (line, actual) in returned {
                assert_eq!(actual, text.lines().nth(line - 1).unwrap());
            }
            assert_eq!(response.matches("fixture.rs:1-200").count(), 1);
            assert!(response.len() <= budget);
        }
    }

    #[test]
    fn source_metadata_like_text_remains_verbatim_in_cards_and_reads() {
        let text = "SHA256: source-owned hash\n[preview; full owner range fixture.rs:1-2]\n";
        let sources = card_source("fixture.rs", text);
        let mut cards = String::new();
        render_cards(
            &mut cards,
            card_sequence(vec![card_excerpt("fixture.rs", 1, 2, None)], vec![]),
            &[],
            &[],
            &sources,
            2000,
        )
        .unwrap();
        let mut reads = String::new();
        render_excerpts(
            &mut reads,
            vec![card_excerpt("fixture.rs", 1, 2, None)],
            &sources,
            2000,
            false,
        );
        for response in [cards, reads] {
            assert!(response.contains("1: SHA256: source-owned hash\n"));
            assert!(response.contains("2: [preview; full owner range fixture.rs:1-2]\n"));
            assert!(!response.contains(&sources["fixture.rs"].hash));
        }
    }

    #[test]
    fn cards_preserve_source_names_status_and_relationship_uncertainty() {
        let path = "[locator-only;lexical candidate/fixture.rs";
        let mut node = card_node("owner", "[locator-only;owner", path, 1, 2);
        node.kind = NodeKind::Heading;
        let sources = card_source(path, "identity\nneedle\n");
        for reason in [
            "direct static callee at lexical candidate/file.rs:1",
            "name-matched source candidate at owner unavailable/file.rs:1; receiver unresolved",
        ] {
            let mut excerpt = card_excerpt(path, 1, 2, Some("owner"));
            excerpt.reason = format!("{reason}; heading {}", node.name);
            let mut response = String::new();
            render_cards(
                &mut response,
                card_sequence(vec![excerpt], vec![]),
                std::slice::from_ref(&node),
                &["needle".into()],
                &sources,
                2000,
            )
            .unwrap();
            assert!(response.contains(&format!("## {path}:1-2 | heading [locator-only;owner\n")));
            assert!(response.contains("[complete]"));
            assert!(response.contains(reason));
            assert_eq!(response.matches(&node.name).count(), 1);
        }
    }

    #[test]
    fn card_query_echo_is_omitted_only_when_fixed_metadata_cannot_fit() {
        let raw = "a".repeat(8192);
        let terms = query_terms(&raw);
        assert_eq!(terms, vec![raw]);
        let mut response = "Root: fixture\nFreshness: fresh | generation 1\nScope: .\n".to_string();
        let sources = card_source("fixture.rs", "identity\n");
        render_cards(
            &mut response,
            card_sequence(vec![card_excerpt("fixture.rs", 1, 1, None)], vec![]),
            &[],
            &terms,
            &sources,
            2000,
        )
        .unwrap();
        assert_eq!(
            response.matches("term echo omitted by byte budget").count(),
            1
        );
        assert!(response.contains("Freshness: fresh | generation 1"));
        assert!(response.len() <= 2000);

        let mut fitting_echo = String::new();
        let path = "x".repeat(200);
        render_cards(
            &mut fitting_echo,
            card_sequence(vec![card_excerpt(&path, 1, 1, None)], vec![]),
            &[],
            &["b".repeat(1600)],
            &card_source(&path, "identity\n"),
            2000,
        )
        .unwrap();
        assert_eq!(fitting_echo.matches("Lexical candidates for:").count(), 1);
        assert!(fitting_echo.contains("1 additional cards omitted"));
        assert!(!fitting_echo.contains("## "));
    }

    #[test]
    fn optional_echo_omission_note_cannot_crowd_out_mandatory_metadata() {
        let mut output = "p".repeat(70);
        card_query_echo(&mut output, &["needle".into()], 2000, 1900);
        assert_eq!(output, "p".repeat(70));
    }

    #[test]
    fn card_renderer_returns_an_error_when_mandatory_provenance_cannot_fit() {
        let mut response = "mandatory provenance".repeat(200);
        let result = render_cards(
            &mut response,
            card_sequence(vec![card_excerpt("fixture.rs", 1, 1, None)], vec![]),
            &[],
            &[],
            &card_source("fixture.rs", "identity\n"),
            2000,
        );
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("mandatory exploration metadata exceeds max_bytes"));
    }
}
