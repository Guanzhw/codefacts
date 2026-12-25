//! Extra constraints for assignments to an explicitly typed receiver or
//! result. Never infer a new type from a variable's latest assignment.
//! Record what must still hold when a different file is re-indexed.
use super::{binds, children, one, text, ty, Node, Step, Syntax, Update, Write};

fn pointer(t: Node<'_>) -> bool {
    t.kind() == "pointer_type"
}
fn parameter<'a>(scope: Node<'a>, list: &str, name: &str, src: &[u8]) -> Option<Node<'a>> {
    let params = scope.child_by_field_name(list)?;
    if params.kind() != "parameter_list" {
        return None;
    }
    let p = one(children(params).filter(|p| binds(*p, name, src)))?;
    if p.kind() != "parameter_declaration" {
        return None;
    }
    p.child_by_field_name("type")
}

// Revisit only the already bounded writes. A closure cannot justify the
// value of a captured variable, even if its assignment precedes the call.
fn assignment<'a>(scope: Node<'a>, write: &Write) -> Option<Node<'a>> {
    if write.enclosing != scope.start_byte() {
        return None;
    }
    let mut n = scope.named_descendant_for_byte_range(write.position, write.position + 1)?;
    while n.start_byte() == write.position && n.kind() != "assignment_statement" {
        n = n.parent()?;
    }
    (n.kind() == "assignment_statement" && n.start_byte() == write.position).then_some(n)
}

impl Syntax<'_> {
    fn unique_name(&self, name: &str) -> Option<()> {
        if self.cache.indirect_write
            || self.cache.repeated.contains(name)
            || self.cache.definitions.get(name)?.len() != 1
        {
            return None;
        }
        Some(())
    }

    // Keep the narrow old fluent-rule path for receivers updated solely
    // via their own methods. For a handoff every source must be proven.
    pub(super) fn receiver_updates(
        &mut self,
        scope: Node<'_>,
        name: &str,
        t: Node<'_>,
    ) -> Option<()> {
        let writes = self.cache.writes.get(name)?;
        if writes
            .iter()
            .all(|w| matches!(w.update, Some(Update::Method(..))))
        {
            return self.validate_updates(name, &scope.byte_range(), None);
        }
        let src = self.src;
        let expected = ty(t, src)?;
        self.unique_name(name)?;
        if writes.len() > 8 {
            return None;
        }
        for w in writes {
            let stmt = assignment(scope, w)?;
            match w.update.as_ref() {
                Some(Update::Method(method, count)) => {
                    self.steps
                        .push(Step::Returns(None, method.clone(), *count, pointer(t)));
                }
                Some(Update::OtherReceiver(alias, method, 1)) => {
                    self.unique_name(alias)?;
                    if self.cache.writes.contains_key(alias) {
                        return None;
                    }
                    // Only the immutable direct copy "p := receiver".
                    let id = self.cache.definitions.get(alias)?.first()?.0;
                    let body = scope.child_by_field_name("body")?;
                    let init = children(body).find(|n| n.id() == id)?;
                    if init.kind() != "short_var_declaration"
                        || init.end_byte() > w.position
                        || one(children(init.child_by_field_name("left")?)).is_none()
                    {
                        return None;
                    }
                    let rhs = one(children(init.child_by_field_name("right")?))?;
                    if rhs.kind() != "identifier" || text(rhs, src) != name {
                        return None;
                    }
                    self.steps
                        .push(Step::Returns(None, method.clone(), 1, pointer(t)));
                }
                None => {
                    if stmt.child_by_field_name("operator")?.kind() != "="
                        || one(children(stmt.child_by_field_name("left")?)).is_none()
                    {
                        return None;
                    }
                    let rhs = one(children(stmt.child_by_field_name("right")?))?;
                    match rhs.kind() {
                        "identifier" => self.copy_source(scope, stmt, name, t, text(rhs, src))?,
                        "index_expression" => {
                            let sel = rhs.child_by_field_name("operand")?;
                            if sel.kind() != "selector_expression"
                                || text(sel.child_by_field_name("operand")?, src) != name
                            {
                                return None;
                            }
                            let field = text(sel.child_by_field_name("field")?, src);
                            self.steps.push(Step::SameChild(field.into(), pointer(t)));
                        }
                        _ => return None,
                    }
                }
                _ => return None,
            }
        }
        // There is no third-party type lookup by spelling on this path.
        if self.cache.imports.as_ref()?.contains(expected) {
            return None;
        }
        Some(())
    }

    fn copy_source(
        &mut self,
        scope: Node<'_>,
        stmt: Node<'_>,
        receiver: &str,
        t: Node<'_>,
        peer: &str,
    ) -> Option<()> {
        let src = self.src;
        if peer == receiver || peer == "_" {
            return None;
        }
        if let Some(other) = parameter(scope, "parameters", peer, src)
            .or_else(|| parameter(scope, "result", peer, src))
        {
            self.unique_name(peer)?;
            if text(other, src) != text(t, src) {
                return None;
            }
            if let Some(writes) = self.cache.writes.get(peer) {
                if writes.len() > 8 || self.steps.len() + writes.len() > 16 {
                    return None;
                }
                for w in writes {
                    let Update::OtherReceiver(obj, m, n) = w.update.as_ref()? else {
                        return None;
                    };
                    if w.enclosing != scope.start_byte() || obj != receiver {
                        return None;
                    }
                    self.steps
                        .push(Step::Returns(None, m.clone(), *n, pointer(t)));
                }
            }
            return Some(());
        }

        // Siblings may each have their own "child := &Node{...}".
        // A declaration in a different block provides no such evidence.
        if stmt.parent()?.kind() != "block" {
            return None;
        }
        if let Some(writes) = self.cache.writes.get(peer) {
            if writes.len() > 8 {
                return None;
            }
            for w in writes {
                let written = assignment(scope, w)?;
                if one(children(written.child_by_field_name("left")?)).is_none()
                    || written.child_by_field_name("operator")?.kind() != "="
                    || !super::super::literal_assignment(written, t, src)
                {
                    return None;
                }
            }
        }
        let mut prev = stmt.prev_named_sibling();
        while let Some(v) = prev {
            if v.kind() == "labeled_statement" {
                return None;
            }
            if v.kind() == "short_var_declaration"
                && children(v.child_by_field_name("left")?).any(|x| text(x, src) == peer)
            {
                if one(children(v.child_by_field_name("left")?)).is_none()
                    || !super::super::literal_assignment(v, t, src)
                {
                    return None;
                }
                return Some(());
            }
            prev = v.prev_named_sibling();
        }
        None
    }

    // The declared type of a named result must agree with a single
    // dominating assignment. Do not project the result of a later write.
    fn initialization<'a>(
        &self,
        scope: Node<'a>,
        name: &str,
        before: usize,
    ) -> Option<(&Update, usize)> {
        self.unique_name(name)?;
        let [w] = self.cache.writes.get(name)?.as_slice() else {
            return None;
        };
        let stmt = assignment(scope, w)?;
        if stmt.parent()? != scope.child_by_field_name("body")? || stmt.end_byte() > before {
            return None;
        }
        Some((w.update.as_ref()?, w.position))
    }

    fn factory(&self, t: Node<'_>, f: &str) -> Option<Step> {
        let base = ty(t, self.src)?;
        let imports = self.cache.imports.as_ref()?;
        if [base, f]
            .iter()
            .any(|n| *n == "_" || imports.contains(*n) || self.cache.names.contains(*n))
            || matches!(f, "make" | "new")
        {
            return None;
        }
        Some(Step::FactoryReturns(f.into(), base.into(), pointer(t)))
    }

    pub(super) fn result_update(
        &mut self,
        scope: Node<'_>,
        id: Node<'_>,
        name: &str,
        t: Node<'_>,
    ) -> Option<()> {
        ty(t, self.src)?;
        self.named(t, "go_named_result")?;
        // An unwritten value result already has its declared type on
        // entry. Don't infer an initialized pointer or an interface value.
        if !pointer(t) && !self.cache.writes.contains_key(name) {
            return self.unique_name(name);
        }
        let (assignment, pos) = self.initialization(scope, name, id.start_byte())?;
        match assignment {
            Update::Factory(f, 1) => {
                let step = self.factory(t, f)?;
                self.steps.push(step);
            }
            Update::OtherReceiver(peer, m, 1) => {
                self.unique_name(peer)?;
                let (base, guard) = if let Some(param) =
                    parameter(scope, "parameters", peer, self.src)
                {
                    if self.cache.writes.contains_key(peer) {
                        return None;
                    }
                    (ty(param, self.src)?, None)
                } else {
                    let second = parameter(scope, "result", peer, self.src)?;
                    let (Update::Factory(f, 1), _) = self.initialization(scope, peer, pos)? else {
                        return None;
                    };
                    (ty(second, self.src)?, Some(self.factory(second, f)?))
                };
                if self.cache.names.contains(base)
                    || self.cache.imports.as_ref()?.contains(base)
                    || base == "_"
                {
                    return None;
                }
                let step = Step::Returns(Some(base.into()), m.clone(), 1, pointer(t));
                self.steps.extend(guard);
                self.steps.push(step);
            }
            _ => return None,
        }
        Some(())
    }

    // A fresh loop alias of a typed receiver with one advancing step,
    // e.g. "for p := c; p != nil; p = p.Parent()". Other loops may reuse
    // the spelling. Only the update in this loop can prove the return.
    pub(super) fn loop_receiver(
        &mut self,
        scope: Node<'_>,
        header: Node<'_>,
        init: Node<'_>,
        name: &str,
    ) -> Option<()> {
        if self.cache.indirect_write || one(children(init.child_by_field_name("left")?)).is_none() {
            return None;
        }
        let rhs = one(children(init.child_by_field_name("right")?))?;
        let source = text(rhs, self.src);
        if rhs.kind() != "identifier"
            || source == name
            || source == "_"
            || self.cache.writes.contains_key(source)
        {
            return None;
        }
        self.unique_name(source)?;
        let mut outer = scope.parent()?;
        while !matches!(
            outer.kind(),
            "method_declaration" | "function_declaration" | "func_literal"
        ) {
            outer = outer.parent()?;
        }
        let t = parameter(outer, "receiver", source, self.src)
            .or_else(|| parameter(outer, "parameters", source, self.src))?;
        ty(t, self.src)?;
        let update = header.child_by_field_name("update")?;
        let w = one(self
            .cache
            .writes
            .get(name)?
            .iter()
            .filter(|w| scope.byte_range().contains(&w.position)))?;
        if w.position != update.start_byte() || w.enclosing != outer.start_byte() {
            return None;
        }
        let Update::Method(m, 1) = w.update.as_ref()? else {
            return None;
        };
        self.named(t, "go_loop_receiver")?;
        self.steps
            .push(Step::Returns(None, m.clone(), 1, pointer(t)));
        Some(())
    }
}
