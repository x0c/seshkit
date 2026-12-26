use super::*;

/// Decoded concrete activity counters from Antigravity's `CascadeTrajectorySummary`
/// (`conversation_summaries.raw_summary` protobuf) combined with `has_waiting_steps`.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct SummaryActivityDetail {
    /// True when `raw_summary` was present and decoded cleanly.
    pub has_raw_summary: bool,
    pub has_waiting_steps: bool,
    pub has_active_children: bool,
    pub background_task_count: u64,
    pub has_running_subagents: bool,
}

impl SummaryActivityDetail {
    /// True when any concrete non-idle work signal is present in the summary.
    pub fn has_concrete_activity(&self) -> bool {
        self.has_waiting_steps
            || self.has_active_children
            || self.background_task_count > 0
            || self.has_running_subagents
    }

    /// True when `not_fully_idle = true` is backed by concrete activity or when
    /// `raw_summary` was unavailable/unparseable (legacy/minimal schemas).
    pub fn corroborates_not_fully_idle(&self) -> bool {
        !self.has_raw_summary || self.has_concrete_activity()
    }
}

fn read_pb_varint(data: &[u8], idx: &mut usize) -> Option<u64> {
    let mut val = 0u64;
    let mut shift = 0u32;
    for _ in 0..10 {
        let b = *data.get(*idx)?;
        *idx += 1;
        if shift == 63 && b > 1 {
            return None;
        }
        val |= u64::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            return Some(val);
        }
        shift += 7;
    }
    None
}

/// Decodes concrete activity fields from Antigravity's `CascadeTrajectorySummary`
/// protobuf (`raw_summary` blob):
/// - field `8` (`waiting_steps`, length-delimited)
/// - field `18` (`has_active_children`, varint)
/// - field `29` (`background_task_count`, varint)
/// - field `30` (`has_running_subagents`, varint)
///
/// Returns `None` when `raw` is empty or fails protobuf wire validation so callers
/// conservatively fall back to trusting `not_fully_idle`.
pub fn decode_raw_summary_activity(raw: &[u8]) -> Option<SummaryActivityDetail> {
    if raw.is_empty() {
        return None;
    }
    let mut idx = 0usize;
    let mut detail = SummaryActivityDetail {
        has_raw_summary: true,
        ..SummaryActivityDetail::default()
    };
    while idx < raw.len() {
        let tag = read_pb_varint(raw, &mut idx)?;
        let field_num = tag >> 3;
        let wire_type = tag & 7;
        if field_num == 0 {
            return None;
        }
        match wire_type {
            0 => {
                let v = read_pb_varint(raw, &mut idx)?;
                match field_num {
                    18 => detail.has_active_children = v != 0,
                    29 => detail.background_task_count = v,
                    30 => detail.has_running_subagents = v != 0,
                    _ => {}
                }
            }
            1 => {
                if raw.len().saturating_sub(idx) < 8 {
                    return None;
                }
                idx += 8;
            }
            2 => {
                let len = usize::try_from(read_pb_varint(raw, &mut idx)?).ok()?;
                if raw.len().saturating_sub(idx) < len {
                    return None;
                }
                if field_num == 8 {
                    detail.has_waiting_steps = true;
                }
                idx += len;
            }
            5 => {
                if raw.len().saturating_sub(idx) < 4 {
                    return None;
                }
                idx += 4;
            }
            _ => return None,
        }
    }
    Some(detail)
}

#[derive(Default, Debug, Clone)]
pub struct SummaryMeta {
    pub cwd: Option<String>,
    pub is_subagent: bool,
    pub status: String,
    pub not_fully_idle: bool,
    pub killed: bool,
    pub last_modified_time: Option<String>,
    pub activity_detail: SummaryActivityDetail,
}

impl SummaryMeta {
    pub fn is_active(&self) -> bool {
        let st = self.status.trim();
        if st.eq_ignore_ascii_case("CASCADE_RUN_STATUS_RUNNING")
            || st.eq_ignore_ascii_case("CASCADE_RUN_STATUS_BUSY")
            || st.eq_ignore_ascii_case("CASCADE_RUN_STATUS_CANCELING")
        {
            return true;
        }
        if !self.not_fully_idle {
            return false;
        }
        if st.eq_ignore_ascii_case("CASCADE_RUN_STATUS_IDLE") {
            return self.activity_detail.corroborates_not_fully_idle();
        }
        true
    }
}


#[derive(Default, Debug, Clone)]
pub(super) struct SummaryEntry {
    pub(super) meta: SummaryMeta,
    pub(super) title: Option<String>,
}

const SUMMARY_CACHE_MAX_ROOTS: usize = 8;

type SummaryTableCache = HashMap<PathBuf, (SqliteFileSig, Arc<HashMap<String, SummaryEntry>>)>;

fn summary_table_cache() -> &'static Mutex<SummaryTableCache> {
    static CACHE: OnceLock<Mutex<SummaryTableCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn load_summary_table(root: &Path) -> Arc<HashMap<String, SummaryEntry>> {
    let db = root.join("conversation_summaries.db");
    let Some(sig) = sqlite_file_sig(&db) else {
        return Arc::new(HashMap::new());
    };
    {
        let guard = summary_table_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((cached_sig, cached_map)) = guard.get(&db) {
            if *cached_sig == sig {
                return Arc::clone(cached_map);
            }
        }
    }

    let mut map: HashMap<String, SummaryEntry> = HashMap::new();
    let Ok(conn) = open_sqlite_ro_low_io(&db, 500) else {
        return Arc::new(map);
    };

    if let Ok(mut stmt) = conn.prepare(
        "SELECT conversation_id, title, workspace_uris, parent_conversation_id, nesting_depth, status, not_fully_idle, killed, last_modified_time, has_waiting_steps, raw_summary \
         FROM conversation_summaries",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            let lmt = row
                .get::<_, Option<String>>(8)
                .ok()
                .flatten()
                .or_else(|| {
                    row.get::<_, Option<f64>>(8)
                        .ok()
                        .flatten()
                        .map(|f| f.to_string())
                });
            let has_waiting = row.get::<_, Option<i64>>(9).ok().flatten().unwrap_or(0) != 0;
            let raw_summary = row.get::<_, Option<Vec<u8>>>(10).ok().flatten();
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<i64>>(6)?,
                row.get::<_, Option<i64>>(7)?,
                lmt,
                has_waiting,
                raw_summary,
            ))
        }) {
            for (
                cid,
                title_opt,
                uris,
                parent_cid,
                depth,
                status,
                nfi,
                killed,
                lmt,
                has_waiting,
                raw_summary,
            ) in rows.flatten()
            {
                let has_parent = parent_cid.as_deref().is_some_and(|p| !p.trim().is_empty());
                let has_depth = depth.unwrap_or(0) > 0;
                let title = title_opt
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let mut activity_detail = raw_summary
                    .as_deref()
                    .and_then(decode_raw_summary_activity)
                    .unwrap_or_default();
                if has_waiting {
                    activity_detail.has_waiting_steps = true;
                }
                map.insert(
                    cid,
                    SummaryEntry {
                        meta: SummaryMeta {
                            cwd: uris.as_deref().and_then(cwd_from_workspace_uris),
                            is_subagent: has_parent || has_depth,
                            status: status.unwrap_or_default(),
                            not_fully_idle: nfi.unwrap_or(0) != 0,
                            killed: killed.unwrap_or(0) != 0,
                            last_modified_time: lmt,
                            activity_detail,
                        },
                        title,
                    },
                );
            }
        }
    } else if let Ok(mut stmt) = conn.prepare(
        "SELECT conversation_id, title, workspace_uris, parent_conversation_id, nesting_depth, status, not_fully_idle, killed, last_modified_time \
         FROM conversation_summaries",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            let lmt = row
                .get::<_, Option<String>>(8)
                .ok()
                .flatten()
                .or_else(|| {
                    row.get::<_, Option<f64>>(8)
                        .ok()
                        .flatten()
                        .map(|f| f.to_string())
                });
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<i64>>(6)?,
                row.get::<_, Option<i64>>(7)?,
                lmt,
            ))
        }) {
            for (cid, title_opt, uris, parent_cid, depth, status, nfi, killed, lmt) in rows.flatten()
            {
                let has_parent = parent_cid.as_deref().is_some_and(|p| !p.trim().is_empty());
                let has_depth = depth.unwrap_or(0) > 0;
                let title = title_opt
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                map.insert(
                    cid,
                    SummaryEntry {
                        meta: SummaryMeta {
                            cwd: uris.as_deref().and_then(cwd_from_workspace_uris),
                            is_subagent: has_parent || has_depth,
                            status: status.unwrap_or_default(),
                            not_fully_idle: nfi.unwrap_or(0) != 0,
                            killed: killed.unwrap_or(0) != 0,
                            last_modified_time: lmt,
                            activity_detail: SummaryActivityDetail::default(),
                        },
                        title,
                    },
                );
            }
        }
    } else if let Ok(mut stmt) = conn.prepare(
        "SELECT conversation_id, workspace_uris, parent_conversation_id, nesting_depth \
         FROM conversation_summaries",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<i64>>(3)?,
            ))
        }) {
            for (cid, uris, parent_cid, depth) in rows.flatten() {
                let has_parent = parent_cid.as_deref().is_some_and(|p| !p.trim().is_empty());
                let has_depth = depth.unwrap_or(0) > 0;
                map.insert(
                    cid,
                    SummaryEntry {
                        meta: SummaryMeta {
                            cwd: uris.as_deref().and_then(cwd_from_workspace_uris),
                            is_subagent: has_parent || has_depth,
                            ..SummaryMeta::default()
                        },
                        title: None,
                    },
                );
            }
        }
        if let Ok(mut tstmt) =
            conn.prepare("SELECT conversation_id, title FROM conversation_summaries")
        {
            if let Ok(trows) = tstmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            }) {
                for (cid, title_opt) in trows.flatten() {
                    if let Some(title) = title_opt
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                    {
                        map.entry(cid).or_default().title = Some(title);
                    }
                }
            }
        }
    } else if let Ok(mut stmt) =
        conn.prepare("SELECT conversation_id, workspace_uris FROM conversation_summaries")
    {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        }) {
            for (cid, uris) in rows.flatten() {
                map.insert(
                    cid,
                    SummaryEntry {
                        meta: SummaryMeta {
                            cwd: uris.as_deref().and_then(cwd_from_workspace_uris),
                            ..SummaryMeta::default()
                        },
                        title: None,
                    },
                );
            }
        }
        if let Ok(mut tstmt) =
            conn.prepare("SELECT conversation_id, title FROM conversation_summaries")
        {
            if let Ok(trows) = tstmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            }) {
                for (cid, title_opt) in trows.flatten() {
                    if let Some(title) = title_opt
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                    {
                        map.entry(cid).or_default().title = Some(title);
                    }
                }
            }
        }
    }

    if let Ok(mut stmt) =
        conn.prepare("SELECT conversation_id, parent_id FROM conversation_parents")
    {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        }) {
            for (cid, parent_id) in rows.flatten() {
                if parent_id.as_deref().is_some_and(|p| !p.trim().is_empty()) {
                    map.entry(cid).or_default().meta.is_subagent = true;
                }
            }
        }
    }

    let arc = Arc::new(map);
    {
        let mut guard = summary_table_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.len() >= SUMMARY_CACHE_MAX_ROOTS && !guard.contains_key(&db) {
            guard.clear();
        }
        guard.insert(db, (sig, Arc::clone(&arc)));
    }
    arc
}

pub fn read_summary_meta(root: &Path, cid: &str) -> SummaryMeta {
    load_summary_table(root)
        .get(cid)
        .map(|entry| entry.meta.clone())
        .unwrap_or_default()
}


pub(super) fn read_summary_title(root: &Path, cid: &str) -> Option<String> {
    load_summary_table(root)
        .get(cid)
        .and_then(|entry| entry.title.clone())
}


pub(super) fn is_side_question_db(root: &Path, cid: &str) -> bool {
    let db = root.join("conversations").join(format!("{cid}.db"));
    let Ok(conn) = open_sqlite_ro_low_io(&db, 150) else {
        return false;
    };
    conn.query_row(
        "SELECT trajectory_type FROM trajectory_meta LIMIT 1",
        [],
        |r| r.get::<_, i64>(0),
    )
    .ok()
    .is_some_and(|t| t == SIDE_QUESTION_TRAJECTORY_TYPE)
}

pub(super) fn summary_entry_fingerprint(entry: Option<&SummaryEntry>) -> [u8; 8] {
    let Some(e) = entry else {
        return 0u64.to_le_bytes();
    };
    let d = &e.meta.activity_detail;
    let flags = [
        u8::from(e.meta.is_subagent),
        u8::from(e.meta.not_fully_idle),
        u8::from(e.meta.killed),
        u8::from(d.has_raw_summary),
        u8::from(d.has_waiting_steps),
        u8::from(d.has_active_children),
        u8::from(d.has_running_subagents),
    ];
    let bg_bytes = d.background_task_count.to_le_bytes();
    let h = fnv1a_bytes(&[
        e.meta.cwd.as_deref().unwrap_or("").as_bytes(),
        e.meta.status.as_bytes(),
        e.meta
            .last_modified_time
            .as_deref()
            .unwrap_or("")
            .as_bytes(),
        e.title.as_deref().unwrap_or("").as_bytes(),
        &flags,
        &bg_bytes,
    ]);
    (h as u64).to_le_bytes()
}

