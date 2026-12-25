//! A write into a fresh per-instance record is distinct from replacing
//! the receiver's methods. Other instances and keys still need evidence.
use codefacts::{lsp::LspMode, service::CodeFacts};
use std::fs;
use tempfile::tempdir;

const JS: &str = r#"class Writer {
  constructor(){ this.buffer = {}; }
  put() {}
  send(k, x, peer) {
    this.buffer[k] = x;
    Object.assign(this.buffer, x);
    peer.put();
    return this.put();
  }
}
module.exports = function(){ return new Writer() }"#;

const TS: &str = r#"export class Store {
  private buffer: Record<string, number>;
  constructor() { this.buffer = Object.create(null); }
  put() {}
  send(k: string, peer: Store) {
    this.buffer[k] = 1;
    peer.put();
    return this.put();
  }
}"#;

fn proven(f: &CodeFacts) -> Vec<String> {
    let v = f.expand("send", None, Some(30)).unwrap();
    assert_eq!(v["status"], "ok", "{v}");
    let rows = v["callees"].as_array().unwrap();
    assert!(rows.iter().any(|r| r["to"]["name"] == "put"), "{v}");
    rows.iter()
        .filter(|r| r["to"]["name"] == "put" && r["evidence"]["confidence"] == "static")
        .map(|r| {
            format!(
                "{}:{}:{}",
                r["to"]["id"].as_str().unwrap(),
                r["receiver_binding"].as_str().unwrap(),
                r["call_position"].as_str().unwrap()
            )
        })
        .collect()
}

#[test]
fn own_record_writes_preserve_only_direct_calls_on_this() {
    for (ext, src, id) in [
        ("js", JS, "method:mod.js:put:3:javascript_this:8:16"),
        ("ts", TS, "method:mod.ts:put:4:typescript_this:8:16"),
    ] {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let file = root.path().join(format!("mod.{ext}"));
        let open = || {
            CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap()
        };
        let f = open();
        fs::write(&file, src).unwrap();
        assert_eq!(proven(&f), [id], "{src}");
        for edit in [
            src.replace("this.buffer[k]", "this[k]"),
            src.replace("this.buffer = ", "if (skip) return; this.buffer = "),
            src.replace("this.buffer = ", "this.prime(); this.buffer = "),
            src.replace(
                "return this.put()",
                "return this.send.call(other, k) || this.put()",
            ),
            src.replace("return this.put()", "alias.put = other; return this.put()"),
            src.replace("this.buffer[k]", "peer.buffer[k]"),
            src.replace("this.buffer[k]", "this.getBuffer()[k]"),
            src.replace(
                "return this.put()",
                "this.buffer = other; return this.put()",
            ),
            src.replace("return this.put()", "this.put = other; return this.put()"),
            src.replace(
                "return this.put()",
                "Object.assign(this, other); return this.put()",
            ),
            src.replace(
                "return this.put()",
                "let a = this; a[k]=other; return this.put()",
            ),
            src.replace(
                "return this.put()",
                "other.buffer = this; return this.put()",
            ),
            src.replace(
                "return this.put()",
                "leak(super.valueOf()); return this.put()",
            ),
            src.replace("return this.put()", "replace(this); return this.put()"),
            src.replace("return this.put()", "delete this.buffer; return this.put()"),
            src.replace(
                "return this.put()",
                "Reflect.set(this, k, other); return this.put()",
            ),
            src.replace("return this.put()", "this.buffer = this; return this.put()"),
            src.replace(
                "constructor(){ this.buffer = {}; }",
                "constructor(){ if (ok) this.buffer = {}; }",
            )
            .replace(
                "constructor() { this.buffer = Object.create(null); }",
                "constructor() { if(ok) this.buffer = Object.create(null); }",
            ),
            src.replace("this.buffer = {};", "this.buffer = input;")
                .replace("Object.create(null)", "other()"),
            src.replace("  put() {}", "  get buffer(){return this} put() {}"),
            src.replace("  put() {}", "  [k] = cb; put() {}"),
            src.replace(
                "  put() {}",
                "  static { this.prototype.put = cb; } put() {}",
            ),
            src.replace("  put() {}", "  put() {} sync(){({x:this.buffer}=data)}"),
            src.replace("  put() {}", "  put() {} bind(){this['buffer']=other}"),
            src.replace("  put() {}", "  put() {} setup(){this.buffer[k]()}"),
            format!("{src}\nconst Object=fake;"),
            format!("{src}\nObject.create=fake;"),
            format!("{src}\nconst swap=Object.assign;"),
            format!("{src}\nObject.defineProperty(x,'put',other)"),
            format!(
                "{src}\nclass Child extends {} {{ put(){{}} }}",
                if ext == "ts" { "Store" } else { "Writer" }
            ),
        ] {
            assert_ne!(src, edit);
            fs::write(&file, &edit).unwrap();
            assert!(proven(&f).is_empty(), "{edit}");
        }
        fs::write(&file, src).unwrap();
        assert_eq!(proven(&open()), [id]);
    }
}

#[test]
fn a_consumer_can_replace_the_method_or_the_record_across_a_barrel() {
    for (ext, src, consumer, barrel) in [
        (
            "js",
            JS,
            "const create=require('./box');const x=create();",
            "module.exports=require('./mod')",
        ),
        (
            "ts",
            TS,
            "import {Store} from './box'; const x=new Store();",
            "export { Store } from './mod';",
        ),
    ] {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        fs::write(root.path().join(format!("mod.{ext}")), src).unwrap();
        fs::write(root.path().join(format!("box.{ext}")), barrel).unwrap();
        let other = root.path().join(format!("peer.{ext}"));
        let open = || {
            CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap()
        };
        let f = open();
        for edit in [
            "x.put=fn",
            "x['put']=fn",
            "x[key]=fn",
            "x.buffer=x",
            "x['buffer']=x",
            "Object.assign(x, changes)",
            "Object.defineProperty(x, 'put', d)",
            "const alias=x; alias.put=fn",
            "Reflect.set(x, k, fn)",
            "({key:x.put}=patch)",
            "delete x.put",
            "Object.setPrototypeOf(x, changed)",
            "({put:x.buffer}=fn)",
            "for(x.put of [other]){}",
            "x.send.call(other, key)",
            "x['__proto__']=other",
        ] {
            fs::write(&other, format!("{consumer} x.aux=fn")).unwrap();
            assert_eq!(proven(&f).len(), 1, "{ext} {edit}");
            fs::write(&other, format!("{consumer} {edit}")).unwrap();
            assert!(proven(&f).is_empty(), "{ext} {edit}");
            assert!(proven(&open()).is_empty(), "{ext} {edit}");
        }
        fs::remove_file(&other).unwrap();
        assert_eq!(proven(&open()).len(), 1);
    }
}

#[test]
fn a_call_before_initialization_or_nested_this_is_not_a_proof() {
    let r = tempdir().unwrap();
    let s = tempdir().unwrap();
    let f = CodeFacts::open_with_lsp(r.path(), s.path().join("d"), LspMode::Off).unwrap();
    for v in [
        JS.replace("this.buffer = {}", "this.buffer[a] = 1; this.buffer = {}"),
        JS.replace(
            "this.buffer = {}",
            "this.other = this.prime(); this.buffer = {}",
        ),
        JS.replace(
            "return this.put()",
            "const nested = function(){ this.buffer[k] = 1 }; return this.put()",
        ),
        JS.replace("this.buffer = {}", "return {buffer: {}}; this.buffer = {}"),
        JS.replace(
            "return this.put()",
            "return this.put.call(other) || this.put()",
        ),
    ] {
        fs::write(r.path().join("mod.js"), &v).unwrap();
        assert!(proven(&f).is_empty(), "{v}");
    }
}

#[test]
fn partial_and_reexported_consumers_revoke_and_restore_cached_proofs() {
    let r = tempdir().unwrap();
    let state = tempdir().unwrap();
    let open =
        || CodeFacts::open_with_lsp(r.path(), state.path().join("db"), LspMode::Off).unwrap();
    let f = open();
    fs::write(r.path().join("mod.ts"), TS).unwrap();
    let via = r.path().join("via.ts");
    let patch = r.path().join("patch.ts");
    fs::write(&via, "export { Store } from './now';").unwrap();
    fs::write(&patch, "import { Store } from './via'; new Store().put=fn;").unwrap();
    assert_eq!(proven(&f).len(), 1);
    fs::write(&via, "export { Store } from './mod';").unwrap();
    assert!(proven(&f).is_empty());
    fs::write(
        &patch,
        "import { Store } from './via'; const x=new Store(); x.put=",
    )
    .unwrap();
    assert!(proven(&f).is_empty());
    fs::write(&patch, "x".repeat(2 * 1024 * 1024 + 1)).unwrap();
    assert!(proven(&f).is_empty());
    assert!(proven(&open()).is_empty());
    fs::write(
        &patch,
        "import { Store } from './via'; const x=new Store(); x.other=fn",
    )
    .unwrap();
    assert_eq!(proven(&f).len(), 1);
    assert_eq!(proven(&open()).len(), 1);
}
