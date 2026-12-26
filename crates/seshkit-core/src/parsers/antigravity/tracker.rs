use super::*;

/// Public re-export of Antigravity SQLite error-step merger for downstream consumers
/// (e.g. Corral attention) so they never duplicate protobuf/SQLite decoding.
pub fn merge_turn_errors<'a>(
    path: &Path,
    source: impl Iterator<Item = Value> + 'a,
) -> impl Iterator<Item = Value> + 'a {
    crate::parsers::antigravity_errors::merge_iter(path, source)
}

fn is_truthy_flag(val: Option<&Value>) -> bool {
    match val {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().is_some_and(|v| v != 0),
        Some(Value::String(s)) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        _ => false,
    }
}

fn coerce_tool_args(raw: Option<&Value>) -> serde_json::Map<String, Value> {
    match raw {
        Some(Value::Object(map)) => map.clone(),
        Some(Value::String(s)) if !s.trim().is_empty() => serde_json::from_str::<Value>(s)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default(),
        _ => serde_json::Map::new(),
    }
}

fn is_tool_result_row(row: &Value) -> bool {
    let kind = row.get("type").and_then(Value::as_str).unwrap_or("");
    let source = row.get("source").and_then(Value::as_str).unwrap_or("");
    if TOOL_RESULT_TYPES.contains(&kind) {
        return true;
    }
    source == "MODEL" && !NON_TOOL_TYPES.contains(&kind)
}

fn extract_bg_task_id(content: &str) -> Option<String> {
    const NEEDLE: &str = "Tool is running as a background task with task id:";
    let pos = content.find(NEEDLE)?;
    if pos > 0 && content.as_bytes()[pos - 1] != b'\n' {
        return None;
    }
    let rest = content[pos + NEEDLE.len()..].trim_start();
    let tok: String = rest
        .chars()
        .take_while(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | '\\'))
        .collect();
    (!tok.is_empty()).then_some(tok)
}

fn extract_json_id(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut idx = 0usize;
    while let Some(rel) = text[idx..].find('{') {
        let pos = idx + rel;
        let mut de = serde_json::Deserializer::from_str(&text[pos..]).into_iter::<Value>();
        if let Some(Ok(Value::Object(obj))) = de.next() {
            for key in [
                "task_id",
                "taskId",
                "conversation_id",
                "conversationId",
                "agent_id",
                "workflow_id",
                "id",
            ] {
                if let Some(s) = obj
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(s.to_string());
                }
            }
            let consumed = de.byte_offset();
            idx = pos + consumed.max(1);
        } else {
            idx = pos + 1;
        }
        if idx >= bytes.len() {
            break;
        }
    }
    None
}

fn maybe_async_launch_token(
    tool_name: &str,
    content: &str,
    call_id: &str,
    lineno: usize,
    status_upper: &str,
) -> Option<String> {
    if content.contains("Task Description: Cron:") {
        return None;
    }
    let fallback_call = || {
        if !call_id.is_empty() {
            format!("call:{call_id}")
        } else {
            format!("call:{lineno}")
        }
    };
    if status_upper == "RUNNING" {
        if let Some(bg) = extract_bg_task_id(content) {
            return Some(bg);
        }
        return Some(extract_json_id(content).unwrap_or_else(fallback_call));
    }
    if matches!(tool_name, "invoke_subagent" | "run_workflow") && status_upper == "DONE" {
        let stripped = content.trim();
        if stripped.starts_with('{') {
            if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(stripped) {
                let st = obj
                    .get("status")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .unwrap_or_default();
                if matches!(
                    st.as_str(),
                    "running" | "queued" | "started" | "pending" | "async"
                ) {
                    return Some(extract_json_id(content).unwrap_or_else(fallback_call));
                }
            }
        }
        let lower = content.to_ascii_lowercase();
        if ASYNC_SUBAGENT_PHRASES.iter().any(|p| lower.contains(p)) {
            return Some(extract_json_id(content).unwrap_or_else(fallback_call));
        }
    }
    None
}

fn extract_sys_task_done_ids(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    let lower = content.to_ascii_lowercase();
    for needle in ["task id", "with id"] {
        let mut start = 0usize;
        while let Some(rel) = lower[start..].find(needle) {
            let pos = start + rel + needle.len();
            let rest_orig = &content[pos..];
            let trimmed = rest_orig.trim_start();
            if let Some(after_q) = trimmed.strip_prefix('"') {
                if let Some(end_q) = after_q.find('"') {
                    let tok = &after_q[..end_q];
                    let after = after_q[end_q + 1..].trim_start().to_ascii_lowercase();
                    if !tok.is_empty()
                        && (after.starts_with("was cancelled")
                            || after.starts_with("was canceled")
                            || after.starts_with("finished")
                            || after.starts_with("has finished")
                            || after.starts_with("failed")
                            || after.starts_with("has failed")
                            || after.starts_with("stopped")
                            || after.starts_with("has stopped")
                            || after.starts_with("ended")
                            || after.starts_with("has ended")
                            || after.starts_with("completed")
                            || after.starts_with("has completed")
                            || after.starts_with("exited")
                            || after.starts_with("terminated")
                            || after.starts_with("encountered an error"))
                    {
                        out.push(tok.to_string());
                    }
                }
            }
            start = pos;
        }
    }
    out
}

fn extract_sys_senders(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0usize;
    while let Some(rel) = content[start..].find("sender=") {
        let pos = start + rel;
        let boundary_ok = pos == 0 || content.as_bytes()[pos - 1].is_ascii_whitespace();
        let val_start = pos + "sender=".len();
        if boundary_ok {
            let tok: String = content[val_start..]
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != ']')
                .collect();
            if !tok.is_empty() {
                out.push(tok);
            }
        }
        start = val_start;
    }
    out
}

fn extract_cancelled_task_ids(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    let lower = content.to_ascii_lowercase();
    for prefix in ["cannot kill task", "task"] {
        let mut start = 0usize;
        while let Some(rel) = lower[start..].find(prefix) {
            let pos = start + rel + prefix.len();
            let rest_orig = &content[pos..];
            let trimmed = rest_orig.trim_start();
            if let Some(after_q) = trimmed.strip_prefix('"') {
                if let Some(end_q) = after_q.find('"') {
                    let tok = &after_q[..end_q];
                    let after = after_q[end_q + 1..].trim_start().to_ascii_lowercase();
                    if !tok.is_empty()
                        && (after.starts_with(": task is not running")
                            || after.starts_with("cancelled")
                            || after.starts_with("canceled")
                            || after.starts_with("killed")
                            || after.starts_with("stopped"))
                    {
                        out.push(tok.to_string());
                    }
                }
            }
            start = pos;
        }
    }
    // `Task: <id> Status: <STATUS>`
    let mut start = 0usize;
    while let Some(rel) = lower[start..].find("task:") {
        let pos = start + rel + "task:".len();
        let rest = content[pos..].trim_start();
        let mut parts = rest.split_whitespace();
        if let (Some(tok), Some(kw), Some(st)) = (parts.next(), parts.next(), parts.next()) {
            if kw.eq_ignore_ascii_case("status:")
                && TERMINAL_TASK_STATUSES.contains(&st.to_ascii_uppercase().as_str())
            {
                out.push(tok.to_string());
            }
        }
        start = pos;
    }
    out
}

fn extract_wait_cancelled_ids(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    let lower = content.to_ascii_lowercase();
    let mut start = 0usize;
    while let Some(rel) = lower[start..].find("wait cancelled") {
        let pos = start + rel + "wait cancelled".len();
        let rest_orig = content[pos..].trim_start();
        if let Some(inner) = rest_orig.strip_prefix('(') {
            let inner_lower = inner.to_ascii_lowercase();
            if let Some(after_task) = inner_lower.strip_prefix("task ") {
                let offset = "task ".len();
                let tok: String = inner[offset..]
                    .trim_start()
                    .chars()
                    .take_while(|c| !c.is_whitespace() && *c != ')')
                    .collect();
                if !tok.is_empty() && after_task.contains("has already finished") {
                    out.push(tok);
                }
            }
        }
        start = pos;
    }
    out
}

fn has_sys_message_header(content: &str) -> bool {
    content.starts_with("[Message] ") || content.contains("\n[Message] ")
}

fn row_error_text(row: &Value) -> String {
    if let Some(s) = row
        .get("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return s.to_string();
    }
    let st = row
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_uppercase();
    if ABORT_STATUSES.contains(&st.as_str()) {
        if let Some(s) = row
            .get("content")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return s.to_string();
        }
    }
    String::new()
}

/// Ordered turn, tool-call, and async-task finality tracker shared between
/// `seshkit-core` listing and `corral-core` attention signal extraction.
#[derive(Default, Debug, Clone)]
pub struct AntigravityTurnTracker {
    issued_calls: HashSet<String>,
    answered_calls: HashSet<String>,
    pending_by_step: HashMap<i64, String>,
    pending_fifo: Vec<String>,
    call_meta: HashMap<String, (String, serde_json::Map<String, Value>, bool)>,
    pub pending_async: HashMap<String, String>,
    pending_async_created_at: HashMap<String, f64>,
    pending_async_step: HashMap<String, i64>,
    timer_watches: HashMap<String, String>,
    completed_async: HashSet<String>,
    pub tail_type: String,
    pub tail_status: String,
    pub tail_is_tool: bool,
    pub tail_has_tool_calls: bool,
    pub tail_reply: String,
    pub tail_error: String,
    pub tail_has_user_text: bool,
    pub tail_step_index: Option<i64>,
    pub tail_record: String,
    pub row_user_text: String,
    pub row_reply_text: String,
}

impl AntigravityTurnTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open_tool_calls(&self) -> usize {
        self.issued_calls.difference(&self.answered_calls).count()
    }

    /// Returns non-synthetic pending async tokens (excluding `call:...` placeholders).
    pub fn real_pending_async(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .pending_async
            .keys()
            .filter(|tok| !tok.starts_with("call:"))
            .cloned()
            .collect();
        out.sort();
        out
    }

    pub fn has_real_pending_async(&self) -> bool {
        self.pending_async
            .keys()
            .any(|tok| !tok.starts_with("call:"))
    }

    /// Removes pending async tasks whose recorded launch timestamp strictly predates `cutoff_ts`
    /// (for example, orphaned background tasks from a previous exited `agy` process).
    pub fn prune_async_before(&mut self, cutoff_ts: f64) {
        if !(cutoff_ts > 0.0 && cutoff_ts.is_finite()) {
            return;
        }
        let stale: Vec<String> = self
            .pending_async
            .keys()
            .filter(|tok| {
                self.pending_async_created_at
                    .get(*tok)
                    .copied()
                    .is_some_and(|ts| ts > 0.0 && ts < cutoff_ts)
            })
            .cloned()
            .collect();
        for tok in stale {
            self.resolve_async_token(&tok);
        }
    }

    /// Returns non-synthetic pending async tokens launched at or after `min_ts` (or without timestamp).
    pub fn real_pending_async_since(&self, min_ts: Option<f64>) -> Vec<String> {
        let mut out: Vec<String> = self
            .pending_async
            .keys()
            .filter(|tok| {
                !tok.starts_with("call:")
                    && min_ts.is_none_or(|cutoff| {
                        self.pending_async_created_at
                            .get(*tok)
                            .copied()
                            .is_none_or(|ts| ts <= 0.0 || ts >= cutoff)
                    })
            })
            .cloned()
            .collect();
        out.sort();
        out
    }

    pub fn has_real_pending_async_since(&self, min_ts: Option<f64>) -> bool {
        self.pending_async.keys().any(|tok| {
            !tok.starts_with("call:")
                && min_ts.is_none_or(|cutoff| {
                    self.pending_async_created_at
                        .get(tok)
                        .copied()
                        .is_none_or(|ts| ts <= 0.0 || ts >= cutoff)
                })
        })
    }

    /// Reconciles remaining `RUNNING` background-task / timer entries in `pending_async`
    /// against Antigravity's companion SQLite database (`conversations/<cid>.db`).
    ///
    /// When a backgrounded `run_command` or `schedule` step is canceled or finishes in
    /// `conversations/<cid>.db` (`steps.status` in `DONE=3 | INVALID=4 | CLEARED=5 |
    /// CANCELED=6 | ERROR=7 | INTERRUPTED=12`) without `agy` appending a closing
    /// `<SYSTEM_MESSAGE>` to `transcript_full.jsonl`, this resolves the orphaned token
    /// (and any timer watching it). Synchronous `invoke_subagent` / `run_workflow` launches
    /// are excluded because their parent tool-result step is already `DONE` upon spawn.
    pub fn reconcile_pending_async_with_db(&mut self, transcript_path: &Path) {
        if self.pending_async.is_empty() || self.pending_async_step.is_empty() {
            return;
        }
        let Some(db) = crate::parsers::antigravity_errors::companion_path(transcript_path) else {
            return;
        };
        let Ok(conn) = crate::parsers::open_sqlite_ro_low_io(&db, 150) else {
            return;
        };
        let candidates: Vec<(String, i64)> = self
            .pending_async_step
            .iter()
            .map(|(tok, &step)| (tok.clone(), step))
            .collect();
        for (tok, step_idx) in candidates {
            let Ok(step_status) = conn.query_row(
                "SELECT status FROM steps WHERE idx = ?1 LIMIT 1",
                [step_idx],
                |r| r.get::<_, i64>(0),
            ) else {
                continue;
            };
            // CortexStepStatus terminal values:
            // DONE=3, INVALID=4, CLEARED=5, CANCELED=6, ERROR=7, INTERRUPTED=12.
            if matches!(step_status, 3 | 4 | 5 | 6 | 7 | 12) {
                self.resolve_async_token(&tok);
            }
        }
    }

    fn reset_turn(&mut self, clear_async: bool) {
        self.issued_calls.clear();
        self.answered_calls.clear();
        self.pending_by_step.clear();
        self.pending_fifo.clear();
        self.call_meta.clear();
        if clear_async {
            self.pending_async.clear();
            self.pending_async_created_at.clear();
            self.pending_async_step.clear();
            self.timer_watches.clear();
            self.completed_async.clear();
        }
    }

    fn resolve_async_token(&mut self, token: &str) {
        let tok = token.trim();
        if tok.is_empty() {
            return;
        }
        self.pending_async.remove(tok);
        self.pending_async_created_at.remove(tok);
        self.pending_async_step.remove(tok);
        self.timer_watches.remove(tok);
        self.completed_async.insert(tok.to_string());
        let expired: Vec<String> = self
            .timer_watches
            .iter()
            .filter(|(_, watch)| watch.as_str() == tok)
            .map(|(tid, _)| tid.clone())
            .collect();
        for tid in expired {
            self.pending_async.remove(&tid);
            self.pending_async_created_at.remove(&tid);
            self.pending_async_step.remove(&tid);
            self.timer_watches.remove(&tid);
            self.completed_async.insert(tid);
        }
    }

    fn clear_async_kinds(&mut self, kinds: &[&str]) {
        let victims: Vec<String> = self
            .pending_async
            .iter()
            .filter(|(_, k)| kinds.contains(&k.as_str()))
            .map(|(tok, _)| tok.clone())
            .collect();
        for tok in victims {
            self.resolve_async_token(&tok);
        }
    }

    fn match_pending_call(&mut self, row_step: Option<i64>) -> String {
        if let Some(step) = row_step {
            if let Some(call_id) = self.pending_by_step.remove(&step) {
                if let Some(pos) = self.pending_fifo.iter().position(|c| c == &call_id) {
                    self.pending_fifo.remove(pos);
                }
                return call_id;
            }
        }
        if !self.pending_fifo.is_empty() {
            let call_id = self.pending_fifo.remove(0);
            self.pending_by_step.retain(|_, v| v != &call_id);
            return call_id;
        }
        String::new()
    }

    fn apply_tool_result_cancellations(
        &mut self,
        tool_name: &str,
        tool_args: &serde_json::Map<String, Value>,
        content_str: &str,
        status_upper: &str,
    ) {
        if matches!(tool_name, "manage_task" | "manage_subagents" | "") {
            for tok in extract_cancelled_task_ids(content_str) {
                self.resolve_async_token(&tok);
            }
        }
        if matches!(tool_name, "schedule" | "") {
            for tok in extract_wait_cancelled_ids(content_str) {
                self.resolve_async_token(&tok);
            }
        }
        if matches!(tool_name, "manage_task" | "")
            && content_str.contains("No background tasks are currently running.")
        {
            self.clear_async_kinds(&["bg_task", "timer"]);
        }
        let action = tool_args
            .get("Action")
            .or_else(|| tool_args.get("action"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if tool_name == "manage_task" && status_upper == "DONE" {
            if action == "kill_all" {
                self.clear_async_kinds(&["bg_task", "timer"]);
            } else if matches!(action.as_str(), "kill" | "cancel") {
                if let Some(tid) = tool_args
                    .get("TaskId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    self.resolve_async_token(tid);
                }
            }
        } else if tool_name == "manage_subagents" && status_upper == "DONE" {
            if action == "kill_all" {
                self.clear_async_kinds(&["invoke_subagent"]);
            } else if matches!(action.as_str(), "kill" | "cancel") {
                for key in [
                    "id",
                    "agent_id",
                    "conversation_id",
                    "conversationId",
                    "TaskId",
                ] {
                    if let Some(val) = tool_args
                        .get(key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        self.resolve_async_token(val);
                    }
                }
                if let Some(arr) = tool_args.get("ConversationIds").and_then(Value::as_array) {
                    for item in arr {
                        if let Some(val) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                            self.resolve_async_token(val);
                        }
                    }
                }
            }
        }
    }

    pub fn observe(&mut self, row: &Value, lineno: usize) {
        self.row_user_text.clear();
        self.row_reply_text.clear();
        if !row.is_object() {
            return;
        }
        let kind = row.get("type").and_then(Value::as_str).unwrap_or("");
        if kind.is_empty() {
            return;
        }
        let source = row
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        let status_upper = row
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        let row_error = row_error_text(row);
        let step_val = row.get("step_index").and_then(Value::as_i64);
        let record = if let Some(db_rec) = row.get("_db_error_record").and_then(Value::as_str) {
            db_rec.to_string()
        } else if lineno > 0 {
            format!("line:{lineno}")
        } else {
            String::new()
        };

        if kind == "USER_INPUT" {
            let raw_content = row.get("content").and_then(Value::as_str).unwrap_or("");
            let text = unwrap_user_request(raw_content);
            let user_text = if !text.is_empty() && text != "None" {
                text
            } else {
                String::new()
            };
            let has_media = row
                .get("media")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            let has_user_payload = !user_text.is_empty() || has_media;
            let is_human = source != "SYSTEM";
            let is_abort = ABORT_STATUSES.contains(&status_upper.as_str());
            if is_human && (has_user_payload || is_abort) {
                self.reset_turn(is_abort);
            }
            if !has_user_payload && !is_abort {
                return;
            }
            self.row_user_text = user_text;
            self.tail_type = kind.to_string();
            self.tail_status = status_upper;
            self.tail_is_tool = false;
            self.tail_has_tool_calls = false;
            self.tail_reply.clear();
            self.tail_error = row_error;
            self.tail_has_user_text = has_user_payload;
            self.tail_step_index = step_val;
            self.tail_record = record;
            return;
        }

        if kind == "PLANNER_RESPONSE" {
            let raw_reply = extract_planner_text(row);
            let content_text = if raw_reply == "None" {
                String::new()
            } else {
                raw_reply
            };
            let valid_calls: Vec<&serde_json::Map<String, Value>> = row
                .get("tool_calls")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_object).collect())
                .unwrap_or_default();
            let has_media = row
                .get("media")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            let reply = if content_text.is_empty() && has_media && valid_calls.is_empty() {
                "[media]".to_string()
            } else {
                content_text
            };
            // A subsequent PLANNER_RESPONSE proves the planner loop moved past any synchronous
            // tool calls from an earlier step (e.g. a dropped/errored intermediate step without
            // a JSONL tool-result row). Backgrounded tasks live in `pending_async` and remain open.
            for stale in self.pending_fifo.drain(..) {
                self.answered_calls.insert(stale);
            }
            self.pending_by_step.clear();
            for (index, call) in valid_calls.iter().enumerate() {
                let step_label = step_val
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| index.to_string());
                let mut call_id = format!("{step_label}-{index}");
                if self.issued_calls.contains(&call_id) {
                    let suffix = if lineno > 0 {
                        lineno
                    } else {
                        self.issued_calls.len()
                    };
                    call_id = format!("{call_id}:{suffix}");
                }
                self.issued_calls.insert(call_id.clone());
                self.pending_fifo.push(call_id.clone());
                if let Some(sv) = step_val {
                    self.pending_by_step
                        .insert(sv + 1 + index as i64, call_id.clone());
                }
                let tool_name = call
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let tool_args = coerce_tool_args(call.get("args"));
                let is_daemon = is_truthy_flag(tool_args.get("IsDaemon"));
                self.call_meta
                    .insert(call_id, (tool_name, tool_args, is_daemon));
            }
            self.row_reply_text = reply.clone();
            self.tail_type = kind.to_string();
            self.tail_status = status_upper;
            self.tail_is_tool = false;
            self.tail_has_tool_calls = !valid_calls.is_empty();
            self.tail_reply = reply;
            self.tail_error = row_error;
            self.tail_has_user_text = false;
            self.tail_step_index = step_val;
            self.tail_record = record;
            return;
        }

        if is_tool_result_row(row) {
            let call_id = self.match_pending_call(step_val);
            let (tool_name, tool_args, is_daemon) = self
                .call_meta
                .get(&call_id)
                .cloned()
                .unwrap_or_else(|| (String::new(), serde_json::Map::new(), false));
            let content_str = row.get("content").and_then(Value::as_str).unwrap_or("");
            let has_bg_match =
                status_upper == "RUNNING" && extract_bg_task_id(content_str).is_some();
            if !call_id.is_empty()
                && (CLOSED_TOOL_STATUSES.contains(&status_upper.as_str()) || has_bg_match)
            {
                self.answered_calls.insert(call_id.clone());
            }
            if !is_daemon {
                if let Some(async_token) = maybe_async_launch_token(
                    &tool_name,
                    content_str,
                    &call_id,
                    lineno,
                    &status_upper,
                ) {
                    let watch = tool_args
                        .get("TimerCondition")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if !watch.is_empty()
                        && !watch.eq_ignore_ascii_case("never")
                        && self.completed_async.contains(watch)
                    {
                        self.completed_async.insert(async_token);
                    } else {
                        let async_kind = if tool_name == "schedule" {
                            "timer"
                        } else if matches!(tool_name.as_str(), "invoke_subagent" | "run_workflow") {
                            tool_name.as_str()
                        } else {
                            "bg_task"
                        };
                        if let Some(ts) = parse_json_timestamp(
                            row.get("created_at").or_else(|| row.get("timestamp")),
                        ) {
                            if ts > 0.0 && ts.is_finite() {
                                self.pending_async_created_at
                                    .insert(async_token.clone(), ts);
                            }
                        }
                        self.pending_async
                            .insert(async_token.clone(), async_kind.to_string());
                        if status_upper == "RUNNING" {
                            if let Some(sv) = step_val.or_else(|| {
                                async_token
                                    .rsplit_once("/task-")
                                    .and_then(|(_, n)| n.parse::<i64>().ok())
                            }) {
                                self.pending_async_step.insert(async_token.clone(), sv);
                            }
                        }
                        if !watch.is_empty() && !watch.eq_ignore_ascii_case("never") {
                            self.timer_watches.insert(async_token, watch.to_string());
                        }
                    }
                }
            }
            self.apply_tool_result_cancellations(
                &tool_name,
                &tool_args,
                content_str,
                &status_upper,
            );
            self.tail_type = kind.to_string();
            self.tail_status = status_upper;
            self.tail_is_tool = true;
            self.tail_has_tool_calls = false;
            self.tail_reply.clear();
            self.tail_error = row_error;
            self.tail_has_user_text = false;
            self.tail_step_index = step_val;
            self.tail_record = record;
            return;
        }

        if kind == "SYSTEM_MESSAGE" {
            let content_str = row.get("content").and_then(Value::as_str).unwrap_or("");
            for tok in extract_sys_task_done_ids(content_str) {
                self.resolve_async_token(&tok);
            }
            for sender in extract_sys_senders(content_str) {
                let matches_pending = self.pending_async.contains_key(&sender)
                    || self.timer_watches.values().any(|w| w == &sender);
                if matches_pending {
                    self.resolve_async_token(&sender);
                }
            }
            if has_sys_message_header(content_str) {
                let any_timers: Vec<String> = self
                    .timer_watches
                    .iter()
                    .filter(|(_, w)| w.eq_ignore_ascii_case("any"))
                    .map(|(tid, _)| tid.clone())
                    .collect();
                for tid in any_timers {
                    self.resolve_async_token(&tid);
                }
            }
            self.tail_type = kind.to_string();
            self.tail_status = status_upper;
            self.tail_is_tool = false;
            self.tail_has_tool_calls = false;
            self.tail_reply.clear();
            self.tail_error = row_error;
            self.tail_has_user_text = false;
            self.tail_step_index = step_val;
            self.tail_record = record;
            return;
        }

        self.tail_type = kind.to_string();
        self.tail_status = status_upper;
        self.tail_is_tool = false;
        self.tail_has_tool_calls = false;
        self.tail_reply.clear();
        self.tail_error = row_error;
        self.tail_has_user_text = false;
        self.tail_step_index = step_val;
        self.tail_record = record;
    }

    pub fn status_tag(&self, summary: Option<&SummaryMeta>, last_user: &str) -> &'static str {
        if let Some(s) = summary {
            if s.killed {
                return STATUS_ABORTED;
            }
            if s.is_active() {
                return STATUS_PENDING;
            }
        }
        if self.tail_type == "ERROR_MESSAGE"
            || (!self.tail_is_tool && ABORT_STATUSES.contains(&self.tail_status.as_str()))
        {
            return STATUS_ABORTED;
        }
        if self.tail_status == "RUNNING"
            || self.tail_is_tool
            || self.tail_type == "SYSTEM_MESSAGE"
            || self.tail_has_tool_calls
            || self.open_tool_calls() > 0
            || !self.pending_async.is_empty()
        {
            return STATUS_PENDING;
        }
        if self.tail_type == "PLANNER_RESPONSE"
            && self.tail_status == "DONE"
            && !self.tail_has_tool_calls
            && self.open_tool_calls() == 0
            && self.pending_async.is_empty()
            && !self.tail_reply.trim().is_empty()
        {
            return STATUS_DONE;
        }
        if self.tail_type == "USER_INPUT" && !last_user.trim().is_empty() {
            return STATUS_PENDING;
        }
        STATUS_NONE
    }
}
