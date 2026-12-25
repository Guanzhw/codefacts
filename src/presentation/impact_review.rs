//! Short view for a completed, empty static walk with exact, owned review
//! positions. Keep mixed evidence, cutoffs and provider errors in the general
//! renderer. No regrouping across intervening callers or inference from names.
use super::markdown::literal;
use serde_json::Value;
use std::fmt::Write;

fn only(value: &Value, keys: &[&str]) -> Option<()> {
    value
        .as_object()?
        .keys()
        .all(|k| keys.contains(&k.as_str()))
        .then_some(())
}

pub(super) fn render(page: &Value) -> Option<String> {
    let review = page.get("review")?;
    let sites = review["sites"].as_array()?;
    // Keep partial local syntax in the general renderer so the specific
    // partial-index warning is visible. Semantic pages already report both
    // indexing failures and the provider's separate scope below.
    let partial_semantic = page["freshness"] == "partial"
        && page["partial_files"]
            .as_object()
            .is_some_and(|p| !p.is_empty())
        && review["semantic"]["status"] == "ok";
    if (page["freshness"] != "fresh" && !partial_semantic)
        || sites.len() < 2
        || page["status"] != "ok"
        || !page["affected"].as_array()?.is_empty()
        || !page["tests"]["affected_entries"].as_array()?.is_empty()
        || page["truncated"] != false
        || page["traversal"]["exhausted"] != true
    {
        return None;
    }
    only(
        page,
        &[
            "repository_root",
            "freshness",
            "generation",
            "status",
            "affected",
            "tests",
            "bounded_by",
            "max_depth",
            "message",
            "truncated",
            "traversal",
            "definition",
            "review",
            "partial_files",
            "receiver_context",
            "review_page",
        ],
    )?;
    only(&page["tests"], &["affected_entries"])?;
    only(
        &page["traversal"],
        &["exhausted", "edge_work_limit", "message"],
    )?;
    if page["traversal"]
        .get("message")
        .is_some_and(|v| v != super::human::SHORT_TRAVERSAL)
    {
        return None;
    }
    only(
        review,
        &[
            "note",
            "truncated",
            "semantic",
            "condition",
            "details",
            "sites",
            "next_cursor",
        ],
    )?;
    if let Some(detail) = review.get("details") {
        only(detail, &["note"])?;
        if !matches!(
            detail["note"].as_str()?,
            super::human::SHORT_DEFINITION | super::human::SHORT_REFERENCE
        ) {
            return None;
        }
    }
    let def = &page["definition"];
    only(def, &["at", "symbol", "selector", "id"])?;
    let semantic = review.get("semantic");
    let mut text = format!(
        "## {} @ {}\n",
        literal(def["symbol"].as_str()?),
        literal(def["at"].as_str()?)
    );
    for key in ["selector", "id"] {
        if let Some(v) = def.get(key) {
            writeln!(text, "- {key} {}", literal(v.as_str()?)).ok()?;
        }
    }
    writeln!(
        text,
        "- {} | {} | generation {}",
        literal(page["repository_root"].as_str()?),
        literal(page["freshness"].as_str()?),
        page["generation"].as_u64()?
    )
    .ok()?;
    if let Some(summary) = page.get("review_page") {
        writeln!(text, "- {}", literal(summary.as_str()?)).ok()?;
    }
    if let Some(reasons) = page.get("partial_files") {
        text.push_str(&super::markdown::render(reasons));
    }
    writeln!(
        text,
        "- Static affected: []  tests: []  exhausted (depth {}, limit {}, edge cap {}).",
        page["max_depth"].as_u64()?,
        page["bounded_by"].as_u64()?,
        page["traversal"]["edge_work_limit"].as_u64()?
    )
    .ok()?;
    writeln!(
        text,
        "\n## Review only ({} sites, truncated: {})",
        sites.len(),
        review["truncated"].as_bool()?
    )
    .ok()?;
    text.push_str("No graph or test expansion. Dispatch and coverage unknown.\n");
    if semantic.is_none() {
        text.push_str(
            "Check imports, initialization, receiver, overrides and whether the body runs.\n",
        );
    }
    text.push_str("Line:UTF-16 column (0-based), caller@definition");
    if semantic.is_none() {
        text.push_str(", binding@line. B numbers reuse the first matching binding in this group");
    }
    text.push_str(".\n");

    if let Some(s) = semantic {
        if s["workspace"]["partial"] == true {
            writeln!(
                text,
                "Partial LSP scope ({} files omitted).",
                s["workspace"]["omitted_files"].as_u64()?
            )
            .ok()?;
        }
    }
    let mut rows = match page.get("receiver_context") {
        Some(ctx) => context_rows(ctx, &mut text)?,
        None => Vec::new(),
    };
    render_sites(sites, semantic.is_some(), &mut rows, &mut text)?;
    // Unknown, duplicate or orphan evidence must remain visible through
    // the general renderer, even when its line number matches another row.
    if !rows.is_empty() {
        return None;
    }
    if let Some(provider) = semantic {
        if review.get("condition").is_some() {
            return None;
        }
        render_provider(provider, &mut text)?;
    }
    if let Some(next) = review.get("next_cursor") {
        writeln!(text,"\nMore review sites. Pass review.next_cursor as cursor to impact with the same symbol.\nreview.next_cursor: {}",literal(next.as_str()?)).ok()?;
    }
    for value in [
        review.pointer("/details/note"),
        page.pointer("/traversal/message"),
    ]
    .into_iter()
    .flatten()
    {
        writeln!(text, "{}", value.as_str()?).ok()?;
    }
    text.push_str("\nStatic gaps possible. Use full for traversal rules and source hashes.\n");
    Some(text)
}

fn context_rows<'a>(context: &'a Value, text: &mut String) -> Option<Vec<&'a Value>> {
    only(context, &["note", "truncated", "omitted", "rows"])?;
    writeln!(
        text,
        "Receiver context (truncated: {}, omitted: {}). {}",
        context["truncated"].as_bool()?,
        context["omitted"].as_u64()?,
        context["note"].as_str()?
    )
    .ok()?;
    Some(context["rows"].as_array()?.iter().collect())
}

fn render_context(row: &Value, text: &mut String) -> Option<()> {
    only(
        row,
        &[
            "file_path",
            "position",
            "syntax",
            "origin_line",
            "origin",
            "nearby_unclassified",
        ],
    )?;
    write!(text, " | {}", literal(row["syntax"].as_str()?)).ok()?;
    if row.get("origin").is_some() || row.get("origin_line").is_some() {
        write!(
            text,
            " @{} {}",
            row["origin_line"].as_u64()?,
            literal(row["origin"].as_str()?)
        )
        .ok()?;
    }
    if let Some(other) = row.get("nearby_unclassified") {
        write!(text, " | unclassified {}", literal(other.as_str()?)).ok()?;
    }
    Some(())
}

fn render_sites(
    sites: &[Value],
    semantic: bool,
    rows: &mut Vec<&Value>,
    text: &mut String,
) -> Option<()> {
    let mut previous = None;
    let mut bindings: Vec<&str> = Vec::new();
    for site in sites {
        only(
            site,
            &[
                "at",
                "call_position",
                "caller",
                "confidence",
                "defined_at_line",
                "extractor",
                "match_kind",
                "receiver_binding",
                "receiver_line",
                "test_associated",
                "utf16_columns",
            ],
        )?;
        let (file, line) = site["at"].as_str()?.rsplit_once(':')?;
        line.parse::<u64>().ok()?;
        let kind = site["match_kind"].as_str()?;
        let test = site["test_associated"].as_bool()?;
        let level = site["confidence"].as_str()?;
        let extractor = site["extractor"].as_str()?;
        let group = (file, level, extractor, kind, test);
        if previous != Some(group) {
            writeln!(
                text,
                "\n### {} | {} {} {} | test_associated={test}",
                literal(file),
                literal(level),
                literal(extractor),
                literal(kind)
            )
            .ok()?;
            previous = Some(group);
            bindings.clear();
        }
        let position = match (semantic, level, kind) {
            (true, "semantic", "called_token")
                if ["call_position", "receiver_binding", "receiver_line"]
                    .iter()
                    .all(|k| site.get(k).is_none()) =>
            {
                let cols = site["utf16_columns"].as_str()?;
                let (start, end) = cols.split_once("..")?;
                if start.parse::<u64>().ok()? >= end.parse::<u64>().ok()? {
                    return None;
                }
                format!("{line}:{cols}")
            }
            (false, "conditional", "python_constructed" | "python_receiver")
                if site.get("utf16_columns").is_none() =>
            {
                let pos = site["call_position"].as_str()?;
                let (at, col) = pos.split_once(':')?;
                if at != line {
                    return None;
                }
                col.parse::<u64>().ok()?;
                pos.to_owned()
            }
            _ => return None,
        };
        write!(
            text,
            "- {position} {}",
            literal(&format!(
                "{}@{}",
                site["caller"].as_str()?,
                site["defined_at_line"].as_u64()?
            ))
        )
        .ok()?;
        if !semantic {
            let binding = site["receiver_binding"].as_str()?;
            let at = site["receiver_line"].as_u64()?;
            if let Some(i) = bindings.iter().position(|s| *s == binding) {
                write!(text, " B{}@{at}", i + 1).ok()?;
            } else {
                bindings.push(binding);
                write!(text, " B{}@{at} {}", bindings.len(), literal(binding)).ok()?;
            }
        }
        let key = position.split("..").next()?;
        if let Some(ix) = rows
            .iter()
            .position(|row| row["file_path"] == file && row["position"] == key)
        {
            render_context(rows.remove(ix), text)?;
        }
        text.push('\n');
    }
    Some(())
}

fn render_provider(s: &Value, text: &mut String) -> Option<()> {
    only(
        s,
        &[
            "provider",
            "status",
            "position_encoding",
            "truncated",
            "omitted_locations",
            "workspace",
        ],
    )?;
    if s["status"] != "ok" || s["position_encoding"] != "utf-16" {
        return None;
    }
    let ws = &s["workspace"];
    only(
        ws,
        &[
            "checked_files",
            "indexed_files",
            "loaded_bytes",
            "loaded_files",
            "max_bytes",
            "max_files",
            "mode",
            "omitted_files",
            "partial",
            "read_bytes",
            "readiness",
        ],
    )?;
    if ws["mode"] != "bounded_indexed_snapshot"
        || ws["readiness"] != "not_required"
        || ws["read_bytes"] != ws["loaded_bytes"]
        || ws["checked_files"] != ws["loaded_files"]
    {
        return None;
    }
    writeln!(
        text,
        "\n### semantic\n- status: ok ({}, truncated: {}, {} omitted locations)",
        literal(s["provider"].as_str()?),
        s["truncated"].as_bool()?,
        s["omitted_locations"].as_u64()?
    )
    .ok()?;
    writeln!(
        text,
        "- workspace: {}/{} files ({} omitted, partial: {}), {} bytes. Caps: {} files, {} bytes.",
        ws["loaded_files"].as_u64()?,
        ws["indexed_files"].as_u64()?,
        ws["omitted_files"].as_u64()?,
        ws["partial"].as_bool()?,
        ws["loaded_bytes"].as_u64()?,
        ws["max_files"].as_u64()?,
        ws["max_bytes"].as_u64()?
    )
    .ok()?;
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn sample() -> Value {
        let site = json!({"at":"a:b.py:12","caller":"Test.run","defined_at_line":9,
            "confidence":"semantic","extractor":"lsp:pyright","test_associated":true,
            "match_kind":"called_token","utf16_columns":"19..23"});
        let mut other = site.clone();
        other["utf16_columns"] = json!("29..33");
        json!({"status":"ok","repository_root":"/repo","generation":3,"freshness":"partial",
            "partial_files":{"files_unreadable":1},"definition":{"symbol":"method A.call","at":"a:b.py:1"},
            "max_depth":2,"bounded_by":10,"traversal":{"exhausted":true,"edge_work_limit":5000},
            "affected":[],"tests":{"affected_entries":[]},"truncated":false,
            "review":{"truncated":true,"sites":[site,other],"semantic":{
                "status":"ok","provider":"pyright","position_encoding":"utf-16","truncated":true,
                "omitted_locations":2,"workspace":{"mode":"bounded_indexed_snapshot","loaded_files":4,
                "indexed_files":12,"checked_files":4,"omitted_files":8,"loaded_bytes":300,"read_bytes":300,
                "max_bytes":1024,"max_files":4,"partial":true,"readiness":"not_required"}}}})
    }
    #[test]
    fn two_calls_on_one_line_preserve_ranges_and_scope() {
        let text = render(&sample()).unwrap();
        assert!(text.contains("files_unreadable: 1"));
        assert!(text.contains("2 omitted locations"));
        assert!(text.contains("8 files omitted"));
        assert!(text.contains("truncated: true"));
        assert_eq!(text.matches("Test.run@9").count(), 2);
        assert!(text.find("12:19..23").unwrap() < text.find("12:29..33").unwrap());
    }
    #[test]
    fn never_summarize_an_unhandled_fact_or_warning() {
        for (path, value) in [
            ("/review/sites/1/confidence", json!("heuristic")),
            ("/review/sites/0/match_kind", json!("same_line")),
            ("/review/semantic/status", json!("failed")),
            ("/review/semantic/workspace/read_bytes", json!(800)),
            ("/truncated", json!(true)),
            ("/affected", json!([{}])),
            ("/tests/affected_entries", json!([1])),
        ] {
            let mut page = sample();
            *page.pointer_mut(path).unwrap() = value;
            assert!(render(&page).is_none(), "{path}");
        }
        let mut no_details = sample();
        no_details.as_object_mut().unwrap().remove("partial_files");
        assert!(render(&no_details).is_none());

        let mut page = sample();
        page["review"]["sites"][0]["assertion"] = json!("custom");
        assert!(render(&page).is_none());
        page = sample();
        page["review"]["contract"] = json!({"note":"verify"});
        assert!(render(&page).is_none());
        assert!(super::super::Format::Markdown
            .text(&page)
            .contains("verify"));
    }
}
