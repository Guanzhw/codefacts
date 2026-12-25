//! Verify receiver identity across native JavaScript and TypeScript bindings.
use codefacts::{lsp::LspMode, service::CodeFacts};
use std::fs;
use tempfile::tempdir;

#[test]
fn imported_javascript_class_is_not_the_storage_map() {
    for ext in ["js", "mjs"] {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let target = format!("bucket.{ext}");
        let class = root.path().join(&target);
        let source = r#"export default class Bucket extends Map {
 #store = new Map();
 * [Symbol.iterator]() {}
 set(k,v) { this.#store.set(k,v); }
 get(k) { return this.#store.get(k); }
 delete(k) { return this.#store.delete(k); }
 remove(k) { return this.delete(k); }
}"#;
        fs::write(&class, source).unwrap();
        fs::write(
            root.path().join("bucket.d.ts"),
            "export default class Bucket { get(k:string): string; }",
        )
        .unwrap();
        let app = root.path().join(format!("run.{ext}"));
        let caller=format!("import Local from './{target}';\nfunction run() {{ const item = new Local(); return item.get('x'); }}");
        fs::write(&app, &caller).unwrap();
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
        let get = format!("method:{target}:get:5");
        let bound = || facts.path("run", &get, None).unwrap()["status"] == "ok";
        assert!(bound());
        for method in ["set", "get", "delete"] {
            let edges = facts.expand(method, Some(&target), Some(12)).unwrap()["callees"].clone();
            assert!(
                !edges
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|e| e["evidence"]["confidence"] == "static" && e["to"]["name"] == method),
                "{edges}"
            );
        }
        assert_eq!(
            facts
                .path("remove", &format!("method:{target}:delete:6"), None)
                .unwrap()["status"],
            "ok"
        );
        let ambiguous = root.path().join("bucket.ts");
        fs::write(&ambiguous, "export default class Bucket { get(k) {} }").unwrap();
        assert!(!bound());
        fs::remove_file(ambiguous).unwrap();
        assert!(bound());
        for mutation in [
            "Bucket.prototype.get = cb;",
            "Object.assign(Bucket.prototype, {get: cb});",
            "Reflect.set(Bucket.prototype, 'get', cb);",
            "const change = Reflect.set; change(Bucket.prototype, 'get', cb);",
            "const Map = another;",
            "const Symbol = fake;",
            "class Child extends Bucket { get() {} }",
        ] {
            fs::write(&class, format!("{source}\n{mutation}")).unwrap();
            assert!(!bound(), "{mutation}");
        }
        fs::write(&class, source).unwrap();
        assert!(bound());
        for replacement in [
            "const item = new Map();",
            "const item = new Local(); item[key] = cb;",
            "const item = new Local(); item.get = cb;",
            "const item = new Local(); Reflect.set(item, 'get', cb);",
            "let item = new Local(); item = new Map();",
        ] {
            fs::write(
                &app,
                caller.replace("const item = new Local();", replacement),
            )
            .unwrap();
            assert!(!bound(), "{replacement}");
        }
    }
}

#[test]
fn named_static_import_requires_exact_export_and_receiver() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = root.path().join("client.ts");
    let app = root.path().join("call.ts");
    let source = "export class Client { static create() {} }";
    fs::write(&path, source).unwrap();
    let caller="import {Client as Factory} from './client.js';\nfunction invoke() { const client = () => Factory.create(); return Factory.create(); }";
    fs::write(&app, caller).unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let bound = || {
        facts
            .path("invoke", "method:client.ts:create:1", None)
            .unwrap()["status"]
            == "ok"
    };
    assert!(bound());
    for rejected in [
        "export class Client { create() {} }",
        "export class Other { static create() {} }",
        "class Client { static create() {} }",
        "export default class Client { static create() {} }",
        "export class Client { static create() {} } Client.create = cb;",
    ] {
        fs::write(&path, rejected).unwrap();
        assert!(!bound(), "{rejected}");
    }
    fs::write(&path, source).unwrap();
    assert!(bound());
    for change in [
        "function invoke(Factory) { Factory.create(); }",
        "function invoke() { const Factory=other; Factory.create(); }",
        "function invoke() { Factory.create = cb; Factory.create(); }",
        "function invoke() { const alias=Factory; alias.create=cb; Factory.create(); }",
        "function invoke() { const f=other; f.create(); }",
    ] {
        fs::write(
            &app,
            format!("import {{Client as Factory}} from './client.js';\n{change}"),
        )
        .unwrap();
        assert!(!bound(), "{change}");
    }
}

#[test]
fn arrow_can_capture_a_uniquely_bound_local_instance_of_its_own_class() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let app = root.path().join("call.ts");
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let bound = || {
        facts
            .path("callback", "method:call.ts:run:2", None)
            .unwrap()["status"]
            == "ok"
    };
    let source="export class Client {\n run() {}\n static create() { const x = new Client(); const callback = async () => { return x.run(); }; }\n}";
    fs::write(&app, source).unwrap();
    assert!(bound());
    for rejected in [
        source.replace("async ()", "async (x)"),
        source.replace("x.run()", "other.run()"),
        source.replace("new Client()", "new Other()"),
        source.replace("const x", "let x"),
        source.replace("const callback", "x[key] = cb; const callback"),
        source.replace(
            "const callback",
            "const alias = x; alias[key] = cb; const callback",
        ),
        source.replace("create()", "create(Client)"),
    ] {
        fs::write(&app, &rejected).unwrap();
        assert!(!bound(), "{rejected}");
    }
}

#[test]
fn exported_class_value_mutation_blocks_static_imports() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let class = root.path().join("a.ts");
    fs::write(
        root.path().join("caller.ts"),
        "import {A} from './a.js'; function invoke() { return A.make(); }",
    )
    .unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    for mutation in [
        "A[key] = cb;",
        "const alias=A; alias[key]=cb;",
        "Object.assign(A, {make: cb});",
        "A.make=other;",
        "const fn=Object['assign']; fn(A,{make:other});",
    ] {
        fs::write(
            &class,
            format!("export class A {{ static make() {{}} }}\n{mutation}"),
        )
        .unwrap();
        assert_eq!(
            facts.path("invoke", "method:a.ts:make:1", None).unwrap()["status"],
            "no_static_path",
            "{mutation}"
        );
    }
}

#[test]
fn javascript_does_not_guess_typescript_extensions_or_rebind_shadow_class() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::write(
        root.path().join("bucket.ts"),
        "export default class Bucket { get() {} }",
    )
    .unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    for import in ["./bucket", "./bucket.ts", "./bucket.js", "./bucket.mjs"] {
        fs::write(
            root.path().join("run.js"),
            format!(
                "import B from '{import}'; function invoke() {{ const c = new B(); c.get(); }}"
            ),
        )
        .unwrap();
        assert_eq!(
            facts
                .path("invoke", "method:bucket.ts:get:1", None)
                .unwrap()["status"],
            "no_static_path"
        );
    }
    fs::write(root.path().join("run.js"), "class Actual { get(){} }").unwrap();
    fs::write(root.path().join("test.ts"),"export class A { get(){} static create(){\nclass A { get(){} } const client=new A(); const nested=()=>client.get(); } }").unwrap();
    assert_ne!(
        facts.path("nested", "method:test.ts:get:1", None).unwrap()["status"],
        "ok"
    );
}

#[test]
fn file_scoped_test_callback_syntax_does_not_become_a_test_witness() {
    use codefacts::service::ImpactOptions;
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::write(
        root.path().join("lib.js"),
        "export default class Lib { send() {} }",
    )
    .unwrap();
    let src = r#"import Lib from "./lib.js"
test("handles empty input", () => {
    const api = new Lib();
    api.send();
})
"#;
    let file = root.path().join("app.test.js");
    fs::write(&file, src).unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let page = || {
        facts
            .impact(ImpactOptions {
                symbol: "send",
                file_path: Some("lib.js"),
                max_depth: Some(1),
                limit: Some(50),
            })
            .unwrap()
    };
    let r = page();
    let ctx = serde_json::json!({"syntax":"test","title":"handles empty input","line":2});
    assert_eq!(r["review"]["sites"][0]["test_context"], ctx, "{r}");
    assert_eq!(r["review"]["sites"][0]["call_position"], "4:8");
    assert_eq!(r["review"]["sites"][0]["evidence"]["confidence"], "static");
    assert_eq!(r["tests"], serde_json::json!([]));
    assert!(r["review"]["note"]
        .as_str()
        .unwrap()
        .contains("syntax only"));
    let hash = r["review"]["sites"][0]["evidence"]["source_hash"].clone();
    fs::write(&file, src.replace("empty", "valid")).unwrap();
    let next = page();
    assert_eq!(
        next["review"]["sites"][0]["test_context"]["title"],
        "handles valid input"
    );
    assert_ne!(hash, next["review"]["sites"][0]["evidence"]["source_hash"]);
    fs::write(&file, src.replace("test(", "register(")).unwrap();
    let last = page();
    assert!(last["review"]["sites"][0].get("test_context").is_none());
    assert_eq!(last["review"]["sites"][0]["call_position"], "4:8");
    assert!(!last["review"]["note"]
        .as_str()
        .unwrap()
        .contains("test_context"));
    assert_eq!(last["tests"], r["tests"]);
}

#[test]
fn imported_javascript_super_uses_the_method_home_across_edits() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let put = |file: &str, s: &str| fs::write(root.path().join(file), s).unwrap();
    let remove = |file: &str| fs::remove_file(root.path().join(file)).unwrap();
    let parent = "export default class Parent {\n  put() {}\n}\nexport class Peer { put(){} }";
    let child="import Base, {Peer as Decoy} from '../core.base.js';\nexport class Child extends Base {\n  put(){}\n  send(){'🚲'; return () => super.put()}\n}";
    fs::create_dir(root.path().join("sub")).unwrap();
    put("core.base.js", parent);
    put("sub/app.mjs", child);
    put("other.js", "export class Unrelated { put(){} }");
    let check = |f: &CodeFacts, want: Option<&str>| {
        let page = f.expand("send", None, Some(20)).unwrap();
        let mut actual = Vec::new();
        for site in page["callees"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["to"]["name"] == "put")
        {
            if site["evidence"]["confidence"] == "static" {
                assert_eq!(site["receiver_binding"], "javascript_imported_super");
                let col = "  send(){'🚲'; return () => super.".encode_utf16().count();
                assert_eq!(site["call_position"], format!("4:{col}"));
                actual.push(site["to"]["id"].as_str().unwrap());
            } else {
                assert_ne!(site["receiver_binding"], "javascript_imported_super");
            }
        }
        assert_eq!(actual, want.into_iter().collect::<Vec<_>>(), "{page}");
    };
    let target = Some("method:core.base.js:put:2");
    let f = open();
    check(&f, target);
    for id in [
        "method:sub/app.mjs:put:3",
        "method:core.base.js:put:4",
        "method:other.js:put:1",
    ] {
        assert_eq!(
            f.path("send", id, None).unwrap()["status"],
            "no_static_path"
        );
    }
    put(
        "sub/app.mjs",
        &child.replace("extends Base", "extends Decoy"),
    );
    check(&f, Some("method:core.base.js:put:4"));
    put("sub/app.mjs", child);
    put("core.base.js", &parent.replace("  put()", "\n  put()"));
    check(&f, Some("method:core.base.js:put:3"));
    put("core.base.js", &parent.replace("default ", ""));
    check(&f, None);
    put("core.base.js", parent);
    check(&f, target);
    put("core.base.ts", "export default class Other {put(){}}");
    check(&f, None);
    remove("core.base.ts");
    check(&f, target);
    put(
        "patch.js",
        "import Base from './core.base.js'; Base.prototype.put=other;",
    );
    check(&f, None);
    put(
        "patch.js",
        "import Base from './core.base.js'; Base.prototype.other=replacement;",
    );
    check(&f, target);
    put("alias.js", "export {default as P} from './core.base.js';");
    put(
        "patch.js",
        "import {P} from './alias.js'; Object.assign(P.prototype,{ put })",
    );
    check(&f, None);
    remove("patch.js");
    check(&f, target);
    put(
        "patch.js",
        "import {Child} from './sub/app.mjs'; Object.setPrototypeOf(Child.prototype,other)",
    );
    check(&f, None);
    remove("patch.js");
    drop(f);
    let f = open();
    check(&f, target);
    remove("core.base.js");
    check(&f, None);
    put("core.base.mjs", parent);
    check(&f, None);
    put("sub/app.mjs", &child.replace("base.js", "base.mjs"));
    check(&f, Some("method:core.base.mjs:put:2"));
}

#[test]
fn imported_javascript_super_excludes_unstable_receivers_and_wrong_slots() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let base = "export class Parent { put(){} }";
    let app="import {Parent as P} from './base.js'; export default class Child extends P { send(){return super.put()} }";
    fs::write(
        root.path().join("other.js"),
        "export default class Peer {put(){}}",
    )
    .unwrap();
    let check = |parent: &str, caller: &str, want: bool| {
        fs::write(root.path().join("base.js"), parent).unwrap();
        fs::write(root.path().join("app.js"), caller).unwrap();
        let page = f.expand("send", None, Some(20)).unwrap();
        let rows = page["callees"].as_array().unwrap();
        let correct = rows
            .iter()
            .filter(|e| e["to"]["name"] == "put" && e["evidence"]["confidence"] == "static")
            .collect::<Vec<_>>();
        assert_eq!(correct.len(), usize::from(want), "{parent} {caller} {page}");
        if want {
            assert_eq!(correct[0]["receiver_binding"], "javascript_imported_super");
            assert_eq!(correct[0]["to"]["id"], "method:base.js:put:1");
        } else {
            assert!(
                rows.iter()
                    .all(|e| e["receiver_binding"] != "javascript_imported_super"),
                "{page}"
            );
        }
    };
    check(base, app, true);
    for bad in [
        "export default class Parent {put(){}}",
        "export class Parent extends Unknown {put(){}}",
        "export class Parent { get put(){return other} }",
        "export class Parent { static put(){} }",
        "export class Parent { put=other }",
        "export class Parent { put(){} put=other }",
        "export class Parent { put(){} put(){} }",
        "export class Parent { put(){} 'put'(){} }",
        "export class Parent { put(){} [key](){} }",
        "export class Parent { put(){} [key]=other }",
        "export class Parent { put(){} static { leak(this) } }",
        "export class Parent { put(){} } Parent=Other",
        "export class Parent { put(){} } const alias=Parent; alias.prototype.put=other",
        "export class Parent { put(){} } module.exports=Other",
        "export class Parent { put(){} } export {Other as Parent}",
        "export class Parent { put(){} } export * from './other.js'",
    ] {
        check(bad, app, false);
    }
    for bad in [
        app.replace("Parent as P", "Another as P"),
        app.replace("{Parent as P}", "P"),
        app.replace("./base.js", "./base"),
        app.replace("./base.js", "./base.js?raw"),
        app.replace("./base.js", "base.js"),
        app.replace("extends P", "extends mixin(P)"),
        app.replace("extends P", "extends ns.P"),
        app.replace("send()", "static send()"),
        app.replace("super.put()", "super.put?.()"),
        app.replace("super.put()", "{ relay(){return super.put()} }"),
        app.replace(
            "super.put()",
            "class Other extends P { relay(){return super.put()} }",
        ),
        format!("{app}\nP.prototype.put=other"),
        format!("{app}\nclass X {{}}; Object.setPrototypeOf(Child.prototype, X.prototype)"),
        format!("{app}\nlet alias=P; leak(alias)"),
        format!("{app}\nimport P from './other.js'"),
        format!("{app}\nP=Other"),
        format!("{app}\nmodule.exports=Other"),
    ] {
        check(base, &bad, false);
    }
    check(base, app, true);
}

#[test]
fn imported_javascript_super_respects_the_export_slot_and_the_first_prototype() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("d"), LspMode::Off).unwrap();
    let f = open();
    let put = |file: &str, s: &str| fs::write(root.path().join(file), s).unwrap();
    let base = "import {Root} from './root.js';
class Parent extends Root {
  put(){ print(this.constructor.TAG) }
}
class Alternate { put(){} }
export default Parent";
    let app = "import Alias from './base.js'
class Child extends Alias {
  put(){}
  send(){return super.put()}
}
export default Child";
    let check = |f: &CodeFacts, expected: Option<usize>| {
        let page = f.expand("send", None, Some(20)).unwrap();
        let got = page["callees"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["to"]["name"] == "put" && e["evidence"]["confidence"] == "static")
            .map(|e| {
                assert_eq!(e["receiver_binding"], "javascript_imported_super");
                assert_eq!(e["call_position"], "4:22");
                e["to"]["id"].as_str().unwrap().to_owned()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            got,
            expected
                .map(|i| format!("method:base.js:put:{i}"))
                .into_iter()
                .collect::<Vec<_>>(),
            "{page}"
        );
    };
    put("root.js", "export class Root {put(){}}");
    put("base.js", base);
    put("app.js", app);
    check(&f, Some(3));
    put(
        "base.js",
        &base.replace("default Parent", "default Alternate"),
    );
    check(&f, Some(5));
    for rejected in [
        base.replace("put(){ print(this.constructor.TAG) }", ""),
        base.replace(
            "put(){ print(this.constructor.TAG) }",
            "get put(){return callback}",
        ),
        base.replace("put(){ print(this.constructor.TAG) }", "static put(){}"),
        base.replace("put(){ print(this.constructor.TAG) }", "put = fn"),
        base.replace("Parent extends Root", "Parent extends mixin(Root)"),
        base.replace("Parent extends Root", "Parent extends Dynamic"),
        base.replace("Parent extends Root", "Parent extends lib.Root"),
        base.replace("./root.js", "pkg"),
        base.replace("this.constructor.TAG", "this.constructor"),
        base.replace("this.constructor.TAG", "this.constructor[name]"),
        base.replace("this.constructor.TAG", "this.constructor.prototype"),
        base.replace("this.constructor.TAG", "this.constructor.TAG=other"),
        base.replace("export default Parent", "export default make(Parent)"),
        base.replace("export default Parent", "export default Other"),
        base.replace("export default Parent", "export {Parent}"),
        base.replace("export default Parent", "export default Root"),
        base.replace("export default Parent", "const p=Parent;export default p"),
        base.replace(
            "export default Parent",
            "Parent=Alternate; export default Parent",
        ),
        base.replace(
            "export default Parent",
            "export default Parent; Parent=Alternate",
        ),
        format!("{base}\nexport default Alternate"),
        format!("{base}\nexport {{default}} from './root.js'"),
        format!("{base}\nmodule.exports=Alternate"),
        format!("{base}\nObject.setPrototypeOf(Parent.prototype,other)"),
        format!("{base}\nParent.prototype.put = callback"),
        format!("{base}\nconst proto=Parent.prototype; proto.put=other"),
        "export default Parent; class Parent {put(){}}".to_owned(),
    ] {
        put("base.js", &rejected);
        check(&f, None);
    }
    put("base.js", base);
    check(&f, Some(3));
    for rejected in [
        app.replace("default Child", "default Alias"),
        app.replace("default Child", "default other"),
        app.replace("default Child", "default wrap(Child)"),
        app.replace("super.put()", "super.put?.()"),
        app.replace("super.put()", "super['put']()"),
        app.replace("super.put()", "({f(){return super.put()}})"),
        app.replace("send(){", "static send(){"),
        app.replace("extends Alias", "extends Other"),
        format!("{app}\nexport default Child"),
        format!("{app}\nimport Alias from './peer.js'"),
    ] {
        put("app.js", &rejected);
        check(&f, None);
    }
    put("app.js", app);
    check(&f, Some(3));
    // A second subclass is not an alias of the base. Its own edit
    // does not redirect an unrelated child's super access. Check the
    // same module reused as a genuine forwarder across refreshes.
    let local = "import P from './base.js';
class Side extends P { run(){ Side.check() } static check(){} }
export default Side";
    put("side.js", local);
    put(
        "write.js",
        "import S from './side.js'; S.prototype.put = other;",
    );
    check(&f, Some(3));
    // An escaped string and an unrelated, locally named prototype have
    // no path to either import. They must not revoke the whole project.
    put(
        "other.js",
        r#"import {text} from './peer.js'; const x='a\u0000b'; watch(Widget.prototype,'mark')"#,
    );
    check(&f, Some(3));
    for forwarded in [
        "import P from './base.js'; export default P",
        "import P from './base.js'; class Side extends P {} Side=P; export default Side",
        "import P from './base.js'; class Side extends P {} export default Side;export {P}",
        "import P from './base.js'; class Side extends P {static get ref(){return P}} export default Side",
        "import P from './base.js'; class Side extends P {} export default Side;module.exports=P",
        "import P from './base.js'; class Side extends P {} export default Side;const ns={Side}",
        "import P from './base.js'; class Side extends P {} export default Side;call(Side)",
    ] {
        put("side.js", forwarded);
        check(&f, None);
        put("side.js", local);
        check(&f, Some(3));
    }
    for rewrite in [
        "Object.getPrototypeOf(S.prototype).put=other",
        "S.prototype.__proto__.put=other",
        "S.prototype['__proto__'].put=other",
        "Reflect.getPrototypeOf(S).prototype.put=other",
    ] {
        put("write.js", &format!("import S from './side.js'; {rewrite}"));
        check(&f, None);
    }
    fs::remove_file(root.path().join("write.js")).unwrap();
    check(&f, Some(3));
    put(
        "rewrite.js",
        "import A from './base.js'; A.prototype.put=other;",
    );
    check(&f, None);
    drop(f);
    let f = open();
    check(&f, None);
    put(
        "rewrite.js",
        "import A from './base.js'; A.prototype.unrelated=other;",
    );
    check(&f, Some(3));
    put(
        "base.js",
        "class Parent {\n  put(){}\n} export default Parent;",
    );
    check(&f, Some(2));
    put("base.ts", "export default class Parent {put(){}}");
    check(&f, None);
    fs::remove_file(root.path().join("base.ts")).unwrap();
    check(&f, Some(2));
    fs::remove_file(root.path().join("base.js")).unwrap();
    check(&f, None);
    put("base.js", base);
    check(&f, Some(3));
}

#[test]
fn commonjs_super_rechecks_the_lexical_parent_and_mutations() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let put = |p: &str, s: &str| fs::write(root.path().join(p), s).unwrap();
    let remove = |p: &str| fs::remove_file(root.path().join(p)).unwrap();
    fs::create_dir(root.path().join("lib")).unwrap();
    let base = "class Handler {\n put(){}\n}\nHandler.tag = 1;\nmodule.exports = Handler;";
    let inline = "module.exports = class Handler {\n put(){}\n}";
    let child="const Alias=require('../core');\nmodule.exports = class Child extends Alias {\n put(){}\n run(){'🧪'; return () => super.put()}\n}";
    put("core.js", base);
    put("lib/use.js", child);
    put("other.js", "module.exports=class Unrelated {put(){}}");
    let id = "method:core.js:put:2";
    let check = |f: &CodeFacts, want: Option<&str>| {
        let page = f.expand("run", None, Some(20)).unwrap();
        let mut got = Vec::new();
        for edge in page["callees"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["to"]["name"] == "put")
        {
            if edge["evidence"]["confidence"] == "static" {
                assert_eq!(edge["receiver_binding"], "javascript_commonjs_super");
                let col = " run(){'🧪'; return () => super.".encode_utf16().count();
                assert_eq!(edge["call_position"], format!("4:{col}"));
                got.push(edge["to"]["id"].as_str().unwrap());
            } else {
                assert_ne!(edge["receiver_binding"], "javascript_commonjs_super");
            }
        }
        assert_eq!(got, want.into_iter().collect::<Vec<_>>(), "{page}");
    };
    let f = open();
    check(&f, Some(id));
    for bad in ["method:lib/use.js:put:3", "method:other.js:put:1"] {
        assert_eq!(
            f.path("run", bad, None).unwrap()["status"],
            "no_static_path"
        );
    }
    put("core.js", inline);
    check(&f, Some(id));
    put("core.js", &base.replace(" put()", "\n put()"));
    check(&f, Some("method:core.js:put:3"));
    put("core.js", &base.replace("put()", "get()"));
    check(&f, None);
    put("core.js", base);
    check(&f, Some(id));
    put("core", "module.exports=class Elsewhere{put(){}}");
    check(&f, None);
    remove("core");
    fs::create_dir(root.path().join("core")).unwrap();
    put("core/index.js", inline);
    check(&f, None);
    remove("core/index.js");
    put("core.ts", "export class Another {put(){}}");
    check(&f, None);
    remove("core.ts");
    check(&f, Some(id));
    put("lib/use.js", &child.replace("../core", "../core.js"));
    check(&f, Some(id));
    put(
        "patch.js",
        "const A=require('./core');A.prototype.other=replacement",
    );
    check(&f, Some(id));
    put(
        "patch.js",
        "const A=require('./core');A.prototype.put=replacement",
    );
    check(&f, None);
    put("forward.js", "module.exports=require('./core')");
    put(
        "patch.js",
        "const A=require('./forward');const B=A;Object.assign(B.prototype,{put})",
    );
    check(&f, None);
    put(
        "patch.js",
        "const C=require('./lib/use');Object.setPrototypeOf(C.prototype, other)",
    );
    check(&f, None);
    remove("patch.js");
    check(&f, Some(id));
    fs::write(root.path().join("gap.js"), [255, 254, 253]).unwrap();
    check(&f, None);
    drop(f);
    let f = open();
    check(&f, None);
    remove("gap.js");
    check(&f, Some(id));
    remove("core.js");
    check(&f, None);
    put("other.js", base);
    put("lib/use.js", &child.replace("../core", "../other"));
    check(&f, Some("method:other.js:put:2"));
    drop(f);
    check(&open(), Some("method:other.js:put:2"));
}

#[test]
fn commonjs_super_excludes_unstable_modules_and_non_instance_slots() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let parent = "class Parent { put(){} } module.exports=Parent;";
    let child="const Base=require('./parent'); class Derived extends Base { run(){return super.put()} } module.exports=Derived;";
    fs::write(
        root.path().join("peer.js"),
        "module.exports=class Peer {put(){}}",
    )
    .unwrap();
    let check = |p: &str, c: &str, want: bool| {
        fs::write(root.path().join("parent.js"), p).unwrap();
        fs::write(root.path().join("child.js"), c).unwrap();
        let page = f.expand("run", None, Some(20)).unwrap();
        let edges = page["callees"].as_array().unwrap();
        let hits = edges
            .iter()
            .filter(|e| e["to"]["name"] == "put" && e["evidence"]["confidence"] == "static")
            .collect::<Vec<_>>();
        assert_eq!(hits.len(), usize::from(want), "{p} {c} {page}");
        if want {
            assert_eq!(hits[0]["to"]["id"], "method:parent.js:put:1");
            assert_eq!(hits[0]["receiver_binding"], "javascript_commonjs_super");
        } else {
            assert!(
                edges
                    .iter()
                    .all(|e| e["receiver_binding"] != "javascript_commonjs_super"),
                "{page}"
            );
        }
    };
    check(parent, child, true);
    // A genuinely empty class does not mask the method on Peer.
    // This case used to stop at Parent even though its export and
    // its relative parent import both gave a unique binding.
    fs::write(
        root.path().join("parent.js"),
        "const Prev=require('./peer');class Parent extends Prev {} module.exports=Parent;",
    )
    .unwrap();
    let v = f.expand("run", None, Some(20)).unwrap();
    let calls = v["callees"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["to"]["name"] == "put" && e["evidence"]["confidence"] == "static")
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["to"]["id"], "method:peer.js:put:1");
    assert!(calls[0]["receiver_binding"]
        .as_str()
        .unwrap()
        .starts_with("javascript_commonjs_ancestor "));
    let setter = "Object.defineProperty(Parent.prototype,'other',{value: replacement});";
    check(&format!("{parent}{setter}"), child, true);
    for bad in [
        "class Parent {get put(){return other}} module.exports=Parent;",
        "class Parent {static put(){}} module.exports=Parent;",
        "class Parent {set put(x){}} module.exports=Parent;",
        "class Parent {put=other} module.exports=Parent;",
        "class Parent {put(){} put(){}} module.exports=Parent;",
        "class Parent {put(){} ['put'](){}} module.exports=Parent;",
        "class Parent {put(){} static { escape(this) }} module.exports=Parent;",
        "class Parent {put(){} [key]=other} module.exports=Parent;",
        "class Parent {put(){} } module.exports={Parent};",
        "class Parent {put(){}} module.exports=class Empty extends Parent {};",
        "const Prev=require('./peer');class Parent extends Prev { get put(){return fn} } module.exports=Parent;",
        "class Parent {put(){}} Parent=Other;module.exports=Parent;",
        "export default class Parent {put(){}}",
        "module.exports=class Parent {put(){}};module.exports=other;",
    ] {
        check(bad, child, false);
    }
    for suffix in [
        "Parent.prototype.put=other;",
        "Object.defineProperty(Parent.prototype,'put',{value:other})",
        "Object.defineProperty(Parent.prototype,key,{value:other})",
        "const Object=other;Object.defineProperty(Parent.prototype,'other',{value:q})",
        "const A=Parent; A.prototype.put=other;",
        "module.exports.prototype.put=other;",
        "exports=other;",
        "register(Parent);",
        "const fake=module;",
        "Object.setPrototypeOf(Parent.prototype,alt);",
        "eval(code);",
    ] {
        check(&format!("{parent}{suffix}"), child, false);
    }
    // Reading keys or copying into a new data object cannot replace a
    // method on Parent.prototype. An unknown destination still vetoes it.
    for op in [
        "Object.keys(input)",
        "Object.assign({}, input)",
        "Object.assign({[input.key]:false, flag:true}, input)",
    ] {
        check(
            &parent.replace("put(){}", &format!("put(input){{ return {op} }}")),
            child,
            true,
        );
    }
    for op in [
        "Object.keys(Parent.prototype)",
        "Object.assign(input, {put:other})",
        "Object.assign(Parent.prototype, {put:other})",
        "Object.assign({__proto__:Parent.prototype}, other)",
        "Object.assign({set key(x){other(x)}}, input)",
        "Object.assign({...input}, input)",
        "Object.assign?.({}, input)",
        "const Object=other; Object.keys(input)",
    ] {
        check(
            &parent.replace("put(){}", &format!("put(input){{ {op} }}")),
            child,
            false,
        );
    }
    let once = child.replace("const Base", "let Base");
    check(parent, &once, true);
    // Data attached to the constructor is distinct from the instance
    // prototype. Only direct reads of a uniquely assigned literal qualify.
    let table = |read: &str, setup: &str| {
        format!("let Base=require('./parent'); class Derived extends Base {{ run(x){{ {read} return super.put() }} }} {setup} module.exports=Derived;")
    };
    let data = "Derived.labels={'x':'one', y:'two'};";
    for (read, setup) in [
        ("const label=Derived.labels[x] || x;", data),
        ("this.label=Derived.labels[x];", data),
        ("const label=x && Derived.labels[x];", data),
        ("returnValue(Derived.labels[x] || x);", data),
        (
            "for (const item of Derived.labels) use(item);",
            "Derived.labels=['one','two'];",
        ),
    ] {
        check(parent, &table(read, setup), true)
    }
    for (read, setup) in [
        ("const t=Derived.labels;", data),
        ("Derived.labels[x]=bad;", data),
        ("other.fn=Derived.labels[x];", data),
        ("this.__proto__=Derived.labels[x];", data),
        ("this[secret]=Derived.labels[x];", data),
        ("++Derived.labels[x];", data),
        ("delete Derived.labels[x];", data),
        ("const t=Derived.labels[x] || x;", "Derived.labels=other;"),
        (
            "const t=Derived.labels[x] || x;",
            "Derived.labels={get x(){return this}};",
        ),
        (
            "const t=Derived.labels[x] || x;",
            "Derived.labels={...other};",
        ),
        (
            "const t=Derived.labels[x] || x;",
            "Derived.labels={'__proto__':null};",
        ),
        (
            "const t=Derived.labels[x] || x;",
            "Derived.labels={x:other};",
        ),
        (
            "const t=Derived.labels[x] || x;",
            "Derived.labels={x:'a'};Derived.labels={};",
        ),
        (
            "const t=Derived.labels[x] || x;",
            "function f(){Derived.labels={x:'a'}}",
        ),
        ("const t=Derived.labels[x] || x;", ""),
        (
            "for(const item of Derived.labels)use(item);",
            "Derived.labels=[...items]",
        ),
        (
            "const t=Derived.labels[x] || x;Derived.prototype.put=other;",
            data,
        ),
        (
            "const t=Derived.prototype[x] || x;",
            "Derived.prototype={x:'a'};",
        ),
        (
            "const t=Derived.labels[x] || x;",
            "Derived.labels={x:'a'};Derived.labels[x]=bad;",
        ),
    ] {
        check(parent, &table(read, setup), false)
    }
    for bad in [
        child.replace("const Base", "var Base"),
        once.replace("class Derived", "Base=other;class Derived"),
        once.replace("class Derived", "({Base}=other);class Derived"),
        once.replace("class Derived", "[Base]=other;class Derived"),
        once.replace("class Derived", "Base ||= other;class Derived"),
        once.replace("class Derived", "for(Base of list){}class Derived"),
        once.replace("class Derived", "let other=Base;class Derived"),
        once.replace("class Derived", "const x={Base};class Derived"),
        once.replace("run(){", "run(){ let Base;"),
        once.replace("class Derived", "function f(){ Base=other } class Derived"),
        once.replace("class Derived", "eval('Base=x');class Derived"),
        once.replace("class Derived", "class Other extends Base{}class Derived"),
        format!("{once} Base=other;"),
        format!("{once} const more=require('./parent.js');"),
        format!("{once} Base.prototype.put=other;"),
        child.replace("./parent", "parent"),
        child.replace("./parent", "../parent"),
        child.replace("'./parent'", "key"),
        child.replace("'./parent'", "'./parent', x"),
        child.replace("./parent", r"./p\u0061rent"),
        child.replace("require(", "require?.("),
        child.replace("const Base", "const require=hook; const Base"),
        child.replace("const Base", "const loader=require; const Base"),
        child.replace("extends Base", "extends proxy(Base)"),
        child.replace("run(){", "static run(){"),
        child.replace("super.put()", "super['put']()"),
        child.replace("super.put()", "super.put?.()"),
        child.replace("super.put()", "super.put"),
        child.replace(
            "super.put()",
            "class Inner extends Base { nested(){super.put()} }",
        ),
        child.replace(
            "module.exports=Derived",
            "register(Derived);module.exports=Derived",
        ),
        child.replace("module.exports=Derived", "module.exports=other"),
        format!("{child} Base.prototype.put=q;"),
        format!("{child} const holder=Derived.prototype;"),
        format!("{child} Object.setPrototypeOf(Derived.prototype,b);"),
        format!("{child} const Other=require('./parent.js'); Other.prototype.put=q;"),
    ] {
        check(parent, &bad, false);
    }
    check(parent, child, true);
}

#[test]
fn commonjs_super_distinguishes_class_exports_from_barrels_and_limits_named_vetoes() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let put = |p: &str, s: &str| fs::write(root.path().join(p), s).unwrap();
    put("base.js", "module.exports=class Base { send(){} }");
    put("sub.js","const Local=require('./base');module.exports=class Sub extends Local { callSite(){return super.send()} }");
    let check = |enabled: bool| {
        let page = f.expand("callSite", None, Some(10)).unwrap();
        let sites = page["callees"].as_array().unwrap();
        assert_eq!(
            sites
                .iter()
                .filter(|q| q["to"]["name"] == "send" && q["evidence"]["confidence"] == "static")
                .count(),
            usize::from(enabled),
            "{page}"
        );
        assert_eq!(
            sites
                .iter()
                .any(|q| q["receiver_binding"] == "javascript_commonjs_super"),
            enabled
        );
    };
    let derived="const Other=require('./base'); class Sibling extends Other { check(){return this.a===Sibling.prototype.a} } module.exports=Sibling;";
    let writer = "Object.defineProperty(Sibling.prototype,'a',{value:replacement});";
    put("write.js", &format!("{derived}{writer}"));
    check(true);
    for bad in [
        writer.replace("'a'", "'send'"),
        writer.replace("'a'", "key"),
        writer.replace("Sibling.prototype", "Other.prototype"),
        writer.replace("Sibling.prototype", "Sibling['prototype']"),
        format!("const Object=custom;{writer}"),
        format!("{writer}Other.prototype.send=replacement;"),
        format!("{writer}const A=Other;Object.assign(A.prototype,{{send}});"),
        format!("{writer}Object.setPrototypeOf(Other.prototype,another);"),
        format!("{writer}const obj=Object.getPrototypeOf(Sibling.prototype);obj.send=other;"),
    ] {
        put("write.js", &format!("{derived}{bad}"));
        check(false);
    }
    put(
        "write.js",
        "const X=require('./package');X.prototype.send=other;",
    );
    let local="const Imported=require('./base');module.exports=class Local { run(){ return new Imported() } }";
    put("package.js", local);
    check(true);
    let declared="class Local { run(){const Imported=require('./base');return new Imported()} static check(v){return v.ok} static use(v){return Local.check(v)} } module.exports=Local;";
    put("package.js", declared);
    check(true);
    for bad in [
        declared.replace("Local.check(v)", "Local.check"),
        declared.replace("return v.ok", "return this"),
        declared.replace("class Local", "class Local extends Other"),
        declared.replace("static check(v)", "static get check()"),
        declared.replace("static check(v)", "static check(){} static check(v)"),
        declared.replace(
            "module.exports=Local;",
            "Local=Imported;module.exports=Local;",
        ),
        declared.replace(
            "module.exports=Local;",
            "module.exports=Local;module.exports=Imported;",
        ),
        declared.replace("Local.check(v)", "Local.a(v)"),
        declared.replace("Local.check(v)", "Local.check=Imported"),
    ] {
        put("package.js", &bad);
        check(false);
    }
    put("package.js", "const X=require('./base');module.exports=X;");
    check(false);
    put("package.js", "module.exports=require('./base');");
    check(false);
    put("package.js", local);
    check(true);
    put("package.js", &format!("{local};module.exports=Imported;"));
    check(false);
    put("package.js", local);
    check(true);
    put(
        "write.js",
        "const X=require('./package');const B=require('./base');B.prototype.send=other;",
    );
    check(false);
}

#[test]
fn commonjs_super_helper_trails_do_not_create_static_paths_or_test_witnesses() {
    use codefacts::service::ImpactOptions;
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let put = |p: &str, s: &str| fs::write(root.path().join(p), s).unwrap();
    let parent = "class Parent {\n put(){}\n}\ninstall(Parent, 'tag');\nmodule.exports = Parent;";
    let child="const Base=require('./z');\nclass Child extends Base {\n run(){super.put()}\n}\nregister(Child);\nmodule.exports=Child;";
    put("z.js", parent);
    put("work.test.js", child);
    for i in 0..36 {
        put(
            &format!("a{i}.js"),
            &format!("module.exports=class Peer{i} {{put(){{}}}}"),
        );
    }
    let id = "method:z.js:put:2";
    let hint = |f: &CodeFacts, file: &str| {
        let result = f
            .impact(ImpactOptions {
                symbol: "put",
                file_path: Some(file),
                max_depth: Some(2),
                limit: Some(20),
            })
            .unwrap();
        assert_eq!(result["status"], "ok", "{result}");
        assert_eq!(result["affected"], serde_json::json!([]));
        assert_eq!(result["tests"], serde_json::json!([]));
        if file == "z.js" {
            assert_eq!(f.path("run", id, None).unwrap()["status"], "no_static_path");
        }
        let rows = result["review"]["sites"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|v| v["match_kind"] == "javascript_super_review")
            .collect::<Vec<_>>();
        assert!(rows.len() <= 1, "{result}");
        rows.first().map(|row| {
            assert_eq!(row["evidence"]["confidence"], "conditional");
            assert_eq!(row["evidence"]["file_path"], "work.test.js");
            let content = fs::read_to_string(root.path().join("work.test.js")).unwrap();
            let prefix = content
                .lines()
                .nth(2)
                .unwrap()
                .split_once("super.")
                .unwrap()
                .0;
            assert_eq!(
                row["call_position"],
                format!("3:{}", prefix.encode_utf16().count() + 6)
            );
            assert_eq!(row["receiver_line"], 2);
            assert!(row["evidence"]["source_hash"]
                .as_str()
                .is_some_and(|v| v.len() == 64));
            assert!(result["review"]["condition"]
                .as_str()
                .unwrap()
                .contains("helper"));
            row["receiver_binding"].as_str().unwrap().to_owned()
        })
    };
    let f = open();
    let both = hint(&f, "z.js").unwrap();
    assert!(
        both.contains("register at work.test.js:5")
            && both.contains("install at z.js:4")
            && both.contains("extends Base")
            && both.contains("exports Parent")
    );
    assert_eq!(hint(&f, "a0.js"), None);
    let scoped = child.replace("run(){", "run(module){module.notify();");
    put("work.test.js", &scoped);
    assert_eq!(hint(&f, "z.js").unwrap(), both);
    let meta = format!(
        "{scoped}\nChild.Meta=class extends (Base.Meta) {{ use({{module}}){{module.read()}} }};"
    );
    put("work.test.js", &meta);
    assert_eq!(hint(&f, "z.js").unwrap(), both);
    let parent_checked = parent.replace(
        "put(){}",
        "put(){if(this.x===Parent.prototype.x) return this.y;}",
    );
    put("z.js", &parent_checked);
    assert_eq!(hint(&f, "z.js").unwrap(), both);
    for wrong in [
        meta.replace("Base.Meta", "Base.prototype"),
        meta.replace("Base.Meta", "Base[unknown]"),
        meta.replace("module.notify();", "exports.notify();"),
        format!("{meta} module.exports=Other;"),
        format!("{scoped} module.load(other);"),
        format!("{scoped} exports.put=override;"),
    ] {
        put("work.test.js", &wrong);
        assert_eq!(hint(&f, "z.js"), None);
    }
    put("work.test.js", child);
    put("z.js", parent);
    let clean_base = parent.replace("install(Parent, 'tag');", "");
    let clean_child = child.replace("register(Child);", "");
    put("z.js", &clean_base);
    assert!(!hint(&f, "z.js").unwrap().contains("install"));
    put("work.test.js", &clean_child);
    assert_eq!(
        f.expand("run", None, Some(20)).unwrap()["callees"][0]["receiver_binding"],
        "javascript_commonjs_super"
    );
    put("z.js", &parent.replace("install(", "\nattach("));
    let changed = hint(&f, "z.js").unwrap();
    assert!(changed.contains("attach at z.js:5") && !changed.contains("register"));
    drop(f);
    let f = open();
    assert_eq!(hint(&f, "z.js").unwrap(), changed);
    put("patch.js", "const A=require('./z'); A.prototype.put=other;");
    assert_eq!(hint(&f, "z.js"), None);
    put("patch.js", "");
    assert_eq!(hint(&f, "z.js").unwrap(), changed);
    put("z.js", &clean_base);
    for bad in [
        "install(Child, unknown)",
        "install(Child.prototype)",
        "register(Child);register(Child)",
        "lib.install(Child)",
        "const alias=Child; install(alias)",
        "install(Child); Child.prototype.put=x",
        "if(flag)install(Child)",
    ] {
        put("work.test.js", &child.replace("register(Child)", bad));
        assert_eq!(hint(&f, "z.js"), None, "{bad}");
    }
    put("work.test.js", child);
    assert!(hint(&f, "z.js").is_some());
    put("z.js", "class Parent {\n put(){}\n} module.exports=Other;");
    assert!(hint(&f, "z.js").is_none());
    put("z.js", &clean_base);
    assert!(hint(&f, "z.js").is_some());
    fs::write(root.path().join("gap.js"), [255, 254, 253]).unwrap();
    assert!(hint(&f, "z.js").is_none());
}

// Direct construction has no opportunity for an intermediate variable
// to be rebound. The constructor and prototype still need separate proof.
#[test]
fn immediate_commonjs_target_is_bound_and_retracted_across_files() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let put = |p: &str, s: &str| fs::write(root.path().join(p), s).unwrap();
    let remove = |p: &str| fs::remove_file(root.path().join(p)).unwrap();
    let parent = "class Writer {\n constructor(v){ this.data=v; this.queued=null }\n send() {return this.data}\n}\nmodule.exports=Writer";
    let other = "module.exports=class Other {\n send(){}\n}";
    let caller =
        "const Alias=require('./target');\nfunction run(){'🚀';return new Alias(42).send()}";
    put("target.js", parent);
    put("other.js", other);
    put("work.js", caller);
    let check = |f: &CodeFacts, want: Option<&str>| {
        let page = f.expand("run", None, Some(20)).unwrap();
        let mut got = Vec::new();
        for e in page["callees"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["to"]["name"] == "send")
        {
            if e["evidence"]["confidence"] == "static" {
                assert_eq!(e["receiver_binding"], "javascript_commonjs_new", "{page}");
                let src = fs::read_to_string(root.path().join("work.js")).unwrap();
                let pre = src.lines().nth(1).unwrap().split_once(".send").unwrap().0;
                assert_eq!(
                    e["call_position"],
                    format!("2:{}", pre.encode_utf16().count() + 1)
                );
                got.push(e["to"]["id"].as_str().unwrap());
            } else {
                assert_ne!(e["receiver_binding"], "javascript_commonjs_new");
            }
        }
        assert_eq!(got, want.into_iter().collect::<Vec<_>>(), "{page}");
    };
    let f = open();
    let id = Some("method:target.js:send:3");
    check(&f, id);
    assert_eq!(
        f.path("run", "method:other.js:send:2", None).unwrap()["status"],
        "no_static_path"
    );
    put("target.js", &parent.replace(" send()", "\n send()"));
    check(&f, Some("method:target.js:send:4"));
    put("target.js", &parent.replace("this.data=v", "this.send=v"));
    check(&f, None);
    put("target.js", parent);
    check(&f, id);
    put("target", other);
    check(&f, None);
    remove("target");
    check(&f, id);
    put("target.ts", "export class Other {send(){}}");
    check(&f, None);
    remove("target.ts");
    put(
        "patch.js",
        "const Peer=require('./other');Peer.prototype.send=mock;",
    );
    check(&f, id);
    put(
        "patch.js",
        "const Peer=require('./target');const Also=Peer;Also.prototype.send=mock;",
    );
    check(&f, None);
    put(
        "patch.js",
        "const Peer=require('./target');Peer.prototype.other=mock;",
    );
    check(&f, id);
    for src in [
        "const X = require('./target'); Object.getPrototypeOf(new X()).send = changed;",
        "const X = require('./target'); Reflect.getPrototypeOf(new X()).send = changed;",
        "const X = require('./target'); X[key].send=changed;",
        "const X = require('./target'); replace(X);",
        "const X = require(`./target`); replace(X);",
        "const X = require('./target', {}); replace(X);",
        "const X = require('./target'); X.prototype.send=changed;",
        "const X = module.require('./target'); replace(X);",
        "const X = module['require']('./target'); replace(X);",
        "import Client from './target.js'; replace(Client);",
        "export { default as Client } from './target.js';",
        "import('./target.js').then(x=>replace(x.default));",
        "const X = require('./target'); Object.defineProperty(X.prototype, 'send', {value:5});",
        "const X = require('./target'); const alias=X;replace(alias);",
        "const X = require('./target'); replace(new X());",
        "const X = require('./target'); X.prototype['send']=other;",
        "const X = require('./target'); X['proto'+'type'].send=changed;",
        "const X = require('./target'); const proto = X.prototype;proto.send=changed;",
        "const X = require('./target'); Reflect.set(X.prototype, 'send', changed);",
        "const X = require('./target'); Object.defineProperty(X.prototype,'data',{set(x){this.send=changed}});",
        "const X = require('./target'); const alias = X; alias.prototype.send=changed;",
    ] {
        put("patch.js",src);
        check(&f,None);
    }
    put("forward.js", "module.exports = require('./target');");
    put(
        "patch.js",
        "const Imported=require('./forward');Object.assign(Imported.prototype,{send})",
    );
    check(&f, None);
    drop(f);
    let f = open();
    check(&f, None);
    remove("patch.js");
    // An exported alias still escapes to an unknown consumer.
    check(&f, None);
    remove("forward.js");
    check(&f, id);
    fs::write(root.path().join("gap.js"), [255, 254, 253]).unwrap();
    check(&f, None);
    remove("gap.js");
    check(&f, id);
    remove("target.js");
    check(&f, None);
    put("work.js", &caller.replace("./target", "./other.js"));
    check(&f, Some("method:other.js:send:2"));
    drop(f);
    check(&open(), Some("method:other.js:send:2"));
}

#[test]
fn immediate_commonjs_requires_a_plain_constructor_slot_and_exact_binding() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let base = "class Service { fire(){} } module.exports=Service;";
    let caller = "const Name=require('./service');function run(){return new Name().fire()}";
    fs::write(
        root.path().join("other.js"),
        "module.exports=class Other {fire(){}}",
    )
    .unwrap();
    let check = |b: &str, s: &str, want: bool| {
        fs::write(root.path().join("service.js"), b).unwrap();
        fs::write(root.path().join("client.js"), s).unwrap();
        let page = f.expand("run", None, Some(20)).unwrap();
        let calls = page["callees"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["to"]["name"] == "fire" && e["evidence"]["confidence"] == "static")
            .collect::<Vec<_>>();
        assert_eq!(calls.len(), usize::from(want), "{s} {b} {page}");
        if want {
            assert_eq!(calls[0]["receiver_binding"], "javascript_commonjs_new");
            assert_eq!(calls[0]["to"]["id"], "method:service.js:fire:1");
        }
    };
    check(base, caller, true);
    check(base,"const t=require.resolve(key),Name=require('./service');function run(){return new Name().fire()}",true);
    check(base,"const Other=require('./other'),Name=require('./service');function run(){return new\n Name().fire()}",true);
    check("module.exports=class Service {fire(){}}", caller, true);
    check(
        base,
        "function run() {const Name=require('./service');new Name().fire()}",
        true,
    );
    check(base,"function run() {if (a) {const Name=require('./service');new Name().fire()} } function skip(){const Name=require('./other');new Name().fire()}",true);
    for bad in [
        "constructor(){return makeDifferent()} fire(){}",
        "constructor(){install(this)} fire(){}",
        "constructor(v){this.fire=v} fire(){}",
        "constructor(v){this[key]=v} fire(){}",
        "constructor(v){Object.defineProperty(this,'fire',{value:v})} fire(){}",
        "constructor(v){this.next=v} set next(v){this.fire=v} fire(){}",
        "constructor(v=other()){this.next=v} fire(){}",
        "constructor(v){Object.setPrototypeOf(this,other)} fire(){}",
        "static fire(){}",
        "get fire(){return run}",
        "fire(){} fire(){}",
        "fire(){} [key](){}",
        "fire(){} fire=handler",
    ] {
        check(&base.replace("fire(){}", bad), caller, false);
    }
    for bad in [
        base.replace("Service {", "Service extends Other {"),
        format!("{base} register(Service);"),
        format!("{base} Service['prototype'].fire=mock;"),
        format!("{base} Object.defineProperty(Service.prototype,'fire',{{value:mock}});"),
        format!(
            "{base} Object.defineProperty(Service.prototype,'other',{{set(x){{this.fire=x}}}});"
        )
        .replace("fire(){}", "constructor(x){ this.other=x; } fire(){}"),
        format!("{base} Service.prototype.fire=mock"),
        format!("{base} module.exports=Another;"),
        format!("{base} Service=require('./other');"),
        format!("{base} exports.fire=other"),
        "module.exports=require('./other');".into(),
        "module.exports=()=>new Other();".into(),
        "class Service {fire(){}} module.exports={Service};".into(),
    ] {
        check(&bad, caller, false);
    }
    for bad in [
        caller.replace("const Name", "let Name"),
        caller.replace("run()", "run(Name)"),
        caller.replace("run()", "run({Name})"),
        caller.replace("return new", "const Name=require('./other'); return new"),
        caller.replace("return new", "Name=Other; return new"),
        caller.replace("'./service'", "path"),
        caller.replace("'./service'", "'service'"),
        caller.replace("return new", "const Alias = Name; return new"),
        caller.replace("new Name()", "new Name().value"),
        caller.replace("new Name()", "new Name.Service()"),
        caller.replace("new Name()", "(new Name())"),
        caller.replace("fire()", "fire?.()"),
        caller.replace(".fire()", "?.fire()"),
        format!("function require(x){{return Other}} {caller}"),
        format!("{caller} eval(program)"),
        format!("{caller} require.cache[x]=other"),
        format!("{caller} module.require = mock;"),
        format!("{caller} delete module.constructor._cache[x];"),
        format!("{caller} arguments[1]=other;"),
        format!("{caller} Object.getPrototypeOf(new (require('./service'))()).fire=other;"),
        format!("{caller} require.resolve=other"),
        format!("{caller} install(require.resolve)"),
        format!("{caller} require[method](key)"),
        format!("{caller} const x=require.resolve;"),
        format!("{caller} const test=require(dynamic);"),
        format!("{caller} patch(Name)"),
        format!("{caller} Name.prototype.fire=mock;"),
        "function run(){ {const Name=require('./service');} new Name().fire()}".into(),
        "function run(){new Name().fire(); const Name=require('./service')}".into(),
    ] {
        check(base, &bad, false);
    }
}

#[test]
fn commonjs_ancestor_stops_at_the_first_instance_slot_and_tracks_edits() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let put = |p: &str, s: &str| fs::write(root.path().join(p), s).unwrap();
    let remove = |p: &str| fs::remove_file(root.path().join(p)).unwrap();
    let base = "class Writer {\n save(){}\n}\nmodule.exports=Writer;";
    let mid =
        "const Alias=require('./base.js');\nclass Middle extends Alias { }\nmodule.exports=Middle;";
    let caller="const Alias=require('./mid');\nclass Child extends Alias {\n save(){} run(){ '🦀';return ()=>super.save() }\n}\nmodule.exports=Child;";
    put("base.js", base);
    put("mid.js", mid);
    put("work.js", caller);
    put("other.js", "module.exports=class Other {save(){}};");
    let inspect = |f: &CodeFacts, file: Option<&str>| {
        let v = f.expand("run", None, Some(32)).unwrap();
        let calls = v["callees"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["to"]["name"] == "save" && e["evidence"]["confidence"] == "static")
            .collect::<Vec<_>>();
        assert_eq!(calls.len(), usize::from(file.is_some()), "{v}");
        if let Some(path) = file {
            let c = calls[0];
            assert_eq!(c["to"]["evidence"]["file_path"], path, "{c}");
            let b = c["receiver_binding"].as_str().unwrap();
            if path == "mid.js" {
                assert_eq!(b, "javascript_commonjs_super");
            } else {
                assert!(
                    b.starts_with("javascript_commonjs_ancestor")
                        && b.contains("mid.js")
                        && b.contains(path)
                        && b.contains("Middle"),
                    "{b}"
                );
            }
            let col = " save(){} run(){ '🦀';return ()=>super."
                .encode_utf16()
                .count();
            assert_eq!(c["call_position"], format!("3:{col}"));
        }
    };
    let f = open();
    let want = Some("base.js");
    inspect(&f, want);
    put("mid.js", &mid.replace("const Alias", "let Alias"));
    inspect(&f, want);
    put("mid.js", mid);
    let run = |stmt: &str| mid.replace("{ }", &format!("{{ {stmt} }}"));
    put("mid.js", &run("save(){}"));
    inspect(&f, Some("mid.js"));
    assert_eq!(
        f.path("run", "method:base.js:save:2", None).unwrap()["status"],
        "no_static_path"
    );
    put("mid.js", &run("static save(){} get tag(){return 1}"));
    inspect(&f, want);
    for bad in [
        "get save(){return x}",
        "set save(x){}",
        "save(){} save(){}",
        "[key](){}",
        "save=other",
        "static {mutate(this)}",
    ] {
        put("mid.js", &run(bad));
        inspect(&f, None);
    }
    for bad in [
        format!("{mid} Object.defineProperty(Middle.prototype,'save',{{value:x}});"),
        format!("{mid} Middle.prototype.save=x;"),
        format!("{mid} const copy=Middle; copy.prototype.save=x;"),
        mid.replace("extends Alias", "extends fn(Alias)"),
        mid.replace("const Alias", "var Alias"),
        mid.replace("const Alias", "let Alias")
            .replace("class Middle", "Alias = other;class Middle"),
        mid.replace("./base.js", "./work"),
        mid.replace("./base.js", "./mid"),
        "module.exports=require('./base')".into(),
        "module.exports=class Middle {}".into(),
    ] {
        put("mid.js", &bad);
        inspect(&f, None);
    }
    put("mid.js", &mid.replace("./base.js", "./other"));
    inspect(&f, Some("other.js"));
    put("mid.js", mid);
    inspect(&f, want);
    for p in ["mid.ts", "mid", "base", "base.ts"] {
        put(p, "class Other{}");
        inspect(&f, None);
        remove(p);
        inspect(&f, want);
    }
    for file in ["base", "mid", "work"] {
        put(
            "write.js",
            &format!("const Patched=require('./{file}');Patched.prototype.save=other;"),
        );
        inspect(&f, None);
        remove("write.js");
        inspect(&f, want);
    }
    for stmt in [
        "Object.setPrototypeOf(M.prototype,other)",
        "Object.getPrototypeOf(M.prototype).save=other",
        "let alias=M.prototype;alias.save=other",
        "M.prototype[key]=other",
        "M['prototype'].save=other",
        "Object.assign(M.prototype,{save:other})",
        "Object.defineProperty(M.prototype,'save',{value:other})",
        "const Alias=M;Alias.prototype.save=other",
        "delete M.prototype.save",
        "Object.getPrototypeOf(new M()).save=other",
        "Reflect.getPrototypeOf(new M()).save=other",
        "Object.getPrototypeOf(M).prototype.save=other",
        "const get=Object.getPrototypeOf;get(new M()).save=other",
        "const proto=Object.getPrototypeOf(new M()); proto.save=other",
        "const X=choose(M);Object.getPrototypeOf(new X()).save=other",
        "function edit(){const proto=Object.getPrototypeOf(this);proto.save.apply(this,arguments);proto.save=other}",
        "function edit(){const proto=Object.getPrototypeOf(this);return proto.save.call(proto)}",
        "function edit(){const proto=Object.getPrototypeOf(this);return proto.save.apply(this,[proto])}",
        "function edit(){const proto=Object.getPrototypeOf(this);return proto.save.call(other)}",
        "function edit(){const proto=Object.getPrototypeOf(this);return proto.save.apply}",
        "function edit(){const proto=Object.getPrototypeOf(this);return ()=>proto.save=other}",
        "const v=new M();Reflect.getPrototypeOf(v).save=other",
        "Object['getPrototypeOf'](new M()).save=other",
        "Object.setPrototypeOf(new M(),other);M.prototype.save=other",
    ] {
        put("write.js", &format!("const M=require('./mid');{stmt};"));
        inspect(&f, None);
    }
    for expr in [
        "proto[slot].apply(this,args)",
        "proto[d.key].apply(this, args)",
        "proto.save.call(this)",
    ] {
        put("write.js",&format!("const M=require('./mid');function use(args){{const proto=Object.getPrototypeOf(this);return {expr};}}"));
        inspect(&f, want);
    }
    put("write.js","const M=require('./mid'); const U=require('./other'); Object.getPrototypeOf(new U()).save=other;");
    inspect(&f, want);
    put(
        "write.js",
        "const Patched=require('./other');Patched.prototype.save=other;",
    );
    inspect(&f, want);
    remove("write.js");
    put(
        "work.js",
        &caller.replace("super.save()", "new Alias().save()"),
    );
    inspect(&f, None);
    put("work.js", caller);
    remove("base.js");
    inspect(&f, None);
    put("base.js", base);
    inspect(&f, want);
    remove("mid.js");
    inspect(&f, None);
    drop(f);
    let f = open();
    inspect(&f, None);
    put("mid.js", mid);
    inspect(&f, want);
    fs::write(root.path().join("bad.js"), [255, 253]).unwrap();
    inspect(&f, None);
    remove("bad.js");
    inspect(&f, want);
    put("g.js", &mid.replace("Middle", "Grand"));
    put(
        "p.js",
        &mid.replace("Middle", "Parent").replace("./base.js", "./g"),
    );
    put("mid.js", &mid.replace("./base.js", "./p"));
    inspect(&f, want);
    put("more.js", &mid.replace("Middle", "More"));
    put(
        "g.js",
        &mid.replace("Middle", "Grand")
            .replace("./base.js", "./more"),
    );
    inspect(&f, None);
    put(
        "g.js",
        &mid.replace("Middle", "Grand").replace("./base.js", "./mid"),
    );
    inspect(&f, None);
}

#[test]
fn named_base_stops_at_the_local_slot_and_keeps_registration_conditional() {
    use codefacts::service::ImpactOptions;
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let put = |name: &str, source: &str| fs::write(root.path().join(name), source).unwrap();
    let parent="const Super=require('./external').Operation;\nclass Local extends Super {\n put(x) {return Object.assign({}, x)}\n}\nmodule.exports=Local;";
    let child="const Parent=require('./parent');\nclass Active extends Parent {\n run(){return super.put()}\n}\nregister(Active, Flags.ONE);\nmodule.exports=Active;";
    put(
        "external.js",
        "class Operation {put(){}} module.exports = {Operation};",
    );
    put("parent.js", parent);
    put("worker.test.js", child);
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let f = open();
    let check = |f: &CodeFacts, src: &str, caller: &str, want: bool| {
        put("parent.js", src);
        put("worker.test.js", caller);
        let page = f
            .impact(ImpactOptions {
                symbol: "put",
                file_path: Some("parent.js"),
                limit: Some(16),
                max_depth: Some(3),
            })
            .unwrap();
        if src.contains("put(x){return x} put(x)") {
            assert!(!want);
            assert_eq!(page["status"], "ambiguous", "{page}");
            assert_eq!(page["matches"].as_array().unwrap().len(), 2);
            assert!(page.get("affected").is_none() && page.get("tests").is_none());
            for key in ["direct_calls", "conditional_calls"] {
                assert!(
                    page[key]["sites"].as_array().is_none_or(Vec::is_empty),
                    "{page}"
                );
            }
            for m in page["matches"].as_array().unwrap() {
                assert_eq!(
                    f.path("run", m["id"].as_str().unwrap(), None).unwrap()["status"],
                    "no_static_path"
                );
            }
            return;
        }
        assert_eq!(page["affected"], serde_json::json!([]), "{page}");
        assert_eq!(page["tests"], serde_json::json!([]));
        assert_eq!(
            f.path("run", "method:parent.js:put:3", None).unwrap()["status"],
            "no_static_path"
        );
        let rows = page["review"]["sites"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|x| x["match_kind"] == "javascript_super_review")
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), usize::from(want), "{src} {caller} {page}");
        if let Some(site) = rows.first() {
            assert_eq!(site["evidence"]["confidence"], "conditional");
            assert_eq!(site["evidence"]["file_path"], "worker.test.js");
            assert_eq!(site["receiver_line"], 2);
            assert_eq!(site["call_position"], "3:20");
            let trail = site["receiver_binding"].as_str().unwrap();
            assert!(
                trail.contains("unresolved parent of Local at parent.js:1"),
                "{trail}"
            );
            if caller.contains("register(") {
                assert!(
                    trail.contains("Active passed to register at worker.test.js:5"),
                    "{trail}"
                )
            }
        }
        let external = f
            .impact(ImpactOptions {
                symbol: "put",
                file_path: Some("external.js"),
                limit: Some(20),
                max_depth: Some(2),
            })
            .unwrap();
        assert!(
            external["review"]["sites"]
                .as_array()
                .is_none_or(Vec::is_empty),
            "{external}"
        );
        assert_eq!(external["affected"], serde_json::json!([]), "{external}");
    };
    check(&f, parent, child, true);
    check(
        &f,
        parent,
        &child.replace("Flags.ONE", "[Flags.ONE,Flags.TWO]"),
        true,
    );
    check(
        &f,
        parent,
        &child.replace("register(Active, Flags.ONE);", ""),
        true,
    );
    for altered in [
        "Flags[other]",
        "[Flags.ONE,...more]",
        "Flags.get()",
        "Flags.prototype",
        "register",
        "{a:1}",
        "[Flags.F] || x",
    ] {
        check(&f, parent, &child.replace("Flags.ONE", altered), false);
    }
    for altered in [
        parent.replace("const Super", "let Super"),
        parent.replace(".Operation;", "[o];"),
        parent.replace("./external", "outside"),
        parent.replace("require('./external').Operation", "mixin(Other)"),
        parent.replace("class Local", "leak(Super);class Local"),
        parent.replace("put(x)", "get put()"),
        parent.replace("put(x)", "static put(x)"),
        parent.replace("module.exports", "Local.prototype.put=other;module.exports"),
        parent.replace(
            "module.exports",
            "register(Local);Local.prototype.put=other;module.exports",
        ),
        parent.replace("module.exports", "Super.prototype.put=other;module.exports"),
        parent.replace("module.exports", "const alt=Local;module.exports"),
        parent.replace("put(x)", "put(x){return x} put(x)"),
        parent.replace("extends Super", "extends other"),
    ] {
        check(&f, &altered, child, false)
    }
    put(
        "patch.js",
        "const P=require('./parent');P.prototype.put=other",
    );
    check(&f, parent, child, false);
    put("patch.js", "");
    check(&f, parent, child, true);
    drop(f);
    check(&open(), parent, child, true);
}

#[test]
fn commonjs_ancestor_keeps_registration_and_exposed_constructor_conditional() {
    use codefacts::service::ImpactOptions;
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let put = |p: &str, s: &str| fs::write(root.path().join(p), s).unwrap();
    let base = "class Data {\n resolve(){}\n}\nmodule.exports=Data;";
    let mid = "const D=require('./z');\nclass Cached extends D { }\nmodule.exports=Cached;";
    let child="const Parent=require('./middle');\nclass Child extends Parent {\n run(){super.resolve()}\n}\nmodule.exports=Child;";
    for i in 0..34 {
        put(
            &format!("a{i}.js"),
            &format!("module.exports=class Sibling{i} {{resolve(){{}}}}"),
        );
    }
    put("z.js", base);
    put("work.test.js", child);
    let evidence = |expect: Option<&str>| {
        let v = f
            .impact(ImpactOptions {
                symbol: "resolve",
                file_path: Some("z.js"),
                max_depth: Some(2),
                limit: Some(20),
            })
            .unwrap();
        assert_eq!(v["affected"], serde_json::json!([]), "{v}");
        assert_eq!(v["tests"], serde_json::json!([]));
        assert_eq!(
            f.path("run", "method:z.js:resolve:2", None).unwrap()["status"],
            "no_static_path"
        );
        let sites = v["review"]["sites"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| r["match_kind"] == "javascript_super_review")
            .collect::<Vec<_>>();
        assert_eq!(sites.len(), usize::from(expect.is_some()), "{v}");
        if let Some(marker) = expect {
            let row = sites[0];
            assert_eq!(row["evidence"]["confidence"], "conditional");
            assert_eq!(row["receiver_line"], 2);
            assert_eq!(row["call_position"], "3:13");
            let proof = row["receiver_binding"].as_str().unwrap();
            for label in [
                "extends Parent",
                "middle.js",
                "Cached",
                "extends D",
                "z.js",
                "Data",
                marker,
            ] {
                assert!(proof.contains(label), "{label} in {proof}");
            }
        }
    };
    let registered = format!("{mid}\nregister(Cached);");
    put("middle.js", &registered);
    evidence(Some("register at middle.js:4"));
    put("middle.js", &format!("\n{registered}"));
    evidence(Some("register at middle.js:5"));
    put("middle.js", mid);
    put("work.test.js", &format!("{child}\ninstall(Child);"));
    evidence(Some("install at work.test.js:6"));
    put("work.test.js", child);
    put("z.js", &format!("{base}\nattach(Data);"));
    evidence(Some("attach at z.js:5"));
    put("z.js", base);
    let exposed=mid.replace("{ }","{ constructor(){super();this.cfg.make(this.constructor[key] ?? this.constructor,this.constructor)} get cache(){return this.items} }");
    put("middle.js", &exposed);
    evidence(Some("this.constructor"));
    for bad in [
        "this.constructor.prototype.resolve=other",
        "Object.assign(this.constructor.prototype,{resolve:other})",
        "this.constructor=other",
        "this.constructor[x]=other",
    ] {
        put(
            "middle.js",
            &mid.replace("{ }", &format!("{{use(){{ {bad} }} }}")),
        );
        evidence(None);
    }
    put("middle.js", &registered);
    put(
        "write.js",
        "const C=require('./middle'); C.prototype.resolve=other;",
    );
    evidence(None);
    put("write.js", "");
    evidence(Some("register at middle.js:4"));
}
