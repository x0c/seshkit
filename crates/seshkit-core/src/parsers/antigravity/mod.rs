//! Antigravity (`agy` / Antigravity IDE) parser over `brain/<cid>/.system_generated/logs/transcript*.jsonl`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use rayon::prelude::*;
use serde_json::Value;

use crate::envelope::ApiError;
use crate::errors::terminal_error_evidence;
use crate::models::{
    clip_chars, completion_id_for, display_cwd, effective_session_time, normalize_last_msg_role,
    ConversationMessage, SessionInfo, EXCERPT_LIMIT, STATUS_ABORTED, STATUS_DONE, STATUS_NONE,
    STATUS_PENDING,
};
use crate::parsers::cache::{finalize_session, fnv1a_bytes, CacheWrite, SessionMetaCache};
use crate::parsers::{
    file_mtime_and_size, open_sqlite_ro_low_io, parse_json_timestamp, sqlite_file_sig,
    RuntimeParser, ScanOptions, SqliteFileSig,
};
use crate::timeutil::format_message_time;

pub const ROOT_NAMES: &[&str] = &[
    ".gemini/antigravity",
    ".gemini/antigravity-cli",
    ".gemini/antigravity-ide",
    ".gemini/antigravity-backup",
    ".gemini/antigravity-acp",
    ".config/antigravity",
];

const SIDE_QUESTION_TRAJECTORY_TYPE: i64 = 22;

const TOOL_RESULT_TYPES: &[&str] = &[
    "RUN_COMMAND",
    "VIEW_FILE",
    "LIST_DIRECTORY",
    "CODE_ACTION",
    "SEARCH_WEB",
    "GREP_SEARCH",
    "GENERIC",
];

const NON_TOOL_TYPES: &[&str] = &[
    "PLANNER_RESPONSE",
    "USER_INPUT",
    "CHECKPOINT",
    "SYSTEM_MESSAGE",
    "ERROR_MESSAGE",
];

const ABORT_STATUSES: &[&str] = &["ERROR", "CANCELED", "CANCELLED"];
const CLOSED_TOOL_STATUSES: &[&str] = &["DONE", "ERROR", "INVALID"];
const TERMINAL_TASK_STATUSES: &[&str] = &[
    "DONE",
    "COMPLETED",
    "CANCELLED",
    "CANCELED",
    "ERROR",
    "FAILED",
    "STOPPED",
];

const ASYNC_SUBAGENT_PHRASES: &[&str] = &[
    "running in the background",
    "running asynchronously",
    "background task",
    "will be notified",
    "launched in the background",
    "created the following subagent",
];

mod discovery;
mod normalize;
mod summary;
mod tracker;

pub use discovery::{conv_id_and_root, cwd_from_workspace_uris, discover};
pub(crate) use normalize::{
    extract_error_text, extract_planner_text, is_human_user_row, unwrap_user_request,
    unwrap_user_request_with_media,
};
pub use summary::{
    decode_raw_summary_activity, read_summary_meta, SummaryActivityDetail, SummaryMeta,
};
pub use tracker::{merge_turn_errors, AntigravityTurnTracker};

use summary::{
    is_side_question_db, load_summary_table, read_summary_title, summary_entry_fingerprint,
    SummaryEntry,
};

pub struct AntigravityParser;

fn antigravity_cache_stamp(
    path: &Path,
    mtime: f64,
    size: u64,
    summary_entry: Option<&SummaryEntry>,
) -> (i64, i64) {
    let mut extra_mtime: u64 = 0;
    let mut extra_size: u64 = size;
    if let Some((cid, Some(root))) = conv_id_and_root(path) {
        let conv_db = root.join("conversations").join(format!("{cid}.db"));
        if let Some(sig) = sqlite_file_sig(&conv_db) {
            extra_mtime ^= (sig.db_mtime_ns as u64).rotate_left(7);
            extra_mtime ^= (sig.wal_mtime_ns as u64).rotate_left(19);
            extra_size = extra_size
                .saturating_add(sig.db_len)
                .saturating_add(sig.wal_len);
        }
    }
    let sum_fp = summary_entry_fingerprint(summary_entry);
    let stamp_a = fnv1a_bytes(&[
        &mtime.to_bits().to_le_bytes(),
        &extra_mtime.to_le_bytes(),
        &sum_fp,
    ]);
    (stamp_a, extra_size as i64)
}

fn parse_transcript_raw(
    path: &Path,
    file_mtime: f64,
    size_bytes: u64,
    home: &Path,
    count_loops: bool,
    prefetched_summary: Option<Option<&SummaryEntry>>,
) -> Option<SessionInfo> {
    let (cid, root_opt) = conv_id_and_root(path)?;
    let (summary_opt, native_title) = if let Some(ref root) = root_opt {
        if is_side_question_db(root, &cid) {
            return None;
        }
        match prefetched_summary {
            Some(Some(entry)) => (Some(entry.meta.clone()), entry.title.clone()),
            Some(None) => (Some(SummaryMeta::default()), None),
            None => {
                let meta = read_summary_meta(root, &cid);
                let title = read_summary_title(root, &cid);
                (Some(meta), title)
            }
        }
    } else {
        (None, None)
    };
    if summary_opt.as_ref().is_some_and(|m| m.is_subagent) {
        return None;
    }
    let cwd = summary_opt
        .as_ref()
        .and_then(|m| m.cwd.clone())
        .unwrap_or_default();

    let bytes = std::fs::read(path).ok()?;
    let mut tracker = AntigravityTurnTracker::new();
    let mut first_user = String::new();
    let mut last_user = String::new();
    let mut last_agent = String::new();
    let mut last_real_agent = String::new();
    let mut last_user_pos: isize = -1;
    let mut last_agent_pos: isize = -1;
    let mut event_time: Option<f64> = None;
    let mut tail_error_code: Option<u64> = None;
    let mut explicit_models = crate::models::ModelTracker::default();
    let mut selection_models = crate::models::ModelTracker::default();

    for (idx, entry) in super::antigravity_errors::rows(path, &bytes).enumerate() {
        if !entry.is_object() {
            continue;
        }
        if let Some(m) = entry
            .get("model")
            .or_else(|| entry.get("model_id"))
            .or_else(|| entry.get("modelId"))
            .or_else(|| entry.get("modelName"))
            .and_then(Value::as_str)
        {
            explicit_models.record(m);
        }
        if entry.get("type").and_then(Value::as_str) == Some("USER_INPUT") {
            if let Some(content) = entry.get("content").and_then(Value::as_str) {
                if let Some(sel) = model_name_from_user_input(content) {
                    selection_models.record(&sel);
                }
            }
        }
        if let Some(ts) = parse_json_timestamp(entry.get("timestamp"))
            .or_else(|| parse_json_timestamp(entry.get("created_at")))
        {
            event_time = Some(event_time.map_or(ts, |c| c.max(ts)));
        }

        let pos = idx as isize;
        let lineno = idx + 1;
        tracker.observe(&entry, lineno);
        let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
        if let Some(code) = entry.get("_db_http_status").and_then(Value::as_u64) {
            tail_error_code = Some(code);
        } else if kind == "USER_INPUT" || kind == "PLANNER_RESPONSE" {
            tail_error_code = None;
        }

        if is_human_user_row(&entry) {
            let text = tracker.row_user_text.clone();
            if !text.is_empty() {
                if first_user.is_empty() {
                    first_user = text.clone();
                }
                last_user = text;
                last_user_pos = pos;
                last_agent = last_real_agent.clone();
            }
        } else if kind == "PLANNER_RESPONSE" {
            let text = tracker.row_reply_text.clone();
            if !text.is_empty() {
                last_agent = text.clone();
                last_real_agent = text;
                last_agent_pos = pos;
            }
        } else if let Some(err_txt) = extract_error_text(&entry) {
            last_agent = err_txt;
            last_agent_pos = pos;
        }
    }

    if first_user.is_empty() {
        return None;
    }

    tracker.reconcile_pending_async_with_db(path);
    let status_tag = tracker.status_tag(summary_opt.as_ref(), &last_user);
    if status_tag == STATUS_ABORTED && !tracker.tail_error.is_empty() && last_agent.is_empty() {
        last_agent = tracker.tail_error.clone();
    }

    let anchor = if status_tag == STATUS_DONE {
        let step_part = tracker
            .tail_step_index
            .map(|s| format!("step:{s}"))
            .unwrap_or_else(|| tracker.tail_record.clone());
        format!("antigravity:done:{step_part}")
    } else if status_tag == STATUS_ABORTED {
        if summary_opt.as_ref().is_some_and(|s| s.killed) {
            let lmt = summary_opt
                .as_ref()
                .and_then(|s| s.last_modified_time.as_deref())
                .unwrap_or(&cid);
            format!("antigravity:killed:{lmt}")
        } else {
            let step_part = tracker
                .tail_step_index
                .map(|s| format!("step:{s}"))
                .unwrap_or_else(|| tracker.tail_record.clone());
            format!("antigravity:aborted:{step_part}")
        }
    } else {
        String::new()
    };
    let tail_text = if status_tag == STATUS_ABORTED {
        if !tracker.tail_error.is_empty() {
            tracker.tail_error.as_str()
        } else {
            last_agent.as_str()
        }
    } else {
        tracker.tail_reply.as_str()
    };
    let completion_id = completion_id_for(status_tag, &anchor, tail_text);
    let err_code_str = tail_error_code.map(|c| c.to_string()).unwrap_or_default();
    let err_kind_hint = if summary_opt.as_ref().is_some_and(|s| s.killed) {
        "user_interrupt"
    } else {
        tracker.tail_status.as_str()
    };
    let (terminal_error_kind, terminal_error_retryable) = terminal_error_evidence(
        status_tag,
        "antigravity",
        err_kind_hint,
        &err_code_str,
        tail_text,
    );

    let raw_role = if last_user_pos > last_agent_pos {
        Some("user")
    } else if last_agent_pos > last_user_pos {
        Some("assistant")
    } else {
        None
    };
    let clipped_first = clip_chars(&first_user, EXCERPT_LIMIT);
    let clipped_user = clip_chars(&last_user, EXCERPT_LIMIT);
    let clipped_agent = clip_chars(&last_agent, EXCERPT_LIMIT);
    let last_msg_role = normalize_last_msg_role(raw_role, &clipped_user, &clipped_agent);

    let (mtime, time_source) = effective_session_time(file_mtime, event_time);
    let short_id: String = cid.chars().take(8).collect();
    let fallback_title: String = native_title
        .as_deref()
        .unwrap_or(&first_user)
        .chars()
        .take(60)
        .collect();
    let loop_count = if count_loops {
        crate::loops::antigravity_from_bytes(&bytes).ok().flatten()
    } else {
        None
    };

    Some(SessionInfo {
        source: "antigravity".to_string(),
        id: cid,
        short_id,
        cwd_display: display_cwd(&cwd, home),
        cwd,
        mtime,
        display_time: format_message_time(mtime),
        time_source: time_source.to_string(),
        event_time,
        file_mtime,
        size_bytes,
        size_kb: size_bytes as f64 / 1024.0,
        native_title,
        fallback_title,
        status_tag: status_tag.to_string(),
        live: false,
        pid: None,
        pid_started_at: None,
        first_user_msg: clipped_first,
        last_user_msg: clipped_user,
        last_agent_msg: clipped_agent,
        last_msg_role,
        path: path.to_string_lossy().to_string(),
        loop_count,
        completion_id,
        terminal_error_kind,
        terminal_error_retryable,
        superseded_by: None,
        models: if !explicit_models.is_empty() {
            explicit_models.finish()
        } else {
            selection_models.finish()
        },
    })
}

fn model_name_from_user_input(content: &str) -> Option<String> {
    let open = "<USER_SETTINGS_CHANGE>";
    let pos = content.rfind(open)?;
    let after_open = &content[pos + open.len()..];
    let block = match after_open.find("</USER_SETTINGS_CHANGE>") {
        Some(close) => &after_open[..close],
        None => after_open,
    };
    let setting_pos = block.find("`Model Selection`")?;
    let after_setting = &block[setting_pos + "`Model Selection`".len()..];
    let from_pos = after_setting.find("from")?;
    let after_from = &after_setting[from_pos + "from".len()..];
    let to_pos = after_from.find(" to ")?;
    let raw = after_from[to_pos + " to ".len()..].trim_start();
    let mut cut = raw.len();
    for (idx, ch) in raw.char_indices() {
        if ch == '\n' || ch == '\r' || ch == '<' {
            cut = idx;
            break;
        }
        if ch == '.' {
            let next = raw[idx + 1..].chars().next();
            if next.is_none() || next.is_some_and(|c| c.is_whitespace() || c == '<') {
                cut = idx;
                break;
            }
        }
    }
    let model = raw[..cut].trim().trim_end_matches('.').trim();
    (!model.is_empty()).then(|| model.to_string())
}

impl RuntimeParser for AntigravityParser {
    fn id(&self) -> &'static str {
        "antigravity"
    }

    fn scan_sessions(&self, opts: &ScanOptions) -> Result<Vec<SessionInfo>, String> {
        self.scan_projected(opts, true)
    }

    fn scan_projected(
        &self,
        opts: &ScanOptions,
        loop_count: bool,
    ) -> Result<Vec<SessionInfo>, String> {
        let mut files: Vec<(PathBuf, f64, u64)> = discover(&opts.home, 0.0)
            .into_iter()
            .filter_map(|p| file_mtime_and_size(&p).map(|(m, s)| (p, m, s)))
            .collect();
        files.sort_by(|a, b| b.1.total_cmp(&a.1));

        let scan_cap = opts.limit.saturating_mul(4).max(40);
        let candidates = &files[..files.len().min(scan_cap)];

        let mut summaries_by_root: HashMap<PathBuf, Arc<HashMap<String, SummaryEntry>>> =
            HashMap::new();
        let mut cache = SessionMetaCache::open(&opts.home);
        let mut pending_writes: Vec<CacheWrite> = Vec::new();
        let mut sessions: Vec<SessionInfo> = Vec::new();
        let mut misses: Vec<(&PathBuf, f64, u64, Option<SummaryEntry>)> = Vec::new();

        for entry in candidates {
            let cid_root = conv_id_and_root(&entry.0);
            let summary_entry: Option<SummaryEntry> = cid_root.as_ref().and_then(|(cid, root)| {
                root.as_ref().and_then(|r| {
                    summaries_by_root
                        .entry(r.clone())
                        .or_insert_with(|| load_summary_table(r))
                        .get(cid)
                        .cloned()
                })
            });
            let (stamp_a, stamp_b) =
                antigravity_cache_stamp(&entry.0, entry.1, entry.2, summary_entry.as_ref());
            if let Some(cached) = cache.as_ref().and_then(|c| {
                entry
                    .0
                    .to_str()
                    .and_then(|key| c.get("antigravity", key, stamp_a, stamp_b, loop_count))
            }) {
                if let Some(info) = cached {
                    let title_override = summary_entry.as_ref().map(|e| e.title.clone());
                    if let Some(done) = finalize_session(info, opts, title_override) {
                        sessions.push(done);
                    }
                }
            } else {
                misses.push((&entry.0, entry.1, entry.2, summary_entry));
            }
        }

        let workers = rayon::current_num_threads().clamp(1, 4);
        for chunk in misses.chunks(workers) {
            let parsed: Vec<_> = chunk
                .par_iter()
                .map(|(p, mtime, size, summary_entry)| {
                    let raw = parse_transcript_raw(
                        p,
                        *mtime,
                        *size,
                        &opts.home,
                        loop_count,
                        Some(summary_entry.as_ref()),
                    );
                    (*p, *mtime, *size, summary_entry.as_ref(), raw)
                })
                .collect();
            for (p, mtime, size, summary_entry, raw) in parsed {
                if cache.is_some() {
                    let (stamp_a, stamp_b) = antigravity_cache_stamp(p, mtime, size, summary_entry);
                    let payload = raw
                        .as_ref()
                        .and_then(|info| serde_json::to_string(info).ok());
                    pending_writes.push(CacheWrite {
                        key: p.to_string_lossy().to_string(),
                        stamp_a,
                        stamp_b,
                        is_empty: raw.is_none(),
                        payload,
                    });
                }
                if let Some(done) = raw.and_then(|info| finalize_session(info, opts, None)) {
                    sessions.push(done);
                }
            }
        }
        if let Some(cache) = cache.as_mut() {
            cache.put_batch("antigravity", loop_count, &pending_writes);
        }

        sessions.sort_by(|a, b| b.mtime.total_cmp(&a.mtime));
        sessions.truncate(opts.limit);
        Ok(sessions)
    }

    fn load_history(
        &self,
        _id: &str,
        history_path: &str,
        include_errors: bool,
    ) -> Result<Vec<ConversationMessage>, ApiError> {
        let bytes = std::fs::read(history_path).map_err(|e| {
            ApiError::not_found(format!(
                "cannot read Antigravity transcript {}: {e}",
                history_path
            ))
        })?;
        let mut messages: Vec<ConversationMessage> = Vec::new();
        for entry in super::antigravity_errors::rows(Path::new(history_path), &bytes) {
            if !entry.is_object() {
                continue;
            }
            let ts = parse_json_timestamp(entry.get("timestamp"))
                .or_else(|| parse_json_timestamp(entry.get("created_at")));
            let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
            if is_human_user_row(&entry) {
                let raw = entry.get("content").and_then(Value::as_str).unwrap_or("");
                let text = unwrap_user_request_with_media(raw);
                if !text.is_empty() {
                    messages.push(ConversationMessage {
                        role: "user",
                        text,
                        timestamp: ts,
                    });
                }
            } else if kind == "PLANNER_RESPONSE" {
                let text = extract_planner_text(&entry);
                if !text.is_empty()
                    && messages
                        .last()
                        .is_none_or(|m| m.role != "assistant" || m.text != text)
                {
                    messages.push(ConversationMessage {
                        role: "assistant",
                        text,
                        timestamp: ts,
                    });
                }
            } else if include_errors {
                if let Some(err_txt) = extract_error_text(&entry) {
                    messages.push(ConversationMessage {
                        role: "assistant",
                        text: err_txt,
                        timestamp: ts,
                    });
                }
            }
        }
        Ok(messages)
    }
}
