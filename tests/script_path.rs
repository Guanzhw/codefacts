use codefacts::{
    lsp::LspMode,
    service::{CodeFacts, ImpactOptions},
};
use std::fs;
use tempfile::tempdir;

#[test]
fn static_path_shows_current_complete_call_lines_including_spaces_and_unicode() {
    let dir = tempdir().unwrap();
    let db = tempdir().unwrap();
    let file = dir.path().join("net.py");
    let source="def end(): return 42\r\n\r\ndef relay():\r\n    return end()  \r\n\r\ndef begin():\r\n    return '🦢', relay()\r\n";
    fs::write(&file, source).unwrap();
    let facts =
        CodeFacts::open_with_lsp(dir.path(), db.path().join("state"), LspMode::Off).unwrap();
    let check = || facts.path("begin", "end", None).unwrap();
    let p = check();
    assert_eq!(
        p["relationships"][0]["call_source"],
        "    return '🦢', relay()"
    );
    assert_eq!(p["relationships"][1]["call_source"], "    return end()  ");
    assert_eq!(p["relationships"][1]["evidence"]["start_line"], 4);
    assert_eq!(p["relationships"][0]["evidence"]["start_line"], 7);
    let modified = fs::metadata(&file).unwrap().modified().unwrap();
    fs::write(&file, source.replace("🦢", "🦆")).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(modified))
        .unwrap();
    let fresh = check();
    assert_eq!(
        fresh["relationships"][0]["call_source"],
        "    return '🦆', relay()"
    );
    assert_ne!(
        p["relationships"][0]["evidence"]["source_hash"],
        fresh["relationships"][0]["evidence"]["source_hash"]
    );
    fs::write(&file, source.replace("🦢", &"字".repeat(200))).unwrap();
    let long = check();
    assert_eq!(long["relationships"].as_array().unwrap().len(), 2);
    assert!(long["relationships"][0].get("call_source").is_none());
    assert_eq!(
        long["relationships"][1]["call_source"],
        "    return end()  "
    );
    assert!(!long.to_string().contains("字字"));
    fs::write(&file, [255u8]).unwrap();
    let gap = check();
    assert_eq!(gap["freshness"]["status"], "partial");
    assert!(!gap.to_string().contains("call_source"));
    fs::write(&file, source).unwrap();
    assert_eq!(
        check()["relationships"][0]["call_source"],
        p["relationships"][0]["call_source"]
    );
    assert!(!facts
        .path("end", "begin", None)
        .unwrap()
        .to_string()
        .contains("call_source"));
    assert!(!facts
        .path("begin", "end", Some(2))
        .unwrap()
        .to_string()
        .contains("call_source"));
    assert!(!facts
        .path("begin", "begin", None)
        .unwrap()
        .to_string()
        .contains("call_source"));
}

#[test]
fn python_nested_bodies_and_default_arguments_do_not_connect_an_outer_path() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let source = r#"def finish(): return 0
def hop(): return finish()
def cb(): return lambda: hop()
def items(xs): return (hop() for _ in xs)
def default(item=hop()): return item
def outer():
    def later(): return hop()
    return later
def ok(): return hop()
def mixed(): return (lambda: hop()), hop()
"#;
    fs::write(root.path().join("mod.py"), source).unwrap();
    let cf = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    for name in ["cb", "items", "default", "outer"] {
        let v = cf.path(name, "finish", None).unwrap();
        assert_eq!(v["status"], "no_static_path", "{name} {v}");
    }
    for name in ["ok", "mixed"] {
        let v = cf.path(name, "finish", None).unwrap();
        assert_eq!(v["status"], "ok", "{name} {v}");
        assert_eq!(v["path"][1]["name"], "hop");
        assert!(v["relationships"][0].get("call_scope").is_none());
        assert!(v.get("path_check").is_none());
    }
}

#[test]
fn anonymous_callbacks_remain_visible_but_cannot_shorten_a_calls_path() {
    for ext in ["js", "ts", "jsx", "tsx", "cjs", "mjs"] {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let file = format!("flow.{ext}");
        let source = r#"function end() {}
function sink() { end() }
function relay() { sink() }
function deferred(){ register(() => sink()) }
function both(){ register(function () { sink() }); sink() }
function start() { register(() => sink()); relay() }
const owned = () => sink()
class Service {
  field = (() => sink())
  open(){ register(() => { sink(); }); }
  close(){ sink() }
}
Service.prototype.install = function() { sink() }
"#;
        fs::write(root.path().join(&file), source).unwrap();
        let cf =
            CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
        let path = |from| cf.path(from, "sink", None).unwrap();
        for name in ["deferred", "open"] {
            let p = path(name);
            assert_eq!(p["status"], "ok", "{file} {name} {p}");
            assert_eq!(p["relationships"][0]["call_scope"], "script_callback");
            assert!(p["scope_note"].as_str().unwrap().contains("callback"));
            assert_eq!(
                cf.path(name, "end", None).unwrap()["status"],
                "no_static_path"
            );
        }
        let p = path("start");
        assert_eq!(p["path"][1]["name"], "relay", "{file} {p}");
        for name in ["both", "owned", "field", "close", "install"] {
            let p = path(name);
            assert_eq!(p["status"], "ok", "{file} {name} {p}");
            assert!(p["relationships"][0].get("call_scope").is_none(), "{p}");
        }
        let calls = cf.expand("both", Some(&file), None).unwrap();
        let sink: Vec<_> = calls["callees"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|v| v["to"]["name"] == "sink")
            .collect();
        assert_eq!(sink.len(), 2, "{calls}");
        assert_eq!(
            sink.iter()
                .filter(|v| v["call_scope"] == "script_callback")
                .count(),
            1,
            "{calls}"
        );
        let impact = cf
            .impact(ImpactOptions {
                symbol: "sink",
                file_path: Some(&file),
                limit: Some(50),
                max_depth: Some(1),
            })
            .unwrap();
        assert!(impact["scope"]["script_callback"].is_string(), "{impact}");
        let late = impact["affected"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["symbol"]["name"] == "deferred")
            .unwrap();
        assert_eq!(late["witness"]["call_scope"], "script_callback", "{late}");
        fs::write(
            root.path().join(&file),
            source.replace("register(() => sink())", "sink()"),
        )
        .unwrap();
        assert_eq!(path("deferred")["status"], "ok");
    }
}
#[test]
fn only_distinct_caller_ids_get_routes_to_a_unique_destination() {
    for ext in ["js", "ts"] {
        let root = tempdir().unwrap();
        let db = tempdir().unwrap();
        let path = root.path().join(format!("app.{ext}"));
        let code = r#"class Read { finish() {}
 middle(){this.finish()}
 begin(){this.middle()} }
class Later { begin(){ register(()=>new Read().finish()) } }
class Other { begin(){} }
class Direct { begin(){new Read().finish()} }
"#;
        fs::write(&path, code).unwrap();
        let cf = CodeFacts::open_with_lsp(root.path(), db.path().join("db"), LspMode::Off).unwrap();
        let answer = |max| cf.path("begin", "finish", max).unwrap();
        let z = answer(None);
        assert_eq!(z["status"], "ambiguous", "{z}");
        assert_eq!(z["matches"].as_array().unwrap().len(), 4);
        assert!(z.get("path").is_none() && z.get("checked_path").is_none());
        let routes = z["caller_routes"]["routes"]
            .as_array()
            .expect("verified alternatives");
        assert_eq!(routes.len(), 1, "{z}");
        assert_eq!(z["caller_routes"]["limited"], true);
        assert_eq!(
            z["caller_routes"]["definition_checks"]["status"],
            "static_only"
        );
        assert!(z["caller_routes"]["definition_checks"]
            .get("provider")
            .is_none());
        assert_eq!(routes[0]["path"][0]["qualified_name"], "Read.begin");
        assert_eq!(
            routes[0]["relationships"][1]["call_source"],
            " middle(){this.finish()}"
        );
        for route in routes {
            let selected = cf
                .path(route["path"][0]["id"].as_str().unwrap(), "finish", None)
                .unwrap();
            assert_eq!(selected["path"], route["path"]);
            assert_eq!(selected["relationships"], route["relationships"]);
            assert!(selected.get("caller_routes").is_none());
        }
        assert!(answer(Some(1)).get("caller_routes").is_none());
        let short = answer(Some(2));
        assert!(short.get("caller_routes").is_none());
        assert_eq!(short["caller_route_check"]["limited"], true);
        let explicit = cf
            .path_with_files("begin", Some(&format!("app.{ext}")), "finish", None, None)
            .unwrap();
        assert_eq!(explicit["status"], "ambiguous");
        assert!(explicit.get("caller_routes").is_none());
        fs::write(
            &path,
            code.replace("middle(){this.finish()}", "middle(){return 0}"),
        )
        .unwrap();
        let after = answer(None);
        assert!(after.get("caller_routes").is_none());
        assert_ne!(
            after["freshness"]["generation"],
            z["freshness"]["generation"]
        );
        fs::write(&path, format!("{code}class More {{ finish(){{}} }}\n")).unwrap();
        assert!(answer(None).get("caller_routes").is_none());
    }
}

#[test]
fn static_alternatives_share_the_limit_without_displacing_choices() {
    let root = tempdir().unwrap();
    let db = tempdir().unwrap();
    let mut source = String::from("def goal(): pass\n");
    for i in 0..6 {
        source.push_str(&format!(
            "class S{i}:\n    def begin(self): return goal()\n"
        ));
    }
    fs::write(root.path().join("app.py"), source).unwrap();
    let cf = CodeFacts::open_with_lsp(root.path(), db.path().join("db"), LspMode::Off).unwrap();
    let z = cf.path("begin", "goal", None).unwrap();
    assert_eq!(z["status"], "ambiguous");
    assert_eq!(z["matches"].as_array().unwrap().len(), 6);
    let routes = &z["caller_routes"];
    assert_eq!(routes["limited"], true, "{z}");
    assert_eq!(routes["routes"].as_array().unwrap().len(), 4);
    assert!(routes.get("definition_checks").is_none());
    for (i, r) in routes["routes"].as_array().unwrap().iter().enumerate() {
        assert_eq!(r["path"][0]["qualified_name"], format!("S{i}.begin"));
        assert_eq!(r["relationships"][0]["evidence"]["confidence"], "static");
    }
}

#[test]
fn named_path_endpoints_skip_only_ordinary_local_variables() {
    for ext in ["js", "ts"] {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let file = format!("target.{ext}");
        let p = root.path().join(&file);
        let code = r#"function start() { end() }
function end() {}
function unrelated(){ const start=1; const end=0; return start+end }
"#;
        fs::write(&p, code).unwrap();
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
        let path = |from: &str| {
            facts
                .path_with_files(from, Some(&file), "end", Some(&file), None)
                .unwrap()
        };
        let z = path("start");
        assert_eq!(z["status"], "ok", "{z}");
        assert_eq!(z["path"][0]["evidence"]["start_line"], 1);
        assert_eq!(z["path"][1]["evidence"]["start_line"], 2);
        assert_eq!(
            facts.path("start", "end", None).unwrap()["status"],
            "ambiguous"
        );
        assert_eq!(
            facts.expand("start", Some(&file), None).unwrap()["status"],
            "ambiguous"
        );
        assert_eq!(
            path(&format!("variable:{file}:start:3"))["status"],
            "no_static_path"
        );
        for clash in [
            "class Another { start(){} }",
            "function x(){ const start=()=>0 }",
        ] {
            fs::write(&p, format!("{code}{clash}\n")).unwrap();
            let z = path("start");
            assert_eq!(z["status"], "ambiguous", "{z}");
        }
        fs::write(
            &p,
            "const start=1;\nclass Another { start(){} }\nfunction end() {}\n",
        )
        .unwrap();
        let z = path("start");
        assert_eq!(z["status"], "ambiguous", "{z}");
    }
}
