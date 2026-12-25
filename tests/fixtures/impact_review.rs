//! Protocol contract only. The fixture matches the first literal "target("
//! per line except in override mode, which models disjoint child and base
//! replies and uses the last token. This fixture has no dispatch analysis.
use super::{fs, json, structured, Fixture, Mcp, Value};

fn project() -> Fixture {
    let fixture = Fixture::new(false);
    fs::write(
        fixture.root.join("lib.py"),
        "class Signal:\n    def target(self): pass\n",
    )
    .unwrap();
    fs::write(
        fixture.root.join("other.py"),
        "def test_dispatch(client):\n    '😀', client.target, client.target(), wrong.target ()\n\ndef probe(other):\n    return other.target ()  # target(\n\ndef regular(client):\n    return client.target()\n\ninstance.target()\n",
    )
    .unwrap();
    fixture
}

fn impact(mcp: &mut Mcp, format: Option<&str>, limit: usize) -> Value {
    let mut args = json!({"symbol":"Signal.target","file_path":"lib.py","limit":limit});
    if let Some(format) = format {
        args["format"] = json!(format);
    }
    mcp.request("tools/call", json!({"name":"impact","arguments":args}))
}

#[test]
fn exact_references_expose_enclosing_callers_without_changing_static_tests() {
    let fixture = project();
    let mut mcp = Mcp::new(&fixture, "success");
    for format in ["compact", "full"] {
        let body = structured(&impact(&mut mcp, Some(format), 20));
        assert_eq!(body["affected"], json!([]));
        assert_eq!(body["tests"], json!([]));
        let review = &body["review"];
        assert_eq!(review["semantic"]["provider"], "pyright");
        assert_eq!(review["truncated"], false);
        let sites = review["sites"].as_array().unwrap();
        assert_eq!(sites.len(), 4, "{review}");
        let test = &sites[0];
        assert_eq!(test["evidence"]["start_line"], 2);
        assert_eq!(
            test["start_column"],
            "    '😀', client.target, client.".encode_utf16().count()
        );
        assert_eq!(test["evidence"]["confidence"], "semantic");
        assert_eq!(test["match_kind"], "called_token", "{review}");
        assert_eq!(test["caller"]["name"], "test_dispatch");
        assert_eq!(test["caller"]["start_line"], 1);
        assert!(test["caller"]["id"].is_string());
        assert_eq!(test["test_associated"], true);
        assert_eq!(sites[1]["caller"]["name"], "regular");
        assert_eq!(sites[1]["test_associated"], false);
        assert_eq!(sites[2]["evidence"]["start_line"], 10);
        assert_eq!(sites[2]["evidence"]["confidence"], "semantic");
        assert_eq!(sites[3]["evidence"]["start_line"], 5);
        assert_eq!(sites[3]["evidence"]["confidence"], "heuristic");
        for site in &sites[2..] {
            assert!(site.get("caller").is_none() && site.get("test_associated").is_none());
        }
    }
    let text = impact(&mut mcp, None, 1);
    let text = text["content"][0]["text"].as_str().unwrap();
    for value in [
        "test_dispatch",
        "test_associated",
        "other.py:2",
        "32..38",
        "called_token",
        "lsp:pyright",
        "coverage",
        "truncated: true",
    ] {
        assert!(text.contains(value), "missing {value}: {text}");
    }
    // The repository path may itself be under /workspace.
    assert!(text.find("test_dispatch").unwrap() < text.find("\n#### workspace\n").unwrap());
    assert!(!text.contains("probe") && !text.contains("regular"));
    drop(mcp);
    fixture.assert_processes_stopped();
}

#[test]
fn failed_provider_does_not_imply_a_semantic_caller() {
    let fixture = project();
    let mut mcp = Mcp::new(&fixture, "error");
    let body = structured(&impact(&mut mcp, Some("compact"), 20));
    assert_eq!(body["review"]["semantic"]["status"], "failed");
    assert_eq!(body["review"]["sites"], json!([]));
    assert_eq!(body["tests"], json!([]));
    drop(mcp);
    fixture.assert_processes_stopped();
}

#[test]
fn unverified_lines_cannot_displace_exact_tokens_or_form_a_standalone_review() {
    let fixture = project();
    let weak = "def probe(other):\n    return other.target ()  # target(\n";
    fs::write(fixture.root.join("other.py"), weak).unwrap();
    let mut mcp = Mcp::new(&fixture, "success");
    let body = structured(&impact(&mut mcp, Some("full"), 4));
    assert_eq!(body["review"]["semantic"]["status"], "ok");
    assert_eq!(body["review"]["sites"], json!([]));
    fs::write(
        fixture.root.join("other.py"),
        format!("{weak}def test_last(x):\n{}", "    x.target()\n".repeat(4)),
    )
    .unwrap();
    let body = structured(&impact(&mut mcp, Some("full"), 4));
    assert_eq!(body["review"]["truncated"], true);
    let sites = body["review"]["sites"].as_array().unwrap();
    assert_eq!(sites.len(), 4);
    assert!(
        sites
            .iter()
            .all(|s| s["evidence"]["confidence"] == "semantic"),
        "{sites:?}"
    );
    drop(mcp);
    fixture.assert_processes_stopped();
}

#[test]
fn a_line_only_reference_cannot_name_a_caller_or_test() {
    let fixture = Fixture::new(false);
    // Use the same protocol stub under the TypeScript provider's command.
    #[cfg(windows)]
    let (stub, command) = ("pyright-langserver.cmd", "typescript-language-server.cmd");
    #[cfg(unix)]
    let (stub, command) = ("pyright-langserver", "typescript-language-server");
    fs::copy(fixture.bin.join(stub), fixture.bin.join(command)).unwrap();
    fs::write(
        fixture.root.join("dispatch.test.ts"),
        "class Signal { target() {} }\nfunction test_dispatch(x) { x.target (); } // target(\n",
    )
    .unwrap();
    let mut mcp = Mcp::new(&fixture, "success");
    let body = structured(&mcp.request("tools/call", json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.test.ts","format":"compact"}})));
    assert_eq!(
        body["review"]["semantic"]["provider"], "typescript-language-server",
        "{body}"
    );
    let site = &body["review"]["sites"][0];
    assert_eq!(site["match_kind"], "same_line", "{body}");
    assert_eq!(site["evidence"]["start_line"], 2);
    assert!(site.get("caller").is_none() && site.get("test_associated").is_none());
    assert_eq!(body["tests"], json!([]));
    drop(mcp);
    fixture.assert_processes_stopped();
}

fn override_project(src: &str, other: &str) -> Fixture {
    let f = Fixture::new(false);
    fs::write(f.root.join("lib.py"), src).unwrap();
    fs::write(f.root.join("other.py"), other).unwrap();
    f
}
const OVERRIDE: &str = "class Parent:\n    def target(self): pass\n    def dispatch(self): self.target()\nclass Signal(Parent):\n    def target(self): super().target()\n";

#[test]
fn keep_direct_token_and_add_the_distinct_inherited_witness_only_once() {
    let fixture = override_project(OVERRIDE, "def test_user(x): x.target()\n");
    let mut mcp = Mcp::new(&fixture, "override");
    let body = structured(&impact(&mut mcp, Some("full"), 20));
    let review = &body["review"];
    assert_eq!(review["semantic"]["status"], "ok");
    assert_eq!(review["sites"][0]["evidence"]["confidence"], "semantic");
    assert_eq!(review["sites"][0]["caller"]["name"], "test_user");
    assert_eq!(
        review["sites"][1]["match_kind"], "python_override",
        "{review}"
    );
    assert_eq!(review["sites"][1]["evidence"]["confidence"], "conditional");
    assert_eq!(review["sites"][1]["call_position"], "3:29");
    assert_eq!(review["sites"].as_array().unwrap().len(), 2);
    assert!(review.get("contract").is_none());
    assert_eq!(body["affected"], json!([]));
    assert_eq!(body["tests"], json!([]));
    let small = structured(&impact(&mut mcp, Some("full"), 1));
    assert_eq!(small["review"]["sites"][0], review["sites"][0]);
    assert_eq!(small["review"]["sites"].as_array().unwrap().len(), 1);
    assert_eq!(small["review"]["truncated"], true);
    let text = impact(&mut mcp, None, 20);
    let md = text["content"][0]["text"].as_str().unwrap();
    for word in [
        "test_user",
        "3:29",
        "Parent.dispatch",
        "conditional",
        "semantic",
        "python_override",
    ] {
        assert!(md.contains(word), "{md}");
    }
    drop(mcp);
    fixture.assert_processes_stopped();
}

#[test]
fn parent_only_super_is_kept_separate_from_inherited_callers() {
    let f = override_project(OVERRIDE, "");
    let mut mcp = Mcp::new(&f, "override");
    for format in ["full", "compact"] {
        let body = structured(&impact(&mut mcp, Some(format), 20));
        let review = &body["review"];
        assert_eq!(
            review["contract"]["method"]["qualified_name"], "Parent.target",
            "{review}"
        );
        assert_eq!(review["sites"].as_array().unwrap().len(), 1, "{review}");
        assert_eq!(review["sites"][0]["call_position"], "3:29");
        assert_eq!(review["sites"][0]["evidence"]["confidence"], "conditional");
        assert_eq!(
            review["contract"]["base_calls"][0]["call_position"], "5:30",
            "{review}"
        );
        assert_eq!(body["tests"], json!([]));
        assert_eq!(body["affected"], json!([]));
    }
    let text = impact(&mut mcp, None, 20);
    let md = text["content"][0]["text"].as_str().unwrap();
    assert!(
        md.contains("3:29") && md.contains("5:30") && md.contains("base_calls"),
        "{md}"
    );
    let small = structured(&impact(&mut mcp, Some("full"), 1));
    assert_eq!(small["review"]["sites"][0]["call_position"], "3:29");
    assert_eq!(small["review"]["truncated"], true);
    drop(mcp);
    f.assert_processes_stopped();
}

#[test]
fn do_not_append_a_duplicate_of_a_provider_token() {
    let f = override_project(OVERRIDE, "");
    let mut mcp = Mcp::new(&f, "success");
    let j = structured(&impact(&mut mcp, Some("full"), 20));
    let sites = j["review"]["sites"].as_array().unwrap();
    assert_eq!(
        sites
            .iter()
            .filter(|v| v["evidence"]["start_line"] == 3)
            .count(),
        1
    );
    assert!(sites
        .iter()
        .all(|s| s["evidence"]["confidence"] == "semantic"));
    drop(mcp);
    f.assert_processes_stopped();
}

#[test]
fn shadowed_super_does_not_justify_excluding_a_parent_reference() {
    let src = OVERRIDE.replace(
        "def target(self): super()",
        "def target(self, super): super()",
    );
    let f = override_project(&src, "");
    let mut mcp = Mcp::new(&f, "override");
    let j = structured(&impact(&mut mcp, Some("full"), 20));
    let review = &j["review"];
    assert!(review["contract"].get("base_calls").is_none(), "{review}");
    assert!(
        review["sites"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["match_kind"] == "base_contract"
                && s["evidence"]["start_line"] == 5
                && s["evidence"]["confidence"] == "conditional"),
        "{review}"
    );
    drop(mcp);
    f.assert_processes_stopped();
}

#[test]
fn opt_in_receiver_syntax_uses_only_exact_utf16_tokens() {
    let fixture = project();
    let mut mcp = Mcp::new(&fixture, "success");
    let body = structured(&mcp.request(
        "tools/call",
        json!({"name":"impact","arguments":{
            "symbol":"Signal.target","file_path":"lib.py","detail":"context","format":"full"
        }}),
    ));
    let rows = body["receiver_context"]["rows"].as_array().unwrap();
    let col = "    '😀', client.target, client.".encode_utf16().count();
    assert_eq!(rows[0]["position"], format!("2:{col}"), "{body}");
    assert_eq!(rows[0]["syntax"], "client.target");
    assert_eq!(
        rows[0]["source_hash"],
        body["review"]["sites"][0]["evidence"]["source_hash"]
    );
    assert!(!rows.iter().any(|r| r["syntax"] == "wrong.target"));
    let plain = structured(&impact(&mut mcp, Some("full"), 20));
    assert_eq!(body["review"], plain["review"]);
    assert!(plain.get("receiver_context").is_none());
}

#[test]
fn typescript_review_filters_sibling_declarations_and_preserves_exact_tokens() {
    for mode in ["prime-ok", "prime-error", "prime-stale", "success"] {
        let fixture = Fixture::new(false);
        #[cfg(windows)]
        let (stub, command) = ("pyright-langserver.cmd", "typescript-language-server.cmd");
        #[cfg(unix)]
        let (stub, command) = ("pyright-langserver", "typescript-language-server");
        fs::copy(fixture.bin.join(stub), fixture.bin.join(command)).unwrap();
        fs::write(
            fixture.root.join("dispatch.ts"),
            "export class Signal { target() {} }\n",
        )
        .unwrap();
        fs::write(fixture.root.join("caller.ts"),"function run(x:any,y:any){x.target(); y.target();\n x.target();\n y.target();\n x.target (); }\n").unwrap();
        let mut mcp = Mcp::new(&fixture, mode);
        let req = json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full"}});
        let body = structured(&mcp.request("tools/call", req.clone()));
        let status = if mode == "prime-stale" {
            "failed"
        } else {
            "ok"
        };
        assert_eq!(body["review"]["semantic"]["status"], status, "{body}");
        let audit = &body["review"]["semantic"]["definition_checks"];
        let sites = body["review"]["sites"].as_array().unwrap();
        assert_eq!(body["tests"], json!([]));
        assert_eq!(body["affected"], json!([]));
        match mode {
            "prime-ok" => {
                assert!(body["review"]["semantic"].get("message").is_none());
                assert_eq!(
                    audit,
                    &json!({"checked":5,"matched":2,"other":1,"unknown":2,"empty":1,"skipped":0}),
                    "{body}"
                );
                assert_eq!(sites.len(), 2);
                assert_eq!(sites[0]["start_column"], 28);
                assert_eq!(sites[1]["evidence"]["start_line"], 4);
                for site in sites {
                    assert_eq!(site["caller"]["name"], "run");
                    assert_eq!(site["match_kind"], "call_definition");
                    assert_eq!(site["evidence"]["confidence"], "semantic");
                }
                let mut md = req;
                md["arguments"]["format"] = json!("markdown");
                let text = mcp.request("tools/call", md);
                let text = text["content"][0]["text"].as_str().unwrap();
                assert!(
                    text.contains("call_definition") && text.contains("28..34"),
                    "{text}"
                );
            }
            "prime-stale" => {
                assert!(sites.is_empty());
                assert!(body["review"]["semantic"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("changed after indexing"));
            }
            "prime-error" => {
                assert!(sites.is_empty());
                assert_eq!(audit["unknown"], 1);
                assert!(audit.get("empty").is_none());
                assert!(body["review"]["semantic"].get("message").is_none());
                assert_eq!(audit["skipped"], 4);
                assert_eq!(body["review"]["truncated"], true);
            }
            _ => {
                assert!(audit.is_null());
                assert_eq!(sites[0]["match_kind"], "same_line");
                assert!(sites[0].get("caller").is_none());
            }
        }
        drop(mcp);
        let log = fixture.audit();
        let definition = log
            .iter()
            .position(|e| e["method"] == "textDocument/definition");
        let refs = log
            .iter()
            .position(|e| e["method"] == "textDocument/references")
            .unwrap();
        assert_eq!(definition.is_none(), mode == "success");
        assert!(definition.is_none_or(|i| i > refs));
        fixture.assert_processes_stopped();
    }
}

#[test]
fn typescript_definition_budget_prefers_local_references_over_homonyms() {
    let fixture = Fixture::new(false);
    #[cfg(windows)]
    let (stub, command) = ("pyright-langserver.cmd", "typescript-language-server.cmd");
    #[cfg(unix)]
    let (stub, command) = ("pyright-langserver", "typescript-language-server");
    fs::copy(fixture.bin.join(stub), fixture.bin.join(command)).unwrap();
    fs::write(
        fixture.root.join("dispatch.ts"),
        "export class Signal { target() {}\nrun(self:Signal) {\n\nself.target(); } }\n",
    )
    .unwrap();
    fs::write(
        fixture.root.join("aaa.ts"),
        format!(
            "function run(other:any) {{\n{} }}",
            "other.target();\n".repeat(70)
        ),
    )
    .unwrap();
    let mut mcp = Mcp::new(&fixture, "prime-budget");
    let body=structured(&mcp.request("tools/call",json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full"}})));
    let audit = &body["review"]["semantic"]["definition_checks"];
    assert_eq!(
        audit,
        &json!({"checked":64,"matched":1,"unknown":0,"other":63,"skipped":7}),
        "{body}"
    );
    let sites = body["review"]["sites"].as_array().unwrap();
    assert_eq!(sites.len(), 1);
    assert_eq!(sites[0]["evidence"]["file_path"], "dispatch.ts");
    assert_eq!(sites[0]["evidence"]["start_line"], 4);
    assert_eq!(body["review"]["truncated"], true);
    assert_eq!(body["tests"], json!([]));
    drop(mcp);
    fixture.assert_processes_stopped();
}

#[test]
fn ambiguous_js_ts_uses_one_definition_session_without_selecting_a_target() {
    for mode in [
        "prime-siblings",
        "prime-error",
        "success",
        "prime-stale",
        "prime-impl",
        "prime-impl-error",
        "prime-impl-invalid",
        "prime-impl-empty",
    ] {
        let fixture = Fixture::new(false);
        #[cfg(windows)]
        let (stub, command) = ("pyright-langserver.cmd", "typescript-language-server.cmd");
        #[cfg(unix)]
        let (stub, command) = ("pyright-langserver", "typescript-language-server");
        fs::copy(fixture.bin.join(stub), fixture.bin.join(command)).unwrap();
        fs::write(
            fixture.root.join("dispatch.ts"),
            "export class First { target() {} }\nexport class Second { target() {} }\n",
        )
        .unwrap();
        fs::write(fixture.root.join("caller.ts"),"function run(x:any,y:any){x.target(); y.target();\n x.target();\n y.target();\n x.target(); }\n").unwrap();
        let mut mcp = Mcp::new(&fixture, mode);
        let mut req = json!({"name":"impact","arguments":{"symbol":"target","max_depth":1,"limit":10,"format":"full"}});
        let unscoped = structured(&mcp.request("tools/call", req.clone()));
        assert_eq!(unscoped["status"], "ambiguous");
        assert!(unscoped.get("direct_calls").is_none());
        req["arguments"]["file_path"] = json!("dispatch.ts");
        let body = structured(&mcp.request("tools/call", req.clone()));
        assert_eq!(body["status"], "ambiguous");
        assert_eq!(body["matches"].as_array().unwrap().len(), 2);
        for k in ["definition", "affected", "tests", "traversal", "review"] {
            assert!(body.get(k).is_none());
        }
        let log = fixture.audit();
        assert_eq!(
            log.iter().filter(|r| r["method"] == "initialize").count(),
            1,
            "{log:?}"
        );
        assert_eq!(
            log.iter()
                .filter(|r| r["method"] == "textDocument/references")
                .count(),
            1,
            "{log:?}"
        );
        let calls = &body["direct_calls"];
        let sites = calls["sites"]
            .as_array()
            .unwrap_or_else(|| panic!("{body}"));
        if mode == "prime-siblings" || mode.starts_with("prime-impl") {
            assert_eq!(sites.len(), 2, "{body}");
            assert_eq!(calls["truncated"], false);
            assert_eq!(calls["semantic"]["definition_checks"]["checked"], 5);
            for (i, site) in sites.iter().enumerate() {
                assert_eq!(
                    site["target_id"],
                    format!("method:dispatch.ts:target:{}", i + 1)
                );
                assert_eq!(site["start_column"], 28 + 12 * i);
                assert_eq!(site["end_column"], 34 + 12 * i);
                assert_eq!(site["evidence"]["confidence"], "semantic");
                assert_eq!(site["evidence"]["file_path"], "caller.ts");
                assert!(site["evidence"]["source_hash"].is_string());
                assert_eq!(site["match_kind"], "call_definition");
                assert_eq!(
                    site["caller"],
                    json!({
                        "name":"run","id":"function:caller.ts:run:1","start_line":1
                    })
                );
                assert_eq!(site["test_associated"], false);
            }
            if mode == "prime-siblings" {
                let mut q = json!({"name":"impact","arguments":{"symbol":"target","detail":"context","limit":1,"format":"full"}});
                let page = structured(&mcp.request("tools/call", q.clone()));
                q["arguments"]["cursor"] = page["direct_calls"]["next_cursor"].clone();
                assert!(q["arguments"]["cursor"].is_string(), "{page}");
                let mut wrong = q.clone();
                wrong["arguments"]["file_path"] = json!("dispatch.ts");
                // Even if both requests currently resolve the same set of IDs,
                // they have different scope and different eligibility rules.
                assert_eq!(mcp.request("tools/call", wrong)["isError"], true);
                let ok = structured(&mcp.request("tools/call", q));
                assert_eq!(
                    ok["direct_calls"]["sites"][0]["target_id"], "method:dispatch.ts:target:2",
                    "{ok}"
                );
                assert!(sites
                    .iter()
                    .all(|s| s.get("implementation_lookup").is_none()));
                assert!(!log
                    .iter()
                    .any(|r| r["method"] == "textDocument/implementation"));
            } else if mode == "prime-impl" {
                assert_eq!(sites[0]["implementation_lookup"], "multiple");
                assert_eq!(sites[1]["implementation_lookup"], "one_returned");
                assert_eq!(
                    log.iter()
                        .filter(|r| r["method"] == "textDocument/implementation")
                        .count(),
                    2
                );
                let mut direct = req.clone();
                direct["arguments"]["symbol"] = sites[0]["target_id"].clone();
                let exact = structured(&mcp.request("tools/call", direct.clone()));
                assert_eq!(
                    exact["review"]["sites"][0]["implementation_lookup"],
                    "multiple"
                );
                assert_eq!(exact["affected"], json!([]));
                assert_eq!(exact["tests"], json!([]));
                direct["arguments"]["format"] = json!("markdown");
                let page = mcp.request("tools/call", direct);
                let markdown = page["content"][0]["text"].as_str().unwrap();
                assert!(
                    markdown.contains("implementation_lookup") && markdown.contains("multiple"),
                    "{markdown}"
                );
            } else {
                assert!(
                    sites
                        .iter()
                        .all(|s| s["implementation_lookup"] == "unknown"),
                    "{sites:?}"
                );
            }
            req["arguments"]["limit"] = json!(1);
            let clipped = structured(&mcp.request("tools/call", req.clone()));
            assert_eq!(
                clipped["direct_calls"]["sites"].as_array().unwrap().len(),
                1
            );
            assert_eq!(clipped["direct_calls"]["truncated"], true);
            req["arguments"]["limit"] = json!(10);
            req["arguments"]["format"] = json!("markdown");
            let page = mcp.request("tools/call", req);
            let text = page["content"][0]["text"].as_str().unwrap();
            if mode == "prime-impl" {
                assert!(
                    text.contains("implementation_lookup")
                        && text.contains("multiple")
                        && text.contains("one_returned"),
                    "{text}"
                );
            }
            for word in [
                "ambiguous",
                "call_definition",
                "target_id",
                "method:dispatch.ts:target:1",
                "method:dispatch.ts:target:2",
                "within",
                "run @1",
                "caller.ts",
                "semantic",
            ] {
                assert!(text.contains(word), "{text}");
            }
        } else {
            assert!(sites.is_empty(), "{body}");
            if mode == "prime-stale" {
                assert_eq!(calls["semantic"]["status"], "failed");
            }
            if mode == "success" {
                assert!(calls["semantic"].get("definition_checks").is_none());
            }
        }
    }
}

#[test]
fn a_slow_typescript_reference_can_still_validate_the_exact_call_in_one_session() {
    let fixture = Fixture::new(false);
    #[cfg(windows)]
    let (stub, command) = ("pyright-langserver.cmd", "typescript-language-server.cmd");
    #[cfg(unix)]
    let (stub, command) = ("pyright-langserver", "typescript-language-server");
    fs::copy(fixture.bin.join(stub), fixture.bin.join(command)).unwrap();
    fs::write(
        fixture.root.join("dispatch.ts"),
        "export class Signal { target() {} }\n",
    )
    .unwrap();
    fs::write(
        fixture.root.join("caller.ts"),
        "function run(x:any,y:any){x.target(); y.target();}\n",
    )
    .unwrap();
    let mut mcp = Mcp::new(&fixture, "prime-late");
    let req = json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full"}});
    let body = structured(&mcp.request("tools/call", req));
    let audit = &body["review"]["semantic"]["definition_checks"];
    assert_eq!(
        audit,
        &json!({"checked":2,"matched":1,"other":1,"unknown":0,"skipped":0}),
        "{body}"
    );
    assert_eq!(body["review"]["sites"][0]["start_column"], 28);
    assert_eq!(body["tests"], json!([]));
    assert_eq!(body["affected"], json!([]));
}

#[test]
fn typescript_empty_definitions_are_not_an_exhaustive_negative() {
    for siblings in [false, true] {
        let fixture = Fixture::new(false);
        #[cfg(windows)]
        let (stub, command) = ("pyright-langserver.cmd", "typescript-language-server.cmd");
        #[cfg(unix)]
        let (stub, command) = ("pyright-langserver", "typescript-language-server");
        fs::copy(fixture.bin.join(stub), fixture.bin.join(command)).unwrap();
        let notify = if siblings {
            "export class Other { target() {} }\n"
        } else {
            ""
        };
        fs::write(
            fixture.root.join("dispatch.ts"),
            format!("export class Signal {{ target() {{}} }}\n{notify}"),
        )
        .unwrap();
        fs::write(
            fixture.root.join("caller.ts"),
            "function run(x:any,y:any){x.target();\ny.target();}\n",
        )
        .unwrap();
        let mut mcp = Mcp::new(&fixture, "prime-empty");
        let mut req = json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full"}});
        let body = structured(&mcp.request("tools/call", req.clone()));
        let view = if siblings {
            &body["direct_calls"]
        } else {
            &body["review"]
        };
        assert_eq!(view["semantic"]["status"], "ok", "{body}");
        assert_eq!(
            view["semantic"]["definition_checks"],
            json!({"empty":2,"checked":2,"matched":0,"other":0,"unknown":2,"skipped":0})
        );
        let msg = view["semantic"]["message"].as_str().unwrap();
        assert!(
            msg.contains("No definitions")
                && msg.contains("imports")
                && msg.contains("extends")
                && msg.contains("moduleResolution"),
            "{msg}"
        );
        assert_eq!(view["sites"], json!([]));
        if siblings {
            assert_eq!(body["status"], "ambiguous");
        } else {
            assert_eq!(body["tests"], json!([]));
            assert_eq!(body["affected"], json!([]));
        }
        req["arguments"]["format"] = json!("markdown");
        let md = mcp.request("tools/call", req);
        let text = md["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(msg) && text.contains("empty"), "{text}");
    }
}
#[test]
fn typescript_empty_provider_can_show_annotation_but_a_conflicting_definition_wins() {
    for mode in ["prime-empty", "prime-budget"] {
        let fixture = Fixture::new(false);
        #[cfg(windows)]
        let (stub, command) = ("pyright-langserver.cmd", "typescript-language-server.cmd");
        #[cfg(unix)]
        let (stub, command) = ("pyright-langserver", "typescript-language-server");
        fs::copy(fixture.bin.join(stub), fixture.bin.join(command)).unwrap();
        fs::write(
            fixture.root.join("dispatch.ts"),
            "export class Signal { target() {} }\n",
        )
        .unwrap();
        fs::write(
            fixture.root.join("caller.ts"),
            "import type {Signal} from './dispatch'\nfunction run(x:Signal){x.target()}\n",
        )
        .unwrap();
        let mut mcp = Mcp::new(&fixture, mode);
        let mut req = json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full"}});
        let body = structured(&mcp.request("tools/call", req.clone()));
        let review = &body["review"];
        assert_eq!(review["semantic"]["status"], "ok", "{body}");
        let audit = &review["semantic"]["definition_checks"];
        assert_eq!(audit["checked"], 1, "{body}");
        assert_eq!(body["tests"], json!([]));
        req["arguments"]["format"] = json!("markdown");
        let md = mcp.request("tools/call", req);
        let text = md["content"][0]["text"].as_str().unwrap();
        if mode == "prime-empty" {
            assert_eq!(audit["empty"], 1);
            assert_eq!(review["sites"].as_array().unwrap().len(), 1);
            let site = &review["sites"][0];
            assert_eq!(site["evidence"]["confidence"], "conditional");
            assert_eq!(site["evidence"]["file_path"], "caller.ts");
            assert_eq!(site["match_kind"], "typescript_parameter");
            assert_eq!(site["receiver_line"], 2);
            assert_eq!(site["call_position"], "2:25");
            assert!(
                text.contains("typescript_parameter")
                    && text.contains("conditional")
                    && text.contains("No definitions")
                    && text.contains("dispatch.ts:1"),
                "{text}"
            );
        } else {
            assert_eq!(audit["other"], 1, "{body}");
            assert_eq!(review["sites"], json!([]), "{body}");
            assert!(!text.contains("typescript_parameter"), "{text}");
        }
    }
}
fn assert_only_type_imports(body: &Value) {
    let affected = body["affected"].as_array().unwrap();
    assert_eq!(affected.len(), 2);
    assert!(affected
        .iter()
        .all(|entry| entry["witness"]["kind"] == "imports"));
}

fn mixed_typescript_fixture() -> Fixture {
    let fixture = Fixture::new(false);
    #[cfg(windows)]
    let (stub, command) = ("pyright-langserver.cmd", "typescript-language-server.cmd");
    #[cfg(unix)]
    let (stub, command) = ("pyright-langserver", "typescript-language-server");
    fs::copy(fixture.bin.join(stub), fixture.bin.join(command)).unwrap();
    fs::write(
        fixture.root.join("dispatch.ts"),
        "export class Signal { target() {} }\n",
    )
    .unwrap();
    fs::write(fixture.root.join("caller.ts"),concat!(
        "import type {Signal} from './dispatch'\n",
        "function run(x:Signal){x.target();x.target();x.target();x.target();x.target();x.target();\n",
        "'😀';x.target();\n}\n"
    )).unwrap();
    // Same token coordinates, different provider reply.
    fs::write(
        fixture.root.join("decoy.ts"),
        concat!(
            "import type {Signal} from './dispatch'\n",
            "function run(x:Signal){\n'😀';x.target();\n}\n"
        ),
    )
    .unwrap();
    fixture
}

#[test]
fn typescript_mixed_results_fall_back_only_for_tokens_with_empty_definitions() {
    let fixture = mixed_typescript_fixture();
    let mut mcp = Mcp::new(&fixture, "prime-mixed");
    let mut req = json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full"}});
    let body = structured(&mcp.request("tools/call", req.clone()));
    let review = &body["review"];
    assert_eq!(
        review["semantic"]["definition_checks"],
        json!({"checked":8,"matched":1,"other":3,"empty":2,"unknown":4,"skipped":0}),
        "{body}"
    );
    assert!(review["semantic"].get("message").is_none());
    let sites = review["sites"].as_array().unwrap();
    assert_eq!(sites.len(), 3, "{body}");
    assert_eq!(sites[0]["match_kind"], "call_definition");
    assert_eq!(sites[0]["evidence"]["confidence"], "semantic");
    assert_eq!(sites[0]["start_column"], 25);
    for (site, pos) in sites[1..].iter().zip(["2:58", "3:7"]) {
        assert_eq!(site["match_kind"], "typescript_parameter");
        assert_eq!(site["evidence"]["confidence"], "conditional");
        assert_eq!(site["evidence"]["file_path"], "caller.ts");
        assert_eq!(site["call_position"], pos);
    }
    assert_only_type_imports(&body);
    assert_eq!(body["tests"], json!([]));
    req["arguments"]["format"] = json!("markdown");
    let md = mcp.request("tools/call", req.clone());
    let text = md["content"][0]["text"].as_str().unwrap();
    assert!(
        [
            "call_definition",
            "conditional",
            "typescript_parameter",
            "2:58",
            "3:7",
            "empty definition"
        ]
        .iter()
        .all(|key| text.contains(key)),
        "{text}"
    );
    req["arguments"]["format"] = json!("full");
    req["arguments"]["limit"] = json!(1);
    let small = structured(&mcp.request("tools/call", req));
    assert_eq!(small["review"]["sites"].as_array().unwrap().len(), 1);
    assert_eq!(small["review"]["sites"][0]["match_kind"], "call_definition");
    assert_eq!(small["review"]["truncated"], true);
}

#[test]
fn typescript_mixed_does_not_guess_unchecked_tokens() {
    let fixture = mixed_typescript_fixture();
    fs::write(
        fixture.root.join("z.ts"),
        format!(
            "import type {{Signal}} from './dispatch'\nfunction many(x:Signal){{\n{} }}",
            "x.target();\n".repeat(72)
        ),
    )
    .unwrap();
    let mut mcp = Mcp::new(&fixture, "prime-mixed");
    let body=structured(&mcp.request("tools/call",json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full","limit":50}})));
    let view = &body["review"];
    let checks = &view["semantic"]["definition_checks"];
    assert_eq!(checks["checked"], 64, "{body}");
    assert_eq!(checks["skipped"], 16);
    assert_eq!(view["truncated"], true);
    // Only z.ts line 3 can have a null reply. All other checked tokens
    // there have a different definition. A skipped token is never eligible.
    for row in view["sites"].as_array().unwrap() {
        if row["evidence"]["file_path"] == "z.ts" {
            assert_eq!(row["call_position"], "3:2");
        }
    }
}

#[test]
fn typescript_mixed_rechecks_changed_caller() {
    let fixture = mixed_typescript_fixture();
    let mut mcp = Mcp::new(&fixture, "prime-edited");
    let body=structured(&mcp.request("tools/call",json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full"}})));
    let view = &body["review"];
    assert!(fs::read_to_string(fixture.root.join("caller.ts"))
        .unwrap()
        .contains("changed during definition lookup"));
    assert!(
        view["sites"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["evidence"]["file_path"] != "caller.ts"),
        "{body}"
    );
    assert_ne!(view["semantic"]["status"], "ok");
    assert_only_type_imports(&body);
    assert_eq!(body["tests"], json!([]));
}
#[test]
fn typescript_definition_budget_checks_a_typed_caller_among_equal_priority_references() {
    let fixture = Fixture::new(false);
    #[cfg(windows)]
    let (stub, command) = ("pyright-langserver.cmd", "typescript-language-server.cmd");
    #[cfg(unix)]
    let (stub, command) = ("pyright-langserver", "typescript-language-server");
    fs::copy(fixture.bin.join(stub), fixture.bin.join(command)).unwrap();
    fs::write(
        fixture.root.join("dispatch.ts"),
        "export class Signal { target() {} }\n",
    )
    .unwrap();
    fs::write(
        fixture.root.join("aaa.ts"),
        format!("function many(x:any) {{\n{} }}", "x.target();\n".repeat(70)),
    )
    .unwrap();
    fs::write(
        fixture.root.join("zzz.ts"),
        "import type {Signal} from './dispatch'\nfunction run(x:Signal){x.target()}\n",
    )
    .unwrap();
    let mut mcp = Mcp::new(&fixture, "prime-mixed");
    let body=structured(&mcp.request("tools/call",json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full"}})));
    let view = &body["review"];
    assert_eq!(
        view["semantic"]["definition_checks"],
        json!({"checked":64,"matched":1,"empty":1,"other":62,"unknown":1,"skipped":7}),
        "{body}"
    );
    let sites = view["sites"].as_array().unwrap();
    assert_eq!(sites.len(), 1);
    assert_eq!(sites[0]["match_kind"], "call_definition");
    assert_eq!(sites[0]["evidence"]["file_path"], "zzz.ts");
    assert_eq!(sites[0]["start_column"], 25);
    assert_eq!(view["truncated"], true);
    assert_eq!(body["tests"], json!([]));
    assert_eq!(body["affected"].as_array().unwrap().len(), 1);
    assert_eq!(body["affected"][0]["witness"]["kind"], "imports");
}

#[test]
fn script_sibling_budget_checks_an_imported_receiver_even_when_the_first_edge_is_untyped() {
    for mode in [
        "prime-rank",
        "prime-rank-empty",
        "prime-rank-shift",
        "prime-rank-fail",
    ] {
        let f = Fixture::new(false);
        #[cfg(windows)]
        let (stub, command) = ("pyright-langserver.cmd", "typescript-language-server.cmd");
        #[cfg(unix)]
        let (stub, command) = ("pyright-langserver", "typescript-language-server");
        fs::copy(f.bin.join(stub), f.bin.join(command)).unwrap();
        // The local homonym has many untyped callers. It cannot
        // exhaust the budget just by sharing a declaration file.
        fs::write(
            f.root.join("a.ts"),
            format!(
                "export class Local {{ target(){{}} }}\nfunction many(x:any) {{\n{} }}",
                "x.target();\n".repeat(72)
            ),
        )
        .unwrap();
        fs::write(f.root.join("b.ts"), "export class Worker { target(){} }\n").unwrap();
        fs::write(
            f.root.join("zzz.ts"),
            "import type {Worker} from './b'\nfunction run(x:Worker){x.target()}\n",
        )
        .unwrap();
        let mut mcp = Mcp::new(&f, mode);
        let mut q = json!({"name":"impact","arguments":{"symbol":"target","detail":"context","format":"full","limit":5}});
        let body = structured(&mcp.request("tools/call", q.clone()));
        assert_eq!(body["status"], "ambiguous");
        let report = &body["direct_calls"];
        let checks = &report["semantic"]["definition_checks"];
        assert!(body.get("conditional_calls").is_none(), "{mode}: {body}");
        if mode == "prime-rank-fail" {
            assert_eq!(checks["interrupted"], true);
            assert!(report["sites"].as_array().unwrap().is_empty());
            assert!(report.get("next_cursor").is_none());
            continue;
        }
        assert_eq!(checks["checked"], 64, "{body}");
        let first = f
            .audit()
            .into_iter()
            .find(|ev| ev["method"] == "textDocument/definition")
            .unwrap();
        assert!(
            first["uri"].as_str().unwrap().ends_with("/zzz.ts"),
            "{first}"
        );
        assert_eq!(first["position"]["line"], 1);
        let sites = report["sites"].as_array().unwrap();
        if mode == "prime-rank" {
            assert_eq!(sites.len(), 1, "{body}");
            assert_eq!(sites[0]["target_id"], "method:b.ts:target:1");
            assert_eq!(sites[0]["evidence"]["file_path"], "zzz.ts");
            assert_eq!(sites[0]["match_kind"], "call_definition");
        } else {
            assert!(sites.is_empty(), "{body}");
        }
        for field in ["definition", "tests", "affected", "traversal"] {
            assert!(body.get(field).is_none());
        }
        q["arguments"]["cursor"] = report["next_cursor"].clone();
        let second = structured(&mcp.request("tools/call", q));
        assert_eq!(
            second["direct_calls"]["semantic"]["definition_checks"]["checked"], 9,
            "{second}"
        );
        assert!(second["direct_calls"]["sites"]
            .as_array()
            .unwrap()
            .is_empty());
        assert_eq!(
            f.audit()
                .iter()
                .filter(|ev| ev["method"] == "textDocument/definition"
                    && ev["uri"].as_str().unwrap().ends_with("/zzz.ts"))
                .count(),
            1
        );
    }
}

fn page_project(count: usize) -> Fixture {
    let f = Fixture::new(false);
    #[cfg(windows)]
    let (stub, command) = ("pyright-langserver.cmd", "typescript-language-server.cmd");
    #[cfg(unix)]
    let (stub, command) = ("pyright-langserver", "typescript-language-server");
    fs::copy(f.bin.join(stub), f.bin.join(command)).unwrap();
    fs::write(
        f.root.join("dispatch.ts"),
        format!(
            "export class Signal {{ target() {{}} }}\nfunction use(x:any) {{\n{} }}\n",
            "x.target();\n".repeat(count)
        ),
    )
    .unwrap();
    fs::write(
        f.root.join("other.ts"),
        "export class Other { target() {} }\nfunction unrelated(y:any) {y.target()}\n",
    )
    .unwrap();
    f
}

#[test]
fn context_for_explicit_script_page_keeps_each_checked_receiver() {
    let f = page_project(71);
    let mut mcp = Mcp::new(&f, "prime-budget");
    let mut q = json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full","limit":50,"detail":"context"}});
    let page = structured(&mcp.request("tools/call", q.clone()));
    assert_eq!(page["review"]["sites"].as_array().unwrap().len(), 50);
    assert_eq!(
        page["receiver_context"]["rows"].as_array().unwrap().len(),
        50,
        "{page}"
    );
    assert_eq!(page["receiver_context"]["omitted"], 0);
    assert_eq!(page["review"]["truncated"], true);
    q["arguments"]["format"] = json!("markdown");
    let view = mcp.request("tools/call", q.clone());
    let md = view["content"][0]["text"].as_str().unwrap();
    assert_eq!(md.matches("x.target").count(), 50, "{md}");
    for line in 3..53 {
        assert!(
            md.lines()
                .any(|s| s.contains(&format!("dispatch.ts:{line}:2..8")) && s.contains("x.target")),
            "{md}"
        );
    }
    for token in [
        "semantic",
        "call_definition",
        "use",
        "next_cursor",
        "truncated",
        "coverage unknown",
        "omitted",
    ] {
        assert!(md.contains(token), "{md}");
    }
    q["arguments"]["format"] = json!("full");
    q["arguments"]["limit"] = json!(7);
    let small = structured(&mcp.request("tools/call", q.clone()));
    assert_eq!(
        small["receiver_context"]["rows"].as_array().unwrap().len(),
        7
    );
    q["arguments"]["detail"] = json!("facts");
    let default_page = structured(&mcp.request("tools/call", q));
    assert!(default_page.get("receiver_context").is_none());
    assert_eq!(small["review"]["sites"], default_page["review"]["sites"]);
}

#[test]
fn interrupted_definition_resumes_at_the_unanswered_token_only_after_progress() {
    let f = page_project(5);
    let mut q = json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full","limit":50}});
    let mut stopped = Mcp::new(&f, "prime-budget-interrupt");
    let first = structured(&stopped.request("tools/call", q.clone()));
    let page = &first["review"];
    assert_eq!(page["truncated"], true);
    assert_eq!(page["sites"].as_array().unwrap().len(), 2, "{page}");
    let checks = &page["semantic"]["definition_checks"];
    assert_eq!(checks["checked"], 3);
    assert_eq!(checks["unknown"], 1);
    assert_eq!(checks["interrupted"], true);
    assert_eq!(checks["skipped"], 3);
    let next = page["next_cursor"]
        .as_str()
        .unwrap_or_else(|| panic!("{page}"));
    q["arguments"]["cursor"] = json!(next);
    let stuck = structured(&stopped.request("tools/call", q.clone()));
    let retry = &stuck["review"];
    assert_eq!(
        retry["semantic"]["definition_checks"]["interrupted"], true,
        "{retry}"
    );
    assert!(retry["sites"].as_array().unwrap().is_empty());
    assert!(retry.get("next_cursor").is_none());
    drop(stopped);
    let mut ok = Mcp::new(&f, "prime-budget");
    let last = structured(&ok.request("tools/call", q));
    let lines = last["review"]["sites"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["evidence"]["start_line"].as_u64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(lines, vec![5, 6, 7], "{last}");
    assert!(last["review"].get("next_cursor").is_none());
    assert_eq!(last["review"]["semantic"]["definition_checks"]["other"], 1);
}

#[test]
fn interrupted_definition_group_preserves_overflow_and_rechecks_sources() {
    let f = distinct_method_files(false);
    let mut q = json!({"name":"impact","arguments":{"symbol":"target","detail":"context","format":"full","limit":1}});
    let mut mcp = Mcp::new(&f, "prime-scoped-files-stop");
    let first = structured(&mcp.request("tools/call", q.clone()));
    let page = &first["direct_calls"];
    let report = &page["semantic"]["definition_checks"];
    assert_eq!(report["interrupted"], true, "{first}");
    assert_eq!(report["matched"], 2, "{first}");
    assert_eq!(report["checked"], 3);
    assert_eq!(report["unknown"], 1);
    assert_eq!(report["skipped"], 2);
    assert_eq!(page["sites"].as_array().unwrap().len(), 1);
    assert_eq!(page["continuation"]["matched_not_shown"], 1, "{first}");
    assert_eq!(page["continuation"]["unchecked"], 3);
    let cursor = page["next_cursor"].as_str().unwrap();
    q["arguments"]["cursor"] = json!(cursor);
    q["arguments"]["limit"] = json!(10);
    let second = structured(&mcp.request("tools/call", q.clone()));
    let second = &second["direct_calls"];
    assert_eq!(second["sites"].as_array().unwrap().len(), 1);
    assert_ne!(
        page["sites"][0]["target_id"],
        second["sites"][0]["target_id"]
    );
    assert_eq!(second["semantic"]["definition_checks"]["interrupted"], true);
    let retry = second["next_cursor"].as_str().unwrap();
    assert_ne!(retry, cursor);
    q["arguments"]["cursor"] = json!(retry);
    let stuck = structured(&mcp.request("tools/call", q.clone()));
    assert_eq!(
        stuck["direct_calls"]["semantic"]["definition_checks"]["interrupted"],
        true
    );
    assert!(stuck["direct_calls"].get("next_cursor").is_none());
    drop(mcp);
    let mut ok = Mcp::new(&f, "prime-scoped-files");
    let last = structured(&ok.request("tools/call", q.clone()));
    let end = &last["direct_calls"];
    assert_eq!(end["semantic"]["definition_checks"]["checked"], 3, "{last}");
    assert!(end["sites"].as_array().unwrap().is_empty());
    assert!(end.get("next_cursor").is_none());
    fs::write(
        f.root.join("b.ts"),
        "export class B { target() {return 1} }\n",
    )
    .unwrap();
    assert_eq!(
        structured(&ok.request("tools/call", q))["status"],
        "stale_cursor"
    );
}

#[test]
fn semantic_pages_resume_across_budgets_with_source_checks() {
    let f = page_project(71);
    let mut mcp = Mcp::new(&f, "prime-budget");
    let mut q = json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full","limit":50}});
    let first = structured(&mcp.request("tools/call", q.clone()));
    let review = &first["review"];
    assert_eq!(review["sites"].as_array().unwrap().len(), 50);
    assert_eq!(review["truncated"], true);
    assert!(first["traversal"]["exhausted"].as_bool().unwrap());
    let cursor = review["next_cursor"]
        .as_str()
        .expect("semantic continuation")
        .to_owned();
    let mut all = review["sites"].as_array().unwrap().clone();
    q["arguments"]["cursor"] = json!(cursor);
    q["arguments"]["limit"] = json!(7);
    let second = structured(&mcp.request("tools/call", q.clone()));
    assert_eq!(second["section"], "review");
    assert_eq!(second["review"]["sites"].as_array().unwrap().len(), 7);
    assert_eq!(second["review"]["truncated"], true);
    for k in ["traversal", "affected", "tests"] {
        assert!(second.get(k).is_none());
    }
    all.extend(
        second["review"]["sites"]
            .as_array()
            .unwrap()
            .iter()
            .cloned(),
    );
    let next = second["review"]["next_cursor"].as_str().unwrap().to_owned();
    assert_ne!(cursor, next);
    drop(mcp);
    let mut mcp = Mcp::new(&f, "prime-budget");
    let mut last = q.clone();
    last["arguments"]["cursor"] = json!(next);
    last["arguments"]["limit"] = json!(50);
    let last = structured(&mcp.request("tools/call", last));
    assert!(last["review"].get("next_cursor").is_none(), "{last}");
    assert_eq!(last["review"]["semantic"]["definition_checks"]["other"], 1);
    assert_eq!(last["review"]["truncated"], false);
    all.extend(last["review"]["sites"].as_array().unwrap().iter().cloned());
    let mut lines = Vec::new();
    for site in &all {
        assert_eq!(site["match_kind"], "call_definition");
        assert_eq!(site["evidence"]["file_path"], "dispatch.ts");
        assert_eq!(site["evidence"]["confidence"], "semantic");
        assert_eq!(site["start_column"], 2);
        assert_eq!(site["end_column"], 8);
        assert_eq!(site["caller"]["name"], "use");
        lines.push(site["evidence"]["start_line"].as_u64().unwrap());
    }
    lines.sort_unstable();
    assert_eq!(lines, (3..74).collect::<Vec<u64>>());
    let definitions = f
        .audit()
        .into_iter()
        .filter(|ev| ev["method"] == "textDocument/definition")
        .count();
    assert_eq!(definitions, 72, "restart must not recheck earlier tokens");
    for fmt in ["compact", "markdown"] {
        let mut md = q.clone();
        md["arguments"]["format"] = json!(fmt);
        let response = mcp.request("tools/call", md);
        let text = response["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("next_cursor")
                && text.contains("call_definition")
                && text.contains("semantic"),
            "{text}"
        );
    }
    let mut wrong = q.clone();
    wrong["arguments"]["file_path"] = json!("other.ts");
    assert_eq!(mcp.request("tools/call", wrong)["isError"], true);
    let mut corrupt = q.clone();
    corrupt["arguments"]["cursor"] = json!(format!("{cursor}X"));
    assert_eq!(mcp.request("tools/call", corrupt)["isError"], true);
    drop(mcp);
    let mut changed = Mcp::new(&f, "prime-shift");
    let stale = structured(&changed.request("tools/call", q.clone()));
    assert_eq!(stale["status"], "stale_cursor", "rank drift");
    assert!(stale.get("review").is_none());
    drop(changed);
    let mut lost = Mcp::new(&f, "success");
    let failed = structured(&lost.request("tools/call", q.clone()));
    assert_eq!(failed["status"], "review_unavailable");
    assert_eq!(failed["review"]["sites"], json!([]));
    assert!(failed["review"].get("next_cursor").is_none());
    drop(lost);
    let mut mcp = Mcp::new(&f, "prime-budget");
    let path = f.root.join("other.ts");
    let time = fs::metadata(&path).unwrap().modified().unwrap();
    let before = fs::read_to_string(&path).unwrap();
    fs::write(&path, before.replace("y.target()", "y.change()")).unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(time)
        .unwrap();
    let stale = structured(&mcp.request("tools/call", q));
    assert_eq!(stale["status"], "stale_cursor");
    assert!(stale.get("review").is_none());
    drop(mcp);
    f.assert_processes_stopped();
}

#[test]
fn semantic_pages_advance_over_a_full_batch_of_negative_receivers() {
    let f = page_project(67);
    let mut mcp = Mcp::new(&f, "prime-last");
    let mut q = json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full","limit":2}});
    let first = structured(&mcp.request("tools/call", q.clone()));
    let initial = &first["review"];
    assert_eq!(initial["semantic"]["definition_checks"]["checked"], 64);
    assert_eq!(initial["sites"], json!([]));
    q["arguments"]["cursor"] = json!(initial["next_cursor"].as_str().unwrap());
    let last = structured(&mcp.request("tools/call", q));
    assert!(last["review"].get("next_cursor").is_none());
    assert_eq!(last["review"]["sites"].as_array().unwrap().len(), 1);
    assert_eq!(last["review"]["sites"][0]["evidence"]["start_line"], 69);
    assert_eq!(last["review"]["semantic"]["definition_checks"]["other"], 3);
    assert!(last.get("tests").is_none());
    drop(mcp);
    f.assert_processes_stopped();
}

#[test]
fn semantic_pages_only_attach_empty_definition_hints_on_the_checked_page() {
    let f = page_project(0);
    fs::write(
        f.root.join("caller.ts"),
        format!(
            "import type {{Signal}} from './dispatch'\nfunction run(x:Signal) {{\n{} }}\n",
            "x.target();\n".repeat(70)
        ),
    )
    .unwrap();
    let mut mcp = Mcp::new(&f, "prime-empty");
    let mut req = json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full","limit":50}});
    let first = structured(&mcp.request("tools/call", req.clone()));
    let r = &first["review"];
    assert_eq!(r["sites"].as_array().unwrap().len(), 50);
    assert_eq!(r["semantic"]["definition_checks"]["matched"], 0);
    req["arguments"]["cursor"] = json!(r["next_cursor"].as_str().unwrap());
    let second = structured(&mcp.request("tools/call", req));
    assert!(second.get("tests").is_none());
    assert!(second["review"].get("next_cursor").is_none());
    let sites = second["review"]["sites"].as_array().unwrap();
    assert_eq!(sites.len(), 20);
    let mut lines = std::collections::BTreeSet::new();
    for site in r["sites"].as_array().unwrap().iter().chain(sites) {
        assert_eq!(site["evidence"]["confidence"], "conditional");
        assert_eq!(site["match_kind"], "typescript_parameter");
        assert_eq!(site["evidence"]["file_path"], "caller.ts");
        assert!(lines.insert(site["evidence"]["start_line"].as_u64().unwrap()));
    }
    assert_eq!(lines, (3..=72).collect());
    assert_eq!(
        second["review"]["semantic"]["definition_checks"]["matched"],
        0
    );
}

#[test]
fn ambiguous_ts_only_attaches_empty_lookups_to_their_annotated_declaration() {
    let fixture = mixed_typescript_fixture();
    fs::write(
        fixture.root.join("dispatch.ts"),
        "export class Signal { target() {} }\nexport class Sender { target() {} }\n",
    )
    .unwrap();
    let path = fixture.root.join("caller.ts");
    let original = fs::read_to_string(&path).unwrap();
    // On line 3 both spelling and UTF-16 column occur in decoy.ts, which
    // has a conflicting definition. Do not transfer the empty response.
    for name in ["Sender", "Signal"] {
        fs::write(&path, original.replace("Signal", name)).unwrap();
        let mut mcp = Mcp::new(&fixture, "prime-mixed");
        let mut req = json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full"}});
        let body = structured(&mcp.request("tools/call", req.clone()));
        assert_eq!(body["status"], "ambiguous");
        for key in ["definition", "affected", "tests", "traversal", "review"] {
            assert!(body.get(key).is_none());
        }
        let direct = &body["direct_calls"];
        assert_eq!(
            direct["semantic"]["definition_checks"],
            json!({"checked":8,"matched":1,"other":3,"empty":2,"unknown":4,"skipped":0}),
            "{body}"
        );
        let confirmed = direct["sites"].as_array().unwrap();
        assert_eq!(confirmed.len(), 1);
        assert_eq!(confirmed[0]["target_id"], "method:dispatch.ts:target:1");
        assert_eq!(confirmed[0]["start_column"], 25);
        assert_eq!(confirmed[0]["evidence"]["confidence"], "semantic");
        let conditional = &body["conditional_calls"];
        let hints = conditional["sites"]
            .as_array()
            .unwrap_or_else(|| panic!("{body}"));
        let expected = if name == "Sender" {
            "method:dispatch.ts:target:2"
        } else {
            "method:dispatch.ts:target:1"
        };
        assert_eq!(hints.len(), 2, "{body}");
        for (hint, pos) in hints.iter().zip(["2:58", "3:7"]) {
            assert_eq!(hint["match_kind"], "typescript_parameter");
            assert_eq!(hint["target_id"], expected);
            assert_eq!(hint["evidence"]["confidence"], "conditional");
            assert_eq!(hint["evidence"]["file_path"], "caller.ts");
            assert_eq!(hint["call_position"], pos);
            assert!(hint["receiver_binding"].as_str().unwrap().contains(name));
        }
        assert_eq!(conditional["truncated"], false);
        req["arguments"]["format"] = json!("markdown");
        let md = mcp.request("tools/call", req.clone());
        let view = md["content"][0]["text"].as_str().unwrap();
        for x in [
            "conditional_calls",
            "direct_calls",
            expected,
            "empty definition",
            "2:58",
            "3:7",
            "call_definition",
            "within",
            "typescript_parameter",
        ] {
            assert!(view.contains(x), "{x} {view}");
        }
        req["arguments"]["format"] = json!("full");
        req["arguments"]["limit"] = json!(2);
        let small = structured(&mcp.request("tools/call", req.clone()));
        assert_eq!(small["direct_calls"]["sites"].as_array().unwrap().len(), 1);
        assert_eq!(small["conditional_calls"]["truncated"], true);
        assert_eq!(
            small["conditional_calls"]["sites"].as_array().unwrap(),
            &hints[..1]
        );
        req["arguments"]["limit"] = json!(1);
        let full = structured(&mcp.request("tools/call", req.clone()));
        assert_eq!(full["direct_calls"]["sites"], direct["sites"]);
        assert!(full.get("conditional_calls").is_none());
        assert_eq!(full["direct_calls"]["truncated"], true);
    }
}

#[test]
fn ambiguous_ts_conflicts_and_edited_sources_do_not_reuse_an_empty_hint() {
    for mode in [
        "prime-budget",
        "prime-siblings",
        "prime-error",
        "prime-edited",
        "prime-stale",
    ] {
        let fixture = mixed_typescript_fixture();
        fs::write(
            fixture.root.join("dispatch.ts"),
            "export class Signal { target() {} }\nexport class Sender { target() {} }\n",
        )
        .unwrap();
        let mut mcp = Mcp::new(&fixture, mode);
        let req = json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full"}});
        let body = structured(&mcp.request("tools/call", req));
        assert_eq!(body["status"], "ambiguous");
        let data = &body["direct_calls"];
        assert_eq!(data["sites"], json!([]), "{mode} {body}");
        let check = &data["semantic"];
        if mode == "prime-edited" || mode == "prime-stale" {
            assert_eq!(check["status"], "failed", "{mode} {body}");
        } else {
            assert_eq!(check["status"], "ok", "{mode} {body}");
            assert!(check["definition_checks"].get("empty").is_none());
        }
        // A failed workspace check may still show an independent annotation
        // in a different, hash-verified file, but never a changed file or
        // any annotation attributed to an empty definition.
        if let Some(hints) = body.get("conditional_calls") {
            assert_eq!(mode, "prime-edited", "{mode} {body}");
            assert!(!hints["note"].as_str().unwrap().contains("empty definition"));
            for s in hints["sites"].as_array().unwrap() {
                assert_eq!(s["evidence"]["file_path"], "decoy.ts");
                assert_eq!(s["evidence"]["confidence"], "conditional");
            }
        }
    }
}

#[test]
fn typescript_import_navigation_distinguishes_directory_from_index_file() {
    for mode in [
        "prime-folder-dir",
        "prime-folder-file",
        "prime-folder-many",
        "prime-folder-null",
        "prime-folder-other",
        "prime-folder-error",
        "prime-folder-timeout",
        "prime-folder-edit",
    ] {
        let fixture = Fixture::new(false);
        #[cfg(windows)]
        let (stub, command) = ("pyright-langserver.cmd", "typescript-language-server.cmd");
        #[cfg(unix)]
        let (stub, command) = ("pyright-langserver", "typescript-language-server");
        fs::copy(fixture.bin.join(stub), fixture.bin.join(command)).unwrap();
        fs::create_dir(fixture.root.join("pkg")).unwrap();
        fs::write(
            fixture.root.join("pkg/index.ts"),
            "export class Signal { target() {} }\n",
        )
        .unwrap();
        let line = "/*😀*/ import type {Signal as S} from './pkg'";
        let col = line.split("./pkg").next().unwrap().encode_utf16().count();
        fs::write(
            fixture.root.join("caller.ts"),
            format!("// imports\r\n{line}\r\nfunction run(x:S){{x.target();x.target()}}\r\n"),
        )
        .unwrap();
        let mut mcp = Mcp::new(&fixture, mode);
        let mut req = json!({"name":"impact","arguments":{"symbol":"target","file_path":"pkg/index.ts","format":"full"}});
        let body = structured(&mcp.request("tools/call", req.clone()));
        let review = &body["review"];
        let report = &review["semantic"];
        assert_eq!(report["status"], "ok", "{mode} {body}");
        assert_eq!(
            report["definition_checks"],
            json!({"checked":2,"empty":2,"unknown":2,"matched":0,"other":0,"skipped":0})
        );
        assert_eq!(body["tests"], json!([]));
        let sites = review["sites"].as_array().unwrap();
        if mode == "prime-folder-dir" {
            let hint = &report["import_check"];
            assert_eq!(hint["source"]["file_path"], "caller.ts", "{body}");
            assert_eq!(hint["source"]["start_line"], 2);
            assert_eq!(hint["source"]["start_column"], col);
            assert_eq!(
                hint["source"]["source_hash"],
                sites[0]["evidence"]["source_hash"]
            );
            assert_eq!(hint["module"], "./pkg");
            assert_eq!(hint["index"]["file_path"], "pkg/index.ts");
            assert_eq!(
                hint["index"]["source_hash"],
                body["definition"]["evidence"]["source_hash"]
            );
            assert_eq!(hint["navigation"], "directory");
            assert!(hint["note"].as_str().unwrap().contains("moduleResolution"));
            req["arguments"]["format"] = json!("compact");
            let compact = structured(&mcp.request("tools/call", req.clone()));
            for proof in ["source", "index"] {
                let file = hint[proof]["file_path"].as_str().unwrap();
                assert_eq!(compact["source_hashes"][file], hint[proof]["source_hash"]);
            }
            req["arguments"]["format"] = json!("markdown");
            let md = mcp.request("tools/call", req);
            let view = md["content"][0]["text"].as_str().unwrap();
            assert!(!view.contains(hint["index"]["source_hash"].as_str().unwrap()));
            for name in [
                "import_check",
                "caller.ts",
                "pkg/index.ts",
                "directory",
                "moduleResolution",
                "conditional",
            ] {
                assert!(view.contains(name), "{name} {view}");
            }
        } else {
            assert!(report.get("import_check").is_none(), "{mode} {body}");
        }
        if mode == "prime-folder-edit" {
            assert!(sites.is_empty(), "{body}");
        } else {
            assert_eq!(sites.len(), 2, "{mode} {body}");
            assert!(sites
                .iter()
                .all(|s| s["evidence"]["confidence"] == "conditional"));
        }
        let log = fixture.audit();
        let calls: Vec<_> = log
            .iter()
            .filter(|r| r["method"] == "textDocument/definition")
            .collect();
        assert_eq!(
            calls.len(),
            if mode == "prime-folder-dir" { 9 } else { 3 },
            "{mode} {log:?}"
        );
        assert_eq!(calls[2]["position"], json!({"line":1,"character":col}));
    }
}

fn many_targets(f: &Fixture) {
    // Repeated names precede the selected declaration in the index.
    let declarations = (0..40)
        .map(|i| format!("class Other{i} {{ target() {{}} }}\n"))
        .collect::<String>();
    fs::write(f.root.join("aaa.ts"), declarations).unwrap();
}

#[test]
fn overflow_review_checks_only_the_position_with_one_matching_definition() {
    let f = mixed_typescript_fixture();
    many_targets(&f);
    let mut mcp = Mcp::new(&f, "prime-mixed");
    let mut req = json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full"}});
    let body = structured(&mcp.request("tools/call", req.clone()));
    let review = &body["review"];
    // The fixtures offer one correct, one wrong, multiple, empty and malformed
    // replies, as well as a decoy with an identical token and annotation.
    assert_eq!(
        review["semantic"]["definition_checks"],
        json!({"checked":8,"matched":1,"other":3,"empty":2,"unknown":4,"skipped":0}),
        "{body}"
    );
    let sites = review["sites"].as_array().unwrap();
    assert_eq!(sites.len(), 1, "never borrow a sibling's annotation");
    assert_eq!(sites[0]["match_kind"], "call_definition");
    assert_eq!(sites[0]["evidence"]["file_path"], "caller.ts");
    assert_eq!(sites[0]["start_column"], 25);
    assert_eq!(sites[0]["caller"]["name"], "run");
    assert_eq!(sites[0]["evidence"]["confidence"], "semantic");
    assert_only_type_imports(&body);
    assert_eq!(body["tests"], json!([]));
    req["arguments"]["format"] = json!("markdown");
    let md = mcp.request("tools/call", req);
    let text = md["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("call_definition") && text.contains("caller.ts:2"),
        "{text}"
    );
}

#[test]
fn overflow_review_requires_definition_support_and_current_files() {
    for mode in ["refs-only", "prime-empty", "prime-edited"] {
        let f = mixed_typescript_fixture();
        many_targets(&f);
        let mut mcp = Mcp::new(&f, mode);
        let req = json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full"}});
        let body = structured(&mcp.request("tools/call", req));
        let review = &body["review"];
        let status = match mode {
            "refs-only" => "not_applicable",
            "prime-edited" => "failed",
            _ => "ok",
        };
        assert_eq!(review["semantic"]["status"], status, "{mode}: {body}");
        assert_eq!(review["sites"], json!([]), "{mode}: {review}");
        assert!(review.get("next_cursor").is_none());
        assert_only_type_imports(&body);
        assert_eq!(body["tests"], json!([]));
    }
}

#[test]
fn overflow_review_continues_without_duplicating_tokens_or_stale_queries() {
    let f = page_project(67);
    many_targets(&f);
    let mut mcp = Mcp::new(&f, "prime-last");
    let mut req = json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full","limit":2}});
    let first = structured(&mcp.request("tools/call", req.clone()));
    assert_eq!(
        first["review"]["semantic"]["definition_checks"]["checked"], 64,
        "{first}"
    );
    assert_eq!(first["review"]["sites"], json!([]));
    req["arguments"]["cursor"] = first["review"]["next_cursor"].clone();
    assert!(req["arguments"]["cursor"].is_string());
    drop(mcp);
    let mut mcp = Mcp::new(&f, "prime-last");
    let second = structured(&mcp.request("tools/call", req.clone()));
    assert_eq!(second["section"], "review");
    assert_eq!(
        second["review"]["semantic"]["definition_checks"]["checked"], 4,
        "{second}"
    );
    assert_eq!(second["review"]["sites"].as_array().unwrap().len(), 1);
    assert_eq!(second["review"]["sites"][0]["evidence"]["start_line"], 69);
    assert!(second["review"].get("next_cursor").is_none());
    let file = f.root.join("aaa.ts");
    let time = fs::metadata(&file).unwrap().modified().unwrap();
    let old = fs::read_to_string(&file).unwrap();
    fs::write(&file, old.replace("target()", "absent()")).unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(time)
        .unwrap();
    let stale = structured(&mcp.request("tools/call", req));
    assert_eq!(stale["status"], "stale_cursor");
    assert!(stale.get("review").is_none());
}

#[test]
fn overflow_review_loads_late_callers_before_unrelated_files() {
    let f = mixed_typescript_fixture();
    many_targets(&f);
    for i in 0..75 {
        fs::write(
            f.root.join(format!("bbb{i}.ts")),
            format!("export const b{i}=1;\n"),
        )
        .unwrap();
    }
    // No import edge from this file to the requested owner.
    fs::write(
        f.root.join("caller.ts"),
        "export function run(x:any) {\n                       x.target()\n}\n",
    )
    .unwrap();
    let mut mcp = Mcp::new(&f, "prime-mixed");
    let req = json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full"}});
    let body = structured(&mcp.request("tools/call", req));
    let review = &body["review"];
    assert_eq!(
        review["semantic"]["workspace"]["loaded_files"], 64,
        "{body}"
    );
    assert_eq!(
        review["sites"][0]["evidence"]["file_path"], "caller.ts",
        "{review}"
    );
    assert_eq!(review["sites"][0]["match_kind"], "call_definition");
}

#[test]
fn large_script_review_primes_callers_and_rechecks_configuration_in_the_same_session() {
    let f = mixed_typescript_fixture();
    many_targets(&f);
    for i in 0..266 {
        fs::write(
            f.root.join(format!("bbb{i}.ts")),
            format!("export const b{i}=1;\n"),
        )
        .unwrap();
    }
    fs::write(
        f.root.join("caller.ts"),
        "export function run(x:any) {\n                       x.target()\n}\n",
    )
    .unwrap();
    let mut mcp = Mcp::new(&f, "prime-mixed");
    let req = json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full"}});
    let config = f.root.join("tsconfig.json");
    for configured in [false, true, false] {
        if configured {
            fs::write(&config, "{}").unwrap();
        } else if config.exists() {
            fs::remove_file(&config).unwrap();
        }
        let response = structured(&mcp.request("tools/call", req.clone()));
        let review = &response["review"];
        let workspace = &review["semantic"]["workspace"];
        let indexed = workspace["indexed_files"].as_u64().unwrap();
        let loaded = workspace["loaded_files"].as_u64().unwrap();
        assert!(indexed > 256, "{response}");
        assert_eq!(workspace["partial"], true);
        assert_eq!(workspace["omitted_files"], indexed - loaded);
        assert_eq!(workspace["checked_files"], loaded);
        assert_eq!(workspace["read_bytes"], workspace["loaded_bytes"]);
        if configured {
            // The review must see both the valid caller and the same-spelling decoy.
            assert_eq!(loaded, 3, "{response}");
        } else {
            assert_eq!(loaded, 64, "{response}");
        }
        let sites = review["sites"].as_array().unwrap();
        assert_eq!(sites.len(), 1, "{response}");
        assert_eq!(sites[0]["evidence"]["file_path"], "caller.ts");
        assert_eq!(sites[0]["match_kind"], "call_definition");
    }
}

#[test]
fn overflow_review_distinguishes_siblings_with_and_without_unreadable_files() {
    for partial in [false, true] {
        let f = mixed_typescript_fixture();
        many_targets(&f);
        fs::write(
            f.root.join("dispatch.ts"),
            "export class Signal { target() {} }\nexport class Sender { target() {} }\n",
        )
        .unwrap();
        if partial {
            fs::write(f.root.join("unreadable.ts"), [0xff, 0xfe]).unwrap();
        }
        let mut mcp = Mcp::new(&f, "prime-mixed");
        let mut req = json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full"}});
        let body = structured(&mcp.request("tools/call", req.clone()));
        assert_eq!(
            body["freshness"]["status"],
            if partial { "partial" } else { "fresh" }
        );
        assert_eq!(body["status"], "ambiguous");
        for key in [
            "definition",
            "tests",
            "affected",
            "traversal",
            "review",
            "conditional_calls",
        ] {
            assert!(body.get(key).is_none(), "{key} {body}");
        }
        let direct = &body["direct_calls"];
        assert_eq!(
            direct["semantic"]["definition_checks"]["matched"], 1,
            "{body}"
        );
        assert_eq!(direct["sites"].as_array().unwrap().len(), 1);
        let site = &direct["sites"][0];
        assert_eq!(site["target_id"], "method:dispatch.ts:target:1");
        assert_eq!(site["start_column"], 25);
        assert_eq!(site["evidence"]["confidence"], "semantic");
        if partial {
            assert_eq!(direct["truncated"], true);
            assert!(direct["note"].as_str().unwrap().contains("partial"));
        }
        req["arguments"]["symbol"] = json!("method:dispatch.ts:target:2");
        let other = structured(&mcp.request("tools/call", req.clone()));
        assert_eq!(other["review"]["sites"], json!([]), "{other}");
        req["arguments"]["symbol"] = json!("method:dispatch.ts:target:1");
        let exact = structured(&mcp.request("tools/call", req));
        assert_eq!(exact["review"]["sites"][0]["start_column"], 25, "{exact}");
        if partial {
            assert_eq!(exact["review"]["truncated"], true);
            assert!(exact["review"].get("next_cursor").is_none());
        }
    }
}

#[test]
fn overflow_review_does_not_attach_references_to_partial_or_changed_siblings() {
    for mode in ["prime-edited", "refs-only", "prime-empty"] {
        let f = mixed_typescript_fixture();
        many_targets(&f);
        fs::write(
            f.root.join("dispatch.ts"),
            "export class Signal { target() {} }\nexport class Sender { target() {} }\n",
        )
        .unwrap();
        fs::write(f.root.join("unreadable.ts"), [0xff, 0xfe]).unwrap();
        let mut mcp = Mcp::new(&f, mode);
        let req = json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","format":"full"}});
        let body = structured(&mcp.request("tools/call", req));
        assert_eq!(body["status"], "ambiguous");
        assert_eq!(body["direct_calls"]["sites"], json!([]), "{mode}: {body}");
        assert!(body.get("conditional_calls").is_none());
        assert!(body.get("tests").is_none());
    }
}

#[test]
fn optional_implementation_timeout_keeps_verified_tokens_but_not_stale_sources() {
    for mode in ["prime-impl-timeout", "prime-impl-timeout-stale"] {
        let fixture = Fixture::new(false);
        #[cfg(windows)]
        let (stub, command) = ("pyright-langserver.cmd", "typescript-language-server.cmd");
        #[cfg(unix)]
        let (stub, command) = ("pyright-langserver", "typescript-language-server");
        fs::copy(fixture.bin.join(stub), fixture.bin.join(command)).unwrap();
        fs::write(
            fixture.root.join("dispatch.ts"),
            "export class First { target() {} }\nexport class Second { target() {} }\n",
        )
        .unwrap();
        fs::write(
            fixture.root.join("caller.ts"),
            "function run(x:any,y:any){x.target(); y.target();}\n",
        )
        .unwrap();
        let mut mcp = Mcp::new(&fixture, mode);
        let req = json!({"name":"impact","arguments":{"symbol":"target","file_path":"dispatch.ts","max_depth":1,"limit":10,"format":"full"}});
        let body = structured(&mcp.request("tools/call", req));
        assert_eq!(body["status"], "ambiguous");
        for key in ["definition", "affected", "tests", "review"] {
            assert!(body.get(key).is_none());
        }
        let calls = &body["direct_calls"];
        let sites = calls["sites"].as_array().unwrap();
        let log = fixture.audit();
        for (method, count) in [
            ("initialize", 1),
            ("textDocument/definition", 2),
            ("textDocument/implementation", 1),
        ] {
            assert_eq!(
                log.iter().filter(|r| r["method"] == method).count(),
                count,
                "{log:?}"
            );
        }
        if mode.ends_with("-stale") {
            assert!(sites.is_empty(), "{calls}");
            assert_eq!(calls["semantic"]["status"], "failed");
            assert!(
                calls["semantic"]["message"]
                    .as_str()
                    .is_some_and(|s| s.contains("changed")),
                "{calls}"
            );
            continue;
        }
        assert_eq!(sites.len(), 2, "{calls}");
        assert_eq!(calls["semantic"]["definition_checks"]["matched"], 2);
        for (i, s) in sites.iter().enumerate() {
            assert_eq!(s["evidence"]["confidence"], "semantic");
            assert_eq!(s["match_kind"], "call_definition");
            assert_eq!(s["implementation_lookup"], "unknown");
            assert_eq!(s["start_column"], 28 + 12 * i);
            assert_eq!(
                s["target_id"],
                format!("method:dispatch.ts:target:{}", i + 1)
            );
        }
    }
}

#[test]
fn checked_member_context_matches_only_the_verified_token() {
    for (mode, group) in [("prime-siblings", true), ("prime-ok", false)] {
        let fixture = Fixture::new(false);
        #[cfg(windows)]
        let (stub, command) = ("pyright-langserver.cmd", "typescript-language-server.cmd");
        #[cfg(unix)]
        let (stub, command) = ("pyright-langserver", "typescript-language-server");
        fs::copy(fixture.bin.join(stub), fixture.bin.join(command)).unwrap();
        let mut defs = "export class First { target() {} }\n".to_owned();
        if group {
            defs.push_str("export class Second { target() {} }\n");
        }
        fs::write(fixture.root.join("dispatch.ts"), defs).unwrap();
        fs::write(fixture.root.join("caller.ts"),"function run(x:any,y:any){x.target(); y.target('not_for_display');\n x.target();\n y.target();\n x.target('not_for_display'); }\n").unwrap();
        let mut mcp = Mcp::new(&fixture, mode);
        let mut req = json!({"name":"impact","arguments":{"file_path":"dispatch.ts","symbol":"target","format":"full","limit":10}});
        let earlier = structured(&mcp.request("tools/call", req.clone()));
        assert!(earlier.get("receiver_context").is_none());
        req["arguments"]["detail"] = json!("context");
        let body = structured(&mcp.request("tools/call", req.clone()));
        let field = if group { "direct_calls" } else { "review" };
        let sites = body[field]["sites"].as_array().unwrap();
        assert_eq!(sites.len(), 2, "{body}");
        assert_eq!(earlier[field]["sites"], body[field]["sites"]);
        let rows = body["receiver_context"]["rows"]
            .as_array()
            .unwrap_or_else(|| panic!("{body}"));
        assert_eq!(rows.len(), 2, "{body}");
        assert_eq!(body["receiver_context"]["omitted"], 0);
        assert_eq!(rows[0]["position"], "1:28");
        assert_eq!(rows[0]["syntax"], "x.target");
        assert_eq!(rows[1]["position"], if group { "1:40" } else { "4:3" });
        assert_eq!(
            rows[1]["syntax"],
            if group { "y.target" } else { "x.target" }
        );
        for (row, site) in rows.iter().zip(sites) {
            assert_eq!(row["file_path"], "caller.ts");
            assert_eq!(row["source_hash"], site["evidence"]["source_hash"]);
            assert_eq!(row["target_id"], site["target_id"]);
            if group {
                assert_eq!(row["confidence"], "semantic");
            }
        }
        assert!(!body["receiver_context"]
            .to_string()
            .contains("not_for_display"));
        req["arguments"]["format"] = json!("markdown");
        let view = mcp.request("tools/call", req);
        let text = view["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("x.target") && text.contains("1:28"), "{text}");
        assert!(
            text.lines()
                .any(|l| l.contains("x.target") && l.contains("caller.ts:1:28..34")),
            "{text}"
        );
        assert_eq!(
            text.matches("x.target").count(),
            if group { 1 } else { 2 },
            "{text}"
        );
        assert_eq!(text.contains("y.target"), group, "{text}");
        assert!(!text.contains("not_for_display"));
    }
}

fn distinct_method_files(py: bool) -> Fixture {
    let f = Fixture::new(false);
    if py {
        for c in ["A", "B"] {
            fs::write(
                f.root.join(format!("{}.py", c.to_lowercase())),
                format!("class {c}:\n    def target(self): pass\n"),
            )
            .unwrap();
        }
        fs::write(f.root.join("caller.py"),"def run(x,y):\n  x.target(); y.target('param_elided')\n  x.target()\n  y.target()\n  x.target()\n").unwrap();
    } else {
        #[cfg(windows)]
        let (stub, command) = ("pyright-langserver.cmd", "typescript-language-server.cmd");
        #[cfg(unix)]
        let (stub, command) = ("pyright-langserver", "typescript-language-server");
        fs::copy(f.bin.join(stub), f.bin.join(command)).unwrap();
        for c in ["A", "B"] {
            fs::write(
                f.root.join(format!("{}.ts", c.to_lowercase())),
                format!("export class {c} {{ target() {{}} }}\n"),
            )
            .unwrap();
        }
        fs::write(f.root.join("caller.ts"),"function run(x:any,y:any){\n  x.target(); y.target('param_elided');\n  x.target();\n  y.target();\n  x.target();\n}\n").unwrap();
    }
    f
}

#[test]
fn checked_script_overflow_spreads_across_targets_and_files_once() {
    let f = distinct_method_files(false);
    for file in ["caller.ts", "later.ts"] {
        let data = format!(
            "function run(x:any,y:any){{\n{}  y.target();\n}}\n",
            "  x.target();\n".repeat(4)
        );
        fs::write(f.root.join(file), data).unwrap();
    }
    for limit in [2, 4, 10, 11] {
        let mut mcp = Mcp::new(&f, "prime-scoped-files-spread");
        let mut q = json!({"name":"impact","arguments":{"symbol":"target","detail":"context","format":"full","limit":limit}});
        let mut seen = std::collections::BTreeSet::new();
        for page in 0..6 {
            let value = structured(&mcp.request("tools/call", q.clone()));
            assert_eq!(value["status"], "ambiguous");
            let direct = &value["direct_calls"];
            let rows = direct["sites"].as_array().unwrap();
            let mut pairs = std::collections::BTreeSet::new();
            let mut names = std::collections::BTreeSet::new();
            for row in rows {
                let e = &row["evidence"];
                assert_eq!(e["confidence"], "semantic");
                let line = e["start_line"].as_u64().unwrap();
                let path = e["file_path"].as_str().unwrap();
                let name = row["target_id"].as_str().unwrap();
                assert_eq!(
                    name,
                    if line == 6 {
                        "method:b.ts:target:1"
                    } else {
                        "method:a.ts:target:1"
                    }
                );
                pairs.insert((path, name));
                names.insert(name);
                assert!(seen.insert((path.to_string(), line)), "{value}");
            }
            if page == 0 {
                assert_eq!(rows.len(), limit.min(10));
                assert_eq!(names.len(), 2);
                assert_eq!(pairs.len(), limit.min(4));
                assert_eq!(direct["semantic"]["definition_checks"]["checked"], 10);
                if limit < 10 {
                    assert_eq!(direct["continuation"]["matched_not_shown"], 10 - limit);
                }
            }
            let Some(next) = direct["next_cursor"].as_str() else {
                break;
            };
            assert!(page < 5);
            q["arguments"]["cursor"] = json!(next);
        }
        assert_eq!(seen.len(), 10);
    }
}

#[test]
fn wide_script_context_checks_a_visible_subset_and_discloses_both_limits() {
    for copies in [31, 47, 61] {
        let f = distinct_method_files(false);
        let filler = (0..copies)
            .map(|i| format!("class Rest{i} {{ target() {{}} }}\n"))
            .collect::<String>();
        fs::write(f.root.join("zzz.ts"), filler).unwrap();
        let mut mcp = Mcp::new(&f, "prime-scoped-files");
        let mut q =
            json!({"name":"impact","arguments":{"symbol":"target","format":"full","limit":1}});
        let plain = structured(&mcp.request("tools/call", q.clone()));
        assert_eq!(plain["status"], "ambiguous");
        assert!(plain.get("direct_calls").is_none());
        assert!(!f.audit().iter().any(|a| a["method"] == "initialize"));
        q["arguments"]["detail"] = json!("context");
        let first = structured(&mcp.request("tools/call", q.clone()));
        assert_eq!(
            first["matches"].as_array().unwrap().len(),
            (copies + 3).min(50) // two TS methods and the Python function in lib.py
        );
        assert_eq!(first["matches"], plain["matches"]);
        let mut page = first.clone();
        let mut found = std::collections::BTreeSet::new();
        for n in 0..3 {
            assert_eq!(page["status"], "ambiguous");
            let note = page["message"].as_str().unwrap();
            for text in [
                "first 32",
                "may be incomplete",
                "Paging",
                "exact id",
                "file_path",
            ] {
                assert!(note.contains(text), "{note}");
            }
            for key in [
                "definition",
                "tests",
                "affected",
                "traversal",
                "review",
                "conditional_calls",
            ] {
                assert!(page.get(key).is_none(), "{key} {page}");
            }
            let d = &page["direct_calls"];
            assert_eq!(d["truncated"], true, "{page}");
            for s in d["sites"].as_array().unwrap() {
                assert!(found.insert(s["target_id"].as_str().unwrap().to_owned()));
                assert_eq!(s["evidence"]["file_path"], "caller.ts");
                assert_eq!(s["evidence"]["start_line"], 2);
                assert_eq!(s["evidence"]["confidence"], "semantic");
                assert_eq!(s["match_kind"], "call_definition");
                assert!(s.get("receiver_binding").is_none());
            }
            let Some(next) = d["next_cursor"].as_str() else {
                break;
            };
            assert!(n < 2);
            q["arguments"]["cursor"] = json!(next);
            page = structured(&mcp.request("tools/call", q.clone()));
        }
        assert_eq!(
            found.into_iter().collect::<Vec<_>>(),
            ["method:a.ts:target:1", "method:b.ts:target:1"]
        );
        let cursor = first["direct_calls"]["next_cursor"].as_str().unwrap();
        if copies == 61 {
            for style in ["compact", "markdown"] {
                let output=mcp.request("tools/call",json!({"name":"impact","arguments":{"symbol":"target","format":style,"detail":"context"}}));
                let text = output["content"][0]["text"].as_str().unwrap();
                for needle in [
                    "first 32",
                    "may be incomplete",
                    "caller.ts",
                    "method:a.ts:target:1",
                    "method:b.ts:target:1",
                ] {
                    assert!(text.contains(needle), "{style} {needle} {text}");
                }
            }
        }
        fs::write(f.root.join("b.ts"), "export class Z { target() {} }\n").unwrap();
        q["arguments"]["cursor"] = json!(cursor);
        assert_eq!(
            structured(&mcp.request("tools/call", q))["status"],
            "stale_cursor"
        );
    }
}

#[test]
fn wide_script_context_excludes_unlisted_ineligible_and_stale_definitions() {
    for mode in [
        "prime-scoped-files",
        "prime-scoped-files-edit",
        "success",
        "variable",
        "partial",
        "mixed",
        "outside",
    ] {
        let f = distinct_method_files(false);
        let file = if mode == "outside" {
            "aaa.ts"
        } else {
            "zzz.ts"
        };
        let filler = (0..60)
            .map(|i| format!("class C{i} {{ target() {{}} }}\n"))
            .collect::<String>();
        fs::write(f.root.join(file), filler).unwrap();
        if mode == "mixed" {
            fs::write(f.root.join("a.py"), "class X:\n  def target(self): pass\n").unwrap();
        }
        if mode == "partial" {
            fs::write(f.root.join("bad.ts"), [0xff, 0xfe]).unwrap();
        }
        if mode == "variable" {
            fs::write(f.root.join("ab.ts"), "export const target = 3;\n").unwrap();
        }
        let script = match mode {
            "variable" | "mixed" | "partial" => "prime-scoped-files",
            "outside" => "prime-scoped-files-unlisted",
            _ => mode,
        };
        let mut mcp = Mcp::new(&f, script);
        let q = json!({"name":"impact","arguments":{"symbol":"target","format":"full","detail":"context"}});
        let body = structured(&mcp.request("tools/call", q));
        assert_eq!(body["status"], "ambiguous");
        assert!(body.get("conditional_calls").is_none());
        if mode == "mixed" {
            assert!(body.get("direct_calls").is_none());
            assert!(!f.audit().iter().any(|x| x["method"] == "initialize"));
            continue;
        }
        let d = &body["direct_calls"];
        assert_eq!(d["truncated"], true, "{mode} {body}");
        let rows = d["sites"].as_array().unwrap();
        if mode == "partial" {
            assert_eq!(body["freshness"]["status"], "partial");
            assert!(d.get("next_cursor").is_none() && body.get("receiver_context").is_none());
        }
        if mode == "outside" {
            assert!(body["matches"]
                .as_array()
                .unwrap()
                .iter()
                .all(|m| m["id"] != "method:b.ts:target:1"));
            assert_eq!(rows.len(), 1, "{body}");
            assert!(rows
                .iter()
                .all(|s| s["target_id"] == "method:a.ts:target:1"));
        } else {
            assert_eq!(
                rows.len(),
                if matches!(mode, "prime-scoped-files" | "partial" | "variable") {
                    2
                } else {
                    0
                },
                "{mode} {body}"
            );
        }
    }
}

#[test]
fn name_context_identifies_sibling_files_before_matching_equal_coordinates() {
    for py in [false, true] {
        let f = distinct_method_files(py);
        let mut mcp = Mcp::new(
            &f,
            if py {
                "prime-scoped-files-python"
            } else {
                "prime-scoped-files"
            },
        );
        let mut q = json!({"name":"impact","arguments":{"symbol":"target","format":"full"}});
        let plain = structured(&mcp.request("tools/call", q.clone()));
        assert_eq!(plain["status"], "ambiguous");
        assert!(plain.get("direct_calls").is_none());
        assert!(!f.audit().iter().any(|a| a["method"] == "initialize"));
        q["arguments"]["detail"] = json!("context");
        let body = structured(&mcp.request("tools/call", q.clone()));
        assert_eq!(body["status"], "ambiguous");
        assert_eq!(body["matches"], plain["matches"]);
        for k in [
            "definition",
            "affected",
            "tests",
            "traversal",
            "review",
            "conditional_calls",
        ] {
            assert!(body.get(k).is_none(), "{body}");
        }
        let (ext, line) = if py { ("py", 2) } else { ("ts", 1) };
        let direct = &body["direct_calls"];
        let sites = direct["sites"]
            .as_array()
            .unwrap_or_else(|| panic!("{body}"));
        assert_eq!(sites.len(), 2, "{body}");
        assert_eq!(
            direct["semantic"]["definition_checks"]["checked"], 5,
            "{body}"
        );
        let rows = body["receiver_context"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{body}");
        for (i, (label, x, col)) in [("a", "x", 4), ("b", "y", 16)].into_iter().enumerate() {
            let target = format!("method:{label}.{ext}:target:{line}");
            let site = sites
                .iter()
                .find(|item| item["target_id"] == target)
                .unwrap();
            assert_eq!(site["evidence"]["file_path"], format!("caller.{ext}"));
            assert_eq!(site["evidence"]["start_line"], 2);
            assert_eq!(site["start_column"], col);
            assert_eq!(site["evidence"]["confidence"], "semantic");
            assert_eq!(rows[i]["target_id"], target);
            assert_eq!(rows[i]["position"], format!("2:{col}"));
            assert_eq!(rows[i]["syntax"], format!("{x}.target"));
        }
        let log = f.audit();
        assert_eq!(
            log.iter().filter(|a| a["method"] == "initialize").count(),
            1
        );
        assert_eq!(
            log.iter()
                .filter(|a| a["method"] == "textDocument/definition")
                .count(),
            5
        );
        q["arguments"]["format"] = json!("markdown");
        let md = mcp.request("tools/call", q.clone());
        let md = md["content"][0]["text"].as_str().unwrap();
        for t in ["x.target", "y.target", "call_definition", "2:16"] {
            assert!(md.contains(t), "{md}")
        }
        for (i, (path, receiver)) in [("a", "x.target"), ("b", "y.target")]
            .into_iter()
            .enumerate()
        {
            let id = format!("method:{path}.{ext}:target:{line}");
            let label = format!("|M{}|", i + 1);
            assert!(
                md.lines().any(|s| s.contains(&id) && s.contains(&label)),
                "{md}"
            );
            assert!(
                md.lines()
                    .any(|s| s.contains(receiver) && s.contains(&label) && s.contains("caller.")),
                "{md}"
            );
            assert_eq!(md.matches(&id).count(), 1, "{md}");
        }
        assert!(!md.contains("param_elided"));
        q["arguments"]["format"] = json!("full");
        q["arguments"]["limit"] = json!(1);
        let first = structured(&mcp.request("tools/call", q.clone()));
        let cursor = first["direct_calls"]["next_cursor"]
            .as_str()
            .unwrap_or_else(|| panic!("{first}"));
        q["arguments"]["cursor"] = json!(cursor);
        let second = structured(&mcp.request("tools/call", q.clone()));
        assert_eq!(second["direct_calls"]["sites"].as_array().unwrap().len(), 1);
        assert_ne!(
            first["direct_calls"]["sites"][0]["target_id"],
            second["direct_calls"]["sites"][0]["target_id"]
        );
        assert!(
            second["direct_calls"].get("next_cursor").is_none(),
            "{second}"
        );
        fs::write(
            f.root.join(format!("b.{ext}")),
            if py {
                "class B:\n    def target(self): return 0\n"
            } else {
                "export class B { target() {return 0} }\n"
            },
        )
        .unwrap();
        let stale = structured(&mcp.request("tools/call", q));
        assert_eq!(stale["status"], "stale_cursor", "{stale}");
    }
}

#[test]
fn name_context_rechecks_nonanchor_files_and_never_borrows_references() {
    for mode in ["prime-scoped-files-edit", "success"] {
        let f = distinct_method_files(false);
        let mut mcp = Mcp::new(&f, mode);
        let q = json!({"name":"impact","arguments":{"symbol":"target","format":"full","detail":"context"}});
        let body = structured(&mcp.request("tools/call", q));
        assert_eq!(body["status"], "ambiguous");
        let calls = &body["direct_calls"];
        assert_eq!(
            calls["semantic"]["status"],
            if mode == "success" {
                "not_applicable"
            } else {
                "failed"
            },
            "{body}"
        );
        assert_eq!(calls["sites"], json!([]));
        assert!(body.get("receiver_context").is_none());
    }
}

#[test]
fn name_context_partial_requires_both_current_endpoints_and_excludes_static_or_pending() {
    for mode in ["prime-scoped-files", "prime-scoped-files-edit", "success"] {
        let f = distinct_method_files(false);
        fs::write(f.root.join("utf16.ts"), [0xff, 0xfe, 0, 0]).unwrap();
        let mut mcp = Mcp::new(&f, mode);
        let q = json!({"name":"impact","arguments":{"symbol":"target","format":"full","detail":"context"}});
        let b = structured(&mcp.request("tools/call", q));
        assert_eq!(b["status"], "ambiguous");
        assert_eq!(b["freshness"]["status"], "partial");
        let d = &b["direct_calls"];
        assert_eq!(d["truncated"], true, "{b}");
        assert!(d["note"].as_str().unwrap().contains("partial"));
        assert!(d.get("next_cursor").is_none());
        for k in [
            "tests",
            "affected",
            "conditional_calls",
            "receiver_context",
            "review",
            "traversal",
        ] {
            assert!(b.get(k).is_none(), "{k} {b}");
        }
        if mode == "prime-scoped-files" {
            let rows = d["sites"].as_array().unwrap();
            assert_eq!(rows.len(), 2, "{b}");
            for (i, row) in rows.iter().enumerate() {
                assert_eq!(row["evidence"]["confidence"], "semantic");
                assert_eq!(row["match_kind"], "call_definition");
                assert_eq!(
                    row["target_id"],
                    format!("method:{}.ts:target:1", ["a", "b"][i])
                );
            }
        } else {
            assert_eq!(d["sites"], json!([]), "{b}");
        }
    }
    // Never call a partial Python group or treat an unreadable declaration
    // as an affirmative result for the sibling that happened to load.
    let f = distinct_method_files(true);
    fs::write(f.root.join("bad.py"), [0xff, 0xfe]).unwrap();
    let mut mcp = Mcp::new(&f, "prime-scoped-files-python");
    let b = structured(&mcp.request(
        "tools/call",
        json!({"name":"impact","arguments":{"symbol":"target","detail":"context","format":"full"}}),
    ));
    assert_eq!(b["freshness"]["status"], "partial");
    assert!(b.get("direct_calls").is_none());
    assert!(!f.audit().iter().any(|x| x["method"] == "initialize"));
}
