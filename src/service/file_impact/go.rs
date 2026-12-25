//! Test-to-change call witnesses. Only indexed static edges are eligible.
//! Do not treat all helpers in a _test.go file as Go test entry points.
use super::super::go_scope::Scope;
use super::*;
use crate::{graph::store::GoCall, types::Language};
use std::collections::{BTreeMap, BTreeSet};

type Roots = BTreeSet<(String, u32)>;
fn named(n: tree_sitter::Node<'_>) -> Vec<tree_sitter::Node<'_>> {
    let mut c = n.walk();
    n.named_children(&mut c)
        .filter(|x| x.kind() != "comment")
        .collect()
}
fn roots(bytes: &[u8]) -> Option<Roots> {
    let s = std::str::from_utf8(bytes).ok()?;
    let tree = CodeParser::new().parse(s, Language::Go).ok()?;
    if tree.root_node().has_error() {
        return None;
    }
    let top = named(tree.root_node());
    let mut aliases = Vec::new();
    let value = |n: tree_sitter::Node| &s[n.byte_range()];
    for &n in &top {
        if n.kind() != "import_declaration" {
            continue;
        }
        let mut todo = named(n);
        while let Some(import) = todo.pop() {
            if import.kind() == "import_spec_list" {
                todo.extend(named(import));
                continue;
            }
            let path = import.child_by_field_name("path")?;
            if matches!(value(path), "\"testing\"" | "`testing`") {
                let alias = import.child_by_field_name("name").map_or("testing", value);
                if !matches!(alias, "_" | ".") {
                    aliases.push(alias)
                }
            }
        }
    }
    let [pkg] = aliases.as_slice() else {
        return Some(BTreeSet::new());
    };
    let mut tests = Roots::new();
    for n in top {
        if n.kind() != "function_declaration"
            || n.child_by_field_name("result").is_some()
            || n.child_by_field_name("type_parameters").is_some()
            || n.child_by_field_name("body").is_none()
        {
            continue;
        }
        let name = value(n.child_by_field_name("name")?);
        if name
            .strip_prefix("Test")
            .is_none_or(|suffix| suffix.chars().next().is_some_and(char::is_lowercase))
        {
            continue;
        }
        let parameters = named(n.child_by_field_name("parameters")?);
        let [p] = parameters.as_slice() else { continue };
        if p.kind() != "parameter_declaration" || named(*p).len() > 2 {
            continue;
        }
        let Some(ty) = p
            .child_by_field_name("type")
            .filter(|t| t.kind() == "pointer_type")
        else {
            continue;
        };
        let Some(q) = ty.named_child(0).filter(|t| t.kind() == "qualified_type") else {
            continue;
        };
        if value(q.child_by_field_name("package")?) == *pkg
            && value(q.child_by_field_name("name")?) == "T"
        {
            tests.insert((name.to_owned(), n.start_position().row as u32 + 1));
        }
    }
    Some(tests)
}

#[derive(Default, Serialize)]
pub(super) struct Stats {
    pub files: usize,
    bytes: usize,
    edges: usize,
    skipped: usize,
    build_combinations_skipped: usize,
    pub truncated: bool,
}
#[derive(Default)]
pub(super) struct Calls {
    pub edges: Vec<GoCall>,
    incoming: HashMap<String, Vec<usize>>,
    starts: HashMap<String, Vec<usize>>,
    pub scan: Stats,
    tests: HashMap<String, Roots>,
}

impl Calls {
    pub(super) fn scan(
        cf: &CodeFacts,
        files: &[&str],
        depth: usize,
        hashes: &HashMap<String, String>,
    ) -> Result<Self> {
        let mut this = Self::default();
        if files.is_empty() {
            return Ok(this);
        }
        let mut seen = HashSet::new();
        let mut frontier = BTreeSet::new();
        for step in 0..depth {
            if step > 0 && frontier.is_empty() {
                break;
            }
            let sources = frontier.iter().map(String::as_str).collect::<Vec<_>>();
            let edges = cf.store.go_incoming_calls(
                if step == 0 { files } else { &[] },
                &sources,
                LINKS + 1 - this.edges.len(),
            )?;
            frontier.clear();
            for e in edges {
                if this.edges.len() >= LINKS {
                    this.scan.truncated = true;
                    break;
                }
                if !hashes.contains_key(&e.file) || !hashes.contains_key(&e.target_file) {
                    this.scan.truncated = true;
                    continue;
                }
                if step == 0 {
                    this.starts
                        .entry(e.target_file.clone())
                        .or_default()
                        .push(this.edges.len());
                }
                if seen.insert(e.source.clone()) && !files.contains(&e.file.as_str()) {
                    frontier.insert(e.source.clone());
                }
                if e.function
                    && e.file.ends_with("_test.go")
                    && e.caller.starts_with("Test")
                    && !this.tests.contains_key(&e.file)
                {
                    let found = if this.scan.files >= FILES || this.scan.bytes >= BYTES {
                        None
                    } else if let Some((bytes, hash)) =
                        cf.verified_source(&e.file, FILE_MAX.min((BYTES - this.scan.bytes) as u64))?
                    {
                        this.scan.bytes += bytes.len();
                        this.scan.files += 1;
                        if hash != hashes[&e.file] {
                            return Err(CodeFactsError::Other(
                                "Go test changed. Retry file impact".into(),
                            ));
                        }
                        roots(&bytes)
                    } else {
                        None
                    };
                    if found.is_none() {
                        this.scan.skipped += 1;
                        this.scan.truncated = true
                    }
                    this.tests.insert(e.file.clone(), found.unwrap_or_default());
                }
                this.incoming
                    .entry(e.target.clone())
                    .or_default()
                    .push(this.edges.len());
                this.edges.push(e);
            }
            if this.edges.len() >= LINKS {
                this.scan.truncated = true;
                break;
            }
        }
        this.scan.edges = this.edges.len();
        Ok(this)
    }

    pub(super) fn paths(&mut self, changed: &str, depth: usize) -> Vec<Vec<usize>> {
        let mut queue = VecDeque::new();
        for &i in self.starts.get(changed).into_iter().flatten() {
            queue.push_back((i, Scope::default(), Vec::new()))
        }
        let mut seen = HashSet::new();
        let mut paths = BTreeMap::new();
        let mut steps = queue.len();
        while let Some((i, guard, mut path)) = queue.pop_front() {
            let e = &self.edges[i];
            let Some(scope) = guard.with_hint(e.binding.as_deref()) else {
                self.scan.build_combinations_skipped += 1;
                continue;
            };
            if !seen.insert((&e.source, scope.clone())) {
                continue;
            }
            path.push(i);
            if e.function
                && self
                    .tests
                    .get(&e.file)
                    .is_some_and(|set| set.contains(&(e.caller.clone(), e.start)))
            {
                paths
                    .entry(&e.source)
                    .or_insert_with(|| path.iter().rev().copied().collect());
            }
            if path.len() < depth {
                for &next in self.incoming.get(&e.source).into_iter().flatten() {
                    if steps >= 2 * LINKS {
                        self.scan.truncated = true;
                        break;
                    }
                    steps += 1;
                    queue.push_back((next, scope.clone(), path.clone()))
                }
            }
        }
        paths.into_values().collect()
    }
    pub(super) fn row(
        &self,
        index: usize,
        local: usize,
        hashes: &HashMap<String, String>,
    ) -> Value {
        let e = &self.edges[index];
        json!({"index":local,"file_path":e.file,"caller":e.caller,"caller_line":e.start,"line":e.line,
            "position":e.position,"binding":e.binding,"source_hash":hashes[&e.file],"target":e.target_file,
            "target_line":e.target_start,"callee":e.callee,"target_hash":hashes[&e.target_file]})
    }
}
