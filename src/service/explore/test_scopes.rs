//! A word conjunction within one test-associated definition, independent of call edges.
use super::{
    header, source_span, CodeFacts, CodeFactsError, Result, DEFAULT_BYTES, MAX_BYTES, MIN_BYTES,
};
use std::fmt::Write;

const MAX_SCOPES: usize = 8192;
const FOOTER: usize = 200;

fn contains_all(body: &str, terms: &[String]) -> bool {
    let mut found = 0_u16;
    for token in body.split(|c: char| !c.is_alphanumeric() && c != '_') {
        if token.is_empty() {
            continue;
        }
        for (i, term) in terms.iter().enumerate() {
            if found & (1 << i) == 0
                && (term.eq_ignore_ascii_case(token)
                    || token.split('_').any(|part| part.eq_ignore_ascii_case(term)))
            {
                found |= 1 << i;
            }
        }
        if found == (1 << terms.len()) - 1 {
            return true;
        }
    }
    false
}

impl CodeFacts {
    pub(crate) fn test_scopes(
        &self,
        terms: &[String],
        prefix: Option<&str>,
        max_bytes: Option<usize>,
        list_only: bool,
    ) -> Result<String> {
        if !(1..=8).contains(&terms.len())
            || terms.iter().any(|t| {
                !(1..=128).contains(&t.len())
                    || !t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            })
        {
            return Err(CodeFactsError::Mcp(
                "test_terms expects 1 to 8 words of 1 to 128 ASCII letters, digits or underscores"
                    .into(),
            ));
        }
        let budget = max_bytes.unwrap_or(if list_only { 9000 } else { DEFAULT_BYTES });
        if !(MIN_BYTES..=MAX_BYTES).contains(&budget) {
            return Err(CodeFactsError::Mcp(format!(
                "max_bytes must be between {MIN_BYTES} and {MAX_BYTES}"
            )));
        }
        let prefix = prefix
            .map(|p| self.normalized_path_prefix(p))
            .transpose()?
            .flatten();
        let freshness = self.refresh()?;
        let _read = self.store.read_scope()?;
        let mut nodes = self
            .store
            .test_definitions(prefix.as_deref(), MAX_SCOPES + 1)?;
        let first_skipped = nodes.get(MAX_SCOPES).map(|n| {
            format!(
                "Scan limit: truncated before {}:{}. Later definitions not checked.\n",
                n.file_path.escape_debug(),
                n.start_line
            )
        });
        nodes.truncate(MAX_SCOPES);
        let mut out = header(&freshness, budget);
        out.push_str("Test-associated functions containing all words. Lexical only, including strings, comments and helper code. Verify assertions and dispatch. Absence does not rule out coverage.\n");
        if let Some(msg) = &first_skipped {
            out.push_str(msg);
        }
        if out.len() + FOOTER > budget {
            return Err(CodeFactsError::Mcp(
                "max_bytes too small for repository metadata".into(),
            ));
        }
        let mut hits = 0;
        let mut shown = 0;
        let mut complete = 0;
        let mut gaps = 0;
        for group in nodes.chunk_by(|a, b| a.file_path == b.file_path) {
            let path = &group[0].file_path;
            let hash = self
                .store
                .get_file_hash(path)?
                .ok_or_else(|| CodeFactsError::Other("test source hash missing".into()))?;
            let source = self.exploration_source(path, Some(&hash))?;
            let lines: Vec<_> = source.text.split('\n').collect();
            let mut listed_path = false;
            for node in group {
                let Some(body) =
                    source_span(&lines, node.start_line, node.end_line, Some(node.columns))
                else {
                    gaps += 1;
                    continue;
                };
                if !contains_all(&body, terms) {
                    continue;
                }
                hits += 1;
                if list_only {
                    let label = if listed_path {
                        String::new()
                    } else {
                        format!("\n## {}\n", path.escape_debug())
                    };
                    let location = format!(
                        "{}-{} | {}\n",
                        node.start_line,
                        node.end_line,
                        node.name.escape_debug()
                    );
                    // Admit the heading atomically with the first range.
                    if out.len() + label.len() + location.len() + FOOTER <= budget {
                        out.push_str(&label);
                        out.push_str(&location);
                        listed_path = true;
                        shown += 1;
                    }
                    continue;
                }
                let title = format!(
                    "\n## {}:{}-{} | {}\n",
                    path.escape_debug(),
                    node.start_line,
                    node.end_line,
                    node.name.escape_debug()
                );
                if out.len() + title.len() + FOOTER + 64 > budget {
                    continue;
                }
                shown += 1;
                out.push_str(&title);
                let anchor = out.len();
                let mut omitted = false;
                for (index, line) in body.split('\n').enumerate() {
                    write!(out, "{}: ", node.start_line as usize + index).unwrap();
                    for c in line.chars() {
                        if c.is_control() && c != '\t' {
                            out.extend(c.escape_default());
                        } else {
                            out.push(c);
                        }
                        if out.len() + FOOTER > budget {
                            break;
                        }
                    }
                    out.push('\n');
                    if out.len() + FOOTER > budget {
                        omitted = true;
                        out.truncate(anchor);
                        out.push_str("[body omitted for budget, read the cited range]\n");
                        break;
                    }
                }
                if !omitted {
                    complete += 1;
                }
            }
        }
        let status = if list_only && shown < hits {
            "output truncated, narrow with path_prefix"
        } else if !list_only && complete < hits {
            "output truncated, use cited ranges or narrow the search"
        } else if first_skipped.is_some() || gaps > 0 {
            "incomplete scan"
        } else {
            "end of indexed matches"
        };
        let detail = if list_only {
            "locations only".to_owned()
        } else {
            format!("{complete} complete")
        };
        writeln!(out, "Scanned {} scopes | {gaps} invalid spans | {hits} matches | {shown} cited | {detail} | {status}",nodes.len()).unwrap();
        Ok(out)
    }
}
