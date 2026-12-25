use codefacts::{
    lsp::LspMode,
    service::{CodeFacts, ImpactOptions},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{fs, path::Path};
use tempfile::tempdir;

fn impact(f: &CodeFacts, path: &str) -> Value {
    let page = f
        .impact(ImpactOptions {
            symbol: "Client.send",
            file_path: Some(path),
            max_depth: Some(1),
            limit: Some(50),
        })
        .unwrap();
    assert_eq!(page["status"], "ok");
    assert_eq!(page["freshness"]["status"], "fresh");
    page
}

fn callers(f: &CodeFacts, path: &str) -> Vec<String> {
    let mut names = impact(f, path)["affected"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["symbol"]["name"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    names.sort_unstable();
    names
}

const CLASS: &str = "class Client:\n    def send(self): pass\n";
const API: &str = "from .engine import Client as Public\n";
const TEST:&str="from pkg import Public as C\nclass Derived(Base):\n    def test_send(self):\n        client = C()\n        client.send()\n        self.send()\n    def send(self): pass\n";

fn setup(root: &Path) {
    fs::create_dir_all(root.join("src/pkg/tests")).unwrap();
    fs::write(root.join("src/pkg/__init__.py"), API).unwrap();
    for name in ["engine", "second"] {
        fs::write(root.join(format!("src/pkg/{name}.py")), CLASS).unwrap();
    }
    fs::write(root.join("test_app.py"), TEST).unwrap();
}

#[test]
fn direct_reexports_disambiguate_and_refresh_after_only_an_initializer_changes() {
    let d = tempdir().unwrap();
    let root = d.path();
    setup(root);
    fs::write(
        root.join("src/pkg/use.py"),
        "from . import Public\ndef relay(value: Public): value.send()\n",
    )
    .unwrap();
    fs::write(root.join("src/pkg/tests/test_more.py"),
        "from .. import Public as C\nfrom ..engine import Client as Direct\ndef direct(): Direct().send()\ndef via_pkg(): C().send()\n").unwrap();
    let init = root.join("src/pkg/__init__.py");
    let db = root.join("db.sqlite");
    let f = CodeFacts::open_with_lsp(root, &db, LspMode::Off).unwrap();
    let real = "src/pkg/engine.py";
    let other = "src/pkg/second.py";
    assert_eq!(
        callers(&f, real),
        ["direct", "relay", "test_send", "via_pkg"]
    );
    assert!(callers(&f, other).is_empty());
    let result = impact(&f, real);
    let test = result["tests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["symbol"]["name"] == "test_send")
        .unwrap();
    assert_eq!(test["symbol"]["name"], "test_send");
    assert_eq!(test["witness"]["evidence"]["file_path"], "test_app.py");
    assert_eq!(test["witness"]["evidence"]["start_line"], 5);
    assert_eq!(
        test["witness"]["evidence"]["source_hash"],
        format!("{:x}", Sha256::digest(TEST))
    );
    assert_eq!(
        result["definition"]["evidence"]["source_hash"],
        format!("{:x}", Sha256::digest(CLASS))
    );
    let revised = API.replace("engine", "second");
    assert_eq!(revised.len(), API.len());
    fs::write(&init, revised).unwrap();
    assert_eq!(callers(&f, real), ["direct"]);
    assert_eq!(callers(&f, other), ["relay", "test_send", "via_pkg"]);
    fs::remove_file(&init).unwrap();
    assert!(callers(&f, other).is_empty());
    fs::write(&init, "from pkg.engine import Client as Public\n").unwrap();
    drop(f);
    let f = CodeFacts::open_with_lsp(root, &db, LspMode::Off).unwrap();
    assert_eq!(
        callers(&f, real),
        ["direct", "relay", "test_send", "via_pkg"]
    );
    assert!(callers(&f, other).is_empty());
    assert!(f
        .impact(ImpactOptions {
            symbol: "Derived.send",
            file_path: Some("test_app.py"),
            max_depth: Some(1),
            limit: Some(50)
        })
        .unwrap()["affected"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn ambiguous_dynamic_and_cyclic_exports_cannot_invent_static_receivers() {
    let d = tempdir().unwrap();
    let root = d.path();
    setup(root);
    let f = CodeFacts::open_with_lsp(root, root.join("db.sqlite"), LspMode::Off).unwrap();
    let real = "src/pkg/engine.py";
    let init = root.join("src/pkg/__init__.py");
    assert_eq!(callers(&f, real), ["test_send"]);
    for bad in [
        "from .second import Client as Public\n",
        "from .engine import *\n",
        "Public = Client\n",
        "Public = get_client()\n",
        "del Public\n",
        "if unknown: Public = Other\n",
        "Public.send = patch\n",
        "setattr(Public,'send',patch)\n",
        "class Public: pass\n",
        "def Public(): pass\n",
        "def patch(): Public.send = other\n",
        "def replace():\n    global Public\n    Public = Other\n",
        "class Child(Public): pass\n",
    ] {
        fs::write(&init, format!("{API}{bad}")).unwrap();
        assert!(callers(&f, real).is_empty(), "{bad}");
    }
    for wrong in [
        "from pkg import Public\n",
        "from . import Public\n",
        "if cond: from .engine import Client as Public\n",
        "from ..engine import Client as Public\n",
        "from .inner import Public\n",
    ] {
        fs::create_dir_all(root.join("src/pkg/inner")).unwrap();
        fs::write(
            root.join("src/pkg/inner/__init__.py"),
            "from .. import Public\n",
        )
        .unwrap();
        fs::write(&init, wrong).unwrap();
        assert!(callers(&f, real).is_empty(), "{wrong}");
    }
    fs::write(&init, API).unwrap();
    assert_eq!(callers(&f, real), ["test_send"]);
    for (path, extra) in [
        ("pkg.py", CLASS),
        ("src/pkg/Public.py", CLASS),
        ("src/pkg.py", CLASS),
        ("src/pkg/engine/__init__.py", CLASS),
        ("user.py", "from pkg import Public as C\nC.send = patch\n"),
        (
            "user.py",
            "from pkg.engine import Client\nClient.send = patch\n",
        ),
        (
            "user.py",
            "from pkg import Public as P\nclass Child(P): pass\n",
        ),
    ] {
        let file = root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, extra).unwrap();
        assert!(callers(&f, real).is_empty(), "{path} {extra}");
        fs::remove_file(file).unwrap();
        assert_eq!(callers(&f, real), ["test_send"]);
    }
}

#[test]
fn repeated_direct_construction_retains_only_invariant_local_types() {
    let d = tempdir().unwrap();
    let root = d.path();
    fs::write(root.join("engine.py"), CLASS).unwrap();
    fs::write(
        root.join("use.py"),
        r#"from engine import Client

def repeated():
    c = Client()
    c.send()
    c = Client()
    c.send()

def before():
    c.send()
    c = Client()
    c = Client()

def conditional():
    c = Client()
    if flag: c = Client()
    c.send()

def alternate():
    c = Client()
    c = Other()
    c.send()

def fallback():
    c = Client()
    try: c = Client()
    except ValueError: pass
    c.send()

def aliased():
    c = Client()
    with other as c: c.send()
    c = Client()

def retyped():
    c = Client()
    c: Other = Client()
    c.send()

def parameter(c: Client):
    c = Client()
    c.send()
"#,
    )
    .unwrap();
    let f = CodeFacts::open_with_lsp(root, root.join("db.sqlite"), LspMode::Off).unwrap();
    assert_eq!(callers(&f, "engine.py"), ["repeated"]);
    let page = impact(&f, "engine.py");
    let mut lines = vec![page["affected"][0]["witness"]["evidence"]["start_line"]
        .as_u64()
        .unwrap()];
    for site in page["review"]["sites"].as_array().into_iter().flatten() {
        if site["evidence"]["confidence"] == "static" {
            lines.push(site["evidence"]["start_line"].as_u64().unwrap());
        }
    }
    lines.sort_unstable();
    lines.dedup();
    assert_eq!(lines, [5, 7]);
}

#[test]
fn star_imports_do_not_mask_a_later_class_or_rescue_an_earlier_one() {
    let d = tempdir().unwrap();
    let root = d.path();
    let lib = root.join("engine.py");
    fs::write(
        root.join("use.py"),
        "from engine import Client\ndef use(): Client().send()\n",
    )
    .unwrap();
    let f = CodeFacts::open_with_lsp(root, root.join("db.sqlite"), LspMode::Off).unwrap();
    fs::write(&lib, format!("from .extras import *\n{CLASS}")).unwrap();
    assert_eq!(callers(&f, "engine.py"), ["use"]);
    for stmt in [
        "from extras import *",
        "if cond: from extras import *",
        "with patch as Client: pass",
    ] {
        fs::write(&lib, format!("{CLASS}{stmt}\n")).unwrap();
        assert!(callers(&f, "engine.py").is_empty(), "{stmt}");
    }
    fs::create_dir(root.join("pkg")).unwrap();
    fs::write(
        root.join("pkg/__init__.py"),
        format!("{CLASS}    def self_call(self): self.send()\n"),
    )
    .unwrap();
    assert_eq!(callers(&f, "pkg/__init__.py"), ["self_call"]);
}

#[test]
fn bare_relative_import_never_resolves_to_an_adjacent_module() {
    let dir = tempdir().unwrap();
    let p = dir.path();
    let facts = CodeFacts::open_with_lsp(p, p.join("state.db"), LspMode::Off).unwrap();
    fs::create_dir_all(p.join("pkg/sub")).unwrap();
    fs::write(
        p.join("pkg/sub/caller.py"),
        "from . import Client\ndef use(): Client().send()\n",
    )
    .unwrap();
    fs::write(p.join("pkg/sub.py"), CLASS).unwrap();
    assert!(callers(&facts, "pkg/sub.py").is_empty());
}

#[test]
fn python_comprehensions_preserve_unshadowed_receivers_only() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let source = r#"class Client:
    def send(self): pass
    def iterator(self):
        return [a for a, b in self.send().items()]
    def immediate(self, docs):
        return [self.send() for doc in docs]
    def constructor(self, docs):
        c = Client()
        return {d: c.send() for d in docs}
    def lazy_source(self):
        return (doc for doc in self.send())
    def shadow(self, docs):
        return [self.send() for self in docs]
    def shadow_unpack(self, docs):
        return [self.send() for key, self in docs]
    def shadow_type(self, docs):
        return [Client().send() for Client in docs]
    def shadow_var(self, docs):
        c = Client()
        return [c.send() for c in docs]
    def nested(self, docs):
        return [[self.send() for doc in docs] for self in docs]
    def nested_lambda(self, docs):
        return [(lambda self: self.send())(doc) for doc in docs]
    def multiple(self, docs):
        return [self.send() for row in docs for self in row]
    def deferred(self, docs):
        return (self.send() for doc in docs)

def walrus(docs):
    c = Client()
    return [c.send() for doc in docs if (c := doc)]

def patch(docs):
    c = Client()
    return [c.send() for doc in docs if setattr(c, 'send', doc)]
"#;
    fs::write(root.join("lib.py"), source).unwrap();
    let f = CodeFacts::open_with_lsp(root, root.join("db.sqlite"), LspMode::Off).unwrap();
    assert_eq!(
        callers(&f, "lib.py"),
        ["constructor", "immediate", "iterator", "lazy_source"]
    );
    let page = impact(&f, "lib.py");
    let mut lines = page["affected"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["witness"]["evidence"]["start_line"].as_u64().unwrap())
        .collect::<Vec<_>>();
    lines.sort_unstable();
    assert_eq!(lines, [4, 6, 9, 11]);
}

#[test]
fn comprehension_calls_use_the_receiver_visible_at_each_token() {
    use codefacts::graph::store::GraphStore;
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("pkg")).unwrap();
    fs::write(root.join("pkg/__init__.py"), "").unwrap();
    fs::write(root.join("pkg/engine.py"), CLASS).unwrap();
    fs::write(root.join("pkg/other.py"), CLASS).unwrap();
    let source = r#"from pkg.engine import Client as Port

def tuple_keys(client: Port):
    return {key.split(".")[0] for key, _ in client.send()}
def mixed(client: Port, item: Port):
    return {item.send() for item in client.send()}
def same(client: Port):
    return [client.send() for client in client.send() if client.send()]
def deferred(client: Port):
    return (client.send() for client in client.send())
def alias_target(client: Port):
    return [Port().send() for Port in client.send()]
def in_filter(client: Port, docs):
    return [item.send() for item in docs if client.send()]
def reassigned(client: Port, other):
    client = other
    return {key.split(".")[0] for key, _ in client.send()}
def modified(client: Port):
    return [item.send() for item in client.send() if setattr(client, "send", item)]
def invalidated(client: Port):
    return [item.send() for item in client.send() if (client := item)]
def nested(client: Port, docs):
    return [[client.send() for item in docs] for client in client.send()]
"#;
    fs::write(root.join("caller.py"), source).unwrap();
    let db = root.join("db.sqlite");
    let f = CodeFacts::open_with_lsp(root, &db, LspMode::Off).unwrap();
    assert_eq!(
        callers(&f, "pkg/engine.py"),
        [
            "alias_target",
            "deferred",
            "in_filter",
            "mixed",
            "same",
            "tuple_keys"
        ]
    );
    assert!(callers(&f, "pkg/other.py").is_empty());
    let page = impact(&f, "pkg/engine.py");
    let store = GraphStore::new(db.to_str().unwrap()).unwrap();
    let mut actual = store
        .get_in_edges(page["definition"]["id"].as_str().unwrap(), Some("calls"))
        .unwrap()
        .into_iter()
        .filter_map(|e| e.metadata)
        .filter(|m| !m.contains_key("confidence"))
        .map(|m| m["call_position"].clone())
        .collect::<Vec<_>>();
    let mut expected = [4, 6, 8, 10, 12, 14].map(|n| {
        let line = source.lines().nth(n - 1).unwrap();
        let col = if n == 8 {
            line.find("in client.send").unwrap() + "in client.".len()
        } else {
            line.rfind("send").unwrap()
        };
        format!("{n}:{col}")
    });
    actual.sort();
    expected.sort();
    assert_eq!(actual, expected);
}
