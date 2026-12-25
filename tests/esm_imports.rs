//! Module imports are file dependencies on specifically selected exports.
//! They must never be mistaken for evidence of calling a method.
use codefacts::{
    lsp::LspMode,
    service::{CodeFacts, ImpactOptions},
};
use std::fs;
use tempfile::tempdir;
fn files(f: &CodeFacts, target: &str) -> Vec<(String, String)> {
    let response = f
        .impact(ImpactOptions {
            symbol: target,
            file_path: None,
            max_depth: Some(1),
            limit: Some(50),
        })
        .unwrap();
    assert_eq!(response["status"], "ok", "{response}");
    let mut v: Vec<_> = response["affected"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["witness"]["kind"] == "imports")
        .map(|e| {
            assert_eq!(e["symbol"]["kind"], "file");
            assert_eq!(e["witness"]["evidence"]["confidence"], "static");
            (
                e["symbol"]["name"].as_str().unwrap().to_string(),
                e["witness"]["resolution"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
            )
        })
        .collect();
    v.sort();
    v
}

#[test]
fn named_imports_select_the_owner_instead_of_every_export_and_never_create_calls() {
    let d = tempdir().unwrap();
    let tmp = tempdir().unwrap();
    let root = d.path();
    let spec=[
    ("data.ts","export class A {\n run(){}\n}\nexport class B {\n run(){}\n}\nexport type Callback = (x:A)=>void;\nexport function read(){}"),
    ("same.ts","export class A {\n run(){}\n}"),
    ("direct.ts","import { A as Service, type Callback } from './data.js';"),
    ("types.ts","import type { A } from './data';"),
    ("other.ts","import {B} from './data'"),
    ("unrelated.ts","import type { Callback } from './data';"),
    ("wrong.ts","import { A } from './same'"),
    ("side.ts","import './data';"),
    ("none.ts","import {} from './data'"),
    ("bad.ts","import { run, Missing } from './data';"),
    ("mixed.ts","import {B} from './data'; import {A} from './data';"),
    ("outside.ts","import {A} from '../data';"),
    ("private.ts","export class Missing {}"),
 ];
    for (path, source) in spec {
        fs::write(root.join(path), source).unwrap();
    }
    let f = CodeFacts::open_with_lsp(root, tmp.path().join("db"), LspMode::Off).unwrap();
    let a = "method:data.ts:run:2";
    let b = "method:data.ts:run:5";
    let before = files(&f, a);
    assert_eq!(
        before.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(),
        ["direct.ts", "mixed.ts", "types.ts"]
    );
    assert_eq!(before[0].1, "es_imported_owner");
    assert_eq!(before[2].1, "es_type_imported_owner");
    assert_eq!(
        files(&f, b)
            .iter()
            .map(|x| x.0.as_str())
            .collect::<Vec<_>>(),
        ["mixed.ts", "other.ts"]
    );
    assert_eq!(
        files(&f, "method:same.ts:run:2"),
        [("wrong.ts".into(), "es_imported_owner".into())]
    );
    assert!(files(&f, "Missing").is_empty());
    assert!(files(&f, "read").is_empty());
    fs::write(
        root.join("direct.ts"),
        "import { B as Service, type Callback } from './data.js';",
    )
    .unwrap();
    assert_eq!(files(&f, a).len(), 2);
    assert_eq!(files(&f, b).len(), 3);
    fs::write(
        root.join("data.ts"),
        spec[0].1.replace("export class A", "       class A"),
    )
    .unwrap();
    assert!(files(&f, a).is_empty());
    fs::write(root.join("data.ts"), spec[0].1).unwrap();
    drop(f);
    let f = CodeFacts::open_with_lsp(root, tmp.path().join("db"), LspMode::Off).unwrap();
    assert_eq!(files(&f, a).len(), 2);
    assert_eq!(files(&f, b).len(), 3);
}

#[test]
fn local_export_renames_default_namespace_and_nested_names_are_not_synonyms() {
    let d = tempdir().unwrap();
    let tmp = tempdir().unwrap();
    let root = d.path();
    let lib="export default class One {\n run(){}\n}\nclass Two {\n run(){}\n}\nexport {Two as Service};\nexport function outer(){ function nested(){} }\n";
    for (p, s) in [
        ("lib.js", lib),
        (
            "both.js",
            "import First, {Service as Second} from './lib.js';",
        ),
        ("all.js", "import * as API from './lib.js';"),
        ("one.js", "import { default as One } from './lib.js';"),
        ("two.js", "import { Service } from './lib.js';"),
        (
            "missing.js",
            "import { One, Two, nested, run } from './lib.js';",
        ),
        ("barrel.js", "export { Service } from './lib.js';"),
        ("scope.js", "import { Service } from './barrel.js';"),
    ] {
        fs::write(root.join(p), s).unwrap();
    }
    let f = CodeFacts::open_with_lsp(root, tmp.path().join("db"), LspMode::Off).unwrap();
    let visible = |id: &str| files(&f, id).into_iter().map(|x| x.0).collect::<Vec<_>>();
    assert_eq!(
        visible("method:lib.js:run:2"),
        ["all.js", "both.js", "one.js"]
    );
    assert_eq!(
        visible("method:lib.js:run:5"),
        ["all.js", "both.js", "two.js"]
    );
    assert_eq!(visible("outer"), ["all.js"]);
    assert!(visible("nested").is_empty());
    fs::write(
        root.join("lib.js"),
        lib.replace("Two as Service", "One as Service"),
    )
    .unwrap();
    assert_eq!(visible("method:lib.js:run:5"), Vec::<String>::new());
    assert_eq!(
        visible("method:lib.js:run:2"),
        ["all.js", "both.js", "one.js", "two.js"]
    );
}

#[test]
fn dotted_ts_modules_and_generators_require_an_unambiguous_source() {
    let d = tempdir().unwrap();
    let tmp = tempdir().unwrap();
    let write = |f: &str, s: &str| fs::write(d.path().join(f), s).unwrap();
    write("user.repo.ts", "export function* users() { yield 1; }");
    write("entry.ts", "import {users} from './user.repo';");
    write("asset.json.ts", "export function extra() {}");
    write("asset.js.ts", "export function other() {}");
    write(
        "bad.ts",
        "import {extra} from './asset.json';import {other} from './asset.js';",
    );
    let f = CodeFacts::open_with_lsp(d.path(), tmp.path().join("db"), LspMode::Off).unwrap();
    assert!(files(&f, "extra").is_empty());
    assert!(files(&f, "other").is_empty());
    let id = "function:user.repo.ts:users:1";
    assert_eq!(files(&f, id), [("entry.ts".into(), "es_import".into())]);
    write("user.repo.js", "export function* users() { yield 2; }");
    assert!(files(&f, id).is_empty());
    assert!(files(&f, "function:user.repo.js:users:1").is_empty());
    fs::remove_file(d.path().join("user.repo.js")).unwrap();
    assert_eq!(files(&f, id).len(), 1);
}

#[test]
fn named_import_of_an_unknown_symbol_cannot_bind_outside_the_resolved_module() {
    let d = tempdir().unwrap();
    let tmp = tempdir().unwrap();
    for (p, s) in [
        ("source.ts", "export function sibling(){}"),
        ("elsewhere.ts", "export function pick(){}"),
        ("app.ts", "import {pick} from './source'"),
    ] {
        fs::write(d.path().join(p), s).unwrap();
    }
    let f = CodeFacts::open_with_lsp(d.path(), tmp.path().join("db"), LspMode::Off).unwrap();
    assert!(files(&f, "pick").is_empty());
    assert!(files(&f, "sibling").is_empty());
}

#[test]
fn a_class_can_merge_with_its_interfaces_but_not_another_class() {
    let d = tempdir().unwrap();
    let tmp = tempdir().unwrap();
    let source = d.path().join("lib.ts");
    let a="interface Client {opt:string}\nclass Client {\n send() {}\n}\ninterface Client {extra:string}\nexport default Client;\n";
    fs::write(&source, a).unwrap();
    fs::write(d.path().join("use.ts"), "import C from './lib'").unwrap();
    let f = CodeFacts::open_with_lsp(d.path(), tmp.path().join("db"), LspMode::Off).unwrap();
    let v = |id| files(&f, id);
    let id = "method:lib.ts:send:3";
    assert_eq!(v(id), [("use.ts".into(), "es_imported_owner".into())]);
    assert_eq!(v("interface:lib.ts:Client:1").len(), 1);
    assert_eq!(v("interface:lib.ts:Client:5").len(), 1);
    for invalid in [
        "class Client {}",
        "export interface Client {}",
        "type Client = number",
        "const Client = other",
    ] {
        fs::write(
            &source,
            a.replace("interface Client {extra:string}", invalid),
        )
        .unwrap();
        assert!(v(id).is_empty(), "{invalid}");
    }
    fs::write(&source, a).unwrap();
    assert_eq!(v(id).len(), 1);
}

#[test]
fn directory_dots_resolve_to_an_index_not_a_sibling() {
    let d = tempdir().unwrap();
    let tmp = tempdir().unwrap();
    let r = d.path();
    fs::create_dir_all(r.join("lib/src")).unwrap();
    for (file, text) in [
        ("lib.ts", "export class A { leaf(){} }"),
        (
            "lib/index.ts",
            "export abstract class A { leaf(){} abstract skip():void; }",
        ),
        ("lib/here.ts", "import type { A } from '.'"),
        ("lib/src/up.ts", "import { A } from '..'"),
        ("lib/src/other.ts", "import { A } from '../../lib/.'"),
        ("lib/src/parent.ts", "import { A } from '../../lib/src/..'"),
        ("lib/src/escape.ts", "import { A } from '../../../lib'"),
    ] {
        fs::write(r.join(file), text).unwrap();
    }
    let f = CodeFacts::open_with_lsp(r, tmp.path().join("db"), LspMode::Off).unwrap();
    let id = "method:lib/index.ts:leaf:1";
    let visible = files(&f, id);
    assert_eq!(
        visible.iter().map(|v| v.0.as_str()).collect::<Vec<_>>(),
        [
            "lib/here.ts",
            "lib/src/other.ts",
            "lib/src/parent.ts",
            "lib/src/up.ts"
        ]
    );
    assert_eq!(visible[0].1, "es_type_imported_owner");
    assert!(files(&f, "method:lib.ts:leaf:1").is_empty());
    fs::remove_file(r.join("lib/index.ts")).unwrap();
    assert!(files(&f, "method:lib.ts:leaf:1").is_empty());
}

#[test]
fn module_var_exports_preserve_binding_identity() {
    for ext in ["js", "ts"] {
        let d = tempdir().unwrap();
        let db = tempdir().unwrap();
        let put = |name: &str, code: &str| {
            fs::write(d.path().join(format!("{name}.{ext}")), code).unwrap()
        };
        put("mod", "export var ns = 'main', other = 1;\nvar prefix = 'p'; export { prefix as tag };\nexport var call = () => 1;\nfunction local(){ var ns=2; return ns }");
        put("one", "import { ns as value } from './mod';");
        put("two", "import { other } from './mod';");
        put("three", "import { tag } from './mod';");
        put("four", "import { call } from './mod';");
        put("wrong", "import { prefix } from './mod';");
        let f = CodeFacts::open_with_lsp(d.path(), db.path().join("db"), LspMode::Off).unwrap();
        for (name, file) in [
            ("ns", "one"),
            ("other", "two"),
            ("prefix", "three"),
            ("call", "four"),
        ] {
            assert_eq!(
                files(&f, name),
                [(format!("{file}.{ext}"), "es_import".to_string())],
                "{name} in {ext}"
            );
        }
    }
}
