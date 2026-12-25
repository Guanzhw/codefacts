use codefacts::{
    lsp::LspMode,
    service::{CodeFacts, ExploreOptions},
};
use std::fs;
use tempfile::tempdir;

#[test]
fn qualified_method_in_a_question_reaches_source_and_rechecks_scope() {
    let dir = tempdir().unwrap();
    let state = tempdir().unwrap();
    let package = dir.path().join("pkg");
    fs::create_dir(&package).unwrap();
    let c = "package pkg\ntype Buffer struct{}\nfunc (b *Buffer) commit() { b.flush() }\nfunc (b *Buffer) flush() { println(483) }\n";
    let file = package.join("a.go");
    fs::write(&file, c).unwrap();
    fs::write(dir.path().join("other.go"), c.replace("483", "490")).unwrap();
    // Enough distinct match windows to saturate normal task retrieval.
    let padding = "// unrelated detail\n".repeat(39);
    let distractors = (0..132).map(|i|format!("func commitBuffer{i}() {{ /* Buffer commit hidden buffers complete commit disk command options */ }}\n{padding}")).collect::<String>();
    fs::write(
        package.join("decoy.go"),
        format!("package pkg\n{distractors}"),
    )
    .unwrap();
    let db = state.path().join("db");
    let facts = CodeFacts::open_with_lsp(dir.path(), &db, LspMode::Off).unwrap();
    let read = || {
        facts
            .explore(ExploreOptions {
                path_prefix: Some("pkg"),
                query: Some("How does Buffer.commit complete a disk command with hidden options?"),
                ..Default::default()
            })
            .unwrap()
    };
    let first = read();
    let marker = "Additional source for qualified names in the query (lexical)";
    assert_eq!(first.matches(marker).count(), 1);
    let unscoped = facts
        .explore(ExploreOptions {
            query: Some("How does Buffer.commit complete a disk command with hidden options?"),
            ..Default::default()
        })
        .unwrap();
    assert!(!unscoped.contains(marker), "two distinct declarations");
    for limit in [2000, 2750, 6000, 12_000, 32_000] {
        let scoped = |q| {
            facts
                .explore(ExploreOptions {
                    path_prefix: Some("pkg"),
                    query: Some(q),
                    max_bytes: Some(limit),
                    ..Default::default()
                })
                .unwrap()
        };
        let plain = scoped("How does Buffer commit complete a disk command with hidden options?");
        let exact = scoped("How does Buffer.commit complete a disk command with hidden options?");
        assert!(exact.len() <= limit);
        assert!(!exact.contains("490"));
        // The separator has no effect on ordinary tokenization. Keep every
        // card, body line and omission notice from the original selection.
        let (_, main) = plain.split_once("\n## ").unwrap();
        assert!(exact.ends_with(main), "{limit}");
        if exact.contains(marker) {
            assert!(exact.contains("pkg/a.go:3-3"));
        }
    }
    assert!(
        first.contains("3: func (b *Buffer) commit() { b.flush() }"),
        "{first}"
    );
    assert!(
        first.contains("4: func (b *Buffer) flush() { println(483) }"),
        "{first}"
    );
    assert!(!first.contains("other.go"));
    assert!(!first.contains("490"));
    assert!(first.len() <= 24_000);
    fs::write(&file, c.replace("483", "772")).unwrap();
    let after = read();
    assert!(after.contains(marker));
    assert!(after.contains("println(772)"));
    assert!(!after.contains("println(483)"));
    fs::rename(&file, package.join("moved.go")).unwrap();
    let moved = read();
    assert!(moved.contains("pkg/moved.go:3-3"));
    assert!(!moved.contains("pkg/a.go:"));
    fs::remove_file(package.join("moved.go")).unwrap();
    let gone = read();
    assert!(!gone.contains(marker));
    assert!(!gone.contains("func (b *Buffer) commit()"));
    assert!(!gone.contains("other.go"));
}

#[test]
fn adjacent_identifiers_require_a_unique_in_scope_method_and_fresh_source() {
    let dir = tempdir().unwrap();
    let state = tempdir().unwrap();
    let pkg = dir.path().join("pkg");
    fs::create_dir(&pkg).unwrap();
    let body = "class PacketQueue {\n  drainData() { return this.dispatch(483) }\n  dispatch(x) { return x + 981 }\n}\n";
    let file = pkg.join("a.js");
    fs::write(&file, body).unwrap();
    fs::write(dir.path().join("other.js"), body.replace("483", "490")).unwrap();
    // Ensure the declaration competes with many richer lexical matches.
    let padding = "// unrelated detail\n".repeat(39);
    let decoys = (0..132).map(|i|format!("function drainDataQueue{i}() {{ /* PacketQueue drainData hidden buffers complete drain data disk command options */ }}\n{padding}")).collect::<String>();
    fs::write(pkg.join("decoy.js"), decoys).unwrap();
    let db = state.path().join("db");
    let facts = CodeFacts::open_with_lsp(dir.path(), &db, LspMode::Off).unwrap();
    let read = |q: &str, scope: Option<&str>, limit| {
        facts
            .explore(ExploreOptions {
                path_prefix: scope,
                query: Some(q),
                max_bytes: Some(limit),
                ..Default::default()
            })
            .unwrap()
    };
    let pair = "PacketQueue drainData complete a disk command with hidden options";
    let marker =
        "Additional source for adjacent type and method spellings (lexical, receiver unverified)";
    let scoped = || read(pair, Some("pkg"), 24_000);
    let a = scoped();
    assert_eq!(a.matches(marker).count(), 1);
    assert!(a.contains("pkg/a.js:2-2"));
    assert!(a.contains("2:   drainData() { return this.dispatch(483) }"));
    assert!(!a.contains("other.js") && !a.contains("490"));
    assert!(!a.contains("x + 981"), "a pair does not expand callees");
    assert!(!read(pair, None, 24_000).contains(marker));
    for size in [2_000, 4_000, 12_000, 24_000] {
        let bare = read(
            "PacketQueue, drainData complete a disk command with hidden options",
            Some("pkg"),
            size,
        );
        let extra = read(pair, Some("pkg"), size);
        assert!(!bare.contains(marker));
        assert!(extra.len() <= size);
        assert!(extra.ends_with(bare.split_once("\n## ").unwrap().1));
    }
    for q in [
        "PacketQueue draindata",
        "PacketQueue drainData Static.otherName",
        "packetQueue drainData",
    ] {
        assert!(!read(q, Some("pkg"), 24_000).contains(marker));
    }
    let same_file = body.replace(
        "  dispatch(x)",
        "  drainData() { return 600 }\n  dispatch(x)",
    );
    fs::write(&file, same_file).unwrap();
    assert!(
        !scoped().contains(marker),
        "two methods even within the same class"
    );
    fs::write(&file, body.replace("483", "774")).unwrap();
    let after = scoped();
    assert!(after.contains(marker) && after.contains("dispatch(774)"));
    fs::write(&file, body.replace("483", "519")).unwrap();
    let again = scoped();
    assert!(again.contains("dispatch(519)") && !again.contains("dispatch(774)"));
    let moved = pkg.join("moved.js");
    fs::rename(file, &moved).unwrap();
    let renamed = scoped();
    assert!(renamed.contains("pkg/moved.js:2-2") && !renamed.contains("pkg/a.js:"));
    fs::remove_file(moved).unwrap();
    let gone = scoped();
    assert!(!gone.contains(marker) && !gone.contains("drainData() {"));
}
