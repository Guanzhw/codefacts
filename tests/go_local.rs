use std::fs;

use codefacts::{lsp::LspMode, service::CodeFacts};
use tempfile::{tempdir, TempDir};

const LEFT: &str = "method:types.go:Send:5";
const RIGHT: &str = "method:types.go:Send:6";
const DECOY: &str = "method:types.go:Send:7";
const TYPES: &str = r#"package mail
type Left struct{}
type Right struct{}
type Decoy struct{}
func (Left) Send() {}
func (Right) Send() {}
func (Decoy) Send() {}
type Sender interface { Send() }
"#;

struct Repo {
    root: TempDir,
    state: TempDir,
}

impl Repo {
    fn new(caller: &str) -> Self {
        let repo = Self {
            root: tempdir().unwrap(),
            state: tempdir().unwrap(),
        };
        repo.put("types.go", TYPES);
        repo.put("use.go", caller);
        repo
    }

    fn put(&self, name: &str, source: &str) {
        fs::write(self.root.path().join(name), source).unwrap();
    }

    fn open(&self) -> CodeFacts {
        let db = self.state.path().join("index");
        CodeFacts::open_with_lsp(self.root.path(), db, LspMode::Off).unwrap()
    }
}

// Check the complete multiset of confirmed Send tokens, including duplicate targets.
fn check(f: &CodeFacts, name: &str, expected: &[(&str, &str)]) {
    let page = f.expand(name, None, Some(50)).unwrap();
    assert_eq!(page["status"], "ok", "{page}");
    let mut actual = Vec::new();
    for edge in page["callees"].as_array().unwrap() {
        if edge["to"]["name"] != "Send" {
            continue;
        }
        if edge["evidence"]["confidence"] != "static" {
            assert!(edge["receiver_binding"].is_null(), "{edge}");
            continue;
        }
        let binding = edge["receiver_binding"].as_str().unwrap_or_default();
        assert!(!binding.is_empty(), "{edge}");
        let position = edge["call_position"].as_str().unwrap();
        let (line, _) = position.split_once(':').unwrap();
        assert_eq!(edge["evidence"]["start_line"], line.parse::<u32>().unwrap());
        actual.push((position, edge["to"]["id"].as_str().unwrap()));
    }
    let mut expected = expected.to_vec();
    expected.sort_unstable();
    actual.sort_unstable();
    assert_eq!(actual, expected, "{name}: {page}");
}

#[test]
fn same_line_receiver_tokens_do_not_leak_to_interfaces_or_namesakes() {
    let repo = Repo::new(
        r#"package mail
func Mix(a *Left, b Right, c Sender) {
    a.Send(); c.Send(); b.Send(); a.Send()
}
func Local(x any) {
    l := &Left{}; l.Send()
    r := x.(Right); r.Send()
}
func Shadow() { type Left struct{ Send func() }; a := Left{}; a.Send() }
func Generic[Left Sender](x Left) { x.Send() }
func Dynamic(x Sender) { x.Send() }
"#,
    );
    let f = repo.open();
    check(&f, "Mix", &[("3:6", LEFT), ("3:26", RIGHT), ("3:36", LEFT)]);
    check(&f, "Local", &[("6:20", LEFT), ("7:22", RIGHT)]);
    for name in ["Shadow", "Generic", "Dynamic"] {
        check(&f, name, &[]);
    }
    for (caller, target) in [("Mix", DECOY), ("Dynamic", LEFT)] {
        let path = f.path(caller, target, None).unwrap();
        assert_eq!(path["status"], "no_static_path", "{path}");
    }
}

#[test]
fn field_and_result_edits_rebind_untouched_calls_across_reopen() {
    let repo = Repo::new(
        r#"package mail
func (b *Box) Dispatch() {
    b.child.Send()
    y := b.Next(); y.Send()
    z := Build(); z.Send()
}
"#,
    );
    let defs = r#"package mail
type Box struct { child Left }
func (b *Box) Next() *Left { return &b.child }
func (Decoy) Next() *Decoy { return &Decoy{} }
func Build() Left { return Left{} }
"#;
    let verify = |f: &CodeFacts, child, factory| {
        check(
            f,
            "Dispatch",
            &[("3:12", child), ("4:21", child), ("5:20", factory)],
        );
    };
    repo.put("box.go", defs);
    let f = repo.open();
    verify(&f, LEFT, LEFT);
    let changed = defs.replacen("Left", "Right", 2);
    repo.put("box.go", &changed);
    verify(&f, RIGHT, LEFT);
    drop(f);
    repo.put("box.go", &changed.replace("Left", "Right"));
    verify(&repo.open(), RIGHT, RIGHT);
    repo.put("box.go", defs);
    verify(&repo.open(), LEFT, LEFT);
}

#[test]
fn promotion_yields_to_an_explicit_method_or_callable_field() {
    let repo = Repo::new("package mail\nfunc Relay(w Wrapper) {\n    w.Send()\n}\n");
    let wrapper = "package mail\ntype Wrapper struct { Left }\n";
    let own = "method:wrapper.go:Send:3";
    repo.put("wrapper.go", wrapper);
    let f = repo.open();
    check(&f, "Relay", &[("3:6", LEFT)]);
    repo.put(
        "wrapper.go",
        &format!("{wrapper}func (Wrapper) Send() {{}}\n"),
    );
    check(&f, "Relay", &[("3:6", own)]);
    repo.put("wrapper.go", &wrapper.replace("Left", "Left; Send func()"));
    check(&f, "Relay", &[]);
    repo.put("wrapper.go", wrapper);
    check(&f, "Relay", &[("3:6", LEFT)]);
    drop(f);
    repo.put("types.go", &TYPES.replace("(Left) Send", "(Left) Save"));
    check(&repo.open(), "Relay", &[]);
    repo.put("types.go", TYPES);
    check(&repo.open(), "Relay", &[("3:6", LEFT)]);
}

#[test]
fn promotion_checks_every_path_at_the_first_matching_depth() {
    let repo = Repo::new("package mail\nfunc Relay(w Wrapper) {\n    w.Send()\n}\n");
    let f = repo.open();
    for (members, want) in [
        ("*Left; Empty", Some(LEFT)),
        ("Empty; *Right", Some(RIGHT)),
        ("ViaLeft; Empty", Some(LEFT)),
        ("ViaLeft; Right", Some(RIGHT)),
        ("ViaLeft; ViaRight", None),
        ("ViaLeft; AnotherLeft", None),
        ("*Left; Right", None),
        ("*Left; Sender", None),
        ("*Left; Unknown", None),
        ("*Left; Alias", None),
        ("*Left; Field", None),
        ("ViaLeft; Field", None),
        ("*Wrapper", None),
        ("*Left; *Wrapper", Some(LEFT)),
    ] {
        repo.put(
            "wrapper.go",
            &format!(
                r#"package mail
type Empty struct{{}}
type ViaLeft struct{{ *Left }}
type ViaRight struct{{ Right }}
type AnotherLeft struct{{ Left }}
type Alias = Right
type Field struct{{ Send func() }}
type Wrapper struct{{ {members} }}
"#
            ),
        );
        check(
            &f,
            "Relay",
            &want.map(|id| ("3:6", id)).into_iter().collect::<Vec<_>>(),
        );
    }
    repo.put("other.go", "package mail\nfunc (Empty) Send() {}\n");
    repo.put(
        "wrapper.go",
        "package mail\ntype Empty struct{}\ntype Wrapper struct { *Left; Empty }\n",
    );
    check(&f, "Relay", &[]);
    repo.put("other.go", "package mail\nfunc (Empty) Save() {}\n");
    check(&repo.open(), "Relay", &[("3:6", LEFT)]);
}

#[test]
fn method_visibility_depends_on_package_build_and_caller_kind() {
    let repo = Repo::new("package mail\nfunc Prod(x Client) {\n    x.Send()\n}\n");
    repo.put("client.go", "package mail\ntype Client struct{}\n");
    repo.put(
        "use_test.go",
        "package mail\nfunc Probe(x Client) {\n    x.Send()\n}\n",
    );
    let method = "package mail\nfunc (Client) Send() {}\n";
    let f = repo.open();
    repo.put("send.go", method);
    for name in ["Prod", "Probe"] {
        check(&f, name, &[("3:6", "method:send.go:Send:2")]);
    }
    for bad in [
        method.replace("package mail", "package other"),
        format!("//go:build optional\n\n{method}"),
    ] {
        repo.put("send.go", &bad);
        check(&f, "Prod", &[]);
    }
    fs::remove_file(repo.root.path().join("send.go")).unwrap();
    repo.put("send_linux.go", method);
    check(&f, "Prod", &[]);
    fs::remove_file(repo.root.path().join("send_linux.go")).unwrap();
    repo.put("send_test.go", method);
    check(&f, "Prod", &[]);
    repo.put("use.go", "package mail\n");
    check(&f, "Probe", &[("3:6", "method:send_test.go:Send:2")]);
}

#[test]
fn opaque_or_shadowed_origins_do_not_fall_through_to_an_outer_method() {
    let repo = Repo::new(
        r#"package mail
func Group(x Left) { { var (x Right; y = x); y.Send() } }
func Label(x Left, again bool) { { L: x := Right{}; x.Send(); if again {goto L} } }
func Reuse(x Sender) { x,b := Left{},true; _=b; x.Send() }
func Shadowed(x Left, c chan Right) { select { case x := <-c: x.Send() } }
func Chosen(x Left, val any) { switch x := val.(type) {case Right: x.Send()} }
func Variadic(x ...Sender) { x[0].Send() }
func Mixed(x Sender) { x.Send() }
"#,
    );
    let f = repo.open();
    for name in ["Group", "Reuse", "Shadowed", "Chosen", "Variadic", "Mixed"] {
        check(&f, name, &[])
    }
    let label = f.expand("Label", None, Some(20)).unwrap();
    for c in label["callees"].as_array().unwrap() {
        if c["evidence"]["confidence"] == "static" {
            assert_eq!(c["to"]["id"], RIGHT);
        }
    }
}
#[test]
fn build_gated_or_aliased_overrides_revoke_promotion() {
    let repo = Repo::new("package mail\nfunc Use(x Box){x.Send()}\n");
    repo.put("box.go", "package mail\ntype Box struct{Left}\n");
    let f = repo.open();
    check(&f, "Use", &[("2:18", LEFT)]);
    for alt in [
        "//go:build linux\n\npackage mail\nfunc (Box) Send(){}\n",
        "package mail\ntype Alias = Box\nfunc (Alias) Send(){}\n",
    ] {
        repo.put("override.go", alt);
        check(&f, "Use", &[]);
        fs::remove_file(repo.root.path().join("override.go")).unwrap();
        check(&f, "Use", &[("2:18", LEFT)]);
    }
    repo.put(
        "override.go",
        "package mail\nfunc (/*doc*/ b Box) Send(){}\n",
    );
    check(
        &repo.open(),
        "Use",
        &[("2:18", "method:override.go:Send:2")],
    );
}

#[test]
fn allocation_and_method_results_use_the_named_type_only_when_unshadowed() {
    let repo = Repo::new(
        r#"package mail
func (v *Left) Next() *Right { return &Right{} }
func Allocate() {
    new(Left).Send()
    new(Left).Next().Send()
    v := new(Right)
    v.Send()
}
func Hidden(new func(int) Sender, Left int) { new(Left).Send() }
func Unknown() { new(Sender).Send() }
func Other() { type Left struct { Send func() }; new(Left).Send() }
"#,
    );
    let f = repo.open();
    check(
        &f,
        "Allocate",
        &[("4:14", LEFT), ("5:21", RIGHT), ("7:6", RIGHT)],
    );
    for caller in ["Hidden", "Unknown", "Other"] {
        check(&f, caller, &[]);
    }
    // A build-constrained competing declaration also prevents a global proof.
    repo.put(
        "alt.go",
        "//go:build special\n\npackage mail\nvar new = alternative\n",
    );
    check(&f, "Allocate", &[]);
    fs::remove_file(repo.root.path().join("alt.go")).unwrap();
    check(
        &f,
        "Allocate",
        &[("4:14", LEFT), ("5:21", RIGHT), ("7:6", RIGHT)],
    );
}

#[test]
fn concrete_file_variables_survive_copies_but_never_interface_or_callback_shadowing() {
    let repo = Repo::new(
        r#"package mail
var origin = &Left{}
var unproved Sender = &Left{}
func SendAll(){
    origin.Send()
    copy := origin
    copy.Send()
    unproved.Send()
    func(origin Sender) { origin.Send() }(origin)
}
func Copy(){ origin := origin; origin.Send() }
func Disguise(){ origin := makeSender(); origin.Send() }
"#,
    );
    let f = repo.open();
    check(&f, "SendAll", &[("5:11", LEFT), ("7:9", LEFT)]);
    check(&f, "Copy", &[("11:38", LEFT)]);
    check(&f, "Disguise", &[]);
}

#[test]
fn reused_case_binding_stays_dynamic_after_short_declaration() {
    let repo = Repo::new(
        r#"package mail
var source = &Left{}
func swap(p *Sender) { *p = Right{} }
func FromChannel(c chan Sender) {
    select {
    case x := <-c:
        x, ok := new(Left), true
        _ = ok
        swap(&x)
        x.Send()
    }
}
func FromSwitch(v any) {
    switch x := v.(type) {
    case Sender:
        x, ok := source, true
        _ = ok
        swap(&x)
        x.Send()
    }
}
"#,
    );
    let f = repo.open();
    check(&f, "FromChannel", &[]);
    check(&f, "FromSwitch", &[]);
}

#[test]
fn named_scalars_and_variadic_elements_require_a_concrete_declared_type() {
    let repo = Repo::new(
        r#"package mail
type Record struct { Field Count }
func Use(row Record, xs ...*Count) {
    row.Field.Send()
    xs[0].Send()
    for _, x := range xs { x.Send() }
}
func Unknown(xs ...Sender) { xs[0].Send() }
func Variadic(xs ...Left) { xs.Send() }
"#,
    );
    let file = "package mail\ntype Count int64\nfunc (Count) Send() {}\n";
    repo.put("count.go", file);
    let f = repo.open();
    let id = "method:count.go:Send:3";
    let all = [("4:14", id), ("5:10", id), ("6:29", id)];
    check(&f, "Use", &all);
    check(&f, "Unknown", &[]);
    check(&f, "Variadic", &[]);
    for shadow in [
        "package mail\ntype int64 interface { Send() }\n",
        "//go:build flag\npackage mail\ntype int64 = Sender\n",
    ] {
        repo.put("shadow.go", shadow);
        check(&f, "Use", &[]);
        repo.put("shadow.go", "package mail\n");
        check(&f, "Use", &all);
    }
    for opaque in [
        file.replace("int64", "Sender"),
        file.replace("int64", "= int64"),
        file.replace("package mail", "package mail\nimport int64 \"other\""),
    ] {
        repo.put("count.go", &opaque);
        check(&f, "Use", &[]);
    }
    repo.put("count.go", file);
    check(&repo.open(), "Use", &all);
}

#[test]
fn grouped_constants_do_not_escape_to_package_variables() {
    let repo = Repo::new(
        r#"package mail
import "unsafe"
type Label int
func (Label) Send() int { return 1 }
var chosen = &Left{}
func Probe() {
    const (
        chosen Label = 1
        size = unsafe.Sizeof(chosen.Send())
    )
}
"#,
    );
    check(&repo.open(), "Probe", &[]);
}

#[test]
fn package_variable_tracks_factory_edits_and_cannot_replace_a_local() {
    let repo = Repo::new(
        r#"package mail
func Exported(){ Default.Send() }
func Saved(){ local := Default; local.Send() }
func Hide(Default Sender){ Default.Send() }
func Nested(c Sender){ Default := c; Default.Send() }
func Dynamic(){ Uncertain.Send() }
"#,
    );
    repo.put(
        "state.go",
        "package mail\nvar Default = Build()\nvar Uncertain Sender = Build()\n",
    );
    let defs = "package mail\nfunc Build() Left { return Left{} }\n";
    repo.put("create.go", defs);
    let f = repo.open();
    check(&f, "Exported", &[("2:25", LEFT)]);
    check(&f, "Saved", &[("3:38", LEFT)]);
    for name in ["Hide", "Nested", "Dynamic"] {
        check(&f, name, &[]);
    }
    repo.put("create.go", &defs.replace("Left", "Right"));
    check(&f, "Exported", &[("2:25", RIGHT)]);
    drop(f);
    repo.put("state.go", "package mail\nvar Default Sender = Build()\n");
    let f = repo.open();
    check(&f, "Exported", &[]);
    repo.put("state.go", "package mail\nvar Default = &Left{}\n");
    check(&f, "Exported", &[("2:25", LEFT)]);
    fs::remove_file(repo.root.path().join("state.go")).unwrap();
    check(&f, "Exported", &[]);
}

#[test]
fn go_and_foreign_calls_do_not_bind_by_spelling_across_refreshes() {
    let repo = Repo::new("package mail\nfunc FromGo(c Left) { c.write(); ForeignOnly() }\n");
    repo.put("write.go", "package mail\nfunc (Left) write() {}\n");
    repo.put(
        "client.cpp",
        "void FromCpp() { write(1, 2, 3); }\nvoid ForeignOnly() {}\n",
    );
    let verify = |facts: &CodeFacts, has_cpp: bool| {
        for (caller, expected) in [
            ("FromCpp", has_cpp.then_some("library.cpp")),
            ("FromGo", Some("write.go")),
        ] {
            let page = facts.expand(caller, None, Some(20)).unwrap();
            assert_eq!(page["status"], "ok", "{page}");
            let mut files = Vec::new();
            for edge in page["callees"].as_array().unwrap() {
                if edge["evidence"]["confidence"] == "static" {
                    files.push(edge["to"]["evidence"]["file_path"].as_str().unwrap());
                }
            }
            assert_eq!(files, expected.into_iter().collect::<Vec<_>>(), "{caller}");
        }
    };
    let facts = repo.open();
    verify(&facts, false);
    repo.put("library.cpp", "void write(int, int, int) {}\n");
    verify(&facts, true);
    fs::remove_file(repo.root.path().join("library.cpp")).unwrap();
    verify(&facts, false);
    drop(facts);
    verify(&repo.open(), false);
}

#[test]
fn self_updates_require_stable_concrete_results_and_revalidate_all_writes() {
    let repo = Repo::new(
        r#"package mail
func Start() Left { return Left{} }
func Use() {
    x := Start()
    x = x.Step()
    x.Send()
}
func Multi() {
    x, n := Start(), 0
    x, n = x.Pair(n)
    x.Send()
}
func (x Left) Loop() {
    x = x.Step()
    x.Send()
}
func Opaque(other Left) { x := Start(); x = other; x.Send() }
func Nested() { x := Start(); func(){ x = x.Step() }(); x.Send() }
func Reused(x Sender) { x,n := Start(),0; _=n; x.Send() }
func Mixed() { x := Start(); x = x.Step(); x = Start(); x.Send() }
func Shadowed() { x := Start(); x = x.Step(); { x := Sender(nil); x.Send() }; x.Send() }
"#,
    );
    let src = "package mail\nfunc (l Left) Step() Left {return l}\nfunc (l Left) Pair(n int) (Left,int) {return l,n}\n";
    repo.put("steps.go", src);
    let f = repo.open();
    check(&f, "Use", &[("6:6", LEFT)]);
    check(&f, "Multi", &[("11:6", LEFT)]);
    check(&f, "Loop", &[("15:6", LEFT)]);
    for name in ["Opaque", "Nested", "Reused", "Mixed", "Shadowed"] {
        check(&f, name, &[]);
    }
    // Simulate an incomplete edit. The caller no longer type-checks.
    repo.put(
        "steps.go",
        &src.replace("Step() Left", "Step() Right")
            .replace("(Left,int)", "(Sender,int)"),
    );
    for name in ["Use", "Multi", "Loop"] {
        check(&f, name, &[]);
    }
    drop(f);
    repo.put("steps.go", src);
    let f = repo.open();
    check(&f, "Use", &[("6:6", LEFT)]);
    check(&f, "Multi", &[("11:6", LEFT)]);
    check(&f, "Loop", &[("15:6", LEFT)]);
}

#[test]
fn repeated_updates_preserve_only_proven_concrete_dispatch() {
    let repo = Repo::new("");
    repo.put(
        "types.go",
        r#"package proof

type Left struct{}
type Right struct{}
type Looping interface { Send(); Step() Looping }
type Dynamic struct{}
func (Left) Send() {}
func (Right) Send() {}
func (Dynamic) Send() {}
func (Dynamic) Step() Looping {return Right{}}
func (Right) Step() Looping {return Dynamic{}}
func (l Left) Step() Left {return l}
func NewLeft() Left {return Left{}}
func Make() Looping {return Dynamic{}}
func DynamicUse(){ x:=Make(); x=x.Step(); x.Send() }
func Good(){ x:=NewLeft(); x=x.Step(); x=x.Step(); x.Send() }
func Capture(){ x:=NewLeft(); x=x.Step(); func(){ x=x.Step() }(); x.Send() }
func InterfaceReuse(x Looping){ x,n:=Dynamic{},0; _=n; x=x.Step(); x.Send() }
"#,
    );
    repo.put("use.go", "package proof\n");
    let f = repo.open();
    let good = f.expand("Good", None, Some(20)).unwrap();
    assert_eq!(good["status"], "ok");
    let targets = good["callees"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["to"]["name"] == "Send" && e["evidence"]["confidence"] == "static")
        .map(|e| e["to"]["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(targets, ["method:types.go:Send:7"]);
    for name in ["Capture", "DynamicUse", "InterfaceReuse"] {
        check(&f, name, &[]);
    }
}

#[test]
fn package_views_do_not_leak_test_only_names_or_retain_duplicate_bindings() {
    let repo = Repo::new("package mail\nfunc Production() { current.Send() }\n");
    repo.put(
        "test_only_test.go",
        "package mail\nvar current = Right{}\nfunc InTest() { current.Send() }\n",
    );
    let service = repo.open();
    check(&service, "Production", &[]);
    check(&service, "InTest", &[("3:24", RIGHT)]);

    // Test-only declarations cannot hide production ones from production
    // calls. The duplicate in the test build is ambiguous.
    repo.put("settings.go", "package mail\nvar current = Left{}\n");
    check(&service, "Production", &[("2:28", LEFT)]);
    check(&service, "InTest", &[]);
    repo.put(
        "test_only_test.go",
        "package mail\n\nfunc InTest() { current.Send() }\n",
    );
    check(&repo.open(), "InTest", &[("3:24", LEFT)]);
    repo.put("settings.go", "package mail\nvar current = Right{}\n");
    check(&service, "Production", &[("2:28", RIGHT)]);
    check(&service, "InTest", &[("3:24", RIGHT)]);
}

#[test]
fn indexed_elements_and_range_values_follow_proven_collections_only() {
    let repo = Repo::new(
        r#"package mail
func ByIndex(xs []*Left, by map[Right]Left, fixed [1]Right, dyn []Sender) {
    xs[0].Send()
    by[Right{}].Send()
    fixed[0].Send()
    dyn[0].Send()
}
func ByRange(xs []Left, pairs map[Right]*Left, dyn []Sender) {
    for _, v := range xs { v.Send() }
    for k, v := range pairs { k.Send(); v.Send() }
    for _, v := range dyn { v.Send() }
    var i Sender
    for _, i = range xs { i.Send() }
}
func ByShadow(xs []Right, v Left) {
    for _, v := range xs { v.Send() }
    v.Send()
}
func ByPointer(v Left) {
    (&v).Send()
}
func ByNested(vs [][]Left) { vs[0][0].Send() }
func ByAlias() { type Left Right; var xs []Left; _ = xs }
func ByLocal() { type Left struct{ Send func() }; var xs []Left; xs[0].Send() }
func ByScope(xs []Left) { for _, xs := range xs { xs.Send() } }
func ByField(b Box) { b.Items[0].Send() }
func ByFactory() { Source()[0].Send() }
func ByNamed(xs List) { xs[0].Send(); xs.Send() }
func ByGlobal() { Defaults[0].Send() }
func ByReturn() { x, _ := Return(); for _, r := range x { r.Send() } }
func ByLiteral(){ (map[int]Right{0: Right{}})[0].Send() }
func FromInterface(xs []Sender) { x := xs[0]; x.Send() }
func Assigned(xs []Left) { var v Sender; for _, v = range xs { v = Right{}; v.Send() } }
func Unknown[Left Sender](xs []Left){ xs[0].Send() }
"#,
    );
    let defs = r#"package mail
type Box struct{ Items []Left }
type List []Left
func (List) Send() {}
func Source() []Left { return nil }
func Return() ([]Left, bool) { return nil, false }
var Defaults = [...]Left{{}}
"#;
    repo.put("list.go", defs);
    let f = repo.open();
    check(
        &f,
        "ByIndex",
        &[("3:10", LEFT), ("4:16", LEFT), ("5:13", RIGHT)],
    );
    check(&f, "ByRange", &[("9:29", LEFT), ("10:42", LEFT)]);
    check(&f, "ByShadow", &[("16:29", RIGHT), ("17:6", LEFT)]);
    check(&f, "ByPointer", &[("20:9", LEFT)]);
    check(&f, "ByScope", &[("25:53", LEFT)]);
    check(&f, "ByLiteral", &[("31:49", RIGHT)]);
    for name in [
        "ByNested",
        "ByLocal",
        "FromInterface",
        "Assigned",
        "Unknown",
    ] {
        check(&f, name, &[]);
    }

    let assert_owner = |f: &CodeFacts, target: Option<&str>| {
        for (name, position) in [
            ("ByField", "26:33"),
            ("ByFactory", "27:31"),
            ("ByGlobal", "29:30"),
            ("ByReturn", "30:60"),
        ] {
            check(
                f,
                name,
                &target
                    .map(|id| (position, id))
                    .into_iter()
                    .collect::<Vec<_>>(),
            );
        }
        let mut expected = vec![("28:41", "method:list.go:Send:4")];
        if let Some(id) = target {
            expected.push(("28:30", id));
        }
        check(f, "ByNamed", &expected);
    };
    assert_owner(&f, Some(LEFT));
    repo.put("list.go", &defs.replace("Left", "Right"));
    assert_owner(&f, Some(RIGHT));
    drop(f);
    let f = repo.open();
    repo.put(
        "list.go",
        &defs
            .replace("Left", "Sender")
            .replace("[...]Sender{{}}", "[...]Sender{Right{}}"),
    );
    assert_owner(&f, None);
    repo.put("list.go", defs);
    assert_owner(&repo.open(), Some(LEFT));
}

#[test]
fn make_requires_an_unshadowed_builtin_and_a_concrete_element() {
    let repo = Repo::new(
        r#"package mail
func ByMake() {
    xs := make([]*Left, 10)
    xs[0].Send()
    ids := make(map[int]Right)
    for _, v := range ids { v.Send() }
    var a = make([]Sender, 10)
    a[0].Send()
    make(List, 1)[0].Send()
    make(List, 1).Send()
}
func LocalMake() {
    make := func(n int) []Sender { return nil }
    n := 1; make(n)[0].Send()
}
func Another(xs []Left) {
    for k := range xs { _ = k }
}
"#,
    );
    repo.put(
        "list.go",
        "package mail\ntype List []Left\nfunc (List) Send() {}\n",
    );
    let f = repo.open();
    let expected = [
        ("4:10", LEFT),
        ("6:30", RIGHT),
        ("9:21", LEFT),
        ("10:18", "method:list.go:Send:3"),
    ];
    check(&f, "ByMake", &expected);
    check(&f, "LocalMake", &[]);
    for prefix in ["", "//go:build custom\n\n"] {
        repo.put(
            "builtins.go",
            &format!("{prefix}package mail\nfunc make(n int) []Right {{ return nil }}\n"),
        );
        check(&f, "ByMake", &[]);
        repo.put("builtins.go", "package mail\n");
        check(&f, "ByMake", &expected);
    }
}

#[test]
fn dot_import_cannot_supply_a_same_package_factory() {
    let repo = Repo::new(
        r#"package mail
import . "example.com/mail/helpers"
func ByDot() {
    v := Choose()
    v.Send()
    Choose().Send()
    x := External()
    x.Send()
}
"#,
    );
    let f = repo.open();
    check(&f, "ByDot", &[]);
    let file = r#"package mail
func Choose() *Left { return nil }
"#;
    repo.put("choose.go", file);
    check(&f, "ByDot", &[("5:6", LEFT), ("6:13", LEFT)]);
    repo.put("choose.go", &file.replace("*Left", "Sender"));
    check(&f, "ByDot", &[]);
    repo.put("choose.go", &file.replace("*Left", "*Right"));
    check(&repo.open(), "ByDot", &[("5:6", RIGHT), ("6:13", RIGHT)]);
    repo.put("conflict.go", file);
    check(&f, "ByDot", &[]);
}

#[test]
fn package_initializers_and_long_chains_keep_call_tokens_and_shadowing() {
    let repo = Repo::new(
        r#"package mail
func Start() Left {return Left{}}
func (l Left) Next() Left {return l}
func (l Left) Seed() int {return 0}
var item = Start()
var cb = func(item Right) {
    item.Send()
    func(item Sender) { item.Send() }(item)
}
var a = []int{Start().Seed()}
var b = func(Start func() Sender) { Start().Send() }
func Long(x Left) {
    x.Next().Next().Next().Next().Next().Next().Next().Next().Next().Next().Next().Next().Send()
}
"#,
    );
    let f = repo.open();
    let sites = |target| {
        let v = f
            .impact(codefacts::service::ImpactOptions {
                symbol: target,
                file_path: None,
                max_depth: Some(1),
                limit: Some(20),
            })
            .unwrap();
        assert_eq!(v["status"], "ok", "{v}");
        let mut out = Vec::new();
        for a in v["affected"].as_array().unwrap() {
            if a["witness"]["kind"] == "calls" {
                out.push(a["witness"]["call_position"].clone());
            }
        }
        if let Some(rows) = v["review"]["sites"].as_array() {
            out.extend(
                rows.iter()
                    .filter(|e| e["evidence"]["confidence"] == "static")
                    .map(|e| e["call_position"].clone()),
            );
        }
        out
    };
    assert_eq!(sites(RIGHT), ["7:9"]);
    assert_eq!(sites(LEFT), ["13:90"]);
    assert_eq!(sites("method:use.go:Seed:4"), ["10:22"]);
    repo.put(
        "extra.go",
        "package mail\nfunc (Left) Seed() int { return 0 }\n",
    );
    assert!(sites("method:use.go:Seed:4").is_empty());
}

#[test]
fn repeated_tuple_writes_need_matching_factory_and_first_result() {
    let repo = Repo::new(
        r#"package mail
func Use() {
    x, _ := Pair()
    x.Send()
    x, _ = Pair()
    x.Send()
}
func Different() { x, _ := Pair(); x, _ = Other(); x.Send() }
func Callback() { x, _ := Pair(); func(){ x, _ = Pair() }(); x.Send() }
func OtherIndex() { _, x := Pair(); _, x = Pair(); x.Send() }
func Interface(x Sender) { x, n := Pair(); x, n = Pair(); _ = n; x.Send() }
"#,
    );
    let src="package mail\nfunc Pair() (Left, Right) {return Left{}, Right{}}\nfunc Other() (Left, Right) {return Left{}, Right{}}\n";
    repo.put("factory.go", src);
    let f = repo.open();
    check(&f, "Use", &[("4:6", LEFT), ("6:6", LEFT)]);
    for name in ["Different", "Callback", "OtherIndex", "Interface"] {
        check(&f, name, &[]);
    }
    for updated in [
        src.replace("Left, Right", "Sender, Right"),
        src.replace("Left, Right", "Left, Right, Left"),
    ] {
        repo.put("factory.go", &updated);
        check(&f, "Use", &[]);
    }
    repo.put("factory.go", src);
    check(&f, "Use", &[("4:6", LEFT), ("6:6", LEFT)]);
}

#[test]
fn repeated_factory_writes_require_one_unshadowed_result_and_rebind() {
    let repo = Repo::new(
        r#"package mail
func Again(b bool) {
    x := Start()
    x.Send()
    if b { x = Start() }
    x = Start()
    x.Send()
}
func Different() { x := Start(); x = Alternative(); x.Send() }
func InCallback() { x := Start(); func(){ x = Start() }(); x.Send() }
func Shadow() { x := Start(); { Start := Alternative; x = Start() }; x.Send() }
func MultiAssign() { x := Start(); var i int; x, i = Start(), 1; _=i; x.Send() }
func Reused(x Sender) { x,n := Start(),1; _=n; x = Start(); x.Send() }
func ViaAlias() { other := Start(); x := other; x = Alternative(); x.Send() }
"#,
    );
    let src="package mail\nfunc Start() Left {return Left{}}\nfunc Alternative() Left {return Left{}}\n";
    repo.put("factory.go", src);
    let f = repo.open();
    check(&f, "Again", &[("4:6", LEFT), ("7:6", LEFT)]);
    for name in ["Different", "InCallback", "Shadow", "MultiAssign", "Reused"] {
        check(&f, name, &[]);
    }
    // A plain local copy of a concrete type cannot change its declared type.
    check(&f, "ViaAlias", &[("14:69", LEFT)]);
    repo.put("factory.go", &src.replace("Left", "Right"));
    check(&f, "Again", &[("4:6", RIGHT), ("7:6", RIGHT)]);
    repo.put("factory.go", &src.replace("Start() Left", "Start() Sender"));
    check(&f, "Again", &[]);
    drop(f);
    check(&repo.open(), "Again", &[]);
}

#[test]
fn a_unary_call_can_rebind_from_conversion_to_factory_without_editing_its_caller() {
    let repo = Repo::new(
        r#"package mail
func Use(xs []Left) {
    Buf(xs).Send()
    b := Buf(xs)
    b.Send()
}
func Named(xs []Left) {
    Buf := Buf(xs)
    Buf.Send()
}
func Shadow(Buf func([]Left)Right, xs []Left) {
    Buf(xs).Send()
    {
        Buf := Buf(xs)
        Buf.Send()
    }
}
func Reuse(Buf Sender, xs []Left) {
    Buf, n := Buf, 1
    _ = n
    Buf.Send()
}
func Alias(xs []Left) {
    type Buf = []Left
    _ = Buf(xs)
}
"#,
    );
    let class = "package mail\ntype Buf []Left\nfunc (Buf) Send() {}\n";
    repo.put("buf.go", class);
    let method = "method:buf.go:Send:3";
    let f = repo.open();
    let verify = |id| {
        check(&f, "Use", &[("3:12", id), ("5:6", id)]);
        check(&f, "Named", &[("9:8", id)]);
        let named = f.expand("Named", None, Some(50)).unwrap();
        let proof = named["callees"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["to"]["id"] == id)
            .unwrap();
        assert_eq!(
            proof["receiver_binding"],
            if id == method {
                "go_conversion"
            } else {
                "go_factory"
            }
        );
        for name in ["Shadow", "Reuse", "Alias"] {
            check(&f, name, &[]);
        }
    };
    verify(method);
    repo.put(
        "buf.go",
        "package mail\nfunc Buf(xs []Left) Right {return Right{}}\n",
    );
    verify(RIGHT);
    for body in [
        "type Buf = Right",
        "type Buf interface { Send() }",
        "var Buf = func(xs []Left) Sender{return Left{}}",
        "func Buf(xs []Left) Sender {return Left{}}",
        "func Buf(xs []Left) (Left,bool) {return Left{},true}",
    ] {
        repo.put("buf.go", &format!("package mail\n{body}\n"));
        check(&f, "Use", &[]);
        check(&f, "Named", &[]);
    }
    repo.put("buf.go", class);
    verify(method);
    repo.put(
        "variant.go",
        "//go:build unix\n\npackage mail\nfunc Buf(x []Left) Sender{return Right{}}",
    );
    check(&f, "Use", &[]);
    drop(f);
    repo.put("variant.go", "package mail\n");
    check(&repo.open(), "Named", &[("9:8", method)]);
}

#[test]
fn instantiated_factory_keeps_its_result_owner_even_when_go_parses_a_conversion() {
    let repo = Repo::new(
        r#"package mail
func Direct() {
    c, _ := Build[int, string](1)
    c.Send()
    d, _ := Build[int, string](1, "arg")
    d.Send()
    Make[int](3).Send()
}
func Closures(){
    use(func() { z,_ := Build[int, string](7); z.Send() })
    use(func() { z,_ := Build[int, string](1); z.Send() })
}
"#,
    );
    let decl = r#"package mail
type Box[K comparable,V any] struct { Value V }
func (Box[K,V]) Send() {}
type Alt[K comparable,V any] struct{}
func (Alt[K,V]) Send() {}
func Build[K comparable,V any](k K, v ...V) (*Box[K,V],error) { return nil,nil }
func Make[K comparable](k K) *Box[K,int] { return nil }
"#;
    repo.put("factory.go", decl);
    let a = "method:factory.go:Send:3";
    let b = "method:factory.go:Send:5";
    let check_all = |target| {
        let f = repo.open();
        check(
            &f,
            "Direct",
            &[("4:6", target), ("6:6", target), ("7:17", target)],
        );
        check(&f, "Closures", &[("10:49", target), ("11:49", target)]);
    };
    check_all(a);
    repo.put("factory.go", &decl.replace("*Box[", "*Alt["));
    check_all(b);
    repo.put(
        "factory.go",
        &decl
            .replace("*Box[K,V]", "Sender")
            .replace("*Box[K,int]", "Sender"),
    );
    check(&repo.open(), "Direct", &[]);
    repo.put("factory.go", decl);
    check_all(a);
}

#[test]
fn generic_arguments_never_turn_into_package_receiver_names() {
    let repo = Repo::new(
        r#"package mail
func Bare[Left Sender](x Left) { x.Send() }
func Package() { c,_ := Produce[int,Left](1); c.Send() }
func Reuse(c Sender) { c, err := MakeOne[int](7); _=err; c.Send() }
func Mask(MakeOne []func(int)(*Right,error), i int) { c,_ := MakeOne[i](7); c.Send() }
func Unresolved(){ c,_:=pkg.MakeOne[int](3); c.Send() }
func Writes() { c,_ := MakeOne[int](3); c=other; c.Send() }
func FromField(c Box[Right]) { c.Value.Send() }
func FromResult(c Box[Right]) { c.Read().Send() }
"#,
    );
    repo.put(
        "factory.go",
        r#"package mail
type Box[Left Sender] struct { Value Left }
func (b Box[Left]) Read() Left { return b.Value }
func (b Box[Left]) Send() {}
func Produce[T any,Left Sender](k T) (Left,error) { panic("todo") }
func MakeOne[T any](t T) (*Box[Left],error) { return nil,nil }
"#,
    );
    for name in [
        "Bare",
        "Package",
        "Reuse",
        "Mask",
        "Unresolved",
        "Writes",
        "FromField",
        "FromResult",
    ] {
        check(&repo.open(), name, &[]);
    }
}

#[test]
fn instantiated_receiver_binds_only_its_own_declared_methods() {
    let repo = Repo::new(
        r#"package mail
func Use(x *Box[Left]) {
    x.Send()
    Box[Right]{}.Send()
    new(Box[Left]).Send()
}
func (c *Box[X]) Forward() {
    c.Send()
}
"#,
    );
    let decl = "package mail\ntype Box[T any] struct { Value T }\nfunc (Box[U]) Send() {}\n";
    repo.put("factory.go", decl);
    let a = "method:factory.go:Send:3";
    let f = repo.open();
    check(&f, "Use", &[("3:6", a), ("4:17", a), ("5:19", a)]);
    check(&f, "Forward", &[("8:6", a)]);
    repo.put(
        "factory.go",
        "package mail\ntype Box[T any] interface{Send()}\n",
    );
    check(&f, "Use", &[]);
    check(&f, "Forward", &[]);
}
#[test]
fn instantiated_factory_needs_unique_arity_and_explicit_owner_after_refresh() {
    let repo = Repo::new(
        r#"package mail
func One() {
    b := Wrap[int,string](2,"")
    b.Send()
}
func Two(){
    Wrap[int,string](2,"").Send()
}
func Local() {
    Wrap:=[]func(int,string)Right{func(int,string) Right{return Right{}}}
    b:=Wrap[0](2,"")
    b.Send()
}
"#,
    );
    let decl="package mail\ntype Box[A,B any] struct{}\nfunc (Box[A,B]) Send() {}\nfunc Wrap[K,V any](k K,v V) Box[K,V] {return Box[K,V]{}}\n";
    repo.put("factory.go", decl);
    let a = "method:factory.go:Send:3";
    let f = repo.open();
    check(&f, "One", &[("4:6", a)]);
    check(&f, "Two", &[("7:27", a)]);
    check(&f, "Local", &[]);
    for invalid in [
        decl.replace("K,V any", "K,V,W any"),
        decl.replace("A,B any", "A any"),
        decl.replace("type Box", "type Box_"),
        decl.replace("Box[K,V]", "outside.Box[K,V]"),
        decl.replace("K,V any", "Box,V any"),
        format!("{decl}func Wrap() Right {{ return Right{{}} }}\n"),
        format!("//go:build other\n\n{decl}"),
    ] {
        repo.put("factory.go", &invalid);
        check(&f, "One", &[]);
        check(&f, "Two", &[]);
        repo.put("factory.go", decl);
        check(&f, "One", &[("4:6", a)]);
    }
    repo.put(
        "conflict.go",
        "package mail\nfunc Wrap() Left{return Left{}}\n",
    );
    check(&f, "One", &[]);
    repo.put("conflict.go", "package mail\n");
    check(&repo.open(), "Two", &[("7:27", a)]);
}
#[test]
fn sibling_writes_do_not_taint_fresh_callback_bindings_or_hide_captures() {
    let repo = Repo::new(
        r#"package mail
func Split(x Sender) {
    use(func(){ x, _ := MakePair(); x.Send() })
    use(func(){ x, _ := MakePair(); x = Left{}; x.Send() })
    use(func(){ x, _ := MakePair(); func(){ x = Left{} }(); x.Send() })
    use(func(x Sender){ x, n := MakePair(); _=n; x.Send() })
    use(func(){ x, _ := OtherPair(); x.Send() })
    x.Send()
}
func Captured(){
    x, _ := MakePair()
    use(func(){ x,_ = MakePair() })
    x.Send()
}
"#,
    );
    repo.put("factory.go","package mail\nfunc MakePair() (Left,int) {return Left{},1}\nfunc OtherPair() (Right,int) {return Right{},1}\n");
    let f = repo.open();
    check(&f, "Split", &[("3:38", LEFT), ("7:39", RIGHT)]);
    check(&f, "Captured", &[]);
}

#[test]
fn repeated_constructs_require_identical_binding_method_and_return_slot() {
    let repo = Repo::new(
        r#"package mail
func Again(p Parser) {
    x, err := p.Parse("a")
    x.Send()
    x, err = p.Parse("b")
    x.Send()
    _=err
}
func UseGen() {
    x, _ := Gen[int]("a")
    x, _ = Gen[int]("b")
    x.Send()
}
func Diff(p Parser,q Parser) { x,_:=p.Parse(""); x,_=q.Parse(""); x.Send() }
func Shadow(p Parser) { x,_:=p.Parse(""); {var p Parser; x,_=p.Parse("")}; x.Send() }
func Other(p Parser) { x,_:=p.Parse(""); x,_=p.Next(""); x.Send() }
func Nested(p Parser){ x,_:=p.Parse(""); func(){ x,_=p.Parse("") }();x.Send() }
func MixedGen() { x,_:=Gen[int]("a"); x,_=Alt[int]("b");x.Send() }
func LocalGen() { x,_:=Gen[int]("a"); {Gen:=Alt[int];x,_=Gen("b")};x.Send() }
"#,
    );
    let defs="package mail\ntype Parser struct{}\nfunc (Parser) Parse(s string)(Left,error) {return Left{},nil}\nfunc (Parser) Next(s string)(Left,error){return Left{},nil}\nfunc Gen[T any](s string)(Left,error){return Left{},nil}\nfunc Alt[T any](s string)(Left,error){return Left{},nil}\n";
    repo.put("factory.go", defs);
    let f = repo.open();
    check(&f, "Again", &[("4:6", LEFT), ("6:6", LEFT)]);
    check(&f, "UseGen", &[("12:6", LEFT)]);
    for name in ["Diff", "Shadow", "Other", "Nested", "MixedGen", "LocalGen"] {
        check(&f, name, &[]);
    }
    repo.put("factory.go", &defs.replace("Left", "Sender"));
    check(&f, "Again", &[]);
    check(&f, "UseGen", &[]);
    repo.put("factory.go", &defs.replace("Left", "Right"));
    check(&f, "Again", &[("4:6", RIGHT), ("6:6", RIGHT)]);
    check(&f, "UseGen", &[("12:6", RIGHT)]);
}
#[test]
fn group_declarations_keep_their_concrete_type_across_files_and_restarts() {
    let repo = Repo::new(
        r#"package mail
func Both() {
    Primary.Send()
    Secondary.Send()
    Another.Send()
    Dynamic.Send()
    OtherA.Send()
    OtherB.Send()
}
func Hide(Primary Sender){ Primary.Send() }
func Copy(){ alias:=Primary; alias.Send() }
func Local(){ var Primary Sender = Right{}; Primary.Send() }
func Block(){ { Primary := Right{}; Primary.Send() } }
"#,
    );
    let decl="package mail\nvar (\n Primary, Secondary *Left\n Another = &Right{}\n Dynamic Sender = Left{}\n OtherA, OtherB = Left{},Right{}\n)\n";
    repo.put("state.go", decl);
    let check_all = |f: &CodeFacts, target| {
        let mut expected = vec![("5:12", RIGHT)];
        if let Some(t) = target {
            expected.extend([("3:12", t), ("4:14", t)]);
        }
        check(f, "Both", &expected);
        check(f, "Hide", &[]);
        check(
            f,
            "Copy",
            &target.map(|t| ("11:35", t)).into_iter().collect::<Vec<_>>(),
        );
        check(f, "Local", &[]);
        check(f, "Block", &[("13:44", RIGHT)]);
    };
    let f = repo.open();
    check_all(&f, Some(LEFT));
    let state = repo.root.path().join("state.go");
    let stamp = fs::metadata(&state).unwrap().modified().unwrap();
    repo.put("state.go", &decl.replace("*Left", "Decoy"));
    fs::File::options()
        .write(true)
        .open(&state)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    check_all(&f, Some(DECOY));
    drop(f);
    repo.put("state.go", &decl.replace("*Left", "Sender"));
    let f = repo.open();
    check_all(&f, None);
    repo.put("state.go", decl);
    for alt in [
        "package mail\nvar (Primary, Secondary *Right)\n",
        "//go:build another\n\npackage mail\nvar (Primary, Secondary *Right)\n",
    ] {
        repo.put("maybe.go", alt);
        check_all(&f, None);
        fs::remove_file(repo.root.path().join("maybe.go")).unwrap();
        check_all(&f, Some(LEFT));
    }
    repo.put(
        "alias.go",
        "package mail\nimport Primary \"elsewhere\"\nfunc NotMine(){Primary.Send()}\n",
    );
    check(&f, "NotMine", &[]);
    fs::remove_file(&state).unwrap();
    check(&f, "Both", &[]);
    check(&f, "Copy", &[]);
}

#[test]
fn generic_bases_survive_fields_parameters_and_result_edits() {
    let repo = Repo::new(
        r#"package mail
func (q *Queue[U]) Relay(p *Pipe[U]) {
    q.out.Send()
    p.Send()
    q.Head().Send()
}
func Deliver[T any](p *Pipe[T]) {
    p.Send()
    new(Pipe[T]).Send()
}
func Outside(q *Queue[int]) {
    q.out.Send()
    p := q.Head()
    p.Send()
}
"#,
    );
    let types = r#"package mail
type Pipe[T any] struct{}
func (p *Pipe[T]) Send() {}
type Wire[T any] struct{}
func (p *Wire[T]) Send() {}
"#;
    let queue = r#"package mail
type Queue[T any] struct { out *Pipe[T] }
func (q *Queue[A]) Head() *Pipe[A] { return q.out }
"#;
    repo.put("pipe.go", types);
    repo.put("queue.go", queue);
    let a = "method:pipe.go:Send:3";
    let b = "method:pipe.go:Send:5";
    let confirm = |out| {
        let f = repo.open();
        check(&f, "Relay", &[("3:10", out), ("4:6", a), ("5:13", out)]);
        check(&f, "Deliver", &[("8:6", a), ("9:17", a)]);
        check(&f, "Outside", &[("12:10", out), ("14:6", out)]);
    };
    confirm(a);
    repo.put("queue.go", &queue.replace("Pipe", "Wire"));
    confirm(b);
    repo.put(
        "queue.go",
        &queue
            .replace("*Pipe[T]", "Sender")
            .replace("*Pipe[A]", "Sender"),
    );
    let f = repo.open();
    check(&f, "Outside", &[]);
    check(&f, "Relay", &[("4:6", a)]);
    repo.put("queue.go", queue);
    confirm(a);
}

#[test]
fn generic_bare_type_parameters_and_shadowed_origins_remain_opaque() {
    let repo = Repo::new(
        r#"package mail
type Box[Left Sender] struct { value Left }
func (b Box[Right]) Head() Right { return b.value }
func (b Box[Right]) Inside(p Right) {
    p.Send()
    b.value.Send()
    b.Head().Send()
}
func Other(b Box[Decoy]) {
    b.value.Send()
    b.Head().Send()
}
func Generic[Left Sender](p Left) {
    p.Send()
}
type Slot[T any] struct{}
func (p Slot[A]) Send() {}
type Reader[T any] interface { Send() }
type Alias = Slot[int]
func (b Box[V]) Unproved(p Reader[V], a Alias, x struct {Send func()}) {
    p.Send()
    a.Send()
    x.Send()
    type Slot[T any] struct { Send func() }
    local := Slot[V]{}
    local.Send()
}
func (b Box[V]) Arity(x Slot[V,V]) { x.Send() }
"#,
    );
    for name in ["Inside", "Other", "Generic", "Unproved", "Arity"] {
        check(&repo.open(), name, &[]);
    }
}

#[test]
fn generic_named_slices_expose_own_methods_but_do_not_type_the_element() {
    let repo = Repo::new(
        r#"package mail
type Queue[Left Sender] []Left
func (q Queue[T]) Send() {}
type Stack[Left Sender] []Left
func (s Stack[T]) Send() {}
type Holder[T Sender] struct { values Queue[T] }
func (h Holder[U]) Run() {
    h.values.Send()
    h.values[0].Send()
}
func Both(x Queue[Right], y Stack[Left]) {
    x.Send()
    y.Send()
    x[0].Send()
    y[0].Send()
}
"#,
    );
    let queue = "method:use.go:Send:3";
    check(&repo.open(), "Run", &[("8:13", queue)]);
    check(
        &repo.open(),
        "Both",
        &[("12:6", queue), ("13:6", "method:use.go:Send:5")],
    );
}

#[test]
fn paired_release_tags_predate_the_modern_directive() {
    let repo = Repo::new("");
    let f = repo.open();
    for v in [
        "1", "2", "8", "16", "17", "18", "24", "0", "00", "08", "8.0", "+8", "256",
    ] {
        let header = format!("//go:build go1.{v}\n// +build go1.{v}\n\n");
        let caller = format!("{header}package mail\nfunc Check(p Value) {{\n p.Send()\n}}\n");
        let target = format!("{header}package mail\ntype Value int\nfunc (Value) Send() {{}}\n");
        repo.put("use.go", &caller);
        repo.put("value.go", &target);
        if matches!(v, "1" | "2" | "8" | "16" | "17" | "18" | "24") {
            check(&f, "Check", &[("6:3", "method:value.go:Send:6")]);
            assert_eq!(
                f.expand("Check", None, Some(50)).unwrap()["callees"][0]["receiver_binding"],
                format!("go_parameter [go1.{v}]")
            );
        } else {
            check(&f, "Check", &[]);
        }
    }
    let header = "//go:build go1.8\n// +build go1.8\n\n";
    let caller = format!("{header}package mail\nfunc Check(p Value) {{\n p.Send()\n}}\n");
    let target = format!("{header}package mail\ntype Value int\nfunc (Value) Send() {{}}\n");
    repo.put("use.go", &caller);
    repo.put("value.go", &target);
    check(&f, "Check", &[("6:3", "method:value.go:Send:6")]);
    let path = repo.root.path().join("value.go");
    let time = fs::metadata(&path).unwrap().modified().unwrap();
    repo.put("value.go", &target.replace("go1.8", "go1.9"));
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(time)
        .unwrap();
    check(&f, "Check", &[]);
    drop(f);
    repo.put("value.go", &target);
    check(&repo.open(), "Check", &[("6:3", "method:value.go:Send:6")]);
}

#[test]
fn release_guarded_callers_share_only_their_own_build_evidence() {
    let positive = "//go:build go1.18\n// +build go1.18\n\n";
    let caller =
        format!("{positive}package mail\nfunc Conditional(p *Post[int]) {{\n    p.Send()\n}}\n");
    let repo = Repo::new(&caller);
    let body = "package mail\ntype Post[T any] struct{}\nfunc (*Post[T]) Send() {}\n";
    let declared = format!("{positive}{body}");
    let alt = format!("//go:build !go1.18\n// +build !go1.18\n\n{body}");
    let exact = "method:gated.go:Send:6";
    repo.put("gated.go", &declared);
    repo.put("legacy.go", &alt);
    repo.put(
        "untagged.go",
        "package mail\nfunc Ordinary(p *Post[int]) { p.Send() }\n",
    );
    // An advisory module declaration supplies no proof that this build is in use.
    repo.put("go.mod", "module mail\n\ngo 1.18\n");
    let f = repo.open();
    check(&f, "Conditional", &[("6:6", exact)]);
    check(&f, "Ordinary", &[]);
    let page = f.expand("Conditional", None, Some(50)).unwrap();
    assert_eq!(
        page["callees"][0]["receiver_binding"],
        "go_parameter [go1.18]"
    );
    let path = repo.root.path().join("gated.go");
    let time = fs::metadata(&path).unwrap().modified().unwrap();
    repo.put("gated.go", &declared.replace("1.18", "1.19"));
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(time)
        .unwrap();
    check(&f, "Conditional", &[]);
    check(&f, "Ordinary", &[]);
    drop(f);
    repo.put("gated.go", &declared);
    let f = repo.open();
    check(&f, "Conditional", &[("6:6", exact)]);
    repo.put("dup.go", &declared);
    check(&f, "Conditional", &[]);
    fs::remove_file(repo.root.path().join("dup.go")).unwrap();
    check(&f, "Conditional", &[("6:6", exact)]);
    repo.put("use.go", &caller.replace(positive, ""));
    check(&f, "Conditional", &[]);
    repo.put("use.go", &caller);
    check(&f, "Conditional", &[("6:6", exact)]);
    fs::rename(&path, repo.root.path().join("m_linux.go")).unwrap();
    check(&f, "Conditional", &[]);
    fs::remove_file(repo.root.path().join("m_linux.go")).unwrap();
    check(&repo.open(), "Conditional", &[]);
}

#[test]
fn release_guards_require_matching_unambiguous_preambles() {
    let header = "//go:build go1.18\n// +build go1.18\n\n";
    let repo = Repo::new(&format!(
        "{header}package mail\nfunc Check(p *Post[int]) {{p.Send()}}\n"
    ));
    let body = "package mail\ntype Post[T any] struct{}\nfunc (Post[T]) Send() {}\n";
    let f = repo.open();
    for bad in [
        "//go:build go1.18\n\n",
        "// +build go1.18\n\n",
        "//go:build !go1.18\n// +build !go1.18\n\n",
        "//go:build go1.19\n// +build go1.18\n\n",
        "//go:build go1.18\n// +build go1.19\n\n",
        "//go:build go1.18 && linux\n// +build go1.18,linux\n\n",
        "//go:build go1.18\n// +build go1.18\n// +build linux\n\n",
        "//go:build linux\n//go:build go1.18\n// +build go1.18\n\n",
        "/* comment */\n//go:build go1.18\n// +build go1.18\n\n",
        "//go:build go1.18\n// +build go1.18\n",
        "//go:build go1.018\n// +build go1.018\n\n",
        "//go:build go1.18\n// +build go1.18\n\n//go:build special\n\n",
    ] {
        repo.put("method.go", &format!("{bad}{body}"));
        check(&f, "Check", &[]);
    }
}

#[test]
fn a_possible_sibling_must_not_silently_lose_to_a_known_release() {
    let header = "//go:build go1.18\n// +build go1.18\n\n";
    let repo = Repo::new(&format!(
        "{header}package mail\nfunc Direct(p Post) {{p.Send()}}\nfunc Via() {{Build().Send()}}\n"
    ));
    repo.put("pos.go",&format!("{header}package mail\ntype Post struct{{}}\nfunc (Post) Send() {{}}\nfunc Build() Post {{return Post{{}}}}\n"));
    let f = repo.open();
    let target = "method:pos.go:Send:6";
    check(&f, "Direct", &[("5:23", target)]);
    check(&f, "Via", &[("6:20", target)]);
    for fact in ["func (Post) Send() {}", "type Post struct{Send func()}"] {
        repo.put(
            "alt.go",
            &format!("//go:build vendor\n\npackage mail\n{fact}\n"),
        );
        check(&f, "Direct", &[]);
        check(&f, "Via", &[]);
    }
    repo.put("alt.go","//go:build go1.20\n// +build go1.20\n\npackage mail\nfunc Build() Right {return Right{}}\n");
    check(&f, "Via", &[]);
    check(&f, "Direct", &[("5:23", target)]);
    fs::remove_file(repo.root.path().join("alt.go")).unwrap();
    check(&f, "Via", &[("6:20", target)]);
    for _ in 0..2 {
        let page = f.expand("Direct", None, Some(50)).unwrap();
        assert_eq!(
            page["callees"][0]["receiver_binding"],
            "go_parameter [go1.18]"
        );
        repo.put("noise.go", "package mail\nfunc Unrelated() {}\n");
    }
}

#[test]
fn a_read_gap_withdraws_package_claims_until_recovery_even_if_hashes_repeat() {
    let repo = Repo::new("package mail\nfunc Use(p Left) {p.Send()}\n");
    repo.put(
        "use_test.go",
        "package mail\nfunc InTest(p Left) {p.Send()}\n",
    );
    let f = repo.open();
    let yes = &[("2:20", LEFT)];
    check(&f, "Use", yes);
    check(&f, "InTest", &[("2:23", LEFT)]);
    let before = f.refresh().unwrap().generation;
    let path = repo.root.path().join("types.go");
    fs::write(&path, [0xff, 0xfe]).unwrap();
    check(&f, "Use", &[]);
    let gap = f.refresh().unwrap();
    assert_eq!(gap.status, "partial");
    assert_eq!(gap.generation, before + 1);
    drop(f);
    let f = repo.open();
    check(&f, "Use", &[]);
    assert_eq!(f.refresh().unwrap().generation, gap.generation);
    repo.put("types.go", TYPES);
    check(&f, "Use", yes);
    assert_eq!(f.refresh().unwrap().generation, gap.generation + 1);
    let missing = repo.root.path().join("missing.go");
    fs::write(&missing, [0xff]).unwrap();
    check(&f, "Use", &[]);
    let missing_test = repo.root.path().join("missing_test.go");
    fs::rename(&missing, &missing_test).unwrap();
    check(&f, "Use", yes);
    check(&f, "InTest", &[]);
    fs::create_dir(repo.root.path().join("other")).unwrap();
    fs::rename(&missing_test, repo.root.path().join("other/bad.go")).unwrap();
    check(&f, "Use", yes);
    check(&f, "InTest", &[("2:23", LEFT)]);
    fs::write(repo.root.path().join("use.go"), [0xff]).unwrap();
    check(&f, "Use", &[]);
    repo.put("use.go", "package mail\nfunc Use(p Left) {p.Send()}\n");
    check(&repo.open(), "Use", yes);
}

#[test]
fn a_build_guard_does_not_override_missing_sibling_information() {
    let header = "//go:build go1.18\n// +build go1.18\n\n";
    let repo = Repo::new(&format!(
        "{header}package mail\nfunc Direct(p Post) {{p.Send()}}\n"
    ));
    let decl = format!("{header}package mail\ntype Post struct{{}}\nfunc (Post) Send() {{}}\n");
    repo.put("pos.go", &decl);
    let f = repo.open();
    let want = &[("5:23", "method:pos.go:Send:6")];
    check(&f, "Direct", want);
    let bad = repo.root.path().join("pos.go");
    fs::File::create(&bad)
        .unwrap()
        .set_len(12 * 1024 * 1024)
        .unwrap();
    check(&f, "Direct", &[]);
    assert_eq!(f.refresh().unwrap().files_too_large, 1);
    repo.put("pos.go", &decl);
    check(&f, "Direct", want);
}

#[test]
fn a_collection_of_instantiated_types_needs_an_actual_element_access() {
    let repo = Repo::new(
        r#"package mail
func Use(xs []*Port[int], table map[int]*Port[int]) {
    xs[0].Send()
    x := xs[0]
    go func() {
        x.Send()
    }()
    for _, v := range xs {
        v.Send()
    }
    for k, v := range table {
        _ = k
        v.Send()
    }
    table[0].Send()
}
func Literal() {
    xs := []*Port[int]{}
    xs[0].Send()
}
func Outside() {
    made := make([]Port[string], 1)
    made[0].Send()
}
func Method[A any](ch []*Port[A]) {
    ch[0].Send()
}
func From() {
    Build()[0].Send()
}
func Via(r Ring) {
    r.all[0].Send()
}
"#,
    );
    let base="package mail\ntype Port[T any] struct{}\nfunc (Port[T]) Send() {}\nfunc Build() []Port[int] {return nil}\ntype Ring struct { all []*Port[int] }\n";
    repo.put("port.go", base);
    repo.put(
        "wire.go",
        "package mail\ntype Wire[T any] struct{}\nfunc (Wire[T]) Send() {}\n",
    );
    let port = "method:port.go:Send:3";
    let f = repo.open();
    check(
        &f,
        "Use",
        &[
            ("3:10", port),
            ("6:10", port),
            ("9:10", port),
            ("13:10", port),
            ("15:13", port),
        ],
    );
    check(&f, "Literal", &[("19:10", port)]);
    check(&f, "Outside", &[("23:12", port)]);
    check(&f, "Method", &[("26:10", port)]);
    check(&f, "From", &[("29:15", port)]);
    check(&f, "Via", &[("32:13", port)]);
    let path = repo.root.path().join("port.go");
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();
    repo.put("port.go", &base.replace("Port[int]", "Wire[int]"));
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    check(&f, "Via", &[("32:13", "method:wire.go:Send:3")]);
    check(&f, "From", &[("29:15", "method:wire.go:Send:3")]);
    repo.put("port.go", &base.replace("Port[int]", "Sender"));
    check(&repo.open(), "Via", &[]);
    check(&repo.open(), "From", &[]);
}

#[test]
fn never_apply_the_generic_elements_methods_to_the_collection_or_key() {
    let repo = Repo::new(
        r#"package mail
type Port[T any] struct{}
func (Port[T]) Send() {}
type D[T any] interface { Send() }
type Holder[Left Sender] struct { c []Left }
func Bad(ports []Port[int], wrong []Port[int,string], any []D[int]) {
    ports.Send()
    wrong[0].Send()
    any[0].Send()
    ports[0][0].Send()
    for k := range ports {k.Send()}
}
func Confuser[Left Sender](xs []Left, x Holder[Left]) {
    xs[0].Send()
    x.c[0].Send()
}
func Local() {
    type Port[T any] struct{ Send func() }
    values:=[]Port[int]{}
    values[0].Send()
}
func Other(table map[Sender]Port[int]) {
    for k, _ := range table {k.Send()}
    var x Sender = table[Left{}]
    x=Right{}
    x.Send()
}
"#,
    );
    for n in ["Bad", "Confuser", "Local", "Other"] {
        check(&repo.open(), n, &[]);
    }
}
#[test]
fn paired_local_results_rebind_through_both_signatures() {
    let repo = Repo::new(
        r#"package mail
func Use(b bool) {
    x := Start()
    x.Send()
    x, _ = x.Put()
    y := x.Begin()
    y.Send()
    x = y.End()
    x.Send()
    y = x.Begin()
    if b { x = y.Finish() } else { x = y.End() }
    y.Send()
    x.Send()
}
"#,
    );
    let origin = "package mail\nfunc Start() Left {return Left{}}\n";
    let methods = "package mail\nfunc (x Left) Put() (Left, bool) {return x, true}\nfunc (Left) Begin() Right {return Right{}}\n";
    let back = "package mail\nfunc (Right) End() Left {return Left{}}\nfunc (Right) Finish() Left {return Left{}}\n";
    repo.put("factory.go", origin);
    repo.put("start.go", methods);
    repo.put("end.go", back);
    let f = repo.open();
    let want = &[
        ("4:6", LEFT),
        ("7:6", RIGHT),
        ("9:6", LEFT),
        ("12:6", RIGHT),
        ("13:6", LEFT),
    ];
    check(&f, "Use", want);
    for (file, src, from, to) in [
        ("factory.go", origin, "Start() Left", "Start() Sender"),
        ("start.go", methods, "Begin() Right", "Begin() Sender"),
        ("start.go", methods, "Begin() Right", "Begin() (Right, int)"),
        ("end.go", back, "End() Left", "End() Sender"),
        ("end.go", back, "Finish() Left", "Finish() (Left, int)"),
        ("end.go", back, "Finish() Left", "Finish() Decoy"),
        ("end.go", back, "(Right) End()", "(Decoy) End()"),
        ("start.go", methods, "Put() (Left", "Put() (Right"),
    ] {
        repo.put(file, &src.replace(from, to));
        check(&f, "Use", &[]);
        repo.put(file, src);
        check(&f, "Use", want);
    }
    repo.put(
        "collision.go",
        "package mail\nfunc (Right) End() Left {return Left{}}\n",
    );
    check(&f, "Use", &[]);
    fs::remove_file(repo.root.path().join("collision.go")).unwrap();
    check(&f, "Use", want);
    drop(f);
    fs::remove_file(repo.root.path().join("end.go")).unwrap();
    check(&repo.open(), "Use", &[]);
    repo.put("end.go", back);
    check(&repo.open(), "Use", want);
}

#[test]
fn paired_writes_reject_shadow_capture_and_similar_spellings() {
    let repo = Repo::new(
        r#"package mail
func Lost(z Right) { x:=Start(); y:=x.Begin(); y=z; x=y.End(); x.Send() }
func Outer(z Right) { x:=Start(); y:=x.Begin(); {y:=z; x=y.End()}; x.Send() }
func Shadow(){ x:=Start(); y:=x.Begin(); {x:=Start(); x=y.End()}; x.Send() }
func Inner(){ x:=Start(); y:=x.Begin(); func(){x=y.End()}(); x.Send() }
func Captured(){ x:=Start(); y:=x.Begin(); func(){y=x.Begin()}(); x=y.End(); x.Send() }
func Reused(x Sender) { x,n:=Start(),0; _=n; y:=x.Begin(); x=y.End(); x.Send() }
func Other(z Left) { x:=Start(); y:=z.Begin(); x=y.End(); x.Send() }
func Different() { x:=Start(); y:=x.Begin(); y=x.Alt(); x=y.End(); x.Send() }
func NestedBlock() { x:=Start(); { y:=x.Begin(); x=y.End() }; x.Send() }
func Late(y Right) { x:=Start(); x=y.End(); {y:=x.Begin(); x=y.End()}; x.Send() }
func Mixed(z Left){ x:=Start(); y:=x.Begin(); x=y.End(); x=z; x.Send() }
func DifferentSlot() { x:=Start(); y:=x.Begin(); _,x=y.Pair(); x.Send() }
func TwoResults() { x:=Start(); y,_:=x.Two(); x=y.End(); x.Send() }
func WrongBack() { x:=Start(); y:=x.Begin(); x=y.Wrong(); x.Send() }
func Field(){ x:=Start(); y:=x.Field(); x=y.End(); x.Send() }
func Promoted(){ x:=Start(); y:=x.Nested(); x=y.End(); x.Send() }
func Dynamic() { x:=Open(); y:=x.Begin(); x=y.End(); x.Send() }
func ShadowFactory(){Start:=Open; x:=Start(); y:=x.Begin(); x=y.End(); x.Send()}
"#,
    );
    repo.put(
        "types.go",
        &TYPES.replace("type Left struct{}", "type Left struct{Field func() Right}"),
    );
    repo.put(
        "factory.go",
        r#"package mail
type OuterBox struct{ Right }
type DynamicBox interface{ Sender; Begin() Right }
func Open() DynamicBox { return Left{} }
func Start() Left {return Left{}}
func (Left) Begin() Right {return Right{}}
func (Left) Nested() OuterBox {return OuterBox{}}
func (Left) Two() (Right,int) {return Right{},1}
func (Left) Alt() Right {return Right{}}
func (Right) End() Left {return Left{}}
func (Right) Pair() (int,Left) {return 1,Left{}}
func (Right) Wrong() Sender {return Right{}}
"#,
    );
    let f = repo.open();
    for name in [
        "Lost",
        "Outer",
        "Shadow",
        "Inner",
        "Captured",
        "Reused",
        "Other",
        "Different",
        "NestedBlock",
        "Late",
        "Mixed",
        "DifferentSlot",
        "TwoResults",
        "WrongBack",
        "Field",
        "Promoted",
        "Dynamic",
        "ShadowFactory",
    ] {
        check(&f, name, &[]);
    }
}
#[test]
fn paired_updates_bound_proofs_and_keep_other_initializers_distinct() {
    let repo = Repo::new("");
    repo.put(
        "factory.go",
        r#"package mail
func Start() Left {return Left{}}
func (Left) Begin() Right {return Right{}}
func (Right) End() Left {return Left{}}
"#,
    );
    let f = repo.open();
    for (count, accept) in [(1, true), (16, true), (17, false)] {
        let steps = "    x = y.End(); y = x.Begin()\n".repeat(count);
        repo.put("use.go",&format!("package mail\nfunc Roll() {{\n    x := Start()\n    y := x.Begin()\n{steps}    x.Send(); y.Send()\n}}\n"));
        let left = format!("{}:6", count + 5);
        let right = format!("{}:16", count + 5);
        if accept {
            check(&f, "Roll", &[(&left, LEFT), (&right, RIGHT)]);
        } else {
            check(&f, "Roll", &[]);
        }
    }
    repo.put(
        "use.go",
        r#"package mail
func Distinct() {
    x:=Start()
    y:=x.Begin()
    z:=x.Begin()
    x=y.End()
    z=x.Begin()
    x.Send()
    y.Send()
    z.Send()
}
"#,
    );
    check(&f, "Distinct", &[("8:6", LEFT), ("9:6", RIGHT)]);
}

#[test]
fn package_constants_keep_their_named_scalar_across_repeated_specs_and_aliases() {
    let repo = Repo::new(
        r#"package mail
func Colors() {
    Red.Send()
    Green.Send()
    Blue.Send()
    Deep.Send()
    Alt.Send()
    Pink.Send()
    Either.Send()
}
func Override(Red Right) { Red.Send() }
func Local() { const Green Other = 1; Green.Send() }
func Shadow() { Blue := Decoy{}; Blue.Send() }
func Param(Red Sender) { Red.Send() }
"#,
    );
    let types = "package mail\ntype Tone uint8\ntype Other int\nfunc (Tone) Send() {}\nfunc (Other) Send() {}\n";
    repo.put("tone.go", types);
    let values = r#"package mail
const (
    Red Tone = iota + 30
    Green // repeats the previous typed initializer
    Blue
    Deep Other = 7
    Alt
    Pink = Green
    Either
)
"#;
    repo.put("palette.go", values);
    let alias = "package mail\nconst Alias = Pink\nfunc Draw() { Alias.Send() }\n";
    repo.put("alias.go", alias);
    let f = repo.open();
    let tone = "method:tone.go:Send:4";
    let other = "method:tone.go:Send:5";
    check(
        &f,
        "Colors",
        &[
            ("3:8", tone),
            ("4:10", tone),
            ("5:9", tone),
            ("6:9", other),
            ("7:8", other),
            ("8:9", tone),
            ("9:11", tone),
        ],
    );
    check(&f, "Override", &[("11:31", RIGHT)]);
    check(&f, "Local", &[]);
    check(&f, "Shadow", &[("13:38", DECOY)]);
    check(&f, "Param", &[]);
    check(&f, "Draw", &[("3:20", tone)]);
    let hint = |f: &CodeFacts| {
        f.expand("Draw", None, Some(50)).unwrap()["callees"][0]["receiver_binding"].clone()
    };
    assert_eq!(hint(&f), "go_package_constant");
    let p = repo.root.path().join("palette.go");
    let mtime = fs::metadata(&p).unwrap().modified().unwrap();
    repo.put("palette.go", &values.replace("= Green", "= Deep "));
    fs::File::options()
        .write(true)
        .open(&p)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    check(&f, "Draw", &[("3:20", other)]);
    repo.put(
        "alias.go",
        &alias.replace("const Alias = Pink", "var Alias Other"),
    );
    check(&f, "Draw", &[("3:20", other)]);
    assert_eq!(hint(&f), "go_package_variable");
    repo.put("alias.go", alias);
    check(&f, "Draw", &[("3:20", other)]);
    assert_eq!(hint(&f), "go_package_constant");
    drop(f);
    repo.put("palette.go", values);
    let f = repo.open();
    check(&f, "Draw", &[("3:20", tone)]);
    repo.put("tone.go", &types.replace("(Tone)", "(*Tone)"));
    check(&f, "Draw", &[]);
    repo.put("tone.go", types);
    check(&f, "Draw", &[("3:20", tone)]);
    let win = repo.root.path().join("palette_windows.go");
    fs::rename(&p, &win).unwrap();
    check(&f, "Draw", &[]);
    fs::rename(&win, &p).unwrap();
    check(&f, "Draw", &[("3:20", tone)]);
    fs::remove_file(&p).unwrap();
    check(&f, "Draw", &[]);
    repo.put("palette.go", values);
    check(&repo.open(), "Draw", &[("3:20", tone)]);
}

#[test]
fn const_bindings_reject_unsupported_specs_and_conflicting_scopes() {
    let repo = Repo::new("package mail\nfunc Draw() { Marker.Send() }\n");
    let types = "package mail\ntype Tone uint8\nfunc (Tone) Send() {}\n";
    repo.put("tone.go", types);
    let f = repo.open();
    for body in [
        "const ( A Tone = 1; B = 2; Marker )",
        "const ( A, B Tone = 1, 2; Marker )",
        "const ( A, Marker Tone = 1, 2 )",
        "const A Tone = 1; const ( Marker = A+1 )",
        "const Marker = A; const A = Marker",
        "const Marker = Other; var Other Tone",
        "const Marker = Other; const Other = Missing",
        "const Marker = Tone(1)",
        "const Marker = iota",
        "const Marker uint8 = 1",
        "const Marker Tone = 1; const Marker = 2",
        "const Marker Tone = 1; type Tone int",
        "const Marker Tone = 1; type uint8 interface{}",
        "const Marker Tone = 1; type Marker struct{}",
        "func Inner() { const Marker Tone = 1 }",
        "type Alias = Tone; const Marker Alias = 1",
        "const Marker = Alias; const Alias Tone = 2; var Alias Tone",
    ] {
        repo.put("values.go", &format!("package mail\n{body}\n"));
        check(&f, "Draw", &[]);
    }
    let values = "package mail\nconst Marker Tone = 1\n";
    repo.put("values.go", values);
    check(&f, "Draw", &[("2:21", "method:tone.go:Send:3")]);
    repo.put(
        "dup.go",
        "//go:build custom\n\npackage mail\nconst Marker = 2\n",
    );
    check(&f, "Draw", &[]);
    fs::remove_file(repo.root.path().join("dup.go")).unwrap();
    repo.put("values.go", "package mail\n");
    repo.put("extra_test.go", values);
    check(&f, "Draw", &[]);
    repo.put("values.go", values);
    repo.put(
        "use.go",
        "package mail\nimport . \"external\"\nfunc Draw() { Marker.Send() }\n",
    );
    check(&f, "Draw", &[]);
    repo.put(
        "use.go",
        "package mail\nimport Marker \"external\"\nfunc Draw() { Marker.Send() }\n",
    );
    check(&f, "Draw", &[]);
}
#[test]
fn compact_const_specs_allow_only_the_last_implicit_separator() {
    let repo = Repo::new("package mail\nfunc Draw() { Marker.Send() }\n");
    let types = "package mail\ntype Tone uint8\nfunc (Tone) Send() {}\n";
    repo.put("tone.go", types);
    let f = repo.open();
    for body in [
        "const ( A Tone = iota + 1; _; Marker )",
        "const ( A Tone = 1; B = A; Marker = B )",
        "const ( A Tone = 1; Marker = A )\nconst ( B Tone = 3 )",
    ] {
        repo.put("values.go", &format!("package mail\n{body}\n"));
        check(&f, "Draw", &[("2:21", "method:tone.go:Send:3")]);
    }
    for body in [
        "const ( A Tone = 1 Marker = A )",
        "const ( A Tone = 1; Marker = A",
        "const ( A Tone = 1; Marker = A )\nfunc broken( {}",
        "const ( A Tone = 1; Marker = A )\nconst ( B = )",
        "const ( A Tone = 1; Marker = A,, )",
        "const ( A Tone = 1; Marker = A )\nfunc (*Tone) Send() {}",
    ] {
        repo.put("values.go", &format!("package mail\n{body}\n"));
        check(&f, "Draw", &[]);
    }
}

#[test]
fn immediate_constant_method_requires_a_unique_unaddressable_value_at_both_ends() {
    let source = "package mail\nfunc Draw() { Ink.Mix().Send() }\n";
    let repo = Repo::new(source);
    let types = "package mail\ntype Tone int\ntype Paint struct{}\ntype Slate struct{}\nfunc (Paint) Send() {}\nfunc (Slate) Send() {}\n";
    let values = "package mail\nconst Blue Tone = 1\nconst Ink = Blue\n";
    let transform = "package mail\nfunc (Tone) Mix() Paint { return Paint{} }\n";
    repo.put("tone.go", types);
    repo.put("values.go", values);
    repo.put("mix.go", transform);
    let f = repo.open();
    let yes = &[("2:24", "method:tone.go:Send:5")];
    check(&f, "Draw", yes);
    for alt in [
        transform.replace("(Tone)", "(*Tone)"),
        transform.replace("Mix()", "Mix(x int)"),
        transform.replace("Paint { return Paint{}", "*Paint { return &Paint{}"),
        transform.replace("Paint { return Paint{}", "any { return Paint{}"),
        transform.replace("package mail", "package mail\nimport . \"elsewhere\""),
        format!("{transform}func (Tone) Mix() Slate {{ return Slate{{}} }}\n"),
        "package mail\nfunc (Tone) Mix() (Paint, int) { return Paint{}, 0 }\n".to_owned(),
        "package mail\nfunc (Tone) Mix() *Paint { return nil }; func (Paint) Next() Slate {return Slate{}}\n".to_owned(),
        "package mail\nfunc (Tone) Mix() Paint\n".to_owned(),
    ] {
        repo.put("mix.go", &alt);
        check(&f, "Draw", &[]);
    }
    // The test fixture already provides a Decoy. A second declaration must
    // invalidate the result even though it defines the requested method.
    repo.put("tone.go", &types.replace("Slate", "Decoy"));
    repo.put("mix.go", &transform.replace("Paint", "Decoy"));
    check(&f, "Draw", &[]);
    repo.put("tone.go", types);
    repo.put("mix.go", &transform.replace("Paint", "Slate"));
    check(&f, "Draw", &[("2:24", "method:tone.go:Send:6")]);
    repo.put("mix.go", transform);
    repo.put("tone.go", &types.replace("(Paint)", "(*Paint)"));
    check(&f, "Draw", &[]);
    repo.put("tone.go", types);
    check(&f, "Draw", yes);
    repo.put(
        "conflict.go",
        "//go:build optional\n\npackage mail\nfunc (Tone) Mix() Slate { return Slate{} }\n",
    );
    check(&f, "Draw", &[]);
    fs::remove_file(repo.root.path().join("conflict.go")).unwrap();
    check(&f, "Draw", yes);
    fs::remove_file(repo.root.path().join("values.go")).unwrap();
    check(&f, "Draw", &[]);
    repo.put("values.go", values);
    drop(f);
    check(&repo.open(), "Draw", yes);
}

#[test]
fn final_semicolon_at_eof_does_not_hide_an_invalid_last_declaration() {
    let repo = Repo::new("package mail\nfunc Use(v Outer) { v.inner.Send() }\n");
    let f = repo.open();
    for (suffix, valid) in [
        ("}", true),
        ("}\n", true),
        ("", false),
        ("}\ntype Broken struct{", false),
        ("}\n// final comment", true),
        ("}", true),
    ] {
        repo.put(
            "boxes.go",
            &format!("package mail\ntype Outer struct{{ inner *Left {suffix}"),
        );
        if valid {
            check(&f, "Use", &[("2:28", LEFT)]);
        } else {
            check(&f, "Use", &[]);
        }
    }
}

// Verify member depth and scope against same-name methods on other types.
#[test]
fn promoted_fields_propagate_only_the_unique_shallowest_type() {
    let repo = Repo::new("package mail\nfunc Use(v Outer) {\n    v.inner.Send()\n}\n");
    let f = repo.open();
    for (members, choice) in [
        ("Via", Some(LEFT)),
        ("Via; *B", Some(RIGHT)),
        ("A; B", None),
        ("Via; Also", None),
        ("A; Mask", None),
        ("Via; Mask", None),
        ("Via; Unknown", None),
        ("Via; Sender", None),
        ("Via; Alias", None),
        ("*Outer", None),
        ("Via; inner Right", Some(RIGHT)),
        ("A; inner Sender", None),
        ("A; inner func() Left", None),
        ("Via", Some(LEFT)),
    ] {
        repo.put("boxes.go",&format!("package mail\ntype A struct{{ inner *Left }}\ntype B struct{{ inner Right }}\ntype Via struct{{ *A }}\ntype Also struct{{ A }}\ntype Mask struct{{}}\nfunc (Mask)inner() Right{{ return Right{{}} }}\ntype Alias=B\ntype Outer struct{{ {members} }}"));
        check(
            &f,
            "Use",
            &choice.map(|t| ("3:12", t)).into_iter().collect::<Vec<_>>(),
        );
    }
    repo.put(
        "override.go",
        "package mail\nfunc (Outer) inner() Right{return Right{}}",
    );
    check(&f, "Use", &[]);
    repo.put(
        "override.go",
        "package mail\nfunc (Outer) other() Right{return Right{}}",
    );
    check(&f, "Use", &[("3:12", LEFT)]);
}

#[test]
fn asserted_values_and_if_initializers_keep_their_own_scopes() {
    let repo = Repo::new(
        r#"package mail
func Checked(x any){
    y, ok := x.(*Left)
    if ok { y.Send() }
}
func Guard(x any, y Sender) {
    if y, ok := x.(Left); ok { y.Send() }
    if y, ok := x.(Right); ok { y.Send() }
    y.Send()
}
func Factory(x any){
    if y:=Take(x); y!=nil { y.Send() }
}
func Unknown(x any) {
    y, ok := x.(Sender)
    _=ok
    y.Send()
}
func Reuse(x any, y Sender) { y, ok := x.(Left); if ok { y.Send() } }
func Mutate(x any) { y,ok:=x.(Left); if ok {y=Right{}; y.Send()} }
func Second(x any) { _,y := x.(Left); y.Send() }
func Escape(x any){if y,ok:=x.(Left);ok { func(){y=Right{}}(); y.Send() }}
func Existing(x any,y Sender){var ok bool; if y,ok=x.(Left);ok { y.Send() }}
func Shadow(x any){type Left Right; y,ok := x.(Left); if ok {y.Send()}}
func Generic[Left Sender](x any){if y,ok:=x.(Left); ok {y.Send()}}
func Alternate(x any){if y,ok:=x.(Left);ok{var y Right; y.Send()}}
"#,
    );
    repo.put("get.go", "package mail\nfunc Take(any)*Left{return nil}");
    let f = repo.open();
    check(&f, "Checked", &[("4:14", LEFT)]);
    check(&f, "Guard", &[("7:33", LEFT), ("8:34", RIGHT)]);
    check(&f, "Factory", &[("12:30", LEFT)]);
    check(&f, "Alternate", &[("26:58", RIGHT)]);
    for name in [
        "Unknown", "Reuse", "Mutate", "Second", "Escape", "Existing", "Shadow", "Generic",
    ] {
        check(&f, name, &[]);
    }
    repo.put("get.go", "package mail\nfunc Take(any)*Right{return nil}");
    check(&f, "Factory", &[("12:30", RIGHT)]);
    repo.put("get.go", "package mail\nfunc Take(any)Sender{return nil}");
    check(&f, "Factory", &[]);
}

// A receiver can take a new value without changing its declared type.
// Require the source of every assignment and recheck its signature on edits.
#[test]
fn receiver_handoffs_require_a_stable_signature_and_pointer_shape() {
    let repo = Repo::new(
        r#"package mail
func (v *Left) Run(ok bool) (next *Left, err error) {
    v.Send()
    if ok { next, err = v.Find() } else { next, err = v.Next() }
    if next != nil { v = next }
    v.Send()
    return
}
func (v *Left) Alias(){
    copy := v
    for { v = copy.Get(); v.Send(); break }
}
func (v *Left) Same(x *Left){ v=x; v.Send() }
func (v *Left) Mix(x *Left){ v=x; v=nil; v.Send() }
func (v *Left) Capture(x *Left){ func(){ v=x }(); v.Send() }
func (v *Left) Other(x *Right){ v=x; v.Send() }
func (v *Left) Value(x Left){ v=x; v.Send() }
func (v *Left) Opaque(x Sender){ v=x; v.Send() }
func (v *Left) Change(x *Left){ x=bad(); v=x; v.Send() }
func (v *Left) Hidden(x *Left){ if true { x:= Right{}; v=x }; v.Send() }
func (v *Left) Move(x *Left){ copy:=v; copy=x; v=copy.Get(); v.Send() }
func (v *Left) Unknown(){ copy:=v; v=copy.Get(); v=bad(); v.Send() }
"#,
    );
    let sig="package mail\nfunc(v *Left) Find() (*Left,error){return v,nil}\nfunc(v *Left) Next() (*Left,error){return v,nil}\nfunc(v *Left) Get() *Left{return v}\n";
    repo.put("calls.go", sig);
    let f = repo.open();
    for name in [
        "Mix", "Capture", "Other", "Value", "Opaque", "Change", "Hidden", "Move", "Unknown",
    ] {
        check(&f, name, &[]);
    }
    check(&f, "Same", &[("13:37", LEFT)]);
    check(&f, "Run", &[("3:6", LEFT), ("6:6", LEFT)]);
    check(&f, "Alias", &[("11:28", LEFT)]);
    for out in ["Left", "*Right", "Sender", "*Left,error", "[]Left"] {
        repo.put(
            "calls.go",
            &sig.replace("Next() (*Left,error)", &format!("Next() ({out},error)"))
                .replace("Get() *Left", &format!("Get() ({out})")),
        );
        check(&f, "Run", &[]);
        check(&f, "Alias", &[]);
    }
    repo.put("calls.go", sig);
    check(&repo.open(), "Run", &[("3:6", LEFT), ("6:6", LEFT)]);
    check(&repo.open(), "Alias", &[("11:28", LEFT)]);
}

#[test]
fn fresh_sibling_literals_and_indexed_children_rebind_conservatively() {
    let repo = Repo::new(
        r#"package mail
func (v *Parent) Run(i int){
    if i==0 { child := Parent{}; _=child; v=v.nodes[0] }
    if i==1 { child := &Parent{}; v=child }
    v.Send()
}
func (v *Parent) Build(){
    if true { child:=&Parent{}; v=child }
    if true { child:=&Parent{}; v=child }
    v.Send()
}
func (v *Parent) Hidden(){ child:=&Parent{}; if true { child:=Right{}; v=child }; v.Send() }
func (v *Parent) Wrong(){ child:=&Right{}; v=child; v.Send() }
func (v *Parent) Reused(){ child:=&Parent{}; child=bad(); v=child; v.Send() }
func (v *Parent) Shadow(){ type Parent Right; child:=&Parent{}; v=child; v.Send() }
func (v *Parent) Other(base *Parent){ v=base.nodes[0]; v.Send() }
func (v *Parent) Rebind(){ v=v.nodes[0]; func(){v=bad()}(); v.Send() }
"#,
    );
    const P: &str = "method:tree.go:Send:3";
    let f = repo.open();
    for nodes in [
        "[]*Parent",
        "[]Parent",
        "[]*Right",
        "[]Sender",
        "map[int]*Parent",
        "[]*Parent; nodes []*Right",
        "[]*Parent",
    ] {
        repo.put(
            "tree.go",
            &format!(
                "package mail\ntype Parent struct{{nodes {nodes}}}\nfunc(*Parent) Send() {{}}\n"
            ),
        );
        if nodes == "[]*Parent" {
            check(&f, "Run", &[("5:6", P)]);
        } else {
            check(&f, "Run", &[]);
        }
        check(&f, "Build", &[("10:6", P)]);
        for n in ["Hidden", "Wrong", "Reused", "Shadow", "Other", "Rebind"] {
            check(&f, n, &[]);
        }
    }
}

#[test]
fn named_return_from_a_parameter_method_rechecks_the_actual_result_type() {
    let repo = Repo::new(
        r#"package mail
func Use(r *Factory)(c *Left){
    c=r.Create()
    c.Send()
    return
}
func Later(r *Factory)(c *Left){ c.Send(); c=r.Create(); return }
func Branch(r *Factory)(c *Left){ if true { c=r.Create() }; c.Send(); return }
func Captured(r *Factory)(c *Left){ func(){c=r.Create()}(); c.Send(); return }
func Existing(r *Factory)(c Sender){ c=r.Create(); c.Send(); return }
func Rebound(r *Factory)(c *Left){ r=other(); c=r.Create(); c.Send(); return }
func Shadow(r *Factory)(c *Left){ {r:=other(); c=r.Create()}; c.Send(); return }
func Twice(r *Factory)(c *Left){ c=r.Create(); c=r.Create(); c.Send(); return }
"#,
    );
    let f = repo.open();
    for out in ["*Left", "Left", "*Right", "Sender", "*Left,error", "*Left"] {
        repo.put("create.go",&format!("package mail\ntype Factory struct{{}}\nfunc (x *Factory) Create() ({out}){{panic(0)}}\n"));
        if out == "*Left" {
            check(&f, "Use", &[("4:6", LEFT)]);
        } else {
            check(&f, "Use", &[]);
        }
        for n in [
            "Later", "Branch", "Captured", "Existing", "Rebound", "Shadow", "Twice",
        ] {
            check(&f, n, &[]);
        }
    }
}

// Additional bindings still depend on the original package facts at refresh.
#[test]
fn sibling_writes_require_the_same_fresh_literal_in_each_branch() {
    let repo = Repo::new("");
    let f = repo.open();
    for last in ["&Left{}", "Left{}", "&Right{}", "NewLeft()", "&Left{}"] {
        repo.put("use.go",&format!("package mail\nfunc(v *Left) Use(ok bool){{\n if ok{{ child:=&Left{{}}; v=child }}\n child:=&Left{{}}\n v=child\n child={last}\n v.Send()\n}}\n"));
        if last == "&Left{}" {
            check(&f, "Use", &[("7:3", LEFT)]);
        } else {
            check(&f, "Use", &[]);
        }
    }
    for write in [
        "func(){ child=&Left{} }()",
        "child=Right{}",
        "child,other=&Left{},nil",
        "child=new(Left)",
        "(child)=&Left{}",
    ] {
        repo.put("use.go",&format!("package mail\nfunc(v *Left) Use(){{ child:=&Left{{}}; v=child; {write}; v.Send() }}\n"));
        check(&f, "Use", &[]);
    }
}

#[test]
fn checked_named_factory_and_allocation_fallback_revalidate_origins() {
    let repo = Repo::new(
        r#"package mail
func Use()(v *Left,r *Factory){
    r=NewFactory()
    v=r.Create()
    v.Send()
    r.Send()
    return
}
func Before()(v *Left,r *Factory){ v=r.Create(); r=NewFactory(); v.Send(); return }
func Reject(NewFactory func()*Factory)(r *Factory){r=NewFactory();r.Send();return}
func Missing()(r *Factory){r=unknown();r.Send();return}
func Loop(r *Factory){
    x:=r.Create()
    if x==nil {x=new(Left)}
    x.Send()
}
func AltType(r *Factory){x:=r.Create();x=new(Right);x.Send()}
func Mask(r *Factory,new func(any)any){x:=r.Create(); x=new(Left); x.Send()}
"#,
    );
    let f = repo.open();
    const F: &str = "method:foo.go:Send:3";
    for ret in [
        "*Factory",
        "Factory",
        "*Right",
        "Sender",
        "*Factory,error",
        "*Factory",
    ] {
        repo.put("foo.go",&format!("package mail\ntype Factory struct{{}}\nfunc(*Factory)Send(){{}}\nfunc NewFactory()({ret}){{panic(0)}}\n"));
        for out in ["*Left", "Left", "*Right", "Sender", "*Left,error"] {
            repo.put(
                "get.go",
                &format!("package mail\nfunc(*Factory) Create() ({out}){{panic(0)}}\n"),
            );
            let mut ok = vec![];
            if ret == "*Factory" {
                if out == "*Left" {
                    ok.push(("5:6", LEFT));
                }
                ok.push(("6:6", F));
            }
            check(&f, "Use", &ok);
            if out == "*Left" {
                check(&f, "Loop", &[("15:6", LEFT)]);
            } else {
                check(&f, "Loop", &[]);
            }
            // A different but matching declaration must switch to Right.
            if out == "*Right" {
                check(&f, "AltType", &[("17:54", RIGHT)]);
            } else {
                check(&f, "AltType", &[]);
            }
            for name in ["Reject", "Missing", "Before", "Mask"] {
                check(&f, name, &[]);
            }
        }
    }
    repo.put(
        "get.go",
        "package mail\nfunc(*Factory) Create()*Left{return nil}\nfunc new(Left)*Left{return nil}\n",
    );
    check(&f, "Loop", &[]);
}

#[test]
fn go_for_header_alias_and_label_have_lexical_boundaries() {
    let repo = Repo::new(
        r#"package mail
func (x *Left) Walk(){
    for p:=x; p!=nil; p=p.Parent() { p.Send() }
    for _,p:=range []Right{} { _=p }
    for p:=x; p!=nil; p=p.Parent() { p.Send() }
}
func Visit(s *Batch){
again:
    for _,v:=range s.list { _=v; continue again }
    for _,v:=range s.list { v.Send() }
}
func Other(x *Left){ for p:=x;p!=nil;p=p.Parent(){ p=unknown(); p.Send() } }
func Capture(x *Left){ for p:=x;p!=nil;p=p.Parent(){ func(){ p=p.Parent() }(); p.Send() } }
func Opaque(x Sender){ for p:=x;p!=nil;p=p.Parent(){ p.Send() } }
func Override(x *Left){ for p:=x;p!=nil;p=p.Parent(){ var p Right; p.Send() } }
func Missing(x *Left){ for p:=x;p!=nil;p=p.Parent(){ }; p.Send() }
"#,
    );
    let f = repo.open();
    for out in ["*Left", "*Right", "Sender", "Left", "*Left"] {
        repo.put("step.go",&format!("package mail\nfunc (x *Left) Parent() ({out}){{panic(0)}}\ntype Batch struct{{list []*Left}}\n"));
        check(&f, "Visit", &[("10:30", LEFT)]);
        if out == "*Left" {
            check(&f, "Walk", &[("3:39", LEFT), ("5:39", LEFT)]);
        } else {
            check(&f, "Walk", &[]);
        }
        check(&f, "Override", &[("15:69", RIGHT)]);
        for name in ["Other", "Capture", "Opaque", "Missing"] {
            check(&f, name, &[]);
        }
    }
}

#[test]
fn index_initializers_follow_the_value_type_in_their_own_block() {
    let repo = Repo::new(
        r#"package mail
func Guard(t *Table, x Sender) {
    if x:=t.values["name"]; x!=nil { x.Send() } else { x.Send() }
    x.Send()
}
func Invalid(t *Table) {
    if x:=t.values["name"]; x!=nil { x=&Right{}; x.Send() }
}
func Different(t *Table, x Sender) {
    if x=t.values["name"]; x!=nil { x.Send() }
}
func Other(t *Table) {
    if x:=t.values["name"]; x!=nil { func(){x=&Right{}}(); x.Send() }
}
func Outer(t *Table, x string){
    if x:=t.values[x]; x!=nil { x.Send() }
}
"#,
    );
    let f = repo.open();
    for (ty, id) in [
        ("*Left", Some(LEFT)),
        ("*Right", Some(RIGHT)),
        ("Sender", None),
        ("*Left", Some(LEFT)),
    ] {
        repo.put(
            "table.go",
            &format!("package mail\ntype Table struct{{ values map[string]{ty} }}\n"),
        );
        if let Some(id) = id {
            check(&f, "Guard", &[("3:39", id), ("3:57", id)]);
            check(&f, "Outer", &[("16:34", id)]);
        } else {
            check(&f, "Guard", &[]);
            check(&f, "Outer", &[]);
        }
        for name in ["Invalid", "Different", "Other"] {
            check(&f, name, &[]);
        }
    }
}

#[test]
fn unwritten_named_value_is_local_even_without_an_initializer() {
    let repo = Repo::new(
        r#"package mail
func Read()(x Record, err error){
    x.Send()
    return
}
func Reassign()(x Record){x.Send(); x=other(); return}
func Unknown()(x Sender){x.Send();return}
func Pointer()(x *Record){x.Send();return}
func Mixed()(x Record){func(){x=other()}();x.Send();return}
func Hidden[Record Sender]()(x Record){x.Send();return}
func Parenthesized()(x Record){(x)=other();x.Send();return}
"#,
    );
    let f = repo.open();
    for ty in [
        "[16]byte",
        "struct{}",
        "= Sender",
        "interface{Send()}",
        "[8]byte",
    ] {
        repo.put(
            "records.go",
            &format!("package mail\ntype Record {ty}\nfunc (x *Record) Send() {{}}\n"),
        );
        if matches!(ty, "= Sender" | "interface{Send()}") {
            check(&f, "Read", &[]);
        } else {
            check(&f, "Read", &[("3:6", "method:records.go:Send:3")]);
        }
        for name in [
            "Reassign",
            "Unknown",
            "Pointer",
            "Mixed",
            "Hidden",
            "Parenthesized",
        ] {
            check(&f, name, &[]);
        }
    }
}

#[test]
fn all_tuple_names_and_captured_writes_are_checked_before_accepting_a_fresh_shadow() {
    let repo = Repo::new(
        r#"package mail
func Read(){
    _=func() {var x Sender; x=Right{}; _=x}
    _,x,ok:=decode()
    if ok {
        x:=x.Select()
        x.Send()
    }
    x.Send()
}
func Reused(x Sender){ _,x,ok:=decode();if ok{x.Send()} }
func ReusedLocal(){ var x Sender; _,x,ok:=decode();if ok{x.Send()} }
func ReusedAfter(){ _,x,ok:=decode();x,v:=Right{},2;_,_=ok,v;x.Send() }
func Later(){ _,x,ok:=decode();if ok{x:=x.Select(); x=other(); x.Send()} }
func Capture(){ _,x,ok:=decode();if ok{_=func(){x=other()};x.Send()} }
func CapturedEarlier() {
    var x Sender
    _=func(){x=Right{}}
    _,x,ok:=decode()
    if ok{x.Send()}
}
"#,
    );
    let f = repo.open();
    for t in ["Right", "Left", "Sender", "Right"] {
        repo.put("decode.go",&format!("package mail\nfunc decode()(int,Left,bool){{panic(1)}}\nfunc (Left) Select() {t}{{panic(1)}}\n"));
        if t == "Sender" {
            check(&f, "Read", &[("9:6", LEFT)]);
        } else {
            check(
                &f,
                "Read",
                &[
                    ("7:10", if t == "Left" { LEFT } else { RIGHT }),
                    ("9:6", LEFT),
                ],
            );
        }
        for name in [
            "Reused",
            "ReusedLocal",
            "ReusedAfter",
            "Later",
            "Capture",
            "CapturedEarlier",
        ] {
            check(&f, name, &[]);
        }
    }
}

#[test]
fn named_generic_sequence_projects_only_an_explicit_field_argument() {
    let repo = Repo::new(
        r#"package mail
type Branch[T any] struct { children Row[*Branch[T]] }
func (b *Branch[A]) Send() {}
func (b *Branch[A]) Walk(){
    b.children.Send()
    b.children[0].Send()
    c:=b.children[0]
    c.Send()
    for _,child:=range b.children {child.Send()}
}
func (b *Branch[A]) Key(){for i:=range b.children {i.Send()}}
type Host[T any] struct {items Row[*Port[T]]}
func (h Host[T]) Call(){ h.items[0].Send() }
"#,
    );
    let base="package mail\ntype Row[Item any] []Item\nfunc (r Row[B]) Send(){}\ntype Port[Z any] struct{}\nfunc (Port[Z]) Send(){}\n";
    repo.put("row.go", base);
    let f = repo.open();
    let own = "method:row.go:Send:3";
    let child = "method:use.go:Send:3";
    let port = "method:row.go:Send:5";
    let walk = [
        ("5:15", own),
        ("6:18", child),
        ("8:6", child),
        ("9:41", child),
    ];
    for ty in [
        "[]Item", "[3]Item", "[]Left", "[]Sender", "[][]Item", "[]*Item", "[]Item",
    ] {
        repo.put("row.go", &base.replace("[]Item", ty));
        if matches!(ty, "[]Item" | "[3]Item") {
            check(&f, "Walk", &walk);
            check(&f, "Call", &[("13:36", port)]);
        } else {
            check(&f, "Walk", &[("5:15", own)]);
            check(&f, "Call", &[]);
        }
        check(&f, "Key", &[]);
    }
    repo.put("also.go", "package mail\ntype Row[T any] []T\n");
    check(&f, "Walk", &[]);
    check(&f, "Call", &[]);
    repo.put("also.go", "package mail\n");
    check(&repo.open(), "Walk", &walk);
    for edit in [
        base.replace("Port[Z any]", "Port[Z,W any]"),
        base.replace("Port[Z any] struct{}", "Port[Z any] interface{Send()}"),
        base.replace("type Port[Z any] struct{}", "type Port[Z any] = Branch[Z]"),
    ] {
        repo.put("row.go", &edit);
        check(&f, "Call", &[]);
    }
}

#[test]
fn a_type_parameter_alone_never_selects_a_generic_element_owner() {
    let repo = Repo::new(
        r#"package mail
type Row[Item any] []Item
type Box[T any] struct{}
func (*Box[A]) Send(){}
type Host[Box Sender] struct{
    v Row[Box]
    w Row[*Box]
    a Row[external.Box[int]]
    b Row[**Box[int]]
    c Row[Box[int]]
    d Row[Item[int]]
}
func (h Host[A]) Read(){
    h.v[0].Send()
    h.w[0].Send()
    h.a[0].Send()
    h.b[0].Send()
    h.c[0].Send()
    h.d[0].Send()
}
"#,
    );
    check(&repo.open(), "Read", &[]);
}

const PLATFORM_CALLER: &str = "package mail\nfunc Guarded(box Envelope) {\n box.Send()\n}\n";
const PLATFORM_DECL: &str = "package mail\ntype Envelope struct{}\nfunc (Envelope) Send() {}\n";

fn with_guard(tag: &str, source: &str) -> String {
    format!("//go:build {tag}\n// +build {tag}\n\n{source}")
}

#[test]
fn mutually_exclusive_platform_files_do_not_hide_the_active_receiver() {
    let repo = Repo::new(&with_guard("!js", PLATFORM_CALLER));
    repo.put("portable.go", &with_guard("!js", PLATFORM_DECL));
    repo.put("transport_js.go", PLATFORM_DECL);
    repo.put(
        "unguarded.go",
        "package mail\nfunc Plain(box Envelope) { box.Send() }\n",
    );
    let expected = &[("6:5", "method:portable.go:Send:6")];
    let f = repo.open();
    check(&f, "Guarded", expected);
    check(&f, "Plain", &[]);
    let answer = f.expand("Guarded", None, Some(50)).unwrap();
    assert_eq!(
        answer["callees"][0]["receiver_binding"],
        "go_parameter [!js]"
    );
    let move_file = |src: &str, dst: &str| {
        fs::rename(repo.root.path().join(src), repo.root.path().join(dst)).unwrap()
    };
    move_file("transport_js.go", "transport_zz.go");
    check(&f, "Guarded", &[]);
    move_file("transport_zz.go", "transport_js.go");
    check(&f, "Guarded", expected);
    repo.put("rival.go", "package mail\nfunc (Envelope) Send() {}\n");
    check(&f, "Guarded", &[]);
    fs::remove_file(repo.root.path().join("rival.go")).unwrap();
    check(&f, "Guarded", expected);
    let path = repo.root.path().join("use.go");
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();
    repo.put("use.go", &with_guard("!zz", PLATFORM_CALLER));
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    check(&f, "Guarded", &[]);
    drop(f);
    repo.put("use.go", &with_guard("!js", PLATFORM_CALLER));
    check(&repo.open(), "Guarded", expected);
}

#[test]
fn platform_suffix_requires_a_provably_contradictory_build_tag() {
    let repo = Repo::new("");
    let f = repo.open();
    for (guard, other, disjoint) in [
        ("!linux", "port_linux_amd64.go", true),
        ("!amd64", "port_linux_amd64.go", true),
        ("!linux", "port_linux.go", true),
        ("!linux", "linux_amd64.go", false),
        ("!linux", "linux.go", false),
        ("!linux", "port_lInux.go", false),
        ("!linux", "port_linux_future.go", false),
        ("!linux", "port_linux_js.go", false),
        ("!linux", "port.alt_linux.go", false),
        ("!mobile", "port_mobile.go", false),
        ("!go1.18", "port_go1.18.go", false),
        ("!arm", "port_arm64.go", false),
        ("!js", "port_js_wasm.go", true),
        ("!js", "port_wasm.go", false),
        ("!js", "port_notjs.go", false),
        ("js", "port_js.go", false),
        ("windows", "port_js.go", false),
    ] {
        repo.put("use.go", &with_guard(guard, PLATFORM_CALLER));
        repo.put("portable.go", &with_guard(guard, PLATFORM_DECL));
        repo.put(other, PLATFORM_DECL);
        let expected = &[("6:5", "method:portable.go:Send:6")];
        check(&f, "Guarded", if disjoint { expected } else { &[] });
        fs::remove_file(repo.root.path().join(other)).unwrap();
    }
}

#[test]
fn platform_exclusion_applies_to_test_callers_and_local_function_bodies() {
    let repo = Repo::new("package mail\n");
    repo.put(
        "use_test.go",
        &with_guard(
            "!windows",
            "package mail\nfunc Exercise() {\n makeBox().Send()\n}\n",
        ),
    );
    let body = format!("{PLATFORM_DECL}func makeBox() Envelope {{ return Envelope{{}} }}\n");
    repo.put("factory.go", &with_guard("!windows", &body));
    repo.put("factory_windows_test.go", &body);
    let f = repo.open();
    check(&f, "Exercise", &[("6:11", "method:factory.go:Send:6")]);
    let answer = f.expand("Exercise", None, Some(50)).unwrap();
    assert!(
        answer["callees"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["to"]["id"] == "function:factory.go:makeBox:7"
                && r["receiver_binding"] == "go_package_function [!windows]"
                && r["evidence"]["confidence"] == "static"),
        "{answer}"
    );
    repo.put("rival_test.go", &body);
    check(&f, "Exercise", &[]);
}

#[test]
fn explicit_factories_in_generic_bodies_preserve_the_concrete_receiver() {
    let repo = Repo::new(
        r#"package mail
func BuildItems[T comparable](xs ...T) {
    a := Create[T](len(xs))
    for range xs { a.Send() }
    b := NewQueue[T]()
    b.Send()
}
type Client[K comparable] struct{}
func (c *Client[U]) Copy() {
    copied := NewQueue[U]()
    copied.Send()
    allocated := make(Queue[U], 3)
    allocated.Send()
}
"#,
    );
    let types = r#"package mail
type Queue[E comparable] map[E]struct{}
func (*Queue[E]) Send() {}
type Backup[E comparable] struct{}
func (*Backup[E]) Send() {}
func Create[E comparable](n int) *Queue[E] { return nil }
func NewQueue[E comparable]() *Queue[E] { return nil }
"#;
    let queue = "method:origin.go:Send:3";
    let backup = "method:origin.go:Send:5";
    repo.put("origin.go", types);
    let f = repo.open();
    let expect = |factory| {
        check(&f, "BuildItems", &[("4:21", queue), ("6:6", factory)]);
        check(&f, "Copy", &[("11:11", factory), ("13:14", queue)]);
    };
    expect(queue);
    repo.put(
        "origin.go",
        &types.replace(
            "NewQueue[E comparable]() *Queue",
            "NewQueue[E comparable]() *Backup",
        ),
    );
    expect(backup);
    repo.put(
        "origin.go",
        &types.replace(
            "NewQueue[E comparable]() *Queue[E]",
            "NewQueue[E comparable]() Sender",
        ),
    );
    check(&f, "BuildItems", &[("4:21", queue)]);
    check(&f, "Copy", &[("13:14", queue)]);
    repo.put("origin.go", types);
    repo.put("alternate.go", "//go:build vendor\n\npackage mail\nfunc NewQueue[E comparable]() *Backup[E] { return nil }\n");
    check(&f, "BuildItems", &[("4:21", queue)]);
    fs::remove_file(repo.root.path().join("alternate.go")).unwrap();
    expect(queue);
}

#[test]
fn generic_factory_and_make_must_not_turn_local_names_into_package_bindings() {
    let repo = Repo::new(
        r#"package mail
type Envelope[T any] struct{}
func (Envelope[E]) Send() {}
type Queue[T any] map[string]T
func (Queue[E]) Send() {}
func Build[T any]() Envelope[T] { return Envelope[T]{} }
func Pick[Left Sender]() Left { panic("no") }
func Bare[T Sender]() { x := Pick[T](); x.Send() }
func Shadow[T any](Build []func() Right, i int) { x := Build[i](); x.Send() }
func Unknown[T any]() { x := Build[T,T](); x.Send() }
func Local[T any](make []func() Right) { x := make[0](); x.Send() }
func GenericMake[T any](make func(int) Right) { x := make(3); x.Send() }
func UnknownMake[T any]() { type Queue[X any] map[string]Right; x := make(Queue[T]); x.Send() }
func (q Envelope[T]) Ambiguous(Build []func() Right, i int) { x := Build[i](); x.Send() }
func (q Envelope[T]) BareValue(v T) { _ = q; var u Sender = Right{}; _ = v; u.Send() }
func Shadowed[Left Sender](v Left) { v.Send() }
func Receiver[T Sender](v T) { v.Send() }
func NoTypeGuess[T any](xs []func() Right, idx int) { Build := xs; x := Build[idx](); x.Send() }
"#,
    );
    let f = repo.open();
    for name in [
        "Bare",
        "Shadow",
        "Unknown",
        "Local",
        "GenericMake",
        "UnknownMake",
        "Ambiguous",
        "BareValue",
        "Shadowed",
        "Receiver",
        "NoTypeGuess",
    ] {
        check(&f, name, &[]);
    }
}

#[test]
fn go_field_projections_preserve_nested_values_and_pointer_boundaries() {
    let repo = Repo::new(
        r#"package mail
func NestedFields(x Batch) {
 for _, group := range x.groups {
  for _, member := range group {
   member.Send()
  }
 }
 x.groups[0][0].Send()
 (*x.pending)[0].Send()
}
type Page[T any] struct{}
func (*Page[T]) Send() {}
type Pages[T any] struct { data *[]*Page[T] }
func (p *Pages[T]) Visit() {
 (*p.data)[0].Send()
}
"#,
    );
    let defs = "package mail\ntype Batch struct {groups [][]*Left; pending *[]Right}\n";
    repo.put("batch.go", defs);
    let f = repo.open();
    let verify = |who| {
        check(
            &f,
            "NestedFields",
            &[("5:10", who), ("8:16", who), ("9:17", RIGHT)],
        )
    };
    verify(LEFT);
    check(&f, "Visit", &[("15:14", "method:use.go:Send:12")]);
    repo.put("batch.go", &defs.replace("[][]*Left", "[][]Right"));
    verify(RIGHT);
    for unsupported in ["[]*Left", "[][]Sender", "[][][]Left", "[][]Foreign"] {
        repo.put("batch.go", &defs.replace("[][]*Left", unsupported));
        check(&f, "NestedFields", &[("9:17", RIGHT)]);
    }
    repo.put("batch.go", &defs.replace("*[]Right", "[]Right"));
    check(&f, "NestedFields", &[("5:10", LEFT), ("8:16", LEFT)]);
    repo.put("batch.go", defs);
    verify(LEFT);
}

#[test]
fn go_field_projections_never_confuse_containers_keys_or_dynamic_elements() {
    let repo = Repo::new(
        r#"package mail
type Grid struct { values [][]Sender; pending *[]Sender; other [][]Left; next *[]Right; table map[Left][]Right }
func Unsupported(x Grid) {
 x.other[0].Send()
 x.next[0].Send()
 (*x.other)[0].Send()
 (*x.pending)[0].Send()
 for _, row := range x.values { for _, cell := range row { cell.Send() } }
 for k, list := range x.table { k.Send(); list.Send() }
}
type Generic[Left Sender] struct { cells [][]Left }
func (x Generic[T]) Dynamic() {x.cells[0][0].Send()}
func (x Grid) CheckKey() {
 x.table[Left{}][0].Send()
}
"#,
    );
    let f = repo.open();
    check(&f, "Unsupported", &[]);
    check(&f, "Dynamic", &[]);
    check(&f, "CheckKey", &[("14:20", RIGHT)]);
}

#[test]
fn go_comma_ok_map_reads_recheck_the_field_and_its_named_map() {
    let repo = Repo::new(
        r#"package mail
func Read(x Bucket, key Right) {
 item, ok := x.entries[key]
 if ok { item.Send() }
}
func Branch(x Bucket, key Right, item Sender) {
 if item, ok := x.entries[key]; ok {
  item.Send()
 } else {
  item.Send()
 }
 item.Send()
}
func FromParameter(m map[int]Right) {
 item, _ := m[1]
 item.Send()
}
func ThroughNamed(m Contacts) {
 item, _ := m[Right{}]
 item.Send()
}
"#,
    );
    let fields = "package mail\ntype Bucket struct { entries Contacts }\n";
    let types = "package mail\ntype Contacts map[Right]*Left\n";
    repo.put("bucket.go", fields);
    repo.put("contacts.go", types);
    let f = repo.open();
    let verify = |id: &str| {
        check(&f, "Read", &[("4:14", id)]);
        check(&f, "Branch", &[("8:7", id), ("10:7", id)]);
        check(&f, "ThroughNamed", &[("20:6", id)]);
        check(&f, "FromParameter", &[("16:6", RIGHT)]);
    };
    verify(LEFT);
    repo.put("contacts.go", &types.replace("*Left", "Right"));
    verify(RIGHT);
    for shape in [
        "[]Left",
        "[3]*Left",
        "map[Right]Sender",
        "map[Right][]Left",
        "map[Right]foreign.Left",
    ] {
        repo.put("contacts.go", &types.replace("map[Right]*Left", shape));
        for name in ["Read", "Branch", "ThroughNamed"] {
            check(&f, name, &[]);
        }
    }
    repo.put("contacts.go", types);
    verify(LEFT);
    repo.put("bucket.go", &fields.replace("Contacts", "map[Right]*Decoy"));
    check(&f, "Read", &[("4:14", DECOY)]);
    check(&f, "Branch", &[("8:7", DECOY), ("10:7", DECOY)]);
    check(&f, "ThroughNamed", &[("20:6", LEFT)]);
    fs::remove_file(repo.root.path().join("bucket.go")).unwrap();
    check(&f, "Read", &[]);
    repo.put("bucket.go", fields);
    verify(LEFT);
}

#[test]
fn go_comma_ok_map_reads_never_infer_the_flag_or_an_older_interface() {
    let repo = Repo::new(
        r#"package mail
type Bucket struct { m map[Right]Left }
func OldParameter(x Bucket, item Sender) {
 item, ok := x.m[Right{}]; if ok { item.Send() }
}
func OldLocal(x Bucket) {
 var item Sender
 item, ok := x.m[Right{}]; if ok { item.Send() }
}
func Reassigned(x Bucket, item Sender) {
 if item, _ = x.m[Right{}]; item != nil { item.Send() }
}
func Flag(x Bucket) { _, ok := x.m[Right{}]; ok.Send() }
func Slice(xs []Left) { item, _ := xs[0]; item.Send() }
func Array(xs [2]Left) { if item, ok := xs[0]; ok { item.Send() } }
func Pointer(xs *map[int]Left) { item, _ := xs[1]; item.Send() }
func Container(x Bucket) { x.m.Send() }
func Opaque(xs map[Right]Sender) { item, _ := xs[Right{}]; item.Send() }
func Shadow[Left Sender](xs map[int]Left) { item, _ := xs[0]; item.Send() }
func Capture(x Bucket) { item, _ := x.m[Right{}]; f:=func(){item=Right{}}; f(); item.Send() }
func Changed(x Bucket) { item, _ := x.m[Right{}]; item=Right{}; item.Send() }
func BadTuple(x Bucket) { item, _, _ := x.m[Right{}]; item.Send() }
func Dup(x Bucket) { item, item := x.m[Right{}]; item.Send() }
func BadIf(x Bucket) { if item, item := x.m[Right{}]; true { item.Send() } }
func Untyped(x Bucket) { var item Sender = Right{}; item, _ = x.m[Right{}]; item.Send() }
"#,
    );
    let f = repo.open();
    for name in [
        "OldParameter",
        "OldLocal",
        "Reassigned",
        "Flag",
        "Slice",
        "Array",
        "Pointer",
        "Container",
        "Opaque",
        "Shadow",
        "Capture",
        "Changed",
        "BadTuple",
        "Dup",
        "BadIf",
        "Untyped",
    ] {
        check(&f, name, &[]);
    }
}

#[test]
fn go_inline_fields_track_only_the_requested_nested_member_after_edits() {
    let repo = Repo::new(
        r#"package mail
func Run(x Batch) {
 x.out.target.Send()
 x.also.target.Send()
 inner := x.in
 inner.target.Send()
 x.target.Send()
}
type Port[T any] struct{}
func (*Port[T]) Send(){}
type Buffer[T any] struct {state struct { target *Port[T] }}
func (x *Buffer[T]) Forward(){
 x.state.target.Send()
}
"#,
    );
    let source="package mail\ntype Batch struct { out, also struct{target *Left}; in struct {target Right}; target Decoy }\n";
    repo.put("batch.go", source);
    let f = repo.open();
    let verify = |target| {
        let mut v = vec![("6:14", RIGHT), ("7:10", DECOY)];
        if let Some(id) = target {
            v.extend([("3:14", id), ("4:15", id)]);
        }
        check(&f, "Run", &v);
    };
    verify(Some(LEFT));
    check(&f, "Forward", &[("13:16", "method:use.go:Send:10")]);
    repo.put("batch.go", &source.replace("*Left", "Right"));
    verify(Some(RIGHT));
    for replacement in [
        "target Sender",
        "target interface{Send()}",
        "target func() Left",
        "target struct{ Left }",
        "target *Right; target Left",
        "alias *Left",
        "target []Left",
        "target foreign.Left",
    ] {
        repo.put("batch.go", &source.replace("target *Left", replacement));
        verify(None);
    }
    repo.put("batch.go", source);
    verify(Some(LEFT));
}

#[test]
fn go_inline_fields_do_not_give_methods_to_records_or_type_parameters() {
    let repo = Repo::new(
        r#"package mail
type Port[T any] struct{}
func (*Port[T]) Send() {}
type Buffer[Left Sender] struct { inner struct { target Left } }
func (b *Buffer[V]) Uncertain() { b.inner.target.Send() }
type Slot struct { target Right }
type Mix struct {
 target Left
 inner struct { Slot }
 pass struct { target *Port[int]; Send func() }
 conflict struct { target *Right }
 conflict struct { target Left }
}
func Ambiguous(m Mix) {
 m.inner.target.Send()
 m.pass.Send()
 m.conflict.target.Send()
 m.pass.target[0].Send()
 m.pass[0].target.Send()
}
func Local(m Mix) {
 type Port struct{ Left }
 m.pass.target.Send()
}
"#,
    );
    let f = repo.open();
    check(&f, "Uncertain", &[]);
    check(&f, "Ambiguous", &[]);
    check(&f, "Local", &[("23:15", "method:use.go:Send:3")]);
}
