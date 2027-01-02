//! ATIF v2.0 (`.atif.jsonl`) trajectory exporter.
//!
//! Emits NDJSON records matching the ATIF-v2.0 `trajectories` document type:
//! line 1 `meta`, followed by `session`, `trajectory` (with `final_metrics`),
//! and contiguous `step` records (`step_id: 1..N`).

use std::collections::HashMap;
use std::path::Path;

use serde_json::{json, Value};

use crate::envelope::{ApiError, TOOL_VERSION};
use crate::models::SessionInfo;
use crate::redact::{redact_json_value, RedactOptions};
use crate::tools::{
    args_hash, canonical_tool_kind, classify_shell_error, extract_exit_code,
    extract_file_path_from_input, json_byte_size, normalize_path_against_cwd,
};

pub const ATIF_SCHEMA_VERSION: &str = "ATIF-v2.0";
pub const ATIF_DOCUMENT_TYPE: &str = "trajectories";

#[derive(Debug, Clone)]
pub struct AtifExportOptions {
    pub home: std::path::PathBuf,
    pub redact: RedactOptions,
    pub include_thinking: bool,
    pub include_tool_outputs: bool,
}

impl Default for AtifExportOptions {
    fn default() -> Self {
        Self {
            home: crate::paths::home_dir().unwrap_or_default(),
            redact: RedactOptions::default(),
            include_thinking: true,
            include_tool_outputs: true,
        }
    }
}

fn ts_to_rfc3339(ts: Option<f64>) -> Option<String> {
    let t = ts?;
    if !t.is_finite() || t <= 0.0 {
        return None;
    }
    let nanos = (t * 1e9).round() as i128;
    let dt = time::OffsetDateTime::from_unix_timestamp_nanos(nanos).ok()?;
    dt.format(&time::format_description::well_known::Rfc3339)
        .ok()
}

fn value_to_text(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|i| i.get("text").and_then(Value::as_str).or_else(|| i.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
    }
}

struct PairedResult<'a> {
    ts: Option<f64>,
    status: &'static str,
    output: Option<&'a Value>,
}

fn norm_status(raw: Option<&str>) -> &'static str {
    match raw.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "ok" | "completed" | "done" | "succeeded" | "success" => "ok",
        "denied" | "rejected" | "permission_denied" => "denied",
        "timeout" | "timed_out" => "timeout",
        "error" | "failed" | "invalid" => "error",
        _ => "ok",
    }
}

fn add_opt_u64(dst: &mut u64, src: Option<u64>) {
    if let Some(v) = src {
        *dst = dst.saturating_add(v);
    }
}

/// Convert a serialized `ActivitySnapshot` JSON value into ATIF-v2.0 records.
pub fn export_activity_atif_v2(
    snap: &Value,
    session: &SessionInfo,
    opts: &AtifExportOptions,
) -> Vec<Value> {
    let events = snap
        .get("events")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut results_by_id: HashMap<&str, PairedResult<'_>> = HashMap::new();
    for ev in events {
        if ev.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }
        let Some(cid) = ev
            .get("call_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let status_str = ev
            .get("result")
            .and_then(|r| r.get("status"))
            .and_then(Value::as_str)
            .or_else(|| ev.get("status").and_then(Value::as_str));
        let output = ev.get("raw_output").or_else(|| ev.get("output"));
        results_by_id.insert(
            cid,
            PairedResult {
                ts: ev.get("ts").and_then(Value::as_f64),
                status: norm_status(status_str),
                output,
            },
        );
    }

    let mut steps: Vec<Value> = Vec::new();
    let mut step_id = 0usize;
    let mut first_ts: Option<f64> = None;
    let mut last_ts: Option<f64> = None;

    let mut total_input_tokens = 0u64;
    let mut total_output_tokens = 0u64;
    let mut total_cache_read_tokens = 0u64;
    let mut total_cache_write_tokens = 0u64;
    let mut total_reasoning_tokens = 0u64;
    let mut has_any_usage = false;
    let mut total_actions = 0usize;
    let mut errored_actions = 0usize;
    let mut compaction_count = 0usize;
    let mut primary_model = session.models.first().cloned();

    // Builder buffer for grouping consecutive agent events within one turn/step.
    let mut current_agent_content: Vec<Value> = Vec::new();
    let mut current_agent_actions: Vec<Value> = Vec::new();
    let mut current_agent_metrics: Option<Value> = None;
    let mut current_agent_ts: Option<f64> = None;
    let mut current_agent_turn: Option<String> = None;

    let flush_agent = |step_id: &mut usize,
                       steps: &mut Vec<Value>,
                       content: &mut Vec<Value>,
                       actions: &mut Vec<Value>,
                       metrics: &mut Option<Value>,
                       ts: &mut Option<f64>,
                       turn: &mut Option<String>| {
        if content.is_empty() && actions.is_empty() && metrics.is_none() {
            return;
        }
        *step_id += 1;
        let mut step = json!({
            "step_id": *step_id,
            "source": "agent",
            "content": std::mem::take(content),
            "actions": std::mem::take(actions),
        });
        if let Some(rfc) = ts_to_rfc3339(ts.take()) {
            step["timestamp"] = Value::String(rfc);
        }
        if let Some(tid) = turn.take() {
            step["turn_id"] = Value::String(tid);
        }
        if let Some(m) = metrics.take() {
            step["metrics"] = m;
        }
        steps.push(json!({"type": "step", "step": step}));
    };

    for ev in events {
        let et = ev.get("type").and_then(Value::as_str).unwrap_or("");
        let ts = ev.get("ts").and_then(Value::as_f64);
        let turn_id = ev
            .get("turn_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(t) = ts {
            if t.is_finite() && t > 0.0 {
                first_ts = Some(first_ts.map_or(t, |c| c.min(t)));
                last_ts = Some(last_ts.map_or(t, |c| c.max(t)));
            }
        }

        if let Some(usage) = ev.get("usage").and_then(Value::as_object) {
            has_any_usage = true;
            if primary_model.is_none() {
                primary_model = usage
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            let inp = usage.get("input_tokens").and_then(Value::as_u64);
            let outp = usage.get("output_tokens").and_then(Value::as_u64);
            let cr = usage.get("cache_read_tokens").and_then(Value::as_u64);
            let cw = usage.get("cache_write_tokens").and_then(Value::as_u64);
            let reas = usage.get("reasoning_tokens").and_then(Value::as_u64);
            add_opt_u64(&mut total_input_tokens, inp);
            add_opt_u64(&mut total_output_tokens, outp);
            add_opt_u64(&mut total_cache_read_tokens, cr);
            add_opt_u64(&mut total_cache_write_tokens, cw);
            add_opt_u64(&mut total_reasoning_tokens, reas);
            let mut m = json!({});
            if let Some(v) = inp {
                m["input_tokens"] = v.into();
            }
            if let Some(v) = outp {
                m["output_tokens"] = v.into();
            }
            if let Some(v) = cr {
                m["cache_read_tokens"] = v.into();
            }
            if let Some(v) = cw {
                m["cache_write_tokens"] = v.into();
            }
            if let Some(v) = reas {
                m["reasoning_tokens"] = v.into();
            }
            if let Some(mdl) = usage.get("model").and_then(Value::as_str) {
                m["model"] = mdl.into();
            }
            current_agent_metrics = Some(m);
        }

        match et {
            "user_message" => {
                flush_agent(
                    &mut step_id,
                    &mut steps,
                    &mut current_agent_content,
                    &mut current_agent_actions,
                    &mut current_agent_metrics,
                    &mut current_agent_ts,
                    &mut current_agent_turn,
                );
                let text = ev.get("text").and_then(Value::as_str).unwrap_or("");
                step_id += 1;
                let mut step = json!({
                    "step_id": step_id,
                    "source": "user",
                    "content": [{"type": "text", "text": text}],
                });
                if let Some(origin) = ev.get("origin").and_then(Value::as_str) {
                    step["origin"] = origin.into();
                }
                if let Some(rfc) = ts_to_rfc3339(ts) {
                    step["timestamp"] = rfc.into();
                }
                if let Some(tid) = turn_id {
                    step["turn_id"] = tid.into();
                }
                steps.push(json!({"type": "step", "step": step}));
            }
            "thinking" => {
                if opts.include_thinking {
                    if current_agent_ts.is_none() {
                        current_agent_ts = ts;
                    }
                    if current_agent_turn.is_none() {
                        current_agent_turn = turn_id;
                    }
                    let text = ev.get("text").and_then(Value::as_str).unwrap_or("");
                    current_agent_content.push(json!({"type": "reasoning", "text": text}));
                }
            }
            "assistant_message" => {
                if current_agent_ts.is_none() {
                    current_agent_ts = ts;
                }
                if current_agent_turn.is_none() {
                    current_agent_turn = turn_id;
                }
                let text = ev.get("text").and_then(Value::as_str).unwrap_or("");
                let mut block = json!({"type": "text", "text": text});
                if let Some(phase) = ev.get("phase").and_then(Value::as_str) {
                    block["phase"] = phase.into();
                }
                current_agent_content.push(block);
            }
            "tool_call" => {
                if current_agent_ts.is_none() {
                    current_agent_ts = ts;
                }
                if current_agent_turn.is_none() {
                    current_agent_turn = turn_id;
                }
                let name = ev.get("name").and_then(Value::as_str).unwrap_or("tool");
                let call_id = ev
                    .get("call_id")
                    .or_else(|| ev.get("id"))
                    .and_then(Value::as_str);
                let input = ev.get("raw_input").or_else(|| ev.get("input"));
                let kind = canonical_tool_kind(name, input);
                let paired = call_id.and_then(|id| results_by_id.get(id));

                let (status, dur_ms, output_val) = match paired {
                    Some(res) => {
                        let d = match (ts, res.ts) {
                            (Some(t0), Some(t1))
                                if t0.is_finite() && t1.is_finite() && t1 >= t0 =>
                            {
                                Some(((t1 - t0) * 1000.0).round() as u64)
                            }
                            _ => None,
                        };
                        (res.status, d, res.output)
                    }
                    None => ("unmatched", None, None),
                };

                let (exit_code, _) = if kind == "shell_command" {
                    extract_exit_code(output_val)
                } else {
                    (None, "none")
                };
                let final_status = if kind == "shell_command"
                    && status == "ok"
                    && exit_code.is_some_and(|c| c != 0)
                {
                    "error"
                } else {
                    status
                };
                let errored = matches!(final_status, "error" | "denied" | "timeout");
                total_actions += 1;
                if errored {
                    errored_actions += 1;
                }

                let shell_error_kind = if kind == "shell_command" {
                    classify_shell_error(final_status, exit_code, &value_to_text(output_val))
                } else {
                    "none"
                };

                let mut action = json!({
                    "action_id": call_id.unwrap_or(""),
                    "tool_name": name,
                    "canonical_type": kind,
                    "status": final_status,
                    "errored": errored,
                    "input_bytes": json_byte_size(input),
                    "output_bytes": json_byte_size(output_val),
                    "args_hash": args_hash(input),
                });
                if let Some(inp) = input {
                    action["arguments"] = inp.clone();
                }
                if opts.include_tool_outputs {
                    if let Some(out) = output_val {
                        action["observation"] = json!({"output": out.clone()});
                    }
                }
                if let Some(ec) = exit_code {
                    action["exit_code"] = ec.into();
                }
                if shell_error_kind != "none" {
                    action["shell_error_kind"] = shell_error_kind.into();
                }
                if let Some(d) = dur_ms {
                    action["duration_ms"] = d.into();
                }
                if let Some(raw_fp) = extract_file_path_from_input(input) {
                    let (norm, outside) = normalize_path_against_cwd(&raw_fp, &session.cwd);
                    action["file_path"] = norm.into();
                    action["outside_workspace"] = outside.into();
                }
                current_agent_actions.push(action);
            }
            "compaction" => {
                flush_agent(
                    &mut step_id,
                    &mut steps,
                    &mut current_agent_content,
                    &mut current_agent_actions,
                    &mut current_agent_metrics,
                    &mut current_agent_ts,
                    &mut current_agent_turn,
                );
                compaction_count += 1;
                step_id += 1;
                let mut step = json!({
                    "step_id": step_id,
                    "source": "system",
                    "compaction": true,
                    "content": [],
                });
                if let Some(text) = ev.get("text").and_then(Value::as_str) {
                    step["content"] = json!([{"type": "text", "text": text}]);
                }
                if let Some(rfc) = ts_to_rfc3339(ts) {
                    step["timestamp"] = rfc.into();
                }
                steps.push(json!({"type": "step", "step": step}));
            }
            "error" => {
                flush_agent(
                    &mut step_id,
                    &mut steps,
                    &mut current_agent_content,
                    &mut current_agent_actions,
                    &mut current_agent_metrics,
                    &mut current_agent_ts,
                    &mut current_agent_turn,
                );
                step_id += 1;
                let mut step = json!({
                    "step_id": step_id,
                    "source": "system",
                    "errored": true,
                    "content": [],
                });
                if let Some(err_obj) = ev.get("error") {
                    step["error"] = err_obj.clone();
                }
                if let Some(rfc) = ts_to_rfc3339(ts) {
                    step["timestamp"] = rfc.into();
                }
                steps.push(json!({"type": "step", "step": step}));
            }
            _ => {}
        }
    }

    flush_agent(
        &mut step_id,
        &mut steps,
        &mut current_agent_content,
        &mut current_agent_actions,
        &mut current_agent_metrics,
        &mut current_agent_ts,
        &mut current_agent_turn,
    );

    let mut final_metrics = json!({
        "step_count": step_id,
        "action_count": total_actions,
        "errored_action_count": errored_actions,
        "compaction_count": compaction_count,
    });
    if has_any_usage {
        final_metrics["total_input_tokens"] = total_input_tokens.into();
        final_metrics["total_output_tokens"] = total_output_tokens.into();
        final_metrics["total_cache_read_tokens"] = total_cache_read_tokens.into();
        final_metrics["total_cache_write_tokens"] = total_cache_write_tokens.into();
        final_metrics["total_reasoning_tokens"] = total_reasoning_tokens.into();
    }

    let meta_record = json!({
        "type": "meta",
        "meta": {
            "schema_version": ATIF_SCHEMA_VERSION,
            "document_type": ATIF_DOCUMENT_TYPE,
            "exporter": "seshkit",
            "exporter_version": TOOL_VERSION,
            "redacted": opts.redact.any_enabled(),
            "metadata_only": opts.redact.metadata_only,
        }
    });

    let mut session_record = json!({
        "type": "session",
        "session": {
            "session_id": session.id,
            "runtime": session.source,
            "cwd": session.cwd,
            "title": session.resolve_title(),
        }
    });
    if let Some(rfc) = ts_to_rfc3339(first_ts) {
        session_record["session"]["started_at"] = rfc.into();
    }
    if let Some(rfc) = ts_to_rfc3339(last_ts) {
        session_record["session"]["ended_at"] = rfc.into();
    }

    let trajectory_record = json!({
        "type": "trajectory",
        "trajectory": {
            "trajectory_id": format!("{}:{}", session.source, session.id),
            "session_id": session.id,
            "agent": session.source,
            "model": primary_model,
            "models": session.models,
            "lineage": {
                "parent_session_id": Value::Null,
                "superseded_by": session.superseded_by,
            },
            "final_metrics": final_metrics,
        }
    });

    let mut records = Vec::with_capacity(3 + steps.len());
    records.push(meta_record);
    redact_json_value(&mut session_record, &opts.home, &opts.redact);
    records.push(session_record);
    let mut traj = trajectory_record;
    redact_json_value(&mut traj, &opts.home, &opts.redact);
    records.push(traj);
    for mut step in steps {
        redact_json_value(&mut step, &opts.home, &opts.redact);
        records.push(step);
    }
    records
}

/// Read a session's activity snapshot and export ATIF-v2.0 records.
pub fn export_session_atif_v2(
    session: &SessionInfo,
    opts: &AtifExportOptions,
) -> Result<Vec<Value>, ApiError> {
    let snap =
        crate::activity::read_activity(&session.source, &session.id, Path::new(&session.path))?;
    let val = serde_json::to_value(snap)
        .map_err(|e| ApiError::new("internal_error", e.to_string(), 1))?;
    Ok(export_activity_atif_v2(&val, session, opts))
}

/// Render ATIF-v2.0 records as newline-delimited JSON (`.atif.jsonl`).
pub fn render_atif_ndjson(records: &[Value]) -> String {
    let mut out = String::new();
    for rec in records {
        if let Ok(line) = serde_json::to_string(rec) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_session() -> SessionInfo {
        SessionInfo {
            source: "claude".into(),
            id: "sess-1".into(),
            short_id: "sess-1".into(),
            cwd: "/Users/sample/repo".into(),
            cwd_display: "~/repo".into(),
            mtime: 1795000010.0,
            display_time: "2026-12-01 10:00".into(),
            time_source: "file_mtime".into(),
            event_time: None,
            file_mtime: 1795000010.0,
            size_bytes: 1024,
            size_kb: 1.0,
            native_title: Some("Sample Session".into()),
            fallback_title: String::new(),
            status_tag: "✅已完成".into(),
            live: false,
            pid: None,
            pid_started_at: None,
            first_user_msg: "Hi".into(),
            last_user_msg: "Hi".into(),
            last_agent_msg: "Done".into(),
            last_msg_role: Some("assistant".into()),
            path: "/Users/sample/.claude/projects/repo/sess-1.jsonl".into(),
            loop_count: Some(1),
            completion_id: String::new(),
            terminal_error_kind: None,
            terminal_error_retryable: None,
            superseded_by: None,
            models: vec!["claude-sonnet".into()],
        }
    }

    #[test]
    fn emits_valid_atif_v2_records_with_redaction_and_metadata_only() {
        let snap = json!({
            "events": [
                {"seq": 1, "type": "user_message", "origin": "human", "turn_id": "t1", "ts": 1795000000.0, "text": "Run check with sk-proj-1234567890abcdefghij1234"},
                {"seq": 2, "type": "thinking", "turn_id": "t1", "ts": 1795000001.0, "text": "Inspecting"},
                {"seq": 3, "type": "assistant_message", "phase": "commentary", "turn_id": "t1", "ts": 1795000001.5, "text": "Running tests"},
                {"seq": 4, "type": "tool_call", "call_id": "c1", "turn_id": "t1", "ts": 1795000002.0, "name": "Bash", "raw_input": {"command": "cargo test"}},
                {"seq": 5, "type": "tool_result", "call_id": "c1", "ts": 1795000005.0, "result": {"status": "error"}, "raw_output": "command exited with code 1\nerror[E0308]: mismatched types"},
                {"seq": 6, "type": "compaction", "ts": 1795000006.0, "text": "compacted"}
            ]
        });
        let session = sample_session();
        let opts = AtifExportOptions {
            home: std::path::PathBuf::from("/Users/sample"),
            redact: RedactOptions::default(),
            include_thinking: true,
            include_tool_outputs: true,
        };
        let recs = export_activity_atif_v2(&snap, &session, &opts);
        assert_eq!(recs[0]["type"], "meta");
        assert_eq!(recs[0]["meta"]["schema_version"], "ATIF-v2.0");
        assert_eq!(recs[0]["meta"]["document_type"], "trajectories");
        assert_eq!(recs[1]["type"], "session");
        assert_eq!(recs[1]["session"]["cwd"], "~/repo");
        assert_eq!(recs[2]["type"], "trajectory");
        assert_eq!(recs[2]["trajectory"]["final_metrics"]["action_count"], 1);
        assert_eq!(
            recs[2]["trajectory"]["final_metrics"]["errored_action_count"],
            1
        );
        assert_eq!(
            recs[2]["trajectory"]["final_metrics"]["compaction_count"],
            1
        );
        // Line 4 = user step 1; line 5 = agent step 2; line 6 = compaction step 3
        assert_eq!(recs[3]["step"]["step_id"], 1);
        assert!(!recs[3]["step"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("sk-proj-1234567890"));
        assert_eq!(recs[4]["step"]["step_id"], 2);
        let action = &recs[4]["step"]["actions"][0];
        assert_eq!(action["canonical_type"], "shell_command");
        assert_eq!(action["errored"], true);
        assert_eq!(action["exit_code"], 1);
        assert_eq!(action["duration_ms"], 3000);
        assert_eq!(action["shell_error_kind"], "build_or_test_failed");
        assert_eq!(recs[5]["step"]["compaction"], true);

        let ndjson = render_atif_ndjson(&recs);
        assert_eq!(ndjson.lines().count(), recs.len());

        // Metadata-only mode strips text/arguments while preserving metrics & types.
        let meta_opts = AtifExportOptions {
            home: std::path::PathBuf::from("/Users/sample"),
            redact: RedactOptions::metadata_only(),
            include_thinking: true,
            include_tool_outputs: true,
        };
        let meta_recs = export_activity_atif_v2(&snap, &session, &meta_opts);
        assert_eq!(meta_recs[0]["meta"]["metadata_only"], true);
        assert!(meta_recs[3]["step"]["content"][0].get("text").is_none());
        assert!(
            meta_recs[3]["step"]["content"][0]["text_bytes"]
                .as_u64()
                .unwrap()
                > 0
        );
        assert_eq!(
            meta_recs[4]["step"]["actions"][0]["canonical_type"],
            "shell_command"
        );
        assert!(meta_recs[4]["step"]["actions"][0]
            .get("arguments")
            .is_none());
        assert!(meta_recs[4]["step"]["actions"][0]
            .get("observation")
            .is_none());
        assert!(
            meta_recs[4]["step"]["actions"][0]["output_bytes"]
                .as_u64()
                .unwrap()
                > 0
        );
    }
}
