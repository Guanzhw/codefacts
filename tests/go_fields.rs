use codefacts::{
    lsp::LspMode,
    service::{CodeFacts, ImpactOptions},
};
use std::fs;
use tempfile::tempdir;

#[test]
fn qualified_field_requires_local_module_and_unique_concrete_receiver() {
    let dir = tempdir().unwrap();
    let state = tempdir().unwrap();
    let manifest = dir.path().join("go.mod");
    fs::write(&manifest, "module example.org/lib\n").unwrap();
    let pkg = dir.path().join("wire");
    fs::create_dir(&pkg).unwrap();
    let target = pkg.join("rpc.go");
    let rpc = "package wire\ntype Conn[T any] struct{}\nfunc (c *Conn[T]) Send() {}\n";
    fs::write(&target, rpc).unwrap();
    let caller = dir.path().join("caller.go");
    let contents = r#"package main
import link "example.org/lib/wire"
type Client[T any] struct { channel *link.Conn[T] }
func (c *Client[K]) Send() { c.channel.Send() }
func (c *Client[K]) Other() { if c := other(); true { c.channel.Send() } }
func (c *Client[K]) Indirect(other any) { other.channel.Send() }
"#;
    fs::write(&caller, contents).unwrap();
    let f = CodeFacts::open_with_lsp(dir.path(), state.path().join("index"), LspMode::Off).unwrap();
    let check = |want: bool| {
        let out = f
            .impact(ImpactOptions {
                symbol: "method:wire/rpc.go:Send:3",
                file_path: None,
                max_depth: Some(1),
                limit: Some(20),
            })
            .unwrap();
        let rows = out["affected"].as_array().unwrap();
        assert_eq!(rows.len(), usize::from(want), "{out}");
        if want {
            assert_eq!(rows[0]["witness"]["receiver_binding"], "go_imported_field");
            assert_eq!(rows[0]["witness"]["evidence"]["start_line"], 4);
        }
    };
    check(true);
    let missing = pkg.join("other.go");
    fs::write(&missing, [0xff]).unwrap();
    check(false);
    fs::rename(&missing, pkg.join("other_test.go")).unwrap();
    check(true);
    fs::write(&target, [0xff]).unwrap();
    check(false);
    fs::write(&target, rpc).unwrap();
    check(true);
    let unrelated = dir.path().join("unrelated");
    fs::create_dir(&unrelated).unwrap();
    fs::write(unrelated.join("go.mod"), "module example.org/another\n").unwrap();
    fs::write(unrelated.join("doc.go"), "package unrelated\n").unwrap();
    check(true);
    fs::write(&manifest, "module example.org/alt\n").unwrap();
    check(false);
    fs::write(&manifest, "module example.org/lib\n").unwrap();
    check(true);
    fs::write(pkg.join("go.mod"), "module example.org/different\n").unwrap();
    check(false);
    fs::remove_file(pkg.join("go.mod")).unwrap();
    check(true);
    for change in [
        rpc.replace("Conn[T])", "Other[T])"),
        rpc.replace("struct{}", "interface{}"),
        rpc.replace("type Conn", "type Other"),
    ] {
        fs::write(&target, change).unwrap();
        check(false);
    }
    fs::write(&target, rpc).unwrap();
    check(true);
    for change in [
        contents.replace("example.org", "foreign.org"),
        contents.replace("channel *link.Conn[T]", "channel any"),
        contents.replace("channel *link.Conn[T]", "channel *link.Other[T]"),
    ] {
        fs::write(&caller, change).unwrap();
        check(false);
    }
    fs::write(&caller, contents).unwrap();
    check(true);
    fs::remove_file(manifest).unwrap();
    check(false);
}
