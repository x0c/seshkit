//! 6-bucket temporal waterfall and interval overlap arithmetic.

use std::collections::{BTreeMap, HashMap, VecDeque};

use super::{add_opt_ms, is_edit_tool_name, IntervalSample, TemporalBreakdown, TemporalEvent};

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
