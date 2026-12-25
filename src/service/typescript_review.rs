//! Bounded fallback for typed parameters and ES prototype hints. Never put these into
//! affected, tests, candidate selection, or confirmed traversal.
use super::{CodeFacts, CodeNode, Result};
use crate::indexer::ts_receiver::typed::{Hint, Origin};
use crate::types::CodeEdge;
use serde_json::{json, Value};
use std::collections::HashMap;

const FILE_MAX: u64 = 256 * 1024;
const MAX_FILES: usize = 32;
const MAX_BYTES: u64 = 1024 * 1024;
const MAX_SITES: usize = 50;

impl CodeFacts {
    fn lexical_row(edge: &CodeEdge, hash: String, pos: &str) -> Value {
        let mut evidence = Self::edge_evidence_with_source_hash(edge, Some(hash));
        evidence.confidence = "conditional".into();
        let mut row = json!({"evidence":evidence,"call_position":pos,"match_kind":"lexical_this"});
        if let Some(line) = edge
            .metadata
            .as_ref()
            .and_then(|m| m.get("ts_class_expression"))
            .and_then(|s| s.parse::<u32>().ok())
        {
            row["receiver_line"] = json!(line);
            row["receiver_binding"] = json!("this inside the same class expression");
        }
        if edge
            .metadata
            .as_ref()
            .and_then(|m| m.get("receiver_hint"))
            .is_some_and(|v| v == "decorated_private_method")
        {
            row["match_kind"] = json!("decorated_private_method");
            row["receiver_binding"] = json!("Private name in this class. Verify the decorator before relying on the method body.");
        }
        if let Some(line) = edge
            .metadata
            .as_ref()
            .and_then(|m| m.get("jsdoc_parameter"))
            .and_then(|s| s.parse::<u32>().ok())
        {
            row["match_kind"] = json!("jsdoc_parameter");
            row["receiver_line"] = json!(line);
            row["receiver_binding"] = json!("JSDoc @param names this class");
        }
        row
    }

    // Share the same source and row limits across all ambiguous matches.
    // Neither these hints nor their relative order chooses a declaration.
    pub(super) fn ambiguous_conditions(
        &self,
        ids: &[String],
        limit: usize,
        generation: i64,
        checked_empty: Option<Vec<CodeEdge>>,
    ) -> Result<Option<Value>> {
        let mut targets = self.store.get_nodes_by_ids(ids)?;
        targets.sort_by(|a, b| {
            (&a.file_path, a.start_line, a.start_column).cmp(&(
                &b.file_path,
                b.start_line,
                b.start_column,
            ))
        });
        let Some(anchor) = targets.first() else {
            return Ok(None);
        };
        if targets.len() != ids.len()
            || targets.iter().any(|n| {
                n.kind != NodeKind::Method
                    || n.language != anchor.language
                    || n.name != anchor.name
                    || (checked_empty.is_some() && n.file_path != anchor.file_path)
            })
        {
            return Ok(None);
        }
        let checked = checked_empty.is_some();
        let edges = if let Some(edges) = checked_empty {
            // These were checked by file and UTF-16 position in one
            // definition session. Never replace a skipped or different
            // result with a fresh search by spelling.
            edges
        } else {
            let mut groups = Vec::new();
            for node in &targets {
                let mut rows = self.store.lexical_method_calls(node, limit + 1, 0)?;
                if rows.len() <= limit {
                    rows.extend(
                        self.store
                            .hinted_method_calls(node, limit + 1 - rows.len(), 0)?,
                    );
                }
                groups.push(rows.into_iter());
            }
            let mut edges = Vec::new();
            while edges.len() <= limit {
                let len = edges.len();
                for group in &mut groups {
                    if let Some(edge) = group.next() {
                        edges.push(edge);
                        if edges.len() > limit {
                            break;
                        }
                    }
                }
                if len == edges.len() {
                    break;
                }
            }
            edges
        };
        let anchors = edges
            .iter()
            .take(limit)
            .map(|e| e.target.clone())
            .collect::<Vec<_>>();
        let mut sites = Vec::new();
        let (truncated, _) =
            self.receiver_hint_sites(&targets, &mut sites, limit, generation, Some(edges), 0)?;
        if sites.is_empty() {
            return Ok(None);
        }
        for (site, id) in sites.iter_mut().zip(anchors) {
            site["target_id"] = json!(id);
        }
        let note = if checked {
            "Each conditional receiver hint had an empty definition at this exact token. Check the annotation, imports and actual receiver. No selection, traversal or test inference."
        } else {
            "Only conditional receiver hints. Check each target_id in matches and verify the runtime receiver. Pass one ID to impact for details. No selection, traversal or test inference."
        };
        Ok(Some(
            json!({"sites":sites,"limit":limit,"truncated":truncated,"note":note}),
        ))
    }

    fn receiver_hint_sites(
        &self,
        targets: &[CodeNode],
        sites: &mut Vec<Value>,
        limit: usize,
        generation: i64,
        checked_empty: Option<Vec<CodeEdge>>,
        offset: usize,
    ) -> Result<(bool, Option<usize>)> {
        let Some(node) = targets.first() else {
            return Ok((false, None));
        };
        let slots = (limit - sites.len()).min(MAX_SITES);
        let edges = match checked_empty {
            Some(edges) => edges,
            None => self.store.hinted_method_calls(node, slots + 1, offset)?,
        };
        if edges.is_empty() {
            return Ok((false, None));
        }
        let mut checked = HashMap::<String, String>::new();
        let mut remaining = MAX_BYTES;
        let mut verify = |file: &str| -> Result<Option<String>> {
            if let Some(hash) = checked.get(file) {
                return Ok(Some(hash.clone()));
            }
            if checked.len() >= MAX_FILES || remaining == 0 {
                return Ok(None);
            }
            let Some((bytes, hash)) = self.verified_source(file, remaining.min(FILE_MAX))? else {
                return Ok(None);
            };
            remaining -= bytes.len() as u64;
            checked.insert(file.to_owned(), hash.clone());
            Ok(Some(hash))
        };
        // A hint can name a different declaration from the anchor.
        // Check every candidate file in the same bounded source budget,
        // even for a group with only one emitted token.
        for target in targets {
            if verify(&target.file_path)?.is_none() {
                return Ok((true, None));
            }
        }
        let start = sites.len();
        let mut truncated = edges.len() > slots;
        for edge in edges.into_iter().take(slots) {
            let Some(node) = targets.iter().find(|n| n.id == edge.target) else {
                truncated = true;
                break;
            };
            let Some(meta) = edge.metadata.as_ref() else {
                truncated = true;
                break;
            };
            let Some(pos) = meta.get("call_position") else {
                truncated = true;
                break;
            };
            let Some(hash) = verify(&edge.file_path)? else {
                truncated = true;
                break;
            };
            if meta.get("ts_lexical") == Some(&edge.target) && edge.file_path == node.file_path {
                sites.push(Self::lexical_row(&edge, hash, pos));
                continue;
            }
            let Some(raw) = meta.get("ts_hint") else {
                truncated = true;
                break;
            };
            let hint: Hint = serde_json::from_str(raw)?;
            let mut evidence = Self::edge_evidence_with_source_hash(&edge, Some(hash));
            evidence.confidence = "conditional".into();
            let mut row = json!({"evidence":evidence,"call_position":pos,"receiver_line":hint.line,
                  "receiver_binding":hint.binding,"match_kind":"typescript_parameter"});
            if node.language == crate::types::Language::JavaScript {
                row["match_kind"] = match hint.origin {
                    Origin::Factory => json!("javascript_factory_result"),
                    Origin::SuperHelper => json!("javascript_super_review"),
                    Origin::Inherited => json!("javascript_inherited_instance"),
                    Origin::Prototype => json!("javascript_prototype_this"),
                    Origin::Annotation | Origin::Return | Origin::Chain(_) => {
                        truncated = true;
                        break;
                    }
                };
            } else if let Some((file, line)) = hint.field {
                let Some(hash) = verify(&file)? else {
                    truncated = true;
                    break;
                };
                let (kind, anchor) = if matches!(hint.origin, Origin::Return) {
                    ("typescript_return", "return_evidence")
                } else if let Some(at) = hint.assigned {
                    row["assignment_line"] = json!(at);
                    ("typescript_declared_field", "field_evidence")
                } else {
                    ("typescript_readonly_field", "field_evidence")
                };
                row["match_kind"] = json!(kind);
                row[anchor] = json!({"file_path":file,"start_line":line,"end_line":line,
                    "source_hash":hash,"extractor":"tree-sitter","confidence":"conditional"});
            }
            if let Origin::Chain(via) = hint.origin {
                row["match_kind"] = json!("typescript_chain");
                row["via"] = json!(via);
            }
            sites.push(row);
        }
        if self.store.generation()? != generation {
            sites.truncate(start);
            return Ok((true, None));
        }
        let consumed = sites.len() - start;
        // A verification budget can cut a page early. Resume at the
        // unconsumed item, but never issue an identical stalled cursor.
        let more = (truncated && (consumed > 0 || slots == 0)).then_some(offset + consumed);
        Ok((truncated, more))
    }
}

use super::{
    encode_page_cursor_value, page_offset_with_snapshot, page_scope, Freshness, PageCursor,
    PageOffset, RustImplProjection, PAGE_CURSOR_VERSION,
};
use crate::error::CodeFactsError;
use crate::types::NodeKind;

// Lexical sites and imported/type-bound hints have independent stable SQL
// orders. The low bit selects the stream and the high bits count consumed
// candidates in that stream. Advance by rows consumed, never by page size.
#[derive(Clone, Copy, Default)]
enum Position {
    #[default]
    First,
    Lexical(usize),
    Typed(usize),
}
impl Position {
    fn decode(n: usize) -> Result<Self> {
        if n > i32::MAX as usize {
            return Err(CodeFactsError::Other("invalid review cursor offset".into()));
        }
        Ok(if n & 1 == 1 {
            Self::Typed(n >> 1)
        } else {
            Self::Lexical(n >> 1)
        })
    }
    fn offset(self) -> usize {
        match self {
            Self::First => 0,
            Self::Typed(i) => i * 2 + 1,
            Self::Lexical(i) => i * 2,
        }
    }
}

fn review_scope(snapshot: &Freshness, node: &CodeNode) -> String {
    page_scope(&["impact/conditional/v1", &snapshot.repository_root, &node.id])
}

pub(super) struct ReceiverPage<'a> {
    pub(super) review: &'a mut Value,
    pub(super) sites: &'a mut Vec<Value>,
    pub(super) truncated: &'a mut bool,
    pub(super) limit: usize,
    pub(super) snapshot: &'a Freshness,
}

impl CodeFacts {
    pub(super) fn more_review(
        &self,
        owners: &RustImplProjection,
        node: &CodeNode,
        snapshot: &Freshness,
        limit: usize,
        cursor: &str,
    ) -> Result<Value> {
        if node.kind != NodeKind::Method
            || !matches!(
                node.language,
                crate::types::Language::TypeScript
                    | crate::types::Language::Tsx
                    | crate::types::Language::JavaScript
            )
        {
            return Err(CodeFactsError::Other(
                "cursor does not belong to this request".into(),
            ));
        }
        let decoded = super::decode_page_cursor(cursor)?;
        if decoded.scope == super::impact::semantic_pages::scope(snapshot, node) {
            return self.more_definitions(owners, node, snapshot, limit, decoded);
        }
        let scope = review_scope(snapshot, node);
        let fingerprint = self.store.review_snapshot()?;
        let offset = page_offset_with_snapshot(
            Some(cursor),
            0,
            snapshot.generation,
            &scope,
            Some(&fingerprint),
        )?;
        let start = match offset {
            PageOffset::Current(at)
                if snapshot.status == "fresh"
                    && self.store.generation()? == snapshot.generation =>
            {
                Position::decode(at)?
            }
            _ => {
                return Ok(
                    json!({"status":"stale_cursor","freshness":snapshot,"message":"The indexed sources changed. Restart impact without a cursor."}),
                )
            }
        };
        let mut review = json!({});
        let mut sites = Vec::new();
        let mut truncated = false;
        self.conditional_sites(
            node,
            ReceiverPage {
                review: &mut review,
                sites: &mut sites,
                truncated: &mut truncated,
                limit,
                snapshot,
            },
            Vec::new(),
            start,
            Some(fingerprint),
        )?;
        review["sites"] = Value::Array(sites);
        review["truncated"] = json!(truncated);
        if review.get("note").is_none() {
            review["note"]=json!("No further verified sites on this page. If truncated, check source availability and restart impact.");
        }
        Ok(
            json!({"section":"review","status":"ok","definition":self.symbol_fact(owners,node)?,
            "freshness":snapshot,"bounded_by":limit,"review":review,
            "message":"Additional conditional sites only. The first page holds the static traversal and tests. Check the actual receiver."}),
        )
    }

    pub(super) fn initial_conditions(
        &self,
        node: &CodeNode,
        page: ReceiverPage<'_>,
        partial_hints: Vec<CodeEdge>,
    ) -> Result<()> {
        self.conditional_sites(node, page, partial_hints, Position::First, None)
    }
    fn conditional_sites(
        &self,
        node: &CodeNode,
        page: ReceiverPage<'_>,
        partial_hints: Vec<CodeEdge>,
        start_at: Position,
        snapshot_id: Option<String>,
    ) -> Result<()> {
        let ReceiverPage {
            review,
            sites,
            truncated,
            limit,
            snapshot,
        } = page;
        let mut next = None;
        // Source-local syntax does not depend on unreadable siblings.
        // Require the declaration and every site to share a verified
        // source file. Never use an incomplete tree for imported hints.
        let partial = snapshot.status == "partial";
        let before_lexical = sites.len();
        let remaining = limit - before_lexical;
        let provider_ok = review["semantic"]["status"] == "ok";
        let (lex_offset, typed_offset) = match start_at {
            Position::First => (0, 0),
            Position::Lexical(i) => (i, 0),
            Position::Typed(i) => (0, i),
        };
        let hints = if provider_ok || matches!(start_at, Position::Typed(_)) {
            Vec::new()
        } else {
            self.store
                .lexical_method_calls(node, remaining + 1, lex_offset)?
        };
        let verified = if hints.is_empty() {
            None
        } else {
            self.verified_source(&node.file_path, 256 * 1024)?
        };
        if let Some((_, hash)) = verified {
            if hints.len() > remaining {
                *truncated = true;
                let after = lex_offset + remaining;
                if after != 0 {
                    next = Some(Position::Lexical(after));
                } else {
                    next = Some(Position::First);
                }
            }
            let start = sites.len();
            for edge in hints.iter().take(remaining) {
                let Some(pos) = edge.metadata.as_ref().and_then(|m| m.get("call_position")) else {
                    continue;
                };
                sites.push(Self::lexical_row(edge, hash.clone(), pos));
            }
            if self.store.generation()? != snapshot.generation {
                sites.truncate(start);
                *truncated = true;
            }
            if sites.len() > start {
                if sites[start..]
                    .iter()
                    .any(|r| r["match_kind"] == "decorated_private_method")
                {
                    review["condition"]=json!("The private name belongs to this class. A decorator can wrap or replace the implementation. No graph or test expansion.");
                    review["note"] =
                        json!("Check the decorator and the actual call site. Coverage is unknown.");
                } else if sites[start..]
                    .iter()
                    .any(|r| r["match_kind"] == "jsdoc_parameter")
                {
                    review["condition"]=json!("Calls inside this class on this or a parameter documented with its name. Check the actual argument, overrides and property writes. No graph or test expansion.");
                    review["note"]=json!("receiver_line locates the JSDoc @param tag. Documentation can be stale. lexical_this denotes syntax only. Coverage is unknown.");
                } else {
                    review["condition"]=json!("These this.method() tokens are inside the selected class. Check overrides, decorators, computed writes and the runtime receiver. No graph or test expansion.");
                    review["note"]=json!("lexical_this identifies source syntax only. Static sites are additional confirmed calls. Coverage is unknown.");
                }
            }
        }
        if !hints.is_empty() && sites.len() == before_lexical && remaining > 0 {
            *truncated = true;
            return Ok(());
        }
        let javascript = node.language == crate::types::Language::JavaScript;
        let mixed = provider_ok && !partial_hints.is_empty();
        if next.is_none() && !partial && (!provider_ok || mixed) {
            let before = sites.len();
            let (cut, more) = self.receiver_hint_sites(
                std::slice::from_ref(node),
                sites,
                limit,
                snapshot.generation,
                mixed.then_some(partial_hints),
                typed_offset,
            )?;
            *truncated |= cut;
            if let Some(after) = more {
                next = Some(Position::Typed(after));
            }
            if sites.len() > before {
                if javascript
                    && sites[before..]
                        .iter()
                        .any(|v| v["match_kind"] == "javascript_super_review")
                {
                    review["condition"]=json!("Check any helper handoff, unresolved parent, module loading and prototype writes before assuming dispatch. No graph or test expansion.");
                    review["note"]=json!("For javascript_super_review, receiver_line locates the extends clause. receiver_binding shows each resolved hop and any helper, exposed constructor argument or unresolved parent boundary. Dispatch and coverage are unknown.");
                } else if javascript
                    && sites[before..]
                        .iter()
                        .any(|v| v["match_kind"] == "javascript_inherited_instance")
                {
                    review["condition"]=json!("Check module loading, overrides and later writes before assuming dispatch. No graph or test expansion.");
                    review["note"]=json!("For javascript_inherited_instance, receiver_line locates the instance. receiver_binding traces its class, extends clause and require. Runtime dispatch and coverage are unknown.");
                } else if javascript
                    && sites[before..]
                        .iter()
                        .any(|v| v["match_kind"] == "javascript_factory_result")
                {
                    review["condition"]=json!("A local const receives a factory result. Check module loading, mocks, overrides and later writes before assuming dispatch. No graph or test expansion.");
                    review["note"]=json!("For javascript_factory_result, receiver_line points to the local binding. receiver_binding traces require and the direct return. Runtime dispatch and coverage are unknown.");
                } else if javascript {
                    review["condition"] = json!("A function assigned to an imported class prototype contains this.method(). Verify module loading, the actual receiver and any replacement or override. No graph or test expansion.");
                    review["note"] = json!("For javascript_prototype_this, receiver_line locates the function assignment. The binding traces its import and prototype alias. lexical_this and jsdoc_parameter remain conditional. Coverage is unknown.");
                } else if sites[before..]
                    .iter()
                    .any(|v| v["match_kind"] == "typescript_chain")
                {
                    review["condition"]=json!("Check the actual receiver, writes and overrides at each conditional step. No graph or test expansion.");
                    review["note"]=json!("For typescript_chain, receiver_line anchors the caller type or class. Each via step gives the caller token and a return annotation in the target file. The method can return this directly or through the listed private helper. Dispatch and coverage are unknown.");
                } else if sites[before..]
                    .iter()
                    .any(|v| v["match_kind"] == "typescript_return")
                {
                    review["condition"]=json!("TypeScript annotations permit other implementations. Verify module resolution, runtime results, arguments, writes and overrides. No graph or test expansion.");
                    let semantic = if mixed {
                        "Semantic tokens returned one definition. Conditional tokens returned none. "
                    } else {
                        ""
                    };
                    review["note"]=json!(format!("{semantic}For typescript_return, receiver_line is the caller import and return_evidence locates the return annotation. receiver_binding traces declarations. Runtime dispatch and coverage are unknown."));
                } else {
                    review["condition"]=json!("TypeScript uses structural typing. An annotated parameter or field can hold a different implementation. Check module resolution, actual arguments, writes and overrides. No graph or test expansion.");
                    review["note"] = if mixed {
                        json!("Each semantic token returned one definition. Conditional rows had an empty definition reply at that exact token. receiver_line and receiver_binding locate its annotation and declarations. Dispatch and coverage are unknown.")
                    } else {
                        json!("receiver_line locates the type annotation. receiver_binding traces declarations and named imports. lexical_this denotes syntax only. Runtime dispatch and coverage are unknown.")
                    };
                }
            }
        }

        if let Some(next) = next.filter(|_| !partial && !provider_ok) {
            if self.store.generation()? != snapshot.generation {
                return Ok(());
            }
            let fingerprint = match snapshot_id {
                Some(hash) => hash,
                None => self.store.review_snapshot()?,
            };
            let cursor = PageCursor {
                version: PAGE_CURSOR_VERSION,
                generation: snapshot.generation,
                scope: review_scope(snapshot, node),
                offset: next.offset(),
                semantic_snapshot: Some(fingerprint),
            };
            review["next_cursor"] = json!(encode_page_cursor_value(&cursor)?);
            if review.get("condition").is_none() {
                review["condition"] = json!(
                    "More unverified receiver sites are available. No graph or test expansion."
                );
                review["note"]=json!("Continue impact with review.next_cursor as cursor. Static and semantic sites are not repeated.");
            }
        }
        Ok(())
    }
}
