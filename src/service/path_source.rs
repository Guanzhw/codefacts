//! Optional, complete call lines on a finished route. Never use a
//! preview to discover, rank or extend a path.
use super::{CodeFacts, Result, Value};
use std::collections::HashMap;

const MAX_FILES: usize = 8;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_LINE: usize = 384;
const MAX_SOURCE_BYTES: usize = 2048;

fn hops(value: &mut Value) -> Option<&mut Vec<Value>> {
    let path = if value.get("checked_path").is_some() {
        value.get_mut("checked_path")?
    } else {
        value
    };
    path.get_mut("relationships")?.as_array_mut()
}

pub(super) fn discard(value: &mut Value) {
    if let Some(edges) = hops(value) {
        for edge in edges {
            if let Some(obj) = edge.as_object_mut() {
                obj.remove("call_source");
            }
        }
    }
}

impl CodeFacts {
    pub(super) fn attach_path_source(&self, answer: &mut Value) -> Result<()> {
        let Some(edges) = hops(answer) else {
            return Ok(());
        };
        // One read and one forward scan per distinct source. Store only the
        // selected lines, even when several edges use the same file.
        let mut groups = Vec::new();
        let mut index = HashMap::new();
        for (i, e) in edges.iter().enumerate() {
            let ev = &e["evidence"];
            let (Some(path), Some(hash), Some(line)) = (
                ev["file_path"].as_str(),
                ev["source_hash"].as_str(),
                ev["start_line"].as_u64(),
            ) else {
                continue;
            };
            if line == 0
                || e["call_position"].as_str().is_some_and(|p| {
                    p.split_once(':')
                        .and_then(|(row, _)| row.parse::<u64>().ok())
                        != Some(line)
                })
            {
                continue;
            }
            if groups.len() == MAX_FILES && !index.contains_key(path) {
                continue;
            }
            let slot = *index.entry(path).or_insert_with(|| {
                groups.push((path, hash, Vec::new()));
                groups.len() - 1
            });
            if groups[slot].1 == hash {
                groups[slot].2.push((line, i));
            }
        }
        let mut snippets = vec![None; edges.len()];
        for (path, hash, mut requested) in groups {
            let Some((bytes, actual)) = self.verified_source(path, MAX_FILE_BYTES)? else {
                continue;
            };
            if actual != hash {
                continue;
            }
            let Ok(source) = std::str::from_utf8(&bytes) else {
                continue;
            };
            requested.sort_unstable_by(|a, b| b.cmp(a));
            for (i, line) in source.lines().enumerate() {
                while let Some(&(row, key)) = requested.last() {
                    if row != i as u64 + 1 {
                        break;
                    }
                    requested.pop();
                    if line.len() <= MAX_LINE
                        && !line.trim().is_empty()
                        && !line.contains(['\r', '\0'])
                    {
                        snippets[key] = Some(line.to_owned());
                    }
                }
                if requested.is_empty() {
                    break;
                }
            }
        }
        let mut left = MAX_SOURCE_BYTES;
        for (e, s) in edges.iter_mut().zip(snippets) {
            if let Some(s) = s.filter(|s| s.len() <= left) {
                left -= s.len();
                e["call_source"] = Value::String(s);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lsp::LspMode, presentation::Format, service::DefinitionQuery};
    use serde_json::json;
    use std::fs;

    #[test]
    fn snippets_do_not_displace_any_path_steps_or_carry_across_hashes() {
        let dir = tempfile::tempdir().unwrap();
        let db = tempfile::tempdir().unwrap();
        let source = (0..21)
            .map(|i| {
                format!(
                    "def f{i}(): return f{}() # {}\n",
                    i + 1,
                    "\x60|".repeat(130)
                )
            })
            .collect::<String>()
            + "def f21(): pass\n";
        let file = dir.path().join("a.py");
        fs::write(&file, &source).unwrap();
        let f = CodeFacts::open_with_lsp(dir.path(), db.path().join("db"), LspMode::Off).unwrap();
        let full = f.path("f0", "f21", Some(22)).unwrap();
        let steps = full["relationships"].as_array().unwrap();
        assert_eq!(steps.len(), 21);
        let n: usize = steps
            .iter()
            .filter_map(|e| e["call_source"].as_str())
            .map(str::len)
            .sum();
        assert!(n > 0 && n <= MAX_SOURCE_BYTES);
        for format in [Format::Compact, Format::Markdown] {
            let page = f
                .expand_path(
                    DefinitionQuery::named("f0", None),
                    DefinitionQuery::named("f21", None),
                    Some(22),
                    format,
                )
                .unwrap();
            assert_eq!(page["relationships"].as_array().unwrap().len(), 21);
            assert_eq!(page["path"].as_array().unwrap().len(), 22);
            assert!(format.text(&page).len() <= 16 * 1024);
        }
        let mut stale = json!({"relationships":[steps[0],steps[0],steps[0]]});
        discard(&mut stale);
        stale["relationships"][0]["evidence"]["source_hash"] = json!("wrong");
        stale["relationships"][1]["call_position"] = json!("2:0");
        f.attach_path_source(&mut stale).unwrap();
        assert!(stale["relationships"][0].get("call_source").is_none());
        assert!(stale["relationships"][1].get("call_source").is_none());
        discard(&mut stale);
        fs::write(&file, source.replace("return", "yield ")).unwrap();
        f.attach_path_source(&mut stale).unwrap();
        assert!(!stale.to_string().contains("call_source"));
    }
}
