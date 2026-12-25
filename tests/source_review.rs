use codefacts::{lsp::LspMode, service::CodeFacts};
use std::fs;
use tempfile::tempdir;
fn query(file: &str, text: &str, from: &str, to: &str, limit: usize) -> serde_json::Value {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("src");
    fs::create_dir(&root).unwrap();
    fs::write(root.join(file), text).unwrap();
    let cf = CodeFacts::open_with_lsp(&root, tmp.path().join("state"), LspMode::Off).unwrap();
    cf.path(from, to, Some(limit)).unwrap()
}
const PY:&str="class A(Missing):\n    def begin(self): return '🪶', self.middle()\n    def middle(self): return self.end()\n    def end(self): pass\n";
const TS:&str="class A extends Missing {\n  begin() { return this.middle() }\n  middle() { return this.end() }\n  end() {}\n}\n";

#[test]
fn source_review_remains_separate_and_obeys_the_limit() {
    for (file, txt) in [("a.ts", TS), ("a.js", TS), ("a.py", PY)] {
        let z = query(file, txt, "A.begin", "A.end", 3);
        assert_eq!(z["status"], "no_static_path", "{z}");
        assert!(z.get("path").is_none() && z.get("checked_path").is_none());
        let r = &z["source_review"];
        assert_eq!(r["confidence"], "conditional", "{z}");
        assert_eq!(r["owner"], "A");
        assert_eq!(r["source_hash"], z["from"]["evidence"]["source_hash"]);
        assert_eq!(r["sites"].as_array().unwrap().len(), 2);
        let line = txt.lines().nth(1).unwrap();
        assert_eq!(r["sites"][0]["source_line"], line);
        assert_eq!(
            r["sites"][0]["call_position"],
            format!(
                "2:{}",
                line.split("middle").next().unwrap().encode_utf16().count()
            )
        );
        assert_eq!(r["sites"][0]["declaration_line"], 3);
        assert_eq!(r["sites"][1]["declared_method"], "end");
        assert_eq!(r["sites"][1]["caller"], "middle");
        for (a, b, n) in [("A.begin", "A.end", 2), ("A.end", "A.begin", 3)] {
            let p = query(file, txt, a, b, n);
            assert!(p.get("source_review").is_none(), "{p}");
        }
    }
}

fn excluded(file: &str, s: &str) {
    let v = query(file, s, "A.begin", "A.end", 4);
    assert!(v.get("source_review").is_none(), "{file}: {s}\n{v}");
}
#[test]
fn python_rejects_rebinding_nested_bodies_duplicates_and_replacements() {
    for expr in [
        "other.middle()",
        "self.other.middle()",
        "getattr(self,'middle')()",
        "lambda: self.middle()",
        "(self.middle() for self in items)",
        "[self.middle() for self in items]",
        "(self := obj, self.middle())",
    ] {
        excluded("a.py", &PY.replace("self.middle()", expr));
    }
    for stmt in [
        "self = Other()",
        "self = obj",
        "self: Other = obj",
        "self.middle = wrap",
        "setattr(self, 'end', other)",
        "alias = self; alias.end = other",
        "from thing import obj as self",
        "del self",
        "self, other = pair",
    ] {
        excluded(
            "a.py",
            &PY.replace("return '🪶',", &format!("{stmt}; return '🪶',")),
        );
    }
    for stmt in [
        "for self in others:\n            pass",
        "def wrapper():\n            nonlocal self\n            self = A()",
        "with later as self:\n            pass",
    ] {
        let s = PY.replace(
            " return '🪶',",
            &format!("\n        {stmt}\n        return '🪶',"),
        );
        excluded("a.py", &s);
    }
    for suffix in [
        "    def middle(self): pass\n",
        "    def other(self): self.middle=42\n",
        "    middle = f\n",
        "    def __getattribute__(self,k): pass\n",
        "A.end = b\n",
        "class A: pass\n",
    ] {
        excluded("a.py", &format!("{PY}{suffix}"));
    }
    for (old, new) in [
        ("def begin", "@staticmethod\n    def begin"),
        ("def middle", "@inject\n    def middle"),
        ("def end", "@property\n    def end"),
        ("begin(self)", "begin(other)"),
        ("class A", "@wrapped\nclass A"),
    ] {
        excluded("a.py", &PY.replace(old, new));
    }
}
#[test]
fn js_rejects_callbacks_unrelated_receivers_and_replacements() {
    for expr in [
        "other.middle()",
        "this.other.middle()",
        "this['middle']()",
        "this.middle?.()",
        "this?.middle()",
        "()=> this.middle()",
        "function later(){ return this.middle() }",
        "this.middle=f, this.middle()",
        "Object.defineProperty(this,'end',{}),this.middle()",
    ] {
        excluded("a.js", &TS.replace("this.middle()", expr));
    }
    for (old, new) in [
        ("begin()", "static begin()"),
        ("begin()", "begin(this: Other)"),
        ("  middle()", "  @route\n  middle()"),
        ("  end()", "  get end()"),
        ("  middle()", "  middle() {}\n  middle()"),
        ("  middle()", "  middle=() => 1;\n  middle()"),
        ("  end()", "  static end()"),
        ("class A", "@wrapped\nclass A"),
    ] {
        excluded("a.ts", &TS.replace(old, new));
    }
    excluded("a.ts", &format!("{TS}A.prototype.middle=other\n"));
}
#[test]
fn never_reuse_an_excerpt_after_a_same_size_edit_or_partial_refresh() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("src");
    fs::create_dir(&root).unwrap();
    let file = root.join("a.py");
    fs::write(&file, PY).unwrap();
    let cf = CodeFacts::open_with_lsp(&root, tmp.path().join("state"), LspMode::Off).unwrap();
    let ask = || cf.path("A.begin", "A.end", Some(3)).unwrap();
    let initial = ask();
    let before = cf
        .impact(codefacts::service::ImpactOptions {
            symbol: "A.end",
            file_path: Some("a.py"),
            limit: Some(20),
            max_depth: Some(3),
        })
        .unwrap();
    assert_eq!(
        initial["source_review"]["sites"][1]["declared_method"],
        "end"
    );
    assert_eq!(ask()["source_review"], initial["source_review"]);
    let after = cf
        .impact(codefacts::service::ImpactOptions {
            symbol: "A.end",
            file_path: Some("a.py"),
            limit: Some(20),
            max_depth: Some(3),
        })
        .unwrap();
    for key in ["affected", "tests", "relationships", "visited"] {
        assert_eq!(before.get(key), after.get(key), "{key}");
    }
    let t = fs::metadata(&file).unwrap().modified().unwrap();
    fs::write(&file, PY.replace("self.middle()", "that.middle()")).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(t))
        .unwrap();
    assert!(ask().get("source_review").is_none());
    fs::write(&file, PY).unwrap();
    fs::write(root.join("other.py"), [0xff]).unwrap();
    let z = ask();
    assert_eq!(z["freshness"]["status"], "partial");
    assert!(z.get("source_review").is_none());
    fs::remove_file(root.join("other.py")).unwrap();
    assert_eq!(ask()["source_review"], initial["source_review"]);
    fs::write(&file, PY.replace("🪶", &"x".repeat(450))).unwrap();
    assert!(ask().get("source_review").is_none());
    fs::write(&file, format!("{PY}#{}", "x".repeat(256 * 1024))).unwrap();
    assert!(ask().get("source_review").is_none());
}
