//! A direct call without an enclosing symbol is evidence, not a file dependency.
use codefacts::{
    lsp::LspMode,
    service::{CodeFacts, ImpactOptions},
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    process::{Command, Stdio},
};
use tempfile::tempdir;

fn impact(facts: &CodeFacts, symbol: &str, limit: usize) -> Value {
    facts
        .impact(ImpactOptions {
            symbol,
            file_path: None,
            max_depth: Some(2),
            limit: Some(limit),
        })
        .unwrap()
}

#[test]
fn file_calls_preserve_tokens_and_obey_the_independent_review_bound() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("app.py");
    let source = "def inc(): pass\ninc(); inc()\ndef use(): inc(); inc()\ninc()\n";
    fs::write(&file, source).unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let all = impact(&facts, "inc", 4);
    assert_eq!(all["affected"].as_array().unwrap().len(), 1);
    assert_eq!(all["affected"][0]["symbol"]["name"], "use");
    assert_eq!(all["affected"][0]["witness"]["call_position"], "3:11");
    let review = &all["review"];
    assert_eq!(review["truncated"], false);
    let sites = review["sites"].as_array().unwrap();
    assert_eq!(
        sites
            .iter()
            .map(|s| s["call_position"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["3:18", "2:0", "2:7", "4:0"]
    );
    for site in sites {
        assert_eq!(site["evidence"]["file_path"], "app.py");
        assert_eq!(
            site["evidence"]["source_hash"],
            hex::encode(Sha256::digest(source))
        );
        assert_eq!(site["evidence"]["confidence"], "static");
        assert!(site.get("caller").is_none() && site.get("test_associated").is_none());
    }
    for n in 1..4 {
        let cut = impact(&facts, "inc", n);
        assert_eq!(cut["review"]["sites"], json!(&sites[..n]));
        assert_eq!(cut["review"]["truncated"], true);
        assert_eq!(cut["truncated"], false);
        assert_eq!(cut["traversal"], all["traversal"]);
    }
    // A file calling a direct caller of inc must not be reported as
    // another direct inc site.
    fs::write(&file, "def inc(): pass\ndef use(): inc()\nuse()\n").unwrap();
    assert!(impact(&facts, "inc", 4).get("review").is_none());
    assert_eq!(
        impact(&facts, "use", 4)["review"]["sites"][0]["call_position"],
        "3:0"
    );
    fs::write(&file, "def inc(): pass\n").unwrap();
    assert!(impact(&facts, "inc", 4).get("review").is_none());
}

#[test]
fn top_level_and_anonymous_ts_callbacks_stay_outside_the_graph_and_tests() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("example.test.ts");
    let source = "function inc() {}\ninc()\nsetTimeout(() => inc())\nexternal.inc()\n";
    fs::write(&file, source).unwrap();
    let mut mcp = Command::new(env!("CARGO_BIN_EXE_codefacts"))
        .args(["mcp", "--root"])
        .arg(root.path())
        .arg("--state")
        .arg(state.path().join("db"))
        .args(["--lsp", "off"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = mcp.stdin.take().unwrap();
    for (id, format) in [Some("full"), Some("compact"), None]
        .into_iter()
        .enumerate()
    {
        let mut args = json!({"symbol": "inc"});
        if let Some(fmt) = format {
            args["format"] = json!(fmt);
        }
        let request = json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "impact", "arguments": args}
        });
        writeln!(stdin, "{request}").unwrap();
    }
    drop(stdin);
    let out = mcp.wait_with_output().unwrap();
    assert!(out.status.success());
    let replies = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str::<Value>(s).unwrap()["result"].clone())
        .collect::<Vec<_>>();
    assert_eq!(replies.len(), 3);
    for (i, reply) in replies[..2].iter().enumerate() {
        let body = &reply["structuredContent"];
        assert_eq!(body["affected"], json!([]));
        assert_eq!(body["tests"], json!([]));
        assert_eq!(body["traversal"]["edges_examined"], 0);
        assert_eq!(body["review"]["truncated"], false);
        let sites = body["review"]["sites"].as_array().unwrap();
        assert_eq!(sites.len(), 2);
        for (line, s) in sites.iter().enumerate() {
            assert_eq!(s["evidence"]["start_line"], line + 2);
            assert_eq!(s["evidence"]["file_path"], "example.test.ts");
            let hash = if i == 0 {
                &s["evidence"]["source_hash"]
            } else {
                &body["source_hashes"]["example.test.ts"]
            };
            assert_eq!(hash, &hex::encode(Sha256::digest(source)));
            assert_eq!(s["evidence"]["confidence"], "static");
            assert!(s.get("caller").is_none() && s.get("test_associated").is_none());
        }
    }
    let rendered = replies[2]["content"][0]["text"].as_str().unwrap();
    assert!(
        rendered.contains("example.test.ts:2")
            && rendered.contains("example.test.ts:3")
            && !rendered.contains("example.test.ts:4"),
        "{rendered}"
    );
}
