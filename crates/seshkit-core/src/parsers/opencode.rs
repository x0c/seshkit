//! OpenCode parser (SQLite `opencode.db`: v1 `session`/`message`/`part` and v2 `session_v2`/`session_message`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde_json::Value;

use crate::envelope::ApiError;
use crate::errors::terminal_error_evidence;
use crate::models::{
    clip_chars, completion_id_for, display_cwd, normalize_last_msg_role, ConversationMessage,
    SessionInfo, EXCERPT_LIMIT, STATUS_ABORTED, STATUS_DONE, STATUS_NONE, STATUS_PENDING,
};
use crate::parsers::cache::{finalize_session, fnv1a_bytes, CacheWrite, SessionMetaCache};
use crate::parsers::{cwd_exists, RuntimeParser, ScanOptions};
use crate::timeutil::format_message_time;

pub(crate) mod history;

pub struct OpenCodeParser;

fn record_opencode_row_model(models: &mut crate::models::ModelTracker, row: &Value) {
    let top_provider = row.get("providerID").and_then(Value::as_str);
    let top_model = row.get("modelID").and_then(Value::as_str);
    if top_model.is_some() {
        models.record_with_provider(top_provider, top_model);
    }
    if let Some(nested) = row.get("model").and_then(Value::as_object) {
        let nested_provider = nested
            .get("providerID")
            .and_then(Value::as_str)
            .or(top_provider);
        let nested_model = nested
            .get("modelID")
            .or_else(|| nested.get("id"))
            .and_then(Value::as_str);
        if nested_model.is_some() {
            models.record_with_provider(nested_provider, nested_model);
        }
    }
}

/// `<data>/opencode/opencode.db` with `<data>` = `XDG_DATA_HOME` or
/// `~/.local/share` on every OS, plus channel databases `opencode-<channel>.db`
/// beside it. `OPENCODE_DB` names the file (relative to the data dir) or an
/// absolute path; `:memory:` means no file. The legacy `OPENCODE_DATA_DIR`
/// (comma separated directories) is also honored.
pub fn db_paths(home: &Path) -> Vec<PathBuf> {
    let base = std::env::var("XDG_DATA_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local").join("share"));
    let mut dirs = vec![base.join("opencode")];
    if let Ok(v) = std::env::var("OPENCODE_DATA_DIR") {
        dirs.extend(
            v.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
        );
    }
    let mut out: Vec<PathBuf> = Vec::new();
    match std::env::var("OPENCODE_DB")
        .ok()
        .filter(|v| !v.trim().is_empty())
    {
        Some(v) if v == ":memory:" => {}
        Some(v) => {
            let p = PathBuf::from(&v);
            out.push(if p.is_absolute() { p } else { dirs[0].join(p) });
        }
        None => {
            for dir in &dirs {
                let Ok(entries) = std::fs::read_dir(dir) else {
                    continue;
                };
                for e in entries.flatten() {
                    let name = e.file_name();
                    let name = name.to_string_lossy();
                    if name == "opencode.db"
                        || (name.starts_with("opencode-") && name.ends_with(".db"))
                    {
                        out.push(e.path());
                    }
                }
            }
        }
    }
    out.retain(|p| p.is_file());
    out.sort();
    out.dedup();
    out
}

pub fn connect_ro(path: &Path) -> Result<Connection, String> {
    crate::parsers::open_sqlite_ro_low_io(path, 500)
}

pub fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1 LIMIT 1",
        [name],
        |_| Ok(()),
    )
    .is_ok()
}

/// Detected OpenCode SQLite table layout across v1 (`session`/`message`) and v2 (`session_v2`/`session_message`).
#[derive(Debug, Clone, Copy, Default)]
pub struct OpenCodeSchema {
    pub has_v1_session: bool,
    pub has_v2_session: bool,
    pub has_v1_message: bool,
    pub has_v2_message: bool,
}

pub fn inspect_schema(conn: &Connection) -> rusqlite::Result<OpenCodeSchema> {
    let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type='table'")?;
    let mut schema = OpenCodeSchema::default();
    let names = stmt.query_map([], |r| r.get::<_, String>(0))?;
    for name in names.flatten() {
        match name.as_str() {
            "session" => schema.has_v1_session = true,
            "session_v2" => schema.has_v2_session = true,
            "message" => schema.has_v1_message = true,
            "session_message" => schema.has_v2_message = true,
            _ => {}
        }
    }
    Ok(schema)
}

pub(crate) fn error_text_from_value(val: &Value) -> Option<String> {
    let err = val.get("error")?;
    if err.is_null() {
        return None;
    }
    if let Some(s) = err.as_str() {
        let t = s.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    } else if let Some(obj) = err.as_object() {
        if let Some(data) = obj.get("data").and_then(Value::as_object) {
            if let Some(m) = data.get("message").and_then(Value::as_str) {
                let t = m.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
        }
        for key in ["message", "name", "code"] {
            if let Some(m) = obj.get(key).and_then(Value::as_str) {
                let t = m.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
        }
    }
    None
}

/// One row loaded from OpenCode v2.4.1+ `session_part` table.
pub(crate) struct SessionPartRow {
    pub ordinal: i64,
    pub part_type: String,
    pub time_created: Option<i64>,
    pub data_len: i64,
    pub data: Vec<u8>,
}

/// Loads all `session_part` rows for one OpenCode v2 session grouped by `message_id`
/// in `(message_id ASC, ordinal ASC)` order. Returns an empty map when the table does
/// not exist (OpenCode v2.0–v2.3.0).
pub(crate) fn load_session_parts(
    conn: &Connection,
    session_id: &str,
) -> Result<HashMap<String, Vec<SessionPartRow>>, String> {
    if !table_exists(conn, "session_part") {
        return Ok(HashMap::new());
    }
    let mut stmt = conn
        .prepare(
            "SELECT message_id, ordinal, type, time_created, LENGTH(data), data \
             FROM session_part WHERE session_id = ?1 \
             ORDER BY message_id ASC, ordinal ASC",
        )
        .map_err(|e| e.to_string())?;
    let mut rows = stmt.query([session_id]).map_err(|e| e.to_string())?;
    let mut map: HashMap<String, Vec<SessionPartRow>> = HashMap::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let msg_id: String = match row.get_ref(0).map_err(|e| e.to_string())?.as_str() {
            Ok(s) if !s.is_empty() => s.to_owned(),
            _ => continue,
        };
        let ordinal: i64 = row.get(1).unwrap_or(0);
        let part_type: String = row
            .get_ref(2)
            .ok()
            .and_then(|v| v.as_str().ok())
            .unwrap_or("")
            .to_owned();
        let time_created: Option<i64> = row.get(3).ok().flatten();
        let data_len: i64 = row.get(4).unwrap_or(0);
        let data: Vec<u8> = match row.get_ref(5).map_err(|e| e.to_string())? {
            rusqlite::types::ValueRef::Text(b) | rusqlite::types::ValueRef::Blob(b) => b.to_vec(),
            _ => continue,
        };
        map.entry(msg_id).or_default().push(SessionPartRow {
            ordinal,
            part_type,
            time_created,
            data_len,
            data,
        });
    }
    Ok(map)
}

pub(crate) fn extract_v2_text(data: &Value) -> String {
    if let Some(s) = data.get("text").and_then(Value::as_str) {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Some(parts) = data.get("parts").and_then(Value::as_array) {
        let mut texts = Vec::new();
        for part in parts {
            if part.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(t) = part.get("text").and_then(Value::as_str) {
                    let trimmed = t.trim();
                    if !trimmed.is_empty() {
                        texts.push(trimmed.to_string());
                    }
                }
            }
        }
        return texts.join("\n\n");
    }
    if let Some(content) = data.get("content") {
        if let Some(s) = content.as_str() {
            return s.trim().to_string();
        }
        if let Some(arr) = content.as_array() {
            let mut texts = Vec::new();
            for item in arr {
                if item.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                        let trimmed = t.trim();
                        if !trimmed.is_empty() {
                            texts.push(trimmed.to_string());
                        }
                    }
                }
            }
            return texts.join("\n\n");
        }
    }
    String::new()
}

fn column_exists(conn: &Connection, table: &str, col: &str) -> bool {
    let sql = format!("PRAGMA table_info({table})");
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return false;
    };
    let Ok(mut rows) = stmt.query([]) else {
        return false;
    };
    while let Ok(Some(row)) = rows.next() {
        if row.get::<_, String>(1).ok().as_deref() == Some(col) {
            return true;
        }
    }
    false
}

fn scan_v2_db(
    db_path: &Path,
    conn: &Connection,
    opts: &ScanOptions,
    exact: Option<&str>,
) -> Result<Vec<SessionInfo>, String> {
    if !table_exists(conn, "session_v2") || !table_exists(conn, "session_message") {
        return Ok(Vec::new());
    }
    let legacy = if table_exists(conn, "session")
        && table_exists(conn, "message")
        && table_exists(conn, "part")
    {
        " AND NOT EXISTS (SELECT 1 FROM session legacy WHERE legacy.id=s.id)"
    } else {
        ""
    };
    let archived_filter = if column_exists(conn, "session_v2", "time_archived") {
        " AND s.time_archived IS NULL"
    } else {
        ""
    };
    let mut sql = format!("SELECT id,title,directory,time_updated FROM session_v2 s WHERE (parent_id IS NULL OR parent_id=''){archived_filter}{legacy}");
    let param = if let Some(id) = exact {
        sql.push_str(" AND s.id=?1");
        rusqlite::types::Value::Text(id.to_owned())
    } else {
        sql.push_str(" ORDER BY time_updated DESC LIMIT ?1");
        rusqlite::types::Value::Integer(
            opts.limit.saturating_mul(4).max(40).min(i64::MAX as usize) as i64
        )
    };
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    struct MetaRow {
        id: String,
        title: Option<String>,
        cwd: String,
        time_updated_raw: i64,
        time_updated: f64,
    }
    let mut metas: Vec<MetaRow> = Vec::new();
    let rows = stmt
        .query_map([param], |row| {
            let id: String = row.get(0)?;
            let title: Option<String> = row.get(1)?;
            let cwd: Option<String> = row.get(2)?;
            let time_updated_raw: i64 = row.get::<_, Option<i64>>(3)?.unwrap_or(0);
            Ok(MetaRow {
                id,
                title: title
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
                cwd: cwd.unwrap_or_default(),
                time_updated_raw,
                time_updated: if time_updated_raw > 1_000_000_000_000 {
                    time_updated_raw as f64 / 1000.0
                } else {
                    time_updated_raw as f64
                },
            })
        })
        .map_err(|e| e.to_string())?;

    for row in rows.flatten() {
        if !opts.include_missing_cwd && !cwd_exists(&row.cwd) {
            continue;
        }
        metas.push(row);
    }
    if metas.is_empty() {
        return Ok(Vec::new());
    }

    let mut msg_stmt = conn
        .prepare(
            "SELECT id, type, data, time_created FROM session_message \
             WHERE session_id = ?1 ORDER BY seq ASC, id ASC",
        )
        .map_err(|e| e.to_string())?;
    let mut agg_stmt = conn
        .prepare(
            "SELECT COUNT(*), COALESCE(MAX(time_updated), 0), COALESCE(MAX(seq), 0) \
             FROM session_message WHERE session_id = ?1",
        )
        .ok();
    let has_session_part = table_exists(conn, "session_part");
    let mut part_agg_stmt = if has_session_part {
        conn.prepare(
            "SELECT COUNT(*), COALESCE(MAX(time_updated), 0) \
             FROM session_part WHERE session_id = ?1",
        )
        .ok()
    } else {
        None
    };

    let now_sec = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let mut cache = if exact.is_none() {
        SessionMetaCache::open(&opts.home)
    } else {
        None
    };
    let mut pending_writes: Vec<CacheWrite> = Vec::new();
    let db_prefix = db_path.to_string_lossy();

    let mut sessions = Vec::new();
    for meta in metas {
        if exact.is_none() && sessions.len() >= opts.limit {
            break;
        }
        let cacheable = exact.is_none() && (now_sec - meta.time_updated) >= 10.0;
        let cache_key = if cacheable {
            format!("{db_prefix}#v2#{}", meta.id)
        } else {
            String::new()
        };
        let (msg_cnt, msg_max_upd, msg_max_seq) = if cacheable {
            agg_stmt
                .as_mut()
                .and_then(|s| {
                    s.query_row([&meta.id], |r| {
                        Ok((
                            r.get::<_, i64>(0).unwrap_or(0),
                            r.get::<_, i64>(1).unwrap_or(0),
                            r.get::<_, i64>(2).unwrap_or(0),
                        ))
                    })
                    .ok()
                })
                .unwrap_or((0, 0, 0))
        } else {
            (0, 0, 0)
        };
        let (part_cnt, part_max_upd) = if cacheable && has_session_part {
            part_agg_stmt
                .as_mut()
                .and_then(|s| {
                    s.query_row([&meta.id], |r| {
                        Ok((
                            r.get::<_, i64>(0).unwrap_or(0),
                            r.get::<_, i64>(1).unwrap_or(0),
                        ))
                    })
                    .ok()
                })
                .unwrap_or((0, 0))
        } else {
            (0, 0)
        };
        let stamp_b = if cacheable {
            fnv1a_bytes(&[
                meta.title.as_deref().unwrap_or("").as_bytes(),
                meta.cwd.as_bytes(),
                &msg_cnt.to_le_bytes(),
                &msg_max_upd.to_le_bytes(),
                &msg_max_seq.to_le_bytes(),
                &part_cnt.to_le_bytes(),
                &part_max_upd.to_le_bytes(),
            ])
        } else {
            0
        };
        if cacheable {
            if let Some(cached) = cache
                .as_ref()
                .and_then(|c| c.get("opencode", &cache_key, meta.time_updated_raw, stamp_b, true))
            {
                if let Some(info) = cached.and_then(|info| finalize_session(info, opts, None)) {
                    sessions.push(info);
                }
                continue;
            }
        }
        let mut first_user = String::new();
        let mut last_user = String::new();
        let mut last_agent = String::new();
        let mut last_real_agent = String::new();
        let mut last_real_agent_pos: isize = -1;
        let mut last_user_pos: isize = -1;
        let mut last_agent_pos: isize = -1;
        let mut last_role: Option<&str> = None;
        let mut last_finish: Option<String> = None;
        let mut last_had_error = false;
        let mut last_assistant_id = String::new();
        let mut last_err_text = String::new();
        let mut event_time: Option<f64> = None;
        let mut size_bytes: u64 = 0;
        let mut loop_count: u64 = 0;
        let mut models = crate::models::ModelTracker::default();

        let session_parts = if has_session_part {
            load_session_parts(conn, &meta.id).unwrap_or_default()
        } else {
            HashMap::new()
        };
        let mut idle_failed = false;
        let mut mrows = msg_stmt.query([&meta.id]).map_err(|e| e.to_string())?;
        let mut idx = 0usize;
        while let Some(row) = mrows.next().map_err(|e| e.to_string())? {
            idx += 1;
            let row_id = row
                .get_ref(0)
                .ok()
                .and_then(|v| v.as_str().ok())
                .unwrap_or("")
                .to_string();
            let row_type = row
                .get_ref(1)
                .ok()
                .and_then(|v| v.as_str().ok())
                .unwrap_or("");
            let raw = row.get_ref(2).map_err(|e| e.to_string())?;
            let raw_data = match raw {
                rusqlite::types::ValueRef::Text(data) | rusqlite::types::ValueRef::Blob(data) => {
                    data
                }
                _ => continue,
            };
            let tc = row.get::<_, Option<i64>>(3).map_err(|e| e.to_string())?;
            size_bytes += raw_data.len() as u64;
            let msg_parts = session_parts.get(&row_id).map(Vec::as_slice).unwrap_or(&[]);
            for p in msg_parts {
                if p.data_len > 0 {
                    size_bytes += p.data_len as u64;
                }
                if let Some(ptc) = p.time_created {
                    let ts = if ptc > 1_000_000_000_000 {
                        ptc as f64 / 1000.0
                    } else {
                        ptc as f64
                    };
                    if ts > 0.0 {
                        event_time = Some(event_time.map_or(ts, |c| c.max(ts)));
                    }
                }
            }
            if let Some(t) = tc {
                let ts = if t > 1_000_000_000_000 {
                    t as f64 / 1000.0
                } else {
                    t as f64
                };
                if ts > 0.0 {
                    event_time = Some(event_time.map_or(ts, |c| c.max(ts)));
                }
            }
            let Some(data) = crate::projection::listing_value(raw_data, "opencode_list") else {
                continue;
            };
            record_opencode_row_model(&mut models, &data);
            let pos = idx as isize;
            let role = data.get("role").and_then(Value::as_str).unwrap_or(row_type);

            if row_type == "idle" && data["outcome"].as_str() == Some("failed") {
                idle_failed = true;
            }
            if role == "user" || row_type == "user" {
                idle_failed = false;
                last_finish = None;
                last_role = Some("user");
                last_had_error = false;
                last_err_text.clear();
                last_agent = last_real_agent.clone();
                last_agent_pos = last_real_agent_pos;
                let text = extract_v2_text(&data);
                if !text.is_empty() {
                    if first_user.is_empty() {
                        first_user = text.clone();
                    }
                    last_user = text;
                    last_user_pos = pos;
                }
            } else if role == "assistant" || row_type == "assistant" {
                idle_failed = false;
                let has_inline_content = data
                    .get("content")
                    .or_else(|| data.get("parts"))
                    .and_then(Value::as_array)
                    .is_some_and(|items| !items.is_empty());
                let valid_loop = crate::opencode_list::is_valid_assistant_loop(&data)
                    || (!has_inline_content && !msg_parts.is_empty());
                loop_count += u64::from(valid_loop);
                let mut text = extract_v2_text(&data);
                if text.is_empty() && !has_inline_content && !msg_parts.is_empty() {
                    let mut texts = Vec::new();
                    for p in msg_parts {
                        if p.part_type != "text" {
                            continue;
                        }
                        let Some(pv) =
                            crate::projection::listing_value(&p.data, "opencode_history_part")
                        else {
                            continue;
                        };
                        if pv["synthetic"].as_bool() == Some(true)
                            || pv["synthetic"].as_i64() == Some(1)
                        {
                            continue;
                        }
                        if let Some(t) = pv.get("text").and_then(Value::as_str) {
                            let trimmed = t.trim();
                            if !trimmed.is_empty() {
                                texts.push(trimmed.to_string());
                            }
                        }
                    }
                    text = texts.join("\n\n");
                }
                let err_txt = error_text_from_value(&data);
                let finish = data
                    .get("finish")
                    .or_else(|| data.get("finishReason"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if !text.is_empty() {
                    last_agent = text.clone();
                    last_real_agent = text;
                    last_agent_pos = pos;
                    last_real_agent_pos = pos;
                } else if let Some(ref et) = err_txt {
                    last_agent = et.clone();
                    last_agent_pos = pos;
                }
                last_role = Some("assistant");
                last_finish = finish;
                last_had_error = crate::opencode_list::json_truthy(data.get("error"));
                last_assistant_id = row_id;
                last_err_text = err_txt.unwrap_or_default();
            }
        }

        if first_user.is_empty() && meta.title.is_none() {
            if cacheable && cache.is_some() {
                pending_writes.push(CacheWrite {
                    key: cache_key,
                    stamp_a: meta.time_updated_raw,
                    stamp_b,
                    is_empty: true,
                    payload: None,
                });
            }
            continue;
        }

        let status_tag = if last_had_error
            || matches!(
                last_finish.as_deref(),
                Some("error" | "aborted" | "cancelled")
            ) {
            STATUS_ABORTED
        } else if last_role == Some("user") {
            STATUS_PENDING
        } else if last_role == Some("assistant")
            && matches!(last_finish.as_deref(), Some("stop" | "end_turn"))
        {
            STATUS_DONE
        } else {
            STATUS_NONE
        };

        let status_tag = if status_tag != STATUS_DONE && idle_failed {
            STATUS_ABORTED
        } else {
            status_tag
        };

        let anchor = if !last_assistant_id.is_empty() {
            format!(
                "opencode:v2:{last_assistant_id}:{}:{}",
                last_finish.as_deref().unwrap_or(""),
                u8::from(idle_failed)
            )
        } else {
            String::new()
        };
        let tail_text = if status_tag == STATUS_ABORTED && !last_err_text.is_empty() {
            last_err_text.as_str()
        } else {
            last_agent.as_str()
        };
        let completion_id = completion_id_for(status_tag, &anchor, tail_text);
        let (terminal_error_kind, terminal_error_retryable) = terminal_error_evidence(
            status_tag,
            "opencode",
            last_finish.as_deref().unwrap_or(""),
            "",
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

        let (mtime, time_source) = (meta.time_updated, "db_time_updated");
        let short_id: String = meta.id.chars().take(12).collect();
        let fallback_title: String = meta
            .title
            .as_deref()
            .unwrap_or(&first_user)
            .chars()
            .take(60)
            .collect();

        let info = SessionInfo {
            source: "opencode".to_string(),
            id: meta.id,
            short_id,
            cwd_display: display_cwd(&meta.cwd, &opts.home),
            cwd: meta.cwd,
            mtime,
            display_time: format_message_time(mtime),
            time_source: time_source.to_string(),
            event_time,
            file_mtime: meta.time_updated,
            size_bytes,
            size_kb: size_bytes as f64 / 1024.0,
            native_title: meta.title,
            fallback_title,
            status_tag: status_tag.to_string(),
            live: false,
            pid: None,
            pid_started_at: None,
            first_user_msg: clipped_first,
            last_user_msg: clipped_user,
            last_agent_msg: clipped_agent,
            last_msg_role,
            path: db_path.to_string_lossy().to_string(),
            loop_count: Some(loop_count),
            completion_id,
            terminal_error_kind,
            terminal_error_retryable,
            superseded_by: None,
            models: models.finish(),
        };
        if cacheable && cache.is_some() {
            let payload = serde_json::to_string(&info).ok();
            pending_writes.push(CacheWrite {
                key: cache_key,
                stamp_a: meta.time_updated_raw,
                stamp_b,
                is_empty: false,
                payload,
            });
        }
        sessions.push(info);
    }
    if let Some(cache) = cache.as_mut() {
        cache.put_batch("opencode", true, &pending_writes);
    }
    Ok(sessions)
}

fn scan_v1_db(
    db_path: &Path,
    conn: &Connection,
    opts: &ScanOptions,
    exact: Option<&str>,
) -> Result<Vec<SessionInfo>, String> {
    if !table_exists(conn, "session") || !table_exists(conn, "message") {
        return Ok(Vec::new());
    }
    let archived_filter = if column_exists(conn, "session", "time_archived") {
        " AND time_archived IS NULL"
    } else {
        ""
    };
    let (sql, param) = if let Some(id) = exact {
        (
            format!("SELECT id, title, directory, time_updated FROM session WHERE id=?1 AND (parent_id IS NULL OR parent_id=''){archived_filter}"),
            rusqlite::types::Value::Text(id.to_owned()),
        )
    } else {
        (
            format!("SELECT id, title, directory, time_updated FROM session WHERE (parent_id IS NULL OR parent_id=''){archived_filter} ORDER BY time_updated DESC LIMIT ?1"),
            rusqlite::types::Value::Integer(
                opts.limit.saturating_mul(4).max(40).min(i64::MAX as usize) as i64,
            ),
        )
    };
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;

    let mut sessions = Vec::new();
    let has_part = table_exists(conn, "part");
    let rows = stmt
        .query_map([param], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                row.get::<_, Option<i64>>(3)?.unwrap_or(0),
            ))
        })
        .map_err(|e| e.to_string())?;

    let mut msg_stmt = conn
        .prepare("SELECT id, data, time_created FROM message WHERE session_id = ?1 ORDER BY time_created ASC, id ASC")
        .map_err(|e| e.to_string())?;
    let mut part_stmt = if has_part {
        Some(
            conn.prepare("SELECT data FROM part WHERE message_id = ?1 ORDER BY id ASC")
                .map_err(|e| e.to_string())?,
        )
    } else {
        None
    };

    let now_sec = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let mut cache = if exact.is_none() {
        SessionMetaCache::open(&opts.home)
    } else {
        None
    };
    let mut pending_writes: Vec<CacheWrite> = Vec::new();
    let db_prefix = db_path.to_string_lossy();

    for (id, title_opt, cwd, updated_raw) in rows.flatten() {
        if exact.is_none() && sessions.len() >= opts.limit {
            break;
        }
        if !opts.include_missing_cwd && !cwd_exists(&cwd) {
            continue;
        }
        let updated = if updated_raw > 1_000_000_000_000 {
            updated_raw as f64 / 1000.0
        } else {
            updated_raw as f64
        };
        let cacheable = exact.is_none() && (now_sec - updated) >= 10.0;
        let cache_key = if cacheable {
            format!("{db_prefix}#v1#{id}")
        } else {
            String::new()
        };
        let stamp_b = if cacheable {
            fnv1a_bytes(&[
                title_opt.as_deref().unwrap_or("").as_bytes(),
                cwd.as_bytes(),
            ])
        } else {
            0
        };
        if cacheable {
            if let Some(cached) = cache
                .as_ref()
                .and_then(|c| c.get("opencode", &cache_key, updated_raw, stamp_b, true))
            {
                if let Some(info) = cached.and_then(|info| finalize_session(info, opts, None)) {
                    sessions.push(info);
                }
                continue;
            }
        }
        let mut first_user = String::new();
        let mut last_user = String::new();
        let mut last_agent = String::new();
        let mut last_real_agent = String::new();
        let mut last_real_agent_pos: isize = -1;
        let mut last_user_pos: isize = -1;
        let mut last_agent_pos: isize = -1;
        let mut last_role: Option<&str> = None;
        let mut last_finish: Option<String> = None;
        let mut last_had_error = false;
        let mut last_assistant_id = String::new();
        let mut last_err_text = String::new();
        let mut event_time: Option<f64> = None;
        let mut size_bytes: u64 = 0;
        let mut loop_count: u64 = 0;
        let mut models = crate::models::ModelTracker::default();

        let Ok(mrows) = msg_stmt.query_map([&id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, Option<i64>>(2)?,
            ))
        }) else {
            continue;
        };

        for (idx, (mid, raw_data, tc)) in mrows.flatten().enumerate() {
            size_bytes += raw_data.len() as u64;
            if let Some(t) = tc {
                let ts = if t > 1_000_000_000_000 {
                    t as f64 / 1000.0
                } else {
                    t as f64
                };
                if ts > 0.0 {
                    event_time = Some(event_time.map_or(ts, |c| c.max(ts)));
                }
            }
            let Ok(msg) = serde_json::from_str::<Value>(&raw_data) else {
                continue;
            };
            record_opencode_row_model(&mut models, &msg);
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            let mut texts = Vec::new();
            let mut has_non_empty_part = false;
            if let Some(ref mut ps) = part_stmt {
                if let Ok(prows) = ps.query_map([&mid], |r| r.get::<_, Option<String>>(0)) {
                    for pdata in prows.flatten().flatten() {
                        size_bytes += pdata.len() as u64;
                        if let Ok(part) = serde_json::from_str::<Value>(&pdata) {
                            if part.get("synthetic").and_then(Value::as_bool) == Some(true) {
                                continue;
                            }
                            let ptype = part.get("type").and_then(Value::as_str).unwrap_or("");
                            if ptype == "text" {
                                if let Some(t) = part.get("text").and_then(Value::as_str) {
                                    let trimmed = t.trim();
                                    if !trimmed.is_empty() {
                                        texts.push(trimmed.to_string());
                                        has_non_empty_part = true;
                                    }
                                }
                            } else if matches!(ptype, "tool" | "reasoning" | "tool-invocation") {
                                has_non_empty_part = true;
                            }
                        }
                    }
                }
            }
            let text = texts.join("\n\n");
            let pos = idx as isize;
            if role == "user" {
                last_finish = None;
                last_role = Some("user");
                last_had_error = false;
                last_err_text.clear();
                last_agent = last_real_agent.clone();
                last_agent_pos = last_real_agent_pos;
                if !text.is_empty() {
                    if first_user.is_empty() {
                        first_user = text.clone();
                    }
                    last_user = text;
                    last_user_pos = pos;
                }
            } else if role == "assistant" {
                let err_txt = error_text_from_value(&msg);
                let has_err = crate::opencode_list::json_truthy(msg.get("error"));
                if has_non_empty_part || (!has_err && !text.is_empty()) {
                    loop_count += 1;
                }
                let finish = msg
                    .get("finish")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if !text.is_empty() {
                    last_agent = text.clone();
                    last_real_agent = text;
                    last_agent_pos = pos;
                    last_real_agent_pos = pos;
                } else if let Some(ref et) = err_txt {
                    last_agent = et.clone();
                    last_agent_pos = pos;
                }
                last_role = Some("assistant");
                last_finish = finish;
                last_had_error = has_err;
                last_assistant_id = mid;
                last_err_text = err_txt.unwrap_or_default();
            }
        }

        let native_title = title_opt
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if first_user.is_empty() && native_title.is_none() {
            if cacheable && cache.is_some() {
                pending_writes.push(CacheWrite {
                    key: cache_key,
                    stamp_a: updated_raw,
                    stamp_b,
                    is_empty: true,
                    payload: None,
                });
            }
            continue;
        }
        let status_tag = if last_had_error
            || matches!(
                last_finish.as_deref(),
                Some("error" | "aborted" | "cancelled")
            ) {
            STATUS_ABORTED
        } else if last_role == Some("user") {
            STATUS_PENDING
        } else if last_role == Some("assistant")
            && matches!(last_finish.as_deref(), Some("stop" | "end_turn"))
        {
            STATUS_DONE
        } else {
            STATUS_NONE
        };
        let anchor = if !last_assistant_id.is_empty() {
            format!(
                "opencode:v1:{last_assistant_id}:{}",
                last_finish.as_deref().unwrap_or("")
            )
        } else {
            String::new()
        };
        let tail_text = if status_tag == STATUS_ABORTED && !last_err_text.is_empty() {
            last_err_text.as_str()
        } else {
            last_agent.as_str()
        };
        let completion_id = completion_id_for(status_tag, &anchor, tail_text);
        let (terminal_error_kind, terminal_error_retryable) = terminal_error_evidence(
            status_tag,
            "opencode",
            last_finish.as_deref().unwrap_or(""),
            "",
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

        let (mtime, time_source) = (updated, "db_time_updated");
        let short_id: String = id.chars().take(12).collect();
        let fallback_title: String = native_title
            .as_deref()
            .unwrap_or(&first_user)
            .chars()
            .take(60)
            .collect();

        let info = SessionInfo {
            source: "opencode".to_string(),
            id,
            short_id,
            cwd_display: display_cwd(&cwd, &opts.home),
            cwd,
            mtime,
            display_time: format_message_time(mtime),
            time_source: time_source.to_string(),
            event_time,
            file_mtime: updated,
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
            path: db_path.to_string_lossy().to_string(),
            loop_count: Some(loop_count),
            completion_id,
            terminal_error_kind,
            terminal_error_retryable,
            superseded_by: None,
            models: models.finish(),
        };
        if cacheable && cache.is_some() {
            let payload = serde_json::to_string(&info).ok();
            pending_writes.push(CacheWrite {
                key: cache_key,
                stamp_a: updated_raw,
                stamp_b,
                is_empty: false,
                payload,
            });
        }
        sessions.push(info);
    }
    if let Some(cache) = cache.as_mut() {
        cache.put_batch("opencode", true, &pending_writes);
    }
    Ok(sessions)
}

impl RuntimeParser for OpenCodeParser {
    fn id(&self) -> &'static str {
        "opencode"
    }

    fn scan_sessions(&self, opts: &ScanOptions) -> Result<Vec<SessionInfo>, String> {
        let dbs = crate::parsers::opencode::db_paths(&opts.home);
        let mut by_id: HashMap<String, SessionInfo> = HashMap::new();
        for db in dbs {
            let Ok(conn) = connect_ro(&db) else {
                continue;
            };
            if let Ok(v2) = scan_v2_db(&db, &conn, opts, None) {
                for s in v2 {
                    by_id.entry(s.id.clone()).or_insert(s);
                }
            }
            if let Ok(v1) = scan_v1_db(&db, &conn, opts, None) {
                for s in v1 {
                    by_id.entry(s.id.clone()).or_insert(s);
                }
            }
        }
        let mut sessions: Vec<SessionInfo> = by_id.into_values().collect();
        sessions.sort_by(|a, b| b.mtime.total_cmp(&a.mtime));
        sessions.truncate(opts.limit);
        Ok(sessions)
    }

    fn find_exact(&self, id: &str, opts: &ScanOptions) -> Option<SessionInfo> {
        for db in crate::parsers::opencode::db_paths(&opts.home) {
            let Ok(conn) = connect_ro(&db) else {
                continue;
            };
            if let Some(session) = scan_v2_db(&db, &conn, opts, Some(id))
                .ok()
                .and_then(|rows| rows.into_iter().next())
                .or_else(|| {
                    scan_v1_db(&db, &conn, opts, Some(id))
                        .ok()
                        .and_then(|rows| rows.into_iter().next())
                })
            {
                return Some(session);
            }
        }
        None
    }

    fn load_history(
        &self,
        id: &str,
        history_path: &str,
        include_errors: bool,
    ) -> Result<Vec<ConversationMessage>, ApiError> {
        let mut messages = Vec::new();
        history::visit_history(
            Path::new(history_path),
            id,
            history::Detail::Conversation,
            |event| {
                if let Some(message) = event.into_conversation(include_errors) {
                    messages.push(message);
                }
            },
        )?;
        Ok(messages)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scan_v2_db_reads_session_part_text_loops_and_size() {
        let dir = std::env::temp_dir().join(format!(
            "seshkit-opencode-scan-part-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("opencode.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, title TEXT, directory TEXT, time_updated INTEGER, parent_id TEXT, time_archived INTEGER);
             CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, seq INTEGER, type TEXT, data TEXT, time_created INTEGER, time_updated INTEGER);
             CREATE TABLE session_part (message_id TEXT NOT NULL, session_id TEXT NOT NULL, ordinal INTEGER NOT NULL, type TEXT NOT NULL, call_id TEXT, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY(message_id, ordinal));",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_v2 VALUES ('ses_p1', 'Part Title', '/tmp', 1798011586506, NULL, NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message VALUES ('m_u', 'ses_p1', 1, 'user', ?1, 1798011029514, 1798011029514)",
            [json!({"text": "release please"}).to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message VALUES ('m_a', 'ses_p1', 2, 'assistant', ?1, 1798011029540, 1798011037975)",
            [json!({"content": [], "finish": "stop"}).to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_part VALUES ('m_a', 'ses_p1', 0, 'reasoning', NULL, 1798011030000, 1798011030000, ?1)",
            [json!({"type": "reasoning", "text": "thinking"}).to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_part VALUES ('m_a', 'ses_p1', 1, 'text', NULL, 1798011031000, 1798011031000, ?1)",
            [json!({"type": "text", "text": "Release started"}).to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_part VALUES ('m_a', 'ses_p1', 2, 'text', NULL, 1798011032000, 1798011032000, ?1)",
            [json!({"type": "text", "text": "hidden", "synthetic": true}).to_string()],
        )
        .unwrap();

        let opts = ScanOptions {
            home: dir.clone(),
            limit: 10,
            include_missing_cwd: true,
        };
        let sessions = scan_v2_db(&db, &conn, &opts, None).unwrap();
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.last_agent_msg, "Release started");
        assert_eq!(s.last_msg_role.as_deref(), Some("assistant"));
        assert_eq!(s.loop_count, Some(1));
        assert!(s.size_bytes > 100);
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
