//! Find literal key positions hidden by an overlapping owner. Use the same
//! verified files as ordinary recall, including a joined name on split queries. Never infer the object used at a read.
use super::{source_role, spelling, Excerpt, HashMap, Language, Source, SourceMatch};
use crate::graph::store::split_identifier;
use crate::indexer::CodeParser;
use tree_sitter::Tree;

const LABEL: &str = "property initializer (lexical)";
const VALUE: &str = "property access (same spelling, receiver unverified)";
const MAX_BYTES: usize = 512 * 1024;
const MAX_PARSES: usize = 48;
const MAX_RESULTS: usize = 64;

struct Key<'a> {
    terms: Vec<&'a str>,
    exact: bool,
}

impl<'a> Key<'a> {
    fn new(query: &'a str) -> Option<Self> {
        let q = query.trim();
        if !(3..=128).contains(&q.len()) {
            return None;
        }
        let terms: Vec<_> = q.split_ascii_whitespace().collect();
        let exact = terms.len() == 1;
        (terms.len() <= 6
            && terms.iter().all(|s| spelling::bare(s))
            && (exact || terms.iter().filter(|s| s.len() >= 2).count() >= 2))
            .then_some(Self { terms, exact })
    }

    fn matches(&self, word: &str) -> bool {
        if self.exact {
            return self.terms[0] == word;
        }
        if !word
            .get(..self.terms[0].len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(self.terms[0]))
        {
            return false;
        }
        let expanded = split_identifier(word);
        let mut parts = expanded.split_whitespace().skip(1);
        self.terms
            .iter()
            .all(|t| parts.next().is_some_and(|p| p.eq_ignore_ascii_case(t)))
            && parts.next().is_none()
    }
}

fn tokens<'a>(
    row: &'a str,
    key: &'a Key<'_>,
    access: bool,
) -> impl Iterator<Item = (usize, usize)> + 'a {
    let bytes = row.as_bytes();
    let mut offset = 0;
    std::iter::from_fn(move || {
        while offset < bytes.len() {
            let start = offset;
            while offset < bytes.len()
                && (bytes[offset].is_ascii_alphanumeric() || matches!(bytes[offset], b'_' | b'$'))
            {
                offset += 1;
            }
            if start == offset {
                offset += 1;
                continue;
            }
            // Both ends of a nonempty ASCII run are UTF-8 boundaries.
            if offset - start > 128 || !key.matches(&row[start..offset]) {
                continue;
            }
            if access {
                if row[..start].trim_end().ends_with('.') {
                    return Some((start, offset));
                }
                continue;
            }
            let tail = row[offset..].trim_start_matches(['\'', '"']).trim_start();
            // A colon alone can also introduce an annotation or a rename.
            if tail.starts_with([':', '=', '?', '!']) {
                return Some((start, offset));
            }
        }
        None
    })
}

fn initializer(tree: &Tree, start: usize, end: usize) -> Option<usize> {
    let mut name = tree
        .root_node()
        .named_descendant_for_byte_range(start, end)?;
    if name.byte_range() != (start..end) {
        return None;
    }
    match name.kind() {
        "property_identifier" => {}
        "string_fragment" => {
            let s = name.parent()?;
            if s.kind() != "string" || s.start_byte() + 1 != start || s.end_byte() != end + 1 {
                return None;
            }
            name = s;
        }
        _ => return None,
    }
    let parent = name.parent()?;
    let field = match parent.kind() {
        "pair" => "key",
        "field_definition" => "property",
        "public_field_definition" => "name",
        _ => return None,
    };
    if parent.child_by_field_name(field) != Some(name) || parent.has_error() {
        return None;
    }
    let value = parent.child_by_field_name("value")?;
    (!value.is_missing()).then_some(value.start_position().row)
}

// Only immediate value contexts. A dotted call target, assignment target,
// update or delete does not qualify. A read by spelling is not a binding.
fn value_site(tree: &Tree, start: usize, end: usize) -> bool {
    let Some(name) = tree.root_node().named_descendant_for_byte_range(start, end) else {
        return false;
    };
    if name.byte_range() != (start..end) || name.kind() != "property_identifier" {
        return false;
    }
    let Some(member) = name.parent() else {
        return false;
    };
    if member.kind() != "member_expression" || member.child_by_field_name("property") != Some(name)
    {
        return false;
    }
    let Some(parent) = member.parent().filter(|n| !n.has_error()) else {
        return false;
    };
    match parent.kind() {
        "binary_expression" | "return_statement" | "arguments" | "ternary_expression" => true,
        "variable_declarator" | "pair" | "switch_case" => {
            parent.child_by_field_name("value") == Some(member)
        }
        "assignment_expression" => parent.child_by_field_name("right") == Some(member),
        "arrow_function" => parent.child_by_field_name("body") == Some(member),
        _ => false,
    }
}

fn value_examples(
    key: &Key<'_>,
    hits: &[SourceMatch],
    sources: &HashMap<String, Source>,
    found: &mut Vec<Excerpt>,
) {
    let mut paths = std::collections::HashSet::new();
    let mut remaining = 256 * 1024;
    let mut scans = 2 * 1024 * 1024;
    let mut parses = 8;
    let target = found.len() + 4;
    for hit in hits {
        if parses == 0 || found.len() >= target {
            break;
        }
        let path = &hit.file_path;
        if !paths.insert(path) {
            continue;
        }
        let Some(lang) = script(path) else {
            continue;
        };
        let Some(src) = sources
            .get(path)
            .map(|s| s.text.as_str())
            .filter(|s| s.len() <= remaining && s.len() <= scans)
        else {
            continue;
        };
        scans -= src.len();
        if key.exact && !src.contains(key.terms[0]) {
            continue;
        }
        let mut tree = None;
        let mut offset = 0;
        for (i, raw) in src.split_inclusive('\n').enumerate() {
            let base = offset;
            offset += raw.len();
            if raw.len() > 512 || !raw.contains('.') || (key.exact && !raw.contains(key.terms[0])) {
                continue;
            }
            let line = i as u32 + 1;
            for (a, b) in tokens(raw, key, true) {
                let parsed = tree.get_or_insert_with(|| {
                    remaining -= src.len();
                    parses -= 1;
                    CodeParser::new().parse(src, lang).ok()
                });
                if parsed
                    .as_ref()
                    .is_some_and(|t| value_site(t, base + a, base + b))
                {
                    found.push(Excerpt {
                        path: path.clone(),
                        start: line,
                        end: line,
                        focus: line,
                        reason: VALUE.into(),
                        node_id: None,
                    });
                    if found.len() >= target {
                        return;
                    }
                    break;
                }
            }
        }
    }
}

pub(super) fn collect(
    query: &str,
    hits: &[SourceMatch],
    sources: &HashMap<String, Source>,
) -> Vec<Excerpt> {
    let mut found = Vec::new();
    let Some(key) = Key::new(query) else {
        return found;
    };
    let mut seen = std::collections::HashSet::new();
    let mut remaining = MAX_BYTES;
    let mut files = MAX_PARSES;
    let mut scan_bytes = 2 * 1024 * 1024;
    for hit in hits {
        let path = &hit.file_path;
        if files == 0 || found.len() == MAX_RESULTS {
            break;
        }
        if !seen.insert(path) {
            continue;
        }
        let Some(lang) = script(path) else {
            continue;
        };
        let Some(src) = sources
            .get(path)
            .map(|s| s.text.as_str())
            .filter(|s| s.len() <= remaining && s.len() <= scan_bytes)
        else {
            continue;
        };
        scan_bytes -= src.len();
        if key.exact && !src.contains(key.terms[0]) {
            continue;
        }
        let mut tree = None;
        let mut base = 0;
        let mut previous: &str = "";
        for (i, raw) in src.split_inclusive('\n').enumerate() {
            let line = i as u32 + 1;
            let start = base;
            base += raw.len();
            if raw.len() <= 1024
                && (!key.exact || raw.contains(key.terms[0]))
                && raw.contains([':', '='])
            {
                for (a, b) in tokens(raw, &key, false) {
                    let parsed = tree.get_or_insert_with(|| {
                        remaining -= src.len();
                        files -= 1;
                        CodeParser::new().parse(src, lang).ok()
                    });
                    if let Some(value_line) = parsed
                        .as_ref()
                        .and_then(|t| initializer(t, start + a, start + b))
                    {
                        let comment = previous.trim_start();
                        let with_note = comment.len() <= 240
                            && (comment.starts_with("//")
                                || comment.starts_with("/*")
                                || comment.starts_with('*'));
                        found.push(Excerpt {
                            path: path.clone(),
                            start: line - u32::from(with_note),
                            end: (value_line as u32 + 1).min(line + 2),
                            focus: line,
                            reason: LABEL.into(),
                            node_id: None,
                        });
                        if found.len() == MAX_RESULTS {
                            return found;
                        }
                        break;
                    }
                }
            }
            previous = raw;
        }
    }
    if !found.is_empty() {
        value_examples(&key, hits, sources, &mut found);
    }
    found
}

pub(super) fn joined(query: &str) -> Option<String> {
    let key = Key::new(query)?;
    (!key.exact && key.terms.len() <= 4).then(|| key.terms.concat().to_ascii_lowercase())
}

pub(super) fn script(path: &str) -> Option<Language> {
    if source_role(path) != "implementation" {
        return None;
    }
    CodeParser::detect_language(path).filter(|lang| {
        matches!(
            lang,
            Language::JavaScript | Language::Jsx | Language::TypeScript | Language::Tsx
        )
    })
}

// Use the same budget for every key. Keep full lines and group adjacent
// initializer positions, leaving the normal owner ranking and graph intact.
pub(super) fn render(
    output: &mut String,
    entries: &[Excerpt],
    sources: &HashMap<String, Source>,
    budget: usize,
) {
    use std::fmt::Write as _;
    const LIMIT: &str = "Property limit reached. Use a path prefix to narrow the search.\n";
    let allowance =
        (budget / 4).min(budget.saturating_sub(
            output.len() + super::CARD_FOOTER.len() + super::card_omission(36).len(),
        ));
    if entries.is_empty() || allowance < LIMIT.len() {
        return;
    }
    let cap = output.len() + allowance - LIMIT.len();
    let mut rest = entries;
    while let Some(first) = rest.first() {
        let count = rest.partition_point(|e| e.path == first.path && e.reason == first.reason);
        let (group, tail) = rest.split_at(count);
        rest = tail;
        let lines: Vec<_> = sources[&first.path].text.split('\n').collect();
        let header = format!(
            "\n## {}:{}-{} | {}\n[preview] matching lines only\n",
            first.path,
            first.start,
            group.iter().map(|e| e.end).max().unwrap_or(first.end),
            first.reason
        );
        let mut last = 0;
        for entry in group {
            let mut block = String::new();
            if last == 0 {
                block.push_str(&header);
            } else if entry.start > last + 1 {
                block.push_str("[... source lines omitted ...]\n");
            }
            for line in (last + 1).max(entry.start)..=entry.end {
                let row = lines[(line - 1) as usize];
                let _ = writeln!(block, "{line}: {}", row.strip_suffix('\r').unwrap_or(row));
            }
            if output.len() + block.len() > cap {
                output.push_str(LIMIT);
                return;
            }
            output.push_str(&block);
            last = last.max(entry.end);
        }
    }
    if entries.len() >= MAX_RESULTS || entries.iter().filter(|e| e.reason == VALUE).count() >= 4 {
        output.push_str(LIMIT);
    }
}
