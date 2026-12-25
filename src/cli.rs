//! Direct native navigation commands using the same execution contract as MCP.

mod coverage;

use crate::lsp::LspMode;
use crate::mcp::{self, ToolProfile};
use crate::service::CodeFactsRegistry;
use serde_json::{json, Map, Value};
use std::ffi::OsString;
use std::path::PathBuf;

const USAGE: &str = "Usage:
  codefacts --licenses
  codefacts mcp [--tools <default|all|explore>] [--root <repository>]
    [--state <sqlite-path>] [--lsp <auto|off>]
  codefacts coverage --root <repo> --report <coverage.json> --seal
  codefacts coverage --root <repo> --report <coverage.json> --expect <seal>
    <file.py:line> ... [--limit <1..50>] [--offset <n>] [--filter <substring>]
    List recorded contexts common to these lines. Requires an explicit CI artifact.
  codefacts map [options]
  codefacts search <identifier-or-terms> [options]
  codefacts outline <file> [options]
  codefacts node <symbol-or-id> [--file <file> [--line <line>]] [options]
  codefacts callers <symbol-or-id> [--file <file> [--line <line>]] [options]
  codefacts callees <symbol-or-id> [--file <file> [--line <line>]] [--check-calls] [options]
    --check-calls returns static Go, Rust, Python and JS/TS calls, plus exact local server matches for Python and JS/TS. No cursor.
  codefacts expand <symbol-or-id> [--file <file> [--line <line>]] [options]
  codefacts path <from-symbol> <to-symbol> [--from-file <file>] [--to-file <file>] [options]
    Trace a static call path. Python and JS/TS can also check calls with an installed server.
  codefacts tests <word> [word ...] [--list] [--path-prefix <path>] [--max-bytes <2000..32000>]
    Read test scopes containing every word, including comments and embedded examples.
  codefacts sites <name> [name ...] [--path-prefix <path>] [--max-bytes <2000..32000>]
    Show indexed call candidates by bare name, source and owner. Verify receiver identity.
  codefacts state <file.py> [field ...] [--max-bytes <2000..32000>]
  codefacts defs <name> [name ...] [--path-prefix <path>] [--max-bytes <2000..32000>]
    Read definitions by bare name or exact dotted label such as Client.send.
  codefacts explore [code-terms] [--path-prefix <path>] [--max-bytes <2000..32000>]
  codefacts explore --route 'VERB /path' [--path-prefix <path>] [--max-bytes <2000..32000>]
    Python decorator locations with their local prefixes and possible test requests.
  codefacts explore --name <bare-name> [--path-prefix <path>] [--max-bytes <2000..32000>]
    Show definitions and same-name call candidates together. Check receivers.
  codefacts changes --head [--check-calls] [--path-prefix <path>] [--root <repo>] [--max-bytes <2000..32000>]
    Compare current indexed source to local Git HEAD. Includes untracked files. Skips deleted bodies.
  git diff --full-index --no-renames -U0 HEAD -- | codefacts changes [--check-calls] [--root <repo>] [--max-bytes <2000..32000>]
    Read a UTF-8 Git patch from stdin. Show current function ranges and direct static calls.
    --check-calls asks installed Python and JS/TS servers about sampled calls in trusted projects.
  codefacts explore --file <file> [--start-line <line>] [--end-line <line>]
  codefacts explore --reads '<JSON array of file_path/start_line/end_line ranges>'
  codefacts impact --head [--path-prefix <path>] [--max-depth <1..10>] [--limit <1..250>]
  codefacts impact --files <file> [file ...] [--max-depth <1..10>] [--limit <1..250>]
    Trace test paths for up to 32 changed Go, Python or JS/TS files. --head compares current indexed files to local Git HEAD.
  codefacts impact --file <Go, Python or JS/TS file> [--max-depth <1..10>] [--limit <1..250>] [--cursor <test-file-cursor>]
    For file targets optionally use --list for names. To see the paths, omit --list and pass --cursor <evidence_cursor>.
  codefacts impact <symbol-or-id> [--cursor <review-cursor>] [--file <file> [--line <line>]] [--detail <facts|context|test_paths>] [--max-depth <1..10>] [--limit <1..50>]

Query options: --root <repository> (default current directory),
  --state <sqlite-path>, --lsp <auto|off>,
  --format <markdown|compact|full> (default markdown; explore is text-only),
  --limit <1..50> (up to 250 for file-only impact), --cursor <cursor>.
Search: --kind <kind>, --scope <top_level|all>, --detail <facts|context>,
  --context-limit <1..3>, --path-prefix <path>.
Outline: --kind <kind>, --scope <top_level|all>.
MCP defaults to explore, expand and impact. --tools all enables all seven workflows;
--tools explore exposes only explore. Direct queries retain every workflow.
Index state defaults to <repository_root>/.codefacts/index.sqlite.
CODEFACTS_STATE_DIR overrides the default parent directory; --state selects a database.";

pub fn run(arguments: impl IntoIterator<Item = OsString>) -> Result<(), String> {
    let mut args = arguments.into_iter();
    let command = args.next().unwrap_or_else(|| "--help".into());
    let command = command.to_str().ok_or("command must be valid UTF-8")?;
    if matches!(command, "--help" | "-h") {
        println!("{USAGE}");
        return Ok(());
    }
    if matches!(command, "--version" | "-V") {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if command == "--licenses" {
        print!(
            "{}\n{}",
            include_str!("../LICENSE"),
            include_str!("../THIRD-PARTY-NOTICES.txt")
        );
        return Ok(());
    }
    if command == "coverage" {
        return coverage::run(args);
    }
    let tool = match command {
        "mcp" | "map" | "search" | "outline" | "expand" | "path" | "explore" | "impact" => command,
        "sites" | "tests" | "defs" | "state" | "changes" => "explore",
        "node" | "callers" | "callees" => "expand",
        _ => return Err(format!("unknown command '{command}'\n{USAGE}")),
    };
    let mut root = None;
    let mut state = None;
    let mut lsp = LspMode::Auto;
    let mut tools = ToolProfile::default();
    let mut fields = Map::new();
    let mut positionals = Vec::new();
    while let Some(argument) = args.next() {
        let argument = argument
            .to_str()
            .ok_or("query arguments must be valid UTF-8")?;
        if matches!(argument, "--help" | "-h") {
            println!("{USAGE}");
            return Ok(());
        }
        if command == "callees" && argument == "--check-calls" {
            if fields
                .insert("section".into(), json!("checked_callees"))
                .is_some()
            {
                return Err("duplicate --check-calls".into());
            }
            continue;
        }
        if command == "changes" && argument == "--check-calls" {
            if fields
                .insert("check_calls".into(), Value::Bool(true))
                .is_some()
            {
                return Err("duplicate --check-calls".into());
            }
            continue;
        }
        if command == "impact" && argument == "--files" {
            if fields.insert("file_paths".into(), json!([])).is_some() {
                return Err("duplicate --files".into());
            }
            continue;
        }
        if matches!(command, "changes" | "impact") && argument == "--head" {
            if fields.insert("changes".into(), json!("HEAD")).is_some() {
                return Err("duplicate --head".into());
            }
            continue;
        }
        if matches!(command, "tests" | "impact") && argument == "--list" {
            if fields
                .insert("test_listing".into(), Value::Bool(true))
                .is_some()
            {
                return Err("duplicate --list".into());
            }
            continue;
        }
        if !argument.starts_with('-') {
            positionals.push(argument.to_string());
            continue;
        }
        let value = args.next().ok_or_else(|| {
            if argument == "--tools" {
                "--tools requires default, all or explore".into()
            } else {
                format!("{argument} requires a value")
            }
        })?;
        match argument {
            "--root" => root = Some(PathBuf::from(value)),
            "--state" => state = Some(PathBuf::from(value)),
            "--lsp" => {
                lsp = LspMode::parse(&value.to_string_lossy())
                    .ok_or("--lsp must be 'auto' or 'off'")?;
            }
            "--tools" if tool == "mcp" => {
                tools = ToolProfile::parse(&value.to_string_lossy())
                    .ok_or("--tools must be 'default', 'all' or 'explore'")?;
            }
            flag if tool != "mcp" => {
                let key = match flag {
                    "--file" => "file_path".into(),
                    "--from-file" => "from_file_path".into(),
                    "--to-file" => "to_file_path".into(),
                    _ => flag.trim_start_matches("--").replace('-', "_"),
                };
                if !allowed_options(tool).contains(&key.as_str())
                    || (command == "state" && key != "max_bytes")
                    || (command == "changes"
                        && !matches!(key.as_str(), "max_bytes" | "path_prefix"))
                    || (matches!(command, "sites" | "tests" | "defs")
                        && !matches!(key.as_str(), "path_prefix" | "max_bytes"))
                {
                    return Err(format!("{flag} is not supported by {command}"));
                }
                let value = value.to_str().ok_or("query option must be valid UTF-8")?;
                let value = match key.as_str() {
                    "limit" | "max_depth" | "max_bytes" | "line" | "start_line" | "end_line"
                    | "context_limit" | "offset" => Value::from(
                        value
                            .parse::<u64>()
                            .map_err(|_| format!("{flag} requires a non-negative integer"))?,
                    ),
                    "reads" => serde_json::from_str(value)
                        .map_err(|error| format!("invalid --reads JSON: {error}"))?,
                    _ => Value::from(value),
                };
                if fields.insert(key, value).is_some() {
                    return Err(format!("duplicate option '{flag}'"));
                }
            }
            _ => return Err(format!("unknown option '{argument}'")),
        }
    }
    if tool == "mcp" {
        if !positionals.is_empty() {
            return Err("mcp does not accept positional arguments".into());
        }
        if root.is_none() && state.is_some() {
            return Err(
                "--state requires --root; dynamic project roots use independent state files".into(),
            );
        }
        let mut projects = CodeFactsRegistry::open_with_lsp(root, state, lsp)
            .map_err(|error| error.to_string())?;
        return mcp::serve_with_tools(&mut projects, tools).map_err(|error| error.to_string());
    }
    match tool {
        "search" if !positionals.is_empty() => {
            fields.insert("query".into(), Value::from(positionals.join(" ")));
        }
        "explore" if command == "changes" && fields.contains_key("changes") => {
            if !positionals.is_empty() {
                return Err("changes --head takes no positional arguments".into());
            }
        }
        "explore" if command == "changes" => {
            if fields.contains_key("path_prefix") {
                return Err("--path-prefix requires changes --head".into());
            }
            use std::io::{IsTerminal, Read};
            let input = std::io::stdin();
            if !positionals.is_empty() || input.is_terminal() {
                return Err("changes takes a Git patch on stdin. Pipe git diff --full-index --no-renames -U0 HEAD -- into codefacts changes.".into());
            }
            let mut patch = String::new();
            input
                .lock()
                .take(crate::service::MAX_PATCH_BYTES as u64 + 1)
                .read_to_string(&mut patch)
                .map_err(|e| format!("reading UTF-8 patch: {e}"))?;
            fields.insert("patch".into(), Value::String(patch));
        }
        "explore" if command == "state" => {
            let (path, names) = positionals
                .split_first()
                .ok_or("state requires a Python file")?;
            fields.insert("file_path".into(), json!(path));
            fields.insert("state_fields".into(), json!(names));
        }
        "explore" if command == "tests" => {
            fields.insert("test_terms".into(), json!(positionals));
        }
        "explore" if command == "defs" => {
            fields.insert("definition_names".into(), json!(positionals));
        }
        "explore" if command == "sites" => {
            fields.insert("call_names".into(), json!(positionals));
        }
        "explore" => {
            if !positionals.is_empty() {
                fields.insert("query".into(), Value::from(positionals.join(" ")));
            }
            if let Some(end) = fields.remove("end_line") {
                let file = fields
                    .remove("file_path")
                    .ok_or("--end-line requires --file")?;
                if fields.contains_key("reads") {
                    return Err("--end-line cannot be combined with --reads".into());
                }
                let mut read = json!({"file_path":file,"end_line":end});
                if let Some(start) = fields.remove("start_line") {
                    read["start_line"] = start;
                }
                fields.insert("reads".into(), json!([read]));
            }
        }
        "map" if positionals.is_empty() => {}
        "outline" if positionals.len() == 1 => {
            fields.insert("file_path".into(), Value::from(positionals[0].as_str()));
        }
        "impact" if fields.contains_key("file_paths") => {
            fields.insert("file_paths".into(), json!(positionals));
        }
        "impact"
            if positionals.is_empty()
                && (fields.contains_key("file_path") || fields.contains_key("changes")) => {}
        "expand" | "impact" if positionals.len() == 1 => {
            fields.insert("symbol".into(), Value::from(positionals[0].as_str()));
        }
        "path" if positionals.len() == 2 => {
            fields.insert("from".into(), Value::from(positionals[0].as_str()));
            fields.insert("to".into(), Value::from(positionals[1].as_str()));
        }
        _ => return Err(format!("invalid arguments for {command}\n{USAGE}")),
    }
    if tool == "expand" && !fields.contains_key("section") {
        fields.insert(
            "section".into(),
            Value::from(match command {
                "callers" => "callers",
                "callees" => "callees",
                _ => "all",
            }),
        );
    }
    if tool != "explore" {
        fields
            .entry("format")
            .or_insert_with(|| Value::from("markdown"));
    }
    let root = root
        .map_or_else(std::env::current_dir, Ok)
        .map_err(|error| error.to_string())?;
    let mut projects = CodeFactsRegistry::open_with_lsp(Some(root), state, lsp)
        .map_err(|error| error.to_string())?;
    let result =
        mcp::execute_tool(&mut projects, tool, fields).map_err(|error| error.to_string())?;
    println!(
        "{}",
        result["content"][0]["text"]
            .as_str()
            .expect("execution returns MCP text content")
    );
    Ok(())
}

fn allowed_options(tool: &str) -> &'static [&'static str] {
    match tool {
        "map" => &["format"],
        "search" => &[
            "format",
            "limit",
            "cursor",
            "offset",
            "kind",
            "scope",
            "detail",
            "context_limit",
            "path_prefix",
        ],
        "outline" => &["format", "limit", "cursor", "offset", "kind", "scope"],
        "expand" => &["format", "limit", "cursor", "file_path", "line"],
        "path" => &["format", "limit", "from_file_path", "to_file_path"],
        "impact" => &[
            "path_prefix",
            "format",
            "cursor",
            "limit",
            "max_depth",
            "file_path",
            "line",
            "detail",
        ],
        "explore" => &[
            "route",
            "query",
            "name",
            "path_prefix",
            "file_path",
            "start_line",
            "end_line",
            "reads",
            "max_bytes",
        ],
        _ => unreachable!("known query command"),
    }
}
