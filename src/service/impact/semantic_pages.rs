//! Repeat bounded definition checks against the same ranked call tokens.
//! Only the position and the snapshot identity cross a request boundary.
use super::super::typescript_review::ReceiverPage;
use super::super::{
    encode_page_cursor_value, lsp::CallReview, page_scope, Freshness, PageCursor,
    PAGE_CURSOR_VERSION,
};
use super::{
    review_matches, test_context, CodeEdge, CodeFacts, CodeFactsError, CodeNode, NodeKind, Result,
    RustImplProjection, EDGE_WORK_LIMIT,
};
use crate::graph::store::detect_is_test_node;
use serde_json::{json, Value};

pub(in crate::service) fn scope(snapshot: &Freshness, node: &CodeNode) -> String {
    page_scope(&["impact/semantic/v1", &snapshot.repository_root, &node.id])
}

pub(super) fn matched_site(
    call: &CodeEdge,
    location: &Value,
    check: Option<&CallReview<'_>>,
    callers: &[CodeNode],
) -> Value {
    let mut row = location.clone();
    if let Some(check) = check {
        if let Some(status) = check.implementation_lookup(call) {
            row["implementation_lookup"] = json!(status);
        }
        test_context(call, &mut row);
    }
    if check.is_none() && !call.file_path.ends_with(".py") {
        row["match_kind"] = json!("same_line");
        return row;
    }
    row["match_kind"] = json!(if check.is_some() {
        "call_definition"
    } else {
        "called_token"
    });
    attach_caller(call, callers, &mut row);
    row
}

// Only an indexed source symbol in the call's own file can identify
// the enclosing function. A file anchor or test title cannot.
pub(super) fn attach_caller(call: &CodeEdge, callers: &[CodeNode], row: &mut Value) {
    if let Some(owner) = callers.iter().find(|n| {
        n.id == call.source
            && n.file_path == call.file_path
            && (n.start_line..=n.end_line).contains(&call.line)
            && matches!(n.kind, NodeKind::Function | NodeKind::Method)
    }) {
        row["caller"] = json!({
            "id":owner.id,"name":owner.qualified_name.as_ref().unwrap_or(&owner.name),
            "start_line":owner.start_line,
        });
        row["test_associated"] = json!(detect_is_test_node(owner));
    }
}

fn cursor(
    snapshot: &Freshness,
    node: &CodeNode,
    offset: usize,
    fingerprint: &str,
    order: &str,
) -> Result<String> {
    encode_page_cursor_value(&PageCursor {
        version: PAGE_CURSOR_VERSION,
        generation: snapshot.generation,
        scope: scope(snapshot, node),
        offset,
        semantic_snapshot: Some(page_scope(&[fingerprint, order])),
    })
}

impl CodeFacts {
    pub(super) fn attach_check_cursor(
        &self,
        review: &mut Value,
        node: &CodeNode,
        snapshot: &Freshness,
        check: &CallReview<'_>,
    ) -> Result<()> {
        if let Some(page) = &check.page {
            if let Some(offset) = page.next {
                if self.store.generation()? == snapshot.generation {
                    let fingerprint = self.store.review_snapshot()?;
                    review["next_cursor"] =
                        json!(cursor(snapshot, node, offset, &fingerprint, &page.order)?);
                }
            }
        }
        Ok(())
    }

    pub(in crate::service) fn more_definitions(
        &self,
        owners: &RustImplProjection,
        node: &CodeNode,
        snapshot: &Freshness,
        limit: usize,
        token: PageCursor,
    ) -> Result<Value> {
        let stale = || json!({"status":"stale_cursor","freshness":snapshot,"message":"The indexed sources or candidate order changed. Restart impact without a cursor."});
        if token.offset >= EDGE_WORK_LIMIT {
            return Err(CodeFactsError::Other(
                "invalid semantic review offset".into(),
            ));
        }
        if token.generation != snapshot.generation
            || snapshot.status != "fresh"
            || self.store.generation()? != snapshot.generation
        {
            return Ok(stale());
        }
        let fingerprint = self.store.review_snapshot()?;
        let (mut calls, definition_only) =
            self.review_candidates(node, &self.review_targets(node)?, false)?;
        let clipped = calls.len() > EDGE_WORK_LIMIT;
        calls.truncate(EDGE_WORK_LIMIT);
        let mut check = CallReview::new(&calls, &node.name);
        check.definition_only = definition_only;
        check.page_checks(token.offset, limit, node);
        let mut semantic = self.semantic_evidence(node, usize::MAX, Some(&mut check))?;
        let locations = semantic
            .as_object_mut()
            .and_then(|s| s.remove("locations"))
            .unwrap_or_default();
        if semantic.get("definition_checks").is_none() {
            return Ok(
                json!({"status":"review_unavailable","section":"review","freshness":snapshot,
                "message":"The provider could not verify this page. Check its status and restart impact.",
                "review":{"truncated":true,"sites":[],"semantic":semantic}}),
            );
        }
        let page = check.page.as_ref().expect("configured check page");
        if token.semantic_snapshot.as_deref() != Some(&page_scope(&[&fingerprint, &page.order])) {
            return Ok(stale());
        }
        let matched: Vec<_> = review_matches(&calls, &locations, true)
            .filter_map(|(call, site)| site.map(|site| (call, site)))
            .collect();
        let mut ids: Vec<_> = matched
            .iter()
            .map(|(call, _)| call.source.clone())
            .collect();
        let mut hints = Vec::new();
        if matches!(
            node.language,
            crate::types::Language::TypeScript | crate::types::Language::Tsx
        ) {
            hints.extend(check.partial_hints().cloned());
            ids.extend(hints.iter().map(|edge| edge.source.clone()));
        }
        let owners_of_calls = self.store.get_nodes_by_ids(&ids)?;
        hints.retain(|edge| {
            owners_of_calls
                .iter()
                .any(|n| n.id == edge.source && n.file_path == edge.file_path)
        });
        let mut sites: Vec<_> = matched
            .into_iter()
            .map(|(call, site)| matched_site(call, site, Some(&check), &owners_of_calls))
            .collect();
        let mut truncated = page.next.is_some() || clipped || semantic["truncated"] == true;
        let mut review = json!({"semantic":semantic,
            "note":"Semantic tokens each matched one definition. Dispatch and coverage remain unknown. Test labels identify source context only."});
        if !hints.is_empty() {
            self.initial_conditions(
                node,
                ReceiverPage {
                    review: &mut review,
                    sites: &mut sites,
                    truncated: &mut truncated,
                    limit,
                    snapshot,
                },
                hints,
            )?;
        }
        review["sites"] = Value::Array(sites);
        review["truncated"] = json!(truncated);
        if let Some(at) = page.next {
            review["next_cursor"] = json!(cursor(snapshot, node, at, &fingerprint, &page.order)?);
        }
        Ok(
            json!({"section":"review","status":"ok","definition":self.symbol_fact(owners,node)?,
            "freshness":snapshot,"bounded_by":limit,"review":review,
            "message":"Additional definition checks only. The first page holds the static traversal and tests."}),
        )
    }
}
