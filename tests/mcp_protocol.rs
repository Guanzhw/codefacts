use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use codefacts::lsp::LspMode;
use codefacts::service::{CodeFacts, SearchDetail, SymbolScope};
use codefacts::types::NodeKind;
use rusqlite::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

fn assert_repository_root_identity(actual: &Value, expected: &Path) {
    let actual = actual.as_str().expect("repository root string");
    assert_eq!(
        Path::new(actual)
            .canonicalize()
            .expect("canonical returned repository root"),
        expected
            .canonicalize()
            .expect("canonical expected repository root")
    );
    #[cfg(windows)]
    assert!(
        !actual.starts_with(r"\\?\"),
        "repository root should not expose a Win32 extended-length prefix: {actual}"
    );
}

#[test]
fn all_profile_exposes_the_seven_source_backed_workflows() {
    let repository = tempdir().expect("temporary repository");
    fs::create_dir_all(repository.path().join("src")).expect("source directory");
    fs::write(
        repository.path().join("src/lib.rs"),
        "pub fn helper() {}\n\npub fn entry() {\n    helper();\n}\n",
    )
    .expect("rust fixture");
    fs::write(
        repository.path().join("README.md"),
        "# Usage\n\n## Details\n",
    )
    .expect("markdown fixture");

    let state = repository.path().join("external-state.sqlite");
    let mut child = Command::new(env!("CARGO_BIN_EXE_codefacts"))
        .args([
            "mcp",
            "--tools",
            "all",
            "--root",
            repository.path().to_str().expect("UTF-8 temp path"),
            "--state",
            state.to_str().expect("UTF-8 state path"),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start CodeFacts MCP server");

    let requests = [
        json!({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":{}}),
        json!({"jsonrpc":"2.0", "id":2, "method":"tools/list"}),
        json!({"jsonrpc":"2.0", "id":3, "method":"tools/call", "params":{"name":"map", "arguments":{"format":"full"}}}),
        json!({"jsonrpc":"2.0", "id":4, "method":"tools/call", "params":{"name":"search", "arguments":{"format":"full","query":"helper"}}}),
        json!({"jsonrpc":"2.0", "id":5, "method":"tools/call", "params":{"name":"outline", "arguments":{"format":"full","file_path":"README.md"}}}),
        json!({"jsonrpc":"2.0", "id":6, "method":"tools/call", "params":{"name":"expand", "arguments":{"format":"full","symbol":"helper", "file_path":"src/lib.rs"}}}),
        json!({"jsonrpc":"2.0", "id":7, "method":"tools/call", "params":{"name":"path", "arguments":{"format":"full","from":"entry", "to":"helper"}}}),
        json!({"jsonrpc":"2.0", "id":8, "method":"tools/call", "params":{"name":"path", "arguments":{"format":"full","from":"entry", "from_file_path":"src/lib.rs", "to":"helper", "to_file_path":"src/lib.rs"}}}),
        json!({"jsonrpc":"2.0", "id":9, "method":"tools/call", "params":{"name":"search", "arguments":{"format":"full","query":"helper", "kind":"function", "path_prefix":"src", "offset":0, "limit":1}}}),
        json!({"jsonrpc":"2.0", "id":10, "method":"tools/call", "params":{"name":"outline", "arguments":{"format":"full","file_path":"README.md", "offset":1, "limit":1}}}),
        json!({"jsonrpc":"2.0", "id":11, "method":"tools/call", "params":{"name":"search", "arguments":{"format":"full","query":"helper", "kind":"const"}}}),
        json!({"jsonrpc":"2.0", "id":12, "method":"tools/call", "params":{"name":"search", "arguments":{"format":"full","query":"helper", "limit":0}}}),
        json!({"jsonrpc":"2.0", "id":13, "method":"tools/call", "params":{"name":"search", "arguments":{"format":"full","query":"helper", "detail":"context", "context_limit":1}}}),
        json!({"jsonrpc":"2.0", "id":14, "method":"tools/call", "params":{"name":"search", "arguments":{"format":"full","query":"helper", "detail":"full"}}}),
        json!({"jsonrpc":"2.0", "id":15, "method":"tools/call", "params":{"name":"search", "arguments":{"format":"full","query":"helper", "detail":"context", "context_limit":4}}}),
        json!({"jsonrpc":"2.0", "id":16, "method":"tools/call", "params":{"name":"search", "arguments":{"format":"full","query":"helper", "context_limit":1}}}),
    ];
    let mut input = child.stdin.take().expect("child stdin");
    for request in requests {
        writeln!(input, "{}", request).expect("write JSON-RPC request");
    }
    drop(input);

    let output = child
        .wait_with_output()
        .expect("wait for CodeFacts MCP server");
    assert!(
        output.status.success(),
        "server stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "MCP server should keep diagnostics out of a healthy run"
    );

    let responses = String::from_utf8(output.stdout)
        .expect("UTF-8 JSONL")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("JSON-RPC response"))
        .collect::<Vec<_>>();
    assert_eq!(responses.len(), 16);

    let initialize = responses[0]["result"]
        .as_object()
        .expect("initialize result");
    assert_eq!(initialize["serverInfo"]["name"], "codefacts");
    assert!(
        !initialize.contains_key("instructions"),
        "CodeFacts must not inject agent instructions through MCP initialization"
    );

    let tools = responses[1]["result"]["tools"]
        .as_array()
        .expect("tool list");
    for tool in tools {
        assert!(!tool["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .contains(&json!("repository_root")));
    }
    assert_eq!(responses[1]["result"]["ttlMs"], 0);
    assert_eq!(responses[1]["result"]["cacheScope"], "private");
    let names = tools
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        ["explore", "impact", "map", "search", "outline", "expand", "path"]
    );
    for tool in tools {
        assert_eq!(
            tool["annotations"],
            json!({
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            })
        );
    }
    let search = tools
        .iter()
        .find(|tool| tool["name"] == "search")
        .expect("search schema");
    assert!(search["inputSchema"]["properties"].get("kind").is_some());
    assert!(search["inputSchema"]["properties"]
        .get("path_prefix")
        .is_some());
    assert!(search["inputSchema"]["properties"].get("scope").is_some());
    assert!(search["inputSchema"]["properties"].get("detail").is_some());
    assert!(search["inputSchema"]["properties"]
        .get("context_limit")
        .is_some());
    assert!(search["inputSchema"]["properties"].get("offset").is_some());
    assert!(search["inputSchema"]["properties"].get("cursor").is_some());
    let path = tools
        .iter()
        .find(|tool| tool["name"] == "path")
        .expect("path schema");
    assert!(path["inputSchema"]["properties"]
        .get("from_file_path")
        .is_some());
    assert!(path["inputSchema"]["properties"]
        .get("to_file_path")
        .is_some());
    let outline = tools
        .iter()
        .find(|tool| tool["name"] == "outline")
        .expect("outline schema");
    assert!(outline["inputSchema"]["properties"].get("kind").is_some());
    assert!(outline["inputSchema"]["properties"].get("scope").is_some());

    assert_eq!(
        responses[2]["result"]["structuredContent"]["freshness"]["status"],
        "fresh"
    );
    let repository_root = responses[2]["result"]["structuredContent"]["freshness"]
        ["repository_root"]
        .as_str()
        .expect("repository root identity");
    assert!(!repository_root.starts_with(r"\\?\"));
    let map = &responses[2]["result"]["structuredContent"];
    assert!(
        map.get("repository").is_none(),
        "root is carried by freshness"
    );
    assert!(map.get("files").is_none(), "files alias was removed");
    assert!(
        map.get("languages").is_none(),
        "languages alias was removed"
    );
    assert!(responses[2]["result"]["structuredContent"]["freshness"]["generation"].is_i64());
    assert_eq!(
        responses[2]["result"]["structuredContent"]["unresolved_references"]["count"],
        0
    );
    let map_text = responses[2]["result"]["content"][0]["text"]
        .as_str()
        .expect("compact map TextContent");
    assert!(
        !map_text.contains('\n'),
        "TextContent should be compact JSON"
    );
    let map_from_text: Value = serde_json::from_str(map_text).expect("parse map TextContent");
    assert_eq!(map_from_text, *map, "TextContent mirrors structuredContent");
    assert_eq!(
        responses[3]["result"]["structuredContent"]["results"][0]["name"],
        "helper"
    );
    assert!(
        responses[3]["result"]["structuredContent"]
            .get("context_entries")
            .is_none(),
        "default search output stays compact and homogeneous"
    );
    assert_eq!(
        responses[4]["result"]["structuredContent"]["symbols"][0]["kind"],
        "heading"
    );
    assert_eq!(responses[5]["result"]["structuredContent"]["status"], "ok");
    assert_eq!(
        responses[5]["result"]["structuredContent"]["source"]["status"],
        "ok"
    );
    assert_eq!(responses[6]["result"]["structuredContent"]["status"], "ok");
    assert_eq!(
        responses[6]["result"]["structuredContent"]["path"][0]["name"],
        "entry"
    );
    assert_eq!(
        responses[6]["result"]["structuredContent"]["path"][1]["name"],
        "helper"
    );
    let first_path_hop = &responses[6]["result"]["structuredContent"]["relationships"][0];
    assert!(
        first_path_hop.get("from").is_none() && first_path_hop.get("to").is_none(),
        "path endpoints are represented once in the ordered path"
    );
    assert_eq!(first_path_hop["evidence"]["file_path"], "src/lib.rs");
    assert_eq!(responses[7]["result"]["structuredContent"]["status"], "ok");
    assert_eq!(
        responses[8]["result"]["structuredContent"]["results"][0]["name"],
        "helper"
    );
    assert_eq!(
        responses[8]["result"]["structuredContent"]["next_offset"],
        1
    );
    assert_eq!(
        responses[9]["result"]["structuredContent"]["symbols"][0]["name"],
        "Details"
    );
    assert_eq!(responses[10]["result"]["isError"], true);
    assert_eq!(responses[11]["result"]["isError"], true);
    assert_eq!(
        responses[12]["result"]["structuredContent"]["context_entries"][0]["symbol"]["name"],
        "helper"
    );
    assert_eq!(
        responses[12]["result"]["structuredContent"]["context_entries"][0]["source"]["status"],
        "ok"
    );
    assert_eq!(responses[13]["result"]["isError"], true);
    assert_eq!(responses[14]["result"]["isError"], true);
    assert_eq!(responses[15]["result"]["isError"], true);
}

#[test]
fn stdio_exploration_returns_budgeted_verified_source_and_rejects_invalid_arguments() {
    let repository = tempdir().expect("temporary repository");
    let state = tempdir().expect("external state");
    let outside = tempdir().expect("outside source directory");
    fs::write(
        outside.path().join("outside.rs"),
        "pub fn outside_repository() {}\n",
    )
    .expect("existing outside source");
    let escaping_directory = format!(
        "../{}",
        outside.path().file_name().unwrap().to_str().unwrap()
    );
    fs::create_dir(repository.path().join("src")).expect("source directory");
    let source =
        "pub fn reconnect_socket() {\n    // Apply jitter before retrying the connection.\n}\n";
    fs::write(repository.path().join("src/lib.rs"), source).expect("source fixture");
    let long_source = (1..=100)
        .map(|line| format!("// line {line}: 中文 {}\n", "x".repeat(60)))
        .collect::<String>();
    fs::write(repository.path().join("src/long.rs"), &long_source).expect("long UTF-8 source");
    let mut child = Command::new(env!("CARGO_BIN_EXE_codefacts"))
        .args([
            "mcp",
            "--root",
            repository.path().to_str().unwrap(),
            "--state",
            state.path().join("facts.sqlite").to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start MCP server");
    let invalid = [
        json!({"query": true}),
        json!({"max_bytes": "2000"}),
        json!({"path_prefix": escaping_directory}),
        json!({"file_path": format!("{escaping_directory}/outside.rs")}),
        json!({"file_path": "src/lib.rs", "query": "retry"}),
        json!({"file_path": "src/lib.rs", "path_prefix": "src"}),
        json!({"start_line": 1}),
        json!({"max_bytes": 1999}),
    ];
    let mut requests = vec![
        json!({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":{}}),
        json!({"jsonrpc":"2.0", "id":2, "method":"tools/call", "params":{"name":"explore", "arguments":{"max_bytes":2000}}}),
        json!({"jsonrpc":"2.0", "id":3, "method":"tools/call", "params":{"name":"explore", "arguments":{"query":"jitter retry connection", "path_prefix":"src", "max_bytes":2000}}}),
        json!({"jsonrpc":"2.0", "id":4, "method":"tools/call", "params":{"name":"explore", "arguments":{"file_path":"src/long.rs", "start_line":20, "max_bytes":2000}}}),
    ];
    requests.extend(invalid.iter().enumerate().map(|(index, arguments)|
        json!({"jsonrpc":"2.0", "id":index + 5, "method":"tools/call", "params":{"name":"explore", "arguments":arguments}})));
    let mut input = child.stdin.take().expect("stdin");
    for request in requests {
        writeln!(input, "{request}").expect("write request");
    }
    drop(input);
    let output = child.wait_with_output().expect("server output");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let responses = String::from_utf8(output.stdout)
        .expect("UTF-8 output")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("JSON-RPC response"))
        .collect::<Vec<_>>();
    assert_eq!(responses.len(), 4 + invalid.len());
    for response in &responses[1..4] {
        let result = &response["result"];
        assert_eq!(result["isError"], false);
        assert!(result.get("structuredContent").is_none());
        assert_eq!(result["content"].as_array().unwrap().len(), 1);
        assert_eq!(result["content"][0]["type"], "text");
        let text = result["content"][0]["text"]
            .as_str()
            .expect("exploration text");
        assert!(text.len() <= 2000, "{} response bytes", text.len());
        assert!(text.contains("Freshness: fresh | generation "), "{text}");
        let root = text
            .lines()
            .find_map(|line| line.strip_prefix("Root: "))
            .expect("root evidence");
        assert_repository_root_identity(&Value::String(root.into()), repository.path());
    }
    let query = responses[2]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(query.contains("src/lib.rs:"), "{query}");
    assert!(
        query.contains("2:     // Apply jitter before retrying the connection."),
        "{query}"
    );
    assert!(
        !query.contains(&hex::encode(Sha256::digest(source.as_bytes()))),
        "{query}"
    );
    let focused = responses[3]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(focused.contains("20: // line 20: 中文"), "{focused}");
    assert!(!focused.contains("19: // line 19:"));
    assert!(
        focused.contains(
            "excerpt incomplete; continue explore(file_path=\"src/long.rs\", start_line="
        ),
        "{focused}"
    );
    assert!(!focused.contains(&hex::encode(Sha256::digest(long_source.as_bytes()))));
    for response in &responses[4..] {
        assert_eq!(response["result"]["isError"], true, "{response}");
        assert!(!response["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .is_empty());
    }
}

#[test]
fn stdio_server_indexes_and_queries_multiple_explicit_project_roots() {
    check_multiple_project_roots(false);
}

#[test]
fn stdio_server_indexes_multiple_project_roots_with_state_override() {
    check_multiple_project_roots(true);
}

fn check_multiple_project_roots(override_state: bool) {
    let project_a = tempdir().expect("first project");
    fs::create_dir_all(project_a.path().join("src")).expect("first source directory");
    fs::write(project_a.path().join("src/lib.rs"), "pub fn alpha() {}\n")
        .expect("first source fixture");

    let project_b = tempdir().expect("second project");
    fs::create_dir_all(project_b.path().join("src")).expect("second source directory");
    fs::write(
        project_b.path().join("src/lib.rs"),
        "pub fn beta() {}\n\npub fn entry() {\n    beta();\n}\n",
    )
    .expect("second source fixture");
    let state_dir = tempdir().expect("external dynamic state directory");

    let project_a_root = project_a.path().to_str().expect("UTF-8 first project");
    let project_b_root = project_b.path().to_str().expect("UTF-8 second project");
    let mut command = Command::new(env!("CARGO_BIN_EXE_codefacts"));
    command.args(["mcp", "--tools", "all", "--lsp", "off"]);
    if override_state {
        command.env("CODEFACTS_STATE_DIR", state_dir.path());
    } else {
        command.env_remove("CODEFACTS_STATE_DIR");
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start rootless CodeFacts MCP server");

    let requests = [
        json!({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":{}}),
        json!({"jsonrpc":"2.0", "id":2, "method":"tools/list"}),
        json!({"jsonrpc":"2.0", "id":3, "method":"tools/call", "params":{"name":"map", "arguments":{"format":"full"}}}),
        json!({"jsonrpc":"2.0", "id":4, "method":"tools/call", "params":{"name":"map", "arguments":{"format":"full","repository_root":project_a_root}}}),
        json!({"jsonrpc":"2.0", "id":5, "method":"tools/call", "params":{"name":"map", "arguments":{"format":"full","repository_root":project_b_root}}}),
        json!({"jsonrpc":"2.0", "id":6, "method":"tools/call", "params":{"name":"search", "arguments":{"format":"full","repository_root":project_a_root, "query":"alpha"}}}),
        json!({"jsonrpc":"2.0", "id":7, "method":"tools/call", "params":{"name":"search", "arguments":{"format":"full","repository_root":project_b_root, "query":"beta"}}}),
        json!({"jsonrpc":"2.0", "id":8, "method":"tools/call", "params":{"name":"search", "arguments":{"format":"full","repository_root":project_a_root, "query":"beta"}}}),
        json!({"jsonrpc":"2.0", "id":9, "method":"tools/call", "params":{"name":"outline", "arguments":{"format":"full","repository_root":project_b_root, "file_path":"src/lib.rs"}}}),
        json!({"jsonrpc":"2.0", "id":10, "method":"tools/call", "params":{"name":"expand", "arguments":{"format":"full","repository_root":project_b_root, "symbol":"beta", "file_path":"src/lib.rs"}}}),
        json!({"jsonrpc":"2.0", "id":11, "method":"tools/call", "params":{"name":"path", "arguments":{"format":"full","repository_root":project_b_root, "from":"entry", "to":"beta"}}}),
        json!({"jsonrpc":"2.0", "id":12, "method":"tools/call", "params":{"name":"explore", "arguments":{}}}),
        json!({"jsonrpc":"2.0", "id":13, "method":"tools/call", "params":{"name":"explore", "arguments":{"repository_root":project_a_root, "query":"alpha"}}}),
        json!({"jsonrpc":"2.0", "id":14, "method":"tools/call", "params":{"name":"explore", "arguments":{"repository_root":project_b_root, "query":"beta"}}}),
    ];
    let mut input = child.stdin.take().expect("MCP stdin");
    for request in requests {
        writeln!(input, "{request}").expect("write MCP request");
    }
    drop(input);

    let output = child.wait_with_output().expect("wait for MCP server");
    assert!(
        output.status.success(),
        "server stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let responses = String::from_utf8(output.stdout)
        .expect("UTF-8 JSONL")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("JSON-RPC response"))
        .collect::<Vec<_>>();
    assert_eq!(responses.len(), 14);
    for project in [&project_a, &project_b] {
        assert_eq!(
            project.path().join(".codefacts/index.sqlite").is_file(),
            !override_state
        );
    }
    assert_eq!(
        fs::read_dir(state_dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "sqlite"))
            .count(),
        if override_state { 2 } else { 0 }
    );

    let tools = responses[1]["result"]["tools"]
        .as_array()
        .expect("tool list");
    for tool in tools {
        assert!(
            tool["inputSchema"]["properties"]
                .get("repository_root")
                .is_some(),
            "{} should accept repository_root",
            tool["name"]
        );
    }
    assert_eq!(responses[2]["result"]["isError"], true);
    assert!(responses[2]["result"]["content"][0]["text"]
        .as_str()
        .expect("missing-root error text")
        .contains("repository_root"));

    assert_repository_root_identity(
        &responses[3]["result"]["structuredContent"]["freshness"]["repository_root"],
        project_a.path(),
    );
    assert_repository_root_identity(
        &responses[4]["result"]["structuredContent"]["freshness"]["repository_root"],
        project_b.path(),
    );
    assert_eq!(
        responses[5]["result"]["structuredContent"]["results"][0]["name"],
        "alpha"
    );
    assert_eq!(
        responses[6]["result"]["structuredContent"]["results"][0]["name"],
        "beta"
    );
    assert!(responses[7]["result"]["structuredContent"]["results"]
        .as_array()
        .expect("first-project result array")
        .is_empty());
    assert_eq!(
        responses[8]["result"]["structuredContent"]["symbols"]
            .as_array()
            .expect("second-project outline")
            .len(),
        2
    );
    assert_eq!(
        responses[9]["result"]["structuredContent"]["definition"]["name"],
        "beta"
    );
    assert_eq!(responses[10]["result"]["structuredContent"]["status"], "ok");
    assert_eq!(
        responses[10]["result"]["structuredContent"]["path"][0]["name"],
        "entry"
    );
    assert_eq!(
        responses[10]["result"]["structuredContent"]["path"][1]["name"],
        "beta"
    );
    assert_eq!(responses[11]["result"]["isError"], true);
    assert!(responses[11]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("repository_root"));
    for (response, project, name) in [
        (&responses[12], project_a.path(), "alpha"),
        (&responses[13], project_b.path(), "beta"),
    ] {
        assert_eq!(response["result"]["isError"], false);
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        let root = text
            .lines()
            .find_map(|line| line.strip_prefix("Root: "))
            .expect("selected root");
        assert_repository_root_identity(&Value::String(root.into()), project);
        assert!(text.contains(&format!("pub fn {name}()")), "{text}");
    }
}

#[test]
fn pagination_cursors_are_scoped_to_the_selected_project_root() {
    let project_a = tempdir().expect("first project");
    fs::create_dir_all(project_a.path().join("src")).expect("first source directory");
    fs::write(
        project_a.path().join("src/lib.rs"),
        "pub fn needle_one() {}\npub fn needle_two() {}\n",
    )
    .expect("first source fixture");
    let facts_a = CodeFacts::open(project_a.path(), project_a.path().join("external.sqlite"))
        .expect("open first project");

    let project_b = tempdir().expect("second project");
    fs::create_dir_all(project_b.path().join("src")).expect("second source directory");
    fs::write(
        project_b.path().join("src/lib.rs"),
        "pub fn needle_three() {}\npub fn needle_four() {}\n",
    )
    .expect("second source fixture");
    let facts_b = CodeFacts::open(project_b.path(), project_b.path().join("external.sqlite"))
        .expect("open second project");

    let first_page = facts_a
        .search_with_page_scope_options(
            "needle",
            Some(NodeKind::Function),
            None,
            SymbolScope::TopLevel,
            0,
            None,
            Some(1),
        )
        .expect("first project search");
    let cursor = first_page["next_cursor"]
        .as_str()
        .expect("first project continuation cursor");
    assert!(cursor.is_ascii());
    assert!(cursor.len() <= 128, "{} characters", cursor.len());

    let outline = facts_a
        .outline_with_page_scope_options(
            "src/lib.rs",
            None,
            SymbolScope::TopLevel,
            0,
            None,
            Some(1),
        )
        .expect("first project outline");
    let outline_cursor = outline["next_cursor"]
        .as_str()
        .expect("outline continuation cursor");
    assert!(outline_cursor.is_ascii());
    assert!(
        outline_cursor.len() <= 128,
        "{} characters",
        outline_cursor.len()
    );
    let outline_next = facts_a
        .outline_with_page_scope_options(
            "src/lib.rs",
            None,
            SymbolScope::TopLevel,
            0,
            Some(outline_cursor),
            Some(1),
        )
        .expect("second outline page");
    assert_eq!(outline_next["symbols"].as_array().unwrap().len(), 1);

    let error = facts_b
        .search_with_page_scope_options(
            "needle",
            Some(NodeKind::Function),
            None,
            SymbolScope::TopLevel,
            0,
            Some(cursor),
            Some(1),
        )
        .expect_err("a cursor from another project must be rejected");
    assert!(error.to_string().contains("cursor does not belong"));
}

#[test]
fn refresh_prunes_facts_for_deleted_or_newly_ignored_files() {
    let repository = tempdir().expect("temporary repository");
    fs::create_dir_all(repository.path().join("src")).expect("source directory");
    let source = repository.path().join("src/temporary.rs");
    fs::write(&source, "pub fn temporary() {}\n").expect("rust fixture");
    let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
        .expect("open external index");

    let indexed = facts.map().expect("initial map");
    assert_eq!(indexed["symbols"], 1);

    fs::remove_file(&source).expect("delete indexed source");
    let refreshed = facts.map().expect("refresh after deletion");
    assert_eq!(refreshed["freshness"]["status"], "fresh");
    assert_eq!(refreshed["symbols"], 0);
}

#[test]
fn lsp_is_optional_and_leaves_static_expand_facts_intact_when_disabled() {
    let repository = tempdir().expect("temporary repository");
    fs::write(
        repository.path().join("lib.rs"),
        "pub fn helper() {}\n\npub fn entry() {\n    helper();\n}\n",
    )
    .expect("rust fixture");
    let facts = CodeFacts::open_with_lsp(
        repository.path(),
        repository.path().join("external.sqlite"),
        LspMode::Off,
    )
    .expect("open external index with LSP disabled");

    let map = facts.map().expect("map without LSP probes");
    assert_eq!(map["lsp"]["mode"], "off");
    assert!(map["lsp"]["servers"]
        .as_array()
        .expect("LSP servers")
        .is_empty());

    let expanded = facts
        .expand("helper", Some("lib.rs"), None)
        .expect("static expand without LSP");
    assert_eq!(expanded["references"]["semantic"]["status"], "disabled");
    assert!(expanded["callers"]
        .as_array()
        .expect("static callers")
        .iter()
        .any(|caller| caller["from"]["name"] == "entry"));
}

#[test]
fn refresh_rebinds_static_calls_when_a_new_definition_appears() {
    let repository = tempdir().expect("temporary repository");
    fs::create_dir_all(repository.path().join("src")).expect("source directory");
    fs::write(
        repository.path().join("src/main.ts"),
        "import {validate} from './utils'; export function processInput(value: string) { return validate(value); }\n",
    )
    .expect("initial TypeScript fixture");
    let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
        .expect("open external index");

    let initial = facts
        .path("processInput", "validate", None)
        .expect("initial path");
    assert_eq!(initial["status"], "not_found");

    fs::write(
        repository.path().join("src/utils.ts"),
        "export function validate(value: string) { return value.length > 0; }\n",
    )
    .expect("new definition fixture");
    let rebound = facts
        .path("processInput", "validate", None)
        .expect("rebound path");
    assert_eq!(rebound["status"], "ok");
    assert_eq!(rebound["path"][0]["name"], "processInput");
    assert_eq!(rebound["path"][1]["name"], "validate");
}

#[test]
fn search_and_expand_surface_source_backed_endpoint_facts() {
    let repository = tempdir().expect("temporary repository");
    fs::create_dir_all(repository.path().join("src")).expect("source directory");
    fs::write(
        repository.path().join("src/handlers.ts"),
        "export function authMiddleware() { return true; }\nexport function getUser() { return 'ok'; }\n",
    )
    .expect("handler fixture");
    fs::write(
        repository.path().join("src/routes.ts"),
        "import { authMiddleware, getUser } from './handlers';\napp.get('/users/:id', authMiddleware, getUser);\n",
    )
    .expect("endpoint fixture");
    let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
        .expect("open external index");

    let search = facts.search("users", None).expect("endpoint search");
    let endpoint = search["results"]
        .as_array()
        .expect("search results")
        .iter()
        .find(|result| result["kind"] == "endpoint")
        .expect("endpoint result");
    assert_eq!(endpoint["name"], "GET /users/:id");
    assert_eq!(endpoint["evidence"]["extractor"], "endpoint-ast");
    assert_eq!(endpoint["evidence"]["confidence"], "heuristic");

    let expand = facts
        .expand("GET /users/:id", Some("src/routes.ts"), None)
        .expect("endpoint expand");
    assert_eq!(expand["status"], "ok");
    let outbound = expand["references"]["outbound"]
        .as_array()
        .expect("endpoint outbound references");
    assert_eq!(outbound.len(), 2);
    assert!(outbound.iter().any(|reference| {
        reference["to"]["name"] == "getUser"
            && reference["to"]["evidence"]["file_path"] == "src/handlers.ts"
    }));
    assert!(outbound.iter().any(|reference| {
        reference["to"]["name"] == "authMiddleware"
            && reference["evidence"]["extractor"] == "endpoint-ast"
            && reference["evidence"]["confidence"] == "heuristic"
    }));
}

#[test]
fn endpoint_ast_extraction_ignores_query_parameters_and_keeps_route_patterns() {
    let repository = tempdir().expect("temporary repository");
    fs::create_dir_all(repository.path().join("src")).expect("source directory");
    fs::write(
        repository.path().join("src/handlers.ts"),
        "export function getUsers() { return []; }\nexport function getItems() { return []; }\n",
    )
    .expect("handler fixture");
    fs::write(
        repository.path().join("src/routes.ts"),
        r#"
const page = searchParams.get("page");
app.get(`/api/${version}/users`, getUsers);
router.get(/^\/api\/v\d+\/items$/, getItems);
"#,
    )
    .expect("route fixture");
    let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
        .expect("open source-backed facts");

    let api_results = facts.search("api", None).expect("route search");
    let endpoints = api_results["results"]
        .as_array()
        .expect("search results")
        .iter()
        .filter(|result| result["kind"] == "endpoint")
        .collect::<Vec<_>>();
    assert_eq!(endpoints.len(), 2);
    assert!(endpoints
        .iter()
        .any(|endpoint| endpoint["name"] == "GET /api/${version}/users"));
    assert!(endpoints
        .iter()
        .any(|endpoint| endpoint["name"] == "GET /^\\/api\\/v\\d+\\/items$/"));

    let page_results = facts.search("page", None).expect("query parameter search");
    assert!(page_results["results"]
        .as_array()
        .expect("query parameter results")
        .iter()
        .all(|result| result["kind"] != "endpoint"));
}

#[test]
fn map_surfaces_and_refreshes_bounded_unresolved_reference_evidence() {
    let repository = tempdir().expect("temporary repository");
    fs::create_dir_all(repository.path().join("src")).expect("source directory");
    let mut source = String::new();
    for index in 0..21 {
        source.push_str(&format!(
            "import {{ missing_{index} }} from './missing_{index}';\n"
        ));
    }
    source.push_str("export function entry() { return 1; }\n");
    fs::write(repository.path().join("src/app.ts"), source).expect("unresolved fixture");

    let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
        .expect("open source-backed facts");
    let initial = facts.map().expect("map with unresolved references");
    let unresolved = &initial["unresolved_references"];
    assert_eq!(unresolved["count"], 21);
    assert_eq!(unresolved["samples"].as_array().expect("samples").len(), 20);
    assert_eq!(unresolved["truncated"], true);
    assert_eq!(unresolved["samples"][0]["specifier"], "./missing_0");
    assert_eq!(unresolved["samples"][0]["kind"], "import");
    assert_eq!(
        unresolved["samples"][0]["evidence"]["confidence"],
        "unresolved"
    );
    assert!(unresolved["samples"][0]["evidence"]["source_hash"].is_string());

    for index in 0..21 {
        fs::write(
            repository.path().join(format!("src/missing_{index}.ts")),
            format!("export function missing_{index}() {{ return {index}; }}\n"),
        )
        .expect("resolved import fixture");
    }
    let refreshed = facts.map().expect("map after imports resolve");
    assert_eq!(refreshed["unresolved_references"]["count"], 0);
    assert!(refreshed["unresolved_references"]["samples"]
        .as_array()
        .expect("empty samples")
        .is_empty());
}

#[test]
fn path_disambiguates_file_paths_and_never_returns_an_oversized_path() {
    let repository = tempdir().expect("temporary repository");
    fs::create_dir_all(repository.path().join("src")).expect("source directory");
    fs::write(
        repository.path().join("src/api.ts"),
        "export function handle() { return validate(); }\nexport function validate() { return true; }\n",
    )
    .expect("api fixture");
    fs::write(
        repository.path().join("src/other.ts"),
        "export function handle() { return false; }\n",
    )
    .expect("duplicate fixture");
    fs::write(
        repository.path().join("src/chain.ts"),
        "export function first() { return second(); }\nexport function second() { return third(); }\nexport function third() { return true; }\n",
    )
    .expect("path-length fixture");

    let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
        .expect("open source-backed facts");
    let ambiguous = facts
        .path("handle", "validate", None)
        .expect("ambiguous path");
    assert_eq!(ambiguous["status"], "ambiguous");
    assert_eq!(ambiguous["parameter"], "from");

    let resolved = facts
        .path_with_files(
            "handle",
            Some("src/api.ts"),
            "validate",
            Some("src/api.ts"),
            Some(10),
        )
        .expect("disambiguated path");
    assert_eq!(resolved["status"], "ok");
    assert_eq!(resolved["path"][0]["evidence"]["file_path"], "src/api.ts");
    assert_eq!(resolved["path"][1]["name"], "validate");

    let missing_file = facts
        .path_with_files(
            "handle",
            Some("src/missing.ts"),
            "validate",
            Some("src/api.ts"),
            Some(10),
        )
        .expect("missing disambiguator result");
    assert_eq!(missing_file["status"], "not_found");
    assert_eq!(missing_file["parameter"], "from");
    assert!(facts
        .path_with_files(
            "handle",
            Some("../src/api.ts"),
            "validate",
            Some("src/api.ts"),
            Some(10),
        )
        .is_err());

    let too_long = facts
        .path("first", "third", Some(1))
        .expect("bounded path result");
    assert_eq!(too_long["status"], "path_too_long");
    assert_eq!(too_long["path_length"], 3);
    assert_eq!(too_long["maximum_path_length"], 1);
    assert!(too_long.get("path").is_none());

    let bounded = facts
        .path("first", "third", Some(3))
        .expect("three-node path");
    assert_eq!(bounded["status"], "ok");
    assert_eq!(bounded["path"].as_array().expect("path").len(), 3);
}

#[test]
fn search_and_outline_filter_and_continue_without_overlap() {
    let repository = tempdir().expect("temporary repository");
    fs::create_dir_all(repository.path().join("src/api")).expect("API directory");
    fs::write(
        repository.path().join("src/api/functions.ts"),
        "export function needleOne() { return 1; }\nexport function needleTwo() { return 2; }\nexport function needleThree() { return 3; }\n",
    )
    .expect("API functions fixture");
    fs::write(
        repository.path().join("src/other.ts"),
        "export function needleOutside() { return 4; }\n",
    )
    .expect("outside function fixture");

    let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
        .expect("open source-backed facts");
    let first = facts
        .search_with_options(
            "needle",
            Some(NodeKind::Function),
            Some("src/api"),
            0,
            Some(1),
        )
        .expect("first search page");
    let second = facts
        .search_with_options(
            "needle",
            Some(NodeKind::Function),
            Some("src/api"),
            1,
            Some(1),
        )
        .expect("second search page");
    assert_eq!(first["results"].as_array().expect("first results").len(), 1);
    assert_eq!(first["next_offset"], 1);
    assert_eq!(second["next_offset"], 2);
    assert_ne!(first["results"][0]["id"], second["results"][0]["id"]);
    assert_eq!(
        first["results"][0]["evidence"]["file_path"],
        "src/api/functions.ts"
    );

    let final_page = facts
        .search_with_options(
            "needle",
            Some(NodeKind::Function),
            Some("src/api"),
            2,
            Some(1),
        )
        .expect("final search page");
    assert_eq!(final_page["next_offset"], Value::Null);
    assert_eq!(
        final_page["results"]
            .as_array()
            .expect("final results")
            .len(),
        1
    );
    assert!(facts
        .search_with_options("needle", None, Some("../src"), 0, None)
        .is_err());

    let outline_first = facts
        .outline_with_offset("src/api/functions.ts", 0, Some(1))
        .expect("first outline page");
    let outline_second = facts
        .outline_with_offset("src/api/functions.ts", 1, Some(1))
        .expect("second outline page");
    let outline_final = facts
        .outline_with_offset("src/api/functions.ts", 2, Some(1))
        .expect("final outline page");
    assert_eq!(outline_first["next_offset"], 1);
    assert_eq!(outline_second["next_offset"], 2);
    assert_eq!(outline_final["next_offset"], Value::Null);
    assert_ne!(
        outline_first["symbols"][0]["id"],
        outline_second["symbols"][0]["id"]
    );
}

#[test]
fn snapshot_cursors_prevent_mixed_page_evidence_after_a_refresh() {
    let repository = tempdir().expect("temporary repository");
    fs::create_dir_all(repository.path().join("src")).expect("source directory");
    let source = repository.path().join("src/functions.ts");
    fs::write(
        &source,
        "export function needleOne() { return 1; }\nexport function needleTwo() { return 2; }\nexport function needleThree() { return 3; }\n",
    )
    .expect("source fixture");
    let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
        .expect("open source-backed facts");

    let first = facts
        .search_with_page_options(
            "needle",
            Some(NodeKind::Function),
            Some("src"),
            0,
            None,
            Some(1),
        )
        .expect("first snapshot page");
    let cursor = first["next_cursor"]
        .as_str()
        .expect("opaque continuation cursor")
        .to_string();
    let generation = first["freshness"]["generation"]
        .as_i64()
        .expect("first generation");

    let second = facts
        .search_with_page_options(
            "needle",
            Some(NodeKind::Function),
            Some("src"),
            0,
            Some(&cursor),
            Some(1),
        )
        .expect("same-snapshot continuation");
    assert_ne!(first["results"][0]["id"], second["results"][0]["id"]);
    assert_eq!(second["freshness"]["generation"].as_i64(), Some(generation));

    fs::write(
        &source,
        "export function needleZero() { return 0; }\nexport function needleOne() { return 1; }\nexport function needleTwo() { return 2; }\nexport function needleThree() { return 3; }\n",
    )
    .expect("changed source fixture");
    let stale = facts
        .search_with_page_options(
            "needle",
            Some(NodeKind::Function),
            Some("src"),
            0,
            Some(&cursor),
            Some(1),
        )
        .expect("stale cursor response");
    assert_eq!(stale["status"], "stale_cursor");
    assert!(stale["results"]
        .as_array()
        .expect("stale results")
        .is_empty());
    assert!(
        stale["freshness"]["generation"]
            .as_i64()
            .expect("new generation")
            > generation
    );
}

#[test]
fn incremental_refresh_rebinds_one_changed_definition_without_reparsing_callers() {
    let repository = tempdir().expect("temporary repository");
    fs::create_dir_all(repository.path().join("src")).expect("source directory");
    fs::write(
        repository.path().join("src/caller.ts"),
        "import {target} from './target'; export function entry() { return target(); }\n",
    )
    .expect("caller fixture");
    fs::write(
        repository.path().join("src/unchanged.ts"),
        "export function unrelated() { return 1; }\n",
    )
    .expect("unchanged fixture");
    let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
        .expect("open source-backed facts");

    let initial = facts.map().expect("initial map");
    assert_eq!(initial["freshness"]["files_indexed"], 2);
    fs::write(
        repository.path().join("src/target.ts"),
        "export function target() { return true; }\n",
    )
    .expect("new definition fixture");

    let rebound = facts.path("entry", "target", None).expect("rebound path");
    assert_eq!(rebound["status"], "ok");
    assert_eq!(rebound["freshness"]["files_indexed"], 1);
    assert_eq!(rebound["freshness"]["files_skipped"], 2);
    assert_eq!(
        rebound["freshness"]["relationships_rebound"], 1,
        "one caller edge should be rebound to the added definition"
    );

    fs::remove_file(repository.path().join("src/target.ts")).expect("delete target fixture");
    let removed = facts
        .expand("entry", Some("src/caller.ts"), None)
        .expect("refresh after target deletion");
    assert!(removed["callees"]
        .as_array()
        .expect("callees after deletion")
        .is_empty());
    assert_eq!(removed["freshness"]["files_indexed"], 0);
    assert_eq!(
        removed["freshness"]["relationships_rebound"], 1,
        "one caller edge should be invalidated when its definition is removed"
    );
}

#[test]
fn expand_keeps_distinct_call_site_evidence() {
    let repository = tempdir().expect("temporary repository");
    fs::write(
        repository.path().join("lib.rs"),
        "pub fn helper() {}\n\npub fn entry() {\n    helper();\n    helper();\n}\n",
    )
    .expect("Rust fixture");
    let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
        .expect("open source-backed facts");

    let expanded = facts
        .expand("helper", Some("lib.rs"), Some(10))
        .expect("expand helper");
    let callers = expanded["callers"].as_array().expect("caller facts");
    assert_eq!(callers.len(), 2);
    let lines = callers
        .iter()
        .map(|caller| {
            caller["evidence"]["start_line"]
                .as_u64()
                .expect("call line")
        })
        .collect::<Vec<_>>();
    assert_eq!(lines, vec![4, 5]);
}

#[test]
fn nodenext_runtime_js_imports_resolve_to_typescript_sources() {
    let repository = tempdir().expect("temporary repository");
    fs::create_dir_all(repository.path().join("src")).expect("source directory");
    fs::write(
        repository.path().join("src/main.ts"),
        "import { config } from './config.js';\nexport function boot() { return config(); }\n",
    )
    .expect("NodeNext importer fixture");
    fs::write(
        repository.path().join("src/config.ts"),
        "export function config() { return 'ok'; }\n",
    )
    .expect("TypeScript target fixture");

    let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
        .expect("open source-backed facts");
    let map = facts.map().expect("map NodeNext fixture");
    assert_eq!(map["unresolved_references"]["count"], 0);
}

#[test]
fn member_dispatch_keeps_polymorphic_candidates_out_of_static_paths() {
    let repository = tempdir().expect("temporary repository");
    fs::create_dir_all(repository.path().join("src")).expect("source directory");
    fs::write(
        repository.path().join("src/providers.ts"),
        r#"
export interface Provider { detect(): boolean; }
export class AlphaProvider implements Provider { detect() { return true; } }
export class BetaProvider implements Provider { detect() { return false; } }
export function getAvailableProviders(providers: Provider[]) {
  return providers.filter((provider) => provider.detect());
}
"#,
    )
    .expect("provider fixture");

    let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
        .expect("open source-backed facts");
    let expanded = facts
        .expand("getAvailableProviders", Some("src/providers.ts"), Some(20))
        .expect("expand provider dispatch");
    let detect_callees = expanded["callees"]
        .as_array()
        .expect("callee facts")
        .iter()
        .filter(|callee| callee["to"]["name"] == "detect")
        .collect::<Vec<_>>();
    assert!(
        detect_callees.len() >= 2,
        "expected multiple dispatch candidates, got {expanded}"
    );
    assert!(detect_callees.iter().all(|callee| {
        callee["evidence"]["confidence"] == "heuristic" && callee["resolution"] == "polymorphic"
    }));

    let target_id = detect_callees[0]["to"]["id"]
        .as_str()
        .expect("candidate id");
    let path = facts
        .path("getAvailableProviders", target_id, Some(20))
        .expect("query only confirmed static paths");
    assert_eq!(path["status"], "no_static_path");
}

#[test]
fn unknown_receiver_with_one_candidate_stays_heuristic_but_direct_import_is_static() {
    let repository = tempdir().expect("temporary repository");
    fs::create_dir_all(repository.path().join("src")).expect("source directory");
    fs::write(
        repository.path().join("src/local.ts"),
        "export function charge() { return 1; }\n",
    )
    .expect("callee fixture");
    fs::write(
        repository.path().join("src/caller.ts"),
        "import { charge } from './local';\nexport function invoke(client: any) { return client.charge(); }\nexport function direct() { return charge(); }\n",
    )
    .expect("caller fixture");
    let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
        .expect("open source-backed facts");

    let invoke = facts
        .expand("invoke", Some("src/caller.ts"), Some(20))
        .expect("expand unknown receiver call");
    let receiver_targets = invoke["callees"]
        .as_array()
        .expect("callee facts")
        .iter()
        .filter(|callee| callee["to"]["name"] == "charge")
        .collect::<Vec<_>>();
    assert_eq!(receiver_targets.len(), 1);
    assert_eq!(receiver_targets[0]["evidence"]["confidence"], "heuristic");
    assert_eq!(receiver_targets[0]["resolution"], "unresolved_receiver");
    let charge_id = receiver_targets[0]["to"]["id"]
        .as_str()
        .expect("charge candidate id");
    let receiver_path = facts
        .path("invoke", charge_id, Some(20))
        .expect("query unknown receiver path");
    assert_eq!(receiver_path["status"], "no_static_path");

    let direct_path = facts
        .path_with_files(
            "direct",
            Some("src/caller.ts"),
            "charge",
            Some("src/local.ts"),
            Some(20),
        )
        .expect("query direct imported call path");
    assert_eq!(direct_path["status"], "ok");
}

#[test]
fn older_persistent_receiver_binding_is_rebuilt_after_extraction_version_bump() {
    let repository = tempdir().expect("temporary repository");
    fs::create_dir_all(repository.path().join("src")).expect("source directory");
    fs::write(
        repository.path().join("src/local.ts"),
        "export function charge() { return 1; }\n",
    )
    .expect("callee fixture");
    fs::write(
        repository.path().join("src/caller.ts"),
        "export function invoke(client: any) { return client.charge(); }\n",
    )
    .expect("caller fixture");
    let state = repository.path().join("external.sqlite");

    {
        let facts = CodeFacts::open(repository.path(), &state).expect("create initial index");
        let initial = facts
            .expand("invoke", Some("src/caller.ts"), Some(20))
            .expect("initial receiver facts");
        assert_eq!(initial["callees"][0]["evidence"]["confidence"], "heuristic");
    }

    // Simulate a database produced by the previous extractor: the source
    // hashes and node facts are still valid, but the member edge was persisted
    // as a static relationship without receiver uncertainty metadata.
    let old = Connection::open(&state).expect("open persisted state");
    old.execute(
        "UPDATE index_metadata SET value = '3' WHERE key = 'fact_extraction_version'",
        [],
    )
    .expect("mark old extractor version");
    old.execute(
        "UPDATE index_metadata SET value = '0' WHERE key = 'full_reindex_required'",
        [],
    )
    .expect("clear reindex marker");
    old.execute(
        "UPDATE edges SET properties = json_remove(properties, '$.confidence', '$.resolution') \
         WHERE target_name = 'charge'",
        [],
    )
    .expect("simulate old static member edge");
    drop(old);

    let facts = CodeFacts::open(repository.path(), &state).expect("reopen old index");
    let rebuilt = facts
        .expand("invoke", Some("src/caller.ts"), Some(20))
        .expect("refresh old receiver facts");
    assert_eq!(rebuilt["freshness"]["files_indexed"], 2);
    assert_eq!(rebuilt["callees"][0]["evidence"]["confidence"], "heuristic");
    assert_eq!(rebuilt["callees"][0]["resolution"], "unresolved_receiver");
    let charge_id = rebuilt["callees"][0]["to"]["id"]
        .as_str()
        .expect("charge id");
    let path = facts
        .path("invoke", charge_id, Some(20))
        .expect("query rebuilt receiver path");
    assert_eq!(path["status"], "no_static_path");
}

#[test]
fn unchanged_receiver_edges_rebind_when_the_only_candidate_is_renamed() {
    let repository = tempdir().expect("temporary repository");
    fs::create_dir_all(repository.path().join("src")).expect("source directory");
    fs::write(
        repository.path().join("src/caller.ts"),
        "export function invoke(client: any) { return client.charge(); }\n",
    )
    .expect("caller fixture");
    fs::write(
        repository.path().join("src/local.ts"),
        "export function charge() { return 1; }\n",
    )
    .expect("initial candidate fixture");
    let state = repository.path().join("external.sqlite");
    let facts = CodeFacts::open(repository.path(), &state).expect("open source-backed facts");

    let initial = facts
        .expand("invoke", Some("src/caller.ts"), Some(20))
        .expect("initial receiver candidate");
    assert_eq!(
        initial["callees"]
            .as_array()
            .expect("initial callees")
            .len(),
        1
    );

    fs::write(
        repository.path().join("src/local.ts"),
        "export function cost() { return 1; }\n",
    )
    .expect("rename candidate fixture");
    let renamed = facts
        .expand("invoke", Some("src/caller.ts"), Some(20))
        .expect("refresh after candidate rename");
    assert!(renamed["callees"]
        .as_array()
        .expect("callees after rename")
        .is_empty());
    assert_eq!(renamed["freshness"]["relationships_rebound"], 1);

    fs::write(
        repository.path().join("src/new-target.ts"),
        "export function charge() { return 2; }\n",
    )
    .expect("replacement candidate fixture");
    let replaced = facts
        .expand("invoke", Some("src/caller.ts"), Some(20))
        .expect("refresh after candidate replacement");
    let replacement = replaced["callees"]
        .as_array()
        .expect("callees after replacement");
    assert_eq!(replacement.len(), 1);
    assert_eq!(replacement[0]["evidence"]["confidence"], "heuristic");
    assert_eq!(replacement[0]["resolution"], "unresolved_receiver");
    assert_eq!(
        replacement[0]["to"]["evidence"]["file_path"],
        "src/new-target.ts"
    );
    assert_eq!(replaced["freshness"]["relationships_rebound"], 1);
}

#[test]
fn member_call_with_no_callable_candidate_cannot_bind_to_a_same_named_variable() {
    let repository = tempdir().expect("temporary repository");
    fs::create_dir_all(repository.path().join("src")).expect("source directory");
    fs::write(
        repository.path().join("src/caller.ts"),
        "export const charge = 0;\nexport const collect = 0;\nexport function invoke(client: any) { return client.charge(); }\nexport function direct() { return collect(); }\n",
    )
    .expect("caller fixture");
    let state = repository.path().join("external.sqlite");
    let facts = CodeFacts::open(repository.path(), &state).expect("open source-backed facts");

    let cold = facts
        .expand("invoke", Some("src/caller.ts"), Some(20))
        .expect("cold member call facts");
    assert!(cold["callees"].as_array().expect("cold callees").is_empty());
    let variable_path = facts
        .path_with_files(
            "invoke",
            Some("src/caller.ts"),
            "charge",
            Some("src/caller.ts"),
            Some(20),
        )
        .expect("cold variable path");
    assert_eq!(variable_path["status"], "no_static_path");
    let direct_variable_path = facts
        .path_with_files(
            "direct",
            Some("src/caller.ts"),
            "collect",
            Some("src/caller.ts"),
            Some(20),
        )
        .expect("cold direct variable path");
    assert_eq!(direct_variable_path["status"], "no_static_path");

    fs::write(
        repository.path().join("src/target.ts"),
        "export function charge() { return 1; }\n",
    )
    .expect("callable candidate fixture");
    let incremental = facts
        .expand("invoke", Some("src/caller.ts"), Some(20))
        .expect("incremental callable candidate facts");
    assert_eq!(
        incremental["callees"][0]["evidence"]["confidence"],
        "heuristic"
    );

    fs::write(
        repository.path().join("src/target.ts"),
        "export function cost() { return 1; }\n",
    )
    .expect("remove callable candidate fixture");
    let removed = facts
        .expand("invoke", Some("src/caller.ts"), Some(20))
        .expect("incremental removal facts");
    assert!(removed["callees"]
        .as_array()
        .expect("callees after removal")
        .is_empty());
    let removed_path = facts
        .path_with_files(
            "invoke",
            Some("src/caller.ts"),
            "charge",
            Some("src/caller.ts"),
            Some(20),
        )
        .expect("removed variable path");
    assert_eq!(removed_path["status"], "no_static_path");
}

#[test]
fn ambiguous_direct_calls_stay_heuristic_without_graph_fanout() {
    let repository = tempdir().expect("temporary repository");
    fs::create_dir_all(repository.path().join("src")).expect("source directory");
    fs::write(
        repository.path().join("src/caller.ts"),
        "export function entry() { return target(); }\n",
    )
    .expect("caller fixture");
    fs::write(
        repository.path().join("src/one.ts"),
        "export function target() { return 1; }\n",
    )
    .expect("first target fixture");
    fs::write(
        repository.path().join("src/two.ts"),
        "export function target() { return 2; }\n",
    )
    .expect("second target fixture");
    let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
        .expect("open source-backed facts");

    let expanded = facts
        .expand("entry", Some("src/caller.ts"), Some(20))
        .expect("expand direct call");
    let targets = expanded["callees"]
        .as_array()
        .expect("callee facts")
        .iter()
        .filter(|callee| callee["to"]["name"] == "target")
        .collect::<Vec<_>>();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0]["evidence"]["confidence"], "heuristic");
    assert_eq!(targets[0]["resolution"], "ambiguous_name");
    let target_id = targets[0]["to"]["id"].as_str().expect("candidate id");
    let path = facts
        .path("entry", target_id, Some(20))
        .expect("confirmed path query");
    assert_eq!(path["status"], "no_static_path");

    fs::remove_file(repository.path().join("src/two.ts")).expect("remove duplicate target");
    let rebound = facts
        .expand("entry", Some("src/caller.ts"), Some(20))
        .expect("rebind direct call after duplicate removal");
    let rebound_target = rebound["callees"]
        .as_array()
        .expect("rebound callee facts")
        .iter()
        .find(|callee| callee["to"]["name"] == "target")
        .expect("unique target after removal");
    // Even a unique export remains out of scope until it is imported.
    assert_eq!(rebound_target["evidence"]["confidence"], "heuristic");
    assert_eq!(rebound_target["resolution"], "unresolved_import");
    let rebound_path = facts.path("entry", "target", Some(20)).unwrap();
    assert_eq!(rebound_path["status"], "no_static_path");
}

#[test]
fn rust_attribute_tests_appear_in_expand_related_tests() {
    let repository = tempdir().expect("temporary repository");
    fs::write(
        repository.path().join("lib.rs"),
        r#"
pub fn run_tool_call_loop() {}

mod tests {
    #[tokio::test]
    async fn exercises_loop() {
        run_tool_call_loop();
    }
}
"#,
    )
    .expect("Rust test fixture");
    let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
        .expect("open source-backed facts");

    let expanded = facts
        .expand("run_tool_call_loop", Some("lib.rs"), Some(20))
        .expect("expand production function");
    // In the original fixture a bare parent function in a child module
    // had no import (rustc E0425). Retain it as the negative control.
    assert!(
        expanded["tests"].as_array().unwrap().is_empty(),
        "{expanded}"
    );
    let file = repository.path().join("lib.rs");
    let source = fs::read_to_string(&file).unwrap();
    fs::write(
        &file,
        source.replace(
            "mod tests {",
            "mod tests {\n    use super::run_tool_call_loop;",
        ),
    )
    .unwrap();
    let expanded = facts
        .expand("run_tool_call_loop", Some("lib.rs"), Some(20))
        .unwrap();
    assert!(expanded["tests"]
        .as_array()
        .expect("related tests")
        .iter()
        .any(|test| test["name"] == "exercises_loop"));
}

#[test]
fn map_counts_and_discovery_scope_are_explicit() {
    let repository = tempdir().expect("temporary repository");
    fs::create_dir_all(repository.path().join("src")).expect("source directory");
    fs::write(
        repository.path().join("src/stats.ts"),
        r#"
export const sessionTop = 1;
export function summarizeSession() {
  const session = sessionTop;
  return session;
}
"#,
    )
    .expect("scope fixture");
    let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
        .expect("open source-backed facts");

    let map = facts.map().expect("map counts");
    assert_eq!(map["files_with_facts"], 1);
    assert_eq!(map["indexed_files"], 1);
    assert_eq!(map["files_indexed_this_refresh"], 1);
    assert_eq!(map["language_file_counts"]["typescript"], 1);
    assert!(map.get("files").is_none());
    assert!(map.get("languages").is_none());
    assert!(map.get("repository").is_none());
    assert!(
        map["language_symbol_counts"]["typescript"]
            .as_u64()
            .unwrap_or(0)
            >= 3
    );

    let top_level = facts
        .outline_with_page_scope_options(
            "src/stats.ts",
            None,
            SymbolScope::TopLevel,
            0,
            None,
            Some(20),
        )
        .expect("top-level outline");
    let all = facts
        .outline_with_page_scope_options("src/stats.ts", None, SymbolScope::All, 0, None, Some(20))
        .expect("complete outline");
    assert!(top_level["symbols"]
        .as_array()
        .expect("top-level symbols")
        .iter()
        .all(|symbol| symbol["name"] != "session"));
    assert!(all["symbols"]
        .as_array()
        .expect("all symbols")
        .iter()
        .any(|symbol| symbol["name"] == "session"));

    let search = facts
        .search_with_page_scope_options(
            "session",
            Some(NodeKind::Variable),
            None,
            SymbolScope::TopLevel,
            0,
            None,
            Some(20),
        )
        .expect("top-level variable search");
    assert!(search["results"]
        .as_array()
        .expect("top-level variable results")
        .iter()
        .all(|symbol| symbol["name"] != "session"));
}

#[test]
fn map_marks_an_invalid_source_as_partial_instead_of_fresh() {
    let repository = tempdir().expect("temporary repository");
    fs::write(repository.path().join("broken.ts"), [0xff, 0xfe, 0xfd])
        .expect("invalid UTF-8 fixture");
    let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
        .expect("open source-backed facts");

    let map = facts.map().expect("map partial source snapshot");
    assert_eq!(map["freshness"]["status"], "partial");
    assert_eq!(map["freshness"]["files_unreadable"], 1);
    assert_eq!(map["freshness"]["files_failed"], 1);
}

#[test]
fn rust_structs_are_searchable_as_structs() {
    let repository = tempdir().expect("temporary repository");
    fs::write(
        repository.path().join("lib.rs"),
        "pub struct IndexedConfig { pub port: u16 }\n",
    )
    .expect("Rust struct fixture");
    let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
        .expect("open source-backed facts");

    let structs = facts
        .search_with_page_scope_options(
            "IndexedConfig",
            Some(NodeKind::Struct),
            None,
            SymbolScope::TopLevel,
            0,
            None,
            Some(20),
        )
        .expect("search Rust struct");
    assert_eq!(structs["results"][0]["name"], "IndexedConfig");
    assert_eq!(structs["results"][0]["kind"], "struct");

    let classes = facts
        .search_with_page_scope_options(
            "IndexedConfig",
            Some(NodeKind::Class),
            None,
            SymbolScope::TopLevel,
            0,
            None,
            Some(20),
        )
        .expect("search Rust struct as class");
    assert!(classes["results"].as_array().is_some_and(Vec::is_empty));
}

#[test]
fn member_queries_rank_exact_callables_before_containers_before_pagination() {
    let repository = tempdir().expect("temporary repository");
    fs::create_dir_all(repository.path().join("src")).expect("source directory");
    fs::write(
        repository.path().join("src/router.ts"),
        "export class Router {\n    dispatch() { return 'router'; }\n}\n\nexport class OtherRouter {\n    dispatch() { return 'other'; }\n}\n\nexport function dispatch() { return 'function'; }\nexport const dispatch = 0; // Router dispatch\nexport function test_helper() { return 1; }\n",
    )
    .expect("TypeScript fixture");
    fs::write(
        repository.path().join("src/rust_router.rs"),
        "pub struct Router {}\n\nimpl Router {\n    pub fn dispatch(&self) {}\n}\n",
    )
    .expect("Rust fixture");
    fs::write(repository.path().join("README.md"), "# Router dispatch\n")
        .expect("whole-query heading fixture");
    fs::write(
        repository.path().join("src/anchored.ts"),
        "export class AnchorRouter { get_value() { return 1; } }\n",
    )
    .expect("anchored member fixture");
    fs::write(
        repository.path().join("src/unrelated.ts"),
        "export const get_value = 0;\n",
    )
    .expect("same-name anchor without container term");

    let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
        .expect("open source-backed facts");

    let member_query = facts
        .search_with_page_scope_detail_options(
            "Router dispatch",
            None,
            Some("src"),
            SymbolScope::TopLevel,
            SearchDetail::Context,
            1,
            0,
            None,
            Some(20),
        )
        .expect("member search");
    assert_eq!(member_query["results"][0]["name"], "dispatch");
    assert_eq!(member_query["results"][0]["kind"], "method");
    assert_eq!(
        member_query["context_entries"][0]["symbol"]["id"],
        member_query["results"][0]["id"]
    );
    assert!(member_query["context_entries"][0]["source"]["text"]
        .as_str()
        .expect("first member source")
        .contains("dispatch()"));
    assert!(member_query["results"]
        .as_array()
        .expect("member results")
        .iter()
        .any(|result| result["name"] == "dispatch" && result["kind"] == "variable"));

    let anchored = facts
        .search_with_options("AnchorRouter get_value", None, Some("src"), 0, Some(20))
        .expect("preserve all-kind exact anchors after callable priority");
    assert_eq!(anchored["results"][0]["name"], "get_value");
    assert_eq!(anchored["results"][0]["kind"], "method");
    assert!(anchored["results"]
        .as_array()
        .expect("anchor results")
        .iter()
        .any(|result| result["name"] == "get_value"
            && result["kind"] == "variable"
            && result["evidence"]["file_path"] == "src/unrelated.ts"));

    let method_page = facts
        .search_with_options(
            "Router dispatch",
            Some(NodeKind::Method),
            Some("src/router.ts"),
            0,
            Some(1),
        )
        .expect("filtered method page");
    assert_eq!(method_page["results"][0]["name"], "dispatch");
    assert_eq!(method_page["results"][0]["kind"], "method");
    assert_eq!(
        method_page["results"][0]["evidence"]["file_path"],
        "src/router.ts"
    );

    let struct_result = facts
        .search_with_options(
            "Router dispatch",
            Some(NodeKind::Struct),
            Some("src/rust_router.rs"),
            0,
            Some(20),
        )
        .expect("filtered struct search");
    assert_eq!(struct_result["results"][0]["name"], "Router");
    assert_eq!(struct_result["results"][0]["kind"], "struct");

    let whole_name = facts
        .search_with_options("Router dispatch", None, None, 0, Some(20))
        .expect("whole-query name search");
    assert_eq!(whole_name["results"][0]["name"], "Router dispatch");
    assert_eq!(whole_name["results"][0]["kind"], "heading");

    let explicit_container = facts
        .search_with_options("Router", None, Some("src"), 0, Some(20))
        .expect("explicit container search");
    assert_eq!(explicit_container["results"][0]["name"], "Router");
    assert!(facts
        .search_with_options("test_helper", None, Some("src"), 0, Some(20))
        .expect("single identifier search")["results"]
        .as_array()
        .expect("single identifier results")
        .iter()
        .any(|result| result["name"] == "test_helper"));

    let all_results = facts
        .search_with_options("Router dispatch", None, Some("src"), 0, Some(20))
        .expect("large member page")["results"]
        .as_array()
        .expect("large results")
        .iter()
        .map(|result| result["id"].as_str().expect("result id").to_string())
        .collect::<Vec<_>>();
    let mut paged_results = Vec::new();
    let mut cursor = None;
    loop {
        let page = facts
            .search_with_page_options(
                "Router dispatch",
                None,
                Some("src"),
                0,
                cursor.as_deref(),
                Some(1),
            )
            .expect("member cursor page");
        paged_results.extend(
            page["results"]
                .as_array()
                .expect("page results")
                .iter()
                .map(|result| result["id"].as_str().expect("page result id").to_string()),
        );
        cursor = page["next_cursor"].as_str().map(str::to_string);
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(paged_results, all_results);
    let unique_ids = paged_results
        .iter()
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(unique_ids.len(), paged_results.len());
}

#[test]
fn markdown_sections_hierarchy_and_local_anchor_links_are_source_backed() {
    let repository = tempdir().expect("temporary repository");
    fs::write(
        repository.path().join("README.md"),
        "# Overview\nIntro text.\n## Install\nInstall text. [Back](#overview)\n```md\n[Ignored](#overview)\n```\n# Finish\nDone.\n",
    )
    .expect("Markdown fixture");
    let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
        .expect("open source-backed facts");

    let outline = facts
        .outline("README.md", Some(20))
        .expect("Markdown outline");
    assert!(outline["symbols"]
        .as_array()
        .expect("heading facts")
        .iter()
        .any(|heading| heading["qualified_name"] == "Overview > Install"));

    let expanded = facts
        .expand("Install", Some("README.md"), Some(20))
        .expect("expand Markdown section");
    assert_eq!(expanded["section"]["start_line"], 3);
    assert_eq!(expanded["section"]["end_line"], 7);
    assert!(expanded["section"]["content"]
        .as_str()
        .expect("section content")
        .contains("Install text."));
    assert!(expanded["references"]["outbound"]
        .as_array()
        .expect("local anchor references")
        .iter()
        .any(|reference| reference["to"]["name"] == "Overview"));
}

#[test]
fn search_context_prioritizes_identifier_anchors_and_returns_bounded_static_context() {
    let repository = tempdir().expect("temporary repository");
    fs::create_dir_all(repository.path().join("src")).expect("source directory");
    let source = format!(
        "export function ProviderAdapter() {{\n    // {}\n    return helper();\n}}\n\nexport function entry() {{ return ProviderAdapter(); }}\n\nexport function helper() {{ return 1; }}\n",
        "x".repeat(5_000)
    );
    fs::write(repository.path().join("src/providers.ts"), &source)
        .expect("TypeScript source fixture");
    fs::write(
        repository.path().join("GUIDE.md"),
        "# ProviderAdapter lifecycle notes guide\n",
    )
    .expect("Markdown FTS fixture");
    let facts = CodeFacts::open(repository.path(), repository.path().join("external.sqlite"))
        .expect("open source-backed facts");

    let compact = facts
        .search("ProviderAdapter lifecycle notes", Some(10))
        .expect("compact search");
    assert_eq!(compact["results"][0]["name"], "ProviderAdapter");
    assert!(
        compact.get("context_entries").is_none(),
        "the default result shape must remain compact"
    );

    let contextual = facts
        .search_with_page_scope_detail_options(
            "ProviderAdapter lifecycle notes",
            None,
            None,
            SymbolScope::TopLevel,
            SearchDetail::Context,
            1,
            0,
            None,
            Some(10),
        )
        .expect("context search");
    let results = contextual["results"]
        .as_array()
        .expect("homogeneous results");
    assert_eq!(results[0]["name"], "ProviderAdapter");
    assert!(results.len() > 1, "the Markdown FTS candidate is retained");
    assert!(results.iter().all(|result| result.get("source").is_none()));

    let context = &contextual["context_entries"][0];
    assert_eq!(context["symbol"]["id"], results[0]["id"]);
    assert_eq!(context["source"]["status"], "ok");
    assert!(context["source"]["text"]
        .as_str()
        .expect("source excerpt")
        .contains("export function ProviderAdapter"));
    assert_eq!(context["source"]["truncated"], true);
    assert!(
        context["source"]["byte_length"]
            .as_u64()
            .expect("source byte length")
            <= 4 * 1024
    );
    assert_eq!(
        context["symbol"]["evidence"]["source_hash"],
        hex::encode(Sha256::digest(source.as_bytes()))
    );
    assert!(context["callers"]
        .as_array()
        .expect("static callers")
        .iter()
        .any(|relationship| relationship["from"]["name"] == "entry"));
    assert!(context["callees"]
        .as_array()
        .expect("static callees")
        .iter()
        .any(|relationship| relationship["to"]["name"] == "helper"));
    assert_eq!(contextual["context_bounded_by"]["entries"], 1);
    assert_eq!(contextual["context_entries_truncated"], true);
    assert_eq!(
        contextual["context_bounded_by"]["source_bytes_per_entry"],
        4 * 1024
    );

    let expanded = facts
        .expand("ProviderAdapter", Some("src/providers.ts"), Some(10))
        .expect("expand enriched definition");
    assert_eq!(expanded["source"]["status"], "ok");
    assert_eq!(expanded["source"]["truncated"], true);
    assert!(
        expanded["source"]["byte_length"]
            .as_u64()
            .expect("bounded expand source")
            <= 4 * 1024
    );
    assert!(expanded["callers"]
        .as_array()
        .expect("expand callers")
        .iter()
        .any(|relationship| relationship["from"]["name"] == "entry"));
    assert!(expanded["callees"]
        .as_array()
        .expect("expand callees")
        .iter()
        .any(|relationship| relationship["to"]["name"] == "helper"));
}

#[test]
fn rootless_mcp_requires_a_tool_root_but_state_requires_a_default_root() {
    let rootless = Command::new(env!("CARGO_BIN_EXE_codefacts"))
        .arg("mcp")
        .output()
        .expect("run rootless codefacts");
    assert!(rootless.status.success());

    let output = Command::new(env!("CARGO_BIN_EXE_codefacts"))
        .args(["mcp", "--state", "external.sqlite"])
        .output()
        .expect("run rootless codefacts with state");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--state requires --root"));
}
