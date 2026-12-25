//! One ordered test-file list, with self-contained pages of source witnesses.
use super::*;
use std::collections::BTreeMap;

enum Route<'a> {
    Import(Vec<&'a Link>),
    Calls(Vec<usize>),
}
impl Route<'_> {
    fn distance(&self) -> usize {
        match self {
            Self::Import(p) => p.len(),
            Self::Calls(p) => p.len(),
        }
    }
}
type Routes<'a> = Vec<(usize, Route<'a>)>;

#[derive(Default)]
struct Table {
    files: Vec<Value>,
    imports: Vec<Value>,
    calls: Vec<Value>,
    routes: Vec<Value>,
    codes: HashMap<usize, usize>,
    links: HashMap<(String, String), usize>,
    bytes: usize,
}

impl Table {
    fn add(
        &mut self,
        file: &str,
        routes: &Routes<'_>,
        go: &go::Calls,
        hashes: &HashMap<String, String>,
    ) {
        let test = self.files.len();
        let min = routes
            .iter()
            .map(|(_, r)| r.distance())
            .min()
            .unwrap_or_default();
        let row = json!({"file_path":file,"distance":min,"source_hash":hashes[file]});
        self.bytes += row.to_string().len() + 1;
        self.files.push(row);
        for (changed, r) in routes {
            let mut row = json!({"test":test,"changed":changed,"distance":r.distance()});
            match r {
                Route::Import(path) => {
                    let mut witness = vec![];
                    for link in path {
                        let id = self
                            .links
                            .entry((link.file_path.clone(), link.target.clone()))
                            .or_insert_with(|| {
                                let i = self.imports.len();
                                let mut row = json!(link);
                                row["index"] = json!(i);
                                self.bytes += row.to_string().len() + 1;
                                self.imports.push(row);
                                i
                            });
                        witness.push(*id)
                    }
                    row["witness"] = json!(witness)
                }
                Route::Calls(path) => {
                    let first = &go.edges[path[0]];
                    row["function"] = json!(first.caller);
                    row["start_line"] = json!(first.start);
                    let mut calls = vec![];
                    for &edge in path {
                        let local = self.codes.entry(edge).or_insert_with(|| {
                            let i = self.calls.len();
                            let hop = go.row(edge, i, hashes);
                            self.bytes += hop.to_string().len() + 1;
                            self.calls.push(hop);
                            i
                        });
                        calls.push(*local);
                    }
                    row["calls"] = json!(calls)
                }
            }
            self.bytes += row.to_string().len() + 1;
            self.routes.push(row)
        }
    }
}

fn error(msg: &str) -> CodeFactsError {
    CodeFactsError::Other(msg.into())
}

impl CodeFacts {
    pub(crate) fn batch_impact(
        &self,
        files: Option<&[String]>,
        prefix: Option<&str>,
        max_depth: Option<usize>,
        limit: Option<usize>,
        cursor: Option<&str>,
        list_only: bool,
    ) -> Result<Value> {
        let depth = max_depth.unwrap_or(3);
        if !(1..=10).contains(&depth) {
            return Err(error("max_depth must be 1..10"));
        }
        if files.is_some_and(|p| p.is_empty() || p.len() > 32 || prefix.is_some()) {
            return Err(error(
                "file_paths requires 1 to 32 files without path_prefix",
            ));
        }
        let mut inventory = HashSet::new();
        let freshness = self.refresh_with_inventory(Some(&mut inventory))?;
        let _read = self.store.read_scope()?;
        if freshness.generation != self.store.generation()? {
            return Err(error("index changed during file impact. Retry"));
        }
        let hashes = self.store.get_file_hashes()?;
        let mut changed = Vec::new();
        let mut head = None;
        let mut skipped = Vec::new();
        let mut missing = 0;
        if let Some(paths) = files {
            for path in paths {
                let key = self.relative_path(path)?;
                if !implementation(&key) || !hashes.contains_key(&key) {
                    return Err(error(
                        "file_paths requires indexed Go, JS/TS or Python implementation/test files",
                    ));
                }
                changed.push(key);
            }
        } else {
            let review = self.head_changes(prefix, &hashes, false)?;
            head = review.head;
            missing = review.skipped;
            for item in review.files {
                if implementation(&item.path) {
                    changed.push(item.path)
                } else {
                    skipped.push(item.path)
                }
            }
        }
        changed.sort_unstable();
        changed.dedup();
        if changed.len() > 32 {
            return Err(error(
                "more than 32 eligible changes. Narrow path_prefix or use explicit file_paths",
            ));
        }
        let files_key = if files.is_some() {
            serde_json::to_string(&changed)?
        } else {
            "HEAD".to_string()
        };
        let scope = page_scope(&[
            "batch-tests-v1",
            &freshness.repository_root,
            &files_key,
            prefix.unwrap_or(""),
            &depth.to_string(),
        ]);
        let prod: HashSet<_> = changed
            .iter()
            .map(String::as_str)
            .filter(|p| !is_test(p) && !p.ends_with(".go"))
            .collect();
        let graph = Graph::scan(self, &hashes, &inventory, &prod)?;
        let roots: Vec<_> = changed
            .iter()
            .filter(|p| p.ends_with(".go") && !is_test(p))
            .map(String::as_str)
            .collect();
        let mut go = go::Calls::scan(self, &roots, depth, &hashes)?;
        let snapshot = page_scope(&[
            &graph.snapshot,
            head.as_deref().unwrap_or(""),
            &serde_json::to_string(&changed)?,
        ]);
        let offset = match page_offset_with_snapshot(
            cursor,
            0,
            freshness.generation,
            &scope,
            Some(&snapshot),
        )? {
            PageOffset::Stale => {
                return Ok(
                    json!({"freshness":freshness,"status":"stale_cursor","message":"Sources, HEAD or import metadata changed. Restart without a cursor."}),
                )
            }
            PageOffset::Current(k) => k,
        };
        let mut tests: BTreeMap<String, Routes<'_>> = BTreeMap::new();
        let mut all = Vec::new();
        for (i, path) in changed.iter().enumerate() {
            all.push(json!({"file_path":path,"source_hash":hashes[path]}));
            if is_test(path) {
                tests
                    .entry(path.clone())
                    .or_default()
                    .push((i, Route::Import(vec![])));
            } else if path.ends_with(".go") {
                for trace in go.paths(path, depth) {
                    tests
                        .entry(go.edges[trace[0]].file.clone())
                        .or_default()
                        .push((i, Route::Calls(trace)));
                }
            } else {
                for chain in graph.tests(path, depth) {
                    tests
                        .entry(chain[0].file_path.clone())
                        .or_default()
                        .push((i, Route::Import(chain)));
                }
            }
        }
        if let Some(commit) = &head {
            self.check_head(
                commit,
                std::time::Instant::now() + std::time::Duration::from_secs(2),
            )?
        }
        let mut ordered: Vec<_> = tests.into_iter().collect();
        ordered.sort_by_key(|(path, list)| {
            (list.iter().map(|(_, r)| r.distance()).min(), path.clone())
        });
        let total = ordered.len();
        if offset > total {
            return Err(error("cursor outside test list"));
        }
        let size = limit
            .unwrap_or(super::super::DEFAULT_LIMIT)
            .clamp(1, MAX_TEST_FILES);
        let incomplete = graph.scan.truncated || freshness.status == "partial" || go.scan.truncated;
        let mut result = json!({"status":"ok","freshness":freshness,"max_depth":depth,"scan":graph.scan,
             "changed_files":all,"total_test_files":total});
        result["scan"]["truncated"] = json!(incomplete);
        if !roots.is_empty() {
            result["scan"]["go"] = json!(go.scan)
        }
        if head.is_some() {
            result["head"] = json!(head);
            result["skipped_changes"] = json!(skipped);
            result["notice"]=json!(format!("{missing} HEAD paths without indexed entries, including deletions. Use Git to inspect them."));
        }
        if list_only {
            return listing(
                result,
                ordered.iter().map(|(p, _)| p.as_str()),
                offset,
                size,
                &scope,
                &snapshot,
            );
        }
        result["scope"]=json!("Follow each route from test to change via imports (including helpers and type imports) or static Go calls. Empty witness = changed test. Check build tags, unresolved files and limits. Execution and coverage unknown.");
        let mut page = Table {
            bytes: result.to_string().len() + 1536,
            ..Table::default()
        };
        for (file, routes) in ordered.iter().skip(offset).take(size) {
            let saved = (page.routes.len(), page.imports.len(), page.calls.len());
            page.add(file, routes, &go, &hashes);
            if page.bytes > RESPONSE_BYTES {
                page.files.pop();
                page.routes.truncate(saved.0);
                page.imports.truncate(saved.1);
                page.calls.truncate(saved.2);
                if page.files.is_empty() {
                    return Err(error("test witnesses exceed the response budget. Reduce depth or split changed files"));
                }
                break;
            }
        }
        let next = offset + page.files.len();
        let resume = (next < total)
            .then(|| {
                encode_page_cursor_value(&PageCursor {
                    version: PAGE_CURSOR_VERSION,
                    generation: freshness.generation,
                    scope,
                    offset: next,
                    semantic_snapshot: Some(snapshot),
                })
            })
            .transpose()?;
        result["next_cursor"] = json!(resume);
        result["truncated"] = json!(next < total || incomplete);
        result["remaining_test_files"] = json!(total - next);
        result["page_size_limited"] = json!(next < total && page.files.len() < size);
        result["test_files"] = Value::Array(page.files);
        result["routes"] = Value::Array(page.routes);
        result["imports"] = Value::Array(page.imports);
        result["calls"] = Value::Array(page.calls);
        if result.to_string().len() > RESPONSE_BYTES {
            return Err(error(
                "file impact exceeds response budget. Narrow the selection",
            ));
        }
        Ok(result)
    }
}
