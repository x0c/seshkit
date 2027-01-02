use super::extract_claude_opencode::{extract_claude_perf, extract_opencode_perf};
use super::extract_kimi_ag::{extract_antigravity_perf, extract_kimi_perf};
use super::extract_pi_codex::{extract_codex_perf, extract_pi_perf};
use super::*;
use rusqlite::Connection;
use serde_json::json;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("seshkit-perf-test-{label}-{pid}-{n}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_jsonl(path: &Path, rows: &[Value]) {
    let mut buf = String::new();
    for r in rows {
        buf.push_str(&serde_json::to_string(r).unwrap());
        buf.push('\n');
    }
    fs::write(path, buf).unwrap();
}

#[test]
fn pi_extracts_monotonic_duration_and_respects_branches() {
    let dir = TempDir::new("case");
    let path = dir.path().join("pi.jsonl");
    write_jsonl(
        &path,
        &[
            json!({"type":"message","id":"u1","parentId":null,"timestamp":"2026-11-01T10:00:00Z","message":{"role":"user","timestamp":1793527200000i64,"content":[{"type":"text","text":"hi"}]}}),
            // Dead branch assistant
            json!({"type":"message","id":"a_dead","parentId":"u1","timestamp":"2026-11-01T10:00:05Z","message":{"role":"assistant","durationMs":5000,"timestamp":1793527200100i64,"stopReason":"stop","responseId":"r_dead","model":"m1","provider":"p1","usage":{"output":500,"reasoning":200}}}),
            // Active branch assistant
            json!({"type":"message","id":"a_live","parentId":"u1","timestamp":"2026-11-01T10:00:02Z","message":{"role":"assistant","durationMs":2000,"timestamp":1793527200200i64,"stopReason":"stop","responseId":"r_live","model":"m1","provider":"p1","usage":{"output":100,"reasoning":40}}}),
            // Error placeholder on active branch
            json!({"type":"message","id":"a_err","parentId":"a_live","timestamp":"2026-11-01T10:00:03Z","message":{"role":"assistant","durationMs":500,"timestamp":1793527202500i64,"stopReason":"error","usage":{"output":0,"reasoning":0}}}),
            json!({"type":"compaction","id":"c1","parentId":"a_err","timestamp":"2026-11-01T10:00:04Z","durationMs":350}),
        ],
    );

    let active = extract_pi_perf(&path, true);
    assert_eq!(active.explicit_compaction_ms, Some(350.0));
    let resp: Vec<&PerformanceRecord> = active
        .records
        .iter()
        .filter(|r| r.kind == "response_elapsed")
        .collect();
    assert_eq!(resp.len(), 2);
    assert_eq!(resp[0].response_id.as_deref(), Some("r_live"));
    assert_eq!(resp[0].output_tokens, Some(100)); // reasoning is subset, never added
    assert_eq!(resp[0].output_semantics, "inclusive_output");
    assert_eq!(resp[0].rate_basis, "derived");
    assert_eq!(resp[0].clock, "monotonic");
    assert_eq!(resp[0].ended_at, None);
    assert!((resp[0].tokens_per_second.unwrap() - 50.0).abs() < 1e-6);

    assert_eq!(resp[1].rate_basis, "unavailable");
    assert!(resp[1].tokens_per_second.is_none());

    let all = extract_pi_perf(&path, false);
    let resp_all: Vec<&PerformanceRecord> = all
        .records
        .iter()
        .filter(|r| r.kind == "response_elapsed")
        .collect();
    assert_eq!(resp_all.len(), 3);
}

#[test]
fn codex_extracts_task_complete_without_invented_decode_rate() {
    let dir = TempDir::new("case");
    let path = dir.path().join("codex.jsonl");
    write_jsonl(
        &path,
        &[
            json!({"type":"event_msg","timestamp":"2026-11-01T10:00:00Z","payload":{"type":"user_message","message":"go"}}),
            json!({"type":"event_msg","timestamp":"2026-11-01T10:00:04Z","payload":{"type":"task_complete","turn_id":"t1","duration_ms":4000,"time_to_first_token_ms":600,"started_at":"2026-11-01T10:00:00Z","completed_at":"2026-11-01T10:00:04Z"}}),
            json!({"type":"event_msg","timestamp":"2026-11-01T10:00:10Z","payload":{"type":"turn_aborted","turn_id":"t2","duration_ms":1200}}),
        ],
    );
    let ex = extract_codex_perf(&path);
    assert_eq!(ex.records.len(), 3);
    let turn = &ex.records[0];
    assert_eq!(turn.kind, "turn_elapsed");
    assert_eq!(turn.duration_ms, Some(4000.0));
    assert_eq!(turn.rate_basis, "unavailable");
    assert!(turn.tokens_per_second.is_none());
    let ttft = &ex.records[1];
    assert_eq!(ttft.kind, "first_output_latency");
    assert_eq!(ttft.duration_ms, Some(600.0));
    assert_eq!(ttft.clock, "wall");
    let abort = &ex.records[2];
    assert_eq!(abort.kind, "turn_elapsed");
    assert_eq!(abort.duration_ms, Some(1200.0));
}

#[test]
fn claude_extracts_cost_state_thinking_turn_and_api_request_join() {
    let dir = TempDir::new("case");
    let path = dir.path().join("claude.jsonl");
    write_jsonl(
        &path,
        &[
            json!({"type":"api-request","id":"req_1","timestamp":"2026-11-01T10:00:00.000Z"}),
            json!({"type":"api-request","id":"req_orphan","timestamp":"2026-11-01T10:00:01.000Z"}),
            json!({"type":"assistant","uuid":"u_a1","requestRef":"req_1","timestamp":"2026-11-01T10:00:02.500Z","thinkingDurationMs":400,"message":{"id":"msg_1","model":"claude-test","usage":{"output_tokens":200}}}),
            json!({"type":"system","subtype":"turn_duration","uuid":"td1","timestamp":"2026-11-01T10:00:03.000Z","durationMs":3000}),
            json!({"type":"cost-state","sessionId":"s1","totalDuration":10000,"totalAPIDuration":8000,"totalAPIDurationWithoutRetries":7200,"totalToolDuration":1500}),
        ],
    );

    let ex = extract_claude_perf(&path);
    assert_eq!(ex.explicit_retry_ms, Some(800.0));
    assert_eq!(ex.unlinked_records, 1);

    let req_join = ex
        .records
        .iter()
        .find(|r| r.kind == "request_to_reply_elapsed")
        .unwrap();
    assert!((req_join.duration_ms.unwrap() - 2500.0).abs() < 1e-3);
    assert_eq!(req_join.rate_basis, "unavailable");
    assert!(req_join.tokens_per_second.is_none());

    let think = ex
        .records
        .iter()
        .find(|r| r.kind == "thinking_elapsed")
        .unwrap();
    assert_eq!(think.duration_ms, Some(400.0));
    assert!(think.output_tokens.is_none());

    let kinds: HashSet<&str> = ex.records.iter().map(|r| r.kind).collect();
    assert!(kinds.contains("turn_elapsed"));
    assert!(kinds.contains("session_elapsed"));
    assert!(kinds.contains("session_api_elapsed"));
    assert!(kinds.contains("session_api_without_retries_elapsed"));
    assert!(kinds.contains("session_tool_elapsed"));
}

#[test]
fn opencode_v2_and_v1_enforce_stale_pairing_guard_and_output_semantics() {
    let dir = TempDir::new("case");
    let db = dir.path().join("opencode.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE session (id TEXT PRIMARY KEY, time_compacting INTEGER);
         CREATE TABLE session_v2 (id TEXT PRIMARY KEY, time_compacting INTEGER);
         CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);
         CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);",
    )
    .unwrap();
    conn.execute("INSERT INTO session_v2 VALUES ('sv2', 250)", [])
        .unwrap();
    conn.execute(
        "INSERT INTO session_message VALUES ('m_ok', 'sv2', 'assistant', 1, 1000, ?1)",
        [json!({
            "finish": "stop",
            "model": {"id": "m1", "providerID": "p1"},
            "time": {"created": 1000, "firstToken": 1200, "streamed": 2000, "completed": 3000},
            "tokens": {"input": 50, "output": 100, "reasoning": 50}
        })
        .to_string()],
    )
    .unwrap();
    // Failed row with stale usage must NOT derive a rate.
    conn.execute(
        "INSERT INTO session_message VALUES ('m_fail', 'sv2', 'assistant', 2, 4000, ?1)",
        [json!({
            "finish": "stop",
            "error": {"message": "boom"},
            "model": {"id": "m1", "providerID": "p1"},
            "time": {"created": 4000, "streamed": 5000, "completed": 5500},
            "tokens": {"input": 50, "output": 999, "reasoning": 0}
        })
        .to_string()],
    )
    .unwrap();
    // Retry row must NOT derive a rate.
    conn.execute(
        "INSERT INTO session_message VALUES ('m_retry', 'sv2', 'assistant', 3, 6000, ?1)",
        [json!({
            "finish": "tool-calls",
            "retry": 1,
            "time": {"created": 6000, "completed": 7000},
            "tokens": {"output": 200}
        })
        .to_string()],
    )
    .unwrap();

    // V1 session
    conn.execute("INSERT INTO session VALUES ('sv1', 1793527200000)", [])
        .unwrap(); // epoch ts ignored as duration
    conn.execute(
        "INSERT INTO message VALUES ('v1_m', 'sv1', 1000, ?1)",
        [json!({
            "role": "assistant",
            "finish": "tool-calls",
            "modelID": "m_v1",
            "providerID": "p_v1",
            "time": {"created": 1000, "completed": 3000},
            "tokens": {"output": 80, "reasoning": 20}
        })
        .to_string()],
    )
    .unwrap();
    drop(conn);

    let v2 = extract_opencode_perf(&db, "sv2");
    assert_eq!(v2.explicit_compaction_ms, Some(250.0));
    let pp = v2
        .records
        .iter()
        .find(|r| r.message_id.as_deref() == Some("m_ok") && r.kind == "provider_phase_elapsed")
        .unwrap();
    assert_eq!(pp.output_tokens, Some(150));
    assert_eq!(pp.output_semantics, "inclusive_output");
    assert_eq!(pp.rate_basis, "derived");
    assert!((pp.tokens_per_second.unwrap() - 150.0).abs() < 1e-6);

    let step = v2
        .records
        .iter()
        .find(|r| r.message_id.as_deref() == Some("m_ok") && r.kind == "step_elapsed")
        .unwrap();
    assert_eq!(step.output_tokens, Some(100));
    assert_eq!(step.output_semantics, "visible_output");
    assert!((step.tokens_per_second.unwrap() - 50.0).abs() < 1e-6);

    let fail_rec = v2
        .records
        .iter()
        .find(|r| r.message_id.as_deref() == Some("m_fail") && r.kind == "provider_phase_elapsed")
        .unwrap();
    assert_eq!(fail_rec.rate_basis, "unavailable");
    assert!(fail_rec.tokens_per_second.is_none());

    let retry_rec = v2
        .records
        .iter()
        .find(|r| r.message_id.as_deref() == Some("m_retry"))
        .unwrap();
    assert_eq!(retry_rec.rate_basis, "unavailable");

    let v1 = extract_opencode_perf(&db, "sv1");
    assert_eq!(v1.explicit_compaction_ms, None);
    assert_eq!(v1.records.len(), 1);
    assert_eq!(v1.records[0].kind, "response_elapsed");
    assert_eq!(v1.records[0].output_tokens, Some(100));
    assert_eq!(v1.records[0].output_semantics, "inclusive_output");
    assert_eq!(v1.records[0].model.as_deref(), Some("m_v1"));
    assert!((v1.records[0].tokens_per_second.unwrap() - 50.0).abs() < 1e-6);
}

#[test]
fn kimi_extracts_turn_ended_and_nested_step_end() {
    let dir = TempDir::new("case");
    let path = dir.path().join("wire.jsonl");
    write_jsonl(
        &path,
        &[
            json!({"type":"turn.prompt","time":1796360000000i64,"input":"hi"}),
            json!({
                "context": {
                    "append_loop_event": {
                        "event": {
                            "type": "step.end",
                            "turnId": "t1",
                            "messageId": "m1",
                            "llmStreamDurationMs": 2000,
                            "llmFirstTokenLatencyMs": 400,
                            "llmServerDecodeMs": 1500,
                            "usage": {"output": 120}
                        }
                    }
                }
            }),
            json!({"type":"turn.ended","turnId":"t1","durationMs":2500,"time":1796360002500i64}),
        ],
    );

    let ex = extract_kimi_perf(&path);
    let stream = ex
        .records
        .iter()
        .find(|r| r.kind == "stream_elapsed")
        .unwrap();
    assert_eq!(stream.duration_ms, Some(2000.0));
    assert_eq!(stream.output_tokens, Some(120));
    assert_eq!(stream.rate_basis, "derived");
    assert!((stream.tokens_per_second.unwrap() - 60.0).abs() < 1e-6);

    let first = ex
        .records
        .iter()
        .find(|r| r.kind == "first_part_latency")
        .unwrap();
    assert_eq!(first.duration_ms, Some(400.0));
    assert_eq!(first.rate_basis, "unavailable");

    let native = ex
        .records
        .iter()
        .find(|r| r.kind == "native_duration")
        .unwrap();
    assert_eq!(native.duration_ms, Some(1500.0));
    assert_eq!(native.rate_basis, "unavailable");
}

#[test]
fn antigravity_extracts_wall_intervals() {
    let dir = TempDir::new("case");
    let path = dir.path().join("transcript.jsonl");
    write_jsonl(
        &path,
        &[
            json!({"type":"USER_INPUT","step_index":0,"created_at":"2026-11-01T10:00:00Z","content":"<USER_REQUEST>fix bug</USER_REQUEST>"}),
            json!({"type":"PLANNER_RESPONSE","step_index":1,"created_at":"2026-11-01T10:00:02Z","model":"gemini-test","response_id":"r1","output_tokens":80,"tool_calls":[{"name":"edit_file","args":{}}]}),
            json!({"type":"CODE_ACTION","step_index":2,"created_at":"2026-11-01T10:00:03Z","status":"DONE"}),
            json!({"type":"PLANNER_RESPONSE","step_index":3,"created_at":"2026-11-01T10:00:05Z","model":"gemini-test","response_id":"r2","output_tokens":40}),
        ],
    );

    let ex = extract_antigravity_perf(&path);
    let reqs: Vec<&PerformanceRecord> = ex
        .records
        .iter()
        .filter(|r| r.kind == "request_to_reply_elapsed")
        .collect();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].clock, "wall");
    assert_eq!(reqs[0].rate_basis, "unavailable");
    assert!((reqs[0].duration_ms.unwrap() - 2000.0).abs() < 1e-3);
    let turn = ex
        .records
        .iter()
        .find(|r| r.kind == "turn_elapsed")
        .unwrap();
    assert!((turn.duration_ms.unwrap() - 5000.0).abs() < 1e-3);
}

#[test]
fn temporal_breakdown_computes_weighted_tps_parallel_tools_human_wait_and_milestones() {
    let events = vec![
        TemporalEvent {
            seq: 1,
            ts_ms: Some(0.0),
            kind: "user_message".into(),
            origin: Some("human".into()),
            call_id: None,
            tool_name: None,
            duration_ms: None,
            is_edit_tool: false,
            is_verify_tool: false,
            is_terminal: false,
        },
        // Parallel tools: [1000..4000] (3000ms) and [2000..5000] (3000ms) -> merged 4000ms, serial 6000ms
        TemporalEvent {
            seq: 2,
            ts_ms: Some(1000.0),
            kind: "tool_call".into(),
            origin: None,
            call_id: Some("c1".into()),
            tool_name: Some("edit_file".into()),
            duration_ms: None,
            is_edit_tool: true,
            is_verify_tool: false,
            is_terminal: false,
        },
        TemporalEvent {
            seq: 3,
            ts_ms: Some(2000.0),
            kind: "tool_call".into(),
            origin: None,
            call_id: Some("c2".into()),
            tool_name: Some("run_command".into()),
            duration_ms: None,
            is_edit_tool: false,
            is_verify_tool: true,
            is_terminal: false,
        },
        TemporalEvent {
            seq: 4,
            ts_ms: Some(4000.0),
            kind: "tool_result".into(),
            origin: None,
            call_id: Some("c1".into()),
            tool_name: None,
            duration_ms: None,
            is_edit_tool: false,
            is_verify_tool: false,
            is_terminal: false,
        },
        TemporalEvent {
            seq: 5,
            ts_ms: Some(5000.0),
            kind: "tool_result".into(),
            origin: None,
            call_id: Some("c2".into()),
            tool_name: None,
            duration_ms: None,
            is_edit_tool: false,
            is_verify_tool: false,
            is_terminal: false,
        },
        TemporalEvent {
            seq: 6,
            ts_ms: Some(6000.0),
            kind: "turn_end".into(),
            origin: None,
            call_id: None,
            tool_name: None,
            duration_ms: None,
            is_edit_tool: false,
            is_verify_tool: false,
            is_terminal: true,
        },
        // Human wait gap: 6000..16000 = 10000ms
        TemporalEvent {
            seq: 7,
            ts_ms: Some(16000.0),
            kind: "user_message".into(),
            origin: Some("human".into()),
            call_id: None,
            tool_name: None,
            duration_ms: None,
            is_edit_tool: false,
            is_verify_tool: false,
            is_terminal: false,
        },
        TemporalEvent {
            seq: 8,
            ts_ms: Some(20000.0),
            kind: "turn_end".into(),
            origin: None,
            call_id: None,
            tool_name: None,
            duration_ms: None,
            is_edit_tool: false,
            is_verify_tool: false,
            is_terminal: true,
        },
    ];

    // Non-overlapping LLM intervals: [0..1000] (100 tokens -> 100 tps) and [16000..19000] (30 tokens -> 10 tps)
    // Arithmetic mean would be 55 tps (WRONG). Weighted TPS = 130 * 1000 / 4000 = 32.5 tps.
    let records = vec![
        IntervalSample {
            start_ms: Some(0.0),
            end_ms: Some(1000.0),
            duration_ms: 1000.0,
            kind: "response_elapsed".into(),
            output_tokens: Some(100),
            output_semantics: "inclusive_output".into(),
            rate_basis: "derived".into(),
            clock: "wall".into(),
        },
        IntervalSample {
            start_ms: Some(16000.0),
            end_ms: Some(19000.0),
            duration_ms: 3000.0,
            kind: "response_elapsed".into(),
            output_tokens: Some(30),
            output_semantics: "inclusive_output".into(),
            rate_basis: "derived".into(),
            clock: "wall".into(),
        },
    ];

    let tb = compute_temporal_breakdown(&events, &records, Some(500.0), Some(200.0));
    assert_eq!(tb.wall_clock_ms, Some(20000.0));
    assert_eq!(tb.human_wait_ms, Some(10000.0));
    assert_eq!(tb.agent_active_ms, Some(10000.0));
    assert_eq!(tb.llm_response_ms, Some(4000.0));
    assert_eq!(tb.tool_merged_ms, Some(4000.0));
    assert_eq!(tb.tool_serial_sum_ms, Some(6000.0));
    assert!((tb.parallel_tool_speedup.unwrap() - 1.5).abs() < 1e-6);
    assert_eq!(tb.retry_and_compaction_ms, Some(700.0));
    assert_eq!(tb.unattributed_remainder_ms, Some(1300.0));
    assert_eq!(tb.decomposition_status, "complete_non_overlapping");
    assert!((tb.weighted_tps.unwrap() - 32.5).abs() < 1e-6);
    assert_eq!(tb.weighted_tps_kind.as_deref(), Some("response_elapsed"));
    assert_eq!(
        tb.weighted_tps_semantics.as_deref(),
        Some("inclusive_output")
    );
    assert_eq!(tb.time_to_first_tool_ms, Some(1000.0));
    assert_eq!(tb.time_to_first_edit_ms, Some(1000.0));
    assert_eq!(tb.time_to_first_verify_ms, Some(2000.0));
    assert_eq!(tb.time_to_terminal_ms, Some(20000.0));
}

#[test]
fn temporal_breakdown_withholds_remainder_when_overlapping_and_never_zero_fills() {
    let events = vec![
        TemporalEvent {
            seq: 1,
            ts_ms: Some(0.0),
            kind: "user_message".into(),
            origin: Some("human".into()),
            call_id: None,
            tool_name: None,
            duration_ms: None,
            is_edit_tool: false,
            is_verify_tool: false,
            is_terminal: false,
        },
        TemporalEvent {
            seq: 2,
            ts_ms: Some(500.0),
            kind: "tool_call".into(),
            origin: None,
            call_id: Some("c1".into()),
            tool_name: Some("bash".into()),
            duration_ms: None,
            is_edit_tool: false,
            is_verify_tool: false,
            is_terminal: false,
        },
        TemporalEvent {
            seq: 3,
            ts_ms: Some(1500.0),
            kind: "tool_result".into(),
            origin: None,
            call_id: Some("c1".into()),
            tool_name: None,
            duration_ms: None,
            is_edit_tool: false,
            is_verify_tool: false,
            is_terminal: false,
        },
    ];
    // LLM [0..1000] overlaps tool [500..1500].
    let records = vec![IntervalSample {
        start_ms: Some(0.0),
        end_ms: Some(1000.0),
        duration_ms: 1000.0,
        kind: "response_elapsed".into(),
        output_tokens: Some(50),
        output_semantics: "visible_output".into(),
        rate_basis: "derived".into(),
        clock: "wall".into(),
    }];
    let tb = compute_temporal_breakdown(&events, &records, None, None);
    assert_eq!(tb.unattributed_remainder_ms, None);
    assert_eq!(tb.retry_and_compaction_ms, None);
    assert_eq!(tb.decomposition_status, "partial_overlapping");
}

#[test]
fn single_event_timestamp_falls_through_to_record_wall() {
    let events = vec![TemporalEvent {
        seq: 1,
        ts_ms: Some(1_000.0),
        kind: "user_message".into(),
        origin: Some("human".into()),
        call_id: None,
        tool_name: None,
        duration_ms: None,
        is_edit_tool: false,
        is_verify_tool: false,
        is_terminal: false,
    }];
    let records = vec![IntervalSample {
        start_ms: Some(1_000.0),
        end_ms: Some(62_350.0),
        duration_ms: 61_350.0,
        kind: "response_elapsed".into(),
        output_tokens: Some(613),
        output_semantics: "inclusive_output".into(),
        rate_basis: "derived".into(),
        clock: "wall".into(),
    }];
    let tb = compute_temporal_breakdown(&events, &records, None, None);
    assert_eq!(tb.wall_clock_ms, Some(61_350.0));
    assert_eq!(tb.agent_active_ms, Some(61_350.0));
    assert_eq!(tb.llm_response_ms, Some(61_350.0));

    // Single event with no record endpoints must stay None (never fabricated 0.0).
    let tb_only_event = compute_temporal_breakdown(&events, &[], None, None);
    assert_eq!(tb_only_event.wall_clock_ms, None);
    assert_eq!(tb_only_event.agent_active_ms, None);
}
