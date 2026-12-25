use super::*;

#[derive(Debug, Clone)]
pub(crate) struct Include {
    pub outer: String,
    pub inner: String,
    pub line: u32,
    pub prefix: String,
    pub setting: bool,
}

pub(super) fn registration(stmt: Node<'_>, s: &str, m: &Module) -> Option<Include> {
    let call = stmt
        .named_child(0)
        .filter(|c| c.kind() == "call" && simple(*c))?;
    let name = text(s, call.child_by_field_name("function")?);
    let outer = name.strip_suffix(".include_router")?;
    let o = m.owners.get(outer)?;
    if !o.kind.starts_with("fastapi.") {
        return None;
    }
    let inner = arg(call, s, "router", Some(0))
        .filter(|n| matches!(n.kind(), "attribute" | "identifier"))?;
    let (prefix, setting) = match arg(call, s, "prefix", None) {
        None => ("", false),
        Some(n) if n.kind() == "attribute" => (text(s, n), true),
        Some(n) => (literal(s, n)?, false),
    };
    if !setting && !prefix.is_empty() && (!prefix.starts_with('/') || prefix.ends_with('/')) {
        return None;
    }
    if setting && prefix.split('.').count() != 2 {
        return None;
    }
    Some(Include {
        outer: outer.to_string(),
        inner: text(s, inner).into(),
        prefix: prefix.to_string(),
        setting,
        line: row(call),
    })
}

pub(super) fn settings(n: Node<'_>, s: &str, m: &mut Module) {
    let (Some(name), Some(body)) = (n.child_by_field_name("name"), n.child_by_field_name("body"))
    else {
        return;
    };
    let mut seen = BTreeSet::new();
    for statement in children(body) {
        if let Some((field, value)) = assign(statement, s) {
            let key = format!("{}.{field}", text(s, name));
            if !seen.insert(key.clone()) {
                m.defaults.remove(&key);
                continue;
            }
            if let Some(v) = literal(s, value).filter(|v| v.starts_with('/') && !v.ends_with('/')) {
                m.defaults.insert(key, (v.to_string(), row(statement)));
            }
        }
    }
}

fn test_url(s: &str, call: Node<'_>, method: &str) -> Option<(String, bool)> {
    let (receiver, name) = text(s, call.child_by_field_name("function")?).rsplit_once('.')?;
    let obj = receiver.rsplit('.').next()?;
    if !matches!(
        obj,
        "client" | "test_client" | "async_client" | "ac" | "http_client" | "testclient"
    ) || verb(name) != Some(method)
    {
        return None;
    }
    let path = arg(call, s, "url", Some(0)).or_else(|| arg(call, s, "path", None))?;
    if let Some(pattern) = literal(s, path) {
        return Some((pattern.into(), false));
    }
    if path.kind() != "string" {
        return None;
    }
    let source = text(s, path).strip_prefix('f')?;
    let c = source.chars().next()?;
    if !matches!(c, '\'' | '"') {
        return None;
    }
    let pattern = source.strip_prefix(c)?.strip_suffix(c)?;
    if pattern.contains(['\\', c]) || pattern.chars().any(char::is_control) || pattern.len() > 1024
    {
        return None;
    }
    Some((pattern.into(), true))
}

pub(crate) fn request_sites(
    tree: &Tree,
    s: &str,
    method: &str,
) -> Vec<(u32, String, String, bool)> {
    let mut rows = Vec::new();
    let mut stack = vec![(tree.root_node(), "<module>")];
    while let Some((n, mut owner)) = stack.pop() {
        if n.kind() == "function_definition" {
            if let Some(name) = n.child_by_field_name("name") {
                owner = text(s, name)
            }
        }
        if n.kind() == "call" {
            if let Some((url, template)) = test_url(s, n, method) {
                rows.push((row(n), owner.to_owned(), url, template))
            }
        }
        for child in children(n).into_iter().rev() {
            stack.push((child, owner))
        }
    }
    rows
}
