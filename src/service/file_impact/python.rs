//! Closed-world module lookup for ordinary Python packages. Index identity
//! comes from filenames only. Never load a package or evaluate user code.
use std::collections::{HashMap, HashSet};

pub(super) fn test(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    file.starts_with("test_")
        || file.ends_with("_test.py")
        || path
            .split('/')
            .any(|s| matches!(s, "test" | "tests" | "__tests__"))
}

// Directory components must be literal identifiers. Dotted filenames
// such as a.b.py cannot stand in for a/b.py. Unicode normalization,
// implicit namespace packages and custom search paths are out of scope.
fn stem(path: &str) -> Option<&str> {
    let name = path.strip_suffix(".py")?;
    let name = name.strip_suffix("/__init__").unwrap_or(name);
    let name = name.strip_prefix("src/").unwrap_or(name);
    (!name.contains('.') && name.len() <= 1024).then_some(name)
}

pub(super) struct Modules<'a> {
    names: HashMap<&'a str, Option<&'a str>>,
}

impl<'a> Modules<'a> {
    pub fn new(paths: &'a HashSet<String>) -> Self {
        let mut names = HashMap::new();
        for path in paths {
            if let Some(key) = stem(path) {
                // A source layout and an actual package named src can coexist.
                // Keep the explicitly qualified name as well. absolute() verifies
                // every package initializer before following that spelling.
                if let Some(full) = path
                    .strip_suffix(".py")
                    .map(|p| p.strip_suffix("/__init__").unwrap_or(p))
                    .filter(|p| p != &key)
                {
                    names
                        .entry(full)
                        .and_modify(|x| *x = None)
                        .or_insert(Some(path.as_str()));
                }
                names
                    .entry(key)
                    .and_modify(|x| *x = None)
                    .or_insert(Some(path.as_str()));
            }
        }
        Self { names }
    }

    fn absolute(&self, key: &str, valid: &HashSet<&str>) -> Option<&'a str> {
        let file = (*self.names.get(key)?)?;
        if !valid.contains(file) {
            return None;
        }
        let mut path = file.strip_suffix("/__init__.py").unwrap_or(file);
        let mut name = key;
        while let Some((parent, _)) = name.rsplit_once('/') {
            path = path.rsplit_once('/')?.0;
            let init = (*self.names.get(parent)?)?;
            if init.strip_suffix("/__init__.py") != Some(path) || !valid.contains(init) {
                return None;
            }
            name = parent;
        }
        Some(file)
    }

    pub fn resolve(&self, from: &str, spec: &str, valid: &HashSet<&str>) -> Option<String> {
        let rest = spec.trim_start_matches('.');
        let level = spec.len() - rest.len();
        if level > 64
            || rest.split('.').count() > 64
            || !rest
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'.')
        {
            return None;
        }
        let mut key = String::new();
        if level > 0 {
            let owner = stem(from)?;
            if self.absolute(owner, valid)? != from {
                return None;
            }
            let mut pkg = if from.ends_with("/__init__.py") {
                owner
            } else {
                owner.rsplit_once('/')?.0
            };
            for _ in 1..level {
                pkg = pkg.rsplit_once('/')?.0;
            }
            key.push_str(pkg);
            if !rest.is_empty() {
                key.push('/');
            }
        }
        key.push_str(&rest.replace('.', "/"));
        self.absolute(&key, valid).map(str::to_owned)
    }
}
