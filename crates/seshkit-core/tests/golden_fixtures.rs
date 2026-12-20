//! Sanitized golden-fixture regression tests for parser contracts.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use seshkit_core::models::STATUS_DONE;
use seshkit_core::parsers::claude::ClaudeParser;
use seshkit_core::parsers::codex::CodexParser;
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

    let _ = std::fs::remove_dir_all(&home);
}
