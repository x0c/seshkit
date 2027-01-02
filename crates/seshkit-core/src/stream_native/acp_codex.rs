//! ACP and Codex native live-event normalization.

use serde_json::{Map, Value};

use super::{
    as_non_empty_string, as_obj, as_str, NativeEventKind, NativeEventNormalizer,
    NativeOutcomeStatus, NativeUpdate,
};

impl NativeEventNormalizer {
    pub(super) fn normalize_acp(
        &mut self,
        raw: &Map<String, Value>,
    ) -> Result<Vec<NativeUpdate>, String> {
        let method = as_str(raw.get("method"));
        let params = as_obj(raw.get("params"));
        let turn_id = params
            .and_then(|p| as_non_empty_string(p.get("turnId")))
            .or_else(|| {
                if !self.message.is_empty() {
                    Some(self.message.clone())
                } else {
                    None
                }
            });

        if method == "session/update" {
            let Some(update) = params.and_then(|p| as_obj(p.get("update"))) else {
                return Ok(Vec::new());
            };
            let su = as_str(update.get("sessionUpdate"));
            let tid = turn_id.unwrap_or_else(|| self.next_message(None));
            self.message = tid.clone();
            match su {
                "agent_message_chunk" => {
                    let content = as_obj(update.get("content"));
                    let ctype = content.map(|c| as_str(c.get("type"))).unwrap_or("");
                    if ctype != "text" {
                        return Ok(Vec::new());
                    }
                    let text = content
                        .map(|c| as_str(c.get("text")).to_string())
                        .unwrap_or_default();
                    if text.is_empty() {
                        return Ok(Vec::new());
                    }
                    return self.emit(
                        format!("acp:{tid}:text"),
                        NativeEventKind::AssistantMessage,
                        Some(text),
                        true,
                        Some(false),
                        Some(tid.clone()),
                        Some(tid),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    );
                }
                "agent_thought_chunk" => {
                    let content = as_obj(update.get("content"));
                    let text = content
                        .map(|c| as_str(c.get("text")).to_string())
                        .unwrap_or_default();
                    if text.is_empty() {
                        return Ok(Vec::new());
                    }
                    return self.emit(
                        format!("acp:{tid}:thinking"),
                        NativeEventKind::Thinking,
                        Some(text),
                        true,
                        Some(false),
                        Some(tid.clone()),
                        Some(tid),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    );
                }
                _ => return Ok(Vec::new()),
            }
        }

        if method == "acp/turn_completed" {
            let stop_reason = params
                .map(|p| as_str(p.get("stopReason")))
                .unwrap_or("end_turn");
            let status = match stop_reason {
                "end_turn" | "max_tokens" | "completed" => NativeOutcomeStatus::Done,
                "cancelled" | "refused" | "error" | "failed" | "interrupted" => {
                    NativeOutcomeStatus::Aborted
                }
                _ => NativeOutcomeStatus::Done,
            };
            let err = params.and_then(|p| p.get("error"));
            let tid = turn_id.clone();
            let mut updates = Vec::new();
            if let Some(ref t) = tid {
                let text_key = format!("acp:{t}:text");
                if let Some(prev) = self.values.get(&text_key).cloned() {
                    if prev.complete != Some(true) {
                        let mut done = prev;
                        done.complete = Some(true);
                        self.values.insert(text_key, done.clone());
                        updates.push(done);
                    }
                }
            }
            // Reset active turn identity so the next ACP turn starts a fresh draft key.
            self.message.clear();
            updates.extend(self.finish(status, err, tid, None)?);
            return Ok(updates);
        }

        if method == "acp/error" {
            let err = params.and_then(|p| p.get("error"));
            let tid = turn_id;
            self.message.clear();
            return self.finish(NativeOutcomeStatus::Aborted, err, tid, None);
        }

        Ok(Vec::new())
    }

    pub(super) fn normalize_codex(
        &mut self,
        raw: &Map<String, Value>,
    ) -> Result<Vec<NativeUpdate>, String> {
        let method = as_str(raw.get("method"));
        let data = as_obj(raw.get("params"));
        let mid = data.map(|d| as_str(d.get("itemId"))).unwrap_or("");
        let tid = data.and_then(|d| as_non_empty_string(d.get("turnId")));

        let delta_kind = match method {
            "item/agentMessage/delta" => Some(NativeEventKind::AssistantMessage),
            "item/reasoning/textDelta" | "item/reasoning/summaryTextDelta" => {
                Some(NativeEventKind::Thinking)
            }
            "item/commandExecution/outputDelta" => Some(NativeEventKind::ToolResult),
            _ => None,
        };
        if let Some(kind) = delta_kind {
            if mid.is_empty() {
                return Err("Codex delta has no item identity".to_string());
            }
            let suffix = if kind == NativeEventKind::Thinking {
                let idx = data
                    .and_then(|d| d.get("summaryIndex").or_else(|| d.get("contentIndex")))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                format!(":{idx}")
            } else {
                String::new()
            };
            let delta = data
                .map(|d| as_str(d.get("delta")).to_string())
                .unwrap_or_default();
            return self.emit(
                format!("{mid}{suffix}"),
                kind,
                Some(delta),
                true,
                Some(false),
                Some(mid.to_string()),
                tid,
                None,
                None,
                None,
                None,
                None,
                None,
            );
        }

        if matches!(method, "item/started" | "item/completed") {
            if let Some(item) = data.and_then(|d| as_obj(d.get("item"))) {
                let item_id = as_str(item.get("id"));
                let item_type = as_str(item.get("type"));
                if item_type == "agentMessage" && !item_id.is_empty() {
                    return self.emit(
                        item_id.to_string(),
                        NativeEventKind::AssistantMessage,
                        Some(as_str(item.get("text")).to_string()),
                        false,
                        Some(method == "item/completed"),
                        Some(item_id.to_string()),
                        tid,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    );
                }
            }
            return Ok(Vec::new());
        }

        if method == "turn/completed" {
            let turn = data.and_then(|d| as_obj(d.get("turn")));
            let status = match turn.map(|t| as_str(t.get("status"))).unwrap_or("") {
                "completed" => NativeOutcomeStatus::Done,
                "failed" | "interrupted" => NativeOutcomeStatus::Aborted,
                _ => NativeOutcomeStatus::Unknown,
            };
            let turn_id = turn.and_then(|t| as_non_empty_string(t.get("id"))).or(tid);
            let err = turn.and_then(|t| t.get("error"));
            return self.finish(status, err, turn_id, None);
        }

        if method == "error" {
            let err = data.and_then(|d| d.get("error"));
            return self.finish(NativeOutcomeStatus::Aborted, err, tid, None);
        }

        Ok(Vec::new())
    }
}
