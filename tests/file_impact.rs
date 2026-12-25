//! File-only impact via the same protocol handler as stdio MCP.
use codefacts::{lsp::LspMode, mcp::execute_tool, service::CodeFactsRegistry};
use serde_json::{json, Value};
use std::fs;
use tempfile::{tempdir, TempDir};

struct Project {
    root: TempDir,
    _state: TempDir,
    api: CodeFactsRegistry,
}
impl Project {
    fn new(files: &[(&str, &str)]) -> Self {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let api = CodeFactsRegistry::open_with_lsp(
            Some(root.path().to_owned()),
            Some(state.path().join("idx")),
            LspMode::Off,
        )
        .unwrap();
        for (path, source) in files {
            let p = root.path().join(path);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, source).unwrap();
        }
        Self {
            root,
            _state: state,
            api,
        }
    }
    fn query(&mut self, mut arg: Value) -> Value {
        arg["format"] = json!("full");
        let r = execute_tool(&mut self.api, "impact", arg.as_object().unwrap().clone()).unwrap();
        assert_eq!(r["isError"], false, "{r}");
        let value: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(r["structuredContent"], value);
        value
    }
}
#[test]
fn python_batches_keep_all_shortest_routes_and_no_same_name_fallback() {
    let mut p = Project::new(&[
        ("src/pkg/__init__.py", ""),
        (
            "src/pkg/entry.py",
            "from . import data\nfrom .data import compute\n",
        ),
        ("src/pkg/data.py", "def compute(): return 1\n"),
        ("src/pkg/other.py", "def compute(): return 1\n"),
        (
            "test_pkg.py",
            "from pkg.entry import compute\nfrom pkg.data import compute\n",
        ),
        ("test_nested.py", "import pkg.entry\n"),
        ("test_shadow.py", "from pkg.other import compute\n"),
    ]);
    let v =
        p.query(json!({"file_paths":["src/pkg/entry.py","src/pkg/data.py","src/pkg/entry.py"]}));
    assert_eq!(v["total_test_files"], 2, "{v}");
    assert_eq!(v["routes"].as_array().unwrap().len(), 4);
    for r in v["routes"].as_array().unwrap() {
        let mut name = &v["test_files"][r["test"].as_u64().unwrap() as usize]["file_path"];
        for i in r["witness"].as_array().unwrap() {
            let link = &v["imports"][i.as_u64().unwrap() as usize];
            assert_eq!(&link["file_path"], name);
            assert_eq!(link["source_hash"].as_str().unwrap().len(), 64);
            name = &link["target"];
        }
        assert_eq!(
            name,
            &v["changed_files"][r["changed"].as_u64().unwrap() as usize]["file_path"]
        );
    }
    let shallow = p.query(json!({"file_paths":["src/pkg/data.py"],"max_depth":1}));
    assert_eq!(shallow["test_files"][0]["file_path"], "test_pkg.py");
    assert_eq!(shallow["total_test_files"], 1);
}
#[test]
fn listing_supports_evidence_replay_and_invalidates_after_change() {
    let mut p = Project::new(&[
        ("lib.ts", "export function id(x:number){return x}"),
        ("alpha.test.ts", "import { id } from './lib';"),
        ("beta.spec.ts", "export { id } from './lib.js';"),
        ("wrong.test.ts", "import { id } from 'lib'"),
    ]);
    let first = p.query(json!({"file_paths":["lib.ts"],"limit":1,"test_listing":true}));
    assert_eq!(first["total_test_files"], 2, "{first}");
    assert_eq!(first["remaining_test_files"], 1);
    assert!(first["test_files"][0].is_string() && first.get("imports").is_none());
    let full =
        p.query(json!({"file_paths":["lib.ts"],"limit":1,"cursor":first["evidence_cursor"]}));
    assert_eq!(full["test_files"][0]["file_path"], first["test_files"][0]);
    assert_eq!(full["imports"][0]["target"], "lib.ts");
    let second = p.query(json!({"file_paths":["lib.ts"],"cursor":first["next_cursor"]}));
    assert_ne!(second["test_files"][0]["file_path"], first["test_files"][0]);
    fs::write(
        p.root.path().join("lib.ts"),
        "export function id(x:number){return 2}",
    )
    .unwrap();
    let stale = p.query(json!({"file_paths":["lib.ts"],"cursor":first["next_cursor"]}));
    assert_eq!(stale["status"], "stale_cursor");
}
#[test]
fn changed_test_is_itself_and_does_not_expand_into_consumers() {
    let mut p = Project::new(&[
        ("test_shared.py", "def helper(): pass\n"),
        ("test_other.py", "import test_shared\n"),
    ]);
    let x = p.query(json!({"file_paths":["test_shared.py"]}));
    assert_eq!(x["total_test_files"], 1, "{x}");
    assert_eq!(x["test_files"][0]["file_path"], "test_shared.py");
    assert_eq!(x["routes"][0]["witness"], json!([]));
    let y = p.query(json!({"file_path":"test_shared.py"}));
    assert_eq!(y["test_files"][0]["file_path"], "test_other.py");
}
#[test]
fn go_requires_real_test_signature_and_orders_reachable_calls() {
    let mut p=Project::new(&[
        ("entry.go","package example\nfunc Change() {}\n"),
        ("middle.go","package example\nfunc step(){ Change() }\n"),
        ("other/lookalike.go","package other\nfunc Change() {}\n"),
        ("other/other_test.go","package other\nimport \"testing\"\nfunc TestNo(t *testing.T){ Change() }\n"),
        ("entry_test.go","package example\nimport tt \"testing\"\nfunc TestVia(t *tt.T){ step() }\nfunc TestDirect(t *tt.T){ Change() }\nfunc TestWrong(t *tt.B){ Change() }\nfunc TestMissing(){ Change() }\nfunc Testlower(t *tt.T){ Change() }\nfunc helper(t *tt.T){ Change() }\n")
    ]);
    let x = p.query(json!({"file_path":"entry.go","max_depth":2}));
    assert_eq!(x["total_test_files"], 1, "{x}");
    assert_eq!(x["test_files"][0]["file_path"], "entry_test.go");
    assert_eq!(x["routes"].as_array().unwrap().len(), 2, "{x}");
    for r in x["routes"].as_array().unwrap() {
        let mut name = &r["function"];
        assert!(name == "TestVia" || name == "TestDirect");
        for i in r["calls"].as_array().unwrap() {
            let hop = &x["calls"][i.as_u64().unwrap() as usize];
            assert_eq!(&hop["caller"], name);
            assert_eq!(hop["source_hash"].as_str().unwrap().len(), 64);
            name = &hop["callee"];
        }
        assert_eq!(name, "Change");
    }
    let shallow = p.query(json!({"file_paths":["entry.go"],"max_depth":1}));
    assert_eq!(shallow["routes"].as_array().unwrap().len(), 1);
    assert_eq!(shallow["routes"][0]["function"], "TestDirect");
}
