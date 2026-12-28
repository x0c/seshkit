use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::Connection;
use serde_json::json;
use seshkit_core::parsers::{
    antigravity::AntigravityParser, claude::ClaudeParser, codex::CodexParser, cursor::CursorParser,
    opencode::OpenCodeParser, pi::PiParser, RuntimeParser, ScanOptions,
};

static COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempHome(PathBuf);

impl TempHome {
    fn new(tag: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "seshkit-models-test-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn opts_for(home: &Path) -> ScanOptions {
    ScanOptions {
        home: home.to_path_buf(),
        limit: 20,
        include_missing_cwd: true,
    }
}

#[test]
fn claude_extracts_distinct_models_most_recent_first_and_skips_synthetic() {
    let tmp = TempHome::new("claude");
    let proj = tmp.path().join(".claude/projects/-tmp-demo");
    fs::create_dir_all(&proj).unwrap();
    let file = proj.join("sess-claude-1.jsonl");
    let lines = [
        json!({"type":"user","sessionId":"sess-claude-1","cwd":"/tmp/demo","timestamp":"2026-12-28T01:00:00Z","message":{"role":"user","content":"first"}}),
        json!({"type":"assistant","sessionId":"sess-claude-1","cwd":"/tmp/demo","timestamp":"2026-12-28T01:00:05Z","message":{"role":"assistant","model":"claude-sonnet-4-6","stop_reason":"end_turn","content":[{"type":"text","text":"hi"}]}}),
        json!({"type":"assistant","sessionId":"sess-claude-1","cwd":"/tmp/demo","timestamp":"2026-12-28T01:00:06Z","message":{"role":"assistant","model":"<synthetic>","content":[{"type":"text","text":"err"}]}}),
        json!({"type":"assistant","sessionId":"sess-claude-1","cwd":"/tmp/demo","timestamp":"2026-12-28T01:00:10Z","message":{"role":"assistant","model":"claude-opus-4-6","stop_reason":"end_turn","content":[{"type":"text","text":"done"}]}}),
        json!({"type":"assistant","sessionId":"sess-claude-1","cwd":"/tmp/demo","isSidechain":true,"timestamp":"2026-12-28T01:00:11Z","message":{"role":"assistant","model":"claude-haiku-4-5","content":[{"type":"text","text":"side"}]}}),
    ];
    let body = lines
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&file, format!("{body}\n")).unwrap();

    let sessions = ClaudeParser.scan_sessions(&opts_for(tmp.path())).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(
        sessions[0].models,
        vec![
            "claude-opus-4-6".to_string(),
            "claude-sonnet-4-6".to_string()
        ]
    );
    let payload = sessions[0].to_cli_payload(None);
    assert_eq!(
        payload["models"],
        json!(["claude-opus-4-6", "claude-sonnet-4-6"])
    );
}

#[test]
fn codex_extracts_turn_context_and_collaboration_models() {
    let tmp = TempHome::new("codex");
    let dir = tmp.path().join(".codex/sessions/2026/12/28");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("rollout-2026-12-28T01-00-00-11111111-1111-1111-1111-111111111111.jsonl");
    let lines = [
        json!({"type":"session_meta","timestamp":"2026-12-28T01:00:00Z","payload":{"id":"11111111-1111-1111-1111-111111111111","cwd":"/tmp/demo"}}),
        json!({"type":"turn_context","timestamp":"2026-12-28T01:00:01Z","payload":{"model":"gpt-5.4","effort":"high"}}),
        json!({"type":"response_item","timestamp":"2026-12-28T01:00:02Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}}),
        json!({"type":"turn_context","timestamp":"2026-12-28T01:00:05Z","payload":{"collaboration_mode":{"settings":{"model":"gpt-6.3-astra"}}}}),
        json!({"type":"response_item","timestamp":"2026-12-28T01:00:06Z","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"world"}]}}),
    ];
    let body = lines
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&file, format!("{body}\n")).unwrap();

    let sessions = CodexParser.scan_sessions(&opts_for(tmp.path())).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(
        sessions[0].models,
        vec!["gpt-6.3-astra".to_string(), "gpt-5.4".to_string()]
    );
}

#[test]
fn pi_extracts_active_branch_model_change_and_assistant_models() {
    let tmp = TempHome::new("pi");
    let dir = tmp.path().join(".pi/agent/sessions/--tmp-demo--");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("2026-12-28T01-00-00_pi-sess-1.jsonl");
    let lines = [
        json!({"type":"session","id":"pi-sess-1","cwd":"/tmp/demo","timestamp":"2026-12-28T01:00:00Z"}),
        json!({"type":"model_change","id":"m1","provider":"subswap-opencode-go","modelId":"deepseek-v4.1-flash","timestamp":"2026-12-28T01:00:01Z"}),
        json!({"type":"message","id":"u1","parentId":"m1","timestamp":"2026-12-28T01:00:02Z","message":{"role":"user","content":"hello"}}),
        json!({"type":"message","id":"a1","parentId":"u1","timestamp":"2026-12-28T01:00:03Z","message":{"role":"assistant","provider":"subswap-codex","model":"gpt-6.3-astra","stopReason":"stop","content":[{"type":"text","text":"ok"}]}}),
    ];
    let body = lines
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&file, format!("{body}\n")).unwrap();

    let sessions = PiParser.scan_sessions(&opts_for(tmp.path())).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(
        sessions[0].models,
        vec![
            "subswap-codex/gpt-6.3-astra".to_string(),
            "subswap-opencode-go/deepseek-v4.1-flash".to_string(),
        ]
    );
}

#[test]
fn opencode_extracts_provider_and_model() {
    let tmp = TempHome::new("opencode");
    let db_dir = tmp.path().join(".local/share/opencode");
    fs::create_dir_all(&db_dir).unwrap();
    let db_path = db_dir.join("opencode.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER);
         CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);
         CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, data TEXT);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session (id, directory, title, time_created, time_updated) VALUES (?1, ?2, ?3, ?4, ?5)",
        ("ses_oc1", "/tmp/demo", "OC test", 1_766_000_000_000i64, 1_766_000_010_000i64),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message (id, session_id, time_created, data) VALUES (?1, ?2, ?3, ?4)",
        (
            "m1",
            "ses_oc1",
            1_766_000_001_000i64,
            json!({"role":"user","model":{"providerID":"opencode-go","modelID":"muse-spark-1.3-contributor"}}).to_string(),
        ),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part (id, message_id, session_id, time_created, data) VALUES (?1, ?2, ?3, ?4, ?5)",
        ("p1", "m1", "ses_oc1", 1_766_000_001_000i64, json!({"type":"text","text":"build feature"}).to_string()),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message (id, session_id, time_created, data) VALUES (?1, ?2, ?3, ?4)",
        (
            "m2",
            "ses_oc1",
            1_766_000_005_000i64,
            json!({"role":"assistant","providerID":"opencode-go","modelID":"deepseek-v4.1-flash","finish":"stop"}).to_string(),
        ),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part (id, message_id, session_id, time_created, data) VALUES (?1, ?2, ?3, ?4, ?5)",
        ("p2", "m2", "ses_oc1", 1_766_000_005_000i64, json!({"type":"text","text":"done"}).to_string()),
    )
    .unwrap();
    drop(conn);

    let sessions = OpenCodeParser.scan_sessions(&opts_for(tmp.path())).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(
        sessions[0].models,
        vec![
            "opencode-go/deepseek-v4.1-flash".to_string(),
            "opencode-go/muse-spark-1.3-contributor".to_string(),
        ]
    );
}

#[test]
fn antigravity_extracts_explicit_model_and_falls_back_to_user_settings_change() {
    let tmp = TempHome::new("antigravity");
    let explicit_dir = tmp.path().join(
        ".gemini/antigravity-cli/brain/11111111-2222-3333-4444-555555555555/.system_generated/logs",
    );
    fs::create_dir_all(&explicit_dir).unwrap();
    let explicit_file = explicit_dir.join("transcript.jsonl");
    let explicit_lines = [
        json!({"type":"USER_INPUT","timestamp":"2026-12-28T01:00:00Z","content":"<USER_REQUEST>hello</USER_REQUEST><USER_SETTINGS_CHANGE>The user changed setting `Model Selection` from None to Gemini Neon (High).</USER_SETTINGS_CHANGE>"}),
        json!({"type":"PLANNER_RESPONSE","source":"MODEL","model":"gemini-4-neon-high","timestamp":"2026-12-28T01:00:05Z","content":"hi there"}),
    ];
    fs::write(
        &explicit_file,
        format!(
            "{}\n",
            explicit_lines
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        ),
    )
    .unwrap();

    let fallback_dir = tmp.path().join(
        ".gemini/antigravity-cli/brain/aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee/.system_generated/logs",
    );
    fs::create_dir_all(&fallback_dir).unwrap();
    let fallback_file = fallback_dir.join("transcript.jsonl");
    let fallback_lines = [
        json!({"type":"USER_INPUT","timestamp":"2026-12-28T01:01:00Z","content":"<USER_REQUEST>fallback</USER_REQUEST><USER_SETTINGS_CHANGE>The user changed setting `Model Selection` from None to Gemini Hydrogen (High).</USER_SETTINGS_CHANGE>"}),
        json!({"type":"PLANNER_RESPONSE","source":"MODEL","timestamp":"2026-12-28T01:01:05Z","content":"ok"}),
    ];
    fs::write(
        &fallback_file,
        format!(
            "{}\n",
            fallback_lines
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        ),
    )
    .unwrap();

    let sessions = AntigravityParser
        .scan_sessions(&opts_for(tmp.path()))
        .unwrap();
    assert_eq!(sessions.len(), 2);
    let explicit = sessions
        .iter()
        .find(|s| s.id == "11111111-2222-3333-4444-555555555555")
        .unwrap();
    assert_eq!(explicit.models, vec!["gemini-4-neon-high".to_string()]);
    let fallback = sessions
        .iter()
        .find(|s| s.id == "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee")
        .unwrap();
    assert_eq!(fallback.models, vec!["Gemini Hydrogen (High)".to_string()]);
}

#[test]
fn cursor_extracts_last_used_model_from_store_meta_and_skips_default() {
    let tmp = TempHome::new("cursor");
    let chat1 = tmp.path().join(".cursor/chats/ws1/chat-1");
    fs::create_dir_all(&chat1).unwrap();
    fs::write(
        chat1.join("meta.json"),
        json!({"cwd":"/tmp/demo","title":"Grok task","hasConversation":true,"updatedAtMs":1_766_000_000_000i64}).to_string(),
    )
    .unwrap();
    fs::write(
        chat1.join("prompt_history.json"),
        json!(["fix bug"]).to_string(),
    )
    .unwrap();
    let conn1 = Connection::open(chat1.join("store.db")).unwrap();
    conn1
        .execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);")
        .unwrap();
    let raw_meta =
        json!({"name":"Grok task","lastUsedModel":"cursor-grok-4.5-high-fast"}).to_string();
    let hex_meta: String = raw_meta.bytes().map(|b| format!("{b:02x}")).collect();
    conn1
        .execute(
            "INSERT INTO meta (key, value) VALUES ('0', ?1)",
            [&hex_meta],
        )
        .unwrap();
    drop(conn1);

    let chat2 = tmp.path().join(".cursor/chats/ws1/chat-2");
    fs::create_dir_all(&chat2).unwrap();
    fs::write(
        chat2.join("meta.json"),
        json!({"cwd":"/tmp/demo","title":"Default task","hasConversation":true,"updatedAtMs":1_766_000_001_000i64}).to_string(),
    )
    .unwrap();
    fs::write(
        chat2.join("prompt_history.json"),
        json!(["hello"]).to_string(),
    )
    .unwrap();
    let conn2 = Connection::open(chat2.join("store.db")).unwrap();
    conn2
        .execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);")
        .unwrap();
    conn2
        .execute(
            "INSERT INTO meta (key, value) VALUES ('0', ?1)",
            [json!({"name":"Default task","lastUsedModel":"default"}).to_string()],
        )
        .unwrap();
    drop(conn2);

    let sessions = CursorParser.scan_sessions(&opts_for(tmp.path())).unwrap();
    assert_eq!(sessions.len(), 2);
    let s1 = sessions.iter().find(|s| s.id == "chat-1").unwrap();
    assert_eq!(s1.models, vec!["cursor-grok-4.5-high-fast".to_string()]);
    let s2 = sessions.iter().find(|s| s.id == "chat-2").unwrap();
    assert!(s2.models.is_empty());
}
