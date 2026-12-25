//! Stdio JSON-RPC transport for CodeFacts exploration and exact-fact tools.
//!
//! The transport writes protocol messages only to stdout. Diagnostics belong on
//! stderr so an MCP client never receives corrupted JSONL.

use std::io::{self, BufRead, BufReader, BufWriter, Write};

use serde_json::{json, Map, Value};

use crate::error::{CodeFactsError, Result};
use crate::presentation::Format;
use crate::service::{
    CodeFactsRegistry, DefinitionQuery, ExpandSection, ExploreOptions, ExploreRead, ImpactOptions,
    SearchDetail, SymbolScope,
};
use crate::types::NodeKind;

const LEGACY_PROTOCOL_VERSION: &str = "2025-11-25";
const ORIGINAL_LEGACY_PROTOCOL_VERSION: &str = "2024-11-05";
const MODERN_PROTOCOL_VERSION: &str = "2026-07-28";
const PROTOCOL_VERSION_META_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT_INFO_META_KEY: &str = "io.modelcontextprotocol/clientInfo";
const CLIENT_CAPABILITIES_META_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_INFO_META_KEY: &str = "io.modelcontextprotocol/serverInfo";
// `tools/list` is a cacheable result in the 2026-07-28 protocol. Keep the
// advertised tool surface private and immediately stale: CodeFacts refreshes
// its source facts on demand, and clients must not reuse a list across users
// or configuration changes.
const TOOL_LIST_CACHE_TTL_MS: u64 = 0;
const TOOL_LIST_CACHE_SCOPE: &str = "private";

#[derive(Clone, Copy, Debug, Default)]
pub enum ToolProfile {
    #[default]
    Default,
    All,
    Explore,
}

impl ToolProfile {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "default" => Some(Self::Default),
            "all" => Some(Self::All),
            "explore" => Some(Self::Explore),
            _ => None,
        }
    }

    fn names(self) -> &'static [&'static str] {
        match self {
            Self::Default => &["explore", "impact", "expand"],
            Self::All => &[
                "explore", "impact", "map", "search", "outline", "expand", "path",
            ],
            Self::Explore => &["explore"],
        }
    }
}

#[derive(Clone, Copy)]
enum ProtocolEra {
    Legacy,
    Modern,
}

enum ProtocolSelection {
    Legacy,
    Modern,
    Invalid(String),
    Unsupported(String),
}

pub fn serve(projects: &mut CodeFactsRegistry) -> Result<()> {
    serve_with_tools(projects, ToolProfile::default())
}

pub fn serve_with_tools(projects: &mut CodeFactsRegistry, tools: ToolProfile) -> Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut output = BufWriter::new(stdout.lock());

    for line in BufReader::new(stdin.lock()).lines() {
        let line = line.map_err(CodeFactsError::Io)?;
        if line.trim().is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(error) => {
                write_json(
                    &mut output,
                    json_rpc_error(Value::Null, -32700, &error.to_string()),
                )?;
                continue;
            }
        };
        if let Some(response) = handle_request(projects, request, tools) {
            write_json(&mut output, response)?;
        }
    }
    Ok(())
}

fn handle_request(
    projects: &mut CodeFactsRegistry,
    request: Value,
    tools: ToolProfile,
) -> Option<Value> {
    let id = request.get("id").cloned();
    let method = request.get("method").and_then(Value::as_str);
    let protocol = match select_protocol(&request) {
        ProtocolSelection::Legacy => ProtocolEra::Legacy,
        ProtocolSelection::Modern => ProtocolEra::Modern,
        ProtocolSelection::Invalid(message) => {
            return id.map(|id| json_rpc_error(id, -32602, &message));
        }
        ProtocolSelection::Unsupported(requested) => {
            return id.map(|id| unsupported_protocol_version_error(id, &requested));
        }
    };
    let response = match method {
        Some("server/discover") if matches!(protocol, ProtocolEra::Modern) => discovery_result(),
        Some("initialize") if matches!(protocol, ProtocolEra::Legacy) => json!({
            "protocolVersion": legacy_protocol_version(&request),
            "capabilities": { "tools": {} },
            "serverInfo": server_info()
        }),
        Some("tools/list") => {
            let mut listing = json!({
                "ttlMs": TOOL_LIST_CACHE_TTL_MS,
                "cacheScope": TOOL_LIST_CACHE_SCOPE
            });
            listing["tools"] =
                Value::Array(tool_definitions(tools, projects.requires_repository_root()));
            listing
        }
        Some("tools/call") => match call_tool(projects, request.get("params"), tools) {
            Ok(value) => value,
            Err(error) => tool_error(&error.to_string()),
        },
        Some("notifications/initialized") => return None,
        Some(_) => return id.map(|id| json_rpc_error(id, -32601, "method not found")),
        None => return id.map(|id| json_rpc_error(id, -32600, "request has no method")),
    };
    let response = match protocol {
        ProtocolEra::Legacy => response,
        ProtocolEra::Modern => complete_result(response),
    };
    id.map(|id| {
        let mut envelope = json!({"jsonrpc":"2.0","id":id});
        envelope["result"] = response;
        envelope
    })
}

fn select_protocol(request: &Value) -> ProtocolSelection {
    let method = request.get("method").and_then(Value::as_str);
    let meta = request
        .get("params")
        .and_then(Value::as_object)
        .and_then(|params| params.get("_meta"))
        .and_then(Value::as_object);
    let has_modern_claim = meta.is_some_and(|meta| {
        meta.contains_key(PROTOCOL_VERSION_META_KEY)
            || meta.contains_key(CLIENT_INFO_META_KEY)
            || meta.contains_key(CLIENT_CAPABILITIES_META_KEY)
    });

    if method != Some("server/discover") && !has_modern_claim {
        return ProtocolSelection::Legacy;
    }

    let Some(meta) = meta else {
        return ProtocolSelection::Invalid(
            "2026-07-28 requests require params._meta with protocolVersion and clientCapabilities"
                .into(),
        );
    };
    let Some(version) = meta.get(PROTOCOL_VERSION_META_KEY).and_then(Value::as_str) else {
        return ProtocolSelection::Invalid(format!(
            "2026-07-28 requests require params._meta.{PROTOCOL_VERSION_META_KEY}"
        ));
    };
    if version != MODERN_PROTOCOL_VERSION {
        return ProtocolSelection::Unsupported(version.to_owned());
    }
    if !meta
        .get(CLIENT_CAPABILITIES_META_KEY)
        .is_some_and(Value::is_object)
    {
        return ProtocolSelection::Invalid(format!(
            "2026-07-28 requests require object params._meta.{CLIENT_CAPABILITIES_META_KEY}"
        ));
    }
    if let Some(client_info) = meta.get(CLIENT_INFO_META_KEY) {
        let valid = client_info.as_object().is_some_and(|info| {
            info.get("name").and_then(Value::as_str).is_some()
                && info.get("version").and_then(Value::as_str).is_some()
        });
        if !valid {
            return ProtocolSelection::Invalid(format!(
                "params._meta.{CLIENT_INFO_META_KEY} must contain string name and version when present"
            ));
        }
    }
    ProtocolSelection::Modern
}

fn discovery_result() -> Value {
    json!({
        "supportedVersions": supported_protocol_versions(),
        "capabilities": { "tools": {} }
    })
}

fn legacy_protocol_version(request: &Value) -> &str {
    match request
        .get("params")
        .and_then(Value::as_object)
        .and_then(|params| params.get("protocolVersion"))
        .and_then(Value::as_str)
    {
        Some(ORIGINAL_LEGACY_PROTOCOL_VERSION) => ORIGINAL_LEGACY_PROTOCOL_VERSION,
        _ => LEGACY_PROTOCOL_VERSION,
    }
}

fn supported_protocol_versions() -> Vec<&'static str> {
    vec![
        MODERN_PROTOCOL_VERSION,
        LEGACY_PROTOCOL_VERSION,
        ORIGINAL_LEGACY_PROTOCOL_VERSION,
    ]
}

fn server_info() -> Value {
    json!({ "name": "codefacts", "version": env!("CARGO_PKG_VERSION") })
}

fn complete_result(mut result: Value) -> Value {
    let object = result
        .as_object_mut()
        .expect("all CodeFacts MCP results are JSON objects");
    object.insert("resultType".into(), Value::String("complete".into()));
    let meta = object
        .entry("_meta")
        .or_insert_with(|| Value::Object(Map::new()));
    if let Some(meta) = meta.as_object_mut() {
        meta.insert(SERVER_INFO_META_KEY.into(), server_info());
    } else {
        *meta = json!({ SERVER_INFO_META_KEY: server_info() });
    }
    result
}

/// Execute one query with the same validation and presentation as stdio MCP.
pub fn execute_tool(
    projects: &mut CodeFactsRegistry,
    name: &str,
    arguments: Map<String, Value>,
) -> Result<Value> {
    call_tool(
        projects,
        Some(&json!({ "name": name, "arguments": arguments })),
        ToolProfile::All,
    )
}

fn call_tool(
    projects: &mut CodeFactsRegistry,
    params: Option<&Value>,
    tools: ToolProfile,
) -> Result<Value> {
    let params = params
        .and_then(Value::as_object)
        .ok_or_else(|| CodeFactsError::Mcp("tools/call requires object params".into()))?;
    let name = required_string(params, "name")?;
    if !tools.names().contains(&name) {
        return Err(CodeFactsError::Mcp(format!(
            "unknown tool '{name}'; CodeFacts exposes {}",
            tools.names().join(", ")
        )));
    }
    let arguments = params
        .get("arguments")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let line = if arguments.contains_key("line") {
        if !matches!(name, "expand" | "impact") {
            return Err(CodeFactsError::Mcp(
                "'line' is supported only by expand and impact".into(),
            ));
        }
        required_string(&arguments, "file_path").map_err(|_| {
            CodeFactsError::Mcp("'line' requires a non-empty 'file_path' (CLI --file)".into())
        })?;
        optional_line(&arguments, "line")?
    } else {
        None
    };
    if name == "explore" {
        let repository_root = optional_string(&arguments, "repository_root")?;
        if arguments.contains_key("route") {
            if arguments.keys().any(|k| {
                !matches!(
                    k.as_str(),
                    "route" | "repository_root" | "path_prefix" | "max_bytes"
                )
            }) {
                return Err(CodeFactsError::Mcp(
                    "route only accepts path_prefix, max_bytes and repository_root".into(),
                ));
            }
            let query = required_string(&arguments, "route")?;
            let prefix = optional_string(&arguments, "path_prefix")?;
            let budget = optional_positive_integer(&arguments, "max_bytes")?;
            let text = projects
                .project(repository_root)?
                .routes(query, prefix, budget)?;
            return Ok(json!({"content":[{"type":"text","text":text}],"isError":false}));
        }
        let check_calls = match arguments.get("check_calls") {
            None => false,
            Some(Value::Bool(b))
                if arguments.contains_key("patch") || arguments.contains_key("changes") =>
            {
                *b
            }
            _ => {
                return Err(CodeFactsError::Mcp(
                    "check_calls is a boolean for changes or patch only".into(),
                ))
            }
        };
        if arguments.contains_key("changes") {
            if arguments.keys().any(|k| {
                !matches!(
                    k.as_str(),
                    "changes" | "path_prefix" | "max_bytes" | "repository_root" | "check_calls"
                )
            }) || required_string(&arguments, "changes")? != "HEAD"
            {
                return Err(CodeFactsError::Mcp("changes requires HEAD with optional path_prefix, check_calls, max_bytes and repository_root".into()));
            }
            let scope = optional_string(&arguments, "path_prefix")?;
            let budget = optional_positive_integer(&arguments, "max_bytes")?;
            let text =
                projects
                    .project(repository_root)?
                    .explore_head(scope, budget, check_calls)?;
            return Ok(json!({"content":[{"type":"text","text":text}],"isError":false}));
        }
        if arguments.contains_key("patch") {
            if arguments.keys().any(|k| {
                !matches!(
                    k.as_str(),
                    "patch" | "repository_root" | "max_bytes" | "check_calls"
                )
            }) {
                return Err(CodeFactsError::Mcp(
                    "patch only accepts max_bytes, check_calls and repository_root".into(),
                ));
            }
            let patch = required_string(&arguments, "patch")?;
            let budget = optional_positive_integer(&arguments, "max_bytes")?;
            let text =
                projects
                    .project(repository_root)?
                    .explore_patch(patch, budget, check_calls)?;
            return Ok(json!({"content":[{"type":"text","text":text}],"isError":false}));
        }
        if arguments.contains_key("name") {
            if arguments.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "name" | "repository_root" | "path_prefix" | "max_bytes"
                )
            }) {
                return Err(CodeFactsError::Mcp(
                    "name only accepts path_prefix, max_bytes and repository_root".into(),
                ));
            }
            let name = required_string(&arguments, "name")?;
            let prefix = optional_string(&arguments, "path_prefix")?;
            let budget = optional_positive_integer(&arguments, "max_bytes")?;
            let text = projects
                .project(repository_root)?
                .explore_name(name, prefix, budget)?;
            return Ok(json!({ "content": [{ "type": "text", "text": text }], "isError": false }));
        }
        if let Some(value) = arguments.get("state_fields") {
            if arguments.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "file_path" | "state_fields" | "repository_root" | "max_bytes"
                )
            }) {
                return Err(CodeFactsError::Mcp("state_fields requires file_path and accepts only repository_root and max_bytes alongside it".into()));
            }
            let names: Vec<String> = serde_json::from_value(value.clone())
                .map_err(|e| CodeFactsError::Mcp(format!("invalid state_fields: {e}")))?;
            let path = required_string(&arguments, "file_path")?;
            let budget = optional_positive_integer(&arguments, "max_bytes")?;
            let text = projects
                .project(repository_root)?
                .state_sites(path, &names, budget)?;
            return Ok(json!({ "content": [{ "type": "text", "text": text }], "isError": false }));
        }
        let list_only = match arguments.get("test_listing") {
            Some(Value::Bool(value)) if arguments.contains_key("test_terms") => *value,
            Some(_) => {
                return Err(CodeFactsError::Mcp(
                    "test_listing must be a boolean with test_terms".into(),
                ))
            }
            None => false,
        };
        for key in ["test_terms", "call_names", "definition_names"] {
            let Some(value) = arguments.get(key) else {
                continue;
            };
            if arguments.keys().any(|k| {
                k != key
                    && k != "test_listing"
                    && !matches!(k.as_str(), "path_prefix" | "repository_root" | "max_bytes")
            }) {
                return Err(CodeFactsError::Mcp(format!(
                    "{key} only accepts path_prefix, max_bytes and repository_root"
                )));
            }
            let terms: Vec<String> = serde_json::from_value(value.clone())
                .map_err(|error| CodeFactsError::Mcp(format!("invalid {key}: {error}")))?;
            let prefix = optional_string(&arguments, "path_prefix")?;
            let budget = optional_positive_integer(&arguments, "max_bytes")?;
            let project = projects.project(repository_root)?;
            let text = if key == "test_terms" {
                project.test_scopes(&terms, prefix, budget, list_only)?
            } else if key == "definition_names" {
                project.definitions(&terms, prefix, budget)?
            } else {
                project.call_sites(&terms, prefix, budget)?
            };
            return Ok(json!({ "content": [{ "type": "text", "text": text }], "isError": false }));
        }
        let reads = arguments
            .get("reads")
            .map(|value| {
                serde_json::from_value::<Vec<ExploreRead>>(value.clone())
                    .map_err(|error| CodeFactsError::Mcp(format!("invalid reads: {error}")))
            })
            .transpose()?;
        let text = projects.project(repository_root)?.explore(ExploreOptions {
            query: optional_string(&arguments, "query")?,
            path_prefix: optional_string(&arguments, "path_prefix")?,
            file_path: optional_string(&arguments, "file_path")?,
            start_line: optional_positive_integer(&arguments, "start_line")?
                .map(|value| {
                    u32::try_from(value)
                        .map_err(|_| CodeFactsError::Mcp("start_line is too large".into()))
                })
                .transpose()?,
            max_bytes: optional_positive_integer(&arguments, "max_bytes")?,
            reads: reads.as_deref(),
        })?;
        return Ok(json!({ "content": [{ "type": "text", "text": text }], "isError": false }));
    }
    let list_only = match (name, arguments.get("test_listing")) {
        (_, None) => false,
        ("impact", Some(Value::Bool(enabled))) if !arguments.contains_key("symbol") => *enabled,
        _ => {
            return Err(CodeFactsError::Mcp(
                "test_listing must be a boolean with a file-only impact target".into(),
            ))
        }
    };
    let limit = optional_limit(&arguments)?;
    let format = match optional_string(&arguments, "format")? {
        Some("compact") => Format::Compact,
        Some("full") => Format::Full,
        None | Some("markdown") => Format::Markdown,
        Some(_) => {
            return Err(CodeFactsError::Mcp(
                "'format' must be 'compact', 'full', or 'markdown'".into(),
            ))
        }
    };
    let repository_root = optional_string(&arguments, "repository_root")?.map(str::to_owned);

    let facts = projects.project(repository_root.as_deref())?;

    let result = match name {
        "map" => facts.map(),
        "search" => {
            let detail = optional_search_detail(&arguments)?.unwrap_or(SearchDetail::Facts);
            let context_limit = optional_context_limit(&arguments)?;
            if context_limit.is_some() && detail != SearchDetail::Context {
                return Err(CodeFactsError::Mcp(
                    "context_limit requires detail='context'".into(),
                ));
            }
            facts.search_with_page_scope_detail_options(
                required_string(&arguments, "query")?,
                optional_node_kind(&arguments)?,
                optional_string(&arguments, "path_prefix")?,
                optional_symbol_scope(&arguments)?.unwrap_or(SymbolScope::TopLevel),
                detail,
                context_limit.unwrap_or(1),
                optional_offset(&arguments)?.unwrap_or(0),
                optional_string(&arguments, "cursor")?,
                limit,
            )
        }
        "outline" => facts.outline_with_page_scope_options(
            required_string(&arguments, "file_path")?,
            optional_node_kind(&arguments)?,
            optional_symbol_scope(&arguments)?.unwrap_or(SymbolScope::TopLevel),
            optional_offset(&arguments)?.unwrap_or(0),
            optional_string(&arguments, "cursor")?,
            limit,
        ),
        "expand" => {
            let section = optional_string(&arguments, "section")?.unwrap_or("all");
            let cursor = optional_string(&arguments, "cursor")?;
            let query = DefinitionQuery {
                symbol: required_string(&arguments, "symbol")?,
                file_path: optional_string(&arguments, "file_path")?,
                line,
            };
            let path = arguments.contains_key("to")
                || arguments.contains_key("to_file_path")
                || arguments.contains_key("to_line");
            if section == "checked_callees" {
                if path || arguments.contains_key("cursor") {
                    return Err(CodeFactsError::Mcp(
                        "checked_callees takes neither a destination nor a cursor.".into(),
                    ));
                }
                return Ok(tool_result(
                    facts.checked_callees(query, limit, format)?,
                    format,
                ));
            }
            let section = ExpandSection::parse(section)
                .ok_or_else(|| CodeFactsError::Mcp("Invalid expand section".into()))?;
            if path {
                let symbol = required_string(&arguments, "to")?;
                if cursor.is_some() || section != ExpandSection::All {
                    return Err(CodeFactsError::Mcp(
                        "A call path takes neither a section filter nor a cursor.".into(),
                    ));
                }
                let file_path = optional_string(&arguments, "to_file_path")?;
                let line = optional_line(&arguments, "to_line")?;
                if line.is_some() && file_path.is_none() {
                    return Err(CodeFactsError::Mcp(
                        "'to_line' requires 'to_file_path'".into(),
                    ));
                }
                let dest = DefinitionQuery {
                    symbol,
                    file_path,
                    line,
                };
                return Ok(tool_result(
                    facts.expand_path(query, dest, limit, format)?,
                    format,
                ));
            }
            let result =
                if format == Format::Full && section == ExpandSection::All && cursor.is_none() {
                    facts.expand_at(query, limit)
                } else {
                    facts.expand_page_at(query, section, cursor, limit, format)
                }?;
            return Ok(tool_result(result, format));
        }
        "impact" if arguments.contains_key("file_paths") || arguments.contains_key("changes") => {
            let explicit = arguments.contains_key("file_paths");
            let selector = if explicit { "file_paths" } else { "changes" };
            if arguments.keys().any(|k| {
                k != selector
                    && (explicit || k != "path_prefix")
                    && !matches!(
                        k.as_str(),
                        "repository_root"
                            | "limit"
                            | "cursor"
                            | "format"
                            | "max_depth"
                            | "test_listing"
                    )
            }) {
                return Err(CodeFactsError::Mcp(
                    "Use file_paths or changes=HEAD alone as target. Only changes accepts path_prefix.".into()));
            }
            let files = if explicit {
                Some(
                    serde_json::from_value::<Vec<String>>(arguments["file_paths"].clone())
                        .map_err(|_| {
                            CodeFactsError::Mcp("file_paths must be an array of paths".into())
                        })?,
                )
            } else {
                if required_string(&arguments, "changes")? != "HEAD" {
                    return Err(CodeFactsError::Mcp("changes must be HEAD".into()));
                }
                None
            };
            facts.batch_impact(
                files.as_deref(),
                optional_string(&arguments, "path_prefix")?,
                optional_positive_integer(&arguments, "max_depth")?,
                limit,
                optional_string(&arguments, "cursor")?,
                list_only,
            )
        }
        "impact" if !arguments.contains_key("symbol") && !arguments.contains_key("file_path") => {
            return Err(CodeFactsError::Mcp(
                "impact requires symbol, file_path, file_paths or changes=HEAD".into(),
            ));
        }
        "impact" if arguments.contains_key("path_prefix") => {
            return Err(CodeFactsError::Mcp(
                "impact path_prefix requires changes=HEAD".into(),
            ));
        }
        "impact" if !arguments.contains_key("symbol") => {
            if arguments.keys().any(|k| {
                !matches!(
                    k.as_str(),
                    "file_path"
                        | "repository_root"
                        | "limit"
                        | "format"
                        | "cursor"
                        | "max_depth"
                        | "test_listing"
                )
            }) {
                return Err(CodeFactsError::Mcp("file-only impact accepts file_path, max_depth, limit, cursor, test_listing, repository_root and format. Provide symbol for line or detail.".into()));
            }
            facts.file_impact(
                required_string(&arguments, "file_path")?,
                optional_positive_integer(&arguments, "max_depth")?,
                limit,
                optional_string(&arguments, "cursor")?,
                list_only,
            )
        }
        "impact" if arguments.get("detail").and_then(Value::as_str) == Some("test_paths") => {
            if arguments.contains_key("cursor") {
                return Err(CodeFactsError::Mcp(
                    "test_paths does not accept a cursor. Narrow the symbol or depth.".into(),
                ));
            }
            facts.test_paths(
                ImpactOptions {
                    symbol: required_string(&arguments, "symbol")?,
                    file_path: optional_string(&arguments, "file_path")?,
                    max_depth: optional_positive_integer(&arguments, "max_depth")?,
                    limit,
                },
                line,
            )
        }
        "impact" => facts.impact_page(
            ImpactOptions {
                symbol: required_string(&arguments, "symbol")?,
                file_path: optional_string(&arguments, "file_path")?,
                max_depth: optional_positive_integer(&arguments, "max_depth")?,
                limit,
            },
            optional_search_detail(&arguments)? == Some(SearchDetail::Context),
            optional_string(&arguments, "cursor")?,
            line,
        ),
        "path" => facts.path_with_files(
            required_string(&arguments, "from")?,
            optional_string(&arguments, "from_file_path")?,
            required_string(&arguments, "to")?,
            optional_string(&arguments, "to_file_path")?,
            limit,
        ),
        _ => unreachable!("tool name was validated before project selection"),
    }?;
    Ok(tool_result(format.present_for(name, result), format))
}

fn required_string<'a>(arguments: &'a Map<String, Value>, key: &str) -> Result<&'a str> {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| CodeFactsError::Mcp(format!("'{key}' must be a non-empty string")))
}

fn optional_line(args: &Map<String, Value>, key: &str) -> Result<Option<u32>> {
    optional_positive_integer(args, key)?
        .map(|line| {
            u32::try_from(line).map_err(|_| CodeFactsError::Mcp(format!("'{key}' is too large")))
        })
        .transpose()
}

fn optional_positive_integer(arguments: &Map<String, Value>, key: &str) -> Result<Option<usize>> {
    let Some(value) = arguments.get(key) else {
        return Ok(None);
    };
    let value = value
        .as_u64()
        .filter(|value| *value > 0)
        .ok_or_else(|| CodeFactsError::Mcp(format!("'{key}' must be a positive integer")))?;
    usize::try_from(value)
        .map(Some)
        .map_err(|_| CodeFactsError::Mcp(format!("'{key}' is too large")))
}

fn optional_string<'a>(arguments: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.is_empty() => Ok(Some(value)),
        _ => Err(CodeFactsError::Mcp(format!(
            "'{key}' must be a non-empty string when present"
        ))),
    }
}

fn optional_limit(arguments: &Map<String, Value>) -> Result<Option<usize>> {
    match arguments.get("limit") {
        None => Ok(None),
        Some(value) => {
            let value = value.as_u64().filter(|value| *value > 0).ok_or_else(|| {
                CodeFactsError::Mcp("'limit' must be a positive integer when present".into())
            })?;
            usize::try_from(value)
                .map(Some)
                .map_err(|_| CodeFactsError::Mcp("'limit' is too large for this platform".into()))
        }
    }
}

fn optional_offset(arguments: &Map<String, Value>) -> Result<Option<usize>> {
    match arguments.get("offset") {
        None => Ok(None),
        Some(value) => {
            let value = value.as_u64().ok_or_else(|| {
                CodeFactsError::Mcp("'offset' must be a non-negative integer when present".into())
            })?;
            let offset = usize::try_from(value).map_err(|_| {
                CodeFactsError::Mcp("'offset' is too large for this platform".into())
            })?;
            if i64::try_from(offset).is_err() {
                return Err(CodeFactsError::Mcp("'offset' is too large".into()));
            }
            Ok(Some(offset))
        }
    }
}

fn optional_node_kind(arguments: &Map<String, Value>) -> Result<Option<NodeKind>> {
    let Some(kind) = optional_string(arguments, "kind")? else {
        return Ok(None);
    };
    NodeKind::from_str_loose(kind)
        .filter(|parsed| parsed.as_str() == kind)
        .map(Some)
        .ok_or_else(|| {
            CodeFactsError::Mcp(format!(
                "'kind' must be one of the supported serialized node kinds, got '{kind}'"
            ))
        })
}

fn optional_symbol_scope(arguments: &Map<String, Value>) -> Result<Option<SymbolScope>> {
    let Some(scope) = optional_string(arguments, "scope")? else {
        return Ok(None);
    };
    SymbolScope::parse(scope).map(Some).ok_or_else(|| {
        CodeFactsError::Mcp(format!(
            "'scope' must be 'top_level' or 'all', got '{scope}'"
        ))
    })
}

fn optional_search_detail(arguments: &Map<String, Value>) -> Result<Option<SearchDetail>> {
    let Some(detail) = optional_string(arguments, "detail")? else {
        return Ok(None);
    };
    SearchDetail::parse(detail).map(Some).ok_or_else(|| {
        CodeFactsError::Mcp(format!(
            "'detail' must be 'facts' or 'context', got '{detail}'"
        ))
    })
}

fn optional_context_limit(arguments: &Map<String, Value>) -> Result<Option<usize>> {
    let Some(value) = arguments.get("context_limit") else {
        return Ok(None);
    };
    let value = value
        .as_u64()
        .filter(|value| (1..=3).contains(value))
        .ok_or_else(|| {
            CodeFactsError::Mcp("'context_limit' must be an integer from 1 through 3".into())
        })?;
    usize::try_from(value)
        .map(Some)
        .map_err(|_| CodeFactsError::Mcp("'context_limit' is too large for this platform".into()))
}

fn tool_result(value: Value, format: Format) -> Value {
    let text = format.text(&value);
    if format == Format::Markdown {
        return json!({
            "content": [{ "type": "text", "text": text }],
            "isError": false,
        });
    }
    // MCP clients that do not consume `structuredContent` still need the
    // complete serialized result in TextContent. Keep that compatibility
    // payload compact: pretty-printing repeats structural whitespace without
    // adding any source-backed fact.
    let mut reply = json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false,
    });
    reply["structuredContent"] = value;
    reply
}

fn tool_error(message: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": message }],
        "isError": true,
    })
}

fn json_rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn unsupported_protocol_version_error(id: Value, requested: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32022,
            "message": "Unsupported protocol version",
            "data": {
                "supported": supported_protocol_versions(),
                "requested": requested
            }
        }
    })
}

fn write_json(output: &mut impl Write, value: Value) -> Result<()> {
    serde_json::to_writer(&mut *output, &value)?;
    output.write_all(b"\n").map_err(CodeFactsError::Io)?;
    output.flush().map_err(CodeFactsError::Io)
}

fn tool_definitions(tools: ToolProfile, root_required: bool) -> Vec<Value> {
    tools.names().iter().map(|&name| {
        let mut tool = match name {
            "explore" => definition(name, "Orient in an unfamiliar repository, locate implementation from code terms, or read cited source ranges. Use route for Python HTTP handlers and possible test requests by verb and declared pattern. For Python state changes and cleanup, pair file_path with state_fields to group self.field uses by name. Use changes=HEAD for edited functions and their direct static callers in an indexed Git checkout, or patch for a supplied diff. For one identifier, name or a query like 'Who calls send?' shows definitions and possible calls by spelling. Check receivers. A question like 'How does start reach finish?' shows JS/TS or Python definitions and call lines when available. Only a static path links verified steps. For several names, definition_names returns definitions and call_names shows call candidates by spelling. Use test_terms for tests containing all words, including embedded examples. Omit all selectors for an entry/module map; use query for ranked, source-verified candidates and path_prefix to narrow scope. Complete small definitions are returned when space permits; use reads to batch up to eight ranges when source is incomplete. Text output includes freshness, locations and omissions within max_bytes. Lexical candidates require judgment. Set repository_root for a rootless server.",
            schema(json!({
                "repository_root": repository_root_schema(),
                "route": string_schema("Python declaration such as POST /auth/login or GET /items/{item_id}. Literal Flask/Quart, FastAPI and aiohttp decorators with local prefixes. Follows explicit FastAPI include_router imports. Check dynamic prefixes and spelling-only test requests. Optional path_prefix, max_bytes and repository_root only."),
                "changes":{"type":"string","enum":["HEAD"],"description":"Compare current indexed files (including untracked) to local HEAD in a trusted Git checkout. Uses read-only Git. No staged-only view or deleted bodies. Optional path_prefix, check_calls, max_bytes, repository_root."},
                "check_calls":{"type":"boolean","description":"For changes or patch, optionally ask installed language servers about sampled Python and JS/TS method calls. Reports exact definition matches separately. Requires a trusted project. Default false."},
                "patch":{
                    "type":"string","minLength":1,"maxLength":crate::service::MAX_PATCH_BYTES,
                    "description":"UTF-8 text from git diff --full-index --no-renames -U0 HEAD -- (1 MiB, 128 files). Shows current function ranges crossing added lines and direct static calls. Deletions have no current range. No Git invocation. Optional check_calls, max_bytes and repository_root."
                },
                "test_listing": {
                    "type": "boolean",
                    "description": "With test_terms, return matching names and source ranges only. Default listing budget 9000 bytes."
                },
                "test_terms": {
                    "type": "array", "minItems": 1, "maxItems": 8,
                    "description": "Read test-associated functions containing all words anywhere in one definition, including strings and comments. Case-insensitive identifiers or underscore components. Lexical matches only. Accepts test_listing, path_prefix, max_bytes and repository_root.",
                    "items": {"type":"string","pattern":"^[A-Za-z0-9_]+$","maxLength":128}
                },
                "state_fields": {
                    "type": "array", "maxItems": 12,
                    "items": { "type": "string", "pattern": "^[A-Za-z_][A-Za-z0-9_]{0,127}$" },
                    "description": "Requires file_path (.py). List bare fields or [] for all. Shows reads, assignments, deletions and method calls on literal self.field by lexical scope, including subscripts. Excludes direct self.method() and aliases. Calls do not prove mutation. Optional max_bytes (default 9000) and repository_root only."
                },
                "definition_names": {
                    "type": "array", "minItems": 1, "maxItems": 8,
                    "description": "Look up a bare name or exact indexed label like Client.send. A missing label may be unindexed. Includes alternatives without inferring dispatch. Accepts only path_prefix, max_bytes and repository_root alongside definition_names.",
                    "items": {"type":"string","pattern":"^[A-Za-z_$][A-Za-z0-9_$]*([.][A-Za-z_$][A-Za-z0-9_$]*)*$","maxLength":128}
                },
                "name": {
                    "type":"string","pattern":"^[A-Za-z_$][A-Za-z0-9_$]*$","maxLength":128,
                    "description":"Show indexed definitions and same-spelling call lines together with source. No dispatch inferred. Accepts only path_prefix, max_bytes and repository_root alongside name."
                },
                "call_names": {
                    "type": "array", "minItems": 1, "maxItems": 8,
                    "description": "Show indexed call candidates by exact bare name, including unresolved receivers. Optional path_prefix and max_bytes. Omit definition_names, test_terms, query, file_path, start_line and reads.",
                    "items": {"type":"string","pattern":"^[A-Za-z_$][A-Za-z0-9_$]*$","maxLength":128}
                },
                "query": string_schema("Task or code terms for ranked source. A filtered single name with indexed hits falls back to name. Omit for repository orientation"),
                "path_prefix": string_schema("Optional repository-relative file or directory scope"),
                "file_path": string_schema("Read a known repository-relative indexed source file or package.json/Cargo.toml; omit query/path_prefix"),
                "start_line": { "type": "integer", "minimum": 1, "description": "Starting line for file_path follow-up, default 1" },
                "reads": {
                    "type": "array", "minItems": 1, "maxItems": 8,
                    "description": "Read up to eight repository-relative ranges from indexed source or package.json/Cargo.toml; omit query, path_prefix, file_path and start_line. In a batch, unindexed inputs and ranges starting past EOF are unavailable; verified siblings remain readable within max_bytes. No readable ranges is an error.",
                    "items": schema(json!({
                        "file_path": string_schema("Repository-relative indexed source file or package.json/Cargo.toml"),
                        "start_line": { "type": "integer", "minimum": 1, "description": "First line, default 1" },
                        "end_line": { "type": "integer", "minimum": 1, "description": "Inclusive last line, clipped to EOF with a notice; omit to read onward within the response budget" }
                    }), &["file_path"])
                },
                "max_bytes": { "type": "integer", "minimum": 2000, "maximum": 32000, "default": 24000, "description": "Total rendered UTF-8 response budget, including source and evidence metadata; not an exact token count" }
            }), &[])),
            "impact" => tool(name, "Supply a symbol to trace bounded static dependents, shortest witness edges and test-associated symbols. Review sites distinguish semantic references from unverified candidates. For Python, detail=test_paths traces named tests through static calls and optional per-call definition checks. Find dependent tests by file_path, file_paths or changes=HEAD. Trace Go Test functions through static calls, explicit Python imports and relative JS/TS imports, re-exports and literal require. Includes helpers and type imports. Neither mode establishes runtime coverage or complete dispatch.", schema(json!({ "repository_root": repository_root_schema(), "symbol": string_schema("Symbol name, exact ID, Owner.method (Python, Go, JS, TS) or Rust impl Receiver::method / <Receiver as Trait>::method"), "file_path": string_schema("Project-relative file for symbol selection, or changed Go, Python or JS/TS file when symbol is omitted"), "max_depth": { "type": "integer", "minimum": 1, "maximum": 10, "default": 3, "description": "Maximum static hops in symbol or file mode, including container-member transitions for symbols" }, "limit": limit_schema(), "format": { "type": "string", "enum": ["compact","full","markdown"] } }), &[])),
            "map" => tool(name, "Repository structure, language mix, and symbol counts. Use for an overview; start with search when a symbol or code term is already known. Set repository_root to select a project.", schema(json!({ "repository_root": repository_root_schema() }), &[])),
            "search" => tool(name, "Find source-backed symbols, endpoints, and documentation headings. Start with a known identifier or a short code term; exact symbol names rank first, and FTS words match prefixes joined by AND. For an empty result, shorten to one distinctive term or use ordinary text search to discover an identifier. detail=context includes bounded definition source and direct relationships; use it when investigating behavior to avoid a separate definition read. Narrow with kind/path_prefix/scope. Set repository_root to select a project. Continue pages with next_cursor.", schema(json!({ "query": string_schema("Known identifier or short code terms; FTS requires every word prefix. Full questions and paraphrases may return no matches."), "repository_root": repository_root_schema(), "kind": kind_schema(), "path_prefix": string_schema("Optional selected-project-relative file or directory prefix"), "scope": scope_schema(), "detail": detail_schema(), "context_limit": context_limit_schema(), "cursor": cursor_schema(), "offset": offset_schema(), "limit": limit_schema() }), &["query"])),
            "outline" => tool(name, "List indexed symbols or documentation headings in one selected-project-relative file. Set repository_root to select a project for this call. The default top_level scope excludes local variables; pass scope=all for implementation detail. Optionally filter by kind. Continue with next_cursor to keep all pages on one index snapshot; offset is legacy compatibility only.", schema(json!({ "repository_root": repository_root_schema(), "file_path": string_schema("Selected-project-relative file path"), "kind": kind_schema(), "scope": scope_schema(), "cursor": cursor_schema(), "offset": offset_schema(), "limit": limit_schema() }), &["file_path"])),
            "expand" => tool(name, "Inspect one definition with bounded source, callers, callees, references and related tests. For Go, Rust, Python and JS/TS, section=checked_callees shows static calls, call lines and unresolved counts. Python and JS/TS can include exact local server matches. Supply to for a shortest static call path with locations and short, verified call lines where available. If none is found, Python and JS/TS may show a separate path checked by a local language server, or unverified same-class source lines offline. Set repository_root to select a project for this call. When a user-installed supported LSP is available, include separately labeled semantic reference locations. Use a symbol id or add file_path to disambiguate.", schema(json!({ "repository_root": repository_root_schema(), "symbol": string_schema("Symbol name, exact ID, Owner.method (Python, Go, JS, TS) or Rust impl Receiver::method / <Receiver as Trait>::method"), "file_path": string_schema("Optional selected-project-relative disambiguator"), "limit": limit_schema() }), &["symbol"])),
            "path" => tool(name, "Find a shortest bounded static call path in one project with locations and short, verified call lines where available. Python and JS/TS can also show a separate path checked by a local language server, or unverified same-class source lines offline. Set repository_root to select that project; static relationships are not merged across projects. Optional file paths disambiguate duplicate names. A missing path never claims runtime unreachability.", schema(json!({ "repository_root": repository_root_schema(), "from": string_schema("Source symbol name or exact id"), "from_file_path": string_schema("Optional selected-project-relative source disambiguator"), "to": string_schema("Target symbol name or exact id"), "to_file_path": string_schema("Optional selected-project-relative target disambiguator"), "limit": limit_schema() }), &["from", "to"])),
            _ => unreachable!("invalid MCP tool in profile"),
        };
        if root_required {
            let schema = &mut tool["inputSchema"];
            schema["required"].as_array_mut().expect("required array").push(json!("repository_root"));
            schema["properties"]["repository_root"]["description"] = json!("Project root for this call. Use an absolute path to avoid server-working-directory ambiguity.");
        }
        tool
    })
    .collect()
}

fn tool(name: &str, description: &str, mut input_schema: Value) -> Value {
    input_schema["properties"]["format"] = json!({
        "type": "string", "enum": ["compact", "full", "markdown"], "default": "markdown",
        "description": "markdown (default) returns readable text with source locations, relationship certainty and continuations. compact returns JSON with shared evidence and anchors; full returns nested JSON facts. Both JSON formats include structuredContent."
    });
    if matches!(name, "expand" | "impact") {
        input_schema["properties"]["line"] = json!({
            "type":"integer", "minimum":1, "maximum":u32::MAX,
            "description":"With file_path, select a declaration whose current indexed range contains this 1-based line. Never picks the nearest match. Omit for name-only lookup."
        });
        input_schema["dependentRequired"] = json!({"line":["file_path"]});
    }
    if name == "impact" {
        // Some hosts reject top-level anyOf for MCP tools. State the same
        // contract as a conditional and still enforce it in call_tool.
        input_schema["properties"]["limit"] = json!({"type":"integer","minimum":1,"maximum":250,"default":20,"description":"20 by default. Up to 50 for symbol impact. For file queries request up to 250 test files with supporting paths, also bounded by response size."});
        input_schema["properties"]["test_listing"] = json!({"type":"boolean","description":"File impact only. Return test paths without call or import chains. To inspect this page omit test_listing and pass evidence_cursor as cursor. Full pages may be shorter."});
        input_schema["properties"]["file_paths"] = json!({"type":"array","minItems":1,"maxItems":32,"uniqueItems":true,"items":{"type":"string","minLength":1,"maxLength":1024},"description":"Indexed Go, Python and JS/TS files. Shortest call paths per Go test function or import paths per test file for each reachable change. Changed test files include themselves at distance zero."});
        input_schema["properties"]["changes"] = json!({"type":"string","enum":["HEAD"],"description":"Compare current indexed files (including untracked) to local Git HEAD. Trace tests for up to 32 changed Go, Python and JS/TS files. Deleted bodies skipped. Trusted checkouts only."});
        input_schema["properties"]["path_prefix"]=string_schema("Only with changes=HEAD. Restrict changed files, keeping test paths outside the prefix.");
        input_schema["if"] = json!({"required":["file_path"]});
        input_schema["else"] = json!({"if":{"required":["file_paths"]},"else":{"if":{"required":["changes"]},"else":{"required":["symbol"]}}});
        input_schema["dependentSchemas"] = json!({
            "symbol":{"properties":{"limit":{"maximum":50},"test_listing":false}},
            "detail":{"if":{"properties":{"detail":{"const":"test_paths"}}},"then":{"properties":{"cursor":false}}},
            "file_paths":{"properties":{"symbol":false,"file_path":false,"changes":false}},
            "changes":{"properties":{"symbol":false,"file_path":false,"file_paths":false}}
        });
        input_schema["dependentRequired"] =
            json!({"line":["file_path","symbol"],"detail":["symbol"],"path_prefix":["changes"]});
        input_schema["properties"]["cursor"] = json!({"type":"string","minLength":1,
        "description":"For a file, file list or HEAD pass next_cursor for more tests. With a symbol pass review.file_cursor to continue file-scoped static calls, review.next_cursor for JS/TS definition checks or conditional sites, or direct_calls.next_cursor for ambiguous Go/Rust static calls or Python and JS/TS checks. Use one cursor verbatim with the same target. Symbol follow-up pages omit traversal and tests. Restart after source changes."});
        input_schema["properties"]["detail"] = json!({
            "type":"string","enum":["facts","context","test_paths"],"default":"facts",
            "description":"test_paths shows test_* entry points for a Python method or function, with bounded call chains. No runner or coverage. Up to 50 results without a cursor. Limited search may miss tests. context shows bounded method receiver syntax in Python, JS/TS, Go and Rust. With only a name it can group direct calls by declaration across files. Match target_id to matches[].id. Python may show nearby isinstance assertions, assignments and conditional sites. For a selected JS/TS method the first page may show other definitions found by the language server and calls back to the selection inside those methods. Arguments are elided. Verify dispatch."
        });
    }
    if name == "expand" {
        input_schema["properties"]["to"]=string_schema("Destination name, qualified method or exact ID. Each step can include a verified call_source line. Look for a static call path, plus a separate Python or JS/TS definition check if no path is found. Omit cursor and section filters. Missing paths do not exclude runtime calls.");
        input_schema["properties"]["to_file_path"] =
            string_schema("Repository-relative file of the destination.");
        input_schema["properties"]["to_line"] = json!({"type":"integer","minimum":1,"maximum":u32::MAX,"description":"1-based line inside the destination declaration."});
        input_schema["dependentRequired"]["to_file_path"] = json!(["to"]);
        input_schema["dependentRequired"]["to_line"] = json!(["to", "to_file_path"]);
        input_schema["dependentSchemas"]["section"] = json!({
            "if":{"properties":{"section":{"const":"checked_callees"}}},
            "then":{"properties":{"cursor":false,"to":false,"to_file_path":false,"to_line":false}}
        });
        input_schema["properties"]["section"] = json!({
            "type": "string", "enum": ["all", "callers", "callees", "checked_callees", "inbound", "outbound", "tests", "semantic"], "default": "all",
            "description": "all includes definition source and relationship sections. A selected section returns only that part. With file_path, callees and checked_callees may show calls for multiple Go or Rust methods while retaining ambiguous status. Check each from ID. checked_callees selects functions and methods. Go and Rust use static bindings. Python and JS/TS can check up to 64 candidate sites. No cursor. Semantic evidence cannot show runtime dispatch. Compact and Markdown expand are bounded to 16384 rendered text bytes; next maps remaining section names to cursors. Continue with the same symbol, section and format. Pass the cursor verbatim from next; programmable clients should read structuredContent.next[section] for JSON or extract the matching Markdown next line instead of retyping it."
        });
        input_schema["properties"]["cursor"] = cursor_schema();
        input_schema["properties"]["limit"] = json!({
            "type": "integer", "minimum": 1, "maximum": 50,
            "description": "Maximum entries per section or nodes in a path (default 20, max 50). Compact and Markdown may return fewer section entries to fit the budget."
        });
    }
    definition(name, description, input_schema)
}

// Move the already built JSON into its envelope. json! converts embedded
// values through to_value, duplicating the full schema or source payload.
fn definition(name: &str, description: &str, input_schema: Value) -> Value {
    let mut item =
        json!({"name":name,"description":description,"annotations":read_only_annotations()});
    item["inputSchema"] = input_schema;
    item
}

fn read_only_annotations() -> Value {
    json!({ "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false })
}

fn schema(properties: Value, required: &[&str]) -> Value {
    let mut object = json!({"type":"object","required":required,"additionalProperties":false});
    object["properties"] = properties;
    object
}

fn string_schema(description: &str) -> Value {
    json!({ "type": "string", "minLength": 1, "description": description })
}

fn repository_root_schema() -> Value {
    string_schema("Optional project root for this call. Required when the server was started without --root; use an absolute path to avoid server-working-directory ambiguity.")
}

fn limit_schema() -> Value {
    json!({ "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum items returned (default 20, capped at 50)" })
}

fn offset_schema() -> Value {
    json!({ "type": "integer", "minimum": 0, "description": "Number of matching items to skip before this bounded page (default 0)" })
}

fn cursor_schema() -> Value {
    json!({ "type": "string", "minLength": 1, "description": "Opaque next_cursor returned by the preceding page. Pass it verbatim from the result object; stale or mismatched snapshots are rejected." })
}

fn kind_schema() -> Value {
    json!({ "type": "string", "enum": ["function", "class", "method", "interface", "type_alias", "enum", "variable", "struct", "trait", "module", "property", "namespace", "constant", "heading", "endpoint"], "description": "Optional exact serialized symbol kind" })
}

fn scope_schema() -> Value {
    json!({ "type": "string", "enum": ["top_level", "all"], "description": "top_level excludes variables declared inside a function or method (default); all retains every indexed symbol" })
}

fn detail_schema() -> Value {
    json!({ "type": "string", "enum": ["facts", "context"], "default": "facts", "description": "facts returns compact SymbolFacts (default); context adds bounded source and direct static neighborhoods in context_entries" })
}

fn context_limit_schema() -> Value {
    json!({ "type": "integer", "minimum": 1, "maximum": 3, "default": 1, "description": "Requires detail=context; highest-ranked results enriched (default 1, capped at 3)" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_envelopes_preserve_the_exact_content_and_id() {
        let mut registry =
            CodeFactsRegistry::open_with_lsp(None, None, crate::lsp::LspMode::Off).unwrap();
        for profile in [ToolProfile::Default, ToolProfile::Explore, ToolProfile::All] {
            let request = json!({"id":"abc\\xyz多行\n☃","jsonrpc":"2.0","method":"tools/list"});
            let response = handle_request(&mut registry, request.clone(), profile).unwrap();
            assert_eq!(response["id"], request["id"]);
            assert_eq!(
                response["result"]["tools"],
                json!(tool_definitions(profile, true))
            );
        }
        let data = json!({"items":[42, false, null, "💡\n\"quoted\"\\", {"nested": "中"}]});
        let reply = tool_result(data.clone(), Format::Full);
        assert_eq!(reply["structuredContent"], data);
        let as_text: Value =
            serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(as_text, data);
        assert_eq!(complete_result(reply)["structuredContent"], data);
    }

    #[test]
    fn page_arguments_validate_without_silent_coercion() {
        let zero_limit = json!({ "limit": 0 });
        assert!(optional_limit(zero_limit.as_object().expect("zero limit arguments")).is_err());

        let negative_offset = json!({ "offset": -1 });
        assert!(optional_offset(
            negative_offset
                .as_object()
                .expect("negative offset arguments")
        )
        .is_err());

        let invalid_kind = json!({ "kind": "const" });
        assert!(
            optional_node_kind(invalid_kind.as_object().expect("invalid kind arguments")).is_err()
        );

        let valid_kind = json!({ "kind": "constant", "offset": 0 });
        let arguments = valid_kind.as_object().expect("valid page arguments");
        assert_eq!(
            optional_node_kind(arguments).expect("valid kind"),
            Some(NodeKind::Constant)
        );
        assert_eq!(optional_offset(arguments).expect("valid offset"), Some(0));

        let invalid_scope = json!({ "scope": "locals_only" });
        assert!(
            optional_symbol_scope(invalid_scope.as_object().expect("invalid scope arguments"))
                .is_err()
        );
        let valid_scope = json!({ "scope": "all" });
        assert_eq!(
            optional_symbol_scope(valid_scope.as_object().expect("valid scope arguments"))
                .expect("valid scope"),
            Some(SymbolScope::All)
        );
    }
}
