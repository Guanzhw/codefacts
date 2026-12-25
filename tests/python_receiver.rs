use codefacts::{
    lsp::LspMode,
    service::{CodeFacts, ImpactOptions},
};
use std::fs;
use tempfile::tempdir;

fn impact(f: &CodeFacts, s: &str) -> serde_json::Value {
    f.impact(ImpactOptions {
        symbol: s,
        file_path: None,
        max_depth: Some(1),
        limit: Some(50),
    })
    .unwrap()
}

#[test]
fn python_static_receivers_observe_class_identity_and_local_flow() {
    let d = tempdir().unwrap();
    let file = d.path().join("app.py");
    fs::write(
        file,
        r#"class Client:
    def send(self): pass
    def relay(self): self.send()
    @staticmethod
    def shadow(self): self.send()
    def change(self):
        self = Other()
        self.send()

class Other:
    def send(self): pass
    def relay(self): self.send()

def test_one():
    c = Client()
    c.send()
    Other().send()

def two(c: Client):
    c.send()

def uncertain(Client, other):
    c = Client()
    c.send()
    other.send()

def changed(c: Client):
    if cond: c = Other()
    c.send()

def loop(c: Client):
    for c in xs: c.send()

def nested():
    c = Client()
    return lambda c: c.send()

def comp(c: Client):
    return [c.send() for c in others]

def replacement():
    c = Client()
    c.send = lambda: 0
    c.send()

def dispatch(c):
    c.send()

def fallback(c: Client = Other()):
    c.send()

def patched(c: Client):
    setattr(c, 'send', other)
    c.send()
"#,
    )
    .unwrap();
    let f = CodeFacts::open_with_lsp(d.path(), d.path().join("state.db"), LspMode::Off).unwrap();
    let page = impact(&f, "Client.send");
    let rows = page["affected"].as_array().unwrap();
    let mut got = rows
        .iter()
        .map(|a| {
            (
                a["symbol"]["name"].as_str().unwrap(),
                a["witness"]["receiver_binding"].as_str().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    got.sort();
    assert_eq!(
        got,
        [
            ("relay", "python_self"),
            ("test_one", "python_constructor"),
            ("two", "python_annotation")
        ]
    );
    assert_eq!(page["tests"][0]["symbol"]["name"], "test_one");
    assert_eq!(page["tests"][0]["witness"]["call_position"], "16:6");
    assert_eq!(f.path("two", "Client.send", None).unwrap()["status"], "ok");
    assert_eq!(
        f.path("dispatch", "Client.send", None).unwrap()["status"],
        "no_static_path"
    );
    assert_eq!(
        impact(&f, "Other.send")["affected"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn python_bound_imports_are_revalidated_on_both_sides_of_an_edit() {
    let d = tempdir().unwrap();
    fs::create_dir(d.path().join("pkg")).unwrap();
    let lib = d.path().join("pkg/lib.py");
    let client = d.path().join("pkg/client.py");
    let foreign = d.path().join("patch.py");
    let source = "class Transport:\n    def run(self): pass\n";
    fs::write(&lib, source).unwrap();
    fs::write(&client,"from .lib import Transport as T\n\ndef test_use():\n    t = T()\n    t.run()\n\ndef execute(t: T): t.run()\n").unwrap();
    fs::write(
        d.path().join("test_absolute.py"),
        "from pkg.lib import Transport as Sender\ndef test_absolute(): Sender().run()\n",
    )
    .unwrap();
    fs::write(
        d.path().join("other.py"),
        "class Transport:\n    def run(self): pass\n",
    )
    .unwrap();
    let db = d.path().join("state.db");
    let count = || {
        let f = CodeFacts::open_with_lsp(d.path(), &db, LspMode::Off).unwrap();
        let v = f
            .impact(ImpactOptions {
                symbol: "Transport.run",
                file_path: Some("pkg/lib.py"),
                max_depth: Some(1),
                limit: Some(50),
            })
            .unwrap();
        v["affected"].as_array().unwrap().len()
    };
    assert_eq!(count(), 3);
    fs::write(
        &foreign,
        "from pkg.lib import Transport as Alias\nclass Override(Alias):\n    def run(self): pass\n",
    )
    .unwrap();
    assert_eq!(count(), 0);
    fs::remove_file(&foreign).unwrap();
    assert_eq!(count(), 3);
    fs::write(
        &foreign,
        "from pkg.lib import Transport as Alias\nAlias.run = mock\n",
    )
    .unwrap();
    assert_eq!(count(), 0);
    fs::remove_file(&foreign).unwrap();
    assert_eq!(count(), 3);
    for wrong in [
        "class Transport:\n    @property\n    def run(self): pass\n",
        "class Transport:\n    def run(self): pass\n    def run(self): pass\n",
        "class Transport:\n    def run(self): pass\n    def __init__(self): self.run = print\n",
        "class Transport:\n    def run(self): pass\nTransport = object\n",
        "class Transport:\n    def __getattribute__(self, key): pass\n    def run(self): pass\n",
    ] {
        fs::write(&lib, wrong).unwrap();
        let f = CodeFacts::open_with_lsp(d.path(), &db, LspMode::Off).unwrap();
        assert_eq!(
            f.path("test_use", "method:pkg/lib.py:run:2", None).unwrap()["status"]
                .as_str()
                .map(|s| s == "ok"),
            Some(false),
            "{wrong}"
        );
    }
    fs::write(&lib, source).unwrap();
    assert_eq!(count(), 3);
    fs::write(
        &client,
        "from .lib import Transport as T\nT = object\ndef test_use(): T().run()\n",
    )
    .unwrap();
    assert_eq!(count(), 1);
    fs::remove_file(&lib).unwrap();
    let f = CodeFacts::open_with_lsp(d.path(), &db, LspMode::Off).unwrap();
    assert!(impact(&f, "Transport.run")["affected"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn python_with_aliases_split_a_binding_without_linking_file_handles() {
    let d = tempdir().unwrap();
    fs::write(
        d.path().join("doc.py"),
        r#"class Doc:
    def read(self): pass

def use(path):
    with open(path) as f: f.read()
    f = Doc()
    f.read()
    with open(path) as f: f.read()
    f.read()

def conditional(path):
    f = Doc()
    if path:
        with open(path) as f: f.read()
    f.read()

def multiline():
    return Doc(
    ).read()
"#,
    )
    .unwrap();
    let f = CodeFacts::open_with_lsp(d.path(), d.path().join("state.db"), LspMode::Off).unwrap();
    let page = impact(&f, "Doc.read");
    let mut lines = page["affected"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["witness"]["evidence"]["start_line"].as_u64().unwrap())
        .collect::<Vec<_>>();
    lines.sort();
    assert_eq!(lines, [7, 19], "{page}");
    assert!(!page["review"]["sites"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|site| site["evidence"]["confidence"] == "static"));
}

#[test]
fn python_visible_dispatch_changes_never_establish_an_exact_target() {
    let d = tempdir().unwrap();
    let db = d.path().join("state.db");
    let patch = d.path().join("pkg/p.py");
    fs::create_dir(d.path().join("pkg")).unwrap();
    fs::write(
        d.path().join("pkg/lib.py"),
        "class Client:\n    def run(self): pass\n",
    )
    .unwrap();
    for body in [
        "@reg\nclass Child(C):\n    def run(self): pass",
        "setattr(C, 'run', patch)",
        "def patch(): C.run = fake",
        "def patch(): setattr(C, 'run', fake)",
        "from another import *\nclass Child(C): pass",
    ] {
        fs::write(&patch, format!("from .lib import Client as C\n{body}\n")).unwrap();
        fs::write(
            d.path().join("pkg/use.py"),
            "from .lib import Client\ndef caller(): Client().run()\n",
        )
        .unwrap();
        let f = CodeFacts::open_with_lsp(d.path(), &db, LspMode::Off).unwrap();
        assert_eq!(
            impact(&f, "Client.run")["affected"]
                .as_array()
                .unwrap()
                .len(),
            0,
            "{body}"
        );
    }
    fs::remove_file(&patch).unwrap();
    for body in [
        "x = C()\n    x.__class__ = Other\n    x.run()",
        "x = C()\n    x.__dict__['run'] = fn\n    x.run()",
        "x = C()\n    alias = x\n    alias.run = fn\n    x.run()",
        "x: Other = C()\n    x.run()",
        "x = C()\n    with open(path) as C: C().run()",
    ] {
        fs::write(
            d.path().join("pkg/use.py"),
            format!("from .lib import Client as C\ndef caller():\n    {body}\n"),
        )
        .unwrap();
        let f = CodeFacts::open_with_lsp(d.path(), &db, LspMode::Off).unwrap();
        assert_eq!(
            impact(&f, "Client.run")["affected"]
                .as_array()
                .unwrap()
                .len(),
            0,
            "{body}"
        );
    }
    fs::write(
        d.path().join("pkg/use.py"),
        "from .lib import Client as C\nclass Other:\n    def caller(self: C): self.run()\n",
    )
    .unwrap();
    let f = CodeFacts::open_with_lsp(d.path(), &db, LspMode::Off).unwrap();
    assert_eq!(
        impact(&f, "Client.run")["affected"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn direct_initializer_call_requires_both_class_bodies_and_no_override() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let pkg = root.path().join("pkg");
    fs::create_dir(&pkg).unwrap();
    let base = pkg.join("__init__.py");
    let client = pkg.join("use.py");
    let other = pkg.join("other.py");
    let parent = "class Plain:\n    def __init__(self,**kwargs): self.value=kwargs\n";
    let child="from . import Plain as P\nclass Holder(P):\n    def __init__(self,**kwargs):\n        super().__init__(**kwargs)\n        self.fetch()\n    def fetch(self): pass\n    def send(self): self.fetch()\n";
    fs::write(&base, parent).unwrap();
    fs::write(&client, child).unwrap();
    fs::write(&other, "class Another:\n    def fetch(self): pass\n").unwrap();
    let db = state.path().join("db");
    let open = || CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
    let read = |f: &CodeFacts| {
        let r = impact(f, "Holder.fetch");
        r["affected"].as_array().map_or(vec![], |a| {
            a.iter()
                .filter(|x| x["witness"]["kind"] == "calls")
                .cloned()
                .collect::<Vec<_>>()
        })
    };
    let f = open();
    let found = read(&f);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(
        found[0]["witness"]["receiver_binding"],
        "python_own_initializer"
    );
    assert_eq!(found[0]["witness"]["call_position"], "5:13");
    assert_eq!(found[0]["symbol"]["name"], "__init__");
    for changed in [
        format!("{parent}    def fetch(self): pass\n"),
        format!("{parent}    def __init_subclass__(cls): pass\n"),
        format!("{parent}    def __getattribute__(self,key): pass\n"),
        format!("{parent}    def update(self): self.fetch = override\n"),
        format!("{parent}    @property\n    def other(self): pass\n"),
        format!("{parent}    fetch=other\n"),
        format!("{parent}Plain = unknown\n"),
        format!("{parent}Plain.__init__=other\n"),
        format!("{parent}Plain.fetch=other\n"),
        format!("@decorator\n{parent}"),
        parent.replace("self.value=kwargs", "self.fetch=kwargs"),
        parent.replace("self.value=kwargs", "self . fetch,x=other,0"),
        parent.replace("self.value=kwargs", "alias,x=self,0;alias.fetch=override"),
        parent.replace("self.value=kwargs", "setattr(self,key,val)"),
        parent.replace("Plain:", "Plain(Other):"),
        parent.replace("Plain:", "Plain(metaclass=M):"),
        parent.replace("Plain:", "Unseen:"),
    ] {
        fs::write(&base, &changed).unwrap();
        assert!(read(&f).is_empty(), "{changed}");
    }
    fs::write(&base, parent).unwrap();
    let old = fs::metadata(&base).unwrap().modified().unwrap();
    assert_eq!(read(&f), found);
    fs::write(&base, parent.replace("self.value", "self.fetch")).unwrap();
    fs::File::options()
        .write(true)
        .open(&base)
        .unwrap()
        .set_modified(old)
        .unwrap();
    assert!(read(&f).is_empty());
    fs::write(&base, parent).unwrap();
    assert_eq!(read(&f), found);
    fs::write(pkg.join("Plain.py"), "").unwrap();
    assert!(read(&f).is_empty());
    fs::remove_file(pkg.join("Plain.py")).unwrap();
    assert_eq!(read(&f), found);
    fs::write(&other, "from .use import Holder as H\nclass Sub(H): pass\n").unwrap();
    assert!(read(&f).is_empty());
    fs::write(&other, "from . import Plain\nPlain.__init__ = f\n").unwrap();
    assert!(read(&f).is_empty());
    for body in [
        "(Holder).fetch = override",
        "Alias=Holder\nclass Sub(Alias):pass",
        "def outer():\n    def inner():Holder.fetch=override",
        "from builtins import setattr as put\nput(Holder,'fetch',override)",
    ] {
        fs::write(&other, format!("from .use import Holder\n{body}\n")).unwrap();
        assert!(read(&f).is_empty(), "{body}");
    }
    fs::write(&other, "").unwrap();
    assert_eq!(read(&f), found);
    for changed in [
        child.replace("Holder(P)", "Holder(P, M)"),
        child.replace("Holder(P)", "Holder(P, metaclass=M)"),
        child.replace("class Holder", "@plugin\nclass Holder"),
        child.replace("class Holder", "P = other\nclass Holder"),
        child.replace("def fetch", "@wrapper\n    def fetch"),
        child.replace("def fetch", "fetch = f\n    def fetch"),
        child.replace("self.fetch()", "self=other; self.fetch()"),
        child.replace("self.fetch()", "self.fetch=f; self.fetch()"),
        child.replace("self.fetch()", "other.fetch()"),
        child.replace("self.fetch()", "alias=self; alias.fetch=f; self.fetch()"),
        child.replace("self.fetch()", "self.__class__=A; self.fetch()"),
        child.replace("self.fetch()", "self.__dict__['fetch']=f; self.fetch()"),
        child.replace("self.fetch()", "setattr(self, 'fetch', f); self.fetch()"),
        child.replace("self.fetch()", "later(lambda: self.fetch())"),
        child.replace(
            "self.fetch()",
            "self.__dict__.update({'fetch': other}); self.fetch()",
        ),
        child.replace("self.fetch()", "vars(self)['fetch']=other; self.fetch()"),
        child.replace("self.fetch()", "type(self).fetch=other; self.fetch()"),
        child.replace("self.fetch()", "(self).fetch=other; self.fetch()"),
        child.replace(
            "self.fetch()",
            "update=object.__setattr__;update(self,'fetch',other);self.fetch()",
        ),
        child.replace("def __init__", "async def __init__"),
        child.replace("self.fetch()", "yield 0; self.fetch()"),
        child.replace("self.fetch()", "super().fetch()"),
        child.replace("self.fetch()", "if ok: self.fetch()"),
        format!("{child}    def __setattr__(self,key,val):pass\n"),
        format!("{child}Holder.fetch=other\n"),
    ] {
        fs::write(&client, &changed).unwrap();
        assert!(read(&f).is_empty(), "{changed}");
    }
    fs::write(&client, child).unwrap();
    drop(f);
    assert_eq!(read(&open()), found);
    fs::remove_file(&base).unwrap();
    assert!(read(&open()).is_empty());
}

#[test]
fn indirect_python_method_replacements_do_not_become_static_calls() {
    let d = tempdir().unwrap();
    let caller = d.path().join("app.py");
    let db = d.path().join("state.db");
    // Isolate each program. A write to the class in one program must not
    // hide a broken check on an instance in another.
    for write in [
        "((c)).send = fake",
        "a = (c); a.send = fake",
        "(a) = c; a.send = fake",
        "a = b = c; a.send = fake",
        "a = c; b = a; a = b; b.send = fake",
        "[a, _] = [c, 2]; a.send = fake",
        "pair = c, 2; a, _ = pair; a.send = fake",
        "if (a := c): a.send = fake",
        "for a in (c,): a.send = fake",
        "a = c if enabled else other; a.send = fake",
        "def change(): c.send = fake\n    change()",
        "a = c\n    def change(): b = a; b.send = fake\n    change()",
        "def change(): Client.send = replacement\n    change()",
        "def change():\n        nonlocal c\n        c = other\n    change()",
        "(c).__dict__['send'] = fake",
        "c.__dict__.update(send=fake)",
        "a = c.__dict__; b = a; b['send'] = fake",
        "vars(c)['send'] = fake",
        "vars(c).update(send=fake)",
        "(Client).send = replacement",
        "alias = (Client); alias.send = replacement",
        "c.__class__.send = replacement",
        "type(c).send = replacement",
    ] {
        fs::write(&caller,format!("class Client:\n    def send(self): pass\n\ndef invoke():\n    c = Client()\n    {write}\n    c.send()\n")).unwrap();
        let f = CodeFacts::open_with_lsp(d.path(), &db, LspMode::Off).unwrap();
        assert_eq!(
            impact(&f, "Client.send")["affected"],
            serde_json::json!([]),
            "{write}"
        );
        assert_eq!(
            f.path("invoke", "Client.send", None).unwrap()["status"],
            "no_static_path",
            "{write}"
        );
    }
    fs::write(
        &caller,
        r#"class Client:
    def send(self): pass
    def cleanup(self):
        self.__dict__.clear()
        self.serialize = lambda: 1
    def route(self):
        self.send()

def invoke():
    c = Client()
    a = c
    a.other = fake
    def change(c): c.send = fake
    change(other)
    c.send()
"#,
    )
    .unwrap();
    let f = CodeFacts::open_with_lsp(d.path(), &db, LspMode::Off).unwrap();
    assert_eq!(
        impact(&f, "Client.send")["affected"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn python_copies_need_one_stable_unconditional_source() {
    let d = tempdir().unwrap();
    let db = d.path().join("db");
    let source = d.path().join("app.py");
    fs::write(
        d.path().join("net.py"),
        "class Port:\n    def send(self): pass\n",
    )
    .unwrap();
    let code = r#"from net import Port as Endpoint

class File:
    def send(self): pass
    def invoke(self):
        tmp = self
        tmp.send()

def direct():
    client = Endpoint()
    tmp = (client)
    tmp.send()

def typed(client: Endpoint):
    alias: Endpoint = client
    second = alias
    second.send()
"#;
    fs::write(&source, code).unwrap();
    let count = || {
        let f = CodeFacts::open_with_lsp(d.path(), &db, LspMode::Off).unwrap();
        let page = impact(&f, "Port.send");
        let mut got = page["affected"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| {
                (
                    v["symbol"]["name"].as_str().unwrap().to_owned(),
                    v["witness"]["receiver_binding"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                )
            })
            .collect::<Vec<_>>();
        got.sort();
        assert_eq!(
            impact(&f, "File.send")["affected"][0]["witness"]["receiver_binding"],
            "python_self_alias"
        );
        got
    };
    assert_eq!(
        count(),
        vec![
            ("direct".into(), "python_constructor_alias".into()),
            ("typed".into(), "python_annotation_alias".into())
        ]
    );
    for bad in [
        "alias = client; alias = File()",
        "alias = client; client = File()",
        "alias = client; other = client; other.send = fake",
        "alias = client; client.send = fake",
        "alias = client; alias.__class__ = File",
        "alias = client; a = alias; a.send = fake",
        "if enabled: alias = client",
        "alias: File = client",
        "alias = client\n    with open(path) as alias: pass",
        "alias = client\n    def replace(): alias.send = fake",
        "alias = client\n    for alias in files: pass",
        "alias = client\n    del client",
        "alias = client\n    alias = client",
        "alias = client\n    class Endpoint: pass",
    ] {
        fs::write(&source, code.replace("alias: Endpoint = client", bad)).unwrap();
        assert_eq!(
            count(),
            vec![("direct".into(), "python_constructor_alias".into())],
            "{bad}"
        );
    }
}

#[test]
fn python_type_only_imports_are_never_constructor_or_export_bindings() {
    let d = tempdir().unwrap();
    let db = d.path().join("state.db");
    fs::create_dir(d.path().join("app")).unwrap();
    fs::write(
        d.path().join("app/model.py"),
        "class Port:\n    def send(self): pass\n",
    )
    .unwrap();
    let file = d.path().join("app/use.py");
    let ok = r#"from __future__ import annotations
from typing import TYPE_CHECKING
if TYPE_CHECKING:
    from .model import Port as Target

def relay(value: Target):
    other = value
    other.send()

def literal(value: "Target"):
    value.send()

def wrong():
    Target().send()
    local = Target()
    local.send()
"#;
    let get = |code: &str| {
        fs::write(&file, code).unwrap();
        let f = CodeFacts::open_with_lsp(d.path(), &db, LspMode::Off).unwrap();
        let page = impact(&f, "Port.send");
        let mut got = page["affected"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| {
                (
                    a["symbol"]["name"].as_str().unwrap().to_owned(),
                    a["witness"]["receiver_binding"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                )
            })
            .collect::<Vec<_>>();
        got.sort();
        got
    };
    let expected = vec![
        ("literal".into(), "python_type_checking".into()),
        ("relay".into(), "python_type_checking_alias".into()),
    ];
    assert_eq!(get(ok), expected);
    let duplicate =
        format!("{ok}\nif __name__ == '__main__':\n    from app.model import Port as Target\n");
    assert_eq!(get(&duplicate), expected);
    assert_eq!(
        get(&ok.replace("from __future__ import annotations\n", "")),
        expected[..1]
    );
    for invalid in [
        ok.replace("from typing import", "from custom import"),
        ok.replace("if TYPE_CHECKING:", "if enabled:"),
        ok.replace(
            "if TYPE_CHECKING:",
            "TYPE_CHECKING = False\nif TYPE_CHECKING:",
        ),
        ok.replace("from .model import Port as Target", "from .model import *"),
        ok.replace(
            "if TYPE_CHECKING:",
            "from another import *\nif TYPE_CHECKING:",
        ),
        ok.replace(
            "def relay",
            "else:\n    from other import Target\ndef relay",
        ),
        ok.replace("def relay", "Target = Other\ndef relay"),
        ok.replace("def relay", "Target.send = replacement\ndef relay"),
        ok.replace(
            "def relay",
            "from another import Other as Target\ndef relay",
        ),
        ok.replace("def relay", "class Target: pass\ndef relay"),
        ok.replace("other = value", "other = value\n    value = different")
            .replace("value.send()", "value.send = f\n    value.send()"),
        ok.replace(": Target)", ": Target | Other)")
            .replace("\"Target\"", "\"Target | Other\""),
        duplicate.replace("from app.model", "from another"),
        duplicate.replace("from app.model import Port", "from app.model import Other"),
        format!("{ok}\nclass Child(Target): pass\n"),
    ] {
        assert!(get(&invalid).is_empty(), "{invalid}");
    }
    fs::write(d.path().join("typing.py"), "TYPE_CHECKING=True\n").unwrap();
    assert!(get(ok).is_empty());
    fs::remove_file(d.path().join("typing.py")).unwrap();
    assert_eq!(get(ok), expected);
    fs::create_dir_all(d.path().join("src/app")).unwrap();
    fs::write(d.path().join("src/app/model.py"), "class Other: pass\n").unwrap();
    assert!(get(&duplicate).is_empty());
    assert_eq!(get(ok), expected);
}

#[test]
fn quoted_python_annotations_follow_the_same_class_guards_and_shadowing_rules() {
    let d = tempdir().unwrap();
    let path = d.path().join("use.py");
    let target = d.path().join("api.py");
    let base = "class Send:\n    def relay(self):pass\n";
    fs::write(&target, base).unwrap();
    fs::write(
        &path,
        r#"from api import Send
def call(x: 'Send'):
    x.relay()
def changed(x: "Send"):
    x = Other()
    x.relay()
def generic[Send](x: "Send"):
    x.relay()
class Local:
    Send = Other
    def hidden(self, x:"Send"):
        x.relay()
class Container[Send]:
    def shadow(self,x:'Send'):
        x.relay()
"#,
    )
    .unwrap();
    let f = CodeFacts::open_with_lsp(d.path(), d.path().join("state.db"), LspMode::Off).unwrap();
    let result = impact(&f, "Send.relay");
    assert_eq!(result["affected"].as_array().unwrap().len(), 1, "{result}");
    assert_eq!(result["affected"][0]["symbol"]["name"], "call");
    assert_eq!(
        result["affected"][0]["witness"]["receiver_binding"],
        "python_forward_annotation"
    );
    fs::write(target, format!("{base}\nclass Child(Send): pass\n")).unwrap();
    assert_eq!(impact(&f, "Send.relay")["affected"], serde_json::json!([]));
}

#[test]
fn typing_final_does_not_override_dispatch_or_module_checks() {
    let d = tempdir().unwrap();
    let db = d.path().join("index");
    let model = d.path().join("api.py");
    let valid = "from typing import final\n@final\nclass Port:\n    def ping(self): pass\n";
    fs::write(
        d.path().join("use.py"),
        r#"from __future__ import annotations
from typing import TYPE_CHECKING
if TYPE_CHECKING:
    from api import Port

def relay(arg: Port):
    p = arg
    p.ping()
"#,
    )
    .unwrap();
    let count = |source: &str| {
        fs::write(&model, source).unwrap();
        let f = CodeFacts::open_with_lsp(d.path(), &db, LspMode::Off).unwrap();
        impact(&f, "Port.ping")["affected"]
            .as_array()
            .unwrap()
            .len()
    };
    assert_eq!(count(valid), 1);
    for invalid in [
        valid.replace("from typing", "from other"),
        valid.replace("@final", "@final()"),
        valid.replace("@final", "@final\n@factory"),
        valid.replace("@final", "@replace\n@final"),
        valid.replace("@final", "final=factory\n@final"),
        valid.replace("@final", "from custom import *\n@final"),
        valid.replace("@final", "import custom as final\n@final"),
        valid.replace("@final", "@final_alias"),
        valid.replace("Port:", "Port(Base):"),
        valid.replace("def ping", "@other\n    def ping"),
        format!("{valid}    def patch(self): self.ping = fake\n"),
        format!("{valid}Port.ping=other\n"),
        format!("{valid}class Override(Port): pass\n"),
        format!("{valid}Port = Other\n"),
        format!("{valid}    def __getattribute__(self,key): return fake\n"),
    ] {
        assert_eq!(count(&invalid), 0, "{invalid}");
    }
    fs::write(d.path().join("typing.py"), "def final(cls): return None\n").unwrap();
    assert_eq!(count(valid), 0);
    fs::remove_file(d.path().join("typing.py")).unwrap();
    assert_eq!(count(valid), 1);
}

#[test]
fn standard_dataclass_only_binds_explicit_methods_under_normal_dispatch_checks() {
    let d = tempdir().unwrap();
    let db = d.path().join("index");
    let file = d.path().join("model.py");
    let valid = "from dataclasses import dataclass\n@dataclass\nclass Port:\n    width: int = 1\n    def ping(self): return self.width\n";
    let invoke = "from model import Port\ndef use(port: Port): return port.ping()\nclass Other:\n    def ping(self): return 2\n    def own(self): return self.ping()\n";
    fs::write(d.path().join("caller.py"), invoke).unwrap();
    let calls = |src: &str| {
        fs::write(&file, src).unwrap();
        let c = CodeFacts::open_with_lsp(d.path(), &db, LspMode::Off).unwrap();
        let page = impact(&c, "Port.ping");
        assert_eq!(page["status"], "ok", "{src}");
        page["affected"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["witness"]["call_position"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(calls(valid), ["2:33"]);
    let qualified = valid
        .replace(
            "from dataclasses import dataclass\n@dataclass",
            "import dataclasses\n@dataclasses.dataclass",
        )
        .replace(
            "width: int = 1",
            "width: dict = dataclasses.field(default_factory=dict, init=False, repr=False)",
        );
    assert_eq!(calls(&qualified), ["2:33"]);
    assert_eq!(
        calls(&format!(
            "{qualified}@dataclasses.dataclass(eq=False)\nclass OtherPort:\n    key: str\n"
        )),
        ["2:33"]
    );
    for src in [
        qualified.replace("import dataclasses", "from custom import dataclasses"),
        qualified.replace("import dataclasses", "import dataclasses as dc"),
        qualified.replace("import dataclasses", "import custom as dataclasses"),
        qualified.replace(
            "import dataclasses",
            "import dataclasses\nimport dataclasses",
        ),
        qualified.replace("@dataclasses", "dataclasses = swap\n@dataclasses"),
        qualified.replace("@dataclasses", "dataclasses.dataclass = swap\n@dataclasses"),
        qualified.replace(
            "@dataclasses",
            "d = dataclasses\nd.field = swap\n@dataclasses",
        ),
        qualified.replace(
            "@dataclasses",
            "setattr(dataclasses, 'field', swap)\n@dataclasses",
        ),
        qualified.replace("@dataclasses", "from other import *\n@dataclasses"),
        qualified.replace(
            "@dataclasses.dataclass",
            "@dataclasses.dataclass(slots=True)",
        ),
        qualified.replace("default_factory=dict", "default_factory=swap()"),
        qualified.replace("default_factory=dict", "metadata=foo"),
        qualified.replace("width: dict", "ping: dict"),
        qualified.replace("def ping", "__annotations__['ping'] = object\n    def ping"),
        qualified.replace(
            "def ping",
            "@property\n    def size(self): self.ping = other\n    def ping",
        ),
        format!("{qualified}class Sub(Port): pass\n"),
        format!("{qualified}Port.ping = other\n"),
    ] {
        assert!(calls(&src).is_empty(), "{src}");
    }
    assert_eq!(calls(&qualified), ["2:33"]);
    for src in [
        valid.replace("from dataclasses", "from custom"),
        valid.replace("@dataclass", "@dataclass()"),
        valid.replace("@dataclass", "@dataclass(slots=True)"),
        valid.replace("@dataclass", "@dataclass\n@swap"),
        valid.replace("@dataclass", "@swap\n@dataclass"),
        valid.replace("@dataclass", "dataclass=swap\n@dataclass"),
        valid.replace("@dataclass", "from other import dataclass\n@dataclass"),
        valid.replace("@dataclass", "from other import *\n@dataclass"),
        valid.replace("class Port:", "class Port(Base):"),
        valid.replace("width: int = 1", "ping: int"),
        valid.replace("width: int = 1", "__annotations__ = {'ping': int}"),
        valid.replace("def ping", "@decorator\n    def ping"),
        format!("{valid}    def __post_init__(self): self.ping = other\n"),
        format!("{valid}    def __getattribute__(self, name): return other\n"),
        format!("{valid}    def rewrite(self):\n        p = self\n        p.ping = other\n"),
        format!("{valid}Port.ping = other\n"),
        format!("{valid}class Sub(Port): pass\n"),
        format!("{valid}Port = Another\n"),
    ] {
        assert!(calls(&src).is_empty(), "{src}");
    }
    assert_eq!(calls(valid), ["2:33"]);
    for name in ["dataclasses.py", "src/dataclasses/__init__.py"] {
        let shadow = d.path().join(name);
        fs::create_dir_all(shadow.parent().unwrap()).unwrap();
        fs::write(&shadow, "def dataclass(cls): return object\n").unwrap();
        assert!(calls(valid).is_empty());
        fs::remove_file(shadow).unwrap();
        assert_eq!(calls(valid), ["2:33"]);
    }
}
