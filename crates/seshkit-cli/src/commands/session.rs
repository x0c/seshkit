//! Session discovery, reading, export, and share subcommands.

use std::path::PathBuf;
use std::process::ExitCode;

use serde_json::{json, Value};
use seshkit_core::activity::{
    read_activity, read_message_evidence, read_session_config, MESSAGE_EVIDENCE_SCHEMA,
};
use seshkit_core::atif::{export_session_atif_v2, render_atif_ndjson, AtifExportOptions};
use seshkit_core::commands::{
    read_history, resolve_ref_projected, run_export, run_list, run_search, run_show,
    write_safe_output_json, write_safe_output_text, ExportQuery, ListQuery, SearchQuery, ShowQuery,
};
use seshkit_core::models::ConversationMessage;
use seshkit_core::parsers::ScanOptions;
use seshkit_core::redact::{redact_json_value, RedactOptions};
use seshkit_core::relations::{read_relations, resolve_relation_tree, RELATIONS_SCHEMA};
use seshkit_core::transcript::{
    load_events_at, run_share, ShareQuery, TranscriptEvent, TRANSCRIPT_SCHEMA_ID,
};
use seshkit_core::{ok, ApiError, EXIT_ERROR, EXIT_OK};

use crate::args::{
    ExportArgs, HistoryView, ListArgs, ReadHistoryArgs, SearchArgs, ShareArgs, ShowArgs,
};
use crate::helpers::{
    emit_err, emit_ok, parse_optional_time_bounds, resolve_home, resolve_redact_options,
    scan_sessions_filtered,
};

pub(crate) fn cmd_list(args: &ListArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let query = ListQuery {
        home: resolve_home(args.home.clone())?,
        runtime: args.runtime.clone(),
        status: args.status.clone(),
        cwd: args.cwd.clone(),
        root: args.root.clone(),
        include_ignored: args.include_ignored,
        live_only: args.live,
        limit: args.limit,
        top: args.top,
        include_missing_cwd: args.include_missing_cwd,
        compact,
        fields: args.fields.clone(),
    };
    Ok((run_list(&query)?, compact))
}

pub(crate) fn cmd_search(args: &SearchArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let query = SearchQuery {
        home: resolve_home(args.home.clone())?,
        keywords: args.keywords.clone(),
        runtime: args.runtime.clone(),
        deep: args.deep,
        live_only: args.live,
        limit: args.limit,
        top: args.top,
        include_missing_cwd: args.include_missing_cwd,
        compact,
        fields: args.fields.clone(),
    };
    Ok((run_search(&query)?, compact))
}

pub(crate) fn cmd_read_history(
    args: &ReadHistoryArgs,
) -> Result<(serde_json::Value, bool), ApiError> {
    let data = match args.view {
        HistoryView::Conversation => {
            if args.limit_events.is_some() {
                return Err(ApiError::usage("--limit-events requires --view transcript"));
            }
            let messages = read_history(&args.runtime, &args.id, &args.path, args.include_errors)?
                .into_iter()
                .map(ConversationMessage::into_cli_json)
                .collect::<Vec<_>>();
            serde_json::json!({"messages": messages})
        }
        HistoryView::Activity => {
            if args.limit_events.is_some() || args.include_errors {
                return Err(ApiError::usage(
                    "--view activity does not accept --limit-events or --include-errors",
                ));
            }
            let snapshot =
                read_activity(&args.runtime, &args.id, std::path::Path::new(&args.path))?;
            let mut val = serde_json::to_value(snapshot)
                .map_err(|e| ApiError::new("serialization_failed", e.to_string(), EXIT_ERROR))?;
            if args.include_config {
                let fp =
                    read_session_config(&args.runtime, &args.id, std::path::Path::new(&args.path));
                if let Some(obj) = val.as_object_mut() {
                    obj.insert(
                        "config".to_string(),
                        serde_json::to_value(fp).unwrap_or(Value::Null),
                    );
                }
            }
            val
        }
        HistoryView::Relations => {
            if args.limit_events.is_some() || args.include_errors {
                return Err(ApiError::usage(
                    "--view relations does not accept --limit-events or --include-errors",
                ));
            }
            let relations = read_relations(&args.runtime, &args.id, &args.path)?;
            let mut val = serde_json::json!({"schema": RELATIONS_SCHEMA, "runtime": args.runtime, "id": args.id,
                "count": relations.len(), "relations": relations});
            if args.tree {
                let tree = resolve_relation_tree(&args.runtime, &args.id, &args.path, &[]);
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("tree".to_string(), tree.to_schema_value());
                }
            }
            val
        }
        HistoryView::MessageEvidence => {
            if args.limit_events.is_some() {
                return Err(ApiError::usage("--limit-events requires --view transcript"));
            }
            let messages =
                read_message_evidence(&args.runtime, &args.id, &args.path, args.include_errors)?;
            serde_json::json!({"schema": MESSAGE_EVIDENCE_SCHEMA, "runtime": args.runtime, "id": args.id,
                "count": messages.len(), "messages": messages})
        }
        HistoryView::Transcript => {
            if args.include_errors {
                return Err(ApiError::usage(
                    "--include-errors applies to message views; transcript preserves error events",
                ));
            }
            let events = load_events_at(&args.runtime, &args.id, &args.path, true)?;
            let total = events.len();
            let events = events
                .into_iter()
                .take(args.limit_events.unwrap_or(total))
                .map(TranscriptEvent::into_json)
                .collect::<Vec<_>>();
            serde_json::json!({
                "schema": TRANSCRIPT_SCHEMA_ID, "count": events.len(), "total": total,
                "truncated": events.len() < total, "events": events,
            })
        }
    };
    Ok((data, args.compact))
}

pub(crate) fn cmd_show(args: &ShowArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let query = ShowQuery {
        home: resolve_home(args.home.clone())?,
        session_ref: args.session.clone(),
        limit: args.limit,
        messages: args.messages,
        full: args.full,
        include_errors: args.include_errors,
        include_missing_cwd: args.include_missing_cwd,
        redact: resolve_redact_options(args.redact, args.metadata_only),
        compact,
        fields: args.fields.clone(),
        out: args.out.clone(),
    };
    Ok((run_show(&query)?, compact))
}

pub(crate) fn cmd_export_atif(args: &ExportArgs) -> ExitCode {
    let compact = args.compact || args.json;
    let home = match resolve_home(args.home.clone()) {
        Ok(h) => h,
        Err(e) => return emit_err(&e, compact),
    };
    let (since, until) =
        match parse_optional_time_bounds(args.since.as_deref(), args.until.as_deref()) {
            Ok(pair) => pair,
            Err(e) => return emit_err(&e, compact),
        };
    let (mut sessions, _scan_errors) = match scan_sessions_filtered(
        &home,
        args.runtime.as_deref(),
        args.limit,
        args.include_missing_cwd,
        args.include_ignored,
        args.root.as_deref(),
        args.cwd.as_deref(),
        since,
        until,
    ) {
        Ok(res) => res,
        Err(e) => return emit_err(&e, compact),
    };
    if let Some(ref st) = args.status {
        sessions.retain(|s| seshkit_core::models::status_label(&s.status_tag) == st.as_str());
    }
    sessions.sort_by(|a, b| a.mtime.total_cmp(&b.mtime));
    let redact =
        resolve_redact_options(args.redact, args.metadata_only).unwrap_or_else(RedactOptions::none);
    let atif_opts = AtifExportOptions {
        home: home.clone(),
        redact: redact.clone(),
        include_thinking: !redact.metadata_only,
        include_tool_outputs: !redact.metadata_only,
    };
    let mut all_records = Vec::new();
    let mut protected = Vec::new();
    let mut load_errors = Vec::new();
    for s in &sessions {
        if !s.path.is_empty() {
            protected.push(PathBuf::from(&s.path));
        }
        match export_session_atif_v2(s, &atif_opts) {
            Ok(mut recs) => all_records.append(&mut recs),
            Err(e) => load_errors.push(json!({
                "id": s.id,
                "runtime": s.source,
                "error": e.message,
            })),
        }
    }
    let ndjson = render_atif_ndjson(&all_records);
    if let Some(ref out_path) = args.out {
        return match write_safe_output_text(out_path, &home, &protected, &ndjson) {
            Ok((written, output_bytes)) => emit_ok(
                json!({
                    "format": "atif-v2",
                    "schema_version": seshkit_core::atif::ATIF_SCHEMA_VERSION,
                    "output_path": written.to_string_lossy(),
                    "output_bytes": output_bytes,
                    "session_count": sessions.len() - load_errors.len(),
                    "record_count": all_records.len(),
                    "load_error_count": load_errors.len(),
                }),
                compact,
            ),
            Err(e) => emit_err(&e, compact),
        };
    }
    use std::io::Write;
    let mut stdout = std::io::BufWriter::with_capacity(64 * 1024, std::io::stdout().lock());
    match stdout
        .write_all(ndjson.as_bytes())
        .and_then(|()| stdout.flush())
    {
        Ok(()) => ExitCode::from(EXIT_OK as u8),
        Err(e) => {
            eprintln!("seshkit: failed to write ATIF NDJSON: {e}");
            ExitCode::from(EXIT_ERROR as u8)
        }
    }
}

pub(crate) fn cmd_export(args: &ExportArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let (since, until) = parse_optional_time_bounds(args.since.as_deref(), args.until.as_deref())?;
    let query = ExportQuery {
        home: resolve_home(args.home.clone())?,
        runtime: args.runtime.clone(),
        since,
        until,
        status: args.status.clone(),
        cwd: args.cwd.clone(),
        root: args.root.clone(),
        include_ignored: args.include_ignored,
        limit: args.limit,
        include_errors: args.include_errors,
        include_missing_cwd: args.include_missing_cwd,
        redact: resolve_redact_options(args.redact, args.metadata_only),
        compact,
        out: args.out.clone(),
    };
    Ok((run_export(&query)?, compact))
}

pub(crate) fn cmd_share_atif(args: &ShareArgs) -> ExitCode {
    let compact = args.compact || args.json;
    let home = match resolve_home(args.home.clone()) {
        Ok(h) => h,
        Err(e) => return emit_err(&e, compact),
    };
    let opts = ScanOptions {
        limit: args.limit,
        include_missing_cwd: args.include_missing_cwd,
        home: home.clone(),
    };
    let session = match resolve_ref_projected(&args.session, &opts, false) {
        Ok(s) => s,
        Err(e) => return emit_err(&e, compact),
    };
    let redact =
        resolve_redact_options(args.redact, args.metadata_only).unwrap_or_else(RedactOptions::none);
    let atif_opts = AtifExportOptions {
        home: home.clone(),
        redact: redact.clone(),
        include_thinking: !redact.metadata_only,
        include_tool_outputs: !redact.metadata_only,
    };
    let records = match export_session_atif_v2(&session, &atif_opts) {
        Ok(r) => r,
        Err(e) => return emit_err(&e, compact),
    };
    let ndjson = render_atif_ndjson(&records);
    if let Some(ref out_path) = args.out {
        let protected = if session.path.is_empty() {
            Vec::new()
        } else {
            vec![PathBuf::from(&session.path)]
        };
        return match write_safe_output_text(out_path, &home, &protected, &ndjson) {
            Ok((written, output_bytes)) => emit_ok(
                json!({
                    "format": "atif-v2",
                    "schema_version": seshkit_core::atif::ATIF_SCHEMA_VERSION,
                    "session_ref": session.key(),
                    "output_path": written.to_string_lossy(),
                    "output_bytes": output_bytes,
                    "record_count": records.len(),
                }),
                compact,
            ),
            Err(e) => emit_err(&e, compact),
        };
    }
    use std::io::Write;
    let mut stdout = std::io::BufWriter::with_capacity(64 * 1024, std::io::stdout().lock());
    match stdout
        .write_all(ndjson.as_bytes())
        .and_then(|()| stdout.flush())
    {
        Ok(()) => ExitCode::from(EXIT_OK as u8),
        Err(e) => {
            eprintln!("seshkit: failed to write ATIF NDJSON: {e}");
            ExitCode::from(EXIT_ERROR as u8)
        }
    }
}

pub(crate) fn cmd_share(args: &ShareArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let home = resolve_home(args.home.clone())?;
    let redact = resolve_redact_options(args.redact, args.metadata_only);
    if let Some(ref ropts) = redact {
        let query = ShareQuery {
            home: home.clone(),
            session_ref: args.session.clone(),
            limit: args.limit,
            include_missing_cwd: args.include_missing_cwd,
            compact,
            out: None,
        };
        let mut payload = run_share(&query)?;
        redact_json_value(&mut payload, &home, ropts);
        if let Some(ref out_path) = args.out {
            let scan_opts = ScanOptions {
                limit: args.limit,
                include_missing_cwd: args.include_missing_cwd,
                home: home.clone(),
            };
            let session = resolve_ref_projected(&args.session, &scan_opts, false)?;
            let protected = if session.path.is_empty() {
                Vec::new()
            } else {
                vec![PathBuf::from(&session.path)]
            };
            let env = ok(&payload);
            let (written, output_bytes) =
                write_safe_output_json(out_path, &home, &protected, &env, compact)?;
            let mut summary = json!({
                "schema": TRANSCRIPT_SCHEMA_ID,
                "runtime": session.source,
                "id": session.id,
                "output_path": written.to_string_lossy(),
                "output_bytes": output_bytes,
                "event_count": payload["event_count"],
                "counts": payload["counts"],
                "events_omitted": true,
            });
            redact_json_value(&mut summary, &home, ropts);
            return Ok((summary, compact));
        }
        return Ok((payload, compact));
    }
    let query = ShareQuery {
        home,
        session_ref: args.session.clone(),
        limit: args.limit,
        include_missing_cwd: args.include_missing_cwd,
        compact,
        out: args.out.clone(),
    };
    Ok((run_share(&query)?, compact))
}
