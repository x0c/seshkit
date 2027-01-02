//! Normalized cross-runtime skill invocation extractor (`seshkit.skills/v1`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use crate::commands::resolve_ref_projected;
use crate::envelope::{ApiError, EXIT_USAGE};
use crate::jsonl;
use crate::models::SessionInfo;
use crate::parsers::{parser_by_id, registered_parsers, ScanOptions};
use crate::transcript::{load_event_summary, TranscriptEvent};

pub const SKILLS_SCHEMA_ID: &str = "seshkit.skills/v1";

#[derive(Debug, Clone, Serialize)]
pub struct Evidence {
    pub origin: &'static str,
    pub field: Option<String>,
    pub record: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillInvocation {
    pub name: String,
    pub bare_name: String,
    pub trigger: &'static str,
    pub detection: &'static str,
    pub evidence: Evidence,
    pub arguments: Option<String>,
    pub path: Option<String>,
    pub call_id: Option<String>,
    pub seq: Option<usize>,
    pub ts: Option<f64>,
    pub turn_id: Option<String>,
    pub status: &'static str,
    pub kind: &'static str,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references_read: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scripts_run: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillSummaryRow {
    pub name: String,
    pub bare_name: String,
    pub total: usize,
    pub explicit_count: usize,
    pub auto_count: usize,
    pub unknown_count: usize,
    pub ok_count: usize,
    pub error_count: usize,
    pub maintenance_read_count: usize,
    pub detections: BTreeMap<String, usize>,
    pub last_ts: Option<f64>,
    pub session_count: usize,
    pub runtimes: Vec<String>,
}

pub fn bare_skill_name(name: &str) -> String {
    let trimmed = name.trim().trim_start_matches('/');
    trimmed
        .rsplit_once(':')
        .map_or(trimmed, |(_, rhs)| rhs)
        .to_string()
}

fn extract_skill_md_name(path_str: &str) -> Option<String> {
    let p = Path::new(path_str.trim());
    let fname = p.file_name()?.to_str()?;
    if fname != "SKILL.md" {
        return None;
    }
    let dir_name = p.parent()?.file_name()?.to_str()?.trim();
    if dir_name.is_empty() {
        None
    } else {
        Some(dir_name.to_string())
    }
}

fn skill_dir_from_path(path_str: &str) -> Option<String> {
    let p = Path::new(path_str.trim());
    if p.file_name()?.to_str()? == "SKILL.md" {
        let parent = p.parent()?;
        let s = parent.to_string_lossy().trim_end_matches('/').to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

fn extract_path_from_input(input: &Value) -> Option<String> {
    if let Some(obj) = input.as_object() {
        for key in [
            "path",
            "file_path",
            "Path",
            "AbsolutePath",
            "target_file",
            "TargetFile",
        ] {
            if let Some(s) = obj.get(key).and_then(Value::as_str) {
                let unq = crate::mcp::unquote_json_scalar(s);
                if !unq.trim().is_empty() {
                    return Some(unq.trim().to_string());
                }
            }
        }
    } else if let Some(s) = input.as_str() {
        if let Ok(v) = serde_json::from_str::<Value>(s) {
            return extract_path_from_input(&v);
        }
    }
    None
}

fn extract_command_from_input(input: &Value) -> Option<String> {
    if let Some(obj) = input.as_object() {
        for key in ["command", "CommandLine", "cmd"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str) {
                return Some(s.to_string());
            }
        }
    } else if let Some(s) = input.as_str() {
        if let Ok(v) = serde_json::from_str::<Value>(s) {
            return extract_command_from_input(&v);
        }
        return Some(s.to_string());
    }
    None
}

fn extract_skill_attr(tag: &str, attr: &str) -> Option<String> {
    let needle = format!("{attr}=\"");
    let start = tag.find(&needle)? + needle.len();
    let end = tag[start..].find('"')? + start;
    let val = tag[start..end].trim();
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

fn extract_xml_tag(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    let val = text[start..end].trim();
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

fn is_valid_skill_slug(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':'))
}

fn extract_command_skills_from_text(text: &str) -> Vec<(String, Option<String>, &'static str)> {
    let mut out = Vec::new();
    // 1. Claude `<command-name>/skill-name</command-name>`
    let mut rest = text;
    while let Some(idx) = rest.find("<command-name>") {
        let after = &rest[idx..];
        if let Some(raw_name) = extract_xml_tag(after, "command-name") {
            let trimmed = raw_name.trim().trim_start_matches('/');
            if is_valid_skill_slug(trimmed) {
                let args = extract_xml_tag(after, "command-args");
                out.push((trimmed.to_string(), args, "user_message.<command-name>"));
            }
        }
        let advance = after
            .find("</command-name>")
            .map(|p| p + "</command-name>".len())
            .unwrap_or(14);
        rest = &after[advance..];
    }
    if !out.is_empty() {
        return out;
    }

    // 2. Normalized leading `/skill-name` slash command on human turns
    let trimmed = text.trim_start();
    if let Some(after_slash) = trimmed.strip_prefix('/') {
        let end = after_slash
            .find(|c: char| c.is_whitespace())
            .unwrap_or(after_slash.len());
        let token = &after_slash[..end];
        if !token.contains('/')
            && token.len() >= 2
            && token.as_bytes()[0].is_ascii_alphabetic()
            && is_valid_skill_slug(token)
        {
            let rest_args = after_slash[end..].trim();
            let args = (!rest_args.is_empty()).then(|| rest_args.to_string());
            out.push((token.to_string(), args, "user_message./command"));
        }
    }

    // 3. Codex `$skill-name` mentions on human turns (skip env vars like $HOME / ${VAR})
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            let prev_ok = i == 0
                || bytes[i - 1].is_ascii_whitespace()
                || matches!(bytes[i - 1], b'(' | b'[' | b',' | b':');
            if prev_ok && i + 1 < bytes.len() && bytes[i + 1].is_ascii_lowercase() {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len()
                    && (bytes[end].is_ascii_lowercase()
                        || bytes[end].is_ascii_digit()
                        || matches!(bytes[end], b'-' | b'_'))
                {
                    end += 1;
                }
                let slug = &text[start..end];
                let next_ok =
                    end == bytes.len() || !matches!(bytes[end], b'A'..=b'Z' | b'/' | b'.');
                if next_ok && slug.len() >= 2 && slug.len() <= 64 {
                    if !out.iter().any(|(n, _, _)| n == slug) {
                        out.push((slug.to_string(), None, "user_message.$skill"));
                    }
                    i = end;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }
    out
}

/// Extract `SKILL.md` paths read via shell commands (`cat`, `sed`, `head`, `bat`, `less`, `tail`, `nl`).
fn extract_skill_md_paths_from_shell(cmd: &str) -> Vec<String> {
    const READ_VERBS: &[&str] = &["cat", "sed", "head", "tail", "bat", "less", "nl"];
    let mut out = Vec::new();
    for segment in cmd.split(&['|', ';', '&', '\n'][..]) {
        let tokens: Vec<&str> = segment
            .split_whitespace()
            .map(|t| t.trim_matches(|c| c == '"' || c == '\'' || c == ')' || c == '('))
            .filter(|t| !t.is_empty())
            .collect();
        if tokens.is_empty() {
            continue;
        }
        let verb = Path::new(tokens[0])
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(tokens[0]);
        if !READ_VERBS.contains(&verb) {
            continue;
        }
        for tok in &tokens[1..] {
            if tok.starts_with('-') {
                continue;
            }
            if tok.ends_with("/SKILL.md") || *tok == "SKILL.md" {
                out.push((*tok).to_string());
            }
        }
    }
    out
}

fn is_write_or_edit_kind(name: &str, legacy_kind: Option<&str>) -> bool {
    if matches!(legacy_kind, Some("edit")) {
        return true;
    }
    matches!(
        crate::tools::canonical_tool_kind(name, None),
        "file_edit" | "file_write"
    )
}

fn is_read_kind(name: &str, legacy_kind: Option<&str>) -> bool {
    if matches!(legacy_kind, Some("read")) {
        return true;
    }
    crate::tools::canonical_tool_kind(name, None) == "file_read"
}

fn is_shell_kind(name: &str, legacy_kind: Option<&str>) -> bool {
    if matches!(legacy_kind, Some("shell")) {
        return true;
    }
    crate::tools::canonical_tool_kind(name, None) == "shell_command"
}

fn normalize_result_status(raw: Option<&str>) -> &'static str {
    match raw.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "ok" | "completed" | "done" | "succeeded" | "success" => "ok",
        "error" | "failed" | "invalid" | "denied" | "timeout" => "error",
        _ => "unknown",
    }
}

/// Extract normalized skill invocations from a session's transcript events.
pub fn extract_skills_from_events(events: &[TranscriptEvent]) -> Vec<SkillInvocation> {
    let mut results_by_id: HashMap<&str, &'static str> = HashMap::new();
    let mut written_paths: Vec<String> = Vec::new();
    for ev in events {
        if ev.event_type == "tool_result" {
            if let Some(ref cid) = ev.call_id {
                results_by_id.insert(cid.as_str(), normalize_result_status(ev.status.as_deref()));
            }
        } else if ev.event_type == "tool_call" {
            let name = ev.name.as_deref().unwrap_or("");
            if is_write_or_edit_kind(name, ev.kind.as_deref()) {
                if let Some(ref input) = ev.input {
                    if let Some(p) = extract_path_from_input(input) {
                        written_paths.push(p);
                    }
                }
            }
        }
    }

    let mut out = Vec::new();
    for ev in events {
        match ev.event_type {
            "user_message" => {
                let Some(ref text) = ev.text else { continue };
                let mut rest = text.as_str();
                while let Some(idx) = rest.find("<skill ") {
                    let after = &rest[idx..];
                    let Some(gt) = after.find('>') else { break };
                    let tag = &after[..=gt];
                    if let Some(name) = extract_skill_attr(tag, "name") {
                        let path = extract_skill_attr(tag, "location");
                        out.push(SkillInvocation {
                            bare_name: bare_skill_name(&name),
                            name,
                            trigger: "explicit",
                            detection: "attached",
                            evidence: Evidence {
                                origin: "native",
                                field: Some("content.<skill>".to_string()),
                                record: None,
                            },
                            arguments: None,
                            path,
                            call_id: None,
                            seq: Some(ev.seq),
                            ts: ev.ts,
                            turn_id: None,
                            status: "unknown",
                            kind: "invocation",
                            references_read: Vec::new(),
                            scripts_run: Vec::new(),
                        });
                    }
                    rest = &after[gt + 1..];
                }
                for (name, args, field) in extract_command_skills_from_text(text) {
                    out.push(SkillInvocation {
                        bare_name: bare_skill_name(&name),
                        name,
                        trigger: "explicit",
                        detection: "command",
                        evidence: Evidence {
                            origin: "native",
                            field: Some(field.to_string()),
                            record: None,
                        },
                        arguments: args,
                        path: None,
                        call_id: None,
                        seq: Some(ev.seq),
                        ts: ev.ts,
                        turn_id: None,
                        status: "unknown",
                        kind: "invocation",
                        references_read: Vec::new(),
                        scripts_run: Vec::new(),
                    });
                }
            }
            "tool_call" => {
                let Some(ref tool_name) = ev.name else {
                    continue;
                };
                let status = ev
                    .id
                    .as_deref()
                    .and_then(|id| results_by_id.get(id).copied())
                    .unwrap_or("unknown");
                let low = tool_name.to_lowercase();
                if low == "skill" || low.ends_with("_skill") {
                    if let Some(ref input) = ev.input {
                        let skill_name = input
                            .get("skill")
                            .or_else(|| input.get("name"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if let Some(name) = skill_name {
                            let args = input
                                .get("args")
                                .or_else(|| input.get("arguments"))
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            out.push(SkillInvocation {
                                bare_name: bare_skill_name(name),
                                name: name.to_string(),
                                trigger: "auto",
                                detection: "skill_tool",
                                evidence: Evidence {
                                    origin: "native",
                                    field: Some("tool_call.name".to_string()),
                                    record: ev.id.clone(),
                                },
                                arguments: args,
                                path: None,
                                call_id: ev.id.clone(),
                                seq: Some(ev.seq),
                                ts: ev.ts,
                                turn_id: None,
                                status,
                                kind: "invocation",
                                references_read: Vec::new(),
                                scripts_run: Vec::new(),
                            });
                        }
                    }
                } else if is_read_kind(tool_name, ev.kind.as_deref()) {
                    if let Some(ref input) = ev.input {
                        if let Some(path_str) = extract_path_from_input(input) {
                            if let Some(name) = extract_skill_md_name(&path_str) {
                                let kind = if is_maintenance_read(&path_str, &written_paths) {
                                    "maintenance_read"
                                } else {
                                    "invocation"
                                };
                                out.push(SkillInvocation {
                                    bare_name: bare_skill_name(&name),
                                    name,
                                    trigger: "auto",
                                    detection: "file_read",
                                    evidence: Evidence {
                                        origin: "inferred",
                                        field: Some("tool_call.input.path".to_string()),
                                        record: ev.id.clone(),
                                    },
                                    arguments: None,
                                    path: Some(path_str),
                                    call_id: ev.id.clone(),
                                    seq: Some(ev.seq),
                                    ts: ev.ts,
                                    turn_id: None,
                                    status,
                                    kind,
                                    references_read: Vec::new(),
                                    scripts_run: Vec::new(),
                                });
                            }
                        }
                    }
                } else if is_shell_kind(tool_name, ev.kind.as_deref()) {
                    if let Some(ref input) = ev.input {
                        if let Some(cmd) = extract_command_from_input(input) {
                            for path_str in extract_skill_md_paths_from_shell(&cmd) {
                                if let Some(name) = extract_skill_md_name(&path_str) {
                                    let kind = if is_maintenance_read(&path_str, &written_paths) {
                                        "maintenance_read"
                                    } else {
                                        "invocation"
                                    };
                                    out.push(SkillInvocation {
                                        bare_name: bare_skill_name(&name),
                                        name,
                                        trigger: "auto",
                                        detection: "file_read",
                                        evidence: Evidence {
                                            origin: "inferred",
                                            field: Some("tool_call.input.command".to_string()),
                                            record: ev.id.clone(),
                                        },
                                        arguments: None,
                                        path: Some(path_str),
                                        call_id: ev.id.clone(),
                                        seq: Some(ev.seq),
                                        ts: ev.ts,
                                        turn_id: None,
                                        status,
                                        kind,
                                        references_read: Vec::new(),
                                        scripts_run: Vec::new(),
                                    });
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // Attach follow-up references_read & scripts_run from subsequent events.
    let followups: Vec<(usize, Option<String>, Option<String>)> = events
        .iter()
        .filter(|ev| ev.event_type == "tool_call")
        .map(|ev| {
            let name = ev.name.as_deref().unwrap_or("");
            let read_path = if is_read_kind(name, ev.kind.as_deref()) {
                ev.input.as_ref().and_then(extract_path_from_input)
            } else {
                None
            };
            let shell_cmd = if is_shell_kind(name, ev.kind.as_deref()) {
                ev.input.as_ref().and_then(extract_command_from_input)
            } else {
                None
            };
            (ev.seq, read_path, shell_cmd)
        })
        .collect();
    attach_followups(&mut out, &followups);
    out
}

fn is_maintenance_read(skill_md_path: &str, written_paths: &[String]) -> bool {
    let trimmed = skill_md_path.trim();
    let dir = skill_dir_from_path(trimmed);
    written_paths.iter().any(|wp| {
        let wt = wp.trim();
        wt == trimmed
            || dir
                .as_deref()
                .is_some_and(|d| wt == d || wt.starts_with(&format!("{d}/")))
    })
}

fn attach_followups(
    invs: &mut [SkillInvocation],
    followups: &[(usize, Option<String>, Option<String>)],
) {
    for inv in invs.iter_mut() {
        let Some(ref skill_path) = inv.path else {
            continue;
        };
        let Some(dir) = skill_dir_from_path(skill_path) else {
            continue;
        };
        let start_seq = inv.seq.unwrap_or(0);
        let dir_prefix = format!("{dir}/");
        let scripts_prefix = format!("{dir}/scripts/");
        for (seq, read_path, shell_cmd) in followups {
            if *seq <= start_seq {
                continue;
            }
            if let Some(ref rp) = read_path {
                if rp.starts_with(&dir_prefix)
                    && rp != skill_path
                    && !rp.starts_with(&scripts_prefix)
                {
                    let rel = rp.strip_prefix(&dir_prefix).unwrap_or(rp).to_string();
                    if !inv.references_read.contains(&rel) {
                        inv.references_read.push(rel);
                    }
                }
            }
            if let Some(ref cmd) = shell_cmd {
                if let Some(pos) = cmd.find(&scripts_prefix) {
                    let after = &cmd[pos + dir_prefix.len()..];
                    let end = after
                        .find(|c: char| {
                            c.is_whitespace() || matches!(c, '"' | '\'' | ';' | '|' | '&' | ')')
                        })
                        .unwrap_or(after.len());
                    let rel = after[..end].to_string();
                    if !rel.is_empty() && !inv.scripts_run.contains(&rel) {
                        inv.scripts_run.push(rel);
                    }
                }
            }
        }
    }
}

/// Extract skills from a serialized `ActivitySnapshot` JSON value (preserving
/// `turn_id` and paired `tool_result` `status`).
pub fn extract_skills_from_activity_json(snap: &Value) -> Vec<SkillInvocation> {
    let Some(events) = snap.get("events").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut results_by_id: HashMap<&str, &'static str> = HashMap::new();
    let mut written_paths: Vec<String> = Vec::new();
    for ev in events {
        match ev.get("type").and_then(Value::as_str) {
            Some("tool_result") => {
                if let Some(cid) = ev.get("call_id").and_then(Value::as_str) {
                    let st = ev
                        .get("result")
                        .and_then(|r| r.get("status"))
                        .and_then(Value::as_str)
                        .or_else(|| ev.get("status").and_then(Value::as_str));
                    results_by_id.insert(cid, normalize_result_status(st));
                }
            }
            Some("tool_call") => {
                let name = ev.get("name").and_then(Value::as_str).unwrap_or("");
                if is_write_or_edit_kind(name, None) {
                    let input = ev.get("raw_input").or_else(|| ev.get("input"));
                    if let Some(p) = input.and_then(extract_path_from_input) {
                        written_paths.push(p);
                    }
                }
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    let mut followups: Vec<(usize, Option<String>, Option<String>)> = Vec::new();

    for ev in events {
        let et = ev.get("type").and_then(Value::as_str).unwrap_or("");
        let seq = ev.get("seq").and_then(Value::as_u64).map(|n| n as usize);
        let ts = ev.get("ts").and_then(Value::as_f64);
        let turn_id = ev
            .get("turn_id")
            .and_then(Value::as_str)
            .map(str::to_string);

        match et {
            "user_message" => {
                let Some(text) = ev.get("text").and_then(Value::as_str) else {
                    continue;
                };
                let mut rest = text;
                while let Some(idx) = rest.find("<skill ") {
                    let after = &rest[idx..];
                    let Some(gt) = after.find('>') else { break };
                    let tag = &after[..=gt];
                    if let Some(name) = extract_skill_attr(tag, "name") {
                        let path = extract_skill_attr(tag, "location");
                        out.push(SkillInvocation {
                            bare_name: bare_skill_name(&name),
                            name,
                            trigger: "explicit",
                            detection: "attached",
                            evidence: Evidence {
                                origin: "native",
                                field: Some("content.<skill>".to_string()),
                                record: None,
                            },
                            arguments: None,
                            path,
                            call_id: None,
                            seq,
                            ts,
                            turn_id: turn_id.clone(),
                            status: "unknown",
                            kind: "invocation",
                            references_read: Vec::new(),
                            scripts_run: Vec::new(),
                        });
                    }
                    rest = &after[gt + 1..];
                }
                // Skip command/mention heuristics on machine/injected messages.
                if let Some(origin) = ev.get("origin").and_then(Value::as_str) {
                    if origin != "human" && origin != "user" {
                        continue;
                    }
                }
                for (name, args, field) in extract_command_skills_from_text(text) {
                    out.push(SkillInvocation {
                        bare_name: bare_skill_name(&name),
                        name,
                        trigger: "explicit",
                        detection: "command",
                        evidence: Evidence {
                            origin: "native",
                            field: Some(field.to_string()),
                            record: None,
                        },
                        arguments: args,
                        path: None,
                        call_id: None,
                        seq,
                        ts,
                        turn_id: turn_id.clone(),
                        status: "unknown",
                        kind: "invocation",
                        references_read: Vec::new(),
                        scripts_run: Vec::new(),
                    });
                }
            }
            "tool_call" => {
                let Some(tool_name) = ev.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let cid = ev
                    .get("call_id")
                    .or_else(|| ev.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let input = ev.get("raw_input").or_else(|| ev.get("input"));
                let status = cid
                    .as_deref()
                    .and_then(|id| results_by_id.get(id).copied())
                    .unwrap_or("unknown");

                if let Some(s) = seq {
                    let rp = if is_read_kind(tool_name, None) {
                        input.and_then(extract_path_from_input)
                    } else {
                        None
                    };
                    let sc = if is_shell_kind(tool_name, None) {
                        input.and_then(extract_command_from_input)
                    } else {
                        None
                    };
                    if rp.is_some() || sc.is_some() {
                        followups.push((s, rp, sc));
                    }
                }

                let low = tool_name.to_lowercase();
                if low == "skill" || low.ends_with("_skill") {
                    if let Some(inp) = input {
                        let skill_name = inp
                            .get("skill")
                            .or_else(|| inp.get("name"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if let Some(name) = skill_name {
                            let args = inp
                                .get("args")
                                .or_else(|| inp.get("arguments"))
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            out.push(SkillInvocation {
                                bare_name: bare_skill_name(name),
                                name: name.to_string(),
                                trigger: "auto",
                                detection: "skill_tool",
                                evidence: Evidence {
                                    origin: "native",
                                    field: Some("tool_call.name".to_string()),
                                    record: cid.clone(),
                                },
                                arguments: args,
                                path: None,
                                call_id: cid,
                                seq,
                                ts,
                                turn_id,
                                status,
                                kind: "invocation",
                                references_read: Vec::new(),
                                scripts_run: Vec::new(),
                            });
                        }
                    }
                } else if is_read_kind(tool_name, None) {
                    if let Some(path_str) = input.and_then(extract_path_from_input) {
                        if let Some(name) = extract_skill_md_name(&path_str) {
                            let kind = if is_maintenance_read(&path_str, &written_paths) {
                                "maintenance_read"
                            } else {
                                "invocation"
                            };
                            out.push(SkillInvocation {
                                bare_name: bare_skill_name(&name),
                                name,
                                trigger: "auto",
                                detection: "file_read",
                                evidence: Evidence {
                                    origin: "inferred",
                                    field: Some("tool_call.input.path".to_string()),
                                    record: cid.clone(),
                                },
                                arguments: None,
                                path: Some(path_str),
                                call_id: cid,
                                seq,
                                ts,
                                turn_id,
                                status,
                                kind,
                                references_read: Vec::new(),
                                scripts_run: Vec::new(),
                            });
                        }
                    }
                } else if is_shell_kind(tool_name, None) {
                    if let Some(cmd) = input.and_then(extract_command_from_input) {
                        for path_str in extract_skill_md_paths_from_shell(&cmd) {
                            if let Some(name) = extract_skill_md_name(&path_str) {
                                let kind = if is_maintenance_read(&path_str, &written_paths) {
                                    "maintenance_read"
                                } else {
                                    "invocation"
                                };
                                out.push(SkillInvocation {
                                    bare_name: bare_skill_name(&name),
                                    name,
                                    trigger: "auto",
                                    detection: "file_read",
                                    evidence: Evidence {
                                        origin: "inferred",
                                        field: Some("tool_call.input.command".to_string()),
                                        record: cid.clone(),
                                    },
                                    arguments: None,
                                    path: Some(path_str),
                                    call_id: cid.clone(),
                                    seq,
                                    ts,
                                    turn_id: turn_id.clone(),
                                    status,
                                    kind,
                                    references_read: Vec::new(),
                                    scripts_run: Vec::new(),
                                });
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    attach_followups(&mut out, &followups);
    out
}

/// Extract natively advertised `available_skills` from Claude (`attachment.type == "skill_listing"`)
/// or Codex (`world_state.host_skills`) JSONL bytes without counting them as invocations.
pub fn extract_available_skills_from_bytes(runtime: &str, bytes: &[u8]) -> Vec<String> {
    let mut skills = BTreeSet::new();
    for line in jsonl::lines(bytes, 0) {
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        match runtime {
            "claude" => {
                if let Some(att) = entry.get("attachment") {
                    if att.get("type").and_then(Value::as_str) == Some("skill_listing") {
                        collect_skill_names_from_value(
                            att.get("skills").or_else(|| att.get("items")),
                            &mut skills,
                        );
                    }
                } else if entry.get("type").and_then(Value::as_str) == Some("attachment")
                    && entry.get("subtype").and_then(Value::as_str) == Some("skill_listing")
                {
                    collect_skill_names_from_value(
                        entry.get("skills").or_else(|| entry.get("content")),
                        &mut skills,
                    );
                }
            }
            "codex" => {
                if let Some(hs) = entry
                    .get("world_state")
                    .and_then(|w| w.get("host_skills"))
                    .or_else(|| {
                        entry
                            .get("payload")
                            .and_then(|p| p.get("world_state"))
                            .and_then(|w| w.get("host_skills"))
                    })
                    .or_else(|| entry.get("payload").and_then(|p| p.get("host_skills")))
                {
                    collect_skill_names_from_value(Some(hs), &mut skills);
                }
            }
            _ => {}
        }
    }
    skills.into_iter().collect()
}

fn collect_skill_names_from_value(val: Option<&Value>, out: &mut BTreeSet<String>) {
    let Some(v) = val else { return };
    if let Some(arr) = v.as_array() {
        for item in arr {
            if let Some(s) = item.as_str() {
                let t = s.trim();
                if !t.is_empty() {
                    out.insert(t.to_string());
                }
            } else if let Some(name) = item.get("name").and_then(Value::as_str) {
                let t = name.trim();
                if !t.is_empty() {
                    out.insert(t.to_string());
                }
            }
        }
    } else if let Some(obj) = v.as_object() {
        if let Some(arr) = obj
            .get("skills")
            .or_else(|| obj.get("items"))
            .and_then(Value::as_array)
        {
            collect_skill_names_from_value(Some(&Value::Array(arr.clone())), out);
        }
    }
}

pub fn summarize_skills(items: &[(String, String, SkillInvocation)]) -> Vec<SkillSummaryRow> {
    struct Acc {
        bare_name: String,
        total: usize,
        explicit_count: usize,
        auto_count: usize,
        unknown_count: usize,
        ok_count: usize,
        error_count: usize,
        maintenance_read_count: usize,
        detections: BTreeMap<String, usize>,
        last_ts: Option<f64>,
        sessions: BTreeSet<String>,
        runtimes: BTreeSet<String>,
    }

    let mut groups: BTreeMap<String, Acc> = BTreeMap::new();
    for (session_key, runtime, inv) in items {
        let group_name = inv
            .name
            .strip_prefix("skill:")
            .unwrap_or(&inv.name)
            .to_string();
        let acc = groups.entry(group_name).or_insert_with(|| Acc {
            bare_name: inv.bare_name.clone(),
            total: 0,
            explicit_count: 0,
            auto_count: 0,
            unknown_count: 0,
            ok_count: 0,
            error_count: 0,
            maintenance_read_count: 0,
            detections: BTreeMap::new(),
            last_ts: None,
            sessions: BTreeSet::new(),
            runtimes: BTreeSet::new(),
        });
        if inv.kind == "maintenance_read" {
            acc.maintenance_read_count += 1;
            continue;
        }
        acc.total += 1;
        match inv.trigger {
            "explicit" => acc.explicit_count += 1,
            "auto" => acc.auto_count += 1,
            _ => acc.unknown_count += 1,
        }
        match inv.status {
            "ok" => acc.ok_count += 1,
            "error" => acc.error_count += 1,
            _ => {}
        }
        *acc.detections.entry(inv.detection.to_string()).or_insert(0) += 1;
        if let Some(ts) = inv.ts {
            acc.last_ts = Some(acc.last_ts.map_or(ts, |c| c.max(ts)));
        }
        acc.sessions.insert(session_key.clone());
        acc.runtimes.insert(runtime.clone());
    }

    let mut rows: Vec<SkillSummaryRow> = groups
        .into_iter()
        .map(|(name, acc)| SkillSummaryRow {
            name,
            bare_name: acc.bare_name,
            total: acc.total,
            explicit_count: acc.explicit_count,
            auto_count: acc.auto_count,
            unknown_count: acc.unknown_count,
            ok_count: acc.ok_count,
            error_count: acc.error_count,
            maintenance_read_count: acc.maintenance_read_count,
            detections: acc.detections,
            last_ts: acc.last_ts,
            session_count: acc.sessions.len(),
            runtimes: acc.runtimes.into_iter().collect(),
        })
        .collect();
    rows.sort_by(|a, b| b.total.cmp(&a.total).then_with(|| a.name.cmp(&b.name)));
    rows
}

pub fn load_session_skills(session: &SessionInfo) -> (Vec<SkillInvocation>, Vec<String>) {
    if session.path.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let invs = match crate::activity::read_activity(
        &session.source,
        &session.id,
        Path::new(&session.path),
    ) {
        Ok(snap) => match serde_json::to_value(snap) {
            Ok(val) => {
                let mut found = extract_skills_from_activity_json(&val);
                // Pi's activity adapter unwraps `<skill name=...>` envelopes before emitting
                // `user_message.text`; backfill attached `<skill>` blocks from the transcript projection.
                if session.source == "pi" {
                    if let Ok(events) = load_event_summary(session) {
                        for ev_inv in extract_skills_from_events(&events) {
                            if ev_inv.detection != "attached" {
                                continue;
                            }
                            let already_present = found.iter().any(|existing| {
                                existing.detection == "attached"
                                    && existing.name == ev_inv.name
                                    && existing.path == ev_inv.path
                                    && existing.ts == ev_inv.ts
                            });
                            if !already_present {
                                found.push(ev_inv);
                            }
                        }
                        found.sort_by_key(|i| i.seq.unwrap_or(usize::MAX));
                    }
                }
                found
            }
            Err(_) => load_event_summary(session)
                .map(|ev| extract_skills_from_events(&ev))
                .unwrap_or_default(),
        },
        Err(_) => load_event_summary(session)
            .map(|ev| extract_skills_from_events(&ev))
            .unwrap_or_default(),
    };
    let available = if matches!(session.source.as_str(), "claude" | "codex") {
        std::fs::read(&session.path)
            .map(|b| extract_available_skills_from_bytes(&session.source, &b))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    (invs, available)
}

#[derive(Debug, Clone)]
pub struct SkillsQuery {
    pub home: PathBuf,
    pub session_ref: Option<String>,
    pub runtime: Option<String>,
    pub trigger: Option<String>,
    pub detail: String,
    pub since: Option<f64>,
    pub until: Option<f64>,
    pub limit: usize,
    pub include_missing_cwd: bool,
}

pub fn run_skills(q: &SkillsQuery) -> Result<serde_json::Value, ApiError> {
    if let Some(ref trig) = q.trigger {
        if !matches!(trig.as_str(), "explicit" | "auto" | "unknown") {
            return Err(ApiError::usage(
                "--trigger must be explicit, auto, or unknown",
            ));
        }
    }
    if !matches!(q.detail.as_str(), "summary" | "invocations") {
        return Err(ApiError::usage("--detail must be summary or invocations"));
    }

    if let Some(ref sref) = q.session_ref {
        let opts = ScanOptions {
            limit: 200,
            include_missing_cwd: q.include_missing_cwd,
            home: q.home.clone(),
        };
        let session = resolve_ref_projected(sref, &opts, false)?;
        let (mut invs, available_skills) = load_session_skills(&session);
        if let Some(ref trig) = q.trigger {
            invs.retain(|i| i.trigger == trig.as_str());
        }
        let state = if invs.is_empty() {
            "empty"
        } else {
            "available"
        };
        let paired: Vec<(String, String, SkillInvocation)> = invs
            .iter()
            .cloned()
            .map(|i| (session.key(), session.source.clone(), i))
            .collect();
        let summary = summarize_skills(&paired);
        let mut payload = serde_json::json!({
            "schema": SKILLS_SCHEMA_ID,
            "state": state,
            "runtime": session.source,
            "session_id": session.id,
            "invocations": invs,
            "summary": summary,
        });
        if !available_skills.is_empty() {
            payload["available_skills"] = serde_json::json!(available_skills);
        }
        return Ok(payload);
    }

    let opts = ScanOptions {
        limit: q.limit.max(1),
        include_missing_cwd: q.include_missing_cwd,
        home: q.home.clone(),
    };
    let sessions: Vec<SessionInfo> = match &q.runtime {
        Some(rt) => {
            let Some(parser) = parser_by_id(rt) else {
                return Err(ApiError::new(
                    "usage_error",
                    format!("unknown runtime: {rt}"),
                    EXIT_USAGE,
                ));
            };
            parser.scan_projected(&opts, false).unwrap_or_default()
        }
        None => registered_parsers()
            .into_iter()
            .flat_map(|p| p.scan_projected(&opts, false).unwrap_or_default())
            .collect(),
    };

    let filtered_sessions: Vec<SessionInfo> = sessions
        .into_iter()
        .filter(|s| {
            if let Some(since) = q.since {
                if s.mtime < since {
                    return false;
                }
            }
            if let Some(until) = q.until {
                if s.mtime > until {
                    return false;
                }
            }
            true
        })
        .collect();

    let mut paired = Vec::new();
    let mut flat_invocations = Vec::new();
    let mut sessions_with_skills = BTreeSet::new();
    let mut all_available: BTreeSet<String> = BTreeSet::new();

    let batches = crate::parsers::map_sessions(&filtered_sessions, |session| {
        let (mut invocations, available) = load_session_skills(session);
        if let Some(ref trigger) = q.trigger {
            invocations.retain(|i| i.trigger == trigger.as_str());
        }
        (invocations, available)
    });
    for (session, (invocations, available)) in filtered_sessions.iter().zip(batches) {
        all_available.extend(available);
        if invocations.is_empty() {
            continue;
        }
        let key = session.key();
        if invocations.iter().any(|i| i.kind == "invocation") {
            sessions_with_skills.insert(key.clone());
        }
        for invocation in invocations {
            if q.detail == "invocations" {
                let mut row = serde_json::to_value(&invocation).unwrap_or_default();
                row["session"] = serde_json::json!(key);
                row["runtime"] = serde_json::json!(session.source);
                flat_invocations.push(row);
            }
            paired.push((key.clone(), session.source.clone(), invocation));
        }
    }

    let summary = summarize_skills(&paired);
    let total_invocations: usize = summary.iter().map(|r| r.total).sum();
    let mut payload = serde_json::json!({
        "schema": SKILLS_SCHEMA_ID,
        "mode": "summary",
        "scanned_sessions": filtered_sessions.len(),
        "sessions_with_skills": sessions_with_skills.len(),
        "total_invocations": total_invocations,
        "summary": summary,
    });
    if !all_available.is_empty() {
        payload["available_skills"] =
            serde_json::json!(all_available.into_iter().collect::<Vec<_>>());
    }
    if q.detail == "invocations" {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(
                "invocations".to_string(),
                serde_json::Value::Array(flat_invocations),
            );
        }
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_command_shell_read_maintenance_followups_and_status() {
        let snap = json!({
            "events": [
                {"seq": 1, "type": "user_message", "origin": "human", "turn_id": "t1", "ts": 10.0, "text": "<command-name>/deploy-check</command-name><command-args>prod</command-args>"},
                {"seq": 2, "type": "user_message", "origin": "human", "turn_id": "t2", "ts": 11.0, "text": "Please apply $code-review here and ignore $HOME"},
                {"seq": 3, "type": "tool_call", "call_id": "c1", "turn_id": "t2", "ts": 12.0, "name": "Bash", "raw_input": {"command": "cat /skills/alpha/SKILL.md"}},
                {"seq": 4, "type": "tool_result", "call_id": "c1", "ts": 12.5, "result": {"status": "ok"}},
                {"seq": 5, "type": "tool_call", "call_id": "c2", "turn_id": "t2", "ts": 13.0, "name": "read_file", "raw_input": {"path": "/skills/alpha/references/guide.md"}},
                {"seq": 6, "type": "tool_call", "call_id": "c3", "turn_id": "t2", "ts": 14.0, "name": "Bash", "raw_input": {"command": "python3 /skills/alpha/scripts/run.py --check"}},
                {"seq": 7, "type": "tool_call", "call_id": "c4", "turn_id": "t2", "ts": 15.0, "name": "read_file", "raw_input": {"path": "/skills/beta/SKILL.md"}},
                {"seq": 8, "type": "tool_result", "call_id": "c4", "ts": 15.1, "result": {"status": "error"}},
                {"seq": 9, "type": "tool_call", "call_id": "c5", "turn_id": "t2", "ts": 16.0, "name": "edit_file", "raw_input": {"path": "/skills/beta/SKILL.md"}}
            ]
        });
        let invs = extract_skills_from_activity_json(&snap);
        let names: Vec<&str> = invs.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["deploy-check", "code-review", "alpha", "beta"]);
        assert_eq!(invs[0].detection, "command");
        assert_eq!(invs[0].arguments.as_deref(), Some("prod"));
        assert_eq!(invs[0].turn_id.as_deref(), Some("t1"));
        assert_eq!(invs[1].detection, "command");
        assert_eq!(invs[2].detection, "file_read");
        assert_eq!(invs[2].status, "ok");
        assert_eq!(invs[2].kind, "invocation");
        assert_eq!(invs[2].references_read, vec!["references/guide.md"]);
        assert_eq!(invs[2].scripts_run, vec!["scripts/run.py"]);
        assert_eq!(invs[3].kind, "maintenance_read");
        assert_eq!(invs[3].status, "error");

        let paired: Vec<_> = invs
            .into_iter()
            .map(|i| ("s1".to_string(), "claude".to_string(), i))
            .collect();
        let summary = summarize_skills(&paired);
        let beta = summary.iter().find(|r| r.name == "beta").unwrap();
        assert_eq!(beta.total, 0);
        assert_eq!(beta.maintenance_read_count, 1);
    }

    #[test]
    fn extracts_available_skills_without_counting_invocations() {
        let claude_bytes = format!(
            "{}\n",
            json!({"attachment":{"type":"skill_listing","skills":[{"name":"s-a"},{"name":"s-b"}]}})
        );
        assert_eq!(
            extract_available_skills_from_bytes("claude", claude_bytes.as_bytes()),
            vec!["s-a", "s-b"]
        );
        let codex_bytes = format!("{}\n", json!({"world_state":{"host_skills":["c-x","c-y"]}}));
        assert_eq!(
            extract_available_skills_from_bytes("codex", codex_bytes.as_bytes()),
            vec!["c-x", "c-y"]
        );
    }

    #[test]
    fn retains_attached_skill_tags_when_origin_is_injected() {
        let snap = json!({
            "events": [
                {"seq": 1, "type": "user_message", "origin": "injected", "ts": 10.0, "text": "<skill name=\"doc-update\" location=\"/skills/doc-update/SKILL.md\">body</skill>\nPlease check $ignored-on-injected"}
            ]
        });
        let invs = extract_skills_from_activity_json(&snap);
        assert_eq!(invs.len(), 1);
        assert_eq!(invs[0].name, "doc-update");
        assert_eq!(invs[0].detection, "attached");
        assert_eq!(invs[0].path.as_deref(), Some("/skills/doc-update/SKILL.md"));
    }
}
