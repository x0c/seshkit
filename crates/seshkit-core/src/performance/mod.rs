//! Preserved native timing/rate performance engine (`seshkit.performance/v1`)
//! and 6-bucket temporal waterfall / weighted audit arithmetic.

use std::path::PathBuf;

use serde::Serialize;
use serde_json::Value;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

mod extract_claude_opencode;
mod extract_kimi_ag;
mod extract_pi_codex;
mod report;
mod temporal;
#[cfg(test)]
mod tests;

pub use report::{run_performance, run_performance_windowed};
pub use temporal::compute_temporal_breakdown;

pub const PERFORMANCE_SCHEMA_ID: &str = "seshkit.performance/v1";

#[derive(Debug, Clone)]
pub struct PerformanceQuery {
    pub home: PathBuf,
    pub session_ref: String,
    pub detail: String,
    pub limit: Option<i64>,
    pub cursor: Option<String>,
    pub turn_id: Option<String>,
    pub message_id: Option<String>,
    pub scan_limit: usize,
    pub include_missing_cwd: bool,
}

/// Optional timestamp / sequence cutoff window for bounded performance queries.
#[derive(Debug, Clone, Default)]
pub struct PerformanceWindow {
    pub after_ts: Option<f64>,
    pub before_ts: Option<f64>,
    pub after_seq: Option<usize>,
    pub before_seq: Option<usize>,
}

/// Public timing interval sample for `compute_temporal_breakdown`.
#[derive(Debug, Clone, Serialize)]
pub struct IntervalSample {
    pub start_ms: Option<f64>,
    pub end_ms: Option<f64>,
    pub duration_ms: f64,
    pub kind: String,
    pub output_tokens: Option<u64>,
    pub output_semantics: String,
    pub rate_basis: String,
    pub clock: String,
}

/// Public normalized event input for `compute_temporal_breakdown`.
#[derive(Debug, Clone)]
pub struct TemporalEvent {
    pub seq: usize,
    pub ts_ms: Option<f64>,
    pub kind: String,
    pub origin: Option<String>,
    pub call_id: Option<String>,
    pub tool_name: Option<String>,
    pub duration_ms: Option<f64>,
    pub is_edit_tool: bool,
    pub is_verify_tool: bool,
    pub is_terminal: bool,
}

/// 6-bucket temporal waterfall and weighted audit arithmetic.
///
/// Missing measurements remain `None` (never zero-filled). Weighted TPS is
/// strictly `sum(output_tokens) * 1000 / sum(duration_ms)` over a single
/// compatible `(kind, output_semantics)` non-overlapping set.
#[derive(Debug, Clone, Default, Serialize)]
pub struct TemporalBreakdown {
    pub wall_clock_ms: Option<f64>,
    pub agent_active_ms: Option<f64>,
    pub human_wait_ms: Option<f64>,
    pub llm_response_ms: Option<f64>,
    pub tool_merged_ms: Option<f64>,
    pub tool_serial_sum_ms: Option<f64>,
    pub parallel_tool_speedup: Option<f64>,
    pub retry_and_compaction_ms: Option<f64>,
    pub unattributed_remainder_ms: Option<f64>,
    pub weighted_tps: Option<f64>,
    pub weighted_tps_kind: Option<String>,
    pub weighted_tps_semantics: Option<String>,
    pub weighted_tps_record_count: usize,
    pub weighted_tps_output_tokens: u64,
    pub weighted_tps_duration_ms: f64,
    pub time_to_first_tool_ms: Option<f64>,
    pub time_to_first_edit_ms: Option<f64>,
    pub time_to_first_verify_ms: Option<f64>,
    pub time_to_terminal_ms: Option<f64>,
    pub decomposition_status: &'static str,
}

#[derive(Debug, Clone, Serialize)]
struct PerfEvidence {
    origin: &'static str,
    field: Option<String>,
    record: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct PerformanceRecord {
    performance_id: String,
    runtime: String,
    record: String,
    scope_kind: &'static str,
    scope_id: Option<String>,
    kind: &'static str,
    duration_ms: Option<f64>,
    output_tokens: Option<u64>,
    output_semantics: &'static str,
    tokens_per_second: Option<f64>,
    rate_basis: &'static str,
    clock: &'static str,
    started_at: Option<f64>,
    ended_at: Option<f64>,
    message_id: Option<String>,
    turn_id: Option<String>,
    response_id: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    evidence: Vec<PerfEvidence>,
    diagnostics: Vec<String>,
    #[serde(skip_serializing)]
    seq: usize,
}

impl PerformanceRecord {
    fn to_interval_sample(&self) -> Option<IntervalSample> {
        let dur = self.duration_ms.filter(|v| v.is_finite() && *v > 0.0)?;
        Some(IntervalSample {
            start_ms: self.started_at.map(|s| s * 1000.0),
            end_ms: self.ended_at.map(|s| s * 1000.0),
            duration_ms: dur,
            kind: self.kind.to_string(),
            output_tokens: self.output_tokens,
            output_semantics: self.output_semantics.to_string(),
            rate_basis: self.rate_basis.to_string(),
            clock: self.clock.to_string(),
        })
    }
}

#[derive(Default)]
struct ExtractedPerf {
    entries_read: usize,
    records: Vec<PerformanceRecord>,
    events: Vec<TemporalEvent>,
    unlinked_records: usize,
    explicit_retry_ms: Option<f64>,
    explicit_compaction_ms: Option<f64>,
    diagnostics: Vec<String>,
}

fn positive_finite(val: Option<&Value>) -> Option<f64> {
    let v = val?;
    // Explicitly reject booleans and strings.
    let n = v.as_f64()?;
    if n.is_finite() && n > 0.0 {
        Some(n)
    } else {
        None
    }
}

fn nonneg_u64(val: Option<&Value>) -> Option<u64> {
    val?.as_u64()
}

fn parse_ts_sec(val: Option<&Value>) -> Option<f64> {
    let v = val?;
    if let Some(n) = v.as_f64() {
        if !n.is_finite() || n <= 0.0 {
            return None;
        }
        return Some(if n > 1e12 { n / 1000.0 } else { n });
    }
    let text = v.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    let parsed = OffsetDateTime::parse(text, &Rfc3339).ok().or_else(|| {
        let fixed = text.replacen(' ', "T", 1);
        OffsetDateTime::parse(&fixed, &Rfc3339).ok()
    })?;
    Some(parsed.unix_timestamp_nanos() as f64 / 1e9)
}

fn parse_ts_ms(val: Option<&Value>) -> Option<f64> {
    parse_ts_sec(val).map(|s| s * 1000.0)
}

fn derive_rate(output_tokens: Option<u64>, duration_ms: f64) -> (Option<f64>, &'static str) {
    if !duration_ms.is_finite() || duration_ms <= 0.0 {
        return (None, "unavailable");
    }
    match output_tokens {
        Some(out) if out > 0 => {
            let tps = (out as f64) * 1000.0 / duration_ms;
            if tps.is_finite() && tps >= 0.0 {
                (Some(tps), "derived")
            } else {
                (None, "unavailable")
            }
        }
        _ => (None, "unavailable"),
    }
}

fn is_edit_tool_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "edit"
            | "write"
            | "replace"
            | "patch"
            | "multi_edit"
            | "multiedit"
            | "str_replace"
            | "str_replace_editor"
            | "apply_patch"
            | "edit_file"
            | "write_file"
            | "create_file"
            | "code_action"
            | "file_edit"
            | "notebookedit"
    ) || lower.contains("edit_file")
        || lower.contains("write_file")
        || lower.contains("apply_patch")
        || lower.contains("str_replace")
}

fn is_verify_command(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "cargo test",
        "cargo check",
        "cargo clippy",
        "pytest",
        "unittest",
        "npm test",
        "pnpm test",
        "yarn test",
        "bun test",
        "vitest",
        "jest",
        "go test",
        "swift test",
        "xcodebuild test",
        "mypy",
        "ruff check",
        "eslint",
        "tsc --noemit",
        "tsc -p",
    ];
    PATTERNS.iter().any(|p| lower.contains(p))
}

fn is_verify_tool_call(name: &str, input: Option<&Value>) -> bool {
    let lower = name.to_ascii_lowercase();
    let is_shell = matches!(
        lower.as_str(),
        "bash" | "shell" | "run_command" | "exec_command" | "terminal" | "execute" | "shell_exec"
    );
    if !is_shell {
        return false;
    }
    let Some(inp) = input else {
        return false;
    };
    if let Some(s) = inp.as_str() {
        return is_verify_command(s);
    }
    for key in ["command", "CommandLine", "cmd", "script"] {
        if let Some(s) = inp.get(key).and_then(Value::as_str) {
            if is_verify_command(s) {
                return true;
            }
        }
    }
    false
}

fn add_opt_ms(acc: &mut Option<f64>, val: f64) {
    if val.is_finite() && val > 0.0 {
        *acc = Some(acc.unwrap_or(0.0) + val);
    }
}
