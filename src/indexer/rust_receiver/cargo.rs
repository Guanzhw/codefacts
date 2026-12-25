//! Read Cargo target declarations as data. Never invoke Cargo or execute a
//! build script. Unsupported layouts remain unresolved.
use super::*;
use std::{fs, io::Read, path::Path};
#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CargoTargets {
    name: String,
    modern: bool,
    files: std::collections::BTreeSet<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    support: std::collections::BTreeSet<String>,
}
impl CargoTargets {
    pub(crate) fn matches(
        &self,
        path: &str,
        name: &str,
        explicit: bool,
        library: &Library,
    ) -> bool {
        if self.name != name {
            return false;
        }
        if self.files.contains(path) {
            return self.modern || explicit;
        }
        self.modern
            && self.support.contains(path)
            && test_module(path).is_some_and(|module| {
                library.test_modules.iter().any(|(parent, children)| {
                    self.files.contains(parent)
                        && children
                            .binary_search_by(|v| v.as_str().cmp(module))
                            .is_ok()
                })
            })
    }
}
pub(crate) fn cargo_source(path: &str) -> bool {
    test_module(path).is_some()
        || path.ends_with(".rs")
            && matches!(path.split_once('/'),Some(("tests"|"examples"|"benches",rest))if !rest.contains('/')||rest.split_once('/').is_some_and(|(_,file)|file=="main.rs"))
}

// Indexed independently of Cargo.toml. A manifest edit, removal of lib.rs
// or a temporarily unreadable parent must not leave stale module ownership.
fn test_entry(path: &str) -> bool {
    path.strip_prefix("tests/")
        .is_some_and(|s| s.ends_with(".rs") && !s.contains('/'))
}

fn test_module(path: &str) -> Option<&str> {
    let stem = path.strip_prefix("tests/")?.strip_suffix("/mod.rs")?;
    identifier(stem).then_some(stem)
}

fn support_files(root: &Path, paths: &HashSet<String>) -> std::collections::BTreeSet<String> {
    let dir = root.join("tests");
    if !missing(&dir.join("Cargo.toml")) {
        return Default::default();
    }
    paths
        .iter()
        .filter_map(|path| {
            let name = test_module(path)?;
            // A second layout may be untracked, ignored or a symlink.
            let child = dir.join(name);
            (fs::symlink_metadata(&child).is_ok_and(|m| m.is_dir())
                && fs::symlink_metadata(child.join("mod.rs")).is_ok_and(|m| m.is_file())
                && missing(&dir.join(format!("{name}.rs")))
                && missing(&child.join("Cargo.toml"))
                && missing(&child.join("main.rs")))
            .then(|| path.clone())
        })
        .collect()
}

impl Library {
    pub(in crate::indexer) fn drop_test_parent(&mut self, path: &str) -> bool {
        self.test_modules.remove(path).is_some()
    }
    pub(in crate::indexer) fn index_test_parent(
        &mut self,
        path: &str,
        root: Node<'_>,
        s: &[u8],
    ) -> bool {
        if !test_entry(path) {
            return false;
        }
        let modules = test_declarations(root, s).unwrap_or_default();
        if modules.is_empty() {
            return self.drop_test_parent(path);
        }
        if self.test_modules.get(path) == Some(&modules) {
            return false;
        }
        self.test_modules.insert(path.into(), modules);
        true
    }
}

fn test_declarations(root: Node<'_>, s: &[u8]) -> Option<Vec<String>> {
    if root.has_error() {
        return None;
    }
    let mut modules = Vec::new();
    for item in root.named_children(&mut root.walk()) {
        match item.kind() {
            "inner_attribute_item" if !item.utf8_text(s).ok()?.starts_with("#![allow(") => {
                return None
            }
            "macro_invocation" | "macro_definition" | "expression_statement" => return None,
            "mod_item" => {
                let name = text(item, "name", s)?;
                if item.child_by_field_name("body").is_some() || !identifier(name) {
                    return None;
                }
                let mut earlier = item.prev_named_sibling();
                while let Some(p) = earlier {
                    if p.kind() == "attribute_item" {
                        return None;
                    }
                    if !p.is_extra() {
                        break;
                    }
                    earlier = p.prev_named_sibling();
                }
                modules.push(name.to_string());
            }
            _ => (),
        }
    }
    modules.sort_unstable();
    (!modules.windows(2).any(|w| w[0] == w[1])).then_some(modules)
}
#[derive(Deserialize)]
struct Package {
    name: String,
    edition: Option<String>,
    workspace: Option<String>,
    autotests: Option<bool>,
    autobenches: Option<bool>,
    autoexamples: Option<bool>,
    autolib: Option<bool>,
}
#[derive(Deserialize, Default)]
struct Target {
    name: Option<String>,
    path: Option<String>,
    edition: Option<String>,
}
#[derive(Deserialize)]
struct Manifest {
    package: Package,
    workspace: Option<serde::de::IgnoredAny>,
    lib: Option<Target>,
    #[serde(default)]
    bin: Vec<Target>,
    #[serde(default)]
    test: Vec<Target>,
    #[serde(default)]
    bench: Vec<Target>,
    #[serde(default)]
    example: Vec<Target>,
}
fn missing(p: &Path) -> bool {
    fs::symlink_metadata(p).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}
pub(crate) fn package(root: &Path, paths: &HashSet<String>) -> Option<CargoTargets> {
    let file = root.join("Cargo.toml");
    let attr = fs::symlink_metadata(&file).ok()?;
    if !attr.is_file() || attr.len() > 262144 {
        return None;
    }
    let mut buf = String::new();
    fs::File::open(&file)
        .ok()?
        .take(262145)
        .read_to_string(&mut buf)
        .ok()?;
    if buf.len() > 262144 {
        return None;
    }
    let m: Manifest = toml::from_str(&buf).ok()?;
    let p = m.package;
    if m.workspace.is_some() || p.workspace.is_some() || m.lib.is_none() && p.autolib == Some(false)
    {
        return None;
    }
    let lib = m.lib.unwrap_or_default();
    if lib.path.as_deref().is_some_and(|v| v != "src/lib.rs") || lib.edition.is_some() {
        return None;
    }
    let name = lib.name.unwrap_or_else(|| p.name.replace('-', "_"));
    if !identifier(&name) {
        return None;
    }
    let modern = match p.edition.as_deref().unwrap_or("2015") {
        "2015" => false,
        "2018" | "2021" | "2024" => true,
        _ => return None,
    };
    // Only contemporary, conventional integration tests have an unambiguous
    // external prelude and module layout. Target overrides are not inferred.
    let support = if modern
        && m.bin.is_empty()
        && m.test.is_empty()
        && m.bench.is_empty()
        && m.example.is_empty()
        && p.autotests != Some(false)
    {
        support_files(root, paths)
    } else {
        Default::default()
    };
    let mut files = std::collections::BTreeSet::new();
    for (dir, list, auto) in [
        ("tests", m.test, p.autotests),
        ("examples", m.example, p.autoexamples),
        ("benches", m.bench, p.autobenches),
    ] {
        if !missing(&root.join(dir).join("Cargo.toml")) {
            continue;
        }
        for path in paths.iter().filter(|path| {
            cargo_source(path) && path.split_once('/').is_some_and(|(d, _)| d == dir)
        }) {
            let (_, tail) = path.split_once('/')?;
            let stem = tail
                .strip_suffix("/main.rs")
                .or_else(|| tail.strip_suffix(".rs"))?;
            if stem.starts_with(['.', '_'])
                || stem.contains(['.', '/'])
                || tail.contains('/') && !missing(&root.join(dir).join(stem).join("Cargo.toml"))
            {
                continue;
            }
            let same = if tail.contains('/') {
                format!("{dir}/{stem}.rs")
            } else {
                format!("{dir}/{stem}/main.rs")
            };
            let mut mapped = list.iter().filter(|t| {
                t.path.as_deref() == Some(path)
                    || t.path.is_none() && t.name.as_deref() == Some(stem)
            });
            if let Some(t) = mapped.next() {
                if mapped.next().is_some()
                    || t.edition.is_some()
                    || t.path.is_none() && paths.contains(&same)
                {
                    continue;
                }
            } else if !auto.unwrap_or(modern || list.is_empty())
                || paths.contains(&same)
                || list.iter().any(|t| t.name.as_deref() == Some(stem))
            {
                continue;
            }
            files.insert(path.clone());
        }
    }
    Some(CargoTargets {
        name,
        modern,
        support,
        files,
    })
}
pub(super) fn identifier(s: &str) -> bool {
    let mut it = s.bytes();
    it.next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && it.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}
