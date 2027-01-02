//! Preserved native timing/rate performance engine (`seshkit.performance/v1`)
//! and 6-bucket temporal waterfall / weighted audit arithmetic.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::commands::resolve_ref_projected;
use crate::envelope::ApiError;
use crate::jsonl;
use crate::models::SessionInfo;
use crate::parsers::opencode::table_exists;
use crate::parsers::{open_sqlite_ro_low_io, ScanOptions};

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

fn merge_intervals(mut intervals: Vec<(f64, f64)>) -> Vec<(f64, f64)> {
    intervals.retain(|(s, e)| s.is_finite() && e.is_finite() && *e > *s);
    if intervals.is_empty() {
        return intervals;
    }
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    let mut merged: Vec<(f64, f64)> = Vec::with_capacity(intervals.len());
    for (s, e) in intervals {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                if e > last.1 {
                    last.1 = e;
                }
                continue;
            }
        }
        merged.push((s, e));
    }
    merged
}

fn intervals_sum(intervals: &[(f64, f64)]) -> f64 {
    intervals.iter().map(|(s, e)| (e - s).max(0.0)).sum()
}

fn has_internal_overlap(mut intervals: Vec<(f64, f64)>) -> bool {
    intervals.retain(|(s, e)| s.is_finite() && e.is_finite() && *e > *s);
    if intervals.len() < 2 {
        return false;
    }
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    let mut max_end = intervals[0].1;
    for (s, e) in intervals.into_iter().skip(1) {
        if s < max_end {
            return true;
        }
        if e > max_end {
            max_end = e;
        }
    }
    false
}

fn intervals_overlap(a: &[(f64, f64)], b: &[(f64, f64)]) -> bool {
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        let lo = a[i].0.max(b[j].0);
        let hi = a[i].1.min(b[j].1);
        if lo < hi {
            return true;
        }
        if a[i].1 <= b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    false
}

fn llm_kind_priority(kind: &str) -> u8 {
    match kind {
        "response_elapsed" => 4,
        "provider_phase_elapsed" => 3,
        "stream_elapsed" => 2,
        "step_elapsed" => 1,
        _ => 0,
    }
}

fn semantics_priority(sem: &str) -> u8 {
    match sem {
        "inclusive_output" => 3,
        "visible_output" => 2,
        "provider_output" => 1,
        _ => 0,
    }
}

/// Computes the 6-bucket temporal waterfall and weighted audit arithmetic.
pub fn compute_temporal_breakdown(
    events: &[TemporalEvent],
    records: &[IntervalSample],
    explicit_retry_ms: Option<f64>,
    explicit_compaction_ms: Option<f64>,
) -> TemporalBreakdown {
    let mut out = TemporalBreakdown::default();
    if events.is_empty()
        && records.is_empty()
        && explicit_retry_ms.is_none()
        && explicit_compaction_ms.is_none()
    {
        out.decomposition_status = "empty";
        return out;
    }

    // 1. Chronological timestamped events for wall clock, human wait, and milestones.
    let mut ts_events: Vec<(f64, usize, &TemporalEvent)> = events
        .iter()
        .filter_map(|e| e.ts_ms.filter(|t| t.is_finite()).map(|t| (t, e.seq, e)))
        .collect();
    ts_events.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let event_wall = if let (Some(first), Some(last)) = (ts_events.first(), ts_events.last()) {
        if last.0 > first.0 {
            Some(last.0 - first.0)
        } else {
            None
        }
    } else {
        None
    };

    let record_wall = {
        let mut min_s: Option<f64> = None;
        let mut max_e: Option<f64> = None;
        for r in records {
            if let Some(s) = r.start_ms.filter(|v| v.is_finite()) {
                min_s = Some(min_s.map_or(s, |m| m.min(s)));
            }
            if let Some(e) = r.end_ms.filter(|v| v.is_finite()) {
                max_e = Some(max_e.map_or(e, |m| m.max(e)));
            }
        }
        match (min_s, max_e) {
            (Some(s), Some(e)) if e > s => Some(e - s),
            _ => None,
        }
    };
    out.wall_clock_ms = event_wall.or(record_wall);

    // 2. Human wait vs agent active time (exclude turn_end/awaiting_input -> next human user_message).
    if !ts_events.is_empty() {
        let mut wait_sum = 0.0f64;
        let mut last_pause_ts: Option<f64> = None;
        for &(ts, _, ev) in &ts_events {
            match ev.kind.as_str() {
                "turn_end" | "awaiting_input" => {
                    last_pause_ts = Some(ts);
                }
                "user_message" => {
                    let is_human =
                        ev.origin.as_deref().is_none() || ev.origin.as_deref() == Some("human");
                    if is_human {
                        if let Some(p) = last_pause_ts.take() {
                            if ts > p {
                                wait_sum += ts - p;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        out.human_wait_ms = Some(wait_sum);
        if let Some(w) = out.wall_clock_ms {
            out.agent_active_ms = Some((w - wait_sum).max(0.0));
        }
    }

    // 3. Milestone latencies relative to first human prompt timestamp.
    if let Some(&(t0, _, _)) = ts_events.iter().find(|(_, _, e)| {
        e.kind == "user_message"
            && (e.origin.as_deref().is_none() || e.origin.as_deref() == Some("human"))
    }) {
        for &(ts, _, ev) in &ts_events {
            if ts < t0 {
                continue;
            }
            let delta = ts - t0;
            if ev.kind == "tool_call" {
                if out.time_to_first_tool_ms.is_none() {
                    out.time_to_first_tool_ms = Some(delta);
                }
                let is_edit =
                    ev.is_edit_tool || ev.tool_name.as_deref().is_some_and(is_edit_tool_name);
                if is_edit && out.time_to_first_edit_ms.is_none() {
                    out.time_to_first_edit_ms = Some(delta);
                }
                if ev.is_verify_tool && out.time_to_first_verify_ms.is_none() {
                    out.time_to_first_verify_ms = Some(delta);
                }
            }
            if ev.kind == "turn_end" || ev.is_terminal {
                out.time_to_terminal_ms = Some(delta);
            }
        }
    }

    // 4. Retry and compaction bucket (only when explicitly recorded).
    let mut rc_ms: Option<f64> = None;
    if let Some(r) = explicit_retry_ms {
        add_opt_ms(&mut rc_ms, r);
    }
    if let Some(c) = explicit_compaction_ms {
        add_opt_ms(&mut rc_ms, c);
    }
    for ev in events {
        if ev.kind == "compaction" {
            if let Some(d) = ev.duration_ms {
                add_opt_ms(&mut rc_ms, d);
            }
        }
    }
    out.retry_and_compaction_ms = rc_ms;

    // 5. Tool intervals: pair tool_call -> tool_result by call_id, merge overlapping.
    let mut pending_calls: HashMap<&str, VecDeque<f64>> = HashMap::new();
    let mut tool_intervals: Vec<(f64, f64)> = Vec::new();
    let mut tool_serial_extra = 0.0f64;
    let mut has_any_tool_timing = false;

    for &(ts, _, ev) in &ts_events {
        match ev.kind.as_str() {
            "tool_call" => {
                if let Some(cid) = ev.call_id.as_deref().filter(|s| !s.is_empty()) {
                    pending_calls.entry(cid).or_default().push_back(ts);
                }
            }
            "tool_result" => {
                let paired = ev
                    .call_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .and_then(|cid| pending_calls.get_mut(cid)?.pop_front());
                if let Some(start) = paired {
                    if ts > start {
                        tool_intervals.push((start, ts));
                        has_any_tool_timing = true;
                    }
                } else if let Some(dur) = ev.duration_ms.filter(|d| d.is_finite() && *d > 0.0) {
                    let start = ts - dur;
                    tool_intervals.push((start, ts));
                    has_any_tool_timing = true;
                }
            }
            _ => {}
        }
    }
    // Duration-only tool_result events without timestamps still contribute to serial sum only.
    for ev in events {
        if ev.kind == "tool_result" && ev.ts_ms.is_none() {
            if let Some(dur) = ev.duration_ms.filter(|d| d.is_finite() && *d > 0.0) {
                tool_serial_extra += dur;
                has_any_tool_timing = true;
            }
        }
    }

    let merged_tools = merge_intervals(tool_intervals.clone());
    if has_any_tool_timing {
        let serial = intervals_sum(&tool_intervals) + tool_serial_extra;
        out.tool_serial_sum_ms = Some(serial);
        if !merged_tools.is_empty() {
            let merged = intervals_sum(&merged_tools);
            out.tool_merged_ms = Some(merged);
            if merged > 0.0 {
                out.parallel_tool_speedup = Some(serial / merged);
            }
        }
    }

    // 6. LLM response intervals: choose ONE highest-priority compatible kind.
    let best_llm_kind = records
        .iter()
        .filter(|r| r.duration_ms.is_finite() && r.duration_ms > 0.0)
        .map(|r| (llm_kind_priority(&r.kind), r.kind.as_str()))
        .filter(|(p, _)| *p > 0)
        .max_by_key(|(p, _)| *p)
        .map(|(_, k)| k);

    let mut llm_has_exact_endpoints = false;
    let mut llm_has_internal_overlap = false;
    let mut merged_llm: Vec<(f64, f64)> = Vec::new();
    let mut llm_total_ms: Option<f64> = None;

    if let Some(kind) = best_llm_kind {
        let chosen: Vec<&IntervalSample> = records
            .iter()
            .filter(|r| r.kind == kind && r.duration_ms.is_finite() && r.duration_ms > 0.0)
            .collect();
        let bounded: Vec<(f64, f64)> = chosen
            .iter()
            .filter_map(|r| match (r.start_ms, r.end_ms) {
                (Some(s), Some(e)) if s.is_finite() && e.is_finite() && e > s => Some((s, e)),
                _ => None,
            })
            .collect();

        if !bounded.is_empty() && bounded.len() == chosen.len() {
            llm_has_exact_endpoints = true;
            llm_has_internal_overlap = has_internal_overlap(bounded.clone());
            merged_llm = merge_intervals(bounded);
            llm_total_ms = Some(intervals_sum(&merged_llm));
        } else if !chosen.is_empty() {
            // Duration-only records (e.g. Pi monotonic durationMs without independent wall end).
            llm_total_ms = Some(chosen.iter().map(|r| r.duration_ms).sum());
            llm_has_exact_endpoints = false;
        }
    }
    out.llm_response_ms = llm_total_ms;

    // 7. Unattributed remainder ONLY when intervals are non-overlapping and compatible.
    let llm_tool_overlap = !merged_llm.is_empty()
        && !merged_tools.is_empty()
        && intervals_overlap(&merged_llm, &merged_tools);
    let can_decompose = out.wall_clock_ms.is_some()
        && (!merged_llm.is_empty() || !merged_tools.is_empty())
        && (merged_llm.is_empty() || llm_has_exact_endpoints)
        && !llm_has_internal_overlap
        && !llm_tool_overlap
        && (out.llm_response_ms.is_none() || llm_has_exact_endpoints);

    if can_decompose {
        let base = out.agent_active_ms.or(out.wall_clock_ms).unwrap_or(0.0);
        let used = out.llm_response_ms.unwrap_or(0.0)
            + out.tool_merged_ms.unwrap_or(0.0)
            + out.retry_and_compaction_ms.unwrap_or(0.0);
        let rem = base - used;
        if rem >= -1e-6 {
            out.unattributed_remainder_ms = Some(rem.max(0.0));
            out.decomposition_status = "complete_non_overlapping";
        } else {
            out.decomposition_status = "partial_overlapping";
        }
    } else if llm_has_internal_overlap || llm_tool_overlap {
        out.decomposition_status = "partial_overlapping";
    } else if out.llm_response_ms.is_some()
        || out.tool_merged_ms.is_some()
        || out.wall_clock_ms.is_some()
    {
        out.decomposition_status = "partial_missing_intervals";
    } else {
        out.decomposition_status = "empty";
    }

    // 8. Weighted TPS strictly over ONE compatible (kind, output_semantics) non-overlapping set.
    let mut groups: BTreeMap<(&str, &str), Vec<&IntervalSample>> = BTreeMap::new();
    for r in records {
        if r.rate_basis != "derived" {
            continue;
        }
        if !r.duration_ms.is_finite() || r.duration_ms <= 0.0 {
            continue;
        }
        if !matches!(r.output_tokens, Some(t) if t > 0) {
            continue;
        }
        groups
            .entry((r.kind.as_str(), r.output_semantics.as_str()))
            .or_default()
            .push(r);
    }

    let best_group = groups
        .into_iter()
        .filter(|(_, items)| {
            let bounded: Vec<(f64, f64)> = items
                .iter()
                .filter_map(|r| match (r.start_ms, r.end_ms) {
                    (Some(s), Some(e)) if s.is_finite() && e.is_finite() && e > s => Some((s, e)),
                    _ => None,
                })
                .collect();
            bounded.len() < 2 || !has_internal_overlap(bounded)
        })
        .max_by_key(|((k, s), items)| (llm_kind_priority(k), items.len(), semantics_priority(s)));

    if let Some(((kind, sem), items)) = best_group {
        let total_out: u64 = items.iter().filter_map(|r| r.output_tokens).sum();
        let total_dur: f64 = items.iter().map(|r| r.duration_ms).sum();
        if total_out > 0 && total_dur.is_finite() && total_dur > 0.0 {
            let tps = (total_out as f64) * 1000.0 / total_dur;
            if tps.is_finite() && tps >= 0.0 {
                out.weighted_tps = Some(tps);
                out.weighted_tps_kind = Some(kind.to_string());
                out.weighted_tps_semantics = Some(sem.to_string());
                out.weighted_tps_record_count = items.len();
                out.weighted_tps_output_tokens = total_out;
                out.weighted_tps_duration_ms = total_dur;
            }
        }
    }

    out
}

// ---------------------------------------------------------------------------
// Pi (`durationMs` monotonic, `usage.output` inclusive of reasoning)
// ---------------------------------------------------------------------------

fn select_pi_entries<'a>(
    entries: &'a [Value],
    active_branch_only: bool,
) -> Vec<(usize, &'a Value)> {
    if !active_branch_only {
        return entries.iter().enumerate().collect();
    }
    let mut by_id: HashMap<&str, (usize, &Value)> = HashMap::new();
    let mut last_id: Option<&str> = None;
    let mut all_msgs_have_id = true;

    for (idx, item) in entries.iter().enumerate() {
        let kind = item.get("type").and_then(Value::as_str);
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(id_str) = id {
            by_id.insert(id_str, (idx, item));
            last_id = Some(id_str);
        } else if kind == Some("message") {
            all_msgs_have_id = false;
        }
    }

    if !all_msgs_have_id || last_id.is_none() {
        return entries.iter().enumerate().collect();
    }

    let mut branch = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut cur = last_id;
    while let Some(id) = cur {
        if !seen.insert(id) {
            break;
        }
        let Some(&(idx, entry)) = by_id.get(id) else {
            break;
        };
        branch.push((idx, entry));
        cur = entry
            .get("parentId")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty() && by_id.contains_key(p));
    }
    branch.reverse();
    branch
}

fn extract_pi_perf(path: &Path, active_branch_only: bool) -> ExtractedPerf {
    let Ok(bytes) = std::fs::read(path) else {
        return ExtractedPerf::default();
    };
    let mut out = ExtractedPerf::default();
    let mut entries: Vec<Value> = Vec::new();
    for line in jsonl::lines(&bytes, 0) {
        out.entries_read += 1;
        if let Some(entry) = jsonl::parse(line) {
            entries.push(entry);
        }
    }

    let selected = select_pi_entries(&entries, active_branch_only);
    let mut ev_seq = 0usize;

    for (idx, entry) in selected {
        let rec_loc = format!("line:{}", idx + 1);
        let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let entry_id = entry.get("id").and_then(Value::as_str).map(str::to_string);
        let entry_ts_ms = parse_ts_ms(entry.get("timestamp"));

        if entry_type == "compaction" {
            if let Some(dur) = positive_finite(entry.get("durationMs")) {
                add_opt_ms(&mut out.explicit_compaction_ms, dur);
                ev_seq += 1;
                out.events.push(TemporalEvent {
                    seq: ev_seq,
                    ts_ms: entry_ts_ms,
                    kind: "compaction".to_string(),
                    origin: None,
                    call_id: None,
                    tool_name: None,
                    duration_ms: Some(dur),
                    is_edit_tool: false,
                    is_verify_tool: false,
                    is_terminal: false,
                });
                out.records.push(PerformanceRecord {
                    performance_id: format!("pi:compaction:{rec_loc}"),
                    runtime: "pi".to_string(),
                    record: rec_loc.clone(),
                    scope_kind: "operation",
                    scope_id: entry_id,
                    kind: "native_duration",
                    duration_ms: Some(dur),
                    output_tokens: None,
                    output_semantics: "unknown",
                    tokens_per_second: None,
                    rate_basis: "unavailable",
                    clock: "monotonic",
                    started_at: None,
                    ended_at: None,
                    message_id: None,
                    turn_id: None,
                    response_id: None,
                    model: None,
                    provider: None,
                    evidence: vec![PerfEvidence {
                        origin: "native",
                        field: Some("durationMs".to_string()),
                        record: Some(rec_loc),
                    }],
                    diagnostics: vec!["compaction duration".to_string()],
                    seq: idx + 1,
                });
            }
            continue;
        }

        if entry_type != "message" {
            continue;
        }
        let Some(msg) = entry.get("message").and_then(Value::as_object) else {
            continue;
        };
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        let msg_ts_ms = parse_ts_ms(msg.get("timestamp")).or(entry_ts_ms);

        match role {
            "user" => {
                ev_seq += 1;
                out.events.push(TemporalEvent {
                    seq: ev_seq,
                    ts_ms: msg_ts_ms,
                    kind: "user_message".to_string(),
                    origin: Some("human".to_string()),
                    call_id: None,
                    tool_name: None,
                    duration_ms: None,
                    is_edit_tool: false,
                    is_verify_tool: false,
                    is_terminal: false,
                });
            }
            "toolResult" | "tool" => {
                let cid = msg
                    .get("toolCallId")
                    .or_else(|| msg.get("call_id"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                ev_seq += 1;
                out.events.push(TemporalEvent {
                    seq: ev_seq,
                    ts_ms: msg_ts_ms,
                    kind: "tool_result".to_string(),
                    origin: None,
                    call_id: cid,
                    tool_name: msg
                        .get("toolName")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    duration_ms: positive_finite(msg.get("durationMs")),
                    is_edit_tool: false,
                    is_verify_tool: false,
                    is_terminal: false,
                });
            }
            "assistant" => {
                let stop_reason = msg.get("stopReason").and_then(Value::as_str).unwrap_or("");
                let is_err_or_abort = matches!(
                    stop_reason.to_ascii_lowercase().as_str(),
                    "error" | "aborted" | "cancelled" | "canceled"
                );
                let has_tool_calls =
                    msg.get("content")
                        .and_then(Value::as_array)
                        .is_some_and(|arr| {
                            arr.iter()
                                .any(|b| b.get("type").and_then(Value::as_str) == Some("toolCall"))
                        });
                if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                    for b in arr {
                        if b.get("type").and_then(Value::as_str) == Some("toolCall") {
                            let name = b
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let cid = b.get("id").and_then(Value::as_str).map(str::to_string);
                            let inp = b.get("arguments").or_else(|| b.get("input"));
                            ev_seq += 1;
                            out.events.push(TemporalEvent {
                                seq: ev_seq,
                                ts_ms: msg_ts_ms,
                                kind: "tool_call".to_string(),
                                origin: None,
                                call_id: cid,
                                is_edit_tool: is_edit_tool_name(&name),
                                is_verify_tool: is_verify_tool_call(&name, inp),
                                tool_name: Some(name),
                                duration_ms: None,
                                is_terminal: false,
                            });
                        }
                    }
                }
                if !has_tool_calls && (stop_reason == "stop" || is_err_or_abort) {
                    ev_seq += 1;
                    out.events.push(TemporalEvent {
                        seq: ev_seq,
                        ts_ms: msg_ts_ms,
                        kind: "turn_end".to_string(),
                        origin: None,
                        call_id: None,
                        tool_name: None,
                        duration_ms: None,
                        is_edit_tool: false,
                        is_verify_tool: false,
                        is_terminal: true,
                    });
                }

                let response_id = msg
                    .get("responseId")
                    .or_else(|| msg.get("response_id"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let model = msg.get("model").and_then(Value::as_str).map(str::to_string);
                let provider = msg
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                // `message.timestamp` is request-start wall time; monotonic durationMs
                // does not establish an independent wall end timestamp.
                let started_at = parse_ts_sec(msg.get("timestamp"));

                if let Some(dur_ms) = positive_finite(msg.get("durationMs")) {
                    // Per Pi schema, usage.output already includes reasoning.
                    let output_tokens = msg.get("usage").and_then(|u| nonneg_u64(u.get("output")));
                    let mut diagnostics = Vec::new();
                    let (tps, basis, semantics) = if is_err_or_abort {
                        diagnostics
                            .push("withheld rate: error/aborted assistant placeholder".to_string());
                        (None, "unavailable", "unknown")
                    } else if let Some(out_tok) = output_tokens.filter(|t| *t > 0) {
                        let (r, b) = derive_rate(Some(out_tok), dur_ms);
                        (r, b, "inclusive_output")
                    } else {
                        (None, "unavailable", "unknown")
                    };
                    let mut evidence = vec![PerfEvidence {
                        origin: "native",
                        field: Some("message.durationMs".to_string()),
                        record: Some(rec_loc.clone()),
                    }];
                    if output_tokens.is_some() && !is_err_or_abort {
                        evidence.push(PerfEvidence {
                            origin: "native",
                            field: Some("message.usage.output".to_string()),
                            record: Some(rec_loc.clone()),
                        });
                    }
                    out.records.push(PerformanceRecord {
                        performance_id: format!("pi:response_elapsed:{rec_loc}"),
                        runtime: "pi".to_string(),
                        record: rec_loc.clone(),
                        scope_kind: "message",
                        scope_id: entry_id.clone().or_else(|| response_id.clone()),
                        kind: "response_elapsed",
                        duration_ms: Some(dur_ms),
                        output_tokens: if is_err_or_abort { None } else { output_tokens },
                        output_semantics: semantics,
                        tokens_per_second: tps,
                        rate_basis: basis,
                        clock: "monotonic",
                        started_at,
                        ended_at: None,
                        message_id: entry_id.clone(),
                        turn_id: None,
                        response_id: response_id.clone(),
                        model: model.clone(),
                        provider: provider.clone(),
                        evidence,
                        diagnostics,
                        seq: idx + 1,
                    });
                }

                if let Some(think_ms) = positive_finite(msg.get("thinkingDurationMs"))
                    .or_else(|| positive_finite(entry.get("thinkingDurationMs")))
                {
                    out.records.push(PerformanceRecord {
                        performance_id: format!("pi:thinking_elapsed:{rec_loc}"),
                        runtime: "pi".to_string(),
                        record: rec_loc.clone(),
                        scope_kind: "message",
                        scope_id: entry_id.clone().or_else(|| response_id.clone()),
                        kind: "thinking_elapsed",
                        duration_ms: Some(think_ms),
                        output_tokens: None,
                        output_semantics: "unknown",
                        tokens_per_second: None,
                        rate_basis: "unavailable",
                        clock: "monotonic",
                        started_at,
                        ended_at: None,
                        message_id: entry_id,
                        turn_id: None,
                        response_id,
                        model,
                        provider,
                        evidence: vec![PerfEvidence {
                            origin: "native",
                            field: Some("thinkingDurationMs".to_string()),
                            record: Some(rec_loc),
                        }],
                        diagnostics: Vec::new(),
                        seq: idx + 1,
                    });
                }
            }
            _ => {}
        }
    }

    out
}

// ---------------------------------------------------------------------------
// Codex (`event_msg/task_complete`, `turn_aborted`, wall turn timestamps)
// ---------------------------------------------------------------------------

fn extract_codex_perf(path: &Path) -> ExtractedPerf {
    let Ok(bytes) = std::fs::read(path) else {
        return ExtractedPerf::default();
    };
    let mut out = ExtractedPerf::default();
    let mut ev_seq = 0usize;

    for (idx, line) in jsonl::lines(&bytes, 0).enumerate() {
        out.entries_read += 1;
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        let rec_loc = format!("line:{}", idx + 1);
        let top_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let top_ts_ms = parse_ts_ms(entry.get("timestamp"));
        let Some(payload) = entry.get("payload").and_then(Value::as_object) else {
            continue;
        };
        let p_type = payload.get("type").and_then(Value::as_str).unwrap_or("");

        match (top_type, p_type) {
            ("event_msg", "user_message") => {
                ev_seq += 1;
                out.events.push(TemporalEvent {
                    seq: ev_seq,
                    ts_ms: top_ts_ms,
                    kind: "user_message".to_string(),
                    origin: Some("human".to_string()),
                    call_id: None,
                    tool_name: None,
                    duration_ms: None,
                    is_edit_tool: false,
                    is_verify_tool: false,
                    is_terminal: false,
                });
            }
            ("response_item", "function_call" | "custom_tool_call") => {
                let name = payload
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let cid = payload
                    .get("call_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let args = payload.get("arguments").or_else(|| payload.get("input"));
                ev_seq += 1;
                out.events.push(TemporalEvent {
                    seq: ev_seq,
                    ts_ms: top_ts_ms,
                    kind: "tool_call".to_string(),
                    origin: None,
                    call_id: cid,
                    is_edit_tool: is_edit_tool_name(&name),
                    is_verify_tool: is_verify_tool_call(&name, args),
                    tool_name: Some(name),
                    duration_ms: None,
                    is_terminal: false,
                });
            }
            ("response_item", "function_call_output" | "custom_tool_call_output") => {
                let cid = payload
                    .get("call_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                ev_seq += 1;
                out.events.push(TemporalEvent {
                    seq: ev_seq,
                    ts_ms: top_ts_ms,
                    kind: "tool_result".to_string(),
                    origin: None,
                    call_id: cid,
                    tool_name: None,
                    duration_ms: None,
                    is_edit_tool: false,
                    is_verify_tool: false,
                    is_terminal: false,
                });
            }
            ("event_msg", "task_complete" | "turn_aborted") => {
                let turn_id = payload
                    .get("turn_id")
                    .or_else(|| payload.get("root_turn_id"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let started_at = parse_ts_sec(payload.get("started_at"));
                let ended_at = parse_ts_sec(payload.get("completed_at"))
                    .or_else(|| parse_ts_sec(entry.get("timestamp")));
                let event_ts_ms = ended_at.map(|s| s * 1000.0).or(top_ts_ms);

                ev_seq += 1;
                out.events.push(TemporalEvent {
                    seq: ev_seq,
                    ts_ms: event_ts_ms,
                    kind: "turn_end".to_string(),
                    origin: None,
                    call_id: None,
                    tool_name: None,
                    duration_ms: positive_finite(payload.get("duration_ms")),
                    is_edit_tool: false,
                    is_verify_tool: false,
                    is_terminal: true,
                });

                let mut diagnostics = Vec::new();
                if p_type == "turn_aborted" {
                    diagnostics.push("turn aborted".to_string());
                }
                if let Some(dur_ms) = positive_finite(payload.get("duration_ms")) {
                    // Never fabricate per-call decode speed from turn duration.
                    out.records.push(PerformanceRecord {
                        performance_id: format!("codex:turn_elapsed:{rec_loc}"),
                        runtime: "codex".to_string(),
                        record: rec_loc.clone(),
                        scope_kind: "turn",
                        scope_id: turn_id.clone(),
                        kind: "turn_elapsed",
                        duration_ms: Some(dur_ms),
                        output_tokens: None,
                        output_semantics: "unknown",
                        tokens_per_second: None,
                        rate_basis: "unavailable",
                        clock: "wall",
                        started_at,
                        ended_at,
                        message_id: None,
                        turn_id: turn_id.clone(),
                        response_id: None,
                        model: None,
                        provider: None,
                        evidence: vec![PerfEvidence {
                            origin: "native",
                            field: Some("payload.duration_ms".to_string()),
                            record: Some(rec_loc.clone()),
                        }],
                        diagnostics: diagnostics.clone(),
                        seq: idx + 1,
                    });
                }
                if let Some(ttft_ms) = positive_finite(payload.get("time_to_first_token_ms")) {
                    out.records.push(PerformanceRecord {
                        performance_id: format!("codex:first_output_latency:{rec_loc}"),
                        runtime: "codex".to_string(),
                        record: rec_loc.clone(),
                        scope_kind: "turn",
                        scope_id: turn_id.clone(),
                        kind: "first_output_latency",
                        duration_ms: Some(ttft_ms),
                        output_tokens: None,
                        output_semantics: "unknown",
                        tokens_per_second: None,
                        rate_basis: "unavailable",
                        clock: "wall",
                        started_at,
                        ended_at: None,
                        message_id: None,
                        turn_id,
                        response_id: None,
                        model: None,
                        provider: None,
                        evidence: vec![PerfEvidence {
                            origin: "native",
                            field: Some("payload.time_to_first_token_ms".to_string()),
                            record: Some(rec_loc),
                        }],
                        diagnostics: vec![
                            "turn-scoped first model output (may include tool calls)".to_string(),
                        ],
                        seq: idx + 1,
                    });
                }
            }
            _ => {}
        }
    }

    out
}

// ---------------------------------------------------------------------------
// Claude (`system.turn_duration`, `cost-state`, `thinkingDurationMs`, `api-request` join)
// ---------------------------------------------------------------------------

fn extract_claude_perf(path: &Path) -> ExtractedPerf {
    let Ok(bytes) = std::fs::read(path) else {
        return ExtractedPerf::default();
    };
    let mut out = ExtractedPerf::default();
    let mut api_requests: HashMap<String, (f64, String)> = HashMap::new();
    let mut matched_requests: HashSet<String> = HashSet::new();
    let mut ev_seq = 0usize;

    for (idx, line) in jsonl::lines(&bytes, 0).enumerate() {
        out.entries_read += 1;
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        let rec_loc = format!("line:{}", idx + 1);
        let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let ts_sec = parse_ts_sec(entry.get("timestamp"));
        let ts_ms = ts_sec.map(|s| s * 1000.0);

        match entry_type {
            "api-request" => {
                if let (Some(id), Some(req_ts)) = (
                    entry
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty()),
                    ts_sec,
                ) {
                    api_requests.insert(id.to_string(), (req_ts, rec_loc));
                }
            }
            "cost-state" => {
                let start_sec = parse_ts_sec(entry.get("startTime"));
                let api_dur = positive_finite(entry.get("totalAPIDuration"));
                let api_no_retry = positive_finite(entry.get("totalAPIDurationWithoutRetries"));
                if let (Some(a), Some(b)) = (api_dur, api_no_retry) {
                    let delta = a - b;
                    if delta.is_finite() && delta > 0.0 {
                        out.explicit_retry_ms =
                            Some(out.explicit_retry_ms.map_or(delta, |prev| prev.max(delta)));
                    }
                }
                let fields: [(&str, &'static str); 4] = [
                    ("totalDuration", "session_elapsed"),
                    ("totalAPIDuration", "session_api_elapsed"),
                    (
                        "totalAPIDurationWithoutRetries",
                        "session_api_without_retries_elapsed",
                    ),
                    ("totalToolDuration", "session_tool_elapsed"),
                ];
                for (field, kind) in fields {
                    if let Some(dur_ms) = positive_finite(entry.get(field)) {
                        out.records.push(PerformanceRecord {
                            performance_id: format!("claude:{kind}:{rec_loc}"),
                            runtime: "claude".to_string(),
                            record: rec_loc.clone(),
                            scope_kind: "session",
                            scope_id: entry
                                .get("sessionId")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                            kind,
                            duration_ms: Some(dur_ms),
                            output_tokens: None,
                            output_semantics: "unknown",
                            tokens_per_second: None,
                            rate_basis: "unavailable",
                            clock: "unknown",
                            started_at: start_sec,
                            ended_at: None,
                            message_id: None,
                            turn_id: None,
                            response_id: None,
                            model: None,
                            provider: None,
                            evidence: vec![PerfEvidence {
                                origin: "native",
                                field: Some(field.to_string()),
                                record: Some(rec_loc.clone()),
                            }],
                            diagnostics: vec!["cumulative cost-state duration".to_string()],
                            seq: idx + 1,
                        });
                    }
                }
            }
            "system" => {
                if entry.get("subtype").and_then(Value::as_str) == Some("turn_duration") {
                    ev_seq += 1;
                    out.events.push(TemporalEvent {
                        seq: ev_seq,
                        ts_ms,
                        kind: "turn_end".to_string(),
                        origin: None,
                        call_id: None,
                        tool_name: None,
                        duration_ms: positive_finite(entry.get("durationMs")),
                        is_edit_tool: false,
                        is_verify_tool: false,
                        is_terminal: true,
                    });
                    if let Some(dur_ms) = positive_finite(entry.get("durationMs")) {
                        let uuid = entry
                            .get("uuid")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        out.records.push(PerformanceRecord {
                            performance_id: format!("claude:turn_elapsed:{rec_loc}"),
                            runtime: "claude".to_string(),
                            record: rec_loc.clone(),
                            scope_kind: "turn",
                            scope_id: uuid.clone(),
                            kind: "turn_elapsed",
                            duration_ms: Some(dur_ms),
                            output_tokens: None,
                            output_semantics: "unknown",
                            tokens_per_second: None,
                            rate_basis: "unavailable",
                            clock: "unknown",
                            started_at: None,
                            ended_at: ts_sec,
                            message_id: None,
                            turn_id: uuid,
                            response_id: None,
                            model: None,
                            provider: None,
                            evidence: vec![PerfEvidence {
                                origin: "native",
                                field: Some("durationMs".to_string()),
                                record: Some(rec_loc),
                            }],
                            diagnostics: Vec::new(),
                            seq: idx + 1,
                        });
                    }
                }
            }
            "user" => {
                let mut saw_tool_result = false;
                if let Some(arr) = entry
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_array)
                {
                    for b in arr {
                        if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                            saw_tool_result = true;
                            let cid = b
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            ev_seq += 1;
                            out.events.push(TemporalEvent {
                                seq: ev_seq,
                                ts_ms,
                                kind: "tool_result".to_string(),
                                origin: None,
                                call_id: cid,
                                tool_name: None,
                                duration_ms: None,
                                is_edit_tool: false,
                                is_verify_tool: false,
                                is_terminal: false,
                            });
                        }
                    }
                }
                let is_meta = entry
                    .get("isMeta")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !saw_tool_result && !is_meta {
                    ev_seq += 1;
                    out.events.push(TemporalEvent {
                        seq: ev_seq,
                        ts_ms,
                        kind: "user_message".to_string(),
                        origin: Some("human".to_string()),
                        call_id: None,
                        tool_name: None,
                        duration_ms: None,
                        is_edit_tool: false,
                        is_verify_tool: false,
                        is_terminal: false,
                    });
                }
            }
            "assistant" => {
                let msg = entry.get("message");
                let msg_id = msg
                    .and_then(|m| m.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let model = msg
                    .and_then(|m| m.get("model"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let uuid = entry
                    .get("uuid")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if let Some(arr) = msg.and_then(|m| m.get("content")).and_then(Value::as_array) {
                    for b in arr {
                        if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                            let name = b
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let cid = b.get("id").and_then(Value::as_str).map(str::to_string);
                            let inp = b.get("input");
                            ev_seq += 1;
                            out.events.push(TemporalEvent {
                                seq: ev_seq,
                                ts_ms,
                                kind: "tool_call".to_string(),
                                origin: None,
                                call_id: cid,
                                is_edit_tool: is_edit_tool_name(&name),
                                is_verify_tool: is_verify_tool_call(&name, inp),
                                tool_name: Some(name),
                                duration_ms: None,
                                is_terminal: false,
                            });
                        }
                    }
                }

                // thinkingDurationMs (never pair whole response output with thinking time!)
                if let Some(think_ms) = positive_finite(entry.get("thinkingDurationMs")) {
                    out.records.push(PerformanceRecord {
                        performance_id: format!("claude:thinking_elapsed:{rec_loc}"),
                        runtime: "claude".to_string(),
                        record: rec_loc.clone(),
                        scope_kind: "message",
                        scope_id: uuid.clone().or_else(|| msg_id.clone()),
                        kind: "thinking_elapsed",
                        duration_ms: Some(think_ms),
                        output_tokens: None,
                        output_semantics: "unknown",
                        tokens_per_second: None,
                        rate_basis: "unavailable",
                        clock: "unknown",
                        started_at: None,
                        ended_at: ts_sec,
                        message_id: msg_id.clone(),
                        turn_id: None,
                        response_id: msg_id.clone(),
                        model: model.clone(),
                        provider: None,
                        evidence: vec![PerfEvidence {
                            origin: "native",
                            field: Some("thinkingDurationMs".to_string()),
                            record: Some(rec_loc.clone()),
                        }],
                        diagnostics: Vec::new(),
                        seq: idx + 1,
                    });
                }

                // api-request joined with assistant.requestRef -> request_to_reply_elapsed.
                // Rate is explicitly unavailable because endpoints are client flush times.
                if let Some(req_ref) = entry
                    .get("requestRef")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if let (Some((req_ts, req_loc)), Some(reply_ts)) =
                        (api_requests.get(req_ref), ts_sec)
                    {
                        matched_requests.insert(req_ref.to_string());
                        let dur_ms = (reply_ts - req_ts) * 1000.0;
                        if dur_ms.is_finite() && dur_ms > 0.0 {
                            out.records.push(PerformanceRecord {
                                performance_id: format!("claude:request_to_reply_elapsed:{rec_loc}"),
                                runtime: "claude".to_string(),
                                record: rec_loc.clone(),
                                scope_kind: "request",
                                scope_id: Some(req_ref.to_string()),
                                kind: "request_to_reply_elapsed",
                                duration_ms: Some(dur_ms),
                                output_tokens: None,
                                output_semantics: "unknown",
                                tokens_per_second: None,
                                rate_basis: "unavailable",
                                clock: "wall",
                                started_at: Some(*req_ts),
                                ended_at: Some(reply_ts),
                                message_id: uuid,
                                turn_id: None,
                                response_id: msg_id,
                                model,
                                provider: None,
                                evidence: vec![
                                    PerfEvidence {
                                        origin: "native",
                                        field: Some("api-request.timestamp".to_string()),
                                        record: Some(req_loc.clone()),
                                    },
                                    PerfEvidence {
                                        origin: "native",
                                        field: Some("assistant.requestRef".to_string()),
                                        record: Some(rec_loc),
                                    },
                                ],
                                diagnostics: vec![
                                    "client record-to-reply flush interval; exact dispatch/token endpoints unverified".to_string(),
                                ],
                                seq: idx + 1,
                            });
                        }
                    } else {
                        out.unlinked_records += 1;
                    }
                }
            }
            _ => {}
        }
    }

    if api_requests.len() > matched_requests.len() {
        out.unlinked_records += api_requests.len() - matched_requests.len();
    }

    out
}

// ---------------------------------------------------------------------------
// OpenCode V1 (`message`) & V2 (`session_message`) with stale-pairing guard
// ---------------------------------------------------------------------------

fn opencode_is_retry(data: &Value) -> bool {
    match data.get("retry") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v > 0.0),
        Some(Value::Bool(true)) | Some(Value::Object(_)) | Some(Value::Array(_)) => true,
        Some(Value::String(s)) => !s.trim().is_empty(),
    }
}

fn opencode_has_error(data: &Value) -> bool {
    match data.get("error") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.trim().is_empty(),
        _ => true,
    }
}

fn opencode_pairing_safe(data: &Value) -> (bool, Option<&'static str>) {
    if opencode_has_error(data) {
        return (false, Some("withheld rate: row carries error"));
    }
    if opencode_is_retry(data) {
        return (false, Some("withheld rate: row is marked retry"));
    }
    let finish = data.get("finish").and_then(Value::as_str).unwrap_or("");
    if !matches!(finish, "stop" | "tool-calls") {
        return (
            false,
            Some("withheld rate: non-terminal finish state (stale-pairing guard)"),
        );
    }
    (true, None)
}

fn extract_opencode_compacting_ms(
    conn: &rusqlite::Connection,
    table: &str,
    session_id: &str,
) -> Option<f64> {
    if !table_exists(conn, table) {
        return None;
    }
    let sql = format!("SELECT time_compacting FROM {table} WHERE id = ?1 LIMIT 1");
    let val: Option<f64> = conn
        .query_row(&sql, [session_id], |r| r.get::<_, Option<f64>>(0))
        .ok()
        .flatten();
    // Guard against epoch ms timestamps stored in `time_compacting` (only accept plausible durations).
    val.filter(|v| v.is_finite() && *v > 0.0 && *v < 86_400_000.0)
}

fn process_opencode_assistant_row(
    mid: &str,
    row_seq: usize,
    data: &Value,
    out: &mut ExtractedPerf,
) {
    let Some(t) = data.get("time").and_then(Value::as_object) else {
        return;
    };
    let created = positive_finite(t.get("created"));
    let first_token = positive_finite(t.get("firstToken"));
    let streamed = positive_finite(t.get("streamed"));
    let completed = positive_finite(t.get("completed"));

    // Model/provider differ slightly between V2 (`model: { id, providerID }`) and V1 (`modelID`, `providerID`).
    let model = data
        .get("model")
        .and_then(|m| m.get("id"))
        .and_then(Value::as_str)
        .or_else(|| data.get("modelID").and_then(Value::as_str))
        .map(str::to_string);
    let provider = data
        .get("model")
        .and_then(|m| m.get("providerID"))
        .and_then(Value::as_str)
        .or_else(|| data.get("providerID").and_then(Value::as_str))
        .map(str::to_string);

    let tokens = data.get("tokens").and_then(Value::as_object);
    let visible_out = tokens.and_then(|tk| nonneg_u64(tk.get("output")));
    let reasoning_out = tokens.and_then(|tk| nonneg_u64(tk.get("reasoning")));
    let inclusive_out = match (visible_out, reasoning_out) {
        (Some(o), Some(r)) if r > 0 => o.checked_add(r),
        _ => None,
    };

    let (pair_safe, guard_diag) = opencode_pairing_safe(data);
    let rec_loc = format!("row:{mid}");
    let timestamps_ordered = match (created, streamed, completed) {
        (Some(c), Some(s), Some(e)) => c < s && s <= e,
        _ => true,
    };

    // 1. Provider-phase elapsed (`time.created..time.streamed`, V2 only).
    if let (Some(c), Some(s)) = (created, streamed) {
        let dur_ms = s - c;
        if dur_ms.is_finite() && dur_ms > 0.0 {
            let mut diagnostics = Vec::new();
            let (out_tok, semantics, tps, basis) = if !pair_safe {
                if let Some(d) = guard_diag {
                    diagnostics.push(d.to_string());
                }
                (None, "unknown", None, "unavailable")
            } else if !timestamps_ordered {
                diagnostics.push(
                    "withheld rate: incompatible time.created/streamed/completed order".to_string(),
                );
                (None, "unknown", None, "unavailable")
            } else if let Some(inc) = inclusive_out {
                let (r, b) = derive_rate(Some(inc), dur_ms);
                (Some(inc), "inclusive_output", r, b)
            } else if let Some(vis) = visible_out {
                let (r, b) = derive_rate(Some(vis), dur_ms);
                (Some(vis), "visible_output", r, b)
            } else {
                (None, "unknown", None, "unavailable")
            };
            out.records.push(PerformanceRecord {
                performance_id: format!("opencode:provider_phase_elapsed:{mid}"),
                runtime: "opencode".to_string(),
                record: rec_loc.clone(),
                scope_kind: "message",
                scope_id: Some(mid.to_string()),
                kind: "provider_phase_elapsed",
                duration_ms: Some(dur_ms),
                output_tokens: out_tok,
                output_semantics: semantics,
                tokens_per_second: tps,
                rate_basis: basis,
                clock: "wall",
                started_at: Some(c / 1000.0),
                ended_at: Some(s / 1000.0),
                message_id: Some(mid.to_string()),
                turn_id: None,
                response_id: Some(mid.to_string()),
                model: model.clone(),
                provider: provider.clone(),
                evidence: vec![PerfEvidence {
                    origin: "native",
                    field: Some("time.created..time.streamed".to_string()),
                    record: Some(rec_loc.clone()),
                }],
                diagnostics,
                seq: row_seq,
            });
        }
    }

    // 2. Step/response elapsed (`time.created..time.completed`).
    // Use `step_elapsed` when `time.streamed` is also present (V2), else `response_elapsed` (V1/compat).
    if let (Some(c), Some(end)) = (created, completed) {
        let dur_ms = end - c;
        if dur_ms.is_finite() && dur_ms > 0.0 {
            let kind = if streamed.is_some() {
                "step_elapsed"
            } else {
                "response_elapsed"
            };
            let mut diagnostics = Vec::new();
            let (out_tok, semantics, tps, basis) = if !pair_safe {
                if let Some(d) = guard_diag {
                    diagnostics.push(d.to_string());
                }
                (None, "unknown", None, "unavailable")
            } else if !timestamps_ordered {
                diagnostics.push(
                    "withheld rate: incompatible time.created/streamed/completed order".to_string(),
                );
                (None, "unknown", None, "unavailable")
            } else if streamed.is_some() {
                // On V2 rows with `provider_phase_elapsed`, expose `visible_output` on `step_elapsed`
                // so callers explicitly distinguish visible vs inclusive output rates.
                if let Some(vis) = visible_out {
                    if reasoning_out.is_some_and(|r| r > 0) {
                        diagnostics.push("visible_output excludes reasoning tokens".to_string());
                    }
                    let (r, b) = derive_rate(Some(vis), dur_ms);
                    (Some(vis), "visible_output", r, b)
                } else {
                    (None, "unknown", None, "unavailable")
                }
            } else if let Some(inc) = inclusive_out {
                let (r, b) = derive_rate(Some(inc), dur_ms);
                (Some(inc), "inclusive_output", r, b)
            } else if let Some(vis) = visible_out {
                let (r, b) = derive_rate(Some(vis), dur_ms);
                (Some(vis), "visible_output", r, b)
            } else {
                (None, "unknown", None, "unavailable")
            };
            out.records.push(PerformanceRecord {
                performance_id: format!("opencode:{kind}:{mid}"),
                runtime: "opencode".to_string(),
                record: rec_loc.clone(),
                scope_kind: "message",
                scope_id: Some(mid.to_string()),
                kind,
                duration_ms: Some(dur_ms),
                output_tokens: out_tok,
                output_semantics: semantics,
                tokens_per_second: tps,
                rate_basis: basis,
                clock: "wall",
                started_at: Some(c / 1000.0),
                ended_at: Some(end / 1000.0),
                message_id: Some(mid.to_string()),
                turn_id: None,
                response_id: Some(mid.to_string()),
                model: model.clone(),
                provider: provider.clone(),
                evidence: vec![PerfEvidence {
                    origin: "native",
                    field: Some("time.created..time.completed".to_string()),
                    record: Some(rec_loc.clone()),
                }],
                diagnostics,
                seq: row_seq,
            });
        }
    }

    // 3. First-output latency (`time.created..time.firstToken`).
    if let (Some(c), Some(ft)) = (created, first_token) {
        let ttft_ms = ft - c;
        if ttft_ms.is_finite() && ttft_ms > 0.0 {
            out.records.push(PerformanceRecord {
                performance_id: format!("opencode:first_output_latency:{mid}"),
                runtime: "opencode".to_string(),
                record: rec_loc.clone(),
                scope_kind: "message",
                scope_id: Some(mid.to_string()),
                kind: "first_output_latency",
                duration_ms: Some(ttft_ms),
                output_tokens: None,
                output_semantics: "unknown",
                tokens_per_second: None,
                rate_basis: "unavailable",
                clock: "wall",
                started_at: Some(c / 1000.0),
                ended_at: Some(ft / 1000.0),
                message_id: Some(mid.to_string()),
                turn_id: None,
                response_id: Some(mid.to_string()),
                model,
                provider,
                evidence: vec![PerfEvidence {
                    origin: "native",
                    field: Some("time.created..time.firstToken".to_string()),
                    record: Some(rec_loc),
                }],
                diagnostics: Vec::new(),
                seq: row_seq,
            });
        }
    }

    // Terminal event when assistant finishes a turn with "stop".
    if data.get("finish").and_then(Value::as_str) == Some("stop") {
        if let Some(end_ms) = completed {
            out.events.push(TemporalEvent {
                seq: row_seq,
                ts_ms: Some(end_ms),
                kind: "turn_end".to_string(),
                origin: None,
                call_id: None,
                tool_name: None,
                duration_ms: None,
                is_edit_tool: false,
                is_verify_tool: false,
                is_terminal: true,
            });
        }
    }
}

fn extract_opencode_perf(path: &Path, session_id: &str) -> ExtractedPerf {
    let Ok(conn) = open_sqlite_ro_low_io(path, 250) else {
        return ExtractedPerf::default();
    };
    let mut out = ExtractedPerf::default();

    // Try V2 (`session_message` / `session_v2`) first.
    let has_v2 = table_exists(&conn, "session_message")
        && conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM session_message WHERE session_id = ?1)",
                [session_id],
                |r| r.get::<_, bool>(0),
            )
            .unwrap_or(false);

    if has_v2 {
        out.explicit_compaction_ms =
            extract_opencode_compacting_ms(&conn, "session_v2", session_id);
        if let Ok(mut stmt) = conn.prepare(
            "SELECT id, type, data, time_created FROM session_message WHERE session_id = ?1 ORDER BY seq ASC, id ASC",
        ) {
            if let Ok(mut rows) = stmt.query([session_id]) {
                let mut seq = 0usize;
                while let Ok(Some(row)) = rows.next() {
                    let Ok(mid) = row.get::<_, String>(0) else {
                        continue;
                    };
                    let mtype = row.get::<_, String>(1).unwrap_or_default();
                    let raw_tc = row.get::<_, Option<f64>>(3).ok().flatten();
                    let Ok(raw) = row.get_ref(2) else {
                        continue;
                    };
                    let bytes = match raw {
                        rusqlite::types::ValueRef::Text(b) => b,
                        _ => continue,
                    };
                    out.entries_read += 1;
                    seq += 1;
                    let Ok(data) = serde_json::from_slice::<Value>(bytes) else {
                        continue;
                    };
                    if mtype == "user" {
                        let ts_ms = data
                            .get("time")
                            .and_then(|t| positive_finite(t.get("created")))
                            .or(raw_tc);
                        out.events.push(TemporalEvent {
                            seq,
                            ts_ms,
                            kind: "user_message".to_string(),
                            origin: Some("human".to_string()),
                            call_id: None,
                            tool_name: None,
                            duration_ms: None,
                            is_edit_tool: false,
                            is_verify_tool: false,
                            is_terminal: false,
                        });
                    } else if mtype == "assistant" {
                        process_opencode_assistant_row(&mid, seq, &data, &mut out);
                    }
                }
            }
        }
        return out;
    }

    // Fallback: V1 (`message` / `session`).
    if table_exists(&conn, "message") {
        out.explicit_compaction_ms = extract_opencode_compacting_ms(&conn, "session", session_id);
        if let Ok(mut stmt) = conn.prepare(
            "SELECT id, data, time_created FROM message WHERE session_id = ?1 ORDER BY time_created ASC, id ASC",
        ) {
            if let Ok(mut rows) = stmt.query([session_id]) {
                let mut seq = 0usize;
                while let Ok(Some(row)) = rows.next() {
                    let Ok(mid) = row.get::<_, String>(0) else {
                        continue;
                    };
                    let raw_tc = row.get::<_, Option<f64>>(2).ok().flatten();
                    let Ok(raw) = row.get_ref(1) else {
                        continue;
                    };
                    let bytes = match raw {
                        rusqlite::types::ValueRef::Text(b) => b,
                        _ => continue,
                    };
                    out.entries_read += 1;
                    seq += 1;
                    let Ok(data) = serde_json::from_slice::<Value>(bytes) else {
                        continue;
                    };
                    match data.get("role").and_then(Value::as_str) {
                        Some("user") => {
                            let ts_ms = data
                                .get("time")
                                .and_then(|t| positive_finite(t.get("created")))
                                .or(raw_tc);
                            out.events.push(TemporalEvent {
                                seq,
                                ts_ms,
                                kind: "user_message".to_string(),
                                origin: Some("human".to_string()),
                                call_id: None,
                                tool_name: None,
                                duration_ms: None,
                                is_edit_tool: false,
                                is_verify_tool: false,
                                is_terminal: false,
                            });
                        }
                        Some("assistant") => {
                            process_opencode_assistant_row(&mid, seq, &data, &mut out);
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    out
}

// ---------------------------------------------------------------------------
// Kimi (`turn.ended` + nested `step.end` `llm*Ms`)
// ---------------------------------------------------------------------------

fn find_kimi_step_end(entry: &Value) -> Option<&Value> {
    if entry.get("type").and_then(Value::as_str) == Some("step.end") {
        return Some(entry);
    }
    if let Some(ev) = entry
        .get("context")
        .and_then(|c| c.get("append_loop_event"))
        .and_then(|a| a.get("event"))
    {
        if ev.get("type").and_then(Value::as_str) == Some("step.end") {
            return Some(ev);
        }
    }
    if let Some(ev) = entry
        .get("message")
        .and_then(|m| m.get("payload"))
        .and_then(|p| p.get("event"))
    {
        if ev.get("type").and_then(Value::as_str) == Some("step.end") {
            return Some(ev);
        }
    }
    if let Some(ev) = entry.get("event") {
        if ev.get("type").and_then(Value::as_str) == Some("step.end") {
            return Some(ev);
        }
    }
    None
}

fn extract_kimi_perf(path: &Path) -> ExtractedPerf {
    let Ok(bytes) = std::fs::read(path) else {
        return ExtractedPerf::default();
    };
    let mut out = ExtractedPerf::default();
    let mut ev_seq = 0usize;

    for (idx, line) in jsonl::lines(&bytes, 0).enumerate() {
        out.entries_read += 1;
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        let rec_loc = format!("line:{}", idx + 1);
        let top_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let top_ts_sec =
            parse_ts_sec(entry.get("time")).or_else(|| parse_ts_sec(entry.get("timestamp")));
        let top_ts_ms = top_ts_sec.map(|s| s * 1000.0);

        if top_type == "turn.prompt" {
            ev_seq += 1;
            out.events.push(TemporalEvent {
                seq: ev_seq,
                ts_ms: top_ts_ms,
                kind: "user_message".to_string(),
                origin: Some("human".to_string()),
                call_id: None,
                tool_name: None,
                duration_ms: None,
                is_edit_tool: false,
                is_verify_tool: false,
                is_terminal: false,
            });
            continue;
        }

        if top_type == "turn.ended" {
            ev_seq += 1;
            out.events.push(TemporalEvent {
                seq: ev_seq,
                ts_ms: top_ts_ms,
                kind: "turn_end".to_string(),
                origin: None,
                call_id: None,
                tool_name: None,
                duration_ms: positive_finite(entry.get("durationMs")),
                is_edit_tool: false,
                is_verify_tool: false,
                is_terminal: true,
            });
            if let Some(dur_ms) = positive_finite(entry.get("durationMs")) {
                let turn_id = entry
                    .get("turnId")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                out.records.push(PerformanceRecord {
                    performance_id: format!("kimi:turn_elapsed:{rec_loc}"),
                    runtime: "kimi".to_string(),
                    record: rec_loc.clone(),
                    scope_kind: "turn",
                    scope_id: turn_id.clone(),
                    kind: "turn_elapsed",
                    duration_ms: Some(dur_ms),
                    output_tokens: None,
                    output_semantics: "unknown",
                    tokens_per_second: None,
                    rate_basis: "unavailable",
                    clock: "unknown",
                    started_at: None,
                    ended_at: top_ts_sec,
                    message_id: None,
                    turn_id,
                    response_id: None,
                    model: None,
                    provider: None,
                    evidence: vec![PerfEvidence {
                        origin: "native",
                        field: Some("durationMs".to_string()),
                        record: Some(rec_loc),
                    }],
                    diagnostics: Vec::new(),
                    seq: idx + 1,
                });
            }
            continue;
        }

        if let Some(step) = find_kimi_step_end(&entry) {
            let turn_id = step
                .get("turnId")
                .and_then(Value::as_str)
                .map(str::to_string);
            let msg_id = step
                .get("messageId")
                .or_else(|| step.get("uuid"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let scope_id = msg_id.clone().or_else(|| turn_id.clone());
            let has_err = step.get("error").is_some_and(|e| !e.is_null())
                || matches!(
                    step.get("reason")
                        .or_else(|| step.get("status"))
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    "error" | "interrupted" | "aborted" | "failed"
                );
            let usage_out = step.get("usage").and_then(|u| nonneg_u64(u.get("output")));
            let step_ts_sec = parse_ts_sec(step.get("time"))
                .or_else(|| parse_ts_sec(step.get("timestamp")))
                .or(top_ts_sec);

            // llmStreamDurationMs -> stream_elapsed
            if let Some(stream_ms) = positive_finite(step.get("llmStreamDurationMs")) {
                let mut diagnostics = Vec::new();
                let (tps, basis, sem, tok) = if has_err {
                    diagnostics
                        .push("withheld rate: step ended with error/interruption".to_string());
                    (None, "unavailable", "unknown", None)
                } else if let Some(o) = usage_out.filter(|v| *v > 0) {
                    let (r, b) = derive_rate(Some(o), stream_ms);
                    (r, b, "provider_output", Some(o))
                } else {
                    (None, "unavailable", "unknown", None)
                };
                out.records.push(PerformanceRecord {
                    performance_id: format!("kimi:stream_elapsed:{rec_loc}"),
                    runtime: "kimi".to_string(),
                    record: rec_loc.clone(),
                    scope_kind: "step",
                    scope_id: scope_id.clone(),
                    kind: "stream_elapsed",
                    duration_ms: Some(stream_ms),
                    output_tokens: tok,
                    output_semantics: sem,
                    tokens_per_second: tps,
                    rate_basis: basis,
                    clock: "wall",
                    started_at: None,
                    ended_at: step_ts_sec,
                    message_id: msg_id.clone(),
                    turn_id: turn_id.clone(),
                    response_id: msg_id.clone(),
                    model: None,
                    provider: None,
                    evidence: vec![PerfEvidence {
                        origin: "native",
                        field: Some("step.end.llmStreamDurationMs".to_string()),
                        record: Some(rec_loc.clone()),
                    }],
                    diagnostics,
                    seq: idx + 1,
                });
            }

            // llmFirstTokenLatencyMs -> first_part_latency
            if let Some(first_ms) = positive_finite(step.get("llmFirstTokenLatencyMs")) {
                out.records.push(PerformanceRecord {
                    performance_id: format!("kimi:first_part_latency:{rec_loc}"),
                    runtime: "kimi".to_string(),
                    record: rec_loc.clone(),
                    scope_kind: "step",
                    scope_id: scope_id.clone(),
                    kind: "first_part_latency",
                    duration_ms: Some(first_ms),
                    output_tokens: None,
                    output_semantics: "unknown",
                    tokens_per_second: None,
                    rate_basis: "unavailable",
                    clock: "wall",
                    started_at: None,
                    ended_at: step_ts_sec,
                    message_id: msg_id.clone(),
                    turn_id: turn_id.clone(),
                    response_id: msg_id.clone(),
                    model: None,
                    provider: None,
                    evidence: vec![PerfEvidence {
                        origin: "native",
                        field: Some("step.end.llmFirstTokenLatencyMs".to_string()),
                        record: Some(rec_loc.clone()),
                    }],
                    diagnostics: vec![
                        "client request-entry to first streaming part of any kind".to_string()
                    ],
                    seq: idx + 1,
                });
            }

            // Preserve misleadingly named native fields strictly as client-clock native_duration provenance.
            for field in ["llmServerDecodeMs", "llmServerFirstTokenMs"] {
                if let Some(ms) = positive_finite(step.get(field)) {
                    out.records.push(PerformanceRecord {
                        performance_id: format!("kimi:{field}:{rec_loc}"),
                        runtime: "kimi".to_string(),
                        record: rec_loc.clone(),
                        scope_kind: "step",
                        scope_id: scope_id.clone(),
                        kind: "native_duration",
                        duration_ms: Some(ms),
                        output_tokens: None,
                        output_semantics: "unknown",
                        tokens_per_second: None,
                        rate_basis: "unavailable",
                        clock: "wall",
                        started_at: None,
                        ended_at: step_ts_sec,
                        message_id: msg_id.clone(),
                        turn_id: turn_id.clone(),
                        response_id: msg_id.clone(),
                        model: None,
                        provider: None,
                        evidence: vec![PerfEvidence {
                            origin: "native",
                            field: Some(format!("step.end.{field}")),
                            record: Some(rec_loc.clone()),
                        }],
                        diagnostics: vec![
                            "client wall-clock measurement; not provider-reported server time"
                                .to_string(),
                        ],
                        seq: idx + 1,
                    });
                }
            }
        }
    }

    out
}

// ---------------------------------------------------------------------------
// Antigravity (wall-clock step intervals between USER_INPUT / PLANNER_RESPONSE / tools)
// ---------------------------------------------------------------------------

fn is_ag_tool_result(kind: &str) -> bool {
    matches!(
        kind,
        "RUN_COMMAND"
            | "VIEW_FILE"
            | "LIST_DIRECTORY"
            | "CODE_ACTION"
            | "SEARCH_WEB"
            | "GREP_SEARCH"
            | "GENERIC"
    )
}

fn extract_antigravity_perf(path: &Path) -> ExtractedPerf {
    let Ok(bytes) = std::fs::read(path) else {
        return ExtractedPerf::default();
    };
    let mut out = ExtractedPerf::default();
    let mut ev_seq = 0usize;
    let mut last_step_ts: Option<f64> = None;
    let mut active_turn_start: Option<(f64, String)> = None;
    let mut pending_tool_queue: VecDeque<String> = VecDeque::new();
    let mut synthetic_call_counter = 0usize;

    for (idx, line) in jsonl::lines(&bytes, 0).enumerate() {
        out.entries_read += 1;
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        let rec_loc = format!("line:{}", idx + 1);
        let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let ts_sec =
            parse_ts_sec(entry.get("created_at")).or_else(|| parse_ts_sec(entry.get("timestamp")));
        let ts_ms = ts_sec.map(|s| s * 1000.0);
        let step_id = entry
            .get("step_index")
            .and_then(Value::as_i64)
            .map(|n| format!("step:{n}"));

        match kind {
            "USER_INPUT" => {
                let src = entry.get("source").and_then(Value::as_str).unwrap_or("");
                let raw = entry.get("content").and_then(Value::as_str).unwrap_or("");
                let is_human = !matches!(
                    src,
                    "SYSTEM" | "SUBAGENT" | "BACKGROUND_TASK" | "SCHEDULE" | "TOOL"
                ) && (!raw.contains("<SYSTEM_MESSAGE>")
                    || raw.contains("<USER_REQUEST>"));
                if is_human {
                    ev_seq += 1;
                    out.events.push(TemporalEvent {
                        seq: ev_seq,
                        ts_ms,
                        kind: "user_message".to_string(),
                        origin: Some("human".to_string()),
                        call_id: None,
                        tool_name: None,
                        duration_ms: None,
                        is_edit_tool: false,
                        is_verify_tool: false,
                        is_terminal: false,
                    });
                    if let Some(t) = ts_sec {
                        active_turn_start = Some((t, rec_loc.clone()));
                    }
                }
            }
            "PLANNER_RESPONSE" => {
                let model = entry
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let response_id = entry
                    .get("response_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let output_tokens = nonneg_u64(entry.get("output_tokens"));

                if let (Some(prev_ts), Some(cur_ts)) = (last_step_ts, ts_sec) {
                    let dur_ms = (cur_ts - prev_ts) * 1000.0;
                    if dur_ms.is_finite() && dur_ms > 0.0 {
                        out.records.push(PerformanceRecord {
                            performance_id: format!(
                                "antigravity:request_to_reply_elapsed:{rec_loc}"
                            ),
                            runtime: "antigravity".to_string(),
                            record: rec_loc.clone(),
                            scope_kind: "step",
                            scope_id: step_id.clone().or_else(|| response_id.clone()),
                            kind: "request_to_reply_elapsed",
                            duration_ms: Some(dur_ms),
                            output_tokens,
                            output_semantics: if output_tokens.is_some() {
                                "provider_output"
                            } else {
                                "unknown"
                            },
                            tokens_per_second: None,
                            rate_basis: "unavailable",
                            clock: "wall",
                            started_at: Some(prev_ts),
                            ended_at: Some(cur_ts),
                            message_id: step_id.clone(),
                            turn_id: None,
                            response_id,
                            model,
                            provider: None,
                            evidence: vec![PerfEvidence {
                                origin: "native",
                                field: Some("created_at".to_string()),
                                record: Some(rec_loc.clone()),
                            }],
                            diagnostics: vec![
                                "wall-clock interval between consecutive step records".to_string(),
                            ],
                            seq: idx + 1,
                        });
                    }
                }

                let tool_calls = entry.get("tool_calls").and_then(Value::as_array);
                let has_tools = tool_calls.is_some_and(|a| !a.is_empty());
                if let Some(arr) = tool_calls {
                    for tc in arr {
                        synthetic_call_counter += 1;
                        let cid = tc
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("ag_call_{synthetic_call_counter}"));
                        let name = tc
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let args = tc.get("args").or_else(|| tc.get("arguments"));
                        pending_tool_queue.push_back(cid.clone());
                        ev_seq += 1;
                        out.events.push(TemporalEvent {
                            seq: ev_seq,
                            ts_ms,
                            kind: "tool_call".to_string(),
                            origin: None,
                            call_id: Some(cid),
                            is_edit_tool: is_edit_tool_name(&name),
                            is_verify_tool: is_verify_tool_call(&name, args),
                            tool_name: Some(name),
                            duration_ms: None,
                            is_terminal: false,
                        });
                    }
                } else if let (Some((turn_start, start_loc)), Some(cur_ts)) =
                    (active_turn_start.take(), ts_sec)
                {
                    let dur_ms = (cur_ts - turn_start) * 1000.0;
                    if dur_ms.is_finite() && dur_ms > 0.0 {
                        out.records.push(PerformanceRecord {
                            performance_id: format!("antigravity:turn_elapsed:{rec_loc}"),
                            runtime: "antigravity".to_string(),
                            record: rec_loc.clone(),
                            scope_kind: "turn",
                            scope_id: step_id,
                            kind: "turn_elapsed",
                            duration_ms: Some(dur_ms),
                            output_tokens: None,
                            output_semantics: "unknown",
                            tokens_per_second: None,
                            rate_basis: "unavailable",
                            clock: "wall",
                            started_at: Some(turn_start),
                            ended_at: Some(cur_ts),
                            message_id: None,
                            turn_id: None,
                            response_id: None,
                            model: None,
                            provider: None,
                            evidence: vec![
                                PerfEvidence {
                                    origin: "native",
                                    field: Some("USER_INPUT.created_at".to_string()),
                                    record: Some(start_loc),
                                },
                                PerfEvidence {
                                    origin: "native",
                                    field: Some("PLANNER_RESPONSE.created_at".to_string()),
                                    record: Some(rec_loc),
                                },
                            ],
                            diagnostics: vec![
                                "wall-clock turn interval between human input and final planner response".to_string(),
                            ],
                            seq: idx + 1,
                        });
                    }
                    ev_seq += 1;
                    out.events.push(TemporalEvent {
                        seq: ev_seq,
                        ts_ms,
                        kind: "turn_end".to_string(),
                        origin: None,
                        call_id: None,
                        tool_name: None,
                        duration_ms: None,
                        is_edit_tool: false,
                        is_verify_tool: false,
                        is_terminal: true,
                    });
                }
                let _ = has_tools;
            }
            k if is_ag_tool_result(k) => {
                let cid = entry
                    .get("call_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| pending_tool_queue.pop_front());
                ev_seq += 1;
                out.events.push(TemporalEvent {
                    seq: ev_seq,
                    ts_ms,
                    kind: "tool_result".to_string(),
                    origin: None,
                    call_id: cid,
                    tool_name: Some(k.to_string()),
                    duration_ms: None,
                    is_edit_tool: false,
                    is_verify_tool: false,
                    is_terminal: false,
                });
            }
            _ => {}
        }

        if let Some(t) = ts_sec {
            last_step_ts = Some(t);
        }
    }

    out
}

fn collect_perf(session: &SessionInfo) -> (&'static str, ExtractedPerf) {
    let path = Path::new(&session.path);
    match session.source.as_str() {
        "pi" => {
            let ex = extract_pi_perf(path, true);
            (
                if ex.records.is_empty() {
                    "empty"
                } else {
                    "available"
                },
                ex,
            )
        }
        "codex" => {
            let ex = extract_codex_perf(path);
            (
                if ex.records.is_empty() {
                    "empty"
                } else {
                    "available"
                },
                ex,
            )
        }
        "claude" => {
            let ex = extract_claude_perf(path);
            (
                if ex.records.is_empty() {
                    "empty"
                } else {
                    "available"
                },
                ex,
            )
        }
        "opencode" => {
            let ex = extract_opencode_perf(path, &session.id);
            (
                if ex.records.is_empty() {
                    "empty"
                } else {
                    "available"
                },
                ex,
            )
        }
        "kimi" => {
            let ex = extract_kimi_perf(path);
            (
                if ex.records.is_empty() {
                    "empty"
                } else {
                    "available"
                },
                ex,
            )
        }
        "antigravity" => {
            let ex = extract_antigravity_perf(path);
            (
                if ex.records.is_empty() {
                    "empty"
                } else {
                    "available"
                },
                ex,
            )
        }
        _ => ("unsupported", ExtractedPerf::default()),
    }
}

fn record_in_window(r: &PerformanceRecord, w: &PerformanceWindow) -> bool {
    let ts = r.ended_at.or(r.started_at);
    if let Some(after) = w.after_ts {
        if let Some(t) = ts {
            if t < after {
                return false;
            }
        }
    }
    if let Some(before) = w.before_ts {
        if let Some(t) = ts {
            if t > before {
                return false;
            }
        }
    }
    if let Some(after_s) = w.after_seq {
        if r.seq < after_s {
            return false;
        }
    }
    if let Some(before_s) = w.before_seq {
        if r.seq > before_s {
            return false;
        }
    }
    true
}

fn event_in_window(e: &TemporalEvent, w: &PerformanceWindow) -> bool {
    if let Some(after) = w.after_ts {
        if let Some(t_ms) = e.ts_ms {
            if t_ms / 1000.0 < after {
                return false;
            }
        }
    }
    if let Some(before) = w.before_ts {
        if let Some(t_ms) = e.ts_ms {
            if t_ms / 1000.0 > before {
                return false;
            }
        }
    }
    if let Some(after_s) = w.after_seq {
        if e.seq < after_s {
            return false;
        }
    }
    if let Some(before_s) = w.before_seq {
        if e.seq > before_s {
            return false;
        }
    }
    true
}

pub fn run_performance(q: &PerformanceQuery) -> Result<serde_json::Value, ApiError> {
    run_performance_windowed(q, None)
}

pub fn run_performance_windowed(
    q: &PerformanceQuery,
    window: Option<PerformanceWindow>,
) -> Result<serde_json::Value, ApiError> {
    if !matches!(q.detail.as_str(), "summary" | "records") {
        return Err(ApiError::usage("--detail must be summary or records"));
    }
    if q.detail == "summary" && (q.limit.is_some() || q.cursor.is_some()) {
        return Err(ApiError::usage(
            "--limit/--cursor are only valid with --detail records",
        ));
    }
    if let Some(lim) = q.limit {
        if lim <= 0 {
            return Err(ApiError::usage("--limit must be positive"));
        }
    }
    if q.turn_id.is_some() && q.message_id.is_some() {
        return Err(ApiError::usage(
            "--turn-id and --message-id are mutually exclusive",
        ));
    }

    let offset: usize = if let Some(ref raw_cur) = q.cursor {
        raw_cur
            .parse::<usize>()
            .map_err(|_| ApiError::usage("malformed performance page cursor"))?
    } else {
        0
    };

    let opts = ScanOptions {
        limit: q.scan_limit,
        include_missing_cwd: q.include_missing_cwd,
        home: q.home.clone(),
    };
    let session = resolve_ref_projected(&q.session_ref, &opts, false)?;
    let history_view = if session.source == "pi" {
        "active_branch"
    } else {
        "all_branches"
    };

    let (state, extracted) = collect_perf(&session);
    let total_before_filter = extracted.records.len();
    let mut records = extracted.records;
    let mut events = extracted.events;

    if let Some(ref tid) = q.turn_id {
        records.retain(|r| r.turn_id.as_deref() == Some(tid.as_str()));
    }
    if let Some(ref mid) = q.message_id {
        records.retain(|r| {
            r.message_id.as_deref() == Some(mid.as_str())
                || r.response_id.as_deref() == Some(mid.as_str())
        });
    }
    if let Some(ref w) = window {
        records.retain(|r| record_in_window(r, w));
        events.retain(|e| event_in_window(e, w));
    }
    let unmatched_records = total_before_filter.saturating_sub(records.len());

    let rate_count = records
        .iter()
        .filter(|r| r.tokens_per_second.is_some())
        .count();
    let mut kinds: BTreeMap<&'static str, usize> = BTreeMap::new();
    for r in &records {
        *kinds.entry(r.kind).or_insert(0) += 1;
    }
    let latest = records.last().cloned();
    let coverage = match state {
        "unsupported" => "unsupported",
        "available" => "partial",
        _ => "not_recorded",
    };

    let samples: Vec<IntervalSample> = records
        .iter()
        .filter_map(PerformanceRecord::to_interval_sample)
        .collect();
    let temporal_breakdown = compute_temporal_breakdown(
        &events,
        &samples,
        extracted.explicit_retry_ms,
        extracted.explicit_compaction_ms,
    );

    let mut payload = serde_json::json!({
        "schema": PERFORMANCE_SCHEMA_ID,
        "session_ref": session.key(),
        "runtime": session.source,
        "state": state,
        "history_view": history_view,
        "watermark": state != "unsupported",
        "entries_read": extracted.entries_read,
        "matched_records": records.len(),
        "unmatched_records": unmatched_records,
        "unlinked_records": extracted.unlinked_records,
        "summary": {
            "coverage": coverage,
            "record_count": records.len(),
            "rate_count": rate_count,
            "observed_operations": records.len(),
            "kinds": kinds,
            "latest": latest,
            "temporal_breakdown": temporal_breakdown,
        },
        "diagnostics": extracted.diagnostics,
    });

    if q.detail == "records" {
        if offset > records.len() {
            return Err(ApiError::usage("cursor offset beyond available items"));
        }
        let page_size = q.limit.unwrap_or(50) as usize;
        let end = (offset + page_size).min(records.len());
        let page = &records[offset..end];
        let next_cursor = if end < records.len() {
            Some(end.to_string())
        } else {
            None
        };
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(
                "detail".to_string(),
                serde_json::json!({
                    "kind": "records",
                    "items": page,
                    "returned": page.len(),
                    "total": records.len(),
                    "next_cursor": next_cursor,
                }),
            );
        }
    }

    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use serde_json::json;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let dir = std::env::temp_dir().join(format!("seshkit-perf-test-{label}-{pid}-{n}"));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_jsonl(path: &Path, rows: &[Value]) {
        let mut buf = String::new();
        for r in rows {
            buf.push_str(&serde_json::to_string(r).unwrap());
            buf.push('\n');
        }
        fs::write(path, buf).unwrap();
    }

    #[test]
    fn pi_extracts_monotonic_duration_and_respects_branches() {
        let dir = TempDir::new("case");
        let path = dir.path().join("pi.jsonl");
        write_jsonl(
            &path,
            &[
                json!({"type":"message","id":"u1","parentId":null,"timestamp":"2026-11-01T10:00:00Z","message":{"role":"user","timestamp":1793527200000i64,"content":[{"type":"text","text":"hi"}]}}),
                // Dead branch assistant
                json!({"type":"message","id":"a_dead","parentId":"u1","timestamp":"2026-11-01T10:00:05Z","message":{"role":"assistant","durationMs":5000,"timestamp":1793527200100i64,"stopReason":"stop","responseId":"r_dead","model":"m1","provider":"p1","usage":{"output":500,"reasoning":200}}}),
                // Active branch assistant
                json!({"type":"message","id":"a_live","parentId":"u1","timestamp":"2026-11-01T10:00:02Z","message":{"role":"assistant","durationMs":2000,"timestamp":1793527200200i64,"stopReason":"stop","responseId":"r_live","model":"m1","provider":"p1","usage":{"output":100,"reasoning":40}}}),
                // Error placeholder on active branch
                json!({"type":"message","id":"a_err","parentId":"a_live","timestamp":"2026-11-01T10:00:03Z","message":{"role":"assistant","durationMs":500,"timestamp":1793527202500i64,"stopReason":"error","usage":{"output":0,"reasoning":0}}}),
                json!({"type":"compaction","id":"c1","parentId":"a_err","timestamp":"2026-11-01T10:00:04Z","durationMs":350}),
            ],
        );

        let active = extract_pi_perf(&path, true);
        assert_eq!(active.explicit_compaction_ms, Some(350.0));
        let resp: Vec<&PerformanceRecord> = active
            .records
            .iter()
            .filter(|r| r.kind == "response_elapsed")
            .collect();
        assert_eq!(resp.len(), 2);
        assert_eq!(resp[0].response_id.as_deref(), Some("r_live"));
        assert_eq!(resp[0].output_tokens, Some(100)); // reasoning is subset, never added
        assert_eq!(resp[0].output_semantics, "inclusive_output");
        assert_eq!(resp[0].rate_basis, "derived");
        assert_eq!(resp[0].clock, "monotonic");
        assert_eq!(resp[0].ended_at, None);
        assert!((resp[0].tokens_per_second.unwrap() - 50.0).abs() < 1e-6);

        assert_eq!(resp[1].rate_basis, "unavailable");
        assert!(resp[1].tokens_per_second.is_none());

        let all = extract_pi_perf(&path, false);
        let resp_all: Vec<&PerformanceRecord> = all
            .records
            .iter()
            .filter(|r| r.kind == "response_elapsed")
            .collect();
        assert_eq!(resp_all.len(), 3);
    }

    #[test]
    fn codex_extracts_task_complete_without_invented_decode_rate() {
        let dir = TempDir::new("case");
        let path = dir.path().join("codex.jsonl");
        write_jsonl(
            &path,
            &[
                json!({"type":"event_msg","timestamp":"2026-11-01T10:00:00Z","payload":{"type":"user_message","message":"go"}}),
                json!({"type":"event_msg","timestamp":"2026-11-01T10:00:04Z","payload":{"type":"task_complete","turn_id":"t1","duration_ms":4000,"time_to_first_token_ms":600,"started_at":"2026-11-01T10:00:00Z","completed_at":"2026-11-01T10:00:04Z"}}),
                json!({"type":"event_msg","timestamp":"2026-11-01T10:00:10Z","payload":{"type":"turn_aborted","turn_id":"t2","duration_ms":1200}}),
            ],
        );
        let ex = extract_codex_perf(&path);
        assert_eq!(ex.records.len(), 3);
        let turn = &ex.records[0];
        assert_eq!(turn.kind, "turn_elapsed");
        assert_eq!(turn.duration_ms, Some(4000.0));
        assert_eq!(turn.rate_basis, "unavailable");
        assert!(turn.tokens_per_second.is_none());
        let ttft = &ex.records[1];
        assert_eq!(ttft.kind, "first_output_latency");
        assert_eq!(ttft.duration_ms, Some(600.0));
        assert_eq!(ttft.clock, "wall");
        let abort = &ex.records[2];
        assert_eq!(abort.kind, "turn_elapsed");
        assert_eq!(abort.duration_ms, Some(1200.0));
    }

    #[test]
    fn claude_extracts_cost_state_thinking_turn_and_api_request_join() {
        let dir = TempDir::new("case");
        let path = dir.path().join("claude.jsonl");
        write_jsonl(
            &path,
            &[
                json!({"type":"api-request","id":"req_1","timestamp":"2026-11-01T10:00:00.000Z"}),
                json!({"type":"api-request","id":"req_orphan","timestamp":"2026-11-01T10:00:01.000Z"}),
                json!({"type":"assistant","uuid":"u_a1","requestRef":"req_1","timestamp":"2026-11-01T10:00:02.500Z","thinkingDurationMs":400,"message":{"id":"msg_1","model":"claude-test","usage":{"output_tokens":200}}}),
                json!({"type":"system","subtype":"turn_duration","uuid":"td1","timestamp":"2026-11-01T10:00:03.000Z","durationMs":3000}),
                json!({"type":"cost-state","sessionId":"s1","totalDuration":10000,"totalAPIDuration":8000,"totalAPIDurationWithoutRetries":7200,"totalToolDuration":1500}),
            ],
        );

        let ex = extract_claude_perf(&path);
        assert_eq!(ex.explicit_retry_ms, Some(800.0));
        assert_eq!(ex.unlinked_records, 1);

        let req_join = ex
            .records
            .iter()
            .find(|r| r.kind == "request_to_reply_elapsed")
            .unwrap();
        assert!((req_join.duration_ms.unwrap() - 2500.0).abs() < 1e-3);
        assert_eq!(req_join.rate_basis, "unavailable");
        assert!(req_join.tokens_per_second.is_none());

        let think = ex
            .records
            .iter()
            .find(|r| r.kind == "thinking_elapsed")
            .unwrap();
        assert_eq!(think.duration_ms, Some(400.0));
        assert!(think.output_tokens.is_none());

        let kinds: HashSet<&str> = ex.records.iter().map(|r| r.kind).collect();
        assert!(kinds.contains("turn_elapsed"));
        assert!(kinds.contains("session_elapsed"));
        assert!(kinds.contains("session_api_elapsed"));
        assert!(kinds.contains("session_api_without_retries_elapsed"));
        assert!(kinds.contains("session_tool_elapsed"));
    }

    #[test]
    fn opencode_v2_and_v1_enforce_stale_pairing_guard_and_output_semantics() {
        let dir = TempDir::new("case");
        let db = dir.path().join("opencode.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session (id TEXT PRIMARY KEY, time_compacting INTEGER);
             CREATE TABLE session_v2 (id TEXT PRIMARY KEY, time_compacting INTEGER);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);
             CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);",
        )
        .unwrap();
        conn.execute("INSERT INTO session_v2 VALUES ('sv2', 250)", [])
            .unwrap();
        conn.execute(
            "INSERT INTO session_message VALUES ('m_ok', 'sv2', 'assistant', 1, 1000, ?1)",
            [json!({
                "finish": "stop",
                "model": {"id": "m1", "providerID": "p1"},
                "time": {"created": 1000, "firstToken": 1200, "streamed": 2000, "completed": 3000},
                "tokens": {"input": 50, "output": 100, "reasoning": 50}
            })
            .to_string()],
        )
        .unwrap();
        // Failed row with stale usage must NOT derive a rate.
        conn.execute(
            "INSERT INTO session_message VALUES ('m_fail', 'sv2', 'assistant', 2, 4000, ?1)",
            [json!({
                "finish": "stop",
                "error": {"message": "boom"},
                "model": {"id": "m1", "providerID": "p1"},
                "time": {"created": 4000, "streamed": 5000, "completed": 5500},
                "tokens": {"input": 50, "output": 999, "reasoning": 0}
            })
            .to_string()],
        )
        .unwrap();
        // Retry row must NOT derive a rate.
        conn.execute(
            "INSERT INTO session_message VALUES ('m_retry', 'sv2', 'assistant', 3, 6000, ?1)",
            [json!({
                "finish": "tool-calls",
                "retry": 1,
                "time": {"created": 6000, "completed": 7000},
                "tokens": {"output": 200}
            })
            .to_string()],
        )
        .unwrap();

        // V1 session
        conn.execute("INSERT INTO session VALUES ('sv1', 1793527200000)", [])
            .unwrap(); // epoch ts ignored as duration
        conn.execute(
            "INSERT INTO message VALUES ('v1_m', 'sv1', 1000, ?1)",
            [json!({
                "role": "assistant",
                "finish": "tool-calls",
                "modelID": "m_v1",
                "providerID": "p_v1",
                "time": {"created": 1000, "completed": 3000},
                "tokens": {"output": 80, "reasoning": 20}
            })
            .to_string()],
        )
        .unwrap();
        drop(conn);

        let v2 = extract_opencode_perf(&db, "sv2");
        assert_eq!(v2.explicit_compaction_ms, Some(250.0));
        let pp = v2
            .records
            .iter()
            .find(|r| r.message_id.as_deref() == Some("m_ok") && r.kind == "provider_phase_elapsed")
            .unwrap();
        assert_eq!(pp.output_tokens, Some(150));
        assert_eq!(pp.output_semantics, "inclusive_output");
        assert_eq!(pp.rate_basis, "derived");
        assert!((pp.tokens_per_second.unwrap() - 150.0).abs() < 1e-6);

        let step = v2
            .records
            .iter()
            .find(|r| r.message_id.as_deref() == Some("m_ok") && r.kind == "step_elapsed")
            .unwrap();
        assert_eq!(step.output_tokens, Some(100));
        assert_eq!(step.output_semantics, "visible_output");
        assert!((step.tokens_per_second.unwrap() - 50.0).abs() < 1e-6);

        let fail_rec = v2
            .records
            .iter()
            .find(|r| {
                r.message_id.as_deref() == Some("m_fail") && r.kind == "provider_phase_elapsed"
            })
            .unwrap();
        assert_eq!(fail_rec.rate_basis, "unavailable");
        assert!(fail_rec.tokens_per_second.is_none());

        let retry_rec = v2
            .records
            .iter()
            .find(|r| r.message_id.as_deref() == Some("m_retry"))
            .unwrap();
        assert_eq!(retry_rec.rate_basis, "unavailable");

        let v1 = extract_opencode_perf(&db, "sv1");
        assert_eq!(v1.explicit_compaction_ms, None);
        assert_eq!(v1.records.len(), 1);
        assert_eq!(v1.records[0].kind, "response_elapsed");
        assert_eq!(v1.records[0].output_tokens, Some(100));
        assert_eq!(v1.records[0].output_semantics, "inclusive_output");
        assert_eq!(v1.records[0].model.as_deref(), Some("m_v1"));
        assert!((v1.records[0].tokens_per_second.unwrap() - 50.0).abs() < 1e-6);
    }

    #[test]
    fn kimi_extracts_turn_ended_and_nested_step_end() {
        let dir = TempDir::new("case");
        let path = dir.path().join("wire.jsonl");
        write_jsonl(
            &path,
            &[
                json!({"type":"turn.prompt","time":1796360000000i64,"input":"hi"}),
                json!({
                    "context": {
                        "append_loop_event": {
                            "event": {
                                "type": "step.end",
                                "turnId": "t1",
                                "messageId": "m1",
                                "llmStreamDurationMs": 2000,
                                "llmFirstTokenLatencyMs": 400,
                                "llmServerDecodeMs": 1500,
                                "usage": {"output": 120}
                            }
                        }
                    }
                }),
                json!({"type":"turn.ended","turnId":"t1","durationMs":2500,"time":1796360002500i64}),
            ],
        );

        let ex = extract_kimi_perf(&path);
        let stream = ex
            .records
            .iter()
            .find(|r| r.kind == "stream_elapsed")
            .unwrap();
        assert_eq!(stream.duration_ms, Some(2000.0));
        assert_eq!(stream.output_tokens, Some(120));
        assert_eq!(stream.rate_basis, "derived");
        assert!((stream.tokens_per_second.unwrap() - 60.0).abs() < 1e-6);

        let first = ex
            .records
            .iter()
            .find(|r| r.kind == "first_part_latency")
            .unwrap();
        assert_eq!(first.duration_ms, Some(400.0));
        assert_eq!(first.rate_basis, "unavailable");

        let native = ex
            .records
            .iter()
            .find(|r| r.kind == "native_duration")
            .unwrap();
        assert_eq!(native.duration_ms, Some(1500.0));
        assert_eq!(native.rate_basis, "unavailable");
    }

    #[test]
    fn antigravity_extracts_wall_intervals() {
        let dir = TempDir::new("case");
        let path = dir.path().join("transcript.jsonl");
        write_jsonl(
            &path,
            &[
                json!({"type":"USER_INPUT","step_index":0,"created_at":"2026-11-01T10:00:00Z","content":"<USER_REQUEST>fix bug</USER_REQUEST>"}),
                json!({"type":"PLANNER_RESPONSE","step_index":1,"created_at":"2026-11-01T10:00:02Z","model":"gemini-test","response_id":"r1","output_tokens":80,"tool_calls":[{"name":"edit_file","args":{}}]}),
                json!({"type":"CODE_ACTION","step_index":2,"created_at":"2026-11-01T10:00:03Z","status":"DONE"}),
                json!({"type":"PLANNER_RESPONSE","step_index":3,"created_at":"2026-11-01T10:00:05Z","model":"gemini-test","response_id":"r2","output_tokens":40}),
            ],
        );

        let ex = extract_antigravity_perf(&path);
        let reqs: Vec<&PerformanceRecord> = ex
            .records
            .iter()
            .filter(|r| r.kind == "request_to_reply_elapsed")
            .collect();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].clock, "wall");
        assert_eq!(reqs[0].rate_basis, "unavailable");
        assert!((reqs[0].duration_ms.unwrap() - 2000.0).abs() < 1e-3);
        let turn = ex
            .records
            .iter()
            .find(|r| r.kind == "turn_elapsed")
            .unwrap();
        assert!((turn.duration_ms.unwrap() - 5000.0).abs() < 1e-3);
    }

    #[test]
    fn temporal_breakdown_computes_weighted_tps_parallel_tools_human_wait_and_milestones() {
        let events = vec![
            TemporalEvent {
                seq: 1,
                ts_ms: Some(0.0),
                kind: "user_message".into(),
                origin: Some("human".into()),
                call_id: None,
                tool_name: None,
                duration_ms: None,
                is_edit_tool: false,
                is_verify_tool: false,
                is_terminal: false,
            },
            // Parallel tools: [1000..4000] (3000ms) and [2000..5000] (3000ms) -> merged 4000ms, serial 6000ms
            TemporalEvent {
                seq: 2,
                ts_ms: Some(1000.0),
                kind: "tool_call".into(),
                origin: None,
                call_id: Some("c1".into()),
                tool_name: Some("edit_file".into()),
                duration_ms: None,
                is_edit_tool: true,
                is_verify_tool: false,
                is_terminal: false,
            },
            TemporalEvent {
                seq: 3,
                ts_ms: Some(2000.0),
                kind: "tool_call".into(),
                origin: None,
                call_id: Some("c2".into()),
                tool_name: Some("run_command".into()),
                duration_ms: None,
                is_edit_tool: false,
                is_verify_tool: true,
                is_terminal: false,
            },
            TemporalEvent {
                seq: 4,
                ts_ms: Some(4000.0),
                kind: "tool_result".into(),
                origin: None,
                call_id: Some("c1".into()),
                tool_name: None,
                duration_ms: None,
                is_edit_tool: false,
                is_verify_tool: false,
                is_terminal: false,
            },
            TemporalEvent {
                seq: 5,
                ts_ms: Some(5000.0),
                kind: "tool_result".into(),
                origin: None,
                call_id: Some("c2".into()),
                tool_name: None,
                duration_ms: None,
                is_edit_tool: false,
                is_verify_tool: false,
                is_terminal: false,
            },
            TemporalEvent {
                seq: 6,
                ts_ms: Some(6000.0),
                kind: "turn_end".into(),
                origin: None,
                call_id: None,
                tool_name: None,
                duration_ms: None,
                is_edit_tool: false,
                is_verify_tool: false,
                is_terminal: true,
            },
            // Human wait gap: 6000..16000 = 10000ms
            TemporalEvent {
                seq: 7,
                ts_ms: Some(16000.0),
                kind: "user_message".into(),
                origin: Some("human".into()),
                call_id: None,
                tool_name: None,
                duration_ms: None,
                is_edit_tool: false,
                is_verify_tool: false,
                is_terminal: false,
            },
            TemporalEvent {
                seq: 8,
                ts_ms: Some(20000.0),
                kind: "turn_end".into(),
                origin: None,
                call_id: None,
                tool_name: None,
                duration_ms: None,
                is_edit_tool: false,
                is_verify_tool: false,
                is_terminal: true,
            },
        ];

        // Non-overlapping LLM intervals: [0..1000] (100 tokens -> 100 tps) and [16000..19000] (30 tokens -> 10 tps)
        // Arithmetic mean would be 55 tps (WRONG). Weighted TPS = 130 * 1000 / 4000 = 32.5 tps.
        let records = vec![
            IntervalSample {
                start_ms: Some(0.0),
                end_ms: Some(1000.0),
                duration_ms: 1000.0,
                kind: "response_elapsed".into(),
                output_tokens: Some(100),
                output_semantics: "inclusive_output".into(),
                rate_basis: "derived".into(),
                clock: "wall".into(),
            },
            IntervalSample {
                start_ms: Some(16000.0),
                end_ms: Some(19000.0),
                duration_ms: 3000.0,
                kind: "response_elapsed".into(),
                output_tokens: Some(30),
                output_semantics: "inclusive_output".into(),
                rate_basis: "derived".into(),
                clock: "wall".into(),
            },
        ];

        let tb = compute_temporal_breakdown(&events, &records, Some(500.0), Some(200.0));
        assert_eq!(tb.wall_clock_ms, Some(20000.0));
        assert_eq!(tb.human_wait_ms, Some(10000.0));
        assert_eq!(tb.agent_active_ms, Some(10000.0));
        assert_eq!(tb.llm_response_ms, Some(4000.0));
        assert_eq!(tb.tool_merged_ms, Some(4000.0));
        assert_eq!(tb.tool_serial_sum_ms, Some(6000.0));
        assert!((tb.parallel_tool_speedup.unwrap() - 1.5).abs() < 1e-6);
        assert_eq!(tb.retry_and_compaction_ms, Some(700.0));
        assert_eq!(tb.unattributed_remainder_ms, Some(1300.0));
        assert_eq!(tb.decomposition_status, "complete_non_overlapping");
        assert!((tb.weighted_tps.unwrap() - 32.5).abs() < 1e-6);
        assert_eq!(tb.weighted_tps_kind.as_deref(), Some("response_elapsed"));
        assert_eq!(
            tb.weighted_tps_semantics.as_deref(),
            Some("inclusive_output")
        );
        assert_eq!(tb.time_to_first_tool_ms, Some(1000.0));
        assert_eq!(tb.time_to_first_edit_ms, Some(1000.0));
        assert_eq!(tb.time_to_first_verify_ms, Some(2000.0));
        assert_eq!(tb.time_to_terminal_ms, Some(20000.0));
    }

    #[test]
    fn temporal_breakdown_withholds_remainder_when_overlapping_and_never_zero_fills() {
        let events = vec![
            TemporalEvent {
                seq: 1,
                ts_ms: Some(0.0),
                kind: "user_message".into(),
                origin: Some("human".into()),
                call_id: None,
                tool_name: None,
                duration_ms: None,
                is_edit_tool: false,
                is_verify_tool: false,
                is_terminal: false,
            },
            TemporalEvent {
                seq: 2,
                ts_ms: Some(500.0),
                kind: "tool_call".into(),
                origin: None,
                call_id: Some("c1".into()),
                tool_name: Some("bash".into()),
                duration_ms: None,
                is_edit_tool: false,
                is_verify_tool: false,
                is_terminal: false,
            },
            TemporalEvent {
                seq: 3,
                ts_ms: Some(1500.0),
                kind: "tool_result".into(),
                origin: None,
                call_id: Some("c1".into()),
                tool_name: None,
                duration_ms: None,
                is_edit_tool: false,
                is_verify_tool: false,
                is_terminal: false,
            },
        ];
        // LLM [0..1000] overlaps tool [500..1500].
        let records = vec![IntervalSample {
            start_ms: Some(0.0),
            end_ms: Some(1000.0),
            duration_ms: 1000.0,
            kind: "response_elapsed".into(),
            output_tokens: Some(50),
            output_semantics: "visible_output".into(),
            rate_basis: "derived".into(),
            clock: "wall".into(),
        }];
        let tb = compute_temporal_breakdown(&events, &records, None, None);
        assert_eq!(tb.unattributed_remainder_ms, None);
        assert_eq!(tb.retry_and_compaction_ms, None);
        assert_eq!(tb.decomposition_status, "partial_overlapping");
    }

    #[test]
    fn single_event_timestamp_falls_through_to_record_wall() {
        let events = vec![TemporalEvent {
            seq: 1,
            ts_ms: Some(1_000.0),
            kind: "user_message".into(),
            origin: Some("human".into()),
            call_id: None,
            tool_name: None,
            duration_ms: None,
            is_edit_tool: false,
            is_verify_tool: false,
            is_terminal: false,
        }];
        let records = vec![IntervalSample {
            start_ms: Some(1_000.0),
            end_ms: Some(62_350.0),
            duration_ms: 61_350.0,
            kind: "response_elapsed".into(),
            output_tokens: Some(613),
            output_semantics: "inclusive_output".into(),
            rate_basis: "derived".into(),
            clock: "wall".into(),
        }];
        let tb = compute_temporal_breakdown(&events, &records, None, None);
        assert_eq!(tb.wall_clock_ms, Some(61_350.0));
        assert_eq!(tb.agent_active_ms, Some(61_350.0));
        assert_eq!(tb.llm_response_ms, Some(61_350.0));

        // Single event with no record endpoints must stay None (never fabricated 0.0).
        let tb_only_event = compute_temporal_breakdown(&events, &[], None, None);
        assert_eq!(tb_only_event.wall_clock_ms, None);
        assert_eq!(tb_only_event.agent_active_ms, None);
    }
}
