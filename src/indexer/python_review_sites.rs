//! Review only. A spelling on the current instance can still dispatch
//! elsewhere. Require an ordinary first self parameter and reject definite
//! rebinding and stores before showing even a conditional source excerpt.
use super::*;

/// Map each eligible method offset to names visibly written through self.
/// Missing methods cannot participate in the review. Treat writes in any
/// method as relevant, even if it is not in the requested sequence.
pub(crate) fn blocked<'s>(
    root: Node<'_>,
    class: Node<'_>,
    source: &'s str,
    owner: &str,
) -> Option<(HashSet<usize>, HashSet<&'s str>)> {
    let mut blocked = HashSet::new();
    let mut allowed = HashSet::new();
    let mut module = Scope::default();
    module.collect(root, source);
    for &(base, key) in &module.mutations {
        if base == owner {
            blocked.insert(key);
        }
    }
    let mut body = Scope::default();
    for m in kids(class.child_by_field_name("body")?) {
        let func = if m.kind() == "decorated_definition" {
            m.child_by_field_name("definition")?
        } else {
            m
        };
        if func.kind() != "function_definition" {
            body.collect(func, source);
            continue;
        }
        let mut scope = Scope::default();
        scope.collect(func.child_by_field_name("body")?, source);
        for &(base, key) in &scope.mutations {
            if base == "self" || base == owner {
                blocked.insert(key);
            }
        }
        if matches!(
            field(func, "name", source),
            Some("__getattribute__" | "__setattr__")
        ) {
            return None;
        }
        if m == func
            && first_self(func, source)
            && !scope.dynamic
            && !scope.invalid.contains("self")
            && !scope.names.contains_key("self")
            && !scope.with_aliases.contains_key("self")
        {
            allowed.insert(func.start_byte());
        }
    }
    blocked.extend(body.names.into_keys());
    blocked.extend(body.invalid);
    blocked.extend(body.with_aliases.into_keys());
    (!body.dynamic && !blocked.contains("*")).then_some((allowed, blocked))
}
