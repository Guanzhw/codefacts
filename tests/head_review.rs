//! Exercise a real local Git checkout. No remote, index filters, hooks or
//! language providers are needed to review tracked and untracked source.
use codefacts::{lsp::LspMode, service::CodeFacts};
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::{tempdir, TempDir};

fn git(root: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .args([
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap()
}

fn open(root: &Path, state: &TempDir) -> CodeFacts {
    CodeFacts::open_with_lsp(root, state.path().join("idx"), LspMode::Off).unwrap()
}

// A supplied patch is independent of the installed Git version. For HEAD
// refuse a fallback to a Git that could fetch a missing blob implicitly.
fn head_supported(root: &Path) -> bool {
    Command::new("git")
        .arg("--no-lazy-fetch")
        .arg("version")
        .current_dir(root)
        .output()
        .is_ok_and(|o| o.status.success())
}

fn setup() -> (TempDir, TempDir, CodeFacts) {
    let d = tempdir().unwrap();
    let s = tempdir().unwrap();
    git(d.path(), &["init", "-q"]);
    fs::create_dir(d.path().join("src")).unwrap();
    fs::write(
        d.path().join("src/lib.py"),
        "def left():\n    return 1\n\ndef right():\n    return 2\n",
    )
    .unwrap();
    fs::write(d.path().join("src/old.py"), "def previous(): pass\n").unwrap();
    fs::write(
        d.path().join("test_demo.py"),
        "from src.lib import left\ndef test_use():\n    left()\n",
    )
    .unwrap();
    fs::write(d.path().join("src/__init__.py"), "").unwrap();
    git(d.path(), &["add", "."]);
    git(d.path(), &["commit", "-qm", "base"]);
    let api = open(d.path(), &s);
    (d, s, api)
}
fn diff(path: &Path) -> String {
    git(
        path,
        &[
            "-c",
            "core.quotePath=false",
            "diff",
            "--full-index",
            "--no-color",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "-U0",
            "HEAD",
            "--",
        ],
    )
}
#[test]
fn supplied_patch_reconstructs_both_blobs_and_never_moves_a_deletion() {
    let (d, _s, api) = setup();
    let file = d.path().join("src/lib.py");
    fs::write(
        &file,
        "def left():\n    return 8\n\ndef right():\n    return 2\n",
    )
    .unwrap();
    let patch = diff(d.path());
    let r = api.explore_patch(&patch, None, false).unwrap();
    assert!(
        r.contains("D src/lib.py:1-2") && r.contains("first=2") && !r.contains("right"),
        "{r}"
    );
    for bad in [
        patch.replace("return 1", "return 6"),
        patch.replace("return 8", "return 9"),
        patch.replace("src/lib.py", "../lib.py"),
        patch.replace("@@ -2 +2 @@", "@@ -1 +2 @@"),
        patch.repeat(2),
    ] {
        assert!(api.explore_patch(&bad, None, false).is_err(), "{bad}")
    }
    fs::write(&file, "def right():\n    return 2\n").unwrap();
    assert!(api.explore_patch(&patch, None, false).is_err());
    let r = api.explore_patch(&diff(d.path()), None, true).unwrap();
    assert!(
        r.contains("ranges=0") && !r.contains("D src/lib") && r.contains("LSP no checks"),
        "{r}"
    );
}
#[test]
fn spaces_unicode_unterminated_lines_context_and_deleted_path() {
    let (d, _s, api) = setup();
    let f = d.path().join("src/café file.py");
    fs::write(&f, "def place():\n    return 2").unwrap();
    git(d.path(), &["add", "."]);
    git(d.path(), &["commit", "-qm", "no newline"]);
    fs::write(&f, "def place():\n    return 4").unwrap();
    fs::remove_file(d.path().join("src/old.py")).unwrap();
    let patch = git(
        d.path(),
        &["-c", "core.quotePath=false", "diff", "--full-index", "HEAD"],
    );
    let r = api.explore_patch(&patch, Some(2000), false).unwrap();
    assert!(
        r.contains("D src/café file.py:1-2") && r.contains("deleted src/old.py") && r.len() <= 2000,
        "{r}"
    );
}
#[test]
fn rejects_unverified_modes_binary_oversize_and_malformed_input() {
    let (_d, _s, api) = setup();
    for patch in [
        "",
        "diff --git a/f b/f\nold mode 100644\nnew mode 100755\n",
        "Binary files a/f and b/f differ\n",
        "diff --cc build.py\n",
        &"x".repeat(1_048_577),
    ] {
        assert!(api.explore_patch(patch, None, false).is_err());
    }
}
#[test]
fn head_reviews_current_files_after_staging_and_timestamp_restore() {
    let (d, _s, api) = setup();
    if !head_supported(d.path()) {
        return;
    }
    let file = d.path().join("src/lib.py");
    let t = fs::metadata(&file).unwrap().modified().unwrap();
    let clean = api.explore_head(None, None, false).unwrap();
    assert!(clean.contains("verified=0"), "{clean}");
    fs::write(
        &file,
        "def left():\n    return 1\n\ndef right():\n    return 3\n",
    )
    .unwrap();
    git(d.path(), &["add", "src/lib.py"]);
    fs::write(
        &file,
        "def left():\n    return 4\n\ndef right():\n    return 2\n",
    )
    .unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(t)
        .unwrap();
    fs::write(d.path().join("src/new.py"), "def brand_new(): pass\n").unwrap();
    fs::write(d.path().join("new.py"), "def excluded(): pass\n").unwrap();
    fs::remove_file(d.path().join("src/old.py")).unwrap();
    let out = api.explore_head(Some("src"), None, false).unwrap();
    assert!(
        out.contains("skipped=1")
            && out.contains("D src/lib.py:1-2")
            && out.contains("brand_new")
            && !out.contains("excluded")
            && !out.contains("right"),
        "{out}"
    );
    assert!(out.contains(git(d.path(), &["rev-parse", "HEAD"]).trim()));
    let command = Command::new(env!("CARGO_BIN_EXE_codefacts"))
        .args([
            "impact",
            "--head",
            "--path-prefix",
            "src",
            "--format",
            "full",
            "--root",
        ])
        .arg(d.path())
        .arg("--state")
        .arg(_s.path().join("other"))
        .args(["--lsp", "off"])
        .output()
        .unwrap();
    assert!(
        command.status.success(),
        "{}",
        String::from_utf8_lossy(&command.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&command.stdout).unwrap();
    assert_eq!(v["changed_files"].as_array().unwrap().len(), 2, "{v}");
    assert_eq!(v["test_files"][0]["file_path"], "test_demo.py", "{v}");
}
#[test]
fn worktrees_do_not_share_changed_sources_and_subdirectories_are_rejected() {
    let (d, _s, api) = setup();
    if !head_supported(d.path()) {
        return;
    }
    let alt = tempdir().unwrap();
    let root = alt.path().join("worktree");
    git(
        d.path(),
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            root.to_str().unwrap(),
            "HEAD",
        ],
    );
    fs::write(root.join("src/lib.py"), "def different(): pass\n").unwrap();
    let state = tempdir().unwrap();
    let linked = open(&root, &state);
    assert!(linked
        .explore_head(None, None, false)
        .unwrap()
        .contains("different"));
    assert!(api
        .explore_head(None, None, false)
        .unwrap()
        .contains("verified=0"));
    let sub = tempdir().unwrap();
    assert!(open(&root.join("src"), &sub)
        .explore_head(None, None, false)
        .is_err());
}
