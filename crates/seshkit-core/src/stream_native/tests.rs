use serde_json::json;

use super::*;

#[test]
fn codex_streams_deltas_replaces_on_completed_and_finishes_turn() {
    let mut norm = NativeEventNormalizer::new("codex", "thread-1").unwrap();

    let u1 = norm
        .normalize(&json!({
            "method": "item/agentMessage/delta",
            "params": { "threadId": "thread-1", "turnId": "turn-1", "itemId": "msg-1", "delta": "Hello " }
        }))
        .unwrap();
    assert_eq!(u1.len(), 1);
    assert_eq!(u1[0].key, "msg-1");
    assert_eq!(u1[0].complete, Some(false));
    assert_eq!(
        u1[0].event.as_ref().unwrap().text.as_deref(),
        Some("Hello ")
    );

    let u2 = norm
        .normalize(&json!({
            "method": "item/agentMessage/delta",
            "params": { "threadId": "thread-1", "turnId": "turn-1", "itemId": "msg-1", "delta": "world!" }
        }))
        .unwrap();
    assert_eq!(
        u2[0].event.as_ref().unwrap().text.as_deref(),
        Some("Hello world!")
    );

    let u3 = norm
        .normalize(&json!({
            "method": "item/completed",
            "params": {
                "threadId": "thread-1",
                "turnId": "turn-1",
                "item": { "id": "msg-1", "type": "agentMessage", "text": "Hello world!" }
            }
        }))
        .unwrap();
    assert_eq!(u3.len(), 1);
    assert_eq!(u3[0].complete, Some(true));
    assert_eq!(
        u3[0].event.as_ref().unwrap().text.as_deref(),
        Some("Hello world!")
    );

    let u4 = norm
        .normalize(&json!({
            "method": "turn/completed",
            "params": { "threadId": "thread-1", "turn": { "id": "turn-1", "status": "completed" } }
        }))
        .unwrap();
    assert_eq!(u4.len(), 1);
    assert_eq!(
        u4[0].event.as_ref().unwrap().kind,
        NativeEventKind::Lifecycle
    );
    assert_eq!(norm.outcome.status, NativeOutcomeStatus::Done);
}

#[test]
fn codex_ignores_foreign_thread_and_handles_error() {
    let mut norm = NativeEventNormalizer::new("codex", "thread-1").unwrap();
    let foreign = norm
        .normalize(&json!({
            "method": "item/agentMessage/delta",
            "params": { "threadId": "thread-other", "itemId": "msg-1", "delta": "leak" }
        }))
        .unwrap();
    assert!(foreign.is_empty());

    let err = norm
        .normalize(&json!({
            "method": "error",
            "params": { "threadId": "thread-1", "turnId": "t-1", "error": { "message": "boom" } }
        }))
        .unwrap();
    assert_eq!(err.len(), 1);
    assert_eq!(norm.outcome.status, NativeOutcomeStatus::Aborted);
    assert_eq!(norm.outcome.error.as_ref().unwrap().message, "boom");
}

#[test]
fn opencode_v2_session_text_delta_and_ended() {
    let mut norm = NativeEventNormalizer::new("opencode", "ses_123").unwrap();

    let u1 = norm
        .normalize(&json!({
            "id": "evt_1",
            "type": "session.text.delta",
            "data": { "sessionID": "ses_123", "assistantMessageID": "msg_1", "ordinal": 0, "delta": "Hi " }
        }))
        .unwrap();
    assert_eq!(u1.len(), 1);
    assert_eq!(u1[0].event.as_ref().unwrap().text.as_deref(), Some("Hi "));
    assert_eq!(u1[0].complete, Some(false));

    // Duplicate event id is ignored.
    let dup = norm
        .normalize(&json!({
            "id": "evt_1",
            "type": "session.text.delta",
            "data": { "sessionID": "ses_123", "assistantMessageID": "msg_1", "ordinal": 0, "delta": "Hi " }
        }))
        .unwrap();
    assert!(dup.is_empty());

    let u2 = norm
        .normalize(&json!({
            "id": "evt_2",
            "type": "session.text.ended",
            "data": { "sessionID": "ses_123", "assistantMessageID": "msg_1", "ordinal": 0, "text": "Hi there!" }
        }))
        .unwrap();
    assert_eq!(u2.len(), 1);
    assert_eq!(
        u2[0].event.as_ref().unwrap().text.as_deref(),
        Some("Hi there!")
    );
    assert_eq!(u2[0].complete, Some(true));

    let u3 = norm
        .normalize(&json!({
            "id": "evt_3",
            "type": "session.execution.succeeded",
            "data": { "sessionID": "ses_123" }
        }))
        .unwrap();
    assert_eq!(u3.len(), 1);
    assert_eq!(norm.outcome.status, NativeOutcomeStatus::Done);
}

#[test]
fn opencode_message_part_updated_and_delta_with_directory_envelope() {
    let mut norm = NativeEventNormalizer::new("opencode", "ses_abc").unwrap();

    let _ = norm
        .normalize(&json!({
            "directory": "/tmp/proj",
            "payload": {
                "type": "message.updated",
                "properties": { "info": { "id": "m1", "sessionID": "ses_abc", "role": "assistant" } }
            }
        }))
        .unwrap();

    let u1 = norm
        .normalize(&json!({
            "directory": "/tmp/proj",
            "payload": {
                "type": "message.part.updated",
                "properties": { "part": { "id": "p1", "sessionID": "ses_abc", "messageID": "m1", "type": "text", "text": "Hello" } }
            }
        }))
        .unwrap();
    assert_eq!(u1[0].event.as_ref().unwrap().text.as_deref(), Some("Hello"));

    let u2 = norm
        .normalize(&json!({
            "type": "message.part.delta",
            "properties": { "sessionID": "ses_abc", "messageID": "m1", "partID": "p1", "field": "text", "delta": " world" }
        }))
        .unwrap();
    assert_eq!(
        u2[0].event.as_ref().unwrap().text.as_deref(),
        Some("Hello world")
    );

    let u3 = norm
        .normalize(&json!({
            "type": "session.status",
            "properties": { "sessionID": "ses_abc", "status": { "type": "idle" } }
        }))
        .unwrap();
    assert_eq!(u3.len(), 1);
    assert_eq!(norm.outcome.status, NativeOutcomeStatus::Done);
}

#[test]
fn acp_v1_normalizes_uniformly_across_antigravity_and_other_runtimes() {
    let mut norm = NativeEventNormalizer::new("antigravity", "conv-1").unwrap();

    // Foreign sessionId is filtered out.
    let foreign = norm
        .normalize(&json!({
            "method": "session/update",
            "params": {
                "sessionId": "conv-other",
                "turnId": "t1",
                "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "nope" } }
            }
        }))
        .unwrap();
    assert!(foreign.is_empty());

    let u1 = norm
        .normalize(&json!({
            "method": "session/update",
            "params": {
                "sessionId": "conv-1",
                "turnId": "t1",
                "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "Hello " } }
            }
        }))
        .unwrap();
    assert_eq!(u1.len(), 1);
    assert_eq!(u1[0].key, "acp:t1:text");
    assert_eq!(
        u1[0].event.as_ref().unwrap().text.as_deref(),
        Some("Hello ")
    );

    let u2 = norm
        .normalize(&json!({
            "method": "session/update",
            "params": {
                "sessionId": "conv-1",
                "turnId": "t1",
                "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "ACP!" } }
            }
        }))
        .unwrap();
    assert_eq!(
        u2[0].event.as_ref().unwrap().text.as_deref(),
        Some("Hello ACP!")
    );

    let done = norm
        .normalize(&json!({
            "method": "acp/turn_completed",
            "params": { "sessionId": "conv-1", "turnId": "t1", "stopReason": "end_turn" }
        }))
        .unwrap();
    assert_eq!(done.len(), 2);
    assert_eq!(done[0].complete, Some(true));
    assert_eq!(
        done[1].event.as_ref().unwrap().kind,
        NativeEventKind::Lifecycle
    );
    assert_eq!(norm.outcome.status, NativeOutcomeStatus::Done);
}

#[test]
fn rejects_unsupported_runtime() {
    assert!(NativeEventNormalizer::new("unknown_rt", "s1").is_err());
}
