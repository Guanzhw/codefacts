//! AST-to-graph extractor.
//!
//! Takes a tree-sitter `Tree` (parsed source), runs query captures against it,
//! and produces `Vec<CodeNode>` and `Vec<CodeEdge>` that the graph store can
//! ingest.
//!
//! This is a faithful port of the TypeScript `extractor.ts` (669 lines), adapted
//! to tree-sitter's Rust streaming API (`QueryCursor::matches`).
//!
//! # Design principles
//!
//! - **Deterministic node IDs** so re-indexing the same file produces stable
//!   references.
//! - **Stateless per file**: each call to `extract_nodes` / `extract_edges` is
//!   self-contained.
//! - Handles all six node kinds and all six edge kinds defined in `types.rs`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use streaming_iterator::StreamingIterator as _;
use tree_sitter::{QueryCursor, QueryMatch, Tree};

use crate::error::Result;
use crate::indexer::parser::CodeParser;
use crate::types::{
    make_node_id, CodeEdge, CodeNode, EdgeKind, Language, NodeKind, RustImplMembership,
};

// ---------------------------------------------------------------------------
// Capture name -> NodeKind mapping
// ---------------------------------------------------------------------------

/// Map from tree-sitter capture names to our `NodeKind` enum.
///
/// A match whose primary capture is in this table produces a symbol definition.
fn definition_kind(capture_name: &str) -> Option<NodeKind> {
    match capture_name {
        "definition.function" => Some(NodeKind::Function),
        "definition.class" => Some(NodeKind::Class),
        "definition.class_with_heritage" => Some(NodeKind::Class),
        "definition.struct" => Some(NodeKind::Struct),
        "definition.method" | "definition.callable_field" | "definition.callable_assignment" => {
            Some(NodeKind::Method)
        }
        "definition.interface" => Some(NodeKind::Interface),
        "definition.interface_extends" => Some(NodeKind::Interface),
        "definition.type" => Some(NodeKind::TypeAlias),
        "definition.enum" => Some(NodeKind::Enum),
        "definition.variable" => Some(NodeKind::Variable),
        "definition.decorated_function" => Some(NodeKind::Function),
        _ => None,
    }
}

/// Returns `true` if `name` is a definition capture (starts with `"definition."`
/// and appears in our kind map).
fn is_definition_capture(name: &str) -> bool {
    definition_kind(name).is_some()
}

/// Returns `true` if `new_kind` is more specific than `old_kind`.
///
/// Used during dedup: when two patterns match the same location, prefer
/// `Interface` over `TypeAlias`, `Class` over `TypeAlias`, etc.
fn is_more_specific_kind(new_kind: NodeKind, old_kind: NodeKind) -> bool {
    // TypeAlias and Variable are the most generic fallbacks.
    let specificity = |k: NodeKind| -> u8 {
        match k {
            NodeKind::Variable => 0,
            NodeKind::TypeAlias => 1,
            NodeKind::Function => 2,
            NodeKind::Class => 3,
            NodeKind::Struct => 3,
            NodeKind::Interface => 4,
            NodeKind::Trait => 4,
            NodeKind::Enum => 3,
            NodeKind::Method => 3,
            NodeKind::Module => 2,
            NodeKind::Namespace => 2,
            NodeKind::Property => 2,
            NodeKind::Constant => 2,
            NodeKind::Heading => 1,
            NodeKind::Endpoint => 1,
        }
    };
    specificity(new_kind) > specificity(old_kind)
}

// ---------------------------------------------------------------------------
// Built-in types to skip in type-reference edges
// ---------------------------------------------------------------------------

fn builtin_types() -> HashSet<&'static str> {
    [
        // TypeScript / JavaScript
        "string",
        "number",
        "boolean",
        "void",
        "undefined",
        "null",
        "any",
        "unknown",
        "never",
        "object",
        "symbol",
        "bigint",
        "Array",
        "Object",
        "String",
        "Number",
        "Boolean",
        "Function",
        "Symbol",
        "Promise",
        "Map",
        "Set",
        "WeakMap",
        "WeakSet",
        "Record",
        "Partial",
        "Required",
        "Readonly",
        "Pick",
        "Omit",
        "Exclude",
        "Extract",
        "ReturnType",
        "Parameters",
        "InstanceType",
        "Awaited",
        // Go
        "int",
        "int8",
        "int16",
        "int32",
        "int64",
        "uint",
        "uint8",
        "uint16",
        "uint32",
        "uint64",
        "uintptr",
        "float32",
        "float64",
        "complex64",
        "complex128",
        "byte",
        "rune",
        "error",
        // Rust
        "i8",
        "i16",
        "i32",
        "i64",
        "i128",
        "u8",
        "u16",
        "u32",
        "u64",
        "u128",
        "f32",
        "f64",
        "char",
        "str",
        "Vec",
        "Option",
        "Result",
        "Box",
        "Rc",
        "Arc",
        "HashMap",
        "HashSet",
        "BTreeMap",
        "BTreeSet",
        // Java
        "long",
        "short",
        "float",
        "double",
        "Integer",
        "Long",
        "Short",
        "Byte",
        "Float",
        "Double",
        "Character",
        "List",
        "ArrayList",
        "HashSet",
        // C# (overlaps with Java/TS handled above)
        "decimal",
        "dynamic",
        "var",
        "Dictionary",
        "IEnumerable",
        "Task",
        "Action",
        "Func",
        // C / C++
        "unsigned",
        "signed",
        "size_t",
        "ptrdiff_t",
        "auto",
        "nullptr_t",
        // PHP
        "array",
        "mixed",
        "callable",
        "iterable",
        "self",
        "static",
        "parent",
        // Kotlin
        "Int",
        "Byte",
        "Unit",
        "Nothing",
        "Any",
        "MutableList",
        "MutableMap",
        "MutableSet",
        // Common across multiple languages (bool already covered by "boolean")
        "bool",
    ]
    .into_iter()
    .collect()
}

/// Maximum body text length stored per node (bytes, not chars, for simplicity).
const MAX_BODY_LEN: usize = 2000;

// ---------------------------------------------------------------------------
// Extractor
// ---------------------------------------------------------------------------

/// Stateless extractor that turns a tree-sitter parse tree into graph nodes
/// and edges.
pub struct Extractor;

impl Extractor {
    // -----------------------------------------------------------------------
    // Node extraction
    // -----------------------------------------------------------------------

    /// Extract all symbol definitions from a parsed file.
    ///
    /// Runs the language's `.scm` query against the tree root and builds a
    /// `CodeNode` for every definition capture. Nodes are deduplicated by ID
    /// so that overlapping patterns (e.g. `definition.class` and
    /// `definition.class_with_heritage` on the same class) produce only one
    /// entry.
    pub fn extract_nodes(
        tree: &Tree,
        file_path: &str,
        language: Language,
        source_text: &str,
    ) -> Result<Vec<CodeNode>> {
        Self::nodes_from_bytes(tree, file_path, language, source_text.as_bytes())
    }

    pub(super) fn nodes_from_bytes(
        tree: &Tree,
        file_path: &str,
        language: Language,
        source_bytes: &[u8],
    ) -> Result<Vec<CodeNode>> {
        let query = CodeParser::cached_query(language)?;
        let capture_names = query.capture_names();
        let mut cursor = QueryCursor::new();

        let mut nodes: Vec<CodeNode> = Vec::new();
        let mut seen: HashMap<String, usize> = HashMap::new();
        let mut rust_impls = HashMap::new();

        let mut matches = cursor.matches(&query, tree.root_node(), source_bytes);
        while let Some(m) = matches.next() {
            // Find the definition capture in this match.
            let def_capture = m.captures.iter().find(|c| {
                let name = capture_names[c.index as usize];
                is_definition_capture(name)
            });
            let def_capture = match def_capture {
                Some(c) => c,
                None => continue,
            };

            let capture_name = capture_names[def_capture.index as usize];
            let kind = match definition_kind(capture_name) {
                Some(k) => k,
                None => continue,
            };

            let assignment_name = if matches!(
                capture_name,
                "definition.callable_field" | "definition.callable_assignment"
            ) {
                let value = m
                    .captures
                    .iter()
                    .find(|c| capture_names[c.index as usize] == "value");
                if !value.is_some_and(|c| is_callable_value(c.node)) {
                    continue;
                }
                if capture_name == "definition.callable_assignment" {
                    let target = m
                        .captures
                        .iter()
                        .find(|c| capture_names[c.index as usize] == "assignment_target");
                    match target.and_then(|c| static_member_name(c.node, source_bytes)) {
                        Some(name) => Some(name),
                        None => continue,
                    }
                } else {
                    None
                }
            } else {
                None
            };

            // The @name capture gives us the identifier text.
            let name_capture = m
                .captures
                .iter()
                .find(|c| capture_names[c.index as usize] == "name");
            let name_capture = match name_capture {
                Some(c) => c,
                None => continue,
            };

            // C/C++ queries also match `struct Existing` in type positions.
            // Those uses must resolve to a definition, not introduce one.
            if matches!(language, Language::C | Language::Cpp)
                && matches!(
                    def_capture.node.kind(),
                    "struct_specifier" | "union_specifier" | "enum_specifier" | "class_specifier"
                )
                && !is_type_declaration_name(name_capture.node)
            {
                continue;
            }

            let name = node_text(&name_capture.node, source_bytes);
            let def_node = &def_capture.node;
            if name_capture.node.kind() == "computed_property_name"
                && (name.len() > 128
                    || name.contains(|c: char| {
                        !(c.is_alphanumeric() || matches!(c, '[' | ']' | '$' | '_' | '.'))
                    }))
            {
                continue;
            }
            let is_local = kind == NodeKind::Variable
                && matches!(
                    language,
                    Language::JavaScript | Language::Jsx | Language::TypeScript | Language::Tsx
                )
                && has_function_ancestor(def_node);

            // 1-based lines (tree-sitter rows are 0-based)
            let start_line = def_node.start_position().row as u32 + 1;
            let end_line = def_node.end_position().row as u32 + 1;

            let rust_impl = if language == Language::Rust {
                rust_impl_membership(def_node, source_bytes, &mut rust_impls)
            } else {
                None
            };
            let id = make_node_id(kind, file_path, &name, start_line);

            // Check if the node is exported (walk parent chain for export_statement).
            // Exporting the surrounding class cannot export a private name.
            let exported =
                name_capture.node.kind() != "private_property_identifier" && is_exported(def_node);

            // Extract documentation comment above the node.
            let documentation = extract_documentation(def_node, source_bytes);

            // Body text, truncated to MAX_BODY_LEN.  Rust attributes belong
            // semantically to the following item but are sibling AST nodes;
            // retain adjacent attributes so downstream test classification can
            // distinguish `#[tokio::test]` from an ordinary async function.
            // A Lua byte literal can make a whole enclosing definition
            // unrepresentable as text. Never put a lossy version into FTS.
            let body = if language == Language::Rust {
                Some(std::borrow::Cow::Owned(rust_item_source(
                    def_node,
                    source_bytes,
                )))
            } else {
                def_node
                    .utf8_text(source_bytes)
                    .ok()
                    .map(std::borrow::Cow::Borrowed)
            }
            .map(|body| {
                if body.len() > MAX_BODY_LEN {
                    format!("{}...", &body[..body.floor_char_boundary(MAX_BODY_LEN)])
                } else {
                    body.into_owned()
                }
            });
            let qualified_name = assignment_name.or_else(|| {
                // Go methods are declared outside the receiver's type body.
                if language == Language::Go && kind == NodeKind::Method {
                    return super::go_receiver::method_owner(*def_node, source_bytes)
                        .map(|owner| format!("{owner}.{name}"));
                }
                (language == Language::Rust)
                    .then(|| rust_module_path(def_node, source_bytes))
                    .flatten()
                    .map(|module_path| format!("{module_path}.{name}"))
            });

            // Deduplicate: multiple patterns may capture the same node.
            // When a more specific kind (e.g., Interface) overlaps with a
            // generic one (e.g., TypeAlias) at the same location, prefer the
            // more specific kind.
            let dedup_key = format!(
                "{}:{}:{}:{}",
                file_path,
                name,
                start_line,
                def_node.start_position().column
            );
            if let Some(existing_idx) = seen.get(&dedup_key) {
                let existing = &nodes[*existing_idx];
                if is_more_specific_kind(kind, existing.kind) {
                    let idx = *existing_idx;
                    nodes[idx] = CodeNode {
                        id: id.clone(),
                        name: name.clone(),
                        qualified_name: qualified_name.clone(),
                        kind,
                        file_path: file_path.to_string(),
                        start_line,
                        end_line,
                        start_column: def_node.start_position().column as u32,
                        end_column: def_node.end_position().column as u32,
                        language,
                        body,
                        documentation,
                        exported: Some(exported),
                        is_local,
                        rust_impl,
                    };
                }
                continue;
            }
            seen.insert(dedup_key, nodes.len());

            nodes.push(CodeNode {
                id,
                name,
                qualified_name,
                kind,
                file_path: file_path.to_string(),
                start_line,
                end_line,
                start_column: def_node.start_position().column as u32,
                end_column: def_node.end_position().column as u32,
                language,
                body,
                documentation,
                exported: Some(exported),
                is_local,
                rust_impl,
            });
        }

        // Preserve familiar IDs for unique definitions. Distinct same-named
        // owners on one line need their byte column before edges are extracted.
        let mut id_counts = HashMap::<String, usize>::new();
        for node in &nodes {
            *id_counts.entry(node.id.clone()).or_default() += 1;
        }
        for node in &mut nodes {
            if id_counts[&node.id] > 1 {
                node.id = format!("{}:column={}", node.id, node.start_column);
            }
        }
        populate_qualified_names(&mut nodes);

        Ok(nodes)
    }

    // -----------------------------------------------------------------------
    // Edge extraction
    // -----------------------------------------------------------------------

    /// Extract relationships from a parsed file.
    ///
    /// Produces edges for: imports, calls, contains (nesting), extends,
    /// implements, and type references.
    ///
    /// `node_index` maps symbol *names* to all known `CodeNode`s across the
    /// project for cross-file resolution.
    pub fn extract_edges(
        tree: &Tree,
        file_path: &str,
        language: Language,
        source_text: &str,
        file_nodes: &[CodeNode],
        node_index: &HashMap<String, Vec<&CodeNode>>,
    ) -> Result<Vec<CodeEdge>> {
        Self::edges_from_bytes(
            tree,
            file_path,
            language,
            source_text.as_bytes(),
            file_nodes,
            node_index,
        )
    }

    pub(super) fn edges_from_bytes(
        tree: &Tree,
        file_path: &str,
        language: Language,
        source_bytes: &[u8],
        file_nodes: &[CodeNode],
        node_index: &HashMap<String, Vec<&CodeNode>>,
    ) -> Result<Vec<CodeEdge>> {
        let query = CodeParser::cached_query(language)?;
        let capture_names = query.capture_names();
        let mut cursor = QueryCursor::new();

        let mut edges: Vec<CodeEdge> = Vec::new();

        let mut go_cache = super::go_receiver::Cache::default();
        let mut rust_locals = super::rust_receiver::Locals::default();
        // --- Containment edges (class/interface -> method) ---
        extract_containment_edges(file_nodes, &mut edges);

        let mut matches = cursor.matches(&query, tree.root_node(), source_bytes);
        while let Some(m) = matches.next() {
            let pattern_name = primary_capture_name(m, capture_names);

            match pattern_name {
                "import" | "reference.import" => {
                    extract_import_edges(m, capture_names, file_path, source_bytes, &mut edges);
                }
                "definition.class_with_heritage"
                | "definition.interface_extends"
                | "inheritance.extends" => {
                    extract_inheritance_edges(
                        m,
                        capture_names,
                        file_path,
                        source_bytes,
                        file_nodes,
                        node_index,
                        &mut edges,
                    );
                }
                "implements" | "inheritance.implements" => {
                    extract_implements_edges(
                        m,
                        capture_names,
                        file_path,
                        source_bytes,
                        file_nodes,
                        node_index,
                        &mut edges,
                    );
                }
                "reference.call" | "reference.method_call" => {
                    extract_call_edges(
                        m,
                        capture_names,
                        file_path,
                        source_bytes,
                        file_nodes,
                        (node_index, &mut go_cache, &mut rust_locals),
                        &mut edges,
                    );
                }
                "reference.class" => {
                    extract_constructor_edges(
                        m,
                        capture_names,
                        file_path,
                        source_bytes,
                        file_nodes,
                        node_index,
                        &mut edges,
                    );
                }
                "reference.type" => {
                    extract_type_ref_edges(
                        m,
                        capture_names,
                        file_path,
                        source_bytes,
                        file_nodes,
                        node_index,
                        &mut edges,
                    );
                }
                _ => {}
            }
        }

        Ok(edges)
    }
}

// ---------------------------------------------------------------------------
// Qualified name population
// ---------------------------------------------------------------------------

/// Only syntax-transparent wrappers preserve a directly assigned callable.
fn is_callable_value(mut node: tree_sitter::Node<'_>) -> bool {
    loop {
        match node.kind() {
            "arrow_function" | "function_expression" => return true,
            "parenthesized_expression" | "as_expression" => {
                let mut cursor = node.walk();
                let expression = node
                    .named_children(&mut cursor)
                    .find(|child| child.kind() != "comment");
                match expression {
                    Some(expression) => node = expression,
                    None => return false,
                }
            }
            _ => return false,
        }
    }
}

/// Preserve a dotted assignment spelling without inferring the receiver's type.
fn static_member_name(mut node: tree_sitter::Node<'_>, source: &[u8]) -> Option<String> {
    // Walk towards the root before allocating the spelling. Rebuilding
    // each prefix recursively grows the stack and copies it at every dot.
    let mut properties = Vec::new();
    while node.kind() == "member_expression" {
        let property = node.child_by_field_name("property")?;
        if property.kind() != "property_identifier" {
            return None;
        }
        properties.push(property.byte_range());
        node = node.child_by_field_name("object")?;
    }
    if node.kind() != "identifier" {
        return None;
    }
    let mut name = node_text(&node, source);
    for range in properties.into_iter().rev() {
        name.push('.');
        name.push_str(&String::from_utf8_lossy(&source[range]));
    }
    Some(name)
}

/// Populate `qualified_name` for Method/Property nodes by finding their
/// enclosing Class/Interface/Struct/Trait/Enum via line-range containment.
///
/// Only Method and Property nodes get a qualified name (e.g., `ClassName.methodName`).
/// For deeply nested structures, names are chained: `Outer.Inner.method`.
/// Standalone functions do NOT get a qualified name even if they appear inside
/// a container (e.g., a Rust `impl` block function is already marked as Method).
pub fn populate_qualified_names(nodes: &mut [CodeNode]) {
    // Build a list of "container" nodes (Class, Interface, Struct, Trait, Enum)
    // with their line ranges for containment testing.
    let containers: Vec<(String, u32, u32, u32, u32)> = nodes
        .iter()
        .filter(|n| {
            matches!(
                n.kind,
                NodeKind::Class
                    | NodeKind::Interface
                    | NodeKind::Struct
                    | NodeKind::Trait
                    | NodeKind::Enum
            )
        })
        .map(|n| {
            (
                n.name.clone(),
                n.start_line,
                n.start_column,
                n.end_line,
                n.end_column,
            )
        })
        .collect();

    for node in nodes.iter_mut() {
        match node.kind {
            NodeKind::Method | NodeKind::Property => {
                if matches!(node.language, Language::JavaScript | Language::Jsx)
                    && node.qualified_name.is_some()
                {
                    // A static assignment already carries its dotted syntax identity.
                    continue;
                }
                // Find ALL enclosing containers, sorted outermost-first
                // (largest range first) to build a chained qualified name.
                let mut enclosing: Vec<(&str, u32)> = containers
                    .iter()
                    .filter(|(_, start, start_column, end, end_column)| {
                        (*start, *start_column) <= (node.start_line, node.start_column)
                            && (node.end_line, node.end_column) <= (*end, *end_column)
                    })
                    .map(|(name, start, _, end, _)| (name.as_str(), end - start))
                    .collect();

                // Sort by range descending (outermost first)
                enclosing.sort_by_key(|entry| std::cmp::Reverse(entry.1));

                if !enclosing.is_empty() {
                    let mut chain: Vec<&str> = enclosing.iter().map(|(name, _)| *name).collect();
                    chain.push(&node.name);
                    node.qualified_name = Some(chain.join("."));
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Edge extraction helpers
// ---------------------------------------------------------------------------

/// Containment edges: a method is "contained" by the tightest enclosing
/// class or interface whose line range encloses it.
fn extract_containment_edges(file_nodes: &[CodeNode], edges: &mut Vec<CodeEdge>) {
    let containers: Vec<&CodeNode> = file_nodes
        .iter()
        .filter(|n| {
            matches!(
                n.kind,
                NodeKind::Class
                    | NodeKind::Interface
                    | NodeKind::Struct
                    | NodeKind::Trait
                    | NodeKind::Enum
            )
        })
        .collect();
    let members: Vec<&CodeNode> = file_nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Method)
        .collect();

    for member in &members {
        let mut best: Option<&CodeNode> = None;
        for container in &containers {
            if (container.start_line, container.start_column)
                <= (member.start_line, member.start_column)
                && (container.end_line, container.end_column)
                    >= (member.end_line, member.end_column)
                && best.is_none_or(|b| {
                    (container.start_line, container.start_column) > (b.start_line, b.start_column)
                })
            {
                best = Some(container);
            }
        }
        if let Some(container) = best {
            edges.push(CodeEdge {
                source: container.id.clone(),
                target: member.id.clone(),
                kind: EdgeKind::Contains,
                file_path: member.file_path.clone(),
                line: member.start_line,
                target_name: None,
                metadata: None,
            });
        }
    }
}

/// Import edges: `file:<filePath>` imports `module:<specifier>`.
fn extract_import_edges(
    m: &QueryMatch,
    capture_names: &[&str],
    file_path: &str,
    source_bytes: &[u8],
    edges: &mut Vec<CodeEdge>,
) {
    // TypeScript/JS uses @source for the module specifier; other languages
    // use @name on the @reference.import capture directly.
    let source_capture = m
        .captures
        .iter()
        .find(|c| capture_names[c.index as usize] == "source");

    let (module_specifier, line) = if let Some(c) = m
        .captures
        .iter()
        .find(|c| capture_names[c.index as usize] == "python_module")
    {
        let Some(spec) =
            super::python_receiver::module_key(file_path, &node_text(&c.node, source_bytes))
        else {
            return;
        };
        (spec, c.node.start_position().row as u32 + 1)
    } else if let Some(sc) = source_capture {
        let spec = strip_quotes(&node_text(&sc.node, source_bytes));
        let ln = sc.node.start_position().row as u32 + 1;
        (spec, ln)
    } else {
        // For reference.import style: use @name as the specifier.
        let name_capture = m
            .captures
            .iter()
            .find(|c| capture_names[c.index as usize] == "name");
        let name_capture = match name_capture {
            Some(c) => c,
            None => return,
        };
        let spec = strip_quotes(&node_text(&name_capture.node, source_bytes));
        let ln = name_capture.node.start_position().row as u32 + 1;
        (spec, ln)
    };

    // The JS and TS module literal and its individual specifiers are
    // separate matches. Read the entire clause from this statement.
    if let Some(stmt) = source_capture
        .and_then(|c| c.node.parent())
        .filter(|n| n.kind() == "import_statement")
    {
        let raw = CodeEdge {
            source: format!("file:{file_path}"),
            target: format!("module:{module_specifier}"),
            kind: EdgeKind::Imports,
            file_path: file_path.into(),
            line,
            target_name: None,
            metadata: None,
        };
        super::ts_receiver::esm::record(edges, raw, stmt, source_bytes);
        return;
    }
    // Collect individually imported names if available.
    let imported_names: Vec<String> = m
        .captures
        .iter()
        .filter(|c| capture_names[c.index as usize] == "imported_name")
        .map(|c| node_text(&c.node, source_bytes))
        .collect();

    let source_id = format!("file:{}", file_path);
    let target_id = format!("module:{}", module_specifier);

    let metadata = if imported_names.is_empty() {
        None
    } else {
        let mut map = HashMap::new();
        map.insert("names".to_string(), imported_names.join(","));
        Some(map)
    };

    edges.push(CodeEdge {
        source: source_id,
        target: target_id,
        kind: EdgeKind::Imports,
        file_path: file_path.to_string(),
        line,
        target_name: None,
        metadata,
    });
}

/// Inheritance edges: child `extends` parent.
fn extract_inheritance_edges(
    m: &QueryMatch,
    capture_names: &[&str],
    file_path: &str,
    source_bytes: &[u8],
    file_nodes: &[CodeNode],
    node_index: &HashMap<String, Vec<&CodeNode>>,
    edges: &mut Vec<CodeEdge>,
) {
    let name_capture = m
        .captures
        .iter()
        .find(|c| capture_names[c.index as usize] == "name");
    let super_capture = m.captures.iter().find(|c| {
        let n = capture_names[c.index as usize];
        n == "superclass" || n == "superinterface"
    });

    // TypeScript uses @name for child + @superclass/@superinterface for parent.
    // Other languages use `inheritance.extends` where @name IS the parent name
    // and the child is found through its actual AST owner.
    if let (Some(name_cap), Some(super_cap)) = (name_capture, super_capture) {
        let parent_name = node_text(&super_cap.node, source_bytes);
        let line = super_cap.node.start_position().row as u32 + 1;

        let child_node = find_ast_owner(
            name_cap.node,
            file_nodes,
            &[NodeKind::Class, NodeKind::Interface, NodeKind::Struct],
        );
        let parent_node = resolve_node(&parent_name, file_path, file_nodes, node_index);

        if let Some(child) = child_node {
            let target_id = parent_node
                .map(|p| p.id.clone())
                .unwrap_or_else(|| format!("unresolved:{}", parent_name));

            edges.push(CodeEdge {
                source: child.id.clone(),
                target: target_id,
                kind: EdgeKind::Extends,
                file_path: file_path.to_string(),
                line,
                target_name: Some(parent_name),
                metadata: None,
            });
        }
    } else if let Some(name_cap) = name_capture {
        // inheritance.extends style: @name is the parent type name, find
        // the enclosing class/struct through the captured type's AST owner.
        let parent_name = node_text(&name_cap.node, source_bytes);
        let line = name_cap.node.start_position().row as u32 + 1;

        let enclosing = find_ast_owner(
            name_cap.node,
            file_nodes,
            &[NodeKind::Class, NodeKind::Interface, NodeKind::Struct],
        );

        if let Some(child) = enclosing {
            let parent_node = resolve_node(&parent_name, file_path, file_nodes, node_index);
            let target_id = parent_node
                .map(|p| p.id.clone())
                .unwrap_or_else(|| format!("unresolved:{}", parent_name));

            edges.push(CodeEdge {
                source: child.id.clone(),
                target: target_id,
                kind: EdgeKind::Extends,
                file_path: file_path.to_string(),
                line,
                target_name: Some(parent_name),
                metadata: None,
            });
        }
    }
}

/// Implements edges: class implements interface.
fn extract_implements_edges(
    m: &QueryMatch,
    capture_names: &[&str],
    file_path: &str,
    source_bytes: &[u8],
    file_nodes: &[CodeNode],
    node_index: &HashMap<String, Vec<&CodeNode>>,
    edges: &mut Vec<CodeEdge>,
) {
    // TypeScript uses @interface_name; other languages use @name on
    // the inheritance.implements capture.
    let interface_capture = m
        .captures
        .iter()
        .find(|c| capture_names[c.index as usize] == "interface_name")
        .or_else(|| {
            m.captures
                .iter()
                .find(|c| capture_names[c.index as usize] == "name")
        });
    let interface_capture = match interface_capture {
        Some(c) => c,
        None => return,
    };

    let interface_name = node_text(&interface_capture.node, source_bytes);
    let line = interface_capture.node.start_position().row as u32 + 1;

    let enclosing_class = find_ast_owner(interface_capture.node, file_nodes, &[NodeKind::Class]);
    let enclosing_class = match enclosing_class {
        Some(c) => c,
        None => return,
    };

    let target_node = resolve_node(&interface_name, file_path, file_nodes, node_index);
    let target_id = target_node
        .map(|t| t.id.clone())
        .unwrap_or_else(|| format!("unresolved:{}", interface_name));

    edges.push(CodeEdge {
        source: enclosing_class.id.clone(),
        target: target_id,
        kind: EdgeKind::Implements,
        file_path: file_path.to_string(),
        line,
        target_name: Some(interface_name),
        metadata: None,
    });
}

/// Match the captured type/name's actual AST ancestor to its indexed owner.
/// Both positions use UTF-8 byte columns, including declarations on one line.
fn find_ast_owner<'a>(
    captured_node: tree_sitter::Node<'_>,
    file_nodes: &'a [CodeNode],
    kinds: &[NodeKind],
) -> Option<&'a CodeNode> {
    let mut ancestor = captured_node.parent();
    while let Some(node) = ancestor {
        let owner = file_nodes.iter().find(|definition| {
            kinds.contains(&definition.kind)
                && (definition.start_line, definition.start_column)
                    == (
                        node.start_position().row as u32 + 1,
                        node.start_position().column as u32,
                    )
                && (definition.end_line, definition.end_column)
                    == (
                        node.end_position().row as u32 + 1,
                        node.end_position().column as u32,
                    )
        });
        if owner.is_some() {
            return owner;
        }
        ancestor = node.parent();
    }
    None
}

/// Call edges: caller calls callee.
fn extract_call_edges(
    m: &QueryMatch,
    capture_names: &[&str],
    file_path: &str,
    source_bytes: &[u8],
    file_nodes: &[CodeNode],
    (node_index, go_cache, rust_locals): (
        &HashMap<String, Vec<&CodeNode>>,
        &mut super::go_receiver::Cache,
        &mut super::rust_receiver::Locals,
    ),
    edges: &mut Vec<CodeEdge>,
) {
    // Resolve the callee name: prefer @name, then @method.
    let name_capture = m
        .captures
        .iter()
        .find(|c| capture_names[c.index as usize] == "name")
        .or_else(|| {
            m.captures
                .iter()
                .find(|c| capture_names[c.index as usize] == "method")
        });
    let name_capture = match name_capture {
        Some(c) => c,
        None => return,
    };

    let callee_name = node_text(&name_capture.node, source_bytes);

    // Line from the reference.call / reference.method_call capture, or the name.
    let call_capture = m
        .captures
        .iter()
        .find(|c| {
            let n = capture_names[c.index as usize];
            n == "reference.call" || n == "reference.method_call"
        })
        .unwrap_or(name_capture);
    let line = call_capture.node.start_position().row as u32 + 1;

    let caller = find_enclosing_node(
        file_nodes,
        line,
        call_capture.node.start_position().column as u32,
    );
    let private = name_capture.node.kind() == "private_property_identifier";
    let (callee, decorated) = if private {
        let Some((target, decorated)) = caller.and_then(|c| {
            super::ts_receiver::private_names::target(
                name_capture.node,
                c,
                node_index.get(&callee_name).map_or(&[], Vec::as_slice),
                source_bytes,
            )
        }) else {
            return;
        };
        (Some(target), decorated)
    } else {
        (
            resolve_node(&callee_name, file_path, file_nodes, node_index),
            false,
        )
    };

    let source_id = caller
        .map(|c| c.id.clone())
        .unwrap_or_else(|| format!("file:{}", file_path));
    let target_id = callee
        .map(|c| c.id.clone())
        .unwrap_or_else(|| format!("unresolved:{}", callee_name));

    // Preserve the syntactic call form so cross-file rebinding can avoid
    // treating a receiver dispatch (`p.detect()`) as one arbitrary static
    // same-named definition.  A simple direct identifier call remains a
    // normal static-resolution candidate.
    let mut metadata = HashMap::new();
    if let Some(object) = m
        .captures
        .iter()
        .find(|c| capture_names[c.index as usize] == "object")
    {
        metadata.insert("object".to_string(), node_text(&object.node, source_bytes));
        metadata.insert("call_form".to_string(), "member".to_string());
    }
    if m.captures
        .iter()
        .any(|capture| capture_names[capture.index as usize] == "reference.method_call")
    {
        metadata.insert("call_form".to_string(), "member".to_string());
    }
    if private {
        metadata.insert("ts_private_target".into(), target_id.clone());
        if decorated {
            metadata.insert("ts_lexical".into(), target_id.clone());
            metadata.insert("receiver_hint".into(), "decorated_private_method".into());
        } else {
            metadata.insert("receiver_hint".into(), "ecmascript_private_method".into());
        }
    }
    // LSP columns count UTF-16 code units. Preserve the called name
    // location, since the receiver can start on a different line.
    if file_path.ends_with(".py") && metadata.contains_key("call_form") {
        if let Some(object) = call_capture
            .node
            .child_by_field_name("function")
            .and_then(|n| n.child_by_field_name("object"))
            .filter(|o| o.kind() == "identifier")
        {
            metadata.insert("object".into(), node_text(&object, source_bytes));
        }
    }
    if file_path.ends_with(".py") {
        if let Some(scope) = caller
            .filter(|n| matches!(n.kind, NodeKind::Function | NodeKind::Method))
            .and_then(|n| python_call_scope(call_capture.node, n))
        {
            metadata.insert("call_scope".into(), scope.into());
        }
    }
    if super::ts_receiver::tracks_bindings(file_path)
        && caller.is_some_and(|n| script_callback(call_capture.node, n))
    {
        metadata.insert("call_scope".into(), "script_callback".into());
    }
    if file_path.ends_with(".go") && in_go_literal(call_capture.node) {
        // The nearest indexed function owns the syntax, but creating a
        // function value does not invoke its body. Keep distinct same-line
        // sites when a direct call and a nested call share a target.
        metadata.insert("call_scope".into(), "go_func_literal".into());
        if !metadata.contains_key("call_form") {
            if let Some(position) = token_position(name_capture.node, source_bytes) {
                metadata.insert("call_position".into(), position);
            }
        }
    }
    if file_path.ends_with(".go")
        && !metadata.contains_key("call_form")
        && go_cache.hides_function(call_capture.node, &callee_name, source_bytes)
    {
        metadata.insert("go_bare_blocked".into(), "true".into());
    }
    if file_path.ends_with(".go") && metadata.contains_key("call_form") {
        super::go_fields::annotate(call_capture.node, &mut metadata, source_bytes, go_cache);
        super::go_receiver::annotate(
            call_capture.node,
            caller,
            node_index.get(&callee_name).map_or(&[], Vec::as_slice),
            &mut metadata,
            source_bytes,
            go_cache,
        );
    }
    if file_path.ends_with(".rs") {
        super::rust_receiver::annotate(
            rust_locals,
            call_capture.node,
            caller,
            node_index.get(&callee_name).map_or(&[], Vec::as_slice),
            &mut metadata,
            source_bytes,
        );
    }
    // Keep calls to f(), obj.f() and a nested f() distinct even on one
    // line. Import and shadow checks still run for positioned identifiers.
    let script_name = super::ts_receiver::tracks_bindings(file_path)
        && !metadata.contains_key("call_form")
        && name_capture.node.kind() == "identifier";
    if private
        || script_name
        || file_path.ends_with(".py")
        || file_path.ends_with(".go")
        || file_path.ends_with(".rs")
        || (metadata.contains_key("call_form")
            && [".ts", ".tsx", ".js", ".mjs"]
                .iter()
                .any(|suffix| file_path.ends_with(suffix)))
    {
        if let Some(position) = token_position(name_capture.node, source_bytes) {
            metadata.insert("call_position".into(), position);
            if super::ts_receiver::supported(file_path) {
                super::ts_receiver::registration::annotate(
                    file_path,
                    name_capture.node,
                    source_bytes,
                    &mut metadata,
                );
            }
        }
    }
    // Give unpositioned JS/TS members a distinct occurrence key. Legacy
    // callers can supply call_form as ordinary metadata, so opt in here.
    if metadata.contains_key("call_form")
        && !metadata.contains_key("call_position")
        && super::ts_receiver::tracks_bindings(file_path)
    {
        metadata.insert("script_unpositioned_member".into(), "true".into());
    }
    // The enclosing symbol is selected at the start of the expression,
    // but the source witness must point to the actual method token.
    let line = if metadata.contains_key("call_position") && metadata.contains_key("call_form") {
        name_capture.node.start_position().row as u32 + 1
    } else {
        line
    };
    let metadata = (!metadata.is_empty()).then_some(metadata);

    edges.push(CodeEdge {
        source: source_id,
        target: target_id,
        kind: EdgeKind::Calls,
        file_path: file_path.to_string(),
        line,
        target_name: Some(callee_name),
        metadata,
    });
}

/// One-based line and zero-based UTF-16 column, as used by LSP clients.
/// Bound per-token decoding on generated single-line files.
pub(crate) fn token_position(name: tree_sitter::Node<'_>, source: &[u8]) -> Option<String> {
    let point = name.start_position();
    if point.column > 16 * 1024 {
        return None;
    }
    let end = name.start_byte();
    let prefix = std::str::from_utf8(&source[end - point.column..end]).ok()?;
    Some(format!(
        "{}:{}",
        point.row + 1,
        prefix.encode_utf16().count()
    ))
}

/// Constructor edges: `new X()` -- caller calls class.
fn extract_constructor_edges(
    m: &QueryMatch,
    capture_names: &[&str],
    file_path: &str,
    source_bytes: &[u8],
    file_nodes: &[CodeNode],
    node_index: &HashMap<String, Vec<&CodeNode>>,
    edges: &mut Vec<CodeEdge>,
) {
    let name_capture = m
        .captures
        .iter()
        .find(|c| capture_names[c.index as usize] == "name");
    let name_capture = match name_capture {
        Some(c) => c,
        None => return,
    };

    let class_name = node_text(&name_capture.node, source_bytes);
    let line = name_capture.node.start_position().row as u32 + 1;

    let caller = find_enclosing_node(
        file_nodes,
        line,
        name_capture.node.start_position().column as u32,
    );
    let script = super::ts_receiver::supported(file_path);
    let target = if script {
        None
    } else {
        resolve_node(&class_name, file_path, file_nodes, node_index)
    };

    let source_id = caller
        .map(|c| c.id.clone())
        .unwrap_or_else(|| format!("file:{}", file_path));
    let target_id = target
        .map(|t| t.id.clone())
        .unwrap_or_else(|| format!("unresolved:{}", class_name));

    let mut metadata = HashMap::new();
    metadata.insert("constructor".to_string(), "true".to_string());
    if script {
        metadata.insert("call_form".into(), "construct".into());
        if caller.is_some_and(|n| script_callback(name_capture.node, n)) {
            metadata.insert("call_scope".into(), "script_callback".into());
        }
        if let Some(p) = token_position(name_capture.node, source_bytes) {
            metadata.insert("call_position".into(), p);
        }
    }

    edges.push(CodeEdge {
        source: source_id,
        target: target_id,
        kind: EdgeKind::Calls,
        file_path: file_path.to_string(),
        line,
        target_name: Some(class_name),
        metadata: Some(metadata),
    });
}

/// Type reference edges: enclosing node references a type.
fn extract_type_ref_edges(
    m: &QueryMatch,
    capture_names: &[&str],
    file_path: &str,
    source_bytes: &[u8],
    file_nodes: &[CodeNode],
    node_index: &HashMap<String, Vec<&CodeNode>>,
    edges: &mut Vec<CodeEdge>,
) {
    let builtins = builtin_types();

    let name_capture = m
        .captures
        .iter()
        .find(|c| capture_names[c.index as usize] == "name");
    let name_capture = match name_capture {
        Some(c) => c,
        None => return,
    };

    if is_type_declaration_name(name_capture.node) {
        return;
    }

    let Some(type_name) = type_reference_spelling(name_capture.node, source_bytes) else {
        return;
    };
    let line = name_capture.node.start_position().row as u32 + 1;

    // Skip built-in / primitive type names.
    if builtins.contains(type_name.as_str()) {
        return;
    }

    let enclosing = find_type_reference_owner(
        file_nodes,
        line,
        name_capture.node.start_position().column as u32,
    );
    let target = resolve_type_reference_target(&type_name, file_path, file_nodes, node_index);

    let mut source_ids = enclosing
        .map(|e| e.id.clone())
        .into_iter()
        .collect::<Vec<_>>();
    // A typedef's shared base type belongs to every declared alias. The
    // exact declaration span keeps unrelated same-line aliases separate.
    if let Some(owner) = enclosing.filter(|owner| owner.kind == NodeKind::TypeAlias) {
        let mut current = name_capture.node;
        while let Some(parent) = current.parent() {
            if parent.kind() == "type_definition" {
                if parent.child_by_field_name("type") == Some(current) {
                    source_ids = file_nodes
                        .iter()
                        .filter(|node| {
                            node.kind == NodeKind::TypeAlias
                                && (
                                    node.start_line,
                                    node.start_column,
                                    node.end_line,
                                    node.end_column,
                                ) == (
                                    owner.start_line,
                                    owner.start_column,
                                    owner.end_line,
                                    owner.end_column,
                                )
                        })
                        .map(|node| node.id.clone())
                        .collect();
                }
                break;
            }
            current = parent;
        }
    }
    if source_ids.is_empty() {
        source_ids.push(format!("file:{}", file_path));
    }
    let target_id = target
        .map(|target| target.id.clone())
        .unwrap_or_else(|| format!("unresolved:{}", type_name));

    for source_id in source_ids {
        edges.push(CodeEdge {
            source: source_id,
            target: target_id.clone(),
            kind: EdgeKind::References,
            file_path: file_path.to_string(),
            line,
            target_name: Some(type_name.clone()),
            metadata: Some(HashMap::from([("type_reference".into(), "true".into())])),
        });
    }
}

/// Preserve explicit qualification; only the terminal type name emits an
/// occurrence, rather than treating Java package components as type uses.
fn type_reference_spelling(mut node: tree_sitter::Node<'_>, source: &[u8]) -> Option<String> {
    while let Some(parent) = node.parent() {
        let name = match parent.kind() {
            "qualified_type" | "qualified_identifier" => parent.child_by_field_name("name"),
            "template_type"
                if parent
                    .parent()
                    .is_some_and(|qualified| qualified.kind() == "qualified_identifier") =>
            {
                parent.child_by_field_name("name")
            }
            "scoped_type_identifier" => parent
                .child_by_field_name("name")
                .or_else(|| parent.named_child(parent.named_child_count() - 1)),
            _ => break,
        };
        if name != Some(node) {
            return None;
        }
        node = parent;
    }
    Some(node_text(&node, source))
}

/// Type positions cannot resolve to value declarations. Qualified spellings
/// require an indexed qualified identity; a short-name match proves nothing.
pub(crate) fn resolve_type_reference_target<'a>(
    name: &str,
    source_file: &str,
    file_nodes: &'a [CodeNode],
    node_index: &HashMap<String, Vec<&'a CodeNode>>,
) -> Option<&'a CodeNode> {
    let qualified = name.contains("::") || name.contains('.');
    let normalized = name.replace("::", ".");
    let short_name = normalized.rsplit('.').next().unwrap_or(name);
    let matches_type = |node: &&CodeNode| {
        matches!(
            node.kind,
            NodeKind::Class
                | NodeKind::Struct
                | NodeKind::Interface
                | NodeKind::Trait
                | NodeKind::Enum
                | NodeKind::TypeAlias
        ) && if qualified {
            node.qualified_name.as_deref() == Some(normalized.as_str())
        } else {
            node.name == name
        }
    };
    let mut local = file_nodes
        .iter()
        .filter(matches_type)
        .filter(|node| node.file_path == source_file);
    if let Some(first) = local.next() {
        return local.next().is_none().then_some(first);
    }
    if !qualified {
        return None;
    }
    let candidates = node_index.get(short_name)?;
    let mut types = candidates.iter().copied().filter(matches_type);
    let first = types.next()?;
    types.next().is_none().then_some(first)
}

/// Broad type-identifier queries also visit the names that introduce types.
/// Exclude that declaration occurrence, while retaining distinct recursive uses.
fn is_type_declaration_name(node: tree_sitter::Node<'_>) -> bool {
    // Typedef names can sit under pointer, array or function declarators.
    let mut declarator = node;
    while let Some(parent) = declarator.parent() {
        if parent.kind() == "type_definition" {
            return parent
                .children_by_field_name("declarator", &mut parent.walk())
                .any(|child| child == declarator);
        }
        if parent.kind().ends_with("_declarator")
            && (parent.child_by_field_name("declarator") == Some(declarator)
                || parent.kind() == "parenthesized_declarator"
                    && parent.named_child(0) == Some(declarator))
        {
            declarator = parent;
        } else {
            break;
        }
    }
    let Some(parent) = node.parent() else {
        return false;
    };
    match parent.kind() {
        "type_parameter" => {
            // Rust names the declaration field. Java has a direct type
            // identifier after optional annotations; bounds are nested.
            return match parent.child_by_field_name("name") {
                Some(name) => name == node,
                None => node.kind() == "type_identifier",
            };
        }
        "type_parameter_declaration" | "variadic_type_parameter_declaration" => {
            return parent.named_child(0) == Some(node);
        }
        "optional_type_parameter_declaration" => {
            return parent.child_by_field_name("name") == Some(node);
        }
        _ => {}
    }
    if parent.child_by_field_name("name") != Some(node) {
        return false;
    }
    match parent.kind() {
        "type_spec" | "type_alias" | "struct_item" | "union_item" | "enum_item" | "trait_item"
        | "type_item" | "associated_type" | "alias_declaration" => true,
        "struct_specifier" | "union_specifier" | "enum_specifier" | "class_specifier" => {
            parent.child_by_field_name("body").is_some()
                || parent.parent().is_some_and(|declaration| {
                    matches!(
                        declaration.kind(),
                        "translation_unit"
                            | "declaration_list"
                            | "compound_statement"
                            | "field_declaration_list"
                            | "template_declaration"
                            | "type_definition"
                            | "preproc_ifdef"
                            | "preproc_if"
                            | "preproc_elif"
                            | "preproc_elifdef"
                            | "preproc_else"
                    ) || matches!(declaration.kind(), "declaration" | "field_declaration")
                        && declaration.child_by_field_name("declarator").is_none()
                })
        }
        _ => false,
    }
}

/// Types can themselves own type uses (fields, variants and alias targets).
fn find_type_reference_owner(file_nodes: &[CodeNode], line: u32, column: u32) -> Option<&CodeNode> {
    file_nodes
        .iter()
        .filter(|node| {
            matches!(
                node.kind,
                NodeKind::Function
                    | NodeKind::Method
                    | NodeKind::Class
                    | NodeKind::Struct
                    | NodeKind::Interface
                    | NodeKind::Trait
                    | NodeKind::Enum
                    | NodeKind::TypeAlias
            ) && (node.start_line, node.start_column) <= (line, column)
                && (line, column) < (node.end_line, node.end_column)
        })
        .min_by_key(|node| {
            (
                node.end_line - node.start_line,
                i64::from(node.end_column) - i64::from(node.start_column),
            )
        })
}

// ---------------------------------------------------------------------------
// Resolution helpers
// ---------------------------------------------------------------------------

/// Get the "primary" capture name for a match -- the one that best describes
/// the match intent (e.g., `"import"`, `"definition.class"`).
fn primary_capture_name<'a>(m: &QueryMatch, capture_names: &[&'a str]) -> &'a str {
    for c in m.captures.iter() {
        let name = capture_names[c.index as usize];
        if name.starts_with("definition.")
            || name.starts_with("reference.")
            || name.starts_with("inheritance.")
            || name == "import"
            || name == "export"
            || name == "reexport"
            || name == "implements"
        {
            return name;
        }
    }
    m.captures
        .first()
        .map(|c| capture_names[c.index as usize])
        .unwrap_or("")
}

/// Resolve a symbol name to a `CodeNode`, preferring same-file nodes and
/// then falling back to the project-wide index (preferring exported symbols).
fn resolve_node<'a>(
    name: &str,
    file_path: &str,
    file_nodes: &'a [CodeNode],
    node_index: &HashMap<String, Vec<&'a CodeNode>>,
) -> Option<&'a CodeNode> {
    // Prefer same-file match.
    let local = file_nodes.iter().find(|n| n.name == name);
    if local.is_some() {
        return local;
    }

    // Fall back to project-wide index.
    let candidates = node_index.get(name)?;
    if candidates.is_empty() {
        return None;
    }
    if candidates.len() == 1 {
        return Some(candidates[0]);
    }

    // Prefer exported, then from a different file, then first.
    candidates
        .iter()
        .copied()
        .find(|n| n.exported == Some(true))
        .or_else(|| {
            candidates
                .iter()
                .copied()
                .find(|n| n.file_path != file_path)
        })
        .or(Some(candidates[0]))
}

/// Find the innermost source owner at a 1-based line and 0-based byte column.
fn find_enclosing_node(file_nodes: &[CodeNode], line: u32, column: u32) -> Option<&CodeNode> {
    let mut best: Option<&CodeNode> = None;
    let span = |node: &CodeNode| {
        (
            node.end_line - node.start_line,
            i64::from(node.end_column) - i64::from(node.start_column),
        )
    };
    for node in file_nodes {
        let is_scope = matches!(
            node.kind,
            NodeKind::Function | NodeKind::Method | NodeKind::Class
        );
        if is_scope
            && (node.start_line, node.start_column) <= (line, column)
            && (line, column) < (node.end_line, node.end_column)
        {
            // Pick the tightest enclosure (smallest span).
            if best.is_none_or(|b| span(node) < span(b)) {
                best = Some(node);
            }
        }
    }
    best
}

/// When a callback lacks a separate symbol, its calls can still be
/// inspected under the enclosing source owner. Never jump into its body
/// when looking for a direct calls path. An assigned arrow/function can
/// itself be the owner (a declarator, field or property assignment).
fn script_callback(call: tree_sitter::Node<'_>, owner: &CodeNode) -> bool {
    let owns = |node: tree_sitter::Node<'_>| {
        let start = node.start_position();
        let end = node.end_position();
        (start.row as u32 + 1, start.column as u32) == (owner.start_line, owner.start_column)
            && (end.row as u32 + 1, end.column as u32) == (owner.end_line, owner.end_column)
    };
    let mut cur = call;
    while let Some(p) = cur.parent() {
        if owns(p) {
            return false;
        }
        match p.kind() {
            "arrow_function" | "function_expression" | "generator_function" => {
                let mut value = p;
                while let Some(wrapper) = value.parent() {
                    if !matches!(wrapper.kind(), "parenthesized_expression" | "as_expression") {
                        break;
                    }
                    value = wrapper;
                }
                return !value.parent().is_some_and(|binding| {
                    owns(binding)
                        && match binding.kind() {
                            "variable_declarator"
                            | "field_definition"
                            | "public_field_definition" => {
                                binding.child_by_field_name("value") == Some(value)
                            }
                            "assignment_expression" => {
                                binding.child_by_field_name("right") == Some(value)
                            }
                            _ => false,
                        }
                });
            }
            "method_definition" | "function_declaration" | "generator_function_declaration" => {
                return true
            }
            _ => cur = p,
        }
    }
    false
}

// Default values run when a function is defined. An inner lambda or
// generator may never run. Retain the token with its lexical owner, but
// keep these out of chains through the owner's executable body.
fn python_call_scope(mut child: tree_sitter::Node<'_>, owner: &CodeNode) -> Option<&'static str> {
    while let Some(parent) = child.parent() {
        match parent.kind() {
            "lambda" | "generator_expression" => return Some("python_deferred"),
            "function_definition" => {
                let starts_here = |n: tree_sitter::Node<'_>| {
                    let p = n.start_position();
                    (p.row as u32 + 1, p.column as u32) == (owner.start_line, owner.start_column)
                };
                if !starts_here(parent)
                    && !parent
                        .parent()
                        .is_some_and(|p| p.kind() == "decorated_definition" && starts_here(p))
                {
                    return Some("python_deferred");
                }
                return (parent.child_by_field_name("body") != Some(child))
                    .then_some("python_signature");
            }
            "decorator" | "class_definition" | "type_alias_statement" => {
                return Some("python_definition")
            }
            _ => child = parent,
        }
    }
    None
}

fn in_go_literal(node: tree_sitter::Node<'_>) -> bool {
    let mut current = node.parent();
    while let Some(parent) = current {
        match parent.kind() {
            "func_literal" => return true,
            "function_declaration" | "method_declaration" => return false,
            _ => current = parent.parent(),
        }
    }
    false
}

/// JS/TS callbacks have lexical scope even when they have no symbol name.
fn has_function_ancestor(node: &tree_sitter::Node) -> bool {
    let mut current = node.parent();
    while let Some(parent) = current {
        if matches!(
            parent.kind(),
            "function_declaration"
                | "generator_function_declaration"
                | "function_expression"
                | "generator_function"
                | "arrow_function"
                | "method_definition"
        ) {
            return true;
        }
        current = parent.parent();
    }
    false
}

/// Check if a tree-sitter node is inside an `export_statement` ancestor.
fn is_exported(node: &tree_sitter::Node) -> bool {
    let mut current = node.parent();
    while let Some(parent) = current {
        if parent.kind() == "export_statement" {
            return true;
        }
        current = parent.parent();
    }
    false
}

/// Include contiguous Rust attributes that directly precede an item.  The
/// Tree-sitter Rust grammar represents attributes as sibling `attribute_item`
/// nodes, so `function_item` source alone omits `#[test]` and
/// `#[tokio::test]`.
fn rust_item_source(node: &tree_sitter::Node, source_bytes: &[u8]) -> String {
    let mut attributes = Vec::new();
    let mut previous = node.prev_named_sibling();
    while let Some(attribute) = previous {
        if attribute.kind() != "attribute_item" {
            break;
        }
        attributes.push(node_text(&attribute, source_bytes));
        previous = attribute.prev_named_sibling();
    }
    attributes.reverse();
    attributes.push(node_text(node, source_bytes));
    attributes.join("\n")
}

// tree-sitter-rust 0.23 models a unit type on the left of a where
// predicate as a tuple containing one missing type identifier. Accept
// precisely that shape. A recovery anywhere else invalidates this impl.
fn complete_impl(owner: tree_sitter::Node<'_>, src: &[u8]) -> bool {
    if !owner.has_error() {
        return true;
    }
    let mut pending = vec![owner];
    let mut saw_unit = false;
    while let Some(n) = pending.pop() {
        if n.is_error() {
            return false;
        }
        if n.is_missing() {
            let Some(tuple) = n.parent() else {
                return false;
            };
            let Some(pred) = tuple.parent() else {
                return false;
            };
            if n.kind() != "type_identifier"
                || tuple.kind() != "tuple_type"
                || tuple.named_child_count() != 1
                || tuple.child_count() != 3
                || tuple.utf8_text(src) != Ok("()")
                || pred.kind() != "where_predicate"
                || pred.child_by_field_name("left") != Some(tuple)
                || pred
                    .child_by_field_name("bounds")
                    .is_none_or(|b| b.has_error())
            {
                return false;
            }
            saw_unit = true;
        } else {
            pending.extend(n.children(&mut n.walk()).filter(|k| k.has_error()));
        }
    }
    saw_unit
}

/// Only direct methods of a syntactically complete impl have membership.
fn rust_impl_membership(
    node: &tree_sitter::Node,
    source_bytes: &[u8],
    owners: &mut HashMap<usize, Option<Arc<RustImplMembership>>>,
) -> Option<Arc<RustImplMembership>> {
    if node.kind() != "function_item" {
        return None;
    }
    let body = node.parent()?;
    let owner = body.parent()?;
    if body.kind() != "declaration_list" || owner.kind() != "impl_item" {
        return None;
    }
    owners
        .entry(owner.id())
        .or_insert_with(|| {
            if !complete_impl(owner, source_bytes) {
                return None;
            }
            let receiver = owner.child_by_field_name("type")?;
            Some(Arc::new(RustImplMembership {
                receiver: node_text(&receiver, source_bytes),
                trait_name: owner
                    .child_by_field_name("trait")
                    .map(|trait_node| node_text(&trait_node, source_bytes)),
                start_line: owner.start_position().row as u32 + 1,
                start_column: owner.start_position().column as u32,
                end_line: owner.end_position().row as u32 + 1,
                end_column: owner.end_position().column as u32,
            }))
        })
        .clone()
}

/// Return the lexical Rust module path without changing the public raw name.
fn rust_module_path(node: &tree_sitter::Node, source_bytes: &[u8]) -> Option<String> {
    let mut modules = Vec::new();
    let mut current = node.parent();
    while let Some(parent) = current {
        if parent.kind() == "mod_item" {
            if let Some(name) = parent.child_by_field_name("name") {
                modules.push(node_text(&name, source_bytes));
            }
        }
        current = parent.parent();
    }
    modules.reverse();
    (!modules.is_empty()).then(|| modules.join("."))
}

/// Extract a documentation comment immediately preceding the node.
///
/// Handles JSDoc/Javadoc (`/** ... */`), Python docstrings (triple-quoted
/// strings inside function/class body), `//` line comments, `///` Rust
/// doc comments, and `#` Ruby/Python comments.
fn extract_documentation(node: &tree_sitter::Node, source_bytes: &[u8]) -> Option<String> {
    // Look at the previous named sibling for a comment node.
    if let Some(prev) = node.prev_named_sibling() {
        let kind = prev.kind();
        if kind == "comment" || kind == "line_comment" || kind == "block_comment" {
            return Some(clean_comment(prev.utf8_text(source_bytes).ok()?));
        }
    }

    // For Python: check for expression_statement with string as the first
    // child of a function/class body.
    let node_kind = node.kind();
    if node_kind == "function_definition" || node_kind == "class_definition" {
        if let Some(body) = node.child_by_field_name("body") {
            if let Some(first) = body.named_child(0) {
                if first.kind() == "expression_statement" {
                    if let Some(string_node) = first.named_child(0) {
                        if string_node.kind() == "string" {
                            let text = node_text(&string_node, source_bytes);
                            return Some(strip_quotes(&text));
                        }
                    }
                }
            }
        }
    }

    None
}

// ---------------------------------------------------------------------------
// Utility functions
// ---------------------------------------------------------------------------

/// Extract the text of a tree-sitter node from the source bytes.
fn node_text(node: &tree_sitter::Node, source_bytes: &[u8]) -> String {
    let start = node.start_byte();
    let end = node.end_byte();
    // Lua identity captures are checked before extraction. Bodies and comments
    // use utf8_text directly so unrepresentable excerpts are never retained.
    String::from_utf8_lossy(&source_bytes[start..end]).into_owned()
}

/// Strip surrounding quotes from a string literal.
///
/// Handles triple-quoted strings (`"""..."""`, `'''...'''`) and single/double
/// quotes.
fn strip_quotes(s: &str) -> String {
    if s.starts_with("\"\"\"") || s.starts_with("'''") {
        let inner = &s[3..s.len().saturating_sub(3)];
        return inner.trim().to_string();
    }
    if s.starts_with('"') || s.starts_with('\'') {
        let inner = &s[1..s.len().saturating_sub(1)];
        return inner.to_string();
    }
    s.to_string()
}

/// Clean a comment block, stripping `/** ... */`, `/* ... */` wrappers
/// and leading `*` on each line.
fn clean_comment(text: &str) -> String {
    let mut cleaned = text;

    // Strip opening wrapper.
    let owned: String;
    if cleaned.starts_with("/**") {
        owned = cleaned[3..].to_string();
        cleaned = &owned;
    } else if cleaned.starts_with("/*") {
        owned = cleaned[2..].to_string();
        cleaned = &owned;
    } else {
        owned = cleaned.to_string();
        cleaned = &owned;
    }

    // Strip closing wrapper.
    let cleaned_owned = if let Some(stripped) = cleaned.strip_suffix("*/") {
        stripped.to_string()
    } else {
        cleaned.to_string()
    };

    // Strip leading * on each line.
    let result: String = cleaned_owned
        .lines()
        .map(|line| {
            let trimmed = line.trim_start();
            if let Some(rest) = trimmed.strip_prefix("* ") {
                rest.to_string()
            } else if let Some(rest) = trimmed.strip_prefix('*') {
                rest.to_string()
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    let result = result.trim().to_string();

    // Strip /// or // prefix for line comments.
    if let Some(stripped) = result.strip_prefix("///") {
        return stripped.trim().to_string();
    }
    if let Some(stripped) = result.strip_prefix("//") {
        return stripped.trim().to_string();
    }

    // Strip # prefix for Ruby/Python comments.
    if let Some(stripped) = result.strip_prefix('#') {
        return stripped.trim().to_string();
    }

    result
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::indexer::parser::CodeParser;
    use crate::types::Language;

    // -- Helper to parse and extract nodes --------------------------------

    fn parse_and_extract_nodes(source: &str, language: Language) -> Vec<CodeNode> {
        parse_and_extract_nodes_file(source, language, "test.ts")
    }

    fn parse_and_extract_nodes_file(
        source: &str,
        language: Language,
        file_path: &str,
    ) -> Vec<CodeNode> {
        let parser = CodeParser::new();
        let tree = parser.parse(source, language).expect("parse failed");
        Extractor::extract_nodes(&tree, file_path, language, source).expect("extract failed")
    }

    #[test]
    fn deeply_nested_callable_assignments_keep_the_entire_qualified_name() {
        let tail = ".a".repeat(10_000);
        let name = format!("app{tail}.submit");
        let source = format!(
            "app['dynamic']{tail}.ignore = function () {{}};\n{name} = async function () {{}};"
        );
        let nodes = parse_and_extract_nodes_file(&source, Language::JavaScript, "tree.js");
        let submit = nodes.iter().find(|node| node.name == "submit").unwrap();
        assert_eq!(submit.qualified_name.as_deref(), Some(name.as_str()));
        assert!(!nodes.iter().any(|node| node.name == "ignore"));
    }

    fn parse_and_extract_edges(
        source: &str,
        language: Language,
        file_nodes: &[CodeNode],
    ) -> Vec<CodeEdge> {
        parse_and_extract_edges_file(source, language, file_nodes, "test.ts")
    }

    fn parse_and_extract_edges_file(
        source: &str,
        language: Language,
        file_nodes: &[CodeNode],
        file_path: &str,
    ) -> Vec<CodeEdge> {
        let parser = CodeParser::new();
        let tree = parser.parse(source, language).expect("parse failed");
        let node_index: HashMap<String, Vec<&CodeNode>> = HashMap::new();
        Extractor::extract_edges(&tree, file_path, language, source, file_nodes, &node_index)
            .expect("extract failed")
    }

    // -- Node extraction tests -------------------------------------------

    #[test]
    fn extract_nodes_from_typescript_class() {
        let source = r#"
export class UserService {
    getUser(id: number): User {
        return { id, name: "test" };
    }

    deleteUser(id: number): void {
        // ...
    }
}
"#;

        let nodes = parse_and_extract_nodes(source, Language::TypeScript);

        // Should find: class UserService, method getUser, method deleteUser
        assert!(
            nodes.len() >= 3,
            "expected at least 3 nodes (class + 2 methods), got {}: {:?}",
            nodes.len(),
            nodes.iter().map(|n| (&n.name, &n.kind)).collect::<Vec<_>>()
        );

        // Verify the class node.
        let class_node = nodes.iter().find(|n| n.name == "UserService");
        assert!(class_node.is_some(), "should find UserService class");
        let class_node = class_node.unwrap();
        assert_eq!(class_node.kind, NodeKind::Class);
        assert_eq!(class_node.exported, Some(true));
        assert_eq!(class_node.file_path, "test.ts");

        // Verify a method node.
        let method_node = nodes.iter().find(|n| n.name == "getUser");
        assert!(method_node.is_some(), "should find getUser method");
        let method_node = method_node.unwrap();
        assert_eq!(method_node.kind, NodeKind::Method);

        // Verify the other method.
        let delete_node = nodes.iter().find(|n| n.name == "deleteUser");
        assert!(delete_node.is_some(), "should find deleteUser method");
        assert_eq!(delete_node.unwrap().kind, NodeKind::Method);
    }

    #[test]
    fn extract_containment_edges_class_to_method() {
        let source = r#"
class Calculator {
    add(a: number, b: number): number {
        return a + b;
    }

    subtract(a: number, b: number): number {
        return a - b;
    }
}
"#;

        let nodes = parse_and_extract_nodes(source, Language::TypeScript);

        // Verify we have the class and methods.
        let class_node = nodes.iter().find(|n| n.name == "Calculator");
        assert!(class_node.is_some(), "should find Calculator class");
        let add_node = nodes.iter().find(|n| n.name == "add");
        assert!(add_node.is_some(), "should find add method");
        let sub_node = nodes.iter().find(|n| n.name == "subtract");
        assert!(sub_node.is_some(), "should find subtract method");

        // Extract edges.
        let edges = parse_and_extract_edges(source, Language::TypeScript, &nodes);

        // Filter to containment edges.
        let containment: Vec<&CodeEdge> = edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Contains)
            .collect();

        assert_eq!(
            containment.len(),
            2,
            "expected 2 containment edges, got {}: {:?}",
            containment.len(),
            containment
        );

        // Both should have the Calculator class as source.
        let class_id = &class_node.unwrap().id;
        for edge in &containment {
            assert_eq!(
                &edge.source, class_id,
                "containment edge source should be Calculator"
            );
        }

        // Targets should be the two methods.
        let add_id = &add_node.unwrap().id;
        let sub_id = &sub_node.unwrap().id;
        let targets: HashSet<&str> = containment.iter().map(|e| e.target.as_str()).collect();
        assert!(
            targets.contains(add_id.as_str()),
            "should contain add method"
        );
        assert!(
            targets.contains(sub_id.as_str()),
            "should contain subtract method"
        );
    }

    // -- Utility tests ---------------------------------------------------

    #[test]
    fn test_strip_quotes() {
        assert_eq!(strip_quotes("\"hello\""), "hello");
        assert_eq!(strip_quotes("'hello'"), "hello");
        assert_eq!(strip_quotes("\"\"\"docstring\"\"\""), "docstring");
        assert_eq!(strip_quotes("'''docstring'''"), "docstring");
        assert_eq!(strip_quotes("no quotes"), "no quotes");
    }

    #[test]
    fn test_clean_comment() {
        assert_eq!(
            clean_comment("/** This is a JSDoc comment. */"),
            "This is a JSDoc comment."
        );
        assert_eq!(clean_comment("/* block comment */"), "block comment");
        assert_eq!(clean_comment("// line comment"), "line comment");
    }

    #[test]
    fn test_builtin_types_contains_expected() {
        let builtins = builtin_types();
        assert!(builtins.contains("string"));
        assert!(builtins.contains("Promise"));
        assert!(builtins.contains("Record"));
        assert!(!builtins.contains("MyCustomType"));
    }

    #[test]
    fn extract_nodes_function_declaration() {
        let source = "function greet(name: string): string { return name; }";
        let nodes = parse_and_extract_nodes(source, Language::TypeScript);

        let func = nodes.iter().find(|n| n.name == "greet");
        assert!(func.is_some(), "should find greet function");
        assert_eq!(func.unwrap().kind, NodeKind::Function);
    }

    #[test]
    fn extract_nodes_interface_and_enum() {
        let source = r#"
interface User {
    id: number;
    name: string;
}

enum Status {
    Active,
    Inactive,
}
"#;
        let nodes = parse_and_extract_nodes(source, Language::TypeScript);

        let iface = nodes.iter().find(|n| n.name == "User");
        assert!(iface.is_some(), "should find User interface");
        assert_eq!(iface.unwrap().kind, NodeKind::Interface);

        let enumeration = nodes.iter().find(|n| n.name == "Status");
        assert!(enumeration.is_some(), "should find Status enum");
        assert_eq!(enumeration.unwrap().kind, NodeKind::Enum);
    }

    #[test]
    fn extract_nodes_deduplicates() {
        // A class with heritage will match both @definition.class and
        // @definition.class_with_heritage, but should appear only once.
        let source = r#"
class Dog extends Animal {
    bark() {}
}
"#;
        let nodes = parse_and_extract_nodes(source, Language::TypeScript);
        let dogs: Vec<&CodeNode> = nodes.iter().filter(|n| n.name == "Dog").collect();
        assert_eq!(dogs.len(), 1, "Dog should appear exactly once after dedup");
    }

    #[test]
    fn extract_nodes_python_function() {
        let source = r#"
def greet(name):
    """Say hello."""
    return f"Hello, {name}!"
"#;
        let nodes = parse_and_extract_nodes(source, Language::Python);
        let func = nodes.iter().find(|n| n.name == "greet");
        assert!(func.is_some(), "should find greet function");
        assert_eq!(func.unwrap().kind, NodeKind::Function);
    }

    #[test]
    fn python_module_imports_use_the_declared_package_and_parent_depth() {
        let source = "import app.base as b, app.tools\nfrom ..base import Client, other\nfrom . import peer\nfrom ...bad import named\nfrom ....past.root import X\n";
        let edges =
            parse_and_extract_edges_file(source, Language::Python, &[], "src/app/sub/use.py");
        let mut modules: Vec<_> = edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Imports)
            .map(|e| (e.line, e.target.as_str()))
            .collect();
        modules.sort_unstable();
        assert_eq!(
            modules,
            vec![
                (1, "module:app.base"),
                (1, "module:app.tools"),
                (2, "module:app.base"),
                (3, "module:app.sub")
            ]
        );
    }

    #[test]
    fn extract_import_edges_from_typescript() {
        let source = r#"
import { User } from "./models";
import express from "express";
"#;
        let nodes = parse_and_extract_nodes(source, Language::TypeScript);
        let edges = parse_and_extract_edges(source, Language::TypeScript, &nodes);

        let imports: Vec<&CodeEdge> = edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Imports)
            .collect();

        assert!(
            imports.len() >= 2,
            "expected at least 2 import edges, got {}",
            imports.len()
        );

        // Verify module specifiers.
        let targets: Vec<&str> = imports.iter().map(|e| e.target.as_str()).collect();
        assert!(targets.contains(&"module:./models"));
        assert!(targets.contains(&"module:express"));
    }

    // =====================================================================
    // Go tests
    // =====================================================================

    #[test]
    fn extract_go_functions_and_structs() {
        let source = r#"
package main

func Hello(name string) string {
    return "Hello, " + name
}

func Add(a, b int) int {
    return a + b
}
"#;
        let nodes = parse_and_extract_nodes_file(source, Language::Go, "main.go");

        let hello = nodes.iter().find(|n| n.name == "Hello");
        assert!(hello.is_some(), "should find Hello function");
        assert_eq!(hello.unwrap().kind, NodeKind::Function);

        let add = nodes.iter().find(|n| n.name == "Add");
        assert!(add.is_some(), "should find Add function");
        assert_eq!(add.unwrap().kind, NodeKind::Function);
    }

    #[test]
    fn extract_go_struct_and_interface() {
        let source = r#"
package models

type User struct {
    ID   int
    Name string
}

type Repository interface {
    FindByID(id int) *User
    Save(user *User) error
}
"#;
        let nodes = parse_and_extract_nodes_file(source, Language::Go, "models.go");

        let user = nodes
            .iter()
            .find(|n| n.name == "User" && n.kind == NodeKind::Class);
        assert!(user.is_some(), "should find User struct (mapped to Class)");

        let repo = nodes.iter().find(|n| n.name == "Repository");
        assert!(repo.is_some(), "should find Repository interface");
        assert_eq!(repo.unwrap().kind, NodeKind::Interface);
    }

    #[test]
    fn extract_go_method_and_imports() {
        let source = r#"
package main

import "fmt"

func (u *User) String() string {
    return fmt.Sprintf("%s (%d)", u.Name, u.ID)
}
"#;
        let nodes = parse_and_extract_nodes_file(source, Language::Go, "main.go");
        let edges = parse_and_extract_edges_file(source, Language::Go, &nodes, "main.go");

        let method = nodes.iter().find(|n| n.name == "String");
        assert!(method.is_some(), "should find String method");
        assert_eq!(method.unwrap().kind, NodeKind::Method);

        let imports: Vec<&CodeEdge> = edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Imports)
            .collect();
        assert!(
            !imports.is_empty(),
            "should find import edges, got: {:?}",
            edges
                .iter()
                .map(|e| (&e.kind, &e.target))
                .collect::<Vec<_>>()
        );
    }

    // =====================================================================
    // Rust tests
    // =====================================================================

    #[test]
    fn extract_rust_functions_and_structs() {
        let source = r#"
fn hello(name: &str) -> String {
    format!("Hello, {}", name)
}

struct Config {
    port: u16,
    host: String,
}
"#;
        let nodes = parse_and_extract_nodes_file(source, Language::Rust, "lib.rs");

        let hello = nodes.iter().find(|n| n.name == "hello");
        assert!(hello.is_some(), "should find hello function");
        assert_eq!(hello.unwrap().kind, NodeKind::Function);

        let config = nodes
            .iter()
            .find(|n| n.name == "Config" && n.kind == NodeKind::Struct);
        assert!(config.is_some(), "should find Config as a Rust struct");
    }

    #[test]
    fn extract_rust_trait_and_enum() {
        let source = r#"
trait Drawable {
    fn draw(&self);
    fn area(&self) -> f64;
}

enum Shape {
    Circle(f64),
    Rectangle(f64, f64),
}
"#;
        let nodes = parse_and_extract_nodes_file(source, Language::Rust, "lib.rs");

        let drawable = nodes.iter().find(|n| n.name == "Drawable");
        assert!(drawable.is_some(), "should find Drawable trait");
        assert_eq!(drawable.unwrap().kind, NodeKind::Interface);

        let shape = nodes.iter().find(|n| n.name == "Shape");
        assert!(shape.is_some(), "should find Shape enum");
        assert_eq!(shape.unwrap().kind, NodeKind::Enum);
    }

    #[test]
    fn extract_rust_impl_methods_and_use() {
        let source = r#"
use std::fmt;

struct Point {
    x: f64,
    y: f64,
}

impl Point {
    fn new(x: f64, y: f64) -> Self {
        Point { x, y }
    }

    fn distance(&self, other: &Point) -> f64 {
        ((self.x - other.x).powi(2) + (self.y - other.y).powi(2)).sqrt()
    }
}
"#;
        let nodes = parse_and_extract_nodes_file(source, Language::Rust, "lib.rs");
        let edges = parse_and_extract_edges_file(source, Language::Rust, &nodes, "lib.rs");

        let new_fn = nodes
            .iter()
            .find(|n| n.name == "new" && n.kind == NodeKind::Method);
        assert!(new_fn.is_some(), "should find new as Method inside impl");

        let distance = nodes
            .iter()
            .find(|n| n.name == "distance" && n.kind == NodeKind::Method);
        assert!(
            distance.is_some(),
            "should find distance as Method inside impl"
        );

        let imports: Vec<&CodeEdge> = edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Imports)
            .collect();
        assert!(!imports.is_empty(), "should find use import edges");
    }

    #[test]
    fn retains_rust_test_attributes_and_test_module_scope() {
        let source = r#"
mod tests {
    #[tokio::test]
    async fn run_tool_call_loop() {}
}
"#;
        let nodes = parse_and_extract_nodes_file(source, Language::Rust, "lib.rs");
        let test = nodes
            .iter()
            .find(|node| node.name == "run_tool_call_loop")
            .expect("tokio test function");

        assert_eq!(
            test.qualified_name.as_deref(),
            Some("tests.run_tool_call_loop")
        );
        assert!(test
            .body
            .as_deref()
            .is_some_and(|body| body.starts_with("#[tokio::test]")));
    }

    // =====================================================================
    // Java tests
    // =====================================================================

    #[test]
    fn extract_java_class_and_methods() {
        let source = r#"
public class Calculator {
    public int add(int a, int b) {
        return a + b;
    }

    public int subtract(int a, int b) {
        return a - b;
    }
}
"#;
        let nodes = parse_and_extract_nodes_file(source, Language::Java, "Calculator.java");

        let calc = nodes.iter().find(|n| n.name == "Calculator");
        assert!(calc.is_some(), "should find Calculator class");
        assert_eq!(calc.unwrap().kind, NodeKind::Class);

        let add = nodes.iter().find(|n| n.name == "add");
        assert!(add.is_some(), "should find add method");
        assert_eq!(add.unwrap().kind, NodeKind::Method);

        let sub = nodes.iter().find(|n| n.name == "subtract");
        assert!(sub.is_some(), "should find subtract method");
        assert_eq!(sub.unwrap().kind, NodeKind::Method);
    }

    #[test]
    fn extract_java_interface_and_enum() {
        let source = r#"
public interface Repository {
    Object findById(int id);
    void save(Object entity);
}

public enum Status {
    ACTIVE,
    INACTIVE,
    PENDING
}
"#;
        let nodes = parse_and_extract_nodes_file(source, Language::Java, "Types.java");

        let repo = nodes.iter().find(|n| n.name == "Repository");
        assert!(repo.is_some(), "should find Repository interface");
        assert_eq!(repo.unwrap().kind, NodeKind::Interface);

        let status = nodes.iter().find(|n| n.name == "Status");
        assert!(status.is_some(), "should find Status enum");
        assert_eq!(status.unwrap().kind, NodeKind::Enum);
    }

    #[test]
    fn extract_java_imports_and_inheritance() {
        let source = r#"
import java.util.List;
import java.util.ArrayList;

public class Dog extends Animal {
    public void bark() {
        System.out.println("Woof!");
    }
}
"#;
        let nodes = parse_and_extract_nodes_file(source, Language::Java, "Dog.java");
        let edges = parse_and_extract_edges_file(source, Language::Java, &nodes, "Dog.java");

        let dog = nodes.iter().find(|n| n.name == "Dog");
        assert!(dog.is_some(), "should find Dog class");

        let imports: Vec<&CodeEdge> = edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Imports)
            .collect();
        assert!(
            imports.len() >= 2,
            "should find at least 2 import edges, got {}",
            imports.len()
        );

        let extends: Vec<&CodeEdge> = edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Extends)
            .collect();
        assert!(
            !extends.is_empty(),
            "should find extends edge for Dog -> Animal"
        );
    }

    // =====================================================================
    // C tests
    // =====================================================================

    #[test]
    fn extract_c_functions_and_structs() {
        let source = r#"
#include <stdio.h>
#include <stdlib.h>

struct Point {
    int x;
    int y;
};

int add(int a, int b) {
    return a + b;
}

void print_point(struct Point* p) {
    printf("(%d, %d)\n", p->x, p->y);
}
"#;
        let nodes = parse_and_extract_nodes_file(source, Language::C, "main.c");
        let edges = parse_and_extract_edges_file(source, Language::C, &nodes, "main.c");

        let add = nodes
            .iter()
            .find(|n| n.name == "add" && n.kind == NodeKind::Function);
        assert!(add.is_some(), "should find add function");

        let print_point = nodes.iter().find(|n| n.name == "print_point");
        assert!(print_point.is_some(), "should find print_point function");

        let point = nodes
            .iter()
            .find(|n| n.name == "Point" && n.kind == NodeKind::Class);
        assert!(
            point.is_some(),
            "should find Point struct (mapped to Class)"
        );

        let imports: Vec<&CodeEdge> = edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Imports)
            .collect();
        assert!(
            imports.len() >= 2,
            "should find at least 2 #include edges, got {}",
            imports.len()
        );
    }

    // =====================================================================
    // C++ tests
    // =====================================================================

    #[test]
    fn extract_cpp_class_and_methods() {
        let source = r#"
#include <string>

class Animal {
public:
    virtual void speak() = 0;
};

class Dog : public Animal {
public:
    void speak() override {
        // bark
    }

    std::string name;
};
"#;
        let nodes = parse_and_extract_nodes_file(source, Language::Cpp, "animal.cpp");
        let edges = parse_and_extract_edges_file(source, Language::Cpp, &nodes, "animal.cpp");

        let animal = nodes
            .iter()
            .find(|n| n.name == "Animal" && n.kind == NodeKind::Class);
        assert!(animal.is_some(), "should find Animal class");

        let dog = nodes
            .iter()
            .find(|n| n.name == "Dog" && n.kind == NodeKind::Class);
        assert!(dog.is_some(), "should find Dog class");

        let extends: Vec<&CodeEdge> = edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Extends)
            .collect();
        assert!(
            !extends.is_empty(),
            "should find extends edge for Dog -> Animal"
        );
    }

    #[test]
    fn extract_cpp_namespace_and_templates() {
        let source = r#"
namespace math {

int add(int a, int b) {
    return a + b;
}

double multiply(double a, double b) {
    return a * b;
}

}
"#;
        let nodes = parse_and_extract_nodes_file(source, Language::Cpp, "math.cpp");

        let add = nodes
            .iter()
            .find(|n| n.name == "add" && n.kind == NodeKind::Function);
        assert!(add.is_some(), "should find add function");

        let multiply = nodes
            .iter()
            .find(|n| n.name == "multiply" && n.kind == NodeKind::Function);
        assert!(multiply.is_some(), "should find multiply function");
    }

    #[test]
    fn extract_c_and_cpp_pointer_return_functions() {
        let c_source = r#"
struct widget;

struct widget * create_widget(void) {
    return 0;
}

struct widget * declared_widget(void);
"#;
        let c_nodes = parse_and_extract_nodes_file(c_source, Language::C, "widget.c");
        assert!(
            c_nodes
                .iter()
                .any(|node| node.name == "create_widget" && node.kind == NodeKind::Function),
            "C pointer-return definitions should be indexed"
        );
        assert!(
            c_nodes
                .iter()
                .any(|node| node.name == "declared_widget" && node.kind == NodeKind::Function),
            "C pointer-return prototypes should be indexed"
        );

        let cpp_source = r#"
struct Widget {};

struct Factory {
    static Widget * create();
};

Widget * Factory::create() {
    return nullptr;
}

template <typename T>
T * clone(T * value) {
    return value;
}
"#;
        let cpp_nodes = parse_and_extract_nodes_file(cpp_source, Language::Cpp, "factory.cpp");
        assert!(
            cpp_nodes
                .iter()
                .any(|node| node.name == "create" && node.kind == NodeKind::Method),
            "qualified C++ pointer-return methods should be indexed"
        );
        assert!(
            cpp_nodes
                .iter()
                .any(|node| node.name == "clone" && node.kind == NodeKind::Function),
            "template C++ pointer-return functions should be indexed"
        );
    }

    // =====================================================================
    // C# tests
    // =====================================================================

    #[test]
    fn extract_csharp_class_and_interface() {
        let source = r#"
using System;
using System.Collections.Generic;

public interface IRepository {
    void Save(object entity);
}

public class UserService {
    public void CreateUser(string name) {
        Console.WriteLine(name);
    }
}
"#;
        let nodes = parse_and_extract_nodes_file(source, Language::CSharp, "Service.cs");
        let edges = parse_and_extract_edges_file(source, Language::CSharp, &nodes, "Service.cs");

        let repo = nodes.iter().find(|n| n.name == "IRepository");
        assert!(repo.is_some(), "should find IRepository interface");
        assert_eq!(repo.unwrap().kind, NodeKind::Interface);

        let svc = nodes.iter().find(|n| n.name == "UserService");
        assert!(svc.is_some(), "should find UserService class");
        assert_eq!(svc.unwrap().kind, NodeKind::Class);

        let imports: Vec<&CodeEdge> = edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Imports)
            .collect();
        assert!(
            imports.len() >= 2,
            "should find at least 2 using import edges, got {}",
            imports.len()
        );
    }

    // =====================================================================
    // PHP tests
    // =====================================================================

    #[test]
    fn extract_php_class_and_interface() {
        let source = r#"<?php

interface Loggable {
    public function log(string $message): void;
}

class UserController {
    public function index(): void {
        echo "Hello";
    }

    public function show(int $id): void {
        echo $id;
    }
}
"#;
        let nodes = parse_and_extract_nodes_file(source, Language::Php, "controller.php");

        let loggable = nodes.iter().find(|n| n.name == "Loggable");
        assert!(loggable.is_some(), "should find Loggable interface");
        assert_eq!(loggable.unwrap().kind, NodeKind::Interface);

        let ctrl = nodes.iter().find(|n| n.name == "UserController");
        assert!(ctrl.is_some(), "should find UserController class");
        assert_eq!(ctrl.unwrap().kind, NodeKind::Class);

        let index = nodes.iter().find(|n| n.name == "index");
        assert!(index.is_some(), "should find index method");
        assert_eq!(index.unwrap().kind, NodeKind::Method);
    }

    // =====================================================================
    // Ruby tests
    // =====================================================================

    #[test]
    fn extract_ruby_class_and_methods() {
        let source = r#"
class Animal
  def initialize(name)
    @name = name
  end

  def speak
    raise NotImplementedError
  end
end

class Dog < Animal
  def speak
    "Woof!"
  end
end
"#;
        let nodes = parse_and_extract_nodes_file(source, Language::Ruby, "animal.rb");
        let edges = parse_and_extract_edges_file(source, Language::Ruby, &nodes, "animal.rb");

        let animal = nodes
            .iter()
            .find(|n| n.name == "Animal" && n.kind == NodeKind::Class);
        assert!(animal.is_some(), "should find Animal class");

        let dog = nodes
            .iter()
            .find(|n| n.name == "Dog" && n.kind == NodeKind::Class);
        assert!(dog.is_some(), "should find Dog class");

        let init = nodes
            .iter()
            .find(|n| n.name == "initialize" && n.kind == NodeKind::Method);
        assert!(init.is_some(), "should find initialize method");

        let extends: Vec<&CodeEdge> = edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Extends)
            .collect();
        assert!(
            !extends.is_empty(),
            "should find extends edge for Dog -> Animal"
        );
    }

    // =====================================================================
    // Kotlin tests
    // =====================================================================

    #[test]
    fn extract_kotlin_class_and_functions() {
        let source = r#"
fun greet(name: String): String {
    return "Hello, $name"
}

class Calculator {
    val pi = 3.14

    fun add(a: Int, b: Int): Int {
        return a + b
    }
}
"#;
        let nodes = parse_and_extract_nodes_file(source, Language::Kotlin, "calc.kt");

        let greet = nodes
            .iter()
            .find(|n| n.name == "greet" && n.kind == NodeKind::Function);
        assert!(greet.is_some(), "should find greet function");

        let calc = nodes
            .iter()
            .find(|n| n.name == "Calculator" && n.kind == NodeKind::Class);
        assert!(calc.is_some(), "should find Calculator class");
    }

    // =====================================================================
    // Builtin types (expanded)
    // =====================================================================

    #[test]
    fn test_builtin_types_multilang() {
        let builtins = builtin_types();
        // Go
        assert!(builtins.contains("int32"), "Go int32");
        assert!(builtins.contains("float64"), "Go float64");
        assert!(builtins.contains("error"), "Go error");
        // Rust
        assert!(builtins.contains("i32"), "Rust i32");
        assert!(builtins.contains("Vec"), "Rust Vec");
        assert!(builtins.contains("Option"), "Rust Option");
        assert!(builtins.contains("Arc"), "Rust Arc");
        // Java
        assert!(builtins.contains("Integer"), "Java Integer");
        assert!(builtins.contains("ArrayList"), "Java ArrayList");
        // C#
        assert!(builtins.contains("decimal"), "C# decimal");
        assert!(builtins.contains("Dictionary"), "C# Dictionary");
        // C/C++
        assert!(builtins.contains("size_t"), "C size_t");
        assert!(builtins.contains("auto"), "C++ auto");
        // PHP
        assert!(builtins.contains("mixed"), "PHP mixed");
        assert!(builtins.contains("callable"), "PHP callable");
        // Kotlin
        assert!(builtins.contains("Unit"), "Kotlin Unit");
        assert!(builtins.contains("Nothing"), "Kotlin Nothing");
        // Still works for TS
        assert!(!builtins.contains("MyCustomType"));
    }

    // =====================================================================
    // Qualified name tests
    // =====================================================================

    #[test]
    fn qualified_name_for_typescript_class_method() {
        let source = r#"
class UserService {
    getUser(id: number): User {
        return { id, name: "test" };
    }

    deleteUser(id: number): void {
        // ...
    }
}
"#;
        let nodes = parse_and_extract_nodes(source, Language::TypeScript);

        let get_user = nodes.iter().find(|n| n.name == "getUser");
        assert!(get_user.is_some(), "should find getUser method");
        assert_eq!(
            get_user.unwrap().qualified_name.as_deref(),
            Some("UserService.getUser"),
            "method should have qualified name ClassName.methodName"
        );

        let delete_user = nodes.iter().find(|n| n.name == "deleteUser");
        assert!(delete_user.is_some(), "should find deleteUser method");
        assert_eq!(
            delete_user.unwrap().qualified_name.as_deref(),
            Some("UserService.deleteUser"),
        );
    }

    #[test]
    fn qualified_name_not_set_for_standalone_function() {
        let source = "function greet(name: string): string { return name; }";
        let nodes = parse_and_extract_nodes(source, Language::TypeScript);

        let func = nodes.iter().find(|n| n.name == "greet");
        assert!(func.is_some(), "should find greet function");
        assert_eq!(
            func.unwrap().qualified_name,
            None,
            "standalone function should NOT have qualified_name"
        );
    }

    #[test]
    fn qualified_name_for_rust_impl_methods() {
        let source = r#"
struct Point {
    x: f64,
    y: f64,
}

impl Point {
    fn new(x: f64, y: f64) -> Self {
        Point { x, y }
    }

    fn distance(&self, other: &Point) -> f64 {
        ((self.x - other.x).powi(2) + (self.y - other.y).powi(2)).sqrt()
    }
}
"#;
        let nodes = parse_and_extract_nodes_file(source, Language::Rust, "lib.rs");

        let point_nodes: Vec<_> = nodes.iter().filter(|n| n.name == "Point").collect();
        let methods: Vec<_> = nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Method)
            .collect();
        assert_eq!(point_nodes.len(), 1);
        assert_eq!(point_nodes[0].kind, NodeKind::Struct);
        assert_eq!((point_nodes[0].start_line, point_nodes[0].end_line), (2, 5));
        assert_eq!(methods.len(), 2);
        assert_eq!((methods[0].start_line, methods[0].end_line), (8, 10));
        assert_eq!((methods[1].start_line, methods[1].end_line), (12, 14));
        let expected = RustImplMembership {
            receiver: "Point".into(),
            trait_name: None,
            start_line: 7,
            start_column: 0,
            end_line: 15,
            end_column: 1,
        };
        for method in &methods {
            assert_eq!(method.rust_impl.as_deref(), Some(&expected));
            assert_eq!(method.qualified_name, None);
        }
        let mut edges = Vec::new();
        extract_containment_edges(&nodes, &mut edges);
        assert!(!edges.iter().any(|edge| edge.source == point_nodes[0].id));
    }

    #[test]
    fn qualified_name_class_does_not_get_qualified_name() {
        let source = r#"
class Animal {
    speak() {}
}
"#;
        let nodes = parse_and_extract_nodes(source, Language::TypeScript);

        let class = nodes.iter().find(|n| n.name == "Animal");
        assert!(class.is_some(), "should find Animal class");
        assert_eq!(
            class.unwrap().qualified_name,
            None,
            "class itself should NOT have qualified_name"
        );
    }

    #[test]
    fn qualified_name_for_java_class_method() {
        let source = r#"
public class Calculator {
    public int add(int a, int b) {
        return a + b;
    }
}
"#;
        let nodes = parse_and_extract_nodes_file(source, Language::Java, "Calculator.java");

        let add = nodes.iter().find(|n| n.name == "add");
        assert!(add.is_some(), "should find add method");
        assert_eq!(
            add.unwrap().qualified_name.as_deref(),
            Some("Calculator.add"),
            "Java method should have qualified name ClassName.methodName"
        );
    }

    #[test]
    fn body_truncation_does_not_panic_on_multibyte_chars() {
        // Build a TypeScript source where a function body contains flag emojis
        // right around the MAX_BODY_LEN (2000 byte) boundary.
        // Each flag emoji (e.g. 🇬🇧) is 8 bytes (two regional indicators).
        // We pad to just before 2000 then place emojis across the boundary.
        let padding = "x".repeat(1995);
        let source = format!("const flagMap = {{\n{}: \"🇬🇧🇺🇸🇫🇷🇩🇪🇯🇵\"\n}};", padding);
        // This previously panicked with:
        //   byte index 2000 is not a char boundary; it is inside '🇬'
        let nodes = parse_and_extract_nodes(&source, Language::TypeScript);
        // Should not panic. If we got here, the fix works.
        // Also verify the body is truncated (not the full source).
        for node in &nodes {
            if let Some(ref body) = node.body {
                assert!(
                    body.is_char_boundary(body.len()),
                    "body must end on a valid char boundary"
                );
                if body.len() > MAX_BODY_LEN + 10 {
                    panic!(
                        "body should be truncated near MAX_BODY_LEN, got {}",
                        body.len()
                    );
                }
            }
        }
    }
}
