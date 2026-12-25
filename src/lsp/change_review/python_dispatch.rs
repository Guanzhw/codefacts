//! A definition at a member token may land on one implementation of a
//! class that exists only on one branch. Check the *receiver* independently.
//! Only contrary evidence can change a path. Never add a method from a type.
use super::*;
use tree_sitter::{Node, Tree};

const MAX_PROBES: usize = 8;

fn point(doc: &LspDocument, line: u32, col: u32) -> Option<tree_sitter::Point> {
    let row = doc.source.split('\n').nth(line as usize)?;
    let mut width = 0;
    for (i, ch) in row.char_indices() {
        if width == col {
            return Some(tree_sitter::Point::new(line as usize, i));
        }
        width += ch.len_utf16() as u32;
    }
    None
}
fn ident<'a>(doc: &LspDocument, tree: &'a Tree, line: u32, col: u32) -> Option<Node<'a>> {
    let p = point(doc, line, col)?;
    let n = tree.root_node().named_descendant_for_point_range(p, p)?;
    (n.kind() == "identifier" && n.start_position() == p).then_some(n)
}
fn leaf(n: Node<'_>) -> Option<Node<'_>> {
    match n.kind() {
        "identifier" => Some(n),
        "attribute" => n.child_by_field_name("attribute"),
        _ => None,
    }
}
fn receiver(
    doc: &LspDocument,
    tree: &Tree,
    call: &CodeEdge,
) -> Option<(&'static str, LspPosition)> {
    let (line, col) = token(call, &doc.source)?;
    let id = ident(doc, tree, line, col)?;
    let access = id.parent()?;
    if access.kind() != "attribute" || access.child_by_field_name("attribute") != Some(id) {
        return None;
    }
    let object = access.child_by_field_name("object")?;
    let base_receiver = object.kind() == "call"
        && object
            .child_by_field_name("function")
            .is_some_and(|f| f.kind() == "identifier" && &doc.source[f.byte_range()] == "super")
        && object
            .child_by_field_name("arguments")
            .is_some_and(|args| args.named_child_count() == 0);
    let (method, key) = if base_receiver
        || (object.kind() == "identifier" && &doc.source[object.byte_range()] == "self")
    {
        // self's type location in Pyright is often its parameter. A single
        // named base has a definition of its own that can be inspected.
        let mut f = access;
        while f.kind() != "function_definition" {
            if matches!(f.kind(), "lambda" | "class_definition") {
                return None;
            }
            f = f.parent()?;
        }
        let first = f.child_by_field_name("parameters")?.named_child(0)?;
        if first.kind() != "identifier" || &doc.source[first.byte_range()] != "self" {
            return None;
        }
        let mut body = f.parent()?;
        if body.kind() == "decorated_definition" {
            body = body.parent()?
        }
        let class = body.parent()?;
        if body.kind() != "block" || class.kind() != "class_definition" {
            return None;
        }
        let bases = class.child_by_field_name("superclasses")?;
        if bases.named_child_count() != 1 {
            return None;
        }
        ("textDocument/definition", leaf(bases.named_child(0)?)?)
    } else {
        ("textDocument/typeDefinition", leaf(object)?)
    };
    Some((method, lsp_position_at_byte(&doc.source, key.start_byte())?))
}

fn conditional(doc: &LspDocument, tree: &Tree, loc: &LspLocation) -> Option<u32> {
    if doc.uri != loc.uri || loc.start_line != loc.end_line {
        return None;
    }
    let name = ident(doc, tree, loc.start_line, loc.start_character)?;
    if loc.end_character
        != loc
            .start_character
            .checked_add(doc.source[name.byte_range()].encode_utf16().count() as u32)?
    {
        return None;
    }
    let class = name.parent()?;
    if class.kind() != "class_definition" || class.child_by_field_name("name") != Some(name) {
        return None;
    }
    let mut n = class;
    let mut guard = None;
    loop {
        n = n.parent()?;
        match n.kind() {
            "module" => return guard,
            "if_statement" | "try_statement" | "match_statement" => {
                guard = Some(n.start_position().row as u32 + 1)
            }
            "decorated_definition"
            | "block"
            | "elif_clause"
            | "else_clause"
            | "except_clause"
            | "case_clause" => {}
            _ => return None,
        }
    }
}

fn parse(doc: &LspDocument) -> Option<Tree> {
    let tree = CodeParser::new()
        .parse(&doc.source, Language::Python)
        .ok()?;
    (!tree.root_node().has_error()).then_some(tree)
}

// Run after all ordinary calls. Keep the existing 64-request ceiling,
// provider deadline, hash-checked document set and cleanup allowance.
pub(super) fn review(
    client: &mut LspClient,
    capabilities: &Value,
    docs: &HashMap<&String, &LspDocument>,
    batch: &Batch,
    out: &mut Outcome,
) {
    let room = MAX_PROBES.min(CHECKS.saturating_sub(out.checked));
    let mut probes = 0;
    let mut trees = HashMap::new();
    let mut blocked = HashSet::new();
    for &(t, c) in &out.matched {
        let call = &batch.calls[c];
        let target = &batch.targets[t];
        if call.file_path == target.file_path
            || call
                .metadata
                .as_ref()
                .and_then(|m| m.get("call_form"))
                .map(String::as_str)
                != Some("member")
        {
            continue;
        }
        if probes == room
            || trees.len() >= MAX_PROBES * 2
            || client
                .session
                .review_deadline()
                .is_none_or(|end| Instant::now() >= end)
        {
            out.receiver_limited = true;
            break;
        }
        let Some(&doc) = docs.get(&call.file_path) else {
            continue;
        };
        let Some(tree) = trees
            .entry(doc.relative.as_str())
            .or_insert_with(|| parse(doc))
            .as_ref()
        else {
            continue;
        };
        let Some((method, key)) = receiver(doc, tree, call) else {
            continue;
        };
        if method == "textDocument/typeDefinition"
            && !matches!(
                capabilities["typeDefinitionProvider"],
                Value::Bool(true) | Value::Object(_)
            )
        {
            continue;
        }
        probes += 1;
        let params = json!({
            "textDocument": {"uri": doc.uri},
            "position": {"line":key.line,"character":key.character}
        });
        let Some(value) = client.session.review_request(method, params) else {
            out.receiver_limited = true;
            break;
        };
        let Some(location) = call_review::single_definition(&value) else {
            continue;
        };
        let Some(&base) = docs.values().find(|d| d.uri == location.uri) else {
            continue;
        };
        let Some(tree) = trees
            .entry(base.relative.as_str())
            .or_insert_with(|| parse(base))
            .as_ref()
        else {
            continue;
        };
        let Some(guard) = conditional(base, tree, &location) else {
            continue;
        };
        // A second candidate target for this same call cannot restore a
        // concrete dispatch. Report only this call, not another on its line.
        if blocked.insert(c) {
            let (row, col) = token(call, &doc.source).expect("validated call token");
            out.conditional.push(json!({
                "call":{"file_path":doc.relative,"line":row+1,"column":col,"source_hash":hex::encode(Sha256::digest(&doc.source))},
                "receiver":{"file_path":base.relative,"line":location.start_line+1,"column":location.start_character,"guard_line":guard,"source_hash":hex::encode(Sha256::digest(&base.source))},
                "extractor":format!("pyright {method}"),"confidence":"conditional"
            }));
        }
    }
    out.receiver_checks = probes;
    out.matched.retain(|(_, c)| !blocked.contains(c));
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_zero_argument_super_with_one_enclosing_base_probes_its_class() {
        for (bases, args, expr, expected) in [
            ("Base", "self", "super()", Some("Base")),
            ("lib.Base", "self", "super( )", Some("Base")),
            ("A, B", "self", "super()", None),
            ("A", "other", "super()", None),
            ("A", "self", "super(Child,self)", None),
            ("A", "self", "self.make()", None),
            ("A", "self", "api.super()", None),
            ("A", "self", "my_super()", None),
        ] {
            let doc = LspDocument {
                relative: "demo.py".into(),
                uri: "file:///demo.py".into(),
                language: Language::Python,
                source: format!(
                    "class Child({bases}):\n    def example({args}): return {expr}.run()\n"
                ),
            };
            let tree = parse(&doc).unwrap();
            let mut edge = crate::types::CodeEdge {
                source: "x".into(),
                target: "y".into(),
                kind: crate::types::EdgeKind::Calls,
                file_path: "demo.py".into(),
                line: 2,
                target_name: Some("run".into()),
                metadata: Some(Default::default()),
            };
            let p = lsp_position_at_byte(&doc.source, doc.source.rfind("run").unwrap()).unwrap();
            edge.metadata
                .as_mut()
                .unwrap()
                .insert("call_position".into(), format!("2:{}", p.character));
            let probe = receiver(&doc, &tree, &edge);
            assert_eq!(probe.is_some(), expected.is_some(), "{}", doc.source);
            if let Some(name) = expected {
                let (method, pos) = probe.unwrap();
                assert_eq!(method, "textDocument/definition");
                assert_eq!(pos.line, 0);
                assert_eq!(pos.character as usize, doc.source.find(name).unwrap());
            }
        }
    }

    #[test]
    fn only_exact_top_level_conditional_classes_explain_a_receiver() {
        for (source, expected) in [
            ("if a:\n    pass\nelif b:\n    class Café: pass", Some(1)),
            (
                "try:\n    import a\nexcept OSError:\n    class Café: pass",
                Some(1),
            ),
            ("match a:\n    case 1:\n        class Café: pass", Some(1)),
            ("if a:\n    @wrapper\n    class Café: pass", Some(1)),
            ("if a: pass\nclass Café: pass", None),
            ("if a:\n    def factory():\n        class Café: pass", None),
            ("if a:\n    class Wrapper:\n        class Café: pass", None),
            ("if a:\n    Café = wrapper", None),
        ] {
            let doc = LspDocument {
                relative: "a.py".into(),
                uri: "file:///a.py".into(),
                language: Language::Python,
                source: source.into(),
            };
            let tree = parse(&doc).unwrap();
            let position = lsp_position_at_byte(source, source.find("Café").unwrap()).unwrap();
            let mut loc = LspLocation {
                uri: doc.uri.clone(),
                start_line: position.line,
                end_line: position.line,
                start_character: position.character,
                end_character: position.character + 4,
            };
            assert_eq!(conditional(&doc, &tree, &loc), expected, "{source}");
            loc.end_character += 1;
            assert!(conditional(&doc, &tree, &loc).is_none());
        }
    }
}
