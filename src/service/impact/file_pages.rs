//! Resume file-scope tokens in the same indexed order. The first page
//! can have gaps after preferring distinct lines among repeated calls.
use super::super::{page_scope, Freshness};
use super::sibling_pages::{stale, Position, LENGTH};
use super::*;
const FILE: u8 = 92;
pub(super) const CURSOR_LEN: usize = LENGTH;
fn scope(snapshot: &Freshness, node: &CodeNode) -> String {
    page_scope(&["file-tokens", &snapshot.repository_root, &node.id])
}

pub(super) struct FilePosition {
    offset: usize,
    skip: u64,
}
impl FilePosition {
    pub fn start(skip: u64) -> Self {
        Self { offset: 0, skip }
    }
    pub fn encode(
        &self,
        snapshot: &Freshness,
        node: &CodeNode,
        fingerprint: &str,
    ) -> Result<String> {
        Position::encode(
            FILE,
            &scope(snapshot, node),
            snapshot.generation,
            fingerprint,
            self.offset,
            self.skip,
        )
    }
}
impl CodeFacts {
    pub(super) fn more_file_calls(
        &self,
        owners: &RustImplProjection,
        node: &CodeNode,
        snapshot: &Freshness,
        limit: usize,
        raw: &str,
    ) -> Result<Value> {
        let p = Position::decode(raw, FILE)?;
        let hash = self.store.review_snapshot()?;
        if !p.current(snapshot, &scope(snapshot, node), &hash)?
            || self.store.generation()? != snapshot.generation
        {
            return Ok(stale(snapshot));
        }
        let mut pos = FilePosition {
            offset: p.at,
            skip: p.skip,
        };
        let edges = self.store.confirmed_file_calls(
            &node.id,
            limit + 1 + pos.skip.count_ones() as usize,
            pos.offset,
            constructor_seed(node),
        )?;
        let mut sites = vec![];
        let mut next = None;
        for edge in edges {
            if pos.skip & 1 == 0 {
                if sites.len() == limit {
                    next = Some(pos.encode(snapshot, node, &hash)?);
                    break;
                }
                sites.push(self.static_call_site(&edge)?);
            }
            pos.offset += 1;
            pos.skip >>= 1;
        }
        let mut review = json!({"sites":sites,"truncated":next.is_some(),"note":"Static file calls only. This page does not extend the traversal or imply test coverage."});
        if let Some(c) = next {
            review["file_cursor"] = json!(c)
        }
        Ok(
            json!({"section":"review","status":"ok","definition":self.symbol_fact(owners,node)?,
             "freshness":snapshot,"bounded_by":limit,"review":review}),
        )
    }
}
