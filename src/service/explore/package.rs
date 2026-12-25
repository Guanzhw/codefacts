//! Root package declarations in source order. Do not run the resolver or
//! infer an implementation from a similar name in another directory.
use super::{properties, CodeFacts, HashMap, HashSet, Language, Source};
use crate::indexer::CodeParser;
use tree_sitter::Node;

const MAX_ROWS: usize = 12;
const MAX_FILES: usize = 5;

struct Entry {
    pointer: String,
    target: String,
    line: usize,
}

/// JSON validation rejects JavaScript expressions, comments and trailing
/// commas. The syntax tree retains order, duplicate keys and exact lines.
fn pairs<'a>(obj: Node<'a>, src: &str) -> Option<Vec<(String, Node<'a>)>> {
    let mut seen = HashSet::new();
    let mut cursor = obj.walk();
    let mut result = Vec::new();
    for pair in obj.named_children(&mut cursor) {
        let key = pair.child_by_field_name("key")?;
        let name: String = serde_json::from_str(src.get(key.byte_range())?).ok()?;
        if !seen.insert(name.clone()) {
            return None;
        }
        result.push((name, pair.child_by_field_name("value")?));
    }
    Some(result)
}

fn collect(n: Node<'_>, src: &str, key: &str, rows: &mut Vec<Entry>) -> Option<()> {
    if rows.len() > MAX_ROWS {
        return Some(());
    }
    match n.kind() {
        "string" => rows.push(Entry {
            pointer: key.into(),
            target: serde_json::from_str(src.get(n.byte_range())?).ok()?,
            line: n.start_position().row + 1,
        }),
        "object" if key == "/bin" || key.starts_with("/exports") => {
            let entries = pairs(n, src)?;
            let subpaths = key == "/exports" && entries.iter().any(|(k, _)| k.starts_with('.'));
            if subpaths && entries.iter().any(|(k, _)| !k.starts_with('.')) {
                return None;
            }
            for (k, v) in entries {
                if (subpaths && k != ".")
                    || (key != "/bin" && (k == "types" || k.starts_with("types@")))
                {
                    continue;
                }
                if k.is_empty()
                    || k.len() > 160
                    || !k
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-_.@/:~".contains(c))
                {
                    return None;
                }
                let encoded = k.replace('~', "~0").replace('/', "~1");
                collect(v, src, &format!("{key}/{encoded}"), rows)?;
            }
        }
        "array" if key.starts_with("/exports") => {
            let mut cursor = n.walk();
            for (i, v) in n.named_children(&mut cursor).enumerate() {
                collect(v, src, &format!("{key}/{i}"), rows)?;
            }
        }
        _ => {}
    }
    Some(())
}

fn declarations(text: &str) -> Option<Vec<Entry>> {
    if !serde_json::from_str::<serde_json::Value>(text)
        .ok()?
        .is_object()
    {
        return None;
    }
    let src = format!("({text}\n)");
    let tree = CodeParser::new().parse(&src, Language::JavaScript).ok()?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let obj = root.named_child(0)?.named_child(0)?.named_child(0)?;
    if obj.kind() != "object" {
        return None;
    }
    let mut rows = Vec::new();
    for (key, n) in pairs(obj, &src)? {
        if matches!(key.as_str(), "main" | "module" | "bin" | "exports") {
            collect(n, &src, &format!("/{key}"), &mut rows)?;
        }
    }
    Some(rows)
}

impl Entry {
    fn path(&self, dir: &str) -> Option<String> {
        let raw = &self.target;
        if self.pointer.starts_with("/exports") && !raw.starts_with("./") {
            return None;
        }
        let rel = raw.strip_prefix("./").unwrap_or(raw);
        if rel.is_empty()
            || rel.len() > 240
            || !rel
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.@/ +$".contains(c))
            || rel
                .split('/')
                .any(|s| matches!(s, "" | "." | "..") || s.eq_ignore_ascii_case("node_modules"))
            || [".d.ts", ".d.mts", ".d.cts"]
                .iter()
                .any(|d| rel.ends_with(d))
        {
            return None;
        }
        let path = format!("{dir}{rel}");
        properties::script(&path)?;
        Some(path)
    }
}

// Rank lines inside an already verified file. A quote is evidence of text,
// never proof that a branch executes or that the package exports a symbol.
fn preview_line(source: &str, command: bool) -> Option<(usize, &str)> {
    let mut comment = false;
    let mut best = None;
    let mut rank = 0;
    for (i, line) in source.lines().take(1024).enumerate() {
        let code = line.trim();
        if comment || code.starts_with("/*") {
            comment = !code.contains("*/");
            continue;
        }
        if line.len() > 320
            || code.is_empty()
            || code.starts_with("//")
            || code.starts_with("#!")
            || matches!(
                code,
                "'use strict'" | "'use strict';" | "\"use strict\"" | "\"use strict\";"
            )
        {
            continue;
        }
        let score = if command {
            if code.starts_with("main(") || code.starts_with("await main(") {
                3
            } else if code.contains("process.argv") {
                2
            } else {
                1
            }
        } else if code.starts_with("export default ")
            || code
                .strip_prefix("module.exports")
                .is_some_and(|tail| tail.trim_start().starts_with('='))
        {
            3
        } else if ((code.starts_with("exports.") || code.starts_with("module.exports."))
            && code.contains('='))
            || (code.starts_with("export ")
                && !code.starts_with("export type ")
                && code != "export {")
        {
            2
        } else {
            1
        };
        if score > rank {
            best = Some((i + 1, line));
            rank = score;
            if rank == 3 {
                break;
            }
        }
    }
    best
}

impl CodeFacts {
    pub(super) fn package_entries(
        &self,
        scope: Option<&str>,
        hashes: &HashMap<String, String>,
        sources: &HashMap<String, Source>,
        cap: usize,
    ) -> Option<String> {
        if cap < 160 {
            return None;
        }
        let dir = scope.map(|s| format!("{s}/")).unwrap_or_default();
        if dir.len() > 200 || dir.chars().any(char::is_control) {
            return None;
        }
        let file = format!("{dir}package.json");
        // The orientation already read the manifest under the ordinary
        // repository and size constraints. Don't re-open a different version.
        let manifest = sources.get(&file)?;
        let rows = declarations(&manifest.text)?;
        if rows.is_empty() {
            return None;
        }
        let mut body = format!(
            "\nPackage entry declarations: {file} sha256={}\n\
             JSON pointers in source order; no runtime selection. \
             Node exports precede main. Module is a bundler hint. Bin names commands.\n",
            manifest.hash
        );
        let omitted = "... additional declarations omitted; read the manifest.\n";
        let mut snippets = String::new();
        let mut cited = HashSet::new();
        let mut checked = HashSet::new();
        for (i, row) in rows.iter().enumerate() {
            let literal = serde_json::to_string(&row.target).ok()?;
            let prefix = format!("{file}:{} {} = {literal}", row.line, row.pointer);
            let reserve = if i + 1 < rows.len() { omitted.len() } else { 0 };
            let remaining = cap.saturating_sub(body.len() + snippets.len() + reserve);
            if i >= MAX_ROWS || prefix.len() + 24 > remaining {
                if i == 0 {
                    return None;
                }
                body.push_str(omitted);
                break;
            }
            body.push_str(&prefix);
            let mut status = "declaration only";
            if let Some(path) = row.path(&dir).filter(|p| hashes.contains_key(p)) {
                if cited.contains(&path) {
                    status = "source below";
                } else if checked.len() < MAX_FILES
                    && checked.insert(path.clone())
                    && remaining > prefix.len() + 148
                {
                    let source;
                    let src = if let Some(src) = sources.get(&path) {
                        Some(src)
                    } else {
                        source = self.exploration_source(&path, Some(&hashes[&path])).ok();
                        source.as_ref()
                    };
                    if let Some(src) = src {
                        if let Some((n, line)) =
                            preview_line(&src.text, row.pointer.starts_with("/bin"))
                        {
                            let preview = format!(
                                "\n## {path}:{n}-{n} | exact indexed path sha256={}\n{n}: {line}\n",
                                src.hash
                            );
                            if preview.len() + prefix.len() + 24 <= remaining {
                                status = "source below";
                                snippets.push_str(&preview);
                                cited.insert(path);
                            }
                        }
                    } else {
                        status = "read failed; retry";
                    }
                }
            }
            body.push_str(&format!(" [{status}]\n"));
        }
        body.push_str(&snippets);
        Some(body)
    }
}
