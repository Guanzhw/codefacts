//! File-only impact. This query does not add import paths to symbol reachability
//! or infer that a runner collected, executed or covered a test.
mod batch;
mod go;
mod python;
mod resolve;

use super::{
    encode_page_cursor_value, page_offset_with_snapshot, page_scope, CodeFacts, CodeFactsError,
    PageCursor, PageOffset, Result, PAGE_CURSOR_VERSION,
};
use crate::indexer::{
    module_sites,
    ts_receiver::{test_path, tracks_bindings},
    CodeParser,
};
use resolve::{safe, Manifest, Resolver};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};

const FILE_MAX: u64 = 1024 * 1024;
const FILES: usize = 2000;
const BYTES: usize = 16 * 1024 * 1024;
const LINKS: usize = 32_768;
const RESPONSE_BYTES: usize = 128 * 1024;
const MAX_TEST_FILES: usize = 250;

#[derive(Default, Serialize)]
struct Scan {
    eligible: usize,
    files: usize,
    bytes: usize,
    literal_sites: usize,
    resolved: usize,
    unresolved: usize,
    shadowed: usize,
    skipped: usize,
    syntax_skipped: usize,
    skipped_examples: Vec<String>,
    truncated: bool,
}
impl Scan {
    fn skip(&mut self, path: &str, syntax: bool) {
        self.skipped += 1;
        self.syntax_skipped += usize::from(syntax);
        if self.skipped_examples.len() < 4 && path.len() <= 256 {
            self.skipped_examples.push(path.to_owned());
        }
    }
}
#[derive(Serialize)]
struct Link {
    file_path: String,
    source_hash: String,
    line: usize,
    specifier: String,
    target: String,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    manifest: Option<Manifest>,
}
// Per repository and in memory only. Refresh, source verification, module
// resolution (including manifests), graph traversal and paging still run on
// every request. Cache only the pure syntax stage by content and grammar.
#[derive(Debug, Default)]
pub(super) struct SyntaxCache {
    entries: HashMap<(String, String), std::sync::Arc<module_sites::Syntax>>,
    bytes: usize,
}
impl SyntaxCache {
    fn get(
        &mut self,
        path: &str,
        hash: &str,
        src: &str,
    ) -> Option<std::sync::Arc<module_sites::Syntax>> {
        let key = (path.rsplit_once('.')?.1.to_owned(), hash.to_owned());
        if let Some(syntax) = self.entries.get(&key) {
            return Some(syntax.clone());
        }
        let tree = CodeParser::new()
            .parse(src, CodeParser::detect_language(path)?)
            .ok()?;
        let result = std::sync::Arc::new(module_sites::extract(tree, path, src, LINKS)?);
        let cost = result.sites.capacity() * std::mem::size_of::<module_sites::Site>()
            + result
                .sites
                .iter()
                .map(|s| s.specifier.len())
                .sum::<usize>()
            + 256;
        const SIZE: usize = 2 * 1024 * 1024;
        if cost <= SIZE {
            if self.bytes + cost > SIZE || self.entries.len() >= FILES {
                self.entries.clear();
                self.bytes = 0;
            }
            self.bytes += cost;
            self.entries.insert(key, result.clone());
        }
        Some(result)
    }
}

#[derive(Default)]
struct Graph {
    incoming: HashMap<String, Vec<Link>>,
    scan: Scan,
    snapshot: String,
}

pub(super) fn is_test(path: &str) -> bool {
    if path.ends_with(".go") {
        path.ends_with("_test.go")
    } else if path.ends_with(".py") {
        python::test(path)
    } else {
        test_path(path)
    }
}

fn implementation(path: &str) -> bool {
    safe(path)
        && (path.ends_with(".py") || path.ends_with(".go") || tracks_bindings(path))
        && !path.ends_with(".d.ts")
        && !path.ends_with(".min.js")
}

impl Graph {
    fn scan(
        project: &CodeFacts,
        hashes: &HashMap<String, String>,
        inventory: &HashSet<String>,
        changed: &HashSet<&str>,
    ) -> Result<Self> {
        let mut graph = Self::default();
        let python = changed.iter().any(|p| p.ends_with(".py"));
        let scripts = changed.iter().any(|p| tracks_bindings(p));
        let mut paths: Vec<_> = hashes
            .keys()
            .filter(|p| {
                (python && p.ends_with(".py"))
                    || (scripts
                        && tracks_bindings(p)
                        && !p.ends_with(".d.ts")
                        && !p.ends_with(".min.js"))
            })
            .collect();
        // Reserve the front of the scan for the selected files.
        paths.sort_unstable_by_key(|p| (!changed.contains(p.as_str()), p.as_str()));
        let mut syntax = project.module_syntax.borrow_mut();
        let mut resolver = Resolver::new(&project.root, inventory);
        let mut digest = Sha256::new();
        let scan = &mut graph.scan;
        scan.eligible = paths.len();
        let mut valid = HashSet::new();
        let mut parsed_files = Vec::new();
        // Even an unreadable alternative or a symlink can change which
        // paths are provable without changing the generation of stored rows.
        let mut blockers: Vec<_> = inventory
            .iter()
            .filter(|p| !hashes.contains_key(*p))
            .collect();
        blockers.sort_unstable();
        for path in blockers {
            digest.update(path.as_bytes());
            digest.update([0]);
        }
        digest.update([0]);
        for (i, path) in paths.into_iter().enumerate() {
            if i >= FILES || scan.literal_sites >= LINKS || scan.bytes >= BYTES {
                scan.truncated = true;
                break;
            }
            if !safe(path) {
                scan.skip(path, false);
                continue;
            }
            let Some((bytes, hash)) =
                project.verified_source(path, FILE_MAX.min((BYTES - scan.bytes) as u64))?
            else {
                scan.skip(path, false);
                continue;
            };
            scan.bytes += bytes.len();
            let Ok(src) = std::str::from_utf8(&bytes) else {
                scan.skip(path, false);
                continue;
            };
            let Some(parsed) = syntax.get(path, &hash, src) else {
                scan.skip(path, true);
                continue;
            };
            valid.insert(path.as_str());
            scan.files += 1;
            digest.update(path.as_bytes());
            digest.update([0]);
            digest.update(hash.as_bytes());
            let remaining = LINKS - scan.literal_sites;
            let count = parsed.sites.len() + parsed.shadowed;
            scan.truncated |= parsed.truncated || count > remaining;
            scan.literal_sites += count.min(remaining);
            scan.shadowed += parsed.shadowed.min(remaining);
            parsed_files.push((path, hash, parsed, remaining));
        }
        if !changed.is_subset(&valid) {
            return Err(CodeFactsError::Other("file_path must select a current, indexed Python or JS/TS implementation that parses cleanly (up to 1 MiB)".into()));
        }
        // Only resolve a package path after verifying each initializer.
        let modules = python.then(|| python::Modules::new(inventory));
        for (path, hash, parsed, remaining) in parsed_files {
            for site in parsed
                .sites
                .iter()
                .take(remaining.saturating_sub(parsed.shadowed))
            {
                let resolved = match modules.as_ref().filter(|_| path.ends_with(".py")) {
                    Some(py) => py.resolve(path, &site.specifier, &valid).map(|f| (f, None)),
                    None => resolver.resolve(path, &site.specifier),
                };
                let Some((target, manifest)) = resolved else {
                    continue;
                };
                graph
                    .incoming
                    .entry(target.clone())
                    .or_default()
                    .push(Link {
                        file_path: path.clone(),
                        source_hash: hash.clone(),
                        line: site.line,
                        specifier: site.specifier.to_string(),
                        kind: site.kind,
                        target,
                        manifest,
                    });
            }
        }
        // An unchecked target cannot form part of a witness.
        graph
            .incoming
            .retain(|target, _| valid.contains(target.as_str()));
        scan.resolved = graph.incoming.values().map(Vec::len).sum();
        scan.unresolved = scan.literal_sites - scan.resolved - scan.shadowed;
        scan.truncated |= resolver.truncated || scan.skipped != 0;
        resolver.snapshot(&mut digest);
        graph.snapshot = hex::encode(digest.finalize());
        Ok(graph)
    }

    fn tests<'a>(&'a self, changed: &str, depth: usize) -> Vec<Vec<&'a Link>> {
        let mut queue = VecDeque::from([(changed, 0usize)]);
        let mut parent = HashMap::new();
        let mut tests = Vec::new();
        while let Some((target, d)) = queue.pop_front() {
            if d >= depth {
                continue;
            }
            for link in self.incoming.get(target).into_iter().flatten() {
                let from = link.file_path.as_str();
                if from == changed || parent.contains_key(from) {
                    continue;
                }
                parent.insert(from, link);
                queue.push_back((from, d + 1));
                if is_test(from) {
                    let mut path = vec![link];
                    let mut to = link.target.as_str();
                    while to != changed {
                        let next = parent[to];
                        path.push(next);
                        to = &next.target;
                    }
                    tests.push(path)
                }
            }
        }
        tests.sort_unstable_by_key(|p| (p.len(), p[0].file_path.as_str()));
        tests
    }
}

// Keep every page self-contained and share identical witness tails. A byte
// cutoff stops *before* a test, never between a test and its supporting hops.
fn page(tests: &[Vec<&Link>], offset: usize, limit: usize) -> (Vec<Value>, Vec<Value>) {
    let mut files = Vec::new();
    let mut imports = Vec::new();
    let mut indices = HashMap::new();
    let mut bytes = 0;
    for path in tests.iter().skip(offset).take(limit) {
        let start = imports.len();
        let mut witness = Vec::new();
        for link in path {
            let index = indices.entry(link.file_path.as_str()).or_insert_with(|| {
                let index = imports.len();
                let mut entry = json!(link);
                entry["index"] = json!(index);
                bytes += entry.to_string().len();
                imports.push(entry);
                index
            });
            witness.push(*index);
        }
        let file = &path[0].file_path;
        let item = json!({"file_path":file,"distance":path.len(),"witness":witness});
        bytes += item.to_string().len();
        if bytes > RESPONSE_BYTES && !files.is_empty() {
            imports.truncate(start);
            break;
        }
        files.push(item);
    }
    (files, imports)
}

/// Listing is opt-in. A replay cursor points to the *start* of this
/// page in the same ordered result. A full page can be shorter due to
/// witness bytes, so subsequent full pages can still be necessary.
fn listing<'a>(
    mut result: Value,
    paths: impl Iterator<Item = &'a str>,
    offset: usize,
    size: usize,
    scope: &str,
    snapshot: &str,
) -> Result<Value> {
    let total = result["total_test_files"]
        .as_u64()
        .expect("known test count") as usize;
    let generation = result["freshness"]["generation"]
        .as_i64()
        .expect("known generation");
    let cursor = |position: usize| {
        encode_page_cursor_value(&PageCursor {
            version: PAGE_CURSOR_VERSION,
            generation,
            offset: position,
            scope: scope.to_owned(),
            semantic_snapshot: Some(snapshot.to_owned()),
        })
    };
    result["test_listing"] = json!(true);
    result["scope"]=json!("Test paths only, including helpers and type imports. Execution and coverage unknown. Empty can reflect depth, skipped or unresolved files. Omit test_listing and pass evidence_cursor as cursor for supporting paths from this page.");
    let mut bytes = result.to_string().len() + 1024;
    let mut names = Vec::new();
    for name in paths.skip(offset).take(size) {
        let item = json!(name);
        bytes += item.to_string().len() + 1;
        if bytes > RESPONSE_BYTES {
            if names.is_empty() {
                return Err(CodeFactsError::Other(
                    "Test path exceeds response budget. Narrow the selection.".into(),
                ));
            }
            break;
        }
        names.push(item);
    }
    let next = offset + names.len();
    if !names.is_empty() {
        result["evidence_cursor"] = json!(cursor(offset)?);
    }
    result["next_cursor"] = json!((next < total).then(|| cursor(next)).transpose()?);
    result["remaining_test_files"] = json!(total.saturating_sub(next));
    result["truncated"] = json!(next < total || result["scan"]["truncated"] == true);
    result["page_size_limited"] = json!(next < total && names.len() < size);
    result["test_files"] = Value::Array(names);
    if result.to_string().len() > RESPONSE_BYTES {
        return Err(CodeFactsError::Other(
            "Result exceeds response budget. Narrow the selection.".into(),
        ));
    }
    Ok(result)
}

impl CodeFacts {
    pub(crate) fn file_impact(
        &self,
        file: &str,
        max_depth: Option<usize>,
        limit: Option<usize>,
        cursor: Option<&str>,
        list_only: bool,
    ) -> Result<Value> {
        let depth = max_depth.unwrap_or(3);
        if !(1..=10).contains(&depth) {
            return Err(CodeFactsError::Other("max_depth must be 1..10".into()));
        }
        let changed = self.relative_path(file)?;
        if changed.ends_with(".go") {
            return self.batch_impact(Some(&[changed]), None, max_depth, limit, cursor, list_only);
        }
        if !implementation(&changed) {
            return Err(CodeFactsError::Other(
                "file-only impact requires an indexed Go, Python or JS/TS implementation path"
                    .into(),
            ));
        }
        let mut inventory = HashSet::new();
        let freshness = self.refresh_with_inventory(Some(&mut inventory))?;
        let _read = self.store.read_scope()?;
        if self.store.generation()? != freshness.generation {
            return Err(CodeFactsError::Other(
                "index changed during file impact, retry the query".into(),
            ));
        }
        let scope = page_scope(&[
            "file_tests",
            &freshness.repository_root,
            &changed,
            &depth.to_string(),
        ]);
        let hashes = self.store.get_file_hashes()?;
        if !hashes.contains_key(&changed) {
            return Err(CodeFactsError::Other(
                "file_path is not indexed in this repository".into(),
            ));
        }
        let mut graph = Graph::scan(
            self,
            &hashes,
            &inventory,
            &HashSet::from([changed.as_str()]),
        )?;
        graph.scan.truncated |= freshness.status == "partial";
        let offset = match page_offset_with_snapshot(
            cursor,
            0,
            freshness.generation,
            &scope,
            Some(&graph.snapshot),
        )? {
            PageOffset::Stale => {
                return Ok(
                    json!({"freshness":freshness,"status":"stale_cursor","message":"Sources or package metadata changed. Restart file impact without a cursor."}),
                )
            }
            PageOffset::Current(n) => n,
        };
        let tests = graph.tests(&changed, depth);
        let page_size = limit
            .unwrap_or(super::DEFAULT_LIMIT)
            .clamp(1, MAX_TEST_FILES);
        let mut result = json!({
            "status":"ok","freshness":freshness,
            "changed_file":{"file_path":changed,"source_hash":hashes[&changed]},
            "max_depth":depth,"total_test_files":tests.len(),"direct_test_files":tests.iter().filter(|p|p.len()==1).count(),
            "scan":graph.scan
        });
        if list_only {
            return listing(
                result,
                tests.iter().map(|p| p[0].file_path.as_str()),
                offset,
                page_size,
                &scope,
                &graph.snapshot,
            );
        }
        let (files, imports) = page(&tests, offset, page_size);
        let next = offset + files.len();
        let next_cursor = if next < tests.len() {
            Some(encode_page_cursor_value(&PageCursor {
                version: PAGE_CURSOR_VERSION,
                generation: freshness.generation,
                scope,
                offset: next,
                semantic_snapshot: Some(graph.snapshot.clone()),
            })?)
        } else {
            None
        };
        result["test_files"] = Value::Array(files);
        result["imports"] = Value::Array(imports);
        result["truncated"] = json!(next_cursor.is_some() || graph.scan.truncated);
        result["remaining_test_files"] = json!(tests.len().saturating_sub(next));
        result["page_size_limited"] = json!(next_cursor.is_some() && next - offset < page_size);
        result["next_cursor"] = json!(next_cursor);
        result["scope"] = json!(if changed.ends_with(".py") {
            "Follow witness indexes from test path to changed file. Explicit Python modules in import and from statements under the root or src with regular packages. A from-list name can be an attribute. No implicit parent edges, runtime loaders or namespace packages. Includes helpers and guarded syntax. Empty may reflect depth, unresolved imports or skipped files. Execution and coverage unknown."
        } else {
            "Follow witness indexes from test path to changed file. Indexed JS/TS relative imports, re-exports (including types) and literal require. No builds, loaders or path aliases. Test paths include helpers. An empty list may reflect depth, unresolved imports or skipped files. Execution and coverage unknown."
        });
        Ok(result)
    }
}
