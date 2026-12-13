//! Stdio JSON-RPC transport for CodeFacts exploration and exact-fact tools.
//!
//! The transport writes protocol messages only to stdout. Diagnostics belong on
//! stderr so an MCP client never receives corrupted JSONL.

use std::io::{self, BufRead, BufReader, BufWriter, Write};

use serde_json::{json, Map, Value};

use crate::error::{CodeFactsError, Result};
use crate::presentation::Format;
use crate::service::{
    CodeFactsRegistry, ExpandSection, ExploreOptions, ExploreRead, ImpactOptions, SearchDetail,
    SymbolScope,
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
        Some("tools/list") => json!({
            "tools": tool_definitions(tools, projects.requires_repository_root()),
            "ttlMs": TOOL_LIST_CACHE_TTL_MS,
            "cacheScope": TOOL_LIST_CACHE_SCOPE
        }),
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
    id.map(|id| json!({ "jsonrpc": "2.0", "id": id, "result": response }))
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
    if name == "explore" {
        let repository_root = optional_string(&arguments, "repository_root")?;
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
            let section = ExpandSection::parse(section)
                .ok_or_else(|| CodeFactsError::Mcp("Invalid expand section".into()))?;
            let cursor = optional_string(&arguments, "cursor")?;
            let result =
                if format == Format::Full && section == ExpandSection::All && cursor.is_none() {
                    facts.expand(
                        required_string(&arguments, "symbol")?,
                        optional_string(&arguments, "file_path")?,
                        limit,
                    )
                } else {
                    facts.expand_page_with_format(
                        required_string(&arguments, "symbol")?,
                        optional_string(&arguments, "file_path")?,
                        section,
                        cursor,
                        limit,
                        format,
                    )
                }?;
            return Ok(tool_result(result, format));
        }
        "impact" => facts.impact(ImpactOptions {
            symbol: required_string(&arguments, "symbol")?,
            file_path: optional_string(&arguments, "file_path")?,
            max_depth: optional_positive_integer(&arguments, "max_depth")?,
            limit,
        }),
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
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": value,
        "isError": false,
    })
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
    vec![
        json!({
            "name": "explore",
            "description": "Orient in an unfamiliar repository, locate implementation from code terms, or read cited source ranges. For Python state changes and cleanup, pair file_path with state_fields to group self.field uses by name. Use definition_names for exact bare or dot-qualified names with locations and whole definitions when space permits. Use call_names for indexed call candidates by spelling with source and scope. Check receiver identity. Use test_terms for tests containing all words, including embedded examples. Omit all selectors for an entry/module map; use query for ranked, source-verified candidates and path_prefix to narrow scope. Complete small definitions are returned when space permits; use reads to batch up to eight ranges when source is incomplete. Text output includes freshness, locations and omissions within max_bytes. Lexical candidates require judgment. Set repository_root for a rootless server.",
            "inputSchema": schema(json!({
                "repository_root": repository_root_schema(),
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
                "call_names": {
                    "type": "array", "minItems": 1, "maxItems": 8,
                    "description": "Show indexed call candidates by exact bare name, including unresolved receivers. Optional path_prefix and max_bytes. Omit definition_names, test_terms, query, file_path, start_line and reads.",
                    "items": {"type":"string","pattern":"^[A-Za-z_][A-Za-z0-9_]*$","maxLength":128}
                },
                "query": string_schema("Task/behavior description or code terms; omit for repository orientation"),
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
            }), &[]),
            "annotations": read_only_annotations()
        }),
        tool("impact", "Trace bounded static dependents of one confirmed symbol through calls, references, inheritance, implementations and imports; include stored container members. Returns shortest graph-hop distances, witness relationships, test-associated symbols and explicit cutoffs. Separate review sites can show repeated calls, semantic matches and unverified receiver candidates. Use a symbol id or file_path to disambiguate. Results retain extracted static uncertainty and do not establish complete runtime or Go type-system impact.", schema(json!({ "repository_root": repository_root_schema(), "symbol": string_schema("Symbol name, Python Class.method or exact symbol id"), "file_path": string_schema("Optional selected-project-relative disambiguator"), "max_depth": { "type": "integer", "minimum": 1, "maximum": 10, "default": 3, "description": "Maximum static graph hops, including container-member transitions" }, "limit": limit_schema(), "format": { "type": "string", "enum": ["compact","full","markdown"] } }), &["symbol"])),
        tool("map", "Repository structure, language mix, and symbol counts. Use for an overview; start with search when a symbol or code term is already known. Set repository_root to select a project.", schema(json!({ "repository_root": repository_root_schema() }), &[])),
        tool("search", "Find source-backed symbols, endpoints, and documentation headings. Start with a known identifier or a short code term; exact symbol names rank first, and FTS words match prefixes joined by AND. For an empty result, shorten to one distinctive term or use ordinary text search to discover an identifier. detail=context includes bounded definition source and direct relationships; use it when investigating behavior to avoid a separate definition read. Narrow with kind/path_prefix/scope. Set repository_root to select a project. Continue pages with next_cursor.", schema(json!({ "query": string_schema("Known identifier or short code terms; FTS requires every word prefix. Full questions and paraphrases may return no matches."), "repository_root": repository_root_schema(), "kind": kind_schema(), "path_prefix": string_schema("Optional selected-project-relative file or directory prefix"), "scope": scope_schema(), "detail": detail_schema(), "context_limit": context_limit_schema(), "cursor": cursor_schema(), "offset": offset_schema(), "limit": limit_schema() }), &["query"])),
        tool("outline", "List indexed symbols or documentation headings in one selected-project-relative file. Set repository_root to select a project for this call. The default top_level scope excludes local variables; pass scope=all for implementation detail. Optionally filter by kind. Continue with next_cursor to keep all pages on one index snapshot; offset is legacy compatibility only.", schema(json!({ "repository_root": repository_root_schema(), "file_path": string_schema("Selected-project-relative file path"), "kind": kind_schema(), "scope": scope_schema(), "cursor": cursor_schema(), "offset": offset_schema(), "limit": limit_schema() }), &["file_path"])),
        tool("expand", "Return one symbol definition, a verified bounded definition-source excerpt, static callers, callees, references, and related tests from one selected project. Set repository_root to select a project for this call. When a user-installed supported LSP is available, include separately labeled semantic reference locations. Use a symbol id or add file_path to disambiguate.", schema(json!({ "repository_root": repository_root_schema(), "symbol": string_schema("Symbol name, Python Class.method or exact symbol id"), "file_path": string_schema("Optional selected-project-relative disambiguator"), "limit": limit_schema() }), &["symbol"])),
        tool("path", "Find the shortest bounded static calls path within one selected project. Set repository_root to select that project; static relationships are not merged across projects. Optional file paths disambiguate duplicate names. A missing path never claims runtime unreachability.", schema(json!({ "repository_root": repository_root_schema(), "from": string_schema("Source symbol name or exact id"), "from_file_path": string_schema("Optional selected-project-relative source disambiguator"), "to": string_schema("Target symbol name or exact id"), "to_file_path": string_schema("Optional selected-project-relative target disambiguator"), "limit": limit_schema() }), &["from", "to"])),
    ]
    .into_iter()
    .filter(|tool| tools.names().contains(&tool["name"].as_str().expect("tool definition name")))
    .map(|mut tool| {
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
    if name == "expand" {
        input_schema["properties"]["section"] = json!({
            "type": "string", "enum": ["all", "callers", "callees", "inbound", "outbound", "tests", "semantic"], "default": "all",
            "description": "all includes definition source and relationship sections. A selected section returns only that part. Compact and Markdown expand are bounded to 16384 rendered text bytes; next maps remaining section names to cursors. Continue with the same symbol, section and format. Pass the cursor verbatim from next; programmable clients should read structuredContent.next[section] for JSON or extract the matching Markdown next line instead of retyping it."
        });
        input_schema["properties"]["cursor"] = cursor_schema();
        input_schema["properties"]["limit"] = json!({
            "type": "integer", "minimum": 1, "maximum": 50,
            "description": "Maximum entries per section (default 20, max 50); Compact and Markdown may return fewer to fit the total byte budget."
        });
    }
    json!({ "name": name, "description": description, "inputSchema": input_schema, "annotations": read_only_annotations() })
}

fn read_only_annotations() -> Value {
    json!({ "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false })
}

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": properties, "required": required, "additionalProperties": false })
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
