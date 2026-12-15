//! Nativer, abhängigkeitsfreier Stdio-MCP-Server (`wb mcp`, UPG-04).
//!
//! Protokoll: Model Context Protocol über zeilenbegrenztes UTF-8 JSON-RPC 2.0 auf
//! `stdin`/`stdout` (kompakte Einzelzeilen mit `\n` + `flush()`, alle Diagnosen strikt
//! auf `stderr`). Benachrichtigungen (ohne `id`) erzeugen null Ausgabe auf `stdout`.
//!
//! Gleichzeitigkeit: Ein persistentes [`Vault`]; vor jedem Leseaufruf (sofern nicht
//! `--no-sync`) erfolgt `vault.sync()`, und [`wb_core::ReadView`] wird strikt pro
//! Einzelaufruf geöffnet und sofort wieder verworfen — nie über Leerlaufzeiten gehalten,
//! damit SQLite-WAL-Checkpoints anderer `wb`-Prozesse nie blockieren.

use std::io::{BufRead, Write};
use std::path::Path;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use wb_core::{Error, NoteFilter, NotePath, NoteStatus, Vault, exit, fsutil};

use crate::fmt::{self, Ctx};
use crate::write;
use crate::{
    CHECK_LIMIT, CONTEXT_BUDGET, CONTEXT_JOURNAL, CheckArgs, ContextArgs, FlagArgs, FmArgs, GRAPH_BUDGET, GRAPH_LIMIT,
    GraphArgs, HANDOFF_BUDGET, HandoffArgs, LINKS_BUDGET, LIST_BUDGET, LIST_LIMIT, LinksArgs, ListArgs, LogArgs, Mode,
    MvArgs, NewArgs, PatchArgs, READ_BUDGET, RECENT_BUDGET, RECENT_LIMIT, RELATED_BUDGET, RELATED_LIMIT, ReadArgs,
    RecentArgs, RelatedArgs, SEARCH_BUDGET, SEARCH_LIMIT, SEARCH_PER_NOTE, SearchArgs,
};

const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";

const ERR_PARSE: i32 = -32700;
const ERR_INVALID_REQUEST: i32 = -32600;
const ERR_METHOD_NOT_FOUND: i32 = -32601;
const ERR_INVALID_PARAMS: i32 = -32602;
const ERR_INTERNAL: i32 = -32603;
const ERR_RESOURCE_NOT_FOUND: i32 = -32002;

const WRITE_TOOLS: &[&str] = &["wb_new", "wb_log", "wb_flag", "wb_patch", "wb_fm", "wb_mv"];

struct RpcError {
    code: i32,
    message: String,
    data: Option<Value>,
}

impl RpcError {
    fn invalid_params(msg: impl Into<String>) -> Self {
        RpcError { code: ERR_INVALID_PARAMS, message: msg.into(), data: None }
    }
    fn method_not_found(method: &str) -> Self {
        RpcError { code: ERR_METHOD_NOT_FOUND, message: format!("Method not found: {method}"), data: None }
    }
    fn resource_not_found(uri: &str, detail: Option<String>) -> Self {
        let message = match detail {
            Some(d) => format!("Resource not found: {uri} ({d})"),
            None => format!("Resource not found: {uri}"),
        };
        RpcError { code: ERR_RESOURCE_NOT_FOUND, message, data: Some(json!({ "uri": uri })) }
    }
    fn internal(msg: impl Into<String>) -> Self {
        RpcError { code: ERR_INTERNAL, message: msg.into(), data: None }
    }
}

/// Startet die synchrone Stdio-MCP-Schleife auf `stdin`/`stdout`.
pub(crate) fn serve(vault: &Vault, no_sync: bool, global: &[(String, Option<String>)]) -> Result<i32, Error> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    serve_io(vault, no_sync, global, stdin.lock(), stdout.lock())
}

fn serve_io<R: BufRead, W: Write>(
    vault: &Vault,
    no_sync: bool,
    global: &[(String, Option<String>)],
    mut reader: R,
    mut writer: W,
) -> Result<i32, Error> {
    let mut server = McpServer { vault, no_sync, global, initialized: false };
    let mut raw = Vec::new();
    loop {
        raw.clear();
        let n = match reader.read_until(b'\n', &mut raw) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => return Err(Error::Io { path: "stdin".into(), source: e }),
        };
        let _ = n;
        let line_bytes = strip_line_ending(&raw);
        if line_bytes.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let resp = match std::str::from_utf8(line_bytes) {
            Err(e) => Some(error_response(Value::Null, ERR_PARSE, &format!("Invalid UTF-8: {e}"), None)),
            Ok(line) => match serde_json::from_str::<Value>(line) {
                Err(e) => Some(error_response(Value::Null, ERR_PARSE, &format!("Parse error: {e}"), None)),
                Ok(val) => server.handle_message(val),
            },
        };
        if let Some(msg) = resp
            && let Err(e) = write_json_line(&mut writer, &msg)
        {
            if e.kind() == std::io::ErrorKind::BrokenPipe {
                break;
            }
            return Err(Error::Io { path: "stdout".into(), source: e });
        }
    }
    Ok(exit::OK)
}

fn strip_line_ending(bytes: &[u8]) -> &[u8] {
    let b = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    b.strip_suffix(b"\r").unwrap_or(b)
}

fn write_json_line<W: Write>(writer: &mut W, msg: &Value) -> std::io::Result<()> {
    let encoded = serde_json::to_string(msg).expect("json-rpc response serialization");
    writer.write_all(encoded.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn ok_response(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn error_response(id: Value, code: i32, message: &str, data: Option<Value>) -> Value {
    let mut err = Map::new();
    err.insert("code".into(), json!(code));
    err.insert("message".into(), json!(message));
    if let Some(d) = data {
        err.insert("data".into(), d);
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": Value::Object(err),
    })
}

fn is_valid_id(v: &Value) -> bool {
    v.is_string() || v.is_number() || v.is_null()
}

fn format_error(e: &Error) -> String {
    let mut s = format!("error[{}]: {}", e.code(), fmt::clean(&e.to_string()));
    if let Some(hint) = e.hint() {
        s.push_str(&format!("\nhint: {}", fmt::clean(&hint)));
    }
    s
}

fn tool_ok(text: String) -> Value {
    json!({
        "content": [
            {
                "type": "text",
                "text": text,
            }
        ],
        "isError": false,
    })
}

fn tool_error(e: &Error) -> Value {
    json!({
        "content": [
            {
                "type": "text",
                "text": format_error(e),
            }
        ],
        "isError": true,
    })
}

fn parse_mcp_format(s: Option<&str>) -> Result<Mode, Error> {
    match s {
        None => Ok(Mode::Agent),
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "agent" | "text" => Ok(Mode::Agent),
            "json" | "json-utf8" => Ok(Mode::JsonUtf8),
            "json-ascii" => Ok(Mode::Json),
            "jsonl" => Ok(Mode::Jsonl),
            "paths" => Ok(Mode::Paths),
            "human" => Ok(Mode::Human),
            _ => Err(Error::Usage {
                message: format!("unbekanntes Ausgabeformat: {raw}"),
                hint: Some("agent | json | json-utf8 | jsonl | paths".into()),
            }),
        },
    }
}

fn text_token_cost(s: &str) -> u32 {
    s.lines().fold(0u32, |acc, l| acc.saturating_add(fmt::cost(l)))
}

struct McpServer<'a> {
    vault: &'a Vault,
    no_sync: bool,
    global: &'a [(String, Option<String>)],
    initialized: bool,
}

impl<'a> McpServer<'a> {
    fn ctx(&self, mode: Mode) -> Ctx {
        Ctx { mode, color: false, global: self.global.to_vec() }
    }

    fn sync_if_enabled(&self) -> Result<(), Error> {
        if !self.no_sync {
            self.vault.sync()?;
        }
        Ok(())
    }

    fn handle_message(&mut self, val: Value) -> Option<Value> {
        let Some(obj) = val.as_object() else {
            return Some(error_response(Value::Null, ERR_INVALID_REQUEST, "Invalid Request: expected JSON object", None));
        };
        let has_id = obj.contains_key("id");
        let id_raw = obj.get("id");
        let safe_id = id_raw.filter(|v| is_valid_id(v)).cloned().unwrap_or(Value::Null);

        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Some(error_response(safe_id, ERR_INVALID_REQUEST, "Invalid Request: jsonrpc must be \"2.0\"", None));
        }
        if has_id && !id_raw.is_some_and(is_valid_id) {
            return Some(error_response(Value::Null, ERR_INVALID_REQUEST, "Invalid Request: id must be a string or number", None));
        }
        let Some(method) = obj.get("method").and_then(Value::as_str).filter(|m| !m.is_empty()) else {
            return Some(error_response(safe_id, ERR_INVALID_REQUEST, "Invalid Request: method must be a non-empty string", None));
        };
        let params = obj.get("params");

        // JSON-RPC 2.0 Benachrichtigungen (ohne `id`) erhalten strikt keine Antwort.
        if !has_id {
            if method == "notifications/initialized" {
                self.initialized = true;
            }
            return None;
        }

        let res = match method {
            "initialize" => self.handle_initialize(params),
            "ping" => self.handle_ping(params),
            "tools/list" => self.handle_tools_list(params),
            "tools/call" => self.handle_tools_call(params),
            "resources/list" => self.handle_resources_list(params),
            "resources/templates/list" => self.handle_resource_templates_list(params),
            "resources/read" => self.handle_resources_read(params),
            _ => Err(RpcError::method_not_found(method)),
        };

        Some(match res {
            Ok(result) => ok_response(safe_id, result),
            Err(err) => error_response(safe_id, err.code, &err.message, err.data),
        })
    }

    fn handle_initialize(&self, params: Option<&Value>) -> Result<Value, RpcError> {
        let negotiated = match params {
            None | Some(Value::Null) => LATEST_PROTOCOL_VERSION,
            Some(Value::Object(map)) => match map.get("protocolVersion") {
                None | Some(Value::Null) => LATEST_PROTOCOL_VERSION,
                Some(Value::String(ver)) => {
                    if SUPPORTED_PROTOCOL_VERSIONS.contains(&ver.as_str()) {
                        SUPPORTED_PROTOCOL_VERSIONS.iter().copied().find(|&v| v == ver.as_str()).unwrap()
                    } else {
                        LATEST_PROTOCOL_VERSION
                    }
                }
                Some(_) => return Err(RpcError::invalid_params("protocolVersion must be a string")),
            },
            Some(_) => return Err(RpcError::invalid_params("initialize params must be an object")),
        };
        Ok(json!({
            "protocolVersion": negotiated,
            "capabilities": {
                "tools": {},
                "resources": {},
            },
            "serverInfo": {
                "name": "wb",
                "version": wb_core::VERSION,
            },
        }))
    }

    fn handle_ping(&self, params: Option<&Value>) -> Result<Value, RpcError> {
        if let Some(p) = params
            && !p.is_object()
            && !p.is_null()
        {
            return Err(RpcError::invalid_params("ping params must be an object or null"));
        }
        Ok(json!({}))
    }

    fn handle_tools_list(&self, params: Option<&Value>) -> Result<Value, RpcError> {
        if let Some(p) = params
            && !p.is_object()
            && !p.is_null()
        {
            return Err(RpcError::invalid_params("tools/list params must be an object"));
        }
        Ok(json!({ "tools": tool_definitions(self.vault.is_read_only()) }))
    }

    fn handle_tools_call(&self, params: Option<&Value>) -> Result<Value, RpcError> {
        let Some(map) = params.and_then(Value::as_object) else {
            return Err(RpcError::invalid_params("tools/call requires a params object"));
        };
        let Some(name) = map.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return Err(RpcError::invalid_params("tools/call requires a non-empty string `name`"));
        };
        let args_val = match map.get("arguments") {
            None | Some(Value::Null) => Value::Object(Map::new()),
            Some(v @ Value::Object(_)) => v.clone(),
            Some(_) => return Err(RpcError::invalid_params("tools/call `arguments` must be an object")),
        };

        if WRITE_TOOLS.contains(&name) {
            if self.vault.is_read_only() {
                let sub = name.strip_prefix("wb_").unwrap_or(name);
                return Ok(tool_error(&Error::ReadOnly { action: format!("wb {sub}"), hint: None }));
            }
            return self.call_write_tool(name, args_val);
        }

        self.call_read_tool(name, args_val)
    }

    fn call_read_tool(&self, name: &str, args_val: Value) -> Result<Value, RpcError> {
        match name {
            "wb_context" => {
                let input: ContextInput = parse_tool_args(name, args_val)?;
                let mode = match parse_mcp_format(input.format.as_deref()) {
                    Ok(m) => m,
                    Err(e) => return Ok(tool_error(&e)),
                };
                let args = ContextArgs {
                    project: input.project,
                    cwd: input.cwd,
                    budget: input.budget.unwrap_or(CONTEXT_BUDGET),
                    journal: input.journal.unwrap_or(CONTEXT_JOURNAL),
                    topics_offset: input.topics_offset.unwrap_or(0),
                    topics_limit: input.topics_limit,
                    topics_only: input.topics_only.unwrap_or(false),
                };
                self.run_read_scoped(mode, |out, ctx| fmt::context(out, ctx, self.vault, &args).map(|_| ()))
            }
            "wb_search" => {
                let input: SearchInput = parse_tool_args(name, args_val)?;
                let mode = match parse_mcp_format(input.format.as_deref()) {
                    Ok(m) => m,
                    Err(e) => return Ok(tool_error(&e)),
                };
                let terms = match (input.query, input.terms) {
                    (Some(q), _) => {
                        if q.trim().is_empty() {
                            Vec::new()
                        } else {
                            vec![q]
                        }
                    }
                    (None, Some(t)) => t,
                    (None, None) => Vec::new(),
                };
                let args = SearchArgs {
                    terms,
                    project: input.project,
                    note_type: input.note_type,
                    status: input.status,
                    all: input.all.unwrap_or(false),
                    kind: input.kind,
                    prefix: input.prefix,
                    tags: input.tags.unwrap_or_default(),
                    since: input.since,
                    until: input.until,
                    sort: input.sort.unwrap_or_else(|| "score".to_string()),
                    offset: input.offset.unwrap_or(0),
                    limit: input.limit.unwrap_or(SEARCH_LIMIT),
                    per_note: input.per_note.unwrap_or(SEARCH_PER_NOTE),
                    budget: input.budget.unwrap_or(SEARCH_BUDGET),
                };
                self.run_read_scoped(mode, |out, ctx| fmt::search(out, ctx, self.vault, &args).map(|_| ()))
            }
            "wb_read" => {
                let input: ReadInput = parse_tool_args(name, args_val)?;
                let addresses = match (input.addresses, input.address) {
                    (Some(addrs), _) => addrs,
                    (None, Some(addr)) => vec![addr],
                    (None, None) => return Err(RpcError::invalid_params("wb_read requires `addresses` (array of strings)")),
                };
                if addresses.is_empty() {
                    return Ok(tool_error(&Error::Usage {
                        message: "mindestens eine Notizadresse in `addresses` erforderlich".into(),
                        hint: Some("z. B. {\"addresses\": [\"Projects/Demo/00 Overview\"]}".into()),
                    }));
                }
                let mode = match parse_mcp_format(input.format.as_deref()) {
                    Ok(m) => m,
                    Err(e) => return Ok(tool_error(&e)),
                };
                let args = ReadArgs {
                    addresses,
                    part: input.part,
                    lines: input.lines,
                    tail: input.tail,
                    outline: input.outline.unwrap_or(false),
                    links: input.links.unwrap_or(false),
                    budget: input.budget.unwrap_or(READ_BUDGET),
                };
                self.run_read_scoped(mode, |out, ctx| fmt::read(out, ctx, self.vault, &args).map(|_| ()))
            }
            "wb_links" => {
                let input: LinksInput = parse_tool_args(name, args_val)?;
                let mode = match parse_mcp_format(input.format.as_deref()) {
                    Ok(m) => m,
                    Err(e) => return Ok(tool_error(&e)),
                };
                let args = LinksArgs {
                    note: input.note,
                    incoming: input.incoming.unwrap_or(false),
                    outgoing: input.outgoing.unwrap_or(false),
                    depth: input.depth.unwrap_or(1),
                    dead: input.dead.unwrap_or(false),
                    unlinked: input.unlinked.unwrap_or(false),
                    offset: input.offset.unwrap_or(0),
                    budget: input.budget.unwrap_or(LINKS_BUDGET),
                };
                self.run_read_scoped(mode, |out, ctx| {
                    let (text, _) = fmt::links(ctx, self.vault, &args)?;
                    out.extend_from_slice(text.as_bytes());
                    Ok(())
                })
            }
            "wb_graph" => {
                let input: GraphInput = parse_tool_args(name, args_val)?;
                let mode = match parse_mcp_format(input.format.as_deref()) {
                    Ok(m) => m,
                    Err(e) => return Ok(tool_error(&e)),
                };
                let hubs = input.hubs.unwrap_or(false);
                let islands = input.islands.unwrap_or(false);
                let mode_count = usize::from(input.path.is_some()) + usize::from(hubs) + usize::from(islands);
                if mode_count > 1 {
                    return Ok(tool_error(&Error::Usage {
                        message: "`path`, `hubs` und `islands` schließen einander aus".into(),
                        hint: Some("höchstens einen Graph-Modus angeben (Standard: hubs)".into()),
                    }));
                }
                if let Some(ref p) = input.path
                    && p.len() != 2
                {
                    return Ok(tool_error(&Error::Usage {
                        message: format!("`path` erwartet genau 2 Adressen [A, B] (erhalten: {})", p.len()),
                        hint: Some("z. B. {\"path\": [\"Notiz A\", \"Notiz B\"]}".into()),
                    }));
                }
                let args = GraphArgs {
                    path: input.path,
                    hubs,
                    islands,
                    project: input.project,
                    undirected: input.undirected.unwrap_or(false),
                    limit: input.limit.unwrap_or(GRAPH_LIMIT),
                    offset: input.offset.unwrap_or(0),
                    budget: input.budget.unwrap_or(GRAPH_BUDGET),
                };
                self.run_read_scoped(mode, |out, ctx| {
                    let (text, _) = fmt::graph(ctx, self.vault, &args)?;
                    out.extend_from_slice(text.as_bytes());
                    Ok(())
                })
            }
            "wb_related" => {
                let input: RelatedInput = parse_tool_args(name, args_val)?;
                let mode = match parse_mcp_format(input.format.as_deref()) {
                    Ok(m) => m,
                    Err(e) => return Ok(tool_error(&e)),
                };
                let args = RelatedArgs {
                    note: input.note,
                    limit: input.limit.unwrap_or(RELATED_LIMIT),
                    offset: input.offset.unwrap_or(0),
                    budget: input.budget.unwrap_or(RELATED_BUDGET),
                };
                self.run_read_scoped(mode, |out, ctx| {
                    let (text, _) = fmt::related(ctx, self.vault, &args)?;
                    out.extend_from_slice(text.as_bytes());
                    Ok(())
                })
            }
            "wb_recent" => {
                let input: RecentInput = parse_tool_args(name, args_val)?;
                let mode = match parse_mcp_format(input.format.as_deref()) {
                    Ok(m) => m,
                    Err(e) => return Ok(tool_error(&e)),
                };
                let journal_only = input.journal_only.unwrap_or(false);
                let notes_only = input.notes_only.unwrap_or(false);
                if journal_only && notes_only {
                    return Ok(tool_error(&Error::Usage {
                        message: "`journal_only` und `notes_only` schließen einander aus".into(),
                        hint: Some("nur einen der beiden Filter setzen".into()),
                    }));
                }
                let args = RecentArgs {
                    since: input.since,
                    until: input.until,
                    project: input.project,
                    journal_only,
                    notes_only,
                    query: input.query,
                    limit: input.limit.unwrap_or(RECENT_LIMIT),
                    offset: input.offset.unwrap_or(0),
                    budget: input.budget.unwrap_or(RECENT_BUDGET),
                };
                self.run_read_scoped(mode, |out, ctx| {
                    let (text, _) = fmt::recent(ctx, self.vault, &args)?;
                    out.extend_from_slice(text.as_bytes());
                    Ok(())
                })
            }
            "wb_list" => {
                let input: ListInput = parse_tool_args(name, args_val)?;
                let mode = match parse_mcp_format(input.format.as_deref()) {
                    Ok(m) => m,
                    Err(e) => return Ok(tool_error(&e)),
                };
                let args = ListArgs {
                    project: input.project,
                    note_type: input.note_type,
                    status: input.status,
                    tags: input.tags.unwrap_or_default(),
                    stale: input.stale.unwrap_or(false),
                    flagged: input.flagged.unwrap_or(false),
                    sort: input.sort.unwrap_or_else(|| "path".to_string()),
                    limit: input.limit.unwrap_or(LIST_LIMIT),
                    offset: input.offset.unwrap_or(0),
                    budget: input.budget.unwrap_or(LIST_BUDGET),
                };
                self.run_read_scoped(mode, |out, ctx| {
                    let (text, _) = fmt::list(ctx, self.vault, &args)?;
                    out.extend_from_slice(text.as_bytes());
                    Ok(())
                })
            }
            "wb_check" => {
                let input: CheckInput = parse_tool_args(name, args_val)?;
                let mode = match parse_mcp_format(input.format.as_deref()) {
                    Ok(m) => m,
                    Err(e) => return Ok(tool_error(&e)),
                };
                let base_limit = input.limit.unwrap_or(CHECK_LIMIT);
                let budget_cap = input.budget.map(|b| b.max(fmt::MIN_LIST_CMD));
                let mut args = CheckArgs {
                    prefix: input.prefix,
                    today: input.today,
                    no_age: input.no_age.unwrap_or(false),
                    stale_days: input.stale_days,
                    rules: input.rules.unwrap_or_default(),
                    severity: input.severity,
                    duplicates: input.duplicates.unwrap_or(false),
                    deep: input.deep.unwrap_or(false),
                    limit: base_limit,
                    offset: input.offset.unwrap_or(0),
                    strict: input.strict.unwrap_or(false),
                    all: input.all.unwrap_or(false),
                };
                self.run_read_scoped(mode, |out, ctx| {
                    let findings = fmt::check_findings(self.vault, &args)?;
                    let mut buf = Vec::new();
                    fmt::format_check(&mut buf, ctx, &args, &findings)?;
                    if let Some(cap) = budget_cap
                        && args.limit > 1
                    {
                        let s = String::from_utf8_lossy(&buf);
                        if text_token_cost(&s) > cap {
                            let mut lo = 1usize;
                            let mut hi = args.limit;
                            let mut best = None;
                            while lo <= hi {
                                let mid = lo + (hi - lo) / 2;
                                args.limit = mid;
                                let mut trial = Vec::new();
                                fmt::format_check(&mut trial, ctx, &args, &findings)?;
                                let ts = String::from_utf8_lossy(&trial);
                                if text_token_cost(&ts) <= cap {
                                    best = Some(trial);
                                    lo = mid + 1;
                                } else if mid == 1 {
                                    best = Some(trial);
                                    break;
                                } else {
                                    hi = mid - 1;
                                }
                            }
                            if let Some(b) = best {
                                buf = b;
                            }
                        }
                    }
                    out.extend_from_slice(&buf);
                    Ok(())
                })
            }
            "wb_handoff" => {
                let input: HandoffInput = parse_tool_args(name, args_val)?;
                let mode = match parse_mcp_format(input.format.as_deref()) {
                    Ok(m) => m,
                    Err(e) => return Ok(tool_error(&e)),
                };
                let args = HandoffArgs {
                    project: input.project,
                    cwd: input.cwd,
                    since: input.since,
                    budget: input.budget.unwrap_or(HANDOFF_BUDGET),
                };
                self.run_read_scoped(mode, |out, ctx| fmt::handoff(out, ctx, self.vault, &args).map(|_| ()))
            }
            _ => Err(RpcError::invalid_params(format!("Unknown tool: {name}"))),
        }
    }

    fn call_write_tool(&self, name: &str, args_val: Value) -> Result<Value, RpcError> {
        match name {
            "wb_new" => {
                let input: NewInput = parse_tool_args(name, args_val)?;
                let mode = match parse_mcp_format(input.format.as_deref()) {
                    Ok(m) => m,
                    Err(e) => return Ok(tool_error(&e)),
                };
                let args = NewArgs {
                    title: input.title,
                    project: input.project,
                    note_type: input.note_type.unwrap_or_else(|| "topic".to_string()),
                    status: input.status,
                    paths: input.paths.unwrap_or_default(),
                    url: input.url,
                    date: input.date,
                    summary: input.summary,
                    no_link: input.no_link.unwrap_or(false),
                    body: input.body,
                    stdin: false,
                    volatility: input.volatility,
                    expires_on: input.expires_on,
                    tags: input.tags.unwrap_or_default(),
                    aliases: input.aliases.unwrap_or_default(),
                    folder: input.folder,
                    create_topics_section: input.create_topics_section.unwrap_or(false),
                    strict_dedup: input.strict_dedup.unwrap_or(false),
                    allow_secret_suspect: input.allow_secret_suspect.unwrap_or(false),
                    no_git: input.no_git.unwrap_or(false),
                };
                Ok(self.run_write(mode, |out, ctx| write::new(out, ctx, self.vault, &args).map(|_| ())))
            }
            "wb_log" => {
                let input: LogInput = parse_tool_args(name, args_val)?;
                if input.text.trim().is_empty() {
                    return Ok(tool_error(&Error::Usage {
                        message: "leerer Journaleintrag".into(),
                        hint: Some("Text im Feld `text` angeben".into()),
                    }));
                }
                let mode = match parse_mcp_format(input.format.as_deref()) {
                    Ok(m) => m,
                    Err(e) => return Ok(tool_error(&e)),
                };
                let mut notes = input.notes.unwrap_or_default();
                if let Some(single) = input.note
                    && !notes.contains(&single)
                {
                    notes.insert(0, single);
                }
                let args = LogArgs {
                    text: vec![input.text],
                    notes,
                    date: input.date,
                    time: input.time,
                    agent: input.agent,
                    allow_secret_suspect: input.allow_secret_suspect.unwrap_or(false),
                    no_git: input.no_git.unwrap_or(false),
                };
                Ok(self.run_write(mode, |out, ctx| write::log(out, ctx, self.vault, &args).map(|_| ())))
            }
            "wb_flag" => {
                let input: FlagInput = parse_tool_args(name, args_val)?;
                let mode = match parse_mcp_format(input.format.as_deref()) {
                    Ok(m) => m,
                    Err(e) => return Ok(tool_error(&e)),
                };
                let args = FlagArgs {
                    note: input.note,
                    stale: input.stale.unwrap_or(false),
                    superseded: input.superseded.unwrap_or(false),
                    clear: input.clear.unwrap_or(false),
                    reason: input.reason,
                    replaced_by: input.replaced_by,
                    date: input.date,
                    allow_secret_suspect: input.allow_secret_suspect.unwrap_or(false),
                    no_git: input.no_git.unwrap_or(false),
                };
                Ok(self.run_write(mode, |out, ctx| write::flag(out, ctx, self.vault, &args).map(|_| ())))
            }
            "wb_patch" => {
                let input: PatchInput = parse_tool_args(name, args_val)?;
                if let Some(ref pair) = input.str_replace
                    && pair.len() != 2
                {
                    return Ok(tool_error(&Error::Usage {
                        message: format!("`str_replace` erwartet genau 2 Elemente [old, new] (erhalten: {})", pair.len()),
                        hint: Some("z. B. {\"str_replace\": [\"alt\", \"neu\"]}".into()),
                    }));
                }
                let mode = match parse_mcp_format(input.format.as_deref()) {
                    Ok(m) => m,
                    Err(e) => return Ok(tool_error(&e)),
                };
                let args = PatchArgs {
                    target: input.target,
                    replace: input.replace.unwrap_or(false),
                    append: input.append.unwrap_or(false),
                    prepend: input.prepend.unwrap_or(false),
                    str_replace: input.str_replace,
                    text: input.text,
                    stdin: false,
                    expect_hash: input.expect_hash,
                    touch: input.touch.unwrap_or(false),
                    date: input.date,
                    dry_run: input.dry_run.unwrap_or(false),
                    allow_secret_suspect: input.allow_secret_suspect.unwrap_or(false),
                    no_git: input.no_git.unwrap_or(false),
                };
                Ok(self.run_write(mode, |out, ctx| write::patch(out, ctx, self.vault, &args).map(|_| ())))
            }
            "wb_fm" => {
                let input: FmInput = parse_tool_args(name, args_val)?;
                let mode = match parse_mcp_format(input.format.as_deref()) {
                    Ok(m) => m,
                    Err(e) => return Ok(tool_error(&e)),
                };
                let set = match input.set {
                    None => Vec::new(),
                    Some(FmSetInput::List(items)) => items,
                    Some(FmSetInput::Map(map)) => map
                        .into_iter()
                        .map(|(k, v)| format!("{k}={}", json_value_to_fm_scalar(&v)))
                        .collect(),
                };
                let args = FmArgs {
                    note: input.note,
                    get: input.get,
                    set,
                    unset: input.unset.unwrap_or_default(),
                    touch: input.touch.unwrap_or(false),
                    date: input.date,
                    dry_run: input.dry_run.unwrap_or(false),
                    allow_secret_suspect: input.allow_secret_suspect.unwrap_or(false),
                    no_git: input.no_git.unwrap_or(false),
                };
                if args.is_write() {
                    Ok(self.run_write(mode, |out, ctx| write::fm(out, ctx, self.vault, &args).map(|_| ())))
                } else {
                    self.run_read_scoped(mode, |out, ctx| write::fm(out, ctx, self.vault, &args).map(|_| ()))
                }
            }
            "wb_mv" => {
                let input: MvInput = parse_tool_args(name, args_val)?;
                let mode = match parse_mcp_format(input.format.as_deref()) {
                    Ok(m) => m,
                    Err(e) => return Ok(tool_error(&e)),
                };
                let args = MvArgs {
                    from: input.from,
                    to: input.to,
                    dry_run: input.dry_run.unwrap_or(false),
                    no_git: input.no_git.unwrap_or(false),
                };
                Ok(self.run_write(mode, |out, ctx| write::mv(out, ctx, self.vault, &args).map(|_| ())))
            }
            _ => Err(RpcError::invalid_params(format!("Unknown tool: {name}"))),
        }
    }

    /// Synchronisiert vorab (sofern erlaubt), öffnet genau eine `ReadView` für diesen
    /// Einzelaufruf und verwirft sie zwingend vor der Rückkehr.
    fn run_read_scoped(
        &self,
        mode: Mode,
        f: impl FnOnce(&mut Vec<u8>, &Ctx) -> Result<(), Error>,
    ) -> Result<Value, RpcError> {
        if let Err(e) = self.sync_if_enabled() {
            return Ok(tool_error(&e));
        }
        let ctx = self.ctx(mode);
        let mut out = Vec::new();
        let res = {
            let _view = match self.vault.read_view() {
                Ok(v) => v,
                Err(e) => return Ok(tool_error(&e)),
            };
            f(&mut out, &ctx)
        };
        Ok(match res {
            Ok(()) => tool_ok(bytes_to_utf8(out)),
            Err(e) => tool_error(&e),
        })
    }

    fn run_write(&self, mode: Mode, f: impl FnOnce(&mut Vec<u8>, &Ctx) -> Result<(), Error>) -> Value {
        let ctx = self.ctx(mode);
        let mut out = Vec::new();
        match f(&mut out, &ctx) {
            Ok(()) => tool_ok(bytes_to_utf8(out)),
            Err(e) => tool_error(&e),
        }
    }

    fn handle_resources_list(&self, params: Option<&Value>) -> Result<Value, RpcError> {
        if let Some(p) = params
            && !p.is_object()
            && !p.is_null()
        {
            return Err(RpcError::invalid_params("resources/list params must be an object"));
        }
        self.sync_if_enabled().map_err(|e| RpcError::internal(format_error(&e)))?;
        let projects = {
            let _view = self.vault.read_view().map_err(|e| RpcError::internal(format_error(&e)))?;
            self.vault.projects().map_err(|e| RpcError::internal(format_error(&e)))?
        };
        let mut resources = Vec::new();
        for p in projects {
            if p.status.as_deref().and_then(NoteStatus::parse) != Some(NoteStatus::Active) {
                continue;
            }
            let Some(ov) = p.overview else { continue };
            resources.push(json!({
                "uri": format!("wb://{}", ov.as_str()),
                "name": format!("{} — 00 Overview", p.name),
                "description": format!("Aktive Projektübersicht für {} ({} Notizen, ~{}t)", p.name, p.notes, p.tokens),
                "mimeType": "text/markdown",
            }));
        }
        Ok(json!({ "resources": resources }))
    }

    fn handle_resource_templates_list(&self, params: Option<&Value>) -> Result<Value, RpcError> {
        if let Some(p) = params
            && !p.is_object()
            && !p.is_null()
        {
            return Err(RpcError::invalid_params("resources/templates/list params must be an object"));
        }
        Ok(json!({
            "resourceTemplates": [
                {
                    "uriTemplate": "wb://{path}",
                    "name": "Vault-Notiz",
                    "description": "Beliebige Markdown-Notiz im Vault (optional mit #Abschnitt-Anker)",
                    "mimeType": "text/markdown",
                }
            ]
        }))
    }

    fn handle_resources_read(&self, params: Option<&Value>) -> Result<Value, RpcError> {
        let Some(map) = params.and_then(Value::as_object) else {
            return Err(RpcError::invalid_params("resources/read requires a params object"));
        };
        let Some(uri) = map.get("uri").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return Err(RpcError::invalid_params("resources/read requires a non-empty string `uri`"));
        };
        let Some(rest) = uri.strip_prefix("wb://") else {
            return Err(RpcError::invalid_params(format!("unsupported URI scheme (expected wb://): {uri}")));
        };
        let before_first_hash = rest.split('#').next().unwrap_or("");
        check_rel_path_safe(self.vault.root(), before_first_hash)?;

        self.sync_if_enabled().map_err(|e| RpcError::internal(format_error(&e)))?;

        let text = {
            let _view = self.vault.read_view().map_err(|e| RpcError::internal(format_error(&e)))?;
            let (note_path, section_opt) = self.resolve_resource_path(uri, rest)?;
            let fs_path = self.vault.file_path(&note_path);
            if !fsutil::is_within(&fs_path, self.vault.root()) {
                return Err(RpcError::invalid_params(format!("resource path escapes vault root: {uri}")));
            }
            let note = self.vault.note(&note_path).map_err(|e| match e {
                Error::NotFound { .. } => RpcError::resource_not_found(uri, Some(e.to_string())),
                other => RpcError::internal(format_error(&other)),
            })?;
            match section_opt {
                None => note.text,
                Some(sec_spec) => {
                    let sec = self.vault.find_section(&note, &sec_spec).map_err(|e| match e {
                        Error::NotFound { .. } => RpcError::resource_not_found(uri, Some(e.to_string())),
                        Error::Ambiguous { .. } | Error::Usage { .. } => RpcError::invalid_params(format_error(&e)),
                        other => RpcError::internal(format_error(&other)),
                    })?;
                    note.lines(sec.line_start, sec.line_end)
                }
            }
        };

        Ok(json!({
            "contents": [
                {
                    "uri": uri,
                    "mimeType": "text/markdown",
                    "text": text,
                }
            ]
        }))
    }

    fn resolve_resource_path(&self, uri: &str, rest: &str) -> Result<(NotePath, Option<String>), RpcError> {
        // Kandidaten vom längsten Pfadteil zuerst (schützt Dateinamen mit `#` wie `C# Grundlagen.md#Tipps`).
        let mut candidates: Vec<(&str, Option<&str>)> = Vec::new();
        candidates.push((rest, None));
        let hash_positions: Vec<usize> = rest.match_indices('#').map(|(i, _)| i).collect();
        for &pos in hash_positions.iter().rev() {
            let head = &rest[..pos];
            let tail = &rest[pos + 1..];
            if !head.is_empty() {
                candidates.push((head, (!tail.is_empty()).then_some(tail)));
            }
        }

        // Sicherheitsprüfung für jeden Pfadkandidaten vor jedem Indexzugriff.
        for &(head, _) in &candidates {
            check_rel_path_safe(self.vault.root(), head)?;
        }

        let all_notes = self
            .vault
            .notes(&NoteFilter { include_journal: true, ..Default::default() })
            .map_err(|e| RpcError::internal(format_error(&e)))?;

        for (head, sec) in candidates {
            let key = wb_core::path_key(head);
            if !key.is_empty()
                && let Some(meta) = all_notes.iter().find(|m| m.path.key() == key)
            {
                return Ok((meta.path.clone(), sec.map(str::to_string)));
            }
            if head.contains("%20") {
                let decoded = head.replace("%20", " ");
                check_rel_path_safe(self.vault.root(), &decoded)?;
                let dec_key = wb_core::path_key(&decoded);
                if !dec_key.is_empty()
                    && let Some(meta) = all_notes.iter().find(|m| m.path.key() == dec_key)
                {
                    return Ok((meta.path.clone(), sec.map(|s| s.replace("%20", " "))));
                }
            }
        }
        Err(RpcError::resource_not_found(uri, None))
    }
}

/// Verhindert Path-Traversal, absolute Pfade, UNC-Pfade, kodierte Traversals und
/// Symlink-Ausbrüche über `wb_core::fsutil::is_within`.
fn check_rel_path_safe(vault_root: &Path, raw_rel: &str) -> Result<(), RpcError> {
    let trimmed = raw_rel.trim();
    if trimmed.is_empty() {
        return Err(RpcError::invalid_params("empty resource path"));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(RpcError::invalid_params("control characters in resource path are not allowed"));
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c") || lower.contains("%00") {
        return Err(RpcError::invalid_params("percent-encoded path traversal is not allowed"));
    }
    let norm = trimmed.replace('\\', "/");
    if norm.starts_with('/') || (norm.len() >= 2 && norm.as_bytes()[1] == b':') {
        return Err(RpcError::invalid_params("resource path must be relative to vault root"));
    }
    for seg in norm.split('/') {
        if seg == ".." {
            return Err(RpcError::invalid_params("path traversal (`..`) is not allowed"));
        }
    }
    let candidate = vault_root.join(Path::new(&norm));
    if !fsutil::is_within(&candidate, vault_root) {
        return Err(RpcError::invalid_params("resource path escapes vault root"));
    }
    Ok(())
}

fn bytes_to_utf8(out: Vec<u8>) -> String {
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn json_value_to_fm_scalar(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(json_value_to_fm_scalar).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn parse_tool_args<T: for<'de> Deserialize<'de>>(tool_name: &str, val: Value) -> Result<T, RpcError> {
    serde_json::from_value(val).map_err(|e| RpcError::invalid_params(format!("invalid arguments for {tool_name}: {e}")))
}

// ---------------- Tool-Eingabestrukturen ----------------

#[derive(Deserialize)]
struct ContextInput {
    project: Option<String>,
    cwd: Option<String>,
    budget: Option<u32>,
    journal: Option<usize>,
    topics_offset: Option<usize>,
    topics_limit: Option<usize>,
    topics_only: Option<bool>,
    format: Option<String>,
}

#[derive(Deserialize)]
struct SearchInput {
    query: Option<String>,
    terms: Option<Vec<String>>,
    project: Option<String>,
    #[serde(rename = "type", alias = "note_type")]
    note_type: Option<String>,
    status: Option<String>,
    all: Option<bool>,
    kind: Option<String>,
    prefix: Option<String>,
    tags: Option<Vec<String>>,
    since: Option<String>,
    until: Option<String>,
    sort: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
    per_note: Option<usize>,
    budget: Option<u32>,
    format: Option<String>,
}

#[derive(Deserialize)]
struct ReadInput {
    addresses: Option<Vec<String>>,
    address: Option<String>,
    part: Option<String>,
    lines: Option<String>,
    tail: Option<usize>,
    outline: Option<bool>,
    links: Option<bool>,
    budget: Option<u32>,
    format: Option<String>,
}

#[derive(Deserialize)]
struct LinksInput {
    note: String,
    #[serde(rename = "in", alias = "incoming")]
    incoming: Option<bool>,
    #[serde(rename = "out", alias = "outgoing")]
    outgoing: Option<bool>,
    depth: Option<u8>,
    dead: Option<bool>,
    unlinked: Option<bool>,
    offset: Option<usize>,
    budget: Option<u32>,
    format: Option<String>,
}

#[derive(Deserialize)]
struct GraphInput {
    path: Option<Vec<String>>,
    hubs: Option<bool>,
    islands: Option<bool>,
    project: Option<String>,
    undirected: Option<bool>,
    limit: Option<usize>,
    offset: Option<usize>,
    budget: Option<u32>,
    format: Option<String>,
}

#[derive(Deserialize)]
struct RelatedInput {
    note: String,
    limit: Option<usize>,
    offset: Option<usize>,
    budget: Option<u32>,
    format: Option<String>,
}

#[derive(Deserialize)]
struct RecentInput {
    since: Option<String>,
    until: Option<String>,
    project: Option<String>,
    journal_only: Option<bool>,
    notes_only: Option<bool>,
    #[serde(alias = "q")]
    query: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    budget: Option<u32>,
    format: Option<String>,
}

#[derive(Deserialize)]
struct ListInput {
    project: Option<String>,
    #[serde(rename = "type", alias = "note_type")]
    note_type: Option<String>,
    status: Option<String>,
    tags: Option<Vec<String>>,
    stale: Option<bool>,
    flagged: Option<bool>,
    sort: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    budget: Option<u32>,
    format: Option<String>,
}

#[derive(Deserialize)]
struct CheckInput {
    prefix: Option<String>,
    today: Option<String>,
    no_age: Option<bool>,
    stale_days: Option<u32>,
    rules: Option<Vec<String>>,
    severity: Option<String>,
    duplicates: Option<bool>,
    deep: Option<bool>,
    limit: Option<usize>,
    offset: Option<usize>,
    strict: Option<bool>,
    all: Option<bool>,
    budget: Option<u32>,
    format: Option<String>,
}

#[derive(Deserialize)]
struct HandoffInput {
    project: Option<String>,
    cwd: Option<String>,
    since: Option<String>,
    budget: Option<u32>,
    format: Option<String>,
}

#[derive(Deserialize)]
struct NewInput {
    title: Option<String>,
    project: Option<String>,
    #[serde(rename = "type", alias = "note_type")]
    note_type: Option<String>,
    status: Option<String>,
    paths: Option<Vec<String>>,
    url: Option<String>,
    date: Option<String>,
    summary: Option<String>,
    no_link: Option<bool>,
    body: Option<String>,
    volatility: Option<String>,
    expires_on: Option<String>,
    tags: Option<Vec<String>>,
    aliases: Option<Vec<String>>,
    folder: Option<String>,
    create_topics_section: Option<bool>,
    strict_dedup: Option<bool>,
    allow_secret_suspect: Option<bool>,
    no_git: Option<bool>,
    format: Option<String>,
}

#[derive(Deserialize)]
struct LogInput {
    text: String,
    notes: Option<Vec<String>>,
    note: Option<String>,
    date: Option<String>,
    time: Option<String>,
    agent: Option<String>,
    allow_secret_suspect: Option<bool>,
    no_git: Option<bool>,
    format: Option<String>,
}

#[derive(Deserialize)]
struct FlagInput {
    note: String,
    stale: Option<bool>,
    superseded: Option<bool>,
    clear: Option<bool>,
    reason: Option<String>,
    replaced_by: Option<String>,
    date: Option<String>,
    allow_secret_suspect: Option<bool>,
    no_git: Option<bool>,
    format: Option<String>,
}

#[derive(Deserialize)]
struct PatchInput {
    target: String,
    replace: Option<bool>,
    append: Option<bool>,
    prepend: Option<bool>,
    str_replace: Option<Vec<String>>,
    text: Option<String>,
    expect_hash: Option<String>,
    touch: Option<bool>,
    date: Option<String>,
    dry_run: Option<bool>,
    allow_secret_suspect: Option<bool>,
    no_git: Option<bool>,
    format: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum FmSetInput {
    List(Vec<String>),
    Map(Map<String, Value>),
}

#[derive(Deserialize)]
struct FmInput {
    note: String,
    get: Option<String>,
    set: Option<FmSetInput>,
    unset: Option<Vec<String>>,
    touch: Option<bool>,
    date: Option<String>,
    dry_run: Option<bool>,
    allow_secret_suspect: Option<bool>,
    no_git: Option<bool>,
    format: Option<String>,
}

#[derive(Deserialize)]
struct MvInput {
    from: String,
    to: String,
    dry_run: Option<bool>,
    no_git: Option<bool>,
    format: Option<String>,
}

// ---------------- Tool-Katalog & Schemata ----------------
// Statisches JSON statt verschachtelter `json!`-Makros hält die Codegröße von `wb.exe` kompakt.

const READ_TOOLS_JSON: &str = r#"[
  {
    "name": "wb_context",
    "description": "Load project entry context (state, open items, topics, findings, recent journal) or list all projects when neither project nor cwd matches.",
    "inputSchema": {
      "type": "object",
      "properties": {
        "project": { "type": "string", "description": "Project name or unambiguous prefix" },
        "cwd": { "type": "string", "description": "Working directory path mapped to a project" },
        "budget": { "type": "integer", "minimum": 200, "description": "Hard token budget (default: 1500)" },
        "journal": { "type": "integer", "minimum": 0, "maximum": 50, "description": "Max journal entries (default: 5)" },
        "topics_offset": { "type": "integer", "minimum": 0, "description": "Skip N topics for pagination" },
        "topics_limit": { "type": "integer", "minimum": 1, "description": "Max topics per page" },
        "topics_only": { "type": "boolean", "description": "Return only the project's topic list" },
        "format": { "type": "string", "enum": ["agent", "json", "json-utf8", "jsonl", "paths"], "description": "Output format (default: agent)" }
      }
    },
    "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
  },
  {
    "name": "wb_search",
    "description": "Passage-level full-text and metadata search across vault sections with token budgeting.",
    "inputSchema": {
      "type": "object",
      "properties": {
        "query": { "type": "string", "description": "Search query (German/English folding; optional when filters are active)" },
        "project": { "type": "string", "description": "Filter by project name or prefix" },
        "type": { "type": "string", "enum": ["overview", "topic", "source", "other"], "description": "Filter by note type" },
        "status": { "type": "string", "enum": ["active", "paused", "done", "superseded"], "description": "Filter by note status" },
        "all": { "type": "boolean", "description": "Include superseded notes (default: false)" },
        "kind": { "type": "string", "enum": ["state", "open", "decisions", "lessons", "evidence", "sources", "paths", "topics"], "description": "Filter by section kind" },
        "prefix": { "type": "string", "description": "Filter by vault-relative path prefix (e.g. Projects/ or Sources/Web/)" },
        "tags": { "type": "array", "items": { "type": "string" }, "description": "Require all given tags" },
        "since": { "type": "string", "description": "Minimum date YYYY-MM-DD (inclusive)" },
        "until": { "type": "string", "description": "Maximum date YYYY-MM-DD (inclusive)" },
        "sort": { "type": "string", "enum": ["score", "updated", "checked"], "description": "Sort order (default: score)" },
        "offset": { "type": "integer", "minimum": 0, "description": "Pagination offset" },
        "limit": { "type": "integer", "minimum": 1, "description": "Max hits (default: 8)" },
        "per_note": { "type": "integer", "minimum": 1, "description": "Max sections per note (default: 2)" },
        "budget": { "type": "integer", "minimum": 80, "description": "Hard token budget (default: 700)" },
        "format": { "type": "string", "enum": ["agent", "json", "json-utf8", "jsonl", "paths"], "description": "Output format (default: agent)" }
      }
    },
    "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
  },
  {
    "name": "wb_read",
    "description": "Read one or more notes/sections (`Note[#Section]`, comma shorthand like `Note#1,2` or `Note#Stand,Belege`) under a shared hard token budget.",
    "inputSchema": {
      "type": "object",
      "required": ["addresses"],
      "properties": {
        "addresses": { "type": "array", "minItems": 1, "items": { "type": "string" }, "description": "One or more note or section addresses (e.g. [\"Projects/Demo/Messung#Stand,Belege\"])" },
        "part": { "type": "string", "enum": ["state", "open", "decisions", "lessons", "evidence", "sources", "paths", "topics"], "description": "Read all sections of this kind" },
        "lines": { "type": "string", "description": "Line range specification (e.g. 1-20 or 5:10-20)" },
        "tail": { "type": "integer", "minimum": 1, "description": "Read last N lines" },
        "outline": { "type": "boolean", "description": "Return only the section outline" },
        "links": { "type": "boolean", "description": "Append incoming and outgoing links" },
        "budget": { "type": "integer", "minimum": 60, "description": "Shared hard token budget (default: 2000)" },
        "format": { "type": "string", "enum": ["agent", "json", "json-utf8", "jsonl", "paths"], "description": "Output format (default: agent)" }
      }
    },
    "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
  },
  {
    "name": "wb_links",
    "description": "Inspect incoming, outgoing, multi-hop (1-3), dead links, or unlinked text mentions for a note.",
    "inputSchema": {
      "type": "object",
      "required": ["note"],
      "properties": {
        "note": { "type": "string", "description": "Target note (path, stem, or title)" },
        "in": { "type": "boolean", "description": "Only incoming links (backlinks)" },
        "out": { "type": "boolean", "description": "Only outgoing links" },
        "depth": { "type": "integer", "minimum": 1, "maximum": 3, "description": "Hop depth (1-3, default: 1)" },
        "dead": { "type": "boolean", "description": "Show dead, ambiguous, or missing-anchor outgoing links" },
        "unlinked": { "type": "boolean", "description": "Show unlinked text mentions of this note across the vault" },
        "offset": { "type": "integer", "minimum": 0, "description": "Pagination offset" },
        "budget": { "type": "integer", "minimum": 80, "description": "Hard token budget (default: 900)" },
        "format": { "type": "string", "enum": ["agent", "json", "json-utf8", "jsonl", "paths"], "description": "Output format (default: agent)" }
      }
    },
    "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
  },
  {
    "name": "wb_graph",
    "description": "Analyze the vault knowledge graph: shortest path between two notes, PageRank hubs/bridges, or unreachable islands.",
    "inputSchema": {
      "type": "object",
      "properties": {
        "path": { "type": "array", "minItems": 2, "maxItems": 2, "items": { "type": "string" }, "description": "Shortest path [from, to] between two notes" },
        "hubs": { "type": "boolean", "description": "Rank central hubs and cross-project bridges (PageRank, default mode)" },
        "islands": { "type": "boolean", "description": "List components unreachable from any 00 Overview.md" },
        "project": { "type": "string", "description": "Filter by project name or prefix" },
        "undirected": { "type": "boolean", "description": "Traverse links in both directions for `path`" },
        "limit": { "type": "integer", "minimum": 1, "description": "Max entries per page (default: 20)" },
        "offset": { "type": "integer", "minimum": 0, "description": "Pagination offset" },
        "budget": { "type": "integer", "minimum": 80, "description": "Hard token budget (default: 900)" },
        "format": { "type": "string", "enum": ["agent", "json", "json-utf8", "jsonl", "paths"], "description": "Output format (default: agent)" }
      }
    },
    "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
  },
  {
    "name": "wb_related",
    "description": "Find topically and structurally related notes (TF-IDF cosine + co-citation/coupling + 2-hop proximity).",
    "inputSchema": {
      "type": "object",
      "required": ["note"],
      "properties": {
        "note": { "type": "string", "description": "Source note (path, stem, or title)" },
        "limit": { "type": "integer", "minimum": 1, "description": "Max hits per page (default: 8)" },
        "offset": { "type": "integer", "minimum": 0, "description": "Pagination offset" },
        "budget": { "type": "integer", "minimum": 80, "description": "Hard token budget (default: 800)" },
        "format": { "type": "string", "enum": ["agent", "json", "json-utf8", "jsonl", "paths"], "description": "Output format (default: agent)" }
      }
    },
    "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
  },
  {
    "name": "wb_recent",
    "description": "Chronological timeline of journal entries and recently checked/updated notes (newest first).",
    "inputSchema": {
      "type": "object",
      "properties": {
        "since": { "type": "string", "description": "Start date or relative span (e.g. 24h, 7d, 2w, YYYY-MM-DD)" },
        "until": { "type": "string", "description": "End date (e.g. today, YYYY-MM-DD)" },
        "project": { "type": "string", "description": "Filter by project name or prefix" },
        "journal_only": { "type": "boolean", "description": "Show only journal entries" },
        "notes_only": { "type": "boolean", "description": "Show only notes" },
        "query": { "type": "string", "description": "Case/umlaut-folded text filter (AND across words)" },
        "limit": { "type": "integer", "minimum": 1, "description": "Max entries per page (default: 20)" },
        "offset": { "type": "integer", "minimum": 0, "description": "Pagination offset" },
        "budget": { "type": "integer", "minimum": 80, "description": "Hard token budget (default: 1000)" },
        "format": { "type": "string", "enum": ["agent", "json", "json-utf8", "jsonl", "paths"], "description": "Output format (default: agent)" }
      }
    },
    "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
  },
  {
    "name": "wb_list",
    "description": "List notes filtered by project, type, status, tags, staleness, or flagged state.",
    "inputSchema": {
      "type": "object",
      "properties": {
        "project": { "type": "string", "description": "Filter by project name or prefix" },
        "type": { "type": "string", "enum": ["overview", "topic", "source", "journal", "other"], "description": "Filter by note type" },
        "status": { "type": "string", "enum": ["active", "paused", "done", "superseded"], "description": "Filter by status" },
        "tags": { "type": "array", "items": { "type": "string" }, "description": "Require all given tags" },
        "stale": { "type": "boolean", "description": "Only stale or expired notes" },
        "flagged": { "type": "boolean", "description": "Only notes with `flagged_stale`" },
        "sort": { "type": "string", "enum": ["path", "updated", "checked", "tokens"], "description": "Sort order (default: path)" },
        "limit": { "type": "integer", "minimum": 1, "description": "Max notes per page (default: 50)" },
        "offset": { "type": "integer", "minimum": 0, "description": "Pagination offset" },
        "budget": { "type": "integer", "minimum": 80, "description": "Hard token budget (default: 1200)" },
        "format": { "type": "string", "enum": ["agent", "json", "json-utf8", "jsonl", "paths"], "description": "Output format (default: agent)" }
      }
    },
    "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
  },
  {
    "name": "wb_check",
    "description": "Run vault integrity checks (frontmatter, links, size, orphans, staleness, optional duplicates and deep rules).",
    "inputSchema": {
      "type": "object",
      "properties": {
        "prefix": { "type": "string", "description": "Check only notes under this vault path prefix" },
        "today": { "type": "string", "description": "Reference date YYYY-MM-DD for staleness checks" },
        "no_age": { "type": "boolean", "description": "Skip age-based staleness rules" },
        "stale_days": { "type": "integer", "minimum": 1, "description": "Days until `checked_on` is considered stale (default: 60)" },
        "rules": { "type": "array", "items": { "type": "string" }, "description": "Filter to specific rule codes" },
        "severity": { "type": "string", "enum": ["error", "warn", "info"], "description": "Minimum severity" },
        "duplicates": { "type": "boolean", "description": "Enable near-duplicate detection within projects" },
        "deep": { "type": "boolean", "description": "Enable deep rules (section-empty, line-long, journal-link-dead, overview-policy)" },
        "limit": { "type": "integer", "minimum": 1, "description": "Max findings per page (default: 50)" },
        "offset": { "type": "integer", "minimum": 0, "description": "Pagination offset" },
        "strict": { "type": "boolean", "description": "Strict mode flag" },
        "all": { "type": "boolean", "description": "List info findings individually" },
        "budget": { "type": "integer", "minimum": 80, "description": "Optional token budget cap" },
        "format": { "type": "string", "enum": ["agent", "json", "json-utf8", "jsonl", "paths"], "description": "Output format (default: agent)" }
      }
    },
    "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
  },
  {
    "name": "wb_handoff",
    "description": "Assemble a session handoff bundle: state & open citations, active findings, dirty git notes, and recent journal entries.",
    "inputSchema": {
      "type": "object",
      "properties": {
        "project": { "type": "string", "description": "Project name or unambiguous prefix" },
        "cwd": { "type": "string", "description": "Working directory path mapped to a project" },
        "since": { "type": "string", "description": "Journal window: 24h | 7d | 2w | YYYY-MM-DD (default: 7d)" },
        "budget": { "type": "integer", "minimum": 200, "description": "Hard token budget (default: 1500)" },
        "format": { "type": "string", "enum": ["agent", "json", "json-utf8", "jsonl", "paths"], "description": "Output format (default: agent)" }
      }
    },
    "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
  }
]"#;

const WRITE_TOOLS_JSON: &str = r#"[
  {
    "name": "wb_new",
    "description": "Create a new note with valid frontmatter (never overwrites existing files, guarded by secret scanning and `.wb-lock`).",
    "inputSchema": {
      "type": "object",
      "properties": {
        "title": { "type": "string", "description": "Note title (H1 and filename; optional for type=overview)" },
        "project": { "type": "string", "description": "Project name (required for topic and overview)" },
        "type": { "type": "string", "enum": ["topic", "overview", "source"], "description": "Note type (default: topic)" },
        "status": { "type": "string", "enum": ["active", "paused", "done", "superseded"], "description": "Frontmatter status" },
        "paths": { "type": "array", "items": { "type": "string" }, "description": "Project filesystem roots (overview)" },
        "url": { "type": "string", "description": "Source URL (source)" },
        "date": { "type": "string", "description": "checked_on date YYYY-MM-DD (default: today)" },
        "summary": { "type": "string", "description": "Short summary for the link in 00 Overview.md" },
        "no_link": { "type": "boolean", "description": "Do not auto-link topic note in 00 Overview.md" },
        "body": { "type": "string", "description": "Initial Markdown body content" },
        "volatility": { "type": "string", "enum": ["low", "normal", "high"], "description": "Frontmatter volatility" },
        "expires_on": { "type": "string", "description": "Expiration date YYYY-MM-DD" },
        "tags": { "type": "array", "items": { "type": "string" }, "description": "Frontmatter tags" },
        "aliases": { "type": "array", "items": { "type": "string" }, "description": "Frontmatter aliases" },
        "folder": { "type": "string", "description": "Relative subfolder under Projects/<P>/ or Sources/Web/" },
        "create_topics_section": { "type": "boolean", "description": "Append `## Themen` to 00 Overview.md if missing" },
        "strict_dedup": { "type": "boolean", "description": "Abort if a near-duplicate exists in the project" },
        "allow_secret_suspect": { "type": "boolean", "description": "Explicitly bypass pre-write secret scanning" },
        "no_git": { "type": "boolean", "description": "Skip automatic selective git commit" },
        "format": { "type": "string", "enum": ["agent", "json", "json-utf8", "jsonl", "paths"], "description": "Output format (default: agent)" }
      }
    },
    "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false }
  },
  {
    "name": "wb_log",
    "description": "Append a journal entry line to Journal/YYYY-MM.md under `.wb-lock` with secret scanning.",
    "inputSchema": {
      "type": "object",
      "required": ["text"],
      "properties": {
        "text": { "type": "string", "description": "Single-line journal entry text" },
        "notes": { "type": "array", "items": { "type": "string" }, "description": "Affected notes (exact full path or full name)" },
        "date": { "type": "string", "description": "Entry date YYYY-MM-DD (default: today)" },
        "time": { "type": "string", "description": "Entry time HH:MM or \"now\"" },
        "agent": { "type": "string", "description": "Optional agent tag `[name]`" },
        "allow_secret_suspect": { "type": "boolean", "description": "Explicitly bypass pre-write secret scanning" },
        "no_git": { "type": "boolean", "description": "Skip automatic selective git commit" },
        "format": { "type": "string", "enum": ["agent", "json", "json-utf8", "jsonl", "paths"], "description": "Output format (default: agent)" }
      }
    },
    "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false }
  },
  {
    "name": "wb_flag",
    "description": "Mark a note as stale (`flagged_stale`), superseded (`status: superseded`), or clear its stale flag without rewriting note content.",
    "inputSchema": {
      "type": "object",
      "required": ["note"],
      "properties": {
        "note": { "type": "string", "description": "Target note (exact full path or full name)" },
        "stale": { "type": "boolean", "description": "Mark as `flagged_stale`" },
        "superseded": { "type": "boolean", "description": "Mark as `status: superseded`" },
        "clear": { "type": "boolean", "description": "Remove `flagged_stale` mark" },
        "reason": { "type": "string", "description": "Short reason for flagging" },
        "replaced_by": { "type": "string", "description": "Replacement note when marking superseded" },
        "date": { "type": "string", "description": "Date YYYY-MM-DD (default: today)" },
        "allow_secret_suspect": { "type": "boolean", "description": "Explicitly bypass pre-write secret scanning" },
        "no_git": { "type": "boolean", "description": "Skip automatic selective git commit" },
        "format": { "type": "string", "enum": ["agent", "json", "json-utf8", "jsonl", "paths"], "description": "Output format (default: agent)" }
      }
    },
    "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
  },
  {
    "name": "wb_patch",
    "description": "Atomically patch a note or section (`replace`, `append`, `prepend`, or `str_replace`) with optimistic hashing (`expect_hash`), dry-run diff, and secret scanning.",
    "inputSchema": {
      "type": "object",
      "required": ["target"],
      "properties": {
        "target": { "type": "string", "description": "Exact target note or `Note#Section`" },
        "replace": { "type": "boolean", "description": "Replace entire section/note body" },
        "append": { "type": "boolean", "description": "Append text to section/note" },
        "prepend": { "type": "boolean", "description": "Prepend text to section/note" },
        "str_replace": { "type": "array", "minItems": 2, "maxItems": 2, "items": { "type": "string" }, "description": "Replace unique occurrence [old, new]" },
        "text": { "type": "string", "description": "Content for replace/append/prepend" },
        "expect_hash": { "type": "string", "description": "Expected BLAKE3 hex hash (full or prefix >= 8 chars)" },
        "touch": { "type": "boolean", "description": "Update `checked_on` to today (or `date`)" },
        "date": { "type": "string", "description": "Date YYYY-MM-DD for `touch`" },
        "dry_run": { "type": "boolean", "description": "Preview unified diff without writing" },
        "allow_secret_suspect": { "type": "boolean", "description": "Explicitly bypass pre-write secret scanning" },
        "no_git": { "type": "boolean", "description": "Skip automatic selective git commit" },
        "format": { "type": "string", "enum": ["agent", "json", "json-utf8", "jsonl", "paths"], "description": "Output format (default: agent)" }
      }
    },
    "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": false }
  },
  {
    "name": "wb_fm",
    "description": "Losslessly read (`get`) or modify (`set`, `unset`, `touch`) frontmatter keys with secret scanning and dry-run diff.",
    "inputSchema": {
      "type": "object",
      "required": ["note"],
      "properties": {
        "note": { "type": "string", "description": "Target note (exact full path or full name)" },
        "get": { "type": "string", "description": "Single frontmatter key to read" },
        "set": { "type": "array", "items": { "type": "string" }, "description": "List of `key=value` assignments (use `[a, b]` for lists)" },
        "unset": { "type": "array", "items": { "type": "string" }, "description": "Frontmatter keys to remove" },
        "touch": { "type": "boolean", "description": "Update `checked_on` to today (or `date`)" },
        "date": { "type": "string", "description": "Date YYYY-MM-DD for `touch`" },
        "dry_run": { "type": "boolean", "description": "Preview unified diff without writing" },
        "allow_secret_suspect": { "type": "boolean", "description": "Explicitly bypass pre-write secret scanning" },
        "no_git": { "type": "boolean", "description": "Skip automatic selective git commit" },
        "format": { "type": "string", "enum": ["agent", "json", "json-utf8", "jsonl", "paths"], "description": "Output format (default: agent)" }
      }
    },
    "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false }
  },
  {
    "name": "wb_mv",
    "description": "Atomically rename/move a note and rewrite all incoming Wikilinks and relative Markdown links across the vault.",
    "inputSchema": {
      "type": "object",
      "required": ["from", "to"],
      "properties": {
        "from": { "type": "string", "description": "Source note (exact full path or full name)" },
        "to": { "type": "string", "description": "New name (same folder), `Folder/`, or vault-relative path" },
        "dry_run": { "type": "boolean", "description": "Preview unified diffs without modifying disk or git" },
        "no_git": { "type": "boolean", "description": "Skip automatic selective git commit" },
        "format": { "type": "string", "enum": ["agent", "json", "json-utf8", "jsonl", "paths"], "description": "Output format (default: agent)" }
      }
    },
    "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": false }
  }
]"#;

fn tool_definitions(read_only: bool) -> Vec<Value> {
    let mut tools: Vec<Value> = serde_json::from_str(READ_TOOLS_JSON).expect("valid static read tool schemas");
    if !read_only {
        let write_tools: Vec<Value> = serde_json::from_str(WRITE_TOOLS_JSON).expect("valid static write tool schemas");
        tools.extend(write_tools);
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn mini_vault() -> (tempfile::TempDir, Vault) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("vault");
        let idx = tmp.path().join("index");
        std::fs::create_dir_all(root.join("Projects/Demo")).unwrap();
        std::fs::write(
            root.join("Projects/Demo/00 Overview.md"),
            "---\ntype: overview\nstatus: active\n---\n# Demo\n\n## Stand\n\nAlles läuft.\n",
        )
        .unwrap();
        let v = Vault::open(wb_core::OpenOptions::new(&root).index_dir(&idx).create_index(true)).unwrap();
        (tmp, v)
    }

    #[test]
    fn handles_crlf_notifications_and_version_negotiation() {
        let (_t, v) = mini_vault();
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\"}}\r\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\r\n",
            "\r\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\r\n",
        );
        let mut out = Vec::new();
        let code = serve_io(&v, false, &[], Cursor::new(input.as_bytes()), &mut out).unwrap();
        assert_eq!(code, exit::OK);
        let s = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = s.lines().collect();
        // Nur 2 Antworten (initialize + ping), null Output für notifications/initialized!
        assert_eq!(lines.len(), 2, "unerwartete Zeilenanzahl:\n{s}");
        let init: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(init["result"]["capabilities"], json!({"tools": {}, "resources": {}}));
        let ping: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(ping["id"], 2);
        assert_eq!(ping["result"], json!({}));
    }

    #[test]
    fn invalid_utf8_returns_parse_error_and_recovers() {
        let (_t, v) = mini_vault();
        let mut input = Vec::new();
        input.extend_from_slice(&[0xff, 0xfe, b'\n']);
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"ping\"}\n");
        let mut out = Vec::new();
        serve_io(&v, false, &[], Cursor::new(input), &mut out).unwrap();
        let s = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = s.lines().collect();
        assert_eq!(lines.len(), 2, "{s}");
        let err: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(err["error"]["code"], ERR_PARSE);
        let ping: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(ping["id"], 9);
        assert_eq!(ping["result"], json!({}));
    }
}
