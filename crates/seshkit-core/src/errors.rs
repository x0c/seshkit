//! Closed error taxonomy over native failure evidence.
//!
//! Port of legacy `seshkit.errors` classifying raw native error fields into
//! `(ErrorKind, retryable)` without guessing on unknown evidence.

use crate::models::STATUS_ABORTED;

const INTERRUPT_MARKERS: &[&str] = &[
    "interrupted by user",
    "request interrupted",
    "user interrupt",
    "cancelled by user",
    "canceled by user",
    "user cancelled",
    "user canceled",
    "turn_aborted",
    "messageabortederror",
    "operation was aborted",
    "operation aborted",
    "user_abort",
];

const INTERRUPT_KINDS: &[&str] = &[
    "aborted",
    "abort",
    "interrupt",
    "interrupted",
    "user_interrupt",
    "turn_aborted",
    "messageabortederror",
];

const QUOTA_MARKERS: &[&str] = &[
    "usage_limit_exceeded",
    "usage limit",
    "quota",
    "session limit",
    "session_limit",
    "insufficient credits",
    "insufficient_quota",
    "credit balance",
    "credits exhausted",
    "weekly limit",
    "plan limit",
    "billing",
];

const RATE_MARKERS: &[&str] = &[
    "rate limit",
    "rate_limit",
    "rate-limited",
    "too many requests",
    "429",
];

const AUTH_MARKERS: &[&str] = &[
    "providerautherror",
    "provider_auth",
    "unauthorized",
    "unauthenticated",
    "invalid api key",
    "invalid_api_key",
    "api key is invalid",
    "api_key_invalid",
    "authentication",
    "forbidden",
    "access denied",
];

const CONTEXT_MARKERS: &[&str] = &[
    "context length",
    "context_length",
    "contextlimit",
    "maximum context",
    "max tokens",
    "max_tokens",
    "output length",
    "messageoutputlengtherror",
    "token limit",
    "tokens exceed",
    "too many tokens",
    "prompt too long",
];

const OVERLOAD_MARKERS: &[&str] = &[
    "overloaded",
    "overload",
    "capacity",
    "529",
    "server is busy",
];

const TOOL_MARKERS: &[&str] = &[
    "tool_error",
    "tool failed",
    "tool failure",
    "tool execution failed",
    "command failed",
    "exit code",
    "is_error",
    "permission denied",
    "eacces",
];

const POLICY_MARKERS: &[&str] = &[
    "policy_blocked",
    "blocked by policy",
    "blocked by content policy",
    "content policy",
    "policy violation",
    "violates policy",
    "guardrail",
    "safety system",
    "content_filter",
    "content filter",
];

const TIMEOUT_MARKERS: &[&str] = &[
    "timed_out",
    "timed out",
    "timeout",
    "deadline exceeded",
    "deadline_exceeded",
    "etimedout",
    "request took too long",
];

const RETRY_EXHAUSTED_MARKERS: &[&str] = &["retry attempt", "retry attempts", "after retries"];

const REFUSAL_MARKERS: &[&str] = &[
    "refus",
    "denied by user",
    "declined by user",
    "rejected by user",
    "not approved",
    "did not approve",
    "permission denied by user",
];

const CRASH_MARKERS: &[&str] = &[
    "runtime_crash",
    "crashed",
    "segfault",
    "segmentation fault",
    "out of memory",
    "oom-killed",
    "process died",
    "was killed",
];

fn has_code_token(text: &str, code: &str) -> bool {
    let padded = format!(" {text} ");
    let needle = format!(" {code} ");
    padded.contains(&needle)
}

fn has_standalone_digits(text: &str, target: &str) -> bool {
    let bytes = text.as_bytes();
    let tbytes = target.as_bytes();
    if tbytes.is_empty() || bytes.len() < tbytes.len() {
        return false;
    }
    let mut i = 0;
    while i + tbytes.len() <= bytes.len() {
        if &bytes[i..i + tbytes.len()] == tbytes {
            let left_ok = i == 0 || !bytes[i - 1].is_ascii_digit();
            let right_ok =
                i + tbytes.len() == bytes.len() || !bytes[i + tbytes.len()].is_ascii_digit();
            if left_ok && right_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Classify native failure evidence into `(ErrorKind, retryable)`.
pub fn classify_error(
    _runtime: &str,
    kind: &str,
    code: &str,
    message: &str,
) -> (&'static str, Option<bool>) {
    let raw_kind = kind.trim();
    let raw_code = code.trim();
    let text = format!("{raw_kind} {raw_code} {message}").to_ascii_lowercase();
    let compact: String = text
        .chars()
        .filter(|&c| c != '_' && c != '-' && c != ' ')
        .collect();
    let raw_kind_lower = raw_kind.to_ascii_lowercase();

    if REFUSAL_MARKERS.iter().any(|m| text.contains(m)) {
        return ("unknown", None);
    }
    if INTERRUPT_MARKERS.iter().any(|m| text.contains(m))
        || INTERRUPT_KINDS.contains(&raw_kind_lower.as_str())
    {
        return ("user_interrupt", Some(false));
    }
    if raw_code.eq_ignore_ascii_case("usage_limit_exceeded")
        || QUOTA_MARKERS.iter().any(|m| text.contains(m))
    {
        return ("quota_exhausted", Some(false));
    }
    if RATE_MARKERS.iter().any(|m| text.contains(m)) {
        return ("rate_limited", Some(true));
    }
    if has_code_token(&text, "401")
        || has_code_token(&text, "403")
        || AUTH_MARKERS.iter().any(|m| text.contains(m))
    {
        return ("auth", Some(false));
    }
    if CONTEXT_MARKERS.iter().any(|m| text.contains(m)) {
        return ("context_length", Some(false));
    }
    if OVERLOAD_MARKERS.iter().any(|m| text.contains(m)) {
        return ("provider_overloaded", Some(true));
    }
    if POLICY_MARKERS.iter().any(|m| text.contains(m)) {
        return ("policy_blocked", Some(false));
    }
    if TIMEOUT_MARKERS.iter().any(|m| text.contains(m)) {
        return ("timeout", Some(true));
    }
    if RETRY_EXHAUSTED_MARKERS.iter().any(|m| text.contains(m)) {
        return ("provider_error", Some(false));
    }
    if TOOL_MARKERS.iter().any(|m| text.contains(m)) {
        return ("tool_error", Some(false));
    }
    if CRASH_MARKERS.iter().any(|m| text.contains(m)) {
        return ("runtime_crash", None);
    }
    if has_standalone_digits(&text, "400")
        || has_standalone_digits(&text, "404")
        || has_standalone_digits(&text, "422")
    {
        return ("provider_error", Some(false));
    }
    if [
        "bad_request",
        "invalid-request",
        "invalid_request",
        "invalid-output",
        "invalid_output",
        "invalid output",
    ]
    .iter()
    .any(|m| text.contains(m))
    {
        return ("provider_error", Some(false));
    }
    if matches!(raw_kind_lower.as_str(), "provider" | "provider_error")
        || compact.contains("apierror")
        || compact.contains("providererror")
    {
        return ("provider_error", Some(true));
    }
    for http in ["500", "502", "503", "504", "522", "524"] {
        if has_code_token(&text, http) {
            return ("provider_error", Some(true));
        }
    }
    if [
        "internal error",
        "server error",
        "upstream error",
        "provider error",
        "connection",
        "econnreset",
        "etimedout",
        "timeout",
        "timed out",
        "stream ended",
        "temporarily unavailable",
        "bad gateway",
        "service unavailable",
        "certificate",
        "tls handshake",
        "ssl error",
    ]
    .iter()
    .any(|m| text.contains(m))
    {
        return ("provider_error", Some(true));
    }
    ("unknown", None)
}

/// Derive `(terminal_error_kind, terminal_error_retryable)` for a `SessionInfo`.
/// Only populated when `status_tag == STATUS_ABORTED`; omitted otherwise.
pub fn terminal_error_evidence(
    status_tag: &str,
    runtime: &str,
    kind: &str,
    code: &str,
    message: &str,
) -> (Option<String>, Option<bool>) {
    if status_tag != STATUS_ABORTED {
        return (None, None);
    }
    let (err_kind, retryable) = classify_error(runtime, kind, code, message);
    (Some(err_kind.to_string()), retryable)
}
