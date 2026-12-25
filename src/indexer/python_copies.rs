//! Positive evidence for a read-only, unconditional receiver copy. Do not
//! promote the may-alias links used to invalidate indirect writes.
use super::{field, text, HashSet, Node, Scope};

pub(super) struct CopyBinding<'s> {
    alias: &'s str,
    source: &'s str,
    annotation: Option<&'s str>,
    at: usize,
}

impl<'s> Scope<'s> {
    // Only a direct local store inside the method body. Chained stores,
    // unpacking and control-flow joins have different evaluation rules.
    pub(super) fn record_copy(
        &mut self,
        body: Node<'_>,
        n: Node<'_>,
        lhs: Node<'_>,
        s: &'s str,
    ) -> bool {
        let Some(copies) = &mut self.copies else {
            return false;
        };
        if lhs.kind() != "identifier" || n.parent().and_then(|p| p.parent()) != Some(body) {
            return false;
        }
        let Some(rhs) = n.child_by_field_name("right") else {
            return false;
        };
        let v = super::mutations::ungroup(rhs);
        if v.kind() != "identifier" {
            return false;
        }
        copies.push(CopyBinding {
            alias: text(lhs, s),
            source: text(v, s),
            annotation: field(n, "type", s),
            at: n.end_byte(),
        });
        true
    }
    pub(super) fn resolve_copies(&mut self) {
        let Some(mut copies) = self.copies.take().filter(|c| !c.is_empty()) else {
            return;
        };
        let mut assigned = HashSet::new();
        let mutated: HashSet<_> = self.mutations.iter().map(|(name, _)| *name).collect();
        for c in &copies {
            if !assigned.insert(c.alias)
                || self.names.contains_key(c.alias)
                || self.with_aliases.contains_key(c.alias)
            {
                self.invalid.insert(c.alias);
            }
        }
        copies.sort_unstable_by_key(|c| c.at);
        for c in copies {
            let Some(&(class, from, original)) = self.names.get(c.source) else {
                self.invalid.insert(c.alias);
                continue;
            };
            if from >= c.at
                || self.invalid.contains(c.source)
                || self.invalid.contains(c.alias)
                || self.with_aliases.contains_key(c.source)
                || c.annotation.is_some_and(|a| a != class)
                || mutated.contains(c.source)
                || mutated.contains(c.alias)
            {
                self.invalid.insert(c.alias);
                continue;
            }
            let kind = match original {
                "python_constructor" | "python_constructor_alias" => "python_constructor_alias",
                "python_self" | "python_self_alias" => "python_self_alias",
                "python_annotation" | "python_annotation_alias" => "python_annotation_alias",
                "python_forward_annotation" | "python_forward_annotation_alias" => {
                    "python_forward_annotation_alias"
                }
                "python_type_checking" | "python_type_checking_alias" => {
                    "python_type_checking_alias"
                }
                _ => {
                    self.invalid.insert(c.alias);
                    continue;
                }
            };
            self.bind(c.alias, class, c.at, kind);
        }
    }
}
