use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use tempfile::tempdir;

fn command(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_codefacts"));
    cmd.args(args)
        .arg("--root")
        .arg(root)
        .arg("--state")
        .arg(root.join("index.sqlite"))
        .args(["--lsp", "off"]);
    cmd
}

fn sites(root: &Path, args: &[&str]) -> String {
    let output = command(root, &["sites"]).args(args).output().unwrap();
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{errors}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn sites_preserve_distinct_receivers_and_refresh_after_same_metadata_edit() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("app")).unwrap();
    let file = root.join("app/main.py");
    let source =
        "def deliver(a, b):\n    a.send(1)\n    b.send(2)\n    # a.send(3)\n    a.flush()\n";
    fs::write(&file, source).unwrap();
    fs::write(root.join("extra.py"), "def other(c):\n    c.send(4)\n").unwrap();
    let args = &["send", "flush", "--path-prefix", "app"];
    let text = sites(root, args);
    for needle in ["main.py", "deliver", "a.send(1)", "b.send(2)", "a.flush()"] {
        assert!(text.contains(needle), "{text}");
    }
    assert_eq!(text.matches("a.send(1)").count(), 1);
    assert!(!text.contains("a.send(3)") && !text.contains("c.send(4)"));
    assert!(text.to_lowercase().contains("receiver"), "{text}");

    let modified = file.metadata().unwrap().modified().unwrap();
    fs::write(&file, source.replace("send", "post")).unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let empty = sites(root, &["send", "--path-prefix", "app"]);
    assert!(
        empty.to_lowercase().contains("fresh") && !empty.contains("main.py"),
        "{empty}"
    );
    assert!(sites(root, &["post"]).contains("a.post(1)"));
    assert!(sites(root, &["send"]).contains("c.send(4)"));
}

#[test]
fn sites_bound_output_and_reject_invalid_arguments() {
    let dir = tempdir().unwrap();
    let body = (0..150)
        .map(|i| format!("    client.send({i})\n"))
        .collect::<String>();
    fs::write(
        dir.path().join("many.py"),
        format!("def run(client):\n{body}"),
    )
    .unwrap();
    let text = sites(dir.path(), &["send", "--max-bytes", "2000"]);
    assert!(
        text.trim_end().len() <= 2000 && text.contains("client.send("),
        "{text}"
    );
    assert!(text.to_lowercase().contains("trunc"), "{text}");
    for args in [
        &["sites"][..],
        &["sites", "client.send"],
        &["sites", "a", "b", "c", "d", "e", "f", "g", "h", "i"],
        &["sites", "send", "--limit", "1"],
        &["sites", "send", "--max-bytes", "1999"],
    ] {
        let output = command(dir.path(), args).output().unwrap();
        assert!(!output.status.success(), "{args:?}");
    }
}

#[test]
fn explore_call_names_is_a_text_only_exclusive_mode() {
    let dir = tempdir().unwrap();
    let js = "function dispatch(a,b) {\n  a.send(7);\n  b.send(8);\n  const ref = b.send;\n}\n";
    fs::write(dir.path().join("send.js"), js).unwrap();
    fs::write(
        dir.path().join("sample.py"),
        "def test_client():\n    assert client.send(7)\n",
    )
    .unwrap();
    let mut child = command(dir.path(), &["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let init = json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{}});
    writeln!(input, "{init}").unwrap();
    let cases = [
        json!({"call_names":["send"],"max_bytes":2000}),
        json!({"test_terms":["test_client","assert"],"max_bytes":2000}),
        json!({"definition_names":["dispatch","test_client"],"max_bytes":2000}),
        json!({"test_terms":["test_client","assert"],"test_listing":true}),
        json!({"name":"send","max_bytes":2000}),
        json!({"query":"Where is send() called?","max_bytes":2000}),
        json!({"query":"谁调用了 send？","max_bytes":2000}),
        json!({"name":"send","definition_names":["send"]}),
        json!({"name":"send","query":"send"}),
        json!({"name":"send","file_path":"send.js"}),
        json!({"name":["send"]}),
        json!({"name":"obj.send"}),
        json!({"name":"send()"}),
        json!({"name":"send", "max_bytes":1999}),
        json!({"test_listing":true}),
        json!({"test_terms":["assert"],"test_listing":"yes"}),
        json!({"call_names":["send"],"test_listing":false}),
        json!({"definition_names":["dispatch"],"test_terms":["dispatch"]}),
        json!({"definition_names":["dispatch"],"call_names":["send"]}),
        json!({"definition_names":["dispatch"],"query":"send"}),
        json!({"definition_names":["dispatch"],"reads":[]}),
        json!({"definition_names":["dispatch"],"file_path":"send.js"}),
        json!({"definition_names":"dispatch"}),
        json!({"test_terms":["send"],"call_names":["send"]}),
        json!({"test_terms":[]}),
        json!({"test_terms":["send"],"query":"send"}),
        json!({"call_names":["send"],"query":"send"}),
        json!({"call_names":["send"],"reads":[{"file_path":"send.js"}]}),
        json!({"call_names":["send"],"file_path":"send.js"}),
        json!({"call_names":["send"],"start_line":1}),
        json!({"call_names":[]}),
        json!({"state_fields":[]}),
        json!({"file_path":"send.js","state_fields":[]}),
        json!({"file_path":"sample.py","state_fields":[],"reads":[]}),
        json!({"file_path":"sample.py","state_fields":["x"],"query":"x"}),
        json!({"file_path":"sample.py","state_fields":["x"],"start_line":1}),
        json!({"file_path":"sample.py","state_fields":"x"}),
        json!({"file_path":"sample.py","state_fields":["self.x"]}),
    ];
    for (i, args) in cases.iter().enumerate() {
        let req = json!({"jsonrpc":"2.0","id":i+1,"method":"tools/call",
            "params":{"name":"explore","arguments":args}});
        writeln!(input, "{req}").unwrap();
    }
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), cases.len() + 1);
    let result = &replies[1]["result"];
    assert_eq!(result["isError"], false, "{result}");
    assert!(result.get("structuredContent").is_none());
    assert_eq!(result["content"].as_array().unwrap().len(), 1);
    assert_eq!(result["content"][0]["type"], "text");
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("a.send(7)") && text.contains("b.send(8)"),
        "{text}"
    );
    assert!(!text.contains("const ref"));
    let tests = &replies[2]["result"];
    assert_eq!(tests["isError"], false, "{tests}");
    assert!(tests["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("assert client.send(7)"));
    let defs = &replies[3]["result"];
    assert_eq!(defs["isError"], false, "{defs}");
    assert!(defs.get("structuredContent").is_none());
    let text = defs["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("function dispatch")
            && text.contains("def test_client")
            && text.len() <= 2000,
        "{text}"
    );
    let list = replies[4]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        list.contains("test_client")
            && list.contains("locations only")
            && !list.contains("assert client"),
        "{list}"
    );
    let paired = &replies[5]["result"];
    assert_eq!(paired["isError"], false, "{paired}");
    assert!(paired.get("structuredContent").is_none());
    let t = paired["content"][0]["text"].as_str().unwrap();
    assert!(
        t.len() <= 2000
            && t.contains("?2:   a.send(7)")
            && t.contains("?3:   b.send(8)")
            && t.contains("Definitions 0/0")
            && !t.contains("const ref"),
        "{t}"
    );
    for r in &replies[6..8] {
        assert_eq!(r["result"], *paired);
    }
    for reply in &replies[8..] {
        assert_eq!(reply["result"]["isError"], true, "{reply}");
    }
}

#[test]
fn sites_use_python_name_lines_and_escape_terminal_control_sequences() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("calls.py"),
        "def invoke(client):\n    (client\n        .nested\n        .send('中文'))  # \x1b[31mred\n").unwrap();
    let text = sites(dir.path(), &["send"]);
    assert!(text.contains(">4: .send('中文')"), "{text}");
    assert!(!text.contains('\x1b'));
    assert!(text.contains("red"));
}

#[test]
fn sites_report_limits_of_annotation_candidates() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("A.java"),
        "class A {\n @Override\n public String toString() { return \"A\"; }\n}\n",
    )
    .unwrap();
    let text = sites(dir.path(), &["Override"]);
    assert!(
        text.contains("candidates") && text.contains("annotations"),
        "{text}"
    );
}

#[test]
fn sites_distinguish_identically_named_callers_without_choosing_the_callee() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("app.py"),
        "class Left:\n    def forward(self):\n        self.a.run()\nclass Right:\n    def forward(self):\n        self.b.run()\n").unwrap();
    let text = sites(root, &["run"]);
    for fragment in [
        "Left.forward",
        "Right.forward",
        "self.a.run()",
        "self.b.run()",
    ] {
        assert!(text.contains(fragment), "{text}");
    }
    assert!(text.contains("Verify receivers") || text.contains("Check receivers"));
}

#[test]
fn tests_scopes_keep_generated_examples_distinct_and_fresh() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let file = root.join("sample.py");
    let source = "def test_fixture_a():\n    create('''\n        request.addfinalizer(close)\n        raise OSError()\n    ''')\n    assert ran == 1\n\ndef test_fixture_b():\n    request.addfinalizer(close)\n\ndef test_fixture_c():\n    raise OSError()\n";
    fs::write(&file, source).unwrap();
    fs::write(root.join("sample.pyx.py"), source).unwrap();
    let run = || {
        let result = command(
            root,
            &[
                "tests",
                "FIXTURE",
                "addfinalizer",
                "raise",
                "--path-prefix",
                "sample.py",
            ],
        )
        .output()
        .unwrap();
        assert!(result.status.success(), "{:?}", result.stderr);
        String::from_utf8(result.stdout).unwrap()
    };
    let text = run();
    assert!(
        text.contains("Lexical only") && text.contains("6:     assert ran == 1"),
        "{text}"
    );
    assert!(
        text.contains("1 matches")
            && !text.contains("test_fixture_b")
            && !text.contains("sample.pyx")
    );
    let modified = file.metadata().unwrap().modified().unwrap();
    fs::write(&file, source.replacen("raise", "print", 1)).unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    assert!(run().contains("0 matches"));
}

#[test]
fn tests_scopes_bound_output_and_validate_arguments() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("x.py"),format!("def test_large():\n    print('{}')\ndef test_small():\n    # x\x1b[31m\n    print('ok')\n","文".repeat(900))).unwrap();
    let output = command(root, &["tests", "print", "--max-bytes", "2000"])
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.trim_end().len() <= 2000
            && text.contains("output truncated")
            && text.contains("[body omitted")
            && text.contains("print('ok')")
            && !text.contains('\x1b'),
        "{text}"
    );
    for args in [
        &["tests"][..],
        &["tests", "a.b"],
        &["tests", "a", "--limit", "2"],
        &["tests", "a", "--max-bytes", "1000"],
    ] {
        assert!(
            !command(root, args).output().unwrap().status.success(),
            "{args:?}"
        );
    }
}

fn defs(root: &Path, args: &[&str]) -> String {
    let result = command(root, &["defs"]).args(args).output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap()
}

#[test]
fn defs_preserve_alternatives_scope_and_refresh() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("app")).unwrap();
    let file = root.join("app/a.py");
    let src="class A:\n    def run(self):\n        return 'a'\nclass B:\n    def run(self):\n        return 'b'\n";
    fs::write(&file, src).unwrap();
    fs::write(
        root.join("other.js"),
        "function $entry() { return '\x1b'; } function run() {}",
    )
    .unwrap();
    fs::write(root.join("notes.md"), "# absent\n").unwrap();
    let text = defs(root, &["run", "absent", "$entry"]);
    assert!(!text.to_ascii_lowercase().contains("truncated"), "{text}");
    for needle in [
        "run: 3",
        "A.run",
        "B.run",
        "app/a.py:2-3",
        "app/a.py:5-6",
        "absent: 0",
        "missing",
        "sha256=",
        "1: function $entry",
        "3:         return 'a'",
        "6:         return 'b'",
    ] {
        assert!(text.contains(needle), "{needle}: {text}");
    }
    assert!(
        !text.contains('\x1b') && !text.contains("} function run"),
        "{text}"
    );
    let modified = file.metadata().unwrap().modified().unwrap();
    fs::write(&file, src.replace("'a'", "'q'")).unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let text = defs(root, &["run", "--path-prefix", "app"]);
    assert!(
        text.contains("run: 2") && text.contains("return 'q'") && !text.contains("other.js"),
        "{text}"
    );
}

#[test]
fn defs_prioritize_unique_names_and_never_split_bodies() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut src = (0..260)
        .map(|i| format!("class T{i}:\n    def run(self): pass\n"))
        .collect::<String>();
    src.push_str(&format!(
        "def huge():\n    return '{}'\ndef small(): return 42\n",
        "界".repeat(2000)
    ));
    fs::write(root.join("many.py"), src).unwrap();
    let text = defs(
        root,
        &["run", "huge", "small", "missing", "--max-bytes", "2000"],
    );
    assert!(
        text.len() <= 2000
            && text.contains("run: 257+")
            && text.contains("huge: 1 | 1 listed | 0 bodies truncated")
            && !text.contains("def huge")
            && text.contains("def small(): return 42")
            && text.contains("missing: 0"),
        "{text}"
    );
    for args in [
        &[][..],
        &["1abc"],
        &["a..b"],
        &["a."],
        &[".a"],
        &["a.1b"],
        &["a.b*"],
        &["ü"],
        &["a", "b", "c", "d", "e", "f", "g", "h", "i"],
        &["run", "--max-bytes", "32001"],
        &["run", "--path-prefix", ".."],
        &["run", "--limit", "1"],
    ] {
        assert!(
            !command(root, &["defs"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success(),
            "{args:?}"
        );
    }
}

#[test]
fn decorated_python_scopes_keep_one_range_but_distinct_declarations() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let src = r#"from typing import overload

class A:
    @classmethod
    def make(cls):
        return cls()  # trailing comment

class B:
    @classmethod
    def make(cls):
        return cls()

class C:
    @property
    def state(self):
        return 42

    @state.setter
    def state(self, value):
        pass

@overload
def convert(v: int) -> int: ...
@overload
def convert(v: str) -> str: ...
def convert(v):
    return v

@wrap
@mark
def test_generated():
    assert convert("example") == "example"
"#;
    fs::write(root.join("sample.py"), src).unwrap();
    let out = defs(root, &["make", "state", "convert", "test_generated"]);
    assert!(
        out.contains("make: 2 | 2 listed | 2 bodies")
            && out.contains("A.make sample.py:4-6")
            && out.contains("B.make sample.py:9-11"),
        "{out}"
    );
    assert_eq!(out.matches("@classmethod").count(), 2);
    assert!(
        out.contains("state: 2 | 2 listed | 2 bodies")
            && out.contains("def state(self, value)")
            && out.contains("def state(self):"),
        "{out}"
    );
    assert!(
        out.contains("convert: 3 | 3 listed | 3 bodies")
            && out.contains("test_generated: 1 | 1 listed | 1 bodies"),
        "{out}"
    );
    let tests = command(root, &["tests", "example"]).output().unwrap();
    assert!(tests.status.success());
    let body = String::from_utf8(tests.stdout).unwrap();
    assert!(
        body.contains("1 matches | 1 cited | 1 complete")
            && body.contains("@wrap")
            && body.contains("@mark"),
        "{body}"
    );
}

#[test]
fn defs_oversized_class_adds_scoped_ranges_after_the_directory() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let file = root.join("scope.py");
    let src=format!("def before(): pass\nclass Large:\n    note = '{}'\n    @classmethod\n    def open(cls):\n        def nested(): pass\n        return nested()\n    async def close(self): pass\ndef after(): pass\n", "界".repeat(950));
    fs::write(&file, &src).unwrap();
    let text = defs(root, &["Large", "--max-bytes", "2000"]);
    assert!(
        text.len() <= 2000
            && text.contains("body omitted, sha256=")
            && text.contains("  4-7 open\n")
            && text.contains("  8-8 close\n")
            && !text.contains("before")
            && !text.contains("after")
            && !text.contains("note ="),
        "{text}"
    );
    assert_eq!(text.matches(" open\n").count(), 1);
    for args in [&["Large"][..], &["Large", "other", "--max-bytes", "2000"]] {
        assert!(!defs(root, args).contains("indexed functions within range"));
    }
    let modified = file.metadata().unwrap().modified().unwrap();
    fs::write(&file, src.replace("close", "clear")).unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let changed = defs(root, &["Large", "--max-bytes", "2000"]);
    assert!(changed.contains("  8-8 clear\n") && !changed.contains(" close\n"));
    fs::write(root.join("other.py"), "class Large: pass\n").unwrap();
    assert!(
        !defs(root, &["Large", "--max-bytes", "2000"]).contains("indexed functions within range")
    );
}

#[test]
fn defs_scoped_ranges_respect_utf8_budget_and_avoid_non_classes() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let methods = (0..100)
        .map(|i| format!("    def method_with_long_name_{i}(self): pass\n"))
        .collect::<String>();
    fs::write(
        root.join("src.py"),
        format!("class Outer:\n{methods}def factory():\n{methods}"),
    )
    .unwrap();
    let text = defs(root, &["Outer", "--max-bytes", "2000"]);
    assert!(
        text.len() <= 2000
            && text.contains(", truncated\n")
            && text.contains("method_with_long_name_0\n")
            && !text.contains("method_with_long_name_99\n"),
        "{text}"
    );
    assert!(
        !defs(root, &["factory", "--max-bytes", "2000"]).contains("indexed functions within range")
    );
}

#[test]
fn defs_class_ranges_exclude_trailing_comments_but_keep_multiline_strings() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let src = format!(
        r####"class Long:
    note = '{}'
    def one(self):
        return 1

        # Not part of one.
        # Still a comment.
    def two(self):
        return """content
# This is inside the string."""
        # A comment after the string.
    def three(self): return "#"
"####,
        "x".repeat(2400)
    );
    fs::write(root.join("source.py"), src).unwrap();
    let text = defs(root, &["Long", "--max-bytes", "2000"]);
    for span in ["  3-4 one\n", "  8-10 two\n", "  12-12 three\n"] {
        assert!(text.contains(span), "{text}");
    }
}

#[test]
fn state_groups_exact_self_syntax_with_operations_and_lexical_scope() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("signals.py");
    let code = r#"class A:
    def bind(self, other):
        self.items: dict
        self.items = {}
        self.items[self.key] = 1
        self.items['a'] += 2
        self.items['a'].discard(2)
        def cleanup():
            del self.items['a']
        self.items()
        other.items = 0
        # self.items.clear()
        note = "self.items"
        self.items.child = other
        界 = self.items; self.items.clear()
class B:
    def bind(self):
        self.items = {}
"#;
    fs::write(&file, code).unwrap();
    let query = || {
        let result = command(dir.path(), &["state", "signals.py", "items", "absent"])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    };
    let text = query();
    for wanted in [
        "sha256=",
        "absent: no matching sites",
        "@3:13 items DECL A.bind",
        "@4:13 items SET A.bind",
        "@5:13 items SET A.bind",
        "@6:13 items UPDATE A.bind",
        "@7:13 items CALL.discard A.bind",
        "items DEL A.bind.cleanup",
        "@14:13 items READ",
        "@15:19 items READ A.bind",
        "items CALL.clear A.bind",
        "items SET B.bind",
        "shown 10/10",
    ] {
        assert!(text.contains(wanted), "{wanted}\n{text}");
    }
    for unwanted in [
        "other.items",
        "note =",
        "self.items()",
        "# self.items",
        " key READ",
    ] {
        assert!(!text.contains(unwanted), "{text}");
    }
    let stamp = file.metadata().unwrap().modified().unwrap();
    fs::write(&file, code.replace("clear()", "reset()")).unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    let text = query();
    assert!(
        text.contains("CALL.reset") && !text.contains("CALL.clear"),
        "{text}"
    );
}

#[test]
fn state_reports_omissions_and_rejects_unsupported_input() {
    let dir = tempdir().unwrap();
    let src = format!(
        "class Service:\n    def run(self):\n{}",
        "        self.rows.append('你好')\n".repeat(100)
    );
    fs::write(dir.path().join("ok.py"), src).unwrap();
    fs::write(dir.path().join("syntax.py"), "def broken(\n").unwrap();
    let result = command(dir.path(), &["state", "ok.py", "--max-bytes", "2000"])
        .output()
        .unwrap();
    let text = String::from_utf8(result.stdout).unwrap();
    assert!(
        result.status.success()
            && text.len() <= 2000
            && text.contains("rows=100")
            && text.contains("/100 truncated"),
        "{text}"
    );
    for args in [
        &[][..],
        &["ok.py", "--max-bytes", "1999"],
        &["syntax.py"],
        &["no.py"],
        &["../ok.py"],
        &["ok.py", "--query", "x"],
        &["ok.py", "self.rows"],
    ] {
        assert!(
            !command(dir.path(), &["state"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success(),
            "{args:?}"
        );
    }
}

#[test]
fn listing_tests_preserves_locations_across_large_bodies_and_caps() {
    let d = tempdir().unwrap();
    let p = d.path().join("test_options.py");
    let write = |count| {
        let body: String = (0..count)
            .map(|i| {
                format!(
                    "def test_flag_value_{i}():\n    # sentinel_token {}\n    pass\n\n",
                    "large".repeat(500)
                )
            })
            .collect();
        fs::write(&p, body).unwrap();
    };
    let query = || {
        let out = command(
            d.path(),
            &["tests", "sentinel_token", "--list", "--max-bytes", "2000"],
        )
        .output()
        .unwrap();
        assert!(out.status.success());
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.len() <= 2000 && !text.contains("largelarge"), "{text}");
        text
    };
    write(4);
    let all = query();
    assert!(
        all.matches("## test_options.py").count() == 1
            && all.contains("13-15 | test_flag_value_3")
            && all.contains("4 matches | 4 cited | locations only"),
        "{all}"
    );
    write(80);
    let capped = query();
    assert!(
        capped.contains("80 matches") && capped.contains("output truncated"),
        "{capped}"
    );
    write(0);
    assert!(query().contains("0 matches | 0 cited"));
    for args in [
        &["tests", "--list", "--list", "abc"][..],
        &["defs", "--list", "abc"],
        &["tests", "--list"],
    ] {
        assert!(!command(d.path(), args).output().unwrap().status.success());
    }
}

#[test]
fn python_fixture_at_repository_root_matches_nested_tests_without_graph_relabeling() {
    let d = tempdir().unwrap();
    let root = d.path();
    for path in ["tests", "pkg/tests", "tests_extra", "src"] {
        fs::create_dir_all(root.join(path)).unwrap();
        fs::write(
            root.join(path).join("conftest.py"),
            "@fixture\ndef serialized_user():\n    return record.dump()\n",
        )
        .unwrap();
    }
    fs::write(
        root.join("tests/other.js"),
        "function helper(){ return record.dump(); }\n",
    )
    .unwrap();
    let run = |args: &[&str]| {
        let out = command(root, &["tests", "dump"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    let list = run(&["--list"]);
    assert!(
        list.contains("2 matches | 2 cited")
            && list.contains("## tests/conftest.py")
            && list.contains("## pkg/tests/conftest.py"),
        "{list}"
    );
    assert!(
        !list.contains("other.js")
            && !list.contains("tests_extra")
            && !list.contains("src/conftest")
    );
    let body = run(&["--path-prefix", "tests"]);
    assert!(
        body.contains("1 matches | 1 cited")
            && body.contains("return record.dump()")
            && !body.contains("pkg/tests"),
        "{body}"
    );
    let db = rusqlite::Connection::open(root.join("index.sqlite")).unwrap();
    let flagged: i64 = db.query_row("SELECT max(is_test) FROM nodes WHERE file_path='tests/conftest.py' AND name='serialized_user'", [], |row| row.get(0)).unwrap();
    assert_eq!(flagged, 0);
}

#[test]
fn exact_display_names_filter_before_the_cap_and_retain_decorators() {
    let d = tempdir().unwrap();
    let root = d.path();
    let mut src = (0..260)
        .map(|i| format!("class T{i}:\n    def save(self): pass\n"))
        .collect::<String>();
    src.push_str("class Last:\n    @classmethod\n    def save(cls): return 'left'\n");
    let path = root.join("a.py");
    fs::write(&path, &src).unwrap();
    fs::write(
        root.join("b.py"),
        "class Last:\n    def save(self): return 'right'\n",
    )
    .unwrap();
    let text = defs(
        root,
        &[
            "Last.save",
            "last.save",
            "Unknown.save",
            "save",
            "--max-bytes",
            "2000",
        ],
    );
    assert!(
        text.contains("Last.save: 2 | 2 listed")
            && text.contains("last.save: 0")
            && text.contains("Unknown.save: 0")
            && text.contains("save: 257+")
            && text.contains("a.py:522-523")
            && text.contains("Last.save b.py:2-2"),
        "{text}"
    );
    let exact = defs(root, &["Last.save", "--max-bytes", "2000"]);
    assert!(
        exact.contains("Last.save: 2 | 2 listed | 2 bodies")
            && exact.contains("@classmethod")
            && exact.contains("return 'right'"),
        "{exact}"
    );
    let first = defs(root, &["Last.save", "--path-prefix", "a.py"]);
    assert!(
        first.contains("Last.save: 1 | 1 listed | 1 bodies")
            && !first.contains("right")
            && !first.contains("T0.save"),
        "{first}"
    );
    let stamp = path.metadata().unwrap().modified().unwrap();
    fs::write(&path, src.replace("Last", "Next")).unwrap();
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    let after = defs(root, &["Last.save", "Next.save"]);
    assert!(
        after.contains("Last.save b.py:2-2")
            && after.contains("Next.save a.py:522-523")
            && !after.contains("Last.save a.py"),
        "{after}"
    );
}

#[test]
fn qualified_names_keep_overloads_and_distinct_setters() {
    let d = tempdir().unwrap();
    fs::write(d.path().join("a.py"),"class X:\n    @overload\n    def go(self, v: int): ...\n    @overload\n    def go(self, v: str): ...\n    def go(self, v): return v\n    @property\n    def val(self): return 1\n    @val.setter\n    def val(self, v): pass\nclass Y:\n    def go(self): pass\n").unwrap();
    let text = defs(d.path(), &["X.go", "X.val"]);
    assert!(
        text.contains("X.go: 3 | 3 listed | 3 bodies")
            && text.contains("X.val: 2 | 2 listed | 2 bodies")
            && text.matches("@overload").count() == 2
            && text.contains("decorators from L9")
            && text.contains("9: @val.setter")
            && !text.contains("Y.go"),
        "{text}"
    );
}

#[test]
fn qualified_decorators_are_verified_without_including_unrelated_lines() {
    let d = tempdir().unwrap();
    fs::write(d.path().join("a.py"),"class X:\n    # @not_a_decorator\n    def first(self): pass\n    @mod.wrap(\n        3,\n    )\n    async def other(self): pass\n").unwrap();
    let text = defs(d.path(), &["X.first", "X.other"]);
    assert!(
        text.contains("4: @mod.wrap(")
            && text.contains("7:     async def other")
            && !text.contains("@not_a_decorator"),
        "{text}"
    );
}

fn explore_name(root: &Path, args: &[&str]) -> String {
    let output = command(root, &["explore"]).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn project_markers_retract_and_restore_source_packages_after_restart() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let pkg = root.join("src/dist");
    fs::create_dir_all(&pkg).unwrap();
    let manifest = root.join("pyproject.toml");
    let init = pkg.join("__init__.py");
    let script = pkg.join("helpers.py");
    let contents = "def publish():\n    return 42\n\ndef prepare():\n    return publish()\n";
    fs::write(&script, contents).unwrap();
    let read = || explore_name(root, &["--name", "publish"]);
    assert!(read().contains("No indexed matches"));
    fs::write(&init, "").unwrap();
    assert!(read().contains("No indexed matches"));
    fs::write(&manifest, "[project]\nname='dist'\n").unwrap();
    let first = read();
    assert!(
        first.contains("D publish") && first.contains("?5:     return publish()"),
        "{first}"
    );
    let stamp = script.metadata().unwrap().modified().unwrap();
    fs::write(&script, contents.replace("42", "99")).unwrap();
    fs::File::options()
        .write(true)
        .open(&script)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    let changed = read();
    assert!(
        changed.contains("return 99") && !changed.contains("return 42"),
        "{changed}"
    );
    for marker in [&init, &manifest] {
        fs::remove_file(marker).unwrap();
        assert!(read().contains("No indexed matches"));
        fs::write(marker, "").unwrap();
        assert!(read().contains("D publish"));
    }
    fs::write(root.join(".ignore"), "/src/dist/\n").unwrap();
    assert!(read().contains("No indexed matches"));
}

#[test]
fn source_questions_preserve_boundaries_for_multiline_calls_and_old_snapshots() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let p = root.join("api.ts");
    let ts =
        "class C {\n  start() {\n    return this\n      .end()\n  }\n  end() { return '😀' }\n}\n";
    fs::write(&p, ts).unwrap();
    let run = |q: &str| explore_name(root, &[q, "--max-bytes", "2000"]);
    let question = "How does start reach end?";
    let t = run(question);
    assert!(
        t.contains("Call sites to inspect")
            && t.contains("4:       .end()")
            && t.contains(" @ 4:7"),
        "{t}"
    );
    for q in [
        "start end",
        "How does `start()`() reach end?",
        "How does start reach end(1)?",
        "How does start reach end after reload?",
        "How does Start reach end?",
        "Which method calls start and end?",
    ] {
        assert!(!run(q).contains("Call sites to inspect"), "{q}");
    }
    fs::write(root.join("bad.py"), [0xff, 0xff]).unwrap();
    let limited = run(question);
    assert!(
        limited.contains("partial") && !limited.contains("Static call path"),
        "{limited}"
    );
    fs::remove_file(root.join("bad.py")).unwrap();
    fs::write(
        &p,
        "class C {\n start(){ return () => this.end(); }\n end(){}\n}\n",
    )
    .unwrap();
    let later = run(question);
    assert!(
        !later.contains("Static call path") && !later.contains("4:       .end()"),
        "{later}"
    );
    fs::remove_file(p).unwrap();
    let gone = run(question);
    assert!(
        !gone.contains("Call sites to inspect") && !gone.contains("api.ts"),
        "{gone}"
    );
}

#[test]
fn explicit_call_questions_rank_locations_without_asserting_receiver_identity() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("src")).unwrap();
    let path = root.join("src/client.py");
    let body="class A:\n    def entry(self, worker):\n        return '😀', worker.hop()\n\nclass B:\n    def hop(self, client):\n        return client.finish()\n\nclass C:\n    def finish(self): pass\n";
    fs::write(&path, body).unwrap();
    fs::write(
        root.join("other.py"),
        "class Other:\n    def finish(self): return 'different'\n",
    )
    .unwrap();
    for q in [
        "How does entry reach finish?",
        "从 entry 到 finish 的调用链是什么？",
        "how does `entry()` call finish()?",
    ] {
        let t = explore_name(root, &[q, "--max-bytes", "2000"]);
        assert!(t.len() <= 2000, "{t}");
        for term in [
            "Ambiguous endpoints",
            "? check receiver",
            "entry",
            "finish",
            "worker.hop()",
            "client.finish()",
            "sha256=",
            "No verified path shown",
            "other.py",
        ] {
            assert!(t.contains(term), "{term} {t}");
        }
        assert!(!t.contains("Static call path"), "{t}");
    }
    let scoped = explore_name(
        root,
        &["How does entry reach finish?", "--path-prefix", "src"],
    );
    assert!(
        !scoped.contains("other.py")
            && !scoped.contains("Ambiguous endpoints")
            && scoped.contains("? check receiver"),
        "{scoped}"
    );
    for q in [
        "entry finish",
        "How does entry reach nonexistent?",
        "How does entry reach finish twice?",
        "How does entry reach finish(1)?",
        "How does A.entry reach finish?",
        "How does entry reach entry?",
        "How does finish reach entry?",
        "How does entry\nreach finish?",
        "从 entry 到 finish 的调用链是什么？还有呢",
    ] {
        let t = explore_name(root, &[q]);
        assert!(!t.contains("Call sites to inspect"), "{q} {t}");
    }
    let modified = path.metadata().unwrap().modified().unwrap();
    fs::write(&path, body.replace("worker.hop()", "worker.pop()")).unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let edited = explore_name(root, &["How does entry reach finish?"]);
    assert!(
        !edited.contains("Call sites to inspect") && !edited.contains("worker.hop()"),
        "{edited}"
    );
}

#[test]
fn explicit_call_questions_keep_a_fully_static_route_and_its_source_together() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let p = root.join("workflow.py");
    let body="def entry():\n    return hop()\n\ndef hop():\n    return finish()\n\ndef finish(): return 2\n";
    fs::write(&p, body).unwrap();
    let text = explore_name(root, &["How does entry reach finish?"]);
    for t in [
        "Static call path",
        "S entry `workflow.py:1` @ 2:11 -> hop `workflow.py:4`",
        "S hop `workflow.py:4` @ 5:11 -> finish `workflow.py:7`",
        "2:     return hop()",
        "5:     return finish()",
    ] {
        assert!(text.contains(t), "{t} {text}");
    }
    fs::write(
        &p,
        body.replace(
            "return hop()",
            &format!("return hop() # {}", "雪".repeat(900)),
        ),
    )
    .unwrap();
    let limited = explore_name(
        root,
        &["从entry到finish的调用链是什么？", "--max-bytes", "2000"],
    );
    assert!(
        limited.len() <= 2000
            && limited.contains("Truncated")
            && !limited.contains("Static call path"),
        "{limited}"
    );
}

#[test]
fn caller_questions_keep_the_literal_receiver_boundary_and_lexical_fallback() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("lib")).unwrap();
    fs::write(
        root.join("lib/a.py"),
        "class A:\n    def doIt(self): pass\nclass B:\n    def doIt(self): pass\n",
    )
    .unwrap();
    let call = root.join("b.py");
    let code = "def go(a,b):\n    a.doIt()\n    b.doIt()\n    # Who calls messageOnly?\n";
    fs::write(&call, code).unwrap();
    for query in [
        "Who calls doIt?",
        "WHICH methods call `doIt`?",
        "list callers of `doIt()`",
        "where is `doIt`() called from?",
        "哪些地方调用了doIt？",
        "doIt 在哪里被调用？",
    ] {
        let t = explore_name(root, &[query]);
        for expected in [
            "Spelling only",
            "D A.doIt",
            "D B.doIt",
            "?2:     a.doIt()",
            "?3:     b.doIt()",
        ] {
            assert!(t.contains(expected), "{query} {t}");
        }
    }
    let scoped = explore_name(root, &["谁调用 doIt", "--path-prefix", "lib"]);
    assert!(
        scoped.contains("D A.doIt")
            && !scoped.contains("b.py")
            && scoped.contains("Candidate rows 0/0"),
        "{scoped}"
    );
    for q in [
        "Who calls doIt and close?",
        "Who calls doIt twice?",
        "Who calls a.doIt?",
        "Who calls doIt(arg)?",
        "Who calls doIt()()?",
        "Who calls `doIt?",
        "Who calls doit?",
        "Who calls\ndoIt?",
        "Who calls doIt? #literal",
        "Where is doIt defined?",
        "哪些地方调用了 doIt 和 close？",
        "doIt",
        "Who calls messageOnly?",
        "Who calls absentMethod?",
    ] {
        let t = explore_name(root, &[q]);
        assert!(!t.contains("Spelling only"), "{q} {t}");
        if q == "Who calls messageOnly?" {
            assert!(t.contains("# Who calls messageOnly?"), "{t}");
        }
    }
    let m = call.metadata().unwrap().modified().unwrap();
    fs::write(&call, code.replace("a.doIt()", "a.skip()")).unwrap();
    fs::File::options()
        .write(true)
        .open(&call)
        .unwrap()
        .set_modified(m)
        .unwrap();
    let t = explore_name(root, &["Who calls doIt?"]);
    assert!(!t.contains("a.doIt()") && t.contains("b.doIt()"), "{t}");

    fs::write(root.join("broken.py"), [b'\xff', b'\n']).unwrap();
    fs::write(
        root.join("big.py"),
        format!("def test(obj):\n    obj.doIt('{}')\n", "x".repeat(4800)),
    )
    .unwrap();
    let t = explore_name(root, &["Who calls doIt?", "--max-bytes", "2000"]);
    assert!(
        t.len() <= 2001
            && t.contains("Truncated")
            && t.contains("Freshness: partial")
            && t.contains("Index omissions:"),
        "{t}"
    );
}

#[test]
fn one_spelling_shows_definitions_and_unverified_calls_without_guessing() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/defs.py"), "class Local:\n    def has(self, key):\n        return key in self.cache\nclass Other:\n    def has(self, key):\n        return False\n").unwrap();
    let file = root.join("use.py");
    let src = "def check(x, y):\n    x.has(1)\n    y.has(2)\n    ref = x.has\n    # x.has(3)\n";
    fs::write(&file, src).unwrap();
    let first = explore_name(root, &["has"]);
    for want in [
        "D Local.has L2-3",
        "D Other.has L5-6",
        "3:         return key in self.cache",
        "?2:     x.has(1)",
        "?3:     y.has(2)",
        "Spelling only",
        "Definitions 2/2",
        "Candidate rows 2/2",
    ] {
        assert!(first.contains(want), "{want}\n{first}");
    }
    assert!(
        !first.contains("ref =") && !first.contains("x.has(3)") && !first.contains("Truncated")
    );
    assert_eq!(first.matches("  sha256=").count(), 2);
    let scoped = explore_name(root, &["--name", "has", "--path-prefix", "src"]);
    assert!(
        scoped.contains("D Local.has")
            && scoped.contains("Candidate rows 0/0")
            && !scoped.contains("use.py"),
        "{scoped}"
    );
    let stamp = file.metadata().unwrap().modified().unwrap();
    fs::write(&file, src.replace("has", "put")).unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    let second = explore_name(root, &["--name", "has"]);
    assert!(
        second.contains("Candidate rows 0/0") && !second.contains("use.py"),
        "{second}"
    );
    let third = explore_name(root, &["--name", "put"]);
    assert!(
        third.contains("Definitions 0/0") && third.contains("x.put(1)"),
        "{third}"
    );
    let empty = explore_name(root, &["--name", "missing"]);
    assert!(empty.contains("No indexed matches") && empty.contains("does not establish absence"));
}

#[test]
fn spelling_is_scoped_and_does_not_replace_lexical_search() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("source.js"),"function $lookup() { return '\x1b'; }\nfunction run() { $lookup(); }\n// find a quick lookup\n").unwrap();
    let text = explore_name(root, &["--name", "$lookup"]);
    assert!(
        text.contains("D $lookup") && text.contains("?2: function run()") && !text.contains('\x1b'),
        "{text}"
    );
    assert!(sites(root, &["$lookup"]).contains("function run()"));
    assert!(explore_name(root, &["run"]).contains("Lexical candidates"));
    assert!(explore_name(root, &["find a quick lookup"]).contains("Lexical candidates"));
    for args in [
        &["how", "to"][..],
        &["has"],
        &["---"],
        &["--name", "x.y"],
        &["--name", "x", "run"],
        &["--name", "3x"],
        &["--name", "run", "--file", "source.js"],
        &["--name", "run", "--path-prefix", "../"],
        &["--name", "run", "--max-bytes", "32001"],
    ] {
        assert!(
            !command(root, &["explore"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success(),
            "{args:?}"
        );
    }
}

#[test]
fn spelling_never_splits_a_line_or_hides_caps_or_an_incomplete_index() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("broken.py"), [0xff]).unwrap();
    let huge = "界".repeat(850);
    let calls = (0..265)
        .map(|i| format!("    a.on({i})\n"))
        .collect::<String>();
    fs::write(
        root.join("example.py"),
        format!("def on():\n    return '{huge}'\ndef f(a):\n    a.on('{huge}')\n{calls}"),
    )
    .unwrap();
    fs::write(root.join("last.py"), "def on():\n    return '界'\n").unwrap();
    let small = explore_name(root, &["--name", "on", "--max-bytes", "2000"]);
    for want in [
        "Index omissions:",
        "D on",
        "Definitions 2/2",
        "Truncated.",
        "/257+",
        "?5:     a.on(0)",
    ] {
        assert!(small.contains(want), "{want}\n{small}");
    }
    assert!(!small.contains("界界") && small.trim_end().len() <= 2000);
    let big = explore_name(root, &["on"]);
    assert!(
        big.contains(&huge) && big.contains("Truncated.") && big.contains("/257+"),
        "{big}"
    );
}

#[test]
fn test_paths_preserve_exact_receivers_and_test_scopes_across_restarts() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let source = r#"class Client:
    def send(self): return 10

class Shadow:
    def send(self): return 20

def relay():
    c = Client()
    return c.send()

def test_relay():
    return relay()

def test_direct():
    c = Client()
    return c.send()

class TestGroup:
    def test_inner(self):
        c = Client()
        return c.send()

def test_other():
    c = Shadow()
    return c.send()

def test_deferred():
    c = Client()
    return lambda: c.send()

def test_duplicate():
    c = Client()
    return c.send()
def test_duplicate(): return 3

def container():
    def test_nested():
        c = Client()
        return c.send()
    return test_nested

class Helper:
    def test_not_collected(self):
        c = Client()
        return c.send()
"#;
    let file = root.join("test_case.py");
    fs::write(&file, source).unwrap();
    fs::write(root.join("util.py"),"from test_case import Client\ndef test_in_production():\n    c = Client()\n    return c.send()\n").unwrap();
    let run = |name: &str, extra: &[&str]| {
        let output = command(
            root,
            &["impact", name, "--detail", "test_paths", "--format", "full"],
        )
        .args(extra)
        .output()
        .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let first = run("Client.send", &[]);
    let v = &first["test_paths"];
    assert_eq!(v["reason"], "static_only", "{first}");
    assert_eq!(v["tests"].as_array().unwrap().len(), 3, "{first}");
    assert_eq!(v["tests"][0]["name"], "test_direct");
    assert_eq!(v["tests"][1]["name"], "TestGroup.test_inner");
    assert_eq!(v["tests"][2]["name"], "test_relay");
    assert_eq!(v["tests"][2]["steps"], json!([2, 3]));
    assert_eq!(v["calls"][2]["call_source"], "    return relay()");
    assert_eq!(v["calls"][3]["callee_line"], 2);
    assert_eq!(v["calls"][3]["confidence"], "static");
    assert!(v["calls"][0]["source_hash"].as_str().unwrap().len() == 64);
    assert_eq!(run("send", &[])["status"], "ambiguous");
    assert_eq!(run("missing", &[])["status"], "not_found");
    let limited = run(
        "send",
        &["--file", "test_case.py", "--line", "2", "--limit", "1"],
    );
    assert_eq!(limited["test_paths"]["truncated"], true);
    assert_eq!(limited["test_paths"]["tests"][0]["name"], "test_direct");
    assert_eq!(limited["test_paths"]["result_limit_reached"], true);
    let id = first["definition"]["id"].as_str().unwrap();
    assert_eq!(run(id, &["--file", "util.py"])["status"], "not_found");
    assert_eq!(
        run(id, &["--file", "test_case.py"])["test_paths"]["tests"],
        v["tests"]
    );
    let direct = run("Client.send", &["--max-depth", "1"]);
    assert_eq!(direct["test_paths"]["tests"].as_array().unwrap().len(), 2);
    let shadow = run("Shadow.send", &[]);
    assert_eq!(shadow["test_paths"]["tests"][0]["name"], "test_other");
    assert_eq!(shadow["test_paths"]["tests"].as_array().unwrap().len(), 1);
    for option in [
        ["--max-depth", "11"],
        ["--limit", "51"],
        ["--cursor", "fake"],
    ] {
        assert!(
            !command(root, &["impact", "Client.send", "--detail", "test_paths"])
                .args(option)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    let modified = file.metadata().unwrap().modified().unwrap();
    fs::write(&file, source.replace("c.send()", "c.post()")).unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let next = run("Client.send", &[]);
    assert_eq!(next["status"], "no_verified_test_path", "{next}");
    assert_eq!(next["test_paths"]["calls"], json!([]));
    assert_ne!(
        next["freshness"]["generation"],
        first["freshness"]["generation"]
    );
    fs::write(root.join("bad.py"), [0xff]).unwrap();
    assert_eq!(run("Client.send", &[])["status"], "partial_index");
}
