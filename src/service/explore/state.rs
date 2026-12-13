//! One-file Python state inventory. Describe syntax, never infer execution.
use super::{header, CodeFacts, CodeFactsError, Result, MAX_BYTES, MIN_BYTES};
use crate::{indexer::CodeParser, types::Language};
use std::{collections::BTreeMap, fmt::Write};
use tree_sitter::Node;

struct Site<'a> {
    line: usize,
    column: usize,
    tag: String,
    scope: String,
    text: &'a str,
}

impl CodeFacts {
    pub(crate) fn state_sites(
        &self,
        path: &str,
        fields: &[String],
        budget: Option<usize>,
    ) -> Result<String> {
        let budget = budget.unwrap_or(9000);
        if !(MIN_BYTES..=MAX_BYTES).contains(&budget) {
            return Err(CodeFactsError::Mcp(format!(
                "max_bytes must be between {MIN_BYTES} and {MAX_BYTES}"
            )));
        }
        if fields.len() > 12
            || fields.iter().any(|s| {
                !(1..=128).contains(&s.len())
                    || !s.bytes().enumerate().all(|(i, b)| {
                        b == b'_' || b.is_ascii_alphabetic() || (i != 0 && b.is_ascii_digit())
                    })
            })
        {
            return Err(CodeFactsError::Mcp(
                "state_fields accepts up to 12 bare ASCII field names".into(),
            ));
        }
        let path = self.relative_path(path)?;
        if !path.ends_with(".py") {
            return Err(CodeFactsError::Mcp(
                "state_fields requires a Python .py file".into(),
            ));
        }
        let fresh = self.refresh()?;
        let _read = self.store.read_scope()?;
        let hash = self
            .store
            .get_file_hash(&path)?
            .ok_or_else(|| CodeFactsError::Mcp("state file is not indexed".into()))?;
        let file = self.exploration_source(&path, Some(&hash))?;
        let mut out = header(&fresh, budget);
        writeln!(out, "{} sha256={hash}", path.escape_debug()).unwrap();
        out.push_str("Literal self fields by spelling. SET/UPDATE/DEL include indexed items. DECL is annotation only. CALL names do not prove mutation. Check scopes, aliases and flow in source. Excludes direct self.method(). @line:byte (1:0).\n");
        let tree = CodeParser::new().parse(&file.text, Language::Python)?;
        if tree.root_node().has_error() {
            return Err(CodeFactsError::Mcp(
                "state analysis unavailable: Python parse errors".into(),
            ));
        }
        let lines: Vec<_> = file.text.split('\n').collect();
        let mut groups: BTreeMap<&str, Vec<Site>> = BTreeMap::new();
        let mut cur = tree.walk();
        let mut names = Vec::new();
        let mut scope_bytes = 0usize;
        let source = file.text.as_bytes();
        // Iterative traversal avoids stack growth on deeply nested expressions.
        'walk: loop {
            let node = cur.node();
            if is_scope(node) {
                let name = node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(source).ok())
                    .unwrap_or("?");
                scope_bytes += name.len() + 1;
                names.push(name);
            }
            if node.kind() == "attribute"
                && node
                    .child_by_field_name("object")
                    .and_then(|n| n.utf8_text(source).ok())
                    == Some("self")
            {
                if let Some(attr) = node.child_by_field_name("attribute") {
                    let name = attr.utf8_text(source).unwrap_or("");
                    if fields.is_empty() || fields.iter().any(|f| f == name) {
                        if let Some(tag) = access(node, source) {
                            let p = attr.start_position();
                            groups.entry(name).or_default().push(Site {
                                line: p.row + 1,
                                column: p.column,
                                tag,
                                scope: if names.is_empty() {
                                    "<module>".into()
                                } else if scope_bytes > 384 {
                                    // Avoid copying an arbitrarily long scope for each site.
                                    "<long-scope>".into()
                                } else {
                                    names.join(".")
                                },
                                text: lines[p.row],
                            });
                        }
                    }
                }
            }
            if cur.goto_first_child() {
                continue;
            }
            loop {
                if is_scope(cur.node()) {
                    scope_bytes -= names.pop().unwrap().len() + 1;
                }
                if cur.goto_next_sibling() {
                    break;
                }
                if !cur.goto_parent() {
                    break 'walk;
                }
            }
        }
        let total: usize = groups.values().map(Vec::len).sum();
        for f in fields {
            if !groups.contains_key(f.as_str()) {
                writeln!(out, "{f}: no matching sites").unwrap();
            }
        }
        if total == 0 && fields.is_empty() {
            out.push_str("no matching sites\n");
        }
        if out.len() + 80 > budget {
            return Err(CodeFactsError::Mcp(
                "max_bytes too small for metadata or requested names".into(),
            ));
        }
        if fields.is_empty() && !groups.is_empty() {
            let room = (budget - out.len() - 80) / 5;
            if room >= 64 {
                let mut summary = String::from("Filter by field (site counts):");
                for (name, sites) in &groups {
                    if summary.len() + name.len() + 32 > room {
                        summary.push_str(" …");
                        break;
                    }
                    write!(summary, " {name}={}", sites.len()).unwrap();
                }
                writeln!(out, "{summary}").unwrap();
            }
        }
        let mut shown = 0;
        for (name, sites) in groups {
            for site in sites {
                let mut row = format!(
                    "@{}:{} {} {} {} | ",
                    site.line, site.column, name, site.tag, site.scope
                );
                if row.len() + out.len() + 85 > budget {
                    continue;
                }
                let text = site.text.trim();
                let end = text.floor_char_boundary(240);
                for ch in text[..end].chars() {
                    if ch.is_control() {
                        row.extend(ch.escape_default());
                    } else {
                        row.push(ch);
                    }
                }
                if end < text.len() {
                    row.push('…');
                }
                if row.len() + out.len() + 81 <= budget {
                    writeln!(out, "{row}").unwrap();
                    shown += 1;
                }
            }
        }
        writeln!(
            out,
            "shown {shown}/{total}{}",
            if shown < total { " truncated" } else { "" }
        )
        .unwrap();
        Ok(out)
    }
}

fn is_scope(n: Node<'_>) -> bool {
    matches!(n.kind(), "function_definition" | "class_definition")
}

fn access(mut node: Node<'_>, source: &[u8]) -> Option<String> {
    let mut indexed = false;
    while let Some(p) = node.parent() {
        let at = |field| p.child_by_field_name(field) == Some(node);
        match p.kind() {
            "subscript" if at("value") => indexed = true,
            "parenthesized_expression"
            | "tuple_pattern"
            | "list_pattern"
            | "pattern_list"
            | "list_splat_pattern"
            | "expression_list" => {}
            "assignment" if at("left") && p.child_by_field_name("right").is_none() => {
                return Some("DECL".into())
            }
            "assignment" | "for_statement" | "for_in_clause" if at("left") => {
                return Some("SET".into())
            }
            "as_pattern_target" => return Some("SET".into()),
            "augmented_assignment" if at("left") => return Some("UPDATE".into()),
            "delete_statement" => return Some("DEL".into()),
            "call" if at("function") && !indexed => return None,
            "attribute" if at("object") => {
                if p.parent().is_some_and(|call| {
                    call.kind() == "call" && call.child_by_field_name("function") == Some(p)
                }) {
                    let name = p.child_by_field_name("attribute")?.utf8_text(source).ok()?;
                    return Some(format!("CALL.{name}"));
                }
                break;
            }
            _ => break,
        }
        node = p;
    }
    Some("READ".into())
}
