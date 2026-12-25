//! Read-only, source-backed CodeFacts workflows.
//!
//! This module is intentionally the boundary between the reusable indexing
//! core and the read-only MCP tools. It does not edit repositories, start a
//! watcher, or retain an agent conversation.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::error::{CodeFactsError, Result};
use crate::graph::store::{FtsSearchOptions, GraphStore};
use crate::indexer::{IndexOptions, IndexResult, IndexingPipeline};
use crate::lsp::{self, LspManager, LspMode, SemanticReferenceResult};
use crate::types::{CodeEdge, CodeNode, EdgeKind, NodeKind};

mod checked_path;
mod expand;
mod explore;
mod file_impact;
mod go_scope;
mod impact;
mod other_definitions;
mod path_source;
mod python_context;
mod python_contract;
mod python_overload;
mod python_review;
mod rust_impl;
mod rust_review;
mod script_sites;
mod source_review;
mod typescript_config;
mod typescript_review;
pub use expand::ExpandSection;
pub(crate) use explore::MAX_PATCH_BYTES;
pub use explore::{ExploreOptions, ExploreRead};
pub use impact::ImpactOptions;
pub(crate) use impact::{DEFINITION_NOTE, METHOD_CALLS_NOTE, REFERENCE_NOTE, TRAVERSAL_NOTE};
use rust_impl::RustImplProjection;
pub use rust_impl::RustImplReference;

const DEFAULT_LIMIT: usize = 20;
const MAX_LIMIT: usize = 50;
const DEFAULT_CONTEXT_LIMIT: usize = 1;
const MAX_CONTEXT_LIMIT: usize = 3;
const CONTEXT_RELATIONSHIP_LIMIT: usize = 5;
const UNRESOLVED_REFERENCE_SAMPLE_LIMIT: usize = 20;
const PATH_SEARCH_VISIT_LIMIT: usize = MAX_LIMIT * 100;
const MAX_MARKDOWN_SECTION_RESPONSE_LEN: usize = 2 * 1024;
const MAX_DEFINITION_SOURCE_RESPONSE_LEN: usize = 4 * 1024;

/// A CodeFacts index rooted at one repository.
#[derive(Debug)]
pub struct CodeFacts {
    root: PathBuf,
    database_path: PathBuf,
    store: GraphStore,
    lsp: LspManager,
    python_hints: std::cell::RefCell<python_review::Hints>,
    extended_hints: std::cell::RefCell<python_review::Hints>,
    receiver_snippets: std::cell::RefCell<python_context::Snippets>,
    rust_hints: std::cell::RefCell<rust_review::Hints>,
    module_syntax: std::cell::RefCell<file_impact::SyntaxCache>,
    review_syntax: std::cell::RefCell<Option<source_review::Syntax>>,
}

/// Lazily opens one independent fact store for each repository that
/// an MCP request explicitly selects. A server may still have one configured
/// default root for backwards-compatible project-local configuration.
///
/// The registry deliberately does not merge stores: source paths, symbol IDs,
/// freshness generations, and pagination cursors remain meaningful only within
/// one repository snapshot. Cross-project use means selecting a repository per
/// tool call, not treating unrelated source trees as one synthetic project.
#[derive(Debug)]
pub struct CodeFactsRegistry {
    projects: HashMap<PathBuf, CodeFacts>,
    default_root: Option<PathBuf>,
    lsp_mode: LspMode,
}

#[derive(Debug, Serialize)]
pub struct Freshness {
    /// `partial` means one or more source files could not be read, parsed,
    /// extracted, or accepted because they exceeded the indexing limit; the
    /// response remains useful but must not be treated as a complete snapshot.
    pub status: &'static str,
    /// Canonical repository identity for this fact snapshot.  MCP clients can
    /// reject facts from a different project instead of inferring scope from a
    /// server name or a user-level configuration entry.
    pub repository_root: String,
    /// Monotonically increasing fact-store generation. Pagination cursors are
    /// tied to this value and become stale after a source refresh.
    pub generation: i64,
    /// Supported source files parsed or re-parsed during this refresh; this
    /// is not a total repository-file count.
    pub files_indexed: usize,
    /// Total files not successfully indexed during this refresh, including
    /// unchanged files reused from the prior snapshot, size-limited files,
    /// and files with a read/parse/extract failure.
    pub files_skipped: usize,
    pub files_unchanged: usize,
    pub files_too_large: usize,
    pub files_unreadable: usize,
    pub files_parse_failed: usize,
    pub files_extract_failed: usize,
    /// Read/parse/extract failures; size-limit skips are reported
    /// separately.
    pub files_failed: usize,
    /// Existing edge occurrences whose target binding was recomputed during
    /// this refresh.
    pub relationships_rebound: usize,
    pub duration_ms: u128,
}

#[derive(Debug, Serialize)]
pub struct Evidence {
    pub file_path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub source_hash: Option<String>,
    pub extractor: String,
    pub confidence: String,
}

#[derive(Debug, Serialize)]
pub struct SymbolFact {
    pub id: String,
    pub name: String,
    pub qualified_name: Option<String>,
    pub kind: String,
    pub language: String,
    pub evidence: Evidence,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rust_impl: Option<RustImplReference>,
}

#[derive(Debug, Serialize)]
pub struct RelationshipFact {
    pub kind: String,
    pub from: SymbolFact,
    pub to: SymbolFact,
    pub evidence: Evidence,
    /// Why this relationship resolves to a candidate set rather than a
    /// confirmed single target. Absent for ordinary static facts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    /// Precise called name: one-based line and zero-based UTF-16 column.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_position: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receiver_binding: Option<String>,
    /// The call is inside a nested body, not directly in the named caller.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_scope: Option<String>,
}

/// Evidence for one hop in a successful `path` result.
///
/// Entries are ordered to match adjacent `path` nodes: entry `i` describes
/// the call from `path[i]` to `path[i + 1]`. The primary path is static.
/// Only a separate `checked_path` can contain semantic edges. The endpoint
/// facts deliberately live only in `path`, avoiding a second copy of their
/// evidence for every hop.
#[derive(Debug, Serialize)]
pub struct PathRelationshipFact {
    pub evidence: Evidence,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_position: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receiver_binding: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_scope: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SemanticLocationFact {
    pub evidence: Evidence,
    pub start_column: u32,
    pub end_column: u32,
    pub source_validation: &'static str,
}

const SEMANTIC_VALIDATION_MAX_FILES: usize = 64;
const SEMANTIC_VALIDATION_MAX_BYTES: usize = 2 * 1024 * 1024;
const SEMANTIC_VALIDATION_MAX_LOCATIONS: usize = 16_384;

fn check_semantic_deadline(deadline: Instant) -> std::result::Result<(), String> {
    if Instant::now() >= deadline {
        return Err("semantic location validation exceeded the shared LSP deadline; static facts remain available".into());
    }
    Ok(())
}

#[cfg(windows)]
fn semantic_comparable_path(path: &Path) -> PathBuf {
    let mut components = path.components();
    if let Some(Component::Prefix(prefix)) = components.next() {
        if let std::path::Prefix::VerbatimDisk(drive) = prefix.kind() {
            let mut comparable = PathBuf::from(format!("{}:", drive as char));
            for component in components {
                comparable.push(component.as_os_str());
            }
            return comparable;
        }
    }
    path.to_path_buf()
}

fn semantic_lexical_relative(root: &Path, path: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    let (root, path) = (
        semantic_comparable_path(root),
        semantic_comparable_path(path),
    );
    path.strip_prefix(root).ok().map(Path::to_path_buf)
}

/// A flat index avoids rescanning source for each provider-controlled location.
struct SemanticSourceSnapshot {
    line_starts: Vec<usize>,
    utf16_boundaries: Vec<u32>,
}

impl SemanticSourceSnapshot {
    fn from_source(source: &str, deadline: Instant) -> std::result::Result<Self, String> {
        let mut snapshot = Self {
            line_starts: Vec::new(),
            utf16_boundaries: Vec::new(),
        };
        let mut add_line = |line: &str| -> std::result::Result<(), String> {
            check_semantic_deadline(deadline)?;
            snapshot.line_starts.push(snapshot.utf16_boundaries.len());
            snapshot.utf16_boundaries.push(0);
            let mut column = 0;
            for (index, character) in line.chars().enumerate() {
                if index % 4096 == 0 {
                    check_semantic_deadline(deadline)?;
                }
                column += character.len_utf16() as u32;
                snapshot.utf16_boundaries.push(column);
            }
            Ok(())
        };
        let bytes = source.as_bytes();
        let mut start = 0;
        let mut position = 0;
        while position < bytes.len() {
            if position % 4096 == 0 {
                check_semantic_deadline(deadline)?;
            }
            if matches!(bytes[position], b'\r' | b'\n') {
                add_line(&source[start..position])?;
                if bytes[position] == b'\r' && bytes.get(position + 1) == Some(&b'\n') {
                    position += 1;
                }
                start = position + 1;
            }
            position += 1;
        }
        // LSP retains the final empty line after a newline, including CRLF.
        add_line(&source[start..])?;
        Ok(snapshot)
    }

    fn valid_position(&self, line: u32, column: u32) -> bool {
        let Some(&start) = self.line_starts.get(line as usize) else {
            return false;
        };
        let end = self
            .line_starts
            .get(line as usize + 1)
            .copied()
            .unwrap_or(self.utf16_boundaries.len());
        self.utf16_boundaries[start..end]
            .binary_search(&column)
            .is_ok()
    }

    fn validate(&self, location: &lsp::LspLocation) -> std::result::Result<(), String> {
        if (location.end_line, location.end_character)
            < (location.start_line, location.start_character)
        {
            return Err("semantic provider returned a reversed source range".into());
        }
        if !self.valid_position(location.start_line, location.start_character)
            || !self.valid_position(location.end_line, location.end_character)
        {
            return Err("semantic provider returned a position outside indexed source or inside a UTF-16 surrogate pair".into());
        }
        Ok(())
    }
}

#[derive(Default)]
struct SemanticSourceCache {
    snapshots: HashMap<String, SemanticSourceSnapshot>,
    retained: Option<HashMap<String, String>>,
    loaded_bytes: usize,
}

impl SemanticSourceCache {
    fn validate(
        &mut self,
        root: &Path,
        file_path: &str,
        expected_hash: &str,
        location: &lsp::LspLocation,
        deadline: Instant,
    ) -> std::result::Result<(), String> {
        self.current(root, file_path, expected_hash, deadline)?
            .validate(location)
    }

    fn current(
        &mut self,
        root: &Path,
        file_path: &str,
        expected_hash: &str,
        deadline: Instant,
    ) -> std::result::Result<&SemanticSourceSnapshot, String> {
        check_semantic_deadline(deadline)?;
        if !self.snapshots.contains_key(file_path) {
            if self.snapshots.len() >= SEMANTIC_VALIDATION_MAX_FILES {
                return Err("semantic location validation exceeded the 64-file budget; static facts remain available".into());
            }
            let absolute = root
                .join(file_path)
                .canonicalize()
                .map_err(|_| format!("could not resolve indexed semantic source: {file_path}"))?;
            if !absolute.starts_with(root) {
                return Err(format!(
                    "indexed semantic source left the repository: {file_path}"
                ));
            }
            let metadata = fs::metadata(&absolute)
                .map_err(|_| format!("could not inspect indexed semantic source: {file_path}"))?;
            if !metadata.is_file() {
                return Err(format!(
                    "indexed semantic source is not a regular file: {file_path}"
                ));
            }
            let remaining = SEMANTIC_VALIDATION_MAX_BYTES - self.loaded_bytes;
            if metadata.len() > remaining as u64 {
                return Err("semantic location validation exceeded the 2 MiB source budget; static facts remain available".into());
            }
            check_semantic_deadline(deadline)?;
            let mut bytes = Vec::with_capacity(metadata.len() as usize);
            fs::File::open(&absolute)
                .and_then(|file| file.take(remaining as u64 + 1).read_to_end(&mut bytes))
                .map_err(|_| format!("could not read indexed semantic source: {file_path}"))?;
            check_semantic_deadline(deadline)?;
            if bytes.len() > remaining {
                return Err("semantic location validation exceeded the 2 MiB source budget; static facts remain available".into());
            }
            if hex::encode(Sha256::digest(&bytes)) != expected_hash {
                return Err(format!(
                    "indexed semantic source changed after indexing: {file_path}"
                ));
            }
            self.loaded_bytes += bytes.len();
            let source = String::from_utf8(bytes)
                .map_err(|_| format!("indexed semantic source is not valid UTF-8: {file_path}"))?;
            self.snapshots.insert(
                file_path.into(),
                SemanticSourceSnapshot::from_source(&source, deadline)?,
            );
            if let Some(files) = &mut self.retained {
                files.insert(file_path.to_owned(), source);
            }
        }
        Ok(&self.snapshots[file_path])
    }
}

#[derive(Debug, Serialize)]
pub struct UnresolvedReferenceFact {
    pub specifier: String,
    pub kind: String,
    pub evidence: Evidence,
}

const PAGE_CURSOR_VERSION: u8 = 2;
const LEGACY_PAGE_CURSOR_VERSION: u8 = 1;
const PAGE_CURSOR_CHECK_BYTES: usize = 8;
const PAGE_CURSOR_BASE_BYTES: usize = 1 + 8 + 8 + 32;

#[derive(Debug, Serialize, Deserialize)]
struct PageCursor {
    version: u8,
    generation: i64,
    offset: usize,
    scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    semantic_snapshot: Option<String>,
}

/// Discovery scope for `search` and `outline`.
///
/// `TopLevel` keeps structural symbols while excluding variables declared
/// inside a function or method. `All` retains every indexed symbol for callers
/// that need to inspect local implementation detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolScope {
    TopLevel,
    All,
}

impl SymbolScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TopLevel => "top_level",
            Self::All => "all",
        }
    }

    pub fn parse(input: &str) -> Option<Self> {
        match input {
            "top_level" => Some(Self::TopLevel),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

/// Response detail for a `search` result page.
///
/// The default remains compact structural facts. `Context` adds a bounded
/// source-backed neighborhood for the highest-ranked results without adding a
/// separate broad exploration tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchDetail {
    Facts,
    Context,
}

impl SearchDetail {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Facts => "facts",
            Self::Context => "context",
        }
    }

    pub fn parse(input: &str) -> Option<Self> {
        match input {
            "facts" => Some(Self::Facts),
            "context" => Some(Self::Context),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct SearchFilters<'a> {
    kind: Option<NodeKind>,
    path_prefix: Option<&'a str>,
    symbol_scope: SymbolScope,
}

/// A line is an assertion about the current declaration, never a nearest-name hint.
#[derive(Clone, Copy)]
pub(crate) struct DefinitionQuery<'a> {
    pub symbol: &'a str,
    pub file_path: Option<&'a str>,
    pub line: Option<u32>,
}

impl<'a> DefinitionQuery<'a> {
    fn named(symbol: &'a str, file_path: Option<&'a str>) -> Self {
        Self {
            symbol,
            file_path,
            line: None,
        }
    }
}

impl CodeFacts {
    /// Open a SQLite state file for `root`.
    pub fn open(root: impl AsRef<Path>, database_path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_lsp(root, database_path, LspMode::Auto)
    }

    /// Open a SQLite state file and choose whether optional,
    /// user-installed LSP enrichment is permitted for this process.
    pub fn open_with_lsp(
        root: impl AsRef<Path>,
        database_path: impl AsRef<Path>,
        lsp_mode: LspMode,
    ) -> Result<Self> {
        let root = canonical_repository_root(root.as_ref())?;
        Self::open_canonical(root, database_path.as_ref().to_path_buf(), lsp_mode)
    }

    fn open_canonical(root: PathBuf, database_path: PathBuf, lsp_mode: LspMode) -> Result<Self> {
        if let Some(parent) = database_path.parent() {
            fs::create_dir_all(parent).map_err(CodeFactsError::Io)?;
        }
        let database = database_path.to_string_lossy().to_string();
        let store = GraphStore::new(&database)?;

        Ok(Self {
            root,
            database_path,
            store,
            lsp: LspManager::new(lsp_mode),
            python_hints: Default::default(),
            extended_hints: Default::default(),
            receiver_snippets: Default::default(),
            rust_hints: Default::default(),
            module_syntax: Default::default(),
            review_syntax: Default::default(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn database_path(&self) -> &Path {
        &self.database_path
    }

    /// Refresh incrementally before every read workflow. That makes each MCP
    /// result explicitly fresh, rather than serving a silently stale snapshot.
    pub fn refresh(&self) -> Result<Freshness> {
        self.refresh_with_inventory(None)
    }

    fn refresh_with_inventory(&self, inventory: Option<&mut HashSet<String>>) -> Result<Freshness> {
        let pipeline = IndexingPipeline::new(&self.store);
        let result = pipeline.index_with_inventory(
            &IndexOptions {
                root_dir: self.root.clone(),
                incremental: true,
            },
            inventory,
        )?;
        Ok(freshness(
            result,
            repository_root_identity(&self.root),
            self.store.generation()?,
        ))
    }

    pub fn map(&self) -> Result<Value> {
        let freshness = self.refresh()?;
        let stats = self.store.get_stats()?;
        let symbol_counts = self.store.get_symbol_counts()?;
        let unresolved_references = self.unresolved_reference_report()?;
        let mut language_symbol_counts = BTreeMap::<String, usize>::new();
        let mut kinds = BTreeMap::<String, usize>::new();
        let mut indexed_languages = Vec::with_capacity(symbol_counts.len());
        for (language, kind, count) in symbol_counts {
            *language_symbol_counts
                .entry(language.as_str().to_string())
                .or_default() += count;
            *kinds.entry(kind.as_str().to_string()).or_default() += count;
            indexed_languages.push(language);
        }
        let language_file_counts = self.store.get_language_file_counts()?;
        let indexed_files = language_file_counts.values().sum::<usize>();
        let files_indexed_this_refresh = freshness.files_indexed;

        Ok(json!({
            "freshness": freshness,
            "files_with_facts": stats.files,
            "indexed_files": indexed_files,
            "files_indexed_this_refresh": files_indexed_this_refresh,
            "symbols": stats.nodes,
            "relationships": stats.edges,
            "language_file_counts": language_file_counts,
            "language_symbol_counts": language_symbol_counts,
            "symbol_kinds": kinds,
            "unresolved_references": unresolved_references,
            "lsp": self.lsp.report(indexed_languages, false),
        }))
    }

    pub fn search(&self, query: &str, limit: Option<usize>) -> Result<Value> {
        self.search_with_options(query, None, None, 0, limit)
    }

    /// Search while narrowing by an exact node kind and repository-relative
    /// path prefix, then return one bounded page of the stable result order.
    pub fn search_with_options(
        &self,
        query: &str,
        kind: Option<NodeKind>,
        path_prefix: Option<&str>,
        offset: usize,
        limit: Option<usize>,
    ) -> Result<Value> {
        self.search_with_page_options(query, kind, path_prefix, offset, None, limit)
    }

    /// Search a bounded page using an optional opaque snapshot cursor.  The
    /// legacy `offset` remains supported for compatibility, but callers that
    /// need a coherent multi-page answer should pass `next_cursor` back.
    pub fn search_with_page_options(
        &self,
        query: &str,
        kind: Option<NodeKind>,
        path_prefix: Option<&str>,
        offset: usize,
        cursor: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Value> {
        self.search_with_page_scope_options(
            query,
            kind,
            path_prefix,
            SymbolScope::TopLevel,
            offset,
            cursor,
            limit,
        )
    }

    /// Search with an explicit structural/local scope. This preserves the
    /// legacy Rust API above while exposing a narrow MCP filter for callers
    /// that need local variables.
    #[allow(clippy::too_many_arguments)] // Mirrors the individually optional MCP arguments.
    pub fn search_with_page_scope_options(
        &self,
        query: &str,
        kind: Option<NodeKind>,
        path_prefix: Option<&str>,
        symbol_scope: SymbolScope,
        offset: usize,
        cursor: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Value> {
        self.search_with_page_scope_detail_options(
            query,
            kind,
            path_prefix,
            symbol_scope,
            SearchDetail::Facts,
            DEFAULT_CONTEXT_LIMIT,
            offset,
            cursor,
            limit,
        )
    }

    /// Search with an explicit compact or context-rich response projection.
    ///
    /// Context entries are deliberately separate from the stable `results`
    /// array so existing consumers can continue to parse every result as a
    /// `SymbolFact`.
    #[allow(clippy::too_many_arguments)] // Mirrors the individually optional MCP arguments.
    pub fn search_with_page_scope_detail_options(
        &self,
        query: &str,
        kind: Option<NodeKind>,
        path_prefix: Option<&str>,
        symbol_scope: SymbolScope,
        detail: SearchDetail,
        context_limit: usize,
        offset: usize,
        cursor: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Value> {
        let freshness = self.refresh()?;
        let _read = self.store.read_scope()?;
        let owners = &RustImplProjection::default();
        let result = (|| {
            let limit = bounded_limit(limit);
            let context_limit = if detail == SearchDetail::Context {
                context_limit.clamp(1, MAX_CONTEXT_LIMIT)
            } else {
                DEFAULT_CONTEXT_LIMIT
            };
            let path_prefix = path_prefix
                .map(|prefix| self.normalized_path_prefix(prefix))
                .transpose()?
                .flatten();
            let filters = SearchFilters {
                kind,
                path_prefix: path_prefix.as_deref(),
                symbol_scope,
            };
            let scope = page_scope(&[
                "search",
                &freshness.repository_root,
                query,
                kind.map(|kind| kind.as_str()).unwrap_or(""),
                path_prefix.as_deref().unwrap_or(""),
                symbol_scope.as_str(),
                detail.as_str(),
                &context_limit.to_string(),
            ]);
            let offset = match page_offset(cursor, offset, freshness.generation, &scope)? {
                PageOffset::Current(offset) => offset,
                PageOffset::Stale => {
                    return Ok(json!({
                        "freshness": freshness,
                        "status": "stale_cursor",
                        "query": query,
                        "scope": symbol_scope.as_str(),
                        "results": [],
                        "next_cursor": Value::Null,
                        "next_offset": Value::Null,
                        "message": "The index changed after this page was issued. Restart the search from the first page so every result comes from one snapshot.",
                    }));
                }
            };
            let Some(fts_query) = fts_query(query) else {
                return Ok(json!({
                    "freshness": freshness,
                    "status": "ok",
                    "query": query,
                    "scope": symbol_scope.as_str(),
                    "results": [],
                    "offset": offset,
                    "next_cursor": Value::Null,
                    "next_offset": Value::Null,
                    "message": "Search needs at least one identifier or word; raw grep is not supported."
                }));
            };

            // A symbol-name lookup is stronger evidence than a full-text match.
            // Put exact names first so a common identifier does not get pushed out
            // of the bounded FTS result set by comments, signatures, or file paths.
            // Filtering and paging happen after this ordering is established.
            let exact_nodes = self.exact_search_nodes(query, filters)?;
            let exact_count = exact_nodes.len();
            let exact_node_ids = exact_nodes
                .iter()
                .map(|node| node.id.clone())
                .collect::<Vec<_>>();

            // Fetch one additional item to say whether the caller can continue.
            let page_capacity = limit.saturating_add(1);
            let mut nodes = if offset < exact_count {
                exact_nodes
                    .into_iter()
                    .skip(offset)
                    .take(page_capacity)
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };

            if nodes.len() < page_capacity {
                let fts_offset = offset.saturating_sub(exact_count);
                let remaining = page_capacity - nodes.len();
                nodes.extend(self.search_fts_nodes(
                    &fts_query,
                    filters,
                    &exact_node_ids,
                    fts_offset,
                    remaining,
                )?);
            }

            let has_more = nodes.len() > limit;
            nodes.truncate(limit);
            let context_entries = if detail == SearchDetail::Context {
                nodes
                    .iter()
                    .take(context_limit)
                    .map(|node| self.context_entry(owners, node))
                    .collect::<Result<Vec<_>>>()?
            } else {
                Vec::new()
            };
            let context_entries_truncated =
                detail == SearchDetail::Context && nodes.len() > context_entries.len();
            let results = nodes
                .iter()
                .map(|node| self.symbol_fact(owners, node))
                .collect::<Result<Vec<_>>>()?;

            let mut result = json!({
                "freshness": freshness,
                "query": query,
                "scope": symbol_scope.as_str(),
                "results": results,
                "offset": offset,
                "next_cursor": has_more.then(|| encode_page_cursor(freshness.generation, offset.saturating_add(limit), &scope)).transpose()?,
                "next_offset": has_more.then_some(offset.saturating_add(limit)),
                "bounded_by": limit,
            });
            if detail == SearchDetail::Context {
                let object = result
                    .as_object_mut()
                    .expect("search results are always JSON objects");
                object.insert("context_entries".into(), Value::Array(context_entries));
                object.insert(
                    "context_entries_truncated".into(),
                    Value::Bool(context_entries_truncated),
                );
                object.insert(
                    "context_bounded_by".into(),
                    json!({
                        "entries": context_limit,
                        "relationships_per_entry": CONTEXT_RELATIONSHIP_LIMIT,
                        "source_bytes_per_entry": MAX_DEFINITION_SOURCE_RESPONSE_LEN,
                    }),
                );
            }
            Ok(result)
        })();
        result.map(|value| owners.finish(value))
    }

    pub fn outline(&self, file_path: &str, limit: Option<usize>) -> Result<Value> {
        self.outline_with_offset(file_path, 0, limit)
    }

    /// Return one bounded page of symbols in a file, in source order.
    pub fn outline_with_offset(
        &self,
        file_path: &str,
        offset: usize,
        limit: Option<usize>,
    ) -> Result<Value> {
        self.outline_with_page_options(file_path, offset, None, limit)
    }

    /// Return a snapshot-bound source-order page for one file.
    pub fn outline_with_page_options(
        &self,
        file_path: &str,
        offset: usize,
        cursor: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Value> {
        self.outline_with_page_scope_options(
            file_path,
            None,
            SymbolScope::TopLevel,
            offset,
            cursor,
            limit,
        )
    }

    /// Return a snapshot-bound source-order page with optional kind and local
    /// implementation-detail filters.
    pub fn outline_with_page_scope_options(
        &self,
        file_path: &str,
        kind: Option<NodeKind>,
        symbol_scope: SymbolScope,
        offset: usize,
        cursor: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Value> {
        let freshness = self.refresh()?;
        let _read = self.store.read_scope()?;
        let owners = &RustImplProjection::default();
        let result = (|| {
            let file_path = self.relative_path(file_path)?;
            let limit = bounded_limit(limit);
            let page_scope = page_scope(&[
                "outline",
                &freshness.repository_root,
                &file_path,
                kind.map(|kind| kind.as_str()).unwrap_or(""),
                symbol_scope.as_str(),
            ]);
            let offset = match page_offset(cursor, offset, freshness.generation, &page_scope)? {
                PageOffset::Current(offset) => offset,
                PageOffset::Stale => {
                    return Ok(json!({
                        "freshness": freshness,
                        "status": "stale_cursor",
                        "file_path": file_path,
                        "kind": kind.map(|kind| kind.as_str()),
                        "scope": symbol_scope.as_str(),
                        "symbols": [],
                        "next_cursor": Value::Null,
                        "next_offset": Value::Null,
                        "message": "The index changed after this page was issued. Restart the outline from the first page so every result comes from one snapshot.",
                    }));
                }
            };
            let file_nodes = self.store.get_nodes_by_file(&file_path)?;
            let mut nodes = file_nodes
                .iter()
                .filter(|node| {
                    kind.is_none_or(|kind| node.kind == kind)
                        && (symbol_scope == SymbolScope::All
                            || !is_local_variable(node, &file_nodes))
                })
                .collect::<Vec<_>>();
            nodes.sort_by_key(|node| (node.start_line, node.start_column));
            let page_end = offset.saturating_add(limit);
            let truncated = nodes.len() > page_end;
            let symbols = if offset < nodes.len() {
                let source_hash = self.source_hash(&file_path)?;
                nodes
                    .iter()
                    .skip(offset)
                    .take(limit)
                    .map(|node| {
                        Self::symbol_fact_with_source_hash(owners, node, source_hash.clone())
                    })
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };

            Ok(json!({
                "freshness": freshness,
                "file_path": file_path,
                "kind": kind.map(|kind| kind.as_str()),
                "scope": symbol_scope.as_str(),
                "symbols": symbols,
                "offset": offset,
                "next_cursor": truncated.then(|| encode_page_cursor(freshness.generation, page_end, &page_scope)).transpose()?,
                "next_offset": truncated.then_some(page_end),
                "truncated": truncated,
                "bounded_by": limit,
            }))
        })();
        result.map(|value| owners.finish(value))
    }

    pub fn expand(
        &self,
        symbol: &str,
        file_path: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Value> {
        self.expand_at(DefinitionQuery::named(symbol, file_path), limit)
    }

    pub(crate) fn expand_at(
        &self,
        query: DefinitionQuery<'_>,
        limit: Option<usize>,
    ) -> Result<Value> {
        let symbol = query.symbol;
        let freshness = self.refresh()?;
        let _read = self.store.read_scope()?;
        let owners = &RustImplProjection::default();
        let result = (|| {
            let limit = bounded_limit(limit);
            let resolution = self.resolve_symbol_at(owners, query)?;
            let (node, decorator) = match resolution {
                SymbolResolution::NotFound => {
                    return Ok(json!({
                        "freshness": freshness,
                        "status": "not_found",
                        "symbol": symbol,
                        "message": "No indexed symbol matches this identifier."
                    }));
                }
                SymbolResolution::Ambiguous(matches) => {
                    return Ok(json!({
                        "freshness": freshness,
                        "status": "ambiguous",
                        "symbol": symbol,
                        "matches": matches,
                        "message": ambiguity_hint(&matches)
                    }));
                }
                SymbolResolution::One(node, decorator) => (node, decorator),
            };

            let callers =
                self.relationships_to(owners, &node, true, Some(EdgeKind::Calls), limit)?;
            let callees =
                self.relationships_to(owners, &node, false, Some(EdgeKind::Calls), limit)?;
            let references =
                self.relationships_to(owners, &node, true, Some(EdgeKind::References), limit)?;
            let outbound_references =
                self.relationships_to(owners, &node, false, Some(EdgeKind::References), limit)?;
            let tests = self.related_tests(owners, &node, limit)?;
            let semantic_references = self.semantic_references(&node, limit)?;
            let section = markdown_section(&node);
            let source = self.definition_source(&node, MAX_DEFINITION_SOURCE_RESPONSE_LEN)?;

            let mut result = json!({
                "freshness": freshness,
                "status": "ok",
                "definition": self.symbol_fact(owners, &node)?,
                "source": source,
                "section": section,
                "callers": callers,
                "callees": callees,
                "references": {
                    "inbound": references,
                    "outbound": outbound_references,
                    "semantic": semantic_references,
                },
                "tests": tests,
                "bounded_by": limit,
            });
            if let Some(decorator) = decorator {
                result["method_decorator"] = json!(decorator);
            }
            self.annotate_test_associations(&node, &mut result)?;
            crate::presentation::refresh_neighborhood_metadata(&mut result);
            Ok(result)
        })();
        result.map(|value| owners.finish(value))
    }

    pub fn path(&self, from: &str, to: &str, limit: Option<usize>) -> Result<Value> {
        self.path_with_files(from, None, to, None, limit)
    }

    /// Find a static calls path after optionally disambiguating each endpoint
    /// with a repository-relative file path.
    pub fn path_with_files(
        &self,
        from: &str,
        from_file_path: Option<&str>,
        to: &str,
        to_file_path: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Value> {
        self.path_at(
            DefinitionQuery::named(from, from_file_path),
            DefinitionQuery::named(to, to_file_path),
            limit,
        )
    }

    fn path_at(
        &self,
        from: DefinitionQuery<'_>,
        to: DefinitionQuery<'_>,
        limit: Option<usize>,
    ) -> Result<Value> {
        let freshness = self.refresh()?;
        let _read = self.store.read_scope()?;
        if self.store.generation()? != freshness.generation {
            return Err(CodeFactsError::Mcp(
                "The index changed. Retry the path query.".into(),
            ));
        }
        let mut attempted = false;
        let before = (freshness.generation, freshness.status);
        let owners = &RustImplProjection::default();
        let result = (|| {
            let limit = bounded_limit(limit);
            let from = match self.resolve_path_endpoint(owners, from)? {
                SymbolResolution::One(node, _) => node,
                other => {
                    let mut answer = self.path_resolution_result(freshness, "from", other)?;
                    if answer["status"] == "ambiguous" {
                        attempted = self.caller_routes(owners, from, to, limit, &mut answer)?;
                    }
                    return Ok(answer);
                }
            };
            let to = match self.resolve_path_endpoint(owners, to)? {
                SymbolResolution::One(node, _) => node,
                other => return self.path_resolution_result(freshness, "to", other),
            };

            if from.id == to.id {
                return Ok(json!({
                    "freshness": freshness,
                    "status": "ok",
                    "path": [self.symbol_fact(owners, &from)?],
                    "relationships": [],
                    "relationship_kind": "calls",
                }));
            }

            let mut queue = VecDeque::from([from.id.clone()]);
            let mut previous = HashMap::<String, (String, CodeEdge)>::new();
            let mut visited = HashSet::from([from.id.clone()]);

            let mut nested_calls = 0usize;
            let mut nested_binding = None;
            let mut conditions = HashMap::<String, go_scope::Scope>::new();
            let mut skipped_builds = 0usize;
            let mut path_length = 1;
            while !queue.is_empty() {
                if visited.len() >= PATH_SEARCH_VISIT_LIMIT {
                    break;
                }
                // Query only the current breadth-first frontier. This preserves
                // shortest-path semantics without loading every node and edge in
                // a large repository for each MCP request.
                // Never split a breadth-first layer. A partial frontier must not
                // let a longer route overtake an unexamined shorter one.
                let frontier = queue.drain(..).collect::<Vec<_>>();
                path_length += 1;
                let edges = self
                    .store
                    .get_confirmed_outgoing_edges(&frontier, EdgeKind::Calls.as_str())?;
                for edge in edges {
                    if visited.len() >= PATH_SEARCH_VISIT_LIMIT {
                        break;
                    }
                    if let Some(scope) = call_scope(&edge) {
                        nested_calls += 1;
                        // Preserve a known JS/TS token binding between the
                        // two requested endpoints. A callback cannot shorten
                        // a path or extend it through its enclosing function.
                        if scope == "script_callback"
                            && edge.source == from.id
                            && edge.target == to.id
                            && nested_binding.is_none()
                        {
                            nested_binding = Some(edge);
                        }
                        continue;
                    }
                    if visited.contains(&edge.target) {
                        continue;
                    }
                    let Some(condition) = conditions
                        .get(&edge.source)
                        .cloned()
                        .unwrap_or_default()
                        .step(&edge)
                    else {
                        skipped_builds += 1;
                        continue;
                    };
                    if condition.restricted() {
                        conditions.insert(edge.target.clone(), condition);
                    }
                    {
                        visited.insert(edge.target.clone());
                        previous.insert(edge.target.clone(), (edge.source.clone(), edge.clone()));
                        if edge.target == to.id {
                            if path_length > limit {
                                return Ok(json!({
                                    "freshness": freshness,
                                    "status": "path_too_long",
                                    "from": self.symbol_fact(owners, &from)?,
                                    "to": self.symbol_fact(owners, &to)?,
                                    "path_length": path_length,
                                    "maximum_path_length": limit,
                                    "relationship_kind": "calls",
                                    "message": "A shortest static calls path was found, but returning it would exceed the response limit. Increase limit up to 50 or inspect intermediate symbols with expand.",
                                }));
                            }
                            let (nodes, relationships) =
                                self.reconstruct_path(owners, &from.id, &to.id, &previous)?;
                            return Ok(json!({
                                "freshness": freshness,
                                "status": "ok",
                                "path": nodes,
                                "relationships": relationships,
                                "relationship_kind": "calls",
                            }));
                        }
                        queue.push_back(edge.target.clone());
                    }
                }
            }

            let mut answer = json!({
                "freshness": freshness,
                "status": "no_static_path",
                "visited": visited.len(),
                "search_limited": !queue.is_empty(),
                "visit_limit": PATH_SEARCH_VISIT_LIMIT,
                "from": self.symbol_fact(owners, &from)?,
                "to": self.symbol_fact(owners, &to)?,
                "message": "No bounded static calls path was found. This does not establish runtime unreachability.",
            });
            if skipped_builds > 0 {
                answer["build_combinations_skipped"] = json!(skipped_builds);
                answer["build_note"] = json!(
                    "Did not join different Go build tags on one path. Check the active build."
                );
            }
            if nested_calls > 0 {
                answer["nested_calls_excluded"] = json!(nested_calls);
                answer["scope_note"] = json!("Use expand to inspect calls in nested bodies or outside the caller's executable body. The enclosing function may never invoke them.");
            }
            if queue.is_empty() {
                attempted = self.checked_path(owners, &from, &to, limit, &mut answer)?;
            }
            if queue.is_empty() && limit >= 2 && answer.get("checked_path").is_none() {
                if let Some(e) = nested_binding {
                    let direct = self.path_relationship_fact(&e)?;
                    let mut bound = json!({
                        "freshness":freshness,"status":"ok","relationship_kind":"calls",
                        "path":[answer["from"].take(),answer["to"].take()],
                        "relationships":[direct],
                        "scope_note":"The static call is inside a nested callback. The first symbol is its lexical owner. Verify callback invocation separately."
                    });
                    if let Some(check) = answer.get_mut("path_check") {
                        bound["path_check"] = check.take();
                    }
                    return Ok(bound);
                }
                if !attempted && before.1 == "fresh" && answer.get("path_check").is_none() {
                    if let Some(review) = self.source_review(&from, &to, limit, before.0)? {
                        answer["source_review"] = review;
                    }
                }
            }
            Ok(answer)
        })();
        if attempted {
            // Check the full index again even if a provider could not finish.
            // A new declaration can change dispatch outside the displayed files.
            drop(_read);
            let after = self.refresh()?;
            if (after.generation, after.status) != before
                || (before.1 == "partial"
                    && result
                        .as_ref()
                        .is_ok_and(|v| !self.checked_path_files_current(v)))
            {
                return Err(CodeFactsError::Mcp(
                    "Source changed during path checks. Retry with the current checkout.".into(),
                ));
            }
        }
        let mut answer = result?;
        self.attach_path_source(&mut answer)?;
        Ok(owners.finish(answer))
    }

    fn unresolved_reference_report(&self) -> Result<Value> {
        let references = self.store.get_unresolved_refs(None)?;
        let count = references.len();
        let samples = references
            .into_iter()
            .take(UNRESOLVED_REFERENCE_SAMPLE_LIMIT)
            .map(|reference| {
                Ok(UnresolvedReferenceFact {
                    specifier: reference.specifier,
                    kind: reference.ref_type,
                    evidence: Evidence {
                        file_path: reference.file_path.clone(),
                        start_line: reference.line,
                        end_line: reference.line,
                        source_hash: self.source_hash(&reference.file_path)?,
                        extractor: "tree-sitter".to_string(),
                        confidence: "unresolved".to_string(),
                    },
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(json!({
            "count": count,
            "samples": samples,
            "truncated": count > UNRESOLVED_REFERENCE_SAMPLE_LIMIT,
        }))
    }

    fn filter_nodes_by_scope(
        &self,
        nodes: &mut Vec<CodeNode>,
        symbol_scope: SymbolScope,
    ) -> Result<()> {
        if symbol_scope == SymbolScope::All || nodes.is_empty() {
            return Ok(());
        }
        let mut nodes_by_file = HashMap::<String, Vec<CodeNode>>::new();
        for file_path in nodes.iter().map(|node| node.file_path.as_str()) {
            if !nodes_by_file.contains_key(file_path) {
                nodes_by_file.insert(
                    file_path.to_string(),
                    self.store.get_nodes_by_file(file_path)?,
                );
            }
        }
        nodes.retain(|node| {
            nodes_by_file
                .get(&node.file_path)
                .is_none_or(|file_nodes| !is_local_variable(node, file_nodes))
        });
        Ok(())
    }

    fn search_fts_nodes(
        &self,
        fts_query: &str,
        filters: SearchFilters<'_>,
        excluded_node_ids: &[String],
        offset: usize,
        limit: usize,
    ) -> Result<Vec<CodeNode>> {
        self.store.search_fts_nodes(FtsSearchOptions {
            query: fts_query,
            excluded_node_ids,
            kind: filters.kind.as_ref().map(NodeKind::as_str),
            path_prefix: filters.path_prefix,
            top_level: filters.symbol_scope == SymbolScope::TopLevel,
            offset,
            limit,
        })
    }

    /// Return exact direct-name matches before FTS results. In addition to an
    /// exact whole-query match, a short natural-language query can carry a
    /// high-signal CamelCase, PascalCase, or snake_case identifier. Those
    /// identifiers remain verifiable facts rather than a fuzzy semantic guess.
    fn exact_search_nodes(&self, query: &str, filters: SearchFilters<'_>) -> Result<Vec<CodeNode>> {
        let exact_query = query.trim();
        let mut names = Vec::new();
        // Keep an exact whole-query name ahead of every narrower interpretation
        // of the query. This matters for headings or symbols intentionally named
        // with spaces.
        if !exact_query.is_empty() {
            names.push((exact_query, false));
        }

        // An explicit `Container member` query can identify a callable even
        // when the lowercase member is not an identifier anchor. The container
        // lookup is intentionally unfiltered: it only activates ordering when
        // an exact container declaration exists, and it never asserts an
        // ownership relation between the two names.
        if let Some((container_name, member_name)) = member_query_tokens(query) {
            let has_exact_container = self
                .store
                .get_nodes_by_name(container_name)?
                .into_iter()
                .any(|node| {
                    matches!(
                        node.kind,
                        NodeKind::Class | NodeKind::Struct | NodeKind::Interface | NodeKind::Trait
                    )
                });
            if has_exact_container {
                names.push((member_name, true));
            }
        }

        names.extend(
            query_tokens(query)
                .into_iter()
                .filter(|token| is_identifier_anchor(token))
                .map(|token| (token, false)),
        );
        let mut seen_names = HashSet::new();
        let mut seen_nodes = HashSet::new();
        let mut exact_nodes = Vec::new();
        for (name, callable_only) in names {
            // Callable priority must preserve the existing all-kind anchor
            // lookup, including same-name facts that do not match the full FTS query.
            if !seen_names.insert((name, callable_only)) {
                continue;
            }
            let mut candidates = self.store.get_nodes_by_name(name)?;
            candidates.retain(|node| {
                (!callable_only || matches!(node.kind, NodeKind::Method | NodeKind::Function))
                    && node_matches_filters(node, filters.kind, filters.path_prefix)
            });
            self.filter_nodes_by_scope(&mut candidates, filters.symbol_scope)?;
            exact_nodes.extend(
                candidates
                    .into_iter()
                    .filter(|node| seen_nodes.insert(node.id.clone())),
            );
        }
        Ok(exact_nodes)
    }

    /// Enrich one search candidate without starting optional LSP processes.
    /// The entry exposes direct indexed facts, including labeled candidates; semantic
    /// references remain an explicit `expand` request with their own status.
    fn context_entry(&self, owners: &RustImplProjection, node: &CodeNode) -> Result<Value> {
        let mut result = json!({
            "symbol": self.symbol_fact(owners, node)?,
            "source": self.definition_source(node, MAX_DEFINITION_SOURCE_RESPONSE_LEN)?,
            "callers": self.relationships_to(owners, node, true, Some(EdgeKind::Calls), CONTEXT_RELATIONSHIP_LIMIT)?,
            "callees": self.relationships_to(owners, node, false, Some(EdgeKind::Calls), CONTEXT_RELATIONSHIP_LIMIT)?,
            "references": {
                "inbound": self.relationships_to(owners, node, true, Some(EdgeKind::References), CONTEXT_RELATIONSHIP_LIMIT)?,
                "outbound": self.relationships_to(owners, node, false, Some(EdgeKind::References), CONTEXT_RELATIONSHIP_LIMIT)?,
            },
            "tests": self.related_tests(owners, node, CONTEXT_RELATIONSHIP_LIMIT)?,
        });
        self.annotate_test_associations(node, &mut result)?;
        crate::presentation::refresh_neighborhood_metadata(&mut result);
        Ok(result)
    }

    fn path_resolution_result(
        &self,
        freshness: Freshness,
        parameter: &str,
        resolution: SymbolResolution,
    ) -> Result<Value> {
        match resolution {
            SymbolResolution::NotFound => Ok(json!({
                "freshness": freshness,
                "status": "not_found",
                "parameter": parameter,
                "message": "No indexed symbol matches this endpoint."
            })),
            SymbolResolution::Ambiguous(matches) => Ok(json!({
                "freshness": freshness,
                "status": "ambiguous",
                "parameter": parameter,
                "matches": matches,
                "message": format!("Copy one exact id from matches into {parameter} to select that endpoint.")
            })),
            SymbolResolution::One(_, _) => unreachable!("handled by caller"),
        }
    }

    fn reconstruct_path(
        &self,
        owners: &RustImplProjection,
        from: &str,
        to: &str,
        previous: &HashMap<String, (String, CodeEdge)>,
    ) -> Result<(Vec<SymbolFact>, Vec<PathRelationshipFact>)> {
        let mut ids = vec![to.to_string()];
        let mut edges = Vec::new();
        let mut cursor = to;
        while cursor != from {
            let (parent, edge) = previous.get(cursor).ok_or_else(|| {
                CodeFactsError::Other("path predecessor disappeared during reconstruction".into())
            })?;
            ids.push(parent.clone());
            edges.push(edge.clone());
            cursor = parent;
        }
        ids.reverse();
        edges.reverse();

        let mut nodes = Vec::with_capacity(ids.len());
        for id in &ids {
            let node = self.store.get_node(id)?.ok_or_else(|| {
                CodeFactsError::Other(format!("path contains missing node: {id}"))
            })?;
            nodes.push(self.symbol_fact(owners, &node)?);
        }
        let relationships = edges
            .iter()
            .map(|edge| self.path_relationship_fact(edge))
            .collect::<Result<Vec<_>>>()?;
        Ok((nodes, relationships))
    }

    fn resolve_path_endpoint(
        &self,
        owners: &RustImplProjection,
        query: DefinitionQuery<'_>,
    ) -> Result<SymbolResolution> {
        self.resolve_call_endpoint(owners, query, false)
    }

    fn resolve_call_endpoint(
        &self,
        owners: &RustImplProjection,
        query: DefinitionQuery<'_>,
        functions_only: bool,
    ) -> Result<SymbolResolution> {
        let result = self.resolve_symbol_at(owners, query)?;
        // Local JS/TS variables without a separate callable definition
        // cannot serve as indexed call-path endpoints. Retain module values,
        // multiple callables and exact IDs. Ordinary expand stays unchanged.
        if let SymbolResolution::Ambiguous(matches) = &result {
            if query.file_path.is_some()
                && query.line.is_none()
                && matches.len() < MAX_LIMIT
                && matches.iter().all(|m| {
                    m.name == query.symbol
                        && matches!(
                            m.language.as_str(),
                            "javascript" | "typescript" | "tsx" | "jsx"
                        )
                        && matches!(m.kind.as_str(), "method" | "function" | "variable")
                })
            {
                let ids: Vec<_> = matches.iter().map(|m| m.id.clone()).collect();
                let nodes = self.store.get_nodes_by_ids(&ids)?;
                if nodes.len() == ids.len()
                    && nodes
                        .iter()
                        .all(|n| n.kind != NodeKind::Variable || n.is_local)
                {
                    let mut callable = nodes.into_iter().filter(|n| n.kind != NodeKind::Variable);
                    if let (Some(chosen), None) = (callable.next(), callable.next()) {
                        return Ok(SymbolResolution::One(chosen, None));
                    }
                }
            }
        }
        // Go calls are indexed only against function and method definitions.
        // Never narrow a clipped response or override an explicit line or id.
        if let SymbolResolution::Ambiguous(matches) = &result {
            if query.file_path.is_some()
                && query.line.is_none()
                && matches.len() < MAX_LIMIT
                && matches.iter().all(|m| {
                    m.language == "go"
                        && m.name == query.symbol
                        // A type can be a path endpoint. Only a request
                        // specifically for a function's calls can set it aside.
                        && (matches!(m.kind.as_str(), "function" | "method" | "variable" | "type_alias")
                            || (functions_only && matches!(m.kind.as_str(), "class" | "interface")))
                })
            {
                let mut callable = matches
                    .iter()
                    .filter(|m| matches!(m.kind.as_str(), "function" | "method"));
                if let (Some(chosen), None) = (callable.next(), callable.next()) {
                    if let Some(node) = self.store.get_node(&chosen.id)? {
                        return Ok(SymbolResolution::One(node, None));
                    }
                }
            }
        }
        // Literal IDs normally win over all name filters. A file supplied
        // for a path endpoint is also a constraint, even with an exact ID.
        if let (SymbolResolution::One(n, _), Some(path)) = (&result, query.file_path) {
            if n.id == query.symbol && n.file_path != self.relative_path(path)? {
                return Ok(SymbolResolution::NotFound);
            }
        }
        Ok(result)
    }

    fn resolve_symbol_at(
        &self,
        owners: &RustImplProjection,
        query: DefinitionQuery<'_>,
    ) -> Result<SymbolResolution> {
        let DefinitionQuery {
            symbol,
            file_path,
            line,
        } = query;
        if line.is_some() && file_path.is_none() {
            return Err(CodeFactsError::Mcp("'line' requires 'file_path'".into()));
        }
        let mut matches = match self.store.get_node(symbol)? {
            Some(node) if line.is_none() => return Ok(SymbolResolution::One(node, None)),
            Some(node) => vec![node],
            None => self.store.get_nodes_by_name(symbol)?,
        };
        let requested_file = file_path.map(|path| self.relative_path(path)).transpose()?;
        // Preserve existing literal names (including dotted names) and IDs.
        // A qualified lookup must match the indexed owner exactly, never
        // fall back to a similarly named method on another class.
        if matches.is_empty() {
            if let Some((owner, name)) = symbol.rsplit_once('.') {
                if !owner.is_empty() && !name.is_empty() {
                    matches = self.store.get_nodes_by_name(name)?;
                    matches.retain(|n| {
                        use crate::types::Language;
                        matches!(
                            n.language,
                            Language::Python
                                | Language::Go
                                | Language::JavaScript
                                | Language::Jsx
                                | Language::TypeScript
                                | Language::Tsx
                        ) && n.kind == NodeKind::Method
                            && n.qualified_name.as_deref() == Some(symbol)
                    });
                }
            }
        }
        // Rust impl membership is declaration syntax, independent of name
        // resolution at call sites. Do not strip generic arguments or treat
        // trait methods as inherent methods. Preserve an exact literal first.
        if matches.is_empty() {
            if let Some((selector, name)) = symbol.rsplit_once("::") {
                if !selector.is_empty() && !name.is_empty() {
                    matches = self.store.get_nodes_by_name(name)?;
                    matches.retain(|node| rust_impl::matches_selector(node, selector));
                }
            }
        }
        if let Some(file) = requested_file {
            matches.retain(|node| node.file_path == file);
            // Filter before the ambiguity budget and before overload selection.
            // Explicit positions can select a signature rather than its body.
            if let Some(line) = line {
                matches.retain(|node| (node.start_line..=node.end_line).contains(&line));
            } else if let Some(index) = self.python_overload_implementation(&matches)? {
                return Ok(SymbolResolution::One(matches.swap_remove(index), None));
            }
            if let Some((index, decorator)) = self.python_method_pair(&matches)? {
                return Ok(SymbolResolution::One(
                    matches.swap_remove(index),
                    Some(decorator),
                ));
            }
        }
        match matches.len() {
            0 => Ok(SymbolResolution::NotFound),
            1 => Ok(SymbolResolution::One(matches.remove(0), None)),
            _ => Ok(SymbolResolution::Ambiguous(
                matches
                    .iter()
                    .take(MAX_LIMIT)
                    .map(|node| self.symbol_fact(owners, node))
                    .collect::<Result<Vec<_>>>()?,
            )),
        }
    }

    fn relationships_to(
        &self,
        owners: &RustImplProjection,
        node: &CodeNode,
        incoming: bool,
        kind: Option<EdgeKind>,
        limit: usize,
    ) -> Result<Vec<RelationshipFact>> {
        self.relationship_page(owners, node, incoming, kind, 0, limit)
    }

    /// Both endpoints must exist in the read snapshot. The current
    /// endpoint is the node just resolved in this same scope. Read only
    /// the neighbor, including for cursor checks, and keep the original
    /// source-to-target ordering for response-local Rust owner IDs.
    fn relationship_page(
        &self,
        owners: &RustImplProjection,
        node: &CodeNode,
        incoming: bool,
        kind: Option<EdgeKind>,
        mut offset: usize,
        limit: usize,
    ) -> Result<Vec<RelationshipFact>> {
        let mut edges = if incoming {
            self.store
                .get_in_edges(&node.id, kind.map(|k| k.as_str()))?
        } else {
            self.store
                .get_out_edges(&node.id, kind.map(|k| k.as_str()))?
        };
        if kind == Some(EdgeKind::Calls) {
            prioritize_static(&mut edges);
        }
        let mut relationships = Vec::with_capacity(edges.len().min(limit));
        for edge in &edges {
            if relationships.len() == limit {
                break;
            }
            let id = if incoming { &edge.source } else { &edge.target };
            let Some(other) = self.store.get_node(id)? else {
                continue;
            };
            if offset > 0 {
                offset -= 1;
                continue;
            }
            let (from, to) = if incoming {
                (&other, node)
            } else {
                (node, &other)
            };
            relationships.push(self.relationship_from_facts(
                edge,
                self.symbol_fact(owners, from)?,
                self.symbol_fact(owners, to)?,
            )?);
        }
        Ok(relationships)
    }

    fn related_tests(
        &self,
        owners: &RustImplProjection,
        node: &CodeNode,
        limit: usize,
    ) -> Result<Vec<SymbolFact>> {
        self.store
            .get_related_test_nodes(&node.id, &node.name, &node.file_path, limit)?
            .iter()
            .map(|candidate| self.symbol_fact(owners, candidate))
            .collect()
    }

    fn annotate_test_associations(&self, node: &CodeNode, result: &mut Value) -> Result<()> {
        let ids = result["tests"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|test| test["id"].as_str().map(str::to_owned))
            .collect::<Vec<_>>();
        if ids.is_empty() {
            return Ok(());
        }
        let witnesses = self.store.get_related_test_witnesses(&node.id, &ids)?;
        let associations = ids
            .into_iter()
            .map(|id| {
                let Some(edge) = witnesses.get(&id) else {
                    // Explanatory lookup must never remove an already selected test.
                    return Ok(json!({"test_id": id, "witness_status": "unavailable"}));
                };
                let direction = if edge.source == node.id && edge.target == node.id {
                    "self"
                } else if edge.source == id {
                    "test_to_symbol"
                } else {
                    "symbol_to_test"
                };
                Ok(json!({
                    "test_id": id, "direction": direction, "kind": edge.kind.as_str(),
                    "evidence": self.edge_evidence(edge)?,
                }))
            })
            .collect::<Result<Vec<_>>>()?;
        result["test_associations"] = json!(associations);
        Ok(())
    }

    fn semantic_references(&self, node: &CodeNode, limit: usize) -> Result<Value> {
        self.semantic_evidence(node, limit, None)
    }

    fn semantic_evidence(
        &self,
        node: &CodeNode,
        limit: usize,
        mut review: Option<&mut lsp::CallReview<'_>>,
    ) -> Result<Value> {
        let file_hashes = if self.lsp.needs_indexed_snapshot(node) {
            self.store.get_file_hashes()?
        } else {
            HashMap::new()
        };
        if let Some(check) = review.as_deref_mut().filter(|r| {
            !file_hashes.is_empty()
                && r.example_limit > 0
                && r.siblings.is_empty()
                && matches!(
                    node.language,
                    crate::types::Language::TypeScript | crate::types::Language::Tsx
                )
        }) {
            check.node_resolution.config = typescript_config::observed_gap(&self.root);
        }
        let references = self.lsp.references_with_priority(
            &self.root,
            node,
            &file_hashes,
            review.as_deref_mut(),
            |languages, limit| self.store.semantic_workspace_files(node, languages, limit),
        );
        match references {
            SemanticReferenceResult::Disabled => Ok(json!({
                "status": "disabled",
                "message": "Semantic LSP references are disabled by --lsp off.",
            })),
            SemanticReferenceResult::Unsupported { language } => Ok(json!({
                "status": "unsupported",
                "language": language,
                "message": "No optional LSP provider is supported for this symbol language.",
            })),
            SemanticReferenceResult::Unavailable { provider, message } => Ok(json!({
                "status": "unavailable",
                "provider": provider,
                "message": message,
            })),
            SemanticReferenceResult::NotApplicable { provider, message } => Ok(json!({
                "status": "not_applicable",
                "provider": provider,
                "message": message,
            })),
            SemanticReferenceResult::Failed { provider, message } => Ok(json!({
                "status": "failed",
                "provider": provider,
                "message": message,
            })),
            SemanticReferenceResult::Success {
                provider,
                locations,
                workspace,
                deadline,
            } => {
                if let Err(message) = check_semantic_deadline(deadline) {
                    return Ok(json!({"status":"failed", "provider":provider, "message":message}));
                }
                if locations.len() > SEMANTIC_VALIDATION_MAX_LOCATIONS {
                    return Ok(json!({"status":"failed", "provider":provider,
                        "message":"semantic location validation exceeded the 16384-location budget; static facts remain available"}));
                }
                let mut facts = Vec::with_capacity(locations.len().min(limit));
                let mut omitted_locations = 0usize;
                let mut sources = SemanticSourceCache::default();
                if review.as_ref().is_some_and(|r| {
                    !r.alternatives.is_empty() || !r.node_resolution.examples.is_empty()
                }) {
                    sources.retained = Some(HashMap::new());
                }
                // A definition lookup returns a caller range rather than the
                // declaration. Revalidate the latter in the same source budget.
                if let Some(check) = review.as_ref().filter(|r| r.checks.is_some()) {
                    // A provider may have read several selected methods in
                    // different files. Check each after the request, even if
                    // the call itself was in a different, unchanged file.
                    for decl in std::iter::once(node).chain(
                        check
                            .siblings
                            .iter()
                            .filter(|n| n.file_path != node.file_path),
                    ) {
                        let Some(hash) = file_hashes.get(&decl.file_path) else {
                            return Ok(
                                json!({"status":"failed","provider":provider,"message":"missing indexed declaration"}),
                            );
                        };
                        if let Err(message) =
                            sources.current(&self.root, &decl.file_path, hash, deadline)
                        {
                            return Ok(
                                json!({"status":"failed","provider":provider,"message":message}),
                            );
                        }
                    }
                }
                for location in locations {
                    if let Err(message) = check_semantic_deadline(deadline) {
                        return Ok(
                            json!({"status":"failed", "provider":provider, "message":message}),
                        );
                    }
                    if facts.len() == limit {
                        omitted_locations += 1;
                        continue;
                    }
                    let Some(path) = lsp::path_from_file_uri(&location.uri) else {
                        omitted_locations += 1;
                        continue;
                    };
                    let Some(file_path) = self.indexed_semantic_path(&path, &file_hashes) else {
                        // A semantic answer can legitimately include a standard
                        // library or dependency location. CodeFacts only returns
                        // repository facts with an indexed source hash.
                        omitted_locations += 1;
                        continue;
                    };
                    let source_hash = &file_hashes[&file_path];
                    if let Err(message) =
                        sources.validate(&self.root, &file_path, source_hash, &location, deadline)
                    {
                        return Ok(
                            json!({"status":"failed", "provider":provider, "message":message}),
                        );
                    }
                    facts.push(SemanticLocationFact {
                        evidence: Evidence {
                            file_path,
                            start_line: location.start_line + 1,
                            end_line: location.end_line + 1,
                            source_hash: Some(source_hash.clone()),
                            extractor: format!("lsp:{provider}"),
                            confidence: "semantic".to_string(),
                        },
                        start_column: location.start_character,
                        end_column: location.end_character,
                        source_validation: "current_hash_and_utf16_range_verified",
                    });
                }
                if let Err(message) = check_semantic_deadline(deadline) {
                    return Ok(json!({"status":"failed", "provider":provider, "message":message}));
                }
                let mut result = json!({
                    "status": "ok",
                    "provider": provider,
                    "position_encoding": "utf-16",
                    "workspace": workspace,
                    "locations": facts,
                    "truncated": omitted_locations > 0,
                    "omitted_locations": omitted_locations,
                });
                if let Some(import) = review.as_mut().and_then(|r| r.import_check.take()) {
                    // Report an observation about the opened source only.
                    // It is neither a language-server diagnostic nor a call.
                    if let (Some(hash), Some(index_hash)) = (
                        file_hashes.get(&import.caller),
                        file_hashes.get(&import.index_file),
                    ) {
                        if sources
                            .current(&self.root, &import.caller, hash, deadline)
                            .is_ok()
                            && sources
                                .current(&self.root, &import.index_file, index_hash, deadline)
                                .is_ok()
                        {
                            result["import_check"] = json!({
                              "source":{"file_path":import.caller,"start_line":import.line,"start_column":import.column,"source_hash":hash},
                              "module":import.module,"navigation":"directory",
                              "index":{"file_path":import.index_file,"source_hash":index_hash},
                              "note":"Go to definition returned the directory. The receiver hint uses the listed index file. Check moduleResolution. Navigation alone cannot establish an import failure or a call."
                            });
                        }
                    }
                }
                if let Some(r) = review.as_ref().filter(|r| !r.alternatives.is_empty()) {
                    if let Some(examples) =
                        sources.other_definitions(&self.root, &file_hashes, r, &facts, deadline)
                    {
                        result["other_definitions"] = examples;
                    }
                }
                let checks = review.as_deref_mut().and_then(|r| r.checks.take());
                if let Some(checks) = checks {
                    result["truncated"] =
                        json!(omitted_locations > 0 || checks.skipped > 0 || checks.interrupted);
                    let typescript = matches!(
                        node.language,
                        crate::types::Language::TypeScript | crate::types::Language::Tsx
                    );
                    // A successful definition can be local while a different
                    // call depends on an unresolved cross-file import.
                    if typescript && checks.has_empty() {
                        if let Some(gap) = typescript_config::observed_gap(&self.root) {
                            if let Some(r) = review.as_deref().filter(|r| {
                                !r.node_resolution.examples.is_empty()
                                    && r.node_resolution.config.as_ref() == Some(&gap)
                            }) {
                                if let Some(report) =
                                    sources.node_examples(&self.root, &file_hashes, r, deadline)
                                {
                                    result["node_resolution"] = report;
                                }
                            }
                            result["project_config"] = gap;
                        }
                    }
                    if checks.all_empty() {
                        result["message"] = json!(if typescript {
                            "No definitions returned for any checked call. Check receiver types and imports, including tsconfig extends dependencies and moduleResolution. Callers may still exist."
                        } else {
                            "No definitions returned for any checked call. Check project imports and receiver types. Callers may still exist."
                        });
                    }
                    result["definition_checks"] = json!(checks);
                }
                Ok(result)
            }
        }
    }

    fn indexed_semantic_path(
        &self,
        path: &Path,
        file_hashes: &HashMap<String, String>,
    ) -> Option<String> {
        // Prefer an indexed lexical path so a deleted file or a changed symlink
        // is a validation failure, rather than silently becoming unindexed.
        if let Some(relative) = semantic_lexical_relative(&self.root, path) {
            let mut normalized = PathBuf::new();
            for component in relative.components() {
                match component {
                    Component::Normal(part) => normalized.push(part),
                    Component::CurDir => {}
                    Component::ParentDir if normalized.pop() => {}
                    _ => return None,
                }
            }
            let candidate = normalized.to_string_lossy().replace('\\', "/");
            if file_hashes.contains_key(&candidate) {
                return Some(candidate);
            }
        }
        self.relative_path(&path.to_string_lossy())
            .ok()
            .filter(|file| file_hashes.contains_key(file))
    }

    fn relationship_from_facts(
        &self,
        edge: &CodeEdge,
        from: SymbolFact,
        to: SymbolFact,
    ) -> Result<RelationshipFact> {
        // Endpoint hashes come from file_hashes in this same read snapshot.
        // Some edge evidence is stored in a third file, so match exact paths.
        let source_hash = if edge.file_path == from.evidence.file_path {
            from.evidence.source_hash.clone()
        } else if edge.file_path == to.evidence.file_path {
            to.evidence.source_hash.clone()
        } else {
            self.source_hash(&edge.file_path)?
        };
        Ok(RelationshipFact {
            kind: edge.kind.as_str().to_string(),
            from,
            to,
            evidence: Self::edge_evidence_with_source_hash(edge, source_hash),
            call_position: call_position(edge),
            receiver_binding: receiver_binding(edge),
            call_scope: call_scope(edge).map(str::to_owned),
            resolution: edge
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("resolution"))
                .cloned(),
        })
    }

    fn path_relationship_fact(&self, edge: &CodeEdge) -> Result<PathRelationshipFact> {
        Ok(PathRelationshipFact {
            evidence: self.edge_evidence(edge)?,
            call_position: call_position(edge),
            receiver_binding: receiver_binding(edge),
            call_scope: call_scope(edge).map(str::to_owned),
        })
    }

    fn edge_evidence(&self, edge: &CodeEdge) -> Result<Evidence> {
        Ok(Self::edge_evidence_with_source_hash(
            edge,
            self.source_hash(&edge.file_path)?,
        ))
    }

    fn edge_evidence_with_source_hash(edge: &CodeEdge, source_hash: Option<String>) -> Evidence {
        Evidence {
            file_path: edge.file_path.clone(),
            start_line: edge.line,
            end_line: edge.line,
            source_hash,
            extractor: extractor_for_edge(edge),
            confidence: edge
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("confidence"))
                .cloned()
                .unwrap_or_else(|| "static".to_string()),
        }
    }

    fn symbol_fact(&self, owners: &RustImplProjection, node: &CodeNode) -> Result<SymbolFact> {
        Ok(Self::symbol_fact_with_source_hash(
            owners,
            node,
            self.source_hash(&node.file_path)?,
        ))
    }

    fn symbol_fact_with_source_hash(
        owners: &RustImplProjection,
        node: &CodeNode,
        source_hash: Option<String>,
    ) -> SymbolFact {
        SymbolFact {
            id: node.id.clone(),
            name: node.name.clone(),
            qualified_name: node.qualified_name.clone(),
            kind: node.kind.as_str().to_string(),
            language: node.language.as_str().to_string(),
            rust_impl: owners.register(node),
            evidence: Evidence {
                file_path: node.file_path.clone(),
                start_line: node.start_line,
                end_line: node.end_line,
                source_hash,
                extractor: extractor_for(node).to_string(),
                confidence: confidence_for(node).to_string(),
            },
        }
    }

    /// Return a definition-only source excerpt whose bytes are verified against
    /// the hash carried by the symbol's stored evidence. This is intentionally
    /// an on-demand projection: source text does not become a second canonical
    /// copy inside the fact store.
    fn definition_source(&self, node: &CodeNode, max_bytes: usize) -> Result<Value> {
        let source_path = self.root.join(&node.file_path);
        let canonical_source = match source_path.canonicalize() {
            Ok(path) if path.starts_with(&self.root) => path,
            Ok(_) => {
                return Ok(json!({
                    "status": "unavailable",
                    "message": "The indexed definition source no longer resolves inside the selected repository.",
                }));
            }
            Err(_) => {
                return Ok(json!({
                    "status": "unavailable",
                    "message": "The indexed definition source could not be read after refresh.",
                }));
            }
        };
        let content = match fs::read_to_string(canonical_source) {
            Ok(content) => content,
            Err(e)
                if node.language == crate::types::Language::Lua
                    && e.kind() == std::io::ErrorKind::InvalidData =>
            {
                return Ok(json!({
                    "status": "unavailable",
                    "message": "This Lua file contains non-UTF-8 bytes. Inspect the original file for the exact source.",
                }));
            }
            Err(_) => {
                return Ok(json!({
                    "status": "unavailable",
                    "message": "The indexed definition source could not be read after refresh.",
                }));
            }
        };
        let Some(expected_hash) = self.source_hash(&node.file_path)? else {
            return Ok(json!({
                "status": "unavailable",
                "message": "The indexed definition has no source hash to verify a source excerpt.",
            }));
        };
        let actual_hash = hex::encode(Sha256::digest(content.as_bytes()));
        if actual_hash != expected_hash {
            return Ok(json!({
                "status": "changed_during_query",
                "message": "The source changed after the index refresh; retry to receive an excerpt that matches the evidence hash.",
            }));
        }

        let start_line = node.start_line.max(1);
        let definition_end_line = node.end_line.max(start_line);
        let mut text = String::new();
        let mut returned_end_line = start_line.saturating_sub(1);
        let mut found_start = false;
        let mut byte_limit_reached = false;
        for (index, line) in content.split_inclusive('\n').enumerate() {
            let line_number = u32::try_from(index + 1).unwrap_or(u32::MAX);
            if line_number < start_line {
                continue;
            }
            if line_number > definition_end_line {
                break;
            }
            found_start = true;
            if text.len().saturating_add(line.len()) > max_bytes {
                byte_limit_reached = true;
                if text.is_empty() {
                    let end = line.floor_char_boundary(line.len().min(max_bytes));
                    // Keep ordinary line-aligned excerpts, including export
                    // prefixes and indentation. If earlier declarations use
                    // the entire budget, return a labeled AST-column fragment
                    // instead of substituting their text for this definition.
                    if end <= node.start_column as usize {
                        let start = node.start_column as usize;
                        let line_end = line.trim_end_matches(['\r', '\n']).len();
                        let definition_end = if start_line == definition_end_line {
                            node.end_column as usize
                        } else {
                            line_end
                        };
                        let Some(fragment) = line
                            .get(start..definition_end)
                            .filter(|fragment| definition_end <= line_end && !fragment.is_empty())
                        else {
                            return Ok(json!({
                                "status": "unavailable",
                                "message": "The indexed definition columns are not valid UTF-8 byte boundaries in the verified source line.",
                            }));
                        };
                        let fragment_end =
                            fragment.floor_char_boundary(fragment.len().min(max_bytes));
                        let text = &fragment[..fragment_end];
                        return Ok(json!({
                            "status": "ok",
                            "excerpt_kind": "column_fragment",
                            "start_line": start_line,
                            "end_line": start_line,
                            "start_column": start,
                            "end_column": start + text.len(),
                            "definition_end_line": definition_end_line,
                            "text": text,
                            "byte_length": text.len(),
                            "leading_context_omitted": true,
                            "truncated": true,
                            "message": "Leading line context is omitted; columns are zero-based UTF-8 byte offsets with an exclusive end. Read the full source range for surrounding context.",
                        }));
                    }
                    text.push_str(&line[..end]);
                    if end > 0 {
                        returned_end_line = line_number;
                    }
                }
                break;
            }
            text.push_str(line);
            returned_end_line = line_number;
        }

        if !found_start || returned_end_line < start_line {
            return Ok(json!({
                "status": "unavailable",
                "message": "The indexed definition range is no longer available in the verified source file.",
            }));
        }

        let byte_length = text.len();
        Ok(json!({
            "status": "ok",
            "start_line": start_line,
            "end_line": returned_end_line,
            "definition_end_line": definition_end_line,
            "text": text,
            "byte_length": byte_length,
            "truncated": byte_limit_reached || returned_end_line < definition_end_line,
        }))
    }

    fn review_source(&self, path: &str) -> Result<Option<Vec<u8>>> {
        self.review_source_up_to(path, 64 * 1024)
    }

    fn review_source_up_to(&self, path: &str, max: u64) -> Result<Option<Vec<u8>>> {
        Ok(self.verified_source(path, max)?.map(|v| v.0))
    }

    fn verified_source(&self, path: &str, max: u64) -> Result<Option<(Vec<u8>, String)>> {
        let Ok(real) = self.root.join(path).canonicalize() else {
            return Ok(None);
        };
        if !real.starts_with(&self.root) || !real.is_file() {
            return Ok(None);
        }
        let mut data = Vec::new();
        if std::fs::File::open(real)
            .and_then(|file| file.take(max + 1).read_to_end(&mut data))
            .is_err()
            || data.len() as u64 > max
        {
            return Ok(None);
        }
        let hash = hex::encode(Sha256::digest(&data));
        if self.source_hash(path)?.as_ref() != Some(&hash) {
            return Ok(None);
        }
        Ok(Some((data, hash)))
    }

    fn source_hash(&self, file_path: &str) -> Result<Option<String>> {
        self.store.get_file_hash(file_path)
    }

    fn relative_path(&self, input: &str) -> Result<String> {
        let path = Path::new(input);
        let relative = if path.is_absolute() {
            let canonical = path.canonicalize().map_err(CodeFactsError::Io)?;
            canonical
                .strip_prefix(&self.root)
                .map_err(|_| {
                    CodeFactsError::Other("file_path must remain inside the repository root".into())
                })?
                .to_path_buf()
        } else {
            path.to_path_buf()
        };
        if relative
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(CodeFactsError::Other(
                "file_path must not escape the repository root".into(),
            ));
        }
        Ok(relative.to_string_lossy().replace('\\', "/"))
    }

    fn normalized_path_prefix(&self, input: &str) -> Result<Option<String>> {
        let prefix = self.relative_path(input)?;
        let prefix = prefix.trim_end_matches('/');
        if prefix.is_empty() || prefix == "." {
            Ok(None)
        } else {
            Ok(Some(prefix.to_string()))
        }
    }
}

impl CodeFactsRegistry {
    pub(crate) fn requires_repository_root(&self) -> bool {
        self.default_root.is_none()
    }

    /// Create a registry with an optional default repository. Omitting the
    /// default never infers the process working directory: callers must pass
    /// `repository_root` to each MCP tool invocation instead.
    pub fn open_with_lsp(
        default_root: Option<PathBuf>,
        default_state_path: Option<PathBuf>,
        lsp_mode: LspMode,
    ) -> Result<Self> {
        if default_root.is_none() && default_state_path.is_some() {
            return Err(CodeFactsError::Other(
                "--state requires --root; dynamic project roots each use their own default state path"
                    .into(),
            ));
        }

        let mut registry = Self {
            projects: HashMap::new(),
            default_root: None,
            lsp_mode,
        };
        if let Some(default_root) = default_root {
            let root = canonical_repository_root(&default_root)?;
            let state_path = default_state_path.unwrap_or_else(|| default_database_path(&root));
            let facts = CodeFacts::open_canonical(root.clone(), state_path, lsp_mode)?;
            registry.default_root = Some(root.clone());
            registry.projects.insert(root, facts);
        }
        Ok(registry)
    }

    /// Return the project selected for one tool call, opening its independent
    /// SQLite store on first use.
    pub fn project(&mut self, repository_root: Option<&str>) -> Result<&CodeFacts> {
        let root = match repository_root {
            Some(repository_root) => canonical_repository_root(Path::new(repository_root))?,
            None => self.default_root.clone().ok_or_else(|| {
                CodeFactsError::Mcp(
                    "'repository_root' is required when CodeFacts was started without --root"
                        .into(),
                )
            })?,
        };

        if !self.projects.contains_key(&root) {
            let state_path = default_database_path(&root);
            let facts = CodeFacts::open_canonical(root.clone(), state_path, self.lsp_mode)?;
            self.projects.insert(root.clone(), facts);
        }
        self.projects.get(&root).ok_or_else(|| {
            CodeFactsError::Other(
                "selected repository disappeared from the CodeFacts registry".into(),
            )
        })
    }
}

fn canonical_repository_root(root: &Path) -> Result<PathBuf> {
    let root = root.canonicalize().map_err(CodeFactsError::Io)?;
    if !root.is_dir() {
        return Err(CodeFactsError::Other(format!(
            "repository root is not a directory: {}",
            root.display()
        )));
    }
    Ok(root)
}

pub fn default_database_path(root: &Path) -> PathBuf {
    if let Some(state_dir) = std::env::var_os("CODEFACTS_STATE_DIR") {
        let digest = Sha256::digest(root.to_string_lossy().as_bytes());
        return PathBuf::from(state_dir).join(format!("{}.sqlite", hex::encode(&digest[..12])));
    }
    root.join(".codefacts").join("index.sqlite")
}

// resolve_symbol has already filtered by file_path. Keep the hints the
// same size so changing the route cannot displace a bounded candidate.
fn call_scope(edge: &CodeEdge) -> Option<&str> {
    edge.metadata
        .as_ref()?
        .get("call_scope")
        .map(String::as_str)
}
fn call_position(edge: &CodeEdge) -> Option<String> {
    edge.metadata.as_ref()?.get("call_position").cloned()
}
fn receiver_binding(edge: &CodeEdge) -> Option<String> {
    edge.metadata
        .as_ref()
        .filter(|m| !m.contains_key("confidence"))
        .and_then(|m| m.get("receiver_hint"))
        .cloned()
}

fn ambiguity_hint(matches: &[SymbolFact]) -> &'static str {
    if matches
        .windows(2)
        .any(|pair| pair[0].evidence.file_path != pair[1].evidence.file_path)
    {
        "Pass an exact id as symbol or use file_path to narrow the matches."
    } else {
        "Copy the chosen id from matches verbatim into the symbol argument."
    }
}

enum SymbolResolution {
    NotFound,
    Ambiguous(Vec<SymbolFact>),
    One(CodeNode, Option<MethodDecorator>),
}

/// Syntax explaining why a decorated method was selected. The line is in
/// the file pinned by definition.evidence. No runtime binding is implied.
#[derive(Serialize)]
struct MethodDecorator {
    syntax: &'static str,
    line: u32,
}

fn freshness(result: IndexResult, repository_root: String, generation: i64) -> Freshness {
    Freshness {
        status: if result.files_failed == 0 && result.files_too_large == 0 {
            "fresh"
        } else {
            "partial"
        },
        repository_root,
        generation,
        files_indexed: result.files_indexed,
        files_skipped: result.files_skipped,
        files_unchanged: result.files_unchanged,
        files_too_large: result.files_too_large,
        files_unreadable: result.files_unreadable,
        files_parse_failed: result.files_parse_failed,
        files_extract_failed: result.files_extract_failed,
        files_failed: result.files_failed,
        relationships_rebound: result.relationships_rebound,
        duration_ms: result.duration_ms,
    }
}

/// Return a stable, user-facing form of the canonical root. Windows
/// `canonicalize` commonly prepends `\\?\`, which is correct for Win32 APIs
/// but makes an otherwise identical `D:\repo` scope check fail in an MCP
/// client that compares paths as strings.
fn repository_root_identity(root: &Path) -> String {
    let root = root.to_string_lossy().into_owned();
    #[cfg(windows)]
    {
        if let Some(unc) = root.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{unc}")
        } else {
            root.strip_prefix(r"\\?\")
                .unwrap_or(root.as_str())
                .to_string()
        }
    }
    #[cfg(not(windows))]
    root
}

enum PageOffset {
    Current(usize),
    Stale,
}

fn page_scope(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    hex::encode(hasher.finalize())
}

fn encode_page_cursor(generation: i64, offset: usize, scope: &str) -> Result<String> {
    let cursor = PageCursor {
        version: PAGE_CURSOR_VERSION,
        generation,
        offset,
        scope: scope.to_string(),
        semantic_snapshot: None,
    };
    encode_page_cursor_value(&cursor)
}

fn encode_page_cursor_value(cursor: &PageCursor) -> Result<String> {
    let mut bytes = Vec::with_capacity(PAGE_CURSOR_BASE_BYTES + 32 + PAGE_CURSOR_CHECK_BYTES);
    bytes.push(PAGE_CURSOR_VERSION);
    bytes.extend_from_slice(&cursor.generation.to_be_bytes());
    bytes.extend_from_slice(
        &u64::try_from(cursor.offset)
            .map_err(|_| CodeFactsError::Other("cursor offset exceeds u64".into()))?
            .to_be_bytes(),
    );
    let scope = hex::decode(&cursor.scope)
        .map_err(|_| CodeFactsError::Other("invalid internal cursor scope".into()))?;
    if scope.len() != 32 {
        return Err(CodeFactsError::Other(
            "invalid internal cursor scope".into(),
        ));
    }
    bytes.extend_from_slice(&scope);
    if let Some(snapshot) = &cursor.semantic_snapshot {
        let snapshot = hex::decode(snapshot)
            .map_err(|_| CodeFactsError::Other("invalid internal semantic snapshot".into()))?;
        if snapshot.len() != 32 {
            return Err(CodeFactsError::Other(
                "invalid internal semantic snapshot".into(),
            ));
        }
        bytes.extend_from_slice(&snapshot);
    }
    let check = Sha256::digest(&bytes);
    bytes.extend_from_slice(&check[..PAGE_CURSOR_CHECK_BYTES]);
    Ok(STANDARD_NO_PAD.encode(bytes))
}

fn decode_page_cursor(value: &str) -> Result<PageCursor> {
    let invalid = || CodeFactsError::Other("cursor is not valid CodeFacts page data".into());
    if let Ok(bytes) = STANDARD_NO_PAD.decode(value) {
        if bytes.first() == Some(&PAGE_CURSOR_VERSION) {
            let expected_len = match bytes.len() {
                len if len == PAGE_CURSOR_BASE_BYTES + PAGE_CURSOR_CHECK_BYTES => len,
                len if len == PAGE_CURSOR_BASE_BYTES + 32 + PAGE_CURSOR_CHECK_BYTES => len,
                _ => return Err(invalid()),
            };
            let payload = &bytes[..expected_len - PAGE_CURSOR_CHECK_BYTES];
            let check = Sha256::digest(payload);
            if check[..PAGE_CURSOR_CHECK_BYTES] != bytes[expected_len - PAGE_CURSOR_CHECK_BYTES..] {
                return Err(invalid());
            }
            let offset = u64::from_be_bytes(bytes[9..17].try_into().expect("fixed cursor size"));
            return Ok(PageCursor {
                version: PAGE_CURSOR_VERSION,
                generation: i64::from_be_bytes(bytes[1..9].try_into().expect("fixed cursor size")),
                offset: usize::try_from(offset).map_err(|_| invalid())?,
                scope: hex::encode(&bytes[17..49]),
                semantic_snapshot: (expected_len
                    > PAGE_CURSOR_BASE_BYTES + PAGE_CURSOR_CHECK_BYTES)
                    .then(|| hex::encode(&bytes[49..81])),
            });
        }
    }
    let bytes = hex::decode(value).map_err(|_| invalid())?;
    let cursor: PageCursor = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if cursor.version != LEGACY_PAGE_CURSOR_VERSION {
        return Err(invalid());
    }
    Ok(cursor)
}

fn page_offset(
    cursor: Option<&str>,
    offset: usize,
    generation: i64,
    scope: &str,
) -> Result<PageOffset> {
    page_offset_with_snapshot(cursor, offset, generation, scope, None)
}

fn page_offset_with_snapshot(
    cursor: Option<&str>,
    offset: usize,
    generation: i64,
    scope: &str,
    semantic_snapshot: Option<&str>,
) -> Result<PageOffset> {
    let Some(cursor) = cursor else {
        return Ok(PageOffset::Current(offset));
    };
    if offset != 0 {
        return Err(CodeFactsError::Other(
            "use either cursor or a non-zero offset, not both".into(),
        ));
    }
    let cursor = decode_page_cursor(cursor)?;
    if cursor.scope != scope {
        return Err(CodeFactsError::Other(
            "cursor does not belong to this request".into(),
        ));
    }
    if cursor.generation != generation || cursor.semantic_snapshot.as_deref() != semantic_snapshot {
        return Ok(PageOffset::Stale);
    }
    Ok(PageOffset::Current(cursor.offset))
}

#[cfg(test)]
mod cursor_tests {
    use super::*;

    #[test]
    fn short_cursor_round_trips_and_rejects_copy_errors() {
        let scope = page_scope(&["search", "repository", "needle"]);
        let encoded = encode_page_cursor(7, 42, &scope).unwrap();
        assert!(encoded.is_ascii());
        assert!(encoded.len() <= 128, "{} characters", encoded.len());
        assert!(encoded
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/')));
        let markdown = crate::presentation::markdown(&json!({ "next_cursor": encoded }));
        assert!(markdown.contains(&format!("- next_cursor: {encoded}\n")));
        assert!(matches!(
            page_offset(Some(&encoded), 0, 7, &scope).unwrap(),
            PageOffset::Current(42)
        ));

        assert!(page_offset(Some(&encoded), 1, 7, &scope).is_err());
        let mut corrupted = encoded.into_bytes();
        corrupted[20] = if corrupted[20] == b'A' { b'B' } else { b'A' };
        let corrupted = String::from_utf8(corrupted).unwrap();
        assert!(page_offset(Some(&corrupted), 0, 7, &scope).is_err());
    }

    #[test]
    fn legacy_cursor_remains_valid_on_the_same_snapshot() {
        let scope = page_scope(&["outline", "repository", "lib.rs"]);
        let legacy = PageCursor {
            version: LEGACY_PAGE_CURSOR_VERSION,
            generation: 5,
            offset: 3,
            scope: scope.clone(),
            semantic_snapshot: None,
        };
        let encoded = hex::encode(serde_json::to_vec(&legacy).unwrap());
        assert!(matches!(
            page_offset(Some(&encoded), 0, 5, &scope).unwrap(),
            PageOffset::Current(3)
        ));
        assert!(matches!(
            page_offset(Some(&encoded), 0, 6, &scope).unwrap(),
            PageOffset::Stale
        ));
    }
}

fn bounded_limit(limit: Option<usize>) -> usize {
    limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT)
}

fn fts_query(query: &str) -> Option<String> {
    let tokens = query_tokens(query)
        .into_iter()
        .map(|token| format!("\"{}\"*", token.replace('"', "")))
        .collect::<Vec<_>>();
    (!tokens.is_empty()).then(|| tokens.join(" AND "))
}

fn query_tokens(query: &str) -> Vec<&str> {
    query
        .split(|character: char| !character.is_alphanumeric() && character != '_')
        .filter(|token| !token.is_empty())
        .collect()
}

// Stable across pages: keep original order within each confidence tier.
fn prioritize_static(edges: &mut [CodeEdge]) {
    edges.sort_by_key(|edge| {
        edge.metadata
            .as_ref()
            .is_some_and(|m| m.get("confidence").is_some_and(|v| v == "heuristic"))
    });
}

fn is_identifier_anchor(token: &str) -> bool {
    token.contains('_') || token.chars().any(char::is_uppercase)
}

fn member_query_tokens(query: &str) -> Option<(&str, &str)> {
    let mut tokens = query.split_whitespace();
    let container = tokens.next()?;
    let member = tokens.next()?;
    if tokens.next().is_some() || !is_ascii_identifier(container) || !is_ascii_identifier(member) {
        return None;
    }
    Some((container, member))
}

fn is_ascii_identifier(token: &str) -> bool {
    let mut bytes = token.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first == b'_' || first.is_ascii_alphabetic())
        && bytes.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
}

fn node_matches_filters(
    node: &CodeNode,
    kind: Option<NodeKind>,
    path_prefix: Option<&str>,
) -> bool {
    kind.is_none_or(|kind| node.kind == kind)
        && path_prefix.is_none_or(|prefix| path_matches_prefix(&node.file_path, prefix))
}

fn is_local_variable(node: &CodeNode, file_nodes: &[CodeNode]) -> bool {
    node.kind == NodeKind::Variable
        && (node.is_local
            || file_nodes.iter().any(|enclosing| {
                matches!(enclosing.kind, NodeKind::Function | NodeKind::Method)
                    && enclosing.id != node.id
                    && enclosing.start_line <= node.start_line
                    && enclosing.end_line >= node.end_line
            }))
}

fn path_matches_prefix(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn extractor_for(node: &CodeNode) -> &'static str {
    match node.kind {
        crate::types::NodeKind::Endpoint => "endpoint-ast",
        crate::types::NodeKind::Heading => "markdown-heading",
        _ => "tree-sitter",
    }
}

fn markdown_section(node: &CodeNode) -> Value {
    if node.language != crate::types::Language::Markdown || node.kind != NodeKind::Heading {
        return Value::Null;
    }
    let content = node.body.as_deref().unwrap_or("");
    let end = content.floor_char_boundary(content.len().min(MAX_MARKDOWN_SECTION_RESPONSE_LEN));
    json!({
        "content": &content[..end],
        "truncated": end < content.len(),
        "start_line": node.start_line,
        "end_line": node.end_line,
    })
}

fn extractor_for_edge(edge: &CodeEdge) -> String {
    edge.metadata
        .as_ref()
        .and_then(|metadata| metadata.get("extractor"))
        .cloned()
        .unwrap_or_else(|| "tree-sitter".to_string())
}

fn confidence_for(node: &CodeNode) -> &'static str {
    match node.kind {
        crate::types::NodeKind::Endpoint => "heuristic",
        _ => "confirmed",
    }
}

#[cfg(test)]
mod semantic_validation_tests {
    use super::*;
    use std::time::Duration;
    use tempfile::tempdir;

    fn location(
        start_line: u32,
        start_character: u32,
        end_line: u32,
        end_character: u32,
    ) -> lsp::LspLocation {
        lsp::LspLocation {
            uri: "file:///unused".into(),
            start_line,
            start_character,
            end_line,
            end_character,
        }
    }

    #[test]
    fn semantic_ranges_use_utf16_boundaries_and_lsp_newlines() {
        let deadline = Instant::now() + Duration::from_secs(30);
        let source = SemanticSourceSnapshot::from_source("😀x\r\nz\rt\n", deadline).unwrap();
        for (line, column) in [(0, 0), (0, 2), (0, 3), (1, 1), (2, 1), (3, 0)] {
            assert!(source.valid_position(line, column));
        }
        for (line, column) in [(0, 1), (0, 4), (1, 2), (3, 1), (4, 0), (u32::MAX, 0)] {
            assert!(!source.valid_position(line, column));
        }
        assert!(source.validate(&location(0, 2, 2, 1)).is_ok());
        assert!(source.validate(&location(0, 1, 0, 2)).is_err());
        assert!(source.validate(&location(2, 1, 0, 2)).is_err());
        assert!(source.validate(&location(0, 3, 0, 2)).is_err());
        let empty = SemanticSourceSnapshot::from_source("", deadline).unwrap();
        assert!(empty.valid_position(0, 0));
        assert!(!empty.valid_position(0, 1));
        assert!(!empty.valid_position(1, 0));
    }

    #[test]
    fn semantic_source_cache_checks_hash_and_reads_each_indexed_file_once() {
        let directory = tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let source = "😀x\r\nnext\n";
        fs::write(root.join("app.py"), source).unwrap();
        let hash = hex::encode(Sha256::digest(source.as_bytes()));
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut cache = SemanticSourceCache::default();
        cache
            .validate(&root, "app.py", &hash, &location(0, 0, 0, 2), deadline)
            .unwrap();
        assert_eq!(cache.loaded_bytes, source.len());
        fs::write(root.join("app.py"), "changed").unwrap();
        // The rest of this request uses its already validated source snapshot.
        cache
            .validate(&root, "app.py", &hash, &location(1, 0, 1, 4), deadline)
            .unwrap();
        assert_eq!(cache.snapshots.len(), 1);
        assert_eq!(cache.loaded_bytes, source.len());
        let mut next_request = SemanticSourceCache::default();
        assert!(next_request
            .validate(&root, "app.py", &hash, &location(0, 0, 0, 1), deadline)
            .unwrap_err()
            .contains("changed after indexing"));
        fs::remove_file(root.join("app.py")).unwrap();
        assert!(next_request
            .validate(&root, "app.py", &hash, &location(0, 0, 0, 1), deadline)
            .unwrap_err()
            .contains("could not resolve"));
    }

    #[test]
    fn semantic_validation_budgets_fail_explicitly_before_unbounded_reads() {
        let directory = tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let hash = hex::encode(Sha256::digest(b"x"));
        let mut cache = SemanticSourceCache::default();
        for index in 0..SEMANTIC_VALIDATION_MAX_FILES {
            let file = format!("{index}.py");
            fs::write(root.join(&file), "x").unwrap();
            cache
                .validate(&root, &file, &hash, &location(0, 0, 0, 1), deadline)
                .unwrap();
        }
        fs::write(root.join("extra.py"), "x").unwrap();
        assert!(cache
            .validate(&root, "extra.py", &hash, &location(0, 0, 0, 1), deadline)
            .unwrap_err()
            .contains("64-file budget"));
        fs::write(
            root.join("large.py"),
            vec![b'x'; SEMANTIC_VALIDATION_MAX_BYTES + 1],
        )
        .unwrap();
        let mut cache = SemanticSourceCache::default();
        assert!(cache
            .validate(&root, "large.py", &hash, &location(0, 0, 0, 1), deadline)
            .unwrap_err()
            .contains("2 MiB source budget"));
        assert_eq!(cache.loaded_bytes, 0);
        let expired = Instant::now() - Duration::from_secs(1);
        assert!(cache
            .validate(&root, "extra.py", &hash, &location(0, 0, 0, 1), expired)
            .unwrap_err()
            .contains("shared LSP deadline"));
    }

    #[cfg(windows)]
    #[test]
    fn deleted_windows_uri_with_plain_drive_remains_an_indexed_validation_failure() {
        let directory = tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let state = tempdir().unwrap();
        let source = "def target():\n    return 1\n";
        fs::write(root.join("app.py"), source).unwrap();
        let facts =
            CodeFacts::open_with_lsp(&root, state.path().join("facts.sqlite"), LspMode::Off)
                .unwrap();
        facts.expand("target", None, Some(20)).unwrap();
        let hashes = facts.store.get_file_hashes().unwrap();
        let plain = semantic_comparable_path(&root.join("app.py"));
        let encoded = plain
            .to_string_lossy()
            .replace('\\', "/")
            .bytes()
            .map(|byte| {
                if byte.is_ascii_alphanumeric() || b"-_.~/:".contains(&byte) {
                    (byte as char).to_string()
                } else {
                    format!("%{byte:02X}")
                }
            })
            .collect::<String>();
        let decoded = lsp::path_from_file_uri(&format!("file:///{encoded}")).unwrap();
        assert!(
            matches!(decoded.components().next(), Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), std::path::Prefix::Disk(_)))
        );
        fs::remove_file(root.join("app.py")).unwrap();
        let file = facts.indexed_semantic_path(&decoded, &hashes).unwrap();
        assert_eq!(file, "app.py");
        let error = SemanticSourceCache::default()
            .validate(
                &root,
                &file,
                &hashes[&file],
                &location(0, 4, 0, 10),
                Instant::now() + Duration::from_secs(30),
            )
            .unwrap_err();
        assert!(error.contains("could not resolve"), "{error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Language, NodeKind};
    use tempfile::tempdir;

    fn test_node(id: String, name: String, body: Option<String>) -> CodeNode {
        CodeNode {
            id,
            name,
            qualified_name: None,
            kind: NodeKind::Function,
            file_path: "lib.rs".to_string(),
            start_line: 100,
            end_line: 101,
            start_column: 0,
            end_column: 1,
            language: Language::Rust,
            body,
            documentation: None,
            exported: Some(true),
            is_local: false,
            rust_impl: None,
        }
    }

    #[test]
    fn search_prioritizes_an_exact_symbol_name_over_fts_noise() {
        let repository = tempdir().expect("temporary repository");
        fs::write(repository.path().join("lib.rs"), "pub fn retained() {}\n")
            .expect("source fixture");
        let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
            .expect("open source-backed facts");
        facts.map().expect("seed incremental file hashes");

        let mut nodes = vec![test_node(
            "function:lib.rs:agent_turn:100".to_string(),
            "agent_turn".to_string(),
            None,
        )];
        for index in 0..=MAX_LIMIT {
            nodes.push(test_node(
                format!("function:lib.rs:noise_{index}:{}", 101 + index),
                format!("noise_{index}"),
                Some("agent_turn ".repeat(128)),
            ));
        }
        facts.store.upsert_nodes(&nodes).expect("seed FTS noise");

        let result = facts
            .search("agent_turn", Some(1))
            .expect("search source-backed facts");
        assert_eq!(result["results"][0]["name"], "agent_turn");
    }

    #[test]
    fn search_fills_remaining_slots_without_repeating_an_exact_name() {
        let repository = tempdir().expect("temporary repository");
        fs::write(repository.path().join("lib.rs"), "pub fn retained() {}\n")
            .expect("source fixture");
        let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
            .expect("open source-backed facts");
        facts.map().expect("seed incremental file hashes");

        let mut nodes = vec![test_node(
            "function:lib.rs:agent_turn:100".to_string(),
            "agent_turn".to_string(),
            Some("agent_turn ".repeat(256)),
        )];
        for index in 0..3 {
            nodes.push(test_node(
                format!("function:lib.rs:noise_{index}:{}", 101 + index),
                format!("noise_{index}"),
                Some("agent_turn ".repeat(8)),
            ));
        }
        facts.store.upsert_nodes(&nodes).expect("seed FTS matches");

        let fts_first_name = facts
            .store
            .search_fts_nodes(FtsSearchOptions {
                query: &fts_query("agent_turn").expect("valid FTS query"),
                excluded_node_ids: &[],
                kind: None,
                path_prefix: None,
                top_level: false,
                offset: 0,
                limit: 1,
            })
            .expect("rank the raw FTS result")
            .first()
            .expect("ranked FTS result")
            .name
            .clone();
        assert_eq!(fts_first_name, "agent_turn");

        let result = facts
            .search("agent_turn", Some(3))
            .expect("search source-backed facts");
        let names = result["results"]
            .as_array()
            .expect("search results")
            .iter()
            .map(|result| result["name"].as_str().expect("symbol name"))
            .collect::<Vec<_>>();

        assert_eq!(names.len(), 3);
        assert_eq!(names[0], "agent_turn");
        assert_eq!(
            names.iter().filter(|name| **name == "agent_turn").count(),
            1,
            "the FTS fallback must not repeat the direct exact-name result"
        );
        assert!(
            names[1..].iter().all(|name| name.starts_with("noise_")),
            "remaining slots should come from the FTS fallback"
        );
    }

    #[test]
    fn definition_source_refuses_changed_bytes_after_the_fact_snapshot() {
        let repository = tempdir().expect("temporary repository");
        let source_path = repository.path().join("lib.rs");
        fs::write(&source_path, "pub fn target() { 1 }\n").expect("source fixture");
        let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
            .expect("open source-backed facts");
        facts.map().expect("seed source hash");
        let node = match facts
            .resolve_symbol_at(
                &RustImplProjection::default(),
                DefinitionQuery::named("target", Some("lib.rs")),
            )
            .expect("resolve indexed symbol")
        {
            SymbolResolution::One(node, _) => node,
            _ => panic!("target should resolve exactly"),
        };

        fs::write(&source_path, "pub fn target() { 2 }\n").expect("change source after snapshot");
        let excerpt = facts
            .definition_source(&node, MAX_DEFINITION_SOURCE_RESPONSE_LEN)
            .expect("read changed definition source");
        assert_eq!(excerpt["status"], "changed_during_query");
        assert!(excerpt.get("text").is_none());
    }

    #[test]
    fn definition_column_fragments_refuse_invalid_stored_ranges() {
        let repository = tempdir().unwrap();
        let source = format!(
            "const pad = \"{}\"; function target() {{ return 42; }}\r\n",
            "界".repeat(1800),
        );
        fs::write(repository.path().join("target.ts"), &source).unwrap();
        let facts =
            CodeFacts::open(repository.path(), repository.path().join("facts.sqlite")).unwrap();
        facts.map().unwrap();
        let mut node = match facts
            .resolve_symbol_at(
                &RustImplProjection::default(),
                DefinitionQuery::named("target", Some("target.ts")),
            )
            .unwrap()
        {
            SymbolResolution::One(node, _) => node,
            _ => panic!("target should resolve exactly"),
        };
        let start = node.start_column;
        let end = node.end_column;
        let mid_character = source
            .char_indices()
            .find(|(offset, ch)| *offset >= 4096 && ch.len_utf8() > 1)
            .unwrap()
            .0 as u32
            + 1;
        for (start, end) in [
            (start, start),
            (start, source.len() as u32 + 1),
            (mid_character, end),
        ] {
            node.start_column = start;
            node.end_column = end;
            let excerpt = facts
                .definition_source(&node, MAX_DEFINITION_SOURCE_RESPONSE_LEN)
                .unwrap();
            assert_eq!(excerpt["status"], "unavailable");
            assert!(excerpt.get("text").is_none());
        }
    }
}
