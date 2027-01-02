//! System, stats, streaming, and metadata subcommands.

use std::path::Path;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::json;
use seshkit_core::commands::{cwd_matches_root, resolve_ref_projected};
use seshkit_core::describe::{describe_all, describe_command};
use seshkit_core::parsers::ScanOptions;
use seshkit_core::performance::{run_performance_windowed, PerformanceQuery, PerformanceWindow};
use seshkit_core::stream::{run_stream, stream_error_record, StreamQuery};
use seshkit_core::timeutil::{format_message_time, parse_time_bound};
use seshkit_core::upgrade::{run_upgrade, UpgradeQuery};
use seshkit_core::verify::{run_verify, VerifyQuery};
use seshkit_core::{ApiError, EXIT_ERROR, EXIT_OK, TOOL_VERSION};
use seshkit_stats::ledger::{
    build_stats_ledger, rollup_projects, summarize_session, union_seconds, SessionSummary,
    StatsGroupBy, StatsParams, StatsQuery, StatsTotals, StatsWindow, ACTIVE_GAP, EVENT_TAIL,
    STATS_SCHEMA_ID,
};
use seshkit_stats::usage_report::{run_usage, UsageQuery};
use seshkit_stats::{collect, Window};

use crate::args::{
    DescribeArgs, PerformanceArgs, StatsArgs, StreamArgs, UpgradeArgs, UsageArgs, VerifyArgs,
    VersionArgs, STATS_DEFAULT_SINCE_SECONDS,
};
use crate::helpers::{
    build_tree_rollup, collect_tree_sessions, parse_optional_time_bounds, resolve_home,
    scan_sessions_filtered,
};

pub(crate) fn cmd_verify(args: &VerifyArgs) -> Result<(serde_json::Value, bool, i32), ApiError> {
    if args.sample < 0 {
        return Err(ApiError::usage("--sample must be zero or greater"));
    }
    let compact = args.compact || args.json;
    let query = VerifyQuery {
        home: resolve_home(args.home.clone())?,
        runtimes: args.runtime.clone(),
        sample: args.sample as usize,
        include_missing_cwd: args.include_missing_cwd,
    };
    let (report, passed) = run_verify(&query)?;
    Ok((report, compact, if passed { EXIT_OK } else { EXIT_ERROR }))
}

pub(crate) fn cmd_usage(args: &UsageArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let home = resolve_home(args.home.clone())?;
    let query = UsageQuery {
        home: home.clone(),
        session_ref: args.session.clone(),
        detail: args.detail.clone(),
        limit: args.limit,
        cursor: args.cursor.clone(),
        turn_id: args.turn_id.clone(),
        message_id: args.message_id.clone(),
        models: args.models.clone(),
        active_branch: args.view == "active-branch",
        scan_limit: args.scan_limit,
        include_missing_cwd: args.include_missing_cwd,
    };
    let mut payload = run_usage(&query)?;
    if args.include_subagents {
        let opts = ScanOptions {
            limit: args.scan_limit,
            include_missing_cwd: args.include_missing_cwd,
            home: home.clone(),
        };
        let session = resolve_ref_projected(&args.session, &opts, false)?;
        let (all_sessions, _) = scan_sessions_filtered(
            &home,
            None,
            args.scan_limit,
            args.include_missing_cwd,
            true,
            None,
            None,
            None,
            None,
        )?;
        let (tree, tree_sessions, missing_count) = collect_tree_sessions(&session, &all_sessions);
        let rollup = build_tree_rollup(
            &tree_sessions,
            missing_count,
            &home,
            args.include_missing_cwd,
            args.scan_limit,
        );
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("relation_tree".into(), tree.to_schema_value());
            obj.insert("tree_rollup".into(), rollup);
        }
    }
    Ok((payload, compact))
}

pub(crate) fn cmd_performance(
    args: &PerformanceArgs,
) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let (after_ts, before_ts) =
        parse_optional_time_bounds(args.after_ts.as_deref(), args.before_ts.as_deref())?;
    let window = if args.after_seq.is_some()
        || args.before_seq.is_some()
        || after_ts.is_some()
        || before_ts.is_some()
    {
        Some(PerformanceWindow {
            after_ts,
            before_ts,
            after_seq: args.after_seq,
            before_seq: args.before_seq,
        })
    } else {
        None
    };
    let query = PerformanceQuery {
        home: resolve_home(args.home.clone())?,
        session_ref: args.session.clone(),
        detail: args.detail.clone(),
        limit: args.limit,
        cursor: args.cursor.clone(),
        turn_id: args.turn_id.clone(),
        message_id: args.message_id.clone(),
        scan_limit: args.scan_limit,
        include_missing_cwd: args.include_missing_cwd,
    };
    Ok((run_performance_windowed(&query, window)?, compact))
}

pub(crate) fn cmd_upgrade(args: &UpgradeArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let query = UpgradeQuery {
        dry_run: args.dry_run,
        offline: args.offline,
    };
    Ok((run_upgrade(&query)?, compact))
}

pub(crate) fn cmd_stream(args: &StreamArgs) -> ExitCode {
    let home = match resolve_home(args.home.clone()) {
        Ok(h) => h,
        Err(e) => {
            let rec = stream_error_record(&args.session, &e);
            if let Ok(line) = serde_json::to_string(&rec) {
                println!("{line}");
            }
            return ExitCode::from(e.exit_code as u8);
        }
    };
    let query = StreamQuery {
        home,
        session_ref: args.session.clone(),
        once: args.once,
        unbounded: args.unbounded,
        timeout_secs: args.timeout,
        max_events: args.max_events,
        max_records: args.max_records,
        max_bytes: args.max_bytes,
        poll_interval_ms: args
            .interval
            .map_or(args.poll_interval_ms, |s| (s * 1000.0) as u64),
        polls: args.polls.map(|n| n as usize),
        cursor: args.cursor.clone(),
        scan_limit: args.limit,
        include_missing_cwd: args.include_missing_cwd,
    };
    let mut stdout = std::io::stdout().lock();
    match run_stream(&query, &mut stdout) {
        Ok(()) => ExitCode::from(EXIT_OK as u8),
        Err(e) => {
            let rec = stream_error_record(&args.session, &e);
            if let Ok(line) = serde_json::to_string(&rec) {
                println!("{line}");
            }
            ExitCode::from(e.exit_code as u8)
        }
    }
}

pub(crate) fn cmd_version(args: &VersionArgs) -> Result<(serde_json::Value, bool), ApiError> {
    Ok((
        serde_json::json!({
            "name": "seshkit",
            "version": TOOL_VERSION,
        }),
        args.compact || args.json,
    ))
}

pub(crate) fn cmd_describe(args: &DescribeArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let data = match &args.command {
        Some(target) => describe_command(target)?,
        None => describe_all(),
    };
    Ok((data, false))
}

pub(crate) fn cmd_stats(args: &StatsArgs) -> Result<(serde_json::Value, bool), ApiError> {
    if args.detail != "summary" {
        return Err(ApiError::usage("--detail v1 supports summary only"));
    }
    if args.limit.is_some() || args.cursor.is_some() {
        return Err(ApiError::usage(
            "--limit/--cursor are only valid with --detail <kind>; v1 supports summary only",
        ));
    }
    let by = match args.by.as_str() {
        "session" => StatsGroupBy::Session,
        "project" => StatsGroupBy::Project,
        _ => return Err(ApiError::usage("--by must be session or project")),
    };
    let top = match args.top {
        Some(n) if n < 0 => return Err(ApiError::usage("--top must be zero or greater")),
        Some(n) => Some(n as usize),
        None => None,
    };

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);

    let since = if args.since.is_empty() {
        now - STATS_DEFAULT_SINCE_SECONDS
    } else {
        parse_time_bound(&args.since, false, now)?
    };
    let until = match &args.until {
        Some(raw) => parse_time_bound(raw, true, now)?,
        None => now,
    };
    if since > until {
        return Err(ApiError::usage("since is later than until"));
    }

    let home = resolve_home(args.home.clone())?;
    let data = if args.include_ignored || args.root.is_some() {
        let prev_env = std::env::var_os("SESHKIT_INCLUDE_EPHEMERAL");
        if args.include_ignored {
            std::env::set_var("SESHKIT_INCLUDE_EPHEMERAL", "1");
        }
        let window = Window {
            start: since,
            end: until,
            full: false,
        };
        let raw_sessions = collect(&home, &window);
        if args.include_ignored {
            match prev_env {
                Some(v) => std::env::set_var("SESHKIT_INCLUDE_EPHEMERAL", v),
                None => std::env::remove_var("SESHKIT_INCLUDE_EPHEMERAL"),
            }
        }
        let cwd_needle = args.cwd.as_deref().map(str::to_lowercase);
        let mut summaries: Vec<SessionSummary> = Vec::new();
        let mut clipped_all: Vec<(f64, f64)> = Vec::new();
        for raw in raw_sessions {
            let cwd = raw.cwd.unwrap_or_default();
            if !args.include_missing_cwd && (cwd.is_empty() || !Path::new(&cwd).is_dir()) {
                continue;
            }
            if let Some(reason) = raw.excluded {
                if !((args.include_missing_cwd && reason == "missing_cwd")
                    || (args.include_ignored && reason == "ephemeral_marker"))
                {
                    continue;
                }
            }
            if !cwd_matches_root(&cwd, args.root.as_deref()) {
                continue;
            }
            if let Some(ref needle) = cwd_needle {
                if !cwd.to_lowercase().contains(needle) {
                    continue;
                }
            }
            let cwd_display = seshkit_core::models::display_cwd(&cwd, &home);
            let short_id: String = raw.id.chars().take(8).collect();
            let summary = summarize_session(
                raw.runtime.id(),
                &raw.id,
                &short_id,
                &cwd,
                &cwd_display,
                &raw.activity,
                since,
                until,
                raw.excluded.map(str::to_string),
                "complete",
            );
            if summary.activity_count == 0 || summary.intervals.is_empty() {
                continue;
            }
            clipped_all.extend_from_slice(&summary.intervals);
            summaries.push(summary);
        }
        summaries.sort_by(|a, b| {
            b.active_seconds
                .total_cmp(&a.active_seconds)
                .then_with(|| a.id.cmp(&b.id))
        });
        let totals = StatsTotals {
            session_count: summaries.len(),
            active_seconds_sum: summaries.iter().map(|s| s.active_seconds).sum(),
            active_seconds_union: union_seconds(&clipped_all),
        };
        let (rows_key, rows_val) = match by {
            StatsGroupBy::Session => {
                let mut rows = summaries;
                if let Some(n) = top {
                    rows.truncate(n);
                }
                ("sessions", serde_json::to_value(rows).unwrap_or_default())
            }
            StatsGroupBy::Project => {
                let mut rows = rollup_projects(&summaries);
                rows.sort_by(|a, b| {
                    b.active_seconds_sum
                        .total_cmp(&a.active_seconds_sum)
                        .then_with(|| a.cwd.cmp(&b.cwd))
                });
                if let Some(n) = top {
                    rows.truncate(n);
                }
                ("projects", serde_json::to_value(rows).unwrap_or_default())
            }
        };
        let mut out = json!({
            "schema": STATS_SCHEMA_ID,
            "backend": "native",
            "window": StatsWindow {
                since,
                until,
                since_display: format_message_time(since),
                until_display: format_message_time(until),
            },
            "params": StatsParams {
                active_gap: ACTIVE_GAP,
                event_tail: EVENT_TAIL,
            },
            "by": by.as_str(),
            "totals": totals,
        });
        out[rows_key] = rows_val;
        out
    } else {
        let query = StatsQuery {
            home: &home,
            since,
            until,
            by,
            top,
            cwd_filter: args.cwd.as_deref(),
            include_missing_cwd: args.include_missing_cwd,
        };
        build_stats_ledger(&query)
    };
    Ok((data, args.compact || args.json))
}
