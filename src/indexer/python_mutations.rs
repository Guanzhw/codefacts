//! Conservative write barriers for Python receiver resolution.
//! Possible value flow is sufficient to *reject* a binding. Nothing in
//! this module is a proof that two objects are identical.
use super::{field, kids, text, HashMap, Node, Scope};

pub(super) fn ungroup(mut n: Node<'_>) -> Node<'_> {
    while n.kind() == "parenthesized_expression" {
        let mut children = kids(n);
        let Some(first) = children.next() else { break };
        if children.next().is_some() {
            break;
        }
        n = first;
    }
    n
}

fn dynamic_owner<'s>(n: Node<'_>, s: &'s str) -> Option<&'s str> {
    let n = ungroup(n);
    let owner = match n.kind() {
        "attribute" if matches!(field(n, "attribute", s)?, "__dict__" | "__class__") => {
            n.child_by_field_name("object")?
        }
        "call" if matches!(field(n, "function", s)?, "vars" | "type") => {
            n.child_by_field_name("arguments")?.named_child(0)?
        }
        _ => return None,
    };
    Some(text(ungroup(owner), s))
}

fn sources<'s>(node: Node<'_>, s: &'s str) -> Vec<&'s str> {
    let mut out = Vec::new();
    let mut pending = vec![node];
    while let Some(n) = pending.pop() {
        match n.kind() {
            "identifier" => out.push(text(n, s)),
            "parenthesized_expression"
            | "list"
            | "tuple"
            | "set"
            | "expression_list"
            | "boolean_operator"
            | "list_splat" => pending.extend(kids(n)),
            "conditional_expression" => pending.extend(kids(n).step_by(2)),
            "assignment" => pending.extend(n.child_by_field_name("right")),
            "named_expression" => pending.extend(n.child_by_field_name("value")),
            "attribute" | "call" => out.extend(dynamic_owner(n, s)),
            _ => {}
        }
    }
    out
}

impl<'s> Scope<'s> {
    pub(super) fn write_attribute(&mut self, n: Node<'_>, s: &'s str) {
        let Some(obj) = n.child_by_field_name("object").map(ungroup) else {
            return;
        };
        let Some(key) = field(n, "attribute", s) else {
            return;
        };
        self.mutations.insert((
            text(obj, s),
            if matches!(key, "__dict__" | "__class__") {
                "*"
            } else {
                key
            },
        ));
        if let Some(base) = dynamic_owner(obj, s) {
            self.mutations.insert((base, "*"));
        }
    }

    pub(super) fn write_subscript(&mut self, n: Node<'_>, s: &'s str) {
        if let Some(obj) = n.child_by_field_name("value").map(ungroup) {
            if let Some(base) = dynamic_owner(obj, s) {
                self.mutations.insert((base, "*"));
            } else if obj.kind() == "identifier" {
                self.mapping_writes.insert(text(obj, s));
            }
        }
    }

    pub(super) fn method_write(&mut self, func: Node<'_>, s: &'s str) {
        let Some(key) = field(func, "attribute", s) else {
            return;
        };
        let Some(obj) = func.child_by_field_name("object").map(ungroup) else {
            return;
        };
        match key {
            "__setattr__" | "__delattr__" => {
                self.mutations.insert((text(obj, s), "*"));
            }
            // Removing instance attributes cannot itself shadow a class
            // method. Only writes that can install a value need a barrier.
            "update" | "setdefault" | "__setitem__" | "__ior__" => {
                if let Some(base) = dynamic_owner(obj, s) {
                    self.mutations.insert((base, "*"));
                } else if obj.kind() == "identifier" {
                    self.mapping_writes.insert(text(obj, s));
                }
            }
            _ => {}
        }
    }

    pub(super) fn link_store(&mut self, n: Node<'_>, s: &'s str) {
        let Some((left, right)) = n
            .child_by_field_name("left")
            .or_else(|| n.child_by_field_name("name"))
            .zip(
                n.child_by_field_name("right")
                    .or_else(|| n.child_by_field_name("value")),
            )
        else {
            return;
        };
        // Follow a chained store via its adjacent target. Only a
        // non-trivial target needs the underlying value expression.
        let origins = if let Some(next) = right
            .child_by_field_name("left")
            .filter(|v| right.kind() == "assignment" && v.kind() == "identifier")
        {
            vec![text(next, s)]
        } else {
            sources(right, s)
        };
        if origins.is_empty() {
            return;
        }
        let mut pending = vec![left];
        let mut remaining = 128usize;
        while let Some(dst) = pending.pop() {
            match dst.kind() {
                "identifier" | "attribute" => {
                    let Some(limit) = remaining.checked_sub(origins.len()) else {
                        self.dynamic = true;
                        return;
                    };
                    remaining = limit;
                    self.aliases
                        .extend(origins.iter().map(|&origin| (text(dst, s), origin)));
                }
                "tuple_pattern" | "list_pattern" | "pattern_list" | "list_splat_pattern" => {
                    pending.extend(kids(dst))
                }
                _ => {}
            }
        }
    }

    // A helper defined inside a function can still replace a captured
    // method. Export only possible writes, never its calls or bindings.
    pub(super) fn captured_writes(&mut self, n: Node<'_>, s: &'s str, depth: u8) {
        let Some(body) = n.child_by_field_name("body") else {
            return;
        };
        if depth >= 12 {
            self.dynamic = true;
            return;
        }
        let mut inner = Self::default();
        inner.walk_scope(body, s, None, depth + 1);
        let mut params = Vec::new();
        if let Some(args) = n.child_by_field_name("parameters") {
            for p in kids(args) {
                if p.kind() == "identifier" {
                    params.push(text(p, s));
                }
            }
        }
        for (obj, key) in inner.mutations {
            if !params.contains(&obj) {
                self.mutations.insert((obj, key));
            }
        }
        self.mapping_writes.extend(
            inner
                .mapping_writes
                .into_iter()
                .filter(|obj| !params.contains(obj)),
        );
        for name in kids(body)
            .filter(|item| item.kind() == "nonlocal_statement")
            .flat_map(kids)
        {
            self.invalid.insert(text(name, s));
        }
    }

    // Work backwards from actual stores. Keep the member name across links
    // so an unrelated attribute on an alias does not invalidate a call.
    pub(super) fn propagate_writes(&mut self) {
        if self.aliases.is_empty() || (self.mutations.is_empty() && self.mapping_writes.is_empty())
        {
            return;
        }
        let mut reverse: HashMap<_, Vec<_>> = HashMap::new();
        for &(alias, source) in &self.aliases {
            reverse.entry(alias).or_default().push(source);
            if self.mapping_writes.contains(alias) {
                self.mutations.insert((alias, "*"));
            }
        }
        let mut queue: Vec<_> = self.mutations.iter().copied().collect();
        let mut budget = self.aliases.len().saturating_mul(8).max(256);
        while let Some((alias, field)) = queue.pop() {
            if let Some(sources) = reverse.get(alias) {
                for &origin in sources {
                    if budget == 0 {
                        self.dynamic = true;
                        return;
                    }
                    budget -= 1;
                    if self.mutations.insert((origin, field)) {
                        queue.push((origin, field));
                    }
                }
            }
        }
    }
}
