//! Paired tool call statistics, shell error classification, retry analysis,
//! and file footprint engine (`seshkit.tools/v1`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};

use serde::Serialize;
use serde_json::{json, Value};

use crate::commands::resolve_ref_projected;
use crate::envelope::{ApiError, EXIT_USAGE};
use crate::models::SessionInfo;
use crate::parsers::{parser_by_id, registered_parsers, ScanOptions};
use crate::transcript::load_events;

pub const TOOLS_SCHEMA_ID: &str = "seshkit.tools/v1";

/// Refined canonical tool category aligned with ATIF v2 actions.
pub fn canonical_tool_kind(name: &str, _input: Option<&Value>) -> &'static str {
    let low = name.trim().to_ascii_lowercase();
    if low.is_empty() {
        return "other";
    }
    if matches!(
        low.as_str(),
        "askuserquestion"
            | "askquestion"
            | "ask_question"
            | "request_user_input"
            | "request_user_input_async"
            | "question"
    ) || low.ends_with(":ask_question")
        || low.ends_with("/ask_question")
    {
        return "question";
    }
    if low == "skill" || low.ends_with("_skill") {
        return "skill";
    }
    if low.starts_with("mcp__") || low == "call_mcp_tool" || low == "mcp" || low.starts_with("mcp_")
    {
        return "mcp";
    }
    if matches!(
        low.as_str(),
        "task"
            | "subagent"
            | "invoke_subagent"
            | "agent"
            | "spawn_agent"
            | "send_input"
            | "swarm"
            | "delegate"
    ) || low.contains("subagent")
    {
        return "subagent";
    }
    if matches!(
        low.as_str(),
        "bash"
            | "shell"
            | "exec"
            | "exec_command"
            | "run_command"
            | "terminal"
            | "command_status"
            | "write_stdin"
            | "execute"
            | "codemode"
    ) || low.contains("bash")
        || low.contains("shell")
        || low.contains("command")
        || low.contains("terminal")
    {
        return "shell_command";
    }
    if matches!(
        low.as_str(),
        "write" | "write_file" | "create_file" | "write_to_file"
    ) {
        return "file_write";
    }
    if matches!(
        low.as_str(),
        "edit"
            | "edit_file"
            | "multiedit"
            | "multi_edit"
            | "str_replace"
            | "str_replace_editor"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "apply_patch"
            | "patch"
            | "notebookedit"
    ) || low.contains("edit")
        || low.contains("patch")
        || low.contains("replace")
    {
        return "file_edit";
    }
    if matches!(
        low.as_str(),
        "read" | "read_file" | "view_file" | "view_file_outline" | "view_code_item" | "cat"
    ) || low.contains("read_file")
        || low.contains("view_file")
    {
        return "file_read";
    }
    if matches!(
        low.as_str(),
        "grep"
            | "grep_search"
            | "rg"
            | "find"
            | "find_by_name"
            | "glob"
            | "code_search"
            | "list_dir"
            | "list_directory"
            | "ls"
            | "codebase_search"
    ) || low.contains("grep")
        || low.contains("glob")
        || low.contains("search")
        || low.starts_with("list_")
    {
        return "code_search";
    }
    if matches!(
        low.as_str(),
        "web"
            | "web_search"
            | "search_web"
            | "web_fetch"
            | "webfetch"
            | "fetch"
            | "read_url_content"
            | "http"
    ) || low.contains("web")
        || low.contains("fetch")
        || low.contains("http")
    {
        return "web";
    }
    if low.contains("write") {
        return "file_write";
    }
    if low.contains("read") || low.contains("view") || low.contains("cat") {
        return "file_read";
    }
    if low.contains("find") || low.contains("list") {
        return "code_search";
    }
    "other"
}

pub fn extract_mcp_server_from_tool_name(name: &str, input: Option<&Value>) -> Option<String> {
    if let Some(rest) = name.strip_prefix("mcp__") {
        if let Some((srv, _)) = rest.split_once("__") {
            let trimmed = srv.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_ascii_lowercase().replace('-', "_"));
            }
        }
    }
    if name == "call_mcp_tool" {
        if let Some(srv) = input
            .and_then(|v| v.get("ServerName").or_else(|| v.get("server_name")))
            .and_then(Value::as_str)
        {
            let unquoted = crate::mcp::unquote_json_scalar(srv);
            if !unquoted.is_empty() {
                return Some(crate::mcp::canonical_server_name(&unquoted));
            }
        }
    }
    if name == "mcp" {
        if let Some(srv) = input.and_then(|v| v.get("server")).and_then(Value::as_str) {
            let trimmed = srv.trim();
            if !trimmed.is_empty() {
                return Some(crate::mcp::canonical_server_name(trimmed));
            }
        }
    }
    None
}

/// Canonicalize JSON recursively (sorting keys and dropping volatile fields) and compute
/// a deterministic 16-hex-character FNV-1a 64-bit digest.
pub fn args_hash(input: Option<&Value>) -> String {
    let mut hasher: u64 = 0xcbf29ce484222325;
    if let Some(v) = input {
        hash_canonical_value(v, &mut hasher);
    } else {
        fnv_feed(&mut hasher, b"null");
    }
    format!("{hasher:016x}")
}

fn fnv_feed(state: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *state ^= b as u64;
        *state = state.wrapping_mul(0x100000001b3);
    }
}

fn is_volatile_arg_key(key: &str) -> bool {
    matches!(
        key,
        "call_id"
            | "id"
            | "tool_use_id"
            | "timestamp"
            | "ts"
            | "created_at"
            | "updated_at"
            | "request_id"
            | "nonce"
            | "seq"
    )
}

fn hash_canonical_value(val: &Value, state: &mut u64) {
    match val {
        Value::Null => fnv_feed(state, b"N;"),
        Value::Bool(b) => fnv_feed(state, if *b { b"B1;" } else { b"B0;" }),
        Value::Number(n) => {
            fnv_feed(state, b"M");
            fnv_feed(state, n.to_string().as_bytes());
            fnv_feed(state, b";");
        }
        Value::String(s) => {
            fnv_feed(state, b"S");
            fnv_feed(state, (s.len() as u64).to_le_bytes().as_slice());
            fnv_feed(state, s.as_bytes());
            fnv_feed(state, b";");
        }
        Value::Array(items) => {
            fnv_feed(state, b"A[");
            for item in items {
                hash_canonical_value(item, state);
            }
            fnv_feed(state, b"]");
        }
        Value::Object(map) => {
            fnv_feed(state, b"O{");
            let mut keys: Vec<&str> = map
                .keys()
                .map(String::as_str)
                .filter(|k| !is_volatile_arg_key(k))
                .collect();
            keys.sort_unstable();
            for k in keys {
                fnv_feed(state, (k.len() as u64).to_le_bytes().as_slice());
                fnv_feed(state, k.as_bytes());
                fnv_feed(state, b"=");
                hash_canonical_value(&map[k], state);
            }
            fnv_feed(state, b"}");
        }
    }
}

pub fn extract_file_path_from_input(input: Option<&Value>) -> Option<String> {
    let val = input?;
    if let Some(obj) = val.as_object() {
        for key in [
            "path",
            "file_path",
            "Path",
            "AbsolutePath",
            "target_file",
            "TargetFile",
            "file",
            "filename",
            "notebook_path",
        ] {
            if let Some(s) = obj.get(key).and_then(Value::as_str) {
                let unq = crate::mcp::unquote_json_scalar(s);
                let trimmed = unq.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    } else if let Some(s) = val.as_str() {
        if let Ok(parsed) = serde_json::from_str::<Value>(s) {
            return extract_file_path_from_input(Some(&parsed));
        }
    }
    None
}

fn lexical_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Normalize `raw_path` relative to `cwd` when inside `cwd`.
/// Returns `(normalized_path, outside_workspace)`.
pub fn normalize_path_against_cwd(raw_path: &str, cwd: &str) -> (String, bool) {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return (String::new(), false);
    }
    let raw = Path::new(trimmed);
    let cwd_trimmed = cwd.trim();
    if cwd_trimmed.is_empty() {
        return (lexical_clean(raw).to_string_lossy().to_string(), false);
    }
    let cwd_clean = lexical_clean(Path::new(cwd_trimmed));
    let abs = if raw.is_absolute() {
        lexical_clean(raw)
    } else {
        lexical_clean(&cwd_clean.join(raw))
    };
    if let Ok(rel) = abs.strip_prefix(&cwd_clean) {
        let rel_str = rel.to_string_lossy().to_string();
        if rel_str.is_empty() {
            (".".to_string(), false)
        } else {
            (rel_str, false)
        }
    } else {
        (abs.to_string_lossy().to_string(), true)
    }
}

pub fn json_byte_size(val: Option<&Value>) -> usize {
    match val {
        None | Some(Value::Null) => 0,
        Some(Value::String(s)) => s.len(),
        Some(other) => serde_json::to_string(other).map(|s| s.len()).unwrap_or(0),
    }
}

fn value_to_text(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|i| i.get("text").and_then(Value::as_str).or_else(|| i.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// Extract exit code from native output metadata or parsed shell output text.
/// Returns `(exit_code, evidence_source)` where source is `"native"`, `"parsed"`, or `"none"`.
pub fn extract_exit_code(output: Option<&Value>) -> (Option<i32>, &'static str) {
    if let Some(obj) = output.and_then(Value::as_object) {
        for key in ["exit_code", "exitCode", "returncode", "return_code"] {
            if let Some(n) = obj.get(key).and_then(Value::as_i64) {
                if let Ok(code) = i32::try_from(n) {
                    return (Some(code), "native");
                }
            }
        }
        if let Some(meta) = obj.get("metadata").and_then(Value::as_object) {
            for key in ["exit_code", "exitCode", "exit"] {
                if let Some(n) = meta.get(key).and_then(Value::as_i64) {
                    if let Ok(code) = i32::try_from(n) {
                        return (Some(code), "native");
                    }
                }
            }
        }
    }
    let text = value_to_text(output);
    if let Some(code) = parse_exit_code_from_text(&text) {
        return (Some(code), "parsed");
    }
    (None, "none")
}

fn parse_exit_code_from_text(text: &str) -> Option<i32> {
    const MARKERS: &[&str] = &[
        "command exited with code ",
        "process exited with code ",
        "exited with code ",
        "exit code: ",
        "exit code ",
        "exit status ",
    ];
    let low = text.to_ascii_lowercase();
    for marker in MARKERS {
        if let Some(pos) = low.find(marker) {
            let after = &low[pos + marker.len()..];
            let trimmed = after.trim_start();
            let mut end = 0;
            let bytes = trimmed.as_bytes();
            if end < bytes.len() && bytes[end] == b'-' {
                end += 1;
            }
            let digit_start = end;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end > digit_start {
                if let Ok(code) = trimmed[..end].parse::<i32>() {
                    return Some(code);
                }
            }
        }
    }
    None
}

/// Classify shell failures strictly from failed invocations (never from keyword hits in `"ok"` output).
pub fn classify_shell_error(
    status: &str,
    exit_code: Option<i32>,
    output_text: &str,
) -> &'static str {
    let failed =
        matches!(status, "error" | "denied" | "timeout") || exit_code.is_some_and(|c| c != 0);
    if !failed {
        return "none";
    }
    if status == "timeout" || exit_code == Some(124) {
        return "timeout";
    }
    if status == "denied" {
        return "permission_denied";
    }
    let low = output_text.to_ascii_lowercase();
    if low.contains("timed out")
        || low.contains("deadline exceeded")
        || low.contains("timeout after")
    {
        return "timeout";
    }
    if low.contains("permission denied")
        || low.contains("operation not permitted")
        || low.contains("eacces")
        || low.contains("eperm")
    {
        return "permission_denied";
    }
    if exit_code == Some(127)
        || low.contains("command not found")
        || low.contains("no such command")
        || low.contains("is not recognized as an internal or external command")
    {
        return "unknown_command";
    }
    if low.contains("no matches found")
        || low.contains("unmatched glob")
        || low.contains("zsh: no matches found")
    {
        return "glob_mismatch";
    }
    if low.contains("syntaxerror:")
        || low.contains("indentationerror:")
        || low.contains("taberror:")
    {
        return "python_syntax";
    }
    if low.contains("traceback (most recent call last)")
        || low.contains("modulenotfounderror:")
        || low.contains("importerror:")
        || low.contains("nameerror:")
        || low.contains("typeerror:")
        || low.contains("keyerror:")
        || low.contains("attributeerror:")
        || low.contains("valueerror:")
        || low.contains("zerodivisionerror:")
        || low.contains("runtimeerror:")
    {
        return "python_runtime";
    }
    if low.contains("unrecognized option")
        || low.contains("unknown option")
        || low.contains("unknown flag")
        || low.contains("unexpected argument")
        || low.contains("invalid argument")
        || low.contains("missing required argument")
    {
        return "malformed_args";
    }
    if low.contains("no such file or directory")
        || low.contains("enoent")
        || low.contains("file not found")
        || low.contains("cannot access ")
        || low.contains("does not exist")
    {
        return "missing_path";
    }
    if low.contains("error[e")
        || low.contains("error: could not compile")
        || low.contains("test result: failed")
        || low.contains("build failed")
        || low.contains("compilation failed")
        || low.contains("assertionerror")
        || low.contains("\nfail:")
        || low.contains("failed ")
    {
        return "build_or_test_failed";
    }
    "nonzero_exit"
}

fn percentile_u64(sorted: &[u64], pct: f64) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let idx = ((sorted.len() - 1) as f64 * pct).round() as usize;
    sorted.get(idx.min(sorted.len() - 1)).copied()
}

fn median_usize(values: &mut [usize]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        Some(values[mid] as f64)
    } else {
        Some((values[mid - 1] + values[mid]) as f64 / 2.0)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolEvidence {
    pub origin: &'static str,
    pub field: Option<String>,
    pub record: Option<String>,
}

fn exit_code_evidence_obj(source: &'static str, call_id: Option<&str>) -> ToolEvidence {
    match source {
        "native" => ToolEvidence {
            origin: "native",
            field: Some("exit_code".to_string()),
            record: call_id.map(str::to_string),
        },
        "parsed" => ToolEvidence {
            origin: "inferred",
            field: Some("output_text".to_string()),
            record: call_id.map(str::to_string),
        },
        _ => ToolEvidence {
            origin: "unknown",
            field: None,
            record: call_id.map(str::to_string),
        },
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PairedToolCall {
    pub session: String,
    pub runtime: String,
    pub call_id: Option<String>,
    pub name: String,
    pub canonical_kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_server: Option<String>,
    pub turn_id: Option<String>,
    pub seq: usize,
    pub ts: Option<f64>,
    pub duration_ms: Option<u64>,
    pub status: &'static str,
    pub input_bytes: usize,
    pub output_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    pub outside_workspace: bool,
    pub exit_code: Option<i32>,
    pub evidence: ToolEvidence,
    pub exit_code_evidence: ToolEvidence,
    pub shell_error_kind: &'static str,
    pub args_hash: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolAggregateRow {
    pub name: String,
    pub canonical_kind: String,
    pub total: usize,
    pub ok_count: usize,
    pub error_count: usize,
    pub denied_count: usize,
    pub timeout_count: usize,
    pub unmatched_count: usize,
    pub error_rate: f64,
    pub p50_duration_ms: Option<u64>,
    pub p95_duration_ms: Option<u64>,
    pub total_output_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct KindAggregateRow {
    pub canonical_kind: String,
    pub total: usize,
    pub ok_count: usize,
    pub error_count: usize,
    pub error_rate: f64,
    pub p50_duration_ms: Option<u64>,
    pub p95_duration_ms: Option<u64>,
    pub total_output_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShellErrorRow {
    pub shell_error_kind: String,
    pub kind: String,
    pub count: usize,
    pub share: f64,
    pub recovered_count: usize,
    pub unrecovered_count: usize,
    pub median_recovery_calls: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RetryGroup {
    pub name: String,
    pub args_hash: String,
    pub count: usize,
    pub post_failure: usize,
    pub recovered: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RetrySummary {
    pub exact_duplicate_repeats: usize,
    pub max_identical_streak: usize,
    pub total_repeated_calls: usize,
    pub post_failure_retries: usize,
    pub recovered_retries: usize,
    pub median_recovery_calls: Option<f64>,
    pub distinct_edits_excluded: usize,
    pub retry_groups: Vec<RetryGroup>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileCountRow {
    pub file_path: String,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileFootprint {
    pub unique_files_read: usize,
    pub unique_files_written: usize,
    pub read_write_ratio: Option<f64>,
    pub outside_workspace_reads: usize,
    pub outside_workspace_writes: usize,
    pub edit_churn: Vec<FileCountRow>,
    pub re_read_files: Vec<FileCountRow>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BloatOutputRow {
    pub session: String,
    pub call_id: Option<String>,
    pub name: String,
    pub canonical_kind: String,
    pub seq: usize,
    pub output_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolsSummary {
    pub total_calls: usize,
    pub ok_count: usize,
    pub error_count: usize,
    pub denied_count: usize,
    pub timeout_count: usize,
    pub unmatched_count: usize,
    pub by_tool: Vec<ToolAggregateRow>,
    pub by_kind: Vec<KindAggregateRow>,
    pub by_shell_error: Vec<ShellErrorRow>,
    pub retries: RetrySummary,
    pub file_footprint: FileFootprint,
    pub bloat_top_outputs: Vec<BloatOutputRow>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolsReport {
    pub schema: &'static str,
    pub state: &'static str,
    pub scanned_sessions: usize,
    pub total_calls: usize,
    pub summary: ToolsSummary,
    pub by_tool: Vec<ToolAggregateRow>,
    pub by_kind: Vec<KindAggregateRow>,
    pub by_shell_error: Vec<ShellErrorRow>,
    pub retries: RetrySummary,
    pub file_footprint: FileFootprint,
    pub bloat_top_outputs: Vec<BloatOutputRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub calls: Option<Vec<PairedToolCall>>,
}

struct RawResult {
    ts: Option<f64>,
    status: &'static str,
    output: Option<Value>,
}

fn normalize_result_status(raw_status: Option<&str>, output: Option<&Value>) -> &'static str {
    let low = raw_status.unwrap_or("").trim().to_ascii_lowercase();
    match low.as_str() {
        "ok" | "completed" | "done" | "succeeded" | "success" => "ok",
        "denied" | "rejected" | "permission_denied" => "denied",
        "timeout" | "timed_out" => "timeout",
        "error" | "failed" | "invalid" => {
            let txt = value_to_text(output).to_ascii_lowercase();
            if txt.contains("permission denied")
                || txt.contains("user denied")
                || txt.contains("rejected by user")
            {
                "denied"
            } else if txt.contains("timed out") || txt.contains("deadline exceeded") {
                "timeout"
            } else {
                "error"
            }
        }
        _ => "ok",
    }
}

/// Pair tool calls and results from a serialized `ActivitySnapshot` JSON value.
pub fn pair_calls_from_activity_json(
    snap: &Value,
    session_key: &str,
    runtime: &str,
    cwd: &str,
) -> Vec<PairedToolCall> {
    let Some(events) = snap.get("events").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut results_by_id: HashMap<String, RawResult> = HashMap::new();
    for ev in events {
        if ev.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }
        let Some(cid) = ev
            .get("call_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let status_str = ev
            .get("result")
            .and_then(|r| r.get("status"))
            .and_then(Value::as_str)
            .or_else(|| ev.get("status").and_then(Value::as_str));
        let output = ev.get("raw_output").or_else(|| ev.get("output")).cloned();
        let status = normalize_result_status(status_str, output.as_ref());
        results_by_id.insert(
            cid.to_string(),
            RawResult {
                ts: ev.get("ts").and_then(Value::as_f64),
                status,
                output,
            },
        );
    }

    let mut out = Vec::new();
    for ev in events {
        if ev.get("type").and_then(Value::as_str) != Some("tool_call") {
            continue;
        }
        let name = ev
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("tool")
            .to_string();
        let call_id = ev
            .get("call_id")
            .and_then(Value::as_str)
            .or_else(|| ev.get("id").and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let input = ev.get("raw_input").or_else(|| ev.get("input"));
        let ts = ev.get("ts").and_then(Value::as_f64);
        let seq = ev.get("seq").and_then(Value::as_u64).unwrap_or(0) as usize;
        let turn_id = ev
            .get("turn_id")
            .and_then(Value::as_str)
            .map(str::to_string);

        let paired = call_id.as_deref().and_then(|id| results_by_id.get(id));
        let (status, duration_ms, output_val) = match paired {
            Some(res) => {
                let dur = match (ts, res.ts) {
                    (Some(t0), Some(t1)) if t0.is_finite() && t1.is_finite() && t1 >= t0 => {
                        Some(((t1 - t0) * 1000.0).round() as u64)
                    }
                    _ => None,
                };
                (res.status, dur, res.output.as_ref())
            }
            None => ("unmatched", None, None),
        };

        let kind = canonical_tool_kind(&name, input);
        let mcp_server = if kind == "mcp" {
            extract_mcp_server_from_tool_name(&name, input)
        } else {
            None
        };
        let (file_path, outside_workspace) = match extract_file_path_from_input(input) {
            Some(raw) => {
                let (norm, outside) = normalize_path_against_cwd(&raw, cwd);
                (Some(norm), outside)
            }
            None => (None, false),
        };
        let (exit_code, exit_code_evidence) = if kind == "shell_command" {
            extract_exit_code(output_val)
        } else {
            (None, "none")
        };
        let output_text = if kind == "shell_command" {
            value_to_text(output_val)
        } else {
            String::new()
        };
        let final_status =
            if kind == "shell_command" && status == "ok" && exit_code.is_some_and(|c| c != 0) {
                "error"
            } else {
                status
            };
        let shell_error_kind = if kind == "shell_command" {
            classify_shell_error(final_status, exit_code, &output_text)
        } else {
            "none"
        };

        let ev_obj = ToolEvidence {
            origin: "native",
            field: Some("tool_call".to_string()),
            record: call_id.clone(),
        };
        let exit_ev_obj = exit_code_evidence_obj(exit_code_evidence, call_id.as_deref());
        out.push(PairedToolCall {
            session: session_key.to_string(),
            runtime: runtime.to_string(),
            call_id,
            name,
            canonical_kind: kind,
            mcp_server,
            turn_id,
            seq,
            ts,
            duration_ms,
            status: final_status,
            input_bytes: json_byte_size(input),
            output_bytes: json_byte_size(output_val),
            file_path,
            outside_workspace,
            exit_code,
            evidence: ev_obj,
            exit_code_evidence: exit_ev_obj,
            shell_error_kind,
            args_hash: args_hash(input),
        });
    }
    out
}

/// Fallback pairing over `TranscriptEvent` slice when activity snapshot is unavailable.
pub fn pair_calls_from_transcript_events(
    events: &[crate::transcript::TranscriptEvent],
    session_key: &str,
    runtime: &str,
    cwd: &str,
) -> Vec<PairedToolCall> {
    let mut results_by_id: HashMap<String, RawResult> = HashMap::new();
    for ev in events {
        if ev.event_type != "tool_result" {
            continue;
        }
        let Some(ref cid) = ev.call_id else { continue };
        let status = normalize_result_status(ev.status.as_deref(), ev.output.as_ref());
        results_by_id.insert(
            cid.clone(),
            RawResult {
                ts: ev.ts,
                status,
                output: ev.output.clone(),
            },
        );
    }

    let mut out = Vec::new();
    for ev in events {
        if ev.event_type != "tool_call" {
            continue;
        }
        let name = ev.name.clone().unwrap_or_else(|| "tool".to_string());
        let call_id = ev.id.clone();
        let input = ev.input.as_ref();
        let paired = call_id.as_deref().and_then(|id| results_by_id.get(id));
        let (status, duration_ms, output_val) = match paired {
            Some(res) => {
                let dur = match (ev.ts, res.ts) {
                    (Some(t0), Some(t1)) if t0.is_finite() && t1.is_finite() && t1 >= t0 => {
                        Some(((t1 - t0) * 1000.0).round() as u64)
                    }
                    _ => None,
                };
                (res.status, dur, res.output.as_ref())
            }
            None => ("unmatched", None, None),
        };
        let kind = canonical_tool_kind(&name, input);
        let mcp_server = if kind == "mcp" {
            extract_mcp_server_from_tool_name(&name, input)
        } else {
            None
        };
        let (file_path, outside_workspace) = match extract_file_path_from_input(input) {
            Some(raw) => {
                let (norm, outside) = normalize_path_against_cwd(&raw, cwd);
                (Some(norm), outside)
            }
            None => (None, false),
        };
        let (exit_code, exit_code_evidence) = if kind == "shell_command" {
            extract_exit_code(output_val)
        } else {
            (None, "none")
        };
        let output_text = if kind == "shell_command" {
            value_to_text(output_val)
        } else {
            String::new()
        };
        let final_status =
            if kind == "shell_command" && status == "ok" && exit_code.is_some_and(|c| c != 0) {
                "error"
            } else {
                status
            };
        let shell_error_kind = if kind == "shell_command" {
            classify_shell_error(final_status, exit_code, &output_text)
        } else {
            "none"
        };
        let ev_obj = ToolEvidence {
            origin: "native",
            field: Some("tool_call".to_string()),
            record: call_id.clone(),
        };
        let exit_ev_obj = exit_code_evidence_obj(exit_code_evidence, call_id.as_deref());
        out.push(PairedToolCall {
            session: session_key.to_string(),
            runtime: runtime.to_string(),
            call_id,
            name,
            canonical_kind: kind,
            mcp_server,
            turn_id: None,
            seq: ev.seq,
            ts: ev.ts,
            duration_ms,
            status: final_status,
            input_bytes: json_byte_size(input),
            output_bytes: json_byte_size(output_val),
            file_path,
            outside_workspace,
            exit_code,
            evidence: ev_obj,
            exit_code_evidence: exit_ev_obj,
            shell_error_kind,
            args_hash: args_hash(input),
        });
    }
    out
}

pub fn load_paired_calls_for_session(session: &SessionInfo) -> Vec<PairedToolCall> {
    if let Ok(snap) =
        crate::activity::read_activity(&session.source, &session.id, Path::new(&session.path))
    {
        if let Ok(val) = serde_json::to_value(snap) {
            return pair_calls_from_activity_json(
                &val,
                &session.key(),
                &session.source,
                &session.cwd,
            );
        }
    }
    load_events(session)
        .map(|ev| {
            pair_calls_from_transcript_events(&ev, &session.key(), &session.source, &session.cwd)
        })
        .unwrap_or_default()
}

pub fn summarize_tools(
    calls: &[PairedToolCall],
    scanned_sessions: usize,
    include_calls: bool,
) -> ToolsReport {
    struct ToolAcc {
        canonical_kind: String,
        total: usize,
        ok: usize,
        error: usize,
        denied: usize,
        timeout: usize,
        unmatched: usize,
        durations: Vec<u64>,
        output_bytes: u64,
    }
    let mut tool_map: BTreeMap<String, ToolAcc> = BTreeMap::new();
    let mut kind_map: BTreeMap<String, ToolAcc> = BTreeMap::new();

    // Per-session sequences for retry & shell recovery tracking.
    let mut by_session: BTreeMap<&str, Vec<&PairedToolCall>> = BTreeMap::new();

    // File footprint tracking.
    let mut files_read: BTreeSet<String> = BTreeSet::new();
    let mut files_written: BTreeSet<String> = BTreeSet::new();
    let mut read_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut edit_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut outside_reads = 0usize;
    let mut outside_writes = 0usize;

    for call in calls {
        by_session
            .entry(call.session.as_str())
            .or_default()
            .push(call);

        for acc in [
            tool_map
                .entry(call.name.clone())
                .or_insert_with(|| ToolAcc {
                    canonical_kind: call.canonical_kind.to_string(),
                    total: 0,
                    ok: 0,
                    error: 0,
                    denied: 0,
                    timeout: 0,
                    unmatched: 0,
                    durations: Vec::new(),
                    output_bytes: 0,
                }),
            kind_map
                .entry(call.canonical_kind.to_string())
                .or_insert_with(|| ToolAcc {
                    canonical_kind: call.canonical_kind.to_string(),
                    total: 0,
                    ok: 0,
                    error: 0,
                    denied: 0,
                    timeout: 0,
                    unmatched: 0,
                    durations: Vec::new(),
                    output_bytes: 0,
                }),
        ] {
            acc.total += 1;
            match call.status {
                "ok" => acc.ok += 1,
                "error" => acc.error += 1,
                "denied" => acc.denied += 1,
                "timeout" => acc.timeout += 1,
                _ => acc.unmatched += 1,
            }
            if let Some(d) = call.duration_ms {
                acc.durations.push(d);
            }
            acc.output_bytes = acc.output_bytes.saturating_add(call.output_bytes as u64);
        }

        if let Some(ref fp) = call.file_path {
            match call.canonical_kind {
                "file_read" => {
                    files_read.insert(fp.clone());
                    *read_counts.entry(fp.clone()).or_insert(0) += 1;
                    if call.outside_workspace {
                        outside_reads += 1;
                    }
                }
                "file_edit" | "file_write" => {
                    files_written.insert(fp.clone());
                    *edit_counts.entry(fp.clone()).or_insert(0) += 1;
                    if call.outside_workspace {
                        outside_writes += 1;
                    }
                }
                _ => {}
            }
        }
    }

    let mut by_tool: Vec<ToolAggregateRow> = tool_map
        .into_iter()
        .map(|(name, mut acc)| {
            acc.durations.sort_unstable();
            let errs = acc.error + acc.denied + acc.timeout;
            let error_rate = if acc.total > 0 {
                errs as f64 / acc.total as f64
            } else {
                0.0
            };
            ToolAggregateRow {
                name,
                canonical_kind: acc.canonical_kind,
                total: acc.total,
                ok_count: acc.ok,
                error_count: acc.error,
                denied_count: acc.denied,
                timeout_count: acc.timeout,
                unmatched_count: acc.unmatched,
                error_rate,
                p50_duration_ms: percentile_u64(&acc.durations, 0.50),
                p95_duration_ms: percentile_u64(&acc.durations, 0.95),
                total_output_bytes: acc.output_bytes,
            }
        })
        .collect();
    by_tool.sort_by(|a, b| b.total.cmp(&a.total).then_with(|| a.name.cmp(&b.name)));

    let mut by_kind: Vec<KindAggregateRow> = kind_map
        .into_iter()
        .map(|(canonical_kind, mut acc)| {
            acc.durations.sort_unstable();
            let errs = acc.error + acc.denied + acc.timeout;
            let error_rate = if acc.total > 0 {
                errs as f64 / acc.total as f64
            } else {
                0.0
            };
            KindAggregateRow {
                canonical_kind,
                total: acc.total,
                ok_count: acc.ok,
                error_count: errs,
                error_rate,
                p50_duration_ms: percentile_u64(&acc.durations, 0.50),
                p95_duration_ms: percentile_u64(&acc.durations, 0.95),
                total_output_bytes: acc.output_bytes,
            }
        })
        .collect();
    by_kind.sort_by(|a, b| {
        b.total
            .cmp(&a.total)
            .then_with(|| a.canonical_kind.cmp(&b.canonical_kind))
    });

    // Shell error recovery + exact-duplicate retries.
    struct ErrAcc {
        count: usize,
        recovered: usize,
        unrecovered: usize,
        recovery_dists: Vec<usize>,
    }
    let mut shell_errs: BTreeMap<String, ErrAcc> = BTreeMap::new();
    let mut total_repeated_calls = 0usize;
    let mut post_failure_retries = 0usize;
    let mut recovered_retries = 0usize;
    let mut retry_recovery_dists: Vec<usize> = Vec::new();
    let mut retry_groups_map: BTreeMap<(String, String), (usize, usize, bool)> = BTreeMap::new();

    let mut ok_count = 0usize;
    let mut error_count = 0usize;
    let mut denied_count = 0usize;
    let mut timeout_count = 0usize;
    let mut unmatched_count = 0usize;
    for call in calls {
        match call.status {
            "ok" => ok_count += 1,
            "error" => error_count += 1,
            "denied" => denied_count += 1,
            "timeout" => timeout_count += 1,
            _ => unmatched_count += 1,
        }
    }

    let mut total_shell_errs = 0usize;
    let mut max_identical_streak = 0usize;
    let mut distinct_edits_excluded = 0usize;

    for (_, mut scalls) in by_session {
        scalls.sort_by_key(|c| c.seq);
        let mut seen: HashMap<(String, String), (usize, bool)> = HashMap::new();
        let mut seen_edit_hashes_by_path: HashMap<String, BTreeSet<String>> = HashMap::new();
        let mut last_key: Option<(String, String)> = None;
        let mut cur_streak = 0usize;
        for (idx, call) in scalls.iter().enumerate() {
            if matches!(call.canonical_kind, "file_edit" | "file_write") {
                if let Some(ref fp) = call.file_path {
                    let set = seen_edit_hashes_by_path.entry(fp.clone()).or_default();
                    if !set.is_empty() && !set.contains(&call.args_hash) {
                        distinct_edits_excluded += 1;
                    }
                    set.insert(call.args_hash.clone());
                }
            }
            if call.shell_error_kind != "none" {
                total_shell_errs += 1;
                let acc = shell_errs
                    .entry(call.shell_error_kind.to_string())
                    .or_insert(ErrAcc {
                        count: 0,
                        recovered: 0,
                        unrecovered: 0,
                        recovery_dists: Vec::new(),
                    });
                acc.count += 1;
                if let Some(pos) = scalls[idx + 1..].iter().position(|later| {
                    later.canonical_kind == "shell_command" && later.status == "ok"
                }) {
                    acc.recovered += 1;
                    acc.recovery_dists.push(pos);
                } else {
                    acc.unrecovered += 1;
                }
            }

            let key = (call.name.clone(), call.args_hash.clone());
            if last_key.as_ref() == Some(&key) {
                cur_streak += 1;
            } else {
                cur_streak = 1;
                last_key = Some(key.clone());
            }
            if cur_streak > max_identical_streak {
                max_identical_streak = cur_streak;
            }
            let failed = matches!(call.status, "error" | "denied" | "timeout");
            if let Some((prev_idx, prev_failed)) = seen.get(&key).copied() {
                total_repeated_calls += 1;
                let entry = retry_groups_map.entry(key.clone()).or_insert((1, 0, false));
                entry.0 += 1;
                if prev_failed {
                    post_failure_retries += 1;
                    entry.1 += 1;
                    if call.status == "ok" {
                        recovered_retries += 1;
                        entry.2 = true;
                        retry_recovery_dists.push(idx.saturating_sub(prev_idx + 1));
                    }
                }
            }
            seen.insert(key, (idx, failed));
        }
    }

    let mut by_shell_error: Vec<ShellErrorRow> = shell_errs
        .into_iter()
        .map(|(kind, mut acc)| ShellErrorRow {
            shell_error_kind: kind.clone(),
            kind,
            count: acc.count,
            share: if total_shell_errs > 0 {
                acc.count as f64 / total_shell_errs as f64
            } else {
                0.0
            },
            recovered_count: acc.recovered,
            unrecovered_count: acc.unrecovered,
            median_recovery_calls: median_usize(&mut acc.recovery_dists),
        })
        .collect();
    by_shell_error.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.kind.cmp(&b.kind)));

    let mut retry_groups: Vec<RetryGroup> = retry_groups_map
        .into_iter()
        .map(
            |((name, args_hash), (count, post_failure, recovered))| RetryGroup {
                name,
                args_hash,
                count,
                post_failure,
                recovered,
            },
        )
        .collect();
    retry_groups.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));
    retry_groups.truncate(20);

    let read_write_ratio = if files_written.is_empty() {
        None
    } else {
        Some(files_read.len() as f64 / files_written.len() as f64)
    };
    let mut edit_churn: Vec<FileCountRow> = edit_counts
        .into_iter()
        .filter(|(_, c)| *c > 1)
        .map(|(file_path, count)| FileCountRow { file_path, count })
        .collect();
    edit_churn.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.file_path.cmp(&b.file_path))
    });
    edit_churn.truncate(20);

    let mut re_read_files: Vec<FileCountRow> = read_counts
        .into_iter()
        .filter(|(_, c)| *c > 2)
        .map(|(file_path, count)| FileCountRow { file_path, count })
        .collect();
    re_read_files.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.file_path.cmp(&b.file_path))
    });
    re_read_files.truncate(20);

    let mut bloat_top_outputs: Vec<BloatOutputRow> = calls
        .iter()
        .filter(|c| c.output_bytes > 0)
        .map(|c| BloatOutputRow {
            session: c.session.clone(),
            call_id: c.call_id.clone(),
            name: c.name.clone(),
            canonical_kind: c.canonical_kind.to_string(),
            seq: c.seq,
            output_bytes: c.output_bytes,
            file_path: c.file_path.clone(),
        })
        .collect();
    bloat_top_outputs.sort_by(|a, b| {
        b.output_bytes
            .cmp(&a.output_bytes)
            .then_with(|| a.seq.cmp(&b.seq))
    });
    bloat_top_outputs.truncate(10);

    let retries = RetrySummary {
        exact_duplicate_repeats: total_repeated_calls,
        max_identical_streak,
        total_repeated_calls,
        post_failure_retries,
        recovered_retries,
        median_recovery_calls: median_usize(&mut retry_recovery_dists),
        distinct_edits_excluded,
        retry_groups,
    };
    let file_footprint = FileFootprint {
        unique_files_read: files_read.len(),
        unique_files_written: files_written.len(),
        read_write_ratio,
        outside_workspace_reads: outside_reads,
        outside_workspace_writes: outside_writes,
        edit_churn,
        re_read_files,
    };
    let state = if calls.is_empty() {
        "empty"
    } else {
        "available"
    };
    let summary = ToolsSummary {
        total_calls: calls.len(),
        ok_count,
        error_count,
        denied_count,
        timeout_count,
        unmatched_count,
        by_tool: by_tool.clone(),
        by_kind: by_kind.clone(),
        by_shell_error: by_shell_error.clone(),
        retries: retries.clone(),
        file_footprint: file_footprint.clone(),
        bloat_top_outputs: bloat_top_outputs.clone(),
    };

    ToolsReport {
        schema: TOOLS_SCHEMA_ID,
        state,
        scanned_sessions,
        total_calls: calls.len(),
        summary,
        by_tool,
        by_kind,
        by_shell_error,
        retries,
        file_footprint,
        bloat_top_outputs,
        calls: include_calls.then(|| calls.to_vec()),
    }
}

#[derive(Debug, Clone)]
pub struct ToolsQuery {
    pub home: PathBuf,
    pub session_ref: Option<String>,
    pub runtime: Option<String>,
    pub since: Option<f64>,
    pub until: Option<f64>,
    pub limit: usize,
    pub include_missing_cwd: bool,
    pub include_calls: bool,
}

pub fn run_tools(q: &ToolsQuery) -> Result<Value, ApiError> {
    if let Some(ref sref) = q.session_ref {
        let opts = ScanOptions {
            limit: 200,
            include_missing_cwd: q.include_missing_cwd,
            home: q.home.clone(),
        };
        let session = resolve_ref_projected(sref, &opts, false)?;
        let calls = load_paired_calls_for_session(&session);
        let report = summarize_tools(&calls, 1, q.include_calls);
        let mut val = serde_json::to_value(report).unwrap_or_else(|_| json!({}));
        if let Some(obj) = val.as_object_mut() {
            obj.insert("runtime".into(), json!(session.source));
            obj.insert("session_id".into(), json!(session.id));
        }
        return Ok(val);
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

    let batches = crate::parsers::map_sessions(&filtered, load_paired_calls_for_session);
    let mut all_calls = Vec::new();
    for batch in batches {
        all_calls.extend(batch);
    }
    let report = summarize_tools(&all_calls, filtered.len(), q.include_calls);
    serde_json::to_value(report).map_err(|e| ApiError::new("internal_error", e.to_string(), 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_kind_and_args_hash_separate_distinct_edits() {
        assert_eq!(canonical_tool_kind("Bash", None), "shell_command");
        assert_eq!(canonical_tool_kind("read_file", None), "file_read");
        assert_eq!(canonical_tool_kind("edit_file", None), "file_edit");
        assert_eq!(canonical_tool_kind("write_file", None), "file_write");
        assert_eq!(canonical_tool_kind("grep_search", None), "code_search");
        assert_eq!(canonical_tool_kind("web_fetch", None), "web");
        assert_eq!(canonical_tool_kind("Skill", None), "skill");
        assert_eq!(canonical_tool_kind("mcp__srv__tool", None), "mcp");
        assert_eq!(canonical_tool_kind("Task", None), "subagent");
        assert_eq!(canonical_tool_kind("AskUserQuestion", None), "question");

        let e1 = json!({"path": "a.rs", "old": "foo", "new": "bar", "timestamp": 1});
        let e2 = json!({"path": "a.rs", "old": "foo", "new": "bar", "timestamp": 2});
        let e3 = json!({"path": "a.rs", "old": "baz", "new": "qux", "timestamp": 2});
        assert_eq!(args_hash(Some(&e1)), args_hash(Some(&e2)));
        assert_ne!(args_hash(Some(&e1)), args_hash(Some(&e3)));
    }

    #[test]
    fn shell_error_classifier_ignores_ok_output_and_distinguishes_python() {
        assert_eq!(
            classify_shell_error(
                "ok",
                Some(0),
                "Traceback (most recent call last) permission denied"
            ),
            "none"
        );
        assert_eq!(
            classify_shell_error("error", Some(1), "SyntaxError: invalid syntax"),
            "python_syntax"
        );
        assert_eq!(
            classify_shell_error(
                "error",
                Some(1),
                "Traceback (most recent call last):\nKeyError: 'x'"
            ),
            "python_runtime"
        );
        assert_eq!(
            classify_shell_error("error", Some(127), "zsh: command not found: foo"),
            "unknown_command"
        );
        assert_eq!(
            classify_shell_error("error", Some(1), "zsh: no matches found: *.xyz"),
            "glob_mismatch"
        );
        assert_eq!(
            classify_shell_error("error", Some(1), "No such file or directory"),
            "missing_path"
        );
        assert_eq!(
            classify_shell_error("denied", None, "blocked"),
            "permission_denied"
        );
        assert_eq!(
            classify_shell_error("error", Some(124), "killed"),
            "timeout"
        );
        assert_eq!(
            classify_shell_error("error", Some(1), "error[E0308]: mismatched types"),
            "build_or_test_failed"
        );
    }

    #[test]
    fn pairs_out_of_order_results_and_computes_retries_footprint_and_bloat() {
        let snap = json!({
            "events": [
                {"seq": 1, "type": "tool_result", "call_id": "c1", "ts": 12.0, "result": {"status": "error"}, "raw_output": "command exited with code 127\ncommand not found: rgx"},
                {"seq": 2, "type": "tool_call", "call_id": "c1", "name": "Bash", "ts": 10.0, "raw_input": {"command": "rgx foo"}},
                {"seq": 3, "type": "tool_call", "call_id": "c2", "name": "Bash", "ts": 13.0, "raw_input": {"command": "rgx foo"}},
                {"seq": 4, "type": "tool_result", "call_id": "c2", "ts": 14.0, "result": {"status": "ok"}, "raw_output": "match ok"},
                {"seq": 5, "type": "tool_call", "call_id": "c3", "name": "edit_file", "ts": 15.0, "raw_input": {"path": "/repo/src/lib.rs", "old": "a", "new": "b"}},
                {"seq": 6, "type": "tool_result", "call_id": "c3", "ts": 15.1, "result": {"status": "ok"}, "raw_output": "ok"},
                {"seq": 7, "type": "tool_call", "call_id": "c4", "name": "edit_file", "ts": 16.0, "raw_input": {"path": "/repo/src/lib.rs", "old": "b", "new": "c"}},
                {"seq": 8, "type": "tool_result", "call_id": "c4", "ts": 16.1, "result": {"status": "ok"}, "raw_output": "x".repeat(5000)},
                {"seq": 9, "type": "tool_call", "call_id": "c5", "name": "read_file", "ts": 17.0, "raw_input": {"path": "/etc/hosts"}},
                {"seq": 10, "type": "tool_result", "call_id": "c5", "ts": 17.05, "result": {"status": "ok"}, "raw_output": "127.0.0.1 localhost"}
            ]
        });
        let calls = pair_calls_from_activity_json(&snap, "claude:s1", "claude", "/repo");
        assert_eq!(calls.len(), 5);
        assert_eq!(calls[0].status, "error");
        assert_eq!(calls[0].duration_ms, Some(2000));
        assert_eq!(calls[0].exit_code, Some(127));
        assert_eq!(calls[0].shell_error_kind, "unknown_command");
        assert_eq!(calls[2].file_path.as_deref(), Some("src/lib.rs"));
        assert!(!calls[2].outside_workspace);
        assert_eq!(calls[4].outside_workspace, true);

        let report = summarize_tools(&calls, 1, false);
        // Only the two identical Bash calls count as a retry; distinct edits do NOT.
        assert_eq!(report.state, "available");
        assert_eq!(report.summary.total_calls, 5);
        assert_eq!(report.summary.retries.exact_duplicate_repeats, 1);
        assert_eq!(report.summary.retries.distinct_edits_excluded, 1);
        assert_eq!(report.retries.total_repeated_calls, 1);
        assert_eq!(report.retries.post_failure_retries, 1);
        assert_eq!(report.retries.recovered_retries, 1);
        assert_eq!(report.retries.median_recovery_calls, Some(0.0));
        assert_eq!(report.file_footprint.unique_files_read, 1);
        assert_eq!(report.file_footprint.unique_files_written, 1);
        assert_eq!(report.file_footprint.outside_workspace_reads, 1);
        assert_eq!(report.file_footprint.edit_churn.len(), 1);
        assert_eq!(report.file_footprint.edit_churn[0].file_path, "src/lib.rs");
        assert_eq!(report.file_footprint.edit_churn[0].count, 2);
        assert_eq!(report.bloat_top_outputs[0].output_bytes, 5000);
        assert_eq!(calls[0].evidence.origin, "native");
        assert_eq!(calls[0].exit_code_evidence.origin, "inferred");
        assert_eq!(report.by_shell_error[0].shell_error_kind, "unknown_command");
        assert_eq!(report.by_shell_error[0].recovered_count, 1);
    }
}
