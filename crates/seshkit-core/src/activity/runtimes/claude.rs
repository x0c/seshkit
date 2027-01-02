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

fn tool_output_text(val: Option<&Value>) -> String {
    let Some(val) = val else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.to_owned();
    }
    if let Some(arr) = val.as_array() {
        return arr
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
    }
    String::new()
}

fn claude_usage(msg: &Value, line: usize) -> Option<Usage> {
    let u = msg.get("usage");
    non_empty_usage_with_speed(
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
        u.and_then(|v| label(&v["speed"]).map(str::to_owned)),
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
        if !entry.is_object() || entry["isSidechain"].as_bool() == Some(true) {
            continue;
        }
        let ts = parse_json_timestamp(entry.get("timestamp"));
        let message_id = label(&entry["message"]["id"]).map(str::to_owned);

        // First-class compaction boundary events (`system` subtype compact_boundary / microcompact_boundary).
        if entry["type"].as_str() == Some("system") {
            let subtype = entry["subtype"].as_str().unwrap_or("");
            if subtype == "compact_boundary" || subtype == "microcompact_boundary" {
                let mut ev = ActivityEvent::base(
                    0,
                    "compaction",
                    ts,
                    line_evidence("native", line, "subtype"),
                );
                ev.text = label(&entry["content"])
                    .or_else(|| label(&entry["compactMetadata"]["summary"]))
                    .map(str::to_owned);
                let mut meta = serde_json::Map::new();
                meta.insert("subtype".into(), subtype.into());
                if let Some(cm) = entry.get("compactMetadata") {
                    meta.insert("compactMetadata".into(), cm.clone());
                }
                if let Some(mm) = entry.get("microcompactMetadata") {
                    meta.insert("microcompactMetadata".into(), mm.clone());
                }
                ev.raw_input = Some(Value::Object(meta));
                span.push_event(ev, false);
                continue;
            }
        }

        if entry["isMeta"].as_bool() == Some(true) {
            continue;
        }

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
            let origin = classify_user_origin(text, entry["origin"]["kind"].as_str());
            let mut media = MediaInfo::default();
            media.merge_text_paths(text);
            span.push_user_with_origin(
                ts,
                message_id,
                text.to_owned(),
                origin,
                line_evidence("native", line, "attachment.prompt"),
                media,
            );
            continue;
        }

        match entry["type"].as_str() {
            Some("user") => {
                let origin_kind = entry["origin"]["kind"].as_str();
                let content = &entry["message"]["content"];
                if let Some(s) = content.as_str() {
                    if is_claude_interrupt(s) {
                        if matches!(origin_kind, Some(k) if k != "human") {
                            continue;
                        }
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
                        let origin = classify_user_origin(&text, origin_kind);
                        let mut media = MediaInfo::default();
                        media.merge_text_paths(&text);
                        span.push_user_with_origin(
                            ts,
                            message_id,
                            text,
                            origin,
                            line_evidence("native", line, "message.content"),
                            media,
                        );
                    } else if matches!(origin_kind, Some(k) if k != "human") {
                        let origin = classify_user_origin(s, origin_kind);
                        span.push_user_with_origin(
                            ts,
                            message_id,
                            s.trim().to_owned(),
                            origin,
                            line_evidence("native", line, "message.content"),
                            MediaInfo::default(),
                        );
                    }
                } else if let Some(arr) = content.as_array() {
                    let mut text_parts = Vec::new();
                    let mut media = MediaInfo::default();
                    for block in arr {
                        match block["type"].as_str() {
                            Some("text") => {
                                if let Some(t) = block["text"].as_str() {
                                    if is_claude_interrupt(t) {
                                        if matches!(origin_kind, Some(k) if k != "human") {
                                            continue;
                                        }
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
                            Some("image") => {
                                let mime = label(&block["source"]["media_type"]).unwrap_or("image");
                                media.add_type(mime);
                            }
                            Some("document") => {
                                let mime =
                                    label(&block["source"]["media_type"]).unwrap_or("document");
                                media.add_type(mime);
                            }
                            Some("tool_result") => {
                                let call_id = label(&block["tool_use_id"]).map(str::to_owned);
                                let is_err = block["is_error"].as_bool();
                                let result = is_err.map(|e| ToolResultOutcome {
                                    status: if e { "error" } else { "ok" },
                                    evidence: line_evidence("native", line, "is_error"),
                                });
                                let out_val = block.get("content").cloned();
                                let out_text = tool_output_text(out_val.as_ref());
                                let mut ev = ActivityEvent::base(
                                    0,
                                    "tool_result",
                                    ts,
                                    line_evidence("native", line, "message.content"),
                                );
                                ev.message_id = message_id.clone();
                                ev.call_id = call_id.clone();
                                ev.raw_output = out_val;
                                ev.result = result;
                                if is_err == Some(true) && is_permission_denial_text(&out_text) {
                                    ev.interaction = Some(Interaction {
                                        purpose: "permission",
                                        resolution: "denied",
                                        request_id: call_id,
                                        evidence: line_evidence("native", line, "message.content"),
                                    });
                                }
                                span.push_event(ev, false);
                            }
                            _ => {}
                        }
                    }
                    if !text_parts.is_empty() || media.count > 0 {
                        let joined = text_parts.join("\n");
                        let text = normalize_claude_user_text(&joined).unwrap_or_default();
                        if !text.is_empty() || media.count > 0 {
                            let origin = classify_user_origin(&text, origin_kind);
                            span.push_user_with_origin(
                                ts,
                                message_id,
                                text,
                                origin,
                                line_evidence("native", line, "message.content"),
                                media,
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
                let ev_model = model_name(msg.get("model"));
                let ev_effort = label(&msg["effort"])
                    .or_else(|| label(&entry["effort"]))
                    .or_else(|| label(&entry["reasoning_effort"]))
                    .map(str::to_owned);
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
                    ev.model = ev_model.clone();
                    ev.reasoning_effort = ev_effort.clone();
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
                                    ev.model = ev_model.clone();
                                    ev.reasoning_effort = ev_effort.clone();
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
                                    ev.model = ev_model.clone();
                                    ev.reasoning_effort = ev_effort.clone();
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
                                ev.model = ev_model.clone();
                                ev.reasoning_effort = ev_effort.clone();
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
                        ev.model = ev_model;
                        ev.reasoning_effort = ev_effort;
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
