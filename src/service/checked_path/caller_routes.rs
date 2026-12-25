//! A group of possible caller definitions is not a selected source.
//! Search *towards one exact, resolved destination* only. Every path in
//! the supplement has an explicit source id and its own complete proof.
use super::*;

const MAX_STARTS: usize = 32;
const MAX_ROUTES: usize = 4;
const MAX_BYTES: usize = 24 * 1024;

impl CodeFacts {
    pub(in crate::service) fn caller_routes(
        &self,
        owners: &RustImplProjection,
        from: DefinitionQuery<'_>,
        to: DefinitionQuery<'_>,
        limit: usize,
        answer: &mut Value,
    ) -> Result<bool> {
        if limit < 2
            || answer["freshness"]["status"] != "fresh"
            || from.line.is_some()
            || to.line.is_some()
            || from.file_path.is_some()
            || to.file_path.is_some()
            || !explore::simple_name(from.symbol)
            || !explore::simple_name(to.symbol)
            || from.symbol == to.symbol
        {
            return Ok(false);
        }
        let Some(group) = answer["matches"]
            .as_array()
            .filter(|m| m.len() > 1 && m.len() <= MAX_STARTS)
        else {
            return Ok(false);
        };
        if group.iter().any(|n| {
            n["name"] != from.symbol
                || !matches!(
                    n["language"].as_str(),
                    Some("python" | "javascript" | "typescript" | "tsx" | "jsx")
                )
                || !matches!(n["kind"].as_str(), Some("function" | "method" | "variable"))
        }) {
            return Ok(false);
        }
        let SymbolResolution::One(dest, _) = self.resolve_path_endpoint(owners, to)? else {
            return Ok(false);
        };
        if !matches!(dest.kind, NodeKind::Function | NodeKind::Method)
            || !matches!(
                dest.language,
                Language::Python
                    | Language::TypeScript
                    | Language::JavaScript
                    | Language::Tsx
                    | Language::Jsx
            )
            || dest.name != to.symbol
        {
            return Ok(false);
        }
        let starts = self
            .store
            .call_outline_endpoints(from.symbol, None, MAX_STARTS + 1)?;
        let python = dest.language == Language::Python;
        if starts.is_empty()
            || starts.len() > MAX_STARTS
            || starts.iter().any(|a| {
                (a.language == Language::Python) != python || !group.iter().any(|n| n["id"] == a.id)
            })
        {
            return Ok(false);
        }
        let hops = HOPS.min(limit - 1);
        let sites = script_sites::Search::scan(self, &starts, None, hops, Some(&dest.id))?;
        let mut options = Choices {
            edges: sites.edges,
            limited: sites.limited,
        };
        options.prune(&sites.dist, &dest.id, hops);
        if options.edges.is_empty() {
            if options.limited {
                answer["caller_route_check"] = json!({"status":"search_limited","max_hops":hops});
            }
            return Ok(false);
        }
        let lang = if python {
            "pyright"
        } else {
            "typescript-language-server"
        };
        let check = self.lsp.can_check_script_tokens(&dest);
        let batch = options.batch(&self.store)?;
        let mut outcome = change_review::Outcome::default();
        let mut attempted = false;
        let mut why = "static_only";
        if check && !batch.calls.is_empty() && !batch.targets.is_empty() {
            if let Some(res) = self.check_script_steps(&batch)? {
                attempted = true;
                match res {
                    Ok(r) => {
                        outcome = r;
                        why = if outcome.interrupted
                            || !outcome.conditional.is_empty()
                            || outcome.checked < batch.calls.len()
                            || outcome.omitted > 0
                        {
                            "incomplete"
                        } else {
                            "checked"
                        };
                    }
                    Err(s) => why = s,
                }
            } else {
                why = "project_config_unavailable";
            }
        }
        let mut reports = Vec::new();
        let mut bytes = 0;
        let mut clipped = false;
        for start in &starts {
            let Some(prev) = options.route(&start.id, &dest.id, hops, &batch, &outcome, lang)
            else {
                continue;
            };
            if reports.len() == MAX_ROUTES {
                clipped = true;
                break;
            }
            let (path, rels) = self.reconstruct_path(owners, &start.id, &dest.id, &prev)?;
            let mut report = json!({"path":path,"relationships":rels,"relationship_kind":"calls"});
            self.attach_path_source(&mut report)?;
            bytes += report.to_string().len();
            if bytes > MAX_BYTES {
                clipped = true;
                break;
            }
            reports.push(report);
        }
        let limited = clipped || options.limited || (why != "checked" && !batch.calls.is_empty());
        if !reports.is_empty() || limited {
            let mut info = json!({"limited":limited,"max_hops":hops});
            if !batch.calls.is_empty() {
                let mut details = json!({"status":why,"requested":batch.calls.len(),"checked":outcome.checked,"matched":outcome.matched.len(),"omitted_files":outcome.omitted});
                if attempted {
                    details["provider"] = json!(lang);
                }
                outcome.describe_receivers(&mut details);
                info["definition_checks"] = details;
            }
            if reports.is_empty() {
                info["message"] = json!(
                    "Incomplete check of alternative callers. No conclusion about reachability."
                );
                answer["caller_route_check"] = info;
            } else {
                info["routes"] = Value::Array(reports);
                info["message"]=json!("Alternative caller IDs reaching one destination. No source selected. Static and exact definition matches only. Check actual receivers, overrides and execution. Other routes may be missing.");
                answer["caller_routes"] = info;
                // The outer query rechecks freshness before exposing a route, even the static ones.
                attempted = true;
            }
        }
        Ok(attempted)
    }
}
