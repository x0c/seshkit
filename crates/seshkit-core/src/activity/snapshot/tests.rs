use super::{classify_error_kind, classify_user_origin, detect_media_in_text, read_activity};
use serde_json::{json, Value};

fn write_temp_jsonl(tag: &str, lines: &[Value]) -> std::path::PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "seshkit-snap-{tag}-{}-{nonce}.jsonl",
        std::process::id()
    ));
    let body = lines
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(&path, body).unwrap();
    path
}

#[test]
fn origin_error_and_media_classifiers_cover_generic_envelopes() {
    assert_eq!(
        classify_user_origin("Fix the failing test", Some("human")),
        "human"
    );
    assert_eq!(
        classify_user_origin("Fix the failing test", Some("USER_EXPLICIT")),
        "human"
    );
    assert_eq!(
        classify_user_origin("[from agent worker] patch ready", Some("USER_EXPLICIT")),
        "peer_message"
    );
    assert_eq!(
        classify_user_origin("[from agent worker] patch ready", Some("human")),
        "peer_message"
    );
    assert_eq!(
        classify_user_origin("<task-notification>done</task-notification>", None),
        "delegation_callback"
    );
    assert_eq!(
        classify_user_origin("[subagent callback] finished", None),
        "delegation_callback"
    );
    assert_eq!(
        classify_user_origin("This session has been handed off to a new worker", None),
        "handoff_notice"
    );
    assert_eq!(
        classify_user_origin("The user changed setting effort=high", None),
        "setting_change"
    );
    assert_eq!(
        classify_user_origin("<environment_context>cwd=/tmp</environment_context>", None),
        "injected"
    );
    assert_eq!(
        classify_user_origin("<system-reminder>keep concise</system-reminder>", None),
        "system"
    );
    assert_eq!(
        classify_user_origin("hello", Some("SUBAGENT")),
        "delegation_callback"
    );

    assert_eq!(
        classify_error_kind(Some("handoff_terminated"), "session handed off"),
        "handoff_terminated"
    );
    assert_eq!(
        classify_error_kind(None, "premature stop without final answer"),
        "premature_stop"
    );

    let (count, types) = detect_media_in_text(
        "Check /tmp/a.png and ~/shots/b.JPG plus /tmp/a.png again and ./c.webp",
    );
    assert_eq!(count, 3);
    assert_eq!(types, vec!["image/png", "image/jpeg", "image/webp"]);
}

#[test]
fn codex_activity_propagates_model_effort_compaction_media_and_permission_denial() {
    let path = write_temp_jsonl(
        "codex-eval",
        &[
            json!({"type":"turn_context","timestamp":"2026-12-20T10:00:00Z","payload":{"model":"gpt-5.4","effort":"high"}}),
            json!({"type":"event_msg","timestamp":"2026-12-20T10:00:01Z","payload":{"type":"task_started","turn_id":"t1"}}),
            json!({"type":"response_item","timestamp":"2026-12-20T10:00:02Z","payload":{"type":"message","role":"user","turn_id":"t1","content":[{"type":"input_text","text":"Check /tmp/screen.png"},{"type":"input_image","image_url":"data:image/png;base64,abc"}]}}),
            json!({"type":"compacted","timestamp":"2026-12-20T10:00:03Z","payload":{"message":"compacted history","replacement_history":[1,2,3]}}),
            json!({"type":"response_item","timestamp":"2026-12-20T10:00:04Z","payload":{"type":"function_call","turn_id":"t1","call_id":"c1","name":"shell","arguments":"{\"cmd\":\"rm -rf /tmp/x\"}"}}),
            json!({"type":"response_item","timestamp":"2026-12-20T10:00:05Z","payload":{"type":"function_call_output","turn_id":"t1","call_id":"c1","output":"rejected by user approval denied"}}),
            json!({"type":"event_msg","timestamp":"2026-12-20T10:00:06Z","payload":{"type":"task_complete","turn_id":"t1"}}),
        ],
    );
    let snap = read_activity("codex", "cx-eval", &path).unwrap();
    let _ = std::fs::remove_file(&path);
    assert!(snap.invariants_hold());
    let val = serde_json::to_value(&snap).unwrap();
    assert_eq!(val["turns"][0]["model"], "gpt-5.4");
    assert_eq!(val["turns"][0]["reasoning_effort"], "high");

    let user_ev = val["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["type"] == "user_message")
        .unwrap();
    assert_eq!(user_ev["origin"], "human");
    assert_eq!(user_ev["media_count"], 1);
    assert_eq!(user_ev["media_types"], json!(["image/png"]));

    let compact_ev = val["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["type"] == "compaction")
        .unwrap();
    assert_eq!(compact_ev["text"], "compacted history");
    assert_eq!(compact_ev["raw_input"]["replacement_history_len"], 3);

    let res_ev = val["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["type"] == "tool_result")
        .unwrap();
    assert_eq!(res_ev["interaction"]["purpose"], "permission");
    assert_eq!(res_ev["interaction"]["resolution"], "denied");
}

#[test]
fn codex_activity_propagates_native_phase_and_handles_phaseless_provider() {
    let phased = write_temp_jsonl(
        "codex-phased",
        &[
            json!({"type":"event_msg","timestamp":"2026-12-20T10:00:00Z","payload":{"type":"task_started","turn_id":"t1"}}),
            json!({"type":"response_item","timestamp":"2026-12-20T10:00:01Z","payload":{"type":"message","role":"user","turn_id":"t1","content":[{"type":"input_text","text":"Check logs"}]}}),
            json!({"type":"response_item","timestamp":"2026-12-20T10:00:02Z","payload":{"type":"message","id":"m1","role":"assistant","turn_id":"t1","phase":"commentary","content":[{"type":"output_text","text":"Reading logs."}]}}),
            json!({"type":"response_item","timestamp":"2026-12-20T10:00:03Z","payload":{"type":"function_call","turn_id":"t1","call_id":"c1","name":"shell","arguments":"{\"cmd\":\"ls\"}"}}),
            json!({"type":"response_item","timestamp":"2026-12-20T10:00:04Z","payload":{"type":"function_call_output","turn_id":"t1","call_id":"c1","output":"ok"}}),
            json!({"type":"response_item","timestamp":"2026-12-20T10:00:05Z","payload":{"type":"message","id":"m2","role":"assistant","turn_id":"t1","phase":"final_answer","content":[{"type":"output_text","text":"All clear."}]}}),
            json!({"type":"event_msg","timestamp":"2026-12-20T10:00:06Z","payload":{"type":"task_complete","turn_id":"t1"}}),
        ],
    );
    let snap: Value =
        serde_json::to_value(read_activity("codex", "cx-phased", &phased).unwrap()).unwrap();
    let _ = std::fs::remove_file(&phased);
    let assistant_phases: Vec<(Option<&str>, Option<&str>)> = snap["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "assistant_message")
        .map(|e| (e["text"].as_str(), e["phase"].as_str()))
        .collect();
    assert_eq!(
        assistant_phases,
        vec![
            (Some("Reading logs."), Some("commentary")),
            (Some("All clear."), Some("final_answer")),
        ]
    );
    assert_eq!(snap["turns"][0]["outcome"]["status"], "completed");

    let phaseless = write_temp_jsonl(
        "codex-phaseless",
        &[
            json!({"type":"event_msg","timestamp":"2026-12-20T10:01:00Z","payload":{"type":"task_started","turn_id":"t2"}}),
            json!({"type":"response_item","timestamp":"2026-12-20T10:01:01Z","payload":{"type":"message","role":"user","turn_id":"t2","content":[{"type":"input_text","text":"Hi"}]}}),
            json!({"type":"response_item","timestamp":"2026-12-20T10:01:02Z","payload":{"type":"message","id":"m3","role":"assistant","turn_id":"t2","content":[{"type":"output_text","text":"Checking."}]}}),
            json!({"type":"response_item","timestamp":"2026-12-20T10:01:03Z","payload":{"type":"message","id":"m4","role":"assistant","turn_id":"t2","content":[{"type":"output_text","text":"Done."}]}}),
            json!({"type":"event_msg","timestamp":"2026-12-20T10:01:04Z","payload":{"type":"task_complete","turn_id":"t2"}}),
        ],
    );
    let snap2: Value =
        serde_json::to_value(read_activity("codex", "cx-phaseless", &phaseless).unwrap()).unwrap();
    let _ = std::fs::remove_file(&phaseless);
    let phases2: Vec<Option<&str>> = snap2["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "assistant_message")
        .map(|e| e["phase"].as_str())
        .collect();
    assert_eq!(phases2, vec![None, None]);
    assert_eq!(snap2["turns"][0]["outcome"]["status"], "completed");

    let fallback = write_temp_jsonl(
        "codex-fallback",
        &[
            json!({"type":"event_msg","timestamp":"2026-12-20T10:02:00Z","payload":{"type":"task_started","turn_id":"t3"}}),
            json!({"type":"response_item","timestamp":"2026-12-20T10:02:01Z","payload":{"type":"message","role":"user","turn_id":"t3","content":[{"type":"input_text","text":"Summary"}]}}),
            json!({"type":"event_msg","timestamp":"2026-12-20T10:02:05Z","payload":{"type":"task_complete","turn_id":"t3","last_agent_message":"Finished."}}),
        ],
    );
    let snap3: Value =
        serde_json::to_value(read_activity("codex", "cx-fallback", &fallback).unwrap()).unwrap();
    let _ = std::fs::remove_file(&fallback);
    let fallback_ev = snap3["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["type"] == "assistant_message")
        .unwrap();
    assert_eq!(fallback_ev["text"], "Finished.");
    assert_eq!(fallback_ev["phase"], "final_answer");
    assert_eq!(fallback_ev["output_chars"], 9);
    assert_eq!(snap3["turns"][0]["output_chars"], 9);
}

#[test]
fn read_activity_rejects_empty_id_and_unsupported_runtime() {
    let dummy = std::env::temp_dir().join("seshkit-nonexistent.jsonl");
    let err_empty = read_activity("codex", "   ", &dummy).unwrap_err();
    assert_eq!(err_empty.code, "usage_error");

    let err_rt = read_activity("unknown_runtime", "sess-123", &dummy).unwrap_err();
    assert_eq!(err_rt.code, "unsupported");
}

#[test]
fn read_activity_returns_error_for_missing_history_never_empty_success() {
    let missing = std::env::temp_dir().join("seshkit-definitely-missing-history-file.jsonl");
    let _ = std::fs::remove_file(&missing);
    assert!(read_activity("codex", "sess-missing", &missing).is_err());
}

#[test]
fn read_committed_jsonl_ignores_unterminated_trailing_fragment_and_is_deterministic() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "seshkit-snap-partial-{}-{nonce}.jsonl",
        std::process::id()
    ));
    std::fs::write(&path, "{\"a\":1}\n{\"partial\":true").unwrap();

    let (bytes1, hash1) = super::read_committed_jsonl(&path, "sess-partial").unwrap();
    let (bytes2, hash2) = super::read_committed_jsonl(&path, "sess-partial").unwrap();
    let _ = std::fs::remove_file(&path);

    assert_eq!(bytes1, b"{\"a\":1}\n");
    assert_eq!(bytes1, bytes2);
    assert_eq!(hash1, hash2);
}

#[test]
fn codex_activity_preserves_error_bearing_task_complete_as_error_outcome() {
    let path = write_temp_jsonl(
        "codex-err-complete",
        &[
            json!({
                "timestamp": "2026-04-01T10:00:00Z",
                "type": "event_msg",
                "payload": {"type": "user_message", "message": "Run tests"}
            }),
            json!({
                "timestamp": "2026-04-01T10:00:05Z",
                "type": "event_msg",
                "payload": {
                    "type": "task_complete",
                    "error": "rate limit exceeded: 429"
                }
            }),
        ],
    );

    let snap = read_activity("codex", "sess-err-complete", &path).unwrap();
    let _ = std::fs::remove_file(&path);

    let turn = snap.turns.last().expect("turn exists");
    assert_ne!(turn.outcome.status, "completed");
    assert!(turn.outcome.error.is_some());
}
