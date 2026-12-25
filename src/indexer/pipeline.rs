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
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use super::python_receiver;
use ignore::WalkBuilder;
use rayon::prelude::*;
use sha2::{Digest, Sha256};

use crate::error::{CodeFactsError, Result};
use crate::graph::store::GraphStore;
use crate::indexer::endpoints::{extract_endpoint_edges, extract_endpoints, EndpointBinding};
use crate::indexer::extractor::Extractor;
use crate::indexer::markdown::extract_markdown;
use crate::indexer::parser::CodeParser;
use crate::resolution::imports::resolve_with_exports;
use crate::types::{CodeEdge, CodeNode, EdgeKind, Language, NodeKind};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Skip files larger than 2 MB (generated files, minified bundles, etc.)
const MAX_FILE_SIZE: u64 = 2 * 1024 * 1024;
// A missing test file invalidates package proofs for every other test.
// Give table-driven Go tests a separate finite allowance.
const GO_TEST_SIZE: u64 = 4 * 1024 * 1024;
/// A dynamic call can have many same-named candidates in a large repository.
/// Preserve a bounded, deterministic candidate set rather than falsely
/// promoting one arbitrary target to a static fact.
pub(crate) const MAX_AMBIGUOUS_CALL_TARGETS: usize = 32;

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
    go: Option<super::go_receiver::Declarations>,
    relative_path: String,
    language: Language,
    content_hash: String,
    nodes: Vec<CodeNode>,
    delegates: Vec<super::delegates::Fact>,
    python: Option<python_receiver::File>,
    typescript: Option<super::ts_receiver::File>,
}

// Once edge extraction finishes only the graph facts must stay alive.
// Dropping per-file syntax before candidate expansion bounds the overlap
// between parse trees and the potentially much larger call-site sets.
struct FileSyntax {
    source: Vec<u8>,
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

// ---------------------------------------------------------------------------
// Pipeline
// ---------------------------------------------------------------------------

// Most incremental passes only hash existing files. Starting a full worker
// pool (and waking every core per request) costs more than the work on a
// small tree. Use at most four workers for that pass, respecting an existing
// Rayon context, explicit thread counts, and the default on cold indexes.
fn small_refresh<T: Send>(small: bool, run: impl FnOnce() -> T + Send) -> T {
    if small && rayon::current_thread_index().is_none() {
        static POOL: std::sync::OnceLock<Option<rayon::ThreadPool>> = std::sync::OnceLock::new();
        let pool = POOL.get_or_init(|| {
            if std::env::var_os("RAYON_NUM_THREADS").is_some()
                || std::env::var_os("RAYON_RS_NUM_CPUS").is_some()
                || std::thread::available_parallelism().ok()?.get() <= 4
            {
                return None;
            }
            rayon::ThreadPoolBuilder::new().num_threads(4).build().ok()
        });
        if let Some(pool) = pool {
            return pool.install(run);
        }
    }
    run()
}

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
        self.index_with_inventory(options, None)
    }

    // File impact needs the names of candidates that were discovered but
    // could not be indexed. A second walk could see a different worktree.
    pub(crate) fn index_with_inventory(
        &self,
        options: &IndexOptions,
        inventory: Option<&mut HashSet<String>>,
    ) -> Result<IndexResult> {
        let start = Instant::now();
        let root = &options.root_dir;
        // Schema migrations can retain old rows only long enough to discover
        // the repository; their relationship evidence is not trustworthy.
        // Force one source pass, then return to the incremental path.
        let start_generation = if options.incremental {
            self.store.incremental_generation()?
        } else {
            None
        };
        let incremental = start_generation.is_some();

        // ---- Collect files ----
        let (file_paths, blockers) = collect_files(root)?;

        let relative: Vec<_> = file_paths
            .iter()
            .map(|path| {
                path.strip_prefix(root)
                    .expect("collect_files returns paths rooted at root")
            })
            .map(|path| path.to_string_lossy().replace('\\', "/"))
            .collect();

        let current_paths: HashSet<_> = relative.iter().cloned().collect();
        if let Some(paths) = inventory {
            paths.extend(current_paths.iter().cloned());
            paths.extend(blockers.iter().cloned());
        }
        // Extensionless CommonJS resolution checks an exact path before
        // adding ".js". Only a competing bare file can change this decision.
        let mut bare = Vec::new();
        // Non-source paths (including symlinks and package directories)
        // can compete with a neighboring TS module. Retain only the stems
        // which can affect a proof in this index generation.
        let mut shadowed = Vec::new();
        for path in blockers {
            let stem = path
                .strip_suffix("/package.json")
                .or_else(|| {
                    [
                        ".d.ts", ".mts", ".cts", ".tsx", ".ts", ".cjs", ".jsx", ".mjs", ".js",
                    ]
                    .iter()
                    .find_map(|s| path.strip_suffix(s))
                })
                .unwrap_or(&path);
            if stem == path && current_paths.contains(&format!("{stem}.js")) {
                bare.push(stem.to_owned());
            }
            for candidate in [Some(stem), stem.strip_suffix("/index")]
                .into_iter()
                .flatten()
            {
                if current_paths.contains(&format!("{candidate}.ts"))
                    || current_paths.contains(&format!("{candidate}.tsx"))
                    || current_paths.contains(&format!("{candidate}/index.ts"))
                    || current_paths.contains(&format!("{candidate}/index.tsx"))
                {
                    shadowed.push(candidate.to_owned());
                }
            }
        }
        bare.sort_unstable();
        shadowed.sort_unstable();
        shadowed.dedup();

        // Pre-fetch all file hashes for incremental checks (before rayon).
        // This avoids touching the non-Sync Connection from parallel threads.
        let stored_hashes = self.store.get_file_hashes()?;
        // Only the root single-module subset can prove a Go import. A
        // manifest edit must also invalidate an otherwise unchanged graph.
        let has_go = current_paths.iter().any(|p| p.ends_with(".go"));
        let go_inputs = std::sync::Mutex::new(if has_go {
            super::go_fields::Inputs::new(root, &current_paths)
        } else {
            Default::default()
        });
        let skip_counts = FileSkipCounts::default();
        // Retained rows on an incremental read failure are not current
        // evidence for a CommonJS key. Mark failures, never cache hits.
        let failed_scripts = std::sync::atomic::AtomicBool::new(false);
        let failed_python = std::sync::atomic::AtomicBool::new(false);
        let missing_nominal = std::sync::atomic::AtomicBool::new(false);
        let failed_rust = std::sync::atomic::AtomicBool::new(false);
        let missing_library = std::sync::atomic::AtomicBool::new(false);

        // ---- Pass 1: parse & extract nodes (parallel via rayon) ----
        // Use one open handle per source and reuse the buffer across
        // unchanged files. Metadata sizes are allocation hints, never a
        // substitute for reading and checking the complete file.
        let small = incremental && !stored_hashes.is_empty() && file_paths.len() <= 256;
        let (parsed, syntax): (Vec<FileParseState>, Vec<FileSyntax>) = small_refresh(small, || {
            file_paths
                .par_iter()
                .zip(relative.into_par_iter())
                .map_init(String::new, |buffer, (abs_path, rel_path)| {
                    let failed = |counter: &AtomicUsize| {
                        counter.fetch_add(1, Ordering::Relaxed);
                        if rel_path.ends_with(".rs") {
                            missing_nominal.store(true, Ordering::Relaxed);
                        }
                        if rel_path == "src/lib.rs" {
                            missing_library.store(true, Ordering::Relaxed);
                        }
                        if rel_path.starts_with("src/") && rel_path.ends_with(".rs")
                            || super::rust_receiver::cargo_source(&rel_path)
                        {
                            failed_rust.store(true, Ordering::Relaxed);
                        }
                        if rel_path.ends_with(".go") {
                            go_inputs.lock().expect("Go input lock").skip(&rel_path);
                        }
                        if rel_path.ends_with(".py") {
                            failed_python.store(true, Ordering::Relaxed);
                        }
                        if super::ts_receiver::tracks_bindings(&rel_path) {
                            failed_scripts.store(true, Ordering::Relaxed);
                        }
                    };
                    let mut lua_bytes = None;
                    let mut read = || -> std::io::Result<Option<bool>> {
                        let mut file = fs::File::open(abs_path)?;
                        let size = file.metadata()?.len();
                        let limit = if rel_path.ends_with("_test.go") {
                            GO_TEST_SIZE
                        } else {
                            MAX_FILE_SIZE
                        };
                        if size > limit {
                            return Ok(Some(false));
                        }
                        // Always hash the entire file before reusing Go package
                        // evidence. Large generated test tables should not require
                        // an allocation proportional to their size on every query.
                        if size > MAX_FILE_SIZE && incremental {
                            if let Some(expected) = stored_hashes.get(&rel_path) {
                                if super::go_data::same_bytes(&mut file, limit, expected)? {
                                    return Ok(None);
                                }
                            }
                        }
                        buffer.clear();
                        buffer.reserve(size as usize + 1);
                        if rel_path.ends_with(".lua") {
                            let mut bytes = std::mem::take(buffer).into_bytes();
                            file.take(limit + 1).read_to_end(&mut bytes)?;
                            if bytes.len() > limit as usize {
                                return Ok(Some(false));
                            }
                            if bytes.contains(&0) {
                                return Err(std::io::ErrorKind::InvalidData.into());
                            }
                            match String::from_utf8(bytes) {
                                Ok(s) => *buffer = s,
                                Err(e) => lua_bytes = Some(e.into_bytes()),
                            }
                            return Ok(Some(true));
                        }
                        file.take(limit + 1).read_to_string(buffer)?;
                        Ok(Some(buffer.len() <= limit as usize))
                    };
                    match read() {
                        Ok(None) => {
                            skip_counts.unchanged.fetch_add(1, Ordering::Relaxed);
                            return None;
                        }
                        Ok(Some(true)) => (),
                        Ok(Some(false)) => {
                            failed(&skip_counts.too_large);
                            return None;
                        }
                        Err(_) => {
                            failed(&skip_counts.unreadable);
                            return None;
                        }
                    }
                    let content_hash =
                        sha256_hex(lua_bytes.as_deref().unwrap_or(buffer.as_bytes()));
                    if incremental && stored_hashes.get(&rel_path) == Some(&content_hash) {
                        skip_counts.unchanged.fetch_add(1, Ordering::Relaxed);
                        return None;
                    }
                    if let Some(bytes) = lua_bytes {
                        let Some(tree) = super::lua_bytes::parse(&bytes) else {
                            failed(&skip_counts.unreadable);
                            return None;
                        };
                        let language = Language::Lua;
                        let Ok(nodes) =
                            Extractor::nodes_from_bytes(&tree, &rel_path, language, &bytes)
                        else {
                            failed(&skip_counts.extract_failed);
                            return None;
                        };
                        return Some((
                            FileParseState {
                                go: None,
                                typescript: None,
                                python: None,
                                delegates: Vec::new(),
                                relative_path: rel_path,
                                language,
                                content_hash,
                                nodes,
                            },
                            FileSyntax {
                                source: bytes,
                                endpoints: Vec::new(),
                                markdown_edges: Vec::new(),
                                tree: Some(tree),
                            },
                        ));
                    }
                    let source_text = std::mem::take(buffer);

                    // Detect language
                    let language = CodeParser::detect_language(&rel_path)
                        .expect("collect_files returns supported source paths");

                    let (mut nodes, endpoints, markdown_edges, tree) = if language
                        == Language::Markdown
                    {
                        let extraction = extract_markdown(&rel_path, &source_text);
                        (extraction.nodes, Vec::new(), extraction.edges, None)
                    } else {
                        // Parse with a thread-local Parser (Parser is NOT Send/Sync)
                        let parser = CodeParser::new();
                        let table = if language == Language::Go && source_text.len() >= 128 * 1024 {
                            super::go_data::skeleton(&source_text)
                        } else {
                            None
                        };
                        if source_text.len() > MAX_FILE_SIZE as usize && table.is_none() {
                            failed(&skip_counts.too_large);
                            return None;
                        }
                        let tree = match parser
                            .parse(table.as_deref().unwrap_or(&source_text), language)
                        {
                            Ok(t) => t,
                            Err(_) => {
                                failed(&skip_counts.parse_failed);
                                return None;
                            }
                        };
                        let nodes = match Extractor::extract_nodes(
                            &tree,
                            &rel_path,
                            language,
                            &source_text,
                        ) {
                            Ok(n) => n,
                            Err(_) => {
                                failed(&skip_counts.extract_failed);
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

                    let delegates = match &tree {
                        Some(tree) if language == Language::JavaScript => {
                            super::delegates::extract(&rel_path, &source_text, tree)
                        }
                        _ => Vec::new(),
                    };
                    let python = tree
                        .as_ref()
                        .filter(|_| rel_path.ends_with(".py"))
                        .map(|tree| python_receiver::File::extract(&rel_path, &source_text, tree));
                    let typescript = tree
                        .as_ref()
                        .filter(|_| super::ts_receiver::tracks_bindings(&rel_path))
                        .map(|tree| {
                            super::ts_receiver::File::extract(&rel_path, &source_text, tree, &nodes)
                        });
                    let go = tree
                        .as_ref()
                        // Keep a navigable syntax tree and file hash even for
                        // sources which never enter a Go package.
                        .filter(|_| {
                            language == Language::Go && !super::go_receiver::ignored_file(&rel_path)
                        })
                        .map(|tree| super::go_receiver::declarations(tree, &source_text));
                    Some((
                        FileParseState {
                            go,
                            typescript,
                            python,
                            delegates,
                            relative_path: rel_path,
                            language,
                            content_hash,
                            nodes,
                        },
                        FileSyntax {
                            source: source_text.into_bytes(),
                            endpoints,
                            markdown_edges,
                            tree,
                        },
                    ))
                })
                .flatten()
                .unzip()
        });

        // Cargo.toml isn't a source node. A package rename can nevertheless
        // break a use in an unchanged test. Recheck on every refresh, and
        // retain only the library name, edition policy and target eligibility.
        let has_rust = current_paths.contains("src/lib.rs")
            && current_paths
                .iter()
                .any(|s| super::rust_receiver::cargo_source(s));
        let rust_package = if has_rust && !failed_rust.load(Ordering::Relaxed) {
            super::rust_receiver::package(root, &current_paths)
        } else {
            None
        };
        let missing_library = missing_library.load(Ordering::Relaxed)
            || current_paths.contains("src/lib.rs") && failed_rust.load(Ordering::Relaxed);
        let rust_package_changed = (has_rust || stored_hashes.contains_key("src/lib.rs"))
            && self.store.rust_package()? != rust_package;
        let rust_root_changed = (current_paths.contains("src/lib.rs")
            || stored_hashes.contains_key("src/lib.rs"))
            && self.store.rust_root_missing()? != missing_library;
        let go_inputs = go_inputs.into_inner().expect("Go input lock");
        let go_inputs_changed = (has_go || stored_hashes.keys().any(|p| p.ends_with(".go")))
            && self.store.go_inputs()? != go_inputs;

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

        // A skipped sibling can veto an otherwise unambiguous module. It
        // has no stored hash, so remember its path across process restarts.
        let mut ts_gaps: Vec<_> =
            if skip_counts.failures() + skip_counts.too_large.load(Ordering::Relaxed) > 0 {
                current_paths
                    .iter()
                    .filter(|path| {
                        super::ts_receiver::tracks_bindings(path)
                            && !reindexed_paths.contains(path.as_str())
                            && (!incremental || !stored_hashes.contains_key(*path))
                    })
                    .collect()
            } else {
                Vec::new()
            };
        ts_gaps.sort_unstable();
        // An unreadable script can hide a Symbol replacement, prototype
        // edit or class override. Only invalidate proofs relying on those
        // facts when at least one such declaration or use exists.
        // Preserve the prior generation for an ordinary source read gap.
        // Only look up old declarations on a failed pass, and disregard
        // any rows that were deleted or replaced in the same refresh.
        let incomplete = failed_scripts.load(Ordering::Relaxed)
            && (parsed.iter().any(|state| {
                state.typescript.as_ref().is_some_and(|f| {
                    f.declarations.common.needs_complete_graph()
                        || f.declarations.has_required()
                        || f.declarations.fields.used
                        || f.declarations.overrides.used
                })
            }) || (incremental
                && stored_hashes
                    .keys()
                    .any(|p| super::ts_receiver::tracks_bindings(p))
                && self.store.ts_declarations()?.iter().any(|(path, d)| {
                    !removed_path_set.contains(path.as_str())
                        && !reindexed_paths.contains(path.as_str())
                        && (d.common.needs_complete_graph()
                            || d.has_required()
                            || d.fields.used
                            || d.overrides.used)
                })));
        let gaps = if !shadowed.is_empty() {
            serde_json::to_string(&(&ts_gaps, &bare, incomplete, &shadowed))?
        } else if bare.is_empty() && !incomplete {
            serde_json::to_string(&ts_gaps)?
        } else {
            serde_json::to_string(&(&ts_gaps, &bare, incomplete))?
        };
        // A failed Python read may hide a class patch. Remember the
        // transition even if the source later returns with its previous hash.
        let (old_ts_gaps, old_python_gap, old_nominal_gap) = self.store.receiver_gaps()?;
        let nominal_gap = missing_nominal.load(Ordering::Relaxed);
        let nominal_gap_changed = old_nominal_gap != nominal_gap;
        let ts_gaps_changed = old_ts_gaps != gaps;
        let python_gap = failed_python.load(Ordering::Relaxed)
            && (parsed.iter().any(|s| {
                s.python
                    .as_ref()
                    .is_some_and(|f| f.declarations.needs_complete_graph())
            }) || incremental
                && self.store.python_declarations()?.iter().any(|(path, d)| {
                    !removed_path_set.contains(path.as_str())
                        && !reindexed_paths.contains(path.as_str())
                        && d.needs_complete_graph()
                }));
        let python_gap_changed = old_python_gap != python_gap;
        // Source hashes have been checked. With no successful replacements or
        // deletions, incremental refresh has no facts or metadata to mutate.
        // Retain skip/failure counts even when the prior snapshot is partial.
        if incremental
            && parsed.is_empty()
            && removed_paths.is_empty()
            && !rust_root_changed
            && !rust_package_changed
            && !go_inputs_changed
            && !ts_gaps_changed
            && !nominal_gap_changed
            && !python_gap_changed
        {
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
        // A changed body can leave the entire binding projection intact.
        // Missing even one path can change resolution of an unedited import.
        let complete_paths = file_paths.len() == current_paths.len()
            && skip_counts.total() == skip_counts.unchanged.load(Ordering::Relaxed);
        let mut reuse_generation = if incremental
            && !parsed.is_empty()
            && !rust_root_changed
            && !rust_package_changed
            && !go_inputs_changed
            && !ts_gaps_changed
            && !nominal_gap_changed
            && !python_gap_changed
            && removed_paths.is_empty()
            && current_paths.len() == stored_hashes.len()
            && complete_paths
            && parsed
                .iter()
                .all(|s| (s.language == Language::Go && s.go.is_some()) || s.typescript.is_some())
            && syntax
                .iter()
                .all(|s| s.tree.as_ref().is_some_and(|t| !t.root_node().has_error()))
        {
            start_generation
        } else {
            None
        };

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

        // Receiver facts live alongside their source hashes. Reload them only
        // on actual changes, including edits outside the calling file.
        let mut go = HashMap::new();
        if has_go {
            if incremental {
                go = self.store.go_declarations()?;
            }
            let mut reconsider = go_inputs_changed;
            for path in &removed_paths {
                reconsider |= go.remove(path).is_some();
            }
            for state in &parsed {
                if let Some(facts) = &state.go {
                    reconsider |= go.get(&state.relative_path) != Some(facts);
                    go.insert(state.relative_path.clone(), facts.clone());
                }
            }
            if incremental && reconsider {
                reuse_generation = None;
                changed_target_names.extend(
                    all_nodes
                        .iter()
                        .filter(|n| {
                            n.language == Language::Go
                                && matches!(n.kind, NodeKind::Function | NodeKind::Method)
                        })
                        .map(|n| n.name.clone()),
                );
            }
        }
        // Consult unedited impls on actual refreshes only. A sibling may
        // supply a second specialization of an inferred associated call.
        let has_rust_files = parsed.iter().any(|file| file.language == Language::Rust)
            || stored_hashes.keys().any(|p| p.ends_with(".rs"));
        let mut nominal = if incremental && has_rust_files {
            self.store.rust_nominals()?
        } else {
            Default::default()
        };
        let mut nominal_changed = false;
        for path in &removed_paths {
            nominal_changed |= nominal.remove(path);
        }
        for (file, source) in parsed.iter().zip(&syntax) {
            if file.language == Language::Rust {
                nominal_changed |= if let Some(tree) = &source.tree {
                    nominal.update(&file.relative_path, tree.root_node(), &source.source)
                } else {
                    nominal.remove(&file.relative_path)
                };
            }
        }
        if incremental
            && (nominal_gap_changed
                || nominal_changed
                || reindexed_paths
                    .iter()
                    .chain(removed_path_set.iter())
                    .any(|p| {
                        p.ends_with("/mod.rs") || p.ends_with("/main.rs") || p.ends_with("/lib.rs")
                    }))
        {
            changed_target_names.extend(
                all_nodes
                    .iter()
                    .filter(|n| n.rust_impl.is_some())
                    .map(|n| n.name.clone()),
            );
        }
        let mut bindings = ReceiverIndex {
            paths: &current_paths,
            nominal,
            nominal_gap,
            go_inputs,
            go: &go,
            packages: super::go_receiver::Packages::build(&go),
            python: Default::default(),
            rust_package,
            rust: Default::default(),
            ts: Default::default(),
        };
        // The Rust crate root declares which external module files participate.
        // Losing the root must revoke bindings even for unchanged consumers.
        let mut exports_changed = false;
        let has_library = current_paths.contains("src/lib.rs");
        if has_library
            || stored_hashes.contains_key("src/lib.rs")
            || current_paths
                .iter()
                .chain(stored_hashes.keys())
                .any(|p| p.starts_with("tests/") && p.ends_with(".rs"))
        {
            if incremental {
                bindings.rust = self.store.rust_library()?;
            }
            for path in &removed_paths {
                exports_changed |= bindings.rust.remove_exports(path);
                exports_changed |= bindings.rust.drop_test_parent(path);
            }
            for (file, source) in parsed.iter().zip(&syntax) {
                let Some(tree) = source
                    .tree
                    .as_ref()
                    .filter(|_| file.language == Language::Rust)
                else {
                    continue;
                };
                let text = std::str::from_utf8(&source.source).expect("Rust source is UTF-8");
                exports_changed |= bindings.rust.index_test_parent(
                    &file.relative_path,
                    tree.root_node(),
                    &source.source,
                );
                if file.relative_path == "src/lib.rs" {
                    bindings.rust.replace_root(tree, text);
                }
                exports_changed |= bindings
                    .rust
                    .update_exports(&file.relative_path, tree, text);
            }
        }
        exports_changed |= bindings.rust.module_alternates(&current_paths);
        // A sibling binary may compile the same source as a different crate.
        // Store the root facts for later refreshes, but suppress crate-relative
        // inference until the ambiguity disappears.
        let inactive_library =
            (!has_library || missing_library || current_paths.contains("src/main.rs"))
                .then(|| std::mem::take(&mut bindings.rust));
        // Changing a parent type or module changes the interpretation of
        // associated calls even when the child impl itself was not edited.
        if incremental
            && (rust_root_changed
                || exports_changed
                || ["src/lib.rs", "src/main.rs"]
                    .into_iter()
                    .any(|p| reindexed_paths.contains(p) || removed_path_set.contains(p)))
        {
            changed_target_names.extend(
                all_nodes
                    .iter()
                    .filter(|n| {
                        n.language == Language::Rust
                            && matches!(n.kind, NodeKind::Function | NodeKind::Method)
                            && n.file_path.starts_with("src/")
                    })
                    .map(|n| n.name.clone()),
            );
        }
        if incremental
            && (rust_package_changed
                || reindexed_paths.contains("src/main.rs")
                || removed_path_set.contains("src/main.rs"))
        {
            changed_target_names.extend(
                all_nodes
                    .iter()
                    .filter(|n| n.language == Language::Rust && n.file_path.starts_with("src/"))
                    .map(|n| n.name.clone()),
            );
        }
        let mut exports = HashMap::new();
        if current_paths
            .iter()
            .any(|p| super::ts_receiver::tracks_bindings(p))
        {
            let ts = &mut bindings.ts;
            if incremental {
                ts.declarations = self.store.ts_declarations()?;
            }
            let mut barrel_changed = false;
            for path in &removed_paths {
                ts.declarations.remove(path);
            }
            for state in &parsed {
                if let Some(facts) = &state.typescript {
                    let old = ts
                        .declarations
                        .insert(state.relative_path.clone(), facts.declarations.clone());
                    // Include every declaration consulted during binding, even
                    // when a body edit leaves the exported symbol IDs unchanged.
                    if old.as_ref() != Some(&facts.declarations) {
                        reuse_generation = None;
                    }
                    // A middle module can change a constructor without
                    // changing any method name in the importer or target.
                    barrel_changed |= old.as_ref().is_some_and(|d| {
                        d.forwarding_changed(&facts.declarations)
                            || d.constructors != facts.declarations.constructors
                            || d.typed != facts.declarations.typed
                            || d.prototype != facts.declarations.prototype
                            || d.common != facts.declarations.common
                            || d.fields != facts.declarations.fields
                            || d.overrides != facts.declarations.overrides
                    }) || old.as_ref().and_then(|d| d.instance.as_ref())
                        != facts.declarations.instance.as_ref()
                        || old.as_ref().and_then(|d| d.keys.as_ref())
                            != facts.declarations.keys.as_ref()
                        || old.is_some_and(|d| d.reexports) != facts.declarations.reexports;
                }
            }
            // Adding even an empty .js sibling changes NodeNext resolution
            // for an unchanged .ts file with the same stem.
            let js_path = |path: &str| {
                [".js", ".mjs", ".jsx", ".cjs", ".ts", ".tsx"]
                    .iter()
                    .any(|ext| path.ends_with(ext))
            };
            let reconsider = incremental
                && (ts_gaps_changed
                    || barrel_changed
                    || removed_paths.iter().any(|p| js_path(p))
                    || parsed.iter().any(|s| {
                        js_path(&s.relative_path) && !stored_hashes.contains_key(&s.relative_path)
                    }));
            if reconsider {
                changed_target_names.extend(
                    all_nodes
                        .iter()
                        .filter(|n| {
                            matches!(
                                n.language,
                                Language::JavaScript | Language::TypeScript | Language::Tsx
                            ) && matches!(n.kind, NodeKind::Function | NodeKind::Method)
                        })
                        .map(|n| n.name.clone()),
                );
            }
            if incremental {
                ts.changed_aliases(&mut changed_target_names);
            }
            // The receiver index deliberately discards modules which have no
            // call bindings. Import dependencies still need their exports.
            for (path, decl) in &mut ts.declarations {
                if !decl.exports.empty() {
                    exports.insert(path.clone(), std::mem::take(&mut decl.exports));
                }
            }
            ts.shadowed_modules.extend(shadowed);
            ts.guard_commonjs(&bare, incomplete);
            ts.guard_fields(incomplete);
            ts.guard_overrides(incomplete);
            ts.exclude_ambiguous_modules(&current_paths, &mut changed_target_names, reconsider);
        }
        let python = &mut bindings.python;
        if current_paths.iter().any(|p| p.ends_with(".py")) {
            let old = if incremental {
                self.store.python_declarations()?
            } else {
                HashMap::new()
            };
            python.own_incomplete = python_gap;
            let mut reconsider = python_gap_changed;
            for (path, d) in &old {
                if removed_path_set.contains(path.as_str()) {
                    reconsider = true;
                } else if !reindexed_paths.contains(path.as_str()) {
                    python.add(path, d);
                }
            }
            for state in &parsed {
                if let Some(facts) = &state.python {
                    if old.get(&state.relative_path) != Some(&facts.declarations) {
                        reconsider = true;
                    }
                    python.add(&state.relative_path, &facts.declarations);
                }
            }
            // An override, monkey patch or ambiguous import path may change
            // binding without modifying a single target declaration.
            if incremental && reconsider {
                changed_target_names.extend(
                    all_nodes
                        .iter()
                        .filter(|n| n.language == Language::Python && n.kind == NodeKind::Method)
                        .map(|n| n.name.clone()),
                );
            }
        }

        // ---- Pass 2: extract edges & persist (parallel edge extraction) ----
        type FileData<'nodes> = (String, Language, String, &'nodes [CodeNode], Vec<CodeEdge>);
        let edge_results: Vec<Result<FileData<'_>>> =
            small_refresh(small && parsed.len() <= 2, || {
                parsed
                    .par_iter()
                    .zip(syntax.into_par_iter())
                    .map(|(state, syntax)| {
                        let mut edges = if state.language == Language::Markdown {
                            syntax.markdown_edges
                        } else {
                            // Pass 1 already parsed this exact source and loaded the
                            // same language query. Reuse that tree so Pass 2 cannot
                            // manufacture a second, divergent source-failure path.
                            let tree = syntax
                                .tree
                                .expect("non-Markdown parse state retains its syntax tree");
                            Extractor::edges_from_bytes(
                                &tree,
                                &state.relative_path,
                                state.language,
                                &syntax.source,
                                &state.nodes,
                                &node_index,
                            )?
                        };
                        drop(syntax.source);
                        // On a full pass every source file is already present in the
                        // in-memory node index. Resolve receiver dispatch here rather
                        // than doing a second SQLite-wide relationship rewrite after
                        // persistence. This keeps cold indexing proportional to the
                        // source pass while still preserving polymorphic candidates.
                        if let Some(file) = &state.python {
                            for edge in &mut edges {
                                file.annotate(edge);
                            }
                        }
                        if let Some(file) = &state.typescript {
                            for edge in &mut edges {
                                file.annotate(edge);
                            }
                        }
                        edges = resolve_initial_call_candidates(edges, &node_index, &bindings);
                        edges.extend(extract_endpoint_edges(&syntax.endpoints, &node_index));

                        Ok((
                            state.relative_path.clone(),
                            state.language,
                            state.content_hash.clone(),
                            state.nodes.as_slice(),
                            edges,
                        ))
                    })
                    .collect()
            });

        // ---- Collect edge results ----
        let file_data: Vec<FileData<'_>> = edge_results.into_iter().collect::<Result<_>>()?;
        drop(node_index);
        drop(all_nodes);

        // ---- Persist to SQLite (sequential — single connection) ----
        // Every mutation, including cleanup and generation metadata, shares
        // one store-owned transaction. Failed parsing above never enters it.
        let bulk = !incremental
            && stored_hashes.is_empty()
            && parsed.iter().map(|f| f.nodes.len()).sum::<usize>() >= 256;
        let (files_indexed, nodes_created, edges_created, relationships_rebound) =
            self.store.with_index_transaction(bulk, |store| {
                for path in &removed_paths {
                    self.remove_file(path)?;
                }
                if nominal_changed || (!incremental && has_rust_files) {
                    store.save_rust_nominals(&bindings.nominal)?;
                }
                if nominal_gap_changed {
                    store.save_rust_nominal_gap(nominal_gap)?;
                }
                if exports_changed
                    || reindexed_paths.contains("src/lib.rs")
                    || removed_path_set.contains("src/lib.rs")
                {
                    store.save_rust_library(inactive_library.as_ref().unwrap_or(&bindings.rust))?;
                }

                for state in &parsed {
                    if let Some(file) = &state.typescript {
                        store
                            .save_ts_declarations(&state.relative_path, Some(&file.declarations))?;
                    }
                    if let Some(file) = &state.go {
                        store.save_go_declarations(&state.relative_path, Some(file))?;
                    }
                    if let Some(file) = &state.python {
                        store.save_python_declarations(
                            &state.relative_path,
                            Some(&file.declarations),
                        )?;
                    }
                    if state.language == Language::JavaScript
                        && (!state.delegates.is_empty()
                            || stored_hashes.contains_key(&state.relative_path))
                    {
                        store.replace_delegate_facts(&state.relative_path, &state.delegates)?;
                    }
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

                if rust_root_changed {
                    store.save_rust_root_missing(missing_library)?;
                }
                if rust_package_changed {
                    store.save_rust_package(bindings.rust_package.as_ref())?;
                }
                if go_inputs_changed {
                    store.save_go_inputs(&bindings.go_inputs)?;
                }
                if ts_gaps_changed {
                    store.save_ts_gaps(&gaps)?;
                }
                if python_gap_changed {
                    store.save_python_gap(python_gap)?;
                }
                let changed = files_indexed > 0
                    || !removed_paths.is_empty()
                    || rust_package_changed
                    || rust_root_changed
                    || go_inputs_changed
                    || ts_gaps_changed
                    || nominal_gap_changed
                    || python_gap_changed;
                let mut relationships_rebound = 0usize;
                if changed {
                    // A successful parse still replaces *all* facts from each
                    // edited source and resolves those calls on this pass. If the
                    // complete declaration and binding projections are equal,
                    // there is no changed target to repair for other callers.
                    let reuse = if let Some(generation) = reuse_generation {
                        generation == store.generation()?
                            && same_binding_nodes(&parsed, &reindexed_paths, &existing_nodes)
                    } else {
                        false
                    };
                    let reloaded;
                    let current_nodes = if reuse {
                        &existing_nodes
                    } else {
                        reloaded = store.nodes_for_binding()?;
                        &reloaded
                    };
                    let current_node_refs = current_nodes.iter().collect::<Vec<_>>();
                    let current_node_index = build_node_index(&current_node_refs);
                    // A full pass resolves call candidates before persistence.
                    // Only an incremental pass revisits unchanged callers after
                    // a target definition has been added, moved, or removed.
                    if incremental && !reuse {
                        relationships_rebound = self.rebind_static_targets(
                            &changed_target_names,
                            &bindings,
                            current_nodes,
                            &current_node_index,
                        )?;
                    }

                    // With identical complete path and declaration sets, resolution
                    // of each untouched raw import is unchanged. replace_file_data
                    // already removed every outgoing edge of the edited files.
                    // Keep the persisted raw ordering and de-duplication rules.
                    let raw_import_edges = if reuse
                        && store.imports_complete_at(
                            start_generation.expect("reuse requires a generation"),
                        )? {
                        let mut raw = Vec::new();
                        for state in &parsed {
                            store.clear_unresolved_refs_for_file(&state.relative_path)?;
                            raw.extend(store.raw_imports_in_file(&state.relative_path)?);
                        }
                        raw
                    } else {
                        store.delete_resolved_import_edges()?;
                        store.clear_all_unresolved_refs()?;
                        store.get_raw_import_edges()?
                    };
                    if !raw_import_edges.is_empty() {
                        let mut nodes_by_file: HashMap<String, Vec<&CodeNode>> = HashMap::new();
                        for node in current_nodes {
                            nodes_by_file
                                .entry(node.file_path.clone())
                                .or_default()
                                .push(node);
                        }
                        let resolution_result = resolve_with_exports(
                            &raw_import_edges,
                            &current_paths,
                            &current_node_index,
                            &nodes_by_file,
                            &exports,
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
                }

                // All retained files now carry facts from this extraction
                // version, including when source gaps leave a partial snapshot.
                if !incremental {
                    store.mark_full_reindex_complete()?;
                }
                if changed {
                    let generation = store.advance_generation()?;
                    if complete_paths
                        && start_generation.is_none_or(|g| g.checked_add(1) == Some(generation))
                    {
                        store.mark_imports_complete(generation)?;
                    }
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
        if CodeParser::detect_language(relative_path) == Some(Language::JavaScript) {
            self.store.replace_delegate_facts(relative_path, &[])?;
        }
        if super::ts_receiver::tracks_bindings(relative_path) {
            self.store.save_ts_declarations(relative_path, None)?;
        }
        if relative_path.ends_with(".go") {
            self.store.save_go_declarations(relative_path, None)?;
        }
        if relative_path.ends_with(".py") {
            self.store.save_python_declarations(relative_path, None)?;
        }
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
        bindings: &ReceiverIndex<'_>,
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
            let replacements = if let Some(pair) = construction(template, target_name, bindings) {
                pair
            } else {
                let candidates = if is_endpoint_candidate(template) {
                    let targets = callable_candidates(template, target_name, node_index);
                    CandidateSet {
                        candidate_count: targets.len(),
                        targets,
                        resolution: Some("endpoint_handler_candidate"),
                    }
                } else {
                    call_candidates(template, target_name, node_index, bindings)
                };
                if candidates.targets.is_empty() {
                    vec![unresolved_candidate_edge(
                        template,
                        target_name,
                        candidates.candidate_count,
                        candidates.resolution,
                    )]
                } else {
                    materialize_candidate_edges(template, candidates, bindings)
                }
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

// Compare the complete nodes_for_binding projection of every replacement.
// Matching by ID and consuming each row once also rejects duplicate IDs.
fn same_binding_nodes(
    parsed: &[FileParseState],
    paths: &HashSet<&str>,
    existing: &[CodeNode],
) -> bool {
    let mut by_id = HashMap::new();
    for file in parsed {
        for node in &file.nodes {
            if node.file_path != file.relative_path
                || by_id.insert(node.id.as_str(), node).is_some()
            {
                return false;
            }
        }
    }
    for old in existing
        .iter()
        .filter(|n| paths.contains(n.file_path.as_str()))
    {
        let Some(new) = by_id.remove(old.id.as_str()) else {
            return false;
        };
        if old.file_path != new.file_path
            || old.kind != new.kind
            || old.language != new.language
            || old.name != new.name
            || old.qualified_name != new.qualified_name
            || old.start_line != new.start_line
            || old.start_column != new.start_column
            || old.end_line != new.end_line
            || old.end_column != new.end_column
            || old.exported != new.exported
            || old.is_local != new.is_local
            || old.rust_impl != new.rust_impl
        {
            return false;
        }
    }
    by_id.is_empty()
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
    // JSX, CJS and unusually long lines may have no token position.
    // A member call must still never replace the bare call on rebind.
    let form = edge
        .metadata
        .as_ref()
        .and_then(|m| m.get("call_form"))
        .map_or("", String::as_str);
    format!(
        "{}\0{}\0{}\0{}\0{}\0{}\0{}",
        edge.source,
        edge.kind.as_str(),
        edge.file_path,
        edge.line,
        target_name,
        position,
        form
    )
}

struct ReceiverIndex<'d> {
    paths: &'d HashSet<String>,
    go_inputs: super::go_fields::Inputs,
    python: python_receiver::Targets,
    ts: super::ts_receiver::Targets,
    rust_package: Option<super::rust_receiver::CargoTargets>,
    rust: super::rust_receiver::Library,
    nominal: super::rust_receiver::Nominals,
    nominal_gap: bool,
    go: &'d HashMap<String, super::go_receiver::Declarations>,
    packages: super::go_receiver::Packages<'d>,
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
        if metadata.get("call_form").is_some_and(|s| s == "construct")
            || metadata.get("receiver_hint").is_some_and(|s| {
                s.starts_with("javascript_commonjs_ancestor ")
                    || matches!(
                        s.as_str(),
                        "rust_module_function"
                            | "javascript_commonjs_super"
                            | "javascript_commonjs_new"
                    )
            })
        {
            metadata.remove("receiver_hint");
        }
        for key in [
            "confidence",
            "resolution",
            "candidate_count",
            "candidates_truncated",
            "ts_hint",
            "ts_required_target",
            "python_projection_hint",
            "rust_guarded_item",
            "rust_generic_item",
            "rust_macro_namespace",
        ] {
            metadata.remove(key);
        }
    }
    if edge.metadata.as_ref().is_some_and(HashMap::is_empty) {
        edge.metadata = None;
    }
}

/// A single constructor token refers both to the class value and, when
/// present, to its explicit implementation. Both IDs come from indexed
/// declarations. Never scan a repository-wide list of "constructor" methods
/// or guess by name when a local or imported binding is missing.
fn construction(
    edge: &CodeEdge,
    name: &str,
    bindings: &ReceiverIndex<'_>,
) -> Option<Vec<CodeEdge>> {
    if edge.metadata.as_ref()?.get("call_form")? != "construct" {
        return None;
    }
    let Some((owner, proof)) = bindings.ts.constructed_class(&edge.file_path, name) else {
        return Some(vec![unresolved_candidate_edge(edge, name, 0, None)]);
    };
    let mut result = Vec::with_capacity(1 + usize::from(owner.constructor.is_some()));
    for id in std::iter::once(&owner.id).chain(&owner.constructor) {
        let mut resolved = edge.clone();
        resolved.target.clone_from(id);
        clear_candidate_metadata(&mut resolved);
        resolved
            .metadata
            .get_or_insert_with(HashMap::new)
            .insert("receiver_hint".into(), proof.into());
        result.push(resolved);
    }
    Some(result)
}

/// Materialize a bounded candidate set as relationship occurrences while
/// retaining the uncertainty label on every emitted edge.
fn materialize_candidate_edges(
    template: &CodeEdge,
    candidates: CandidateSet<'_>,
    bindings: &ReceiverIndex<'_>,
) -> Vec<CodeEdge> {
    let truncated = candidates.candidate_count > MAX_AMBIGUOUS_CALL_TARGETS;
    candidates
        .targets
        .into_iter()
        .take(MAX_AMBIGUOUS_CALL_TARGETS)
        .map(|target| {
            let mut resolved = template.clone();
            resolved.target = target.id.clone();
            clear_candidate_metadata(&mut resolved);
            if let Some(meta) = resolved.metadata.as_mut() {
                if meta.contains_key("rust_free_module")
                    && target.kind == NodeKind::Function
                    && candidates.resolution.is_none()
                {
                    meta.insert("receiver_hint".into(), "rust_module_function".into());
                }
                if meta.contains_key("rust_package_use")
                    || meta.contains_key("rust_root_use")
                    || meta.contains_key("rust_parent_type")
                {
                    if candidates.resolution.is_none() {
                        let proof = if meta.contains_key("rust_root_use") {
                            "rust_root_import"
                        } else if meta.contains_key("rust_parent_type") {
                            "rust_parent_type"
                        } else if meta.contains_key("rust_library_path") {
                            "rust_library_path"
                        } else {
                            "rust_library_import"
                        };
                        meta.insert("receiver_hint".into(), proof.into());
                    } else {
                        meta.remove("receiver_hint");
                    }
                }
                if meta.contains_key("ts_new_named")
                    || meta.contains_key("ts_super_import")
                    || meta.contains_key("js_required_super")
                    || meta.contains_key("js_immediate_new")
                {
                    if candidates.resolution.is_none() {
                        let proof = if let Some(raw) = meta.get("js_required_super") {
                            bindings.ts.super_label(&resolved.file_path, raw, target)
                        } else {
                            Some(
                                if meta.contains_key("js_immediate_new") {
                                    "javascript_commonjs_new"
                                } else if meta.contains_key("ts_super_import") {
                                    if resolved.file_path.ends_with(".js")
                                        || resolved.file_path.ends_with(".mjs")
                                    {
                                        "javascript_imported_super"
                                    } else {
                                        "typescript_imported_super"
                                    }
                                } else {
                                    "typescript_named_constructor"
                                }
                                .to_owned(),
                            )
                        };
                        if let Some(label) = proof {
                            meta.insert("receiver_hint".into(), label);
                        }
                    } else {
                        meta.remove("receiver_hint");
                    }
                }
                if let Some(name) = meta.get("go_invoked") {
                    let kind = if candidates.resolution.is_none() {
                        bindings.packages.invocation_kind(&resolved.file_path, name)
                    } else {
                        "go_named_call"
                    };
                    meta.insert("receiver_hint".into(), kind.into());
                }
                if resolved.file_path.ends_with(".go") {
                    if meta.contains_key("go_test_import") {
                        if candidates.resolution.is_none() {
                            meta.insert("receiver_hint".into(), "go_external_test".into());
                        } else {
                            meta.remove("receiver_hint");
                        }
                    }
                    if let Some(name) = meta.get("go_global") {
                        let kind = if candidates.resolution.is_none() {
                            bindings.packages.global_kind(&resolved.file_path, name)
                        } else {
                            "go_package_variable"
                        };
                        meta.insert("receiver_hint".into(), kind.into());
                    }
                    if !meta.contains_key("call_form") {
                        meta.remove("receiver_hint");
                        if let Some(v) = bindings
                            .go
                            .get(&target.file_path)
                            .and_then(|d| d.function_guard())
                            .or_else(|| {
                                bindings
                                    .go
                                    .get(&resolved.file_path)
                                    .and_then(|d| d.function_guard())
                            })
                        {
                            meta.insert(
                                "receiver_hint".into(),
                                format!("go_package_function [{v}]"),
                            );
                        }
                    } else if let Some(hint) = meta.get_mut("receiver_hint") {
                        // A retained template may already have been materialized.
                        if let Some(pos) = hint.find(" [") {
                            hint.truncate(pos);
                        }
                        if candidates.resolution.is_none() {
                            if let Some(v) =
                                bindings.go.get(&resolved.file_path).and_then(|d| d.guard())
                            {
                                hint.push_str(&format!(" [{v}]"));
                            }
                        }
                    }
                }
            }
            if let Some(meta) = resolved
                .metadata
                .as_mut()
                .filter(|m| m.contains_key("ts_class"))
            {
                let hint = meta
                    .get("ts_default_module")
                    .filter(|_| candidates.resolution.is_none())
                    .map_or("typescript_named_import", |stem| {
                        bindings.ts.named_binding(stem)
                    });
                meta.insert("receiver_hint".into(), hint.into());
            }
            if let Some(resolution) = candidates.resolution {
                let metadata = resolved.metadata.get_or_insert_with(HashMap::new);
                // An exact shorthand export can be valuable to inspect
                // even if another consumer could replace the slot.
                if resolution == "unresolved_import"
                    && metadata.get("ts_destructured").is_some_and(|path| {
                        bindings.ts.required_export(path, &target.name) == Some(target.id.as_str())
                    })
                {
                    metadata.insert("ts_required_target".into(), target.id.clone());
                }
                if resolution == "rust_cargo_condition" {
                    let (cfg, generic) = metadata
                        .get("rust_qualifier")
                        .and_then(|ty| bindings.rust.associated(ty, target))
                        .unwrap_or_default();
                    if cfg
                        || metadata.contains_key("rust_local_guard")
                        || metadata.contains_key("rust_root_use")
                            && bindings.rust.child_guard(&resolved.file_path) == Some(true)
                    {
                        metadata.insert("rust_guarded_item".into(), "true".into());
                    }
                    if metadata
                        .get("rust_self_import")
                        .is_some_and(|p| bindings.rust.macro_guard(p) == Some(true))
                    {
                        metadata.insert("rust_macro_namespace".into(), "true".into());
                    }
                    if generic {
                        metadata.insert("rust_generic_item".into(), "true".into());
                    }
                }
                if let Some(hint) = metadata
                    .get("python_projection")
                    .and_then(|raw| bindings.python.projection_hint(raw, target))
                    .or_else(|| {
                        metadata
                            .get("python_package")
                            .and_then(|raw| bindings.python.package_hint(raw, target))
                    })
                {
                    metadata.insert("python_projection_hint".into(), hint);
                }
                if let Some(hint) = metadata
                    .get("ts_annotation")
                    .or_else(|| metadata.get("ts_chain"))
                    .and_then(|raw| bindings.ts.type_hint(&resolved.file_path, raw, target))
                    .or_else(|| {
                        metadata.get("ts_return").and_then(|raw| {
                            bindings.ts.return_hint(&resolved.file_path, raw, target)
                        })
                    })
                    .or_else(|| {
                        if target.language != Language::JavaScript
                            || metadata.get("call_form")? != "member"
                        {
                            return None;
                        }
                        if let Some(raw) = metadata.get("js_required_super") {
                            return bindings.ts.super_hint(&resolved.file_path, raw, target);
                        }
                        if let Some(raw) = metadata.get("js_factory") {
                            return bindings.ts.factory_hint(raw, target);
                        }
                        bindings.ts.prototype_hint(
                            &resolved.file_path,
                            metadata.get("call_position")?,
                            target,
                        )
                    })
                {
                    metadata.insert("ts_hint".into(), hint);
                }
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
    bindings: &ReceiverIndex<'_>,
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
        if let Some(pair) = construction(&edge, target_name, bindings) {
            resolved.extend(pair);
            continue;
        }
        let candidates = call_candidates(&edge, target_name, node_index, bindings);
        if candidates.targets.is_empty() {
            resolved.push(unresolved_candidate_edge(
                &edge,
                target_name,
                candidates.candidate_count,
                candidates.resolution,
            ));
        } else if candidates.resolution.is_none()
            && edge.target == candidates.targets[0].id
            && !edge.file_path.ends_with(".go")
            && !edge
                .metadata
                .as_ref()
                .is_some_and(|m| m.contains_key("rust_free_module"))
            && edge
                .metadata
                .as_ref()
                .is_none_or(|m| !m.contains_key("call_form"))
        {
            resolved.push(edge);
        } else {
            resolved.extend(materialize_candidate_edges(&edge, candidates, bindings));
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
    // A bare name cannot prove interop. In mixed trees, a unique Go
    // method such as Writer.write must not satisfy a C/C++ write call.
    // Filter before same-file and uniqueness checks, including on rebind.
    let from_go = edge.file_path.ends_with(".go");
    if from_go && super::go_receiver::ignored_file(&edge.file_path) {
        return Vec::new();
    }
    let mut candidates = node_index
        .get(target_name)
        .into_iter()
        .flatten()
        .copied()
        .filter(|node| {
            if from_go != (node.language == Language::Go)
                || (from_go && super::go_receiver::ignored_file(&node.file_path))
            {
                return false;
            }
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

fn import_lead(mut targets: Vec<&CodeNode>) -> CandidateSet<'_> {
    if targets.len() != 1 {
        targets.clear();
    }
    CandidateSet {
        candidate_count: targets.len(),
        resolution: (!targets.is_empty()).then_some("unresolved_import"),
        targets,
    }
}

/// Return candidates for one call site and label uncertainty explicitly. A
/// direct JS/TS identifier needs a visible value binding. Unverified
/// member dispatch stays heuristic even with only one same-named method.
/// Plain duplicate-name calls retain one
/// deterministic heuristic representative so a large C/C++ overload set
/// cannot multiply the stored graph at every call site.
fn call_candidates<'a>(
    edge: &CodeEdge,
    target_name: &str,
    node_index: &HashMap<String, Vec<&'a CodeNode>>,
    bindings: &ReceiverIndex<'_>,
) -> CandidateSet<'a> {
    let meta = edge.metadata.as_ref();
    let export = meta.and_then(|m| m.get("ts_named_export"));
    let name = export.map_or(target_name, String::as_str);
    if meta.is_some_and(|m| m.contains_key("js_own_arrow")) {
        return CandidateSet {
            targets: vec![],
            candidate_count: 0,
            resolution: Some("local_arrow_property"),
        };
    }
    let mut candidates = callable_candidates(edge, name, node_index);
    // A private method is fixed by its lexical owner, even after a
    // project-wide rebind. Never fall back to another class by spelling.
    if let Some(id) = meta.and_then(|m| m.get("ts_private_target")) {
        candidates
            .retain(|n| n.kind == NodeKind::Method && n.file_path == edge.file_path && &n.id == id);
        return CandidateSet {
            candidate_count: candidates.len(),
            targets: candidates,
            // A decorator can wrap or replace the method value. The
            // lexical site remains useful, but must not enter the graph.
            resolution: meta
                .is_some_and(|m| m.contains_key("ts_lexical"))
                .then_some("decorated_private_method"),
        };
    }
    if let Some(id) = meta.and_then(|m| {
        m.get("ts_local_function")
            .or_else(|| m.get("rust_local_function"))
    }) {
        candidates.retain(|n| {
            n.kind == NodeKind::Function && n.file_path == edge.file_path && &n.id == id
        });
        return CandidateSet {
            candidate_count: candidates.len(),
            targets: candidates,
            resolution: None,
        };
    }
    // Package self-references and replaced or re-exported method slots
    // may correspond to a repository definition. They can only be leads.
    if meta.is_some_and(|m| m.contains_key("ts_package_import")) {
        candidates.retain(|n| {
            n.kind == NodeKind::Function && super::ts_receiver::tracks_bindings(&n.file_path)
        });
        return import_lead(candidates);
    }
    if let Some(stem) = meta.and_then(|m| m.get("ts_named_module")) {
        let default = meta.and_then(|m| m.get("ts_default"));
        if export.is_none() && default.is_none() {
            if let Some(id) = bindings.ts.forwarded_method(stem, name) {
                candidates.retain(|n| n.id == id && n.kind == NodeKind::Method);
                return import_lead(candidates);
            }
        }
        let bound = match default {
            Some(kind) => bindings.ts.default_target(stem, name, kind),
            None => bindings.ts.function(stem, name).or_else(|| {
                export
                    .is_none()
                    .then(|| bindings.ts.forwarded_function(stem, name))
                    .flatten()
            }),
        };
        candidates.retain(|n| n.kind == NodeKind::Function && Some(n.id.as_str()) == bound);
        return CandidateSet {
            candidate_count: candidates.len(),
            targets: candidates,
            resolution: None,
        };
    }
    if edge.file_path.ends_with(".rs") {
        candidates.retain(|n| n.language == Language::Rust);
        if let Some(meta) = &edge.metadata {
            if let Some(path) = meta.get("rust_free_module") {
                if let Some(n) = candidates
                    .iter()
                    .copied()
                    .find(|n| bindings.rust.free_target(edge, path, n))
                {
                    return CandidateSet {
                        targets: vec![n],
                        candidate_count: 1,
                        resolution: None,
                    };
                }
            }
            if meta.contains_key("rust_local_blocked") {
                return CandidateSet {
                    targets: vec![],
                    candidate_count: 0,
                    resolution: Some("shadowed_or_conditional"),
                };
            }
            match meta.get("call_form").map(String::as_str) {
                Some("rust_macro") => {
                    candidates.retain(|n| meta.get("rust_macro_target") == Some(&n.id))
                }
                Some("rust_scoped") => {
                    if let Some(id) = meta.get("rust_scoped_local") {
                        // An omitted generic argument does not select the
                        // caller's specialization. Check other impls again
                        // whenever a declaration changes, including in siblings.
                        let competitor = meta.get("rust_inferred_owner").is_some_and(|owner| {
                            bindings.nominal_gap
                                || bindings.nominal.competes(
                                    &candidates,
                                    &edge.file_path,
                                    id,
                                    owner,
                                )
                        });
                        candidates.retain(|n| n.file_path == edge.file_path && &n.id == id);
                        if competitor
                            || (meta.contains_key("rust_assertion")
                                && (bindings.nominal_gap
                                    || !bindings.rust.assertion_visible(&edge.file_path)))
                        {
                            return CandidateSet {
                                candidate_count: candidates.len(),
                                targets: candidates,
                                resolution: Some("unresolved_receiver"),
                            };
                        }
                        if let Some(lifetime) = meta.get("rust_parent_type") {
                            if !meta.get("rust_qualifier").is_some_and(|ty| {
                                bindings
                                    .rust
                                    .parent_type(&edge.file_path, ty, lifetime == "true")
                            }) {
                                return CandidateSet {
                                    candidate_count: candidates.len(),
                                    targets: candidates,
                                    resolution: Some("unresolved_receiver"),
                                };
                            }
                        }
                        if meta.contains_key("rust_prior_macro")
                            || meta.contains_key("rust_local_guard")
                        {
                            return CandidateSet {
                                candidate_count: candidates.len(),
                                targets: candidates,
                                resolution: Some("rust_cargo_condition"),
                            };
                        }
                    } else if let Some(name) = meta.get("rust_qualifier") {
                        let root_use = meta.contains_key("rust_root_use");
                        let namespace_guard = meta
                            .get("rust_self_import")
                            .map_or(Some(false), |pkg| bindings.rust.macro_guard(pkg));
                        let child = bindings.rust.child_guard(&edge.file_path);
                        if root_use && child.is_none() {
                            candidates.clear();
                        } else if root_use
                            || meta.get("rust_package_use").is_some_and(|pkg| {
                                bindings.rust_package.as_ref().is_some_and(|p| {
                                    namespace_guard.is_some()
                                        && p.matches(
                                            &edge.file_path,
                                            pkg,
                                            meta.contains_key("rust_extern_import")
                                                || meta
                                                    .get("rust_library_path")
                                                    .is_some_and(|v| v == "extern"),
                                            &bindings.rust,
                                        )
                                })
                            })
                        {
                            let mut guarded =
                                root_use && child == Some(true) || namespace_guard == Some(true);
                            candidates.retain(|n| {
                                if root_use && n.file_path != "src/lib.rs" {
                                    return false;
                                }
                                let Some(guard) = bindings.rust.associated(name, n) else {
                                    return false;
                                };
                                guarded |= guard.0 || guard.1;
                                true
                            });
                            if candidates.len() != 1
                                || guarded
                                || meta.contains_key("rust_prior_macro")
                                || meta.contains_key("rust_glob")
                            {
                                let conditional = candidates.len() == 1
                                    && (root_use || meta.contains_key("rust_package_use"));
                                if !conditional {
                                    candidates.clear();
                                }
                                return CandidateSet {
                                    candidate_count: candidates.len(),
                                    targets: candidates,
                                    resolution: Some("rust_cargo_condition"),
                                };
                            }
                        } else {
                            // Preserve a spelling-only clue for inspection, never
                            // a free function or a confirmed path.
                            candidates.retain(|n| {
                                n.rust_impl.as_ref().is_some_and(|o| {
                                    o.trait_name.is_none()
                                        && o.receiver.split('<').next() == Some(name)
                                })
                            });
                            return CandidateSet {
                                candidate_count: candidates.len(),
                                targets: candidates,
                                resolution: Some("unresolved_receiver"),
                            };
                        }
                    } else {
                        candidates.clear();
                    }
                }
                _ => {}
            }
        }
        if meta.is_none_or(|m| !m.contains_key("call_form")) {
            if candidates.iter().any(|n| n.kind == NodeKind::Function) {
                // No lexical proof. Even a sole name is insufficient for a
                // cross-file binding, a glob, a parameter or a nested item.
                candidates.retain(|n| n.kind == NodeKind::Function);
                return import_lead(candidates);
            } else if !candidates.is_empty() {
                // Rust associated items require a qualifier. Older clients
                // still use these candidates to inspect unqualified names.
                return CandidateSet {
                    candidate_count: candidates.len(),
                    targets: candidates,
                    resolution: Some("unresolved_receiver"),
                };
            }
        }
    }
    let is_member_call = edge
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("call_form"))
        .is_some_and(|form| form == "member");
    // Only a verified receiver may narrow a member call. A unique
    // spelling alone is never enough.
    if is_member_call {
        if let Some(target) = super::rust_receiver::bound_target(edge, &candidates, &bindings.rust)
            .or_else(|| {
                if bindings.nominal_gap {
                    return None;
                }
                bindings
                    .nominal
                    .siblings
                    .target(edge, &candidates, bindings.paths)
            })
            .or_else(|| {
                if !edge.file_path.ends_with(".go") || !bindings.go_inputs.complete(&edge.file_path)
                {
                    return None;
                }
                super::go_receiver::bound_target(
                    edge,
                    &candidates,
                    bindings.go,
                    &bindings.packages,
                    &bindings.go_inputs,
                )
                .or_else(|| {
                    super::go_fields::bound_target(
                        edge,
                        &candidates,
                        bindings.go,
                        &bindings.go_inputs,
                    )
                })
            })
            .or_else(|| super::ts_receiver::bound_target(edge, &candidates, &bindings.ts))
            .or_else(|| bindings.python.resolve(edge, &candidates))
        {
            return CandidateSet {
                targets: vec![target],
                candidate_count: 1,
                resolution: None,
            };
        }
        let candidate_count = candidates.len();
        // Preserve a source-backed conditional candidate when the
        // alphabetical cap would discard it. Do not resolve this call.
        if candidate_count > MAX_AMBIGUOUS_CALL_TARGETS {
            if let Some(id) = meta
                .and_then(|m| m.get("js_required_super"))
                .and_then(|raw| bindings.ts.super_id(&edge.file_path, raw, name, true))
            {
                if let Some(i) = candidates
                    .iter()
                    .position(|n| n.id == id)
                    .filter(|&i| i >= MAX_AMBIGUOUS_CALL_TARGETS)
                {
                    candidates.swap(i, MAX_AMBIGUOUS_CALL_TARGETS - 1);
                }
            }
        }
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
    // JS/TS lexical declarations and imports have already been checked.
    // A spelling match without a binding is only a lead, even when the
    // next incremental refresh leaves just one definition in the tree.
    if super::ts_receiver::tracks_bindings(&edge.file_path)
        && meta.is_none_or(|m| m.get("constructor").is_none_or(|v| v != "true"))
    {
        if let Some(path) = meta.and_then(|m| m.get("ts_destructured")) {
            if let Some(id) = bindings.ts.required_member(path, name) {
                candidates.retain(|n| n.kind == NodeKind::Function && n.id == id);
                return CandidateSet {
                    candidate_count: candidates.len(),
                    targets: candidates,
                    resolution: None,
                };
            }
            candidates.retain(|n| {
                &n.file_path == path
                    && (n.kind == NodeKind::Function
                        || n.kind == NodeKind::Method
                            && bindings.ts.exports_slot(path, name, &n.id))
            });
            return import_lead(candidates);
        }
        // A rejected same-file declaration can be shadowed or written.
        // Do not replace it with an unrelated function or method.
        if candidates.iter().any(|n| n.file_path == edge.file_path) {
            candidates.clear();
        }
        candidates.retain(|n| {
            n.kind == NodeKind::Function && super::ts_receiver::tracks_bindings(&n.file_path)
        });
        if candidates.len() <= 1 {
            return import_lead(candidates);
        }
        let candidate_count = candidates.len();
        return CandidateSet {
            targets: candidates.into_iter().take(1).collect(),
            resolution: Some("ambiguous_name"),
            candidate_count,
        };
    }
    if edge.file_path.ends_with(".go") {
        let target = if bindings.go_inputs.complete(&edge.file_path)
            && !meta.is_some_and(|m| m.contains_key("go_bare_blocked"))
        {
            bindings
                .packages
                .package_function(&edge.file_path, name, &candidates, bindings.go)
                .or_else(|| {
                    bindings.packages.sole_guarded_body(
                        &edge.file_path,
                        name,
                        &candidates,
                        bindings.go,
                    )
                })
        } else {
            None
        };
        return CandidateSet {
            candidate_count: usize::from(target.is_some()),
            targets: target.into_iter().collect(),
            resolution: None,
        };
    }
    // A Python class attribute is not a bare function
    // in the enclosing module's namespace. Preserve the spelling only.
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

/// Directory names generally reserved for dependencies, state or output.
const SKIP_DIRS: &[&str] = &[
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

// A Python distribution can be named "build", "dist" or "target". A
// conventional project/src/name/__init__.py is meaningful source. Require
// regular marker files in that project, never follow symlinks or parse a
// checkout's packaging configuration. The walker applies ignore rules first.
fn python_source_package(entry: &ignore::DirEntry) -> bool {
    if entry.depth() < 2 {
        return false;
    }
    let Some(src) = entry
        .path()
        .parent()
        .filter(|dir| dir.file_name().is_some_and(|n| n == "src"))
    else {
        return false;
    };
    let regular = |p: PathBuf| fs::symlink_metadata(p).is_ok_and(|m| m.is_file());
    regular(entry.path().join("__init__.py"))
        && src
            .parent()
            .is_some_and(|dir| regular(dir.join("pyproject.toml")))
}

/// Collect all supported source files under `root`, respecting `.gitignore`.
fn collect_files(root: &Path) -> Result<(Vec<PathBuf>, Vec<String>)> {
    let walker = WalkBuilder::new(root)
        .standard_filters(true) // respects .gitignore, .ignore, hidden files
        .filter_entry(|entry| {
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                if let Some(name) = entry.file_name().to_str() {
                    return !SKIP_DIRS.contains(&name)
                        || matches!(name, "build" | "dist" | "target")
                            && python_source_package(entry);
                }
            }
            true
        })
        .build();

    let mut files = Vec::new();
    let mut blockers = Vec::new();
    for entry in walker {
        let entry = entry.map_err(|error| {
            CodeFactsError::Other(format!("Failed to discover source files: {error}"))
        })?;
        if entry
            .file_type()
            .is_some_and(|t| t.is_file() || t.is_symlink())
            && (entry.path().extension().is_none()
                || entry.file_name() == "package.json"
                || entry.file_type().is_some_and(|t| t.is_symlink())
                || matches!(
                    entry.path().extension().and_then(|s| s.to_str()),
                    Some("mts" | "cts")
                ))
        {
            if let Ok(stem) = entry.path().strip_prefix(root) {
                blockers.push(stem.to_string_lossy().replace('\\', "/"));
            }
        }
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.path();
        if CodeParser::is_supported(&path.to_string_lossy()) {
            files.push(entry.into_path());
        }
    }
    Ok((files, blockers))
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

fn sha256_hex(content: impl AsRef<[u8]>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_ref());
    hex::encode(hasher.finalize())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod script_calls;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::schema::initialize_database;
    use crate::types::EdgeKind;
    use std::fs;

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
    fn artifact_names_require_a_python_source_package_and_respect_project_ignores() {
        let root = tempfile::tempdir().unwrap();
        let put = |file: &str| {
            let path = root.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        };
        let paths = || {
            let mut v = collect_files(root.path())
                .unwrap()
                .0
                .into_iter()
                .map(|p| {
                    p.strip_prefix(root.path())
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/")
                })
                .filter(|s| s.ends_with(".py"))
                .collect::<Vec<_>>();
            v.sort();
            v
        };
        for p in [
            "pyproject.toml",
            "src/build/mod.py",
            "src/dist/__init__.py",
            "src/target/__init__.py",
            "src/vendor/__init__.py",
            "src/node_modules/__init__.py",
            "src/venv/__init__.py",
            "src/__pycache__/__init__.py",
            "src/.codefacts/__init__.py",
            "dist/__init__.py",
            "target/__init__.py",
            "build/__init__.py",
            "build/src/build/__init__.py",
            "src/build/build/lib/output.py",
            "src/build/dist/out.py",
            "src/build/target/gen.py",
            "src/other/build/__init__.py",
            "example/src/build/__init__.py",
            "example/src/build/δ.py",
            "src/build/vendor/pkg.py",
            "src/build/__init__.py",
            "src/build/hidden.py",
            "src/build/__pycache__/fake.py",
        ] {
            put(p);
        }
        fs::create_dir(root.path().join(".git")).unwrap();
        fs::write(
            root.path().join(".gitignore"),
            "src/dist/\n/src/build/hidden.py\n",
        )
        .unwrap();
        fs::write(
            root.path().join(".ignore"),
            "src/target/\n!src/.codefacts/\n",
        )
        .unwrap();
        assert_eq!(paths(), ["src/build/__init__.py", "src/build/mod.py"]);
        put("example/pyproject.toml");
        assert_eq!(
            paths(),
            [
                "example/src/build/__init__.py",
                "example/src/build/δ.py",
                "src/build/__init__.py",
                "src/build/mod.py"
            ]
        );
        fs::remove_file(root.path().join("pyproject.toml")).unwrap();
        fs::remove_file(root.path().join("example/src/build/__init__.py")).unwrap();
        assert!(paths().is_empty());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                "example/pyproject.toml",
                root.path().join("pyproject.toml"),
            )
            .unwrap();
            std::os::unix::fs::symlink("δ.py", root.path().join("example/src/build/__init__.py"))
                .unwrap();
            assert!(paths().is_empty());
        }
    }

    #[test]
    fn collect_files_finds_supported_files() {
        let (tmp, _store) = setup_test_project();
        let (files, _) = collect_files(tmp.path()).unwrap();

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
    fn retained_script_gap_does_not_advance_generation_without_a_key_exporter() {
        let (tmp, store) = setup_test_project();
        let options = IndexOptions {
            root_dir: tmp.path().into(),
            incremental: true,
        };
        let pipeline = IndexingPipeline::new(&store);
        let path = tmp.path().join("plain.js");
        let src = "module.exports = { label: 'not a Symbol' };";
        fs::write(&path, src).unwrap();
        pipeline.index_directory(&options).unwrap();
        let generation = store.generation().unwrap();
        let prior_hash = store.get_file_hash("plain.js").unwrap();
        fs::write(&path, [0xff]).unwrap();
        for _ in 0..2 {
            let gap = pipeline.index_directory(&options).unwrap();
            assert_eq!(gap.files_failed, 1);
            assert_eq!(store.generation().unwrap(), generation);
            assert_eq!(store.get_file_hash("plain.js").unwrap(), prior_hash);
        }
        fs::write(path, src).unwrap();
        let pass = pipeline.index_directory(&options).unwrap();
        assert_eq!(pass.files_failed, 0);
        assert_eq!(pass.files_indexed, 0);
        assert_eq!(store.generation().unwrap(), generation);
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
