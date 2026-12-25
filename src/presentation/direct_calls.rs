//! Human-only projection. Keep every selection ID in matches. Do not pick a
//! declaration or combine any lines, even for adjacent test cases.
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

pub(super) fn project(fields: &mut Map<String, Value>) -> Option<bool> {
    let calls = fields.get("direct_calls")?;
    let sites = calls["sites"].as_array()?;
    if fields.get("status")? != "ambiguous"
        || fields.get("freshness")? != "fresh"
        || sites.len() < 2
        || calls["semantic"]["status"] != "ok"
        || calls["note"] != crate::service::METHOD_CALLS_NOTE
        || calls.get("shared").is_some()
    {
        return None;
    }
    let mut ids = HashSet::new();
    let mut targets = HashMap::new();
    let mut keys = HashSet::new();
    let matches = fields.get("matches")?.as_array()?;
    let file = matches.first()?["evidence"]["file_path"].as_str()?;
    let numbered = fields.contains_key("receiver_context");
    for (i, m) in matches.iter().enumerate() {
        let id = m["id"].as_str()?;
        if (!numbered && m["evidence"]["file_path"] != file) || !ids.insert(id) {
            return None;
        }
        if m["kind"] != "method" {
            continue;
        }
        let label = if numbered {
            format!("M{}", i + 1)
        } else {
            let name = m["qualified_name"].as_str()?;
            let (owner, method) = name.rsplit_once('.')?;
            if owner.is_empty() || method != m["name"] || name.contains(['@', '\n', '\r']) {
                return None;
            }
            let at = m["evidence"]["start_line"].as_u64()?;
            format!("{name}@{at}")
        };
        if !keys.insert(label.clone()) {
            return None;
        }
        targets.insert(id, label);
    }
    let extractor = format!("lsp:{}", calls["semantic"]["provider"].as_str()?);
    let mixed = numbered
        && sites
            .iter()
            .any(|r| r["evidence"]["confidence"] == "static");
    if mixed
        && !sites
            .iter()
            .any(|r| r["evidence"]["confidence"] == "semantic")
    {
        return None;
    }
    let mut rows = Vec::with_capacity(sites.len());
    for site in sites {
        let mut row = site.as_object()?.clone();
        if row.keys().any(|k| {
            !matches!(
                k.as_str(),
                "target_id"
                    | "evidence"
                    | "call_position"
                    | "receiver_binding"
                    | "call_scope"
                    | "start_column"
                    | "end_column"
                    | "match_kind"
                    | "source_validation"
                    | "test_associated"
                    | "implementation_lookup"
                    | "implementation_lines"
                    | "test_context"
                    | "caller"
            )
        }) {
            return None;
        }
        let ev = row.remove("evidence")?;
        let line = ev["start_line"].as_u64()?;
        if ev.as_object()?.len() != 5 || ev["end_line"] != line || line == 0 {
            return None;
        }
        let id = row.remove("target_id")?;
        row.insert("target".into(), json!(targets.get(id.as_str()?)?));
        row.insert(
            "at".into(),
            json!(format!("{}:{line}", ev["file_path"].as_str()?)),
        );
        let columns = match ev["confidence"].as_str()? {
            "static" if mixed && ev["extractor"] == "tree-sitter" => {
                if [
                    "start_column",
                    "end_column",
                    "match_kind",
                    "source_validation",
                    "implementation_lookup",
                    "implementation_lines",
                ]
                .iter()
                .any(|k| row.contains_key(*k))
                {
                    return None;
                }
                let pos = row.remove("call_position")?;
                let (at, col) = pos.as_str()?.split_once(':')?;
                if at.parse::<u64>().ok()? != line {
                    return None;
                }
                col.parse::<u64>().ok()?.to_string()
            }
            "semantic" if ev["extractor"] == extractor => {
                let start = row.remove("start_column")?.as_u64()?;
                let end = row.remove("end_column")?.as_u64()?;
                if end <= start
                    || row.remove("match_kind")? != "call_definition"
                    || row.remove("source_validation")? != "current_hash_and_utf16_range_verified"
                    || ["call_position", "receiver_binding", "call_scope"]
                        .iter()
                        .any(|k| row.contains_key(*k))
                {
                    return None;
                }
                format!("{start}..{end}")
            }
            _ => return None,
        };
        row.insert("columns".into(), json!(columns));
        if mixed {
            row.insert("confidence".into(), ev["confidence"].clone());
        }
        rows.push(Value::Object(row));
    }
    let calls = fields.get_mut("direct_calls")?;
    calls["sites"] = Value::Array(rows);
    let proof = if mixed {
        "Static rows use tree-sitter. Semantic rows"
    } else {
        "All rows semantic"
    };
    calls["shared"]=json!(format!("{proof} ({extractor}), call_definition, current_hash_and_utf16_range_verified. Zero-based UTF-16 columns, end exclusive."));
    let key = if numbered {
        "M numbers are local to this page. Copy the id from matches to select a method."
    } else {
        "Find target_id in matches by method@line."
    };
    calls["note"]=json!(format!("{key} Implementations may vary. No runtime dispatch, selection, traversal or test inference. Missing sites do not exclude callers."));
    Some(numbered)
}

// Place a receiver next to the exact call it describes, never match by
// source line alone. Do this after projecting the summary and only for a
// checked tokens. Unhandled context stays intact.
pub(super) fn attach_receivers(fields: &mut Map<String, Value>) -> Option<()> {
    let context = fields.get("receiver_context")?;
    let rows = context.get("rows")?.as_array()?;
    if rows.is_empty() {
        return None;
    }
    let mut snippets = HashMap::new();
    for r in rows {
        if r.as_object()?.keys().any(|k| {
            !matches!(
                k.as_str(),
                "file_path" | "position" | "syntax" | "target_id" | "confidence"
            )
        }) {
            return None;
        }
        let at = format!("{}:{}", r["file_path"].as_str()?, r["position"].as_str()?);
        let target = match r.get("target_id") {
            Some(id) => Some(id.as_str()?),
            None => None,
        };
        let confidence = match r.get("confidence") {
            Some(v) => v.as_str()?,
            None if target.is_none() => "semantic",
            _ => return None,
        };
        if snippets
            .insert((at, target, confidence), r["syntax"].as_str()?)
            .is_some()
        {
            return None;
        }
    }
    let group = fields.get("status")? == "ambiguous";
    if !group && fields.get("status")? != "ok" {
        return None;
    }
    let key = if group { "direct_calls" } else { "review" };
    let calls = fields.get(key)?;
    if calls["semantic"]["status"] != "ok"
        || (!group && calls["semantic"]["provider"] != "typescript-language-server")
    {
        return None;
    }
    let sites = calls["sites"].as_array()?;
    if sites.len() < 2 {
        return None;
    }
    let mut labels = HashMap::new();
    if group {
        for item in fields.get("matches")?.as_array()? {
            if labels
                .insert(item.get("target")?.as_str()?, item["id"].as_str()?)
                .is_some()
            {
                return None;
            }
        }
    } else if calls.get("shared").is_some() {
        return None;
    }
    let mut seen = HashSet::new();
    let mut merged = Vec::with_capacity(sites.len());
    for s in sites {
        let mut row = s.as_object()?.clone();
        if row.contains_key("receiver") {
            return None;
        }
        let (columns, target) = if group {
            (
                row.remove("columns")?,
                Some(*labels.get(s["target"].as_str()?)?),
            )
        } else {
            if row.remove("confidence")? != "semantic"
                || row.remove("match_kind")? != "call_definition"
                || row.remove("extractor")? != "lsp:typescript-language-server"
            {
                return None;
            }
            (row.remove("utf16_columns")?, None)
        };
        let location = row.remove("at")?;
        let at = location.as_str()?;
        let start = columns.as_str()?.split("..").next()?;
        let confidence = s
            .get("confidence")
            .map_or(Some("semantic"), Value::as_str)?;
        let pos = format!("{at}:{start}");
        if !seen.insert(pos.clone()) {
            return None;
        }
        if let Some(value) = snippets.remove(&(pos, target, confidence)) {
            row.insert("receiver".into(), json!(value));
        }
        row.insert("at".into(), json!(format!("{at}:{}", columns.as_str()?)));
        merged.push(Value::Object(row));
    }
    if !snippets.is_empty() {
        return None;
    }
    let calls = fields.get_mut(key)?;
    calls["sites"] = Value::Array(merged);
    if !group {
        calls["shared"]=json!("All rows semantic (lsp:typescript-language-server), call_definition. File:line:UTF-16 columns (0-based, end exclusive).");
    }
    fields
        .get_mut("receiver_context")?
        .as_object_mut()?
        .remove("rows");
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation::{markdown, Format};
    fn batch() -> Value {
        let site = |id: &str, col: u64| json!({"target_id":id, "start_column":col, "end_column":col+4, "evidence":{"file_path":"caller.ts","start_line":2,"end_line":2,"confidence":"semantic","extractor":"lsp:typescript-language-server"},"match_kind":"call_definition","source_validation":"current_hash_and_utf16_range_verified","implementation_lookup":"unknown"});
        let ctx = |id: &str, pos: &str, syntax: &str, level: &str| json!({"target_id":id,"file_path":"caller.ts","position":pos,"syntax":syntax,"confidence":level});
        let method = |id: &str| json!({"id":id,"kind":"method","name":"send","qualified_name":"A.send","evidence":{"file_path":format!("{id}.ts"),"start_line":1,"end_line":1,"confidence":"static","extractor":"tree-sitter"}});
        json!({"freshness":{"status":"fresh","repository_root":"/root","generation":1},
            "status":"ambiguous","matches":[method("first"),method("second")],
            "direct_calls":{"semantic":{"status":"ok","provider":"typescript-language-server"},
                "note":crate::service::METHOD_CALLS_NOTE, "truncated":true,"next_cursor":"keep-this",
                "sites":[{"target_id":"second","evidence":{"file_path":"caller.ts","start_line":2,"end_line":2,"confidence":"static","extractor":"tree-sitter"},"receiver_binding":"typescript_this","call_position":"2:5"},site("first",16)]},
            "receiver_context":{"truncated":false,"omitted":0,"rows":[ctx("first","2:16","x.send","semantic"),ctx("second","2:5","this.send","static")]}})
    }
    #[test]
    fn cite_distinct_targets_on_a_mixed_line() {
        let full = batch();
        let v = Format::Markdown.present_for("impact", full.clone());
        let text = markdown(&v);
        for (k, loc, target, syntax, level) in [
            (0, "caller.ts:2:5", "M2", "this.send", "static"),
            (1, "caller.ts:2:16..20", "M1", "x.send", "semantic"),
        ] {
            let row = &v["direct_calls"]["sites"][k];
            assert_eq!(row["target"], target, "{text}");
            assert_eq!(row["receiver"], syntax);
            assert_eq!(row["confidence"], level);
            assert_eq!(row["at"], loc);
        }
        for key in [
            "first",
            "second",
            "keep-this",
            "typescript_this",
            "implementation_lookup",
            "unknown",
            "truncated: true",
            "call_definition",
            "tree-sitter",
        ] {
            assert!(text.contains(key), "{text}");
        }
        assert_eq!(Format::Full.present_for("impact", full.clone()), full);
    }

    #[test]
    fn never_relabel_unmatched_evidence_as_a_checked_receiver() {
        for (pointer, changed) in [
            ("/receiver_context/rows/0/target_id", json!("second")),
            ("/receiver_context/rows/0/position", json!("2:5")),
            ("/receiver_context/rows/0/confidence", json!("static")),
            ("/direct_calls/sites/1/source_validation", json!("unclear")),
            ("/matches/1/id", json!("first")),
            ("/direct_calls/sites/0/call_position", json!("3:5")),
            ("/freshness/status", json!("partial")),
        ] {
            let mut raw = batch();
            *raw.pointer_mut(pointer).unwrap() = changed;
            let v = Format::Markdown.present_for("impact", raw);
            assert_eq!(
                v["receiver_context"]["rows"][0]["syntax"], "x.send",
                "{pointer} {v}"
            );
            assert!(v["direct_calls"]["sites"][1].get("receiver").is_none());
        }
        let mut raw = batch();
        raw["direct_calls"]["sites"][0]["extra"] = json!("preserve this warning");
        let v = Format::Markdown.present_for("impact", raw);
        assert!(markdown(&v).contains("preserve this warning"));
        assert_eq!(v["direct_calls"]["sites"][0]["target_id"], "second");
    }
}
