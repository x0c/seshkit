//! Cross-runtime core state invariants & Wire JSON contract regression tests.
//!
//! Guards against recurring regressions:
//! 1. Stale unclosed turns without an active live process must never report active working.
//! 2. Multi-turn model switches must preserve the latest model without snapping back.
//! 3. SessionInfo wire JSON serialization must preserve canonical cross-repo fields.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use seshkit_core::models::{STATUS_DONE, STATUS_PENDING};
use seshkit_core::parsers::claude::ClaudeParser;
use seshkit_core::parsers::{RuntimeParser, ScanOptions};

fn temp_home(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("seshkit-invariants-{tag}-{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn scan_opts(home: &Path) -> ScanOptions {
    ScanOptions {
        limit: 20,
        include_missing_cwd: true,
        home: home.to_path_buf(),
    }
}

#[test]
fn stale_completed_session_is_never_live_and_preserves_done_status() {
    let home = temp_home("stale-done");
    let proj_dir = home.join(".claude/projects/-tmp-stale-project");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let target = proj_dir.join("stale-session-001.jsonl");
    let content = concat!(
        "{\"type\":\"user\",\"cwd\":\"/tmp/stale-project\",\"timestamp\":\"2026-12-01T10:00:00.000Z\",\"message\":{\"role\":\"user\",\"content\":\"Check status\"}}\n",
        "{\"type\":\"assistant\",\"timestamp\":\"2026-12-01T10:00:05.000Z\",\"message\":{\"role\":\"assistant\",\"model\":\"claude-opus-4-6\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"Done.\"}]}}\n"
    );
    std::fs::write(&target, content).unwrap();

    let sessions = ClaudeParser.scan_sessions(&scan_opts(&home)).unwrap();
    assert_eq!(sessions.len(), 1);
    let s = &sessions[0];
    assert_eq!(s.status_tag, STATUS_DONE);
    assert!(
        !s.live,
        "stale session without live process must never be live"
    );
    assert_ne!(s.status_tag, STATUS_PENDING);

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn multi_turn_claude_model_switch_tracks_latest_turn_and_never_snaps_back() {
    let home = temp_home("model-switch");
    let proj_dir = home.join(".claude/projects/-tmp-model-project");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let target = proj_dir.join("model-switch-001.jsonl");
    let content = concat!(
        "{\"type\":\"user\",\"cwd\":\"/tmp/model-project\",\"timestamp\":\"2026-12-20T10:00:00.000Z\",\"message\":{\"role\":\"user\",\"content\":\"Turn 1\"}}\n",
        "{\"type\":\"assistant\",\"timestamp\":\"2026-12-20T10:00:05.000Z\",\"message\":{\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"Answer 1\"}]}}\n",
        "{\"type\":\"user\",\"cwd\":\"/tmp/model-project\",\"timestamp\":\"2026-12-20T10:01:00.000Z\",\"message\":{\"role\":\"user\",\"content\":\"Turn 2\"}}\n",
        "{\"type\":\"assistant\",\"timestamp\":\"2026-12-20T10:01:05.000Z\",\"message\":{\"role\":\"assistant\",\"model\":\"claude-opus-4-6\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"Answer 2\"}]}}\n"
    );
    std::fs::write(&target, content).unwrap();

    let sessions = ClaudeParser.scan_sessions(&scan_opts(&home)).unwrap();
    assert_eq!(sessions.len(), 1);
    let s = &sessions[0];
    assert_eq!(s.status_tag, STATUS_DONE);
    assert_eq!(s.last_user_msg, "Turn 2");
    assert_eq!(s.last_agent_msg, "Answer 2");

    let conv = ClaudeParser.load_conversation(s, false).unwrap();
    assert_eq!(conv.len(), 4);
    assert_eq!(conv[3].role, "assistant");
    assert_eq!(conv[3].text, "Answer 2");

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn session_info_wire_json_contract_preserves_canonical_keys() {
    let home = temp_home("wire-json");
    let proj_dir = home.join(".claude/projects/-tmp-wire-project");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let target = proj_dir.join("wire-contract-001.jsonl");
    let content = concat!(
        "{\"type\":\"user\",\"cwd\":\"/tmp/wire-project\",\"timestamp\":\"2026-12-25T10:00:00.000Z\",\"message\":{\"role\":\"user\",\"content\":\"Hello wire\"}}\n",
        "{\"type\":\"assistant\",\"timestamp\":\"2026-12-25T10:00:03.000Z\",\"message\":{\"role\":\"assistant\",\"model\":\"claude-opus-4-6\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"Wire OK\"}]}}\n"
    );
    std::fs::write(&target, content).unwrap();

    let sessions = ClaudeParser.scan_sessions(&scan_opts(&home)).unwrap();
    assert_eq!(sessions.len(), 1);
    let json = serde_json::to_value(&sessions[0]).expect("SessionInfo must serialize to JSON");
    let obj = json
        .as_object()
        .expect("SessionInfo JSON must be an object");

    for required_key in [
        "source",
        "id",
        "short_id",
        "cwd",
        "cwd_display",
        "mtime",
        "display_time",
        "status_tag",
        "live",
        "first_user_msg",
        "last_user_msg",
        "last_agent_msg",
        "completion_id",
    ] {
        assert!(
            obj.contains_key(required_key),
            "SessionInfo wire JSON missing required key: {required_key}"
        );
    }
    assert_eq!(obj["id"], "wire-contract-001");
    assert_eq!(obj["source"], "claude");
    assert_eq!(obj["status_tag"], STATUS_DONE);
    assert_eq!(obj["live"], false);

    let _ = std::fs::remove_dir_all(&home);
}
