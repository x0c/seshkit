//! Evaluation and telemetry subcommands: `skills`, `tools`, `mcp`, `eval`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use seshkit_core::activity::read_session_config;
use seshkit_core::commands::{resolve_ref_projected, write_safe_output_json};
use seshkit_core::mcp::{extract_mcp_for_session, summarize_mcp, McpInvocation, MCP_SCHEMA_ID};
use seshkit_core::parsers::ScanOptions;
use seshkit_core::performance::{run_performance_windowed, PerformanceQuery};
use seshkit_core::redact::redact_json_value;
use seshkit_core::relations::resolve_relation_tree;
use seshkit_core::skills::{
    load_session_skills, summarize_skills, SkillInvocation, SKILLS_SCHEMA_ID,
};
use seshkit_core::timeutil::format_message_time;
use seshkit_core::tools::{
    load_paired_calls_for_session, summarize_tools, PairedToolCall, TOOLS_SCHEMA_ID,
};
use seshkit_core::{ok, ApiError};
use seshkit_stats::eval_batch::evaluate_sessions;

use crate::args::{EvalArgs, McpArgs, SkillsArgs, ToolsArgs};
use crate::helpers::{
    build_tree_rollup, collect_tree_sessions, dedup_session_models, parallel_map,
    parse_optional_time_bounds, resolve_home, resolve_redact_options, scan_sessions_filtered,
};
use crate::schema_format::{
    collision_report_to_schema, context_space_to_schema, intervention_summary_to_schema,
    load_eval_input_and_calls, normalize_file_footprint, redaction_meta,
    reshape_tools_report_to_schema, tail_integrity_to_schema, trajectory_health_to_schema,
};

pub(crate) fn cmd_skills(args: &SkillsArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    if let Some(ref trig) = args.trigger {
        if !matches!(trig.as_str(), "explicit" | "auto" | "unknown") {
            return Err(ApiError::usage(
                "--trigger must be explicit, auto, or unknown",
            ));
        }
    }
    if !matches!(args.detail.as_str(), "summary" | "invocations") {
        return Err(ApiError::usage("--detail must be summary or invocations"));
    }
    let home = resolve_home(args.home.clone())?;
    let (since, until) = parse_optional_time_bounds(args.since.as_deref(), args.until.as_deref())?;

    if let Some(ref sref) = args.session {
        let opts = ScanOptions {
            limit: 200,
            include_missing_cwd: args.include_missing_cwd,
            home,
        };
        let session = resolve_ref_projected(sref, &opts, false)?;
        let (mut invs, available_skills) = load_session_skills(&session);
        if let Some(ref trig) = args.trigger {
            invs.retain(|i| i.trigger == trig.as_str());
        }
        let state = if invs.is_empty() {
            "empty"
        } else {
            "available"
        };
        let paired: Vec<(String, String, SkillInvocation)> = invs
            .iter()
            .cloned()
            .map(|i| (session.key(), session.source.clone(), i))
            .collect();
        let summary = summarize_skills(&paired);
        let mut payload = json!({
            "schema": SKILLS_SCHEMA_ID,
            "state": state,
            "runtime": session.source,
            "session_id": session.id,
            "invocations": invs,
            "summary": summary,
        });
        if !available_skills.is_empty() {
            payload["available_skills"] = json!(available_skills);
        }
        return Ok((payload, compact));
    }

    let (sessions, scan_errors) = scan_sessions_filtered(
        &home,
        args.runtime.as_deref(),
        args.limit,
        args.include_missing_cwd,
        args.include_ignored,
        args.root.as_deref(),
        None,
        since,
        until,
    )?;
    let per_session_skills = parallel_map(&sessions, 4, load_session_skills);
    let mut paired = Vec::new();
    let mut invocations_json = Vec::new();
    let mut avail_set = BTreeSet::new();
    for (s, (mut invs, avail)) in sessions.iter().zip(per_session_skills) {
        for sk in avail {
            avail_set.insert(sk);
        }
        if let Some(ref trig) = args.trigger {
            invs.retain(|i| i.trigger == trig.as_str());
        }
        for inv in invs {
            if args.detail == "invocations" {
                let mut v = serde_json::to_value(&inv).unwrap_or(Value::Null);
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("session_ref".into(), json!(s.key()));
                    obj.insert("runtime".into(), json!(s.source));
                }
                invocations_json.push(v);
            }
            paired.push((s.key(), s.source.clone(), inv));
        }
    }
    let summary = summarize_skills(&paired);
    let state = if paired.is_empty() {
        "empty"
    } else {
        "available"
    };
    let mut payload = json!({
        "schema": SKILLS_SCHEMA_ID,
        "state": state,
        "sessions_scanned": sessions.len(),
        "summary": summary,
    });
    if args.detail == "invocations" {
        payload["invocations"] = json!(invocations_json);
    }
    if !avail_set.is_empty() {
        payload["available_skills"] = json!(avail_set.into_iter().collect::<Vec<_>>());
    }
    if !scan_errors.is_empty() {
        payload["scan_errors"] = serde_json::to_value(scan_errors).unwrap_or_default();
    }
    Ok((payload, compact))
}

pub(crate) fn cmd_tools(args: &ToolsArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    if !matches!(args.detail.as_str(), "summary" | "calls") {
        return Err(ApiError::usage("--detail must be summary or calls"));
    }
    let home = resolve_home(args.home.clone())?;
    let (since, until) = parse_optional_time_bounds(args.since.as_deref(), args.until.as_deref())?;
    let include_calls = args.detail == "calls";
    let redact = resolve_redact_options(args.redact, args.metadata_only);

    let (mut payload, protected) = if let Some(ref sref) = args.session {
        let opts = ScanOptions {
            limit: args.limit.max(200),
            include_missing_cwd: args.include_missing_cwd,
            home: home.clone(),
        };
        let session = resolve_ref_projected(sref, &opts, false)?;
        let mut protected = Vec::new();
        let (sessions_to_scan, rel_tree_val, missing_count) = if args.include_subagents {
            let (all_sessions, _) = scan_sessions_filtered(
                &home,
                None,
                args.limit.max(200),
                args.include_missing_cwd,
                true,
                None,
                None,
                None,
                None,
            )?;
            let (tree, tree_sessions, missing) = collect_tree_sessions(&session, &all_sessions);
            (tree_sessions, Some(tree.to_schema_value()), missing)
        } else {
            (vec![session.clone()], None, 0)
        };
        let batches = parallel_map(&sessions_to_scan, 4, load_paired_calls_for_session);
        let mut all_calls: Vec<PairedToolCall> = Vec::new();
        for (s, batch) in sessions_to_scan.iter().zip(batches) {
            if !s.path.is_empty() {
                protected.push(PathBuf::from(&s.path));
            }
            all_calls.extend(batch);
        }
        let report = summarize_tools(&all_calls, sessions_to_scan.len(), include_calls);
        let raw_val = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
        let mut val =
            reshape_tools_report_to_schema(raw_val, Some(&session.source), Some(&session.id));
        if let Some(obj) = val.as_object_mut() {
            if let Some(tv) = rel_tree_val {
                obj.insert("relation_tree".into(), tv);
                obj.insert("subagent_sessions_missing".into(), json!(missing_count));
            }
        }
        (val, protected)
    } else {
        let (sessions, scan_errors) = scan_sessions_filtered(
            &home,
            args.runtime.as_deref(),
            args.limit,
            args.include_missing_cwd,
            args.include_ignored,
            args.root.as_deref(),
            None,
            since,
            until,
        )?;
        let protected: Vec<PathBuf> = sessions
            .iter()
            .filter(|s| !s.path.is_empty())
            .map(|s| PathBuf::from(&s.path))
            .collect();
        let batches = parallel_map(&sessions, 4, load_paired_calls_for_session);
        let mut all_calls = Vec::new();
        for batch in batches {
            all_calls.extend(batch);
        }
        let report = summarize_tools(&all_calls, sessions.len(), include_calls);
        let raw_val = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
        let mut val = reshape_tools_report_to_schema(raw_val, None, None);
        if let Some(obj) = val.as_object_mut() {
            if !scan_errors.is_empty() {
                obj.insert(
                    "scan_errors".into(),
                    serde_json::to_value(scan_errors).unwrap_or_default(),
                );
            }
        }
        (val, protected)
    };

    if let Some(ref ropts) = redact {
        if ropts.any_enabled() {
            redact_json_value(&mut payload, &home, ropts);
        }
    }
    if let Some(ref out_path) = args.out {
        let env = ok(&payload);
        let (written, output_bytes) =
            write_safe_output_json(out_path, &home, &protected, &env, compact)?;
        return Ok((
            json!({
                "schema": TOOLS_SCHEMA_ID,
                "output_path": written.to_string_lossy(),
                "output_bytes": output_bytes,
                "state": payload["state"],
                "session_count": payload["session_count"],
                "total_calls": payload["total_calls"],
            }),
            compact,
        ));
    }
    Ok((payload, compact))
}

pub(crate) fn cmd_mcp(args: &McpArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    if !matches!(args.detail.as_str(), "summary" | "invocations") {
        return Err(ApiError::usage("--detail must be summary or invocations"));
    }
    let home = resolve_home(args.home.clone())?;
    let (since, until) = parse_optional_time_bounds(args.since.as_deref(), args.until.as_deref())?;
    let known: BTreeSet<String> = args
        .known_servers
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let redact = resolve_redact_options(args.redact, false);

    let (mut payload, protected) = if let Some(ref sref) = args.session {
        let opts = ScanOptions {
            limit: args.limit.max(200),
            include_missing_cwd: args.include_missing_cwd,
            home: home.clone(),
        };
        let session = resolve_ref_projected(sref, &opts, false)?;
        let protected = if session.path.is_empty() {
            Vec::new()
        } else {
            vec![PathBuf::from(&session.path)]
        };
        if session.source == "cursor" {
            (
                json!({
                    "schema": MCP_SCHEMA_ID,
                    "state": "unsupported",
                    "reason": "encrypted_or_unmapped_store",
                    "runtime": session.source,
                    "session_id": session.id,
                    "invocations": [],
                    "summary": [],
                    "by_tool": [],
                }),
                protected,
            )
        } else {
            let invs = extract_mcp_for_session(&session, &known);
            let (summary, by_tool) = summarize_mcp(&invs);
            let state = if invs.is_empty() {
                "empty"
            } else {
                "available"
            };
            (
                json!({
                    "schema": MCP_SCHEMA_ID,
                    "state": state,
                    "runtime": session.source,
                    "session_id": session.id,
                    "invocations": if args.detail == "invocations" { json!(invs) } else { json!([]) },
                    "invocation_count": invs.len(),
                    "summary": summary,
                    "by_tool": by_tool,
                }),
                protected,
            )
        }
    } else {
        let (sessions, scan_errors) = scan_sessions_filtered(
            &home,
            args.runtime.as_deref(),
            args.limit,
            args.include_missing_cwd,
            args.include_ignored,
            args.root.as_deref(),
            None,
            since,
            until,
        )?;
        let protected: Vec<PathBuf> = sessions
            .iter()
            .filter(|s| !s.path.is_empty())
            .map(|s| PathBuf::from(&s.path))
            .collect();
        let mut excluded_runtimes = BTreeSet::new();
        let mut excluded_sessions = 0usize;
        let mut all_invs: Vec<McpInvocation> = Vec::new();
        let mut inv_rows = Vec::new();
        for s in &sessions {
            if s.source == "cursor" {
                excluded_runtimes.insert("cursor".to_string());
                excluded_sessions += 1;
                continue;
            }
            let invs = extract_mcp_for_session(s, &known);
            for inv in invs {
                if args.detail == "invocations" {
                    let mut v = serde_json::to_value(&inv).unwrap_or(Value::Null);
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("session_ref".into(), json!(s.key()));
                        obj.insert("runtime".into(), json!(s.source));
                    }
                    inv_rows.push(v);
                }
                all_invs.push(inv);
            }
        }
        let (summary, by_tool) = summarize_mcp(&all_invs);
        let state = if !all_invs.is_empty() {
            "available"
        } else if excluded_sessions > 0 && excluded_sessions == sessions.len() {
            "unsupported"
        } else {
            "empty"
        };
        let mut val = json!({
            "schema": MCP_SCHEMA_ID,
            "state": state,
            "sessions_scanned": sessions.len(),
            "excluded_sessions": excluded_sessions,
            "excluded_runtimes": excluded_runtimes
                .into_iter()
                .map(|rt| json!({"runtime": rt, "reason": "unsupported_native_format"}))
                .collect::<Vec<_>>(),
            "invocation_count": all_invs.len(),
            "invocations": inv_rows,
            "summary": summary,
            "by_tool": by_tool,
        });
        if !scan_errors.is_empty() {
            val["scan_errors"] = serde_json::to_value(scan_errors).unwrap_or_default();
        }
        (val, protected)
    };

    if let Some(ref ropts) = redact {
        if ropts.any_enabled() {
            redact_json_value(&mut payload, &home, ropts);
        }
    }
    if let Some(ref out_path) = args.out {
        let env = ok(&payload);
        let (written, output_bytes) =
            write_safe_output_json(out_path, &home, &protected, &env, compact)?;
        return Ok((
            json!({
                "schema": MCP_SCHEMA_ID,
                "output_path": written.to_string_lossy(),
                "output_bytes": output_bytes,
                "state": payload["state"],
                "invocation_count": payload["invocation_count"],
            }),
            compact,
        ));
    }
    Ok((payload, compact))
}

pub(crate) fn cmd_eval(args: &EvalArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let home = resolve_home(args.home.clone())?;
    let (since, until) = parse_optional_time_bounds(args.since.as_deref(), args.until.as_deref())?;
    if !args.collision_window.is_finite() || args.collision_window < 0.0 {
        return Err(ApiError::usage(
            "--collision-window must be a non-negative finite number",
        ));
    }
    let redact = resolve_redact_options(args.redact, args.metadata_only);
    let window_json = json!({
        "since": since,
        "until": until,
        "since_display": since.map(format_message_time),
        "until_display": until.map(format_message_time),
    });
    let filters_json = json!({
        "runtime": args.runtime,
        "cwd": args.cwd,
        "root": args.root,
        "include_ignored": args.include_ignored,
        "include_subagents": args.include_subagents,
    });

    let (mut payload, protected) = if let Some(ref sref) = args.session {
        let opts = ScanOptions {
            limit: args.limit.max(200),
            include_missing_cwd: args.include_missing_cwd,
            home: home.clone(),
        };
        let session = resolve_ref_projected(sref, &opts, true)?;
        let (all_sessions, scan_errors) = if args.include_subagents {
            scan_sessions_filtered(
                &home,
                None,
                args.limit.max(200),
                args.include_missing_cwd,
                true,
                None,
                None,
                None,
                None,
            )?
        } else {
            (Vec::new(), BTreeMap::new())
        };
        let (tree, tree_sessions, missing_count) = if args.include_subagents {
            collect_tree_sessions(&session, &all_sessions)
        } else {
            let t = resolve_relation_tree(&session.source, &session.id, &session.path, &[]);
            (t, vec![session.clone()], 0)
        };
        let protected: Vec<PathBuf> = tree_sessions
            .iter()
            .filter(|s| !s.path.is_empty())
            .map(|s| PathBuf::from(&s.path))
            .collect();
        let loaded = parallel_map(&tree_sessions, 4, load_eval_input_and_calls);
        let mut inputs = Vec::with_capacity(loaded.len());
        let mut all_calls = Vec::new();
        for (inp, calls) in loaded {
            inputs.push(inp);
            all_calls.extend(calls);
        }
        let batch = evaluate_sessions(&inputs, args.collision_window);
        let root_report = batch
            .sessions
            .iter()
            .find(|r| r.runtime == session.source && r.id == session.id)
            .or_else(|| batch.sessions.first());

        let tools_report = summarize_tools(&all_calls, tree_sessions.len(), false);
        let tools_val = serde_json::to_value(tools_report).unwrap_or_else(|_| json!({}));
        let norm_fp = normalize_file_footprint(
            tools_val
                .get("file_footprint")
                .cloned()
                .unwrap_or_else(|| json!({})),
        );

        let config_fp = read_session_config(&session.source, &session.id, Path::new(&session.path));
        let pq = PerformanceQuery {
            home: home.clone(),
            session_ref: session.key(),
            detail: "summary".into(),
            limit: None,
            cursor: None,
            turn_id: None,
            message_id: None,
            scan_limit: args.limit.max(200),
            include_missing_cwd: args.include_missing_cwd,
        };
        let temporal_breakdown = run_performance_windowed(&pq, None)
            .ok()
            .and_then(|v| v["summary"]["temporal_breakdown"].as_object().cloned())
            .map(Value::Object)
            .unwrap_or(Value::Null);

        let tree_rollup = if args.include_subagents {
            build_tree_rollup(
                &tree_sessions,
                missing_count,
                &home,
                args.include_missing_cwd,
                args.limit.max(200),
            )
        } else {
            Value::Null
        };

        let mut val = json!({
            "schema": "seshkit.eval-summary/v1",
            "state": if root_report.is_some() { "available" } else { "empty" },
            "scope": "session",
            "coverage": "partial",
            "session_ref": session.key(),
            "runtime": session.source,
            "window": window_json,
            "filters": filters_json,
            "redaction": redaction_meta(&redact),
            "config_fingerprint": config_fp,
            "temporal_breakdown": temporal_breakdown,
            "tool_output_bloat": tools_val.get("bloat_top_outputs").cloned().unwrap_or_else(|| json!([])),
            "file_footprint": norm_fp,
            "relation_tree": tree.to_schema_value(),
            "collisions": collision_report_to_schema(&batch.collisions),
        });
        if let Some(rr) = root_report {
            val["context_space"] = context_space_to_schema(&rr.context_space);
            val["trajectory_health"] = trajectory_health_to_schema(&rr.trajectory_health);
            val["tail_integrity"] = tail_integrity_to_schema(&rr.tail_integrity);
            val["intervention_summary"] = intervention_summary_to_schema(&rr.interventions);
        }
        if !tree_rollup.is_null() {
            val["tree_rollup"] = tree_rollup;
        }
        if !scan_errors.is_empty() {
            val["scan_errors"] = serde_json::to_value(scan_errors).unwrap_or_default();
        }
        (val, protected)
    } else {
        let (sessions, scan_errors) = scan_sessions_filtered(
            &home,
            args.runtime.as_deref(),
            args.limit,
            args.include_missing_cwd,
            args.include_ignored,
            args.root.as_deref(),
            args.cwd.as_deref(),
            since,
            until,
        )?;
        let protected: Vec<PathBuf> = sessions
            .iter()
            .filter(|s| !s.path.is_empty())
            .map(|s| PathBuf::from(&s.path))
            .collect();
        let loaded = parallel_map(&sessions, 4, load_eval_input_and_calls);
        let mut inputs = Vec::with_capacity(loaded.len());
        let mut all_calls = Vec::new();
        for (inp, calls) in loaded {
            inputs.push(inp);
            all_calls.extend(calls);
        }
        let batch = evaluate_sessions(&inputs, args.collision_window);
        let tools_report = summarize_tools(&all_calls, sessions.len(), false);
        let tools_val = serde_json::to_value(tools_report).unwrap_or_else(|_| json!({}));
        let norm_fp = normalize_file_footprint(
            tools_val
                .get("file_footprint")
                .cloned()
                .unwrap_or_else(|| json!({})),
        );

        let mut dedup_by_model: BTreeMap<String, usize> = BTreeMap::new();
        let session_entries: Vec<Value> = batch
            .sessions
            .iter()
            .map(|r| {
                let models = dedup_session_models(&r.models);
                for m in &models {
                    *dedup_by_model.entry(m.clone()).or_insert(0) += 1;
                }
                json!({
                    "runtime": r.runtime,
                    "id": r.id,
                    "cwd": if r.cwd.is_empty() { Value::Null } else { json!(r.cwd) },
                    "model": models.first().cloned(),
                    "loop_count": r.loop_count,
                    "terminal_status": r.tail_integrity.evidence_ladder.terminal_status,
                    "terminal_error_kind": r.tail_integrity.evidence_ladder.terminal_error_kind,
                    "context_space": context_space_to_schema(&r.context_space),
                    "trajectory_health": trajectory_health_to_schema(&r.trajectory_health),
                    "tail_integrity": tail_integrity_to_schema(&r.tail_integrity),
                    "intervention_summary": intervention_summary_to_schema(&r.interventions),
                })
            })
            .collect();
        let t = &batch.totals;
        let totals_json = json!({
            "session_count": t.session_count,
            "by_runtime": t.by_runtime,
            "by_model": dedup_by_model,
            "by_terminal_status": t.by_terminal_status,
            "by_error_kind": t.by_error_kind,
            "median_loops": t.median_loops,
            "p90_loops": t.p90_loops,
            "verification_omission_rate": t.verification_omission_rate,
            "mean_cache_hit_rate": t.mean_cache_hit_rate,
            "total_collisions": t.total_collisions,
        });
        let mut val = json!({
            "schema": "seshkit.eval-summary/v1",
            "state": if session_entries.is_empty() { "empty" } else { "available" },
            "scope": "batch",
            "coverage": if session_entries.is_empty() { "not_recorded" } else { "partial" },
            "session_ref": Value::Null,
            "window": window_json,
            "filters": filters_json,
            "redaction": redaction_meta(&redact),
            "tool_output_bloat": tools_val.get("bloat_top_outputs").cloned().unwrap_or_else(|| json!([])),
            "file_footprint": norm_fp,
            "collisions": collision_report_to_schema(&batch.collisions),
            "sessions": session_entries,
            "totals": totals_json,
        });
        if !scan_errors.is_empty() {
            val["scan_errors"] = serde_json::to_value(scan_errors).unwrap_or_default();
        }
        (val, protected)
    };

    if let Some(ref ropts) = redact {
        if ropts.any_enabled() {
            redact_json_value(&mut payload, &home, ropts);
        }
    }
    if let Some(ref out_path) = args.out {
        let env = ok(&payload);
        let (written, output_bytes) =
            write_safe_output_json(out_path, &home, &protected, &env, compact)?;
        return Ok((
            json!({
                "schema": "seshkit.eval-summary/v1",
                "scope": payload["scope"],
                "state": payload["state"],
                "output_path": written.to_string_lossy(),
                "output_bytes": output_bytes,
            }),
            compact,
        ));
    }
    Ok((payload, compact))
}
