//! Media detection, user-origin / error classification, and snapshot IO helpers.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::Path;

use serde_json::Value;

use crate::{ApiError, EXIT_ERROR};

use super::{ActivityEvent, ActivitySnapshot, Evidence, Turn, ACTIVITY_SCHEMA};

#[derive(Debug, Clone, Default)]
pub(in crate::activity) struct MediaInfo {
    pub count: usize,
    pub types: Vec<String>,
}

impl MediaInfo {
    pub(in crate::activity) fn add_type(&mut self, media_type: &str) {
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

    pub(in crate::activity) fn add_image_mime_for_path(&mut self, path: &str) -> bool {
        if let Some(mime) = image_mime_from_path(path) {
            self.add_type(mime);
            true
        } else {
            false
        }
    }

    pub(in crate::activity) fn merge_text_paths(&mut self, text: &str) {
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

    pub(in crate::activity) fn merge_value_paths(&mut self, val: &Value) {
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

    pub(in crate::activity) fn apply_to(&self, ev: &mut ActivityEvent) {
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
    } else {
        let s = lower.strip_suffix(".gif")?;
        (s, "image/gif")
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

pub(in crate::activity) fn is_permission_denial_text(text: &str) -> bool {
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

pub(in crate::activity) fn label(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

pub(in crate::activity) fn line_evidence(
    origin: &'static str,
    line: usize,
    field: &'static str,
) -> Evidence {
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

pub(in crate::activity) fn finish_snapshot(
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
pub(in crate::activity) fn read_committed_jsonl(
    path: &Path,
    id: &str,
) -> Result<(Vec<u8>, u64), ApiError> {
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

pub(in crate::activity) fn unreadable(error: impl std::fmt::Display) -> ApiError {
    ApiError::not_found(format!("cannot read activity history: {error}"))
}
