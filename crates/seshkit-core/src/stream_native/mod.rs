//! Native live-event interpretation, separate from persisted-history parsers.
//!
//! Only emitted content is projected. Final snapshots replace, never append to,
//! partial values. Missing replay/offset information is not invented.

use std::collections::{HashMap, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

mod acp_codex;
mod claude_pi_cursor;
mod opencode;
#[cfg(test)]
mod tests;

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
}
