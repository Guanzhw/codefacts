//! Additional, conditional evidence from simple Rust assertion operands.
//! Preserve the actual call position. Never interpret arbitrary macro tokens.
use super::*;
use crate::service::Evidence;

// Borrowing a local as a direct argument can change its value, but not
// its concrete type. A new binding, assignment or capture still invalidates
// the hint. Do not follow the reference into the callee or its result.
pub(super) fn call_borrow(var: Node<'_>, body: Node<'_>) -> bool {
    let Some(reference) = var.parent().filter(|p| {
        p.kind() == "reference_expression" && p.child_by_field_name("value") == Some(var)
    }) else {
        return false;
    };
    let Some(call) = reference
        .parent()
        .filter(|p| p.kind() == "arguments")
        .and_then(|args| args.parent())
        .filter(|p| p.kind() == "call_expression")
    else {
        return false;
    };
    let Some(stmt) = call.parent().filter(|s| s.parent() == Some(body)) else {
        return false;
    };
    match stmt.kind() {
        "expression_statement" => stmt.named_child(0) == Some(call),
        "let_declaration" => stmt.child_by_field_name("value") == Some(call),
        _ => false,
    }
}

fn scope_ok(bytes: &[u8], ty: &str) -> Option<bool> {
    let tree = CodeParser::new()
        .parse(std::str::from_utf8(bytes).ok()?, Language::Rust)
        .ok()?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        match n.kind() {
            "macro_definition" => return Some(false),
            "attribute_item" | "inner_attribute_item"
                if n.utf8_text(bytes).ok()?.contains("macro_use") =>
            {
                return Some(false)
            }
            "use_declaration" => {
                let text = n.utf8_text(bytes).ok()?;
                if text.contains('*')
                    || text
                        .split(|c: char| !c.is_alphanumeric() && c != '_')
                        .any(|w| matches!(w, "assert" | "assert_eq" | "assert_ne" | "as"))
                {
                    return Some(false);
                }
            }
            "type_item" if field(n, "name", bytes) == Some(ty) => return Some(false),
            "function_item" => continue,
            _ => {}
        }
        stack.extend(n.named_children(&mut n.walk()));
    }
    Some(true)
}

// Reparse only verified, unqualified, statement-level macro invocations as
// function calls. One ASCII space instead of '!' preserves every coordinate.
fn operands(caller: &CodeNode, name: &str, ty: &str) -> Option<Vec<Hit>> {
    let bytes = caller.body.as_deref()?.as_bytes();
    let original = parse(caller)?;
    let fun = function(&original, caller)?;
    let block = fun.child_by_field_name("body")?;
    let mut marks = HashMap::new();
    let mut text = bytes.to_vec();
    for stmt in block.named_children(&mut block.walk()) {
        if matches!(
            stmt.kind(),
            "function_item" | "macro_definition" | "use_declaration" | "attribute_item"
        ) {
            return None;
        }
        if stmt.kind() != "expression_statement" {
            continue;
        }
        let Some(m) = stmt
            .named_child(0)
            .filter(|n| n.kind() == "macro_invocation")
        else {
            continue;
        };
        let mac = field(m, "macro", bytes)?;
        let count = match mac {
            "assert" => 1,
            "assert_eq" | "assert_ne" => 2,
            _ => continue,
        };
        let bang = m.child(1)?;
        if bang.kind() != "!"
            || m.named_child(1)?.utf8_text(bytes).ok()?.as_bytes().first() != Some(&b'(')
        {
            continue;
        }
        text[bang.start_byte()] = b' ';
        marks.insert(m.start_byte(), (mac, count));
    }
    if marks.is_empty() {
        return None;
    }
    let tree = CodeParser::new()
        .parse(std::str::from_utf8(&text).ok()?, Language::Rust)
        .ok()?;
    if tree.root_node().has_error() {
        return None;
    }
    let func = function(&tree, caller)?;
    let body = func.child_by_field_name("body")?;
    let mut found = vec![];
    for stmt in body.named_children(&mut body.walk()) {
        let Some(&(mac, count)) = marks.get(&stmt.start_byte()) else {
            continue;
        };
        let call = stmt.named_child(0)?;
        if call.kind() != "call_expression" || field(call, "function", bytes) != Some(mac) {
            return None;
        }
        let args = call.child_by_field_name("arguments")?;
        let args = args
            .named_children(&mut args.walk())
            .filter(|n| !n.is_extra())
            .collect::<Vec<_>>();
        for arg in args.get(..count)? {
            let Some((var, token)) = method(*arg, name, bytes) else {
                continue;
            };
            let Some(init) = local_initializer(func, var, bytes, true) else {
                continue;
            };
            if init.kind() != "call_expression" {
                continue;
            }
            let Some((source, row)) =
                origin(func, init, bytes, ty).or_else(|| free_adapter(func, init, bytes))
            else {
                continue;
            };
            let pos = token.start_position();
            let rel = pos.row.checked_sub(func.start_position().row)?;
            if rel == 0 && caller.start_column != 0 {
                continue;
            }
            let col = caller
                .body
                .as_deref()?
                .split('\n')
                .nth(pos.row)?
                .get(..pos.column)?
                .encode_utf16()
                .count();
            found.push(Hit {
                source,
                initializer: caller.start_line + row as u32,
                line: caller.start_line + rel as u32,
                col,
                assertion: format!("{mac}!"),
            });
        }
    }
    Some(found)
}

struct Hit {
    source: Origin,
    initializer: u32,
    line: u32,
    col: usize,
    assertion: String,
}

// Match x.method(...) or an uninterrupted chain starting with it. Do not
// descend into arguments, closures, operators, messages, or nested macros.
fn method<'t>(mut expr: Node<'t>, name: &str, bytes: &[u8]) -> Option<(Node<'t>, Node<'t>)> {
    while expr.kind() == "call_expression" {
        let f = expr.child_by_field_name("function")?;
        if f.kind() != "field_expression" {
            return None;
        }
        expr = f.child_by_field_name("value")?;
        if expr.kind() == "identifier" && field(f, "field", bytes) == Some(name) {
            return Some((expr, f.child_by_field_name("field")?));
        }
    }
    None
}

fn free_adapter(func: Node<'_>, init: Node<'_>, bytes: &[u8]) -> Option<(Origin, usize)> {
    let member = init.child_by_field_name("function")?;
    let base = member.child_by_field_name("value")?;
    if member.kind() != "field_expression"
        || base.kind() != "call_expression"
        || base.child_by_field_name("function")?.kind() != "identifier"
    {
        return None;
    }
    let factory = field(base, "function", bytes)?;
    let mut stack = vec![func];
    while let Some(n) = stack.pop() {
        if n == base {
            continue;
        }
        if n.kind() == "identifier" && n.utf8_text(bytes).ok()?.trim_start_matches("r#") == factory
        {
            return None;
        }
        stack.extend(n.named_children(&mut n.walk()));
    }
    Some((
        Origin::FreeAdapter(field(member, "field", bytes)?.into(), factory.into()),
        init.start_position().row - func.start_position().row,
    ))
}

impl CodeFacts {
    pub(super) fn free_factory(&self, name: &str) -> Result<Option<(String, String)>> {
        let Some(defs) = self.store.rust_review_nodes(name)? else {
            return Ok(None);
        };
        let [f] = defs.as_slice() else {
            return Ok(None);
        };
        if f.kind != NodeKind::Function || f.start_column != 0 {
            return Ok(None);
        }
        let Some(tree) = parse(f) else {
            return Ok(None);
        };
        let Some(fun) = function(&tree, f) else {
            return Ok(None);
        };
        let bytes = f.body.as_deref().unwrap().as_bytes();
        let Some(ret) = field(fun, "return_type", bytes).and_then(nominal) else {
            return Ok(None);
        };
        if fun.child_by_field_name("type_parameters").is_some_and(|n| {
            n.named_children(&mut n.walk())
                .any(|p| field(p, "name", bytes) == Some(ret))
        }) {
            return Ok(None);
        }
        Ok(Some((
            ret.into(),
            format!("{name}() [{}:{}] -> {ret}", f.file_path, f.start_line),
        )))
    }

    pub(super) fn assertion_hints(&self, node: &CodeNode, sites: &mut Vec<Value>) -> Result<bool> {
        let Some(owner) = &node.rust_impl else {
            return Ok(false);
        };
        let (Some(ty), Some(contract)) = (
            nominal(&owner.receiver),
            owner.trait_name.as_deref().and_then(nominal),
        ) else {
            return Ok(false);
        };
        if !node.name.chars().any(char::is_alphanumeric) {
            return Ok(false);
        }
        let Some(bodies) = self.store.rust_assertion_bodies(&node.name)? else {
            return Ok(true);
        };
        if bodies.is_empty() {
            return Ok(false);
        }
        let Some(types) = self.store.rust_review_nodes(ty)? else {
            return Ok(true);
        };
        if !matches!(types.as_slice(), [t] if matches!(t.kind,NodeKind::Struct|NodeKind::Enum)) {
            return Ok(false);
        }
        let Some(same) = self.store.rust_review_set(&node.name, 64)? else {
            return Ok(true);
        };
        if same
            .iter()
            .filter(|m| m.rust_impl.as_ref().and_then(|o| nominal(&o.receiver)) == Some(ty))
            .count()
            != 1
        {
            return Ok(false);
        }
        let mut checked = HashMap::new();
        let mut facts = HashMap::new();
        let mut standard = HashMap::new();
        let mut clipped = false;
        for caller in bodies {
            let Some(hits) = operands(&caller, &node.name, ty).filter(|v| !v.is_empty()) else {
                continue;
            };
            let path = &caller.file_path;
            if !checked.contains_key(path) {
                let valid = self.review_source(path)?.and_then(|s| scope_ok(&s, ty));
                clipped |= valid.is_none();
                checked.insert(path.clone(), valid == Some(true));
            }
            if !checked[path] {
                continue;
            }
            for hit in hits {
                // A macro_rules! in a parent module can replace a standard
                // macro in this file. The Rust query indexes macro definitions
                // as functions. Decline any competing symbol, even if remote.
                let name = hit.assertion.trim_end_matches('!');
                if !standard.contains_key(name) {
                    let defs = self.store.rust_review_nodes(name)?;
                    clipped |= defs.is_none();
                    standard.insert(name.to_owned(), defs.is_some_and(|d| d.is_empty()));
                }
                if !standard[name] {
                    continue;
                }
                if !facts.contains_key(&hit.source) {
                    if facts.len() >= PRODUCERS {
                        return Ok(true);
                    }
                    facts.insert(
                        hit.source.clone(),
                        self.rust_producer(&hit.source, ty, contract, &same, None)?,
                    );
                }
                let Some(proof) = &facts[&hit.source] else {
                    continue;
                };
                if sites.len() >= DISPLAY {
                    return Ok(true);
                }
                let ev = Evidence {
                    file_path: path.clone(),
                    start_line: hit.line,
                    end_line: hit.line,
                    source_hash: self.source_hash(path)?,
                    extractor: "tree-sitter".into(),
                    confidence: "conditional".into(),
                };
                sites.push(
                    json!({"evidence":ev,"call_position":format!("{}:{}",hit.line,hit.col),
                    "match_kind":"rust_receiver","assertion":hit.assertion,
                    "receiver_binding":proof,"receiver_line":hit.initializer,
                    "caller":{"id":caller.id,"name":caller.name,"start_line":caller.start_line},
                    "test_associated":detect_is_test_node(&caller)}),
                );
            }
        }
        Ok(clipped)
    }
}
