//! Multi-core batch evaluation analytics: adjacent intervention windows,
//! deterministic trajectory health diagnostics, tail integrity & verification
//! evidence ladder, and Rayon-parallel batch rollup.
//!
//! Pure SeshKit library: read-only projections over native histories with zero
//! subjective scoring and zero fabricated zeroes when native fields are absent.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::collisions::{CollisionReport, FileWriteEvent, DEFAULT_COLLISION_WINDOW_SECS};
use crate::context_space::ContextSpaceMetrics;
use crate::usage::Record;

mod extract;
mod metrics;
mod runner;
#[cfg(test)]
mod tests;

pub use extract::session_input_from_activity;
pub use metrics::{
    compute_intervention_windows, compute_tail_integrity, compute_trajectory_health,
};
pub use runner::{evaluate_sessions, run_eval_batch};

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
