use codefacts::{
    lsp::LspMode,
    service::{CodeFacts, ImpactOptions},
};
use std::fs;
use tempfile::tempdir;

fn callers(cf: &CodeFacts, name: &str) -> Vec<(String, String, String)> {
    let r = cf
        .impact(ImpactOptions {
            symbol: name,
            file_path: None,
            max_depth: Some(1),
            limit: Some(50),
        })
        .unwrap();
    if r["status"] == "ambiguous" {
        let m = r["matches"].as_array().unwrap();
        assert_eq!(m.len(), 2);
        return m
            .iter()
            .flat_map(|x| callers(cf, x["id"].as_str().unwrap()))
            .collect();
    }
    r["affected"]
        .as_array()
        .unwrap_or_else(|| panic!("missing affected for {name} {r}"))
        .iter()
        .filter(|e| e["witness"]["kind"] == "calls")
        .map(|e| {
            (
                e["symbol"]["name"].as_str().unwrap().into(),
                e["witness"]["receiver_binding"].as_str().unwrap().into(),
                e["witness"]["call_position"].as_str().unwrap().into(),
            )
        })
        .collect()
}
#[test]
fn only_an_ordinary_childs_own_self_can_call_its_method() {
    let root = tempdir().unwrap();
    let db = tempdir().unwrap();
    let open =
        || CodeFacts::open_with_lsp(root.path(), db.path().join("db"), LspMode::Off).unwrap();
    let pkg = root.path().join("pkg");
    fs::create_dir(&pkg).unwrap();
    fs::write(pkg.join("__init__.py"), "").unwrap();
    let base = pkg.join("base.py");
    let child = pkg.join("item.py");
    let extra = pkg.join("other.py");
    let mix = "class Extension:\n    __slots__ = ()\n    def format(self: 'Extension'): return self.key\n";
    let src = "from .base import Extension as E\nclass Item(E):\n    def submit(self):\n        self.send()\n        self.format()\n    def send(self): pass\n    @property\n    def key(self): return 0\n\ndef outside(x: Item):\n    Item().send()\n    x.send()\n";
    fs::write(&base, mix).unwrap();
    fs::write(&child, src).unwrap();
    fs::write(&extra, "class Other:\n    def send(self): pass\n").unwrap();
    let f = open();
    let read = |cf: &CodeFacts| callers(cf, "Item.send");
    let expected = vec![(
        "submit".to_string(),
        "python_own_method".to_string(),
        "4:13".to_string(),
    )];
    assert_eq!(read(&f), expected);
    assert!(callers(&f, "Extension.format").is_empty());
    assert!(callers(&f, "Other.send").is_empty());
    for edit in [
        format!("{mix}    def send(self): pass\n"),
        format!("{mix}    def __init__(self): pass\n"),
        format!("{mix}    def __new__(cls): pass\n"),
        format!("{mix}    def __getattribute__(self,k): pass\n"),
        format!("{mix}    def assign(self): self.send = mock\n"),
        format!("{mix}    def assign(self): object.__setattr__(self,'send',f)\n"),
        format!("{mix}    def assign(self): a=self; a.send=f\n"),
        format!("{mix}    def assign(self): self.__dict__['send']=f\n"),
        format!("{mix}    @property\n    def cache(self): return 1\n"),
        format!("{mix}    send = 0\n"),
        format!("{mix}Extension.__getattr__=override\n"),
        format!("@wrapped\n{mix}"),
        mix.replace("Extension:", "Extension(Opaque):"),
        mix.replace("= ()", "= ('send',)"),
    ] {
        fs::write(&base, &edit).unwrap();
        assert!(read(&f).is_empty(), "{edit}");
    }
    fs::write(&base, mix).unwrap();
    assert_eq!(read(&f), expected);
    for edit in [
        src.replace("Item(E)", "Item(E, Other)"),
        src.replace("Item(E)", "Item(E, metaclass=Meta)"),
        src.replace("class Item", "@custom\nclass Item"),
        src.replace("class Item", "E = other\nclass Item"),
        src.replace("def send", "@wrapped\n    def send"),
        src.replace("def send", "def send(self): pass\n    def send"),
        src.replace("def submit(self)", "def submit(self: Other)"),
        src.replace("self.send()", "self=other;self.send()"),
        src.replace("self.send()", "alias=self;alias.send=mock;self.send()"),
        src.replace("self.send()", "self.__class__ = Other;self.send()"),
        src.replace("self.send()", "self.__dict__['send']=mock;self.send()"),
        src.replace("self.send()", "type(self).send=f;self.send()"),
        src.replace("self.send()", "setattr(self, 'send', fn);self.send()"),
        src.replace("self.send()", "other.send()"),
        src.replace("self.send()", "self.send = foo; self.send()"),
        src.replace("self.send()", "later(lambda: self.send())"),
        src.replace("return 0", "self.send = mock; return 0"),
        src.replace("@property", "@plugin"),
        src.replace(
            "def submit",
            "def __getattribute__(self,n): pass\n    def submit",
        ),
        format!("{src}class Sub(Item): pass\n"),
        format!("{src}Item.send = fn\n"),
    ] {
        fs::write(&child, &edit).unwrap();
        assert!(read(&f).is_empty(), "{edit}");
    }
    fs::write(&child, src).unwrap();
    assert_eq!(read(&f), expected);
    for patch in [
        "from .item import Item as I\nclass Decorated(I): pass\n",
        "from .item import Item as I\nI.send=f\n",
        "from .base import Extension as E\nE.__getattribute__=fake\n",
        "from .item import Item\nAlias=Item\nclass Sub(Alias): pass\n",
        "class Broken(: pass\n",
    ] {
        fs::write(&extra, patch).unwrap();
        assert!(read(&f).is_empty(), "{patch}");
    }
    fs::write(&extra, "").unwrap();
    assert_eq!(read(&f), expected);
    fs::write(&base, [255u8]).unwrap();
    assert!(read(&f).is_empty());
    drop(f);
    fs::write(&base, mix).unwrap();
    let f = open();
    assert_eq!(read(&f), expected);
    fs::remove_file(&base).unwrap();
    assert!(read(&f).is_empty());
    fs::write(&base, mix).unwrap();
    assert_eq!(read(&f), expected);
    let ambiguous = pkg.join("base/__init__.py");
    fs::create_dir(ambiguous.parent().unwrap()).unwrap();
    fs::write(&ambiguous, "").unwrap();
    assert!(read(&f).is_empty());
    fs::remove_file(&ambiguous).unwrap();
    assert_eq!(read(&f), expected);
}

#[test]
fn nested_and_qualified_visible_writes_must_block_child_dispatch() {
    let root = tempdir().unwrap();
    let db = tempdir().unwrap();
    let cf = CodeFacts::open_with_lsp(root.path(), db.path().join("db"), LspMode::Off).unwrap();
    let read = || callers(&cf, "Bag.send");
    let item = root.path().join("item.py");
    let patch = root.path().join("extra.py");
    let src = "class Helpers:\n    def help(self): pass\nclass Bag(Helpers):\n    def send(self): pass\n    def publish(self): self.send()\n";
    fs::write(&item, src).unwrap();
    fs::write(root.path().join("__init__.py"), "").unwrap();
    assert_eq!(read().len(), 1);
    let mut misses = Vec::new();
    for other in [
        "from .item import Bag as B\nclass Sub(B):\n    def send(self): pass\n",
        "from item import Bag\ndef make():\n    class Local(Bag):\n        def send(self): pass\n    return Local()\n",
        "def make():\n    from item import Bag as B\n    class Local(B):\n        def send(self): pass\n",
        "from item import Bag\nclass Sub((Bag)):\n    def send(self): pass\n",
        "import item\nitem.Bag.send = mocked\n",
        "import item as i\ni.Helpers.__getattribute__ = fake\n",
        "from .item import Bag as B\nB.send = fake\n",
        "from item import Bag as B\nAlias=(B)\nAlias.send = fake\n",
        "def patch():\n    from item import Bag as B\n    B.send = fake\n",
    ]{
        fs::write(&patch,other).unwrap();
        if !read().is_empty(){misses.push(other.to_owned())}
    }
    fs::remove_file(&patch).unwrap();
    assert_eq!(read().len(), 1);
    for edit in [
        format!("{src}    def __init__(self): alias=(self);alias.send=f\n"),
        format!("{src}    @property\n    def name(self): alias=(self); alias.send=f\n"),
        format!("{src}    def __init__(self): (self).send=f\n"),
        format!("{src}    def __init__(self): self.send=other\n"),
        format!("{src}    @property\n    def label(x): x.send=f\n"),
        format!("from hooks import property\n{src}    @property\n    def title(self): pass\n"),
        src.replace("def help(self): pass", "def help(self): (self).send=mock"),
        src.replace(
            "def help(self): pass",
            "def help(self): a,b=self,1;a.send=mock",
        ),
        src.replace("def help(self): pass", "def help(self): self.send=mock"),
    ] {
        fs::write(&item, &edit).unwrap();
        if !read().is_empty() {
            misses.push(edit)
        }
    }
    assert!(misses.is_empty(), "{misses:?}");
}

#[test]
fn root_package_and_same_file_bases_need_real_declarations() {
    let root = tempdir().unwrap();
    let db = tempdir().unwrap();
    let main = root.path().join("client.py");
    let src = "from .helpers import Tools\nclass Client(Tools):\n    def get(self): self.send()\n    def send(self): pass\n";
    let mix = "class Tools:\n    ready=False\n    def save(self): return 0\n";
    fs::write(&main, src).unwrap();
    fs::write(root.path().join("helpers.py"), mix).unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), db.path().join("db"), LspMode::Off).unwrap();
    let read = || callers(&f, "Client.send");
    assert!(read().is_empty());
    fs::write(root.path().join("__init__.py"), "").unwrap();
    assert_eq!(read().len(), 1);
    fs::write(&main, src.replace("from .helpers import Tools\n", mix)).unwrap();
    assert_eq!(read().len(), 1);
    fs::write(
        &main,
        format!("{}{mix}", src.replace("from .helpers import Tools\n", "")),
    )
    .unwrap();
    assert!(read().is_empty());
}

#[test]
fn typing_generic_requires_canonical_unshadowed_names() {
    let root = tempdir().unwrap();
    let db = tempdir().unwrap();
    let file = root.path().join("items.py");
    let src = "import typing as t\nT = t.TypeVar('T')\nclass Bag(t.Generic[T]):\n    def add(self): self.notify()\n    def notify(self): pass\n    @property\n    def ready(self): return True\n";
    fs::write(&file, src).unwrap();
    let f = CodeFacts::open_with_lsp(root.path(), db.path().join("db"), LspMode::Off).unwrap();
    let read = || callers(&f, "Bag.notify");
    assert_eq!(
        read(),
        [("add".into(), "python_generic_self".into(), "4:24".into())]
    );
    for edit in [
        src.replace("typing as t", "custom as t"),
        src.replace("t.Generic[T]", "t.Generic[side()]"),
        src.replace("t.Generic[T]", "t.Generic[T], B"),
        src.replace("t.TypeVar('T')", "user('T')"),
        src.replace("class Bag", "t = other\nclass Bag"),
        src.replace("class Bag", "t.Generic = other\nclass Bag"),
        src.replace("class Bag", "T=other\nclass Bag"),
        src.replace("class Bag", "from custom import *\nclass Bag"),
        src.replace("return True", "setattr(self, 'notify', f)"),
        format!("{src}class Branch(Bag[int]): pass\n"),
    ] {
        fs::write(&file, &edit).unwrap();
        assert!(read().is_empty(), "{edit}");
    }
    fs::write(&file, src).unwrap();
    assert_eq!(read().len(), 1);
    let shadow = root.path().join("typing.py");
    fs::write(&shadow, "").unwrap();
    assert!(read().is_empty());
    fs::remove_file(&shadow).unwrap();
    assert_eq!(read().len(), 1);
}
