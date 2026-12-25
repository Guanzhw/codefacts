//! Source dependencies for file impact. Retain only the module literally
//! named by the statement. In particular, a from-list is not a module list.
use tree_sitter::{Node, Tree};

#[derive(Debug)]
pub(crate) struct Site {
    pub specifier: Box<str>,
    pub line: usize,
    pub kind: &'static str,
}
#[derive(Debug)]
pub(crate) struct Syntax {
    pub sites: Vec<Site>,
    pub shadowed: usize,
    pub truncated: bool,
}

impl Syntax {
    fn record(
        &mut self,
        module: Node<'_>,
        src: &str,
        kind: &'static str,
        line: usize,
        limit: usize,
    ) {
        let text = &src[module.byte_range()];
        if self.sites.len() >= limit || text.len() > 1024 {
            self.truncated = true;
            return;
        }
        self.sites.push(Site {
            specifier: text.into(),
            line,
            kind,
        });
    }

    fn python(tree: Tree, src: &str, limit: usize) -> Option<Self> {
        if tree.root_node().has_error() {
            return None;
        }
        let mut out = Self {
            sites: Vec::new(),
            shadowed: 0,
            truncated: false,
        };
        let mut cursor = tree.walk();
        'walk: loop {
            let n = cursor.node();
            match n.kind() {
                "import_statement" => {
                    let mut fields = n.walk();
                    for item in n.children_by_field_name("name", &mut fields) {
                        let module = if item.kind() == "aliased_import" {
                            item.child_by_field_name("name")?
                        } else {
                            item
                        };
                        out.record(module, src, "import", item.start_position().row + 1, limit);
                    }
                }
                "import_from_statement" => {
                    let module = n.child_by_field_name("module_name")?;
                    out.record(module, src, "from", n.start_position().row + 1, limit);
                }
                _ => {}
            }
            if cursor.goto_first_child() {
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    break 'walk;
                }
            }
        }
        Some(out)
    }
}

pub(crate) fn extract(tree: Tree, path: &str, src: &str, limit: usize) -> Option<Syntax> {
    if path.ends_with(".py") {
        Syntax::python(tree, src, limit)
    } else {
        super::ts_receiver::module_sites::extract(tree, path, src, limit)
    }
}
