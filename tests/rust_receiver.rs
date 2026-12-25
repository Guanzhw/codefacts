use codefacts::{
    lsp::LspMode,
    service::{CodeFacts, ImpactOptions},
};
use serde_json::Value;
use std::fs;
use tempfile::tempdir;

fn impact(facts: &CodeFacts, name: &str) -> Value {
    facts
        .impact(ImpactOptions {
            symbol: name,
            file_path: None,
            max_depth: Some(1),
            limit: Some(20),
        })
        .unwrap()
}

#[test]
fn unknown_receiver_does_not_confirm_a_method_or_a_free_function() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::write(
        root.path().join("lib.rs"),
        r#"
struct Local;
impl Local { fn run(&self) {} }
fn finish() {}
fn indirect(other: External) { other.run(); other.inner.finish(); }
fn direct() { finish(); }
"#,
    )
    .unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let from_other = facts.expand("indirect", None, Some(20)).unwrap();
    let calls = from_other["callees"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    for edge in calls {
        assert_eq!(edge["evidence"]["confidence"], "heuristic", "{edge}");
        assert_eq!(edge["resolution"], "unresolved_receiver");
        let to = edge["to"]["id"].as_str().unwrap();
        assert_eq!(
            facts.path("indirect", to, None).unwrap()["status"],
            "no_static_path"
        );
        assert!(!impact(&facts, to)["affected"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["symbol"]["name"] == "indirect"));
    }
    assert_eq!(
        facts.path("direct", "finish", None).unwrap()["status"],
        "ok"
    );
}

#[test]
fn self_receiver_uses_one_inherent_impl_with_both_self_parameters() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("lib.rs");
    let source = r#"fn put() {}
struct Other;
impl Other { fn put(&mut self) {} }
struct Boxed<T>(T);
impl<T> Boxed<T> {
    #[inline]
    fn put(&mut self) {}
    fn send(&mut self, other: &mut Other) { self.put(); other.put(); }
}
"#;
    fs::write(&file, source).unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let target = "method:lib.rs:put:7";
    for phase in 0..2 {
        if phase == 1 {
            // A new unrelated declaration triggers rebinding from stored metadata.
            fs::write(root.path().join("new.rs"), "fn put() {}").unwrap();
        }
        let expanded = facts.expand("send", None, Some(20)).unwrap();
        let calls = expanded["callees"].as_array().unwrap();
        let exact = calls
            .iter()
            .filter(|e| e["evidence"]["confidence"] == "static")
            .collect::<Vec<_>>();
        assert_eq!(exact.len(), 1, "{calls:?}");
        assert_eq!(exact[0]["to"]["id"], target);
        assert_eq!(exact[0]["evidence"]["start_line"], 8);
        assert_eq!(exact[0]["receiver_binding"], "rust_self");
        assert!(calls.iter().any(|e| e["to"]["id"] == target
            && e["evidence"]["confidence"] == "heuristic"
            && e.get("receiver_binding").is_none()));
        assert_eq!(facts.path("send", target, None).unwrap()["status"], "ok");
        assert_eq!(
            facts.path("send", "method:lib.rs:put:3", None).unwrap()["status"],
            "no_static_path"
        );
        let result = impact(&facts, target);
        assert_eq!(result["affected"][0]["symbol"]["name"], "send");
        assert_eq!(
            result["affected"][0]["witness"]["receiver_binding"],
            "rust_self"
        );
    }
    fs::write(file, source.replace("fn put(&mut self) {}", "fn put() {}")).unwrap();
    assert_eq!(
        facts.path("send", target, None).unwrap()["status"],
        "no_static_path"
    );
}

#[test]
fn uncertain_self_calls_stay_out_of_confirmed_paths() {
    for source in [
        "impl<T> A<T> { fn send(&mut self) { self.put(); } fn put(&mut self) {} } impl<U> Trait for A<U> { fn put(&self) {} }",
        "impl A { fn send(&self) { self.put(); } fn put(&mut self) {} }",
        "impl Trait for A { fn send(&self) { self.put(); } fn put(&self) {} }",
        "impl A { fn send(&self) { self.put(); } } impl A { fn put(&self) {} }",
        "impl A { fn send(&self) { self.put(); } fn put() {} }",
        "impl A { fn send() { self.put(); } fn put(&self) {} }",
        "impl A { fn send(&self) { self.inner.put(); } fn put(&self) {} }",
        "impl A { fn send(&self) { self.put(); } #[cfg(test)] fn put(&self) {} }",
        "impl A { fn send(&self) { self.put(); } fn put(&self) {} fn put(&self, a: u8) {} }",
        "impl A { fn send(self: Box<Self>) { self.put(); } fn put(&self) {} }",
    ] {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        fs::write(root.path().join("lib.rs"), source).unwrap();
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
        let record = facts.expand("send", None, Some(20)).unwrap();
        let edges = record["callees"].as_array().unwrap();
        assert!(!edges.is_empty(), "{source}");
        for edge in edges {
            assert_eq!(edge["evidence"]["confidence"], "heuristic", "{source}");
            assert!(edge.get("receiver_binding").is_none());
        }
    }
}

#[test]
fn inherent_shared_self_starts_at_the_exact_receiver_before_trait_dispatch() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("unit.rs");
    let code = "struct Unit;\nimpl Unit {\n fn read(&self) -> u8 { self.get() }\n fn get(&self) -> u8 { 3 }\n}\n";
    fs::write(&file, code).unwrap();
    let db = state.path().join("index");
    let facts = CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    let confirmed = |cf: &CodeFacts| {
        let doc = cf.expand("read", Some("unit.rs"), Some(50)).unwrap();
        doc["callees"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["evidence"]["confidence"] == "static")
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(confirmed(&facts).len(), 1);
    fs::write(root.path().join("trait.rs"), "trait Other { fn get(&self)->bool; }\nimpl Other for Unit { fn get(&self)->bool {false} }\n").unwrap();
    let id = "method:unit.rs:get:4";
    for _ in 0..2 {
        let v = confirmed(&facts);
        assert_eq!(v.len(), 1, "{v:?}");
        assert_eq!(v[0]["to"]["id"], id);
        assert_eq!(v[0]["call_position"], "3:29");
        assert_eq!(facts.path("read", id, None).unwrap()["status"], "ok");
        assert_eq!(
            facts.path("read", "method:trait.rs:get:2", None).unwrap()["status"],
            "no_static_path"
        );
    }
    for bad in [
        code.replace("fn get(&self)", "fn get(&mut self)"),
        code.replace("fn read(&self)", "fn read(self)"),
        code.replace("fn get(&self)", "#[cfg(test)] fn get(&self)"),
        code.replace("impl Unit", "#[cfg(test)] impl Unit"),
        code.replace("fn read(&self)", "#[cfg(test)] fn read(&self)"),
        code.replace(
            "fn get(&self) -> u8",
            "fn get(&self) -> u8 where Self: Sized",
        ),
        code.replace("fn get(&self)", "fn get(&self) -> u8 { 1 } fn get(&self)"),
        code.replace("fn get(&self)", "} impl Unit { fn get(&self)"),
    ] {
        fs::write(&file, &bad).unwrap();
        assert!(confirmed(&facts).is_empty(), "{bad}");
    }
    fs::write(&file, code).unwrap();
    drop(facts);
    let facts = CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    assert_eq!(confirmed(&facts)[0]["to"]["id"], id);
}

#[test]
fn builtin_assertions_need_plain_module_provenance_even_after_the_call() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let dir = root.path().join("src");
    fs::create_dir(&dir).unwrap();
    let parent = dir.join("lib.rs");
    let child = dir.join("child.rs");
    let lib = "#![no_std]\nmod child;\n";
    let code = "struct Buf;\nimpl Buf {\n fn clear() {}\n fn split(&self) { Buf::clear(); assert!(true); }\n}\n";
    fs::write(&parent, lib).unwrap();
    fs::write(&child, code).unwrap();
    let db = state.path().join("db");
    let status = |facts: &CodeFacts| {
        facts
            .path("split", "method:src/child.rs:clear:3", None)
            .unwrap()["status"]
            .clone()
    };
    let facts = CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    assert_eq!(status(&facts), "ok");
    let shadow = "macro_rules! assert { ($b:expr) => { struct Buf; impl Buf { fn clear(){} } } }\n";
    for prefix in [
        shadow,
        "use other::different as assert;\n",
        "use other::*;\n",
        "#[macro_use] mod other;\n",
        "#![no_implicit_prelude]\n",
        "#![cfg_attr(test, no_implicit_prelude)]\n",
        "include!(\"other.rs\");\n",
    ] {
        fs::write(&parent, format!("{prefix}mod child;\n")).unwrap();
        assert_ne!(status(&facts), "ok", "{prefix}");
        fs::write(&parent, lib).unwrap();
        assert_eq!(status(&facts), "ok");
    }
    for bad in [
        code.replace("assert!", "other::assert!"),
        code.replace("assert!", "maybe!"),
        code.replace("Buf::clear();", &format!("{shadow}Buf::clear();")),
        code.replace("struct Buf;", "use other::{self, r#assert}; struct Buf;"),
        code.replace("struct Buf;", "use other::*; struct Buf;"),
        code.replace(
            "struct Buf;",
            "macro_rules! debug_assert { () => {} } struct Buf;",
        )
        .replace("assert!(true)", "debug_assert!()"),
    ] {
        fs::write(&child, &bad).unwrap();
        assert_ne!(status(&facts), "ok", "{bad}");
    }
    fs::write(&child, code.replace("assert!", "debug_assert!")).unwrap();
    assert_eq!(status(&facts), "ok");
    drop(facts);
    let facts = CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    let alt = dir.join("child");
    fs::create_dir(&alt).unwrap();
    for collision in [dir.join("main.rs"), alt.join("mod.rs")] {
        fs::write(&collision, "mod child;").unwrap();
        assert_ne!(status(&facts), "ok");
        fs::remove_file(&collision).unwrap();
        assert_eq!(status(&facts), "ok");
    }
    fs::remove_file(&parent).unwrap();
    assert_ne!(status(&facts), "ok");
}

#[test]
fn calls_inside_a_valid_impl_with_unit_predicates_follow_incremental_edits() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("unit.rs");
    let src="struct S;\ntrait T {} impl T for () {}\nimpl S {\n fn go(&mut self){ self.end() }\n fn end(&mut self){}\n fn other() where (): T {}\n}\n";
    fs::write(&file, src).unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let status = || facts.path("go", "method:unit.rs:end:5", None).unwrap()["status"].clone();
    assert_eq!(status(), "ok");
    fs::write(&file, src.replace("T {}\n}", "T {let x = ;}\n}")).unwrap();
    assert_eq!(status(), "no_static_path");
    fs::write(&file, src).unwrap();
    assert_eq!(status(), "ok");
}

#[test]
fn exact_owned_receivers_use_the_first_candidate_before_autoborrow() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("owned.rs");
    let src="struct S;\nimpl S {\n fn run(self)->u8{ self.read() }\n fn read(self)->u8{ 1 }\n}\ntrait T{ fn read(&self)->bool; }\nimpl T for S { fn read(&self)->bool{ true } }\n";
    fs::write(&file, src).unwrap();
    let db = state.path().join("db");
    let facts = CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    let status =
        |f: &CodeFacts| f.path("run", "method:owned.rs:read:4", None).unwrap()["status"].clone();
    for good in [
        src.to_owned(),
        src.replace("run(self)", "run(mut self)"),
        src.replace("fn read(self)", "fn read(mut self)"),
    ] {
        fs::write(&file, &good).unwrap();
        assert_eq!(status(&facts), "ok", "{good}");
        assert_eq!(
            facts.path("run", "method:owned.rs:read:7", None).unwrap()["status"],
            "no_static_path"
        );
    }
    for bad in [
        src.replace("run(self)", "run(&self)"),
        src.replace("fn read(self)", "fn read(&mut self)"),
        src.replace("fn read(self)", "#[cfg(test)] fn read(self)"),
        src.replace("fn read(self)", "fn read(self: Box<Self>)"),
        src.replace("read(self)->u8", "read(self)->u8 where Self: Sized"),
        src.replace("run(self)", "run(self: Box<Self>)"),
        src.replace("run(self)", "run(&mut self)"),
    ] {
        fs::write(&file, &bad).unwrap();
        assert_eq!(status(&facts), "no_static_path", "{bad}");
    }
    fs::write(&file, src).unwrap();
    drop(facts);
    let facts = CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    assert_eq!(status(&facts), "ok");
}

#[test]
fn a_struct_expression_and_sibling_methods_do_not_introduce_local_types() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("state.rs");
    let src="struct Item<'a>{value:&'a u8}\nimpl<'a> Item<'a> {\n fn read(value:&'a u8)->Self{ let x=Item::take(value); Item {value:x} }\n fn take(x:&'a u8)->&'a u8{x}\n}";
    fs::write(&file, src).unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let status = || facts.path("read", "method:state.rs:take:4", None).unwrap()["status"].clone();
    assert_eq!(status(), "ok");
    for bad in [
        src.replace("let x=", "struct Item; let x="),
        src.replace("Item {value:x}", "struct Item; Item {value:x}"),
        src.replace("let x=", "type Item<T> = T; let x="),
        src.replace("Item {value:x}", "swap!(); Item {value:x}"),
        src.replace("Item {value:x}", "use super::Item; Item {value:x}"),
    ] {
        fs::write(&file, &bad).unwrap();
        assert_eq!(status(), "no_static_path", "{bad}");
    }
    let empty="#![cfg_attr(docsrs,feature(doc_cfg))]\nstruct X;macro_rules! access{()=>{fn extra(){}}}\nimpl X {fn read()->X{X::take()}\n fn take()->X{X} access!(); }";
    fs::write(&file, empty).unwrap();
    assert_eq!(status(), "ok");
}

#[test]
fn named_rust_associated_calls_require_an_unshadowed_nominal_owner() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let source = r#"struct Bag<T>(T);
impl<'a> Bag<&'a [u8]> {
    fn open(x:&'a [u8]) -> Self { Bag::take(x) }
    fn take(x:&'a [u8]) -> Self { Bag(x) }
}
struct Other;
impl Other { fn take(_:u8)->u8{0} }
"#;
    let file = root.path().join("bag.rs");
    fs::write(&file, source).unwrap();
    let db = state.path().join("db");
    let check = |facts: &CodeFacts| {
        let result = facts.expand("open", Some("bag.rs"), Some(30)).unwrap();
        result["callees"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["evidence"]["confidence"] == "static")
            .cloned()
            .collect::<Vec<_>>()
    };
    let facts = CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    let id = "method:bag.rs:take:4";
    let calls = check(&facts);
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0]["to"]["id"], id);
    assert_eq!(calls[0]["call_position"], "3:39");
    assert_eq!(facts.path("open", id, None).unwrap()["status"], "ok");
    let alt = root.path().join("another.rs");
    // Identical spellings in different modules need not denote the
    // same type. But imported, aliased or gated owners can still compete.
    let rival = "impl Bag<u32> {pub fn take(x:u32)->Self {Bag(x)}}";
    fs::write(&alt, format!("struct Bag<T>(T);\n{rival}")).unwrap();
    assert_eq!(
        check(&facts).first().map(|c| &c["to"]["id"]),
        Some(&serde_json::json!(id))
    );
    drop(facts);
    let facts = CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    for other in [
        format!("use crate::bag::Bag;\n{rival}"),
        format!(
            "use crate::bag::Bag as Alt;\n{}",
            rival.replace("Bag", "Alt")
        ),
        format!(
            "type Alt<T> = crate::bag::Bag<T>;\n{}",
            rival.replace("impl Bag", "impl Alt")
        ),
        format!("struct Bag<T>(T);\nmod inner {{use crate::bag::Bag; {rival}}}"),
        format!(
            "struct Bag<T>(T);\n{}",
            rival.replace("impl Bag", "impl crate::bag::Bag")
        ),
        format!("#[cfg(test)] struct Bag<T>(T);\n{rival}"),
        rival.into(),
    ] {
        fs::write(&alt, &other).unwrap();
        assert!(check(&facts).is_empty(), "{other}");
        fs::write(&alt, format!("struct Bag<T>(T);\n{rival}")).unwrap();
        assert_eq!(check(&facts)[0]["to"]["id"], id);
    }
    // A skipped source can hide a competing specialization even when
    // there was no hash for that source yet. A retry cannot restore it.
    let gap = root.path().join("gap.rs");
    fs::File::create(&gap)
        .unwrap()
        .set_len(12 * 1024 * 1024)
        .unwrap();
    assert!(check(&facts).is_empty());
    assert_eq!(facts.refresh().unwrap().files_too_large, 1);
    drop(facts);
    let facts = CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    assert!(check(&facts).is_empty());
    fs::remove_file(&gap).unwrap();
    assert_eq!(check(&facts)[0]["to"]["id"], id);
    fs::write(&alt, rival).unwrap();
    assert!(check(&facts).is_empty());
    fs::remove_file(alt).unwrap();
    assert_eq!(check(&facts)[0]["to"]["id"], id);
    for bad in [
        source.replace("Bag::take(x)", "use elsewhere::Bag; Bag::take(x)"),
        source.replace("Bag::take(x)", "struct Bag; Bag::take(x)"),
        source.replace("Bag::take(x)", "swap!(); Bag::take(x)"),
        source.replace("Bag::take(x)", "Other::take(x)"),
        source.replace("fn open(", "fn open<Bag>("),
        source.replace("fn open(", "#[cfg(test)] fn open("),
        source.replace("fn take(x:", "fn take(self: Box<Self>, x:"),
        source.replace("fn take(x:", "fn take(#[cfg(test)] &self, x:"),
        source.replace("fn take(x:", "extra!(); fn take(x:"),
        format!("{source}\nextra!();"),
        format!("#![cfg(feature=\"alt\")]\n{source}"),
        source.replace("fn take(x:", "#[cfg(test)] fn take(x:"),
        source.replace("impl<'a>", "#[cfg(test)] impl<'a>"),
        source.replace("struct Bag", "#[cfg(test)] struct Bag"),
        source.replace(
            "struct Other",
            "impl Bag<u32> {fn take(x:u32)->Self { Bag(x) }}\nstruct Other",
        ),
    ] {
        fs::write(&file, &bad).unwrap();
        assert!(!check(&facts).iter().any(|x| x["to"]["id"] == id), "{bad}");
    }
    fs::write(&file, source).unwrap();
    drop(facts);
    let restored = CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    assert_eq!(check(&restored)[0]["to"]["id"], id);
}

#[test]
fn a_competing_trait_method_invalidates_and_restores_the_static_site() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::write(
        root.path().join("lib.rs"),
        "struct A;\nimpl A { fn send(&mut self) { self.put(); } fn put(&mut self) {} }",
    )
    .unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let target = "method:lib.rs:put:2";
    let check = |expected: &str| {
        assert_eq!(
            facts.path("send", target, None).unwrap()["status"],
            expected
        );
    };
    check("ok");
    let path = root.path().join("other.rs");
    fs::write(&path, "impl Trait for A { fn put(&self) {} }").unwrap();
    check("no_static_path");
    let expanded = facts.expand("send", None, Some(20)).unwrap();
    let calls = expanded["callees"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    for edge in calls {
        assert_eq!(edge["evidence"]["confidence"], "heuristic");
        assert!(edge.get("receiver_binding").is_none());
    }
    fs::remove_file(path).unwrap();
    check("ok");
}

#[test]
fn explicit_generic_calls_keep_their_own_impl_even_inside_inline_modules() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::write(
        root.path().join("lib.rs"),
        r#"mod a { struct Store; impl Store { fn write<U>(&self) {} } }
mod b { struct Store; impl Store {
    fn run(&self, other: &External) { self.write::<u32>(); other.write::<u32>(); }
    fn write<U>(&self) {}
} }
"#,
    )
    .unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let result = facts.expand("run", None, Some(20)).unwrap();
    let edges = result["callees"].as_array().unwrap();
    assert_eq!(edges.len(), 3);
    let confirmed = edges
        .iter()
        .filter(|e| e["evidence"]["confidence"] == "static")
        .collect::<Vec<_>>();
    assert_eq!(confirmed.len(), 1);
    assert_eq!(confirmed[0]["to"]["id"], "method:lib.rs:write:4");
    assert_eq!(confirmed[0]["receiver_binding"], "rust_self");
}

#[test]
fn local_type_proves_self_across_blocks_but_specialization_cannot_supply_a_generic_method() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::create_dir(root.path().join("src")).unwrap();
    fs::create_dir(root.path().join("benches")).unwrap();
    fs::write(
        root.path().join("src/lib.rs"),
        r#"struct Bag<T: Copy>(T);
impl<T: Copy> Bag<T> {
    fn add(&mut self) {}
    fn from_here(&mut self) { self.add(); }
    fn new() -> Bag<T> { todo!() }
}
impl<T: Copy> Bag<T> where T: Eq { fn from_there(&mut self) { self.add(); } }
impl<T: Copy> Collect for Bag<T> { fn collect(&mut self) { self.add(); } }
fn inferred() { let mut b = Bag::new(); b.add(); }
impl Bag<[u8; 4]> { fn specialized(&mut self) { self.add(); } }
"#,
    )
    .unwrap();
    fs::write(
        root.path().join("benches/bench.rs"),
        "impl<T: Copy> Bench for Bag<[T; 4]> { fn add(&mut self) {} }",
    )
    .unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let target = "method:src/lib.rs:add:3";
    for caller in ["inferred", "specialized"] {
        assert_eq!(
            facts.path(caller, target, None).unwrap()["status"],
            "no_static_path",
            "{caller}"
        );
    }
    for caller in ["from_here", "from_there", "collect"] {
        assert_eq!(
            facts.path(caller, target, None).unwrap()["status"],
            "ok",
            "{caller}"
        );
    }
    fs::write(
        root.path().join("benches/bench.rs"),
        "impl<T: Copy> Tweak for Bag<T> { fn add(&self) {} }",
    )
    .unwrap();
    for caller in ["from_here", "from_there", "collect"] {
        assert_eq!(
            facts.path(caller, target, None).unwrap()["status"],
            "no_static_path",
            "{caller}"
        );
    }
}

#[test]
fn local_constructor_requires_matching_return_type_and_unshadowed_binding() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("lib.rs");
    let fixture = r#"struct Bag;
impl Bag {
    fn new() -> Self { Bag }
    fn add(&mut self) {}
}
fn direct() { let mut bag = Bag::new(); bag.add(); }
fn typed() { let mut bag: Bag = Bag::new(); bag.add(); }
fn repeated() { let mut bag = Bag::new(); while let Some(x) = next() { bag.add(); } }
fn wrong_type() { let mut bag: Other = Bag::new(); bag.add(); }
fn shadow() { let mut bag = Bag::new(); let mut bag = Other::new(); bag.add(); }
fn inner() { let mut bag = Bag::new(); while let Some(mut bag) = next() { bag.add(); } }
fn different() { let mut bag = Other::new(); bag.add(); }
fn generic<Bag>() { let mut bag = Bag::new(); bag.add(); }
fn alias() { use other::Bag; let mut bag = Bag::new(); bag.add(); }
fn immutable() { let bag = Bag::new(); bag.add(); }
fn reassign() { let mut bag = Bag::new(); bag = other(); bag.add(); }
fn closure() { let mut bag = Bag::new(); consume(|mut bag| bag.add()); }
fn nested() { let mut bag = Bag::new(); { let mut bag = other(); bag.add(); } }
fn glob() { use other::*; let mut bag = Bag::new(); bag.add(); }
fn pattern() { let mut bag = Bag::new(); let Holder { mut bag } = other(); bag.add(); }
fn conditional() { #[cfg(feature = "x")] let mut bag = Bag::new(); bag.add(); }
fn raw_shadow() { let mut bag = Bag::new(); let mut r#bag = other(); bag.add(); }
"#;
    fs::write(&file, fixture).unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let target = "method:lib.rs:add:4";
    for caller in ["direct", "typed", "repeated"] {
        assert_eq!(
            facts.path(caller, target, None).unwrap()["status"],
            "ok",
            "{caller}"
        );
    }
    let impact = impact(&facts, target);
    assert_eq!(impact["affected"].as_array().unwrap().len(), 3, "{impact}");
    for entry in impact["affected"].as_array().unwrap() {
        assert_eq!(entry["witness"]["receiver_binding"], "rust_constructor");
    }
    for change in [
        "async fn new() -> Self",
        "fn new() -> Self where Self: Other",
        "#[cfg(feature = \"x\")] fn new() -> Self",
        "fn new<T>() -> Self",
    ] {
        fs::write(&file, fixture.replace("fn new() -> Self", change)).unwrap();
        assert_eq!(
            facts.path("direct", target, None).unwrap()["status"],
            "no_static_path",
            "{change}"
        );
    }
    fs::write(&file, fixture.replace("-> Self", "-> Other")).unwrap();
    assert_eq!(
        facts.path("direct", target, None).unwrap()["status"],
        "no_static_path"
    );
}

#[test]
fn lint_attributes_dont_shadow_types_but_local_scope_changes_still_invalidate_calls() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = root.path().join("src/lib.rs");
    fs::create_dir(path.parent().unwrap()).unwrap();
    let template = r#"struct Client;
impl Client {
 fn send() -> bool { true }
 fn pump() -> bool {
  #[allow(clippy::needless_return)]
  if !Client::send() { return false; }
  true
 }
}
"#;
    fs::write(&path, template).unwrap();
    let db = state.path().join("index");
    let linked = |facts: &CodeFacts| {
        facts
            .path("pump", "method:src/lib.rs:send:3", None)
            .unwrap()["status"]
            == "ok"
    };
    let facts = CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    assert!(linked(&facts));
    for (text, expected) in [
        ("#[allow(unused, clippy::needless_return)]", true),
        ("#[deny(unused)]", true),
        ("#[cfg(test)]", false),
        ("#[cfg_attr(test, allow(unused))]", false),
        ("#[vendor::allow(unused)]", false),
        ("#[allow(unused)] #[vendor::replace]", false),
        (
            "#[allow(dead_code)] struct Client; impl Client { fn send()->bool{false} }",
            false,
        ),
        ("#[allow(dead_code)] use other::Type as Client;", false),
        ("#[allow(unused)] shadow!();", false),
        ("#[allow(unused, reason=include_str!(\"x\"))]", false),
    ] {
        fs::write(
            &path,
            template.replace("#[allow(clippy::needless_return)]", text),
        )
        .unwrap();
        assert_eq!(linked(&facts), expected, "{text}");
    }
    drop(facts);
    fs::write(&path, template).unwrap();
    let facts = CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    assert!(linked(&facts));
}

#[test]
fn inherent_associated_functions_are_anchored_to_the_callers_exact_impl() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let code = r#"struct Slots<T,const N:usize>(T);
macro_rules! unused { () => {} }
impl<T,const N:usize> Slots<T,N> {
  fn init() -> u8 { 0 }
  fn begin() -> u8 { Self::init() }
}
struct Other;
impl Other {
  fn init() -> u8 { 0 }
  fn insert() -> u8 { Other::init() }
  fn redirected() -> u8 { use elsewhere::Other; Other::init() }
}
trait Tweak { fn init() -> u8; }
impl Tweak for Slots<u8,1> { fn init()->u8 { 7 } }
"#;
    fs::write(root.path().join("slots.rs"), code).unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("index"), LspMode::Off).unwrap();
    let sites = |name: &str| {
        let result = facts.expand(name, Some("slots.rs"), Some(30)).unwrap();
        result["callees"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["evidence"]["confidence"] == "static")
            .cloned()
            .collect::<Vec<_>>()
    };
    for (name, start) in [("begin", 4), ("insert", 9)] {
        let rows = sites(name);
        assert_eq!(rows.len(), 1, "{rows:?} for {name}");
        assert_eq!(rows[0]["to"]["id"], format!("method:slots.rs:init:{start}"));
        assert_eq!(rows[0]["from"]["rust_impl"], rows[0]["to"]["rust_impl"]);
    }
    assert!(sites("redirected").is_empty());
    for edit in [
        code.replace(
            "fn init() -> u8",
            "#[cfg(feature=\"fast\")] fn init() -> u8",
        ),
        code.replace("struct Slots", "#[cfg(unix)] struct Slots"),
        code.replace("impl<T,", "#[cfg(unix)] impl<T,"),
        code.replace("fn init() -> u8 { 0 }", "fn init(&self) -> u8 { 0 }"),
        code.replace(
            "fn init() -> u8 { 0 }",
            "fn init() -> u8 { 0 } fn init() -> u8 { 2 }",
        ),
        code.replace("fn begin()", "} impl Slots<u32,2>{ fn begin()"),
        code.replace("macro_rules! unused { () => {} }", "expand!();"),
    ] {
        fs::write(root.path().join("slots.rs"), &edit).unwrap();
        assert!(sites("begin").is_empty(), "wrong binding in {edit}");
    }
    fs::write(root.path().join("slots.rs"), code).unwrap();
    assert_eq!(sites("begin").len(), 1);
}

#[test]
fn associated_function_and_macro_do_not_select_unrelated_same_name_methods() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let src = r#"struct Local;
impl Local {
    fn new() -> Self { Local }
    fn build() { let _ = Self::new(); let _ = external::Parser::new(); }
    fn label() { let _ = format!("hello"); }
}
macro_rules! ping { () => {} }
fn invoke() { ping!(); }
fn format() {}
"#;
    fs::write(root.path().join("lib.rs"), src).unwrap();
    fs::write(root.path().join("other.ts"), "class Log { format() {} }").unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    for phase in 0..2 {
        if phase == 1 {
            fs::write(
                root.path().join("alt.rs"),
                "struct Alt; impl Alt { fn new()->Self {Alt} }\nfn ping(){}\nfn format(){}",
            )
            .unwrap();
        }
        let b = facts.expand("build", None, Some(20)).unwrap();
        let calls: Vec<_> = b["callees"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["evidence"]["confidence"] == "static")
            .collect();
        assert_eq!(calls.len(), 1, "{b}");
        assert_eq!(calls[0]["to"]["id"], "method:lib.rs:new:3");
        assert_eq!(calls[0]["call_position"], "4:31");
        let label = facts.expand("label", None, Some(20)).unwrap();
        assert!(
            !label["callees"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["evidence"]["confidence"] == "static"),
            "{label}"
        );
        let p = facts.expand("invoke", None, Some(20)).unwrap();
        assert!(
            p["callees"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["evidence"]["confidence"] == "static"
                    && r["to"]["id"] == "function:lib.rs:ping:7"),
            "{p}"
        );
    }
}

#[test]
fn generic_constructor_tail_must_prove_the_same_unconstrained_type() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::write(
        root.path().join("other.rs"),
        "impl<T> Trait for Bag<[T; 4]> { fn add(&self) {} }",
    )
    .unwrap();
    let file = root.path().join("lib.rs");
    let src = r#"struct Bag<T>(T);
impl<T> Bag<T> {
    fn new() -> Self { todo!() }
    fn add(&mut self) {}
}
struct Reader<T>(T);
impl<T> Load for Reader<T> {
    type Output = Bag<T>;
    fn read(self) -> Result<Self::Output, Error> {
        let mut bag = Bag::new();
        while next() { bag.add(); }
        Ok(bag)
    }
}
fn concrete() -> Bag<[u8;4]> { let mut b = Bag::new(); b.add(); b }
fn unrelated<T>() -> Bag<T> { let mut b = Bag::new(); b.add(); Bag::new() }
fn shadow<T>() -> Bag<T> { let mut b = Bag::new(); b.add(); let b = Bag::new(); b }
"#;
    fs::write(&file, src).unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let target = "method:lib.rs:add:4";
    let callers = || {
        impact(&facts, target)["affected"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["symbol"]["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(callers(), ["read"]);
    for variant in [
        src.replace("type Output = Bag<T>", "type Output = Bag<[u8;4]>"),
        src.replace("Ok(bag)", "Ok(Bag::new())"),
        src.replace("Ok(bag)", "let bag = Bag::new(); Ok(bag)"),
        src.replace("Ok(bag)", "let Ok = other; Ok(bag)"),
        src.replace("Ok(bag)", "use custom::Ok; Ok(bag)"),
        src.replace(
            "struct Bag<T>",
            "type Result<T, U> = V<T, U>; struct Bag<T>",
        ),
        src.replace("Ok(bag)", "Ok(other(bag))"),
        src.replace("fn read(self)", "fn read<T>(self)"),
        src.replace("Ok(bag)", "unsafe_again(); Ok(bag.into())"),
        src.replace(
            "Ok(bag)",
            "fn Ok(_: Bag<[u8;4]>) -> Result<Bag<T>, Error> { todo!() } Ok(bag)",
        ),
    ] {
        fs::write(&file, &variant).unwrap();
        assert!(callers().is_empty(), "{variant}");
    }
    fs::write(&file, src).unwrap();
    fs::write(
        root.path().join("other.rs"),
        "impl<U> Trait for Bag<U> { fn add(&self) {} }",
    )
    .unwrap();
    assert!(callers().is_empty());
}

#[test]
fn crate_import_and_library_root_must_agree_after_every_edit() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let dir = root.path().join("src");
    fs::create_dir(&dir).unwrap();
    let library = dir.join("lib.rs");
    let caller = dir.join("child.rs");
    let src = r#"pub struct Bag<T>(T);
impl<T> Bag<T> {
    pub fn new() -> Self { todo!() }
    pub fn reserve(&mut self, size: usize) {}
}
#[cfg(test)]
mod child;
"#;
    let test = r#"use crate::{other, Bag};
#[test]
fn check() {
    let mut b: Bag<[u8;4]> = Bag::new();
    b.reserve(1);
    assert_eq!(b.len(), 0);
}
"#;
    fs::write(&library, src).unwrap();
    fs::write(&caller, test).unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let target = "method:src/lib.rs:reserve:4";
    let bound = || facts.path("check", target, None).unwrap()["status"] == "ok";
    assert!(bound());
    let result = impact(&facts, target);
    assert_eq!(
        result["affected"][0]["witness"]["receiver_binding"],
        "rust_crate_constructor"
    );
    assert_eq!(
        result["affected"][0]["witness"]["evidence"]["start_line"],
        5
    );
    assert_eq!(result["tests"].as_array().unwrap().len(), 1);
    for variant in [
        src.replace("mod child;", "mod unrelated;"),
        src.replace("mod child;", "#[path = \"other.rs\"] mod child;"),
        src.replace("mod child;", "mod child {}"),
        src.replace(
            "mod child;",
            r#"#[cfg_attr(feature = "x", path = "elsewhere.rs")] mod child;"#,
        ),
        src.replace("mod child;", "mod child; mod child;"),
        src.replace("fn new() -> Self", "fn new() -> Other"),
        src.replace("fn reserve", "#[cfg(feature = \"x\")] fn reserve"),
        src.replace("fn reserve(&mut self,", "fn reserve("),
        src.replace("size: usize) {}", "size: usize) where T: Other {}"),
        src.replace("impl<T> Bag<T>", "impl Bag<[u8;2]>"),
        src.replace("impl<T> Bag<T>", "impl<T> Bag<T> where T: Extra"),
    ] {
        fs::write(&library, &variant).unwrap();
        assert!(!bound(), "{variant}");
    }
    fs::write(&library, src).unwrap();
    assert!(bound());
    for variant in [
        test.replace("crate::{other, Bag}", "external::Bag"),
        test.replace("crate::{other, Bag}", "crate::nested::Bag"),
        test.replace("crate::{other, Bag}", "crate::*"),
        test.replace("use crate", "#[cfg(feature = \"x\")] use crate"),
        test.replace("use crate", "use other::Data as Bag; use crate"),
        test.replace("use crate", "use other::*; use crate"),
        test.replace("use crate", "struct Bag; use crate"),
        test.replace("Bag::new()", "Other::new()"),
        test.replace("Bag<[u8;4]>", "Other<[u8;4]>"),
        test.replace("let mut", "let"),
        test.replace("b.reserve(1)", "shadow!(); b.reserve(1)"),
        test.replace("b.reserve(1)", "let mut b = Other::new(); b.reserve(1)"),
    ] {
        fs::write(&caller, &variant).unwrap();
        assert!(!bound(), "{variant}");
    }
    fs::write(&caller, test.replace("crate::{other, Bag}", "crate::Bag")).unwrap();
    assert!(bound());
    for (file, code) in [
        (
            "other.rs",
            "impl<T> Trait for Bag<T> { fn reserve(&self, _: usize) {} }",
        ),
        ("main.rs", "mod child;"),
    ] {
        fs::write(dir.join(file), code).unwrap();
        assert!(!bound(), "{file}");
        fs::remove_file(dir.join(file)).unwrap();
        assert!(bound(), "{file}");
    }
    fs::remove_file(&library).unwrap();
    assert_ne!(facts.path("check", target, None).unwrap()["status"], "ok");
    fs::write(&library, src).unwrap();
    assert!(bound());
}

#[test]
fn direct_self_field_requires_unique_local_owner_type_and_method() {
    let dir = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = dir.path().join("lib.rs");
    let src = r#"struct Info<'a> { label: &'a str }
struct Other;
struct Entry<'a> { info: Info<'a> }
impl<'a> Info<'a> { fn level(&self) {} }
impl Other { fn level(&self) {} }
impl<'a> Entry<'a> {
    fn level(&self) { self.info.level(); }
    fn different(&self, e: &Entry) { e.info.level(); self.alt.info.level(); }
}
"#;
    fs::write(&file, src).unwrap();
    let facts =
        CodeFacts::open_with_lsp(dir.path(), state.path().join("db"), LspMode::Off).unwrap();
    let target = "method:lib.rs:level:4";
    let check = |expected: usize| {
        let res = impact(&facts, target);
        let edges = res["affected"].as_array().unwrap();
        assert_eq!(edges.len(), expected, "{edges:?}");
        if expected == 1 {
            assert_eq!(edges[0]["symbol"]["id"], "method:lib.rs:level:7");
            assert_eq!(edges[0]["witness"]["receiver_binding"], "rust_self_field");
            assert_eq!(edges[0]["witness"]["evidence"]["start_line"], 7);
        }
    };
    check(1);
    for changed in [
        src.replace("info: Info<'a>", "info: Other"),
        src.replace("info: Info<'a>", "other: Info<'a>"),
        src.replace("info: Info<'a>", "info: &'a Info<'a>"),
        src.replace("info: Info<'a>", "info: ext::Info<'a>"),
        src.replace("info: Info<'a>", "#[cfg(feature = \"x\")] info: Info<'a>"),
        src.replace("info: Info<'a>", "info: Other, info: Info<'a>"),
        src.replace("struct Other;", "struct Other; struct Info;"),
        src.replace("struct Other;", "struct Other; struct Entry;"),
        src.replace("impl<'a> Info<'a>", "impl Info<'static>"),
        src.replace("impl<'a> Info<'a>", "#[cfg(test)] impl<'a> Info<'a>"),
        src.replace(
            "impl<'a> Info<'a> { fn level(&self)",
            "impl<'a> Info<'a> { fn level(&mut self)",
        ),
        src.replace("impl<'a> Entry<'a>", "impl<'a> Trait for Entry<'a>"),
        src.replace("impl<'a> Entry<'a>", "impl<'a,Info> Entry<'a>"),
        src.replace("struct Entry<'a>", "struct Entry<'a,Info>"),
    ] {
        fs::write(&file, &changed).unwrap();
        check(0);
    }
    fs::write(&file, src).unwrap();
    check(1);
    let extra = dir.path().join("other.rs");
    fs::write(&extra, "impl Trait for Info<'_> { fn level(&self) {} }").unwrap();
    check(0);
    fs::remove_file(extra).unwrap();
    check(1);
    fs::write(&file, src.replace("<'a>", "").replace("&'a str", "u32")).unwrap();
    check(1);
}
