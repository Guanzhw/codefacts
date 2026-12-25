//! A deliberately small *source* resolver. Only the selected checkout's
//! indexed implementations can be targets. Never run a loader or a build.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::Path;

const MAX_MANIFEST: u64 = 128 * 1024;
const MAX_MANIFESTS: usize = 256;
const MAX_PATH: usize = 1024;

pub(super) fn safe(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= MAX_PATH
        && !path.contains(['\\', ':', '\0'])
        && path
            .split('/')
            .all(|x| !matches!(x, "" | "." | "..") && !x.ends_with([' ', '.']))
}

fn relative(dir: &str, specifier: &str) -> Option<String> {
    if specifier.len() > MAX_PATH
        || specifier.starts_with('/')
        || specifier.contains(['\\', ':', '\0', '?', '#'])
    {
        return None;
    }
    let mut parts: Vec<_> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for part in specifier.split('/') {
        match part {
            "" | "." => (),
            ".." => {
                parts.pop()?;
            }
            p if p.ends_with([' ', '.']) || p == "node_modules" || p == ".git" => return None,
            _ => parts.push(part),
        }
    }
    let result = parts.join("/");
    (result.len() <= MAX_PATH).then_some(result)
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}
#[derive(Debug, Deserialize)]
struct Package {
    main: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct Manifest {
    file_path: String,
    source_hash: String,
    main: Option<String>,
}

pub(super) struct Resolver<'a> {
    root: &'a Path,
    files: &'a HashSet<String>,
    // Err means present but unsafe, unreadable or malformed. Do not silently
    // route those imports to index.js.
    manifests: BTreeMap<String, Result<Option<Manifest>, ()>>,
    pub truncated: bool,
}

fn read_package(root: &Path, file_path: String) -> Result<Option<Manifest>, ()> {
    let path = root.join(&file_path);
    let metadata = match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
        Ok(data) => data,
    };
    if !metadata.is_file()
        || metadata.len() > MAX_MANIFEST
        || path.canonicalize().map_err(|_| ())? != path
    {
        return Err(());
    }
    let mut data = Vec::new();
    std::fs::File::open(path)
        .map_err(|_| ())?
        .take(MAX_MANIFEST + 1)
        .read_to_end(&mut data)
        .map_err(|_| ())?;
    if data.len() as u64 > MAX_MANIFEST {
        return Err(());
    }
    let Package { main } = serde_json::from_slice(&data).map_err(|_| ())?;
    if main.as_ref().is_some_and(|m| m.len() > MAX_PATH) {
        return Err(());
    }
    Ok(Some(Manifest {
        file_path,
        source_hash: hex::encode(Sha256::digest(&data)),
        main,
    }))
}

impl<'a> Resolver<'a> {
    pub fn new(root: &'a Path, files: &'a HashSet<String>) -> Self {
        Self {
            root,
            files,
            manifests: BTreeMap::new(),
            truncated: false,
        }
    }

    fn package(&mut self, dir: &str) -> Option<Option<Manifest>> {
        if let Some(v) = self.manifests.get(dir) {
            return v.clone().ok();
        }
        if self.manifests.len() >= MAX_MANIFESTS {
            self.truncated = true;
            return None;
        }
        // Reject linked directories before opening *any* local metadata.
        if !dir.is_empty() {
            let path = self.root.join(dir);
            if path.canonicalize().ok()? != path || !path.is_dir() {
                return None;
            }
        }
        let value = read_package(self.root, join(dir, "package.json"));
        self.manifests.insert(dir.to_owned(), value.clone());
        value.ok()
    }

    pub fn snapshot(&self, h: &mut Sha256) {
        for (dir, m) in &self.manifests {
            h.update(dir.as_bytes());
            h.update([0]);
            h.update(match m {
                Ok(Some(value)) => value.source_hash.as_bytes(),
                Ok(None) => b"absent",
                Err(()) => b"invalid",
            });
            h.update([0]);
        }
    }

    // If JS and TS implementations compete, leave the target unresolved.
    // A source witness should not depend on guessing the configured loader.
    fn file(&self, path: &str) -> Result<Option<String>, ()> {
        let mut hit = None;
        let mut consider = |candidate: &str| -> Result<(), ()> {
            if self.files.contains(candidate) {
                if hit.is_some()
                    || !safe(candidate)
                    || candidate.ends_with(".d.ts")
                    || candidate.ends_with(".min.js")
                {
                    return Err(());
                }
                hit = Some(candidate.to_owned());
            }
            Ok(())
        };
        if let Some(stem) = path
            .strip_suffix(".js")
            .or_else(|| path.strip_suffix(".jsx"))
        {
            consider(path)?;
            for ext in ["ts", "tsx"] {
                consider(&format!("{stem}.{ext}"))?;
            }
        } else if path.ends_with(".ts")
            || path.ends_with(".tsx")
            || path.ends_with(".mjs")
            || path.ends_with(".cjs")
        {
            consider(path)?;
        } else {
            // A bare file intercepts a CommonJS lookup before suffixes.
            // An unindexed or linked alternative cannot prove a route.
            if self.files.contains(path) {
                return Err(());
            }
            for ext in ["ts", "tsx", "js", "jsx"] {
                consider(&format!("{path}.{ext}"))?;
            }
        }
        Ok(hit)
    }

    pub fn resolve(&mut self, from: &str, specifier: &str) -> Option<(String, Option<Manifest>)> {
        let base = from.rsplit_once('/').map_or("", |(dir, _)| dir);
        let dest = relative(base, specifier)?;
        let directory = matches!(specifier.rsplit('/').next(), Some("" | "." | ".."));
        if !directory && !dest.is_empty() {
            if let Some(path) = self.file(&dest).ok()? {
                return Some((path, None));
            }
        }
        let package = self.package(&dest)?;
        let main = package
            .as_ref()
            .and_then(|p| p.main.as_deref())
            .unwrap_or("index");
        if main.is_empty()
            || main.split('/').any(|s| s == "..")
            || main.trim_end_matches('/') == "."
        {
            return None;
        }
        let path = relative(&dest, main)?;
        let file = match self.file(&path).ok()? {
            Some(f) => f,
            None if package.as_ref().is_some_and(|p| p.main.is_some()) => {
                self.file(&join(&path, "index")).ok()??
            }
            _ => return None,
        };
        Some((file, package))
    }
}
