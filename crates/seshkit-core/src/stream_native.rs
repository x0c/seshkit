//! Native live-event interpretation, separate from persisted-history parsers.
//!
//! Only emitted content is projected. Final snapshots replace, never append to,
//! partial values. Missing replay/offset information is not invented.

use std::collections::{HashMap, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

const MAX_LIVE_TEXT_BYTES: usize = 1 << 20;
const MAX_SEEN_EVENT_IDS: usize = 4096;
const MAX_CONTENT_BLOCKS: usize = 1000;
const DEFAULT_LIMIT: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeEventKind {
    AssistantMessage,
    UserMessage,
    Thinking,
    ToolCall,
    ToolResult,
    Lifecycle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeOutcomeStatus {
    Unknown,
    Pending,
    Done,
    Aborted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeAgentError {
    pub kind: String,
    pub message: String,
    pub scope: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeOutcome {
    pub status: NativeOutcomeStatus,
    pub error: Option<NativeAgentError>,
}

impl Default for NativeOutcome {
    fn default() -> Self {
        Self {
            status: NativeOutcomeStatus::Unknown,
            error: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeEvent {
    pub seq: u64,
    pub kind: NativeEventKind,
    pub message_id: Option<String>,
    pub turn_id: Option<String>,
    pub text: Option<String>,
    pub name: Option<String>,
    pub call_id: Option<String>,
    pub raw_input: Option<Value>,
    pub raw_output: Option<Value>,
    pub error: Option<NativeAgentError>,
    pub stop_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeOperation {
    Upsert,
    Remove,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeUpdate {
    pub key: String,
    pub event: Option<NativeEvent>,
    pub complete: Option<bool>,
    pub operation: NativeOperation,
}

#[derive(Debug, Clone)]
struct BoundedMap<K, V> {
    map: HashMap<K, V>,
    order: VecDeque<K>,
    limit: usize,
}

impl<K: Eq + std::hash::Hash + Clone, V> BoundedMap<K, V> {
    fn new(limit: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            limit: limit.max(1),
        }
    }

    fn get(&self, key: &K) -> Option<&V> {
        self.map.get(key)
    }

    fn contains_key(&self, key: &K) -> bool {
        self.map.contains_key(key)
    }

    fn insert(&mut self, key: K, value: V) {
        if let std::collections::hash_map::Entry::Occupied(mut e) = self.map.entry(key.clone()) {
            e.insert(value);
            return;
        }
        self.map.insert(key.clone(), value);
        self.order.push_back(key);
        while self.map.len() > self.limit {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn insert_move_to_end(&mut self, key: K, value: V) {
        if self.map.contains_key(&key) {
            self.order.retain(|k| k != &key);
        }
        self.map.insert(key.clone(), value);
        self.order.push_back(key);
        while self.map.len() > self.limit {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn remove(&mut self, key: &K) -> Option<V> {
        let removed = self.map.remove(key);
        if removed.is_some() {
            self.order.retain(|k| k != key);
        }
        removed
    }

    fn keys(&self) -> Vec<K> {
        self.order.iter().cloned().collect()
    }
}

fn as_obj(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

fn as_str(value: Option<&Value>) -> &str {
    value.and_then(Value::as_str).unwrap_or("")
}

fn as_non_empty_string(value: Option<&Value>) -> Option<String> {
    let s = as_str(value);
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

fn error_message_from(value: Option<&Value>) -> Option<String> {
    let v = value?;
    if let Some(s) = v.as_str() {
        if !s.is_empty() {
            return Some(s.to_string());
        }
    }
    if let Some(obj) = v.as_object() {
        if let Some(s) = as_non_empty_string(obj.get("message")) {
            return Some(s);
        }
        if let Some(data) = obj.get("data").and_then(Value::as_object) {
            if let Some(s) = as_non_empty_string(data.get("message")) {
                return Some(s);
            }
        }
    }
    None
}

/// One bound session's live event normalizer. Keys are local projection identities.
#[derive(Debug, Clone)]
pub struct NativeEventNormalizer {
    pub runtime: String,
    pub session_id: String,
    pub limit: usize,
    pub gap: bool,
    pub outcome: NativeOutcome,
    values: BoundedMap<String, NativeUpdate>,
    seen: BoundedMap<String, ()>,
    seq: u64,
    message: String,
    counter: u64,
    cursor_partial: bool,
    pi_can_complete: bool,
    opencode_roles: BoundedMap<String, String>,
    opencode_parts: BoundedMap<String, String>,
    claude_blocks: BoundedMap<String, usize>,
}

impl NativeEventNormalizer {
    pub fn new(runtime: &str, session_id: &str) -> Result<Self, String> {
        Self::with_limit(runtime, session_id, DEFAULT_LIMIT)
    }

    pub fn with_limit(runtime: &str, session_id: &str, limit: usize) -> Result<Self, String> {
        let rt = runtime.trim().to_ascii_lowercase();
        if !matches!(
            rt.as_str(),
            "claude" | "codex" | "opencode" | "cursor" | "pi" | "kimi" | "antigravity"
        ) {
            return Err(format!("native streaming is unsupported for runtime: {rt}"));
        }
        let lim = limit.max(1);
        Ok(Self {
            runtime: rt,
            session_id: session_id.to_string(),
            limit: lim,
            gap: false,
            outcome: NativeOutcome::default(),
            values: BoundedMap::new(lim),
            seen: BoundedMap::new(MAX_SEEN_EVENT_IDS),
            seq: 0,
            message: String::new(),
            counter: 0,
            cursor_partial: false,
            pi_can_complete: false,
            opencode_roles: BoundedMap::new(lim),
            opencode_parts: BoundedMap::new(lim),
            claude_blocks: BoundedMap::new(lim),
        })
    }

    fn next_message(&mut self, native: Option<&Value>) -> String {
        self.counter += 1;
        let id = as_str(native);
        self.message = if !id.is_empty() {
            id.to_string()
        } else {
            format!("local:{}", self.counter)
        };
        self.message.clone()
    }

    #[allow(clippy::too_many_arguments)]
    fn emit(
        &mut self,
        key: String,
        kind: NativeEventKind,
        text: Option<String>,
        append: bool,
        complete: Option<bool>,
        message_id: Option<String>,
        turn_id: Option<String>,
        name: Option<String>,
        call_id: Option<String>,
        raw_input: Option<Value>,
        raw_output: Option<Value>,
        error: Option<NativeAgentError>,
        stop_reason: Option<String>,
    ) -> Result<Vec<NativeUpdate>, String> {
        let old = self.values.get(&key).cloned();
        let next_text = if append {
            if old.is_none() {
                self.gap = true;
            }
            let prefix = old
                .as_ref()
                .and_then(|u| u.event.as_ref())
                .and_then(|e| e.text.as_deref())
                .unwrap_or("");
            let chunk = text.as_deref().unwrap_or("");
            let mut combined = String::with_capacity(prefix.len() + chunk.len());
            combined.push_str(prefix);
            combined.push_str(chunk);
            Some(combined)
        } else {
            text
        };

        if let Some(ref t) = next_text {
            if t.len() > MAX_LIVE_TEXT_BYTES {
                return Err("live message exceeds text limit".to_string());
            }
        }

        let seq = if let Some(prev_seq) = old.as_ref().and_then(|u| u.event.as_ref()).map(|e| e.seq)
        {
            prev_seq
        } else {
            self.seq += 1;
            self.seq
        };

        let event = NativeEvent {
            seq,
            kind,
            message_id,
            turn_id,
            text: next_text,
            name,
            call_id,
            raw_input,
            raw_output,
            error,
            stop_reason,
        };
        let update = NativeUpdate {
            key: key.clone(),
            event: Some(event),
            complete,
            operation: NativeOperation::Upsert,
        };
        if old.as_ref() == Some(&update) {
            return Ok(Vec::new());
        }
        self.values.insert(key, update.clone());
        Ok(vec![update])
    }

    fn finish(
        &mut self,
        mut status: NativeOutcomeStatus,
        error: Option<&Value>,
        turn_id: Option<String>,
        key: Option<String>,
    ) -> Result<Vec<NativeUpdate>, String> {
        let failure = error_message_from(error).map(|message| NativeAgentError {
            kind: "provider".to_string(),
            message,
            scope: "turn".to_string(),
        });
        if failure.is_some() {
            status = NativeOutcomeStatus::Aborted;
        }
        self.outcome = NativeOutcome {
            status,
            error: failure.clone(),
        };
        let stop_reason = match status {
            NativeOutcomeStatus::Done => "done",
            NativeOutcomeStatus::Pending => "pending",
            NativeOutcomeStatus::Aborted => "aborted",
            NativeOutcomeStatus::Unknown => "unknown",
        };
        let suffix = key
            .or_else(|| turn_id.clone())
            .unwrap_or_else(|| self.counter.to_string());
        self.emit(
            format!("terminal:{suffix}"),
            NativeEventKind::Lifecycle,
            None,
            false,
            Some(true),
            None,
            turn_id,
            None,
            None,
            None,
            None,
            failure,
            Some(stop_reason.to_string()),
        )
    }

    /// Normalize one raw live event JSON object for this session.
    pub fn normalize(&mut self, raw: &Value) -> Result<Vec<NativeUpdate>, String> {
        let Some(raw_obj) = raw.as_object() else {
            return Ok(Vec::new());
        };
        // All-server OpenCode feeds wrap events inside `payload` when `directory` is present.
        let event_obj = if self.runtime == "opencode" && raw_obj.contains_key("directory") {
            match as_obj(raw_obj.get("payload")) {
                Some(p) => p,
                None => return Ok(Vec::new()),
            }
        } else {
            raw_obj
        };

        let params = as_obj(event_obj.get("params"));
        let data = as_obj(event_obj.get("data")).or_else(|| as_obj(event_obj.get("properties")));
        let scope = as_non_empty_string(event_obj.get("session_id"))
            .or_else(|| as_non_empty_string(event_obj.get("sessionID")))
            .or_else(|| params.and_then(|p| as_non_empty_string(p.get("sessionId"))))
            .or_else(|| params.and_then(|p| as_non_empty_string(p.get("threadId"))))
            .or_else(|| data.and_then(|d| as_non_empty_string(d.get("sessionID"))))
            .or_else(|| data.and_then(|d| as_non_empty_string(d.get("session_id"))));
        if let Some(sc) = scope {
            if sc != self.session_id {
                return Ok(Vec::new());
            }
        }

        let event_id = if self.runtime == "opencode" {
            as_non_empty_string(event_obj.get("id"))
        } else {
            as_non_empty_string(event_obj.get("uuid"))
        };
        if let Some(eid) = event_id {
            if self.seen.contains_key(&eid) {
                return Ok(Vec::new());
            }
            self.seen.insert(eid, ());
        }

        // Standard ACP v1 notifications normalize uniformly across all runtimes.
        if matches!(
            as_str(event_obj.get("method")),
            "session/update" | "acp/turn_completed" | "acp/error"
        ) {
            return self.normalize_acp(event_obj);
        }

        match self.runtime.as_str() {
            "codex" => self.normalize_codex(event_obj),
            "opencode" => self.normalize_opencode(event_obj),
            "claude" => self.normalize_claude(event_obj),
            "pi" => self.normalize_pi(event_obj),
            "cursor" => self.normalize_cursor(event_obj),
            _ => Ok(Vec::new()),
        }
    }

    fn normalize_acp(&mut self, raw: &Map<String, Value>) -> Result<Vec<NativeUpdate>, String> {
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

    fn normalize_codex(&mut self, raw: &Map<String, Value>) -> Result<Vec<NativeUpdate>, String> {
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

    fn normalize_opencode(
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

    fn normalize_claude(&mut self, raw: &Map<String, Value>) -> Result<Vec<NativeUpdate>, String> {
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

    fn normalize_pi(&mut self, raw: &Map<String, Value>) -> Result<Vec<NativeUpdate>, String> {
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

    fn normalize_cursor(&mut self, raw: &Map<String, Value>) -> Result<Vec<NativeUpdate>, String> {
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn codex_streams_deltas_replaces_on_completed_and_finishes_turn() {
        let mut norm = NativeEventNormalizer::new("codex", "thread-1").unwrap();

        let u1 = norm
            .normalize(&json!({
                "method": "item/agentMessage/delta",
                "params": { "threadId": "thread-1", "turnId": "turn-1", "itemId": "msg-1", "delta": "Hello " }
            }))
            .unwrap();
        assert_eq!(u1.len(), 1);
        assert_eq!(u1[0].key, "msg-1");
        assert_eq!(u1[0].complete, Some(false));
        assert_eq!(
            u1[0].event.as_ref().unwrap().text.as_deref(),
            Some("Hello ")
        );

        let u2 = norm
            .normalize(&json!({
                "method": "item/agentMessage/delta",
                "params": { "threadId": "thread-1", "turnId": "turn-1", "itemId": "msg-1", "delta": "world!" }
            }))
            .unwrap();
        assert_eq!(
            u2[0].event.as_ref().unwrap().text.as_deref(),
            Some("Hello world!")
        );

        let u3 = norm
            .normalize(&json!({
                "method": "item/completed",
                "params": {
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "item": { "id": "msg-1", "type": "agentMessage", "text": "Hello world!" }
                }
            }))
            .unwrap();
        assert_eq!(u3.len(), 1);
        assert_eq!(u3[0].complete, Some(true));
        assert_eq!(
            u3[0].event.as_ref().unwrap().text.as_deref(),
            Some("Hello world!")
        );

        let u4 = norm
            .normalize(&json!({
                "method": "turn/completed",
                "params": { "threadId": "thread-1", "turn": { "id": "turn-1", "status": "completed" } }
            }))
            .unwrap();
        assert_eq!(u4.len(), 1);
        assert_eq!(
            u4[0].event.as_ref().unwrap().kind,
            NativeEventKind::Lifecycle
        );
        assert_eq!(norm.outcome.status, NativeOutcomeStatus::Done);
    }

    #[test]
    fn codex_ignores_foreign_thread_and_handles_error() {
        let mut norm = NativeEventNormalizer::new("codex", "thread-1").unwrap();
        let foreign = norm
            .normalize(&json!({
                "method": "item/agentMessage/delta",
                "params": { "threadId": "thread-other", "itemId": "msg-1", "delta": "leak" }
            }))
            .unwrap();
        assert!(foreign.is_empty());

        let err = norm
            .normalize(&json!({
                "method": "error",
                "params": { "threadId": "thread-1", "turnId": "t-1", "error": { "message": "boom" } }
            }))
            .unwrap();
        assert_eq!(err.len(), 1);
        assert_eq!(norm.outcome.status, NativeOutcomeStatus::Aborted);
        assert_eq!(norm.outcome.error.as_ref().unwrap().message, "boom");
    }

    #[test]
    fn opencode_v2_session_text_delta_and_ended() {
        let mut norm = NativeEventNormalizer::new("opencode", "ses_123").unwrap();

        let u1 = norm
            .normalize(&json!({
                "id": "evt_1",
                "type": "session.text.delta",
                "data": { "sessionID": "ses_123", "assistantMessageID": "msg_1", "ordinal": 0, "delta": "Hi " }
            }))
            .unwrap();
        assert_eq!(u1.len(), 1);
        assert_eq!(u1[0].event.as_ref().unwrap().text.as_deref(), Some("Hi "));
        assert_eq!(u1[0].complete, Some(false));

        // Duplicate event id is ignored.
        let dup = norm
            .normalize(&json!({
                "id": "evt_1",
                "type": "session.text.delta",
                "data": { "sessionID": "ses_123", "assistantMessageID": "msg_1", "ordinal": 0, "delta": "Hi " }
            }))
            .unwrap();
        assert!(dup.is_empty());

        let u2 = norm
            .normalize(&json!({
                "id": "evt_2",
                "type": "session.text.ended",
                "data": { "sessionID": "ses_123", "assistantMessageID": "msg_1", "ordinal": 0, "text": "Hi there!" }
            }))
            .unwrap();
        assert_eq!(u2.len(), 1);
        assert_eq!(
            u2[0].event.as_ref().unwrap().text.as_deref(),
            Some("Hi there!")
        );
        assert_eq!(u2[0].complete, Some(true));

        let u3 = norm
            .normalize(&json!({
                "id": "evt_3",
                "type": "session.execution.succeeded",
                "data": { "sessionID": "ses_123" }
            }))
            .unwrap();
        assert_eq!(u3.len(), 1);
        assert_eq!(norm.outcome.status, NativeOutcomeStatus::Done);
    }

    #[test]
    fn opencode_message_part_updated_and_delta_with_directory_envelope() {
        let mut norm = NativeEventNormalizer::new("opencode", "ses_abc").unwrap();

        let _ = norm
            .normalize(&json!({
                "directory": "/tmp/proj",
                "payload": {
                    "type": "message.updated",
                    "properties": { "info": { "id": "m1", "sessionID": "ses_abc", "role": "assistant" } }
                }
            }))
            .unwrap();

        let u1 = norm
            .normalize(&json!({
                "directory": "/tmp/proj",
                "payload": {
                    "type": "message.part.updated",
                    "properties": { "part": { "id": "p1", "sessionID": "ses_abc", "messageID": "m1", "type": "text", "text": "Hello" } }
                }
            }))
            .unwrap();
        assert_eq!(u1[0].event.as_ref().unwrap().text.as_deref(), Some("Hello"));

        let u2 = norm
            .normalize(&json!({
                "type": "message.part.delta",
                "properties": { "sessionID": "ses_abc", "messageID": "m1", "partID": "p1", "field": "text", "delta": " world" }
            }))
            .unwrap();
        assert_eq!(
            u2[0].event.as_ref().unwrap().text.as_deref(),
            Some("Hello world")
        );

        let u3 = norm
            .normalize(&json!({
                "type": "session.status",
                "properties": { "sessionID": "ses_abc", "status": { "type": "idle" } }
            }))
            .unwrap();
        assert_eq!(u3.len(), 1);
        assert_eq!(norm.outcome.status, NativeOutcomeStatus::Done);
    }

    #[test]
    fn acp_v1_normalizes_uniformly_across_antigravity_and_other_runtimes() {
        let mut norm = NativeEventNormalizer::new("antigravity", "conv-1").unwrap();

        // Foreign sessionId is filtered out.
        let foreign = norm
            .normalize(&json!({
                "method": "session/update",
                "params": {
                    "sessionId": "conv-other",
                    "turnId": "t1",
                    "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "nope" } }
                }
            }))
            .unwrap();
        assert!(foreign.is_empty());

        let u1 = norm
            .normalize(&json!({
                "method": "session/update",
                "params": {
                    "sessionId": "conv-1",
                    "turnId": "t1",
                    "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "Hello " } }
                }
            }))
            .unwrap();
        assert_eq!(u1.len(), 1);
        assert_eq!(u1[0].key, "acp:t1:text");
        assert_eq!(
            u1[0].event.as_ref().unwrap().text.as_deref(),
            Some("Hello ")
        );

        let u2 = norm
            .normalize(&json!({
                "method": "session/update",
                "params": {
                    "sessionId": "conv-1",
                    "turnId": "t1",
                    "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "ACP!" } }
                }
            }))
            .unwrap();
        assert_eq!(
            u2[0].event.as_ref().unwrap().text.as_deref(),
            Some("Hello ACP!")
        );

        let done = norm
            .normalize(&json!({
                "method": "acp/turn_completed",
                "params": { "sessionId": "conv-1", "turnId": "t1", "stopReason": "end_turn" }
            }))
            .unwrap();
        assert_eq!(done.len(), 2);
        assert_eq!(done[0].complete, Some(true));
        assert_eq!(
            done[1].event.as_ref().unwrap().kind,
            NativeEventKind::Lifecycle
        );
        assert_eq!(norm.outcome.status, NativeOutcomeStatus::Done);
    }

    #[test]
    fn rejects_unsupported_runtime() {
        assert!(NativeEventNormalizer::new("unknown_rt", "s1").is_err());
    }
}
