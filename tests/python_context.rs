//! Exercise the shipped CLI, including a reused state file and edits.
use serde_json::{json, Value};
use std::{fs, process::Command};
use tempfile::{tempdir, TempDir};

const TARGET:&str="class Base:\n    def ping(self): pass\nclass Child(Base):\n    def ping(self): return super().ping()\n";
struct Repo {
    root: TempDir,
    state: TempDir,
}
impl Repo {
    fn new(caller: &str) -> Self {
        let r = Self {
            root: tempdir().unwrap(),
            state: tempdir().unwrap(),
        };
        r.write("base.py", TARGET);
        r.write("app.py", caller);
        r
    }
    fn write(&self, path: &str, s: &str) {
        fs::write(self.root.path().join(path), s).unwrap();
    }
    fn read(&self, detail: &str, limit: usize) -> Value {
        let mut c = Command::new(env!("CARGO_BIN_EXE_codefacts"));
        c.args(["impact", "Base.ping", "--file", "base.py", "--state"])
            .arg(self.state.path().join("index.sqlite"))
            .arg("--root")
            .arg(self.root.path())
            .args([
                "--lsp",
                "off",
                "--format",
                "full",
                "--limit",
                &limit.to_string(),
            ]);
        if !detail.is_empty() {
            c.args(["--detail", detail]);
        }
        let o = c.output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let v: Value = serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!(v["status"], "ok", "{v}");
        v
    }
}
#[test]
fn extended_sites_preserve_default_prefix_limits_and_revalidate_edits() {
    let body = format!(
        "from base import Base\nclass Handler:\n    def run(self):\n{}",
        "        Base('hidden').ping()\n".repeat(10)
    );
    let repo = Repo::new(&body);
    let old = repo.read("", 20);
    assert!(old.get("receiver_context").is_none());
    let ctx = repo.read("context", 20);
    for key in ["affected", "tests", "traversal"] {
        assert_eq!(old[key], ctx[key]);
    }
    let sites = ctx["review"]["sites"].as_array().unwrap();
    assert_eq!(sites.len(), 11, "{ctx}");
    assert_eq!(&sites[..8], old["review"]["sites"].as_array().unwrap());
    assert_eq!(ctx["review"]["truncated"], false);
    assert!(sites
        .iter()
        .all(|s| s["evidence"]["confidence"] == "conditional"));
    assert_eq!(
        ctx["receiver_context"]["rows"].as_array().unwrap().len(),
        11
    );
    assert!(!ctx.to_string().contains("hidden"));
    let short = repo.read("context", 1);
    assert_eq!(short["review"]["sites"], json!([sites[0]]));
    assert_eq!(
        short["receiver_context"]["rows"].as_array().unwrap().len(),
        1
    );
    assert_eq!(short["review"]["truncated"], true);
    assert_eq!(old["review"], repo.read("facts", 20)["review"]);
    let p = repo.root.path().join("app.py");
    let ts = p.metadata().unwrap().modified().unwrap();
    repo.write("app.py", &body.replace("Base(", "Else("));
    fs::File::options()
        .write(true)
        .open(&p)
        .unwrap()
        .set_modified(ts)
        .unwrap();
    let after = repo.read("context", 20);
    assert!(
        !after["receiver_context"].to_string().contains("Base("),
        "{after}"
    );
}
#[test]
fn local_super_requires_ordinary_base_and_no_visible_replacement() {
    let repo = Repo::new("");
    let ok = repo.read("context", 20);
    assert_eq!(
        ok["receiver_context"]["rows"][0]["syntax"], "super().ping",
        "{ok}"
    );
    for src in [
        TARGET.replace("return super()", "Base.ping = other; return super()"),
        TARGET.replace("return super()", "super = other; return super()"),
        TARGET.replace("Child(Base)", "Child(Base, More)"),
        TARGET.replace("class Child", "@decorate\nclass Child"),
    ] {
        repo.write("base.py", &src);
        let answer = repo.read("context", 20);
        assert!(
            !answer["review"].to_string().contains("super() in"),
            "{src}: {answer}"
        );
    }
}
#[test]
fn top_level_construction_rejects_shadowing_and_mocked_targets() {
    let repo = Repo::new("");
    let make = |body: &str| {
        repo.write(
            "app.py",
            &format!("from base import Base as Port\ndef test_x():\n    c = Port()\n    {body}\n"),
        );
        repo.read("context", 20)
    };
    let good = make("c.ping()");
    assert!(good["review"].to_string().contains("c = Port"), "{good}");
    for body in [
        "c = other\n    c.ping()",
        "Port = other\n    c.ping()",
        "with patch.object(c, 'ping'):\n        c.ping()",
        "monkeypatch.setattr(c, 'ping', other)\n    c.ping()",
        "def inner():\n        c.ping()",
    ] {
        let page = make(body);
        assert!(!page["review"].to_string().contains("c = Port"), "{page}");
    }
}
