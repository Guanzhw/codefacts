//! Bounded on-demand presentation, independent of graph traversal.
use super::{CodeFacts, CodeNode, Result};
use crate::indexer::{python_receiver::context, CodeParser};
use crate::types::Language;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

const FILES: usize = 8;
const ROWS: usize = 20;
const TOTAL: u64 = 8 * 64 * 1024;
const PER_FILE: u64 = 256 * 1024;

// Divide the existing aggregate byte limit equally. A large file cannot
// displace another caller, even on a failed read. verified_source allows
// one additional byte per file solely to detect overflow.
fn file_budget(files: usize) -> u64 {
    (TOTAL / files.max(1) as u64).min(PER_FILE)
}

// Per-worktree redacted syntax only. Hash and exact wanted set are
// inputs to extraction (including selection of unclassified neighbors).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    hash: String,
    method: String,
    language: String,
    positions: BTreeSet<String>,
}
#[derive(Debug, Default)]
pub(super) struct Snippets(BTreeMap<Key, BTreeMap<String, context::Snippet>>);

fn position(site: &Value) -> Option<(&str, &str, String)> {
    let ev = &site["evidence"];
    let pos = match ev["confidence"].as_str()? {
        // Keep the two kinds of exact call tokens. A same-line reference
        // could be a different receiver on the same line.
        "semantic"
            if matches!(
                site["match_kind"].as_str(),
                Some("called_token" | "call_definition")
            ) =>
        {
            format!(
                "{}:{}",
                ev["start_line"].as_u64()?,
                site["start_column"].as_u64()?
            )
        }
        "static" => site["call_position"].as_str()?.to_owned(),
        // A grouped script hint has a declaration ID and a checked
        // token. Do not infer a receiver for other conditional evidence.
        "conditional"
            if site.get("target_id").is_some()
                && matches!(
                    site["match_kind"].as_str(),
                    Some(
                        "lexical_this"
                            | "jsdoc_parameter"
                            | "typescript_parameter"
                            | "typescript_declared_field"
                            | "typescript_readonly_field"
                            | "typescript_chain"
                            | "typescript_return"
                            | "javascript_prototype_this"
                            | "javascript_inherited_instance"
                            | "javascript_super_review"
                            | "javascript_factory_result"
                            | "decorated_private_method"
                    )
                ) =>
        {
            site["call_position"].as_str()?.to_owned()
        }
        "conditional"
            if matches!(
                site["match_kind"].as_str(),
                Some("python_receiver" | "python_constructed")
            ) =>
        {
            site["call_position"].as_str()?.to_owned()
        }
        _ => return None,
    };
    Some((ev["file_path"].as_str()?, ev["source_hash"].as_str()?, pos))
}

impl CodeFacts {
    pub(super) fn sibling_context(
        &self,
        members: &[super::SymbolFact],
        page: &Value,
        limit: usize,
        generation: i64,
        by_name: bool,
    ) -> Result<Option<Value>> {
        let Some(first) = members.iter().find(|m| m.kind == "method") else {
            return Ok(None);
        };
        let Some(node) = self.store.get_node(&first.id)? else {
            return Ok(None);
        };
        let mut targets = BTreeMap::new();
        let sites = page["direct_calls"]["sites"]
            .as_array()
            .into_iter()
            .flatten()
            .chain(
                page["conditional_calls"]["sites"]
                    .as_array()
                    .into_iter()
                    .flatten(),
            );
        for site in sites {
            if !by_name && site["evidence"]["confidence"] == "conditional" {
                continue;
            }
            let Some((path, hash, pos)) = position(site) else {
                continue;
            };
            let Some(id) = site["target_id"].as_str() else {
                continue;
            };
            if !members.iter().any(|m| {
                m.kind == "method"
                    && m.id == id
                    && m.name == first.name
                    && super::impact::same_method_language(&m.language, &first.language)
            }) {
                continue;
            }
            let label = (
                id,
                site["evidence"]["confidence"].as_str().unwrap_or("unknown"),
            );
            targets
                .entry((path, hash, pos))
                .and_modify(|owner: &mut Option<(&str, &str)>| {
                    if !owner.is_some_and(|(t, _)| t == id) {
                        *owner = None
                    }
                })
                .or_insert(Some(label));
        }
        if targets.is_empty() {
            return Ok(None);
        }
        let mut select = vec![];
        for site in page["direct_calls"]["sites"]
            .as_array()
            .into_iter()
            .flatten()
            .chain(
                page["conditional_calls"]["sites"]
                    .as_array()
                    .into_iter()
                    .flatten(),
            )
        {
            if position(site).is_some_and(|key| targets.get(&key).is_some_and(Option::is_some)) {
                select.push(site)
            }
        }
        let mut result = self.receiver_context(
            &node,
            &json!({"bounded_by":limit,"review":{"sites":select}}),
            generation,
        )?;
        if let Some(rows) = result["rows"].as_array_mut() {
            rows.retain_mut(|r| {
                let key = (
                    r["file_path"].as_str().unwrap_or(""),
                    r["source_hash"].as_str().unwrap_or(""),
                    r["position"].as_str().unwrap_or("").to_owned(),
                );
                let Some(Some((id, conf))) = targets.get(&key) else {
                    return false;
                };
                let (id, conf) = (json!(id), json!(conf));
                r["target_id"] = id;
                r["confidence"] = conf;
                true
            })
        }
        Ok(Some(result))
    }
    pub(super) fn receiver_context(
        &self,
        node: &CodeNode,
        page: &Value,
        generation: i64,
    ) -> Result<Value> {
        let direct = page["affected"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|v| {
                v["distance"] == 1
                    && v["witness"]["kind"] == "calls"
                    && v["witness"]["to"]["id"] == node.id
            })
            .map(|v| &v["witness"]);
        let sites = page["review"]["sites"].as_array().into_iter().flatten();
        let mut groups = BTreeMap::new();
        let mut unique = BTreeSet::new();
        let cap = if matches!(
            node.language,
            Language::JavaScript | Language::Jsx | Language::TypeScript | Language::Tsx
        ) {
            super::MAX_LIMIT
        } else {
            ROWS
        }
        .min(page["bounded_by"].as_u64().unwrap_or(0) as usize);
        let mut primary = BTreeSet::new();
        for (path, hash, pos) in direct.chain(sites).filter_map(position) {
            if !unique.insert((path, pos.clone())) || unique.len() > cap {
                continue;
            }
            let k = (path, hash);
            if groups.len() < FILES || groups.contains_key(&k) {
                groups.entry(k).or_insert_with(BTreeSet::new).insert(pos);
                if unique.len() <= ROWS {
                    primary.insert(k);
                }
            }
        }
        let mut rows = Vec::new();
        let parser = CodeParser::new();
        if self.store.generation()? == generation {
            // A larger script page may introduce new files. Reserve the
            // same share for each of the first twenty positions' files.
            // Only spend unused bytes on later files, charging the whole
            // share on failed reads. This also preserves the file cap.
            let share = file_budget(primary.len());
            let mut remaining = TOTAL;
            let mut entries: Vec<_> = groups.into_iter().collect();
            entries.sort_by_key(|(key, _)| !primary.contains(key));
            let count = entries.len();
            for (i, ((path, hash), wanted)) in entries.into_iter().enumerate() {
                let max_bytes = if i < primary.len() {
                    share
                } else {
                    (remaining / (count - i) as u64).min(PER_FILE)
                };
                if max_bytes == 0 {
                    break;
                }
                remaining -= max_bytes;
                if self.source_hash(path)?.as_deref() != Some(hash) {
                    continue;
                }
                let Some(src) = self
                    .review_source_up_to(path, max_bytes)?
                    .and_then(|b| String::from_utf8(b).ok())
                else {
                    continue;
                };
                remaining += max_bytes - src.len() as u64;
                // Validate the live bytes before *every* hit. No source,
                // negative result, provider reply or impact page is cached.
                let key = Key {
                    hash: hash.into(),
                    method: node.name.clone(),
                    language: path.rsplit_once('.').map_or("", |(_, ext)| ext).into(),
                    positions: wanted,
                };
                let mut cache = self.receiver_snippets.borrow_mut();
                if !cache.0.contains_key(&key) {
                    let Some(lang) = CodeParser::detect_language(path) else {
                        continue;
                    };
                    if lang != node.language
                        && !(matches!(
                            node.language,
                            Language::Tsx
                                | Language::TypeScript
                                | Language::JavaScript
                                | Language::Jsx
                        ) && matches!(
                            lang,
                            Language::Tsx
                                | Language::TypeScript
                                | Language::JavaScript
                                | Language::Jsx
                        ))
                    {
                        continue;
                    }
                    let Ok(tree) = parser.parse(&src, lang) else {
                        continue;
                    };
                    let entries = if lang == Language::Python {
                        context::extract(tree.root_node(), &src, &node.name, &key.positions)
                    } else {
                        crate::indexer::member_syntax::extract(
                            tree.root_node(),
                            &src,
                            &node.name,
                            &key.positions,
                        )
                    };
                    if entries.is_empty() {
                        continue;
                    }
                    if cache.0.len() >= 32 {
                        cache.0.clear();
                    }
                    cache.0.insert(key.clone(), entries);
                }
                let mut snippets: Vec<_> = cache.0[&key].iter().collect();
                snippets.sort_by_key(|(p, _)| {
                    p.split_once(':')
                        .map(|(a, b)| (a.parse::<usize>().ok(), b.parse::<usize>().ok()))
                });
                for (pos, snippet) in snippets {
                    let mut row = json!({"file_path":path,"source_hash":hash,"position":pos,"syntax":snippet.syntax});
                    if let Some((line, binding)) = &snippet.origin {
                        row["origin_line"] = json!(line);
                        row["origin"] = json!(binding);
                    }
                    if let Some((at, syn)) = &snippet.isinstance {
                        row["isinstance_line"] = json!(at);
                        row["isinstance_syntax"] = json!(syn)
                    }
                    if let Some(other) = &snippet.nearby {
                        row["nearby_unclassified"] = json!(other);
                    }
                    rows.push(row);
                }
            }
        }
        let omitted = unique.len() - rows.len();
        Ok(
            json!({"note":"Local syntax only. Arguments elided. Nearby calls unclassified. Verify dispatch.",
            "truncated":omitted>0,"omitted":omitted,"rows":rows}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lsp::LspMode, service::ImpactOptions};
    use std::fs;
    use tempfile::tempdir;
    #[test]
    fn receiver_files_share_one_bounded_source_budget() {
        for n in 1..=FILES {
            let share = file_budget(n);
            assert!((64 * 1024..=256 * 1024).contains(&share));
            assert!(share * n as u64 <= 512 * 1024);
        }
    }

    #[test]
    fn page_size_modes_and_live_hash_are_independent() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let body = format!(
            "from service import Client\ndef run():\n{}",
            "    Client().ping()\n".repeat(22)
        );
        let path = root.path().join("caller.py");
        fs::write(root.path().join("service.py"),"class Client:\n    def ping(self): pass\nclass Child(Client):\n    def ping(self): pass\n").unwrap();
        fs::write(&path, &body).unwrap();
        let f =
            CodeFacts::open_with_lsp(root.path(), state.path().join("index.sqlite"), LspMode::Off)
                .unwrap();
        let q = |limit, context| {
            f.impact_with_context(
                ImpactOptions {
                    symbol: "Client.ping",
                    file_path: Some("service.py"),
                    limit: Some(limit),
                    max_depth: Some(1),
                },
                context,
            )
            .unwrap()
        };
        let full = q(50, true);
        assert_eq!(
            full["receiver_context"]["rows"].as_array().unwrap().len(),
            20,
            "{full}"
        );
        assert_eq!(full["review"]["truncated"], true);
        assert_eq!(
            q(1, true)["receiver_context"]["rows"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(q(50, true)["receiver_context"], full["receiver_context"]);
        assert!(q(50, false).get("receiver_context").is_none());
        let def = f
            .store
            .get_node(full["definition"]["id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        let generation = f.store.generation().unwrap();
        assert!(!f.receiver_snippets.borrow().0.is_empty());
        let before = path.metadata().unwrap().modified().unwrap();
        fs::write(&path, body.replace("Client()", "Others()")).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(before)
            .unwrap();
        // Deliberately do not refresh. A stale caller must fail closed.
        let ctx = f.receiver_context(&def, &full, generation).unwrap();
        assert_eq!(ctx["rows"], json!([]));
        assert_eq!(ctx["omitted"], 20);
        assert_eq!(ctx["truncated"], true);
        let mut sites = Vec::new();
        assert!(f
            .python_review_page(&def, &mut sites, 50, generation, true, true)
            .unwrap());
        assert!(sites.is_empty());
        assert!(!q(50, true)["receiver_context"]
            .to_string()
            .contains("Client("));
    }
}
