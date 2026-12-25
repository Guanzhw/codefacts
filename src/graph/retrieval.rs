//! Derived lexical recall over caller-verified source, with original line locations.
//!
//! These tables are disposable and independent of the canonical fact schema. A
//! match is a candidate location; callers must verify its file hash and read the
//! actual source before returning evidence.

use std::collections::{HashMap, HashSet};

use rusqlite::params;

use crate::error::Result;

use super::store::{append_identifier, GraphStore};

const CHUNK_LINES: usize = 40;
const CHUNK_OVERLAP: usize = 6;
const MAX_QUERY_TERMS: usize = 24;
pub(crate) const MAX_QUERY_CHARS: usize = 8192;
const MAX_MATCHES: usize = 256;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS retrieval_files (
    file_path TEXT PRIMARY KEY,
    source_hash TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS retrieval_chunks (
    id INTEGER PRIMARY KEY,
    file_path TEXT NOT NULL,
    start_line INTEGER NOT NULL,
    end_line INTEGER NOT NULL,
    source_words TEXT NOT NULL,
    path_words TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_retrieval_chunks_file ON retrieval_chunks(file_path);
CREATE VIRTUAL TABLE IF NOT EXISTS retrieval_fts USING fts5(
    source_words, path_words,
    content='retrieval_chunks', content_rowid='id',
    tokenize='porter unicode61'
);
CREATE TRIGGER IF NOT EXISTS retrieval_chunks_ai AFTER INSERT ON retrieval_chunks BEGIN
    INSERT INTO retrieval_fts(rowid, source_words, path_words)
    VALUES (new.id, new.source_words, new.path_words);
END;
CREATE TRIGGER IF NOT EXISTS retrieval_chunks_ad AFTER DELETE ON retrieval_chunks BEGIN
    INSERT INTO retrieval_fts(retrieval_fts, rowid, source_words, path_words)
    VALUES ('delete', old.id, old.source_words, old.path_words);
END;
";

/// A ranked source-chunk location, without a stored source payload.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceMatch {
    pub file_path: String,
    pub start_line: u32,
    pub end_line: u32,
    /// Positive relevance weight: higher scores rank first.
    pub score: f64,
}

impl GraphStore {
    fn ensure_retrieval_schema(&self) -> Result<()> {
        self.conn.execute_batch(SCHEMA)?;
        Ok(())
    }

    /// Hashes of sources currently represented in the derived lexical index.
    pub fn retrieval_hashes(&self) -> Result<HashMap<String, String>> {
        self.ensure_retrieval_schema()?;
        let mut statement = self
            .conn
            .prepare_cached("SELECT file_path, source_hash FROM retrieval_files")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<HashMap<_, _>>>()?)
    }

    /// Replace a file's recall chunks atomically using caller-hash-verified source.
    pub fn upsert_retrieval_source(&self, file_path: &str, hash: &str, source: &str) -> Result<()> {
        self.ensure_retrieval_schema()?;
        let lines: Vec<&str> = source.lines().collect();
        let path_words = normalize_words(file_path);
        self.with_transaction(|store| {
            store.conn.execute(
                "DELETE FROM retrieval_chunks WHERE file_path = ?1",
                [file_path],
            )?;
            let mut statement = store.conn.prepare_cached(
                "INSERT INTO retrieval_chunks \
                 (file_path, start_line, end_line, source_words, path_words) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            let mut start = 0;
            while start < lines.len() {
                let end = (start + CHUNK_LINES).min(lines.len());
                let source_words = normalize_words(&lines[start..end].join("\n"));
                statement.execute(params![
                    file_path,
                    (start + 1) as u32,
                    end as u32,
                    source_words,
                    path_words
                ])?;
                if end == lines.len() {
                    break;
                }
                start += CHUNK_LINES - CHUNK_OVERLAP;
            }
            store.conn.execute(
                "INSERT INTO retrieval_files (file_path, source_hash) VALUES (?1, ?2) \
                 ON CONFLICT(file_path) DO UPDATE SET source_hash = excluded.source_hash",
                params![file_path, hash],
            )?;
            Ok(())
        })
    }

    /// Remove both a file's recall chunks and its recorded source hash.
    pub fn delete_retrieval_source(&self, file_path: &str) -> Result<()> {
        self.ensure_retrieval_schema()?;
        self.with_transaction(|store| {
            store.conn.execute(
                "DELETE FROM retrieval_chunks WHERE file_path = ?1",
                [file_path],
            )?;
            store.conn.execute(
                "DELETE FROM retrieval_files WHERE file_path = ?1",
                [file_path],
            )?;
            Ok(())
        })
    }

    /// Recall bounded chunks using safe OR terms from a natural-language task.
    ///
    /// Results use BM25 over source words and identifier-expanded paths, then
    /// file path and line for deterministic ties. `path_prefix` names an exact
    /// file or a directory; SQL wildcard characters in paths remain literal.
    pub fn search_retrieval(
        &self,
        query: &str,
        path_prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SourceMatch>> {
        self.ensure_retrieval_schema()?;
        let terms = query_terms(query);
        if terms.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let expression = terms
            .iter()
            .map(|term| format!("\"{term}\""))
            .collect::<Vec<_>>()
            .join(" OR ");
        let mut statement = self.conn.prepare_cached(
            "SELECT c.file_path, c.start_line, c.end_line, -bm25(retrieval_fts, 1.0, 0.5) \
             FROM retrieval_fts JOIN retrieval_chunks c ON c.id = retrieval_fts.rowid \
             WHERE retrieval_fts MATCH ?1 \
             AND (?2 IS NULL OR c.file_path = ?2 \
                  OR substr(c.file_path, 1, length(rtrim(?2, '/')) + 1) = rtrim(?2, '/') || '/') \
             ORDER BY bm25(retrieval_fts, 1.0, 0.5), c.file_path, c.start_line \
             LIMIT ?3",
        )?;
        let rows = statement.query_map(
            params![expression, path_prefix, limit.min(MAX_MATCHES) as u32],
            |row| {
                Ok(SourceMatch {
                    file_path: row.get(0)?,
                    start_line: row.get(1)?,
                    end_line: row.get(2)?,
                    score: row.get(3)?,
                })
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

/// Identifier-expanded lexical text shared by indexing and excerpt selection.
pub(crate) fn normalize_words(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for word in text
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .filter(|s| !s.is_empty())
    {
        if !out.is_empty() {
            out.push(' ');
        }
        append_identifier(&mut out, word);
    }
    if out.is_ascii() {
        out.make_ascii_lowercase();
        out
    } else {
        out.to_lowercase()
    }
}

/// Safe bounded lexical task terms shared by recall and excerpt selection.
pub(crate) fn query_terms(query: &str) -> Vec<String> {
    let bounded: String = query.chars().take(MAX_QUERY_CHARS).collect();
    let normalized = normalize_words(&bounded);
    let mut seen = HashSet::new();
    normalized
        .split_whitespace()
        .filter(|term| !is_task_filler(term))
        .filter(|term| seen.insert((*term).to_string()))
        .take(MAX_QUERY_TERMS)
        .map(str::to_string)
        .collect()
}

fn is_task_filler(term: &str) -> bool {
    matches!(
        term,
        "a" | "an"
            | "and"
            | "are"
            | "as"
            | "at"
            | "be"
            | "been"
            | "but"
            | "by"
            | "can"
            | "could"
            | "did"
            | "do"
            | "does"
            | "for"
            | "from"
            | "had"
            | "has"
            | "have"
            | "how"
            | "i"
            | "if"
            | "in"
            | "into"
            | "is"
            | "it"
            | "its"
            | "me"
            | "my"
            | "of"
            | "on"
            | "or"
            | "our"
            | "should"
            | "so"
            | "some"
            | "that"
            | "the"
            | "their"
            | "them"
            | "there"
            | "these"
            | "they"
            | "this"
            | "those"
            | "to"
            | "us"
            | "was"
            | "we"
            | "were"
            | "what"
            | "when"
            | "where"
            | "which"
            | "who"
            | "why"
            | "will"
            | "with"
            | "would"
            | "you"
            | "your"
            | "please"
            | "find"
            | "show"
            | "locate"
            | "explain"
            | "tell"
            | "looking"
            | "look"
            | "want"
            | "need"
            | "code"
            | "function"
            | "functions"
            | "method"
            | "methods"
            | "class"
            | "classes"
            | "repo"
            | "repository"
            | "project"
            | "implementation"
            | "implemented"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn store() -> GraphStore {
        GraphStore::from_connection(Connection::open_in_memory().unwrap())
    }

    #[test]
    fn natural_task_retrieves_comment_body_and_identifier_words() {
        let store = store();
        store
            .upsert_retrieval_source(
                "src/PaymentService.rs",
                "hash",
                "fn retryPayment() {\n    // jitter before reconnecting the socket\n    let delay = exponential_backoff();\n}",
            )
            .unwrap();
        for query in [
            "Please show me where the code implements jitter before reconnecting",
            "how does exponential backoff work in this repository",
            "payment service retry",
            "retryPayment",
            "reconnection socket",
        ] {
            let matches = store.search_retrieval(query, None, 10).unwrap();
            assert_eq!(matches.len(), 1, "{query}");
            assert_eq!(matches[0].file_path, "src/PaymentService.rs");
            assert_eq!((matches[0].start_line, matches[0].end_line), (1, 4));
            assert!(matches[0].score > 0.0);
        }
    }

    #[test]
    fn scope_is_literal_and_rank_order_is_repeatable() {
        let store = store();
        for path in ["src/payment_%/b.rs", "src/payment_%/a.rs", "tests/a.rs"] {
            store
                .upsert_retrieval_source(path, "hash", "fn chargeAccount() {}")
                .unwrap();
        }
        let matches = store
            .search_retrieval("charge account", Some("src/payment_%/"), 10)
            .unwrap();
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].file_path, "src/payment_%/a.rs");
        assert_eq!(matches[1].file_path, "src/payment_%/b.rs");
        assert_eq!(
            matches,
            store
                .search_retrieval("charge account", Some("src/payment_%/"), 10)
                .unwrap()
        );
        assert_eq!(store.search_retrieval("charge", None, 1).unwrap().len(), 1);
    }

    #[test]
    fn scope_filters_directory_boundaries_before_limit_and_accepts_exact_files() {
        let store = store();
        for (path, source) in [
            ("src/foobar/a.rs", "needle"),
            ("src/foo_bar/a.rs", "needle"),
            ("src/foo/a.rs", "needle unrelated words"),
            ("src/foo/a.rs.extra", "needle"),
            ("src/foo_%/a.rs", "needle"),
            ("src/foo_other/a.rs", "needle"),
        ] {
            store.upsert_retrieval_source(path, "hash", source).unwrap();
        }
        let scoped = store
            .search_retrieval("needle", Some("src/foo"), 10)
            .unwrap();
        assert_eq!(
            scoped
                .iter()
                .map(|m| m.file_path.as_str())
                .collect::<Vec<_>>(),
            ["src/foo/a.rs.extra", "src/foo/a.rs"]
        );
        assert_eq!(
            store
                .search_retrieval("needle", Some("src/foo"), 1)
                .unwrap()[0]
                .file_path,
            "src/foo/a.rs.extra"
        );
        let exact = store
            .search_retrieval("needle", Some("src/foo/a.rs"), 1)
            .unwrap();
        assert_eq!(exact[0].file_path, "src/foo/a.rs");
        let literal = store
            .search_retrieval("needle", Some("src/foo_%"), 10)
            .unwrap();
        assert_eq!(literal.len(), 1);
        assert_eq!(literal[0].file_path, "src/foo_%/a.rs");
    }

    #[test]
    fn replacement_and_delete_remove_old_terms_and_hashes() {
        let store = store();
        store
            .upsert_retrieval_source("a.rs", "old", "nectarine")
            .unwrap();
        store
            .upsert_retrieval_source("a.rs", "new", "apricot")
            .unwrap();
        assert!(store
            .search_retrieval("nectarine", None, 10)
            .unwrap()
            .is_empty());
        assert_eq!(
            store.search_retrieval("apricot", None, 10).unwrap().len(),
            1
        );
        assert_eq!(store.retrieval_hashes().unwrap()["a.rs"], "new");
        store.delete_retrieval_source("a.rs").unwrap();
        assert!(store
            .search_retrieval("apricot", None, 10)
            .unwrap()
            .is_empty());
        assert!(store.retrieval_hashes().unwrap().is_empty());
    }

    #[test]
    fn read_snapshot_rejects_retrieval_mutations_without_changing_hashes_or_terms() {
        let store = store();
        store
            .upsert_retrieval_source("a.rs", "old", "nectarine")
            .unwrap();
        let hashes = store.retrieval_hashes().unwrap();
        let matches = store.search_retrieval("nectarine", None, 10).unwrap();
        assert_eq!(matches.len(), 1);
        store
            .with_read_snapshot(|store| {
                let replacement = store
                    .upsert_retrieval_source("a.rs", "new", "apricot")
                    .unwrap_err();
                assert!(replacement
                    .to_string()
                    .contains("cannot mutate during a node read snapshot"));
                let deletion = store.delete_retrieval_source("a.rs").unwrap_err();
                assert!(deletion
                    .to_string()
                    .contains("cannot mutate during a node read snapshot"));
                Ok(())
            })
            .unwrap();
        assert_eq!(store.retrieval_hashes().unwrap(), hashes);
        assert_eq!(
            store.search_retrieval("nectarine", None, 10).unwrap(),
            matches
        );
        assert!(store
            .search_retrieval("apricot", None, 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn chunks_preserve_line_bounds_and_overlap() {
        let store = store();
        let mut lines = vec!["unrelated"; 75];
        lines[36] = "boundaryneedle";
        lines[74] = "lastneedle";
        store
            .upsert_retrieval_source("a.rs", "hash", &format!("{}\n", lines.join("\r\n")))
            .unwrap();
        let matches = store.search_retrieval("boundaryneedle", None, 10).unwrap();
        assert_eq!(matches.len(), 2);
        let mut bounds = matches
            .iter()
            .map(|m| (m.start_line, m.end_line))
            .collect::<Vec<_>>();
        bounds.sort_unstable();
        assert_eq!(bounds, [(1, 40), (35, 74)]);
        let last = store.search_retrieval("lastneedle", None, 10).unwrap();
        assert_eq!((last[0].start_line, last[0].end_line), (69, 75));
    }

    #[test]
    fn query_syntax_is_data_and_queries_are_bounded() {
        let store = store();
        store
            .upsert_retrieval_source("a.rs", "hash", "apricot")
            .unwrap();
        assert_eq!(
            store
                .search_retrieval("\"apricot\" OR * NOT )", None, 10)
                .unwrap()
                .len(),
            1
        );
        assert!(store
            .search_retrieval("\"*(){}:-", None, 10)
            .unwrap()
            .is_empty());
        assert!(store
            .search_retrieval("please show me the code", None, 10)
            .unwrap()
            .is_empty());
        assert!(store
            .search_retrieval("apricot", None, 0)
            .unwrap()
            .is_empty());
        let long = (0..100)
            .map(|i| format!("term{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(query_terms(&long).len(), MAX_QUERY_TERMS);
    }

    #[test]
    fn empty_source_records_hash_without_fabricating_lines() {
        let store = store();
        store
            .upsert_retrieval_source("EmptySource.rs", "hash", "")
            .unwrap();
        assert_eq!(store.retrieval_hashes().unwrap()["EmptySource.rs"], "hash");
        assert!(store
            .search_retrieval("empty source", None, 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn failed_replacement_preserves_previous_chunks_and_hash() {
        let store = store();
        store
            .upsert_retrieval_source("a.rs", "old", "nectarine")
            .unwrap();
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER reject_retrieval_hash BEFORE UPDATE ON retrieval_files \
             BEGIN SELECT RAISE(ABORT, 'fixture failure'); END;",
            )
            .unwrap();
        assert!(store
            .upsert_retrieval_source("a.rs", "new", "apricot")
            .is_err());
        assert_eq!(store.retrieval_hashes().unwrap()["a.rs"], "old");
        assert_eq!(
            store.search_retrieval("nectarine", None, 10).unwrap().len(),
            1
        );
        assert!(store
            .search_retrieval("apricot", None, 10)
            .unwrap()
            .is_empty());
    }
}
