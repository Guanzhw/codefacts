//! Bounded Python receiver review, without new graph edges.
use super::{CodeFacts, CodeNode, NodeKind, Result};
use crate::graph::store::detect_is_test_node;
use crate::indexer::{
    python_receiver::{projection::Hint, review},
    CodeParser,
};
use crate::types::Language;
use serde_json::{json, Value};

// The key includes the repository's current index generation and symbol ID.
// Revalidate each file used by a positive supplement, including on partial
// snapshots. Never cache an I/O failure, provider output or the impact result.
#[derive(Debug, Default)]
pub(super) struct Hints {
    generation: Option<i64>,
    entries: std::collections::HashMap<String, Supplement>,
}
#[derive(Debug, Default)]
struct Supplement {
    paths: Vec<String>,
    rows: Vec<Value>,
    // A full scan can still have more rows than the presentation cap.
    clipped: bool,
    incomplete: bool,
}

// Spend a second 64 KiB slot on the selected definition only when needed.
// The original upper bound (one definition plus eight caller files) stays fixed.
const SOURCE_SLOT: usize = 64 * 1024;
const TARGET_LIMIT: u64 = 2 * SOURCE_SLOT as u64;
impl CodeFacts {
    pub(super) fn python_review(
        &self,
        node: &CodeNode,
        sites: &mut Vec<Value>,
        limit: usize,
        generation: i64,
    ) -> Result<bool> {
        self.python_review_page(node, sites, limit, generation, false, true)
    }
    // Keep complete positive supplements separate. Context cannot evict
    // the default eight-site prefix or turn incomplete scans into cache hits.
    pub(super) fn python_review_page(
        &self,
        node: &CodeNode,
        sites: &mut Vec<Value>,
        limit: usize,
        generation: i64,
        extended: bool,
        complete: bool,
    ) -> Result<bool> {
        let mut hints = if extended {
            self.extended_hints.borrow_mut()
        } else {
            self.python_hints.borrow_mut()
        };
        if !complete {
            hints.entries.remove(&node.id);
        }
        if hints.generation != Some(generation) {
            hints.entries.clear();
            hints.generation = Some(generation);
        }
        if let Some(known) = hints.entries.get(&node.id) {
            for path in &known.paths {
                let valid = if path == &node.file_path {
                    self.review_source_up_to(path, TARGET_LIMIT)?
                } else {
                    self.review_source(path)?
                };
                if valid.is_none() {
                    hints.entries.remove(&node.id);
                    return Ok(true);
                }
            }
            sites.extend(known.rows.iter().take(limit).cloned());
            return Ok(known.clipped || known.rows.len() > limit);
        }
        let mut entry = Supplement::default();
        self.collect_python_sites(node, &mut entry, extended, complete)?;
        let truncated = entry.incomplete || entry.clipped || entry.rows.len() > limit;
        sites.extend(entry.rows.iter().take(limit).cloned());
        if complete && !entry.rows.is_empty() && !entry.incomplete {
            if hints.entries.len() >= 16 {
                hints.entries.clear()
            }
            hints.entries.insert(node.id.clone(), entry);
        }
        Ok(truncated)
    }

    // Merge by file, content and exact UTF-16 token. Source hints keep
    // their own confidence and cannot evict provider tokens.
    pub(super) fn supplement_override(
        &self,
        node: &CodeNode,
        sites: &mut Vec<Value>,
        review: &mut Value,
        limit: usize,
        generation: i64,
    ) -> Result<bool> {
        let mut hints = Vec::new();
        let mut clipped = self.python_review(node, &mut hints, 8, generation)?;
        hints.retain(|h| h["match_kind"] == "python_override");
        if hints.is_empty() {
            return Ok(false);
        }
        for hint in hints {
            let ev = &hint["evidence"];
            let existing = sites.iter_mut().find(|v| {
                let e = &v["evidence"];
                e["file_path"] == ev["file_path"]
                    && e["source_hash"] == ev["source_hash"]
                    && e["start_line"] == ev["start_line"]
                    && (v["call_position"] == hint["call_position"]
                        || v["start_column"].as_u64().is_some_and(|col| {
                            hint["call_position"] == format!("{}:{col}", e["start_line"])
                        }))
            });
            if let Some(site) = existing {
                if site["match_kind"] != "base_contract" {
                    continue;
                }
                // Keep the provider's location, hash and parent contract.
                for key in [
                    "caller",
                    "receiver_line",
                    "receiver_binding",
                    "test_associated",
                    "match_kind",
                ] {
                    site[key] = hint[key].clone();
                }
            } else if sites.len() < limit {
                sites.push(hint);
            } else {
                clipped = true;
                continue;
            }
            review["condition"]=json!("For python_override, verify the inherited caller runs on the selected class without an instance or dynamic replacement. No graph or test expansion.");
        }
        Ok(clipped)
    }

    fn collect_python_sites(
        &self,
        node: &CodeNode,
        entry: &mut Supplement,
        extended: bool,
        complete: bool,
    ) -> Result<()> {
        let paths = &mut entry.paths;
        let sites = &mut entry.rows;
        const CALLS: usize = 48;
        const FILES: usize = 8;
        let Some((class, method)) = node
            .qualified_name
            .as_deref()
            .and_then(|q| q.split_once('.'))
        else {
            return Ok(());
        };
        if method != node.name || method.starts_with("__") || !node.file_path.ends_with(".py") {
            return Ok(());
        }
        // Ambiguous conventional import roots or a same-named package can
        // redirect absolute imports. Decline attribution instead of guessing.
        let stem = node.file_path.trim_end_matches(".py");
        let other = stem
            .strip_prefix("src/")
            .map_or_else(|| format!("src/{stem}"), str::to_string);
        for alt in [
            format!("{other}.py"),
            format!("{stem}/__init__.py"),
            format!("{other}/__init__.py"),
        ] {
            if self.source_hash(&alt)?.is_some() {
                return Ok(());
            }
        }
        // "from package import module" may bind a different object. Only
        // follow this form for an indexed, currently empty initializer.
        let mut package = false;
        if let Some(((dir, _), (alt, _))) = stem
            .rsplit_once('/')
            .filter(|(_, f)| *f != "__init__")
            .zip(other.rsplit_once('/'))
        {
            let init = format!("{dir}/__init__.py");
            if self.source_hash(&init)?.is_some()
                && self.source_hash(&format!("{dir}.py"))?.is_none()
                && self.source_hash(&format!("{alt}/__init__.py"))?.is_none()
                && self.source_hash(&format!("{alt}.py"))?.is_none()
                && self.review_source_up_to(&init, 0)?.is_some()
            {
                package = true;
                paths.push(init);
            }
        }
        let calls = self.store.python_review_calls(node, CALLS + 1, package)?;
        if calls.is_empty() {
            return Ok(());
        }
        let Some(src) = self
            .review_source_up_to(&node.file_path, TARGET_LIMIT)?
            .and_then(|b| String::from_utf8(b).ok())
        else {
            entry.incomplete = true;
            return Ok(());
        };
        let mut remaining = FILES - usize::from(src.len() > SOURCE_SLOT);
        paths.push(node.file_path.clone());
        let parser = CodeParser::new();
        let Ok(tree) = parser.parse(&src, Language::Python) else {
            entry.incomplete = true;
            return Ok(());
        };
        if tree.root_node().has_error()
            || !review::target_valid(tree.root_node(), &src, node, class)
        {
            return Ok(());
        }
        entry.incomplete = calls.len() > CALLS;
        let calls = &calls[..calls.len().min(CALLS)];
        let ids: Vec<_> = calls.iter().map(|c| c.source.clone()).collect();
        let callers = self.store.get_nodes_by_ids(&ids)?;
        // Preserve existing review rows. An inherited call is conditional
        // on the concrete instance and cannot replace more direct evidence.
        let mut overrides = Vec::new();
        let mut constructed = Vec::new();
        let mut context = Vec::new();
        let mut additional = Vec::new();
        let cap = if extended { 20 } else { 8 };
        for (idx, group) in calls
            .chunk_by(|a, b| a.file_path == b.file_path)
            .enumerate()
        {
            if idx >= FILES {
                entry.incomplete = true;
                break;
            }
            let path = &group[0].file_path;
            if !path.ends_with(".py") {
                continue;
            }
            let mut positions = if path == &node.file_path {
                review::witnesses(tree.root_node(), &src, path, node, class, false, extended)
            } else {
                if remaining == 0 {
                    entry.incomplete = true;
                    continue;
                }
                remaining -= 1;
                let Some(text) = self
                    .review_source(path)?
                    .and_then(|b| String::from_utf8(b).ok())
                else {
                    entry.incomplete = true;
                    continue;
                };
                paths.push(path.clone());
                let Ok(parsed) = parser.parse(&text, Language::Python) else {
                    entry.incomplete = true;
                    continue;
                };
                if parsed.root_node().has_error() {
                    entry.incomplete = true;
                    continue;
                }
                review::witnesses(
                    parsed.root_node(),
                    &text,
                    path,
                    node,
                    class,
                    package,
                    extended,
                )
            };
            let mut inherited = if path == &node.file_path
                && group.iter().any(|e| {
                    e.metadata
                        .as_ref()
                        .and_then(|m| m.get("object"))
                        .is_some_and(|v| v == "self")
                }) {
                review::inherited(tree.root_node(), &src, node, class)
            } else {
                Default::default()
            };
            for call in group {
                let Some(pos) = call.metadata.as_ref().and_then(|m| m.get("call_position")) else {
                    continue;
                };
                let Some(caller) = callers.iter().find(|c| {
                    c.id == call.source
                        && c.language == Language::Python
                        && (c.kind == NodeKind::Method
                            || ((extended
                                || call
                                    .metadata
                                    .as_ref()
                                    .is_some_and(|m| m.contains_key("python_package")))
                                && c.kind == NodeKind::Function))
                        && c.file_path == *path
                }) else {
                    continue;
                };
                let projection = call
                    .metadata
                    .as_ref()
                    .and_then(|m| m.get("python_projection_hint"));
                let (witness, kind, dest) = if let Some(row) = positions.receiver.remove(pos) {
                    (row, "python_receiver", &mut *sites)
                } else if let Some(row) = inherited.remove(pos) {
                    (row, "python_override", &mut overrides)
                } else if let Some(row) = positions.constructed.remove(pos) {
                    (row, "python_constructed", &mut constructed)
                } else if let Some(row) = positions.context.remove(pos) {
                    (row, "python_constructed", &mut context)
                } else if let Some(row) = positions.local_super.remove(pos) {
                    (row, "python_receiver", &mut additional)
                } else if let Some(row) = positions.functions.remove(pos) {
                    (row, "python_constructed", &mut additional)
                } else if let Some(raw) = projection {
                    // File-local checks are insufficient here. A missing import
                    // alternative anywhere on the path can change its owner.
                    if !complete {
                        entry.incomplete = true;
                        continue;
                    }
                    let Ok(hint) = serde_json::from_str::<Hint>(raw) else {
                        continue;
                    };
                    if caller.kind != NodeKind::Method && !hint.constructed {
                        continue;
                    }
                    let mut valid = true;
                    for file in hint.paths {
                        if paths.contains(&file) {
                            continue;
                        }
                        if remaining == 0 {
                            valid = false;
                            break;
                        }
                        remaining -= 1;
                        if self.review_source(&file)?.is_none() {
                            valid = false;
                            break;
                        }
                        paths.push(file);
                    }
                    if !valid {
                        entry.incomplete = true;
                        continue;
                    }
                    (
                        (hint.line, hint.binding, caller.start_line),
                        if hint.constructed {
                            "python_constructed"
                        } else {
                            "python_receiver"
                        },
                        if hint.constructed {
                            &mut constructed
                        } else {
                            &mut additional
                        },
                    )
                } else {
                    continue;
                };
                let (line, proof, func) = witness;
                if caller.start_line != func {
                    continue;
                }
                if dest.len() >= cap {
                    entry.clipped = true;
                    continue;
                }
                let mut ev = self.edge_evidence(call)?;
                ev.confidence = "conditional".into();
                dest.push(json!({
                    "evidence": ev,
                    "call_position": pos,
                    "match_kind": kind,
                    "receiver_line": line,
                    "receiver_binding": proof,
                    "caller": {
                        "id": caller.id,
                        "name": caller.qualified_name.as_ref().unwrap_or(&caller.name),
                        "start_line": func
                    },
                    "test_associated": detect_is_test_node(caller)
                }));
            }
        }
        if sites.is_empty() {
            sites.extend(overrides);
        } else if !overrides.is_empty() {
            entry.clipped = true;
        }
        let room = cap - sites.len();
        entry.clipped |= constructed.len() + context.len() + additional.len() > room;
        sites.extend(
            constructed
                .into_iter()
                .chain(context)
                .chain(additional)
                .take(room),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lsp::LspMode, service::ImpactOptions};
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn complete_scan_with_more_than_eight_rows_is_reusable_but_remains_clipped() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let file = state.path().join("index.sqlite");
        let repo = root.path();
        let path = repo.join("use.py");
        let body = format!(
            "from service import Client\nclass Handler:\n    def run(self):\n{}",
            "        Client().ping()\n".repeat(10)
        );
        fs::write(repo.join("service.py"),"class Client:\n    def ping(self): pass\nclass Child(Client):\n    def ping(self): pass\n").unwrap();
        fs::write(&path, &body).unwrap();
        let f = CodeFacts::open_with_lsp(repo, &file, LspMode::Off).unwrap();
        let query = |limit| {
            f.impact(ImpactOptions {
                symbol: "Client.ping",
                file_path: Some("service.py"),
                limit: Some(limit),
                max_depth: Some(1),
            })
            .unwrap()
        };
        let first = query(1);
        assert_eq!(
            first["review"]["sites"].as_array().unwrap().len(),
            1,
            "{first}"
        );
        assert_eq!(first["review"]["truncated"], true);
        assert_eq!(f.python_hints.borrow().entries.len(), 1);
        let all = query(20);
        assert_eq!(all["review"]["sites"].as_array().unwrap().len(), 8);
        assert_eq!(all["review"]["truncated"], true);
        assert_eq!(first["review"]["sites"][0], all["review"]["sites"][0]);
        let before = path.metadata().unwrap().modified().unwrap();
        fs::write(&path, body.replace("Client()", "Others()")).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(before)
            .unwrap();
        // Before the second writer even announces a new generation, a
        // mismatched source hash must already prevent any cached result.
        let def = f
            .store
            .get_node(first["definition"]["id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        let mut stale = Vec::new();
        assert!(f
            .python_review(&def, &mut stale, 20, f.store.generation().unwrap())
            .unwrap());
        assert!(stale.is_empty());
        assert!(f.python_hints.borrow().entries.is_empty());
        fs::write(&path, &body).unwrap();
        assert_eq!(query(20)["review"]["sites"], all["review"]["sites"]);
        assert_eq!(f.python_hints.borrow().entries.len(), 1);
        fs::write(&path, body.replace("Client()", "Others()")).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(before)
            .unwrap();
        let second = CodeFacts::open_with_lsp(repo, &file, LspMode::Off).unwrap();
        second.refresh().unwrap();
        let after = query(20);
        assert!(
            after["review"]["sites"]
                .as_array()
                .is_none_or(|rows| rows.is_empty()),
            "{after}"
        );
        assert!(f.python_hints.borrow().entries.is_empty());
        fs::write(&path, &body).unwrap();
        for n in 0..9 {
            fs::write(
                repo.join(format!("another{n}.py")),
                body.replace("Handler", &format!("Handler{n}")),
            )
            .unwrap();
        }
        let partial = query(20);
        assert_eq!(partial["review"]["truncated"], true);
        assert!(!partial["review"]["sites"].as_array().unwrap().is_empty());
        assert!(f.python_hints.borrow().entries.is_empty());
        for n in 0..9 {
            fs::write(
                repo.join(format!("another{n}.py")),
                body.replace("Handler", &format!("Handler{n}")).replace(
                    &"        Client().ping()\n".repeat(10),
                    "        Client().ping()\n",
                ),
            )
            .unwrap();
        }
        let partial = query(20);
        assert_eq!(partial["review"]["truncated"], true);
        assert!(!partial["review"]["sites"].as_array().unwrap().is_empty());
        assert!(f.python_hints.borrow().entries.is_empty());
    }

    #[test]
    fn cached_field_copy_rechecks_the_import_factory_and_intermediate_sources() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let r = root.path();
        fs::create_dir(r.join("pkg")).unwrap();
        let files=[
            ("pkg/__init__.py","from .holder import Box\n"),
            ("pkg/holder.py","from .maker import create\nclass Box:\n    def __init__(self): self.slot=create()\n"),
            ("pkg/maker.py","from .target import State\ndef create()->State: return State()\n"),
            ("pkg/target.py","class State:\n    def ping(self): pass\n"),
            ("test_user.py","import pkg\nclass Caller:\n    def seed(self): self.x=pkg.Box().slot\n    def run(self): self.x.ping()\n"),
        ];
        for (path, text) in files {
            fs::write(r.join(path), text).unwrap();
        }
        let f = CodeFacts::open_with_lsp(r, state.path().join("index.db"), LspMode::Off).unwrap();
        let query = || {
            f.impact(ImpactOptions {
                symbol: "State.ping",
                file_path: Some("pkg/target.py"),
                limit: Some(10),
                max_depth: Some(1),
            })
            .unwrap()
        };
        for (path, text) in files {
            let first = query();
            assert_eq!(
                first["review"]["sites"][0]["receiver_line"], 3,
                "{path} {first}"
            );
            let def = f
                .store
                .get_node(first["definition"]["id"].as_str().unwrap())
                .unwrap()
                .unwrap();
            let generation = f.store.generation().unwrap();
            let file = r.join(path);
            let before = file.metadata().unwrap().modified().unwrap();
            let mut changed = text.as_bytes().to_vec();
            changed[0] = b'!';
            fs::write(&file, changed).unwrap();
            fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(before)
                .unwrap();
            let mut stale = Vec::new();
            assert!(
                f.python_review(&def, &mut stale, 10, generation).unwrap(),
                "{path}"
            );
            assert!(
                stale.is_empty() && f.python_hints.borrow().entries.is_empty(),
                "{path}"
            );
            assert!(
                f.python_review(&def, &mut stale, 10, generation).unwrap(),
                "{path}"
            );
            assert!(stale.is_empty(), "{path}");
            fs::write(file, text).unwrap();
        }
    }
}
