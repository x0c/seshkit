//! Spatial context window and KV cache metrics over reconciled usage records.
//!
//! Operates strictly on per-call/per-message absolute usage records so session
//! or turn cumulative rollups never distort context utilization or cache-hit
//! curves. Missing native fields stay `None`; zeroes are never fabricated.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::jsonl::{self, Raw};
use crate::usage::{self, Counter, Observation, Record, Scope, Standing};

/// Minimum prior cache hit rate required to trigger a prefix-invalidation cliff.
pub const CACHE_DROP_MIN_PREV_HIT_RATE: f64 = 0.5;
/// Minimum absolute drop in cache hit rate (`prev - cur`) for a cliff event.
pub const CACHE_DROP_MIN_DELTA: f64 = 0.35;
/// Minimum current step `input_total` tokens for a cliff event (filters cold tiny calls).
pub const CACHE_DROP_MIN_CUR_INPUT: i64 = 4_000;

/// Per-step context window and cache telemetry point.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextStepPoint {
    pub seq_or_index: usize,
    pub ts: Option<f64>,
    pub model: Option<String>,
    pub input_total: Option<i64>,
    pub input_uncached: Option<i64>,
    pub cache_read: Option<i64>,
    pub cache_write: Option<i64>,
    pub output_total: Option<i64>,
    pub reasoning: Option<i64>,
    pub cache_hit_rate: Option<f64>,
    pub cache_write_ratio: Option<f64>,
    pub context_utilization: Option<f64>,
}

/// Detected KV cache prefix-invalidation cliff between two consecutive steps.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CacheDropEvent {
    pub prev_seq_or_index: usize,
    pub cur_seq_or_index: usize,
    pub prev_ts: Option<f64>,
    pub cur_ts: Option<f64>,
    pub prev_cache_hit_rate: f64,
    pub cur_cache_hit_rate: f64,
    pub drop_delta: f64,
    pub prev_input_total: Option<i64>,
    pub cur_input_total: i64,
    pub model: Option<String>,
    pub associated_compaction: bool,
}

/// Location marker for a native compaction / context-summary event.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompactionMarker {
    pub seq_or_index: Option<usize>,
    pub ts: Option<f64>,
}

impl CompactionMarker {
    pub fn at_ts(ts: f64) -> Self {
        Self {
            seq_or_index: None,
            ts: ts.is_finite().then_some(ts),
        }
    }

    pub fn at_seq(seq: usize) -> Self {
        Self {
            seq_or_index: Some(seq),
            ts: None,
        }
    }

    pub fn at_seq_ts(seq: usize, ts: Option<f64>) -> Self {
        Self {
            seq_or_index: Some(seq),
            ts: ts.filter(|t| t.is_finite()),
        }
    }
}

/// Aggregate context-space and KV cache metrics for one session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextSpaceMetrics {
    pub model_context_window: Option<u64>,
    pub step_points: Vec<ContextStepPoint>,
    pub peak_input_tokens: Option<i64>,
    pub peak_context_utilization: Option<f64>,
    pub mean_cache_hit_rate: Option<f64>,
    pub weighted_cache_hit_rate: Option<f64>,
    pub reasoning_output_ratio: Option<f64>,
    pub cache_drop_events: Vec<CacheDropEvent>,
    pub compaction_count: usize,
    pub pre_compaction_peak_utilization: Option<f64>,
    pub post_compaction_token_reduction_ratio: Option<f64>,
}

impl ContextSpaceMetrics {
    pub fn empty(model_context_window: Option<u64>, compaction_count: usize) -> Self {
        Self {
            model_context_window,
            step_points: Vec::new(),
            peak_input_tokens: None,
            peak_context_utilization: None,
            mean_cache_hit_rate: None,
            weighted_cache_hit_rate: None,
            reasoning_output_ratio: None,
            cache_drop_events: Vec::new(),
            compaction_count,
            pre_compaction_peak_utilization: None,
            post_compaction_token_reduction_ratio: None,
        }
    }
}

fn ratio(num: Option<i64>, denom: Option<i64>) -> Option<f64> {
    let n = num?;
    let d = denom?;
    if d <= 0 || n < 0 {
        return None;
    }
    Some(n as f64 / d as f64)
}

fn is_step_record(record: &Record) -> bool {
    record.standing != Standing::Conflicted
        && record.counter == Counter::Absolute
        && matches!(record.scope, Scope::Call | Scope::Message)
}

/// Check whether `marker` falls between `prev` and `cur` (inclusive of `cur` so
/// a compaction logged at the exact same timestamp as the following call pairs).
fn marker_between(
    marker: &CompactionMarker,
    prev: &ContextStepPoint,
    cur: &ContextStepPoint,
) -> bool {
    if let (Some(mts), Some(pts), Some(cts)) = (marker.ts, prev.ts, cur.ts) {
        if pts.is_finite() && cts.is_finite() {
            let lo = pts.min(cts);
            let hi = pts.max(cts);
            return mts >= lo && mts <= hi;
        }
    }
    if let Some(mseq) = marker.seq_or_index {
        return mseq > prev.seq_or_index && mseq <= cur.seq_or_index;
    }
    false
}

/// Check whether `step` occurred at or before `marker`.
fn step_before_marker(step: &ContextStepPoint, marker: &CompactionMarker) -> Option<bool> {
    if let (Some(sts), Some(mts)) = (step.ts, marker.ts) {
        if sts.is_finite() && mts.is_finite() {
            return Some(sts <= mts);
        }
    }
    if let Some(mseq) = marker.seq_or_index {
        return Some(step.seq_or_index <= mseq);
    }
    None
}

/// Check whether `step` occurred strictly after `marker`.
fn step_after_marker(step: &ContextStepPoint, marker: &CompactionMarker) -> Option<bool> {
    if let (Some(sts), Some(mts)) = (step.ts, marker.ts) {
        if sts.is_finite() && mts.is_finite() {
            return Some(sts > mts);
        }
    }
    if let Some(mseq) = marker.seq_or_index {
        return Some(step.seq_or_index > mseq);
    }
    None
}

/// Convenience wrapper that reconciles raw observations first.
pub fn compute_context_space_from_observations(
    observations: &[Observation],
    model_context_window: Option<u64>,
    compactions: &[CompactionMarker],
) -> ContextSpaceMetrics {
    let records = usage::reconcile(observations);
    compute_context_space(&records, model_context_window, compactions)
}

/// Compute spatial context and KV cache metrics from reconciled usage records.
pub fn compute_context_space(
    records: &[Record],
    model_context_window: Option<u64>,
    compactions: &[CompactionMarker],
) -> ContextSpaceMetrics {
    let valid_window = model_context_window.filter(|&w| w > 0);
    let mut step_points = Vec::new();

    for rec in records {
        if !is_step_record(rec) {
            continue;
        }
        let n = &rec.normalized;
        let has_any_metric = n.input_total.is_some()
            || n.input_uncached.is_some()
            || n.cache_read.is_some()
            || n.cache_write.is_some()
            || n.output_total.is_some()
            || n.reasoning.is_some();
        if !has_any_metric {
            continue;
        }
        let cache_hit_rate = ratio(n.cache_read, n.input_total);
        let cache_write_ratio = ratio(n.cache_write, n.input_total);
        let context_utilization = match (n.input_total, valid_window) {
            (Some(inp), Some(win)) if inp >= 0 => Some(inp as f64 / win as f64),
            _ => None,
        };
        step_points.push(ContextStepPoint {
            seq_or_index: rec.index,
            ts: rec.ts.filter(|t| t.is_finite()),
            model: rec.model.clone(),
            input_total: n.input_total,
            input_uncached: n.input_uncached,
            cache_read: n.cache_read,
            cache_write: n.cache_write,
            output_total: n.output_total,
            reasoning: n.reasoning,
            cache_hit_rate,
            cache_write_ratio,
            context_utilization,
        });
    }

    let peak_input_tokens = step_points.iter().filter_map(|p| p.input_total).max();
    let peak_context_utilization = step_points
        .iter()
        .filter_map(|p| p.context_utilization)
        .reduce(f64::max);

    let hit_rates: Vec<f64> = step_points
        .iter()
        .filter_map(|p| p.cache_hit_rate)
        .collect();
    let mean_cache_hit_rate = if hit_rates.is_empty() {
        None
    } else {
        Some(hit_rates.iter().sum::<f64>() / hit_rates.len() as f64)
    };

    let (mut w_read, mut w_in) = (0i128, 0i128);
    for p in &step_points {
        if let (Some(cr), Some(it)) = (p.cache_read, p.input_total) {
            if cr >= 0 && it > 0 {
                w_read += cr as i128;
                w_in += it as i128;
            }
        }
    }
    let weighted_cache_hit_rate = (w_in > 0).then(|| w_read as f64 / w_in as f64);

    let (mut r_sum, mut o_sum) = (0i128, 0i128);
    for p in &step_points {
        if let (Some(r), Some(o)) = (p.reasoning, p.output_total) {
            if r >= 0 && o > 0 {
                r_sum += r as i128;
                o_sum += o as i128;
            }
        }
    }
    let reasoning_output_ratio = (o_sum > 0).then(|| r_sum as f64 / o_sum as f64);

    let mut cache_drop_events = Vec::new();
    for pair in step_points.windows(2) {
        let prev = &pair[0];
        let cur = &pair[1];
        let (Some(prev_hr), Some(cur_hr), Some(cur_in)) =
            (prev.cache_hit_rate, cur.cache_hit_rate, cur.input_total)
        else {
            continue;
        };
        if prev_hr >= CACHE_DROP_MIN_PREV_HIT_RATE
            && cur_hr <= prev_hr - CACHE_DROP_MIN_DELTA
            && cur_in >= CACHE_DROP_MIN_CUR_INPUT
        {
            let associated_compaction = compactions.iter().any(|m| marker_between(m, prev, cur));
            cache_drop_events.push(CacheDropEvent {
                prev_seq_or_index: prev.seq_or_index,
                cur_seq_or_index: cur.seq_or_index,
                prev_ts: prev.ts,
                cur_ts: cur.ts,
                prev_cache_hit_rate: prev_hr,
                cur_cache_hit_rate: cur_hr,
                drop_delta: prev_hr - cur_hr,
                prev_input_total: prev.input_total,
                cur_input_total: cur_in,
                model: cur.model.clone().or_else(|| prev.model.clone()),
                associated_compaction,
            });
        }
    }

    let compaction_count = compactions.len();
    let mut pre_compaction_peak_utilization: Option<f64> = None;
    let mut reductions = Vec::new();
    for marker in compactions {
        let pre_steps: Vec<&ContextStepPoint> = step_points
            .iter()
            .filter(|s| step_before_marker(s, marker) == Some(true))
            .collect();
        let post_step = step_points
            .iter()
            .find(|s| step_after_marker(s, marker) == Some(true));

        for s in &pre_steps {
            if let Some(u) = s.context_utilization {
                pre_compaction_peak_utilization =
                    Some(pre_compaction_peak_utilization.map_or(u, |cur| cur.max(u)));
            }
        }
        if let (Some(pre), Some(post)) = (pre_steps.last(), post_step) {
            if let (Some(pre_in), Some(post_in)) = (pre.input_total, post.input_total) {
                if pre_in > 0 && post_in >= 0 {
                    reductions.push((pre_in - post_in) as f64 / pre_in as f64);
                }
            }
        }
    }
    let post_compaction_token_reduction_ratio = if reductions.is_empty() {
        None
    } else {
        Some(reductions.iter().sum::<f64>() / reductions.len() as f64)
    };

    ContextSpaceMetrics {
        model_context_window: valid_window,
        step_points,
        peak_input_tokens,
        peak_context_utilization,
        mean_cache_hit_rate,
        weighted_cache_hit_rate,
        reasoning_output_ratio,
        cache_drop_events,
        compaction_count,
        pre_compaction_peak_utilization,
        post_compaction_token_reduction_ratio,
    }
}

fn positive_u64(v: Option<&Value>) -> Option<u64> {
    match v? {
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                (u > 0).then_some(u)
            } else if let Some(f) = n.as_f64() {
                (f.is_finite() && f > 0.0 && f.fract() == 0.0 && f < u64::MAX as f64)
                    .then_some(f as u64)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Fast extraction of `model_context_window` from a Codex rollout JSONL file.
///
/// Checks `session_meta.payload.{context_window,model_context_window}`,
/// `event_msg.payload.info.model_context_window`, and
/// `turn_context.payload.{model_context_window,context_window}` without
/// decoding unrelated rows.
pub fn extract_codex_context_window(path: &Path) -> Option<u64> {
    let bytes = std::fs::read(path).ok()?;
    extract_codex_context_window_from_bytes(&bytes)
}

/// Byte-slice variant of [`extract_codex_context_window`] for tests and buffers.
pub fn extract_codex_context_window_from_bytes(bytes: &[u8]) -> Option<u64> {
    if !jsonl::contains(bytes, b"context_window") {
        return None;
    }
    let mut found: Option<u64> = None;
    for line in jsonl::lines(bytes, 0) {
        if !jsonl::contains(line, b"context_window") {
            continue;
        }
        let [ty] = jsonl::top_level(line, [b"type"]);
        let kind = ty.and_then(Raw::str);
        if !matches!(kind, Some("session_meta" | "event_msg" | "turn_context")) {
            continue;
        }
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        let Some(payload) = entry.get("payload").filter(|p| p.is_object()) else {
            continue;
        };
        let candidate = match kind {
            Some("session_meta") => positive_u64(payload.get("context_window"))
                .or_else(|| positive_u64(payload.get("model_context_window"))),
            Some("event_msg") => payload
                .get("info")
                .and_then(|i| positive_u64(i.get("model_context_window")))
                .or_else(|| positive_u64(payload.get("model_context_window")))
                .or_else(|| positive_u64(payload.get("context_window"))),
            Some("turn_context") => positive_u64(payload.get("model_context_window"))
                .or_else(|| positive_u64(payload.get("context_window"))),
            _ => None,
        };
        if let Some(win) = candidate {
            // Prefer the most recent declared window; return immediately on
            // `token_count` info window if it appears after session_meta? Wait:
            // keeping the last non-null value ensures mid-session model switches
            // reflect the active window.
            found = Some(win);
        }
    }
    found
}

/// Extract compaction markers from a serialized `seshkit.activity/v1` snapshot.
pub fn extract_compaction_markers_from_activity(activity: &Value) -> Vec<CompactionMarker> {
    let Some(events) = activity.get("events").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ev in events {
        let kind = ev
            .get("type")
            .or_else(|| ev.get("kind"))
            .and_then(Value::as_str);
        if kind != Some("compaction") {
            continue;
        }
        let seq = ev
            .get("seq")
            .and_then(Value::as_u64)
            .and_then(|s| usize::try_from(s).ok());
        let ts = ev
            .get("ts")
            .and_then(Value::as_f64)
            .filter(|t| t.is_finite());
        out.push(CompactionMarker {
            seq_or_index: seq,
            ts,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::Normalized;
    use serde_json::json;

    #[allow(clippy::too_many_arguments)]
    fn make_record(
        index: usize,
        ts: Option<f64>,
        input_total: Option<i64>,
        cache_read: Option<i64>,
        cache_write: Option<i64>,
        output_total: Option<i64>,
        reasoning: Option<i64>,
        model: Option<&str>,
    ) -> Record {
        let input_uncached = match (input_total, cache_read, cache_write) {
            (Some(it), cr, cw) => Some((it - cr.unwrap_or(0) - cw.unwrap_or(0)).max(0)),
            _ => None,
        };
        Record {
            standing: Standing::Firm,
            scope: Scope::Message,
            counter: Counter::Absolute,
            turn_id: None,
            counter_name: None,
            normalized: Normalized {
                input_total,
                input_uncached,
                cache_read,
                cache_write,
                output_total,
                reasoning,
                total: match (input_total, output_total) {
                    (Some(i), Some(o)) => Some(i + o),
                    _ => None,
                },
                reported_total: None,
                cost: None,
            },
            model: model.map(str::to_string),
            ts,
            index,
            observation_indices: vec![index],
        }
    }

    #[test]
    fn computes_hit_rates_utilization_and_reasoning_ratio_without_fabricating_zeroes() {
        let records = vec![
            make_record(
                0,
                Some(10.0),
                Some(10_000),
                Some(8_000),
                Some(500),
                Some(1_000),
                Some(400),
                Some("m1"),
            ),
            make_record(
                1,
                Some(20.0),
                Some(50_000),
                Some(45_000),
                Some(0),
                Some(1_000),
                Some(600),
                Some("m1"),
            ),
            // Session rollup must be ignored.
            Record {
                standing: Standing::Firm,
                scope: Scope::Session,
                counter: Counter::Cumulative,
                turn_id: None,
                counter_name: Some("thread_token_usage".into()),
                normalized: Normalized {
                    input_total: Some(999_999),
                    ..Default::default()
                },
                model: Some("m1".into()),
                ts: Some(25.0),
                index: 2,
                observation_indices: vec![2],
            },
        ];

        let m = compute_context_space(&records, Some(200_000), &[]);
        assert_eq!(m.step_points.len(), 2);
        assert_eq!(m.peak_input_tokens, Some(50_000));
        assert!((m.peak_context_utilization.unwrap() - 0.25).abs() < 1e-9);
        assert!((m.mean_cache_hit_rate.unwrap() - 0.85).abs() < 1e-9);
        assert!((m.weighted_cache_hit_rate.unwrap() - (53_000.0 / 60_000.0)).abs() < 1e-9);
        assert!((m.reasoning_output_ratio.unwrap() - 0.5).abs() < 1e-9);
        assert!((m.step_points[0].cache_write_ratio.unwrap() - 0.05).abs() < 1e-9);
        assert!(m.cache_drop_events.is_empty());
        assert_eq!(m.compaction_count, 0);
        assert_eq!(m.pre_compaction_peak_utilization, None);
        assert_eq!(m.post_compaction_token_reduction_ratio, None);
    }

    #[test]
    fn missing_cache_and_window_stay_none() {
        let records = vec![make_record(
            0,
            Some(1.0),
            Some(5_000),
            None,
            None,
            Some(200),
            None,
            None,
        )];
        let m = compute_context_space(&records, None, &[]);
        assert_eq!(m.step_points.len(), 1);
        assert_eq!(m.step_points[0].cache_hit_rate, None);
        assert_eq!(m.step_points[0].cache_write_ratio, None);
        assert_eq!(m.step_points[0].context_utilization, None);
        assert_eq!(m.mean_cache_hit_rate, None);
        assert_eq!(m.weighted_cache_hit_rate, None);
        assert_eq!(m.reasoning_output_ratio, None);
        assert_eq!(m.peak_context_utilization, None);
    }

    #[test]
    fn detects_cache_drop_with_and_without_compaction() {
        let records = vec![
            make_record(
                0,
                Some(10.0),
                Some(100_000),
                Some(90_000),
                None,
                Some(500),
                None,
                Some("m"),
            ),
            // Drop WITH compaction between t=10 and t=20 (0.90 -> 0.10, cur_in=20_000)
            make_record(
                1,
                Some(20.0),
                Some(20_000),
                Some(2_000),
                None,
                Some(500),
                None,
                Some("m"),
            ),
            make_record(
                2,
                Some(30.0),
                Some(30_000),
                Some(24_000),
                None,
                Some(500),
                None,
                Some("m"),
            ),
            // Drop WITHOUT compaction (0.80 -> 0.20, cur_in=30_000)
            make_record(
                3,
                Some(40.0),
                Some(30_000),
                Some(6_000),
                None,
                Some(500),
                None,
                Some("m"),
            ),
            // Small call below 4000 threshold -> NOT a drop event
            make_record(
                4,
                Some(50.0),
                Some(20_000),
                Some(18_000),
                None,
                Some(100),
                None,
                Some("m"),
            ),
            make_record(
                5,
                Some(60.0),
                Some(3_999),
                Some(0),
                None,
                Some(100),
                None,
                Some("m"),
            ),
        ];
        let compactions = vec![CompactionMarker::at_ts(15.0)];
        let m = compute_context_space(&records, Some(200_000), &compactions);

        assert_eq!(m.compaction_count, 1);
        assert_eq!(m.cache_drop_events.len(), 2);

        assert!(m.cache_drop_events[0].associated_compaction);
        assert!((m.cache_drop_events[0].prev_cache_hit_rate - 0.9).abs() < 1e-9);
        assert!((m.cache_drop_events[0].cur_cache_hit_rate - 0.1).abs() < 1e-9);
        assert!((m.cache_drop_events[0].drop_delta - 0.8).abs() < 1e-9);

        assert!(!m.cache_drop_events[1].associated_compaction);
        assert_eq!(m.cache_drop_events[1].prev_seq_or_index, 2);
        assert_eq!(m.cache_drop_events[1].cur_seq_or_index, 3);

        // Pre-compaction peak utilization: 100_000 / 200_000 = 0.5
        assert!((m.pre_compaction_peak_utilization.unwrap() - 0.5).abs() < 1e-9);
        // Reduction: (100_000 - 20_000) / 100_000 = 0.8
        assert!((m.post_compaction_token_reduction_ratio.unwrap() - 0.8).abs() < 1e-9);
    }

    #[test]
    fn extracts_codex_context_window_from_meta_and_token_count() {
        let lines = format!(
            "{}\n",
            [
                r#"{"type":"session_meta","payload":{"cwd":"/tmp","context_window":128000}}"#,
                r#"{"type":"event_msg","payload":{"type":"user_message","message":"hello"}}"#,
            ]
            .join("\n")
        );
        assert_eq!(
            extract_codex_context_window_from_bytes(lines.as_bytes()),
            Some(128_000)
        );

        let with_token_count = format!(
            "{}\n",
            [
                r#"{"type":"session_meta","payload":{"cwd":"/tmp","context_window":128000}}"#,
                r#"{"type":"event_msg","payload":{"type":"token_count","info":{"model_context_window":272000}}}"#,
            ]
            .join("\n")
        );
        assert_eq!(
            extract_codex_context_window_from_bytes(with_token_count.as_bytes()),
            Some(272_000)
        );

        let none_present = "{\"type\":\"session_meta\",\"payload\":{\"cwd\":\"/tmp\"}}\n";
        assert_eq!(
            extract_codex_context_window_from_bytes(none_present.as_bytes()),
            None
        );
    }

    #[test]
    fn extracts_compaction_markers_from_activity_json() {
        let activity = json!({
            "schema": "seshkit.activity/v1",
            "events": [
                {"seq": 1, "type": "user_message", "ts": 100.0},
                {"seq": 5, "type": "compaction", "ts": 150.0, "text": "summary"},
                {"seq": 9, "type": "assistant_message", "ts": 160.0}
            ]
        });
        let markers = extract_compaction_markers_from_activity(&activity);
        assert_eq!(
            markers,
            vec![CompactionMarker {
                seq_or_index: Some(5),
                ts: Some(150.0),
            }]
        );
    }
}
