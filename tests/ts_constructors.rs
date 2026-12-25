use codefacts::{
    lsp::LspMode,
    service::{CodeFacts, ImpactOptions},
};
use serde_json::Value;
use std::fs;
use tempfile::tempdir;

fn impact(f: &CodeFacts, path: &str, n: &str) -> Value {
    f.impact(ImpactOptions {
        symbol: n,
        file_path: Some(path),
        max_depth: Some(1),
        limit: Some(50),
    })
    .unwrap()
}
fn sites(value: &Value) -> Vec<(String, String)> {
    let mut got = vec![];
    for m in value["affected"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|x| &x["witness"])
        .filter(|e| e["kind"] == "calls")
        .chain(value["review"]["sites"].as_array().into_iter().flatten())
        .chain(
            value["direct_calls"]["sites"]
                .as_array()
                .into_iter()
                .flatten(),
        )
    {
        if m["evidence"]["confidence"] == "static" {
            got.push((
                m["evidence"]["file_path"].as_str().unwrap().to_string(),
                m["call_position"].as_str().unwrap_or("").to_owned(),
            ));
            assert_eq!(m["evidence"]["source_hash"].as_str().unwrap().len(), 64);
        }
    }
    got.sort();
    got
}

#[test]
fn nested_constructions_retain_their_binding_but_cannot_connect_the_outer_function() {
    let r = tempdir().unwrap();
    let s = tempdir().unwrap();
    let class = "export class Box {constructor(){}}\n";
    let src="import {Box} from './box';\nexport function run(items){return items.map(x => new Box(x))}\nexport function start(){return run([])}\nexport const make = () => new Box(2)\n";
    fs::write(r.path().join("box.ts"), class).unwrap();
    fs::write(r.path().join("run.ts"), src).unwrap();
    let f = CodeFacts::open_with_lsp(r.path(), s.path().join("db"), LspMode::Off).unwrap();
    let run = f.expand("run", Some("run.ts"), Some(50)).unwrap();
    let nested: Vec<_> = run["callees"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["to"]["name"] == "Box" || e["to"]["name"] == "constructor")
        .collect();
    assert_eq!(nested.len(), 2, "{run}");
    assert!(
        nested.iter().all(
            |e| e["evidence"]["confidence"] == "static" && e["call_scope"] == "script_callback"
        ),
        "{run}"
    );
    let start = f.path("start", "constructor", Some(4)).unwrap();
    assert_eq!(start["status"], "no_static_path", "{start}");
    let make = f.path("make", "constructor", Some(4)).unwrap();
    assert_eq!(make["status"], "ok", "{make}");
    assert!(
        make["relationships"][0].get("call_scope").is_none(),
        "{make}"
    );
    let body = src.replace("items.map(x => new Box(x))", "new Box(items)");
    fs::write(r.path().join("run.ts"), body).unwrap();
    assert_eq!(
        f.path("start", "constructor", Some(4)).unwrap()["status"],
        "ok"
    );
}

#[test]
fn explicit_constructor_token_retains_class_and_rebinds_alias_on_export_edits() {
    let r = tempdir().unwrap();
    let s = tempdir().unwrap();
    let put = |file: &str, body: &str| fs::write(r.path().join(file), body).unwrap();
    let class = "export class Box {\n constructor(){}\n}";
    put("box.ts", class);
    put("other.ts", "export class Box {constructor(){}}");
    let call =
        "import {Box as Local} from './box';\nfunction make(){'π🐑'; new Local();new Local()}";
    put("make.ts", call);
    let open = || CodeFacts::open_with_lsp(r.path(), s.path().join("db"), LspMode::Off).unwrap();
    let f = open();
    let both = |f: &CodeFacts, yes: bool| {
        let line = call.lines().nth(1).unwrap();
        let expected = if yes {
            line.match_indices("Local")
                .map(|(i, _)| {
                    (
                        "make.ts".to_owned(),
                        format!("2:{}", line[..i].encode_utf16().count()),
                    )
                })
                .collect::<Vec<_>>()
        } else {
            vec![]
        };
        for n in ["Box", "constructor"] {
            let a = impact(f, "box.ts", n);
            assert_eq!(sites(&a), expected, "{a}");
            assert!(sites(&impact(f, "other.ts", n)).is_empty());
        }
    };
    both(&f, true);
    for src in [
        class.replace("export ", ""),
        class.replace("Box", "Local"),
        format!("{class}\nBox = other;"),
        format!("@Inject()\n{class}"),
        class.replace("export ", "export default "),
    ] {
        put("box.ts", &src);
        both(&f, false);
        put("box.ts", class);
        both(&f, true);
    }
    put("box.js", "export class Box {constructor(){}}");
    both(&f, false);
    fs::remove_file(r.path().join("box.js")).unwrap();
    both(&f, true);
    put("box.ts", &format!("\n{class}"));
    both(&f, true);
    drop(f);
    let f = open();
    both(&f, true);
    fs::remove_file(r.path().join("box.ts")).unwrap();
    both(&f, false);
    put("box.ts", class);
    both(&f, true);
}
#[test]
fn constructor_spelling_and_type_imports_do_not_cross_value_scopes() {
    let r = tempdir().unwrap();
    let s = tempdir().unwrap();
    let put = |file: &str, body: &str| fs::write(r.path().join(file), body).unwrap();
    let class = "export class Box {\n constructor(){}\n}";
    put("box.ts", class);
    let f = CodeFacts::open_with_lsp(r.path(), s.path().join("db"), LspMode::Off).unwrap();
    for statement in [
        "import type {Box} from './box'",
        "import {type Box} from './box'",
        "import Box from './box'",
        "import {Box} from './missing'",
        "import {Box} from 'box'",
        "import {Other as Box} from './box'",
        "import * as Box from './box'",
        "import {Box} from './other'",
        "const Box = Other",
        "",
    ] {
        put(
            "run.ts",
            &format!("{statement};function run(){{new Box()}}"),
        );
        for n in ["Box", "constructor"] {
            assert!(sites(&impact(&f, "box.ts", n)).is_empty(), "{statement}");
        }
    }
    for call in [
        "function run(Box:any){new Box()}",
        "function run({Box}){new Box()}",
        "function run(){const Box=other;new Box()}",
        "function run(){using Box = acquire();new Box()}",
        "function run(){function f(...Box:any[]){new Box()}}",
        "function run(){class Box extends Another {}; new Box()}",
        "function run(){new Box();var Box=other}",
        "Box=other;new Box()",
        "({Box}=other);new Box()",
        "(Box as any)=other;new Box()",
        "try{}catch(Box){new Box()}",
        "function run(){class Box{}; new Box()}",
        "const f=Box=>new Box()",
        "function run(){function Box(){};new Box()}",
        "function run(){eval('');new Box()}",
        "function run(){[Box]=xs;new Box()}",
        "function run(){for(Box of xs){new Box()}}",
    ] {
        put("run.ts", &format!("import {{Box}} from './box';{call}"));
        for n in ["Box", "constructor"] {
            assert!(sites(&impact(&f, "box.ts", n)).is_empty(), "{call}");
        }
    }
    put("run.ts", "import {Box} from './box';new Box();");
    assert_eq!(sites(&impact(&f, "box.ts", "constructor")).len(), 1);
    put("box.ts", "export class Box {}");
    assert_eq!(sites(&impact(&f, "box.ts", "Box")).len(), 1);
    assert!(sites(&impact(&f, "box.ts", "constructor")).is_empty());
}
#[test]
fn construction_in_a_class_and_a_default_import_reach_their_own_implementation() {
    let r = tempdir().unwrap();
    let s = tempdir().unwrap();
    let put = |file: &str, body: &str| fs::write(r.path().join(file), body).unwrap();
    put("lib.js","export default class Left {\n constructor(){}\n static build(){return new Left()}\n}\nexport class Right {\n constructor(){}\n}");
    put(
        "main.js",
        "import Alias, {Right} from './lib.js';\nnew Alias();\nnew Right();",
    );
    let f = CodeFacts::open_with_lsp(r.path(), s.path().join("db"), LspMode::Off).unwrap();
    let res = impact(&f, "lib.js", "constructor");
    assert_eq!(res["status"], "ambiguous");
    let expected = vec![
        ("lib.js".into(), "3:27".into()),
        ("main.js".into(), "2:4".into()),
    ];
    assert_eq!(
        sites(&impact(&f, "lib.js", "method:lib.js:constructor:2")),
        expected,
        "{res}"
    );
    assert_eq!(
        sites(&impact(&f, "lib.js", "method:lib.js:constructor:6")),
        [("main.js".into(), "3:4".into())]
    );
    assert_eq!(sites(&res).len(), 3, "{res}");
}
#[test]
fn wildcard_requires_one_explicit_value_and_closed_siblings() {
    let r = tempdir().unwrap();
    let s = tempdir().unwrap();
    let put = |file: &str, src: &str| fs::write(r.path().join(file), src).unwrap();
    let item = "export class Box {\n constructor(){}\n}";
    put("box.ts", item);
    let side = "export const Spare=0;";
    put("side.ts", side);
    put(
        "use.ts",
        "import {Box as Crate} from './barrel';new Crate();",
    );
    let good = "export * from './box'; export * from './side'; export function helper(){}";
    put("barrel.ts", good);
    let open = || CodeFacts::open_with_lsp(r.path(), s.path().join("db"), LspMode::Off).unwrap();
    let f = open();
    let check = |f: &CodeFacts, yes: bool| {
        for sym in ["Box", "constructor"] {
            let v = impact(f, "box.ts", sym);
            assert_eq!(sites(&v).len(), usize::from(yes), "{v}");
        }
    };
    check(&f, true);
    for conflict in [
        item,
        "export class Box {}",
        "export const Box = other;",
        "export {Thing as Box} from 'pkg';",
        "export {Thing as 'Box'} from './other';",
        "export * from './other';",
        "export * from 'external';",
        "export const {Box}=other;",
        "export type Box = string;",
        "export const B\\u006fx = other;",
        "export const x = ",
        "export enum Box { a }",
        "export namespace Box {}",
    ] {
        put("side.ts", conflict);
        check(&f, false);
        put("side.ts", side);
        check(&f, true);
    }
    for extra in [
        "export * from './not_found';",
        "export const Box=other;",
        "export {Other as Box};",
        "export * as Box from './box';",
        "export type {X as Box} from './t';",
        "export * from './barrel';",
    ] {
        put("barrel.ts", &format!("{good}{extra}"));
        check(&f, false);
    }
    put("barrel.ts", good);
    put("use.ts", "import Crate from './barrel';new Crate();");
    put("box.ts", "export default class Box {\n constructor(){}\n}");
    check(&f, false);
    put("box.ts", item);
    put("use.ts", "import {Box} from './barrel';new Box();");
    check(&f, true);
    drop(f);
    fs::remove_file(r.path().join("side.ts")).unwrap();
    check(&open(), false);
}

#[test]
fn aligned_generator_or_type_only_syntax_does_not_hide_construction() {
    let r = tempdir().unwrap();
    let s = tempdir().unwrap();
    let put = |file: &str, src: &str| fs::write(r.path().join(file), src).unwrap();
    let generator="class Sequences {\n  list(x: string): Generator<string>\n  *list(x: string) { yield x; }\n}";
    let base = "export class Box {\n constructor(){}\n}";
    put("box.ts", base);
    put("types.ts", "export interface Shape {}");
    put(
        "lib.ts",
        "export {Box as Item} from './box';\nexport type * from './types';",
    );
    let f = CodeFacts::open_with_lsp(r.path(), s.path().join("db"), LspMode::Off).unwrap();
    let usage = "import {Item} from './lib';\nfunction make(){return new Item()}";
    put("use.ts", &format!("{generator}\n{usage}"));
    let check = |yes: bool| {
        let v = impact(&f, "box.ts", "constructor");
        let got = sites(&v);
        if yes {
            assert_eq!(got, vec![("use.ts".to_string(), "6:27".to_string())], "{v}");
        } else {
            assert!(got.is_empty(), "{v}");
        }
    };
    check(true);
    put("use.ts", &format!("{generator}\n{usage}\nfunction broken("));
    check(false);
    put("use.ts", &format!("{generator}\n{usage}"));
    check(true);
    for bad in [
        "export type * from ;",
        "export type bogus * from './types'",
        "export type * from './types'; let x = (",
    ] {
        put(
            "lib.ts",
            &format!("export {{Box as Item}} from './box';\n{bad}"),
        );
        check(false);
    }
    put("lib.ts", "export type * from './box';");
    put("use.ts", "import {Box} from './lib';new Box();");
    check(false);
}
#[test]
fn lexical_factory_class_stays_inside_its_enclosing_block() {
    let r = tempdir().unwrap();
    let s = tempdir().unwrap();
    let put = |src: &str| fs::write(r.path().join("f.js"), src).unwrap();
    let factory="export function factory(){\n class Local {\n constructor(){}\n }\n return () => new Local();\n}";
    put(factory);
    let f = CodeFacts::open_with_lsp(r.path(), s.path().join("db"), LspMode::Off).unwrap();
    let check = |yes: bool| {
        for sym in ["constructor", "Local"] {
            let v = impact(&f, "f.js", sym);
            let got = sites(&v);
            if yes {
                assert_eq!(got, vec![("f.js".to_owned(), "5:18".to_owned())], "{v}");
            } else {
                assert!(got.is_empty(), "{v}");
            }
        }
    };
    check(true);
    for other in [
        format!("{factory}\nfunction other(){{return new Local()}}"),
        factory.replace("() =>", "(Local) =>"),
        factory.replace("return ()", "Local=proxy(Local);return ()"),
        factory.replace("function factory()", "function factory(a=new Local())"),
        factory.replace(" class Local", " new Local();class Local"),
        format!("import {{Local}} from './other.js';{factory}"),
        factory.replace("return () => new Local();", "return () => 1;") + "\nnew Local();",
    ] {
        put(&other);
        check(false);
    }
    put(factory);
    check(true);
    fs::write(
        r.path().join("wrong.js"),
        "import {Local} from './f.js';new Local()",
    )
    .unwrap();
    check(true);
}

#[test]
fn explicit_export_lists_require_current_value_bindings_after_a_reopen() {
    let r = tempdir().unwrap();
    let s = tempdir().unwrap();
    fs::create_dir(r.path().join("src")).unwrap();
    let put = |file: &str, body: &str| fs::write(r.path().join(file), body).unwrap();
    let class = "export class Box {\n constructor(){}\n}";
    put("src/box.class.ts", class);
    put(
        "src/run.ts",
        "import {Item as Alias} from './';\nfunction factory(){return new Alias();}",
    );
    let forward = "export {Box as Item} from './box.class';";
    put("src/index.ts", forward);
    let open = || CodeFacts::open_with_lsp(r.path(), s.path().join("db"), LspMode::Off).unwrap();
    let check = |f: &CodeFacts, yes: bool| {
        for n in ["Box", "constructor"] {
            let z = impact(f, "src/box.class.ts", n);
            assert_eq!(sites(&z).len(), usize::from(yes), "{z}");
        }
    };
    let f = open();
    check(&f, true);
    put("src/other.ts", class);
    for alt in [
        "export type {Box as Item} from './box.class';",
        "export {type Box as Item} from './box.class';",
        "export {default as Item} from './box.class';",
        "export * from './box.class';",
        "export {Item} from './';",
        "export {Box as Item} from './other';",
        "export {Box as Item} from './box.class';export {Box as Item} from './other';",
        "export {Box as Item} from './box.class';export const Local=1;export {Local as Item};",
    ] {
        put("src/index.ts", alt);
        check(&f, false);
        put("src/index.ts", forward);
        check(&f, true);
    }
    put(
        "src/index.ts",
        "import {Box} from './box.class';export {Box as Item};",
    );
    check(&f, true);
    drop(f);
    let f = open();
    check(&f, true);
    put("src/package.json", r#"{"main":"other.ts"}"#);
    check(&f, false);
    fs::remove_file(r.path().join("src/package.json")).unwrap();
    check(&f, true);
    put("src/box.class.js", "export class Box {}");
    check(&f, false);
    fs::remove_file(r.path().join("src/box.class.js")).unwrap();
    check(&f, true);
    put("src/index.ts", forward);
    put(
        "src/run.ts",
        "import {Item as Alias} from './index.js';\nfunction factory(){return new Alias();}",
    );
    check(&f, true);
    put("src/index.js", "export class Item {}");
    check(&f, false);
}
