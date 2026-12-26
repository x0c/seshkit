use super::*;
use crate::parsers::claude;

fn is_claude_interrupt(text: &str) -> bool {
    let t = text.trim();
    t == "[Request interrupted by user]" || t == "[Request interrupted by user for tool use]"
}

fn extract_tag(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    let inner = text[start..end].trim();
    (!inner.is_empty()).then(|| inner.to_owned())
}

fn normalize_claude_user_text(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("<local-command-stdout>")
        || trimmed.starts_with("<local-command-caveat>")
    {
        return None;
    }
    if trimmed.contains("<command-name>") {
        if let Some(cmd) = extract_tag(trimmed, "command-name") {
            if let Some(args) = extract_tag(trimmed, "command-args") {
                return Some(format!("{cmd} {args}"));
            }
            return Some(cmd);
        }
    }
    Some(trimmed.to_owned())
}

fn claude_usage(msg: &Value, line: usize) -> Option<Usage> {
    let u = msg.get("usage");
    non_empty_usage(
        model_name(msg.get("model")),
        u.and_then(|v| u64_opt(v.get("input_tokens"))),
        u.and_then(|v| u64_opt(v.get("output_tokens"))),
        u.and_then(|v| {
            u64_opt(
                v.get("cache_read_input_tokens")
                    .or_else(|| v.get("cache_read_tokens")),
            )
        }),
        u.and_then(|v| {
            u64_opt(
                v.get("cache_creation_input_tokens")
                    .or_else(|| v.get("cache_write_tokens")),
            )
        }),
        line_evidence("native", line, "message.usage"),
    )
}

pub(in crate::activity) fn read_claude(
    id: &str,
    path: &Path,
) -> Result<ActivitySnapshot, ApiError> {
    let (bytes, hash) = read_committed_jsonl(path, id)?;
    let mut span = SpanActivity::new(false);

    for (idx, raw_line) in bytes.split(|&b| b == b'\n').enumerate() {
        if raw_line.is_empty() {
            continue;
        }
        let line = idx + 1;
        let Some(entry) = jsonl::parse(raw_line) else {
            continue;
        };
        if !entry.is_object()
            || entry["isMeta"].as_bool() == Some(true)
            || entry["isSidechain"].as_bool() == Some(true)
        {
            continue;
        }
        let ts = parse_json_timestamp(entry.get("timestamp"));
        let message_id = label(&entry["message"]["id"]).map(str::to_owned);

        if let Some(err_text) = claude::system_error_text(&entry) {
            let code = entry["error"]["status"]
                .as_i64()
                .map(|n| n.to_string())
                .or_else(|| label(&entry["error"]["code"]).map(str::to_owned));
            let kind = classify_error_kind(code.as_deref(), &err_text);
            let ev_err = EventError {
                kind,
                message: err_text.clone(),
                code: code.clone(),
                evidence: line_evidence("native", line, "error"),
            };
            let mut ev = ActivityEvent::base(
                0,
                "assistant_message",
                ts,
                line_evidence("native", line, "error"),
            );
            ev.text = Some(err_text.clone());
            ev.error = Some(ev_err);
            span.push_event(ev, false);
            span.set_native_terminal(Outcome {
                status: if kind == "user_interrupt" {
                    "interrupted"
                } else {
                    "failed"
                },
                evidence: line_evidence("native", line, "error"),
                stop_reason: None,
                error: Some(NativeError {
                    message: Some(err_text),
                    code,
                }),
            });
            continue;
        }

        if let Some(text) = claude::queued_command_text(&entry) {
            span.push_human_user(
                ts,
                message_id,
                text.to_owned(),
                line_evidence("native", line, "attachment.prompt"),
            );
            continue;
        }

        match entry["type"].as_str() {
            Some("user") => {
                let origin_kind = entry["origin"]["kind"].as_str();
                if matches!(origin_kind, Some(k) if k != "human") {
                    continue;
                }
                let content = &entry["message"]["content"];
                if let Some(s) = content.as_str() {
                    if is_claude_interrupt(s) {
                        let msg = s.trim().to_owned();
                        let ev_err = EventError {
                            kind: "user_interrupt",
                            message: msg.clone(),
                            code: None,
                            evidence: line_evidence("native", line, "message.content"),
                        };
                        span.push_lifecycle_terminal(
                            ts,
                            Outcome {
                                status: "interrupted",
                                evidence: line_evidence("native", line, "message.content"),
                                stop_reason: Some("user_interrupt".to_owned()),
                                error: Some(NativeError {
                                    message: Some(msg),
                                    code: None,
                                }),
                            },
                            Some(ev_err),
                        );
                    } else if let Some(text) = normalize_claude_user_text(s) {
                        span.push_human_user(
                            ts,
                            message_id,
                            text,
                            line_evidence("native", line, "message.content"),
                        );
                    }
                } else if let Some(arr) = content.as_array() {
                    let mut text_parts = Vec::new();
                    for block in arr {
                        match block["type"].as_str() {
                            Some("text") => {
                                if let Some(t) = block["text"].as_str() {
                                    if is_claude_interrupt(t) {
                                        let msg = t.trim().to_owned();
                                        let ev_err = EventError {
                                            kind: "user_interrupt",
                                            message: msg.clone(),
                                            code: None,
                                            evidence: line_evidence(
                                                "native",
                                                line,
                                                "message.content",
                                            ),
                                        };
                                        span.push_lifecycle_terminal(
                                            ts,
                                            Outcome {
                                                status: "interrupted",
                                                evidence: line_evidence(
                                                    "native",
                                                    line,
                                                    "message.content",
                                                ),
                                                stop_reason: Some("user_interrupt".to_owned()),
                                                error: Some(NativeError {
                                                    message: Some(msg),
                                                    code: None,
                                                }),
                                            },
                                            Some(ev_err),
                                        );
                                    } else if !t.trim().is_empty() {
                                        text_parts.push(t.trim());
                                    }
                                }
                            }
                            Some("tool_result") => {
                                let call_id = label(&block["tool_use_id"]).map(str::to_owned);
                                let result =
                                    block["is_error"].as_bool().map(|is_err| ToolResultOutcome {
                                        status: if is_err { "error" } else { "ok" },
                                        evidence: line_evidence("native", line, "is_error"),
                                    });
                                let mut ev = ActivityEvent::base(
                                    0,
                                    "tool_result",
                                    ts,
                                    line_evidence("native", line, "message.content"),
                                );
                                ev.message_id = message_id.clone();
                                ev.call_id = call_id;
                                ev.raw_output = block.get("content").cloned();
                                ev.result = result;
                                span.push_event(ev, false);
                            }
                            _ => {}
                        }
                    }
                    if !text_parts.is_empty() {
                        let joined = text_parts.join("\n");
                        if let Some(text) = normalize_claude_user_text(&joined) {
                            span.push_human_user(
                                ts,
                                message_id,
                                text,
                                line_evidence("native", line, "message.content"),
                            );
                        }
                    }
                }
            }
            Some("assistant") => {
                let msg = &entry["message"];
                if !msg.is_object() {
                    continue;
                }
                let is_api_err = entry["isApiErrorMessage"].as_bool() == Some(true);
                let stop_reason = label(&msg["stop_reason"]).map(str::to_owned);
                let mut pending_usage = if is_api_err {
                    None
                } else {
                    claude_usage(msg, line)
                };
                let mut emitted_indices = Vec::new();
                let mut text_blocks = Vec::new();

                let content = &msg["content"];
                if let Some(s) = label(content) {
                    text_blocks.push(s.to_owned());
                    let mut ev = ActivityEvent::base(
                        0,
                        "assistant_message",
                        ts,
                        line_evidence("native", line, "message.content"),
                    );
                    ev.message_id = message_id.clone();
                    ev.text = Some(s.to_owned());
                    ev.usage = pending_usage.take();
                    emitted_indices.push(span.push_event(ev, false));
                } else if let Some(arr) = content.as_array() {
                    for block in arr {
                        match block["type"].as_str() {
                            Some("thinking") => {
                                if let Some(t) =
                                    label(&block["thinking"]).or_else(|| label(&block["text"]))
                                {
                                    let mut ev = ActivityEvent::base(
                                        0,
                                        "thinking",
                                        ts,
                                        line_evidence("native", line, "message.content"),
                                    );
                                    ev.message_id = message_id.clone();
                                    ev.text = Some(t.to_owned());
                                    ev.usage = pending_usage.take();
                                    emitted_indices.push(span.push_event(ev, false));
                                }
                            }
                            Some("text") => {
                                if let Some(t) = label(&block["text"]) {
                                    text_blocks.push(t.to_owned());
                                    let mut ev = ActivityEvent::base(
                                        0,
                                        "assistant_message",
                                        ts,
                                        line_evidence("native", line, "message.content"),
                                    );
                                    ev.message_id = message_id.clone();
                                    ev.text = Some(t.to_owned());
                                    ev.usage = pending_usage.take();
                                    emitted_indices.push(span.push_event(ev, false));
                                }
                            }
                            Some("tool_use") => {
                                let name = label(&block["name"]).unwrap_or("tool").to_owned();
                                let call_id = label(&block["id"]).map(str::to_owned);
                                let is_question = name == "AskUserQuestion";
                                let mut ev = ActivityEvent::base(
                                    0,
                                    "tool_call",
                                    ts,
                                    line_evidence("native", line, "message.content"),
                                );
                                ev.message_id = message_id.clone();
                                ev.name = Some(name);
                                ev.call_id = call_id;
                                ev.raw_input = decode_tool_input(block.get("input"));
                                ev.usage = pending_usage.take();
                                emitted_indices.push(span.push_event(ev, is_question));
                            }
                            _ => {}
                        }
                    }
                }

                if let Some(&last_idx) = emitted_indices.last() {
                    span.events[last_idx].stop_reason = stop_reason.clone();
                }

                if is_api_err {
                    let code = entry["apiErrorStatus"]
                        .as_i64()
                        .map(|n| n.to_string())
                        .or_else(|| label(&entry["error"]).map(str::to_owned));
                    let err_msg = if !text_blocks.is_empty() {
                        text_blocks.join("\n")
                    } else {
                        label(&entry["error"]).unwrap_or("API error").to_owned()
                    };
                    let kind = classify_error_kind(code.as_deref(), &err_msg);
                    let ev_err = EventError {
                        kind,
                        message: err_msg.clone(),
                        code: code.clone(),
                        evidence: line_evidence("native", line, "isApiErrorMessage"),
                    };
                    if let Some(&last_idx) = emitted_indices.last() {
                        span.events[last_idx].error = Some(ev_err);
                    } else {
                        let mut ev = ActivityEvent::base(
                            0,
                            "assistant_message",
                            ts,
                            line_evidence("native", line, "isApiErrorMessage"),
                        );
                        ev.message_id = message_id;
                        ev.text = Some(err_msg.clone());
                        ev.stop_reason = stop_reason.clone();
                        ev.error = Some(ev_err);
                        span.push_event(ev, false);
                    }
                    span.set_native_terminal(Outcome {
                        status: "failed",
                        evidence: line_evidence("native", line, "isApiErrorMessage"),
                        stop_reason,
                        error: Some(NativeError {
                            message: Some(err_msg),
                            code,
                        }),
                    });
                } else if text_blocks
                    .last()
                    .is_some_and(|t| t.starts_with("You've hit your session limit"))
                {
                    let err_msg = text_blocks.last().cloned().unwrap_or_default();
                    if let Some(&last_idx) = emitted_indices.last() {
                        span.events[last_idx].error = Some(EventError {
                            kind: "quota_exhausted",
                            message: err_msg.clone(),
                            code: None,
                            evidence: line_evidence("native", line, "message.content"),
                        });
                    }
                    span.set_native_terminal(Outcome {
                        status: "failed",
                        evidence: line_evidence("native", line, "message.content"),
                        stop_reason,
                        error: Some(NativeError {
                            message: Some(err_msg),
                            code: None,
                        }),
                    });
                } else if let Some(ref sr) = stop_reason {
                    match sr.as_str() {
                        "end_turn" | "stop_sequence" => {
                            span.set_native_terminal(Outcome {
                                status: "completed",
                                evidence: line_evidence("native", line, "message.stop_reason"),
                                stop_reason: Some(sr.clone()),
                                error: None,
                            });
                        }
                        "max_tokens" => {
                            let msg_txt = "Reached max_tokens limit".to_owned();
                            if let Some(&last_idx) = emitted_indices.last() {
                                span.events[last_idx].error = Some(EventError {
                                    kind: "context_length",
                                    message: msg_txt.clone(),
                                    code: Some("max_tokens".to_owned()),
                                    evidence: line_evidence("native", line, "message.stop_reason"),
                                });
                            }
                            span.set_native_terminal(Outcome {
                                status: "failed",
                                evidence: line_evidence("native", line, "message.stop_reason"),
                                stop_reason: Some(sr.clone()),
                                error: Some(NativeError {
                                    message: Some(msg_txt),
                                    code: Some("max_tokens".to_owned()),
                                }),
                            });
                        }
                        "refusal" => {
                            span.set_native_terminal(Outcome {
                                status: "rejected",
                                evidence: line_evidence("native", line, "message.stop_reason"),
                                stop_reason: Some(sr.clone()),
                                error: None,
                            });
                        }
                        "tool_use" => {
                            span.set_native_terminal(Outcome {
                                status: "in_progress",
                                evidence: line_evidence("native", line, "message.stop_reason"),
                                stop_reason: Some(sr.clone()),
                                error: None,
                            });
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    let (events, turns) = span.finish();
    Ok(finish_snapshot("claude", id, hash, events, turns))
}

// ---------------------------------------------------------------------------
// Pi
// ---------------------------------------------------------------------------
