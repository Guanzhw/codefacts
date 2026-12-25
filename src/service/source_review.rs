//! With no language server, show nearby source for review only.
//! Static and checked traversal never consult this view.
use super::*;
use crate::indexer::method_review::{self, Site};
use crate::types::Language;

const METHODS: usize = 768;
const MAX_FILE_BYTES: u64 = 256 * 1024;

/// One class per open repository. Retain only syntax coordinates and
/// names, neither source text nor answers to a path request. Every lookup
/// still refreshes the index and verifies the entire file independently.
#[derive(Debug)]
pub(super) struct Syntax {
    generation: i64,
    file: String,
    hash: String,
    owner: String,
    language: Language,
    sites: Vec<Site>,
}

fn choose<'a>(
    sites: &'a [Site],
    start: &CodeNode,
    end: &CodeNode,
    limit: usize,
) -> Option<Vec<&'a Site>> {
    let key = |v: &CodeNode| (v.start_line, v.start_column);
    let mut by_method: HashMap<_, Vec<_>> = HashMap::new();
    for site in sites {
        by_method.entry(site.caller).or_default().push(site);
    }
    let mut todo = VecDeque::from([(key(start), 0)]);
    let mut prev = HashMap::new();
    while let Some((id, depth)) = todo.pop_front() {
        if depth >= limit {
            continue;
        }
        for site in by_method.remove(&id).unwrap_or_default() {
            let next = site.declaration;
            if next == key(start) || prev.contains_key(&next) {
                continue;
            }
            prev.insert(next, site);
            if next == key(end) {
                let mut group = Vec::new();
                let mut current = next;
                while current != key(start) {
                    let item = prev.remove(&current)?;
                    current = item.caller;
                    group.push(item);
                }
                group.reverse();
                return Some(group);
            }
            todo.push_back((next, depth + 1));
        }
    }
    None
}

fn excerpt(source: &str, site: &Site) -> Option<Value> {
    let line = source.get(site.line_start..)?.split('\n').next()?;
    let line = line.strip_suffix('\r').unwrap_or(line);
    if line.len() > 384 || line.trim().is_empty() || line.contains(['\r', '\0']) {
        return None;
    }
    Some(json!({
        "caller":site.caller_name,"caller_line":site.caller.0,
        "call_position":site.position,"source_line":line,
        "declared_method":site.declared_name,"declaration_line":site.declaration.0
    }))
}

fn owner(node: &CodeNode) -> Option<&str> {
    let (class, method) = node.qualified_name.as_deref()?.rsplit_once('.')?;
    (node.kind == NodeKind::Method
        && method == node.name
        && class.len() <= 128
        && !class.contains('.'))
    .then_some(class)
}

impl CodeFacts {
    pub(super) fn source_review(
        &self,
        from: &CodeNode,
        to: &CodeNode,
        limit: usize,
        generation: i64,
    ) -> Result<Option<Value>> {
        if owner(to) != owner(from)
            || from.file_path != to.file_path
            || from.language != to.language
        {
            return Ok(None);
        }
        self.local_review(from, generation, |source, sites| {
            let group = choose(sites, from, to, 5.min(limit.saturating_sub(1)))?;
            group.into_iter().map(|s| excerpt(source, s)).collect()
        })
    }

    /// Keep snippets separate from evidence of identity. A proof or a server
    /// rejection cannot be replaced with a same-spelling source lead.
    pub(super) fn callee_review(
        &self,
        from: &CodeNode,
        positions: &HashSet<(&str, &str)>,
        limit: usize,
        generation: i64,
    ) -> Result<Option<Value>> {
        let mut clipped = false;
        let mut review = self.local_review(from, generation, |source, sites| {
            let key = (from.start_line, from.start_column);
            let mut rows = Vec::new();
            for s in sites.iter().filter(|s| {
                s.caller == key
                    && positions.contains(&(s.position.as_str(), s.declared_name.as_str()))
            }) {
                if rows.len() >= limit {
                    clipped = true;
                    break;
                }
                if let Some(line) = excerpt(source, s) {
                    rows.push(line);
                } else {
                    clipped = true;
                }
            }
            (!rows.is_empty()).then_some(rows)
        })?;
        if let Some(value) = &mut review {
            value["truncated"] = json!(clipped);
        }
        Ok(review)
    }

    fn local_review(
        &self,
        from: &CodeNode,
        generation: i64,
        select: impl FnOnce(&str, &[Site]) -> Option<Vec<Value>>,
    ) -> Result<Option<Value>> {
        let Some(class) = owner(from) else {
            return Ok(None);
        };
        if !matches!(
            from.language,
            Language::Python
                | Language::JavaScript
                | Language::Jsx
                | Language::TypeScript
                | Language::Tsx
        ) || self.lsp.can_check_script_tokens(from)
        {
            return Ok(None);
        }
        let path = &from.file_path;
        let Some((bytes, hash)) = self.verified_source(path, MAX_FILE_BYTES)? else {
            return Ok(None);
        };
        let Ok(source) = std::str::from_utf8(&bytes) else {
            return Ok(None);
        };
        let mut cache = self.review_syntax.borrow_mut();
        if cache.as_ref().is_none_or(|v| {
            v.generation != generation
                || v.hash != hash
                || v.file != *path
                || v.owner != class
                || v.language != from.language
        }) {
            let nodes = self.store.script_methods(path, METHODS + 1)?;
            if nodes.len() > METHODS {
                return Ok(None);
            }
            let sites =
                method_review::collect(source, from.language, class, &nodes).unwrap_or_default();
            *cache = Some(Syntax {
                generation,
                file: path.clone(),
                hash: hash.clone(),
                owner: class.into(),
                language: from.language,
                sites,
            });
        }
        let Some(lines) = cache.as_ref().and_then(|v| select(source, &v.sites)) else {
            return Ok(None);
        };
        Ok(Some(json!({
            "confidence":"conditional","extractor":"tree-sitter","receiver":if from.language==Language::Python{"self"}else{"this"},
            "owner":class,"file_path":path,"source_hash":hash,
            "note":"Source review only. Check receiver binding, overrides and writes before relying on these lines. Dispatch and execution are unverified.",
            "sites":lines
        })))
    }
}
