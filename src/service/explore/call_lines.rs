//! Locate source for two named endpoints without assuming any dynamic
//! binding. Only a path made entirely of static edges may be printed as a
//! path. All other evidence is grouped by location, never by guessed target.
use super::{header, spelling, CodeFacts, CodeFactsError, CodeNode, Freshness, Result};
use crate::types::CodeEdge;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt::Write;

use crate::service::script_sites::{Search, HOPS};
const ENDPOINTS: usize = 32;
const FILES: usize = 40;
const PREVIEWS: usize = 128;
const MAX_FILE: u64 = 2 * 1024 * 1024;
const FOOTER: usize = 145;

pub(super) fn question(s: &str) -> Option<(&str, &str)> {
    if s.len() > 384 || s.contains(['\n', '\r']) {
        return None;
    }
    let body = s
        .strip_suffix(['?', '？', '.', '。'])
        .unwrap_or(s)
        .trim_end();
    let (a, b) = if let Some(rest) = body.strip_prefix('从') {
        let pair = rest
            .strip_suffix("的调用链是什么")
            .or_else(|| rest.strip_suffix("的调用路径"))?;
        let (a, b) = pair.split_once('到')?;
        (a.trim(), b.trim())
    } else {
        let mut words = body.split_ascii_whitespace();
        let keys = [
            words.next()?,
            words.next()?,
            words.next()?,
            words.next()?,
            words.next()?,
        ];
        if words.next().is_some() {
            return None;
        }
        let [one, two, a, link, b] = keys;
        let path = (one.eq_ignore_ascii_case("path") || one.eq_ignore_ascii_case("calls"))
            && two.eq_ignore_ascii_case("from");
        if !((one.eq_ignore_ascii_case("how")
            && two.eq_ignore_ascii_case("does")
            && (link.eq_ignore_ascii_case("reach") || link.eq_ignore_ascii_case("call")))
            || (path && link.eq_ignore_ascii_case("to")))
        {
            return None;
        }
        (a, b)
    };
    fn name(raw: &str) -> Option<&str> {
        let plain = raw.strip_suffix("()");
        let raw = plain.unwrap_or(raw);
        let n = if let Some(s) = raw.strip_prefix('`') {
            let v = s.strip_suffix('`')?;
            if plain.is_some() {
                v
            } else {
                v.strip_suffix("()").unwrap_or(v)
            }
        } else {
            raw
        };
        spelling::bare(n).then_some(n)
    }
    let pair = (name(a)?, name(b)?);
    (pair.0 != pair.1).then_some(pair)
}

fn provisional(e: &CodeEdge) -> bool {
    e.metadata
        .as_ref()
        .is_some_and(|m| m.contains_key("confidence"))
}
fn position(e: &CodeEdge) -> Option<(u32, u32)> {
    let (line, col) = e.metadata.as_ref()?.get("call_position")?.split_once(':')?;
    Some((line.parse().ok()?, col.parse().ok()?))
}

impl Search {
    /// A short forward and backward distance makes a row worth reading.
    /// This is a ranking feature. It does not verify a step or even imply
    /// that the two walks can execute together.
    fn ranked(&self, goals: &[CodeNode]) -> Vec<usize> {
        let mut incoming: HashMap<_, Vec<_>> = HashMap::new();
        for e in &self.edges {
            incoming
                .entry(e.target.as_str())
                .or_default()
                .push(e.source.as_str());
        }
        let mut back = HashMap::new();
        let mut todo = VecDeque::new();
        for n in goals {
            back.insert(n.id.as_str(), 0usize);
            todo.push_back(n.id.as_str());
        }
        while let Some(id) = todo.pop_front() {
            let d = back[id] + 1;
            if d >= HOPS {
                continue;
            }
            for &src in incoming.get(id).into_iter().flatten() {
                if !back.contains_key(src) {
                    back.insert(src, d);
                    todo.push_back(src);
                }
            }
        }
        let mut order: Vec<_> = self
            .edges
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                let a = self.dist[&e.source];
                let b = *back.get(e.target.as_str())?;
                if a + b >= HOPS {
                    return None;
                }
                let hinted = e.metadata.as_ref().is_some_and(|m| {
                    ["ts_lexical", "ts_this_target"]
                        .iter()
                        .any(|k| m.get(*k) == Some(&e.target))
                        || m.contains_key("ts_hint")
                });
                Some(((a + b, provisional(e) && !hinted, a, i), i))
            })
            .collect();
        order.sort_unstable();
        let mut seen = HashSet::new();
        order
            .into_iter()
            .map(|(_, i)| i)
            .filter(|&i| {
                let e = &self.edges[i];
                seen.insert((&e.file_path, position(e)))
            })
            .collect()
    }

    fn confirmed(&self, from: &str, to: &str) -> Vec<usize> {
        let mut out: HashMap<&str, Vec<_>> = HashMap::new();
        for (i, e) in self.edges.iter().enumerate() {
            if !provisional(e) {
                out.entry(&e.source).or_default().push(i);
            }
        }
        let mut q = VecDeque::from([(from, Vec::new())]);
        let mut seen = HashSet::from([from]);
        while let Some((id, trail)) = q.pop_front() {
            if trail.len() >= HOPS {
                continue;
            }
            for &i in out.get(id).into_iter().flatten() {
                let dst = self.edges[i].target.as_str();
                if !seen.insert(dst) {
                    continue;
                }
                let mut path = trail.clone();
                path.push(i);
                if dst == to {
                    return path;
                }
                q.push_back((dst, path));
            }
        }
        Vec::new()
    }
}

// One row of evidence and its address in a verified file. No guess about
// a destination is attached to a call selected by spelling.
struct Row<'a> {
    node: &'a CodeNode,
    site: Option<&'a CodeEdge>,
    label: &'static str,
}

impl Row<'_> {
    fn line(&self) -> u32 {
        self.site
            .and_then(position)
            .map_or(self.node.start_line, |p| p.0)
    }
    fn caption(&self, line: &str) -> Option<String> {
        let n = self.node;
        let name = n.qualified_name.as_ref().unwrap_or(&n.name).escape_debug();
        let Some(site) = self.site else {
            return Some(format!("{} {name}", self.label));
        };
        let (row, col) = position(site)?;
        if site.file_path != n.file_path || row < n.start_line || row > n.end_line {
            return None;
        }
        let name_at = site.target_name.as_deref()?;
        let mut width = 0;
        let byte = line.char_indices().find_map(|(i, c)| {
            let equal = width == col as usize;
            width += c.len_utf16();
            equal.then_some(i)
        })?;
        let after = line[byte..].strip_prefix(name_at)?;
        if after.starts_with(|c: char| c == '_' || c == '$' || c.is_alphanumeric()) {
            return None;
        }
        let kind = if provisional(site)
            && site
                .metadata
                .as_ref()
                .is_some_and(|m| m.contains_key("ts_required_target"))
        {
            "? check import"
        } else if provisional(site) {
            "? check receiver"
        } else {
            "static call"
        };
        Some(format!(
            "{kind} in {name} (decl. {}) @ {row}:{col}",
            n.start_line
        ))
    }
}

fn path_text(path: &[usize], g: &Search, by_id: &HashMap<&str, &CodeNode>) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let mut out = String::from("Static call path\n");
    for &i in path {
        let e = &g.edges[i];
        let a = by_id.get(e.source.as_str())?;
        let b = by_id.get(e.target.as_str())?;
        let (line, col) = position(e)?;
        if !spelling::bare(&a.name)
            || !spelling::bare(&b.name)
            || [a, b].iter().any(|n| n.file_path.contains('`'))
        {
            return None;
        }
        writeln!(
            out,
            "S {} `{}:{}` @ {line}:{col} -> {} `{}:{}`",
            a.name, a.file_path, a.start_line, b.name, b.file_path, b.start_line
        )
        .ok()?;
    }
    Some(out)
}

impl CodeFacts {
    pub(super) fn call_outline(
        &self,
        (a, b): (&str, &str),
        scope: Option<&str>,
        budget: usize,
        fresh: &Freshness,
    ) -> Result<Option<String>> {
        if fresh.status != "fresh" {
            return Ok(None);
        }
        let _read = self.store.read_scope()?;
        if self.store.generation()? != fresh.generation {
            return Err(CodeFactsError::Other(
                "Index changed after refresh. Retry the query.".into(),
            ));
        }
        let from = self.store.call_outline_endpoints(a, scope, ENDPOINTS + 1)?;
        let to = self.store.call_outline_endpoints(b, scope, ENDPOINTS + 1)?;
        if from.is_empty() || to.is_empty() || from.len() > ENDPOINTS || to.len() > ENDPOINTS {
            return Ok(None);
        }
        let g = Search::scan(self, &from, scope, HOPS, None)?;
        let ranked = g.ranked(&to);
        if ranked.is_empty() {
            return Ok(None);
        }
        let ambiguous = from.len() != 1 || to.len() != 1;
        let path = if ambiguous {
            vec![]
        } else {
            g.confirmed(&from[0].id, &to[0].id)
        };
        let order: Vec<_> = path
            .iter()
            .copied()
            .chain(ranked.iter().copied().filter(|i| !path.contains(i)))
            .take(PREVIEWS)
            .collect();
        let keys: Vec<_> = order.iter().map(|i| g.edges[*i].source.clone()).collect();
        let sources = self.store.get_nodes_by_ids(&keys)?;
        let by_id: HashMap<_, _> = sources
            .iter()
            .chain(&to)
            .chain(&from)
            .map(|n| (n.id.as_str(), n))
            .collect();
        let mut rows = Vec::new();
        for (label, ends) in [("From", &from), ("To", &to)] {
            for node in ends {
                rows.push(Row {
                    node,
                    site: None,
                    label,
                });
            }
        }
        let mut owners: HashSet<_> = from.iter().chain(&to).map(|n| n.id.as_str()).collect();
        for &i in &order {
            let e = &g.edges[i];
            let Some(&node) = by_id.get(e.source.as_str()) else {
                return Ok(None);
            };
            if owners.insert(&node.id) {
                rows.push(Row {
                    node,
                    site: None,
                    label: "Enclosing function",
                });
            }
            rows.push(Row {
                node,
                site: Some(e),
                label: "",
            });
        }
        let mut text = header(fresh, budget);
        writeln!(
            text,
            "Call sites to inspect | {a} ({}) to {b} ({}) | scope {} | up to {HOPS} calls",
            from.len(),
            to.len(),
            scope.unwrap_or(".").escape_debug()
        )
        .unwrap();
        if ambiguous {
            text.push_str(
                "Ambiguous endpoints. Multiple definitions are listed. No selection made.\n",
            );
        }
        text.push_str("Local source evidence only. ? marks a possible call by spelling. Check each receiver. Lines start at 1, UTF-16 columns at 0.\n");
        let proof = path_text(&path, &g, &by_id);
        let Some(room) = budget.checked_sub(text.len() + FOOTER) else {
            return Ok(None);
        };
        let mut sources = Overview::default();
        let mut seen = HashSet::new();
        let mut calls = 0;
        for (idx, row) in rows.iter().enumerate() {
            let need_file = !sources.files.contains_key(row.node.file_path.as_str());
            let Some((line, hash)) = sources.read(self, &row.node.file_path, row.line())? else {
                if idx < from.len() + to.len() {
                    return Ok(None);
                }
                sources.clipped = true;
                continue;
            };
            let Some(caption) = row.caption(line) else {
                sources.clipped = true;
                continue;
            };
            let address = (row.node.file_path.as_str(), row.line());
            let mut snippet = format!("{caption}\n");
            if !seen.contains(&address) {
                writeln!(snippet, "{}: {line}", row.line()).unwrap();
            }
            let path = address.0;
            let mut prefix = String::new();
            if need_file {
                prefix = format!("\n## {path}:{} | sha256={hash}\n", row.line());
            }
            if prefix.len() + snippet.len() + sources.used > room {
                if idx < from.len() + to.len() {
                    return Ok(None);
                }
                sources.clipped = true;
                continue;
            }
            calls += usize::from(row.site.is_some());
            seen.insert(address);
            sources.used += prefix.len() + snippet.len();
            sources
                .files
                .entry(path)
                .or_insert(prefix)
                .push_str(&snippet);
        }
        if calls == 0 {
            return Ok(None);
        }
        let mut short = g.limited || sources.clipped || ranked.len() > PREVIEWS;
        if let Some(p) = proof.filter(|s| !sources.clipped && sources.used + s.len() <= room) {
            text.push_str(&p);
        } else {
            short |= !path.is_empty();
            text.push_str(
                "No verified path shown. Use expand with exact endpoints for a focused check.\n",
            );
        }
        for v in sources.files.into_values() {
            text.push_str(&v);
        }
        if short {
            text.push_str("Truncated. Narrow path_prefix or select exact definitions.\n");
        }
        debug_assert!(text.len() <= budget);
        Ok(Some(text))
    }
}

#[derive(Default)]
struct Overview<'a> {
    sources: HashMap<String, (String, String)>,
    files: BTreeMap<&'a str, String>,
    used: usize,
    clipped: bool,
}

impl Overview<'_> {
    fn read(&mut self, cf: &CodeFacts, path: &str, row: u32) -> Result<Option<(&str, &str)>> {
        if path.chars().any(char::is_control) || row == 0 {
            return Ok(None);
        }
        if !self.sources.contains_key(path) {
            if self.sources.len() >= FILES {
                return Ok(None);
            }
            let Some(t) = cf.verified_source(path, MAX_FILE)? else {
                return Err(CodeFactsError::Other(
                    "Source unavailable or changed after refresh. Retry the query.".into(),
                ));
            };
            let Ok(text) = String::from_utf8(t.0) else {
                return Ok(None);
            };
            self.sources.insert(path.into(), (text, t.1));
        }
        let (text, hash) = &self.sources[path];
        let Some(line) = text
            .lines()
            .nth(row as usize - 1)
            .filter(|v| !v.trim().is_empty())
        else {
            return Ok(None);
        };
        Ok(Some((line, hash)))
    }
}
