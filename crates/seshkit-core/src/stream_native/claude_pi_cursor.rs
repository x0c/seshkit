//! Claude, Pi, and Cursor native live-event normalization.

use serde_json::{Map, Value};

use super::{
    as_non_empty_string, as_obj, as_str, NativeEventKind, NativeEventNormalizer, NativeOutcome,
    NativeOutcomeStatus, NativeUpdate, MAX_CONTENT_BLOCKS,
};

impl NativeEventNormalizer {
    fn normalize_blocks(
        &mut self,
        message: &Map<String, Value>,
        complete: bool,
        pi: bool,
        start: usize,
    ) -> Result<Vec<NativeUpdate>, String> {
        let mid = as_str(message.get("id")).to_string();
        let identity = if !mid.is_empty() {
            mid.clone()
        } else if !self.message.is_empty() {
            self.message.clone()
        } else {
            self.next_message(None)
        };
        let blocks: Vec<Value> = match message.get("content") {
            Some(Value::String(s)) => vec![serde_json::json!({ "type": "text", "text": s })],
            Some(Value::Array(arr)) => {
                if arr.len() > MAX_CONTENT_BLOCKS {
                    return Err("invalid native content blocks".to_string());
                }
                arr.clone()
            }
            None => Vec::new(),
            _ => return Err("invalid native content blocks".to_string()),
        };
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("assistant");
        if !matches!(role, "user" | "assistant" | "toolResult") {
            return Ok(Vec::new());
        }
        let msg_id_opt = (!mid.is_empty()).then_some(mid);
        if role == "toolResult" {
            return self.emit(
                format!("{identity}:result"),
                NativeEventKind::ToolResult,
                None,
                false,
                Some(complete),
                msg_id_opt,
                None,
                None,
                as_non_empty_string(message.get("toolCallId")),
                None,
                Some(Value::Array(blocks)),
                None,
                None,
            );
        }
        let mut updates = Vec::new();
        for (offset, block) in blocks.iter().enumerate() {
            let index = start + offset;
            let Some(b) = block.as_object() else {
                continue;
            };
            let btype = as_str(b.get("type"));
            match btype {
                "thinking" | "reasoning" => {
                    let text = as_non_empty_string(b.get("thinking"))
                        .or_else(|| Some(as_str(b.get("text")).to_string()));
                    updates.extend(self.emit(
                        format!("{identity}:{index}"),
                        NativeEventKind::Thinking,
                        text,
                        false,
                        Some(complete),
                        msg_id_opt.clone(),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    )?);
                }
                "tool_use" | "toolCall" => {
                    let input = b.get(if pi { "arguments" } else { "input" }).cloned();
                    updates.extend(self.emit(
                        format!("{identity}:{index}"),
                        NativeEventKind::ToolCall,
                        None,
                        false,
                        Some(complete),
                        msg_id_opt.clone(),
                        None,
                        as_non_empty_string(b.get("name")),
                        as_non_empty_string(b.get("id")),
                        input,
                        None,
                        None,
                        None,
                    )?);
                }
                "tool_result" => {
                    updates.extend(self.emit(
                        format!("{identity}:{index}"),
                        NativeEventKind::ToolResult,
                        None,
                        false,
                        Some(complete),
                        msg_id_opt.clone(),
                        None,
                        None,
                        as_non_empty_string(b.get("tool_use_id")),
                        None,
                        b.get("content").cloned(),
                        None,
                        None,
                    )?);
                }
                "text" => {
                    let kind = if role == "user" {
                        NativeEventKind::UserMessage
                    } else {
                        NativeEventKind::AssistantMessage
                    };
                    updates.extend(self.emit(
                        format!("{identity}:{index}"),
                        kind,
                        Some(as_str(b.get("text")).to_string()),
                        false,
                        Some(complete),
                        msg_id_opt.clone(),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    )?);
                }
                _ => {}
            }
        }
        Ok(updates)
    }

    pub(super) fn normalize_claude(
        &mut self,
        raw: &Map<String, Value>,
    ) -> Result<Vec<NativeUpdate>, String> {
        let typ = as_str(raw.get("type"));
        if matches!(typ, "assistant" | "user") {
            let mut msg = as_obj(raw.get("message")).cloned().unwrap_or_default();
            msg.entry("role".to_string())
                .or_insert_with(|| Value::String(typ.to_string()));
            if typ == "user" {
                if !msg.contains_key("id") {
                    if let Some(u) = raw.get("uuid") {
                        msg.insert("id".to_string(), u.clone());
                    }
                }
                self.next_message(msg.get("id"));
                return self.normalize_blocks(&msg, true, false, 0);
            }
            let is_single = match msg.get("content") {
                Some(Value::String(_)) => true,
                Some(Value::Array(arr)) => arr.len() == 1,
                _ => false,
            };
            if is_single {
                let candidate =
                    as_non_empty_string(msg.get("id")).unwrap_or_else(|| self.message.clone());
                if let Some(&start) = self.claude_blocks.get(&candidate) {
                    return self.normalize_blocks(&msg, true, false, start);
                }
            }
            return self.normalize_blocks(&msg, true, false, 0);
        }
        if typ == "result" {
            let is_err = raw
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let joined = raw
                .get("errors")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("; ")
                })
                .filter(|s| !s.is_empty());
            let err_val = if let Some(j) = joined {
                Some(Value::String(j))
            } else if is_err {
                raw.get("result").cloned()
            } else {
                None
            };
            return self.finish(
                if is_err {
                    NativeOutcomeStatus::Aborted
                } else {
                    NativeOutcomeStatus::Done
                },
                err_val.as_ref(),
                None,
                as_non_empty_string(raw.get("uuid")),
            );
        }
        if typ != "stream_event" {
            return Ok(Vec::new());
        }
        let Some(event) = as_obj(raw.get("event")) else {
            return Ok(Vec::new());
        };
        let etyp = as_str(event.get("type"));
        if etyp == "message_start" {
            let mid_val = as_obj(event.get("message")).and_then(|m| m.get("id"));
            let mid = as_str(mid_val).to_string();
            self.next_message(mid_val);
            if !mid.is_empty() {
                self.claude_blocks.remove(&mid);
            }
            return Ok(Vec::new());
        }
        let identity = if !self.message.is_empty() {
            self.message.clone()
        } else {
            self.next_message(None)
        };
        let index = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
        let key = format!("{identity}:{index}");
        let mid = (!identity.starts_with("local:")).then_some(identity.clone());
        match etyp {
            "content_block_start" => {
                if index < MAX_CONTENT_BLOCKS {
                    self.claude_blocks.insert_move_to_end(identity, index);
                }
                let block = as_obj(event.get("content_block"));
                let btype = block.map(|b| as_str(b.get("type"))).unwrap_or("");
                if btype == "tool_use" {
                    return self.emit(
                        key,
                        NativeEventKind::ToolCall,
                        None,
                        false,
                        Some(false),
                        mid,
                        None,
                        block.and_then(|b| as_non_empty_string(b.get("name"))),
                        block.and_then(|b| as_non_empty_string(b.get("id"))),
                        block.and_then(|b| b.get("input").cloned()),
                        None,
                        None,
                        None,
                    );
                }
                let is_thinking = btype == "thinking";
                let kind = if is_thinking {
                    NativeEventKind::Thinking
                } else {
                    NativeEventKind::AssistantMessage
                };
                let text = block
                    .map(|b| {
                        as_str(b.get(if is_thinking { "thinking" } else { "text" })).to_string()
                    })
                    .unwrap_or_default();
                self.emit(
                    key,
                    kind,
                    Some(text),
                    false,
                    Some(false),
                    mid,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
            }
            "content_block_delta" => {
                let delta = as_obj(event.get("delta"));
                let dtype = delta.map(|d| as_str(d.get("type"))).unwrap_or("");
                if matches!(dtype, "text_delta" | "thinking_delta") {
                    let is_thinking = dtype == "thinking_delta";
                    let kind = if is_thinking {
                        NativeEventKind::Thinking
                    } else {
                        NativeEventKind::AssistantMessage
                    };
                    let text = delta
                        .map(|d| {
                            as_str(d.get(if is_thinking { "thinking" } else { "text" })).to_string()
                        })
                        .unwrap_or_default();
                    return self.emit(
                        key,
                        kind,
                        Some(text),
                        true,
                        Some(false),
                        mid,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    );
                }
                Ok(Vec::new())
            }
            "content_block_stop" => {
                if let Some(prev) = self.values.get(&key).cloned() {
                    if prev.complete != Some(true) {
                        let mut updated = prev;
                        updated.complete = Some(true);
                        self.values.insert(key, updated.clone());
                        return Ok(vec![updated]);
                    }
                }
                Ok(Vec::new())
            }
            _ => Ok(Vec::new()),
        }
    }

    pub(super) fn normalize_pi(
        &mut self,
        raw: &Map<String, Value>,
    ) -> Result<Vec<NativeUpdate>, String> {
        let typ = as_str(raw.get("type"));
        let msg = as_obj(raw.get("message"));
        if typ == "message_start" {
            self.next_message(msg.and_then(|m| m.get("id")));
        }
        if matches!(typ, "message_start" | "message_update" | "message_end") {
            let has_content = msg.and_then(|m| m.get("content")).is_some_and(|c| match c {
                Value::Array(a) => !a.is_empty(),
                Value::String(s) => !s.is_empty(),
                _ => false,
            });
            if typ == "message_update" && !has_content {
                if let Some(delta) = as_obj(raw.get("assistantMessageEvent")) {
                    let dtype = as_str(delta.get("type"));
                    if matches!(dtype, "text_delta" | "thinking_delta") {
                        let kind = if dtype == "thinking_delta" {
                            NativeEventKind::Thinking
                        } else {
                            NativeEventKind::AssistantMessage
                        };
                        let idx = delta
                            .get("contentIndex")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        return self.emit(
                            format!("{}:{idx}", self.message),
                            kind,
                            Some(as_str(delta.get("delta")).to_string()),
                            true,
                            Some(false),
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                        );
                    }
                }
            }
            let empty_map = Map::new();
            let msg_ref = msg.unwrap_or(&empty_map);
            let mut result = self.normalize_blocks(msg_ref, typ == "message_end", true, 0)?;
            if typ == "message_end" && as_str(msg_ref.get("role")) == "assistant" {
                let stop_reason = as_str(msg_ref.get("stopReason"));
                self.pi_can_complete = matches!(stop_reason, "stop" | "length");
                if matches!(stop_reason, "error" | "aborted") {
                    result.extend(self.finish(
                        NativeOutcomeStatus::Aborted,
                        msg_ref.get("errorMessage"),
                        None,
                        None,
                    )?);
                }
            }
            return Ok(result);
        }
        if typ == "agent_end" {
            if self.outcome.status == NativeOutcomeStatus::Aborted {
                return Ok(Vec::new());
            }
            return self.finish(
                if self.pi_can_complete {
                    NativeOutcomeStatus::Done
                } else {
                    NativeOutcomeStatus::Unknown
                },
                None,
                None,
                None,
            );
        }
        if typ == "turn_start" {
            self.pi_can_complete = false;
            self.outcome = NativeOutcome {
                status: NativeOutcomeStatus::Pending,
                error: None,
            };
        }
        Ok(Vec::new())
    }

    pub(super) fn normalize_cursor(
        &mut self,
        raw: &Map<String, Value>,
    ) -> Result<Vec<NativeUpdate>, String> {
        let typ = as_str(raw.get("type"));
        if typ == "assistant" {
            let partial = raw.contains_key("timestamp_ms") && !raw.contains_key("model_call_id");
            if self.cursor_partial && (raw.contains_key("model_call_id") || !partial) {
                return Ok(Vec::new());
            }
            self.cursor_partial |= partial;
            let msg = as_obj(raw.get("message"));
            let identity = if !self.message.is_empty() {
                self.message.clone()
            } else {
                self.next_message(msg.and_then(|m| m.get("id")))
            };
            let content = msg
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
                .ok_or_else(|| "invalid Cursor content".to_string())?;
            let mut text = String::new();
            for block in content {
                if let Some(b) = block.as_object() {
                    if as_str(b.get("type")) == "text" {
                        text.push_str(as_str(b.get("text")));
                    }
                }
            }
            return self.emit(
                format!("{identity}:text"),
                NativeEventKind::AssistantMessage,
                Some(text),
                partial,
                Some(!partial),
                msg.and_then(|m| as_non_empty_string(m.get("id"))),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            );
        }
        if typ == "tool_call" {
            self.next_message(None);
            return Ok(Vec::new());
        }
        if typ == "result" {
            let mut updates = Vec::new();
            for key in self.values.keys() {
                if let Some(prev) = self.values.get(&key).cloned() {
                    if prev
                        .event
                        .as_ref()
                        .is_some_and(|e| e.kind == NativeEventKind::AssistantMessage)
                        && prev.complete == Some(false)
                    {
                        let mut final_u = prev;
                        final_u.complete = Some(true);
                        self.values.insert(key, final_u.clone());
                        updates.push(final_u);
                    }
                }
            }
            let is_err = raw
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            updates.extend(self.finish(
                if is_err {
                    NativeOutcomeStatus::Aborted
                } else {
                    NativeOutcomeStatus::Done
                },
                if is_err { raw.get("result") } else { None },
                None,
                None,
            )?);
            return Ok(updates);
        }
        Ok(Vec::new())
    }
}
