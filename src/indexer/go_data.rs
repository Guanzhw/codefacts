//! Bound memory use on large, generated Go test fixtures. Keep offsets,
//! declarations, comments and original text. Decline unknown initializer syntax.
use sha2::{Digest, Sha256};
use std::io::{Read, Seek};
pub(super) fn same_bytes(
    file: &mut std::fs::File,
    limit: u64,
    expected: &str,
) -> std::io::Result<bool> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 32768];
    let mut input = file.take(limit + 1);
    while input.limit() != 0 {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    if input.limit() > 0 && hex::encode(hasher.finalize()) == expected {
        return Ok(true);
    }
    file.rewind()?;
    Ok(false)
}
fn ident(s: &str) -> bool {
    let mut a = s.bytes();
    a.next()
        .is_some_and(|v| v.is_ascii_alphabetic() || v == b'_')
        && a.all(|v| v.is_ascii_alphanumeric() || v == b'_')
}
fn row(mut src: &str) -> bool {
    let mut level = 0usize;
    while !src.is_empty() {
        src = src.trim_start();
        if src.is_empty() || src.starts_with("//") {
            break;
        }
        match src.as_bytes()[0] {
            b'{' => level += 1,
            b'}' if level > 0 => level -= 1,
            b',' | b':' => {}
            b'"' => {
                let mut quoted = src.char_indices().skip(1);
                loop {
                    match quoted.next() {
                        Some((_, '\\')) => {
                            if quoted.next().is_none() {
                                return false;
                            }
                        }
                        Some((i, '"')) => {
                            src = &src[i + 1..];
                            break;
                        }
                        None => return false,
                        _ => (),
                    }
                }
                continue;
            }
            b'[' => {
                let element = src.trim_start_matches("[]");
                if !["int", "byte", "rune", "string", "uint32", "uint16", "uint8"]
                    .iter()
                    .any(|ty| element.strip_prefix(ty).is_some_and(|r| r.starts_with('{')))
                {
                    return false;
                }
                src = &element[element.find('{').unwrap()..];
                continue;
            }
            v if v.is_ascii_alphanumeric() || v == b'_' => {
                let end = src
                    .bytes()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_')
                    .count();
                if matches!(
                    &src[..end],
                    "func"
                        | "var"
                        | "const"
                        | "type"
                        | "go"
                        | "map"
                        | "struct"
                        | "import"
                        | "interface"
                        | "package"
                ) {
                    return false;
                }
                src = src[end..].trim_start();
                if src.starts_with(['{', '[']) {
                    return false;
                }
                continue;
            }
            _ => return false,
        }
        src = &src[1..];
    }
    level == 0
}
pub(super) fn skeleton(src: &str) -> Option<String> {
    let mut lines = src.split_inclusive('\n');
    let first = lines.next()?;
    if !first.starts_with("// Code generated ") || !first.trim_end().ends_with("DO NOT EDIT.") {
        return None;
    }
    let mut pkg = false;
    let mut start = first.len();
    loop {
        let raw = lines.next()?;
        let line = raw.trim();
        start += raw.len();
        if line.is_empty()
            || line.starts_with("//") && !line.starts_with("//go:") && !line.contains("+build")
        {
            continue;
        }
        if !pkg && line.strip_prefix("package ").is_some_and(ident) {
            pkg = true;
            continue;
        }
        if !pkg {
            return None;
        }
        let (name, ty) = line.strip_prefix("var ")?.split_once(" = ")?;
        let mut ty = ty.strip_prefix("[]")?.strip_suffix('{')?;
        while let Some(a) = ty.strip_prefix('[') {
            let (size, after) = a.split_once(']')?;
            if !size.bytes().all(|v| v.is_ascii_digit()) {
                return None;
            }
            ty = after;
        }
        if !ident(name) || !ident(ty) {
            return None;
        }
        break;
    }
    let mut copy = src.as_bytes().to_vec();
    let mut done = false;
    for raw in lines {
        let line = raw.trim();
        let end = start + raw.len();
        if !line.is_empty() {
            if done {
                return None;
            }
            if line == "}" {
                done = true
            } else if line.starts_with('{') && row(line) {
                for b in &mut copy[start..end] {
                    if !matches!(*b, b'\r' | b'\n') {
                        *b = b' '
                    }
                }
            } else {
                return None;
            }
        }
        start = end;
    }
    done.then(|| String::from_utf8(copy).expect("only complete lines replaced"))
}

#[cfg(test)]
mod tests {
    use super::skeleton;
    use crate::{
        indexer::{go_receiver, CodeParser, Extractor},
        types::Language,
    };
    use std::collections::HashMap;
    const PREFIX:&str="// Code generated by unit. DO NOT EDIT.\n\npackage sample\n\n// data\nvar table = []Entry{\n";
    #[test]
    fn compressed_tables_preserve_source_spans_and_all_extracted_facts() {
        for (ty, s) in [
            (
                "[]Entry",
                r#"{s: "\uabcd", a: [][]rune{{0xf0, 12}}, b: true}, // λ"#,
            ),
            ("[][4]int", "{1, 2, lo, hi}, // 界"),
            ("[][]byte", "{0x30, 1},"),
        ] {
            let src = format!(
                "{}{}}}\n",
                PREFIX.replace("[]Entry", ty),
                format!("\t{s}\n").repeat(25)
            );
            for original in [src.clone(), src.replace('\n', "\r\n")] {
                let file = "table_test.go";
                let reduced = skeleton(&original).unwrap();
                assert_eq!(reduced.len(), original.len());
                let run = |input: &str| {
                    let tree = CodeParser::new().parse(input, Language::Go).unwrap();
                    assert!(!tree.root_node().has_error());
                    let nodes =
                        Extractor::extract_nodes(&tree, file, Language::Go, &original).unwrap();
                    assert_eq!(nodes.len(), 1);
                    let edges = Extractor::extract_edges(
                        &tree,
                        file,
                        Language::Go,
                        &original,
                        &nodes,
                        &HashMap::new(),
                    )
                    .unwrap();
                    let decl = go_receiver::declarations(&tree, &original);
                    (serde_json::to_value((nodes, edges)).unwrap(), decl)
                };
                assert_eq!(run(&original), run(&reduced));
            }
        }
    }
    #[test]
    fn other_inputs_keep_normal_parsing() {
        for bad in [
            "{s: update()},",
            "{f: func(){}},",
            "{a: User{}},",
            "{a: []Other{}},",
            "{a: []stringalias{}},",
            "{a: Other[U]{}},",
            "{a: []byte{}, b: val[1]},",
            "{a: 0},\\nfunc TestHidden(){}",
            "{a: \"//\", b: danger()},",
            "{a: /* */ other},",
            "{a: 'x'},",
            "{a: id.Func},",
            "{s: \"unterminated},",
        ] {
            let src = format!("{PREFIX}\t{bad}\n}}\n");
            assert!(skeleton(&src).is_none(), "{bad}");
        }
        let simple = format!("{PREFIX}\t{{1}},\n}}\n");
        for bad in [
            simple.replace("Code generated", "Written"),
            simple.replace("var table", "//go:build x\nvar table"),
            simple.replace("var table", "import \"testing\"\nvar table"),
            simple.replace("[]Entry", "[]foo.Entry"),
            simple + "func F(){}\n",
        ] {
            assert!(skeleton(&bad).is_none());
        }
    }
}
