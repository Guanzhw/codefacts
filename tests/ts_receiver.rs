//! TypeScript instance calls are linked by declaration and token, never
//! by the mere presence of a unique method with a matching spelling.
use codefacts::{
    lsp::LspMode,
    service::{CodeFacts, ImpactOptions},
};
use serde_json::Value;
use std::fs;
use tempfile::tempdir;

fn calls(facts: &CodeFacts, method: &str) -> Vec<Value> {
    facts.expand(method, None, Some(20)).unwrap()["callees"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|edge| edge["to"]["name"] == "put")
        .cloned()
        .collect()
}

#[test]
fn prototype_inspection_keeps_unrelated_module_bindings_and_rechecks_writes() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    fs::write(
        root.path().join("api.ts"),
        "export default class Bag {put(){} send(){this.put()} }",
    )
    .unwrap();
    let check = |source: &str, want: bool| {
        fs::write(
            root.path().join("consumer.ts"),
            format!("import Bag from './api';\n{source}"),
        )
        .unwrap();
        let actual = calls(&facts, "send");
        assert_eq!(
            actual
                .iter()
                .any(|q| q["evidence"]["confidence"] == "static"),
            want,
            "{source} {actual:?}"
        );
    };
    check("const v = new Bag();", true);
    for source in [
        "function read(obj:any){return Object.getPrototypeOf(obj) === null}",
        "function read(obj:any){return Object.getPrototypeOf(obj).tag === obj.tag}",
        "function read(obj:any){const cls = Object.getPrototypeOf(obj).constructor; return cls.name}",
        "function read(obj:any){return expect(Object.getPrototypeOf(obj)).to.equal(null)}",
    ] {check(source,true)}
    for source in [
        "Object.getPrototypeOf(new Bag()).put=other",
        "const proto = Object.getPrototypeOf(new Bag());proto.put=other",
        "identity(Object.getPrototypeOf(new Bag())).put=other",
        "identity(Object.getPrototypeOf(new Bag())).first.put=other",
        "set(Object.getPrototypeOf(new Bag()),'put',other).then(done)",
        "const ref=identity(Object.getPrototypeOf(new Bag())).first;ref.put=other",
        "const ctor = Object.getPrototypeOf(new Bag()).constructor;ctor.prototype.put=other",
        "Reflect.defineProperty(Object.getPrototypeOf(new Bag()), 'put', {value:other})",
        "Reflect.deleteProperty(Reflect.getPrototypeOf(new Bag()), 'put')",
        "function read(obj:any){const cls = Object.getPrototypeOf(obj).constructor; cls.prototype.put=other}",
    ] {check(source,false)}
    check("Object.getPrototypeOf(new Bag())===null", true);
}
#[test]
fn this_calls_bind_one_class_across_arrow_callbacks_and_incremental_refresh() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("app.ts");
    let source = r#"class Other { put(x: number) {} }
export default class Bag<T> {
    put(x: number): void;
    put(x: number) {}
    send(xs: number[], other: Other) {
        return xs.map(async x => { other.put(x); this.put(x); });
    }
}"#;
    fs::write(&file, source).unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let target = "method:app.ts:put:4";
    for phase in 0..2 {
        if phase == 1 {
            fs::write(root.path().join("more.ts"), "export function put() {}").unwrap();
        }
        let all = calls(&facts, "send");
        let confirmed = all
            .iter()
            .filter(|c| c["evidence"]["confidence"] == "static")
            .collect::<Vec<_>>();
        assert_eq!(confirmed.len(), 1, "{all:?}");
        assert_eq!(confirmed[0]["to"]["id"], target);
        assert_eq!(confirmed[0]["receiver_binding"], "typescript_this");
        assert_eq!(confirmed[0]["call_position"], "6:54");
        assert_eq!(facts.path("send", target, None).unwrap()["status"], "ok");
        assert_eq!(
            facts.path("send", "method:app.ts:put:1", None).unwrap()["status"],
            "no_static_path"
        );
        let impact = facts
            .impact(ImpactOptions {
                symbol: target,
                file_path: None,
                max_depth: Some(1),
                limit: Some(20),
            })
            .unwrap();
        assert_eq!(
            impact["affected"][0]["witness"]["evidence"]["start_line"],
            6
        );
    }
    // An override in a new file must invalidate the original static path
    // even though the source and target files are unchanged.
    let child = root.path().join("derived.ts");
    fs::write(
        &child,
        "import Bag from './app'; class Derived extends Bag<string> { put(x: number) {} }",
    )
    .unwrap();
    assert_eq!(
        facts.path("send", target, None).unwrap()["status"],
        "no_static_path"
    );
    for edge in calls(&facts, "send") {
        assert_eq!(edge["evidence"]["confidence"], "heuristic");
        assert!(edge.get("receiver_binding").is_none());
    }
    fs::remove_file(child).unwrap();
    assert_eq!(facts.path("send", target, None).unwrap()["status"], "ok");
    fs::write(
        &file,
        format!("{source}\nBag.prototype.put = replacement;\n"),
    )
    .unwrap();
    assert_eq!(
        facts.path("send", target, None).unwrap()["status"],
        "no_static_path"
    );
}

#[test]
fn multiline_tsx_uses_the_called_token_and_utf16_column() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::write(
        root.path().join("widget.tsx"),
        r#"class Widget {
    put() {}
    send() {
        return this
            /* 🧪 */.put();
    }
}"#,
    )
    .unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let edges = calls(&facts, "send");
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0]["receiver_binding"], "typescript_this");
    assert_eq!(edges[0]["evidence"]["start_line"], 5);
    assert_eq!(edges[0]["call_position"], "5:21");
}

#[test]
fn dynamic_receivers_and_shadowed_declarations_remain_uncertain() {
    for source in [
        "class A { put() {} send() { function cb() { this.put(); } } }",
        "class A { put() {} send() { use(function () { this.put(); }); } }",
        "class A { put() {} send(this: B) { this.put(); } }",
        "class A { put() {} static send() { this.put(); } }",
        "class A { static put() {} send() { this.put(); } }",
        "class A { get put() { return cb; } send() { this.put(); } }",
        "class A { put() {} send() { this.inner.put(); } }",
        "class A { put() {} send() { other.put(); } }",
        "class A { put() {} send() { this.put(); } } Object['assign'](A.prototype, mixin);",
        "class A { put() {} send() { const change = Object.assign; change(this, {put: cb}); this.put(); } }",
        "class A { put() {} send() { const {assign: change} = Object; change(this, {put: cb}); this.put(); } }",
        "class A { put() {} send() { Object.assign.call(Object, this, {put: cb}); this.put(); } }",
        "class A { put() {} send() { this.__defineGetter__('put', () => cb); this.put(); } }",
        "class A { put() {} send() { this.put(); } } Reflect.deleteProperty(A.prototype, 'put');",
        "class A { put() {} send() { this.put(); } } delete A.prototype.put;",
        "class A { put() {} send() { this.put(); } } A.prototype.put++;",
        "class A { put() {} send() { this.put(); } } A.prototype.put ||= cb;",
        "class A { put() {} send() { this.put(); } } A.prototype = mixin;",
        "class A { put() {} send() { this.put = cb; this.put(); } }",
        "class A { put() {} send() { this['put'] = cb; this.put(); } }",
        "class A { put() {} send() { this.put(); } } Object.assign(A.prototype, mixin);",
        "class A { put() {} send() { this.put(); } } class B extends A { put() {} }",
        "class A { put() {} } class B extends A { put() {} send() { this.put(); } }",
        "class A { put() {} send() { this.put(); } put = cb; }",
        "class A { put() {} send() { this.put(); } constructor(public put: Function) {} }",
        "class A { put() {} send() { this.put(); } [key]() {} }",
        "class A { @replace put() {} send() { this.put(); } }",
        "class A { put() {} send() { this.put(); } } A.prototype.put = cb;",
    ] {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        fs::write(root.path().join("app.ts"), source).unwrap();
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
        let edges = calls(
            &facts,
            if source.contains("function cb") {
                "cb"
            } else {
                "send"
            },
        );
        assert!(!edges.is_empty(), "{source}");
        for edge in edges {
            assert_eq!(edge["evidence"]["confidence"], "heuristic", "{source}");
            assert!(edge.get("receiver_binding").is_none(), "{source}");
        }
    }
}

#[test]
fn external_base_still_allows_only_the_concrete_own_method() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("bag.ts");
    let source = r#"import {Base} from 'provider';
export default class Bag<T> extends Base<T> {
    put(x: number): void;
    put(x: number) {}
    send(values: number[]) { values.map(x => this.put(x)); }
}"#;
    fs::write(&file, source).unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let target = "method:bag.ts:put:4";
    assert_eq!(facts.path("send", target, None).unwrap()["status"], "ok");
    for changed in [
        source.replace("'provider'", "'./local'"),
        source.replace("Base<T>", "factory()"),
        source.replace("    put(x: number) {}", "    override put(x: number) {}"),
        format!("{source}\nclass Sub extends Bag<number> {{ put(x: number) {{}} }}"),
    ] {
        fs::write(&file, &changed).unwrap();
        assert_eq!(
            facts.path("send", target, None).unwrap()["status"],
            "no_static_path",
            "{changed}"
        );
    }
}

#[test]
fn const_default_import_is_rechecked_when_an_export_or_sibling_changes() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("bag.ts");
    let app = root.path().join("app.ts");
    let source = "export default class Bag { put(){} }";
    fs::write(&file, source).unwrap();
    fs::write(&app, "import Renamed from './bag.js';\nfunction run() { const bag = new Renamed(); return bag.put(); }").unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let target = "method:bag.ts:put:1";
    let check = |ok: bool| {
        let result = facts.path("run", target, None).unwrap();
        assert_eq!(
            result["status"],
            if ok { "ok" } else { "no_static_path" },
            "{result}"
        );
    };
    check(true);
    assert_eq!(
        calls(&facts, "run")[0]["receiver_binding"],
        "typescript_imported_constructor"
    );
    for changed in [
        "class Bag { put(){} }",
        "export default class Other {} class Bag { put(){} }",
        "export default class Bag { static put(){} }",
        "export default class Bag { get put(){return foo} }",
        "export default class Bag { constructor(){return other} put(){} }",
        "export default class Bag { put(){} } Bag.prototype.put = fn;",
        "export default class Bag { put(){} } Object.assign(Bag.prototype, mixin);",
    ] {
        fs::write(&file, changed).unwrap();
        check(false);
        fs::write(&file, source).unwrap();
        check(true);
    }
    for sibling in ["bag.js", "bag.tsx", "bag.d.ts"] {
        let path = root.path().join(sibling);
        fs::write(&path, "export default class Other {}").unwrap();
        check(false);
        fs::remove_file(path).unwrap();
        check(true);
    }
    fs::remove_file(&file).unwrap();
    assert!(calls(&facts, "run")
        .iter()
        .all(|e| e["evidence"]["confidence"] != "static"));
    fs::write(&file, source).unwrap();
    check(true);
    for import in [
        "import type Bag from './bag.js';",
        "import Bag from './bag.tsx';",
        "import Bag from './missing.js';",
        "import Bag from '../bag.js';",
        "import Bag from 'pkg';",
        "import Bag from './other'; import Bag from './bag';",
    ] {
        fs::write(
            &app,
            format!("{import}\nfunction run() {{ const b = new Bag(); b.put(); }}"),
        )
        .unwrap();
        check(false);
    }
    for bad in [
        "function run(Bag) { const b = new Bag(); b.put() }",
        "function run() { const b = new Bag(); b.put = other; b.put() }",
        "function run() { const b = new Bag(); b['put'] = other; b.put() }",
        "function run() { const b = new Bag(); {const b = other; b.put()} }",
        "function run() { const b = new Bag(); (()=>{ b.put() })() }",
        "function run() { const b = new Bag(); Object.assign(b, mixin); b.put() }",
        "function run() { let b = new Bag(); b = other; b.put() }",
        "function run() { const b = new Bag(); const c=other; c.put() }",
        "function run() { const b = new Bag(); b = other; b.put() }",
        "function run() { const b = new Bag(); b?.put() }",
        "function run() { const b = new Bag(); b.put?.() }",
    ] {
        fs::write(&app, format!("import Bag from './bag.js';\n{bad}")).unwrap();
        check(false);
    }
}

#[test]
fn anonymous_callbacks_have_distinct_imported_constructor_bindings() {
    use codefacts::{
        graph::store::GraphStore,
        indexer::{IndexOptions, IndexingPipeline},
    };
    let root = tempdir().unwrap();
    fs::create_dir(root.path().join("src")).unwrap();
    fs::create_dir(root.path().join("tests")).unwrap();
    fs::write(
        root.path().join("src/queue.ts"),
        "import E from 'events';\nexport default class Queue extends E { put() {} }",
    )
    .unwrap();
    fs::write(
        root.path().join("tests/run.ts"),
        r#"import Local from '../src/queue.js';
test('a', async t => { const q = new Local(); const p = q.put(1); });
test('b', async t => { const q = new Other(); q.put(2); });
test('c', async t => { const q = new Local(opts); q.put(3); });"#,
    )
    .unwrap();
    let store = GraphStore::new(":memory:").unwrap();
    IndexingPipeline::new(&store)
        .index_directory(&IndexOptions {
            root_dir: root.path().to_owned(),
            incremental: true,
        })
        .unwrap();
    let mut lines = store
        .get_all_edges()
        .unwrap()
        .into_iter()
        .filter(|e| {
            e.kind == codefacts::types::EdgeKind::Calls
                && e.source == "file:tests/run.ts"
                && e.target == "method:src/queue.ts:put:2"
                && e.metadata
                    .as_ref()
                    .is_some_and(|m| !m.contains_key("confidence"))
        })
        .map(|e| e.line)
        .collect::<Vec<_>>();
    lines.sort();
    assert_eq!(lines, vec![2, 4]);
}

#[test]
fn same_named_method_on_an_unrelated_export_is_not_selected() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    for file in ["bag.ts", "other.ts"] {
        fs::write(
            root.path().join(file),
            "export default class Bag { put(){} }",
        )
        .unwrap();
    }
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    for module in ["./bag", "./bag.ts", "./bag.js"] {
        fs::write(root.path().join("app.ts"),format!("import Alias from '{module}';\nfunction send() {{ const a = new Alias(); a.put(); }}")).unwrap();
        let found = calls(&facts, "send");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0]["to"]["id"], "method:bag.ts:put:1");
        assert_eq!(found[0]["evidence"]["confidence"], "static");
    }
}

#[test]
fn named_function_import_and_member_are_different_bindings_even_on_one_line() {
    for (ext, spec) in [
        ("ts", "./dep"),
        ("tsx", "./dep.js"),
        ("mjs", "./dep.mjs"),
        ("js", "./dep.js"),
    ] {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let source = "export class Dep { put() {} }\nexport function put() {}";
        fs::write(root.path().join(format!("dep.{ext}")), source).unwrap();
        fs::write(
            root.path().join(format!("other.{ext}")),
            "export function put() {}",
        )
        .unwrap();
        fs::write(
            root.path().join(format!("app.{ext}")),
            format!("import {{ put }} from '{spec}';\nfunction send(x) {{ put(); x.put(); }}"),
        )
        .unwrap();
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
        let all = calls(&facts, "send");
        let confirmed: Vec<_> = all
            .iter()
            .filter(|c| c["evidence"]["confidence"] == "static")
            .collect();
        assert_eq!(confirmed.len(), 1, "{ext} {all:?}");
        assert_eq!(
            confirmed[0]["to"]["id"],
            format!("function:dep.{ext}:put:2")
        );
        assert!(all
            .iter()
            .any(|c| c["to"]["kind"] == "method" && c["evidence"]["confidence"] == "heuristic"));
        assert_eq!(
            facts
                .path("send", &format!("method:dep.{ext}:put:1"), None)
                .unwrap()["status"],
            "no_static_path"
        );
    }
}

#[test]
fn named_import_rechecks_exports_and_siblings_after_restart() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let target = root.path().join("dep.ts");
    let caller = root.path().join("use.ts");
    let source = "export function put() {}";
    fs::write(
        &caller,
        "import { put } from './dep'; function send() { put() }",
    )
    .unwrap();
    fs::write(&target, source).unwrap();
    let check = |expected| {
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
        let all = calls(&facts, "send");
        assert_eq!(
            all.iter().any(|v| v["evidence"]["confidence"] == "static"),
            expected,
            "{all:?}"
        );
        if expected {
            assert_eq!(all[0]["to"]["evidence"]["file_path"], "dep.ts");
        }
    };
    check(true);
    for edited in [
        "function put() {}",
        "export default function put() {}",
        "export function put() {} put = other;",
    ] {
        fs::write(&target, edited).unwrap();
        check(false);
        fs::write(&target, source).unwrap();
        check(true);
    }
    for sibling in ["dep.js", "dep.tsx", "dep.d.ts"] {
        let path = root.path().join(sibling);
        fs::write(&path, "").unwrap();
        check(false);
        fs::remove_file(&path).unwrap();
        check(true);
    }
    fs::write(root.path().join("wrong.ts"), source).unwrap();
    check(true);
    fs::remove_file(target).unwrap();
    check(false);
}

#[test]
fn shadowed_or_non_value_imports_cannot_confirm_a_matching_global() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::write(root.path().join("dep.ts"), "export function put() {}").unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    for source in [
        "import { put } from './dep'; function send(put: any) { put() }",
        "import { put } from './dep'; function send() { {put(); const put = other;} }",
        "import { put } from './dep'; function send({put}) { put() }",
        "import { put } from './dep'; function send() { const put = other; put() }",
        "import { put } from './dep'; function send() { let p\\u0075t = other; put() }",
        "import { type put } from './dep'; function send() { put() }",
        "import type { put } from './dep'; function send() { put() }",
        "import { other as put } from './dep'; function send() { put() }",
        "import { put } from './absent'; function send() { put() }",
    ] {
        fs::write(root.path().join("app.ts"), source).unwrap();
        let all = calls(&facts, "send");
        assert!(
            !all.iter().any(|e| e["evidence"]["confidence"] == "static"),
            "{source} {all:?}"
        );
    }
}

#[test]
fn direct_imports_allow_read_only_uses_and_do_not_erase_barrel_resolution() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    for (target, decl) in [
        (
            "dep.ts",
            "export function put(x:string):string;\nexport function put(x:any){return x}",
        ),
        ("dep.ts", "export const put = (x:any) => x"),
        ("dep.js", "export const put = function(x){return x}"),
        ("dep.mjs", "export function put(){}; export const f = put"),
    ] {
        fs::write(root.path().join(target), decl).unwrap();
        let spec = if target == "dep.ts" { "dep.js" } else { target };
        fs::write(root.path().join("app.ts"),format!("import {{put}} from './{spec}'; function send(xs:any[]) {{ xs.map(put); put('x') }}")).unwrap();
        let all = calls(&facts, "send");
        assert_eq!(all.len(), 1, "{target} {all:?}");
        assert_eq!(all[0]["evidence"]["confidence"], "static");
        assert_eq!(all[0]["to"]["evidence"]["file_path"], target);
        fs::remove_file(root.path().join(target)).unwrap();
    }
    fs::write(root.path().join("dep.ts"), "export function put() {}").unwrap();
    fs::write(root.path().join("index.ts"), "export { put } from './dep'").unwrap();
    fs::write(
        root.path().join("app.ts"),
        "import { put } from './index'; function send(){ put() }",
    )
    .unwrap();
    let all = calls(&facts, "send");
    assert_eq!(all[0]["to"]["id"], "function:dep.ts:put:1");
    assert!(all[0].get("receiver_binding").is_none());
}

#[test]
fn double_extension_is_never_redirected_to_a_shorter_javascript_path() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    for f in ["dep.js", "dep.js.js"] {
        fs::write(root.path().join(f), "export function put(){}").unwrap();
    }
    fs::write(
        root.path().join("app.ts"),
        "import { put } from './dep.js.js'; function send() { put() }",
    )
    .unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    assert_eq!(
        facts.path("send", "function:dep.js:put:1", None).unwrap()["status"],
        "no_static_path"
    );
}

#[test]
fn unindexed_sibling_veto_is_reversible_without_rebuilding_the_database() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::write(root.path().join("dep.ts"), "export function put(){}").unwrap();
    fs::write(
        root.path().join("app.ts"),
        "import { put } from './dep'; function send(){put()}",
    )
    .unwrap();
    let sibling = root.path().join("dep.js");
    let check = |expected| {
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
        assert_eq!(
            facts.path("send", "function:dep.ts:put:1", None).unwrap()["status"],
            expected
        );
    };
    check("ok");
    fs::write(&sibling, vec![b' '; 2 * 1024 * 1024 + 1]).unwrap();
    check("no_static_path");
    fs::remove_file(&sibling).unwrap();
    check("ok");
}

#[test]
fn unrelated_nested_shadow_does_not_veto_an_outer_import() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::write(root.path().join("dep.ts"), "export function put() {}").unwrap();
    fs::write(root.path().join("app.ts"),"import { put } from './dep'; function send() { const f=(put:boolean)=>!put; {const put=1; if(put) f(false)} put() }").unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    assert_eq!(
        facts.path("send", "function:dep.ts:put:1", None).unwrap()["status"],
        "ok"
    );
}

#[test]
fn renamed_import_keeps_its_own_binding_outside_shadowing_scopes() {
    for (ext, spec) in [("ts", "./dep"), ("js", "./dep.js")] {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let dep = root.path().join(format!("dep.{ext}"));
        fs::write(&dep, "export function put() {}").unwrap();
        fs::write(root.path().join(format!("app.{ext}")),format!(
            "import {{ put as run }} from '{spec}'\nfunction send() {{ run() }}\nfunction blocked(run) {{ run() }}\nfunction mixed() {{ run(); {{ const run = x; run() }} }}\nfunction other() {{ obj.run() }}"
        )).unwrap();
        fs::write(
            root.path().join("unrelated.ts"),
            "export function run() {}\nexport function put() {}",
        )
        .unwrap();
        let check = |at: Option<usize>| {
            let facts =
                CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off)
                    .unwrap();
            for name in ["send", "blocked", "mixed", "other"] {
                let a = facts.expand(name, None, Some(20)).unwrap();
                let got: Vec<_> = a["callees"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|c| c["evidence"]["confidence"] == "static")
                    .map(|c| c["to"]["id"].as_str().unwrap().to_string())
                    .collect();
                // Both calls are on line four. The inner declaration only
                // shadows the second token, never the outer invocation.
                if name == "mixed" && at.is_some() {
                    let sites: Vec<_> = a["callees"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|c| c["evidence"]["confidence"] == "static")
                        .map(|c| c["call_position"].as_str().unwrap())
                        .collect();
                    assert_eq!(sites, ["4:19"]);
                }
                let want: Vec<_> = at
                    .filter(|_| matches!(name, "send" | "mixed"))
                    .map(|line| format!("function:dep.{ext}:put:{line}"))
                    .into_iter()
                    .collect();
                assert_eq!(got, want, "{ext} {name}");
            }
        };
        check(Some(1));
        fs::write(&dep, "function put() {}").unwrap();
        check(None);
        fs::write(&dep, "\nexport function put() {}").unwrap();
        check(Some(2));
        fs::remove_file(&dep).unwrap();
        check(None);
        fs::write(&dep, "export function put() {}").unwrap();
        check(Some(1));
    }
}

#[test]
fn alias_cannot_fall_back_to_an_unrelated_global_or_barrel() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::write(root.path().join("dep.ts"), "export { put } from './other'").unwrap();
    fs::write(
        root.path().join("other.ts"),
        "export function put() {}\nexport function run() {}",
    )
    .unwrap();
    fs::write(
        root.path().join("app.ts"),
        "import { put as run } from './dep'\nfunction send() { run() }",
    )
    .unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let a = facts.expand("send", None, Some(20)).unwrap();
    assert!(a["callees"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["evidence"]["confidence"] != "static"));
}

#[test]
fn commonjs_shorthand_must_export_the_local_function_unchanged() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::write(
        root.path().join("app.mjs"),
        "import { put } from './dep.js'\nfunction send() { put() }",
    )
    .unwrap();
    fs::write(root.path().join("other.js"), "function put() {}").unwrap();
    for (expected, assignment) in [
        (true, "module.exports = { put }"),
        (false, "module.exports = { put: other }"),
        (false, "module.exports = { put, ...other }"),
        (
            false,
            "module.exports = { put }; module.exports.put = other",
        ),
        (false, "module.exports = { put }; module.exports = {}"),
        (false, "module.exports = { put }; exports.put = other"),
        (false, "const module = obj; module.exports = { put }"),
        (false, "put = other; module.exports = { put }"),
        (false, "function inner(module) { module.exports = { put } }"),
        (false, "module.exports = { put, put: other }"),
        (true, "module.exports = { put, setting: Object.freeze([]) }"),
    ] {
        fs::write(
            root.path().join("dep.js"),
            format!("function put() {{}}\n{assignment}"),
        )
        .unwrap();
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
        let got: Vec<_> = calls(&facts, "send")
            .into_iter()
            .filter(|e| e["evidence"]["confidence"] == "static")
            .map(|e| e["to"]["id"].as_str().unwrap().to_string())
            .collect();
        let want: Vec<_> = expected
            .then_some(String::from("function:dep.js:put:1"))
            .into_iter()
            .collect();
        assert_eq!(got, want, "{assignment}");
    }
}

#[test]
fn separate_export_function_cannot_swallow_expression_method_hints() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let check = |prefix: &str, suffix: &str, want: bool| {
        let source=format!("{prefix}\ninternal.Helper=class {{\n select(x){{ return this.select(x) }}\n map(x){{ return this.select(x) }}\n}};{suffix}");
        fs::write(root.path().join("index.js"), &source).unwrap();
        let query = |symbol: &str| {
            f.impact(ImpactOptions {
                symbol,
                file_path: Some("index.js"),
                max_depth: Some(1),
                limit: Some(12),
            })
            .unwrap()
        };
        let id = "method:index.js:select:3";
        let pg = query(id);
        let rows = pg["review"]["sites"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        assert_eq!(rows.len(), usize::from(want) * 2, "{source} {pg}");
        assert_eq!(pg["affected"], serde_json::json!([]));
        if want {
            let amb = query("select");
            assert_eq!(amb["status"], "ambiguous");
            let all = amb["conditional_calls"]["sites"]
                .as_array()
                .unwrap_or_else(|| panic!("{amb}"));
            assert_eq!(all.len(), 2);
            assert!(all
                .iter()
                .all(|r| r["target_id"] == id && r["evidence"]["confidence"] == "conditional"));
            assert_eq!(
                query("method:index.js:select:1")["review"]["sites"]
                    .as_array()
                    .map_or(0, Vec::len),
                0
            );
            assert_eq!(f.path("map", id, None).unwrap()["status"], "no_static_path");
        }
    };
    let export = "exports.select=function(x){return x};";
    check(export, "", true);
    check("exports.select = (x)=>x;", "", true);
    for suffix in [
        "fake.select=replace",
        "module.exports=other",
        "exports=other",
        "patch(exports)",
        "function nested(exports){}",
        "exports.select=other",
        "const instance=exports",
        "function changed(){return eval(code)}",
        "Object.defineProperty(other,'select',{value:other})",
    ] {
        check(export, suffix, false);
    }
    for pre in [
        "let exports=inst;exports.select=()=>1;",
        "exports.select=other;",
        "other.select=()=>1;",
        "function install(){exports.select=()=>1}",
        "exports['select']=()=>1;",
        "exports.select=exports.get;",
    ] {
        check(pre, "", false);
    }
}

#[test]
fn expression_receivers_stay_on_their_own_class_and_never_expand() {
    for path in ["panel.js", "panel.ts", "panel.tsx"] {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let src = r#"const Panel = class {
    put() {}
    constructor() { this.put(); }
    work(other) {
        other.put(); this.put();
        list.forEach(() => this.put());
        function nested() { this.put() }
        const obj = {work() { this.put() }};
        this.put?.(); this?.put();
        class Inner { work() { this.put() } }
        const Other = class {
           put() {}
           read() { this.put() }
        }
    }
    static work() { this.put() }
};
const make = () => class extends Parent {
    put() {}
    take() { this.put() }
};
"#;
        let file = root.path().join(path);
        fs::write(&file, src).unwrap();
        let f =
            CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
        let id = |line| format!("method:{path}:put:{line}");
        let read = |line, limit| {
            f.impact(ImpactOptions {
                symbol: &id(line),
                file_path: None,
                max_depth: Some(2),
                limit: Some(limit),
            })
            .unwrap()
        };
        let page = read(2, 20);
        assert_eq!(page["affected"], serde_json::json!([]));
        assert_eq!(page["tests"], serde_json::json!([]));
        let rows = page["review"]["sites"]
            .as_array()
            .unwrap_or_else(|| panic!("{page}"));
        assert_eq!(rows.len(), 3, "{page}");
        assert_eq!(
            rows.iter()
                .map(|x| x["evidence"]["start_line"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            [3, 5, 6]
        );
        for row in rows {
            assert_eq!(row["match_kind"], "lexical_this");
            assert_eq!(row["evidence"]["confidence"], "conditional");
            assert_eq!(row["receiver_line"], 1);
            assert_eq!(
                row["receiver_binding"],
                "this inside the same class expression"
            );
            assert_eq!(row["evidence"]["source_hash"].as_str().unwrap().len(), 64);
        }
        assert_eq!(read(2, 1)["review"]["truncated"], true);
        for (line, owner) in [(12, 11), (19, 18)] {
            let page = read(line, 20);
            let rows = page["review"]["sites"]
                .as_array()
                .unwrap_or_else(|| panic!("{page}"));
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["receiver_line"], owner);
            assert_eq!(rows[0]["evidence"]["start_line"], line + 1);
            assert_eq!(page["affected"], serde_json::json!([]));
            assert_eq!(page["tests"], serde_json::json!([]));
        }
        let ambiguous = f
            .impact(ImpactOptions {
                symbol: "put",
                file_path: Some(path),
                max_depth: Some(1),
                limit: Some(20),
            })
            .unwrap();
        assert_eq!(ambiguous["status"], "ambiguous", "{ambiguous}");
        let rows = ambiguous["conditional_calls"]["sites"]
            .as_array()
            .unwrap_or_else(|| panic!("{ambiguous}"));
        assert_eq!(rows.len(), 5);
        for (decl, owner, count) in [(2, 1, 3), (12, 11, 1), (19, 18, 1)] {
            assert_eq!(
                rows.iter()
                    .filter(|r| r["target_id"] == id(decl) && r["receiver_line"] == owner)
                    .count(),
                count
            );
        }
        for edit in [
            "this.put=other.fn",
            "Object.defineProperty(this,'put',{value:other.fn})",
            "delete this.put",
            "this['put']++",
        ] {
            fs::write(&file, src.replace("other.put();", &format!("{edit};"))).unwrap();
            let pg = read(2, 20);
            assert!(
                pg["review"]["sites"].as_array().is_none_or(Vec::is_empty),
                "{edit} {pg}"
            );
        }
        fs::write(&file, src).unwrap();
        assert_eq!(read(2, 20)["review"]["sites"].as_array().unwrap().len(), 3);
        for def in [
            "get put(){return replacement}",
            "static put(){}",
            "put() {}\n put() {}",
        ] {
            fs::write(&file, src.replacen("put() {}", def, 1)).unwrap();
            let pg = read(2, 20);
            assert!(
                pg["review"]["sites"].as_array().is_none_or(Vec::is_empty),
                "{def} {pg}"
            );
        }
    }
}

#[test]
fn lexical_this_is_conditional_even_with_coincident_receivers_and_dynamic_writes() {
    for path in ["ui.ts", "ui.js", "ui.tsx"] {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let src = r#"class A {
    put() {}
    run(other, key) {
        this[key] = other.fn;
        other.put(); this.put();
        sequence.map(() => this.put());
        function cb() { this.put(); }
        const obj = {nested() { this.put(); }};
    }
    static send() { this.put(); }
}
class B {
    put() {}
    take() { this.put(); }
}
"#;
        let file = root.path().join(path);
        fs::write(&file, src).unwrap();
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
        let page = |line, limit| {
            facts
                .impact(ImpactOptions {
                    symbol: &format!("method:{path}:put:{line}"),
                    file_path: None,
                    max_depth: Some(1),
                    limit: Some(limit),
                })
                .unwrap()
        };
        let a = page(2, 20);
        assert_eq!(a["affected"], serde_json::json!([]));
        assert_eq!(a["tests"], serde_json::json!([]));
        let rows = a["review"]["sites"]
            .as_array()
            .unwrap_or_else(|| panic!("{a}"));
        assert_eq!(rows.len(), 2, "{a}");
        assert_eq!(rows[0]["call_position"], "5:26");
        assert_eq!(rows[1]["call_position"], "6:32");
        for x in rows {
            assert_eq!(x["match_kind"], "lexical_this");
            assert_eq!(x["evidence"]["confidence"], "conditional");
            assert_eq!(x["evidence"]["source_hash"].as_str().unwrap().len(), 64);
        }
        assert_eq!(page(2, 1)["review"]["truncated"], true);
        assert_eq!(
            page(13, 20)["review"]["sites"][0]["evidence"]["start_line"],
            14
        );
        for mutation in [
            "this.put = other.fn",
            "this['put'] = other.fn",
            "Object.defineProperty(this,'put',{value:other.fn})",
            "Object.assign(this,{put:other.fn})",
        ] {
            fs::write(&file, src.replace("this[key] = other.fn", mutation)).unwrap();
            let changed = page(2, 20);
            assert!(
                changed["review"]["sites"].is_null(),
                "{mutation}: {changed}"
            );
        }
    }
}

#[test]
fn singleton_imports_rebind_both_modules_without_guessing_static_methods() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let target = root.path().join("client.ts");
    let bridge = root.path().join("store.ts");
    let caller = root.path().join("call.ts");
    let source = "export class Client {\n    put() {}\n    static put() {}\n}";
    let store="import {Client as Owner} from './client';\n/** global */\nexport const storage = new Owner();";
    let app="import {storage as db} from './store.js';\nfunction use(other:any) {\n    other.put(); db.put();\n}";
    fs::write(&target, source).unwrap();
    fs::write(&bridge, store).unwrap();
    fs::write(&caller, app).unwrap();
    fs::write(
        root.path().join("other.ts"),
        "export class Other { put() {} }",
    )
    .unwrap();
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let check = |f: &CodeFacts, want: bool| {
        let edges = calls(f, "use");
        let bound: Vec<_> = edges
            .iter()
            .filter(|e| e["evidence"]["confidence"] == "static")
            .collect();
        assert_eq!(bound.len(), usize::from(want), "{edges:?}");
        if want {
            assert_eq!(bound[0]["to"]["id"], "method:client.ts:put:2");
            assert_eq!(bound[0]["call_position"], "3:20");
            assert_eq!(bound[0]["receiver_binding"], "typescript_imported_instance");
        }
    };
    let facts = open();
    check(&facts, true);
    for x in [
        store.replace("import {", "import type {"),
        store.replace("Client as", "Other as"),
        store.replace("const", "let"),
        store.replace("new Owner()", "new Owner(other)"),
        store.replace("new Owner()", "new Missing()"),
        store.replace("storage =", "storage: any ="),
        format!("{store}\nstorage.put = replacement;"),
        format!("{store}\nexport {{storage as next}};"),
    ] {
        fs::write(&bridge, x).unwrap();
        check(&facts, false);
        fs::write(&bridge, store).unwrap();
        check(&facts, true);
    }
    for x in [
        source.replace("    put() {}", "    get put() {return cb;}"),
        source.replace("    put() {}", "    put = cb;"),
        source.replace("export class Client", "export class Different"),
        source.replace("export class Client", "export default class Client"),
        format!("{source}\nClient.prototype.put = other;"),
        source.replace(
            "    put() {}",
            "    constructor() {return replacement;}\n    put() {}",
        ),
    ] {
        fs::write(&target, x).unwrap();
        check(&facts, false);
    }
    fs::write(&target, source).unwrap();
    for x in [
        app.replace("other:any", "other:any,db:any"),
        app.replace("db.put()", "db.put = fn;db.put()"),
        app.replace("db.put()", "mutable(db);db.put()"),
        app.replace("import {", "import type {"),
        app.replace("storage as", "other as"),
    ] {
        fs::write(&caller, x).unwrap();
        check(&facts, false);
    }
    fs::write(&caller, app).unwrap();
    check(&facts, true);
    for sibling in ["store.js", "client.js", "client.tsx"] {
        let other = root.path().join(sibling);
        fs::write(&other, "").unwrap();
        check(&facts, false);
        fs::remove_file(&other).unwrap();
        check(&facts, true);
    }
    drop(facts);
    fs::write(&bridge, store.replace("Client as", "Other as")).unwrap();
    check(&open(), false);
    fs::write(&bridge, store).unwrap();
    check(&open(), true);
}

#[test]
fn jsdoc_for_a_same_class_parameter_is_review_only_and_tracks_source_edits() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("help.js");
    let src = r#"class Help {
  pad() {}
  /**
   * @param {Command} cmd
   * @param {Help} helper
   */

  render(cmd, helper) {
    const width = helper.pad();
    return cmd.map(() => helper.pad());
  }
}
class Command { pad() {} }
"#;
    fs::write(&file, src).unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let page = |id| {
        facts
            .impact(ImpactOptions {
                symbol: id,
                file_path: None,
                max_depth: Some(1),
                limit: Some(10),
            })
            .unwrap()
    };
    let id = "method:help.js:pad:2";
    let a = page(id);
    assert_eq!(a["affected"], serde_json::json!([]));
    assert_eq!(a["tests"], serde_json::json!([]));
    let sites = a["review"]["sites"]
        .as_array()
        .unwrap_or_else(|| panic!("{a}"));
    assert_eq!(sites.len(), 2);
    for (n, site) in sites.iter().enumerate() {
        assert_eq!(site["match_kind"], "jsdoc_parameter");
        assert_eq!(site["receiver_line"], 5);
        assert_eq!(site["evidence"]["start_line"], n + 9);
        assert_eq!(site["evidence"]["confidence"], "conditional");
    }
    assert!(page("method:help.js:pad:13")["review"]["sites"].is_null());
    for changed in [
        src.replace("{Help}", "{Command}"),
        src.replace("@param {Command} cmd", "@param {Command} helper"),
        src.replace("/**", "/*"),
        src.replace("() =>", "(helper) =>"),
        src.replace("const width", "helper = cmd; const width"),
        src.replace("const width", "({helper} = cmd); const width"),
        src.replace("const width", "helper.pad=cmd.pad; const width"),
        src.replace("render(cmd, helper)", "render(cmd, other)"),
        src.replace("render(cmd, helper)", "static render(cmd, helper)"),
    ] {
        fs::write(&file, &changed).unwrap();
        let b = page(id);
        assert!(b["review"]["sites"].is_null(), "{changed}: {b}");
    }
}

#[test]
fn local_class_symbol_keys_must_survive_every_reexport_and_rebind() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = |name: &str, body: &str| fs::write(root.path().join(name), body).unwrap();
    let app = r#"import {key as k} from "./all";
export function factory() {
    class Left extends Map {
        [k]: boolean;
        constructor(){ super(); this[k]=true; }
        put(x: number) {}
        send(){ this.put(1); return () => this.put(2); }
    }
    class Right extends Set {
        [k]: boolean;
        put(x: number) {}
        send(){ this.put(3); }
    }
    return new Left();
}
"#;
    let symbols = r#"export const key: unique symbol = Symbol.for("key")"#;
    let barrel = r#"export * from "./keys"; export * from "./other";"#;
    let other = "export const alt=1;";
    file("app.ts", app);
    file("keys.ts", symbols);
    file("all.ts", barrel);
    file("other.ts", other);
    file("decoy.ts", "export class Decoy {put() {}}");
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let check = |facts: &CodeFacts, expected: usize| {
        let mut n = 0;
        for (src, target, add) in [(7, 6, 2), (12, 11, 1)] {
            let page = facts
                .expand(&format!("method:app.ts:send:{src}"), None, Some(50))
                .unwrap();
            let got: Vec<_> = page["callees"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["to"]["name"] == "put" && e["evidence"]["confidence"] == "static")
                .collect();
            for e in &got {
                assert_eq!(e["to"]["id"], format!("method:app.ts:put:{target}"));
                assert_eq!(e["evidence"]["start_line"], src);
                assert_eq!(e["receiver_binding"], "typescript_local_symbol_class");
            }
            assert_eq!(got.len(), if expected == 0 { 0 } else { add }, "{page}");
            n += got.len();
        }
        assert_eq!(n, expected);
    };
    let f = open();
    check(&f, 3);
    for code in [
        "export const key='put';",
        "export const key: unique symbol=custom();",
        "export const key=Symbol(); function Symbol(){return 'put'}",
        "export let key=Symbol()",
        "export const key=Symbol(); export function key(){}",
        "export const key=Symbol(); export const key='put';",
        "export const key=Symbol(); globalThis.Symbol = replace",
        "export const key=Symbol(); Symbol = replace",
        "export const key=Symbol.for('key');Symbol.for=replace",
    ] {
        file("keys.ts", code);
        check(&f, 0);
    }
    file("keys.ts", symbols);
    check(&f, 3);
    for alt in [
        "export const key='put'",
        "export const key='put'; export interface X {",
        "export const x=1; export * from './evil'; export interface X {",
        "export/* skip */ * from './evil'; export interface X {",
        "export const k\\u0065y='put'; export interface X {",
        "module.exports = this; export interface X {",
    ] {
        file("other.ts", alt);
        check(&f, 0);
    }
    file("other.ts", "export interface X {");
    check(&f, 3);
    file("other.ts", other);
    check(&f, 3);
    file("keys.js", "export const key='put'");
    check(&f, 0);
    fs::remove_file(root.path().join("keys.js")).unwrap();
    check(&f, 3);
    file("all.ts", "export * from './other';");
    check(&f, 0);
    file("all.ts", barrel);
    // Escaping one constructor cannot change the other declaration.
    file(
        "app.ts",
        &app.replace("return new Left()", "instrument(Left);return new Left()"),
    );
    let left = f.expand("method:app.ts:send:7", None, Some(50)).unwrap();
    assert!(!left["callees"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["to"]["name"] == "put" && e["evidence"]["confidence"] == "static"));
    let right = f.expand("method:app.ts:send:12", None, Some(50)).unwrap();
    assert!(right["callees"]
        .as_array()
        .unwrap()
        .iter()
        .any(
            |e| e["to"]["id"] == "method:app.ts:put:11" && e["evidence"]["confidence"] == "static"
        ));
    for code in [
        app.replace("factory()", "factory(k)"),
        app.replace("this[k]", "this[unknown]"),
        app.replace("this[k]=true", "this.put=cb"),
        app.replace(
            "return new Left()",
            "class Child extends Left {} return new Left()",
        ),
        app.replace(
            "return new Left()",
            "instrument(Left, Right);return new Left()",
        ),
        app.replace(
            "return new Left()",
            "Object.assign(Left.prototype,d);return new Left()",
        ),
        app.replace("class Left", "@decorate class Left"),
        app.replace("import {key", "import type {key"),
        app.replace("class Left", "const Map = fake; class Left"),
    ] {
        file("app.ts", &code);
        check(&f, 0);
    }
    file("app.ts", app);
    drop(f);
    check(&open(), 3);
    fs::remove_file(root.path().join("keys.ts")).unwrap();
    check(&open(), 0);
}

#[test]
fn stable_method_ids_do_not_hide_receiver_changes_in_unchanged_callers() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let source = root.path().join("api.ts");
    let body = "export class API { run(){ return 1 } }\n";
    fs::write(&source, body).unwrap();
    fs::write(
        root.path().join("db.ts"),
        "import { API } from './api'; export const db = new API();\n",
    )
    .unwrap();
    fs::write(
        root.path().join("use.ts"),
        "import { db } from './db'; export function caller(){return db.run()}\n",
    )
    .unwrap();
    let db = state.path().join("db");
    let open = || CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    let check = |f: &CodeFacts, present: bool| {
        let r = f
            .impact(ImpactOptions {
                symbol: "method:api.ts:run:1",
                file_path: None,
                max_depth: Some(1),
                limit: None,
            })
            .unwrap();
        assert_eq!(r["status"], "ok", "{r}");
        assert_eq!(
            r["affected"]
                .as_array()
                .unwrap()
                .iter()
                .any(|x| x["symbol"]["name"] == "caller" && x["witness"]["kind"] == "calls"),
            present,
            "{r}"
        );
        r["freshness"]["generation"].as_u64().unwrap()
    };
    let f = open();
    let mut g = check(&f, true);
    let stamp = fs::metadata(&source).unwrap().modified().unwrap();
    for (extra, expected) in [
        ("//API.prototype.run = override;\n", true),
        ("  API.prototype.run = override;\n", false),
        ("//API.prototype.run = override;\n", true),
    ] {
        fs::write(&source, format!("{body}{extra}")).unwrap();
        fs::File::options()
            .write(true)
            .open(&source)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        let current = check(&f, expected);
        assert!(current > g);
        g = current;
        assert_eq!(check(&open(), expected), g);
    }
    fs::write(&source, body.replace('1', "2")).unwrap();
    assert!(check(&f, true) > g);
}
#[test]
fn parameter_properties_shadow_only_their_own_instance_slot() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = root.path().join("box.ts");
    let src = r#"export class A {
    constructor(private readonly parent?: A) {}
    put() {}
    send() { this.put(); this.parent?.put(); }
}
export class B {
    constructor(public put: () => void) {}
    invoke() { this.put(); }
}"#;
    fs::write(&path, src).unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let slots = |f: &CodeFacts, name: &str| {
        calls(f, name)
            .into_iter()
            .filter(|c| c["evidence"]["confidence"] == "static")
            .map(|c| {
                (
                    c["call_position"].as_str().unwrap().to_owned(),
                    c["to"]["id"].as_str().unwrap().to_owned(),
                )
            })
            .collect::<Vec<_>>()
    };
    let ok = vec![("4:18".to_owned(), "method:box.ts:put:3".to_owned())];
    assert_eq!(slots(&facts, "send"), ok);
    assert!(slots(&facts, "invoke").is_empty());
    for changed in [
        src.replace("private readonly parent?", "public put"),
        src.replace("private readonly parent?", "protected override put"),
        src.replace("private readonly parent?", "private __proto__"),
        src.replace("private readonly parent?", "private p\\u0075t"),
        src.replace("private readonly parent?", "@inject private parent"),
        src.replace(
            "this.put(); this.parent",
            "this[k] = cb; this.put(); this.parent",
        ),
        format!("{src}\nA.prototype.put=cb;"),
        format!("{src}\nclass Derived extends A {{ put() {{}} }}"),
    ] {
        fs::write(&path, &changed).unwrap();
        assert!(slots(&facts, "send").is_empty(), "{changed}");
        fs::write(&path, src).unwrap();
        assert_eq!(slots(&facts, "send"), ok);
    }
    drop(facts);
    let reopened =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    assert_eq!(slots(&reopened, "send"), ok);
}

#[test]
fn parameter_properties_do_not_disable_an_unrelated_own_method() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = root.path().join("bag.ts");
    let src =
        "class Bag { constructor(public readonly size: number){} put(){} send(){this.put();} }";
    fs::write(&path, src).unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let edge = &calls(&f, "send")[0];
    assert_eq!(edge["evidence"]["confidence"], "static");
    assert_eq!(edge["receiver_binding"], "typescript_this");
    fs::write(&path, src.replace("size", "put")).unwrap();
    assert!(calls(&f, "send")
        .iter()
        .all(|e| e["evidence"]["confidence"] != "static"));
}
#[test]
fn well_known_symbol_slots_do_not_replace_named_typescript_methods() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = root.path().join("iter.ts");
    let src = r#"export class A {
    constructor(readonly value: number) {}
    put() {}
    send() { this.put(); }
    *[Symbol.iterator]() { yield this.value; }
}
export class B {
    put() {}
    other() { this.put(); }
    [Symbol.toStringTag]() { return "B"; }
}"#;
    fs::write(&path, src).unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let static_id = |name: &str| {
        calls(&facts, name)
            .into_iter()
            .filter(|c| c["evidence"]["confidence"] == "static")
            .map(|c| c["to"]["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(static_id("send"), ["method:iter.ts:put:3"]);
    assert_eq!(static_id("other"), ["method:iter.ts:put:8"]);
    for changed in [
        src.replace("Symbol.iterator", "key"),
        src.replace("Symbol.iterator", "'put'"),
        format!("const Symbol = {{iterator:'put'}};\n{src}"),
        format!("import {{Symbol}} from './shadow';\n{src}"),
        format!("{src}\nSymbol.iterator='put';"),
        format!("{src}\nglobalThis.Symbol={{iterator:'put'}};"),
        format!("{src}\nclass Child extends A {{ put(){{}} }}"),
    ] {
        fs::write(&path, &changed).unwrap();
        assert!(static_id("send").is_empty(), "{changed}");
        fs::write(&path, src).unwrap();
        assert_eq!(static_id("send"), ["method:iter.ts:put:3"]);
    }
}
#[test]
fn read_only_metadata_does_not_invalidate_self_calls() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = root.path().join("bag.ts");
    let src = r#"export class Bag {
    constructor(private config: object) {}
    put() {}
    send(x: object) { const v=(Reflect as any).getMetadata("x", x); this.put(); }
}"#;
    fs::write(&path, src).unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let check = |s: &str, expected: bool| {
        fs::write(&path, s).unwrap();
        assert_eq!(
            calls(&f, "send")
                .iter()
                .any(|c| c["evidence"]["confidence"] == "static"),
            expected,
            "{s}"
        );
    };
    check(src, true);
    check(
        &src.replace("(Reflect as any).getMetadata", "Reflect.getOwnMetadata"),
        true,
    );
    for changed in [
        src.replace("getMetadata", "defineProperty"),
        src.replace("(Reflect as any).getMetadata", "Reflect['getMetadata']"),
        src.replace("(Reflect as any).getMetadata", "Reflect.getMetadata.call"),
        src.replace("x: object", "x: object,Reflect:any"),
        src.replace("this.put();", "Reflect.set(this,'put',fn); this.put();"),
        src.replace(
            "this.put();",
            "const set=Reflect.set; set(this,'put',fn); this.put();",
        ),
        src.replace("this.put();", "this[key]=other; this.put();"),
        format!("{src}\nObject.assign(Bag.prototype, methods);"),
    ] {
        check(&changed, false);
    }
}

#[test]
fn abstract_base_can_only_confirm_implemented_private_self_calls() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = root.path().join("base.ts");
    let src = r#"export default abstract class Base<T> {
    private put(value:T) {}
    send(value:T) { this.put(value); }
}"#;
    fs::write(&path, src).unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let check = |s: &str, expected: bool| {
        fs::write(&path, s).unwrap();
        assert_eq!(
            calls(&f, "send")
                .iter()
                .any(|c| c["evidence"]["confidence"] == "static"),
            expected,
            "{s}"
        );
    };
    check(src, true);
    for changed in [
        src.replace("private put", "protected put"),
        src.replace("private put", "public put"),
        src.replace("private put", "@decorator private put"),
        src.replace("private put(value:T) {}", "abstract put(value:T): void;"),
        format!("{src}\nBase.prototype.put = fn;"),
    ] {
        check(&changed, false);
    }
    check(src, true);
    let other = root.path().join("other.ts");
    fs::write(&other, "class Other { put(){} }").unwrap();
    check(src, false);
}
#[test]
fn commonjs_symbol_writes_require_both_bindings_and_survive_restarts() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let db = state.path().join("db");
    let put = |name: &str, s: &str| fs::write(root.path().join(name), s).unwrap();
    let check = |f: &CodeFacts, want: bool| {
        let edges = calls(f, "send");
        let confirmed: Vec<_> = edges
            .iter()
            .filter(|c| c["evidence"]["confidence"] == "static")
            .collect();
        assert_eq!(confirmed.len(), usize::from(want), "{edges:?}");
        if want {
            assert_eq!(confirmed[0]["to"]["id"], "method:stream.js:put:5");
            assert_eq!(confirmed[0]["call_position"], "6:17");
            assert_eq!(confirmed[0]["receiver_binding"], "javascript_this");
        }
    };
    let src = r#"const { Writable } = require('node:stream');
const { slot, flag } = require('./keys');
class Sink extends Writable {
  constructor(){ super(); this[slot]=undefined; this.data=[]; }
  put() {}
  send(x) { this.put(); this.data[0]=x; const err = new Error(); err[flag]=1; }
}
module.exports=Sink;"#;
    let good = "module.exports = { slot: Symbol('slot'), flag: Symbol('flag'), count: 2 };";
    put("stream.js", src);
    let open = || CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    let f = open();
    check(&f, false);
    put("keys.js", good);
    check(&f, true);
    for changed in [
        good.replace("Symbol('slot')", "'put'"),
        good.replace("Symbol('flag')", "'put'"),
        good.replace("count: 2", "...other"),
        good.replace("count: 2", "slot:'put'"),
        good.replace("count: 2", "[key]:'put'"),
        good.replace("count: 2", "__proto__: other"),
        format!("const Symbol=()=> 'put'; {good}"),
        format!("{good}\nmodule.exports.slot='put';"),
        format!("{good}\nexports.slot='put';"),
        format!("function outer(module){{ {good} }}"),
        String::new(),
    ] {
        put("keys.js", &changed);
        check(&f, false);
        put("keys.js", good);
        check(&f, true);
    }
    for name in ["keys.ts", "keys", "keys.jsx"] {
        put(name, "module.exports = {slot:'put'};");
        check(&f, false);
        fs::remove_file(root.path().join(name)).unwrap();
        check(&f, true);
    }
    put(
        "other.js",
        "const keys = require('./keys'); keys.slot='put';",
    );
    check(&f, false);
    put("other.js", "const { slot } = require('./keys');");
    check(&f, true);
    put("other.js", "class Test extends Sink { put(){} }");
    check(&f, false);
    put("other.js", "class Test {}");
    check(&f, true);
    drop(f);
    put("keys.js", &good.replace("Symbol('slot')", "'put'"));
    check(&open(), false);
    put("keys.js", good);
    check(&open(), true);
    fs::remove_file(root.path().join("keys.js")).unwrap();
    check(&open(), false);
}

#[test]
fn computed_javascript_writes_never_prove_an_unknown_key_or_receiver() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = root.path().join("stream.js");
    let src = r#"const { Writable } = require('stream');
const { slot } = require('./keys');
class Worker extends Writable {
  put(){}
  send(x){ this[slot]=x; this.put(); }
}"#;
    fs::write(
        root.path().join("keys.js"),
        "module.exports={slot:Symbol('slot')}",
    )
    .unwrap();
    fs::write(&path, src).unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let check = |s: &str, want: bool| {
        fs::write(&path, s).unwrap();
        let edges = calls(&f, "send");
        assert_eq!(
            edges
                .iter()
                .any(|c| c["evidence"]["confidence"] == "static"),
            want,
            "{s}: {edges:?}"
        );
    };
    check(src, true);
    check(&src.replace("./keys", "./keys.js"), true);
    for changed in [
        src.replace("this[slot]", "this[x]"),
        src.replace("this[slot]", "this['put']"),
        src.replace("send(x)", "send(slot)"),
        src.replace("send(x){", "send(x){const slot='put';"),
        src.replace("this.put();", "other[k]=x; this.put();"),
        src.replace("this.put();", "this.put=x; this.put();"),
        src.replace("this.put();", "this.data[x]=x; this.put();"),
        src.replace("'stream'", "'./stream'"),
        src.replace("'stream'", "'external'"),
        src.replace("const { slot }", "let { slot }"),
        src.replace("const { slot }", "const { slot='put' }"),
        format!("const require = fake;\n{src}"),
        format!("{src}\nObject.assign(Worker.prototype, mixin);"),
        format!("{src}\nclass Other extends Worker {{ put(){{}} }}"),
        format!("{src}\nrequire('./keys').slot='put';"),
        format!("{src}\nconst other=require('./keys');"),
        format!("{src}\nconst get=require;"),
    ] {
        check(&changed, false);
    }
    check(src, true);
}
#[test]
fn changed_importers_and_cache_aliases_veto_symbol_proofs() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let src="const { tag }=require('./keys'); class Job { put(){} send(x){ this[tag]=x; this.put(); } }";
    let write = |name: &str, source: &str| fs::write(root.path().join(name), source).unwrap();
    write("use.js", src);
    write("keys.js", "module.exports={tag:Symbol('tag')};");
    let db = state.path().join("db");
    let check = |want: bool| {
        let f = CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
        assert_eq!(
            calls(&f, "send")
                .iter()
                .any(|e| e["evidence"]["confidence"] == "static"),
            want
        );
    };
    check(true);
    for (name, source) in [
        ("other.js", "const load=require; load('./keys').tag='put';"),
        ("other.js", "require.cache[id].exports.tag='put';"),
        ("other.js", "require(k).tag='put';"),
        ("other.js", "module.require('./keys').tag='put';"),
        (
            "other.mjs",
            "import config from './keys.js'; config.tag='put';",
        ),
        ("other.ts", "import config from './keys'; config.tag='put';"),
        ("other.cjs", "const k = require('./keys');k.tag='put';"),
        ("other.jsx", "require('./keys').tag='put';"),
    ] {
        write(name, source);
        check(false);
        write(name, "// edit");
        check(true);
        fs::remove_file(root.path().join(name)).unwrap();
        check(true);
    }
    write("other.js", &" ".repeat(2 * 1024 * 1024 + 1));
    check(false);
    write("other.js", "// restored");
    check(true);
    // A previously indexed consumer becoming unreadable can retain
    // historical rows, but must immediately revoke this new proof.
    write("other.js", &" ".repeat(2 * 1024 * 1024 + 1));
    check(false);
    write("other.js", "// restored");
    check(true);
    fs::write(root.path().join("keys.js"), [0xff]).unwrap();
    check(false);
    write("keys.js", "module.exports={tag:Symbol('tag')};");
    check(true);
    write("other.js", "require('./keys').tag='put';");
    check(false);
    write("other.js", "const key = require('./keys');");
    check(false);
    write("other.js", "// restored");
    check(true);
    write("keys.js", "module.exports = {tag: 'put'};");
    check(false);
}

#[test]
fn numeric_slots_and_reflect_apply_keep_only_a_direct_own_method() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let src="class A { put(){} send(p,i){ p[2]=i; p[i-1]=0; Reflect.apply(p[0],this,[]); this.put(); } }";
    let path = root.path().join("index.js");
    fs::write(&path, src).unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let check = |source: &str, want: bool| {
        fs::write(&path, source).unwrap();
        assert_eq!(
            calls(&f, "send")
                .iter()
                .any(|e| e["evidence"]["confidence"] == "static"),
            want,
            "{source}"
        );
    };
    check(src, true);
    for changed in [
        src.replace("p[i-1]", "p[i+'ut']"),
        src.replace("p[i-1]", "p[key]"),
        src.replace("p[i-1]", "this[key]"),
        src.replace("Reflect.apply", "Reflect.set"),
        src.replace("Reflect.apply", "Reflect[method]"),
        src.replace("Reflect.apply", "Reflect.apply.call"),
        src.replace("p[0]", "Object.assign"),
        src.replace("p[0]", "Reflect.set"),
        src.replace("p,i", "p,i,Reflect"),
        src.replace("this.put();", "this.put=fn; this.put();"),
    ] {
        check(&changed, false);
    }
}
#[test]
fn ts_new_private_field_follows_a_single_import_and_a_transparent_subclass() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let db = state.path().join("index");
    let src = "import Local from './child';\nclass Owner {\n private readonly store = new Local();\n send(other:Other) { other.store.put(); return this.store.put(); }\n}";
    let child = "import Core from './base';\nexport default class Child extends Core<string> {}";
    let base = "export default abstract class Core<T> {\n public put() { return 1; }\n}";
    let write = |name: &str, value: &str| fs::write(root.path().join(name), value).unwrap();
    write("app.ts", src);
    write("child.ts", child);
    write("base.ts", base);
    write("unrelated.ts", "export default class Core { put(){} }");
    let check = |want: Option<&str>| {
        let f = CodeFacts::open_with_lsp(root.path(), db.clone(), LspMode::Off).unwrap();
        let edges = calls(&f, "send");
        let known = edges
            .iter()
            .filter(|e| e["evidence"]["confidence"] == "static")
            .collect::<Vec<_>>();
        assert_eq!(known.len(), usize::from(want.is_some()), "{edges:?}");
        if let Some(id) = want {
            assert_eq!(known[0]["to"]["id"], id);
            assert_eq!(known[0]["receiver_binding"], "typescript_private_field");
            assert_eq!(known[0]["call_position"], "4:58");
        }
        let graph = f.path("send", "method:base.ts:put:2", None).unwrap();
        assert_eq!(
            graph["status"] == "ok",
            want == Some("method:base.ts:put:2"),
            "{graph}"
        );
    };
    let ok = Some("method:base.ts:put:2");
    check(ok);
    write(
        "child.ts",
        &child.replace(
            "extends Core<string> {}",
            "extends Core<string> { put() {} }",
        ),
    );
    check(None);
    write(
        "child.ts",
        &child.replace(
            "extends Core<string> {}",
            "extends Core<string> { constructor(){super();} }",
        ),
    );
    check(None);
    write("child.ts", &child.replace("./base", "./else"));
    check(None);
    write("child.ts", child);
    check(ok);
    write("base.js", "// competing module");
    check(None);
    fs::remove_file(root.path().join("base.js")).unwrap();
    check(ok);
    write("base.ts", &base.replace("public put()", "public get put()"));
    check(None);
    write("base.ts", &base.replace("public put()", "static put()"));
    check(None);
    write(
        "base.ts",
        &base.replace("public put()", "@decorate public put()"),
    );
    check(None);
    write("base.ts", &format!("{base}\nCore.prototype.put = cb;"));
    check(None);
    write("base.ts", base);
    check(ok);
    write("child.ts", "export default class Child { put(){} }");
    check(Some("method:child.ts:put:1"));
    write("child.ts", child);
    check(ok);
    for veto in [
        "import X from './child'; X.prototype.put=cb;",
        "import X from './child'; X['prototype'].put=cb;",
        "Object.setPrototypeOf (instance, change);",
        "Reflect['setPrototypeOf'](x, value);",
        "x.__proto__ = value;",
        r"X.prot\u006ftype.put=cb;",
    ] {
        write("other.ts", veto);
        check(None);
        write("other.ts", "const fields=['setPrototypeOf'];");
        check(ok);
    }
    write("other.ts", "// restored");
    check(ok);
    fs::write(root.path().join("child.ts"), [0xff]).unwrap();
    check(None);
    write("child.ts", child);
    check(ok);
}

#[test]
fn ts_field_rejects_aliasing_dynamic_writes_and_foreign_receivers() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let f =
        CodeFacts::open_with_lsp(root.path(), state.path().join("index"), LspMode::Off).unwrap();
    let src="import Port from './service'; class Owner { private box=new Port(); send() { return this.box.put(); } }";
    let target = "export default class Service { put(){} }";
    let check = |s: &str, t: &str, want: bool| {
        fs::write(root.path().join("app.ts"), s).unwrap();
        fs::write(root.path().join("service.ts"), t).unwrap();
        let e = calls(&f, "send");
        assert_eq!(
            e.iter().any(|a| a["evidence"]["confidence"] == "static"),
            want,
            "{s} {t} {e:?}"
        );
    };
    check(src, target, true);
    check(
        src,
        "export default class Service { put(){return xs[xs.length-1] || null;} }",
        true,
    );
    check(
        src,
        "export default class Service { put(){return this[key];} }",
        false,
    );
    check(
        &src.replace(
            "return this",
            "xs.filter(({options})=>options.ok); log(`${Lang[k]}`); return this",
        ),
        target,
        true,
    );
    for s in [
        src.replace("return this", "xs.filter(({box})=>box.ok); return this"),
        src.replace("return this", "const {box}=this; return this"),
        src.replace("private", "public"),
        src.replace("private", "protected"),
        src.replace("private", "static private"),
        src.replace("private", "@dec private"),
        src.replace("new Port()", "makePort()"),
        src.replace("new Port()", "new Unknown()"),
        src.replace("import Port", "import type Port"),
        src.replace("this.box.put()", "other.box.put()"),
        src.replace("this.box.put()", "this.box?.put()"),
        src.replace("send()", "send(this: Another)"),
        src.replace("send()", "static send()"),
        src.replace(
            "return this.box.put();",
            "return function(){ this.box.put(); }",
        ),
        src.replace("send()", "constructor(public box: Other){} send()"),
        src.replace("send()", "private box=new Port(); send()"),
        src.replace("Owner {", "Owner extends Other {"),
        src.replace("class Owner", "export class Owner"),
        format!("{src} export {{Owner}};"),
        format!("{src} const alias=Owner;"),
        src.replace("send()", "static send()"),
        src.replace("send()", "send(this: Other)"),
        src.replace("return this", "this.box['put'] = cb; return this"),
        src.replace(
            "return this",
            "this.box.__defineSetter__('put', cb); return this",
        ),
        src.replace("return this", "const {box}=this; return this"),
        src.replace("send()", "get box(){return new Other();} send()"),
        src.replace("return this", "this.box = other; return this"),
        src.replace("return this", "this.box.put = other; return this"),
        src.replace("return this", "this.box[key] = other; return this"),
        src.replace("return this", "const escaped=this.box; return this"),
        src.replace("return this", "mutate(this.box); return this"),
        src.replace("return this", "this[key]=cb; return this"),
        src.replace("return this", "Object.assign(this.box,mix); return this"),
        src.replace("return this", "Object.assign(this,mix); return this"),
        src.replace("return this", "Reflect.set(this.box,key,cb); return this"),
        format!("{}\nPort.prototype.put=cb;", src),
        format!("{}\nclass Port{{put(){{}}}}", src),
        format!("{}\nclass Child extends Owner {{box = new Other()}}", src),
    ] {
        check(&s, target, false);
    }
    for t in [
        "export default abstract class Service { put(){} }",
        "export default class Service { static put(){} }",
        "export default class Service { protected put(){} }",
        "export default class Service { private put(){} }",
        "export default class Service { put(){} } export default other;",
        "export default class Service { put(){} } export {other as default};",
        "export default class Service { put(){} } module.exports=other;",
        "export default class Service { put(){} } Service=other;",
        "export default class Service { put(){} } declare namespace Service {}",
        "export default class Service { put(){} } namespace Service {export const foo=0;}",
        "export default class Service { get put(){return fn;} }",
        "export default class Service { put=fn; put(){} }",
        "export default class Service { put(){} put(){} }",
        "export default class Service { constructor(){return replacement;} put(){} }",
        "export default class Service { constructor(){this.put=fn;} put(){} }",
        "export default class Service { put(){} reset(){this[k]=cb;} }",
        "export default class Service { put(){} reset(){this.put=cb;} }",
        "export default class Service extends Other { put(){} }",
        "export class Service { put(){} }",
        "export default class Service { @dec put(){} }",
        "export default class Service { put(){} } Object.assign(Service.prototype,mix);",
    ] {
        check(src, t, false);
    }
    check(
        &src.replace("return this.box.put();", "return (()=>this.box.put())();"),
        target,
        true,
    );
}

#[test]
fn module_symbol_calls_respect_subclasses_and_mutations() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let db = state.path().join("index");
    let normal = r#"import {EventEmitter} from 'node:events';
const slot = Symbol('put');
class Other {}
class Sub extends Other {}
export class Bag extends EventEmitter {
    [slot]=1;
    constructor(){ super(); Object.defineProperty(this,'state',{value:0}); }
    ['meta'](){ return 0; }
    [Symbol.iterator]() { return this; }
    put() {}
    send() { this[slot]++; this.put(); }
}
"#;
    let file = root.path().join("app.ts");
    let other = root.path().join("other.ts");
    let check = |src: &str, yes: bool| {
        fs::write(&file, src).unwrap();
        let f = CodeFacts::open_with_lsp(root.path(), db.clone(), LspMode::Off).unwrap();
        let edges = calls(&f, "send");
        let found = edges
            .iter()
            .filter(|v| v["evidence"]["confidence"] == "static" && v["to"]["name"] == "put")
            .collect::<Vec<_>>();
        assert_eq!(found.len(), usize::from(yes), "{src} {edges:?}");
        if yes {
            assert_eq!(found[0]["to"]["id"], "method:app.ts:put:10");
            assert_eq!(found[0]["receiver_binding"], "typescript_this");
            assert_eq!(found[0]["call_position"], "11:32");
        }
    };
    check(normal, true);
    fs::write(&other, "export class Independent<T> {put(x:T){return x;}}").unwrap();
    check(normal, true);
    fs::write(
        &other,
        "import {Bag} from './app'; export class Derived<T> extends Bag {put(x:T){return x;}}",
    )
    .unwrap();
    check(normal, false);
    fs::remove_file(&other).unwrap();
    check(&format!("{normal}\nconst err=Object.assign(new Error(),{{code:'io'}}); const xs=Object.assign([],{{n:0}});"),true);
    fs::write(
        &other,
        "import {Bag} from './app'; class Derived extends Bag { put(){} }",
    )
    .unwrap();
    check(normal, false);
    fs::remove_file(&other).unwrap();
    check(normal, true);
    for changed in [
        "import {Bag} from './app'; class Derived extends Bag { put=fn; }",
        "import {Bag} from './app'; class Derived extends Bag { constructor(public put:Function){super();} }",
        "import {Bag} from './app'; class Derived extends Bag { constructor(){super();this.put=fn;} }",
        "import {Bag} from './app'; class Derived extends Bag { [key]=fn; }",
        "import {Bag} from './app'; class Derived extends Bag { get put(){return fn;} }",
        "import {Bag} from './app'; Bag.prototype.put=fn;",
        r"import {Bag} from './app'; Bag.prot\u006ftype.put=fn;",
        "import {Bag} from './app'; class Derived extends Bag { constructor(){super();Object['defineProperty'](this,'put',{value:fn});} }",
        "import {Bag} from './app'; const proto = Bag.prototype; proto[key]=fn;",
        "import {Bag} from './app'; Object.defineProperty(Bag.prototype,'put',{value:fn});",
        "import {Bag} from './app'; class Derived extends Bag { constructor(){super();this[k]=fn;} }",
    ] {
        fs::write(&other,changed).unwrap();
        check(normal,false);
        fs::write(&other,"import {Bag} from './app'; class Derived extends Bag{ state=1; }").unwrap();
        check(normal,true);
    }
    fs::write(&other, [0xff]).unwrap();
    check(normal, false);
    fs::remove_file(&other).unwrap();
    check(normal, true);
    for negative in [
        normal.replace("const slot", "let slot"),
        normal.replace("Symbol('put')", "'put'"),
        normal.replace("this[slot]++", "const slot='put'; this[slot]++"),
        normal.replace("this[slot]++", "let key:any; this[key]++"),
        normal.replace("this[slot]++", "this['put']=fn"),
        normal.replace("this[slot]++", "this.put=fn"),
        normal.replace("this[slot]++", "Object.assign(this,values)"),
        normal.replace(
            "this[slot]++",
            "const mutate=Object.assign; mutate(this,values)",
        ),
        normal.replace("this[slot]++", "Object.setPrototypeOf(this,values)"),
        normal.replace("this[slot]++", "Object['defineProperty'](this,'put',value)"),
        normal.replace("this[slot]++", "Reflect.set(this,'put',fn)"),
        normal.replace("this[slot]++", "({put:this.put}=obj)"),
        normal.replace("this[slot]++", "const x=this; x.put=fn"),
        normal.replace("this[slot]++", "const a='put'; this[a]=fn"),
        normal.replace("this.put();", "return function(){this.put();}"),
        normal.replace("this.put();", "return { fn(){this.put();} }"),
        normal.replace("send()", "send(this: Other)"),
        normal.replace("['meta']", "['put']"),
        normal.replace("'state'", "'put'"),
        normal.replace("'state'", "slotName"),
        normal.replace("'state'", "'p\\u0075t'"),
        normal.replace("'node:events'", "'./events'"),
        normal.replace("export class Bag", "@dec export class Bag"),
        normal.replace("export class Bag", "export abstract class Bag"),
        normal.replace("constructor()", "constructor(public put: any)"),
        normal.replace("put() {}", "get put() {return fn;}"),
        normal.replace("put() {}", "override put() {}"),
        normal.replace("put() {}", "static put() {}"),
        normal.replace("put() {}", "put() {} put() {}"),
        normal.replace("super();", "super(); return replacement;"),
        format!("{normal}\nconst Symbol = (k:string)=>k;"),
        format!("{normal}\nconst Object = spoof;"),
        format!("{normal}\nBag.prototype.put=fn;"),
        format!("{normal}\nconst Alias=Bag; class Child extends Alias{{put(){{}}}}"),
        format!("{normal}\nclass Child extends Bag{{put(){{}}}}"),
        format!("{normal}\nclass Child extends Bag{{put=fn;}}"),
    ] {
        check(&negative, false);
    }
    check(normal, true);
}

#[test]
fn scoped_same_name_sites_keep_their_targets_and_bound_the_whole_reply() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = root.path().join("scope.ts");
    let classes = (0..33)
        .map(|i| format!("export class A{i} {{ touch() {{}} run{i}() {{ this.touch(); }} }}\n"))
        .collect::<Vec<_>>();
    fs::write(&path, classes[..2].concat() + "export const touch = 1;\n").unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let query = |file_path, limit| {
        facts
            .impact(ImpactOptions {
                symbol: "touch",
                file_path,
                max_depth: Some(3),
                limit: Some(limit),
            })
            .unwrap()
    };
    let all = query(Some("scope.ts"), 2);
    assert_eq!(all["status"], "ambiguous");
    assert!(all["matches"].as_array().unwrap().len() >= 2);
    for key in ["definition", "affected", "tests", "traversal", "review"] {
        assert!(all.get(key).is_none());
    }
    let calls = &all["direct_calls"];
    assert!(calls.get("semantic").is_none());
    assert_eq!(calls["truncated"], false, "{all}");
    let rows = calls["sites"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(row["target_id"], format!("method:scope.ts:touch:{}", i + 1));
        assert_eq!(row["caller"]["name"], format!("A{i}.run{i}"));
        assert_eq!(row["caller"]["start_line"], i + 1);
        assert_eq!(row["test_associated"], false);
        assert_eq!(row["evidence"]["start_line"], i + 1);
        assert_eq!(row["evidence"]["confidence"], "static");
        assert!(row["evidence"]["source_hash"].is_string());
        assert!(row["call_position"].is_string());
    }
    let small = query(Some("scope.ts"), 1);
    assert_eq!(small["direct_calls"]["truncated"], true);
    assert_eq!(
        small["direct_calls"]["sites"].as_array().unwrap(),
        &rows[..1]
    );
    assert!(query(None, 2).get("direct_calls").is_none());

    fs::write(
        root.path().join("elsewhere.ts"),
        "export class B { touch() {} }\n",
    )
    .unwrap();
    assert!(query(None, 2).get("direct_calls").is_none());
    fs::write(&path, classes[..9].concat()).unwrap();
    let nine = query(Some("scope.ts"), 5);
    assert_eq!(nine["direct_calls"]["sites"].as_array().unwrap().len(), 5);
    assert_eq!(nine["direct_calls"]["truncated"], true);
    fs::write(&path, classes.concat()).unwrap();
    let many = query(Some("scope.ts"), 20);
    assert_eq!(many["status"], "ambiguous");
    assert!(many.get("direct_calls").is_none());
    fs::write(&path, classes[..2].concat()).unwrap();
    fs::write(root.path().join("unreadable.ts"), [0xff, 0xfe, 0xfd]).unwrap();
    let partial = query(Some("scope.ts"), 5);
    assert_eq!(partial["freshness"]["status"], "partial");
    assert!(partial.get("direct_calls").is_none());
}

#[test]
fn cross_module_mutations_invalidate_only_relevant_receiver_proofs() {
    for ext in ["js", "ts"] {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let name = format!("base.{ext}");
        let import = if ext == "js" { "./base.js" } else { "./base" };
        let other = root.path().join(format!("external.{ext}"));
        fs::write(
            root.path().join(&name),
            "export default class Base {\n put() {}\n send() { this.put(); }\n}\n",
        )
        .unwrap();
        fs::write(
            root.path().join(format!("app.{ext}")),
            format!(
                "import Alias from '{import}'; function run() {{const a = new Alias();a.put();}}"
            ),
        )
        .unwrap();
        let check = |own, constructed| {
            let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off)
                .unwrap();
            for (name_, want) in [("send", own), ("run", constructed)] {
                let found = calls(&f, name_);
                let proven = found
                    .iter()
                    .filter(|r| r["evidence"]["confidence"] == "static")
                    .collect::<Vec<_>>();
                assert_eq!(
                    proven.len(),
                    usize::from(want),
                    "{name} {name_}, {:?} {found:?}",
                    fs::read_to_string(&other)
                );
                if want {
                    assert_eq!(proven[0]["to"]["id"], format!("method:{name}:put:2"));
                }
            }
        };
        let prefix = format!("import Parent from '{import}';\n");
        let write = |s: &str| fs::write(&other, format!("{prefix}{s}")).unwrap();
        check(true, true);
        for code in [
            "class Derived extends Parent {put=cb;}",
            "const Alias=Parent;class D extends Alias {put=cb;}",
            "class Derived extends Parent {constructor(){super();this.put=cb;}}",
            "class Derived extends Parent {constructor(){super();Object.assign(this,config);}}",
            "class Derived extends Parent {[k]=cb;}",
            "class Derived extends Parent {constructor(){super();this[k]=cb;}}",
        ] {
            write(code);
            check(false, true);
            write("class Derived extends Parent {name='other';}");
            check(true, true);
        }
        if ext == "ts" {
            write("class Derived extends Parent {constructor(public put:Function){super();}}");
            check(false, true);
        }
        for code in [
            "Parent.prototype.put = cb;",
            "const x = Parent.prototype; x.put = cb;",
            "Parent['prototype'].put = cb;",
            r"Parent.prot\u006ftype.put = cb;",
            "Object.assign(Parent.prototype, unknown);",
            "Object.defineProperty(Parent.prototype, 'put', {value: cb});",
            "Object.setPrototypeOf(Parent.prototype, mixin);",
            "delete Parent.prototype.put;",
        ] {
            write(code);
            check(false, false);
            write("Parent.prototype.foo = cb;");
            check(true, true);
        }
        write("  Parent.prototype.put=cb;");
        check(false, false);
        let stamp = fs::metadata(&other).unwrap().modified().unwrap();
        write("//Parent.prototype.put=cb;");
        fs::File::options()
            .write(true)
            .open(&other)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        check(true, true);
        fs::write(&other, [0xff]).unwrap();
        check(false, false);
        fs::remove_file(&other).unwrap();
        check(true, true);
    }
}

#[test]
fn imported_class_hazards_follow_local_names_without_promoting_other_receivers() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let write = |p: &str, s: &str| fs::write(root.path().join(p), s).unwrap();
    let src = "export class Base { put(){} send(){ this.put(); } }";
    write("base.ts", src);
    write("other.ts", "export class Other { other(){} }");
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let check = |changed: &str, expected: bool| {
        write("consumer.ts", changed);
        assert_eq!(
            calls(&f, "send")
                .iter()
                .any(|e| e["evidence"]["confidence"] == "static"),
            expected,
            "{changed}"
        );
    };
    for bad in [
        "import {Base as X} from './base.js'; X.prototype.put=cb;",
        "import * as lib from './base'; lib.Base.prototype.put=cb;",
        "import {Base} from './base'; class Child extends /* comment */ Base {put=cb;}",
        "import {Base} from './base'; class Child extends Base {} class More extends Child {put=cb;}",
        "import {Base} from './base'; class Child extends Base { constructor(){ super();this.p\\u0075t=fn; } }",
        "import {Base} from './base'; Base.prototype.p\\u0075t=fn;",
        "import {Base} from './base'; const patch=Object.assign; patch(Base.prototype, changes);",
        "import {Base} from './base'; Base.prototype.__defineGetter__('put', () => cb);",
        "import {Base} from './base'; Base.prototype.__defineSetter__('put', cb);",
        "import {Base} from './base'; Reflect.set.call(null,Base.prototype,'put',cb);",
        "import {Base} from './base'; const x=Base; const {a}={a:x}; a.prototype.put=cb;",
        "import {Base} from './base'; let x=Base; let y=x; x=y; y.prototype.put=cb;",
        "import {Base} from './base'; (Base.prototype as any).put=cb;",
        "import {Base} from './base'; const thing=Base; class Changed extends thing {constructor(public p\\u0075t: Function){super();}}",
        "import {Base} from './base'; const C = class extends Base { put=fn; };",
        "import {Base} from './base'; const X = class extends Base {}; class Y extends X {put=fn;}",
        r"import {Base} from './b\u0061se'; Base.prototype.put=cb;",

        "import {Base} from './base'; const parent=Base;const alias=parent; alias.prototype.put=cb;",
        "const {Base:X} = require('./base'); X.prototype.put=cb;",
        "require('./base').Base.prototype.put=cb;",
        "const {Base}=require('./base'); class X extends Base { put=cb; }",
        "import {Base} from './base'; const holder={Base}; const {Base:alias}=holder; alias.prototype.put=cb;",
    ]{
        check(bad,false);
        check("import {Base} from './base'; import {Other} from './other'; class Child extends Other { put=cb; }",true);
    }
    check(
        "import {Base} from './base'; import {Other} from './other'; Other.prototype.put=cb;",
        true,
    );
    check(
        "import {Base} from './base'; class A implements Thing { put=cb; }",
        true,
    );
    check(
        "import {Base} from './base'; class A extends Base {other=1;}",
        true,
    );
    check(
        "import {Base} from './base'; class A extends Base { put=cb; }",
        false,
    );
    fs::rename(
        root.path().join("consumer.ts"),
        root.path().join("consumer.txt"),
    )
    .unwrap();
    assert!(calls(&f, "send")
        .iter()
        .any(|e| e["evidence"]["confidence"] == "static"));
    fs::rename(
        root.path().join("consumer.txt"),
        root.path().join("consumer.ts"),
    )
    .unwrap();
    assert!(!calls(&f, "send")
        .iter()
        .any(|e| e["evidence"]["confidence"] == "static"));
}

#[test]
fn oversized_hazard_sets_veto_only_until_the_next_clean_generation() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::write(
        root.path().join("base.mjs"),
        "export class Base { put(){} send(){ this.put(); } }",
    )
    .unwrap();
    let other = root.path().join("other.cjs");
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let check = |expected| {
        assert_eq!(
            calls(&f, "send")
                .iter()
                .any(|e| e["evidence"]["confidence"] == "static"),
            expected
        )
    };
    check(true);
    let imports = "const {Base}=require('./base.mjs');";
    let fields = (0..290).map(|i| format!("x{i}=1;")).collect::<String>();
    fs::write(
        &other,
        format!("{imports} class Alias extends Base {{{fields}}}"),
    )
    .unwrap();
    check(false);
    fs::write(
        &other,
        format!("{imports} class Alias extends Base {{other=1;}}"),
    )
    .unwrap();
    check(true);
    fs::write(
        &other,
        format!("{imports} ") + &"Base.prototype.other=cb;\n".repeat(8300),
    )
    .unwrap();
    check(false);
    fs::write(&other, [0xff, 0xfe]).unwrap();
    check(false);
    fs::remove_file(&other).unwrap();
    check(true);
}
#[test]
fn private_container_ties_own_constructor_and_empty_field_subclass_to_the_exact_method() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let write = |p: &str, s: &str| fs::write(root.path().join(p), s).unwrap();
    let owner = "import Box from './group';\nclass Owner {\n private box=new Box();\n send(other: Other){ other.box.inbox.put(); this.box.inbox.put(); }\n again() { return this.box.outbox.put(); }\n}";
    let group = "import Parent from './base';\nexport type JustType = {x:number};\nexport class In extends Parent<string> {}\nexport class Out extends Parent<number> {}\nexport default class Slots {\n public inbox: In = new In();\n public outbox = new Out();\n}";
    let base = "export default abstract class Base<T> {\n public put() {return 1;}\n}";
    let mutate = |code: &str| write("group.ts", code);
    let db = state.path().join("db");
    write("app.ts", owner);
    write("base.ts", base);
    write("other.ts", "export class Different {put(){}}");
    mutate(group);
    let check = |yes| {
        let f = CodeFacts::open_with_lsp(root.path(), db.clone(), LspMode::Off).unwrap();
        for (method, line, col) in [("send", 4, 59), ("again", 5, 34)] {
            let edges = calls(&f, method);
            let confirmed = edges
                .iter()
                .filter(|e| e["evidence"]["confidence"] == "static" && e["to"]["name"] == "put")
                .collect::<Vec<_>>();
            assert_eq!(confirmed.len(), usize::from(yes), "{method} {edges:?}");
            if yes {
                assert_eq!(confirmed[0]["to"]["id"], "method:base.ts:put:2");
                assert_eq!(confirmed[0]["call_position"], format!("{line}:{col}"));
                assert_eq!(
                    confirmed[0]["receiver_binding"],
                    "typescript_private_field_chain"
                );
            }
        }
    };
    check(true);
    for bad in [
        group.replace("public inbox", "private inbox"),
        group.replace("public inbox", "static inbox"),
        group.replace("public inbox", "@dec public inbox"),
        group.replace("public inbox", "[key] = cb; public inbox"),
        group.replace("public inbox", "constructor(){return other;} public inbox"),
        group.replace("new In()", "build()"),
        group.replace("new In()", "new In(options)"),
        group.replace("new In()", "new Other()"),
        group.replace(
            "In extends Parent<string> {}",
            "In extends Parent<string> {put(){}}",
        ),
        group.replace("class In", "class Out"),
        group.replace("class Out", "class In"),
        group.replace("public outbox", "public inbox"),
        group.replace("import Parent", "import type Parent"),
        group.replace(
            "export default class Slots",
            "export default class Slots extends Other",
        ),
        group.replace("class Slots", "class Parent"),
        group.replace("export type JustType", "type In"),
        format!("{group}\npatch(In)"),
        format!("{group}\nexport default class Other{{}}"),
        format!("{group}\nexport {{ In as default }};"),
    ] {
        mutate(&bad);
        check(false);
        mutate(group);
        check(true);
    }
    for bad in [
        owner.replace("private box", "public box"),
        owner.replace("private box", "static private box"),
        owner.replace("private box", "private box_"),
        owner.replace("new Box()", "new Box(1)"),
        owner.replace("class Owner", "export class Owner"),
        owner.replace("again() {", "again() { this.box.inbox=foo;"),
        owner.replace("again() {", "again() { this.box[dynamic]=foo;"),
        owner.replace("again() {", "again() { this.box.inbox.put=foo;"),
        owner.replace("again() {", "again() { this.box=new Box();"),
        owner.replace("again() {", "again() { patch(this.box);"),
        owner.replace("again() {", "again() { patch(this.box.inbox);"),
        owner.replace("again() {", "again() { const alias=this.box.inbox;"),
        owner.replace("again() {", "again() { const alias=this.box.outbox;"),
        owner.replace(
            "again() {",
            "again() { Object.assign(this.box.outbox,other);",
        ),
        owner.replace("again() {", "again() { other.box.outbox.put=foo;"),
    ] {
        write("app.ts", &bad);
        check(false);
        write("app.ts", owner);
        check(true);
    }
    write(
        "app.ts",
        &owner
            .replace(
                "this.box.inbox.put();",
                "return function() { this.box.inbox.put(); }",
            )
            .replace("this.box.outbox.put()", "other.box.outbox.put()"),
    );
    check(false);
    write("app.ts", owner);
    for bad in [
        base.replace("public put()", "static put()"),
        base.replace("public put()", "constructor(){ return other;} put()"),
        base.replace("public put()", "get put()"),
        base.replace("public put()", "public other()"),
    ] {
        write("base.ts", &bad);
        check(false);
        write("base.ts", base);
        check(true);
    }
    let path = root.path().join("group.ts");
    let stamp = fs::metadata(&path).unwrap().modified().unwrap();
    mutate(&group.replace("new Out()", "new Bog()"));
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    check(false);
    mutate(group);
    check(true);
    for p in ["group.js", "base.js"] {
        write(p, "");
        check(false);
        fs::remove_file(root.path().join(p)).unwrap();
        check(true);
    }
    fs::write(&path, [0xff]).unwrap();
    check(false);
    fs::remove_file(&path).unwrap();
    check(false);
    mutate(group);
    check(true);
    write("other.ts", "import A from './group'; A.prototype.inbox=cb;");
    check(false);
    write("other.ts", "export class Different {put(){}}");
    check(true);
}
#[test]
fn container_field_change_rebinds_to_the_selected_base_even_with_a_homonymous_method() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let dir = root.path();
    fs::write(dir.join("app.ts"),"import Group from './group'; class Owner {private channels=new Group(); send(){this.channels.primary.put();this.channels.secondary.put();}}").unwrap();
    for name in ["a", "b"] {
        fs::write(
            dir.join(format!("{name}.ts")),
            format!("export default class {name} {{put(){{}}}}"),
        )
        .unwrap();
    }
    let path = dir.join("group.ts");
    let original="import A from './a'; import B from './b'; class Left extends A {} class Right extends B {} export default class Group { primary=new Left(); secondary=new Right(); }";
    let f = CodeFacts::open_with_lsp(dir, state.path().join("db"), LspMode::Off).unwrap();
    let check = |expected: &[&str]| {
        let rows = calls(&f, "send");
        let mut found = rows
            .iter()
            .filter(|r| r["evidence"]["confidence"] == "static")
            .map(|row| {
                (
                    row["call_position"].as_str().unwrap(),
                    row["to"]["id"].as_str().unwrap(),
                )
            })
            .collect::<Vec<_>>();
        found.sort_by_key(|(p, _)| p.split_once(':').unwrap().1.parse::<usize>().unwrap());
        let ids = found.into_iter().map(|(_, id)| id).collect::<Vec<_>>();
        assert_eq!(ids, expected);
    };
    let a = "method:a.ts:put:1";
    let b = "method:b.ts:put:1";
    fs::write(&path, original).unwrap();
    check(&[a, b]);
    let stamp = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(
        &path,
        original
            .replace("extends A", "extends X")
            .replace("extends B", "extends A")
            .replace("extends X", "extends B"),
    )
    .unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    check(&[b, a]);
    fs::write(&path, original).unwrap();
    check(&[a, b]);
    fs::remove_file(dir.join("a.ts")).unwrap();
    check(&[b]);
    fs::write(dir.join("a.ts"), "export default class a {put(){}}").unwrap();
    check(&[a, b]);
}
#[test]
fn a_computed_write_requires_a_proven_separate_fresh_record() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = root.path().join("index.js");
    let src = r#"const EventEmitter = require('events');
class A extends EventEmitter {
    put() {}
    send(f) {
        const entries = {};
        if (f) { try { if (f.enabled) { entries[f.name] = f; } } catch (err) {} }
        this.put(entries);
    }
}
module.exports = A;"#;
    fs::write(&path, src).unwrap();
    let db = state.path().join("db");
    let facts = CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    let check = |source: &str, want: bool| {
        fs::write(&path, source).unwrap();
        assert_eq!(
            calls(&facts, "send")
                .iter()
                .any(|e| e["evidence"]["confidence"] == "static"),
            want,
            "{source}"
        );
    };
    check(src, true);
    for changed in [
        src.replace("const entries = {};", "let entries = this;"),
        src.replace("entries = {}", "entries = this"),
        src.replace("entries = {}", "entries = f"),
        src.replace("entries = {}", "entries = { __proto__: this }"),
        src.replace("entries[f.name]", "this[f.name]"),
        src.replace("entries[f.name]", "const entries=this; entries[f.name]"),
        src.replace("entries[f.name]", "const {entries}=f; entries[f.name]"),
        src.replace(
            "entries[f.name]",
            "for (const entries of [this]) entries[f.name]",
        ),
        src.replace(
            "entries[f.name]",
            "try {} catch (entries) { entries[f.name]=f; } entries[f.name]",
        ),
        src.replace(
            "entries[f.name]",
            "(entries => {entries[f.name]=f;})(this); entries[f.name]",
        ),
        src.replace("entries[f.name]", "this.put = f; entries[f.name]"),
        src.replace("entries[f.name]", "entries[f.name]+=f; entries[f.name]"),
        src.replace("entries[f.name]", "delete entries[f.name]; entries[f.name]"),
        src.replace("entries[f.name]", "mutate(entries); entries[f.name]"),
        src.replace(
            "const entries = {};",
            "const entries = {}; const alias = entries;",
        ),
        src.replace("this.put(entries);", "this.put(entries); this[f.name] = f;"),
        src.replace("entries[f.name]", "entries[f.name]=f; other[f.name]"),
    ] {
        check(&changed, false);
    }
    check(src, true);
    drop(facts);
    let again = CodeFacts::open_with_lsp(root.path(), db, LspMode::Off).unwrap();
    assert!(calls(&again, "send")
        .iter()
        .any(|e| e["evidence"]["confidence"] == "static"));
}

#[test]
fn event_target_owns_just_its_own_instance_calls() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let app = root.path().join("app.ts");
    let source="export default class Bus extends EventTarget {\n put() {}\n send(other: Bus) {this.put();other.put();super.put();(() => this.put())();function inner(){this.put()}}\n}\n";
    fs::write(&app, source).unwrap();
    let peer = root.path().join("peer.ts");
    let normal = "export type Listen = typeof EventTarget.prototype.addEventListener;";
    fs::write(&peer, normal).unwrap();
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let check = |f: &CodeFacts, count: usize| {
        let rows = calls(f, "send");
        let ok = rows
            .iter()
            .filter(|edge| edge["evidence"]["confidence"] == "static")
            .collect::<Vec<_>>();
        assert_eq!(ok.len(), count, "{rows:?}");
        for c in ok {
            assert_eq!(c["to"]["id"], "method:app.ts:put:2");
            assert_eq!(c["receiver_binding"], "typescript_this");
            assert!(
                matches!(c["call_position"].as_str(), Some("3:24" | "3:66")),
                "{c:?}"
            );
        }
    };
    let f = open();
    check(&f, 2);
    for prefix in [
        "let EventTarget = Parent; ",
        "class EventTarget { put = callback; } ",
        "import EventTarget from './parent'; ",
        "EventTarget.prototype.put = replacement; ",
        "Object.defineProperty(EventTarget.prototype,'put',{value:fake}); ",
        "const X = EventTarget; ",
        "const f = () => { let EventTarget; }; ",
    ] {
        fs::write(&app, format!("{prefix}{source}")).unwrap();
        check(&f, 0);
    }
    for edit in [
        source.replace("EventTarget", "CustomBase"),
        source.replace(" extends EventTarget", " extends (wrap(EventTarget))"),
        source.replace("put() {}", "get put() {return cb}"),
        source.replace(
            "put() {}",
            "put() {} constructor() { super(); return substitute; }",
        ),
        source.replace(
            "put() {}",
            "put() {} constructor() { super(); this.put=cb; }",
        ),
        source.replace(
            "put() {}",
            "put() {} constructor() { super(); this[key]=cb; }",
        ),
        source.replace("put() {}", "put() {} [key](){}"),
        source.replace("put() {}", "put() {} static { install(this) }"),
        source.replace(
            "put() {}",
            "put() {} constructor(public put: Function) {super();}",
        ),
        source.replace("put() {}", "put() {} other() { const z=this; z.put=cb; }"),
        source.replace("put() {}", "put() {} other() { const z=this; z[key]=cb; }"),
        source.replace(
            "put() {}",
            "put() {} other() { return Object.assign(this, alt); }",
        ),
    ] {
        fs::write(&app, edit).unwrap();
        check(&f, 0);
    }
    fs::write(&app, source).unwrap();
    check(&f, 2);
    for bad in [
        "class EventTarget { put=cb; }",
        "globalThis.EventTarget=Fake;",
        "globalThis[key]=Fake;",
        "const g=window;g[key]=Fake;",
        "self[key]=Fake;",
        "const g=global;g[key]=Fake;",
        r#"var Ev\u0065ntTarget=Fake;"#,
        "const Base=EventTarget; Base.prototype.put=cb;",
        "const Base=EventTarget; Object.assign(Base.prototype,{put:cb});",
        "globalThis['EventTarget']=Fake;",
        "EventTarget.prototype.put=callback;",
        "Object.defineProperty(globalThis,'EventTarget',{value:Base});",
        r#"globalThis.Ev\u0065ntTarget=Other;"#,
        "import Parent from './app'; class Shadow extends Parent { put=cb; }",
        "import Bus from './app'; Bus.prototype.put=cb;",
        "class Other { put() {} }",
    ] {
        fs::write(&peer, bad).unwrap();
        check(&f, 0);
        fs::write(&peer, normal).unwrap();
        check(&f, 2);
    }
    fs::write(&peer, "var EventTargeX = Fake;").unwrap();
    let time = fs::metadata(&peer).unwrap().modified().unwrap();
    check(&f, 2);
    fs::write(&peer, "var EventTarget = Fake;").unwrap();
    fs::File::options()
        .write(true)
        .open(&peer)
        .unwrap()
        .set_modified(time)
        .unwrap();
    check(&f, 0);
    drop(f);
    let f = open();
    check(&f, 0);
    fs::remove_file(&peer).unwrap();
    check(&f, 2);
    fs::write(&peer, [0xff, 0xfe]).unwrap();
    check(&f, 0);
    fs::remove_file(&peer).unwrap();
    check(&open(), 2);
}

#[test]
fn platform_inheritance_does_not_add_constructor_or_parameter_proofs() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let app = root.path().join("app.ts");
    let source =
        "export default class Bus extends EventTarget {\n put() {}\n send(){this.put()}\n}\n";
    fs::write(&app, source).unwrap();
    let peer = root.path().join("peer.ts");
    fs::write(
        &peer,
        "import Bus from './app'; function run(v:Bus) { const b=new Bus(); b.put(); v.put(); }",
    )
    .unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    assert_eq!(
        calls(&facts, "send")
            .iter()
            .filter(|c| c["evidence"]["confidence"] == "static")
            .count(),
        1
    );
    let review = |name: &str| {
        let all = calls(&facts, name);
        assert!(!all.is_empty());
        assert!(
            all.iter().all(|c| c["evidence"]["confidence"] != "static"),
            "{all:?}"
        );
    };
    review("run");
    fs::write(
        &app,
        format!(
            "function wrap(){{ {} }}",
            source.replace("export default ", "")
        ),
    )
    .unwrap();
    review("send");
    fs::write(&app, source.replace(" put() {}", " get put() {return cb}")).unwrap();
    review("send");
}
#[test]
fn same_platform_base_does_not_join_overrides_or_parameter_calls() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let owner = root.path().join("app.ts");
    let other = root.path().join("peer.ts");
    let consumer = root.path().join("extra.ts");
    let a="import Peer from './peer';\nexport default class Bus extends EventTarget {\n put(){}\n send(o: Peer) {this.put(); o.put();}\n}\n";
    let b="import Bus from './app';\nexport default class Peer extends EventTarget {\n put(){}\n drain(o: Bus) {this.put(); o.put();}\n}\n";
    fs::write(&owner, a).unwrap();
    fs::write(&other, b).unwrap();
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let check = |f: &CodeFacts, caller: &str, target: &str| {
        let found = calls(f, caller);
        assert!(!found.is_empty());
        let proved = found
            .iter()
            .filter(|e| e["evidence"]["confidence"] == "static")
            .collect::<Vec<_>>();
        if target.is_empty() {
            assert!(proved.is_empty(), "{found:?}");
            return;
        }
        assert_eq!(proved.len(), 1, "{found:?}");
        assert_eq!(proved[0]["to"]["id"], target);
        assert_eq!(proved[0]["receiver_binding"], "typescript_this");
        assert_eq!(proved[0]["call_position"], "4:21");
    };
    let a_id = "method:app.ts:put:3";
    let b_id = "method:peer.ts:put:3";
    let f = open();
    check(&f, "send", a_id);
    check(&f, "drain", b_id);
    for conflict in [
        "import Root from './app'; class Child extends Root {put=cb}",
        "import Root from './app'; class Child extends Root { put() {} }",
        "import Root from './app'; Root.prototype.put=cb;",
        "import Root from './app'; const Alias=Root; class Child extends Alias { put=cb }",
        "class Unknown { put(){} }",
        "globalThis.EventTarget=Fake;",
    ] {
        fs::write(&consumer, conflict).unwrap();
        check(&f, "send", "");
        fs::remove_file(&consumer).unwrap();
        check(&f, "send", a_id);
    }
    for edit in [
        b.replace("extends EventTarget", "extends Bus"),
        b.replace("extends EventTarget", "extends Other"),
        b.replace("export default ", ""),
        b.replace("put(){}", "put(){} constructor(){super(); this.put=cb;}"),
        b.replace("put(){}", "put(){} [key](){}"),
        b.replace("put(){}", "put(){} constructor(){super();return other;}"),
        b.replace("put(){}", "put(){} static {install(this)}"),
        b.replace("class Peer", "class Bus"),
        b.replace("put(){}", "put(){} put(){}"),
        format!("{b} class Another {{}}"),
    ] {
        fs::write(&other, edit).unwrap();
        check(&f, "send", "");
        fs::write(&other, b).unwrap();
        check(&f, "send", a_id);
    }
    let time = fs::metadata(&other).unwrap().modified().unwrap();
    fs::write(&other, b.replace("EventTarget", "OtherTarget")).unwrap();
    fs::File::options()
        .write(true)
        .open(&other)
        .unwrap()
        .set_modified(time)
        .unwrap();
    check(&f, "send", "");
    drop(f);
    let f = open();
    check(&f, "send", "");
    fs::write(&other, b).unwrap();
    check(&f, "send", a_id);
    fs::write(&other, [0xfc, 0xff]).unwrap();
    check(&f, "send", "");
    fs::write(&other, b).unwrap();
    check(&f, "send", a_id);
    drop(f);
    check(&open(), "drain", b_id);
}
#[test]
fn reexported_class_mutations_follow_the_export_graph_without_selecting_a_target() {
    for ext in ["ts", "js"] {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let path = |name: &str| root.path().join(format!("{name}.{ext}"));
        let init = |name: &str, s: &str| fs::write(path(name), s).unwrap();
        let opened = || {
            CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap()
        };
        let verify = |f: &CodeFacts, expected: bool| {
            let rows = calls(f, "send");
            assert!(!rows.is_empty());
            let found = rows
                .iter()
                .filter(|e| e["evidence"]["confidence"] == "static")
                .collect::<Vec<_>>();
            assert_eq!(found.len(), usize::from(expected), "{ext} {rows:?}");
            if expected {
                assert_eq!(found[0]["to"]["id"], format!("method:origin.{ext}:put:2"));
                assert_eq!(found[0]["call_position"], "3:13");
            }
        };
        init(
            "origin",
            "export default class Bus {\n put(){}\n send(){this.put()}\n}",
        );
        init("unused", "export default class Unrelated { ping(){} }");
        init("middle", "export {default} from './unused';");
        init("api", "export { default as Channel } from './middle';");
        init(
            "use",
            "import {Channel} from './api'; Channel.prototype.put=callback;",
        );
        let f = opened();
        verify(&f, true);
        let time = fs::metadata(path("middle")).unwrap().modified().unwrap();
        init("middle", "export {default} from './origin';");
        fs::File::options()
            .write(true)
            .open(path("middle"))
            .unwrap()
            .set_modified(time)
            .unwrap();
        verify(&f, false);
        drop(f);
        let f = opened();
        verify(&f, false);
        for via in [
            "import {default as C} from './origin'; export {C as default};",
            "import C from './origin.js'; export default C;",
            "export * from './api'; export {default} from './origin';",
        ] {
            init("middle", via);
            verify(&f, false);
            init(
                "use",
                "import {Channel} from './api'; class Child extends Channel {put=cb;}",
            );
            verify(&f, false);
            init(
                "use",
                "import {Channel} from './api'; Channel.prototype.other=callback;",
            );
            verify(&f, true);
            init(
                "use",
                "import {Channel} from './api'; Channel.prototype.put=callback;",
            );
        }
        // A directory module may be addressed with or without its /index.
        fs::create_dir(root.path().join("bridge")).unwrap();
        init("bridge/index", "export {default} from '../origin';");
        init("middle", "export { default } from './bridge';");
        verify(&f, false);
        init("bridge/index", "export {default} from '../unused';");
        verify(&f, true);
        init("middle", "export {default} from './origin';");
        verify(&f, false);
        fs::remove_file(path("use")).unwrap();
        verify(&f, true);
        init(
            "use",
            "import { Channel } from './api'; Object.assign(Channel.prototype, custom);",
        );
        verify(&f, false);
        init(
            "middle",
            "import C from './origin'; export default class Safe {}",
        );
        verify(&f, true);
        if ext == "js" {
            init("middle", "module.exports = require('./origin');");
            init("use", "const C=require('./middle'); C.prototype.put=cb;");
            verify(&f, false);
            init(
                "middle",
                "const Item=require('./origin'); module.exports = { Item };",
            );
            init(
                "use",
                "const {Item}=require('./middle'); Item.prototype.put=cb;",
            );
            verify(&f, false);
        }
    }
}
#[test]
fn downstream_subclass_writes_do_not_change_a_fresh_base_instance() {
    for ext in ["ts", "js"] {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let put =
            |name: &str, s: &str| fs::write(root.path().join(format!("{name}.{ext}")), s).unwrap();
        put(
            "base",
            "export default class Base {\n put(){}\n send(){this.put()}\n}",
        );
        let app =
            format!("import X from './base.{ext}'; function run(){{const b=new X();b.put()}}");
        put("run", &app);
        put("forward", "export {default as Root} from './base';");
        let part = "import {Root} from './forward'; export default class Middle extends Root {}";
        put("middle", part);
        let f =
            CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
        let check = |expected: bool| {
            for (who, want) in [("send", expected), ("run", true)] {
                let rows = calls(&f, who);
                let proved = rows
                    .iter()
                    .filter(|e| e["evidence"]["confidence"] == "static")
                    .collect::<Vec<_>>();
                assert_eq!(proved.len(), usize::from(want), "{who} {rows:?}");
                if want {
                    assert_eq!(proved[0]["to"]["id"], format!("method:base.{ext}:put:2"));
                }
            }
        };
        check(true);
        for write in [
            "class Child extends Mid {put=fn;}",
            "Mid.prototype.put=cb;",
            "Object.defineProperty(Mid.prototype, 'put', spec);",
            "const M=Mid;class Derived extends M {constructor(){super();this.put=cb;}}",
        ] {
            put("child", &format!("import Mid from './middle';{write}"));
            check(false);
            put(
                "middle",
                "import {Root} from './forward';export default class Middle {}",
            );
            check(true);
            put("middle", part);
            check(false);
            put(
                "child",
                "import Mid from './middle';Mid.prototype.another=cb;",
            );
            check(true);
        }
        if ext == "ts" {
            put("forward", "export {type Foo} from './base';");
            put(
                "child",
                "import {Foo} from './forward'; Foo.prototype.put=cb;",
            );
            check(true);
        }
    }
}
fn typed_review(f: &CodeFacts, id: &str, limit: usize) -> Value {
    f.impact(ImpactOptions {
        symbol: id,
        file_path: None,
        max_depth: Some(1),
        limit: Some(limit),
    })
    .unwrap()
}

#[test]
fn typed_receivers_show_only_current_source_anchors_and_no_graph_facts() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = |n: &str| root.path().join(n);
    fs::create_dir(file("model")).unwrap();
    let class = "export class Store {\n put() {}\n}\nexport class Other {\n put() {}\n}\n";
    let wrapper =
        "import {Store as S} from './model'\nexport interface Context {\n readonly db: S\n}\n";
    let caller = r#"import type {Context as C} from './context'
import {type Store as Local, Other} from './model'
export function test_run(a: Local, b: Other, c: C) {
   a.put(); b.put()
   const {db: store} = c;
   [1].map(() => store.put())
}
function save({db}: C) {
   db.put()
}
"#;

    fs::write(file("model/index.ts"), class).unwrap();
    fs::write(file("context.ts"), wrapper).unwrap();
    fs::write(file("ui.tsx"), caller).unwrap();
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let id = "method:model/index.ts:put:2";
    let alt = "method:model/index.ts:put:5";
    let verify = |f: &CodeFacts, target: &str, expected: &[&str]| {
        let p = typed_review(f, target, 20);
        assert_eq!(p["status"], "ok", "{p}");
        assert!(
            p["affected"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["witness"]["kind"] == "imports" && e["symbol"]["kind"] == "file"),
            "{p}"
        );
        assert_eq!(p["tests"], serde_json::json!([]));
        let rows = p["review"]["sites"]
            .as_array()
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        let seen = rows
            .iter()
            .map(|s| s["call_position"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(seen, expected, "{p}");
        for site in rows {
            assert_eq!(site["evidence"]["confidence"], "conditional");
            assert_eq!(site["evidence"]["file_path"], "ui.tsx");
            assert_eq!(site["evidence"]["source_hash"].as_str().unwrap().len(), 64);
            assert!(site["receiver_binding"]
                .as_str()
                .unwrap()
                .contains("model/index.ts:"));
            assert!(p["review"]["condition"]
                .as_str()
                .unwrap()
                .contains("structural"));
            if site["match_kind"] == "typescript_readonly_field" {
                assert_eq!(site["field_evidence"]["file_path"], "context.ts");
                assert_eq!(site["field_evidence"]["start_line"], 3);
                assert_eq!(
                    site["field_evidence"]["source_hash"]
                        .as_str()
                        .unwrap()
                        .len(),
                    64
                );
                assert!(site["receiver_binding"]
                    .as_str()
                    .unwrap()
                    .contains("context.ts:3"));
            } else {
                assert_eq!(site["match_kind"], "typescript_parameter");
                assert_eq!(site["receiver_line"], 3);
            }
        }
    };
    let f = open();
    let want = ["4:5", "6:23", "9:6"];
    verify(&f, id, &want);
    verify(&f, alt, &["4:14"]);
    let clipped = typed_review(&f, id, 1);
    assert_eq!(clipped["review"]["truncated"], true);
    assert_eq!(clipped["review"]["sites"].as_array().unwrap().len(), 1);
    for edge in calls(&f, "test_run") {
        assert_eq!(edge["evidence"]["confidence"], "heuristic");
    }
    for changed in [
        wrapper.replace("readonly ", ""),
        wrapper.replace("./model", "./model.js"),
        wrapper.replace("db: S", "db: S\n readonly ['db']: S"),
        wrapper.replace("Store", "Other"),
        wrapper.replace("db: S", "db: S | null"),
        wrapper.replace("db: S", "db?: S"),
        wrapper.replace("db: S", "db: S\n readonly db: S"),
        wrapper.to_owned() + "export interface Context {}",
    ] {
        fs::write(file("context.ts"), &changed).unwrap();
        verify(&f, id, &["4:5"]);
        if changed.contains("Other") {
            verify(&f, alt, &["4:14", "6:23", "9:6"]);
        }
        fs::write(file("context.ts"), wrapper).unwrap();
        verify(&f, id, &want);
    }
    for rival in [
        "model.ts",
        "model.js",
        "model.d.ts",
        "model/index.tsx",
        "model/index.js",
    ] {
        fs::write(file(rival), "").unwrap();
        verify(&f, id, &[]);
        verify(&f, alt, &[]);
        fs::remove_file(file(rival)).unwrap();
        verify(&f, id, &want);
    }
    fs::remove_file(file("context.ts")).unwrap();
    verify(&f, id, &["4:5"]);
    drop(f);
    fs::write(file("context.ts"), wrapper).unwrap();
    verify(&open(), id, &want);
    fs::write(
        file("model/index.ts"),
        class.replace("class Store", "class Moved"),
    )
    .unwrap();
    verify(&open(), id, &[]);
    fs::write(file("model/index.ts"), class).unwrap();
    verify(&open(), id, &want);
}

#[test]
fn type_annotation_is_not_a_dynamic_or_same_name_receiver_proof() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = root.path().join("types.ts");
    let decl = "class Store {\n put() {}\n}\ninterface Scope {readonly db: Store}\n";
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let id = "method:types.ts:put:2";
    for (s, n) in [
        ("function run(s:Store){ s.put() }", 1),
        ("const run = (s:Store)=>s.put()", 1),
        ("function run(s:Scope){ const {db}=s; db.put() }", 1),
        ("function run(s:Store){ s.put();s=other }", 0),
        ("function run(s:Store){ s.put=other;s.put() }", 0),
        ("function run(s:Store){ {const s=other;s.put()} }", 0),
        ("function run(s:Store){ list.map((s:any)=>s.put()) }", 0),
        (
            "function run(s:Scope){const {db}=s; list.map(db=>db.put())}",
            0,
        ),
        ("function run(s:Scope){let {db}=s; db.put()}", 0),
        ("function run(s:Scope){const {db=other}=s; db.put()}", 0),
        (
            "function run(s:Scope){s.db=other;const {db}=s; db.put()}",
            0,
        ),
        ("function run(s:Scope){const {db}=s; db=other;db.put()}", 0),
        ("function run(s:Store | null){s.put()}", 0),
        ("function run(s?:Store){s?.put()}", 0),
        ("function run(s:Store){s.put?.()}", 0),
        ("function run(s:Store){s['put']()}", 0),
        ("function run<Store>(s:Store){s.put()}", 0),
        ("function run(s:Store){eval('s = other'); s.put()}", 0),
        (
            "function run(s:Store){ Object.assign(s,{put:other});s.put()}",
            0,
        ),
        (
            "function run(c:Scope){c.db.put=other;const {db}=c;db.put()}",
            0,
        ),
        (
            "function run(c:Scope){Object.assign(c.db,{put:other});const {db}=c;db.put()}",
            0,
        ),
        (
            "function run(c:Scope){(c.db as any).put=other;const {db}=c;db.put()}",
            0,
        ),
        ("function run(s:Store){function inner(s:any){s.put()}}", 0),
        ("function run(s:Store){ try{}catch(s){s.put()} }", 0),
        ("function run(s:Store){({s}=other);s.put()}", 0),
        ("function run(s:Store){for(s of items){s.put()}}", 0),
        ("function run(s:Store){function inner(){s.put()}}", 1),
        ("function run(s:Store){s.put()} class Store {put(){}}", 0),
        ("function run(s:any){s.put()}", 0),
    ] {
        fs::write(&path, format!("{decl}{s}\n")).unwrap();
        let p = typed_review(&f, id, 10);
        let sites = &p["review"]["sites"];
        assert_eq!(sites.as_array().map_or(0, Vec::len), n, "{s}: {p}");
        assert_eq!(p["affected"], serde_json::json!([]));
    }
}
#[test]
fn literal_data_property_only_vetoes_its_key_for_local_this_calls() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("a.ts");
    let source = r#"export class A {
    put() {}
    send() { this.put(); }
    read() { return {}; }
}
export class B { put() {} }
export function tag(a: A) {
    const doc = a.read();
    Object.defineProperty(doc, 'key', { enumerable: false, value: a.code });
    return doc;
}
"#;
    fs::write(&file, source).unwrap();
    let db = state.path().join("db");
    let open = || CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    let f = open();
    let check = |f: &CodeFacts, expect: bool| {
        let rows = calls(f, "send");
        assert!(!rows.is_empty());
        let confirmed = rows
            .iter()
            .filter(|r| r["evidence"]["confidence"] == "static")
            .collect::<Vec<_>>();
        assert_eq!(
            confirmed.len(),
            usize::from(expect),
            "{} {rows:?}",
            fs::read_to_string(&file).unwrap()
        );
        for c in confirmed {
            assert_eq!(c["to"]["id"], "method:a.ts:put:2");
            assert_eq!(c["receiver_binding"], "typescript_this");
        }
    };
    check(&f, true);
    let m = fs::metadata(&file).unwrap().modified().unwrap();
    fs::write(&file, source.replace("'key'", "'put'")).unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(m)
        .unwrap();
    check(&f, false);
    fs::write(&file, source).unwrap();
    check(&f, true);
    let other = root.path().join("b.ts");
    fs::write(&other, "import { A } from './a'; A.prototype.put = hijack;").unwrap();
    check(&f, false);
    fs::remove_file(&other).unwrap();
    check(&f, true);
    for changed in [
        source.replace("'key'", "dynamic"),
        source.replace("'key'", "'p\\u0075t'"),
        source.replace("'key'", "'prototype'"),
        source.replace("'key'", "'constructor'"),
        source.replace("'key'", "'__proto__'"),
        source.replace("enumerable: false", "...details"),
        source.replace("value: a.code", "get() { return put; }"),
        source.replace("value: a.code", "value: a.code, set: change"),
        source.replace("value: a.code", "value: a.code, value: 1"),
        source.replace("value: a.code", "value: change(a)"),
        source.replace("value: a.code", "[value]: 1"),
        source.replace("tag(a: A)", "tag(a: A, Object: any)"),
        source.replace("const doc", "const Object = myObject; const doc"),
        source.replace(
            "Object.defineProperty(doc",
            "Object.defineProperty(A.prototype",
        ),
        source.replace("Object.defineProperty(doc", "Object.defineProperty(this"),
        source.replace("Object.defineProperty(doc", "Other.defineProperty(doc"),
        source.replace("Object.defineProperty(doc", "Object['defineProperty'](doc"),
        source.replace("Object.defineProperty(doc", "Reflect.defineProperty(doc"),
        source.replace(
            "Object.defineProperty(doc",
            "Object.defineProperty.call(null, doc",
        ),
        source.replace(
            "Object.defineProperty(doc",
            "const f = Object.defineProperty; f(doc",
        ),
        format!("import Object from './other';\n{source}"),
        format!("{source}\nclass Object {{}}"),
        format!("{source}\nconst alias = Object;"),
        format!("{source}\nconst {{Object}} = globalThis;"),
        format!("{source}\nnew Proxy(source, handler);"),
        format!("{source}\nObject.defineProperty = replacement;"),
        format!("{source}\nObject.defineProperty(x, field, {{value: 42}});"),
        format!("{source}\nObject.assign(A.prototype, extra);"),
        format!("{source}\nA.prototype.put = replace;"),
        format!("{source}\nconst C = A.prototype; C[name] = replace;"),
        format!("{source}\neval(changes);"),
        source.replace("this.put()", "other.put()"),
        source.replace("class A", "class A extends Parent"),
    ] {
        fs::write(&file, &changed).unwrap();
        check(&f, false);
    }
    fs::write(
        &file,
        source.replace(
            "return doc;",
            "return Object.prototype.hasOwnProperty.call(doc, 'key');",
        ),
    )
    .unwrap();
    drop(f);
    check(&open(), true);
}

#[test]
fn defining_a_data_property_does_not_export_constructor_evidence() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::write(root.path().join("a.ts"),
        "export class A { put() {} }\nexport function tag() { const tmp = {}; Object.defineProperty(tmp, 'key', {value:1}); }").unwrap();
    fs::write(
        root.path().join("b.ts"),
        "import { A } from './a'; export function send() { const x = new A(); x.put(); }",
    )
    .unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let rows = calls(&f, "send");
    assert!(!rows.is_empty());
    assert!(
        rows.iter().all(|c| c["evidence"]["confidence"] != "static"),
        "{rows:?}"
    );
}
#[test]
fn optional_calls_are_not_unconditional_this_or_constructor_evidence() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let facts = open();
    for file in ["use.js", "use.ts", "use.mjs", "use.tsx"] {
        let path = root.path().join(file);
        fs::write(
            &path,
            "export class Store {\n put() {}\n handle(){this.put();this.put?.();this?.put()}\n}\nfunction outer(){ const a = new Store(); a.put(); a.put?.(); a?.put() }\n",
        )
        .unwrap();
        for name in ["handle", "outer"] {
            let check = |f: &CodeFacts| {
                let all = calls(f, name);
                let selected: Vec<_> = all
                    .iter()
                    .filter(|c| c["evidence"]["confidence"] == "static")
                    .collect();
                assert_eq!(selected.len(), 1, "{file} {name} {all:?}");
                assert_eq!(
                    selected[0]["call_position"],
                    if name == "handle" { "3:15" } else { "5:43" }
                );
            };
            check(&facts);
            check(&open());
        }
        let res = typed_review(&facts, &format!("method:{file}:put:2"), 50);
        for site in res["review"]["sites"].as_array().into_iter().flatten() {
            assert_ne!(site["match_kind"], "lexical_this", "{res}");
        }
        fs::remove_file(path).unwrap();
    }
}

fn prototype_rows(p: &Value) -> Vec<&Value> {
    p["review"]["sites"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["match_kind"] == "javascript_prototype_this")
        .collect()
}

#[test]
fn imported_prototype_calls_keep_anchors_across_same_size_edits_and_restart() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = |name: &str| root.path().join(name);
    let target = "export class Store {\n put() {}\n extend(k,cb) { this[k]=cb }\n}\n";
    for file in ["a.mjs", "b.mjs"] {
        fs::write(path(file), target).unwrap();
    }
    fs::create_dir(path("tests")).unwrap();
    let file = path("tests/install.mjs");
    let caller = r#"import {Store as Local} from "../a.mjs"
const proto = Local.prototype
proto.send = function() {
  '🌱'; this.put(); this.put()
  function other(){ this.put() }
  ;[1].map(() => this.put())
  ;[1].map(function(){ this.put() })
  const obj = { inner(){ this.put() } }
  class Shadow { put(){} run(){ this.put() } }
  obj.put()
}
"#;
    fs::write(&file, caller).unwrap();
    let first = "method:a.mjs:put:2";
    let second = "method:b.mjs:put:2";
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let check = |facts: &CodeFacts, id: &str, expected: bool| {
        let r = typed_review(facts, id, 50);
        assert_eq!(r["status"], "ok", "{r}");
        assert!(
            r["affected"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["witness"]["kind"] == "imports"),
            "{r}"
        );
        assert_eq!(r["tests"], serde_json::json!([]), "{r}");
        let rows = prototype_rows(&r);
        if !expected {
            assert!(rows.is_empty(), "{r}");
            return;
        }
        assert_eq!(
            rows.iter()
                .map(|x| x["call_position"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["4:13", "4:25", "6:22"],
            "{r}"
        );
        for s in rows {
            assert_eq!(s["evidence"]["confidence"], "conditional");
            assert_eq!(s["evidence"]["file_path"], "tests/install.mjs");
            assert_eq!(s["evidence"]["source_hash"].as_str().unwrap().len(), 64);
            assert_eq!(s["receiver_line"], 3);
            let b = s["receiver_binding"].as_str().unwrap();
            assert!(
                b.contains("Store") && b.contains("Local.prototype") && b.contains("proto.send")
            );
            assert!(b.contains("L1") && b.contains("L2"));
        }
        assert!(r["review"]["condition"]
            .as_str()
            .unwrap()
            .contains("receiver"));
        let clipped = typed_review(facts, id, 1);
        assert_eq!(prototype_rows(&clipped).len(), 1);
        assert_eq!(clipped["review"]["truncated"], true);
    };
    let old = open();
    check(&old, first, true);
    check(&old, second, false);
    let stamp = fs::metadata(&file).unwrap().modified().unwrap();
    fs::write(&file, caller.replace("a.mjs", "b.mjs")).unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    check(&old, first, false);
    check(&old, second, true);
    drop(old);
    let again = open();
    check(&again, first, false);
    check(&again, second, true);
    fs::rename(&file, path("tests/change.mjs")).unwrap();
    let v = typed_review(&again, second, 50);
    assert_eq!(
        prototype_rows(&v)[0]["evidence"]["file_path"],
        "tests/change.mjs"
    );
    fs::remove_file(path("tests/change.mjs")).unwrap();
    check(&again, second, false);
}

#[test]
fn prototype_trail_rejects_unbound_callbacks_shadowing_writes_and_decoys() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = |name: &str| root.path().join(name);
    let decl = "export class Store {\n put() {}\n}\n";
    let input =
        "import { Store } from './a.js'\nconst p=Store.prototype\np.run=function(){this.put()}\n";
    fs::write(path("b.js"), decl).unwrap();
    fs::write(path("a.js"), decl).unwrap();
    fs::write(path("run.js"), input).unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let id = "method:a.js:put:2";
    let check = |expected: usize| {
        let reply = typed_review(&f, id, 50);
        assert_eq!(prototype_rows(&reply).len(), expected, "{reply}");
    };
    check(1);
    for other in [
        input.replace("./a.js", "./b.js"),
        input.replace("{ Store }", "Store"),
        input.replace("=function()", "=()=>"),
        input.replace("const p", "let p"),
        input.replace("p.run", "p.put"),
        input.replace("p.run", "p[key]"),
        input.replace("p.run", "Store.prototype.run"),
        input.replace("this.put()", "other.put()"),
        input.replace("this.put()", "this.put?.()"),
        input.replace("this.put()", "this?.put()"),
        input.replace("this.put()", "this['put']()"),
        input.replace("this.put()", "this.put.call(this)"),
        input.replace("this.put()", "this.put"),
        input.replace("function()", "function(p)"),
        input.replace("function()", "function(Store)"),
        input.replace("this.put()", "this.put=other; this.put()"),
        input.replace("this.put()", "this['put']=other; this.put()"),
        input.replace("this.put()", "class X {run(){ this.put() } }"),
        input.replace("this.put()", "function f(){ this.put() }"),
        input.replace("this.put()", "(() => { function f(){ this.put() } })()"),
        format!("{input}p.run=function(){{}}"),
        format!("{input}const alias=p"),
        format!("{input}p.put=hijack"),
        format!("{input}p['put']=hijack"),
        format!("{input}Store.prototype.put=hijack"),
        format!("{input}Object.assign(Store.prototype,{{put:hijack}})"),
        format!("{input}Reflect.defineProperty(p,'put',desc)"),
        input.replace("this.put()", "Reflect.set(this,'put',other);this.put()"),
        input.replace(
            "this.put()",
            "Object['defineProperty'](this,'put',desc);this.put()",
        ),
        input.replace("this.put()", "Object.assign(this,{put:other});this.put()"),
        format!("{input}delete p.put"),
        format!("{input}eval('p.put=f')"),
        format!("{input}function change({{p}}){{p.put()}}"),
    ] {
        fs::write(path("run.js"), &other).unwrap();
        let r = typed_review(&f, id, 50);
        assert!(prototype_rows(&r).is_empty(), "{other}\n{r}");
    }
    fs::write(path("run.js"), input).unwrap();
    check(1);
    for other in [
        decl.replace("export ", ""),
        decl.replace("Store {", "Store extends Other {"),
        decl.replace("put()", "static put()"),
        decl.replace("put()", "get put()"),
        decl.replace("put() {}", "put() {}\n put() {}"),
        decl.replace("put() {}", "put() {}\n constructor(){this.put=other}"),
        format!("{decl}Store.prototype.put=replacement"),
        format!("{decl}Store=Other"),
    ] {
        fs::write(path("a.js"), &other).unwrap();
        check(0);
    }
    fs::write(path("a.js"), decl).unwrap();
    check(1);
}
#[test]
fn prototype_review_retracts_after_an_independent_module_overwrites_either_slot() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = |name: &str| root.path().join(name);
    for name in ["a.js", "z.js"] {
        fs::write(path(name), "export class Store {\n put() {}\n}\n").unwrap();
    }
    let import = "import { Store as X } from './a.js'\n";
    fs::write(
        path("install.js"),
        format!("{import}const p = X.prototype\np.run = function() {{ this.put() }}\n"),
    )
    .unwrap();
    let file = path("change.js");
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let f = open();
    let check = |facts: &CodeFacts, n: usize| {
        let r = typed_review(facts, "method:a.js:put:2", 50);
        assert_eq!(prototype_rows(&r).len(), n, "{r}");
    };
    check(&f, 1);
    for slot in ["put", "run"] {
        for change in [
            format!("X.prototype.{slot} = other"),
            format!("const x = X.prototype\nx.{slot} = function() {{}}"),
            format!("Reflect.set(X.prototype,'{slot}',other)"),
            format!("delete X.prototype.{slot}"),
        ] {
            let src = format!("{import}{change}\n");
            fs::write(&file, src.replace("./a.js", "./z.js")).unwrap();
            check(&f, 1);
            let old = fs::metadata(&file).unwrap().modified().unwrap();
            fs::write(&file, &src).unwrap();
            fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(old)
                .unwrap();
            check(&f, 0);
            check(&open(), 0);
            fs::remove_file(&file).unwrap();
            check(&f, 1);
        }
    }
}
#[test]
fn symbol_members_do_not_erase_unrelated_conditional_type_trails() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("model.ts");
    let use_file = root.path().join("use.ts");
    let source = "export class Store {\n put() {}\n get [Symbol.toStringTag]() {return 'Store'}\n}\nexport class Decoy { put(){} }\n";
    fs::write(&file, source).unwrap();
    let db = state.path().join("db");
    let open = || CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    let facts = open();
    fs::write(&use_file,"import type {Store as S, Decoy} from './model'\nexport function send(s:S, d:Decoy){s.put();d.put()}\n").unwrap();
    let check = |f: &CodeFacts, want: usize| {
        let r = typed_review(f, "method:model.ts:put:2", 10);
        let hits: Vec<_> = r["review"]["sites"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|x| x["match_kind"] == "typescript_parameter")
            .collect();
        assert_eq!(hits.len(), want, "{r}");
        if want != 0 {
            assert_eq!(hits[0]["call_position"], "2:37");
            assert_eq!(hits[0]["evidence"]["confidence"], "conditional");
            assert_eq!(hits[0]["evidence"]["file_path"], "use.ts");
            assert_eq!(hits[0]["receiver_line"], 2);
            assert!(hits[0]["receiver_binding"]
                .as_str()
                .unwrap()
                .contains("Store at model.ts:1"));
        }
        assert!(r["affected"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["witness"]["kind"] == "imports"));
        assert_eq!(r["tests"], serde_json::json!([]));
    };
    check(&facts, 1);
    for text in ["Symbol.iterator", "Symbol.asyncIterator"] {
        fs::write(&file, source.replace("Symbol.toStringTag", text)).unwrap();
        check(&facts, 1);
    }
    fs::write(&file, source).unwrap();
    check(&facts, 1);
    let stamp = fs::metadata(&file).unwrap().modified().unwrap();
    fs::write(
        &file,
        source.replace("Symbol.toStringTag", "Shadow.toStringTag"),
    )
    .unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    check(&facts, 0);
    check(&open(), 0);
    for bad in [
        format!("const Symbol={{toStringTag:'put'}};\n{source}").replace(";\n", "; "),
        format!("import {{Symbol}} from './fake'; {source}"),
        format!("{source}Symbol.toStringTag='put'"),
        source.replace("Symbol.toStringTag", "Symbol.other"),
        source.replace("Symbol.toStringTag", "Symbol['iterator']"),
        source.replace("Symbol.toStringTag", "'put'"),
        source.replace("Symbol.toStringTag", "key"),
        source.replace("get [", "[key](){} get ["),
        source.replace("get [", "put(){} get ["),
        format!("{source}globalThis.Symbol = shim"),
    ] {
        fs::write(&file, &bad).unwrap();
        check(&facts, 0);
    }
    fs::write(&file, source).unwrap();
    check(&facts, 1);
    check(&open(), 1);
}
#[test]
fn known_option_keys_do_not_promote_unknown_assignments_or_other_receivers() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("a.js");
    let db = state.path().join("db");
    let initial = r#""use strict";
class Store {
    put() {}
    send(opts) {
        Object.assign(opts, {out: cb && (err => err)});
        this.put()
    }
}
module.exports = Store;
"#;
    let open = || CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    fs::write(&file, initial).unwrap();
    let f = open();
    let check = |facts: &CodeFacts, yes: bool| {
        let sites = calls(facts, "send");
        assert!(!sites.is_empty());
        let confirmed = sites
            .iter()
            .filter(|c| c["evidence"]["confidence"] == "static")
            .collect::<Vec<_>>();
        assert_eq!(
            confirmed.len(),
            usize::from(yes),
            "{} {sites:?}",
            fs::read_to_string(&file).unwrap()
        );
        if yes {
            assert_eq!(confirmed[0]["to"]["id"], "method:a.js:put:3");
            assert_eq!(confirmed[0]["receiver_binding"], "javascript_this");
        }
    };
    check(&f, true);
    let stamp = fs::metadata(&file).unwrap().modified().unwrap();
    fs::write(&file, initial.replace("out:", "put:")).unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    check(&f, false);
    check(&open(), false);
    let obj = "{out: cb && (err => err)}";
    for other in [
        initial.replace(obj, "{[slot]: cb}"),
        initial.replace(obj, "{'put': cb}"),
        initial.replace(obj, "{...opts}"),
        initial.replace(obj, "{get out(){return 1}}"),
        initial.replace(obj, "{__proto__: obj}"),
        initial.replace(obj, "{constructor: C}"),
        initial.replace(obj, "{put: cb,out: cb}"),
        initial.replace(obj, "{out: cb},other"),
        initial.replace(obj, "other"),
        initial.replace("opts, {", "this, {"),
        initial.replace("opts, {", "other, {"),
        initial.replace("Object.assign", "Object['assign']"),
        initial.replace("Object.assign", "custom.assign"),
        initial.replace("Object.assign", "Object.assign.call"),
        initial.replace("Object.assign", "Object?.assign"),
        initial.replace("Object.assign", "Object.assign?."),
        initial.replace("Object.assign", "const Object=custom; Object.assign"),
        initial.replace("Object.assign", "const copy=Object.assign; Object.assign"),
        initial.replace("Object.assign", "Object.assign=other; Object.assign"),
        initial.replace("Object.assign", "Object.assign(opts,other); Object.assign"),
        initial.replace("Object.assign", "globalThis.Object=custom; Object.assign"),
        initial.replace("Object.assign", "opts=this; Object.assign"),
        initial.replace("    put()", "    set out(f){this.put=f}\n    put()"),
        initial.replace("    put()", "    [key](){}\n    put()"),
        initial.replace("    put()", "    get out(){return 2}\n    put()"),
        initial.replace("Store {", "Store extends Other {"),
        format!("{initial}Store.prototype.put = changed;"),
    ] {
        fs::write(&file, &other).unwrap();
        check(&f, false);
    }
    fs::write(&file, initial).unwrap();
    check(&f, true);
    let side = root.path().join("override.js");
    fs::write(
        &side,
        "const Store = require('./a.js'); class User extends Store {put(){}}",
    )
    .unwrap();
    check(&f, false);
    fs::remove_file(side).unwrap();
    check(&f, true);
}

#[test]
fn abstract_owner_concrete_calls_are_only_lexical() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("app.ts");
    let src = r#"abstract class Owner {
    put() {}
    abstract other(): void
    run() {
        this.put()
        this.other()
        const cb = () => this.put()
        function shadow() { this.put() }
        this.put?.()
    }
}
class Child extends Owner {
    override put() {}
    other() {}
    take() { this.put() }
}
"#;
    fs::write(&file, src).unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let page = || {
        facts
            .impact(ImpactOptions {
                symbol: "method:app.ts:put:2",
                file_path: None,
                max_depth: Some(1),
                limit: Some(20),
            })
            .unwrap()
    };
    let res = page();
    assert_eq!(res["affected"], serde_json::json!([]));
    assert_eq!(res["tests"], serde_json::json!([]));
    let sites = res["review"]["sites"]
        .as_array()
        .unwrap_or_else(|| panic!("{res}"));
    assert_eq!(sites.len(), 2, "{res}");
    for (site, line) in sites.iter().zip([5, 7]) {
        assert_eq!(site["match_kind"], "lexical_this");
        assert_eq!(site["evidence"]["confidence"], "conditional");
        assert_eq!(site["evidence"]["start_line"], line);
    }
    fs::write(file, src.replace("this.other()", "this.put = fn")).unwrap();
    let changed = page();
    assert!(changed["review"]["sites"].is_null(), "{changed}");
}

#[test]
fn generator_overload_separator_only_preserves_review() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("app.ts");
    let src = r#"class Owner {
    put() {}
    iter(n: number): Generator<number, void, void>
    *iter(n: number) {
        this.put()
        function shadow() { this.put() }
        yield n
    }
}
class Other { put() {} run() { this.put() } }
"#;
    fs::write(&file, src).unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let page = || {
        facts
            .impact(ImpactOptions {
                symbol: "method:app.ts:put:2",
                file_path: None,
                max_depth: Some(1),
                limit: Some(20),
            })
            .unwrap()
    };
    let res = page();
    assert_eq!(res["affected"], serde_json::json!([]));
    assert_eq!(res["tests"], serde_json::json!([]));
    let sites = res["review"]["sites"]
        .as_array()
        .unwrap_or_else(|| panic!("{res}"));
    assert_eq!(sites.len(), 1, "{res}");
    assert_eq!(sites[0]["match_kind"], "lexical_this");
    assert_eq!(sites[0]["evidence"]["confidence"], "conditional");
    assert_eq!(sites[0]["evidence"]["start_line"], 5);
    for broken in [
        src.replace("*iter", "*next"),
        src.replace("    *iter", "    *iter("),
        src.replace("yield n", "yield n; this.put = fn"),
        format!("{src}const broken = ;"),
    ] {
        fs::write(&file, broken).unwrap();
        let stopped = page();
        assert!(stopped["review"]["sites"].is_null(), "{stopped}");
        assert_eq!(stopped["affected"], serde_json::json!([]));
    }
}

#[test]
fn computed_getter_on_a_sibling_does_not_hide_module_local_this_calls() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("app.ts");
    let src = r#"import { key } from "./keys"
class Box {
    get [key]() { return 1 }
    put() {}
    read() { this.put() }
}
class Local {
    put() {}
    send(b: Box) { b.put(); this.put() }
}
export class Api {
    #worker: Local
    constructor() { this.#worker = new Local() }
    put() {}
    forward() { this.put() }
}
"#;
    fs::write(&file, src).unwrap();
    fs::write(root.path().join("keys.ts"), "export const key = 'put'").unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let bound = |caller: &str| {
        calls(&facts, caller)
            .into_iter()
            .filter(|c| c["evidence"]["confidence"] == "static")
            .map(|c| c["to"]["id"].clone())
            .collect::<Vec<_>>()
    };
    let expected = vec![serde_json::json!("method:app.ts:put:8")];
    assert_eq!(bound("send"), expected);
    assert!(bound("read").is_empty());
    assert!(bound("forward").is_empty());
    let peer = root.path().join("peer.ts");
    fs::write(&peer, "class Extra { put() {} }").unwrap();
    assert!(bound("send").is_empty());
    fs::remove_file(&peer).unwrap();
    assert_eq!(bound("send"), expected);
    for changed in [
        src.replace("class Local", "export class Local"),
        format!("{src}export {{ Local }}"),
        format!("{src}class Derived extends Local {{ put() {{}} }}"),
        format!("{src}const Alias = Local"),
        format!("{src}const c = new Local().constructor"),
        format!("{src}Object.assign(Local.prototype, changes)"),
        src.replace("this.put() }", "this.put = other; this.put() }"),
        src.replace("this.put() }", "this[key] = other; this.put() }"),
        src.replace("class Local {", "class Local { get [key]() { return 1 }"),
        src.replace("get [key]", "get [run()]"),
        src.replace("class Local {", "class Local extends Base {"),
        src.replace(
            "class Local {",
            "class Local { constructor(public put: Function) {}",
        ),
    ] {
        fs::write(&file, &changed).unwrap();
        assert!(bound("send").is_empty(), "{changed}");
    }
    fs::write(&file, src).unwrap();
    assert_eq!(bound("send"), expected);
}

#[test]
fn typed_parameter_can_review_one_unshadowed_same_module_base_method() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let decl = root.path().join("model.ts");
    let src = r#"export class Base {
    put() {}
}
export class Other { put() {} }
export class Child extends Base {
    get [Symbol.toStringTag]() { return "Child" }
    read() { return 1 }
}
"#;
    let caller = r#"import type { Child as C, Other } from './model'
export function test_run(c: C, b: Other) {
   c.put(); b.put();
   return () => c.put()
}
"#;
    fs::write(&decl, src).unwrap();
    fs::write(root.path().join("ui.ts"), caller).unwrap();
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let verify = |facts: &CodeFacts, count| {
        let page = typed_review(facts, "method:model.ts:put:2", 20);
        assert!(page["affected"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["witness"]["kind"] == "imports"));
        assert_eq!(page["tests"], serde_json::json!([]));
        let sites: Vec<_> = page["review"]["sites"]
            .as_array()
            .into_iter()
            .flatten()
            .collect();
        assert_eq!(sites.len(), count, "{page}");
        for (v, line) in sites.iter().zip([3, 4]) {
            assert_eq!(v["match_kind"], "typescript_parameter");
            assert_eq!(v["evidence"]["confidence"], "conditional");
            assert_eq!(v["evidence"]["start_line"], line);
            let binding = v["receiver_binding"].as_str().unwrap();
            assert!(binding.contains("Child at model.ts:5"), "{page}");
            assert!(binding.contains("extends Base at model.ts:1"), "{page}");
        }
    };
    let f = open();
    verify(&f, 2);
    for item in [
        "put() {}",
        "override put() {}",
        "put = alt",
        "get put(){ return alt }",
        "['put']() {}",
        "[key]() {}",
        "constructor(public put: Function) { super() }",
        "change() { this.put = other }",
        "change() { this[key] = other }",
        "change() { const alias=this; alias[key] = other }",
        "constructor(){ super(); return other }",
    ] {
        fs::write(&decl, src.replace("read() { return 1 }", item)).unwrap();
        verify(&f, 0);
        fs::write(&decl, src).unwrap();
        verify(&f, 2);
    }
    for alt in [
        src.replace("extends Base", "extends Other"),
        src.replace("extends Base", "extends mixin(Base)"),
        src.replace("extends Base", ""),
        src.replace("class Base {", "class Base extends Child {"),
        src.replace("export class Child", "@change export class Child"),
        format!("{src}Child.prototype.put = other"),
        format!("{src}Base = Other"),
        format!("{src}interface Base {{}}"),
        format!("{src}Object.defineProperty(Child.prototype, 'put', {{ value: other }})"),
    ] {
        fs::write(&decl, alt).unwrap();
        verify(&f, 0);
    }
    drop(f);
    fs::write(&decl, src).unwrap();
    verify(&open(), 2);
}

#[test]
fn same_spelling_in_disjoint_functions_preserves_only_local_constructions() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("app.ts");
    let src = r#"export class Worker {
    constructor(n:number) { this.count = n }
    put() {}
    run(f:any) { f.call(this) }
}
export function send(){
    const item = new Worker(1)
    const doc = item.put()
    Object.defineProperty(doc, 'flag', {value: item.count})
    return doc
}
export function again() {
    const item = new Worker(2)
    return item.put()
}
export function other(item) { return item.put() }
"#;
    fs::write(&file, src).unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let hits = |caller| {
        calls(&f, caller)
            .into_iter()
            .filter(|c| c["evidence"]["confidence"] == "static")
            .map(|c| c["to"]["id"].clone())
            .collect::<Vec<_>>()
    };
    let want = vec![serde_json::json!("method:app.ts:put:3")];
    assert_eq!(hits("send"), want);
    assert_eq!(hits("again"), want);
    assert!(hits("other").is_empty());
    let plain = src.replace("f.call(this)", "").replace(
        "Object.defineProperty(doc, 'flag', {value: item.count})",
        "",
    );
    fs::write(&file, plain).unwrap();
    assert_eq!(hits("send"), want);
    assert_eq!(hits("again"), want);
    assert!(hits("other").is_empty());
    let enter = "const item = new Worker(1)";
    for negative in [
        src.replace(enter, "const item = new Other(1)"),
        src.replace(enter, "const item = new Worker(1); publish(item)"),
        src.replace(enter, "const item = new Worker(1); const alias=item"),
        src.replace("send()", "send(item)"),
        src.replace("send()", "send(Worker)"),
        src.replace("item.put()", "item?.put()"),
        src.replace("item.put()", "item.put?.()"),
        src.replace("item.put()", "((item) => item.put())(other)"),
        src.replace("item.put()", "(()=>item.put())()"),
        src.replace("'flag'", "'put'"),
        src.replace("this.count = n", "this.count=n; escape(this)"),
        src.replace("this.count = n", "this.run(escape)"),
        src.replace("this.count = n", "return replacement"),
        src.replace("this.count = n", "this.put=other"),
        src.replace("const doc", "item[key]=replacement;const doc"),
        format!("{src} Worker.prototype.put = other"),
        format!("{src} const Alias=Worker"),
    ] {
        fs::write(&file, &negative).unwrap();
        assert!(hits("send").is_empty(), "{negative}");
    }
    fs::write(&file, src).unwrap();
    assert_eq!(hits("send"), want);
}

#[test]
fn parameter_dispatch_isolated_from_lexical_methods() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = root.path().join("bag.ts");
    let source = "export class Bag {\n  put() {}\n  send() { return this.put(); }\n  cleanup<T>(obj: T, key: string) { return (obj as T)[(key as string)]?.(); }\n}\n";
    let f =
        CodeFacts::open_with_lsp(root.path(), state.path().join("state"), LspMode::Off).unwrap();
    for (src, expected) in [
        (source.to_owned(), 1),
        (source.replace("return (obj", "obj = this; return (obj"), 0),
        (source.replace("(obj as T)", "(this as T)"), 0),
        (source.replace("?.();", "?.(this);"), 0),
        (
            source.replace("return (obj", "this[key] = f; return (obj"),
            0,
        ),
        (source.replace("?.();", "= fn;"), 0),
        (source.replace("return (obj", "obj.put = f; return (obj"), 0),
        (
            source.replace("return (obj", "if (key) return this; return (obj"),
            1,
        ),
        (source.to_owned(), 1),
    ] {
        fs::write(&path, &src).unwrap();
        let rows = calls(&f, "send");
        assert_eq!(
            rows.iter()
                .filter(|x| x["evidence"]["confidence"] == "static")
                .count(),
            expected,
            "{src}\n{rows:?}"
        );
        assert!(calls(&f, "cleanup")
            .iter()
            .all(|x| x["evidence"]["confidence"] != "static"));
    }
}

#[test]
fn unrelated_class_names_do_not_stand_in_for_overrides() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let src =
        "class Bag<T> implements Container<T> { put(){} send() {this.put();} }\nexport { Bag };";
    let sibling = "export class Bin { put(){} }";
    let peer = root.path().join("peer.ts");
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let check = |f: &CodeFacts, flag: bool| {
        let rows = calls(f, "send");
        let proven = rows
            .iter()
            .filter(|x| x["evidence"]["confidence"] == "static")
            .collect::<Vec<_>>();
        assert_eq!(
            proven.len(),
            usize::from(flag),
            "{:?} {rows:?}",
            fs::read_to_string(&peer)
        );
        if flag {
            assert_eq!(proven[0]["to"]["id"], "method:app.ts:put:1");
        }
    };
    fs::write(root.path().join("app.ts"), src).unwrap();
    fs::write(&peer, sibling).unwrap();
    let f = open();
    check(&f, true);
    for bad in [
        "import {Bag} from './app'; export class Bin extends Bag {put(){}}",
        "class Bin { put(){} }",
        "export class Bag {put(){}}",
        "import {Bag} from './app'; Bag.prototype.put=bad; export class Bin {put(){}}",
        "export class Bin extends External {put(){}}",
        "import {Bag as B} from './app'; export class Bin extends B {put(){}}",
        "import {Bag} from './app'; export class Box {} Box = Bag; export class Bin extends Box {put(){}}",
        "import {Bag} from './app'; export class Box {} ({Box} = {Box:Bag}); export class Bin extends Box {put(){}}",
        "export class Box {} eval('Box=Bag'); export class Bin extends Box {put(){}}",
        "export class Bin { put(){} } export class Weak extends Bag { put(){} }",
    ] {
        fs::write(&peer, bad).unwrap();
        check(&f, false);
        check(&open(), false);
        fs::write(&peer, sibling).unwrap();
        check(&f, true);
    }
    let base = "export class Box { other(){} }\nexport class Bin extends Box { put(){} }";
    fs::write(&peer, base).unwrap();
    check(&f, true);
    let stamp = fs::metadata(&peer).unwrap().modified().unwrap();
    fs::write(&peer, base.replace("extends Box", "extends Bag")).unwrap();
    fs::File::options()
        .write(true)
        .open(&peer)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    check(&f, false);
    fs::write(&peer, base).unwrap();
    check(&open(), true);
    fs::write(
        root.path().join("patch.ts"),
        "import {Bag} from './app'; class Sub extends Bag {put = fn;}",
    )
    .unwrap();
    check(&f, false);
}
#[test]
fn commonjs_class_requires_closed_loader_and_own_plain_methods() {
    let dir = tempdir().unwrap();
    let state = tempdir().unwrap();
    let module = dir.path().join("engine.js");
    let original = "'use strict';\nmodule.exports = class Engine {\nconstructor(flag = require('debug')) {this.flag=flag;}\nput(v) {return v;}\nsend(){return this.put(1);}\n};";
    let site = dir.path().join("consumer.js");
    let use_it =
        "const Local=require('./engine');\nconst e=new Local();\nfunction run(){return e.put(2);}";
    let other = dir.path().join("other.js");
    fs::write(&module, original).unwrap();
    fs::write(&site, use_it).unwrap();
    fs::write(&other, "class Decoy { put(){} }").unwrap();
    let open =
        || CodeFacts::open_with_lsp(dir.path(), state.path().join("db"), LspMode::Off).unwrap();
    let expect = |svc: &CodeFacts, bound: bool| {
        for (caller, token, hint) in [
            ("send", "5:19", "javascript_this"),
            ("run", "3:24", "javascript_commonjs_constructor"),
        ] {
            let rows = calls(svc, caller);
            let proven = rows
                .iter()
                .filter(|e| e["evidence"]["confidence"] == "static")
                .collect::<Vec<_>>();
            assert_eq!(
                proven.len(),
                usize::from(bound),
                "{caller} {rows:?} {:?} {:?}",
                fs::read_to_string(&other),
                fs::read_to_string(&module)
            );
            if bound {
                assert_eq!(proven[0]["to"]["id"], "method:engine.js:put:4");
                assert_eq!(proven[0]["call_position"], token);
                assert_eq!(proven[0]["receiver_binding"], hint);
            }
        }
    };
    let f = open();
    expect(&f, true);
    expect(&open(), true);
    for bad in [
        "module.exports=require('./engine');",
        "const E=require('./engine.js'); E.prototype.put=fake;",
        "const ref=require('./engine'); const e=new ref(); expose(e);",
        "const ref=require('./engine'); const e=new ref(); e[k]();",
        "const ref=require('./engine'); const e=new ref(); e.__defineGetter__('put', fn);",
        "const ref=require('./engine'); const e=new ref(); e.constructor.prototype.put=evil;",
        "const ref=require('./engine'); const e=new ref(); e.put.call({});",
        "const ref=require('./engine'); const e=new ref(); const alias=e;",
        "const F=require('./engine'); class X extends F {}",
        "const F=require('./engine'); function x(F) {new F();}",
        "const F=require('.//engine'); F.prototype.put=f;",
        "const G=require('./engine'); const e=new G(); function x(e){return e.put();}",
        "const loader=require; loader('./engine').prototype.put=fake;",
        "const cache=require.cache;",
        "require.main.require('./engine');",
        "const patch = module.constructor;",
        "const list=module.children;",
        "import E from './engine.js';",
        "import('./engine.js');",
        "require(path);",
        "require('module').createRequire(path);",
        "eval(code);",
        "const x=require('node:module');",
    ] {
        fs::write(&other, bad).unwrap();
        expect(&f, false);
        expect(&open(), false);
        fs::write(&other, "").unwrap();
        expect(&f, true);
    }
    for addition in [
        "this.put=other;",
        "return other;",
        "Object.assign(this,params);",
        "unknown(this);",
        "this[key]=bad;",
        "Engine.prototype.put=bad;",
        "leak(super.valueOf());",
    ] {
        fs::write(&module, original.replace("this.flag=flag;", addition)).unwrap();
        expect(&f, false);
    }
    fs::write(&module, original).unwrap();
    expect(&f, true);
    for v in [
        "; e.put=bad;",
        "; E=e;",
        "; e.constructor.prototype.put=x;",
        "; const alias=Local;",
    ] {
        fs::write(&site, format!("{use_it}{v}")).unwrap();
        expect(&f, false);
    }
    fs::write(&site, use_it).unwrap();
    expect(&f, true);
    let alt = dir.path().join("engine.ts");
    fs::write(&alt, "export const foo=2").unwrap();
    expect(&f, false);
    fs::remove_file(alt).unwrap();
    expect(&open(), true);
    fs::remove_file(&module).unwrap();
    assert!(calls(&f, "run")
        .iter()
        .all(|r| r["evidence"]["confidence"] != "static"));
}
#[test]
fn commonjs_literal_table_calls_are_guards_never_selected_targets() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::write(
        root.path().join("base.js"),
        "module.exports=class A {\n put(){}\n send(){this.put();}\n};",
    )
    .unwrap();
    fs::write(
        root.path().join("loader.js"),
        "if(typeof module!=='undefined') module.exports = {};",
    )
    .unwrap();
    let table="const A=require('./base'); const items=[{key:'put', n:1}];\nfunction group(){let obj;setup(()=>{obj=new A();});items.forEach(function(row){it(row.key,()=>{obj[row.key](row.n);});});}";
    let user = root.path().join("reader.js");
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let check = |src: &str, want: bool| {
        fs::write(&user, src).unwrap();
        let data = facts
            .impact(ImpactOptions {
                symbol: "put",
                file_path: None,
                max_depth: None,
                limit: None,
            })
            .unwrap();
        let callers = calls(&facts, "send");
        assert_eq!(
            callers
                .iter()
                .any(|e| e["evidence"]["confidence"] == "static"),
            want,
            "{src} {callers:?}"
        );
        assert!(!serde_json::to_string(&data["affected"])
            .unwrap()
            .contains("reader.js"));
    };
    check(table, true);
    for bad in [
        table.replace("key:'put'", "key:'constructor'"),
        table.replace("key:'put'", "key:'other'"),
        table.replace("key:'put'", "key:dynamic"),
        table.replace("row.key]", "unknown]"),
        table.replace("it(row.key", "row.key='other';it(row.key"),
        table.replace("it(row.key", "expose(row);it(row.key"),
        table.replace("it(row.key", "it(items,"),
        table.replace("it(row.key", "let row='bad';it(row.key"),
        table.replace("it(row.key", "obj=foreign;it(row.key"),
        table.replace("it(row.key", "obj[row.key]=other;it(row.key"),
        table.replace("setup(", "expose(obj);setup("),
        table.replace("const items", "let items"),
        table.replace("row.key]", "row.n]"),
        table.replace("key:'put'", "key:'put',key:'constructor'"),
        table.replace("row.key]", "row.key].call"),
        table.replace("key:'put'", "...other,key:'put'"),
        format!("{table} items[0].key='miss';"),
        format!("{table} function test(row){{return obj[row.key]();}}"),
        table.replace(
            "obj=new A();",
            "obj=new A();obj.constructor.prototype.put=spy;",
        ),
    ] {
        check(&bad, false);
    }
    check(table, true);
}
#[test]
fn commonjs_alternate_loads_revoke_proofs_and_unchanged_consumers_recover() {
    let dir = tempdir().unwrap();
    let state = tempdir().unwrap();
    let plugin = dir.path().join("plugin.cjs");
    fs::write(
        dir.path().join("base.js"),
        "module.exports=class B {\n put(){}\n send(){this.put()}\n}",
    )
    .unwrap();
    fs::write(
        dir.path().join("read.js"),
        "const W=require('./base.js');const w=new W();function act(){w.put()}",
    )
    .unwrap();
    let open =
        || CodeFacts::open_with_lsp(dir.path(), state.path().join("db"), LspMode::Off).unwrap();
    let check = |f: &CodeFacts, want: bool| {
        for which in ["act", "send"] {
            let data = calls(f, which);
            assert_eq!(
                data.iter().any(|v| v["evidence"]["confidence"] == "static"),
                want,
                "{which} {data:?} {:?}",
                fs::read_to_string(&plugin)
            );
        }
    };
    let f = open();
    check(&f, true);
    for src in [
        "const x=process.getBuiltinModule('module');",
        "const via=arguments[1];via('./base');",
        "Function(code)();",
        "const v=module['require'];",
        "const me=process.mainModule;",
        "const E=require('./base');E.prototype.put=no;",
        "const a=module; a.exports={};",
        "const {createRequire: load}=custom;load('./base');",
        "const leaked=require.cache[require.resolve('./base')];",
    ] {
        fs::write(&plugin, src).unwrap();
        check(&f, false);
        check(&open(), false);
        fs::write(&plugin, "typeof module !== 'undefined';").unwrap();
        check(&f, true);
    }
    let before = "const W=require('./base');const w=new W();w.put();";
    let after = before.replace("w.put();", "pass(w);");
    let extra = dir.path().join("extra.js");
    fs::write(&extra, before).unwrap();
    check(&f, true);
    let t = fs::metadata(&extra).unwrap().modified().unwrap();
    assert_eq!(before.len(), after.len());
    fs::write(&extra, after).unwrap();
    fs::File::options()
        .write(true)
        .open(&extra)
        .unwrap()
        .set_modified(t)
        .unwrap();
    check(&f, false);
    fs::rename(&extra, dir.path().join("extra.txt")).unwrap();
    check(&open(), true);
}
#[test]
fn fresh_null_dictionary_write_in_loop_requires_an_unshadowed_factory() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let src="class A {\n put(){}\n send(){this.put();}\n async collect(entries){const output=Object.create(null);for await (const e of entries){if(e){output[e.name]=await e.value();}} log(output);return output;}\n}";
    let check = |source: &str, want: bool| {
        fs::write(root.path().join("table.js"), source).unwrap();
        let data = calls(&facts, "send");
        assert_eq!(
            data.iter().any(|e| e["evidence"]["confidence"] == "static"),
            want,
            "{source} {data:?}"
        );
        if want {
            assert_eq!(data[0]["call_position"], "3:13");
        }
    };
    check(src, true);
    for bad in [
        src.replace("collect(entries)", "collect(entries,Object)"),
        format!("const Object=fake; {src}"),
        format!("Object.create=replace; {src}"),
        format!("const alias=Object; alias.create=replace; {src}"),
        src.replace("create(null)", "create(this)"),
        src.replace("Object.create(null)", "make()"),
        src.replace("Object.create(null)", "this"),
        src.replace("if(e){", "if(e){let output=this;"),
        src.replace("if(e){", "if(e){alias(output);"),
        src.replace("if(e){", "if(e){const x=output;"),
        src.replace("const e of", "const output of"),
        src.replace("const output=", "let output="),
        src.replace("return output;", "return this[which]=fn;"),
    ] {
        check(&bad, false);
    }
    check(src, true);
}
#[test]
fn readonly_injected_parameters_are_conditional_and_rebind_after_edits() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let caller = root.path().join("reader.ts");
    let provider = root.path().join("lib.ts");
    let model = "export class Sink {\n put(){}\n}\nexport class Peer { put(){} }";
    let sample="import type {Sink as S} from './lib';\n@Managed()\nexport class Worker {\n constructor(private readonly sink:S){}\n fire(){this.sink.put();return ()=>this.sink.put()}\n}";
    fs::write(&provider, model).unwrap();
    fs::write(&caller, sample).unwrap();
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let f = open();
    let expect = |svc: &CodeFacts, src: &str, want: usize| {
        fs::write(&caller, src).unwrap();
        for (id, count) in [("method:lib.ts:put:2", want), ("method:lib.ts:put:4", 0)] {
            let page = typed_review(svc, id, 20);
            let sites = page["review"]["sites"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|r| r["match_kind"] == "typescript_readonly_field")
                .collect::<Vec<_>>();
            assert_eq!(sites.len(), count, "{src} {page}");
            for row in sites {
                assert_eq!(row["evidence"]["confidence"], "conditional");
                assert_eq!(row["field_evidence"]["file_path"], "reader.ts");
                assert_eq!(row["field_evidence"]["start_line"], 4);
                assert_eq!(
                    row["evidence"]["source_hash"],
                    row["field_evidence"]["source_hash"]
                );
                assert_eq!(row["receiver_line"], 4);
                assert!(row["receiver_binding"]
                    .as_str()
                    .unwrap()
                    .contains("Sink at lib.ts:1"));
                assert!(row["receiver_binding"].as_str().unwrap().contains("sink"));
                assert_eq!(row["evidence"]["start_line"], 5);
            }
            assert_eq!(page["tests"], serde_json::json!([]));
            assert!(page["affected"]
                .as_array()
                .unwrap()
                .iter()
                .all(|v| v["witness"]["kind"] == "imports"));
        }
    };
    expect(&f, sample, 2);
    expect(&open(), sample, 2);
    for bad in [
        sample.replace("readonly ", ""),
        sample.replace("private readonly ", ""),
        sample.replace("sink:S", "sink?:S"),
        sample.replace("sink:S", "sink:S | undefined"),
        sample.replace("fire(){", "fire(){this.sink=other;"),
        sample.replace("fire(){", "fire(){this.sink.put=f;"),
        sample.replace("fire(){", "fire(){(this as any).sink=x;"),
        sample.replace("fire(){", "fire(){this['sink']=other;"),
        sample.replace("fire(){", "fire(){Object.assign(this,other);"),
        sample.replace("fire(){", "fire(){alias(this.sink);"),
        sample.replace("fire(){", "fire(){let a=this.sink;"),
        sample.replace("fire(){", "static fire(){"),
        sample.replace("fire(){", "fire(this:Other){"),
        sample.replace("fire(){", "sink:S; fire(){"),
        sample.replace("class Worker", "class Worker<S>"),
        sample.replace("class Worker", "class Worker extends Parent"),
        sample.replace("this.sink.", "other.sink."),
        sample.replace("this.sink.", "this.sink?."),
        sample.replace(
            "fire(){this.sink.put();return ()=>this.sink.put()}",
            "fire(){return function(){this.sink.put()}}",
        ),
    ] {
        expect(&f, &bad, 0);
    }
    expect(&f, sample, 2);
    fs::write(&provider, model.replace("export class Sink", "class Sink")).unwrap();
    expect(&f, sample, 0);
    fs::write(&provider, model).unwrap();
    expect(&open(), sample, 2);
    fs::write(root.path().join("lib.js"), "module.exports={};").unwrap();
    expect(&f, sample, 0);
}
#[test]
fn dotted_extensionless_type_names_never_retarget_a_sibling_runtime_file() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let decl = "export class Target { put(){} }";
    fs::write(root.path().join("a.port.ts"), decl).unwrap();
    fs::write(root.path().join("a.ts"), decl).unwrap();
    let check = |name: &str, n: usize| {
        let src =
            format!("import type {{Target}} from '{name}';function send(a:Target){{a.put()}}");
        fs::write(root.path().join("c.ts"), src).unwrap();
        for (file, count) in [("a.port.ts", n), ("a.ts", 0)] {
            let data = typed_review(&f, &format!("method:{file}:put:1"), 10);
            assert_eq!(
                data["review"]["sites"].as_array().map_or(0, Vec::len),
                count,
                "{name} {data}"
            );
        }
    };
    check("./a.port", 1);
    check("./a.port.js", 1);
    for spec in [
        "./a.port.js.js",
        "./a.port.ts.js",
        "./a.port.js.ts",
        "./a.port?query",
        "a.port",
    ] {
        check(spec, 0);
    }
    let other = root.path().join("a.port.js");
    fs::write(&other, "export const Target = Plugin").unwrap();
    check("./a.port", 0);
    fs::remove_file(other).unwrap();
    check("./a.port", 1);
}
#[test]
fn inherited_readonly_review_requires_a_single_unshadowed_local_interface() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let folder = root.path().join("types");
    fs::create_dir_all(folder.join("work")).unwrap();
    let svc = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    fs::write(
        root.path().join("api.ts"),
        "export class Port {\n put() {}\n}\nexport class Peer { put(){} }",
    )
    .unwrap();
    let src="import type {Port} from '../api';\ninterface Common {\n readonly writer: Port\n}\nexport interface Options extends Common {enabled: boolean}";
    let run="import type { Options as Config } from '..';\nexport function run(c: Config){const { writer: out }=c;out.put();}";
    fs::write(folder.join("work/use.ts"), run).unwrap();
    let check = |decl: &str, yes: bool| {
        fs::write(folder.join("index.ts"), decl).unwrap();
        let data = typed_review(&svc, "method:api.ts:put:2", 8);
        let rows = data["review"]["sites"]
            .as_array()
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), usize::from(yes), "{decl} {data}");
        if yes {
            let r = rows[0];
            assert_eq!(r["match_kind"], "typescript_readonly_field");
            assert_eq!(r["evidence"]["confidence"], "conditional");
            assert_eq!(r["evidence"]["file_path"], "types/work/use.ts");
            assert_eq!(r["field_evidence"]["file_path"], "types/index.ts");
            assert_eq!(r["field_evidence"]["start_line"], 3);
            assert!(
                r["receiver_binding"]
                    .as_str()
                    .unwrap()
                    .contains("extends Common at types/index.ts:2"),
                "{r}"
            );
            assert_eq!(r["receiver_line"], 2);
        }
        assert_eq!(data["tests"], serde_json::json!([]));
        assert!(data["affected"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["witness"]["kind"] == "imports"));
    };
    check(src, true);
    for s in [
        src.replace("enabled: boolean", "writer: unknown"),
        src.replace("enabled: boolean", "readonly writer?: Port"),
        src.replace("enabled: boolean", "[field: string]: Port"),
        src.replace("enabled: boolean", "['writer']: Port"),
        src.replace("enabled: boolean", "writer(): void"),
        src.replace("extends Common", "extends Common, Other"),
        src.replace("extends Common", "extends Another.Common"),
        src.replace("extends Common", "extends Common<string>"),
        src.replace("Common {", "Common extends Other {"),
        format!("{src}\ninterface Common {{x:number}}"),
        src.replace("readonly writer", "writer"),
        src.replace("readonly writer", "readonly writer?"),
        src.replace("interface Common", "class Common"),
        src.replace("interface Common", "interface Common<E>"),
    ] {
        check(&s, false);
    }
    check(src, true);
    fs::write(root.path().join("types.ts"), "export const x=2").unwrap();
    check(src, false);
    fs::remove_file(root.path().join("types.ts")).unwrap();
    check(src, true);
    fs::write(
        folder.join("work/use.ts"),
        run.replace("from '..'", "from '../index'"),
    )
    .unwrap();
    check(src, true);
    fs::write(
        folder.join("work/use.ts"),
        run.replace("out.put();", "out.put=other;out.put();"),
    )
    .unwrap();
    check(src, false);
}
#[test]
fn partial_js_tree_only_shows_current_file_local_receiver_syntax() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let main = root.path().join("model.ts");
    let src = "export class Service {\n put(){}\n go(k: string){ this.put(); this[k] = other; }\n}";
    let import = "import {Service} from './model'; function run(x:Service){x.put();}";
    fs::write(&main, src).unwrap();
    fs::write(root.path().join("use.ts"), import).unwrap();
    let gap = root.path().join("tmp.ts");
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let check = |f: &CodeFacts, status: &str, n: usize| {
        let page = typed_review(f, "method:model.ts:put:2", 16);
        assert_eq!(page["freshness"]["status"], status, "{page}");
        let rows = page["review"]["sites"]
            .as_array()
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), n, "{page}");
        if n > 0 {
            let x = rows[0];
            assert_eq!(x["match_kind"], "lexical_this");
            assert_eq!(x["call_position"], "3:21");
            assert_eq!(x["evidence"]["file_path"], "model.ts");
            assert_eq!(x["evidence"]["confidence"], "conditional");
            assert_eq!(
                x["evidence"]["source_hash"],
                page["definition"]["evidence"]["source_hash"]
            );
            if status == "partial" {
                assert_eq!(page["review"]["truncated"], true);
                assert!(page["review"]["note"].as_str().unwrap().contains("partial"));
            }
        }
        assert_eq!(page["tests"], serde_json::json!([]));
    };
    let f = open();
    check(&f, "fresh", 2);
    fs::write(&gap, [255, 254, 253]).unwrap();
    check(&f, "partial", 1);
    check(&open(), "partial", 1);
    fs::write(&main, [255, 254, 253]).unwrap();
    let page = typed_review(&f, "method:model.ts:put:2", 16);
    assert!(
        page["review"]["sites"]
            .as_array()
            .is_none_or(|s| s.is_empty()),
        "{page}"
    );
    fs::write(&main, src.replace("this.put", "peer.put")).unwrap();
    check(&f, "partial", 0);
    fs::write(&main, src).unwrap();
    check(&f, "partial", 1);
    fs::remove_file(gap).unwrap();
    check(&open(), "fresh", 2);
}

#[test]
fn local_super_calls_follow_the_nearest_prototype_and_retract_on_edits() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("app.ts");
    let input="export const marker = 1;\nabstract class First { put(){} }\nabstract class Parent extends First { put(){} }\nclass Middle extends Parent {}\nclass Kid extends Middle { put(){} send(){return ()=>super.put()} }";
    fs::write(root.path().join("other.ts"), "export class Decoy {put(){}}").unwrap();
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let f = open();
    let check = |f: &CodeFacts, source: &str, expected: Option<u32>| {
        fs::write(&file, source).unwrap();
        let rows = calls(f, "send");
        let matched = rows
            .iter()
            .filter(|c| c["evidence"]["confidence"] == "static")
            .collect::<Vec<_>>();
        assert_eq!(
            matched.len(),
            usize::from(expected.is_some()),
            "{source} {rows:?}"
        );
        if let Some(i) = expected {
            assert_eq!(matched[0]["to"]["id"], format!("method:app.ts:put:{i}"));
            assert_eq!(matched[0]["receiver_binding"], "typescript_super");
            assert!(matched[0]["call_position"]
                .as_str()
                .unwrap()
                .starts_with("5:"));
            assert_eq!(
                f.path("send", "method:other.ts:put:1", None).unwrap()["status"],
                "no_static_path"
            );
        }
    };
    check(&f, input, Some(3));
    check(
        &f,
        &input.replace("First { put(){} }\nclass Middle", "First {}\nclass Middle"),
        Some(2),
    );
    check(
        &open(),
        &input.replace(
            "Middle extends Parent {}",
            "Middle extends Parent { put(){} }",
        ),
        Some(4),
    );
    for bad in [
        input.replace("extends Middle", "extends External"),
        input.replace("extends Middle", "extends wrap(Middle)"),
        input.replace("extends First", "extends Middle"),
        input.replace(
            "Middle extends Parent {}",
            "Middle extends Parent { get put(){return other} }",
        ),
        input.replace(
            "Middle extends Parent {}",
            "Middle extends Parent { put=other }",
        ),
        input.replace(
            "Middle extends Parent {}",
            "Middle extends Parent { [key](){} }",
        ),
        input.replace(
            "Middle extends Parent {}",
            "Middle extends Parent { constructor(public put:Fn){super()} }",
        ),
        input.replace(
            "Parent extends First { put(){} }",
            "Parent extends First { abstract put(): void }",
        ),
        input.replace(
            "Parent extends First { put(){} }",
            "Parent extends First { private put(){} }",
        ),
        input.replace(
            "Parent extends First { put(){} }",
            "Parent extends First { put(){} put(){} }",
        ),
        input.replace("abstract class Parent", "export abstract class Parent"),
        input.replace("class Middle", "@Change class Middle"),
        input.replace("send(){", "static send(){"),
        input.replace("()=>super.put()", "{nested(){super.put()}}"),
        input.replace("super.put()", "super.put?.()"),
        input.replace("extends Parent", "extends Unknown"),
        format!("{input}\nMiddle.prototype.put=other;"),
        format!("{input}\nexport {{Middle as Other}};"),
        format!("{input}\nObject.setPrototypeOf(Kid.prototype, other);"),
        format!("{input}\nreplace(Parent);"),
        format!("{input}\nclass Middle {{put(){{}}}}"),
        format!("{input}\nParent=Another;"),
    ] {
        check(&f, &bad, None);
    }
    check(&f, input, Some(3));
}

#[test]
fn prototype_type_queries_are_not_runtime_mutations() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let db = state.path().join("db");
    let app = root.path().join("app.ts");
    fs::write(
        root.path().join("item.ts"),
        "export class Item {\n put(){}\n send(){this.put()}\n}",
    )
    .unwrap();
    fs::write(root.path().join("index.ts"), "export {Item} from './item'").unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), db, LspMode::Off).unwrap();
    let check = |body: &str, count: usize| {
        fs::write(
            &app,
            format!("import {{Item as X}} from './index';\n{body}"),
        )
        .unwrap();
        let result = calls(&f, "send");
        assert_eq!(
            result
                .iter()
                .filter(|c| c["evidence"]["confidence"] == "static")
                .count(),
            count,
            "{body} {result:?}"
        );
    };
    check("", 1);
    check("type A=Parameters<typeof X.prototype.put>;", 1);
    check("type B=typeof X.prototype;", 1);
    check("type B=typeof X.prototype; X.prototype.put=other;", 0);
    check("Object.assign(X.prototype,changes)", 0);
    check(
        "type A=Parameters<typeof X.prototype.put>;delete X.prototype.put",
        0,
    );
    check("typeof (X.prototype.put=other)", 0);
    check("type A=Parameters<typeof X.prototype.put>;", 1);
}

#[test]
fn named_class_construction_proves_the_first_direct_member_call_only() {
    let r = tempdir().unwrap();
    let state = tempdir().unwrap();
    let caller = r.path().join("api.ts");
    let target = r.path().join("item.ts");
    let src="import {Item as User} from './item.js';\nexport class Client {\n  run<T>(x:T){ const u=new User(x); return u.put(x); }\n  other(){const u=new User(1); u.put(1);u.put(2)}\n}";
    let decl="export class Item {\n  private values=new Set<string>();\n  constructor(private opt:unknown){}\n  put(x:unknown){return x}\n}";
    fs::write(&caller, src).unwrap();
    fs::write(&target, decl).unwrap();
    fs::write(r.path().join("other.ts"), "export class Item {put(){}}").unwrap();
    let open =
        || CodeFacts::open_with_lsp(r.path(), state.path().join("db"), LspMode::Off).unwrap();
    let f = open();
    let check = |f: &CodeFacts, func: &str, ok: bool| {
        let d = calls(f, func);
        let exact = d
            .iter()
            .filter(|e| e["evidence"]["confidence"] == "static")
            .collect::<Vec<_>>();
        assert_eq!(exact.len(), usize::from(ok), "{func} {d:?}");
        if ok {
            assert_eq!(exact[0]["to"]["id"], "method:item.ts:put:4");
            assert_eq!(exact[0]["receiver_binding"], "typescript_named_constructor");
        }
    };
    check(&f, "run", true);
    check(&f, "other", true);
    for bad in [
        src.replace("import {", "import type {"),
        src.replace("{Item", "{type Item"),
        src.replace("x:T", "x:T,User:any"),
        src.replace("const u=", "const User=Other;const u="),
        src.replace("new User(x)", "new Other(x)"),
        src.replace("const u", "let u"),
        src.replace("const u", "const u:any"),
        src.replace("return u.put(x)", "u.put=spy;return u.put(x)"),
        src.replace("return u.put(x)", "log(u);return u.put(x)"),
        src.replace("return u.put(x)", "return ()=>u.put(x)"),
        src.replace("u.put(x)", "u?.put(x)"),
        src.replace("u.put(x)", "u.put?.(x)"),
        src.replace("u.put(x)", "u.put(u)"),
        src.replace("u.put(x)", "u.put((u.put=f,x))"),
        format!("{src}\nUser.prototype.put=other;"),
        format!("{src}\nconst via=User;"),
        format!("{src}\nclass User {{put(){{}}}}"),
        format!("{src}\nObject.assign(User.prototype,{{put}});"),
    ] {
        fs::write(&caller, &bad).unwrap();
        check(&f, "run", false);
    }
    fs::write(&caller, src).unwrap();
    for bad in [
        decl.replace("class Item", "class Item extends Base"),
        decl.replace("export class", "@Wrap() export class"),
        decl.replace("export class", "class"),
        decl.replace("private opt", "private put"),
        decl.replace("unknown){}", "unknown){this.put=spy}"),
        decl.replace("unknown){}", "unknown){this[key]=spy}"),
        decl.replace("unknown){}", "unknown){return other}"),
        decl.replace("unknown){}", "unknown){log(this)}"),
        decl.replace("private values", "private put"),
        decl.replace("private values", "private [key]"),
        decl.replace("put(x:unknown){return x}", "get put(){return other}"),
        format!("{decl}\nItem.prototype.put=f;"),
        format!("{decl}\nconst via=Item;"),
        format!("{decl}\nexport interface Item {{ field:unknown }}"),
    ] {
        fs::write(&target, bad).unwrap();
        check(&f, "run", false);
    }
    fs::write(&target, decl).unwrap();
    check(&open(), "run", true);
    let side = r.path().join("swap.ts");
    fs::write(
        &side,
        "import {Item as X} from './item';X.prototype.put=spy",
    )
    .unwrap();
    check(&f, "run", false);
    fs::write(
        &side,
        "import {Item as X} from './item';X.prototype.get=spy",
    )
    .unwrap();
    check(&open(), "run", true);
    fs::write(r.path().join("item.js"), "export class Item {put(){}}").unwrap();
    check(&f, "run", false);
}

#[test]
fn commonjs_factory_hints_identify_exact_receiver_and_direct_return_only() {
    let r = tempdir().unwrap();
    let d = tempdir().unwrap();
    let app = r.path().join("use.js");
    let module = r.path().join("store.js");
    let lib="class Store {\n constructor(opts){this.opts=opts}\n put(x){}\n static build(opts){return new Store(opts)}\n}\nmodule.exports=Store;";
    let code="const Alias=require('./store');\nexports.run = async (request)=>{\n const client=Alias.build(request.opts);\n if(request.x) client.put(request.x);\n await client.put(2);\n other.put(3);\n};";
    fs::write(&app, code).unwrap();
    fs::write(&module, lib).unwrap();
    fs::write(
        r.path().join("other.js"),
        "class Store {put(){}} module.exports=Store;",
    )
    .unwrap();
    let open = || CodeFacts::open_with_lsp(r.path(), d.path().join("db"), LspMode::Off).unwrap();
    let f = open();
    let check = |f: &CodeFacts, ok: bool| {
        let result = typed_review(f, "method:store.js:put:3", 10);
        assert_eq!(result["status"], "ok", "{result}");
        let sites = result["review"]["sites"]
            .as_array()
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        assert_eq!(
            sites.len(),
            if ok { 2 } else { 0 },
            "{} {} {result}",
            fs::read_to_string(&module).unwrap(),
            fs::read_to_string(&app).unwrap()
        );
        assert_eq!(result["tests"], serde_json::json!([]));
        assert!(result["affected"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["witness"]["kind"] == "imports"));
        if ok {
            for (i, s) in sites.iter().enumerate() {
                assert_eq!(s["evidence"]["confidence"], "conditional");
                assert_eq!(s["evidence"]["file_path"], "use.js");
                assert_eq!(s["evidence"]["start_line"], 4 + i);
                assert_eq!(s["receiver_line"], 3);
                assert_eq!(s["match_kind"], "javascript_factory_result");
                let b = s["receiver_binding"].as_str().unwrap();
                for a in ["Alias", "client", "build", "Store", "L1", "store.js:4"] {
                    assert!(b.contains(a), "{b}")
                }
            }
            let other = typed_review(f, "method:other.js:put:1", 10);
            assert!(
                other["review"]["sites"]
                    .as_array()
                    .is_none_or(Vec::is_empty),
                "{other}"
            );
        }
    };
    check(&f, true);
    check(&open(), true);
    // Adding an otherwise closed subclass must preserve the pre-existing
    // factory veto, even if that subclass only uses a different method.
    fs::write(r.path().join("derived.js"),
        "const Base=require('./store'); class Side extends Base {} const instance=new Side(); function run(){ instance.inspect(); }"
    ).unwrap();
    check(&f, false);
    fs::remove_file(r.path().join("derived.js")).unwrap();
    check(&f, true);
    for bad in [
        code.replace("const client", "let client"),
        code.replace("Alias.build(request.opts)", "other.build(request.opts)"),
        code.replace("Alias.build(request.opts)", "Alias.load()"),
        code.replace("Alias.build(request.opts)", "new Store()"),
        code.replace("Alias.build(request.opts)", "Alias?.build()"),
        code.replace("Alias.build(request.opts)", "Alias['build']()"),
        code.replace("const client", "const Alias=Another; const client"),
        code.replace("request)=>", "request,Alias)=>"),
        code.replace("if(request.x)", "client.put=f; if(request.x)"),
        code.replace("if(request.x)", "client['put']=f; if(request.x)"),
        code.replace("if(request.x)", "client=other; if(request.x)"),
        code.replace("if(request.x)", "inject(client); if(request.x)"),
        code.replace("if(request.x)", "let a=client; if(request.x)"),
        code.replace("if(request.x)", "require.cache[path]=bad; if(request.x)"),
        code.replace("if(request.x)", "Alias.build=wrong; if(request.x)"),
        code.replace("if(request.x)", "Alias.prototype.put=wrong; if(request.x)"),
        code.replace(
            "if(request.x)",
            "if(request.x){const client=x;} if(request.x)",
        ),
        code.replace("const Alias", "const require=other; const Alias"),
        code.replace("require('./store')", "require('./other')"),
    ] {
        fs::write(&app, bad).unwrap();
        check(&f, false);
    }
    fs::write(&app, code).unwrap();
    for bad in [
        lib.replace("new Store(opts)", "new Peer(opts)"),
        lib.replace("static build", "static async build"),
        lib.replace("static build", "static *build"),
        lib.replace("static build", "build"),
        lib.replace("build(opts)", "build(Store)"),
        lib.replace("return new", "if(x)return y; return new"),
        lib.replace("this.opts=opts", "this.put=opts"),
        lib.replace("this.opts=opts", "return other"),
        lib.replace("class Store {", "class Store extends Base {"),
        lib.replace("exports=Store", "exports=Other"),
        format!("{lib}\nmodule.exports=other"),
        format!("{lib}\nStore.build=other"),
        format!("{lib}\nStore.prototype.put=bad"),
    ] {
        fs::write(&module, bad).unwrap();
        check(&f, false);
    }
    fs::write(&module, lib).unwrap();
    check(&open(), true);
    let side = r.path().join("touch.js");
    for mutation in [
        "X.prototype.put=f",
        "X.build=f",
        "Object.assign(X,{build:f})",
        "const y=X; y.build=other",
        "X['build']=other",
    ] {
        fs::write(&side, format!("const X=require('./store.js');{mutation};")).unwrap();
        check(&f, false);
    }
    fs::write(
        &side,
        "const X=require('./store'); const instance=X.build();",
    )
    .unwrap();
    check(&open(), true);
    fs::write(r.path().join("store"), "module.exports=other").unwrap();
    check(&open(), false);
}

#[test]
fn ambiguous_conditional_sites_keep_target_ids_and_one_shared_budget() {
    let r = tempdir().unwrap();
    let d = tempdir().unwrap();
    fs::write(
        r.path().join("lib.ts"),
        "export class One { put(){} }\nexport class Two { put(){} }\n",
    )
    .unwrap();
    let app = r.path().join("run.ts");
    let src="import type {One as A,Two as B} from './lib';\nfunction f(x:A,y:B){x.put();x.put();y.put();other.put()}";
    fs::write(&app, src).unwrap();
    let f = CodeFacts::open_with_lsp(r.path(), d.path().join("db"), LspMode::Off).unwrap();
    let page = |file, limit| {
        f.impact(ImpactOptions {
            symbol: "put",
            file_path: file,
            max_depth: Some(2),
            limit: Some(limit),
        })
        .unwrap()
    };
    let v = page(Some("lib.ts"), 2);
    assert_eq!(v["status"], "ambiguous");
    for key in [
        "tests",
        "review",
        "affected",
        "definition",
        "direct_calls",
        "traversal",
    ] {
        assert!(v.get(key).is_none(), "{key} {v}");
    }
    let c = &v["conditional_calls"];
    assert_eq!(c["truncated"], true, "{v}");
    let rows = c["sites"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for (n, s) in rows.iter().enumerate() {
        assert_eq!(s["target_id"], format!("method:lib.ts:put:{}", n + 1));
        assert_eq!(s["match_kind"], "typescript_parameter");
        assert_eq!(s["evidence"]["confidence"], "conditional");
        assert_eq!(s["evidence"]["file_path"], "run.ts");
        assert!(s["evidence"]["source_hash"].is_string());
    }
    let more = page(Some("lib.ts"), 4);
    assert_eq!(more["conditional_calls"]["truncated"], false);
    assert_eq!(
        more["conditional_calls"]["sites"].as_array().unwrap().len(),
        3
    );
    assert!(page(None, 10).get("conditional_calls").is_none());
    fs::write(
        &app,
        "import type {One,Two} from './lib';function f(x:any){x.put()}",
    )
    .unwrap();
    assert!(page(Some("lib.ts"), 4).get("conditional_calls").is_none());
    fs::write(&app, src).unwrap();
    fs::write(r.path().join("partial.ts"), [255, 254]).unwrap();
    assert!(page(Some("lib.ts"), 4).get("conditional_calls").is_none());
}

#[test]
fn lexical_ambiguity_reserves_confirmed_sites_first() {
    let r = tempdir().unwrap();
    let d = tempdir().unwrap();
    fs::write(r.path().join("lib.ts"),"class A {put(){} run(){this.put()}}\nclass B {put(){} run(){this.put()}}\nfunction f(other:any){Object.assign(other,changes)}").unwrap();
    let f = CodeFacts::open_with_lsp(r.path(), d.path().join("db"), LspMode::Off).unwrap();
    let page = |limit| {
        f.impact(ImpactOptions {
            symbol: "put",
            file_path: Some("lib.ts"),
            max_depth: Some(1),
            limit: Some(limit),
        })
        .unwrap()
    };
    let p = page(1);
    let row = &p["conditional_calls"]["sites"][0];
    assert_eq!(row["match_kind"], "lexical_this", "{p}");
    assert_eq!(row["target_id"], "method:lib.ts:put:1");
    assert_eq!(p["conditional_calls"]["truncated"], true);
    fs::write(
        r.path().join("lib.ts"),
        "class A {put(){} run(){this.put()}}\nclass B {put(){} run(){this.put()}}",
    )
    .unwrap();
    fs::write(
        r.path().join("use.ts"),
        "import type {A} from './lib'; function f(x:A){x.put()}",
    )
    .unwrap();
    let q = page(1);
    assert_eq!(q["direct_calls"]["sites"].as_array().unwrap().len(), 1);
    assert!(q.get("conditional_calls").is_none());
}

#[test]
fn direct_readonly_slots_are_typed_leads_without_confirming_the_chain() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let db = state.path().join("db");
    let svc = CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    fs::write(
        root.path().join("api.ts"),
        "export class Sink {\n put() {}\n}\nexport class Peer {\n put(){}\n}",
    )
    .unwrap();
    let api="import type {Sink as S, Peer} from './api';\ninterface Base {\n readonly writer: S\n}\nexport interface Ctx extends Base {readonly other: Peer}";
    fs::write(root.path().join("opts.ts"), api).unwrap();
    let run = |body: &str| {
        fs::write(
            root.path().join("use.ts"),
            format!("import type {{Ctx}} from './opts';\nexport function run(c:Ctx){{\n{body}\n}}"),
        )
        .unwrap()
    };
    let id = "method:api.ts:put:2";
    let check = |svc: &CodeFacts, id: &str, count: usize| {
        let p = typed_review(svc, id, 10);
        assert_eq!(p["tests"], serde_json::json!([]));
        assert!(p["affected"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["witness"]["kind"] == "imports"));
        let rows = p["review"]["sites"].as_array().cloned().unwrap_or_default();
        assert_eq!(rows.len(), count, "{p}");
        for row in &rows {
            assert_eq!(row["match_kind"], "typescript_readonly_field");
            assert_eq!(row["receiver_line"], 2);
            assert_eq!(row["evidence"]["confidence"], "conditional");
            assert_eq!(row["field_evidence"]["file_path"], "opts.ts");
        }
        rows
    };
    run("c.writer.put();\nc.other.put();");
    let rows = check(&svc, id, 1);
    assert_eq!(rows[0]["evidence"]["start_line"], 3);
    assert_eq!(rows[0]["field_evidence"]["start_line"], 3);
    assert_eq!(
        check(&svc, "method:api.ts:put:5", 1)[0]["evidence"]["start_line"],
        4
    );
    for no in [
        "c.writer=other; c.writer.put()",
        "c=other; c.writer.put()",
        "c.writer.put=other; c.writer.put()",
        "delete c.writer; c.writer.put()",
        "Object.assign(c.writer, other); c.writer.put()",
        "c.writer?.put()",
        "c?.writer.put()",
        "c.writer.put?.()",
        "c['writer'].put()",
        "c.writer.deep.put()",
        "c.writer().put()",
        "c.other.put()",
        "const {writer}=c; writer.deep.put()",
        "function nested(c:unknown){c.writer.put()}",
        "const w=c; w.writer.put()",
        "const w=c.writer; w.put()",
        "const {writer:w}=c;w.writer.put()",
    ] {
        run(no);
        check(&svc, id, 0);
    }
    run("c.writer.put()");
    check(&svc, id, 1);
    drop(svc);
    fs::write(
        root.path().join("opts.ts"),
        api.replace("readonly writer", "         writer"),
    )
    .unwrap();
    let svc = CodeFacts::open_with_lsp(root.path(), db, LspMode::Off).unwrap();
    check(&svc, id, 0);
    fs::write(
        root.path().join("opts.ts"),
        api.replace("writer: S", "writer: Peer"),
    )
    .unwrap();
    check(&svc, id, 0);
    check(&svc, "method:api.ts:put:5", 1);
}

#[test]
fn ts_local_private_method_proofs_reject_writes_aliases_and_competing_subclasses() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("app.ts");
    let other = root.path().join("peer.ts");
    let src = r#"class Helper extends External { put(){} }
export class Sink {
    private put() {}
    readonly entries: Record<string, string> = {};
    assign(name:string, value:string) { this.entries[name] = value; return this; }
    send(o: Helper) { o.put(); [1].map(()=>this.put()); }
}"#;
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let f = open();
    let check = |f: &CodeFacts, t: &str, expected: bool| {
        fs::write(&file, t).unwrap();
        let rows = calls(f, "send");
        let good: Vec<_> = rows
            .iter()
            .filter(|r| r["evidence"]["confidence"] == "static")
            .collect();
        assert_eq!(good.len(), usize::from(expected), "{t} {rows:?}");
        if expected {
            assert_eq!(good[0]["to"]["id"], "method:app.ts:put:3");
            assert_eq!(good[0]["receiver_binding"], "typescript_this");
            assert!(rows
                .iter()
                .any(|r| r["evidence"]["confidence"] == "heuristic"));
        }
    };
    check(&f, src, true);
    for t in [
        src.replace("this.entries[name]", "this[name]"),
        src.replace("o.put();", "leak(super.valueOf());"),
        src.replace("o.put();", "leak(this.valueOf());"),
        src.replace("readonly entries", "entries"),
        src.replace(
            "this.entries[name] = value",
            "this.entries = other; this.entries[name]=value",
        ),
        src.replace("= {};", "= other;"),
        src.replace("= {};", "= {}; get entries(){return this}"),
        src.replace("= {};", "= {}; private set entries(v){}"),
        src.replace(
            "this.entries[name] = value",
            "const change=Object[op]; change(this.assign(),name,value)",
        ),
        format!("{src}\ninterface Sink {{ put():boolean }}"),
        format!("{src}\nclass Sink {{ other(){{}} }}"),
        src.replace("this.entries[name] = value", "this.put = other"),
        src.replace(
            "this.entries[name] = value",
            "const r=this; r[name] = value",
        ),
        src.replace(
            "this.entries[name] = value",
            "const r=this.assign('a','b'); r[name] = value",
        ),
        src.replace("this.entries[name] = value", "delete this.put"),
        src.replace("this.entries[name] = value", "Object.assign(this, other)"),
        src.replace("this.entries[name] = value", "replace(this)"),
        src.replace("this.entries[name] = value", "this['put'] = other"),
        src.replace("this.entries[name] = value", "(this as any).put = other"),
        src.replace("this.entries[name] = value", "this.get()[name] = other"),
        src.replace("this.entries[name] = value", "this.entries.__proto__=bad"),
        src.replace(
            "this.entries[name] = value",
            "Object.defineProperty(this, name, descriptor)",
        ),
        src.replace(
            "this.entries[name] = value",
            "Reflect.set(this, name, other)",
        ),
        src.replace("private put", "@patch private put"),
        src.replace("private put", "static private put"),
        src.replace("private put", "public put"),
        src.replace("private put", "protected put"),
        src.replace("private put", "private get put"),
        src.replace("private put", "[key]=fn; private put"),
        src.replace(
            "private put",
            "constructor(public put: Function){} private put",
        ),
        src.replace("class Sink", "class Sink extends Other"),
        src.replace("export class Sink", "@patch export class Sink"),
        src.replace("o: Helper", "this: Helper, o: Helper"),
        src.replace("()=>this.put()", "function(){this.put()}"),
        src.replace("this.put()", "this?.put()"),
        format!("{src}\nSink.prototype.put=bad;"),
        format!("{src}\nconst Alias=Sink;"),
        format!("{src}\nclass Child extends Sink {{put(){{}}}}"),
        format!("{src}\nObject.setPrototypeOf(Sink.prototype, replacement)"),
        format!("{src}\neval(source)"),
    ] {
        check(&f, &t, false)
    }
    check(&f, src, true);
    for patch in [
        "import {Sink} from './app'; Sink.prototype.put=bad",
        "import {Sink as S} from './app'; class Changed extends S { put(){} }",
        "import {Sink as S} from './app'; class Changed extends S { constructor(){super();this[key]=bad} }",
    ]{
        fs::write(&other,patch).unwrap();
        check(&f,src,false);
        check(&open(),src,false);
        fs::remove_file(&other).unwrap();
        check(&f,src,true);
    }
}

#[test]
fn literal_writes_on_subclasses_veto_only_the_written_spelling() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let db = state.path().join("db");
    fs::write(
        root.path().join("base.ts"),
        "export class Base {\n put() {}\n send(){this.put()}\n}",
    )
    .unwrap();
    fs::write(
        root.path().join("barrel.ts"),
        "export { Base as B } from './base';",
    )
    .unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    let write = |slot: &str| {
        fs::write(root.path().join("child.ts"),format!("import {{B}} from './barrel'; class Child extends B {{ update(){{this.table[{slot}]=fn;}} }}")).unwrap()
    };
    let verified = |f: &CodeFacts| {
        calls(f, "send")
            .iter()
            .any(|e| e["evidence"]["confidence"] == "static")
    };
    for good in ["'other'", "\"not/put\""] {
        write(good);
        assert!(verified(&f));
        for bad in [
            "'put'",
            r#""pu\u0074""#,
            "'__proto__'",
            "'prototype'",
            "''",
            "key",
            "\x60put\x60",
            "'p'+'ut'",
            "name.pick()",
        ] {
            write(bad);
            assert!(!verified(&f), "{bad}");
            let reopened = CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
            assert!(!verified(&reopened), "{bad}");
            write(good);
            assert!(verified(&reopened));
        }
    }
}

#[test]
fn literal_function_receivers_do_not_invent_class_callers() {
    for ext in ["js", "ts", "tsx", "mjs"] {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let caller = root.path().join(format!("client.{ext}"));
        let peer = root.path().join(format!("api.{ext}"));
        fs::write(&peer, "export class Storage {\n put() {}\n}\n").unwrap();
        let open = || {
            CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap()
        };
        let f = open();
        let inspect = |f: &CodeFacts, t: &str, n: usize| {
            fs::write(&caller, t).unwrap();
            let edges = calls(f, "send");
            assert_eq!(edges.len(), n, "{ext} {t} {edges:?}");
            assert!(edges
                .iter()
                .all(|e| e["evidence"]["confidence"] == "heuristic"));
            let p = typed_review(f, &format!("method:api.{ext}:put:2"), 10);
            assert_eq!(p["tests"], serde_json::json!([]));
            assert!(p["affected"]
                .as_array()
                .unwrap()
                .iter()
                .all(|v| v["witness"]["kind"] != "calls"));
        };
        let good="const client = { put: x => x, get: async () => 1 };\nfunction send(){ client.put(1); client.get(); }";
        inspect(&f, good, 0);
        inspect(&open(), "function send(){ ({put: () => 42}).put(); }", 0);
        inspect(
            &f,
            "function send(){ const c={put: async () => {}}; c.put(); external.put(); }",
            1,
        );
        inspect(
            &f,
            "function send(){ const c={put:(() => 0)}; c.put(); }",
            0,
        );
        inspect(&f, "function send(){ const c={put:()=>0}; { c.put() } }", 0);
        for src in [
            "function send(){ other.put() }",
            "function send(){ ({put: other.put}).put() }",
            "function send(){ ({put: x => x, ...other}).put() }",
            "function send(){ ({put: x => x, ['put']:other.put}).put() }",
            "function send(){ ({put: x => x, put:other.put}).put() }",
            "function send(){ ({put: x => x, get extra(){return this} }).put() }",
            "function send(){ let c={put:()=>0}; c.put() }",
            "function send(){ const c={put:()=>0}; c.put=other.put; c.put() }",
            "function send(){ const c={put:()=>0}; c[k]=other.put; c.put() }",
            "function send(){ const c={put:()=>0}; patch(c); c.put() }",
            "function send(){ const c={put:()=>0}; const ref=c; ref.put=other.put; c.put() }",
            "function send(){ const c={put:()=>0}; eval(v); c.put() }",
            "function send(){ const c={put:()=>0}; use({c}); c.put() }",
            "function send(){ const c={put:()=>0}; c.put.call(b); c.put() }",
            "function send(){ const c={put:()=>0}; const ref=c.put; c.put() }",
            "function send(){ const c={put:()=>0}; { const c=other; c.put() } }",
            "function f(){const c={put:()=>0}} function send(){ c.put() }",
            "const c={put:()=>0}; function send(c){ c.put() }",
            "const c={put:()=>0}; function send({c}){ c.put() }",
            "const c={put:()=>0}; function send(){ function inner(c){} c.put() }",
            "const c={put:()=>0}; function send(){c?.put()}",
            "const c={put:()=>0}; function send(){c.put?.()}",
            "const c={put:()=>0}; function send(){c.put();} const leak={c};",
        ] {
            inspect(&f, src, 1);
        }
        inspect(&f, good, 0);
        fs::write(
            &peer,
            "export class Storage {\n put(){ return 10 }\n}\nexport class Peer {\n put(){} }",
        )
        .unwrap();
        inspect(&open(), good, 0);
        inspect(&f, "function send(){ other.put() }", 2);
    }
}

#[test]
fn standalone_dispatch_has_no_method_target_or_file_wide_veto() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("queue.ts");
    let head = "export class Queue {\n put() {}\n drain() { return this.put(); }\n}\n";
    let f =
        CodeFacts::open_with_lsp(root.path(), state.path().join("facts"), LspMode::Off).unwrap();
    let standalone = r#"function notify(obj: any) { return (obj as any)["put"](); }"#;
    for (helper, want) in [
        (standalone.to_string(), 1),
        (format!("export {standalone}"), 1),
        (standalone.replace("return", "obj = new Queue(); return"), 0),
        (standalone.replace("obj: any", "obj: any = new Queue()"), 0),
        (
            standalone.replace("return", "arguments[0] = other; return"),
            0,
        ),
        (standalone.replace("return", "obj.put = replace; return"), 0),
        (
            standalone.replace("return", "Queue.prototype.put = replace; return"),
            0,
        ),
        (standalone.replace("]();", "](obj);"), 0),
        (standalone.replace("return", "return () =>"), 0),
        (standalone.replace("obj as any", "other as any"), 0),
        (standalone.replace("\"put\"", "obj.key"), 0),
        (format!("function outer() {{ {standalone} }}"), 0),
        (standalone.to_string(), 1),
    ] {
        fs::write(&file, format!("{head}{helper}\n")).unwrap();
        let rows = calls(&f, "drain");
        assert_eq!(
            rows.iter()
                .filter(|r| r["evidence"]["confidence"] == "static")
                .count(),
            want,
            "{helper} {rows:?}"
        );
        if helper.starts_with("function notify") && want == 1 {
            assert!(calls(&f, "notify")
                .iter()
                .all(|r| r["evidence"]["confidence"] != "static"));
        }
    }
}

#[test]
fn helper_and_data_property_keep_the_written_key_blocked() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let source = r#"export class Pipeline {
    put() {}
    send() { this.put(); }
}
function dispatch(obj: any) { return (obj as any)["put"](); }
export function tag(out: any) {
    Object.defineProperty(out, 'tokenCount', {value: 1});
}"#;
    for (code, want) in [
        (source.to_owned(), 1),
        (source.replace("'tokenCount'", "'put'"), 0),
        (source.replace("'tokenCount'", "key"), 0),
        (
            source.replace("out, 'tokenCount'", "Pipeline.prototype, 'tokenCount'"),
            0,
        ),
        (source.replace("value: 1", "get: fn"), 0),
        (source.to_owned(), 1),
    ] {
        fs::write(root.path().join("api.ts"), &code).unwrap();
        let rows = calls(&f, "send");
        assert_eq!(
            rows.iter()
                .filter(|r| r["evidence"]["confidence"] == "static")
                .count(),
            want,
            "{code}\n{rows:?}"
        );
    }
}

#[test]
fn standalone_dispatch_preserves_only_non_escaping_local_instances() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let src = r#"export class Job { put() {} }
function dispatch(obj: any) { return (obj as any)["put"](); }
export function run() {
    const job = new Job();
    return job.put();
}
export function tag(doc: any) { Object.defineProperty(doc, "done", {value: true}); }
"#;
    for (text, want) in [
        (src.to_owned(), 1),
        (src.replace("return job", "dispatch(job); return job"), 0),
        (
            src.replace("return job", "const other = job; return job"),
            0,
        ),
        (
            src.replace("return job", "job.put = replacement; return job"),
            0,
        ),
        (src.replace("\"done\"", "\"put\""), 0),
        (
            src.replace("return job", "return alias(job).put() && job"),
            0,
        ),
        (src.to_owned(), 1),
    ] {
        fs::write(root.path().join("job.ts"), &text).unwrap();
        let rows = calls(&f, "run");
        assert_eq!(
            rows.iter()
                .filter(|r| r["evidence"]["confidence"] == "static")
                .count(),
            want,
            "{text}\n{rows:?}"
        );
    }
}

#[test]
fn context_copy_does_not_rebind_a_destructured_readonly_slot() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let at = |file: &str| root.path().join(file);
    fs::write(
        at("api.ts"),
        "export class Store {\n put(){}\n}\nexport class Wrong {\n put(){}\n}",
    )
    .unwrap();
    let types = "import type {Store as S, Wrong} from './api';\nexport interface Ctx {\n readonly output: S;\n}";
    fs::write(at("ctx.ts"), types).unwrap();
    let source = |around: &str| {
        format!(
        "import type {{Ctx}} from './ctx';\nexport function run(c: Ctx) {{\n const {{output: dest}} = c;\n {around}\n dest.put();\n}}\n"
    )
    };
    let svc = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let check = |body: &str, expected: Option<u64>| {
        fs::write(at("src.ts"), source(body)).unwrap();
        for line in [2, 5] {
            let p = typed_review(&svc, &format!("method:api.ts:put:{line}"), 10);
            assert_eq!(p["tests"], serde_json::json!([]));
            assert!(p["affected"]
                .as_array()
                .unwrap()
                .iter()
                .all(|v| v["witness"]["kind"] == "imports"));
            let sites = p["review"]["sites"].as_array().cloned().unwrap_or_default();
            assert_eq!(
                sites.len(),
                usize::from(expected == Some(line)),
                "{body} {p}"
            );
            for row in sites {
                assert_eq!(row["call_position"], "5:6");
                assert_eq!(row["evidence"]["confidence"], "conditional");
                assert_eq!(row["match_kind"], "typescript_readonly_field");
                assert_eq!(row["receiver_line"], 2);
                assert_eq!(row["field_evidence"]["file_path"], "ctx.ts");
                assert_eq!(row["field_evidence"]["start_line"], 3);
                assert_eq!(
                    row["field_evidence"]["source_hash"].as_str().unwrap().len(),
                    64
                );
            }
        }
    };
    let copy = "visit({...c, name: 'copy'});";
    check(copy, Some(2));
    check("visit({...c, output:other});", Some(2));
    check("if(ok){visit({...c});}", Some(2));
    for bad in [
        "visit({...c}); c.output=wrong;",
        "visit({...c}); c.output.put=replace;",
        "visit({...c}); delete c.output;",
        "visit({...c}); c[slot]=other;",
        "visit({...c}); Object.assign(c,{output:wrong});",
        "visit({...c}); c=other;",
        "visit({...c}); dest=wrong;",
        "visit({...c}); { const dest=wrong;dest.put(); }",
        "visit({...c}); function f(c:any){visit({...c});}",
        "visit({...c}); const backup=c;",
        "visit(...c);",
        "visit([...c]);",
        "const aliased={...c};aliased.output.put=other;",
        "visit({...dest});",
        "visit({...c}); Object.defineProperty(c.output,'put',{});",
        "visit({...c}); ({output:dest}=c);",
        "visit({...c}); {let c = x;visit({...c});}",
        "Object.assign({...c}, other);",
        "visit?.({...c});",
    ] {
        check(bad, None);
    }
    check(copy, Some(2));
    fs::write(at("ctx.ts"), types.replace("output: S", "output: Wrong")).unwrap();
    check(copy, Some(5));
    fs::write(at("ctx.ts"), types.replace("readonly", "")).unwrap();
    check(copy, None);
}

#[test]
fn imported_super_binds_only_the_runtime_parent_and_rechecks_module_identity() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let put = |file: &str, source: &str| fs::write(root.path().join(file), source).unwrap();
    let remove = |file: &str| fs::remove_file(root.path().join(file)).unwrap();
    let base = "export default class Parent {\n  put() {}\n}\nexport class Second { put(){} }";
    let caller="import P, {Second as Other} from './base'\nexport class Child extends P {\n  put(){} send(){return ()=>super.put()}\n}";
    put("base.ts", base);
    put("app.ts", caller);
    put("other.ts", "export default class Alternate { put(){} }");
    let check = |f: &CodeFacts, want: Option<&str>| {
        let rel = calls(f, "send");
        let hits = rel
            .iter()
            .filter(|c| c["evidence"]["confidence"] == "static")
            .collect::<Vec<_>>();
        assert_eq!(hits.len(), usize::from(want.is_some()), "{want:?} {rel:?}");
        if let Some(id) = want {
            assert_eq!(hits[0]["to"]["id"], id, "{rel:?}");
            assert_eq!(hits[0]["receiver_binding"], "typescript_imported_super");
            assert!(hits[0]["call_position"].as_str().unwrap().starts_with("3:"));
        }
        for e in rel
            .iter()
            .filter(|c| c["evidence"]["confidence"] != "static")
        {
            assert_ne!(e["receiver_binding"], "typescript_imported_super");
        }
    };
    let expected = Some("method:base.ts:put:2");
    let f = open();
    check(&f, expected);
    assert_eq!(
        f.path("send", "method:other.ts:put:1", None).unwrap()["status"],
        "no_static_path"
    );
    assert_eq!(
        f.path("send", "method:base.ts:put:4", None).unwrap()["status"],
        "no_static_path"
    );
    put("app.ts", &caller.replace("extends P", "extends Other"));
    check(&f, Some("method:base.ts:put:4"));
    put("app.ts", &caller.replace("./base", "./base.js"));
    check(&f, expected);
    put("base.js", "export default class Another { put() {} }");
    check(&f, None);
    remove("base.js");
    check(&f, expected);
    put("base.d.ts", "export default class Declared { put(): void }");
    check(&f, None);
    remove("base.d.ts");
    check(&f, expected);
    put("app.ts", caller);
    put("base.ts", &base.replace("export default", "export"));
    check(&f, None);
    put("base.ts", &base.replace("  put()", "\n  put()"));
    check(&f, Some("method:base.ts:put:3"));
    remove("base.ts");
    check(&f, None);
    put("base.ts", base);
    check(&f, expected);
    fs::create_dir(root.path().join("base")).unwrap();
    put("base/index.ts", base);
    check(&f, None);
    remove("base/index.ts");
    check(&f, expected);
    put("base/package.json", r#"{"main":"../other.ts"}"#);
    check(&f, None);
    remove("base/package.json");
    check(&f, expected);
    for alt in ["base/index.mts", "base.mts", "base.cts", "base"] {
        if alt == "base" {
            fs::remove_dir(root.path().join("base")).unwrap();
        }
        put(alt, "export default another");
        check(&f, None);
        remove(alt);
        check(&f, expected);
    }
    drop(f);
    let fresh = open();
    for mutation in [
        "import Parent from './base'; Parent.prototype.put = replacement",
        "import {Child} from './app'; Object.setPrototypeOf(Child.prototype, other)",
        "import {Alias} from './barrel'; delete Alias.prototype.put",
        "import {Child} from './app'; const proto = Child.prototype; Object.setPrototypeOf(proto, fake)",
    ] {
        put("barrel.ts", "export {default as Alias} from './base';");
        put("edit.ts", mutation);
        check(&fresh, None);
        remove("edit.ts");
        check(&fresh, expected);
    }
    put("broken.ts", "");
    fs::write(root.path().join("broken.ts"), [0xff]).unwrap();
    check(&fresh, None);
    remove("broken.ts");
    check(&fresh, expected);
    put("base.ts", &format!("{base}\nParent.prototype.put = other"));
    drop(fresh);
    check(&open(), None);
}

#[test]
fn imported_super_rejects_uncertain_or_non_instance_slots() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let base = "export default class Parent { put(){} }";
    let app = "import P from './base'; export class Child extends P { send(){return super.put()} }";
    let check = |decl: &str, caller: &str, expected: bool| {
        fs::write(root.path().join("base.ts"), decl).unwrap();
        fs::write(root.path().join("app.ts"), caller).unwrap();
        let rows = calls(&f, "send");
        let actual = rows.iter().any(|c| {
            c["evidence"]["confidence"] == "static" && c["to"]["evidence"]["file_path"] == "base.ts"
        });
        assert_eq!(actual, expected, "{decl} {caller} {rows:?}");
        if !expected {
            assert!(
                rows.iter()
                    .all(|c| c["receiver_binding"] != "typescript_imported_super"),
                "{decl} {caller} {rows:?}"
            );
        }
    };
    fs::write(
        root.path().join("other.ts"),
        "export class Fake { put(){} }",
    )
    .unwrap();
    check(base, app, true);
    let abstract_base = "export default abstract class Parent { abstract open(): void; put(){} }";
    check(abstract_base, app, true);
    check(
        "export abstract class Parent { put(){} }",
        &app.replace("import P", "import {Parent as P}"),
        true,
    );
    check(
        "export type Kind = number; export default abstract class Parent { put(){} }",
        &app.replace("import P", "import P, {Kind}"),
        true,
    );
    for bad in [
        "export default abstract class Parent { abstract put():void }",
        "export default abstract class Parent { private put(){} }",
        "export default abstract class Parent { static put(){} }",
        "export default abstract class Parent { get put(){return f} }",
        "export default abstract class Parent { put=()=>{} }",
        "export default abstract class Parent { put(){} [name](){} }",
        "export default abstract class Parent { put():void; put(){} }",
        "export default abstract class Parent { put(){} } Parent.prototype.put=other",
        "export default abstract class Parent { put(){} } interface Parent {put():void}",
        "@wrap export default abstract class Parent { put(){} }",
        "export default abstract class Parent extends Other { put(){} }",
        "export default class Parent { static put(){} }",
        "export default class Parent { get put(){return f} }",
        "export default class Parent { put=()=>{} }",
        "export default class Parent { private put(){} }",
        "export default class Parent { put(){} [key](){} }",
        "export default class Parent { put():void; put(){} }",
        "export default class Parent { @wrap put(){} }",
        "@wrap export default class Parent { put(){} }",
        "export default class Parent extends Top { put(){} }",
        "export class Parent {put(){}}",
        "export default class Parent {put(){}};const A=Parent;A['prototype'].put=other",
        "export default class Parent {put(){}};module.exports = fake",
        "export default class Parent {put(){}};export default Other",
        "export default class Parent {put(){}};export {Other as default}",
        "export default class Parent {put(){}};Object.assign(Parent.prototype, overrides)",
        "export default class Parent {put(){}};Parent = other",
    ] {
        check(bad, app, false);
    }
    for bad in [
        app.replace("import P", "import type P"),
        app.replace("import P", "import {type default as P}"),
        app.replace("import P", "import {Parent as P}"),
        app.replace("./base", "package"),
        app.replace("extends P", "extends mixin(P)"),
        app.replace("export class", "@wrap export class"),
        app.replace("send()", "static send()"),
        app.replace("super.put()", "super.put?.()"),
        app.replace("return super.put()", "return { run(){return super.put()} }"),
        app.replace("export class", "const P=Other; export class"),
        format!("{app}\nP.prototype.put=other"),
        format!("{app}\nObject.setPrototypeOf(Child.prototype,Other.prototype)"),
        format!("{app}\nconst alias = P; use(alias)"),
        format!("{app}\nconst C=Child; Object.setPrototypeOf(C['prototype'], other)"),
        format!("{app}\nP=Other"),
        format!("{app}\nimport {{Other as P}} from './other'"),
    ] {
        check(base, &bad, false);
        check(abstract_base, &bad, false);
    }
    check(
        base,
        &format!("{app}\nObject.defineProperty(exports, '__esModule', {{value:true}})"),
        true,
    );
    check(base, app, true);
}

#[test]
fn imported_super_uses_the_home_object_inside_an_override() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let decl = "export class Base { put() {} send(){} }";
    fs::write(root.path().join("base.ts"), decl).unwrap();
    let app = "import {Base} from './base';\nexport class B extends Base {\n  put(){} override send(){return super.put()}\n}";
    let check = |source: &str, expected: Option<&str>| {
        fs::write(root.path().join("app.ts"), source).unwrap();
        let page = f.expand("method:app.ts:send:3", None, Some(20)).unwrap();
        let rows = page["callees"].as_array().unwrap();
        let bound: Vec<_> = rows
            .iter()
            .filter(|c| {
                c["evidence"]["confidence"] == "static"
                    && c["to"]["evidence"]["file_path"] == "base.ts"
            })
            .collect();
        assert_eq!(
            bound.len(),
            usize::from(expected.is_some()),
            "{source} {rows:?}"
        );
        if let Some(target) = expected {
            assert_eq!(bound[0]["to"]["id"], target);
            assert_eq!(bound[0]["receiver_binding"], "typescript_imported_super");
        }
    };
    let target = Some("method:base.ts:put:1");
    check(app, target);
    check(&app.replace("super.put()", "()=>super.put()"), target);
    check(
        &app.replace("super.put()", "super.send()"),
        Some("method:base.ts:send:1"),
    );
    for bad in [
        app.replace("override", "static override"),
        app.replace("super.put()", "this.put()"),
        app.replace("super.put()", "user.put()"),
        app.replace("super.put()", "super['put']()"),
        app.replace("super.put()", "super.put.call(this)"),
        app.replace("super.put()", "{foo(){return super.put()}}"),
        app.replace("import {Base}", "import type {Base}"),
        app.replace("extends Base", "extends Other"),
    ] {
        check(&bad, None);
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("base.ts", root.path().join("base.js")).unwrap();
        check(app, None);
        fs::remove_file(root.path().join("base.js")).unwrap();
        check(app, target);
    }
    check(app, target);
}

#[test]
fn typed_disjoint_writes_preserve_only_the_untouched_readonly_route() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("client.ts");
    fs::write(
        root.path().join("api.ts"),
        "export class Sink {\n put(){}\n flush(){}\n}\nexport class Peer {\n put(){}\n}",
    )
    .unwrap();
    fs::write(root.path().join("ctx.ts"),"import type {Sink as S,Peer} from './api'\nexport interface Base {\n readonly writer:S\n}\nexport interface Context extends Base { readonly other:Peer; count:number }").unwrap();
    let svc = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let id = |at| {
        format!(
            "method:api.ts:{}:{at}",
            if at == 3 { "flush" } else { "put" }
        )
    };
    let check = |body: &str, expected: &[usize]| {
        let source=format!("import type {{ Context }} from './ctx'\nexport function test_run(c:Context){{\n{body}\n}}\n");
        fs::write(&file, &source).unwrap();
        for line in [2, 3, 6] {
            let selected = id(line);
            let p = typed_review(&svc, &selected, 10);
            assert_eq!(p["tests"], serde_json::json!([]));
            assert!(p["affected"]
                .as_array()
                .unwrap()
                .iter()
                .all(|v| v["witness"]["kind"] == "imports"));
            let sites = p["review"]["sites"].as_array().cloned().unwrap_or_default();
            assert_eq!(
                sites.len(),
                usize::from(expected.contains(&line)),
                "{source} {selected} {p}"
            );
            for row in &sites {
                assert_eq!(row["match_kind"], "typescript_readonly_field");
                assert_eq!(row["evidence"]["confidence"], "conditional");
                assert_eq!(row["field_evidence"]["file_path"], "ctx.ts");
                assert_eq!(row["receiver_line"], 2);
                assert_eq!(row["evidence"]["start_line"], 3);
                assert_eq!(
                    row["field_evidence"]["start_line"],
                    if line == 6 { 5 } else { 3 }
                );
                assert_eq!(row["evidence"]["source_hash"].as_str().unwrap().len(), 64);
            }
        }
    };
    check(
        "const {writer:w} = c; c.count = w.put(); w.flush();",
        &[2, 3],
    );
    check("c.count=1; c.writer.put(); c.other.put();", &[2, 6]);
    check("c.count=c.writer.put();", &[2]);
    check(
        "const {writer:w}=c; c.count=1; c.other=other; w.put(); c.other.put();",
        &[2],
    );
    check(
        "const {writer}=c; const invoke=()=>writer.put(); c.count = 3; invoke();",
        &[2],
    );
    for bad in [
        "c.writer=other; c.writer.put()",
        "c.writer.put=other; c.writer.put()",
        "c.writer.flush=bad; c.writer.put()",
        "c[key]=wrong; c.writer.put()",
        "c.__proto__=wrong; c.writer.put()",
        "c.prototype=wrong; c.writer.put()",
        "c.constructor=wrong; c.writer.put()",
        "Object.assign(c,{writer:wrong}); c.writer.put()",
        "c.count++; c.writer.put()",
        "delete c.count; c.writer.put()",
        "c.count=1; c=other; c.writer.put()",
        "c.count=1; const alt=c; alt.writer=other; c.writer.put()",
        "c.count=1; c.other.put=bad; c.writer.put()",
        "const {writer:w}=c; c.count=1; w.put=other; w.put()",
        "const {writer:w}=c; c.count=1; c.writer=other; w.put()",
        "const {writer:w}=c; c.count=1; w[slot]=other; w.put()",
        "const {writer:w}=c; c.count=1; {let w=other;w.put()}",
        "c.count=1; function again(c: any){c.writer.put()}",
        "c.count=1; (c as any).writer=other; c.writer.put()",
        "c.count=1; c['writer']=other; c.writer.put()",
        "c.count=1; ({writer:c.writer}=other); c.writer.put()",
    ] {
        check(bad, &[]);
    }
    check("const {writer:w}=c; c.count=3; w.put();", &[2]);
}

#[test]
fn direct_member_on_a_new_named_import_uses_the_constructed_receiver() {
    let root = tempdir().unwrap();
    let db = tempdir().unwrap();
    let target = root.path().join("sink.ts");
    let user = root.path().join("user.ts");
    let decl = "export class Sink { put(){} }";
    let ok =
        "import { Sink as S } from './sink';\nexport function route(){ return new S().put(); }";
    fs::write(&target, decl).unwrap();
    fs::write(
        root.path().join("other.ts"),
        "export class Sink { put(){} }",
    )
    .unwrap();
    fs::write(&user, ok).unwrap();
    let open =
        || CodeFacts::open_with_lsp(root.path(), db.path().join("db"), LspMode::Off).unwrap();
    let check = |facts: &CodeFacts, want: bool| {
        let exact: Vec<_> = calls(facts, "route")
            .into_iter()
            .filter(|v| v["evidence"]["confidence"] == "static")
            .collect();
        assert_eq!(exact.len(), usize::from(want), "{exact:?}");
        if want {
            assert_eq!(exact[0]["to"]["id"], "method:sink.ts:put:1");
            assert_eq!(exact[0]["receiver_binding"], "typescript_named_constructor");
            assert_eq!(exact[0]["call_position"], "2:40");
        }
    };
    let f = open();
    check(&f, true);
    for code in [
        ok.replace("route()", "route(S:any)"),
        ok.replace("new S().put()", "new S.put()"),
        ok.replace("new S().put()", "new S().put"),
        ok.replace("new S().put()", "new S()?.put()"),
        ok.replace("new S().put()", "new S().put?.()"),
        ok.replace("new S().put()", "new S().other.put()"),
        ok.replace("import {", "import type {"),
        format!("{ok}\n S.prototype.put=x;"),
    ] {
        fs::write(&user, code).unwrap();
        check(&f, false);
    }
    fs::write(&user, ok).unwrap();
    check(&f, true);
    for code in [
        decl.replace("put()", "constructor() {return other;} put()"),
        decl.replace("Sink", "Sink extends Base"),
        decl.replace("put()", "static put()"),
        decl.replace("put()", "constructor(public put:any){} put()"),
        decl.replace("export", "@change export"),
    ] {
        fs::write(&target, code).unwrap();
        check(&f, false);
    }
    fs::write(&target, decl).unwrap();
    check(&f, true);
    drop(f);
    let conflict = root.path().join("sink.tsx");
    fs::write(&conflict, decl).unwrap();
    let reopened = open();
    check(&reopened, false);
    fs::remove_file(conflict).unwrap();
    check(&reopened, true);
}

#[test]
fn commonjs_inherited_instance_checks_the_entire_module_trail_without_promoting_calls() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let f = open();
    let put = |path: &str, s: &str| fs::write(root.path().join(path), s).unwrap();
    let remove = |path: &str| fs::remove_file(root.path().join(path)).unwrap();
    let parent="class Store {\n constructor(config){this.config=config}\n put(){}\n}\nmodule.exports=Store;";
    let child="const Alias=require('./store');\nclass Child\n extends Alias {\n   other(){return this.config}\n}\nconst client=new Child();\nconst run=()=>{'🌿';client.put(1); other.put(2); client.put(3)};\nmodule.exports=run;";
    put("store.js", parent);
    put("peer.js", parent);
    put("use.js", child);
    let id = "method:store.js:put:3";
    let check = |f: &CodeFacts, id: &str, expected: bool| {
        let r = typed_review(f, id, 10);
        assert_eq!(r["status"], "ok", "{r}");
        let sites = r["review"]["sites"]
            .as_array()
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        let src = fs::read_to_string(root.path().join("use.js")).unwrap();
        assert_eq!(sites.len(), if expected { 2 } else { 0 }, "{id} {src} {r}");
        assert_eq!(r["tests"], serde_json::json!([]), "{r}");
        assert!(
            r["affected"]
                .as_array()
                .unwrap()
                .iter()
                .all(|x| x["witness"]["kind"] == "imports"),
            "{r}"
        );
        if expected {
            assert!(r["review"]["note"]
                .as_str()
                .unwrap()
                .contains("javascript_inherited_instance"));
            let line = src.lines().nth(6).unwrap();
            let cols = line
                .match_indices("client.put")
                .map(|(i, _)| line[..i + 7].encode_utf16().count());
            for (row, col) in sites.iter().zip(cols) {
                assert_eq!(row["evidence"]["confidence"], "conditional");
                assert_eq!(row["evidence"]["file_path"], "use.js");
                assert_eq!(row["evidence"]["start_line"], 7);
                assert_eq!(row["receiver_line"], 6);
                assert_eq!(row["call_position"], format!("7:{col}"));
                assert_eq!(row["match_kind"], "javascript_inherited_instance");
                let b = row["receiver_binding"].as_str().unwrap();
                for needle in [
                    "client",
                    "Child",
                    "Alias",
                    "L1",
                    "L2",
                    "L3",
                    "Store",
                    id.split(':').nth(1).unwrap(),
                ] {
                    assert!(b.contains(needle), "{b}");
                }
            }
        }
    };
    check(&f, id, true);
    check(&f, "method:peer.js:put:3", false);
    put("use.js", &child.replace("./store", "./peer.js"));
    check(&f, id, false);
    check(&f, "method:peer.js:put:3", true);
    put("use.js", child);
    check(&f, id, true);
    for bad in [
        child.replace("const Alias", "let Alias"),
        child.replace("require('./store')", "require('store')"),
        child.replace("require('./store')", "require(spec)"),
        child.replace("require('./store')", "require?.('./store')"),
        child.replace("require('./store')", "loader('./store')"),
        child.replace("extends Alias", "extends wrap(Alias)"),
        child.replace("extends Alias", "extends ns.Alias"),
        child.replace("other(){", "put(){} other(){"),
        child.replace("other(){", "get put(){return null} other(){"),
        child.replace("other(){", "constructor(){super()} other(){"),
        child.replace("other(){", "put = fn; other(){"),
        child.replace("other(){", "[slot](){} other(){"),
        child.replace("other(){", "static { this.prototype.put=fn } other(){"),
        child.replace("return this.config", "this.put=mock"),
        child.replace("return this.config", "this[name]=mock"),
        child.replace("return this.config", "leak(this)"),
        child.replace("new Child()", "new Peer()"),
        child.replace("const client", "let client"),
        child.replace("run=()=>", "run=(client)=>"),
        child.replace("client.put(1)", "client[method](1)"),
        child.replace("client.put(1)", "client.put`msg`"),
        child.replace("run=()=>", "run=({client})=>"),
        child.replace("const Alias", "const require=fake; const Alias"),
        child.replace("class Child", "const shadow=client;class Child"),
        format!("{child}\nimport {{other}} from './namespace.mjs'"),
        child.replace("client.put(1)", "client.put?.(1)"),
        child.replace("client.put(1)", "client?.put(1)"),
        child.replace("client.put(1)", "return client"),
        format!("{child}\nexports.client=client"),
        format!("{child}\nChild.prototype.put=mock"),
        format!("{child}\nAlias.prototype.put=mock"),
        format!("{child}\nclient.put=mock"),
        format!("{child}\nconst replacement=Alias"),
        format!("{child}\nrequire.cache[mod]=replacement"),
        format!("{child}\neval('x')"),
    ] {
        put("use.js", &bad);
        check(&f, id, false);
    }
    put("use.js", child);
    check(&f, id, true);
    for bad in [
        parent.replace("this.config=config", "return another"),
        parent.replace("this.config=config", "this.put=mock"),
        parent.replace("this.config=config", "this[key]=mock"),
        parent.replace("this.config=config", "leak(this)"),
        parent.replace("class Store", "class Store extends Other"),
        parent.replace("module.exports=Store", "module.exports=Other"),
        parent.replace(
            "module.exports=Store",
            "Store.prototype.put=mock; module.exports=Store",
        ),
    ] {
        put("store.js", &bad);
        check(&f, id, false);
    }
    put("store.js", parent);
    check(&f, id, true);
    for edit in [
        "const C=require('./store'); C.prototype.put=mock;",
        "require('./store').prototype.put=mock;",
        "const Alias=require('./store'); Object.assign(Alias.prototype,{put:mock});",
        "const C=require('./store'); const proto=C.prototype; proto.put=mock;",
        "const C=require('./store'); module.exports=C;",
    ] {
        put("edit.js", edit);
        check(&f, id, false);
        remove("edit.js");
        check(&f, id, true);
    }
    put(
        "edit.js",
        "const C=require('./peer'); C.prototype.put=mock;",
    );
    check(&f, id, true);
    put(
        "edit.js",
        "const C=require('./store'); C.prototype.put=mock;",
    );
    drop(f);
    let f = open();
    check(&f, id, false);
    remove("edit.js");
    check(&f, id, true);
    // An incomplete index can neither establish nor restore this trail.
    fs::write(root.path().join("gap.js"), [0xff, 0xfe, 0]).unwrap();
    assert_eq!(typed_review(&f, id, 10)["freshness"]["status"], "partial");
    check(&f, id, false);
    remove("gap.js");
    check(&f, id, true);
    fs::rename(root.path().join("store.js"), root.path().join("moved.js")).unwrap();
    let moved = "method:moved.js:put:3";
    assert_ne!(typed_review(&f, id, 10)["status"], "ok");
    check(&f, moved, false);
    put("use.js", &child.replace("./store", "./moved"));
    check(&f, moved, true);
    // The re-export may introduce a consumer outside this file.
    put(
        "relay.js",
        "const Base=require('./moved'); module.exports=Base;",
    );
    put(
        "edit.js",
        "const B=require('./relay'); B.prototype.put=mock;",
    );
    check(&f, moved, false);
    remove("edit.js");
    check(&f, moved, false);
    remove("relay.js");
    check(&f, moved, true);
    put("use.js", child);
    remove("moved.js");
    assert_ne!(typed_review(&f, moved, 10)["status"], "ok");
    put("store.js", parent);
    check(&f, id, true);
}
