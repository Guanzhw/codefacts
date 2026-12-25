//! Delegation syntax is keyed by its own source file, never a call edge.
//! Joining the three independently refreshed files here makes removals,
//! renames and rewiring visible without reparsing the other two files.
use super::store::GraphStore;
use crate::{error::Result, indexer::delegates::Fact, types::CodeNode};
use rusqlite::params;
use serde_json::{json, Value};

impl GraphStore {
    pub(crate) fn replace_delegate_facts(&self, path: &str, facts: &[Fact]) -> Result<()> {
        for sql in [
            "DELETE FROM js_exports WHERE file_path=?1",
            "DELETE FROM js_delegates WHERE file_path=?1",
            "DELETE FROM js_wiring WHERE file_path=?1",
        ] {
            self.conn.prepare_cached(sql)?.execute([path])?;
        }
        for fact in facts {
            match fact {
                Fact::Export {
                    member,
                    line,
                    column,
                } => self
                    .conn
                    .prepare_cached("INSERT INTO js_exports VALUES (?1,?2,?3,?4)")?
                    .execute(params![path, member, line, column])?,
                Fact::Declaration {
                    receiver,
                    target,
                    member,
                    line,
                    anchors,
                } => self
                    .conn
                    .prepare_cached("INSERT INTO js_delegates VALUES (?1,?2,?3,?4,?5,?6)")?
                    .execute(params![
                        path,
                        receiver,
                        target,
                        member,
                        line,
                        serde_json::to_string(anchors)?
                    ])?,
                Fact::Wiring {
                    facade,
                    implementation,
                    target,
                    line,
                    anchors,
                } => self
                    .conn
                    .prepare_cached("INSERT INTO js_wiring VALUES (?1,?2,?3,?4,?5,?6)")?
                    .execute(params![
                        path,
                        facade,
                        implementation,
                        target,
                        line,
                        serde_json::to_string(anchors)?
                    ])?,
            };
        }
        Ok(())
    }

    pub(crate) fn delegation(&self, node: &CodeNode, limit: usize) -> Result<Option<Value>> {
        let limit = limit.min(8);
        let mut stmt = self.conn.prepare_cached(
            "SELECT d.receiver, d.target, d.file_path, d.line, d.anchors, df.content_hash,
                    w.file_path, w.line, w.anchors, wf.content_hash
             FROM js_exports e
             JOIN js_wiring w ON w.implementation=e.file_path
             JOIN js_delegates d ON d.file_path=w.facade AND d.target=w.target AND d.member=e.member
             JOIN file_hashes df ON df.file_path=d.file_path
             JOIN file_hashes wf ON wf.file_path=w.file_path
             WHERE e.file_path=?1 AND e.member=?2 AND e.line=?3 AND e.col=?4
             ORDER BY w.file_path, w.line, d.file_path, d.line LIMIT ?5",
        )?;
        let mut rows = stmt.query(params![
            node.file_path,
            node.name,
            node.start_line,
            node.start_column,
            limit + 1
        ])?;
        let mut sites = vec![];
        while let Some(row) = rows.next()? {
            let [import, export, chain]: [u32; 3] =
                serde_json::from_str(&row.get::<_, String>(4)?)?;
            let [fi, ti, fc, tc, creation]: [u32; 5] =
                serde_json::from_str(&row.get::<_, String>(8)?)?;
            sites.push(json!({
                "confidence": "conditional",
                "extractor": "tree-sitter:delegates",
                "receiver": row.get::<_, String>(0)?,
                "target": row.get::<_, String>(1)?,
                "member": node.name,
                "declaration": {
                    "file_path": row.get::<_, String>(2)?,
                    "start_line": row.get::<_, u32>(3)?,
                    "source_hash": row.get::<_, String>(5)?,
                    "import": import, "export": export, "chain": chain,
                },
                "wiring": {
                    "file_path": row.get::<_, String>(6)?,
                    "start_line": row.get::<_, u32>(7)?,
                    "source_hash": row.get::<_, String>(9)?,
                    "imports": [fi, ti], "constructor": [fc, tc], "instance": creation,
                },
            }));
        }
        if sites.is_empty() {
            return Ok(None);
        }
        let truncated = sites.len() > limit;
        sites.truncate(limit);
        Ok(Some(json!({
            "sites": sites, "truncated": truncated,
            "note": "CommonJS delegates.method and Object.create wiring. Pairs list receiver then target. Check runtime overrides. Declarations do not establish calls or coverage.",
        })))
    }
}
