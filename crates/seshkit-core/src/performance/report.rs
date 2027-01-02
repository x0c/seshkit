//! Performance aggregation, window filtering, and report assembly.

use std::collections::BTreeMap;
use std::path::Path;

use crate::commands::resolve_ref_projected;
use crate::envelope::ApiError;
use crate::models::SessionInfo;
use crate::parsers::ScanOptions;

use super::extract_claude_opencode::{extract_claude_perf, extract_opencode_perf};
use super::extract_kimi_ag::{extract_antigravity_perf, extract_kimi_perf};
use super::extract_pi_codex::{extract_codex_perf, extract_pi_perf};
use super::temporal::compute_temporal_breakdown;
use super::{
    ExtractedPerf, IntervalSample, PerformanceQuery, PerformanceRecord, PerformanceWindow,
    TemporalEvent, PERFORMANCE_SCHEMA_ID,
};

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
