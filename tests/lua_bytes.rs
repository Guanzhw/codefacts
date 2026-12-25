use std::fs;

use codefacts::{lsp::LspMode, service::CodeFacts};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use tempfile::tempdir;

#[test]
fn lua_data_bytes_retain_raw_identity_but_are_not_source_excerpts() {
    let dir = tempdir().unwrap();
    let state = tempdir().unwrap();
    let db = state.path().join("index");
    let open = || CodeFacts::open_with_lsp(dir.path(), &db, LspMode::Off).unwrap();
    let lua = dir.path().join("input.lua");
    let data = b"function leaf() end\n-- data \xf9\nfunction fetch() return leaf('\xff') end\n";
    fs::write(&lua, data).unwrap();
    fs::write(
        dir.path().join("app.go"),
        "package main\nfunc target() {}\nfunc caller(){ target() }\n",
    )
    .unwrap();
    let f = open();
    let map = f.map().unwrap();
    assert_eq!(map["freshness"]["status"], "fresh", "{map}");
    assert_eq!(map["indexed_files"], 2);
    let go = f.expand("caller", None, None).unwrap();
    assert_eq!(go["callees"][0]["to"]["name"], "target");
    let first = f.expand("fetch", None, None).unwrap();
    assert_eq!(
        first["definition"]["evidence"]["source_hash"],
        hex::encode(Sha256::digest(data))
    );
    assert_eq!(first["definition"]["evidence"]["start_line"], 3);
    assert_eq!(first["callees"][0]["to"]["name"], "leaf");
    assert_eq!(first["source"]["status"], "unavailable");
    assert!(first["source"]["message"]
        .as_str()
        .unwrap()
        .contains("UTF-8"));
    assert!(!first.to_string().contains('\u{fffd}'));
    let dbread = Connection::open(&db).unwrap();
    let bad:i64=dbread.query_row("SELECT count(*) FROM nodes WHERE name='fetch' AND (signature LIKE '%�%' OR doc_comment IS NOT NULL)",[],|r|r.get(0)).unwrap();
    assert_eq!(bad, 0);
    let before = f.refresh().unwrap();
    assert_eq!(before.files_unchanged, 2);
    let modified = fs::metadata(&lua).unwrap().modified().unwrap();
    let mut updated = *data;
    updated[updated.iter().position(|b| *b == 255).unwrap()] = 254;
    fs::write(&lua, updated).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&lua)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let second = f.expand("fetch", None, None).unwrap();
    assert_eq!(second["freshness"]["files_indexed"], 1);
    assert_eq!(
        second["definition"]["evidence"]["source_hash"],
        hex::encode(Sha256::digest(updated))
    );
    assert!(second["freshness"]["generation"].as_i64().unwrap() > before.generation);
    assert_eq!(
        second["callees"][0]["evidence"]["source_hash"],
        second["definition"]["evidence"]["source_hash"]
    );
    drop(f);
    let f = open();
    assert_eq!(f.refresh().unwrap().files_unchanged, 2);
    assert_eq!(
        f.expand("fetch", None, None).unwrap()["callees"],
        second["callees"]
    );
    fs::rename(&lua, dir.path().join("other.lua")).unwrap();
    let renamed = f.expand("fetch", None, None).unwrap();
    assert_eq!(renamed["definition"]["evidence"]["file_path"], "other.lua");
    fs::remove_file(dir.path().join("other.lua")).unwrap();
    assert_eq!(f.map().unwrap()["indexed_files"], 1);
}

#[test]
fn unreadable_names_imports_binary_or_non_lua_still_block_freshness() {
    let dir = tempdir().unwrap();
    let state = tempdir().unwrap();
    let f = CodeFacts::open_with_lsp(dir.path(), state.path().join("index"), LspMode::Off).unwrap();
    let p = dir.path().join("broken.lua");
    for bytes in [
        b"function b\xffad() end".as_slice(),
        b"local x = require('abc\xfe')",
        b"require 'raw\xff'",
        b"function bad() return x('\xff')",
        b"local s = '\xff\0'",
        b"local s = '\0'",
        b"function x() return a['\xff'].b() end",
        b"local x = '\xff'\n\xfe",
        b"\x1bLua\x54\x00\xff",
    ] {
        fs::write(&p, bytes).unwrap();
        let info = f.refresh().unwrap();
        assert_eq!(info.status, "partial", "{bytes:?}");
        assert_eq!(info.files_failed, 1, "{bytes:?}");
        assert_eq!(f.refresh().unwrap().status, "partial");
    }
    fs::write(
        &p,
        b"require('store')\n--[[ \xff ]]\nfunction run() return [[\xfe]] end\n",
    )
    .unwrap();
    assert_eq!(f.refresh().unwrap().status, "fresh");
    fs::write(&p, b"require('\xff')").unwrap();
    assert_eq!(f.refresh().unwrap().status, "partial");
    fs::write(&p, b"function run() return 'ok' end\n").unwrap();
    let current = f.expand("run", None, None).unwrap();
    assert_eq!(current["freshness"]["status"], "fresh");
    assert!(current["source"]["text"].as_str().unwrap().contains("'ok'"));
    fs::write(dir.path().join("extra.py"), b"msg = '\xff'").unwrap();
    let info = f.refresh().unwrap();
    assert_eq!((info.status, info.files_unreadable), ("partial", 1));
}
