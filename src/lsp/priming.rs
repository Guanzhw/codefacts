//! Bound the didOpen traffic sent before a script call review. This is a
//! scheduling hint only. It can never establish an import or a call edge.
use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::{CallReview, CodeParser, Language, MAX_WORKSPACE_FILES, TYPESCRIPT_LANGUAGES};

const LARGE_SCRIPT_PROJECT: usize = 4 * MAX_WORKSPACE_FILES;

/// On large configured projects, opening incidental files can create more
/// projects in the server before the first definition check. Keep the target
/// (always included by workspace_documents), other possible declarations,
/// callers and any directory-import evidence used by the review.
pub(super) fn review_files<'a>(
    root: &Path,
    target: &str,
    language: Language,
    hashes: &'a HashMap<String, String>,
    review: Option<&'a CallReview<'_>>,
) -> Option<HashSet<&'a str>> {
    let review = review?;
    if review.edges.is_empty()
        || !TYPESCRIPT_LANGUAGES.contains(&language)
        || review.node_resolution.config.is_some()
        || hashes.len() <= LARGE_SCRIPT_PROJECT
    {
        return None;
    }
    // With no project config, open files can be the only way to connect
    // sources. A plain root config is a scheduling hint, not proof the
    // server accepted it or that an individual file is part of the project.
    if !["tsconfig.json", "jsconfig.json"].iter().any(|name| {
        root.join(name)
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
    }) {
        return None;
    }
    hashes
        .keys()
        .filter(|path| {
            CodeParser::detect_language(path).is_some_and(|l| TYPESCRIPT_LANGUAGES.contains(&l))
        })
        .nth(LARGE_SCRIPT_PROJECT)?;
    let mut paths: HashSet<_> = review
        .siblings
        .iter()
        .map(|n| n.file_path.as_str())
        .collect();
    for edge in review.edges {
        paths.insert(edge.file_path.as_str());
        if !edge
            .metadata
            .as_ref()
            .is_some_and(|m| m.contains_key("ts_hint"))
        {
            continue;
        }
        let Some((file, ..)) = crate::indexer::ts_receiver::typed::directory_hint(edge, target)
        else {
            continue;
        };
        if let Some((path, _)) = hashes.get_key_value(&file) {
            paths.insert(path.as_str());
        }
    }
    Some(paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{CodeEdge, EdgeKind};
    use std::fs;
    use tempfile::tempdir;

    fn call(file: &str) -> CodeEdge {
        CodeEdge {
            source: "caller".into(),
            target: "selected".into(),
            kind: EdgeKind::Calls,
            file_path: file.into(),
            line: 2,
            target_name: Some("render".into()),
            metadata: None,
        }
    }

    #[test]
    fn only_large_script_call_batches_with_a_regular_config_can_focus() {
        let directory = tempdir().unwrap();
        let root = directory.path();
        let mut hashes: HashMap<_, _> = (0..LARGE_SCRIPT_PROJECT)
            .map(|i| (format!("{i}.ts"), String::new()))
            .collect();
        hashes.insert("other.py".into(), String::new());
        let edges = [call("consumer.ts")];
        let mut review = CallReview::new(&edges, "render");
        let cfg = root.join("tsconfig.json");
        fs::write(&cfg, "{}").unwrap();
        let run = |lang, hashes: &HashMap<String, String>, review: Option<&CallReview<'_>>| {
            review_files(root, "1.ts", lang, hashes, review).is_some()
        };
        assert!(!run(Language::TypeScript, &hashes, Some(&review)));
        hashes.insert("consumer.ts".into(), String::new());
        assert!(!run(Language::TypeScript, &hashes, None));
        assert!(!run(
            Language::TypeScript,
            &hashes,
            Some(&CallReview::new(&[], "render"))
        ));
        assert!(!run(Language::Python, &hashes, Some(&review)));
        assert!(run(Language::TypeScript, &hashes, Some(&review)));
        fs::remove_file(&cfg).unwrap();
        assert!(!run(Language::TypeScript, &hashes, Some(&review)));
        fs::create_dir(&cfg).unwrap();
        assert!(!run(Language::JavaScript, &hashes, Some(&review)));
        let js = root.join("jsconfig.json");
        #[cfg(unix)]
        {
            fs::write(root.join("shared"), "{}").unwrap();
            std::os::unix::fs::symlink(root.join("shared"), &js).unwrap();
            assert!(!run(Language::TypeScript, &hashes, Some(&review)));
            fs::remove_file(&js).unwrap();
        }
        fs::write(&js, "{}").unwrap();
        assert!(run(Language::JavaScript, &hashes, Some(&review)));
        review.node_resolution.config = Some(serde_json::json!({"missing":"base"}));
        assert!(!run(Language::TypeScript, &hashes, Some(&review)));
    }

    #[test]
    fn focus_retains_directory_witness_and_never_skips_source_validation() {
        use super::super::tests::{node, snapshot_file};
        use super::super::{provider_for, workspace_documents, SESSION_TIMEOUT};
        use std::time::Instant;
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("tsconfig.json"), "{}").unwrap();
        fs::create_dir(root.join("lib")).unwrap();
        let mut hashes: HashMap<_, _> = (0..LARGE_SCRIPT_PROJECT)
            .map(|i| (format!("extra{i}.js"), String::new()))
            .collect();
        for f in [
            "target.ts",
            "caller.ts",
            "lib/index.ts",
            "changed.ts",
            "sibling.ts",
            "unrelated.ts",
        ] {
            snapshot_file(
                root,
                f,
                "export class Client { render() {} }\n",
                &mut hashes,
            );
        }
        fs::write(
            root.join("changed.ts"),
            "export class Server { render() {} }\n",
        )
        .unwrap();
        let mut e = call("caller.ts");
        e.metadata=Some(HashMap::from([
            ("ts_annotation".into(),r#"{"ty":{"module":"lib","name":"Provider","import":1},"parameter":2}"#.into()),
            ("ts_hint".into(),r#"{"origin":"Annotation","line":1,"binding":"Provider","field":["lib/index.ts",4]}"#.into()),
        ]));
        let edges = [
            e,
            call("changed.ts"),
            call("../escape.ts"),
            call("untracked.ts"),
        ];
        let mut def = node("render");
        def.file_path = "target.ts".into();
        def.language = Language::TypeScript;
        let mut sibling = def.clone();
        sibling.file_path = "sibling.ts".into();
        let siblings = [def.clone(), sibling];
        let mut review = CallReview::new(&edges, "render");
        review.siblings = &siblings;
        let focus =
            review_files(root, &def.file_path, def.language, &hashes, Some(&review)).unwrap();
        let (docs, scope) = workspace_documents(
            root,
            &def,
            provider_for(def.language).unwrap(),
            &hashes,
            &["unrelated.ts".into()],
            Some(&focus),
            Instant::now() + SESSION_TIMEOUT,
        )
        .unwrap();
        assert_eq!(
            docs.iter().map(|x| x.relative.as_str()).collect::<Vec<_>>(),
            ["target.ts", "caller.ts", "lib/index.ts", "sibling.ts"]
        );
        assert_eq!(scope.indexed_files, hashes.len());
        assert!(scope.partial);
        assert_eq!(
            (scope.loaded_files, scope.checked_files, scope.omitted_files),
            (4, 5, hashes.len() - 4)
        );
        assert!(scope.read_bytes > scope.loaded_bytes);
    }
}
