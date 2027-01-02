//! Pi and Codex native performance & temporal event extractors.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::Value;

use crate::jsonl;

use super::{
    add_opt_ms, derive_rate, is_edit_tool_name, is_verify_tool_call, nonneg_u64, parse_ts_ms,
    parse_ts_sec, positive_finite, ExtractedPerf, PerfEvidence, PerformanceRecord, TemporalEvent,
};

// ---------------------------------------------------------------------------
// Pi (`durationMs` monotonic, `usage.output` inclusive of reasoning)
// ---------------------------------------------------------------------------

fn select_pi_entries(entries: &[Value], active_branch_only: bool) -> Vec<(usize, &Value)> {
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

pub(super) fn extract_pi_perf(path: &Path, active_branch_only: bool) -> ExtractedPerf {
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

pub(super) fn extract_codex_perf(path: &Path) -> ExtractedPerf {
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
