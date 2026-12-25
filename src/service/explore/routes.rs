//! A bounded, source-backed Python route query. Literal requests are only
//! spelling leads; no graph edge or test inference is added.
use super::*;
use crate::indexer::{
    endpoints::python::{self, Declaration, Module},
    CodeParser,
};
mod mounts;

const FILES: usize = 128;
const BYTES: usize = 4 * 1024 * 1024;
#[derive(Default)]
struct Budget {
    files: usize,
    bytes: usize,
    limited: bool,
}
struct Loaded {
    hash: String,
    data: Module,
}
fn parse(q: &str) -> Option<(&'static str, &str)> {
    let (v, path) = q.trim().split_once(' ')?;
    if !path.starts_with('/')
        || path.len() > 1024
        || path.chars().any(|c| c.is_whitespace() || c.is_control())
        || path.contains(['?', '#'])
    {
        return None;
    }
    Some((python::verb(v)?, path))
}
fn describe(path: &str, hash: &str, d: &Declaration) -> String {
    format!("declared {} {} at {path}:{} handler {} at {path}:{} receiver {}={} at {path}:{} prefix={:?} sha256={hash}",
        d.verb,d.pattern,d.line,d.handler,d.handler_line,d.owner,d.receiver.kind,d.receiver.line,d.receiver.prefix)
}
impl Budget {
    fn load(
        &mut self,
        cf: &CodeFacts,
        p: &str,
        hashes: &HashMap<String, String>,
    ) -> Result<Option<(String, tree_sitter::Tree)>> {
        if self.files >= FILES || self.bytes >= BYTES {
            self.limited = true;
            return Ok(None);
        }
        self.files += 1;
        let Some((bytes, hash)) = cf.verified_source(p, (BYTES - self.bytes) as u64)? else {
            self.limited = true;
            return Ok(None);
        };
        if hashes.get(p) != Some(&hash) {
            return Err(CodeFactsError::Other(
                "source changed, retry route query".into(),
            ));
        }
        self.bytes += bytes.len();
        if let Ok(text) = String::from_utf8(bytes) {
            if let Ok(tree) = CodeParser::new().parse(&text, Language::Python) {
                if !tree.root_node().has_error() {
                    return Ok(Some((text, tree)));
                }
            }
        }
        self.limited = true;
        Ok(None)
    }
}

fn segment(pattern: &str, value: &str, template: bool) -> bool {
    if pattern == value {
        return true;
    }
    let kind = if let Some(s) = pattern.strip_prefix('<').and_then(|s| s.strip_suffix('>')) {
        s.split_once(':').map_or("string", |(k, _)| k)
    } else if let Some(s) = pattern.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        s.split_once(':').map_or("str", |(_, k)| k)
    } else {
        return false;
    };
    if value.is_empty() {
        return false;
    }
    if template && value.starts_with('{') && value.ends_with('}') {
        return true;
    }
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match kind {
        "str" | "string" => true,
        "int" => digits(value),
        "float" => value
            .split_once('.')
            .is_some_and(|(a, b)| digits(a) && digits(b)),
        "uuid" => {
            value.len() == 36
                && value.bytes().enumerate().all(|(i, b)| {
                    if matches!(i, 8 | 13 | 18 | 23) {
                        b == b'-'
                    } else {
                        b.is_ascii_hexdigit()
                    }
                })
        }
        _ => false,
    }
}
fn similar(path: &str, url: &str, template: bool) -> bool {
    let url = url.split(['?', '#']).next().unwrap_or("");
    let mut fields = url.split('/');
    path.split('/')
        .all(|p| fields.next().is_some_and(|v| segment(p, v, template)))
        && fields.next().is_none()
}

impl CodeFacts {
    fn declarations(
        &self,
        method: &str,
        path: &str,
        prefix: Option<&str>,
        hashes: &HashMap<String, String>,
    ) -> Result<(Vec<String>, bool)> {
        let mut paths = BTreeSet::new();
        let mut budget = Budget::default();
        for (k, (i, _)) in path.char_indices().filter(|(_, c)| *c == '/').enumerate() {
            if k >= 64 {
                budget.limited = true;
                break;
            }
            for (file, _) in self.store.python_route_files(
                &format!("{method} {}", &path[i..]),
                prefix,
                FILES + 1,
            )? {
                paths.insert(file);
            }
        }
        let mut rows = Vec::new();
        let mut owners = BTreeMap::new();
        let mut local = Vec::new();
        for file in paths {
            if let Some((s, tree)) = budget.load(self, &file, hashes)? {
                let data = python::module(&tree, &s);
                let hash = hashes[&file].clone();
                for d in &data.declarations {
                    if d.verb != method {
                        continue;
                    }
                    if d.pattern == path {
                        rows.push(describe(&file, &hash, d));
                    }
                    if d.module
                        && d.receiver.kind.ends_with("APIRouter")
                        && path.ends_with(&d.pattern)
                    {
                        local.push((file.clone(), d.clone()))
                    }
                }
                owners.insert(file, Loaded { hash, data });
            }
        }
        if !local.is_empty() {
            let mut mount = Budget::default();
            let mut paths = BTreeSet::new();
            paths.extend(self.store.python_include_files(prefix, FILES + 1)?);
            for p in hashes
                .keys()
                .filter(|p| prefix.is_none_or(|k| path_matches_prefix(p, k)))
            {
                if p.ends_with("/__init__.py")
                    || matches!(p.rsplit('/').next(), Some("config.py" | "settings.py"))
                {
                    paths.insert(p.clone());
                }
            }
            for file in paths {
                if owners.contains_key(&file) {
                    continue;
                }
                if mount.files >= FILES {
                    mount.limited = true;
                    break;
                }
                if let Some((s, t)) = mount.load(self, &file, hashes)? {
                    owners.insert(
                        file.clone(),
                        Loaded {
                            hash: hashes[&file].clone(),
                            data: python::module(&t, &s),
                        },
                    );
                }
            }
            budget.limited |= mount.limited;
            budget.limited |= mounts::compose(&local, &owners, hashes, path, &mut rows);
        }
        Ok((rows, budget.limited))
    }
    pub(super) fn route_hint(
        &self,
        q: &str,
        prefix: Option<&str>,
        out: &mut String,
        budget: usize,
    ) -> Result<()> {
        if budget < 4000 {
            return Ok(());
        }
        let Some((method, path)) = parse(q) else {
            return Ok(());
        };
        let hashes = self.store.get_file_hashes()?;
        let (rows, limited) = self.declarations(method, path, prefix, &hashes)?;
        if rows.is_empty() {
            return Ok(());
        }
        let mut preview = String::new();
        for row in &rows {
            if preview.len() + row.len() + 160 > budget / 3 {
                break;
            }
            writeln!(preview, "{row}").unwrap()
        }
        if !preview.is_empty() {
            if limited || preview.lines().count() < rows.len() {
                preview.push_str("Route preview truncated. Use route for more.\n")
            }
            out.push_str("Python route candidates (runtime unknown)\n");
            out.push_str(&preview)
        }
        Ok(())
    }

    pub fn routes(&self, q: &str, prefix: Option<&str>, max: Option<usize>) -> Result<String> {
        let (method, path) = parse(q).ok_or_else(|| {
            CodeFactsError::Other(
                "route requires an HTTP method and a literal path such as GET /items/{id}".into(),
            )
        })?;
        let budget = max.unwrap_or(DEFAULT_BYTES);
        if !(MIN_BYTES..=MAX_BYTES).contains(&budget) {
            return Err(CodeFactsError::Other(
                "max_bytes must be between 2000 and 32000".into(),
            ));
        }
        let scope = prefix
            .map(|p| self.normalized_path_prefix(p))
            .transpose()?
            .flatten();
        let fresh = self.refresh()?;
        let _read = self.store.read_scope()?;
        if self.store.generation()? != fresh.generation {
            return Err(CodeFactsError::Other(
                "index changed during route lookup. Retry".into(),
            ));
        }
        let hashes = self.store.get_file_hashes()?;
        let (rows, mut limited) = self.declarations(method, path, scope.as_deref(), &hashes)?;
        let mut output = header(&fresh, budget);
        output.push_str("Python HTTP declarations. Registration, runtime and coverage unknown.\n");
        let mut shown = 0;
        for row in rows {
            if output.len() + row.len() + 250 > budget {
                limited = true;
                break;
            }
            shown += 1;
            writeln!(output, "{row}").unwrap()
        }
        writeln!(
            output,
            "Declarations shown {shown}. Test requests (spelling only, verify client and fixture):"
        )
        .unwrap();
        let mut tests = Budget::default();
        let mut paths: Vec<_> = hashes
            .keys()
            .filter(|p| {
                p.ends_with(".py")
                    && super::super::file_impact::is_test(p)
                    && scope.as_deref().is_none_or(|v| path_matches_prefix(p, v))
            })
            .collect();
        paths.sort_unstable();
        'scan: for p in paths {
            if tests.files >= FILES {
                tests.limited = true;
                break;
            }
            let Some((s, tree)) = tests.load(self, p, &hashes)? else {
                continue;
            };
            for (line, owner, url, template) in python::request_sites(&tree, &s, method) {
                if !similar(path, &url, template) {
                    continue;
                }
                let row = format!(
                    "{} {method} {url} at {p}:{line} {owner} sha256={}\n",
                    if template { "template" } else { "literal" },
                    hashes[p]
                );
                if output.len() + row.len() + 120 > budget {
                    limited = true;
                    break 'scan;
                }
                output.push_str(&row);
            }
        }
        limited |= tests.limited || fresh.status == "partial";
        writeln!(
            output,
            "truncated={limited}. Empty does not exclude other routes, computed paths or callers."
        )
        .unwrap();
        if output.len() > budget {
            return Err(CodeFactsError::Other("root exceeds response budget".into()));
        }
        Ok(output)
    }
}
