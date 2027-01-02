//! Claude and OpenCode native performance & temporal event extractors.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::Value;

use crate::jsonl;
use crate::parsers::open_sqlite_ro_low_io;
use crate::parsers::opencode::table_exists;

use super::{
    derive_rate, is_edit_tool_name, is_verify_tool_call, nonneg_u64, parse_ts_sec, positive_finite,
    ExtractedPerf, PerfEvidence, PerformanceRecord, TemporalEvent,
};

// ---------------------------------------------------------------------------
// Claude (`system.turn_duration`, `cost-state`, `thinkingDurationMs`, `api-request` join)
// ---------------------------------------------------------------------------

pub(super) fn extract_claude_perf(path: &Path) -> ExtractedPerf {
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

pub(super) fn extract_opencode_perf(path: &Path, session_id: &str) -> ExtractedPerf {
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
