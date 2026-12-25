//! End-to-end coverage via the shipped impact CLI and a reused index.
use serde_json::Value;
use std::{fs, process::Command};
use tempfile::tempdir;

#[test]
fn member_context_is_opt_in_bounded_and_current() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let p = root.path().join("service.ts");
    let src =
        "class Client { send(x:string){} run(){ '🐙'; this.send('secret'); this.send('hidden'); }}";
    fs::write(&p, src).unwrap();
    let q = |detail: &str, format: &str, limit: &str| {
        let o = Command::new(env!("CARGO_BIN_EXE_codefacts"))
            .args(["impact", "Client.send", "--file", "service.ts", "--root"])
            .arg(root.path())
            .arg("--state")
            .arg(state.path().join("db"))
            .args([
                "--lsp", "off", "--format", format, "--detail", detail, "--limit", limit,
            ])
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let out = String::from_utf8(o.stdout).unwrap();
        assert!(!out.contains("secret") && !out.contains("hidden"), "{out}");
        out
    };
    let query = |detail: &str, limit: &str| {
        serde_json::from_str::<Value>(&q(detail, "full", limit)).unwrap()
    };
    let facts = query("facts", "20");
    let ctx = query("context", "20");
    assert!(facts.get("receiver_context").is_none());
    for k in ["tests", "affected", "review", "status", "traversal"] {
        assert_eq!(facts[k], ctx[k], "{k}")
    }
    let rows = ctx["receiver_context"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{ctx}");
    let md = q("context", "markdown", "20");
    for (v, (i, _)) in rows.iter().zip(src.match_indices(".send")) {
        let p = format!("1:{}", src[..=i].encode_utf16().count());
        assert_eq!(v["syntax"], "this.send");
        assert_eq!(v["position"], p);
        assert!(md.contains("this.send") && md.contains(&p), "{md}");
    }
    assert_eq!(
        query("context", "1")["receiver_context"]["rows"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let m = fs::metadata(&p).unwrap().modified().unwrap();
    fs::write(&p, src.replace("this.send", "that.send")).unwrap();
    fs::File::options()
        .write(true)
        .open(&p)
        .unwrap()
        .set_modified(m)
        .unwrap();
    assert!(!query("context", "20")["receiver_context"]
        .to_string()
        .contains("this.send"));
}

#[test]
fn sibling_receiver_context_keeps_one_target_per_position() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("dispatch.ts");
    let body="export class One { send() {} one(){this.send()} }\nexport class Two { send() {} two(){this.send()} }";
    fs::write(&file, body).unwrap();
    let q = |mode: &str, n: &str| {
        let o = Command::new(env!("CARGO_BIN_EXE_codefacts"))
            .args(["impact", "send", "--file", "dispatch.ts", "--root"])
            .arg(root.path())
            .arg("--state")
            .arg(state.path().join("db"))
            .args([
                "--lsp", "off", "--format", "full", "--detail", mode, "--limit", n,
            ])
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        serde_json::from_slice::<Value>(&o.stdout).unwrap()
    };
    let facts = q("facts", "20");
    let mut page = q("context", "20");
    assert!(facts.get("receiver_context").is_none());
    assert_eq!(page["direct_calls"], facts["direct_calls"]);
    assert_eq!(page["status"], "ambiguous");
    assert!(page.get("definition").is_none() && page.get("tests").is_none());
    let rows = page["receiver_context"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{page}");
    for (i, r) in rows.iter().enumerate() {
        assert_eq!(r["target_id"], format!("method:dispatch.ts:send:{}", i + 1));
        assert_eq!(r["confidence"], "static");
        assert_eq!(r["syntax"], "this.send");
    }
    assert_eq!(
        q("context", "1")["receiver_context"]["rows"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let time = fs::metadata(&file).unwrap().modified().unwrap();
    fs::write(&file, body.replacen("this.send", "that.send", 1)).unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(time)
        .unwrap();
    page = q("context", "20");
    assert!(page["receiver_context"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["target_id"] == "method:dispatch.ts:send:2"));
}

#[test]
fn context_can_spend_idle_bytes_on_the_current_receiver_file() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("service.ts");
    let prefix = "class Client { send(x:string){} run(){ this.send('argument-omitted'); }} //";
    let check = |size: usize| {
        fs::write(
            &file,
            format!("{prefix}{}", " ".repeat(size - prefix.len())),
        )
        .unwrap();
        let o = Command::new(env!("CARGO_BIN_EXE_codefacts"))
            .args(["impact", "Client.send", "--file", "service.ts", "--root"])
            .arg(root.path())
            .arg("--state")
            .arg(state.path().join("db"))
            .args(["--lsp", "off", "--format", "full", "--detail", "context"])
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let page: Value = serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!(page["status"], "ok", "{page}");
        assert_eq!(page["affected"].as_array().unwrap().len(), 1);
        assert!(!page.to_string().contains("argument-omitted"));
        page["receiver_context"].clone()
    };
    for len in [65536, 79034, 256 * 1024] {
        let ctx = check(len);
        assert_eq!(ctx["rows"][0]["syntax"], "this.send", "{len}: {ctx}");
        assert_eq!(ctx["omitted"], 0);
    }
    let ctx = check(256 * 1024 + 1);
    assert_eq!(ctx["rows"].as_array().unwrap().len(), 0);
    assert_eq!(ctx["omitted"], 1);
    assert_eq!(ctx["truncated"], true);
}

#[test]
fn named_script_context_keeps_annotated_receivers_separate_without_a_provider() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let target = root.path().join("z.ts");
    fs::write(root.path().join("a.ts"), "export class One { send() {} }\n").unwrap();
    fs::write(&target, "export class Two { send() {} }\n").unwrap();
    let calls = "function run(x:A,y:B,o:any){'🚀'; x.send('secret');o.send();y.send();x.send()}";
    fs::write(
        root.path().join("caller.ts"),
        format!(
            "import type {{One as A}} from './a';\nimport type {{Two as B}} from './z';\n{calls}\n"
        ),
    )
    .unwrap();
    let page = |detail: &str, format: &str, limit: &str| {
        let r = Command::new(env!("CARGO_BIN_EXE_codefacts"))
            .args(["impact", "send", "--root"])
            .arg(root.path())
            .arg("--state")
            .arg(state.path().join("db"))
            .args([
                "--lsp", "off", "--detail", detail, "--format", format, "--limit", limit,
            ])
            .output()
            .unwrap();
        assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
        let out = String::from_utf8(r.stdout).unwrap();
        assert!(!out.contains("secret"), "{out}");
        out
    };
    let ask =
        |detail: &str, n: &str| serde_json::from_str::<Value>(&page(detail, "full", n)).unwrap();
    let facts = ask("facts", "2");
    assert!(facts.get("conditional_calls").is_none());
    let v = ask("context", "2");
    assert_eq!(v["status"], "ambiguous");
    assert_eq!(v["matches"], facts["matches"]);
    for k in [
        "direct_calls",
        "tests",
        "traversal",
        "review",
        "definition",
        "affected",
    ] {
        assert!(v.get(k).is_none(), "{v}")
    }
    let section = &v["conditional_calls"];
    assert_eq!(section["truncated"], true, "{v}");
    let sites = section["sites"].as_array().unwrap();
    assert_eq!(sites.len(), 2);
    let md = page("context", "markdown", "2");
    assert!(md.contains("conditional"), "{md}");
    for (idx, (name, receiver)) in [("a", "x"), ("z", "y")].into_iter().enumerate() {
        let expected = format!("method:{name}.ts:send:1");
        let syntax = format!("{receiver}.send");
        let i = calls.find(&syntax).unwrap() + 2;
        let pos = format!("3:{}", calls[..i].encode_utf16().count());
        assert_eq!(sites[idx]["target_id"], expected);
        assert_eq!(sites[idx]["match_kind"], "typescript_parameter");
        assert_eq!(sites[idx]["call_position"], pos);
        assert_eq!(sites[idx]["evidence"]["confidence"], "conditional");
        let rows = v["receiver_context"]["rows"].as_array().unwrap();
        let text = rows.iter().find(|r| r["target_id"] == expected).unwrap();
        assert_eq!(text["syntax"], syntax);
        assert_eq!(text["confidence"], "conditional");
        assert_eq!(text["position"], pos);
        assert!(
            md.contains(&pos) && md.contains(&expected) && md.contains(&syntax),
            "{md}"
        );
    }
    let full = ask("context", "5");
    assert_eq!(
        full["conditional_calls"]["sites"].as_array().unwrap().len(),
        3
    );
    assert_eq!(full["conditional_calls"]["truncated"], false);
    // A method from a different source language cannot borrow the
    // annotation rules from these TypeScript targets.
    let foreign = root.path().join("plain.js");
    fs::write(&foreign, "export class Extra { send() {} }\n").unwrap();
    let mixed = ask("context", "5");
    assert_eq!(mixed["matches"].as_array().unwrap().len(), 3);
    assert!(mixed.get("conditional_calls").is_none(), "{mixed}");
    assert!(mixed.get("receiver_context").is_none(), "{mixed}");
    fs::remove_file(foreign).unwrap();

    let time = fs::metadata(&target).unwrap().modified().unwrap();
    fs::write(&target, "export class Alt { send() {} }\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&target)
        .unwrap()
        .set_modified(time)
        .unwrap();
    let edited = ask("context", "5");
    let rest = edited["conditional_calls"]["sites"].as_array().unwrap();
    assert_eq!(rest.len(), 2, "{edited}");
    assert!(rest.iter().all(|s| s["target_id"] == "method:a.ts:send:1"));
    assert!(!edited["receiver_context"].to_string().contains("y.send"));
    fs::write(root.path().join("bad.ts"), [251, 254]).unwrap();
    let partial = ask("context", "5");
    assert_eq!(partial["freshness"]["status"], "partial");
    assert!(partial.get("conditional_calls").is_none());
}
