use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    process::{Command, Output},
};
use tempfile::{tempdir, TempDir};

const SOURCE: &str = "x = 1\ny = 2\nif x == y:\n    pass\n# end\n";
const REPORT: &str = r#"{
  "meta": {"show_contexts": true},
  "files": {
    "a.py": {
      "executed_lines": [1, 2, 3], "missing_lines": [4],
      "contexts": {"1": ["", "solo", "x|run", "y|run", "x|setup", "x|run"], "2": [""]}
    },
    "b.py": {
      "executed_lines": [1], "missing_lines": [],
      "contexts": {"1": ["", "x|run", "x|setup", "y|run", "other"]}
    }
  }
}"#;

struct Fixture(TempDir);

impl Fixture {
    fn new() -> Self {
        let root = tempdir().unwrap();
        for (file, contents) in [
            ("a.py", SOURCE),
            ("b.py", "z = 1\n"),
            ("backend.py", "v = 1\n"),
            ("test_app.py", "def test_x(): pass\n"),
            ("report.json", REPORT),
        ] {
            fs::write(root.path().join(file), contents).unwrap();
        }
        Self(root)
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_codefacts"))
            .current_dir(self.0.path())
            .args(["coverage", "--root", ".", "--report", "report.json"])
            .args(args)
            .output()
            .unwrap()
    }

    fn seal(&self) -> String {
        let out = self.run(&["--seal"]);
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn query(&self, seal: &str, args: &[&str]) -> Value {
        let out = self.run(&[&["--expect", seal][..], args].concat());
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn rejects(&self, args: &[&str], reason: &str) {
        let out = self.run(args);
        assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(reason),
            "{out:?}"
        );
    }
}

#[test]
fn intersects_distinct_full_labels_before_filtering_and_limiting() {
    let f = Fixture::new();
    let seal = f.seal();
    let result = f.query(&seal, &["a.py:1", "b.py:1"]);
    assert_eq!(result["seal"], seal);
    assert_eq!(
        result["report_sha256"],
        format!("{:x}", Sha256::digest(REPORT))
    );
    let locations = result["locations"].as_array().unwrap();
    assert_eq!(locations.len(), 2);
    let a = locations.iter().find(|l| l["path"] == "a.py").unwrap();
    assert_eq!(a["line"], 1);
    assert_eq!(a["source_sha256"], format!("{:x}", Sha256::digest(SOURCE)));
    assert_eq!(a["distinct_contexts"], 4);
    assert_eq!(a["unlabelled"], true);
    assert_eq!(result["common"], 3);
    assert_eq!(result["truncated"], false);
    let labels = result["shown"].as_array().unwrap();
    assert_eq!(labels.len(), 3);
    for label in ["x|run", "y|run", "x|setup"] {
        assert!(labels.contains(&json!(label)));
    }

    let page = f.query(
        &seal,
        &["b.py:1", "a.py:1", "--filter", "|run", "--limit", "1"],
    );
    assert_eq!(page["common"], 3);
    assert_eq!(page["matched"], 2);
    assert_eq!(page["truncated"], true);
    assert!(page["shown"] == json!(["x|run"]) || page["shown"] == json!(["y|run"]));
    let empty = f.query(&seal, &["a.py:1", "b.py:1", "--filter", "solo"]);
    assert_eq!(empty["common"], 3);
    assert_eq!(empty["matched"], 0);
    assert_eq!(empty["shown"], json!([]));
    assert_eq!(empty["truncated"], false);
}

#[test]
fn unlabelled_execution_and_missed_lines_are_distinct() {
    let f = Fixture::new();
    let seal = f.seal();
    for (line, executed) in [("a.py:2", true), ("a.py:3", true), ("a.py:4", false)] {
        let result = f.query(&seal, &[line, "b.py:1"]);
        let a = result["locations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["path"] == "a.py")
            .unwrap();
        assert_eq!(a["executed"], executed);
        assert_eq!(a["unlabelled"], executed);
        assert_eq!(a["distinct_contexts"], 0);
        assert_eq!(result["common"], 0);
        assert_eq!(result["shown"], json!([]));
    }
}

#[test]
fn invalid_locations_fail_the_whole_query() {
    let f = Fixture::new();
    let seal = f.seal();
    for (line, reason) in [
        ("a.py:5", "not measured as executable"),
        ("a.py:6", "out of range"),
        ("backend.py:1", "absent from report"),
        ("absent.py:1", "no source"),
    ] {
        f.rejects(&["--expect", &seal, "b.py:1", line], reason);
    }
    f.rejects(&["a.py:1"], "--expect");
}

#[test]
fn rejects_invalid_reports_and_contradictory_line_evidence() {
    let f = Fixture::new();
    let report = f.0.path().join("report.json");
    fs::write(&report, "{").unwrap();
    f.rejects(&["--seal"], "invalid coverage.py JSON");
    fs::write(&report, REPORT.replace("true", "false")).unwrap();
    f.rejects(&["--seal"], "--show-contexts");
    fs::write(&report, REPORT.replace("[4]", "[1, 4]")).unwrap();
    f.rejects(&["--expect", &f.seal(), "a.py:1"], "inconsistent");
}

#[test]
fn seal_covers_report_and_unqueried_sources_including_additions_and_deletions() {
    let f = Fixture::new();
    let seal = f.seal();
    let stale = || f.rejects(&["--expect", &seal, "a.py:1"], "seal mismatch");
    for (file, before, after) in [
        ("a.py", "x = 1", "x = 2"),
        ("backend.py", "v = 1", "v = 2"),
        ("test_app.py", "test_x", "test_y"),
        ("report.json", "solo", "only"),
    ] {
        let path = f.0.path().join(file);
        let original = fs::read_to_string(&path).unwrap();
        fs::write(&path, original.replace(before, after)).unwrap();
        stale();
        fs::write(path, original).unwrap();
    }
    let added = f.0.path().join("added.py");
    fs::write(&added, "").unwrap();
    stale();
    fs::remove_file(added).unwrap();
    assert_eq!(f.seal(), seal);
    fs::remove_file(f.0.path().join("backend.py")).unwrap();
    stale();
}

#[cfg(unix)]
#[test]
fn source_symlink_cannot_reuse_a_valid_seal() {
    let f = Fixture::new();
    let seal = f.seal();
    std::os::unix::fs::symlink("a.py", f.0.path().join("alias.py")).unwrap();
    f.rejects(&["--expect", &seal, "a.py:1"], "symbolic link");
}

#[test]
fn continue_the_filtered_intersection_in_stable_order() {
    let f = Fixture::new();
    let seal = f.seal();
    let page = |offset: &str| {
        f.query(
            &seal,
            &[
                "a.py:1", "b.py:1", "--filter", "run", "--offset", offset, "--limit", "1",
            ],
        )
    };
    assert_eq!(page("0")["shown"], json!(["x|run"]));
    assert_eq!(page("0")["next_offset"], 1);
    assert_eq!(page("1")["shown"], json!(["y|run"]));
    assert!(page("1")["next_offset"].is_null());
}

#[test]
fn line_events_and_statement_coverage_are_distinct() {
    let f = Fixture::new();
    let report = REPORT
        .replace("[1, 2, 3]", "[3]")
        .replace("[4]", "[4], \"excluded_lines\":[2]");
    fs::write(f.0.path().join("report.json"), report).unwrap();
    let result = f.query(&f.seal(), &["a.py:1", "a.py:2"]);
    assert_eq!(result["locations"][0]["statement"], "line_event_only");
    assert_eq!(result["locations"][0]["distinct_contexts"], 4);
    assert_eq!(result["locations"][1]["statement"], "excluded");
    assert_eq!(result["locations"][1]["unlabelled"], true);
}

#[test]
fn disjoint_locations_show_whole_lists_only_on_default_page() {
    let f = Fixture::new();
    let p = f.0.path().join("report.json");
    let text = REPORT.replace(
        "\"x|run\", \"x|setup\", \"y|run\", \"other\"",
        "\"unrelated\"",
    );
    fs::write(&p, &text).unwrap();
    let seal = f.seal();
    let answer = f.query(&seal, &["a.py:1", "b.py:1"]);
    assert_eq!(answer["per_line"], "complete");
    assert_eq!(
        answer["locations"][0]["contexts"],
        json!(["solo", "x|run", "x|setup", "y|run"])
    );
    assert_eq!(answer["locations"][1]["contexts"], json!(["unrelated"]));
    assert_eq!(answer["common"], 0);
    assert_eq!(answer["shown"], json!([]));
    for args in [["--filter", "x"], ["--limit", "2"], ["--offset", "0"]] {
        let r = f.query(&seal, &["a.py:1", "b.py:1", args[0], args[1]]);
        assert!(r.get("per_line").is_none());
        assert!(r["locations"][0].get("contexts").is_none());
    }
    for replacement in [
        json!(vec!["x".repeat(6001)]),
        json!((0..25).map(|n| n.to_string()).collect::<Vec<_>>()),
    ] {
        fs::write(
            &p,
            text.replace("[\"\", \"unrelated\"]", &replacement.to_string()),
        )
        .unwrap();
        let too_big = f.query(&f.seal(), &["a.py:1", "b.py:1"]);
        assert!(too_big["per_line"].as_str().unwrap().starts_with("omitted"));
        assert!(too_big["locations"][0].get("contexts").is_none());
    }
}

#[test]
fn observed_reads_are_bounded_and_do_not_extend_coverage() {
    let f = Fixture::new();
    let mut data: Value = serde_json::from_str(REPORT).unwrap();
    data["meta"]["codefacts_observer"] = serde_json::json!(1);
    data["files"]["a.py"]["contexts"]["1"] =
        serde_json::json!(["t.py|collect", "t.py|collect", "a|b|call", ""]);
    let item = serde_json::json!({"store":"t.py|collect","attribute":"flag","load":"other|call","path":"b.py","line":1});
    data["files"]["a.py"]["function_access"] = serde_json::json!({"1":[item]});
    let save = |data: &Value| {
        fs::write(f.0.path().join("report.json"), data.to_string()).unwrap();
        f.seal()
    };
    let v = f.query(&save(&data), &["a.py:1"]);
    let obs = &v["locations"][0]["observations"];
    assert_eq!(
        obs["phase_counts"],
        serde_json::json!({"collect":1,"call":1,"unlabelled":1})
    );
    assert_eq!(obs["function_access"][0], item);
    assert_eq!(v["shown"], serde_json::json!(["a|b|call", "t.py|collect"]));
    assert_eq!(obs["truncated"], false);
    data["files"]["a.py"]["function_access"]["1"] = serde_json::json!(vec![item; 25]);
    let v = f.query(&save(&data), &["a.py:1", "--filter", "none"]);
    assert_eq!(v["locations"][0]["observations"]["truncated"], true);
    assert_eq!(v["locations"][0]["observations"]["total"], 25);
    data["files"]["a.py"]["function_access"]["1"][0]["path"] = "../b.py".into();
    f.rejects(
        &["--expect", &save(&data), "a.py:1"],
        "outside sealed source",
    );
    data["files"]["a.py"]["function_access"]["1"][0]["store"] = "unrelated|call".into();
    f.rejects(&["--expect", &save(&data), "a.py:1"], "invalid store");
}
