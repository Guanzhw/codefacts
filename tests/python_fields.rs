use codefacts::{
    lsp::LspMode,
    service::{CodeFacts, ImpactOptions},
};
use std::fs;
use tempfile::tempdir;

fn callers(f: &CodeFacts, name: &str) -> Vec<(String, String)> {
    let page = f
        .impact(ImpactOptions {
            symbol: name,
            file_path: None,
            max_depth: Some(1),
            limit: Some(50),
        })
        .unwrap();
    let mut rows = page["affected"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["symbol"]["name"].as_str().unwrap().to_owned(),
                r["witness"]["receiver_binding"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            )
        })
        .collect::<Vec<_>>();
    rows.sort();
    rows
}
const LIB: &str =
    "class State:\n    def reset(self): pass\nclass Alternate:\n    def reset(self): pass\n";
const CLIENT:&str="from lib import State as S\nclass Client:\n    def __init__(self):\n        self.state = S()\n    def start(self):\n        return self.state.reset()\n";

#[test]
fn field_is_bound_only_to_a_unique_unmodified_constructor() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("facts.db");
    fs::write(dir.path().join("lib.py"), LIB).unwrap();
    let file = dir.path().join("client.py");
    fs::write(&file, CLIENT).unwrap();
    let f = CodeFacts::open_with_lsp(dir.path(), &db, LspMode::Off).unwrap();
    assert_eq!(
        callers(&f, "State.reset"),
        [("start".into(), "python_field".into())]
    );
    assert!(callers(&f, "Alternate.reset").is_empty());
    for hazard in [
        "    def replace(self): self.state = x",
        "    def replace(self): self.state.reset = fn",
        "    def replace(self): del self.state",
        "    def replace(self): self.state.__class__ = Alt",
        "    def replace(self): self.__dict__['state'] = alt",
        "    def replace(self): setattr(self, 'state', alt)",
        "    def replace(self):\n        alias = self.state\n        alias.reset = fn",
        "    @property\n    def state(self): return x",
        "    def __setattr__(self, k, v): pass",
        "    def __init__(self): pass",
        "S = unknown",
    ] {
        fs::write(&file, format!("{CLIENT}{hazard}\n")).unwrap();
        assert!(callers(&f, "State.reset").is_empty(), "{hazard}");
    }
    for changed in [
        CLIENT.replace("self.state = S()", "if ok: self.state = S()"),
        CLIENT.replace("self.state = S()", "self.state: Other = S()"),
        CLIENT.replace("__init__(self)", "__init__(self, S)"),
        CLIENT.replace(
            "return self.state",
            "self = other\n        return self.state",
        ),
        CLIENT.replace("class Client:", "class Client(Base):"),
        CLIENT
            .replace(
                "self.state = S()",
                "self.state.reset()\n        self.state = S()",
            )
            .replace("return self.state.reset()", "pass"),
        CLIENT.replace(
            "return self.state.reset()",
            "return lambda self: self.state.reset()",
        ),
    ] {
        fs::write(&file, &changed).unwrap();
        assert!(callers(&f, "State.reset").is_empty(), "{changed}");
    }
    fs::write(&file, CLIENT).unwrap();
    assert_eq!(callers(&f, "State.reset").len(), 1);
}

#[test]
fn annotated_factory_requires_a_matching_unique_return_and_observes_remote_edits() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("facts.db");
    fs::write(dir.path().join("lib.py"), LIB).unwrap();
    let maker = dir.path().join("factory.py");
    let factory="from lib import State as Inner\ndef make() -> Inner:\n    result = Inner()\n    return result\n";
    fs::write(&maker, factory).unwrap();
    let client="from factory import make as build\nclass Client:\n    def __init__(self):\n        self.setup()\n    def setup(self):\n        self.state = build()\n    def start(self):\n        return self.state.reset()\n";
    fs::write(dir.path().join("use.py"), client).unwrap();
    let f = CodeFacts::open_with_lsp(dir.path(), &db, LspMode::Off).unwrap();
    assert_eq!(
        callers(&f, "State.reset"),
        [("start".into(), "python_field".into())]
    );
    for changed in [
        factory.replace("return result", "return other"),
        factory.replace("return result", "if ok: return other\n    return result"),
        factory.replace("return result", "result.reset = fn\n    return result"),
        factory.replace("def make()", "def make(Inner)"),
        factory.replace("= Inner()", "= Other()"),
        factory.replace("def make", "@decorate\ndef make"),
        factory.replace("def make", "async def make"),
        factory.replace("return result", "yield result\n    return result"),
        format!("{factory}make = other\n"),
    ] {
        fs::write(&maker, &changed).unwrap();
        assert!(callers(&f, "State.reset").is_empty(), "{changed}");
        fs::write(&maker, factory).unwrap();
        assert_eq!(callers(&f, "State.reset").len(), 1);
    }
    fs::write(&maker, factory.replace("State", "Alternate")).unwrap();
    assert!(callers(&f, "State.reset").is_empty());
    assert_eq!(callers(&f, "Alternate.reset").len(), 1);
    fs::remove_file(&maker).unwrap();
    assert!(callers(&f, "Alternate.reset").is_empty());
    fs::write(&maker, factory).unwrap();
    for hazard in [
        client.replace("def __init__", "async def __init__"),
        client.replace("self.setup()", "raise RuntimeError()\n        self.setup()"),
        client.replace("self.setup()", "self.setup()\n        yield self"),
        client.replace("self.setup()", "if disabled: return\n        self.setup()"),
        client.replace("def setup", "async def setup"),
        client.replace(
            "self.state = build()",
            "self.state = build()\n        yield self.state",
        ),
        client.replace("self.setup()", "self.setup = other\n        self.setup()"),
    ] {
        fs::write(dir.path().join("use.py"), &hazard).unwrap();
        assert!(callers(&f, "State.reset").is_empty(), "{hazard}");
    }
    fs::write(
        dir.path().join("use.py"),
        client.replace("self.setup()", "if condition: self.setup()"),
    )
    .unwrap();
    assert!(callers(&f, "State.reset").is_empty());
}

const HOLDER: &str = "from .factory import build\nclass Container:\n    def __init__(self): self.start()\n    def start(self): self.slot = build()\n";
const FACTORY: &str = "from .thing import State\ndef build() -> State:\n    return State()\n";
const PROJECTION: &str = "import app as api\nimport unittest\nclass Example(unittest.TestCase):\n    def setUp(self):\n        self.inner = api.Box().slot\n    def test_it(self):\n        self.inner.reset()\n";
const EXPORT: &str = "from .container import Container as Box\n";

#[test]
fn projected_field_has_a_checked_origin_without_graph_or_test_inference() {
    let dir = tempdir().unwrap();
    let db = tempdir().unwrap();
    let write = |path: &str, s: &str| fs::write(dir.path().join(path), s).unwrap();
    fs::create_dir_all(dir.path().join("app")).unwrap();
    fs::create_dir_all(dir.path().join("tests")).unwrap();
    write("app/__init__.py", EXPORT);
    write("app/container.py", HOLDER);
    write("app/factory.py", FACTORY);
    write("app/thing.py", LIB);
    write("tests/test_lib.py", PROJECTION);
    let open =
        || CodeFacts::open_with_lsp(dir.path(), db.path().join("state.db"), LspMode::Off).unwrap();
    let f = open();
    let query = |tool: &CodeFacts, name: &str| {
        let j = tool
            .impact(ImpactOptions {
                symbol: name,
                file_path: Some("app/thing.py"),
                limit: Some(20),
                max_depth: Some(1),
            })
            .unwrap();
        assert_eq!(j["status"], "ok", "{j}");
        assert_eq!(j["affected"], serde_json::json!([]), "{j}");
        assert_eq!(j["tests"], serde_json::json!([]), "{j}");
        j["review"]["sites"].as_array().cloned().unwrap_or_default()
    };
    let hits = || query(&f, "State.reset");
    let check = |rows: Vec<serde_json::Value>| {
        assert_eq!(rows.len(), 1, "{rows:?}");
        let hit = &rows[0];
        assert_eq!(hit["evidence"]["confidence"], "conditional");
        assert_eq!(hit["match_kind"], "python_receiver");
        assert_eq!(hit["test_associated"], true);
        assert_eq!(hit["call_position"], "7:19");
        assert_eq!(hit["receiver_line"], 5);
        assert_eq!(hit["caller"]["name"], "Example.test_it");
        let proof = hit["receiver_binding"].as_str().unwrap();
        for s in [
            "setUp",
            "api.Box().slot",
            "app/__init__.py",
            "app/container.py:4",
            "app/factory.py:2",
            "build",
        ] {
            assert!(proof.contains(s), "{proof}");
        }
    };
    check(hits());
    check(query(&open(), "State.reset"));
    assert!(query(&f, "Alternate.reset").is_empty());
    // A previously unseen, unreadable module could be an alternate import root.
    fs::write(dir.path().join("app.py"), [0xffu8, 0xff]).unwrap();
    assert!(hits().is_empty());
    fs::remove_file(dir.path().join("app.py")).unwrap();
    check(hits());
    for bad in [
        PROJECTION.replace("api.Box()", "api.Box(alt)"),
        PROJECTION.replace("api.Box()", "api.Local()"),
        PROJECTION.replace("api.Box()", "shadow.Box()"),
        PROJECTION.replace("setUp(self)", "setUp(self,api)"),
        PROJECTION.replace("    def setUp", "    @wrap\n    def setUp"),
        PROJECTION.replace("        self.inner =", "        if flag: self.inner ="),
        PROJECTION.replace(
            "        self.inner =",
            "        return\n        self.inner =",
        ),
        PROJECTION.replace(
            "self.inner.reset()",
            "self.inner = x\n        self.inner.reset()",
        ),
        PROJECTION.replace(
            "self.inner.reset()",
            "self.inner.reset = x\n        self.inner.reset()",
        ),
        PROJECTION.replace("api.Box().slot", "api.Box().other"),
        PROJECTION.replace(
            "self.inner = api.Box()",
            "api.Box = other\n        self.inner = api.Box()",
        ),
        PROJECTION.replace("api.Box().slot", "api.Box().slot.child"),
        PROJECTION.replace(
            "self.inner.reset()",
            "alias = self.inner\n        alias.reset = fake\n        self.inner.reset()",
        ),
        PROJECTION.replace(
            "self.inner = api.Box()",
            "api.Box.slot = other\n        self.inner = api.Box()",
        ),
        format!("{PROJECTION}api.Box = other\n"),
        format!("{PROJECTION}    def __getattr__(self,k): return unknown\n"),
        format!("{PROJECTION}    def mutate(self): del self.inner\n"),
        format!("{PROJECTION}    @property\n    def inner(self): return other\n"),
    ] {
        write("tests/test_lib.py", &bad);
        assert!(hits().is_empty(), "{bad}");
    }
    write("tests/test_lib.py", PROJECTION);
    check(hits());
    let file = dir.path().join("app/container.py");
    let time = file.metadata().unwrap().modified().unwrap();
    write("app/container.py", &HOLDER.replace(".slot =", ".lost ="));
    fs::File::options()
        .write(true)
        .open(file)
        .unwrap()
        .set_modified(time)
        .unwrap();
    assert!(hits().is_empty());
    for bad in [
        HOLDER.replace("self.start()", "if ok: self.start()"),
        HOLDER.replace("def start", "@custom\n    def start"),
        HOLDER.replace("def __init__", "async def __init__"),
        HOLDER.replace("self.start()", "yield self.start()"),
        HOLDER
            .replace("self.start()", "self.start()\n        yield 0")
            .replace(
                "def __init__(self): self.",
                "def __init__(self):\n        self.",
            ),
        HOLDER.replace(
            "def __init__(self): self.start()",
            "def __init__(self): raise ValueError; self.start()",
        ),
        HOLDER.replace(
            "def __init__(self): self.start()",
            "def __init__(other): self.start()",
        ),
        HOLDER.replace(
            "def __init__(self): self.start()",
            "def __init__(self): self.start = fake; self.start()",
        ),
        format!("{HOLDER}    def replace(self): self.slot = fake\n"),
        HOLDER.replace("build()", "other()"),
    ] {
        write("app/container.py", &bad);
        assert!(hits().is_empty(), "{bad}");
    }
    write("app/container.py", HOLDER);
    check(hits());
    write(
        "app/factory.py",
        &FACTORY.replace("return State()", "return other"),
    );
    assert!(hits().is_empty());
    write("app/factory.py", &FACTORY.replace("State", "Alternate"));
    assert!(hits().is_empty());
    assert_eq!(query(&f, "Alternate.reset").len(), 1);
    write("app/factory.py", FACTORY);
    check(hits());
    write("app/__init__.py", &EXPORT.replace("Box", "Alt"));
    assert!(hits().is_empty());
    write("app/__init__.py", EXPORT);
    check(hits());
    write("app/Box.py", "class State: pass\n");
    assert!(hits().is_empty());
    fs::remove_file(dir.path().join("app/Box.py")).unwrap();
    check(hits());
    write("app.py", "pass\n");
    assert!(hits().is_empty());
    fs::remove_file(dir.path().join("app.py")).unwrap();
    check(hits());
    fs::remove_file(dir.path().join("app/factory.py")).unwrap();
    assert!(query(&open(), "State.reset").is_empty());
}
