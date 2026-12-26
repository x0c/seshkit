use crate::parsers::pi;
use super::*;

fn pi_extract_user_text(content: Option<&Value>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    let raw = if let Some(s) = val.as_str() {
        s.trim().to_owned()
    } else if let Some(arr) = val.as_array() {
        arr.iter()
            .filter_map(|b| {
                (b["type"].as_str() == Some("text"))
                    .then(|| label(&b["text"]))
                    .flatten()
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    } else {
        String::new()
    };
    if raw.starts_with("<skill name=") {
        pi::unwrap_user_text(&raw)
    } else {
        raw
    }
}

fn pi_usage(msg: &Value, record: &str) -> Option<Usage> {
    let u = msg.get("usage");
    non_empty_usage(
        model_name(msg.get("model")),
        u.and_then(|v| u64_opt(v.get("input").or_else(|| v.get("input_tokens")))),
        u.and_then(|v| u64_opt(v.get("output").or_else(|| v.get("output_tokens")))),
        u.and_then(|v| u64_opt(v.get("cacheRead").or_else(|| v.get("cache_read_tokens")))),
        u.and_then(|v| u64_opt(v.get("cacheWrite").or_else(|| v.get("cache_write_tokens")))),
        rec_evidence("native", record.to_owned(), "message.usage"),
    )
}

pub(in crate::activity) fn read_pi(id: &str, path: &Path) -> Result<ActivitySnapshot, ApiError> {
    let (bytes, hash) = read_committed_jsonl(path, id)?;
    let entries: Vec<Value> = bytes
        .split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .filter_map(jsonl::parse)
        .filter(Value::is_object)
        .collect();

    let mut span = SpanActivity::new(false);
    for (ordinal, entry) in pi::active_messages(&entries).into_iter().enumerate() {
        let Some(msg) = entry.get("message").filter(|v| v.is_object()) else {
            continue;
        };
        let ts = parse_json_timestamp(entry.get("timestamp"))
            .or_else(|| parse_json_timestamp(msg.get("timestamp")));
        let msg_id = label(&entry["id"]).map(str::to_owned);
        let record_tag = msg_id
            .as_deref()
            .map(|eid| format!("entry:{eid}"))
            .unwrap_or_else(|| format!("branch:{}", ordinal + 1));

        match msg["role"].as_str() {
            Some("user") => {
                let text = pi_extract_user_text(msg.get("content"));
                if !text.is_empty() {
                    span.push_human_user(
                        ts,
                        msg_id,
                        text,
                        rec_evidence("native", record_tag, "message.content"),
                    );
                }
            }
            Some("assistant") => {
                let stop_reason = label(&msg["stopReason"]).map(str::to_owned);
                let error_msg = label(&msg["errorMessage"]).map(str::to_owned);
                let is_error_turn = matches!(stop_reason.as_deref(), Some("error" | "aborted"))
                    || error_msg.is_some();
                let mut pending_usage =
                    if is_error_turn && msg["content"].as_array().is_some_and(Vec::is_empty) {
                        None
                    } else {
                        pi_usage(msg, &record_tag)
                    };
                let mut emitted = Vec::new();
                let mut has_text = false;

                let content = &msg["content"];
                if let Some(text) = label(content) {
                    has_text = true;
                    let mut ev = ActivityEvent::base(
                        0,
                        "assistant_message",
                        ts,
                        rec_evidence("native", record_tag.clone(), "message.content"),
                    );
                    ev.message_id = msg_id.clone();
                    ev.text = Some(text.to_owned());
                    ev.usage = pending_usage.take();
                    emitted.push(span.push_event(ev, false));
                } else if let Some(parts) = content.as_array() {
                    for part in parts {
                        match part["type"].as_str() {
                            Some("thinking") => {
                                if let Some(t) =
                                    label(&part["thinking"]).or_else(|| label(&part["text"]))
                                {
                                    let mut ev = ActivityEvent::base(
                                        0,
                                        "thinking",
                                        ts,
                                        rec_evidence(
                                            "native",
                                            record_tag.clone(),
                                            "message.content",
                                        ),
                                    );
                                    ev.message_id = msg_id.clone();
                                    ev.text = Some(t.to_owned());
                                    ev.usage = pending_usage.take();
                                    emitted.push(span.push_event(ev, false));
                                }
                            }
                            Some("text") => {
                                if let Some(t) = label(&part["text"]) {
                                    has_text = true;
                                    let mut ev = ActivityEvent::base(
                                        0,
                                        "assistant_message",
                                        ts,
                                        rec_evidence(
                                            "native",
                                            record_tag.clone(),
                                            "message.content",
                                        ),
                                    );
                                    ev.message_id = msg_id.clone();
                                    ev.text = Some(t.to_owned());
                                    ev.usage = pending_usage.take();
                                    emitted.push(span.push_event(ev, false));
                                }
                            }
                            Some("toolCall" | "tool_use") => {
                                let name = label(&part["name"]).unwrap_or("tool").to_owned();
                                let call_id = label(&part["id"]).map(str::to_owned);
                                let mut ev = ActivityEvent::base(
                                    0,
                                    "tool_call",
                                    ts,
                                    rec_evidence("native", record_tag.clone(), "message.content"),
                                );
                                ev.message_id = msg_id.clone();
                                ev.name = Some(name);
                                ev.call_id = call_id;
                                ev.raw_input = decode_tool_input(
                                    part.get("arguments").or_else(|| part.get("input")),
                                );
                                ev.usage = pending_usage.take();
                                emitted.push(span.push_event(ev, false));
                            }
                            _ => {
                                if let Some(t) = label(part) {
                                    has_text = true;
                                    let mut ev = ActivityEvent::base(
                                        0,
                                        "assistant_message",
                                        ts,
                                        rec_evidence(
                                            "native",
                                            record_tag.clone(),
                                            "message.content",
                                        ),
                                    );
                                    ev.message_id = msg_id.clone();
                                    ev.text = Some(t.to_owned());
                                    ev.usage = pending_usage.take();
                                    emitted.push(span.push_event(ev, false));
                                }
                            }
                        }
                    }
                }

                if !has_text {
                    if let Some(ref err_txt) = error_msg {
                        let kind = if stop_reason.as_deref() == Some("aborted") {
                            "user_interrupt"
                        } else {
                            classify_error_kind(stop_reason.as_deref(), err_txt)
                        };
                        let mut ev = ActivityEvent::base(
                            0,
                            "assistant_message",
                            ts,
                            rec_evidence("native", record_tag.clone(), "message.errorMessage"),
                        );
                        ev.message_id = msg_id.clone();
                        ev.text = Some(err_txt.clone());
                        ev.error = Some(EventError {
                            kind,
                            message: err_txt.clone(),
                            code: None,
                            evidence: rec_evidence(
                                "native",
                                record_tag.clone(),
                                "message.errorMessage",
                            ),
                        });
                        emitted.push(span.push_event(ev, false));
                    }
                } else if let Some(ref err_txt) = error_msg {
                    let kind = if stop_reason.as_deref() == Some("aborted") {
                        "user_interrupt"
                    } else {
                        classify_error_kind(stop_reason.as_deref(), err_txt)
                    };
                    if let Some(&last_idx) = emitted.last() {
                        span.events[last_idx].error = Some(EventError {
                            kind,
                            message: err_txt.clone(),
                            code: None,
                            evidence: rec_evidence(
                                "native",
                                record_tag.clone(),
                                "message.errorMessage",
                            ),
                        });
                    }
                }

                if let Some(&last_idx) = emitted.last() {
                    span.events[last_idx].stop_reason = stop_reason.clone();
                }

                if let Some(ref sr) = stop_reason {
                    match sr.as_str() {
                        "stop" if error_msg.is_none() => {
                            span.set_native_terminal(Outcome {
                                status: "completed",
                                evidence: rec_evidence("native", record_tag, "message.stopReason"),
                                stop_reason: Some(sr.clone()),
                                error: None,
                            });
                        }
                        "aborted" => {
                            let detail = error_msg.unwrap_or_else(|| "Request aborted".to_owned());
                            if emitted.is_empty() {
                                span.push_lifecycle_terminal(
                                    ts,
                                    Outcome {
                                        status: "interrupted",
                                        evidence: rec_evidence(
                                            "native",
                                            record_tag.clone(),
                                            "message.stopReason",
                                        ),
                                        stop_reason: Some(sr.clone()),
                                        error: Some(NativeError {
                                            message: Some(detail.clone()),
                                            code: None,
                                        }),
                                    },
                                    Some(EventError {
                                        kind: "user_interrupt",
                                        message: detail,
                                        code: None,
                                        evidence: rec_evidence(
                                            "native",
                                            record_tag,
                                            "message.stopReason",
                                        ),
                                    }),
                                );
                            } else {
                                span.set_native_terminal(Outcome {
                                    status: "interrupted",
                                    evidence: rec_evidence(
                                        "native",
                                        record_tag,
                                        "message.stopReason",
                                    ),
                                    stop_reason: Some(sr.clone()),
                                    error: Some(NativeError {
                                        message: Some(detail),
                                        code: None,
                                    }),
                                });
                            }
                        }
                        "error" | "length" => {
                            let detail = error_msg.unwrap_or_else(|| format!("Stopped with {sr}"));
                            let kind = if sr == "length" {
                                "context_length"
                            } else {
                                classify_error_kind(None, &detail)
                            };
                            if emitted.is_empty() {
                                span.push_lifecycle_terminal(
                                    ts,
                                    Outcome {
                                        status: "failed",
                                        evidence: rec_evidence(
                                            "native",
                                            record_tag.clone(),
                                            "message.stopReason",
                                        ),
                                        stop_reason: Some(sr.clone()),
                                        error: Some(NativeError {
                                            message: Some(detail.clone()),
                                            code: None,
                                        }),
                                    },
                                    Some(EventError {
                                        kind,
                                        message: detail,
                                        code: None,
                                        evidence: rec_evidence(
                                            "native",
                                            record_tag,
                                            "message.stopReason",
                                        ),
                                    }),
                                );
                            } else {
                                span.set_native_terminal(Outcome {
                                    status: "failed",
                                    evidence: rec_evidence(
                                        "native",
                                        record_tag,
                                        "message.stopReason",
                                    ),
                                    stop_reason: Some(sr.clone()),
                                    error: Some(NativeError {
                                        message: Some(detail),
                                        code: None,
                                    }),
                                });
                            }
                        }
                        "toolUse" => {
                            span.set_native_terminal(Outcome {
                                status: "in_progress",
                                evidence: rec_evidence("native", record_tag, "message.stopReason"),
                                stop_reason: Some(sr.clone()),
                                error: None,
                            });
                        }
                        _ => {}
                    }
                }
            }
            Some("toolResult") => {
                let call_id = label(&msg["toolCallId"])
                    .or_else(|| label(&msg["call_id"]))
                    .map(str::to_owned);
                let result = msg["isError"].as_bool().map(|is_err| ToolResultOutcome {
                    status: if is_err { "error" } else { "ok" },
                    evidence: rec_evidence("native", record_tag.clone(), "message.isError"),
                });
                let mut ev = ActivityEvent::base(
                    0,
                    "tool_result",
                    ts,
                    rec_evidence("native", record_tag, "message.content"),
                );
                ev.message_id = msg_id;
                ev.call_id = call_id;
                ev.raw_output = msg.get("content").cloned();
                ev.result = result;
                span.push_event(ev, false);
            }
            _ => {}
        }
    }

    let (events, turns) = span.finish();
    Ok(finish_snapshot("pi", id, hash, events, turns))
}

// ---------------------------------------------------------------------------
// Antigravity
// ---------------------------------------------------------------------------

