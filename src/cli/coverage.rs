//! Opt-in comparison of locations in one coverage.py JSON artifact.
//! No code execution, index writes, or inference of call edges.
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs,
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
struct Report {
    meta: Meta,
    files: BTreeMap<String, FileReport>,
}
#[derive(Deserialize)]
struct Meta {
    show_contexts: bool,
    codefacts_observer: Option<u32>,
}
#[derive(Deserialize)]
struct FileReport {
    contexts: BTreeMap<String, Vec<String>>,
    executed_lines: Vec<usize>,
    missing_lines: Vec<usize>,
    #[serde(default)]
    excluded_lines: Vec<usize>,
    #[serde(default)]
    function_access: BTreeMap<String, Vec<Access>>,
}

#[derive(Deserialize, serde::Serialize)]
struct Access {
    attribute: String,
    store: String,
    path: String,
    line: usize,
    load: String,
}

fn phase(label: &str) -> Result<&str, String> {
    if label.is_empty() {
        return Ok("unlabelled");
    }
    match label.rsplit_once('|') {
        Some((_, p @ ("collect" | "setup" | "call" | "teardown"))) => Ok(p),
        _ => Err("invalid observation context".into()),
    }
}

// A read on the same function belongs to its own scope. Never use it to
// extend the coverage set or to infer that the stored value was consumed.
fn observations(
    row: &FileReport,
    line: usize,
    labels: &[String],
    sources: &SourceInfo,
    remaining: &mut usize,
) -> Result<serde_json::Value, String> {
    let mut counts = BTreeMap::new();
    let unique: BTreeSet<_> = labels.iter().collect();
    for label in &unique {
        *counts.entry(phase(label)?).or_insert(0usize) += 1;
    }
    let mut shown = Vec::new();
    let records = row
        .function_access
        .get(&line.to_string())
        .map_or(&[][..], Vec::as_slice);
    for item in records {
        phase(&item.load)?;
        if !unique.contains(&item.store) || item.attribute.is_empty() {
            return Err("invalid store context or attribute".into());
        }
        if !item.path.ends_with(".py")
            || item.line == 0
            || sources.get(&item.path).is_none_or(|(_, n)| item.line > *n)
        {
            return Err("access outside sealed source".into());
        }
        if shown.len() < 24 && *remaining > 0 {
            let cost = serde_json::to_vec(item).map_err(|e| e.to_string())?.len();
            if cost <= *remaining {
                shown.push(item);
                *remaining -= cost;
            } else {
                *remaining = 0;
            }
        }
    }
    Ok(json!({"phase_counts": counts, "function_access":shown,
        "total": records.len(), "truncated": shown.len() < records.len()}))
}

fn bytes(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() || meta.len() > limit {
        return Err(format!(
            "expected a bounded regular file: {}",
            path.display()
        ));
    }
    let mut v = Vec::new();
    fs::File::open(path)
        .and_then(|f| f.take(limit + 1).read_to_end(&mut v))
        .map_err(|e| e.to_string())?;
    if v.len() as u64 > limit {
        return Err("file grew beyond limit".into());
    }
    Ok(v)
}

fn visit(
    root: &Path,
    dir: &Path,
    found: &mut BTreeMap<String, PathBuf>,
    depth: usize,
) -> Result<(), String> {
    if depth > 64 {
        return Err("source tree too deep".into());
    }
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let e = entry.map_err(|e| e.to_string())?;
        let path = e.path();
        let kind = e.file_type().map_err(|e| e.to_string())?;
        let name = e
            .file_name()
            .into_string()
            .map_err(|_| "non-UTF-8 source path")?;
        if name.contains('\\') || name.contains(':') {
            return Err("ambiguous source path".into());
        }
        if matches!(
            name.as_str(),
            ".git" | ".venv" | "__pycache__" | ".tox" | ".nox" | ".codefacts" | "node_modules"
        ) && kind.is_dir()
        {
            continue;
        }
        if kind.is_symlink() {
            return Err(format!("symbolic link in source tree: {}", path.display()));
        }
        if kind.is_dir() {
            visit(root, &path, found, depth + 1)?;
        } else if name.ends_with(".py")
            || name.ends_with(".pyi")
            || matches!(
                name.as_str(),
                ".coveragerc" | "pytest.ini" | "setup.cfg" | "tox.ini" | "pyproject.toml"
            )
        {
            if found.len() >= 100_000 {
                return Err("source file limit exceeded".into());
            }
            let key = path
                .strip_prefix(root)
                .map_err(|_| "invalid source path")?
                .to_str()
                .ok_or("non-UTF-8 path")?
                .replace('\\', "/");
            found.insert(key, path);
        }
    }
    Ok(())
}

type SourceInfo = BTreeMap<String, (String, usize)>;

fn snapshot(
    root: &Path,
    report: &[u8],
    requested: &[(&str, usize)],
    include_read_sites: bool,
) -> Result<(String, SourceInfo), String> {
    let mut files = BTreeMap::new();
    visit(root, root, &mut files, 0)?;
    let mut hash = Sha256::new();
    hash.update(b"codefacts-contexts-v1\0");
    hash.update(Sha256::digest(report));
    let mut selected = BTreeMap::new();
    let mut total = 0usize;
    for (path, p) in files {
        let raw = bytes(&p, 16 * 1024 * 1024)?;
        total += raw.len();
        if total > 512 * 1024 * 1024 {
            return Err("source byte limit exceeded".into());
        }
        let digest = Sha256::digest(&raw);
        hash.update(path.as_bytes());
        hash.update([0]);
        hash.update(digest);
        if include_read_sites || requested.iter().any(|(f, _)| *f == path) {
            let n = raw.split_inclusive(|&b| b == b'\n').count();
            selected.insert(path, (format!("{digest:x}"), n));
        }
    }
    Ok((format!("{:x}", hash.finalize()), selected))
}

pub(super) fn run(args: impl Iterator<Item = OsString>) -> Result<(), String> {
    let mut opts = BTreeMap::new();
    let mut seal = false;
    let mut lines = Vec::new();
    let mut args = args;
    while let Some(arg) = args.next() {
        let s = arg.into_string().map_err(|_| "non-UTF-8 argument")?;
        match s.as_str() {
            "--seal" if !seal => seal = true,
            "--root" | "--report" | "--expect" | "--limit" | "--offset" | "--filter" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("{s} needs a value"))?
                    .into_string()
                    .map_err(|_| "non-UTF-8 value")?;
                if value.is_empty() || opts.insert(s, value).is_some() {
                    return Err("empty or duplicate coverage option".into());
                }
            }
            arg if arg.starts_with('-') => return Err(format!("invalid coverage option {arg}")),
            _ => lines.push(s),
        }
    }
    let root = fs::canonicalize(opts.get("--root").ok_or("coverage requires --root")?)
        .map_err(|e| e.to_string())?;
    let report = bytes(
        Path::new(opts.get("--report").ok_or("coverage requires --report")?),
        192 * 1024 * 1024,
    )?;
    if seal && (!lines.is_empty() || opts.len() != 2) {
        return Err("--seal only accepts --root and --report".into());
    }
    if !seal && (!(1..=8).contains(&lines.len()) || !opts.contains_key("--expect")) {
        return Err("supply a trusted --expect seal and 1 to 8 file.py:line locations".into());
    }
    let limit = opts
        .get("--limit")
        .map_or(Ok(8), |s| s.parse::<usize>())
        .ok()
        .filter(|n| (1..=50).contains(n))
        .ok_or("--limit must be 1 to 50")?;
    let offset = opts
        .get("--offset")
        .map_or(Ok(0), |v| v.parse::<usize>())
        .map_err(|_| "invalid --offset")?;
    let filter = opts.get("--filter").map_or("", String::as_str);
    if filter.len() > 512 {
        return Err("filter too long".into());
    }
    let locations = lines
        .iter()
        .map(|s| {
            let (file, line) = s.rsplit_once(':').ok_or("expected file.py:line")?;
            if !file.ends_with(".py") {
                return Err("expected a Python source file");
            }
            let n = line
                .parse::<usize>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or("line numbers start at 1")?;
            Ok((file, n))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let parsed: Report =
        serde_json::from_slice(&report).map_err(|e| format!("invalid coverage.py JSON: {e}"))?;
    let observed = match parsed.meta.codefacts_observer {
        Some(1) => true,
        None => false,
        _ => return Err("unsupported observer version".into()),
    };
    let (bound, sources) = snapshot(&root, &report, &locations, observed)?;
    if !seal && opts.get("--expect") != Some(&bound) {
        return Err("coverage seal mismatch: report or source snapshot changed".into());
    }
    if !parsed.meta.show_contexts || parsed.files.is_empty() {
        return Err("coverage.py JSON with --show-contexts required".into());
    }
    if seal {
        eprintln!("Use only in the clean job that captured the report. This digest cannot establish prior provenance.");
        println!("{bound}");
        return Ok(());
    }
    // A multi-point review can be about independent changes. Save references
    // for a bounded fallback, without changing the intersection or its pages.
    let independent = locations.len() > 1
        && !["--filter", "--limit", "--offset"]
            .iter()
            .any(|k| opts.contains_key(*k));
    let mut by_line = Vec::new();
    let mut result = Vec::new();
    let mut overlap: Option<BTreeSet<&str>> = None;
    let mut observation_bytes = 6000;
    for (file, n) in locations {
        let (sha, length) = sources
            .get(file)
            .ok_or_else(|| format!("no source in sealed scope: {file}"))?;
        if n > *length {
            return Err(format!("source line out of range: {file}:{n}"));
        }
        let v = parsed
            .files
            .get(file)
            .ok_or_else(|| format!("source absent from report: {file}"))?;
        let line = v.contexts.get(&n.to_string());
        // Coverage.py can record a line event on a continuation or excluded
        // line that is not counted as an executable statement.
        let statement_hit = v.executed_lines.contains(&n);
        let executed = statement_hit || line.is_some_and(|l| !l.is_empty());
        let missed = v.missing_lines.contains(&n);
        if executed && missed {
            return Err("inconsistent line evidence".into());
        }
        if !executed && !missed {
            return Err(format!("line not measured as executable: {file}:{n}"));
        }
        let classification = if v.excluded_lines.contains(&n) {
            "excluded"
        } else if statement_hit {
            "executed"
        } else if missed {
            "missing"
        } else {
            "line_event_only"
        };
        let mut hits = BTreeSet::new();
        let labels = line.map_or(&[][..], Vec::as_slice);
        for label in labels {
            if !label.is_empty() {
                hits.insert(label.as_str());
            }
        }
        result.push(json!({"path":file,"line":n,"statement":classification,"source_sha256":sha,"executed":executed,
            "unlabelled":executed && (labels.is_empty() || labels.iter().any(String::is_empty)),"distinct_contexts":hits.len()}));
        if observed {
            let detail = observations(v, n, labels, &sources, &mut observation_bytes)?;
            result.last_mut().expect("just pushed")["observations"] = detail;
        }
        if independent {
            by_line.push(labels);
        }
        if let Some(prev) = overlap.as_mut() {
            prev.retain(|name| hits.contains(name));
        } else {
            overlap = Some(hits);
        }
    }
    let all = overlap.unwrap_or_default();
    let mut shown = Vec::new();
    let mut count = 0;
    let mut remaining = 12_000;
    for label in all.iter().filter(|s| s.contains(filter)) {
        count += 1;
        if count <= offset || shown.len() >= limit || remaining == 0 {
            continue;
        }
        let cost = serde_json::to_string(label)
            .map_err(|e| e.to_string())?
            .len();
        if cost <= remaining {
            remaining -= cost;
            shown.push(label);
        } else {
            remaining = 0;
        }
    }
    let end = offset.saturating_add(shown.len());
    if end < count && shown.is_empty() {
        return Err("context label exceeds output budget".into());
    }
    let mut output = json!({"seal":bound,"report_sha256":format!("{:x}",Sha256::digest(&report)),
        "locations":result,"common":all.len(),"filter":filter,"matched":count,"shown":shown,
        "offset":offset,"next_offset":(end<count).then_some(end),"truncated":end<count,
        "note":"Recorded nonempty contexts on every requested line. A label may span runs. No assertion, call order or failure is implied. Empty results do not establish absence of impact."});
    if observed {
        output["observation_note"] = json!("Counts by pytest phase, before filtering. A collector is not a test. Access pairs are attempted store then load on one live function, not value flow or assertions. Limited to supported direct variables. Inspect raw report if truncated.");
    }
    if independent && all.is_empty() {
        // Never show part of a list as though it represented all the contexts.
        let mut lists = Vec::new();
        let mut remaining = 6_000;
        for labels in &by_line {
            let names = labels
                .iter()
                .filter(|s| !s.is_empty())
                .collect::<BTreeSet<_>>();
            if names.len() > 24 {
                break;
            }
            let cost = serde_json::to_vec(&names).map_err(|e| e.to_string())?.len();
            if cost > remaining {
                break;
            }
            remaining -= cost;
            lists.push(names);
        }
        if lists.len() == by_line.len() {
            for (index, names) in lists.into_iter().enumerate() {
                output["locations"][index]["contexts"] = json!(names);
            }
            output["per_line"] = json!("complete");
        } else {
            output["per_line"] = json!("omitted: query each location separately");
        }
    }
    println!("{output}");
    Ok(())
}
