//! Protocol tests. The fake provider has no knowledge of TypeScript.
use super::*;

#[test]
fn python_chain_requires_two_exact_unambiguous_calls_in_the_right_body() {
    for mode in [
        "prime-pyroute",
        "prime-pyroute-other",
        "prime-pyroute-many",
        "prime-pyroute-shift",
        "prime-pyroute-config",
    ] {
        let f = Fixture::new(false);
        for (name,source) in [
            ("start.py", "class Entry:\n    def begin(self, x): return '😀', x.hop()\n    def later(self, x): return lambda: x.hop()\n    def stream(self, x): return (x.hop() for _ in x)\n    def default(self, x=s.hop()): return x\n"),
            ("relay.py", "class Relay:\n    def hop(self, service): return service.finish()\n"),
            ("end.py", "class End:\n    def finish(self): return 0\n"),
            ("shadow.py", "class Other:\n    def finish(self): return 1\n")
        ] {
            fs::write(f.root.join(name),source).unwrap();
        }
        let mut mcp = Mcp::new(&f, mode);
        let mut ask = |symbol: &str| {
            mcp.request("tools/call",json!({"name":"expand","arguments":{"symbol":symbol,"file_path":"start.py","to":"finish","to_file_path":"end.py","limit":3,"format":"full"}}))
        };
        let reply = ask("begin");
        if mode == "prime-pyroute-config" {
            assert!(
                reply["isError"] == true && reply.to_string().contains("changed"),
                "{reply}"
            );
        } else {
            let z = structured(&reply);
            assert_eq!(z["status"], "no_static_path", "{mode} {z}");
            assert_eq!(z["path_check"]["provider"], "pyright", "{mode} {z}");
            assert!(z.get("path").is_none());
            if mode == "prime-pyroute" {
                let path = &z["checked_path"];
                assert_eq!(path["path"][1]["name"], "hop", "{z}");
                assert_eq!(path["path"][2]["evidence"]["file_path"], "end.py");
                let rels = path["relationships"].as_array().unwrap();
                assert_eq!(rels.len(), 2);
                assert_eq!(
                    rels[0]["call_source"],
                    "    def begin(self, x): return '😀', x.hop()"
                );
                assert_eq!(
                    rels[1]["call_source"],
                    "    def hop(self, service): return service.finish()"
                );
                assert!(rels
                    .iter()
                    .all(|e| e["evidence"]["confidence"] == "semantic"
                        && e["evidence"]["start_line"] == 2));
                for entry in ["later", "stream", "default"] {
                    let z = structured(&ask(entry));
                    assert_eq!(z["status"], "no_static_path", "{entry} {z}");
                    assert!(z.get("checked_path").is_none(), "{entry} {z}");
                }
            } else {
                assert!(z.get("checked_path").is_none(), "{mode} {z}");
            }
        }
        drop(mcp);
        f.assert_processes_stopped();
    }
}

#[test]
fn callee_checks_prove_individual_columns_without_persisting_answers() {
    let f = chain_project();
    let src = "class Mid { open(a,b){ return ['😀', a.finish(), b.finish(), a.finish()] } }\n";
    fs::write(f.root.join("mid.ts"), src).unwrap();
    let mut mcp = Mcp::new(&f, "prime-chain-pair");
    let mut args =
        json!({"section":"checked_callees","symbol":"open","file_path":"mid.ts","format":"full"});
    let mut request = |a: &Value| mcp.request("tools/call", json!({"name":"expand","arguments":a}));
    let full = structured(&request(&args));
    assert_eq!(full["status"], "ok", "{full}");
    assert_eq!(full["definition_checks"]["checked"], 3);
    assert_eq!(full["unverified"]["count"], 0);
    assert_eq!(full["callees"].as_array().unwrap().len(), 3);
    assert_eq!(
        f.audit()
            .iter()
            .filter(|q| q["method"] == "initialize")
            .count(),
        1
    );
    for ((e, (i, _)), file) in full["callees"]
        .as_array()
        .unwrap()
        .iter()
        .zip(src.match_indices("finish"))
        .zip(["sink.ts", "other.ts", "sink.ts"])
    {
        assert_eq!(e["to"]["evidence"]["file_path"], file, "{full}");
        assert_eq!(e["evidence"]["confidence"], "semantic");
        assert_eq!(e["evidence"]["source_hash"].as_str().unwrap().len(), 64);
        assert_eq!(e["call_source"], src.trim_end());
        assert_eq!(
            e["call_position"],
            format!("1:{}", src[..i].encode_utf16().count())
        );
    }
    args["format"] = json!("markdown");
    let md = request(&args)["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    for needle in ["semantic", "sink.ts", "other.ts", "a.finish()", "dispatch"] {
        assert!(md.contains(needle), "{md}");
    }
    args["format"] = json!("compact");
    args["limit"] = json!(2);
    let compact = structured(&request(&args));
    assert_eq!(compact["callees"].as_array().unwrap().len(), 2);
    assert!(compact["source_hashes"]["mid.ts"].is_string(), "{compact}");
    assert_eq!(compact["truncated"], true);
    args["section"] = json!("callees");
    args["format"] = json!("full");
    let plain = structured(&request(&args));
    assert!(plain["callees"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["evidence"]["confidence"] == "heuristic"));
}
#[test]
fn callee_checks_do_not_guess_through_provider_failure_or_accept_concurrent_edits() {
    for mode in [
        "prime-chain-ambiguous",
        "prime-chain-shift",
        "prime-chain-fail",
        "prime-chain-stale",
        "prime-chain-new",
        "prime-chain-config",
        "prime-chain-lost",
    ] {
        let f = chain_project();
        let mut mcp = Mcp::new(&f, mode);
        let reply=mcp.request("tools/call",json!({"name":"expand","arguments":{"section":"checked_callees","symbol":"Mid.open","file_path":"mid.ts","format":"full"}}));
        if matches!(
            mode,
            "prime-chain-stale" | "prime-chain-new" | "prime-chain-config" | "prime-chain-lost"
        ) {
            assert!(
                reply["isError"] == true && reply.to_string().contains("changed"),
                "{mode} {reply}"
            );
        } else {
            let full = structured(&reply);
            assert_eq!(full["status"], "no_verified_call", "{mode} {full}");
            assert_eq!(full["callees"], json!([]));
            assert_eq!(full["unverified"]["count"], 1);
            assert_eq!(full["unverified"]["sample"][0]["name"], "finish");
            assert!(full["unverified"]["sample"][0].get("to").is_none());
        }
        drop(mcp);
        f.assert_processes_stopped();
    }
}
#[test]
fn callee_checks_exclude_a_conditional_python_receiver() {
    let f = Fixture::new(false);
    for (file,text) in [
        ("start.py","from choice import Kind\nclass Some(Kind):\n    def begin(self): return '😀', self.box.hop()\n"),
        ("choice.py","if ready:\n    class Kind: pass\nelse:\n    Kind=Fallback\n"),
        ("relay.py","class Relay:\n    def hop(self, client): return client.finish()\n"),
        ("end.py","class End:\n    def finish(self): return 1\n"),
        ("shadow.py","class Shadow:\n    def unrelated(self): return 2  # finish()\n"),
    ]{fs::write(f.root.join(file),text).unwrap();}
    let mut mcp = Mcp::new(&f, "prime-pyroute-guard");
    let full=structured(&mcp.request("tools/call",json!({"name":"expand","arguments":{"section":"checked_callees","symbol":"begin","file_path":"start.py","format":"full"}})));
    assert_eq!(full["callees"], json!([]), "{full}");
    assert_eq!(full["unverified"]["count"], 1);
    assert!(
        full["definition_checks"]["receiver_checks"]["excluded"][0].is_object(),
        "{full}"
    );
}

#[test]
fn callee_checks_require_current_files_on_incomplete_snapshots() {
    for mode in ["prime-chain", "prime-chain-lost"] {
        let f = chain_project();
        fs::write(f.root.join("bad.js"), [0xff]).unwrap();
        let mut mcp = Mcp::new(&f, mode);
        let request = |mcp: &mut Mcp| {
            mcp.request("tools/call",json!({"name":"expand","arguments":{"section":"checked_callees","file_path":"mid.ts","symbol":"open","format":"full"}}))
        };
        let v = request(&mut mcp);
        if mode.ends_with("lost") {
            assert!(
                v["isError"] == true && v.to_string().contains("changed"),
                "{v}"
            );
        } else {
            let x = structured(&v);
            assert_eq!(x["freshness"]["status"], "partial");
            assert_eq!(x["callees"][0]["evidence"]["confidence"], "semantic", "{x}");
            assert_eq!(x["callees"][0]["to"]["evidence"]["file_path"], "sink.ts");
            assert!(x["message"].as_str().unwrap().contains("incomplete"));
            fs::write(f.root.join("mid.ts"), [0xff]).unwrap();
            let gone = structured(&request(&mut mcp));
            assert_eq!(gone["status"], "partial_index");
            assert!(
                gone.get("definition").is_none() && gone.get("callees").is_none(),
                "{gone}"
            );
        }
    }
}

#[test]
fn callee_checks_cannot_use_a_getter_for_a_call_on_its_return_value() {
    let f = chain_project();
    fs::write(
        f.root.join("sink.ts"),
        "export class Sink { get finish(){return () => 42} }\n",
    )
    .unwrap();
    let mut mcp = Mcp::new(&f, "prime-chain");
    let result=structured(&mcp.request("tools/call",json!({"name":"expand","arguments":{"symbol":"open","section":"checked_callees","file_path":"mid.ts","format":"full"}})));
    assert_eq!(result["status"], "no_verified_call", "{result}");
    assert_eq!(result["unverified"]["count"], 1);
    assert_eq!(result["callees"], json!([]));
    // There can still be a reference to the accessor. It cannot be the
    // invocation target of the returned callable or a step through it.
    let path = structured(&query(&mut mcp, "sink.ts", Some("full"), 3));
    assert!(path.get("checked_path").is_none(), "{path}");
}

fn chain_project() -> Fixture {
    let f = Fixture::new(false);
    #[cfg(windows)]
    let (stub, command) = ("pyright-langserver.cmd", "typescript-language-server.cmd");
    #[cfg(unix)]
    let (stub, command) = ("pyright-langserver", "typescript-language-server");
    fs::copy(f.bin.join(stub), f.bin.join(command)).unwrap();
    for (file, text) in [
        (
            "entry.ts",
            "class Entry { begin(s){ return ['😀', s.open()] } }\n",
        ),
        (
            "mid.ts",
            "class Mid { open(client){ return client.finish() } }\n",
        ),
        ("sink.ts", "export class Sink { finish() { return 1 } }\n"),
        ("other.ts", "export class Other { finish() { return 2 } }\n"),
    ] {
        fs::write(f.root.join(file), text).unwrap();
    }
    f
}
fn query(mcp: &mut Mcp, target: &str, format: Option<&str>, limit: usize) -> Value {
    let mut args = json!({"symbol":"begin","file_path":"entry.ts","to":"finish","to_file_path":target,"limit":limit});
    if let Some(format) = format {
        args["format"] = json!(format);
    }
    mcp.request("tools/call", json!({"name":"expand","arguments":args}))
}
#[test]
fn bind_distinct_exact_tokens_across_files_once_and_keep_them_out_of_static_paths() {
    let f = chain_project();
    let mut mcp = Mcp::new(&f, "prime-chain");
    let short = structured(&query(&mut mcp, "sink.ts", Some("full"), 2));
    assert!(
        short.get("path_check").is_none() && f.audit().is_empty(),
        "{short}"
    );
    let full = structured(&query(&mut mcp, "sink.ts", Some("full"), 3));
    assert_eq!(full["status"], "no_static_path", "{full}");
    assert!(full.get("path").is_none() && full.get("relationships").is_none());
    let checked = &full["checked_path"];
    assert_eq!(checked["path"][1]["name"], "open", "{full}");
    assert_eq!(checked["path"][2]["evidence"]["file_path"], "sink.ts");
    assert_eq!(checked["relationships"].as_array().unwrap().len(), 2);
    for (e, p) in checked["relationships"]
        .as_array()
        .unwrap()
        .iter()
        .zip(["entry.ts", "mid.ts"])
    {
        assert_eq!(e["evidence"]["confidence"], "semantic");
        assert_eq!(e["evidence"]["file_path"], p);
        assert_eq!(
            e["call_source"],
            fs::read_to_string(f.root.join(p)).unwrap().trim_end()
        );
        assert_eq!(e["evidence"]["source_hash"].as_str().unwrap().len(), 64);
        assert_eq!(e["evidence"]["start_line"], 1);
        assert!(e["call_position"].as_str().unwrap().starts_with("1:"));
    }
    let count = |method| f.audit().iter().filter(|q| q["method"] == method).count();
    assert_eq!(count("initialize"), 1);
    assert_eq!(count("textDocument/definition"), 2);
    let other = structured(&query(&mut mcp, "other.ts", Some("full"), 3));
    assert!(other.get("checked_path").is_none(), "{other}");
    let compact = structured(&query(&mut mcp, "sink.ts", Some("compact"), 3));
    assert_eq!(
        compact["checked_path"]["relationships"][1]["evidence"]["confidence"], "semantic",
        "{compact}"
    );
    assert_eq!(
        compact["checked_path"]["relationships"][1]["call_source"],
        "class Mid { open(client){ return client.finish() } }"
    );
    let md = query(&mut mcp, "sink.ts", None, 3);
    let text = md["content"][0]["text"].as_str().unwrap();
    for token in [
        "semantic",
        "entry.ts:1",
        "mid.ts:1",
        "sink.ts:1",
        "s.open()",
        "client.finish()",
    ] {
        assert!(text.contains(token), "{token} missing from {text}");
    }
    drop(mcp);
    // Reuse the database. Yesterday's provider evidence cannot make a new path.
    let mut later = Mcp::new(&f, "prime-chain-homonym");
    let stale = structured(&query(&mut later, "sink.ts", Some("full"), 3));
    assert!(
        stale.get("checked_path").is_none() && stale.get("path").is_none(),
        "{stale}"
    );
    drop(later);
    f.assert_processes_stopped();
}

#[test]
fn unrelated_failed_file_permits_only_current_individually_checked_steps() {
    let f = chain_project();
    fs::write(f.root.join("bad.js"), [0xff]).unwrap();
    let mut mcp = Mcp::new(&f, "prime-chain");
    let full = structured(&query(&mut mcp, "sink.ts", Some("full"), 3));
    assert_eq!(full["freshness"]["status"], "partial", "{full}");
    assert_eq!(full["path_check"]["partial_index"], true, "{full}");
    assert!(full["message"].as_str().unwrap().contains("incomplete"));
    let links = full["checked_path"]["relationships"].as_array().unwrap();
    assert_eq!(links.len(), 2);
    assert!(links
        .iter()
        .all(|r| r["evidence"]["confidence"] == "semantic"));
    fs::write(f.root.join("mid.ts"), [0xff]).unwrap();
    let retry = query(&mut mcp, "sink.ts", Some("full"), 3);
    assert!(
        retry["structuredContent"].get("checked_path").is_none(),
        "{retry}"
    );
    drop(mcp);
    f.assert_processes_stopped();
}

#[test]
fn partial_to_partial_changes_must_not_reuse_a_previously_read_definition() {
    let f = chain_project();
    fs::write(f.root.join("bad.js"), [0xff]).unwrap();
    let mut mcp = Mcp::new(&f, "prime-chain-lost");
    let reply = query(&mut mcp, "sink.ts", Some("full"), 3);
    assert!(
        reply["isError"] == true && reply.to_string().contains("changed"),
        "{reply}"
    );
    drop(mcp);
    f.assert_processes_stopped();
}

#[test]
fn never_substitute_a_nearby_definition_or_guess_after_a_failed_lookup() {
    for mode in [
        "prime-chain-ambiguous",
        "prime-chain-shift",
        "prime-chain-homonym",
        "prime-chain-fail",
        "prime-chain-stale",
        "prime-chain-new",
        "prime-chain-config",
    ] {
        let f = chain_project();
        let mut mcp = Mcp::new(&f, mode);
        let reply = query(&mut mcp, "sink.ts", Some("full"), 6);
        if matches!(
            mode,
            "prime-chain-stale" | "prime-chain-new" | "prime-chain-config"
        ) {
            assert!(
                reply["isError"] == true && reply.to_string().contains("changed"),
                "{mode} {reply}"
            );
        } else {
            let z = structured(&reply);
            assert_eq!(z["status"], "no_static_path", "{mode} {z}");
            assert!(z.get("checked_path").is_none(), "{mode} {z}");
            assert!(z["path_check"]["checked"].as_u64().unwrap() >= 1);
        }
        drop(mcp);
        f.assert_processes_stopped();
    }
}

#[test]
fn provider_failures_and_rejections_never_turn_into_source_review() {
    for mode in ["prime-chain-fail", "prime-chain-shift"] {
        let f = chain_project();
        let source = "class Steps extends Foreign {\n run(){return this.relay()}\n relay(){return this.finish()}\n finish(){}\n}\n";
        fs::write(f.root.join("mid.ts"), source).unwrap();
        let mut mcp = Mcp::new(&f, mode);
        let args = json!({"symbol":"Steps.run","file_path":"mid.ts","to":"Steps.finish","to_file_path":"mid.ts","limit":3,"format":"full"});
        let reply = mcp.request("tools/call", json!({"name":"expand","arguments":args}));
        let z = structured(&reply);
        assert_eq!(z["status"], "no_static_path", "{mode} {z}");
        assert!(z.get("path_check").is_some(), "{mode} {z}");
        assert!(
            z.get("checked_path").is_none() && z.get("source_review").is_none(),
            "{mode} {z}"
        );
        let reply = mcp.request("tools/call", json!({"name":"expand","arguments":{"symbol":"Steps.run","file_path":"mid.ts","section":"checked_callees","format":"full"}}));
        let v = structured(&reply);
        assert_eq!(v["status"], "no_verified_call", "{mode} {v}");
        assert!(v.get("source_review").is_none(), "{mode} {v}");
        drop(mcp);
        f.assert_processes_stopped();
    }
}

#[test]
fn test_paths_check_each_invocation_then_follow_only_matched_targets() {
    for mode in [
        "prime-pyroute",
        "prime-pyroute-many",
        "prime-pyroute-shift",
        "prime-pyroute-other",
        "prime-pyroute-config",
        "prime-pyroute-edit",
    ] {
        let f = Fixture::new(false);
        for (file,text)in [
            ("test_start.py","def test_now(x): return '😀', x.hop()\ndef test_later(x): return lambda: x.hop()\ndef test_generator(x): return (x.hop() for _ in x)\ndef test_default(x=s.hop()): pass\n"),
            ("relay.py","class Relay:\n    def hop(self, client): return client.finish()\n"),
            ("end.py","class End:\n    def finish(self): return 1\n"),
            ("shadow.py","class Shadow:\n    def finish(self): return 2\n"),
        ]{fs::write(f.root.join(file),text).unwrap();}
        let mut mcp = Mcp::new(&f, mode);
        let mut ask = |fmt: &str| {
            mcp.request("tools/call",json!({"name":"impact","arguments":{"symbol":"finish","file_path":"end.py","detail":"test_paths","format":fmt}}))
        };
        let result = ask("full");
        if matches!(mode, "prime-pyroute-config" | "prime-pyroute-edit") {
            assert!(
                result["isError"] == true && result.to_string().contains("changed"),
                "{result}"
            );
        } else {
            let response = structured(&result);
            let review = &response["test_paths"];
            assert_eq!(
                review["definition_checks"]["requested"],
                if mode == "prime-pyroute" { 2 } else { 1 },
                "{mode} {response}"
            );
            if mode == "prime-pyroute" {
                assert_eq!(
                    review["tests"],
                    json!([{"file_path":"test_start.py","name":"test_now","start_line":1,"steps":[0,1]}])
                );
                assert_eq!(review["calls"][0]["callee"], "Relay.hop");
                assert_eq!(review["calls"][1]["callee_file"], "end.py");
                assert!(review["calls"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|e| e["confidence"] == "semantic" && e["call_source"].is_string()));
                let compact = structured(&ask("compact"));
                assert_eq!(compact["test_paths"]["tests"], review["tests"]);
                assert_eq!(
                    compact["source_hashes"]["relay.py"],
                    review["calls"][1]["source_hash"]
                );
                let md = ask("markdown");
                let text = md["content"][0]["text"].as_str().unwrap();
                for term in [
                    "test_now",
                    "0 → 1",
                    "Relay.hop",
                    "end.py",
                    "semantic",
                    "unknown",
                ] {
                    assert!(text.contains(term), "{term}: {text}");
                }
                let ordinary=mcp.request("tools/call",json!({"name":"impact","arguments":{"symbol":"finish","file_path":"end.py","format":"full"}}));
                let plain = structured(&ordinary);
                assert_eq!(plain["tests"], json!([]));
                assert!(plain.get("test_paths").is_none());
            } else {
                assert_eq!(review["tests"], json!([]), "{mode} {response}");
                assert_eq!(review["calls"], json!([]));
                assert_eq!(response["status"], "no_verified_test_path");
            }
        }
        drop(mcp);
        f.assert_processes_stopped();
    }
}

#[test]
fn super_on_a_conditional_base_cannot_connect_a_method_path() {
    for (expr, guard, deny) in [
        ("super()", "guard", true),
        ("super()", "guard-shift", false),
        ("super(Some,self)", "guard", false),
        ("factory()", "guard", false),
        ("super()", "guard-edit", true),
    ] {
        let f = Fixture::new(false);
        let start=format!("from choice import Kind\nclass Some(Kind):\n    def begin(self): return '😀', {expr}.hop()\n");
        for (file, code) in [
            ("start.py", start.as_str()),
            (
                "choice.py",
                "if ready:\n    class Kind: pass\nelse:\n    Kind=Fallback\n",
            ),
            ("relay.py", "class Relay:\n    def hop(self): return 1\n"),
        ] {
            fs::write(f.root.join(file), code).unwrap();
        }
        let mut mcp = Mcp::new(&f, &format!("prime-pyroute-{guard}"));
        let reply=mcp.request("tools/call",json!({"name":"expand","arguments":{"symbol":"Some.begin","file_path":"start.py","section":"checked_callees","format":"full"}}));
        if guard.ends_with("-edit") {
            assert!(
                reply["isError"] == true && reply.to_string().contains("changed"),
                "{reply}"
            );
        } else {
            let value = structured(&reply);
            let omitted = &value["definition_checks"]["receiver_checks"]["excluded"];
            assert_eq!(
                value["callees"].as_array().unwrap().is_empty(),
                deny,
                "{expr} {value}"
            );
            assert_eq!(omitted.is_array(), deny, "{value}");
            if deny {
                assert_eq!(omitted[0]["call"]["line"], 3);
                assert_eq!(omitted[0]["receiver"]["guard_line"], 1);
                assert_eq!(omitted[0]["receiver"]["line"], 2);
                assert_eq!(value["verified_count"], 0);
                assert_eq!(value["unverified"]["count"], 1);
                assert!(value.get("source_review").is_none());
            }
        }
        drop(mcp);
        f.assert_processes_stopped();
    }
}

#[test]
fn a_conditional_python_receiver_is_a_warning_not_a_verified_path() {
    for (expr, mode, branch, excluded, scoped) in [
        ("self.box", "guard", true, true, true),
        ("self", "guard", true, true, false),
        ("super()", "guard", true, true, true),
        ("self", "guard", false, false, true),
        ("self.box", "guard", false, false, false),
        ("self.box", "guard-shift", true, false, true),
        ("self.box", "guard-edit", true, true, false),
        ("self.box", "guard-edit", true, true, true),
    ] {
        let f = Fixture::new(false);
        let mut start=format!("from choice import Kind\nclass Some(Kind):\n    def begin(self): return '😀', {expr}.hop()\n");
        if !scoped {
            start.push_str("class Other:\n    def begin(self): return 0\n");
        }
        let body = if branch {
            "if ready:\n    class Kind: pass\nelse:\n    Kind=Fallback\n"
        } else {
            "if ready: pass\nclass Kind: pass\n"
        };
        for (file, source) in [
            ("start.py", start.as_str()),
            ("choice.py", body),
            (
                "relay.py",
                "class Relay:\n    def hop(self, client): return client.finish()\n",
            ),
            ("end.py", "class End:\n    def finish(self): return 1\n"),
            (
                "shadow.py",
                "class Shadow:\n    def unrelated(self): return 2  # finish()\n",
            ),
        ] {
            fs::write(f.root.join(file), source).unwrap();
        }
        let mode = format!("prime-pyroute-{mode}");
        let mut mcp = Mcp::new(&f, &mode);
        let mut args = json!({"symbol":"begin","to":"finish","limit":4,"format":"full"});
        if scoped {
            args["file_path"] = json!("start.py");
        }
        let msg = mcp.request("tools/call", json!({"name":"expand","arguments":args}));
        if mode.ends_with("-edit") {
            assert!(
                msg["isError"] == true && msg.to_string().contains("changed"),
                "{msg}"
            );
            continue;
        }
        let z = structured(&msg);
        assert_eq!(
            z["status"],
            if scoped {
                "no_static_path"
            } else {
                "ambiguous"
            },
            "{z}"
        );
        let check = if scoped {
            &z["path_check"]
        } else if excluded {
            &z["caller_route_check"]["definition_checks"]
        } else {
            &z["caller_routes"]["definition_checks"]
        };
        assert_eq!(check["checked"], 2, "{z}");
        if excluded {
            assert!(
                z.get("checked_path").is_none() && z.get("caller_routes").is_none(),
                "{z}"
            );
            let row = &check["receiver_checks"]["excluded"][0];
            assert_eq!(row["call"]["file_path"], "start.py", "{z}");
            assert_eq!(row["call"]["line"], 3);
            assert_eq!(row["receiver"]["file_path"], "choice.py");
            assert_eq!(row["receiver"]["line"], 2);
            assert_eq!(row["receiver"]["guard_line"], 1);
            assert_eq!(row["confidence"], "conditional");
            assert_eq!(row["receiver"]["source_hash"].as_str().unwrap().len(), 64);
        } else if scoped {
            assert!(z["checked_path"]["path"].is_array(), "{z}");
        } else {
            assert!(z["caller_routes"]["routes"].is_array(), "{z}");
        }
    }
}

#[test]
fn ambiguous_callers_retain_every_choice_and_only_prove_to_one_destination() {
    for mode in [
        "prime-pyroute",
        "prime-pyroute-many",
        "prime-pyroute-other",
        "prime-pyroute-edit",
        "prime-pyroute-config",
    ] {
        let f = Fixture::new(false);
        for(name,text)in[
            ("start.py","class Some:\n    def begin(self, x): return x.hop()\nclass Another:\n    def begin(self, x): return 0\n"),
            ("relay.py","class Relay:\n    def hop(self, client): return client.finish()\n"),
            ("end.py","class End:\n    def finish(self): return 1\n"),
            ("shadow.py","class Shadow:\n    def unrelated(self): return 2  # finish()\n    def trial(self): pass\n"),
        ]{fs::write(f.root.join(name),text).unwrap();}
        let mut mcp = Mcp::new(&f, mode);
        let ask = |mcp: &mut Mcp, format: &str| {
            mcp.request("tools/call",json!({"name":"expand","arguments":{"symbol":"begin","to":"finish","format":format}}))
        };
        let first = ask(&mut mcp, "full");
        if matches!(mode, "prime-pyroute-edit" | "prime-pyroute-config") {
            assert!(
                first["isError"] == true && first.to_string().contains("changed"),
                "{first}"
            );
        } else {
            let z = structured(&first);
            assert_eq!(z["status"], "ambiguous");
            assert_eq!(z["parameter"], "symbol");
            assert_eq!(z["matches"].as_array().unwrap().len(), 2);
            assert!(z.get("path").is_none() && z.get("checked_path").is_none());
            if mode == "prime-pyroute" {
                let g = &z["caller_routes"];
                assert_eq!(g["routes"].as_array().unwrap().len(), 1);
                assert_eq!(g["definition_checks"]["checked"], 2);
                let r = &g["routes"][0];
                assert_eq!(r["path"][0]["qualified_name"], "Some.begin");
                assert_eq!(r["path"][2]["qualified_name"], "End.finish");
                assert!(r["relationships"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|v| v["call_source"].is_string()
                        && v["evidence"]["confidence"] == "semantic"));
                for fmt in ["compact", "markdown"] {
                    let msg = ask(&mut mcp, fmt);
                    let text = msg["content"][0]["text"].as_str().unwrap();
                    assert!(
                        text.len() <= 16384
                            && text.contains("Some.begin")
                            && text.contains("Another.begin")
                            && text.contains("End.finish"),
                        "{text}"
                    );
                }
                fs::write(
                    f.root.join("shadow.py"),
                    "class Shadow:\n    def finish(self): return 2\n",
                )
                .unwrap();
                let many = structured(&ask(&mut mcp, "full"));
                assert_eq!(many["status"], "ambiguous");
                assert!(many.get("caller_routes").is_none());
            } else {
                assert!(z.get("caller_routes").is_none(), "{z}");
                assert!(z.get("checked_path").is_none());
            }
        }
        drop(mcp);
        f.assert_processes_stopped();
    }
}

#[test]
fn test_paths_report_a_limited_search_without_accepting_unchecked_calls() {
    let f = Fixture::new(false);
    let mut source = String::new();
    for i in 0..75 {
        source.push_str(&format!("def test_case_{i:02}(x): return x.hop()\n"));
    }
    fs::write(f.root.join("test_start.py"), source).unwrap();
    fs::write(
        f.root.join("relay.py"),
        "class Relay:\n    def hop(self): return 1\n",
    )
    .unwrap();
    let mut mcp = Mcp::new(&f, "prime-pyroute");
    let args = json!({"symbol":"Relay.hop","detail":"test_paths","format":"full","limit":50});
    let first = structured(&mcp.request("tools/call", json!({"name":"impact","arguments":args})));
    let v = &first["test_paths"];
    assert_eq!(v["search_limited"], true, "{first}");
    assert_eq!(v["result_limit_reached"], true);
    assert_eq!(v["definition_checks"]["checked"], 64);
    assert_eq!(v["definition_checks"]["matched"], 64);
    assert_eq!(v["tests"].as_array().unwrap().len(), 50);
    assert_eq!(v["calls"].as_array().unwrap().len(), 50);
    let second = structured(&mcp.request("tools/call", json!({"name":"impact","arguments":args})));
    assert_eq!(v, &second["test_paths"]);
    drop(mcp);
    f.assert_processes_stopped();
}

#[test]
fn test_paths_do_not_spend_result_slots_on_rejected_receivers() {
    let f = Fixture::new(false);
    for (file,text) in [
        ("test_start.py",
        "def test_miss(x): return x.finish()\ndef test_ok(x): return x.hop()\n@fixture\ndef test_other(x): return x.hop()\n"),
        ("relay.py","class Relay:\n    def hop(self, client): return client.finish()\n"),
        ("end.py","class End:\n    def finish(self): return 1\n"),
        ("shadow.py","class Shadow:\n    def finish(self): return 2\n")
    ]{fs::write(f.root.join(file),text).unwrap();}
    let mut mcp = Mcp::new(&f, "prime-pyroute");
    let args = json!({"symbol":"finish","file_path":"end.py","limit":1,"detail":"test_paths","format":"full"});
    let page = structured(&mcp.request("tools/call", json!({"name":"impact","arguments":args})));
    assert_eq!(page["test_paths"]["tests"][0]["name"], "test_ok", "{page}");
    assert_eq!(page["test_paths"]["definition_checks"]["checked"], 4);
    assert_eq!(page["test_paths"]["result_limit_reached"], true);
    assert!(page.get("next_cursor").is_none());
    let mut args = args;
    args["limit"] = json!(10);
    let rest = structured(&mcp.request("tools/call", json!({"name":"impact","arguments":args})));
    assert_eq!(rest["test_paths"]["tests"][1]["name"], "test_other");
    drop(mcp);
    f.assert_processes_stopped();
}

// A retained CommonJS export object prevents the index from proving the
// value of a destructured slot. The provider may still identify the exact
// function declaration. Its answer must never feed a later static query.
#[test]
fn a_destructured_call_needs_the_named_export_and_an_exact_live_definition() {
    let f = chain_project();
    fs::write(
        f.root.join("mid.ts"),
        "function open(){ const unreachable=0; return finish() }\n",
    )
    .unwrap();
    // The peer's matching name alone is not a binding. No provider call.
    let mut m = Mcp::new(&f, "prime-chain");
    let no = structured(&query(&mut m, "sink.ts", Some("full"), 3));
    assert!(
        no.get("checked_path").is_none() && no.get("path_check").is_none(),
        "{no}"
    );
    drop(m);
    fs::write(
        f.root.join("mid.ts"),
        "function open(){return finish()}\nconst {finish}=require('./lib')\n",
    )
    .unwrap();
    fs::write(
        f.root.join("lib.js"),
        "function finish(){};module.exports={finish}",
    )
    .unwrap();
    fs::write(f.root.join("retain.js"), "const api=require('./lib')").unwrap();
    let check = |mode: &str| {
        let mut m = Mcp::new(&f, mode);
        let z = structured(&query(&mut m, "lib.js", Some("full"), 3));
        assert_eq!(z["status"], "no_static_path", "{z}");
        assert!(z.get("path").is_none() && z.get("relationships").is_none());
        z
    };
    let z = check("prime-chain-bare");
    let edges = z["checked_path"]["relationships"]
        .as_array()
        .unwrap_or_else(|| panic!("{z}"));
    assert_eq!(edges.len(), 2);
    assert_eq!(edges[1]["evidence"]["confidence"], "semantic");
    assert_eq!(edges[1]["evidence"]["file_path"], "mid.ts");
    let rejected = check("prime-chain-homonym");
    assert!(rejected.get("checked_path").is_none(), "{rejected}");
    assert_eq!(rejected["path_check"]["checked"], 2);
    fs::write(
        f.root.join("lib.js"),
        "function finish(){};module.exports={finish:other}",
    )
    .unwrap();
    let wrong = check("prime-chain-bare");
    assert!(
        wrong.get("checked_path").is_none() && wrong.get("path_check").is_none(),
        "{wrong}"
    );
    f.assert_processes_stopped();
}

#[test]
fn a_partial_index_checks_local_steps_instead_of_relying_on_saved_links() {
    let f = chain_project();
    fs::write(f.root.join("entry.ts"),"function open(){return finish()}\nfunction begin(){return open()}\nconst {finish}=require('./lib')\n").unwrap();
    fs::write(
        f.root.join("lib.js"),
        "function finish(){};module.exports={finish}",
    )
    .unwrap();
    fs::write(f.root.join("retain.js"), "const api=require('./lib')").unwrap();
    fs::write(f.root.join("bad.js"), [0xff]).unwrap();
    for mode in ["prime-chain-partial", "prime-chain-partial-mismatch"] {
        let mut m = Mcp::new(&f, mode);
        let z = structured(&query(&mut m, "lib.js", Some("full"), 3));
        assert_eq!(z["status"], "no_static_path", "{z}");
        assert!(z.get("path").is_none() && z.get("relationships").is_none());
        assert_eq!(z["path_check"]["checked"], 2, "{mode} {z}");
        assert_eq!(z["path_check"]["partial_index"], true);
        if mode.ends_with("mismatch") {
            assert!(z.get("checked_path").is_none());
        } else {
            let steps = z["checked_path"]["relationships"]
                .as_array()
                .unwrap_or_else(|| panic!("{z}"));
            assert_eq!(steps.len(), 2);
            assert!(steps
                .iter()
                .all(|r| r["evidence"]["confidence"] == "semantic"));
        }
    }
    f.assert_processes_stopped();
}
