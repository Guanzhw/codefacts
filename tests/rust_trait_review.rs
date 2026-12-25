use codefacts::{
    lsp::LspMode,
    service::{CodeFacts, ImpactOptions},
};
use serde_json::Value;
use std::fs;
use tempfile::{tempdir, TempDir};

const BASE: &str = r#"
trait Operate: Sized {
    fn wrap(self) -> Adapter<Self> { Adapter(self) }
    fn ping(&mut self);
}
struct Item;
impl Item { fn create() -> Self { Self } }
impl Operate for Item { fn ping(&mut self) {} }
"#;
const ADAPTER: &str =
    "struct Adapter<T>(T);\nimpl<T> Operate for Adapter<T> { fn ping(&mut self) {} }\n";

struct Repo {
    root: TempDir,
    state: TempDir,
}
impl Repo {
    fn new(caller: &str) -> Self {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        fs::write(root.path().join("base.rs"), BASE).unwrap();
        fs::write(root.path().join("adapter.rs"), ADAPTER).unwrap();
        fs::write(root.path().join("caller.rs"), caller).unwrap();
        Self { root, state }
    }
    fn open(&self) -> CodeFacts {
        CodeFacts::open_with_lsp(
            self.root.path(),
            self.state.path().join("state.db"),
            LspMode::Off,
        )
        .unwrap()
    }
    fn change(&self, text: &str) {
        fs::write(self.root.path().join("base.rs"), text).unwrap();
    }
}

fn impact(f: &CodeFacts, path: &str, limit: usize) -> Value {
    let j = f
        .impact(ImpactOptions {
            symbol: "ping",
            file_path: Some(path),
            max_depth: Some(1),
            limit: Some(limit),
        })
        .unwrap();
    assert_eq!(j["status"], "ok", "{j}");
    assert_eq!(j["affected"], serde_json::json!([]));
    assert_eq!(j["tests"], serde_json::json!([]));
    j
}
fn rows(j: &Value) -> &[Value] {
    j["review"]["sites"].as_array().map_or(&[], Vec::as_slice)
}

#[test]
fn rust_conditional_sites_preserve_token_positions_and_do_not_expand() {
    let repo = Repo::new(
        r#"#[test]
fn check() {
    let mut a=Item::create();
    let _="🌳"; a.ping(); a.ping();
    let b=Item::create();
    b.wrap().ping();
    let c=Item::create();
    let mut d=c.wrap();
    d.ping();
}"#,
    );
    let f = repo.open();
    let j = impact(&f, "base.rs", 20);
    let r = rows(&j);
    assert_eq!(r.len(), 2, "{j}");
    for (i, e) in r.iter().enumerate() {
        assert_eq!(e["evidence"]["confidence"], "conditional");
        assert_eq!(e["test_associated"], true);
        assert_eq!(e["receiver_line"], 3);
        let col = "    let _=\"🌳\"; a.".encode_utf16().count() + 10 * i;
        assert_eq!(e["call_position"], format!("4:{col}"));
    }
    let j = impact(&f, "adapter.rs", 20);
    assert_eq!(rows(&j).len(), 2, "{j}");
    for (site, line) in rows(&j).iter().zip([6, 8]) {
        assert_eq!(site["receiver_line"], line);
        assert!(site["receiver_binding"]
            .as_str()
            .unwrap()
            .contains("Item::create via Operate::wrap -> Adapter @ base.rs:3"));
    }
}

#[test]
fn rust_skip_shadow_assign_unknown_and_competing_adapter() {
    let repo = Repo::new(
        r#"
fn shadow() { let x=Item::create(); let mut x=other(); x.ping(); }
fn replace() { let mut x=Item::create(); x=other(); x.ping(); }
fn typed() { let mut x: Other=Item::create(); x.ping(); }
fn unknown(x: Other) { x.wrap().ping(); }
fn fake() { other().wrap().ping(); }
fn other_item() { let x=Foreign::create(); x.wrap().ping(); }
fn alias() { let mut x=Item::create(); x.ping(); type Item=Other; }
fn hidden() { let mut x=Item::create(); { let mut x=other(); x.ping(); } }
fn generated() { let mut x=Item::create(); shadow!(); x.ping(); }
fn generic<Item>() { let mut x=Item::create(); x.ping(); }
"#,
    );
    let f = repo.open();
    for path in ["base.rs", "adapter.rs"] {
        let j = impact(&f, path, 20);
        assert!(rows(&j).is_empty(), "{j}");
    }
    repo.change(&format!(
        "{BASE}\nimpl Item {{ fn wrap(self)->Other {{ Other }} }}"
    ));
    fs::write(
        repo.root.path().join("caller.rs"),
        "fn check(){ let x=Item::create(); x.wrap().ping(); }",
    )
    .unwrap();
    assert!(rows(&impact(&f, "adapter.rs", 20)).is_empty());
}

#[test]
fn rust_review_checks_fresh_declarations_and_reopen() {
    let repo = Repo::new("fn check(){ let mut x=Item::create(); x.ping(); }");
    let f = repo.open();
    assert_eq!(rows(&impact(&f, "base.rs", 20)).len(), 1);
    for changed in [
        BASE.replace("-> Self", "-> Else"),
        format!("{BASE}\nstruct Item;"),
        format!("{BASE}\nimpl Other for Item {{ fn create()->Unknown {{todo!()}} }}"),
        BASE.replace("fn create", "fn remove"),
    ] {
        repo.change(&changed);
        assert!(rows(&impact(&f, "base.rs", 20)).is_empty(), "{changed}");
        repo.change(BASE);
        assert_eq!(rows(&impact(&f, "base.rs", 20)).len(), 1);
    }
    drop(f);
    repo.change(&BASE.replace("-> Self", "-> Else"));
    assert!(rows(&impact(&repo.open(), "base.rs", 20)).is_empty());
}

#[test]
fn rust_review_limits_results_and_never_selects_an_overload() {
    let repo = Repo::new(&format!(
        "fn check(){{ let mut x=Item::create(); {} }}",
        "x.ping();\n".repeat(10)
    ));
    repo.change(&format!(
        "{BASE}\nimpl Other for Item {{ fn create()->Item {{Item}} }}"
    ));
    let f = repo.open();
    for limit in [1, 20, 3, 20] {
        let j = impact(&f, "base.rs", limit);
        assert_eq!(rows(&j).len(), limit.min(8), "{j}");
        assert_eq!(j["review"]["truncated"], true);
        let proof = rows(&j)[0]["receiver_binding"].as_str().unwrap();
        assert!(proof.contains(" or base.rs:"), "{proof}");
    }
}

#[test]
fn rust_skip_clipped_body_and_duplicate_impl() {
    let repo = Repo::new(&format!(
        "fn check(){{ let mut x=Item::create(); x.ping(); /*{}*/ }}",
        "x".repeat(3000)
    ));
    let f = repo.open();
    assert!(rows(&impact(&f, "base.rs", 20)).is_empty());
    fs::write(
        repo.root.path().join("caller.rs"),
        "fn check(){ let mut x=Item::create(); x.ping(); }",
    )
    .unwrap();
    fs::write(
        repo.root.path().join("other.rs"),
        "impl Other for Item { fn ping(&mut self){} }",
    )
    .unwrap();
    assert!(rows(&impact(&f, "base.rs", 20)).is_empty());
}

#[test]
fn rust_hints_follow_same_mtime_moves_other_writers_and_independent_roots() {
    const CODE: &str = "fn check(){ let mut x=Item::create(); x.ping(); }";
    let repo = Repo::new(CODE);
    let other = Repo::new(&CODE.replace("Item", "Else"));
    let f = repo.open();
    let g = other.open();
    let first = impact(&f, "base.rs", 1);
    assert_eq!(rows(&first).len(), 1);
    assert!(rows(&impact(&g, "base.rs", 1)).is_empty());
    let p = repo.root.path().join("caller.rs");
    let m = fs::metadata(&p).unwrap().modified().unwrap();
    fs::write(&p, CODE.replace("Item", "Else")).unwrap();
    fs::File::options()
        .write(true)
        .open(&p)
        .unwrap()
        .set_modified(m)
        .unwrap();
    assert_eq!(fs::metadata(&p).unwrap().modified().unwrap(), m);
    assert!(rows(&impact(&f, "base.rs", 1)).is_empty());
    fs::write(&p, CODE).unwrap();
    let second = repo.open();
    second.refresh().unwrap();
    assert_eq!(rows(&impact(&f, "base.rs", 1)).len(), 1);
    let q = repo.root.path().join("moved.rs");
    fs::rename(&p, &q).unwrap();
    let j = impact(&f, "base.rs", 1);
    assert_eq!(rows(&j)[0]["evidence"]["file_path"], "moved.rs");
    fs::remove_file(&q).unwrap();
    assert!(rows(&impact(&f, "base.rs", 1)).is_empty());
    fs::write(&p, CODE).unwrap();
    assert_eq!(rows(&impact(&f, "base.rs", 1)).len(), 1);
}

#[test]
fn repeated_types_require_matching_outer_module_and_unique_local_factory() {
    let call = "\nfn check() { let mut x=Item::create(); x.ping(); }\n";
    let repo = Repo::new("");
    let other = repo.root.path().join("other.rs");
    let original = format!("{BASE}{call}");
    repo.change(&original);
    fs::write(&other, &original).unwrap();
    let f = repo.open();
    for path in ["base.rs", "other.rs"] {
        let j = impact(&f, path, 20);
        assert_eq!(rows(&j).len(), 1, "{j}");
        assert_eq!(rows(&j)[0]["evidence"]["file_path"], path);
        assert_eq!(
            rows(&j)[0]["receiver_binding"],
            format!("Item::create -> Item @ {path}:7")
        );
    }
    for variant in [
        format!("{BASE}\nmod inner {{ use super::Other as Item; {call} }}"),
        format!("use other::Else as Item;\n{original}"),
        format!("use other::*;\n{original}"),
        original.replace("struct Item;", "#[cfg(unix)]\nstruct Item;"),
        original.replace("struct Item;", "struct Item;\nmod inner {struct Item;}"),
        original.replace(
            "impl Item { fn create() -> Self { Self } }",
            "mod hidden {impl Item { fn create() -> Self { Self } }}",
        ),
        original.replace("fn create()", "fn remove()"),
        format!("{original}\n/*{}*/", "x".repeat(65536)),
    ] {
        repo.change(&variant);
        let j = impact(&f, "base.rs", 20);
        assert!(rows(&j).is_empty(), "{j}");
        assert_eq!(rows(&impact(&f, "other.rs", 20)).len(), 1);
    }
}

#[test]
fn repeated_types_do_not_leak_to_same_file_nested_or_external_calls() {
    let call = "\nfn check() { let mut x=Item::create(); x.ping(); }\n";
    let repo = Repo::new(call);
    repo.change(&format!("mod nested {{ {BASE}{call} }}"));
    fs::write(repo.root.path().join("other.rs"), BASE).unwrap();
    let f = repo.open();
    for path in ["base.rs", "other.rs"] {
        let j = impact(&f, path, 20);
        assert!(rows(&j).is_empty(), "{j}");
    }
}

#[test]
fn assertion_operands_need_producer_evidence_and_preserve_locations() {
    let repo = Repo::new(
        r##"
#[test]
fn example() {
    let mut a = Item::create();
    let _ = "🍒"; assert_eq!(a.ping(), a.ping());
    assert_ne!(
        a.ping().unwrap(),
        None,
    );
    assert!(a.ping());
}
"##,
    );
    let f = repo.open();
    let j = impact(&f, "base.rs", 20);
    let sites = rows(&j);
    assert_eq!(sites.len(), 4, "{j}");
    for (site, pos) in sites.iter().zip(["5:31", "5:41", "7:10", "10:14"]) {
        assert_eq!(site["call_position"], pos, "{site}");
        assert_eq!(site["receiver_line"], 4);
        assert_eq!(site["test_associated"], true);
        assert_eq!(site["evidence"]["confidence"], "conditional");
        assert!(site["assertion"].as_str().unwrap().starts_with("assert"));
        assert_eq!(site["evidence"]["source_hash"].as_str().unwrap().len(), 64);
    }
    assert!(j["review"]["condition"]
        .as_str()
        .unwrap()
        .contains("standard"));
    assert!(rows(&impact(&f, "adapter.rs", 20)).is_empty());
    let small = impact(&f, "base.rs", 1);
    assert_eq!(rows(&small).len(), 1);
    assert_eq!(small["review"]["truncated"], true);
    let path = repo.root.path().join("caller.rs");
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();
    let old = fs::read_to_string(&path).unwrap();
    fs::write(&path, old.replace("Item::", "Else::")).unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    assert!(rows(&impact(&f, "base.rs", 20)).is_empty());
    fs::write(&path, old).unwrap();
    assert_eq!(rows(&impact(&repo.open(), "base.rs", 20)).len(), 4);
}

#[test]
fn adapter_in_assertion_needs_a_unique_compatible_free_factory() {
    let repo = Repo::new(
        r#"
fn check() {
    let mut tmp = build(vec![1]).wrap();
    assert_eq!(tmp.peek(), None);
    assert_eq!(tmp.ping().unwrap(), None);
    assert_eq!(tmp.ping(), None);
}"#,
    );
    let src = format!("{BASE}\nfn build<T>(_: T) -> Item {{ Item }}\n");
    repo.change(&src);
    let f = repo.open();
    let j = impact(&f, "adapter.rs", 20);
    assert_eq!(rows(&j).len(), 2, "{j}");
    assert!(rows(&j)[0]["receiver_binding"]
        .as_str()
        .unwrap()
        .contains("Operate::wrap -> Adapter @ base.rs:3"));
    assert!(rows(&impact(&f, "base.rs", 20)).is_empty());
    for blocked in [
        src.replace("-> Item", "-> Foreign"),
        src.replace("build<T>", "build<T, Item>"),
        format!("{src}\nimpl Item {{ fn wrap(self) -> Other {{ Other }} }}"),
        format!("{src}\nimpl Other for Adapter<Item> {{fn ping(&mut self){{}}}}"),
        format!("{src}\nmod local {{ fn build() -> Item {{Item}} }}"),
        src.replace("-> Adapter<Self>", "-> Other<Self>"),
    ] {
        repo.change(&blocked);
        let j = impact(&f, "adapter.rs", 20);
        assert!(rows(&j).is_empty(), "{blocked} {j}");
    }
}

#[test]
fn assertions_skip_other_macros_shadowing_unexecuted_tokens_and_rebound_receivers() {
    let repo = Repo::new("");
    let f = repo.open();
    for body in [
        "stringify!(x.ping());",
        "silent!(x.ping());",
        "other::assert!(x.ping());",
        "assert!(true, \"{}\", x.ping());",
        "assert_eq!(1, 1, \"{}\", x.ping());",
        "assert!(|| x.ping());",
        "assert!(false && x.ping());",
        "assert!(stringify!(x.ping()));",
        "assert!(true /* x.ping() */);",
        "assert_eq!(\"x.ping()\", \"\");",
        "let x=other(); assert!(x.ping());",
        "x=other(); assert!(x.ping());",
        "shadow!(); assert!(x.ping());",
        "assert!(x.ping);",
        "assert!(x.ping() == true);",
        "macro_rules! assert { ($e:expr)=>{} } assert!(x.ping());",
        "use other::skip as assert; assert!(x.ping());",
        "let _= &mut x; assert!(x.ping());",
        "assert!(x.ping()); fn hidden() {}",
    ] {
        let code = format!("fn run() {{ let mut x=Item::create(); {body} }}");
        fs::write(repo.root.path().join("caller.rs"), &code).unwrap();
        let j = impact(&f, "base.rs", 20);
        assert!(rows(&j).is_empty(), "{code} {j}");
    }
    for prefix in [
        "use other::skip as assert;",
        "use other::*;",
        "macro_rules! assert { ($e:expr)=>{} }",
        "use other::Thing as Item;",
    ] {
        let code = format!("{prefix}\nfn run() {{ let mut x=Item::create(); assert!(x.ping()); }}");
        fs::write(repo.root.path().join("caller.rs"), &code).unwrap();
        let j = impact(&f, "base.rs", 20);
        assert!(rows(&j).is_empty(), "{code} {j}");
    }
}

#[test]
fn rust_parent_macro_can_discard_assertion_arguments() {
    let repo = Repo::new("fn run(){ let mut x=Item::create(); assert!(x.ping()); }");
    let parent = repo.root.path().join("lib.rs");
    fs::write(
        &parent,
        "macro_rules! assert { ($e:expr)=>{} }\nmod caller;",
    )
    .unwrap();
    let f = repo.open();
    let j = impact(&f, "base.rs", 20);
    assert!(rows(&j).is_empty(), "{j}");
    fs::write(parent, "mod caller;").unwrap();
    assert_eq!(rows(&impact(&f, "base.rs", 20)).len(), 1);
}

#[test]
fn rust_assertion_limits_decline_partial_sets() {
    let many = (0..13)
        .map(|i| format!("fn use_{i}() {{ let mut x=Item::create(); assert!(x.ping()); }}\n"))
        .collect::<String>();
    let repo = Repo::new(&many);
    let f = repo.open();
    let j = impact(&f, "base.rs", 20);
    assert!(rows(&j).is_empty(), "{j}");
    assert_eq!(j["review"]["truncated"], true);
    let many_calls = "assert!(x.ping());\n".repeat(9);
    fs::write(
        repo.root.path().join("caller.rs"),
        format!("fn run() {{ let mut x=Item::create(); {many_calls} }}"),
    )
    .unwrap();
    let j = impact(&f, "base.rs", 20);
    assert_eq!(rows(&j).len(), 8);
    assert_eq!(j["review"]["truncated"], true);
}

#[test]
fn assertion_borrows_preserve_the_type_but_rebindings_and_escapes_are_skipped() {
    let repo = Repo::new(
        r#"
fn first() {
    let mut x=Item::create();
    inspect(&mut x);
    let y=Observer::read(&x);
    assert!(x.ping());
    let x=Other::create();
    assert!(x.ping());
}
fn inside() {let mut x=Item::create(); { inspect(&x); } assert!(x.ping());}
fn closure() {let mut x=Item::create(); let f=|| inspect(&x); assert!(x.ping());}
fn alias() {let mut x=Item::create(); let a=&x; assert!(x.ping());}
fn assigned() {let mut x=Item::create(); x=other(&mut x); assert!(x.ping());}
fn plain() {let mut x=Item::create(); inspect(&mut x); x.ping();}
fn rebound() {let mut x=Item::create(); let x=other(&mut x); assert!(x.ping());}
fn macro_arg() {let mut x=Item::create(); inspect!(&mut x); assert!(x.ping());}
"#,
    );
    let f = repo.open();
    let j = impact(&f, "base.rs", 20);
    assert_eq!(rows(&j).len(), 1, "{j}");
    assert_eq!(rows(&j)[0]["caller"]["name"], "first");
    assert_eq!(rows(&j)[0]["evidence"]["start_line"], 6);
}

#[test]
fn assertions_follow_only_completed_plain_lets_in_the_same_block() {
    let repo = Repo::new(
        r#"
fn swap() {
    let mut x=Item::create();
    assert!(x.ping());
    let mut x=Other::create();
    assert!(x.ping());
    let mut x=Item::create();
    assert!(x.ping());
}
fn conditional(){ let x=Other::create(); #[cfg(any())] let x=Item::create(); assert!(x.ping()); }
fn complex(){ let x=Item::create(); let (x,_) = pair(); assert!(x.ping()); }
fn annotated(){ let x=Other::create(); let x:Other=Item::create(); assert!(x.ping()); }
fn reassigned(){ let x=Other::create(); x=Item::create(); assert!(x.ping()); }
fn nested(){ let x=Other::create(); { let x=Item::create(); } assert!(x.ping()); }
fn missing(){ let x=Item::create(); let x=unknown(); assert!(x.ping()); }
fn altered(){ let x=Item::create(); let x=Other::create(); let x=unknown(); assert!(x.ping()); }
fn qualified(){ let x=Other::create(); let x=Item::create(); assert!(x.ping()); }
"#,
    );
    fs::write(repo.root.path().join("other.rs"), "struct Other;\nimpl Other { fn create() -> Self {Self} }\nimpl Operate for Other {fn ping(&mut self){}}").unwrap();
    let f = repo.open();
    let check = |path: &str, expected: &[(u64, u64)]| {
        let j = impact(&f, path, 20);
        let actual = rows(&j)
            .iter()
            .map(|r| {
                (
                    r["evidence"]["start_line"].as_u64().unwrap(),
                    r["receiver_line"].as_u64().unwrap(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(actual, expected, "{path}: {j}");
    };
    check("base.rs", &[(4, 3), (8, 7), (17, 17)]);
    check("other.rs", &[(6, 5)]);
}
