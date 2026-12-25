//! Qualified selectors describe declarations. Selection alone cannot confirm a receiver.
use codefacts::{
    lsp::LspMode,
    service::{CodeFacts, ImpactOptions},
};
use std::fs;
use tempfile::tempdir;

fn check(facts: &CodeFacts, symbol: &str, file: Option<&str>, expected: &str) -> serde_json::Value {
    let impact = facts
        .impact(ImpactOptions {
            symbol,
            file_path: file,
            max_depth: Some(1),
            limit: Some(1),
        })
        .unwrap();
    let expand = facts.expand(symbol, file, Some(1)).unwrap();
    assert_eq!(impact["status"], expected, "{symbol}: {impact}");
    assert_eq!(expand["status"], expected, "{symbol}: {expand}");
    if expected == "ok" {
        assert!(expand["definition"]["id"].is_string());
        assert_eq!(expand["definition"]["id"], impact["definition"]["id"]);
        if let Some(path) = file {
            assert_eq!(expand["definition"]["evidence"]["file_path"], path);
        }
    }
    expand
}

#[test]
fn selectors_keep_owner_file_and_exact_identity_across_languages() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::write(root.path().join("box.go"),"package p\ntype Box[T any] struct{}\ntype Other struct{}\ntype Wrapper struct{ Other }\nfunc (p *Box[T]) Get(){}\nfunc (Other) Get(){}\n").unwrap();
    for path in ["a.ts", "b.js", "c.tsx", "d.jsx"] {
        fs::write(
            root.path().join(path),
            "class Other {Get(){}} class Box {Get(){}} class Wrapper extends Other {}",
        )
        .unwrap();
    }
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    check(&facts, "Box.Get", None, "ambiguous");
    for path in ["box.go", "a.ts", "b.js", "c.tsx", "d.jsx"] {
        check(&facts, "Get", Some(path), "ambiguous");
        let a = check(&facts, "Box.Get", Some(path), "ok");
        let b = check(&facts, "Other.Get", Some(path), "ok");
        let id = a["definition"]["id"].as_str().unwrap();
        assert_ne!(b["definition"]["id"], id);
        assert_eq!(check(&facts, id, None, "ok")["definition"]["id"], id);
        for missing in [
            "Wrapper.Get",
            "NotBox.Get",
            "box.Get",
            "Box[T].Get",
            "Box.Missing",
        ] {
            check(&facts, missing, Some(path), "not_found");
        }
    }
    check(&facts, "Box.Get", Some("missing.go"), "not_found");
}

#[test]
fn receiver_rename_with_restored_timestamp_updates_lookup_on_disk() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = root.path().join("get.go");
    let source = "package p\ntype Old struct{}\ntype New struct{}\nfunc (r Old) Get(){}\n";
    fs::write(&path, source).unwrap();
    let open =
        || CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let facts = open();
    check(&facts, "Old.Get", None, "ok");
    let time = path.metadata().unwrap().modified().unwrap();
    fs::write(&path, source.replace("r Old", "r New")).unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(time)
        .unwrap();
    check(&facts, "Old.Get", None, "not_found");
    check(&facts, "New.Get", None, "ok");
    drop(facts);
    let reopened = open();
    check(&reopened, "Old.Get", None, "not_found");
    check(&reopened, "New.Get", None, "ok");
}
