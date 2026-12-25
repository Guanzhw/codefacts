use std::fs;

use codefacts::{
    lsp::LspMode,
    service::{CodeFacts, ImpactOptions},
};
use tempfile::tempdir;

#[test]
fn only_the_declared_receiver_and_named_result_bind_to_the_local_method() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let file = root.path().join("box.go");
    let source = r#"package box
type Box[T any] struct {}
type Other struct {}
func (Other) Post() {}
func (*Box[T]) Post() {}
func (b Box[U]) Send(other Other) { b.Post(); other.Post() }
func Make[T any]() (r *Box[T], err error) {
    r = &Box[T]{}
    if err == nil { r.Post() }
    return
}
"#;
    fs::write(&file, source).unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let target = "method:box.go:Post:5";
    let sibling = "method:box.go:Post:4";
    let check = || {
        let calls = f.expand("Send", None, Some(16)).unwrap();
        let edges = calls["callees"].as_array().unwrap();
        let exact = edges
            .iter()
            .filter(|e| e["evidence"]["confidence"] == "static")
            .collect::<Vec<_>>();
        assert_eq!(exact.len(), 1, "{edges:?}");
        assert_eq!(exact[0]["to"]["id"], target);
        assert_eq!(exact[0]["receiver_binding"], "go_receiver");
        assert!(edges.iter().any(|e| e["to"]["id"] == target
            && e["evidence"]["confidence"] == "heuristic"
            && e.get("receiver_binding").is_none()));
        assert_eq!(
            f.path("Send", sibling, None).unwrap()["status"],
            "no_static_path"
        );
        assert_eq!(f.path("Send", target, None).unwrap()["status"], "ok");
        let impact = f
            .impact(ImpactOptions {
                symbol: target,
                file_path: None,
                max_depth: Some(1),
                limit: Some(10),
            })
            .unwrap();
        let affected = impact["affected"].as_array().unwrap();
        assert_eq!(affected.len(), 2, "{impact}");
        for (name, line, proof) in [("Send", 6, "go_receiver"), ("Make", 9, "go_named_result")] {
            let witness = &affected
                .iter()
                .find(|e| e["symbol"]["name"] == name)
                .unwrap()["witness"];
            assert_eq!(witness["evidence"]["start_line"], line);
            assert_eq!(witness["receiver_binding"], proof);
        }
    };
    check();
    let other = root.path().join("sibling.go");
    fs::write(
        &other,
        "package box\ntype Alt struct {}\nfunc (a Alt) Post() {}\n",
    )
    .unwrap();
    check();
    fs::remove_file(other).unwrap();
    check();
    fs::write(
        &file,
        source.replace("func (*Box[T]) Post()", "func (o Other) Missing()"),
    )
    .unwrap();
    assert_eq!(
        f.path("Send", sibling, None).unwrap()["status"],
        "no_static_path"
    );
    fs::write(&file, source).unwrap();
    check();
}

#[test]
fn shadows_aliases_fields_and_unknown_dispatch_stay_unconfirmed() {
    for body in [
        "func (b Box) Run() { { b := Other{}; b.Post() } }",
        "func (b Box) Run() { if b := (Other{}); true { b.Post() } }",
        "func (b Box) Run() { { var b Other; b.Post() } }",
        "func (b Box) Run() { for _, b := range []Other{} { b.Post() } }",
        "func (b Box) Run(x any) { switch b := x.(type) { case Other: b.Post() } }",
        "func (b Box) Run(ch chan Other) { select { case b := <-ch: b.Post() } }",
        "func (b Box) Run() { (func(b Other) { b.Post() })(Other{}) }",
        "func (b Box) Run() { b.inner.Post() }",
        "func (b Box) Run() { b = makeBox(); b.Post() }",
        "func (b Box) Run() { (b) = makeBox(); b.Post() }",
        "func Run[Box interface { Post() }]() (b Box) { b.Post(); return }",
        "func Run() (b *Box) { b = newBox(); b.Post(); return }",
        "func Run(x interface { Post() }) { x.Post() }",
        "func Run() { b := unknown(); b.Post() }",
        "func Run() { type Box Other; b := Box{}; b.Post() }",
        "func (b Box) Run() { b.Post() }\nfunc (*Box) Post() {}",
    ] {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        fs::write(root.path().join("box.go"),format!("package box\ntype Box struct {{ inner Other }}\ntype Other struct {{}}\nfunc (b Box) Post() {{}}\n{body}\n")).unwrap();
        let f =
            CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
        let result = f.expand("Run", None, Some(20)).unwrap();
        let sites = result["callees"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["to"]["name"] == "Post")
            .collect::<Vec<_>>();
        assert!(!sites.is_empty(), "{body}: {result}");
        assert!(
            sites
                .iter()
                .all(|e| e["evidence"]["confidence"] == "heuristic"
                    && e.get("receiver_binding").is_none()),
            "{body}: {sites:?}"
        );
        assert_eq!(
            f.path("Run", "method:box.go:Post:4", None).unwrap()["status"],
            "no_static_path",
            "{body}"
        );
    }
}

#[test]
fn package_factory_selects_its_first_return_and_rebinds_unchanged_callers() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let db = state.path().join("db");
    let caller = root.path().join("caller.go");
    let targets = root.path().join("box.go");
    let factory = root.path().join("factory.go");
    let new = "package box\nfunc New[T any](v T) (r *Box[T], err error) { return }\n";
    fs::write(
        &caller,
        "package box\nfunc Use(){ b, _ := New(1); b.Post() }\n",
    )
    .unwrap();
    fs::write(&targets,"package box\ntype Box[T any] struct {}\ntype Alt struct {}\nfunc (*Box[T]) Post() {}\nfunc (*Alt) Post() {}\n").unwrap();
    let check = |want: Option<&str>| {
        let f = CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
        let result = f.expand("Use", None, Some(50)).unwrap();
        let edges = result["callees"].as_array().unwrap();
        let exact = edges
            .iter()
            .filter(|e| e["to"]["name"] == "Post" && e["evidence"]["confidence"] == "static")
            .collect::<Vec<_>>();
        assert_eq!(exact.len(), usize::from(want.is_some()), "{edges:?}");
        if let Some(target) = want {
            assert_eq!(exact[0]["to"]["id"], target);
            assert_eq!(exact[0]["receiver_binding"], "go_factory");
        }
    };
    let good = Some("method:box.go:Post:4");
    check(None);
    fs::write(&factory, new).unwrap();
    check(good);
    fs::write(&factory, new.replace("*Box[T]", "*Alt")).unwrap();
    check(Some("method:box.go:Post:5"));
    fs::write(&factory, new).unwrap();
    let duplicate = root.path().join("conflict.go");
    fs::write(&duplicate, "package box\nfunc New(){ }\n").unwrap();
    check(None);
    fs::remove_file(duplicate).unwrap();
    check(good);
    fs::remove_file(&factory).unwrap();
    check(None);
    for variant in ["factory_test.go", "factory_linux.go", "sub/factory.go"] {
        let path = root.path().join(variant);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, new).unwrap();
        check(None);
        fs::remove_file(path).unwrap();
    }
    for decl in [
        new.replace("package box", "package other"),
        format!("//go:build opt\n\n{new}"),
        new.replace("T any", "T, Box any"),
        new.replace("*Box[T]", "*ext.Box[T]"),
        new.replace(", err error", ""),
    ] {
        fs::write(&factory, decl).unwrap();
        check(None);
    }
    fs::write(&factory, new).unwrap();
    fs::write(
        &caller,
        "package box\nimport . \"other\"\nfunc Use(){ b, _ := New(1); b.Post() }\n",
    )
    .unwrap();
    check(None);
    let callback =
        "package box\nfunc Use(){ b, _ := New(1); func(b *Alt) { b.Post() }(nil); _ = b }\n";
    fs::write(&caller, callback).unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    let page = f.expand("Use", None, Some(50)).unwrap();
    let post: Vec<_> = page["callees"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|x| x["to"]["name"] == "Post")
        .collect();
    assert_eq!(post.len(), 1);
    assert_eq!(post[0]["to"]["id"], "method:box.go:Post:5");
    assert_eq!(post[0]["receiver_binding"], "go_parameter");
    assert_eq!(post[0]["evidence"]["confidence"], "static");
    for body in [
        "func Use(New func() (*Alt,error)){ b, _ := New(); b.Post() }",
        "func Use(){ New := mock; b, _ := New(1); b.Post() }",
        "func Use(){ b, _ := New(1); b = other; b.Post() }",
        "func Use(){ b, _ := New(1); { b := other; b.Post() } }",
        "func Use(){ b, _ := ext.New(1); b.Post() }",
        "func Use(){ _, b := New(1); b.Post() }",
    ] {
        fs::write(&caller, format!("package box\n{body}\n")).unwrap();
        check(None);
    }
}

#[test]
fn factory_binding_separates_callback_parameters_but_rejects_captured_writes() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let db = state.path().join("db");
    let caller = root.path().join("use_test.go");
    fs::write(
        root.path().join("make.go"),
        r#"package worker
type Client struct{}
type Message struct{}
func Make() *Client { return &Client{} }
func (*Client) Handle() {}
func (*Message) Handle() {}
"#,
    )
    .unwrap();
    let check = |body: &str, expected: bool| {
        fs::write(
            &caller,
            format!("package worker\nfunc TestDispatch() {{\n{body}\n}}\n"),
        )
        .unwrap();
        let f = CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
        let page = f.expand("TestDispatch", None, Some(50)).unwrap();
        let exact = page["callees"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["to"]["name"] == "Handle" && e["evidence"]["confidence"] == "static")
            .collect::<Vec<_>>();
        let typed_callback = body.contains("func(c *Message)");
        let allocated = body.contains("new(Message)");
        let callback = exact
            .iter()
            .filter(|e| e["to"]["id"] == "method:make.go:Handle:6")
            .collect::<Vec<_>>();
        assert_eq!(callback.len(), usize::from(typed_callback || allocated));
        if allocated {
            assert_eq!(callback[0]["receiver_binding"], "go_new");
        }
        if typed_callback {
            assert_eq!(callback[0]["receiver_binding"], "go_parameter");
        }
        let exact = exact
            .into_iter()
            .filter(|e| e["to"]["id"] != "method:make.go:Handle:6")
            .collect::<Vec<_>>();
        assert_eq!(exact.len(), usize::from(expected), "{body}: {exact:?}");
        if expected {
            assert_eq!(exact[0]["to"]["id"], "method:make.go:Handle:5");
            assert_eq!(exact[0]["receiver_binding"], "go_factory");
        }
    };
    check(
        "callback := func(c *Message) { c.Handle() }; c := Make(); callback(nil); c.Handle()",
        true,
    );
    check(
        "c := Make(); func(Make func() *Message) { _ = Make() }(nil); c.Handle()",
        true,
    );
    check(
        "c := Make(); func(c *Message) { c.Handle() }(nil); _ = c",
        false,
    );
    check("c := Make(); func() { c = nil }(); c.Handle()", false);
    check(
        "c := Make(); func(Make int) { c = nil }(1); c.Handle()",
        false,
    );
    check(
        "Make := func() *Message { return nil }; c := Make(); c.Handle()",
        false,
    );
    check(
        "c := Make(); { c := new(Message); c.Handle() }; _ = c",
        false,
    );
}
