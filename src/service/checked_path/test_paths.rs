//! Opt-in test entry points for one Python definition. The provisional
//! graph plans lookups only. Rebuild reachability from exact evidence.
mod schedule;
use super::*;
use crate::indexer::CodeParser;

const FILE_BYTES: u64 = 2 * 1024 * 1024;
const TEST_FILES: usize = 96;
const MESSAGE: &str = "Named Python test_ definitions in test sources. Steps index calls from the test toward the selected definition. Call columns are zero-based UTF-16. Static edges use indexed bindings. Semantic edges require a single exact Pyright definition at the called token. Collection, dispatch, execution, coverage and completeness are unknown.";

#[derive(Default)]
struct Scan {
    options: Choices,
    tests: HashSet<String>,
}

impl Scan {
    fn collect(project: &CodeFacts, goal: &CodeNode, depth: usize, check: bool) -> Result<Self> {
        let mut scan = Self::default();
        let mut frontier = vec![goal.id.clone()];
        let mut seen = HashSet::from([goal.id.clone()]);
        let mut candidates = BTreeMap::<String, Vec<_>>::new();
        let mut left = OPTIONS;
        for level in 1..=depth {
            if frontier.is_empty() {
                break;
            }
            if left == 0 {
                scan.options.limited = true;
                break;
            }
            let batch = project.store.python_test_options(&frontier, left + 1)?;
            if batch.len() > left {
                scan.options.limited = true;
            }
            frontier.clear();
            for (edge, name, line) in batch.into_iter().take(left) {
                left -= 1;
                if edge.source == goal.id
                    || (!check && candidate(&edge))
                    || call_position(&edge).is_none()
                {
                    continue;
                }
                let test = file_impact::is_test(&edge.file_path) && name.starts_with("test_");
                if !test && level == depth {
                    continue;
                }
                if seen.insert(edge.source.clone()) {
                    if test {
                        candidates.entry(edge.file_path.clone()).or_default().push((
                            edge.source.clone(),
                            name,
                            line,
                        ));
                    } else if seen.len() <= SOURCES {
                        frontier.push(edge.source.clone());
                    } else {
                        scan.options.limited = true;
                    }
                }
                scan.options.edges.push(edge);
            }
        }
        // Names and filenames alone do not establish test scope. Require
        // an unambiguous top-level function or direct method of a Test* class.
        if candidates.len() > TEST_FILES {
            scan.options.limited = true;
        }
        for (path, entries) in candidates.into_iter().take(TEST_FILES) {
            let Some((bytes, _)) = project.verified_source(&path, FILE_BYTES)? else {
                scan.options.limited = true;
                continue;
            };
            let Some(defs) = std::str::from_utf8(&bytes).ok().and_then(test_definitions) else {
                scan.options.limited = true;
                continue;
            };
            for (id, name, line) in entries {
                if defs.contains(&(name, line)) {
                    scan.tests.insert(id);
                }
            }
        }
        Ok(scan)
    }

    fn prioritize(&mut self, goal: &CodeNode, depth: usize) {
        // Eliminate options which cannot lead from any test in this budget.
        // Keep a separate identity for each occurrence, even on the same line.
        let mut outgoing = HashMap::<&str, Vec<&str>>::new();
        for e in &self.options.edges {
            outgoing.entry(&e.source).or_default().push(&e.target);
        }
        let mut from = HashMap::new();
        let mut q = VecDeque::new();
        for t in &self.tests {
            from.insert(t.clone(), 0);
            q.push_back(t.as_str());
        }
        while let Some(id) = q.pop_front() {
            let d = from[id] + 1;
            if d > depth {
                continue;
            }
            for &v in outgoing.get(id).into_iter().flatten() {
                if !from.contains_key(v) {
                    from.insert(v.to_owned(), d);
                    q.push_back(v);
                }
            }
        }
        self.options.edges.retain(|e| from.contains_key(&e.source));
        self.options.prune(&from, &goal.id, depth);
        // A single helper call can be needed by hundreds of tests. Check
        // shared hops before leaf calls, then one occurrence per caller
        // before spending the budget on repeats. Ordering grants no credit.
        let mut visited = HashSet::new();
        let mut buckets: [Vec<CodeEdge>; 4] = Default::default();
        for e in std::mem::take(&mut self.options.edges) {
            let repeat = !visited.insert(e.source.clone());
            let group = 2 * usize::from(repeat) + usize::from(self.tests.contains(&e.source));
            buckets[group].push(e);
        }
        self.options.edges = buckets.into_iter().flatten().collect();
    }

    fn routes(
        &self,
        goal: &CodeNode,
        depth: usize,
        batch: &Batch,
        outcome: &change_review::Outcome,
    ) -> Vec<Vec<usize>> {
        let proof: HashSet<_> = outcome
            .matched
            .iter()
            .map(|&(t, c)| (key(&batch.calls[c]), batch.targets[t].id.as_str()))
            .collect();
        let mut incoming = HashMap::<&str, Vec<usize>>::new();
        for (i, e) in self.options.edges.iter().enumerate() {
            if !candidate(e) || proof.contains(&(key(e), e.target.as_str())) {
                incoming.entry(&e.target).or_default().push(i);
            }
        }
        let mut paths = Vec::new();
        let mut seen = HashSet::from([goal.id.as_str()]);
        let mut q = VecDeque::from([(goal.id.as_str(), Vec::new())]);
        while let Some((id, trail)) = q.pop_front() {
            for &i in incoming.get(id).into_iter().flatten() {
                let caller = self.options.edges[i].source.as_str();
                if !seen.insert(caller) {
                    continue;
                }
                let mut path = trail.clone();
                path.push(i);
                if self.tests.contains(caller) {
                    path.reverse();
                    paths.push(path);
                } else if path.len() < depth {
                    q.push_back((caller, path));
                }
            }
        }
        paths
    }

    fn present(&self, project: &CodeFacts, paths: &[Vec<usize>]) -> Result<Value> {
        let mut tests = Vec::new();
        let mut calls = Vec::new();
        let mut ids = HashMap::new();
        let mut names = HashSet::new();
        for &i in paths.iter().flatten() {
            let e = &self.options.edges[i];
            names.insert(e.source.clone());
            names.insert(e.target.clone());
        }
        let nodes = project
            .store
            .get_nodes_by_ids(&names.into_iter().collect::<Vec<_>>())?;
        let by_id: HashMap<_, _> = nodes.iter().map(|n| (&n.id, n)).collect();
        if paths.iter().flatten().any(|&i| {
            let e = &self.options.edges[i];
            !by_id.contains_key(&e.source) || !by_id.contains_key(&e.target)
        }) {
            return Err(CodeFactsError::Mcp(
                "Missing test path endpoint. Refresh the index.".into(),
            ));
        }
        let mut hashes = HashMap::new();
        for n in &nodes {
            if !hashes.contains_key(&n.file_path) {
                let Some(hash) = project.source_hash(&n.file_path)? else {
                    return Err(CodeFactsError::Mcp(
                        "Missing source hash for a test path".into(),
                    ));
                };
                hashes.insert(&n.file_path, hash);
            }
        }
        for route in paths {
            let first = by_id[&self.options.edges[route[0]].source];
            let mut steps = Vec::new();
            for &i in route {
                let e = &self.options.edges[i];
                let id = *ids.entry(i).or_insert_with(|| {
                    let a = by_id[&e.source];
                    let b = by_id[&e.target];
                    let id = calls.len();
                    let mut fact = json!({
                        "step":id, "caller":a.qualified_name.as_ref().unwrap_or(&a.name),
                        "caller_line":a.start_line, "call_position":call_position(e),
                        "callee_file":b.file_path, "callee_line":b.start_line,
                        "callee":b.qualified_name.as_ref().unwrap_or(&b.name),
                        "confidence":if candidate(e){"semantic"}else{"static"},
                        "evidence":{"file_path":e.file_path,"source_hash":hashes[&e.file_path],"start_line":e.line}
                    });
                    if let Some(binding) = receiver_binding(e) {
                        fact["receiver_binding"] = json!(binding);
                    }
                    calls.push(fact);
                    id
                });
                steps.push(id);
            }
            tests.push(json!({"file_path":first.file_path,"start_line":first.start_line,"name":first.qualified_name.as_ref().unwrap_or(&first.name),"steps":steps}));
        }
        let mut preview = json!({"relationships":calls});
        project.attach_path_source(&mut preview)?;
        let mut calls = preview["relationships"].take();
        if let Some(rows) = calls.as_array_mut() {
            for e in rows {
                if let Some(v) = e.as_object_mut() {
                    if let Some(Value::Object(ev)) = v.remove("evidence") {
                        v.extend(ev);
                    }
                }
            }
        }
        Ok(json!({"tests":tests,"calls":calls}))
    }
}

fn test_definitions(text: &str) -> Option<HashSet<(String, u32)>> {
    fn gather(
        body: tree_sitter::Node<'_>,
        text: &str,
        module: bool,
        out: &mut HashSet<(String, u32)>,
    ) {
        let mut cursor = body.walk();
        let mut unique = HashMap::new();
        for wrapped in body.named_children(&mut cursor) {
            let node = wrapped.child_by_field_name("definition").unwrap_or(wrapped);
            if !matches!(node.kind(), "function_definition" | "class_definition") {
                continue;
            }
            let Some(name) = node
                .child_by_field_name("name")
                .and_then(|n| text.get(n.byte_range()))
            else {
                continue;
            };
            unique
                .entry(name)
                .and_modify(|v| *v = None)
                .or_insert(Some((wrapped, node)));
        }
        for (name, pair) in unique {
            let Some((wrapper, node)) = pair else {
                continue;
            };
            if node.kind() == "function_definition" && name.starts_with("test_") {
                for def in [wrapper, node] {
                    out.insert((name.to_owned(), def.start_position().row as u32 + 1));
                }
            } else if module && node.kind() == "class_definition" && name.starts_with("Test") {
                if let Some(block) = node.child_by_field_name("body") {
                    gather(block, text, false, out);
                }
            }
        }
    }
    let tree = CodeParser::new().parse(text, Language::Python).ok()?;
    if tree.root_node().has_error() {
        return None;
    }
    let mut out = HashSet::new();
    gather(tree.root_node(), text, true, &mut out);
    Some(out)
}

impl CodeFacts {
    pub(crate) fn test_paths(
        &self,
        options: ImpactOptions<'_>,
        line: Option<u32>,
    ) -> Result<Value> {
        let depth = options.max_depth.unwrap_or(3);
        if !(1..=10).contains(&depth) {
            return Err(CodeFactsError::Mcp("max_depth must be 1 to 10".into()));
        }
        if options.limit.is_some_and(|n| !(1..=MAX_LIMIT).contains(&n)) {
            return Err(CodeFactsError::Mcp(
                "test_paths limit must be 1 to 50".into(),
            ));
        }
        let limit = options.limit.unwrap_or(DEFAULT_LIMIT);
        let freshness = self.refresh()?;
        let read = self.store.read_scope()?;
        if self.store.generation()? != freshness.generation {
            return Err(CodeFactsError::Mcp(
                "Index changed. Retry the test path query.".into(),
            ));
        }
        if freshness.status != "fresh" {
            return Ok(
                json!({"status":"partial_index","freshness":freshness,"message":"Test paths require a fresh index. Other files or competing definitions may be missing."}),
            );
        }
        let owners = &RustImplProjection::default();
        let query = DefinitionQuery {
            symbol: options.symbol,
            file_path: options.file_path,
            line,
        };
        let goal = match self.resolve_symbol_at(owners, query)? {
            SymbolResolution::NotFound => {
                return Ok(
                    json!({"status":"not_found","freshness":freshness,"symbol":options.symbol,"message":"No indexed definition matches."}),
                )
            }
            SymbolResolution::Ambiguous(matches) => {
                return Ok(
                    json!({"status":"ambiguous","freshness":freshness,"matches":matches,"message":ambiguity_hint(&matches)}),
                )
            }
            SymbolResolution::One(n, _) => n,
        };
        if let Some(file) = options.file_path {
            if self.relative_path(file)? != goal.file_path {
                return Ok(
                    json!({"status":"not_found","freshness":freshness,"symbol":options.symbol,"message":"The requested definition is not in this file."}),
                );
            }
        }
        let definition = self.symbol_fact(owners, &goal)?;
        if goal.language != Language::Python
            || !matches!(goal.kind, NodeKind::Function | NodeKind::Method)
        {
            return Ok(
                json!({"status":"unsupported","definition":definition,"freshness":freshness,"message":"test_paths supports Python methods and functions only."}),
            );
        }
        let check = self.lsp.can_check_script_tokens(&goal);
        let mut scan = Scan::collect(self, &goal, depth, check)?;
        scan.prioritize(&goal, depth);
        let batch = scan
            .options
            .batch_with_limit(&self.store, schedule::WINDOW)?;
        let mut queue = schedule::Schedule::new(&scan, &goal, &batch, depth);
        let mut outcome = change_review::Outcome::default();
        let mut reason = if check {
            "no_candidate_checks"
        } else {
            "static_only"
        };
        let mut attempted = false;
        if !batch.calls.is_empty() && !batch.targets.is_empty() {
            if let Some(before) = config_stamp(&self.root, &batch) {
                let hashes = self.store.get_file_hashes()?;
                attempted = true;
                let result = change_review::check_in_order(
                    &self.root,
                    &hashes,
                    &batch,
                    Instant::now() + Duration::from_secs(6),
                    |out| queue.next(&batch, out),
                );
                if config_stamp(&self.root, &batch) != Some(before) {
                    return Err(CodeFactsError::Mcp(
                        "Project configuration changed during test path checks. Retry.".into(),
                    ));
                }
                match result {
                    Ok(r) => {
                        reason = if r.interrupted || r.checked < queue.requested() {
                            "incomplete"
                        } else {
                            "checked"
                        };
                        outcome = r;
                    }
                    Err(why) => reason = why,
                }
            } else {
                reason = "project_config_unavailable";
            }
        }
        let requested = queue.requested();
        let limited = scan.options.limited
            || queue.next(&batch, &outcome).is_some()
            || outcome.interrupted
            || requested > outcome.checked
            || !matches!(reason, "static_only" | "no_candidate_checks" | "checked");
        let mut paths = scan.routes(&goal, depth, &batch, &outcome);
        let clipped = paths.len() > limit;
        paths.truncate(limit);
        let mut result = scan.present(self, &paths)?;
        result["reason"] = json!(reason);
        result["result_limit_reached"] = json!(clipped);
        result["truncated"] = json!(limited || clipped);
        result["search_limited"] = json!(limited);
        if !batch.calls.is_empty() {
            result["definition_checks"] = json!({
                "provider":"pyright","requested":requested,"checked":outcome.checked,
                "matched":outcome.matched.len(),"omitted_files":outcome.omitted,"budget":CHECKS
            });
        }
        let mut value = json!({
            "status":if paths.is_empty(){"no_verified_test_path"}else{"ok"},
            "definition":definition, "test_paths":result, "max_depth":depth,
            "message":MESSAGE, "freshness":freshness
        });
        if attempted {
            drop(read);
            let after = self.refresh()?;
            if after.status != "fresh" || after.generation != freshness.generation {
                return Err(CodeFactsError::Mcp(
                    "Source changed during test path checks. Retry with the current checkout."
                        .into(),
                ));
            }
        }
        // Keep the response bounded even with unusually long identifiers.
        if value.to_string().len() > 128 * 1024 {
            value["test_paths"] =
                json!({"reason":"response_budget","truncated":true,"tests":[],"calls":[]});
            value["status"] = json!("response_limited");
            value["message"]=json!("Test path response exceeds 128 KiB. Retry with a smaller limit. No coverage inferred.");
        }
        Ok(value)
    }
}
