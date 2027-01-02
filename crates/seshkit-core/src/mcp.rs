//! True cross-runtime MCP invocation extractor (`seshkit.mcp/v1`).
//!
//! Counts only structured invocation records (and static code-mode tool calls),
//! never raw text substrings in system prompts, attachments, or skill listings.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};

use rusqlite::{types::ValueRef, Connection};
use serde::Serialize;
use serde_json::{json, Value};

use crate::commands::resolve_ref_projected;
use crate::envelope::{ApiError, EXIT_USAGE};
use crate::jsonl;
use crate::models::SessionInfo;
use crate::parsers::{
    antigravity_errors, opencode, parse_json_timestamp, parser_by_id, registered_parsers,
    ScanOptions,
};

pub const MCP_SCHEMA_ID: &str = "seshkit.mcp/v1";

const BUILTIN_OBJECT_NAMES: &[&str] = &[
    "opencode",
    "browser",
    "bash",
    "shell",
    "read",
    "write",
    "edit",
    "multiedit",
    "glob",
    "grep",
    "list",
    "webfetch",
    "websearch",
    "task",
    "skill",
    "todowrite",
    "todoread",
    "question",
    "execute",
    "codemode",
    "patch",
    "apply_patch",
    "lsp",
    "codesearch",
    "plan",
];

/// Normalize an MCP server identifier to a canonical comparison key while
/// callers preserve `raw_server` separately.
pub fn canonical_server_name(raw: &str) -> String {
    raw.trim()
        .trim_start_matches("mcp__")
        .trim_end_matches("__")
        .to_ascii_lowercase()
        .replace('-', "_")
}

/// Unquote JSON-encoded scalar strings (including double-encoded literals such
/// as `'"example-server"'` -> `example-server`).
pub fn unquote_json_scalar(raw: &str) -> String {
    let mut current = raw.trim().to_string();
    for _ in 0..3 {
        if current.len() >= 2 && current.starts_with('"') && current.ends_with('"') {
            if let Ok(unquoted) = serde_json::from_str::<String>(&current) {
                current = unquoted.trim().to_string();
                continue;
            }
        }
        break;
    }
    current
}

fn json_string_scalar(val: &Value) -> Option<String> {
    let s = val.as_str()?;
    let unq = unquote_json_scalar(s);
    if unq.is_empty() {
        None
    } else {
        Some(unq)
    }
}

fn parse_double_underscore_mcp(name: &str) -> Option<(String, String)> {
    let rest = name.strip_prefix("mcp__")?;
    let (srv, tool) = rest.split_once("__")?;
    let srv = srv.trim();
    let tool = tool.trim();
    if srv.is_empty() || tool.is_empty() {
        None
    } else {
        Some((srv.to_string(), tool.to_string()))
    }
}

fn is_builtin_name(name: &str) -> bool {
    let low = name.trim().to_ascii_lowercase();
    BUILTIN_OBJECT_NAMES.contains(&low.as_str())
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_tool_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Statically extract `tools["<server>"].<tool>(` and `tools.<server>.<tool>(`
/// calls from OpenCode `execute` scripts, skipping built-in `opencode`/`browser`.
pub fn scan_opencode_execute_calls(code: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let bytes = code.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"tools") {
            let prev_ok = i == 0 || !is_tool_ident_byte(bytes[i - 1]);
            if prev_ok {
                let mut j = i + 5;
                if j < bytes.len() && bytes[j] == b'[' {
                    j += 1;
                    if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                        let q = bytes[j];
                        j += 1;
                        let s_start = j;
                        while j < bytes.len() && bytes[j] != q && bytes[j] != b'\n' {
                            j += 1;
                        }
                        if j < bytes.len() && bytes[j] == q {
                            let server = &code[s_start..j];
                            j += 1;
                            if j < bytes.len() && bytes[j] == b']' {
                                j += 1;
                                if j < bytes.len() && bytes[j] == b'.' {
                                    j += 1;
                                    let t_start = j;
                                    while j < bytes.len() && is_tool_ident_byte(bytes[j]) {
                                        j += 1;
                                    }
                                    let tool = &code[t_start..j];
                                    let mut k = j;
                                    while k < bytes.len() && bytes[k] == b' ' {
                                        k += 1;
                                    }
                                    if !server.is_empty()
                                        && !tool.is_empty()
                                        && k < bytes.len()
                                        && bytes[k] == b'('
                                        && !matches!(
                                            server.to_ascii_lowercase().as_str(),
                                            "opencode" | "browser"
                                        )
                                    {
                                        out.push((server.to_string(), tool.to_string()));
                                        i = k + 1;
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                } else if j < bytes.len() && bytes[j] == b'.' {
                    j += 1;
                    let s_start = j;
                    while j < bytes.len() && is_ident_byte(bytes[j]) {
                        j += 1;
                    }
                    let server = &code[s_start..j];
                    if !server.is_empty() && j < bytes.len() && bytes[j] == b'.' {
                        j += 1;
                        let t_start = j;
                        while j < bytes.len() && is_tool_ident_byte(bytes[j]) {
                            j += 1;
                        }
                        let tool = &code[t_start..j];
                        let mut k = j;
                        while k < bytes.len() && bytes[k] == b' ' {
                            k += 1;
                        }
                        if !tool.is_empty()
                            && k < bytes.len()
                            && bytes[k] == b'('
                            && !matches!(
                                server.to_ascii_lowercase().as_str(),
                                "opencode" | "browser"
                            )
                        {
                            out.push((server.to_string(), tool.to_string()));
                            i = k + 1;
                            continue;
                        }
                    }
                }
            }
        }
        let ch = code[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }
    out
}

/// Statically extract `tools.mcp__<server>__<tool>(` (and bracket form) from Pi `codemode` scripts.
pub fn scan_pi_codemode_calls(code: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let bytes = code.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"tools.mcp__") {
            let prev_ok = i == 0 || !is_tool_ident_byte(bytes[i - 1]);
            if prev_ok {
                let start = i + 6;
                let mut j = start;
                while j < bytes.len() && is_ident_byte(bytes[j]) {
                    j += 1;
                }
                let full_name = &code[start..j];
                let mut k = j;
                while k < bytes.len() && bytes[k] == b' ' {
                    k += 1;
                }
                if k < bytes.len() && bytes[k] == b'(' {
                    if let Some((srv, tool)) = parse_double_underscore_mcp(full_name) {
                        out.push((srv, tool));
                        i = k + 1;
                        continue;
                    }
                }
            }
        }
        let ch = code[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }
    out
}

/// Split a flattened `<server>_<tool>` name longest-match-first against known/observed servers.
pub fn split_flattened_mcp_name(
    flat_name: &str,
    known_servers: &BTreeSet<String>,
) -> Option<(String, String)> {
    if is_builtin_name(flat_name) {
        return None;
    }
    if let Some(pair) = parse_double_underscore_mcp(flat_name) {
        return Some(pair);
    }
    let low = flat_name.to_ascii_lowercase();
    let low_canon = low.replace('-', "_");
    let mut candidates: Vec<(usize, String)> = Vec::new();
    for srv in known_servers {
        let srv_low = srv.to_ascii_lowercase();
        let srv_canon = srv_low.replace('-', "_");
        if srv_canon.is_empty() || is_builtin_name(&srv_canon) {
            continue;
        }
        let prefix = format!("{srv_canon}_");
        if low_canon.starts_with(&prefix) && low_canon.len() > prefix.len() {
            candidates.push((prefix.len(), srv.clone()));
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let (prefix_len, _) = candidates.into_iter().next()?;
    let raw_srv = &flat_name[..prefix_len - 1];
    let tool = &flat_name[prefix_len..];
    if raw_srv.is_empty() || tool.is_empty() {
        None
    } else {
        Some((raw_srv.to_string(), tool.to_string()))
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct McpInvocation {
    pub server: String,
    pub raw_server: String,
    pub tool: String,
    pub invocation_mode: &'static str,
    pub status: &'static str,
    pub call_id: Option<String>,
    pub seq: Option<usize>,
    pub ts: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct McpToolSummary {
    pub server: String,
    pub tool: String,
    pub total: usize,
    pub ok_count: usize,
    pub error_count: usize,
    pub unknown_count: usize,
    pub session_count: usize,
    pub runtimes: Vec<String>,
    pub last_ts: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct McpServerSummary {
    pub server: String,
    pub raw_servers: Vec<String>,
    pub total: usize,
    pub ok_count: usize,
    pub error_count: usize,
    pub unknown_count: usize,
    pub session_count: usize,
    pub runtimes: Vec<String>,
    pub last_ts: Option<f64>,
    pub tools: Vec<McpToolSummary>,
}

#[allow(clippy::too_many_arguments)]
fn push_inv(
    out: &mut Vec<McpInvocation>,
    raw_server: String,
    tool: String,
    invocation_mode: &'static str,
    status: &'static str,
    call_id: Option<String>,
    seq: Option<usize>,
    ts: Option<f64>,
) {
    let server = canonical_server_name(&raw_server);
    if server.is_empty() || tool.trim().is_empty() {
        return;
    }
    out.push(McpInvocation {
        server,
        raw_server,
        tool,
        invocation_mode,
        status,
        call_id,
        seq,
        ts,
        session: None,
        runtime: None,
    });
}

fn status_rank(s: &str) -> u8 {
    match s {
        "ok" | "error" => 2,
        _ => 0,
    }
}

/// Extract Claude Code MCP `tool_use` invocations deduplicated by `call_id`.
pub fn extract_claude_mcp_from_bytes(bytes: &[u8]) -> Vec<McpInvocation> {
    let mut order: Vec<String> = Vec::new();
    let mut by_id: HashMap<String, McpInvocation> = HashMap::new();
    let mut anon: Vec<McpInvocation> = Vec::new();
    let mut results: HashMap<String, &'static str> = HashMap::new();
    let mut seq = 0usize;

    for line in jsonl::lines(bytes, 0) {
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        if entry.get("isMeta").and_then(Value::as_bool) == Some(true)
            || entry.get("isSidechain").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let ts = parse_json_timestamp(entry.get("timestamp"));
        let et = entry.get("type").and_then(Value::as_str).unwrap_or("");
        if et == "assistant" {
            if let Some(arr) = entry
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
            {
                for b in arr {
                    if b.get("type").and_then(Value::as_str) != Some("tool_use") {
                        continue;
                    }
                    let Some(name) = b.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some((raw_srv, tool)) = parse_double_underscore_mcp(name) else {
                        continue;
                    };
                    seq += 1;
                    let cid = b
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let inv = McpInvocation {
                        server: canonical_server_name(&raw_srv),
                        raw_server: raw_srv,
                        tool,
                        invocation_mode: "direct",
                        status: "unknown",
                        call_id: cid.clone(),
                        seq: Some(seq),
                        ts,
                        session: None,
                        runtime: None,
                    };
                    if let Some(id) = cid {
                        by_id.entry(id).or_insert_with(|| {
                            order.push(inv.call_id.clone().unwrap_or_default());
                            inv
                        });
                    } else {
                        anon.push(inv);
                    }
                }
            }
        } else if et == "user" {
            if let Some(arr) = entry
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
            {
                for b in arr {
                    if b.get("type").and_then(Value::as_str) != Some("tool_result") {
                        continue;
                    }
                    let Some(cid) = b.get("tool_use_id").and_then(Value::as_str) else {
                        continue;
                    };
                    let is_err = b.get("is_error").and_then(Value::as_bool) == Some(true);
                    results.insert(cid.to_string(), if is_err { "error" } else { "ok" });
                }
            }
        }
    }

    let mut out = Vec::with_capacity(order.len() + anon.len());
    for id in order {
        if let Some(mut inv) = by_id.remove(&id) {
            if let Some(&st) = results.get(&id) {
                inv.status = st;
            }
            out.push(inv);
        }
    }
    out.extend(anon);
    out
}

fn codex_result_status(payload: &Value) -> &'static str {
    if let Some(res) = payload.get("result") {
        if res.is_object() {
            if res.get("Err").is_some() || res.get("error").is_some() {
                return "error";
            }
            if res.get("Ok").is_some() {
                return "ok";
            }
            if res.get("isError").and_then(Value::as_bool) == Some(true)
                || res.get("is_error").and_then(Value::as_bool) == Some(true)
            {
                return "error";
            }
            if res.get("isError").and_then(Value::as_bool) == Some(false)
                || res.get("is_error").and_then(Value::as_bool) == Some(false)
            {
                return "ok";
            }
        } else if let Some(s) = res.as_str() {
            let low = s.to_ascii_lowercase();
            if low == "ok" || low == "completed" || low == "success" {
                return "ok";
            }
            if low == "err" || low == "error" || low == "failed" {
                return "error";
            }
        }
    }
    if let Some(st) = payload.get("status").and_then(Value::as_str) {
        return match st.trim().to_ascii_lowercase().as_str() {
            "ok" | "completed" | "done" | "succeeded" | "success" => "ok",
            "error" | "failed" | "cancelled" | "canceled" => "error",
            _ => "unknown",
        };
    }
    "unknown"
}

fn merge_codex_inv(existing: &mut McpInvocation, incoming: McpInvocation) {
    if status_rank(incoming.status) > status_rank(existing.status) {
        existing.status = incoming.status;
    }
    if existing.ts.is_none() && incoming.ts.is_some() {
        existing.ts = incoming.ts;
    }
    if incoming.invocation_mode == "code_mode" && existing.invocation_mode == "direct" {
        existing.invocation_mode = "code_mode";
    }
    if existing.raw_server.is_empty() && !incoming.raw_server.is_empty() {
        existing.raw_server = incoming.raw_server;
        existing.server = incoming.server;
    }
}

/// Extract Codex MCP invocations across all 3 record shapes deduplicated by `call_id`.
pub fn extract_codex_mcp_from_bytes(bytes: &[u8]) -> Vec<McpInvocation> {
    let mut order: Vec<String> = Vec::new();
    let mut by_id: HashMap<String, McpInvocation> = HashMap::new();
    let mut anon: Vec<McpInvocation> = Vec::new();
    let mut output_status: HashMap<String, &'static str> = HashMap::new();
    let mut seq = 0usize;

    let mut upsert = |inv: McpInvocation| {
        if let Some(ref cid) = inv.call_id {
            if let Some(existing) = by_id.get_mut(cid) {
                merge_codex_inv(existing, inv);
            } else {
                order.push(cid.clone());
                by_id.insert(cid.clone(), inv);
            }
        } else {
            anon.push(inv);
        }
    };

    for line in jsonl::lines(bytes, 0) {
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        let Some(payload) = entry.get("payload") else {
            continue;
        };
        let et = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let pt = payload.get("type").and_then(Value::as_str).unwrap_or("");
        let ts = parse_json_timestamp(entry.get("timestamp"));

        match (et, pt) {
            // Shape (a): response_item function_call / custom_tool_call
            ("response_item", "function_call" | "custom_tool_call") => {
                let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let parsed = if let Some(rest) = ns.strip_prefix("mcp__") {
                    let srv = rest.trim_end_matches("__").trim();
                    if !srv.is_empty() && !name.is_empty() {
                        Some((srv.to_string(), name.to_string()))
                    } else {
                        None
                    }
                } else {
                    parse_double_underscore_mcp(name)
                };
                if let Some((raw_srv, tool)) = parsed {
                    seq += 1;
                    let cid = payload
                        .get("call_id")
                        .or_else(|| payload.get("id"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    upsert(McpInvocation {
                        server: canonical_server_name(&raw_srv),
                        raw_server: raw_srv,
                        tool,
                        invocation_mode: "direct",
                        status: "unknown",
                        call_id: cid,
                        seq: Some(seq),
                        ts,
                        session: None,
                        runtime: None,
                    });
                }
            }
            ("response_item", "function_call_output" | "custom_tool_call_output") => {
                if let Some(cid) = payload.get("call_id").and_then(Value::as_str) {
                    if let Some(out) = payload.get("output") {
                        let parsed = out
                            .as_str()
                            .and_then(|s| serde_json::from_str::<Value>(s).ok())
                            .unwrap_or_else(|| out.clone());
                        let is_err = parsed
                            .get("isError")
                            .and_then(Value::as_bool)
                            .or_else(|| parsed.get("is_error").and_then(Value::as_bool));
                        if let Some(e) = is_err {
                            output_status.insert(cid.to_string(), if e { "error" } else { "ok" });
                        }
                    }
                }
            }
            // Shape (b): event_msg mcp_tool_call_end
            ("event_msg", "mcp_tool_call_end") => {
                let inv_obj = payload.get("invocation").unwrap_or(payload);
                let raw_srv = inv_obj
                    .get("server")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let tool = inv_obj
                    .get("tool")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let (Some(raw_srv), Some(tool)) = (raw_srv, tool) {
                    seq += 1;
                    let cid = payload
                        .get("call_id")
                        .or_else(|| payload.get("id"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let status = codex_result_status(payload);
                    upsert(McpInvocation {
                        server: canonical_server_name(raw_srv),
                        raw_server: raw_srv.to_string(),
                        tool: tool.to_string(),
                        invocation_mode: "direct",
                        status,
                        call_id: cid,
                        seq: Some(seq),
                        ts,
                        session: None,
                        runtime: None,
                    });
                }
            }
            // Shape (c): code-mode event_msg item_completed payload.item.type == "McpToolCall"
            ("event_msg", "item_completed") => {
                let Some(item) = payload.get("item") else {
                    continue;
                };
                if item.get("type").and_then(Value::as_str) != Some("McpToolCall") {
                    continue;
                }
                let raw_srv = item
                    .get("server")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let tool = item
                    .get("tool")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let (Some(raw_srv), Some(tool)) = (raw_srv, tool) {
                    seq += 1;
                    let cid = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .or_else(|| payload.get("call_id"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let status = codex_result_status(item);
                    upsert(McpInvocation {
                        server: canonical_server_name(raw_srv),
                        raw_server: raw_srv.to_string(),
                        tool: tool.to_string(),
                        invocation_mode: "code_mode",
                        status,
                        call_id: cid,
                        seq: Some(seq),
                        ts,
                        session: None,
                        runtime: None,
                    });
                }
            }
            _ => {}
        }
    }

    let mut out = Vec::with_capacity(order.len() + anon.len());
    for id in order {
        if let Some(mut inv) = by_id.remove(&id) {
            if inv.status == "unknown" {
                if let Some(&st) = output_status.get(&id) {
                    inv.status = st;
                }
            }
            out.push(inv);
        }
    }
    out.extend(anon);
    out
}

/// Extract Pi MCP invocations (`mcp__<server>__<tool>`, generic `mcp`, and `codemode`).
pub fn extract_pi_mcp_from_bytes(bytes: &[u8]) -> Vec<McpInvocation> {
    let mut out = Vec::new();
    let mut results: HashMap<String, &'static str> = HashMap::new();
    let mut seq = 0usize;

    for line in jsonl::lines(bytes, 0) {
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        let ts = parse_json_timestamp(entry.get("timestamp")).or_else(|| {
            parse_json_timestamp(entry.get("message").and_then(|m| m.get("timestamp")))
        });
        let msg = entry.get("message").unwrap_or(&entry);
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "toolResult" || entry.get("type").and_then(Value::as_str) == Some("toolResult") {
            let cid = msg
                .get("toolCallId")
                .or_else(|| msg.get("tool_call_id"))
                .and_then(Value::as_str);
            if let Some(id) = cid {
                let is_err = msg
                    .get("isError")
                    .or_else(|| msg.get("is_error"))
                    .and_then(Value::as_bool)
                    == Some(true);
                results.insert(id.to_string(), if is_err { "error" } else { "ok" });
            }
            continue;
        }
        let Some(content) = msg.get("content").and_then(Value::as_array) else {
            continue;
        };
        for item in content {
            let it = item.get("type").and_then(Value::as_str).unwrap_or("");
            if it != "toolCall" && it != "tool_use" {
                continue;
            }
            let name = item.get("name").and_then(Value::as_str).unwrap_or("");
            let args = item.get("arguments").or_else(|| item.get("input"));
            let cid = item
                .get("id")
                .or_else(|| item.get("toolCallId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);

            if let Some((raw_srv, tool)) = parse_double_underscore_mcp(name) {
                seq += 1;
                push_inv(
                    &mut out,
                    raw_srv,
                    tool,
                    "direct",
                    "unknown",
                    cid,
                    Some(seq),
                    ts,
                );
            } else if name == "mcp" {
                if let Some(args_val) = args {
                    let parsed = args_val
                        .as_str()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .unwrap_or_else(|| args_val.clone());
                    let srv = parsed.get("server").and_then(json_string_scalar);
                    let tool = parsed
                        .get("tool")
                        .and_then(json_string_scalar)
                        .unwrap_or_else(|| "unknown".to_string());
                    if let Some(raw_srv) = srv {
                        seq += 1;
                        push_inv(
                            &mut out,
                            raw_srv,
                            tool,
                            "generic",
                            "unknown",
                            cid,
                            Some(seq),
                            ts,
                        );
                    }
                }
            } else if name == "codemode" {
                if let Some(args_val) = args {
                    let parsed = args_val
                        .as_str()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .unwrap_or_else(|| args_val.clone());
                    if let Some(code) = parsed.get("code").and_then(Value::as_str) {
                        for (idx, (raw_srv, tool)) in
                            scan_pi_codemode_calls(code).into_iter().enumerate()
                        {
                            seq += 1;
                            let sub_id = cid.as_ref().map(|id| format!("{id}:codemode:{idx}"));
                            push_inv(
                                &mut out,
                                raw_srv,
                                tool,
                                "code_mode",
                                "unknown",
                                sub_id,
                                Some(seq),
                                ts,
                            );
                        }
                    }
                }
            }
        }
    }

    for inv in &mut out {
        if let Some(ref cid) = inv.call_id {
            let base = cid.split(':').next().unwrap_or(cid.as_str());
            if let Some(&st) = results.get(cid.as_str()).or_else(|| results.get(base)) {
                inv.status = st;
            }
        }
    }
    out
}

/// Extract Antigravity MCP invocations (`call_mcp_tool` with double-JSON scalar
/// unquoting, plus eager `mcp_<server>_<tool>`).
pub fn extract_antigravity_mcp_from_bytes(
    path: &Path,
    bytes: &[u8],
    known_servers: &BTreeSet<String>,
) -> Vec<McpInvocation> {
    let mut out: Vec<McpInvocation> = Vec::new();
    let mut pending: VecDeque<(Option<i64>, usize)> = VecDeque::new();
    let mut seq = 0usize;

    for (line_idx, entry) in antigravity_errors::rows(path, bytes).enumerate() {
        let ts = parse_json_timestamp(entry.get("timestamp"))
            .or_else(|| parse_json_timestamp(entry.get("created_at")));
        let kind = entry["type"].as_str().unwrap_or("");
        let status = entry["status"].as_str().unwrap_or("");
        let step = entry["step_index"].as_i64();

        match kind {
            "USER_INPUT" => pending.clear(),
            "PLANNER_RESPONSE" => {
                if let Some(calls) = entry["tool_calls"].as_array() {
                    for (idx, call) in calls.iter().enumerate().filter(|(_, c)| c.is_object()) {
                        let name = call["name"].as_str().unwrap_or("");
                        let raw_args = call.get("args").or_else(|| call.get("arguments"));
                        let args = raw_args.map(|v| {
                            v.as_str()
                                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                                .unwrap_or_else(|| v.clone())
                        });
                        let cid = call["id"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("{line_idx}-{idx}"));
                        let target_step = step.and_then(|s| s.checked_add(idx as i64 + 1));

                        let mut matched_idx = None;
                        if name == "call_mcp_tool" {
                            if let Some(ref a) = args {
                                let srv = a
                                    .get("ServerName")
                                    .or_else(|| a.get("server_name"))
                                    .or_else(|| a.get("server"))
                                    .and_then(json_string_scalar);
                                let tool = a
                                    .get("ToolName")
                                    .or_else(|| a.get("tool_name"))
                                    .or_else(|| a.get("tool"))
                                    .and_then(json_string_scalar);
                                if let (Some(raw_srv), Some(tool)) = (srv, tool) {
                                    seq += 1;
                                    let out_idx = out.len();
                                    push_inv(
                                        &mut out,
                                        raw_srv,
                                        tool,
                                        "lazy",
                                        "unknown",
                                        Some(cid),
                                        Some(seq),
                                        ts,
                                    );
                                    if out.len() > out_idx {
                                        matched_idx = Some(out_idx);
                                    }
                                }
                            }
                        } else if let Some((raw_srv, tool)) = parse_double_underscore_mcp(name) {
                            seq += 1;
                            let out_idx = out.len();
                            push_inv(
                                &mut out,
                                raw_srv,
                                tool,
                                "eager",
                                "unknown",
                                Some(cid),
                                Some(seq),
                                ts,
                            );
                            if out.len() > out_idx {
                                matched_idx = Some(out_idx);
                            }
                        } else if let Some(rest) = name.strip_prefix("mcp_") {
                            let parsed =
                                split_flattened_mcp_name(rest, known_servers).or_else(|| {
                                    rest.split_once('_')
                                        .map(|(s, t)| (s.to_string(), t.to_string()))
                                });
                            if let Some((raw_srv, tool)) = parsed {
                                seq += 1;
                                let out_idx = out.len();
                                push_inv(
                                    &mut out,
                                    raw_srv,
                                    tool,
                                    "eager",
                                    "unknown",
                                    Some(cid),
                                    Some(seq),
                                    ts,
                                );
                                if out.len() > out_idx {
                                    matched_idx = Some(out_idx);
                                }
                            }
                        }

                        if let Some(out_idx) = matched_idx {
                            pending.push_back((target_step, out_idx));
                        } else {
                            pending.push_back((target_step, usize::MAX));
                        }
                    }
                }
            }
            "RUN_COMMAND" | "VIEW_FILE" | "LIST_DIRECTORY" | "CODE_ACTION" | "SEARCH_WEB"
            | "GREP_SEARCH" | "GENERIC" => {
                let popped = pending
                    .iter()
                    .position(|(target, _)| target.is_some() && *target == step)
                    .and_then(|i| pending.remove(i))
                    .or_else(|| pending.pop_front());
                if let Some((_, out_idx)) = popped {
                    if out_idx != usize::MAX {
                        if let Some(inv) = out.get_mut(out_idx) {
                            inv.status = match status {
                                "DONE" => "ok",
                                "ERROR" | "INVALID" => "error",
                                _ => "unknown",
                            };
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn sql_ts_to_secs(val: Option<f64>) -> Option<f64> {
    val.filter(|t| t.is_finite() && *t > 0.0)
        .map(|t| if t > 1e12 { t / 1000.0 } else { t })
}

fn opencode_part_status(state: &Value) -> &'static str {
    match state.get("status").and_then(Value::as_str).unwrap_or("") {
        "completed" | "done" | "ok" => "ok",
        "error" | "failed" => "error",
        _ => "unknown",
    }
}

fn collect_opencode_part_invocations(
    part: &Value,
    is_v2: bool,
    sql_ts: Option<f64>,
    known_servers: &BTreeSet<String>,
    seq: &mut usize,
    out: &mut Vec<McpInvocation>,
) {
    if part["type"].as_str() != Some("tool") {
        return;
    }
    let (id_key, name_key) = if is_v2 {
        ("id", "name")
    } else {
        ("callID", "tool")
    };
    let tool_name = part
        .get(name_key)
        .or_else(|| part.get("tool"))
        .or_else(|| part.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let cid = part
        .get(id_key)
        .or_else(|| part.get("callID"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let state = &part["state"];
    let status = opencode_part_status(state);
    let ts =
        sql_ts.or_else(|| parse_json_timestamp(part.get("time").and_then(|t| t.get("created"))));

    if tool_name == "execute" {
        let input = state.get("input").map(|v| {
            v.as_str()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or_else(|| v.clone())
        });
        let code = input
            .as_ref()
            .and_then(|v| v.get("code").or_else(|| v.get("script")))
            .and_then(Value::as_str);
        if let Some(code_str) = code {
            for (idx, (raw_srv, tool)) in scan_opencode_execute_calls(code_str)
                .into_iter()
                .enumerate()
            {
                *seq += 1;
                let sub_id = cid.as_ref().map(|id| format!("{id}:exec:{idx}"));
                push_inv(
                    out,
                    raw_srv,
                    tool,
                    "code_mode",
                    status,
                    sub_id,
                    Some(*seq),
                    ts,
                );
            }
        }
        return;
    }

    if let Some((raw_srv, tool)) = split_flattened_mcp_name(tool_name, known_servers) {
        *seq += 1;
        push_inv(out, raw_srv, tool, "direct", status, cid, Some(*seq), ts);
    }
}

fn read_sql_json(row: &rusqlite::Row<'_>, col: usize) -> Option<Value> {
    match row.get_ref(col).ok()? {
        ValueRef::Text(b) | ValueRef::Blob(b) => serde_json::from_slice(b).ok(),
        _ => None,
    }
}

/// Extract OpenCode MCP invocations from V2 (`session_message`/`session_part`)
/// or V1 (`message`/`part`), preferring V2 when present so migrated sessions
/// are never double-counted, and preserving SQL `time_created` timestamps.
pub fn extract_opencode_mcp_from_conn(
    conn: &Connection,
    session_id: &str,
    known_servers: &BTreeSet<String>,
) -> Vec<McpInvocation> {
    let has_v2 = opencode::table_exists(conn, "session_message");
    let has_v2_parts = opencode::table_exists(conn, "session_part");
    let has_v1 = opencode::table_exists(conn, "message") && opencode::table_exists(conn, "part");

    let use_v2 = has_v2
        && conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM session_message WHERE session_id=?1)",
                [session_id],
                |r| r.get::<_, bool>(0),
            )
            .unwrap_or(false);

    let mut out = Vec::new();
    let mut seq = 0usize;

    if use_v2 {
        let mut msg_parts: HashMap<String, Vec<(Option<f64>, Value)>> = HashMap::new();
        if has_v2_parts {
            if let Ok(mut stmt) = conn.prepare(
                "SELECT message_id, time_created, data FROM session_part WHERE session_id=?1 AND type='tool' ORDER BY message_id, ordinal",
            ) {
                if let Ok(mut rows) = stmt.query([session_id]) {
                    while let Ok(Some(row)) = rows.next() {
                        let Ok(mid) = row.get::<_, String>(0) else {
                            continue;
                        };
                        let tc = sql_ts_to_secs(row.get::<_, f64>(1).ok());
                        if let Some(val) = read_sql_json(row, 2) {
                            msg_parts.entry(mid).or_default().push((tc, val));
                        }
                    }
                }
            }
        }

        if let Ok(mut stmt) = conn.prepare(
            "SELECT id, data, time_created FROM session_message WHERE session_id=?1 AND type='assistant' ORDER BY seq, time_created, id",
        ) {
            if let Ok(mut rows) = stmt.query([session_id]) {
                while let Ok(Some(row)) = rows.next() {
                    let mid = row.get::<_, String>(0).unwrap_or_default();
                    let msg_ts = sql_ts_to_secs(row.get::<_, f64>(2).ok());
                    let data = read_sql_json(row, 1);
                    let inline_parts = data
                        .as_ref()
                        .and_then(|d| {
                            d.get("content")
                                .and_then(Value::as_array)
                                .or_else(|| d.get("parts").and_then(Value::as_array))
                        })
                        .filter(|arr| !arr.is_empty());
                    if let Some(parts) = inline_parts {
                        for part in parts {
                            collect_opencode_part_invocations(
                                part,
                                true,
                                msg_ts,
                                known_servers,
                                &mut seq,
                                &mut out,
                            );
                        }
                    } else if let Some(ext) = msg_parts.get(&mid) {
                        for (ptc, part) in ext {
                            collect_opencode_part_invocations(
                                part,
                                true,
                                ptc.or(msg_ts),
                                known_servers,
                                &mut seq,
                                &mut out,
                            );
                        }
                    }
                }
            }
        }
    } else if has_v1 {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT p.data, p.time_created FROM part p JOIN message m ON p.message_id = m.id WHERE m.session_id=?1 ORDER BY p.time_created, p.id",
        ) {
            if let Ok(mut rows) = stmt.query([session_id]) {
                while let Ok(Some(row)) = rows.next() {
                    let tc = sql_ts_to_secs(row.get::<_, f64>(1).ok());
                    if let Some(part) = read_sql_json(row, 0) {
                        collect_opencode_part_invocations(
                            &part,
                            false,
                            tc,
                            known_servers,
                            &mut seq,
                            &mut out,
                        );
                    }
                }
            }
        }
    }

    out
}

pub fn extract_mcp_for_session(
    session: &SessionInfo,
    known_servers: &BTreeSet<String>,
) -> Vec<McpInvocation> {
    let mut invs = match session.source.as_str() {
        "claude" => std::fs::read(&session.path)
            .map(|b| extract_claude_mcp_from_bytes(&b))
            .unwrap_or_default(),
        "codex" => std::fs::read(&session.path)
            .map(|b| extract_codex_mcp_from_bytes(&b))
            .unwrap_or_default(),
        "pi" => std::fs::read(&session.path)
            .map(|b| extract_pi_mcp_from_bytes(&b))
            .unwrap_or_default(),
        "antigravity" => std::fs::read(&session.path)
            .map(|b| {
                extract_antigravity_mcp_from_bytes(Path::new(&session.path), &b, known_servers)
            })
            .unwrap_or_default(),
        "opencode" => opencode::connect_ro(Path::new(&session.path))
            .map(|conn| extract_opencode_mcp_from_conn(&conn, &session.id, known_servers))
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let skey = session.key();
    for inv in &mut invs {
        inv.session = Some(skey.clone());
        inv.runtime = Some(session.source.clone());
    }
    invs
}

pub fn summarize_mcp(
    invocations: &[McpInvocation],
) -> (Vec<McpServerSummary>, Vec<McpToolSummary>) {
    struct Acc {
        total: usize,
        ok: usize,
        error: usize,
        unknown: usize,
        sessions: BTreeSet<String>,
        runtimes: BTreeSet<String>,
        last_ts: Option<f64>,
        raw_servers: BTreeSet<String>,
    }
    let mut srv_map: BTreeMap<String, Acc> = BTreeMap::new();
    let mut tool_map: BTreeMap<(String, String), Acc> = BTreeMap::new();

    for inv in invocations {
        for acc in [
            srv_map.entry(inv.server.clone()).or_insert_with(|| Acc {
                total: 0,
                ok: 0,
                error: 0,
                unknown: 0,
                sessions: BTreeSet::new(),
                runtimes: BTreeSet::new(),
                last_ts: None,
                raw_servers: BTreeSet::new(),
            }),
            tool_map
                .entry((inv.server.clone(), inv.tool.clone()))
                .or_insert_with(|| Acc {
                    total: 0,
                    ok: 0,
                    error: 0,
                    unknown: 0,
                    sessions: BTreeSet::new(),
                    runtimes: BTreeSet::new(),
                    last_ts: None,
                    raw_servers: BTreeSet::new(),
                }),
        ] {
            acc.total += 1;
            match inv.status {
                "ok" => acc.ok += 1,
                "error" => acc.error += 1,
                _ => acc.unknown += 1,
            }
            if let Some(ref s) = inv.session {
                acc.sessions.insert(s.clone());
            }
            if let Some(ref r) = inv.runtime {
                acc.runtimes.insert(r.clone());
            }
            if let Some(ts) = inv.ts {
                acc.last_ts = Some(acc.last_ts.map_or(ts, |c| c.max(ts)));
            }
            acc.raw_servers.insert(inv.raw_server.clone());
        }
    }

    let mut by_tool: Vec<McpToolSummary> = tool_map
        .into_iter()
        .map(|((server, tool), acc)| McpToolSummary {
            server,
            tool,
            total: acc.total,
            ok_count: acc.ok,
            error_count: acc.error,
            unknown_count: acc.unknown,
            session_count: acc.sessions.len(),
            runtimes: acc.runtimes.into_iter().collect(),
            last_ts: acc.last_ts,
        })
        .collect();
    by_tool.sort_by(|a, b| {
        b.total
            .cmp(&a.total)
            .then_with(|| a.server.cmp(&b.server))
            .then_with(|| a.tool.cmp(&b.tool))
    });

    let mut tools_by_srv: BTreeMap<String, Vec<McpToolSummary>> = BTreeMap::new();
    for t in &by_tool {
        tools_by_srv
            .entry(t.server.clone())
            .or_default()
            .push(t.clone());
    }

    let mut by_server: Vec<McpServerSummary> = srv_map
        .into_iter()
        .map(|(server, acc)| McpServerSummary {
            tools: tools_by_srv.remove(&server).unwrap_or_default(),
            server,
            raw_servers: acc.raw_servers.into_iter().collect(),
            total: acc.total,
            ok_count: acc.ok,
            error_count: acc.error,
            unknown_count: acc.unknown,
            session_count: acc.sessions.len(),
            runtimes: acc.runtimes.into_iter().collect(),
            last_ts: acc.last_ts,
        })
        .collect();
    by_server.sort_by(|a, b| b.total.cmp(&a.total).then_with(|| a.server.cmp(&b.server)));
    (by_server, by_tool)
}

#[derive(Debug, Clone)]
pub struct McpQuery {
    pub home: PathBuf,
    pub session_ref: Option<String>,
    pub runtime: Option<String>,
    pub known_servers: Vec<String>,
    pub detail: String,
    pub since: Option<f64>,
    pub until: Option<f64>,
    pub limit: usize,
    pub include_missing_cwd: bool,
}

pub fn run_mcp(q: &McpQuery) -> Result<Value, ApiError> {
    if !matches!(q.detail.as_str(), "summary" | "invocations") {
        return Err(ApiError::usage("--detail must be summary or invocations"));
    }
    let mut known: BTreeSet<String> = q
        .known_servers
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    if let Some(ref sref) = q.session_ref {
        let opts = ScanOptions {
            limit: 200,
            include_missing_cwd: q.include_missing_cwd,
            home: q.home.clone(),
        };
        let session = resolve_ref_projected(sref, &opts, false)?;
        if session.source == "cursor" {
            return Ok(json!({
                "schema": MCP_SCHEMA_ID,
                "state": "unsupported",
                "reason": "encrypted_or_unmapped_store",
                "runtime": session.source,
                "session_id": session.id,
                "invocations": [],
                "summary": [],
                "by_tool": [],
            }));
        }
        let invs = extract_mcp_for_session(&session, &known);
        let (summary, by_tool) = summarize_mcp(&invs);
        let state = if invs.is_empty() {
            "empty"
        } else {
            "available"
        };
        return Ok(json!({
            "schema": MCP_SCHEMA_ID,
            "state": state,
            "runtime": session.source,
            "session_id": session.id,
            "invocations": invs,
            "summary": summary,
            "by_tool": by_tool,
        }));
    }

    let opts = ScanOptions {
        limit: q.limit.max(1),
        include_missing_cwd: q.include_missing_cwd,
        home: q.home.clone(),
    };
    let sessions: Vec<SessionInfo> = match &q.runtime {
        Some(rt) => {
            let Some(parser) = parser_by_id(rt) else {
                return Err(ApiError::new(
                    "usage_error",
                    format!("unknown runtime: {rt}"),
                    EXIT_USAGE,
                ));
            };
            parser.scan_projected(&opts, false).unwrap_or_default()
        }
        None => registered_parsers()
            .into_iter()
            .flat_map(|p| p.scan_projected(&opts, false).unwrap_or_default())
            .collect(),
    };
    let filtered: Vec<SessionInfo> = sessions
        .into_iter()
        .filter(|s| {
            if let Some(since) = q.since {
                if s.mtime < since {
                    return false;
                }
            }
            if let Some(until) = q.until {
                if s.mtime > until {
                    return false;
                }
            }
            true
        })
        .collect();

    let mut runtime_status: BTreeMap<String, String> = BTreeMap::new();
    let mut excluded_sessions = 0usize;
    let mut scannable: Vec<SessionInfo> = Vec::new();
    for s in filtered {
        if s.source == "cursor" {
            excluded_sessions += 1;
            runtime_status.insert("cursor".into(), "excluded".into());
        } else {
            runtime_status
                .entry(s.source.clone())
                .or_insert_with(|| "supported".into());
            scannable.push(s);
        }
    }

    // Two-pass server discovery: first collect observed server IDs from structured runtimes
    // (Claude, Codex, Pi, Antigravity lazy), then pass the union to OpenCode/Antigravity eager.
    let structured: Vec<&SessionInfo> = scannable
        .iter()
        .filter(|s| matches!(s.source.as_str(), "claude" | "codex" | "pi" | "antigravity"))
        .collect();
    let first_pass: Vec<SessionInfo> = structured.into_iter().cloned().collect();
    let first_results =
        crate::parsers::map_sessions(&first_pass, |s| extract_mcp_for_session(s, &known));
    for invs in &first_results {
        for inv in invs {
            known.insert(inv.raw_server.clone());
            known.insert(inv.server.clone());
        }
    }

    let opencode_sessions: Vec<SessionInfo> = scannable
        .iter()
        .filter(|s| s.source == "opencode")
        .cloned()
        .collect();
    let oc_results =
        crate::parsers::map_sessions(&opencode_sessions, |s| extract_mcp_for_session(s, &known));

    let mut all_invs: Vec<McpInvocation> = Vec::new();
    let mut sessions_with_mcp: BTreeSet<String> = BTreeSet::new();
    for invs in first_results.into_iter().chain(oc_results) {
        if let Some(first) = invs.first() {
            if let Some(ref sk) = first.session {
                sessions_with_mcp.insert(sk.clone());
            }
        }
        all_invs.extend(invs);
    }

    let (summary, by_tool) = summarize_mcp(&all_invs);
    let mut payload = json!({
        "schema": MCP_SCHEMA_ID,
        "mode": "summary",
        "scanned_sessions": scannable.len(),
        "excluded_sessions": excluded_sessions,
        "sessions_with_mcp": sessions_with_mcp.len(),
        "total_invocations": all_invs.len(),
        "runtime_status": runtime_status,
        "summary": summary,
        "by_tool": by_tool,
    });
    if q.detail == "invocations" {
        payload["invocations"] = serde_json::to_value(&all_invs).unwrap_or_default();
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_ignores_substrings_and_pairs_tool_result() {
        let lines = [
            json!({"type":"attachment","content":"mcp__fake_srv__never_called mentioned 100 times"}),
            json!({"type":"assistant","timestamp":"2026-12-01T10:00:00Z","message":{"content":[{"type":"tool_use","id":"t1","name":"mcp__alpha-srv__fetch","input":{}},{"type":"tool_use","id":"t1","name":"mcp__alpha-srv__fetch","input":{}}]}}),
            json!({"type":"user","timestamp":"2026-12-01T10:00:01Z","message":{"content":[{"type":"tool_result","tool_use_id":"t1","is_error":true,"content":"boom"}]}}),
        ];
        let raw = format!(
            "{}\n",
            lines
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        );
        let invs = extract_claude_mcp_from_bytes(raw.as_bytes());
        assert_eq!(invs.len(), 1);
        assert_eq!(invs[0].server, "alpha_srv");
        assert_eq!(invs[0].raw_server, "alpha-srv");
        assert_eq!(invs[0].tool, "fetch");
        assert_eq!(invs[0].status, "error");
    }

    #[test]
    fn codex_dedups_all_three_shapes_by_call_id() {
        let lines = [
            json!({"type":"world_state","payload":{"text":"mcp__phantom__tool"}}),
            json!({"type":"response_item","timestamp":"2026-12-01T10:00:00Z","payload":{"type":"function_call","call_id":"c1","namespace":"mcp__srv-one__","name":"query","arguments":"{}"}}),
            json!({"type":"event_msg","timestamp":"2026-12-01T10:00:01Z","payload":{"type":"mcp_tool_call_end","call_id":"c1","invocation":{"server":"srv-one","tool":"query"},"result":{"Ok":{}}}}),
            json!({"type":"response_item","timestamp":"2026-12-01T10:00:02Z","payload":{"type":"custom_tool_call","call_id":"c2","name":"mcp__srv_two__run","input":"{}"}}),
            json!({"type":"event_msg","timestamp":"2026-12-01T10:00:03Z","payload":{"type":"item_completed","item":{"type":"McpToolCall","id":"c3","server":"srv-three","tool":"inspect","status":"failed"}}}),
        ];
        let raw = format!(
            "{}\n",
            lines
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        );
        let invs = extract_codex_mcp_from_bytes(raw.as_bytes());
        assert_eq!(invs.len(), 3);
        assert_eq!(invs[0].server, "srv_one");
        assert_eq!(invs[0].status, "ok");
        assert_eq!(invs[1].server, "srv_two");
        assert_eq!(invs[2].server, "srv_three");
        assert_eq!(invs[2].invocation_mode, "code_mode");
        assert_eq!(invs[2].status, "error");
    }

    #[test]
    fn pi_handles_direct_generic_and_codemode() {
        let lines = [
            json!({"message":{"role":"assistant","content":[
                {"type":"toolCall","id":"p1","name":"mcp__search_api__query","arguments":{}},
                {"type":"toolCall","id":"p2","name":"mcp","arguments":{"server":"search-api","tool":"status"}},
                {"type":"toolCall","id":"p3","name":"codemode","arguments":{"code":"await tools.mcp__graph__find({x:1})"}}
            ]}}),
            json!({"message":{"role":"toolResult","toolCallId":"p1","isError":false}}),
            json!({"message":{"role":"toolResult","toolCallId":"p3","isError":true}}),
        ];
        let raw = format!(
            "{}\n",
            lines
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        );
        let invs = extract_pi_mcp_from_bytes(raw.as_bytes());
        assert_eq!(invs.len(), 3);
        assert_eq!(invs[0].status, "ok");
        assert_eq!(invs[1].invocation_mode, "generic");
        assert_eq!(invs[1].server, "search_api");
        assert_eq!(invs[2].invocation_mode, "code_mode");
        assert_eq!(invs[2].status, "error");
    }

    #[test]
    fn antigravity_unquotes_double_json_scalars_and_matches_eager() {
        assert_eq!(unquote_json_scalar("\"\\\"demo-srv\\\"\""), "demo-srv");
        assert_eq!(unquote_json_scalar("\"demo-srv\""), "demo-srv");
        let lines = [
            json!({"type":"PLANNER_RESPONSE","step_index":1,"timestamp":"2026-12-01T10:00:00Z","tool_calls":[
                {"name":"call_mcp_tool","args":{"ServerName":"\"demo-srv\"","ToolName":"\"list_items\""}},
                {"name":"mcp_demo-srv_get_item","args":{}}
            ]}),
            json!({"type":"GENERIC","step_index":2,"status":"DONE","content":"ok"}),
            json!({"type":"GENERIC","step_index":3,"status":"ERROR","content":"fail"}),
        ];
        let raw = format!(
            "{}\n",
            lines
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        );
        let mut known = BTreeSet::new();
        known.insert("demo-srv".to_string());
        let invs = extract_antigravity_mcp_from_bytes(
            Path::new("/tmp/transcript.jsonl"),
            raw.as_bytes(),
            &known,
        );
        assert_eq!(invs.len(), 2);
        assert_eq!(invs[0].server, "demo_srv");
        assert_eq!(invs[0].raw_server, "demo-srv");
        assert_eq!(invs[0].tool, "list_items");
        assert_eq!(invs[0].invocation_mode, "lazy");
        assert_eq!(invs[0].status, "ok");
        assert_eq!(invs[1].tool, "get_item");
        assert_eq!(invs[1].invocation_mode, "eager");
        assert_eq!(invs[1].status, "error");
    }

    #[test]
    fn opencode_execute_scanner_and_sqlite_v2_precedence_and_timestamps() {
        let code = r#"
            await tools["demo-srv"].lookup({q: 1});
            await tools.opencode.internal();
            await tools.browser.click();
            await tools.other_srv.run();
        "#;
        let scanned = scan_opencode_execute_calls(code);
        assert_eq!(
            scanned,
            vec![
                ("demo-srv".to_string(), "lookup".to_string()),
                ("other_srv".to_string(), "run".to_string()),
            ]
        );

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session (id TEXT PRIMARY KEY);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);
             CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, time_created INTEGER, data TEXT);
             CREATE TABLE session_v2 (id TEXT PRIMARY KEY);
             CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, seq INTEGER, type TEXT, time_created INTEGER, data TEXT);
             INSERT INTO session VALUES ('s1');
             INSERT INTO message VALUES ('m1','s1',1790000000000,'{\"role\":\"assistant\"}');
             INSERT INTO part VALUES ('p1','m1',1790000001000,'{\"type\":\"tool\",\"callID\":\"old1\",\"tool\":\"demo-srv_old\",\"state\":{\"status\":\"completed\"}}');
             INSERT INTO session_v2 VALUES ('s1');
             INSERT INTO session_message VALUES ('vm1','s1',1,'assistant',1795000000000,'{\"content\":[{\"type\":\"tool\",\"id\":\"new1\",\"name\":\"demo-srv_new\",\"state\":{\"status\":\"completed\"}},{\"type\":\"tool\",\"id\":\"ex1\",\"name\":\"execute\",\"state\":{\"status\":\"completed\",\"input\":{\"code\":\"tools[\\\"demo-srv\\\"].exec_op()\"}}}]}');",
        )
        .unwrap();
        let mut known = BTreeSet::new();
        known.insert("demo-srv".to_string());
        let invs = extract_opencode_mcp_from_conn(&conn, "s1", &known);
        assert_eq!(invs.len(), 2);
        assert_eq!(invs[0].tool, "new");
        assert_eq!(invs[0].ts, Some(1795000000.0));
        assert_eq!(invs[1].tool, "exec_op");
        assert_eq!(invs[1].invocation_mode, "code_mode");
    }
}
