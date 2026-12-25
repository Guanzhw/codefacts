//! SQLite schema initialization for CodeFacts.
//!
//! The schema stores normalized source facts and an FTS index. It
//! intentionally contains no vector tables or embedding cache.

use rusqlite::{Connection, OptionalExtension};

/// Bump this whenever a parser/extractor change makes persisted facts less
/// complete or changes their meaning even though the SQLite table shape is
/// unchanged. Existing indexes then make one safe full source pass instead of
/// silently serving pre-change facts from unchanged file hashes.
const FACT_EXTRACTION_VERSION: &str = "174";

// ---------------------------------------------------------------------------
// DDL constants — kept as separate strings so each statement can be executed
// individually (rusqlite's `execute_batch` handles multiple statements, but
// separating them makes error reporting clearer).
// ---------------------------------------------------------------------------

const CREATE_NODES: &str = "\
CREATE TABLE IF NOT EXISTS nodes (
  id TEXT PRIMARY KEY,
  type TEXT NOT NULL,
  name TEXT NOT NULL,
  qualified_name TEXT,
  file_path TEXT NOT NULL,
  start_line INTEGER NOT NULL,
  end_line INTEGER NOT NULL,
  start_column INTEGER DEFAULT 0,
  end_column INTEGER DEFAULT 0,
  language TEXT NOT NULL,
  signature TEXT,
  doc_comment TEXT,
  source_hash TEXT,
  metadata TEXT,
  name_tokens TEXT,
  is_test INTEGER NOT NULL DEFAULT 0,
  body_in_signature INTEGER NOT NULL DEFAULT 0
)";

const CREATE_JS_DELEGATION: &str = "
CREATE TABLE IF NOT EXISTS js_exports (
  file_path TEXT, member TEXT, line INTEGER, col INTEGER,
  PRIMARY KEY (file_path, member)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS js_delegates (
  file_path TEXT, receiver TEXT, target TEXT, member TEXT, line INTEGER, anchors TEXT
);
CREATE INDEX IF NOT EXISTS idx_js_delegates ON js_delegates(file_path, target, member);
CREATE TABLE IF NOT EXISTS js_wiring (
  file_path TEXT, facade TEXT, implementation TEXT, target TEXT, line INTEGER, anchors TEXT
);
CREATE INDEX IF NOT EXISTS idx_js_wiring_file ON js_wiring(file_path);
CREATE INDEX IF NOT EXISTS idx_js_wiring_target ON js_wiring(implementation, file_path, line);
";

const CREATE_RUST_IMPL_OWNERS: &str = "\
CREATE TABLE IF NOT EXISTS rust_impl_owners (
  id INTEGER PRIMARY KEY,
  file_path TEXT NOT NULL,
  start_line INTEGER NOT NULL,
  start_column INTEGER NOT NULL,
  end_line INTEGER NOT NULL,
  end_column INTEGER NOT NULL,
  receiver TEXT NOT NULL,
  trait_name TEXT,
  UNIQUE(file_path, start_line, start_column, end_line, end_column)
)";

const CREATE_EDGES: &str = "\
CREATE TABLE IF NOT EXISTS edges (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  source_id TEXT NOT NULL,
  target_id TEXT NOT NULL,
  type TEXT NOT NULL,
  file_path TEXT NOT NULL DEFAULT '',
  line INTEGER NOT NULL DEFAULT 0,
  target_name TEXT,
  properties TEXT,
  location_in_columns INTEGER NOT NULL DEFAULT 0,
  call_position INTEGER NOT NULL DEFAULT 0,
  FOREIGN KEY (source_id) REFERENCES nodes(id) ON DELETE CASCADE,
  FOREIGN KEY (target_id) REFERENCES nodes(id) ON DELETE CASCADE
)";

const CREATE_INDEX_METADATA: &str = "\
CREATE TABLE IF NOT EXISTS index_metadata (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
)";

const CREATE_FILE_HASHES: &str = "\
CREATE TABLE IF NOT EXISTS file_hashes (
  file_path TEXT PRIMARY KEY,
  content_hash TEXT NOT NULL,
  language TEXT NOT NULL,
  indexed_at INTEGER DEFAULT (strftime('%s','now'))
)";

const CREATE_UNRESOLVED_REFS: &str = "\
CREATE TABLE IF NOT EXISTS unresolved_refs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  source_id TEXT NOT NULL,
  specifier TEXT NOT NULL,
  ref_type TEXT NOT NULL DEFAULT 'import',
  file_path TEXT NOT NULL,
  line INTEGER DEFAULT 0,
  FOREIGN KEY (source_id) REFERENCES nodes(id) ON DELETE CASCADE
)";

// Indexes ----------------------------------------------------------------

pub(crate) const CREATE_EDGE_OCCURRENCE_INDEX: &str = "\
CREATE UNIQUE INDEX IF NOT EXISTS idx_edges_source_target_type_location \
ON edges(source_id, target_id, type, file_path, line, call_position)";

const CREATE_INDEXES: &[&str] = &[
    "CREATE INDEX IF NOT EXISTS idx_nodes_file ON nodes(file_path)",
    "CREATE INDEX IF NOT EXISTS idx_nodes_type ON nodes(type)",
    "CREATE INDEX IF NOT EXISTS idx_nodes_name ON nodes(name)",
    "CREATE INDEX IF NOT EXISTS idx_nodes_is_test ON nodes(is_test) WHERE is_test = 1",
    "CREATE INDEX IF NOT EXISTS idx_edges_source_type ON edges(source_id, type)",
    "CREATE INDEX IF NOT EXISTS idx_edges_target ON edges(target_id)",
    "CREATE INDEX IF NOT EXISTS idx_edges_type ON edges(type)",
    "CREATE INDEX IF NOT EXISTS idx_edges_file ON edges(file_path)",
    "CREATE INDEX IF NOT EXISTS idx_edges_target_name ON edges(target_name)",
    "CREATE INDEX IF NOT EXISTS idx_unresolved_file ON unresolved_refs(file_path)",
];

// FTS5 -------------------------------------------------------------------

const CREATE_FTS: &str = "\
CREATE VIRTUAL TABLE IF NOT EXISTS fts_nodes USING fts5(
  name, qualified_name, signature, doc_comment, file_path, name_tokens,
  content='nodes', content_rowid='rowid'
)";

pub(crate) const CREATE_FTS_TRIGGERS: &[&str] = &[
    "\
CREATE TRIGGER IF NOT EXISTS nodes_ai AFTER INSERT ON nodes BEGIN
  INSERT INTO fts_nodes(rowid, name, qualified_name, signature, doc_comment, file_path, name_tokens)
  VALUES (new.rowid, new.name, new.qualified_name, new.signature, new.doc_comment, new.file_path, new.name_tokens);
END",
    "\
CREATE TRIGGER IF NOT EXISTS nodes_ad AFTER DELETE ON nodes BEGIN
  INSERT INTO fts_nodes(fts_nodes, rowid, name, qualified_name, signature, doc_comment, file_path, name_tokens)
  VALUES ('delete', old.rowid, old.name, old.qualified_name, old.signature, old.doc_comment, old.file_path, old.name_tokens);
END",
    "\
CREATE TRIGGER IF NOT EXISTS nodes_au AFTER UPDATE ON nodes BEGIN
  INSERT INTO fts_nodes(fts_nodes, rowid, name, qualified_name, signature, doc_comment, file_path, name_tokens)
  VALUES ('delete', old.rowid, old.name, old.qualified_name, old.signature, old.doc_comment, old.file_path, old.name_tokens);
  INSERT INTO fts_nodes(rowid, name, qualified_name, signature, doc_comment, file_path, name_tokens)
  VALUES (new.rowid, new.name, new.qualified_name, new.signature, new.doc_comment, new.file_path, new.name_tokens);
END",
];

// Opening a previously indexed root is normally read-only. Check the
// migration inputs and every object initialized below in the same SQLite
// snapshot. Missing, legacy or unrecognized state takes the full path.
// Never skip a pending fact extraction just because its schema is current.
fn schema_current(conn: &Connection) -> rusqlite::Result<bool> {
    let tx = conn.unchecked_transaction()?;
    let current = tx.query_row(
        "SELECT COUNT(*) = 3
         AND SUM(key='fact_extraction_version' AND value=?1) = 1
         FROM index_metadata WHERE key IN
         ('fact_extraction_version', 'generation', 'full_reindex_required')",
        [FACT_EXTRACTION_VERSION],
        |row| row.get::<_, bool>(0),
    )?;
    if !current {
        return Ok(false);
    }

    // Preparing the projection validates the migration columns without
    // reading any facts, even for a manually downgraded database.
    tx.prepare(
        "SELECT n.rust_impl_owner_id, n.body_in_signature, n.is_test, n.name_tokens,
                e.file_path, e.line, e.target_name, e.call_position, e.location_in_columns
         FROM nodes n, edges e LIMIT 0",
    )?;
    // Preparing four SQL aggregates and their IN lists costs more
    // than reading the small catalogue directly. Check exact pairs:
    // e.g. a trigger with an index's name cannot stand in for it.
    const REQUIRED: &[(&str, &str)] = &[
        ("table", "nodes"),
        ("table", "edges"),
        ("table", "file_hashes"),
        ("table", "unresolved_refs"),
        ("table", "rust_impl_owners"),
        ("table", "js_exports"),
        ("table", "js_delegates"),
        ("table", "js_wiring"),
        ("table", "go_receivers"),
        ("table", "ts_receivers"),
        ("table", "python_receivers"),
        ("table", "fts_nodes"),
        ("index", "idx_js_delegates"),
        ("index", "idx_js_wiring_file"),
        ("index", "idx_js_wiring_target"),
        ("index", "idx_nodes_rust_impl_owner"),
        ("index", "idx_edges_source_target_type_location"),
        ("index", "idx_nodes_file"),
        ("index", "idx_nodes_type"),
        ("index", "idx_nodes_name"),
        ("index", "idx_nodes_is_test"),
        ("index", "idx_edges_source_type"),
        ("index", "idx_edges_target"),
        ("index", "idx_edges_type"),
        ("index", "idx_edges_file"),
        ("index", "idx_edges_target_name"),
        ("index", "idx_unresolved_file"),
        ("trigger", "nodes_ai"),
        ("trigger", "nodes_ad"),
        ("trigger", "nodes_au"),
    ];
    let mut seen = [false; REQUIRED.len()];
    let mut stmt = tx.prepare("SELECT type,name FROM main.sqlite_schema")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let kind = row.get_ref(0)?;
        let name = row.get_ref(1)?;
        let (Ok(kind), Ok(name)) = (kind.as_str(), name.as_str()) else {
            return Ok(false);
        };
        if kind == "index" && matches!(name, "idx_edges_source" | "idx_edges_source_target_type") {
            return Ok(false);
        }
        if let Some(i) = REQUIRED.iter().position(|item| *item == (kind, name)) {
            if seen[i] {
                return Ok(false);
            }
            seen[i] = true;
        }
    }
    Ok(seen.into_iter().all(|present| present))
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Open (or create) the SQLite database at `db_path` and apply the CodeFacts
/// schema.
///
/// The returned connection has WAL mode, foreign keys, and synchronous
/// NORMAL already configured.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the database cannot be opened or any DDL
/// statement fails.
pub fn initialize_database(db_path: &str) -> rusqlite::Result<Connection> {
    let conn = Connection::open(db_path)?;

    // -- Pragmas ----------------------------------------------------------
    conn.pragma_update(None, "journal_mode", "WAL")?;
    // FK enforcement is OFF (matching TS better-sqlite3 default behavior).
    // Import/type-ref edges often target conceptual IDs (e.g. "module:./path")
    // that aren't actual rows in the nodes table.
    conn.pragma_update(None, "foreign_keys", "OFF")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    // A persistent host can keep a connection per worktree. Limit the
    // suggested page cache for each connection, in KiB. This is a local
    // pager setting and does not change page size or durability on disk.
    conn.pragma_update(None, "cache_size", -512)?;

    if schema_current(&conn).unwrap_or(false) {
        return Ok(conn);
    }

    // -- Core tables ------------------------------------------------------
    conn.execute_batch(CREATE_NODES)?;
    conn.execute_batch(CREATE_EDGES)?;
    conn.execute_batch(CREATE_FILE_HASHES)?;
    conn.execute_batch(CREATE_UNRESOLVED_REFS)?;
    conn.execute_batch(CREATE_INDEX_METADATA)?;
    // Owner schema and the extraction-version/rebuild marker advance together.
    // A failed initializer must not mark old source facts as the new version.
    let migration = conn.unchecked_transaction()?;
    conn.execute_batch(CREATE_RUST_IMPL_OWNERS)?;
    conn.execute_batch(CREATE_JS_DELEGATION)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS go_receivers(
        file_path TEXT PRIMARY KEY, facts TEXT NOT NULL
    ) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS ts_receivers(
        file_path TEXT PRIMARY KEY, facts TEXT NOT NULL
    ) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS python_receivers(
        file_path TEXT PRIMARY KEY, facts TEXT NOT NULL
    ) WITHOUT ROWID",
    )?;
    let has_impl_owner = conn
        .prepare("PRAGMA table_info(nodes)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .any(|column| column == "rust_impl_owner_id");
    if !has_impl_owner {
        conn.execute_batch("ALTER TABLE nodes ADD COLUMN rust_impl_owner_id INTEGER")?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_nodes_rust_impl_owner ON nodes(rust_impl_owner_id)",
    )?;

    // -- Migrations -------------------------------------------------------
    // Edge occurrence/evidence columns cannot be reconstructed faithfully
    // from older rows: their unique key collapsed distinct call sites and
    // their properties did not retain the original target spelling.  Mark
    // such databases for one source reindex before serving facts.
    let migrated_edge_evidence = migrate_edge_evidence(&conn)?;
    migrate_edge_location_storage(&conn)?;
    migrate_node_body_storage(&conn)?;
    migrate_add_name_tokens(&conn)?;
    migrate_add_is_test(&conn)?;
    let migrated_fact_extraction = migrate_fact_extraction_version(&conn)?;
    conn.execute(
        "INSERT OR IGNORE INTO index_metadata (key, value) VALUES ('full_reindex_required', '0')",
        [],
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO index_metadata (key, value) VALUES ('generation', '0')",
        [],
    )?;
    if migrated_edge_evidence || migrated_fact_extraction {
        conn.execute(
            "UPDATE index_metadata SET value = '1' WHERE key = 'full_reindex_required'",
            [],
        )?;
    }
    migration.commit()?;

    // -- Indexes ----------------------------------------------------------
    for ddl in CREATE_INDEXES {
        conn.execute_batch(ddl)?;
    }

    // -- FTS5 -------------------------------------------------------------
    conn.execute_batch(CREATE_FTS)?;
    for trigger in CREATE_FTS_TRIGGERS {
        conn.execute_batch(trigger)?;
    }

    Ok(conn)
}

/// Mark existing indexes for one source rebuild after a semantic extractor
/// update. This covers facts such as NodeNext import resolution, Markdown
/// section links, endpoint AST recognition, and Rust test attributes that do
/// not require an SQLite column migration.
fn migrate_fact_extraction_version(conn: &Connection) -> rusqlite::Result<bool> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT value FROM index_metadata WHERE key = 'fact_extraction_version'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let requires_reindex = stored.as_deref() != Some(FACT_EXTRACTION_VERSION);
    if requires_reindex {
        // Previously this was an unquoted crate name. The new target
        // descriptor is recomputed from Cargo.toml during the same rebuild.
        conn.execute(
            "DELETE FROM index_metadata WHERE key IN ('rust_package','rust_library','rust_nominals','rust_nominal_gap')",
            [],
        )?;
    }
    conn.execute(
        "INSERT INTO index_metadata (key, value) VALUES ('fact_extraction_version', ?1) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [FACT_EXTRACTION_VERSION],
    )?;
    Ok(requires_reindex)
}

/// Migration: add `name_tokens` column to `nodes` and recreate FTS5.
///
/// For databases created before this column existed, we add it via
/// ALTER TABLE and then rebuild the FTS5 table + triggers to include it.
fn migrate_add_name_tokens(conn: &Connection) -> rusqlite::Result<()> {
    // Check if the column already exists
    let has_column: bool = conn
        .prepare("SELECT name_tokens FROM nodes LIMIT 0")
        .is_ok();

    if !has_column {
        conn.execute_batch("ALTER TABLE nodes ADD COLUMN name_tokens TEXT")?;
        // Drop old FTS table and triggers so they get recreated with the new column
        conn.execute_batch("DROP TRIGGER IF EXISTS nodes_ai")?;
        conn.execute_batch("DROP TRIGGER IF EXISTS nodes_ad")?;
        conn.execute_batch("DROP TRIGGER IF EXISTS nodes_au")?;
        conn.execute_batch("DROP TABLE IF EXISTS fts_nodes")?;
    }

    Ok(())
}

/// Migration: add `is_test` column to `nodes`.
///
/// For databases created before this column existed, we add it via
/// ALTER TABLE. The DEFAULT 0 ensures backward compatibility.
fn migrate_add_is_test(conn: &Connection) -> rusqlite::Result<()> {
    let has_column: bool = conn.prepare("SELECT is_test FROM nodes LIMIT 0").is_ok();

    if !has_column {
        conn.execute_batch("ALTER TABLE nodes ADD COLUMN is_test INTEGER NOT NULL DEFAULT 0")?;
    }

    Ok(())
}

/// Migration for relationship occurrences and incremental re-resolution.
///
/// The initial edge schema used `(source_id, target_id, type)` as a unique
/// key, which overwrote earlier call sites.  Add stable evidence columns and
/// replace that key with a location-aware one.  The caller must rebuild facts
/// from source afterwards because old rows lack a reliable `target_name`.
fn migrate_edge_evidence(conn: &Connection) -> rusqlite::Result<bool> {
    // `PRAGMA table_info` is the schema contract here. Checking a prepared
    // `SELECT missing_column` is less explicit and ties migration behavior to
    // SQLite's statement-validation details.
    let columns = conn
        .prepare("PRAGMA table_info(edges)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let has_file_path = columns.iter().any(|column| column == "file_path");
    let has_line = columns.iter().any(|column| column == "line");
    let has_target_name = columns.iter().any(|column| column == "target_name");
    let has_call_position = columns.iter().any(|column| column == "call_position");
    let legacy_unique_index_exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_edges_source_target_type')",
        [],
        |row| row.get(0),
    )?;
    let migrated = !has_file_path
        || !has_line
        || !has_target_name
        || !has_call_position
        || legacy_unique_index_exists;

    if !has_file_path {
        conn.execute_batch("ALTER TABLE edges ADD COLUMN file_path TEXT NOT NULL DEFAULT ''")?;
    }
    if !has_line {
        conn.execute_batch("ALTER TABLE edges ADD COLUMN line INTEGER NOT NULL DEFAULT 0")?;
    }
    if !has_target_name {
        conn.execute_batch("ALTER TABLE edges ADD COLUMN target_name TEXT")?;
    }

    // Earlier occurrence keys collapsed calls on a single line. Recreate
    // the key and request a source pass in this same migration transaction:
    // positions overwritten by the old writer cannot be recovered from JSON.
    if !has_call_position {
        conn.execute_batch(
            "ALTER TABLE edges ADD COLUMN call_position INTEGER NOT NULL DEFAULT 0;
             DROP INDEX IF EXISTS idx_edges_source_target_type_location",
        )?;
    }

    // The old index is owned by GraphStore in pre-v2 databases.  Removing it
    // before the new location-aware index is created allows all call sites to
    // be persisted after the mandated rebuild.
    conn.execute_batch("DROP INDEX IF EXISTS idx_edges_source_target_type")?;
    conn.execute_batch(CREATE_EDGE_OCCURRENCE_INDEX)?;
    Ok(migrated)
}

/// Normalize new writes without changing the meaning or generation of old
/// rows. Legacy property maps retain their own location keys and presence.
fn migrate_edge_location_storage(conn: &Connection) -> rusqlite::Result<()> {
    let has_location_flag = conn
        .prepare("PRAGMA table_info(edges)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .any(|column| column == "location_in_columns");
    if !has_location_flag {
        conn.execute_batch(
            "ALTER TABLE edges ADD COLUMN location_in_columns INTEGER NOT NULL DEFAULT 0",
        )?;
    }
    // Both source/type and the occurrence key already start with source_id.
    conn.execute_batch("DROP INDEX IF EXISTS idx_edges_source")?;
    Ok(())
}

/// Existing node metadata retains its original body value or absence. New
/// typed writes explicitly opt into the signature-backed body representation.
fn migrate_node_body_storage(conn: &Connection) -> rusqlite::Result<()> {
    let has_body_flag = conn
        .prepare("PRAGMA table_info(nodes)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .any(|column| column == "body_in_signature");
    if !has_body_flag {
        conn.execute_batch(
            "ALTER TABLE nodes ADD COLUMN body_in_signature INTEGER NOT NULL DEFAULT 0",
        )?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    /// Helper: initialize an in-memory database and return the connection.
    fn setup() -> Connection {
        initialize_database(":memory:").expect("schema creation should succeed on :memory:")
    }

    #[test]
    fn current_schema_requires_matching_names_and_object_kinds() {
        let c = initialize_database(":memory:").unwrap();
        assert!(schema_current(&c).unwrap());
        c.execute_batch(
            "DROP INDEX idx_edges_file;
            CREATE TRIGGER idx_edges_file AFTER INSERT ON edges BEGIN SELECT 1; END;",
        )
        .unwrap();
        assert!(!schema_current(&c).unwrap());
        c.execute_batch("CREATE INDEX idx_edges_file ON edges(file_path)")
            .unwrap();
        assert!(schema_current(&c).unwrap());
        c.execute_batch(
            "CREATE INDEX idx_edges_source_target_type ON edges(source_id,target_id,type)",
        )
        .unwrap();
        assert!(!schema_current(&c).unwrap());
    }

    #[test]
    fn page_cache_budget_is_per_connection_including_reopens() {
        let database = NamedTempFile::new().unwrap();
        let path = database.path().to_str().unwrap();
        let other = Connection::open(path).unwrap();
        let budget = |c: &Connection| -> i64 {
            c.pragma_query_value(None, "cache_size", |row| row.get(0))
                .unwrap()
        };
        other.pragma_update(None, "cache_size", -1024).unwrap();
        for _ in 0..2 {
            let c = initialize_database(path).unwrap();
            assert_eq!(budget(&c), -512);
            assert_eq!(budget(&other), -1024);
        }
    }

    #[test]
    fn current_schema_reopens_read_only_and_rechecks_migration_inputs() {
        let database = NamedTempFile::new().unwrap();
        let path = database.path().to_str().unwrap();
        let c = initialize_database(path).unwrap();
        assert!(schema_current(&c).unwrap());
        c.execute_batch(
            "UPDATE index_metadata SET value='1' WHERE key='full_reindex_required';
             CREATE TRIGGER deny_marker BEFORE UPDATE ON index_metadata
             BEGIN SELECT RAISE(ABORT, 'unexpected marker write'); END;",
        )
        .unwrap();
        let opened = initialize_database(path).unwrap();
        assert_eq!(opened.total_changes(), 0);
        assert_eq!(
            opened
                .query_row(
                    "SELECT value FROM index_metadata WHERE key='full_reindex_required'",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            "1"
        );
        drop(opened);
        c.execute_batch("DROP TRIGGER deny_marker").unwrap();
        for damage in [
            "DROP INDEX idx_nodes_type",
            "DROP TRIGGER nodes_au",
            "DROP TABLE go_receivers",
            "CREATE INDEX idx_edges_source ON edges(source_id)",
            "DELETE FROM index_metadata WHERE key='generation'",
            "UPDATE index_metadata SET value='old' WHERE key='fact_extraction_version'",
            "ALTER TABLE nodes DROP COLUMN body_in_signature",
        ] {
            c.execute_batch(damage).unwrap();
            assert!(!schema_current(&c).unwrap_or(false), "{damage}");
            let repaired = initialize_database(path).unwrap();
            assert!(schema_current(&repaired).unwrap(), "{damage}");
        }
    }

    #[test]
    fn owner_schema_and_version_marker_roll_back_together_on_upgrade_failure() {
        let database = NamedTempFile::new().unwrap();
        let path = database.path().to_str().unwrap();
        let conn = initialize_database(path).unwrap();
        conn.execute_batch("DROP INDEX idx_nodes_rust_impl_owner; ALTER TABLE nodes DROP COLUMN rust_impl_owner_id; DROP TABLE rust_impl_owners;
            UPDATE index_metadata SET value='10' WHERE key='fact_extraction_version';
            UPDATE index_metadata SET value='0' WHERE key='full_reindex_required';
            CREATE TRIGGER fail_owner_upgrade BEFORE UPDATE OF value ON index_metadata WHEN OLD.key='full_reindex_required' BEGIN SELECT RAISE(ABORT, 'injected owner upgrade failure'); END;").unwrap();
        assert!(initialize_database(path)
            .unwrap_err()
            .to_string()
            .contains("injected owner upgrade failure"));
        assert_eq!(
            conn.query_row(
                "SELECT value FROM index_metadata WHERE key='fact_extraction_version'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "10"
        );
        assert!(!object_exists(&conn, "table", "rust_impl_owners"));
        let columns = conn
            .prepare("PRAGMA table_info(nodes)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(!columns.iter().any(|column| column == "rust_impl_owner_id"));
        conn.execute_batch("DROP TRIGGER fail_owner_upgrade")
            .unwrap();
        let upgraded = initialize_database(path).unwrap();
        assert!(object_exists(&upgraded, "table", "rust_impl_owners"));
        assert_eq!(
            upgraded
                .query_row(
                    "SELECT value FROM index_metadata WHERE key='full_reindex_required'",
                    [],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
            "1"
        );
    }

    /// Helper: query sqlite_master for a given type and name.
    fn object_exists(conn: &Connection, obj_type: &str, obj_name: &str) -> bool {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = ?1 AND name = ?2",
                rusqlite::params![obj_type, obj_name],
                |row| row.get(0),
            )
            .unwrap();
        count > 0
    }

    #[test]
    fn schema_creation_succeeds() {
        let _conn = setup();
        // If we get here without panicking, the schema was applied.
    }

    #[test]
    fn core_tables_exist() {
        let conn = setup();
        for table in &["nodes", "edges", "file_hashes", "unresolved_refs"] {
            assert!(
                object_exists(&conn, "table", table),
                "table '{table}' should exist"
            );
        }
    }

    #[test]
    fn fts5_table_exists() {
        let conn = setup();
        assert!(
            object_exists(&conn, "table", "fts_nodes"),
            "FTS5 virtual table 'fts_nodes' should exist"
        );
    }

    #[test]
    fn indexes_exist() {
        let conn = setup();
        let expected = [
            "idx_nodes_file",
            "idx_nodes_type",
            "idx_nodes_name",
            "idx_edges_source_type",
            "idx_edges_target",
            "idx_edges_type",
        ];
        for idx in &expected {
            assert!(
                object_exists(&conn, "index", idx),
                "index '{idx}' should exist"
            );
        }
        assert!(!object_exists(&conn, "index", "idx_edges_source"));
    }

    #[test]
    fn triggers_exist() {
        let conn = setup();
        for trigger in &["nodes_ai", "nodes_ad", "nodes_au"] {
            assert!(
                object_exists(&conn, "trigger", trigger),
                "trigger '{trigger}' should exist"
            );
        }
    }

    #[test]
    fn pragmas_are_set() {
        let conn = setup();

        let journal_mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        // In-memory databases may report "memory" instead of "wal", so we
        // accept both.
        assert!(
            journal_mode == "wal" || journal_mode == "memory",
            "journal_mode should be 'wal' or 'memory', got '{journal_mode}'"
        );

        let fk: i64 = conn
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))
            .unwrap();
        assert_eq!(fk, 0, "foreign_keys should be OFF (matching TS behavior)");

        let sync: i64 = conn
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap();
        // NORMAL = 1
        assert_eq!(sync, 1, "synchronous should be NORMAL (1)");
    }

    #[test]
    fn fts_triggers_fire_on_insert() {
        let conn = setup();

        conn.execute(
            "INSERT INTO nodes (id, type, name, file_path, start_line, end_line, language, source_hash)
             VALUES ('n1', 'function', 'hello', 'src/main.ts', 1, 5, 'typescript', 'abc123')",
            [],
        )
        .unwrap();

        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fts_nodes WHERE fts_nodes MATCH 'hello'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "FTS should contain the inserted node");
    }

    #[test]
    fn fts_triggers_fire_on_delete() {
        let conn = setup();

        conn.execute(
            "INSERT INTO nodes (id, type, name, file_path, start_line, end_line, language, source_hash)
             VALUES ('n1', 'function', 'hello', 'src/main.ts', 1, 5, 'typescript', 'abc123')",
            [],
        )
        .unwrap();

        conn.execute("DELETE FROM nodes WHERE id = 'n1'", [])
            .unwrap();

        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fts_nodes WHERE fts_nodes MATCH 'hello'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "FTS entry should be removed after node deletion");
    }

    #[test]
    fn nodes_table_has_expected_columns() {
        let conn = setup();

        let columns: Vec<String> = conn
            .prepare("PRAGMA table_info(nodes)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        let expected = [
            "id",
            "type",
            "name",
            "qualified_name",
            "file_path",
            "start_line",
            "end_line",
            "start_column",
            "end_column",
            "language",
            "signature",
            "doc_comment",
            "source_hash",
            "metadata",
            "is_test",
            "body_in_signature",
        ];
        for col in &expected {
            assert!(
                columns.contains(&col.to_string()),
                "nodes table should have column '{col}', found: {columns:?}"
            );
        }
    }

    // -- Additional schema tests (Phase 18D) ----------------------------------

    #[test]
    fn edges_table_has_expected_columns() {
        let conn = setup();
        let columns: Vec<String> = conn
            .prepare("PRAGMA table_info(edges)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        for col in &[
            "id",
            "source_id",
            "target_id",
            "type",
            "file_path",
            "line",
            "target_name",
            "properties",
            "location_in_columns",
            "call_position",
        ] {
            assert!(
                columns.contains(&col.to_string()),
                "edges table should have column '{col}', found: {columns:?}"
            );
        }
    }

    #[test]
    fn edge_evidence_migration_requires_one_safe_source_reindex() {
        let file = NamedTempFile::new().expect("temporary database path");
        let old = Connection::open(file.path()).expect("open old database");
        old.execute_batch(
            "CREATE TABLE edges (\
               id INTEGER PRIMARY KEY AUTOINCREMENT,\
               source_id TEXT NOT NULL,\
               target_id TEXT NOT NULL,\
               type TEXT NOT NULL,\
               properties TEXT\
             );\
             CREATE UNIQUE INDEX idx_edges_source_target_type \
             ON edges(source_id, target_id, type);",
        )
        .expect("old edge schema");
        drop(old);

        let conn = initialize_database(file.path().to_str().expect("UTF-8 database path"))
            .expect("migrate old database");
        let columns = conn
            .prepare("PRAGMA table_info(edges)")
            .expect("edge info")
            .query_map([], |row| row.get::<_, String>(1))
            .expect("edge columns")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("read edge columns");
        assert!(columns.contains(&"file_path".to_string()));
        assert!(columns.contains(&"line".to_string()));
        assert!(columns.contains(&"target_name".to_string()));
        assert!(!object_exists(
            &conn,
            "index",
            "idx_edges_source_target_type"
        ));
        assert!(object_exists(
            &conn,
            "index",
            "idx_edges_source_target_type_location"
        ));
        let reindex_required: String = conn
            .query_row(
                "SELECT value FROM index_metadata WHERE key = 'full_reindex_required'",
                [],
                |row| row.get(0),
            )
            .expect("migration state");
        assert_eq!(reindex_required, "1");
    }

    #[test]
    fn fact_extraction_version_change_requires_one_safe_source_reindex() {
        let file = NamedTempFile::new().expect("temporary database path");
        let path = file.path().to_str().expect("UTF-8 database path");
        let initial = initialize_database(path).expect("initialize current database");
        initial
            .execute(
                "UPDATE index_metadata SET value = '6' WHERE key = 'fact_extraction_version'",
                [],
            )
            .expect("simulate an older fact extractor");
        initial
            .execute(
                "UPDATE index_metadata SET value = '0' WHERE key = 'full_reindex_required'",
                [],
            )
            .expect("clear prior migration marker");
        drop(initial);

        let migrated = initialize_database(path).expect("reopen older fact index");
        let extraction_version: String = migrated
            .query_row(
                "SELECT value FROM index_metadata WHERE key = 'fact_extraction_version'",
                [],
                |row| row.get(0),
            )
            .expect("current fact extraction version");
        let reindex_required: String = migrated
            .query_row(
                "SELECT value FROM index_metadata WHERE key = 'full_reindex_required'",
                [],
                |row| row.get(0),
            )
            .expect("migration marker");
        assert_eq!(extraction_version, FACT_EXTRACTION_VERSION);
        assert_eq!(reindex_required, "1");
    }

    #[test]
    fn file_hashes_table_has_expected_columns() {
        let conn = setup();
        let columns: Vec<String> = conn
            .prepare("PRAGMA table_info(file_hashes)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        for col in &["file_path", "content_hash", "language", "indexed_at"] {
            assert!(
                columns.contains(&col.to_string()),
                "file_hashes table should have column '{col}', found: {columns:?}"
            );
        }
    }

    #[test]
    fn unresolved_refs_table_has_expected_columns() {
        let conn = setup();
        let columns: Vec<String> = conn
            .prepare("PRAGMA table_info(unresolved_refs)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        for col in &[
            "id",
            "source_id",
            "specifier",
            "ref_type",
            "file_path",
            "line",
        ] {
            assert!(
                columns.contains(&col.to_string()),
                "unresolved_refs table should have column '{col}', found: {columns:?}"
            );
        }
    }

    #[test]
    fn fts_search_works_with_qualified_name() {
        let conn = setup();
        conn.execute(
            "INSERT INTO nodes (id, type, name, qualified_name, file_path, start_line, end_line, language)
             VALUES ('n1', 'method', 'findUser', 'UserService.findUser', 'src/service.ts', 10, 20, 'typescript')",
            [],
        )
        .unwrap();

        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fts_nodes WHERE fts_nodes MATCH 'UserService'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "FTS should match on qualified_name");
    }

    #[test]
    fn fts_search_works_with_doc_comment() {
        let conn = setup();
        conn.execute(
            "INSERT INTO nodes (id, type, name, file_path, start_line, end_line, language, doc_comment)
             VALUES ('n1', 'function', 'process', 'src/app.ts', 1, 5, 'typescript', 'Processes incoming requests from the API gateway')",
            [],
        )
        .unwrap();

        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fts_nodes WHERE fts_nodes MATCH 'gateway'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "FTS should match on doc_comment");
    }

    #[test]
    fn fts_triggers_fire_on_update() {
        let conn = setup();
        conn.execute(
            "INSERT INTO nodes (id, type, name, file_path, start_line, end_line, language)
             VALUES ('n1', 'function', 'oldName', 'src/app.ts', 1, 5, 'typescript')",
            [],
        )
        .unwrap();

        // Verify old name is in FTS
        let count_old: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fts_nodes WHERE fts_nodes MATCH 'oldName'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count_old, 1);

        // Update the name
        conn.execute("UPDATE nodes SET name = 'newName' WHERE id = 'n1'", [])
            .unwrap();

        // Old name should be gone
        let count_old_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fts_nodes WHERE fts_nodes MATCH 'oldName'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            count_old_after, 0,
            "Old name should be removed from FTS after update"
        );

        // New name should be present
        let count_new: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fts_nodes WHERE fts_nodes MATCH 'newName'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count_new, 1, "New name should be in FTS after update");
    }

    #[test]
    fn multiple_nodes_in_fts() {
        let conn = setup();
        for i in 0..10 {
            conn.execute(
                "INSERT INTO nodes (id, type, name, file_path, start_line, end_line, language)
                 VALUES (?1, 'function', ?2, 'src/app.ts', ?3, ?4, 'typescript')",
                rusqlite::params![format!("n{}", i), format!("function{}", i), i, i + 5],
            )
            .unwrap();
        }

        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fts_nodes WHERE fts_nodes MATCH 'function*'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            count, 10,
            "FTS should find all 10 functions with prefix match"
        );
    }

    #[test]
    fn schema_handles_null_optional_columns() {
        let conn = setup();
        // Insert with minimal columns (NULLs for optional)
        conn.execute(
            "INSERT INTO nodes (id, type, name, file_path, start_line, end_line, language)
             VALUES ('n1', 'function', 'minimal', 'src/app.ts', 1, 5, 'typescript')",
            [],
        )
        .unwrap();

        let (qn, sig, doc, meta): (Option<String>, Option<String>, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT qualified_name, signature, doc_comment, metadata FROM nodes WHERE id = 'n1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert!(qn.is_none());
        assert!(sig.is_none());
        assert!(doc.is_none());
        assert!(meta.is_none());
    }

    #[test]
    fn edges_autoincrement_id() {
        let conn = setup();
        // Insert a node first
        conn.execute(
            "INSERT INTO nodes (id, type, name, file_path, start_line, end_line, language)
             VALUES ('n1', 'function', 'fn1', 'src/a.ts', 1, 5, 'typescript')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO nodes (id, type, name, file_path, start_line, end_line, language)
             VALUES ('n2', 'function', 'fn2', 'src/b.ts', 1, 5, 'typescript')",
            [],
        )
        .unwrap();

        // Insert edges
        conn.execute(
            "INSERT INTO edges (source_id, target_id, type) VALUES ('n1', 'n2', 'calls')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO edges (source_id, target_id, type) VALUES ('n2', 'n1', 'calls')",
            [],
        )
        .unwrap();

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM edges", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 2);

        // IDs should be auto-incrementing
        let ids: Vec<i64> = conn
            .prepare("SELECT id FROM edges ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert_eq!(ids.len(), 2);
        assert!(ids[1] > ids[0], "Edge IDs should auto-increment");
    }

    #[test]
    fn file_hashes_default_indexed_at() {
        let conn = setup();
        conn.execute(
            "INSERT INTO file_hashes (file_path, content_hash, language) VALUES ('src/app.ts', 'abc123', 'typescript')",
            [],
        )
        .unwrap();

        let indexed_at: i64 = conn
            .query_row(
                "SELECT indexed_at FROM file_hashes WHERE file_path = 'src/app.ts'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        // Should be a reasonable Unix timestamp (after 2020)
        assert!(
            indexed_at > 1577836800,
            "indexed_at should be a valid timestamp, got {}",
            indexed_at
        );
    }

    #[test]
    fn unresolved_refs_index_exists() {
        let conn = setup();
        assert!(
            object_exists(&conn, "index", "idx_unresolved_file"),
            "unresolved_refs file index should exist"
        );
    }

    #[test]
    fn insert_and_query_unresolved_ref() {
        let conn = setup();
        conn.execute(
            "INSERT INTO unresolved_refs (source_id, specifier, ref_type, file_path, line) \
             VALUES ('n1', './missing', 'import', 'src/app.ts', 3)",
            [],
        )
        .unwrap();

        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM unresolved_refs WHERE file_path = 'src/app.ts'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn node_default_column_values() {
        let conn = setup();
        conn.execute(
            "INSERT INTO nodes (id, type, name, file_path, start_line, end_line, language)
             VALUES ('n1', 'function', 'fn1', 'src/a.ts', 1, 5, 'typescript')",
            [],
        )
        .unwrap();

        let (start_col, end_col): (i64, i64) = conn
            .query_row(
                "SELECT start_column, end_column FROM nodes WHERE id = 'n1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(start_col, 0, "start_column default should be 0");
        assert_eq!(end_col, 0, "end_column default should be 0");
    }

    #[test]
    fn nodes_primary_key_prevents_duplicates() {
        let conn = setup();
        conn.execute(
            "INSERT INTO nodes (id, type, name, file_path, start_line, end_line, language)
             VALUES ('n1', 'function', 'fn1', 'src/a.ts', 1, 5, 'typescript')",
            [],
        )
        .unwrap();

        // Inserting with same ID should fail (without ON CONFLICT)
        let result = conn.execute(
            "INSERT INTO nodes (id, type, name, file_path, start_line, end_line, language)
             VALUES ('n1', 'class', 'different', 'src/b.ts', 10, 20, 'typescript')",
            [],
        );
        assert!(result.is_err(), "Duplicate primary key should fail");
    }

    #[test]
    fn file_hashes_primary_key_prevents_duplicates() {
        let conn = setup();
        conn.execute(
            "INSERT INTO file_hashes (file_path, content_hash, language)
             VALUES ('src/a.ts', 'hash1', 'typescript')",
            [],
        )
        .unwrap();

        let result = conn.execute(
            "INSERT INTO file_hashes (file_path, content_hash, language)
             VALUES ('src/a.ts', 'hash2', 'typescript')",
            [],
        );
        assert!(result.is_err(), "Duplicate file_path should fail");
    }

    #[test]
    fn all_table_count() {
        let conn = setup();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name NOT LIKE 'fts_nodes_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        // nodes, edges, file_hashes, unresolved_refs, fts_nodes
        assert!(count >= 5, "Should have at least 5 tables, got {}", count);
    }

    #[test]
    fn is_test_column_exists_with_default() {
        let conn = setup();

        // Insert a node without specifying is_test — should default to 0
        conn.execute(
            "INSERT INTO nodes (id, type, name, file_path, start_line, end_line, language)
             VALUES ('n1', 'function', 'hello', 'src/main.ts', 1, 5, 'typescript')",
            [],
        )
        .unwrap();

        let is_test: i32 = conn
            .query_row("SELECT is_test FROM nodes WHERE id = 'n1'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(is_test, 0, "is_test should default to 0");
    }

    #[test]
    fn is_test_column_can_be_set() {
        let conn = setup();

        conn.execute(
            "INSERT INTO nodes (id, type, name, file_path, start_line, end_line, language, is_test)
             VALUES ('t1', 'function', 'test_login', 'tests/auth.py', 1, 5, 'python', 1)",
            [],
        )
        .unwrap();

        let is_test: i32 = conn
            .query_row("SELECT is_test FROM nodes WHERE id = 't1'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(is_test, 1, "is_test should be 1 for test node");
    }

    #[test]
    fn is_test_index_exists() {
        let conn = setup();
        assert!(
            object_exists(&conn, "index", "idx_nodes_is_test"),
            "partial index on is_test should exist"
        );
    }

    #[test]
    fn query_is_test_filtered() {
        let conn = setup();

        // Insert test and non-test nodes
        conn.execute(
            "INSERT INTO nodes (id, type, name, file_path, start_line, end_line, language, is_test)
             VALUES ('t1', 'function', 'test_add', 'tests/math.py', 1, 5, 'python', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO nodes (id, type, name, file_path, start_line, end_line, language, is_test)
             VALUES ('r1', 'function', 'add', 'src/math.py', 1, 5, 'python', 0)",
            [],
        )
        .unwrap();

        let test_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM nodes WHERE is_test = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(test_count, 1, "should find exactly 1 test node");
    }
}
