//! Exact spelling lookup. Keep alternatives separate from dispatch evidence.
use super::{
    header, source_span, CodeFacts, CodeFactsError, Result, DEFAULT_BYTES, MAX_BYTES, MIN_BYTES,
};
use crate::graph::store::DefinitionSpan;
use std::fmt::Write;

const PER_NAME: usize = 256;
const RANGE_LIMIT: usize = 64;

impl CodeFacts {
    pub(crate) fn definitions(
        &self,
        names: &[String],
        prefix: Option<&str>,
        max_bytes: Option<usize>,
    ) -> Result<String> {
        if !(1..=8).contains(&names.len())
            || names.iter().any(|n| {
                !(1..=128).contains(&n.len())
                    || n.split('.').any(|part| {
                        part.is_empty()
                            || !part.bytes().enumerate().all(|(i, b)| {
                                b.is_ascii_alphabetic()
                                    || matches!(b, b'_' | b'$')
                                    || (i > 0 && b.is_ascii_digit())
                            })
                    })
            })
        {
            return Err(CodeFactsError::Mcp("definition_names requires 1 to 8 bare or dot-qualified ASCII names of up to 128 bytes each ($ allowed)".into()));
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
        let mut out = header(&freshness, budget);
        out.push_str("Indexed definitions by spelling only. Verify receivers. For omitted locations or bodies, narrow path_prefix or read cited ranges.\n");
        // Reserve space for every name even when the first has hundreds of matches.
        let reserved: usize = names.iter().map(|n| n.len() + 52).sum();
        let Some(mut room) = budget.checked_sub(out.len() + reserved + 1) else {
            return Err(CodeFactsError::Mcp(
                "max_bytes too small for repository metadata".into(),
            ));
        };
        let groups = names
            .iter()
            .map(|n| {
                self.store
                    .named_definitions(n, prefix.as_deref(), PER_NAME + 1)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut listed = [0; 8];
        let mut complete = [0; 8];
        let mut directory = String::new();
        let mut bodies = String::new();
        // Unique hits first, then round-robin alternatives. Within each phase
        // reserve locations before attempting any whole source blocks.
        for unique in [true, false] {
            let mut selected = Vec::new();
            for j in 0..if unique { 1 } else { PER_NAME } {
                for (i, group) in groups.iter().enumerate() {
                    if (group.len() == 1) != unique {
                        continue;
                    }
                    let Some(row) = group.get(j) else {
                        continue;
                    };
                    let label = format!("[{}.{}]", i + 1, j + 1);
                    let line = format!(
                        "{label} {} {}:{}-{}\n",
                        row.name.escape_debug(),
                        row.file_path.escape_debug(),
                        row.start_line,
                        row.end_line
                    );
                    if line.len() <= room {
                        directory.push_str(&line);
                        room -= line.len();
                        listed[i] += 1;
                        selected.push((i, label, row));
                    }
                }
            }
            // Keep one verified source in memory for consecutive hits in a file.
            for batch in selected.chunk_by(|a, b| a.2.file_path == b.2.file_path) {
                if room < 80 {
                    break;
                }
                let path = &batch[0].2.file_path;
                let hash = self.store.get_file_hash(path)?.ok_or_else(|| {
                    CodeFactsError::Other("definition source hash missing".into())
                })?;
                let file = self.exploration_source(path, Some(&hash))?;
                let lines: Vec<_> = file.text.split('\n').collect();
                let mut syntax = None;
                for (i, label, row) in batch {
                    if room < 80 {
                        break;
                    }
                    // Dotted or parameterized decorators may have no outer index node.
                    // Only extend the verified body, never change the stored location.
                    let from = if names[*i].contains('.')
                        && path.ends_with(".py")
                        && file.text.contains('@')
                    {
                        let tree = match &syntax {
                            Some(tree) => tree,
                            None => syntax.insert(
                                crate::indexer::CodeParser::new()
                                    .parse(&file.text, crate::types::Language::Python)?,
                            ),
                        };
                        python_decorator_start(tree, row)
                    } else {
                        None
                    };
                    if let Some(block) = definition_block(label, row, &lines, &hash, room, from) {
                        room -= block.len();
                        bodies.push_str(&block);
                        complete[*i] += 1;
                    } else if unique
                        && names.len() == 1
                        && room >= 256
                        && row.file_path.ends_with(".py")
                    {
                        // No other requested location or whole body can lose space.
                        let mut rows =
                            self.store.functions_in_python_class(row, RANGE_LIMIT + 1)?;
                        trim_python_comments(&mut rows, &file.text, &lines)?;
                        append_function_ranges(&mut bodies, &rows, &hash, room);
                    }
                }
            }
        }
        for (i, (name, group)) in names.iter().zip(&groups).enumerate() {
            let count = group.len();
            let status = if count == 0 {
                " missing"
            } else if complete[i] < count {
                " truncated"
            } else {
                ""
            };
            let plus = if count > PER_NAME { "+" } else { "" };
            writeln!(
                out,
                "[{}] {name}: {count}{plus} | {} listed | {} bodies{status}",
                i + 1,
                listed[i],
                complete[i]
            )
            .unwrap();
        }
        out.push_str(&directory);
        out.push_str(&bodies);
        Ok(out)
    }
}

// The Python grammar can include trailing comment nodes in a suite. Check
// syntax only for ambiguous endings: a leading # can also be string content.
fn trim_python_comments(rows: &mut [DefinitionSpan], source: &str, lines: &[&str]) -> Result<()> {
    let mut tree = None;
    for row in rows.iter_mut().take(RANGE_LIMIT) {
        while row.end_line > row.start_line {
            let index = row.end_line as usize - 1;
            let Some(line) = lines.get(index) else { break };
            let text = line.trim_start();
            if !text.is_empty() {
                if !text.starts_with('#') {
                    break;
                }
                let parsed = match &tree {
                    Some(t) => t,
                    None => tree.insert(
                        crate::indexer::CodeParser::new()
                            .parse(source, crate::types::Language::Python)?,
                    ),
                };
                let start = tree_sitter::Point::new(index, line.len() - text.len());
                if parsed
                    .root_node()
                    .descendant_for_point_range(start, start)
                    .is_none_or(|n| n.kind() != "comment")
                {
                    break;
                }
            }
            row.end_line -= 1;
        }
    }
    Ok(())
}

fn append_function_ranges(out: &mut String, rows: &[DefinitionSpan], hash: &str, budget: usize) {
    if rows.is_empty() {
        return;
    }
    let heading = format!(
        "[1.1] indexed functions within range (nested included), body omitted, sha256={hash}"
    );
    let suffix = ", truncated";
    let mut rest = budget.saturating_sub(out.len() + heading.len() + suffix.len() + 1);
    let mut lines = String::new();
    let mut shown = 0;
    for row in rows.iter().take(RANGE_LIMIT) {
        let line = format!(
            "  {}-{} {}\n",
            row.start_line,
            row.end_line,
            row.name.escape_debug()
        );
        if line.len() > rest {
            break;
        }
        rest -= line.len();
        lines.push_str(&line);
        shown += 1;
    }
    out.push_str(&heading);
    if shown < rows.len() {
        out.push_str(suffix);
    }
    out.push('\n');
    out.push_str(&lines);
}

fn python_decorator_start(tree: &tree_sitter::Tree, row: &DefinitionSpan) -> Option<u32> {
    let start = tree_sitter::Point::new(
        row.start_line.checked_sub(1)? as usize,
        row.columns.0 as usize,
    );
    let end = tree_sitter::Point::new(
        row.end_line.checked_sub(1)? as usize,
        row.columns.1 as usize,
    );
    let node = tree
        .root_node()
        .named_descendant_for_point_range(start, end)?;
    if node.kind() != "function_definition"
        || node.start_position() != start
        || node.end_position() != end
    {
        return None;
    }
    let parent = node.parent()?;
    let first = parent.start_position();
    (parent.kind() == "decorated_definition"
        && !parent.has_error()
        && first.column == start.column
        && first.row < start.row
        && parent.end_position() == end)
        .then_some(first.row as u32 + 1)
}

fn definition_block(
    label: &str,
    row: &DefinitionSpan,
    lines: &[&str],
    hash: &str,
    room: usize,
    decorators: Option<u32>,
) -> Option<String> {
    let first = decorators.unwrap_or(row.start_line);
    let body = source_span(lines, first, row.end_line, Some(row.columns))?;
    if body.is_empty() || body.len() > room {
        return None;
    }
    let mut block = format!("\n{label} sha256={hash}");
    if let Some(line) = decorators {
        write!(block, " | decorators from L{line}").unwrap();
    }
    block.push('\n');
    for (i, line) in body.split('\n').enumerate() {
        write!(block, "{}: ", first as usize + i).unwrap();
        for c in line.chars() {
            if c.is_control() && c != '\t' {
                block.extend(c.escape_default());
            } else {
                block.push(c);
            }
            if block.len() > room {
                return None;
            }
        }
        block.push('\n');
        if block.len() > room {
            return None;
        }
    }
    Some(block)
}
