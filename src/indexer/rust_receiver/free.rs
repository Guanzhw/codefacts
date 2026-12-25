//! Free functions in a conventional src/lib.rs and direct child modules.
//! Keep import spelling on the edge and current declarations in the library.
//! Unchanged callers are rebound when a module, source path or definition changes.
use super::*;

fn kids(n: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..n.named_child_count())
        .filter_map(move |i| n.named_child(i))
        .filter(|k| !k.is_extra())
}

fn macro_item(n: Node<'_>) -> bool {
    n.kind() == "macro_invocation"
        || n.kind() == "expression_statement" && kids(n).any(|k| k.kind() == "macro_invocation")
}

#[derive(Default, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Exports {
    // Exact public or crate-visible fn coordinates, never methods or macros.
    functions: HashMap<String, HashMap<String, (u32, u32)>>,
    ambiguous: HashSet<String>,
}

impl Exports {
    pub(super) fn remove(&mut self, file: &str) -> bool {
        self.functions.remove(file).is_some()
    }

    pub(super) fn index(&mut self, file: &str, root: Node<'_>, s: &[u8]) -> bool {
        if root.has_error() || kids(root).any(macro_item) {
            return self.remove(file);
        }
        let mut funcs = HashMap::new();
        let mut seen = HashSet::new();
        for n in kids(root).filter(|n| n.kind() == "function_item") {
            let Some(name) = text(n, "name", s) else {
                continue;
            };
            if !seen.insert(name) {
                funcs.remove(name);
                continue;
            }
            if conditional(n, s)
                || !kids(n).any(|k| {
                    k.kind() == "visibility_modifier"
                        && matches!(k.utf8_text(s), Ok("pub" | "pub(crate)" | "pub(super)"))
                })
            {
                continue;
            }
            let p = n.start_position();
            funcs.insert(name.to_string(), (p.row as u32 + 1, p.column as u32));
        }
        if funcs.is_empty() {
            return self.remove(file);
        }
        if self.functions.get(file) == Some(&funcs) {
            return false;
        }
        self.functions.insert(file.into(), funcs);
        true
    }
}

impl Library {
    pub(in crate::indexer) fn module_alternates(&mut self, paths: &HashSet<String>) -> bool {
        let blocked: HashSet<_> = self
            .modules
            .iter()
            .filter(|p| {
                p.strip_suffix(".rs")
                    .is_some_and(|stem| paths.contains(&format!("{stem}/mod.rs")))
            })
            .cloned()
            .collect();
        if self.free.ambiguous == blocked {
            return false;
        }
        self.free.ambiguous = blocked;
        true
    }
    pub(super) fn unique_child(&self, path: &str) -> bool {
        self.plain_child(path) && !self.free.ambiguous.contains(path)
    }
    pub(in crate::indexer) fn free_target(
        &self,
        edge: &CodeEdge,
        path: &str,
        n: &CodeNode,
    ) -> bool {
        let active = |f: &str| f == "src/lib.rs" || self.unique_child(f);
        n.kind == NodeKind::Function
            && n.file_path == path
            && self.clean_modules
            && active(&edge.file_path)
            && active(path)
            && self.free.functions.get(path).and_then(|d| d.get(&n.name))
                == Some(&(n.start_line, n.start_column))
    }
    pub(super) fn scope_clear(root: Node<'_>) -> bool {
        !root.has_error() && !kids(root).any(macro_item)
    }
}

fn file_of(path: &str) -> Option<String> {
    let name = path.strip_prefix("crate::")?;
    (cargo::identifier(name)
        && !matches!(
            name,
            "self" | "super" | "crate" | "Self" | "lib" | "main" | "mod"
        ))
    .then(|| format!("src/{name}.rs"))
}

pub(super) fn scoped(call: Node<'_>, from: &CodeNode, path: &str, s: &[u8]) -> Option<String> {
    let mut p = call;
    let explicit = path.starts_with("crate::");
    let target = if explicit {
        file_of(path)?
    } else {
        if from.file_path != "src/lib.rs" || !cargo::identifier(path) {
            return None;
        }
        file_of(&format!("crate::{path}"))?
    };
    while let Some(parent) = p.parent() {
        match parent.kind() {
            "mod_item" => return None,
            "block"
                if !explicit
                    && kids(parent).any(|n| {
                        matches!(n.kind(), "use_declaration" | "extern_crate_declaration")
                            || text(n, "name", s) == Some(path)
                            || macro_item(n)
                    }) =>
            {
                return None
            }
            _ => {}
        }
        if !explicit
            && parent
                .child_by_field_name("type_parameters")
                .is_some_and(|t| contains_ident(t, path, s))
        {
            return None;
        }
        p = parent;
    }
    (p.kind() == "source_file").then_some(target)
}

pub(super) fn import(root: Node<'_>, name: &str, s: &[u8]) -> Option<String> {
    let mut found = None;
    for n in kids(root) {
        if macro_item(n) {
            return None;
        }
        if n.kind() != "use_declaration" {
            if text(n, "name", s) == Some(name) {
                return None;
            }
            continue;
        }
        let arg = text(n, "argument", s)?;
        if arg.contains('*') {
            return None;
        }
        if !has_ident(arg, name) {
            continue;
        }
        let (path, last) = arg.rsplit_once("::")?;
        if last != name || conditional(n, s) || found.is_some() {
            return None;
        }
        found = Some(file_of(path)?);
    }
    found
}
