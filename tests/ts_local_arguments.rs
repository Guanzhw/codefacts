//! Runtime inputs to internal helpers can disambiguate even structurally
//! compatible annotations. A type annotation alone never confirms a call.
use codefacts::{lsp::LspMode, service::CodeFacts};
use serde_json::Value;
use std::fs;
use tempfile::tempdir;

const SOURCE: &str = r#"class Sink {
  readonly data: string[];
  constructor(){ this.data = []; }
  put(s:string) { this.data.push(s); }
  count() { return this.data.length; }
}
class Peer { put(s:string) {} count() {return 7;} }
export function run() {
  const out = new Sink();
  broadcast(out);
  return out.count();
}
function broadcast(x: Sink) {
  send("msg", x);
  x.put("msg");
}
function send(s: string, dst: Sink) {
  const maybe = new Peer();
  maybe.put(s);
  dst.put(s);
}
"#;

fn exact(f: &CodeFacts, name: &str, target: &str) -> Vec<Value> {
    let name = if name == "send" {
        "function:mod.ts:send:17"
    } else {
        name
    };
    let body = f.expand(name, None, Some(50)).unwrap();
    assert_eq!(body["status"], "ok", "{body}");
    body["callees"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["to"]["id"] == target && e["evidence"]["confidence"] == "static")
        .cloned()
        .collect()
}
const ID: &str = "method:mod.ts:put:4";
#[test]
fn local_calls_follow_constructor_inputs_through_unexported_helpers() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = root.path().join("mod.ts");
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    fs::write(&path, SOURCE).unwrap();
    fs::write(
        root.path().join("unrelated.ts"),
        "export class Sink { put(){} }",
    )
    .unwrap();
    let f = open();
    let confirm = |f: &CodeFacts| {
        for (src, at, param) in [("broadcast", "15:4", "13"), ("send", "20:6", "17")] {
            let rows = exact(f, src, ID);
            assert_eq!(rows.len(), 1, "{src}");
            let w = &rows[0];
            assert_eq!(w["evidence"]["file_path"], "mod.ts");
            assert_eq!(w["evidence"]["source_hash"].as_str().unwrap().len(), 64);
            assert_eq!(w["call_position"], at);
            assert_eq!(
                w["receiver_binding"],
                format!("typescript_local_argument [new@9, parameter@{param}]")
            );
            assert!(exact(f, src, "method:unrelated.ts:put:1").is_empty());
        }
        assert_eq!(exact(f, "run", "method:mod.ts:count:5").len(), 1);
    };
    confirm(&f);
    drop(f);
    let t = fs::metadata(&path).unwrap().modified().unwrap();
    let write = |s: &str| {
        fs::write(&path, s).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(t)
            .unwrap();
    };
    let changed = SOURCE.replace("new Sink()", "new Peer()");
    assert_eq!(SOURCE.len(), changed.len());
    write(&changed);
    let f = open();
    assert!(exact(&f, "send", ID).is_empty());
    assert!(exact(&f, "broadcast", ID).is_empty());
    write(SOURCE);
    confirm(&f);
}

#[test]
fn local_argument_requires_all_actual_inputs_and_closed_bindings() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = root.path().join("mod.ts");
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    for alt in [
        format!("{SOURCE}\nbroadcast(new Peer());"),
        format!("{SOURCE}\nsend('x', new Peer());"),
        format!("{SOURCE}\nsend('y');"),
        format!("{SOURCE}\nexport {{broadcast}};"),
        format!("{SOURCE}\nconst alias = send;"),
        format!("{SOURCE}\nconst S = Sink; S.prototype.put=replace;"),
        format!("{SOURCE}\nclass Derived extends Sink {{}}"),
        format!("{SOURCE}\nfunction call(broadcast:unknown) {{ broadcast(new Peer()) }}"),
        SOURCE.replace("function send(", "export function send("),
        SOURCE.replace("function broadcast(", "export function broadcast("),
        SOURCE.replace("send(\"msg\", x)", "send(...args, x)"),
        SOURCE.replace("send(\"msg\", x)", "send(\"msg\", other)"),
        SOURCE.replace("send(\"msg\", x)", "send(\"msg\", x as Sink)"),
        SOURCE.replace("broadcast(out)", "install(out); broadcast(out)"),
        SOURCE.replace("broadcast(out)", "out.put = other; broadcast(out)"),
        SOURCE.replace(
            "broadcast(out)",
            "Object.assign(out, mixin); broadcast(out)",
        ),
        SOURCE.replace("broadcast(out)", "out[key]=other; broadcast(out)"),
        SOURCE.replace("dst.put(s)", "dst=other;dst.put(s)"),
        SOURCE.replace("dst.put(s)", "const a=dst; a.put=other;dst.put(s)"),
        SOURCE.replace("dst.put(s)", "let {put:p}=dst;dst.put(s)"),
        SOURCE.replace("dst.put(s)", "arguments[1].put=other;dst.put(s)"),
        SOURCE.replace("dst.put(s)", "(()=>{const dst=new Peer(); dst.put(s);})()"),
        SOURCE.replace("dst.put(s)", "function hidden(dst:any){dst.put(s)}"),
        SOURCE.replace("dst.put(s)", "dst?.put(s)"),
        SOURCE.replace("dst.put(s)", "dst.put?.(s)"),
        SOURCE.replace("this.data = [];", "this.data = []; this.put=other;"),
        SOURCE.replace("this.data = [];", "this.data = []; return new Peer();"),
        SOURCE.replace("this.data = [];", "leak(this);"),
        SOURCE.replace("this.data = [];", "const a=this; a[key]=other;"),
        SOURCE.replace("this.data = [];", "this.data = []; this[key]=other;"),
        SOURCE.replace("this.data = [];", "this.data = []; this.data=this;"),
        SOURCE.replace("class Sink", "export class Sink"),
        SOURCE.replace("class Sink", "@replace class Sink"),
        SOURCE.replace("class Sink", "class Sink extends Base"),
        SOURCE.replace("  put(s", "  @replace put(s"),
        SOURCE.replace("  put(s", "  static put(s"),
        SOURCE.replace("new Sink()", "makeSink()"),
        SOURCE.replace("const out =", "let out ="),
        SOURCE.replace("dst: Sink", "dst: Sink | Peer"),
        SOURCE.replace("dst: Sink", "dst: Sink = new Peer()"),
        SOURCE.replace("dst.put(s);", "return eval('dst=new Peer()'),dst.put(s);"),
    ] {
        fs::write(&path, &alt).unwrap();
        assert!(exact(&f, "send", ID).is_empty(), "{alt}");
    }
}

#[test]
fn shadowed_class_meta_property_and_method_valued_fields_are_not_fresh_receivers() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = root.path().join("mod.ts");
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let mut unsafe_cases = Vec::new();
    for (key, alt) in [
        (
            "ts_class_shadow",
            SOURCE.replace(
                "dst.put(s);",
                "{class dst { static put(x:string) {} } dst.put(s);}",
            ),
        ),
        (
            "shadow_callee",
            SOURCE.replace("send(\"msg\", x);", "{ class send {} send(\"msg\", x); }"),
        ),
        (
            "implicit_receiver",
            SOURCE.replace("dst.put(s)", "dst.data=mutator; dst.data(); dst.put(s)"),
        ),
        (
            "field_callee",
            SOURCE.replace(
                "dst.put(s)",
                "dst.data=mutator; (dst.data as any)(); dst.put(s)",
            ),
        ),
        (
            "implicit_super_receiver",
            SOURCE.replace(
                "this.data = [];",
                "this.data = []; super.valueOf().put = replace;",
            ),
        ),
        (
            "escaped_super_receiver",
            SOURCE.replace(
                "this.data = [];",
                "this.data = []; install(super['valueOf']());",
            ),
        ),
        (
            "mutating_superclass",
            SOURCE.replace("this.data = [];", "this.data = []; install(new.target);"),
        ),
        (
            "value_of",
            SOURCE.replace("this.data.push(s);", "leak(this.valueOf());"),
        ),
        (
            "pass_constructor",
            SOURCE.replace(
                "this.data = [];",
                "this.data = []; leak(this.constructor());",
            ),
        ),
        (
            "inside_field",
            SOURCE.replace("this.data = [];", "this.data = callback; this.data();"),
        ),
        ("helper_escape", format!("{SOURCE}\nexport default send;")),
        (
            "wrong_index",
            SOURCE.replace("send(\"msg\", x)", "send(x, 'msg')"),
        ),
        (
            "self_cycle",
            SOURCE.replace("dst.put(s)", "send(s,dst);dst.put(s)"),
        ),
        (
            "shadow_seed",
            SOURCE.replace(
                "broadcast(out);",
                "{class out extends Peer {} broadcast(out);}",
            ),
        ),
        (
            "conditional_arg",
            SOURCE.replace("broadcast(out);", "broadcast(ok ? out : new Peer());"),
        ),
        (
            "write_via_alias",
            SOURCE.replace("dst.put(s)", "((v:Sink)=>v.put=other)(dst); dst.put(s)"),
        ),
        (
            "type_query",
            SOURCE.replace("dst.put(s)", "dst['put']=other; dst.put(s)"),
        ),
    ] {
        fs::write(&path, &alt).unwrap();
        if !exact(&f, "send", ID).is_empty() {
            unsafe_cases.push(key)
        }
    }
    assert!(unsafe_cases.is_empty(), "{unsafe_cases:?}");
}

#[test]
fn private_constructor_can_be_confined_to_a_block_even_with_unrelated_mutation() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = root.path().join("mod.ts");
    let src = r#"export class Printer {
  print(ok:boolean){
    if (ok) {
      const out=new Sink();
      for (const s of ["a","b"]) out.put(s);
      return out.count();
    }
  }
}
class Sink {
  data:string[] = [];
  total = 0;
  put(s:string) { this.data.push(s); this.total+=s.length; }
  count() {for (const x of this.data) log(x); return this.total;}
}
export function write(other:any,key:string){Object.defineProperty(other,key,{value:true})}
"#;
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let id = "method:mod.ts:put:13";
    fs::write(&path, src).unwrap();
    let rows = exact(&f, "print", id);
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0]["receiver_binding"],
        "typescript_local_constructor [new@4]"
    );
    assert_eq!(rows[0]["call_position"], "5:37");
    assert_eq!(exact(&f, "print", "method:mod.ts:count:14").len(), 1);
    for alt in [
        src.replace("data:string[] = []", "data:string[] = leak(this)"),
        src.replace("class Sink", "export class Sink"),
        src.replace("const out", "let out"),
        src.replace("out.put(s);", "{const out=other; out.put(s);}"),
        src.replace("out.put(s);", "{write(out,'put');out.put(s);}"),
        src.replace("out.put(s);", "{out.put=other;out.put(s);}"),
        src.replace("out.put(s);", "{(out as any).put(s);}"),
        src.replace("return out.count();", "return out;"),
        src.replace("this.total+=s.length", "this.total=fn; this.total()"),
        src.replace("this.total+=s.length", "this.put=other"),
        src.replace("out.put(s);", "{for (out.put of edits) {} out.put(s);}"),
        format!("{src}\nexport {{Sink as Alias}}"),
        format!("{src}\nclass Sub extends Sink {{}}"),
        format!("{src}\nconst p=Sink.prototype;p.put=replace"),
        format!("{src}\nexport function more(){{return new Sink()}}"),
    ] {
        fs::write(&path, &alt).unwrap();
        assert!(exact(&f, "print", id).is_empty(), "{alt}");
    }
}

#[test]
fn converging_calls_require_the_same_origin_at_every_input() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = root.path().join("mod.ts");
    let src = format!(
        "{SOURCE}\nfunction alt(ctx: Sink) {{ send('also',ctx); }}\nexport const other = Peer;\n"
    )
    .replace("broadcast(out);", "alt(out); broadcast(out);");
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    fs::write(&path, &src).unwrap();
    assert_eq!(exact(&f, "send", ID).len(), 1);
    let t = fs::metadata(&path).unwrap().modified().unwrap();
    let other = src.replace("alt(out);", "alt(bad);");
    assert_eq!(src.len(), other.len());
    for (s, count) in [(&other, 0), (&src, 1)] {
        fs::write(&path, s).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(t)
            .unwrap();
        assert_eq!(exact(&f, "send", ID).len(), count);
    }
    // A second input in any position, aliases and implicit capture invalidate the proof.
    for bad in [
        src.replace("alt(out);", "alt(new Peer());"),
        src.replace(
            "send('also',ctx);",
            "send('also',ctx);send('extra',new Peer());",
        ),
        src.replace("send('also',ctx);", "send('also',ctx); let a=ctx;"),
        src.replace("send('also',ctx);", "({ctx}=unknown);send('also',ctx);"),
        src.replace("send('also',ctx);", "[ctx]=unknown;send('also',ctx);"),
        src.replace(
            "send('also',ctx);",
            "try {} catch (ctx) { send('also',ctx); }",
        ),
        src.replace(
            "send('also',ctx);",
            "for (let ctx of src) send('also',ctx);",
        ),
        src.replace("send('also',ctx);", "{ enum ctx {A}; send('also', ctx); }"),
        src.replace(
            "send('also',ctx);",
            "{ const {ctx}=obj; send('also',ctx); }",
        ),
        src.replace(
            "send('also',ctx);",
            "function cl(ctx:Peer) {send('also',ctx);}",
        ),
        src.replace("alt(out);", "{ const alt=replace; alt(out); }"),
        src.replace("alt(out);", "{ const {alt}=plugins; alt(out); }"),
        src.replace("alt(out);", "alt(out); aux=alt;"),
        src.replace("constructor()", "constructor(public put:any)"),
        src.replace("function alt(ctx:", "function alt(this: Other, ctx:"),
        src.replace("send('also',ctx);", "send('also',ctx);delete ctx.put;"),
        src.replace("send('also',ctx);", "send('also',ctx);ctx.put ||= replace;"),
        src.replace("send('also',ctx);", "send('also',ctx);const r=ctx.put;"),
        src.replace("send('also',ctx);", "send('also',ctx);ctx.data.bind(ctx);"),
        src.replace(
            "this.data = [];",
            "this.data = []; (this as any).put=other;",
        ),
    ] {
        fs::write(&path, &bad).unwrap();
        assert!(exact(&f, "send", ID).is_empty(), "{bad}");
    }
}

#[test]
fn implicit_super_can_publish_or_replace_a_receiver_even_without_extends() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = root.path().join("mod.ts");
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let src = r#"class Sink {
  constructor() {}
  put() {}
  act() {this.put();}
}
export function run(){const out = new Sink(); out.put();}
class Independent { print() {} clean(){ this.print(); } }
"#;
    let id = "method:mod.ts:put:3";
    fs::write(&path, src).unwrap();
    assert_eq!(exact(&f, "run", id).len(), 1);
    assert_eq!(exact(&f, "act", id).len(), 1);
    let mut misbound = Vec::new();
    for (k, changed) in [
        (
            "valueOf",
            src.replace("constructor() {}", "constructor() {leak(this.valueOf());}"),
        ),
        (
            "computed",
            src.replace(
                "constructor() {}",
                "constructor() {leak(super['valueOf']());}",
            ),
        ),
        (
            "constructor",
            src.replace("constructor() {}", "constructor() {leak(super.valueOf());}"),
        ),
        (
            "method",
            src.replace("this.put();", "leak(super.valueOf()); this.put();"),
        ),
        (
            "field",
            src.replace("constructor() {}", "value = leak(super.valueOf());"),
        ),
    ] {
        fs::write(&path, &changed).unwrap();
        // The existing whole-file dynamic-index guard still applies.
        if k != "computed" {
            assert_eq!(exact(&f, "clean", "method:mod.ts:print:7").len(), 1, "{k}");
        }
        for caller in ["act", "run"] {
            if caller == "run" && k == "method" {
                continue;
            }
            if !exact(&f, caller, id).is_empty() {
                misbound.push((k, caller));
            }
        }
    }
    assert!(misbound.is_empty(), "{misbound:?}");
}
