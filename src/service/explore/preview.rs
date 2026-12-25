//! Pick representative lines for source previews. No relationship inference.
use super::Excerpt;
use crate::graph::retrieval::normalize_words;

#[derive(Default, Clone, Copy)]
struct Pick {
    line: u32,
    score: usize,
}

impl Pick {
    fn consider(&mut self, line: u32, score: usize) {
        if score > self.score {
            *self = Self { line, score };
        }
    }
}

// Guards can contain operations. Parentheses around a condition alone
// are not a reason to deprioritize other matching source lines.
fn work_in_condition(code: &str) -> bool {
    let test = code.trim_start_matches("} ").trim_start_matches("else ");
    let Some(rest) = ["if", "while", "for", "elif"].iter().find_map(|keyword| {
        test.strip_prefix(keyword)
            .filter(|s| s.starts_with([' ', '\t', '(']))
    }) else {
        return false;
    };
    rest.match_indices('(').any(|(i, _)| {
        let prefix = rest[..i].trim_end();
        prefix.ends_with(|c: char| c.is_alphanumeric() || c == '_')
    })
}

// Only a display preference. Do not classify a token as a verified call,
// write, or guard based on these string tests.
fn operation(code: &str) -> usize {
    if work_in_condition(code) {
        return 3;
    }
    if ["if ", "if(", "while ", "for ", "else ", "assert", "match "]
        .iter()
        .any(|s| code.starts_with(s))
    {
        return 0;
    }
    if code.contains('(') {
        3
    } else if code.contains(" = ") || code.contains(" := ") {
        2
    } else {
        0
    }
}

fn member_operation(text: &str) -> Option<&str> {
    text.split('.').skip(1).find_map(|rest| {
        let n = rest
            .bytes()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'$')
            .count();
        let tail = rest[n..].trim_start();
        (n > 0
            && (tail.starts_with('(')
                || tail.starts_with('=') && !tail.starts_with("==") && !tail.starts_with("=>")))
        .then_some(&rest[..n])
    })
}

// Use a small lexical preference only for the operation's own name.
// A verb may occur in a question as an agent noun ("reader", "writer").
// No stemming is applied to search recall or the indexed identifiers.
fn named_operation(name: &str, terms: &[String]) -> bool {
    name.len() >= 4
        && terms.iter().any(|q| {
            q.strip_suffix("er")
                .is_some_and(|stem| name.eq_ignore_ascii_case(stem))
                || q.strip_suffix('r')
                    .is_some_and(|stem| name.ends_with('e') && name.eq_ignore_ascii_case(stem))
        })
}

// An assigned or returned constructor is a useful cue in a creation
// question. Prefer a plain type to an indirect one with similar overlap.
// A throw or a comparison alone should not receive this extra slot.
fn creation_score(text: &str, coverage: usize) -> Option<usize> {
    let (lhs, rhs) = text.split_once("new ")?;
    let lhs = lhs.trim_end();
    let assigned = lhs
        .strip_suffix('=')
        .is_some_and(|s| !s.ends_with(['=', '!', '<', '>']));
    if !(lhs == "return" || assigned)
        || !rhs.starts_with(|x: char| x.is_alphabetic() || matches!(x, '_' | '$'))
    {
        return None;
    }
    let (name, _) = rhs.split_once('(')?;
    let direct = name
        .trim_end()
        .chars()
        .all(|x| x.is_alphanumeric() || matches!(x, '_' | '$'));
    Some(1 + coverage + 4 * usize::from(direct))
}

pub(super) fn landmarks(
    lines: &[&str],
    owner: &Excerpt,
    terms: &[String],
    share: usize,
    evidence: bool,
) -> Vec<u32> {
    let start = owner.start;
    let mut focus = Pick::default();
    let mut body = [Pick::default(); 2];
    let mut last_call = None;
    let mut member = Pick::default();
    let mut related_member = Pick::default();
    let mut created = Pick::default();
    let creation = evidence
        && terms.iter().any(|w| {
            matches!(
                w.as_str(),
                "new"
                    | "construct"
                    | "create"
                    | "instantiate"
                    | "constructor"
                    | "creates"
                    | "constructed"
            )
        });
    // query_terms caps task queries at 24 distinct words.
    let mut outside_signature = 0u32;

    for line in start..=owner.end {
        let row = lines[(line - 1) as usize];
        // Long single-line column fragments are handled separately.
        if row.len() > share {
            continue;
        }
        let text = row.trim();
        if text.is_empty() {
            continue;
        }
        let norm = normalize_words(text);
        let mut covered = 0_u32;
        let mut repeated = 0_u32;
        for word in norm.split_whitespace() {
            for (i, q) in terms.iter().take(u32::BITS as usize).enumerate() {
                if word == q || word.trim_start_matches('_') == q {
                    let bit = 1 << i;
                    repeated |= covered & bit;
                    covered |= bit;
                }
            }
        }
        let coverage = covered.count_ones() as usize;
        focus.consider(line, coverage);
        if line == start {
            outside_signature = !covered;
            continue;
        }
        if !evidence || ["//", "#", "/*", "* "].iter().any(|s| text.starts_with(s)) {
            continue;
        }
        let op = operation(text);
        if op == 3 {
            last_call = Some(line);
        }
        if op == 0 || terms.is_empty() {
            continue;
        }
        if creation && op == 3 {
            if let Some(score) = creation_score(text, coverage) {
                created.consider(line, score);
            }
        }
        // Prefer a literal operation spelled by the user over incidental
        // matches in its arguments. A compound member can still contribute
        // a distinct matching word (for example, "file" in openFile).
        if let Some(name) = member_operation(text) {
            let exact = terms.iter().any(|q| q.eq_ignore_ascii_case(name));
            if exact {
                member.consider(line, 3);
            } else if named_operation(name, terms) {
                related_member.consider(line, 2);
            } else if covered & outside_signature != 0
                && normalize_words(name).split_whitespace().any(|w| {
                    terms
                        .iter()
                        .enumerate()
                        .take(u32::BITS as usize)
                        .any(|(i, q)| outside_signature & (1 << i) != 0 && w == q)
                })
            {
                related_member.consider(line, 1);
            }
        }
        if coverage == 0 {
            continue;
        }
        // Words already in the signature are weaker discriminators for the body.
        let score = 2 * coverage
            + 2 * repeated.count_ones() as usize
            + op
            + 4 * (covered & outside_signature).count_ones() as usize;
        // Prefer the first and last equal matches so the second branch
        // still has a chance to appear in a tight preview.
        let mut candidate = Pick { line, score };
        for (i, p) in body.iter_mut().enumerate() {
            if candidate.score > p.score
                || i == 1 && candidate.score == p.score && candidate.line > p.line
            {
                std::mem::swap(p, &mut candidate);
            }
        }
    }
    // Keep the strongest literal hit even in prose. Use at most two
    // scored body locations and a few distinct operation names ahead of
    // another match with the same term.
    let mut anchors = vec![start];
    for p in [focus, body[0], member, created, related_member, body[1]] {
        if p.score > 0 && !anchors.contains(&p.line) {
            anchors.push(p.line);
        }
    }
    if focus.line == start && anchors.len() < 4 {
        if let Some(line) = last_call.filter(|line| !anchors.contains(line)) {
            anchors.push(line);
        }
    }
    anchors
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::retrieval::query_terms;
    fn picks(code: &str, query: &str, evidence: bool) -> Vec<u32> {
        let lines: Vec<_> = code.lines().collect();
        let owner = Excerpt {
            path: "lib.py".into(),
            start: 1,
            end: lines.len() as u32,
            focus: 1,
            node_id: None,
            reason: String::new(),
        };
        landmarks(&lines, &owner, &query_terms(query), 384, evidence)
    }
    #[test]
    fn ties_show_both_branches_and_deferred_cards_stay_focused() {
        let source = "def store(row):\n    db.save(row)\n    cache.save(row)\n    files.save(row)";
        assert_eq!(picks(source, "store row save", true), [1, 2, 4]);
        assert_eq!(picks(source, "store row save", false), [1]);
        assert_eq!(picks(source, "noMatches", true), [1]);
    }
    #[test]
    fn guards_can_carry_the_queried_operation() {
        for stmt in [
            "    if root.lookup(path) is not None:",
            "    if (current = root.lookup(path)) {",
            "    if h, ok := root.lookup(path); ok {",
            "    while root.lookup(path) {",
        ] {
            let s = format!(
                "fn process() {{\n    // lookup path\n    if (lookup && path) {{\n{stmt}\n    }}"
            );
            assert!(picks(&s, "lookup path", true).contains(&4), "{stmt}");
            assert!(!picks(&s, "lookup path", false).contains(&4));
        }
        assert!(!work_in_condition("if (active && ready) {"));
        assert!(!work_in_condition("for (let i = 0; i < size; ++i) {"));
    }

    #[test]
    fn exact_member_name_has_a_chance_even_when_the_arguments_are_noisy() {
        let source = "fn route(input: Event) {\n  a.open(parse, current, item)\n  while (end = cfg.inner.heading(src)) { }\n  s.start(item, current)\n  a.next(current, parse, item)\n}";
        assert!(picks(source, "parse heading item current", true).contains(&3));
        assert_eq!(member_operation("row.id = item"), Some("id"));
        assert_eq!(member_operation("row.id == item"), None);
        assert_eq!(member_operation("a.startVersion()"), Some("startVersion"));
        assert_eq!(member_operation("x.y => body"), None);
        assert_eq!(member_operation("s.数字 = false"), None);
    }
    #[test]
    fn distinct_actions_are_not_displaced_by_repeated_callbacks() {
        let s = "fn run(data) {\n  // reader create parse data\n  a.run(data)\n  x = new Stream(src)\n  y = x.parseInput(x)\n  a.run(data)\n  b.run(data)\n}";
        let a = picks(s, "create parse data run", true);
        assert!(a.contains(&4) && a.contains(&5));
        assert!(!picks(s, "reader parse data run", true).contains(&4));
        assert!(!picks(s, "reader create parse data run", false).contains(&4));
        assert!(named_operation("write", &query_terms("writer")));
        assert!(named_operation("read", &query_terms("reader")));
        assert!(!named_operation("get", &query_terms("getter")));
    }

    #[test]
    fn creation_cues_prefer_a_direct_assignment_and_skip_throws() {
        assert!(
            creation_score("return new Resource()", 0).unwrap()
                > creation_score("item = new registry.Active(x)", 1).unwrap()
        );
        for code in [
            "throw new Error()",
            "x == new Item()",
            "return new // Item",
            "x != new C()",
        ] {
            assert_eq!(creation_score(code, 1), None, "{code}");
        }
        let source =
            "create(data) {\n  check(data)\n  x = new C()\n  throw new Err()\n  check(data)\n}";
        let a = picks(source, "create data", true);
        assert!(a.contains(&3));
        assert!(!a.contains(&4));
    }

    #[test]
    fn private_spelling_is_only_a_whole_word_preference() {
        let source = "def store(row):\n    self._db.save(row)\n    self.__db.close()\n    self.backupdb.reset()\n    return row";
        let lines = picks(source, "db", true);
        assert_eq!(lines, [1, 2, 3]);
    }
}
