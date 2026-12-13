//! Call spelling lookup. A syntactic match is not a dispatch decision.
use std::fmt::Write;

use super::{header, CodeFacts, CodeFactsError, Result, DEFAULT_BYTES, MAX_BYTES, MIN_BYTES};
use crate::service::is_ascii_identifier;

const MAX_ROWS: usize = 256;
const FOOTER: usize = 128;
const LINE_BYTES: usize = 320;

// Keep quotes and Unicode readable without replaying terminal escapes.
fn printable(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
        if out.len() > LINE_BYTES {
            break;
        }
    }
    out
}

impl CodeFacts {
    pub(crate) fn call_sites(
        &self,
        names: &[String],
        prefix: Option<&str>,
        max_bytes: Option<usize>,
    ) -> Result<String> {
        if !(1..=8).contains(&names.len())
            || names
                .iter()
                .any(|n| n.len() > 128 || !is_ascii_identifier(n))
        {
            return Err(CodeFactsError::Mcp(
                "call_names requires 1 to 8 bare ASCII identifiers of up to 128 bytes".into(),
            ));
        }
        let budget = max_bytes.unwrap_or(DEFAULT_BYTES);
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
        let rows = self
            .store
            .named_call_lines(names, prefix.as_deref(), MAX_ROWS + 1)?;
        let mut out = header(&freshness, budget);
        out.push_str("Indexed call candidates (tree-sitter), one per name, owner and line. > marks the Python name where recorded, otherwise the expression start. Indented lines are context. Check receivers and multiline expressions. May include annotations, macros or constructors and miss aliases or runtime calls. Test labels indicate scope only.\n");
        if out.len() + FOOTER > budget {
            return Err(CodeFactsError::Mcp(
                "max_bytes too small for repository metadata".into(),
            ));
        }
        // Use a dense list for common names. Never split a record across the byte boundary.
        let nearby = rows.len() <= budget / 420;
        let mut shown = 0;
        let mut clipped = 0;
        'files: for group in rows.chunk_by(|a, b| a.path == b.path) {
            let first = &group[0];
            let path = &first.path;
            let file = self.exploration_source(path, Some(&first.hash))?;
            let lines: Vec<_> = file.text.split('\n').collect();
            for (index, row) in group.iter().enumerate() {
                if shown == MAX_ROWS {
                    break 'files;
                }
                let mut block = String::new();
                if index == 0 {
                    writeln!(block, "\n{}  sha256={}", path.escape_debug(), file.hash).unwrap();
                }
                write!(block, "@ {}  {}", row.line, row.name).unwrap();
                if let Some(owner) = &row.owner {
                    write!(
                        block,
                        " | {}{} L{}-{}",
                        if row.is_test { "test " } else { "" },
                        owner.escape_debug(),
                        row.start,
                        row.end
                    )
                    .unwrap();
                }
                block.push('\n');
                let mut cut = 0;
                let line = row.line as usize;
                if line == 0 || line > lines.len() {
                    return Err(CodeFactsError::Other(
                        "call line outside current source".into(),
                    ));
                }
                // Include an adjacent guard, receiver setup or assertion when it fits.
                let first = if nearby && line > 1 { line - 1 } else { line };
                let last = if nearby {
                    (line + 1).min(lines.len())
                } else {
                    line
                };
                for i in first..=last {
                    let text = lines[i - 1].trim();
                    // Do not repeat adjacent matches or present a same-name
                    // comment or property read as another occurrence.
                    if i != line
                        && (text.is_empty() || names.iter().any(|name| text.contains(name)))
                    {
                        continue;
                    }
                    let marker = if i == line { ">" } else { " " };
                    let text = printable(text);
                    if text.len() > LINE_BYTES {
                        let mut end = LINE_BYTES;
                        while !text.is_char_boundary(end) {
                            end -= 1;
                        }
                        writeln!(block, "{marker}{i}: {}… [clipped]", &text[..end]).unwrap();
                        cut += 1;
                    } else {
                        writeln!(block, "{marker}{i}: {text}").unwrap();
                    }
                }
                if out.len() + block.len() + FOOTER > budget {
                    break 'files;
                }
                out.push_str(&block);
                shown += 1;
                clipped += cut;
            }
        }
        let overflow = rows.len() > MAX_ROWS;
        let suffix = if shown < rows.len() {
            "truncated, narrow path_prefix or names"
        } else {
            "end of indexed matches"
        };
        writeln!(
            out,
            "Shown {shown}/{}{} call lines | {clipped} clipped excerpts | {suffix}",
            rows.len(),
            if overflow { "+" } else { "" }
        )
        .unwrap();
        Ok(out)
    }
}
