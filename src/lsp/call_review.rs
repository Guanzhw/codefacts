//! Validate JS/TS impact candidates and Python sibling calls in the caller's own project.
//! A references query may include siblings that implement the same base
//! member. Only one exact definition at the selected name can corroborate
//! a call. These locations never enter the graph.
use super::{parse_location, DefinitionPositions, LspDocument, LspLocation, LspSession};
use crate::types::{CodeEdge, CodeNode};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

const MAX_CHECKS: usize = 64;
const _: () = assert!(MAX_CHECKS == u64::BITS as usize);

#[derive(Default, Debug, Serialize)]
pub(crate) struct DefinitionChecks {
    pub(crate) checked: usize,
    pub(crate) matched: usize,
    pub(crate) other: usize,
    unknown: usize,
    // A subset of unknown. Do not count transport failures, malformed
    // replies or multiple targets as a provider reporting no definitions.
    #[serde(skip_serializing_if = "Option::is_none")]
    empty: Option<usize>,
    pub(crate) skipped: usize,
    // The last attempted request did not produce a response. It is
    // counted in unknown, even if there are no remaining candidates.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) interrupted: bool,
}

impl DefinitionChecks {
    pub(crate) fn has_empty(&self) -> bool {
        self.empty.is_some_and(|n| n > 0)
    }

    pub(crate) fn all_empty(&self) -> bool {
        self.checked > 0 && self.empty == Some(self.checked)
    }
}

// The offset counts inspected, ranked candidates, including negative
// lookups. A provider can return a different reference set even with the
// same files. A cursor is valid only while the resulting order is stable.
pub(crate) struct CheckPage {
    start: usize,
    room: usize,
    include_hints: bool,
    pub(crate) order: String,
    pub(crate) next: Option<usize>,
    // Python groups present verified siblings round-robin, not in check order.
    pub(crate) skip: u64,
    pub(crate) unchecked: usize,
    pub(crate) overflow: usize,
}

pub(crate) struct DirectoryNavigation {
    pub(crate) caller: String,
    pub(crate) line: u32,
    pub(crate) column: u32,
    pub(crate) module: String,
    pub(crate) index_file: String,
}

// A navigation result is not a verified dispatch. Retain only the two
// positions in opened documents until both sources can be checked again.
pub(crate) struct Alternative {
    pub(crate) caller: String,
    pub(crate) call: (u32, u32),
    pub(crate) file: String,
    pub(crate) name: (u32, u32),
}

pub(crate) struct CallReview<'a> {
    pub(crate) import_check: Option<DirectoryNavigation>,
    pub(crate) example_limit: usize,
    pub(crate) node_resolution: super::node_resolution::Diagnostic,
    pub(crate) alternatives: Vec<Alternative>,
    pub(crate) page: Option<CheckPage>,
    pub(crate) edges: &'a [CodeEdge],
    pub(crate) name: &'a str,
    pub(crate) checks: Option<DefinitionChecks>,
    pub(crate) definition_only: bool,
    // All declarations share one provider workspace. Before a checked
    // call can be returned, revalidate every declaration file.
    pub(crate) siblings: &'a [CodeNode],
    destinations: Vec<(&'a str, DefinitionPositions)>,
    matched_edges: Vec<usize>,
    // Source tokens recovered from an overflow row have no target.
    // Give each verified token a transient ID for rendering only.
    recovered: Vec<CodeEdge>,
    // Index by the exact token sent to the provider. A count of empty
    // answers cannot distinguish two receivers on the same line.
    empty_edges: Vec<(usize, usize)>,
    implementations: HashMap<(&'a str, u32, u32), &'static str>,
    sibling_implementations: HashMap<(&'a str, u32, u32), Vec<u32>>,
}

pub(super) fn single_definition(response: &Value) -> Option<LspLocation> {
    match response.as_array() {
        Some(items) if items.len() == 1 => parse_location(&items[0]),
        Some(_) => None,
        None => parse_location(response),
    }
}

// Cross-file and cross-target diversity matters only when a *checked*
// first batch exceeds the display limit. Order new (method, caller file)
// pairs before repetitions, round-robin across methods. Restore the
// original order within each slice so that the cursor records exactly
// the overflow without changing the verification sequence.
fn spread_verified<'a>(
    indices: &[usize],
    room: usize,
    key: impl Fn(usize) -> (&'a str, &'a str),
) -> Vec<usize> {
    debug_assert!(room <= indices.len() && indices.len() <= MAX_CHECKS);
    let mut uses = HashMap::new();
    let mut files = HashMap::new();
    let mut ranked = Vec::with_capacity(indices.len());
    for &i in indices {
        let (target, path) = key(i);
        let (round, file) = uses.entry((target, path)).or_insert_with(|| {
            let ordinal = files.entry(target).or_insert(0usize);
            *ordinal += 1;
            (0usize, *ordinal)
        });
        ranked.push((*round, *file, i));
        *round += 1;
    }
    ranked.sort_unstable();
    let mut selected: Vec<_> = ranked.into_iter().map(|(_, _, i)| i).collect();
    selected[..room].sort_unstable();
    selected[room..].sort_unstable();
    selected
}

fn implementation_count(value: &Value) -> &'static str {
    // LSP permits a single location, a list or null. Count distinct
    // locations only. Missing and malformed results are inconclusive.
    let Some(items) = value.as_array() else {
        return if parse_location(value).is_some() {
            "one_returned"
        } else {
            "unknown"
        };
    };
    let Some(first) = items.first().and_then(parse_location) else {
        return "unknown";
    };
    let mut multiple = false;
    for item in &items[1..] {
        let Some(next) = parse_location(item) else {
            return "unknown";
        };
        multiple |= next != first;
    }
    if multiple {
        "multiple"
    } else {
        "one_returned"
    }
}

pub(super) fn call_position(call: &CodeEdge, name: &str) -> Option<(u32, u32)> {
    if call.target_name.as_deref()? != name {
        return None;
    }
    let (l, c) = call
        .metadata
        .as_ref()?
        .get("call_position")?
        .split_once(':')?;
    let line = l.parse::<u32>().ok()?;
    if line != call.line {
        return None;
    }
    Some((line.checked_sub(1)?, c.parse().ok()?))
}

impl<'a> CallReview<'a> {
    pub(crate) fn new(edges: &'a [CodeEdge], name: &'a str) -> Self {
        Self {
            edges,
            name,
            page: None,
            import_check: None,
            example_limit: 0,
            node_resolution: Default::default(),
            alternatives: Vec::new(),
            checks: None,
            definition_only: false,
            siblings: &[],
            destinations: Vec::new(),
            matched_edges: Vec::new(),
            recovered: Vec::new(),
            empty_edges: Vec::new(),
            implementations: HashMap::new(),
            sibling_implementations: HashMap::new(),
        }
    }

    pub(crate) fn page_checks(&mut self, start: usize, room: usize, node: &CodeNode) {
        self.page = Some(CheckPage {
            start,
            room,
            include_hints: matches!(
                node.language,
                crate::types::Language::TypeScript | crate::types::Language::Tsx
            ),
            order: String::new(),
            next: None,
            skip: 0,
            unchecked: 0,
            overflow: 0,
        });
    }

    pub(crate) fn sibling_page(&mut self, node: &CodeNode, start: usize, skip: u64, room: usize) {
        self.page_checks(start, room, node);
        let page = self.page.as_mut().unwrap();
        // Sibling pages continue checked tokens only. Conditional rows
        // have a separate cutoff, not a cursor into empty definitions.
        page.include_hints = false;
        page.skip = skip;
    }

    pub(super) fn multiple_files(&self) -> bool {
        self.siblings
            .windows(2)
            .any(|p| p[0].file_path != p[1].file_path)
    }

    pub(super) fn prepare_siblings(
        &mut self,
        anchor: &CodeNode,
        selected: DefinitionPositions,
        lookup: impl Fn(&CodeNode) -> Option<DefinitionPositions>,
    ) -> Option<()> {
        for node in self.siblings {
            if node.name != anchor.name
                || (node.language != anchor.language
                    && !(super::TYPESCRIPT_LANGUAGES.contains(&anchor.language)
                        && super::TYPESCRIPT_LANGUAGES.contains(&node.language)))
            {
                return None;
            }
            let position = if node.id == anchor.id {
                selected
            } else {
                lookup(node)?
            };
            self.destinations.push((&node.id, position));
        }
        Some(())
    }

    /// A high-fanout pair benefits from a reference search on *both*
    /// declarations before we spend the definition budget. Count tokens,
    /// not the repeated edges between a token and all possible targets.
    pub(super) fn reference_pair(&self) -> Option<[(&str, super::LspPosition); 2]> {
        let [(_, a), (_, b)] = self.destinations.as_slice() else {
            return None;
        };
        let mut seen = HashSet::new();
        self.edges
            .iter()
            .filter_map(|edge| {
                let (line, col) = call_position(edge, self.name)?;
                seen.insert((&edge.file_path, line, col)).then_some(())
            })
            .nth(MAX_CHECKS)?;
        let [left, right] = self.siblings else {
            return None;
        };
        Some([(&left.file_path, a.name), (&right.file_path, b.name)])
    }

    // A review uses either stored edges or position-only overflow tokens.
    // The latter acquire a target only after a unique definition lookup.
    fn sibling_match(&self, i: usize) -> &CodeEdge {
        if self.definition_only {
            &self.recovered[i]
        } else {
            &self.edges[i]
        }
    }

    pub(crate) fn verified_siblings(&self) -> impl Iterator<Item = &CodeEdge> {
        self.matched_edges.iter().map(|&i| self.sibling_match(i))
    }

    pub(crate) fn partial_hints(&self) -> impl Iterator<Item = &CodeEdge> {
        self.empty_edges.iter().map(|&(i, _)| &self.edges[i])
    }

    // Never return provider URIs. Only expose implementation positions
    // when the entire response maps back to distinct, selectable methods
    // in the one verified sibling file. Definition and implementation are
    // independent requests and neither proves runtime dispatch.
    fn sibling_lines(&self, value: &Value, uri: &str, width: u32) -> Option<Vec<u32>> {
        let values = value.as_array()?;
        if self.destinations.len() < 2
            || self.multiple_files()
            || values.len() > crate::indexer::pipeline::MAX_AMBIGUOUS_CALL_TARGETS
        {
            return None;
        }
        let mut lines = Vec::new();
        for item in values {
            let location = parse_location(item)?;
            if location.uri != uri
                || location.start_line != location.end_line
                || location.start_character.checked_add(width) != Some(location.end_character)
            {
                return None;
            }
            let mut matched = self.destinations.iter().enumerate().filter(|(_, (_, p))| {
                !p.non_call
                    && p.name.line == location.start_line
                    && p.name.character == location.start_character
            });
            let (i, _) = matched.next()?;
            let line = self.siblings.get(i)?.start_line;
            if matched.next().is_some()
                || self
                    .siblings
                    .iter()
                    .filter(|n| n.start_line == line)
                    .count()
                    != 1
            {
                return None;
            }
            lines.push(line);
        }
        lines.sort_unstable();
        lines.dedup();
        (lines.len() > 1).then_some(lines)
    }

    pub(crate) fn implementation_lines<'b>(&'b self, call: &'b CodeEdge) -> Option<&'b [u32]> {
        let (line, col) = call_position(call, self.name)?;
        self.sibling_implementations
            .get(&(call.file_path.as_str(), line, col))
            .map(Vec::as_slice)
    }

    pub(crate) fn implementation_lookup(&self, call: &CodeEdge) -> Option<&'static str> {
        let (line, col) = call_position(call, self.name)?;
        self.implementations
            .get(&(call.file_path.as_str(), line, col))
            .copied()
    }

    pub(super) fn check(
        &mut self,
        session: &mut LspSession,
        documents: &[LspDocument],
        selected: DefinitionPositions,
        locations: &mut Vec<LspLocation>,
        initialize: &Value,
    ) {
        let mut report = DefinitionChecks::default();
        let files: HashMap<_, _> = documents.iter().map(|d| (d.relative.as_str(), d)).collect();
        // Only check loaded documents with validated content. Prefer exact
        // references but allow a bounded recovery when references were missed.
        let known: HashSet<_> = locations
            .iter()
            .map(|loc| (loc.uri.as_str(), loc.start_line, loc.start_character))
            .collect();
        let mut seen = HashSet::new();
        let mut pending = Vec::new();
        let mut links = HashMap::new();
        let python = documents[0].language == crate::types::Language::Python;
        let implementations = !python
            && matches!(
                initialize["capabilities"]["implementationProvider"],
                Value::Bool(true) | Value::Object(_)
            );
        let multi_file = self.multiple_files();
        let mut unresolved = Vec::new();
        let languages = if python {
            super::PYTHON_LANGUAGES
        } else {
            super::TYPESCRIPT_LANGUAGES
        };
        for (index, call) in self.edges.iter().enumerate() {
            // Heuristics can include homonyms in other languages. They
            // cannot be checked by this provider and consume no call slots.
            if !crate::indexer::parser::CodeParser::detect_language(&call.file_path)
                .is_some_and(|lang| languages.contains(&lang))
            {
                continue;
            }
            let Some((line, col)) = call_position(call, self.name) else {
                report.skipped += 1;
                continue;
            };
            if !self.siblings.is_empty() && !self.definition_only {
                links
                    .entry((call.file_path.as_str(), line, col, call.target.as_str()))
                    .or_insert(index);
            }
            if !seen.insert((call.file_path.as_str(), line, col)) {
                continue;
            }
            let Some(doc) = files.get(call.file_path.as_str()) else {
                report.skipped += 1;
                continue;
            };
            // A reference to a base member (e.g. Map.get) can include
            // hundreds of unrelated calls. Check local references to this
            // implementation before spending the budget on other files.
            let referenced = known.contains(&(doc.uri.as_str(), line, col));
            let local = doc.uri == documents[0].uri
                || (multi_file && self.siblings.iter().any(|n| n.file_path == doc.relative));
            pending.push((
                (!referenced, !local),
                doc,
                line,
                col,
                call.file_path.as_str(),
                index,
            ));
        }
        // Schedule one request per token, not per edge. A later sibling
        // may be the one with a matching receiver. Only the order changes.
        // Attribution below still requires an exact provider answer.
        let prioritize = self.siblings.is_empty() && pending.len() > MAX_CHECKS;
        let mut hinted = HashSet::new();
        if !python
            && !self.siblings.is_empty()
            && !self.definition_only
            && pending.len() > MAX_CHECKS
        {
            for (&(path, line, col, target), &i) in &links {
                if self.edges[i].metadata.as_ref().is_some_and(|m| {
                    m.contains_key("ts_hint") || m.get("ts_lexical").is_some_and(|id| id == target)
                }) && self.siblings.iter().any(|n| n.id == target)
                {
                    hinted.insert((path, line, col));
                }
            }
        }
        pending.sort_by_key(|&(rank, _, line, col, path, index)| {
            let typed = prioritize
                && self.edges[index]
                    .metadata
                    .as_ref()
                    .is_some_and(|m| m.contains_key("ts_annotation") && m.contains_key("ts_hint"));
            // A different declaration file can have many unbound
            // homonyms. A receiver trail to a sibling outranks
            // locality alone, but never a reference.
            (rank.0, !hinted.contains(&(path, line, col)), rank.1, !typed)
        });
        let mut start = 0;
        let mut room = usize::MAX;
        if let Some(page) = &mut self.page {
            // Bind the cursor to the files actually opened and every
            // candidate coordinate in lookup order, independent of row IDs.
            let mut h = Sha256::new();
            for doc in documents {
                h.update(doc.relative.as_bytes());
                h.update([0]);
            }
            h.update([0]);
            for (_, _, line, col, path, _) in &pending {
                h.update(path.as_bytes());
                h.update([0]);
                h.update(line.to_be_bytes());
                h.update(col.to_be_bytes());
            }
            page.order = hex::encode(h.finalize());
            start = page.start.min(pending.len());
            room = page.room;
        }
        // The first sibling page checks the entire batch before the
        // display cutoff. Preserve the original presentation order even
        // when it differs from provider request order.
        let full_batch = !self.siblings.is_empty()
            && self
                .page
                .as_ref()
                .is_some_and(|p| p.start == 0 && p.skip == 0);
        let skip = self.page.as_ref().map_or(0, |page| page.skip);
        let mut offsets = HashMap::new();
        let mut scanned = 0;
        let mut matches = Vec::new();
        let width = self.name.encode_utf16().count() as u32;
        let target = &documents[0].uri;
        // An ordinary query has a single selected method. For a scoped
        // ambiguity, references are a priority hint only. Check each call
        // once and tie it to the one declaration the provider identified.
        let mut follow_up = Vec::new();
        for (slot, (_, doc, line, col, path, index)) in pending[start..].iter().copied().enumerate()
        {
            if skip.checked_shr(slot as u32).unwrap_or_default() & 1 != 0 {
                scanned += 1;
                continue;
            }
            if (!full_batch && report.matched >= room)
                || report.checked >= MAX_CHECKS
                || session
                    .review_deadline()
                    .is_none_or(|stop| std::time::Instant::now() >= stop)
            {
                break;
            }
            scanned += 1;
            report.checked += 1;
            let Some(response) = session.review_request(
                "textDocument/definition",
                json!({"textDocument":{"uri": doc.uri},"position":{"line":line,"character":col}}),
            ) else {
                report.unknown += 1;
                report.interrupted = true;
                break;
            };
            let Some(loc) = single_definition(&response) else {
                if response.is_null() || response.as_array().is_some_and(Vec::is_empty) {
                    *report.empty.get_or_insert(0) += 1;
                    let has_hint = |i: usize| {
                        self.edges[i]
                            .metadata
                            .as_ref()
                            .is_some_and(|m| m.contains_key("ts_hint"))
                    };
                    let hint = if self.siblings.is_empty() {
                        has_hint(index).then_some(index)
                    } else {
                        // The query is per token, but only one sibling can own
                        // its annotation. The first edge may point elsewhere.
                        let mut hits = self.siblings.iter().filter_map(|n| {
                            links
                                .get(&(path, line, col, n.id.as_str()))
                                .copied()
                                .filter(|i| has_hint(*i))
                        });
                        hits.next().filter(|_| hits.next().is_none())
                    };
                    if let Some(i) = hint {
                        self.empty_edges.push((i, start + report.checked - 1));
                    } else if self.node_resolution.config.is_some() {
                        unresolved.push((*doc, line, col));
                    }
                }
                report.unknown += 1;
                continue;
            };
            let same_name = |pos: super::LspPosition| {
                loc.start_line == pos.line
                    && loc.end_line == pos.line
                    && loc.start_character == pos.character
                    && pos.character.checked_add(width) == Some(loc.end_character)
            };
            let accepts = |p: &DefinitionPositions, uri: &str| {
                !p.non_call
                    && loc.uri == uri
                    && (same_name(p.name) || p.function.is_some_and(same_name))
            };
            if self.siblings.is_empty() {
                if !accepts(&selected, target) {
                    report.other += 1;
                    if self.example_limit != 0
                        && loc.start_line == loc.end_line
                        && loc.start_character.checked_add(width) == Some(loc.end_character)
                    {
                        let mut opened = documents.iter().filter(|d| d.uri == loc.uri);
                        if let Some(dest) = opened.next().filter(|_| opened.next().is_none()) {
                            self.alternatives.push(Alternative {
                                caller: path.to_owned(),
                                call: (line, col),
                                file: dest.relative.clone(),
                                name: (loc.start_line, loc.start_character),
                            });
                        }
                    }
                    continue;
                }
            } else {
                // Equal positions in two files are common. A definition must
                // identify one exact URI and name span in a verified document.
                let mut exact =
                    self.destinations
                        .iter()
                        .zip(self.siblings)
                        .filter_map(|((id, p), n)| {
                            let dest = files.get(n.file_path.as_str())?;
                            accepts(p, &dest.uri).then_some(*id)
                        });
                let Some(id) = exact.next() else {
                    report.other += 1;
                    continue;
                };
                if exact.next().is_some() {
                    report.unknown += 1;
                    continue;
                }
                let i = if self.definition_only {
                    let mut site = self.edges[index].clone();
                    site.target = id.to_owned();
                    self.recovered.push(site);
                    self.recovered.len() - 1
                } else if let Some(&i) = links.get(&(doc.relative.as_str(), line, col, id)) {
                    i
                } else {
                    report.other += 1;
                    continue;
                };
                if full_batch {
                    offsets.insert(i, slot);
                }
                self.matched_edges.push(i);
            }
            let Some(end_character) = col.checked_add(width) else {
                report.unknown += 1;
                continue;
            };
            matches.push(LspLocation {
                uri: doc.uri.clone(),
                start_line: line,
                start_character: col,
                end_line: line,
                end_character,
            });
            if implementations {
                follow_up.push((path, doc.uri.as_str(), line, col));
            }
            report.matched += 1;
        }
        let end = start + scanned;
        let previously_seen = skip.checked_shr(scanned as u32).unwrap_or(0).count_ones() as usize;
        report.skipped += (pending.len() - end).saturating_sub(previously_seen);
        // Check the whole batch for stronger matches before spending any
        // slots on hints. If there were none, resume at the first typed
        // token that did not fit and verify it again. Never replay a hit.
        let resume = if report.matched == 0 && self.page.as_ref().is_some_and(|p| p.include_hints) {
            self.empty_edges.get(room).map_or(end, |&(_, at)| at)
        } else {
            end
        };
        // The unsuccessful request counts as checked/unknown in this
        // response, but it must be the next lookup on resumption.
        // Only advance the cursor across completed requests.
        let completed = scanned - usize::from(report.interrupted);
        if let Some(page) = self.page.as_mut().filter(|_| self.siblings.is_empty()) {
            // A static-only first page may have used every available slot.
            // Never emit an unchanged continuation on a provider failure.
            let retry = resume.min(start + completed);
            if retry < pending.len() && (retry > start || room == 0) {
                page.next = Some(retry);
            }
        }
        // TypeScript can navigate to a single definition on a union
        // receiver, even when both classes supply an implementation.
        // Ask only for already matched tokens, after all definition calls.
        // No further graph edges or unverified endpoints come from this.
        let mut available = !report.interrupted;
        for (path, uri, line, col) in follow_up {
            let mut status = "unknown";
            if available {
                match session.review_request(
                    "textDocument/implementation",
                    json!({"textDocument":{"uri":uri},"position":{"line":line,"character":col}}),
                ) {
                    Some(value) => {
                        status = implementation_count(&value);
                        if !python && status == "multiple" {
                            if let Some(lines) = self.sibling_lines(&value, target, width) {
                                self.sibling_implementations
                                    .insert((path, line, col), lines);
                            }
                        }
                    }
                    None => available = false,
                }
            }
            self.implementations.insert((path, line, col), status);
        }
        self.matched_edges.sort_unstable();
        if python {
            // Round robin over verified declarations only. A common
            // spelling in one class cannot crowd another off the page.
            let mut counts = HashMap::new();
            let mut ranked = self
                .matched_edges
                .iter()
                .map(|&i| {
                    let n = counts
                        .entry(&self.sibling_match(i).target)
                        .or_insert(0usize);
                    *n += 1;
                    (*n, i)
                })
                .collect::<Vec<_>>();
            ranked.sort_unstable();
            self.matched_edges = ranked.into_iter().map(|(_, i)| i).collect();
        } else if full_batch && room > 0 && self.matched_edges.len() > room {
            self.matched_edges = spread_verified(&self.matched_edges, room, |i| {
                let site = self.sibling_match(i);
                (site.target.as_str(), site.file_path.as_str())
            });
        }
        if !self.siblings.is_empty() {
            if let Some(page) = self.page.as_mut().filter(|_| completed > 0) {
                // Remember checked negatives and the matches actually shown.
                // Recheck unshown positives in a new session on continuation.
                page.unchecked =
                    (pending.len() - start - completed).saturating_sub(previously_seen);
                page.overflow = self.matched_edges.len().saturating_sub(room);
                let next = if full_batch {
                    let mut done = u64::MAX >> (MAX_CHECKS - completed);
                    for index in self.matched_edges.iter().skip(room) {
                        done &= !(1u64 << offsets[index]);
                    }
                    let advance = done.trailing_ones();
                    page.skip = done.checked_shr(advance).unwrap_or(0);
                    start + advance as usize
                } else {
                    page.skip = skip.checked_shr(completed as u32).unwrap_or(0);
                    start + completed
                };
                page.next =
                    (next < pending.len() && (next > start || page.skip != skip)).then_some(next);
            }
        }
        // Only an explicit empty definition for this token permits a
        // type hint. The next page can contain a conflicting definition.
        // Select the checked prefix before restoring source order.
        if resume < end {
            self.empty_edges.truncate(room);
        }
        self.empty_edges.sort_unstable();
        let mut spare = MAX_CHECKS - report.checked;
        if !multi_file
            && report.all_empty()
            && report.checked < MAX_CHECKS
            && start == 0
            && matches!(
                documents[0].language,
                crate::types::Language::TypeScript | crate::types::Language::Tsx
            )
        {
            self.import_check =
                self.check_import(session, &files, &documents[0].relative, &mut available);
            spare = spare.saturating_sub(1);
        }
        if available && !unresolved.is_empty() {
            // Keep the ordinary lookup ceiling, never reclassify a project
            // answer, and leave the original hint page and cursor untouched.
            self.node_resolution.eligible = unresolved.len();
            unresolved.truncate(spare.min(self.example_limit).min(8));
            self.node_resolution.run(
                session,
                initialize,
                documents,
                selected.name,
                width,
                &unresolved,
            );
        }
        *locations = matches;
        self.checks = Some(report);
    }

    // A file navigation result can explain a missing definition without
    // turning an import into a call. Use one spare slot after the entire
    // call batch. Do not request or report arbitrary destinations.
    fn check_import(
        &self,
        session: &mut LspSession,
        files: &HashMap<&str, &LspDocument>,
        selected: &str,
        available: &mut bool,
    ) -> Option<DirectoryNavigation> {
        use crate::indexer::ts_receiver::typed;
        use crate::types::Language;
        let (caller, index, dir, at, name) = self.partial_hints().find_map(|e| {
            let (file, dir, at, name) = typed::directory_hint(e, selected)?;
            let caller = files.get(e.file_path.as_str())?;
            let index = files.get(file.as_str())?;
            (caller.source.len() <= 64 * 1024
                && matches!(caller.language, Language::TypeScript | Language::Tsx))
            .then_some((caller, index, dir, at, name))
        })?;
        if session.remaining().ok()? < Duration::from_millis(500) {
            return None;
        }
        let tree = super::CodeParser::new()
            .parse(&caller.source, caller.language)
            .ok()?;
        let root = tree.root_node();
        if root.has_error() || root.descendant_count() > 15000 {
            return None;
        }
        let (spec, offset) =
            typed::import_token(root, &caller.source, &caller.relative, &dir, at, &name)?;
        let p = super::lsp_position_at_byte(&caller.source, offset)?;
        let uri = index
            .uri
            .strip_suffix("/index.ts")
            .or_else(|| index.uri.strip_suffix("/index.tsx"))?;
        // Only a completed response permits subsequent optional checks.
        // Leave the time reserved for validating the primary response.
        if session.remaining().ok()? < Duration::from_millis(400) {
            return None;
        }
        *available = false;
        let result = session.import_request(json!({
            "textDocument": {"uri": caller.uri},
            "position": {"line": p.line, "character": p.character}
        }))?;
        *available = true;
        let found = single_definition(&result)?;
        if found.uri != uri {
            return None;
        }
        Some(DirectoryNavigation {
            caller: caller.relative.clone(),
            line: p.line + 1,
            column: p.character,
            module: spec.to_owned(),
            index_file: index.relative.clone(),
        })
    }
}

#[cfg(test)]
mod spread_tests {
    use super::{spread_verified, MAX_CHECKS};
    use std::collections::HashSet;

    #[test]
    fn spread_is_a_permutation_and_maximizes_destinations_then_file_pairs() {
        let indices = (0..MAX_CHECKS).map(|i| i * 5 + 1).collect::<Vec<_>>();
        let names = [
            ("a", "x"),
            ("b", "x"),
            ("a", "y"),
            ("a", "z"),
            ("b", "u"),
            ("c", "x"),
        ];
        for offset in [0, 1, 11, 40, 54] {
            let key = |index: usize| names[((index - 1) / 5).saturating_sub(offset) % names.len()];
            for cap in 1..=MAX_CHECKS {
                let mut ordered = spread_verified(&indices, cap, key);
                assert!(ordered[..cap].is_sorted() && ordered[cap..].is_sorted());
                let first = ordered[..cap]
                    .iter()
                    .map(|&i| key(i))
                    .collect::<HashSet<_>>();
                assert_eq!(first.len(), cap.min(names.len()));
                assert_eq!(
                    first.iter().map(|k| k.0).collect::<HashSet<_>>().len(),
                    cap.min(3)
                );
                ordered.sort_unstable();
                assert_eq!(ordered, indices);
            }
        }
        let same = |_| ("a", "x");
        assert_eq!(spread_verified(&indices, 5, same), indices);
    }
}
