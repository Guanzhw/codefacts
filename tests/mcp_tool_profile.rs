use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

fn run_server(profile: Option<&str>, requests: Vec<Value>) -> Vec<Value> {
    let state = tempdir().expect("external state");
    let mut command = Command::new(env!("CARGO_BIN_EXE_codefacts"));
    command
        .args(["mcp", "--lsp", "off"])
        .env("CODEFACTS_STATE_DIR", state.path());
    if let Some(profile) = profile {
        command.args(["--tools", profile]);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start MCP server");
    let mut input = child.stdin.take().expect("server stdin");
    for request in requests {
        writeln!(input, "{request}").expect("write request");
    }
    drop(input);
    let output = child.wait_with_output().expect("finish MCP server");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    String::from_utf8(output.stdout)
        .expect("UTF-8 protocol output")
        .lines()
        .map(|line| serde_json::from_str(line).expect("JSON response"))
        .collect()
}

fn request(id: usize, method: &str, mut params: Value, modern: bool) -> Value {
    if modern {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {}
        });
    }
    json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params})
}

#[test]
fn impact_is_source_backed_and_reports_cutoffs_in_both_protocol_eras() {
    let repository = tempdir().unwrap();
    fs::write(
        repository.path().join("fixture.go"),
        "package fixture\nfunc sink() {}\nfunc middle() { sink() }\nfunc entry() { middle() }\n",
    )
    .unwrap();
    fs::write(
        repository.path().join("fixture_test.go"),
        "package fixture\nfunc TestEntry() { entry() }\n",
    )
    .unwrap();
    for modern in [false, true] {
        for format in ["full", "compact", "markdown"] {
            let responses = run_server(
                None,
                vec![
                    request(
                        1,
                        "tools/call",
                        json!({"name":"impact","arguments":{"repository_root":repository.path(),"symbol":"sink","format":format,"max_depth":3}}),
                        modern,
                    ),
                    request(
                        2,
                        "tools/call",
                        json!({"name":"impact","arguments":{"repository_root":repository.path(),"symbol":"sink","format":"full","max_depth":1}}),
                        modern,
                    ),
                    request(
                        3,
                        "tools/call",
                        json!({"name":"impact","arguments":{"repository_root":repository.path(),"symbol":"sink","max_depth":11}}),
                        modern,
                    ),
                ],
            );
            let result = &responses[0]["result"];
            assert_eq!(result["isError"], false);
            if modern {
                assert_eq!(result["resultType"], "complete");
            }
            let text = result["content"][0]["text"].as_str().unwrap();
            assert!(text.contains("TestEntry"));
            if format == "markdown" {
                assert!(result.get("structuredContent").is_none());
                for fact in [
                    "direction",
                    "reverse",
                    "parent",
                    "witness",
                    "fixture.go:3",
                    "test_associated",
                    "affected_entries",
                ] {
                    assert!(text.contains(fact), "missing {fact}: {text}");
                }
            } else {
                let facts = &result["structuredContent"];
                assert_eq!(facts["affected"].as_array().unwrap().len(), 3);
                assert_eq!(facts["tests"][0]["symbol"]["name"], "TestEntry");
                assert_eq!(facts["traversal"]["exhausted"], true);
                assert_eq!(facts["affected"][0]["witness"]["from"]["name"], "middle");
                assert_eq!(facts["affected"][0]["witness"]["to"]["name"], "sink");
                assert_eq!(facts, &serde_json::from_str::<Value>(text).unwrap());
                if format == "compact" {
                    assert!(facts["source_hashes"]["fixture.go"].is_string());
                }
            }
            let bounded = &responses[1]["result"]["structuredContent"];
            assert_eq!(bounded["affected"].as_array().unwrap().len(), 1);
            assert_eq!(bounded["traversal"]["depth_limit_reached"], true);
            assert_eq!(bounded["truncated"], true);
            assert_eq!(responses[2]["result"]["isError"], true);
        }
    }
}

#[test]
fn profiles_control_catalog_and_calls_in_both_protocol_eras() {
    let repository = tempdir().expect("repository");
    fs::write(repository.path().join("README.md"), "# Profile fixture\n").unwrap();
    fs::write(
        repository.path().join("fixture.go"),
        "package fixture\nfunc sink() {}\nfunc entry() { sink() }\n",
    )
    .unwrap();
    let tools = [
        "explore", "impact", "map", "search", "outline", "expand", "path",
    ];
    for modern in [false, true] {
        for profile in [None, Some("default"), Some("all"), Some("explore")] {
            let expected: &[&str] = match profile {
                Some("all") => &tools,
                Some("explore") => &["explore"],
                _ => &["explore", "impact", "expand"],
            };
            let mut requests = vec![request(1, "tools/list", json!({}), modern)];
            for name in tools.iter().copied().chain(["invented"]) {
                // A rootless request makes it observable that hidden tools are
                // rejected before repository selection or argument parsing.
                requests.push(request(
                    requests.len() + 1,
                    "tools/call",
                    json!({"name":name, "arguments":{}}),
                    modern,
                ));
            }
            for name in expected {
                let mut arguments = match *name {
                    "explore" => json!({"file_path":"README.md"}),
                    "impact" | "expand" => json!({"symbol":"sink","format":"full"}),
                    "map" => json!({"format":"full"}),
                    "search" => json!({"query":"sink","format":"full"}),
                    "outline" => json!({"file_path":"fixture.go","format":"full"}),
                    "path" => json!({"from":"entry","to":"sink","format":"full"}),
                    _ => unreachable!(),
                };
                arguments["repository_root"] = json!(repository.path());
                requests.push(request(
                    requests.len() + 1,
                    "tools/call",
                    json!({"name":name,"arguments":arguments}),
                    modern,
                ));
            }
            let responses = run_server(profile, requests);
            assert_eq!(responses.len(), tools.len() + 2 + expected.len());
            let names: Vec<_> = responses[0]["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect();
            assert_eq!(names, expected);
            assert_eq!(responses[0]["result"]["ttlMs"], 0);
            assert_eq!(responses[0]["result"]["cacheScope"], "private");
            for tool in responses[0]["result"]["tools"].as_array().unwrap() {
                assert!(tool["inputSchema"]["required"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("repository_root")));
                assert_eq!(tool["annotations"]["readOnlyHint"], true);
                assert_eq!(tool["annotations"]["destructiveHint"], false);
            }
            for (index, name) in tools.iter().copied().chain(["invented"]).enumerate() {
                let result = &responses[index + 1]["result"];
                assert_eq!(result["isError"], true);
                let text = result["content"][0]["text"].as_str().unwrap();
                if !expected.contains(&name) {
                    assert!(text.contains(&format!("unknown tool '{name}'")), "{text}");
                    assert!(text.ends_with(&expected.join(", ")), "{text}");
                } else {
                    assert!(text.contains("'repository_root' is required"), "{text}");
                }
                if modern {
                    assert_eq!(result["resultType"], "complete");
                }
            }
            for (name, response) in expected.iter().zip(&responses[tools.len() + 2..]) {
                let result = &response["result"];
                assert_eq!(result["isError"], false, "{name}: {result}");
                if modern {
                    assert_eq!(result["resultType"], "complete");
                }
                if *name == "explore" {
                    assert!(result.get("structuredContent").is_none());
                    assert!(result["content"][0]["text"]
                        .as_str()
                        .unwrap()
                        .contains("# Profile fixture"));
                } else {
                    let facts = &result["structuredContent"];
                    assert_eq!(facts["freshness"]["status"], "fresh");
                    assert_eq!(
                        fs::canonicalize(facts["freshness"]["repository_root"].as_str().unwrap())
                            .unwrap(),
                        repository.path().canonicalize().unwrap()
                    );
                    match *name {
                        "impact" => assert_eq!(facts["affected"][0]["symbol"]["name"], "entry"),
                        "expand" => assert_eq!(facts["callers"][0]["from"]["name"], "entry"),
                        "path" => assert_eq!(facts["status"], "ok"),
                        _ => {}
                    }
                }
            }
        }
    }
}

#[test]
fn tool_profile_argument_rejects_invalid_and_missing_values() {
    for value in [Some("exact"), Some(""), None] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_codefacts"));
        command.args(["mcp", "--tools"]);
        if let Some(value) = value {
            command.arg(value);
        }
        let output = command.output().expect("run invalid command");
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        let message = String::from_utf8_lossy(&output.stderr);
        assert!(
            message.contains(if value.is_some() {
                "--tools must be 'default', 'all' or 'explore'"
            } else {
                "--tools requires default, all or explore"
            }),
            "{message}"
        );
    }
}

#[test]
fn batch_source_reads_pass_ranges_through_both_protocol_eras() {
    let repository = tempdir().expect("repository");
    fs::create_dir(repository.path().join("src")).unwrap();
    fs::write(
        repository.path().join("src/lib.rs"),
        "// outside-before\npub fn chosen() {}\n// outside-after\n",
    )
    .unwrap();
    fs::write(
        repository.path().join("README.md"),
        "# Outside\n\nSelected documentation\n",
    )
    .unwrap();
    fs::write(
        repository.path().join("package.json"),
        "{\"name\":\"read-manifest\"}\n",
    )
    .unwrap();
    fs::write(
        repository.path().join("Cargo.toml"),
        "[package]\nname = \"read-manifest\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    for modern in [false, true] {
        let responses = run_server(
            Some("explore"),
            vec![
                request(1, "tools/list", json!({}), modern),
                request(
                    2,
                    "tools/call",
                    json!({"name":"explore", "arguments":{
                        "repository_root":repository.path(), "reads":[
                            {"file_path":"src/lib.rs", "start_line":2, "end_line":2},
                            {"file_path":"README.md", "start_line":3, "end_line":3},
                            {"file_path":"package.json"},
                            {"file_path":"Cargo.toml", "start_line":2, "end_line":2}
                        ], "max_bytes":4000
                    }}),
                    modern,
                ),
                request(
                    3,
                    "tools/call",
                    json!({"name":"explore", "arguments":{
                        "repository_root":repository.path(), "reads":[{"file_path":3}]
                    }}),
                    modern,
                ),
                request(
                    4,
                    "tools/call",
                    json!({"name":"explore", "arguments":{
                        "repository_root":repository.path(), "reads":[{"file_path":"src/lib.rs", "start_line":4294967296_u64}]
                    }}),
                    modern,
                ),
            ],
        );
        let schema = &responses[0]["result"]["tools"][0]["inputSchema"]["properties"]["reads"];
        assert_eq!(schema["maxItems"], 8);
        assert_eq!(schema["items"]["additionalProperties"], false);
        assert_eq!(responses[1]["result"]["isError"], false, "{}", responses[1]);
        let text = responses[1]["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(text.contains("pub fn chosen() {}"), "{text}");
        assert!(text.contains("Selected documentation"), "{text}");
        assert!(text.contains("1: {\"name\":\"read-manifest\"}"), "{text}");
        assert!(text.contains("2: name = \"read-manifest\""), "{text}");
        assert!(!text.contains("outside-before"), "{text}");
        assert!(!text.contains("outside-after"), "{text}");
        assert!(!text.contains("# Outside"), "{text}");
        for response in &responses[2..] {
            assert_eq!(response["result"]["isError"], true);
            assert!(response["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("invalid reads:"));
        }
    }
}

#[test]
fn literal_route_lookup_is_optional_and_preserves_lexical_search() {
    let repo = tempdir().unwrap();
    fs::write(repo.path().join("views.py"),"from flask import Flask\nsite = Flask(__name__)\n@site.route('/ping')\ndef pong(): return 1\n").unwrap();
    fs::write(
        repo.path().join("test_site.py"),
        "def test_ping(client):\n    client.get('/ping')\n",
    )
    .unwrap();
    for modern in [false, true] {
        let mut req = vec![request(1, "tools/list", json!({}), modern)];
        for mut arg in [
            json!({"route":"GET /ping"}),
            json!({"route":"GET /ping","query":"GET /ping"}),
            json!({"query":"GET /ping"}),
            json!({"query":"POST /ping"}),
            json!({"route":"POST /ping"}),
        ] {
            arg["repository_root"] = json!(repo.path());
            req.push(request(
                req.len() + 1,
                "tools/call",
                json!({"name":"explore","arguments":arg}),
                modern,
            ));
        }
        let res = run_server(Some("explore"), req);
        let prop = &res[0]["result"]["tools"][0]["inputSchema"]["properties"]["route"];
        assert_eq!(prop["type"], "string");
        let text = |i: usize| res[i]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text(1).contains("handler pong at views.py:4")
                && text(1).contains("test_site.py:2")
                && text(1).contains("test_ping"),
            "{}",
            text(1)
        );
        assert_eq!(res[2]["result"]["isError"], true);
        assert!(
            text(3).contains("handler pong at views.py:4")
                && text(3).contains("Lexical candidates"),
            "{}",
            text(3)
        );
        assert!(
            !text(4).contains("declared POST") && text(4).contains("Lexical candidates"),
            "{}",
            text(4)
        );
        assert!(text(5).contains("Declarations shown 0"));
    }
}

#[test]
fn eof_ranges_preserve_available_batch_evidence_in_both_protocol_eras() {
    let repository = tempdir().expect("repository");
    let source = "// before\npub fn chosen() {}\n// last\n";
    fs::write(repository.path().join("lib.rs"), source).unwrap();
    fs::write(repository.path().join("README.md"), "# Fixture\nEvidence\n").unwrap();
    fs::write(
        repository.path().join("fixture.json"),
        "{\"fixture_payload\":true}\n",
    )
    .unwrap();
    for modern in [false, true] {
        let cases = [
            json!([
                {"file_path":"lib.rs", "start_line":4, "end_line":8},
                {"file_path":"fixture.json", "start_line":1, "end_line":1},
                {"file_path":"lib.rs", "start_line":2, "end_line":8},
                {"file_path":"lib.rs", "start_line":3, "end_line":3},
                {"file_path":"README.md", "start_line":2, "end_line":2}
            ]),
            json!([{"file_path":"lib.rs", "start_line":4}]),
            json!([{"file_path":"lib.rs", "start_line":3, "end_line":3}]),
            json!([{"file_path":"lib.rs", "start_line":3, "end_line":2}]),
            json!([{"file_path":"lib.rs", "start_line":0, "end_line":8}]),
            json!([{"file_path":"../outside.rs", "start_line":1, "end_line":8}]),
            json!([{"file_path":"missing.rs", "start_line":1, "end_line":8}]),
            json!([{"file_path":"fixture.json"}]),
            json!([{"file_path":"fixture.json"}, {"file_path":"missing.json"}]),
            json!([{"file_path":"lib.rs"}, {"file_path":"fixture.json", "start_line":2, "end_line":1}]),
            json!([{"file_path":"lib.rs"}, {"file_path":"package.json"}]),
        ];
        let responses = run_server(
            Some("explore"),
            cases
                .into_iter()
                .enumerate()
                .map(|(index, reads)| {
                    request(
                        index + 1,
                        "tools/call",
                        json!({"name":"explore", "arguments":{
                            "repository_root":repository.path(), "reads":reads, "max_bytes":2000
                        }}),
                        modern,
                    )
                })
                .collect(),
        );
        let text = responses[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert_eq!(responses[0]["result"]["isError"], false, "{text}");
        assert!(
            text.contains("start_line 4 is past EOF 3; requested range unavailable"),
            "{text}"
        );
        assert!(
            text.contains("requested end_line 8 clipped to EOF 3; available range 2-3"),
            "{text}"
        );
        assert!(text.contains("lib.rs:2-3"), "{text}");
        assert!(text.contains("2: pub fn chosen() {}\n3: // last"), "{text}");
        assert!(text.contains("2: Evidence"), "{text}");
        assert_eq!(text.matches("3: // last").count(), 1, "{text}");
        assert!(
            text.find("2: pub fn chosen() {}").unwrap() < text.find("2: Evidence").unwrap(),
            "{text}"
        );
        assert!(
            text.contains("5 requested; 3 verified ranges; unavailable indexes: [0, 1]"),
            "{text}"
        );
        assert!(
            text.contains("reads[1].file_path (\"fixture.json\")"),
            "{text}"
        );
        assert!(
            text.contains("must name indexed source or a package manifest"),
            "{text}"
        );
        assert!(!text.contains("fixture_payload"), "{text}");
        let result = &responses[0]["result"];
        assert_eq!(result["content"].as_array().unwrap().len(), 1);
        assert_eq!(result["content"][0]["type"], "text");
        assert!(result.get("structuredContent").is_none());
        if modern {
            assert_eq!(result["resultType"], "complete");
        }
        assert!(
            !text.contains(&hex::encode(Sha256::digest(source.as_bytes()))),
            "{text}"
        );
        assert!(!text.contains("1: // before"), "{text}");
        assert!(!text.contains("4: "), "{text}");
        assert!(text.len() <= 2000, "{}", text.len());
        assert_eq!(responses[1]["result"]["isError"], true);
        assert!(responses[1]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("no readable source ranges: lib.rs: start_line 4 is past EOF 3"));
        let exact = responses[2]["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert_eq!(responses[2]["result"]["isError"], false, "{exact}");
        assert!(exact.contains("lib.rs:3-3"));
        assert!(exact.contains("3: // last"));
        assert!(!exact.contains("EOF notes"));
        for response in &responses[3..] {
            assert_eq!(response["result"]["isError"], true, "{response}");
        }
    }
}
#[test]
fn impact_review_cursor_round_trips_in_both_protocol_eras() {
    let root = tempdir().unwrap();
    fs::write(root.path().join("busy.ts"), "class X {\n push(){}\n read(k:string){this[k]=f; this.push(); this.push(); this.push();}\n}").unwrap();
    for modern in [true, false] {
        let call = |id: usize, fmt: &str, cursor: Option<&str>| {
            let mut args =
                json!({"repository_root":root.path(),"symbol":"push","format":fmt,"limit":2});
            if let Some(c) = cursor {
                args["cursor"] = json!(c);
            }
            request(
                id,
                "tools/call",
                json!({"name":"impact","arguments":args}),
                modern,
            )
        };
        let initial = run_server(
            None,
            vec![
                request(1, "tools/list", json!({}), modern),
                call(2, "full", None),
                call(3, "markdown", None),
            ],
        );
        let menu = initial[0]["result"]["tools"].as_array().unwrap();
        let impact = menu.iter().find(|r| r["name"] == "impact").unwrap();
        assert_eq!(
            impact["inputSchema"]["properties"]["cursor"]["type"],
            "string"
        );
        let first = &initial[1]["result"]["structuredContent"]["review"];
        assert_eq!(first["truncated"], true, "{first}");
        let next = first["next_cursor"].as_str().unwrap();
        let md = initial[2]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(md.contains(next) && md.contains("next_cursor"), "{md}");
        let second = run_server(
            None,
            vec![
                call(1, "full", Some(next)),
                call(2, "compact", Some(next)),
                call(3, "markdown", Some(next)),
                call(4, "compact", Some("bad")),
            ],
        );
        for x in &second[..2] {
            let doc = &x["result"]["structuredContent"];
            assert_eq!(doc["section"], "review", "{x}");
            assert!(doc.get("traversal").is_none());
            assert_eq!(doc["review"]["truncated"], false);
            assert_eq!(doc["review"]["sites"].as_array().unwrap().len(), 1);
            assert_eq!(
                doc["review"]["sites"][0]["evidence"]["confidence"],
                "conditional"
            );
        }
        let md = second[2]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            md.contains("conditional") && md.contains("review") && !md.contains("affected"),
            "{md}"
        );
        assert!(second[3].get("error").is_some() || second[3]["result"]["isError"] == true);
    }
}

#[test]
fn definition_line_schema_and_runtime_require_file_in_both_protocols() {
    let root = tempdir().unwrap();
    fs::write(root.path().join("a.rs"), "fn run() {}\n").unwrap();
    for modern in [false, true] {
        for tool in ["expand", "impact"] {
            let mut requests = vec![request(1, "tools/list", json!({}), modern)];
            for (i, mut args) in [
                json!({"line":1}),
                json!({"file_path":"a.rs","line":0}),
                json!({"file_path":"a.rs","line":4294967296_u64}),
                json!({"file_path":"a.rs","line":-1}),
                json!({"file_path":"a.rs","line":"1"}),
                json!({"file_path":"../a.rs","line":1}),
                json!({"file_path":"a.rs","line":1,"format":"compact"}),
                json!({"file_path":"a.rs","line":1,"format":"markdown"}),
            ]
            .into_iter()
            .enumerate()
            {
                args["repository_root"] = json!(root.path());
                args["symbol"] = json!("run");
                requests.push(request(
                    i + 2,
                    "tools/call",
                    json!({"name":tool,"arguments":args}),
                    modern,
                ));
            }
            let out = run_server(None, requests);
            let schema = &out[0]["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|x| x["name"] == tool)
                .unwrap()["inputSchema"];
            assert_eq!(schema["properties"]["line"]["minimum"], 1);
            if tool == "impact" {
                assert_eq!(
                    schema["dependentRequired"]["line"],
                    json!(["file_path", "symbol"])
                );
                assert_eq!(schema["dependentRequired"]["detail"], json!(["symbol"]));
                assert_eq!(
                    schema["properties"]["detail"]["enum"],
                    json!(["facts", "context", "test_paths"])
                );
                assert_eq!(
                    schema["dependentSchemas"]["detail"]["if"]["properties"]["detail"]["const"],
                    "test_paths"
                );
                assert_eq!(
                    schema["dependentSchemas"]["detail"]["then"]["properties"]["cursor"],
                    false
                );
                assert!(schema.get("anyOf").is_none());
                assert_eq!(schema["properties"]["limit"]["maximum"], 250);
                assert_eq!(schema["properties"]["test_listing"]["type"], "boolean");
                assert_eq!(
                    schema["dependentSchemas"]["symbol"]["properties"]["test_listing"],
                    false
                );
                assert_eq!(
                    schema["dependentSchemas"]["symbol"]["properties"]["limit"]["maximum"],
                    50
                );
                assert_eq!(schema["if"], json!({"required":["file_path"]}));
                assert_eq!(schema["else"]["if"], json!({"required":["file_paths"]}));
                assert_eq!(
                    schema["else"]["else"]["if"],
                    json!({"required":["changes"]})
                );
                assert_eq!(
                    schema["else"]["else"]["else"],
                    json!({"required":["symbol"]})
                );
                assert_eq!(
                    schema["dependentRequired"]["path_prefix"],
                    json!(["changes"])
                );
                assert_eq!(schema["properties"]["file_paths"]["maxItems"], 32);
                assert_eq!(
                    schema["dependentSchemas"]["changes"]["properties"]["file_paths"],
                    false
                );
                assert_eq!(schema["required"], json!(["repository_root"]));
            } else {
                assert_eq!(schema["dependentRequired"]["line"], json!(["file_path"]));
            }
            for x in &out[1..7] {
                assert_eq!(x["result"]["isError"], true, "{x}");
            }
            for x in &out[7..] {
                assert_eq!(x["result"]["isError"], false, "{x}");
                assert!(x["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("a.rs"));
            }
        }
    }
}

#[test]
fn checked_callees_preserves_ambiguous_functions_and_enforces_the_contract() {
    let repo = tempdir().unwrap();
    fs::write(repo.path().join("example.ts"),"class Task {\n run(){ const run = 1; return this.work() + run }\n work(){return 0}\n static start(){}\n start() { return this.work() }\n}\n").unwrap();
    fs::write(
        repo.path().join("other.ts"),
        "class Elsewhere { start(){} }\n",
    )
    .unwrap();
    for modern in [false, true] {
        let mut req = vec![request(1, "tools/list", json!({}), modern)];
        let base = json!({"symbol":"run","file_path":"example.ts","repository_root":repo.path(),"format":"full","section":"checked_callees"});
        for patch in [
            json!({}),
            json!({"symbol":"start"}),
            json!({"symbol":"start","line":5}),
            json!({"section":"callees"}),
            json!({"symbol":"method:example.ts:run:2","file_path":"other.ts"}),
            json!({"line":99}),
            json!({"to":"work"}),
            json!({"to_line":5}),
            json!({"to_file_path":"other.ts"}),
            json!({"limit":51}),
            json!({"cursor":"c"}),
            json!({"cursor":null}),
        ] {
            let mut a = base.clone();
            a.as_object_mut()
                .unwrap()
                .extend(patch.as_object().unwrap().clone());
            req.push(request(
                req.len() + 1,
                "tools/call",
                json!({"name":"expand","arguments":a}),
                modern,
            ));
        }
        let replies = run_server(None, req);
        let menu = replies[0]["result"]["tools"].as_array().unwrap();
        assert_eq!(menu.len(), 3);
        let schema = &menu.iter().find(|v| v["name"] == "expand").unwrap()["inputSchema"];
        assert!(schema["properties"]["section"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("checked_callees")));
        assert_eq!(
            schema["dependentSchemas"]["section"]["then"]["properties"]["cursor"],
            false
        );
        let body = |i: usize| &replies[i]["result"]["structuredContent"];
        assert_eq!(
            body(1)["definition"]["qualified_name"],
            "Task.run",
            "{:?}",
            body(1)
        );
        assert_eq!(body(2)["status"], "ambiguous");
        assert_eq!(body(3)["definition"]["evidence"]["start_line"], 5);
        assert_eq!(body(4)["status"], "ambiguous");
        assert_eq!(body(5)["status"], "not_found");
        assert_eq!(body(6)["status"], "not_found");
        for reply in &replies[7..] {
            assert_eq!(reply["result"]["isError"], true, "{reply}");
        }
    }
}

#[test]
fn checked_callee_bounds_and_unavailable_source_are_explicit() {
    let repo = tempdir().unwrap();
    let mut text = String::from("def step(): return 1\ndef begin():\n");
    for _ in 0..71 {
        text += &format!("    step() # {}\n", "x".repeat(280));
    }
    fs::write(repo.path().join("a.py"), text).unwrap();
    let run = || {
        let req=["full","compact","markdown"].iter().enumerate().map(|(i,fmt)|request(i+1,"tools/call",json!({"name":"expand","arguments":{"repository_root":repo.path(),"symbol":"begin","file_path":"a.py","section":"checked_callees","limit":50,"format":fmt}}),true)).collect();
        run_server(None, req)
    };
    let replies = run();
    let full = &replies[0]["result"]["structuredContent"];
    assert_eq!(full["callees"].as_array().unwrap().len(), 50);
    assert_eq!(full["verified_count"], 71);
    assert_eq!(full["truncated"], true);
    for r in &replies[1..] {
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.len() <= 16384 && text.contains("truncated") && text.contains("step"),
            "{text}"
        );
    }
    fs::write(repo.path().join("invalid.py"), [0xff]).unwrap();
    let bad = run();
    let full = &bad[0]["result"]["structuredContent"];
    assert_eq!(full["freshness"]["status"], "partial");
    assert!(
        full["callees"].as_array().is_none_or(|v| v.is_empty()),
        "{full}"
    );
}

#[test]
fn default_expand_traces_calls_without_following_names_or_selecting_an_ambiguous_endpoint() {
    let repo = tempdir().unwrap();
    fs::write(
        repo.path().join("a.go"),
        "package demo\nfunc Entry() { step() }\nfunc step(){ var c Client; c.Send() }\n",
    )
    .unwrap();
    fs::write(repo.path().join("b.go"),"package demo\ntype Client struct{}\ntype Other struct{}\nfunc (Client) Send() {}\nfunc (Other) Send() {}\n").unwrap();
    for modern in [false, true] {
        let mut req = vec![request(1, "tools/list", json!({}), modern)];
        let base = json!({"symbol":"Entry","file_path":"a.go","line":2,"to":"Send","to_file_path":"b.go","to_line":4,"format":"full","repository_root":repo.path()});
        for patch in [
            json!({}),
            json!({"to_line":5}),
            json!({"to_line":null}),
            json!({"to_line":1}),
            json!({"limit":2}),
            json!({"format":"markdown"}),
            json!({"format":"compact"}),
            json!({"to_file_path":null}),
            json!({"section":"callers"}),
            json!({"cursor":"old"}),
            json!({"to":null}),
            json!({"to_line":0}),
            json!({"to_line":4294967296u64}),
            json!({"to":"Entry","to_file_path":"a.go","to_line":2}),
            json!({"symbol":"Send","file_path":"b.go","line":null}),
            json!({"symbol":"function:a.go:Entry:2","line":null,"file_path":"b.go"}),
            json!({"to_line":null,"to":"method:b.go:Send:4"}),
        ] {
            let mut a = base.clone();
            for (k, v) in patch.as_object().unwrap() {
                if v.is_null() {
                    a.as_object_mut().unwrap().remove(k);
                } else {
                    a[k] = v.clone();
                }
            }
            req.push(request(
                req.len() + 1,
                "tools/call",
                json!({"name":"expand","arguments":a}),
                modern,
            ));
        }
        let z = run_server(None, req);
        let tool = z[0]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == "expand")
            .unwrap();
        assert_eq!(tool["inputSchema"]["properties"]["to"]["type"], "string");
        assert_eq!(
            tool["inputSchema"]["dependentRequired"]["to_line"],
            json!(["to", "to_file_path"])
        );
        let replies = &z[1..];
        let body = |i: usize| &replies[i]["result"]["structuredContent"];
        let p = body(0);
        assert_eq!(p["status"], "ok", "{p}");
        assert_eq!(p["path"][2]["name"], "Send");
        assert_eq!(p["path"][2]["evidence"]["start_line"], 4);
        for (i, line) in [2, 3].into_iter().enumerate() {
            let e = &p["relationships"][i];
            assert_eq!(e["evidence"]["start_line"], line);
            assert_eq!(e["evidence"]["file_path"], "a.go");
            assert_eq!(e["evidence"]["confidence"], "static");
            assert!(e["evidence"]["source_hash"].is_string());
        }
        assert!(p["relationships"][1]["receiver_binding"].is_string());
        assert_eq!(body(1)["status"], "no_static_path");
        assert_eq!(body(1)["search_limited"], false);
        assert_eq!(body(2)["status"], "ambiguous");
        assert_eq!(body(2)["parameter"], "to");
        assert_eq!(body(2)["matches"].as_array().unwrap().len(), 2);
        assert_eq!(body(3)["status"], "not_found");
        assert_eq!(body(4)["status"], "path_too_long");
        assert_eq!(body(4)["path_length"], 3);
        let md = replies[5]["result"]["content"][0]["text"].as_str().unwrap();
        for token in ["Send", "a.go:3", "receiver_binding", "hop"] {
            assert!(md.contains(token), "{md}");
        }
        assert_eq!(body(6)["relationships"].as_array().unwrap().len(), 2);
        assert!(md.len() <= 16384);
        for p in &replies[7..13] {
            assert_eq!(p["result"]["isError"], true, "{p}");
        }
        assert_eq!(body(13)["path"].as_array().unwrap().len(), 1);
        assert_eq!(body(14)["parameter"], "symbol");
        assert_eq!(body(15)["status"], "not_found");
        assert_eq!(body(16)["status"], "ok");
    }
}

// Use the public entry point with no server root. Expose no extra tool.
#[test]
fn ambiguous_native_calls_keep_both_sides_and_limits_in_every_format() {
    for (file,source,ids,targets) in [
        ("x.rs","struct A;\nimpl A {\nfn run(&self){ self.step(); }\nfn step(&self){}\n}\nstruct B;\nimpl B {\nfn run(&self){ self.step(); }\nfn step(&self){}\n}\n",[3,8],[4,9]),
        ("x.go","package task\ntype A struct{}\nfunc(a A) run(){ a.step() }\nfunc(a A) step() {}\ntype B struct{}\nfunc(b B) run(){ b.step() }\nfunc(b B) step() {}\n",[3,6],[4,7])
    ]{
        let repo=tempdir().unwrap();
        fs::write(repo.path().join(file),source).unwrap();
        let callers=ids.map(|l|format!("method:{file}:run:{l}"));
        let targets=targets.map(|l|format!("method:{file}:step:{l}"));
        for section in ["callees","checked_callees"] {
        let ask=|i,format:&str,symbol:&str,limit|request(i,"tools/call",json!({"name":"expand","arguments":{"section":section,"repository_root":repo.path(),"file_path":file,"symbol":symbol,"format":format,"limit":limit}}),true);
        let replies=run_server(None,vec![ask(1,"full","run",10),ask(2,"compact","run",10),ask(3,"markdown","run",10),ask(4,"full","run",1),ask(5,"full",&callers[1],10)]);
        assert_eq!(replies.len(),5);
        for reply in &replies[..3]{
            let result=&reply["result"];
            let text=result["content"][0]["text"].as_str().unwrap();
            assert!(text.contains("ambiguous") && text.contains("static_only") && text.len()<=16384,"{text}");
            for i in 0..2{
                assert!(text.contains(&targets[i])&&text.matches(&callers[i]).count()>=2,"{text}");
            }
            if file=="x.rs"{assert!(text.contains("rust_impl_owners")&&text.contains("impl_0")&&text.contains("impl_1"),"{text}");}
        }
        for reply in [&replies[0],&replies[1],&replies[3]]{
            let v=&reply["result"]["structuredContent"];
            assert_eq!(v["section"],section);
            assert!(v.get("definition").is_none(),"{v}");
            assert_eq!(v["matches"].as_array().unwrap().len(),2);
            assert_eq!(v["verified_count"],2);
            for rel in v["callees"].as_array().unwrap(){
                let i=callers.iter().position(|id|rel["from"]["id"]==*id).unwrap();
                assert_eq!(rel["to"]["id"],targets[i]);
                assert_eq!(rel["evidence"]["confidence"],"static");
                assert!(rel["call_source"].as_str().unwrap().contains(".step()"));
                if file=="x.rs"{
                    let id=rel["from"]["rust_impl"]["owner_ref"].as_str().unwrap();
                    assert_eq!(rel["to"]["rust_impl"]["owner_ref"],id);
                    assert_eq!(v["rust_impl_owners"][id]["receiver"],["A","B"][i]);
                }
            }
        }
        let short=&replies[3]["result"]["structuredContent"];
        assert_eq!(short["truncated"],true);
        assert_eq!(short["callees"].as_array().unwrap().len(),1);
        let chosen=&replies[4]["result"]["structuredContent"];
        assert_eq!(chosen["status"],"ok");
        assert_eq!(chosen["definition"]["id"],callers[1]);
        assert_eq!(chosen["callees"][0]["to"]["id"],targets[1]);
        }
    }
}

#[test]
fn rust_callee_groups_keep_variables_without_mistaking_them_for_callers() {
    let repo = tempdir().unwrap();
    fs::write(
        repo.path().join("a.rs"),
        "struct X;\nimpl X {\n fn finish(&self) {}\n fn next(&self) { let next = 1; self.finish(); }\n}\nfn other() { let next = || unrelated(); next(); }\nfn unrelated() {}\n",
    ).unwrap();
    for section in ["callees", "checked_callees"] {
        let ask = |i, format: &str, symbol: &str, file: bool| {
            let mut args = json!({"section":section,"symbol":symbol,"repository_root":repo.path(),"format":format});
            if file {
                args["file_path"] = json!("a.rs");
            }
            request(
                i,
                "tools/call",
                json!({"name":"expand","arguments":args}),
                true,
            )
        };
        let packets = run_server(
            None,
            vec![
                ask(1, "full", "next", true),
                ask(2, "compact", "next", true),
                ask(3, "markdown", "next", true),
                ask(4, "full", "next", false),
                ask(5, "full", "method:a.rs:next:4", true),
                ask(6, "full", "variable:a.rs:next:6", true),
            ],
        );
        assert_eq!(packets.len(), 6);
        let v = |i: usize| &packets[i]["result"]["structuredContent"];
        for reply in [&packets[0], &packets[1], &packets[2]] {
            let text = reply["result"]["content"][0]["text"].as_str().unwrap();
            assert!(
                text.contains("ambiguous")
                    && text.contains("method:a.rs:finish:3")
                    && text.contains("variable:a.rs:next:4")
                    && text.contains("variable:a.rs:next:6")
                    && !text.contains("unrelated")
                    && text.len() <= 16384,
                "{text}"
            );
        }
        for body in [v(0), v(1)] {
            assert!(body.get("definition").is_none());
            assert_eq!(body["matches"].as_array().unwrap().len(), 3);
            assert_eq!(body["callees"].as_array().unwrap().len(), 1);
            assert_eq!(body["callees"][0]["from"]["id"], "method:a.rs:next:4");
            assert_eq!(body["callees"][0]["to"]["id"], "method:a.rs:finish:3");
            assert_eq!(body["verified_count"], 1);
        }
        assert_eq!(v(3)["status"], "ambiguous");
        assert!(v(3).get("callees").is_none());
        assert_eq!(v(4)["definition"]["id"], "method:a.rs:next:4");
        assert_ne!(v(5)["status"], "ambiguous");
        assert_eq!(v(5)["definition"]["id"], "variable:a.rs:next:6");
        assert!(!v(5).to_string().contains("method:a.rs:finish:3"));
    }
}

#[test]
fn checked_go_callees_with_a_dynamic_root_are_offline_evidence() {
    let repo = tempdir().unwrap();
    fs::write(
        repo.path().join("x.go"),
        "package task\ntype X struct{}\nfunc(x X) Start(){x.Finish()}\nfunc(X) Finish(){}\n",
    )
    .unwrap();
    for modern in [false, true] {
        let requests=["full","compact","markdown"].iter().enumerate().map(|(idx,format)|request(idx+1,"tools/call",json!({"name":"expand","arguments":{"section":"checked_callees","repository_root":repo.path(),"file_path":"x.go","symbol":"Start","format":format}}),modern)).collect();
        let calls = run_server(None, requests);
        assert_eq!(calls.len(), 3);
        for call in &calls {
            let txt = call["result"]["content"][0]["text"].as_str().unwrap();
            assert!(
                txt.contains("static_only")
                    && txt.contains("x.Finish()")
                    && txt.contains("method:x.go:Finish:4"),
                "{call}"
            );
            assert!(txt.len() <= 16384);
        }
        let first = &calls[0]["result"]["structuredContent"];
        assert_eq!(first["verified_count"], 1);
        assert_eq!(first["definition_checks"]["budget"], 0);
        assert_eq!(first["callees"][0]["call_position"], "3:20");
        assert_eq!(first["unverified"]["count"], 0);
    }
}
