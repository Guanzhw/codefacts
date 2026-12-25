//! Statically declared Python parameter types. Type-checking imports
//! never enter the runtime constructor, export, factory or base maps.
use super::{field, fields::unshadowed, kids, module_path, text, HashMap, HashSet, Node, Scope};

#[derive(Default)]
pub(super) struct Annotations<'s> {
    pub imports: HashMap<&'s str, (String, &'s str)>,
    future: bool,
}

// Only a bare identifier or a single unescaped quoted identifier. Reject
// unions, forward expressions, interpolation, attribute paths and generics.
fn simple(name: &str) -> Option<(&str, bool)> {
    let raw = name
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .or_else(|| name.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')));
    let id = raw.unwrap_or(name);
    (id.starts_with(|ch: char| ch == '_' || ch.is_alphabetic())
        && id.chars().all(|ch| ch == '_' || ch.is_alphanumeric()))
    .then_some((id, raw.is_some()))
}

impl<'s> Annotations<'s> {
    pub fn collect(path: &str, root: Node<'_>, s: &'s str) -> Self {
        if !s.contains("TYPE_CHECKING") {
            return Self::default();
        }
        let mut guard = None;
        let mut future = false;
        let mut imports = HashMap::new();
        let mut rest = Scope::default();
        for stmt in kids(root) {
            if stmt.kind() == "future_import_statement" {
                future |= kids(stmt).any(|item| text(item, s) == "annotations");
            }
            if stmt.kind() == "import_from_statement"
                && field(stmt, "module_name", s) == Some("typing")
            {
                let mut cursor = stmt.walk();
                let mut has_guard = false;
                for item in stmt.children_by_field_name("name", &mut cursor) {
                    if text(item, s) == "TYPE_CHECKING" {
                        if guard.replace(stmt.end_byte()).is_some() {
                            return Self::default();
                        }
                        has_guard = true;
                    } else {
                        rest.invalidate(item, s);
                    }
                }
                if kids(stmt).any(|item| item.kind() == "wildcard_import") {
                    return Self::default();
                }
                if has_guard {
                    continue;
                }
            }
            if stmt.kind() == "if_statement"
                && field(stmt, "condition", s) == Some("TYPE_CHECKING")
                && guard.is_some_and(|at| at <= stmt.start_byte())
                && stmt.child_by_field_name("alternative").is_none()
            {
                let Some(body) = stmt.child_by_field_name("consequence") else {
                    return Self::default();
                };
                for im in kids(body) {
                    if im.kind() != "import_from_statement"
                        || kids(im).any(|c| c.kind() == "wildcard_import")
                    {
                        return Self::default();
                    }
                    let Some(origin) =
                        field(im, "module_name", s).and_then(|m| module_path(path, m))
                    else {
                        return Self::default();
                    };
                    let mut cursor = im.walk();
                    for item in im.children_by_field_name("name", &mut cursor) {
                        let actual = field(item, "name", s).unwrap_or_else(|| text(item, s));
                        let local = field(item, "alias", s).unwrap_or(actual);
                        if local == "TYPE_CHECKING" {
                            return Self::default();
                        }
                        if imports.insert(local, (origin.clone(), actual)).is_some() {
                            rest.invalid.insert(local);
                        }
                    }
                }
                continue;
            }
            // Example code often repeats the same import under __main__.
            // Ignore only an identical binding. Retain the stricter absolute
            // locator so a duplicate module under src/ still prevents a match.
            if stmt.kind() == "if_statement"
                && matches!(
                    field(stmt, "condition", s),
                    Some("__name__ == \"__main__\"" | "__name__ == '__main__'")
                )
                && stmt.child_by_field_name("alternative").is_none()
            {
                let Some(body) = stmt.child_by_field_name("consequence") else {
                    return Self::default();
                };
                for item in kids(body) {
                    if item.kind() == "import_from_statement"
                        && !kids(item).any(|c| c.kind() == "wildcard_import")
                    {
                        let other =
                            field(item, "module_name", s).and_then(|m| module_path(path, m));
                        let mut cursor = item.walk();
                        for entry in item.children_by_field_name("name", &mut cursor) {
                            let actual = field(entry, "name", s).unwrap_or_else(|| text(entry, s));
                            let local = field(entry, "alias", s).unwrap_or(actual);
                            if let Some(((original, key), spelling)) =
                                imports.get_mut(local).zip(other.as_ref())
                            {
                                if actual == *key && same_import(original, spelling) {
                                    continue;
                                }
                            }
                            rest.invalid.insert(local);
                        }
                    } else {
                        rest.collect(item, s);
                    }
                }
                continue;
            }
            rest.collect(stmt, s);
        }
        if !unshadowed(&rest, "TYPE_CHECKING") {
            return Self::default();
        }
        imports.retain(|local, _| unshadowed(&rest, local));
        Self { imports, future }
    }

    pub fn parameter(&self, scope: &mut Scope<'s>, name: &'s str, ty: &'s str) {
        let Some((class, quoted)) = simple(ty) else {
            scope.invalid.insert(name);
            return;
        };
        if self.imports.contains_key(class) {
            if quoted || self.future {
                scope.bind(name, class, 0, "python_type_checking");
            } else {
                scope.invalid.insert(name);
            }
        } else if quoted {
            scope.bind(name, class, 0, "python_forward_annotation");
        } else {
            scope.bind(name, class, 0, "python_annotation");
        }
    }
}

fn same_import(original: &mut String, other: &str) -> bool {
    if original == other {
        return true;
    }
    if let Some(abs) = other.strip_prefix("import:") {
        if original.strip_prefix("relative:") == Some(abs) {
            *original = other.to_owned();
            return true;
        }
    }
    original
        .strip_prefix("import:")
        .is_some_and(|abs| other.strip_prefix("relative:") == Some(abs))
}

// A method annotation may refer to a class member or to a type
// parameter, even when a bare name also exists in the module.
fn type_names<'s>(n: Node<'_>, s: &'s str) -> HashSet<&'s str> {
    let mut names = HashSet::new();
    if let Some(params) = n.child_by_field_name("type_parameters") {
        let mut stack = vec![params];
        while let Some(p) = stack.pop() {
            if p.kind() == "identifier" {
                names.insert(text(p, s));
            }
            stack.extend(kids(p));
        }
    }
    names
}

pub(super) fn shadowed<'s>(
    func: Node<'_>,
    s: &'s str,
    ty: &str,
    local: &mut Option<HashSet<&'s str>>,
    cache: &mut HashMap<usize, HashSet<&'s str>>,
) -> bool {
    if local
        .get_or_insert_with(|| type_names(func, s))
        .contains(ty)
    {
        return true;
    }
    let Some(owner) = func
        .parent()
        .and_then(|p| p.parent())
        .filter(|n| n.kind() == "class_definition")
    else {
        return false;
    };
    cache
        .entry(owner.id())
        .or_insert_with(|| {
            let mut names = type_names(owner, s);
            if let Some(body) = owner.child_by_field_name("body") {
                let mut bindings = Scope::default();
                for item in kids(body) {
                    bindings.collect(item, s);
                }
                names.extend(bindings.invalid);
                names.extend(bindings.names.into_keys());
                names.extend(bindings.with_aliases.into_keys());
            }
            names
        })
        .contains(ty)
}
