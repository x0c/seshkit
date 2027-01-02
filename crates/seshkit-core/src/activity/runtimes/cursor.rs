use super::*;
use crate::parsers::cursor;

fn cursor_user_text_and_media(data: &Value) -> (Option<String>, MediaInfo) {
    let mut media = MediaInfo::default();
    if data["role"].as_str() != Some("user") {
        return (None, media);
    }
    let Some(content) = data.get("content") else {
        return (None, media);
    };
    let raw = if let Some(s) = content.as_str() {
        s.to_owned()
    } else if let Some(arr) = content.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(s) = item.as_str() {
                if !s.is_empty() {
                    parts.push(s);
                }
            } else if let Some(part) = item.as_object() {
                match part.get("type").and_then(Value::as_str) {
                    None | Some("text") => {
                        if let Some(t) = part.get("text").and_then(Value::as_str) {
                            if !t.is_empty() {
                                parts.push(t);
                            }
                        }
                    }
                    Some("image") => {
                        let mime = part
                            .get("mimeType")
                            .or_else(|| part.get("media_type"))
                            .and_then(Value::as_str)
                            .unwrap_or("image");
                        media.add_type(mime);
                    }
                    Some("file") => {
                        let mime = part
                            .get("mimeType")
                            .or_else(|| part.get("mediaType"))
                            .and_then(Value::as_str)
                            .unwrap_or("file");
                        media.add_type(mime);
                    }
                    _ => {}
                }
            }
        }
        parts.join("\n")
    } else {
        return (None, media);
    };
    if raw
        .trim_start()
        .starts_with("[Previous conversation summary]:")
    {
        return (None, media);
    }
    let extracted = if let Some((_, suffix)) = raw.split_once("<user_query>") {
        let Some((query, _)) = suffix.split_once("</user_query>") else {
            return (None, media);
        };
        query
    } else {
        if raw.chars().take(80).any(|ch| ch == '<') {
            return (None, media);
        }
        &raw
    };
    let trimmed = extracted.trim();
    let text = (!trimmed.is_empty()).then(|| trimmed.to_owned());
    (text, media)
}

fn push_cursor_result(
    span: &mut SpanActivity,
    rowid: i64,
    call_id: Option<String>,
    output: Option<Value>,
) {
    let rec = format!("rowid:{rowid}");
    let result = output
        .as_ref()
        .and_then(|v| v["isError"].as_bool())
        .map(|failed| ToolResultOutcome {
            status: if failed { "error" } else { "ok" },
            evidence: rec_evidence("native", rec.clone(), "result.isError"),
        });
    let mut ev = ActivityEvent::base(
        0,
        "tool_result",
        None,
        rec_evidence("native", rec, "content"),
    );
    ev.call_id = call_id;
    ev.raw_output = output;
    ev.result = result;
    span.push_event(ev, false);
}

fn cursor_store_snapshot(
    store_path: &Path,
    span: &mut SpanActivity,
    hash: &mut DefaultHasher,
) -> Result<(), ApiError> {
    let mut conn = cursor::connect_ro(store_path).map_err(unreadable)?;
    let tx = conn.transaction().map_err(unreadable)?;
    let mut stmt = tx
        .prepare("SELECT rowid, data FROM blobs WHERE substr(data,1,1)=X'7B' ORDER BY rowid")
        .map_err(unreadable)?;
    let mut rows = stmt.query([]).map_err(unreadable)?;

    struct HeldResult {
        rowid: i64,
        call_id: Option<String>,
        output: Option<Value>,
    }
    let mut seen_calls = HashSet::new();
    let mut held: Vec<Option<HeldResult>> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();

    while let Some(row) = rows.next().map_err(unreadable)? {
        let rowid: i64 = row.get(0).map_err(unreadable)?;
        let raw = row
            .get_ref(1)
            .and_then(|r| r.as_blob().map_err(Into::into))
            .map_err(unreadable)?;
        rowid.hash(hash);
        raw.hash(hash);
        let Ok(data) = serde_json::from_slice::<Value>(raw) else {
            continue;
        };
        let rec = format!("rowid:{rowid}");
        match data["role"].as_str() {
            Some("user") => {
                let (text_opt, media) = cursor_user_text_and_media(&data);
                if text_opt.is_some() || media.count > 0 {
                    let text = text_opt.unwrap_or_default();
                    let origin = classify_user_origin(&text, None);
                    span.push_user_with_origin(
                        None,
                        None,
                        text,
                        origin,
                        rec_evidence("native", rec, "content"),
                        media,
                    );
                }
            }
            Some("assistant") => {
                if let Some(parts) = data["content"].as_array() {
                    for part in parts {
                        match part["type"].as_str() {
                            Some("thinking" | "reasoning") => {
                                if let Some(t) =
                                    label(&part["text"]).or_else(|| label(&part["thinking"]))
                                {
                                    let mut ev = ActivityEvent::base(
                                        0,
                                        "thinking",
                                        None,
                                        rec_evidence("native", rec.clone(), "content"),
                                    );
                                    ev.text = Some(t.to_owned());
                                    span.push_event(ev, false);
                                }
                            }
                            Some("text") => {
                                if let Some(t) = label(&part["text"]) {
                                    let mut ev = ActivityEvent::base(
                                        0,
                                        "assistant_message",
                                        None,
                                        rec_evidence("native", rec.clone(), "content"),
                                    );
                                    ev.text = Some(t.to_owned());
                                    span.push_event(ev, false);
                                }
                            }
                            Some("tool-call") => {
                                let call_id = label(&part["toolCallId"]).map(str::to_owned);
                                let name = label(&part["toolName"]).unwrap_or("tool").to_owned();
                                let is_question = name == "ask_question"
                                    || name == "cursor/ask_question"
                                    || name.ends_with("/ask_question");
                                let mut ev = ActivityEvent::base(
                                    0,
                                    "tool_call",
                                    None,
                                    rec_evidence("native", rec.clone(), "content"),
                                );
                                ev.name = Some(name);
                                ev.call_id = call_id.clone();
                                ev.raw_input = decode_tool_input(part.get("args"));
                                span.push_event(ev, is_question);

                                if let Some(cid) = call_id {
                                    if let Some(index) = by_id.remove(&cid) {
                                        if let Some(hr) = held.get_mut(index).and_then(Option::take)
                                        {
                                            push_cursor_result(
                                                span, hr.rowid, hr.call_id, hr.output,
                                            );
                                        }
                                    }
                                    seen_calls.insert(cid);
                                }
                            }
                            _ => {}
                        }
                    }
                } else if let Some(t) = label(&data["content"]) {
                    let mut ev = ActivityEvent::base(
                        0,
                        "assistant_message",
                        None,
                        rec_evidence("native", rec, "content"),
                    );
                    ev.text = Some(t.to_owned());
                    span.push_event(ev, false);
                }
            }
            Some("tool") => {
                for part in data["content"].as_array().into_iter().flatten() {
                    if part["type"].as_str() != Some("tool-result") {
                        continue;
                    }
                    let call_id = label(&part["toolCallId"]).map(str::to_owned);
                    let output = part.get("result").cloned();
                    if let Some(cid) = call_id.as_ref().filter(|i| !seen_calls.contains(*i)) {
                        if let Some(prev_idx) = by_id.insert(cid.clone(), held.len()) {
                            held[prev_idx] = None;
                        }
                        held.push(Some(HeldResult {
                            rowid,
                            call_id: Some(cid.clone()),
                            output,
                        }));
                    } else {
                        push_cursor_result(span, rowid, call_id, output);
                    }
                }
            }
            _ => {}
        }
    }
    for hr in held.into_iter().flatten() {
        push_cursor_result(span, hr.rowid, hr.call_id, hr.output);
    }
    drop(rows);
    drop(stmt);
    tx.commit().map_err(unreadable)?;
    Ok(())
}

pub(in crate::activity) fn read_cursor(
    id: &str,
    path: &Path,
) -> Result<ActivitySnapshot, ApiError> {
    let (dir, store) = cursor::history_paths(path);
    let mut hash = DefaultHasher::new();
    path.hash(&mut hash);
    id.hash(&mut hash);

    let mut span = SpanActivity::new(true);
    match cursor_store_snapshot(&store, &mut span, &mut hash) {
        Ok(()) => {
            if span.events.is_empty() {
                let prompts = cursor::prompt_history(&dir);
                for (idx, text) in prompts.into_iter().rev().enumerate() {
                    text.hash(&mut hash);
                    span.push_human_user(
                        None,
                        None,
                        text,
                        rec_evidence("native", format!("prompt:{}", idx + 1), "prompt_history"),
                    );
                }
            }
        }
        Err(err) => {
            let prompts = cursor::prompt_history(&dir);
            if prompts.is_empty() {
                return Err(err);
            }
            span = SpanActivity::new(true);
            for (idx, text) in prompts.into_iter().rev().enumerate() {
                text.hash(&mut hash);
                span.push_human_user(
                    None,
                    None,
                    text,
                    rec_evidence("native", format!("prompt:{}", idx + 1), "prompt_history"),
                );
            }
        }
    }

    let (events, turns) = span.finish();
    Ok(finish_snapshot("cursor", id, hash.finish(), events, turns))
}
