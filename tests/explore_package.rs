use codefacts::lsp::LspMode;
use codefacts::service::CodeFacts;
use codefacts::ExploreOptions;
use sha2::{Digest, Sha256};
use std::fs;
use tempfile::{tempdir, TempDir};

fn open() -> (TempDir, TempDir, CodeFacts) {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let api =
        CodeFacts::open_with_lsp(root.path(), state.path().join("facts.sqlite"), LspMode::Off)
            .unwrap();
    (root, state, api)
}

fn map(f: &CodeFacts, scope: Option<&str>, budget: usize) -> String {
    let s = f
        .explore(ExploreOptions {
            path_prefix: scope,
            max_bytes: Some(budget),
            ..Default::default()
        })
        .unwrap();
    assert!(s.len() <= budget);
    s
}

fn summary(s: &str) -> &str {
    s.split_once("Package entry declarations:")
        .unwrap_or_else(|| panic!("missing package declarations: {s}"))
        .1
        .split_once("\nDirectories (")
        .map_or("", |s| s.0)
}

#[test]
fn show_exact_root_entries_separately_from_conventions_and_subpaths() {
    let (root, _state, f) = open();
    let write = |p: &str, v: &str| fs::write(root.path().join(p), v).unwrap();
    fs::create_dir(root.path().join("lib")).unwrap();
    let src =
        "#!/usr/bin/env node\n'use strict';\n/* comment */\n\nexport { parse } from './core.js';\n";
    write("lib/front.mjs", src);
    write("lib/tool.js", "// cli\nrun();\n");
    write("index.js", "export const decoy=true;\n");
    let manifest = r#"{
 "name":"project",
 "exports": {
   ".": {
     "types": "./lib/api.d.ts",
     "node": { "import":"./lib/front.mjs", "require": "./dist/cjs.js" },
     "default": ["./lib/front.mjs","./missing.js"]
   },
   "./sub": "./index.js"
 },
 "main": "./legacy",
 "module": "./dist/module.js",
 "bin": { "demo": "lib/tool.js" }
}"#;
    write("package.json", manifest);
    let out = map(&f, None, 24000);
    let entries = summary(&out);
    for wanted in [
        "package.json:6 /exports/./node/import = \"./lib/front.mjs\"",
        "/exports/./node/require = \"./dist/cjs.js\" [declaration only]",
        "/exports/./default/0",
        "/exports/./default/1",
        "/bin/demo = \"lib/tool.js\"",
        "/main = \"./legacy\" [declaration only]",
        "/module = \"./dist/module.js\" [declaration only]",
        "## lib/front.mjs:5-5",
        "5: export { parse } from './core.js';",
        "2: run();",
        "no runtime selection",
    ] {
        assert!(entries.contains(wanted), "{wanted}: {entries}");
    }
    assert!(entries.contains(&hex::encode(Sha256::digest(src.as_bytes()))));
    assert!(entries.contains(&hex::encode(Sha256::digest(manifest.as_bytes()))));
    assert!(entries.find("/node/import").unwrap() < entries.find("/default/0").unwrap());
    assert_eq!(entries.matches("## lib/front.mjs:").count(), 1);
    assert!(!entries.contains("api.d.ts") && !entries.contains("index.js"));
    assert!(out.contains("index.js [implementation]"));
    assert!(!map(&f, Some("lib"), 24000).contains("Package entry declarations:"));
    let read = f
        .explore(ExploreOptions {
            file_path: Some("package.json"),
            ..Default::default()
        })
        .unwrap();
    assert!(!read.contains("Package entry declarations:"));
}

#[test]
fn nested_package_is_local_and_manifest_is_read_again_without_source_edits() {
    let (root, _state, f) = open();
    let dir = root.path().join("nested");
    fs::create_dir(&dir).unwrap();
    fs::write(root.path().join("package.json"), r#"{"bin":"tool.js"}"#).unwrap();
    fs::write(root.path().join("tool.js"), "runOuter();").unwrap();
    fs::write(dir.join("tool.js"), "runInner();").unwrap();
    fs::write(dir.join("next.js"), "runLater();").unwrap();
    let pkg = dir.join("package.json");
    fs::write(&pkg, r#"{"exports":"./tool.js"}"#).unwrap();
    let s = map(&f, Some("nested/"), 24000);
    let t = summary(&s);
    assert!(t.contains("nested/package.json:1 /exports") && t.contains("## nested/tool.js:1-1"));
    assert!(!t.contains("runOuter") && !t.contains("runLater"));
    fs::write(&pkg, r#"{"exports":"./next.js"}"#).unwrap();
    let after = map(&f, Some("nested"), 24000);
    let t = summary(&after);
    assert!(t.contains("runLater") && !t.contains("runInner"));
    fs::write(dir.join("next.js"), "runAgain();").unwrap();
    let changed = map(&f, Some("nested"), 24000);
    assert!(summary(&changed).contains("runAgain"));
    let root_view = map(&f, None, 24000);
    assert!(summary(&root_view).contains("runOuter"));
    assert!(!summary(&root_view).contains("nested/"));
}

#[test]
fn malformed_duplicate_and_escape_targets_never_grant_access() {
    let (root, _state, f) = open();
    let dir = root.path().join("app");
    fs::create_dir(&dir).unwrap();
    fs::write(root.path().join("secret.js"), "doNotExpose();").unwrap();
    fs::write(dir.join("inside.js"), "inside();").unwrap();
    let pkg = dir.join("package.json");
    for bad in [
        r#"{"main":"inside.js","ma\u0069n":"other.js"}"#,
        r#"{"exports":{"node":"./inside.js","node":"./other.js"}}"#,
        r#"{"exports":{".":"./inside.js","node":"./other.js"}}"#,
        r#"{"main":"inside.js",}"#,
        r#"{"exports":{"./debug":"./inside.js"}}"#,
        r#"{"types":"inside.js","scripts":{"start":"node inside.js"}}"#,
    ] {
        fs::write(&pkg, bad).unwrap();
        let s = map(&f, Some("app"), 24000);
        assert!(!s.contains("Package entry declarations:"), "{s}");
    }
    for bad in [
        "../secret.js",
        "./../secret.js",
        "/secret.js",
        "./foo/../../secret.js",
        "..\\secret.js",
        "%2e%2e/secret.js",
        "node_modules/secret.js",
        "inside",
        "inside.js?x",
        "f\nfake.js",
        "./inside.js#fragment",
    ] {
        fs::write(
            &pkg,
            serde_json::json!({"main":bad,"bin":"missing.js"}).to_string(),
        )
        .unwrap();
        let s = map(&f, Some("app"), 24000);
        let t = summary(&s);
        assert!(!t.contains("## ") && !s.contains("doNotExpose"), "{s}");
        assert!(t.contains("/bin = \"missing.js\" [declaration only]"));
    }
}

#[test]
fn honor_small_budgets_and_do_not_amplify_a_manifest() {
    let (root, _state, f) = open();
    fs::write(root.path().join("app.js"), "start();\n").unwrap();
    let bin: serde_json::Map<_, _> = (0..110)
        .map(|i| {
            (
                format!("cli{i:03}"),
                serde_json::Value::String("./app.js".into()),
            )
        })
        .collect();
    fs::write(
        root.path().join("package.json"),
        serde_json::json!({"bin":bin}).to_string(),
    )
    .unwrap();
    for b in [2000, 2200, 6000, 12000, 24000, 32000] {
        let s = map(&f, None, b);
        if s.contains("Package entry declarations:") {
            let t = summary(&s);
            assert!(t.contains("omitted"), "{s}");
            assert!(t.matches(" /bin/").count() <= 12 && t.matches("## app.js:").count() <= 1);
            for line in t.lines().filter(|l| l.starts_with("package.json:")) {
                assert!(line.ends_with("]"), "{line}");
            }
        }
    }
}
