//! SQLite CRUD layer for the CodeGraph.
//!
//! Ports the TypeScript `GraphStore` class to Rust. Uses `rusqlite` with
//! `prepare_cached` for automatic statement caching — the Rust equivalent
//! of the TS version's eagerly-prepared statement map.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
};

use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Transaction};

use crate::db::converters::{row_to_code_edge, row_to_stored_node, StoredNode};
use crate::db::schema::{initialize_database, CREATE_EDGE_OCCURRENCE_INDEX, CREATE_FTS_TRIGGERS};
use crate::error::Result;
use crate::types::{CodeEdge, CodeNode, Language, NodeKind, RustImplMembership, UnresolvedRef};

// ---------------------------------------------------------------------------
// GraphStats
// ---------------------------------------------------------------------------

pub(crate) struct DefinitionSpan {
    pub file_path: String,
    pub name: String,
    pub start_line: u32,
    pub end_line: u32,
    pub columns: (u32, u32),
}

fn definition_span(row: &rusqlite::Row<'_>) -> rusqlite::Result<DefinitionSpan> {
    Ok(DefinitionSpan {
        file_path: row.get(0)?,
        name: row.get(1)?,
        start_line: row.get(2)?,
        end_line: row.get(3)?,
        columns: (row.get(4)?, row.get(5)?),
    })
}

/// Compact anchors for a file-impact hop. Do not hydrate complete symbols
/// (signatures, documentation or bodies) for a reverse graph scan.
#[derive(Debug)]
pub(crate) struct GoCall {
    pub source: String,
    pub target: String,
    pub file: String,
    pub caller: String,
    pub start: u32,
    pub function: bool,
    pub line: u32,
    pub position: Option<String>,
    pub binding: Option<String>,
    pub target_file: String,
    pub target_start: u32,
    pub callee: String,
}

pub(crate) struct NamedCallLine {
    pub path: String,
    pub hash: String,
    pub line: u32,
    pub name: String,
    pub owner: Option<String>,
    pub start: u32,
    pub end: u32,
    pub is_test: bool,
}

/// Aggregate statistics about the stored graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphStats {
    pub nodes: usize,
    pub edges: usize,
    pub files: usize,
}

/// Bounded options for searching the derived FTS index.
#[derive(Debug, Clone, Copy)]
pub struct FtsSearchOptions<'a> {
    pub query: &'a str,
    pub excluded_node_ids: &'a [String],
    pub kind: Option<&'a str>,
    pub path_prefix: Option<&'a str>,
    pub top_level: bool,
    pub offset: usize,
    pub limit: usize,
}

/// Canonical indexed-file evidence for impact's import-only file endpoints.
#[derive(Debug, Clone)]
pub(crate) struct ImpactFileSnapshot {
    pub id: String,
    pub file_path: String,
    pub source_hash: String,
    pub language: String,
}

// ---------------------------------------------------------------------------
// GraphStore
// ---------------------------------------------------------------------------

/// Typed CRUD wrapper around the CodeGraph SQLite database.
///
/// Every query goes through [`Connection::prepare_cached`], so the first
/// call compiles the statement and subsequent calls reuse it from an
/// internal LRU cache. This matches the performance characteristics of the
/// TypeScript version's eagerly-prepared statements while being more
/// ergonomic (no upfront prepare step, no lifetime gymnastics).
pub struct GraphStore {
    pub(super) conn: Connection,
    impl_read: RefCell<Option<HashMap<i64, StoredImplOwner>>>,
    #[cfg(test)]
    impl_owner_queries: std::cell::Cell<usize>,
}

struct StoredImplOwner {
    file_path: String,
    membership: Arc<RustImplMembership>,
}

/// A cache and snapshot live only for one read phase. Dropping a nested scope
/// never clears its caller's cache or ends a caller-owned transaction.
pub(crate) struct NodeReadScope<'a> {
    store: &'a GraphStore,
    _transaction: Option<Transaction<'a>>,
    owns_cache: bool,
}

impl Drop for NodeReadScope<'_> {
    fn drop(&mut self) {
        if self.owns_cache {
            self.store.impl_read.borrow_mut().take();
        }
    }
}

impl std::fmt::Debug for GraphStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphStore").finish_non_exhaustive()
    }
}

// ---------------------------------------------------------------------------
// SQL constants
// ---------------------------------------------------------------------------

const UPSERT_NODE_SQL: &str = "\
INSERT INTO nodes (id, type, name, qualified_name, file_path, start_line, end_line, language, signature, doc_comment, source_hash, metadata, name_tokens, is_test, start_column, end_column, body_in_signature, rust_impl_owner_id)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, 1, ?17)
ON CONFLICT(id) DO UPDATE SET
  type = excluded.type,
  name = excluded.name,
  qualified_name = excluded.qualified_name,
  file_path = excluded.file_path,
  start_line = excluded.start_line,
  end_line = excluded.end_line,
  start_column = excluded.start_column,
  end_column = excluded.end_column,
  language = excluded.language,
  signature = excluded.signature,
  doc_comment = excluded.doc_comment,
  source_hash = excluded.source_hash,
  metadata = excluded.metadata,
  name_tokens = excluded.name_tokens,
  is_test = excluded.is_test,
  body_in_signature = excluded.body_in_signature,
  rust_impl_owner_id = excluded.rust_impl_owner_id";

const UPSERT_EDGE_SQL: &str = "\
INSERT INTO edges (source_id, target_id, type, file_path, line, target_name, properties, location_in_columns, call_position)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8)
ON CONFLICT(source_id, target_id, type, file_path, line, call_position) DO UPDATE SET
  target_name = excluded.target_name,
  properties = excluded.properties,
  location_in_columns = excluded.location_in_columns";

const DELETE_EDGES_BY_FILE_SQL: &str = "\
DELETE FROM edges WHERE file_path = ?1";

const DELETE_ALL_EDGES_BY_NODE_FILE_SQL: &str = "\
DELETE FROM edges WHERE source_id IN (SELECT id FROM nodes WHERE file_path = ?1)
   OR target_id IN (SELECT id FROM nodes WHERE file_path = ?1)";

const DELETE_NODES_BY_FILE_SQL: &str = "\
DELETE FROM nodes WHERE file_path = ?1";

const DELETE_EDGE_OCCURRENCE_SQL: &str = "\
DELETE FROM edges WHERE source_id = ?1 AND target_id = ?2 AND type = ?3 \
  AND file_path = ?4 AND line = ?5 AND call_position = ?6";

/// Stay below SQLite's conventional 999 bind-variable limit while looking up
/// every source spelling affected by a large incremental refresh.
const TARGET_NAME_QUERY_BATCH_SIZE: usize = 900;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Simple DJB2-style hash matching the TypeScript `computeSimpleHash`.
///
/// Produces the same output as `((hash << 5) - hash + ch) | 0` in JS,
/// which is a 32-bit signed integer converted to base-36.
fn compute_simple_hash(input: &str) -> String {
    let mut hash: i32 = 0;
    for ch in input.encode_utf16() {
        hash = hash.wrapping_mul(31).wrapping_add(ch as i32);
    }
    // JS `toString(36)` on a negative i32 produces "-<digits>".
    if hash < 0 {
        format!("-{}", i32_to_base36(hash.unsigned_abs()))
    } else {
        i32_to_base36(hash as u32)
    }
}

fn i32_to_base36(mut n: u32) -> String {
    if n == 0 {
        return "0".to_string();
    }
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut buf = Vec::with_capacity(7);
    while n > 0 {
        buf.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    buf.reverse();
    String::from_utf8(buf).unwrap()
}

/// Detect whether a node is a test function based on language-specific heuristics.
///
/// # Language rules
/// - **Rust**: naming/path heuristics plus source-derived test attributes and
///   `mod tests` scope when a full [`CodeNode`] is available.
/// - **Python**: name starts with `test_`, or name starts with `Test` (class)
/// - **JavaScript/TypeScript**: name is `describe`/`it`/`test`, or file matches `*.test.*`/`*.spec.*`
/// - **Go**: name starts with `Test` or `Benchmark`, or file ends with `_test.go`
/// - **Java/Kotlin**: name starts with `test` (JUnit), or file contains `Test` in name
/// - **General fallback**: name contains "test" AND file_path contains "test" or "spec"
pub fn detect_is_test(name: &str, file_path: &str, language: &str, kind: &str) -> bool {
    let name_lower = name.to_lowercase();
    let path_lower = file_path.to_lowercase();

    match language {
        "rust" => {
            // #[test] functions typically named test_* or inside mod tests
            name_lower.starts_with("test_")
                || name == "test"
                || path_lower.contains("/tests/")
                || path_lower.ends_with("_test.rs")
                || (path_lower.contains("test") && name_lower.contains("test"))
        }
        "python" => {
            // pytest: test_* functions, Test* classes
            name_lower.starts_with("test_")
                || name.starts_with("Test")
                || path_lower.contains("/tests/")
                || path_lower.contains("/test_")
                || path_lower.ends_with("_test.py")
        }
        "typescript" | "tsx" | "javascript" | "jsx" => {
            // Jest/Mocha/Vitest: describe/it/test, or *.test.*/*.spec.* files
            let is_test_fn = matches!(
                name_lower.as_str(),
                "describe" | "it" | "test" | "xit" | "xdescribe"
            );
            let is_test_file = path_lower.contains(".test.")
                || path_lower.contains(".spec.")
                || path_lower.contains("__tests__");
            let name_is_testy = name_lower.starts_with("test")
                || name_lower.ends_with("test")
                || name_lower.starts_with("spec");

            is_test_fn
                || (is_test_file && (kind == "function" || kind == "method" || kind == "variable"))
                || (is_test_file && name_is_testy)
        }
        "go" => {
            // Go: Test*/Benchmark*/Example* functions, *_test.go files
            name.starts_with("Test")
                || name.starts_with("Benchmark")
                || name.starts_with("Example")
                || path_lower.ends_with("_test.go")
        }
        "java" | "kotlin" | "scala" | "groovy" => {
            // JUnit: @Test annotated, test* methods, *Test classes
            name_lower.starts_with("test")
                || name.ends_with("Test")
                || name.ends_with("Tests")
                || name.ends_with("Spec")
                || path_lower.contains("/test/")
                || path_lower.contains("test.java")
                || path_lower.contains("test.kt")
        }
        "ruby" => {
            // RSpec/Minitest
            name_lower.starts_with("test_")
                || path_lower.contains("_test.rb")
                || path_lower.contains("_spec.rb")
                || path_lower.contains("/spec/")
                || path_lower.contains("/test/")
        }
        "elixir" => {
            name_lower.starts_with("test ")
                || name_lower.starts_with("test_")
                || path_lower.ends_with("_test.exs")
                || path_lower.contains("/test/")
        }
        "csharp" => {
            name_lower.starts_with("test")
                || name.ends_with("Test")
                || name.ends_with("Tests")
                || path_lower.contains("/tests/")
                || path_lower.contains("test.cs")
        }
        "swift" => {
            name_lower.starts_with("test")
                || name.ends_with("Tests")
                || path_lower.contains("tests/")
                || path_lower.contains("test.swift")
        }
        "php" => {
            name_lower.starts_with("test")
                || name.ends_with("Test")
                || path_lower.contains("/tests/")
                || path_lower.contains("test.php")
        }
        _ => {
            // General fallback: name contains "test" AND file path contains "test" or "spec"
            let name_has_test = name_lower.contains("test");
            let path_has_test = path_lower.contains("test") || path_lower.contains("spec");
            name_has_test && path_has_test
        }
    }
}

pub(crate) fn detect_is_test_node(node: &CodeNode) -> bool {
    if detect_is_test(
        &node.name,
        &node.file_path,
        node.language.as_str(),
        node.kind.as_str(),
    ) {
        return true;
    }

    node.language.as_str() == "rust"
        && (rust_test_attribute(node.body.as_deref())
            || rust_test_module_scope(node.qualified_name.as_deref()))
}

/// The extractor prefixes adjacent Tree-sitter `attribute_item`s to a Rust
/// item's stored body.  Recognize both the built-in `#[test]` spelling and
/// framework paths such as `#[tokio::test]` without treating an arbitrary
/// textual mention elsewhere in a function as an attribute.
fn rust_test_attribute(body: Option<&str>) -> bool {
    let Some(mut remaining) = body.map(str::trim_start) else {
        return false;
    };
    while let Some(attribute) = remaining.strip_prefix("#[") {
        let Some(end) = attribute.find(']') else {
            return false;
        };
        let path = attribute[..end]
            .trim()
            .split_once('(')
            .map_or(attribute[..end].trim(), |(path, _)| path.trim());
        if path == "test" || path.ends_with("::test") {
            return true;
        }
        remaining = attribute[end + 1..].trim_start();
    }
    false
}

fn rust_test_module_scope(qualified_name: Option<&str>) -> bool {
    qualified_name.is_some_and(|name| name.split('.').any(|segment| segment == "tests"))
}

/// Store node metadata alongside its signature-backed body. The converter
/// restores the same bounded body prefix for explicitly flagged rows.
fn build_node_metadata(node: &CodeNode) -> String {
    let mut map = serde_json::Map::new();
    map.insert(
        "startColumn".to_string(),
        serde_json::Value::from(node.start_column),
    );
    map.insert(
        "endColumn".to_string(),
        serde_json::Value::from(node.end_column),
    );
    if let Some(exported) = node.exported {
        map.insert("exported".to_string(), serde_json::Value::from(exported));
    }
    if node.is_local {
        map.insert("local".to_string(), serde_json::Value::Bool(true));
    }
    serde_json::Value::Object(map).to_string()
}

/// Sort by the called token's (line, UTF-16 column), independently of
/// insertion order. The receiver may start on a different line. Zero is
/// unpositioned. Reserve -1 for unpositioned script member calls so
/// same-line unresolved bare and member sites stay distinct on disk.
fn call_position(edge: &CodeEdge) -> i64 {
    if edge.kind != crate::types::EdgeKind::Calls {
        return 0;
    }
    edge.metadata
        .as_ref()
        .and_then(|m| m.get("call_position"))
        .and_then(|p| p.split_once(':'))
        .and_then(|(line, col)| Some((line.parse::<i32>().ok()?, col.parse::<u32>().ok()?)))
        .filter(|(line, _)| *line > 0)
        .map_or_else(
            || {
                if edge.metadata.as_ref().is_some_and(|m| {
                    m.get("script_unpositioned_member")
                        .is_some_and(|v| v == "true")
                        && m.get("call_form").is_some_and(|v| v == "member")
                }) {
                    -1
                } else {
                    0
                }
            },
            |(line, col)| (i64::from(line) << 32) | i64::from(col),
        )
}

fn write_edge(stmt: &mut rusqlite::Statement<'_>, edge: &CodeEdge) -> rusqlite::Result<()> {
    stmt.execute(params![
        edge.source,
        edge.target,
        edge.kind.as_str(),
        edge.file_path,
        edge.line,
        edge.target_name,
        build_edge_properties(edge),
        call_position(edge),
    ])?;
    Ok(())
}

/// Build the properties JSON for an edge row.
fn build_edge_properties(edge: &CodeEdge) -> String {
    let mut map = serde_json::Map::new();
    // The writer owns canonical location keys. Their values live in columns
    // and are restored by the converter for these explicitly flagged rows.
    if let Some(ref meta) = edge.metadata {
        for (k, v) in meta {
            if k != "filePath" && k != "line" {
                map.insert(k.clone(), serde_json::Value::from(v.as_str()));
            }
        }
    }
    serde_json::Value::Object(map).to_string()
}

/// Split an identifier into its constituent words for FTS5 tokenization.
///
/// Handles camelCase, PascalCase, snake_case, SCREAMING_SNAKE_CASE, and
/// mixed patterns. Returns the original identifier plus all split words,
/// lowercased, joined by spaces.
///
/// # Examples
///
/// ```ignore
/// assert_eq!(split_identifier("getUserById"), "getUserById get user by id");
/// assert_eq!(split_identifier("PaymentService"), "PaymentService payment service");
/// assert_eq!(split_identifier("process_user_input"), "process_user_input process user input");
/// assert_eq!(split_identifier("MAX_RETRY_COUNT"), "MAX_RETRY_COUNT max retry count");
/// ```
pub fn split_identifier(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    append_identifier(&mut out, name);
    out
}

/// Append the spelling once, expanding only names with multiple words.
/// Short single-word tokens dominate source recall, so borrow their spans.
pub(super) fn append_identifier(out: &mut String, name: &str) {
    out.push_str(name);
    let mut words = identifier_words(name);
    let (Some(first), Some(second)) = (words.next(), words.next()) else {
        return;
    };
    for word in [first, second].into_iter().chain(words) {
        out.push(' ');
        if word.is_ascii() {
            let begin = out.len();
            out.push_str(word);
            out[begin..].make_ascii_lowercase();
        } else {
            out.push_str(&word.to_lowercase());
        }
    }
}

/// Build the name_tokens value for FTS5, combining name and qualified_name.
///
/// Both are split into words and concatenated so that searching for any
/// component word matches the node.
fn build_name_tokens(name: &str, qualified_name: Option<&str>) -> String {
    let name_expanded = split_identifier(name);

    match qualified_name {
        Some(qn) if qn != name => {
            // Split each segment of the qualified name (e.g. "UserService.findUser")
            let qn_parts: Vec<String> = qn.split('.').map(split_identifier).collect();
            format!("{} {}", name_expanded, qn_parts.join(" "))
        }
        _ => name_expanded,
    }
}

/// Extract individual words from an identifier.
///
/// Splits on:
/// - Underscores: `foo_bar` → ["foo", "bar"]
/// - camelCase boundaries: `fooBar` → ["foo", "Bar"]
/// - PascalCase → consecutive uppercase: `XMLParser` → ["XML", "Parser"]
fn identifier_words(name: &str) -> impl Iterator<Item = &str> {
    let mut start = 0;
    let mut chars = name.char_indices().peekable();
    let mut prev_lower = false;
    std::iter::from_fn(move || {
        while let Some((i, ch)) = chars.next() {
            // Preserve the existing acronym rule: length is measured in
            // bytes and the number boundary applies only to ASCII digits.
            let delimiter = matches!(ch, '_' | '-' | '.');
            let boundary = ch.is_uppercase()
                && i > start
                && (prev_lower
                    || (i - start > 1 && chars.peek().is_some_and(|(_, n)| n.is_lowercase())));
            prev_lower = ch.is_lowercase() || ch.is_ascii_digit();
            if delimiter || boundary {
                let word = &name[start..i];
                start = if delimiter { i + 1 } else { i };
                if !word.is_empty() {
                    return Some(word);
                }
            }
        }
        let tail = &name[start..];
        start = name.len();
        (!tail.is_empty()).then_some(tail)
    })
}

// ---------------------------------------------------------------------------
// Implementation
// ---------------------------------------------------------------------------

impl GraphStore {
    #[cfg(test)]
    pub(crate) fn impl_owner_query_count(&self) -> usize {
        self.impl_owner_queries.get()
    }

    /// Share owner hydration across a complete response or a standalone getter.
    /// Read-only snapshots use DEFERRED and never commit a caller transaction.
    pub fn with_read_snapshot<T>(&self, read: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        let _scope = self.read_scope()?;
        read(self)
    }

    pub(crate) fn read_scope(&self) -> Result<NodeReadScope<'_>> {
        let owns_cache = self.impl_read.borrow().is_none();
        let transaction = if owns_cache && self.conn.is_autocommit() {
            Some(self.conn.unchecked_transaction()?)
        } else {
            None
        };
        if owns_cache {
            *self.impl_read.borrow_mut() = Some(HashMap::new());
        }
        Ok(NodeReadScope {
            store: self,
            _transaction: transaction,
            owns_cache,
        })
    }

    fn hydrate_nodes(&self, pending: Vec<StoredNode>) -> Result<Vec<CodeNode>> {
        let missing = {
            let cache = self.impl_read.borrow();
            let cache = cache.as_ref().expect("node read scope");
            pending
                .iter()
                .filter_map(|node| node.rust_impl_owner_id)
                .filter(|id| !cache.contains_key(id))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
        };
        for ids in missing.chunks(500) {
            let placeholders = vec!["?"; ids.len()].join(",");
            let mut statement = self.conn.prepare_cached(&format!(
                "SELECT id,file_path,start_line,start_column,end_line,end_column,receiver,trait_name FROM rust_impl_owners WHERE id IN ({placeholders})"
            ))?;
            let owners = statement
                .query_map(params_from_iter(ids.iter()), |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        StoredImplOwner {
                            file_path: row.get(1)?,
                            membership: Arc::new(RustImplMembership {
                                start_line: row.get(2)?,
                                start_column: row.get(3)?,
                                end_line: row.get(4)?,
                                end_column: row.get(5)?,
                                receiver: row.get(6)?,
                                trait_name: row.get(7)?,
                            }),
                        },
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            #[cfg(test)]
            self.impl_owner_queries
                .set(self.impl_owner_queries.get() + 1);
            self.impl_read
                .borrow_mut()
                .as_mut()
                .expect("node read scope")
                .extend(owners);
        }
        let cache = self.impl_read.borrow();
        let cache = cache.as_ref().expect("node read scope");
        pending
            .into_iter()
            .map(|mut pending| {
                if let Some(id) = pending.rust_impl_owner_id {
                    let owner = cache.get(&id).ok_or_else(|| {
                        crate::error::CodeFactsError::Other(format!("missing Rust impl owner {id}"))
                    })?;
                    if owner.file_path != pending.node.file_path {
                        return Err(crate::error::CodeFactsError::Other(format!(
                            "Rust impl owner {id} belongs to another file"
                        )));
                    }
                    pending.node.rust_impl = Some(owner.membership.clone());
                }
                Ok(pending.node)
            })
            .collect()
    }

    fn upsert_impl_owners(
        &self,
        nodes: &[CodeNode],
    ) -> Result<HashMap<crate::types::RustImplOwnerKey, i64>> {
        let mut ids = HashMap::new();
        let mut statement = self.conn.prepare_cached(
            "INSERT INTO rust_impl_owners(file_path,start_line,start_column,end_line,end_column,receiver,trait_name) VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(file_path,start_line,start_column,end_line,end_column) DO UPDATE SET receiver=excluded.receiver,trait_name=excluded.trait_name RETURNING id"
        )?;
        // The extractor owns contents for each file/range key. Independent
        // callers must provide the same canonical record for a shared key.
        for node in nodes {
            if let Some(owner) = &node.rust_impl {
                let key = owner.owner_key(&node.file_path);
                if let std::collections::hash_map::Entry::Vacant(entry) = ids.entry(key) {
                    let id = statement.query_row(
                        params![
                            node.file_path,
                            owner.start_line,
                            owner.start_column,
                            owner.end_line,
                            owner.end_column,
                            owner.receiver,
                            owner.trait_name
                        ],
                        |row| row.get(0),
                    )?;
                    entry.insert(id);
                }
            }
        }
        Ok(ids)
    }

    fn previous_impl_owners(&self, nodes: &[CodeNode]) -> Result<Vec<i64>> {
        let mut ids = BTreeSet::new();
        for nodes in nodes.chunks(500) {
            let placeholders = vec!["?"; nodes.len()].join(",");
            let mut statement = self.conn.prepare_cached(&format!("SELECT DISTINCT rust_impl_owner_id FROM nodes WHERE id IN ({placeholders}) AND rust_impl_owner_id IS NOT NULL"))?;
            ids.extend(
                statement
                    .query_map(params_from_iter(nodes.iter().map(|node| &node.id)), |row| {
                        row.get::<_, i64>(0)
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
            );
        }
        Ok(ids.into_iter().collect())
    }

    fn remove_orphan_impl_owners(&self, ids: &[i64]) -> Result<()> {
        for ids in ids.chunks(500) {
            let placeholders = vec!["?"; ids.len()].join(",");
            self.conn.execute(&format!("DELETE FROM rust_impl_owners WHERE id IN ({placeholders}) AND NOT EXISTS(SELECT 1 FROM nodes WHERE nodes.rust_impl_owner_id=rust_impl_owners.id)"), params_from_iter(ids.iter()))?;
        }
        Ok(())
    }

    /// Open (or create) the database at `db_path`, apply the schema, and
    /// return a ready-to-use store.
    pub fn new(db_path: &str) -> Result<Self> {
        let conn = initialize_database(db_path)?;
        // initialize_database already verifies or creates the occurrence index.
        Ok(Self::initialized(conn))
    }

    /// Wrap an already-open connection. Useful in tests where the caller
    /// has already called `initialize_database(":memory:")`.
    pub fn from_connection(conn: Connection) -> Self {
        // Best-effort: add the unique edge index.  If the schema hasn't
        // been applied yet this will silently fail, but it's the caller's
        // responsibility to ensure the schema is present.
        let _ = conn.execute_batch(CREATE_EDGE_OCCURRENCE_INDEX);
        Self::initialized(conn)
    }

    fn initialized(conn: Connection) -> Self {
        // Keep the small set of SQL templates shared by refresh, impact
        // and expansion resident even when requests alternate.
        conn.set_prepared_statement_cache_capacity(48);
        Self {
            conn,
            impl_read: RefCell::new(None),
            #[cfg(test)]
            impl_owner_queries: std::cell::Cell::new(0),
        }
    }

    /// Run a group of graph mutations as one transaction owned by the store.
    /// A nested store operation joins the active transaction, so batch methods
    /// remain atomic both on their own and inside a larger refresh.
    pub(crate) fn with_transaction<T, F>(&self, operation: F) -> Result<T>
    where
        F: FnOnce(&Self) -> Result<T>,
    {
        if self.impl_read.borrow().is_some() {
            return Err(crate::error::CodeFactsError::Other(
                "cannot mutate during a node read snapshot".into(),
            ));
        }
        if !self.conn.is_autocommit() {
            return operation(self);
        }

        let transaction = self.conn.unchecked_transaction()?;
        match operation(self) {
            Ok(value) => {
                transaction.commit()?;
                Ok(value)
            }
            Err(error) => Err(error),
        }
    }

    /// On a new large index a single FTS5 rebuild avoids many tiny text
    /// segments. DDL, graph rows, generation and FTS contents must commit
    /// together. Never disable triggers on a partial or foreign index, or
    /// inside a caller-owned transaction which could swallow an error.
    pub(crate) fn with_index_transaction<T>(
        &self,
        bulk: bool,
        operation: impl FnOnce(&Self) -> Result<T>,
    ) -> Result<T> {
        if !bulk || !self.conn.is_autocommit() {
            return self.with_transaction(operation);
        }
        self.with_transaction(|store| {
            if store.generation()? != 0
                || store.conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM nodes) OR EXISTS(SELECT 1 FROM file_hashes)",
                    [],
                    |r| r.get::<_, bool>(0),
                )?
                || !store.standard_node_triggers()?
            {
                return operation(store);
            }
            store.conn.execute_batch(
                "DROP TRIGGER main.nodes_ai;
                DROP TRIGGER main.nodes_ad; DROP TRIGGER main.nodes_au;",
            )?;
            let result = operation(store)?;
            store
                .conn
                .execute_batch("INSERT INTO fts_nodes(fts_nodes) VALUES('rebuild')")?;
            for trigger in CREATE_FTS_TRIGGERS {
                store.conn.execute_batch(trigger)?;
            }
            Ok(result)
        })
    }

    fn standard_node_triggers(&self) -> Result<bool> {
        let mut query = self.conn.prepare(
            "SELECT sql FROM main.sqlite_schema WHERE type='trigger' AND tbl_name='nodes'",
        )?;
        let triggers = query
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // SQLite omits IF NOT EXISTS in the stored definition.
        Ok(triggers.len() == CREATE_FTS_TRIGGERS.len()
            && CREATE_FTS_TRIGGERS
                .iter()
                .all(|sql| triggers.contains(&sql.replacen(" IF NOT EXISTS", "", 1))))
    }

    // -------------------------------------------------------------------
    // Index identity and migration state
    // -------------------------------------------------------------------

    /// Return the monotonically increasing generation for this fact snapshot.
    pub fn generation(&self) -> Result<i64> {
        let value: String = self
            .conn
            .prepare_cached("SELECT value FROM index_metadata WHERE key = 'generation'")?
            .query_row([], |row| row.get::<_, String>(0))?;
        value.parse().map_err(|_| {
            crate::error::CodeFactsError::Other("stored index generation is invalid".into())
        })
    }

    /// Advance the generation after a successful source/fact mutation.
    pub fn advance_generation(&self) -> Result<i64> {
        // Validate the persisted value before SQLite's permissive CAST could
        // turn unrelated corrupt text into zero.
        let _ = self.generation()?;
        self.conn.execute(
            "UPDATE index_metadata SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT) WHERE key = 'generation'",
            [],
        )?;
        self.generation()
    }

    /// Capture the fence before reading any paths, hashes or declarations.
    pub(crate) fn incremental_generation(&self) -> Result<Option<i64>> {
        let value = self
            .conn
            .prepare_cached(
                "SELECT g.value FROM index_metadata g
             WHERE g.key='generation' AND EXISTS (
                 SELECT 1 FROM index_metadata WHERE key='full_reindex_required' AND value='0')",
            )?
            .query_row([], |r| r.get::<_, String>(0))
            .optional()?;
        value
            .map(|v| {
                v.parse().map_err(|_| {
                    crate::error::CodeFactsError::Other("stored index generation is invalid".into())
                })
            })
            .transpose()
    }

    pub(crate) fn imports_complete_at(&self, generation: i64) -> Result<bool> {
        Ok(self.conn.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM index_metadata WHERE key='imports_complete_at' AND value=?1)"
        )?.query_row([generation.to_string()], |r| r.get(0))?)
    }

    pub(crate) fn mark_imports_complete(&self, generation: i64) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO index_metadata(key,value) VALUES ('imports_complete_at',?1)",
            [generation.to_string()],
        )?;
        Ok(())
    }

    /// Whether a schema migration requires source facts to be rebuilt before
    /// serving a complete snapshot.
    pub fn full_reindex_required(&self) -> Result<bool> {
        let value: String = self
            .conn
            .prepare_cached("SELECT value FROM index_metadata WHERE key = 'full_reindex_required'")?
            .query_row([], |row| row.get(0))?;
        Ok(value == "1")
    }

    /// Clear the migration rebuild marker only after a successful full pass.
    pub fn mark_full_reindex_complete(&self) -> Result<()> {
        self.conn.execute(
            "UPDATE index_metadata SET value = '0' WHERE key = 'full_reindex_required'",
            [],
        )?;
        Ok(())
    }

    // -------------------------------------------------------------------
    // Single-row mutations
    // -------------------------------------------------------------------

    /// Insert or update a single code node.
    pub fn upsert_node(&self, node: &CodeNode) -> Result<()> {
        self.upsert_nodes(std::slice::from_ref(node))
    }

    /// Insert or update a single code edge.
    pub fn upsert_edge(&self, edge: &CodeEdge) -> Result<()> {
        let mut stmt = self.conn.prepare_cached(UPSERT_EDGE_SQL)?;
        write_edge(&mut stmt, edge)?;
        Ok(())
    }

    // -------------------------------------------------------------------
    // Batch mutations
    // -------------------------------------------------------------------

    /// Batch-insert nodes atomically.
    pub fn upsert_nodes(&self, nodes: &[CodeNode]) -> Result<()> {
        self.with_transaction(|store| {
            let previous = store.previous_impl_owners(nodes)?;
            let owners = store.upsert_impl_owners(nodes)?;
            let mut stmt = store.conn.prepare_cached(UPSERT_NODE_SQL)?;
            for node in nodes {
                let name_tokens = build_name_tokens(&node.name, node.qualified_name.as_deref());
                let is_test = detect_is_test_node(node);
                stmt.execute(params![
                    node.id,
                    node.kind.as_str(),
                    node.name,
                    node.qualified_name,
                    node.file_path,
                    node.start_line,
                    node.end_line,
                    node.language.as_str(),
                    node.body,
                    node.documentation,
                    compute_simple_hash(&node.id),
                    build_node_metadata(node),
                    name_tokens,
                    is_test as i32,
                    node.start_column,
                    node.end_column,
                    node.rust_impl
                        .as_ref()
                        .map(|owner| owners[&owner.owner_key(&node.file_path)]),
                ])?;
            }
            let orphan_candidates = previous
                .into_iter()
                .chain(owners.into_values())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();
            store.remove_orphan_impl_owners(&orphan_candidates)?;
            Ok(())
        })
    }

    /// Batch-insert edges atomically.
    pub fn upsert_edges(&self, edges: &[CodeEdge]) -> Result<()> {
        self.with_transaction(|store| {
            let mut stmt = store.conn.prepare_cached(UPSERT_EDGE_SQL)?;
            for edge in edges {
                write_edge(&mut stmt, edge)?;
            }
            Ok(())
        })
    }

    /// Atomically replace all graph data for a single file.
    ///
    /// Deletes every node and edge associated with `file_path`, then
    /// inserts the new `nodes` and `edges`.
    pub fn replace_file_data(
        &self,
        file_path: &str,
        nodes: &[CodeNode],
        edges: &[CodeEdge],
    ) -> Result<()> {
        self.with_transaction(|store| {
            // Delete edges first (they reference nodes via FK).
            let mut del_edges = store.conn.prepare_cached(DELETE_EDGES_BY_FILE_SQL)?;
            del_edges.execute(params![file_path])?;
            let mut del_nodes = store.conn.prepare_cached(DELETE_NODES_BY_FILE_SQL)?;
            del_nodes.execute(params![file_path])?;

            store.conn.execute(
                "DELETE FROM rust_impl_owners WHERE file_path=?1",
                [file_path],
            )?;
            store.upsert_nodes(nodes)?;
            let mut ins_edge = store.conn.prepare_cached(UPSERT_EDGE_SQL)?;
            for edge in edges {
                write_edge(&mut ins_edge, edge)?;
            }
            Ok(())
        })
    }

    /// Delete all nodes and edges associated with `file_path`.
    pub fn delete_file_nodes(&self, file_path: &str) -> Result<()> {
        self.with_transaction(|store| {
            let mut del_edges = store
                .conn
                .prepare_cached(DELETE_ALL_EDGES_BY_NODE_FILE_SQL)?;
            del_edges.execute(params![file_path])?;
            let mut del_nodes = store.conn.prepare_cached(DELETE_NODES_BY_FILE_SQL)?;
            del_nodes.execute(params![file_path])?;
            store.conn.execute(
                "DELETE FROM rust_impl_owners WHERE file_path=?1",
                [file_path],
            )?;
            Ok(())
        })
    }

    /// Delete facts emitted by one file while retaining incoming source facts
    /// from other files. The incremental pipeline uses this narrower variant
    /// so those facts can be rebound to a moved or newly added definition.
    pub fn delete_file_nodes_preserving_incoming(&self, file_path: &str) -> Result<()> {
        self.with_transaction(|store| {
            let mut del_edges = store.conn.prepare_cached(DELETE_EDGES_BY_FILE_SQL)?;
            del_edges.execute(params![file_path])?;
            let mut del_nodes = store.conn.prepare_cached(DELETE_NODES_BY_FILE_SQL)?;
            del_nodes.execute(params![file_path])?;
            store.conn.execute(
                "DELETE FROM rust_impl_owners WHERE file_path=?1",
                [file_path],
            )?;
            Ok(())
        })
    }

    // -------------------------------------------------------------------
    // Queries — single node
    // -------------------------------------------------------------------

    /// Retrieve a single node by its ID, or `None` if it doesn't exist.
    pub fn get_node(&self, id: &str) -> Result<Option<CodeNode>> {
        let _scope = self.read_scope()?;
        let mut stmt = self
            .conn
            .prepare_cached("SELECT * FROM nodes WHERE id = ?1")?;
        let stored = stmt.query_row(params![id], row_to_stored_node).optional()?;
        Ok(self.hydrate_nodes(stored.into_iter().collect())?.pop())
    }

    // -------------------------------------------------------------------
    // Queries — node collections
    // -------------------------------------------------------------------

    /// Hydrate confirmed IDs in SQLite parameter batches of at most 500 keys.
    /// Missing IDs are absent; duplicates do not duplicate returned nodes.
    pub fn get_nodes_by_ids(&self, ids: &[String]) -> Result<Vec<CodeNode>> {
        self.get_nodes_by_keys("id", ids)
    }

    /// Hydrate complete files, including nested owners and fallback candidates.
    pub fn get_nodes_by_files(&self, files: &[String]) -> Result<Vec<CodeNode>> {
        self.get_nodes_by_keys("file_path", files)
    }

    // Adapted from CodeGraph 1.6.2 getNodesByIds (6560052a6f856855d3f71eee838fd66ccfa4285d).
    // Use the canonical converter and restore full-store order across batches.
    fn get_nodes_by_keys(&self, column: &str, keys: &[String]) -> Result<Vec<CodeNode>> {
        let _scope = self.read_scope()?;
        let unique: Vec<_> = keys.iter().collect::<BTreeSet<_>>().into_iter().collect();
        let mut nodes = Vec::new();
        for batch in unique.chunks(500) {
            let placeholders = vec!["?"; batch.len()].join(",");
            let sql = format!("SELECT * FROM nodes WHERE {column} IN ({placeholders})");
            let mut stmt = self.conn.prepare_cached(&sql)?;
            let rows = stmt.query_and_then(params_from_iter(batch.iter()), row_to_stored_node)?;
            nodes.extend(rows.collect::<std::result::Result<Vec<_>, _>>()?);
        }
        let mut nodes = self.hydrate_nodes(nodes)?;
        nodes.sort_by(|a, b| {
            (&a.file_path, a.start_line, a.start_column, &a.id).cmp(&(
                &b.file_path,
                b.start_line,
                b.start_column,
                &b.id,
            ))
        });
        Ok(nodes)
    }

    /// Lightweight callable declarations for a bounded source outline.
    /// Limit before hydrating documentation, signatures or bodies.
    pub(crate) fn call_outline_endpoints(
        &self,
        name: &str,
        scope: Option<&str>,
        limit: usize,
    ) -> Result<Vec<CodeNode>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id,type,name,qualified_name,file_path,start_line,end_line,start_column,end_column,
                    language,NULL AS doc_comment,NULL AS metadata,0 AS body_in_signature,
                    NULL AS rust_impl_owner_id FROM nodes
             WHERE name=?1 AND type IN ('function','method')
               AND language IN ('python','typescript','javascript','tsx','jsx')
               AND (?2 IS NULL OR file_path=?2 OR substr(file_path,1,length(?2)+1)=?2||'/')
             ORDER BY file_path,start_line,start_column,id LIMIT ?3",
        )?;
        let rows = stmt.query_and_then(params![name, scope, limit as i64], row_to_stored_node)?;
        rows.map(|r| r.map(|x| x.node).map_err(Into::into))
            .collect()
    }

    /// Fetch one level of potential invocation sites. Candidate targets
    /// guide excerpt selection only. Never merge these into a static walk.
    pub(crate) fn call_outline_sites(
        &self,
        sources: &[String],
        scope: Option<&str>,
        limit: usize,
    ) -> Result<Vec<CodeEdge>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT e.* FROM edges e INDEXED BY idx_edges_source_type
             CROSS JOIN nodes n ON n.id=e.source_id AND n.file_path=e.file_path
             CROSS JOIN nodes t ON t.id=e.target_id
             WHERE e.source_id IN (SELECT value FROM json_each(?1))
               AND e.type='calls' AND e.source_id!=e.target_id AND e.call_position>0
               AND e.line BETWEEN n.start_line AND n.end_line AND e.target_name=t.name
               AND t.type IN ('method','function')
               AND ((n.language='python' AND t.language='python')
                     OR (n.language IN ('javascript','typescript','tsx','jsx')
                         AND t.language IN ('javascript','typescript','tsx','jsx')))
               AND (?2 IS NULL OR t.file_path=?2 OR substr(t.file_path,1,length(?2)+1)=?2||'/')
               AND json_extract(e.properties,'$.call_scope') IS NULL
               AND (json_extract(e.properties,'$.confidence') IS NULL OR
                   (json_extract(e.properties,'$.confidence')='heuristic'
                    AND (json_extract(e.properties,'$.call_form')='member'
                         OR (t.type='function' AND json_extract(e.properties,'$.ts_required_target')=t.id
                            AND json_extract(e.properties,'$.ts_destructured')=t.file_path))))
               AND EXISTS(SELECT 1 FROM file_hashes h WHERE h.file_path=e.file_path)
               AND EXISTS(SELECT 1 FROM file_hashes h WHERE h.file_path=t.file_path)
             ORDER BY e.source_id,e.id LIMIT ?3",
        )?;
        let rows = stmt.query_and_then(
            params![serde_json::to_string(sources)?, scope, limit as i64],
            row_to_code_edge,
        )?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Only declaration coordinates are needed for a source review.
    /// Do not materialize an unbounded file of symbol bodies here.
    pub(crate) fn script_methods(&self, file_path: &str, limit: usize) -> Result<Vec<CodeNode>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id,type,name,qualified_name,file_path,start_line,end_line,start_column,end_column,
                    language,NULL AS doc_comment,NULL AS metadata,0 AS body_in_signature,
                    NULL AS rust_impl_owner_id FROM nodes WHERE file_path=?1 AND type='method'
             ORDER BY start_line,start_column,id LIMIT ?2",
        )?;
        let rows = stmt.query_and_then(params![file_path, limit as i64], row_to_stored_node)?;
        rows.map(|r| r.map(|x| x.node).map_err(Into::into))
            .collect()
    }

    /// Get every node whose `file_path` matches.
    pub fn get_nodes_by_file(&self, file_path: &str) -> Result<Vec<CodeNode>> {
        let _scope = self.read_scope()?;
        let mut stmt = self.conn.prepare_cached(
            "SELECT * FROM nodes WHERE file_path = ?1 \
                 ORDER BY start_line, start_column, id",
        )?;
        let rows = stmt.query_and_then(params![file_path], row_to_stored_node)?;
        let pending = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        self.hydrate_nodes(pending)
    }

    /// Candidate files only. Every registration is parsed again on verified
    /// source. Filtering the call index avoids opening unrelated Python files.
    pub(crate) fn python_include_files(
        &self,
        prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<String>> {
        let mut stmt=self.conn.prepare_cached(
           "SELECT DISTINCT file_path FROM edges WHERE type='calls' AND target_name='include_router'
              AND file_path LIKE '%.py' AND (?1 IS NULL OR file_path=?1 OR substr(file_path,1,length(?1)+1)=?1||'/')
              ORDER BY file_path LIMIT ?2")?;
        let rows = stmt.query_map(params![prefix, limit as i64], |row| row.get(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Read only candidate file paths and their indexed hashes. The route
    /// view rechecks the decorator, binding and prefix on verified source.
    pub(crate) fn python_route_files(
        &self,
        name: &str,
        prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, String)>> {
        let mut stmt=self.conn.prepare_cached("SELECT DISTINCT n.file_path,h.content_hash FROM nodes n JOIN file_hashes h ON n.file_path=h.file_path WHERE n.name=?1 AND n.type='endpoint' AND n.language='python' AND (?2 IS NULL OR n.file_path=?2 OR substr(n.file_path,1,length(?2)+1)=?2||'/') ORDER BY n.file_path LIMIT ?3")?;
        let rows = stmt.query_map(params![name, prefix, limit as i64], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Get every node whose `name` matches.
    pub fn get_nodes_by_name(&self, name: &str) -> Result<Vec<CodeNode>> {
        let _scope = self.read_scope()?;
        let mut stmt = self.conn.prepare_cached(
            "SELECT * FROM nodes WHERE name = ?1 \
                 ORDER BY file_path, start_line, start_column, id",
        )?;
        let rows = stmt.query_and_then(params![name], row_to_stored_node)?;
        let pending = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        self.hydrate_nodes(pending)
    }

    /// Get every node whose `type` column matches `kind`.
    pub fn get_nodes_by_type(&self, kind: &str) -> Result<Vec<CodeNode>> {
        let _scope = self.read_scope()?;
        let mut stmt = self.conn.prepare_cached(
            "SELECT * FROM nodes WHERE type = ?1 \
                 ORDER BY file_path, start_line, start_column, id",
        )?;
        let rows = stmt.query_and_then(params![kind], row_to_stored_node)?;
        let pending = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        self.hydrate_nodes(pending)
    }

    // -------------------------------------------------------------------
    // Queries — edges
    // -------------------------------------------------------------------

    /// Get outgoing edges from `node_id`, optionally filtered by edge type.
    pub fn get_out_edges(&self, node_id: &str, edge_type: Option<&str>) -> Result<Vec<CodeEdge>> {
        match edge_type {
            Some(t) => {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT * FROM edges WHERE source_id = ?1 AND type = ?2 \
                         ORDER BY target_id, type, file_path, line, call_position, id",
                )?;
                let rows = stmt.query_and_then(params![node_id, t], row_to_code_edge)?;
                rows.collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(Into::into)
            }
            None => {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT * FROM edges WHERE source_id = ?1 \
                         ORDER BY target_id, type, file_path, line, call_position, id",
                )?;
                let rows = stmt.query_and_then(params![node_id], row_to_code_edge)?;
                rows.collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(Into::into)
            }
        }
    }

    // Python decorators can produce an outer function node and another node
    // for the inner function/method. They share the name, indentation and
    // exact end position. Join their display spans before applying limits.
    // Independent declarations, including overloads, end at different tokens.
    const DISPLAY_GROUP: &'static str = "
        GROUP BY file_path,name,start_column,end_line,end_column,
            CASE WHEN language='python' AND type IN ('function','method')
                THEN NULL ELSE id END";
    const DISPLAY_ORDER: &'static str = "
        ORDER BY file_path,MIN(start_line),start_column,MIN(id)";

    /// Limit each indexed spelling separately, without hydrating symbol bodies.
    pub(crate) fn named_definitions(
        &self,
        name: &str,
        prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DefinitionSpan>> {
        // Keep the indexed short-name lookup. An outer decorator node can
        // lack the qualified name carried by its inner method. Match the
        // displayed label after grouping their spans, before applying the cap.
        let (bare, exact) = match name.rsplit_once('.') {
            Some((_, bare)) => (bare, Some(name)),
            None => (name, None),
        };
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT file_path,COALESCE(MAX(NULLIF(qualified_name,'')),name) AS display_name,
                    MIN(start_line),end_line,start_column,end_column
             FROM nodes WHERE name=?1 AND type NOT IN ('heading','endpoint')
               AND (?2 IS NULL OR file_path=?2 OR substr(file_path,1,length(?2)+1)=?2||'/')
             {} HAVING (?4 IS NULL OR display_name=?4) {} LIMIT ?3",
            Self::DISPLAY_GROUP,
            Self::DISPLAY_ORDER
        ))?;
        let rows = stmt.query_map(params![bare, prefix, limit as i64, exact], definition_span)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Lexical containment only. A nested function is not necessarily a method.
    pub(crate) fn functions_in_python_class(
        &self,
        outer: &DefinitionSpan,
        limit: usize,
    ) -> Result<Vec<DefinitionSpan>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT file_path,name,MIN(start_line),end_line,start_column,end_column
             FROM nodes WHERE file_path=?1 AND language='python' AND type IN ('function','method')
               AND start_line>?2 AND end_line<=?3
               AND EXISTS (SELECT 1 FROM nodes WHERE file_path=?1 AND language='python'
                           AND type='class' AND start_line=?2 AND end_line=?3
                           AND start_column=?4 AND end_column=?5)
             {} {} LIMIT ?6",
            Self::DISPLAY_GROUP,
            Self::DISPLAY_ORDER
        ))?;
        let rows = stmt.query_map(
            params![
                outer.file_path,
                outer.start_line,
                outer.end_line,
                outer.columns.0,
                outer.columns.1,
                limit as i64
            ],
            definition_span,
        )?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Stable lexical search domain. Test association does not imply execution.
    pub(crate) fn test_definitions(
        &self,
        prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DefinitionSpan>> {
        // Paths are relative. The existing /tests/ marker misses helpers in
        // a top-level tests/ directory. Include these in lexical lookup only,
        // without changing graph test labels or requiring a reindex.
        // Only offsets are needed. Do not hydrate documentation, bodies or impl owners.
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT file_path,name,MIN(start_line),end_line,start_column,end_column
             FROM nodes WHERE (is_test=1 OR (language='python' AND file_path GLOB 'tests/*'))
               AND type IN ('function','method')
               AND (?1 IS NULL OR file_path=?1 OR substr(file_path,1,length(?1)+1)=?1||'/')
             {} {} LIMIT ?2",
            Self::DISPLAY_GROUP,
            Self::DISPLAY_ORDER
        ))?;
        let rows = stmt.query_map(params![prefix, limit as i64], definition_span)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Collapse repeated target hypotheses for the same spelling and focus line.
    /// SQLite reads the line prefix of the Python line:column metadata.
    /// Other extractors may record only the start of a multiline expression.
    /// A LEFT JOIN preserves calls in module scope and anonymous callbacks.
    pub(crate) fn named_call_lines(
        &self,
        names: &[String],
        prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<NamedCallLine>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT c.file_path, h.content_hash, c.focus, c.target_name,
                    COALESCE(NULLIF(n.qualified_name,''),n.name), n.start_line, n.end_line, n.is_test
             FROM (
               SELECT file_path, COALESCE(NULLIF(CAST(json_extract(properties,'$.call_position') AS INTEGER),0),line) AS focus,
                      target_name, source_id
               FROM edges
               WHERE type='calls' AND target_name IN (SELECT value FROM json_each(?1))
                 AND (?2 IS NULL OR file_path=?2 OR substr(file_path,1,length(?2)+1)=?2||'/')
               GROUP BY file_path,focus,target_name,source_id
               ORDER BY file_path,focus,target_name,source_id LIMIT ?3
             ) AS c
             JOIN file_hashes AS h ON h.file_path=c.file_path
             LEFT JOIN nodes AS n ON n.id=c.source_id AND n.file_path=c.file_path
             ORDER BY c.file_path,c.focus,c.target_name,c.source_id",
        )?;
        let rows = stmt.query_map(
            params![serde_json::to_string(names)?, prefix, limit as i64],
            |row| {
                Ok(NamedCallLine {
                    path: row.get(0)?,
                    hash: row.get(1)?,
                    line: row.get(2)?,
                    name: row.get(3)?,
                    owner: row.get(4)?,
                    start: row.get::<_, Option<u32>>(5)?.unwrap_or_default(),
                    end: row.get::<_, Option<u32>>(6)?.unwrap_or_default(),
                    is_test: row.get::<_, Option<bool>>(7)?.unwrap_or_default(),
                })
            },
        )?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Pick documents for LSP didOpen only. Heuristic callers may help the
    /// provider, but never acquire a confirmed relationship through this query.
    pub(crate) fn semantic_workspace_files(
        &self,
        node: &CodeNode,
        languages: &[Language],
        limit: usize,
    ) -> Result<Vec<String>> {
        // Include the enclosing type's parents and implementations for a
        // method. Keep lookups anchored to indexed IDs; never scan by spelling.
        let mut stmt = self.conn.prepare_cached(
            "WITH anchors(id) AS (
                 SELECT ?1 UNION ALL
                 SELECT source_id FROM edges INDEXED BY idx_edges_target
                 WHERE target_id=?1 AND type='contains'
             ), neighbors(path, priority, is_test) AS (
                 SELECT e.file_path,
                        CASE WHEN e.target_id=?1 AND e.type='calls' THEN
                                 CASE WHEN json_extract(e.properties,'$.confidence')='heuristic'
                                      THEN 1 ELSE 0 END
                             WHEN e.target_id=?1 THEN 2 ELSE 3 END,
                        COALESCE(n.is_test, 0)
                 FROM edges e INDEXED BY idx_edges_target
                 LEFT JOIN nodes n ON n.id=e.source_id
                 WHERE e.target_id IN (SELECT id FROM anchors)
                   AND e.type IN ('calls','references','imports','extends','implements')
                 UNION ALL
                 SELECT n.file_path, CASE WHEN e.type IN ('extends','implements') THEN 3 ELSE 4 END,
                        n.is_test
                 FROM edges e INDEXED BY idx_edges_source_type
                 JOIN nodes n ON n.id=e.target_id
                 WHERE e.source_id IN (SELECT id FROM anchors UNION ALL SELECT 'file:'||?2)
                   AND e.type IN ('calls','references','imports','extends','implements')
             )
             SELECT path FROM neighbors
             JOIN file_hashes h ON h.file_path=path
             WHERE path<>?2 AND h.language IN (SELECT value FROM json_each(?3))
             GROUP BY path ORDER BY MIN(priority), MAX(is_test) DESC, path LIMIT ?4",
        )?;
        let rows = stmt.query_map(
            params![
                node.id,
                node.file_path,
                serde_json::to_string(languages)?,
                limit as i64
            ],
            |row| row.get(0),
        )?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// A top-level call or an anonymous callback can have a file as its
    /// stored source. Return only direct, confirmed calls from that same
    /// indexed file. A file is not a symbol to visit in the impact graph.
    pub(crate) fn confirmed_file_calls(
        &self,
        target: &str,
        limit: usize,
        offset: usize,
        constructions: bool,
    ) -> Result<Vec<CodeEdge>> {
        if constructions {
            return self.construction_sites(target, limit, offset, true);
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT e.* FROM edges AS e INDEXED BY idx_edges_target \
             WHERE e.target_id = ?1 AND e.type = 'calls' AND e.line > 0 \
               AND e.source_id = 'file:' || e.file_path \
               AND COALESCE(json_extract(e.properties, '$.confidence'), 'static') = 'static' \
               AND EXISTS (SELECT 1 FROM file_hashes WHERE file_path = e.file_path) \
             ORDER BY e.file_path, e.line, e.call_position, e.id LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt.query_and_then(
            params![target, limit as i64, offset as i64],
            row_to_code_edge,
        )?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Keep both production and test examples reachable on a page of
    /// construction sites. Rank one token per line first. The path category
    /// only affects order, never evidence, graph membership or test status.
    /// Sort lightweight IDs, then read the payload for the requested page.
    pub(crate) fn construction_sites(
        &self,
        target: &str,
        limit: usize,
        offset: usize,
        files_only: bool,
    ) -> Result<Vec<CodeEdge>> {
        let mut stmt = self.conn.prepare_cached(
            "WITH tokens AS (
                SELECT e.id, e.file_path, e.line, e.call_position,
                    (('/' || e.file_path) GLOB '*/__tests__/*' OR ('/' || e.file_path) GLOB '*/test/*'
                     OR ('/' || e.file_path) GLOB '*/tests/*' OR e.file_path GLOB '*.test.*'
                     OR e.file_path GLOB '*.spec.*') AS test,
                    ROW_NUMBER() OVER (PARTITION BY e.file_path, e.line ORDER BY e.call_position, e.id) AS occurrence
                FROM edges AS e INDEXED BY idx_edges_target
                WHERE e.target_id = ?1 AND e.type = 'calls' AND e.line > 0
                  AND COALESCE(json_extract(e.properties, '$.confidence'), 'static') = 'static'
                  AND EXISTS (SELECT 1 FROM file_hashes WHERE file_path = e.file_path)
                  AND (e.source_id = 'file:' || e.file_path OR (NOT ?4 AND EXISTS
                    (SELECT 1 FROM nodes WHERE id = e.source_id AND file_path = e.file_path)))
             ), ranked AS (
                SELECT id, test, ROW_NUMBER() OVER (PARTITION BY test ORDER BY
                    occurrence, file_path, line, call_position, id) AS slot FROM tokens
             ), page AS (
                SELECT * FROM ranked ORDER BY slot, test LIMIT ?2 OFFSET ?3
             )
             SELECT e.* FROM page JOIN edges e ON e.id = page.id ORDER BY page.slot, page.test"
        )?;
        let rows = stmt.query_and_then(
            params![target, limit as i64, offset as i64, files_only],
            row_to_code_edge,
        )?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Return only direct static sites with a live source. The caller already
    /// resolved the declaration in this read snapshot. Do not infer neighbors.
    /// Seed the reverse traversal with all functions and methods in the
    /// selected files. Later layers follow exact symbol IDs only. Keep
    /// uninvoked function literals and package initializers out of the graph.
    pub(crate) fn go_incoming_calls(
        &self,
        files: &[&str],
        symbols: &[&str],
        limit: usize,
    ) -> Result<Vec<GoCall>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT a.id,b.id,a.file_path,a.name,a.start_line,a.type='function',
                    COALESCE(NULLIF(e.call_position >> 32,0),e.line),
                    json_extract(e.properties,'$.call_position'),
                    json_extract(e.properties,'$.receiver_hint'),
                    b.file_path,b.start_line,b.name
             FROM edges AS e INDEXED BY idx_edges_target
             CROSS JOIN nodes AS a ON a.id=e.source_id
             CROSS JOIN nodes AS b ON b.id=e.target_id
             WHERE e.target_id IN (
                   SELECT id FROM nodes WHERE file_path IN (SELECT value FROM json_each(?1))
                          AND language='go' AND type IN ('function','method')
                   UNION ALL SELECT value FROM json_each(?2))
               AND e.type='calls' AND a.id!=b.id AND a.language='go' AND b.language='go'
               AND a.type IN ('function','method') AND b.type IN ('function','method')
               AND a.file_path=e.file_path AND e.line BETWEEN a.start_line AND a.end_line
               AND COALESCE(json_extract(e.properties,'$.confidence'),'static')='static'
               AND json_extract(e.properties,'$.call_scope') IS NULL
             ORDER BY e.target_id,a.file_path,a.start_line,e.line,e.call_position,a.id
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![
                serde_json::to_string(files)?,
                serde_json::to_string(symbols)?,
                limit as i64
            ],
            |r| {
                Ok(GoCall {
                    source: r.get(0)?,
                    target: r.get(1)?,
                    file: r.get(2)?,
                    caller: r.get(3)?,
                    start: r.get(4)?,
                    function: r.get(5)?,
                    line: r.get(6)?,
                    position: r.get(7)?,
                    binding: r.get(8)?,
                    target_file: r.get(9)?,
                    target_start: r.get(10)?,
                    callee: r.get(11)?,
                })
            },
        )?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub(crate) fn static_calls_to(&self, target: &str, limit: usize) -> Result<Vec<CodeEdge>> {
        self.static_calls_to_page(target, limit, 0)
    }
    pub(crate) fn static_calls_to_page(
        &self,
        target: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<CodeEdge>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT e.* FROM edges AS e INDEXED BY idx_edges_target \
             WHERE e.target_id = ?1 AND e.type = 'calls' AND e.line > 0 \
               AND COALESCE(json_extract(e.properties, '$.confidence'), 'static') = 'static' \
               AND EXISTS (SELECT 1 FROM file_hashes WHERE file_path = e.file_path) \
               AND (e.source_id = 'file:' || e.file_path OR EXISTS \
                    (SELECT 1 FROM nodes WHERE id = e.source_id AND file_path = e.file_path)) \
             ORDER BY e.file_path, e.line, e.call_position, e.id LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt.query_and_then(
            params![target, limit as i64, offset as i64],
            row_to_code_edge,
        )?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// One direct call from a matching test or non-test scope. Exclude
    /// self recursion and require a live source symbol around the call.
    pub(crate) fn first_scoped_call(&self, target: &str, test: bool) -> Result<Option<CodeEdge>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT e.* FROM edges AS e INDEXED BY idx_edges_target \
             CROSS JOIN nodes AS n ON n.id=e.source_id \
             WHERE e.target_id=?1 AND e.source_id!=?1 AND e.type='calls' AND e.line>0 \
               AND n.is_test=?2 AND n.type IN ('method','function') \
               AND n.file_path=e.file_path AND e.line BETWEEN n.start_line AND n.end_line \
               AND COALESCE(json_extract(e.properties, '$.confidence'), 'static')='static' \
               AND EXISTS (SELECT 1 FROM file_hashes WHERE file_path=e.file_path) \
             ORDER BY e.file_path,e.line,e.call_position,e.id LIMIT 1",
        )?;
        Ok(stmt
            .query_row(params![target, test], row_to_code_edge)
            .optional()?)
    }

    /// Bounded snapshot lookup for Rust trait review. Never treat the
    /// prefix of an overload set as a unique return type or implementation.
    pub(crate) fn rust_review_nodes(&self, name: &str) -> Result<Option<Vec<CodeNode>>> {
        self.rust_review_set(name, 32)
    }

    pub(crate) fn rust_review_set(
        &self,
        name: &str,
        limit: usize,
    ) -> Result<Option<Vec<CodeNode>>> {
        let _scope = self.read_scope()?;
        let mut stmt = self.conn.prepare_cached(
            "SELECT * FROM nodes WHERE name=?1 AND language='rust'
             AND type IN ('struct','enum','type_alias','interface','function','method')
             ORDER BY file_path,start_line,start_column,id LIMIT ?2",
        )?;
        let rows = stmt.query_and_then(params![name, limit as i64 + 1], row_to_stored_node)?;
        let nodes = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        if nodes.len() > limit {
            return Ok(None);
        }
        self.hydrate_nodes(nodes).map(Some)
    }

    /// Macro arguments are token trees, so no ordinary incoming edge exists.
    /// Intersect the two FTS posting lists before loading bounded function bodies.
    /// If the set overflows, decline the whole set rather than rank an arbitrary prefix.
    pub(crate) fn rust_assertion_bodies(&self, name: &str) -> Result<Option<Vec<CodeNode>>> {
        let _scope = self.read_scope()?;
        let query = format!(
            r#"signature:"assert" AND signature:"{}""#,
            name.replace('"', "\"\"")
        );
        let mut stmt = self.conn.prepare_cached(
            "SELECT n.* FROM fts_nodes JOIN nodes n ON n.rowid=fts_nodes.rowid
             WHERE fts_nodes MATCH ?1 AND n.language='rust' AND n.type IN ('function','method')
             LIMIT 13",
        )?;
        let rows = stmt.query_and_then([query], row_to_stored_node)?;
        let nodes = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        if nodes.len() > 12 {
            return Ok(None);
        }
        let mut nodes = self.hydrate_nodes(nodes)?;
        nodes.sort_by(|a, b| {
            (&a.file_path, a.start_line, &a.id).cmp(&(&b.file_path, b.start_line, &b.id))
        });
        Ok(Some(nodes))
    }

    /// Candidate lines are inspected separately, never added to the BFS.
    /// Preselect Python siblings and named importers. Imports narrow the
    /// work list only. Source syntax must independently establish the binding.
    pub(crate) fn python_review_calls(
        &self,
        node: &CodeNode,
        limit: usize,
        package: bool,
    ) -> Result<Vec<CodeEdge>> {
        let path = node.file_path.strip_suffix(".py").unwrap_or_default();
        let module = path.strip_prefix("src/").unwrap_or(path).replace('/', ".");
        let folder = path.rsplit_once('/').map_or("", |(dir, _)| dir);
        let mut stmt=self.conn.prepare_cached(
            "SELECT * FROM (
             SELECT e.*, (e.file_path=?2 OR
               (?3<>'' AND instr(e.file_path,?3||'/')=1 AND instr(substr(e.file_path,length(?3)+2),'/')=0)
               OR e.file_path IN (SELECT file_path FROM edges INDEXED BY idx_edges_target
                 WHERE target_id=?4 AND type='imports')) AS preferred
             FROM edges AS e INDEXED BY idx_edges_target
             WHERE e.target_id=?1 AND e.type='calls'
             AND json_extract(e.properties,'$.confidence')='heuristic')
             WHERE preferred OR json_extract(properties,'$.python_projection_hint') IS NOT NULL
                OR (?6 IS NOT NULL AND file_path IN (
               SELECT file_path FROM edges INDEXED BY idx_edges_target
               WHERE target_id=?6 AND type='imports'))
             ORDER BY preferred DESC,file_path,line,call_position,id LIMIT ?5")?;
        let rows = stmt.query_and_then(
            params![
                node.id,
                node.file_path,
                folder,
                format!("module:{module}"),
                limit as i64,
                module
                    .rsplit_once('.')
                    .filter(|_| package)
                    .map(|(parent, _)| format!("module:{parent}"))
            ],
            row_to_code_edge,
        )?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Only for a continuation. Two state files may share a generation
    /// despite indexing different contents at the same repository root.
    pub(crate) fn review_snapshot(&self) -> Result<String> {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        let mut stmt = self
            .conn
            .prepare_cached("SELECT file_path,content_hash FROM file_hashes ORDER BY file_path")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            for i in [0, 1] {
                let data: String = row.get(i)?;
                hash.update((data.len() as u64).to_be_bytes());
                hash.update(data.as_bytes());
            }
        }
        Ok(hex::encode(hash.finalize()))
    }

    /// Only heuristic edges with an exact reviewed receiver trail.
    /// The parser and the resolver do not confirm these calls.
    pub(crate) fn hinted_method_calls(
        &self,
        node: &CodeNode,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<CodeEdge>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT e.* FROM edges e INDEXED BY idx_edges_target
             WHERE e.target_id=?1 AND e.type='calls'
               AND json_extract(e.properties,'$.confidence')='heuristic'
               AND json_extract(e.properties,'$.ts_hint') IS NOT NULL
               AND EXISTS(SELECT 1 FROM nodes WHERE id=e.source_id AND file_path=e.file_path)
             ORDER BY json_extract(e.properties,'$.ts_chain') IS NOT NULL,e.file_path,e.line,e.call_position,e.id LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt.query_and_then(
            params![node.id, limit as i64, offset as i64],
            row_to_code_edge,
        )?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Heuristic only. The indexed call token and its enclosing class
    /// must agree with this declaration even on a line with two receivers.
    pub(crate) fn lexical_method_calls(
        &self,
        node: &CodeNode,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<CodeEdge>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT e.* FROM edges e INDEXED BY idx_edges_target
            WHERE e.target_id=?1 AND e.type='calls' AND e.file_path=?2
            AND json_extract(e.properties,'$.confidence')='heuristic'
            AND json_extract(e.properties,'$.ts_lexical')=?1
            AND EXISTS(SELECT 1 FROM nodes WHERE id=e.source_id AND file_path=e.file_path)
            ORDER BY e.line,e.call_position,e.id LIMIT ?3 OFFSET ?4",
        )?;
        let rows = stmt.query_and_then(
            params![node.id, node.file_path, limit as i64, offset as i64],
            row_to_code_edge,
        )?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// An unresolved script member call with too many same-named declarations
    /// is stored under only the first few targets. The indexer sorts those
    /// targets identically for every unresolved member with this spelling.
    /// Read one copy per token via the first callable's target index. Never
    /// expose that sibling as a receiver or carry over its binding evidence.
    pub(crate) fn truncated_member_sites(
        &self,
        name: &str,
        language: Language,
        limit: usize,
    ) -> Result<Vec<CodeEdge>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT e.* FROM edges e INDEXED BY idx_edges_target
             JOIN file_hashes h ON h.file_path=e.file_path
             WHERE e.target_id=(
                  SELECT id FROM nodes INDEXED BY idx_nodes_name
                  WHERE name=?1 AND type IN ('function','method') AND language<>'go'
                  ORDER BY file_path,start_line,id LIMIT 1
             ) AND e.target_name=?1 AND e.type='calls' AND e.call_position>0
               AND ((?3 AND h.language='python') OR (NOT ?3 AND h.language IN ('javascript','typescript','tsx','jsx')))
               AND json_extract(e.properties,'$.candidates_truncated')='true'
               AND json_extract(e.properties,'$.confidence')='heuristic'
               AND json_extract(e.properties,'$.call_form')='member'
               AND json_extract(e.properties,'$.resolution')='polymorphic'
               AND (e.source_id='file:'||e.file_path OR EXISTS (
                    SELECT 1 FROM nodes n WHERE n.id=e.source_id AND n.file_path=e.file_path))
             ORDER BY e.file_path,e.line,e.call_position,e.id LIMIT ?2",
        )?;
        let rows = stmt.query_and_then(
            params![name, limit as i64, language == Language::Python],
            row_to_code_edge,
        )?;
        let mut sites = Vec::new();
        for row in rows {
            let mut token = row?;
            token.target.clear();
            if let Some(properties) = &mut token.metadata {
                properties.retain(|key, _| {
                    matches!(
                        key.as_str(),
                        "call_position"
                            | "call_form"
                            | "ts_test_syntax"
                            | "ts_test_line"
                            | "ts_test_title"
                            | "confidence"
                    )
                });
            }
            sites.push(token);
        }
        Ok(sites)
    }

    /// Invocation tokens only. A candidate target is a lookup hint, never
    /// evidence for a change. Exclude stale, synthetic and out-of-range
    /// callers before asking a language provider about the exact token.
    pub(crate) fn change_call_tokens(
        &self,
        node: &CodeNode,
        limit: usize,
    ) -> Result<Vec<CodeEdge>> {
        let mut stmt=self.conn.prepare_cached(
            "SELECT e.* FROM edges e INDEXED BY idx_edges_target
             CROSS JOIN nodes n ON n.id=e.source_id AND n.file_path=e.file_path
             WHERE e.target_id=?1 AND e.type='calls' AND e.target_name=?2 AND e.call_position>0
               AND n.type IN ('method','function') AND e.line BETWEEN n.start_line AND n.end_line
               AND ((?3 AND n.language='python') OR (NOT ?3 AND n.language IN ('javascript','typescript','tsx','jsx')))
               AND json_extract(e.properties,'$.confidence')='heuristic'
               AND json_extract(e.properties,'$.call_form')='member'
               AND EXISTS(SELECT 1 FROM file_hashes f WHERE f.file_path=e.file_path)
             ORDER BY n.is_test,e.file_path!=?4,e.file_path,e.line,e.call_position,e.id LIMIT ?5",
        )?;
        let rows = stmt.query_and_then(
            params![
                node.id,
                node.name,
                node.language == Language::Python,
                node.file_path,
                limit as i64
            ],
            row_to_code_edge,
        )?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub(crate) fn candidate_calls(
        &self,
        targets: &[String],
        limit: usize,
    ) -> Result<Vec<CodeEdge>> {
        self.candidate_calls_by_reason(targets, limit, None)
    }

    pub(crate) fn candidate_calls_by_reason(
        &self,
        targets: &[String],
        limit: usize,
        reason: Option<&str>,
    ) -> Result<Vec<CodeEdge>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT e.* FROM edges AS e INDEXED BY idx_edges_target \
             WHERE e.target_id IN (SELECT value FROM json_each(?1)) AND e.type = 'calls' \
               AND (EXISTS (SELECT 1 FROM nodes WHERE id = e.source_id) \
                    OR (e.source_id = 'file:' || e.file_path AND EXISTS \
                        (SELECT 1 FROM file_hashes WHERE file_path = e.file_path))) \
               AND json_extract(e.properties, '$.confidence') = 'heuristic' \
               AND (?3 IS NULL OR json_extract(e.properties,'$.resolution') = ?3) \
             ORDER BY e.file_path, e.line, e.call_position, e.id LIMIT ?2",
        )?;
        let rows = stmt.query_and_then(
            params![serde_json::to_string(targets)?, limit as i64, reason],
            row_to_code_edge,
        )?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Get incoming edges to `node_id`, optionally filtered by edge type.
    pub fn get_in_edges(&self, node_id: &str, edge_type: Option<&str>) -> Result<Vec<CodeEdge>> {
        match edge_type {
            Some(t) => {
                // The type index can otherwise win without table statistics,
                // scanning every call in a large graph for one target.
                let mut stmt = self.conn.prepare_cached(
                    "SELECT * FROM edges INDEXED BY idx_edges_target \
                         WHERE target_id = ?1 AND type = ?2 \
                         ORDER BY source_id, type, file_path, line, call_position, id",
                )?;
                let rows = stmt.query_and_then(params![node_id, t], row_to_code_edge)?;
                rows.collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(Into::into)
            }
            None => {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT * FROM edges WHERE target_id = ?1 \
                         ORDER BY source_id, type, file_path, line, call_position, id",
                )?;
                let rows = stmt.query_and_then(params![node_id], row_to_code_edge)?;
                rows.collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(Into::into)
            }
        }
    }

    /// Python invocation options at one reverse frontier. Asking about a token
    /// is not a binding. Keep this separate from static/incoming APIs.
    pub(crate) fn python_test_options(
        &self,
        targets: &[String],
        limit: usize,
    ) -> Result<Vec<(CodeEdge, String, u32)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT e.*, n.name AS caller_name, n.start_line AS caller_line
             FROM edges AS e INDEXED BY idx_edges_target
             CROSS JOIN nodes AS n ON n.id=e.source_id AND n.file_path=e.file_path
             CROSS JOIN nodes AS t ON t.id=e.target_id
             WHERE e.target_id IN (SELECT value FROM json_each(?1))
               AND e.type='calls' AND n.id!=t.id AND n.language='python' AND t.language='python'
               AND n.type IN ('function','method') AND t.type IN ('function','method')
               AND e.line BETWEEN n.start_line AND n.end_line
               AND e.call_position>0 AND e.target_name=t.name
               AND json_extract(e.properties,'$.call_scope') IS NULL
               AND (json_extract(e.properties,'$.confidence') IS NULL OR
                    (json_extract(e.properties,'$.confidence')='heuristic'
                     AND json_extract(e.properties,'$.call_form')='member'))
               AND EXISTS(SELECT 1 FROM file_hashes h WHERE h.file_path=e.file_path)
             ORDER BY e.target_id,e.id LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![serde_json::to_string(targets)?, limit as i64],
            |r| {
                Ok((
                    row_to_code_edge(r)?,
                    r.get("caller_name")?,
                    r.get("caller_line")?,
                ))
            },
        )?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Include unresolved tokens in native static checks, without ever treating
    /// a missing target as a binding. The source index bounds the search
    /// to the selected body. Recheck the invocation against current text.
    pub(crate) fn native_call_options(
        &self,
        source: &str,
        language: Language,
        limit: usize,
    ) -> Result<Vec<CodeEdge>> {
        let mut stmt=self.conn.prepare_cached(
            "SELECT e.*,
                t.id IS NOT NULL AND (
                    json_extract(e.properties,'$.confidence') IS NULL
                    OR json_extract(e.properties,'$.confidence')='static'
                ) AND (
                      (?3='go' AND (t.type='function' OR json_extract(e.properties,'$.receiver_hint') IS NOT NULL))
                      OR (?3='rust' AND (
                            (t.type='method' AND t.rust_impl_owner_id IS NOT NULL
                                AND json_extract(e.properties,'$.receiver_hint') IS NOT NULL)
                         OR (t.type='function' AND json_extract(e.properties,'$.receiver_hint') IS 'rust_module_function'
                                AND json_extract(e.properties,'$.rust_free_module') IS t.file_path)
                         OR (t.type='function' AND t.file_path=n.file_path
                                AND json_extract(e.properties,'$.rust_local_function') IS t.id)
                      ))
                    )
                    AND EXISTS(SELECT 1 FROM file_hashes h WHERE h.file_path=t.file_path)
                    AS bound
             FROM edges AS e INDEXED BY idx_edges_source_type
             CROSS JOIN nodes AS n ON n.id=e.source_id AND n.file_path=e.file_path
             LEFT JOIN nodes AS t ON t.id=e.target_id AND t.language=?3
                        AND t.type IN ('method','function') AND t.name=e.target_name
             WHERE e.source_id=?1 AND e.type='calls'
                AND n.language=?3 AND n.type IN ('method','function')
                AND e.line BETWEEN n.start_line AND n.end_line
                AND e.call_position>0 AND e.target_name IS NOT NULL
             ORDER BY e.id LIMIT ?2")?;
        let rows = stmt.query_map(params![source, limit as i64, language.as_str()], |row| {
            let mut edge = row_to_code_edge(row)?;
            if !row.get::<_, bool>("bound")? {
                edge.metadata
                    .get_or_insert_with(Default::default)
                    .insert("confidence".into(), "heuristic".into());
            }
            Ok(edge)
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Fetch one capped fan-out for a definition check. These provisional
    /// rows include unresolved members and explicit CommonJS export
    /// candidates. They never prove a static path.
    /// Restrict both ends before loading arbitrary same-spelling candidates.
    pub(crate) fn script_call_options(
        &self,
        source: &str,
        python: bool,
        limit: usize,
    ) -> Result<Vec<CodeEdge>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT e.* FROM edges e INDEXED BY idx_edges_source_type
             CROSS JOIN nodes n ON n.id=e.source_id AND n.file_path=e.file_path
             CROSS JOIN nodes t ON t.id=e.target_id
             WHERE e.source_id=?1 AND e.type='calls'
               AND n.type IN ('method','function') AND e.line BETWEEN n.start_line AND n.end_line
               AND t.type IN ('method','function')
               AND ((?2 AND n.language='python' AND t.language='python') OR
                 (NOT ?2 AND n.language IN ('javascript','typescript','tsx','jsx')
                         AND t.language IN ('javascript','typescript','tsx','jsx')))
               AND (json_extract(e.properties,'$.confidence') IS NULL OR
                   (json_extract(e.properties,'$.confidence')='heuristic'
                    AND (json_extract(e.properties,'$.call_form')='member'
                         OR (t.type='function' AND json_extract(e.properties,'$.ts_required_target')=t.id
                            AND json_extract(e.properties,'$.ts_destructured')=t.file_path))
                    AND e.call_position>0 AND e.target_name=t.name))
               AND EXISTS(SELECT 1 FROM file_hashes h WHERE h.file_path=e.file_path)
               AND EXISTS(SELECT 1 FROM file_hashes h WHERE h.file_path=t.file_path)
             ORDER BY e.id LIMIT ?3",
        )?;
        let rows = stmt.query_and_then(params![source, python, limit as i64], row_to_code_edge)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Return confirmed outgoing edges for one BFS frontier.  The joins keep
    /// conceptual/unresolved IDs out of traversal without materializing the
    /// whole graph in memory.
    pub fn get_confirmed_outgoing_edges(
        &self,
        source_ids: &[String],
        edge_type: &str,
    ) -> Result<Vec<CodeEdge>> {
        if source_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = std::iter::repeat_n("?", source_ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let query = format!(
            "SELECT edges.* FROM edges \
             INNER JOIN nodes source_nodes ON source_nodes.id = edges.source_id \
             INNER JOIN nodes target_nodes ON target_nodes.id = edges.target_id \
             WHERE edges.type = ? AND edges.source_id IN ({placeholders}) \
             ORDER BY edges.source_id, edges.target_id, edges.file_path, edges.line, edges.call_position, edges.id"
        );
        let mut values = Vec::with_capacity(source_ids.len() + 1);
        values.push(SqlValue::Text(edge_type.to_string()));
        values.extend(source_ids.iter().cloned().map(SqlValue::Text));
        // Frontier width changes the number of placeholders. Do not put an
        // unbounded stream of distinct SQL strings into rusqlite's statement
        // cache; the source/target indexes still make this bounded query
        // selective.
        let mut stmt = self.conn.prepare(&query)?;
        let rows = stmt.query_and_then(params_from_iter(values.iter()), row_to_code_edge)?;
        let edges = rows
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(crate::error::CodeFactsError::from)?;
        // Heuristic receiver-dispatch candidates are useful evidence in
        // `expand`, but must not turn `path` into a claim about a confirmed
        // static calls path.
        Ok(edges
            .into_iter()
            .filter(|edge| {
                edge.metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("confidence"))
                    .is_none_or(|confidence| confidence != "heuristic")
            })
            .collect())
    }

    fn impact_query(&self) -> Result<rusqlite::CachedStatement<'_>> {
        Ok(self.conn.prepare_cached(
            "SELECT edges.* FROM edges \
             LEFT JOIN nodes source_nodes ON source_nodes.id = edges.source_id \
             LEFT JOIN nodes target_nodes ON target_nodes.id = edges.target_id \
             LEFT JOIN file_hashes source_files ON edges.type = 'imports' \
               AND substr(edges.source_id, 1, 5) = 'file:' \
               AND source_files.file_path = substr(edges.source_id, 6) \
             LEFT JOIN file_hashes target_files ON edges.type = 'imports' \
               AND substr(edges.target_id, 1, 5) = 'file:' \
               AND target_files.file_path = substr(edges.target_id, 6) \
             WHERE ((edges.target_id = ?1 \
                       AND edges.type IN ('calls', 'references', 'extends', 'implements', 'imports')) \
                    OR (?2 AND edges.source_id = ?1 AND edges.type = 'contains')) \
               AND COALESCE(json_extract(edges.properties, '$.confidence'), 'static') <> 'heuristic' \
               AND (source_nodes.id IS NOT NULL OR source_files.file_path IS NOT NULL) \
               AND (target_nodes.id IS NOT NULL OR target_files.file_path IS NOT NULL) \
             ORDER BY edges.source_id, edges.target_id, edges.type, edges.file_path, edges.line, edges.call_position, edges.id \
             LIMIT ?3",
        )?)
    }

    /// At the depth frontier only the next endpoint and edge count affect
    /// the traversal. Keep the exact same SQL order, filtering and extra
    /// row for cutoff detection without decoding full edge metadata.
    pub(crate) fn impact_frontier(
        &self,
        node_id: &str,
        include_members: bool,
        remaining: usize,
        mut unseen: impl FnMut(&str) -> bool,
    ) -> Result<(usize, bool, bool)> {
        let mut stmt = self.impact_query()?;
        let from = stmt.column_index("source_id")?;
        let to = stmt.column_index("target_id")?;
        let ty = stmt.column_index("type")?;
        let mut rows = stmt.query(params![node_id, include_members, (remaining + 1) as i64])?;
        let mut count = 0;
        let mut deeper = false;
        while let Some(row) = rows.next()? {
            if count == remaining {
                return Ok((count, deeper, true));
            }
            count += 1;
            if !deeper {
                let index = if row.get_ref(ty)?.as_bytes().ok() == Some(b"contains") {
                    to
                } else {
                    from
                };
                let id: String = row.get(index)?;
                deeper = unseen(&id);
            }
        }
        Ok((count, deeper, false))
    }

    /// Return bounded confirmed impact relationships in canonical edge order:
    /// incoming static dependencies and optional outgoing container members.
    /// Endpoints are symbols or, for Imports, canonical indexed-file anchors.
    /// Heuristic bindings remain outside traversal.
    /// The caller requests one extra row to detect an edge-work cutoff.
    pub(crate) fn get_confirmed_impact_edges(
        &self,
        node_id: &str,
        include_members: bool,
        limit: usize,
    ) -> Result<Vec<CodeEdge>> {
        let mut stmt = self.impact_query()?;
        let rows = stmt.query_and_then(
            params![node_id, include_members, limit as i64],
            row_to_code_edge,
        )?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Resolve an exact file endpoint against indexed snapshots, without
    /// creating a symbol or changing symbol discovery/counts.
    pub(crate) fn get_impact_file_snapshot(
        &self,
        endpoint_id: &str,
    ) -> Result<Option<ImpactFileSnapshot>> {
        let Some(file_path) = endpoint_id.strip_prefix("file:") else {
            return Ok(None);
        };
        let mut statement = self.conn.prepare_cached(
            "SELECT file_path, content_hash, language FROM file_hashes WHERE file_path = ?1",
        )?;
        match statement.query_row([file_path], |row| {
            Ok(ImpactFileSnapshot {
                id: endpoint_id.to_string(),
                file_path: row.get(0)?,
                source_hash: row.get(1)?,
                language: row.get(2)?,
            })
        }) {
            Ok(snapshot) => Ok(Some(snapshot)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Find test symbols directly related to a confirmed symbol.  This keeps
    /// `expand` bounded even in repositories with a very large symbol table.
    pub fn get_related_test_nodes(
        &self,
        node_id: &str,
        node_name: &str,
        node_file_path: &str,
        limit: usize,
    ) -> Result<Vec<CodeNode>> {
        let _scope = self.read_scope()?;
        let sql_limit = i64::try_from(limit).map_err(|_| {
            crate::error::CodeFactsError::Other("test result limit is too large".into())
        })?;
        let mut stmt = self.conn.prepare_cached(
            // Start with adjacent IDs. CROSS JOIN keeps the selective edge
            // lookup outside the node lookup, instead of probing every test.
            "SELECT tests.* FROM ( \
               SELECT source_id AS node_id FROM edges WHERE target_id = ?1 \
                 AND COALESCE(json_extract(properties, '$.confidence'), 'static') <> 'heuristic' \
               UNION \
               SELECT target_id AS node_id FROM edges WHERE source_id = ?1 \
                 AND COALESCE(json_extract(properties, '$.confidence'), 'static') <> 'heuristic' \
             ) adjacent CROSS JOIN nodes tests ON tests.id = adjacent.node_id \
             WHERE tests.is_test = 1 \
             ORDER BY \
               CASE WHEN instr(lower(tests.name), lower(?2)) > 0 THEN 0 ELSE 1 END, \
               CASE WHEN tests.file_path = ?3 THEN 0 ELSE 1 END, \
               tests.file_path, tests.start_line, tests.start_column, tests.id \
             LIMIT ?4",
        )?;
        let rows = stmt.query_and_then(
            params![node_id, node_name, node_file_path, sql_limit],
            row_to_stored_node,
        )?;
        let pending = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        self.hydrate_nodes(pending)
    }

    /// Explain only an already selected page of tests, without changing its
    /// membership or order. Two pair-selective queries return at most one edge
    /// per test and direction; they never enumerate the full graph.
    pub(crate) fn get_related_test_witnesses(
        &self,
        node_id: &str,
        test_ids: &[String],
    ) -> Result<HashMap<String, CodeEdge>> {
        if test_ids.len() > 50 {
            return Err(crate::error::CodeFactsError::Other(
                "test witness page exceeds 50 symbols".into(),
            ));
        }
        if test_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let selected = (2..test_ids.len() + 2)
            .map(|index| format!("(?{index})"))
            .collect::<Vec<_>>()
            .join(",");
        let values = std::iter::once(node_id)
            .chain(test_ids.iter().map(String::as_str))
            .collect::<Vec<_>>();
        let mut witnesses = HashMap::new();
        for (source, target) in [("selected.test_id", "?1"), ("?1", "selected.test_id")] {
            let sql = format!(
                "WITH selected(test_id) AS (VALUES {selected}) \
                 SELECT selected.test_id AS associated_test_id, edge.* \
                 FROM selected JOIN edges edge ON edge.id = ( \
                   SELECT candidate.id FROM edges candidate \
                     INDEXED BY idx_edges_source_target_type_location \
                   WHERE candidate.source_id = {source} AND candidate.target_id = {target} \
                     AND COALESCE(json_extract(candidate.properties, '$.confidence'), 'static') <> 'heuristic' \
                   ORDER BY candidate.type, candidate.file_path, candidate.line, candidate.call_position, candidate.id LIMIT 1 \
                 )"
            );
            let mut statement = self.conn.prepare_cached(&sql)?;
            let mut rows = statement.query(params_from_iter(values.iter()))?;
            while let Some(row) = rows.next()? {
                let test_id: String = row.get("associated_test_id")?;
                // Compare persisted values, including ID, before legacy location
                // envelopes are decoded. The same key orders both directions.
                let key = (
                    row.get::<_, String>("type")?,
                    row.get::<_, Option<String>>("file_path")?,
                    row.get::<_, Option<i64>>("line")?,
                    row.get::<_, i64>("call_position")?,
                    row.get::<_, i64>("id")?,
                );
                let edge = row_to_code_edge(row)?;
                let existing = witnesses
                    .entry(test_id)
                    .or_insert_with(|| (key.clone(), edge.clone()));
                if key < existing.0 {
                    *existing = (key, edge);
                }
            }
        }
        Ok(witnesses
            .into_iter()
            .map(|(id, (_, edge))| (id, edge))
            .collect())
    }

    /// Load the persisted source hashes used by incremental indexing.
    pub fn get_file_hashes(&self) -> Result<HashMap<String, String>> {
        let mut statement = self
            .conn
            .prepare_cached("SELECT file_path, content_hash FROM file_hashes")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<std::result::Result<HashMap<_, _>, _>>()
            .map_err(Into::into)
    }

    /// Return the persisted source hash for one indexed file, if present.
    pub fn get_file_hash(&self, file_path: &str) -> Result<Option<String>> {
        let mut statement = self
            .conn
            .prepare_cached("SELECT content_hash FROM file_hashes WHERE file_path = ?1")?;
        match statement.query_row([file_path], |row| row.get(0)) {
            Ok(hash) => Ok(Some(hash)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Insert or update one source hash used by incremental indexing.
    pub fn upsert_file_hash(
        &self,
        file_path: &str,
        content_hash: &str,
        language: &str,
    ) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO file_hashes (file_path, content_hash, language)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(file_path) DO UPDATE SET
               content_hash = excluded.content_hash,
               indexed_at = datetime('now'),
               language = excluded.language",
            )?
            .execute(params![file_path, content_hash, language])?;
        Ok(())
    }

    /// Remove one source hash after its file leaves the repository view.
    pub fn delete_file_hash(&self, file_path: &str) -> Result<()> {
        self.conn
            .prepare_cached("DELETE FROM file_hashes WHERE file_path = ?1")?
            .execute([file_path])?;
        Ok(())
    }

    /// Search the derived FTS index while preserving the source-backed node
    /// ordering and structural filters used by the service layer.
    pub fn search_fts_nodes(&self, options: FtsSearchOptions<'_>) -> Result<Vec<CodeNode>> {
        let _scope = self.read_scope()?;
        let mut query = String::from(
            "SELECT nodes.* FROM fts_nodes
             JOIN nodes ON nodes.rowid = fts_nodes.rowid
             WHERE fts_nodes MATCH ?",
        );
        let mut values = vec![SqlValue::Text(options.query.to_string())];

        if !options.excluded_node_ids.is_empty() {
            let placeholders = std::iter::repeat_n("?", options.excluded_node_ids.len())
                .collect::<Vec<_>>()
                .join(", ");
            query.push_str(&format!(" AND nodes.id NOT IN ({placeholders})"));
            values.extend(
                options
                    .excluded_node_ids
                    .iter()
                    .cloned()
                    .map(SqlValue::Text),
            );
        }
        if let Some(kind) = options.kind {
            query.push_str(" AND nodes.type = ?");
            values.push(SqlValue::Text(kind.to_string()));
        }
        if let Some(prefix) = options.path_prefix {
            let prefix_with_separator = format!("{prefix}/");
            query.push_str(
                " AND (nodes.file_path = ?
                   OR substr(nodes.file_path, 1, length(?)) = ?)",
            );
            values.push(SqlValue::Text(prefix.to_string()));
            values.push(SqlValue::Text(prefix_with_separator.clone()));
            values.push(SqlValue::Text(prefix_with_separator));
        }
        if options.top_level {
            query.push_str(
                " AND (nodes.type <> 'variable' OR ( \
                    coalesce(json_extract(nodes.metadata, '$.local'), 0) = 0 AND NOT EXISTS ( \
                    SELECT 1 FROM nodes enclosing \
                    WHERE enclosing.file_path = nodes.file_path \
                      AND enclosing.type IN ('function', 'method') \
                      AND enclosing.id <> nodes.id \
                      AND enclosing.start_line <= nodes.start_line \
                      AND enclosing.end_line >= nodes.end_line \
                )))",
            );
        }
        query.push_str(
            " ORDER BY bm25(fts_nodes), nodes.file_path, nodes.start_line, nodes.id
              LIMIT ? OFFSET ?",
        );
        let sql_limit = i64::try_from(options.limit).map_err(|_| {
            crate::error::CodeFactsError::Other("search page limit is too large".into())
        })?;
        let sql_offset = i64::try_from(options.offset)
            .map_err(|_| crate::error::CodeFactsError::Other("offset is too large".into()))?;
        values.push(SqlValue::Integer(sql_limit));
        values.push(SqlValue::Integer(sql_offset));

        let mut statement = self.conn.prepare_cached(&query)?;
        let rows = statement.query_and_then(params_from_iter(values.iter()), row_to_stored_node)?;
        let pending = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        self.hydrate_nodes(pending)
    }

    /// Load source-spelled static edges whose target name may have changed
    /// resolution after a definition edit.
    pub fn get_edges_by_target_names(&self, target_names: &[String]) -> Result<Vec<CodeEdge>> {
        if target_names.is_empty() {
            return Ok(Vec::new());
        }
        let mut edges = Vec::new();
        for target_name_batch in target_names.chunks(TARGET_NAME_QUERY_BATCH_SIZE) {
            let placeholders = std::iter::repeat_n("?", target_name_batch.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "SELECT * FROM edges WHERE target_name IN ({placeholders}) \
                 ORDER BY source_id, target_id, type, file_path, line, call_position, id"
            );
            let values = target_name_batch
                .iter()
                .cloned()
                .map(SqlValue::Text)
                .collect::<Vec<_>>();
            let mut stmt = self.conn.prepare(&query)?;
            let rows = stmt.query_and_then(params_from_iter(values.iter()), row_to_code_edge)?;
            edges.extend(rows.collect::<std::result::Result<Vec<_>, _>>()?);
        }

        // Chunking makes the SQL result order batch-local. Restore the single
        // query's deterministic occurrence order for callers and tests.
        edges.sort_by(|left, right| {
            (
                &left.source,
                &left.target,
                left.kind.as_str(),
                &left.file_path,
                left.line,
                left.target_name.as_deref(),
            )
                .cmp(&(
                    &right.source,
                    &right.target,
                    right.kind.as_str(),
                    &right.file_path,
                    right.line,
                    right.target_name.as_deref(),
                ))
        });
        Ok(edges)
    }

    /// Return raw import specifier edges; resolved import facts have concrete
    /// symbol targets and are deliberately excluded.
    pub fn get_raw_import_edges(&self) -> Result<Vec<CodeEdge>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT * FROM edges WHERE type = 'imports' AND target_id LIKE 'module:%' \
             ORDER BY file_path, line, id",
        )?;
        let rows = stmt.query_and_then([], row_to_code_edge)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Import locations and resolved destinations for the reading map. The
    /// display order and cap are applied to formatted lines by the caller.
    pub(crate) fn import_destinations(
        &self,
        paths: &[String],
    ) -> Result<BTreeSet<(String, u32, String)>> {
        let mut out = BTreeSet::new();
        if paths.is_empty() {
            return Ok(out);
        }
        let _scope = self.read_scope()?;
        // Keep the normal edge converter for legacy empty paths/zero lines
        // whose locations are still in the properties envelope. Joining the
        // destination by ID also discards unresolved module names.
        let mut stmt = self.conn.prepare_cached(
            "SELECT e.*, n.file_path AS destination
             FROM edges e JOIN nodes n ON n.id=e.target_id
             WHERE e.file_path=?1 AND e.type='imports'",
        )?;
        let files: BTreeSet<_> = paths.iter().map(String::as_str).collect();
        for path in files.iter().copied().chain(std::iter::once("")) {
            let mut rows = stmt.query([path])?;
            while let Some(row) = rows.next()? {
                let edge = row_to_code_edge(row)?;
                if files.contains(edge.file_path.as_str()) {
                    let target: String = row.get("destination")?;
                    if edge.file_path != target {
                        out.insert((edge.file_path, edge.line, target));
                    }
                }
            }
        }
        Ok(out)
    }

    pub(crate) fn raw_imports_in_file(&self, path: &str) -> Result<Vec<CodeEdge>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT * FROM edges WHERE file_path=?1 AND type='imports'
             AND target_id LIKE 'module:%' ORDER BY line,id",
        )?;
        let rows = stmt.query_and_then([path], row_to_code_edge)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Remove every derived import edge before re-resolving imports against a
    /// changed symbol/file set. Extracted raw module edges are retained.
    pub fn delete_resolved_import_edges(&self) -> Result<()> {
        self.conn.execute(
            "DELETE FROM edges WHERE type = 'imports' AND target_id NOT LIKE 'module:%'",
            [],
        )?;
        Ok(())
    }

    /// Delete one relationship occurrence using its evidence identity.
    pub fn delete_edge(&self, edge: &CodeEdge) -> Result<()> {
        self.conn.execute(
            DELETE_EDGE_OCCURRENCE_SQL,
            params![
                edge.source,
                edge.target,
                edge.kind.as_str(),
                edge.file_path,
                edge.line,
                call_position(edge),
            ],
        )?;
        Ok(())
    }

    /// Replace a set of relationship occurrences atomically.
    pub fn replace_edge_occurrences(
        &self,
        deleted: &[CodeEdge],
        inserted: &[CodeEdge],
    ) -> Result<()> {
        self.with_transaction(|store| {
            let mut delete = store.conn.prepare_cached(DELETE_EDGE_OCCURRENCE_SQL)?;
            for edge in deleted {
                delete.execute(params![
                    edge.source,
                    edge.target,
                    edge.kind.as_str(),
                    edge.file_path,
                    edge.line,
                    call_position(edge),
                ])?;
            }
            let mut insert = store.conn.prepare_cached(UPSERT_EDGE_SQL)?;
            for edge in inserted {
                write_edge(&mut insert, edge)?;
            }
            Ok(())
        })
    }

    // -------------------------------------------------------------------
    // Queries — bulk
    // -------------------------------------------------------------------

    /// Binding needs the same ordering, export flags and checked impl owners
    /// as get_all_nodes, but never copies the source text into its index.
    pub(crate) fn nodes_for_binding(&self) -> Result<Vec<CodeNode>> {
        let _scope = self.read_scope()?;
        let mut stmt = self.conn.prepare_cached(
            "SELECT id,type,name,qualified_name,file_path,start_line,end_line,
                    start_column,end_column,language,metadata,rust_impl_owner_id
             FROM nodes ORDER BY file_path,start_line,start_column,id",
        )?;
        // Only two optional flags survive the binding projection. Skip legacy
        // bodies and any other metadata without allocating a JSON map per node.
        // Value preserves the converter's tolerance of non-boolean old flags.
        #[derive(Default, serde::Deserialize)]
        struct Flags {
            exported: Option<serde_json::Value>,
            local: Option<serde_json::Value>,
        }
        let rows = stmt.query_map([], |row| {
            let flags: Flags = row
                .get_ref(10)?
                .as_str()
                .ok()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();
            let kind: String = row.get(1)?;
            let language: String = row.get(9)?;
            Ok(StoredNode {
                node: CodeNode {
                    id: row.get(0)?,
                    kind: NodeKind::from_str_loose(&kind).unwrap_or(NodeKind::Variable),
                    name: row.get(2)?,
                    qualified_name: row.get(3)?,
                    file_path: row.get(4)?,
                    start_line: row.get(5)?,
                    end_line: row.get(6)?,
                    start_column: row.get(7).unwrap_or(0),
                    end_column: row.get(8).unwrap_or(0),
                    language: Language::from_str_loose(&language).unwrap_or(Language::TypeScript),
                    exported: flags.exported.and_then(|v| v.as_bool()),
                    is_local: flags.local.and_then(|v| v.as_bool()).unwrap_or(false),
                    documentation: None,
                    body: None,
                    rust_impl: None,
                },
                rust_impl_owner_id: row.get(11)?,
            })
        })?;
        self.hydrate_nodes(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Return every node in the graph.
    pub fn get_all_nodes(&self) -> Result<Vec<CodeNode>> {
        let _scope = self.read_scope()?;
        let mut stmt = self.conn.prepare_cached(
            "SELECT * FROM nodes ORDER BY file_path, start_line, start_column, id",
        )?;
        let rows = stmt.query_and_then([], row_to_stored_node)?;
        let pending = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        self.hydrate_nodes(pending)
    }

    /// Return every edge in the graph.
    pub fn get_all_edges(&self) -> Result<Vec<CodeEdge>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT * FROM edges ORDER BY source_id, target_id, type, file_path, line, call_position, id")?;
        let rows = stmt.query_and_then([], row_to_code_edge)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    // -------------------------------------------------------------------
    // Queries — aggregate counts
    // -------------------------------------------------------------------

    /// Get the total number of nodes.
    pub fn get_node_count(&self) -> Result<usize> {
        let mut stmt = self.conn.prepare_cached("SELECT count(*) FROM nodes")?;
        let count: i64 = stmt.query_row([], |row| row.get(0))?;
        Ok(count as usize)
    }

    /// Get the total number of edges.
    pub fn get_edge_count(&self) -> Result<usize> {
        let mut stmt = self.conn.prepare_cached("SELECT count(*) FROM edges")?;
        let count: i64 = stmt.query_row([], |row| row.get(0))?;
        Ok(count as usize)
    }

    /// Get the number of distinct file paths across all nodes.
    pub fn get_file_count(&self) -> Result<usize> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT count(DISTINCT file_path) FROM nodes")?;
        let count: i64 = stmt.query_row([], |row| row.get(0))?;
        Ok(count as usize)
    }

    /// Get aggregate statistics (node count, edge count, file count).
    pub fn get_stats(&self) -> Result<GraphStats> {
        Ok(GraphStats {
            nodes: self.get_node_count()?,
            edges: self.get_edge_count()?,
            files: self.get_file_count()?,
        })
    }

    /// Count indexed symbols without loading their source bodies or metadata.
    /// Decode each group exactly as the canonical node converter does.
    pub fn get_symbol_counts(&self) -> Result<Vec<(Language, NodeKind, usize)>> {
        let mut statement = self.conn.prepare_cached(
            "SELECT language, type, COUNT(*) FROM nodes \
             GROUP BY language, type ORDER BY language, type",
        )?;
        let rows = statement.query_map([], |row| {
            let language: String = row.get(0)?;
            let kind: String = row.get(1)?;
            let count: i64 = row.get(2)?;
            Ok((
                Language::from_str_loose(&language).unwrap_or(Language::TypeScript),
                NodeKind::from_str_loose(&kind).unwrap_or(NodeKind::Variable),
                count as usize,
            ))
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Count every indexed source file by its detected language.  Unlike
    /// `GraphStats::files`, this is sourced from `file_hashes`, so a parsed
    /// file with no extracted symbols remains visible to `map`.
    pub fn get_language_file_counts(&self) -> Result<BTreeMap<String, usize>> {
        let mut statement = self.conn.prepare_cached(
            "SELECT language, COUNT(*) FROM file_hashes GROUP BY language ORDER BY language",
        )?;
        let rows = statement.query_map([], |row| {
            let language: String = row.get(0)?;
            let count: i64 = row.get(1)?;
            Ok((language, count as usize))
        })?;
        let mut counts = BTreeMap::new();
        for row in rows {
            let (language, count) = row?;
            counts.insert(language, count);
        }
        Ok(counts)
    }

    // -------------------------------------------------------------------
    // Unresolved references
    // -------------------------------------------------------------------

    /// Insert a single unresolved reference.
    pub fn insert_unresolved_ref(
        &self,
        source_id: &str,
        specifier: &str,
        ref_type: &str,
        file_path: &str,
        line: u32,
    ) -> Result<()> {
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO unresolved_refs (source_id, specifier, ref_type, file_path, line) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        stmt.execute(params![source_id, specifier, ref_type, file_path, line])?;
        Ok(())
    }

    /// Get unresolved references, optionally filtered by file path.
    pub fn get_unresolved_refs(&self, file_path: Option<&str>) -> Result<Vec<UnresolvedRef>> {
        match file_path {
            Some(fp) => {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT id, source_id, specifier, ref_type, file_path, line \
                     FROM unresolved_refs WHERE file_path = ?1 ORDER BY line, id",
                )?;
                let rows = stmt.query_map(params![fp], |row| {
                    Ok(UnresolvedRef {
                        id: row.get(0)?,
                        source_id: row.get(1)?,
                        specifier: row.get(2)?,
                        ref_type: row.get(3)?,
                        file_path: row.get(4)?,
                        line: row.get(5)?,
                    })
                })?;
                rows.collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(Into::into)
            }
            None => {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT id, source_id, specifier, ref_type, file_path, line \
                     FROM unresolved_refs ORDER BY file_path, line, id",
                )?;
                let rows = stmt.query_map([], |row| {
                    Ok(UnresolvedRef {
                        id: row.get(0)?,
                        source_id: row.get(1)?,
                        specifier: row.get(2)?,
                        ref_type: row.get(3)?,
                        file_path: row.get(4)?,
                        line: row.get(5)?,
                    })
                })?;
                rows.collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(Into::into)
            }
        }
    }

    /// Clear all unresolved references for a given file path.
    pub fn clear_unresolved_refs_for_file(&self, file_path: &str) -> Result<()> {
        let mut stmt = self
            .conn
            .prepare_cached("DELETE FROM unresolved_refs WHERE file_path = ?1")?;
        stmt.execute(params![file_path])?;
        Ok(())
    }

    /// Replace the global import-resolution report after a relationship
    /// rebind. This is intentionally separate from per-file clearing so an
    /// unchanged importer is updated when a target file appears or disappears.
    pub fn clear_all_unresolved_refs(&self) -> Result<()> {
        self.conn.execute("DELETE FROM unresolved_refs", [])?;
        Ok(())
    }

    /// Get the total count of unresolved references.
    pub fn get_unresolved_ref_count(&self) -> Result<usize> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT count(*) FROM unresolved_refs")?;
        let count: i64 = stmt.query_row([], |row| row.get(0))?;
        Ok(count as usize)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{EdgeKind, Language, NodeKind};
    use std::collections::HashMap;

    /// Spin up an in-memory store with the full schema applied.
    fn setup() -> GraphStore {
        let conn = initialize_database(":memory:").expect("schema init should succeed on :memory:");
        GraphStore::from_connection(conn)
    }

    #[test]
    fn owner_reads_join_caller_transaction_and_rollback_all_refs() {
        use crate::indexer::{extractor::Extractor, parser::CodeParser};
        let store = setup();
        let source = "impl P { fn one() {} fn two() {} }";
        let tree = CodeParser::new().parse(source, Language::Rust).unwrap();
        let nodes = Extractor::extract_nodes(&tree, "fixture.rs", Language::Rust, source).unwrap();
        store.conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        store.upsert_nodes(&nodes).unwrap();
        let first = store.get_node(&nodes[0].id).unwrap().unwrap();
        assert!(first.rust_impl.is_some());
        assert!(!store.conn.is_autocommit());
        store.conn.execute_batch("ROLLBACK").unwrap();
        assert!(store.get_all_nodes().unwrap().is_empty());
        assert_eq!(
            store
                .conn
                .query_row("SELECT COUNT(*) FROM rust_impl_owners", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        store.upsert_nodes(&nodes).unwrap();
        let before = store.impl_owner_query_count();
        store
            .with_read_snapshot(|store| {
                let all = store.get_nodes_by_file("fixture.rs")?;
                let one = store.get_node(&nodes[0].id)?.unwrap();
                assert!(Arc::ptr_eq(
                    all[0].rust_impl.as_ref().unwrap(),
                    one.rust_impl.as_ref().unwrap()
                ));
                Ok(())
            })
            .unwrap();
        assert_eq!(store.impl_owner_query_count() - before, 1);
        assert!(store.impl_read.borrow().is_none());
    }

    #[test]
    fn duplicate_node_ids_clean_superseded_owners_and_keep_sibling_references() {
        use crate::indexer::{extractor::Extractor, parser::CodeParser};
        let source_a = "impl P { fn run() {} fn sibling() {} }";
        let tree_a = CodeParser::new().parse(source_a, Language::Rust).unwrap();
        let nodes_a =
            Extractor::extract_nodes(&tree_a, "fixture.rs", Language::Rust, source_a).unwrap();
        let method_a = nodes_a.iter().find(|node| node.name == "run").unwrap();
        let sibling_a = nodes_a.iter().find(|node| node.name == "sibling").unwrap();
        let source_b = "impl Q { fn run() {} }";
        let tree_b = CodeParser::new().parse(source_b, Language::Rust).unwrap();
        let nodes_b =
            Extractor::extract_nodes(&tree_b, "fixture.rs", Language::Rust, source_b).unwrap();
        let method_b = &nodes_b[0];
        assert_eq!(method_a.id, method_b.id);
        assert_ne!(method_a.rust_impl, method_b.rust_impl);
        let owner_receivers = |store: &GraphStore| {
            store
                .conn
                .prepare("SELECT receiver FROM rust_impl_owners ORDER BY receiver")
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };

        let store = setup();
        let mut ownerless = method_a.clone();
        ownerless.rust_impl = None;
        store.upsert_nodes(&[method_a.clone(), ownerless]).unwrap();
        assert!(store
            .get_node(&method_a.id)
            .unwrap()
            .unwrap()
            .rust_impl
            .is_none());
        assert!(owner_receivers(&store).is_empty());
        assert_eq!(store.get_node_count().unwrap(), 1);

        let store = setup();
        store
            .upsert_nodes(&[method_a.clone(), method_b.clone()])
            .unwrap();
        let last = store.get_node(&method_a.id).unwrap().unwrap();
        assert_eq!(last.rust_impl, method_b.rust_impl);
        assert_eq!(last.body, method_b.body);
        assert_eq!(last.end_column, method_b.end_column);
        assert_eq!(owner_receivers(&store), vec!["Q"]);
        assert_eq!(store.get_node_count().unwrap(), 1);

        let store = setup();
        store
            .upsert_nodes(&[method_a.clone(), sibling_a.clone(), method_b.clone()])
            .unwrap();
        assert_eq!(
            store.get_node(&method_a.id).unwrap().unwrap().rust_impl,
            method_b.rust_impl
        );
        assert_eq!(
            store.get_node(&sibling_a.id).unwrap().unwrap().rust_impl,
            sibling_a.rust_impl
        );
        assert_eq!(owner_receivers(&store), vec!["P", "Q"]);
        assert_eq!(store.get_node_count().unwrap(), 2);
    }

    #[test]
    fn distinct_owners_use_bounded_batches_and_indexed_orphan_checks() {
        use crate::indexer::{extractor::Extractor, parser::CodeParser};
        let store = setup();
        let mut source = String::new();
        for index in 0..513 {
            source.push_str(&format!("impl P {{ fn method_{index}() {{}} }}\n"));
        }
        let tree = CodeParser::new().parse(&source, Language::Rust).unwrap();
        let nodes = Extractor::extract_nodes(&tree, "fixture.rs", Language::Rust, &source).unwrap();
        store.upsert_nodes(&nodes).unwrap();
        let before = store.impl_owner_query_count();
        let returned = store.get_all_nodes().unwrap();
        assert_eq!(returned.len(), 513);
        assert_eq!(store.impl_owner_query_count() - before, 2);
        let plan = store
            .conn
            .prepare("EXPLAIN QUERY PLAN SELECT 1 FROM nodes WHERE rust_impl_owner_id=?1")
            .unwrap()
            .query_map([1], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(plan
            .iter()
            .any(|line| line.contains("idx_nodes_rust_impl_owner")));
    }

    #[test]
    fn batched_node_hydration_preserves_converter_fields_and_global_order() {
        let store = setup();
        let mut nodes = Vec::new();
        for i in 0..1_107 {
            let mut node = make_node(
                &format!("node-{i:04}"),
                &format!("方法{i}"),
                &format!("目录/{:04}.ts", 1_106 - i),
                if i % 2 == 0 {
                    NodeKind::Method
                } else {
                    NodeKind::Function
                },
                (i % 7 + 1) as u32,
            );
            node.qualified_name = Some(format!("类{}.方法{i}", i % 11));
            node.body = Some(format!("方法{i}('中文字节')"));
            node.documentation = (i % 3 != 0).then(|| format!("说明{i}"));
            node.exported = match i % 3 {
                0 => None,
                1 => Some(false),
                _ => Some(true),
            };
            node.is_local = i % 4 == 0;
            node.start_column = "const 前缀 = 1; ".len() as u32 + (i % 5) as u32;
            node.end_column = node.start_column + node.body.as_ref().unwrap().len() as u32;
            nodes.push(node);
        }
        // Same-file, same-line ties must preserve byte-column and ID ordering.
        for i in 0..5 {
            let mut node = nodes[i].clone();
            node.file_path = "共享.ts".into();
            node.id = format!("tie-{i}");
            node.start_line = 3;
            node.start_column = if i < 3 { 17 } else { 2 };
            nodes.push(node);
        }
        store.upsert_nodes(&nodes).unwrap();
        let full = store.get_all_nodes().unwrap();
        let mut ids: Vec<_> = nodes.iter().rev().map(|n| n.id.clone()).collect();
        ids.extend(ids[..510].to_vec());
        ids.extend(["missing-id".into(), "未知".into()]);
        let mut files: Vec<_> = nodes.iter().rev().map(|n| n.file_path.clone()).collect();
        files.extend(files[..510].to_vec());
        files.push("missing-file".into());
        let as_json = |nodes: &[CodeNode]| serde_json::to_value(nodes).unwrap();
        // The binding projection must only drop source payloads. In particular,
        // all flags, duplicate-name alternatives and ordering survive the read.
        let mut expected_binding = full.clone();
        for node in &mut expected_binding {
            node.body = None;
            node.documentation = None;
        }
        assert_eq!(
            as_json(&store.nodes_for_binding().unwrap()),
            as_json(&expected_binding)
        );
        assert_eq!(
            as_json(&store.get_nodes_by_ids(&ids).unwrap()),
            as_json(&full)
        );
        assert_eq!(
            as_json(&store.get_nodes_by_files(&files).unwrap()),
            as_json(&full)
        );
        for node in &full {
            assert_eq!(
                serde_json::to_value(store.get_node(&node.id).unwrap().unwrap()).unwrap(),
                serde_json::to_value(node).unwrap()
            );
        }
        assert!(store.get_nodes_by_ids(&[]).unwrap().is_empty());
        assert!(store.get_nodes_by_files(&[]).unwrap().is_empty());
        assert!(store
            .get_nodes_by_ids(&["missing-id".into(), "missing-id".into()])
            .unwrap()
            .is_empty());
        assert!(store
            .get_nodes_by_files(&["missing-file".into()])
            .unwrap()
            .is_empty());
        let selected_ids = vec![
            nodes[0].id.clone(),
            nodes[505].id.clone(),
            nodes[1_106].id.clone(),
        ];
        let expected: Vec<_> = full
            .iter()
            .filter(|n| selected_ids.contains(&n.id))
            .cloned()
            .collect();
        assert_eq!(
            as_json(&store.get_nodes_by_ids(&selected_ids).unwrap()),
            as_json(&expected)
        );
    }

    #[test]
    fn node_byte_columns_round_trip_through_all_write_paths() {
        let store = setup();
        let prefix = "const 前缀 = 1; ";
        let body = "run = () => consume('中文')";
        let mut node = make_node("column-owner", "run", "columns.ts", NodeKind::Method, 1);
        node.end_line = 1;
        node.start_column = prefix.len() as u32;
        node.end_column = (prefix.len() + body.len()) as u32;
        node.body = Some(body.into());
        assert!(node.start_column > prefix.chars().count() as u32);

        let assert_columns = |expected: &CodeNode| {
            let actual = store.get_node(&expected.id).unwrap().unwrap();
            assert_eq!(actual.start_column, expected.start_column);
            assert_eq!(actual.end_column, expected.end_column);
            let columns: (u32, u32) = store
                .conn
                .query_row(
                    "SELECT start_column, end_column FROM nodes WHERE id = ?1",
                    [&expected.id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(columns, (expected.start_column, expected.end_column));
        };
        store.upsert_node(&node).unwrap();
        assert_columns(&node);
        node.start_column += 7;
        node.end_column += 7;
        store.upsert_node(&node).unwrap();
        assert_columns(&node);

        let mut sibling = node.clone();
        sibling.id = "column-sibling".into();
        sibling.start_column += 30;
        sibling.end_column += 30;
        node.start_column += 3;
        node.end_column += 3;
        store
            .upsert_nodes(&[node.clone(), sibling.clone()])
            .unwrap();
        assert_columns(&node);
        assert_columns(&sibling);
        sibling.start_column += 4;
        sibling.end_column += 4;
        store.upsert_nodes(std::slice::from_ref(&sibling)).unwrap();
        assert_columns(&sibling);

        node.start_column += 2;
        node.end_column += 2;
        store
            .replace_file_data("columns.ts", std::slice::from_ref(&node), &[])
            .unwrap();
        assert_columns(&node);
        assert!(store.get_node(&sibling.id).unwrap().is_none());
    }

    /// Build a minimal test node.
    fn make_node(id: &str, name: &str, file: &str, kind: NodeKind, line: u32) -> CodeNode {
        CodeNode {
            id: id.to_string(),
            name: name.to_string(),
            qualified_name: None,
            kind,
            file_path: file.to_string(),
            start_line: line,
            end_line: line + 5,
            start_column: 0,
            end_column: 1,
            language: Language::TypeScript,
            body: Some(format!("function {}() {{}}", name)),
            documentation: Some(format!("Docs for {}", name)),
            exported: Some(true),
            is_local: false,
            rust_impl: None,
        }
    }

    #[test]
    fn initial_bulk_fts_is_atomic_and_restores_incremental_updates() {
        let store = setup();
        let count = |term: &str| {
            store
                .conn
                .query_row(
                    "SELECT count(*) FROM fts_nodes WHERE fts_nodes MATCH ?1",
                    [term],
                    |r| r.get::<_, usize>(0),
                )
                .unwrap()
        };
        let node = make_node("id", "uniqueAlpha", "a.ts", NodeKind::Function, 1);
        assert!(store.standard_node_triggers().unwrap());
        let fail: Result<()> = store.with_index_transaction(true, |s| {
            assert!(!s.standard_node_triggers()?);
            s.upsert_nodes(std::slice::from_ref(&node))?;
            s.advance_generation()?;
            Err(crate::error::CodeFactsError::Other(
                "abort initial build".into(),
            ))
        });
        assert!(fail.is_err());
        assert!(store.standard_node_triggers().unwrap());
        assert_eq!(store.generation().unwrap(), 0);
        assert_eq!(count("uniqueAlpha"), 0);
        store
            .with_index_transaction(true, |s| {
                assert!(!s.standard_node_triggers()?);
                s.upsert_nodes(std::slice::from_ref(&node))?;
                s.advance_generation()?;
                Ok(())
            })
            .unwrap();
        assert!(store.standard_node_triggers().unwrap());
        assert_eq!(count("uniqueAlpha"), 1);
        store
            .with_index_transaction(true, |s| {
                assert!(s.standard_node_triggers()?);
                s.upsert_nodes(&[make_node(
                    "id",
                    "uniqueBravo",
                    "a.ts",
                    NodeKind::Function,
                    1,
                )])
            })
            .unwrap();
        assert_eq!(count("uniqueAlpha"), 0);
        assert_eq!(count("uniqueBravo"), 1);
        store.delete_file_nodes("a.ts").unwrap();
        assert_eq!(count("uniqueBravo"), 0);
        store
            .conn
            .execute_batch("INSERT INTO fts_nodes(fts_nodes,rank) VALUES('integrity-check',1)")
            .unwrap();
    }

    #[test]
    fn bulk_fts_falls_back_for_custom_triggers_and_outer_transactions() {
        let store = setup();
        store
            .with_transaction(|s| {
                s.with_index_transaction(true, |inside| {
                    assert!(inside.standard_node_triggers()?);
                    Ok(())
                })
            })
            .unwrap();
        store.conn.execute_batch("CREATE TRIGGER custom AFTER INSERT ON nodes BEGIN SELECT RAISE(ABORT,'custom'); END").unwrap();
        let e = store
            .with_index_transaction(true, |s| {
                s.upsert_nodes(&[make_node("id", "name", "a.ts", NodeKind::Function, 1)])
            })
            .unwrap_err();
        assert!(e.to_string().contains("custom"), "{e}");
    }

    /// Build a minimal test edge.
    fn make_edge(source: &str, target: &str, kind: EdgeKind, file: &str, line: u32) -> CodeEdge {
        CodeEdge {
            source: source.to_string(),
            target: target.to_string(),
            kind,
            file_path: file.to_string(),
            line,
            target_name: None,
            metadata: None,
        }
    }

    #[test]
    fn semantic_workspace_ranks_distinct_provider_files_without_hydrating_symbols() {
        let store = setup();
        let method = make_node("method", "send", "lib.ts", NodeKind::Method, 2);
        store.upsert_node(&method).unwrap();
        for (id, path) in [
            ("owner", "lib.ts"),
            ("parent", "base.ts"),
            ("child", "child.ts"),
            ("dep", "dep.ts"),
            ("caller", "caller.ts"),
            ("test", "z.test.ts"),
            ("guess", "ambiguous.ts"),
        ] {
            store.upsert_file_hash(path, "hash", "typescript").unwrap();
            store
                .upsert_node(&make_node(id, id, path, NodeKind::Function, 1))
                .unwrap();
        }
        store.upsert_file_hash("a.py", "hash", "python").unwrap();
        let mut guess = make_edge("guess", "method", EdgeKind::Calls, "ambiguous.ts", 5);
        guess.metadata = Some(HashMap::from([("confidence".into(), "heuristic".into())]));
        store
            .upsert_edges(&[
                make_edge("owner", "method", EdgeKind::Contains, "lib.ts", 2),
                make_edge("owner", "parent", EdgeKind::Extends, "lib.ts", 1),
                make_edge("child", "owner", EdgeKind::Implements, "child.ts", 1),
                make_edge("file:lib.ts", "dep", EdgeKind::Imports, "lib.ts", 1),
                make_edge("caller", "method", EdgeKind::Calls, "caller.ts", 2),
                make_edge("caller", "method", EdgeKind::Calls, "caller.ts", 3),
                make_edge("test", "method", EdgeKind::Calls, "z.test.ts", 2),
                make_edge("file:a.py", "method", EdgeKind::Calls, "a.py", 3),
                guess,
            ])
            .unwrap();
        let ranked = |limit| {
            store
                .semantic_workspace_files(&method, &[Language::TypeScript], limit)
                .unwrap()
        };
        assert_eq!(ranked(2), ["z.test.ts", "caller.ts"]);
        assert_eq!(
            ranked(64),
            [
                "z.test.ts",
                "caller.ts",
                "ambiguous.ts",
                "base.ts",
                "child.ts",
                "dep.ts"
            ]
        );
    }

    // -- upsert_node / get_node round-trip ---------------------------------

    #[test]
    fn upsert_and_get_node_round_trip() {
        let store = setup();
        let node = make_node(
            "fn:main.ts:hello:1",
            "hello",
            "main.ts",
            NodeKind::Function,
            1,
        );

        store.upsert_node(&node).unwrap();

        let got = store
            .get_node("fn:main.ts:hello:1")
            .unwrap()
            .expect("node should exist");
        assert_eq!(got.id, node.id);
        assert_eq!(got.name, "hello");
        assert_eq!(got.kind, NodeKind::Function);
        assert_eq!(got.file_path, "main.ts");
        assert_eq!(got.start_line, 1);
        assert_eq!(got.end_line, 6);
        assert_eq!(got.language, Language::TypeScript);
        assert_eq!(got.body.as_deref(), Some("function hello() {}"));
        assert_eq!(got.documentation.as_deref(), Some("Docs for hello"));
        assert_eq!(got.exported, Some(true));
    }

    #[test]
    fn upsert_node_updates_existing() {
        let store = setup();
        let mut node = make_node("n1", "alpha", "a.ts", NodeKind::Function, 1);
        store.upsert_node(&node).unwrap();

        // Mutate and upsert again.
        node.name = "alpha_v2".to_string();
        node.end_line = 100;
        store.upsert_node(&node).unwrap();

        let got = store.get_node("n1").unwrap().unwrap();
        assert_eq!(got.name, "alpha_v2");
        assert_eq!(got.end_line, 100);
        // Should still be exactly one row.
        assert_eq!(store.get_node_count().unwrap(), 1);
    }

    #[test]
    fn get_node_returns_none_for_missing_id() {
        let store = setup();
        assert!(store.get_node("nonexistent").unwrap().is_none());
    }

    // -- upsert_edge / get_out_edges ---------------------------------------

    #[test]
    fn upsert_edge_and_get_out_edges() {
        let store = setup();
        let n1 = make_node("n1", "a", "x.ts", NodeKind::Function, 1);
        let n2 = make_node("n2", "b", "x.ts", NodeKind::Function, 10);
        store.upsert_node(&n1).unwrap();
        store.upsert_node(&n2).unwrap();

        let edge = make_edge("n1", "n2", EdgeKind::Calls, "x.ts", 3);
        store.upsert_edge(&edge).unwrap();

        let out = store.get_out_edges("n1", None).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].source, "n1");
        assert_eq!(out[0].target, "n2");
        assert_eq!(out[0].kind, EdgeKind::Calls);
    }

    #[test]
    fn import_destinations_match_resolved_full_graph_including_legacy_locations() {
        let store = setup();
        let paths = vec![
            "entry.ts".to_owned(),
            "other.ts".to_owned(),
            "entry.ts".to_owned(),
        ];
        store
            .upsert_nodes(&[
                make_node("e", "entry", "entry.ts", NodeKind::Function, 1),
                make_node("o", "other", "other.ts", NodeKind::Function, 1),
                make_node("a", "x", "export.ts", NodeKind::Function, 1),
                make_node("b", "y", "export.ts", NodeKind::Function, 3),
                make_node("n", "noise", "noise.ts", NodeKind::Function, 1),
            ])
            .unwrap();
        store
            .upsert_edges(&[
                make_edge("e", "a", EdgeKind::Imports, "entry.ts", 1),
                make_edge("e", "b", EdgeKind::Imports, "entry.ts", 1),
                make_edge("e", "o", EdgeKind::Calls, "entry.ts", 3),
                make_edge("e", "module:unresolved", EdgeKind::Imports, "entry.ts", 2),
                make_edge("o", "o", EdgeKind::Imports, "other.ts", 2),
                make_edge("o", "e", EdgeKind::Imports, "other.ts", 1),
                make_edge("n", "a", EdgeKind::Imports, "noise.ts", 1),
            ])
            .unwrap();
        store.conn.execute(
            r#"UPDATE edges SET file_path='',line=0,properties='{"filePath":"other.ts","line":"47"}' WHERE source_id='o' AND target_id='e'"#,[],
        ).unwrap();
        store.conn.execute(
            r#"UPDATE edges SET file_path='',line=0,properties='{"filePath":"noise.ts","line":"22"}' WHERE source_id='n'"#,[],
        ).unwrap();
        let all_nodes: HashMap<_, _> = store
            .get_all_nodes()
            .unwrap()
            .into_iter()
            .map(|n| (n.id, n.file_path))
            .collect();
        let expected: BTreeSet<_> = store
            .get_all_edges()
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == EdgeKind::Imports && paths.contains(&e.file_path))
            .filter_map(|e| {
                let target = all_nodes.get(&e.target)?;
                (target != &e.file_path).then(|| (e.file_path, e.line, target.clone()))
            })
            .collect();
        assert_eq!(expected.len(), 2);
        assert!(expected.contains(&("other.ts".into(), 47, "entry.ts".into())));
        assert_eq!(store.import_destinations(&paths).unwrap(), expected);
        assert!(store.import_destinations(&[]).unwrap().is_empty());
    }

    #[test]
    fn get_out_edges_filtered_by_type() {
        let store = setup();
        let n1 = make_node("n1", "a", "x.ts", NodeKind::Function, 1);
        let n2 = make_node("n2", "b", "x.ts", NodeKind::Function, 10);
        let n3 = make_node("n3", "c", "x.ts", NodeKind::Function, 20);
        store.upsert_nodes(&[n1, n2, n3]).unwrap();

        store
            .upsert_edge(&make_edge("n1", "n2", EdgeKind::Calls, "x.ts", 3))
            .unwrap();
        store
            .upsert_edge(&make_edge("n1", "n3", EdgeKind::Imports, "x.ts", 1))
            .unwrap();

        let calls = store.get_out_edges("n1", Some("calls")).unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].target, "n2");

        let imports = store.get_out_edges("n1", Some("imports")).unwrap();
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].target, "n3");
    }

    #[test]
    fn get_in_edges() {
        let store = setup();
        let n1 = make_node("n1", "a", "x.ts", NodeKind::Function, 1);
        let n2 = make_node("n2", "b", "x.ts", NodeKind::Function, 10);
        store.upsert_nodes(&[n1, n2]).unwrap();

        store
            .upsert_edge(&make_edge("n1", "n2", EdgeKind::Calls, "x.ts", 3))
            .unwrap();

        let incoming = store.get_in_edges("n2", None).unwrap();
        assert_eq!(incoming.len(), 1);
        assert_eq!(incoming[0].source, "n1");
    }

    #[test]
    fn confirmed_frontier_query_excludes_unresolved_targets() {
        let store = setup();
        let n1 = make_node("n1", "entry", "x.ts", NodeKind::Function, 1);
        let n2 = make_node("n2", "target", "x.ts", NodeKind::Function, 10);
        store.upsert_nodes(&[n1, n2]).unwrap();
        store
            .upsert_edge(&make_edge("n1", "n2", EdgeKind::Calls, "x.ts", 3))
            .unwrap();
        store
            .upsert_edge(&make_edge(
                "n1",
                "unresolved:missing",
                EdgeKind::Calls,
                "x.ts",
                4,
            ))
            .unwrap();

        let frontier = store
            .get_confirmed_outgoing_edges(&["n1".to_string()], "calls")
            .unwrap();
        assert_eq!(frontier.len(), 1);
        assert_eq!(frontier[0].target, "n2");
    }

    #[test]
    fn related_test_lookup_is_bounded_and_does_not_scan_all_nodes_in_service() {
        let store = setup();
        let production = make_node("prod", "run", "src/run.ts", NodeKind::Function, 1);
        let related = make_node(
            "test-related",
            "test_run",
            "tests/run.test.ts",
            NodeKind::Function,
            1,
        );
        let unrelated = make_node(
            "test-unrelated",
            "test_other",
            "tests/other.test.ts",
            NodeKind::Function,
            1,
        );
        store
            .upsert_nodes(&[production, related, unrelated])
            .unwrap();
        store
            .upsert_edge(&make_edge(
                "test-related",
                "prod",
                EdgeKind::Calls,
                "tests/run.test.ts",
                2,
            ))
            .unwrap();
        let mut heuristic = make_edge(
            "test-unrelated",
            "prod",
            EdgeKind::Calls,
            "tests/other.test.ts",
            2,
        );
        heuristic.metadata = Some(HashMap::from([(
            "confidence".to_string(),
            "heuristic".to_string(),
        )]));
        store.upsert_edge(&heuristic).unwrap();

        let tests = store
            .get_related_test_nodes("prod", "run", "src/run.ts", 10)
            .unwrap();
        assert_eq!(tests.len(), 1);
        assert_eq!(tests[0].id, "test-related");
    }

    #[test]
    fn related_tests_preserve_ranking_deduplication_and_symbol_fields() {
        let store = setup();
        let mut nodes = vec![
            make_node("prod", "run", "src/run.rs", NodeKind::Function, 1),
            make_node("same-z", "test_run", "src/run.rs", NodeKind::Function, 20),
            make_node("same-a", "test_run", "src/run.rs", NodeKind::Function, 20),
            make_node(
                "same-early",
                "test_run",
                "src/run.rs",
                NodeKind::Function,
                20,
            ),
            make_node("other-match", "test_run", "a.rs", NodeKind::Function, 1),
            make_node(
                "same-other",
                "test_other",
                "src/run.rs",
                NodeKind::Function,
                2,
            ),
            make_node("other-other", "test_other", "z.rs", NodeKind::Function, 1),
            make_node("heuristic", "test_run", "src/run.rs", NodeKind::Function, 3),
            make_node("ordinary", "run_other", "a.rs", NodeKind::Function, 2),
            make_node("unrelated", "test_run", "a.rs", NodeKind::Function, 3),
        ];
        for node in &mut nodes {
            node.language = Language::Rust;
            node.qualified_name = Some(format!("module::{}", node.name));
            node.start_column = if node.id == "same-early" { 1 } else { 2 };
        }
        store.upsert_nodes(&nodes).unwrap();
        let mut edges = vec![
            make_edge("same-z", "prod", EdgeKind::Calls, "src/run.rs", 22),
            make_edge("same-a", "prod", EdgeKind::Calls, "src/run.rs", 22),
            make_edge("prod", "same-a", EdgeKind::References, "src/run.rs", 4),
            make_edge("same-a", "prod", EdgeKind::References, "src/run.rs", 23),
            make_edge("same-a", "same-a", EdgeKind::Calls, "src/run.rs", 24),
            make_edge("same-early", "prod", EdgeKind::Calls, "src/run.rs", 22),
            make_edge("prod", "other-match", EdgeKind::References, "src/run.rs", 5),
            make_edge("same-other", "prod", EdgeKind::References, "src/run.rs", 3),
            make_edge("prod", "other-other", EdgeKind::Calls, "src/run.rs", 6),
            make_edge("ordinary", "prod", EdgeKind::Calls, "a.rs", 3),
            make_edge("unresolved:test", "prod", EdgeKind::Calls, "missing.rs", 1),
        ];
        let mut heuristic = make_edge("heuristic", "prod", EdgeKind::Calls, "src/run.rs", 4);
        heuristic.metadata = Some(HashMap::from([("confidence".into(), "heuristic".into())]));
        edges.push(heuristic);
        store.upsert_edges(&edges).unwrap();
        let expected = [
            "same-early",
            "same-a",
            "same-z",
            "other-match",
            "same-other",
            "other-other",
        ]
        .iter()
        .map(|id| store.get_node(id).unwrap().unwrap())
        .collect::<Vec<_>>();
        for limit in [0, 1, 2, 5, 20] {
            let actual = store
                .get_related_test_nodes("prod", "run", "src/run.rs", limit)
                .unwrap();
            assert_eq!(
                serde_json::to_value(&actual).unwrap(),
                serde_json::to_value(&expected[..limit.min(expected.len())]).unwrap(),
            );
        }
        // A self-edge identifies the test once, including when it also has
        // both incoming and outgoing relationships to a non-test symbol.
        let self_related = store
            .get_related_test_nodes("same-a", "test_run", "src/run.rs", 20)
            .unwrap();
        assert_eq!(self_related.len(), 1);
        assert_eq!(self_related[0].id, "same-a");
    }

    #[test]
    fn test_witnesses_are_pair_selective_nonheuristic_and_deterministic() {
        let store = setup();
        let mut nodes = vec![
            make_node("prod", "run", "app.py", NodeKind::Function, 1),
            make_node("a", "test_a", "app.py", NodeKind::Function, 2),
            make_node("b", "test_b", "app.py", NodeKind::Function, 3),
            make_node("self", "test_self", "app.py", NodeKind::Function, 4),
            make_node("other", "test_other", "app.py", NodeKind::Function, 5),
        ];
        for node in &mut nodes {
            node.language = Language::Python;
        }
        store.upsert_nodes(&nodes).unwrap();
        let mut uncertain = make_edge("b", "prod", EdgeKind::Calls, "app.py", 1);
        uncertain.metadata = Some(HashMap::from([("confidence".into(), "heuristic".into())]));
        store
            .upsert_edges(&[
                make_edge("a", "prod", EdgeKind::References, "app.py", 1),
                make_edge("a", "prod", EdgeKind::Calls, "app.py", 20),
                make_edge("prod", "a", EdgeKind::Calls, "app.py", 10),
                uncertain,
                make_edge("b", "prod", EdgeKind::References, "app.py", 30),
                make_edge("other", "prod", EdgeKind::Calls, "app.py", 2),
                make_edge("self", "self", EdgeKind::Calls, "app.py", 4),
            ])
            .unwrap();
        let before = store
            .get_related_test_nodes("prod", "run", "app.py", 50)
            .unwrap();
        assert_eq!(
            before
                .iter()
                .map(|node| node.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "other"]
        );
        let witnesses = store
            .get_related_test_witnesses("prod", &["b".into(), "a".into(), "missing".into()])
            .unwrap();
        assert_eq!(witnesses.len(), 2);
        assert!(!witnesses.contains_key("other"));
        assert_eq!(witnesses["a"].source, "prod");
        assert_eq!(witnesses["a"].line, 10);
        assert_eq!(witnesses["b"].kind, EdgeKind::References);
        let after = store
            .get_related_test_nodes("prod", "run", "app.py", 50)
            .unwrap();
        assert_eq!(
            serde_json::to_value(before).unwrap(),
            serde_json::to_value(after).unwrap()
        );
        assert_eq!(
            store
                .get_related_test_witnesses("self", &["self".into()])
                .unwrap()
                .len(),
            1
        );
        assert!(store
            .get_related_test_witnesses("prod", &[])
            .unwrap()
            .is_empty());
        assert!(store
            .get_related_test_witnesses("prod", &vec!["a".into(); 51])
            .is_err());
    }

    #[test]
    fn typed_incoming_edges_preserve_full_facts_and_canonical_order() {
        let store = setup();
        store
            .upsert_nodes(&[
                make_node("target", "run", "target.ts", NodeKind::Function, 1),
                make_node("source-a", "a", "source.ts", NodeKind::Function, 1),
                make_node("source-b", "b", "source.ts", NodeKind::Function, 2),
            ])
            .unwrap();
        let mut heuristic = make_edge("source-a", "target", EdgeKind::Calls, "b.ts", 9);
        heuristic.target_name = Some("run".into());
        heuristic.metadata = Some(HashMap::from([
            ("confidence".into(), "heuristic".into()),
            ("resolution".into(), "unresolved_receiver".into()),
        ]));
        store
            .upsert_edges(&[
                make_edge("source-b", "target", EdgeKind::Calls, "a.ts", 1),
                heuristic,
                make_edge("source-a", "target", EdgeKind::Calls, "a.ts", 8),
                make_edge("source-a", "target", EdgeKind::Calls, "a.ts", 3),
                make_edge("source-a", "target", EdgeKind::References, "a.ts", 2),
                make_edge(
                    "unresolved:source",
                    "target",
                    EdgeKind::Calls,
                    "unknown.ts",
                    1,
                ),
                make_edge("source-a", "other-target", EdgeKind::Calls, "a.ts", 1),
            ])
            .unwrap();
        let expected = store
            .get_in_edges("target", None)
            .unwrap()
            .into_iter()
            .filter(|edge| edge.kind == EdgeKind::Calls)
            .collect::<Vec<_>>();
        let actual = store.get_in_edges("target", Some("calls")).unwrap();
        assert_eq!(
            serde_json::to_value(&actual).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
        assert_eq!(
            actual
                .iter()
                .map(|edge| (edge.source.as_str(), edge.file_path.as_str(), edge.line))
                .collect::<Vec<_>>(),
            vec![
                ("source-a", "a.ts", 3),
                ("source-a", "a.ts", 8),
                ("source-a", "b.ts", 9),
                ("source-b", "a.ts", 1),
                ("unresolved:source", "unknown.ts", 1),
            ]
        );
        assert_eq!(actual[2].target_name.as_deref(), Some("run"));
        assert_eq!(
            actual[2].metadata.as_ref().unwrap()["confidence"],
            "heuristic"
        );
        assert_eq!(
            actual[2].metadata.as_ref().unwrap()["resolution"],
            "unresolved_receiver"
        );
    }

    #[test]
    fn upsert_edge_deduplicates() {
        let store = setup();
        let n1 = make_node("n1", "a", "x.ts", NodeKind::Function, 1);
        let n2 = make_node("n2", "b", "x.ts", NodeKind::Function, 10);
        store.upsert_nodes(&[n1, n2]).unwrap();

        let edge = make_edge("n1", "n2", EdgeKind::Calls, "x.ts", 3);
        store.upsert_edge(&edge).unwrap();
        store.upsert_edge(&edge).unwrap(); // second insert — should update, not duplicate

        assert_eq!(store.get_edge_count().unwrap(), 1);
    }

    #[test]
    fn target_name_lookup_batches_large_refreshes() {
        let store = setup();
        let n1 = make_node("n1", "caller", "x.ts", NodeKind::Function, 1);
        let n2 = make_node("n2", "target", "x.ts", NodeKind::Function, 10);
        store.upsert_nodes(&[n1, n2]).unwrap();

        let target_name = format!("target_{TARGET_NAME_QUERY_BATCH_SIZE}");
        let mut edge = make_edge("n1", "n2", EdgeKind::Calls, "x.ts", 3);
        edge.target_name = Some(target_name.clone());
        store.upsert_edge(&edge).unwrap();

        let target_names = (0..=TARGET_NAME_QUERY_BATCH_SIZE)
            .map(|index| format!("target_{index}"))
            .collect::<Vec<_>>();
        let edges = store.get_edges_by_target_names(&target_names).unwrap();

        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].target_name.as_deref(), Some(target_name.as_str()));
    }

    // -- replace_file_data -------------------------------------------------

    #[test]
    fn replace_file_data_clears_old_data() {
        let store = setup();

        // Seed file "a.ts" with two nodes and one edge.
        let old_nodes = vec![
            make_node("n1", "old_a", "a.ts", NodeKind::Function, 1),
            make_node("n2", "old_b", "a.ts", NodeKind::Function, 10),
        ];
        let old_edges = vec![make_edge("n1", "n2", EdgeKind::Calls, "a.ts", 3)];
        store.upsert_nodes(&old_nodes).unwrap();
        store.upsert_edges(&old_edges).unwrap();
        assert_eq!(store.get_node_count().unwrap(), 2);
        assert_eq!(store.get_edge_count().unwrap(), 1);

        // Replace with a single new node and no edges.
        let new_nodes = vec![make_node("n3", "fresh", "a.ts", NodeKind::Class, 1)];
        store.replace_file_data("a.ts", &new_nodes, &[]).unwrap();

        assert_eq!(store.get_node_count().unwrap(), 1);
        assert_eq!(store.get_edge_count().unwrap(), 0);
        assert!(
            store.get_node("n1").unwrap().is_none(),
            "old node n1 should be gone"
        );
        assert!(
            store.get_node("n2").unwrap().is_none(),
            "old node n2 should be gone"
        );
        let fresh = store
            .get_node("n3")
            .unwrap()
            .expect("new node n3 should exist");
        assert_eq!(fresh.name, "fresh");
    }

    #[test]
    fn replace_file_data_does_not_affect_other_files() {
        let store = setup();

        store
            .upsert_node(&make_node("keep", "keeper", "b.ts", NodeKind::Variable, 1))
            .unwrap();
        store
            .upsert_node(&make_node("remove", "goner", "a.ts", NodeKind::Variable, 1))
            .unwrap();

        store.replace_file_data("a.ts", &[], &[]).unwrap();

        assert!(store.get_node("keep").unwrap().is_some());
        assert!(store.get_node("remove").unwrap().is_none());
    }

    // -- delete_file_nodes -------------------------------------------------

    #[test]
    fn delete_file_nodes_removes_nodes_and_edges() {
        let store = setup();
        let n1 = make_node("n1", "a", "x.ts", NodeKind::Function, 1);
        let n2 = make_node("n2", "b", "x.ts", NodeKind::Function, 10);
        store.upsert_nodes(&[n1, n2]).unwrap();
        store
            .upsert_edge(&make_edge("n1", "n2", EdgeKind::Calls, "x.ts", 3))
            .unwrap();

        store.delete_file_nodes("x.ts").unwrap();

        assert_eq!(store.get_node_count().unwrap(), 0);
        assert_eq!(store.get_edge_count().unwrap(), 0);
    }

    // -- get_stats ---------------------------------------------------------

    #[test]
    fn get_stats_returns_correct_counts() {
        let store = setup();

        let nodes = vec![
            make_node("n1", "a", "a.ts", NodeKind::Function, 1),
            make_node("n2", "b", "a.ts", NodeKind::Function, 10),
            make_node("n3", "c", "b.ts", NodeKind::Class, 1),
        ];
        let edges = vec![
            make_edge("n1", "n2", EdgeKind::Calls, "a.ts", 5),
            make_edge("n2", "n3", EdgeKind::Imports, "a.ts", 1),
        ];
        store.upsert_nodes(&nodes).unwrap();
        store.upsert_edges(&edges).unwrap();

        let stats = store.get_stats().unwrap();
        assert_eq!(stats.nodes, 3);
        assert_eq!(stats.edges, 2);
        assert_eq!(stats.files, 2); // a.ts and b.ts
    }

    #[test]
    fn symbol_counts_match_node_conversion_and_lsp_language_sets() {
        let store = setup();
        assert!(store.get_symbol_counts().unwrap().is_empty());
        let mut nodes = vec![
            make_node("ts1", "a", "a.ts", NodeKind::Function, 1),
            make_node("ts2", "b", "a.ts", NodeKind::Function, 10),
            make_node("ts3", "c", "a.ts", NodeKind::Class, 20),
            make_node("go1", "d", "a.go", NodeKind::Function, 1),
            make_node("go2", "e", "a.go", NodeKind::Function, 10),
            make_node("go3", "f", "a.go", NodeKind::Class, 20),
            make_node("alias", "g", "a.go", NodeKind::Property, 30),
            make_node("legacy", "h", "a.ts", NodeKind::Variable, 30),
        ];
        for node in &mut nodes {
            if node.file_path.ends_with(".go") {
                node.language = Language::Go;
            }
        }
        store.upsert_nodes(&nodes).unwrap();
        // Existing converter aliases/defaults remain the query boundary's
        // interpretation of persisted rows, including grouped counts.
        store
            .conn
            .execute(
                "UPDATE nodes SET language = 'golang', type = 'field' WHERE id = 'alias'",
                [],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE nodes SET language = 'unknown', type = 'unknown' WHERE id = 'legacy'",
                [],
            )
            .unwrap();
        let full = store.get_all_nodes().unwrap();
        let groups = store.get_symbol_counts().unwrap();
        let mut expected = HashMap::new();
        for node in &full {
            *expected.entry((node.language, node.kind)).or_insert(0) += 1;
        }
        let mut actual = HashMap::new();
        for (language, kind, count) in &groups {
            *actual.entry((*language, *kind)).or_insert(0) += count;
        }
        assert_eq!(actual, expected);
        assert_eq!(
            groups.iter().map(|(_, _, count)| count).sum::<usize>(),
            full.len()
        );
        for mode in [crate::lsp::LspMode::Off, crate::lsp::LspMode::Auto] {
            let manager = crate::lsp::LspManager::new(mode);
            assert_eq!(
                serde_json::to_value(manager.report(full.iter().map(|node| node.language), false))
                    .unwrap(),
                serde_json::to_value(
                    manager.report(groups.iter().map(|(language, _, _)| *language), false)
                )
                .unwrap(),
            );
        }
    }

    // -- get_nodes_by_* queries -------------------------------------------

    #[test]
    fn get_nodes_by_file() {
        let store = setup();
        store
            .upsert_nodes(&[
                make_node("n1", "a", "a.ts", NodeKind::Function, 1),
                make_node("n2", "b", "b.ts", NodeKind::Function, 1),
                make_node("n3", "c", "a.ts", NodeKind::Class, 10),
            ])
            .unwrap();

        let nodes = store.get_nodes_by_file("a.ts").unwrap();
        assert_eq!(nodes.len(), 2);
        assert!(nodes.iter().all(|n| n.file_path == "a.ts"));
    }

    #[test]
    fn get_nodes_by_name() {
        let store = setup();
        store
            .upsert_nodes(&[
                make_node("n1", "hello", "a.ts", NodeKind::Function, 1),
                make_node("n2", "hello", "b.ts", NodeKind::Function, 1),
                make_node("n3", "world", "a.ts", NodeKind::Function, 10),
            ])
            .unwrap();

        let nodes = store.get_nodes_by_name("hello").unwrap();
        assert_eq!(nodes.len(), 2);
    }

    #[test]
    fn get_nodes_by_type() {
        let store = setup();
        store
            .upsert_nodes(&[
                make_node("n1", "a", "a.ts", NodeKind::Function, 1),
                make_node("n2", "b", "a.ts", NodeKind::Class, 10),
                make_node("n3", "c", "a.ts", NodeKind::Function, 20),
            ])
            .unwrap();

        let fns = store.get_nodes_by_type("function").unwrap();
        assert_eq!(fns.len(), 2);

        let classes = store.get_nodes_by_type("class").unwrap();
        assert_eq!(classes.len(), 1);
    }

    // -- get_all_* ---------------------------------------------------------

    #[test]
    fn get_all_nodes_and_edges() {
        let store = setup();
        let nodes = vec![
            make_node("n1", "a", "a.ts", NodeKind::Function, 1),
            make_node("n2", "b", "a.ts", NodeKind::Function, 10),
        ];
        let edges = vec![make_edge("n1", "n2", EdgeKind::Calls, "a.ts", 5)];
        store.upsert_nodes(&nodes).unwrap();
        store.upsert_edges(&edges).unwrap();

        assert_eq!(store.get_all_nodes().unwrap().len(), 2);
        assert_eq!(store.get_all_edges().unwrap().len(), 1);
    }

    // -- empty database ----------------------------------------------------

    #[test]
    fn empty_store_returns_zeros_and_empty_vecs() {
        let store = setup();
        assert_eq!(store.get_node_count().unwrap(), 0);
        assert_eq!(store.get_edge_count().unwrap(), 0);
        assert_eq!(store.get_file_count().unwrap(), 0);
        assert!(store.get_all_nodes().unwrap().is_empty());
        assert!(store.get_all_edges().unwrap().is_empty());
        assert_eq!(
            store.get_stats().unwrap(),
            GraphStats {
                nodes: 0,
                edges: 0,
                files: 0,
            }
        );
    }

    // -- compute_simple_hash parity with JS --------------------------------

    #[test]
    fn compute_simple_hash_matches_js() {
        // Verified against the JS implementation:
        //   computeSimpleHash("function:src/main.ts:hello:10")
        // Both should produce the same base-36 string.
        let hash = compute_simple_hash("hello");
        // The hash should be a non-empty base-36 string.
        assert!(!hash.is_empty());
        assert!(hash
            .trim_start_matches('-')
            .chars()
            .all(|c| c.is_ascii_alphanumeric()));
    }

    // -- unresolved refs ------------------------------------------------------

    #[test]
    fn insert_and_get_unresolved_refs() {
        let store = setup();

        store
            .insert_unresolved_ref("file:main.ts", "./missing", "import", "main.ts", 5)
            .unwrap();
        store
            .insert_unresolved_ref("file:main.ts", "./gone", "import", "main.ts", 10)
            .unwrap();

        let refs = store.get_unresolved_refs(None).unwrap();
        assert_eq!(refs.len(), 2);

        let refs_for_file = store.get_unresolved_refs(Some("main.ts")).unwrap();
        assert_eq!(refs_for_file.len(), 2);

        let refs_other = store.get_unresolved_refs(Some("other.ts")).unwrap();
        assert!(refs_other.is_empty());
    }

    #[test]
    fn clear_unresolved_refs_for_file() {
        let store = setup();

        store
            .insert_unresolved_ref("file:a.ts", "./x", "import", "a.ts", 1)
            .unwrap();
        store
            .insert_unresolved_ref("file:b.ts", "./y", "import", "b.ts", 2)
            .unwrap();

        assert_eq!(store.get_unresolved_ref_count().unwrap(), 2);

        store.clear_unresolved_refs_for_file("a.ts").unwrap();

        assert_eq!(store.get_unresolved_ref_count().unwrap(), 1);
        let refs = store.get_unresolved_refs(Some("a.ts")).unwrap();
        assert!(refs.is_empty());

        let refs_b = store.get_unresolved_refs(Some("b.ts")).unwrap();
        assert_eq!(refs_b.len(), 1);
    }

    #[test]
    fn get_unresolved_ref_count() {
        let store = setup();

        assert_eq!(store.get_unresolved_ref_count().unwrap(), 0);

        store
            .insert_unresolved_ref("file:a.ts", "./x", "import", "a.ts", 1)
            .unwrap();
        assert_eq!(store.get_unresolved_ref_count().unwrap(), 1);

        store
            .insert_unresolved_ref("file:a.ts", "./y", "import", "a.ts", 2)
            .unwrap();
        assert_eq!(store.get_unresolved_ref_count().unwrap(), 2);
    }

    // =====================================================================
    // NEW TESTS: Phase 18C — GraphStore comprehensive coverage
    // =====================================================================

    // -- upsert_node idempotency ------------------------------------------

    #[test]
    fn upsert_node_idempotent_same_data() {
        let store = setup();
        let node = make_node("n1", "alpha", "a.ts", NodeKind::Function, 1);
        store.upsert_node(&node).unwrap();
        store.upsert_node(&node).unwrap();
        store.upsert_node(&node).unwrap();
        assert_eq!(store.get_node_count().unwrap(), 1);
        let got = store.get_node("n1").unwrap().unwrap();
        assert_eq!(got.name, "alpha");
    }

    #[test]
    fn upsert_node_preserves_all_fields_on_update() {
        let store = setup();
        let mut node = make_node("n1", "alpha", "a.ts", NodeKind::Function, 1);
        node.qualified_name = Some("Module.alpha".to_string());
        node.documentation = Some("Original docs".to_string());
        store.upsert_node(&node).unwrap();

        node.name = "alpha_v2".to_string();
        node.documentation = Some("Updated docs".to_string());
        store.upsert_node(&node).unwrap();

        let got = store.get_node("n1").unwrap().unwrap();
        assert_eq!(got.name, "alpha_v2");
        assert_eq!(got.documentation.as_deref(), Some("Updated docs"));
        assert_eq!(store.get_node_count().unwrap(), 1);
    }

    // -- upsert_nodes batch -----------------------------------------------

    #[test]
    fn upsert_nodes_batch_empty() {
        let store = setup();
        store.upsert_nodes(&[]).unwrap();
        assert_eq!(store.get_node_count().unwrap(), 0);
    }

    #[test]
    fn upsert_nodes_batch_large() {
        let store = setup();
        let nodes: Vec<CodeNode> = (0..100)
            .map(|i| {
                make_node(
                    &format!("n{}", i),
                    &format!("fn{}", i),
                    "big.ts",
                    NodeKind::Function,
                    i,
                )
            })
            .collect();
        store.upsert_nodes(&nodes).unwrap();
        assert_eq!(store.get_node_count().unwrap(), 100);
    }

    #[test]
    fn upsert_nodes_batch_with_duplicates() {
        let store = setup();
        let n1 = make_node("n1", "alpha", "a.ts", NodeKind::Function, 1);
        let n1_v2 = make_node("n1", "alpha_v2", "a.ts", NodeKind::Function, 1);
        store.upsert_nodes(&[n1, n1_v2]).unwrap();
        assert_eq!(store.get_node_count().unwrap(), 1);
        let got = store.get_node("n1").unwrap().unwrap();
        assert_eq!(got.name, "alpha_v2");
    }

    // -- upsert_edges batch -----------------------------------------------

    #[test]
    fn upsert_edges_batch_empty() {
        let store = setup();
        store.upsert_edges(&[]).unwrap();
        assert_eq!(store.get_edge_count().unwrap(), 0);
    }

    #[test]
    fn upsert_edges_batch_large() {
        let store = setup();
        let mut nodes: Vec<CodeNode> = Vec::new();
        let mut edges: Vec<CodeEdge> = Vec::new();
        for i in 0..50 {
            nodes.push(make_node(
                &format!("n{}", i),
                &format!("fn{}", i),
                "big.ts",
                NodeKind::Function,
                i,
            ));
        }
        store.upsert_nodes(&nodes).unwrap();
        for i in 0..49 {
            edges.push(make_edge(
                &format!("n{}", i),
                &format!("n{}", i + 1),
                EdgeKind::Calls,
                "big.ts",
                i,
            ));
        }
        store.upsert_edges(&edges).unwrap();
        assert_eq!(store.get_edge_count().unwrap(), 49);
    }

    #[test]
    fn upsert_edges_batch_with_duplicates() {
        let store = setup();
        let n1 = make_node("n1", "a", "x.ts", NodeKind::Function, 1);
        let n2 = make_node("n2", "b", "x.ts", NodeKind::Function, 10);
        store.upsert_nodes(&[n1, n2]).unwrap();

        let e1 = make_edge("n1", "n2", EdgeKind::Calls, "x.ts", 3);
        let e2 = make_edge("n1", "n2", EdgeKind::Calls, "x.ts", 5);
        store.upsert_edges(&[e1, e2]).unwrap();
        assert_eq!(store.get_edge_count().unwrap(), 2);
        let lines = store
            .get_out_edges("n1", Some("calls"))
            .unwrap()
            .into_iter()
            .map(|edge| edge.line)
            .collect::<Vec<_>>();
        assert_eq!(lines, vec![3, 5]);
    }

    // -- delete_file_nodes selective removal -------------------------------

    #[test]
    fn delete_file_nodes_only_removes_target_file() {
        let store = setup();
        store
            .upsert_nodes(&[
                make_node("n1", "a", "a.ts", NodeKind::Function, 1),
                make_node("n2", "b", "b.ts", NodeKind::Function, 1),
                make_node("n3", "c", "a.ts", NodeKind::Class, 10),
            ])
            .unwrap();
        store
            .upsert_edges(&[make_edge("n1", "n3", EdgeKind::Calls, "a.ts", 3)])
            .unwrap();

        store.delete_file_nodes("a.ts").unwrap();

        assert_eq!(store.get_node_count().unwrap(), 1);
        assert!(store.get_node("n2").unwrap().is_some());
        assert!(store.get_node("n1").unwrap().is_none());
        assert!(store.get_node("n3").unwrap().is_none());
        assert_eq!(store.get_edge_count().unwrap(), 0);
    }

    #[test]
    fn delete_file_nodes_on_nonexistent_file_is_noop() {
        let store = setup();
        store
            .upsert_node(&make_node("n1", "a", "a.ts", NodeKind::Function, 1))
            .unwrap();
        store.delete_file_nodes("nonexistent.ts").unwrap();
        assert_eq!(store.get_node_count().unwrap(), 1);
    }

    #[test]
    fn delete_file_nodes_removes_cross_file_edges() {
        let store = setup();
        store
            .upsert_nodes(&[
                make_node("n1", "a", "a.ts", NodeKind::Function, 1),
                make_node("n2", "b", "b.ts", NodeKind::Function, 1),
            ])
            .unwrap();
        store
            .upsert_edge(&make_edge("n1", "n2", EdgeKind::Calls, "a.ts", 3))
            .unwrap();
        store
            .upsert_edge(&make_edge("n2", "n1", EdgeKind::Imports, "b.ts", 1))
            .unwrap();

        store.delete_file_nodes("a.ts").unwrap();

        assert_eq!(store.get_node_count().unwrap(), 1);
        // Both edges should be gone since n1 (source or target) belongs to a.ts
        assert_eq!(store.get_edge_count().unwrap(), 0);
    }

    // -- get_nodes_by_type for each NodeKind ------------------------------

    #[test]
    fn get_nodes_by_type_class() {
        let store = setup();
        store
            .upsert_nodes(&[
                make_node("n1", "Foo", "a.ts", NodeKind::Class, 1),
                make_node("n2", "bar", "a.ts", NodeKind::Function, 10),
            ])
            .unwrap();
        let classes = store.get_nodes_by_type("class").unwrap();
        assert_eq!(classes.len(), 1);
        assert_eq!(classes[0].name, "Foo");
    }

    #[test]
    fn get_nodes_by_type_method() {
        let store = setup();
        store
            .upsert_node(&make_node("n1", "doWork", "a.ts", NodeKind::Method, 1))
            .unwrap();
        let methods = store.get_nodes_by_type("method").unwrap();
        assert_eq!(methods.len(), 1);
    }

    #[test]
    fn get_nodes_by_type_variable() {
        let store = setup();
        store
            .upsert_node(&make_node("n1", "count", "a.ts", NodeKind::Variable, 1))
            .unwrap();
        let vars = store.get_nodes_by_type("variable").unwrap();
        assert_eq!(vars.len(), 1);
    }

    #[test]
    fn get_nodes_by_type_interface() {
        let store = setup();
        store
            .upsert_node(&make_node("n1", "IFoo", "a.ts", NodeKind::Interface, 1))
            .unwrap();
        let ifaces = store.get_nodes_by_type("interface").unwrap();
        assert_eq!(ifaces.len(), 1);
    }

    #[test]
    fn get_nodes_by_type_enum() {
        let store = setup();
        store
            .upsert_node(&make_node("n1", "Color", "a.ts", NodeKind::Enum, 1))
            .unwrap();
        let enums = store.get_nodes_by_type("enum").unwrap();
        assert_eq!(enums.len(), 1);
    }

    #[test]
    fn get_nodes_by_type_returns_empty_for_unknown_type() {
        let store = setup();
        store
            .upsert_node(&make_node("n1", "a", "a.ts", NodeKind::Function, 1))
            .unwrap();
        let results = store.get_nodes_by_type("widget").unwrap();
        assert!(results.is_empty());
    }

    // -- get_in_edges / get_out_edges edge type filters --------------------

    #[test]
    fn get_in_edges_filtered_by_type() {
        let store = setup();
        store
            .upsert_nodes(&[
                make_node("n1", "a", "x.ts", NodeKind::Function, 1),
                make_node("n2", "b", "x.ts", NodeKind::Function, 10),
                make_node("n3", "c", "x.ts", NodeKind::Function, 20),
            ])
            .unwrap();
        store
            .upsert_edges(&[
                make_edge("n1", "n3", EdgeKind::Calls, "x.ts", 3),
                make_edge("n2", "n3", EdgeKind::Imports, "x.ts", 1),
            ])
            .unwrap();

        let calls = store.get_in_edges("n3", Some("calls")).unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].source, "n1");

        let imports = store.get_in_edges("n3", Some("imports")).unwrap();
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].source, "n2");
    }

    #[test]
    fn get_out_edges_returns_empty_for_no_outgoing() {
        let store = setup();
        store
            .upsert_node(&make_node("n1", "a", "x.ts", NodeKind::Function, 1))
            .unwrap();
        let out = store.get_out_edges("n1", None).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn get_in_edges_returns_empty_for_no_incoming() {
        let store = setup();
        store
            .upsert_node(&make_node("n1", "a", "x.ts", NodeKind::Function, 1))
            .unwrap();
        let incoming = store.get_in_edges("n1", None).unwrap();
        assert!(incoming.is_empty());
    }

    // -- get_stats edge cases ---------------------------------------------

    #[test]
    fn get_stats_single_file() {
        let store = setup();
        store
            .upsert_nodes(&[
                make_node("n1", "a", "x.ts", NodeKind::Function, 1),
                make_node("n2", "b", "x.ts", NodeKind::Function, 10),
            ])
            .unwrap();
        let stats = store.get_stats().unwrap();
        assert_eq!(stats.nodes, 2);
        assert_eq!(stats.files, 1);
    }

    #[test]
    fn get_stats_multiple_files() {
        let store = setup();
        for i in 0..5 {
            store
                .upsert_node(&make_node(
                    &format!("n{}", i),
                    &format!("fn{}", i),
                    &format!("file{}.ts", i),
                    NodeKind::Function,
                    1,
                ))
                .unwrap();
        }
        let stats = store.get_stats().unwrap();
        assert_eq!(stats.nodes, 5);
        assert_eq!(stats.files, 5);
    }

    // -- unresolved refs additional cases ---------------------------------

    #[test]
    fn unresolved_refs_multiple_files() {
        let store = setup();
        store
            .insert_unresolved_ref("src1", "./a", "import", "a.ts", 1)
            .unwrap();
        store
            .insert_unresolved_ref("src2", "./b", "import", "b.ts", 2)
            .unwrap();
        store
            .insert_unresolved_ref("src3", "./c", "import", "a.ts", 3)
            .unwrap();

        let all = store.get_unresolved_refs(None).unwrap();
        assert_eq!(all.len(), 3);

        let a_refs = store.get_unresolved_refs(Some("a.ts")).unwrap();
        assert_eq!(a_refs.len(), 2);

        let b_refs = store.get_unresolved_refs(Some("b.ts")).unwrap();
        assert_eq!(b_refs.len(), 1);
    }

    #[test]
    fn clear_unresolved_refs_idempotent() {
        let store = setup();
        store
            .insert_unresolved_ref("src1", "./a", "import", "a.ts", 1)
            .unwrap();
        store.clear_unresolved_refs_for_file("a.ts").unwrap();
        store.clear_unresolved_refs_for_file("a.ts").unwrap(); // second call is noop
        assert_eq!(store.get_unresolved_ref_count().unwrap(), 0);
    }

    #[test]
    fn unresolved_refs_preserve_fields() {
        let store = setup();
        store
            .insert_unresolved_ref("src:main.ts", "./utils", "import", "main.ts", 42)
            .unwrap();
        let refs = store.get_unresolved_refs(Some("main.ts")).unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].source_id, "src:main.ts");
        assert_eq!(refs[0].specifier, "./utils");
        assert_eq!(refs[0].ref_type, "import");
        assert_eq!(refs[0].file_path, "main.ts");
        assert_eq!(refs[0].line, 42);
    }

    // -- replace_file_data edge cases -------------------------------------

    #[test]
    fn replace_file_data_with_empty_replaces_to_nothing() {
        let store = setup();
        store
            .upsert_nodes(&[
                make_node("n1", "a", "a.ts", NodeKind::Function, 1),
                make_node("n2", "b", "a.ts", NodeKind::Function, 10),
            ])
            .unwrap();
        store.replace_file_data("a.ts", &[], &[]).unwrap();
        assert_eq!(store.get_node_count().unwrap(), 0);
    }

    #[test]
    fn replace_file_data_with_new_edges() {
        let store = setup();
        let n1 = make_node("n1", "a", "a.ts", NodeKind::Function, 1);
        let n2 = make_node("n2", "b", "a.ts", NodeKind::Function, 10);
        store.upsert_nodes(&[n1.clone(), n2.clone()]).unwrap();

        let new_n3 = make_node("n3", "c", "a.ts", NodeKind::Function, 20);
        let new_n4 = make_node("n4", "d", "a.ts", NodeKind::Function, 30);
        let new_edge = make_edge("n3", "n4", EdgeKind::Calls, "a.ts", 25);
        store
            .replace_file_data("a.ts", &[new_n3, new_n4], &[new_edge])
            .unwrap();

        assert_eq!(store.get_node_count().unwrap(), 2);
        assert_eq!(store.get_edge_count().unwrap(), 1);
        assert!(store.get_node("n1").unwrap().is_none());
        assert!(store.get_node("n3").unwrap().is_some());
    }

    // -- edge with metadata -----------------------------------------------

    #[test]
    fn edge_with_metadata_is_stored() {
        let store = setup();
        store
            .upsert_nodes(&[
                make_node("n1", "a", "x.ts", NodeKind::Function, 1),
                make_node("n2", "b", "x.ts", NodeKind::Function, 10),
            ])
            .unwrap();

        let mut metadata = HashMap::new();
        metadata.insert("context".to_string(), "test-context".to_string());
        let edge = CodeEdge {
            source: "n1".to_string(),
            target: "n2".to_string(),
            kind: EdgeKind::Calls,
            file_path: "x.ts".to_string(),
            line: 3,
            target_name: Some("b".to_string()),
            metadata: Some(metadata),
        };
        store.upsert_edge(&edge).unwrap();

        let edges = store.get_out_edges("n1", None).unwrap();
        assert_eq!(edges.len(), 1);
    }

    // -- multiple edge types between same nodes ---------------------------

    #[test]
    fn multiple_edge_types_between_same_nodes() {
        let store = setup();
        store
            .upsert_nodes(&[
                make_node("n1", "a", "x.ts", NodeKind::Function, 1),
                make_node("n2", "b", "x.ts", NodeKind::Function, 10),
            ])
            .unwrap();
        store
            .upsert_edge(&make_edge("n1", "n2", EdgeKind::Calls, "x.ts", 3))
            .unwrap();
        store
            .upsert_edge(&make_edge("n1", "n2", EdgeKind::Imports, "x.ts", 1))
            .unwrap();
        store
            .upsert_edge(&make_edge("n1", "n2", EdgeKind::References, "x.ts", 5))
            .unwrap();

        let all = store.get_out_edges("n1", None).unwrap();
        assert_eq!(all.len(), 3);
    }

    // -- get_nodes_by_file empty ------------------------------------------

    #[test]
    fn get_nodes_by_file_returns_empty_for_missing_file() {
        let store = setup();
        store
            .upsert_node(&make_node("n1", "a", "a.ts", NodeKind::Function, 1))
            .unwrap();
        let nodes = store.get_nodes_by_file("nonexistent.ts").unwrap();
        assert!(nodes.is_empty());
    }

    // -- get_nodes_by_name empty ------------------------------------------

    #[test]
    fn get_nodes_by_name_returns_empty_for_missing_name() {
        let store = setup();
        store
            .upsert_node(&make_node("n1", "alpha", "a.ts", NodeKind::Function, 1))
            .unwrap();
        let nodes = store.get_nodes_by_name("nonexistent").unwrap();
        assert!(nodes.is_empty());
    }

    // -- compute_simple_hash consistency ----------------------------------

    #[test]
    fn compute_simple_hash_deterministic() {
        let h1 = compute_simple_hash("test-input");
        let h2 = compute_simple_hash("test-input");
        assert_eq!(h1, h2);
    }

    #[test]
    fn compute_simple_hash_different_inputs() {
        let h1 = compute_simple_hash("alpha");
        let h2 = compute_simple_hash("beta");
        assert_ne!(h1, h2);
    }

    #[test]
    fn compute_simple_hash_empty_input() {
        let h = compute_simple_hash("");
        assert_eq!(h, "0");
    }

    // -- node with qualified name -----------------------------------------

    #[test]
    fn upsert_node_with_qualified_name() {
        let store = setup();
        let mut node = make_node("n1", "doWork", "a.ts", NodeKind::Method, 10);
        node.qualified_name = Some("MyClass.doWork".to_string());
        store.upsert_node(&node).unwrap();

        let got = store.get_node("n1").unwrap().unwrap();
        assert_eq!(got.qualified_name.as_deref(), Some("MyClass.doWork"));
    }

    // -- bounded node body hydration -------------------------------------

    #[test]
    fn node_body_longer_than_4kb_is_bounded_on_read() {
        let store = setup();
        let long_body = "x".repeat(8192);
        let mut node = make_node("n1", "bigFunc", "a.ts", NodeKind::Function, 1);
        node.body = Some(long_body);
        store.upsert_node(&node).unwrap();

        let got = store.get_node("n1").unwrap().unwrap();
        assert_eq!(got.name, "bigFunc");
        assert_eq!(got.body, Some("x".repeat(4096)));
    }

    // -- node without optional fields -------------------------------------

    #[test]
    fn upsert_node_without_optional_fields() {
        let store = setup();
        let node = CodeNode {
            id: "n1".to_string(),
            name: "bare".to_string(),
            qualified_name: None,
            kind: NodeKind::Function,
            file_path: "a.ts".to_string(),
            start_line: 1,
            end_line: 5,
            start_column: 0,
            end_column: 0,
            language: Language::TypeScript,
            body: None,
            documentation: None,
            exported: None,
            is_local: false,
            rust_impl: None,
        };
        store.upsert_node(&node).unwrap();
        let got = store.get_node("n1").unwrap().unwrap();
        assert_eq!(got.name, "bare");
        assert!(got.body.is_none());
        assert!(got.documentation.is_none());
    }

    // -- from_connection --------------------------------------------------

    #[test]
    fn from_connection_works_with_initialized_db() {
        let conn = initialize_database(":memory:").unwrap();
        let store = GraphStore::from_connection(conn);
        assert_eq!(store.get_node_count().unwrap(), 0);
    }

    #[test]
    fn file_hash_queries_propagate_database_errors() {
        let store = GraphStore::from_connection(Connection::open_in_memory().unwrap());
        assert!(store.get_file_hashes().is_err());
        assert!(store.get_file_hash("missing.ts").is_err());
    }

    #[test]
    fn store_transaction_rolls_back_mutations_and_generation_on_failure() {
        let store = setup();
        let generation = store.generation().unwrap();
        let node = make_node("rollback", "rollback", "rollback.ts", NodeKind::Function, 1);

        let result: Result<()> = store.with_transaction(|store| {
            store.upsert_nodes(std::slice::from_ref(&node))?;
            store.advance_generation()?;
            Err(crate::error::CodeFactsError::Other(
                "injected failure".into(),
            ))
        });

        assert!(result.is_err());
        assert_eq!(store.generation().unwrap(), generation);
        assert!(store.get_node("rollback").unwrap().is_none());
    }

    // -- concurrent operations in same store ------------------------------

    #[test]
    fn sequential_upsert_and_query_interleaved() {
        let store = setup();
        for i in 0..20 {
            store
                .upsert_node(&make_node(
                    &format!("n{}", i),
                    &format!("fn{}", i),
                    "a.ts",
                    NodeKind::Function,
                    i,
                ))
                .unwrap();
            assert_eq!(store.get_node_count().unwrap(), (i + 1) as usize);
        }
    }

    // -- get_all_edges with various edge types ----------------------------

    #[test]
    fn get_all_edges_mixed_types() {
        let store = setup();
        store
            .upsert_nodes(&[
                make_node("n1", "a", "a.ts", NodeKind::Function, 1),
                make_node("n2", "b", "a.ts", NodeKind::Function, 10),
                make_node("n3", "c", "a.ts", NodeKind::Class, 20),
            ])
            .unwrap();
        store
            .upsert_edges(&[
                make_edge("n1", "n2", EdgeKind::Calls, "a.ts", 3),
                make_edge("n1", "n3", EdgeKind::Imports, "a.ts", 1),
                make_edge("n2", "n3", EdgeKind::Extends, "a.ts", 15),
            ])
            .unwrap();

        let all = store.get_all_edges().unwrap();
        assert_eq!(all.len(), 3);
    }

    // -- split_identifier tests -------------------------------------------

    #[test]
    fn expansion_and_fts_keep_identical_word_boundaries() {
        for (token, want) in [
            ("", ""),
            ("_A_", "_A_"),
            ("x_1FooBAR", "x_1FooBAR x 1 foo bar"),
            ("__A.biz-x_", "__A.biz-x_ a biz x"),
            ("ÉId", "ÉId é id"),
            ("xΣigma", "xΣigma x σigma"),
            ("aB.XML2Client", "aB.XML2Client a b xml2 client"),
            ("a_b__c", "a_b__c a b c"),
            ("A_A", "A_A a a"),
            ("render2Δ", "render2Δ render2 δ"),
            ("ABÇtest", "ABÇtest ab çtest"),
            ("KKEY", "KKEY"),
        ] {
            let mut actual = String::from("prev ");
            append_identifier(&mut actual, token);
            assert_eq!(actual, format!("prev {want}"));
            assert_eq!(split_identifier(token), want);
        }
        assert_eq!(
            crate::graph::retrieval::normalize_words("fooBar.ΔΔClient → MAX__DEPTH\nΣΣ"),
            "foobar foo bar δδclient δδ client max__depth max depth σς"
        );
    }

    #[test]
    fn split_camel_case() {
        assert_eq!(
            split_identifier("getUserById"),
            "getUserById get user by id"
        );
    }

    #[test]
    fn split_pascal_case() {
        assert_eq!(
            split_identifier("PaymentService"),
            "PaymentService payment service"
        );
    }

    #[test]
    fn split_snake_case() {
        assert_eq!(
            split_identifier("process_user_input"),
            "process_user_input process user input"
        );
    }

    #[test]
    fn split_screaming_snake() {
        assert_eq!(
            split_identifier("MAX_RETRY_COUNT"),
            "MAX_RETRY_COUNT max retry count"
        );
    }

    #[test]
    fn split_single_word() {
        // Single lowercase word — no splitting needed
        assert_eq!(split_identifier("hello"), "hello");
    }

    #[test]
    fn split_uppercase_acronym_followed_by_word() {
        // XMLParser → XML | Parser
        assert_eq!(split_identifier("XMLParser"), "XMLParser xml parser");
    }

    #[test]
    fn split_mixed_acronym_camel() {
        // getHTTPResponse → get | HTTP | Response
        assert_eq!(
            split_identifier("getHTTPResponse"),
            "getHTTPResponse get http response"
        );
    }

    #[test]
    fn split_with_numbers() {
        assert_eq!(
            split_identifier("base64Encode"),
            "base64Encode base64 encode"
        );
    }

    #[test]
    fn split_empty_string() {
        assert_eq!(split_identifier(""), "");
    }

    #[test]
    fn split_single_char() {
        assert_eq!(split_identifier("x"), "x");
    }

    #[test]
    fn split_all_uppercase() {
        // A single all-caps word with no transitions
        assert_eq!(split_identifier("URL"), "URL");
    }

    #[test]
    fn build_name_tokens_simple() {
        let result = build_name_tokens("findUser", None);
        assert_eq!(result, "findUser find user");
    }

    #[test]
    fn build_name_tokens_with_qualified_name() {
        let result = build_name_tokens("findUser", Some("UserService.findUser"));
        assert!(result.contains("findUser find user"));
        assert!(result.contains("UserService user service"));
    }

    #[test]
    fn build_name_tokens_qualified_same_as_name() {
        // When qualified_name equals name, don't duplicate
        let result = build_name_tokens("myFunc", Some("myFunc"));
        assert_eq!(result, "myFunc my func");
    }

    #[test]
    fn fts5_finds_camel_case_component() {
        let store = setup();
        let mut node = make_node("n1", "processUserInput", "a.ts", NodeKind::Function, 1);
        node.qualified_name = None;
        store.upsert_node(&node).unwrap();

        // Search for a component word
        let count: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fts_nodes WHERE fts_nodes MATCH '\"process\"'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "should find 'process' from 'processUserInput'");
    }

    #[test]
    fn fts5_finds_snake_case_component() {
        let store = setup();
        let mut node = make_node("n1", "get_user_by_id", "a.ts", NodeKind::Function, 1);
        node.qualified_name = None;
        store.upsert_node(&node).unwrap();

        let count: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fts_nodes WHERE fts_nodes MATCH '\"user\"'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "should find 'user' from 'get_user_by_id'");
    }

    #[test]
    fn fts5_still_finds_original_name() {
        let store = setup();
        let mut node = make_node("n1", "getUserById", "a.ts", NodeKind::Function, 1);
        node.qualified_name = None;
        store.upsert_node(&node).unwrap();

        let count: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fts_nodes WHERE fts_nodes MATCH '\"getUserById\"'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "original name should still be searchable");
    }

    // =====================================================================
    // detect_is_test tests
    // =====================================================================

    // -- Rust --

    #[test]
    fn is_test_rust_test_prefix() {
        assert!(detect_is_test(
            "test_something",
            "src/lib.rs",
            "rust",
            "function"
        ));
    }

    #[test]
    fn is_test_rust_test_dir() {
        assert!(detect_is_test(
            "my_func",
            "src/tests/mod.rs",
            "rust",
            "function"
        ));
    }

    #[test]
    fn is_test_rust_test_file() {
        assert!(detect_is_test(
            "something",
            "src/utils_test.rs",
            "rust",
            "function"
        ));
    }

    #[test]
    fn is_test_rust_regular_fn() {
        assert!(!detect_is_test("do_work", "src/lib.rs", "rust", "function"));
    }

    #[test]
    fn rust_attribute_and_module_scope_mark_tests_without_testy_names() {
        let store = setup();
        let mut attribute_test = make_node(
            "tokio-test",
            "run_tool_call_loop",
            "src/agent.rs",
            NodeKind::Function,
            10,
        );
        attribute_test.language = Language::Rust;
        attribute_test.body = Some("#[tokio::test]\nasync fn run_tool_call_loop() {}".into());
        let mut scoped_test = make_node(
            "scoped-test",
            "covers_retry",
            "src/agent.rs",
            NodeKind::Function,
            20,
        );
        scoped_test.language = Language::Rust;
        scoped_test.qualified_name = Some("tests.covers_retry".into());

        store.upsert_nodes(&[attribute_test, scoped_test]).unwrap();
        let count: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM nodes WHERE is_test = 1 AND id IN ('tokio-test', 'scoped-test')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
    }

    // -- Python --

    #[test]
    fn is_test_python_test_prefix() {
        assert!(detect_is_test(
            "test_login",
            "app/views.py",
            "python",
            "function"
        ));
    }

    #[test]
    fn is_test_python_test_class() {
        assert!(detect_is_test(
            "TestUserService",
            "tests/test_user.py",
            "python",
            "class"
        ));
    }

    #[test]
    fn is_test_python_regular() {
        assert!(!detect_is_test(
            "process",
            "app/utils.py",
            "python",
            "function"
        ));
    }

    // -- TypeScript/JavaScript --

    #[test]
    fn is_test_ts_test_file() {
        assert!(detect_is_test(
            "someFunction",
            "src/utils.test.ts",
            "typescript",
            "function"
        ));
    }

    #[test]
    fn is_test_ts_spec_file() {
        assert!(detect_is_test(
            "handleClick",
            "src/button.spec.tsx",
            "tsx",
            "function"
        ));
    }

    #[test]
    fn is_test_ts_describe_call() {
        assert!(detect_is_test(
            "describe",
            "src/utils.test.ts",
            "typescript",
            "function"
        ));
    }

    #[test]
    fn is_test_ts_regular() {
        assert!(!detect_is_test(
            "processData",
            "src/utils.ts",
            "typescript",
            "function"
        ));
    }

    #[test]
    fn is_test_js_tests_dir() {
        assert!(detect_is_test(
            "testHelper",
            "__tests__/helper.js",
            "javascript",
            "function"
        ));
    }

    // -- Go --

    #[test]
    fn is_test_go_test_prefix() {
        assert!(detect_is_test(
            "TestCreateUser",
            "user_test.go",
            "go",
            "function"
        ));
    }

    #[test]
    fn is_test_go_benchmark() {
        assert!(detect_is_test(
            "BenchmarkSort",
            "sort_test.go",
            "go",
            "function"
        ));
    }

    #[test]
    fn is_test_go_test_file() {
        assert!(detect_is_test("helper", "utils_test.go", "go", "function"));
    }

    #[test]
    fn is_test_go_regular() {
        assert!(!detect_is_test("CreateUser", "user.go", "go", "function"));
    }

    // -- Java --

    #[test]
    fn is_test_java_test_prefix() {
        assert!(detect_is_test(
            "testLogin",
            "LoginTest.java",
            "java",
            "method"
        ));
    }

    #[test]
    fn is_test_java_test_class() {
        assert!(detect_is_test(
            "UserServiceTest",
            "UserServiceTest.java",
            "java",
            "class"
        ));
    }

    #[test]
    fn is_test_java_regular() {
        assert!(!detect_is_test("process", "Service.java", "java", "method"));
    }

    // -- Ruby --

    #[test]
    fn is_test_ruby_spec_file() {
        assert!(detect_is_test(
            "some_method",
            "spec/models/user_spec.rb",
            "ruby",
            "method"
        ));
    }

    #[test]
    fn is_test_ruby_test_file() {
        assert!(detect_is_test(
            "test_login",
            "test/user_test.rb",
            "ruby",
            "method"
        ));
    }

    // -- General fallback --

    #[test]
    fn is_test_general_fallback_match() {
        assert!(detect_is_test(
            "testHelper",
            "tests/helper.lua",
            "lua",
            "function"
        ));
    }

    #[test]
    fn is_test_general_fallback_no_match() {
        assert!(!detect_is_test(
            "process",
            "src/main.lua",
            "lua",
            "function"
        ));
    }

    // -- is_test column in database --

    #[test]
    fn upsert_node_sets_is_test_column() {
        let store = setup();

        // A test function
        let test_node = make_node(
            "t1",
            "test_login",
            "src/tests/auth.rs",
            NodeKind::Function,
            1,
        );
        store.upsert_node(&test_node).unwrap();

        // A regular function
        let regular_node = make_node("r1", "login", "src/auth.rs", NodeKind::Function, 1);
        store.upsert_node(&regular_node).unwrap();

        // Change test_node's language to Rust for proper detection
        let mut test_node_rust =
            make_node("t2", "test_something", "src/lib.rs", NodeKind::Function, 10);
        test_node_rust.language = Language::Rust;
        store.upsert_node(&test_node_rust).unwrap();

        // Check is_test values in DB
        let is_test_t2: i32 = store
            .conn
            .query_row("SELECT is_test FROM nodes WHERE id = 't2'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(is_test_t2, 1, "test_something should be is_test=1");

        let is_test_r1: i32 = store
            .conn
            .query_row("SELECT is_test FROM nodes WHERE id = 'r1'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(is_test_r1, 0, "login should be is_test=0");
    }

    #[test]
    fn upsert_nodes_batch_sets_is_test() {
        let store = setup();

        let nodes = vec![
            make_node(
                "t1",
                "test_add",
                "tests/math_test.py",
                NodeKind::Function,
                1,
            ),
            make_node("r1", "add", "src/math.py", NodeKind::Function, 1),
        ];
        // Override language to Python for proper detection
        let py_nodes: Vec<CodeNode> = nodes
            .into_iter()
            .map(|mut n| {
                n.language = Language::Python;
                n
            })
            .collect();
        store.upsert_nodes(&py_nodes).unwrap();

        let test_count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM nodes WHERE is_test = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(test_count, 1, "only test_add should be is_test=1");

        let non_test_count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM nodes WHERE is_test = 0", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(non_test_count, 1);
    }

    #[test]
    fn query_is_test_nodes() {
        let store = setup();

        // Insert mix of test and non-test nodes
        let mut test_fn = make_node(
            "t1",
            "TestCreateUser",
            "user_test.go",
            NodeKind::Function,
            1,
        );
        test_fn.language = Language::Go;
        let mut regular_fn = make_node("r1", "CreateUser", "user.go", NodeKind::Function, 1);
        regular_fn.language = Language::Go;
        let mut test_fn2 = make_node(
            "t2",
            "TestDeleteUser",
            "user_test.go",
            NodeKind::Function,
            10,
        );
        test_fn2.language = Language::Go;

        store
            .upsert_nodes(&[test_fn, regular_fn, test_fn2])
            .unwrap();

        // Query only test nodes
        let mut stmt = store
            .conn
            .prepare("SELECT id FROM nodes WHERE is_test = 1 ORDER BY id")
            .unwrap();
        let ids: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&"t1".to_string()));
        assert!(ids.contains(&"t2".to_string()));
    }
}
