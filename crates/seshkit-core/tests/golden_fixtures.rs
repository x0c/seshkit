//! Sanitized golden-fixture regression tests covering all 7 runtime parsers.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use seshkit_core::models::{STATUS_ABORTED, STATUS_DONE};
use seshkit_core::parsers::antigravity::AntigravityParser;
use seshkit_core::parsers::claude::ClaudeParser;
use seshkit_core::parsers::codex::CodexParser;
use seshkit_core::parsers::cursor::CursorParser;
use seshkit_core::parsers::kimi::KimiParser;
use seshkit_core::parsers::opencode::OpenCodeParser;
use seshkit_core::parsers::pi::PiParser;
use seshkit_core::parsers::{RuntimeParser, ScanOptions};

fn fixture_home(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("seshkit-golden-{tag}-{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn opts(home: &Path) -> ScanOptions {
    ScanOptions {
        limit: 20,
        include_missing_cwd: true,
        home: home.to_path_buf(),
    }
}

#[test]
fn golden_codex_completed_turn_fixture_parses_done() {
    let home = fixture_home("codex");
    let rollout_dir = home.join(".codex/sessions/2026/12/18");
    std::fs::create_dir_all(&rollout_dir).unwrap();
    let target = rollout_dir.join("rollout-2026-12-18T10-00-00-golden-codex-001.jsonl");
    std::fs::write(&target, include_str!("fixtures/codex_completed_turn.jsonl")).unwrap();

    let sessions = CodexParser.scan_sessions(&opts(&home)).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, "golden-codex-001");
    assert_eq!(sessions[0].status_tag, STATUS_DONE);
    assert_eq!(sessions[0].cwd, "/tmp/golden-project");

    let conv = CodexParser.load_conversation(&sessions[0], false).unwrap();
    assert_eq!(conv.len(), 2);
    assert_eq!(conv[0].role, "user");
    assert_eq!(conv[1].role, "assistant");

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn golden_claude_completed_turn_fixture_parses_done_with_model() {
    let home = fixture_home("claude");
    let proj_dir = home.join(".claude/projects/-tmp-golden-project");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let target = proj_dir.join("golden-claude-001.jsonl");
    std::fs::write(
        &target,
        include_str!("fixtures/claude_completed_turn.jsonl"),
    )
    .unwrap();

    let sessions = ClaudeParser.scan_sessions(&opts(&home)).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, "golden-claude-001");
    assert_eq!(sessions[0].status_tag, STATUS_DONE);
    assert_eq!(sessions[0].last_agent_msg, "All checks passed.");

    let conv = ClaudeParser.load_conversation(&sessions[0], false).unwrap();
    assert_eq!(conv.len(), 2);
    assert_eq!(conv[1].text, "All checks passed.");

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn golden_pi_completed_and_aborted_fixtures_match_snapshot() {
    let home = fixture_home("pi");
    let sess_dir = home.join(".pi/agent/sessions/golden-proj");
    std::fs::create_dir_all(&sess_dir).unwrap();
    std::fs::write(
        sess_dir.join("golden-pi-001.jsonl"),
        include_str!("fixtures/pi_completed_turn.jsonl"),
    )
    .unwrap();
    std::fs::write(
        sess_dir.join("golden-pi-err.jsonl"),
        include_str!("fixtures/pi_aborted_turn.jsonl"),
    )
    .unwrap();

    let sessions = PiParser.scan_sessions(&opts(&home)).unwrap();
    assert_eq!(sessions.len(), 2);

    let ok = sessions.iter().find(|s| s.id == "golden-pi-001").unwrap();
    assert_eq!(ok.status_tag, STATUS_DONE);
    assert_eq!(ok.last_agent_msg, "Pi golden summary ready.");
    assert_eq!(ok.cwd, "/tmp/golden-project");
    let conv = PiParser.load_conversation(ok, false).unwrap();
    assert_eq!(conv.len(), 2);

    let err = sessions.iter().find(|s| s.id == "golden-pi-err").unwrap();
    assert_eq!(err.status_tag, STATUS_ABORTED);

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn golden_kimi_completed_and_aborted_fixtures_match_snapshot() {
    let home = fixture_home("kimi");
    let ok_dir = home.join(".kimi/sessions/ws-golden/kimi-ok-001/agents/main");
    std::fs::create_dir_all(&ok_dir).unwrap();
    std::fs::write(
        home.join(".kimi/sessions/ws-golden/kimi-ok-001/state.json"),
        r#"{"cwd":"/tmp/golden-project"}"#,
    )
    .unwrap();
    std::fs::write(
        ok_dir.join("wire.jsonl"),
        include_str!("fixtures/kimi_completed_turn.jsonl"),
    )
    .unwrap();

    let err_dir = home.join(".kimi/sessions/ws-golden/kimi-err-001/agents/main");
    std::fs::create_dir_all(&err_dir).unwrap();
    std::fs::write(
        home.join(".kimi/sessions/ws-golden/kimi-err-001/state.json"),
        r#"{"cwd":"/tmp/golden-project"}"#,
    )
    .unwrap();
    std::fs::write(
        err_dir.join("wire.jsonl"),
        include_str!("fixtures/kimi_aborted_turn.jsonl"),
    )
    .unwrap();

    let sessions = KimiParser.scan_sessions(&opts(&home)).unwrap();
    assert_eq!(sessions.len(), 2);

    let ok = sessions.iter().find(|s| s.id == "kimi-ok-001").unwrap();
    assert_eq!(ok.status_tag, STATUS_DONE);
    assert_eq!(ok.last_agent_msg, "Kimi golden check passed.");
    assert_eq!(ok.cwd, "/tmp/golden-project");

    let err = sessions.iter().find(|s| s.id == "kimi-err-001").unwrap();
    assert_eq!(err.status_tag, STATUS_ABORTED);
    assert_eq!(err.last_agent_msg, "upstream timeout");

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn golden_antigravity_completed_and_aborted_fixtures_match_snapshot() {
    let home = fixture_home("antigravity");
    let ok_cid = "11111111-1111-4111-8111-111111111111";
    let ok_logs = home
        .join(".gemini/antigravity-cli/brain")
        .join(ok_cid)
        .join(".system_generated/logs");
    std::fs::create_dir_all(&ok_logs).unwrap();
    std::fs::write(
        ok_logs.join("transcript_full.jsonl"),
        include_str!("fixtures/antigravity_completed_turn.jsonl"),
    )
    .unwrap();

    let err_cid = "22222222-2222-4222-8222-222222222222";
    let err_logs = home
        .join(".gemini/antigravity-cli/brain")
        .join(err_cid)
        .join(".system_generated/logs");
    std::fs::create_dir_all(&err_logs).unwrap();
    std::fs::write(
        err_logs.join("transcript_full.jsonl"),
        include_str!("fixtures/antigravity_aborted_turn.jsonl"),
    )
    .unwrap();

    let sessions = AntigravityParser.scan_sessions(&opts(&home)).unwrap();
    assert_eq!(sessions.len(), 2);

    let ok = sessions.iter().find(|s| s.id == ok_cid).unwrap();
    assert_eq!(ok.status_tag, STATUS_DONE);
    assert_eq!(ok.last_agent_msg, "Antigravity golden fixture verified.");
    let conv = AntigravityParser.load_conversation(ok, false).unwrap();
    assert_eq!(conv.len(), 2);
    assert_eq!(conv[0].text, "Verify antigravity golden fixture");

    let err = sessions.iter().find(|s| s.id == err_cid).unwrap();
    assert_eq!(err.status_tag, STATUS_ABORTED);

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn golden_cursor_sqlite_fixture_parses_title_and_messages() {
    let home = fixture_home("cursor");
    let chat = home.join(".cursor/chats/ws-golden/chat_golden0001");
    std::fs::create_dir_all(&chat).unwrap();
    std::fs::write(
        chat.join("meta.json"),
        r#"{"cwd":"/tmp/golden-project","hasConversation":true,"updatedAtMs":1766052000000}"#,
    )
    .unwrap();
    let conn = Connection::open(chat.join("store.db")).unwrap();
    conn.execute_batch(
        r#"CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
         CREATE TABLE blobs (data BLOB);
         INSERT INTO meta VALUES ('0', '{"name":"Golden Cursor Chat"}');
         INSERT INTO blobs VALUES (CAST('{"role":"user","content":"Check cursor fixture"}' AS BLOB));
         INSERT INTO blobs VALUES (CAST('{"role":"assistant","content":"Cursor golden response."}' AS BLOB));"#,
    )
    .unwrap();
    drop(conn);

    let sessions = CursorParser.scan_sessions(&opts(&home)).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, "chat_golden0001");
    assert_eq!(sessions[0].cwd, "/tmp/golden-project");
    assert_eq!(
        sessions[0].native_title.as_deref(),
        Some("Golden Cursor Chat")
    );
    let conv = CursorParser.load_conversation(&sessions[0], false).unwrap();
    assert_eq!(conv.len(), 2);
    assert_eq!(conv[1].text, "Cursor golden response.");

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn golden_opencode_sqlite_fixture_parses_done_session() {
    let home = fixture_home("opencode");
    let db_dir = home.join(".local/share/opencode");
    std::fs::create_dir_all(&db_dir).unwrap();
    let conn = Connection::open(db_dir.join("opencode.db")).unwrap();
    conn.execute_batch(
        r#"CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, title TEXT, directory TEXT, time_updated INTEGER, time_archived INTEGER);
         CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
         CREATE TABLE part (id TEXT, message_id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
         INSERT INTO session VALUES ('ses_golden_oc_001', NULL, 'Golden OpenCode', '/tmp/golden-project', 1766052005000, NULL);
         INSERT INTO message VALUES ('m1', 'ses_golden_oc_001', 1766052000000, 1766052000000, '{"role":"user"}');
         INSERT INTO part VALUES ('p1', 'm1', 'ses_golden_oc_001', 1766052000000, 1766052000000, '{"type":"text","text":"Check opencode fixture"}');
         INSERT INTO message VALUES ('m2', 'ses_golden_oc_001', 1766052002000, 1766052005000, '{"role":"assistant","finish":"stop","time":{"completed":1766052005000}}');
         INSERT INTO part VALUES ('p2', 'm2', 'ses_golden_oc_001', 1766052005000, 1766052005000, '{"type":"text","text":"OpenCode golden ok."}');"#,
    )
    .unwrap();
    drop(conn);

    let sessions = OpenCodeParser.scan_sessions(&opts(&home)).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, "ses_golden_oc_001");
    assert_eq!(sessions[0].status_tag, STATUS_DONE);
    assert_eq!(sessions[0].last_agent_msg, "OpenCode golden ok.");
    assert_eq!(sessions[0].cwd, "/tmp/golden-project");
    let conv = OpenCodeParser
        .load_conversation(&sessions[0], false)
        .unwrap();
    assert_eq!(conv.len(), 2);

    let _ = std::fs::remove_dir_all(&home);
}
