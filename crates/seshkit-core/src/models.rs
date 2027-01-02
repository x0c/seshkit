//! Cross-runtime normalized session and conversation models.

use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::timeutil::format_message_time;

pub const STATUS_ABORTED: &str = "⚠️已中断";
pub const STATUS_PENDING: &str = "⏳待回复";
pub const STATUS_DONE: &str = "✅已完成";
pub const STATUS_NONE: &str = "";

pub const EXCERPT_LIMIT: usize = 300;
pub const SUMMARY_TRIM_LEN: usize = 120;

pub const DEFAULT_LIST_FIELDS: &[&str] = &[
    "id",
    "short_id",
    "runtime",
    "title",
    "status",
    "live",
    "mtime",
    "cwd_display",
    "last_user",
    "last_agent",
    "models",
];

pub const DEFAULT_SEARCH_FIELDS: &[&str] = &[
    "id",
    "short_id",
    "runtime",
    "title",
    "status",
    "live",
    "mtime",
    "cwd_display",
    "last_user",
    "last_agent",
    "matched_via",
    "matched_fields",
    "score",
];

pub const DEFAULT_SHOW_FIELDS: &[&str] = &[
    "id",
    "short_id",
    "runtime",
    "title",
    "status",
    "live",
    "mtime",
    "cwd_display",
    "last_user",
    "last_agent",
    "messages",
    "message_count_shown",
    "message_count_total",
];

pub fn status_label(status_tag: &str) -> &'static str {
    match status_tag {
        STATUS_DONE => "done",
        STATUS_PENDING => "pending",
        STATUS_ABORTED => "aborted",
        _ => "unknown",
    }
}

pub fn display_cwd(cwd: &str, home: &Path) -> String {
    if cwd.is_empty() {
        return String::new();
    }
    let home_str = home.to_string_lossy();
    if !home_str.is_empty() && cwd == home_str.as_ref() {
        return "~".to_string();
    }
    if let Some(rest) = cwd.strip_prefix(home_str.as_ref()) {
        if rest.starts_with('/') {
            return format!("~{rest}");
        }
    }
    cwd.to_string()
}

pub fn clip_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    trimmed.chars().take(max_chars).collect()
}

pub fn trim_summary(text: &str, limit: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= limit {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(limit).collect();
    out.push('…');
    out
}

pub const STALE_MTIME_GAP_SECONDS: f64 = 3600.0;

pub fn effective_session_time(file_mtime: f64, event_time: Option<f64>) -> (f64, &'static str) {
    match event_time {
        Some(et) if et.is_finite() && et > 0.0 && (file_mtime - et) > STALE_MTIME_GAP_SECONDS => {
            (et, "event_time_stale_mtime")
        }
        _ => (file_mtime, "file_mtime"),
    }
}

/// Normalize `last_msg_role` against the clipped user/assistant excerpts so it
/// never points at an empty excerpt when the other excerpt is present.
pub fn normalize_last_msg_role(
    role: Option<&str>,
    last_user: &str,
    last_agent: &str,
) -> Option<String> {
    let has_user = !last_user.trim().is_empty();
    let has_agent = !last_agent.trim().is_empty();
    match role {
        Some("user") => {
            if has_user {
                Some("user".to_string())
            } else if has_agent {
                Some("assistant".to_string())
            } else {
                None
            }
        }
        Some("assistant") => {
            if has_agent {
                Some("assistant".to_string())
            } else if has_user {
                Some("user".to_string())
            } else {
                None
            }
        }
        _ => {
            if has_user && !has_agent {
                Some("user".to_string())
            } else if has_agent && !has_user {
                Some("assistant".to_string())
            } else {
                None
            }
        }
    }
}

/// Self-contained SHA-256 (FIPS 180-4) for stable `completion_id` digests without
/// adding crate dependencies to `seshkit-core`.
fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Stable terminal turn-completion identity matching `seshkit.models.completion_id_for`.
///
/// Only populated for terminal states (`STATUS_DONE` / `STATUS_ABORTED`) with a
/// non-empty native anchor (never file mtime/size). Returns `""` otherwise.
pub fn completion_id_for(status_tag: &str, anchor: &str, tail_text: &str) -> String {
    if status_tag != STATUS_DONE && status_tag != STATUS_ABORTED {
        return String::new();
    }
    if anchor.is_empty() {
        return String::new();
    }
    let clipped: String = tail_text.chars().take(500).collect();
    let material = format!("{anchor}\n{clipped}");
    let digest = sha256_bytes(material.as_bytes());
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    format!("{status_tag}:{hex}")
}

/// Tracks distinct non-placeholder model identifiers observed while scanning a
/// session forward in chronological order, yielding them most-recently-used first.
#[derive(Debug, Default)]
pub(crate) struct ModelTracker {
    chronological: Vec<String>,
}

impl ModelTracker {
    pub const MAX_MODELS: usize = 32;

    pub fn record(&mut self, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("<synthetic>")
            || trimmed.eq_ignore_ascii_case("synthetic")
            || trimmed.eq_ignore_ascii_case("default")
        {
            return;
        }
        if let Some(pos) = self
            .chronological
            .iter()
            .position(|existing| existing.eq_ignore_ascii_case(trimmed))
        {
            self.chronological.remove(pos);
        }
        self.chronological.push(trimmed.to_string());
        if self.chronological.len() > Self::MAX_MODELS {
            let overflow = self.chronological.len() - Self::MAX_MODELS;
            self.chronological.drain(0..overflow);
        }
    }

    pub fn record_with_provider(&mut self, provider: Option<&str>, model: Option<&str>) {
        let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        if let Some(p) = provider.map(str::trim).filter(|s| !s.is_empty()) {
            let prefix = format!("{p}/");
            if m.len() >= prefix.len() && m[..prefix.len()].eq_ignore_ascii_case(&prefix) {
                self.record(m);
            } else {
                self.record(&format!("{p}/{m}"));
            }
        } else {
            self.record(m);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.chronological.is_empty()
    }

    /// Returns distinct models ordered most-recently-used first.
    pub fn finish(mut self) -> Vec<String> {
        self.chronological.reverse();
        self.chronological
    }
}

/// Unified session metadata returned by every runtime parser.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub source: String,
    pub id: String,
    pub short_id: String,
    pub cwd: String,
    pub cwd_display: String,
    pub mtime: f64,
    pub display_time: String,
    pub time_source: String,
    pub event_time: Option<f64>,
    pub file_mtime: f64,
    pub size_bytes: u64,
    pub size_kb: f64,
    pub native_title: Option<String>,
    pub fallback_title: String,
    pub status_tag: String,
    pub live: bool,
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_started_at: Option<u64>,
    pub first_user_msg: String,
    pub last_user_msg: String,
    pub last_agent_msg: String,
    pub last_msg_role: Option<String>,
    pub path: String,
    pub loop_count: Option<u64>,
    #[serde(default)]
    pub completion_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_error_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_error_retryable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
}

fn is_image_path_token(token: &str) -> bool {
    let trimmed = token.trim();
    if !(trimmed.starts_with('/') || trimmed.starts_with("~/")) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    [".jpg", ".jpeg", ".png", ".webp", ".gif"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

fn is_upload_path_token(token: &str) -> bool {
    let trimmed = token.trim();
    if !(trimmed.starts_with('/') || trimmed.starts_with("~/")) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("/uploads/") || lower.contains("/remote/uploads/")
}

fn humanize_first_user_title(raw: &str) -> String {
    let mut rest = raw.trim();
    let mut last_label: Option<String> = None;
    loop {
        let Some((token, after)) = rest
            .split_once(char::is_whitespace)
            .or_else(|| (!rest.is_empty()).then_some((rest, "")))
        else {
            break;
        };
        if is_image_path_token(token) {
            if let Some(base) = token.rsplit('/').next().filter(|s| !s.is_empty()) {
                last_label = Some(format!("[image] {base}"));
            }
            rest = after.trim_start();
        } else if is_upload_path_token(token) {
            if let Some(base) = token.rsplit('/').next().filter(|s| !s.is_empty()) {
                last_label = Some(format!("[upload] {base}"));
            }
            rest = after.trim_start();
        } else {
            break;
        }
    }
    if !rest.is_empty() {
        return rest.chars().take(60).collect();
    }
    if let Some(label) = last_label {
        return label.chars().take(60).collect();
    }
    raw.trim().chars().take(60).collect()
}

impl SessionInfo {
    pub fn key(&self) -> String {
        format!("{}:{}", self.source, self.id)
    }

    pub fn resolve_title(&self) -> String {
        if let Some(ref native) = self.native_title {
            let t = native.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
        let fb = self.fallback_title.trim();
        let first = self.first_user_msg.trim();
        if !fb.is_empty() {
            let fb_is_raw_first_prefix = !first.is_empty() && first.starts_with(fb);
            let fb_is_path = fb.starts_with('/') || fb.starts_with("~/");
            if fb_is_raw_first_prefix || fb_is_path {
                let source = if fb_is_raw_first_prefix { first } else { fb };
                let humanized = humanize_first_user_title(source);
                if !humanized.is_empty() {
                    return humanized;
                }
            }
            return fb.to_string();
        }
        if !first.is_empty() {
            return humanize_first_user_title(first);
        }
        if !self.short_id.is_empty() {
            return self.short_id.clone();
        }
        self.id.clone()
    }

    /// Format into the CLI `schemas/session.v1.json` JSON object, optionally filtered by `fields`.
    pub fn to_cli_payload(&self, fields: Option<&[String]>) -> serde_json::Value {
        let size_kb_rounded = (self.size_kb * 10.0).round() / 10.0;
        let mut payload = serde_json::json!({
            "runtime": self.source,
            "id": self.id,
            "short_id": self.short_id,
            "title": self.resolve_title(),
            "cwd": self.cwd,
            "cwd_display": self.cwd_display,
            "time": self.display_time,
            "mtime": self.mtime,
            "size_kb": size_kb_rounded,
            "loop_count": self.loop_count,
            "status": status_label(&self.status_tag),
            "status_tag": self.status_tag,
            "completion_id": self.completion_id,
            "history_path": self.path,
            "live": self.live,
            "pid": self.pid,
            "last_user": trim_summary(&self.last_user_msg, SUMMARY_TRIM_LEN),
            "last_agent": trim_summary(&self.last_agent_msg, SUMMARY_TRIM_LEN),
            "last_msg_role": self.last_msg_role,
        });
        if let Some(ref kind) = self.terminal_error_kind {
            payload["terminal_error_kind"] = kind.as_str().into();
        }
        if let Some(retryable) = self.terminal_error_retryable {
            payload["terminal_error_retryable"] = retryable.into();
        }
        if let Some(ref sup) = self.superseded_by {
            payload["superseded_by"] = sup.as_str().into();
        }
        if !self.models.is_empty() {
            payload["models"] = serde_json::json!(self.models);
        }
        if fields.is_some_and(|fields| fields.iter().any(|key| key == "first_user")) {
            payload["first_user"] = clip_chars(&self.first_user_msg, EXCERPT_LIMIT).into();
        }
        apply_fields(payload, fields)
    }
}

/// Filter a JSON object to only the requested keys when `fields` is `Some`.
pub fn apply_fields(payload: serde_json::Value, fields: Option<&[String]>) -> serde_json::Value {
    let Some(list) = fields else {
        return payload;
    };
    if list.is_empty() {
        return payload;
    }
    let keep: HashSet<&str> = list.iter().map(String::as_str).collect();
    match payload {
        serde_json::Value::Object(map) => {
            let filtered = map
                .into_iter()
                .filter(|(k, _)| keep.contains(k.as_str()))
                .collect();
            serde_json::Value::Object(filtered)
        }
        other => other,
    }
}

/// One user or assistant plain-text message (`schemas/conversation.v1.json`).
#[derive(Debug, Clone, PartialEq)]
pub struct ConversationMessage {
    pub role: &'static str,
    pub text: String,
    pub timestamp: Option<f64>,
}

impl ConversationMessage {
    pub fn into_cli_json(self) -> serde_json::Value {
        let time = self.timestamp.map(format_message_time);
        serde_json::Value::Object(
            [
                ("role".into(), self.role.into()),
                ("text".into(), serde_json::Value::String(self.text)),
                ("time".into(), time.into()),
                ("mtime".into(), self.timestamp.into()),
            ]
            .into_iter()
            .collect(),
        )
    }

    pub fn to_cli_json(&self) -> serde_json::Value {
        serde_json::json!({
            "role": self.role,
            "text": self.text,
            "time": self.timestamp.map(format_message_time),
            "mtime": self.timestamp,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_labels_match_python() {
        assert_eq!(status_label(STATUS_DONE), "done");
        assert_eq!(status_label(STATUS_PENDING), "pending");
        assert_eq!(status_label(STATUS_ABORTED), "aborted");
        assert_eq!(status_label(STATUS_NONE), "unknown");
    }

    #[test]
    fn trim_summary_adds_ellipsis_over_limit() {
        let short = "hello world";
        assert_eq!(trim_summary(short, 120), "hello world");
        let long = "a".repeat(130);
        let trimmed = trim_summary(&long, 120);
        assert_eq!(trimmed.chars().count(), 121);
        assert!(trimmed.ends_with('…'));
    }

    #[test]
    fn resolve_title_humanizes_leading_image_paths() {
        let base = SessionInfo {
            source: "claude".into(),
            id: "s1".into(),
            short_id: "s1".into(),
            cwd: "/tmp/repo".into(),
            cwd_display: "/tmp/repo".into(),
            mtime: 1.0,
            display_time: "2026-12-01 00:00".into(),
            time_source: "file_mtime".into(),
            event_time: None,
            file_mtime: 1.0,
            size_bytes: 0,
            size_kb: 0.0,
            native_title: None,
            fallback_title: String::new(),
            status_tag: String::new(),
            live: false,
            pid: None,
            pid_started_at: None,
            first_user_msg: "/var/tmp/upload/screenshot.PNG".into(),
            last_user_msg: String::new(),
            last_agent_msg: String::new(),
            last_msg_role: None,
            path: String::new(),
            loop_count: None,
            completion_id: String::new(),
            terminal_error_kind: None,
            terminal_error_retryable: None,
            superseded_by: None,
            models: Vec::new(),
        };
        assert_eq!(base.resolve_title(), "[image] screenshot.PNG");

        let mut with_prompt = base.clone();
        with_prompt.first_user_msg = "~/Desktop/shot.jpg Fix the button alignment".into();
        assert_eq!(with_prompt.resolve_title(), "Fix the button alignment");

        let mut with_native = base.clone();
        with_native.native_title = Some("Explicit Title".into());
        assert_eq!(with_native.resolve_title(), "Explicit Title");

        let mut truncated_upload_fb = base.clone();
        truncated_upload_fb.first_user_msg =
            "/Users/sample/.cache/app/remote/uploads/17988075503.jpg".into();
        truncated_upload_fb.fallback_title =
            "/Users/sample/.cache/app/remote/uploads/17988075503".into();
        assert_eq!(
            truncated_upload_fb.resolve_title(),
            "[image] 17988075503.jpg"
        );

        let mut truncated_upload_no_ext = base.clone();
        truncated_upload_no_ext.first_user_msg = String::new();
        truncated_upload_no_ext.fallback_title =
            "/Users/sample/.cache/app/remote/uploads/17988075503".into();
        assert_eq!(
            truncated_upload_no_ext.resolve_title(),
            "[upload] 17988075503"
        );

        let mut raw_fb_with_prompt = base.clone();
        raw_fb_with_prompt.first_user_msg =
            "/Users/sample/.cache/app/remote/uploads/17988075503.png Fix the login button".into();
        raw_fb_with_prompt.fallback_title =
            "/Users/sample/.cache/app/remote/uploads/17988075503.png Fix".into();
        assert_eq!(raw_fb_with_prompt.resolve_title(), "Fix the login button");

        let mut plain_path_text = base;
        plain_path_text.first_user_msg = "Check /var/tmp/upload/screenshot.png please".into();
        assert_eq!(
            plain_path_text.resolve_title(),
            "Check /var/tmp/upload/screenshot.png please"
        );
    }
}
