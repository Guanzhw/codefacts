use serde_json::Value;
use std::{
    fs,
    process::{Command, Output},
};
use tempfile::{tempdir, TempDir};

struct Fixture {
    root: TempDir,
    state: TempDir,
}
impl Fixture {
    fn new() -> Self {
        let root = tempdir().unwrap();
        for (file, source) in [
            (
                "lib.rs",
                "pub fn helper() {}\npub fn entry() { helper(); }\n",
            ),
            ("other.rs", "pub fn duplicate() {}\n"),
            ("again.rs", "pub fn duplicate() {}\n"),
            ("README.md", "# Navigation\n\n## helper contract\n"),
        ] {
            fs::write(root.path().join(file), source).unwrap();
        }
        Self {
            root,
            state: tempdir().unwrap(),
        }
    }
    fn run(&self, args: &[&str], json: bool) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_codefacts"));
        command.args(args).args([
            "--root",
            self.root.path().to_str().unwrap(),
            "--state",
            self.state.path().join("index.sqlite").to_str().unwrap(),
            "--lsp",
            "off",
        ]);
        if json {
            command.args(["--format", "full"]);
        }
        command.output().unwrap()
    }
    fn json(&self, args: &[&str]) -> Value {
        let output = self.run(args, true);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

#[test]
fn native_licenses_are_self_contained_and_need_no_index() {
    let root = tempdir().unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_codefacts"))
        .current_dir(root.path())
        .arg("--licenses")
        .output()
        .unwrap();
    assert!(result.status.success());
    assert!(result.stderr.is_empty());
    assert_eq!(
        result.stdout,
        concat!(
            include_str!("../LICENSE"),
            "\n",
            include_str!("../THIRD-PARTY-NOTICES.txt")
        )
        .as_bytes()
    );
    assert!(!root.path().join(".codefacts").exists());
}

#[test]
fn release_license_audit_covers_every_native_package() {
    use std::collections::BTreeSet;

    let assets: Value = serde_json::from_str(include_str!("../npm/assets.json")).unwrap();
    let policy: toml::Value = toml::from_str(include_str!("../deny.toml")).unwrap();
    let audited: BTreeSet<_> = policy["graph"]["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|triple| triple.as_str().unwrap().to_owned())
        .collect();
    let mut shipped = BTreeSet::new();
    for asset in assets.as_object().unwrap().values() {
        let cpu = match asset["cpu"].as_str().unwrap() {
            "x64" => "x86_64",
            "arm64" => "aarch64",
            other => panic!("missing CPU mapping for {other}"),
        };
        let os = match asset["os"].as_str().unwrap() {
            "win32" => "pc-windows-msvc",
            "linux" => "unknown-linux-gnu",
            "darwin" => "apple-darwin",
            other => panic!("missing OS mapping for {other}"),
        };
        shipped.insert(format!("{cpu}-{os}"));
    }
    assert!(shipped.is_subset(&audited), "{shipped:?} vs {audited:?}");
}

#[test]
fn offline_callee_sources_are_separate_and_use_exact_positions() {
    for (name,code,receiver) in [
        ("x.py","class Steps(Unknown):\n    def run(self, box): return '🐟', self.show(), box.show(), self.show()\n    def show(self): pass\n","self"),
        ("x.ts","class Steps extends Unknown {\n\trun(box:any) { return ['🐟', this.show(), box.show(), this.show()] }\n\tshow(){}\n}","this"),
    ] {
        let f=Fixture::new();
        let path=f.root.path().join(name);
        fs::write(&path,code).unwrap();
        let args=["callees","Steps.run","--file",name,"--check-calls"];
        let v=f.json(&args);
        assert_eq!(v["status"],"no_verified_call","{v}");
        assert_eq!(v["verified_count"],0);
        assert_eq!(v["unverified"]["count"],3,"{v}");
        assert_eq!(v["callees"],serde_json::json!([]));
        let review=&v["source_review"];
        assert_eq!(review["confidence"],"conditional","{v}");
        assert_eq!(review["receiver"],receiver);
        assert_eq!(review["owner"],"Steps");
        assert_eq!(review["source_hash"],v["definition"]["evidence"]["source_hash"]);
        let sites=review["sites"].as_array().unwrap();
        let line=code.lines().nth(1).unwrap();
        let columns:Vec<_>=line.match_indices("show()").map(|(i,_)|line[..i].encode_utf16().count()).collect();
        assert_eq!(sites.len(),2);
        for (site,pos) in sites.iter().zip([columns[0], columns[2]]) {
            assert_eq!(site["source_line"],line);
            assert_eq!(site["call_position"],format!("2:{pos}"));
            assert_eq!(site["declaration_line"],3);
            assert_eq!(site["declared_method"],"show");
        }
        let text=String::from_utf8(f.run(&args,false).stdout).unwrap();
        assert!(text.contains("conditional") && text.contains("show") && text.contains("unverified"),"{text}");
        let capped=f.json(&[args.as_slice(),&["--limit","1"]].concat());
        assert_eq!(capped["source_review"]["sites"].as_array().unwrap().len(),1);
        assert_eq!(capped["source_review"]["truncated"],true);
        assert_eq!(capped["truncated"],true);
        let plain=f.json(&args[..4]);
        assert!(plain.get("source_review").is_none());
        fs::write(&path,code.replace("show()", "step()")).unwrap();
        let edited=f.json(&args);
        assert_ne!(edited["source_review"]["source_hash"],review["source_hash"]);
        assert!(!edited.to_string().contains("show"));
        fs::write(f.root.path().join("broken.py"),[0xff]).unwrap();
        let partial=f.json(&args);
        assert_eq!(partial["freshness"]["status"],"partial","{partial}");
        assert!(partial.get("source_review").is_none());
    }
}

#[test]
fn offline_callee_sources_avoid_unsupported_syntax_and_proved_sites() {
    for (name,code) in [
        ("x.js","class A extends B {\n run(box){ return box.stop() }\n stop(){}\n}"),
        ("x.js","class A extends B {\n run(){ return ()=>this.stop() }\n stop(){}\n}"),
        ("x.ts","class A extends B {\n run(){ return this.stop() }\n get stop(){return ()=>1}\n}"),
        ("x.ts","class A extends B {\n run(){ return this.stop() }\n stop(){}\n stop(){}\n}"),
        ("x.ts","class A extends B {\n run(){ this.stop=foreign; return this.stop() }\n stop(){}\n}"),
        ("x.py","class A(B):\n def run(self): return self.stop()\n @property\n def stop(self): pass\n"),
        ("x.py","class A(B):\n def run(self): self = x; return self.stop()\n def stop(self): pass\n"),
        ("x.py","class A(B):\n def run(self): return self.stop()\n def stop(self): pass\n def reset(self): self.stop = x\n"),
        ("x.py","class A:\n def run(self): return self.stop()\n def stop(self): pass\n"),
    ] {
        let f=Fixture::new();
        fs::write(f.root.path().join(name),code).unwrap();
        let v=f.json(&["callees","A.run","--file",name,"--check-calls"]);
        assert!(v.get("source_review").is_none(),"{code}: {v}");
    }
}

#[test]
fn checked_callees_selects_only_direct_known_calls_offline() {
    let f = Fixture::new();
    for (file,text) in [
        ("example.py","class E:\n    def run(self, item):\n        self.finish()\n        item.finish()\n        return lambda: item.finish()\n    def finish(self): pass\n"),
        ("other.py","class Q:\n    def finish(self): pass\n"),
        ("empty.py","def empty(): pass\n"),
    ] {fs::write(f.root.path().join(file),text).unwrap();}
    let args = [
        "callees",
        "run",
        "--file",
        "example.py",
        "--line",
        "2",
        "--check-calls",
    ];
    let x = f.json(&args);
    assert_eq!(x["section"], "checked_callees");
    assert_eq!(x["status"], "ok", "{x}");
    assert_eq!(x["callees"].as_array().unwrap().len(), 1);
    assert_eq!(x["callees"][0]["to"]["qualified_name"], "E.finish");
    assert_eq!(x["callees"][0]["evidence"]["confidence"], "static");
    assert_eq!(x["unverified"]["count"], 1, "{x}");
    assert_eq!(x["definition_checks"]["checked"], 0);
    assert!(x["definition_checks"]["status"]
        .as_str()
        .unwrap()
        .contains("unavailable"));
    assert_eq!(x["excluded_scopes"], 1);
    for (sym, status) in [
        ("entry", "ok"),
        ("finish", "ambiguous"),
        ("missing", "not_found"),
        ("empty", "no_verified_call"),
    ] {
        let got = f.json(&["callees", sym, "--check-calls"]);
        assert_eq!(got["status"], status, "{got}");
    }
    for invalid in [
        &["callees", "run", "--check-calls", "--check-calls"][..],
        &["callers", "run", "--check-calls"],
        &["callees", "run", "--check-calls", "--cursor", "x"],
    ] {
        assert!(!f.run(invalid, true).status.success(), "{invalid:?}");
    }
}

#[test]
fn checked_rust_local_invocations_have_current_positions_and_scopes() {
    let f = Fixture::new();
    let line = "pub fn go() { let _ = \"🦀\"; work(); let _hold = || work(); work(); }";
    let sym = f.root.path().join("calls.rs");
    let code=format!("fn work() {{}}\n{line}\nfn future() {{ let _later = async {{ work(); }}; }}\nfn invoke(work: fn()) {{ work(); }}\nfn renamed() {{ let work = || (); work(); }}\nfn nested() {{ fn work() {{}} work(); }}\nfn renamed_import() {{ use elsewhere::work; work(); }}\nfn wildcard() {{ use elsewhere::*; work(); }}\n");
    fs::write(&sym, &code).unwrap();
    let call = |name: &str| f.json(&["callees", name, "--file", "calls.rs", "--check-calls"]);
    let got = call("go");
    assert_eq!(got["status"], "ok", "{got}");
    assert_eq!(got["definition_checks"]["status"], "static_only");
    assert_eq!(got["verified_count"], 2);
    assert_eq!(got["excluded_scopes"], 1);
    let positions: Vec<_> = line
        .match_indices("work()")
        .map(|(i, _)| line[..i].encode_utf16().count())
        .collect();
    for (row, col) in got["callees"]
        .as_array()
        .unwrap()
        .iter()
        .zip([positions[0], positions[2]])
    {
        assert_eq!(row["to"]["name"], "work");
        assert_eq!(row["to"]["evidence"]["start_line"], 1);
        assert_eq!(row["call_position"], format!("2:{col}"));
        assert_eq!(row["evidence"]["confidence"], "static");
    }
    for sym in [
        "invoke",
        "renamed",
        "nested",
        "renamed_import",
        "wildcard",
        "future",
    ] {
        let page = call(sym);
        assert_eq!(page["status"], "no_verified_call", "{sym} {page}");
        assert_eq!(page["callees"], serde_json::json!([]));
    }
    assert_eq!(call("future")["excluded_scopes"], 1);
    let before = fs::metadata(&sym).unwrap().modified().unwrap();
    fs::write(&sym, code.replace("work(); let", "gone(); let")).unwrap();
    fs::File::options()
        .write(true)
        .open(&sym)
        .unwrap()
        .set_modified(before)
        .unwrap();
    let changed = call("go");
    assert_eq!(changed["verified_count"], 1, "{changed}");
    assert_eq!(
        changed["callees"][0]["call_position"],
        format!("2:{}", positions[2])
    );
}

#[test]
fn bare_rust_calls_need_an_actual_lexical_binding() {
    let f = Fixture::new();
    fs::write(
        f.root.path().join("direct.rs"),
        r#"fn nothing() {}
fn bad(done:fn()) { done(); }
fn by_value(){let done=|| ();done();}
fn foreign() { use elsewhere::other as done; done(); }
fn glob() { use elsewhere::*; done(); }
fn raw_shadow(r#nothing:fn()){nothing();}
fn raw_name(){ r#yield(); }
fn r#yield(){}
fn nested(){fn nothing(){} nothing();}
fn fallback(x:fn()){let mut nothing=x;nothing();}
fn call(){nothing();}
fn invoke(x:fn()){let done=x;let _=|| done();}
fn h(){let _=|| nothing();}
"#,
    )
    .unwrap();
    fs::write(
        f.root.path().join("elsewhere.rs"),
        "pub fn done(){}\npub fn other(){}\n",
    )
    .unwrap();
    for name in [
        "bad",
        "by_value",
        "foreign",
        "glob",
        "raw_shadow",
        "nested",
        "fallback",
        "invoke",
    ] {
        let normal = f.json(&["callees", name, "--file", "direct.rs"]);
        assert!(
            normal["callees"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["evidence"]["confidence"] != "static"),
            "{normal}"
        );
        let checked = f.json(&["callees", name, "--file", "direct.rs", "--check-calls"]);
        assert_eq!(checked["status"], "no_verified_call", "{checked}");
    }
    for (name, target) in [("raw_name", "r#yield"), ("call", "nothing")] {
        let checked = f.json(&["callees", name, "--file", "direct.rs", "--check-calls"]);
        assert_eq!(checked["callees"][0]["to"]["name"], target, "{checked}");
    }
    let path = f.json(&["path", "h", "function:direct.rs:nothing:1"]);
    assert_ne!(path["status"], "ok", "{path}");
}

#[test]
fn rust_tests_only_reach_visible_parent_functions() {
    let f = Fixture::new();
    let source = r#"pub fn task(){}
mod explicit {
    use super::task;
    #[test] fn runs(){ task(); }
    #[test] fn shadow(task:fn()){ task(); }
}
mod plain {
    #[test] fn unbound(){ task(); }
    #[test] fn path(){super::task();}
}
mod via_glob {
    use super::*;
    #[test] fn included(){task();}
}
mod hidden {
    use super::*;
    fn task(){}
    #[test] fn independent(){task();}
}
mod conditional {
    #[cfg(any())] use super::task;
    #[test] fn guarded(){task();}
}
"#;
    fs::write(f.root.path().join("unit.rs"), source).unwrap();
    let id = "function:unit.rs:task:1";
    for name in ["runs", "path", "included"] {
        let result = f.json(&["callees", name, "--file", "unit.rs", "--check-calls"]);
        assert_eq!(result["callees"][0]["to"]["id"], id, "{result}");
        assert_eq!(result["callees"][0]["evidence"]["confidence"], "static");
    }
    for name in ["shadow", "unbound", "independent", "guarded"] {
        let result = f.json(&["callees", name, "--file", "unit.rs"]);
        assert!(
            result["callees"]
                .as_array()
                .unwrap()
                .iter()
                .all(|v| v["to"]["id"] != id || v["evidence"]["confidence"] != "static"),
            "{result}"
        );
    }
}

#[test]
fn rust_free_calls_follow_declared_module_and_exact_import_across_refreshes() {
    let f = Fixture::new();
    let src = f.root.path().join("src");
    fs::create_dir(&src).unwrap();
    let root = src.join("lib.rs");
    let child = src.join("worker.rs");
    let layout="mod worker;\nmacro_rules! unused { () => {} }\nmod client;\nmod other;\nfn start(){worker::done();}\nfn rooted(){crate::worker::done();}\nfn wrong(){unknown::done();}\n";
    let callee = "pub(crate) fn done(){}\n";
    let callers="use crate::worker::done;\nfn dispatch(){done();}\nfn shadow(done:fn()){done();}\nfn wrong(){use crate::other::done; done();}\nfn scoped(){crate::worker::done();}\n";
    fs::write(&root, layout).unwrap();
    fs::write(&child, callee).unwrap();
    fs::write(src.join("other.rs"), callee).unwrap();
    fs::write(src.join("client.rs"), callers).unwrap();
    let check = |expected: bool| {
        for (file, name, ok) in [
            ("src/lib.rs", "start", true),
            ("src/lib.rs", "rooted", true),
            ("src/lib.rs", "wrong", false),
            ("src/client.rs", "dispatch", true),
            ("src/client.rs", "shadow", false),
            ("src/client.rs", "wrong", false),
            ("src/client.rs", "scoped", true),
        ] {
            for checked in [false, true] {
                let mut args = vec!["callees", name, "--file", file];
                if checked {
                    args.push("--check-calls");
                }
                let result = f.json(&args);
                let rows = result["callees"].as_array().unwrap();
                let hits: Vec<_> = rows
                    .iter()
                    .filter(|e| e["evidence"]["confidence"] == "static")
                    .collect();
                assert_eq!(hits.len(), usize::from(ok && expected), "{args:?} {result}");
                if ok && expected {
                    assert_eq!(hits[0]["to"]["id"], "function:src/worker.rs:done:1");
                    assert!(hits[0]["call_position"].is_string());
                    assert_eq!(hits[0]["receiver_binding"], "rust_module_function");
                }
            }
        }
    };
    check(true);
    let ts = fs::metadata(&root).unwrap().modified().unwrap();
    fs::write(&root, layout.replace("mod worker;", "mod sports;")).unwrap();
    fs::File::options()
        .write(true)
        .open(&root)
        .unwrap()
        .set_modified(ts)
        .unwrap();
    check(false);
    for edit in [
        "#[cfg(unix)] mod worker;",
        "#[path=\"wire.rs\"] mod worker;",
        "mod worker; mod worker;",
        "mod worker {}",
    ] {
        fs::write(&root, layout.replace("mod worker;", edit)).unwrap();
        check(false);
    }
    fs::write(&root, layout).unwrap();
    for edit in [
        "fn done(){}",
        "pub(crate) fn done(){} pub(crate) fn done(){}",
        "#[cfg(unix)] pub(crate) fn done(){}",
        "pub mod vendor {pub fn done(){}}",
        "pub(crate) fn gone(){}",
    ] {
        fs::write(&child, edit).unwrap();
        check(false);
    }
    fs::remove_file(&child).unwrap();
    check(false);
    fs::write(&child, callee).unwrap();
    fs::write(src.join("main.rs"), "fn main(){}").unwrap();
    check(false);
    fs::remove_file(src.join("main.rs")).unwrap();
    check(true);
    fs::create_dir(src.join("worker")).unwrap();
    let rival = src.join("worker/mod.rs");
    fs::write(&rival, "pub fn rival(){}").unwrap();
    check(false);
    fs::remove_file(&rival).unwrap();
    check(true);
}

#[test]
fn checked_rust_keeps_owner_and_rejects_non_call_bindings() {
    let f = Fixture::new();
    fs::write(
        f.root.path().join("client.rs"),
        r#"struct Client;
impl Client {
    fn send(&self) {}
    fn run(&self) { self.send(); }
    fn new() -> Self { Client }
    fn make() -> Self { Self::new() }
}
struct Other;
impl Other { fn send(&self) {} }
macro_rules! spark { () => {} }
fn smoke() { spark!(); }
#[cfg(feature="extra")]
fn gated() {}
fn optional() { gated(); }
fn mystery(x: &Unknown) { x.send(); }
"#,
    )
    .unwrap();
    for (name, target) in [("run", "send"), ("make", "new")] {
        let args = ["callees", name, "--file", "client.rs", "--check-calls"];
        let v = f.json(&args);
        assert_eq!(v["verified_count"], 1, "{v}");
        assert_eq!(v["callees"][0]["to"]["name"], target);
        for node in [&v["definition"], &v["callees"][0]["to"]] {
            let id = node["rust_impl"]["owner_ref"].as_str().unwrap();
            assert_eq!(v["rust_impl_owners"][id]["receiver"], "Client");
        }
        let md = f.run(&args, false);
        let text = String::from_utf8(md.stdout).unwrap();
        assert!(
            md.status.success() && text.contains(target) && text.contains("client.rs"),
            "{text}"
        );
    }
    for name in ["smoke", "optional", "mystery"] {
        let v = f.json(&["callees", name, "--file", "client.rs", "--check-calls"]);
        assert_eq!(v["status"], "no_verified_call", "{v}");
    }
    let many = f.json(&["callees", "send", "--file", "client.rs", "--check-calls"]);
    assert_eq!(many["status"], "ambiguous");
    assert_eq!(many["rust_impl_owners"].as_object().unwrap().len(), 2);
}

#[test]
fn symbol_aliases_preserve_source_and_relationship_direction() {
    let fixture = Fixture::new();
    let node = fixture.json(&["node", "helper"]);
    assert_eq!(node["definition"]["evidence"]["file_path"], "lib.rs");
    assert_eq!(node["definition"]["evidence"]["start_line"], 1);
    assert_eq!(node["callers"][0]["from"]["name"], "entry");
    assert_eq!(node["callers"][0]["to"]["name"], "helper");
    let callers = fixture.json(&["callers", "helper"]);
    let callees = fixture.json(&["callees", "entry"]);
    assert_eq!(callers["section"], "callers");
    assert_eq!(callers["callers"][0]["from"]["name"], "entry");
    assert_eq!(callees["callees"][0]["to"]["name"], "helper");
    let ambiguous = fixture.json(&["node", "duplicate"]);
    assert_eq!(ambiguous["status"], "ambiguous");
    assert_eq!(ambiguous["matches"].as_array().unwrap().len(), 2);
    assert_eq!(
        fixture.json(&["node", "duplicate", "--file", "other.rs"])["definition"]["evidence"]
            ["file_path"],
        "other.rs"
    );
    assert_eq!(fixture.json(&["node", "absent"])["status"], "not_found");
}

#[test]
fn impact_path_and_edit_use_the_current_static_graph() {
    let fixture = Fixture::new();
    let map = fixture.json(&["map"]);
    let search = fixture.json(&["search", "helper", "--detail", "context"]);
    assert_eq!(
        map["freshness"]["generation"],
        search["freshness"]["generation"]
    );
    assert!(search["results"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["kind"] == "heading"));
    assert_eq!(
        fixture.json(&["outline", "lib.rs"])["symbols"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let impact = fixture.json(&["impact", "helper"]);
    assert_eq!(impact["affected"][0]["symbol"]["name"], "entry");
    assert_eq!(impact["affected"][0]["distance"], 1);
    assert_eq!(impact["affected"][0]["witness_direction"], "reverse");
    assert_eq!(impact["traversal"]["exhausted"], true);
    assert_eq!(fixture.json(&["path", "entry", "helper"])["status"], "ok");
    fs::write(
        fixture.root.path().join("lib.rs"),
        "pub fn helper() {}\npub fn changed() { helper(); }\n",
    )
    .unwrap();
    let changed = fixture.json(&["impact", "helper"]);
    assert!(
        changed["freshness"]["generation"].as_i64().unwrap()
            > map["freshness"]["generation"].as_i64().unwrap()
    );
    assert_eq!(changed["affected"][0]["symbol"]["name"], "changed");
}

#[test]
fn exploration_range_and_default_cwd_return_verified_source() {
    let fixture = Fixture::new();
    let hash = fixture.json(&["node", "helper"])["definition"]["evidence"]["source_hash"]
        .as_str()
        .unwrap()
        .to_owned();
    let output = fixture.run(
        &[
            "explore",
            "--file",
            "lib.rs",
            "--start-line",
            "1",
            "--end-line",
            "1",
        ],
        false,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("pub fn helper() {}"));
    assert!(!text.contains("pub fn entry()"));
    assert!(!text.contains(&hash), "{text}");
    assert!(text.len() <= 24_001);
    let output = Command::new(env!("CARGO_BIN_EXE_codefacts"))
        .current_dir(fixture.root.path())
        .args([
            "node",
            "helper",
            "--lsp",
            "off",
            "--state",
            fixture.state.path().join("cwd.sqlite").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("pub fn helper() {}"));
    assert!(text.contains("repository_root"));
    assert!(!fixture.root.path().join(".codefacts").exists());
}

#[test]
fn invalid_options_and_mcp_root_constraints_fail_explicitly() {
    let fixture = Fixture::new();
    for args in [
        &["impact", "helper", "--max-depth", "0"][..],
        &["impact", "helper", "--max-depth", "11"],
        &["node", "helper", "--max-depth", "2"],
        &["explore", "--end-line", "3"],
        &["search"],
        &["map", "surplus"],
        &["map", "--tools", "all"],
    ] {
        let output = fixture.run(args, false);
        assert_eq!(
            output.status.code(),
            Some(2),
            "args={args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.is_empty());
    }
    let output = Command::new(env!("CARGO_BIN_EXE_codefacts"))
        .args(["mcp", "--state", "outside.sqlite"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--state requires --root"));
}

#[test]
fn default_alias_text_keeps_call_direction_and_locations_without_generated_hashes() {
    let fixture = Fixture::new();
    let hash = fixture.json(&["node", "helper"])["definition"]["evidence"]["source_hash"]
        .as_str()
        .unwrap()
        .to_owned();
    for (args, section, counterpart) in [
        (&["node", "helper"][..], "callers", "entry"),
        (&["callers", "helper"][..], "callers", "entry"),
        (&["callees", "entry"][..], "callees", "helper"),
    ] {
        let output = fixture.run(args, false);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8(output.stdout).unwrap();
        for fact in [section, counterpart, "lib.rs:2", "static"] {
            assert!(text.contains(fact), "missing {fact}: {text}");
        }
        assert!(!text.contains(&hash), "{text}");
        assert!(!text.contains("source_hash"), "{text}");
        assert!(!text.contains("format:"), "{text}");
    }
}
#[test]
fn impact_cursor_pages_conditional_calls_without_replaying_the_walk() {
    let a = Fixture::new();
    let b = Fixture::new();
    let src="export class Port {\n put(){}\n other(){}\n unsafe(key:string){this[key]=f;this.put();this.put();this.put()}\n}";
    let client =
        "import type {Port} from './port';\nfunction caller(p:Port){ p.put(); p.put(); p.put(); }";
    for f in [&a, &b] {
        fs::write(f.root.path().join("port.ts"), src).unwrap();
        fs::write(f.root.path().join("read.ts"), client).unwrap();
    }
    let seed = a.json(&["impact", "put", "--limit", "2"]);
    assert_eq!(seed["review"]["truncated"], true, "{seed}");
    let first = seed["review"]["next_cursor"]
        .as_str()
        .unwrap_or_else(|| panic!("{seed}"));
    let second = a.json(&[
        "impact",
        "method:port.ts:put:2",
        "--limit",
        "2",
        "--cursor",
        first,
    ]);
    let next = second["review"]["next_cursor"].as_str().unwrap();
    assert_ne!(first, next);
    let last = a.json(&["impact", "put", "--limit", "3", "--cursor", next]);
    assert_eq!(last["review"]["truncated"], false);
    assert!(last["review"].get("next_cursor").is_none());
    for v in [&second, &last] {
        assert_eq!(v["status"], "ok");
        assert_eq!(v["section"], "review");
        assert_eq!(v["definition"]["id"], seed["definition"]["id"]);
        for key in ["affected", "tests", "traversal"] {
            assert!(v.get(key).is_none(), "{v}");
        }
    }
    let slots = [&seed, &second, &last]
        .into_iter()
        .flat_map(|p| p["review"]["sites"].as_array().unwrap())
        .map(|r| {
            assert_eq!(r["evidence"]["confidence"], "conditional");
            (
                r["evidence"]["file_path"].as_str().unwrap(),
                r["call_position"].as_str().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(slots.len(), 6);
    assert_eq!(
        slots.iter().collect::<std::collections::HashSet<_>>().len(),
        6
    );
    assert_eq!(
        slots.iter().filter(|(path, _)| *path == "read.ts").count(),
        3
    );
    let reply = a.run(&["impact", "put", "--limit", "2", "--cursor", first], false);
    let text = String::from_utf8(reply.stdout).unwrap();
    assert!(
        reply.status.success()
            && text.contains(next)
            && text.contains("review")
            && text.contains("conditional"),
        "{text}"
    );
    for (f, name, cursor) in [
        (&a, "put", "broken"),
        (&a, "other", first),
        (&b, "put", first),
    ] {
        assert!(!f
            .run(&["impact", name, "--cursor", cursor], true)
            .status
            .success());
    }
    let path = a.root.path().join("read.ts");
    let stamp = fs::metadata(&path).unwrap().modified().unwrap();
    let edit = client.replace("p.put()", "p.get()");
    fs::write(&path, &edit).unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    let changed = a.json(&["impact", "put", "--cursor", first]);
    assert_eq!(changed["status"], "stale_cursor", "{changed}");
    assert!(changed.get("review").is_none());
    // A different state file can happen to have the same generation.
    let rebuilt = Fixture {
        root: a.root,
        state: tempdir().unwrap(),
    };
    let again = rebuilt.json(&["impact", "put", "--cursor", first]);
    assert_eq!(again["status"], "stale_cursor", "{again}");
    assert_eq!(
        again["freshness"]["generation"],
        seed["freshness"]["generation"]
    );
}

#[test]
fn file_cursor_handles_repeated_lines_and_does_not_replay_symbol_calls() {
    let a = Fixture::new();
    let file = a.root.path().join("a.py");
    let src="def hit(): pass\ndef other(): pass\ndef caller(): hit()\nhit(); hit(); hit()\nhit()\nhit()\nhit()\n";
    fs::write(&file, src).unwrap();
    let seed = a.json(&["impact", "hit", "--limit", "2"]);
    let first = seed["review"]["file_cursor"]
        .as_str()
        .unwrap_or_else(|| panic!("{seed}"));
    assert!(first.len() <= 128 && first.is_ascii());
    assert_eq!(seed["affected"][0]["witness"]["call_position"], "3:14");
    let positions = |v: &Value| {
        v["review"]["sites"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["call_position"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let mut sites = positions(&seed);
    assert_eq!(sites.len(), 2);
    let mut next = Some(first.to_owned());
    for n in ["1", "3", "1"] {
        let Some(cursor) = next.take() else { break };
        let args = ["impact", "hit", "--limit", n, "--cursor", cursor.as_str()];
        let page = a.json(&args);
        assert_eq!(page["status"], "ok");
        assert_eq!(page["section"], "review");
        assert_eq!(page["definition"]["id"], seed["definition"]["id"]);
        for k in ["affected", "tests", "traversal"] {
            assert!(page.get(k).is_none());
        }
        let more = positions(&page);
        assert!(more.len() <= n.parse::<usize>().unwrap());
        sites.extend(more);
        next = page["review"]["file_cursor"].as_str().map(str::to_owned);
        assert_eq!(page["review"]["truncated"], next.is_some());
    }
    assert!(next.is_none());
    sites.sort();
    assert_eq!(sites, ["4:0", "4:14", "4:7", "5:0", "6:0", "7:0"]);
    let rendered =
        String::from_utf8(a.run(&["impact", "hit", "--limit", "2"], false).stdout).unwrap();
    // Depending on the random repository path, a URL-safe cursor can
    // contain Markdown-sensitive underscores. Both forms must copy intact.
    let bare = format!("- file_cursor: {first}");
    let quoted = format!("- file_cursor: `{first}`");
    assert!(
        rendered.lines().any(|line| line == bare || line == quoted),
        "{rendered}"
    );
    let other = Fixture::new();
    fs::write(other.root.path().join("a.py"), src).unwrap();
    assert!(!other
        .run(&["impact", "hit", "--cursor", first], true)
        .status
        .success());
    assert!(!a
        .run(&["impact", "other", "--cursor", first], true)
        .status
        .success());
    let mut bad = first.to_string();
    bad.replace_range(8..9, if &first[8..9] == "A" { "B" } else { "A" });
    assert!(!a
        .run(&["impact", "hit", "--cursor", &bad], true)
        .status
        .success());
    let timestamp = fs::metadata(&file).unwrap().modified().unwrap();
    fs::write(&file, src.replacen("hit(); hit()", "hit(); foo()", 1)).unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(timestamp)
        .unwrap();
    let stale = a.json(&["impact", "hit", "--cursor", first]);
    assert_eq!(stale["status"], "stale_cursor");
    assert!(stale.get("review").is_none());
    let rebuilt = Fixture {
        root: a.root,
        state: tempdir().unwrap(),
    };
    assert_eq!(
        rebuilt.json(&["impact", "hit", "--cursor", first])["status"],
        "stale_cursor"
    );
}

#[test]
fn construction_cursors_mix_tests_and_source_without_losing_occurrences() {
    let a = Fixture::new();
    let put = |k: &str, v: &str| fs::write(a.root.path().join(k), v).unwrap();
    put("items.ts", "export class Box {\nconstructor(){}\nstatic create(){return new Box()}\n}\nexport class Item {\nconstructor(){}\n}");
    put(
        "a.spec.ts",
        "import {Box} from './items';\nnew Box(); new Box();\nnew Box();\nnew Box();\nnew Box();",
    );
    put(
        "z.ts",
        "import {Box} from './items';\nnew Box();new Box();\nnew Box();\nnew Box();",
    );
    for (name, section, key) in [
        ("Box", "review", "file_cursor"),
        ("constructor", "direct_calls", "next_cursor"),
    ] {
        let mut got = std::collections::BTreeSet::new();
        let mut cursor = None::<String>;
        for (i, n) in ["5", "1", "2", "3", "1"].into_iter().enumerate() {
            let mut args = vec!["impact", name, "--file", "items.ts", "--limit", n];
            if let Some(t) = cursor.as_deref() {
                args.extend(["--cursor", t]);
            }
            let v = a.json(&args);
            let rows = v[section]["sites"]
                .as_array()
                .unwrap_or_else(|| panic!("{v}"));
            assert!(rows.len() <= n.parse().unwrap());
            for s in rows {
                assert_eq!(s["evidence"]["confidence"], "static");
                if name == "constructor" {
                    assert_eq!(s["target_id"], "method:items.ts:constructor:2");
                }
                assert!(
                    got.insert((
                        s["evidence"]["file_path"].as_str().unwrap().to_owned(),
                        s["call_position"].as_str().unwrap().to_owned()
                    )),
                    "{s}"
                );
            }
            cursor = v[section][key].as_str().map(str::to_string);
            if i == 0 {
                for f in ["items.ts", "z.ts", "a.spec.ts"] {
                    assert!(got.iter().any(|(p, _)| p == f), "{name} {got:?}");
                }
                assert!(cursor.is_some(), "{v}");
            } else if section == "review" {
                assert!(v.get("affected").is_none());
            }
            if cursor.is_none() {
                break;
            }
        }
        assert!(cursor.is_none());
        assert_eq!(got.len(), 10, "{got:?}");
        assert_eq!(got.iter().filter(|(f, _)| f == "a.spec.ts").count(), 5);
    }
}

#[test]
fn file_cursor_can_start_at_zero_and_does_not_survive_partial_sources() {
    let a = Fixture::new();
    let file = a.root.path().join("a.py");
    let src = "def hit(): pass\ndef caller(): hit(); hit(); hit(); hit()\nhit()\nhit()\n";
    fs::write(&file, src).unwrap();
    let seed = a.json(&["impact", "hit", "--limit", "1"]);
    let cursor = seed["review"]["file_cursor"].as_str().unwrap();
    let next = a.json(&["impact", "hit", "--cursor", cursor]);
    assert_eq!(next["review"]["truncated"], false);
    let rows = next["review"]["sites"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["call_position"], "3:0");
    assert_eq!(rows[1]["call_position"], "4:0");
    fs::write(a.root.path().join("bad.py"), [0xff]).unwrap();
    let partial = a.json(&["impact", "hit", "--limit", "1"]);
    assert_eq!(partial["freshness"]["status"], "partial");
    assert!(partial["review"].get("file_cursor").is_none());
    assert_eq!(
        a.json(&["impact", "hit", "--cursor", cursor])["status"],
        "stale_cursor"
    );
}

#[test]
fn file_pages_preserve_same_line_occurrences_after_non_prefix_selection() {
    let a = Fixture::new();
    let port = "export default class Port {\n put(){}\n}\n";
    let caller = "import Port from './port';\nfunction first(){const p=new Port();p.put()}\n";
    let client="import Port from './port';\ntest('go',()=>{ const a=new Port(); a.put(); a.put(); a.put();\n a.put();\n a.put();\n a.put(); })\n";
    for (file, contents) in [("port.ts", port), ("main.ts", caller), ("test.ts", client)] {
        fs::write(a.root.path().join(file), contents).unwrap();
    }
    let one = a.json(&["impact", "put", "--limit", "2"]);
    let sites = one["review"]["sites"]
        .as_array()
        .unwrap_or_else(|| panic!("{one}"));
    assert_eq!(sites.len(), 2, "{one}");
    // Demand mixed same-line and later-line calls on this page if the
    // first probe was too narrow to include both.
    let seed = a.json(&["impact", "put", "--limit", "3"]);
    let first = seed["review"]["sites"].as_array().unwrap();
    assert!(
        first.iter().any(|s| s["evidence"]["start_line"] == 3),
        "{seed}"
    );
    let mut got = first.clone();
    let mut token = seed["review"]["file_cursor"].as_str().map(str::to_owned);
    for _ in 0..6 {
        let Some(c) = token.take() else { break };
        let v = a.json(&["impact", "put", "--limit", "1", "--cursor", &c]);
        assert_eq!(v["status"], "ok", "{v}");
        got.extend(v["review"]["sites"].as_array().unwrap().iter().cloned());
        token = v["review"]["file_cursor"].as_str().map(str::to_owned);
    }
    assert!(token.is_none());
    assert_eq!(got.len(), 6, "{got:?}");
    let mut all = got
        .iter()
        .map(|s| s["call_position"].as_str().unwrap())
        .collect::<Vec<_>>();
    all.sort();
    all.dedup();
    assert_eq!(all.len(), 6);
    assert!(got.iter().all(|x| x["evidence"]["confidence"] == "static"
        && x["evidence"]["file_path"] == "test.ts"
        && x["test_context"]["title"] == "go"));
}
#[test]
fn a_full_static_file_page_keeps_the_conditional_continuation_separate() {
    let a = Fixture::new();
    let port = "export class Port {\n put(){}\n}\n";
    let client = "import {Port} from './port';\nfunction call(p:Port){p.put()}\n";
    let anon="import {Port} from './port';\ntest('go',()=>{const p=new Port();p.put()});\ntest('other',()=>{const p=new Port();p.put()});\n";
    for (file, contents) in [("port.ts", port), ("app.ts", client), ("test.ts", anon)] {
        fs::write(a.root.path().join(file), contents).unwrap();
    }
    let seed = a.json(&["impact", "put", "--limit", "1"]);
    for (field, confidence, file) in [
        ("file_cursor", "static", "test.ts"),
        ("next_cursor", "conditional", "app.ts"),
    ] {
        let token = seed["review"][field]
            .as_str()
            .unwrap_or_else(|| panic!("{field} is missing from {seed}"));
        let page = a.json(&["impact", "put", "--limit", "5", "--cursor", token]);
        assert!(page.get("affected").is_none());
        let rows = page["review"]["sites"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{page}");
        assert_eq!(rows[0]["evidence"]["confidence"], confidence);
        assert_eq!(rows[0]["evidence"]["file_path"], file);
    }
}

#[test]
fn name_context_groups_static_sites_across_files_without_selecting_a_method() {
    for (ext, symbol,src) in [
        ("go", "Dispatch", "package mail\ntype Item struct{}\nfunc (item Item) Dispatch() {}\nfunc (item Item) run() {item.Dispatch()}\n"),
        ("rs","dispatch","struct Item;\nimpl Item {\n fn dispatch(&self) {}\n fn run(&self) { self.dispatch(); }\n}"),
        ("ts","dispatch","export class Item {\n dispatch() {}\n run() { this.dispatch() }\n}"),
        ("py","dispatch","class Item:\n    def dispatch(self): pass\n    def run(self): self.dispatch()\n"),
    ] {
        let a = Fixture::new();
        for name in ["Left","Right"]{
            fs::write(a.root.path().join(format!("{}.{}",name.to_lowercase(),ext)),src.replace("Item",name)).unwrap();
        }
        let facts=a.json(&["impact",symbol]);
        assert_eq!(facts["status"],"ambiguous","{ext} {facts}");
        assert!(facts.get("direct_calls").is_none());
        let body=a.json(&["impact",symbol,"--detail","context"]);
        assert_eq!(body["matches"],facts["matches"]);
        assert_eq!(body["status"],"ambiguous","{ext} {body}");
        for key in ["affected","tests","definition","conditional_calls"]{
            assert!(body.get(key).is_none(),"{key} {body}");
        }
        let rows=body["direct_calls"]["sites"].as_array().unwrap_or_else(||panic!("{ext} {body}"));
        assert_eq!(rows.len(),2,"{ext} {body}");
        for path in ["left","right"] {
            let file = format!("{path}.{ext}");
            let item=rows.iter().find(|x| x["evidence"]["file_path"]==file).unwrap();
            assert_eq!(item["evidence"]["confidence"],"static");
            assert!(body["matches"].as_array().unwrap().iter().any(|m| m["evidence"]["file_path"]==file && m["id"]==item["target_id"]),"{ext} {body}");
        }
        if matches!(ext,"go"|"rs") {
            let first=a.json(&["impact",symbol,"--detail","context","--limit","1"]);
            let cursor=first["direct_calls"]["next_cursor"].as_str().unwrap_or_else(||panic!("{first}"));
            let last=a.json(&["impact",symbol,"--detail","context","--cursor",cursor]);
            assert_eq!(last["direct_calls"]["sites"][0], rows[1],"{ext} {last}");
            let plain=a.json(&["impact",symbol,"--cursor",cursor]);
            assert_eq!(plain["status"],"stale_cursor");
        }
    }
}

// Same token, callback, and unresolved sites are distinct. A function
// type cannot itself contain any call; two method bodies require an ID.
#[test]
fn checked_go_callees_retain_exact_static_sites_and_unverified_counts() {
    let f = Fixture::new();
    let source = r#"package demo
type Visit func()
type Box struct{}
type Other struct{}
type Target interface { Send() }
func (b Box) Visit(other Other, u Target) {
    _="🐟"; b.Send(); other.Send(); u.Send()
    _=func(){b.Send()}
    Nowhere()
    finish()
}
func finish(){}
"#;
    fs::write(f.root.path().join("demo.go"), source).unwrap();
    let definitions = f.root.path().join("send.go");
    fs::write(
        &definitions,
        "package demo\nfunc (b Box) Send(){}\nfunc (o Other) Send(){}\n",
    )
    .unwrap();
    let args = ["callees", "Visit", "--file", "demo.go", "--check-calls"];
    assert_eq!(f.json(&args[..4])["status"], "ambiguous");
    let x = f.json(&args);
    assert_eq!(x["status"], "ok", "{x}");
    assert_eq!(x["definition"]["id"], "method:demo.go:Visit:6");
    assert_eq!(x["definition_checks"]["status"], "static_only");
    assert_eq!(x["definition_checks"]["checked"], 0);
    assert_eq!(x["excluded_scopes"], 1);
    assert_eq!(x["unverified"]["count"], 2, "{x}");
    assert_eq!(x["unverified"]["sample"][0]["name"], "Send");
    assert_eq!(x["unverified"]["sample"][1]["name"], "Nowhere");
    assert_eq!(x["verified_count"], 3);
    assert_eq!(x["callees"][0]["to"]["id"], "method:send.go:Send:2");
    assert_eq!(x["callees"][1]["to"]["id"], "method:send.go:Send:3");
    assert_eq!(x["callees"][2]["to"]["id"], "function:demo.go:finish:12");
    for (i, pos) in source
        .lines()
        .nth(6)
        .unwrap()
        .match_indices("Send")
        .take(2)
        .enumerate()
    {
        let site = &x["callees"][i];
        let line = source.lines().nth(6).unwrap();
        assert_eq!(
            site["call_position"],
            format!("7:{}", line[..pos.0].encode_utf16().count())
        );
        assert_eq!(site["evidence"]["confidence"], "static");
        assert_eq!(site["call_source"], line);
        assert!(site["receiver_binding"].is_string());
        assert!(site["to"]["evidence"]["source_hash"].is_string());
    }
    let clipped = f.json(&[args.as_slice(), &["--limit", "1"]].concat());
    assert_eq!(clipped["verified_count"], 3);
    assert_eq!(clipped["callees"].as_array().unwrap().len(), 1);
    assert_eq!(clipped["truncated"], true);
    assert_eq!(
        f.json(&["callees", "Send", "--check-calls", "--file", "send.go"])["status"],
        "ambiguous"
    );
    let md = f.run(&args, false);
    let md = String::from_utf8(md.stdout).unwrap();
    for key in [
        "static_only",
        "method:send.go:Send:2",
        "other.Send()",
        "unverified",
        "Nowhere",
    ] {
        assert!(md.contains(key), "{md}");
    }
    fs::write(&definitions, "package demo\nfunc (o Other) Send(){}\n").unwrap();
    let y = f.json(&args);
    assert_eq!(y["verified_count"], 2, "{y}");
    assert_eq!(y["unverified"]["count"], 3);
    assert_eq!(y["callees"][0]["to"]["id"], "method:send.go:Send:2");
    assert_eq!(
        y["callees"][0]["call_position"],
        x["callees"][1]["call_position"]
    );
    fs::write(f.root.path().join("broken.go"), [0xff]).unwrap();
    let partial = f.json(&args);
    assert_eq!(partial["status"], "partial_index", "{partial}");
    assert!(partial.get("callees").is_none());
    fs::write(f.root.path().join("broken.go"), "package demo\n").unwrap();
    fs::write(
        f.root.path().join("demo.go"),
        source.replace(
            "func finish(){}",
            "func finish(){}\nfunc (o Other)Visit(){}",
        ),
    )
    .unwrap();
    assert_eq!(f.json(&args)["status"], "ambiguous");
    assert_eq!(
        f.json(&[args.as_slice(), &["--line", "6"]].concat())["verified_count"],
        2
    );
}

#[test]
fn go_checked_endpoint_names_a_function_even_when_a_type_shares_the_name() {
    let f = Fixture::new();
    let source="package example\ntype Item struct{}\ntype Entry struct{}\nfunc (Item) Send(){}\nfunc (x Item) Entry(){x.Send()}\n";
    let path = f.root.path().join("model.go");
    fs::write(&path, source).unwrap();
    let cmd = ["callees", "Entry", "--file", "model.go", "--check-calls"];
    assert_eq!(f.json(&cmd[..4])["status"], "ambiguous");
    let page = f.json(&cmd);
    assert_eq!(
        page["definition"]["id"], "method:model.go:Entry:5",
        "{page}"
    );
    assert_eq!(page["callees"][0]["to"]["id"], "method:model.go:Send:4");
    assert_eq!(
        f.json(&[cmd.as_slice(), &["--line", "3"]].concat())["status"],
        "unsupported"
    );
    fs::write(&path, format!("{source}func (x Entry) Entry(){{}}\n")).unwrap();
    assert_eq!(f.json(&cmd)["status"], "ambiguous");
}

#[test]
fn go_checked_callees_require_a_single_body_even_beside_an_interface() {
    let f = Fixture::new();
    let source = "package example\ntype Prepared interface{Process()}\ntype Job struct{}\nfunc (j Job) Process(){}\nfunc (j Job) Prepared(){ j.Process() }\n";
    let path = f.root.path().join("model.go");
    fs::write(&path, source).unwrap();
    let cmd = ["callees", "Prepared", "--file", "model.go", "--check-calls"];
    assert_eq!(f.json(&cmd[..4])["status"], "ambiguous");
    let page = f.json(&cmd);
    assert_eq!(
        page["definition"]["id"], "method:model.go:Prepared:5",
        "{page}"
    );
    assert_eq!(page["callees"][0]["to"]["id"], "method:model.go:Process:4");
    for args in [
        &["callees", "interface:model.go:Prepared:2", "--check-calls"][..],
        &[cmd.as_slice(), &["--line", "2"]].concat(),
    ] {
        assert_eq!(f.json(args)["status"], "unsupported");
    }
    fs::write(
        &path,
        format!("{source}type Other struct{{}}\nfunc (Other) Prepared(){{}}\n"),
    )
    .unwrap();
    assert_eq!(f.json(&cmd)["status"], "ambiguous");
}
