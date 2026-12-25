//! Only qualify a field through a concrete, locally declared struct in a
//! direct subpackage of the root Go module. Never infer packages by suffix.
use super::go_receiver::{base_type, eligible_file, Cache, Declarations};
use crate::types::{CodeEdge, CodeNode, NodeKind};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs,
    path::Path,
};
use tree_sitter::Node;

// Only the package and test visibility affect receiver eligibility.
// Track failed directories even for a brand-new file with no stored hash.
// A partial refresh may retain definitions, never receiver proofs that
// rely on the absence of declarations in a missing sibling.
#[derive(Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(crate) struct Inputs {
    module: Option<Module>,
    production_gaps: BTreeSet<String>,
    test_gaps: BTreeSet<String>,
}

impl Inputs {
    pub(super) fn new(root: &Path, paths: &HashSet<String>) -> Self {
        Self {
            module: module(root, paths),
            ..Self::default()
        }
    }
    pub(super) fn skip(&mut self, path: &str) {
        let dir = directory(path);
        if path.ends_with("_test.go") {
            self.test_gaps.insert(dir.to_owned());
        } else {
            self.production_gaps.insert(dir.to_owned());
        }
    }
    pub(super) fn complete(&self, path: &str) -> bool {
        (self.production_gaps.is_empty() || !self.production_gaps.contains(directory(path)))
            && (self.test_gaps.is_empty()
                || !path.ends_with("_test.go")
                || !self.test_gaps.contains(directory(path)))
    }
}

fn directory(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct Module {
    path: String,
    excluded: BTreeSet<String>,
}

fn module(root: &Path, paths: &HashSet<String>) -> Option<Module> {
    let manifest = root.join("go.mod");
    let meta = fs::symlink_metadata(&manifest).ok()?;
    if !meta.is_file() || meta.len() > 256 * 1024 || root.join("go.work").try_exists().ok()? {
        return None;
    }
    let text = fs::read_to_string(manifest).ok()?;
    let mut modules = text
        .lines()
        .map(str::split_whitespace)
        .filter(|l| l.clone().next() == Some("module"));
    let name = modules.next()?.nth(1)?;
    if modules.next().is_some() || name.is_empty() || name.contains(['"', '\\', '`']) {
        return None;
    }
    let mut checked = HashSet::new();
    let mut excluded = BTreeSet::new();
    for path in paths.iter().filter(|p| p.ends_with(".go")) {
        if let Some((dir, _)) = path.split_once('/') {
            if checked.insert(dir) {
                match fs::symlink_metadata(root.join(dir).join("go.mod")) {
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
                    _ => {
                        excluded.insert(dir.to_string());
                    }
                }
            }
        }
    }
    Some(Module {
        path: name.to_string(),
        excluded,
    })
}

fn kids(n: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..n.named_child_count())
        .filter_map(move |i| n.named_child(i))
        .filter(|n| !n.is_extra())
}
fn field<'a>(n: Node<'_>, key: &str, src: &'a [u8]) -> Option<&'a str> {
    n.child_by_field_name(key)?.utf8_text(src).ok()
}

fn proof<'a>(call: Node<'_>, src: &'a [u8], cache: &Cache) -> Option<(&'a str, &'a str)> {
    let access = call
        .child_by_field_name("function")?
        .child_by_field_name("operand")?;
    if access.kind() != "selector_expression" {
        return None;
    }
    let name = field(access, "operand", src)?;
    let member = field(access, "field", src)?;
    let mut decl = call.parent()?;
    while decl.kind() != "method_declaration" {
        if decl.kind() == "func_literal" {
            return None;
        }
        decl = decl.parent()?;
    }
    let root = decl.parent()?;
    if root.kind() != "source_file" || root.has_error() {
        return None;
    }
    let param = decl.child_by_field_name("receiver")?.named_child(0)?;
    if name == "_" || field(param, "name", src)? != name {
        return None;
    }
    let owner = base_type(param.child_by_field_name("type")?, src)?;
    let mut types = kids(root)
        .filter(|n| n.kind() == "type_declaration")
        .flat_map(kids)
        .filter(|n| field(*n, "name", src) == Some(owner));
    let ty = types.next()?.child_by_field_name("type")?;
    if types.next().is_some() || ty.kind() != "struct_type" {
        return None;
    }
    let mut fields = kids(ty)
        .flat_map(kids)
        .filter(|n| field(*n, "name", src) == Some(member));
    let mut ty = fields.next()?.child_by_field_name("type")?;
    if fields.next().is_some() {
        return None;
    }
    if ty.kind() == "pointer_type" {
        ty = ty.named_child(0)?;
    }
    if ty.kind() == "generic_type" {
        ty = ty.child_by_field_name("type")?;
    }
    if ty.kind() != "qualified_type" {
        return None;
    }
    let pkg = field(ty, "package", src)?;
    let class = field(ty, "name", src)?;
    let mut imports = kids(root)
        .filter(|n| n.kind() == "import_declaration")
        .flat_map(kids)
        .flat_map(|n| {
            if n.kind() == "import_spec_list" {
                kids(n).collect::<Vec<_>>()
            } else {
                vec![n]
            }
        })
        .filter_map(|n| {
            let path = field(n, "path", src)?
                .strip_prefix('"')?
                .strip_suffix('"')?;
            let alias = field(n, "name", src).or_else(|| path.rsplit('/').next())?;
            (alias == pkg).then_some(path)
        });
    let path = imports.next()?;
    if imports.next().is_some()
        || !cache.unshadowed_receiver(decl.child_by_field_name("body")?, call, name, src)
    {
        return None;
    }
    Some((path, class))
}

pub(super) fn annotate(
    call: Node<'_>,
    metadata: &mut HashMap<String, String>,
    source: &[u8],
    cache: &Cache,
) {
    if let Some((package, class)) = proof(call, source, cache) {
        metadata.insert("receiver_hint".into(), "go_imported_field".into());
        metadata.insert("go_import".into(), package.into());
        metadata.insert("go_field_type".into(), class.into());
    }
}
pub(super) fn bound_target<'a>(
    edge: &CodeEdge,
    candidates: &[&'a CodeNode],
    files: &HashMap<String, Declarations>,
    inputs: &Inputs,
) -> Option<&'a CodeNode> {
    let module = inputs.module.as_ref()?;
    let meta = edge.metadata.as_ref()?;
    let package = meta
        .get("go_import")?
        .strip_prefix(&module.path)?
        .strip_prefix('/')?;
    let class = meta.get("go_field_type")?;
    if module.excluded.contains(package)
        || inputs.production_gaps.contains(package)
        || package.is_empty()
        || package.contains('/')
        || edge.file_path.contains('/')
        || files.get(&edge.file_path)?.package.is_empty()
        || !eligible_file(&edge.file_path)
        || !class.starts_with(char::is_uppercase)
        || !edge.target_name.as_ref()?.starts_with(char::is_uppercase)
    {
        return None;
    }
    let visible = |path: &str| {
        path.rsplit_once('/').is_some_and(|(dir, _)| dir == package) && !path.ends_with("_test.go")
    };
    let mut owners = files
        .iter()
        .filter(|(p, d)| visible(p) && d.package == package && d.structs.contains(class));
    if !eligible_file(owners.next()?.0) || owners.next().is_some() {
        return None;
    }
    let mut methods = candidates.iter().copied().filter(|n| {
        n.kind == NodeKind::Method
            && visible(&n.file_path)
            && files
                .get(&n.file_path)
                .is_some_and(|d| d.declares_method(package, class, &n.name, n.start_line))
    });
    let target = methods.next()?;
    (methods.next().is_none() && eligible_file(&target.file_path)).then_some(target)
}
