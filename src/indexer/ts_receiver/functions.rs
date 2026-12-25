//! A bare imported function and a method with the same spelling have
//! different bindings. Prove both ends independently so a changed export
//! can invalidate a call without reparsing the importer.
use super::{
    common_keys, has, named, relative_module, text, CodeNode, File, HashMap, Node, NodeKind,
};

// CommonJS interop for a single, literal top-level module.exports object.
// Any other use of module/exports can replace or shadow that assignment.
// Reject spreads, computed keys and duplicate names, even unrelated ones.
fn commonjs<'a>(root: Node<'a>, s: &'a str) -> Option<HashMap<&'a str, Node<'a>>> {
    let mut selected = HashMap::new();
    for stmt in named(root).filter(|n| n.kind() == "expression_statement") {
        let expr = stmt.named_child(0)?;
        if expr.kind() != "assignment_expression" {
            continue;
        }
        let lhs = expr.child_by_field_name("left")?;
        if lhs.kind() != "member_expression" || text(lhs, s) != "module.exports" {
            continue;
        }
        let obj = expr.child_by_field_name("right")?;
        if obj.kind() != "object" {
            return None;
        }
        let mut keys = std::collections::HashSet::new();
        for item in named(obj).filter(|n| n.kind() != "comment") {
            let key = match item.kind() {
                "shorthand_property_identifier" => {
                    selected.insert(text(item, s), item);
                    item
                }
                "pair" => item
                    .child_by_field_name("key")
                    .filter(|n| n.kind() == "property_identifier")?,
                _ => return None,
            };
            if !keys.insert(text(key, s)) {
                return None;
            }
        }
    }
    (!selected.is_empty()).then_some(selected)
}

fn parameter_scope<'tree>(mut id: Node<'tree>, mut parent: Node<'tree>) -> Option<Node<'tree>> {
    loop {
        match parent.kind() {
            "optional_parameter" | "required_parameter"
                if parent.child_by_field_name("pattern") == Some(id) => {}
            "formal_parameters" => return parent.parent(),
            "arrow_function" if parent.child_by_field_name("parameter") == Some(id) => {
                return Some(parent)
            }
            "assignment_pattern" | "object_assignment_pattern"
                if parent.child_by_field_name("left") == Some(id) => {}
            "pair_pattern" if parent.child_by_field_name("value") == Some(id) => (),
            "object_pattern" | "array_pattern" | "rest_pattern" => (),
            _ => return None,
        }
        id = parent;
        parent = id.parent()?;
    }
}

impl File {
    pub(super) fn collect_functions(
        &mut self,
        root: Node<'_>,
        path: &str,
        s: &str,
        nodes: &[CodeNode],
    ) {
        if path.ends_with(".d.ts") {
            return;
        }
        let mut locals = HashMap::new();
        let mut declarations = HashMap::new();
        let mut imports = HashMap::new();
        let mut destructured = HashMap::new();
        let mut indirect = super::HashSet::new();
        let mut shadow_require = false;
        let single = path.ends_with(".js")
            && s.matches("module").count() == 1
            && s.matches("exports").count() == 1;
        let common = single
            .then(|| commonjs(root, s))
            .flatten()
            .unwrap_or_default();
        let common_default = single
            .then(|| super::bare::common_default(root, s))
            .flatten();
        for statement in named(root) {
            if (statement.kind() == "lexical_declaration" && has(statement, &["const"]))
                || statement.kind() == "variable_declaration"
            {
                for call in named(statement).filter_map(|v| v.child_by_field_name("value")) {
                    let Some(module) = common_keys::spec(call, s)
                        .and_then(|spec| common_keys::path_for(path, spec))
                    else {
                        continue;
                    };
                    if let Some(keys) = common_keys::destructured(call) {
                        for key in named(keys) {
                            destructured.insert(text(key, s), key);
                            self.destructured
                                .insert(text(key, s).into(), module.clone());
                        }
                    } else if let Some(id) = call
                        .parent()
                        .and_then(|v| v.child_by_field_name("name"))
                        .filter(|id| id.kind() == "identifier")
                    {
                        let key = text(id, s);
                        imports.insert(key, (id, Some(module)));
                        self.defaults.insert(key.into(), "require");
                    }
                }
            }
            let exported = statement.kind() == "export_statement";
            let decl = if exported {
                statement.child_by_field_name("declaration")
            } else {
                Some(statement)
            };
            if let Some((f, name)) = decl.and_then(|f| super::bare::local_name(f).map(|n| (f, n))) {
                let start = if f.kind() == "lexical_declaration" {
                    name.parent().unwrap().start_position()
                } else {
                    f.start_position()
                };
                locals.insert(text(name, s), (name, start));
                if (exported && !has(statement, &["default"])) || common.contains_key(text(name, s))
                {
                    declarations.insert(text(name, s), (name, start));
                }
            }
            match statement.kind() {
                "export_statement" if !has(statement, &["default"]) => {
                    if statement.child_by_field_name("source").is_some()
                        || named(statement).any(|n| n.kind() == "export_clause")
                    {
                        self.declarations.reexports = true;
                        self.declarations.forward(statement, path, s);
                    }
                    // A separate export list can expose an already checked
                    // local declaration. Type-only and renamed exports
                    // are not evidence for the original local spelling.
                    if statement.child_by_field_name("source").is_none()
                        && !has(statement, &["type"])
                    {
                        for item in named(statement)
                            .filter(|n| n.kind() == "export_clause")
                            .flat_map(named)
                        {
                            if item.kind() == "export_specifier"
                                && !has(item, &["type"])
                                && item.child_by_field_name("alias").is_none()
                            {
                                if let Some(id) = item
                                    .child_by_field_name("name")
                                    .filter(|n| n.kind() == "identifier")
                                {
                                    indirect.insert(text(id, s));
                                }
                            }
                        }
                    }
                    if let Some(f) = decl {
                        self.declarations.exported_alias(f, s, nodes);
                    }
                }
                "import_statement" => {
                    let Some(source) = statement.child_by_field_name("source") else {
                        continue;
                    };
                    let spec = text(source, s);
                    let Some(spec) = spec.get(1..spec.len().saturating_sub(1)) else {
                        continue;
                    };
                    // Keep unaliased package imports as review hints. They
                    // must never use the global unique-function fallback.
                    let module = relative_module(path, spec).or_else(|| {
                        // Dotted basenames (e.g. a.spec.ts) need not use a
                        // runtime extension. Keep explicit suffixes intact.
                        if super::javascript(path)
                            || spec.ends_with(".js")
                            || !spec.rsplit('/').next()?.contains('.')
                            || spec.ends_with(".d.ts")
                            || spec.ends_with("/..")
                            || spec.ends_with("/.")
                        {
                            return None;
                        }
                        let qualified = format!("{spec}.ts");
                        let explicit = relative_module(path, &qualified)?;
                        Some(explicit.strip_suffix(".ts")?.to_owned())
                    });
                    for id in named(statement)
                        .filter(|n| n.kind() == "import_clause")
                        .flat_map(named)
                        .filter(|n| n.kind() == "identifier")
                    {
                        let key = text(id, s);
                        imports.insert(
                            key,
                            (id, module.clone().filter(|_| !has(statement, &["type"]))),
                        );
                        self.defaults.insert(key.into(), "esm");
                    }
                    for item in named(statement)
                        .filter(|n| n.kind() == "import_clause")
                        .flat_map(named)
                        .filter(|n| n.kind() == "named_imports")
                        .flat_map(named)
                    {
                        let Some(name) = item.child_by_field_name("name") else {
                            continue;
                        };
                        let local = item.child_by_field_name("alias").unwrap_or(name);
                        let key = text(local, s);
                        // Retain a veto even if no compatible target exists:
                        // the global unique-name fallback would otherwise
                        // confirm a different file or a shadowed parameter.
                        if !spec.starts_with("./")
                            && !spec.starts_with("../")
                            && local == name
                            && local.kind() == "identifier"
                            && !has(statement, &["type"])
                            && !has(item, &["type"])
                        {
                            self.package_imports.insert(key.to_owned());
                        }
                        let target = module.as_ref().filter(|_| {
                            name.kind() == "identifier"
                                && local.kind() == "identifier"
                                && !has(statement, &["type"])
                                && !has(item, &["type"])
                        });
                        if target.is_some() && local != name {
                            self.declarations
                                .aliases
                                .insert(key.to_owned(), text(name, s).to_owned());
                        }
                        imports.insert(key, (local, target.cloned()));
                    }
                }
                _ => (),
            }
        }
        let mut vetoes = Vec::new();
        let mut hidden = Vec::new();
        let mut calls = HashMap::<&str, Vec<(usize, Node)>>::new();
        let mut record_writes = super::records::Scan::new(root, s);
        for (n, parent) in super::with_parent(root) {
            shadow_require |= super::module_sites::shadows_require(n, s);
            if let Some(scan) = record_writes.as_mut() {
                scan.visit(n, s, path);
            }
            if n.kind() == "assignment_expression" {
                self.declarations.exported_slot(n, s, nodes);
            }
            if n.kind() == "with_statement" {
                declarations.clear();
                locals.clear();
                self.package_imports.clear();
                self.destructured.clear();
                for (_, stem) in imports.values_mut() {
                    *stem = None;
                }
                continue;
            }
            if !matches!(
                n.kind(),
                "identifier"
                    | "type_identifier"
                    | "shorthand_property_identifier"
                    | "shorthand_property_identifier_pattern"
            ) {
                continue;
            }
            let key = text(n, s);
            if key.contains('\\') || key == "eval" {
                declarations.clear();
                locals.clear();
                self.package_imports.clear();
                self.destructured.clear();
                for (_, stem) in imports.values_mut() {
                    *stem = None;
                }
                continue;
            }
            if common.get(key) == Some(&n) {
                continue;
            }
            let Some(parent) = parent else { continue };
            if parent.kind() == "call_expression"
                && parent.child_by_field_name("function") == Some(n)
            {
                calls.entry(key).or_default().push((n.start_byte(), n));
                continue;
            }
            // Parameter shadows also veto the global spelling fallback.
            // Record them even if no declaration is indexed yet.
            if let Some(scope) = parameter_scope(n, parent) {
                hidden.push((key, scope.byte_range()));
                continue;
            }
            if !imports.contains_key(key)
                && !declarations.contains_key(key)
                && !locals.contains_key(key)
                && !self.destructured.contains_key(key)
            {
                continue;
            }
            // Block-scoped locals do not hide calls in other blocks.
            // A for-loop initializer has a narrower scope than the
            // surrounding block, so require an ordinary statement here.
            if parent.kind() == "variable_declarator"
                && parent.child_by_field_name("name") == Some(n)
            {
                if let Some(block) = parent
                    .parent()
                    .filter(|d| d.kind() == "lexical_declaration")
                    .and_then(|d| d.parent())
                    .filter(|b| b.kind() == "statement_block")
                {
                    hidden.push((key, block.byte_range()));
                    continue;
                }
            }
            if n.kind() == "type_identifier" && !super::constructors::value_binding(n) {
                continue;
            }
            // Closed use set. Other occurrences may be shadowing bindings,
            // destructuring or writes. A member property is not a bare use.
            if match parent.kind() {
                "arguments" | "return_statement" | "binary_expression" | "ternary_expression"
                | "unary_expression" | "type_query" | "export_specifier" => true,
                "arrow_function" => parent.child_by_field_name("body") == Some(n),
                "export_statement" | "pair" => parent.child_by_field_name("value") == Some(n),
                "object" => n.kind() == "shorthand_property_identifier",
                "import_specifier" => parent.child_by_field_name("alias").is_some_and(|a| a != n),
                "spread_element" => true,
                "array" => true,
                "variable_declarator" => parent.child_by_field_name("value") == Some(n),
                "assignment_expression" => parent.child_by_field_name("right") == Some(n),
                "parenthesized_expression" => parent.parent().is_some_and(|g| {
                    matches!(
                        g.kind(),
                        "if_statement" | "while_statement" | "ternary_expression"
                    )
                }),
                "function_type" | "type_predicate" => true,
                "function_signature" => {
                    parent.child_by_field_name("name") == Some(n)
                        && parent.parent().is_some_and(|e| {
                            e.kind() == "export_statement" && e.parent() == Some(root)
                        })
                }
                "member_expression" => parent.child_by_field_name("object") == Some(n),
                _ => false,
            } {
                continue;
            }
            vetoes.push((key, n));
        }
        // Calls inside a known shadow have already been excluded. A write in
        // that scope mutates the shadow, not the same-named outer value.
        // Sort/merge ranges to avoid quadratic work on nested functions.
        let mut scopes: HashMap<&str, Vec<std::ops::Range<usize>>> = HashMap::new();
        for (key, span) in &hidden {
            scopes.entry(key).or_default().push(span.clone());
        }
        for spans in scopes.values_mut() {
            spans.sort_unstable_by_key(|s| s.start);
            let mut end = 0;
            for r in spans.iter_mut() {
                end = end.max(r.end);
                r.end = end;
            }
        }
        for (key, n) in vetoes {
            if scopes.get(key).is_some_and(|spans| {
                let start = n.start_byte();
                let index = spans.partition_point(|s| s.start <= start);
                index > 0 && start < spans[index - 1].end
            }) {
                continue;
            }
            if let Some((local, stem)) = imports.get_mut(key) {
                if *local != n {
                    *stem = None;
                    self.package_imports.remove(key);
                }
            }
            if destructured.get(key) != Some(&n) {
                self.destructured.remove(key);
            }
            if locals.get(key).is_some_and(|(name, _)| *name != n) {
                locals.remove(key);
            }
            if declarations.get(key).is_some_and(|(name, _)| *name != n) {
                declarations.remove(key);
            }
        }
        if let Some(scan) = record_writes {
            scan.finish(&mut self.declarations.overrides.records);
        }
        for positions in calls.values_mut() {
            positions.sort_unstable_by_key(|(start, _)| *start);
        }
        for (key, span) in hidden {
            if let Some(sites) = calls.get(key) {
                let lo = sites.partition_point(|&(pos, _)| pos < span.start);
                let hi = sites.partition_point(|&(pos, _)| pos < span.end);
                if lo < hi {
                    self.hidden.entry(key.to_owned()).or_default().extend(
                        sites[lo..hi].iter().map(|&(_, n)| {
                            super::super::extractor::token_position(n, s.as_bytes())
                                .unwrap_or_else(|| (n.start_position().row + 1).to_string())
                        }),
                    );
                }
            }
        }
        if shadow_require {
            self.destructured.clear();
        }
        for (name, (_, mut stem)) in imports {
            if shadow_require && self.defaults.get(name) == Some(&"require") {
                stem = None;
            }
            self.functions.insert(name.to_string(), stem);
        }
        for node in nodes.iter().filter(|n| n.kind == NodeKind::Function) {
            if locals.get(node.name.as_str()).is_some_and(|(_, p)| {
                node.start_line == p.row as u32 + 1 && node.start_column == p.column as u32
            }) {
                let cjs = common_default == Some(node.name.as_str());
                if cjs || self.declarations.exports.is_default(node) {
                    self.declarations.default_function =
                        Some((node.name.clone(), node.id.clone(), cjs));
                }
                if indirect.contains(node.name.as_str())
                    && self
                        .declarations
                        .exports
                        .contains_declaration(&node.name, node)
                {
                    self.declarations
                        .functions
                        .insert(node.name.clone(), node.id.clone());
                }
                self.local_functions
                    .insert(node.name.clone(), node.id.clone());
            }
            if declarations.get(node.name.as_str()).is_some_and(|(_, p)| {
                node.start_line == p.row as u32 + 1 && node.start_column == p.column as u32
            }) {
                if common.contains_key(node.name.as_str()) {
                    self.declarations
                        .required
                        .insert(node.name.clone(), node.id.clone());
                }
                self.declarations
                    .functions
                    .insert(node.name.clone(), node.id.clone());
            }
        }
    }
}
