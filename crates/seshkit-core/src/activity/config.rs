//! Read-only session configuration fingerprint extraction across runtimes.
//! Captures native version, branch, context window, policy/mode settings,
//! available skills, MCP server names, and native diff/cost-state rollups.

use std::collections::BTreeSet;
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use crate::jsonl;
use crate::parsers::{antigravity as ag, cursor, opencode};

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct SessionConfigFingerprint {
    pub runtime: String,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_policy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox_policy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub available_skills: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_lines_added: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_lines_removed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_files_changed: Option<u64>,
}

fn non_empty_str(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn u64_val(val: Option<&Value>) -> Option<u64> {
    val.and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
            .or_else(|| {
                v.as_f64()
                    .filter(|f| f.is_finite() && *f >= 0.0)
                    .map(|f| f as u64)
            })
    })
}

fn collect_names(val: Option<&Value>, out: &mut BTreeSet<String>) {
    let Some(val) = val else {
        return;
    };
    match val {
        Value::Array(items) => {
            for item in items {
                if let Some(s) = non_empty_str(Some(item)) {
                    out.insert(s);
                } else if let Some(obj) = item.as_object() {
                    for key in ["name", "id", "skill", "server", "serverName"] {
                        if let Some(s) = non_empty_str(obj.get(key)) {
                            out.insert(s);
                            break;
                        }
                    }
                }
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                if !k.trim().is_empty() && !matches!(v, Value::Bool(false) | Value::Null) {
                    out.insert(k.trim().to_owned());
                }
            }
        }
        Value::String(text) => {
            for line in text.lines() {
                let t = line.trim();
                if let Some(rest) = t.strip_prefix("## ") {
                    let name = rest.trim();
                    if !name.is_empty() && name.len() <= 128 && !name.contains(' ') {
                        out.insert(name.to_owned());
                    }
                } else if let Some(rest) = t.strip_prefix("- ") {
                    let name = rest
                        .split([':', ' '])
                        .next()
                        .unwrap_or("")
                        .trim()
                        .trim_matches('`');
                    if !name.is_empty()
                        && name.len() <= 80
                        && name
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                    {
                        out.insert(name.to_owned());
                    }
                }
            }
        }
        _ => {}
    }
}

fn read_claude_config(path: &Path, fp: &mut SessionConfigFingerprint) {
    let Ok(bytes) = std::fs::read(path) else {
        return;
    };
    let mut skills = BTreeSet::new();
    let mut mcp = BTreeSet::new();
    for line in jsonl::lines(&bytes, 0) {
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        if !entry.is_object() {
            continue;
        }
        if fp.runtime_version.is_none() {
            fp.runtime_version = non_empty_str(entry.get("version"));
        }
        if let Some(branch) = non_empty_str(entry.get("gitBranch")) {
            fp.git_branch = Some(branch);
        }
        if let Some(mode) = non_empty_str(entry.get("permissionMode")) {
            fp.permission_mode = Some(mode);
        }
        match entry["type"].as_str() {
            Some("permission-mode") => {
                if let Some(mode) = non_empty_str(entry.get("permissionMode"))
                    .or_else(|| non_empty_str(entry.get("mode")))
                {
                    fp.permission_mode = Some(mode);
                }
            }
            Some("attachment") => {
                let att = &entry["attachment"];
                match att["type"].as_str() {
                    Some("skill_listing") => {
                        collect_names(att.get("skills"), &mut skills);
                        if skills.is_empty() {
                            collect_names(
                                att.get("content").or_else(|| att.get("text")),
                                &mut skills,
                            );
                        }
                    }
                    Some("mcp_instructions_delta") => {
                        for key in ["addedNames", "serverNames", "servers", "mcpServers"] {
                            collect_names(att.get(key), &mut mcp);
                        }
                        if let Some(blocks) = att["addedBlocks"].as_array() {
                            for block in blocks {
                                if let Some(s) = non_empty_str(block.get("serverName"))
                                    .or_else(|| non_empty_str(block.get("name")))
                                {
                                    mcp.insert(s);
                                }
                            }
                        }
                        if mcp.is_empty() {
                            collect_names(att.get("content").or_else(|| att.get("text")), &mut mcp);
                        }
                    }
                    _ => {}
                }
            }
            Some("cost-state") => {
                if let Some(v) = u64_val(
                    entry
                        .get("totalLinesAdded")
                        .or_else(|| entry.get("linesAdded")),
                ) {
                    fp.native_lines_added = Some(v);
                }
                if let Some(v) = u64_val(
                    entry
                        .get("totalLinesRemoved")
                        .or_else(|| entry.get("linesRemoved")),
                ) {
                    fp.native_lines_removed = Some(v);
                }
                if let Some(v) = u64_val(
                    entry
                        .get("totalFilesChanged")
                        .or_else(|| entry.get("filesChanged")),
                ) {
                    fp.native_files_changed = Some(v);
                }
            }
            _ => {}
        }
    }
    fp.available_skills = skills.into_iter().collect();
    fp.mcp_servers = mcp.into_iter().collect();
}

fn sandbox_policy_label(val: Option<&Value>) -> Option<String> {
    let val = val?;
    if let Some(s) = non_empty_str(Some(val)) {
        return Some(s);
    }
    non_empty_str(val.get("type")).or_else(|| non_empty_str(val.get("mode")))
}

fn read_codex_config(path: &Path, fp: &mut SessionConfigFingerprint) {
    let Ok(bytes) = std::fs::read(path) else {
        return;
    };
    let mut skills = BTreeSet::new();
    let mut mcp = BTreeSet::new();
    for line in jsonl::lines(&bytes, 0) {
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        let payload = &entry["payload"];
        match entry["type"].as_str() {
            Some("session_meta") => {
                if fp.runtime_version.is_none() {
                    fp.runtime_version = non_empty_str(payload.get("cli_version"));
                }
                if fp.git_branch.is_none() {
                    fp.git_branch = non_empty_str(payload["git"].get("branch"));
                }
                if fp.context_window.is_none() {
                    fp.context_window = u64_val(payload.get("context_window"));
                }
                if fp.approval_policy.is_none() {
                    fp.approval_policy = non_empty_str(payload.get("approval_policy"));
                }
                if fp.sandbox_policy.is_none() {
                    fp.sandbox_policy = sandbox_policy_label(payload.get("sandbox_policy"));
                }
                collect_names(payload.get("host_skills"), &mut skills);
                collect_names(payload["world_state"].get("host_skills"), &mut skills);
                collect_names(payload.get("mcp_servers"), &mut mcp);
            }
            Some("turn_context") => {
                if let Some(ap) = non_empty_str(payload.get("approval_policy")) {
                    fp.approval_policy = Some(ap);
                }
                if let Some(sp) = sandbox_policy_label(payload.get("sandbox_policy")) {
                    fp.sandbox_policy = Some(sp);
                }
                if let Some(cw) = u64_val(payload.get("context_window")) {
                    fp.context_window = Some(cw);
                }
                collect_names(payload["world_state"].get("host_skills"), &mut skills);
                collect_names(payload.get("host_skills"), &mut skills);
                collect_names(payload.get("mcp_servers"), &mut mcp);
            }
            Some("world_state") => {
                collect_names(
                    payload
                        .get("host_skills")
                        .or_else(|| entry.get("host_skills")),
                    &mut skills,
                );
                collect_names(
                    payload
                        .get("mcp_servers")
                        .or_else(|| entry.get("mcp_servers")),
                    &mut mcp,
                );
            }
            Some("event_msg") if payload["type"].as_str() == Some("token_count") => {
                if let Some(cw) = u64_val(payload["info"].get("model_context_window"))
                    .or_else(|| u64_val(payload.get("model_context_window")))
                {
                    fp.context_window = Some(cw);
                }
            }
            _ => {}
        }
    }
    fp.available_skills = skills.into_iter().collect();
    fp.mcp_servers = mcp.into_iter().collect();
}

fn table_has_column(conn: &rusqlite::Connection, table: &str, column: &str) -> bool {
    let sql = format!("PRAGMA table_info({table})");
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return false;
    };
    let Ok(mut rows) = stmt.query([]) else {
        return false;
    };
    while let Ok(Some(row)) = rows.next() {
        if row.get::<_, String>(1).ok().as_deref() == Some(column) {
            return true;
        }
    }
    false
}

fn read_opencode_table_config(
    conn: &rusqlite::Connection,
    table: &str,
    id: &str,
    fp: &mut SessionConfigFingerprint,
) {
    if !opencode::table_exists(conn, table) {
        return;
    }
    let has_version = table_has_column(conn, table, "version");
    let has_add = table_has_column(conn, table, "summary_additions");
    let has_del = table_has_column(conn, table, "summary_deletions");
    let has_files = table_has_column(conn, table, "summary_files");
    let has_perm = table_has_column(conn, table, "permission");
    let mut cols = vec!["id"];
    if has_version {
        cols.push("version");
    }
    if has_add {
        cols.push("summary_additions");
    }
    if has_del {
        cols.push("summary_deletions");
    }
    if has_files {
        cols.push("summary_files");
    }
    if has_perm {
        cols.push("permission");
    }
    if cols.len() == 1 {
        return;
    }
    let sql = format!(
        "SELECT {} FROM {table} WHERE id = ?1 LIMIT 1",
        cols.join(", ")
    );
    let _ = conn.query_row(&sql, [id], |row| {
        let mut idx = 1usize;
        if has_version {
            if fp.runtime_version.is_none() {
                fp.runtime_version = row
                    .get::<_, Option<String>>(idx)
                    .ok()
                    .flatten()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
            }
            idx += 1;
        }
        if has_add {
            if fp.native_lines_added.is_none() {
                fp.native_lines_added = row
                    .get::<_, Option<i64>>(idx)
                    .ok()
                    .flatten()
                    .and_then(|n| u64::try_from(n).ok());
            }
            idx += 1;
        }
        if has_del {
            if fp.native_lines_removed.is_none() {
                fp.native_lines_removed = row
                    .get::<_, Option<i64>>(idx)
                    .ok()
                    .flatten()
                    .and_then(|n| u64::try_from(n).ok());
            }
            idx += 1;
        }
        if has_files {
            if fp.native_files_changed.is_none() {
                fp.native_files_changed = row
                    .get::<_, Option<i64>>(idx)
                    .ok()
                    .flatten()
                    .and_then(|n| u64::try_from(n).ok());
            }
            idx += 1;
        }
        if has_perm && fp.permission_mode.is_none() {
            let raw = row.get::<_, Option<String>>(idx).ok().flatten();
            fp.permission_mode = raw
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty() && s != "null");
        }
        Ok(())
    });
}

fn read_opencode_config(id: &str, path: &Path, fp: &mut SessionConfigFingerprint) {
    let Ok(conn) = opencode::connect_ro(path) else {
        return;
    };
    read_opencode_table_config(&conn, "session_v2", id, fp);
    read_opencode_table_config(&conn, "session", id, fp);
}

fn read_pi_config(path: &Path, fp: &mut SessionConfigFingerprint) {
    let Ok(bytes) = std::fs::read(path) else {
        return;
    };
    for line in jsonl::lines(&bytes, 0) {
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        if fp.runtime_version.is_none() && entry["type"].as_str() == Some("session") {
            fp.runtime_version = entry
                .get("version")
                .and_then(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .or_else(|| v.as_u64().map(|n| n.to_string()))
                })
                .filter(|s| !s.trim().is_empty());
        }
        if let Some(branch) = non_empty_str(entry.get("gitBranch")) {
            fp.git_branch = Some(branch);
        }
        if let Some(mode) = non_empty_str(entry.get("permissionMode")) {
            fp.permission_mode = Some(mode);
        }
    }
}

fn read_antigravity_config(id: &str, path: &Path, fp: &mut SessionConfigFingerprint) {
    if let Ok(bytes) = std::fs::read(path) {
        for line in jsonl::lines(&bytes, 0) {
            let Some(entry) = jsonl::parse(line) else {
                continue;
            };
            if fp.runtime_version.is_none() {
                fp.runtime_version = non_empty_str(entry.get("version"));
            }
            if fp.git_branch.is_none() {
                fp.git_branch = non_empty_str(entry.get("git_branch"))
                    .or_else(|| non_empty_str(entry.get("gitBranch")));
            }
            if fp.context_window.is_none() {
                fp.context_window = u64_val(entry.get("context_window"));
            }
        }
    }
    if let Some((_cid, Some(root))) = ag::conv_id_and_root(path) {
        let db = root.join("conversation_summaries.db");
        if db.is_file() {
            if let Ok(conn) = crate::parsers::open_sqlite_ro_low_io(&db, 500) {
                if table_has_column(&conn, "conversation_summaries", "git_branch")
                    && fp.git_branch.is_none()
                {
                    fp.git_branch = conn
                        .query_row(
                            "SELECT git_branch FROM conversation_summaries WHERE conversation_id=?1 LIMIT 1",
                            [id],
                            |r| r.get::<_, Option<String>>(0),
                        )
                        .ok()
                        .flatten()
                        .filter(|s| !s.trim().is_empty());
                }
            }
        }
    }
}

fn read_cursor_config(path: &Path, fp: &mut SessionConfigFingerprint) {
    let (_dir, store) = cursor::history_paths(path);
    if !store.is_file() {
        return;
    }
    let Ok(conn) = cursor::connect_ro(&store) else {
        return;
    };
    let has_meta = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta')",
            [],
            |r| r.get::<_, bool>(0),
        )
        .unwrap_or(false);
    if !has_meta {
        return;
    }
    let raw: Option<Vec<u8>> = conn
        .query_row("SELECT value FROM meta WHERE key='0'", [], |r| {
            use rusqlite::types::ValueRef;
            Ok(match r.get_ref(0)? {
                ValueRef::Text(b) | ValueRef::Blob(b) => Some(b.to_vec()),
                _ => None,
            })
        })
        .ok()
        .flatten();
    let Some(raw) = raw else {
        return;
    };
    let parsed = serde_json::from_slice::<Value>(&raw).ok();
    if let Some(meta) = parsed {
        fp.runtime_version = non_empty_str(meta.get("version"));
        fp.permission_mode =
            non_empty_str(meta.get("permissionMode")).or_else(|| non_empty_str(meta.get("mode")));
        fp.git_branch =
            non_empty_str(meta.get("gitBranch")).or_else(|| non_empty_str(meta.get("branch")));
    }
}

/// Extract read-only native session configuration metadata without failing on
/// missing files or older schema versions.
pub fn read_session_config(runtime: &str, id: &str, path: &Path) -> SessionConfigFingerprint {
    let mut fp = SessionConfigFingerprint {
        runtime: runtime.to_owned(),
        id: id.to_owned(),
        ..SessionConfigFingerprint::default()
    };
    match runtime {
        "claude" => read_claude_config(path, &mut fp),
        "codex" => read_codex_config(path, &mut fp),
        "opencode" => read_opencode_config(id, path, &mut fp),
        "pi" => read_pi_config(path, &mut fp),
        "antigravity" => read_antigravity_config(id, path, &mut fp),
        "cursor" => read_cursor_config(path, &mut fp),
        _ => {}
    }
    fp
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claude_and_codex_config_extract_skills_mcp_and_diff_rollups() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("seshkit-cfg-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let claude_path = dir.join("claude.jsonl");
        let claude_rows = [
            json!({"type":"permission-mode","permissionMode":"bypassPermissions","version":"2.1.5","gitBranch":"main"}),
            json!({"type":"attachment","attachment":{"type":"skill_listing","skills":[{"name":"audit"},{"name":"scan"}]}}),
            json!({"type":"attachment","attachment":{"type":"mcp_instructions_delta","addedNames":["github","db-tools"]}}),
            json!({"type":"cost-state","totalLinesAdded":42,"totalLinesRemoved":7,"totalFilesChanged":3}),
        ];
        std::fs::write(
            &claude_path,
            claude_rows
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();
        let cfp = read_session_config("claude", "cl-1", &claude_path);
        assert_eq!(cfp.runtime_version.as_deref(), Some("2.1.5"));
        assert_eq!(cfp.git_branch.as_deref(), Some("main"));
        assert_eq!(cfp.permission_mode.as_deref(), Some("bypassPermissions"));
        assert_eq!(cfp.available_skills, vec!["audit", "scan"]);
        assert_eq!(cfp.mcp_servers, vec!["db-tools", "github"]);
        assert_eq!(cfp.native_lines_added, Some(42));
        assert_eq!(cfp.native_lines_removed, Some(7));
        assert_eq!(cfp.native_files_changed, Some(3));

        let codex_path = dir.join("codex.jsonl");
        let codex_rows = [
            json!({"type":"session_meta","payload":{"cli_version":"0.45.0","git":{"branch":"feat/eval"},"context_window":200000}}),
            json!({"type":"turn_context","payload":{"approval_policy":"on-request","sandbox_policy":{"type":"workspace-write"},"world_state":{"host_skills":["verify","deploy"]}}}),
            json!({"type":"event_msg","payload":{"type":"token_count","info":{"model_context_window":256000}}}),
        ];
        std::fs::write(
            &codex_path,
            codex_rows
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();
        let xfp = read_session_config("codex", "cx-1", &codex_path);
        assert_eq!(xfp.runtime_version.as_deref(), Some("0.45.0"));
        assert_eq!(xfp.git_branch.as_deref(), Some("feat/eval"));
        assert_eq!(xfp.approval_policy.as_deref(), Some("on-request"));
        assert_eq!(xfp.sandbox_policy.as_deref(), Some("workspace-write"));
        assert_eq!(xfp.context_window, Some(256000));
        assert_eq!(xfp.available_skills, vec!["deploy", "verify"]);

        let oc_db = dir.join("opencode.db");
        let conn = rusqlite::Connection::open(&oc_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, version TEXT, summary_additions INTEGER, summary_deletions INTEGER, summary_files INTEGER, permission TEXT);
             INSERT INTO session_v2 VALUES ('ses_1', '2.4.1', 15, 4, 2, 'auto');",
        )
        .unwrap();
        drop(conn);
        let ofp = read_session_config("opencode", "ses_1", &oc_db);
        assert_eq!(ofp.runtime_version.as_deref(), Some("2.4.1"));
        assert_eq!(ofp.native_lines_added, Some(15));
        assert_eq!(ofp.native_lines_removed, Some(4));
        assert_eq!(ofp.native_files_changed, Some(2));
        assert_eq!(ofp.permission_mode.as_deref(), Some("auto"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
