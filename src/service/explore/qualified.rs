//! Supplement broad search only for unambiguous method labels.
//! A name in a question is a locator, never evidence about dispatch.
use super::{
    detect_is_test_node, node_excerpt, simple_name, source_role, CodeFacts, NodeCatalog, NodeKind,
    Result, Source, MAX_QUERY_CHARS,
};
use std::collections::{BTreeSet, HashMap, HashSet};

const MAX_LABELS: usize = 4;

pub(super) fn labels(query: &str) -> Vec<&str> {
    // Do not turn the prefix of a long or escaped name into a label.
    let ident =
        |c: char| !c.is_ascii() || c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '.' | '\\');
    let mut out = Vec::new();
    let mut bounded = query
        .char_indices()
        .nth(MAX_QUERY_CHARS)
        .map_or(query, |(i, _)| &query[..i]);
    if query[bounded.len()..].starts_with(ident) {
        bounded = bounded.trim_end_matches(ident);
    }
    for word in bounded.split(|c| !ident(c)) {
        let word = word.strip_suffix('.').unwrap_or(word);
        if word.len() <= 128
            && word.contains('.')
            && word.split('.').all(simple_name)
            && !out.contains(&word)
        {
            out.push(word);
            if out.len() == MAX_LABELS {
                break;
            }
        }
    }
    out
}

// Adjacent case-sensitive code names are lexical clues as well. Keep the
// stronger dotted form separate, and do not guess at ordinary prose.
pub(super) fn paired_labels(query: &str) -> Vec<String> {
    fn owner(s: &str) -> bool {
        super::simple_name(s)
            && s.starts_with(|c: char| c.is_ascii_uppercase())
            && s.bytes().any(|b| b.is_ascii_lowercase())
    }
    fn method(s: &str) -> bool {
        super::simple_name(s)
            && s.starts_with(|c: char| c.is_ascii_lowercase())
            && s.bytes().any(|b| b.is_ascii_uppercase() || b == b'_')
    }
    let mut out = Vec::new();
    let mut prev = None;
    let bound = query
        .char_indices()
        .nth(MAX_QUERY_CHARS)
        .map_or(query.len(), |(i, _)| i);
    let mut bounded = &query[..bound];
    if query[bound..].starts_with(|c: char| !c.is_ascii_whitespace()) {
        bounded = bounded.trim_end_matches(|c: char| !c.is_ascii_whitespace());
    }
    for word in bounded.split_ascii_whitespace() {
        let op = word.strip_suffix("()").unwrap_or(word);
        if let Some(class) = prev.filter(|_| method(op)) {
            let label = format!("{class}.{op}");
            if label.len() <= 128 && !out.contains(&label) {
                out.push(label);
                if out.len() == MAX_LABELS {
                    break;
                }
            }
        }
        prev = owner(word).then_some(word);
    }
    out
}

impl CodeFacts {
    #[allow(clippy::too_many_arguments)] // Share the caller's source verification and graph snapshot.
    pub(super) fn supplement_qualified(
        &self,
        labels: &[&str],
        paired: bool,
        terms: &[String],
        scope: Option<&str>,
        catalog: &mut NodeCatalog,
        files: &BTreeSet<String>,
        shown: &HashSet<String>,
        hashes: &HashMap<String, String>,
        sources: &mut HashMap<String, Source>,
        room: usize,
    ) -> Result<String> {
        const HEADER: &str = "\nAdditional source for qualified names in the query (lexical)\n";
        // A supplement must leave all existing candidates and previews intact.
        if room < 768 {
            return Ok(String::new());
        }
        let mut extra = Vec::new();
        let mut gaps = Vec::new();
        for &label in labels {
            // Query at most two distinct ranges. A repeated declaration
            // must not privilege whichever file sorted first.
            let spans = self.store.named_definitions(label, scope, 2)?;
            let [span] = spans.as_slice() else {
                continue;
            };
            if !files.contains(&span.file_path)
                || !hashes.contains_key(&span.file_path)
                || source_role(&span.file_path) != "implementation"
            {
                continue;
            }
            catalog.load_files(&self.store, std::slice::from_ref(&span.file_path))?;
            let mut found = catalog.nodes.iter().filter(|n| {
                n.file_path == span.file_path
                    && n.qualified_name.as_deref() == Some(label)
                    && n.kind == NodeKind::Method
                    && n.start_line >= span.start_line
                    && n.end_line == span.end_line
                    && !detect_is_test_node(n)
            });
            let Some(node) = found.next() else {
                continue;
            };
            if found.next().is_some()
                || shown.contains(&node.id)
                || !self.load_exploration_source(&node.file_path, hashes, sources, &mut gaps)
            {
                continue;
            }
            if node.start_line > 0
                && node.end_line >= node.start_line
                && super::owner_source(
                    &sources[&node.file_path]
                        .text
                        .split('\n')
                        .collect::<Vec<_>>(),
                    node,
                )
                .is_some()
            {
                extra.push(node_excerpt(
                    node,
                    "implementation; exact qualified label".into(),
                ));
            }
        }
        if extra.is_empty() {
            return Ok(if gaps.is_empty() {
                String::new()
            } else {
                "Qualified source unavailable for this snapshot.\n".into()
            });
        }
        let seeds = extra.len();
        let related = if paired {
            extra
        } else {
            self.related_excerpts(extra, catalog, files, terms, hashes, sources, &mut gaps, 1)?
        };
        // Keep all explicit names before contextual additions. Every
        // neighbor still carries its own reason and source location.
        let cards = related
            .into_iter()
            .filter(|e| !shown.contains(&super::excerpt_key(e)))
            .take(seeds + 3)
            .map(|e| (e, false))
            .collect();
        let mut output = if paired {
            "\nAdditional source for adjacent type and method spellings (lexical, receiver unverified)\n".to_string()
        } else {
            HEADER.to_owned()
        };
        if !gaps.is_empty() {
            output.push_str("Some additional source could not be verified.\n");
        }
        // The main card footer covers both sections.
        let capacity = room + super::CARD_FOOTER.len();
        let delivered =
            super::render_cards(&mut output, cards, &catalog.nodes, terms, sources, capacity)?;
        if delivered == 0 {
            return Ok(String::new());
        }
        output.truncate(output.len() - super::CARD_FOOTER.len());
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn contiguous_pairs_are_case_sensitive_and_bounded() {
        assert_eq!(
            paired_labels(
                "One tryThis One tryThis Two getIt Three sendAll Four is_ok Five extraName"
            ),
            ["One.tryThis", "Two.getIt", "Three.sendAll", "Four.is_ok"]
        );
        assert_eq!(
            paired_labels("relay PacketQueue drainData extra"),
            ["PacketQueue.drainData"]
        );
        assert_eq!(paired_labels("Queue drain_all()"), ["Queue.drain_all"]);
        for q in [
            "Handler data",
            "Service.foo methodCall",
            "read Handler-data",
            "Handler 'getData'",
            "handler getData",
            "Handler getData!",
            "Handler() getData",
            "Handler 1send",
        ] {
            assert!(paired_labels(q).is_empty(), "{q}");
        }
        let long = format!(
            "{}Queue getDataSuffix",
            " ".repeat(MAX_QUERY_CHARS - "Queue getData".len())
        );
        assert!(paired_labels(&long).is_empty());
    }
    #[test]
    fn labels_are_bounded_and_never_prefixes_of_longer_names() {
        assert_eq!(
            labels("How does A.work() get to B.save? A.work!"),
            ["A.work", "B.save"]
        );
        assert_eq!(labels("Look at Nested.Child.run."), ["Nested.Child.run"]);
        assert_eq!(
            labels("Q.$a X.c B.a C.y D.z"),
            ["Q.$a", "X.c", "B.a", "C.y"]
        );
        for word in [
            "not-a-method",
            "one..two",
            "A.1",
            "A.bΩ",
            ".C.x",
            r"x\A.work",
        ] {
            assert!(labels(word).is_empty(), "{word}");
        }
        let s = format!(
            "{}Obj.workSuffix",
            " ".repeat(MAX_QUERY_CHARS - "Obj.work".len())
        );
        assert!(labels(&s).is_empty());
    }
}
