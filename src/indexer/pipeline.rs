//! Indexing pipeline — the heart of CodeGraph.
//!
//! Orchestrates file discovery, parsing, node/edge extraction, and
//! incremental storage. Uses rayon for parallel parsing (the killer
//! Rust advantage over the sequential TypeScript version).
//!
//! # Two-pass architecture
//!
//! - **Pass 1**: Parse every file and extract nodes (embarrassingly parallel —
//!   each file is independent). tree-sitter `Parser` is not Send/Sync, so we
//!   create one per rayon task.
//! - **Pass 2**: Build a cross-file node index, then extract edges. Edge
//!   extraction needs the global symbol table, but each file is still
//!   independent once the index is built.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex};
use std::thread::{self, ScopedJoinHandle};
use std::time::{Duration, Instant};

use ignore::WalkBuilder;
use rayon::prelude::*;
use sha2::{Digest, Sha256};

use crate::error::{CodeFactsError, Result};
use crate::graph::store::GraphStore;
use crate::indexer::endpoints::{extract_endpoint_edges, extract_endpoints, EndpointBinding};
use crate::indexer::extractor::Extractor;
use crate::indexer::markdown::extract_markdown;
use crate::indexer::parser::CodeParser;
use crate::resolution::imports::resolve_imports;
use crate::types::{CodeEdge, CodeNode, EdgeKind, Language, NodeKind};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Skip files larger than 2 MB (generated files, minified bundles, etc.)
const MAX_FILE_SIZE: u64 = 2 * 1024 * 1024;
/// A dynamic call can have many same-named candidates in a large repository.
/// Preserve a bounded, deterministic candidate set rather than falsely
/// promoting one arbitrary target to a static fact.
const MAX_AMBIGUOUS_CALL_TARGETS: usize = 32;

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Options controlling an indexing run.
pub struct IndexOptions {
    pub root_dir: PathBuf,
    pub incremental: bool,
}

/// Summary of an indexing run.
#[derive(Debug, Clone)]
pub struct IndexResult {
    pub files_indexed: usize,
    /// Total files not successfully indexed during this refresh, including
    /// unchanged files reused from the prior snapshot.
    pub files_skipped: usize,
    pub files_unchanged: usize,
    pub files_too_large: usize,
    pub files_unreadable: usize,
    pub files_parse_failed: usize,
    pub files_extract_failed: usize,
    /// Read/path/parse/extract failures that make the snapshot partial;
    /// size-limit skips are reported separately in `files_too_large`.
    pub files_failed: usize,
    pub nodes_created: usize,
    pub edges_created: usize,
    /// Existing edge occurrences whose target bindings were recomputed during
    /// an incremental refresh.
    pub relationships_rebound: usize,
    pub duration_ms: u128,
}

impl std::fmt::Display for IndexResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Indexed {} files ({} skipped): {} nodes, {} edges in {}ms",
            self.files_indexed,
            self.files_skipped,
            self.nodes_created,
            self.edges_created,
            self.duration_ms,
        )
    }
}

/// Per-file state carried between Pass 1 and Pass 2.
struct FileParseState {
    relative_path: String,
    language: Language,
    content_hash: String,
    source_text: String,
    nodes: Vec<CodeNode>,
    endpoints: Vec<EndpointBinding>,
    markdown_edges: Vec<CodeEdge>,
    tree: Option<tree_sitter::Tree>,
}

#[derive(Default)]
struct FileSkipCounts {
    unchanged: AtomicUsize,
    too_large: AtomicUsize,
    unreadable: AtomicUsize,
    parse_failed: AtomicUsize,
    extract_failed: AtomicUsize,
}

impl FileSkipCounts {
    fn total(&self) -> usize {
        self.unchanged.load(Ordering::Relaxed)
            + self.too_large.load(Ordering::Relaxed)
            + self.unreadable.load(Ordering::Relaxed)
            + self.parse_failed.load(Ordering::Relaxed)
            + self.extract_failed.load(Ordering::Relaxed)
    }

    fn failures(&self) -> usize {
        self.unreadable.load(Ordering::Relaxed)
            + self.parse_failed.load(Ordering::Relaxed)
            + self.extract_failed.load(Ordering::Relaxed)
    }
}

// Pass 1 diagnostics only: worker locks never span file work or stderr output.
#[derive(Clone, Copy)]
enum RefreshPhase {
    Prepare,
    Metadata,
    Read,
    Hash,
    Compare,
    Parse,
    Extract,
    Markdown,
}

const REFRESH_PHASE_NAMES: [&str; 8] = [
    "prepare", "metadata", "read", "hash", "compare", "parse", "extract", "markdown",
];

#[derive(Clone, Copy)]
struct RefreshActiveFile {
    index: usize,
    phase: RefreshPhase,
    file_started: Instant,
    phase_started: Instant,
}

#[derive(Clone, Copy, Default)]
struct RefreshWorker {
    completed: usize,
    reprocess_started: usize,
    active: Option<RefreshActiveFile>,
}

struct RefreshProgress {
    slots: Vec<Mutex<RefreshWorker>>,
    untracked_files: AtomicUsize,
}

struct RefreshFile<'a>(Option<&'a Mutex<RefreshWorker>>);

impl<'a> RefreshFile<'a> {
    fn enter(progress: Option<&'a RefreshProgress>, index: usize) -> Self {
        let slot = progress.and_then(|progress| {
            let slot = rayon::current_thread_index().and_then(|i| progress.slots.get(i));
            if slot.is_none() {
                progress.untracked_files.fetch_add(1, Ordering::Relaxed);
            }
            slot
        });
        if let Some(slot) = slot {
            let now = Instant::now();
            slot.lock().unwrap().active = Some(RefreshActiveFile {
                index,
                phase: RefreshPhase::Prepare,
                file_started: now,
                phase_started: now,
            });
        }
        Self(slot)
    }

    fn phase(&self, phase: RefreshPhase) {
        if let Some(slot) = self.0 {
            let now = Instant::now();
            let mut worker = slot.lock().unwrap();
            let active = worker.active.as_mut().unwrap();
            active.phase = phase;
            active.phase_started = now;
        }
    }

    fn reprocess(&self) {
        if let Some(slot) = self.0 {
            slot.lock().unwrap().reprocess_started += 1;
        }
    }
}

impl Drop for RefreshFile<'_> {
    fn drop(&mut self) {
        if let Some(slot) = self.0 {
            if !thread::panicking() {
                let mut worker = slot.lock().unwrap();
                worker.completed += 1;
                worker.active = None;
            }
        }
    }
}

impl RefreshProgress {
    fn snapshot(&self, paths: &[PathBuf], root: &Path, start: Instant, final_run: Option<bool>) {
        let mut completed = 0;
        let mut reprocess_started = 0;
        let mut phases = [0; 8];
        let mut unavailable = 0;
        let mut longest: Option<RefreshActiveFile> = None;
        for slot in &self.slots {
            // Copy scalar state, then release the lock before aggregation/output.
            let worker = match slot.try_lock() {
                Ok(worker) => *worker,
                Err(_) => {
                    unavailable += 1;
                    continue;
                }
            };
            completed += worker.completed;
            reprocess_started += worker.reprocess_started;
            if let Some(active) = worker.active {
                phases[active.phase as usize] += 1;
                if longest.is_none_or(|old| active.file_started < old.file_started) {
                    longest = Some(active);
                }
            }
        }
        let untracked = self.untracked_files.load(Ordering::Relaxed);
        let partial = unavailable != 0 || untracked != 0;
        let active: usize = phases.iter().sum();
        let incomplete = final_run.is_some_and(|unwinding| {
            unwinding || partial || completed != paths.len() || active != 0
        });
        let phase_counts = REFRESH_PHASE_NAMES
            .iter()
            .zip(phases)
            .map(|(name, count)| format!("{name}:{count}"))
            .collect::<Vec<_>>()
            .join(",");
        let now = Instant::now();
        let detail = longest.map_or_else(
            || "longest_index=none longest_phase=none file_ms=0 phase_ms=0 path=\"\" truncated=false".into(),
            |file| {
                let relative = paths[file.index]
                    .strip_prefix(root)
                    .expect("collect_files returns paths rooted at root")
                    .to_string_lossy();
                let mut chars = relative.chars();
                let path: String = chars.by_ref().take(128).map(|c| if c == '\\' { '/' } else { c }).collect();
                let truncated = chars.next().is_some();
                format!(
                    "longest_index={} longest_phase={} file_ms={} phase_ms={} path={path:?} truncated={truncated}",
                    file.index, REFRESH_PHASE_NAMES[file.phase as usize],
                    now.duration_since(file.file_started).as_millis(),
                    now.duration_since(file.phase_started).as_millis(),
                )
            },
        );
        // Debug formatting escapes control characters; 128 Unicode chars keep the line <2 KiB.
        let _ = writeln!(
            std::io::stderr(),
            "CODEFACTS_PROFILE_REFRESH_PROGRESS t_ms={} completed={completed} total={} slots={} active={active} phases={phase_counts} reprocess_started={reprocess_started} {detail} unavailable_slots={unavailable} untracked_files={untracked} partial={partial} final={} incomplete={incomplete}",
            start.elapsed().as_millis(), paths.len(), self.slots.len(), final_run.is_some(),
        );
    }
}

struct RefreshMonitor<'scope> {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<ScopedJoinHandle<'scope, ()>>,
    progress: &'scope RefreshProgress,
    paths: &'scope [PathBuf],
    root: &'scope Path,
    start: Instant,
}

impl Drop for RefreshMonitor<'_> {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.progress
            .snapshot(self.paths, self.root, self.start, Some(thread::panicking()));
    }
}

fn profile_refresh_pass1<T>(
    enabled: bool,
    paths: &[PathBuf],
    root: &Path,
    start: Instant,
    run: impl FnOnce(Option<&RefreshProgress>) -> T,
) -> T {
    if !enabled {
        return run(None);
    }
    let progress = RefreshProgress {
        slots: (0..rayon::current_num_threads())
            .map(|_| Mutex::new(RefreshWorker::default()))
            .collect(),
        untracked_files: AtomicUsize::new(0),
    };
    thread::scope(|scope| {
        let (stop, receiver) = mpsc::channel();
        let progress = &progress;
        let monitor = RefreshMonitor {
            stop: Some(stop),
            progress,
            paths,
            root,
            start,
            thread: Some(scope.spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    receiver.recv_timeout(Duration::from_secs(1))
                {
                    progress.snapshot(paths, root, start, None);
                }
            })),
        };
        let result = run(Some(progress));
        drop(monitor);
        result
    })
}

// ---------------------------------------------------------------------------
// Pipeline
// ---------------------------------------------------------------------------

/// The two-pass indexing pipeline.
pub struct IndexingPipeline<'a> {
    store: &'a GraphStore,
}

impl<'a> IndexingPipeline<'a> {
    pub fn new(store: &'a GraphStore) -> Self {
        Self { store }
    }

    /// Index an entire directory tree.
    pub fn index_directory(&self, options: &IndexOptions) -> Result<IndexResult> {
        let start = Instant::now();
        let profile_refresh = std::env::var_os("CODEFACTS_PROFILE_REFRESH").is_some();
        let trace = |phase: &str| {
            if profile_refresh {
                eprintln!(
                    "CODEFACTS_PROFILE_REFRESH phase={phase} elapsed_ms={:.3}",
                    start.elapsed().as_secs_f64() * 1000.0
                );
            }
        };
        trace("start");
        let root = &options.root_dir;
        // Schema migrations can retain old rows only long enough to discover
        // the repository; their relationship evidence is not trustworthy.
        // Force one source pass, then return to the incremental path.
        let incremental = options.incremental && !self.store.full_reindex_required()?;
        trace("reindex-marker");

        // ---- Collect files ----
        let file_paths = collect_files(root)?;
        trace("collect");

        let current_paths: HashSet<String> = file_paths
            .iter()
            .map(|path| {
                path.strip_prefix(root)
                    .expect("collect_files returns paths rooted at root")
            })
            .map(|path| path.to_string_lossy().replace('\\', "/"))
            .collect();
        trace("current-paths");

        // Pre-fetch all file hashes for incremental checks (before rayon).
        // This avoids touching the non-Sync Connection from parallel threads.
        let stored_hashes = self.store.get_file_hashes()?;
        trace("stored-hashes");
        let skip_counts = FileSkipCounts::default();

        // ---- Pass 1: parse & extract nodes (parallel via rayon) ----
        // Shared indexing and opt-in trace state are Sync. No DB access here.
        if profile_refresh {
            eprintln!(
                "CODEFACTS_PROFILE_REFRESH_PASS files={} stored_hashes={} incremental={incremental} elapsed_ms={:.3}",
                file_paths.len(), stored_hashes.len(), start.elapsed().as_secs_f64() * 1000.0
            );
        }
        let parsed: Vec<FileParseState> =
            profile_refresh_pass1(profile_refresh, &file_paths, root, start, |progress| {
                file_paths
                    .par_iter()
                    .enumerate()
                    .filter_map(|(file_index, abs_path)| {
                        let file_progress = RefreshFile::enter(progress, file_index);
                        // Compute relative path
                        let rel_path = abs_path
                            .strip_prefix(root)
                            .expect("collect_files returns paths rooted at root")
                            .to_string_lossy()
                            .replace('\\', "/");

                        // Check file size
                        file_progress.phase(RefreshPhase::Metadata);
                        let metadata = match fs::metadata(abs_path) {
                            Ok(m) => m,
                            Err(_) => {
                                skip_counts.unreadable.fetch_add(1, Ordering::Relaxed);
                                return None;
                            }
                        };
                        if metadata.len() > MAX_FILE_SIZE {
                            skip_counts.too_large.fetch_add(1, Ordering::Relaxed);
                            return None;
                        }

                        // Read source text
                        file_progress.phase(RefreshPhase::Read);
                        let source_text = match fs::read_to_string(abs_path) {
                            Ok(s) => s,
                            Err(_) => {
                                skip_counts.unreadable.fetch_add(1, Ordering::Relaxed);
                                return None;
                            }
                        };

                        // Content hash for incremental indexing
                        file_progress.phase(RefreshPhase::Hash);
                        let content_hash = sha256_hex(&source_text);
                        file_progress.phase(RefreshPhase::Compare);

                        // Incremental: skip if unchanged (using pre-fetched hash map)
                        if incremental {
                            if let Some(stored) = stored_hashes.get(&rel_path) {
                                if stored == &content_hash {
                                    skip_counts.unchanged.fetch_add(1, Ordering::Relaxed);
                                    return None;
                                }
                            }
                        }

                        file_progress.reprocess();

                        // Detect language
                        let language = CodeParser::detect_language(&rel_path)
                            .expect("collect_files returns supported source paths");

                        let (mut nodes, endpoints, markdown_edges, tree) =
                            if language == Language::Markdown {
                                file_progress.phase(RefreshPhase::Markdown);
                                let extraction = extract_markdown(&rel_path, &source_text);
                                (extraction.nodes, Vec::new(), extraction.edges, None)
                            } else {
                                // Parse with a thread-local Parser (Parser is NOT Send/Sync)
                                file_progress.phase(RefreshPhase::Parse);
                                let parser = CodeParser::new();
                                let tree = match parser.parse(&source_text, language) {
                                    Ok(t) => t,
                                    Err(_) => {
                                        skip_counts.parse_failed.fetch_add(1, Ordering::Relaxed);
                                        return None;
                                    }
                                };
                                file_progress.phase(RefreshPhase::Extract);
                                let nodes = match Extractor::extract_nodes(
                                    &tree,
                                    &rel_path,
                                    language,
                                    &source_text,
                                ) {
                                    Ok(n) => n,
                                    Err(_) => {
                                        skip_counts.extract_failed.fetch_add(1, Ordering::Relaxed);
                                        return None;
                                    }
                                };
                                (
                                    nodes,
                                    extract_endpoints(&rel_path, language, &source_text, &tree),
                                    Vec::new(),
                                    Some(tree),
                                )
                            };
                        nodes.extend(endpoints.iter().map(|binding| binding.endpoint.clone()));

                        Some(FileParseState {
                            relative_path: rel_path,
                            language,
                            content_hash,
                            source_text,
                            nodes,
                            endpoints,
                            markdown_edges,
                            tree,
                        })
                    })
                    .collect()
            });
        trace("parse-sources");

        let reindexed_paths: HashSet<&str> = parsed
            .iter()
            .map(|state| state.relative_path.as_str())
            .collect();
        // A full pass establishes the extraction version of every retained
        // fact. Omitted old files cannot be verified at that version: remove
        // their facts and hashes atomically with the successful replacements.
        // Their reported source gaps remain partial and are retried next time
        // because they have no stored hash. Incremental gaps retain the prior
        // snapshot under the existing partial-freshness contract.
        let removed_paths: Vec<String> = stored_hashes
            .keys()
            .filter(|path| {
                !current_paths.contains(*path)
                    || (!incremental && !reindexed_paths.contains(path.as_str()))
            })
            .cloned()
            .collect();
        let mut removed_nodes = Vec::new();
        for path in &removed_paths {
            removed_nodes.extend(self.store.get_nodes_by_file(path)?);
        }
        let removed_path_set: HashSet<&str> = removed_paths.iter().map(String::as_str).collect();
        trace("removed-paths");

        // Source hashes have been checked. With no successful replacements or
        // deletions, incremental refresh has no facts or metadata to mutate.
        // Retain skip/failure counts even when the prior snapshot is partial.
        if incremental && parsed.is_empty() && removed_paths.is_empty() {
            trace("unchanged-return");
            return Ok(IndexResult {
                files_indexed: 0,
                files_skipped: skip_counts.total(),
                files_unchanged: skip_counts.unchanged.load(Ordering::Relaxed),
                files_too_large: skip_counts.too_large.load(Ordering::Relaxed),
                files_unreadable: skip_counts.unreadable.load(Ordering::Relaxed),
                files_parse_failed: skip_counts.parse_failed.load(Ordering::Relaxed),
                files_extract_failed: skip_counts.extract_failed.load(Ordering::Relaxed),
                files_failed: skip_counts.failures(),
                nodes_created: 0,
                edges_created: 0,
                relationships_rebound: 0,
                duration_ms: start.elapsed().as_millis(),
            });
        }

        // ---- Build cross-file node index ----
        // Keep existing nodes owned for the entire pass because `all_nodes`
        // borrows them while extracting edges for changed files.
        let existing_nodes = if incremental {
            self.store.nodes_for_binding()?
        } else {
            Vec::new()
        };
        let mut all_nodes: Vec<&CodeNode> = Vec::new();
        for state in &parsed {
            for node in &state.nodes {
                all_nodes.push(node);
            }
        }

        // In incremental mode, include existing nodes from files we didn't re-parse.
        if incremental {
            for node in &existing_nodes {
                if !reindexed_paths.contains(node.file_path.as_str())
                    && !removed_path_set.contains(node.file_path.as_str())
                {
                    all_nodes.push(node);
                }
            }
        }

        let node_index = build_node_index(&all_nodes);
        let changed_nodes = removed_nodes
            .iter()
            .chain(
                existing_nodes
                    .iter()
                    .filter(|node| reindexed_paths.contains(node.file_path.as_str())),
            )
            .chain(parsed.iter().flat_map(|state| state.nodes.iter()));
        let mut changed_target_names = HashSet::new();
        for node in changed_nodes {
            changed_target_names.insert(node.name.clone());
            if let Some(qualified) = &node.qualified_name {
                changed_target_names.insert(qualified.clone());
                if matches!(node.language, Language::Rust | Language::Cpp) {
                    changed_target_names.insert(qualified.replace('.', "::"));
                }
            }
        }

        // ---- Pass 2: extract edges & persist (parallel edge extraction) ----
        type FileData<'nodes> = (String, Language, String, &'nodes [CodeNode], Vec<CodeEdge>);
        let edge_results: Vec<Result<FileData<'_>>> = parsed
            .par_iter()
            .map(|state| {
                let mut edges = if state.language == Language::Markdown {
                    state.markdown_edges.clone()
                } else {
                    // Pass 1 already parsed this exact source and loaded the
                    // same language query. Reuse that tree so Pass 2 cannot
                    // manufacture a second, divergent source-failure path.
                    let tree = state
                        .tree
                        .as_ref()
                        .expect("non-Markdown parse state retains its syntax tree");
                    Extractor::extract_edges(
                        tree,
                        &state.relative_path,
                        state.language,
                        &state.source_text,
                        &state.nodes,
                        &node_index,
                    )?
                };
                // On a full pass every source file is already present in the
                // in-memory node index. Resolve receiver dispatch here rather
                // than doing a second SQLite-wide relationship rewrite after
                // persistence. This keeps cold indexing proportional to the
                // source pass while still preserving polymorphic candidates.
                edges = resolve_initial_call_candidates(edges, &node_index);
                edges.extend(extract_endpoint_edges(&state.endpoints, &node_index));

                Ok((
                    state.relative_path.clone(),
                    state.language,
                    state.content_hash.clone(),
                    state.nodes.as_slice(),
                    edges,
                ))
            })
            .collect();

        // ---- Collect edge results ----
        let file_data: Vec<FileData<'_>> = edge_results.into_iter().collect::<Result<_>>()?;

        // ---- Persist to SQLite (sequential — single connection) ----
        // Every mutation, including cleanup and generation metadata, shares
        // one store-owned transaction. Failed parsing above never enters it.
        let (files_indexed, nodes_created, edges_created, relationships_rebound) =
            self.store.with_transaction(|store| {
                for path in &removed_paths {
                    self.remove_file(path)?;
                }

                let mut files_indexed = 0usize;
                let mut nodes_created = 0usize;
                let mut edges_created = 0usize;
                for (rel_path, language, content_hash, nodes, edges) in file_data {
                    store.replace_file_data(&rel_path, nodes, &edges)?;
                    store.upsert_file_hash(&rel_path, &content_hash, language.as_str())?;
                    nodes_created += nodes.len();
                    edges_created += edges.len();
                    files_indexed += 1;
                }

                let changed = files_indexed > 0 || !removed_paths.is_empty();
                let mut relationships_rebound = 0usize;
                if changed {
                    let current_nodes = store.nodes_for_binding()?;
                    let current_node_refs = current_nodes.iter().collect::<Vec<_>>();
                    let current_node_index = build_node_index(&current_node_refs);
                    // A full pass resolves call candidates before persistence.
                    // Only an incremental pass revisits unchanged callers after
                    // a target definition has been added, moved, or removed.
                    if incremental {
                        relationships_rebound = self.rebind_static_targets(
                            &changed_target_names,
                            &current_nodes,
                            &current_node_index,
                        )?;
                    }

                    // Import resolution depends on both source paths and target
                    // symbols. Re-evaluate its derived relation set atomically.
                    store.delete_resolved_import_edges()?;
                    store.clear_all_unresolved_refs()?;
                    let mut nodes_by_file: HashMap<String, Vec<&CodeNode>> = HashMap::new();
                    for node in &current_nodes {
                        nodes_by_file
                            .entry(node.file_path.clone())
                            .or_default()
                            .push(node);
                    }
                    let raw_import_edges = store.get_raw_import_edges()?;
                    let resolution_result = resolve_imports(
                        &raw_import_edges,
                        &current_paths,
                        &current_node_index,
                        &nodes_by_file,
                    );
                    store.upsert_edges(&resolution_result.resolved_edges)?;
                    edges_created += resolution_result.resolved_edges.len();
                    for uref in &resolution_result.unresolved_refs {
                        store.insert_unresolved_ref(
                            &uref.source_id,
                            &uref.specifier,
                            &uref.ref_type,
                            &uref.file_path,
                            uref.line,
                        )?;
                    }
                }

                // All retained files now carry facts from this extraction
                // version, including when source gaps leave a partial snapshot.
                if !incremental {
                    store.mark_full_reindex_complete()?;
                }
                if changed {
                    store.advance_generation()?;
                }
                Ok((
                    files_indexed,
                    nodes_created,
                    edges_created,
                    relationships_rebound,
                ))
            })?;

        Ok(IndexResult {
            files_indexed,
            files_skipped: skip_counts.total(),
            files_unchanged: skip_counts.unchanged.load(Ordering::Relaxed),
            files_too_large: skip_counts.too_large.load(Ordering::Relaxed),
            files_unreadable: skip_counts.unreadable.load(Ordering::Relaxed),
            files_parse_failed: skip_counts.parse_failed.load(Ordering::Relaxed),
            files_extract_failed: skip_counts.extract_failed.load(Ordering::Relaxed),
            files_failed: skip_counts.failures(),
            nodes_created,
            edges_created,
            relationships_rebound,
            duration_ms: start.elapsed().as_millis(),
        })
    }

    /// Remove a file from the index entirely.
    pub fn remove_file(&self, relative_path: &str) -> Result<()> {
        self.store
            .delete_file_nodes_preserving_incoming(relative_path)?;
        self.store.clear_unresolved_refs_for_file(relative_path)?;
        self.store.delete_file_hash(relative_path)?;
        Ok(())
    }

    /// Re-resolve unchanged static relationship facts whose source spelling
    /// names a definition that was added, moved, or removed.  This is a
    /// database relation pass, not a source reparse.
    fn rebind_static_targets(
        &self,
        changed_names: &HashSet<String>,
        current_nodes: &[CodeNode],
        node_index: &HashMap<String, Vec<&CodeNode>>,
    ) -> Result<usize> {
        if changed_names.is_empty() {
            return Ok(0);
        }
        let mut names = changed_names.iter().cloned().collect::<Vec<_>>();
        names.sort();
        let edges = self.store.get_edges_by_target_names(&names)?;
        if edges.is_empty() {
            return Ok(0);
        }

        let mut candidate_groups: HashMap<String, Vec<CodeEdge>> = HashMap::new();
        let mut deleted = Vec::new();
        let mut inserted = Vec::new();

        for edge in edges {
            let Some(target_name) = edge.target_name.as_deref() else {
                continue;
            };
            if is_endpoint_candidate(&edge) || edge.kind == EdgeKind::Calls {
                candidate_groups
                    .entry(candidate_group_key(&edge, target_name))
                    .or_default()
                    .push(edge);
                continue;
            }

            let target_id = if edge.kind == EdgeKind::References
                && edge.metadata.as_ref().is_some_and(|metadata| {
                    metadata
                        .get("type_reference")
                        .is_some_and(|value| value == "true")
                }) {
                crate::indexer::extractor::resolve_type_reference_target(
                    target_name,
                    &edge.file_path,
                    current_nodes,
                    node_index,
                )
                .map(|node| node.id.clone())
                .unwrap_or_else(|| format!("unresolved:{target_name}"))
            } else {
                resolve_target_id(target_name, &edge.file_path, node_index)
            };
            if target_id != edge.target {
                deleted.push(edge.clone());
                let mut rebound_edge = edge;
                rebound_edge.target = target_id;
                inserted.push(rebound_edge);
            }
        }

        // Endpoint handler references and receiver dispatch with duplicate
        // definitions are candidate sets. Resolve each source location
        // instead of silently calling one same-named method a static fact.
        for group in candidate_groups.into_values() {
            let Some(template) = group.first() else {
                continue;
            };
            let Some(target_name) = template.target_name.as_deref() else {
                continue;
            };
            let candidates = if is_endpoint_candidate(template) {
                let targets = callable_candidates(template, target_name, node_index);
                CandidateSet {
                    candidate_count: targets.len(),
                    targets,
                    resolution: Some("endpoint_handler_candidate"),
                }
            } else {
                call_candidates(template, target_name, node_index)
            };
            let replacements = if candidates.targets.is_empty() {
                vec![unresolved_candidate_edge(
                    template,
                    target_name,
                    candidates.candidate_count,
                    candidates.resolution,
                )]
            } else {
                materialize_candidate_edges(template, candidates)
            };
            // Reindexed definitions may keep the same binding. Preserve those
            // occurrences while still resolving new source facts and changes
            // to candidate targets or uncertainty metadata.
            let unchanged = group.len() == replacements.len()
                && group.iter().all(|old| {
                    replacements.iter().any(|new| {
                        old.source == new.source
                            && old.target == new.target
                            && old.kind == new.kind
                            && old.file_path == new.file_path
                            && old.line == new.line
                            && old.target_name == new.target_name
                            && old.metadata == new.metadata
                    })
                });
            if !unchanged {
                deleted.extend(group);
                inserted.extend(replacements);
            }
        }

        // Count the persisted edge occurrences we actually replaced, rather
        // than endpoint candidate groups. A group can represent several
        // stored target edges after a previous heuristic resolution.
        let rebound = deleted.len();
        if !deleted.is_empty() {
            self.store.replace_edge_occurrences(&deleted, &inserted)?;
        }

        Ok(rebound)
    }

    // -----------------------------------------------------------------------
    // File hash helpers (incremental indexing)
    // -----------------------------------------------------------------------
}

// ---------------------------------------------------------------------------
// File collection (using the `ignore` crate for gitignore awareness)
// ---------------------------------------------------------------------------

fn resolve_target_id(
    name: &str,
    source_file: &str,
    node_index: &HashMap<String, Vec<&CodeNode>>,
) -> String {
    let Some(candidates) = node_index.get(name) else {
        return format!("unresolved:{name}");
    };
    let target = candidates
        .iter()
        .find(|node| node.file_path == source_file)
        .or_else(|| {
            (candidates.len() == 1)
                .then(|| candidates.first())
                .flatten()
        })
        .or_else(|| candidates.iter().find(|node| node.exported == Some(true)))
        .or_else(|| candidates.iter().find(|node| node.file_path != source_file))
        .or_else(|| candidates.first());
    target
        .map(|node| node.id.clone())
        .unwrap_or_else(|| format!("unresolved:{name}"))
}

fn is_endpoint_candidate(edge: &CodeEdge) -> bool {
    edge.metadata
        .as_ref()
        .and_then(|metadata| metadata.get("relation"))
        .is_some_and(|relation| relation == "endpoint_handler_candidate")
}

fn candidate_group_key(edge: &CodeEdge, target_name: &str) -> String {
    // Do not merge two receiver calls or a bare and a member call on one line.
    let position = edge
        .metadata
        .as_ref()
        .and_then(|m| m.get("call_position"))
        .map(String::as_str)
        .unwrap_or("");
    format!(
        "{}\0{}\0{}\0{}\0{}\0{}",
        edge.source,
        edge.kind.as_str(),
        edge.file_path,
        edge.line,
        target_name,
        position
    )
}

struct CandidateSet<'a> {
    targets: Vec<&'a CodeNode>,
    resolution: Option<&'static str>,
    candidate_count: usize,
}

/// Preserve an uncertain call site when no compatible target currently exists.
/// The unresolved target keeps it out of confirmed traversals while the
/// metadata allows a later incremental refresh to rebind the source spelling.
fn unresolved_candidate_edge(
    template: &CodeEdge,
    target_name: &str,
    candidate_count: usize,
    resolution: Option<&'static str>,
) -> CodeEdge {
    let mut unresolved = template.clone();
    unresolved.target = format!("unresolved:{target_name}");
    clear_candidate_metadata(&mut unresolved);
    if let Some(resolution) = resolution {
        let metadata = unresolved.metadata.get_or_insert_with(HashMap::new);
        metadata.insert("confidence".to_string(), "heuristic".to_string());
        metadata.insert("resolution".to_string(), resolution.to_string());
        metadata.insert("candidate_count".to_string(), candidate_count.to_string());
    }
    unresolved
}

fn clear_candidate_metadata(edge: &mut CodeEdge) {
    if let Some(metadata) = edge.metadata.as_mut() {
        for key in [
            "confidence",
            "resolution",
            "candidate_count",
            "candidates_truncated",
        ] {
            metadata.remove(key);
        }
    }
    if edge.metadata.as_ref().is_some_and(HashMap::is_empty) {
        edge.metadata = None;
    }
}

/// Materialize a bounded candidate set as relationship occurrences while
/// retaining the uncertainty label on every emitted edge.
fn materialize_candidate_edges(template: &CodeEdge, candidates: CandidateSet<'_>) -> Vec<CodeEdge> {
    let truncated = candidates.candidate_count > MAX_AMBIGUOUS_CALL_TARGETS;
    candidates
        .targets
        .into_iter()
        .take(MAX_AMBIGUOUS_CALL_TARGETS)
        .map(|target| {
            let mut resolved = template.clone();
            resolved.target = target.id.clone();
            clear_candidate_metadata(&mut resolved);
            if let Some(resolution) = candidates.resolution {
                let metadata = resolved.metadata.get_or_insert_with(HashMap::new);
                metadata.insert("confidence".to_string(), "heuristic".to_string());
                metadata.insert("resolution".to_string(), resolution.to_string());
                metadata.insert(
                    "candidate_count".to_string(),
                    candidates.candidate_count.to_string(),
                );
                if truncated {
                    metadata.insert("candidates_truncated".to_string(), "true".to_string());
                }
            }
            resolved
        })
        .collect()
}

/// Resolve ambiguous calls directly against the complete in-memory node index
/// for files being parsed in this pass. This avoids a full-database rebinding
/// scan on cold indexes; unchanged callers are repaired by the incremental
/// rebinding path after later source changes.
fn resolve_initial_call_candidates(
    edges: Vec<CodeEdge>,
    node_index: &HashMap<String, Vec<&CodeNode>>,
) -> Vec<CodeEdge> {
    let mut resolved = Vec::with_capacity(edges.len());
    for edge in edges {
        if edge.kind != EdgeKind::Calls {
            resolved.push(edge);
            continue;
        }
        let Some(target_name) = edge.target_name.as_deref() else {
            resolved.push(edge);
            continue;
        };
        let candidates = call_candidates(&edge, target_name, node_index);
        if candidates.targets.is_empty() {
            resolved.push(unresolved_candidate_edge(
                &edge,
                target_name,
                candidates.candidate_count,
                candidates.resolution,
            ));
        } else if candidates.resolution.is_none() {
            resolved.push(edge);
        } else {
            resolved.extend(materialize_candidate_edges(&edge, candidates));
        }
    }
    resolved
}

fn callable_candidates<'a>(
    edge: &CodeEdge,
    target_name: &str,
    node_index: &HashMap<String, Vec<&'a CodeNode>>,
) -> Vec<&'a CodeNode> {
    let is_constructor = edge
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("constructor"))
        .is_some_and(|value| value == "true");
    let mut candidates = node_index
        .get(target_name)
        .into_iter()
        .flatten()
        .copied()
        .filter(|node| {
            if is_constructor {
                matches!(node.kind, NodeKind::Class | NodeKind::Struct)
            } else {
                matches!(node.kind, NodeKind::Function | NodeKind::Method)
            }
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| {
        (&left.file_path, left.start_line, &left.id).cmp(&(
            &right.file_path,
            right.start_line,
            &right.id,
        ))
    });
    candidates
}

/// Return candidates for one call site and label uncertainty explicitly. A
/// unique same-file callable is static for a direct identifier call. Receiver
/// dispatch has no type binding in this index, so even one same-named method
/// remains a heuristic candidate. Plain duplicate-name calls retain one
/// deterministic heuristic representative so a large C/C++ overload set
/// cannot multiply the stored graph at every call site.
fn call_candidates<'a>(
    edge: &CodeEdge,
    target_name: &str,
    node_index: &HashMap<String, Vec<&'a CodeNode>>,
) -> CandidateSet<'a> {
    let candidates = callable_candidates(edge, target_name, node_index);
    let is_member_call = edge
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("call_form"))
        .is_some_and(|form| form == "member");
    // A member call has a receiver, but this index has no type binding for
    // that receiver. Preserve the candidate evidence and keep it out of
    // confirmed static paths, even when only one method currently has that
    // name.
    if is_member_call {
        let candidate_count = candidates.len();
        return CandidateSet {
            targets: candidates,
            resolution: Some(if candidate_count > 1 {
                "polymorphic"
            } else {
                "unresolved_receiver"
            }),
            candidate_count,
        };
    }
    // A Python class attribute does not enter the module's lexical
    // namespace. A bare copy(x), for example, may be a library import.
    // Keep the spelling for rebinding instead of inventing a method edge.
    if edge.file_path.ends_with(".py")
        && (candidates.iter().all(|n| n.kind == NodeKind::Method)
            || (candidates
                .iter()
                .any(|n| n.file_path == edge.file_path && n.kind == NodeKind::Method)
                && !candidates
                    .iter()
                    .any(|n| n.file_path == edge.file_path && n.kind == NodeKind::Function)))
    {
        return CandidateSet {
            targets: Vec::new(),
            resolution: None,
            candidate_count: 0,
        };
    }
    let same_file = candidates
        .iter()
        .copied()
        .filter(|candidate| candidate.file_path == edge.file_path)
        .collect::<Vec<_>>();
    if same_file.len() == 1 {
        return CandidateSet {
            candidate_count: same_file.len(),
            targets: same_file,
            resolution: None,
        };
    }
    if candidates.len() <= 1 {
        return CandidateSet {
            candidate_count: candidates.len(),
            targets: candidates,
            resolution: None,
        };
    }

    let candidate_count = candidates.len();
    CandidateSet {
        targets: candidates.into_iter().take(1).collect(),
        resolution: Some("ambiguous_name"),
        candidate_count,
    }
}

/// Directories that are always skipped, regardless of `.gitignore`.
const ALWAYS_SKIP_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    ".codefacts",
    "vendor",
    "third_party",
    "__pycache__",
    ".venv",
    "venv",
    "target",
    "build",
    "dist",
    ".next",
    ".nuxt",
    ".output",
    ".cache",
];

/// Collect all supported source files under `root`, respecting `.gitignore`.
fn collect_files(root: &Path) -> Result<Vec<PathBuf>> {
    let walker = WalkBuilder::new(root)
        .standard_filters(true) // respects .gitignore, .ignore, hidden files
        .filter_entry(|entry| {
            // Skip well-known dependency/output directories unconditionally.
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                if let Some(name) = entry.file_name().to_str() {
                    return !ALWAYS_SKIP_DIRS.contains(&name);
                }
            }
            true
        })
        .build();

    let mut files = Vec::new();
    for entry in walker {
        let entry = entry.map_err(|error| {
            CodeFactsError::Other(format!("Failed to discover source files: {error}"))
        })?;
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.path();
        if CodeParser::is_supported(&path.to_string_lossy()) {
            files.push(path.to_path_buf());
        }
    }
    Ok(files)
}

// ---------------------------------------------------------------------------
// Node index builder
// ---------------------------------------------------------------------------

/// Build a lookup from symbol name -> all CodeNodes with that name.
fn build_node_index<'a>(nodes: &[&'a CodeNode]) -> HashMap<String, Vec<&'a CodeNode>> {
    let mut index: HashMap<String, Vec<&CodeNode>> = HashMap::new();
    for &node in nodes {
        index.entry(node.name.clone()).or_default().push(node);
    }
    index
}

// ---------------------------------------------------------------------------
// SHA-256 hashing
// ---------------------------------------------------------------------------

fn sha256_hex(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    hex::encode(hasher.finalize())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::schema::initialize_database;
    use crate::types::EdgeKind;
    use std::fs;

    #[test]
    fn refresh_progress_counts_normal_early_returns_and_reprocessing_once() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        pool.install(|| {
            let paths: Vec<_> = (0..8)
                .map(|i| Path::new(".").join(format!("{i}.rs")))
                .collect();
            profile_refresh_pass1(true, &paths, Path::new("."), Instant::now(), |progress| {
                let progress = progress.unwrap();
                let results: Vec<_> = (0..8)
                    .into_par_iter()
                    .filter_map(|index| {
                        let file = RefreshFile::enter(Some(progress), index);
                        file.phase(RefreshPhase::Read);
                        if index % 2 == 0 {
                            return None;
                        }
                        file.reprocess();
                        file.phase(RefreshPhase::Extract);
                        Some(index)
                    })
                    .collect();
                assert_eq!(results.len(), 4);
                let workers: Vec<_> = progress
                    .slots
                    .iter()
                    .map(|slot| *slot.lock().unwrap())
                    .collect();
                assert_eq!(
                    workers.iter().map(|worker| worker.completed).sum::<usize>(),
                    8
                );
                assert_eq!(
                    workers
                        .iter()
                        .map(|worker| worker.reprocess_started)
                        .sum::<usize>(),
                    4
                );
                assert!(workers.iter().all(|worker| worker.active.is_none()));
                assert_eq!(progress.untracked_files.load(Ordering::Relaxed), 0);
            });
        });
    }

    #[test]
    fn refresh_file_unwind_is_not_normal_completion() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        pool.install(|| {
            let progress = RefreshProgress {
                slots: vec![Mutex::new(RefreshWorker::default())],
                untracked_files: AtomicUsize::new(0),
            };
            let result = std::panic::catch_unwind(|| {
                let _file = RefreshFile::enter(Some(&progress), 0);
                panic!("simulated file panic");
            });
            assert!(result.is_err());
            let worker = progress.slots[0].lock().unwrap();
            assert_eq!(worker.completed, 0);
            assert!(worker.active.is_some());
        });
    }

    #[test]
    fn refresh_monitor_wakes_and_joins_on_normal_return_and_unwind() {
        for unwind in [false, true] {
            let joined = std::sync::atomic::AtomicBool::new(false);
            let progress = RefreshProgress {
                slots: vec![],
                untracked_files: AtomicUsize::new(0),
            };
            let result = std::panic::catch_unwind(|| {
                thread::scope(|scope| {
                    let (stop, receiver) = mpsc::channel();
                    let joined = &joined;
                    let monitor = RefreshMonitor {
                        stop: Some(stop),
                        thread: Some(scope.spawn(move || {
                            receiver.recv().unwrap();
                            joined.store(true, Ordering::SeqCst);
                        })),
                        progress: &progress,
                        paths: &[],
                        root: Path::new("."),
                        start: Instant::now(),
                    };
                    if unwind {
                        panic!("simulated collect panic");
                    }
                    drop(monitor);
                    assert!(joined.load(Ordering::SeqCst));
                })
            });
            assert_eq!(result.is_err(), unwind);
            assert!(joined.load(Ordering::SeqCst));
        }
    }

    fn setup_test_project() -> (tempfile::TempDir, GraphStore) {
        let tmp = tempfile::tempdir().unwrap();

        // Create a simple TypeScript file
        let ts_file = tmp.path().join("hello.ts");
        fs::write(
            &ts_file,
            r#"
export function greet(name: string): string {
    return `Hello, ${name}!`;
}

export class Greeter {
    greet(name: string): string {
        return greet(name);
    }
}
"#,
        )
        .unwrap();

        // Create a Python file
        let py_file = tmp.path().join("util.py");
        fs::write(
            &py_file,
            r#"
def helper():
    return 42

class Calculator:
    def add(self, a, b):
        return a + b
"#,
        )
        .unwrap();

        // Create a file that should be ignored
        let txt_file = tmp.path().join("readme.txt");
        fs::write(&txt_file, "This should be ignored").unwrap();

        let conn = initialize_database(":memory:").unwrap();
        let store = GraphStore::from_connection(conn);

        (tmp, store)
    }

    #[test]
    fn sha256_produces_hex_string() {
        let hash = sha256_hex("hello world");
        assert_eq!(hash.len(), 64); // SHA-256 = 32 bytes = 64 hex chars
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn collect_files_finds_supported_files() {
        let (tmp, _store) = setup_test_project();
        let files = collect_files(tmp.path()).unwrap();

        let names: Vec<String> = files
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();

        assert!(names.contains(&"hello.ts".to_string()));
        assert!(names.contains(&"util.py".to_string()));
        assert!(!names.contains(&"readme.txt".to_string()));
    }

    #[test]
    fn index_directory_full_pipeline() {
        let (tmp, store) = setup_test_project();
        let pipeline = IndexingPipeline::new(&store);

        let result = pipeline
            .index_directory(&IndexOptions {
                root_dir: tmp.path().to_path_buf(),
                incremental: false,
            })
            .unwrap();

        assert_eq!(result.files_indexed, 2);
        assert!(result.nodes_created > 0, "should have extracted nodes");
        // edges_created is usize, always >= 0; just verify pipeline completed

        // Verify data persisted in store
        let stats = store.get_stats().unwrap();
        assert_eq!(stats.nodes, result.nodes_created);
        assert_eq!(stats.files, 2);
    }

    #[test]
    fn incremental_indexing_skips_unchanged_files() {
        let (tmp, store) = setup_test_project();
        let pipeline = IndexingPipeline::new(&store);

        // First full index
        let r1 = pipeline
            .index_directory(&IndexOptions {
                root_dir: tmp.path().to_path_buf(),
                incremental: true,
            })
            .unwrap();
        assert_eq!(r1.files_indexed, 2);
        let generation = store.generation().unwrap();
        let hashes = store.get_file_hashes().unwrap();
        let nodes = serde_json::to_value(store.get_all_nodes().unwrap()).unwrap();
        let edges = serde_json::to_value(store.get_all_edges().unwrap()).unwrap();

        // Second index — nothing changed, everything skipped
        let r2 = pipeline
            .index_directory(&IndexOptions {
                root_dir: tmp.path().to_path_buf(),
                incremental: true,
            })
            .unwrap();
        assert_eq!(r2.files_indexed, 0);
        assert_eq!(r2.files_skipped, 2);
        assert_eq!(r2.files_unchanged, 2);
        assert_eq!(r2.files_failed, 0);
        assert_eq!(r2.nodes_created, 0);
        assert_eq!(r2.edges_created, 0);
        assert_eq!(r2.relationships_rebound, 0);
        assert_eq!(store.generation().unwrap(), generation);
        assert_eq!(store.get_file_hashes().unwrap(), hashes);
        assert_eq!(
            serde_json::to_value(store.get_all_nodes().unwrap()).unwrap(),
            nodes
        );
        assert_eq!(
            serde_json::to_value(store.get_all_edges().unwrap()).unwrap(),
            edges
        );
    }

    #[test]
    fn python_identifier_call_does_not_bind_to_an_instance_method() {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("client.py"),
            "from model import copy
def run(x):
    copy(x)
    x.copy()
",
        )
        .unwrap();
        let target = root.path().join("model.py");
        let store = GraphStore::from_connection(initialize_database(":memory:").unwrap());
        let pipeline = IndexingPipeline::new(&store);
        let options = IndexOptions {
            root_dir: root.path().to_path_buf(),
            incremental: true,
        };
        for source in [
            "class Item:
    def copy(self): pass
",
            "def copy(x): pass
",
            "class Item:
    def copy(self): pass
",
        ] {
            fs::write(&target, source).unwrap();
            pipeline.index_directory(&options).unwrap();
            let calls = store.get_all_edges().unwrap();
            let at = |line| {
                calls
                    .iter()
                    .find(|e| e.kind == EdgeKind::Calls && e.line == line)
                    .unwrap()
            };
            if source.starts_with("class") {
                assert_eq!(at(3).target, "unresolved:copy");
                assert!(at(4).target.starts_with("method:"));
                assert_eq!(at(4).metadata.as_ref().unwrap()["confidence"], "heuristic");
            } else {
                assert!(at(3).target.starts_with("function:"));
            }
        }
    }

    #[test]
    fn candidate_rebinding_preserves_unchanged_occurrences_and_updates_targets() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("caller.go"),
            "package main\nfunc run() {\n x.Send()\n x.Send()\n}\n",
        )
        .unwrap();
        let target = "package main\ntype A struct{}\nfunc (a A) Send() {}\n";
        fs::write(tmp.path().join("target.go"), target).unwrap();
        let store = GraphStore::from_connection(initialize_database(":memory:").unwrap());
        let pipeline = IndexingPipeline::new(&store);
        let options = IndexOptions {
            root_dir: tmp.path().to_path_buf(),
            incremental: true,
        };
        pipeline.index_directory(&options).unwrap();
        let before = serde_json::to_value(store.get_all_edges().unwrap()).unwrap();
        assert_eq!(
            store
                .get_all_edges()
                .unwrap()
                .iter()
                .filter(|edge| edge.kind == EdgeKind::Calls)
                .count(),
            2
        );
        let hashes = store.get_file_hashes().unwrap();
        let generation = store.generation().unwrap();

        fs::write(
            tmp.path().join("target.go"),
            format!("{target}// comment\n"),
        )
        .unwrap();
        let unchanged = pipeline.index_directory(&options).unwrap();
        assert_eq!(unchanged.files_indexed, 1);
        assert_eq!(unchanged.relationships_rebound, 0);
        assert_ne!(hashes, store.get_file_hashes().unwrap());
        assert_eq!(store.generation().unwrap(), generation + 1);
        assert_eq!(
            before,
            serde_json::to_value(store.get_all_edges().unwrap()).unwrap()
        );

        fs::write(
            tmp.path().join("second.go"),
            "package main\ntype B struct{}\nfunc (b B) Send() {}\n",
        )
        .unwrap();
        let added = pipeline.index_directory(&options).unwrap();
        assert_eq!(added.relationships_rebound, 2);
        let edges = store
            .get_all_edges()
            .unwrap()
            .into_iter()
            .filter(|edge| edge.kind == EdgeKind::Calls)
            .collect::<Vec<_>>();
        assert_eq!(edges.len(), 4);
        assert_eq!(
            edges
                .iter()
                .map(|edge| edge.line)
                .collect::<HashSet<_>>()
                .len(),
            2
        );
        assert!(edges
            .iter()
            .all(|edge| edge.metadata.as_ref().unwrap()["candidate_count"] == "2"));

        fs::remove_file(tmp.path().join("second.go")).unwrap();
        assert_eq!(
            pipeline
                .index_directory(&options)
                .unwrap()
                .relationships_rebound,
            4
        );
        assert_eq!(
            before,
            serde_json::to_value(store.get_all_edges().unwrap()).unwrap()
        );

        fs::write(
            tmp.path().join("caller.go"),
            "package main\nfunc run() {\n x.Send()\n x.Send()\n x.Send()\n}\n",
        )
        .unwrap();
        pipeline.index_directory(&options).unwrap();
        let edges = store
            .get_all_edges()
            .unwrap()
            .into_iter()
            .filter(|edge| edge.kind == EdgeKind::Calls)
            .collect::<Vec<_>>();
        assert_eq!(edges.len(), 3);
        assert!(edges.iter().all(|edge| {
            store.get_node(&edge.target).unwrap().unwrap().file_path == "target.go"
        }));
    }

    #[test]
    fn candidate_rebinding_updates_metadata_when_truncated_targets_stay_the_same() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("caller.go"),
            "package main\nfunc run() {\n x.Send()\n}\n",
        )
        .unwrap();
        for i in 0..=MAX_AMBIGUOUS_CALL_TARGETS {
            fs::write(
                tmp.path().join(format!("target{i:03}.go")),
                format!("package main\ntype T{i} struct{{}}\nfunc (t T{i}) Send() {{}}\n"),
            )
            .unwrap();
        }
        let store = GraphStore::from_connection(initialize_database(":memory:").unwrap());
        let pipeline = IndexingPipeline::new(&store);
        let options = IndexOptions {
            root_dir: tmp.path().to_path_buf(),
            incremental: true,
        };
        pipeline.index_directory(&options).unwrap();
        let before = store
            .get_all_edges()
            .unwrap()
            .into_iter()
            .filter(|edge| edge.kind == EdgeKind::Calls)
            .collect::<Vec<_>>();
        assert_eq!(before.len(), MAX_AMBIGUOUS_CALL_TARGETS);
        fs::write(
            tmp.path().join("zz_added.go"),
            "package main\ntype Last struct{}\nfunc (t Last) Send() {}\n",
        )
        .unwrap();
        let result = pipeline.index_directory(&options).unwrap();
        assert_eq!(result.relationships_rebound, MAX_AMBIGUOUS_CALL_TARGETS);
        let after = store
            .get_all_edges()
            .unwrap()
            .into_iter()
            .filter(|edge| edge.kind == EdgeKind::Calls)
            .collect::<Vec<_>>();
        assert_eq!(
            before.iter().map(|e| &e.target).collect::<Vec<_>>(),
            after.iter().map(|e| &e.target).collect::<Vec<_>>()
        );
        assert!(after.iter().all(|edge| {
            let metadata = edge.metadata.as_ref().unwrap();
            metadata["candidate_count"] == (MAX_AMBIGUOUS_CALL_TARGETS + 2).to_string()
                && metadata["candidates_truncated"] == "true"
                && metadata["confidence"] == "heuristic"
        }));
    }

    #[test]
    fn incremental_refresh_detects_same_size_source_edit_with_restored_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("target.ts");
        let original = "export function before() { return 1; }\n";
        let modified = "export function afterX() { return 2; }\n";
        assert_eq!(original.len(), modified.len());
        fs::write(&path, original).unwrap();
        let store = GraphStore::from_connection(initialize_database(":memory:").unwrap());
        let pipeline = IndexingPipeline::new(&store);
        let options = IndexOptions {
            root_dir: tmp.path().to_path_buf(),
            incremental: true,
        };
        pipeline.index_directory(&options).unwrap();
        let generation = store.generation().unwrap();
        let hash = store.get_file_hash("target.ts").unwrap();
        let modified_time = fs::metadata(&path).unwrap().modified().unwrap();

        fs::write(&path, modified).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(modified_time))
            .unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().modified().unwrap(),
            modified_time
        );
        let result = pipeline.index_directory(&options).unwrap();
        assert_eq!(result.files_indexed, 1);
        assert_eq!(result.files_unchanged, 0);
        assert!(store.generation().unwrap() > generation);
        assert_ne!(store.get_file_hash("target.ts").unwrap(), hash);
        let nodes = store.get_nodes_by_file("target.ts").unwrap();
        assert!(nodes.iter().any(|node| node.name == "afterX"));
        assert!(!nodes.iter().any(|node| node.name == "before"));
    }

    #[test]
    fn empty_required_full_reindex_completes_before_incremental_no_change_exit() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = initialize_database(":memory:").unwrap();
        conn.execute(
            "UPDATE index_metadata SET value = '1' WHERE key = 'full_reindex_required'",
            [],
        )
        .unwrap();
        let store = GraphStore::from_connection(conn);
        let generation = store.generation().unwrap();
        let pipeline = IndexingPipeline::new(&store);
        assert!(store.full_reindex_required().unwrap());

        let result = pipeline
            .index_directory(&IndexOptions {
                root_dir: tmp.path().to_path_buf(),
                incremental: true,
            })
            .unwrap();
        assert_eq!(result.files_indexed, 0);
        assert!(!store.full_reindex_required().unwrap());
        assert_eq!(store.generation().unwrap(), generation);
    }

    #[test]
    fn incremental_reindexes_modified_file() {
        let (tmp, store) = setup_test_project();
        let pipeline = IndexingPipeline::new(&store);

        // First full index
        pipeline
            .index_directory(&IndexOptions {
                root_dir: tmp.path().to_path_buf(),
                incremental: true,
            })
            .unwrap();

        // Modify one file
        let ts_file = tmp.path().join("hello.ts");
        fs::write(
            &ts_file,
            r#"
export function greetV2(name: string): string {
    return `Hey, ${name}!`;
}
"#,
        )
        .unwrap();

        // Only the changed file is reparsed; affected callers and derived
        // imports are rebound from persisted facts.
        let r2 = pipeline
            .index_directory(&IndexOptions {
                root_dir: tmp.path().to_path_buf(),
                incremental: true,
            })
            .unwrap();
        assert_eq!(r2.files_indexed, 1);
        assert_eq!(r2.files_skipped, 1);
        assert_eq!(r2.files_unchanged, 1);
        assert_eq!(r2.files_failed, 0);
    }

    #[test]
    fn refresh_transaction_rolls_back_replacement_deletion_hashes_and_generation() {
        let source = tempfile::tempdir().unwrap();
        fs::write(
            source.path().join("keep.ts"),
            "export function original(): string { return removed(); }\n",
        )
        .unwrap();
        fs::write(
            source.path().join("remove.ts"),
            "export function removed(): string { return 'old'; }\n",
        )
        .unwrap();

        let database_dir = tempfile::tempdir().unwrap();
        let database_path = database_dir.path().join("facts.sqlite");
        let store = GraphStore::new(database_path.to_str().unwrap()).unwrap();
        let pipeline = IndexingPipeline::new(&store);
        pipeline
            .index_directory(&IndexOptions {
                root_dir: source.path().to_path_buf(),
                incremental: true,
            })
            .unwrap();

        let generation = store.generation().unwrap();
        let keep_hash = store.get_file_hash("keep.ts").unwrap();
        let remove_hash = store.get_file_hash("remove.ts").unwrap();
        let stats = store.get_stats().unwrap();

        fs::write(
            source.path().join("keep.ts"),
            "export function changed(): string { return 'new'; }\n",
        )
        .unwrap();
        fs::remove_file(source.path().join("remove.ts")).unwrap();

        let trigger_connection = rusqlite::Connection::open(&database_path).unwrap();
        trigger_connection
            .execute_batch(
                "CREATE TRIGGER fail_generation_update
                 BEFORE UPDATE OF value ON index_metadata
                 WHEN OLD.key = 'generation'
                 BEGIN
                   SELECT RAISE(ABORT, 'injected generation failure');
                 END;",
            )
            .unwrap();
        drop(trigger_connection);

        let error = pipeline
            .index_directory(&IndexOptions {
                root_dir: source.path().to_path_buf(),
                incremental: true,
            })
            .expect_err("generation failure must abort the refresh");
        assert!(error.to_string().contains("injected generation failure"));

        assert_eq!(store.generation().unwrap(), generation);
        assert_eq!(store.get_file_hash("keep.ts").unwrap(), keep_hash);
        assert_eq!(store.get_file_hash("remove.ts").unwrap(), remove_hash);
        assert_eq!(store.get_stats().unwrap().nodes, stats.nodes);
        assert_eq!(store.get_stats().unwrap().edges, stats.edges);
        assert!(store
            .get_nodes_by_file("keep.ts")
            .unwrap()
            .iter()
            .any(|node| node.name == "original"));
        assert!(!store
            .get_nodes_by_file("keep.ts")
            .unwrap()
            .iter()
            .any(|node| node.name == "changed"));
        assert!(store
            .get_nodes_by_file("remove.ts")
            .unwrap()
            .iter()
            .any(|node| node.name == "removed"));
    }

    #[test]
    fn index_directory_reports_oversized_and_unreadable_files() {
        let (tmp, store) = setup_test_project();
        fs::write(
            tmp.path().join("large.ts"),
            "x".repeat((MAX_FILE_SIZE + 1) as usize),
        )
        .unwrap();
        fs::write(tmp.path().join("invalid-utf8.ts"), [0xff, 0xfe, 0xfd]).unwrap();

        let result = IndexingPipeline::new(&store)
            .index_directory(&IndexOptions {
                root_dir: tmp.path().to_path_buf(),
                incremental: false,
            })
            .unwrap();

        assert_eq!(result.files_indexed, 2);
        assert_eq!(result.files_too_large, 1);
        assert_eq!(result.files_unreadable, 1);
        assert_eq!(result.files_failed, 1);
        assert_eq!(
            result.files_skipped,
            result.files_too_large + result.files_unreadable
        );
    }

    #[test]
    fn source_gap_retains_prior_snapshot_and_recovers_when_source_is_valid_again() {
        let (tmp, store) = setup_test_project();
        let pipeline = IndexingPipeline::new(&store);
        pipeline
            .index_directory(&IndexOptions {
                root_dir: tmp.path().to_path_buf(),
                incremental: true,
            })
            .unwrap();

        let generation = store.generation().unwrap();
        let prior_hash = store.get_file_hash("hello.ts").unwrap();

        fs::write(tmp.path().join("hello.ts"), [0xff, 0xfe, 0xfd]).unwrap();
        let unreadable = pipeline
            .index_directory(&IndexOptions {
                root_dir: tmp.path().to_path_buf(),
                incremental: true,
            })
            .unwrap();
        assert_eq!(unreadable.files_unreadable, 1);
        assert_eq!(unreadable.files_failed, 1);
        assert_eq!(store.generation().unwrap(), generation);
        assert_eq!(store.get_file_hash("hello.ts").unwrap(), prior_hash);
        assert!(store
            .get_nodes_by_file("hello.ts")
            .unwrap()
            .iter()
            .any(|node| node.name == "greet"));

        fs::write(
            tmp.path().join("hello.ts"),
            "x".repeat((MAX_FILE_SIZE + 1) as usize),
        )
        .unwrap();
        let oversized = pipeline
            .index_directory(&IndexOptions {
                root_dir: tmp.path().to_path_buf(),
                incremental: true,
            })
            .unwrap();
        assert_eq!(oversized.files_too_large, 1);
        assert_eq!(oversized.files_failed, 0);
        assert_eq!(store.generation().unwrap(), generation);
        assert_eq!(store.get_file_hash("hello.ts").unwrap(), prior_hash);

        fs::write(
            tmp.path().join("hello.ts"),
            "export function recovered(): string { return 'fresh'; }\n",
        )
        .unwrap();
        let recovered = pipeline
            .index_directory(&IndexOptions {
                root_dir: tmp.path().to_path_buf(),
                incremental: true,
            })
            .unwrap();
        assert_eq!(recovered.files_indexed, 1);
        assert_eq!(recovered.files_failed, 0);
        assert_eq!(recovered.files_too_large, 0);
        assert!(store.generation().unwrap() > generation);
        assert_ne!(store.get_file_hash("hello.ts").unwrap(), prior_hash);
        let nodes = store.get_nodes_by_file("hello.ts").unwrap();
        assert!(nodes.iter().any(|node| node.name == "recovered"));
        assert!(!nodes.iter().any(|node| node.name == "greet"));
    }

    #[test]
    fn cross_file_import_resolution() {
        let tmp = tempfile::tempdir().unwrap();

        // Create src/ directory
        fs::create_dir_all(tmp.path().join("src")).unwrap();

        // utils.ts — exports functions
        fs::write(
            tmp.path().join("src/utils.ts"),
            r#"
export function validate(input: string): boolean {
    return input.length > 0;
}

export function sanitize(input: string): string {
    return input.trim();
}

function internal(): void {}
"#,
        )
        .unwrap();

        // main.ts — imports from utils
        fs::write(
            tmp.path().join("src/main.ts"),
            r#"
import { validate, sanitize } from './utils';

function processInput(input: string): string {
    if (validate(input)) {
        return sanitize(input);
    }
    return '';
}
"#,
        )
        .unwrap();

        let conn = initialize_database(":memory:").unwrap();
        let store = GraphStore::from_connection(conn);
        let pipeline = IndexingPipeline::new(&store);

        let result = pipeline
            .index_directory(&IndexOptions {
                root_dir: tmp.path().to_path_buf(),
                incremental: false,
            })
            .unwrap();

        assert_eq!(result.files_indexed, 2);

        // Check that we have cross-file import edges
        // The import resolution should create edges from file:src/main.ts
        // to the actual validate and sanitize nodes in src/utils.ts
        let all_edges = store.get_all_edges().unwrap();
        let resolved_imports: Vec<_> = all_edges
            .iter()
            .filter(|e| {
                e.kind == EdgeKind::Imports
                    && e.file_path == "src/main.ts"
                    && !e.target.starts_with("module:")
            })
            .collect();

        assert!(
            resolved_imports.len() >= 2,
            "Expected at least 2 resolved import edges (validate, sanitize), got {}. \
             All import edges: {:?}",
            resolved_imports.len(),
            all_edges
                .iter()
                .filter(|e| e.kind == EdgeKind::Imports)
                .map(|e| format!("{} -> {}", e.source, e.target))
                .collect::<Vec<_>>()
        );

        // Verify the resolved edges point to actual nodes (not module: targets)
        for edge in &resolved_imports {
            assert!(
                !edge.target.starts_with("module:"),
                "Resolved edge should not target module: prefix, got: {}",
                edge.target
            );
        }
    }

    #[test]
    fn remove_file_clears_data() {
        let (tmp, store) = setup_test_project();
        let pipeline = IndexingPipeline::new(&store);

        // Index everything
        pipeline
            .index_directory(&IndexOptions {
                root_dir: tmp.path().to_path_buf(),
                incremental: false,
            })
            .unwrap();

        let before = store.get_stats().unwrap();
        assert!(before.nodes > 0);

        // Remove one file
        pipeline.remove_file("hello.ts").unwrap();

        let after = store.get_stats().unwrap();
        assert!(after.nodes < before.nodes);
        assert_eq!(after.files, 1); // only util.py remains
    }
}
