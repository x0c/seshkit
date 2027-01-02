use super::*;
use crate::parsers::pi;

fn pi_active_branch<'a>(entries: &'a [Value]) -> Vec<&'a Value> {
    let mut by_id: HashMap<&'a str, &'a Value> = HashMap::new();
    let mut leaf: Option<&'a Value> = None;
    for entry in entries {
        if let Some(eid) = entry
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            by_id.insert(eid, entry);
            leaf = Some(entry);
        }
    }
    let Some(mut cur) = leaf else {
        return entries.iter().collect();
    };
    let mut chain = Vec::new();
    let mut visited = HashSet::new();
    loop {
        if let Some(eid) = cur.get("id").and_then(Value::as_str) {
            if !visited.insert(eid) {
                break;
            }
        }
        chain.push(cur);
        match cur
            .get("parentId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .and_then(|pid| by_id.get(pid).copied())
        {
            Some(parent) => cur = parent,
            None => break,
        }
    }
    chain.reverse();
    chain
}

fn pi_extract_user_text_and_media(content: Option<&Value>) -> (String, MediaInfo) {
    let mut media = MediaInfo::default();
    let Some(val) = content else {
        return (String::new(), media);
    };
    let raw = if let Some(s) = val.as_str() {
        s.trim().to_owned()
    } else if let Some(arr) = val.as_array() {
        let mut parts = Vec::new();
        for b in arr {
            match b["type"].as_str() {
                Some("text") => {
                    if let Some(t) = label(&b["text"]) {
                        parts.push(t);
                    }
                }
                Some("image") => {
                    let mime = label(&b["mimeType"])
                        .or_else(|| label(&b["media_type"]))
                        .unwrap_or("image");
                    media.add_type(mime);
                }
                _ => {}
            }
        }
        parts.join("\n\n")
    } else {
        String::new()
    };
    let text = if raw.starts_with("<skill name=") {
        pi::unwrap_user_text(&raw)
    } else {
        raw
    };
    (text, media)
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
    let mut current_model: Option<String> = None;
    let mut current_effort: Option<String> = None;

    for (ordinal, entry) in pi_active_branch(&entries).into_iter().enumerate() {
        let entry_type = entry["type"].as_str().unwrap_or("");
        let msg_id = label(&entry["id"]).map(str::to_owned);
        let record_tag = msg_id
            .as_deref()
            .map(|eid| format!("entry:{eid}"))
            .unwrap_or_else(|| format!("branch:{}", ordinal + 1));
        let ts = parse_json_timestamp(entry.get("timestamp"));

        match entry_type {
            "model_change" => {
                if let Some(m) = model_name(entry.get("modelId").or_else(|| entry.get("model"))) {
                    current_model = Some(m);
                }
                continue;
            }
            "thinking_level_change" => {
                if let Some(eff) = label(&entry["thinkingLevel"]) {
                    current_effort = Some(eff.to_owned());
                }
                continue;
            }
            "compaction" | "branch_summary" => {
                let mut ev = ActivityEvent::base(
                    0,
                    "compaction",
                    ts,
                    rec_evidence("native", record_tag, "summary"),
                );
                ev.message_id = msg_id;
                ev.model = current_model.clone();
                ev.reasoning_effort = current_effort.clone();
                ev.text = label(&entry["summary"]).map(str::to_owned);
                let mut meta = serde_json::Map::new();
                meta.insert("entry_type".into(), entry_type.into());
                for key in ["tokensBefore", "firstKeptEntryId", "fromHook", "fromId"] {
                    if let Some(v) = entry.get(key) {
                        meta.insert(key.into(), v.clone());
                    }
                }
                ev.raw_input = Some(Value::Object(meta));
                span.push_event(ev, false);
                continue;
            }
            _ => {}
        }

        let Some(msg) = entry.get("message").filter(|v| v.is_object()) else {
            continue;
        };
        let ts = ts.or_else(|| parse_json_timestamp(msg.get("timestamp")));

        match msg["role"].as_str() {
            Some("user") => {
                let (text, media) = pi_extract_user_text_and_media(msg.get("content"));
                if !text.is_empty() || media.count > 0 {
                    let origin = classify_user_origin(&text, entry["origin"].as_str());
                    span.push_user_with_origin(
                        ts,
                        msg_id,
                        text,
                        origin,
                        rec_evidence("native", record_tag, "message.content"),
                        media,
                    );
                }
            }
            Some("assistant") => {
                let ev_model = model_name(msg.get("model")).or_else(|| current_model.clone());
                if let Some(ref m) = ev_model {
                    current_model = Some(m.clone());
                }
                let ev_effort = label(&msg["thinkingLevel"])
                    .or_else(|| label(&msg["reasoningEffort"]))
                    .map(str::to_owned)
                    .or_else(|| current_effort.clone());
                if let Some(ref eff) = ev_effort {
                    current_effort = Some(eff.clone());
                }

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
                    ev.model = ev_model.clone();
                    ev.reasoning_effort = ev_effort.clone();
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
                                    ev.model = ev_model.clone();
                                    ev.reasoning_effort = ev_effort.clone();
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
                                    ev.model = ev_model.clone();
                                    ev.reasoning_effort = ev_effort.clone();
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
                                ev.model = ev_model.clone();
                                ev.reasoning_effort = ev_effort.clone();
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
                                    ev.model = ev_model.clone();
                                    ev.reasoning_effort = ev_effort.clone();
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
                        ev.model = ev_model.clone();
                        ev.reasoning_effort = ev_effort.clone();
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
                ev.model = current_model.clone();
                ev.reasoning_effort = current_effort.clone();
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
