//! A narrowly scoped filesystem observation for empty TypeScript lookups.
//! This is not a reimplementation of the provider's module resolver.
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{ErrorKind, Read},
    path::Path,
};

const LIMIT: u64 = 65536;

#[derive(Deserialize)]
struct Config {
    extends: String,
}

fn component(s: &str) -> bool {
    s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && !s.ends_with('.')
}

fn package(s: &str) -> bool {
    if s.len() > 214 || s.ends_with(".json") {
        return false;
    }
    if let Some(scoped) = s.strip_prefix('@') {
        scoped
            .split_once('/')
            .is_some_and(|(a, b)| component(a) && component(b))
    } else {
        component(s)
    }
}

// Never follow an observed symlink, report a permissions error as a
// missing path, or scan ignored directories. A sibling .json can supply
// the requested config even when there is no package directory.
fn absent(root: &Path, name: &str) -> Option<()> {
    let mut p = root.join("node_modules");
    for segment in name.split('/') {
        match fs::symlink_metadata(&p) {
            Ok(meta) if meta.is_dir() => (),
            Err(e) if e.kind() == ErrorKind::NotFound => return Some(()),
            _ => return None,
        }
        p.push(segment);
    }
    for candidate in [
        p.with_file_name(format!("{}.json", p.file_name()?.to_str()?)),
        p,
    ] {
        match fs::symlink_metadata(&candidate) {
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            _ => return None,
        }
    }
    Some(())
}

pub(super) fn observed_gap(root: &Path) -> Option<Value> {
    let p = root.join("tsconfig.json");
    let metadata = fs::symlink_metadata(&p).ok()?;
    if !metadata.is_file() || metadata.len() > LIMIT {
        return None;
    }
    let mut raw = Vec::new();
    fs::File::open(&p)
        .ok()?
        .take(LIMIT + 1)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() > LIMIT as usize {
        return None;
    }
    let config: Config = serde_json::from_slice(&raw).ok()?;
    let name = config.extends;
    if !package(&name) {
        return None;
    }
    absent(root, &name)?;
    Some(json!({
        "source":{"file_path":"tsconfig.json","source_hash":hex::encode(Sha256::digest(&raw)),"pointer":"/extends"},
        "extends":name,
        "observation":"absent_in_root_node_modules",
        "note":"Check the root extends package. The project may use another config, a parent directory or another resolver. This observation alone does not establish a provider error."
    }))
}

impl super::SemanticSourceCache {
    pub(super) fn node_examples(
        &mut self,
        root: &Path,
        hashes: &std::collections::HashMap<String, String>,
        review: &crate::lsp::CallReview<'_>,
        deadline: std::time::Instant,
    ) -> Option<Value> {
        let d = &review.node_resolution;
        let mut examples = Vec::new();
        for (file, line, col) in &d.examples {
            let hash = hashes.get(file)?;
            self.current(root, file, hash, deadline).ok()?;
            let src = self.retained.as_ref()?.get(file)?;
            if src
                .as_bytes()
                .windows(2)
                .any(|x| x[0] == b'\r' && x[1] != b'\n')
            {
                return None;
            }
            super::other_definitions::offset(src, (*line, *col), review.name)?;
            examples.push(json!({"file_path":file,"start_line":line+1,"end_line":line+1,
                "start_column":col,"end_column":col+review.name.encode_utf16().count() as u32,"source_hash":hash}));
        }
        super::check_semantic_deadline(deadline).ok()?;
        Some(json!({
            "confidence":"conditional",
            "assumption":"tsserver external project, strict ES2018, CommonJS, Node resolution, no project config",
            "note":"The project returned no definition here. Under these options the tokens navigate to the selected method. Check imports and actual compiler options. No graph or test inference.",
            "checked":d.checked,"truncated":d.checked<d.eligible,"examples":examples
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    #[test]
    fn observes_only_a_current_simple_package_without_reading_dependencies() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let cfg = root.join("tsconfig.json");
        let write = |s: &str| fs::write(&cfg, s).unwrap();
        let probe = || observed_gap(root);
        for input in [
            r#"{"extends": "base", "extends":"pkg"}"#,
            r#"{"extends":["foo"]}"#,
            r#"{"extends":false}"#,
            r#"{"extends":"a"} /* comment */"#,
            "{",
            "{}",
        ] {
            write(input);
            assert!(probe().is_none(), "{input}");
        }
        for spec in [
            "../base",
            "@a/..",
            "https://pkg",
            "./foo",
            "a/b",
            "@org/name/index",
            "@/x",
            "@foo",
            "x.json",
            "/base",
            r"..\base",
            "a\nb",
            "(command)",
            "x:?",
            "",
        ] {
            write(&json!({"extends":spec}).to_string());
            assert!(probe().is_none(), "{spec}");
        }
        write(&format!(
            r#"{{"extends":"foo","x":"{}"}}"#,
            "a".repeat(65536)
        ));
        assert!(probe().is_none());
        let text = r#"{"extends":"@org/base","token":"never-return-this"}"#;
        write(text);
        let stamp = cfg.metadata().unwrap().modified().unwrap();
        let a = probe().unwrap();
        assert_eq!(
            a["source"]["source_hash"],
            hex::encode(Sha256::digest(text.as_bytes()))
        );
        assert!(!a.to_string().contains("never-return-this"));
        let parent = root.join("node_modules/@org");
        fs::create_dir_all(&parent).unwrap();
        fs::write(parent.join("base.json"), "ignored").unwrap();
        assert!(probe().is_none());
        fs::remove_file(parent.join("base.json")).unwrap();
        fs::create_dir(parent.join("base")).unwrap();
        assert!(probe().is_none());
        write(&text.replace("base", "next"));
        fs::File::options()
            .write(true)
            .open(&cfg)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        let b = probe().unwrap();
        assert_eq!(b["extends"], "@org/next");
        assert_ne!(a["source"]["source_hash"], b["source"]["source_hash"]);
        write(r#"{"extends":"simple"}"#);
        assert_eq!(probe().unwrap()["extends"], "simple");
        fs::write(root.join("node_modules/simple"), "ignored").unwrap();
        assert!(probe().is_none());
    }
    #[test]
    #[cfg(unix)]
    fn skip_symlinked_configs_and_ambiguous_package_paths() {
        use std::os::unix::fs::symlink;
        let dir = tempdir().unwrap();
        let root = dir.path();
        let text = r#"{"extends":"@org/base"}"#;
        fs::write(root.join("config"), text).unwrap();
        let cfg = root.join("tsconfig.json");
        symlink("config", &cfg).unwrap();
        assert!(observed_gap(root).is_none());
        fs::remove_file(&cfg).unwrap();
        fs::write(&cfg, text).unwrap();
        for p in [
            "node_modules",
            "node_modules/@org",
            "node_modules/@org/base",
            "node_modules/@org/base.json",
        ] {
            let target = root.join(p);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            symlink("missing", &target).unwrap();
            assert!(observed_gap(root).is_none(), "{p}");
            fs::remove_file(&target).unwrap();
        }
    }
}
