use codefacts::lsp::LspMode;
use codefacts::service::CodeFacts;
use codefacts::ExploreOptions;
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

fn view(f: &CodeFacts, q: &str, budget: usize, prefix: Option<&str>) -> String {
    let s = f
        .explore(ExploreOptions {
            query: Some(q),
            max_bytes: Some(budget),
            path_prefix: prefix,
            ..Default::default()
        })
        .unwrap();
    assert!(s.len() <= budget);
    s
}

#[test]
fn locate_an_entry_among_uses_without_inferring_a_connection() {
    let (root, _state, f) = open();
    let content="// 東京\nexport const init = {\n  // Delay before disconnect\n  sessionIdleMinutes: 15,\n  anotherKey: true,\n};\nexport function keepAlive(settings: any){ return settings.sessionIdleMinutes; }\n";
    let p = root.path().join("app.ts");
    fs::write(&p, content).unwrap();
    fs::write(
        root.path().join("config.ts"),
        "export default {\n  sessionIdleMinutes: 99\n};\n",
    )
    .unwrap();
    for q in ["sessionIdleMinutes", "session idle minutes"] {
        for max in [2000, 4096, 24000, 32000] {
            let out = view(&f, q, max, None);
            assert!(
                out.contains("4:   sessionIdleMinutes: 15,")
                    && out.contains("2:   sessionIdleMinutes: 99"),
                "{out}"
            );
            assert!(
                out.contains("3:   // Delay before disconnect")
                    && out.contains("return settings.sessionIdleMinutes"),
                "{out}"
            );
            assert!(!out.contains("direct static callee"), "{out}");
            let local = view(&f, q, max, Some("app.ts"));
            assert!(
                !local.contains("sessionIdleMinutes: 99")
                    && local.contains("sessionIdleMinutes: 15"),
                "{local}"
            );
        }
    }
    fs::write(&p, content.replace("15,", "17,")).unwrap();
    let out = view(&f, "sessionIdleMinutes", 2000, Some("app.ts"));
    assert!(
        out.contains("sessionIdleMinutes: 17") && !out.contains("sessionIdleMinutes: 15"),
        "{out}"
    );
    fs::remove_file(&p).unwrap();
    let out = view(&f, "sessionIdleMinutes", 24000, None);
    assert!(
        !out.contains("sessionIdleMinutes: 17") && out.contains("sessionIdleMinutes: 99"),
        "{out}"
    );
}

#[test]
fn object_entries_in_factories_exports_and_fields_keep_their_source() {
    let (root, _state, f) = open();
    for (file,src,line) in [
    ("worker.ts", "class Runner {\r\n readonly maxRetries: number = 12;\r\n go(){return this.maxRetries;}\r\n}", " readonly maxRetries: number = 12;"),
    ("client.js","class Worker {\n maxRetries = 14;\n go(){return this.maxRetries;}\n}"," maxRetries = 14;"),
    ("app.cjs","module.exports = {\n maxRetries: 13,\n go(){return this.maxRetries;}\n}"," maxRetries: 13,"),
    ("config.mjs","defineConfig({\n 'maxRetries': 15,\n go(){return this.maxRetries;}\n})"," 'maxRetries': 15,"),
    ("captions.ts","export default {\n \"maxRetries\": '尝试次数',\n go(){return this.maxRetries;}\n}"," \"maxRetries\": '尝试次数',"),
 ]{
    fs::write(root.path().join(file),src).unwrap();
    let out=view(&f,"max retries",2000,Some(file));
    assert!(out.contains(&format!("2: {line}\n")),"{file} {out}");
 }
}

#[test]
fn spurious_property_shapes_cannot_be_called_initializers() {
    let (root, _state, f) = open();
    fs::write(root.path().join("client.ts"),"// maxDelay: 11\nconst note='maxDelay: 12';\ninterface Client { maxDelay: number }\nfunction read({maxDelay: variable}: Client) {return variable}\nconst x = { [maxDelay]: 1, maxDelaySeconds: 3 };").unwrap();
    for text in [
        "maxDelay",
        "max delay",
        "where is maxDelay declared?",
        "max Delay now",
    ] {
        let out = view(&f, text, 24000, None);
        assert!(!out.contains("property initializer"), "{out}");
    }
}

#[test]
fn initializer_cards_do_not_replace_call_graph_seeds() {
    let (root, _state, f) = open();
    let source="function targetFunction(){ return 4; }\nexport function tunedDelay(){return targetFunction();}\nconst presets = [\n  { tunedDelay: 50 },\n  { tunedDelay: 15 },\n  { tunedDelay: 30 },\n  { tunedDelay:\n      25 },\n  { tunedDelay: 18 },\n];\n";
    fs::write(root.path().join("layout.ts"), source).unwrap();
    let out = view(&f, "tunedDelay", 24000, None);
    assert!(
        out.contains("property initializer (lexical)") && out.contains("9:   { tunedDelay: 18 }"),
        "{out}"
    );
    assert!(
        out.contains("8:       25 }") && out.contains("direct static callee at layout.ts:2"),
        "{out}"
    );
}

#[test]
fn repeated_keys_keep_whole_lines_and_previews_bounded() {
    let (root, _state, api) = open();
    let mut input = String::from("export const samples = [\n");
    for n in 0..40 {
        input.push_str(&format!("  {{ rampTime: {n} }},\n  {{ ramp: false }},\n"));
    }
    input.push_str("];\nexport function demo(opts){return opts.rampTime;}\n");
    fs::write(root.path().join("samples.js"), input).unwrap();
    for name in ["rampTime", "ramp time"] {
        let out = view(&api, name, 24000, None);
        assert!(
            out.contains("80:   { rampTime: 39 },") && out.contains("return opts.rampTime;"),
            "{out}"
        );
        assert!(
            out.contains("property initializer (lexical)") && out.contains("[preview]"),
            "{out}"
        );
        for n in 0..40 {
            assert!(
                out.contains(&format!("{}:   {{ rampTime: {n} }},\n", n * 2 + 2)),
                "{n} {out}"
            );
        }
        let tiny = view(&api, name, 2000, None);
        assert!(
            tiny.contains("rampTime: 0") && tiny.contains("narrow"),
            "{tiny}"
        );
    }
}

#[test]
fn value_examples_do_not_treat_calls_writes_or_strings_as_reads() {
    let (root, _state, api) = open();
    let s="export const sample={retryCount: 5};\nfunction example(m){\n  m.retryCount = 6;\n  m.retryCount++;\n  delete m.retryCount;\n  m.retryCount();\n  ({ retryCount: m.retryCount } = sample);\n  // return m.retryCount;\n  const stub = 'return m.retryCount';\n  return unrelated.retryCount || m?.retryCount;\n}\n";
    fs::write(root.path().join("demo.js"), s).unwrap();
    for term in ["retryCount", "retry count"] {
        let out = view(&api, term, 24000, None);
        let heading = "same spelling, receiver unverified";
        let (_, part) = out.split_once(heading).unwrap_or_else(|| panic!("{out}"));
        let body = part.split("\n## ").next().unwrap();
        assert!(
            body.contains("10:   return unrelated.retryCount || m?.retryCount;"),
            "{out}"
        );
        assert_eq!(
            body.lines()
                .filter(|s| s.starts_with(|c: char| c.is_ascii_digit()))
                .count(),
            1,
            "{out}"
        );
    }
    fs::write(
        root.path().join("demo.js"),
        "export function run(m){return m.retryCount;}",
    )
    .unwrap();
    assert!(!view(&api, "retry count", 24000, None).contains("same spelling, receiver unverified"));
}
