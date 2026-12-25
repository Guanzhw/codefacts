//! Follow explicit FastAPI registrations without importing Python modules.
//! Reject competing source roots and submodule names shadowed by a package.
use super::*;
type Key = (String, String);

struct Resolver<'a> {
    files: &'a BTreeMap<String, Loaded>,
    names: HashMap<String, Option<String>>,
}

impl<'a> Resolver<'a> {
    fn new(files: &'a BTreeMap<String, Loaded>, paths: &HashMap<String, String>) -> Self {
        let mut names = HashMap::new();
        for p in paths.keys() {
            let Some(key) = p.strip_suffix(".py") else {
                continue;
            };
            let key = key.strip_suffix("/__init__").unwrap_or(key);
            let key = key.strip_prefix("src/").unwrap_or(key);
            if !key.contains('.') {
                names
                    .entry(key.replace('/', "."))
                    .and_modify(|v| *v = None)
                    .or_insert(Some(p.clone()));
            }
        }
        Self { files, names }
    }

    fn module(&self, key: &str) -> Option<&str> {
        let mut name = key;
        let path = self.names.get(name)?.as_deref()?;
        let mut leaf = path.strip_suffix("/__init__.py").unwrap_or(path);
        while let Some((pkg, part)) = name.rsplit_once('.') {
            leaf = leaf.rsplit_once('/')?.0;
            let init = self.names.get(pkg)?.as_deref()?;
            if init.strip_suffix("/__init__.py") != Some(leaf) {
                return None;
            }
            let top = &self.files.get(init)?.data;
            if top.names.contains(part) && top.imports.get(part).is_none_or(|value| value != key) {
                return None;
            }
            name = pkg;
        }
        Some(path)
    }

    fn resolve(&self, path: &str, value: &str) -> Option<Key> {
        let m = &self.files.get(path)?.data;
        let (first, tail) = value.split_once('.').unwrap_or((value, ""));
        let Some(imported) = m.imports.get(first) else {
            return Some((path.into(), value.into()));
        };
        let mut item = if tail.is_empty() {
            imported.clone()
        } else {
            format!("{imported}.{tail}")
        };
        if item.starts_with('.') {
            let rest = item.trim_start_matches('.');
            let levels = item.len() - rest.len();
            let from = path.strip_suffix(".py")?;
            let from = from.strip_prefix("src/").unwrap_or(from);
            let mut pkg = from;
            for _ in 0..levels {
                pkg = pkg.rsplit_once('/')?.0;
            }
            item = format!("{}.{}", pkg.replace('/', "."), rest);
        }
        let (key, attr) = item.rsplit_once('.')?;
        Some((self.module(key)?.to_owned(), attr.to_owned()))
    }

    fn default(&self, place: &str, value: &str) -> Option<(String, String)> {
        let (obj, k) = value.split_once('.')?;
        let (path, name) = self.resolve(place, obj)?;
        let item = self.files.get(&path)?;
        let cls = item.data.instances.get(&name)?;
        let (value, row) = item.data.defaults.get(&format!("{cls}.{k}"))?;
        Some((
            value.clone(),
            format!(
                " conditional default {obj}.{k}={value} at {path}:{row} sha256={}",
                item.hash
            ),
        ))
    }
}

pub(super) fn compose(
    decl: &[(String, Declaration)],
    files: &BTreeMap<String, Loaded>,
    paths: &HashMap<String, String>,
    target: &str,
    rows: &mut Vec<String>,
) -> bool {
    let r = Resolver::new(files, paths);
    let mut reverse = BTreeMap::<Key, Vec<(Key, String, String)>>::new();
    let mut steps = 0;
    for (path, file) in files {
        for inc in &file.data.includes {
            steps += 1;
            if steps > 4096 {
                return true;
            }
            let Some(key) = r.resolve(path, &inc.inner) else {
                continue;
            };
            let Some(owner) = files.get(&key.0).and_then(|m| m.data.owners.get(&key.1)) else {
                continue;
            };
            if !owner.kind.ends_with("APIRouter") || key.0 == *path && owner.line >= inc.line {
                continue;
            }
            let (prefix, note) = if inc.setting {
                let Some(pair) = r.default(path, &inc.prefix) else {
                    continue;
                };
                pair
            } else {
                (inc.prefix.clone(), String::new())
            };
            let outer = &file.data.owners[&inc.outer];
            let segment = format!("{}{}", outer.prefix.trim_end_matches('/'), prefix);
            let info = format!(
                " via {}.include_router({}) at {path}:{} prefix={segment:?} sha256={}{}",
                inc.outer, inc.inner, inc.line, file.hash, note
            );
            reverse.entry(key).or_default().push((
                (path.clone(), inc.outer.clone()),
                segment,
                info,
            ));
        }
    }
    let mut truncated = false;
    for (path, d) in decl {
        if !d.module || !d.receiver.kind.ends_with("APIRouter") {
            continue;
        }
        let key = (path.clone(), d.owner.clone());
        let mut work = vec![(key.clone(), d.pattern.clone(), String::new(), vec![key])];
        while let Some((k, p, chain, visited)) = work.pop() {
            for (parent, prefix, note) in reverse.get(&k).into_iter().flatten() {
                steps += 1;
                if steps > 4096 {
                    return true;
                }
                if visited.len() > 6 || visited.contains(parent) {
                    truncated = true;
                    continue;
                }
                let pattern = format!("{prefix}{p}");
                if !target.ends_with(&pattern) {
                    continue;
                }
                let hops = format!("{chain}{note}");
                if pattern == target {
                    rows.push(format!(
                        "mounted {} {target} from {}{hops}",
                        d.verb,
                        describe(path, &files[path].hash, d)
                    ));
                }
                let mut next = visited.clone();
                next.push(parent.clone());
                work.push((parent.clone(), pattern, hops, next));
            }
        }
    }
    truncated
}
