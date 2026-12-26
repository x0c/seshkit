//! Comprehensive status, completion_id, terminal_error, cache invalidation,
//! and liveness regression suite across all 6 active runtimes in `seshkit-core`.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use serde_json::json;
use seshkit_core::errors::classify_error;
use seshkit_core::models::{
    completion_id_for, effective_session_time, STATUS_ABORTED, STATUS_DONE, STATUS_NONE,
    STATUS_PENDING,
};
use seshkit_core::parsers::antigravity::{AntigravityParser, AntigravityTurnTracker};
use seshkit_core::parsers::claude::ClaudeParser;
use seshkit_core::parsers::codex::CodexParser;
use seshkit_core::parsers::cursor::CursorParser;
use seshkit_core::parsers::opencode::OpenCodeParser;
use seshkit_core::parsers::pi::PiParser;
use seshkit_core::parsers::{RuntimeParser, ScanOptions};

fn temp_home(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("seshkit-reg-{tag}-{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn scan_opts(home: &Path) -> ScanOptions {
    ScanOptions {
        limit: 50,
        include_missing_cwd: true,
        home: home.to_path_buf(),
    }
}

#[test]
fn antigravity_turn_tracker_tracks_background_tasks_subagents_timers_daemons_and_cancellations() {
    let mut tr = AntigravityTurnTracker::new();

    // 1. User prompt -> planner launches bg task + daemon cron + subagent + timer watching subagent
    tr.observe(
        &json!({"step_index": 1, "type": "USER_INPUT", "status": "DONE", "content": "<USER_REQUEST>run checks</USER_REQUEST>"}),
        1,
    );
    tr.observe(
        &json!({
            "step_index": 2,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [
                {"name": "run_command", "args": {"CommandLine": "cargo test"}},
                {"name": "schedule", "args": {"CronExpression": "*/5 * * * *", "IsDaemon": true}},
                {"name": "invoke_subagent", "args": {"Role": "Auditor"}},
                {"name": "schedule", "args": {"DurationSeconds": 60, "TimerCondition": "sub-uuid-1"}}
            ]
        }),
        2,
    );
    tr.observe(
        &json!({"step_index": 3, "type": "GENERIC", "status": "RUNNING", "content": "Tool is running as a background task with task id: cid/task-1"}),
        3,
    );
    tr.observe(
        &json!({"step_index": 4, "type": "GENERIC", "status": "RUNNING", "content": "Tool is running as a background task with task id: cid/daemon-cron"}),
        4,
    );
    tr.observe(
        &json!({"step_index": 5, "type": "GENERIC", "status": "DONE", "content": "Created the following subagent:\n{\"conversationId\":\"sub-uuid-1\"}"}),
        5,
    );
    tr.observe(
        &json!({"step_index": 6, "type": "GENERIC", "status": "RUNNING", "content": "Tool is running as a background task with task id: cid/timer-1"}),
        6,
    );

    // Daemon cron must be excluded; bg task + subagent + timer stay pending.
    let real = tr.real_pending_async();
    assert!(real.contains(&"cid/task-1".to_string()));
    assert!(real.contains(&"sub-uuid-1".to_string()));
    assert!(real.contains(&"cid/timer-1".to_string()));
    assert!(!real.contains(&"cid/daemon-cron".to_string()));

    // Interim no-tool parking reply must STILL stay STATUS_PENDING while async tasks run.
    tr.observe(
        &json!({"step_index": 7, "type": "PLANNER_RESPONSE", "status": "DONE", "content": "Waiting for tasks...", "tool_calls": []}),
        7,
    );
    assert_eq!(tr.status_tag(None, "run checks"), STATUS_PENDING);

    // Ordinary follow-up prompt must NOT clear pending_async.
    tr.observe(
        &json!({"step_index": 8, "type": "USER_INPUT", "status": "DONE", "content": "<USER_REQUEST>any update?</USER_REQUEST>"}),
        8,
    );
    assert!(tr.has_real_pending_async());

    // SYSTEM_MESSAGE settles sub-uuid-1 AND auto-cancels timer-1 watching it.
    tr.observe(
        &json!({"step_index": 9, "type": "SYSTEM_MESSAGE", "status": "DONE", "content": "[Message] sender=sub-uuid-1 content=done"}),
        9,
    );
    assert!(!tr.real_pending_async().contains(&"sub-uuid-1".to_string()));
    assert!(!tr.real_pending_async().contains(&"cid/timer-1".to_string()));
    assert!(tr.real_pending_async().contains(&"cid/task-1".to_string()));

    // manage_task kill clears cid/task-1.
    tr.observe(
        &json!({"step_index": 10, "type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": [{"name": "manage_task", "args": {"Action": "kill", "TaskId": "cid/task-1"}}]}),
        10,
    );
    tr.observe(
        &json!({"step_index": 11, "type": "GENERIC", "status": "DONE", "content": "Task \"cid/task-1\" killed"}),
        11,
    );
    assert!(!tr.has_real_pending_async());

    // Final non-tool reply now cleanly transitions to STATUS_DONE.
    tr.observe(
        &json!({"step_index": 12, "type": "PLANNER_RESPONSE", "status": "DONE", "content": "All done!", "tool_calls": []}),
        12,
    );
    assert_eq!(tr.status_tag(None, "any update?"), STATUS_DONE);
}

#[test]
fn antigravity_status_respects_summary_running_killed_side_questions_and_cache_invalidation() {
    let home = temp_home("agy");
    let root = home.join(".gemini/antigravity-cli");
    let cid = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let side_cid = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

    let logs = root.join("brain").join(cid).join(".system_generated/logs");
    std::fs::create_dir_all(&logs).unwrap();
    let tf = logs.join("transcript_full.jsonl");
    std::fs::write(
        &tf,
        concat!(
            "{\"step_index\":1,\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-06T05:00:00Z\",\"content\":\"<USER_REQUEST>Build it</USER_REQUEST>\"}\n",
            "{\"step_index\":2,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-06T05:00:10Z\",\"content\":\"Built successfully\",\"tool_calls\":[]}\n"
        ),
    )
    .unwrap();

    // Side-question conversation (trajectory_type = 22) must be excluded.
    let side_logs = root
        .join("brain")
        .join(side_cid)
        .join(".system_generated/logs");
    std::fs::create_dir_all(&side_logs).unwrap();
    std::fs::write(
        side_logs.join("transcript_full.jsonl"),
        "{\"step_index\":1,\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-06T05:00:00Z\",\"content\":\"btw quick question\"}\n",
    )
    .unwrap();
    let convs = root.join("conversations");
    std::fs::create_dir_all(&convs).unwrap();
    let side_db = Connection::open(convs.join(format!("{side_cid}.db"))).unwrap();
    side_db
        .execute_batch(
            "CREATE TABLE trajectory_meta (trajectory_type INTEGER);
             INSERT INTO trajectory_meta VALUES (22);",
        )
        .unwrap();
    drop(side_db);

    // Summary DB initially marks main session as active (`not_fully_idle = 1`).
    let sum_db_path = root.join("conversation_summaries.db");
    let sum_db = Connection::open(&sum_db_path).unwrap();
    sum_db
        .execute_batch(&format!(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT,
                workspace_uris TEXT,
                parent_conversation_id TEXT,
                nesting_depth INTEGER,
                status TEXT,
                not_fully_idle INTEGER,
                killed INTEGER,
                last_modified_time TEXT
             );
             INSERT INTO conversation_summaries VALUES (
                '{cid}', 'Build Task', '[\"file:///tmp\"]', '', 0,
                'CASCADE_RUN_STATUS_IDLE', 1, 0, '2026-12-06 05:00:12.000000+00:00'
             );"
        ))
        .unwrap();

    let parser = AntigravityParser;
    let first = parser.scan_sessions(&scan_opts(&home)).unwrap();
    assert_eq!(
        first.len(),
        1,
        "side-question conversation must be excluded"
    );
    assert_eq!(first[0].id, cid);
    assert_eq!(first[0].status_tag, STATUS_PENDING);
    assert!(first[0].completion_id.is_empty());

    // Flip summary DB to idle (`not_fully_idle = 0`) WITHOUT modifying transcript_full.jsonl:
    // cache stamp MUST invalidate and transition status_tag to STATUS_DONE with non-empty completion_id.
    sum_db
        .execute(
            "UPDATE conversation_summaries SET not_fully_idle = 0, last_modified_time = '2026-12-06 05:00:20.000000+00:00' WHERE conversation_id = ?1",
            [cid],
        )
        .unwrap();
    // Ensure filesystem mtime bumps on fast filesystems
    let _ = std::fs::OpenOptions::new().write(true).open(&sum_db_path);
    let second = parser.scan_sessions(&scan_opts(&home)).unwrap();
    assert_eq!(second[0].status_tag, STATUS_DONE);
    assert!(second[0].completion_id.starts_with(STATUS_DONE));

    // Flip summary DB `killed = 1` -> STATUS_ABORTED + terminal_error_kind = user_interrupt.
    sum_db
        .execute(
            "UPDATE conversation_summaries SET killed = 1, last_modified_time = '2026-12-06 05:00:30.000000+00:00' WHERE conversation_id = ?1",
            [cid],
        )
        .unwrap();
    let third = parser.scan_sessions(&scan_opts(&home)).unwrap();
    assert_eq!(third[0].status_tag, STATUS_ABORTED);
    assert_eq!(
        third[0].terminal_error_kind.as_deref(),
        Some("user_interrupt")
    );
    assert_eq!(third[0].terminal_error_retryable, Some(false));

    drop(sum_db);
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn claude_status_handles_end_turn_stop_sequence_continuation_limit_and_formatted_system_error() {
    let home = temp_home("claude");
    let proj = home.join(".claude/projects/demo");
    std::fs::create_dir_all(&proj).unwrap();

    // Case 1: stop_sequence is NOT STATUS_DONE (STATUS_NONE); tool_result after end_turn invalidates DONE.
    let f1 = proj.join("c-stopseq.jsonl");
    std::fs::write(
        &f1,
        concat!(
            "{\"type\":\"user\",\"sessionId\":\"c-stopseq\",\"cwd\":\"/tmp\",\"uuid\":\"u1\",\"timestamp\":\"2026-12-06T05:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
            "{\"type\":\"assistant\",\"sessionId\":\"c-stopseq\",\"uuid\":\"a1\",\"timestamp\":\"2026-12-06T05:00:02Z\",\"message\":{\"role\":\"assistant\",\"stop_reason\":\"stop_sequence\",\"content\":[{\"type\":\"text\",\"text\":\"partial\"}]}}\n"
        ),
    )
    .unwrap();

    // Case 2: system error with `error.formatted` and non-api_error subtype -> STATUS_ABORTED + auth error.
    let f2 = proj.join("c-syserr.jsonl");
    std::fs::write(
        &f2,
        concat!(
            "{\"type\":\"user\",\"sessionId\":\"c-syserr\",\"cwd\":\"/tmp\",\"uuid\":\"u1\",\"timestamp\":\"2026-12-06T05:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
            "{\"type\":\"system\",\"subtype\":\"upstream_failure\",\"sessionId\":\"c-syserr\",\"uuid\":\"e1\",\"timestamp\":\"2026-12-06T05:00:03Z\",\"error\":{\"formatted\":\"401 Unauthorized: invalid api key\"}}\n"
        ),
    )
    .unwrap();

    // Case 3: session limit text -> STATUS_ABORTED + quota_exhausted (non-retryable).
    let f3 = proj.join("c-limit.jsonl");
    std::fs::write(
        &f3,
        concat!(
            "{\"type\":\"user\",\"sessionId\":\"c-limit\",\"cwd\":\"/tmp\",\"uuid\":\"u1\",\"timestamp\":\"2026-12-06T05:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
            "{\"type\":\"assistant\",\"sessionId\":\"c-limit\",\"uuid\":\"a1\",\"timestamp\":\"2026-12-06T05:00:03Z\",\"message\":{\"role\":\"assistant\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"You've hit your session limit. Resets at 5pm.\"}]}}\n"
        ),
    )
    .unwrap();

    // Case 4: end_turn + ai-title + continued-in -> STATUS_DONE + completion_id + superseded_by.
    let f4 = proj.join("c-done.jsonl");
    std::fs::write(
        &f4,
        concat!(
            "{\"type\":\"user\",\"sessionId\":\"c-done\",\"cwd\":\"/tmp\",\"uuid\":\"u1\",\"timestamp\":\"2026-12-06T05:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"fix tests\"}}\n",
            "{\"type\":\"ai-title\",\"sessionId\":\"c-done\",\"aiTitle\":\"Fix Tests Title\"}\n",
            "{\"type\":\"assistant\",\"sessionId\":\"c-done\",\"uuid\":\"a1\",\"timestamp\":\"2026-12-06T05:00:05Z\",\"message\":{\"role\":\"assistant\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"Tests fixed.\"}]}}\n",
            "{\"type\":\"continued-in\",\"sessionId\":\"c-done\",\"continuedInSessionId\":\"c-next\"}\n"
        ),
    )
    .unwrap();

    // Case 5: end_turn followed by user tool_result -> continued_after invalidates DONE.
    let f5 = proj.join("c-cont.jsonl");
    std::fs::write(
        &f5,
        concat!(
            "{\"type\":\"user\",\"sessionId\":\"c-cont\",\"cwd\":\"/tmp\",\"uuid\":\"u1\",\"timestamp\":\"2026-12-06T05:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"run\"}}\n",
            "{\"type\":\"assistant\",\"sessionId\":\"c-cont\",\"uuid\":\"a1\",\"timestamp\":\"2026-12-06T05:00:05Z\",\"message\":{\"role\":\"assistant\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"Running\"}]}}\n",
            "{\"type\":\"user\",\"sessionId\":\"c-cont\",\"uuid\":\"u2\",\"timestamp\":\"2026-12-06T05:00:06Z\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"t1\",\"content\":\"ok\"}]}}\n"
        ),
    )
    .unwrap();

    let rows = ClaudeParser.scan_sessions(&scan_opts(&home)).unwrap();
    let by_id = |id: &str| rows.iter().find(|r| r.id == id).unwrap().clone();

    assert_eq!(by_id("c-stopseq").status_tag, STATUS_NONE);
    assert!(by_id("c-stopseq").completion_id.is_empty());

    let syserr = by_id("c-syserr");
    assert_eq!(syserr.status_tag, STATUS_ABORTED);
    assert_eq!(syserr.terminal_error_kind.as_deref(), Some("auth"));
    assert_eq!(syserr.terminal_error_retryable, Some(false));
    assert!(syserr.last_agent_msg.contains("401 Unauthorized"));

    let lim = by_id("c-limit");
    assert_eq!(lim.status_tag, STATUS_ABORTED);
    assert_eq!(lim.terminal_error_kind.as_deref(), Some("quota_exhausted"));
    assert_eq!(lim.terminal_error_retryable, Some(false));

    let done = by_id("c-done");
    assert_eq!(done.status_tag, STATUS_DONE);
    assert!(done.completion_id.starts_with(STATUS_DONE));
    assert_eq!(done.native_title.as_deref(), Some("Fix Tests Title"));
    assert_eq!(done.superseded_by.as_deref(), Some("c-next"));

    assert_eq!(by_id("c-cont").status_tag, STATUS_NONE);

    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn codex_activity_clock_multi_turn_item_completed_and_superseded_error_excerpt() {
    let home = temp_home("codex");
    let day = home.join(".codex/sessions/2026/12/06");
    std::fs::create_dir_all(&day).unwrap();

    let f = day.join("rollout-2026-12-06T05-00-00-11111111-1111-4111-8111-111111111111.jsonl");
    std::fs::write(
        &f,
        concat!(
            "{\"type\":\"session_meta\",\"timestamp\":\"2026-12-01T00:00:00Z\",\"payload\":{\"id\":\"11111111-1111-4111-8111-111111111111\",\"cwd\":\"/tmp\"}}\n",
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-12-01T00:00:01Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"t1\"}}\n",
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-12-01T00:00:02Z\",\"payload\":{\"type\":\"user_message\",\"message\":\"first prompt\"}}\n",
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-12-01T00:00:05Z\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"t1\",\"last_agent_message\":\"real reply 1\"}}\n",
            // Turn 2 terminal error WITHOUT intervening task_started must NOT be dropped by stale bound_turn!
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-12-01T00:00:10Z\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"t2\",\"error\":{\"code\":\"usage_limit_exceeded\",\"message\":\"The usage limit has been reached\"}}}\n",
            // Metadata-only write days later must NOT advance event_time!
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-12-06T05:00:00Z\",\"payload\":{\"type\":\"thread_settings_applied\"}}\n"
        ),
    )
    .unwrap();

    let rows = CodexParser.scan_sessions(&scan_opts(&home)).unwrap();
    assert_eq!(rows.len(), 1);
    let r = &rows[0];
    assert_eq!(r.status_tag, STATUS_ABORTED);
    assert_eq!(r.terminal_error_kind.as_deref(), Some("quota_exhausted"));
    assert_eq!(r.terminal_error_retryable, Some(false));
    assert!(r.completion_id.starts_with(STATUS_ABORTED));
    // event_time stays at 2026-12-01T00:00:10Z, NOT 2026-12-06!
    assert!(r.event_time.unwrap() < 1_796_200_000.0);

    // Now append a new user prompt + item_completed (no assistant text yet):
    // status must flip to STATUS_PENDING and stale quota error excerpt must revert to "real reply 1"!
    let mut text = std::fs::read_to_string(&f).unwrap();
    text.push_str(
        "{\"type\":\"event_msg\",\"timestamp\":\"2026-12-06T05:01:00Z\",\"payload\":{\"type\":\"user_message\",\"message\":\"retry now\"}}\n",
    );
    text.push_str(
        "{\"type\":\"event_msg\",\"timestamp\":\"2026-12-06T05:01:02Z\",\"payload\":{\"type\":\"item_completed\",\"turn_id\":\"t3\"}}\n",
    );
    std::fs::write(&f, text).unwrap();

    let rows2 = CodexParser.scan_sessions(&scan_opts(&home)).unwrap();
    let r2 = &rows2[0];
    assert_eq!(r2.status_tag, STATUS_PENDING);
    assert!(r2.completion_id.is_empty());
    assert_eq!(r2.last_agent_msg, "real reply 1");
    assert_eq!(r2.last_msg_role.as_deref(), Some("user"));

    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn pi_user_message_resets_prior_error_stop_reason_and_error_message_forces_aborted() {
    let home = temp_home("pi");
    let sess_dir = home.join(".pi/agent/sessions/proj");
    std::fs::create_dir_all(&sess_dir).unwrap();

    // Case 1: Error followed by new user message MUST become STATUS_PENDING (not stuck STATUS_ABORTED).
    let f1 = sess_dir.join("p1.jsonl");
    std::fs::write(
        &f1,
        concat!(
            "{\"type\":\"session\",\"id\":\"pi-recover\",\"cwd\":\"/tmp\",\"timestamp\":1700000000000}\n",
            "{\"type\":\"message\",\"id\":\"m1\",\"parentId\":null,\"timestamp\":1700000001000,\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
            "{\"type\":\"message\",\"id\":\"m2\",\"parentId\":\"m1\",\"timestamp\":1700000002000,\"message\":{\"role\":\"assistant\",\"stopReason\":\"error\",\"errorMessage\":\"429 Too Many Requests\",\"content\":[]}}\n",
            "{\"type\":\"message\",\"id\":\"m3\",\"parentId\":\"m2\",\"timestamp\":1700000003000,\"message\":{\"role\":\"user\",\"content\":\"try again\"}}\n"
        ),
    )
    .unwrap();

    // Case 2: Assistant with errorMessage but missing stopReason MUST become STATUS_ABORTED.
    let f2 = sess_dir.join("p2.jsonl");
    std::fs::write(
        &f2,
        concat!(
            "{\"type\":\"session\",\"id\":\"pi-errm\",\"cwd\":\"/tmp\",\"timestamp\":1700000000000}\n",
            "{\"type\":\"message\",\"id\":\"m1\",\"parentId\":null,\"timestamp\":1700000001000,\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
            "{\"type\":\"message\",\"id\":\"m2\",\"parentId\":\"m1\",\"timestamp\":1700000002000,\"message\":{\"role\":\"assistant\",\"errorMessage\":\"429 Too Many Requests\",\"content\":[]}}\n"
        ),
    )
    .unwrap();

    let rows = PiParser.scan_sessions(&scan_opts(&home)).unwrap();
    let by_id = |id: &str| rows.iter().find(|r| r.id == id).unwrap().clone();

    let rec = by_id("pi-recover");
    assert_eq!(rec.status_tag, STATUS_PENDING);
    assert!(rec.completion_id.is_empty());

    let errm = by_id("pi-errm");
    assert_eq!(errm.status_tag, STATUS_ABORTED);
    assert_eq!(errm.terminal_error_kind.as_deref(), Some("rate_limited"));
    assert_eq!(errm.terminal_error_retryable, Some(true));
    assert!(errm.completion_id.starts_with(STATUS_ABORTED));

    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn opencode_v1_and_v2_reset_error_on_new_user_filter_archived_and_use_db_time_updated() {
    let home = temp_home("opencode");
    let db_dir = home.join(".local/share/opencode");
    std::fs::create_dir_all(&db_dir).unwrap();
    let db_path = db_dir.join("opencode.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, title TEXT, directory TEXT, time_updated INTEGER, time_archived INTEGER);
         CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
         CREATE TABLE part (id TEXT, message_id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
         CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, title TEXT, directory TEXT, time_updated INTEGER, time_archived INTEGER);
         CREATE TABLE session_message (id TEXT, session_id TEXT, seq INTEGER, type TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);

         -- v1 session: prior error followed by new user prompt -> STATUS_PENDING (not stuck ABORTED!)
         INSERT INTO session VALUES ('v1_rec', NULL, 'V1 Recover', '/tmp', 1796500000000, NULL);
         INSERT INTO message VALUES ('m1', 'v1_rec', 1796499900000, 1796499900000, '{\"role\":\"user\"}');
         INSERT INTO part VALUES ('p1', 'm1', 'v1_rec', 1796499900000, 1796499900000, '{\"type\":\"text\",\"text\":\"first\"}');
         INSERT INTO message VALUES ('m2', 'v1_rec', 1796499910000, 1796499910000, '{\"role\":\"assistant\",\"finish\":\"error\",\"error\":{\"message\":\"boom\"}}');
         INSERT INTO message VALUES ('m3', 'v1_rec', 1796499920000, 1796499920000, '{\"role\":\"user\"}');
         INSERT INTO part VALUES ('p3', 'm3', 'v1_rec', 1796499920000, 1796499920000, '{\"type\":\"text\",\"text\":\"retry\"}');

         -- v1 archived session must be excluded
         INSERT INTO session VALUES ('v1_arch', NULL, 'Archived', '/tmp', 1796500000000, 1796500001000);
         INSERT INTO message VALUES ('ma1', 'v1_arch', 1796499900000, 1796499900000, '{\"role\":\"user\"}');
         INSERT INTO part VALUES ('pa1', 'ma1', 'v1_arch', 1796499900000, 1796499900000, '{\"type\":\"text\",\"text\":\"archived\"}');

         -- v2 session: error followed by empty-text user attachment -> STATUS_PENDING
         INSERT INTO session_v2 VALUES ('v2_rec', NULL, 'V2 Recover', '/tmp', 1796500010000, NULL);
         INSERT INTO session_message VALUES ('sm1', 'v2_rec', 1, 'user', 1796499900000, 1796499900000, '{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"hi\"}]}');
         INSERT INTO session_message VALUES ('sm2', 'v2_rec', 2, 'assistant', 1796499910000, 1796499910000, '{\"role\":\"assistant\",\"error\":{\"message\":\"503 Service Unavailable\"}}');
         INSERT INTO session_message VALUES ('sm3', 'v2_rec', 3, 'user', 1796499920000, 1796499920000, '{\"role\":\"user\",\"content\":[]}');

         -- v2 done session -> STATUS_DONE + non-empty completion_id
         INSERT INTO session_v2 VALUES ('v2_done', NULL, 'V2 Done', '/tmp', 1796500020000, NULL);
         INSERT INTO session_message VALUES ('sd1', 'v2_done', 1, 'user', 1796499900000, 1796499900000, '{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"hi\"}]}');
         INSERT INTO session_message VALUES ('sd2', 'v2_done', 2, 'assistant', 1796499910000, 1796499910000, '{\"role\":\"assistant\",\"finish\":\"stop\",\"content\":[{\"type\":\"text\",\"text\":\"all set\"}]}');"
    )
    .unwrap();
    drop(conn);

    let rows = OpenCodeParser.scan_sessions(&scan_opts(&home)).unwrap();
    assert!(
        rows.iter().all(|r| r.id != "v1_arch"),
        "archived OpenCode session must be filtered out"
    );
    let by_id = |id: &str| rows.iter().find(|r| r.id == id).unwrap().clone();

    let v1 = by_id("v1_rec");
    assert_eq!(v1.status_tag, STATUS_PENDING);
    assert_eq!(v1.time_source, "db_time_updated");
    assert!((v1.mtime - 1796500000.0).abs() < 1.0);

    let v2 = by_id("v2_rec");
    assert_eq!(v2.status_tag, STATUS_PENDING);
    assert_eq!(v2.time_source, "db_time_updated");

    let v2d = by_id("v2_done");
    assert_eq!(v2d.status_tag, STATUS_DONE);
    assert!(v2d.completion_id.starts_with(STATUS_DONE));

    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn cursor_heuristic_done_keeps_empty_completion_id_and_recovers_store_meta_title() {
    let home = temp_home("cursor");
    let chat = home.join(".cursor/chats/ws1/chat_1234567890ab");
    std::fs::create_dir_all(&chat).unwrap();
    std::fs::write(
        chat.join("meta.json"),
        r#"{"cwd":"/tmp","hasConversation":true,"updatedAtMs":1796500000000}"#,
    )
    .unwrap();
    let conn = Connection::open(chat.join("store.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
         CREATE TABLE blobs (data BLOB);
         INSERT INTO meta VALUES ('0', '{\"name\":\"Recovered Store Title\"}');
         INSERT INTO blobs VALUES (CAST('{\"role\":\"user\",\"content\":\"hello\"}' AS BLOB));",
    )
    .unwrap();
    drop(conn);

    let rows = CursorParser.scan_sessions(&scan_opts(&home)).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].native_title.as_deref(),
        Some("Recovered Store Title")
    );
    assert!(
        rows[0].completion_id.is_empty(),
        "Cursor list heuristic must keep completion_id empty"
    );

    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn effective_session_time_completion_id_and_error_taxonomy_match_contract() {
    // Active file within 1 hour keeps file_mtime.
    let (mt, src) = effective_session_time(1_796_500_500.0, Some(1_796_500_000.0));
    assert_eq!(mt, 1_796_500_500.0);
    assert_eq!(src, "file_mtime");

    // Stale mtime (> 3600s after event_time) falls back to event_time.
    let (mt2, src2) = effective_session_time(1_796_510_000.0, Some(1_796_500_000.0));
    assert_eq!(mt2, 1_796_500_000.0);
    assert_eq!(src2, "event_time_stale_mtime");

    // completion_id_for is empty for non-terminal states or empty anchor.
    assert!(completion_id_for(STATUS_PENDING, "a", "hello").is_empty());
    assert!(completion_id_for(STATUS_DONE, "", "hello").is_empty());
    let cid1 = completion_id_for(STATUS_DONE, "turn-1", "same text");
    let cid2 = completion_id_for(STATUS_DONE, "turn-2", "same text");
    assert_ne!(cid1, cid2);

    // Closed error taxonomy matches retryable vs terminal semantics.
    assert_eq!(
        classify_error("codex", "", "usage_limit_exceeded", "limit"),
        ("quota_exhausted", Some(false))
    );
    assert_eq!(
        classify_error("pi", "", "", "429 Too Many Requests"),
        ("rate_limited", Some(true))
    );
    assert_eq!(
        classify_error("claude", "", "", "failed after 3 retry attempts"),
        ("provider_error", Some(false))
    );
    assert_eq!(
        classify_error("claude", "", "", "Request interrupted by user"),
        ("user_interrupt", Some(false))
    );
}

#[test]
fn antigravity_turn_tracker_prunes_pre_restart_orphaned_async_tasks() {
    let mut tr = AntigravityTurnTracker::new();
    // Old orphaned background task from a previous process at 10:00:00Z
    tr.observe(
        &json!({
            "step_index": 155,
            "type": "GENERIC",
            "status": "RUNNING",
            "created_at": "2026-12-07T09:59:32Z",
            "content": "Tool is running as a background task with task id: cid/task-155"
        }),
        1,
    );
    // New task launched after process restart at 11:20:00Z
    tr.observe(
        &json!({
            "step_index": 170,
            "type": "GENERIC",
            "status": "RUNNING",
            "created_at": "2026-12-07T11:20:32Z",
            "content": "Tool is running as a background task with task id: cid/task-170"
        }),
        2,
    );

    // Cutoff at 11:19:00Z (process restarted at 11:19:03Z)
    let cutoff = 1_796_642_340.0; // 2026-12-07T11:19:00Z
    assert_eq!(
        tr.real_pending_async_since(Some(cutoff)),
        vec!["cid/task-170".to_string()]
    );
    assert!(tr.has_real_pending_async_since(Some(cutoff)));

    tr.prune_async_before(cutoff);
    assert_eq!(tr.real_pending_async(), vec!["cid/task-170".to_string()]);

    // If cutoff is after both tasks, none remain
    tr.prune_async_before(1_796_650_000.0);
    assert!(!tr.has_real_pending_async());
}

#[test]
fn liveness_process_start_sec_reports_current_process() {
    let started = seshkit_core::liveness::process_start_sec(std::process::id());
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    assert!(
        started.is_some_and(|s| s > 1_700_000_000),
        "expected valid Unix epoch start_sec for current process, got {started:?}"
    );
    assert_eq!(seshkit_core::liveness::process_start_sec(0), None);
}

#[test]
fn antigravity_turn_tracker_supersedes_unanswered_sync_tool_call_on_later_planner_response() {
    let mut tr = AntigravityTurnTracker::new();
    tr.observe(
        &json!({"step_index": 1, "type": "USER_INPUT", "status": "DONE", "content": "<USER_REQUEST>ship build</USER_REQUEST>"}),
        1,
    );
    // Step 2 issues a synchronous tool call whose result row (step 3) was dropped/skipped
    // before SYSTEM_MESSAGE (step 4) and a subsequent PLANNER_RESPONSE (step 5).
    tr.observe(
        &json!({
            "step_index": 2,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{"name": "run_command", "args": {"CommandLine": "xcodebuild"}}]
        }),
        2,
    );
    assert_eq!(tr.status_tag(None, "ship build"), STATUS_PENDING);

    tr.observe(
        &json!({"step_index": 4, "source": "SYSTEM", "type": "SYSTEM_MESSAGE", "status": "DONE", "content": "<SYSTEM_MESSAGE>Reminder</SYSTEM_MESSAGE>"}),
        3,
    );
    tr.observe(
        &json!({
            "step_index": 5,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{"name": "update_steps", "args": {"steps": []}}]
        }),
        4,
    );
    tr.observe(
        &json!({"step_index": 6, "type": "GENERIC", "status": "DONE", "content": "OK"}),
        5,
    );
    tr.observe(
        &json!({"step_index": 7, "type": "PLANNER_RESPONSE", "status": "DONE", "content": "Delivered Build 36.", "tool_calls": []}),
        6,
    );
    assert_eq!(tr.open_tool_calls(), 0);
    assert_eq!(tr.status_tag(None, "ship build"), STATUS_DONE);
}

#[test]
fn antigravity_summary_update_does_not_invalidate_unrelated_sessions_or_rewrite_idle_shm() {
    let home = temp_home("agy-no-broadcast-inval");
    let root = home.join(".gemini/antigravity-cli");
    let cid_a = "11111111-1111-4111-8111-111111111111";
    let cid_b = "22222222-2222-4222-8222-222222222222";
    let convs = root.join("conversations");
    std::fs::create_dir_all(&convs).unwrap();

    for (cid, prompt) in [(cid_a, "Cold session A"), (cid_b, "Active session B")] {
        let logs = root.join("brain").join(cid).join(".system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(
            logs.join("transcript_full.jsonl"),
            format!(
                "{{\"step_index\":1,\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-06T05:00:00Z\",\"content\":\"<USER_REQUEST>{prompt}</USER_REQUEST>\"}}\n\
                 {{\"step_index\":2,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-06T05:00:10Z\",\"content\":\"Done\",\"tool_calls\":[]}}\n"
            ),
        )
        .unwrap();

        let db_path = convs.join(format!("{cid}.db"));
        let c = Connection::open(&db_path).unwrap();
        c.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE trajectory_meta (trajectory_type INTEGER);
             INSERT INTO trajectory_meta VALUES (1);
             CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, step_payload BLOB);",
        )
        .unwrap();
        c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        drop(c);
        // Leave 0-byte -wal and 32K -shm just like real idle Antigravity conversation DBs.
        std::fs::write(convs.join(format!("{cid}.db-wal")), b"").unwrap();
        std::fs::write(convs.join(format!("{cid}.db-shm")), vec![0u8; 32768]).unwrap();
    }

    let sum_db_path = root.join("conversation_summaries.db");
    let sum_db = Connection::open(&sum_db_path).unwrap();
    sum_db
        .execute_batch(&format!(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT,
                workspace_uris TEXT,
                parent_conversation_id TEXT,
                nesting_depth INTEGER,
                status TEXT,
                not_fully_idle INTEGER,
                killed INTEGER,
                last_modified_time TEXT
             );
             INSERT INTO conversation_summaries VALUES
                ('{cid_a}', 'Cold A', '[\"file:///tmp\"]', '', 0, 'CASCADE_RUN_STATUS_IDLE', 0, 0, '2026-12-06 05:00:10+00:00'),
                ('{cid_b}', 'Active B', '[\"file:///tmp\"]', '', 0, 'CASCADE_RUN_STATUS_IDLE', 1, 0, '2026-12-06 05:00:12+00:00');"
        ))
        .unwrap();

    let parser = AntigravityParser;
    let first = parser.scan_sessions(&scan_opts(&home)).unwrap();
    assert_eq!(first.len(), 2);

    // Record session A's -shm mtime after the first cold scan; it should never be rewritten again.
    let shm_a = convs.join(format!("{cid_a}.db-shm"));
    let shm_a_mtime_before = std::fs::metadata(&shm_a).unwrap().modified().unwrap();

    // Sleep briefly so any filesystem write to -shm would visibly advance its mtime.
    std::thread::sleep(std::time::Duration::from_millis(25));

    // Mutate ONLY session B in conversation_summaries.db (simulating active agent B finishing).
    sum_db
        .execute(
            "UPDATE conversation_summaries SET not_fully_idle = 0, last_modified_time = '2026-12-06 05:00:30+00:00' WHERE conversation_id = ?1",
            [cid_b],
        )
        .unwrap();

    let second = parser.scan_sessions(&scan_opts(&home)).unwrap();
    assert_eq!(second.len(), 2);
    let row_b = second.iter().find(|s| s.id == cid_b).unwrap();
    assert_eq!(
        row_b.status_tag, STATUS_DONE,
        "session B must still invalidate and transition to STATUS_DONE"
    );

    // Session A's -shm must remain completely untouched (0 bytes written).
    let shm_a_mtime_after = std::fs::metadata(&shm_a).unwrap().modified().unwrap();
    assert_eq!(
        shm_a_mtime_before, shm_a_mtime_after,
        "unrelated cold session A must not have its .db-shm rewritten when session B updates"
    );

    drop(sum_db);
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn antigravity_subagent_error_system_message_resolves_pending_async() {
    use seshkit_core::parsers::antigravity::AntigravityTurnTracker;
    let mut tracker = AntigravityTurnTracker::default();
    let rows = [
        serde_json::json!({"step_index": 1, "type": "USER_INPUT", "status": "DONE", "content": "fix icon"}),
        serde_json::json!({"step_index": 2, "type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": [{"name": "invoke_subagent", "args": {}}]}),
        serde_json::json!({"step_index": 3, "type": "GENERIC", "status": "DONE", "content": "Created the following subagent:\n{\"conversationId\":\"ca8689b5-8606-4786-ad25-42771aafc208\"}"}),
        serde_json::json!({"step_index": 4, "type": "SYSTEM_MESSAGE", "status": "DONE", "content": "[Message] timestamp=2026-12-19T16:53:21Z sender=system priority=MESSAGE_PRIORITY_HIGH content=The subagent Icon Edge Fixer (image-generator) with id \"ca8689b5-8606-4786-ad25-42771aafc208\" encountered an error and has either stopped or failed to start execution: RESOURCE_EXHAUSTED (code 429)."}),
        serde_json::json!({"step_index": 5, "type": "PLANNER_RESPONSE", "status": "DONE", "content": "All done."}),
    ];
    for (idx, v) in rows.iter().enumerate() {
        tracker.observe(v, idx + 1);
    }
    assert_eq!(tracker.status_tag(None, "fix icon"), STATUS_DONE);
}

fn pb_varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn pb_field_varint(field: u64, v: u64, out: &mut Vec<u8>) {
    pb_varint(field << 3, out);
    pb_varint(v, out);
}

fn pb_field_bytes(field: u64, payload: &[u8], out: &mut Vec<u8>) {
    pb_varint((field << 3) | 2, out);
    pb_varint(payload.len() as u64, out);
    out.extend_from_slice(payload);
}

#[test]
fn antigravity_leaked_not_fully_idle_without_concrete_activity_settles_done() {
    use seshkit_core::parsers::antigravity::decode_raw_summary_activity;

    let home = temp_home("ag-leaked-nfi");
    let root = home.join(".gemini/antigravity-cli");
    let cid = "04e17e26-308d-47da-8634-327318f9de9e";
    let logs = root.join("brain").join(cid).join(".system_generated/logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(
        logs.join("transcript_full.jsonl"),
        concat!(
            "{\"step_index\":413,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-26T06:16:41Z\",\"content\":\"<USER_REQUEST>\\n/repomem-sync\\n</USER_REQUEST>\"}\n",
            "{\"step_index\":442,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-26T06:18:33Z\",\"content\":\"Synced cleanly.\"}\n"
        ),
    )
    .unwrap();

    // Real bg task raw_summary: not_fully_idle(21)=1, has_activity(26)=1, background_task_count(29)=1.
    let mut raw_with_bg = Vec::new();
    pb_field_bytes(1, b"Investigate SQL approval", &mut raw_with_bg);
    pb_field_varint(5, 1, &mut raw_with_bg); // CASCADE_RUN_STATUS_IDLE
    pb_field_varint(21, 1, &mut raw_with_bg);
    pb_field_varint(26, 1, &mut raw_with_bg);
    pb_field_varint(29, 1, &mut raw_with_bg);

    let d_bg = decode_raw_summary_activity(&raw_with_bg).unwrap();
    assert!(d_bg.has_raw_summary);
    assert_eq!(d_bg.background_task_count, 1);
    assert!(d_bg.has_concrete_activity());

    // Leaked raw_summary: not_fully_idle(21)=1, has_activity(26)=1, ZERO bg/children/subagents/waiting.
    let mut raw_leaked = Vec::new();
    pb_field_bytes(1, b"Investigate SQL approval", &mut raw_leaked);
    pb_field_varint(5, 1, &mut raw_leaked);
    pb_field_varint(21, 1, &mut raw_leaked);
    pb_field_varint(26, 1, &mut raw_leaked);

    let d_leaked = decode_raw_summary_activity(&raw_leaked).unwrap();
    assert!(d_leaked.has_raw_summary);
    assert!(!d_leaked.has_concrete_activity());
    assert!(!d_leaked.corroborates_not_fully_idle());

    // Active subagent raw_summary: field 30 = 1.
    let mut raw_subagent = raw_leaked.clone();
    pb_field_varint(30, 1, &mut raw_subagent);
    assert!(decode_raw_summary_activity(&raw_subagent)
        .unwrap()
        .has_concrete_activity());

    // Active child conversation raw_summary: field 18 = 1.
    let mut raw_child = raw_leaked.clone();
    pb_field_varint(18, 1, &mut raw_child);
    assert!(decode_raw_summary_activity(&raw_child)
        .unwrap()
        .has_concrete_activity());

    // Waiting steps raw_summary: field 8 non-empty.
    let mut raw_waiting = raw_leaked.clone();
    pb_field_bytes(8, b"\x08\x01", &mut raw_waiting);
    assert!(decode_raw_summary_activity(&raw_waiting)
        .unwrap()
        .has_concrete_activity());

    let sum_db_path = root.join("conversation_summaries.db");
    let sum_db = Connection::open(&sum_db_path).unwrap();
    sum_db
        .execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT,
                workspace_uris TEXT,
                parent_conversation_id TEXT,
                nesting_depth INTEGER,
                status TEXT,
                not_fully_idle INTEGER,
                killed INTEGER,
                last_modified_time TEXT,
                has_waiting_steps INTEGER,
                raw_summary BLOB
             );",
        )
        .unwrap();

    // 1) Control: genuine background_task_count = 1 MUST remain STATUS_PENDING.
    sum_db
        .execute(
            "INSERT INTO conversation_summaries VALUES (?1, 'SQL', '[\"file:///tmp\"]', '', 0, 'CASCADE_RUN_STATUS_IDLE', 1, 0, '2026-12-26 06:18:43+00:00', 0, ?2)",
            rusqlite::params![cid, &raw_with_bg],
        )
        .unwrap();
    let parser = AntigravityParser;
    let s1 = parser.scan_sessions(&scan_opts(&home)).unwrap();
    assert_eq!(s1[0].status_tag, STATUS_PENDING);

    // 2) Leaked not_fully_idle = 1 with background_task_count = 0 MUST invalidate cache and settle STATUS_DONE.
    sum_db
        .execute(
            "UPDATE conversation_summaries SET raw_summary = ?1 WHERE conversation_id = ?2",
            rusqlite::params![&raw_leaked, cid],
        )
        .unwrap();
    let s2 = parser.scan_sessions(&scan_opts(&home)).unwrap();
    assert_eq!(s2[0].status_tag, STATUS_DONE);
    assert!(s2[0].completion_id.starts_with(STATUS_DONE));

    // 3) SQL has_waiting_steps = 1 with leaked raw_summary MUST stay STATUS_PENDING.
    sum_db
        .execute(
            "UPDATE conversation_summaries SET has_waiting_steps = 1 WHERE conversation_id = ?1",
            [cid],
        )
        .unwrap();
    let s3 = parser.scan_sessions(&scan_opts(&home)).unwrap();
    assert_eq!(s3[0].status_tag, STATUS_PENDING);

    // 4) Legacy NULL raw_summary + not_fully_idle = 1 conservatively stays STATUS_PENDING.
    sum_db
        .execute(
            "UPDATE conversation_summaries SET has_waiting_steps = 0, raw_summary = NULL WHERE conversation_id = ?1",
            [cid],
        )
        .unwrap();
    let s4 = parser.scan_sessions(&scan_opts(&home)).unwrap();
    assert_eq!(s4[0].status_tag, STATUS_PENDING);

    drop(sum_db);
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn antigravity_reconciles_canceled_bg_task_from_companion_db_without_clearing_subagents() {
    let home = temp_home("ag-reconcile-bg-db");
    let root = home.join(".gemini/antigravity-cli");
    let cid = "379c013c-cc0c-4058-a430-184cd000efe1";
    let logs = root.join("brain").join(cid).join(".system_generated/logs");
    let convs = root.join("conversations");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::create_dir_all(&convs).unwrap();

    // Background task launched at step 251 (RUNNING), followed by parking PLANNER_RESPONSE (DONE)
    // with NO subsequent SYSTEM_MESSAGE (exact live 379c013c failure mode).
    let tp = logs.join("transcript_full.jsonl");
    std::fs::write(
        &tp,
        format!(
            concat!(
                "{{\"step_index\":249,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-26T05:53:05Z\",\"content\":\"<USER_REQUEST>\\nbuild ios\\n</USER_REQUEST>\"}}\n",
                "{{\"step_index\":250,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-26T05:53:10Z\",\"tool_calls\":[{{\"name\":\"run_command\",\"args\":{{\"CommandLine\":\"xcodebuild\"}}}}]}}\n",
                "{{\"step_index\":251,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"RUNNING\",\"created_at\":\"2026-12-26T05:53:17Z\",\"content\":\"Created At: 2026-12-26T13:53:17+08:00\\nTool is running as a background task with task id: {cid}/task-251\"}}\n",
                "{{\"step_index\":252,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-26T05:53:28Z\",\"content\":\"Building IPA now.\"}}\n"
            ),
            cid = cid
        ),
    )
    .unwrap();

    // 1) Companion DB still has step 251 as RUNNING (status = 2): MUST stay STATUS_PENDING.
    let cdb_path = convs.join(format!("{cid}.db"));
    let cdb = Connection::open(&cdb_path).unwrap();
    cdb.execute_batch(
        "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, status INTEGER, step_payload BLOB);
         INSERT INTO steps VALUES (251, 132, 2, X''), (252, 15, 3, X'');",
    )
    .unwrap();

    let parser = AntigravityParser;
    let s_running = parser.scan_sessions(&scan_opts(&home)).unwrap();
    assert_eq!(s_running[0].status_tag, STATUS_PENDING);

    // 2) Companion DB flips step 251 to CANCELED (status = 6) with NO new JSONL line:
    //    cache stamp MUST invalidate via companion DB change and settle to STATUS_DONE.
    cdb.execute("UPDATE steps SET status = 6 WHERE idx = 251", [])
        .unwrap();
    let s_canceled = parser.scan_sessions(&scan_opts(&home)).unwrap();
    assert_eq!(s_canceled[0].status_tag, STATUS_DONE);
    assert!(s_canceled[0].completion_id.starts_with(STATUS_DONE));

    // 3) Synchronous invoke_subagent launch has parent step status = DONE (3) immediately in DB,
    //    yet MUST remain STATUS_PENDING until subagent SYSTEM_MESSAGE arrives.
    let cid_sub = "sub-parent-0000-0000-0000-000000000001";
    let logs_sub = root
        .join("brain")
        .join(cid_sub)
        .join(".system_generated/logs");
    std::fs::create_dir_all(&logs_sub).unwrap();
    std::fs::write(
        logs_sub.join("transcript_full.jsonl"),
        concat!(
            "{\"step_index\":1,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-26T05:53:05Z\",\"content\":\"<USER_REQUEST>\\ndelegate\\n</USER_REQUEST>\"}\n",
            "{\"step_index\":2,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-26T05:53:06Z\",\"tool_calls\":[{\"name\":\"invoke_subagent\",\"args\":{}}]}\n",
            "{\"step_index\":3,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"2026-12-26T05:53:07Z\",\"content\":\"Created the following subagent:\\n{\\\"conversationId\\\":\\\"child-123\\\"}\"}\n",
            "{\"step_index\":4,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-26T05:53:08Z\",\"content\":\"Waiting on subagent.\"}\n"
        ),
    )
    .unwrap();
    let sub_db = Connection::open(convs.join(format!("{cid_sub}.db"))).unwrap();
    sub_db
        .execute_batch(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, status INTEGER, step_payload BLOB);
             INSERT INTO steps VALUES (3, 132, 3, X''), (4, 15, 3, X'');",
        )
        .unwrap();
    let s_all = parser.scan_sessions(&scan_opts(&home)).unwrap();
    let sub_row = s_all.iter().find(|s| s.id == cid_sub).unwrap();
    assert_eq!(
        sub_row.status_tag, STATUS_PENDING,
        "invoke_subagent parent step DONE in DB must not clear running child subagent"
    );

    drop(sub_db);
    drop(cdb);
    let _ = std::fs::remove_dir_all(home);
}
