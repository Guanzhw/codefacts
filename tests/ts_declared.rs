use codefacts::{
    lsp::LspMode,
    service::{CodeFacts, ImpactOptions},
};
use serde_json::Value;
use std::fs;
use tempfile::tempdir;

fn sites(f: &CodeFacts, name: &str, file: &str) -> Vec<Value> {
    let report = f
        .impact(ImpactOptions {
            symbol: name,
            file_path: Some(file),
            max_depth: Some(3),
            limit: Some(50),
        })
        .unwrap();
    assert_eq!(report["status"], "ok", "{report}");
    assert_eq!(report["tests"], serde_json::json!([]));
    // Importing the class can legitimately add a file witness. A field
    // annotation never supplies a call edge or an affected caller.
    assert!(
        report["affected"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["witness"]["kind"] == "imports" && v["symbol"]["kind"] == "file"),
        "{report}"
    );
    report["review"]["sites"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

#[test]
fn declared_field_is_an_anchored_conditional_lead_only() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = root.path().join("use.ts");
    let source = r#"import type { Sink as Out } from "./sink";
export class Caller {
    private output: Out;
    constructor(cfg: any) {
        this.output = cfg.output;
        this.output.options = cfg; if(this.output.options.rules.enabled()) console.log(1);
        this.output.owner = this;
    }
    run() {
        this.output.put();
        [1].forEach(()=>this.output.put());
        function other(this:any){this.output.put()}
    }
    static wrong() {this.output.put()}
}"#;
    let decl = "export class Sink { put(){} }";
    for name in ["sink.ts", "peer.ts"] {
        fs::write(root.path().join(name), decl).unwrap();
    }
    fs::write(&path, source).unwrap();
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let f = open();
    let check = |f: &CodeFacts, src: &str, dest: &str| {
        let rows = sites(f, "put", dest);
        assert_eq!(rows.len(), 2, "{rows:?}");
        for (l, r) in [10, 11].into_iter().zip(rows.iter()) {
            assert_eq!(r["match_kind"], "typescript_declared_field");
            assert_eq!(r["receiver_line"], 3);
            assert_eq!(r["field_evidence"]["file_path"], "use.ts");
            assert_eq!(r["field_evidence"]["start_line"], 3);
            assert_eq!(
                r["field_evidence"]["source_hash"],
                r["evidence"]["source_hash"]
            );
            assert_eq!(r["evidence"]["confidence"], "conditional");
            assert_eq!(r["evidence"]["start_line"], l);
            assert_eq!(
                r["call_position"],
                format!(
                    "{l}:{}",
                    src.lines().nth(l - 1).unwrap().find("put(").unwrap()
                )
            );
            assert_eq!(r["assignment_line"], 5);
            assert!(r["receiver_binding"]
                .as_str()
                .unwrap()
                .contains("this.output"));
            assert!(r["receiver_binding"].as_str().unwrap().contains(dest));
        }
    };
    check(&f, source, "sink.ts");
    assert!(sites(&f, "put", "peer.ts").is_empty());
    let stamp = path.metadata().unwrap().modified().unwrap();
    let second = source.replace("./sink", "./peer");
    fs::write(&path, &second).unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    check(&f, &second, "peer.ts");
    assert!(sites(&f, "put", "sink.ts").is_empty());
    fs::write(&path, source).unwrap();
    check(&f, source, "sink.ts");
    drop(f);
    for bad in [
        source.replace("this.output = cfg.output;", ""),
        source.replace(
            "this.output = cfg.output;",
            "if (ok) this.output = cfg.output;",
        ),
        source.replace("run() {", "run() { this.output=patch;"),
        source.replace("run() {", "run() { this.output[k]=patch;"),
        source.replace("run() {", "run() { this[k]=patch;"),
        source.replace("run() {", "run() { this.output.put=patch;"),
        source.replace("run() {", "run() { this.output.options.put=patch;"),
        source.replace("this.output.options = cfg;", "this.output.put = cfg;"),
        source.replace("this.output.options = cfg;", "this.output = cfg;"),
        source.replace("run() {", "run() { this.output['put']=patch;"),
        source.replace("run() {", "run() { (this.output as any).put=patch;"),
        source.replace("run() {", "run() { const that=this; that.output.put=patch;"),
        source.replace("run() {", "run() { delete this.output.put;"),
        source.replace("run() {", "run() { Object.assign(this.output,{put:fn});"),
        source.replace("run() {", "run() { const ref=this.output; ref.put=fn;"),
        source.replace(
            "run() {",
            "run() { Object.defineProperty(this,'output',{value:{}});",
        ),
        source.replace("run() {", "get output(){return replacement} run() {"),
        source.replace("run() {", "run() { Object.setPrototypeOf(this.output,y);"),
        source.replace("Caller {", "Caller extends Parent {"),
        source.replace("Caller {", "Caller<Out> {"),
        source.replace("private output: Out;", "private output: Out | Other;"),
        source.replace("private output: Out;", "@replace private output: Out;"),
        source.replace("private output: Out;", "private output: Out = other;"),
        source.replace("cfg: any", "private output: Out, cfg: any"),
        source.replace("this.output.put()", "this.output?.put()"),
        source.replace("this.output.put()", "this.output.put?.()"),
        source.replace("run() {", "run(this:Other) {"),
        format!("{source}\nimport type {{Other as Out}} from './peer';"),
    ] {
        fs::write(&path, &bad).unwrap();
        let rows = sites(&open(), "put", "sink.ts");
        assert!(rows.is_empty(), "{bad}: {rows:?}");
    }
    fs::write(&path, source).unwrap();
    let f = open();
    check(&f, source, "sink.ts");
    fs::write(
        root.path().join("sink.ts"),
        "export class Other { put(){} }",
    )
    .unwrap();
    assert!(sites(&f, "put", "sink.ts").is_empty());
    fs::write(root.path().join("sink.ts"), decl).unwrap();
    check(&f, source, "sink.ts");
    let mutator = root.path().join("mutate.ts");
    fs::write(
        &mutator,
        "import {Sink} from './sink'; Sink.prototype.put = x;",
    )
    .unwrap();
    assert!(sites(&f, "put", "sink.ts").is_empty());
    fs::write(
        &mutator,
        "import {Sink} from './sink'; Sink.prototype.other = x;",
    )
    .unwrap();
    check(&f, source, "sink.ts");
    fs::write(&mutator, [0xff]).unwrap();
    assert!(sites(&f, "put", "sink.ts").is_empty());
    fs::remove_file(&mutator).unwrap();
    check(&f, source, "sink.ts");
    fs::write(root.path().join("sink.tsx"), decl).unwrap();
    assert!(sites(&f, "put", "sink.ts").is_empty());
}
