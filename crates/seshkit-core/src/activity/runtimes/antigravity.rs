use super::*;
use crate::parsers::{antigravity as ag, antigravity_errors};
use std::collections::VecDeque;

fn ag_usage(entry: &Value, record: &str) -> Option<Usage> {
    let u = entry.get("usage").unwrap_or(entry);
    non_empty_usage(
        model_name(entry.get("model").or_else(|| u.get("model"))),
        u64_opt(u.get("input_tokens").or_else(|| u.get("prompt_tokens"))),
        u64_opt(
            u.get("output_tokens")
                .or_else(|| u.get("candidates_token_count")),
        ),
        u64_opt(
            u.get("cache_read_tokens")
                .or_else(|| u.get("cached_content_token_count")),
        ),
        u64_opt(u.get("cache_write_tokens")),
        rec_evidence("native", record.to_owned(), "usage"),
    )
}

pub(in crate::activity) fn read_antigravity(
    id: &str,
    path: &Path,
) -> Result<ActivitySnapshot, ApiError> {
    let (bytes, base_hash) = read_committed_jsonl(path, id)?;
    let mut hash = DefaultHasher::new();
    base_hash.hash(&mut hash);
    let mut span = SpanActivity::new(false);
    let mut tracker = ag::AntigravityTurnTracker::new();
    let mut pending = VecDeque::<(Option<i64>, String, String)>::new();
    let mut prev_assistant_text: Option<String> = None;
    let mut parked_async_done: Option<(String, Option<usize>)> = None;

    for (idx, entry) in antigravity_errors::rows(path, &bytes).enumerate() {
        if !entry.is_object() {
            continue;
        }
        tracker.observe(&entry, idx + 1);
        let step = entry["step_index"].as_i64();
        let kind = entry["type"].as_str().unwrap_or("");
        let status = entry["status"].as_str().unwrap_or("");
        kind.hash(&mut hash);
        step.hash(&mut hash);
        status.hash(&mut hash);

        let record_tag = step
            .map(|s| format!("step:{s}"))
            .unwrap_or_else(|| format!("row:{}", idx + 1));
        let ts = parse_json_timestamp(entry.get("timestamp"))
            .or_else(|| parse_json_timestamp(entry.get("created_at")));

        match kind {
            "USER_INPUT" if ag::is_human_user_row(&entry) => {
                pending.clear();
                prev_assistant_text = None;
                parked_async_done = None;
                if let Some(raw) = entry["content"].as_str() {
                    let text = ag::unwrap_user_request_with_media(raw);
                    if !text.is_empty() {
                        span.push_human_user(
                            ts,
                            None,
                            text,
                            rec_evidence("native", record_tag, "content"),
                        );
                    }
                }
            }
            "PLANNER_RESPONSE" => {
                let mut pending_usage = ag_usage(&entry, &record_tag);
                let mut emitted = Vec::new();

                if let Some(thought) =
                    label(&entry["thinking"]).or_else(|| label(&entry["thought"]))
                {
                    let mut ev = ActivityEvent::base(
                        0,
                        "thinking",
                        ts,
                        rec_evidence("native", record_tag.clone(), "thinking"),
                    );
                    ev.text = Some(thought.to_owned());
                    ev.usage = pending_usage.take();
                    emitted.push(span.push_event(ev, false));
                }

                let text = ag::extract_planner_text(&entry);
                if !text.is_empty() {
                    if prev_assistant_text.as_deref() != Some(text.as_str()) {
                        prev_assistant_text = Some(text.clone());
                        let mut ev = ActivityEvent::base(
                            0,
                            "assistant_message",
                            ts,
                            rec_evidence("native", record_tag.clone(), "response"),
                        );
                        ev.text = Some(text);
                        ev.usage = pending_usage.take();
                        emitted.push(span.push_event(ev, false));
                    }
                } else if let Some(err_txt) = ag::extract_error_text(&entry) {
                    let err_kind = classify_error_kind(None, &err_txt);
                    let mut ev = ActivityEvent::base(
                        0,
                        "assistant_message",
                        ts,
                        rec_evidence("native", record_tag.clone(), "error"),
                    );
                    ev.text = Some(err_txt.clone());
                    ev.error = Some(EventError {
                        kind: err_kind,
                        message: err_txt,
                        code: None,
                        evidence: rec_evidence("native", record_tag.clone(), "error"),
                    });
                    emitted.push(span.push_event(ev, false));
                }

                let calls = entry["tool_calls"].as_array();
                let has_calls = calls.is_some_and(|c| !c.is_empty());
                if let Some(calls) = calls {
                    for (c_idx, call) in calls.iter().enumerate().filter(|(_, c)| c.is_object()) {
                        let name = label(&call["name"]).unwrap_or("tool").to_owned();
                        let call_id = label(&call["id"])
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("{}-{c_idx}", idx + 1));
                        let is_question = name == "ask_question" || name.ends_with(":ask_question");
                        pending.push_back((
                            step.and_then(|s| s.checked_add(c_idx as i64 + 1)),
                            call_id.clone(),
                            name.clone(),
                        ));
                        let mut ev = ActivityEvent::base(
                            0,
                            "tool_call",
                            ts,
                            rec_evidence("native", record_tag.clone(), "tool_calls"),
                        );
                        ev.name = Some(name);
                        ev.call_id = Some(call_id);
                        ev.raw_input =
                            decode_tool_input(call.get("args").or_else(|| call.get("arguments")));
                        ev.usage = pending_usage.take();
                        emitted.push(span.push_event(ev, is_question));
                    }
                }

                if matches!(status, "CANCELED" | "CANCELLED") {
                    parked_async_done = None;
                    span.set_native_terminal(Outcome {
                        status: "interrupted",
                        evidence: rec_evidence("native", record_tag, "status"),
                        stop_reason: Some(status.to_owned()),
                        error: Some(NativeError {
                            message: Some("Cancelled".to_owned()),
                            code: None,
                        }),
                    });
                } else if status == "DONE" && !has_calls && prev_assistant_text.is_some() {
                    if !tracker.pending_async.is_empty() {
                        parked_async_done = Some((record_tag.clone(), emitted.last().copied()));
                        span.set_native_terminal(Outcome {
                            status: "in_progress",
                            evidence: rec_evidence("native", record_tag, "pending_async"),
                            stop_reason: None,
                            error: None,
                        });
                    } else {
                        parked_async_done = None;
                        if let Some(&last_idx) = emitted.last() {
                            span.events[last_idx].stop_reason = Some("DONE".to_owned());
                        }
                        span.set_native_terminal(Outcome {
                            status: "completed",
                            evidence: rec_evidence("native", record_tag, "status"),
                            stop_reason: Some("DONE".to_owned()),
                            error: None,
                        });
                    }
                } else if has_calls {
                    parked_async_done = None;
                    span.set_native_terminal(Outcome {
                        status: "in_progress",
                        evidence: rec_evidence("native", record_tag, "tool_calls"),
                        stop_reason: None,
                        error: None,
                    });
                }
            }
            "ERROR_MESSAGE" | "ERROR" | "SYSTEM_MESSAGE" => {
                if let Some(err_txt) = ag::extract_error_text(&entry) {
                    err_txt.hash(&mut hash);
                    let err_kind = classify_error_kind(None, &err_txt);
                    let mut ev = ActivityEvent::base(
                        0,
                        "assistant_message",
                        ts,
                        rec_evidence("native", record_tag.clone(), "error"),
                    );
                    ev.text = Some(err_txt.clone());
                    ev.error = Some(EventError {
                        kind: err_kind,
                        message: err_txt.clone(),
                        code: None,
                        evidence: rec_evidence("native", record_tag.clone(), "error"),
                    });
                    span.push_event(ev, false);
                    span.set_native_terminal(Outcome {
                        status: if err_kind == "user_interrupt" {
                            "interrupted"
                        } else {
                            "failed"
                        },
                        evidence: rec_evidence("native", record_tag, "error"),
                        stop_reason: (!status.is_empty()).then(|| status.to_owned()),
                        error: Some(NativeError {
                            message: Some(err_txt),
                            code: None,
                        }),
                    });
                }
            }
            "RUN_COMMAND" | "VIEW_FILE" | "LIST_DIRECTORY" | "CODE_ACTION" | "SEARCH_WEB"
            | "GREP_SEARCH" | "GENERIC" => {
                let matched = pending
                    .iter()
                    .position(|(target, _, _)| target.is_some() && *target == step)
                    .and_then(|pos| pending.remove(pos))
                    .or_else(|| pending.pop_front());
                let raw_output = entry.get("content").or_else(|| entry.get("error")).cloned();
                if matched.is_some() || raw_output.is_some() {
                    let result = match status {
                        "DONE" => Some(ToolResultOutcome {
                            status: "ok",
                            evidence: rec_evidence("native", record_tag.clone(), "status"),
                        }),
                        "ERROR" | "INVALID" => Some(ToolResultOutcome {
                            status: "error",
                            evidence: rec_evidence("native", record_tag.clone(), "status"),
                        }),
                        _ => None,
                    };
                    let mut ev = ActivityEvent::base(
                        0,
                        "tool_result",
                        ts,
                        rec_evidence("native", record_tag, "status"),
                    );
                    if let Some((_, cid, cname)) = matched {
                        ev.call_id = Some(cid);
                        ev.name = Some(cname);
                    }
                    ev.raw_output = raw_output;
                    ev.result = result;
                    span.push_event(ev, false);
                }
            }
            _ => {}
        }
    }

    tracker.reconcile_pending_async_with_db(path);
    if tracker.pending_async.is_empty() {
        if let Some((record_tag, last_idx)) = parked_async_done {
            "reconciled_done".hash(&mut hash);
            if let Some(idx) = last_idx {
                span.events[idx].stop_reason = Some("DONE".to_owned());
            }
            span.set_native_terminal(Outcome {
                status: "completed",
                evidence: rec_evidence("native", record_tag, "status"),
                stop_reason: Some("DONE".to_owned()),
                error: None,
            });
        }
    }

    let (events, turns) = span.finish();
    Ok(finish_snapshot(
        "antigravity",
        id,
        hash.finish(),
        events,
        turns,
    ))
}

// ---------------------------------------------------------------------------
// OpenCode (SQLite V1 & V2, WAL-visible read transaction)
// ---------------------------------------------------------------------------
