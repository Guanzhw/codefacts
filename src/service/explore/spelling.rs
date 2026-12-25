//! A spelling lookup joins two source views, never the graph. Both lists may
//! contain unrelated receivers. Keep the same snapshot and hash per file.
use std::collections::BTreeMap;
use std::fmt::Write;

use super::{
    header, CodeFacts, CodeFactsError, Freshness, Result, DEFAULT_BYTES, MAX_BYTES, MIN_BYTES,
};
use crate::graph::store::{DefinitionSpan, NamedCallLine};

const LIMIT: usize = 256;
const FOOTER: usize = 185;

pub(in crate::service) fn bare(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name.bytes().enumerate().all(|(i, b)| {
            b.is_ascii_alphabetic() || matches!(b, b'_' | b'$') || (i > 0 && b.is_ascii_digit())
        })
}

/// A whole caller question with a single literal identifier is a request
/// for the same evidence as `name`. Never discard qualifiers or extra terms.
pub(super) fn caller_name(q: &str) -> Option<&str> {
    if q.len() > 256 || q.contains(['\r', '\n']) {
        return None;
    }
    let q = q.trim();
    let s = q
        .strip_suffix(['?', '？', '.', '。'])
        .unwrap_or(q)
        .trim_end();
    let active = s.rsplit_once([' ', '\t']).filter(|(prefix, _)| {
        [
            "who calls",
            "what calls",
            "which functions call",
            "which methods call",
            "callers of",
            "find callers of",
            "list callers of",
            "show callers of",
        ]
        .iter()
        .any(|p| prefix.trim_end().eq_ignore_ascii_case(p))
    });
    let raw = if let Some((_, tail)) = active {
        tail
    } else if let Some((_, body)) = s
        .split_at_checked("where is ".len())
        .filter(|(prefix, _)| prefix.eq_ignore_ascii_case("where is "))
    {
        let (symbol, suffix) = body.trim_start().split_once([' ', '\t'])?;
        let suffix = suffix.trim_start();
        if !suffix.eq_ignore_ascii_case("called") && !suffix.eq_ignore_ascii_case("called from") {
            return None;
        }
        symbol
    } else if let Some((_, target)) = s.split_once("调用").filter(|(who, _)| {
        matches!(
            who.trim_end(),
            "谁" | "哪里" | "哪些地方" | "哪些函数" | "哪些方法" | "哪些地方会"
        )
    }) {
        target.strip_prefix('了').unwrap_or(target).trim_start()
    } else {
        s.strip_suffix("在哪里被调用")?.trim_end()
    };
    let name = if let Some(quoted) = raw.strip_prefix('`') {
        quoted.strip_suffix("`()").or_else(|| {
            quoted
                .strip_suffix('`')
                .map(|n| n.strip_suffix("()").unwrap_or(n))
        })?
    } else {
        raw.strip_suffix("()").unwrap_or(raw)
    };
    bare(name).then_some(name)
}

fn name_header(
    name: &str,
    scope: Option<&str>,
    budget: usize,
    freshness: &Freshness,
) -> Result<(String, usize)> {
    let mut out = header(freshness, budget);
    writeln!(
        out,
        "Name {name} | scope {}",
        scope.unwrap_or(".").escape_debug()
    )
    .unwrap();
    out.push_str("D indexed definition range. ? same-name call candidate, one row per owner and line. Spelling only. @ enclosing scope when available. Check receivers and multiline syntax. Aliases and dynamic calls may be missing.\n");
    let Some(room) = budget.checked_sub(out.len() + FOOTER) else {
        return Err(CodeFactsError::Mcp(
            "max_bytes too small for repository metadata".into(),
        ));
    };
    Ok((out, room))
}

impl CodeFacts {
    pub(crate) fn explore_name(
        &self,
        name: &str,
        prefix: Option<&str>,
        max_bytes: Option<usize>,
    ) -> Result<String> {
        if !bare(name) {
            return Err(CodeFactsError::Mcp(
                "name requires one bare ASCII identifier of up to 128 bytes ($ allowed)".into(),
            ));
        }
        let budget = max_bytes.unwrap_or(DEFAULT_BYTES);
        if !(MIN_BYTES..=MAX_BYTES).contains(&budget) {
            return Err(CodeFactsError::Mcp(format!(
                "max_bytes must be between {MIN_BYTES} and {MAX_BYTES}"
            )));
        }
        let scope = prefix
            .map(|p| self.normalized_path_prefix(p))
            .transpose()?
            .flatten();
        let freshness = self.refresh()?;
        if let Some(text) = self.name_view(name, scope.as_deref(), budget, &freshness)? {
            return Ok(text);
        }
        let (mut out, _) = name_header(name, scope.as_deref(), budget, &freshness)?;
        out.push_str("No indexed matches in scope. This does not establish absence.\n");
        Ok(out)
    }

    pub(super) fn name_view(
        &self,
        name: &str,
        scope: Option<&str>,
        budget: usize,
        freshness: &Freshness,
    ) -> Result<Option<String>> {
        let _read = self.store.read_scope()?;
        if self.store.generation()? != freshness.generation {
            return Err(CodeFactsError::Other(
                "index changed after refresh; retry the query".into(),
            ));
        }
        let defs = self.store.named_definitions(name, scope, LIMIT + 1)?;
        let sites = self
            .store
            .named_call_lines(&[name.to_owned()], scope, LIMIT + 1)?;
        if defs.is_empty() && sites.is_empty() {
            return Ok(None);
        }
        let (mut out, room) = name_header(name, scope, budget, freshness)?;

        // Read and verify each file once, retaining only bounded excerpts.
        let mut files = BTreeMap::<&str, FileHits>::new();
        for row in defs.iter().take(LIMIT) {
            files.entry(&row.file_path).or_default().defs.push(row);
        }
        for row in sites.iter().take(LIMIT) {
            files.entry(&row.path).or_default().sites.push(row);
        }
        let mut pages = Vec::new();
        for (path, hits) in files {
            let hash = self.store.get_file_hash(path)?.ok_or_else(|| {
                CodeFactsError::Other("missing source hash for name lookup".into())
            })?;
            let file = self.exploration_source(path, Some(&hash))?;
            pages.push(hits.prepare(path, &hash, &file.text, room)?);
        }
        let mut remaining = room;
        let mut listed = 0;
        let mut calls = 0;
        let mut bodies = 0;
        // Cover files before siblings. A large definition must not crowd
        // every call off the page. Add continuations only when intact.
        let rounds = pages
            .iter()
            .map(|p| p.defs.len().max(p.sites.len()))
            .max()
            .unwrap_or(0);
        for i in 0..rounds {
            for p in &mut pages {
                if let Some(size) = p.defs.get(i).map(|d| d.label.len()) {
                    if p.reserve(size, &mut remaining) {
                        let d = &mut p.defs[i];
                        d.listed = true;
                        listed += 1;
                        if let Some(first) = &d.first {
                            // Preserve room for a second kind of evidence even
                            // if one source line contains a minified module.
                            if first.len() <= remaining
                                && (sites.is_empty() || calls > 0 || first.len() <= room / 2)
                            {
                                remaining -= first.len();
                                d.preview = true;
                            }
                        }
                    }
                }
            }
            for p in &mut pages {
                if let Some(Some(s)) = p.sites.get(i) {
                    if p.reserve(s.len(), &mut remaining) {
                        p.show[i] = true;
                        calls += 1;
                    }
                }
            }
        }
        for p in pages {
            if !p.used {
                continue;
            }
            out.push_str(&p.title);
            for d in p.defs.into_iter().filter(|d| d.listed) {
                out.push_str(&d.label);
                if !d.preview {
                    continue;
                }
                out.push_str(d.first.as_deref().unwrap());
                if let Some(tail) = d.rest.filter(|s| s.len() <= remaining) {
                    remaining -= tail.len();
                    out.push_str(&tail);
                    bodies += 1;
                }
            }
            for (s, show) in p.sites.into_iter().zip(p.show) {
                if show {
                    out.push_str(s.as_deref().unwrap());
                }
            }
        }
        let count = |n: usize| {
            if n > LIMIT {
                format!("{n}+")
            } else {
                n.to_string()
            }
        };
        writeln!(
            out,
            "Definitions {listed}/{} listed, {bodies} full line ranges. Candidate rows {calls}/{} shown.",
            count(defs.len()), count(sites.len())
        ).unwrap();
        if bodies != defs.len() || calls != sites.len() {
            out.push_str("Truncated. Narrow path_prefix or read cited ranges.\n");
        }
        debug_assert!(out.len() <= budget);
        Ok(Some(out))
    }
}

#[derive(Default)]
struct FileHits<'a> {
    defs: Vec<&'a DefinitionSpan>,
    sites: Vec<&'a NamedCallLine>,
}
struct Preview {
    label: String,
    first: Option<String>,
    rest: Option<String>,
    listed: bool,
    preview: bool,
}
struct Page {
    title: String,
    used: bool,
    defs: Vec<Preview>,
    sites: Vec<Option<String>>,
    show: Vec<bool>,
}

impl Page {
    fn reserve(&mut self, bytes: usize, room: &mut usize) -> bool {
        let size = bytes + if self.used { 0 } else { self.title.len() };
        if size > *room {
            return false;
        }
        self.used = true;
        *room -= size;
        true
    }
}

// Keep entire lines (including adjacent syntax on the same line). Never
// reproduce an escape sequence from indexed text or slice into a codepoint.
fn line(out: &mut String, n: u32, text: &str, limit: usize) -> bool {
    let text = text.strip_suffix('\r').unwrap_or(text);
    if out.len() + text.len() > limit {
        return false;
    }
    write!(out, "{n}: ").unwrap();
    for c in text.chars() {
        if c.is_control() && c != '\t' {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
        if out.len() > limit {
            return false;
        }
    }
    out.push('\n');
    out.len() <= limit
}

impl FileHits<'_> {
    fn prepare(&self, path: &str, hash: &str, text: &str, room: usize) -> Result<Page> {
        let lines: Vec<_> = text.split('\n').collect();
        let at = |n: u32| {
            n.checked_sub(1)
                .and_then(|i| lines.get(i as usize).copied())
                .ok_or_else(|| CodeFactsError::Other("indexed line outside verified source".into()))
        };
        let mut defs = Vec::new();
        for d in &self.defs {
            let (a, b) = (d.start_line, d.end_line);
            let label = format!("D {} L{a}-{b}\n", d.name.escape_debug());
            let mut head = String::new();
            let first = line(&mut head, a, at(a)?, room).then_some(head);
            let mut rest = String::new();
            let mut complete = first.is_some() && b >= a;
            if complete && b > a {
                for n in a + 1..=b {
                    if !line(&mut rest, n, at(n)?, room) {
                        complete = false;
                        break;
                    }
                }
            }
            defs.push(Preview {
                label,
                first,
                rest: complete.then_some(rest),
                listed: false,
                preview: false,
            });
        }
        let mut sites = Vec::new();
        for s in &self.sites {
            let mut block = String::new();
            if let Some(owner) = &s.owner {
                writeln!(
                    block,
                    "@ {}{} L{}-{}",
                    if s.is_test { "test " } else { "" },
                    owner.escape_debug(),
                    s.start,
                    s.end
                )
                .unwrap();
            }
            block.push('?');
            sites.push(line(&mut block, s.line, at(s.line)?, room).then_some(block));
        }
        Ok(Page {
            title: format!("\n{}  sha256={hash}\n", path.escape_debug()),
            used: false,
            defs,
            show: vec![false; sites.len()],
            sites,
        })
    }
}
