//! JS/TS call binding and incremental rebind regressions.
use super::*;
use crate::db::schema::initialize_database;

#[test]
fn js_identifier_calls_do_not_select_a_method_or_promote_a_remote_function() {
    for ext in ["ts", "tsx", "js", "mjs", "cjs", "jsx"] {
        let root = tempfile::tempdir().unwrap();
        let file = |stem| root.path().join(format!("{stem}.{ext}"));
        fs::write(
            file("client"),
            "function read(put, box) {\n put();\n box.put();\n}\n",
        )
        .unwrap();
        let store = GraphStore::from_connection(initialize_database(":memory:").unwrap());
        let pipeline = IndexingPipeline::new(&store);
        let options = IndexOptions {
            root_dir: root.path().to_path_buf(),
            incremental: true,
        };
        fs::write(file("store"), "class Store { put(){} }\n").unwrap();
        for other in ["", "function put() {}\n", ""] {
            fs::write(file("other"), other).unwrap();
            pipeline.index_directory(&options).unwrap();
            let edges = store.get_all_edges().unwrap();
            let at = |line| {
                edges
                    .iter()
                    .find(|e| e.kind == EdgeKind::Calls && e.line == line)
                    .unwrap()
            };
            assert_eq!(at(2).target, "unresolved:put", "{ext} {other}");
            assert!(edges.iter().any(|e| e.kind == EdgeKind::Calls
                && e.line == 3
                && e.target.starts_with("method:")
                && e.metadata.as_ref().unwrap()["confidence"] == "heuristic"));
        }
    }
}

#[test]
fn js_identifier_imports_cannot_bind_an_unrelated_free_function() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("helper.ts"), "export function put(){}\n").unwrap();
    let store = GraphStore::from_connection(initialize_database(":memory:").unwrap());
    let pipeline = IndexingPipeline::new(&store);
    let options = IndexOptions {
        root_dir: root.path().to_owned(),
        incremental: true,
    };
    for (import, valid) in [
        ("import {put} from 'unrelated'", false),
        ("import {put} from './helper'", true),
        ("import {send as put} from '@pkg/client'", false),
        ("import {put as write} from './helper'", true),
    ] {
        let name = if import.contains("as write") {
            "write"
        } else {
            "put"
        };
        fs::write(
            root.path().join("use.ts"),
            format!("{import};\nfunction run(){{ {name}(); }}\n"),
        )
        .unwrap();
        pipeline.index_directory(&options).unwrap();
        let edges = store.get_all_edges().unwrap();
        let edge = edges
            .iter()
            .find(|e| e.kind == EdgeKind::Calls && e.line == 2)
            .unwrap();
        if valid {
            assert_eq!(edge.target, "function:helper.ts:put:1", "{import}");
            assert_ne!(
                edge.metadata
                    .as_ref()
                    .and_then(|m| m.get("confidence"))
                    .map(String::as_str),
                Some("heuristic")
            );
        } else if import.contains("unrelated") {
            assert_eq!(edge.metadata.as_ref().unwrap()["confidence"], "heuristic");
            assert_eq!(
                edge.metadata.as_ref().unwrap()["resolution"],
                "unresolved_import"
            );
        } else {
            assert_eq!(edge.target, "unresolved:put", "{import}");
        }
    }
}

#[test]
fn js_identifier_collision_requires_a_visible_unmodified_local_declaration() {
    for ext in ["ts", "tsx", "js", "mjs", "cjs", "jsx"] {
        let root = tempfile::tempdir().unwrap();
        let store = GraphStore::from_connection(initialize_database(":memory:").unwrap());
        let pipeline = IndexingPipeline::new(&store);
        let options = IndexOptions {
            root_dir: root.path().to_path_buf(),
            incremental: true,
        };
        let path = root.path().join(format!("lib.{ext}"));
        for (body, ok) in [
            ("function run() { put() }", true),
            ("function run(put) { put() }", false),
            ("function run(put) { return () => put() }", false),
            ("function run({put}) { put() }", false),
            ("function run() { const put = replacement; put() }", false),
            ("function run() { put = replacement; put() }", false),
            ("function run() { eval('replace()'); put() }", false),
            ("const run = put => put()", false),
            ("function run() { put() }", true),
        ] {
            fs::write(
                &path,
                format!("class Store {{ put() {{}} }}\nfunction put() {{}}\n{body}\n"),
            )
            .unwrap();
            pipeline.index_directory(&options).unwrap();
            let edges = store.get_all_edges().unwrap();
            let call = edges
                .iter()
                .find(|e| {
                    e.kind == EdgeKind::Calls
                        && e.target_name.as_deref() == Some("put")
                        && e.line == 3
                })
                .unwrap();
            if ok {
                assert_eq!(call.target, format!("function:lib.{ext}:put:2"));
            } else {
                assert_eq!(call.target, "unresolved:put", "{ext} {body}");
            }
        }
    }
}

#[test]
fn js_identifier_and_member_remain_separate_during_rebind_without_columns() {
    for ext in ["jsx", "cjs", "ts"] {
        let root = tempfile::tempdir().unwrap();
        let store = GraphStore::from_connection(initialize_database(":memory:").unwrap());
        let pipeline = IndexingPipeline::new(&store);
        let options = IndexOptions {
            root_dir: root.path().to_path_buf(),
            incremental: true,
        };
        let other = root.path().join(format!("other.{ext}"));
        fs::write(
            root.path().join(format!("lib.{ext}")),
            format!(
                "function run(put, x) {{ {}put(); x.put() }}",
                " ".repeat(16400)
            ),
        )
        .unwrap();
        for line in [1, 2, 1] {
            fs::write(
                &other,
                format!("{}class Store {{ put() {{}} }}", "\n".repeat(line - 1)),
            )
            .unwrap();
            pipeline.index_directory(&options).unwrap();
            let calls: Vec<_> = store
                .get_all_edges()
                .unwrap()
                .into_iter()
                .filter(|e| e.kind == EdgeKind::Calls)
                .collect();
            assert_eq!(calls.len(), 2, "{ext} {line} {calls:?}");
            assert!(
                calls.iter().any(|e| e.target == "unresolved:put"),
                "{calls:?}"
            );
            assert!(
                calls
                    .iter()
                    .any(|e| e.target == format!("method:other.{ext}:put:{line}")
                        && e.metadata.as_ref().unwrap()["confidence"] == "heuristic"),
                "{calls:?}"
            );
        }
    }
}

#[test]
fn js_identifier_does_not_follow_a_parameter_to_a_function_after_class_removal() {
    let tmp = tempfile::tempdir().unwrap();
    let store = GraphStore::from_connection(initialize_database(":memory:").unwrap());
    let pipeline = IndexingPipeline::new(&store);
    let options = IndexOptions {
        root_dir: tmp.path().to_owned(),
        incremental: true,
    };
    let file = |name: &str| tmp.path().join(name);
    fs::write(file("other.js"), "function put() {}\n").unwrap();
    fs::write(file("class.js"), "class Other { put() {} }\n").unwrap();
    fs::write(file("consumer.js"),"function run(put) { return () => put() }\nconst run2 = put => put();\nfunction run3({put}) { put() }").unwrap();
    for step in 0..3 {
        if step == 1 {
            fs::remove_file(file("class.js")).unwrap();
        }
        if step == 2 {
            fs::write(file("class.js"), "class Other { put() {} }\n").unwrap();
        }
        pipeline.index_directory(&options).unwrap();
        let calls = store
            .get_all_edges()
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == EdgeKind::Calls && e.file_path == "consumer.js")
            .collect::<Vec<_>>();
        assert_eq!(calls.len(), 3);
        for e in calls {
            assert_eq!(e.target, "unresolved:put", "{step} {e:?}");
        }
    }
}

#[test]
fn callback_keeps_named_import_separate_from_parameter_with_the_same_name() {
    let tmp = tempfile::tempdir().unwrap();
    let store = GraphStore::from_connection(initialize_database(":memory:").unwrap());
    let pipeline = IndexingPipeline::new(&store);
    let options = IndexOptions {
        root_dir: tmp.path().to_owned(),
        incremental: true,
    };
    for ext in ["js", "ts"] {
        let path = |x: &str| tmp.path().join(format!("{x}.{ext}"));
        let lib = path("lib");
        fs::write(&lib, "export function put() {}\n").unwrap();
        fs::write(path("other"), "export function save() {}\n").unwrap();
        fs::write(path("consumer"),format!("import {{ put as save }} from './lib.{ext}';\nexport function run() {{ return () => save(); }}\nexport function shadow(save) {{ return () => save(); }}\n")).unwrap();
        for step in 0..3 {
            if step == 1 {
                fs::remove_file(&lib).unwrap();
            }
            if step == 2 {
                fs::write(&lib, "\nexport function put() {}\n").unwrap();
            }
            pipeline.index_directory(&options).unwrap();
            let calls = store
                .get_all_edges()
                .unwrap()
                .into_iter()
                .filter(|e| e.kind == EdgeKind::Calls && e.file_path == format!("consumer.{ext}"))
                .collect::<Vec<_>>();
            assert_eq!(calls.len(), 2);
            for call in calls {
                let metadata = call.metadata.as_ref().unwrap();
                assert_eq!(metadata["call_scope"], "script_callback");
                assert!(metadata.contains_key("call_position"));
                if call.line == 3 || step == 1 {
                    assert!(call.target.starts_with("unresolved:"), "{step} {call:?}");
                } else {
                    assert_eq!(
                        call.target,
                        format!("function:lib.{ext}:put:{}", if step == 0 { 1 } else { 2 }),
                        "{step} {call:?}"
                    );
                }
            }
        }
        for x in ["lib", "other", "consumer"] {
            fs::remove_file(path(x)).unwrap();
        }
    }
}

#[test]
fn js_identifier_forwarding_paths_only_produce_review_candidates() {
    let tmp = tempfile::tempdir().unwrap();
    let store = GraphStore::from_connection(initialize_database(":memory:").unwrap());
    let pipeline = IndexingPipeline::new(&store);
    let options = IndexOptions {
        root_dir: tmp.path().to_owned(),
        incremental: true,
    };
    let file = |name: &str| tmp.path().join(name);
    fs::write(
        file("lib.ts"),
        "export class Repo { static put(){} }\nexport const put = Repo.put\n",
    )
    .unwrap();
    fs::write(file("index.ts"), "export { put } from './lib'\n").unwrap();
    fs::write(
        file("use.ts"),
        "import {put} from './index'\nfunction run(){put()}\nfunction skip(put:any){put()}",
    )
    .unwrap();
    fs::write(file("io.js"),"module.exports = {flush: other};\nif (useFast) { module.exports.flush = function() {}; }\n").unwrap();
    fs::write(
        file("read.js"),
        "const {flush} = require('./io');\nfunction read(){flush()}\nfunction skip(flush){flush()}",
    )
    .unwrap();
    for replace in [false, true, false] {
        if replace {
            fs::write(
                file("lib.ts"),
                "export class Repo { static put(){} }\nexport const put = other\n",
            )
            .unwrap();
            fs::write(file("io.js"), "module.exports = {flush: other};\n").unwrap();
        } else {
            fs::write(
                file("lib.ts"),
                "export class Repo { static put(){} }\nexport const put = Repo.put\n",
            )
            .unwrap();
            fs::write(file("io.js"),"module.exports = {flush: other};\nif (useFast) { module.exports.flush = function() {}; }\n").unwrap();
        }
        pipeline.index_directory(&options).unwrap();
        let edges = store.get_all_edges().unwrap();
        for (path, name) in [("use.ts", "put"), ("read.js", "flush")] {
            for line in [2, 3] {
                let edge = edges
                    .iter()
                    .find(|e| {
                        e.file_path == path
                            && e.line == line
                            && e.kind == EdgeKind::Calls
                            && e.target_name.as_deref() == Some(name)
                    })
                    .unwrap();
                if line == 3 || replace {
                    assert_eq!(edge.target, format!("unresolved:{name}"), "{edge:?}");
                } else {
                    assert!(edge.target.starts_with("method:"), "{edge:?}");
                    assert_eq!(edge.metadata.as_ref().unwrap()["confidence"], "heuristic");
                    assert_eq!(
                        edge.metadata.as_ref().unwrap()["resolution"],
                        "unresolved_import"
                    );
                }
            }
        }
    }
}

#[test]
fn js_identifier_unresolved_member_and_bare_survive_a_missing_target() {
    for ext in ["ts", "jsx", "cjs"] {
        let tmp = tempfile::tempdir().unwrap();
        let store = GraphStore::from_connection(initialize_database(":memory:").unwrap());
        let pipeline = IndexingPipeline::new(&store);
        let options = IndexOptions {
            root_dir: tmp.path().to_owned(),
            incremental: true,
        };
        let file = |name: &str| tmp.path().join(format!("{name}.{ext}"));
        fs::write(
            file("app"),
            format!(
                "function read(put, x) {{ {}put();x.put(); }}",
                " ".repeat(16400)
            ),
        )
        .unwrap();
        for stage in 0..4 {
            if stage % 2 == 1 {
                fs::write(file("dep"), "class Store { put(){} }").unwrap();
            } else if stage != 0 {
                fs::remove_file(file("dep")).unwrap();
            }
            pipeline.index_directory(&options).unwrap();
            let calls = store
                .get_all_edges()
                .unwrap()
                .into_iter()
                .filter(|e| e.kind == EdgeKind::Calls)
                .collect::<Vec<_>>();
            assert_eq!(calls.len(), 2, "{ext} {stage} {calls:?}");
            assert!(
                calls.iter().any(|e| e.target == "unresolved:put"
                    && e.metadata
                        .as_ref()
                        .is_none_or(|m| !m.contains_key("call_form"))),
                "{calls:?}"
            );
            let member = calls
                .iter()
                .find(|e| {
                    e.metadata
                        .as_ref()
                        .is_some_and(|m| m.contains_key("call_form"))
                })
                .unwrap();
            assert_eq!(
                member.metadata.as_ref().unwrap()["script_unpositioned_member"],
                "true"
            );
            if stage % 2 == 1 {
                assert!(member.target.starts_with("method:"));
                assert_eq!(member.metadata.as_ref().unwrap()["confidence"], "heuristic");
            } else {
                assert_eq!(member.target, "unresolved:put");
            }
        }
    }
}

#[test]
fn owned_arrow_exclusions_keep_call_tokens_and_rebind_independent_homonyms() {
    let root = tempfile::tempdir().unwrap();
    let caller = root.path().join("client.ts");
    let peer = root.path().join("api.ts");
    fs::write(
        &caller,
        "const box={put: () => {}};\nfunction go(other){box.put(); other.put();}",
    )
    .unwrap();
    let store = GraphStore::from_connection(initialize_database(":memory:").unwrap());
    let pipeline = IndexingPipeline::new(&store);
    let options = IndexOptions {
        root_dir: root.path().to_path_buf(),
        incremental: true,
    };
    for (source, count) in [
        ("", 0),
        ("class S {put(){}}", 1),
        ("class S {put(){}}\nclass U {put(){}}", 2),
        ("", 0),
    ] {
        fs::write(&peer, source).unwrap();
        pipeline.index_directory(&options).unwrap();
        let calls = store
            .get_all_edges()
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == EdgeKind::Calls && e.target_name.as_deref() == Some("put"))
            .collect::<Vec<_>>();
        let at = |pos: &str| {
            calls
                .iter()
                .filter(|e| e.metadata.as_ref().unwrap()["call_position"] == pos)
                .collect::<Vec<_>>()
        };
        let local = at("2:23");
        assert_eq!(local.len(), 1, "{calls:?}");
        let metadata = local[0].metadata.as_ref().unwrap();
        assert_eq!(local[0].target, "unresolved:put");
        assert_eq!(metadata["resolution"], "local_arrow_property");
        assert_eq!(metadata["confidence"], "heuristic");
        assert_eq!(metadata["candidate_count"], "0");
        assert_eq!(
            at("2:36")
                .iter()
                .filter(|e| e.target.starts_with("method:"))
                .count(),
            count
        );
    }
}
