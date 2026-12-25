use codefacts::{lsp::LspMode, service::CodeFacts};
use std::fs;
use tempfile::tempdir;

#[test]
fn bare_same_line_calls_report_each_token_in_utf16() {
    for ext in ["js", "mjs", "cjs", "jsx", "ts", "tsx"] {
        let root = tempdir().unwrap();
        let db = tempdir().unwrap();
        let name = format!("app.{ext}");
        let row = "function run(){ '🦢'; consume(); consume(); register(()=>consume()) }";
        fs::write(
            root.path().join(&name),
            format!("function consume(){{}}\n{row}\n"),
        )
        .unwrap();
        let cf = CodeFacts::open_with_lsp(root.path(), db.path().join("db"), LspMode::Off).unwrap();
        let z = cf.expand("run", Some(&name), Some(40)).unwrap();
        let calls: Vec<_> = z["callees"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["to"]["name"] == "consume")
            .collect();
        assert_eq!(calls.len(), 3, "{ext} {z}");
        for ((i, _), c) in row.match_indices("consume").zip(&calls) {
            assert_eq!(
                c["call_position"],
                format!("2:{}", row[..i].encode_utf16().count()),
                "{ext} {c}"
            );
            assert_eq!(c["evidence"]["confidence"], "static");
        }
        assert_eq!(calls[2]["call_scope"], "script_callback");
        let p = cf.path("run", "consume", None).unwrap();
        assert_eq!(
            p["relationships"][0]["call_position"],
            calls[0]["call_position"]
        );
        assert!(p["relationships"][0].get("call_scope").is_none());
    }
}

#[test]
fn a_parameter_only_shadows_its_own_token_within_a_line() {
    let root = tempdir().unwrap();
    let db = tempdir().unwrap();
    let file = "app.js";
    fs::write(
        root.path().join(file),
        "function send(){}\nfunction run(){send(); use((send)=>send())}\n",
    )
    .unwrap();
    let cf = CodeFacts::open_with_lsp(root.path(), db.path().join("db"), LspMode::Off).unwrap();
    let p = cf.path("run", "send", None).unwrap();
    assert_eq!(p["status"], "ok", "{p}");
    assert_eq!(p["relationships"][0]["call_position"], "2:15");
    let z = cf.expand("run", None, Some(40)).unwrap();
    assert_eq!(
        z["callees"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["to"]["name"] == "send")
            .count(),
        1
    );
}

fn bound(cf: &CodeFacts) -> Vec<String> {
    let z = cf.expand("run", None, Some(40)).unwrap();
    z["callees"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["to"]["name"] == "pick" && c["evidence"]["confidence"] == "static")
        .map(|c| c["to"]["id"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn an_unimported_export_never_becomes_a_static_edge() {
    let root = tempdir().unwrap();
    let db = tempdir().unwrap();
    let path = root.path().join("app.ts");
    let target = root.path().join("lib.ts");
    fs::write(&path, "export function run(){return pick()}").unwrap();
    let cf = CodeFacts::open_with_lsp(root.path(), db.path().join("db"), LspMode::Off).unwrap();
    assert!(bound(&cf).is_empty());
    fs::write(&target, "export function pick(){}").unwrap();
    let z = cf.expand("run", None, Some(10)).unwrap();
    let c = &z["callees"][0];
    assert_eq!(c["resolution"], "unresolved_import", "{z}");
    assert_eq!(c["evidence"]["confidence"], "heuristic");
    assert_eq!(
        cf.path("run", "pick", None).unwrap()["status"],
        "no_static_path"
    );
    fs::remove_file(&target).unwrap();
    assert_eq!(
        cf.expand("run", None, None).unwrap()["callees"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}
#[test]
fn writes_and_shadowing_invalidate_the_correct_uses() {
    for ext in ["js", "ts"] {
        let root = tempdir().unwrap();
        let db = tempdir().unwrap();
        let path = root.path().join(format!("app.{ext}"));
        let cf = CodeFacts::open_with_lsp(root.path(), db.path().join("db"), LspMode::Off).unwrap();
        for (arg, body, expected) in [
            ("", "pick()", 1),
            ("pick", "pick()", 0),
            ("{pick}", "pick()", 0),
            ("", "const pick=replacement;pick()", 0),
            ("", "if(c){const pick=replacement;pick()}pick()", 1),
            ("", "pick=replacement;pick()", 0),
            ("", "[pick]=others;pick()", 0),
            ("", "({pick}=others);pick()", 0),
            ("", "try{}catch(pick){pick()}", 0),
            ("", "eval('pick=other');pick()", 0),
            ("", "with(obj){pick()}", 0),
            ("", "pick(); use((pick)=>pick())", 1),
            ("", "pick();pick()", 2),
        ] {
            fs::write(
                &path,
                format!("function pick(){{}}\nfunction run({arg}){{{body}}}"),
            )
            .unwrap();
            let hits = bound(&cf);
            assert_eq!(hits.len(), expected, "{ext} {arg} {body} {hits:?}");
        }
    }
}
#[test]
fn check_default_and_named_bindings_separately_on_rebind() {
    for (import, good, bad) in [
        (
            "import pick from './lib.js'",
            "export default function pick(){}",
            "export function pick(){}",
        ),
        (
            "import pick from './lib.js'",
            "function pick(){};export default pick",
            "function pick(){};export default other",
        ),
        (
            "const pick=require('./lib')",
            "function pick(){};module.exports=pick",
            "function pick(){};module.exports={pick}",
        ),
        (
            "const {pick}=require('./lib')",
            "function pick(){};module.exports={pick}",
            "function pick(){};module.exports=pick",
        ),
        (
            "import {pick} from './lib.js'",
            "export function pick(){}",
            "export default function pick(){}",
        ),
    ] {
        let root = tempdir().unwrap();
        let db = tempdir().unwrap();
        let dep = root.path().join("lib.js");
        let app = root.path().join("app.js");
        fs::write(&app, format!("{import};function run(){{pick()}}")).unwrap();
        fs::write(root.path().join("wrong.js"), "export function pick(){}").unwrap();
        let cf = CodeFacts::open_with_lsp(root.path(), db.path().join("db"), LspMode::Off).unwrap();
        for (src, n) in [(good, 1), (bad, 0), (good, 1)] {
            fs::write(&dep, src).unwrap();
            let hits = bound(&cf);
            assert_eq!(hits.len(), n, "{import} {src} {hits:?}");
            assert!(hits.iter().all(|h| h == "function:lib.js:pick:1"));
        }
        if import.contains("require") {
            fs::write(
                &app,
                format!("function require(){{}};{import};function run(){{pick()}}"),
            )
            .unwrap();
            assert!(bound(&cf).is_empty());
        }
    }
}
#[test]
fn a_barrel_needs_the_actual_named_target_even_after_a_rewrite() {
    let root = tempdir().unwrap();
    let db = tempdir().unwrap();
    fs::write(root.path().join("lib.ts"), "export function pick(){}").unwrap();
    fs::write(
        root.path().join("app.ts"),
        "import {pick} from './index';function run(){pick()}",
    )
    .unwrap();
    let path = root.path().join("index.ts");
    let cf = CodeFacts::open_with_lsp(root.path(), db.path().join("db"), LspMode::Off).unwrap();
    for (stem, count) in [("lib", 1), ("bad", 0), ("lib", 1)] {
        fs::write(&path, format!("export {{pick}} from './{stem}'")).unwrap();
        let m = fs::metadata(&path).unwrap().modified().unwrap();
        let z = bound(&cf);
        assert_eq!(z.len(), count, "{stem} {z:?}");
        // A same-length edit is also detected at a preserved mtime.
        fs::write(&path, "export {pick} from './bad'").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(m)
            .unwrap();
        assert!(bound(&cf).is_empty());
    }
}

#[test]
fn nested_or_ambiguous_star_exports_cannot_pick_a_global() {
    for ext in ["js", "ts"] {
        let root = tempdir().unwrap();
        let db = tempdir().unwrap();
        let file = |name: &str| root.path().join(format!("{name}.{ext}"));
        let suffix = if ext == "ts" { "" } else { ".js" };
        fs::write(file("impl"), "export function pick(){}").unwrap();
        fs::write(
            file("app"),
            format!("import {{pick}} from './mod{suffix}'; function run(){{pick()}}"),
        )
        .unwrap();
        fs::write(
            file("mod"),
            format!("export * from './impl{suffix}';export * from './also{suffix}'"),
        )
        .unwrap();
        let cf = CodeFacts::open_with_lsp(root.path(), db.path().join("db"), LspMode::Off).unwrap();
        for (other, yes) in [
            ("export const other=1", true),
            ("export const pick=1", false),
            ("export * from './unknown'", false),
            ("export function pick(){}", false),
            ("export function other(){}", true),
        ] {
            fs::write(file("also"), other).unwrap();
            assert_eq!(!bound(&cf).is_empty(), yes, "{ext} {other}");
        }
        fs::remove_file(file("also")).unwrap();
        assert!(bound(&cf).is_empty());
    }
}

#[test]
fn directory_exports_require_a_unique_stem() {
    let root = tempdir().unwrap();
    let db = tempdir().unwrap();
    let file = |name: &str| root.path().join(name);
    fs::create_dir(file("lib")).unwrap();
    fs::write(file("lib/index.ts"), "export function pick(){}").unwrap();
    fs::write(
        file("app.ts"),
        "import {pick} from './lib'; function run(){pick()}",
    )
    .unwrap();
    let cf = CodeFacts::open_with_lsp(root.path(), db.path().join("db"), LspMode::Off).unwrap();
    assert_eq!(bound(&cf), ["function:lib/index.ts:pick:1"]);
    fs::write(file("lib.ts"), "export const pick=1").unwrap();
    assert!(bound(&cf).is_empty());
    fs::remove_file(file("lib.ts")).unwrap();
    assert_eq!(bound(&cf), ["function:lib/index.ts:pick:1"]);
}

#[test]
fn a_parameter_assignment_blocks_only_the_nested_call() {
    let root = tempdir().unwrap();
    let db = tempdir().unwrap();
    let src = root.path().join("entry.ts");
    let cf = CodeFacts::open_with_lsp(root.path(), db.path().join("db"), LspMode::Off).unwrap();
    for body in [
        "function f({pick}){pick=other;pick()}",
        "(pick)=>{pick=other;pick()}",
        "function f(){{let pick;pick=other;pick()}}",
    ] {
        fs::write(
            &src,
            format!("function pick(){{}}\nfunction run(){{pick(); {body}}}"),
        )
        .unwrap();
        let z = bound(&cf);
        assert_eq!(z, ["function:entry.ts:pick:1"], "{body}");
        fs::write(
            &src,
            format!("function pick(){{}}\nfunction run(){{pick=other;pick(); {body}}}"),
        )
        .unwrap();
        assert!(bound(&cf).is_empty());
    }
}
#[test]
fn an_export_list_proves_a_value_but_not_an_alias_or_type() {
    let root = tempdir().unwrap();
    let db = tempdir().unwrap();
    let src = root.path().join("lib.ts");
    fs::write(
        root.path().join("consumer.ts"),
        "import { pick } from './lib';function run<pick extends number>(){pick()}",
    )
    .unwrap();
    let cf = CodeFacts::open_with_lsp(root.path(), db.path().join("db"), LspMode::Off).unwrap();
    for (export, n) in [
        ("export {pick}", 1),
        ("export type {pick}", 0),
        ("export {type pick}", 0),
        ("export {other as pick}", 0),
        ("export {pick} from './wrong'", 0),
        ("pick=other;export {pick}", 0),
        ("export {pick}", 1),
    ] {
        fs::write(&src, format!("function pick(){{}};{export}")).unwrap();
        assert_eq!(bound(&cf).len(), n, "{export}");
    }
}
#[test]
fn importing_a_mutable_commonjs_slot_requires_no_external_write() {
    let root = tempdir().unwrap();
    let db = tempdir().unwrap();
    let put = |file, src: &str| fs::write(root.path().join(file), src).unwrap();
    put("lib.js", "function pick(){}; module.exports={pick}");
    put(
        "app.js",
        "const {pick}=require('./lib');function run(){pick()}",
    );
    let cf = CodeFacts::open_with_lsp(root.path(), db.path().join("db"), LspMode::Off).unwrap();
    for (edit, n) in [
        ("", 1),
        ("require('./lib').pick=other", 0),
        ("const x=require('./lib'); x.pick=other;", 0),
        ("const {pick}=require('./lib')", 1),
        ("const x=require(dynamic)", 0),
        ("", 1),
    ] {
        put("third.js", edit);
        assert_eq!(bound(&cf).len(), n, "{edit}");
    }
}

#[test]
fn a_destructured_candidate_cannot_claim_an_outline_or_survive_export_change() {
    let root = tempdir().unwrap();
    let db = tempdir().unwrap();
    let file = |name: &str| root.path().join(name);
    fs::write(file("lib.js"), "function pick(){}; module.exports={pick}").unwrap();
    fs::write(
        file("app.js"),
        "const {pick}=require('./lib');function run(){pick()}",
    )
    .unwrap();
    let cf = CodeFacts::open_with_lsp(root.path(), db.path().join("db"), LspMode::Off).unwrap();
    let text = || {
        cf.explore(codefacts::service::ExploreOptions {
            query: Some("How does run reach pick?"),
            ..Default::default()
        })
        .unwrap()
    };
    let first = text();
    assert!(first.contains("Static call path"), "{first}");
    fs::write(file("third.js"), "const api=require('./lib')").unwrap();
    let check = text();
    assert!(
        check.contains("? check import in run") && !check.contains("Static call path"),
        "{check}"
    );
    assert!(bound(&cf).is_empty());
    assert_eq!(
        cf.path("run", "pick", None).unwrap()["status"],
        "no_static_path"
    );
    fs::write(
        file("lib.js"),
        "function pick(){}; module.exports={pick:other}",
    )
    .unwrap();
    let reject = text();
    assert!(
        !reject.contains("? check import in run") && !reject.contains("Static call path"),
        "{reject}"
    );
    fs::write(file("lib.js"), "function pick(){}; module.exports={pick}").unwrap();
    assert!(text().contains("? check import in run"));
    fs::remove_file(file("third.js")).unwrap();
    assert!(text().contains("Static call path"));
}

#[test]
fn generic_interface_overloads_only_clear_unrelated_barrel_siblings() {
    let root = tempdir().unwrap();
    let db = tempdir().unwrap();
    let file = |name: &str| root.path().join(name);
    fs::write(file("impl.ts"), "export function pick(){}").unwrap();
    fs::write(
        file("app.ts"),
        "import {pick} from './mod'; function run(){pick()}",
    )
    .unwrap();
    fs::write(
        file("mod.ts"),
        "export * from './impl';export * from './also'",
    )
    .unwrap();
    let cf = CodeFacts::open_with_lsp(root.path(), db.path().join("db"), LspMode::Off).unwrap();
    let sigs = r#"export interface Example {
    <T>(v: T): T
    /** 调用 */
    <T, U>(v: T, u: U): U
    <V>(): V
}
"#;
    let path = file("also.ts");
    let check = |valid| {
        let fresh = tempdir().unwrap();
        let cold =
            CodeFacts::open_with_lsp(root.path(), fresh.path().join("db"), LspMode::Off).unwrap();
        let rows = bound(&cf);
        assert_eq!(rows, bound(&cold));
        assert_eq!(!rows.is_empty(), valid, "{rows:?}");
    };
    for (tail, yes) in [
        ("", true),
        ("export {other as pick}", false),
        ("export type pick = number", false),
        ("export const pick=1", false),
        ("export * from './missing'", false),
        ("const broken = ;", false),
        ("/*\n    <T>()\n*/", false),
        ("const literal = `\n   <T>\n`", false),
        ("const value =\n    <T>(x:T) => x", false),
        ("export {", false),
        ("export const okay=1", true),
    ] {
        fs::write(&path, format!("{sigs}{tail}")).unwrap();
        check(yes);
    }
    let m = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, format!("{sigs}export const pick=1")).unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(m)
        .unwrap();
    check(false);
    fs::write(&path, sigs.replace("    ", "\t").replace('\n', "\r\n")).unwrap();
    check(true);
    fs::write(file("also.tsx"), "export const pick=1").unwrap();
    check(false);
    fs::remove_file(&path).unwrap();
    check(false);
}
