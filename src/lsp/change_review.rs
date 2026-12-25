//! Check a bounded set of invocation tokens in one short-lived script server.
//! Nothing here persists an edge or promotes a reference to an invocation.
mod python_dispatch;
use super::*;
use crate::types::CodeEdge;

pub(crate) const CHECKS: usize = 64;

pub(crate) struct Batch {
    pub targets: Vec<CodeNode>,
    pub calls: Vec<CodeEdge>,
}

#[derive(Default)]
pub(crate) struct Outcome {
    pub checked: usize,
    pub omitted: usize,
    pub matched: Vec<(usize, usize)>,
    pub interrupted: bool,
    receiver_checks: usize,
    receiver_limited: bool,
    pub(crate) conditional: Vec<Value>,
}

impl Outcome {
    pub(crate) fn describe_receivers(&self, info: &mut Value) {
        if self.receiver_checks != 0 || self.receiver_limited {
            let mut checks =
                json!({"checked":self.receiver_checks,"limited":self.receiver_limited});
            if !self.conditional.is_empty() {
                checks["excluded"] = json!(self.conditional);
                checks["note"]=json!("The receiver type or base class is declared in a conditional block. These calls cannot establish a path. Check which branch runs.");
            }
            info["receiver_checks"] = checks;
        }
    }
}

fn token(call: &CodeEdge, source: &str) -> Option<(u32, u32)> {
    let name = call.target_name.as_deref()?;
    let (line, column) = call_review::call_position(call, name)?;
    let row = source.split('\n').nth(line as usize)?;
    let start = row
        .char_indices()
        .scan(0u32, |col, (i, ch)| {
            let old = *col;
            *col += ch.len_utf16() as u32;
            Some((old, i))
        })
        .find(|(col, _)| *col == column)?
        .1;
    row[start..].starts_with(name).then_some((line, column))
}

type Location<'a> = (&'a str, u32, u32, u32);

fn targets_in<'a>(
    doc: &'a LspDocument,
    batch: &Batch,
    by_position: &mut HashMap<Location<'a>, Option<usize>>,
) {
    let mut nodes = batch
        .targets
        .iter()
        .enumerate()
        .filter(|(_, n)| n.file_path == doc.relative)
        .peekable();
    if nodes.peek().is_none() {
        return;
    }
    let Ok(tree) = CodeParser::new().parse(&doc.source, doc.language) else {
        return;
    };
    let Ok(query) = CodeParser::cached_query(doc.language) else {
        return;
    };
    let lines: Vec<_> = doc.source.split('\n').collect();
    for (i, node) in nodes {
        let Some(p) = definition_in_tree(&doc.source, node, &tree, &lines, &query) else {
            continue;
        };
        if p.non_call {
            continue;
        }
        let width = node.name.encode_utf16().count() as u32;
        for pos in [Some(p.name), p.function].into_iter().flatten() {
            by_position
                .entry((
                    doc.uri.as_str(),
                    pos.line,
                    pos.character,
                    pos.character + width,
                ))
                .and_modify(|v| {
                    if *v != Some(i) {
                        *v = None
                    }
                })
                .or_insert(Some(i));
        }
    }
}

pub(crate) fn check(
    root: &Path,
    hashes: &HashMap<String, String>,
    batch: &Batch,
    deadline: Instant,
) -> Result<Outcome, &'static str> {
    let mut order = 0..batch.calls.len();
    check_in_order(root, hashes, batch, deadline, |_| order.next())
}

/// The caller can prioritize later tokens using earlier definition responses.
/// Failure, ambiguity and budget exhaustion never add a positive match.
pub(crate) fn check_in_order(
    root: &Path,
    hashes: &HashMap<String, String>,
    batch: &Batch,
    deadline: Instant,
    next: impl FnMut(&Outcome) -> Option<usize>,
) -> Result<Outcome, &'static str> {
    check_order(root, hashes, batch, deadline, false, next)
}

pub(crate) fn check_paths(
    root: &Path,
    hashes: &HashMap<String, String>,
    batch: &Batch,
    deadline: Instant,
) -> Result<Outcome, &'static str> {
    let mut order = 0..batch.calls.len();
    check_order(root, hashes, batch, deadline, true, |_| order.next())
}

fn check_order(
    root: &Path,
    hashes: &HashMap<String, String>,
    batch: &Batch,
    deadline: Instant,
    path: bool,
    mut next: impl FnMut(&Outcome) -> Option<usize>,
) -> Result<Outcome, &'static str> {
    let first = batch.targets.first().ok_or("no target")?;
    let provider = provider_for(first.language).ok_or("unsupported")?;
    let paths = batch
        .targets
        .iter()
        .map(|n| &n.file_path)
        .chain(batch.calls.iter().map(|e| &e.file_path));
    let mut seen = HashSet::new();
    let priority: Vec<_> = paths.filter(|p| seen.insert(*p)).cloned().collect();
    let (docs, workspace) =
        workspace_documents(root, first, provider, hashes, &priority, None, deadline)
            .map_err(|_| "workspace unavailable")?;
    let mut targets = HashMap::new();
    let mut by_path = HashMap::new();
    for doc in &docs {
        if Instant::now() >= deadline {
            return Err("timeout");
        }
        // The indexed position counts LF lines. A lone CR can move the LSP
        // token to another row. Skip the document rather than guess.
        if doc
            .source
            .as_bytes()
            .windows(2)
            .any(|w| w[0] == b'\r' && w[1] != b'\n')
        {
            continue;
        }
        by_path.insert(&doc.relative, doc);
        targets_in(doc, batch, &mut targets);
    }
    if targets.is_empty() {
        return Err("no exact declarations");
    }
    let root_uri = path_to_file_uri(root).map_err(|_| "workspace unavailable")?;
    let mut client = LspClient::start(provider, &root_uri, deadline).map_err(|_| "unavailable")?;
    let result = (|| {
        let (initialized, _) = open_workspace(&mut client, provider, &root_uri, &docs, true)
            .map_err(|_| "no definition session")?;
        let mut out = Outcome {
            omitted: workspace.omitted_files,
            ..Outcome::default()
        };
        for _ in 0..CHECKS {
            let Some(i) = next(&out) else {
                break;
            };
            let Some(call) = batch.calls.get(i) else {
                break;
            };
            let Some(doc) = by_path.get(&call.file_path) else {
                continue;
            };
            let Some((line, character)) = token(call, &doc.source) else {
                continue;
            };
            let Some(value)=client.session.review_request("textDocument/definition",
                json!({"textDocument":{"uri":doc.uri},"position":{"line":line,"character":character}}))
            else {
                out.interrupted=true;
                break;
            };
            out.checked += 1;
            let Some(loc) = call_review::single_definition(&value) else {
                continue;
            };
            if loc.start_line != loc.end_line {
                continue;
            }
            let key = (
                loc.uri.as_str(),
                loc.start_line,
                loc.start_character,
                loc.end_character,
            );
            if let Some(&Some(t)) = targets.get(&key) {
                if Some(batch.targets[t].name.as_str()) == call.target_name.as_deref() {
                    out.matched.push((t, i));
                }
            }
        }
        if path && first.language == Language::Python && !out.interrupted && !out.matched.is_empty()
        {
            python_dispatch::review(
                &mut client,
                &initialized["capabilities"],
                &by_path,
                batch,
                &mut out,
            );
        }
        Ok(out)
    })();
    client.finish().map_err(|_| "cleanup incomplete")?;
    result
}
