//! Secret, PII, and home-path redaction plus metadata-only sanitization.
//!
//! Pure, dependency-free scanner operating on strings and `serde_json::Value`
//! trees without altering non-sensitive structural fields, counts, or metrics.

use std::path::Path;

use serde_json::{Map, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedactOptions {
    pub redact_secrets: bool,
    pub redact_pii: bool,
    pub redact_home: bool,
    pub metadata_only: bool,
}

impl Default for RedactOptions {
    fn default() -> Self {
        Self {
            redact_secrets: true,
            redact_pii: true,
            redact_home: true,
            metadata_only: false,
        }
    }
}

impl RedactOptions {
    pub fn none() -> Self {
        Self {
            redact_secrets: false,
            redact_pii: false,
            redact_home: false,
            metadata_only: false,
        }
    }

    pub fn metadata_only() -> Self {
        Self {
            redact_secrets: true,
            redact_pii: true,
            redact_home: true,
            metadata_only: true,
        }
    }

    pub fn any_enabled(&self) -> bool {
        self.redact_secrets || self.redact_pii || self.redact_home || self.metadata_only
    }
}

/// Keys whose raw prose/payload values are stripped in `metadata_only` mode.
const PROSE_KEYS: &[&str] = &[
    "text",
    "raw_input",
    "raw_output",
    "thinking",
    "reasoning",
    "arguments",
    "prompt",
    "stdout",
    "stderr",
    "diff",
    "patch",
    "code",
    "command",
    "last_user",
    "last_agent",
    "first_user",
];

fn value_byte_len(v: &Value) -> usize {
    match v {
        Value::String(s) => s.len(),
        Value::Null => 0,
        other => serde_json::to_string(other).map(|s| s.len()).unwrap_or(0),
    }
}

fn byte_key_for(key: &str) -> String {
    format!("{key}_bytes")
}

/// Recursively redact a JSON value in place according to `opts`.
pub fn redact_json_value(val: &mut Value, home: &Path, opts: &RedactOptions) {
    if !opts.any_enabled() {
        return;
    }
    match val {
        Value::String(s) => {
            let redacted = redact_string(s, home, opts);
            if redacted != *s {
                *s = redacted;
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                redact_json_value(item, home, opts);
            }
        }
        Value::Object(map) => {
            if opts.metadata_only {
                strip_metadata_only_map(map);
            }
            for (_, v) in map.iter_mut() {
                redact_json_value(v, home, opts);
            }
        }
        _ => {}
    }
}

fn strip_metadata_only_map(map: &mut Map<String, Value>) {
    let mut additions: Vec<(String, Value)> = Vec::new();
    let keys_to_check: Vec<String> = map.keys().cloned().collect();
    let is_tool_or_event_obj = map.contains_key("type")
        || map.contains_key("call_id")
        || map.contains_key("action_id")
        || map.contains_key("tool_name");

    for key in keys_to_check {
        let should_strip = if PROSE_KEYS.contains(&key.as_str()) {
            true
        } else if key == "content" {
            matches!(map.get(&key), Some(Value::String(_)))
        } else if key == "message" {
            matches!(map.get(&key), Some(Value::String(_)))
        } else if key == "error" {
            matches!(map.get(&key), Some(Value::String(_)))
        } else if key == "observation" {
            matches!(map.get(&key), Some(Value::String(_) | Value::Object(_)))
        } else if (key == "input" || key == "output") && is_tool_or_event_obj {
            matches!(
                map.get(&key),
                Some(Value::String(_) | Value::Array(_) | Value::Object(_))
            )
        } else {
            false
        };

        if should_strip {
            if let Some(removed) = map.remove(&key) {
                let bk = byte_key_for(&key);
                if !map.contains_key(&bk) {
                    additions.push((bk, Value::from(value_byte_len(&removed))));
                }
            }
        }
    }
    for (k, v) in additions {
        map.entry(k).or_insert(v);
    }
}

/// Apply enabled text redactions in deterministic order:
/// PEM blocks -> URL credentials -> auth headers -> API tokens -> key=value secrets -> emails -> home paths.
pub fn redact_string(input: &str, home: &Path, opts: &RedactOptions) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut out = input.to_string();
    if opts.redact_secrets {
        out = redact_pem_blocks(&out);
        out = redact_url_credentials(&out);
        out = redact_auth_headers(&out);
        out = redact_known_tokens(&out);
        out = redact_secret_kv_pairs(&out);
    }
    if opts.redact_pii {
        out = redact_emails(&out);
    }
    if opts.redact_home {
        out = redact_home_paths(&out, home);
    }
    out
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+' | b'/' | b'=')
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn redact_pem_blocks(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("-----BEGIN ") {
        let after_begin = &rest[start..];
        let Some(rel_end) = after_begin[11..].find("-----") else {
            break;
        };
        let header_end = 11 + rel_end;
        let header_line_end = header_end + 5;
        let label = &after_begin[11..header_end];
        if !label.contains("KEY") && !label.contains("CERTIFICATE") && !label.contains("TOKEN") {
            result.push_str(&rest[..start + header_line_end]);
            rest = &after_begin[header_line_end..];
            continue;
        }
        let end_marker = format!("-----END {label}-----");
        result.push_str(&rest[..start]);
        if let Some(end_pos) = after_begin[header_line_end..].find(&end_marker) {
            result.push_str("[REDACTED_PEM_KEY]");
            rest = &after_begin[header_line_end + end_pos + end_marker.len()..];
        } else {
            result.push_str("[REDACTED_PEM_KEY]");
            return result;
        }
    }
    result.push_str(rest);
    result
}

fn redact_url_credentials(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"://") {
            out.push_str("://");
            i += 3;
            // Scan authority segment up to '/', '?', '#', whitespace, quote, or end.
            let auth_start = i;
            let mut at_pos = None;
            let mut colon_pos = None;
            while i < bytes.len()
                && !matches!(
                    bytes[i],
                    b'/' | b'?' | b'#' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b')' | b'>'
                )
            {
                if bytes[i] == b':' && colon_pos.is_none() {
                    colon_pos = Some(i);
                } else if bytes[i] == b'@' {
                    at_pos = Some(i);
                    break;
                }
                i += 1;
            }
            if let (Some(_), Some(at)) = (colon_pos, at_pos) {
                out.push_str("[REDACTED]");
                out.push('@');
                i = at + 1;
            } else {
                out.push_str(&input[auth_start..i]);
            }
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn redact_auth_headers(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let matched = ["Bearer ", "bearer ", "Basic ", "basic "]
            .iter()
            .copied()
            .find(|p| bytes[i..].starts_with(p.as_bytes()));
        if let Some(prefix) = matched {
            let prev_ok = i == 0 || !is_ident_char(bytes[i - 1]);
            if prev_ok {
                let tok_start = i + prefix.len();
                let mut tok_end = tok_start;
                while tok_end < bytes.len() && is_token_char(bytes[tok_end]) {
                    tok_end += 1;
                }
                if tok_end - tok_start >= 8 && !input[tok_start..tok_end].starts_with("[REDACTED") {
                    out.push_str(prefix);
                    out.push_str("[REDACTED]");
                    i = tok_end;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn token_prefix_match(s: &[u8]) -> Option<(&'static str, usize, bool)> {
    // (prefix, min_total_len, strict_aws_upper_alnum)
    const RULES: &[(&str, usize, bool)] = &[
        ("sk-proj-", 24, false),
        ("sk-ant-", 24, false),
        ("sk-", 24, false),
        ("github_pat_", 24, false),
        ("ghp_", 24, false),
        ("gho_", 24, false),
        ("ghu_", 24, false),
        ("ghs_", 24, false),
        ("ghr_", 24, false),
        ("glpat-", 20, false),
        ("xoxb-", 20, false),
        ("xoxp-", 20, false),
        ("xoxa-", 20, false),
        ("xoxr-", 20, false),
        ("xoxs-", 20, false),
        ("AIza", 32, false),
        ("AKIA", 20, true),
        ("ASIA", 20, true),
        ("hf_", 20, false),
        ("npm_", 20, false),
    ];
    for &(prefix, min_len, aws) in RULES {
        if s.starts_with(prefix.as_bytes()) {
            return Some((prefix, min_len, aws));
        }
    }
    None
}

fn is_jwt_at(bytes: &[u8]) -> Option<usize> {
    if !bytes.starts_with(b"eyJ") {
        return None;
    }
    let mut end = 0;
    let mut dots = 0;
    let mut seg_len = 0;
    let mut seg_lens = [0usize; 3];
    while end < bytes.len() {
        let b = bytes[end];
        if b == b'.' {
            if dots >= 2 || seg_len < 8 {
                break;
            }
            seg_lens[dots] = seg_len;
            dots += 1;
            seg_len = 0;
            end += 1;
        } else if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
            seg_len += 1;
            end += 1;
        } else {
            break;
        }
    }
    if dots == 2 && seg_len >= 8 && end >= 40 && seg_lens[0] >= 8 && seg_lens[1] >= 8 {
        Some(end)
    } else {
        None
    }
}

fn redact_known_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let prev_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if prev_ok {
            if let Some(jwt_len) = is_jwt_at(&bytes[i..]) {
                out.push_str("[REDACTED_JWT]");
                i += jwt_len;
                continue;
            }
            if let Some((prefix, min_len, aws)) = token_prefix_match(&bytes[i..]) {
                let mut end = i + prefix.len();
                while end < bytes.len() {
                    let b = bytes[end];
                    let ok = if aws {
                        b.is_ascii_uppercase() || b.is_ascii_digit()
                    } else {
                        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
                    };
                    if !ok {
                        break;
                    }
                    end += 1;
                }
                let exact_aws = !aws || (end - i == 20);
                if end - i >= min_len && exact_aws {
                    out.push_str("[REDACTED_SECRET]");
                    i = end;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_secret_kv_pairs(input: &str) -> String {
    const KEYS: &[&str] = &[
        "api_key",
        "apikey",
        "api-key",
        "access_token",
        "auth_token",
        "refresh_token",
        "client_secret",
        "secret_key",
        "password",
        "passwd",
    ];
    let bytes = input.as_bytes();
    let low = input.to_ascii_lowercase();
    let low_bytes = low.as_bytes();
    // Guard against multi-byte UTF-8 case changes changing byte offsets.
    if low_bytes.len() != bytes.len() {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let prev_ok = i == 0 || !is_ident_char(bytes[i - 1]);
        if prev_ok {
            if let Some(&key) = KEYS
                .iter()
                .find(|k| low_bytes[i..].starts_with(k.as_bytes()))
            {
                let mut j = i + key.len();
                // Optional closing quote for JSON keys.
                let quoted_key = j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'');
                let quote_ch = if quoted_key { Some(bytes[j]) } else { None };
                if quoted_key {
                    j += 1;
                }
                while j < bytes.len() && bytes[j] == b' ' {
                    j += 1;
                }
                if j < bytes.len() && (bytes[j] == b'=' || bytes[j] == b':') {
                    j += 1;
                    while j < bytes.len() && bytes[j] == b' ' {
                        j += 1;
                    }
                    let val_quote = if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                        let q = bytes[j];
                        j += 1;
                        Some(q)
                    } else {
                        None
                    };
                    let val_start = j;
                    while j < bytes.len() {
                        let b = bytes[j];
                        if let Some(q) = val_quote {
                            if b == q {
                                break;
                            }
                        } else if matches!(
                            b,
                            b' ' | b'\t' | b'\r' | b'\n' | b',' | b';' | b')' | b'}' | b']'
                        ) {
                            break;
                        }
                        j += 1;
                    }
                    let val_slice = &input[val_start..j];
                    if val_slice.len() >= 6
                        && !val_slice.starts_with("[REDACTED")
                        && !val_slice.starts_with('$')
                        && !val_slice.eq_ignore_ascii_case("none")
                        && !val_slice.eq_ignore_ascii_case("null")
                        && !val_slice.eq_ignore_ascii_case("true")
                        && !val_slice.eq_ignore_ascii_case("false")
                    {
                        out.push_str(&input[i..val_start]);
                        out.push_str("[REDACTED_SECRET]");
                        if let Some(q) = val_quote {
                            if j < bytes.len() && bytes[j] == q {
                                out.push(q as char);
                                j += 1;
                            }
                        }
                        i = j;
                        continue;
                    }
                    let _ = quote_ch;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_email_local(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

fn is_email_domain(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')
}

fn redact_emails(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            // Walk back in `out` to inspect the candidate local-part.
            let mut local_start = out.len();
            let out_bytes = out.as_bytes();
            while local_start > 0 && is_email_local(out_bytes[local_start - 1]) {
                local_start -= 1;
            }
            let local = &out[local_start..];
            // Walk forward for domain.
            let mut dom_end = i + 1;
            while dom_end < bytes.len() && is_email_domain(bytes[dom_end]) {
                dom_end += 1;
            }
            let domain = &input[i + 1..dom_end];
            let valid_domain = domain.contains('.')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
                && domain.rsplit('.').next().is_some_and(|tld| {
                    tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic())
                });
            let valid_local = !local.is_empty()
                && !local.starts_with('.')
                && !local.ends_with('.')
                && !local.contains("..")
                && local.len() <= 64;
            let not_url_cred = !(local_start >= 3 && out[..local_start].ends_with("://"));
            if valid_local && valid_domain && not_url_cred {
                out.truncate(local_start);
                out.push_str("[REDACTED_EMAIL]");
                i = dom_end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_home_paths(input: &str, home: &Path) -> String {
    let mut out = input.to_string();
    let home_str = home.to_string_lossy();
    let trimmed_home = home_str.trim_end_matches('/');
    if !trimmed_home.is_empty() && trimmed_home != "/" {
        out = replace_path_prefix(&out, trimmed_home);
    }
    // Also handle canonicalized home path if different (e.g. symlinked /var -> /private/var).
    if let Ok(canon) = std::fs::canonicalize(home) {
        let cs = canon.to_string_lossy();
        let trimmed_canon = cs.trim_end_matches('/');
        if !trimmed_canon.is_empty() && trimmed_canon != "/" && trimmed_canon != trimmed_home {
            out = replace_path_prefix(&out, trimmed_canon);
        }
    }
    // Generic /Users/<name>/ and /home/<name>/ fallback for cross-machine logs.
    for root in ["/Users/", "/home/"] {
        out = replace_generic_home_root(&out, root);
    }
    out
}

fn is_home_path_prev_boundary(bytes: &[u8], i: usize) -> bool {
    if i == 0 {
        return true;
    }
    if i >= 3 && &bytes[i - 3..i] == b"://" {
        return false;
    }
    let prev = bytes[i - 1];
    if !matches!(
        prev,
        b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-' | b'.' | b'/'
    ) {
        return true;
    }
    // Escaped whitespace inside serialized strings: `\n`, `\r`, `\t` (including `\\n`, `\\r`, `\\t`).
    matches!(prev, b'n' | b'r' | b't') && i >= 2 && bytes[i - 2] == b'\\'
}

fn replace_path_prefix(input: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let pbytes = prefix.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(pbytes) {
            let after = i + pbytes.len();
            let prev_ok = is_home_path_prev_boundary(bytes, i);
            let next_ok = after == bytes.len()
                || matches!(
                    bytes[after],
                    b'/' | b'\\'
                        | b' '
                        | b'\t'
                        | b'\r'
                        | b'\n'
                        | b'"'
                        | b'\''
                        | b':'
                        | b','
                        | b';'
                        | b')'
                        | b']'
                        | b'}'
                        | b'>'
                );
            if prev_ok && next_ok {
                out.push('~');
                i = after;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn replace_generic_home_root(input: &str, root: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let rbytes = root.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(rbytes) {
            let prev_ok = is_home_path_prev_boundary(bytes, i);
            if prev_ok {
                let name_start = i + rbytes.len();
                let mut name_end = name_start;
                while name_end < bytes.len()
                    && (bytes[name_end].is_ascii_alphanumeric()
                        || matches!(bytes[name_end], b'_' | b'-' | b'.'))
                {
                    name_end += 1;
                }
                let next_ok =
                    name_end > name_start && name_end < bytes.len() && bytes[name_end] == b'/';
                if next_ok {
                    out.push('~');
                    i = name_end;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn masks_secrets_tokens_urls_and_pem() {
        let opts = RedactOptions::default();
        let home = Path::new("/Users/sample");
        let raw = concat!(
            "Authorization: Bearer abcdef1234567890xyz\n",
            "key=sk-proj-1234567890abcdefghij1234\n",
            "gh=ghp_1234567890abcdefghijkl1234\n",
            "aws=AKIAIOSFODNN7EXAMPLE\n",
            "url=https://alice:hunter2@example.com/api\n",
            "api_key=\"supersecretvalue123\"\n",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----\n"
        );
        let out = redact_string(raw, home, &opts);
        assert!(!out.contains("abcdef1234567890xyz"));
        assert!(!out.contains("sk-proj-1234567890"));
        assert!(!out.contains("ghp_1234567890"));
        assert!(!out.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(!out.contains("hunter2"));
        assert!(!out.contains("supersecretvalue123"));
        assert!(!out.contains("MIIEowIBAAKCAQEA"));
        assert!(out.contains("[REDACTED_PEM_KEY]"));
        assert!(out.contains("https://[REDACTED]@example.com/api"));
    }

    #[test]
    fn masks_emails_and_home_paths_without_breaking_urls() {
        let opts = RedactOptions::default();
        let home = Path::new("/Users/sample");
        let raw = "contact dev@example.org at /Users/sample/code/app.rs and https://example.com/home/user/docs";
        let out = redact_string(raw, home, &opts);
        assert!(!out.contains("dev@example.org"));
        assert!(out.contains("[REDACTED_EMAIL]"));
        assert!(out.contains("~/code/app.rs"));
        assert!(out.contains("https://example.com/home/user/docs"));
        // Escaped newlines/tabs inside JSON-encoded strings must still redact home paths.
        let escaped = r#"line1\n/Users/sample/.config/app.toml\t/Users/other/.local/bin/tool\\r/home/bob/data"#;
        let escaped_out = redact_string(escaped, home, &opts);
        assert!(!escaped_out.contains("/Users/sample"));
        assert!(!escaped_out.contains("/Users/other"));
        assert!(!escaped_out.contains("/home/bob"));
        assert!(escaped_out.contains(r#"\n~/.config/app.toml"#));
        assert!(escaped_out.contains(r#"\t~/.local/bin/tool"#));
        assert!(escaped_out.contains(r#"\\r~/data"#));
    }

    #[test]
    fn metadata_only_strips_session_excerpt_prose_keys() {
        let opts = RedactOptions::metadata_only();
        let home = Path::new("/Users/sample");
        let mut val = json!({
            "id": "s1",
            "title": "Sample",
            "first_user": "hello world",
            "last_user": "check this",
            "last_agent": "here is secret output"
        });
        redact_json_value(&mut val, home, &opts);
        assert!(val.get("first_user").is_none());
        assert!(val.get("last_user").is_none());
        assert!(val.get("last_agent").is_none());
        assert_eq!(val["first_user_bytes"], "hello world".len());
        assert_eq!(val["last_user_bytes"], "check this".len());
        assert_eq!(val["last_agent_bytes"], "here is secret output".len());
        assert_eq!(val["title"], "Sample");
    }

    #[test]
    fn metadata_only_strips_prose_but_preserves_structure_and_sizes() {
        let opts = RedactOptions::metadata_only();
        let home = Path::new("/Users/sample");
        let mut val = json!({
            "type": "tool_call",
            "name": "bash",
            "call_id": "c1",
            "duration_ms": 42,
            "status": "ok",
            "file_path": "src/lib.rs",
            "text": "sensitive prompt prose",
            "raw_input": {"command": "echo secret"},
            "raw_output": "secret output text",
            "usage": {"input_tokens": 100, "output_tokens": 20},
            "content": [{"type": "text", "text": "hello world"}]
        });
        redact_json_value(&mut val, home, &opts);
        assert_eq!(val["name"], "bash");
        assert_eq!(val["duration_ms"], 42);
        assert_eq!(val["status"], "ok");
        assert_eq!(val["file_path"], "src/lib.rs");
        assert_eq!(val["usage"]["input_tokens"], 100);
        assert!(val.get("text").is_none());
        assert_eq!(val["text_bytes"], "sensitive prompt prose".len());
        assert!(val.get("raw_input").is_none());
        assert!(val["raw_input_bytes"].as_u64().unwrap() > 0);
        assert!(val.get("raw_output").is_none());
        assert_eq!(val["raw_output_bytes"], "secret output text".len());
        assert_eq!(val["content"][0]["type"], "text");
        assert!(val["content"][0].get("text").is_none());
        assert_eq!(val["content"][0]["text_bytes"], "hello world".len());
    }
}
