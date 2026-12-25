//! An override can receive calls through a base contract. Verify a narrow
//! source pattern before asking the provider about the parent. Never create
//! graph edges or infer which implementation ran.
use super::*;
use crate::indexer::parser::CodeParser;
use crate::types::Language;
use tree_sitter::Node;

pub(super) struct PythonContract {
    pub method: CodeNode,
    pub base_calls: HashSet<String>,
}

impl CodeFacts {
    pub(super) fn python_parent_method(&self, method: &CodeNode) -> Result<Option<PythonContract>> {
        if method.language != Language::Python
            || method.kind != NodeKind::Method
            || method.name.starts_with("__")
            || !method.file_path.ends_with(".py")
        {
            return Ok(None);
        }
        let owners = self.store.get_in_edges(&method.id, Some("contains"))?;
        let [owner] = owners.as_slice() else {
            return Ok(None);
        };
        let Some(child) = self.store.get_node(&owner.source)? else {
            return Ok(None);
        };
        let inheritance = self.store.get_out_edges(&child.id, Some("extends"))?;
        let [edge] = inheritance.as_slice() else {
            return Ok(None);
        };
        let Some(parent) = self.store.get_node(&edge.target)? else {
            return Ok(None);
        };
        if child.kind != NodeKind::Class
            || parent.kind != NodeKind::Class
            || child.file_path != method.file_path
            || parent.language != Language::Python
            || child.name == parent.name
            || parent.start_column != 0
            || child.start_column != 0
        {
            return Ok(None);
        }
        let qualified = format!("{}.{}", parent.name, method.name);
        let mut candidates = self.store.get_nodes_by_name(&method.name)?;
        candidates.retain(|n| {
            n.file_path == parent.file_path
                && n.kind == NodeKind::Method
                && n.qualified_name.as_ref() == Some(&qualified)
                && n.start_line > parent.start_line
                && n.end_line <= parent.end_line
        });
        if candidates.len() != 1 {
            return Ok(None);
        }
        let Some(hash) = self.source_hash(&child.file_path)? else {
            return Ok(None);
        };
        let Ok(source) = self.exploration_source(&child.file_path, Some(&hash)) else {
            return Ok(None);
        };
        let Ok(tree) = CodeParser::new().parse(&source.text, Language::Python) else {
            return Ok(None);
        };
        if !direct_binding(tree.root_node(), source.text.as_bytes(), &child, &parent) {
            return Ok(None);
        }
        let base_calls = crate::indexer::python_receiver::review::base_call_tokens(
            tree.root_node(),
            &source.text,
            child.start_line,
            &method.name,
        );
        Ok(candidates
            .pop()
            .map(|method| PythonContract { method, base_calls }))
    }
}

// The graph's extends edge alone can be a spelling match. Require one
// unqualified base and an earlier top-level class or explicit sibling import.
// Reject possible rebindings. Other subclasses may use the same parent.
fn direct_binding(root: Node<'_>, source: &[u8], child: &CodeNode, parent: &CodeNode) -> bool {
    if root.has_error() {
        return false;
    }
    let name = parent.name.as_str();
    let local = child.file_path == parent.file_path;
    let file = std::path::Path::new(&parent.file_path);
    if !local
        && (file.parent() != std::path::Path::new(&child.file_path).parent()
            || file.extension().and_then(|v| v.to_str()) != Some("py"))
    {
        return false;
    }
    let Some(stem) = file.file_stem().and_then(|v| v.to_str()) else {
        return false;
    };
    let import = format!(".{stem}");
    let mut bound = false;
    let mut cursor = root.walk();
    for stmt in root.named_children(&mut cursor) {
        let line = stmt.start_position().row + 1;
        if line == child.start_line as usize {
            return bound
                && stmt.kind() == "class_definition"
                && stmt
                    .child_by_field_name("superclasses")
                    .is_some_and(|bases| {
                        bases.named_child_count() == 1
                            && bases.named_child(0).is_some_and(|base| {
                                base.kind() == "identifier"
                                    && base.utf8_text(source).ok() == Some(name)
                            })
                    });
        }
        if !bound {
            bound = if local {
                stmt.kind() == "class_definition" && line == parent.start_line as usize
            } else {
                stmt.kind() == "import_from_statement"
                    && stmt
                        .child_by_field_name("module_name")
                        .and_then(|n| n.utf8_text(source).ok())
                        == Some(import.as_str())
                    && {
                        let mut c = stmt.walk();
                        let mut found = false;
                        for item in stmt.children_by_field_name("name", &mut c) {
                            if item.kind() != "dotted_name" {
                                return false;
                            }
                            found |= item.utf8_text(source).ok() == Some(name);
                        }
                        found
                    }
            };
        } else {
            let mut pending = vec![stmt];
            while let Some(n) = pending.pop() {
                if n.kind() == "identifier"
                    && n.parent().is_some_and(|args| {
                        args.parent().is_some_and(|class| {
                            class.kind() == "class_definition"
                                && class.child_by_field_name("superclasses") == Some(args)
                        })
                    })
                {
                    continue;
                }
                if n.kind() == "wildcard_import"
                    || (n.kind() == "identifier" && n.utf8_text(source).ok() == Some(name))
                {
                    return false;
                }
                pending.extend(n.named_children(&mut n.walk()));
            }
        }
    }
    false
}
