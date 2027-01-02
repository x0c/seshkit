//! Versioned, read-only activity snapshots (`seshkit.activity/v1`).
//! Source-specific boundaries remain in runtime adapters.

use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use crate::transcript::visit_codex_rows;
use crate::{ApiError, EXIT_ERROR};

mod classify;
mod codex;
#[path = "runtimes/mod.rs"]
mod runtimes;
#[cfg(test)]
mod tests;

pub use classify::{classify_error_kind, classify_user_origin, detect_media_in_text};
pub(super) use classify::{
    finish_snapshot, is_permission_denial_text, label, line_evidence, read_committed_jsonl,
    unreadable, MediaInfo,
};
use codex::CodexActivity;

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
        let explicit_error = crate::parsers::codex::task_complete_error_text(payload);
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
