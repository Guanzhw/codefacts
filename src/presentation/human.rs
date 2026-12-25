//! Workflow-owned human projections. The Markdown renderer remains generic:
//! it emits every value supplied here, without guessing which facts matter.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use super::hide_hashes_and_nulls;

pub(super) fn project(workflow: &str, mut value: Value) -> Value {
    hide_hashes_and_nulls(&mut value);
    let ids = disambiguated_ids(&value);
    let fields = value.as_object_mut().expect("workflow result object");
    if let Some(freshness) = fields.remove("freshness") {
        fields.insert("freshness".into(), freshness["status"].clone());
        fields.insert(
            "repository_root".into(),
            freshness["repository_root"].clone(),
        );
        fields.insert("generation".into(), freshness["generation"].clone());
        let reasons: Map<String, Value> = [
            "files_too_large",
            "files_unreadable",
            "files_parse_failed",
            "files_extract_failed",
            "files_failed",
        ]
        .into_iter()
        .filter_map(|name| {
            freshness
                .get(name)
                .filter(|count| count.as_u64() != Some(0))
                .map(|count| (name.into(), count.clone()))
        })
        .collect();
        if !reasons.is_empty() {
            fields.insert("partial_files".into(), Value::Object(reasons));
        }
    }
    // These are presentation metadata, never source facts.
    fields.remove("format");
    if fields
        .get("next")
        .is_some_and(|value| value.as_object().is_some_and(Map::is_empty))
    {
        fields.remove("next");
    }
    let numbered = workflow == "impact" && super::direct_calls::project(fields) == Some(true);
    if let Some(matches) = fields.get_mut("matches") {
        symbol_list(matches, None, &ids, true);
        if numbered {
            for (i, m) in matches
                .as_array_mut()
                .expect("symbol list")
                .iter_mut()
                .enumerate()
            {
                m["target"] = json!(format!("M{}", i + 1));
            }
        }
    }
    match workflow {
        "map" => {
            fields.remove("files_indexed_this_refresh");
            if let Some(report) = fields.get_mut("unresolved_references") {
                unresolved_references(report);
            }
        }
        "search" => search(fields, &ids),
        "outline" => {
            let file = fields
                .get("file_path")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if let Some(symbols) = fields.get_mut("symbols") {
                symbol_list(symbols, file.as_deref(), &ids, false);
            }
        }
        "expand" => neighborhood(fields, &ids),
        "impact" => {
            impact(fields, &ids);
            super::direct_calls::attach_receivers(fields);
        }
        "path" => path(fields, &ids),
        _ => unreachable!("human projection requires a known structured workflow"),
    }
    value
}

// A visible same-name collision needs exact selection IDs even when file or line
// ranges differ. Ambiguous resolution candidates always retain their IDs.
fn disambiguated_ids(value: &Value) -> HashSet<String> {
    fn visit(value: &Value, groups: &mut HashMap<String, HashSet<String>>) {
        match value {
            Value::Object(fields) => {
                if let (Some(id), Some(name)) = (
                    fields.get("id").and_then(Value::as_str),
                    fields.get("name").and_then(Value::as_str),
                ) {
                    groups.entry(name.into()).or_default().insert(id.into());
                }
                for value in fields.values() {
                    visit(value, groups);
                }
            }
            Value::Array(values) => {
                for value in values {
                    visit(value, groups);
                }
            }
            _ => {}
        }
    }
    let mut groups = HashMap::new();
    visit(value, &mut groups);
    groups
        .into_values()
        .filter(|ids| ids.len() > 1)
        .flatten()
        .collect()
}

fn locator(evidence: &Value, shared_file: Option<&str>) -> String {
    let file = evidence["file_path"].as_str().expect("evidence file");
    let mut at = if Some(file) == shared_file {
        String::new()
    } else {
        file.to_owned()
    };
    if let Some(start) = evidence.get("start_line").and_then(Value::as_u64) {
        if !at.is_empty() {
            at.push(':');
        }
        at.push_str(&start.to_string());
        if let Some(end) = evidence
            .get("end_line")
            .and_then(Value::as_u64)
            .filter(|end| *end != start)
        {
            at.push('-');
            at.push_str(&end.to_string());
        }
    }
    at
}

fn evidence_details(fields: &mut Map<String, Value>, evidence: &Value, edge: bool) {
    if let Some(confidence) = evidence.get("confidence").and_then(Value::as_str) {
        if edge || confidence != "confirmed" {
            fields.insert("confidence".into(), json!(confidence));
        }
    }
    if let Some(extractor) = evidence.get("extractor").and_then(Value::as_str) {
        if extractor != "tree-sitter" {
            fields.insert("extractor".into(), json!(extractor));
        }
    }
}

fn symbol(
    value: &Value,
    shared_file: Option<&str>,
    ids: &HashSet<String>,
    force_id: bool,
) -> Value {
    let selector = value["name"].as_str().expect("symbol name");
    let name = value["qualified_name"].as_str().unwrap_or(selector);
    let mut fields = Map::new();
    fields.insert(
        "symbol".into(),
        json!(format!(
            "{} {name}",
            value["kind"].as_str().expect("symbol kind")
        )),
    );
    fields.insert(
        if shared_file.is_some() { "lines" } else { "at" }.into(),
        json!(locator(&value["evidence"], shared_file)),
    );
    let id = value["id"].as_str().expect("symbol id");
    if force_id || ids.contains(id) {
        fields.insert("id".into(), json!(id));
    } else if name != selector {
        // Qualification is useful reading context, while resolve_symbol accepts
        // the indexed raw name (or exact ID) as its follow-up selector.
        fields.insert("selector".into(), json!(selector));
    }
    evidence_details(&mut fields, &value["evidence"], false);
    if let Some(membership) = value.get("rust_impl") {
        fields.insert("rust_impl".into(), membership.clone());
    }
    Value::Object(fields)
}

/// Go definitions have historically exposed the bare method as their
/// display label. Keep it stable and offer the new receiver selector next
/// to it. Ambiguous matches and references still use their exact IDs.
fn selected_symbol(value: &Value, ids: &HashSet<String>) -> Value {
    let mut projected = symbol(value, None, ids, false);
    if value["language"] == "go" && value["kind"] == "method" {
        if let Some(qualified) = value["qualified_name"].as_str() {
            projected["symbol"] = json!(format!("method {}", value["name"].as_str().unwrap()));
            if projected.get("id").is_none() {
                projected["selector"] = json!(qualified);
            }
        }
    }
    projected
}

fn symbol_ref(value: &Value) -> String {
    // RelationshipFact endpoints are stored symbols, so their exact IDs are
    // accepted unchanged by expand/impact even when the raw name is ambiguous
    // outside this response. Impact also has indexed file snapshot endpoints;
    // these are traversal anchors, not resolve_symbol inputs.
    if value["kind"] == "file" {
        return format!("file snapshot @ {}", locator(&value["evidence"], None));
    }
    value["id"].as_str().expect("symbol id").to_owned()
}

fn symbol_list(value: &mut Value, file: Option<&str>, ids: &HashSet<String>, force_ids: bool) {
    for value in value.as_array_mut().expect("symbol list") {
        *value = symbol(value, file, ids, force_ids);
    }
}

fn edge(value: &Value) -> Map<String, Value> {
    let mut fields = Map::new();
    if let Some(kind) = value.get("kind") {
        fields.insert("kind".into(), kind.clone());
    }
    fields.insert("callsite".into(), json!(locator(&value["evidence"], None)));
    evidence_details(&mut fields, &value["evidence"], true);
    if value["evidence"]["confidence"] == "heuristic" {
        fields.insert("binding".into(), json!("candidate"));
    }
    for key in [
        "call_position",
        "receiver_binding",
        "call_scope",
        "call_source",
    ] {
        if let Some(detail) = value.get(key) {
            fields.insert(key.into(), detail.clone());
        }
    }
    if let Some(resolution) = value.get("resolution") {
        fields.insert("resolution".into(), resolution.clone());
    }
    fields
}

fn relationships(value: &mut Value, counterpart: &str, show_caller: bool) {
    for value in value.as_array_mut().expect("relationship list") {
        let mut fields = edge(value);
        if show_caller {
            fields.insert("from".into(), json!(symbol_ref(&value["from"])));
        }
        fields.insert(counterpart.into(), json!(symbol_ref(&value[counterpart])));
        if let Some(owner) = value[counterpart].get("rust_impl") {
            fields.insert(format!("{counterpart}_rust_impl"), owner.clone());
        }
        let mut details = Map::new();
        evidence_details(&mut details, &value[counterpart]["evidence"], false);
        for (name, value) in details {
            fields.insert(format!("{counterpart}_{name}"), value);
        }
        *value = Value::Object(fields);
    }
}

fn neighborhood(fields: &mut Map<String, Value>, ids: &HashSet<String>) {
    if let Some(definition) = fields.get_mut("definition") {
        *definition = selected_symbol(definition, ids);
    }
    let grouped = fields.contains_key("matches")
        && fields
            .get("section")
            .is_some_and(|s| s == "checked_callees" || s == "callees");
    for (section, counterpart) in [("callers", "from"), ("callees", "to")] {
        if let Some(edges) = fields.get_mut(section) {
            relationships(edges, counterpart, grouped && section == "callees");
        }
    }
    if let Some(references) = fields.get_mut("references").and_then(Value::as_object_mut) {
        for (section, counterpart) in [("inbound", "from"), ("outbound", "to")] {
            if let Some(edges) = references.get_mut(section) {
                relationships(edges, counterpart, false);
            }
        }
        if let Some(semantic) = references
            .get_mut("semantic")
            .and_then(Value::as_object_mut)
        {
            if let Some(locations) = semantic.get_mut("locations").and_then(Value::as_array_mut) {
                for location in locations {
                    let mut fields = Map::new();
                    fields.insert("at".into(), json!(locator(&location["evidence"], None)));
                    for name in ["start_column", "end_column"] {
                        fields.insert(name.into(), location[name].clone());
                    }
                    if let Some(validation) = location.get("source_validation") {
                        fields.insert("source_validation".into(), validation.clone());
                    }
                    evidence_details(&mut fields, &location["evidence"], true);
                    *location = Value::Object(fields);
                }
            }
        }
    }
    if let Some(tests) = fields.get_mut("tests") {
        symbol_list(tests, None, ids, false);
    }
    if let Some(associations) = fields
        .get_mut("test_associations")
        .and_then(Value::as_array_mut)
    {
        for association in associations {
            if let Some(evidence) = association.get("evidence") {
                let mut row = association.as_object().expect("test association").clone();
                row.remove("evidence");
                row.insert("at".into(), json!(locator(evidence, None)));
                evidence_details(&mut row, evidence, true);
                *association = Value::Object(row);
            }
        }
    }
    let duplicate_section = fields
        .get("source")
        .zip(fields.get("markdown_section"))
        .is_some_and(|(source, section)| {
            source["status"] == "ok"
                && source["start_line"] == section["start_line"]
                && source["definition_end_line"] == section["end_line"]
                && source["text"]
                    .as_str()
                    .zip(section["content"].as_str())
                    .is_some_and(|(text, content)| text.starts_with(content))
        });
    if duplicate_section {
        fields.remove("markdown_section");
    }
    if let Some(source) = fields.get_mut("source").and_then(Value::as_object_mut) {
        source.remove("byte_length");
        if source.get("status").and_then(Value::as_str) == Some("ok") {
            // The selected symbol owns the full source span. A clipped excerpt
            // additionally needs its delivered range; a complete one does not.
            if source.get("truncated").and_then(Value::as_bool) == Some(true) {
                let start = source["start_line"].as_u64().expect("source start line");
                let end = source["end_line"].as_u64().expect("source end line");
                source.insert(
                    "returned_lines".into(),
                    json!(if start == end {
                        start.to_string()
                    } else {
                        format!("{start}-{end}")
                    }),
                );
            }
            for name in ["start_line", "end_line", "definition_end_line"] {
                source.remove(name);
            }
        }
    }
}

fn search(fields: &mut Map<String, Value>, ids: &HashSet<String>) {
    let ranks: HashMap<String, usize> = fields
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, result)| (result["id"].as_str().expect("result id").into(), i + 1))
        .collect();
    if let Some(entries) = fields
        .get_mut("context_entries")
        .and_then(Value::as_array_mut)
    {
        for entry in entries {
            let entry = entry.as_object_mut().expect("context entry");
            let anchor = entry.remove("symbol").expect("context symbol");
            entry.insert(
                "result".into(),
                json!(ranks[anchor["id"].as_str().unwrap()]),
            );
            neighborhood(entry, ids);
        }
    }
    if let Some(results) = fields.get_mut("results") {
        symbol_list(results, None, ids, false);
    }
}

/// Only for a page made entirely of file anchors on the same method.
/// The ES import selects the owner. It is not a call to that method.
/// Keep entry numbers, import lines, exact parent and resolution. Leave
/// mixed paths on the general view so each hop keeps its own witness.
fn owner_imports(fields: &Map<String, Value>, ids: &HashSet<String>) -> Option<Value> {
    let entries = fields.get("affected")?.as_array()?;
    let target = fields.get("definition")?;
    if entries.len() < 3
        || target["kind"] != "method"
        || !fields.get("tests")?.as_array()?.is_empty()
    {
        return None;
    }
    let mut rows = Vec::with_capacity(entries.len());
    for (i, entry) in entries.iter().enumerate() {
        let file = &entry["symbol"];
        let edge = &entry["witness"];
        let evidence = &edge["evidence"];
        let src = &file["evidence"];
        let path = src["file_path"].as_str()?;
        if entry["distance"] != 1
            || entry["witness_direction"] != "reverse"
            || file["kind"] != "file"
            || file["name"] != path
            || path.contains(['\n', '\r'])
            || file["id"].as_str()?.strip_prefix("file:")? != path
            || entry.as_object()?.len() != 4
            || ids.contains(file["id"].as_str()?)
            || src["extractor"] != "index-file-snapshot"
            || src["confidence"] != "confirmed"
            || src.get("start_line").is_some()
            || file.get("qualified_name").is_some()
            || edge["kind"] != "imports"
            || edge["from"] != *file
            || edge["to"] != *target
            || edge.as_object()?.len() != 5
            || evidence["confidence"] != "static"
            || evidence["extractor"] != "tree-sitter"
            || evidence["file_path"] != path
            || evidence["start_line"].as_u64()? == 0
            || !matches!(
                edge["resolution"].as_str()?,
                "es_type_namespace_imported_owner"
                    | "es_namespace_imported_owner"
                    | "es_type_imported_owner"
                    | "es_imported_owner"
            )
        {
            return None;
        }
        rows.push(json!({
            "entry": i + 1,
            "import_at": locator(evidence, None),
            "resolution": edge["resolution"]
        }));
    }
    Some(json!({
        "parent": target["id"],
        "distance": 1,
        "direction": "reverse",
        "test_associated": false,
        "witness": "Each row shows a static import of the method owner. Imports alone do not establish method calls.",
        "extractor": "index-file-snapshot",
        "file_imports": rows
    }))
}

pub(super) const SHORT_TRAVERSAL: &str = "Static hops reverse dependencies and follow membership forward. Imports continue only via imports. No inferred file members or uncertain bindings. Dispatch and extraction may miss dependents. Tests flag reachable symbols. Execution unknown.";
pub(super) const SHORT_REFERENCE: &str = "Match by Python call token or by line elsewhere. Caller names the enclosing function or method. Dispatch is unknown.";
pub(super) const SHORT_DEFINITION: &str = "One definition per semantic token. Implementation counts describe provider results. Actual dispatch may vary.";

// Count the displayed rows, never unique callers or runnable tests. Keep
// traversal limits, review truncation and provider scope independent.
fn review_page(fields: &Map<String, Value>) -> Option<String> {
    let review = fields.get("review")?;
    let sites = review["sites"].as_array()?;
    let mut parts = Vec::new();
    for level in ["static", "semantic", "conditional", "heuristic"] {
        let count = sites.iter().filter(|s| s["confidence"] == level).count();
        if count != 0 {
            parts.push(format!("{count} {level}"));
        }
    }
    if sites.is_empty() && review["truncated"] == true {
        parts.push("no sites shown".into());
    }
    if parts.is_empty() {
        return None;
    }
    let tests = sites
        .iter()
        .filter(|s| s["test_associated"] == true)
        .count();
    if tests > 0 {
        parts.push(format!("test-associated rows {tests}"));
    }
    if review["truncated"] == true {
        parts.push("review truncated".into());
    }
    if review["semantic"]["workspace"]["partial"] == true {
        parts.push("partial LSP scope".into());
    }
    if review["semantic"]["truncated"] == true {
        parts.push("provider truncated".into());
    }
    Some(format!("{} | coverage unknown", parts.join(", ")))
}

// Only move standard explanations. Leave instructions, warnings, partial
// results and unfamiliar notes in their original section and order.
fn position_notes(fields: &mut Map<String, Value>) {
    use crate::service::{DEFINITION_NOTE, REFERENCE_NOTE, TRAVERSAL_NOTE};
    if fields.get("message").and_then(Value::as_str) == Some(TRAVERSAL_NOTE) {
        if let Some(t) = fields
            .get_mut("traversal")
            .and_then(Value::as_object_mut)
            .filter(|t| !t.contains_key("message"))
        {
            t.insert("message".into(), json!(SHORT_TRAVERSAL));
            fields.remove("message");
        }
    }
    let Some(review) = fields.get_mut("review").and_then(Value::as_object_mut) else {
        return;
    };
    if review.contains_key("condition")
        || review.contains_key("details")
        || !review.get("semantic").is_some_and(|s| s["status"] == "ok")
        || !review
            .get("sites")
            .and_then(Value::as_array)
            .is_some_and(|sites| {
                !sites.is_empty() && sites.iter().all(|s| s["confidence"] == "semantic")
            })
    {
        return;
    }
    let note = match review.get("note").and_then(Value::as_str) {
        Some(REFERENCE_NOTE) => SHORT_REFERENCE,
        Some(DEFINITION_NOTE) => SHORT_DEFINITION,
        _ => return,
    };
    review.remove("note");
    review.insert("details".into(), json!({"note":note}));
}

fn impact(fields: &mut Map<String, Value>, ids: &HashSet<String>) {
    if let Some(paths) = fields.get_mut("test_paths") {
        if let Some(tests) = paths.get_mut("tests").and_then(Value::as_array_mut) {
            for test in tests {
                if let Some(steps) = test["steps"].as_array() {
                    test["steps"] = Value::String(
                        steps
                            .iter()
                            .map(Value::to_string)
                            .collect::<Vec<_>>()
                            .join(" → "),
                    );
                }
            }
        }
        if let Some(calls) = paths.get_mut("calls").and_then(Value::as_array_mut) {
            for step in calls {
                if let Some(row) = step.as_object_mut() {
                    row.remove("source_hash");
                }
            }
        }
    }
    for key in ["test_files", "routes"] {
        let Some(files) = fields.get_mut(key).and_then(Value::as_array_mut) else {
            continue;
        };
        for item in files {
            for key in ["witness", "calls"] {
                if let Some(steps) = item.get(key).and_then(Value::as_array) {
                    item[key] = json!(steps
                        .iter()
                        .map(Value::to_string)
                        .collect::<Vec<_>>()
                        .join(" → "));
                }
            }
        }
    }
    if let Some(sites) = fields
        .get_mut("direct_calls")
        .and_then(|data| data.get_mut("sites"))
        .and_then(Value::as_array_mut)
    {
        for site in sites {
            // Flat tables cannot contain nested arrays. Keep the declaration
            // list in one cell without dropping or recomputing any entries.
            if let Some(lines) = site.get("implementation_lines").and_then(Value::as_array) {
                if lines.iter().all(Value::is_u64) {
                    site["implementation_lines"] = json!(lines
                        .iter()
                        .map(Value::to_string)
                        .collect::<Vec<_>>()
                        .join(","));
                }
            }
            if let Some(caller) = site.as_object_mut().and_then(|r| r.remove("caller")) {
                site["within"] = json!(format!(
                    "{} @{}",
                    caller["name"].as_str().expect("enclosing symbol"),
                    caller["start_line"]
                ));
            }
        }
    }
    let ambiguous = fields.contains_key("conditional_calls");
    if !ambiguous
        && !fields.contains_key("affected")
        && !fields.get("section").is_some_and(|s| s == "review")
    {
        return;
    }
    if let Some(sites) = fields
        .get_mut(if ambiguous {
            "conditional_calls"
        } else {
            "review"
        })
        .and_then(|v| v.get_mut("sites"))
        .and_then(Value::as_array_mut)
    {
        // Full JSON retains each annotation chain. Keep its first occurrence
        // in the table and cross-reference that row on repeated calls.
        let mut bindings = HashMap::new();
        let mut context: Option<(String, Value, Option<Value>, usize)> = None;
        for (index, site) in sites.iter_mut().enumerate() {
            let mut row = Map::new();
            row.insert("at".into(), json!(locator(&site["evidence"], None)));
            for key in ["confidence", "extractor"] {
                row.insert(key.into(), site["evidence"][key].clone());
            }
            for key in [
                "call_position",
                "target_id",
                "receiver_binding",
                "call_scope",
                "recursive",
                "receiver_line",
                "assignment_line",
                "implementation_lookup",
                "assertion",
            ] {
                if let Some(value) = site.get(key) {
                    row.insert(key.into(), value.clone());
                }
            }
            if let Some(ctx) = site.get("test_context") {
                // Keep rows flat. A nested value here would make Markdown
                // render a separate heading for every call on a busy page.
                row.insert(
                    "test_context".into(),
                    json!(format!(
                        "{}@{} {}",
                        ctx["syntax"].as_str().unwrap(),
                        ctx["line"],
                        ctx["title"].as_str().unwrap()
                    )),
                );
            }
            if let Some(kind) = site.get("match_kind") {
                row.insert("match_kind".into(), kind.clone());
                if kind == "typescript_readonly_field"
                    || kind == "typescript_declared_field"
                    || kind == "typescript_parameter"
                    || kind == "typescript_return"
                    || kind == "javascript_prototype_this"
                    || kind == "javascript_factory_result"
                    || kind == "javascript_inherited_instance"
                    || kind == "javascript_super_review"
                {
                    if let Some(binding) = row.get("receiver_binding").and_then(Value::as_str) {
                        let first = bindings.entry(binding.to_owned()).or_insert(index);
                        if *first != index {
                            row.insert(
                                "receiver_binding".into(),
                                json!(format!("as in row {}", *first + 1)),
                            );
                        }
                    }
                }
                if kind == "called_token" || kind == "call_definition" {
                    row.insert(
                        "utf16_columns".into(),
                        json!(format!("{}..{}", site["start_column"], site["end_column"])),
                    );
                }
            }
            if let Some(caller) = site.get("caller") {
                row.insert("caller".into(), caller["name"].clone());
                row.insert("defined_at_line".into(), caller["start_line"].clone());
                row.insert("test_associated".into(), site["test_associated"].clone());
            }
            // Preserve each file:line and token column, even for repeated
            // calls on one line. Only shorten contiguous, identical callback
            // details, never the confidence, extractor or caller identity.
            match (
                site.get("test_context"),
                site["evidence"]["file_path"].as_str(),
            ) {
                (Some(ctx), Some(file))
                    if site["evidence"]["confidence"] == "static"
                        && site.get("caller").is_none()
                        && site.get("match_kind").is_none()
                        && site.get("call_position").is_some() =>
                {
                    let binding = site.get("receiver_binding");
                    if let Some((_, _, _, first)) =
                        context.as_ref().filter(|(path, test, proof, _)| {
                            path == file && test == ctx && proof.as_ref() == binding
                        })
                    {
                        let label = json!(format!("as in row {first}"));
                        row.insert("test_context".into(), label.clone());
                        if binding
                            .and_then(Value::as_str)
                            .is_some_and(|v| v.len() > 14)
                        {
                            row.insert("receiver_binding".into(), label);
                        }
                    } else {
                        context = Some((file.to_owned(), ctx.clone(), binding.cloned(), index + 1));
                    }
                }
                _ => context = None,
            }
            *site = Value::Object(row);
        }
    }
    if !fields.contains_key("affected") {
        if let Some(definition) = fields.get_mut("definition") {
            *definition = selected_symbol(definition, ids);
        }
        return;
    }
    if let Some(summary) = review_page(fields) {
        fields.insert("review_page".into(), json!(summary));
        position_notes(fields);
    }
    let test_entries = if let Some(imports) = owner_imports(fields, ids) {
        fields.insert("affected".into(), imports);
        Vec::new()
    } else {
        affected_entries(fields, ids)
    };
    fields.insert("tests".into(), json!({"affected_entries": test_entries}));
    if let Some(definition) = fields.get_mut("definition") {
        *definition = selected_symbol(definition, ids);
    }
    // The service's message already states scope, hop cost, import anchors,
    // extraction gaps, runtime uncertainty and the meaning of test association.
    fields.remove("scope");
    fields.remove("relationship_kinds");
    if let Some(traversal) = fields.get_mut("traversal").and_then(Value::as_object_mut) {
        traversal.remove("edges_examined");
        for name in [
            "depth_limit_reached",
            "node_limit_reached",
            "edge_limit_reached",
        ] {
            if traversal.get(name).and_then(Value::as_bool) == Some(false) {
                traversal.remove(name);
            }
        }
    }
}

fn affected_entries(fields: &mut Map<String, Value>, ids: &HashSet<String>) -> Vec<Value> {
    let tests: HashSet<String> = fields["tests"]
        .as_array()
        .expect("impact tests")
        .iter()
        .map(|entry| entry["symbol"]["id"].as_str().expect("test id").to_owned())
        .collect();
    let mut test_entries = Vec::new();
    for (index, entry) in fields
        .get_mut("affected")
        .unwrap()
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .enumerate()
    {
        let node = &entry["symbol"];
        let is_test = tests.contains(node["id"].as_str().unwrap());
        let mut row = symbol(node, None, ids, false).as_object().unwrap().clone();
        row.insert("entry".into(), json!(index + 1));
        row.insert("distance".into(), entry["distance"].clone());
        row.insert("test_associated".into(), json!(is_test));
        row.insert("direction".into(), entry["witness_direction"].clone());
        let parent = if entry["witness_direction"] == "forward" {
            "from"
        } else {
            "to"
        };
        row.insert(
            "parent".into(),
            json!(symbol_ref(&entry["witness"][parent])),
        );
        for endpoint in ["from", "to"] {
            if let Some(owner) = entry["witness"][endpoint].get("rust_impl") {
                row.insert(format!("{endpoint}_rust_impl"), owner.clone());
            }
        }
        let evidence = edge(&entry["witness"]);
        let mut witness = format!(
            "{} @ {}",
            evidence["kind"].as_str().unwrap(),
            evidence["callsite"].as_str().unwrap()
        );
        for name in [
            "confidence",
            "extractor",
            "resolution",
            "call_position",
            "receiver_binding",
            "call_scope",
        ] {
            if let Some(value) = evidence.get(name).and_then(Value::as_str) {
                witness.push_str(&format!("; {name}={value}"));
            }
        }
        row.insert("witness".into(), json!(witness));
        if is_test {
            test_entries.push(json!(index + 1));
        }
        *entry = Value::Object(row);
    }
    test_entries
}

fn path(fields: &mut Map<String, Value>, ids: &HashSet<String>) {
    if let Some(checked) = fields
        .get_mut("checked_path")
        .and_then(Value::as_object_mut)
    {
        path(checked, ids);
    }
    if let Some(nodes) = fields.get_mut("path") {
        symbol_list(nodes, None, ids, false);
    }
    for name in ["from", "to"] {
        if let Some(node) = fields.get_mut(name) {
            *node = symbol(node, None, ids, false);
        }
    }
    if let Some(edges) = fields
        .get_mut("relationships")
        .and_then(Value::as_array_mut)
    {
        for (i, relationship) in edges.iter_mut().enumerate() {
            let mut row = edge(relationship);
            row.insert("hop".into(), json!(format!("{} -> {}", i + 1, i + 2)));
            *relationship = Value::Object(row);
        }
    }
}

fn unresolved_references(value: &mut Value) {
    if let Some(sample) = value.get_mut("samples").and_then(Value::as_array_mut) {
        for reference in sample {
            let reference = reference.as_object_mut().expect("unresolved reference");
            let evidence = reference.remove("evidence").expect("reference evidence");
            reference.insert("at".into(), json!(locator(&evidence, None)));
            evidence_details(reference, &evidence, true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation::{markdown, Format};

    #[test]
    fn ambiguous_method_table_reads_as_a_location_and_a_qualified_target() {
        let a = "method:m.py:tick:8";
        let b = "method:m.py:tick:21";
        let entry = |id, name, line| {
            json!({"name":"tick","kind":"method","qualified_name":name,
            "id":id,"evidence":{"file_path":"m.py","start_line":line}})
        };
        let row = |id, line| {
            json!({"target_id":id,
            "match_kind":"call_definition","source_validation":"current_hash_and_utf16_range_verified",
            "evidence":{"confidence":"semantic","file_path":"run.py","start_line":line,"end_line":line,"extractor":"lsp:pyright"},
            "start_column":5,"end_column":9,"test_associated":false,"caller":{"name":"work","start_line":1}})
        };
        let page = json!({"freshness":{"status":"fresh","generation":3,"repository_root":"/repo"},
          "status":"ambiguous","symbol":"tick",
          "matches":[entry(a,"Clock.tick",8),entry(b,"Watch.tick",21)],
          "direct_calls":{"note":"Each target_id identifies a method in matches. A definition may have multiple implementations. No runtime dispatch is inferred. No selection, traversal or test inference. Missing sites do not exclude callers.",
          "semantic":{"status":"ok","provider":"pyright","workspace":{"partial":true}},"truncated":true,
          "sites":[row(b,3),row(a,4),row(b,5)]}});
        let present = |p| Format::Markdown.present_for("impact", p);
        let view = present(page.clone());
        let md = markdown(&view);
        let direct = &view["direct_calls"];
        let mut with_lines = page.clone();
        with_lines["direct_calls"]["sites"][0]["implementation_lines"] = json!([8, 21]);
        let table = present(with_lines.clone());
        assert_eq!(
            table["direct_calls"]["sites"][0]["implementation_lines"],
            "8,21"
        );
        let text = markdown(&table);
        assert!(
            text.contains("|implementation_lines|") && text.contains("8,21"),
            "{text}"
        );
        assert_eq!(
            Format::Full.present_for("impact", with_lines.clone()),
            with_lines
        );
        assert_eq!(direct["sites"][0]["target"], "Watch.tick@21", "{md}");
        assert_eq!(direct["sites"][1]["target"], "Clock.tick@8");
        assert_eq!(direct["sites"][2]["at"], "run.py:5");
        assert_eq!(direct["sites"][2]["columns"], "5..9");
        assert!(
            md.contains("lsp:pyright")
                && md.contains("semantic")
                && md.contains("current_hash_and_utf16_range_verified")
        );
        assert!(
            md.contains("work @1")
                && md.contains("truncated: true")
                && md.contains("partial: true")
        );
        for id in [a, b] {
            assert_eq!(md.matches(id).count(), 1);
        }
        assert_eq!(Format::Full.present_for("impact", page.clone()), page);
        assert_eq!(
            Format::Compact.present_for("impact", page.clone())["direct_calls"]["sites"][1]
                ["target_id"],
            a
        );
        for (ptr, value) in [
            ("/freshness/status", json!("partial")),
            ("/direct_calls/note", json!("new caveat")),
            (
                "/direct_calls/sites/1/evidence/confidence",
                json!("heuristic"),
            ),
            ("/direct_calls/sites/1/target_id", json!("unknown")),
            (
                "/direct_calls/sites/1/evidence/extractor",
                json!("lsp:other"),
            ),
            ("/direct_calls/sites/1/evidence/end_line", json!(5)),
            (
                "/direct_calls/sites/1/source_validation",
                json!("unverified"),
            ),
            ("/direct_calls/sites/1/end_column", json!(5)),
            ("/matches/1/id", json!(a)),
            ("/matches/1/qualified_name", json!("tick")),
        ] {
            let mut bad = page.clone();
            *bad.pointer_mut(ptr).unwrap() = value;
            assert_eq!(
                present(bad)["direct_calls"]["sites"][0]["target_id"],
                b,
                "{ptr}"
            );
        }
        let mut future = page;
        future["direct_calls"]["sites"][1]["evidence"]["new"] = json!("exception");
        let v = present(future);
        assert_eq!(v["direct_calls"]["sites"][0]["target_id"], b);
        assert!(markdown(&v).contains("exception"));
    }

    #[test]
    fn review_summary_counts_rows_and_only_their_own_cutoffs() {
        let mut page = json!({"review":{"sites":[], "truncated":false}, "truncated":true});
        assert!(review_page(page.as_object().unwrap()).is_none());
        page["review"]["truncated"] = json!(true);
        assert_eq!(
            review_page(page.as_object().unwrap()).unwrap(),
            "no sites shown, review truncated | coverage unknown"
        );
        page["review"] = json!({"truncated":false,"sites":[
          {"confidence":"semantic","test_associated":true},{"confidence":"semantic","test_associated":true},
          {"confidence":"conditional"},{"confidence":"heuristic"},{"confidence":"static"}],
          "semantic":{"workspace":{"partial":true},"truncated":true}});
        assert_eq!(review_page(page.as_object().unwrap()).unwrap(),
          "1 static, 2 semantic, 1 conditional, 1 heuristic, test-associated rows 2, partial LSP scope, provider truncated | coverage unknown");
    }

    #[test]
    fn only_the_standard_explanations_can_move() {
        let mut custom = json!({"message":"check both cursors","traversal":{"exhausted":true},
           "review":{"semantic":{"status":"ok"},"sites":[{"confidence":"semantic"}],
           "note":"verify the missing module"}});
        let before = custom.clone();
        position_notes(custom.as_object_mut().unwrap());
        assert_eq!(custom, before);
        custom["message"] = json!(crate::service::TRAVERSAL_NOTE);
        custom["review"]["note"] = json!(crate::service::REFERENCE_NOTE);
        position_notes(custom.as_object_mut().unwrap());
        assert!(custom["traversal"]["message"]
            .as_str()
            .unwrap()
            .contains("Imports"));
        assert!(custom["review"]["details"]["note"]
            .as_str()
            .unwrap()
            .contains("Dispatch"));
    }

    #[test]
    fn repeat_only_identical_file_call_details_within_a_page() {
        let site = |path: &str, pos: &str, title: &str| {
            json!({
                "call_position":pos, "receiver_binding":"javascript_imported_constructor",
                "evidence":{"file_path":path,"start_line":8,"end_line":8,"confidence":"static","extractor":"tree-sitter"},
                "test_context":{"syntax":"test","line":7,"title":title}
            })
        };
        let mut page = json!({"section":"review","review":{"sites":[
            site("a.js","8:1","a | b"),site("a.js","8:5","a | b"),
            site("b.js","8:1","a | b"),site("b.js","8:5","another"),
            site("b.js","8:7","another"),site("b.js","8:9","another"),
            site("b.js","8:11","another"),site("b.js","8:30","another")
        ]}});
        page["review"]["sites"][4]["receiver_binding"] = json!("other");
        page["review"]["sites"][6]["evidence"]["confidence"] = json!("conditional");
        let result = project("impact", page.clone());
        let sites = result["review"]["sites"].as_array().unwrap();
        assert_eq!(sites.len(), 8);
        assert_eq!(sites[1]["test_context"], "as in row 1");
        assert_eq!(sites[1]["receiver_binding"], "as in row 1");
        for i in [0, 2, 3, 4, 5, 6, 7] {
            assert!(sites[i]["test_context"]
                .as_str()
                .unwrap()
                .starts_with("test@7 "));
        }
        for (i, site) in sites.iter().enumerate() {
            assert_eq!(
                site["call_position"],
                page["review"]["sites"][i]["call_position"]
            );
        }
        assert!(markdown(&result).contains("|a.js:8|8:5|static|"));
        assert_eq!(Format::Full.present_for("impact", page.clone()), page);
    }
    fn symbol_fact(name: &str, file: &str, line: u32) -> Value {
        json!({
            "id": format!("function:{file}:{name}:{line}"), "name": name,
            "qualified_name": null, "kind": "function", "language": "rust",
            "evidence": {"file_path":file, "start_line":line, "end_line":line + 1,
                "source_hash":"full-fingerprint", "extractor":"tree-sitter", "confidence":"confirmed"}
        })
    }

    fn relation(from: &Value, to: &Value, line: u32) -> Value {
        json!({"kind":"calls", "from":from, "to":to,
            "evidence":{"file_path":"caller.rs", "start_line":line, "end_line":line,
                "source_hash":"callsite-fingerprint", "extractor":"tree-sitter", "confidence":"static"}})
    }

    #[test]
    fn go_definition_preserves_the_display_label_and_exposes_a_reusable_selector() {
        use crate::{
            lsp::LspMode,
            service::{CodeFacts, ImpactOptions},
        };
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("box.go"),
            "package p\ntype Box struct{}\nfunc (b *Box) Read(){}\n",
        )
        .unwrap();
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("db"), LspMode::Off).unwrap();
        for (tool, body) in [
            (
                "expand",
                facts.expand("Read", Some("box.go"), None).unwrap(),
            ),
            (
                "impact",
                facts
                    .impact(ImpactOptions {
                        symbol: "Read",
                        file_path: Some("box.go"),
                        max_depth: Some(1),
                        limit: Some(1),
                    })
                    .unwrap(),
            ),
        ] {
            assert_eq!(body["definition"]["qualified_name"], "Box.Read");
            let shown = Format::Markdown.present_for(tool, body.clone());
            let text = markdown(&shown);
            assert!(text.contains("- symbol: `method Read`\n"), "{text}");
            assert_eq!(shown["definition"]["selector"], "Box.Read");
            let selected = facts
                .expand(
                    shown["definition"]["selector"].as_str().unwrap(),
                    Some("box.go"),
                    None,
                )
                .unwrap();
            assert_eq!(selected["definition"]["id"], body["definition"]["id"]);
        }
    }

    #[test]
    fn human_scope_hides_routine_refresh_metadata_while_machine_exports_keep_hashes() {
        let canonical = json!({"freshness":{"repository_root":"D:/repo", "generation":7,
            "status":"partial", "files_indexed":2, "files_unchanged":3, "duration_ms":8,
            "files_unreadable":1, "files_parse_failed":0}, "symbols":[symbol_fact("entry", "lib.rs", 2)],
            "file_path":"lib.rs", "scope":"top_level", "truncated":false});
        let human = Format::Markdown.present_for("outline", canonical.clone());
        assert_eq!(human["freshness"], "partial");
        assert_eq!(human["repository_root"], "D:/repo");
        assert_eq!(human["generation"], 7);
        assert_eq!(human["partial_files"], json!({"files_unreadable":1}));
        assert_eq!(
            human["symbols"][0],
            json!({"symbol":"function entry", "lines":"2-3"})
        );
        let text = markdown(&human);
        assert_eq!(text.matches("lib.rs").count(), 1);
        assert!(!text.contains("fingerprint"));
        assert!(!text.contains("format:"));
        let compact = Format::Compact.present_for("outline", canonical.clone());
        assert_eq!(compact["source_hashes"]["lib.rs"], "full-fingerprint");
        assert!(compact["symbols"][0]["id"].is_string());
        assert_eq!(
            Format::Full.present_for("outline", canonical.clone()),
            canonical
        );
    }

    #[test]
    fn exact_ids_survive_ambiguity_across_files_and_same_file_overloads() {
        let mut first = symbol_fact("entry", "lib.rs", 2);
        first["qualified_name"] = json!("First::entry");
        let mut second = symbol_fact("entry", "lib.rs", 20);
        second["qualified_name"] = json!("Second::entry");
        let third = symbol_fact("entry", "other.rs", 1);
        let page = project(
            "search",
            json!({"results":[first.clone(), second.clone(), third.clone()]}),
        );
        assert_eq!(page["results"][0]["id"], first["id"]);
        assert_eq!(page["results"][1]["id"], second["id"]);
        assert_eq!(page["results"][2]["id"], third["id"]);
        assert!(page["results"][0].get("selector").is_none());
        assert!(page["results"][1].get("selector").is_none());
        assert_eq!(symbol_ref(&first), first["id"].as_str().unwrap());
        let across_files = project("search", json!({"results":[first.clone(), third.clone()]}));
        assert_eq!(across_files["results"][0]["id"], first["id"]);
        assert_eq!(across_files["results"][1]["id"], third["id"]);
        let ambiguous = project(
            "expand",
            json!({"status":"ambiguous", "matches":[first.clone()]}),
        );
        assert_eq!(ambiguous["matches"][0]["id"], first["id"]);
    }

    #[test]
    fn qualified_method_and_nested_heading_expose_a_working_raw_selector() {
        use crate::{lsp::LspMode, service::CodeFacts};

        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("widget.py"),
            "class Widget:\n    def run(self):\n        return 1\n",
        )
        .unwrap();
        std::fs::write(
            root.path().join("README.md"),
            "# Guide\n\n## Install\nDo it.\n",
        )
        .unwrap();
        let facts =
            CodeFacts::open_with_lsp(root.path(), state.path().join("facts.sqlite"), LspMode::Off)
                .unwrap();
        for (file, raw_name, qualified_name) in [
            ("widget.py", "run", "Widget.run"),
            ("README.md", "Install", "Guide > Install"),
        ] {
            let outline = facts.outline(file, Some(20)).unwrap();
            let canonical = outline["symbols"]
                .as_array()
                .unwrap()
                .iter()
                .find(|node| node["name"] == raw_name)
                .unwrap();
            assert_eq!(canonical["qualified_name"], qualified_name);
            let projected = project("outline", outline.clone());
            let displayed = projected["symbols"]
                .as_array()
                .unwrap()
                .iter()
                .find(|node| node["selector"] == raw_name)
                .unwrap();
            assert!(displayed["symbol"]
                .as_str()
                .unwrap()
                .contains(qualified_name));
            assert!(displayed.get("id").is_none());
            let selector = displayed["selector"].as_str().unwrap();
            assert_eq!(
                facts.expand(selector, Some(file), Some(20)).unwrap()["status"],
                "ok"
            );
            let qualified = facts.expand(qualified_name, Some(file), Some(20)).unwrap();
            if file == "widget.py" {
                assert_eq!(qualified["status"], "ok");
                assert_eq!(qualified["definition"]["id"], canonical["id"]);
                assert_eq!(
                    facts.expand("Other.run", Some(file), Some(20)).unwrap()["status"],
                    "not_found"
                );
            } else {
                assert_eq!(qualified["status"], "not_found");
            }
            assert_eq!(symbol_ref(canonical), canonical["id"].as_str().unwrap());
        }
    }

    #[test]
    fn search_contexts_reference_independent_results_and_keep_site_uncertainty() {
        let first = symbol_fact("first", "first.rs", 1);
        let second = symbol_fact("second", "second.rs", 10);
        let mut candidate = symbol_fact("target", "target.rs", 40);
        candidate["qualified_name"] = json!("Owner::target");
        candidate["evidence"]["confidence"] = json!("heuristic");
        let mut uncertain = relation(&first, &candidate, 3);
        uncertain["resolution"] = json!("receiver_unresolved");
        uncertain["evidence"]["extractor"] = json!("name-candidate");
        uncertain["evidence"]["confidence"] = json!("heuristic");
        let second_relation = relation(&second, &candidate, 12);
        let page = project(
            "search",
            json!({"query":"target", "results":[first.clone(), second.clone()],
            "context_entries":[
                {"symbol":first, "callees":[uncertain], "source":{"status":"unavailable", "message":"read failed"}},
                {"symbol":second, "callees":[second_relation], "source":{"status":"ok", "text":"source", "start_line":10, "end_line":10, "definition_end_line":11, "truncated":true}}
            ], "context_entries_truncated":true, "next_cursor":"page-cursor"}),
        );
        assert_eq!(page["context_entries"][0]["result"], 1);
        assert_eq!(page["context_entries"][1]["result"], 2);
        assert!(page["context_entries"][0].get("symbol").is_none());
        let edge = &page["context_entries"][0]["callees"][0];
        assert_eq!(edge["callsite"], "caller.rs:3");
        assert_eq!(edge["confidence"], "heuristic");
        assert_eq!(edge["resolution"], "receiver_unresolved");
        assert_eq!(edge["extractor"], "name-candidate");
        assert_eq!(edge["to_confidence"], "heuristic");
        assert_eq!(
            page["context_entries"][1]["callees"][0]["confidence"],
            "static"
        );
        let text = markdown(&page);
        assert_eq!(edge["to"], candidate["id"]);
        assert!(text.contains(candidate["id"].as_str().unwrap()));
        assert!(text.contains("read failed"));
        assert!(text.contains("page-cursor"));
        assert!(page["context_entries"][1]["source"]["truncated"]
            .as_bool()
            .unwrap());
        assert_eq!(page["context_entries"][1]["source"]["returned_lines"], "10");
        assert!(page["context_entries_truncated"].as_bool().unwrap());
    }

    #[test]
    fn impact_keeps_reconstructable_directions_test_references_and_file_anchors() {
        let root = symbol_fact("Container", "lib.rs", 1);
        let member = symbol_fact("member", "lib.rs", 4);
        let test = symbol_fact("test_member", "tests.rs", 3);
        let file = json!({"id":"file:import.rs", "name":"import.rs", "kind":"file", "language":"rust",
            "evidence":{"file_path":"import.rs", "extractor":"index-file-snapshot", "confidence":"confirmed"}});
        let mut later_file = file.clone();
        later_file["id"] = json!("file:later.rs");
        later_file["name"] = json!("later.rs");
        later_file["evidence"]["file_path"] = json!("later.rs");
        let mut contains = relation(&root, &member, 1);
        contains["kind"] = json!("contains");
        let test_entry = json!({"symbol":test, "distance":2, "witness_direction":"reverse", "witness":relation(&test, &member, 5)});
        let mut imports = relation(&file, &member, 9);
        imports["kind"] = json!("imports");
        let mut file_import = relation(&later_file, &file, 10);
        file_import["kind"] = json!("imports");
        let page = project(
            "impact",
            json!({"definition":root, "affected":[
            {"symbol":member, "distance":1, "witness_direction":"forward", "witness":contains},
            test_entry.clone(), {"symbol":file, "distance":2, "witness_direction":"reverse", "witness":imports},
            {"symbol":later_file, "distance":3, "witness_direction":"reverse", "witness":file_import}],
            "tests":[test_entry], "scope":{"hop_cost":1}, "relationship_kinds":["calls", "contains"],
            "traversal":{"depth_limit_reached":true}, "truncated":true, "message":"Static extraction can omit dependencies; tests are test-associated symbols."}),
        );
        assert_eq!(page["tests"], json!({"affected_entries":[2]}));
        assert_eq!(page["affected"][0]["direction"], "forward");
        assert_eq!(page["affected"][0]["parent"], root["id"]);
        assert_eq!(page["affected"][1]["direction"], "reverse");
        assert_eq!(page["affected"][1]["parent"], member["id"]);
        assert_eq!(page["affected"][2]["at"], "import.rs");
        assert_eq!(symbol_ref(&file), "file snapshot @ import.rs");
        assert_eq!(page["affected"][3]["parent"], "file snapshot @ import.rs");
        assert!(page["affected"][0]["witness"]
            .as_str()
            .unwrap()
            .contains("contains @ caller.rs:1; confidence=static"));
        assert!(page["affected"][0].as_object().unwrap().len() <= 8);
        let text = markdown(&page);
        assert!(!text.contains("witness.from"));
        assert!(!text.contains("import.rs:1"));
        assert!(text.contains("depth_limit_reached"));
        assert!(text.contains("test-associated"));
    }

    #[test]
    fn verified_markdown_source_is_shown_once_without_hiding_distinct_caps_or_failures() {
        let definition = symbol_fact("heading", "README.md", 1);
        let input = json!({"definition":definition, "source":{"status":"ok", "start_line":1,
            "end_line":3, "definition_end_line":3, "text":"# heading\nbody\n", "truncated":false},
            "markdown_section":{"start_line":1, "end_line":3, "content":"# heading\nbody\n", "truncated":false}});
        assert!(project("expand", input.clone())
            .get("markdown_section")
            .is_none());
        let mut capped = input.clone();
        capped["source"]["text"] = json!("# heading\n");
        capped["source"]["truncated"] = json!(true);
        assert!(project("expand", capped).get("markdown_section").is_some());
        let mut changed = input;
        changed["source"] = json!({"status":"changed_during_query", "message":"retry"});
        let projected = project("expand", changed);
        assert_eq!(projected["source"]["status"], "changed_during_query");
        assert!(projected.get("markdown_section").is_some());
    }

    #[test]
    fn path_order_and_per_hop_evidence_remain_separate() {
        let first = symbol_fact("first", "lib.rs", 1);
        let second = symbol_fact("second", "lib.rs", 4);
        let edge = relation(&first, &second, 2);
        let page = project(
            "path",
            json!({"path":[first, second], "relationships":[{"evidence":edge["evidence"]}], "relationship_kind":"calls"}),
        );
        assert_eq!(page["path"][0]["symbol"], "function first");
        assert_eq!(page["path"][1]["symbol"], "function second");
        assert_eq!(page["relationships"][0]["hop"], "1 -> 2");
        assert_eq!(page["relationships"][0]["callsite"], "caller.rs:2");
        assert_eq!(page["relationships"][0]["confidence"], "static");
    }
}
