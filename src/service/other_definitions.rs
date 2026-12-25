//! Retain alternate definitions only at rechecked method name tokens.
//! A same-spelling receiver does not determine a runtime implementation.
use super::{check_semantic_deadline, SemanticLocationFact, SemanticSourceCache};
use crate::{indexer::CodeParser, lsp::CallReview};
use serde_json::{json, Value};
use std::{collections::HashMap, path::Path, time::Instant};
pub(super) fn offset(src: &str, (line, col): (u32, u32), name: &str) -> Option<usize> {
    let mut start = 0;
    for _ in 0..line {
        start += src.get(start..)?.find('\n')? + 1
    }
    let row = src.get(start..)?.split('\n').next()?;
    let mut used = 0u32;
    for (i, ch) in row.char_indices() {
        if used == col {
            if !row.get(i..)?.starts_with(name) {
                return None;
            }
            let id = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$');
            if row[..i].chars().last().is_some_and(id)
                || row[i + name.len()..].chars().next().is_some_and(id)
            {
                return None;
            }
            return Some(start + i);
        }
        used += ch.len_utf16() as u32;
        if used > col {
            return None;
        }
    }
    None
}
fn site(path: &str, hash: &str, (line, col): (u32, u32), width: u32) -> Value {
    json!({"file_path":path,"source_hash":hash,"line":line+1,"column":col,"end_column":col+width})
}
impl SemanticSourceCache {
    pub(super) fn other_definitions(
        &mut self,
        root: &Path,
        hashes: &HashMap<String, String>,
        review: &CallReview<'_>,
        facts: &[SemanticLocationFact],
        deadline: Instant,
    ) -> Option<Value> {
        let mut examples = vec![];
        let mut selected = Vec::new();
        let width = review.name.encode_utf16().count() as u32;
        let parser = CodeParser::new();
        let mut cache = HashMap::new();
        for a in &review.alternatives {
            if examples.len() >= review.example_limit.min(8) {
                break;
            }
            let Some(ch) = hashes.get(&a.caller) else {
                continue;
            };
            let Some(dh) = hashes.get(&a.file) else {
                continue;
            };
            self.current(root, &a.caller, ch, deadline).ok()?;
            self.current(root, &a.file, dh, deadline).ok()?;
            let files = self.retained.as_ref()?;
            let source = files.get(&a.file)?;
            let caller = files.get(&a.caller)?;
            if offset(caller, a.call, review.name).is_none() {
                continue;
            }
            let Some(start) = offset(source, a.name, review.name) else {
                continue;
            };
            if !cache.contains_key(&a.file) {
                let tree = parser
                    .parse(source, CodeParser::detect_language(&a.file)?)
                    .ok()?;
                cache.insert(&a.file, tree);
            }
            let tree = cache.get(&a.file)?;
            let Some(id) = tree
                .root_node()
                .named_descendant_for_byte_range(start, start + review.name.len())
            else {
                continue;
            };
            let Some(method) = id.parent().filter(|m| {
                m.kind() == "method_definition"
                    && m.child_by_field_name("name") == Some(id)
                    && !m.has_error()
            }) else {
                continue;
            };
            let definition = site(&a.file, dh, a.name, width);
            examples.push(json!({"call":site(&a.caller,ch,a.call,width),"definition":definition}));
            for record in facts.iter().filter(|r| r.evidence.file_path == a.file) {
                if selected.len() >= 8 {
                    break;
                }
                let line = record.evidence.start_line.checked_sub(1)?;
                let Some(at) = offset(source, (line, record.start_column), review.name) else {
                    continue;
                };
                if at <= start || at >= method.end_byte() {
                    continue;
                }
                let Some(leaf) = tree
                    .root_node()
                    .named_descendant_for_byte_range(at, at + review.name.len())
                else {
                    continue;
                };
                if std::iter::successors(Some(leaf), |n| n.parent()).find(|n| {
                    matches!(
                        n.kind(),
                        "method_definition"
                            | "function_declaration"
                            | "function_expression"
                            | "arrow_function"
                    )
                }) != Some(method)
                {
                    continue;
                }
                let mut row = site(&a.file, dh, (line, record.start_column), width);
                row["method_line"] = json!(a.name.0 + 1);
                row["method_column"] = json!(a.name.1);
                if !selected.contains(&row) {
                    selected.push(row)
                }
            }
        }
        check_semantic_deadline(deadline).ok()?;
        (!examples.is_empty()).then(||json!({"examples":examples,"not_shown":review.alternatives.len()-examples.len(),
            "calls_to_selected":selected,"note":"Provider navigation at another method. Check dispatch in source. This result does not extend the graph."}))
    }
}
