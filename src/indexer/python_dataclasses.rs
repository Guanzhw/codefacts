//! A default dataclass preserves the input class and ordinary methods.
//! Never synthesize generated methods or treat an annotated instance
//! field as evidence for a method of the same name.
use super::{field, kids, text, HashSet, Node};

// For the module spelling, accept a single direct import and prove
// that every other use is as a decorator or a field constructor.
// Aliases, writes, escapes, and later shadowing all invalidate it.
pub(super) fn module_import(root: Node<'_>, source: &str) -> Option<usize> {
    if !source.contains("@dataclasses.dataclass") {
        return None;
    }
    let mut at = None;
    let mut pending = Vec::new();
    for stmt in kids(root) {
        if stmt.kind() == "import_statement" && text(stmt, source) == "import dataclasses" {
            if at.replace(stmt.end_byte()).is_some() {
                return None;
            }
        } else {
            pending.push(stmt);
        }
    }
    let at = at?;
    while let Some(n) = pending.pop() {
        if n.kind() == "identifier" && text(n, source) == "dataclasses" {
            let attr = n.parent()?;
            let ctx = attr.parent()?;
            if !(attr.kind() == "attribute"
                && ((ctx.kind() == "decorator" && text(attr, source) == "dataclasses.dataclass")
                    || (ctx.kind() == "call"
                        && ctx.child_by_field_name("function") == Some(attr)
                        && (text(attr, source) == "dataclasses.field"
                            // Other classes can use options while this one stays bare.
                            || (text(attr,source)=="dataclasses.dataclass"
                                && ctx.parent().is_some_and(|parent| parent.kind()=="decorator"))))))
            {
                return None;
            }
        }
        pending.extend(kids(n));
    }
    Some(at)
}

fn simple_default(value: Node<'_>) -> bool {
    matches!(
        value.kind(),
        "none" | "true" | "false" | "integer" | "float" | "string"
    ) && !kids(value).any(|child| child.kind() == "interpolation")
}

fn field_spec(value: Node<'_>, source: &str) -> bool {
    if value.kind() != "call" || field(value, "function", source) != Some("dataclasses.field") {
        return false;
    }
    let Some(args) = value.child_by_field_name("arguments") else {
        return false;
    };
    let mut options = HashSet::new();
    kids(args).all(|arg| {
        let (Some(key), Some(v)) = (field(arg, "name", source), arg.child_by_field_name("value"))
        else {
            return false;
        };
        arg.kind() == "keyword_argument"
            && options.insert(key)
            && match key {
                "init" | "repr" | "compare" => matches!(v.kind(), "true" | "false"),
                "default_factory" => {
                    !options.contains("default")
                        && matches!(text(v, source), "dict" | "list" | "set")
                }
                "default" => !options.contains("default_factory") && simple_default(v),
                _ => false,
            }
    })
}

pub(super) fn ordinary_slots(class: Node<'_>, source: &str, qualified: bool) -> bool {
    let Some(body) = class.child_by_field_name("body") else {
        return false;
    };
    let mut names = HashSet::new();
    kids(body).all(|stmt| {
        let binding = match stmt.kind() {
            "function_definition" => field(stmt, "name", source),
            "decorated_definition" => {
                let Some(f) = stmt.child_by_field_name("definition") else {
                    return false;
                };
                if f.kind() != "function_definition"
                    || !kids(stmt)
                        .map(|n| text(n, source))
                        .eq(["@property", text(f, source)])
                {
                    return false;
                }
                // Its body is checked with the ordinary receiver write
                // barriers. The descriptor itself cannot be a method.
                field(f, "name", source)
            }
            "expression_statement" => {
                let Some(n) = stmt.named_child(0) else {
                    return false;
                };
                if n.kind() == "string" {
                    return true;
                }
                if n.kind() != "assignment"
                    || n.child_by_field_name("type").is_none()
                    || n.child_by_field_name("right").is_some_and(|v| {
                        !(simple_default(v) || (qualified && field_spec(v, source)))
                    })
                {
                    return false;
                }
                n.child_by_field_name("left")
                    .filter(|id| id.kind() == "identifier")
                    .map(|id| text(id, source))
            }
            _ => return false,
        };
        binding.is_some_and(|name| {
            !name.starts_with("__")
                && !matches!(name, "property" | "dataclasses" | "dict" | "list" | "set")
                && names.insert(name)
        })
    })
}
