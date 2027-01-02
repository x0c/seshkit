//! Rayon-parallel batch evaluation runner and native usage/collision rollup.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rayon::prelude::*;
use seshkit_core::parsers::{registered_parsers, ScanOptions};

use crate::collisions::{detect_concurrent_collisions, FileWriteEvent};
use crate::context_space::{compute_context_space, extract_codex_context_window, CompactionMarker};
use crate::session::cwd_exclusion;
use crate::usage::{self, Counter, Normalized, Observation, Record, Scope, Standing};
use crate::{antigravity, claude, codex, opencode, pi};

use super::extract::{canonical_tool_kind, extract_file_path, is_edit_kind, percentile_u64};
use super::metrics::{
    compute_intervention_windows, compute_tail_integrity, compute_trajectory_health,
};
use super::*;

fn records_from_eval_events(events: &[EvalEvent]) -> Vec<Record> {
    let mut records = Vec::new();
    for ev in events {
        let has_usage = ev.input_tokens.is_some()
            || ev.output_tokens.is_some()
            || ev.cache_read_tokens.is_some()
            || ev.cache_write_tokens.is_some()
            || ev.reasoning_tokens.is_some();
        if !has_usage {
            continue;
        }
        let cache_read = ev.cache_read_tokens;
        let cache_write = ev.cache_write_tokens;
        // Activity snapshots already store normalized totals or uncached input;
        // keep input_total directly when present and derive hit rate from cache_read/input_total.
        let input_total = ev.input_tokens;
        let input_uncached = match (input_total, cache_read, cache_write) {
            (Some(it), cr, cw) if it >= cr.unwrap_or(0) + cw.unwrap_or(0) => {
                Some(it - cr.unwrap_or(0) - cw.unwrap_or(0))
            }
            _ => None,
        };
        let total = match (input_total, ev.output_tokens) {
            (Some(i), Some(o)) => Some(i + o),
            _ => None,
        };
        let index = records.len();
        records.push(Record {
            standing: Standing::Firm,
            scope: Scope::Message,
            counter: Counter::Absolute,
            turn_id: ev.turn_id.clone(),
            counter_name: None,
            normalized: Normalized {
                input_total,
                input_uncached,
                cache_read,
                cache_write,
                output_total: ev.output_tokens,
                reasoning: ev.reasoning_tokens,
                total,
                reported_total: None,
                cost: None,
            },
            model: ev.model.clone(),
            ts: ev.ts.filter(|t| t.is_finite()),
            index,
            observation_indices: vec![index],
        });
    }
    records
}

fn compaction_markers_from_events(events: &[EvalEvent]) -> Vec<CompactionMarker> {
    events
        .iter()
        .filter(|e| e.kind == "compaction")
        .map(|e| CompactionMarker::at_seq_ts(e.seq, e.ts))
        .collect()
}

fn write_events_from_session(input: &EvalSessionInput) -> Vec<FileWriteEvent> {
    let mut out = Vec::new();
    for ev in &input.events {
        if ev.kind != "tool_call" {
            continue;
        }
        let Some(ts) = ev.ts.filter(|t| t.is_finite()) else {
            continue;
        };
        let canonical = canonical_tool_kind(ev.name.as_deref().unwrap_or(""));
        if !is_edit_kind(canonical) {
            continue;
        }
        let Some(path) = extract_file_path(ev.raw_input.as_ref()) else {
            continue;
        };
        out.push(FileWriteEvent {
            session_ref: input.session_ref.clone(),
            runtime: input.runtime.clone(),
            cwd: input.cwd.clone(),
            path,
            ts,
        });
    }
    out
}

fn evaluate_one(input: &EvalSessionInput) -> EvalSessionReport {
    let compactions = compaction_markers_from_events(&input.events);
    let owned_records;
    let records = match input.usage_records.as_deref() {
        Some(r) => r,
        None => {
            owned_records = records_from_eval_events(&input.events);
            &owned_records
        }
    };
    let context_space = compute_context_space(records, input.model_context_window, &compactions);
    let interventions = compute_intervention_windows(&input.events, &input.cwd);
    let trajectory_health = compute_trajectory_health(&input.events);
    let tail_integrity = compute_tail_integrity(input);
    let write_events = write_events_from_session(input);

    let mut model_set = BTreeSet::new();
    for ev in &input.events {
        if let Some(ref m) = ev.model {
            if !m.trim().is_empty() {
                model_set.insert(m.clone());
            }
        }
    }
    for r in records {
        if let Some(ref m) = r.model {
            if !m.trim().is_empty() {
                model_set.insert(m.clone());
            }
        }
    }

    EvalSessionReport {
        session_ref: input.session_ref.clone(),
        runtime: input.runtime.clone(),
        id: input.id.clone(),
        cwd: input.cwd.clone(),
        models: model_set.into_iter().collect(),
        loop_count: input.loop_count,
        context_space,
        interventions,
        trajectory_health,
        tail_integrity,
        write_events,
    }
}

/// Evaluate a slice of pre-loaded sessions in parallel using Rayon and compute
/// cross-session concurrent file write collisions plus aggregate totals.
pub fn evaluate_sessions(
    sessions: &[EvalSessionInput],
    collision_window_secs: f64,
) -> EvalBatchReport {
    let per_session: Vec<EvalSessionReport> = sessions.par_iter().map(evaluate_one).collect();

    let all_writes: Vec<FileWriteEvent> = per_session
        .iter()
        .flat_map(|s| s.write_events.iter().cloned())
        .collect();
    let collisions = detect_concurrent_collisions(&all_writes, collision_window_secs);

    let mut by_runtime: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_model: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_terminal_status: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_error_kind: BTreeMap<String, usize> = BTreeMap::new();
    let mut loop_counts: Vec<u64> = Vec::new();
    let mut sessions_with_edits = 0usize;
    let mut verification_omission_count = 0usize;
    let mut cache_hit_rates: Vec<f64> = Vec::new();

    for s in &per_session {
        *by_runtime.entry(s.runtime.clone()).or_insert(0) += 1;
        for m in &s.models {
            *by_model.entry(m.clone()).or_insert(0) += 1;
        }
        *by_terminal_status
            .entry(s.tail_integrity.evidence_ladder.terminal_status.clone())
            .or_insert(0) += 1;
        if let Some(ref ek) = s.tail_integrity.evidence_ladder.terminal_error_kind {
            *by_error_kind.entry(ek.clone()).or_insert(0) += 1;
        }
        if let Some(lc) = s.loop_count {
            loop_counts.push(lc);
        }
        if s.tail_integrity.evidence_ladder.has_edits {
            sessions_with_edits += 1;
            if s.trajectory_health.verification_omission {
                verification_omission_count += 1;
            }
        }
        if let Some(hr) = s.context_space.mean_cache_hit_rate {
            cache_hit_rates.push(hr);
        }
    }

    let totals = EvalBatchTotals {
        session_count: per_session.len(),
        by_runtime,
        by_model,
        by_terminal_status,
        by_error_kind,
        median_loops: percentile_u64(&loop_counts, 0.5),
        p90_loops: percentile_u64(&loop_counts, 0.9),
        sessions_with_edits,
        verification_omission_count,
        verification_omission_rate: (sessions_with_edits > 0)
            .then(|| verification_omission_count as f64 / sessions_with_edits as f64),
        mean_cache_hit_rate: (!cache_hit_rates.is_empty())
            .then(|| cache_hit_rates.iter().sum::<f64>() / cache_hit_rates.len() as f64),
        total_collisions: collisions.collision_count,
    };

    EvalBatchReport {
        totals,
        collisions,
        sessions: per_session,
    }
}

fn load_native_observations(runtime: &str, path: &Path, id: &str) -> Option<Vec<Observation>> {
    match runtime {
        "claude" => claude::read_observations(path),
        "codex" => codex::read_observations(path),
        "pi" => pi::read_observations(path, false),
        "antigravity" => antigravity::read_observations(path),
        "opencode" => opencode::read_observations(path, id).ok(),
        _ => None,
    }
}

/// Discover sessions matching `query`, load activity + native usage records in
/// parallel using Rayon, and compute the complete [`EvalBatchReport`].
pub fn run_eval_batch(query: &EvalBatchQuery) -> EvalBatchReport {
    let base_home = query.root.clone().unwrap_or_else(|| query.home.clone());
    let scan_opts = ScanOptions {
        limit: query.limit.unwrap_or(usize::MAX / 4),
        include_missing_cwd: query.include_ignored,
        home: base_home,
    };
    let cwd_needle = query.cwd.as_deref().map(|s| s.to_ascii_lowercase());
    let rt_filter = query.runtime.as_deref().map(|s| s.to_ascii_lowercase());

    let mut discovered = Vec::new();
    for parser in registered_parsers() {
        let rt_id = parser.id();
        if let Some(ref want) = rt_filter {
            if rt_id != want.as_str() {
                continue;
            }
        }
        let Ok(sessions) = parser.scan_projected(&scan_opts, true) else {
            continue;
        };
        for s in sessions {
            if !query.include_ignored
                && cwd_exclusion(Some(s.cwd.as_str())) == Some("ephemeral_marker")
            {
                continue;
            }
            if let Some(since) = query.since {
                if s.mtime < since {
                    continue;
                }
            }
            if let Some(until) = query.until {
                if s.mtime > until {
                    continue;
                }
            }
            if let Some(ref needle) = cwd_needle {
                if !s.cwd.to_ascii_lowercase().contains(needle) {
                    continue;
                }
            }
            discovered.push(s);
        }
    }

    discovered.sort_by(|a, b| b.mtime.total_cmp(&a.mtime).then_with(|| a.id.cmp(&b.id)));
    if let Some(limit) = query.limit {
        discovered.truncate(limit);
    }

    let inputs: Vec<EvalSessionInput> = discovered
        .par_iter()
        .map(|s| {
            let path = Path::new(&s.path);
            let session_ref = s.key();
            let activity_val = seshkit_core::activity::read_activity(&s.source, &s.id, path)
                .ok()
                .and_then(|snap| serde_json::to_value(snap).ok());
            let mut input = match activity_val {
                Some(ref val) => {
                    let mut inp =
                        session_input_from_activity(&session_ref, &s.source, &s.id, &s.cwd, val);
                    inp.loop_count = s.loop_count;
                    inp
                }
                None => EvalSessionInput {
                    session_ref: session_ref.clone(),
                    runtime: s.source.clone(),
                    id: s.id.clone(),
                    cwd: s.cwd.clone(),
                    loop_count: s.loop_count,
                    terminal_error_kind: s.terminal_error_kind.clone(),
                    ..Default::default()
                },
            };
            if input.model_context_window.is_none() && s.source == "codex" {
                input.model_context_window = extract_codex_context_window(path);
            }
            if let Some(obs) = load_native_observations(&s.source, path, &s.id) {
                if !obs.is_empty() {
                    input.usage_records = Some(usage::reconcile(&obs));
                }
            }
            if input.terminal_error_kind.is_none() {
                input.terminal_error_kind = s.terminal_error_kind.clone();
            }
            input
        })
        .collect();

    evaluate_sessions(&inputs, query.collision_window_secs)
}
