use codefacts::{
    lsp::LspMode,
    service::{CodeFacts, ImpactOptions},
};
use serde_json::Value;
use std::fs;
use tempfile::{tempdir, TempDir};

const TARGET: &str = "class Client:\n    def ping(self): return {}\n";
const CALLER:&str="from .base import Client as Port\nclass Client(Port):\n    def ping(self): return super().ping()\n    def run(self): return self.ping()\n";
const FIELD:&str="from app.base import Client as Port\nclass Service(Controller):\n    def prepare(self):\n        self.client = Port()\n    def run(self): return self.client.ping().ping()\n";
struct Repo {
    root: TempDir,
    _state: TempDir,
    f: CodeFacts,
}
impl Repo {
    fn new(caller: &str) -> Self {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        fs::create_dir(root.path().join("app")).unwrap();
        fs::write(root.path().join("app/base.py"), TARGET).unwrap();
        fs::write(root.path().join("app/use.py"), caller).unwrap();
        let f =
            CodeFacts::open_with_lsp(root.path(), state.path().join("index.sqlite"), LspMode::Off)
                .unwrap();
        Self {
            root,
            _state: state,
            f,
        }
    }
    fn write(&self, path: &str, src: &str) {
        fs::write(self.root.path().join(path), src).unwrap();
    }
    fn query(&self, path: &str, limit: usize) -> Value {
        let j = self
            .f
            .impact(ImpactOptions {
                symbol: "Client.ping",
                file_path: Some(path),
                limit: Some(limit),
                max_depth: Some(1),
            })
            .unwrap();
        assert_eq!(j["status"], "ok", "{j}");
        assert_eq!(j["affected"], serde_json::json!([]), "{j}");
        assert_eq!(j["tests"], serde_json::json!([]));
        j
    }
    fn base(&self) -> Value {
        self.query("app/base.py", 20)
    }
}
fn sites(j: &Value) -> &[Value] {
    j["review"]["sites"].as_array().map_or(&[], Vec::as_slice)
}
fn check(j: &Value, position: &str, line: u32, proof: &str) {
    let rows = sites(j);
    assert_eq!(rows.len(), 1, "{j}");
    let row = &rows[0];
    assert_eq!(row["evidence"]["confidence"], "conditional");
    assert_eq!(row["match_kind"], "python_receiver");
    assert_eq!(row["call_position"], position);
    assert_eq!(row["receiver_line"], line);
    assert!(
        row["receiver_binding"].as_str().unwrap().contains(proof),
        "{row}"
    );
    assert_eq!(row["evidence"]["source_hash"].as_str().unwrap().len(), 64);
    assert!(j["review"]["condition"]
        .as_str()
        .unwrap()
        .contains("override"));
}
#[test]
fn same_name_self_and_super_are_distinct() {
    let r = Repo::new(CALLER);
    check(&r.base(), "3:35", 1, "super()");
    check(&r.query("app/use.py", 20), "4:31", 2, "self");
}
#[test]
fn direct_field_has_one_called_token_even_when_the_result_has_the_same_method() {
    let r = Repo::new(FIELD);
    check(&r.base(), "5:38", 4, "prepare");
    r.write("app/use.py", &FIELD.replace("prepare", "__init__"));
    check(&r.base(), "5:38", 4, "__init__");
}
#[test]
fn no_binding_from_shadow_mutation_or_unsupported_dispatch() {
    let r = Repo::new(CALLER);
    for bad in [
        CALLER.replace("(Port)", "(Port, Mix)"),
        CALLER.replace("(Port)", "(wrap(Port))"),
        CALLER.replace("from .base", "from .wrong"),
        CALLER.replace("ping(self)", "ping(self,super)"),
        CALLER.replace("class Client", "super = fake\nclass Client"),
        CALLER.replace("class Client", "Port = fake\nclass Client"),
        CALLER.replace("class Client", "@decorate\nclass Client"),
        CALLER.replace("super()", "super(Port,self)"),
        CALLER.replace("super()", "other"),
        CALLER.replace("super().ping()", "(lambda: super().ping())()"),
        FIELD.replace("prepare(self)", "prepare(self,Port)"),
        FIELD.replace("run(self): return", "run(self): self=x; return"),
        FIELD.replace("self.client =", "if ok: self.client ="),
        FIELD.replace("Port()", "other()"),
        FIELD.replace("Port()", "Port()\n        self.client = other()"),
        FIELD.replace("Port()", "Port()\n        del self.client"),
        FIELD.replace("Port()", "Port()\n        self.client.ping = fake"),
        FIELD.replace("Port()", "Port()\n        setattr(self,'client',fake)"),
        FIELD.replace("Port()", "Port()\n        a=self.client"),
        FIELD.replace("Port()", "Port()\n        self.__dict__['client'] = fake"),
        FIELD.replace("def prepare", "@property\n    def prepare"),
        FIELD.replace("self.client.ping().ping()", "other.client.ping()"),
        FIELD.replace("def run", "def __getattribute__(self,k): pass\n    def run"),
        FIELD.replace("def run", "def client(self):pass\n    def run"),
        FIELD.replace(
            "class Service",
            "from other import Other as Port\nclass Service",
        ),
        FIELD.replace("class Service", "from other import *\nclass Service"),
    ] {
        r.write("app/use.py", &bad);
        let j = r.base();
        assert!(sites(&j).is_empty(), "{bad} => {j}");
    }
}
#[test]
fn target_edits_and_incomplete_snapshot_preserve_scope() {
    let r = Repo::new(FIELD);
    fs::write(r.root.path().join("latin.py"), [0xff, 0xff]).unwrap();
    let before = r.base();
    assert_eq!(before["freshness"]["status"], "partial");
    check(&before, "5:38", 4, "prepare");
    let file = r.root.path().join("app/use.py");
    let time = file.metadata().unwrap().modified().unwrap();
    r.write("app/use.py", &FIELD.replace("Port()", "Else()"));
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(time)
        .unwrap();
    assert!(sites(&r.base()).is_empty());
    r.write("app/use.py", FIELD);
    check(&r.base(), "5:38", 4, "prepare");
    for bad in [
        TARGET.replace("def ping", "@wrap\n    def ping"),
        TARGET.replace("return {}", "self.ping = other"),
        TARGET.replace("return {}", "return {}\n    def ping(self): pass"),
        format!("{TARGET}Client.ping=other\n"),
    ] {
        r.write("app/base.py", &bad);
        let j =
            r.f.impact(ImpactOptions {
                symbol: "Client.ping",
                file_path: Some("app/base.py"),
                limit: None,
                max_depth: None,
            })
            .unwrap();
        assert!(sites(&j).is_empty(), "{bad} => {j}");
    }
}
#[test]
fn bounded_and_no_cross_root_carry_over() {
    let a = Repo::new(&format!(
        "{FIELD}    def again(self): return self.client.ping()\n"
    ));
    let b = Repo::new(&FIELD.replace("Port()", "Else()"));
    let j = a.query("app/base.py", 1);
    assert_eq!(sites(&j).len(), 1);
    assert_eq!(j["review"]["truncated"], true);
    assert!(sites(&b.base()).is_empty());
    assert_eq!(sites(&a.base()).len(), 2);
}

#[test]
fn cached_rows_follow_other_writers_alternate_import_roots_and_moves() {
    let r = Repo::new(FIELD);
    let second = CodeFacts::open_with_lsp(
        r.root.path(),
        r._state.path().join("index.sqlite"),
        LspMode::Off,
    )
    .unwrap();
    check(&r.base(), "5:38", 4, "prepare");
    check(&r.base(), "5:38", 4, "prepare");
    fs::create_dir_all(r.root.path().join("src/app")).unwrap();
    r.write("src/app/base.py", TARGET);
    second.refresh().unwrap();
    assert!(sites(&r.base()).is_empty());
    fs::rename(
        r.root.path().join("src/app/base.py"),
        r.root.path().join("src/app/alt.py"),
    )
    .unwrap();
    second.refresh().unwrap();
    check(&r.base(), "5:38", 4, "prepare");
    fs::remove_file(r.root.path().join("app/use.py")).unwrap();
    second.refresh().unwrap();
    assert!(sites(&r.base()).is_empty());
    r.write("app/use.py", FIELD);
    check(&r.base(), "5:38", 4, "prepare");
    r.write(
        "app/use.py",
        &FIELD.replace(
            "self.client = Port()",
            "return\n        self.client = Port()",
        ),
    );
    assert!(sites(&r.base()).is_empty());
}
#[test]
fn utf16_offsets_and_nested_call_order_stay_exact() {
    let r = Repo::new(&FIELD.replace(
        "return self.client.ping().ping()",
        "return '🥦', self.client.ping().ping()",
    ));
    check(&r.base(), "5:44", 4, "prepare");
    let shadow = CALLER.replace("ping(self)", "ping(self,__class__)");
    r.write("app/use.py", &shadow);
    assert!(sites(&r.base()).is_empty());
}

#[test]
fn outer_self_in_comprehensions_stays_conditional_and_token_exact() {
    let source = "class Client(Parent):\n    def ping(self): pass\n    def go(self): return [self.ping() for self in self.ping()]\n";
    let r = Repo::new(source);
    let expected = source.lines().nth(2).unwrap().rfind("ping").unwrap();
    for pad in [0, 100_000] {
        r.write("app/use.py", &format!("{source}#{}", "x".repeat(pad)));
        for _ in 0..2 {
            check(
                &r.query("app/use.py", 20),
                &format!("3:{expected}"),
                1,
                "self -> Client",
            );
        }
    }
    for body in [
        "[self.ping() for self in docs]",
        "(self.ping() for doc in docs)",
        "[self.ping() for doc in docs if (self := doc)]",
        "[[self.ping() for doc in docs] for self in docs]",
        "[self.ping() for x in docs for self in xs]",
        "[x.ping() for x in other.ping()]",
        "[self.ping() for x in docs if setattr(self, 'ping', x)]",
    ] {
        r.write(
            "app/use.py",
            &source.replace("[self.ping() for self in self.ping()]", body),
        );
        assert!(sites(&r.query("app/use.py", 20)).is_empty(), "{body}");
    }
    r.write("app/use.py", &format!("{source}#{}", "x".repeat(132_000)));
    let over = r.query("app/use.py", 20);
    assert!(sites(&over).is_empty());
    assert_eq!(over["review"]["truncated"], true);
}

#[test]
fn a_large_target_borrows_one_caller_slot_without_caching_a_clipped_scan() {
    let r = Repo::new(FIELD);
    for i in 0..7 {
        r.write(
            &format!("app/service{i}.py"),
            &FIELD.replace("class Service", &format!("class Service{i}")),
        );
    }
    let small = r.base();
    assert_eq!(sites(&small).len(), 8);
    let padded = format!("{TARGET}#{}", "a".repeat(70000));
    r.write("app/base.py", &padded);
    let clipped = r.base();
    assert_eq!(sites(&clipped).len(), 7);
    assert_eq!(clipped["review"]["truncated"], true);
    r.write("app/use.py", &FIELD.replace("ping()", "pong()"));
    let next = r.base();
    assert_eq!(sites(&next).len(), 7);
    assert_eq!(next["review"]["truncated"], false);
    assert_eq!(sites(&r.base()).len(), 7);
    let file = r.root.path().join("app/base.py");
    let time = file.metadata().unwrap().modified().unwrap();
    r.write(
        "app/base.py",
        &padded.replace("class Client:", "class OtherX:"),
    );
    fs::File::options()
        .write(true)
        .open(file)
        .unwrap()
        .set_modified(time)
        .unwrap();
    let result =
        r.f.impact(ImpactOptions {
            symbol: "Client.ping",
            file_path: Some("app/base.py"),
            limit: None,
            max_depth: None,
        })
        .unwrap();
    assert!(sites(&result).is_empty());
}

const OVERRIDE: &str = "class Parent:\n    def ping(self): pass\n    def run(self): self.ping()\nclass Client(Parent):\n    def ping(self): super().ping()\nclass Sibling(Parent):\n    def run(self): self.ping()\n";

#[test]
fn inherited_self_sites_are_conditional_and_only_for_the_selected_override() {
    let r = Repo::new(OVERRIDE);
    let j = r.query("app/use.py", 20);
    let hits = sites(&j);
    assert_eq!(hits.len(), 1, "{j}");
    let row = &hits[0];
    assert_eq!(row["match_kind"], "python_override");
    assert_eq!(row["evidence"]["confidence"], "conditional");
    assert_eq!(row["receiver_line"], 4);
    assert_eq!(row["call_position"], "3:24");
    assert_eq!(row["caller"]["name"], "Parent.run");
    let binding = row["receiver_binding"].as_str().unwrap();
    assert!(binding.contains("Client") && binding.contains("Parent") && binding.contains("self"));
    assert!(j["review"]["condition"]
        .as_str()
        .unwrap()
        .contains("No graph or test expansion"));
    let path = r.root.path().join("app/use.py");
    let mtime = path.metadata().unwrap().modified().unwrap();
    r.write(
        "app/use.py",
        &OVERRIDE.replace("Client(Parent)", "Client(Absent)"),
    );
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    assert!(sites(&r.query("app/use.py", 20)).is_empty());
}

#[test]
fn inherited_self_sites_reject_replacement_shadow_and_uncertain_bases() {
    let r = Repo::new(OVERRIDE);
    for bad in [
        OVERRIDE.replace("self.ping()", "Parent.ping(self)"),
        OVERRIDE.replace("self.ping()", "super().ping()"),
        OVERRIDE.replace("self.ping()", "other.ping()"),
        OVERRIDE.replace("self.ping()", "self=other; self.ping()"),
        OVERRIDE.replace("self.ping()", "self.ping=other; self.ping()"),
        OVERRIDE.replace("self.ping()", "[self.ping() for self in items]"),
        OVERRIDE.replace("self.ping()", "(lambda self: self.ping())(other)"),
        OVERRIDE.replace("self.ping()", "setattr(self, 'ping', other); self.ping()"),
        OVERRIDE.replace("class Client", "Parent = other\nclass Client"),
        OVERRIDE.replace("class Client", "Parent.ping = other\nclass Client"),
        OVERRIDE.replace("class Client", "class Parent: pass\nclass Client"),
        OVERRIDE.replace("class Client", "@replace\nclass Client"),
        OVERRIDE.replace("Client(Parent)", "Client(Absent)"),
        OVERRIDE.replace("Client(Parent)", "Client(Parent, Extra)"),
        OVERRIDE.replace("class Parent:", "@replace\nclass Parent:"),
        OVERRIDE.replace("def run(self):", "@wrap\n    def run(self):"),
        OVERRIDE.replace("def ping(self): pass", "@wrap\n    def ping(self): pass"),
        OVERRIDE.replace(
            "def ping(self): super",
            "def run(self): pass\n    def ping(self): super",
        ),
        OVERRIDE.replace(
            "def ping(self): super",
            "def __getattr__(self, name): pass\n    def ping(self): super",
        ),
        OVERRIDE.replace(
            "def ping(self): super",
            "def patch(self): self.ping = other\n    def ping(self): super",
        ),
        OVERRIDE.replace(
            "def ping(self): super",
            "@staticmethod\n    def ping(self): super",
        ),
        format!("{OVERRIDE}Client.ping = replacement\n"),
    ] {
        r.write("app/use.py", &bad);
        let j = r.query("app/use.py", 20);
        assert!(sites(&j).is_empty(), "{bad} => {j}");
    }
}

#[test]
fn inherited_sites_are_bounded_and_do_not_displace_direct_evidence() {
    let mut source = String::from("class Parent:\n    def ping(self): pass\n");
    for i in 0..10 {
        source.push_str(&format!("    def run{i}(self): self.ping()\n"));
    }
    source.push_str("class Client(Parent):\n    def ping(self): super().ping()\n");
    let r = Repo::new(&source);
    for n in [1, 20] {
        let page = r.query("app/use.py", n);
        assert_eq!(sites(&page).len(), n.min(8));
        assert!(sites(&page)
            .iter()
            .all(|v| v["match_kind"] == "python_override"));
        assert_eq!(page["review"]["truncated"], true);
    }
    source.push_str("    def direct(self): self.ping()\n");
    r.write("app/use.py", &source);
    let page = r.query("app/use.py", 20);
    assert_eq!(sites(&page).len(), 1);
    assert_eq!(sites(&page)[0]["caller"]["name"], "Client.direct");
    assert_eq!(sites(&page)[0]["match_kind"], "python_receiver");
    assert_eq!(page["review"]["truncated"], true);
}

const IMPORTED_TARGET: &str = "class Base:\n    def ping(self): pass\n    def run(self): self.ping()\nclass Client(Base):\n    def ping(self): super().ping()\n";
const BY_MODULE: &str = "from app import base as api\nclass Runner:\n    def run(self):\n        with timer():\n            client = api.Client()\n            client.ping(); api.Base().ping()\n        with timer():\n            client.ping()\n";
fn local_repo() -> Repo {
    let r = Repo::new("");
    r.write("app/base.py", IMPORTED_TARGET);
    fs::create_dir(r.root.path().join("tests")).unwrap();
    r.write("app/__init__.py", "");
    r.write("tests/session.py", BY_MODULE);
    r
}
fn constructed(j: &Value) -> Vec<&Value> {
    sites(j)
        .iter()
        .filter(|s| s["match_kind"] == "python_constructed")
        .collect()
}
#[test]
fn review_constructed_module_siblings_without_losing_inherited_sites() {
    let r = local_repo();
    let j = r.base();
    assert_eq!(sites(&j)[0]["match_kind"], "python_override");
    let rows = constructed(&j);
    assert_eq!(rows.len(), 2, "{j}");
    for (row, pos) in rows.iter().zip(["6:19", "8:19"]) {
        assert_eq!(row["call_position"], pos);
        assert_eq!(row["receiver_line"], 5);
        assert_eq!(row["evidence"]["confidence"], "conditional");
        assert_eq!(row["evidence"]["file_path"], "tests/session.py");
        assert_eq!(row["caller"]["name"], "Runner.run");
        assert!(row["receiver_binding"]
            .as_str()
            .unwrap()
            .contains("api.Client"));
    }
    assert!(j["review"]["condition"]
        .as_str()
        .unwrap()
        .contains("assignment"));
    let first = r.query("app/base.py", 1);
    assert_eq!(sites(&first).len(), 1);
    assert_eq!(first["review"]["truncated"], true);
    assert_eq!(sites(&first)[0]["match_kind"], "python_override");
    r.write("app/__init__.py", "base = foreign\n");
    assert!(constructed(&r.base()).is_empty());
    r.write("app/__init__.py", "");
    assert_eq!(constructed(&r.base()).len(), 2);
    let changed = r.root.path().join("tests/session.py");
    let time = changed.metadata().unwrap().modified().unwrap();
    r.write(
        "tests/session.py",
        &BY_MODULE.replace("api.Client", "api.Others"),
    );
    fs::File::options()
        .write(true)
        .open(changed)
        .unwrap()
        .set_modified(time)
        .unwrap();
    assert!(constructed(&r.base()).is_empty());
    r.write("tests/session.py","from app.base import Client as C\nclass Runner:\n    def go(self):\n        x = C()\n        x.ping()\n");
    let j = r.base();
    assert_eq!(constructed(&j).len(), 1, "{j}");
    assert_eq!(constructed(&j)[0]["call_position"], "5:10");
    assert_eq!(constructed(&j)[0]["receiver_line"], 4);
}
#[test]
fn review_constructed_rejects_shadowing_rewrites_and_wrong_modules() {
    let r = local_repo();
    for bad in [
        BY_MODULE.replace("from app ", "from other "),
        BY_MODULE.replace("api.Client()", "api.Base()"),
        BY_MODULE.replace("run(self)", "run(self,api)"),
        BY_MODULE.replace("run(self)", "run(self,client)"),
        BY_MODULE.replace("class Runner", "api = fake\nclass Runner"),
        BY_MODULE.replace("api.Client()", "api.Client()\n            client = fake"),
        BY_MODULE.replace(
            "api.Client()",
            "api.Client()\n            client.ping = fake",
        ),
        BY_MODULE.replace("api.Client()", "api.Client()\n            del client"),
        BY_MODULE.replace("client = api", "if enabled: client = api"),
        BY_MODULE.replace(
            "with timer():\n            client =",
            "with timer() as client:\n            client =",
        ),
        BY_MODULE.replace("client.ping()", "[client.ping() for client in xs]"),
        BY_MODULE.replace("client.ping()", "(lambda client: client.ping())(other)"),
        BY_MODULE.replace(
            "api.Client()",
            "api.Client()\n            setattr(client,'ping',fake)",
        ),
        BY_MODULE.replace(
            "api.Client()",
            "api.Client()\n            api.Client.ping = fake",
        ),
        BY_MODULE.replace(
            "api.Client()",
            "api.Client()\n            copy = client\n            copy.ping = fake",
        ),
        BY_MODULE.replace("client = api", "client = other\n            client = api"),
        BY_MODULE.replace("client = api", "return\n            client = api"),
    ] {
        r.write("tests/session.py", &bad);
        let j = r.base();
        assert!(constructed(&j).is_empty(), "{bad} => {j}");
    }
}
const BY_FIELD:&str = "class Temp(Client):\n    def __init__(self): super().__init__()\nclass Pool(Base):\n    def __init__(self):\n        self.first = Client()\n        self.second = Temp()\n    def use(self):\n        self.first.ping()\n        self.second.ping()\n";
#[test]
fn review_constructed_field_checks_child_overrides_and_stores() {
    let r = Repo::new("");
    let query = |src: &str| {
        r.write("app/base.py", &format!("{IMPORTED_TARGET}{src}"));
        r.base()
    };
    let j = query(BY_FIELD);
    let rows = constructed(&j);
    assert_eq!(rows.len(), 2, "{j}");
    assert_eq!(rows[0]["call_position"], "13:19");
    assert_eq!(rows[1]["call_position"], "14:20");
    assert_eq!(rows[0]["receiver_line"], 10);
    assert_eq!(rows[1]["receiver_line"], 11);
    assert!(rows[1]["receiver_binding"]
        .as_str()
        .unwrap()
        .contains("Temp"));
    for bad in [
        BY_FIELD.replace("class Pool", "    def ping(self): pass\nclass Pool"),
        BY_FIELD.replace("class Pool", "    ping = other\nclass Pool"),
        BY_FIELD.replace(
            "class Pool",
            "    def patch(self): self.ping=other\nclass Pool",
        ),
        BY_FIELD.replace("Temp(Client)", "Temp(Base)"),
        BY_FIELD.replace("Temp(Client)", "Temp(Client, Other)"),
        BY_FIELD.replace(
            "self.second = Temp()",
            "self.second = Temp()\n        self.second = other",
        ),
        BY_FIELD.replace(
            "self.second = Temp()",
            "self.second = Temp()\n        self.second.ping = other",
        ),
        BY_FIELD.replace("class Temp", "@replace\nclass Temp"),
        BY_FIELD.replace("class Pool", "Temp.ping = replacement\nclass Pool"),
        BY_FIELD.replace("class Pool", "Temp = Other\nclass Pool"),
    ] {
        let j = query(&bad);
        assert!(
            constructed(&j)
                .iter()
                .all(|v| v["call_position"] != "14:20"),
            "{bad} => {j}"
        );
    }
}

#[test]
fn review_constructed_declines_nested_writers_and_class_edits() {
    let r = local_repo();
    for bad in [
        BY_MODULE.replace("client.ping();", "def swap():\n                nonlocal client\n                client = other\n            swap()\n            client.ping();"),
        BY_MODULE.replace("class Runner", "api.Client.ping = other\nclass Runner"),
        BY_MODULE.replace("client.ping();", "client = client = api.Client()\n            client.ping();"),
        BY_MODULE.replace("with timer():\n            client =", "return\n        with timer():\n            client ="),
        BY_MODULE.replace("client = api.Client()", "client = api.Client()\n            alias = (client)\n            alias.ping = other"),
        BY_MODULE.replace("class Runner", "alias = api\nalias.Client = other\nclass Runner"),
        BY_MODULE.replace("client = api.Client()", "client = api.Client()\n            alias = api.Client\n            alias.ping = other"),
    ] {
        r.write("tests/session.py",&bad);
        let j=r.base();
        assert!(constructed(&j).is_empty(),"{bad} => {j}");
    }
}

#[test]
fn review_constructed_in_independent_contexts_keeps_exact_tokens_and_priority() {
    let r = local_repo();
    let code = "from app import base as api
class Runner:
    def transform(self):
        a = api.Client()
        normalize = lambda s: s.upper()
        a.ping(normalize('x'))
    def repeated(self):
        for x in xs:
            b = api.Client(x)
            b.ping()
        b.ping()
    @configure(enabled=True, names=['a'])
    def wrapped(self):
        c = api.Client()
        with check():
            c.ping()
    def inline(self):
        print('😀', api.Base().ping(), api.Client().ping().ping())
    def ordinary(self):
        d = api.Client()
        d.ping()
";
    r.write("tests/session.py", code);
    let j = r.base();
    let rows = constructed(&j);
    assert_eq!(rows.len(), 5, "{j}");
    for (row, (at, origin, func)) in rows.iter().zip([
        (21, 20, 19),
        (6, 4, 3),
        (10, 9, 7),
        (16, 14, 13),
        (18, 18, 17),
    ]) {
        let statement = code.lines().nth(at - 1).unwrap();
        let start = statement
            .find("Client().ping")
            .map(|i| i + "Client().".len())
            .unwrap_or_else(|| statement.find("ping").unwrap());
        let col = statement[..start].encode_utf16().count();
        assert_eq!(row["call_position"], format!("{at}:{col}"));
        assert_eq!(row["receiver_line"], origin);
        assert_eq!(row["caller"]["start_line"], func);
        assert_eq!(row["evidence"]["confidence"], "conditional");
        assert_eq!(row["evidence"]["file_path"], "tests/session.py");
        assert!(row["receiver_binding"]
            .as_str()
            .unwrap()
            .contains("api.Client"));
    }
    assert_eq!(r.query("app/base.py", 2)["review"]["sites"][1], *rows[0]);
    assert_eq!(r.query("app/base.py", 2)["review"]["truncated"], true);
}

#[test]
fn review_constructed_context_does_not_cross_bindings_or_closures() {
    let r = local_repo();
    for body in [
        "x = api.Client()\nf = lambda x: x.ping()\nf(other)",
        "x = api.Client()\nf = lambda: x\nf().ping = bad\nx.ping()",
        "x = api.Client()\nf = lambda a=(x := other): a\nx.ping()",
        "x = api.Client()\nf = lambda: api.Client\nf().ping = bad\nx.ping()",
        "for x in items:\n    x = api.Client()\n    x.ping()",
        "for api in items:\n    x = api.Client()\n    x.ping()",
        "for item in items:\n    break\n    x = api.Client()\n    x.ping()",
        "for item in items:\n    x = api.Client()\n    continue\n    x.ping()",
        "for item in items:\n    x = api.Client()\n    x = other\n    x.ping()",
        "for item in items:\n    x = api.Client()\nx.ping()",
        "for item in items:\n    x = api.Client()\n    x.ping = bad\n    x.ping()",
        "api.Base().ping()",
        "api.Client().make().ping()",
        "api.Client.ping = bad\napi.Client().ping()",
        "api = fake\napi.Client().ping()",
        "api.Client = fake\napi.Client().ping()",
        "return\napi.Client().ping()",
        "[api.Client().ping() for api in items]",
        "if flag:\n    x = api.Client()\nx.ping()",
    ] {
        let src = format!(
            "from app import base as api\nclass Runner:\n    def run(self):\n        {}\n",
            body.replace('\n', "\n        ")
        );
        r.write("tests/session.py", &src);
        let j = r.base();
        assert!(constructed(&j).is_empty(), "{src} => {j}");
    }
    for dec in [
        "@swap(api.Client)",
        "@bind(other())",
        "@bind((api := other))",
    ] {
        let src = format!("from app import base as api\nclass Runner:\n    {dec}\n    def run(self):\n        x = api.Client()\n        x.ping()\n");
        r.write("tests/session.py", &src);
        assert!(constructed(&r.base()).is_empty(), "{src}");
    }
}

#[test]
fn review_constructed_more_than_eight_does_not_displace_existing_sites() {
    let r = local_repo();
    let mut src =
        String::from("from app.base import Client as C\nclass Runner:\n    def extra(self):\n");
    for _ in 0..11 {
        src.push_str("        C().ping()\n");
    }
    src.push_str("    def known(self):\n        client = C()\n        client.ping()\n");
    r.write("tests/session.py", &src);
    let j = r.base();
    assert_eq!(sites(&j).len(), 8, "{j}");
    assert_eq!(sites(&j)[0]["match_kind"], "python_override");
    assert_eq!(sites(&j)[1]["caller"]["name"], "Runner.known");
    assert_eq!(sites(&j)[2]["call_position"], "4:12");
    assert_eq!(j["review"]["truncated"], true);
}

#[test]
fn nested_relative_base_and_qualified_grandparent_stay_conditional() {
    let r = Repo::new("");
    fs::create_dir(r.root.path().join("app/sub")).unwrap();
    let path = "app/sub/child.py";
    let base = TARGET.replace("Client:", "Client(lib.Parent):");
    let caller = CALLER.replace(".base", "..base");
    r.write("app/base.py", &base);
    r.write(path, &caller);
    check(&r.base(), "3:35", 1, "super()");
    let file = r.root.path().join(path);
    let time = file.metadata().unwrap().modified().unwrap();
    r.write(path, &caller.replace("..base", "..fake"));
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(time)
        .unwrap();
    assert!(sites(&r.base()).is_empty());
    r.write(path, &caller);
    for other in [
        "lib.make()",
        "Mix, lib.Parent",
        "lib.Parent[T]",
        "metaclass=lib.Meta",
    ] {
        r.write("app/base.py", &base.replace("lib.Parent", other));
        assert!(sites(&r.base()).is_empty(), "{other}");
    }
    r.write("app/base.py", &base);
    for bad in [
        caller.replace("..base", "...base"),
        caller.replace("..base", ".base"),
        caller.replace("super()", "super(Port,self)"),
        caller.replace("super()", "self"),
        caller.replace("class Client", "super = fake\nclass Client"),
        caller.replace("class Client", "Port = fake\nclass Client"),
        caller.replace("(Port)", "(Mix, Port)"),
        caller.replace("def ping", "@wrapper\n    def ping"),
    ] {
        r.write(path, &bad);
        assert!(sites(&r.base()).is_empty(), "{bad}");
    }
    r.write(path, &caller);
    check(&r.base(), "3:35", 1, "super()");
}
const PUBLIC_CLIENT: &str = "from .base import Client as Public\n";
const IMPORTED_CALL: &str = "\
import app as lib
async def test_outer():
    def callback(data):
        def inner():
            return data
        return inner
    conn = lib.Public()
    conn.subscribe(callback)
    await conn.ping()
";

#[test]
fn package_constructor_in_a_test_keeps_its_receiver_and_export_witness() {
    let r = Repo::new("");
    r.write("app/__init__.py", PUBLIC_CLIENT);
    r.write("test_signals.py", IMPORTED_CALL);
    let got = r.base();
    check_package(&got, "9:15", 7, "conn = lib.Public(");
    let row = &sites(&got)[0];
    assert_eq!(row["caller"]["name"], "test_outer");
    assert_eq!(row["match_kind"], "python_constructed");
    assert_eq!(row["test_associated"], true);
    let binding = row["receiver_binding"].as_str().unwrap();
    assert!(
        binding.contains("app/__init__.py:1")
            && binding.contains("import line 1")
            && binding.contains("Client"),
        "{row}"
    );
    r.write("app/other.py", TARGET);
    assert!(sites(&r.query("app/other.py", 20)).is_empty());
    // Change the initializer alone. Cached rows must follow the edit even
    // though both classes, callers, file lengths and names stay unchanged.
    r.write("app/more.py", TARGET);
    r.write("app/__init__.py", &PUBLIC_CLIENT.replace("base", "more"));
    assert!(sites(&r.base()).is_empty());
    check_package(&r.query("app/more.py", 20), "9:15", 7, "app/__init__.py:1");
    r.write("app/Public.py", "class Public: pass\n");
    assert!(sites(&r.query("app/more.py", 20)).is_empty());
}

#[test]
fn package_constructor_rejects_rebindings_patches_and_escapes() {
    let r = Repo::new("");
    r.write("app/__init__.py", PUBLIC_CLIENT);
    for change in [
        "conn = Other()",
        "conn.ping = wrong",
        "conn.__dict__['ping'] = wrong",
        "conn.__class__ = Other",
        "lib.Public = Other",
        "lib.Public.ping = wrong",
        "alias = conn\n    alias.ping = wrong",
        "thing = (lib.Public)\n    thing.ping = wrong",
        "setattr(conn,'ping',bad)",
        "monkeypatch.setattr(conn, 'ping', bad)",
        "with patch.object(conn, 'ping'):\n        pass",
        "def mutate():\n        nonlocal conn\n        conn = Other()",
        "def mutate():\n        conn.ping = wrong",
        "def mutate():\n        lib.Public.ping = wrong",
        "for conn in values:\n        pass",
        "with other as conn:\n        pass",
        "del conn",
        "return",
    ] {
        r.write(
            "test_user.py",
            &IMPORTED_CALL.replace("conn.subscribe(callback)", change),
        );
        let page = r.base();
        assert!(sites(&page).is_empty(), "{change} {page}");
    }
    for src in [
        IMPORTED_CALL.replace("test_outer()", "test_outer(lib)"),
        IMPORTED_CALL.replace("lib.Public()", "lib.Other()"),
        IMPORTED_CALL.replace("import app as lib", "import wrong as lib"),
        IMPORTED_CALL.replace("import app as lib", "import app as lib\nlib = replacement"),
        IMPORTED_CALL.replace(
            "import app as lib",
            "import app as lib\nlib.Public.ping = other",
        ),
        IMPORTED_CALL.replace(
            "import app as lib",
            "import app as lib\nfrom shadow import *",
        ),
        IMPORTED_CALL.replace("import app as lib", "import app as lib\nimport app.Public"),
        IMPORTED_CALL.replace("lib.Public()", "lib.make()"),
        IMPORTED_CALL.replace("lib.Public()", "lib.Public().other"),
        IMPORTED_CALL.replace(
            "await conn.ping()",
            "await [conn.ping() for conn in unknown]",
        ),
        IMPORTED_CALL
            .replace("await conn.ping()", "await conn.ping().ping()")
            .replace("conn.subscribe(callback)", "conn = foreign"),
    ] {
        r.write("test_user.py", &src);
        let page = r.base();
        assert!(sites(&page).is_empty(), "{src} {page}");
    }
}

#[test]
fn package_constructor_declines_unknown_import_owners() {
    let r = Repo::new("");
    r.write("test_user.py", IMPORTED_CALL);
    for text in [
        "from .other import Client as Public",
        "from .base import Client as Public\nfrom .other import Client as Public",
        "from .base import Client as Public\nPublic = wrong",
        "from .base import Client as Public\nPublic.ping = wrong",
        "from .base import Client as Public\nfrom .other import *",
        "from .base import Client as Public, Wrong as Public",
        "if ok:\n    from .base import Client as Public",
        "from .forward import Public",
        "from .base import Client as Public\ndef swap():\n    global Public\n    Public = other",
    ] {
        r.write("app/__init__.py", text);
        let page = r.base();
        assert!(sites(&page).is_empty(), "{text} {page}");
    }
    r.write("app/__init__.py", PUBLIC_CLIENT);
    r.write("app.py", "class Public: pass\n");
    assert!(sites(&r.base()).is_empty());
    fs::remove_file(r.root.path().join("app.py")).unwrap();
    fs::create_dir_all(r.root.path().join("src/app")).unwrap();
    r.write("src/app/__init__.py", PUBLIC_CLIENT);
    assert!(sites(&r.base()).is_empty());
}

fn check_package(j: &Value, position: &str, line: u32, proof: &str) {
    let rows = sites(j);
    assert_eq!(rows.len(), 1, "{j}");
    let row = &rows[0];
    assert_eq!(row["evidence"]["confidence"], "conditional");
    assert_eq!(row["match_kind"], "python_constructed");
    assert_eq!(row["call_position"], position);
    assert_eq!(row["receiver_line"], line);
    assert!(
        row["receiver_binding"].as_str().unwrap().contains(proof),
        "{row}"
    );
    assert_eq!(row["evidence"]["source_hash"].as_str().unwrap().len(), 64);
    assert!(j["review"]["condition"]
        .as_str()
        .unwrap()
        .contains("override"));
}

#[test]
fn package_constructor_keeps_unrelated_attribute_edits_separate() {
    let r = Repo::new("");
    r.write("app/__init__.py", PUBLIC_CLIENT);
    r.write(
        "test_user.py",
        &IMPORTED_CALL.replace(
            "conn.subscribe(callback)",
            "conn.testing = True\n    lib.session['debug'] = True",
        ),
    );
    check_package(&r.base(), "10:15", 7, "conn = lib.Public(");
    for edit in [
        "conn.__dict__.update({'ping':wrong})",
        "conn.ping = other",
        "conn.__class__ = Other",
        "lib.Public.ping = fake",
        "lib.__dict__['Public'] = wrong",
    ] {
        r.write(
            "test_user.py",
            &IMPORTED_CALL.replace("conn.subscribe(callback)", edit),
        );
        let page = r.base();
        assert!(sites(&page).is_empty(), "{edit} {page}");
    }
}

#[test]
fn package_writes_elsewhere_invalidate_the_same_spelling_only() {
    let r = Repo::new("");
    r.write("app/__init__.py", PUBLIC_CLIENT);
    r.write("test_use.py", IMPORTED_CALL);
    for patch in [
        "from app import Public as C\nC.ping=foreign",
        "import app\napp.Public=wrong",
        "import app\nsetattr(app,'Public',wrong)",
        "import app as a\ndelattr(a, \"Public\")",
        "import app.base as t\nsetattr(t, 'Client', wrong)",
        "import app as p\ndel p.Public",
        "from app import Public as C\nsetattr((C),'ping',wrong)",
        "from app.base import Client\nClient.ping = wrong",
        "from app import Public\nsetattr(Public,'ping',wrong)",
        "import app as p\ndef edit(): p.Public.ping = wrong",
        "def writer():\n    from app import Public as P\n    P.ping = other",
    ] {
        r.write("more.py", patch);
        assert!(sites(&r.base()).is_empty(), "{patch}");
        r.write("more.py", "from foreign import Public\nPublic.ping = wrong");
        check_package(&r.base(), "9:15", 7, "app/__init__.py:1");
    }
    r.write(
        "app/base.py",
        &format!("{TARGET}def swap():\n    global Client\n    Client=other\n"),
    );
    assert!(sites(&r.base()).is_empty());
    r.write("app/base.py", TARGET);
    r.write(
        "test_use.py",
        &IMPORTED_CALL.replace(
            "await conn.ping()",
            "if enabled:\n        return\n        await conn.ping()",
        ),
    );
    assert!(sites(&r.base()).is_empty());
}
