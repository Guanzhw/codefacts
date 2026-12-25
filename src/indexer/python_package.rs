//! Named package constructors supply conditional evidence only. Check
//! the import site and current package initializer during every rebind.
use super::super::{module_key, projection::Hint, Targets};
use super::{field, kids, line, text, token_position, CodeNode, HashMap, HashSet, Node};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

type Exports = BTreeMap<String, (String, String)>;
fn walk(root: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    let mut todo = vec![root];
    std::iter::from_fn(move || {
        let node = todo.pop()?;
        todo.extend(kids(node));
        Some(node)
    })
}

pub(in crate::indexer::python_receiver) fn export_lines(
    root: Node<'_>,
    s: &str,
    exports: &Exports,
) -> BTreeMap<String, u32> {
    let mut out = BTreeMap::new();
    if exports.is_empty() {
        return out;
    }
    for stmt in kids(root).filter(|n| n.kind() == "import_from_statement") {
        let mut c = stmt.walk();
        for item in stmt.children_by_field_name("name", &mut c) {
            let local = field(item, "alias", s).unwrap_or_else(|| text(item, s));
            if exports.contains_key(local) {
                out.insert(local.into(), line(item));
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
struct Import<'a> {
    module: String,
    export: Option<&'a str>,
    local: &'a str,
    at: u32,
}
fn imports<'a>(stmt: Node<'_>, s: &'a str, path: &str) -> Vec<Import<'a>> {
    let from = field(stmt, "module_name", s);
    let mut c = stmt.walk();
    stmt.children_by_field_name("name", &mut c)
        .filter_map(|item| {
            let name = field(item, "name", s).unwrap_or_else(|| text(item, s));
            let alias = field(item, "alias", s);
            if name.is_empty() {
                return None;
            }
            Some(Import {
                module: module_key(path, from.unwrap_or(name))?,
                export: from.map(|_| name),
                local: alias.unwrap_or(name),
                at: line(item),
            })
        })
        .collect()
}
fn unparen(mut n: Node<'_>) -> Node<'_> {
    while n.kind() == "parenthesized_expression" && n.named_child_count() == 1 {
        n = n.named_child(0).unwrap()
    }
    n
}

fn prefix<'a>(mut n: Node<'_>, s: &'a str) -> Option<(&'a str, Option<&'a str>)> {
    let mut key = None;
    loop {
        n = unparen(n);
        match n.kind() {
            "identifier" => return Some((text(n, s), key)),
            "attribute" => {
                key = field(n, "attribute", s);
                n = n.child_by_field_name("object")?
            }
            "subscript" => n = n.child_by_field_name("value")?,
            _ => return None,
        }
    }
}

pub(in crate::indexer::python_receiver) fn replacements(
    path: &str,
    root: Node<'_>,
    s: &str,
) -> Vec<(String, String)> {
    if !s.contains("import ") && !s.contains("global ") {
        return Vec::new();
    }
    let mut bindings = HashMap::new();
    let mut writes = Vec::new();
    let mut replaced = vec![];
    for n in walk(root) {
        let obj = match n.kind() {
            "global_statement" => {
                let file = path
                    .strip_suffix("/__init__.py")
                    .or_else(|| path.strip_suffix(".py"))
                    .unwrap_or(path);
                let module = file.strip_prefix("src/").unwrap_or(file).replace('/', ".");
                for name in kids(n).filter(|t| t.kind() == "identifier") {
                    replaced.push((module.clone(), text(name, s).into()));
                }
                continue;
            }
            "import_statement" | "import_from_statement" => {
                for i in imports(n, s, path) {
                    bindings.entry(i.local).or_insert_with(Vec::new).push(i);
                }
                continue;
            }
            "assignment" | "augmented_assignment" | "for_in_clause" | "for_statement" => {
                n.child_by_field_name("left")
            }
            "delete_statement" => n.named_child(0),
            "call"
                if field(n, "function", s).is_some_and(|v| {
                    matches!(
                        v.rsplit('.').next(),
                        Some("setattr" | "delattr" | "__setattr__" | "__delattr__" | "object")
                    )
                }) =>
            {
                let Some(args) = n.child_by_field_name("arguments") else {
                    continue;
                };
                if let Some((key, first)) = args.named_child(0).and_then(|a| prefix(a, s)) {
                    let attr = args
                        .named_child(1)
                        .filter(|v| v.kind() == "string")
                        .map(|v| text(v, s).trim_matches(['\'', '"']));
                    writes.push((key, first.or(attr)));
                }
                continue;
            }
            _ => continue,
        };
        if let Some((name, Some(key))) = obj.and_then(|o| prefix(o, s)) {
            writes.push((name, Some(key)))
        }
    }
    for (obj, key) in writes {
        let Some(items) = bindings.get(obj) else {
            continue;
        };
        for i in items {
            let k = match i.export.or(key) {
                Some(k) if !k.starts_with("__") => k,
                _ => "*",
            };
            replaced.push((i.module.clone(), k.to_owned()));
        }
    }
    replaced.sort_unstable();
    replaced.dedup();
    replaced
}

#[derive(Serialize, Deserialize)]
struct Assignment {
    module: String,
    public: String,
    import: u32,
    at: u32,
    name: String,
    binding: String,
}

fn module_unchanged(root: Node<'_>, s: &str, imp: &Import<'_>, public: &str) -> bool {
    for n in walk(root) {
        if n.kind() == "wildcard_import" {
            return false;
        }
        if n.kind() == "import_statement" {
            for i in imports(n, s, "") {
                if i.module.starts_with(&format!("{}.", imp.module)) {
                    return false;
                }
            }
        }
        if n.kind() != "identifier" || text(n, s) != imp.local {
            continue;
        }
        let Some(p) = n.parent() else { return false };
        if line(n) == imp.at && matches!(p.kind(), "dotted_name" | "aliased_import") {
            continue;
        }
        if p.kind() != "attribute" {
            return false;
        }
        if p.child_by_field_name("attribute") == Some(n) {
            continue;
        }
        let Some(attr) = field(p, "attribute", s) else {
            return false;
        };
        if attr == "__dict__" {
            return false;
        }
        if attr == public
            && !p.parent().is_some_and(|call| {
                call.kind() == "call" && call.child_by_field_name("function") == Some(p)
            })
        {
            return false;
        }
    }
    true
}
fn inspect(
    func: Node<'_>,
    s: &str,
    imports: &HashMap<&str, Import<'_>>,
    out: &mut HashMap<String, String>,
) {
    let Some(body) = func.child_by_field_name("body") else {
        return;
    };
    let Some(root) = func.parent() else { return };
    let mut count = 0;
    for stmt in kids(body) {
        if stmt.kind() != "expression_statement" {
            continue;
        }
        let Some(set) = stmt.named_child(0).filter(|a| a.kind() == "assignment") else {
            continue;
        };
        let Some(var) = set
            .child_by_field_name("left")
            .filter(|x| x.kind() == "identifier")
        else {
            continue;
        };
        let Some(call) = set
            .child_by_field_name("right")
            .filter(|x| x.kind() == "call")
        else {
            continue;
        };
        let Some(attr) = call
            .child_by_field_name("function")
            .filter(|v| v.kind() == "attribute")
        else {
            continue;
        };
        let (Some(lib), Some(public)) = (field(attr, "object", s), field(attr, "attribute", s))
        else {
            continue;
        };
        let Some(imp) = imports.get(lib) else {
            continue;
        };
        count += 1;
        if count > 16 {
            break;
        }
        if !module_unchanged(root, s, imp, public) {
            continue;
        }
        let local = text(var, s);
        let mut seen = Vec::new();
        let mut writes = HashSet::new();
        let mut bad = false;
        for n in walk(func) {
            if n.kind() != "identifier" || text(n, s) != local || n == var {
                continue;
            }
            let Some(parent) = n.parent() else {
                bad = true;
                break;
            };
            if parent.kind() == "attribute" && parent.child_by_field_name("attribute") == Some(n) {
                continue;
            }
            if parent.kind() != "attribute" || n.start_byte() < set.end_byte() {
                bad = true;
                break;
            }
            let Some(name) = parent.child_by_field_name("attribute") else {
                bad = true;
                break;
            };
            let method = text(name, s);
            if method.starts_with("__") {
                bad = true;
                break;
            }
            let Some(use_site) = parent.parent() else {
                bad = true;
                break;
            };
            if use_site.kind() == "assignment"
                && use_site.child_by_field_name("left") == Some(parent)
            {
                writes.insert(method);
            } else if use_site.kind() == "call"
                && use_site.child_by_field_name("function") == Some(parent)
            {
                let mut node = use_site;
                while let Some(v) = node.parent() {
                    if v == body {
                        break;
                    }
                    if !matches!(
                        v.kind(),
                        "expression_statement"
                            | "await"
                            | "return_statement"
                            | "assert_statement"
                            | "parenthesized_expression"
                    ) {
                        bad = true;
                        break;
                    }
                    node = v;
                }
                if bad {
                    break;
                }
                let stopped = kids(body)
                    .take_while(|v| v.start_byte() < node.start_byte())
                    .any(|v| {
                        matches!(
                            v.kind(),
                            "return_statement"
                                | "raise_statement"
                                | "break_statement"
                                | "continue_statement"
                        )
                    });
                if !stopped {
                    seen.push((name, method))
                }
            } else {
                bad = true;
                break;
            }
        }
        if bad {
            continue;
        }
        for (id, method) in seen {
            if writes.contains(method) {
                continue;
            }
            let info = Assignment {
                module: imp.module.clone(),
                public: public.into(),
                import: imp.at,
                at: line(set),
                name: method.into(),
                binding: format!("{local} = {lib}.{public}(…)"),
            };
            if let (Some(pos), Ok(raw)) = (
                token_position(id, s.as_bytes()),
                serde_json::to_string(&info),
            ) {
                out.insert(pos, raw);
            }
        }
    }
}

pub(in crate::indexer::python_receiver) fn collect(
    root: Node<'_>,
    s: &str,
) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if !s.contains("import ") || !s.contains('.') || s.len() > 65536 {
        return out;
    }
    let mut modules = HashMap::new();
    let mut duplicate = HashSet::new();
    for n in kids(root).filter(|m| m.kind() == "import_statement") {
        for i in imports(n, s, "") {
            let key = i.local;
            if !key.contains('.') && modules.insert(key, i).is_some() {
                duplicate.insert(key);
            }
        }
    }
    modules.retain(|key, _| !duplicate.contains(*key));
    if modules.is_empty() {
        return out;
    }
    for func in kids(root).filter(|n| n.kind() == "function_definition") {
        inspect(func, s, &modules, &mut out);
    }
    out
}

impl Targets {
    pub(in crate::indexer) fn package_hint(&self, raw: &str, target: &CodeNode) -> Option<String> {
        let a: Assignment = serde_json::from_str(raw).ok()?;
        if target.name != a.name || target.kind != crate::types::NodeKind::Method {
            return None;
        }
        let spec = format!("import:{}", a.module.replace('.', "/"));
        let init = self.module_file(&spec)?;
        if !init.ends_with("/__init__.py") {
            return None;
        }
        let at = self.export_lines.get(&init)?.get(&a.public)?;
        let (path, actual) = self.resolve_class(&spec, &a.public)?;
        let qualified = format!("{actual}.{}", target.name);
        if path != target.file_path
            || target.qualified_name.as_deref() != Some(qualified.as_str())
            || !self
                .allowed
                .contains(&(path.clone(), qualified, target.start_line))
        {
            return None;
        }
        let module = path
            .strip_suffix(".py")?
            .strip_prefix("src/")
            .unwrap_or(path.strip_suffix(".py")?)
            .replace('/', ".");
        if self.package_rewrites.iter().any(|(m, k)| {
            (m == &a.module && (k == "*" || k == &a.public))
                || (m == &module && (k == "*" || k == actual))
        }) {
            return None;
        }
        let binding = format!(
            "{} at import line {} via {init}:{at} -> {actual}",
            a.binding, a.import
        );
        if binding.len() > 768 {
            return None;
        }
        serde_json::to_string(&Hint {
            paths: vec![init],
            binding,
            line: a.at,
            constructed: true,
        })
        .ok()
    }
}
