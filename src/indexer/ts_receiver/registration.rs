//! Locate a surrounding JS/TS registration in source. A callee's spelling
//! cannot identify a runner or establish execution. No graph facts are added.
use super::{has, named, HashMap, Node};

pub(crate) fn test_path(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or_default();
    file.rsplit_once('.').is_some_and(|(stem, _)| {
        matches!(stem.rsplit('.').next(), Some("test" | "spec"))
            || path
                .split('/')
                .any(|part| matches!(part, "test" | "tests" | "__tests__"))
    })
}

// Stop at the nearest function. In particular, do not attribute helper
// bodies, hooks, nested callbacks or callback defaults to the outer test.
fn registration<'a>(mut child: Node<'_>, src: &'a [u8]) -> Option<(&'a str, u32, &'a str)> {
    let callback = loop {
        let n = child.parent()?;
        match n.kind() {
            "arrow_function" | "function_expression" => {
                if n.child_by_field_name("body")? != child {
                    return None;
                }
                break n;
            }
            "function_declaration"
            | "generator_function"
            | "generator_function_declaration"
            | "method_definition"
            | "class_body"
            | "ERROR" => return None,
            _ => child = n,
        }
    };
    let args = callback.parent().filter(|p| p.kind() == "arguments")?;
    let call = args.parent().filter(|p| p.kind() == "call_expression")?;
    if call.has_error() || has(call, &["?.", "optional_chain", "type_arguments"]) {
        return None;
    }
    let func = call.child_by_field_name("function")?;
    let syntax = func.utf8_text(src).ok()?;
    if !matches!(syntax, "test" | "it" | "t.test") {
        return None;
    }
    let mut values = named(args);
    let key = values.next()?;
    if key.kind() != "string" || values.next()? != callback || values.next().is_some() {
        return None;
    }
    let literal = key.utf8_text(src).ok()?;
    let title = literal.get(1..literal.len().checked_sub(1)?)?;
    if title.len() > 120
        || title.trim().is_empty()
        || title.chars().any(|c| {
            c.is_control() || matches!(c, '\\' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        return None;
    }
    Some((syntax, call.start_position().row as u32 + 1, title))
}

pub(in crate::indexer) fn annotate(
    path: &str,
    callee: Node<'_>,
    source: &[u8],
    fields: &mut HashMap<String, String>,
) {
    if test_path(path) {
        if let Some((syntax, line, name)) = registration(callee, source) {
            fields.insert("ts_test_syntax".into(), syntax.into());
            fields.insert("ts_test_line".into(), line.to_string());
            fields.insert("ts_test_title".into(), name.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{indexer::CodeParser, types::Language};
    fn context(src: &str, file: &str) -> HashMap<String, String> {
        let lang = if file.ends_with(".js") {
            Language::JavaScript
        } else {
            Language::TypeScript
        };
        let tree = CodeParser::new().parse(src, lang).unwrap();
        let pos = src.rfind("send()").unwrap();
        let callee = tree
            .root_node()
            .named_descendant_for_byte_range(pos, pos + 4)
            .unwrap();
        let mut fields = HashMap::new();
        annotate(file, callee, src.as_bytes(), &mut fields);
        fields
    }
    #[test]
    fn syntax_only_tags_the_direct_literal_callback_in_a_test_path() {
        let sample = r#"describe('outer', () => {
  test("不同 | 😀", async () => { await client.send() })
})"#;
        for path in [
            "test/a.ts",
            "spec.ts",
            "a.test.ts",
            "dir/a.spec.js",
            "__tests__/x.js",
            "lib/tests/x.ts",
        ] {
            let x = context(sample, path);
            assert_eq!(x["ts_test_title"], "不同 | 😀");
            assert_eq!(x["ts_test_syntax"], "test");
            assert_eq!(x["ts_test_line"], "2");
        }
        for path in ["testdata/a.ts", "src/a.ts", "tests.ts", "lib/mytest.js"] {
            assert!(context(sample, path).is_empty());
        }
        for src in [
            "it('title', function(){client.send()})",
            "t.test('title', t=>client.send())",
            "test('title', /* runner */async()=>client.send(),)",
        ] {
            assert_eq!(context(src, "case.test.ts")["ts_test_title"], "title");
        }
        for src in [
            "test('title',()=>{ const helper = ()=>client.send() })",
            "test('title',()=>{ function helper(){client.send()} })",
            "test('title',()=>{ class X{run(){client.send()}} })",
            "test('title',()=>later(()=>client.send()))",
            "test('title',(a=client.send())=>a)",
            "test('title',async()=>it.skip('other',()=>client.send()))",
            "test('title',()=>t.test(variable,()=>client.send()))",
            "test('title',()=>client.send(),5000)",
            "test?.('title',()=>client.send())",
            "test.only('title',()=>client.send())",
            "test('  ',()=>client.send())",
            "test('a\\nb',()=>client.send())",
            "beforeAll('title',()=>client.send())",
            "custom.test('title',()=>client.send())",
            "describe('title',()=>client.send())",
            &format!("it('{}', ()=>client.send())", "x".repeat(121)),
        ] {
            for file in ["test.ts", "test.js"] {
                assert!(context(src, file).is_empty(), "{file} {src}");
            }
        }
    }
}
