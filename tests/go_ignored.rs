use std::fs;

use codefacts::{lsp::LspMode, service::CodeFacts};
use tempfile::tempdir;

fn targets(f: &CodeFacts, caller: &str, file: &str) -> Vec<String> {
    let row = f.expand(caller, Some(file), Some(50)).unwrap();
    assert_eq!(row["status"], "ok", "{row}");
    let mut ids = Vec::new();
    for e in row["callees"].as_array().unwrap() {
        if e["evidence"]["confidence"] == "static" {
            ids.push(e["to"]["id"].as_str().unwrap().to_owned());
        }
    }
    ids.sort();
    ids
}

#[test]
fn ignored_go_filenames_leave_package_calls_and_navigation_intact() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let db = state.path().join("index");
    let put = |name: &str, s: &str| fs::write(root.path().join(name), s).unwrap();
    let open = || CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    let decls="package app\ntype Client struct{}\nfunc (Client) Send() {}\nfunc factory() Client {return Client{}}\nfunc _go(){}\n";
    put("real.go", decls);
    put(
        "other.go",
        "package app\ntype Decoy struct{}\nfunc (Decoy) Send() {}\n",
    );
    put(
        "live.go",
        "package app\nfunc Active(c Client){ c.Send(); _go() }\nfunc Via() {factory().Send()}\n",
    );
    put(
        "live_test.go",
        "package app\nfunc TestActive(c Client) {c.Send()}\n",
    );
    let backup = root.path().join("_draft.go");
    put(
        "_draft.go",
        &format!(
            "{decls}func OnlyHere() {{_go()}}\nfunc Offline(c Client){{c.Send(); OnlyHere()}}\n"
        ),
    );
    let check = |f: &CodeFacts| {
        assert_eq!(f.refresh().unwrap().status, "fresh");
        assert_eq!(
            targets(f, "Active", "live.go"),
            ["function:real.go:_go:5", "method:real.go:Send:3"]
        );
        assert_eq!(
            targets(f, "Via", "live.go"),
            ["function:real.go:factory:4", "method:real.go:Send:3"]
        );
        assert_eq!(
            targets(f, "TestActive", "live_test.go"),
            ["method:real.go:Send:3"]
        );
    };
    let f = open();
    check(&f);
    let file = f.outline("_draft.go", Some(50)).unwrap();
    assert!(file["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["name"] == "OnlyHere"));
    assert!(targets(&f, "Offline", "_draft.go").is_empty());
    let page = f.expand("OnlyHere", Some("_draft.go"), None).unwrap();
    assert_eq!(page["source"]["status"], "ok");
    assert!(page["source"]["text"]
        .as_str()
        .unwrap()
        .contains("func OnlyHere"));
    drop(f);
    let f = open();
    check(&f);
    let visible = root.path().join("draft.go");
    fs::rename(&backup, &visible).unwrap();
    assert!(targets(&f, "Active", "live.go").is_empty());
    assert!(targets(&f, "Via", "live.go").is_empty());
    fs::rename(&visible, &backup).unwrap();
    check(&f);
    fs::remove_file(&backup).unwrap();
    check(&f);
    put("x_linux.go", decls);
    assert!(targets(&f, "Active", "live.go").is_empty());
    fs::remove_file(root.path().join("x_linux.go")).unwrap();
    check(&f);
    put("opt.go", &format!("//go:build custom\n\n{decls}"));
    let active = targets(&f, "Active", "live.go");
    assert!(active.is_empty(), "{active:?}");
    let via = targets(&f, "Via", "live.go");
    assert!(via.is_empty(), "{via:?}");
    fs::remove_file(root.path().join("opt.go")).unwrap();
    check(&f);
    put("_opt.go", &format!("//go:build custom\n\n{decls}"));
    check(&f);
}

#[test]
fn an_ignored_file_cannot_supply_package_proof_or_a_module_owner() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let write = |p: &str, s: &str| fs::write(root.path().join(p), s).unwrap();
    fs::create_dir(root.path().join("wire")).unwrap();
    write("go.mod", "module example.org/server\n");
    write(
        "main.go",
        r#"package server
import "example.org/server/wire"
type Manager struct { socket wire.Link }
func (m *Manager) Run(){ m.socket.Send(); hidden() }
"#,
    );
    write("_local.go", "package server\nfunc hidden(){}\n");
    let code = "package wire\ntype Link struct{}\nfunc (Link) Send(){}\n";
    write("wire/_dev.go", code);
    let f =
        CodeFacts::open_with_lsp(root.path(), state.path().join("index"), LspMode::Off).unwrap();
    assert!(targets(&f, "Run", "main.go").is_empty());
    write("wire/live.go", code);
    assert_eq!(
        targets(&f, "Run", "main.go"),
        ["method:wire/live.go:Send:3"]
    );
    write("wire/test.go", code);
    assert!(targets(&f, "Run", "main.go").is_empty());
}
