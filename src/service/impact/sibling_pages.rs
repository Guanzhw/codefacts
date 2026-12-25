//! Cursor positions contain no stored answers. Check the selected group,
//! generation, current source set and provider order on each continuation.
use super::super::{page_scope, DefinitionQuery, Freshness, SymbolFact};
use super::*;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use sha2::{Digest, Sha256};
pub(super) const LENGTH: usize = 103; // ceil(77 bytes * 4/3)

pub(super) fn stale(snapshot: &Freshness) -> Value {
    json!({"status":"stale_cursor","freshness":snapshot,"message":"Scope or snapshot changed. Restart impact without the cursor."})
}

pub(super) struct Position {
    pub at: usize,
    pub skip: u64,
    generation: i64,
    source: [u8; 16],
    scope: [u8; 32],
}

fn invalid() -> CodeFactsError {
    CodeFactsError::Other("Invalid impact position".into())
}
impl Position {
    pub fn encode(
        kind: u8,
        scope: &str,
        generation: i64,
        source: &str,
        at: usize,
        skip: u64,
    ) -> Result<String> {
        let mut out = Vec::with_capacity(77);
        out.push(kind);
        out.extend_from_slice(&generation.to_be_bytes());
        out.extend_from_slice(&u32::try_from(at).map_err(|_| invalid())?.to_be_bytes());
        out.extend_from_slice(&skip.to_be_bytes());
        out.extend_from_slice(&Sha256::digest(scope.as_bytes()));
        out.extend_from_slice(&Sha256::digest(source.as_bytes())[..16]);
        let check = Sha256::digest(&out);
        out.extend_from_slice(&check[..8]);
        Ok(URL_SAFE_NO_PAD.encode(out))
    }
    pub fn decode(cursor: &str, kind: u8) -> Result<Self> {
        let b = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| invalid())?;
        if b.len() != 77 || b[0] != kind || Sha256::digest(&b[..69])[..8] != b[69..] {
            return Err(invalid());
        }
        Ok(Self {
            generation: i64::from_be_bytes(b[1..9].try_into().unwrap()),
            at: u32::from_be_bytes(b[9..13].try_into().unwrap()) as usize,
            skip: u64::from_be_bytes(b[13..21].try_into().unwrap()),
            scope: b[21..53].try_into().unwrap(),
            source: b[53..69].try_into().unwrap(),
        })
    }
    fn check_scope(&self, scope: &str) -> Result<()> {
        if self.scope[..] != Sha256::digest(scope.as_bytes())[..] {
            return Err(CodeFactsError::Other(
                "cursor does not belong to this request".into(),
            ));
        }
        Ok(())
    }
    pub fn current(&self, snapshot: &Freshness, scope: &str, source: &str) -> Result<bool> {
        self.check_scope(scope)?;
        Ok(snapshot.status == "fresh"
            && snapshot.generation == self.generation
            && self.source[..] == Sha256::digest(source.as_bytes())[..16])
    }
}
const SIBLING: u8 = 71;
pub(super) fn is_group(raw: &str) -> bool {
    raw.len() == LENGTH && raw.starts_with('R')
}
fn scope(snapshot: &Freshness, query: DefinitionQuery<'_>, ids: &[String]) -> String {
    let line = query.line.unwrap_or_default().to_string();
    let mut parts = vec![
        "checked-group",
        &snapshot.repository_root,
        query.symbol,
        query.file_path.unwrap_or(""),
        &line,
    ];
    parts.extend(ids.iter().map(String::as_str));
    page_scope(&parts)
}
pub(super) struct Group<'a> {
    pub ids: &'a [String],
    pub first: &'a SymbolFact,
    pub query: DefinitionQuery<'a>,
    pub snapshot: &'a Freshness,
    pub continuation: &'a mut Continuation,
    pub wide: bool,
}
#[derive(Default)]
pub(super) struct Continuation {
    pub next: Option<String>,
    pub offset: usize,
    pub skip: u64,
    pub unchecked: usize,
    pub overflow: usize,
    pub stale: bool,
    prior: Option<Position>,
}
impl Continuation {
    pub fn from_cursor(
        snapshot: &Freshness,
        query: DefinitionQuery<'_>,
        ids: &[String],
        raw: &str,
    ) -> Result<Option<Self>> {
        let p = Position::decode(raw, SIBLING)?;
        if snapshot.generation != p.generation || p.at >= EDGE_WORK_LIMIT {
            return Ok(None);
        }
        p.check_scope(&scope(snapshot, query, ids))?;
        Ok(Some(Self {
            offset: p.at,
            skip: p.skip,
            prior: Some(p),
            stale: true,
            ..Self::default()
        }))
    }
    pub fn finish(
        &mut self,
        project: &CodeFacts,
        snapshot: &Freshness,
        query: DefinitionQuery<'_>,
        ids: &[String],
        review: &super::super::lsp::CallReview<'_>,
    ) -> Result<()> {
        let Some(page) = review.page.as_ref() else {
            return Ok(());
        };
        if snapshot.status != "fresh" || project.store.generation()? != snapshot.generation {
            return Ok(());
        }
        if self.prior.is_none() && page.next.is_none() {
            return Ok(());
        }
        let fingerprint = page_scope(&[&project.store.review_snapshot()?, &page.order]);
        let scope = scope(snapshot, query, ids);
        if let Some(p) = &self.prior {
            self.stale = !p.current(snapshot, &scope, &fingerprint)?;
            if self.stale {
                return Ok(());
            }
        }
        if let Some(next) = page.next {
            self.next = Some(Position::encode(
                SIBLING,
                &scope,
                snapshot.generation,
                &fingerprint,
                next,
                page.skip,
            )?);
            self.overflow = page.overflow;
            self.unchecked = page.unchecked;
        }
        Ok(())
    }
}
