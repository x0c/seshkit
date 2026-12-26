//! Antigravity (`agy` / Antigravity IDE) parser over `brain/<cid>/.system_generated/logs/transcript*.jsonl`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use rayon::prelude::*;
use serde_json::Value;

use crate::envelope::ApiError;
use crate::errors::terminal_error_evidence;
use crate::models::{
    clip_chars, completion_id_for, display_cwd, effective_session_time, normalize_last_msg_role,
    ConversationMessage, SessionInfo, EXCERPT_LIMIT, STATUS_ABORTED, STATUS_DONE, STATUS_NONE,
    STATUS_PENDING,
};
use crate::parsers::cache::{finalize_session, fnv1a_bytes, CacheWrite, SessionMetaCache};
use crate::parsers::{
    file_mtime_and_size, open_sqlite_ro_low_io, parse_json_timestamp, sqlite_file_sig,
    RuntimeParser, ScanOptions, SqliteFileSig,
};
use crate::timeutil::format_message_time;

pub const ROOT_NAMES: &[&str] = &[
    ".gemini/antigravity",
    ".gemini/antigravity-cli",
    ".gemini/antigravity-ide",
    ".gemini/antigravity-backup",
    ".gemini/antigravity-acp",
    ".config/antigravity",
];

const SIDE_QUESTION_TRAJECTORY_TYPE: i64 = 22;

const TOOL_RESULT_TYPES: &[&str] = &[
    "RUN_COMMAND",
    "VIEW_FILE",
    "LIST_DIRECTORY",
    "CODE_ACTION",
    "SEARCH_WEB",
    "GREP_SEARCH",
    "GENERIC",
];

const NON_TOOL_TYPES: &[&str] = &[
    "PLANNER_RESPONSE",
    "USER_INPUT",
    "CHECKPOINT",
    "SYSTEM_MESSAGE",
    "ERROR_MESSAGE",
];

const ABORT_STATUSES: &[&str] = &["ERROR", "CANCELED", "CANCELLED"];
const CLOSED_TOOL_STATUSES: &[&str] = &["DONE", "ERROR", "INVALID"];
const TERMINAL_TASK_STATUSES: &[&str] = &[
    "DONE",
    "COMPLETED",
    "CANCELLED",
    "CANCELED",
    "ERROR",
    "FAILED",
    "STOPPED",
];

const ASYNC_SUBAGENT_PHRASES: &[&str] = &[
    "running in the background",
    "running asynchronously",
    "background task",
    "will be notified",
    "launched in the background",
    "created the following subagent",
];

/// Decoded concrete activity counters from Antigravity's `CascadeTrajectorySummary`
/// (`conversation_summaries.raw_summary` protobuf) combined with `has_waiting_steps`.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct SummaryActivityDetail {
    /// True when `raw_summary` was present and decoded cleanly.
    pub has_raw_summary: bool,
    pub has_waiting_steps: bool,
    pub has_active_children: bool,
    pub background_task_count: u64,
    pub has_running_subagents: bool,
}

impl SummaryActivityDetail {
    /// True when any concrete non-idle work signal is present in the summary.
    pub fn has_concrete_activity(&self) -> bool {
        self.has_waiting_steps
            || self.has_active_children
            || self.background_task_count > 0
            || self.has_running_subagents
    }

    /// True when `not_fully_idle = true` is backed by concrete activity or when
    /// `raw_summary` was unavailable/unparseable (legacy/minimal schemas).
    pub fn corroborates_not_fully_idle(&self) -> bool {
        !self.has_raw_summary || self.has_concrete_activity()
    }
}

fn read_pb_varint(data: &[u8], idx: &mut usize) -> Option<u64> {
    let mut val = 0u64;
    let mut shift = 0u32;
    for _ in 0..10 {
        let b = *data.get(*idx)?;
        *idx += 1;
        if shift == 63 && b > 1 {
            return None;
        }
        val |= u64::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            return Some(val);
        }
        shift += 7;
    }
    None
}

/// Decodes concrete activity fields from Antigravity's `CascadeTrajectorySummary`
/// protobuf (`raw_summary` blob):
/// - field `8` (`waiting_steps`, length-delimited)
/// - field `18` (`has_active_children`, varint)
/// - field `29` (`background_task_count`, varint)
/// - field `30` (`has_running_subagents`, varint)
///
/// Returns `None` when `raw` is empty or fails protobuf wire validation so callers
/// conservatively fall back to trusting `not_fully_idle`.
pub fn decode_raw_summary_activity(raw: &[u8]) -> Option<SummaryActivityDetail> {
    if raw.is_empty() {
        return None;
    }
    let mut idx = 0usize;
    let mut detail = SummaryActivityDetail {
        has_raw_summary: true,
        ..SummaryActivityDetail::default()
    };
    while idx < raw.len() {
        let tag = read_pb_varint(raw, &mut idx)?;
        let field_num = tag >> 3;
        let wire_type = tag & 7;
        if field_num == 0 {
            return None;
        }
        match wire_type {
            0 => {
                let v = read_pb_varint(raw, &mut idx)?;
                match field_num {
                    18 => detail.has_active_children = v != 0,
                    29 => detail.background_task_count = v,
                    30 => detail.has_running_subagents = v != 0,
                    _ => {}
                }
            }
            1 => {
                if raw.len().saturating_sub(idx) < 8 {
                    return None;
                }
                idx += 8;
            }
            2 => {
                let len = usize::try_from(read_pb_varint(raw, &mut idx)?).ok()?;
                if raw.len().saturating_sub(idx) < len {
                    return None;
                }
                if field_num == 8 {
                    detail.has_waiting_steps = true;
                }
                idx += len;
            }
            5 => {
                if raw.len().saturating_sub(idx) < 4 {
                    return None;
                }
                idx += 4;
            }
            _ => return None,
        }
    }
    Some(detail)
}

#[derive(Default, Debug, Clone)]
pub struct SummaryMeta {
    pub cwd: Option<String>,
    pub is_subagent: bool,
    pub status: String,
    pub not_fully_idle: bool,
    pub killed: bool,
    pub last_modified_time: Option<String>,
    pub activity_detail: SummaryActivityDetail,
}

impl SummaryMeta {
    pub fn is_active(&self) -> bool {
        let st = self.status.trim();
        if st.eq_ignore_ascii_case("CASCADE_RUN_STATUS_RUNNING")
            || st.eq_ignore_ascii_case("CASCADE_RUN_STATUS_BUSY")
            || st.eq_ignore_ascii_case("CASCADE_RUN_STATUS_CANCELING")
        {
            return true;
        }
        if !self.not_fully_idle {
            return false;
        }
        if st.eq_ignore_ascii_case("CASCADE_RUN_STATUS_IDLE") {
            return self.activity_detail.corroborates_not_fully_idle();
        }
        true
    }
}

/// Public re-export of Antigravity SQLite error-step merger for downstream consumers
/// (e.g. Corral attention) so they never duplicate protobuf/SQLite decoding.
pub fn merge_turn_errors<'a>(
    path: &Path,
    source: impl Iterator<Item = Value> + 'a,
) -> impl Iterator<Item = Value> + 'a {
    super::antigravity_errors::merge_iter(path, source)
}

fn is_truthy_flag(val: Option<&Value>) -> bool {
    match val {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().is_some_and(|v| v != 0),
        Some(Value::String(s)) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        _ => false,
    }
}

fn coerce_tool_args(raw: Option<&Value>) -> serde_json::Map<String, Value> {
    match raw {
        Some(Value::Object(map)) => map.clone(),
        Some(Value::String(s)) if !s.trim().is_empty() => serde_json::from_str::<Value>(s)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default(),
        _ => serde_json::Map::new(),
    }
}

fn is_tool_result_row(row: &Value) -> bool {
    let kind = row.get("type").and_then(Value::as_str).unwrap_or("");
    let source = row.get("source").and_then(Value::as_str).unwrap_or("");
    if TOOL_RESULT_TYPES.contains(&kind) {
        return true;
    }
    source == "MODEL" && !NON_TOOL_TYPES.contains(&kind)
}

fn extract_bg_task_id(content: &str) -> Option<String> {
    const NEEDLE: &str = "Tool is running as a background task with task id:";
    let pos = content.find(NEEDLE)?;
    if pos > 0 && content.as_bytes()[pos - 1] != b'\n' {
        return None;
    }
    let rest = content[pos + NEEDLE.len()..].trim_start();
    let tok: String = rest
        .chars()
        .take_while(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | '\\'))
        .collect();
    (!tok.is_empty()).then_some(tok)
}

fn extract_json_id(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut idx = 0usize;
    while let Some(rel) = text[idx..].find('{') {
        let pos = idx + rel;
        let mut de = serde_json::Deserializer::from_str(&text[pos..]).into_iter::<Value>();
        if let Some(Ok(Value::Object(obj))) = de.next() {
            for key in [
                "task_id",
                "taskId",
                "conversation_id",
                "conversationId",
                "agent_id",
                "workflow_id",
                "id",
            ] {
                if let Some(s) = obj
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(s.to_string());
                }
            }
            let consumed = de.byte_offset();
            idx = pos + consumed.max(1);
        } else {
            idx = pos + 1;
        }
        if idx >= bytes.len() {
            break;
        }
    }
    None
}

fn maybe_async_launch_token(
    tool_name: &str,
    content: &str,
    call_id: &str,
    lineno: usize,
    status_upper: &str,
) -> Option<String> {
    if content.contains("Task Description: Cron:") {
        return None;
    }
    let fallback_call = || {
        if !call_id.is_empty() {
            format!("call:{call_id}")
        } else {
            format!("call:{lineno}")
        }
    };
    if status_upper == "RUNNING" {
        if let Some(bg) = extract_bg_task_id(content) {
            return Some(bg);
        }
        return Some(extract_json_id(content).unwrap_or_else(fallback_call));
    }
    if matches!(tool_name, "invoke_subagent" | "run_workflow") && status_upper == "DONE" {
        let stripped = content.trim();
        if stripped.starts_with('{') {
            if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(stripped) {
                let st = obj
                    .get("status")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .unwrap_or_default();
                if matches!(
                    st.as_str(),
                    "running" | "queued" | "started" | "pending" | "async"
                ) {
                    return Some(extract_json_id(content).unwrap_or_else(fallback_call));
                }
            }
        }
        let lower = content.to_ascii_lowercase();
        if ASYNC_SUBAGENT_PHRASES.iter().any(|p| lower.contains(p)) {
            return Some(extract_json_id(content).unwrap_or_else(fallback_call));
        }
    }
    None
}

fn extract_sys_task_done_ids(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    let lower = content.to_ascii_lowercase();
    for needle in ["task id", "with id"] {
        let mut start = 0usize;
        while let Some(rel) = lower[start..].find(needle) {
            let pos = start + rel + needle.len();
            let rest_orig = &content[pos..];
            let trimmed = rest_orig.trim_start();
            if let Some(after_q) = trimmed.strip_prefix('"') {
                if let Some(end_q) = after_q.find('"') {
                    let tok = &after_q[..end_q];
                    let after = after_q[end_q + 1..].trim_start().to_ascii_lowercase();
                    if !tok.is_empty()
                        && (after.starts_with("was cancelled")
                            || after.starts_with("was canceled")
                            || after.starts_with("finished")
                            || after.starts_with("has finished")
                            || after.starts_with("failed")
                            || after.starts_with("has failed")
                            || after.starts_with("stopped")
                            || after.starts_with("has stopped")
                            || after.starts_with("ended")
                            || after.starts_with("has ended")
                            || after.starts_with("completed")
                            || after.starts_with("has completed")
                            || after.starts_with("exited")
                            || after.starts_with("terminated")
                            || after.starts_with("encountered an error"))
                    {
                        out.push(tok.to_string());
                    }
                }
            }
            start = pos;
        }
    }
    out
}

fn extract_sys_senders(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0usize;
    while let Some(rel) = content[start..].find("sender=") {
        let pos = start + rel;
        let boundary_ok = pos == 0 || content.as_bytes()[pos - 1].is_ascii_whitespace();
        let val_start = pos + "sender=".len();
        if boundary_ok {
            let tok: String = content[val_start..]
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != ']')
                .collect();
            if !tok.is_empty() {
                out.push(tok);
            }
        }
        start = val_start;
    }
    out
}

fn extract_cancelled_task_ids(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    let lower = content.to_ascii_lowercase();
    for prefix in ["cannot kill task", "task"] {
        let mut start = 0usize;
        while let Some(rel) = lower[start..].find(prefix) {
            let pos = start + rel + prefix.len();
            let rest_orig = &content[pos..];
            let trimmed = rest_orig.trim_start();
            if let Some(after_q) = trimmed.strip_prefix('"') {
                if let Some(end_q) = after_q.find('"') {
                    let tok = &after_q[..end_q];
                    let after = after_q[end_q + 1..].trim_start().to_ascii_lowercase();
                    if !tok.is_empty()
                        && (after.starts_with(": task is not running")
                            || after.starts_with("cancelled")
                            || after.starts_with("canceled")
                            || after.starts_with("killed")
                            || after.starts_with("stopped"))
                    {
                        out.push(tok.to_string());
                    }
                }
            }
            start = pos;
        }
    }
    // `Task: <id> Status: <STATUS>`
    let mut start = 0usize;
    while let Some(rel) = lower[start..].find("task:") {
        let pos = start + rel + "task:".len();
        let rest = content[pos..].trim_start();
        let mut parts = rest.split_whitespace();
        if let (Some(tok), Some(kw), Some(st)) = (parts.next(), parts.next(), parts.next()) {
            if kw.eq_ignore_ascii_case("status:")
                && TERMINAL_TASK_STATUSES.contains(&st.to_ascii_uppercase().as_str())
            {
                out.push(tok.to_string());
            }
        }
        start = pos;
    }
    out
}

fn extract_wait_cancelled_ids(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    let lower = content.to_ascii_lowercase();
    let mut start = 0usize;
    while let Some(rel) = lower[start..].find("wait cancelled") {
        let pos = start + rel + "wait cancelled".len();
        let rest_orig = content[pos..].trim_start();
        if let Some(inner) = rest_orig.strip_prefix('(') {
            let inner_lower = inner.to_ascii_lowercase();
            if let Some(after_task) = inner_lower.strip_prefix("task ") {
                let offset = "task ".len();
                let tok: String = inner[offset..]
                    .trim_start()
                    .chars()
                    .take_while(|c| !c.is_whitespace() && *c != ')')
                    .collect();
                if !tok.is_empty() && after_task.contains("has already finished") {
                    out.push(tok);
                }
            }
        }
        start = pos;
    }
    out
}

fn has_sys_message_header(content: &str) -> bool {
    content.starts_with("[Message] ") || content.contains("\n[Message] ")
}

fn row_error_text(row: &Value) -> String {
    if let Some(s) = row
        .get("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return s.to_string();
    }
    let st = row
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_uppercase();
    if ABORT_STATUSES.contains(&st.as_str()) {
        if let Some(s) = row
            .get("content")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return s.to_string();
        }
    }
    String::new()
}

/// Ordered turn, tool-call, and async-task finality tracker shared between
/// `seshkit-core` listing and `corral-core` attention signal extraction.
#[derive(Default, Debug, Clone)]
pub struct AntigravityTurnTracker {
    issued_calls: HashSet<String>,
    answered_calls: HashSet<String>,
    pending_by_step: HashMap<i64, String>,
    pending_fifo: Vec<String>,
    call_meta: HashMap<String, (String, serde_json::Map<String, Value>, bool)>,
    pub pending_async: HashMap<String, String>,
    pending_async_created_at: HashMap<String, f64>,
    timer_watches: HashMap<String, String>,
    completed_async: HashSet<String>,
    pub tail_type: String,
    pub tail_status: String,
    pub tail_is_tool: bool,
    pub tail_has_tool_calls: bool,
    pub tail_reply: String,
    pub tail_error: String,
    pub tail_has_user_text: bool,
    pub tail_step_index: Option<i64>,
    pub tail_record: String,
    pub row_user_text: String,
    pub row_reply_text: String,
}

impl AntigravityTurnTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open_tool_calls(&self) -> usize {
        self.issued_calls.difference(&self.answered_calls).count()
    }

    /// Returns non-synthetic pending async tokens (excluding `call:...` placeholders).
    pub fn real_pending_async(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .pending_async
            .keys()
            .filter(|tok| !tok.starts_with("call:"))
            .cloned()
            .collect();
        out.sort();
        out
    }

    pub fn has_real_pending_async(&self) -> bool {
        self.pending_async
            .keys()
            .any(|tok| !tok.starts_with("call:"))
    }

    /// Removes pending async tasks whose recorded launch timestamp strictly predates `cutoff_ts`
    /// (for example, orphaned background tasks from a previous exited `agy` process).
    pub fn prune_async_before(&mut self, cutoff_ts: f64) {
        if !(cutoff_ts > 0.0 && cutoff_ts.is_finite()) {
            return;
        }
        let stale: Vec<String> = self
            .pending_async
            .keys()
            .filter(|tok| {
                self.pending_async_created_at
                    .get(*tok)
                    .copied()
                    .is_some_and(|ts| ts > 0.0 && ts < cutoff_ts)
            })
            .cloned()
            .collect();
        for tok in stale {
            self.resolve_async_token(&tok);
        }
    }

    /// Returns non-synthetic pending async tokens launched at or after `min_ts` (or without timestamp).
    pub fn real_pending_async_since(&self, min_ts: Option<f64>) -> Vec<String> {
        let mut out: Vec<String> = self
            .pending_async
            .keys()
            .filter(|tok| {
                !tok.starts_with("call:")
                    && min_ts.is_none_or(|cutoff| {
                        self.pending_async_created_at
                            .get(*tok)
                            .copied()
                            .is_none_or(|ts| ts <= 0.0 || ts >= cutoff)
                    })
            })
            .cloned()
            .collect();
        out.sort();
        out
    }

    pub fn has_real_pending_async_since(&self, min_ts: Option<f64>) -> bool {
        self.pending_async.keys().any(|tok| {
            !tok.starts_with("call:")
                && min_ts.is_none_or(|cutoff| {
                    self.pending_async_created_at
                        .get(tok)
                        .copied()
                        .is_none_or(|ts| ts <= 0.0 || ts >= cutoff)
                })
        })
    }

    fn reset_turn(&mut self, clear_async: bool) {
        self.issued_calls.clear();
        self.answered_calls.clear();
        self.pending_by_step.clear();
        self.pending_fifo.clear();
        self.call_meta.clear();
        if clear_async {
            self.pending_async.clear();
            self.pending_async_created_at.clear();
            self.timer_watches.clear();
            self.completed_async.clear();
        }
    }

    fn resolve_async_token(&mut self, token: &str) {
        let tok = token.trim();
        if tok.is_empty() {
            return;
        }
        self.pending_async.remove(tok);
        self.pending_async_created_at.remove(tok);
        self.timer_watches.remove(tok);
        self.completed_async.insert(tok.to_string());
        let expired: Vec<String> = self
            .timer_watches
            .iter()
            .filter(|(_, watch)| watch.as_str() == tok)
            .map(|(tid, _)| tid.clone())
            .collect();
        for tid in expired {
            self.pending_async.remove(&tid);
            self.pending_async_created_at.remove(&tid);
            self.timer_watches.remove(&tid);
            self.completed_async.insert(tid);
        }
    }

    fn clear_async_kinds(&mut self, kinds: &[&str]) {
        let victims: Vec<String> = self
            .pending_async
            .iter()
            .filter(|(_, k)| kinds.contains(&k.as_str()))
            .map(|(tok, _)| tok.clone())
            .collect();
        for tok in victims {
            self.resolve_async_token(&tok);
        }
    }

    fn match_pending_call(&mut self, row_step: Option<i64>) -> String {
        if let Some(step) = row_step {
            if let Some(call_id) = self.pending_by_step.remove(&step) {
                if let Some(pos) = self.pending_fifo.iter().position(|c| c == &call_id) {
                    self.pending_fifo.remove(pos);
                }
                return call_id;
            }
        }
        if !self.pending_fifo.is_empty() {
            let call_id = self.pending_fifo.remove(0);
            self.pending_by_step.retain(|_, v| v != &call_id);
            return call_id;
        }
        String::new()
    }

    fn apply_tool_result_cancellations(
        &mut self,
        tool_name: &str,
        tool_args: &serde_json::Map<String, Value>,
        content_str: &str,
        status_upper: &str,
    ) {
        if matches!(tool_name, "manage_task" | "manage_subagents" | "") {
            for tok in extract_cancelled_task_ids(content_str) {
                self.resolve_async_token(&tok);
            }
        }
        if matches!(tool_name, "schedule" | "") {
            for tok in extract_wait_cancelled_ids(content_str) {
                self.resolve_async_token(&tok);
            }
        }
        if matches!(tool_name, "manage_task" | "")
            && content_str.contains("No background tasks are currently running.")
        {
            self.clear_async_kinds(&["bg_task", "timer"]);
        }
        let action = tool_args
            .get("Action")
            .or_else(|| tool_args.get("action"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if tool_name == "manage_task" && status_upper == "DONE" {
            if action == "kill_all" {
                self.clear_async_kinds(&["bg_task", "timer"]);
            } else if matches!(action.as_str(), "kill" | "cancel") {
                if let Some(tid) = tool_args
                    .get("TaskId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    self.resolve_async_token(tid);
                }
            }
        } else if tool_name == "manage_subagents" && status_upper == "DONE" {
            if action == "kill_all" {
                self.clear_async_kinds(&["invoke_subagent"]);
            } else if matches!(action.as_str(), "kill" | "cancel") {
                for key in [
                    "id",
                    "agent_id",
                    "conversation_id",
                    "conversationId",
                    "TaskId",
                ] {
                    if let Some(val) = tool_args
                        .get(key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        self.resolve_async_token(val);
                    }
                }
                if let Some(arr) = tool_args.get("ConversationIds").and_then(Value::as_array) {
                    for item in arr {
                        if let Some(val) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                            self.resolve_async_token(val);
                        }
                    }
                }
            }
        }
    }

    pub fn observe(&mut self, row: &Value, lineno: usize) {
        self.row_user_text.clear();
        self.row_reply_text.clear();
        if !row.is_object() {
            return;
        }
        let kind = row.get("type").and_then(Value::as_str).unwrap_or("");
        if kind.is_empty() {
            return;
        }
        let source = row
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        let status_upper = row
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        let row_error = row_error_text(row);
        let step_val = row.get("step_index").and_then(Value::as_i64);
        let record = if let Some(db_rec) = row.get("_db_error_record").and_then(Value::as_str) {
            db_rec.to_string()
        } else if lineno > 0 {
            format!("line:{lineno}")
        } else {
            String::new()
        };

        if kind == "USER_INPUT" {
            let raw_content = row.get("content").and_then(Value::as_str).unwrap_or("");
            let text = unwrap_user_request(raw_content);
            let user_text = if !text.is_empty() && text != "None" {
                text
            } else {
                String::new()
            };
            let has_media = row
                .get("media")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            let has_user_payload = !user_text.is_empty() || has_media;
            let is_human = source != "SYSTEM";
            let is_abort = ABORT_STATUSES.contains(&status_upper.as_str());
            if is_human && (has_user_payload || is_abort) {
                self.reset_turn(is_abort);
            }
            if !has_user_payload && !is_abort {
                return;
            }
            self.row_user_text = user_text;
            self.tail_type = kind.to_string();
            self.tail_status = status_upper;
            self.tail_is_tool = false;
            self.tail_has_tool_calls = false;
            self.tail_reply.clear();
            self.tail_error = row_error;
            self.tail_has_user_text = has_user_payload;
            self.tail_step_index = step_val;
            self.tail_record = record;
            return;
        }

        if kind == "PLANNER_RESPONSE" {
            let raw_reply = extract_planner_text(row);
            let content_text = if raw_reply == "None" {
                String::new()
            } else {
                raw_reply
            };
            let valid_calls: Vec<&serde_json::Map<String, Value>> = row
                .get("tool_calls")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_object).collect())
                .unwrap_or_default();
            let has_media = row
                .get("media")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            let reply = if content_text.is_empty() && has_media && valid_calls.is_empty() {
                "[media]".to_string()
            } else {
                content_text
            };
            // A subsequent PLANNER_RESPONSE proves the planner loop moved past any synchronous
            // tool calls from an earlier step (e.g. a dropped/errored intermediate step without
            // a JSONL tool-result row). Backgrounded tasks live in `pending_async` and remain open.
            for stale in self.pending_fifo.drain(..) {
                self.answered_calls.insert(stale);
            }
            self.pending_by_step.clear();
            for (index, call) in valid_calls.iter().enumerate() {
                let step_label = step_val
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| index.to_string());
                let mut call_id = format!("{step_label}-{index}");
                if self.issued_calls.contains(&call_id) {
                    let suffix = if lineno > 0 {
                        lineno
                    } else {
                        self.issued_calls.len()
                    };
                    call_id = format!("{call_id}:{suffix}");
                }
                self.issued_calls.insert(call_id.clone());
                self.pending_fifo.push(call_id.clone());
                if let Some(sv) = step_val {
                    self.pending_by_step
                        .insert(sv + 1 + index as i64, call_id.clone());
                }
                let tool_name = call
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let tool_args = coerce_tool_args(call.get("args"));
                let is_daemon = is_truthy_flag(tool_args.get("IsDaemon"));
                self.call_meta
                    .insert(call_id, (tool_name, tool_args, is_daemon));
            }
            self.row_reply_text = reply.clone();
            self.tail_type = kind.to_string();
            self.tail_status = status_upper;
            self.tail_is_tool = false;
            self.tail_has_tool_calls = !valid_calls.is_empty();
            self.tail_reply = reply;
            self.tail_error = row_error;
            self.tail_has_user_text = false;
            self.tail_step_index = step_val;
            self.tail_record = record;
            return;
        }

        if is_tool_result_row(row) {
            let call_id = self.match_pending_call(step_val);
            let (tool_name, tool_args, is_daemon) = self
                .call_meta
                .get(&call_id)
                .cloned()
                .unwrap_or_else(|| (String::new(), serde_json::Map::new(), false));
            let content_str = row.get("content").and_then(Value::as_str).unwrap_or("");
            let has_bg_match =
                status_upper == "RUNNING" && extract_bg_task_id(content_str).is_some();
            if !call_id.is_empty()
                && (CLOSED_TOOL_STATUSES.contains(&status_upper.as_str()) || has_bg_match)
            {
                self.answered_calls.insert(call_id.clone());
            }
            if !is_daemon {
                if let Some(async_token) = maybe_async_launch_token(
                    &tool_name,
                    content_str,
                    &call_id,
                    lineno,
                    &status_upper,
                ) {
                    let watch = tool_args
                        .get("TimerCondition")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if !watch.is_empty()
                        && !watch.eq_ignore_ascii_case("never")
                        && self.completed_async.contains(watch)
                    {
                        self.completed_async.insert(async_token);
                    } else {
                        let async_kind = if tool_name == "schedule" {
                            "timer"
                        } else if matches!(tool_name.as_str(), "invoke_subagent" | "run_workflow") {
                            tool_name.as_str()
                        } else {
                            "bg_task"
                        };
                        if let Some(ts) = parse_json_timestamp(
                            row.get("created_at").or_else(|| row.get("timestamp")),
                        ) {
                            if ts > 0.0 && ts.is_finite() {
                                self.pending_async_created_at
                                    .insert(async_token.clone(), ts);
                            }
                        }
                        self.pending_async
                            .insert(async_token.clone(), async_kind.to_string());
                        if !watch.is_empty() && !watch.eq_ignore_ascii_case("never") {
                            self.timer_watches.insert(async_token, watch.to_string());
                        }
                    }
                }
            }
            self.apply_tool_result_cancellations(
                &tool_name,
                &tool_args,
                content_str,
                &status_upper,
            );
            self.tail_type = kind.to_string();
            self.tail_status = status_upper;
            self.tail_is_tool = true;
            self.tail_has_tool_calls = false;
            self.tail_reply.clear();
            self.tail_error = row_error;
            self.tail_has_user_text = false;
            self.tail_step_index = step_val;
            self.tail_record = record;
            return;
        }

        if kind == "SYSTEM_MESSAGE" {
            let content_str = row.get("content").and_then(Value::as_str).unwrap_or("");
            for tok in extract_sys_task_done_ids(content_str) {
                self.resolve_async_token(&tok);
            }
            for sender in extract_sys_senders(content_str) {
                let matches_pending = self.pending_async.contains_key(&sender)
                    || self.timer_watches.values().any(|w| w == &sender);
                if matches_pending {
                    self.resolve_async_token(&sender);
                }
            }
            if has_sys_message_header(content_str) {
                let any_timers: Vec<String> = self
                    .timer_watches
                    .iter()
                    .filter(|(_, w)| w.eq_ignore_ascii_case("any"))
                    .map(|(tid, _)| tid.clone())
                    .collect();
                for tid in any_timers {
                    self.resolve_async_token(&tid);
                }
            }
            self.tail_type = kind.to_string();
            self.tail_status = status_upper;
            self.tail_is_tool = false;
            self.tail_has_tool_calls = false;
            self.tail_reply.clear();
            self.tail_error = row_error;
            self.tail_has_user_text = false;
            self.tail_step_index = step_val;
            self.tail_record = record;
            return;
        }

        self.tail_type = kind.to_string();
        self.tail_status = status_upper;
        self.tail_is_tool = false;
        self.tail_has_tool_calls = false;
        self.tail_reply.clear();
        self.tail_error = row_error;
        self.tail_has_user_text = false;
        self.tail_step_index = step_val;
        self.tail_record = record;
    }

    pub fn status_tag(&self, summary: Option<&SummaryMeta>, last_user: &str) -> &'static str {
        if let Some(s) = summary {
            if s.killed {
                return STATUS_ABORTED;
            }
            if s.is_active() {
                return STATUS_PENDING;
            }
        }
        if self.tail_type == "ERROR_MESSAGE"
            || (!self.tail_is_tool && ABORT_STATUSES.contains(&self.tail_status.as_str()))
        {
            return STATUS_ABORTED;
        }
        if self.tail_status == "RUNNING"
            || self.tail_is_tool
            || self.tail_type == "SYSTEM_MESSAGE"
            || self.tail_has_tool_calls
            || self.open_tool_calls() > 0
            || !self.pending_async.is_empty()
        {
            return STATUS_PENDING;
        }
        if self.tail_type == "PLANNER_RESPONSE"
            && self.tail_status == "DONE"
            && !self.tail_has_tool_calls
            && self.open_tool_calls() == 0
            && self.pending_async.is_empty()
            && !self.tail_reply.trim().is_empty()
        {
            return STATUS_DONE;
        }
        if self.tail_type == "USER_INPUT" && !last_user.trim().is_empty() {
            return STATUS_PENDING;
        }
        STATUS_NONE
    }
}

fn file_mtime_secs(path: &Path) -> Option<f64> {
    let m = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(m.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs_f64())
}

/// Discover Antigravity transcripts modified at or after `start` (epoch secs),
/// preferring `transcript_full.jsonl` over `transcript.jsonl` per conversation.
pub fn discover(home: &Path, start: f64) -> Vec<PathBuf> {
    let mut best: HashMap<String, (PathBuf, bool, f64)> = HashMap::new();
    for root in ROOT_NAMES {
        let brain = home.join(root).join("brain");
        let Ok(entries) = std::fs::read_dir(&brain) else {
            continue;
        };
        for entry in entries.flatten() {
            let conv_dir = entry.path();
            if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                continue;
            }
            let Some(cid) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let logs = conv_dir.join(".system_generated").join("logs");
            let full = logs.join("transcript_full.jsonl");
            let slim = logs.join("transcript.jsonl");
            let (chosen, is_full) = if full.is_file() {
                (full, true)
            } else if slim.is_file() {
                (slim, false)
            } else {
                continue;
            };
            let Some(file_mtime) = file_mtime_secs(&chosen) else {
                continue;
            };
            if file_mtime < start {
                continue;
            }
            match best.get(&cid) {
                None => {
                    best.insert(cid, (chosen, is_full, file_mtime));
                }
                Some((prev_path, prev_full, prev_mtime)) => {
                    let take = (is_full && !*prev_full)
                        || (is_full == *prev_full
                            && (file_mtime > *prev_mtime
                                || (file_mtime == *prev_mtime && chosen < *prev_path)));
                    if take {
                        best.insert(cid, (chosen, is_full, file_mtime));
                    }
                }
            }
        }
    }
    let mut out: Vec<PathBuf> = best.into_values().map(|(p, _, _)| p).collect();
    out.sort();
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_file_uri(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("file://") {
        let decoded = percent_decode(rest);
        if !decoded.is_empty() {
            return Some(decoded);
        }
    } else if trimmed.starts_with('/') {
        return Some(trimmed.to_string());
    }
    None
}

pub fn cwd_from_workspace_uris(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(list) = serde_json::from_str::<Vec<String>>(trimmed) {
        for item in list {
            if let Some(cwd) = decode_file_uri(&item) {
                return Some(cwd);
            }
        }
    }
    let stripped = trimmed
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .next()
        .unwrap_or("")
        .trim()
        .trim_matches('"')
        .trim_matches('\'');
    decode_file_uri(stripped)
}

#[derive(Default, Debug, Clone)]
struct SummaryEntry {
    meta: SummaryMeta,
    title: Option<String>,
}

const SUMMARY_CACHE_MAX_ROOTS: usize = 8;

type SummaryTableCache = HashMap<PathBuf, (SqliteFileSig, Arc<HashMap<String, SummaryEntry>>)>;

fn summary_table_cache() -> &'static Mutex<SummaryTableCache> {
    static CACHE: OnceLock<Mutex<SummaryTableCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn load_summary_table(root: &Path) -> Arc<HashMap<String, SummaryEntry>> {
    let db = root.join("conversation_summaries.db");
    let Some(sig) = sqlite_file_sig(&db) else {
        return Arc::new(HashMap::new());
    };
    {
        let guard = summary_table_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((cached_sig, cached_map)) = guard.get(&db) {
            if *cached_sig == sig {
                return Arc::clone(cached_map);
            }
        }
    }

    let mut map: HashMap<String, SummaryEntry> = HashMap::new();
    let Ok(conn) = open_sqlite_ro_low_io(&db, 500) else {
        return Arc::new(map);
    };

    if let Ok(mut stmt) = conn.prepare(
        "SELECT conversation_id, title, workspace_uris, parent_conversation_id, nesting_depth, status, not_fully_idle, killed, last_modified_time, has_waiting_steps, raw_summary \
         FROM conversation_summaries",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            let lmt = row
                .get::<_, Option<String>>(8)
                .ok()
                .flatten()
                .or_else(|| {
                    row.get::<_, Option<f64>>(8)
                        .ok()
                        .flatten()
                        .map(|f| f.to_string())
                });
            let has_waiting = row.get::<_, Option<i64>>(9).ok().flatten().unwrap_or(0) != 0;
            let raw_summary = row.get::<_, Option<Vec<u8>>>(10).ok().flatten();
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<i64>>(6)?,
                row.get::<_, Option<i64>>(7)?,
                lmt,
                has_waiting,
                raw_summary,
            ))
        }) {
            for (
                cid,
                title_opt,
                uris,
                parent_cid,
                depth,
                status,
                nfi,
                killed,
                lmt,
                has_waiting,
                raw_summary,
            ) in rows.flatten()
            {
                let has_parent = parent_cid.as_deref().is_some_and(|p| !p.trim().is_empty());
                let has_depth = depth.unwrap_or(0) > 0;
                let title = title_opt
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let mut activity_detail = raw_summary
                    .as_deref()
                    .and_then(decode_raw_summary_activity)
                    .unwrap_or_default();
                if has_waiting {
                    activity_detail.has_waiting_steps = true;
                }
                map.insert(
                    cid,
                    SummaryEntry {
                        meta: SummaryMeta {
                            cwd: uris.as_deref().and_then(cwd_from_workspace_uris),
                            is_subagent: has_parent || has_depth,
                            status: status.unwrap_or_default(),
                            not_fully_idle: nfi.unwrap_or(0) != 0,
                            killed: killed.unwrap_or(0) != 0,
                            last_modified_time: lmt,
                            activity_detail,
                        },
                        title,
                    },
                );
            }
        }
    } else if let Ok(mut stmt) = conn.prepare(
        "SELECT conversation_id, title, workspace_uris, parent_conversation_id, nesting_depth, status, not_fully_idle, killed, last_modified_time \
         FROM conversation_summaries",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            let lmt = row
                .get::<_, Option<String>>(8)
                .ok()
                .flatten()
                .or_else(|| {
                    row.get::<_, Option<f64>>(8)
                        .ok()
                        .flatten()
                        .map(|f| f.to_string())
                });
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<i64>>(6)?,
                row.get::<_, Option<i64>>(7)?,
                lmt,
            ))
        }) {
            for (cid, title_opt, uris, parent_cid, depth, status, nfi, killed, lmt) in rows.flatten()
            {
                let has_parent = parent_cid.as_deref().is_some_and(|p| !p.trim().is_empty());
                let has_depth = depth.unwrap_or(0) > 0;
                let title = title_opt
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                map.insert(
                    cid,
                    SummaryEntry {
                        meta: SummaryMeta {
                            cwd: uris.as_deref().and_then(cwd_from_workspace_uris),
                            is_subagent: has_parent || has_depth,
                            status: status.unwrap_or_default(),
                            not_fully_idle: nfi.unwrap_or(0) != 0,
                            killed: killed.unwrap_or(0) != 0,
                            last_modified_time: lmt,
                            activity_detail: SummaryActivityDetail::default(),
                        },
                        title,
                    },
                );
            }
        }
    } else if let Ok(mut stmt) = conn.prepare(
        "SELECT conversation_id, workspace_uris, parent_conversation_id, nesting_depth \
         FROM conversation_summaries",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<i64>>(3)?,
            ))
        }) {
            for (cid, uris, parent_cid, depth) in rows.flatten() {
                let has_parent = parent_cid.as_deref().is_some_and(|p| !p.trim().is_empty());
                let has_depth = depth.unwrap_or(0) > 0;
                map.insert(
                    cid,
                    SummaryEntry {
                        meta: SummaryMeta {
                            cwd: uris.as_deref().and_then(cwd_from_workspace_uris),
                            is_subagent: has_parent || has_depth,
                            ..SummaryMeta::default()
                        },
                        title: None,
                    },
                );
            }
        }
        if let Ok(mut tstmt) =
            conn.prepare("SELECT conversation_id, title FROM conversation_summaries")
        {
            if let Ok(trows) = tstmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            }) {
                for (cid, title_opt) in trows.flatten() {
                    if let Some(title) = title_opt
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                    {
                        map.entry(cid).or_default().title = Some(title);
                    }
                }
            }
        }
    } else if let Ok(mut stmt) =
        conn.prepare("SELECT conversation_id, workspace_uris FROM conversation_summaries")
    {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        }) {
            for (cid, uris) in rows.flatten() {
                map.insert(
                    cid,
                    SummaryEntry {
                        meta: SummaryMeta {
                            cwd: uris.as_deref().and_then(cwd_from_workspace_uris),
                            ..SummaryMeta::default()
                        },
                        title: None,
                    },
                );
            }
        }
        if let Ok(mut tstmt) =
            conn.prepare("SELECT conversation_id, title FROM conversation_summaries")
        {
            if let Ok(trows) = tstmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            }) {
                for (cid, title_opt) in trows.flatten() {
                    if let Some(title) = title_opt
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                    {
                        map.entry(cid).or_default().title = Some(title);
                    }
                }
            }
        }
    }

    if let Ok(mut stmt) =
        conn.prepare("SELECT conversation_id, parent_id FROM conversation_parents")
    {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        }) {
            for (cid, parent_id) in rows.flatten() {
                if parent_id.as_deref().is_some_and(|p| !p.trim().is_empty()) {
                    map.entry(cid).or_default().meta.is_subagent = true;
                }
            }
        }
    }

    let arc = Arc::new(map);
    {
        let mut guard = summary_table_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.len() >= SUMMARY_CACHE_MAX_ROOTS && !guard.contains_key(&db) {
            guard.clear();
        }
        guard.insert(db, (sig, Arc::clone(&arc)));
    }
    arc
}

pub fn read_summary_meta(root: &Path, cid: &str) -> SummaryMeta {
    load_summary_table(root)
        .get(cid)
        .map(|entry| entry.meta.clone())
        .unwrap_or_default()
}

pub struct AntigravityParser;

pub fn conv_id_and_root(path: &Path) -> Option<(String, Option<PathBuf>)> {
    if let Some(logs_dir) = path
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == "logs"))
    {
        if let Some(sys_dir) = logs_dir
            .parent()
            .filter(|p| p.file_name().is_some_and(|n| n == ".system_generated"))
        {
            if let Some(conv_dir) = sys_dir.parent() {
                if let Some(cid) = conv_dir.file_name().and_then(|n| n.to_str()) {
                    if let Some(brain_dir) = conv_dir
                        .parent()
                        .filter(|p| p.file_name().is_some_and(|n| n == "brain"))
                    {
                        if let Some(root) = brain_dir.parent() {
                            return Some((cid.to_string(), Some(root.to_path_buf())));
                        }
                    }
                }
            }
        }
    }
    let cid = path.file_stem()?.to_str()?.to_string();
    Some((cid, None))
}

fn read_summary_title(root: &Path, cid: &str) -> Option<String> {
    load_summary_table(root)
        .get(cid)
        .and_then(|entry| entry.title.clone())
}

pub(crate) fn unwrap_user_request(content: &str) -> String {
    if let Some(start) = content.find("<USER_REQUEST>") {
        let rest = &content[start + "<USER_REQUEST>".len()..];
        let inner = if let Some(end) = rest.find("</USER_REQUEST>") {
            &rest[..end]
        } else {
            rest
        };
        return inner.trim().to_string();
    }
    content.trim().to_string()
}

/// Extracts uploaded image paths listed under Antigravity's `<ADDITIONAL_METADATA>`
/// block (`The user has uploaded N image(s):\n- /abs/path/uploaded_media_...`).
pub(crate) fn extract_uploaded_media_paths(content: &str) -> Vec<String> {
    const IMAGE_EXTS: &[&str] = &[
        "png", "jpg", "jpeg", "gif", "webp", "heic", "heif", "bmp", "tif", "tiff",
    ];
    let Some(meta_start) = content.find("<ADDITIONAL_METADATA>") else {
        return Vec::new();
    };
    let rest = &content[meta_start + "<ADDITIONAL_METADATA>".len()..];
    let meta = if let Some(meta_end) = rest.find("</ADDITIONAL_METADATA>") {
        &rest[..meta_end]
    } else {
        rest
    };

    let mut paths = Vec::new();
    let mut in_upload_list = false;
    for raw_line in meta.lines() {
        let line = raw_line.trim();
        if !in_upload_list {
            if line.starts_with("The user has uploaded ") && line.contains("image") {
                in_upload_list = true;
            }
            continue;
        }
        if let Some(item) = line.strip_prefix("- ") {
            let candidate = item.trim();
            let is_path = candidate.starts_with('/') || candidate.starts_with("~/");
            let ext = Path::new(candidate)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase());
            if is_path
                && ext.as_deref().is_some_and(|e| IMAGE_EXTS.contains(&e))
                && !paths.iter().any(|p| p == candidate)
            {
                paths.push(candidate.to_string());
            }
        } else {
            in_upload_list = false;
        }
    }
    paths
}

/// Unwraps `<USER_REQUEST>` while preserving uploaded image paths recorded in
/// `<ADDITIONAL_METADATA>` so conversation transcripts and media preview RPCs
/// retain user-attached images.
pub(crate) fn unwrap_user_request_with_media(content: &str) -> String {
    let body = unwrap_user_request(content);
    let media = extract_uploaded_media_paths(content);
    if media.is_empty() {
        return body;
    }
    let extra: Vec<String> = media
        .into_iter()
        .filter(|path| !body.contains(path.as_str()))
        .collect();
    if extra.is_empty() {
        return body;
    }
    if body.is_empty() {
        extra.join("\n")
    } else {
        format!("{body}\n{}", extra.join("\n"))
    }
}

pub(crate) fn is_human_user_row(entry: &Value) -> bool {
    let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
    if kind != "USER_INPUT" {
        return false;
    }
    if let Some(src) = entry.get("source").and_then(Value::as_str) {
        if matches!(
            src,
            "SYSTEM" | "SUBAGENT" | "BACKGROUND_TASK" | "SCHEDULE" | "TOOL"
        ) {
            return false;
        }
    }
    let raw = entry.get("content").and_then(Value::as_str).unwrap_or("");
    !raw.contains("<SYSTEM_MESSAGE>") || raw.contains("<USER_REQUEST>")
}

pub(crate) fn extract_planner_text(entry: &Value) -> String {
    for key in ["response", "text", "content", "message"] {
        if let Some(s) = entry.get(key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    String::new()
}

pub(crate) fn extract_error_text(entry: &Value) -> Option<String> {
    let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
    if kind == "ERROR_MESSAGE" || kind == "ERROR" {
        for key in ["error", "message", "content", "detail"] {
            if let Some(s) = entry.get(key).and_then(Value::as_str) {
                let t = s.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
        }
    }
    None
}

fn is_side_question_db(root: &Path, cid: &str) -> bool {
    let db = root.join("conversations").join(format!("{cid}.db"));
    let Ok(conn) = open_sqlite_ro_low_io(&db, 150) else {
        return false;
    };
    conn.query_row(
        "SELECT trajectory_type FROM trajectory_meta LIMIT 1",
        [],
        |r| r.get::<_, i64>(0),
    )
    .ok()
    .is_some_and(|t| t == SIDE_QUESTION_TRAJECTORY_TYPE)
}

fn summary_entry_fingerprint(entry: Option<&SummaryEntry>) -> [u8; 8] {
    let Some(e) = entry else {
        return 0u64.to_le_bytes();
    };
    let d = &e.meta.activity_detail;
    let flags = [
        u8::from(e.meta.is_subagent),
        u8::from(e.meta.not_fully_idle),
        u8::from(e.meta.killed),
        u8::from(d.has_raw_summary),
        u8::from(d.has_waiting_steps),
        u8::from(d.has_active_children),
        u8::from(d.has_running_subagents),
    ];
    let bg_bytes = d.background_task_count.to_le_bytes();
    let h = fnv1a_bytes(&[
        e.meta.cwd.as_deref().unwrap_or("").as_bytes(),
        e.meta.status.as_bytes(),
        e.meta
            .last_modified_time
            .as_deref()
            .unwrap_or("")
            .as_bytes(),
        e.title.as_deref().unwrap_or("").as_bytes(),
        &flags,
        &bg_bytes,
    ]);
    (h as u64).to_le_bytes()
}

fn antigravity_cache_stamp(
    path: &Path,
    mtime: f64,
    size: u64,
    summary_entry: Option<&SummaryEntry>,
) -> (i64, i64) {
    let mut extra_mtime: u64 = 0;
    let mut extra_size: u64 = size;
    if let Some((cid, Some(root))) = conv_id_and_root(path) {
        let conv_db = root.join("conversations").join(format!("{cid}.db"));
        if let Some(sig) = sqlite_file_sig(&conv_db) {
            extra_mtime ^= (sig.db_mtime_ns as u64).rotate_left(7);
            extra_mtime ^= (sig.wal_mtime_ns as u64).rotate_left(19);
            extra_size = extra_size
                .saturating_add(sig.db_len)
                .saturating_add(sig.wal_len);
        }
    }
    let sum_fp = summary_entry_fingerprint(summary_entry);
    let stamp_a = fnv1a_bytes(&[
        &mtime.to_bits().to_le_bytes(),
        &extra_mtime.to_le_bytes(),
        &sum_fp,
    ]);
    (stamp_a, extra_size as i64)
}

fn parse_transcript_raw(
    path: &Path,
    file_mtime: f64,
    size_bytes: u64,
    home: &Path,
    count_loops: bool,
    prefetched_summary: Option<Option<&SummaryEntry>>,
) -> Option<SessionInfo> {
    let (cid, root_opt) = conv_id_and_root(path)?;
    let (summary_opt, native_title) = if let Some(ref root) = root_opt {
        if is_side_question_db(root, &cid) {
            return None;
        }
        match prefetched_summary {
            Some(Some(entry)) => (Some(entry.meta.clone()), entry.title.clone()),
            Some(None) => (Some(SummaryMeta::default()), None),
            None => {
                let meta = read_summary_meta(root, &cid);
                let title = read_summary_title(root, &cid);
                (Some(meta), title)
            }
        }
    } else {
        (None, None)
    };
    if summary_opt.as_ref().is_some_and(|m| m.is_subagent) {
        return None;
    }
    let cwd = summary_opt
        .as_ref()
        .and_then(|m| m.cwd.clone())
        .unwrap_or_default();

    let bytes = std::fs::read(path).ok()?;
    let mut tracker = AntigravityTurnTracker::new();
    let mut first_user = String::new();
    let mut last_user = String::new();
    let mut last_agent = String::new();
    let mut last_real_agent = String::new();
    let mut last_user_pos: isize = -1;
    let mut last_agent_pos: isize = -1;
    let mut event_time: Option<f64> = None;
    let mut tail_error_code: Option<u64> = None;

    for (idx, entry) in super::antigravity_errors::rows(path, &bytes).enumerate() {
        if !entry.is_object() {
            continue;
        }
        if let Some(ts) = parse_json_timestamp(entry.get("timestamp"))
            .or_else(|| parse_json_timestamp(entry.get("created_at")))
        {
            event_time = Some(event_time.map_or(ts, |c| c.max(ts)));
        }

        let pos = idx as isize;
        let lineno = idx + 1;
        tracker.observe(&entry, lineno);
        let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
        if let Some(code) = entry.get("_db_http_status").and_then(Value::as_u64) {
            tail_error_code = Some(code);
        } else if kind == "USER_INPUT" || kind == "PLANNER_RESPONSE" {
            tail_error_code = None;
        }

        if is_human_user_row(&entry) {
            let text = tracker.row_user_text.clone();
            if !text.is_empty() {
                if first_user.is_empty() {
                    first_user = text.clone();
                }
                last_user = text;
                last_user_pos = pos;
                last_agent = last_real_agent.clone();
            }
        } else if kind == "PLANNER_RESPONSE" {
            let text = tracker.row_reply_text.clone();
            if !text.is_empty() {
                last_agent = text.clone();
                last_real_agent = text;
                last_agent_pos = pos;
            }
        } else if let Some(err_txt) = extract_error_text(&entry) {
            last_agent = err_txt;
            last_agent_pos = pos;
        }
    }

    if first_user.is_empty() {
        return None;
    }

    let status_tag = tracker.status_tag(summary_opt.as_ref(), &last_user);
    if status_tag == STATUS_ABORTED && !tracker.tail_error.is_empty() && last_agent.is_empty() {
        last_agent = tracker.tail_error.clone();
    }

    let anchor = if status_tag == STATUS_DONE {
        let step_part = tracker
            .tail_step_index
            .map(|s| format!("step:{s}"))
            .unwrap_or_else(|| tracker.tail_record.clone());
        format!("antigravity:done:{step_part}")
    } else if status_tag == STATUS_ABORTED {
        if summary_opt.as_ref().is_some_and(|s| s.killed) {
            let lmt = summary_opt
                .as_ref()
                .and_then(|s| s.last_modified_time.as_deref())
                .unwrap_or(&cid);
            format!("antigravity:killed:{lmt}")
        } else {
            let step_part = tracker
                .tail_step_index
                .map(|s| format!("step:{s}"))
                .unwrap_or_else(|| tracker.tail_record.clone());
            format!("antigravity:aborted:{step_part}")
        }
    } else {
        String::new()
    };
    let tail_text = if status_tag == STATUS_ABORTED {
        if !tracker.tail_error.is_empty() {
            tracker.tail_error.as_str()
        } else {
            last_agent.as_str()
        }
    } else {
        tracker.tail_reply.as_str()
    };
    let completion_id = completion_id_for(status_tag, &anchor, tail_text);
    let err_code_str = tail_error_code.map(|c| c.to_string()).unwrap_or_default();
    let err_kind_hint = if summary_opt.as_ref().is_some_and(|s| s.killed) {
        "user_interrupt"
    } else {
        tracker.tail_status.as_str()
    };
    let (terminal_error_kind, terminal_error_retryable) = terminal_error_evidence(
        status_tag,
        "antigravity",
        err_kind_hint,
        &err_code_str,
        tail_text,
    );

    let raw_role = if last_user_pos > last_agent_pos {
        Some("user")
    } else if last_agent_pos > last_user_pos {
        Some("assistant")
    } else {
        None
    };
    let clipped_first = clip_chars(&first_user, EXCERPT_LIMIT);
    let clipped_user = clip_chars(&last_user, EXCERPT_LIMIT);
    let clipped_agent = clip_chars(&last_agent, EXCERPT_LIMIT);
    let last_msg_role = normalize_last_msg_role(raw_role, &clipped_user, &clipped_agent);

    let (mtime, time_source) = effective_session_time(file_mtime, event_time);
    let short_id: String = cid.chars().take(8).collect();
    let fallback_title: String = native_title
        .as_deref()
        .unwrap_or(&first_user)
        .chars()
        .take(60)
        .collect();
    let loop_count = if count_loops {
        crate::loops::antigravity_from_bytes(&bytes).ok().flatten()
    } else {
        None
    };

    Some(SessionInfo {
        source: "antigravity".to_string(),
        id: cid,
        short_id,
        cwd_display: display_cwd(&cwd, home),
        cwd,
        mtime,
        display_time: format_message_time(mtime),
        time_source: time_source.to_string(),
        event_time,
        file_mtime,
        size_bytes,
        size_kb: size_bytes as f64 / 1024.0,
        native_title,
        fallback_title,
        status_tag: status_tag.to_string(),
        live: false,
        pid: None,
        pid_started_at: None,
        first_user_msg: clipped_first,
        last_user_msg: clipped_user,
        last_agent_msg: clipped_agent,
        last_msg_role,
        path: path.to_string_lossy().to_string(),
        loop_count,
        completion_id,
        terminal_error_kind,
        terminal_error_retryable,
        superseded_by: None,
    })
}

impl RuntimeParser for AntigravityParser {
    fn id(&self) -> &'static str {
        "antigravity"
    }

    fn scan_sessions(&self, opts: &ScanOptions) -> Result<Vec<SessionInfo>, String> {
        self.scan_projected(opts, true)
    }

    fn scan_projected(
        &self,
        opts: &ScanOptions,
        loop_count: bool,
    ) -> Result<Vec<SessionInfo>, String> {
        let mut files: Vec<(PathBuf, f64, u64)> = discover(&opts.home, 0.0)
            .into_iter()
            .filter_map(|p| file_mtime_and_size(&p).map(|(m, s)| (p, m, s)))
            .collect();
        files.sort_by(|a, b| b.1.total_cmp(&a.1));

        let scan_cap = opts.limit.saturating_mul(4).max(40);
        let candidates = &files[..files.len().min(scan_cap)];

        let mut summaries_by_root: HashMap<PathBuf, Arc<HashMap<String, SummaryEntry>>> =
            HashMap::new();
        let mut cache = SessionMetaCache::open(&opts.home);
        let mut pending_writes: Vec<CacheWrite> = Vec::new();
        let mut sessions: Vec<SessionInfo> = Vec::new();
        let mut misses: Vec<(&PathBuf, f64, u64, Option<SummaryEntry>)> = Vec::new();

        for entry in candidates {
            let cid_root = conv_id_and_root(&entry.0);
            let summary_entry: Option<SummaryEntry> = cid_root.as_ref().and_then(|(cid, root)| {
                root.as_ref().and_then(|r| {
                    summaries_by_root
                        .entry(r.clone())
                        .or_insert_with(|| load_summary_table(r))
                        .get(cid)
                        .cloned()
                })
            });
            let (stamp_a, stamp_b) =
                antigravity_cache_stamp(&entry.0, entry.1, entry.2, summary_entry.as_ref());
            if let Some(cached) = cache.as_ref().and_then(|c| {
                entry
                    .0
                    .to_str()
                    .and_then(|key| c.get("antigravity", key, stamp_a, stamp_b, loop_count))
            }) {
                if let Some(info) = cached {
                    let title_override = summary_entry.as_ref().map(|e| e.title.clone());
                    if let Some(done) = finalize_session(info, opts, title_override) {
                        sessions.push(done);
                    }
                }
            } else {
                misses.push((&entry.0, entry.1, entry.2, summary_entry));
            }
        }

        let workers = rayon::current_num_threads().clamp(1, 4);
        for chunk in misses.chunks(workers) {
            let parsed: Vec<_> = chunk
                .par_iter()
                .map(|(p, mtime, size, summary_entry)| {
                    let raw = parse_transcript_raw(
                        p,
                        *mtime,
                        *size,
                        &opts.home,
                        loop_count,
                        Some(summary_entry.as_ref()),
                    );
                    (*p, *mtime, *size, summary_entry.as_ref(), raw)
                })
                .collect();
            for (p, mtime, size, summary_entry, raw) in parsed {
                if cache.is_some() {
                    let (stamp_a, stamp_b) = antigravity_cache_stamp(p, mtime, size, summary_entry);
                    let payload = raw
                        .as_ref()
                        .and_then(|info| serde_json::to_string(info).ok());
                    pending_writes.push(CacheWrite {
                        key: p.to_string_lossy().to_string(),
                        stamp_a,
                        stamp_b,
                        is_empty: raw.is_none(),
                        payload,
                    });
                }
                if let Some(done) = raw.and_then(|info| finalize_session(info, opts, None)) {
                    sessions.push(done);
                }
            }
        }
        if let Some(cache) = cache.as_mut() {
            cache.put_batch("antigravity", loop_count, &pending_writes);
        }

        sessions.sort_by(|a, b| b.mtime.total_cmp(&a.mtime));
        sessions.truncate(opts.limit);
        Ok(sessions)
    }

    fn load_history(
        &self,
        _id: &str,
        history_path: &str,
        include_errors: bool,
    ) -> Result<Vec<ConversationMessage>, ApiError> {
        let bytes = std::fs::read(history_path).map_err(|e| {
            ApiError::not_found(format!(
                "cannot read Antigravity transcript {}: {e}",
                history_path
            ))
        })?;
        let mut messages: Vec<ConversationMessage> = Vec::new();
        for entry in super::antigravity_errors::rows(Path::new(history_path), &bytes) {
            if !entry.is_object() {
                continue;
            }
            let ts = parse_json_timestamp(entry.get("timestamp"))
                .or_else(|| parse_json_timestamp(entry.get("created_at")));
            let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
            if is_human_user_row(&entry) {
                let raw = entry.get("content").and_then(Value::as_str).unwrap_or("");
                let text = unwrap_user_request_with_media(raw);
                if !text.is_empty() {
                    messages.push(ConversationMessage {
                        role: "user",
                        text,
                        timestamp: ts,
                    });
                }
            } else if kind == "PLANNER_RESPONSE" {
                let text = extract_planner_text(&entry);
                if !text.is_empty()
                    && messages
                        .last()
                        .is_none_or(|m| m.role != "assistant" || m.text != text)
                {
                    messages.push(ConversationMessage {
                        role: "assistant",
                        text,
                        timestamp: ts,
                    });
                }
            } else if include_errors {
                if let Some(err_txt) = extract_error_text(&entry) {
                    messages.push(ConversationMessage {
                        role: "assistant",
                        text: err_txt,
                        timestamp: ts,
                    });
                }
            }
        }
        Ok(messages)
    }
}

#[cfg(test)]
mod uploaded_media_tests {
    use super::*;

    #[test]
    fn unwrap_user_request_with_media_preserves_uploaded_images_from_metadata() {
        let raw = "<USER_REQUEST>\n看下这张图\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-12T15:11:18+08:00.\n\nThe user has uploaded 2 image(s):\n- /tmp/brain/abc/.user_uploaded/uploaded_media_0_123.jpg\n- /tmp/brain/abc/.user_uploaded/uploaded_media_1_123.png\nYou can embed these images in an artifact.\n</ADDITIONAL_METADATA>";
        assert_eq!(unwrap_user_request(raw), "看下这张图");
        assert_eq!(
            unwrap_user_request_with_media(raw),
            "看下这张图\n/tmp/brain/abc/.user_uploaded/uploaded_media_0_123.jpg\n/tmp/brain/abc/.user_uploaded/uploaded_media_1_123.png"
        );
    }

    #[test]
    fn unwrap_user_request_with_media_handles_image_only_turn_and_deduplicates() {
        let raw = "<USER_REQUEST>\n\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe user has uploaded 1 image(s):\n- /tmp/brain/abc/.user_uploaded/uploaded_media_1.webp\n- /tmp/brain/abc/.user_uploaded/uploaded_media_1.webp\n</ADDITIONAL_METADATA>";
        assert_eq!(unwrap_user_request(raw), "");
        assert_eq!(
            unwrap_user_request_with_media(raw),
            "/tmp/brain/abc/.user_uploaded/uploaded_media_1.webp"
        );
    }
}
