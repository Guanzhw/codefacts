//! Iterate each fixed ambiguous declaration list in round-robin order.
//! A lane which has no rows at the current round remains exhausted.
use super::super::{page_scope, DefinitionQuery, Freshness, SymbolFact};
use super::sibling_pages::{Position, LENGTH};
use super::*;
const STATIC: u8 = 79;
pub(super) fn is_group(raw: &str) -> bool {
    raw.len() == LENGTH && raw.starts_with('T')
}
impl CodeFacts {
    pub(super) fn ambiguous_static_calls(
        &self,
        matches: &[SymbolFact],
        limit: usize,
        snapshot: &Freshness,
        query: DefinitionQuery<'_>,
        cursor: Option<&str>,
    ) -> Result<Option<Value>> {
        let Some(first) = matches.first() else {
            return Ok(None);
        };
        if matches.len() >= super::super::MAX_LIMIT
            || snapshot.status != "fresh"
            || matches.iter().any(|m| {
                m.language != first.language
                    || (query.file_path.is_some()
                        && m.evidence.file_path != first.evidence.file_path)
                    || m.name != first.name
            })
        {
            return Ok(None);
        }
        let go = first.language == "go";
        let construct = matches!(
            first.language.as_str(),
            "javascript" | "typescript" | "tsx" | "jsx"
        ) && first.name == "constructor";
        if !go && !construct && first.language != "rust" {
            return Ok(None);
        }
        let ids: Vec<_> = matches
            .iter()
            .filter(|m| m.kind == "method" || go && m.kind == "function")
            .map(|m| m.id.as_str())
            .collect();
        if ids.is_empty() {
            return Ok(None);
        }
        let line = query.line.unwrap_or_default().to_string();
        let mut parts = vec![
            if query.file_path.is_some() {
                "same-file-static"
            } else {
                "context-static"
            },
            &snapshot.repository_root,
            query.symbol,
            &first.evidence.file_path,
            &line,
        ];
        parts.extend(&ids);
        let scope = page_scope(&parts);
        let mut stamp = None;
        let mut slot = 0;
        if let Some(raw) = cursor {
            if !is_group(raw) {
                return Ok(None);
            }
            let pos = Position::decode(raw, STATIC)?;
            let current = self.store.review_snapshot()?;
            if !pos.current(snapshot, &scope, &current)?
                || self.store.generation()? != snapshot.generation
            {
                return Ok(None);
            }
            stamp = Some(current);
            slot = pos.at;
        }
        let mut lanes = Vec::new();
        for (i, id) in ids.iter().enumerate() {
            let at = slot / ids.len() + usize::from(i < slot % ids.len());
            let rows = if construct {
                self.store.construction_sites(id, limit + 1, at, false)?
            } else {
                self.store.static_calls_to_page(id, limit + 1, at)?
            };
            lanes.push(rows.into_iter());
        }
        let (sites, clipped) = self.take_static_sites(&mut lanes, limit, &mut slot)?;
        if sites.is_empty() {
            return Ok(None);
        }
        let mut out = json!({"sites":sites,"limit":limit,"truncated":clipped,
            "note":"Direct static calls only. Match each target_id with its declaration in matches. No target was selected. No traversal or test inference."});
        if clipped && self.store.generation()? == snapshot.generation {
            let stamp = match stamp {
                Some(s) => s,
                None => self.store.review_snapshot()?,
            };
            out["next_cursor"] = json!(Position::encode(
                STATIC,
                &scope,
                snapshot.generation,
                &stamp,
                slot,
                0
            )?);
        }
        Ok(Some(out))
    }

    pub(super) fn ambiguous_rust_tests(
        &self,
        matches: &[SymbolFact],
        limit: usize,
        snapshot: &Freshness,
        reply: &mut Value,
    ) -> Result<()> {
        if matches.len() > 16
            || snapshot.status != "fresh"
            || matches.iter().any(|m| m.language != "rust")
            || self.store.generation()? != snapshot.generation
        {
            return Ok(());
        }
        let mut open = limit.saturating_sub(
            reply["direct_calls"]["sites"]
                .as_array()
                .map_or(0, Vec::len),
        );
        let mut sites = vec![];
        let mut clipped = false;
        for m in matches.iter().filter(|m| m.rust_impl.is_some()) {
            if open == 0 {
                clipped = true;
                break;
            }
            let Some(n) = self.store.get_node(&m.id)? else {
                continue;
            };
            let mut candidates = vec![];
            clipped |= self.rust_review(&n, &mut candidates, open, snapshot.generation)?;
            for mut row in candidates {
                if row.get("assertion").is_none() {
                    continue;
                }
                row["target_id"] = json!(&m.id);
                sites.push(row);
                open -= 1;
            }
        }
        if !sites.is_empty() {
            reply["conditional_calls"] = json!({"sites":sites,"truncated":clipped,"note":"Conditional assertion operands. Check macros and dispatch in source. No traversal or coverage inference."})
        }
        Ok(())
    }
}
