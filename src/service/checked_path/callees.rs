//! One caller, many possible targets. A candidate is a question for an
//! installed server. Keep answers local to the exact invocation in this reply.
use super::*;
use crate::presentation::Format;

const NOTE: &str = "Indexed function and method calls. Static bindings and exact language-server definitions are separate. Runtime dispatch and completeness are unknown. Unverified counts cover indexed possibilities only. Check the source for other calls.";

fn order(e: &CodeEdge) -> (u32, u32) {
    call_position(e)
        .and_then(|p| {
            let (row, col) = p.split_once(':')?;
            Some((row.parse().ok()?, col.parse().ok()?))
        })
        .unwrap_or((e.line, 0))
}

fn present(format: Format, mut value: Value, owners: &RustImplProjection) -> Result<Value> {
    if value.get("section").is_none() {
        value["section"] = json!("checked_callees");
    }
    let budget = if format == Format::Full {
        128 * 1024
    } else {
        16 * 1024
    };
    // Prune the original page and reproject. Never leave dangling references
    // to hidden source hashes or put an empty success in front of a caller.
    loop {
        let shown = format.present_for("expand", owners.finish(value.clone()));
        if format.text(&shown).len() <= budget {
            return Ok(shown);
        }
        value["truncated"] = json!(true);
        // Optional review never displaces a single verified row.
        if let Some(sites) = value
            .pointer_mut("/source_review/sites")
            .and_then(Value::as_array_mut)
        {
            if sites.len() > 1 {
                sites.truncate(sites.len() * 3 / 4);
                value["source_review"]["truncated"] = json!(true);
            } else if let Some(fields) = value.as_object_mut() {
                fields.remove("source_review");
            }
            continue;
        }
        if let Some(s) = value
            .pointer_mut("/unverified/sample")
            .and_then(Value::as_array_mut)
            .filter(|s| !s.is_empty())
        {
            s.clear();
            continue;
        }
        if let Some(s) = value
            .pointer_mut("/definition_checks/receiver_checks/excluded")
            .and_then(Value::as_array_mut)
            .filter(|s| s.len() > 1)
        {
            s.truncate(1);
            continue;
        }
        if let Some(rows) = value
            .get_mut("callees")
            .and_then(Value::as_array_mut)
            .filter(|s| s.len() > 1)
        {
            rows.truncate(rows.len() * 3 / 4);
            continue;
        }
        // A caller must never disappear while its row remains on screen.
        // Fall back to the ordinary selector list for exceptionally large IDs.
        if value.get("matches").is_some() && value.get("callees").is_some() {
            value = json!({"section":value["section"],"status":"ambiguous","matches":value["matches"],"freshness":value["freshness"],"truncated":true,"message":"Calls exceed this page. Copy one exact id from matches into symbol."});
            continue;
        }
        if let Some(rows) = value
            .get_mut("matches")
            .and_then(Value::as_array_mut)
            .filter(|s| s.len() > 1)
        {
            rows.truncate(rows.len() * 3 / 4);
            continue;
        }
        return Err(CodeFactsError::Mcp("Checked callees exceed the response budget. Try full format or a more specific selector.".into()));
    }
}

// Keep the full selector list. A variable can contain a callable value,
// but its declaration is not a function body in the native call graph.
fn native_body(m: &SymbolFact) -> bool {
    matches!(m.kind.as_str(), "method" | "function")
}

impl DefinitionQuery<'_> {
    pub(in crate::service) fn group_native(
        self,
        matches: &[SymbolFact],
        freshness: &Freshness,
    ) -> bool {
        freshness.status == "fresh"
            && self.file_path.is_some()
            && self.line.is_none()
            && (2..=8).contains(&matches.len())
            && matches.iter().any(native_body)
            && matches.iter().all(|m| {
                m.name == self.symbol
                    && m.language == matches[0].language
                    && m.evidence.file_path == matches[0].evidence.file_path
                    && match m.language.as_str() {
                        "go" => m.kind == "method",
                        "rust" => native_body(m) || m.kind == "variable",
                        _ => false,
                    }
            })
    }
}

impl CodeFacts {
    // A partial-to-partial refresh can keep a previously readable row.
    // Verify every reported endpoint and conditional receiver again.
    fn callee_files_current(&self, answer: &Value) -> bool {
        let mut hashes = HashMap::new();
        let mut current = |ev: &Value| {
            ev["file_path"]
                .as_str()
                .zip(ev["source_hash"].as_str())
                .is_some_and(|(file, hash)| {
                    let actual = hashes.entry(file.to_owned()).or_insert_with(|| {
                        self.verified_source(file, 2 * 1024 * 1024)
                            .ok()
                            .flatten()
                            .map(|(_, h)| h)
                    });
                    actual.as_deref() == Some(hash)
                })
        };
        if let Some(matches) = answer["matches"].as_array() {
            if matches.is_empty() || matches.iter().any(|m| !current(&m["evidence"])) {
                return false;
            }
        } else if !current(&answer["definition"]["evidence"]) {
            return false;
        }
        if let Some(reasons) = answer["definition_checks"]["receiver_checks"]["excluded"].as_array()
        {
            if reasons
                .iter()
                .any(|r| !current(&r["call"]) || !current(&r["receiver"]))
            {
                return false;
            }
        }
        answer["callees"]
            .as_array()
            .is_some_and(|a| a.iter().all(|row| current(&row["to"]["evidence"])))
    }

    // Recheck positioned Go and Rust invocations in one forward pass, including
    // duplicate targets on the same line. Missing source is never an
    // empty answer. A changed token invalidates the whole page.
    fn verify_native_positions(&self, node: &CodeNode, edges: &[CodeEdge]) -> Result<bool> {
        let Some((bytes, _)) = self.verified_source(&node.file_path, 2 * 1024 * 1024)? else {
            return Ok(false);
        };
        let Ok(source) = std::str::from_utf8(&bytes) else {
            return Ok(false);
        };
        let mut lines = source.split('\n');
        let (mut row, mut line) = (0, "");
        let mut cursor = 0;
        let mut units = 0;
        for e in edges {
            let Some((r, col)) = key(e)
                .4
                .and_then(|p| p.split_once(':'))
                .and_then(|(r, c)| Some((r.parse::<u32>().ok()?, c.parse::<usize>().ok()?)))
            else {
                return Ok(false);
            };
            if r != e.line || r < row || r == 0 {
                return Ok(false);
            }
            if r > row {
                let Some(next) = lines.nth((r - row - 1) as usize) else {
                    return Ok(false);
                };
                line = next;
                row = r;
                cursor = 0;
                units = 0;
            }
            while units < col {
                let Some(ch) = line[cursor..].chars().next() else {
                    return Ok(false);
                };
                cursor += ch.len_utf8();
                units += ch.len_utf16();
            }
            let Some(name) = e.target_name.as_deref() else {
                return Ok(false);
            };
            let ident = |ch: char| ch.is_alphanumeric() || ch == '_';
            if units != col
                || name.is_empty()
                || !line[cursor..].starts_with(name)
                || line[..cursor].chars().next_back().is_some_and(ident)
                || line[cursor + name.len()..]
                    .chars()
                    .next()
                    .is_some_and(ident)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(crate) fn checked_callees(
        &self,
        query: DefinitionQuery<'_>,
        limit: Option<usize>,
        format: Format,
    ) -> Result<Value> {
        let limit = limit.unwrap_or(DEFAULT_LIMIT);
        if !(1..=MAX_LIMIT).contains(&limit) {
            return Err(CodeFactsError::Mcp(
                "checked_callees limit must be 1 to 50".into(),
            ));
        }
        let freshness = self.refresh()?;
        let read = self.store.read_scope()?;
        if self.store.generation()? != freshness.generation {
            return Err(CodeFactsError::Mcp(
                "Index changed. Retry the checked callee query.".into(),
            ));
        }
        let owners = &RustImplProjection::default();
        let present = |format, value| present(format, value, owners);
        let partial = freshness.status != "fresh";
        // A failed file elsewhere must not hide an individually checkable
        // call. Require a current, explicit source file even to resolve
        // the caller. No static binding can survive this mode on its own.
        if partial {
            let current = match query.file_path {
                Some(path) => self
                    .verified_source(&self.relative_path(path)?, 2 * 1024 * 1024)?
                    .is_some(),
                None => false,
            };
            if !current {
                return present(
                    format,
                    json!({"status":"partial_index","freshness":freshness,"message":"Index incomplete. Provide a readable, current file_path or fix the failed files."}),
                );
            }
        }

        let node = match self.resolve_call_endpoint(owners, query, true)? {
            SymbolResolution::NotFound => {
                return present(
                    format,
                    json!({"status":"not_found","symbol":query.symbol,"freshness":freshness,"message":"No indexed definition matches."}),
                )
            }
            SymbolResolution::Ambiguous(matches) if query.group_native(&matches, &freshness) => {
                return self.native_group(
                    owners,
                    (read, freshness),
                    matches,
                    limit,
                    format,
                    "checked_callees",
                )
            }
            SymbolResolution::Ambiguous(matches) => {
                return present(
                    format,
                    json!({"status":"ambiguous","matches":matches,"freshness":freshness,"message":ambiguity_hint(&matches)}),
                )
            }
            SymbolResolution::One(n, _) => n,
        };

        self.callee_page(
            owners,
            (read, freshness),
            (node, vec![]),
            limit,
            format,
            "checked_callees",
        )
    }

    // Share the caller set, freshness, budget and verification between the
    // ordinary ambiguity preview and the explicit check. A cursor, path,
    // exact ID or line never broadens into a group.
    pub(in crate::service) fn native_group(
        &self,
        owners: &RustImplProjection,
        snapshot: (crate::graph::store::NodeReadScope<'_>, Freshness),
        group: Vec<SymbolFact>,
        limit: usize,
        format: Format,
        section: &str,
    ) -> Result<Value> {
        if self.store.generation()? != snapshot.1.generation {
            return Err(CodeFactsError::Mcp(
                "Index changed. Retry the callee query.".into(),
            ));
        }
        // Only the common path and language come from this representative.
        // Each displayed call uses the actual caller below.
        let body = group
            .iter()
            .find(|m| native_body(m))
            .ok_or_else(|| CodeFactsError::Mcp("No callable declaration in the group.".into()))?;
        let node = self.store.get_node(&body.id)?.ok_or_else(|| {
            CodeFactsError::Mcp("Missing caller definition. Refresh and retry.".into())
        })?;
        self.callee_page(owners, snapshot, (node, group), limit, format, section)
    }

    fn callee_page(
        &self,
        owners: &RustImplProjection,
        (read, freshness): (crate::graph::store::NodeReadScope<'_>, Freshness),
        (node, group): (CodeNode, Vec<SymbolFact>),
        limit: usize,
        format: Format,
        section: &str,
    ) -> Result<Value> {
        let present = |format, value| present(format, value, owners);
        let partial = freshness.status != "fresh";
        let definition = self.symbol_fact(owners, &node)?;
        if !matches!(
            node.language,
            Language::Go
                | Language::Rust
                | Language::Python
                | Language::JavaScript
                | Language::TypeScript
                | Language::Jsx
                | Language::Tsx
        ) || !matches!(node.kind, NodeKind::Function | NodeKind::Method)
        {
            return present(
                format,
                json!({"status":"unsupported","definition":definition,"freshness":freshness,"message":"checked_callees supports Go, Rust, Python and JS/TS functions and methods. Use callees for the ordinary list."}),
            );
        }
        let python = node.language == Language::Python;
        let rust = node.language == Language::Rust;
        let native = rust || node.language == Language::Go;
        if native && partial {
            return present(
                format,
                json!({"status":"partial_index","freshness":freshness,"message":"Go and Rust calls need a complete, current index. Restore the missing inputs and retry."}),
            );
        }
        let mut edges = if !group.is_empty() {
            let mut all = Vec::new();
            for caller in group.iter().filter(|m| native_body(m)) {
                all.extend(self.store.native_call_options(
                    &caller.id,
                    node.language,
                    OPTIONS + 1 - all.len(),
                )?);
                if all.len() > OPTIONS {
                    break;
                }
            }
            all
        } else if native {
            self.store
                .native_call_options(&node.id, node.language, OPTIONS + 1)?
        } else {
            self.store
                .script_call_options(&node.id, python, OPTIONS + 1)?
        };
        let limited = edges.len() > OPTIONS;
        edges.truncate(OPTIONS);
        let excluded = edges
            .iter()
            .filter(|e| call_scope(e).is_some())
            .map(key)
            .collect::<HashSet<_>>()
            .len();
        edges.retain(|e| call_scope(e).is_none());
        if partial {
            for e in &mut edges {
                e.metadata
                    .get_or_insert_with(Default::default)
                    .insert("confidence".into(), "heuristic".into());
            }
        }
        edges.sort_by_cached_key(|e| (order(e), candidate(e), !hinted(e)));
        if native && !self.verify_native_positions(&node, &edges)? {
            return Err(CodeFactsError::Mcp("Indexed call positions could not be verified against current source. Refresh and retry.".into()));
        }
        let mut options = Choices { edges, limited };
        let enabled = !native && self.lsp.can_check_script_tokens(&node);
        let batch = if native {
            Batch {
                calls: Vec::new(),
                targets: Vec::new(),
            }
        } else {
            options.batch(&self.store)?
        };
        let provider = if python {
            "pyright"
        } else {
            "typescript-language-server"
        };
        let mut checked = change_review::Outcome::default();
        let mut attempted = false;
        let reason = if native {
            "static_only"
        } else if batch.calls.is_empty() {
            "no_candidates"
        } else if !enabled {
            "disabled_or_unavailable"
        } else if batch.targets.is_empty() {
            "no_targets"
        } else {
            attempted = true;
            match self.check_script_steps(&batch)? {
                None => "project_config_unavailable",
                Some(Err(e)) => e,
                Some(Ok(r)) => {
                    checked = r;
                    if checked.interrupted {
                        // Python has additional receiver checks after the last call.
                        checked.matched.clear();
                        "interrupted"
                    } else if checked.checked < batch.calls.len() || options.limited {
                        "partial"
                    } else {
                        "checked"
                    }
                }
            }
        };
        let info = if native {
            json!({"status":"static_only","budget":0,"selected":0,"checked":0,"matched":0})
        } else {
            let mut info = json!({"status":reason,"provider":provider,"budget":CHECKS,"selected":batch.calls.len(),"checked":checked.checked,"matched":checked.matched.len(),"omitted_files":checked.omitted});
            checked.describe_receivers(&mut info);
            info
        };
        let proof: HashSet<_> = checked
            .matched
            .iter()
            .map(|&(t, c)| (key(&batch.calls[c]), batch.targets[t].id.as_str()))
            .collect();
        let mut rows = Vec::new();
        let mut unverified = 0;
        let mut unresolved = Vec::new();
        let mut total = 0;
        // A method's same-name alternatives are grouped by call position.
        // Never apply a match for one receiver to another call on the same line.
        let mut seen = HashSet::new();
        let mut verified = HashSet::new();
        for e in &options.edges {
            if candidate(e) && !proof.contains(&(key(e), e.target.as_str())) {
                continue;
            }
            if !seen.insert((key(e), e.target.as_str())) {
                continue;
            }
            verified.insert(key(e));
            total += 1;
            if rows.len() == limit {
                continue;
            }
            let target = self.store.get_node(&e.target)?.ok_or_else(|| {
                CodeFactsError::Mcp("Missing callee definition. Refresh the index.".into())
            })?;
            let mut evidence = self.edge_evidence(e)?;
            if candidate(e) {
                evidence.confidence = "semantic".into();
                evidence.extractor = format!("{provider} textDocument/definition");
            }
            let from = if group.is_empty() {
                &definition
            } else {
                group
                    .iter()
                    .find(|m| m.id == e.source)
                    .ok_or_else(|| CodeFactsError::Mcp("Unknown caller for grouped site.".into()))?
            };
            let mut row = json!({"from":from,"to":self.symbol_fact(owners,&target)?,"evidence":evidence,"kind":"calls","call_position":call_position(e)});
            if let Some(binding) = receiver_binding(e) {
                row["receiver_binding"] = json!(binding);
            }
            rows.push(row);
        }
        let mut reviewable = HashSet::new();
        for e in &options.edges {
            if verified.insert(key(e)) {
                unverified += 1;
                if !native && !enabled && !partial {
                    if let (Some(pos), Some(name)) = (key(e).4, e.target_name.as_deref()) {
                        reviewable.insert((pos, name));
                    }
                }
                if unresolved.len() < limit.min(8) {
                    let mut sample = json!({"name":e.target_name,"call_position":call_position(e),"line":e.line});
                    if !group.is_empty() {
                        sample["caller_id"] = json!(e.source);
                    }
                    unresolved.push(sample);
                }
            }
        }
        let mut preview = json!({"relationships":rows});
        self.attach_path_source(&mut preview)?;
        let rows = preview["relationships"].take();
        let limited = options.limited || info["receiver_checks"]["limited"] == true;
        let note = if rust {
            "Static Rust calls with current name tokens. Resolved methods, associated functions and unshadowed free functions, including direct module calls. Nested closures, async and const blocks are excluded. Unverified counts cover indexed positions only. Macros, build configuration, trait dispatch and execution remain unknown."
        } else if native {
            "Static Go calls with current name tokens. Build tags in receiver_binding apply. Nested functions are excluded. Unverified counts cover indexed positions only. Other calls, interface dispatch and execution remain unknown."
        } else if partial {
            "Index incomplete. Only exact language-server definition matches from the selected file are shown. Missing declarations, alternate receivers and runtime dispatch are unknown."
        } else {
            NOTE
        };
        let mut answer = json!({"status":if total==0{"no_verified_call"}else{"ok"},"freshness":freshness,"definition":definition,"callees":rows,"verified_count":total,"unverified":{"count":unverified,"sample":unresolved},"definition_checks":info,"excluded_scopes":excluded,"truncated":limited||total>limit,"search_limited":limited,"message":note});
        if !group.is_empty() {
            answer.as_object_mut().unwrap().remove("definition");
            answer["section"] = json!(section);
            answer["symbol"] = json!(group[0].name);
            answer["status"] = json!("ambiguous");
            let scope = if group.iter().all(native_body) {
                "Counts cover these matches together."
            } else {
                "Counts cover function and method bodies only. Variables remain selectable."
            };
            answer["message"] = json!(format!(
                "No caller selected. Each call identifies its own caller. {scope} {} {note}",
                ambiguity_hint(&group)
            ));
            answer["matches"] = json!(group);
        }
        if !reviewable.is_empty() {
            if let Some(review) =
                self.callee_review(&node, &reviewable, limit, freshness.generation)?
            {
                if review["truncated"] == true {
                    answer["truncated"] = json!(true);
                }
                answer["source_review"] = review;
            }
        }
        if native && !self.callee_files_current(&answer) {
            return Err(CodeFactsError::Mcp(
                "Source changed during native call checks. Retry with the current checkout.".into(),
            ));
        }
        if attempted {
            drop(read);
            let after = self.refresh()?;
            if after.status != freshness.status
                || after.generation != freshness.generation
                || partial && !self.callee_files_current(&answer)
            {
                return Err(CodeFactsError::Mcp(
                    "Source changed during callee checks. Retry with the current checkout.".into(),
                ));
            }
        }
        present(format, answer)
    }
}
