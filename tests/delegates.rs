//! A delegates declaration needs importer, target, and receiver evidence.
//! These are conditional review sites, never call graph edges.
use codefacts::{
    lsp::LspMode,
    service::{CodeFacts, ImpactOptions},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;

const FACADE: &str = r#"const forward = require('delegates');
const front = module.exports = {};
forward(front, 'io')
  .method('open')
  .method('send')
  .getter('size');"#;

const DRIVER: &str = "module.exports = { send() {} };";
const WIRING: &str = r#"const client = require('./facade');
const adapter = require('./driver.js');
module.exports = class Store {
    constructor() {
        this.face = Object.create(client);
        this.pipe = Object.create(adapter);
    }
    make() {
        const instance = Object.create(this.face);
        const stream = instance.io = Object.create(this.pipe);
        return instance;
    }
};"#;

fn setup() -> (tempfile::TempDir, CodeFacts) {
    let root = tempfile::tempdir().unwrap();
    for (path, text) in [
        ("facade.js", FACADE),
        ("driver.js", DRIVER),
        ("other.js", DRIVER),
        ("app.js", WIRING),
    ] {
        fs::write(root.path().join(path), text).unwrap();
    }
    let facts =
        CodeFacts::open_with_lsp(root.path(), root.path().join("facts.sqlite"), LspMode::Off)
            .unwrap();
    (root, facts)
}

fn impact(facts: &CodeFacts, path: &str) -> Value {
    let value = facts
        .impact(ImpactOptions {
            symbol: "send",
            file_path: Some(path),
            max_depth: None,
            limit: Some(1),
        })
        .unwrap();
    assert_eq!(value["status"], "ok");
    assert_eq!(value["affected"].as_array().unwrap().len(), 0);
    assert_eq!(value["tests"].as_array().unwrap().len(), 0);
    value
}

#[test]
fn wiring_is_separate_bounded_and_rechecked_on_refresh() {
    let (root, facts) = setup();
    let value = impact(&facts, "driver.js");
    let d = &value["delegation"];
    let site = &d["sites"][0];
    assert_eq!(d["truncated"], false, "{value}");
    assert_eq!(site["confidence"], "conditional");
    assert_eq!(site["extractor"], "tree-sitter:delegates");
    assert_eq!(site["receiver"], "front");
    assert_eq!(site["target"], "io");
    assert_eq!(site["member"], "send");
    for (key, path, text, line) in [
        ("declaration", "facade.js", FACADE, 5),
        ("wiring", "app.js", WIRING, 10),
    ] {
        assert_eq!(site[key]["file_path"], path);
        assert_eq!(site[key]["start_line"], line);
        assert_eq!(
            site[key]["source_hash"],
            hex::encode(Sha256::digest(text.as_bytes()))
        );
    }
    assert_eq!(site["declaration"]["chain"], 3);
    assert_eq!(site["declaration"]["import"], 1);
    assert_eq!(site["declaration"]["export"], 2);
    assert_eq!(site["wiring"]["imports"], serde_json::json!([1, 2]));
    assert_eq!(site["wiring"]["constructor"], serde_json::json!([5, 6]));
    assert_eq!(site["wiring"]["instance"], 9);
    assert!(impact(&facts, "other.js").get("delegation").is_none());
    let app = root.path().join("app.js");
    fs::write(&app, [0xff]).unwrap();
    assert!(impact(&facts, "driver.js").get("delegation").is_none());
    fs::write(app, WIRING).unwrap();
    assert_eq!(
        facts.path("make", "method:driver.js:send:1", None).unwrap()["status"],
        "no_static_path"
    );

    fs::write(root.path().join("second.js"), WIRING).unwrap();
    let limited = impact(&facts, "driver.js");
    assert_eq!(limited["delegation"]["truncated"], true);
    assert_eq!(limited["delegation"]["sites"].as_array().unwrap().len(), 1);
    assert_eq!(
        limited["delegation"]["sites"][0]["wiring"]["file_path"],
        "app.js"
    );
    fs::remove_file(root.path().join("second.js")).unwrap();

    for (file, text) in [("facade.js", FACADE), ("app.js", WIRING)] {
        let path = root.path().join(file);
        fs::remove_file(&path).unwrap();
        assert!(impact(&facts, "driver.js").get("delegation").is_none());
        fs::write(path, text).unwrap();
        assert_eq!(
            impact(&facts, "driver.js")["delegation"]["truncated"],
            false
        );
    }
}

#[test]
fn unrelated_dynamic_and_shadowed_sites_do_not_match() {
    let (root, facts) = setup();
    for (file, src, from, to) in [
        ("facade.js", FACADE, "'delegates'", "'other'"),
        ("facade.js", FACADE, "'io'", "'other'"),
        ("facade.js", FACADE, "'io'", "dynamic"),
        ("facade.js", FACADE, "'send'", "dynamic"),
        ("facade.js", FACADE, "method('send')", "access('send')"),
        ("facade.js", FACADE, "method('send')", "setter('send')"),
        ("facade.js", FACADE, "method('send')", "getter('send')"),
        ("facade.js", FACADE, "forward(front", "forward(wrong"),
        (
            "facade.js",
            FACADE,
            "forward(front",
            "function inner(forward) { forward(front",
        ),
        (
            "facade.js",
            FACADE,
            "const forward",
            "const require = local; const forward",
        ),
        ("app.js", WIRING, "constructor()", "constructor(adapter)"),
        ("app.js", WIRING, "constructor() {", "constructor() { const adapter = local;"),
        ("app.js", WIRING, "make() {", "make() { const Object = local;"),
        ("app.js", WIRING, "this.pipe =", "this.pipe = Object.create(adapter); this.pipe = Object.create(unknown); this.unrelated ="),
        ("app.js", WIRING, "this.pipe =", "this.pipe = Object.create(adapter); this.pipe ="),
        ("app.js", WIRING, "this.pipe =", "this.unrelated ="),
        ("app.js", WIRING, "const adapter =", "var adapter ="),
        ("facade.js", FACADE, "module.exports = {}", "module.exports = class Front {}"),
        ("facade.js", FACADE, ".getter('size');", ".getter('size'); forward(front, 'other').method('send');"),
        ("app.js", WIRING, "return instance", "instance.io = other; return instance"),
        ("app.js", WIRING, "return instance", "const again = instance.io = Object.create(this.pipe); return instance"),
        ("driver.js", DRIVER, "};", "}; module.exports.send = other;"),
        ("facade.js", FACADE, "method('open')", "transform('open')"),
        ("facade.js", FACADE, "const forward", "const {require} = fake; const forward"),
        ("driver.js", DRIVER, "send() {}", "send() {}, send: local"),
        ("app.js", WIRING, "./facade", "./other"),
        ("app.js", WIRING, "instance.io", "other.io"),
        ("app.js", WIRING, "this.pipe)", "this.missing)"),
        ("app.js", WIRING, "this.face)", "this.missing)"),
        (
            "app.js",
            WIRING,
            "Object.create(adapter)",
            "fake.create(adapter)",
        ),
        ("driver.js", DRIVER, "module.exports", "const unexported"),
        ("driver.js", DRIVER, "send()", "get send()"),
        ("driver.js", DRIVER, "send()", "set send(v)"),
    ] {
        let path = root.path().join(file);
        let mut changed = src.replace(from, to);
        if to.contains("function inner") {
            changed.push('}');
        }
        assert_ne!(changed, src, "no-op fixture {from}");
        fs::write(&path, changed).unwrap();
        assert!(
            impact(&facts, "driver.js").get("delegation").is_none(),
            "{file} {from} -> {to}"
        );
        fs::write(path, src).unwrap();
    }
    assert_eq!(
        impact(&facts, "driver.js")["delegation"]["sites"][0]["target"],
        "io"
    );
}
