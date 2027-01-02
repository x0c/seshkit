use super::*;
use crate::parsers::opencode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OcFamily {
    V1,
    V2,
}

fn oc_has_row(conn: &Connection, sql: &str, id: &str) -> Result<bool, ApiError> {
    conn.query_row(sql, [id], |row| row.get(0))
        .map_err(unreadable)
}

fn oc_family(conn: &Connection, id: &str) -> Result<OcFamily, ApiError> {
    let v1 = opencode::table_exists(conn, "message") && opencode::table_exists(conn, "part");
    if v1
        && opencode::table_exists(conn, "session")
        && oc_has_row(conn, "SELECT EXISTS(SELECT 1 FROM session WHERE id=?1)", id)?
    {
        return Ok(OcFamily::V1);
    }
    if opencode::table_exists(conn, "session_message")
        && (oc_has_row(
            conn,
            "SELECT EXISTS(SELECT 1 FROM session_message WHERE session_id=?1)",
            id,
        )? || (opencode::table_exists(conn, "session_v2")
            && oc_has_row(
                conn,
                "SELECT EXISTS(SELECT 1 FROM session_v2 WHERE id=?1)",
                id,
            )?))
    {
        return Ok(OcFamily::V2);
    }
    if v1
        && oc_has_row(
            conn,
            "SELECT EXISTS(SELECT 1 FROM message WHERE session_id=?1)",
            id,
        )?
    {
        return Ok(OcFamily::V1);
    }
    Err(ApiError::not_found(format!(
        "OpenCode history not found for {id}"
    )))
}

fn oc_model(data: &Value) -> Option<String> {
    model_name(
        data.get("modelID")
            .or_else(|| data["model"].get("modelID"))
            .or_else(|| data["model"].get("id"))
            .or_else(|| data.get("model")),
    )
}

fn oc_effort(data: &Value) -> Option<String> {
    label(&data["effort"])
        .or_else(|| label(&data["reasoningEffort"]))
        .or_else(|| label(&data["variant"]))
        .map(str::to_owned)
}

fn oc_usage(data: &Value, record: &str) -> Option<Usage> {
    let tokens = data.get("tokens");
    non_empty_usage(
        oc_model(data),
        tokens.and_then(|t| u64_opt(t.get("input"))),
        tokens.and_then(|t| u64_opt(t.get("output"))),
        tokens.and_then(|t| u64_opt(t["cache"].get("read").or_else(|| t.get("cacheRead")))),
        tokens.and_then(|t| u64_opt(t["cache"].get("write").or_else(|| t.get("cacheWrite")))),
        rec_evidence("native", record.to_owned(), "tokens"),
    )
}

fn oc_permission_resolution(val: &Value) -> &'static str {
    let raw = label(&val["response"])
        .or_else(|| label(&val["decision"]))
        .or_else(|| label(&val["status"]))
        .or_else(|| val.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match raw.as_str() {
        "allow" | "once" | "always" | "approved" | "accept" | "accepted" => "approved",
        "reject" | "rejected" | "deny" | "denied" => "denied",
        "dismissed" | "cancel" | "canceled" | "cancelled" => "dismissed",
        _ => "pending",
    }
}

fn oc_media_from_parts(parts: &[Value]) -> MediaInfo {
    let mut media = MediaInfo::default();
    for part in parts {
        match part["type"].as_str() {
            Some("file" | "image") => {
                let mime = label(&part["mime"])
                    .or_else(|| label(&part["mediaType"]))
                    .or_else(|| {
                        part["type"]
                            .as_str()
                            .filter(|t| *t == "image" || *t == "file")
                    })
                    .unwrap_or("file");
                media.add_type(mime);
            }
            _ => {}
        }
    }
    media
}

fn oc_output_text(val: Option<&Value>) -> String {
    let Some(val) = val else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.to_owned();
    }
    if let Some(arr) = val.as_array() {
        return arr
            .iter()
            .filter_map(|v| v["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
    }
    if let Some(s) = val["message"].as_str() {
        return s.to_owned();
    }
    String::new()
}

#[allow(clippy::too_many_arguments)]
fn oc_emit_part(
    span: &mut SpanActivity,
    part: &Value,
    role: &str,
    msg_id: &str,
    part_id: &str,
    family: OcFamily,
    ts: Option<f64>,
    ev_model: Option<&str>,
    ev_effort: Option<&str>,
    pending_usage: &mut Option<Usage>,
    emitted: &mut Vec<usize>,
) -> bool {
    if part["synthetic"].as_bool() == Some(true) || part["synthetic"].as_i64() == Some(1) {
        return false;
    }
    let rec = if !part_id.is_empty() {
        format!("part:{part_id}")
    } else {
        format!("message:{msg_id}")
    };
    match part["type"].as_str() {
        Some("text") => {
            if let Some(text) = label(&part["text"]) {
                if role == "user" {
                    let origin = classify_user_origin(text, None);
                    let mut media = MediaInfo::default();
                    media.merge_text_paths(text);
                    span.push_user_with_origin(
                        ts,
                        Some(msg_id.to_owned()),
                        text.to_owned(),
                        origin,
                        rec_evidence("native", rec, "text"),
                        media,
                    );
                } else if role == "assistant" {
                    let mut ev = ActivityEvent::base(
                        0,
                        "assistant_message",
                        ts,
                        rec_evidence("native", rec, "text"),
                    );
                    ev.message_id = Some(msg_id.to_owned());
                    ev.model = ev_model.map(str::to_owned);
                    ev.reasoning_effort = ev_effort.map(str::to_owned);
                    ev.text = Some(text.to_owned());
                    ev.usage = pending_usage.take();
                    emitted.push(span.push_event(ev, false));
                    return true;
                }
            }
        }
        Some("reasoning" | "thinking") => {
            if let Some(text) = label(&part["text"]).or_else(|| label(&part["state"]["summary"])) {
                let mut ev =
                    ActivityEvent::base(0, "thinking", ts, rec_evidence("native", rec, "text"));
                ev.message_id = Some(msg_id.to_owned());
                ev.model = ev_model.map(str::to_owned);
                ev.reasoning_effort = ev_effort.map(str::to_owned);
                ev.text = Some(text.to_owned());
                ev.usage = pending_usage.take();
                emitted.push(span.push_event(ev, false));
            }
        }
        Some("compaction") => {
            let text = label(&part["text"])
                .or_else(|| label(&part["state"]["summary"]))
                .or_else(|| label(&part["summary"]))
                .map(str::to_owned);
            let mut meta = serde_json::Map::new();
            for key in ["auto", "overflow", "tokens", "preTokens", "postTokens"] {
                if let Some(v) = part.get(key) {
                    meta.insert(key.into(), v.clone());
                }
            }
            if text.is_some() || !meta.is_empty() {
                let mut ev = ActivityEvent::base(
                    0,
                    "compaction",
                    ts,
                    rec_evidence("native", rec.clone(), "compaction"),
                );
                ev.message_id = Some(msg_id.to_owned());
                ev.model = ev_model.map(str::to_owned);
                ev.reasoning_effort = ev_effort.map(str::to_owned);
                ev.text = text;
                ev.usage = pending_usage.take();
                if !meta.is_empty() {
                    ev.raw_input = Some(Value::Object(meta));
                }
                emitted.push(span.push_event(ev, false));
            }
        }
        Some("permission") => {
            let mut ev = ActivityEvent::base(
                0,
                "tool_result",
                ts,
                rec_evidence("native", rec.clone(), "permission"),
            );
            ev.message_id = Some(msg_id.to_owned());
            ev.model = ev_model.map(str::to_owned);
            ev.reasoning_effort = ev_effort.map(str::to_owned);
            ev.interaction = Some(Interaction {
                purpose: "permission",
                resolution: oc_permission_resolution(part),
                request_id: label(&part["id"])
                    .or_else(|| label(&part["callID"]))
                    .map(str::to_owned),
                evidence: rec_evidence("native", rec, "permission"),
            });
            emitted.push(span.push_event(ev, false));
        }
        Some("tool") => {
            let state = &part["state"];
            let (id_key, tool_key, ok_key) = if family == OcFamily::V2 {
                ("id", "name", "content")
            } else {
                ("callID", "tool", "output")
            };
            let call_id = label(&part[id_key])
                .or({
                    if !part_id.is_empty() {
                        Some(part_id)
                    } else if !msg_id.is_empty() {
                        Some(msg_id)
                    } else {
                        None
                    }
                })
                .map(str::to_owned);
            let name = label(&part[tool_key]).unwrap_or("tool").to_owned();
            let is_question = name == "question";
            let mut call_ev = ActivityEvent::base(
                0,
                "tool_call",
                ts,
                rec_evidence("native", rec.clone(), "state.input"),
            );
            call_ev.message_id = Some(msg_id.to_owned());
            call_ev.model = ev_model.map(str::to_owned);
            call_ev.reasoning_effort = ev_effort.map(str::to_owned);
            call_ev.name = Some(name.clone());
            call_ev.call_id = call_id.clone();
            call_ev.raw_input = decode_tool_input(state.get("input"));
            call_ev.usage = pending_usage.take();
            emitted.push(span.push_event(call_ev, is_question));

            if let Some(status @ ("completed" | "error")) = state["status"].as_str() {
                let failed = status == "error";
                let out_val = state.get(if failed { "error" } else { ok_key }).cloned();
                let mut res_ev = ActivityEvent::base(
                    0,
                    "tool_result",
                    ts,
                    rec_evidence("native", rec.clone(), "state.status"),
                );
                res_ev.message_id = Some(msg_id.to_owned());
                res_ev.model = ev_model.map(str::to_owned);
                res_ev.reasoning_effort = ev_effort.map(str::to_owned);
                res_ev.name = Some(name);
                res_ev.call_id = call_id.clone();
                res_ev.raw_output = out_val.clone();
                res_ev.result = Some(ToolResultOutcome {
                    status: if failed { "error" } else { "ok" },
                    evidence: rec_evidence("native", rec.clone(), "state.status"),
                });
                if let Some(perm) = state.get("permission").filter(|v| !v.is_null()) {
                    res_ev.interaction = Some(Interaction {
                        purpose: "permission",
                        resolution: oc_permission_resolution(perm),
                        request_id: call_id,
                        evidence: rec_evidence("native", rec, "state.permission"),
                    });
                } else if failed {
                    let out_txt = oc_output_text(out_val.as_ref());
                    if is_permission_denial_text(&out_txt) {
                        res_ev.interaction = Some(Interaction {
                            purpose: "permission",
                            resolution: "denied",
                            request_id: call_id,
                            evidence: rec_evidence("native", rec, "state.error"),
                        });
                    }
                }
                emitted.push(span.push_event(res_ev, false));
            }
        }
        _ => {}
    }
    false
}

fn oc_apply_assistant_tail(
    span: &mut SpanActivity,
    data: &Value,
    msg_id: &str,
    ts: Option<f64>,
    has_text: bool,
    emitted: &mut Vec<usize>,
) {
    let rec = format!("message:{msg_id}");
    let finish = label(&data["finish"])
        .or_else(|| label(&data["finishReason"]))
        .map(str::to_owned);
    let err_txt = opencode::error_text_from_value(data);
    let err_code = label(&data["error"]["name"])
        .or_else(|| label(&data["error"]["code"]))
        .or_else(|| {
            data["error"]["data"]["statusCode"]
                .as_i64()
                .map(|_| "")
                .filter(|s| !s.is_empty())
        })
        .map(str::to_owned)
        .or_else(|| {
            data["error"]["data"]["statusCode"]
                .as_i64()
                .map(|n| n.to_string())
        });

    if let Some(ref et) = err_txt {
        let kind = classify_error_kind(err_code.as_deref(), et);
        let ev_err = EventError {
            kind,
            message: et.clone(),
            code: err_code.clone(),
            evidence: rec_evidence("native", rec.clone(), "error"),
        };
        if !has_text {
            let mut ev = ActivityEvent::base(
                0,
                "assistant_message",
                ts,
                rec_evidence("native", rec.clone(), "error"),
            );
            ev.message_id = Some(msg_id.to_owned());
            ev.model = oc_model(data);
            ev.reasoning_effort = oc_effort(data);
            ev.text = Some(et.clone());
            ev.error = Some(ev_err);
            emitted.push(span.push_event(ev, false));
        } else if let Some(&last_idx) = emitted.last() {
            span.events[last_idx].error = Some(ev_err);
        }
    }

    if let Some(&last_idx) = emitted.last() {
        span.events[last_idx].stop_reason = finish.clone();
    }

    if let Some(et) = err_txt {
        let kind = classify_error_kind(err_code.as_deref(), &et);
        span.set_native_terminal(Outcome {
            status: if kind == "user_interrupt" {
                "interrupted"
            } else {
                "failed"
            },
            evidence: rec_evidence("native", rec, "error"),
            stop_reason: finish,
            error: Some(NativeError {
                message: Some(et),
                code: err_code,
            }),
        });
        return;
    }

    if let Some(ref fin) = finish {
        match fin.as_str() {
            "stop" | "end_turn" | "end-turn" => {
                span.set_native_terminal(Outcome {
                    status: "completed",
                    evidence: rec_evidence("native", rec, "finish"),
                    stop_reason: Some(fin.clone()),
                    error: None,
                });
            }
            "aborted" | "cancelled" | "canceled" => {
                span.set_native_terminal(Outcome {
                    status: "interrupted",
                    evidence: rec_evidence("native", rec, "finish"),
                    stop_reason: Some(fin.clone()),
                    error: Some(NativeError {
                        message: Some(format!("Finished with {fin}")),
                        code: None,
                    }),
                });
            }
            "error" | "length" | "max_tokens" => {
                span.set_native_terminal(Outcome {
                    status: "failed",
                    evidence: rec_evidence("native", rec, "finish"),
                    stop_reason: Some(fin.clone()),
                    error: Some(NativeError {
                        message: Some(format!("Finished with {fin}")),
                        code: None,
                    }),
                });
            }
            "tool-calls" | "tool_calls" => {
                span.set_native_terminal(Outcome {
                    status: "in_progress",
                    evidence: rec_evidence("native", rec, "finish"),
                    stop_reason: Some(fin.clone()),
                    error: None,
                });
            }
            _ => {}
        }
    }
}

pub(in crate::activity) fn read_opencode(
    id: &str,
    path: &Path,
) -> Result<ActivitySnapshot, ApiError> {
    let mut conn = opencode::connect_ro(path).map_err(unreadable)?;
    let tx = conn.transaction().map_err(unreadable)?;
    let fam = oc_family(&tx, id)?;

    let mut hash = DefaultHasher::new();
    path.hash(&mut hash);
    id.hash(&mut hash);

    let mut span = SpanActivity::new(true);
    match fam {
        OcFamily::V2 => {
            1u8.hash(&mut hash);
            let session_parts = opencode::load_session_parts(&tx, id).unwrap_or_default();
            let mut query = tx
                .prepare("SELECT id,type,data,time_created FROM session_message WHERE session_id=?1 ORDER BY seq,time_created,id")
                .map_err(unreadable)?;
            let mut rows = query.query([id]).map_err(unreadable)?;
            while let Some(row) = rows.next().map_err(unreadable)? {
                let row_id: String = row.get(0).map_err(unreadable)?;
                let role = row.get_ref(1).map_err(unreadable)?.as_str().unwrap_or("");
                let bytes = match row.get_ref(2).map_err(unreadable)? {
                    ValueRef::Text(b) | ValueRef::Blob(b) => b,
                    _ => continue,
                };
                row_id.hash(&mut hash);
                role.hash(&mut hash);
                bytes.hash(&mut hash);

                let Ok(data) = serde_json::from_slice::<Value>(bytes) else {
                    continue;
                };
                let ts = parse_json_timestamp(data["time"].get("created")).or_else(|| {
                    row.get::<_, f64>(3)
                        .ok()
                        .map(|t| if t > 1e12 { t / 1000.0 } else { t })
                });

                match role {
                    "user" => {
                        let source = match data["text"].as_str() {
                            Some(t) => t.to_owned(),
                            None => opencode::extract_v2_text(&data),
                        };
                        let mut media = data["parts"]
                            .as_array()
                            .or_else(|| data["content"].as_array())
                            .map(|arr| oc_media_from_parts(arr))
                            .unwrap_or_default();
                        if let Some(ext_parts) = session_parts.get(&row_id) {
                            for ext in ext_parts {
                                if let Ok(p) = serde_json::from_slice::<Value>(&ext.data) {
                                    let m = oc_media_from_parts(&[p]);
                                    if m.count > 0 {
                                        media.count += m.count;
                                        for t in m.types {
                                            if !media.types.iter().any(|x| x == &t) {
                                                media.types.push(t);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if !source.trim().is_empty() || media.count > 0 {
                            let origin = classify_user_origin(&source, None);
                            span.push_user_with_origin(
                                ts,
                                Some(row_id.clone()),
                                source,
                                origin,
                                rec_evidence("native", format!("message:{row_id}"), "text"),
                                media,
                            );
                        }
                    }
                    "assistant" => {
                        let ev_model = oc_model(&data);
                        let ev_effort = oc_effort(&data);
                        let mut pending_usage = oc_usage(&data, &format!("message:{row_id}"));
                        let mut emitted = Vec::new();
                        let mut has_text = false;
                        let inline_parts = data["content"]
                            .as_array()
                            .or_else(|| data["parts"].as_array())
                            .filter(|arr| !arr.is_empty());
                        if let Some(parts) = inline_parts {
                            for part in parts {
                                has_text |= oc_emit_part(
                                    &mut span,
                                    part,
                                    "assistant",
                                    &row_id,
                                    "",
                                    OcFamily::V2,
                                    ts,
                                    ev_model.as_deref(),
                                    ev_effort.as_deref(),
                                    &mut pending_usage,
                                    &mut emitted,
                                );
                            }
                        } else if let Some(ext_parts) = session_parts.get(&row_id) {
                            for ext in ext_parts {
                                ext.ordinal.hash(&mut hash);
                                ext.data.hash(&mut hash);
                                let Ok(part) = serde_json::from_slice::<Value>(&ext.data) else {
                                    continue;
                                };
                                let part_ts = ext
                                    .time_created
                                    .map(|t| {
                                        if t > 1_000_000_000_000 {
                                            t as f64 / 1000.0
                                        } else {
                                            t as f64
                                        }
                                    })
                                    .or(ts);
                                let part_id = format!("{row_id}:{}", ext.ordinal);
                                has_text |= oc_emit_part(
                                    &mut span,
                                    &part,
                                    "assistant",
                                    &row_id,
                                    &part_id,
                                    OcFamily::V2,
                                    part_ts,
                                    ev_model.as_deref(),
                                    ev_effort.as_deref(),
                                    &mut pending_usage,
                                    &mut emitted,
                                );
                            }
                        } else if let Some(text) =
                            label(&data["content"]).or_else(|| label(&data["text"]))
                        {
                            has_text = true;
                            let mut ev = ActivityEvent::base(
                                0,
                                "assistant_message",
                                ts,
                                rec_evidence("native", format!("message:{row_id}"), "text"),
                            );
                            ev.message_id = Some(row_id.clone());
                            ev.model = ev_model;
                            ev.reasoning_effort = ev_effort;
                            ev.text = Some(text.to_owned());
                            ev.usage = pending_usage.take();
                            emitted.push(span.push_event(ev, false));
                        }
                        oc_apply_assistant_tail(
                            &mut span,
                            &data,
                            &row_id,
                            ts,
                            has_text,
                            &mut emitted,
                        );
                    }
                    "compaction" => {
                        let summary = label(&data["summary"])
                            .or_else(|| label(&data["text"]))
                            .map(str::to_owned);
                        let mut meta = serde_json::Map::new();
                        for key in ["auto", "overflow", "tokens", "preTokens", "postTokens"] {
                            if let Some(v) = data.get(key) {
                                meta.insert(key.into(), v.clone());
                            }
                        }
                        if summary.is_some() || !meta.is_empty() {
                            let mut ev = ActivityEvent::base(
                                0,
                                "compaction",
                                ts,
                                rec_evidence("native", format!("message:{row_id}"), "summary"),
                            );
                            ev.message_id = Some(row_id.clone());
                            ev.model = oc_model(&data);
                            ev.reasoning_effort = oc_effort(&data);
                            ev.text = summary;
                            ev.usage = oc_usage(&data, &format!("message:{row_id}"));
                            if !meta.is_empty() {
                                ev.raw_input = Some(Value::Object(meta));
                            }
                            span.push_event(ev, false);
                        }
                    }
                    "idle" if data["outcome"].as_str() == Some("failed") => {
                        let msg = label(&data["message"])
                            .unwrap_or("OpenCode turn failed")
                            .to_owned();
                        span.push_lifecycle_terminal(
                            ts,
                            Outcome {
                                status: "failed",
                                evidence: rec_evidence(
                                    "native",
                                    format!("message:{row_id}"),
                                    "outcome",
                                ),
                                stop_reason: Some("failed".to_owned()),
                                error: Some(NativeError {
                                    message: Some(msg.clone()),
                                    code: None,
                                }),
                            },
                            Some(EventError {
                                kind: classify_error_kind(None, &msg),
                                message: msg,
                                code: None,
                                evidence: rec_evidence(
                                    "native",
                                    format!("message:{row_id}"),
                                    "outcome",
                                ),
                            }),
                        );
                    }
                    _ => {}
                }
            }
        }
        OcFamily::V1 => {
            2u8.hash(&mut hash);
            let mut msg_stmt = tx
                .prepare("SELECT id,data,time_created FROM message WHERE session_id=?1 ORDER BY time_created,id")
                .map_err(unreadable)?;
            let mut part_stmt = tx
                .prepare("SELECT id,data FROM part WHERE message_id=?1 ORDER BY id")
                .map_err(unreadable)?;
            let mut mrows = msg_stmt.query([id]).map_err(unreadable)?;
            while let Some(row) = mrows.next().map_err(unreadable)? {
                let msg_id: String = row.get(0).map_err(unreadable)?;
                let bytes = match row.get_ref(1).map_err(unreadable)? {
                    ValueRef::Text(b) | ValueRef::Blob(b) => b,
                    _ => continue,
                };
                msg_id.hash(&mut hash);
                bytes.hash(&mut hash);
                let Ok(data) = serde_json::from_slice::<Value>(bytes) else {
                    continue;
                };
                let role = data["role"].as_str().unwrap_or("");
                let ts = parse_json_timestamp(data["time"].get("created")).or_else(|| {
                    row.get::<_, f64>(2)
                        .ok()
                        .map(|t| if t > 1e12 { t / 1000.0 } else { t })
                });

                let ev_model = oc_model(&data);
                let ev_effort = oc_effort(&data);
                let mut pending_usage = (role == "assistant")
                    .then(|| oc_usage(&data, &format!("message:{msg_id}")))
                    .flatten();
                let mut emitted = Vec::new();
                let mut has_text = false;
                let mut user_texts = Vec::new();
                let mut user_media = MediaInfo::default();

                let mut prows = part_stmt.query([&msg_id]).map_err(unreadable)?;
                while let Some(prow) = prows.next().map_err(unreadable)? {
                    let part_id: String = prow.get(0).map_err(unreadable)?;
                    let pbytes = match prow.get_ref(1).map_err(unreadable)? {
                        ValueRef::Text(b) | ValueRef::Blob(b) => b,
                        _ => continue,
                    };
                    part_id.hash(&mut hash);
                    pbytes.hash(&mut hash);
                    let Ok(part) = serde_json::from_slice::<Value>(pbytes) else {
                        continue;
                    };
                    if role == "user" {
                        if part["synthetic"].as_bool() != Some(true)
                            && part["synthetic"].as_i64() != Some(1)
                        {
                            match part["type"].as_str() {
                                Some("text") => {
                                    if let Some(t) = label(&part["text"]) {
                                        user_texts.push(t.to_owned());
                                    }
                                }
                                Some("file" | "image") => {
                                    let mime = label(&part["mime"])
                                        .or_else(|| label(&part["mediaType"]))
                                        .unwrap_or("file");
                                    user_media.add_type(mime);
                                }
                                _ => {}
                            }
                        }
                    } else {
                        has_text |= oc_emit_part(
                            &mut span,
                            &part,
                            role,
                            &msg_id,
                            &part_id,
                            OcFamily::V1,
                            ts,
                            ev_model.as_deref(),
                            ev_effort.as_deref(),
                            &mut pending_usage,
                            &mut emitted,
                        );
                    }
                }
                if role == "user" && (!user_texts.is_empty() || user_media.count > 0) {
                    let joined = user_texts.join("\n\n");
                    let origin = classify_user_origin(&joined, None);
                    span.push_user_with_origin(
                        ts,
                        Some(msg_id.clone()),
                        joined,
                        origin,
                        rec_evidence("native", format!("message:{msg_id}"), "part.text"),
                        user_media,
                    );
                } else if role == "assistant" {
                    oc_apply_assistant_tail(&mut span, &data, &msg_id, ts, has_text, &mut emitted);
                }
            }
        }
    }
    tx.commit().map_err(unreadable)?;

    let (events, turns) = span.finish();
    Ok(finish_snapshot(
        "opencode",
        id,
        hash.finish(),
        events,
        turns,
    ))
}
