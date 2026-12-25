//! When no static path is available, use candidate calls only to decide
//! which tokens to ask about. Rebuild a separate, ephemeral path from
//! static calls and exact declaration matches. Never store a checked edge.
mod callees;
mod caller_routes;
mod test_paths;

use super::*;
use crate::lsp::change_review::{self, Batch, CHECKS};
use crate::types::Language;
use std::time::Duration;

use super::script_sites::{HOPS, OPTIONS, SOURCES};
const TARGETS: usize = CHECKS * 2;

// Many project options are outside the source index. Record ordinary local
// configs along the candidate files' ancestor paths, including absent names.
// This protects the lookup window, without claiming to snapshot the server's
// environment, installed dependencies or all possible config inheritance.
fn config_stamp(root: &Path, batch: &Batch) -> Option<[u8; 32]> {
    let mut dirs = std::collections::BTreeSet::new();
    for file in batch
        .targets
        .iter()
        .map(|t| &t.file_path)
        .chain(batch.calls.iter().map(|c| &c.file_path))
    {
        for p in Path::new(file).ancestors().skip(1) {
            if !p.components().all(|c| matches!(c, Component::Normal(_))) {
                return None;
            }
            if !dirs.insert(p) {
                break;
            }
            if dirs.len() > 512 {
                return None;
            }
        }
    }
    let mut digest = Sha256::new();
    let mut remaining = 2 * 1024 * 1024usize;
    let configs: &[&str] = if batch.targets.first()?.language == Language::Python {
        &["pyproject.toml", "pyrightconfig.json"]
    } else {
        &["tsconfig.json", "jsconfig.json", "package.json"]
    };
    for dir in dirs {
        let folder = root.join(dir);
        if !fs::symlink_metadata(&folder).ok()?.is_dir() {
            return None;
        }
        for &name in configs {
            let file = folder.join(name);
            match fs::symlink_metadata(&file) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    digest.update([0]);
                    continue;
                }
                Ok(m) if m.is_file() && m.len() <= remaining as u64 => (),
                _ => return None,
            }
            let mut bytes = Vec::new();
            fs::File::open(file)
                .ok()?
                .take(remaining as u64 + 1)
                .read_to_end(&mut bytes)
                .ok()?;
            remaining = remaining.checked_sub(bytes.len())?;
            digest.update([1]);
            digest.update((bytes.len() as u64).to_le_bytes());
            digest.update(&bytes);
        }
    }
    Some(digest.finalize().into())
}

fn candidate(e: &CodeEdge) -> bool {
    e.metadata
        .as_ref()
        .and_then(|m| m.get("confidence"))
        .is_some_and(|c| c == "heuristic")
}
fn hinted(e: &CodeEdge) -> bool {
    e.metadata.as_ref().is_some_and(|m| {
        ["ts_lexical", "ts_hint", "ts_this_target"]
            .iter()
            .any(|k| m.get(*k) == Some(&e.target))
    })
}

#[derive(Default)]
struct Choices {
    edges: Vec<CodeEdge>,
    limited: bool,
}

impl Choices {
    // Filter away calls that cannot belong to a path within the hop limit.
    // Distance through a candidate is a lower bound only. A match must be
    // re-established independently for each token in the final BFS.
    fn prune(&mut self, from: &HashMap<String, usize>, goal: &str, hops: usize) {
        let mut incoming = HashMap::<&str, Vec<&str>>::new();
        for e in &self.edges {
            incoming.entry(&e.target).or_default().push(&e.source);
        }
        let mut back = HashMap::from([(goal, 0)]);
        let mut q = VecDeque::from([goal]);
        while let Some(v) = q.pop_front() {
            let depth = back[v] + 1;
            for &u in incoming.get(v).into_iter().flatten() {
                if let std::collections::hash_map::Entry::Vacant(p) = back.entry(u) {
                    p.insert(depth);
                    q.push_back(u);
                }
            }
        }
        let mut order: Vec<_> = self
            .edges
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                let length = from[&e.source] + 1 + back.get(e.target.as_str())?;
                (length <= hops).then_some((length, !hinted(e), from[&e.source], i))
            })
            .collect();
        order.sort_unstable();
        self.edges = order
            .into_iter()
            .map(|(_, _, _, i)| self.edges[i].clone())
            .collect();
    }

    // Query each source token once, even if the index lists many possible
    // receivers. Never let a match for one column validate another column.
    fn batch(&mut self, store: &GraphStore) -> Result<Batch> {
        self.batch_with_limit(store, CHECKS)
    }

    fn batch_with_limit(&mut self, store: &GraphStore, window: usize) -> Result<Batch> {
        let mut calls = Vec::new();
        let mut targets = Vec::new();
        let mut tokens = HashSet::new();
        let mut ids = HashSet::new();
        for e in self.edges.iter().filter(|e| candidate(e)) {
            if !tokens.contains(&key(e)) {
                if calls.len() == window {
                    self.limited = true;
                    continue;
                }
                tokens.insert(key(e));
                calls.push(e.clone());
            }
            if ids.insert(&e.target) {
                if targets.len() == TARGETS {
                    self.limited = true;
                    continue;
                }
                if let Some(n) = store.get_node(&e.target)? {
                    targets.push(n);
                }
            }
        }
        Ok(Batch { targets, calls })
    }

    fn route(
        &self,
        start: &str,
        goal: &str,
        hops: usize,
        batch: &Batch,
        outcome: &change_review::Outcome,
        provider: &str,
    ) -> Option<HashMap<String, (String, CodeEdge)>> {
        let proof: HashSet<_> = outcome
            .matched
            .iter()
            .map(|&(t, c)| (key(&batch.calls[c]), batch.targets[t].id.as_str()))
            .collect();
        let mut out = HashMap::<&str, Vec<&CodeEdge>>::new();
        for e in &self.edges {
            if !candidate(e) || proof.contains(&(key(e), e.target.as_str())) {
                out.entry(&e.source).or_default().push(e);
            }
        }
        let mut q = VecDeque::from([(start, 0)]);
        let mut seen = HashSet::from([start]);
        let mut prev = HashMap::new();
        while let Some((here, d)) = q.pop_front() {
            if d >= hops {
                continue;
            }
            for &e in out.get(here).into_iter().flatten() {
                if !seen.insert(&e.target) {
                    continue;
                }
                let mut edge = e.clone();
                if candidate(e) {
                    let m = edge.metadata.as_mut()?;
                    m.insert("confidence".into(), "semantic".into());
                    m.insert(
                        "extractor".into(),
                        format!("{provider} textDocument/definition"),
                    );
                }
                prev.insert(e.target.clone(), (e.source.clone(), edge));
                if e.target == goal {
                    return Some(prev);
                }
                q.push_back((&e.target, d + 1));
            }
        }
        None
    }
}

type Token<'a> = (&'a str, &'a str, Option<&'a str>, u32, Option<&'a str>);
fn key(e: &CodeEdge) -> Token<'_> {
    (
        &e.source,
        &e.file_path,
        e.target_name.as_deref(),
        e.line,
        e.metadata
            .as_ref()
            .and_then(|m| m.get("call_position"))
            .map(String::as_str),
    )
}

impl CodeFacts {
    // A partial refresh can retain an earlier row for a newly unreadable
    // file. Compare the bytes with the hashes in the response as well as
    // the current index. Every call source and target is a path node.
    pub(super) fn checked_path_files_current(&self, answer: &Value) -> bool {
        let current = |evidence: &Value| {
            evidence["file_path"].as_str().is_some_and(|file|
                matches!(self.verified_source(file, 2 * 1024 * 1024), Ok(Some((_,h))) if Some(h.as_str()) == evidence["source_hash"].as_str()))
        };
        // A rejected call can also cite a third file such as a conditional
        // alias module. Check it even if no route survived.
        let reasons = &answer["path_check"]["receiver_checks"]["excluded"];
        if let Some(excluded) = reasons.as_array() {
            if excluded
                .iter()
                .any(|row| !current(&row["call"]) || !current(&row["receiver"]))
            {
                return false;
            }
        }
        answer.get("checked_path").is_none_or(|path| {
            path["path"]
                .as_array()
                .is_some_and(|nodes| nodes.iter().all(|n| current(&n["evidence"])))
        })
    }

    fn script_choices(
        &self,
        from: &CodeNode,
        to: &CodeNode,
        hops: usize,
        partial: bool,
    ) -> Result<Choices> {
        let mut choices = Choices::default();
        let mut d = HashMap::from([(from.id.clone(), 0)]);
        let mut q = VecDeque::from([from.id.clone()]);
        let mut remaining = OPTIONS;
        let mut sources = 0;
        while let Some(id) = q.pop_front() {
            if remaining == 0 || sources == SOURCES {
                choices.limited = true;
                break;
            }
            sources += 1;
            let depth = d[&id] + 1;
            let mut edges = self.store.script_call_options(
                &id,
                from.language == Language::Python,
                remaining + 1,
            )?;
            if edges.len() > remaining {
                choices.limited = true;
                edges.truncate(remaining);
            }
            remaining -= edges.len();
            edges.sort_by_key(|e| (candidate(e), !hinted(e), e.line));
            for mut e in edges {
                // A missing file cannot be dismissed as unrelated. Even a
                // same-file lexical step must be checked at its exact token.
                // Demote only in this request and never change the index.
                if partial && !candidate(&e) {
                    if !e.metadata.as_ref().is_some_and(|m| {
                        m.contains_key("call_position")
                            && m.get("ts_local_function") == Some(&e.target)
                    }) {
                        continue;
                    }
                    e.metadata
                        .get_or_insert_with(Default::default)
                        .insert("confidence".into(), "heuristic".into());
                }
                if e.target == from.id
                    || e.target == e.source
                    || (depth == hops && e.target != to.id)
                    || call_scope(&e).is_some()
                {
                    continue;
                }
                if e.target != to.id && !d.contains_key(&e.target) {
                    d.insert(e.target.clone(), depth);
                    q.push_back(e.target.clone());
                }
                choices.edges.push(e);
            }
        }
        choices.prune(&d, &to.id, hops);
        Ok(choices)
    }

    /// Both path modes use a single server session and guard the same config window.
    fn check_script_steps(
        &self,
        batch: &Batch,
    ) -> Result<Option<std::result::Result<change_review::Outcome, &'static str>>> {
        let Some(before) = config_stamp(&self.root, batch) else {
            return Ok(None);
        };
        let hashes = self.store.get_file_hashes()?;
        let result = change_review::check_paths(
            &self.root,
            &hashes,
            batch,
            Instant::now() + Duration::from_secs(6),
        );
        if config_stamp(&self.root, batch) != Some(before) {
            return Err(CodeFactsError::Mcp("Project configuration changed during path checks. Retry with the current checkout.".into()));
        }
        Ok(Some(result))
    }

    pub(super) fn checked_path(
        &self,
        owners: &RustImplProjection,
        from: &CodeNode,
        to: &CodeNode,
        limit: usize,
        result: &mut Value,
    ) -> Result<bool> {
        let script = |n: &CodeNode| {
            matches!(
                n.language,
                Language::Python
                    | Language::JavaScript
                    | Language::Jsx
                    | Language::TypeScript
                    | Language::Tsx
            ) && matches!(n.kind, NodeKind::Method | NodeKind::Function)
        };
        let python = from.language == Language::Python;
        if limit < 2
            || !script(from)
            || !script(to)
            || python != (to.language == Language::Python)
            || !self.lsp.can_check_script_tokens(from)
        {
            return Ok(false);
        }
        let provider = if python {
            "pyright"
        } else {
            "typescript-language-server"
        };
        let hops = HOPS.min(limit - 1);
        let partial = result["freshness"]["status"] == "partial";
        let mut options = self.script_choices(from, to, hops, partial)?;
        let batch = options.batch(&self.store)?;
        if batch.calls.is_empty() || batch.targets.is_empty() {
            if options.limited {
                result["path_check"] = json!({"status":"search_limited","max_hops":hops});
            }
            return Ok(false);
        }
        let Some(checked) = self.check_script_steps(&batch)? else {
            result["path_check"] = json!({"status":"project_config_unavailable"});
            return Ok(false);
        };
        result["path_check"] = json!({"provider":provider,"max_hops":hops,"call_sites":batch.calls.len(),"search_limited":options.limited});
        if partial {
            result["path_check"]["partial_index"] = json!(true);
        }
        let outcome = match checked {
            Ok(r) => r,
            Err(reason) => {
                result["path_check"]["status"] = json!(reason);
                return Ok(true);
            }
        };
        let check = &mut result["path_check"];
        check["checked"] = json!(outcome.checked);
        check["matched"] = json!(outcome.matched.len());
        outcome.describe_receivers(check);
        check["interrupted"] = json!(outcome.interrupted);
        check["omitted_files"] = json!(outcome.omitted);
        if let Some(prev) = options.route(&from.id, &to.id, hops, &batch, &outcome, provider) {
            let (nodes, rels) = self.reconstruct_path(owners, &from.id, &to.id, &prev)?;
            check["status"] = json!("found");
            result["checked_path"] =
                json!({"path":nodes,"relationships":rels,"relationship_kind":"calls"});
            result["message"] = json!(if partial {
                "Index incomplete. Each step has an exact language-server definition. Other definitions or overrides may be missing. Dispatch, execution and shortest length are unverified."
            } else {
                "No static path found. A separate path uses exact language-server definitions at call sites. Dispatch, execution and shortest length are unverified."
            });
        } else {
            check["status"] = json!("no_verified_chain");
        }
        Ok(true)
    }
}
