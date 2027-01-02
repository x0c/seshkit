//! Versioned, read-only activity snapshots (`seshkit.activity/v1`).
//! Source-specific boundaries remain in runtime adapters.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use crate::parsers::codex;
use crate::transcript::{visit_codex_rows, TranscriptEvent};
use crate::{ApiError, EXIT_ERROR};

#[path = "runtimes/mod.rs"]
mod runtimes;

pub const ACTIVITY_SCHEMA: &str = "seshkit.activity/v1";

#[derive(Debug, Clone, Serialize)]
pub struct ActivitySnapshot {
    pub schema: &'static str,
    pub runtime: &'static str,
    pub id: String,
    pub state: &'static str,
    pub revision: String,
    pub events: Vec<ActivityEvent>,
    pub turns: Vec<Turn>,
}

impl ActivitySnapshot {
    pub fn invariants_hold(&self) -> bool {
        let contiguous = self
            .events
            .iter()
            .enumerate()
            .all(|(idx, ev)| ev.seq == idx + 1);
        let len = self.events.len();
        let valid_turns = self.turns.iter().all(|t| {
            t.start_seq >= 1
                && t.start_seq <= t.end_seq
                && t.end_seq <= len
                && matches!(
                    t.outcome.status,
                    "in_progress"
                        | "awaiting_input"
                        | "completed"
                        | "failed"
                        | "interrupted"
                        | "rejected"
                        | "unknown"
                )
        });
        contiguous && valid_turns && !self.revision.is_empty()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ActivityEvent {
    pub seq: usize,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub ts: Option<f64>,
    pub turn_id: Option<String>,
    pub message_id: Option<String>,
    pub origin: Option<&'static str>,
    pub evidence: Evidence,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_chars: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_chars: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_count: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub media_types: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_input: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_output: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<ToolResultOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<EventError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interaction: Option<Interaction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal: Option<Outcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_link: Option<&'static str>,
}

impl ActivityEvent {
    pub(super) fn base(
        seq: usize,
        kind: &'static str,
        ts: Option<f64>,
        evidence: Evidence,
    ) -> Self {
        Self {
            seq,
            kind,
            ts,
            turn_id: None,
            message_id: None,
            origin: None,
            evidence,
            text: None,
            name: None,
            call_id: None,
            stop_reason: None,
            phase: None,
            model: None,
            reasoning_effort: None,
            output_chars: None,
            thinking_chars: None,
            media_count: None,
            media_types: Vec::new(),
            raw_input: None,
            raw_output: None,
            result: None,
            error: None,
            usage: None,
            interaction: None,
            terminal: None,
            turn_link: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Evidence {
    pub origin: &'static str,
    pub record: Option<String>,
    pub field: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct Turn {
    // This ID is native when present; ranges, not generated pseudo-IDs,
    // identify provisional turns within a revision.
    pub turn_id: Option<String>,
    pub start_seq: usize,
    pub end_seq: usize,
    pub outcome: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_chars: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_chars: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub status: &'static str,
    pub evidence: Evidence,
    pub stop_reason: Option<String>,
    pub error: Option<NativeError>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NativeError {
    pub message: Option<String>,
    pub code: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EventError {
    pub kind: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub evidence: Evidence,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolResultOutcome {
    pub status: &'static str,
    pub evidence: Evidence,
}

#[derive(Debug, Clone, Serialize)]
pub struct Usage {
    pub model: Option<String>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed: Option<String>,
    pub evidence: Evidence,
}

#[derive(Debug, Clone, Serialize)]
pub struct Interaction {
    pub purpose: &'static str,
    pub resolution: &'static str,
    pub request_id: Option<String>,
    pub evidence: Evidence,
}

#[derive(Debug, Clone, Default)]
pub(super) struct MediaInfo {
    pub count: usize,
    pub types: Vec<String>,
}

impl MediaInfo {
    pub(super) fn add_type(&mut self, media_type: &str) {
        let normalized = media_type.trim().to_ascii_lowercase();
        let label = if normalized.is_empty() {
            "media".to_owned()
        } else {
            normalized
        };
        self.count += 1;
        if !self.types.iter().any(|existing| existing == &label) {
            self.types.push(label);
        }
    }

    pub(super) fn add_image_mime_for_path(&mut self, path: &str) -> bool {
        if let Some(mime) = image_mime_from_path(path) {
            self.add_type(mime);
            true
        } else {
            false
        }
    }

    pub(super) fn merge_text_paths(&mut self, text: &str) {
        let (count, types) = detect_media_in_text(text);
        if count == 0 {
            return;
        }
        // Only add path-inferred media when native blocks did not already cover them.
        if self.count == 0 {
            self.count = count;
            self.types = types;
        } else {
            for t in types {
                if !self.types.iter().any(|existing| existing == &t) {
                    self.types.push(t);
                }
            }
        }
    }

    pub(super) fn merge_value_paths(&mut self, val: &Value) {
        let mut seen = Vec::new();
        collect_media_paths_from_value(val, &mut seen, 0);
        if seen.is_empty() {
            return;
        }
        let mut path_types = Vec::new();
        for p in &seen {
            if let Some(mime) = image_mime_from_path(p) {
                if !path_types.iter().any(|x| x == mime) {
                    path_types.push(mime.to_owned());
                }
            }
        }
        if self.count == 0 {
            self.count = seen.len();
            self.types = path_types;
        } else {
            for t in path_types {
                if !self.types.iter().any(|x| x == &t) {
                    self.types.push(t);
                }
            }
        }
    }

    pub(super) fn apply_to(&self, ev: &mut ActivityEvent) {
        if self.count > 0 {
            ev.media_count = Some(self.count);
            ev.media_types = self.types.clone();
        }
    }
}

fn image_mime_from_path(raw: &str) -> Option<&'static str> {
    let trimmed = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '(' | ')' | '[' | ']' | ',' | ';'));
    if trimmed.len() < 5 || trimmed.len() > 512 {
        return None;
    }
    // Strip optional URL query or fragment.
    let without_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let lower = without_query.to_ascii_lowercase();
    let (stem, mime) = if let Some(s) = lower.strip_suffix(".png") {
        (s, "image/png")
    } else if let Some(s) = lower.strip_suffix(".jpg") {
        (s, "image/jpeg")
    } else if let Some(s) = lower.strip_suffix(".jpeg") {
        (s, "image/jpeg")
    } else if let Some(s) = lower.strip_suffix(".webp") {
        (s, "image/webp")
    } else if let Some(s) = lower.strip_suffix(".gif") {
        (s, "image/gif")
    } else {
        return None;
    };
    if stem.is_empty() {
        return None;
    }
    let has_path_shape = without_query.contains('/')
        || without_query.contains('\\')
        || without_query.starts_with('~')
        || without_query.starts_with("./");
    let has_filename = stem
        .rsplit(['/', '\\'])
        .next()
        .is_some_and(|seg| !seg.is_empty() && seg != ".");
    (has_path_shape && has_filename).then_some(mime)
}

/// Detect image file path references (`.png/.jpg/.jpeg/.webp/.gif`) in message text.
pub fn detect_media_in_text(text: &str) -> (usize, Vec<String>) {
    if text.is_empty() {
        return (0, Vec::new());
    }
    let mut seen_paths: Vec<String> = Vec::new();
    let mut types: Vec<String> = Vec::new();
    for raw_tok in text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';'
            )
    }) {
        if raw_tok.is_empty() {
            continue;
        }
        let candidate = raw_tok
            .strip_prefix("file://")
            .unwrap_or(raw_tok)
            .trim_start_matches('-');
        if let Some(mime) = image_mime_from_path(candidate) {
            let norm = candidate.to_owned();
            if !seen_paths.iter().any(|p| p == &norm) {
                seen_paths.push(norm);
                if !types.iter().any(|t| t == mime) {
                    types.push(mime.to_owned());
                }
            }
        }
    }
    (seen_paths.len(), types)
}

fn collect_media_paths_from_value(val: &Value, seen: &mut Vec<String>, depth: usize) {
    if depth > 4 || seen.len() >= 32 {
        return;
    }
    match val {
        Value::String(s) => {
            if s.len() <= 16_384 {
                for raw_tok in s.split(|c: char| {
                    c.is_whitespace()
                        || matches!(
                            c,
                            '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';'
                        )
                }) {
                    let candidate = raw_tok.strip_prefix("file://").unwrap_or(raw_tok);
                    if image_mime_from_path(candidate).is_some()
                        && !seen.iter().any(|p| p == candidate)
                    {
                        seen.push(candidate.to_owned());
                        if seen.len() >= 32 {
                            return;
                        }
                    }
                }
            }
        }
        Value::Array(items) => {
            for item in items.iter().take(64) {
                collect_media_paths_from_value(item, seen, depth + 1);
            }
        }
        Value::Object(map) => {
            for (k, v) in map.iter().take(64) {
                if k == "source" || k == "data" || k == "b64_json" {
                    continue;
                }
                collect_media_paths_from_value(v, seen, depth + 1);
            }
        }
        _ => {}
    }
}

pub(super) fn is_permission_denial_text(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    low.contains("the user doesn't want to proceed")
        || low.contains("user rejected")
        || low.contains("rejected by user")
        || low.contains("user declined")
        || low.contains("tool use was rejected")
        || low.contains("permission denied")
        || low.contains("approval denied")
        || low.contains("blocked by approval policy")
        || low.contains("denied by policy")
}

/// Classify user message provenance from generic protocol envelopes and optional
/// native origin markers. Never returns downstream product names.
pub fn classify_user_origin(raw_text: &str, native_origin: Option<&str>) -> &'static str {
    let native = native_origin
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());

    if let Some(ref orig) = native {
        match orig.as_str() {
            "system" | "background_task" | "schedule" | "tool" | "task-notification"
            | "internal" => return "system",
            "subagent" | "delegation" | "delegation_callback" => return "delegation_callback",
            "peer" | "peer_message" | "agent" => return "peer_message",
            "handoff" | "handoff_notice" => return "handoff_notice",
            "setting_change" | "settings" => return "setting_change",
            "injected" | "context" | "environment" | "skill" => return "injected",
            "human" | "user" | "user_explicit" | "user_input" => {}
            _ => {
                let by_text = classify_user_origin_text(raw_text);
                return if by_text == "human" {
                    "unknown"
                } else {
                    by_text
                };
            }
        }
    }

    classify_user_origin_text(raw_text)
}

fn classify_user_origin_text(raw_text: &str) -> &'static str {
    let trimmed = raw_text.trim();
    if trimmed.is_empty() {
        return "unknown";
    }
    let low = trimmed.to_ascii_lowercase();

    // Handoff / session continuation notices.
    if low.starts_with("this session has been handed off")
        || low.starts_with("continuing from previous session")
        || low.starts_with("[handoff")
        || low.starts_with("<handoff")
        || low.starts_with("[previous conversation summary]:")
        || low.contains("this session is being continued from a previous conversation")
    {
        return "handoff_notice";
    }

    // Setting change notifications.
    if low.starts_with("the user changed setting")
        || low.starts_with("the user updated setting")
        || low.starts_with("[setting change")
        || low.starts_with("<setting-change")
    {
        return "setting_change";
    }

    // Peer agent relays.
    if low.starts_with("[from agent ")
        || low.starts_with("[from peer ")
        || low.starts_with("[peer message")
        || low.starts_with("<agent-message")
        || low.starts_with("<peer-message")
    {
        return "peer_message";
    }

    // Delegation / subagent / background task callbacks.
    if low.starts_with("<task-notification>")
        || low.starts_with("<task_notification>")
        || low.starts_with("[subagent")
        || low.starts_with("[delegation")
        || low.starts_with("[background task")
        || low.starts_with("[worker")
        || (low.starts_with('[')
            && low
                .chars()
                .take(120)
                .collect::<String>()
                .contains(" callback]"))
    {
        return "delegation_callback";
    }

    // System messages / reminders / command caveats.
    if (low.starts_with("<system_message>") && !low.contains("<user_request>"))
        || low.starts_with("<system-reminder>")
        || low.starts_with("<system_reminder>")
        || low.starts_with("<local-command-stdout>")
        || low.starts_with("<local-command-caveat>")
        || low.starts_with("<turn_aborted>")
        || low.starts_with("base directory for this skill:")
    {
        return "system";
    }

    // Injected context / instructions / metadata envelopes.
    if low.starts_with("<environment_context>")
        || low.starts_with("<permissions instructions>")
        || low.starts_with("<instructions>")
        || low.starts_with("# agents.md instructions")
        || low.starts_with("<skill>")
        || low.starts_with("<skill ")
        || low.starts_with("<additional_metadata>")
        || low.starts_with("<ide_opened_file>")
        || low.starts_with("<ide_selection>")
        || low.starts_with("<extremely_important>")
    {
        return "injected";
    }

    "human"
}

pub(super) fn label(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

pub(super) fn line_evidence(origin: &'static str, line: usize, field: &'static str) -> Evidence {
    Evidence {
        origin,
        record: Some(format!("line:{line}")),
        field,
    }
}

pub fn classify_error_kind(code: Option<&str>, message: &str) -> &'static str {
    let code_low = code.unwrap_or("").to_ascii_lowercase();
    let msg_low = message.to_ascii_lowercase();
    let has = |needle: &str| code_low.contains(needle) || msg_low.contains(needle);

    if has("handoff_terminated")
        || has("terminated by handoff")
        || has("session handed off")
        || has("handed off")
        || has("handoff complete")
    {
        "handoff_terminated"
    } else if has("premature_stop")
        || has("premature stop")
        || has("stopped early")
        || has("incomplete response")
        || has("unexpected stop")
        || has("turn ended without completion")
    {
        "premature_stop"
    } else if has("usage_limit")
        || has("insufficient_quota")
        || has("quota")
        || has("session limit")
        || has("insufficient credit")
        || has("billing")
    {
        "quota_exhausted"
    } else if has("rate_limit") || has("rate limit") || has("too many requests") || has("429") {
        "rate_limited"
    } else if has("authentication")
        || has("unauthorized")
        || has("invalid_api_key")
        || has("forbidden")
        || code_low == "401"
        || code_low == "403"
    {
        "auth"
    } else if has("context_length")
        || has("context_window")
        || has("context overflow")
        || has("prompt is too long")
        || has("max_tokens")
    {
        "context_length"
    } else if has("overloaded") || code_low == "529" || code_low == "503" {
        "provider_overloaded"
    } else if has("policy") || has("content_filter") || has("safety") {
        "policy_blocked"
    } else if has("interrupted") || has("aborted") || has("cancelled") || has("canceled") {
        "user_interrupt"
    } else if has("timed out") || has("timeout") || has("deadline exceeded") {
        "timeout"
    } else if has("provider")
        || has("api_error")
        || has("apierror")
        || code_low == "500"
        || code_low == "502"
    {
        "provider_error"
    } else {
        "unknown"
    }
}

pub(super) fn finish_snapshot(
    runtime: &'static str,
    id: &str,
    revision_hash: u64,
    events: Vec<ActivityEvent>,
    turns: Vec<Turn>,
) -> ActivitySnapshot {
    let state = if events.is_empty() {
        "empty"
    } else {
        "available"
    };
    ActivitySnapshot {
        schema: ACTIVITY_SCHEMA,
        runtime,
        id: id.to_owned(),
        state,
        revision: format!("{revision_hash:016x}"),
        events,
        turns,
    }
}

/// Capture the opened file length once and truncate to the last committed newline.
pub(super) fn read_committed_jsonl(path: &Path, id: &str) -> Result<(Vec<u8>, u64), ApiError> {
    let mut file = std::fs::File::open(path).map_err(unreadable)?;
    let before = file.metadata().map_err(unreadable)?;
    let len = before.len();
    let mut bytes = Vec::new();
    (&mut file)
        .take(len)
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    let after = file.metadata().map_err(unreadable)?;
    if bytes.len() as u64 != len
        || after.len() != len
        || before.modified().ok() != after.modified().ok()
    {
        return Err(ApiError::new(
            "history_changed",
            "history changed during activity read",
            EXIT_ERROR,
        ));
    }
    bytes.truncate(
        bytes
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |at| at + 1),
    );
    let mut hash = DefaultHasher::new();
    path.hash(&mut hash);
    id.hash(&mut hash);
    bytes.hash(&mut hash);
    Ok((bytes, hash.finish()))
}

pub(super) fn unreadable(error: impl std::fmt::Display) -> ApiError {
    ApiError::not_found(format!("cannot read activity history: {error}"))
}

impl Outcome {
    fn in_progress(origin: &'static str, line: usize, field: &'static str) -> Self {
        Self {
            status: "in_progress",
            evidence: line_evidence(origin, line, field),
            stop_reason: None,
            error: None,
        }
    }

    fn terminal(status: &'static str, payload: &Value, line: usize) -> Self {
        let explicit_error = codex::task_complete_error_text(payload);
        let error = (status != "completed").then(|| NativeError {
            message: explicit_error.or_else(|| {
                label(&payload["message"])
                    .or_else(|| label(&payload["reason"]))
                    .map(str::to_owned)
            }),
            code: label(&payload["error"]["code"])
                .or_else(|| label(&payload["codex_error_info"]))
                .or_else(|| label(&payload["error"]["codex_error_info"]))
                .map(str::to_owned),
        });
        Self {
            status,
            evidence: line_evidence("native", line, "payload.type"),
            stop_reason: label(&payload["reason"]).map(str::to_owned),
            error,
        }
    }
}

fn codex_message_phase(entry: &Value, end: Option<&'static str>) -> Option<&'static str> {
    let payload = &entry["payload"];
    let raw = match (entry["type"].as_str(), payload["type"].as_str()) {
        (Some("response_item"), Some("message")) => payload.get("phase").and_then(Value::as_str),
        (Some("event_msg"), Some("item_completed")) => payload
            .get("item")
            .and_then(|item| item.get("phase"))
            .and_then(Value::as_str),
        (Some("event_msg"), Some("task_complete")) if end == Some("completed") => {
            return Some("final_answer");
        }
        _ => None,
    };
    match raw {
        Some("commentary") => Some("commentary"),
        Some("final_answer") => Some("final_answer"),
        _ => None,
    }
}

fn codex_media_from_entry(entry: &Value) -> MediaInfo {
    let mut media = MediaInfo::default();
    if let Some(arr) = entry["payload"]["content"].as_array() {
        for block in arr {
            match block["type"].as_str() {
                Some("input_image" | "image_url" | "image") => {
                    let mime = block["image_url"]
                        .as_str()
                        .or_else(|| block["url"].as_str())
                        .and_then(|u| {
                            u.strip_prefix("data:")
                                .and_then(|r| r.split(';').next())
                                .filter(|m| !m.is_empty())
                        })
                        .unwrap_or("image");
                    media.add_type(mime);
                }
                Some("input_file" | "file") => {
                    media.add_type(label(&block["mime_type"]).unwrap_or("document"));
                }
                _ => {}
            }
        }
    }
    media
}

#[derive(Default)]
struct CodexActivity {
    events: Vec<ActivityEvent>,
    turns: Vec<Turn>,
    active: Option<usize>,
    pending_questions: HashMap<String, usize>,
    current_model: Option<String>,
    current_effort: Option<String>,
}

impl CodexActivity {
    fn start(&mut self, id: Option<&str>, outcome: Outcome) {
        let start = self.events.len() + 1;
        self.turns.push(Turn {
            turn_id: id.map(str::to_owned),
            start_seq: start,
            end_seq: start - 1,
            outcome,
            model: self.current_model.clone(),
            reasoning_effort: self.current_effort.clone(),
            output_chars: None,
            thinking_chars: None,
        });
        self.active = Some(self.turns.len() - 1);
        self.pending_questions.clear();
    }

    fn row(&mut self, line: usize, entry: &Value, events: Vec<TranscriptEvent>) -> bool {
        let payload = &entry["payload"];
        let entry_type = entry["type"].as_str().unwrap_or("");
        let payload_type = payload["type"].as_str().unwrap_or("");

        // Track configured model & reasoning effort from Codex turn_context.
        if entry_type == "turn_context" {
            if let Some(m) = label(&payload["model"])
                .or_else(|| label(&payload["collaboration_mode"]["settings"]["model"]))
            {
                self.current_model = Some(m.to_owned());
            }
            if let Some(eff) = label(&payload["effort"])
                .or_else(|| label(&payload["reasoning_effort"]))
                .or_else(|| label(&payload["collaboration_mode"]["settings"]["reasoning_effort"]))
            {
                self.current_effort = Some(eff.to_owned());
            }
            if let Some(i) = self.active {
                if self.current_model.is_some() {
                    self.turns[i].model = self.current_model.clone();
                }
                if self.current_effort.is_some() {
                    self.turns[i].reasoning_effort = self.current_effort.clone();
                }
            }
            return false;
        }

        // First-class compaction event for Codex compacted markers.
        if entry_type == "compacted" || matches!(payload_type, "compacted" | "context_compacted") {
            let seq = self.events.len() + 1;
            let mut ev = ActivityEvent::base(
                seq,
                "compaction",
                crate::parsers::parse_json_timestamp(entry.get("timestamp")),
                line_evidence("native", line, "payload.type"),
            );
            ev.turn_id = self
                .active
                .and_then(|i| self.turns[i].turn_id.clone())
                .or_else(|| label(&payload["turn_id"]).map(str::to_owned));
            ev.model = self.current_model.clone();
            ev.reasoning_effort = self.current_effort.clone();
            ev.text = label(&payload["message"])
                .or_else(|| label(&payload["summary"]))
                .or_else(|| label(&entry["message"]))
                .map(str::to_owned);
            let mut meta = serde_json::Map::new();
            if let Some(trigger) = payload.get("trigger") {
                meta.insert("trigger".into(), trigger.clone());
            }
            if let Some(arr) = payload["replacement_history"].as_array() {
                meta.insert("replacement_history_len".into(), arr.len().into());
            }
            if !meta.is_empty() {
                ev.raw_input = Some(Value::Object(meta));
            }
            ev.turn_link = Some(if self.active.is_some() {
                "attached"
            } else {
                "unassigned"
            });
            self.events.push(ev);
            if let Some(i) = self.active {
                self.turns[i].end_seq = self.events.len();
            }
            return false;
        }

        let id = label(&payload["turn_id"]);
        let start = codex::turn::is_start(entry);
        let end = codex::turn::terminal_kind(entry);
        let user_origins: Vec<&'static str> = events
            .iter()
            .filter(|e| e.event_type == "user_message")
            .map(|e| classify_user_origin(e.text.as_deref().unwrap_or(""), None))
            .collect();
        let is_human = user_origins.contains(&"human");
        let is_any_user = !user_origins.is_empty();
        if start {
            let outcome = Outcome::in_progress("native", line, "payload.type");
            if let Some(active) = self.active.filter(|&i| {
                let t = &self.turns[i];
                t.outcome.status == "in_progress"
                    && ((t.turn_id.is_none() && t.outcome.evidence.origin == "inferred")
                        || (id.is_some() && t.turn_id.as_deref() == id))
            }) {
                self.turns[active].turn_id = id.map(str::to_owned);
                self.turns[active].outcome = outcome;
            } else {
                self.start(id, outcome);
            }
        } else if (is_human || (is_any_user && self.active.is_none()))
            && self.active.is_none_or(|i| {
                let t = &self.turns[i];
                t.outcome.status != "in_progress"
                    || t.turn_id.as_deref().zip(id).is_some_and(|(a, b)| a != b)
            })
        {
            self.start(id, Outcome::in_progress("inferred", line, "user_message"));
        }

        let active = self.active.filter(|&i| {
            let t = &self.turns[i];
            if !matches!(t.outcome.status, "in_progress" | "awaiting_input") {
                return false;
            }
            let bound = t.turn_id.as_deref();
            if end.is_some() {
                return bound == id;
            }
            bound.zip(id).is_none_or(|(a, b)| a == b)
        });
        let turn_id = active
            .and_then(|i| self.turns[i].turn_id.clone())
            .or_else(|| id.map(str::to_owned));
        let native_message_id = (entry["type"] == "response_item" && payload["type"] == "message")
            .then(|| label(&payload["id"]))
            .flatten();
        if start {
            self.lifecycle(
                line,
                entry,
                turn_id.clone(),
                "turn_start",
                None,
                None,
                active.is_some(),
            );
        }
        let terminal_outcome = end.map(|status| Outcome::terminal(status, payload, line));
        let terminal_event_error = terminal_outcome.as_ref().and_then(|out| {
            let err = out.error.as_ref()?;
            let msg = err.message.clone().or_else(|| err.code.clone())?;
            let kind = if out.status == "interrupted" {
                "user_interrupt"
            } else {
                classify_error_kind(err.code.as_deref(), &msg)
            };
            Some(EventError {
                kind,
                message: msg,
                code: err.code.clone(),
                evidence: line_evidence("native", line, "payload"),
            })
        });

        let visible = end.is_none() || (end == Some("completed") && active.is_some());
        let phase = codex_message_phase(entry, end);
        let mut attached_error_to_text = false;
        let native_media = codex_media_from_entry(entry);
        let mut user_idx = 0usize;
        if visible {
            for atom in events {
                let seq = self.events.len() + 1;
                let call_id = atom.call_id.or(atom.id);
                let mut ev = ActivityEvent::base(
                    seq,
                    atom.event_type,
                    atom.ts,
                    line_evidence("native", line, "payload"),
                );
                ev.turn_id = turn_id.clone();
                ev.message_id = native_message_id.map(str::to_owned);
                ev.model = self.current_model.clone();
                ev.reasoning_effort = self.current_effort.clone();
                if atom.event_type == "user_message" {
                    ev.origin = Some(user_origins.get(user_idx).copied().unwrap_or("unknown"));
                    user_idx += 1;
                }
                if ev.kind == "assistant_message" {
                    ev.phase = phase;
                }
                ev.text = atom.text;
                if let Some(ref txt) = ev.text {
                    let chars = txt.chars().count();
                    if ev.kind == "assistant_message" {
                        ev.output_chars = Some(chars);
                        if let Some(i) = active {
                            self.turns[i].output_chars =
                                Some(self.turns[i].output_chars.unwrap_or(0) + chars);
                        }
                    } else if ev.kind == "thinking" {
                        ev.thinking_chars = Some(chars);
                        if let Some(i) = active {
                            self.turns[i].thinking_chars =
                                Some(self.turns[i].thinking_chars.unwrap_or(0) + chars);
                        }
                    }
                }
                ev.name = atom.name;
                ev.call_id = call_id.clone();
                ev.raw_input = atom.input;
                ev.raw_output = atom.output;
                ev.turn_link = Some(if active.is_some() {
                    "attached"
                } else {
                    "unassigned"
                });

                if ev.kind == "user_message" {
                    let mut media = native_media.clone();
                    if let Some(ref txt) = ev.text {
                        media.merge_text_paths(txt);
                    }
                    media.apply_to(&mut ev);
                } else if matches!(ev.kind, "tool_call" | "tool_result") {
                    let mut media = MediaInfo::default();
                    if let Some(ref v) = ev.raw_input {
                        media.merge_value_paths(v);
                    }
                    if let Some(ref v) = ev.raw_output {
                        media.merge_value_paths(v);
                    }
                    media.apply_to(&mut ev);
                }

                if ev.kind == "tool_call"
                    && matches!(
                        ev.name.as_deref(),
                        Some("request_user_input" | "request_user_input_async")
                    )
                {
                    let is_sync = ev.name.as_deref() == Some("request_user_input");
                    ev.interaction = Some(Interaction {
                        purpose: "question",
                        resolution: "pending",
                        request_id: call_id.clone(),
                        evidence: line_evidence("native", line, "payload.name"),
                    });
                    if is_sync {
                        if let Some(cid) = call_id {
                            self.pending_questions.insert(cid, seq - 1);
                        }
                    }
                } else if ev.kind == "tool_result" {
                    if let Some(cid) = call_id.as_deref() {
                        if let Some(q_idx) = self.pending_questions.remove(cid) {
                            let answered = ev
                                .raw_output
                                .as_ref()
                                .and_then(|v| {
                                    v.as_str()
                                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                                        .or_else(|| Some(v.clone()))
                                })
                                .is_some_and(|v| v.get("answers").is_some());
                            if let Some(inter) = self.events[q_idx].interaction.as_mut() {
                                inter.resolution = if answered { "answered" } else { "unknown" };
                            }
                        }
                    }
                    let out_str = ev
                        .raw_output
                        .as_ref()
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if !out_str.is_empty() && is_permission_denial_text(out_str) {
                        ev.interaction = Some(Interaction {
                            purpose: "permission",
                            resolution: "denied",
                            request_id: call_id.clone(),
                            evidence: line_evidence("native", line, "payload.output"),
                        });
                    }
                }
                if ev.kind == "assistant_message"
                    && terminal_event_error.is_some()
                    && active.is_some()
                {
                    ev.error = terminal_event_error.clone();
                    attached_error_to_text = true;
                }
                self.events.push(ev);
            }
        }
        if let Some(outcome) = terminal_outcome {
            let lifecycle_err = (!attached_error_to_text && active.is_some())
                .then(|| terminal_event_error.clone())
                .flatten();
            self.lifecycle(
                line,
                entry,
                turn_id,
                "turn_end",
                Some(outcome.clone()),
                lifecycle_err,
                active.is_some(),
            );
            if let Some(i) = active {
                self.turns[i].outcome = outcome;
                self.active = None;
                self.pending_questions.clear();
            }
        }
        if let Some(i) = active {
            self.turns[i].end_seq = self.events.len();
            if self.active == Some(i) {
                if !self.pending_questions.is_empty() {
                    self.turns[i].outcome.status = "awaiting_input";
                    self.turns[i].outcome.evidence = line_evidence("native", line, "payload.name");
                } else if self.turns[i].outcome.status == "awaiting_input" {
                    self.turns[i].outcome.status = "in_progress";
                }
            }
        }
        visible
    }

    #[allow(clippy::too_many_arguments)]
    fn lifecycle(
        &mut self,
        line: usize,
        entry: &Value,
        turn_id: Option<String>,
        kind: &'static str,
        terminal: Option<Outcome>,
        error: Option<EventError>,
        attached: bool,
    ) {
        let mut ev = ActivityEvent::base(
            self.events.len() + 1,
            kind,
            crate::parsers::parse_json_timestamp(entry.get("timestamp")),
            line_evidence("native", line, "payload.type"),
        );
        ev.turn_id = turn_id;
        ev.model = self.current_model.clone();
        ev.reasoning_effort = self.current_effort.clone();
        ev.terminal = terminal;
        ev.error = error;
        ev.turn_link = Some(if attached { "attached" } else { "unassigned" });
        self.events.push(ev);
    }
}

/// Read an activity snapshot from an explicitly selected history. A revision
/// identifies committed source bytes in this build; it is not a cursor or a
/// persistent generation and cannot establish continuity after a rewrite.
pub fn read_activity(runtime: &str, id: &str, path: &Path) -> Result<ActivitySnapshot, ApiError> {
    if id.trim().is_empty() {
        return Err(ApiError::usage(
            "activity requires a full native session ID",
        ));
    }
    match runtime {
        "codex" => {
            let (bytes, hash) = read_committed_jsonl(path, id)?;
            let mut activity = CodexActivity::default();
            visit_codex_rows(&bytes, |line, entry, events| {
                activity.row(line, entry, events)
            });
            Ok(finish_snapshot(
                "codex",
                id,
                hash,
                activity.events,
                activity.turns,
            ))
        }
        "claude" => runtimes::read_claude(id, path),
        "pi" => runtimes::read_pi(id, path),
        "antigravity" => runtimes::read_antigravity(id, path),
        "opencode" => runtimes::read_opencode(id, path),
        "cursor" => runtimes::read_cursor(id, path),
        _ => Err(ApiError::new(
            "unsupported",
            format!("activity snapshots are not available for {runtime}"),
            EXIT_ERROR,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{classify_error_kind, classify_user_origin, detect_media_in_text, read_activity};
    use serde_json::{json, Value};

    fn write_temp_jsonl(tag: &str, lines: &[Value]) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "seshkit-snap-{tag}-{}-{nonce}.jsonl",
            std::process::id()
        ));
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn origin_error_and_media_classifiers_cover_generic_envelopes() {
        assert_eq!(
            classify_user_origin("Fix the failing test", Some("human")),
            "human"
        );
        assert_eq!(
            classify_user_origin("Fix the failing test", Some("USER_EXPLICIT")),
            "human"
        );
        assert_eq!(
            classify_user_origin("[from agent worker] patch ready", Some("USER_EXPLICIT")),
            "peer_message"
        );
        assert_eq!(
            classify_user_origin("[from agent worker] patch ready", Some("human")),
            "peer_message"
        );
        assert_eq!(
            classify_user_origin("<task-notification>done</task-notification>", None),
            "delegation_callback"
        );
        assert_eq!(
            classify_user_origin("[subagent callback] finished", None),
            "delegation_callback"
        );
        assert_eq!(
            classify_user_origin("This session has been handed off to a new worker", None),
            "handoff_notice"
        );
        assert_eq!(
            classify_user_origin("The user changed setting effort=high", None),
            "setting_change"
        );
        assert_eq!(
            classify_user_origin("<environment_context>cwd=/tmp</environment_context>", None),
            "injected"
        );
        assert_eq!(
            classify_user_origin("<system-reminder>keep concise</system-reminder>", None),
            "system"
        );
        assert_eq!(
            classify_user_origin("hello", Some("SUBAGENT")),
            "delegation_callback"
        );

        assert_eq!(
            classify_error_kind(Some("handoff_terminated"), "session handed off"),
            "handoff_terminated"
        );
        assert_eq!(
            classify_error_kind(None, "premature stop without final answer"),
            "premature_stop"
        );

        let (count, types) = detect_media_in_text(
            "Check /tmp/a.png and ~/shots/b.JPG plus /tmp/a.png again and ./c.webp",
        );
        assert_eq!(count, 3);
        assert_eq!(types, vec!["image/png", "image/jpeg", "image/webp"]);
    }

    #[test]
    fn codex_activity_propagates_model_effort_compaction_media_and_permission_denial() {
        let path = write_temp_jsonl(
            "codex-eval",
            &[
                json!({"type":"turn_context","timestamp":"2026-12-20T10:00:00Z","payload":{"model":"gpt-5.4","effort":"high"}}),
                json!({"type":"event_msg","timestamp":"2026-12-20T10:00:01Z","payload":{"type":"task_started","turn_id":"t1"}}),
                json!({"type":"response_item","timestamp":"2026-12-20T10:00:02Z","payload":{"type":"message","role":"user","turn_id":"t1","content":[{"type":"input_text","text":"Check /tmp/screen.png"},{"type":"input_image","image_url":"data:image/png;base64,abc"}]}}),
                json!({"type":"compacted","timestamp":"2026-12-20T10:00:03Z","payload":{"message":"compacted history","replacement_history":[1,2,3]}}),
                json!({"type":"response_item","timestamp":"2026-12-20T10:00:04Z","payload":{"type":"function_call","turn_id":"t1","call_id":"c1","name":"shell","arguments":"{\"cmd\":\"rm -rf /tmp/x\"}"}}),
                json!({"type":"response_item","timestamp":"2026-12-20T10:00:05Z","payload":{"type":"function_call_output","turn_id":"t1","call_id":"c1","output":"rejected by user approval denied"}}),
                json!({"type":"event_msg","timestamp":"2026-12-20T10:00:06Z","payload":{"type":"task_complete","turn_id":"t1"}}),
            ],
        );
        let snap = read_activity("codex", "cx-eval", &path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(snap.invariants_hold());
        let val = serde_json::to_value(&snap).unwrap();
        assert_eq!(val["turns"][0]["model"], "gpt-5.4");
        assert_eq!(val["turns"][0]["reasoning_effort"], "high");

        let user_ev = val["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["type"] == "user_message")
            .unwrap();
        assert_eq!(user_ev["origin"], "human");
        assert_eq!(user_ev["media_count"], 1);
        assert_eq!(user_ev["media_types"], json!(["image/png"]));

        let compact_ev = val["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["type"] == "compaction")
            .unwrap();
        assert_eq!(compact_ev["text"], "compacted history");
        assert_eq!(compact_ev["raw_input"]["replacement_history_len"], 3);

        let res_ev = val["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["type"] == "tool_result")
            .unwrap();
        assert_eq!(res_ev["interaction"]["purpose"], "permission");
        assert_eq!(res_ev["interaction"]["resolution"], "denied");
    }

    #[test]
    fn codex_activity_propagates_native_phase_and_handles_phaseless_provider() {
        let phased = write_temp_jsonl(
            "codex-phased",
            &[
                json!({"type":"event_msg","timestamp":"2026-12-20T10:00:00Z","payload":{"type":"task_started","turn_id":"t1"}}),
                json!({"type":"response_item","timestamp":"2026-12-20T10:00:01Z","payload":{"type":"message","role":"user","turn_id":"t1","content":[{"type":"input_text","text":"Check logs"}]}}),
                json!({"type":"response_item","timestamp":"2026-12-20T10:00:02Z","payload":{"type":"message","id":"m1","role":"assistant","turn_id":"t1","phase":"commentary","content":[{"type":"output_text","text":"Reading logs."}]}}),
                json!({"type":"response_item","timestamp":"2026-12-20T10:00:03Z","payload":{"type":"function_call","turn_id":"t1","call_id":"c1","name":"shell","arguments":"{\"cmd\":\"ls\"}"}}),
                json!({"type":"response_item","timestamp":"2026-12-20T10:00:04Z","payload":{"type":"function_call_output","turn_id":"t1","call_id":"c1","output":"ok"}}),
                json!({"type":"response_item","timestamp":"2026-12-20T10:00:05Z","payload":{"type":"message","id":"m2","role":"assistant","turn_id":"t1","phase":"final_answer","content":[{"type":"output_text","text":"All clear."}]}}),
                json!({"type":"event_msg","timestamp":"2026-12-20T10:00:06Z","payload":{"type":"task_complete","turn_id":"t1"}}),
            ],
        );
        let snap: Value =
            serde_json::to_value(read_activity("codex", "cx-phased", &phased).unwrap()).unwrap();
        let _ = std::fs::remove_file(&phased);
        let assistant_phases: Vec<(Option<&str>, Option<&str>)> = snap["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "assistant_message")
            .map(|e| (e["text"].as_str(), e["phase"].as_str()))
            .collect();
        assert_eq!(
            assistant_phases,
            vec![
                (Some("Reading logs."), Some("commentary")),
                (Some("All clear."), Some("final_answer")),
            ]
        );
        assert_eq!(snap["turns"][0]["outcome"]["status"], "completed");

        let phaseless = write_temp_jsonl(
            "codex-phaseless",
            &[
                json!({"type":"event_msg","timestamp":"2026-12-20T10:01:00Z","payload":{"type":"task_started","turn_id":"t2"}}),
                json!({"type":"response_item","timestamp":"2026-12-20T10:01:01Z","payload":{"type":"message","role":"user","turn_id":"t2","content":[{"type":"input_text","text":"Hi"}]}}),
                json!({"type":"response_item","timestamp":"2026-12-20T10:01:02Z","payload":{"type":"message","id":"m3","role":"assistant","turn_id":"t2","content":[{"type":"output_text","text":"Checking."}]}}),
                json!({"type":"response_item","timestamp":"2026-12-20T10:01:03Z","payload":{"type":"message","id":"m4","role":"assistant","turn_id":"t2","content":[{"type":"output_text","text":"Done."}]}}),
                json!({"type":"event_msg","timestamp":"2026-12-20T10:01:04Z","payload":{"type":"task_complete","turn_id":"t2"}}),
            ],
        );
        let snap2: Value =
            serde_json::to_value(read_activity("codex", "cx-phaseless", &phaseless).unwrap())
                .unwrap();
        let _ = std::fs::remove_file(&phaseless);
        let phases2: Vec<Option<&str>> = snap2["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "assistant_message")
            .map(|e| e["phase"].as_str())
            .collect();
        assert_eq!(phases2, vec![None, None]);
        assert_eq!(snap2["turns"][0]["outcome"]["status"], "completed");

        let fallback = write_temp_jsonl(
            "codex-fallback",
            &[
                json!({"type":"event_msg","timestamp":"2026-12-20T10:02:00Z","payload":{"type":"task_started","turn_id":"t3"}}),
                json!({"type":"response_item","timestamp":"2026-12-20T10:02:01Z","payload":{"type":"message","role":"user","turn_id":"t3","content":[{"type":"input_text","text":"Summary"}]}}),
                json!({"type":"event_msg","timestamp":"2026-12-20T10:02:05Z","payload":{"type":"task_complete","turn_id":"t3","last_agent_message":"Finished."}}),
            ],
        );
        let snap3: Value =
            serde_json::to_value(read_activity("codex", "cx-fallback", &fallback).unwrap())
                .unwrap();
        let _ = std::fs::remove_file(&fallback);
        let fallback_ev = snap3["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["type"] == "assistant_message")
            .unwrap();
        assert_eq!(fallback_ev["text"], "Finished.");
        assert_eq!(fallback_ev["phase"], "final_answer");
        assert_eq!(fallback_ev["output_chars"], 9);
        assert_eq!(snap3["turns"][0]["output_chars"], 9);
    }
}
