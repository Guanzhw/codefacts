//! Current-side change review. Keep verified input, static relationships and
//! opt-in provider evidence separate; never change stored edges.
use super::*;
use crate::lsp::change_review;
use crate::types::CodeEdge;
use std::time::{Duration, Instant};
mod head;
mod parse;

pub(crate) const MAX_PATCH_BYTES: usize = 1024 * 1024;
const RANGE_LIMIT: usize = 256;

pub(in crate::service) struct Changes {
    pub head: Option<String>,
    pub files: Vec<Change>,
    pub skipped: usize,
    notes: Vec<String>,
}

pub(in crate::service) struct Change {
    pub path: String,
    added: Vec<usize>,
}

fn issue(msg: &str) -> CodeFactsError {
    CodeFactsError::Other(msg.into())
}

fn patch_files(cf: &CodeFacts, input: &str, hashes: &HashMap<String, String>) -> Result<Changes> {
    let mut files = Vec::new();
    let mut notes = Vec::new();
    for f in parse::parse(input)? {
        if f.deleted() {
            f.verify("")?;
            notes.push(format!("deleted {} (patch only)", f.path));
        } else if let Some(hash) = hashes.get(f.path) {
            let now = cf.exploration_source(f.path, Some(hash))?;
            files.push(Change {
                path: f.path.to_owned(),
                added: f.verify(&now.text)?,
            })
        } else {
            notes.push(format!("skipped {} (unindexed)", f.path))
        }
    }
    Ok(Changes {
        head: None,
        files,
        skipped: notes.len(),
        notes,
    })
}

struct Touch {
    node: CodeNode,
    first: usize,
    count: usize,
}

fn touched(nodes: Vec<CodeNode>, added: &[usize]) -> (Vec<Touch>, usize) {
    // Work in source order. An interval ending before the sweep cannot own
    // a later line. Two equally small ranges are deliberately ambiguous.
    let mut nodes: Vec<_> = nodes
        .into_iter()
        .filter(|n| {
            matches!(n.kind, NodeKind::Function | NodeKind::Method) && n.end_line >= n.start_line
        })
        .collect();
    nodes.sort_by_key(|n| (n.start_line, n.end_line));
    let mut next = 0;
    let mut active = BTreeSet::new();
    let mut assignments = BTreeMap::new();
    let mut gaps = 0;
    for &line in added {
        while next < nodes.len() && nodes[next].start_line as usize <= line {
            let n = &nodes[next];
            active.insert((n.end_line - n.start_line, n.end_line as usize, next));
            next += 1;
        }
        while active.first().is_some_and(|t| t.1 < line) {
            active.pop_first();
        }
        let Some(&(span, _, key)) = active.first() else {
            gaps += 1;
            continue;
        };
        if active
            .iter()
            .skip(1)
            .take_while(|t| t.0 == span)
            .any(|t| t.1 >= line)
        {
            gaps += 1;
            continue;
        }
        let entry = assignments.entry(key).or_insert((line, 0));
        entry.1 += 1;
    }
    (
        assignments
            .into_iter()
            .map(|(key, (first, count))| Touch {
                node: nodes[key].clone(),
                first,
                count,
            })
            .collect(),
        gaps,
    )
}

impl CodeFacts {
    pub fn explore_head(
        &self,
        prefix: Option<&str>,
        max_bytes: Option<usize>,
        check_calls: bool,
    ) -> Result<String> {
        self.change_review(None, prefix, max_bytes, check_calls)
    }
    pub fn explore_patch(
        &self,
        patch: &str,
        max_bytes: Option<usize>,
        check_calls: bool,
    ) -> Result<String> {
        self.change_review(Some(patch), None, max_bytes, check_calls)
    }
    fn change_review(
        &self,
        input: Option<&str>,
        prefix: Option<&str>,
        max: Option<usize>,
        checks: bool,
    ) -> Result<String> {
        let budget = max.unwrap_or(DEFAULT_BYTES);
        if !(MIN_BYTES..=MAX_BYTES).contains(&budget) {
            return Err(issue("max_bytes must be between 2000 and 32000"));
        }
        let fresh = self.refresh()?;
        let read = self.store.read_scope()?;
        if self.store.generation()? != fresh.generation {
            return Err(issue("index changed. Retry change review"));
        }
        let hashes = self.store.get_file_hashes()?;
        let changes = if let Some(patch) = input {
            patch_files(self, patch, &hashes)?
        } else {
            self.head_changes(prefix, &hashes, true)?
        };
        let mut s = header(&fresh, budget);
        writeln!(s,"Changes {} verified={} skipped={} (missing HEAD paths include deletions and unindexed files)",changes.head.as_deref().unwrap_or("patch"),changes.files.len(),changes.skipped).unwrap();
        let omitted = std::cell::Cell::new(0usize);
        let mut gaps = 0;
        let mut displayed = 0;
        let mut selected = Vec::new();
        let mut emit = |row: &str| -> bool {
            if s.len() + row.len() + 1 > budget.saturating_sub(280) {
                omitted.set(omitted.get() + 1);
                return false;
            }
            s.push_str(row);
            s.push('\n');
            true
        };
        for note in changes.notes {
            emit(&note);
        }
        for change in changes.files {
            let path = &change.path;
            let (ranges, missing) = touched(self.store.get_nodes_by_file(path)?, &change.added);
            gaps += missing;
            if !emit(&format!(
                "F {path} sha256={} added={}",
                hashes[path],
                change.added.len()
            )) {
                omitted.set(omitted.get() + ranges.len());
                continue;
            }
            for touch in ranges {
                let n = touch.node;
                if displayed >= RANGE_LIMIT {
                    omitted.set(omitted.get() + 1);
                    continue;
                }
                if !emit(&format!(
                    "D {}:{}-{} {} first={} lines={} id={}",
                    path,
                    n.start_line,
                    n.end_line,
                    n.qualified_name.as_ref().unwrap_or(&n.name),
                    touch.first,
                    touch.count,
                    n.id
                )) {
                    continue;
                }
                displayed += 1;
                for row in self.change_callers(&n, &hashes)? {
                    emit(&row);
                }
                if checks
                    && n.kind == NodeKind::Method
                    && !detect_is_test_node(&n)
                    && self.lsp.can_check_script_tokens(&n)
                {
                    selected.push(n)
                }
            }
        }
        let mut used = false;
        if checks {
            let deadline = Instant::now() + Duration::from_secs(6);
            let mut total = 0;
            for py in [true, false] {
                let targets: Vec<_> = selected
                    .iter()
                    .filter(|n| (n.language == Language::Python) == py)
                    .take(64)
                    .cloned()
                    .collect();
                if targets.is_empty() {
                    continue;
                }
                let lists = targets
                    .iter()
                    .map(|n| self.store.change_call_tokens(n, 24))
                    .collect::<Result<Vec<_>>>()?;
                let mut calls = vec![];
                let mut unique = HashSet::new();
                for i in 0..24 {
                    for edge in lists.iter().filter_map(|list| list.get(i)) {
                        if unique.insert((&edge.file_path, position(edge)))
                            && calls.len() < change_review::CHECKS
                        {
                            calls.push(edge.clone())
                        }
                    }
                }
                if calls.is_empty() {
                    continue;
                }
                let batch = change_review::Batch { targets, calls };
                used = true;
                match change_review::check(self.root(), &hashes, &batch, deadline) {
                    Err(msg) => {
                        emit(&format!("LSP unavailable: {msg}"));
                    }
                    Ok(o) => {
                        total += o.checked;
                        emit(&format!(
                            "LSP sample checked={} matches={} interrupted={} omitted={}",
                            o.checked,
                            o.matched.len(),
                            o.interrupted,
                            o.omitted
                        ));
                        let mut shown = HashSet::new();
                        for (t, i) in o.matched {
                            let e = &batch.calls[i];
                            if shown.iter().filter(|(k, _)| *k == t).count() < 3
                                && shown.insert((t, e.source.as_str()))
                            {
                                emit(&format!(
                                    "LSP {}:{} sha256={} -> {} (definition, dispatch unknown)",
                                    e.file_path,
                                    position(e),
                                    hashes[&e.file_path],
                                    batch.targets[t].id
                                ));
                            }
                        }
                    }
                }
            }
            if !used {
                emit("LSP no checks (disabled, unavailable or no eligible method tokens)");
            } else if total == 0 {
                emit("LSP no tokens verified");
            }
        }
        drop(read);
        if used && self.refresh()?.generation != fresh.generation {
            return Err(issue("source changed during provider checks. Retry"));
        }
        if let Some(head) = changes.head {
            self.check_head(&head, Instant::now() + Duration::from_secs(2))?
        }
        let omitted = omitted.get();
        let footer=format!("ranges={displayed} unassigned={gaps} omitted={omitted}. Current nonblank additions only. Static calls sampled. Tests denote indexed scopes. Execution, dispatch and coverage unknown.\n");
        if s.len() + footer.len() > budget {
            return Err(issue("change response cannot fit the requested budget"));
        }
        s.push_str(&footer);
        Ok(s)
    }

    fn change_callers(
        &self,
        n: &CodeNode,
        hashes: &HashMap<String, String>,
    ) -> Result<Vec<String>> {
        let mut edges = Vec::new();
        let prod = !detect_is_test_node(n);
        let test = if prod {
            self.store.first_scoped_call(&n.id, true)?
        } else {
            None
        };
        let first = test.as_ref().map(|e| e.source.clone());
        edges.extend(test);
        if prod {
            edges.extend(self.store.first_scoped_call(&n.id, false)?)
        }
        let more = self.store.static_calls_to(&n.id, 24)?;
        for distinct in [true, false] {
            for e in &more {
                if edges.len() >= 3 {
                    break;
                }
                if !edges.iter().any(|old| {
                    old.source == e.source
                        && (distinct || old.line == e.line && position(old) == position(e))
                }) {
                    edges.push(e.clone())
                }
            }
        }
        edges
            .iter()
            .map(|e| -> Result<String> {
                let mut s = format!(
                    "  <- {}:{} {} {} sha256={}",
                    e.file_path,
                    position(e),
                    if first.as_ref() == Some(&e.source) {
                        "test"
                    } else {
                        "static"
                    },
                    e.source,
                    hashes
                        .get(&e.file_path)
                        .map(String::as_str)
                        .unwrap_or("unknown")
                );
                if prod && first.is_none() {
                    if let Some(via) = self.store.first_scoped_call(&e.source, true)? {
                        write!(
                            s,
                            "\n     via test {}:{} {} sha256={}",
                            via.file_path,
                            position(&via),
                            via.source,
                            hashes
                                .get(&via.file_path)
                                .map(String::as_str)
                                .unwrap_or("unknown")
                        )
                        .unwrap();
                    }
                }
                Ok(s)
            })
            .collect::<Result<Vec<_>>>()
    }
}
fn position(e: &CodeEdge) -> String {
    e.metadata
        .as_ref()
        .and_then(|m| m.get("call_position"))
        .cloned()
        .unwrap_or_else(|| e.line.to_string())
}
