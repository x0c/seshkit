//! OpenCode native live-event normalization.

use serde_json::{Map, Value};

use super::{
    as_non_empty_string, as_obj, as_str, NativeEventKind, NativeEventNormalizer,
    NativeOutcomeStatus, NativeUpdate,
};

impl NativeEventNormalizer {
    pub(super) fn normalize_opencode(
        &mut self,
        raw: &Map<String, Value>,
    ) -> Result<Vec<NativeUpdate>, String> {
        let typ = as_str(raw.get("type"));
        let data = as_obj(raw.get("data")).or_else(|| as_obj(raw.get("properties")));

        if typ.starts_with("session.text.") || typ.starts_with("session.reasoning.") {
            let mid = data
                .map(|d| as_str(d.get("assistantMessageID")))
                .unwrap_or("");
            if mid.is_empty() {
                return Err("OpenCode delta has no message identity".to_string());
            }
            let kind = if typ.starts_with("session.reasoning.") {
                NativeEventKind::Thinking
            } else {
                NativeEventKind::AssistantMessage
            };
            let kind_str = if kind == NativeEventKind::Thinking {
                "thinking"
            } else {
                "assistant_message"
            };
            let ordinal = data
                .and_then(|d| d.get("ordinal"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let is_delta = typ.ends_with(".delta");
            let is_ended = typ.ends_with(".ended");
            let text_val = data
                .map(|d| as_str(d.get(if is_delta { "delta" } else { "text" })).to_string())
                .unwrap_or_default();
            return self.emit(
                format!("{mid}:{kind_str}:{ordinal}"),
                kind,
                Some(text_val),
                is_delta,
                Some(is_ended),
                Some(mid.to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            );
        }

        if typ == "message.updated" {
            let Some(info) = data.and_then(|d| as_obj(d.get("info"))) else {
                return Ok(Vec::new());
            };
            if let Some(sid) = as_non_empty_string(info.get("sessionID")) {
                if sid != self.session_id {
                    return Ok(Vec::new());
                }
            }
            let mid = as_str(info.get("id"));
            let role = as_str(info.get("role"));
            if !mid.is_empty() && matches!(role, "assistant" | "user") {
                self.opencode_roles
                    .insert(mid.to_string(), role.to_string());
            }
            if role == "assistant" {
                if let Some(err) = info.get("error").filter(|v| !v.is_null()) {
                    return self.finish(
                        NativeOutcomeStatus::Aborted,
                        Some(err),
                        None,
                        (!mid.is_empty()).then(|| mid.to_string()),
                    );
                }
            }
            return Ok(Vec::new());
        }

        if typ == "message.part.delta" {
            let Some(d) = data else {
                return Ok(Vec::new());
            };
            let mid = as_str(d.get("messageID"));
            let part = as_str(d.get("partID"));
            if as_str(d.get("field")) != "text" {
                return Ok(Vec::new());
            }
            let part_kind = self.opencode_parts.get(&part.to_string()).cloned();
            let role = self.opencode_roles.get(&mid.to_string()).cloned();
            if role.as_deref() != Some("assistant")
                || !matches!(part_kind.as_deref(), Some("text" | "reasoning"))
            {
                self.gap = true;
                return Ok(Vec::new());
            }
            let kind = if part_kind.as_deref() == Some("reasoning") {
                NativeEventKind::Thinking
            } else {
                NativeEventKind::AssistantMessage
            };
            return self.emit(
                part.to_string(),
                kind,
                Some(as_str(d.get("delta")).to_string()),
                true,
                Some(false),
                (!mid.is_empty()).then(|| mid.to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            );
        }

        if typ == "message.part.updated" {
            let Some(d) = data else {
                return Ok(Vec::new());
            };
            let Some(part) = as_obj(d.get("part")) else {
                return Ok(Vec::new());
            };
            if let Some(sid) = as_non_empty_string(part.get("sessionID")) {
                if sid != self.session_id {
                    return Ok(Vec::new());
                }
            }
            let mid = as_str(part.get("messageID"));
            let role = self.opencode_roles.get(&mid.to_string()).cloned();
            let part_type = as_str(part.get("type"));
            if matches!(part_type, "text" | "reasoning")
                && matches!(role.as_deref(), Some("user" | "assistant"))
            {
                let pid = as_str(part.get("id"));
                if pid.is_empty() {
                    return Err("OpenCode part has no identity".to_string());
                }
                self.opencode_parts
                    .insert(pid.to_string(), part_type.to_string());
                let kind = if part_type == "reasoning" {
                    NativeEventKind::Thinking
                } else if role.as_deref() == Some("user") {
                    NativeEventKind::UserMessage
                } else {
                    NativeEventKind::AssistantMessage
                };
                let complete = as_obj(part.get("time"))
                    .and_then(|t| t.get("end"))
                    .filter(|v| !v.is_null())
                    .map(|_| true);
                let text = as_str(part.get("text"));
                let delta = d.get("delta").and_then(Value::as_str);
                // If `part.text` is present, it is the authoritative snapshot; if only `delta` is
                // provided while `part.text` is empty, append `delta` incrementally.
                if text.is_empty() {
                    if let Some(chunk) = delta.filter(|s| !s.is_empty()) {
                        return self.emit(
                            pid.to_string(),
                            kind,
                            Some(chunk.to_string()),
                            true,
                            complete,
                            (!mid.is_empty()).then(|| mid.to_string()),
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
                return self.emit(
                    pid.to_string(),
                    kind,
                    Some(text.to_string()),
                    false,
                    complete,
                    (!mid.is_empty()).then(|| mid.to_string()),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                );
            }
            return Ok(Vec::new());
        }

        if matches!(
            typ,
            "session.execution.succeeded"
                | "session.execution.failed"
                | "session.execution.interrupted"
                | "session.error"
        ) {
            let status = if typ.ends_with("succeeded") {
                NativeOutcomeStatus::Done
            } else {
                NativeOutcomeStatus::Aborted
            };
            let err = data.and_then(|d| d.get("error"));
            return self.finish(status, err, None, as_non_empty_string(raw.get("id")));
        }

        if typ == "session.idle" {
            return self.finish(
                NativeOutcomeStatus::Done,
                None,
                None,
                as_non_empty_string(raw.get("id")),
            );
        }

        if typ == "session.status" {
            let status_type = data
                .and_then(|d| as_obj(d.get("status")))
                .map(|s| as_str(s.get("type")))
                .unwrap_or("");
            if status_type == "idle" {
                return self.finish(
                    NativeOutcomeStatus::Done,
                    None,
                    None,
                    as_non_empty_string(raw.get("id")),
                );
            }
        }

        Ok(Vec::new())
    }
}
