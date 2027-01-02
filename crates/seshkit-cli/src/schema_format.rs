//! Schema normalization and JSON projection helpers for `tools`, `mcp`, and `eval`.

use std::path::Path;

use serde_json::{json, Value};
use seshkit_core::activity::read_activity;
use seshkit_core::models::SessionInfo;
use seshkit_core::redact::RedactOptions;
use seshkit_core::tools::{
    load_paired_calls_for_session, pair_calls_from_activity_json, PairedToolCall, TOOLS_SCHEMA_ID,
};
use seshkit_stats::collisions::CollisionReport;
use seshkit_stats::context_space::{extract_codex_context_window, ContextSpaceMetrics};
use seshkit_stats::eval_batch::{
    session_input_from_activity, EvalSessionInput, InterventionSummary, TailIntegrity,
    TrajectoryHealth,
};

use crate::helpers::load_usage_observations_for_session;

pub(crate) fn normalize_file_count_rows(arr: Option<&mut Value>) {
    let Some(items) = arr.and_then(Value::as_array_mut) else {
        return;
    };
    for item in items {
        if let Some(obj) = item.as_object_mut() {
            if !obj.contains_key("file_path") {
                if let Some(path) = obj.remove("path") {
                    obj.insert("file_path".into(), path);
                }
            }
        }
    }
}

pub(crate) fn normalize_file_footprint(mut fp: Value) -> Value {
    if let Some(obj) = fp.as_object_mut() {
        normalize_file_count_rows(obj.get_mut("edit_churn"));
        normalize_file_count_rows(obj.get_mut("re_read_files"));
    }
    fp
}

pub(crate) fn normalize_tool_call_record(mut call: Value) -> Value {
    if let Some(obj) = call.as_object_mut() {
        let call_id = obj
            .get("call_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        if !matches!(obj.get("evidence"), Some(Value::Object(_))) {
            obj.insert(
                "evidence".into(),
                json!({
                    "origin": "native",
                    "field": "tool_call",
                    "record": call_id,
                }),
            );
        }
        if let Some(ev) = obj.get("exit_code_evidence").cloned() {
            if let Some(s) = ev.as_str() {
                let origin = match s {
                    "native" => "native",
                    "parsed" | "inferred" => "inferred",
                    _ => "unknown",
                };
                obj.insert(
                    "exit_code_evidence".into(),
                    json!({
                        "origin": origin,
                        "field": "exit_code",
                        "record": call_id,
                    }),
                );
            }
        }
    }
    call
}

pub(crate) fn reshape_tools_report_to_schema(
    raw: Value,
    runtime: Option<&str>,
    session_id: Option<&str>,
) -> Value {
    let total_calls = raw["total_calls"].as_u64().unwrap_or(0);
    let scanned_sessions = raw["scanned_sessions"].as_u64().unwrap_or(0);
    let state = if total_calls > 0 {
        "available"
    } else {
        "empty"
    };
    let by_tool = raw.get("by_tool").cloned().unwrap_or_else(|| json!([]));
    let by_kind = raw.get("by_kind").cloned().unwrap_or_else(|| json!([]));
    let by_shell_error = raw
        .get("by_shell_error")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let retries = raw.get("retries").cloned().unwrap_or_else(|| {
        json!({
            "exact_duplicate_repeats": 0,
            "max_identical_streak": 0,
            "post_failure_retries": 0,
            "recovered_retries": 0,
        })
    });
    let file_footprint = normalize_file_footprint(
        raw.get("file_footprint")
            .cloned()
            .unwrap_or_else(|| json!({"unique_files_read": 0, "unique_files_written": 0})),
    );
    let bloat_top_outputs = raw
        .get("bloat_top_outputs")
        .cloned()
        .unwrap_or_else(|| json!([]));

    let mut ok_count = 0u64;
    let mut error_count = 0u64;
    let mut denied_count = 0u64;
    let mut timeout_count = 0u64;
    let mut unmatched_count = 0u64;
    if let Some(rows) = by_tool.as_array() {
        for r in rows {
            ok_count += r["ok_count"].as_u64().unwrap_or(0);
            error_count += r["error_count"].as_u64().unwrap_or(0);
            denied_count += r["denied_count"].as_u64().unwrap_or(0);
            timeout_count += r["timeout_count"].as_u64().unwrap_or(0);
            unmatched_count += r["unmatched_count"].as_u64().unwrap_or(0);
        }
    }

    let summary = raw
        .get("summary")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| {
            json!({
                "total_calls": total_calls,
                "ok_count": ok_count,
                "error_count": error_count,
                "denied_count": denied_count,
                "timeout_count": timeout_count,
                "unmatched_count": unmatched_count,
                "by_tool": by_tool,
                "by_kind": by_kind,
                "by_shell_error": by_shell_error,
                "retries": retries,
                "file_footprint": file_footprint,
                "bloat_top_outputs": bloat_top_outputs,
            })
        });

    let mut out = json!({
        "schema": TOOLS_SCHEMA_ID,
        "state": state,
        "coverage": if total_calls > 0 { "partial" } else { "not_recorded" },
        "session_count": scanned_sessions,
        "total_calls": total_calls,
        "summary": summary,
    });
    if let Some(rt) = runtime {
        out["runtime"] = json!(rt);
    }
    if let Some(sid) = session_id {
        out["session_id"] = json!(sid);
    }
    if let Some(Value::Array(calls)) = raw.get("calls") {
        let norm_calls: Vec<Value> = calls
            .iter()
            .cloned()
            .map(normalize_tool_call_record)
            .collect();
        out["calls"] = Value::Array(norm_calls);
    }
    out
}

pub(crate) fn load_eval_input_and_calls(
    session: &SessionInfo,
) -> (EvalSessionInput, Vec<PairedToolCall>) {
    let path = Path::new(&session.path);
    let session_ref = session.key();
    let activity_val = read_activity(&session.source, &session.id, path)
        .ok()
        .and_then(|snap| serde_json::to_value(snap).ok());
    let (mut input, calls) = match activity_val {
        Some(ref val) => {
            let mut inp = session_input_from_activity(
                &session_ref,
                &session.source,
                &session.id,
                &session.cwd,
                val,
            );
            inp.loop_count = session.loop_count;
            let paired =
                pair_calls_from_activity_json(val, &session_ref, &session.source, &session.cwd);
            (inp, paired)
        }
        None => (
            EvalSessionInput {
                session_ref,
                runtime: session.source.clone(),
                id: session.id.clone(),
                cwd: session.cwd.clone(),
                loop_count: session.loop_count,
                terminal_error_kind: session.terminal_error_kind.clone(),
                ..Default::default()
            },
            load_paired_calls_for_session(session),
        ),
    };
    if input.model_context_window.is_none() && session.source == "codex" {
        input.model_context_window = extract_codex_context_window(path);
    }
    if let Some(obs) = load_usage_observations_for_session(session) {
        if !obs.is_empty() {
            input.usage_records = Some(seshkit_stats::usage::reconcile(&obs));
        }
    }
    if input.terminal_error_kind.is_none() {
        input.terminal_error_kind = session.terminal_error_kind.clone();
    }
    (input, calls)
}

pub(crate) fn context_space_to_schema(cs: &ContextSpaceMetrics) -> Value {
    let step_points: Vec<Value> = cs
        .step_points
        .iter()
        .map(|p| {
            json!({
                "index": p.seq_or_index,
                "seq": (p.seq_or_index > 0).then_some(p.seq_or_index),
                "ts": p.ts,
                "model": p.model,
                "input_total": p.input_total,
                "input_uncached": p.input_uncached,
                "cache_read": p.cache_read,
                "cache_write": p.cache_write,
                "output_total": p.output_total,
                "reasoning": p.reasoning,
                "cache_hit_rate": p.cache_hit_rate,
                "cache_write_ratio": p.cache_write_ratio,
                "context_utilization": p.context_utilization,
            })
        })
        .collect();
    let cache_drop_events: Vec<Value> = cs
        .cache_drop_events
        .iter()
        .map(|d| {
            json!({
                "prev_index": d.prev_seq_or_index,
                "cur_index": d.cur_seq_or_index,
                "ts": d.cur_ts,
                "prev_cache_hit_rate": d.prev_cache_hit_rate,
                "cur_cache_hit_rate": d.cur_cache_hit_rate,
                "drop_magnitude": d.drop_delta,
                "cur_input_total": d.cur_input_total,
                "associated_compaction": d.associated_compaction,
            })
        })
        .collect();
    json!({
        "model_context_window": cs.model_context_window,
        "step_points": step_points,
        "peak_input_tokens": cs.peak_input_tokens,
        "peak_context_utilization": cs.peak_context_utilization,
        "mean_cache_hit_rate": cs.mean_cache_hit_rate,
        "reasoning_output_ratio": cs.reasoning_output_ratio,
        "cache_drop_events": cache_drop_events,
        "compaction_count": cs.compaction_count,
        "pre_compaction_peak_utilization": cs.pre_compaction_peak_utilization,
        "post_compaction_token_reduction_ratio": cs.post_compaction_token_reduction_ratio,
    })
}

pub(crate) fn trajectory_health_to_schema(th: &TrajectoryHealth) -> Value {
    let mut anti_patterns = Vec::new();
    if th.max_identical_tool_streak >= 3 {
        anti_patterns.push("stuck_in_loop");
    }
    if th.max_consecutive_tool_errors >= 3 {
        anti_patterns.push("consecutive_tool_errors");
    }
    if th.post_verification_edits > 0 {
        anti_patterns.push("post_verification_edits");
    }
    if th.verification_omission {
        anti_patterns.push("verification_omission");
    }
    if th.backtracking_count > 0 {
        anti_patterns.push("backtracking");
    }
    let pb = &th.phase_breakdown;
    let vm = &th.verbosity_metrics;
    json!({
        "max_identical_tool_streak": th.max_identical_tool_streak,
        "identical_repeat_calls": th.identical_repeat_calls,
        "max_consecutive_tool_errors": th.max_consecutive_tool_errors,
        "error_recovery_chains": th.error_recovery_chains,
        "median_recovery_calls": th.median_error_recovery_calls,
        "phase_breakdown": {
            "explore": { "count": pb.explore, "ratio": pb.explore_ratio },
            "implement": { "count": pb.implement, "ratio": pb.implement_ratio },
            "verify": { "count": pb.verify, "ratio": pb.verify_ratio },
            "other": { "count": pb.other, "ratio": pb.other_ratio },
        },
        "post_verification_edits": th.post_verification_edits,
        "verification_omission": th.verification_omission,
        "backtracking_count": th.backtracking_count,
        "anti_patterns": anti_patterns,
        "verbosity_metrics": {
            "assistant_turns": vm.assistant_turns,
            "total_assistant_chars": vm.total_assistant_chars,
            "median_assistant_chars": vm.median_assistant_chars,
            "total_thinking_chars": vm.total_thinking_chars,
            "thinking_to_visible_ratio": vm.thinking_to_visible_ratio,
            "text_only_assistant_turns": vm.text_only_assistant_turns,
        },
    })
}

pub(crate) fn tail_integrity_to_schema(ti: &TailIntegrity) -> Value {
    let ladder = &ti.evidence_ladder;
    let level = if ladder.has_visual_or_ui_check {
        "visual_or_ui_check"
    } else if ladder.has_passing_verification_after_last_edit {
        "passing_after_last_edit"
    } else if ladder.has_command_verification {
        "command_run"
    } else if ladder.has_edits {
        "edits_only"
    } else {
        "none"
    };
    let open_calls: Vec<Value> = ti
        .open_tool_calls
        .iter()
        .map(|c| {
            json!({
                "call_id": c.call_id,
                "name": c.name,
                "seq": (c.seq > 0).then_some(c.seq),
                "ts": c.ts,
            })
        })
        .collect();
    let unrec: Vec<Value> = ti
        .unrecovered_errors
        .iter()
        .map(|e| {
            let msg = e
                .message
                .clone()
                .or_else(|| e.error_kind.clone())
                .or_else(|| e.name.clone())
                .unwrap_or_else(|| "error".to_string());
            json!({
                "kind": e.error_kind,
                "call_id": e.call_id,
                "seq": (e.seq > 0).then_some(e.seq),
                "ts": e.ts,
                "message": msg,
            })
        })
        .collect();
    let last_human =
        if ti.last_substantive_human_turn_seq.is_some() || ti.last_substantive_human_ts.is_some() {
            json!({
                "seq": ti.last_substantive_human_turn_seq.filter(|s| *s > 0),
                "ts": ti.last_substantive_human_ts,
                "turn_id": Value::Null,
            })
        } else {
            Value::Null
        };
    json!({
        "open_tool_calls": open_calls,
        "unrecovered_errors": unrec,
        "verification_evidence_level": level,
        "evidence_ladder": {
            "has_edits": ladder.has_edits,
            "has_command_verification": ladder.has_command_verification,
            "has_passing_verification_after_last_edit": ladder.has_passing_verification_after_last_edit,
            "has_visual_or_ui_check": ladder.has_visual_or_ui_check,
            "terminal_status": ladder.terminal_status,
            "terminal_error_kind": ladder.terminal_error_kind,
        },
        "last_substantive_human_turn": last_human,
    })
}

pub(crate) fn intervention_summary_to_schema(is: &InterventionSummary) -> Value {
    let windows: Vec<Value> = is
        .windows
        .iter()
        .map(|w| {
            json!({
                "turn_index": w.turn_index,
                "turn_seq": (w.seq > 0).then_some(w.seq),
                "turn_id": Value::Null,
                "ts": w.ts,
                "pre": {
                    "elapsed_since_start_ms": w.pre.elapsed_since_start_ms,
                    "elapsed_since_prev_turn_ms": w.pre.elapsed_since_prev_turn_ms,
                    "tool_calls_before": w.pre.tool_calls_before,
                    "edited_files_before": w.pre.edited_files_before,
                    "edited_file_count_before": w.pre.edited_file_count_before,
                    "errors_before": w.pre.errors_before,
                    "tokens_before": w.pre.tokens_before,
                },
                "post": {
                    "time_to_first_action_ms": w.post.time_to_first_action_ms,
                    "edited_files_after": w.post.edited_files_after,
                    "tool_calls_after": w.post.tool_calls_after,
                    "recovered_previous_error": w.post.recovered_previous_error,
                    "further_human_interventions_remaining": w.post.further_human_interventions_remaining,
                },
            })
        })
        .collect();
    json!({
        "raw_user_turns": is.raw_user_turns,
        "clean_human_turns": is.clean_human_turns,
        "media_attached_human_turns": is.media_attached_human_turns,
        "windows": windows,
    })
}

pub(crate) fn collision_report_to_schema(cr: &CollisionReport) -> Value {
    let collisions: Vec<Value> = cr
        .collisions
        .iter()
        .map(|c| {
            let refs: Vec<String> = c.sessions.iter().map(|s| s.session_ref.clone()).collect();
            json!({
                "path": c.path,
                "sessions": refs,
                "session_details": c.sessions,
                "first_ts": c.first_ts,
                "last_ts": c.last_ts,
                "span_secs": c.span_secs,
                "write_count": c.write_count,
            })
        })
        .collect();
    json!({
        "window_secs": cr.window_secs,
        "collision_count": cr.collision_count,
        "affected_files": cr.affected_files,
        "affected_sessions": cr.affected_sessions,
        "collisions": collisions,
    })
}

pub(crate) fn redaction_meta(opts: &Option<RedactOptions>) -> Value {
    match opts {
        Some(o) => json!({
            "redact_secrets": o.redact_secrets,
            "redact_pii": o.redact_pii,
            "redact_home": o.redact_home,
            "metadata_only": o.metadata_only,
        }),
        None => json!({
            "redact_secrets": false,
            "redact_pii": false,
            "redact_home": false,
            "metadata_only": false,
        }),
    }
}
