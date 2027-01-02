//! Multi-core batch evaluation analytics: adjacent intervention windows,
//! deterministic trajectory health diagnostics, tail integrity & verification
//! evidence ladder, and Rayon-parallel batch rollup.
//!
//! Pure SeshKit library: read-only projections over native histories with zero
//! subjective scoring and zero fabricated zeroes when native fields are absent.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use seshkit_core::parsers::{registered_parsers, ScanOptions};

use crate::collisions::{
    detect_concurrent_collisions, normalize_absolute_path, CollisionReport, FileWriteEvent,
    DEFAULT_COLLISION_WINDOW_SECS,
};
use crate::context_space::{
    compute_context_space, extract_codex_context_window, CompactionMarker, ContextSpaceMetrics,
};
use crate::session::cwd_exclusion;
use crate::usage::{self, Counter, Normalized, Observation, Record, Scope, Standing};
use crate::{antigravity, claude, codex, opencode, pi};

/// Non-human user-message origins filtered out of clean human turn counts.
const NON_HUMAN_ORIGINS: &[&str] = &[
    "delegation_callback",
    "peer_message",
    "handoff_notice",
    "setting_change",
    "injected",
    "system",
];

/// Volatile JSON keys excluded from deterministic tool-argument hashing.
const VOLATILE_ARG_KEYS: &[&str] = &[
    "timestamp",
    "ts",
    "call_id",
    "request_id",
    "created_at",
    "updated_at",
];

/// Normalized input event for trajectory evaluation.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EvalEvent {
    pub seq: usize,
    pub kind: String,
    pub ts: Option<f64>,
    pub origin: Option<String>,
    pub turn_id: Option<String>,
    pub message_id: Option<String>,
    pub text: Option<String>,
    pub name: Option<String>,
    pub call_id: Option<String>,
    pub raw_input: Option<Value>,
    pub raw_output: Option<Value>,
    pub result_status: Option<String>,
    pub error_kind: Option<String>,
    pub error_message: Option<String>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    pub reasoning_tokens: Option<i64>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub media_count: Option<usize>,
    #[serde(default)]
    pub media_types: Vec<String>,
    pub interaction_purpose: Option<String>,
    pub interaction_resolution: Option<String>,
    pub terminal_status: Option<String>,
    pub terminal_error_kind: Option<String>,
}

/// Normalized turn summary for evaluation.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EvalTurn {
    pub turn_id: Option<String>,
    pub start_seq: usize,
    pub end_seq: usize,
    pub status: String,
    pub error_kind: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
}

/// Input bundle for evaluating one session.
#[derive(Clone, Debug, Default)]
pub struct EvalSessionInput {
    pub session_ref: String,
    pub runtime: String,
    pub id: String,
    pub cwd: String,
    pub events: Vec<EvalEvent>,
    pub turns: Vec<EvalTurn>,
    pub model_context_window: Option<u64>,
    pub loop_count: Option<u64>,
    pub terminal_status: Option<String>,
    pub terminal_error_kind: Option<String>,
    /// Optional reconciled native usage records from `seshkit-stats` readers.
    pub usage_records: Option<Vec<Record>>,
}

/// Pre-intervention cumulative and since-previous-turn state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PreInterventionWindow {
    pub elapsed_since_start_ms: Option<f64>,
    pub elapsed_since_prev_turn_ms: Option<f64>,
    pub tool_calls_before: usize,
    pub edited_files_before: bool,
    pub edited_file_count_before: usize,
    pub errors_before: usize,
    pub tokens_before: Option<i64>,
    pub tool_calls_since_prev_turn: usize,
    pub errors_since_prev_turn: usize,
}

/// Post-intervention response delta until next clean human turn or session end.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PostInterventionWindow {
    pub time_to_first_action_ms: Option<f64>,
    pub edited_files_after: bool,
    pub tool_calls_after: usize,
    pub recovered_previous_error: bool,
    pub further_human_interventions_remaining: usize,
}

/// Adjacent pre/post-intervention snapshot for one human follow-up turn (`k >= 2`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterventionWindow {
    pub turn_index: usize,
    pub seq: usize,
    pub ts: Option<f64>,
    pub prev_human_seq: usize,
    pub prev_human_ts: Option<f64>,
    pub pre: PreInterventionWindow,
    pub post: PostInterventionWindow,
}

/// Human-turn filtering counts and adjacent intervention windows.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterventionSummary {
    pub raw_user_turns: usize,
    pub clean_human_turns: usize,
    pub filtered_non_human_turns: usize,
    pub media_attached_human_turns: usize,
    pub windows: Vec<InterventionWindow>,
}

/// Phase breakdown over tool-call events.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PhaseBreakdown {
    pub explore: usize,
    pub implement: usize,
    pub verify: usize,
    pub other: usize,
    pub total: usize,
    pub explore_ratio: Option<f64>,
    pub implement_ratio: Option<f64>,
    pub verify_ratio: Option<f64>,
    pub other_ratio: Option<f64>,
}

/// Verbosity and thinking-to-visible output statistics.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VerbosityMetrics {
    pub assistant_turns: usize,
    pub assistant_message_count: usize,
    pub total_assistant_chars: usize,
    pub median_assistant_chars: Option<f64>,
    pub total_thinking_chars: usize,
    pub thinking_to_visible_ratio: Option<f64>,
    pub text_only_assistant_turns: usize,
}

/// Deterministic trajectory health diagnostics (no subjective scoring).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrajectoryHealth {
    pub max_identical_tool_streak: usize,
    pub identical_repeat_calls: usize,
    pub max_consecutive_tool_errors: usize,
    pub error_recovery_chains: usize,
    pub median_error_recovery_calls: Option<f64>,
    pub phase_breakdown: PhaseBreakdown,
    pub post_verification_edits: usize,
    pub verification_omission: bool,
    pub backtracking_count: usize,
    pub verbosity_metrics: VerbosityMetrics,
}

/// Tool call without a matching `tool_result` by `call_id`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenToolCall {
    pub call_id: String,
    pub name: String,
    pub canonical_kind: String,
    pub seq: usize,
    pub ts: Option<f64>,
}

/// Unresolved or trailing error event.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnrecoveredError {
    pub seq: usize,
    pub ts: Option<f64>,
    pub call_id: Option<String>,
    pub name: Option<String>,
    pub error_kind: Option<String>,
    pub message: Option<String>,
}

/// Structured verification evidence ladder at session tail.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EvidenceLadder {
    pub has_edits: bool,
    pub edit_count: usize,
    pub has_command_verification: bool,
    pub has_passing_verification_after_last_edit: bool,
    pub has_visual_or_ui_check: bool,
    pub terminal_status: String,
    pub terminal_error_kind: Option<String>,
}

/// Tail integrity snapshot of a session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TailIntegrity {
    pub open_tool_calls: Vec<OpenToolCall>,
    pub unrecovered_errors: Vec<UnrecoveredError>,
    pub evidence_ladder: EvidenceLadder,
    pub last_substantive_human_turn_seq: Option<usize>,
    pub last_substantive_human_ts: Option<f64>,
}

/// Per-session evaluation output.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EvalSessionReport {
    pub session_ref: String,
    pub runtime: String,
    pub id: String,
    pub cwd: String,
    pub models: Vec<String>,
    pub loop_count: Option<u64>,
    pub context_space: ContextSpaceMetrics,
    pub interventions: InterventionSummary,
    pub trajectory_health: TrajectoryHealth,
    pub tail_integrity: TailIntegrity,
    #[serde(skip_serializing)]
    pub write_events: Vec<FileWriteEvent>,
}

/// Aggregate rollup across all evaluated sessions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EvalBatchTotals {
    pub session_count: usize,
    pub by_runtime: BTreeMap<String, usize>,
    pub by_model: BTreeMap<String, usize>,
    pub by_terminal_status: BTreeMap<String, usize>,
    pub by_error_kind: BTreeMap<String, usize>,
    pub median_loops: Option<f64>,
    pub p90_loops: Option<f64>,
    pub sessions_with_edits: usize,
    pub verification_omission_count: usize,
    pub verification_omission_rate: Option<f64>,
    pub mean_cache_hit_rate: Option<f64>,
    pub total_collisions: usize,
}

/// Complete batch evaluation report.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EvalBatchReport {
    pub totals: EvalBatchTotals,
    pub collisions: CollisionReport,
    pub sessions: Vec<EvalSessionReport>,
}

/// Filter options for [`run_eval_batch`].
#[derive(Clone, Debug)]
pub struct EvalBatchQuery {
    pub home: PathBuf,
    pub since: Option<f64>,
    pub until: Option<f64>,
    pub runtime: Option<String>,
    pub cwd: Option<String>,
    pub include_ignored: bool,
    pub root: Option<PathBuf>,
    pub limit: Option<usize>,
    pub collision_window_secs: f64,
}

impl EvalBatchQuery {
    pub fn new(home: PathBuf) -> Self {
        Self {
            home,
            since: None,
            until: None,
            runtime: None,
            cwd: None,
            include_ignored: false,
            root: None,
            limit: None,
            collision_window_secs: DEFAULT_COLLISION_WINDOW_SECS,
        }
    }
}

/// Convert a serialized `seshkit.activity/v1` snapshot into [`EvalSessionInput`].
pub fn session_input_from_activity(
    session_ref: &str,
    runtime: &str,
    id: &str,
    cwd: &str,
    activity: &Value,
) -> EvalSessionInput {
    let mut events = Vec::new();
    let mut terminal_status: Option<String> = None;
    let mut terminal_error_kind: Option<String> = None;

    if let Some(arr) = activity.get("events").and_then(Value::as_array) {
        for (idx, ev) in arr.iter().enumerate() {
            let seq = ev
                .get("seq")
                .and_then(Value::as_u64)
                .and_then(|s| usize::try_from(s).ok())
                .unwrap_or(idx + 1);
            let kind = ev
                .get("type")
                .or_else(|| ev.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let usage = ev.get("usage");
            let result = ev.get("result");
            let error = ev.get("error");
            let interaction = ev.get("interaction");
            let terminal = ev.get("terminal");
            let ev_term_status = terminal
                .and_then(|t| t.get("status"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let ev_term_err_kind = terminal
                .and_then(|t| {
                    t.get("error_kind")
                        .or_else(|| t.get("error").and_then(|e| e.get("kind")))
                })
                .and_then(Value::as_str)
                .map(str::to_string);
            if let Some(ref ts) = ev_term_status {
                terminal_status = Some(ts.clone());
                terminal_error_kind = ev_term_err_kind.clone();
            }
            let media_types = ev
                .get("media_types")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let ev_model = ev
                .get("model")
                .and_then(Value::as_str)
                .or_else(|| usage.and_then(|u| u.get("model")).and_then(Value::as_str))
                .map(str::to_string);

            events.push(EvalEvent {
                seq,
                kind,
                ts: ev
                    .get("ts")
                    .and_then(Value::as_f64)
                    .filter(|t| t.is_finite()),
                origin: ev.get("origin").and_then(Value::as_str).map(str::to_string),
                turn_id: ev
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                message_id: ev
                    .get("message_id")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                text: ev.get("text").and_then(Value::as_str).map(str::to_string),
                name: ev.get("name").and_then(Value::as_str).map(str::to_string),
                call_id: ev
                    .get("call_id")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                raw_input: ev.get("raw_input").cloned(),
                raw_output: ev.get("raw_output").cloned(),
                result_status: result
                    .and_then(|r| r.get("status"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                error_kind: error
                    .and_then(|e| e.get("kind"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                error_message: error
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                input_tokens: usage.and_then(|u| usage::int_of(u.get("input_tokens"))),
                output_tokens: usage.and_then(|u| usage::int_of(u.get("output_tokens"))),
                cache_read_tokens: usage.and_then(|u| usage::int_of(u.get("cache_read_tokens"))),
                cache_write_tokens: usage.and_then(|u| usage::int_of(u.get("cache_write_tokens"))),
                reasoning_tokens: usage.and_then(|u| {
                    usage::int_of(u.get("reasoning_tokens"))
                        .or_else(|| usage::int_of(u.get("thinking_tokens")))
                }),
                model: ev_model,
                reasoning_effort: ev
                    .get("reasoning_effort")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                media_count: ev
                    .get("media_count")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok()),
                media_types,
                interaction_purpose: interaction
                    .and_then(|i| i.get("purpose"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                interaction_resolution: interaction
                    .and_then(|i| i.get("resolution"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                terminal_status: ev_term_status,
                terminal_error_kind: ev_term_err_kind,
            });
        }
    }

    let mut turns = Vec::new();
    if let Some(arr) = activity.get("turns").and_then(Value::as_array) {
        for t in arr {
            let outcome = t.get("outcome");
            let status = outcome
                .and_then(|o| o.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let err_kind = outcome
                .and_then(|o| {
                    o.get("error_kind")
                        .or_else(|| o.get("error").and_then(|e| e.get("kind")))
                })
                .and_then(Value::as_str)
                .map(str::to_string);
            turns.push(EvalTurn {
                turn_id: t.get("turn_id").and_then(Value::as_str).map(str::to_string),
                start_seq: t.get("start_seq").and_then(Value::as_u64).unwrap_or(0) as usize,
                end_seq: t.get("end_seq").and_then(Value::as_u64).unwrap_or(0) as usize,
                status,
                error_kind: err_kind,
                model: t.get("model").and_then(Value::as_str).map(str::to_string),
                reasoning_effort: t
                    .get("reasoning_effort")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            });
        }
    }

    if let Some(last_turn) = turns.last() {
        if last_turn.status != "unknown" {
            terminal_status = Some(last_turn.status.clone());
            terminal_error_kind = last_turn.error_kind.clone().or(terminal_error_kind);
        }
    }

    let model_context_window = activity
        .get("config")
        .and_then(|c| c.get("context_window"))
        .and_then(Value::as_u64)
        .filter(|&w| w > 0);

    EvalSessionInput {
        session_ref: session_ref.to_string(),
        runtime: runtime.to_string(),
        id: id.to_string(),
        cwd: cwd.to_string(),
        events,
        turns,
        model_context_window,
        loop_count: None,
        terminal_status,
        terminal_error_kind,
        usage_records: None,
    }
}

fn is_clean_human_turn(ev: &EvalEvent) -> bool {
    if ev.kind != "user_message" {
        return false;
    }
    match ev.origin.as_deref() {
        Some("human") => true,
        Some(o) if NON_HUMAN_ORIGINS.contains(&o) => false,
        _ => false,
    }
}

fn is_error_result(ev: &EvalEvent) -> bool {
    if ev.kind != "tool_result" {
        return false;
    }
    matches!(
        ev.result_status.as_deref(),
        Some("error" | "denied" | "timeout")
    ) || ev.error_kind.is_some()
}

fn is_ok_result(ev: &EvalEvent) -> bool {
    ev.kind == "tool_result" && ev.result_status.as_deref() == Some("ok") && ev.error_kind.is_none()
}

fn canonical_tool_kind(name: &str) -> &'static str {
    let lower = name.trim().to_ascii_lowercase();
    let bare = lower.rsplit(':').next().unwrap_or(lower.as_str());
    match bare {
        "bash" | "sh" | "zsh" | "shell" | "run_command" | "exec_command" | "execute_command"
        | "terminal" | "command" | "powershell" | "cmd" | "run_shell_command" => "shell_command",
        "read" | "read_file" | "view_file" | "open_file" | "view_file_outline"
        | "view_code_item" | "cat" | "view_image" => "file_read",
        "edit"
        | "edit_file"
        | "str_replace"
        | "str_replace_editor"
        | "replace_file_content"
        | "multi_replace_file_content"
        | "apply_patch"
        | "patch"
        | "code_action"
        | "notebookedit" => "file_edit",
        "write" | "write_file" | "write_to_file" | "create_file" | "save_file" => "file_write",
        "grep" | "grep_search" | "rg" | "glob" | "find" | "find_by_name" | "list_dir"
        | "list_directory" | "ls" | "search" | "code_search" => "code_search",
        "web_search" | "search_web" | "web_fetch" | "fetch_url" | "read_url_content" => "web",
        "skill" => "skill",
        _ if lower.starts_with("mcp__") || lower.starts_with("mcp_") || bare == "call_mcp_tool" => {
            "mcp"
        }
        "task" | "invoke_subagent" | "subagent" | "spawn_agent" => "subagent",
        "ask_user" | "ask_user_question" | "question" => "question",
        _ => "other",
    }
}

fn is_edit_kind(kind: &str) -> bool {
    matches!(kind, "file_edit" | "file_write")
}

fn extract_command_text(raw_input: Option<&Value>) -> String {
    let Some(val) = raw_input else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    for key in ["command", "CommandLine", "cmd", "script"] {
        if let Some(s) = val.get(key).and_then(Value::as_str) {
            return s.to_string();
        }
        if let Some(arr) = val.get(key).and_then(Value::as_array) {
            let parts: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
            if !parts.is_empty() {
                return parts.join(" ");
            }
        }
    }
    String::new()
}

fn extract_file_path(raw_input: Option<&Value>) -> Option<String> {
    let val = raw_input?;
    for key in [
        "file_path",
        "path",
        "AbsolutePath",
        "TargetFile",
        "file",
        "notebook_path",
        "filePath",
    ] {
        if let Some(s) = val.get(key).and_then(Value::as_str) {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn is_verification_command(cmd: &str) -> bool {
    if cmd.is_empty() {
        return false;
    }
    let lower = cmd.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "cargo test",
        "cargo check",
        "cargo build",
        "cargo clippy",
        "pytest",
        "unittest",
        "go test",
        "go build",
        "go vet",
        "npm test",
        "npm run test",
        "npm run build",
        "npm run lint",
        "pnpm test",
        "pnpm build",
        "pnpm lint",
        "yarn test",
        "jest",
        "vitest",
        "playwright",
        "xcodebuild",
        "swift test",
        "swift build",
        "tsc",
        "eslint",
        "ruff",
        "mypy",
        "rspec",
        "make test",
        "make check",
        "verify",
        "e2e",
        "screenshot",
        "screencapture",
        "agent-browser",
    ];
    PATTERNS.iter().any(|p| lower.contains(p))
}

fn is_visual_or_ui_check(name: &str, raw_input: Option<&Value>) -> bool {
    let lower_name = name.to_ascii_lowercase();
    if lower_name.contains("screenshot")
        || lower_name.contains("screen_capture")
        || lower_name.contains("browser")
    {
        return true;
    }
    let cmd = extract_command_text(raw_input).to_ascii_lowercase();
    if cmd.contains("screenshot")
        || cmd.contains("screencapture")
        || cmd.contains("playwright")
        || cmd.contains("agent-browser")
    {
        return true;
    }
    if lower_name == "view_image" || lower_name == "read_file" {
        if let Some(p) = extract_file_path(raw_input) {
            let pl = p.to_ascii_lowercase();
            if (pl.ends_with(".png")
                || pl.ends_with(".jpg")
                || pl.ends_with(".jpeg")
                || pl.ends_with(".webp"))
                && (pl.contains("screenshot")
                    || pl.contains("capture")
                    || pl.contains("verify")
                    || pl.contains("e2e"))
            {
                return true;
            }
        }
    }
    false
}

fn is_verify_tool_call(name: &str, canonical: &str, raw_input: Option<&Value>) -> bool {
    if is_visual_or_ui_check(name, raw_input) {
        return true;
    }
    canonical == "shell_command" && is_verification_command(&extract_command_text(raw_input))
}

fn canonicalize_json(val: &Value, out: &mut String) {
    match val {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            if let Ok(encoded) = serde_json::to_string(s) {
                out.push_str(&encoded);
            }
        }
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonicalize_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map
                .keys()
                .filter(|k| !VOLATILE_ARG_KEYS.contains(&k.as_str()))
                .collect();
            keys.sort();
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if let Ok(encoded) = serde_json::to_string(k) {
                    out.push_str(&encoded);
                }
                out.push(':');
                canonicalize_json(&map[*k], out);
            }
            out.push('}');
        }
    }
}

fn args_hash(raw_input: Option<&Value>) -> String {
    let mut canonical = String::new();
    match raw_input {
        Some(v) => canonicalize_json(v, &mut canonical),
        None => canonical.push_str("null"),
    }
    // FNV-1a 64-bit deterministic hash (stable across Rust releases & platforms).
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in canonical.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn event_token_sum(ev: &EvalEvent) -> Option<i64> {
    let parts = [ev.input_tokens, ev.output_tokens];
    let present: Vec<i64> = parts.iter().flatten().copied().collect();
    if !present.is_empty() {
        return Some(present.iter().sum());
    }
    let fallback: Vec<i64> = [
        ev.cache_read_tokens,
        ev.cache_write_tokens,
        ev.reasoning_tokens,
    ]
    .iter()
    .flatten()
    .copied()
    .collect();
    (!fallback.is_empty()).then(|| fallback.iter().sum())
}

fn ms_diff(start: Option<f64>, end: Option<f64>) -> Option<f64> {
    let (Some(s), Some(e)) = (start, end) else {
        return None;
    };
    if !s.is_finite() || !e.is_finite() || e < s {
        return None;
    }
    Some((e - s) * 1000.0)
}

fn median_usize(values: &[usize]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        Some(sorted[mid] as f64)
    } else {
        Some((sorted[mid - 1] + sorted[mid]) as f64 / 2.0)
    }
}

fn percentile_u64(values: &[u64], pct: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    if sorted.len() == 1 {
        return Some(sorted[0] as f64);
    }
    let pos = pct.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    let frac = pos - lo as f64;
    Some(sorted[lo] as f64 + (sorted[hi] as f64 - sorted[lo] as f64) * frac)
}

/// Compute adjacent pre/post-intervention windows for every real human turn `k >= 2`.
pub fn compute_intervention_windows(events: &[EvalEvent], cwd: &str) -> InterventionSummary {
    let raw_user_turns = events.iter().filter(|e| e.kind == "user_message").count();
    let human_positions: Vec<usize> = events
        .iter()
        .enumerate()
        .filter(|(_, e)| is_clean_human_turn(e))
        .map(|(i, _)| i)
        .collect();
    let clean_human_turns = human_positions.len();
    let filtered_non_human_turns = raw_user_turns.saturating_sub(clean_human_turns);
    let media_attached_human_turns = human_positions
        .iter()
        .filter(|&&idx| {
            let e = &events[idx];
            e.media_count.unwrap_or(0) > 0 || !e.media_types.is_empty()
        })
        .count();

    let first_ts = events.iter().find_map(|e| e.ts.filter(|t| t.is_finite()));
    let mut windows = Vec::new();

    for h_idx in 1..human_positions.len() {
        let cur_pos = human_positions[h_idx];
        let prev_pos = human_positions[h_idx - 1];
        let next_pos = human_positions
            .get(h_idx + 1)
            .copied()
            .unwrap_or(events.len());
        let cur = &events[cur_pos];
        let prev = &events[prev_pos];

        let mut tool_calls_before = 0usize;
        let mut edited_paths: BTreeSet<String> = BTreeSet::new();
        let mut unnamed_edits = 0usize;
        let mut errors_before = 0usize;
        let mut tokens_sum = 0i64;
        let mut saw_tokens = false;
        let mut unrecovered_error_open = false;

        for ev in &events[..cur_pos] {
            if let Some(t) = event_token_sum(ev) {
                tokens_sum += t;
                saw_tokens = true;
            }
            if ev.kind == "tool_call" {
                tool_calls_before += 1;
                let canonical = canonical_tool_kind(ev.name.as_deref().unwrap_or(""));
                if is_edit_kind(canonical) {
                    if let Some(raw_path) = extract_file_path(ev.raw_input.as_ref()) {
                        let norm = normalize_absolute_path(&raw_path, cwd).unwrap_or(raw_path);
                        edited_paths.insert(norm);
                    } else {
                        unnamed_edits += 1;
                    }
                }
            } else if is_error_result(ev) {
                errors_before += 1;
                unrecovered_error_open = true;
            } else if is_ok_result(ev) {
                unrecovered_error_open = false;
            }
        }

        let mut tool_calls_since_prev_turn = 0usize;
        let mut errors_since_prev_turn = 0usize;
        for ev in &events[(prev_pos + 1)..cur_pos] {
            if ev.kind == "tool_call" {
                tool_calls_since_prev_turn += 1;
            } else if is_error_result(ev) {
                errors_since_prev_turn += 1;
            }
        }

        let mut first_action_ts: Option<f64> = None;
        let mut edited_files_after = false;
        let mut tool_calls_after = 0usize;
        let mut saw_ok_after = false;
        for ev in &events[(cur_pos + 1)..next_pos] {
            if first_action_ts.is_none()
                && matches!(ev.kind.as_str(), "tool_call" | "assistant_message")
            {
                first_action_ts = ev.ts.filter(|t| t.is_finite());
            }
            if ev.kind == "tool_call" {
                tool_calls_after += 1;
                let canonical = canonical_tool_kind(ev.name.as_deref().unwrap_or(""));
                if is_edit_kind(canonical) {
                    edited_files_after = true;
                }
            } else if is_ok_result(ev) {
                saw_ok_after = true;
            }
        }

        let edited_file_count_before = edited_paths.len() + unnamed_edits;
        windows.push(InterventionWindow {
            turn_index: h_idx + 1,
            seq: cur.seq,
            ts: cur.ts,
            prev_human_seq: prev.seq,
            prev_human_ts: prev.ts,
            pre: PreInterventionWindow {
                elapsed_since_start_ms: ms_diff(first_ts, cur.ts),
                elapsed_since_prev_turn_ms: ms_diff(prev.ts, cur.ts),
                tool_calls_before,
                edited_files_before: edited_file_count_before > 0,
                edited_file_count_before,
                errors_before,
                tokens_before: saw_tokens.then_some(tokens_sum),
                tool_calls_since_prev_turn,
                errors_since_prev_turn,
            },
            post: PostInterventionWindow {
                time_to_first_action_ms: ms_diff(cur.ts, first_action_ts),
                edited_files_after,
                tool_calls_after,
                recovered_previous_error: (unrecovered_error_open || errors_since_prev_turn > 0)
                    && saw_ok_after,
                further_human_interventions_remaining: human_positions.len() - 1 - h_idx,
            },
        });
    }

    InterventionSummary {
        raw_user_turns,
        clean_human_turns,
        filtered_non_human_turns,
        media_attached_human_turns,
        windows,
    }
}

/// Compute deterministic trajectory health diagnostics for one session.
pub fn compute_trajectory_health(events: &[EvalEvent]) -> TrajectoryHealth {
    let mut prev_sig: Option<(String, String)> = None;
    let mut cur_streak = 0usize;
    let mut max_identical_tool_streak = 0usize;
    let mut seen_sigs: BTreeSet<(String, String)> = BTreeSet::new();
    let mut identical_repeat_calls = 0usize;

    let mut cur_err_streak = 0usize;
    let mut max_consecutive_tool_errors = 0usize;
    let mut result_ordinal = 0usize;
    let mut open_error_ordinals: Vec<usize> = Vec::new();
    let mut recovery_distances: Vec<usize> = Vec::new();

    let mut explore = 0usize;
    let mut implement = 0usize;
    let mut verify = 0usize;
    let mut other = 0usize;

    let mut saw_verify = false;
    let mut post_verification_edits = 0usize;
    let mut last_edit_idx: Option<usize> = None;
    let mut last_shell_or_verify_idx: Option<usize> = None;

    let mut entered_implement = false;
    let mut post_impl_explore_run = 0usize;
    let mut backtracking_count = 0usize;

    for (idx, ev) in events.iter().enumerate() {
        if ev.kind == "tool_call" {
            let name = ev.name.as_deref().unwrap_or("");
            let canonical = canonical_tool_kind(name);
            let sig = (name.to_string(), args_hash(ev.raw_input.as_ref()));
            if prev_sig.as_ref() == Some(&sig) {
                cur_streak += 1;
            } else {
                cur_streak = 1;
                prev_sig = Some(sig.clone());
            }
            max_identical_tool_streak = max_identical_tool_streak.max(cur_streak);
            if !seen_sigs.insert(sig) {
                identical_repeat_calls += 1;
            }

            let is_verify = is_verify_tool_call(name, canonical, ev.raw_input.as_ref());
            if is_verify {
                verify += 1;
                saw_verify = true;
                last_shell_or_verify_idx = Some(idx);
                if post_impl_explore_run >= 3 {
                    backtracking_count += 1;
                }
                post_impl_explore_run = 0;
            } else if matches!(canonical, "file_read" | "code_search") {
                explore += 1;
                if entered_implement {
                    post_impl_explore_run += 1;
                }
            } else if is_edit_kind(canonical) {
                implement += 1;
                entered_implement = true;
                if saw_verify {
                    post_verification_edits += 1;
                }
                last_edit_idx = Some(idx);
                if post_impl_explore_run >= 3 {
                    backtracking_count += 1;
                }
                post_impl_explore_run = 0;
            } else {
                other += 1;
                if canonical == "shell_command" {
                    last_shell_or_verify_idx = Some(idx);
                }
                if post_impl_explore_run >= 3 {
                    backtracking_count += 1;
                }
                post_impl_explore_run = 0;
            }
        } else if ev.kind == "tool_result" {
            result_ordinal += 1;
            if is_error_result(ev) {
                cur_err_streak += 1;
                max_consecutive_tool_errors = max_consecutive_tool_errors.max(cur_err_streak);
                open_error_ordinals.push(result_ordinal);
            } else if is_ok_result(ev) {
                cur_err_streak = 0;
                for err_ord in open_error_ordinals.drain(..) {
                    recovery_distances.push(result_ordinal.saturating_sub(err_ord));
                }
            } else {
                cur_err_streak = 0;
            }
        }
    }
    if post_impl_explore_run >= 3 {
        backtracking_count += 1;
    }

    let total_calls = explore + implement + verify + other;
    let ratio = |n: usize| (total_calls > 0).then(|| n as f64 / total_calls as f64);
    let verification_omission = match last_edit_idx {
        Some(edit_i) => !last_shell_or_verify_idx.is_some_and(|v_i| v_i > edit_i),
        None => false,
    };

    // Verbosity metrics grouped by turn_id when present, else human/turn_start segments.
    let mut turn_chars: Vec<usize> = Vec::new();
    let mut text_only_assistant_turns = 0usize;
    let mut assistant_message_count = 0usize;
    let mut total_assistant_chars = 0usize;
    let mut total_thinking_chars = 0usize;

    let mut cur_has_turn = false;
    let mut cur_key: Option<String> = None;
    let mut cur_chars = 0usize;
    let mut cur_tools = 0usize;
    let mut cur_has_assistant = false;

    let flush_turn = |has_assistant: &mut bool,
                      chars: &mut usize,
                      tools: &mut usize,
                      turn_chars: &mut Vec<usize>,
                      text_only: &mut usize| {
        if *has_assistant || *tools > 0 {
            turn_chars.push(*chars);
            if *chars > 0 && *tools == 0 {
                *text_only += 1;
            }
        }
        *has_assistant = false;
        *chars = 0;
        *tools = 0;
    };

    for ev in events {
        if ev.kind == "thinking" {
            total_thinking_chars += ev.text.as_deref().map_or(0, |t| t.chars().count());
            continue;
        }
        if ev.kind == "turn_start" || is_clean_human_turn(ev) {
            flush_turn(
                &mut cur_has_assistant,
                &mut cur_chars,
                &mut cur_tools,
                &mut turn_chars,
                &mut text_only_assistant_turns,
            );
            cur_has_turn = true;
            cur_key = ev.turn_id.clone();
            continue;
        }
        if let Some(ref tid) = ev.turn_id {
            if cur_has_turn && cur_key.as_deref() != Some(tid.as_str()) {
                flush_turn(
                    &mut cur_has_assistant,
                    &mut cur_chars,
                    &mut cur_tools,
                    &mut turn_chars,
                    &mut text_only_assistant_turns,
                );
                cur_key = Some(tid.clone());
            } else if !cur_has_turn {
                cur_has_turn = true;
                cur_key = Some(tid.clone());
            }
        }
        if ev.kind == "assistant_message" {
            assistant_message_count += 1;
            let len = ev.text.as_deref().map_or(0, |t| t.chars().count());
            total_assistant_chars += len;
            cur_chars += len;
            cur_has_assistant = true;
        } else if ev.kind == "tool_call" {
            cur_tools += 1;
        }
    }
    flush_turn(
        &mut cur_has_assistant,
        &mut cur_chars,
        &mut cur_tools,
        &mut turn_chars,
        &mut text_only_assistant_turns,
    );

    let thinking_to_visible_ratio = (total_assistant_chars > 0)
        .then(|| total_thinking_chars as f64 / total_assistant_chars as f64);

    TrajectoryHealth {
        max_identical_tool_streak,
        identical_repeat_calls,
        max_consecutive_tool_errors,
        error_recovery_chains: recovery_distances.len(),
        median_error_recovery_calls: median_usize(&recovery_distances),
        phase_breakdown: PhaseBreakdown {
            explore,
            implement,
            verify,
            other,
            total: total_calls,
            explore_ratio: ratio(explore),
            implement_ratio: ratio(implement),
            verify_ratio: ratio(verify),
            other_ratio: ratio(other),
        },
        post_verification_edits,
        verification_omission,
        backtracking_count,
        verbosity_metrics: VerbosityMetrics {
            assistant_turns: turn_chars.len(),
            assistant_message_count,
            total_assistant_chars,
            median_assistant_chars: median_usize(&turn_chars),
            total_thinking_chars,
            thinking_to_visible_ratio,
            text_only_assistant_turns,
        },
    }
}

/// Compute tail integrity and verification evidence ladder for one session.
pub fn compute_tail_integrity(input: &EvalSessionInput) -> TailIntegrity {
    let events = &input.events;
    let mut result_by_call_id: BTreeMap<&str, &EvalEvent> = BTreeMap::new();
    for ev in events {
        if ev.kind == "tool_result" {
            if let Some(ref cid) = ev.call_id {
                if !cid.is_empty() {
                    result_by_call_id.insert(cid.as_str(), ev);
                }
            }
        }
    }

    let mut open_tool_calls = Vec::new();
    let mut call_name_by_id: BTreeMap<&str, &str> = BTreeMap::new();
    let mut edit_count = 0usize;
    let mut last_edit_idx: Option<usize> = None;
    let mut has_command_verification = false;
    let mut has_visual_or_ui_check = false;
    let mut verify_calls: Vec<(usize, Option<&str>)> = Vec::new();
    let mut last_substantive_human_turn_seq: Option<usize> = None;
    let mut last_substantive_human_ts: Option<f64> = None;
    let mut last_ok_result_idx: Option<usize> = None;
    let mut unrecovered_errors = Vec::new();

    for (idx, ev) in events.iter().enumerate() {
        if is_clean_human_turn(ev) {
            last_substantive_human_turn_seq = Some(ev.seq);
            last_substantive_human_ts = ev.ts;
        }
        if ev.kind == "tool_call" {
            let name = ev.name.as_deref().unwrap_or("");
            let canonical = canonical_tool_kind(name);
            if let Some(ref cid) = ev.call_id {
                if !cid.is_empty() {
                    call_name_by_id.insert(cid.as_str(), name);
                    if !result_by_call_id.contains_key(cid.as_str()) {
                        open_tool_calls.push(OpenToolCall {
                            call_id: cid.clone(),
                            name: name.to_string(),
                            canonical_kind: canonical.to_string(),
                            seq: ev.seq,
                            ts: ev.ts,
                        });
                    }
                }
            }
            if is_edit_kind(canonical) {
                edit_count += 1;
                last_edit_idx = Some(idx);
            }
            let is_cmd_verify = canonical == "shell_command"
                && is_verification_command(&extract_command_text(ev.raw_input.as_ref()));
            if is_cmd_verify {
                has_command_verification = true;
                verify_calls.push((idx, ev.call_id.as_deref()));
            }
            if is_visual_or_ui_check(name, ev.raw_input.as_ref()) {
                has_visual_or_ui_check = true;
                if !is_cmd_verify {
                    verify_calls.push((idx, ev.call_id.as_deref()));
                }
            }
        } else if is_ok_result(ev) {
            last_ok_result_idx = Some(idx);
        }
    }

    // Any error occurring after the last ok tool result is unrecovered.
    for (idx, ev) in events.iter().enumerate() {
        let is_err = is_error_result(ev) || (ev.kind != "tool_result" && ev.error_kind.is_some());
        if !is_err {
            continue;
        }
        if last_ok_result_idx.is_some_and(|ok_i| idx < ok_i) {
            continue;
        }
        let name = ev.name.clone().or_else(|| {
            ev.call_id
                .as_deref()
                .and_then(|cid| call_name_by_id.get(cid).copied().map(str::to_string))
        });
        unrecovered_errors.push(UnrecoveredError {
            seq: ev.seq,
            ts: ev.ts,
            call_id: ev.call_id.clone(),
            name,
            error_kind: ev.error_kind.clone(),
            message: ev.error_message.clone(),
        });
    }

    let has_passing_verification_after_last_edit = match last_edit_idx {
        Some(edit_i) => verify_calls.iter().any(|&(v_i, cid)| {
            v_i > edit_i
                && cid
                    .and_then(|id| result_by_call_id.get(id))
                    .is_some_and(|r| is_ok_result(r))
        }),
        None => false,
    };

    let terminal_status = input
        .terminal_status
        .clone()
        .or_else(|| input.turns.last().map(|t| t.status.clone()))
        .or_else(|| events.iter().rev().find_map(|e| e.terminal_status.clone()))
        .unwrap_or_else(|| "unknown".to_string());
    let terminal_error_kind = input
        .terminal_error_kind
        .clone()
        .or_else(|| input.turns.last().and_then(|t| t.error_kind.clone()))
        .or_else(|| {
            events
                .iter()
                .rev()
                .find_map(|e| e.terminal_error_kind.clone())
        });

    TailIntegrity {
        open_tool_calls,
        unrecovered_errors,
        evidence_ladder: EvidenceLadder {
            has_edits: edit_count > 0,
            edit_count,
            has_command_verification,
            has_passing_verification_after_last_edit,
            has_visual_or_ui_check,
            terminal_status,
            terminal_error_kind,
        },
        last_substantive_human_turn_seq,
        last_substantive_human_ts,
    }
}

fn records_from_eval_events(events: &[EvalEvent]) -> Vec<Record> {
    let mut records = Vec::new();
    for ev in events {
        let has_usage = ev.input_tokens.is_some()
            || ev.output_tokens.is_some()
            || ev.cache_read_tokens.is_some()
            || ev.cache_write_tokens.is_some()
            || ev.reasoning_tokens.is_some();
        if !has_usage {
            continue;
        }
        let cache_read = ev.cache_read_tokens;
        let cache_write = ev.cache_write_tokens;
        // Activity snapshots already store normalized totals or uncached input;
        // keep input_total directly when present and derive hit rate from cache_read/input_total.
        let input_total = ev.input_tokens;
        let input_uncached = match (input_total, cache_read, cache_write) {
            (Some(it), cr, cw) if it >= cr.unwrap_or(0) + cw.unwrap_or(0) => {
                Some(it - cr.unwrap_or(0) - cw.unwrap_or(0))
            }
            _ => None,
        };
        let total = match (input_total, ev.output_tokens) {
            (Some(i), Some(o)) => Some(i + o),
            _ => None,
        };
        let index = records.len();
        records.push(Record {
            standing: Standing::Firm,
            scope: Scope::Message,
            counter: Counter::Absolute,
            turn_id: ev.turn_id.clone(),
            counter_name: None,
            normalized: Normalized {
                input_total,
                input_uncached,
                cache_read,
                cache_write,
                output_total: ev.output_tokens,
                reasoning: ev.reasoning_tokens,
                total,
                reported_total: None,
                cost: None,
            },
            model: ev.model.clone(),
            ts: ev.ts.filter(|t| t.is_finite()),
            index,
            observation_indices: vec![index],
        });
    }
    records
}

fn compaction_markers_from_events(events: &[EvalEvent]) -> Vec<CompactionMarker> {
    events
        .iter()
        .filter(|e| e.kind == "compaction")
        .map(|e| CompactionMarker::at_seq_ts(e.seq, e.ts))
        .collect()
}

fn write_events_from_session(input: &EvalSessionInput) -> Vec<FileWriteEvent> {
    let mut out = Vec::new();
    for ev in &input.events {
        if ev.kind != "tool_call" {
            continue;
        }
        let Some(ts) = ev.ts.filter(|t| t.is_finite()) else {
            continue;
        };
        let canonical = canonical_tool_kind(ev.name.as_deref().unwrap_or(""));
        if !is_edit_kind(canonical) {
            continue;
        }
        let Some(path) = extract_file_path(ev.raw_input.as_ref()) else {
            continue;
        };
        out.push(FileWriteEvent {
            session_ref: input.session_ref.clone(),
            runtime: input.runtime.clone(),
            cwd: input.cwd.clone(),
            path,
            ts,
        });
    }
    out
}

fn evaluate_one(input: &EvalSessionInput) -> EvalSessionReport {
    let compactions = compaction_markers_from_events(&input.events);
    let owned_records;
    let records = match input.usage_records.as_deref() {
        Some(r) => r,
        None => {
            owned_records = records_from_eval_events(&input.events);
            &owned_records
        }
    };
    let context_space = compute_context_space(records, input.model_context_window, &compactions);
    let interventions = compute_intervention_windows(&input.events, &input.cwd);
    let trajectory_health = compute_trajectory_health(&input.events);
    let tail_integrity = compute_tail_integrity(input);
    let write_events = write_events_from_session(input);

    let mut model_set = BTreeSet::new();
    for ev in &input.events {
        if let Some(ref m) = ev.model {
            if !m.trim().is_empty() {
                model_set.insert(m.clone());
            }
        }
    }
    for r in records {
        if let Some(ref m) = r.model {
            if !m.trim().is_empty() {
                model_set.insert(m.clone());
            }
        }
    }

    EvalSessionReport {
        session_ref: input.session_ref.clone(),
        runtime: input.runtime.clone(),
        id: input.id.clone(),
        cwd: input.cwd.clone(),
        models: model_set.into_iter().collect(),
        loop_count: input.loop_count,
        context_space,
        interventions,
        trajectory_health,
        tail_integrity,
        write_events,
    }
}

/// Evaluate a slice of pre-loaded sessions in parallel using Rayon and compute
/// cross-session concurrent file write collisions plus aggregate totals.
pub fn evaluate_sessions(
    sessions: &[EvalSessionInput],
    collision_window_secs: f64,
) -> EvalBatchReport {
    let per_session: Vec<EvalSessionReport> = sessions.par_iter().map(evaluate_one).collect();

    let all_writes: Vec<FileWriteEvent> = per_session
        .iter()
        .flat_map(|s| s.write_events.iter().cloned())
        .collect();
    let collisions = detect_concurrent_collisions(&all_writes, collision_window_secs);

    let mut by_runtime: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_model: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_terminal_status: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_error_kind: BTreeMap<String, usize> = BTreeMap::new();
    let mut loop_counts: Vec<u64> = Vec::new();
    let mut sessions_with_edits = 0usize;
    let mut verification_omission_count = 0usize;
    let mut cache_hit_rates: Vec<f64> = Vec::new();

    for s in &per_session {
        *by_runtime.entry(s.runtime.clone()).or_insert(0) += 1;
        for m in &s.models {
            *by_model.entry(m.clone()).or_insert(0) += 1;
        }
        *by_terminal_status
            .entry(s.tail_integrity.evidence_ladder.terminal_status.clone())
            .or_insert(0) += 1;
        if let Some(ref ek) = s.tail_integrity.evidence_ladder.terminal_error_kind {
            *by_error_kind.entry(ek.clone()).or_insert(0) += 1;
        }
        if let Some(lc) = s.loop_count {
            loop_counts.push(lc);
        }
        if s.tail_integrity.evidence_ladder.has_edits {
            sessions_with_edits += 1;
            if s.trajectory_health.verification_omission {
                verification_omission_count += 1;
            }
        }
        if let Some(hr) = s.context_space.mean_cache_hit_rate {
            cache_hit_rates.push(hr);
        }
    }

    let totals = EvalBatchTotals {
        session_count: per_session.len(),
        by_runtime,
        by_model,
        by_terminal_status,
        by_error_kind,
        median_loops: percentile_u64(&loop_counts, 0.5),
        p90_loops: percentile_u64(&loop_counts, 0.9),
        sessions_with_edits,
        verification_omission_count,
        verification_omission_rate: (sessions_with_edits > 0)
            .then(|| verification_omission_count as f64 / sessions_with_edits as f64),
        mean_cache_hit_rate: (!cache_hit_rates.is_empty())
            .then(|| cache_hit_rates.iter().sum::<f64>() / cache_hit_rates.len() as f64),
        total_collisions: collisions.collision_count,
    };

    EvalBatchReport {
        totals,
        collisions,
        sessions: per_session,
    }
}

fn load_native_observations(runtime: &str, path: &Path, id: &str) -> Option<Vec<Observation>> {
    match runtime {
        "claude" => claude::read_observations(path),
        "codex" => codex::read_observations(path),
        "pi" => pi::read_observations(path, false),
        "antigravity" => antigravity::read_observations(path),
        "opencode" => opencode::read_observations(path, id).ok(),
        _ => None,
    }
}

/// Discover sessions matching `query`, load activity + native usage records in
/// parallel using Rayon, and compute the complete [`EvalBatchReport`].
pub fn run_eval_batch(query: &EvalBatchQuery) -> EvalBatchReport {
    let base_home = query.root.clone().unwrap_or_else(|| query.home.clone());
    let scan_opts = ScanOptions {
        limit: query.limit.unwrap_or(usize::MAX / 4),
        include_missing_cwd: query.include_ignored,
        home: base_home,
    };
    let cwd_needle = query.cwd.as_deref().map(|s| s.to_ascii_lowercase());
    let rt_filter = query.runtime.as_deref().map(|s| s.to_ascii_lowercase());

    let mut discovered = Vec::new();
    for parser in registered_parsers() {
        let rt_id = parser.id();
        if let Some(ref want) = rt_filter {
            if rt_id != want.as_str() {
                continue;
            }
        }
        let Ok(sessions) = parser.scan_projected(&scan_opts, true) else {
            continue;
        };
        for s in sessions {
            if !query.include_ignored
                && cwd_exclusion(Some(s.cwd.as_str())) == Some("ephemeral_marker")
            {
                continue;
            }
            if let Some(since) = query.since {
                if s.mtime < since {
                    continue;
                }
            }
            if let Some(until) = query.until {
                if s.mtime > until {
                    continue;
                }
            }
            if let Some(ref needle) = cwd_needle {
                if !s.cwd.to_ascii_lowercase().contains(needle) {
                    continue;
                }
            }
            discovered.push(s);
        }
    }

    discovered.sort_by(|a, b| b.mtime.total_cmp(&a.mtime).then_with(|| a.id.cmp(&b.id)));
    if let Some(limit) = query.limit {
        discovered.truncate(limit);
    }

    let inputs: Vec<EvalSessionInput> = discovered
        .par_iter()
        .map(|s| {
            let path = Path::new(&s.path);
            let session_ref = s.key();
            let activity_val = seshkit_core::activity::read_activity(&s.source, &s.id, path)
                .ok()
                .and_then(|snap| serde_json::to_value(snap).ok());
            let mut input = match activity_val {
                Some(ref val) => {
                    let mut inp =
                        session_input_from_activity(&session_ref, &s.source, &s.id, &s.cwd, val);
                    inp.loop_count = s.loop_count;
                    inp
                }
                None => EvalSessionInput {
                    session_ref: session_ref.clone(),
                    runtime: s.source.clone(),
                    id: s.id.clone(),
                    cwd: s.cwd.clone(),
                    loop_count: s.loop_count,
                    terminal_error_kind: s.terminal_error_kind.clone(),
                    ..Default::default()
                },
            };
            if input.model_context_window.is_none() && s.source == "codex" {
                input.model_context_window = extract_codex_context_window(path);
            }
            if let Some(obs) = load_native_observations(&s.source, path, &s.id) {
                if !obs.is_empty() {
                    input.usage_records = Some(usage::reconcile(&obs));
                }
            }
            if input.terminal_error_kind.is_none() {
                input.terminal_error_kind = s.terminal_error_kind.clone();
            }
            input
        })
        .collect();

    evaluate_sessions(&inputs, query.collision_window_secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user_ev(seq: usize, ts: f64, origin: &str, text: &str) -> EvalEvent {
        EvalEvent {
            seq,
            kind: "user_message".into(),
            ts: Some(ts),
            origin: Some(origin.into()),
            text: Some(text.into()),
            ..Default::default()
        }
    }

    fn tool_call(seq: usize, ts: f64, call_id: &str, name: &str, raw_input: Value) -> EvalEvent {
        EvalEvent {
            seq,
            kind: "tool_call".into(),
            ts: Some(ts),
            call_id: Some(call_id.into()),
            name: Some(name.into()),
            raw_input: Some(raw_input),
            ..Default::default()
        }
    }

    fn tool_result(
        seq: usize,
        ts: f64,
        call_id: &str,
        status: &str,
        err_kind: Option<&str>,
    ) -> EvalEvent {
        EvalEvent {
            seq,
            kind: "tool_result".into(),
            ts: Some(ts),
            call_id: Some(call_id.into()),
            result_status: Some(status.into()),
            error_kind: err_kind.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn intervention_windows_filter_non_human_origins_and_track_pre_post() {
        let mut img_turn = user_ev(8, 30.0, "human", "look at this screenshot");
        img_turn.media_count = Some(1);
        img_turn.media_types = vec!["image/png".into()];

        let events = vec![
            user_ev(1, 0.0, "human", "fix bug"),
            tool_call(
                2,
                2.0,
                "c1",
                "edit_file",
                json!({"path": "src/a.rs", "old": "x", "new": "y"}),
            ),
            tool_result(3, 3.0, "c1", "ok", None),
            // Non-human notices must NOT be counted as clean human turns
            user_ev(4, 5.0, "delegation_callback", "worker done"),
            user_ev(5, 6.0, "peer_message", "hey"),
            user_ev(6, 7.0, "handoff_notice", "handed off"),
            user_ev(7, 8.0, "setting_change", "model changed"),
            tool_call(7, 10.0, "c2", "bash", json!({"command": "cargo test"})),
            tool_result(7, 12.0, "c2", "error", Some("tool_error")),
            img_turn,
            tool_call(
                9,
                32.0,
                "c3",
                "edit_file",
                json!({"path": "src/a.rs", "old": "y", "new": "z"}),
            ),
            tool_result(10, 33.0, "c3", "ok", None),
        ];

        let summary = compute_intervention_windows(&events, "/repo");
        assert_eq!(summary.raw_user_turns, 6);
        assert_eq!(summary.clean_human_turns, 2);
        assert_eq!(summary.filtered_non_human_turns, 4);
        assert_eq!(summary.media_attached_human_turns, 1);
        assert_eq!(summary.windows.len(), 1);

        let w = &summary.windows[0];
        assert_eq!(w.turn_index, 2);
        assert_eq!(w.pre.elapsed_since_start_ms, Some(30_000.0));
        assert_eq!(w.pre.elapsed_since_prev_turn_ms, Some(30_000.0));
        assert_eq!(w.pre.tool_calls_before, 2);
        assert!(w.pre.edited_files_before);
        assert_eq!(w.pre.edited_file_count_before, 1);
        assert_eq!(w.pre.errors_before, 1);
        assert_eq!(w.post.time_to_first_action_ms, Some(2_000.0));
        assert!(w.post.edited_files_after);
        assert_eq!(w.post.tool_calls_after, 1);
        assert!(w.post.recovered_previous_error);
        assert_eq!(w.post.further_human_interventions_remaining, 0);
    }

    #[test]
    fn trajectory_health_distinguishes_distinct_edits_and_detects_backtracking_and_omission() {
        let events = vec![
            EvalEvent {
                seq: 1,
                kind: "assistant_message".into(),
                text: Some("Inspecting code".into()),
                ..Default::default()
            },
            EvalEvent {
                seq: 2,
                kind: "thinking".into(),
                text: Some("1234567890".into()),
                ..Default::default()
            },
            // Two identical reads -> streak 2, repeat 1
            tool_call(3, 1.0, "c1", "read_file", json!({"path": "a.rs", "ts": 1})),
            tool_call(4, 2.0, "c2", "read_file", json!({"path": "a.rs", "ts": 2})),
            // Two DISTINCT edits to the same file -> MUST NOT count as identical streak/repeat
            tool_call(
                5,
                3.0,
                "c3",
                "edit_file",
                json!({"path": "a.rs", "new": "v1"}),
            ),
            tool_call(
                6,
                4.0,
                "c4",
                "edit_file",
                json!({"path": "a.rs", "new": "v2"}),
            ),
            // Verify command
            tool_call(
                7,
                5.0,
                "c5",
                "run_command",
                json!({"command": "cargo test"}),
            ),
            tool_result(8, 6.0, "c5", "error", Some("tool_error")),
            tool_result(9, 7.0, "c5b", "error", Some("tool_error")),
            // Backtrack: 3 consecutive explore calls after entering implement
            tool_call(10, 8.0, "c6", "grep_search", json!({"q": "x"})),
            tool_call(11, 9.0, "c7", "read_file", json!({"path": "b.rs"})),
            tool_call(12, 10.0, "c8", "list_dir", json!({"path": "."})),
            // Post-verification edit with NO verification after -> omission = true
            tool_call(
                13,
                11.0,
                "c9",
                "edit_file",
                json!({"path": "a.rs", "new": "v3"}),
            ),
            tool_result(14, 12.0, "c9", "ok", None),
            user_ev(15, 13.0, "human", "thanks"),
            EvalEvent {
                seq: 16,
                kind: "assistant_message".into(),
                text: Some("All done!".into()),
                ..Default::default()
            },
        ];

        let h = compute_trajectory_health(&events);
        assert_eq!(h.max_identical_tool_streak, 2);
        assert_eq!(h.identical_repeat_calls, 1);
        assert_eq!(h.max_consecutive_tool_errors, 2);
        assert_eq!(h.error_recovery_chains, 2);
        assert_eq!(h.median_error_recovery_calls, Some(1.5)); // distances: 2 and 1
        assert_eq!(h.phase_breakdown.explore, 5);
        assert_eq!(h.phase_breakdown.implement, 3);
        assert_eq!(h.phase_breakdown.verify, 1);
        assert_eq!(h.phase_breakdown.other, 0);
        assert_eq!(h.phase_breakdown.total, 9);
        assert_eq!(h.post_verification_edits, 1);
        assert!(h.verification_omission);
        assert_eq!(h.backtracking_count, 1);
        assert_eq!(h.verbosity_metrics.assistant_turns, 2);
        assert_eq!(h.verbosity_metrics.text_only_assistant_turns, 1);
        assert_eq!(h.verbosity_metrics.total_thinking_chars, 10);
        assert_eq!(h.verbosity_metrics.total_assistant_chars, 24);
    }

    #[test]
    fn tail_integrity_tracks_open_calls_unrecovered_errors_and_evidence_ladder() {
        let input = EvalSessionInput {
            session_ref: "claude:s1".into(),
            runtime: "claude".into(),
            id: "s1".into(),
            cwd: "/repo".into(),
            events: vec![
                user_ev(1, 0.0, "human", "ship it"),
                tool_call(2, 1.0, "e1", "write_file", json!({"path": "lib.rs"})),
                tool_result(3, 2.0, "e1", "ok", None),
                tool_call(4, 3.0, "v1", "bash", json!({"command": "cargo test"})),
                tool_result(5, 5.0, "v1", "ok", None),
                tool_call(
                    6,
                    6.0,
                    "u1",
                    "bash",
                    json!({"command": "screencapture out.png"}),
                ),
                // Open tool call (no matching tool_result)
                tool_call(7, 7.0, "err1", "bash", json!({"command": "lint"})),
                tool_result(8, 8.0, "err1", "error", Some("tool_error")),
            ],
            turns: vec![EvalTurn {
                turn_id: Some("t1".into()),
                start_seq: 1,
                end_seq: 8,
                status: "failed".into(),
                error_kind: Some("tool_error".into()),
                ..Default::default()
            }],
            ..Default::default()
        };

        let tail = compute_tail_integrity(&input);
        assert_eq!(tail.open_tool_calls.len(), 1);
        assert_eq!(tail.open_tool_calls[0].call_id, "u1");
        assert_eq!(tail.unrecovered_errors.len(), 1);
        assert_eq!(tail.unrecovered_errors[0].call_id.as_deref(), Some("err1"));
        assert!(tail.evidence_ladder.has_edits);
        assert_eq!(tail.evidence_ladder.edit_count, 1);
        assert!(tail.evidence_ladder.has_command_verification);
        assert!(
            tail.evidence_ladder
                .has_passing_verification_after_last_edit
        );
        assert!(tail.evidence_ladder.has_visual_or_ui_check);
        assert_eq!(tail.evidence_ladder.terminal_status, "failed");
        assert_eq!(
            tail.evidence_ladder.terminal_error_kind.as_deref(),
            Some("tool_error")
        );
        assert_eq!(tail.last_substantive_human_turn_seq, Some(1));
        assert_eq!(tail.last_substantive_human_ts, Some(0.0));
    }

    #[test]
    fn activity_converter_and_parallel_batch_rollup_with_collisions() {
        let act1 = json!({
            "schema": "seshkit.activity/v1",
            "events": [
                {"seq": 1, "type": "user_message", "ts": 100.0, "origin": "human", "text": "edit"},
                {"seq": 2, "type": "tool_call", "ts": 101.0, "name": "edit_file", "call_id": "c1", "raw_input": {"path": "src/shared.rs", "old": "a", "new": "b"}, "usage": {"input_tokens": 10000, "cache_read_tokens": 8000, "output_tokens": 200, "model": "claude-a"}},
                {"seq": 3, "type": "tool_result", "ts": 102.0, "call_id": "c1", "result": {"status": "ok"}},
                {"seq": 4, "type": "compaction", "ts": 105.0, "text": "compacted"}
            ],
            "turns": [
                {"turn_id": "t1", "start_seq": 1, "end_seq": 4, "outcome": {"status": "completed"}}
            ]
        });
        let act2 = json!({
            "schema": "seshkit.activity/v1",
            "events": [
                {"seq": 1, "type": "user_message", "ts": 200.0, "origin": "human", "text": "also edit"},
                {"seq": 2, "type": "tool_call", "ts": 201.0, "name": "write_file", "call_id": "c2", "raw_input": {"path": "/repo/src/shared.rs"}, "usage": {"input_tokens": 20000, "cache_read_tokens": 10000, "output_tokens": 300, "model": "gpt-b"}},
                {"seq": 3, "type": "tool_result", "ts": 202.0, "call_id": "c2", "result": {"status": "ok"}},
                {"seq": 4, "type": "tool_call", "ts": 203.0, "name": "bash", "call_id": "c3", "raw_input": {"command": "cargo test"}},
                {"seq": 5, "type": "tool_result", "ts": 205.0, "call_id": "c3", "result": {"status": "ok"}}
            ],
            "turns": [
                {"turn_id": "t1", "start_seq": 1, "end_seq": 5, "outcome": {"status": "completed"}}
            ]
        });

        let mut s1 = session_input_from_activity("claude:1", "claude", "1", "/repo", &act1);
        s1.loop_count = Some(4);
        let mut s2 = session_input_from_activity("codex:2", "codex", "2", "/repo", &act2);
        s2.loop_count = Some(10);

        let report = evaluate_sessions(&[s1, s2], DEFAULT_COLLISION_WINDOW_SECS);
        assert_eq!(report.totals.session_count, 2);
        assert_eq!(report.totals.by_runtime.get("claude"), Some(&1));
        assert_eq!(report.totals.by_runtime.get("codex"), Some(&1));
        assert_eq!(report.totals.by_model.get("claude-a"), Some(&1));
        assert_eq!(report.totals.by_model.get("gpt-b"), Some(&1));
        assert_eq!(report.totals.by_terminal_status.get("completed"), Some(&2));
        assert_eq!(report.totals.median_loops, Some(7.0));
        assert!((report.totals.p90_loops.unwrap() - 9.4).abs() < 1e-9);
        assert_eq!(report.totals.sessions_with_edits, 2);
        assert_eq!(report.totals.verification_omission_count, 1);
        assert!((report.totals.verification_omission_rate.unwrap() - 0.5).abs() < 1e-9);
        assert!((report.totals.mean_cache_hit_rate.unwrap() - 0.65).abs() < 1e-9);
        assert_eq!(report.totals.total_collisions, 1);
        assert_eq!(report.collisions.collisions[0].path, "/repo/src/shared.rs");
        assert_eq!(report.sessions[0].context_space.compaction_count, 1);
    }
}
