use super::super::read_activity;
use rusqlite::Connection;
use serde_json::{json, Value};

fn tmp_dir(tag: &str) -> std::path::PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "seshkit-act-rt-{tag}-{}-{nonce}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn opencode_v2_wal_and_cursor_sqlite_activity_snapshots() {
    let dir = tmp_dir("sqlite");
    let oc_db = dir.join("opencode.db");
    let writer = Connection::open(&oc_db).unwrap();
    writer
        .execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE session_v2 (id TEXT PRIMARY KEY, title TEXT, directory TEXT, parent_id TEXT, time_updated INTEGER);
             CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, seq INTEGER, type TEXT, data TEXT, time_created INTEGER);",
        )
        .unwrap();
    writer
        .execute(
            "INSERT INTO session_v2 VALUES ('ses_oc1', 'Title', '/tmp', NULL, 1796000000000)",
            [],
        )
        .unwrap();
    writer
        .execute(
            "INSERT INTO session_message VALUES ('m1', 'ses_oc1', 1, 'user', ?1, 1796000001000)",
            [
                json!({"text": "Fix bug [session-control run=run_abc123 message=initial]"})
                    .to_string(),
            ],
        )
        .unwrap();
    writer
        .execute(
            "INSERT INTO session_message VALUES ('m2', 'ses_oc1', 2, 'assistant', ?1, 1796000002000)",
            [json!({
                "modelID": "claude-sonnet-4-5",
                "tokens": {"input": 120, "output": 40, "cache": {"read": 10, "write": 5}},
                "finish": "tool-calls",
                "parts": [{"type": "tool", "id": "q1", "name": "question", "state": {"status": "running", "input": {"questions": []}}}]
            })
            .to_string()],
        )
        .unwrap();
    let snap1: Value =
        serde_json::to_value(read_activity("opencode", "ses_oc1", &oc_db).unwrap()).unwrap();
    assert_eq!(snap1["turns"][0]["outcome"]["status"], "awaiting_input");
    assert_eq!(snap1["events"][1]["interaction"]["resolution"], "pending");

    writer
        .execute(
            "UPDATE session_message SET data=?1 WHERE id='m2'",
            [json!({
                "modelID": "claude-sonnet-4-5",
                "tokens": {"input": 120, "output": 40, "cache": {"read": 10, "write": 5}},
                "finish": "tool-calls",
                "parts": [{"type": "tool", "id": "q1", "name": "question", "state": {"status": "completed", "input": {"questions": []}, "content": "yes"}}]
            })
            .to_string()],
        )
        .unwrap();
    writer
        .execute(
            "INSERT INTO session_message VALUES ('m3', 'ses_oc1', 3, 'assistant', ?1, 1796000003000)",
            [json!({
                "modelID": "claude-sonnet-4-5",
                "tokens": {"input": 150, "output": 30},
                "finish": "stop",
                "parts": [{"type": "text", "text": "All fixed"}]
            })
            .to_string()],
        )
        .unwrap();
    let snap2: Value =
        serde_json::to_value(read_activity("opencode", "ses_oc1", &oc_db).unwrap()).unwrap();
    assert_ne!(snap1["revision"], snap2["revision"]);
    assert_eq!(snap2["turns"][0]["outcome"]["status"], "completed");
    assert_eq!(snap2["turns"][0]["outcome"]["evidence"]["origin"], "native");
    assert_eq!(snap2["turns"][0]["outcome"]["stop_reason"], "stop");
    assert_eq!(snap2["events"][1]["interaction"]["resolution"], "answered");
    drop(writer);

    // OpenCode v2.4.1+ normalized `session_part` layout (empty `session_message.data.content`).
    let oc_part_db = dir.join("opencode-part.db");
    let pwriter = Connection::open(&oc_part_db).unwrap();
    pwriter
        .execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE session_v2 (id TEXT PRIMARY KEY, title TEXT, directory TEXT, parent_id TEXT, time_updated INTEGER);
             CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, seq INTEGER, type TEXT, data TEXT, time_created INTEGER);
             CREATE TABLE session_part (message_id TEXT NOT NULL, session_id TEXT NOT NULL, ordinal INTEGER NOT NULL, type TEXT NOT NULL, call_id TEXT, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY(message_id, ordinal));",
        )
        .unwrap();
    pwriter
        .execute(
            "INSERT INTO session_v2 VALUES ('ses_p2', 'Part Title', '/tmp', NULL, 1796000010000)",
            [],
        )
        .unwrap();
    pwriter
        .execute(
            "INSERT INTO session_message VALUES ('pm1', 'ses_p2', 1, 'user', ?1, 1796000001000)",
            [json!({"text": "run release"}).to_string()],
        )
        .unwrap();
    pwriter
        .execute(
            "INSERT INTO session_message VALUES ('pm2', 'ses_p2', 2, 'assistant', ?1, 1796000002000)",
            [json!({"model": {"id": "deepseek-v4.1-flash"}, "tokens": {"input": 100, "output": 25}, "content": [], "finish": "tool-calls"}).to_string()],
        )
        .unwrap();
    pwriter
        .execute(
            "INSERT INTO session_part VALUES ('pm2', 'ses_p2', 0, 'reasoning', NULL, 1796000002100, 1796000002100, ?1)",
            [json!({"type": "reasoning", "text": "checking plan"}).to_string()],
        )
        .unwrap();
    pwriter
        .execute(
            "INSERT INTO session_part VALUES ('pm2', 'ses_p2', 1, 'text', NULL, 1796000002200, 1796000002200, ?1)",
            [json!({"type": "text", "text": "Starting release"}).to_string()],
        )
        .unwrap();
    pwriter
        .execute(
            "INSERT INTO session_part VALUES ('pm2', 'ses_p2', 2, 'tool', 'call_1', 1796000002300, 1796000002300, ?1)",
            [json!({"type": "tool", "id": "call_1", "name": "shell", "state": {"status": "completed", "input": {"command": "ls"}, "content": [{"type": "text", "text": "ok"}]}}).to_string()],
        )
        .unwrap();
    let psnap1: Value =
        serde_json::to_value(read_activity("opencode", "ses_p2", &oc_part_db).unwrap()).unwrap();
    let pevents1 = psnap1["events"].as_array().unwrap();
    assert!(pevents1
        .iter()
        .any(|e| e["type"] == "thinking" && e["text"] == "checking plan"));
    assert!(pevents1
        .iter()
        .any(|e| e["type"] == "assistant_message" && e["text"] == "Starting release"));
    assert!(pevents1
        .iter()
        .any(|e| e["type"] == "tool_call" && e["call_id"] == "call_1"));
    assert!(pevents1
        .iter()
        .any(|e| e["type"] == "tool_result" && e["call_id"] == "call_1"));
    // Mutating a session_part row must change ActivitySnapshot.revision.
    pwriter
        .execute(
            "UPDATE session_part SET data=?1 WHERE message_id='pm2' AND ordinal=1",
            [json!({"type": "text", "text": "Starting release updated"}).to_string()],
        )
        .unwrap();
    let psnap2: Value =
        serde_json::to_value(read_activity("opencode", "ses_p2", &oc_part_db).unwrap()).unwrap();
    assert_ne!(psnap1["revision"], psnap2["revision"]);
    drop(pwriter);

    let cur_dir = dir.join("cursor_chat");
    std::fs::create_dir_all(&cur_dir).unwrap();
    let cur_db = cur_dir.join("store.db");
    let cconn = Connection::open(&cur_db).unwrap();
    cconn
        .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE blobs(data BLOB);")
        .unwrap();
    for blob in [
        json!({"role": "user", "content": "<user_query>Inspect repo [session-control run=run_abc123 message=initial]</user_query>"}),
        json!({"role": "tool", "content": [{"type": "tool-result", "toolCallId": "c1", "result": {"isError": false, "output": "ok"}}]}),
        json!({"role": "assistant", "content": [
            {"type": "reasoning", "text": "thinking"},
            {"type": "tool-call", "toolCallId": "c1", "toolName": "read", "args": "{\"p\":1}"},
            {"type": "text", "text": "Inspection complete"}
        ]}),
    ] {
        cconn
            .execute(
                "INSERT INTO blobs VALUES (?1)",
                [blob.to_string().as_bytes()],
            )
            .unwrap();
    }
    let csnap: Value =
        serde_json::to_value(read_activity("cursor", "cur-1", &cur_db).unwrap()).unwrap();
    assert_eq!(csnap["turns"][0]["outcome"]["status"], "completed");
    assert_eq!(
        csnap["turns"][0]["outcome"]["evidence"]["origin"],
        "inferred"
    );
    let kinds: Vec<&str> = csnap["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "user_message",
            "thinking",
            "tool_call",
            "tool_result",
            "assistant_message"
        ]
    );
    assert_eq!(csnap["events"][3]["result"]["status"], "ok");
    drop(cconn);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn antigravity_activity_preserves_uploaded_media_paths() {
    let dir = std::env::temp_dir().join(format!("seshkit-ag-media-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let transcript = dir.join("transcript.jsonl");
    let lines = [
        json!({
            "step_index": 1,
            "source": "USER",
            "type": "USER_INPUT",
            "status": "DONE",
            "created_at": "2026-12-13T05:36:41Z",
            "content": "<USER_REQUEST>\n没有看到图 给我修复\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe user has uploaded 1 image(s):\n- /tmp/brain/abc/.user_uploaded/uploaded_media_1.jpg\nYou can embed this image in an artifact.\n</ADDITIONAL_METADATA>"
        }),
        json!({
            "step_index": 2,
            "source": "USER",
            "type": "USER_INPUT",
            "status": "DONE",
            "created_at": "2026-12-13T05:37:00Z",
            "content": "<USER_REQUEST>\n\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe user has uploaded 1 image(s):\n- /tmp/brain/abc/.user_uploaded/uploaded_media_2.png\n</ADDITIONAL_METADATA>"
        }),
    ];
    let body = lines
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(&transcript, body).unwrap();

    let snap: Value =
        serde_json::to_value(read_activity("antigravity", "ag-media-1", &transcript).unwrap())
            .unwrap();
    let events = snap["events"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["type"], "user_message");
    assert_eq!(
        events[0]["text"],
        "没有看到图 给我修复\n/tmp/brain/abc/.user_uploaded/uploaded_media_1.jpg"
    );
    assert_eq!(events[1]["type"], "user_message");
    assert_eq!(
        events[1]["text"],
        "/tmp/brain/abc/.user_uploaded/uploaded_media_2.png"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn antigravity_parking_step_with_pending_async_stays_in_progress() {
    let dir = std::env::temp_dir().join(format!("seshkit-ag-async-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let transcript = dir.join("transcript.jsonl");
    let lines = [
        json!({
            "step_index": 1,
            "source": "USER",
            "type": "USER_INPUT",
            "status": "DONE",
            "created_at": "2026-12-20T10:00:00Z",
            "content": "<USER_REQUEST>\nRun the build\n</USER_REQUEST>"
        }),
        json!({
            "step_index": 2,
            "source": "ASSISTANT",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-20T10:00:01Z",
            "content": "Starting build.",
            "tool_calls": [{"id": "c1", "name": "run_command", "args": {"CommandLine": "cargo build", "WaitMsBeforeAsync": 500}}]
        }),
        json!({
            "step_index": 3,
            "source": "TOOL",
            "type": "RUN_COMMAND",
            "status": "RUNNING",
            "created_at": "2026-12-20T10:00:02Z",
            "content": "Tool is running as a background task with task id: conv-1/task-7\n"
        }),
        json!({
            "step_index": 4,
            "source": "ASSISTANT",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-20T10:00:03Z",
            "content": "Build is running in the background; I will report back when it finishes."
        }),
    ];
    let body = lines
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(&transcript, body).unwrap();

    let snap: Value =
        serde_json::to_value(read_activity("antigravity", "ag-async-1", &transcript).unwrap())
            .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(snap["turns"][0]["outcome"]["status"], "in_progress");
    let last_asst = snap["events"]
        .as_array()
        .unwrap()
        .iter()
        .rfind(|e| e["type"] == "assistant_message")
        .unwrap();
    assert!(last_asst.get("stop_reason").is_none());
}
