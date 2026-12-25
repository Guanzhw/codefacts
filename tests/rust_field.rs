use codefacts::{
    lsp::LspMode,
    service::{CodeFacts, ImpactOptions},
};
use std::fs;
use tempfile::tempdir;

const PARENT: &str = "mod host;\nmod inbox;\n";
const HOST: &str = "use crate::inbox::{Queue, Item};
struct Worker { queue: Queue }
impl Worker {
    fn push(&self, i: Item) {}
    fn flush(&self) { self.push(self.queue.push()); }
}\n";
const QUEUE: &str = "pub(crate) struct Queue;
pub(super) struct Item;
impl Queue {
    pub(super) fn push(&self) -> Item { Item }
}\n";
fn connected(facts: &CodeFacts, dir: &str, target: &str, line: u8) -> bool {
    facts
        .path(
            "flush",
            &format!("method:{dir}{target}.rs:push:{line}"),
            None,
        )
        .unwrap()["status"]
        == "ok"
}

#[test]
fn same_name_nested_calls_across_siblings_require_two_distinct_targets() {
    for prefix in ["", "crates/worker/"] {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let path = format!("{prefix}src/");
        let dir = root.path().join(&path);
        fs::create_dir_all(&dir).unwrap();
        let db = state.path().join("db");
        let open = || CodeFacts::open_with_lsp(root.path(), &db, LspMode::Off).unwrap();
        let host = dir.join("host.rs");
        let target = dir.join("inbox.rs");
        let parent = dir.join("lib.rs");
        fs::write(&parent, PARENT).unwrap();
        fs::write(&host, HOST).unwrap();
        fs::write(&target, QUEUE).unwrap();
        fs::write(dir.join("other.rs"), QUEUE).unwrap();
        let facts = open();
        assert!(connected(&facts, &path, "host", 4));
        assert!(connected(&facts, &path, "inbox", 4));
        assert!(!connected(&facts, &path, "other", 4));
        let direct = || {
            facts
                .impact(ImpactOptions {
                    symbol: &format!("method:{path}inbox.rs:push:4"),
                    file_path: None,
                    max_depth: Some(1),
                    limit: Some(5),
                })
                .unwrap()["affected"]
                .clone()
        };
        let hits = direct();
        assert_eq!(hits.as_array().unwrap().len(), 1, "{hits}");
        assert_eq!(hits[0]["symbol"]["name"], "flush");
        assert_eq!(hits[0]["witness"]["receiver_binding"], "rust_sibling_field");
        assert_eq!(
            hits[0]["witness"]["call_position"],
            format!("5:{}", HOST.lines().nth(4).unwrap().rfind("push").unwrap())
        );
        fs::write(&parent, "mod host;").unwrap();
        assert!(direct().as_array().unwrap().is_empty());
        fs::write(&parent, PARENT).unwrap();
        assert_eq!(direct(), hits);
        drop(facts);
        let facts = open();
        for s in [
            "mod host;".to_string(),
            "mod inbox;".into(),
            "mod host; mod inbox; mod inbox;".into(),
            "mod host; mod inbox {}".into(),
            "mod host; #[macro_use] mod inbox;".into(),
            "use other::thread_local; mod host; mod inbox;".into(),
            "mod host; mod inbox; include!(\"generated.rs\");".into(),
            "mod host; #[path=\"other.rs\"] mod inbox;".into(),
            "#[cfg(feature=\"host\")] mod host; mod inbox;".into(),
            "mod host; #[cfg_attr(test, path=\"other.rs\")] mod inbox;".into(),
        ] {
            fs::write(&parent, &s).unwrap();
            assert!(!connected(&facts, &path, "inbox", 4), "{s}");
            fs::write(&parent, PARENT).unwrap();
            assert!(connected(&facts, &path, "inbox", 4));
        }
        fs::create_dir(dir.join("inbox")).unwrap();
        for other in [dir.join("main.rs"), dir.join("inbox/mod.rs")] {
            fs::write(&other, "// competing root").unwrap();
            assert!(!connected(&facts, &path, "inbox", 4));
            fs::remove_file(other).unwrap();
            assert!(connected(&facts, &path, "inbox", 4));
        }
        for s in [
            QUEUE.replace("pub(crate) struct Queue", "struct Queue"),
            QUEUE.replace("struct Queue;", "struct Queue<U>(U);"),
            QUEUE.replace("pub(super) fn", "fn"),
            QUEUE.replace("impl Queue", "#[cfg(test)] impl Queue"),
            QUEUE.replace("pub(super) fn", "#[cfg(test)] pub(super) fn"),
            QUEUE.replace("(&self)", "(&mut self)"),
            QUEUE.replace("(&self)", "(self)"),
            QUEUE.replace("-> Item", "-> Item where Self:Sized"),
            QUEUE.replace("impl Queue", "impl Trait for Queue"),
            QUEUE.replace("struct Queue;", "type Queue = Real;"),
            format!("{QUEUE}impl Queue {{ pub fn push(&self) {{}} }}"),
        ] {
            fs::write(&target, &s).unwrap();
            assert!(!connected(&facts, &path, "inbox", 4), "{s}");
            fs::write(&target, QUEUE).unwrap();
            assert!(connected(&facts, &path, "inbox", 4));
        }
        fs::remove_file(&target).unwrap();
        assert!(!connected(&facts, &path, "other", 4));
        fs::write(&target, QUEUE).unwrap();
        assert!(connected(&facts, &path, "inbox", 4));
        fs::write(
            &host,
            HOST.replace("{Queue, Item}", "Queue")
                .replace("i: Item", "i: crate::inbox::Item"),
        )
        .unwrap();
        assert!(connected(&facts, &path, "inbox", 4));
        for s in [
            HOST.replace("use crate", "#[cfg(test)] use crate"),
            HOST.replace("{Queue, Item}", "*"),
            HOST.replace("{Queue, Item}", "Other as Queue"),
            HOST.replace("{Queue, Item}", "{Queue, Other as Item}"),
            HOST.replace("struct Worker","use crate::other::Queue;struct Worker"),
            HOST.replace("struct Worker","#[cfg(test)] struct Worker"),
            HOST.replace("queue: Queue", "queue: &Queue"),
            HOST.replace("queue: Queue", "#[cfg(test)] queue: Queue"),
            HOST.replace("self.queue", "other.queue"),
            HOST.replace("struct Worker","thread_local!{static KEY:u8 = 1;} use other::thread_local;struct Worker"),
            HOST.replace("struct Worker","other!(); struct Worker"),
            HOST.replace("struct Worker","#![cfg(test)] struct Worker"),
            HOST.replace("fn flush", "#[cfg(test)] fn flush"),
            HOST.replace("fn flush(&self)", "fn flush(self:Box<Self>)"),
            HOST.replace("self.push(", "use crate::other::*;self.push("),
            format!("{HOST}trait Rival {{fn push(self)->Item;}}impl<T> Rival for T {{fn push(self)->Item {{Item}}}}"),
            format!("{HOST}trait Rival {{fn push(self)->Item{{Item}}}} impl Rival for Queue {{}}"),
            format!("{HOST}type Alias=Queue; impl Rival for Alias {{fn push(self)->Item {{ Item }} }}"),
        ] {
            fs::write(&host,&s).unwrap();
            assert!(!connected(&facts,&path,"inbox",4),"{s}");
        }
        fs::write(&host, HOST).unwrap();
        assert!(connected(&facts, &path, "inbox", 4));
        fs::write(&parent, "mod host;mod inbox;mod conflict;").unwrap();
        let collision = dir.join("conflict.rs");
        fs::write(
            &collision,
            "use crate::inbox::Queue; trait Rival { fn push(self) {} } impl Rival for Queue {}",
        )
        .unwrap();
        assert!(!connected(&facts, &path, "inbox", 4));
        fs::remove_file(&collision).unwrap();
        assert!(connected(&facts, &path, "inbox", 4));
        fs::remove_file(&parent).unwrap();
        assert!(!connected(&facts, &path, "inbox", 4));
    }
}
