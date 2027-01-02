//! Kimi and Antigravity native performance & temporal event extractors.

use std::collections::VecDeque;
use std::path::Path;

use serde_json::Value;

use crate::jsonl;

use super::{
    derive_rate, is_edit_tool_name, is_verify_tool_call, nonneg_u64, parse_ts_sec, positive_finite,
    ExtractedPerf, PerfEvidence, PerformanceRecord, TemporalEvent,
};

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

pub(super) fn extract_kimi_perf(path: &Path) -> ExtractedPerf {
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

pub(super) fn extract_antigravity_perf(path: &Path) -> ExtractedPerf {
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
