//! Go method selection. Same-file receivers have local syntax proofs.
//! Local factory calls store only their spelling, for package-wide rebinding.
mod local;
pub(super) use local::{Cache, Packages};
use std::collections::HashMap;

use crate::types::{CodeEdge, CodeNode, NodeKind};
use tree_sitter::{Node, Point};

pub(super) fn annotate(
    call: Node<'_>,
    caller: Option<&CodeNode>,
    candidates: &[&CodeNode],
    metadata: &mut HashMap<String, String>,
    source: &[u8],
    cache: &mut Cache,
) {
    let Some(caller) = caller else {
        // Package initializers can have a file endpoint. They may carry
        // call evidence but never invent a caller symbol.
        if !metadata.contains_key("go_import") {
            local::annotate(call, metadata, source, cache);
        }
        return;
    };
    if let Some((target, proof)) = resolve(call, caller, candidates, source, cache) {
        metadata.insert("receiver_hint".into(), proof.into());
        metadata.insert("go_receiver_target".into(), target.id.clone());
    } else if let Some((factory, count)) = factory_call(call, source, cache) {
        metadata.insert("receiver_hint".into(), "go_factory".into());
        metadata.insert("go_factory".into(), factory.into());
        metadata.insert("go_arity".into(), count.to_string());
    }
    if !metadata.contains_key("go_receiver_target") && !metadata.contains_key("go_import") {
        local::annotate(call, metadata, source, cache);
    }
}

pub(super) fn bound_target<'a>(
    edge: &CodeEdge,
    candidates: &[&'a CodeNode],
    declarations: &HashMap<String, Declarations>,
    packages: &Packages<'_>,
    _inputs: &super::go_fields::Inputs,
) -> Option<&'a CodeNode> {
    let meta = edge.metadata.as_ref()?;
    if let Some(target) = local::select(edge, candidates, declarations, packages) {
        return Some(target);
    }
    if let Some(factory) = meta.get("go_factory") {
        let arity = meta.get("go_arity")?.parse::<usize>().ok()?;
        let file = &edge.file_path;
        let pkg = &declarations.get(file)?.package;
        if pkg.is_empty() || !eligible_file(file) {
            return None;
        }
        let visible = |path: &str| {
            std::path::Path::new(path).parent() == std::path::Path::new(file).parent()
                && (!path.ends_with("_test.go") || file.ends_with("_test.go"))
        };
        let peers = declarations
            .iter()
            .filter(|(p, d)| visible(p) && d.package == *pkg);
        let mut defs = peers
            .clone()
            .flat_map(|(p, d)| d.factories.iter().map(move |f| (p, f)))
            .filter(|(_, f)| f.0 == *factory);
        let (path, (_, owner, n)) = defs.next()?;
        if defs.next().is_some() || !eligible_file(path) || owner.is_empty() || arity != *n {
            return None;
        }
        let mut owners = peers
            .flat_map(|(path, d)| d.structs.iter().map(move |name| (path, name)))
            .filter(|(_, n)| *n == owner);
        let (definition, _) = owners.next()?;
        if (!path.ends_with("_test.go") && definition.ends_with("_test.go"))
            || !eligible_file(definition)
            || owners.next().is_some()
        {
            return None;
        }
        let mut methods = candidates.iter().copied().filter(|m| {
            m.kind == NodeKind::Method
                && visible(&m.file_path)
                && declarations
                    .get(&m.file_path)
                    .is_some_and(|d| d.declares_method(pkg, owner, &m.name, m.start_line))
        });
        let selected = methods.next()?;
        return (methods.next().is_none() && eligible_file(&selected.file_path))
            .then_some(selected);
    }
    let id = meta.get("go_receiver_target")?;
    candidates
        .iter()
        .copied()
        .find(|n| n.kind == NodeKind::Method && n.file_path == edge.file_path && n.id == *id)
}

fn resolve<'a>(
    call: Node<'_>,
    caller: &CodeNode,
    candidates: &[&'a CodeNode],
    source: &[u8],
    cache: &Cache,
) -> Option<(&'a CodeNode, &'static str)> {
    let object = call
        .child_by_field_name("function")?
        .child_by_field_name("operand")?;
    if object.kind() != "identifier" {
        return None;
    }
    let name = object.utf8_text(source).ok()?;
    if name == "_" {
        return None;
    }
    let mut decl = call.parent()?;
    while !matches!(decl.kind(), "method_declaration" | "function_declaration") {
        if decl.kind() == "func_literal" {
            return None;
        }
        decl = decl.parent()?;
    }
    let root = decl.parent()?;
    if root.kind() != "source_file" || root.has_error() {
        return None;
    }
    let is_method = decl.kind() == "method_declaration";
    let list = decl.child_by_field_name(if is_method { "receiver" } else { "result" })?;
    if list.kind() != "parameter_list" {
        return None;
    }
    let arg = list.named_children(&mut list.walk()).find(|n| {
        n.kind() == "parameter_declaration"
            && n.child_by_field_name("name")
                .is_some_and(|id| id.utf8_text(source) == Ok(name))
    })?;
    let ty = arg.child_by_field_name("type")?;
    let owner = base_type(ty, source)?;
    let mut local = candidates.iter().copied().filter(|n| {
        if n.kind != NodeKind::Method || n.file_path != caller.file_path {
            return false;
        }
        let Some(method) = root.named_descendant_for_point_range(
            Point::new(
                n.start_line.saturating_sub(1) as usize,
                n.start_column as usize,
            ),
            Point::new(n.end_line.saturating_sub(1) as usize, n.end_column as usize),
        ) else {
            return false;
        };
        method.kind() == "method_declaration"
            && method
                .child_by_field_name("receiver")
                .and_then(|r| r.named_child(0))
                .and_then(|r| r.child_by_field_name("type"))
                .and_then(|t| base_type(t, source))
                == Some(owner)
    });
    let (Some(target), None) = (local.next(), local.next()) else {
        return None;
    };
    // A generic function may have a type parameter with the very same
    // spelling as the package type. Do not match a result of that type.
    if decl
        .child_by_field_name("type_parameters")
        .is_some_and(|params| {
            params
                .named_children(&mut params.walk())
                .any(|p| binds(p, owner, source))
        })
    {
        return None;
    }
    let body = decl.child_by_field_name("body")?;
    if is_method && !cache.unshadowed_receiver(body, call, name, source)
        || !is_method && !unshadowed(body, call, name, Some(ty), source)
    {
        return None;
    }
    Some((
        target,
        if is_method {
            "go_receiver"
        } else {
            "go_named_result"
        },
    ))
}

// Method receivers can rename the type parameters. Compare the local base
// type, excluding aliases to imported qualified types and pointer chains.
pub(super) fn base_type<'a>(mut ty: Node<'_>, source: &'a [u8]) -> Option<&'a str> {
    if ty.kind() == "pointer_type" {
        ty = ty.named_child(0)?;
    }
    if ty.kind() == "generic_type" {
        ty = ty.child_by_field_name("type")?;
    }
    (ty.kind() == "type_identifier")
        .then(|| ty.utf8_text(source).ok())
        .flatten()
}

/// The written receiver declaration provides a lookup key, not a call edge.
/// Strip pointer and generic syntax but never follow aliases or embeddings.
pub(super) fn method_owner<'s>(method: Node<'_>, src: &'s [u8]) -> Option<&'s str> {
    if method.kind() != "method_declaration" {
        return None;
    }
    let list = method.child_by_field_name("receiver")?;
    let mut cursor = list.walk();
    let mut params = list.named_children(&mut cursor).filter(|n| !n.is_extra());
    let param = params.next()?;
    if param.kind() != "parameter_declaration" || params.next().is_some() || list.has_error() {
        return None;
    }
    base_type(param.child_by_field_name("type")?, src)
}

fn binds(decl: Node<'_>, name: &str, source: &[u8]) -> bool {
    decl.children_by_field_name("name", &mut decl.walk())
        .any(|n| n.utf8_text(source) == Ok(name))
}

// Conservative even outside the immediate block. Check all declarations and
// writes, including range clauses, select receives and type-switch aliases.
pub(super) fn unshadowed(
    body: Node<'_>,
    call: Node<'_>,
    name: &str,
    result: Option<Node<'_>>,
    source: &[u8],
) -> bool {
    if body.descendant_count() > 4096 {
        return false;
    }
    let mut initialized = false;
    let mut pending = vec![body];
    while let Some(stmt) = pending.pop() {
        let field = match stmt.kind() {
            "type_spec" | "type_alias" | "var_spec" | "const_spec" if binds(stmt, name, source) => {
                return false
            }
            "type_switch_statement" => Some("alias"),
            "short_var_declaration"
            | "assignment_statement"
            | "receive_statement"
            | "range_clause" => Some("left"),
            _ => None,
        };
        if let Some(left) = field.and_then(|f| stmt.child_by_field_name(f)) {
            if left.named_children(&mut left.walk()).any(|mut n| {
                while n.kind() == "parenthesized_expression" {
                    let Some(inner) = n.named_child(0) else {
                        return true;
                    };
                    if inner.is_extra() {
                        return true;
                    }
                    n = inner;
                }
                n.utf8_text(source) == Ok(name)
            }) {
                let Some(ty) = result else { return false };
                if initialized
                    || stmt.kind() != "assignment_statement"
                    || stmt.parent() != Some(body)
                    || stmt.end_byte() > call.start_byte()
                    || left.named_child_count() != 1
                    || !literal_assignment(stmt, ty, source)
                {
                    return false;
                }
                initialized = true;
            }
        }
        pending.extend(stmt.named_children(&mut stmt.walk()));
    }
    result.is_none() || initialized
}

fn literal_assignment(stmt: Node<'_>, mut ty: Node<'_>, source: &[u8]) -> bool {
    let Some(rhs) = stmt.child_by_field_name("right") else {
        return false;
    };
    let Some(mut value) = rhs.named_child(0) else {
        return false;
    };
    if rhs.named_child_count() != 1 {
        return false;
    }
    if ty.kind() == "pointer_type" {
        if value.kind() != "unary_expression" || value.child(0).is_none_or(|op| op.kind() != "&") {
            return false;
        }
        let Some(lit) = value.child_by_field_name("operand") else {
            return false;
        };
        let Some(inner) = ty.named_child(0) else {
            return false;
        };
        value = lit;
        ty = inner;
    }
    value.kind() == "composite_literal"
        && value
            .child_by_field_name("type")
            .is_some_and(|t| t.utf8_text(source) == ty.utf8_text(source))
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, Eq, PartialEq)]
pub(crate) struct Declarations {
    pub(super) package: String,
    pub(super) structs: Vec<String>,
    methods: Vec<(String, String, u32)>,
    factories: Vec<(String, String, usize)>,
    #[serde(default)]
    local: local::PackageFacts,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    build: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    guarded: Option<Box<Declarations>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    functions: Vec<(String, u32)>,
}

impl Declarations {
    pub(super) fn guard(&self) -> Option<&str> {
        self.build.as_deref()
    }
    pub(super) fn function_guard(&self) -> Option<&str> {
        self.guard()
    }
    fn active(&self) -> Option<&Self> {
        if self.build.is_some() {
            self.guarded.as_deref()
        } else if self.package.is_empty() {
            None
        } else {
            Some(self)
        }
    }
    fn under(&self, file: &str, guard: Option<&str>) -> Option<&Self> {
        // The caller already requires !tag. A sibling that necessarily
        // requires tag cannot shadow this binding in any such build.
        // Never turn a filename into evidence for a positive match.
        if let Some(absent) = guard.and_then(|s| s.strip_prefix('!')) {
            let name = file.rsplit('/').next().unwrap_or(file);
            let (os, arch) = platform_constraints(name);
            if os == Some(absent) || arch == Some(absent) {
                return None;
            }
        }
        match (self.guard(), guard) {
            (Some(a), Some(b)) if a == b => self.active(),
            (Some(a), Some(b))
                if a.strip_prefix('!') == Some(b) || b.strip_prefix('!') == Some(a) =>
            {
                None
            }
            _ => Some(self),
        }
    }
    pub(super) fn declares_method(
        &self,
        package: &str,
        receiver: &str,
        method: &str,
        line: u32,
    ) -> bool {
        self.package == package
            && self
                .methods
                .iter()
                .any(|(r, m, l)| r == receiver && m == method && *l == line)
    }
}

// go/build ignores these basenames before inspecting build constraints.
// A platform suffix or a //go:build guard is different: it can still
// introduce a competing declaration in a supported build.
pub(super) fn ignored_file(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .unwrap_or(path)
        .starts_with(['.', '_'])
}

pub(super) fn eligible_file(path: &str) -> bool {
    !ignored_file(path)
        && platform_constraints(path.rsplit('/').next().unwrap_or(path)) == (None, None)
}

// A Go filename can require an OS, an architecture, or both. Use only
// the existing recognized platforms. A custom build tag does not make a
// filename special. Like go/build, inspect the prefix before the first
// dot, ignore a final _test and require text before the first underscore.
fn platform_constraints(name: &str) -> (Option<&str>, Option<&str>) {
    let os = |s: &str| {
        matches!(
            s,
            "aix"
                | "android"
                | "darwin"
                | "dragonfly"
                | "freebsd"
                | "illumos"
                | "ios"
                | "js"
                | "linux"
                | "netbsd"
                | "openbsd"
                | "plan9"
                | "solaris"
                | "wasip1"
                | "windows"
        )
    };
    let arch = |s: &str| {
        matches!(
            s,
            "386"
                | "amd64"
                | "arm"
                | "arm64"
                | "loong64"
                | "mips"
                | "mipsle"
                | "mips64"
                | "mips64le"
                | "ppc64"
                | "ppc64le"
                | "riscv64"
                | "s390x"
                | "wasm"
        )
    };
    let stem = name.split_once('.').map_or(name, |(stem, _)| stem);
    let stem = stem.strip_suffix("_test").unwrap_or(stem);
    let Some((prefix, last)) = stem.rsplit_once('_') else {
        return (None, None);
    };
    if prefix.is_empty() {
        return (None, None);
    }
    if arch(last) {
        let system = prefix
            .rsplit_once('_')
            .and_then(|(base, tag)| (!base.is_empty() && os(tag)).then_some(tag));
        (system, Some(last))
    } else {
        (os(last).then_some(last), None)
    }
}

fn tag(s: &str) -> Option<&str> {
    let (before, after) = s.split_once("//go:build ")?;
    if !before.is_empty() && !before.ends_with('\n')
        || before
            .lines()
            .any(|v| !v.trim().is_empty() && !v.trim_start().starts_with("//"))
        || s.matches("//go:build").count() != 1
        || s.matches("+build").count() != 1
    {
        return None;
    }
    let mut lines = after.lines();
    let tag = lines.next()?;
    if lines.next()?.strip_prefix("// +build ")? != tag || !lines.next()?.is_empty() {
        return None;
    }
    let value = tag.strip_prefix('!').unwrap_or(tag);
    if value.starts_with("go1.") {
        let minor = value.strip_prefix("go1.")?;
        let n: u8 = minor.parse().ok()?;
        if n == 0 || n.to_string() != minor {
            return None;
        }
    } else if value.is_empty()
        || !value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_')
    {
        return None;
    }
    Some(tag)
}
// tree-sitter-go 0.23 expects an explicit terminator in a one-line
// const group. Go permits it to be omitted before ')'. Retry at most once,
// and only to extract package declarations (line numbers are unchanged).
// The original tree still owns every source offset and call position.
fn explicit_const_terminators(root: Node<'_>, s: &str) -> Option<String> {
    let mut copy = String::new();
    let mut start = 0;
    for item in root.children(&mut root.walk()).filter(|n| n.has_error()) {
        if item.kind() != "const_declaration" || item.is_missing() || item.is_error() {
            return None;
        }
        let close = item.child(item.child_count().checked_sub(1)?)?;
        if close.kind() != ")"
            || close.is_missing()
            || !close
                .prev_sibling()
                .is_some_and(|v| v.kind() == "const_spec" && !v.has_error())
        {
            return None;
        }
        copy.push_str(&s[start..close.start_byte()]);
        copy.push(';');
        start = close.start_byte();
    }
    if start == 0 {
        return None;
    }
    copy.push_str(&s[start..]);
    Some(copy)
}

pub(super) fn declarations(tree: &tree_sitter::Tree, s: &str) -> Declarations {
    let root = tree.root_node();
    if root.has_error() {
        // Go inserts a final semicolon at EOF. The grammar can instead
        // report a missing terminator after the last spec. Retry only for
        // declaration facts and only if that newline alone gives a clean
        // tree. Never change the source used for call coordinates.
        if !s.ends_with('\n') {
            let copy = format!("{s}\n");
            if let Ok(fixed) =
                super::parser::CodeParser::new().parse(&copy, crate::types::Language::Go)
            {
                if !fixed.root_node().has_error() {
                    return clean_declarations(fixed.root_node(), &copy);
                }
            }
        }
        if let Some(copy) = explicit_const_terminators(root, s) {
            if let Ok(fixed) =
                super::parser::CodeParser::new().parse(&copy, crate::types::Language::Go)
            {
                if !fixed.root_node().has_error() {
                    return clean_declarations(fixed.root_node(), &copy);
                }
            }
        }
        return Declarations {
            local: local::PackageFacts::excluded(root, s.as_bytes()),
            ..Declarations::default()
        };
    }
    clean_declarations(root, s)
}

fn clean_declarations(root: Node<'_>, s: &str) -> Declarations {
    let excluded = || Declarations {
        local: local::PackageFacts::excluded(root, s.as_bytes()),
        ..Declarations::default()
    };
    if root.named_children(&mut root.walk()).any(|n| {
        n.kind() == "comment"
            && (s[n.byte_range()].starts_with("//go:build") || s[n.byte_range()].contains("+build"))
    }) {
        let mut veto = excluded();
        if let Some(name) = tag(s) {
            veto.build = Some(name.into());
            veto.guarded = Some(Box::new(collect(root, s)));
        }
        return veto;
    }
    collect(root, s)
}

fn collect(root: Node<'_>, s: &str) -> Declarations {
    let src = s.as_bytes();
    let mut d = Declarations::default();
    let mut cache = Cache::default();
    for item in root.named_children(&mut root.walk()) {
        d.local.record(item, src, &mut cache);
        let name = |n: Node<'_>| n.child_by_field_name("name").map(|v| &s[v.byte_range()]);
        match item.kind() {
            "package_clause" => {
                if let Some(id) = item.named_child(0) {
                    d.package = s[id.byte_range()].into();
                }
            }
            "type_declaration" => {
                for spec in item.named_children(&mut item.walk()) {
                    if spec.kind() == "type_spec"
                        && spec
                            .child_by_field_name("type")
                            .is_some_and(|n| n.kind() == "struct_type")
                    {
                        if let Some(n) = name(spec) {
                            d.structs.push(n.into());
                        }
                    }
                }
            }
            "method_declaration" => {
                if let (Some(owner), Some(n)) = (method_owner(item, src), name(item)) {
                    d.methods
                        .push((owner.into(), n.into(), item.start_position().row as u32 + 1));
                }
            }
            "function_declaration" => {
                if let Some(n) = name(item) {
                    if item.child_by_field_name("body").is_some() {
                        d.functions
                            .push((n.into(), item.start_position().row as u32 + 1));
                    }
                    // Preserve unsupported declarations too, so duplicate factories
                    // cannot be resolved by filtering out one incompatible signature.
                    let (owner, count) = factory_result(item, src).unwrap_or_default();
                    d.factories.push((n.into(), owner.into(), count));
                }
            }
            _ => {}
        }
    }
    d
}

fn factory_result<'a>(decl: Node<'_>, src: &'a [u8]) -> Option<(&'a str, usize)> {
    decl.child_by_field_name("body")?;
    let result = decl.child_by_field_name("result")?;
    let (ty, count) = if result.kind() == "parameter_list" {
        let results = result
            .named_children(&mut result.walk())
            .filter(|n| n.kind() == "parameter_declaration")
            .collect::<Vec<_>>();
        if results
            .iter()
            .any(|p| p.children_by_field_name("name", &mut p.walk()).count() > 1)
        {
            return None;
        }
        (results.first()?.child_by_field_name("type")?, results.len())
    } else {
        (result, 1)
    };
    let ty = base_type(ty, src)?;
    if decl
        .child_by_field_name("type_parameters")
        .is_some_and(|ps| ps.named_children(&mut ps.walk()).any(|p| binds(p, ty, src)))
    {
        return None;
    }
    Some((ty, count))
}

fn factory_call<'a>(call: Node<'_>, src: &'a [u8], cache: &mut Cache) -> Option<(&'a str, usize)> {
    let obj = call
        .child_by_field_name("function")?
        .child_by_field_name("operand")?;
    if obj.kind() != "identifier" {
        return None;
    }
    let name = obj.utf8_text(src).ok()?;
    if name == "_" {
        return None;
    }
    let mut fn_decl = call.parent()?;
    while !matches!(
        fn_decl.kind(),
        "function_declaration" | "method_declaration"
    ) {
        if fn_decl.kind() == "func_literal" {
            return None;
        }
        fn_decl = fn_decl.parent()?;
    }
    let body = fn_decl.child_by_field_name("body")?;
    if fn_decl.descendant_count() > 4096 || fn_decl.has_error() {
        return None;
    }
    let init = body.named_children(&mut body.walk()).find(|stmt| {
        stmt.kind() == "short_var_declaration"
            && stmt.end_byte() < call.start_byte()
            && stmt
                .child_by_field_name("left")
                .and_then(|l| l.named_child(0))
                .is_some_and(|l| l.utf8_text(src) == Ok(name))
    })?;
    cache.factory(fn_decl, init, name, src)
}

fn factory_proof(
    fn_decl: Node<'_>,
    init: Node<'_>,
    name: &str,
    src: &[u8],
    imports: &std::collections::HashSet<String>,
) -> Option<(std::ops::Range<usize>, usize)> {
    let left = init.child_by_field_name("left")?;
    let right = init.child_by_field_name("right")?;
    if !left
        .named_children(&mut left.walk())
        .all(|item| item.kind() == "identifier")
        || right.named_child_count() != 1
    {
        return None;
    }
    let make = right.named_child(0)?;
    // Explicit type arguments require a matching generic signature. The
    // longer package proof checks it and must not be bypassed on failure.
    if make.kind() != "call_expression" || make.child_by_field_name("type_arguments").is_some() {
        return None;
    }
    let fun = make.child_by_field_name("function")?;
    if fun.kind() != "identifier" {
        return None;
    }
    let factory = fun.utf8_text(src).ok()?;
    // A dot import introduces names this index cannot enumerate. An
    // explicit package alias is likewise not a local factory declaration.
    if imports.contains(".") || imports.contains(factory) {
        return None;
    }
    // A call inside a literal was rejected above. A sibling callback's
    // parameters and named results cannot shadow this call. Its body can
    // still write captured variables, so retain the conservative write check.
    let mut pending = vec![fn_decl];
    while let Some(n) = pending.pop() {
        match n.kind() {
            "func_literal" => {
                pending.push(n.child_by_field_name("body")?);
                continue;
            }
            "var_spec"
            | "const_spec"
            | "parameter_declaration"
            | "variadic_parameter_declaration"
            | "type_parameter_declaration"
            | "type_spec"
            | "type_alias"
                if binds(n, name, src) || binds(n, factory, src) =>
            {
                return None
            }
            "short_var_declaration"
            | "assignment_statement"
            | "range_clause"
            | "receive_statement"
            | "type_switch_statement"
                if n != init =>
            {
                if let Some(lhs) = n
                    .child_by_field_name("left")
                    .or_else(|| n.child_by_field_name("alias"))
                {
                    if lhs.named_children(&mut lhs.walk()).any(|v| {
                        v.kind() == "parenthesized_expression"
                            || matches!(v.utf8_text(src),Ok(t) if t==name || t==factory)
                    }) {
                        return None;
                    }
                }
            }
            _ => {}
        }
        pending.extend(n.named_children(&mut n.walk()));
    }
    Some((fun.byte_range(), left.named_child_count()))
}
