//! A single projected field is conditional. Trace the package export, owner
//! initializer and optional factory on each bind, even after cross-file edits.
use super::{CodeNode, NodeKind, Targets};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Origin {
    pub module: String,
    pub constructor: String,
    pub initializer: String,
    pub line: u32,
}

pub(super) type Origins = BTreeMap<String, BTreeMap<String, Origin>>;

#[derive(Serialize, Deserialize)]
pub(super) struct FieldCopy {
    pub module: String,
    pub class: String,
    pub attr: String,
    pub setup: String,
    pub field: String,
    pub rhs: String,
    pub owner: String,
    pub line: u32,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Hint {
    #[serde(default)]
    pub constructed: bool,
    pub paths: Vec<String>,
    pub binding: String,
    pub line: u32,
}

impl Targets {
    /// Materialize a hint only on its exact candidate. Never change the graph.
    pub(in crate::indexer) fn projection_hint(
        &self,
        raw: &str,
        target: &CodeNode,
    ) -> Option<String> {
        let copy: FieldCopy = serde_json::from_str(raw).ok()?;
        let module = format!("import:{}", copy.module);
        let mut paths = vec![self.module_file(&module)?];
        let (owner_file, owner) = self.resolve_class(&module, &copy.class)?;
        let field = self.origins.get(&owner_file)?.get(owner)?.get(&copy.attr)?;
        if self.blocked_method(owner, "__init__")
            || self.blocked_method(owner, &field.initializer)
            || self.patched_class(owner)
            || self.patched_class(&copy.owner)
            || self.blocked_method(&copy.owner, &copy.setup)
        {
            return None;
        }
        let via = if paths[0] == owner_file {
            String::new()
        } else {
            format!(" -> {}", paths[0])
        };
        let mut binding = format!(
            "if {}.{} assigns self.{} = {}{via} -> {owner_file}:{} {owner}.{}",
            copy.owner, copy.setup, copy.field, copy.rhs, field.line, field.initializer
        );
        paths.push(owner_file);
        let (mut path, mut class) = self.resolve_class(&field.module, &field.constructor)?;
        // Avoid following another re-export through an unverified initializer.
        if self.module_file(&field.module)? != path {
            return None;
        }
        if let Some((origin, ty, line)) = self.factories.get(&path).and_then(|f| f.get(class)) {
            binding.push_str(&format!(" -> {path}:{line} {class}()"));
            paths.push(path);
            (path, class) = self.resolve_class(origin, ty)?;
            if self.module_file(origin)? != path {
                return None;
            }
        }
        let q = format!("{class}.{}", target.name);
        if target.kind != NodeKind::Method
            || path != target.file_path
            || target.qualified_name.as_deref() != Some(&q)
            || self.blocked_method(class, &target.name)
            || self.patched_class(class)
            || !self.allowed.contains(&(path, q, target.start_line))
        {
            return None;
        }
        binding.push_str(&format!(" -> {class}"));
        if binding.len() > 768 || binding.chars().any(char::is_control) {
            return None;
        }
        paths.sort_unstable();
        paths.dedup();
        serde_json::to_string(&Hint {
            constructed: false,
            paths,
            binding,
            line: copy.line,
        })
        .ok()
    }
}
