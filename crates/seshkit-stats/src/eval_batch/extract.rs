//! Activity snapshot conversion and helper classifiers for batch evaluation.

use serde_json::Value;

use crate::usage;

use super::*;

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

pub(super) fn is_clean_human_turn(ev: &EvalEvent) -> bool {
    if ev.kind != "user_message" {
        return false;
    }
    match ev.origin.as_deref() {
        Some("human") => true,
        Some(o) if NON_HUMAN_ORIGINS.contains(&o) => false,
        _ => false,
    }
}

pub(super) fn is_error_result(ev: &EvalEvent) -> bool {
    if ev.kind != "tool_result" {
        return false;
    }
    matches!(
        ev.result_status.as_deref(),
        Some("error" | "denied" | "timeout")
    ) || ev.error_kind.is_some()
}

pub(super) fn is_ok_result(ev: &EvalEvent) -> bool {
    ev.kind == "tool_result" && ev.result_status.as_deref() == Some("ok") && ev.error_kind.is_none()
}

pub(super) fn canonical_tool_kind(name: &str) -> &'static str {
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

pub(super) fn is_edit_kind(kind: &str) -> bool {
    matches!(kind, "file_edit" | "file_write")
}

pub(super) fn extract_command_text(raw_input: Option<&Value>) -> String {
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

pub(super) fn extract_file_path(raw_input: Option<&Value>) -> Option<String> {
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

pub(super) fn is_verification_command(cmd: &str) -> bool {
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

pub(super) fn is_visual_or_ui_check(name: &str, raw_input: Option<&Value>) -> bool {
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

pub(super) fn is_verify_tool_call(name: &str, canonical: &str, raw_input: Option<&Value>) -> bool {
    if is_visual_or_ui_check(name, raw_input) {
        return true;
    }
    canonical == "shell_command" && is_verification_command(&extract_command_text(raw_input))
}

pub(super) fn canonicalize_json(val: &Value, out: &mut String) {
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

pub(super) fn args_hash(raw_input: Option<&Value>) -> String {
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

pub(super) fn event_token_sum(ev: &EvalEvent) -> Option<i64> {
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

pub(super) fn ms_diff(start: Option<f64>, end: Option<f64>) -> Option<f64> {
    let (Some(s), Some(e)) = (start, end) else {
        return None;
    };
    if !s.is_finite() || !e.is_finite() || e < s {
        return None;
    }
    Some((e - s) * 1000.0)
}

pub(super) fn median_usize(values: &[usize]) -> Option<f64> {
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

pub(super) fn percentile_u64(values: &[u64], pct: f64) -> Option<f64> {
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
