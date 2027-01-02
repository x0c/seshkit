use super::*;
use serde_json::json;

fn user_ev(seq: usize, ts: f64, origin: &str, text: &str) -> EvalEvent {
    EvalEvent {
        seq,
        kind: "user_message".into(),
        ts: Some(ts),
        origin: Some(origin.into()),
        text: Some(text.into()),
        ..Default::default()
    }
}

fn tool_call(seq: usize, ts: f64, call_id: &str, name: &str, raw_input: Value) -> EvalEvent {
    EvalEvent {
        seq,
        kind: "tool_call".into(),
        ts: Some(ts),
        call_id: Some(call_id.into()),
        name: Some(name.into()),
        raw_input: Some(raw_input),
        ..Default::default()
    }
}

fn tool_result(
    seq: usize,
    ts: f64,
    call_id: &str,
    status: &str,
    err_kind: Option<&str>,
) -> EvalEvent {
    EvalEvent {
        seq,
        kind: "tool_result".into(),
        ts: Some(ts),
        call_id: Some(call_id.into()),
        result_status: Some(status.into()),
        error_kind: err_kind.map(str::to_string),
        ..Default::default()
    }
}

#[test]
fn intervention_windows_filter_non_human_origins_and_track_pre_post() {
    let mut img_turn = user_ev(8, 30.0, "human", "look at this screenshot");
    img_turn.media_count = Some(1);
    img_turn.media_types = vec!["image/png".into()];

    let events = vec![
        user_ev(1, 0.0, "human", "fix bug"),
        tool_call(
            2,
            2.0,
            "c1",
            "edit_file",
            json!({"path": "src/a.rs", "old": "x", "new": "y"}),
        ),
        tool_result(3, 3.0, "c1", "ok", None),
        // Non-human notices must NOT be counted as clean human turns
        user_ev(4, 5.0, "delegation_callback", "worker done"),
        user_ev(5, 6.0, "peer_message", "hey"),
        user_ev(6, 7.0, "handoff_notice", "handed off"),
        user_ev(7, 8.0, "setting_change", "model changed"),
        tool_call(7, 10.0, "c2", "bash", json!({"command": "cargo test"})),
        tool_result(7, 12.0, "c2", "error", Some("tool_error")),
        img_turn,
        tool_call(
            9,
            32.0,
            "c3",
            "edit_file",
            json!({"path": "src/a.rs", "old": "y", "new": "z"}),
        ),
        tool_result(10, 33.0, "c3", "ok", None),
    ];

    let summary = compute_intervention_windows(&events, "/repo");
    assert_eq!(summary.raw_user_turns, 6);
    assert_eq!(summary.clean_human_turns, 2);
    assert_eq!(summary.filtered_non_human_turns, 4);
    assert_eq!(summary.media_attached_human_turns, 1);
    assert_eq!(summary.windows.len(), 1);

    let w = &summary.windows[0];
    assert_eq!(w.turn_index, 2);
    assert_eq!(w.pre.elapsed_since_start_ms, Some(30_000.0));
    assert_eq!(w.pre.elapsed_since_prev_turn_ms, Some(30_000.0));
    assert_eq!(w.pre.tool_calls_before, 2);
    assert!(w.pre.edited_files_before);
    assert_eq!(w.pre.edited_file_count_before, 1);
    assert_eq!(w.pre.errors_before, 1);
    assert_eq!(w.post.time_to_first_action_ms, Some(2_000.0));
    assert!(w.post.edited_files_after);
    assert_eq!(w.post.tool_calls_after, 1);
    assert!(w.post.recovered_previous_error);
    assert_eq!(w.post.further_human_interventions_remaining, 0);
}

#[test]
fn trajectory_health_distinguishes_distinct_edits_and_detects_backtracking_and_omission() {
    let events = vec![
        EvalEvent {
            seq: 1,
            kind: "assistant_message".into(),
            text: Some("Inspecting code".into()),
            ..Default::default()
        },
        EvalEvent {
            seq: 2,
            kind: "thinking".into(),
            text: Some("1234567890".into()),
            ..Default::default()
        },
        // Two identical reads -> streak 2, repeat 1
        tool_call(3, 1.0, "c1", "read_file", json!({"path": "a.rs", "ts": 1})),
        tool_call(4, 2.0, "c2", "read_file", json!({"path": "a.rs", "ts": 2})),
        // Two DISTINCT edits to the same file -> MUST NOT count as identical streak/repeat
        tool_call(
            5,
            3.0,
            "c3",
            "edit_file",
            json!({"path": "a.rs", "new": "v1"}),
        ),
        tool_call(
            6,
            4.0,
            "c4",
            "edit_file",
            json!({"path": "a.rs", "new": "v2"}),
        ),
        // Verify command
        tool_call(
            7,
            5.0,
            "c5",
            "run_command",
            json!({"command": "cargo test"}),
        ),
        tool_result(8, 6.0, "c5", "error", Some("tool_error")),
        tool_result(9, 7.0, "c5b", "error", Some("tool_error")),
        // Backtrack: 3 consecutive explore calls after entering implement
        tool_call(10, 8.0, "c6", "grep_search", json!({"q": "x"})),
        tool_call(11, 9.0, "c7", "read_file", json!({"path": "b.rs"})),
        tool_call(12, 10.0, "c8", "list_dir", json!({"path": "."})),
        // Post-verification edit with NO verification after -> omission = true
        tool_call(
            13,
            11.0,
            "c9",
            "edit_file",
            json!({"path": "a.rs", "new": "v3"}),
        ),
        tool_result(14, 12.0, "c9", "ok", None),
        user_ev(15, 13.0, "human", "thanks"),
        EvalEvent {
            seq: 16,
            kind: "assistant_message".into(),
            text: Some("All done!".into()),
            ..Default::default()
        },
    ];

    let h = compute_trajectory_health(&events);
    assert_eq!(h.max_identical_tool_streak, 2);
    assert_eq!(h.identical_repeat_calls, 1);
    assert_eq!(h.max_consecutive_tool_errors, 2);
    assert_eq!(h.error_recovery_chains, 2);
    assert_eq!(h.median_error_recovery_calls, Some(1.5)); // distances: 2 and 1
    assert_eq!(h.phase_breakdown.explore, 5);
    assert_eq!(h.phase_breakdown.implement, 3);
    assert_eq!(h.phase_breakdown.verify, 1);
    assert_eq!(h.phase_breakdown.other, 0);
    assert_eq!(h.phase_breakdown.total, 9);
    assert_eq!(h.post_verification_edits, 1);
    assert!(h.verification_omission);
    assert_eq!(h.backtracking_count, 1);
    assert_eq!(h.verbosity_metrics.assistant_turns, 2);
    assert_eq!(h.verbosity_metrics.text_only_assistant_turns, 1);
    assert_eq!(h.verbosity_metrics.total_thinking_chars, 10);
    assert_eq!(h.verbosity_metrics.total_assistant_chars, 24);
}

#[test]
fn tail_integrity_tracks_open_calls_unrecovered_errors_and_evidence_ladder() {
    let input = EvalSessionInput {
        session_ref: "claude:s1".into(),
        runtime: "claude".into(),
        id: "s1".into(),
        cwd: "/repo".into(),
        events: vec![
            user_ev(1, 0.0, "human", "ship it"),
            tool_call(2, 1.0, "e1", "write_file", json!({"path": "lib.rs"})),
            tool_result(3, 2.0, "e1", "ok", None),
            tool_call(4, 3.0, "v1", "bash", json!({"command": "cargo test"})),
            tool_result(5, 5.0, "v1", "ok", None),
            tool_call(
                6,
                6.0,
                "u1",
                "bash",
                json!({"command": "screencapture out.png"}),
            ),
            // Open tool call (no matching tool_result)
            tool_call(7, 7.0, "err1", "bash", json!({"command": "lint"})),
            tool_result(8, 8.0, "err1", "error", Some("tool_error")),
        ],
        turns: vec![EvalTurn {
            turn_id: Some("t1".into()),
            start_seq: 1,
            end_seq: 8,
            status: "failed".into(),
            error_kind: Some("tool_error".into()),
            ..Default::default()
        }],
        ..Default::default()
    };

    let tail = compute_tail_integrity(&input);
    assert_eq!(tail.open_tool_calls.len(), 1);
    assert_eq!(tail.open_tool_calls[0].call_id, "u1");
    assert_eq!(tail.unrecovered_errors.len(), 1);
    assert_eq!(tail.unrecovered_errors[0].call_id.as_deref(), Some("err1"));
    assert!(tail.evidence_ladder.has_edits);
    assert_eq!(tail.evidence_ladder.edit_count, 1);
    assert!(tail.evidence_ladder.has_command_verification);
    assert!(
        tail.evidence_ladder
            .has_passing_verification_after_last_edit
    );
    assert!(tail.evidence_ladder.has_visual_or_ui_check);
    assert_eq!(tail.evidence_ladder.terminal_status, "failed");
    assert_eq!(
        tail.evidence_ladder.terminal_error_kind.as_deref(),
        Some("tool_error")
    );
    assert_eq!(tail.last_substantive_human_turn_seq, Some(1));
    assert_eq!(tail.last_substantive_human_ts, Some(0.0));
}

#[test]
fn activity_converter_and_parallel_batch_rollup_with_collisions() {
    let act1 = json!({
        "schema": "seshkit.activity/v1",
        "events": [
            {"seq": 1, "type": "user_message", "ts": 100.0, "origin": "human", "text": "edit"},
            {"seq": 2, "type": "tool_call", "ts": 101.0, "name": "edit_file", "call_id": "c1", "raw_input": {"path": "src/shared.rs", "old": "a", "new": "b"}, "usage": {"input_tokens": 10000, "cache_read_tokens": 8000, "output_tokens": 200, "model": "claude-a"}},
            {"seq": 3, "type": "tool_result", "ts": 102.0, "call_id": "c1", "result": {"status": "ok"}},
            {"seq": 4, "type": "compaction", "ts": 105.0, "text": "compacted"}
        ],
        "turns": [
            {"turn_id": "t1", "start_seq": 1, "end_seq": 4, "outcome": {"status": "completed"}}
        ]
    });
    let act2 = json!({
        "schema": "seshkit.activity/v1",
        "events": [
            {"seq": 1, "type": "user_message", "ts": 200.0, "origin": "human", "text": "also edit"},
            {"seq": 2, "type": "tool_call", "ts": 201.0, "name": "write_file", "call_id": "c2", "raw_input": {"path": "/repo/src/shared.rs"}, "usage": {"input_tokens": 20000, "cache_read_tokens": 10000, "output_tokens": 300, "model": "gpt-b"}},
            {"seq": 3, "type": "tool_result", "ts": 202.0, "call_id": "c2", "result": {"status": "ok"}},
            {"seq": 4, "type": "tool_call", "ts": 203.0, "name": "bash", "call_id": "c3", "raw_input": {"command": "cargo test"}},
            {"seq": 5, "type": "tool_result", "ts": 205.0, "call_id": "c3", "result": {"status": "ok"}}
        ],
        "turns": [
            {"turn_id": "t1", "start_seq": 1, "end_seq": 5, "outcome": {"status": "completed"}}
        ]
    });

    let mut s1 = session_input_from_activity("claude:1", "claude", "1", "/repo", &act1);
    s1.loop_count = Some(4);
    let mut s2 = session_input_from_activity("codex:2", "codex", "2", "/repo", &act2);
    s2.loop_count = Some(10);

    let report = evaluate_sessions(&[s1, s2], DEFAULT_COLLISION_WINDOW_SECS);
    assert_eq!(report.totals.session_count, 2);
    assert_eq!(report.totals.by_runtime.get("claude"), Some(&1));
    assert_eq!(report.totals.by_runtime.get("codex"), Some(&1));
    assert_eq!(report.totals.by_model.get("claude-a"), Some(&1));
    assert_eq!(report.totals.by_model.get("gpt-b"), Some(&1));
    assert_eq!(report.totals.by_terminal_status.get("completed"), Some(&2));
    assert_eq!(report.totals.median_loops, Some(7.0));
    assert!((report.totals.p90_loops.unwrap() - 9.4).abs() < 1e-9);
    assert_eq!(report.totals.sessions_with_edits, 2);
    assert_eq!(report.totals.verification_omission_count, 1);
    assert!((report.totals.verification_omission_rate.unwrap() - 0.5).abs() < 1e-9);
    assert!((report.totals.mean_cache_hit_rate.unwrap() - 0.65).abs() < 1e-9);
    assert_eq!(report.totals.total_collisions, 1);
    assert_eq!(report.collisions.collisions[0].path, "/repo/src/shared.rs");
    assert_eq!(report.sessions[0].context_space.compaction_count, 1);
}
