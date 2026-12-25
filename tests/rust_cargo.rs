use codefacts::{
    lsp::LspMode,
    service::{CodeFacts, ImpactOptions},
};
use serde_json::Value;
use std::fs;
use tempfile::{tempdir, TempDir};

struct Repo {
    root: TempDir,
    _db: TempDir,
    facts: CodeFacts,
}
impl Repo {
    fn new() -> Self {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        for dir in ["src", "tests", "examples", "benches"] {
            fs::create_dir(root.path().join(dir)).unwrap()
        }
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
        let out = Self {
            root,
            _db: state,
            facts,
        };
        out.write(
            "Cargo.toml",
            "[package]\nname=\"demo-library\"\nversion=\"0.1.0\"\nedition=\"2021\"\n",
        );
        out.write(
            "src/lib.rs",
            "pub struct Client;\nimpl Client {\n    pub fn start() {}\n}\n",
        );
        out
    }
    fn write(&self, path: &str, text: &str) {
        fs::write(self.root.path().join(path), text).unwrap()
    }
    fn impact(&self) -> Value {
        self.facts
            .impact(ImpactOptions {
                symbol: "start",
                file_path: Some("src/lib.rs"),
                max_depth: Some(1),
                limit: Some(20),
            })
            .unwrap()
    }
}
#[test]
fn qualified_cargo_paths_follow_current_target_and_library_name() {
    let r = Repo::new();
    r.write(
        "tests/check.rs",
        "#[test]\nfn exercise(){ demo_library::Client::start(); }\n",
    );
    r.write(
        "examples/send.rs",
        "fn main(){demo_library::Client::start()}\n",
    );
    r.write("benches/bench.rs", "fn run(){other::Client::start()}\n");
    let good = r.impact();
    let rows = good["affected"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{good}");
    assert!(rows.iter().any(|r| r["symbol"]["name"] == "exercise"));
    r.write(
        "Cargo.toml",
        "[package]\nname='demo-library'\nedition='2021'\n[lib]\nname='alias'\n",
    );
    let changed = r.impact();
    assert_eq!(
        changed["affected"].as_array().unwrap().len(),
        0,
        "{changed}"
    );
    r.write(
        "tests/check.rs",
        "#[test]\nfn exercise(){ alias::Client::start(); }\n",
    );
    let active = r.impact();
    assert_eq!(active["affected"].as_array().unwrap().len(), 1, "{active}");
}
#[test]
fn cfg_is_review_only_and_top_level_shadow_cannot_bind() {
    let r = Repo::new();
    r.write("src/lib.rs","pub struct Client;\nimpl Client {\n   #[cfg(feature=\"sender\")]\n   pub fn start() {}\n}\n");
    r.write(
        "tests/check.rs",
        "#[test]\nfn exercise(){ demo_library::Client::start(); }\n",
    );
    let review = r.impact();
    assert_eq!(
        review["review"]["sites"][0]["match_kind"], "rust_cargo_path",
        "{review}"
    );
    assert_eq!(
        review["review"]["sites"][0]["evidence"]["confidence"],
        "conditional"
    );
    assert_eq!(review["affected"], serde_json::json!([]));
    assert_eq!(review["tests"], serde_json::json!([]));
    for decl in [
        "mod demo_library {}",
        "use sibling as demo_library;",
        "use sibling::demo_library;",
        "extern crate other as demo_library;",
    ] {
        r.write(
            "tests/check.rs",
            &format!("{decl}\nfn exercise(){{ demo_library::Client::start(); }}\n"),
        );
        let out = r.impact();
        assert_eq!(out["affected"], serde_json::json!([]), "{decl} {out}");
        assert!(
            out["review"]["sites"].as_array().is_none_or(Vec::is_empty),
            "{decl} {out}"
        );
    }
}

impl Repo {
    fn callers(&self, expected: usize) {
        let out = self.impact();
        assert_eq!(out["affected"].as_array().unwrap().len(), expected, "{out}");
        let db = tempdir().unwrap();
        let cold =
            CodeFacts::open_with_lsp(self.root.path(), db.path().join("db"), LspMode::Off).unwrap();
        let fresh = cold
            .impact(ImpactOptions {
                symbol: "start",
                file_path: Some("src/lib.rs"),
                max_depth: Some(1),
                limit: Some(20),
            })
            .unwrap();
        assert_eq!(
            fresh["affected"], out["affected"],
            "fresh {fresh}, incremental {out}"
        );
    }
}

const MODULE: &str = "tests/support/mod.rs";
const PARENT: &str = "tests/one.rs";
const USE: &str = "use demo_library::{Client,Other};\npub fn check() {Client::start();}";

fn nested() -> Repo {
    let r = Repo::new();
    fs::create_dir(r.root.path().join("tests/support")).unwrap();
    r.write(
        "src/lib.rs",
        "pub struct Client; pub struct Other;\nimpl Client {pub fn start() {}}",
    );
    r.write(MODULE, USE);
    r
}

#[test]
fn grouped_import_needs_a_live_test_root_and_a_unique_module_path() {
    let r = nested();
    r.callers(0);
    for bad in [
        "#[path=\"else.rs\"]\nmod support;",
        "#[cfg(test)] // note\nmod support;",
        "#![cfg(feature=\"f\")]\nmod support;",
        "mod support {}",
        "mod support; mod support;",
        "mod inline {mod support;}",
        "mod suppor",
        "mod another;",
        "include!(\"x.rs\"); mod support;",
    ] {
        r.write(PARENT, bad);
        r.callers(0);
    }
    r.write(
        PARENT,
        "#![allow(unused)]\nmod support;\nuse crate::support::*;",
    );
    r.callers(1);
    for path in [
        "tests/support.rs",
        "tests/support/main.rs",
        "tests/support/Cargo.toml",
        "tests/Cargo.toml",
    ] {
        r.write(path, "");
        r.callers(0);
        fs::remove_file(r.root.path().join(path)).unwrap();
        r.callers(1);
    }
    r.write("tests/two.rs", "mod support;");
    r.callers(1);
    fs::remove_file(r.root.path().join(PARENT)).unwrap();
    r.callers(1);
    let path = r.root.path().join("tests/two.rs");
    let m = fs::metadata(&path).unwrap().modified().unwrap();
    r.write("tests/two.rs", "mod another;");
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(m)
        .unwrap();
    r.callers(0);
    r.write("tests/two.rs", "mod support;");
    r.callers(1);
    fs::remove_file(path).unwrap();
    r.callers(0);
}

#[test]
fn a_group_is_not_a_path_or_a_spelling_hint() {
    let r = nested();
    r.write(PARENT, "mod support;");
    for decl in [
        "use another::{Client,Other};",
        "#![cfg(feature=\"f\")] use demo_library::{Client,Other};",
        "use demo_library::{Client, Other}; include!(\"items.rs\");",
        "use demo_library::{Other as Client};",
        "use demo_library::{self, Client};",
        "use demo_library::{module::{Client}};",
        "use demo_library::{Client, *};",
        "use demo_library::{Client, Client};",
        "use demo_library::{Client, Other as O};",
        "use demo_library::{Client, Other}; use a::Client;",
        "use demo_library::{Client, Other}; mod demo_library {}",
        "use demo_library::{Client, Other}; use other as demo_library;",
        "use demo_library::{Client, Other}; extern crate other as demo_library;",
        "use demo_library::{Client, Other}; extern crate other as Client;",
        "use demo_library::{Client, Other}; struct Client;",
        "use demo_library::{Client, Other}; use foreign::*;",
        "#[cfg(test)] use demo_library::{Client, Other};",
        "mod demo_library {} use demo_library::Client;",
    ] {
        r.write(
            MODULE,
            &format!("{decl}\npub fn check() {{Client::start();}}"),
        );
        r.callers(0);
    }
    r.write(
        MODULE,
        "use demo_library::{Other, Client,}; fn check<Client>() {Client::start();}",
    );
    r.callers(0);
    r.write(
        MODULE,
        "use demo_library::{Other, Client,}; fn check() {Client::start();}",
    );
    r.callers(1);
    r.write(
        MODULE,
        "use demo_library::Client; fn check() {Client::start();}",
    );
    r.callers(1);
    r.write(MODULE, "fn check() {demo_library::Client::start();}");
    r.callers(1);
}

#[test]
fn support_module_proofs_follow_manifest_and_root_changes() {
    let r = nested();
    let good = "[package]\nname='demo-library'\nedition='2021'\n";
    r.write(PARENT, "mod support;");
    for bad in [
        "",
        "autotests=false",
        "[[bin]]\nname='other'\npath='tests/support/mod.rs'",
        "[[test]]\nname='x'\npath='tests/support/mod.rs'",
        "[lib]\nname='renamed'",
    ] {
        r.write(
            "Cargo.toml",
            if bad.is_empty() {
                String::new()
            } else {
                format!("{good}{bad}")
            }
            .as_str(),
        );
        r.callers(0);
        r.write("Cargo.toml", good);
        r.callers(1);
    }
    r.write("Cargo.toml", &good.replace("2021", "2015"));
    r.callers(0);
    r.write("Cargo.toml", good);
    let src = r.root.path().join("src/lib.rs");
    let code = fs::read_to_string(&src).unwrap();
    fs::remove_file(&src).unwrap();
    assert_eq!(r.impact()["status"], "not_found");
    r.write(PARENT, "mod another;");
    assert_eq!(r.impact()["status"], "not_found");
    r.write("src/lib.rs", &code);
    r.callers(0);
    r.write(PARENT, "mod support;");
    r.callers(1);
    r.write("src/lib.rs", &code.replace("impl Client", "impl Other"));
    r.callers(0);
    // A retained caller from an incomplete generation cannot supply proof.
    r.write("src/lib.rs", &code);
    r.callers(1);
    fs::write(r.root.path().join(PARENT), [0xff]).unwrap();
    let partial = r.impact();
    assert_eq!(partial["freshness"]["status"], "partial", "{partial}");
    assert_eq!(partial["affected"], serde_json::json!([]), "{partial}");
    r.write(PARENT, "mod support;");
    r.callers(1);
}
