//! Shared CLI helpers: home resolution, output emission, session scanning,
//! subagent tree rollup, and parallel mapping.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use seshkit_core::commands::{cwd_matches_root, is_ignored_cwd};
use seshkit_core::models::SessionInfo;
use seshkit_core::parsers::{parser_by_id, registered_parsers, ScanOptions};
use seshkit_core::performance::{run_performance_windowed, PerformanceQuery};
use seshkit_core::redact::RedactOptions;
use seshkit_core::relations::{resolve_relation_tree, RelationTree, RelationTreeNode};
use seshkit_core::timeutil::parse_time_bound;
use seshkit_core::tools::load_paired_calls_for_session;
use seshkit_core::{err, ok, write_json, ApiError, EXIT_ERROR, EXIT_OK};

pub(crate) fn compact_requested(argv: &[String]) -> bool {
    argv.iter().any(|a| a == "--compact" || a == "--json")
}

pub(crate) fn resolve_home(explicit: Option<PathBuf>) -> Result<PathBuf, ApiError> {
    explicit.or_else(seshkit_stats::home_dir).ok_or_else(|| {
        ApiError::new(
            "environment_error",
            "cannot determine the home directory",
            EXIT_ERROR,
        )
    })
}

pub(crate) fn emit_snapshot<T: serde::Serialize>(env: &T, compact: bool, code: i32) -> ExitCode {
    use std::io::Write;
    let mut stdout = std::io::BufWriter::with_capacity(64 * 1024, std::io::stdout().lock());
    match write_json(&mut stdout, env, compact).and_then(|()| stdout.flush()) {
        Ok(()) => ExitCode::from(code as u8),
        Err(e) => {
            eprintln!("seshkit: failed to write JSON: {e}");
            ExitCode::from(EXIT_ERROR as u8)
        }
    }
}

pub(crate) fn emit_ok(data: serde_json::Value, compact: bool) -> ExitCode {
    emit_snapshot(&ok(data), compact, EXIT_OK)
}

pub(crate) fn emit_err(exc: &ApiError, compact: bool) -> ExitCode {
    emit_snapshot(&err(exc), compact, exc.exit_code)
}

pub(crate) fn resolve_redact_options(redact: bool, metadata_only: bool) -> Option<RedactOptions> {
    if metadata_only {
        Some(RedactOptions::metadata_only())
    } else if redact {
        Some(RedactOptions::default())
    } else {
        None
    }
}

pub(crate) fn parse_optional_time_bounds(
    since: Option<&str>,
    until: Option<&str>,
) -> Result<(Option<f64>, Option<f64>), ApiError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let since_val = match since {
        Some(raw) => Some(parse_time_bound(raw, false, now)?),
        None => None,
    };
    let until_val = match until {
        Some(raw) => Some(parse_time_bound(raw, true, now)?),
        None => None,
    };
    if let (Some(s), Some(u)) = (since_val, until_val) {
        if s > u {
            return Err(ApiError::usage("since is later than until"));
        }
    }
    Ok((since_val, until_val))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn scan_sessions_filtered(
    home: &Path,
    runtime: Option<&str>,
    limit: usize,
    include_missing_cwd: bool,
    include_ignored: bool,
    root: Option<&str>,
    cwd: Option<&str>,
    since: Option<f64>,
    until: Option<f64>,
) -> Result<(Vec<SessionInfo>, BTreeMap<String, String>), ApiError> {
    let parsers = match runtime {
        Some(rt) => match parser_by_id(rt) {
            Some(p) => vec![p],
            None => return Err(ApiError::usage(format!("unknown runtime: {rt}"))),
        },
        None => registered_parsers(),
    };
    let opts = ScanOptions {
        limit: limit.max(1),
        include_missing_cwd,
        home: home.to_path_buf(),
    };
    let cwd_needle = cwd.map(str::to_lowercase);
    let mut sessions = Vec::new();
    let mut scan_errors = BTreeMap::new();
    for parser in parsers {
        match parser.scan_projected(&opts, true) {
            Ok(rows) => {
                for s in rows {
                    if !include_ignored && is_ignored_cwd(&s.cwd) {
                        continue;
                    }
                    if !cwd_matches_root(&s.cwd, root) {
                        continue;
                    }
                    if let Some(ref needle) = cwd_needle {
                        if !s.cwd.to_lowercase().contains(needle) {
                            continue;
                        }
                    }
                    if let Some(s_ts) = since {
                        if s.mtime < s_ts {
                            continue;
                        }
                    }
                    if let Some(u_ts) = until {
                        if s.mtime > u_ts {
                            continue;
                        }
                    }
                    sessions.push(s);
                }
            }
            Err(e) => {
                scan_errors.insert(parser.id().to_string(), e);
            }
        }
    }
    sessions.sort_by(|a, b| b.mtime.total_cmp(&a.mtime).then_with(|| a.id.cmp(&b.id)));
    Ok((sessions, scan_errors))
}

pub(crate) fn synthetic_session_from_node(
    node: &RelationTreeNode,
    parent: &SessionInfo,
) -> Option<SessionInfo> {
    let path = node.path.clone()?;
    let short_id: String = node.id.chars().take(8).collect();
    Some(SessionInfo {
        source: node.runtime.clone(),
        id: node.id.clone(),
        short_id,
        cwd: parent.cwd.clone(),
        cwd_display: parent.cwd_display.clone(),
        mtime: parent.mtime,
        display_time: parent.display_time.clone(),
        time_source: parent.time_source.clone(),
        event_time: parent.event_time,
        file_mtime: parent.file_mtime,
        size_bytes: std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
        size_kb: 0.0,
        native_title: None,
        fallback_title: String::new(),
        status_tag: String::new(),
        live: false,
        pid: None,
        pid_started_at: None,
        first_user_msg: String::new(),
        last_user_msg: String::new(),
        last_agent_msg: String::new(),
        last_msg_role: None,
        path,
        loop_count: None,
        completion_id: String::new(),
        terminal_error_kind: None,
        terminal_error_retryable: None,
        superseded_by: None,
        models: Vec::new(),
    })
}

pub(crate) fn collect_tree_sessions(
    root: &SessionInfo,
    all_sessions: &[SessionInfo],
) -> (RelationTree, Vec<SessionInfo>, usize) {
    let tree = resolve_relation_tree(&root.source, &root.id, &root.path, all_sessions);
    let mut resolved = Vec::new();
    let mut missing = 0usize;
    let mut seen = BTreeSet::new();

    fn walk(
        node: &RelationTreeNode,
        root_session: &SessionInfo,
        all_sessions: &[SessionInfo],
        seen: &mut BTreeSet<(String, String)>,
        out: &mut Vec<SessionInfo>,
        missing: &mut usize,
    ) {
        let key = (node.runtime.clone(), node.id.clone());
        if seen.insert(key) {
            if let Some(found) = all_sessions
                .iter()
                .find(|s| s.source == node.runtime && s.id == node.id)
            {
                out.push(found.clone());
            } else if let Some(syn) = synthetic_session_from_node(node, root_session) {
                out.push(syn);
            } else {
                *missing += 1;
            }
        }
        for child in &node.children {
            walk(child, root_session, all_sessions, seen, out, missing);
        }
    }

    walk(
        &tree.root,
        root,
        all_sessions,
        &mut seen,
        &mut resolved,
        &mut missing,
    );
    (tree, resolved, missing)
}

pub(crate) fn load_usage_observations_for_session(
    session: &SessionInfo,
) -> Option<Vec<seshkit_stats::usage::Observation>> {
    let path = Path::new(&session.path);
    match session.source.as_str() {
        "claude" => seshkit_stats::claude::read_observations(path),
        "codex" => seshkit_stats::codex::read_observations(path),
        "pi" => seshkit_stats::pi::read_observations(path, false),
        "antigravity" => seshkit_stats::antigravity::read_observations(path),
        "opencode" => seshkit_stats::opencode::read_observations(path, &session.id).ok(),
        _ => None,
    }
}

pub(crate) fn usage_totals_for_session(session: &SessionInfo) -> Option<(i64, i64, i64, i64)> {
    let obs = load_usage_observations_for_session(session)?;
    if obs.is_empty() {
        return None;
    }
    let recs = seshkit_stats::usage::reconcile(&obs);
    let mut input = 0i64;
    let mut output = 0i64;
    let mut cache_read = 0i64;
    let mut cache_write = 0i64;
    for r in &recs {
        if let Some(v) = r.normalized.input_total {
            input += v;
        }
        if let Some(v) = r.normalized.output_total {
            output += v;
        }
        if let Some(v) = r.normalized.cache_read {
            cache_read += v;
        }
        if let Some(v) = r.normalized.cache_write {
            cache_write += v;
        }
    }
    Some((input, output, cache_read, cache_write))
}

pub(crate) fn build_tree_rollup(
    sessions: &[SessionInfo],
    missing_sessions: usize,
    home: &Path,
    include_missing_cwd: bool,
    scan_limit: usize,
) -> Value {
    let mut total_tool_calls = 0usize;
    let mut saw_tool_data = false;
    let mut total_errors = 0usize;
    let mut total_input = 0i64;
    let mut total_output = 0i64;
    let mut total_cache_read = 0i64;
    let mut total_cache_write = 0i64;
    let mut saw_usage = false;
    let mut total_wall_ms = 0.0f64;
    let mut total_active_ms = 0.0f64;
    let mut saw_perf = false;

    for s in sessions {
        let calls = load_paired_calls_for_session(s);
        if !calls.is_empty() {
            saw_tool_data = true;
            total_tool_calls += calls.len();
            total_errors += calls
                .iter()
                .filter(|c| matches!(c.status, "error" | "denied" | "timeout"))
                .count();
        }
        if let Some((i, o, cr, cw)) = usage_totals_for_session(s) {
            saw_usage = true;
            total_input += i;
            total_output += o;
            total_cache_read += cr;
            total_cache_write += cw;
        }
        let pq = PerformanceQuery {
            home: home.to_path_buf(),
            session_ref: s.key(),
            detail: "summary".into(),
            limit: None,
            cursor: None,
            turn_id: None,
            message_id: None,
            scan_limit,
            include_missing_cwd,
        };
        if let Ok(pv) = run_performance_windowed(&pq, None) {
            let tb = &pv["summary"]["temporal_breakdown"];
            if let Some(w) = tb["wall_clock_ms"].as_f64() {
                saw_perf = true;
                total_wall_ms += w;
            }
            if let Some(a) = tb["agent_active_ms"].as_f64() {
                saw_perf = true;
                total_active_ms += a;
            }
        }
    }

    let coverage = if missing_sessions == 0 && (saw_usage || saw_tool_data) {
        "complete"
    } else if saw_usage || saw_tool_data || saw_perf {
        "partial"
    } else {
        "unknown"
    };

    json!({
        "session_count": sessions.len() + missing_sessions,
        "available_sessions": sessions.len(),
        "missing_sessions": missing_sessions,
        "total_tool_calls": saw_tool_data.then_some(total_tool_calls),
        "total_errors": saw_tool_data.then_some(total_errors),
        "total_input_tokens": saw_usage.then_some(total_input),
        "total_output_tokens": saw_usage.then_some(total_output),
        "total_cache_read_tokens": saw_usage.then_some(total_cache_read),
        "total_cache_write_tokens": saw_usage.then_some(total_cache_write),
        "total_wall_clock_ms": saw_perf.then_some(total_wall_ms),
        "total_agent_active_ms": saw_perf.then_some(total_active_ms),
        "coverage": coverage,
    })
}

pub(crate) fn parallel_map<T: Sync, U: Send>(
    items: &[T],
    max_workers: usize,
    f: impl Fn(&T) -> U + Sync,
) -> Vec<U> {
    if items.len() <= 1 || max_workers <= 1 {
        return items.iter().map(f).collect();
    }
    let workers = max_workers.min(items.len());
    let chunk_size = items.len().div_ceil(workers);
    let mut results: Vec<Vec<U>> = std::thread::scope(|scope| {
        let handles: Vec<_> = items
            .chunks(chunk_size)
            .map(|chunk| scope.spawn(|| chunk.iter().map(&f).collect::<Vec<U>>()))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("worker thread panicked"))
            .collect()
    });
    let mut out = Vec::with_capacity(items.len());
    for batch in results.drain(..) {
        out.extend(batch);
    }
    out
}

pub(crate) fn dedup_session_models(models: &[String]) -> Vec<String> {
    let has_slug = models.iter().any(|m| !m.contains(' ') && !m.contains('('));
    let mut out = Vec::new();
    for m in models {
        if has_slug && (m.contains(' ') || m.contains('(')) {
            continue;
        }
        if !out.contains(m) {
            out.push(m.clone());
        }
    }
    out
}
