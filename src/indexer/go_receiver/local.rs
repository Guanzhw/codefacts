//! Local type facts for Go selectors. Keep only names and result positions
//! across refreshes. All links to declarations are made at binding time.
mod assignments;
use super::{binds, eligible_file, Declarations};
use crate::types::{CodeEdge, CodeNode, NodeKind};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PackageFacts {
    #[serde(default)]
    shadows_new: bool,
    #[serde(default)]
    shadows_make: bool,
    #[serde(default)]
    shadowed_scalars: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unavailable: Vec<String>,
    #[serde(default)]
    variables: Vec<(String, Variable)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pointer_methods: Vec<u32>,
    // Indices in results of direct, nullary value methods with one local named value result.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    value_results: Vec<usize>,
    types: Vec<Owner>,
    opaque_methods: Vec<String>,
    results: Vec<(String, String, Vec<DeclaredType>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    generic_functions: Vec<(String, usize)>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Owner {
    name: String,
    concrete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parameters: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scalar: Option<String>,
    // Keep opaque fields too. A function field can mask a promoted method.
    fields: Vec<(String, DeclaredType)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    inline: Vec<Inline>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    element: Option<DeclaredType>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    map: bool,
    // A local "type Rows[E any] []E" can substitute its sole argument.
    // Store the declaration and use independently for incremental rebinding.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    sequence: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    field_arguments: Vec<(String, String, usize)>,
    embedded: Vec<String>,
}

// Retain one anonymous struct level without a synthetic type or method
// owner. A declaration with several names shares one field list. A
// repeated name remains visible to the uniqueness check at query time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Inline {
    names: Vec<String>,
    fields: Vec<(String, DeclaredType)>,
}
impl Inline {
    fn parse(t: Node<'_>, names: &[&str], generic: bool, src: &[u8]) -> Option<Self> {
        if t.kind() != "struct_type" || names.is_empty() || t.has_error() {
            return None;
        }
        let mut fields = Vec::new();
        for f in children(t)
            .flat_map(children)
            .filter(|f| f.kind() == "field_declaration")
        {
            let ty = DeclaredType::object(f.child_by_field_name("type")?, src)
                .filter(|item| !generic || item.instantiation())
                .unwrap_or_else(DeclaredType::opaque);
            let mut cursor = f.walk();
            let mut ids = f.children_by_field_name("name", &mut cursor).peekable();
            // Embedded fields introduce additional selector paths.
            ids.peek()?;
            for id in ids {
                if fields.len() == 64 {
                    return None;
                }
                fields.push((text(id, src).to_owned(), ty.clone()));
            }
        }
        fields
            .iter()
            .any(|(_, t)| !t.name().is_empty())
            .then(|| Self {
                names: names.iter().map(|s| s.to_string()).collect(),
                fields,
            })
    }
}

fn children(n: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..n.named_child_count())
        .filter_map(move |i| n.named_child(i))
        .filter(|v| !v.is_extra())
}
fn text<'a>(n: Node<'_>, src: &'a [u8]) -> &'a str {
    n.utf8_text(src).unwrap_or_default()
}
fn ty<'a>(mut n: Node<'_>, src: &'a [u8]) -> Option<&'a str> {
    if n.kind() == "pointer_type" {
        n = children(n).next()?;
    }
    (n.kind() == "type_identifier").then(|| text(n, src))
}
// Preserve the constructor and its arity. Its arguments can be type
// parameters, not package names, so never resolve them by spelling.
fn instantiated<'a>(mut n: Node<'_>, src: &'a [u8]) -> Option<(&'a str, usize)> {
    if n.kind() == "pointer_type" {
        n = children(n).next()?;
    }
    if n.kind() != "generic_type" {
        return None;
    }
    let arity = children(n.child_by_field_name("type_arguments")?).count();
    (arity > 0).then_some((super::base_type(n, src)?, arity))
}
fn parameters(n: Node<'_>) -> Option<usize> {
    let params = n.child_by_field_name("type_parameters")?;
    Some(
        children(params)
            .map(|p| p.children_by_field_name("name", &mut p.walk()).count())
            .sum(),
    )
}
fn sequence_parameter(spec: Node<'_>, body: Node<'_>, src: &[u8]) -> Option<()> {
    if spec.kind() != "type_spec" || !matches!(body.kind(), "array_type" | "slice_type") {
        return None;
    }
    let item = element(body)?;
    let list = spec.child_by_field_name("type_parameters")?;
    let param = one(children(list))?;
    let name = one(param.children_by_field_name("name", &mut param.walk()))?;
    (item.kind() == "type_identifier"
        && text(name, src) != "_"
        && text(name, src) == text(item, src))
    .then_some(())
}

// Only project the base of a nested, explicit instantiation, e.g.
// Row[*Port[T]]. A bare T may be an interface or a renamed parameter.
fn field_argument<'s>(spec: Node<'_>, field: Node<'_>, src: &'s [u8]) -> Option<(&'s str, usize)> {
    if field.kind() != "generic_type" {
        return None;
    }
    let outer = super::base_type(field, src)?;
    let arg = one(children(field.child_by_field_name("type_arguments")?))?;
    let (item, arity) = instantiated(one(children(arg))?, src)?;
    if spec
        .child_by_field_name("type_parameters")
        .is_some_and(|list| children(list).any(|p| binds(p, outer, src) || binds(p, item, src)))
    {
        return None;
    }
    Some((item, arity))
}

// Only fields with an explicit outer shape can take a second projection.
// Keep a pointer dereference distinct from indexing or a range value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Outer {
    Collection,
    Pointer,
}

// A collection is not its element. Keep its shape until the actual
// index expression or range value, even across fields and return types.
// A named collection can also have methods of its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum DeclaredType {
    Named(String),
    Pointer {
        pointer: String,
    },
    Instantiated {
        base: String,
        arguments: usize,
    },
    Collection {
        element: String,
        // Two-result indexing is specific to maps. Never infer it
        // from the absence of a slice element's pointer information.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        map: bool,
        // Retain pointer shape only for direct slice/array projections.
        // A map or a named container is not proof of a child assignment.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        indexed_pointer: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outer: Option<Outer>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        arguments: Option<usize>,
    },
}
impl DeclaredType {
    fn object(n: Node<'_>, src: &[u8]) -> Option<Self> {
        if let Some(name) = ty(n, src) {
            return Some(if n.kind() == "pointer_type" {
                Self::Pointer {
                    pointer: name.into(),
                }
            } else {
                Self::Named(name.into())
            });
        }
        let (base, arguments) = instantiated(n, src)?;
        Some(Self::Instantiated {
            base: base.into(),
            arguments,
        })
    }

    // Retain a single element projection. Neither a container nor its
    // map key has the methods of its element. Type parameters and
    // nested or package-qualified elements supply no local proof.
    fn collection(n: Node<'_>, src: &[u8]) -> Option<Self> {
        let (element, arguments) = match Self::object(n, src)? {
            Self::Named(name) | Self::Pointer { pointer: name } => (name, None),
            Self::Instantiated { base, arguments } => (base, Some(arguments)),
            Self::Collection { .. } => return None,
        };
        let indexed_pointer = n
            .parent()
            .filter(|p| {
                matches!(
                    p.kind(),
                    "slice_type" | "array_type" | "implicit_length_array_type"
                )
            })
            .and_then(|_| ty(n, src))
            .map(|_| n.kind() == "pointer_type");
        Some(Self::Collection {
            element,
            arguments,
            indexed_pointer,
            map: n.parent().is_some_and(|p| p.kind() == "map_type"),
            outer: None,
        })
    }

    fn field(n: Node<'_>, src: &[u8]) -> Option<Self> {
        if let Some(t) = Self::parse(n, src) {
            return Some(t);
        }
        let (kind, container) = if n.kind() == "pointer_type" {
            (Outer::Pointer, one(children(n))?)
        } else {
            (Outer::Collection, element(n)?)
        };
        let mut t = Self::collection(element(container)?, src)?;
        let Self::Collection { outer, .. } = &mut t else {
            return None;
        };
        *outer = Some(kind);
        Some(t)
    }

    fn parse(n: Node<'_>, src: &[u8]) -> Option<Self> {
        Self::object(n, src).or_else(|| Self::collection(element(n)?, src))
    }
    fn name(&self) -> &str {
        match self {
            Self::Named(name) | Self::Pointer { pointer: name } => name,
            Self::Instantiated { base, .. } => base,
            Self::Collection { element, .. } => element,
        }
    }
    fn instantiation(&self) -> bool {
        matches!(
            self,
            Self::Instantiated { .. }
                | Self::Collection {
                    arguments: Some(_),
                    ..
                }
        )
    }
    fn opaque() -> Self {
        Self::Named(String::new())
    }
}

fn scalar(name: &str) -> bool {
    matches!(
        name,
        "bool"
            | "byte"
            | "complex64"
            | "complex128"
            | "float32"
            | "float64"
            | "int"
            | "int8"
            | "int16"
            | "int32"
            | "int64"
            | "rune"
            | "string"
            | "uint"
            | "uint8"
            | "uint16"
            | "uint32"
            | "uint64"
            | "uintptr"
    )
}

// An apparent predeclared scalar might denote a package-local interface.
// A dot import can also provide a type with a predeclared spelling.
fn local_scalar<'a>(node: Node<'_>, src: &'a [u8]) -> Option<&'a str> {
    let key = text(node, src);
    if node.kind() != "type_identifier" || !scalar(key) {
        return None;
    }
    let mut imports = children(root(node))
        .filter(|n| n.kind() == "import_declaration")
        .collect::<Vec<_>>();
    while let Some(n) = imports.pop() {
        if n.kind() == "import_spec" {
            if n.child_by_field_name("name")
                .is_some_and(|id| matches!(text(id, src), ".") || text(id, src) == key)
            {
                return None;
            }
        } else {
            imports.extend(children(n));
        }
    }
    Some(key)
}

fn element(n: Node<'_>) -> Option<Node<'_>> {
    let field = match n.kind() {
        "array_type" | "implicit_length_array_type" | "slice_type" => "element",
        "map_type" => "value",
        _ => return None,
    };
    n.child_by_field_name(field)
}

fn root(mut n: Node<'_>) -> Node<'_> {
    while let Some(p) = n.parent() {
        n = p;
    }
    n
}
fn receiver(decl: Node<'_>) -> Option<Node<'_>> {
    children(decl.child_by_field_name("receiver")?)
        .next()?
        .child_by_field_name("type")
}
fn plain(decl: Node<'_>, src: &[u8]) -> bool {
    decl.child_by_field_name("type_parameters").is_none()
        && receiver(decl).is_none_or(|r| ty(r, src).is_some())
}

// A package member may hide a predeclared built-in, even when the
// declaration is in a different file or a build-constrained alternative.
fn shadows_builtin(item: Node<'_>, name: &str, src: &[u8]) -> bool {
    match item.kind() {
        "function_declaration" => binds(item, name, src),
        "type_declaration" | "const_declaration" | "var_declaration" => children(item).any(|v| {
            binds(v, name, src)
                || (v.kind() == "var_spec_list" && children(v).any(|x| binds(x, name, src)))
        }),
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum Variable {
    Declared(DeclaredType),
    Factory(String),
    Unary(String),
    Constant(String),
    ConstantAlias(String),
    Opaque,
}

impl Variable {
    fn constant(spec: Node<'_>, src: &[u8], imports: &HashSet<String>) -> Option<Self> {
        let init = one(children(spec.child_by_field_name("value")?))?;
        let local = |name: &str| !imports.contains(".") && !imports.contains(name);
        if let Some(t) = spec.child_by_field_name("type") {
            let name = text(t, src);
            return (t.kind() == "type_identifier" && local(name) && !scalar(name))
                .then(|| Self::Constant(name.into()));
        }
        let name = text(init, src);
        (init.kind() == "identifier" && local(name) && name != "iota" && name != "_")
            .then(|| Self::ConstantAlias(name.into()))
    }

    fn from_spec(v: Node<'_>, src: &[u8]) -> Option<Self> {
        // Never infer from an initializer if an explicit type is present.
        if let Some(t) = v.child_by_field_name("type") {
            return Some(Self::Declared(DeclaredType::parse(t, src)?));
        }
        if v.children_by_field_name("name", &mut v.walk()).count() != 1 {
            return None;
        }
        let mut init = one(children(v.child_by_field_name("value")?))?;
        if init.kind() == "call_expression" {
            let fun = init.child_by_field_name("function")?;
            if fun.kind() != "identifier" {
                return None;
            }
            let f = text(fun, src).into();
            return Some(if unary_call(init) {
                Self::Unary(f)
            } else {
                Self::Factory(f)
            });
        }
        if init.kind() == "unary_expression" && init.child(0)?.kind() == "&" {
            init = init.child_by_field_name("operand")?;
        }
        if init.kind() != "composite_literal" {
            return None;
        }
        Some(Self::Declared(DeclaredType::parse(
            init.child_by_field_name("type")?,
            src,
        )?))
    }
}
impl PackageFacts {
    pub(super) fn excluded(root: Node<'_>, src: &[u8]) -> Self {
        // A build constraint does not make a possible override disappear.
        let mut facts = Self {
            shadows_new: root.has_error() || children(root).any(|n| shadows_builtin(n, "new", src)),
            shadows_make: root.has_error()
                || children(root).any(|n| shadows_builtin(n, "make", src)),
            ..Self::default()
        };
        for item in children(root) {
            facts.scalar_declarations(item, src);
            // A declaration hidden by a build tag is never positive
            // evidence for a conversion. Preserve possible conflicts.
            if matches!(
                item.kind(),
                "type_declaration"
                    | "var_declaration"
                    | "const_declaration"
                    | "function_declaration"
            ) {
                let mut todo = vec![item];
                while let Some(d) = todo.pop() {
                    if matches!(
                        d.kind(),
                        "type_declaration"
                            | "var_declaration"
                            | "const_declaration"
                            | "var_spec_list"
                    ) {
                        todo.extend(children(d));
                    } else {
                        facts.unavailable.extend(
                            d.children_by_field_name("name", &mut d.walk())
                                .map(|n| text(n, src).to_owned()),
                        );
                    }
                }
            }
        }
        for item in children(root).filter(|n| n.kind() == "method_declaration") {
            if let Some(name) = item.child_by_field_name("name") {
                facts.opaque_methods.push(text(name, src).into());
            }
        }
        facts
    }
    fn scalar_declarations(&mut self, item: Node<'_>, src: &[u8]) {
        if item.kind() == "type_declaration" {
            self.shadowed_scalars.extend(
                children(item)
                    .filter_map(|n| n.child_by_field_name("name"))
                    .map(|n| text(n, src))
                    .filter(|key| scalar(key))
                    .map(str::to_owned),
            );
        }
    }
    // Keep the declaration recipe, never an inferred type for an alias.
    // An empty ConstSpec repeats the last expression list and its type
    // within this declaration only. A new unsupported list stops that proof.
    fn constants(&mut self, decl: Node<'_>, src: &[u8], imports: &HashSet<String>) {
        let mut previous = Variable::Opaque;
        for spec in children(decl).filter(|c| c.kind() == "const_spec") {
            let mut cursor = spec.walk();
            let names = spec
                .children_by_field_name("name", &mut cursor)
                .filter(|n| n.kind() == "identifier")
                .collect::<Vec<_>>();
            if names.len() != 1 {
                previous = Variable::Opaque;
            } else if spec.child_by_field_name("value").is_some()
                || spec.child_by_field_name("type").is_some()
            {
                previous = Variable::constant(spec, src, imports).unwrap_or(Variable::Opaque);
            }
            for id in names {
                let name = text(id, src);
                if name != "_" {
                    self.variables.push((name.into(), previous.clone()));
                }
            }
        }
    }
    pub(super) fn record(&mut self, n: Node<'_>, src: &[u8], cache: &mut Cache) {
        self.scalar_declarations(n, src);
        self.shadows_new |= shadows_builtin(n, "new", src);
        self.shadows_make |= shadows_builtin(n, "make", src);
        match n.kind() {
            "const_declaration" => self.constants(n, src, cache.imports(n, src)),
            "var_declaration" => {
                // Grouped package declarations have an extra var_spec_list.
                // Only descend that single level, never into an initializer
                // (which may contain local declarations inside a closure).
                let list = children(n)
                    .find(|v| v.kind() == "var_spec_list")
                    .unwrap_or(n);
                for v in children(list).filter(|v| v.kind() == "var_spec") {
                    for id in v.children_by_field_name("name", &mut v.walk()) {
                        let name = text(id, src);
                        if name != "_" {
                            self.variables.push((
                                name.into(),
                                Variable::from_spec(v, src).unwrap_or(Variable::Opaque),
                            ));
                        }
                    }
                }
            }
            "type_declaration" => {
                for spec in children(n) {
                    let Some(name) = spec.child_by_field_name("name") else {
                        continue;
                    };
                    let Some(body) = spec.child_by_field_name("type") else {
                        continue;
                    };
                    let scalar = local_scalar(body, src).map(str::to_owned);
                    let parameters = parameters(spec);
                    let mut owner = Owner {
                        parameters,
                        name: text(name, src).into(),
                        map: body.kind() == "map_type",
                        sequence: parameters == Some(1)
                            && sequence_parameter(spec, body, src).is_some(),
                        // Never assign a bare type parameter a package owner.
                        element: parameters
                            .is_none()
                            .then(|| DeclaredType::object(element(body)?, src))
                            .flatten(),
                        concrete: spec.kind() == "type_spec"
                            && (parameters.is_none()
                                || matches!(
                                    body.kind(),
                                    "struct_type" | "slice_type" | "array_type" | "map_type"
                                ))
                            && (scalar.is_some()
                                || matches!(
                                    body.kind(),
                                    "struct_type"
                                        | "slice_type"
                                        | "array_type"
                                        | "map_type"
                                        | "function_type"
                                        | "channel_type"
                                )),
                        scalar,
                        ..Owner::default()
                    };
                    if owner.concrete && body.kind() == "struct_type" {
                        for f in children(body)
                            .flat_map(children)
                            .filter(|f| f.kind() == "field_declaration")
                        {
                            let Some(t) = f.child_by_field_name("type") else {
                                continue;
                            };
                            // Queue[T].out of type *Pipe[T] has a fixed base.
                            // Queue[T].value of type T has no such proof.
                            let field_ty = DeclaredType::field(t, src)
                                .filter(|ty| parameters.is_none() || ty.instantiation())
                                .unwrap_or_else(DeclaredType::opaque);
                            let mut names = f
                                .children_by_field_name("name", &mut f.walk())
                                .map(|x| text(x, src))
                                .collect::<Vec<_>>();
                            if let Some(row) = Inline::parse(t, &names, parameters.is_some(), src) {
                                owner.inline.push(row);
                            }
                            if names.is_empty() {
                                let embedded = ty(t, src).unwrap_or_default();
                                owner.embedded.push(embedded.into());
                                names.push(embedded);
                            }
                            if let Some((item, arity)) = field_argument(spec, t, src) {
                                owner.field_arguments.extend(
                                    names.iter().map(|&key| (key.into(), item.into(), arity)),
                                );
                            }
                            owner.fields.extend(
                                names.into_iter().map(|key| (key.into(), field_ty.clone())),
                            );
                        }
                    }
                    self.types.push(owner);
                }
            }
            "method_declaration" | "function_declaration" => {
                let Some(name) = n.child_by_field_name("name") else {
                    return;
                };
                if receiver(n).is_some_and(|ty| ty.kind() == "pointer_type") {
                    self.pointer_methods.push(n.start_position().row as u32 + 1);
                }
                let owner = receiver(n)
                    .and_then(|t| super::base_type(t, src))
                    .unwrap_or_default();
                if n.kind() == "method_declaration" && owner.is_empty() {
                    self.opaque_methods.push(text(name, src).into());
                    return;
                }
                let mut results = Vec::new();
                let generic = n.child_by_field_name("type_parameters");
                if let Some(arity) = parameters(n) {
                    self.generic_functions.push((text(name, src).into(), arity));
                }
                let generic_method = receiver(n).is_some_and(|t| instantiated(t, src).is_some());
                if (plain(n, src) || generic.is_some() || generic_method)
                    && n.child_by_field_name("body").is_some()
                {
                    if let Some(r) = n.child_by_field_name("result") {
                        if r.kind() == "parameter_list" {
                            for item in children(r) {
                                let count = item
                                    .children_by_field_name("name", &mut item.walk())
                                    .count()
                                    .max(1);
                                let t = item
                                    .child_by_field_name("type")
                                    .and_then(|v| DeclaredType::parse(v, src))
                                    .unwrap_or_else(DeclaredType::opaque);
                                results.extend(std::iter::repeat_n(t, count));
                            }
                        } else {
                            results.push(
                                DeclaredType::parse(r, src).unwrap_or_else(DeclaredType::opaque),
                            );
                        }
                    }
                }
                if generic_method {
                    // Receiver parameters can be renamed. Never look up a
                    // bare result (including a collection of T) by spelling.
                    for ty in &mut results {
                        if !ty.instantiation() {
                            *ty = DeclaredType::opaque();
                        }
                    }
                }
                if let Some(params) = generic {
                    for t in &mut results {
                        if children(params).any(|p| binds(p, t.name(), src)) {
                            *t = DeclaredType::opaque();
                        }
                    }
                }
                if receiver(n).is_some_and(|t| t.kind() == "type_identifier")
                    && n.child_by_field_name("parameters")
                        .is_some_and(|p| children(p).next().is_none())
                    && n.child_by_field_name("result")
                        .is_some_and(|t| t.kind() == "type_identifier")
                    && matches!(results.as_slice(), [DeclaredType::Named(_)])
                {
                    let imports = cache.imports(n, src);
                    if !imports.contains(".")
                        && !imports.contains(owner)
                        && !imports.contains(results[0].name())
                    {
                        self.value_results.push(self.results.len());
                    }
                }
                self.results
                    .push((owner.into(), text(name, src).into(), results));
            }
            _ => {}
        }
    }
}

// A serialized, bounded chain is independent of the declarations found in
// this pass. Rebinding can revoke a field or method result without a reparse.
#[derive(Serialize, Deserialize)]
enum Step {
    Global(String),
    // A single argument can mean a conversion OR a factory call.
    // Wait until all package declarations are available to choose.
    Invoke(String),
    Instantiate(String, usize, usize, usize),
    Allocate(DeclaredType),
    Make(DeclaredType),
    Type(DeclaredType),
    Element,
    MapValue,
    Dereference,
    Field(String),
    Result(String, usize, usize),
    // Validate all same-variable writes against current method signatures.
    SameResult(String, usize),
    // A typed variable can take a new value, but not a different
    // receiver type. Check the new source again after sibling edits.
    Returns(Option<String>, String, usize, bool),
    SameChild(String, bool),
    FactoryReturns(String, String, bool),
    ResultOrNew(String, String),
    // x := New(); y := x.Begin(); x = y.Finish(). The method names,
    // not a particular type observed during indexing, survive a rebind.
    RoundTrip(String, String),
}

fn unary_call(n: Node<'_>) -> bool {
    n.child_by_field_name("arguments")
        .and_then(|args| one(children(args)))
        .is_some_and(|v| v.kind() != "variadic_argument")
}

fn position(lhs: Node<'_>, name: &str, src: &[u8]) -> Option<usize> {
    children(lhs).position(|x| text(x, src) == name)
}

type FactoryProof = Option<(std::ops::Range<usize>, usize)>;

// This scratch space belongs to one extraction of one file. Retain at most
// the current function. Never persist tree-sitter node IDs across parses.
#[derive(Default)]
pub(crate) struct Cache {
    imports: Option<HashSet<String>>,
    // Repeated calls in a method share a single receiver binding. A named
    // result, in contrast, depends on the position of the call.
    receiver: std::cell::RefCell<Option<(usize, String, bool)>>,
    factory: Option<(usize, FactoryProof)>,
    current: Option<usize>,
    names: HashSet<String>,
    repeated: HashSet<String>,
    // Keep the position even for an unknown write. A sibling closure
    // cannot capture a variable declared inside another callback.
    writes: HashMap<String, Vec<Write>>,
    indirect_write: bool,
    definitions: HashMap<String, Vec<(usize, std::ops::Range<usize>)>>,
    // A single-name := in a nested block starts a different binding.
    fresh_blocks: HashMap<usize, std::ops::Range<usize>>,
}
impl Cache {
    pub(in crate::indexer) fn hides_function(
        &mut self,
        call: Node<'_>,
        name: &str,
        src: &[u8],
    ) -> bool {
        let mut decl = call;
        while !matches!(
            decl.kind(),
            "function_declaration" | "method_declaration" | "var_declaration" | "source_file"
        ) {
            let Some(p) = decl.parent() else { return true };
            decl = p;
        }
        if decl.kind() == "source_file" || decl.has_error() {
            return true;
        }
        self.prepare(decl, src);
        self.names.contains(name)
            || self.writes.contains_key(name)
            || self.imports(decl, src).contains(".")
            || self.imports(decl, src).contains(name)
    }

    pub(in crate::indexer) fn unshadowed_receiver(
        &self,
        body: Node<'_>,
        call: Node<'_>,
        name: &str,
        src: &[u8],
    ) -> bool {
        if let Some((id, key, result)) = self.receiver.borrow().as_ref() {
            if *id == body.id() && key == name {
                return *result;
            }
        }
        let result = super::unshadowed(body, call, name, None, src);
        self.receiver
            .replace(Some((body.id(), name.into(), result)));
        result
    }

    // Cache by initializer node only after proving the initializer precedes
    // this call. Shadowing and capture checks cover the entire function.
    pub(super) fn factory<'a>(
        &mut self,
        decl: Node<'_>,
        init: Node<'_>,
        name: &str,
        src: &'a [u8],
    ) -> Option<(&'a str, usize)> {
        if self.factory.as_ref().is_none_or(|(id, _)| *id != init.id()) {
            let proof = super::factory_proof(decl, init, name, src, self.imports(decl, src));
            self.factory = Some((init.id(), proof));
        }
        let (range, count) = self.factory.as_ref()?.1.as_ref()?;
        Some((std::str::from_utf8(&src[range.clone()]).ok()?, *count))
    }

    fn imports(&mut self, decl: Node<'_>, src: &[u8]) -> &HashSet<String> {
        self.imports.get_or_insert_with(|| {
            let mut names = HashSet::new();
            let mut imports: Vec<_> = children(root(decl))
                .filter(|n| n.kind() == "import_declaration")
                .collect();
            while let Some(n) = imports.pop() {
                if n.kind() == "import_spec" {
                    if let Some(alias) = n.child_by_field_name("name") {
                        names.insert(text(alias, src).into());
                    }
                } else {
                    imports.extend(children(n));
                }
            }
            names
        })
    }

    fn prepare(&mut self, decl: Node<'_>, src: &[u8]) {
        if self.current == Some(decl.id()) {
            return;
        }
        self.imports(decl, src);
        self.current = Some(decl.id());
        self.names.clear();
        self.repeated.clear();
        self.writes.clear();
        self.definitions.clear();
        self.fresh_blocks.clear();
        self.indirect_write = false;
        let mut cursor = decl.walk();
        let mut todo = vec![(decl, decl)];
        while let Some((n, enclosing)) = todo.pop() {
            // Names declared in distinct callbacks are independent. Writes
            // can capture another variable, so still examine them globally.
            let enclosing = if n.kind() == "func_literal" {
                n
            } else {
                enclosing
            };
            match n.kind() {
                "type_alias"
                | "type_spec"
                | "type_parameter_declaration"
                | "const_spec"
                | "var_spec"
                | "parameter_declaration"
                | "variadic_parameter_declaration" => {
                    for id in n.children_by_field_name("name", &mut n.walk()) {
                        let name = text(id, src);
                        if !self.names.insert(name.into()) {
                            self.repeated.insert(name.into());
                        }
                        if matches!(
                            n.kind(),
                            "var_spec" | "parameter_declaration" | "variadic_parameter_declaration"
                        ) {
                            // A callback parameter cannot rebind an outer statement.
                            self.definitions
                                .entry(name.into())
                                .or_default()
                                .push((n.id(), enclosing.byte_range()));
                        }
                    }
                }
                "assignment_statement"
                | "short_var_declaration"
                | "type_switch_statement"
                | "range_clause"
                | "receive_statement" => {
                    if let Some(lhs) = n
                        .child_by_field_name("left")
                        .or_else(|| n.child_by_field_name("alias"))
                    {
                        if n.kind() == "short_var_declaration"
                            && one(children(lhs)).is_some_and(|v| v.kind() == "identifier")
                        {
                            if let Some(block) = n.parent().filter(|b| b.kind() == "block") {
                                self.fresh_blocks.insert(n.id(), block.byte_range());
                            }
                        }
                        for v in children(lhs).chain(std::iter::once(lhs)) {
                            if n.kind() == "assignment_statement" {
                                self.indirect_write |= v.kind() == "parenthesized_expression";
                                if v.kind() == "identifier" {
                                    let name = text(v, src);
                                    let list = self.writes.entry(name.into()).or_default();
                                    list.push(Write {
                                        position: n.start_byte(),
                                        enclosing: enclosing.start_byte(),
                                        update: update(n, lhs, v, src),
                                    });
                                }
                            } else if v.kind() == "identifier" {
                                let name = text(v, src);
                                if !self.names.insert(name.into()) {
                                    self.repeated.insert(name.into());
                                }
                                // A select receive or type-switch alias is already
                                // in scope when the case body starts. A later :=
                                // can reuse that interface without narrowing it.
                                self.definitions
                                    .entry(name.into())
                                    .or_default()
                                    .push((n.id(), enclosing.byte_range()));
                            }
                        }
                    }
                }
                _ => {}
            }
            if n.named_child_count() != 0 {
                todo.extend(
                    n.named_children(&mut cursor)
                        .filter(|x| !x.is_extra())
                        .map(|x| (x, enclosing)),
                );
            }
        }
    }
    // In "T := T(x)" the short declaration begins after its RHS.
    // Require this to be the only local binding of T. In particular a
    // parameter or captured local function named T still disqualifies it.
    fn fresh_binding(&self, call: Node<'_>, name: &str, src: &[u8]) -> Option<()> {
        if self.repeated.contains(name) || self.writes.contains_key(name) {
            return None;
        }
        let rhs = call.parent()?;
        let stmt = rhs.parent()?;
        if stmt.kind() != "short_var_declaration"
            || stmt.child_by_field_name("right")? != rhs
            || one(children(rhs))? != call
        {
            return None;
        }
        let lhs = one(children(stmt.child_by_field_name("left")?))?;
        (lhs.kind() == "identifier" && text(lhs, src) == name).then_some(())
    }

    // A short declaration may reuse a variable from the same block. A new
    // function literal starts a new scope, even if an enclosing function
    // has a parameter with the same name. A subsequent single-name :=
    // inside a contained block starts another binding too, but a tuple
    // or case binder can reuse the earlier name.
    fn origin(&self, init: Node<'_>, name: &str, multi: bool) -> Option<&std::ops::Range<usize>> {
        if self.indirect_write {
            return None;
        }
        let defs = self.definitions.get(name)?;
        let (_, scope) = defs.iter().find(|(id, _)| *id == init.id())?;
        if multi {
            let parent = init.parent()?;
            let shadows = |id: &usize| {
                parent.kind() == "block"
                    && self.fresh_blocks.get(id).is_some_and(|range| {
                        range.start >= init.end_byte() && range.end <= parent.end_byte()
                    })
            };
            if defs
                .iter()
                .any(|(id, other)| *id != init.id() && other == scope && !shadows(id))
            {
                return None;
            }
        }
        Some(scope)
    }
}
struct Write {
    position: usize,
    enclosing: usize,
    update: Option<Update>,
}
enum Update {
    Assertion(String),
    Allocation(String),
    Method(String, usize),
    Factory(String, usize),
    Instantiate(String, usize, usize),
    OtherReceiver(String, String, usize),
}

// Never infer an object's type from the assignment being checked. Record
// what must match the original binding and check it at the use site.
fn update(stmt: Node<'_>, lhs: Node<'_>, id: Node<'_>, src: &[u8]) -> Option<Update> {
    if children(lhs).next()? != id || stmt.child_by_field_name("operator")?.kind() != "=" {
        return None;
    }
    let call = one(children(stmt.child_by_field_name("right")?))?;
    let count = children(lhs).count();
    if count == 1 && call.kind() == "type_assertion_expression" {
        let t = call.child_by_field_name("type")?;
        ty(t, src)?;
        return Some(Update::Assertion(text(t, src).into()));
    }
    if call.kind() == "type_conversion_expression" {
        let t = call.child_by_field_name("type")?;
        if t.kind() != "generic_type" {
            return None;
        }
        let (name, arity) = instantiated(t, src)?;
        return Some(Update::Instantiate(name.into(), arity, count));
    }
    if call.kind() != "call_expression" {
        return None;
    }
    let sel = call.child_by_field_name("function")?;
    if sel.kind() == "identifier" {
        if count == 1
            && text(sel, src) == "new"
            && call.child_by_field_name("type_arguments").is_none()
        {
            let arg = one(children(call.child_by_field_name("arguments")?))?;
            if matches!(arg.kind(), "identifier" | "type_identifier") {
                return Some(Update::Allocation(text(arg, src).into()));
            }
            return None;
        }
        if let Some(args) = call.child_by_field_name("type_arguments") {
            return Some(Update::Instantiate(
                text(sel, src).into(),
                children(args).count(),
                count,
            ));
        }
        return Some(Update::Factory(text(sel, src).into(), count));
    }
    let obj = sel.child_by_field_name("operand")?;
    if sel.kind() != "selector_expression" || obj.kind() != "identifier" {
        return None;
    }
    let field = text(sel.child_by_field_name("field")?, src).into();
    if text(obj, src) == text(id, src) {
        Some(Update::Method(field, count))
    } else {
        Some(Update::OtherReceiver(text(obj, src).into(), field, count))
    }
}

// Allow common fluent selectors while bounding stack and serialized proof size.
const MAX_CHAIN_DEPTH: usize = 24;

struct Syntax<'a> {
    src: &'a [u8],
    cache: &'a Cache,
    steps: Vec<Step>,
    // Per-call syntax only. Never serialize node identities or share
    // this proof with another variable having the same initializer.
    paired_initializer: Option<usize>,
    rule: &'static str,
}
impl Syntax<'_> {
    fn validate_updates(
        &mut self,
        name: &str,
        scope: &std::ops::Range<usize>,
        init: Option<Node<'_>>,
    ) -> Option<()> {
        let writes = self.cache.writes.get(name)?;
        let mut updates = writes
            .iter()
            .filter(|w| scope.contains(&w.position))
            .peekable();
        if updates.peek().is_none() {
            return Some(());
        }
        if self.cache.indirect_write
            || self
                .cache
                .definitions
                .get(name)?
                .iter()
                .filter(|(_, r)| r == scope)
                .count()
                != 1
        {
            return None;
        }
        // A nested closure may write a captured variable at any time.
        // Keep the original eight-write cap except for repeated
        // two-receiver transitions, which are deduplicated below.
        let mut proof = Vec::new();
        for w in updates {
            if w.enclosing != scope.start || proof.len() >= 32 {
                return None;
            }
            proof.push(w.update.as_ref()?);
        }
        if matches!(self.steps.as_slice(), [Step::Result(_, 0, 1)])
            && proof.iter().any(|u| matches!(u, Update::OtherReceiver(..)))
        {
            return self.paired_updates(name, init?, scope, &proof);
        }
        if proof.len() > 8 && init.is_none_or(|rhs| self.paired_initializer != Some(rhs.id())) {
            return None;
        }
        if let [_, .., Step::Result(method, 0, 1)] = self.steps.as_slice() {
            if let Some(Update::Allocation(t)) = proof.first().copied() {
                if [t.as_str(), "new"].iter().any(|n| {
                    self.cache.names.contains(*n)
                        || self.cache.imports.as_ref().is_none_or(|i| i.contains(*n))
                }) || !proof
                    .iter()
                    .all(|u| matches!(u,Update::Allocation(n) if n==t))
                {
                    return None;
                }
                let step = Step::ResultOrNew(method.clone(), t.clone());
                *self.steps.last_mut()? = step;
                return Some(());
            }
        }
        let repeated = match self.steps.as_slice() {
            [Step::Type(_)] if init.is_some_and(|n| n.kind() == "type_assertion_expression") => {
                let wanted = text(init?.child_by_field_name("type")?, self.src);
                proof
                    .iter()
                    .all(|u| matches!(u, Update::Assertion(t) if t == wanted))
            }
            [Step::Invoke(first)] => proof
                .iter()
                .all(|u| matches!(u, Update::Factory(f, 1) if f == first)),
            [Step::Result(first, 0, arity)] => proof
                .iter()
                .all(|u| matches!(u, Update::Factory(f, count) if f == first && count == arity)),
            [Step::Instantiate(first, args, 0, arity)] => proof.iter().all(|u| {
                matches!(u, Update::Instantiate(f, a, count)
                    if f == first && a == args && count == arity)
            }),
            [.., Step::Result(method, 0, arity)] => init
                .and_then(|call| call.child_by_field_name("function"))
                .and_then(|f| f.child_by_field_name("operand"))
                .filter(|base| base.kind() == "identifier")
                .is_some_and(|base| {
                    let key = text(base, self.src);
                    // Reuse the proof only for the second variable
                    // whose declaration and writes we already checked.
                    let paired = init.is_some_and(|rhs| self.paired_initializer == Some(rhs.id()));
                    (!self.cache.writes.contains_key(key) || paired)
                        && self
                            .cache
                            .definitions
                            .get(key)
                            .is_some_and(|defs| defs.len() == 1)
                        && proof.iter().all(|u| {
                            matches!(u, Update::OtherReceiver(obj, m, count)
                                if obj == key && m == method && count == arity)
                        })
                }),
            _ => false,
        };
        if repeated {
            return Some(());
        }
        for update in proof {
            let Update::Method(method, count) = update else {
                return None;
            };
            self.steps.push(Step::SameResult(method.clone(), *count));
        }
        Some(())
    }
    // Do not follow mutable names recursively. Resolve a single pair
    // from two fresh declarations in one block, then validate every
    // assignment to both variables, including writes after the call.
    fn paired_updates(
        &mut self,
        name: &str,
        init: Node<'_>,
        scope: &std::ops::Range<usize>,
        proof: &[&Update],
    ) -> Option<()> {
        let src = self.src;
        let stmt = init.parent()?.parent()?;
        if stmt.kind() != "short_var_declaration"
            || stmt.parent()?.kind() != "block"
            || one(children(stmt.child_by_field_name("left")?)).is_none()
            || self.cache.definitions.get(name)?.len() != 1
        {
            return None;
        }

        let peer = proof.iter().find_map(|u| match u {
            Update::OtherReceiver(obj, _, 1) => Some(obj.as_str()),
            _ => None,
        })?;
        let [(id, enclosing)] = self.cache.definitions.get(peer)?.as_slice() else {
            return None;
        };
        if enclosing != scope {
            return None;
        }
        let mut other = stmt.next_named_sibling()?;
        while other.id() != *id {
            other = other.next_named_sibling()?;
        }
        if other.kind() != "short_var_declaration"
            || one(children(other.child_by_field_name("left")?)).is_none()
        {
            return None;
        }
        let rhs = one(children(other.child_by_field_name("right")?))?;
        let selector = rhs.child_by_field_name("function")?;
        if rhs.kind() != "call_expression"
            || selector.kind() != "selector_expression"
            || text(selector.child_by_field_name("operand")?, src) != name
        {
            return None;
        }
        let open = text(selector.child_by_field_name("field")?, src);
        if let Some(writes) = self.cache.writes.get(peer) {
            if writes.len() + proof.len() > 32 {
                return None;
            }
            for write in writes {
                if write.enclosing != scope.start || write.position < other.end_byte() {
                    return None;
                }
                let Update::OtherReceiver(obj, method, 1) = write.update.as_ref()? else {
                    return None;
                };
                if obj != name || method != open {
                    return None;
                }
            }
        }
        if self.cache.writes.get(name)?.iter().any(|w| {
            w.position < stmt.end_byte()
                || (w.position < other.end_byte()
                    && matches!(w.update, Some(Update::OtherReceiver(..))))
        }) {
            return None;
        }

        // Branches can repeat an identical transition. Check every
        // write above but persist a bounded set of signature constraints.
        let mut seen = Vec::new();
        for u in proof {
            let key = match u {
                Update::Method(m, n) => (false, m.as_str(), *n),
                Update::OtherReceiver(obj, m, 1) if obj == peer => (true, m.as_str(), 1),
                _ => return None,
            };
            if !seen.contains(&key) {
                if seen.len() == 8 {
                    return None;
                }
                seen.push(key);
            }
        }
        self.paired_initializer = Some(rhs.id());
        for (pair, method, n) in seen {
            self.steps.push(if pair {
                Step::RoundTrip(open.into(), method.into())
            } else {
                Step::SameResult(method.into(), n)
            });
        }
        Some(())
    }

    fn named(&mut self, t: Node<'_>, rule: &'static str) -> Option<()> {
        let declared = DeclaredType::parse(t, self.src)?;
        let name = declared.name();
        if name == "_" || self.cache.names.contains(name) {
            return None;
        }
        self.rule = rule;
        self.steps.push(Step::Type(declared));
        Some(())
    }
    fn instantiate(&mut self, name: &str, args: usize, index: usize, count: usize) -> Option<()> {
        if self.cache.names.contains(name) || matches!(name, "_" | "make" | "new") || args == 0 {
            return None;
        }
        self.rule = "go_factory";
        self.steps
            .push(Step::Instantiate(name.into(), args, index, count));
        Some(())
    }
    fn value(&mut self, n: Node<'_>, index: usize, count: usize, depth: usize) -> Option<()> {
        if depth > MAX_CHAIN_DEPTH {
            return None;
        }
        let src = self.src;
        if count == 2 && index == 0 && n.kind() == "index_expression" {
            // Only the value of a fresh comma-ok declaration has the
            // element type. The caller checks scope and prior bindings.
            let init = n.parent()?.parent()?;
            let lhs = init.child_by_field_name("left")?;
            let mut vars = children(lhs);
            let value = vars.next()?;
            let ok = vars.next()?;
            if init.kind() != "short_var_declaration"
                || value.kind() != "identifier"
                || ok.kind() != "identifier"
                || text(value, src) == text(ok, src)
                || vars.next().is_some()
            {
                return None;
            }
            self.value(n.child_by_field_name("operand")?, 0, 1, depth + 1)?;
            self.steps.push(Step::MapValue);
            self.rule = "go_map_value";
            return Some(());
        }
        if count != 1
            && !matches!(n.kind(), "call_expression" | "type_conversion_expression")
            && !(count == 2 && index == 0 && n.kind() == "type_assertion_expression")
        {
            return None;
        }
        match n.kind() {
            "identifier" => self.lookup(n, depth + 1),
            "composite_literal" => self.named(n.child_by_field_name("type")?, "go_literal"),
            "type_assertion_expression" => {
                self.named(n.child_by_field_name("type")?, "go_assertion")
            }
            "parenthesized_expression" => self.value(children(n).next()?, 0, 1, depth + 1),
            "unary_expression" if n.child(0)?.kind() == "*" => {
                let v = n.child_by_field_name("operand")?;
                if v.kind() != "selector_expression" {
                    return None;
                }
                self.value(v, 0, 1, depth + 1)?;
                self.steps.push(Step::Dereference);
                Some(())
            }
            "unary_expression" if n.child(0)?.kind() == "&" => {
                let v = n.child_by_field_name("operand")?;
                if !matches!(
                    v.kind(),
                    "composite_literal" | "identifier" | "selector_expression" | "index_expression"
                ) {
                    return None;
                }
                self.value(v, 0, 1, depth + 1)
            }
            "index_expression" => {
                self.value(n.child_by_field_name("operand")?, 0, 1, depth + 1)?;
                self.steps.push(Step::Element);
                self.rule = "go_index";
                Some(())
            }
            "selector_expression" => {
                self.value(n.child_by_field_name("operand")?, 0, 1, depth + 1)?;
                self.steps.push(Step::Field(
                    text(n.child_by_field_name("field")?, src).into(),
                ));
                self.rule = "go_field";
                Some(())
            }
            // Tree-sitter also parses F[T](v) as a conversion. Require
            // an actual unique generic function before following a result.
            "type_conversion_expression" => {
                let t = n.child_by_field_name("type")?;
                if t.kind() != "generic_type" {
                    return None;
                }
                let (name, args) = instantiated(t, src)?;
                self.instantiate(name, args, index, count)
            }
            "call_expression" => {
                let fun = n.child_by_field_name("function")?;
                if let Some(args) = n.child_by_field_name("type_arguments") {
                    if fun.kind() != "identifier" {
                        return None;
                    }
                    return self.instantiate(text(fun, src), children(args).count(), index, count);
                }
                let name = match fun.kind() {
                    "identifier" => {
                        let name = text(fun, src);
                        if count == 1
                            && index == 0
                            && !matches!(name, "make" | "new" | "_")
                            && unary_call(n)
                        {
                            if self.cache.names.contains(name) {
                                self.cache.fresh_binding(n, name, src)?;
                            }
                            self.rule = "go_named_call";
                            self.steps.push(Step::Invoke(name.into()));
                            return Some(());
                        }
                        if self.cache.names.contains(name) {
                            return None;
                        }
                        if name == "make" {
                            if count != 1 || self.cache.imports.as_ref()?.contains(name) {
                                return None;
                            }
                            let arg = children(n.child_by_field_name("arguments")?).next()?;
                            let t = DeclaredType::parse(arg, src)?;
                            if self.cache.names.contains(t.name()) || t.name() == "_" {
                                return None;
                            }
                            self.rule = "go_make";
                            self.steps.push(Step::Make(t));
                            return Some(());
                        }
                        if name == "new" {
                            if count != 1 || self.cache.imports.as_ref()?.contains("new") {
                                return None;
                            }
                            let arg = one(children(n.child_by_field_name("arguments")?))?;
                            let owner = match arg.kind() {
                                "identifier" | "type_identifier" => {
                                    DeclaredType::Named(text(arg, src).into())
                                }
                                "generic_type" => DeclaredType::parse(arg, src)?,
                                _ => return None,
                            };
                            if owner.name() == "_" || self.cache.names.contains(owner.name()) {
                                return None;
                            }
                            self.rule = "go_new";
                            self.steps.push(Step::Allocate(owner));
                            return Some(());
                        }
                        self.rule = "go_factory";
                        name
                    }
                    "selector_expression" => {
                        self.value(fun.child_by_field_name("operand")?, 0, 1, depth + 1)?;
                        self.rule = "go_method_result";
                        text(fun.child_by_field_name("field")?, src)
                    }
                    _ => return None,
                };
                self.steps.push(Step::Result(name.into(), index, count));
                Some(())
            }
            _ => None,
        }
    }

    // Walk the enclosing scopes, considering declarations only after their
    // initializers. Reject unsupported binders instead of escaping to an outer name.
    fn lookup(&mut self, id: Node<'_>, depth: usize) -> Option<()> {
        let src = self.src;
        let name = text(id, src);
        if name == "_" || depth > MAX_CHAIN_DEPTH {
            return None;
        }
        let mut child = id;
        while let Some(scope) = child.parent() {
            match scope.kind() {
                "var_spec_list" | "const_declaration" | "type_declaration" => return None,
                "block" | "expression_case" | "type_case" | "default_case"
                | "communication_case" => {
                    let mut prev = child.prev_named_sibling();
                    while let Some(stmt) = prev {
                        prev = stmt.prev_named_sibling();
                        // A statement label does not introduce a new scope.
                        if stmt.kind() == "labeled_statement" {
                            // The scope of a labeled loop, including its
                            // initializer, ends before the next statement.
                            if children(stmt).any(|v| v.kind() == "for_statement") {
                                continue;
                            }
                            return None;
                        }
                        match stmt.kind() {
                            "short_var_declaration" => {
                                let left = stmt.child_by_field_name("left")?;
                                if let Some(i) = position(left, name, src) {
                                    let count = children(left).count();
                                    let right = stmt.child_by_field_name("right")?;
                                    let guarded = count > 1
                                        || children(right).any(|v| {
                                            matches!(
                                                v.kind(),
                                                "call_expression"
                                                    | "type_conversion_expression"
                                                    | "type_assertion_expression"
                                            )
                                        });
                                    let origin = if guarded {
                                        Some(self.cache.origin(stmt, name, count > 1)?)
                                    } else {
                                        None
                                    };
                                    if children(right).count() == 1 {
                                        self.value(children(right).next()?, i, count, depth + 1)?;
                                    } else {
                                        self.value(children(right).nth(i)?, 0, 1, depth + 1)?;
                                    }
                                    if let Some(scope) = origin.filter(|_| {
                                        // A fresh short declaration cannot be in scope in
                                        // a preceding closure, even if that closure runs later.
                                        self.cache.writes.get(name).is_some_and(|writes| {
                                            writes.iter().any(|w| w.position >= stmt.end_byte())
                                        })
                                    }) {
                                        self.validate_updates(
                                            name,
                                            scope,
                                            one(children(right)).filter(|_| i == 0),
                                        )?;
                                    }
                                    return Some(());
                                }
                            }
                            "var_declaration" | "type_declaration" | "const_declaration" => {
                                for v in children(stmt).flat_map(|n| {
                                    if n.kind() == "var_spec_list" {
                                        children(n).collect()
                                    } else {
                                        vec![n]
                                    }
                                }) {
                                    if binds(v, name, src) {
                                        if v.kind() != "var_spec" {
                                            return None;
                                        }
                                        if let Some(t) = v.child_by_field_name("type") {
                                            return self.named(t, "go_variable");
                                        }
                                        if v.children_by_field_name("name", &mut v.walk()).count()
                                            != 1
                                        {
                                            return None;
                                        }
                                        return self.value(
                                            children(v.child_by_field_name("value")?).next()?,
                                            0,
                                            1,
                                            depth + 1,
                                        );
                                    }
                                }
                            }
                            "receive_statement"
                                if stmt
                                    .child_by_field_name("left")
                                    .and_then(|lhs| position(lhs, name, src))
                                    .is_some() =>
                            {
                                return None
                            }
                            _ => {}
                        }
                    }
                }
                "if_statement"
                | "for_statement"
                | "expression_switch_statement"
                | "type_switch_statement" => {
                    // A range target, type switch alias or initializer may
                    // shadow an outer variable, including in nested functions.
                    for header in children(scope) {
                        let inner = if header.kind() == "for_clause" {
                            header.child_by_field_name("initializer").unwrap_or(header)
                        } else {
                            header
                        };
                        if !matches!(inner.kind(), "range_clause" | "short_var_declaration") {
                            continue;
                        }
                        let Some(lhs) = inner.child_by_field_name("left") else {
                            continue;
                        };
                        let Some(index) = position(lhs, name, src) else {
                            continue;
                        };
                        if scope.kind() == "for_statement"
                            && header.kind() == "for_clause"
                            && inner.kind() == "short_var_declaration"
                        {
                            return self.loop_receiver(scope, header, inner, name);
                        }
                        // An if initializer has a fresh implicit scope.
                        // Neither the second (bool) result nor the value of
                        // an outer binding can establish a receiver here.
                        if scope.kind() == "if_statement"
                            && inner.kind() == "short_var_declaration"
                            && scope.child_by_field_name("initializer") == Some(inner)
                        {
                            if child == inner {
                                continue;
                            }
                            let count = children(lhs).count();
                            let rhs = one(children(inner.child_by_field_name("right")?))?;
                            if index != 0
                                || self.cache.indirect_write
                                || self.cache.writes.contains_key(name)
                                || !matches!(
                                    (count, rhs.kind()),
                                    (1, "call_expression" | "index_expression")
                                        | (2, "type_assertion_expression" | "index_expression")
                                )
                            {
                                return None;
                            }
                            return self.value(rhs, 0, count, depth + 1);
                        }
                        // Only the second variable declared by := gets
                        // the element type. The key is not the value.
                        // An assignment into an existing interface does
                        // not establish a concrete receiver.
                        if inner.kind() != "range_clause" {
                            return None;
                        }
                        if child == inner {
                            // The new names do not scope over the RHS.
                            continue;
                        }
                        if index != 1
                            || children(lhs).count() != 2
                            || !inner.children(&mut inner.walk()).any(|c| c.kind() == ":=")
                            || self.cache.writes.contains_key(name)
                        {
                            return None;
                        }
                        self.value(inner.child_by_field_name("right")?, 0, 1, depth + 1)?;
                        self.steps.push(Step::Element);
                        self.rule = "go_range_value";
                        return Some(());
                    }
                    if scope
                        .child_by_field_name("alias")
                        .is_some_and(|a| text(a, src) == name || position(a, name, src).is_some())
                    {
                        return None;
                    }
                }
                "method_declaration" | "function_declaration" | "func_literal" => {
                    for (field, rule) in [
                        ("receiver", "go_receiver"),
                        ("parameters", "go_parameter"),
                        ("result", "go_named_result"),
                    ] {
                        if let Some(list) = scope
                            .child_by_field_name(field)
                            .filter(|l| l.kind() == "parameter_list")
                        {
                            for param in children(list) {
                                if binds(param, name, src) {
                                    if param.kind() == "variadic_parameter_declaration"
                                        && field == "parameters"
                                    {
                                        let t = DeclaredType::collection(
                                            param.child_by_field_name("type")?,
                                            src,
                                        )?;
                                        if t.name() == "_" || self.cache.names.contains(t.name()) {
                                            return None;
                                        }
                                        self.steps.push(Step::Type(t));
                                        self.rule = "go_variadic";
                                        return Some(());
                                    }
                                    if param.kind() != "parameter_declaration" {
                                        return None;
                                    }
                                    let t = param.child_by_field_name("type")?;
                                    if field == "receiver"
                                        && !self.cache.unshadowed_receiver(
                                            scope.child_by_field_name("body")?,
                                            id,
                                            name,
                                            src,
                                        )
                                    {
                                        self.named(t, rule)?;
                                        return self.receiver_updates(scope, name, t);
                                    }
                                    if field == "result"
                                        && scope.kind() == "function_declaration"
                                        && !super::unshadowed(
                                            scope.child_by_field_name("body")?,
                                            id,
                                            name,
                                            Some(t),
                                            src,
                                        )
                                    {
                                        return self.result_update(scope, id, name, t);
                                    }
                                    return self.named(t, rule);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
            child = scope;
        }
        // Delay lookup until the package is complete. Retain only the
        // name, so a factory or declaration edit can invalidate the binding.
        self.rule = "go_package_variable";
        self.steps.push(Step::Global(name.into()));
        Some(())
    }
}

pub(super) fn annotate(
    call: Node<'_>,
    meta: &mut HashMap<String, String>,
    src: &[u8],
    cache: &mut Cache,
) {
    let Some(obj) = call
        .child_by_field_name("function")
        .and_then(|n| n.child_by_field_name("operand"))
    else {
        return;
    };
    let mut decl = call;
    while !matches!(decl.kind(), "function_declaration" | "method_declaration") {
        if decl.kind() == "var_declaration"
            && decl.parent().is_some_and(|p| p.kind() == "source_file")
        {
            break;
        }
        let Some(p) = decl.parent() else { return };
        decl = p;
    }
    if decl.descendant_count() > 12000 || decl.has_error() {
        return;
    }
    let generic = !plain(decl, src);
    if receiver(decl).is_some_and(|r| generic && instantiated(r, src).is_none()) {
        return;
    }
    cache.prepare(decl, src);
    let mut syntax = Syntax {
        src,
        cache,
        steps: Vec::new(),
        paired_initializer: None,
        rule: "",
    };
    if syntax.value(obj, 0, 1, 0).is_none() {
        return;
    }
    // In a generic body a bare name could be a renamed type parameter.
    // Require explicit type arguments and verify the local origin again
    // when binding. An instantiated factory still needs a unique matching
    // signature with a concrete result, and make must be the built-in.
    if generic {
        match syntax.steps.first() {
            Some(Step::Type(t) | Step::Make(t) | Step::Allocate(t)) if t.instantiation() => {}
            Some(Step::Instantiate(..)) => {}
            _ => return,
        }
    }
    if let Some(imports) = cache.imports.as_ref() {
        let origin = match syntax.steps.first() {
            Some(Step::Type(t) | Step::Make(t) | Step::Allocate(t)) => Some(t.name()),
            Some(
                Step::Instantiate(x, ..)
                | Step::Invoke(x)
                | Step::Global(x)
                | Step::Result(x, _, _),
            ) => Some(x.as_str()),
            _ => None,
        };
        // A valid file cannot dot-import a name also declared at package
        // scope (Go checker, resolver.go). Only use this for a direct
        // single-result call. Selection still requires its unique local
        // type or factory declaration and method. Never assume a built-in or
        // treat an imported function as a local constructor.
        if (imports.contains(".")
            && !matches!(
                syntax.steps.first(),
                Some(Step::Result(_, 0, 1) | Step::Invoke(_))
            ))
            || origin.is_some_and(|x| imports.contains(x))
        {
            return;
        }
    }
    if syntax.rule == "go_named_call" {
        if let [Step::Invoke(name), ..] = syntax.steps.as_slice() {
            meta.insert("go_invoked".into(), name.clone());
        }
    }
    // A constant is not addressable. Keep only a direct identifier or a
    // single immediate value-method result, never an alias of a local.
    if let [Step::Global(name), Step::Result(_, 0, 1)] = syntax.steps.as_slice() {
        if obj.kind() == "call_expression"
            && obj
                .child_by_field_name("function")
                .and_then(|f| f.child_by_field_name("operand"))
                .is_some_and(|id| id.kind() == "identifier" && text(id, src) == name)
            && obj
                .child_by_field_name("arguments")
                .is_some_and(|a| children(a).next().is_none())
        {
            meta.insert("go_constant_call".into(), name.clone());
        }
    }
    if let [Step::Global(name)] = syntax.steps.as_slice() {
        if obj.kind() == "identifier" && text(obj, src) == name {
            meta.insert("go_global".into(), name.clone());
        }
    }
    if let Ok(path) = serde_json::to_string(&syntax.steps) {
        meta.insert("go_chain".into(), path);
        meta.insert("receiver_hint".into(), syntax.rule.into());
    }
}

fn one<T>(mut it: impl Iterator<Item = T>) -> Option<T> {
    let value = it.next()?;
    it.next().is_none().then_some(value)
}

// One view for production files and one for in-package tests. A view
// borrows only the declarations of this pass. Never carry a selection
// across an edit or let a test-only declaration resolve a production call.
#[derive(Default)]
pub(crate) struct Packages<'d> {
    by_file: HashMap<&'d str, usize>,
    scopes: Vec<Package<'d>>,
}

#[derive(Default)]
struct Package<'d> {
    guarded: bool,
    owners: HashMap<&'d str, Option<&'d Owner>>,
    generic_functions: HashMap<&'d str, usize>,
    variables: HashMap<&'d str, Option<&'d Variable>>,
    methods: HashMap<&'d str, HashSet<&'d str>>,
    value_results: HashSet<(&'d str, &'d str)>,
    results: HashMap<&'d str, HashMap<&'d str, Option<&'d [DeclaredType]>>>,
    opaque: HashSet<&'d str>,
    unproven: HashSet<&'d str>,
    shadowed_scalars: HashSet<&'d str>,
    unavailable: HashSet<&'d str>,
    shadows_new: bool,
    shadows_make: bool,
}

fn record<'a, T: ?Sized>(
    table: &mut HashMap<&'a str, Option<&'a T>>,
    key: &'a str,
    value: Option<&'a T>,
) {
    // An unavailable declaration still vetoes a unique match.
    table.entry(key).and_modify(|x| *x = None).or_insert(value);
}

impl<'d> Packages<'d> {
    pub(in crate::indexer) fn package_function<'a>(
        &self,
        caller: &str,
        name: &str,
        items: &[&'a CodeNode],
        files: &HashMap<String, Declarations>,
    ) -> Option<&'a CodeNode> {
        self.function(caller, name, items, files, false)
    }
    pub(in crate::indexer) fn sole_guarded_body<'a>(
        &self,
        caller: &str,
        name: &str,
        items: &[&'a CodeNode],
        files: &HashMap<String, Declarations>,
    ) -> Option<&'a CodeNode> {
        self.function(caller, name, items, files, true)
    }
    fn function<'a>(
        &self,
        caller: &str,
        name: &str,
        items: &[&'a CodeNode],
        files: &HashMap<String, Declarations>,
        guarded: bool,
    ) -> Option<&'a CodeNode> {
        let src = files.get(caller)?;
        let guard = src.function_guard();
        let d = src.active()?;
        let scope = self.scopes.get(*self.by_file.get(caller)?)?;
        if name == "init"
            || name == "_"
            || scope.owners.contains_key(name)
            || scope.variables.contains_key(name)
            || (!guarded && scope.unavailable.contains(name))
            || guarded && guard.is_some()
        {
            return None;
        }
        let mut seen = None;
        for item in items.iter().copied().filter(|n| {
            n.kind == NodeKind::Function
                && std::path::Path::new(&n.file_path).parent()
                    == std::path::Path::new(caller).parent()
                && (caller.ends_with("_test.go") || !n.file_path.ends_with("_test.go"))
        }) {
            let raw = files.get(&item.file_path)?;
            if raw.under(&item.file_path, guard).is_none() {
                continue;
            }
            let decl = raw.active()?;
            if decl.package != d.package {
                continue;
            }
            if !eligible_file(&item.file_path)
                || seen.is_some()
                || !decl
                    .functions
                    .iter()
                    .any(|(key, line)| key == name && *line == item.start_line)
            {
                return None;
            }
            if raw.function_guard().is_some() && raw.function_guard() != guard && !guarded {
                return None;
            }
            seen = Some((item, raw.function_guard().is_some()));
        }
        let (item, gated) = seen?;
        (!guarded || gated).then_some(item)
    }

    // Only after selection: T(x) has identical syntax for two distinct
    // proofs, and a later edit to another file can change which one applies.
    pub(crate) fn invocation_kind(&self, path: &str, name: &str) -> &'static str {
        if self
            .by_file
            .get(path)
            .is_some_and(|i| self.scopes[*i].owners.contains_key(name))
        {
            "go_conversion"
        } else {
            "go_factory"
        }
    }

    pub(crate) fn global_kind(&self, path: &str, name: &str) -> &'static str {
        match self
            .by_file
            .get(path)
            .and_then(|i| self.scopes[*i].variables.get(name))
        {
            Some(Some(Variable::Constant(_) | Variable::ConstantAlias(_))) => "go_package_constant",
            _ => "go_package_variable",
        }
    }

    pub(crate) fn build(files: &'d HashMap<String, Declarations>) -> Self {
        let mut views = Self::default();
        let mut by_dir = HashMap::<_, Vec<(&str, &Declarations)>>::new();
        for (path, d) in files {
            by_dir
                .entry(std::path::Path::new(path).parent())
                .or_default()
                .push((path, d));
        }
        for siblings in by_dir.values() {
            let mut keys = HashMap::new();
            for &(path, raw) in siblings {
                let version = raw.guard();
                let Some(decl) = raw.under(path, version) else {
                    continue;
                };
                if decl.package.is_empty() || !eligible_file(path) {
                    continue;
                }
                let test = path.ends_with("_test.go");
                let index = *keys
                    .entry((&decl.package, test, version))
                    .or_insert_with(|| {
                        let mut scope = Package {
                            guarded: version.is_some(),
                            ..Package::default()
                        };
                        let mut concrete = HashSet::new();
                        for &(file, raw) in siblings {
                            let Some(d) = raw.under(file, version) else {
                                continue;
                            };
                            if (!test && file.ends_with("_test.go"))
                                || (!d.package.is_empty() && d.package != decl.package)
                            {
                                continue;
                            }
                            scope
                                .shadowed_scalars
                                .extend(d.local.shadowed_scalars.iter().map(String::as_str));
                            scope
                                .unavailable
                                .extend(d.local.unavailable.iter().map(String::as_str));
                            scope.shadows_new |= d.local.shadows_new;
                            scope.shadows_make |= d.local.shadows_make;
                            scope
                                .opaque
                                .extend(d.local.opaque_methods.iter().map(String::as_str));
                            if d.package.is_empty() {
                                continue;
                            }
                            let eligible = eligible_file(file);
                            for owner in &d.local.types {
                                if owner.concrete {
                                    concrete.insert(owner.name.as_str());
                                }
                                record(
                                    &mut scope.owners,
                                    &owner.name,
                                    (eligible && owner.concrete).then_some(owner),
                                );
                            }
                            for (name, v) in &d.local.variables {
                                record(&mut scope.variables, name, eligible.then_some(v));
                            }
                            for (ty, m, _) in &d.methods {
                                scope.methods.entry(ty).or_default().insert(m);
                            }
                            for (name, arity) in &d.local.generic_functions {
                                scope.generic_functions.insert(name, *arity);
                            }
                            for (idx, (ty, m, res)) in d.local.results.iter().enumerate() {
                                if eligible && d.local.value_results.binary_search(&idx).is_ok() {
                                    scope.value_results.insert((ty, m));
                                }
                                record(
                                    scope.results.entry(ty).or_default(),
                                    m,
                                    eligible.then_some(res.as_slice()),
                                );
                            }
                        }
                        for (&ty, methods) in &scope.methods {
                            if !concrete.contains(ty) {
                                scope.unproven.extend(methods);
                            }
                        }
                        views.scopes.push(scope);
                        views.scopes.len() - 1
                    });
                views.by_file.insert(path, index);
            }
        }
        views
    }
}

#[derive(Clone, Copy)]
enum Binding<'d> {
    Named(&'d Owner),
    NamedMap(&'d Owner),
    Inline(&'d Inline),
    Map(&'d Owner),
    Collection(&'d Owner),
    Outer(Outer, &'d Owner),
    Sequence(&'d Owner, &'d Owner),
}
impl<'d> Binding<'d> {
    fn named(self) -> Option<&'d Owner> {
        match self {
            Self::Named(owner) | Self::NamedMap(owner) | Self::Sequence(owner, _) => Some(owner),
            Self::Inline(_) | Self::Map(_) | Self::Collection(_) | Self::Outer(..) => None,
        }
    }
}
impl<'d> Package<'d> {
    fn instantiated(&self, base: &str, arguments: usize) -> Option<&'d Owner> {
        let owner = self.owners.get(base).copied().flatten()?;
        (owner.parameters == Some(arguments) && !self.unavailable.contains(base)).then_some(owner)
    }
    fn declared(&self, t: &DeclaredType) -> Option<Binding<'d>> {
        Some(match t {
            DeclaredType::Named(name) => {
                let owner = self.owner(name)?;
                if owner.map {
                    Binding::NamedMap(owner)
                } else {
                    Binding::Named(owner)
                }
            }
            DeclaredType::Pointer { pointer } => Binding::Named(self.owner(pointer)?),
            DeclaredType::Instantiated { base, arguments } => {
                Binding::Named(self.instantiated(base, *arguments)?)
            }
            DeclaredType::Collection {
                element,
                arguments,
                map,
                outer,
                ..
            } => {
                let item = match arguments {
                    Some(n) => self.instantiated(element, *n)?,
                    None => self.owner(element)?,
                };
                match outer {
                    None if *map => Binding::Map(item),
                    None => Binding::Collection(item),
                    Some(outer) => Binding::Outer(*outer, item),
                }
            }
        })
    }
    fn field(&self, base: Binding<'d>, field: &str) -> Option<Binding<'d>> {
        if let Binding::Inline(record) = base {
            let (_, t) = one(record.fields.iter().filter(|(n, _)| n == field))?;
            return self.declared(t);
        }
        let owner = self.member(base.named()?, field, true)?;
        // Check uniqueness against every field, including opaque siblings.
        let (_, t) = one(owner.fields.iter().filter(|(n, _)| n == field))?;
        if let Some(record) = owner
            .inline
            .iter()
            .find(|r| r.names.iter().any(|n| n == field))
        {
            return Some(Binding::Inline(record));
        }
        let binding = self.declared(t)?;
        let Some(seq) = binding.named().filter(|x| x.sequence) else {
            return Some(binding);
        };
        let element = one(owner
            .field_arguments
            .iter()
            .filter(|(name, _, _)| name == field))
        .and_then(|(_, base, n)| self.instantiated(base, *n));
        Some(element.map_or(binding, |item| Binding::Sequence(seq, item)))
    }
    fn variable(&self, name: &str) -> Option<Binding<'d>> {
        if self.unavailable.contains(name) {
            return None;
        }
        match self.variables.get(name).copied().flatten()? {
            Variable::Declared(t) => self.declared(t),
            Variable::Factory(f) => self.result(None, f, 0, 1),
            Variable::Unary(f) => self.invoke(f),
            Variable::Opaque | Variable::Constant(_) | Variable::ConstantAlias(_) => None,
        }
    }
    fn constant(&self, initial: &str) -> Option<&'d Owner> {
        let mut name = initial;
        // Bounded lookups also reject cycles and aliases to ordinary variables.
        for _ in 0..8 {
            if self.unavailable.contains(name)
                || self.owners.contains_key(name)
                || self.results.get("").is_some_and(|fs| fs.contains_key(name))
            {
                return None;
            }
            match self.variables.get(name).copied().flatten()? {
                Variable::Constant(ty) => {
                    if self.unavailable.contains(ty.as_str())
                        || self.variables.contains_key(ty.as_str())
                        || self
                            .results
                            .get("")
                            .is_some_and(|fs| fs.contains_key(ty.as_str()))
                    {
                        return None;
                    }
                    return self.owner(ty).filter(|owner| owner.scalar.is_some());
                }
                Variable::ConstantAlias(next) => name = next,
                _ => return None,
            }
        }
        None
    }
    fn invoke(&self, name: &str) -> Option<Binding<'d>> {
        if !self.owners.contains_key(name) {
            return self.result(None, name, 0, 1);
        }
        if self.variables.contains_key(name)
            || self.unavailable.contains(name)
            || self.results.get("").is_some_and(|fs| fs.contains_key(name))
        {
            return None;
        }
        self.owner(name).map(Binding::Named)
    }
    fn owner(&self, name: &str) -> Option<&'d Owner> {
        let owner = self.owners.get(name).copied().flatten()?;
        if owner.parameters.is_some()
            // A guarded sibling can shadow an owner even when the
            // caller itself has no build constraint.
            || self.unavailable.contains(name)
            || owner
                .scalar
                .as_ref()
                .is_some_and(|v| self.shadowed_scalars.contains(v.as_str()))
        {
            return None;
        }
        Some(owner)
    }
    fn receiver(&self, owner: &'d Owner, member: &str) -> Option<&'d Owner> {
        self.member(owner, member, false)
    }
    // Methods and fields use one selector namespace. An entry of the
    // other kind at the same or a shallower depth blocks resolution.
    fn member(&self, owner: &'d Owner, member: &str, field: bool) -> Option<&'d Owner> {
        if self.guarded && self.opaque.contains(member) {
            return None;
        }
        let matches = |base: &Owner| {
            let has_field = base.fields.iter().any(|(x, _)| x == member);
            let has_method = self
                .methods
                .get(base.name.as_str())
                .is_some_and(|m| m.contains(member));
            if field {
                (!has_method).then_some(has_field)
            } else {
                (!has_field).then_some(has_method)
            }
        };
        if matches(owner)? {
            return Some(owner);
        }
        if owner.parameters.is_some()
            || owner.embedded.is_empty()
            || self.opaque.contains(member)
            || self.unproven.contains(member)
        {
            return None;
        }
        // A selector uses the shallowest level containing the member.
        // Keep both paths through a diamond: even the same declaration
        // reached twice is ambiguous. An unknown sibling might contribute
        // a method at the same level, or a field masking a deeper method.
        // Bound total paths, including cycles through embedded pointers.
        const MAX_PATHS: usize = 64;
        let mut frontier = vec![owner];
        let mut left = MAX_PATHS;
        loop {
            let mut found = None;
            let mut next = Vec::new();
            for outer in frontier {
                left = left.checked_sub(outer.embedded.len())?;
                for name in &outer.embedded {
                    let base = self.owner(name)?;
                    if matches(base)? && found.replace(base).is_some() {
                        return None;
                    }
                    if !base.embedded.is_empty() {
                        next.push(base);
                    }
                }
            }
            if found.is_some() || next.is_empty() {
                return found;
            }
            frontier = next;
        }
    }
    fn direct_result(&self, owner: &'d Owner, method: &str) -> Option<&'d Owner> {
        if owner.parameters.is_some()
            || self.opaque.contains(method)
            || self.receiver(owner, method)?.name != owner.name
        {
            return None;
        }
        self.result(Some(owner), method, 0, 1)?.named()
    }
    fn result(
        &self,
        owner: Option<&Owner>,
        name: &str,
        index: usize,
        count: usize,
    ) -> Option<Binding<'d>> {
        if self.guarded && owner.is_none() && self.unavailable.contains(name) {
            return None;
        }
        let ty = owner.map_or("", |o| o.name.as_str());
        let out = self.results.get(ty)?.get(name).copied().flatten()?;
        if out.len() != count {
            return None;
        }
        self.declared(out.get(index)?)
    }
}

pub(super) fn select<'a>(
    edge: &CodeEdge,
    candidates: &[&'a CodeNode],
    files: &HashMap<String, Declarations>,
    packages: &Packages<'_>,
) -> Option<&'a CodeNode> {
    let meta = edge.metadata.as_ref()?;
    let encoded = meta.get("go_chain")?;
    let caller = &edge.file_path;
    let source = files.get(caller)?;
    let version = source.guard();
    let pkg = &source.under(caller, version)?.package;
    if pkg.is_empty() || !eligible_file(caller) {
        return None;
    }
    let parent = std::path::Path::new(caller).parent();
    let visible = |p: &str| {
        std::path::Path::new(p).parent() == parent
            && (!p.ends_with("_test.go") || caller.ends_with("_test.go"))
    };
    let scope = &packages.scopes[*packages.by_file.get(caller.as_str())?];
    let steps: Vec<Step> = serde_json::from_str(encoded).ok()?;
    let mut current: Option<Binding> = None;
    let mut constant = false;
    for s in steps {
        current = Some(match s {
            Step::Invoke(name) => scope.invoke(&name)?,
            Step::Instantiate(name, arguments, index, count) => {
                if scope.generic_functions.get(name.as_str()) != Some(&arguments)
                    || scope.owners.contains_key(name.as_str())
                    || scope.variables.contains_key(name.as_str())
                    || scope.unavailable.contains(name.as_str())
                {
                    return None;
                }
                scope.result(None, &name, index, count)?
            }
            Step::Allocate(t) => {
                if scope.shadows_new {
                    return None;
                }
                scope.declared(&t)?
            }
            Step::Make(t) => {
                if scope.shadows_make {
                    return None;
                }
                scope.declared(&t)?
            }
            Step::Type(t) => scope.declared(&t)?,
            Step::MapValue => match current? {
                Binding::Map(value) => Binding::Named(value),
                Binding::NamedMap(owner) => scope.declared(owner.element.as_ref()?)?,
                _ => return None,
            },
            Step::Element => match current? {
                Binding::Named(owner) | Binding::NamedMap(owner) => {
                    scope.declared(owner.element.as_ref()?)?
                }
                Binding::Map(element)
                | Binding::Collection(element)
                | Binding::Sequence(_, element) => Binding::Named(element),
                Binding::Outer(Outer::Collection, element) => Binding::Collection(element),
                Binding::Inline(_) | Binding::Outer(Outer::Pointer, _) => return None,
            },
            Step::Dereference => {
                let Binding::Outer(Outer::Pointer, element) = current? else {
                    return None;
                };
                Binding::Collection(element)
            }
            Step::Global(name) => {
                if let Some(binding) = scope.variable(&name) {
                    binding
                } else {
                    if meta.get("go_global") != Some(&name)
                        && meta.get("go_constant_call") != Some(&name)
                    {
                        return None;
                    }
                    constant = true;
                    Binding::Named(scope.constant(&name)?)
                }
            }
            Step::Field(field) => scope.field(current?, &field)?,
            Step::FactoryReturns(name, expected, pointer) => {
                if scope.unavailable.contains(name.as_str())
                    || scope.owners.contains_key(name.as_str())
                    || scope.variables.contains_key(name.as_str())
                    || scope.generic_functions.contains_key(name.as_str())
                {
                    return None;
                }
                let [first] = scope
                    .results
                    .get("")?
                    .get(name.as_str())
                    .copied()
                    .flatten()?
                else {
                    return None;
                };
                if matches!(first, DeclaredType::Pointer { .. }) != pointer
                    || scope.declared(first)?.named()?.name != expected
                {
                    return None;
                }
                current?
            }
            Step::ResultOrNew(method, t) => {
                if scope.shadows_new
                    || scope.opaque.contains(method.as_str())
                    || scope.unavailable.contains(t.as_str())
                {
                    return None;
                }
                let base = scope.receiver(current?.named()?, &method)?;
                let [DeclaredType::Pointer { pointer }] = scope
                    .results
                    .get(base.name.as_str())?
                    .get(method.as_str())
                    .copied()
                    .flatten()?
                else {
                    return None;
                };
                if pointer != &t {
                    return None;
                }
                Binding::Named(scope.owner(&t)?)
            }
            Step::Returns(source, method, n, pointer) => {
                let expected = current?.named()?;
                let base = if let Some(source) = source {
                    scope.owner(&source)?
                } else {
                    expected
                };
                if scope.opaque.contains(method.as_str())
                    || scope.receiver(base, &method)?.name != base.name
                {
                    return None;
                }
                let out = scope
                    .results
                    .get(base.name.as_str())?
                    .get(method.as_str())
                    .copied()
                    .flatten()?;
                let first = out.first()?;
                if out.len() != n
                    || matches!(first, DeclaredType::Pointer { .. }) != pointer
                    || scope.declared(first)?.named()?.name != expected.name
                {
                    return None;
                }
                Binding::Named(expected)
            }
            Step::SameChild(field, pointer) => {
                let owner = current?.named()?;
                let parent = scope.member(owner, &field, true)?;
                let (_, t) = one(parent.fields.iter().filter(|(n, _)| *n == field))?;
                if !matches!(t,DeclaredType::Collection{element,indexed_pointer:Some(p),outer:None,..} if *element==owner.name && *p==pointer)
                {
                    return None;
                }
                Binding::Named(owner)
            }
            Step::RoundTrip(open, close) => {
                let owner = current?.named()?;
                let peer = scope.direct_result(owner, &open)?;
                if scope.direct_result(peer, &close)?.name != owner.name {
                    return None;
                }
                Binding::Named(owner)
            }
            Step::SameResult(name, count) => {
                let owner = current?.named()?;
                if scope.opaque.contains(name.as_str())
                    || scope.receiver(owner, &name)?.name != owner.name
                    || scope.result(Some(owner), &name, 0, count)?.named()?.name != owner.name
                {
                    return None;
                }
                Binding::Named(owner)
            }
            Step::Result(name, i, n) => {
                let owner = if let Some(o) = current {
                    Some(scope.receiver(o.named()?, &name)?)
                } else {
                    None
                };
                if constant {
                    let ty = owner?;
                    if scope.opaque.contains(name.as_str())
                        || !scope.value_results.contains(&(ty.name.as_str(), &name))
                    {
                        return None;
                    }
                }
                let result = scope.result(owner, &name, i, n)?;
                if constant {
                    let target = result.named()?.name.as_str();
                    if scope.unavailable.contains(target)
                        || scope.variables.contains_key(target)
                        || scope
                            .results
                            .get("")
                            .is_some_and(|f| f.contains_key(target))
                    {
                        return None;
                    }
                }
                result
            }
        });
    }
    let name = edge.target_name.as_deref()?;
    let owner = current?.named()?;
    let selected = scope.receiver(owner, name)?;
    if constant && (scope.opaque.contains(name) || selected.name != owner.name) {
        return None;
    }
    let found = one(candidates.iter().copied().filter(|n| {
        n.kind == NodeKind::Method
            && visible(&n.file_path)
            && files
                .get(&n.file_path)
                .and_then(|d| d.under(&n.file_path, version))
                .is_some_and(|d| d.declares_method(pkg, &selected.name, name, n.start_line))
    }))?;
    // Enforce uniqueness before checking addressability. A conflicting
    // pointer method must not disambiguate duplicate declarations.
    if constant
        && files
            .get(&found.file_path)?
            .under(&found.file_path, version)?
            .local
            .pointer_methods
            .contains(&found.start_line)
    {
        return None;
    }
    eligible_file(&found.file_path).then_some(found)
}
