use std::{collections::HashMap, fs};

use codefacts::{
    graph::store::GraphStore,
    lsp::LspMode,
    service::{CodeFacts, ExpandSection},
    types::{CodeEdge, EdgeKind},
};
use tempfile::tempdir;

fn positions(edges: Vec<CodeEdge>) -> Vec<String> {
    edges
        .into_iter()
        .map(|e| e.metadata.unwrap()["call_position"].clone())
        .collect()
}

#[test]
fn each_token_survives_upsert_replacement_and_individual_deletion() {
    let store = GraphStore::new(":memory:").unwrap();
    let call = |position: &str| CodeEdge {
        source: "caller".into(),
        target: "callee".into(),
        file_path: "lib.py".into(),
        line: 7,
        kind: EdgeKind::Calls,
        target_name: Some("go".into()),
        metadata: Some(HashMap::from([("call_position".into(), position.into())])),
    };
    let first = call("7:9");
    let second = call("7:19");
    let third = call("8:2"); // multiline receiver starting on line 7
    let read = || positions(store.get_in_edges("callee", None).unwrap());
    store
        .upsert_edges(&[second.clone(), first.clone(), third.clone()])
        .unwrap();
    store.upsert_edge(&first).unwrap();
    assert_eq!(read(), ["7:9", "7:19", "8:2"]);
    store.replace_edge_occurrences(&[second], &[]).unwrap();
    assert_eq!(read(), ["7:9", "8:2"]);
    store.delete_edge(&third).unwrap();
    assert_eq!(read(), ["7:9"]);
    let mut unpositioned = first;
    unpositioned.metadata = None;
    store.upsert_edge(&unpositioned).unwrap();
    store.upsert_edge(&unpositioned).unwrap();
    assert_eq!(store.get_edge_count().unwrap(), 2);
    store.delete_edge(&unpositioned).unwrap();
    assert_eq!(read(), ["7:9"]);
}

#[test]
fn same_line_candidates_page_and_rebind_without_losing_or_duplicating_sites() {
    let dir = tempdir().unwrap();
    let state = tempdir().unwrap();
    let db = state.path().join("facts.sqlite");
    fs::write(
        dir.path().join("lib.py"),
        "class A:\n    def hit(self): pass\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("app.py"),
        "def caller(x, y):\n    x.hit(), y.hit()\n",
    )
    .unwrap();
    let facts = CodeFacts::open_with_lsp(dir.path(), &db, LspMode::Off).unwrap();
    let page = |cursor| {
        facts
            .expand_page(
                "A.hit",
                None,
                ExpandSection::Callers,
                cursor,
                Some(1),
                false,
            )
            .unwrap()
    };
    let first = page(None);
    assert_eq!(first["status"], "ok");
    assert_eq!(first["callers"].as_array().unwrap().len(), 1);
    let cursor = first["next"]["callers"]
        .as_str()
        .expect("second call on the same line");
    let last = page(Some(cursor));
    assert_eq!(last["callers"].as_array().unwrap().len(), 1);
    assert!(last["next"]["callers"].is_null());
    let store = GraphStore::new(db.to_str().unwrap()).unwrap();
    let verify = |id: &str| {
        let edges = store.get_in_edges(id, Some("calls")).unwrap();
        assert!(edges
            .iter()
            .all(|e| e.metadata.as_ref().unwrap()["confidence"] == "heuristic"));
        assert_eq!(positions(edges), ["2:6", "2:15"]);
    };
    let target = first["definition"]["id"].as_str().unwrap();
    verify(target);
    let other = dir.path().join("other.py");
    fs::write(&other, "class B:\n    def hit(self): pass\n").unwrap();
    assert_eq!(page(Some(cursor))["status"], "stale_cursor");
    verify(target);
    verify("method:other.py:hit:2");
    fs::remove_file(other).unwrap();
    assert_eq!(page(None)["status"], "ok");
    verify(target);
    assert!(store
        .get_in_edges("method:other.py:hit:2", None)
        .unwrap()
        .is_empty());
}

#[test]
fn upgrading_the_line_only_key_requires_just_one_source_rebuild() {
    let dir = tempdir().unwrap();
    let state = tempdir().unwrap();
    let db = state.path().join("facts.sqlite");
    fs::write(
        dir.path().join("src.py"),
        "def hit(): pass\ndef caller(): hit(); hit()\n",
    )
    .unwrap();
    let open = || CodeFacts::open_with_lsp(dir.path(), &db, LspMode::Off).unwrap();
    open().expand("hit", None, None).unwrap();
    let conn = rusqlite::Connection::open(&db).unwrap();
    // Simulate a populated line-only index whose hashes are current.
    conn.execute_batch("DROP INDEX idx_edges_source_target_type_location;
        DELETE FROM edges WHERE id NOT IN (SELECT MIN(id) FROM edges GROUP BY source_id,target_id,type,file_path,line);
        ALTER TABLE edges DROP COLUMN call_position;
        CREATE UNIQUE INDEX idx_edges_source_target_type_location ON edges(source_id,target_id,type,file_path,line);
        CREATE TRIGGER interrupt_migration BEFORE UPDATE ON index_metadata
          WHEN OLD.key='full_reindex_required' BEGIN SELECT RAISE(ABORT,'interrupted'); END;").unwrap();

    // Neither the new column nor the revised key should survive a failed
    // migration that could not request a fresh source pass.
    assert!(GraphStore::new(db.to_str().unwrap())
        .unwrap_err()
        .to_string()
        .contains("interrupted"));
    assert!(conn.prepare("SELECT call_position FROM edges").is_err());
    let columns: u32 = conn
        .query_row(
            "SELECT count(*) FROM pragma_index_info('idx_edges_source_target_type_location')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(columns, 5);
    conn.execute_batch("DROP TRIGGER interrupt_migration")
        .unwrap();
    drop(conn);
    let store = GraphStore::new(db.to_str().unwrap()).unwrap();
    let generation = store.generation().unwrap();
    assert!(store.full_reindex_required().unwrap());
    let expanded = open().expand("hit", None, None).unwrap();
    assert_eq!(expanded["callers"].as_array().unwrap().len(), 2);
    assert_eq!(store.generation().unwrap(), generation + 1);
    open().expand("hit", None, None).unwrap();
    assert_eq!(store.generation().unwrap(), generation + 1);
    assert!(!store.full_reindex_required().unwrap());
}

#[test]
fn confirmed_callers_precede_guesses_without_breaking_pagination() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::write(root.path().join("lib.py"),"class Client:\n    def send(self): pass\n    def relay(self): self.send()\n\ndef first(other): other.send()\n").unwrap();
    let facts =
        CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
    let page = |cursor| {
        facts
            .expand_page(
                "Client.send",
                None,
                ExpandSection::Callers,
                cursor,
                Some(1),
                false,
            )
            .unwrap()
    };
    let first = page(None);
    assert_eq!(first["callers"][0]["evidence"]["confidence"], "static");
    let last = page(Some(first["next"]["callers"].as_str().unwrap()));
    assert_eq!(last["callers"][0]["evidence"]["confidence"], "heuristic");
    assert!(last["next"]["callers"].is_null());
}
