//! Session relation evidence and recursive subagent tree resolution from
//! explicitly located histories.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use crate::jsonl;
use crate::models::SessionInfo;
use crate::parsers::{antigravity as ag, opencode};
use serde::Serialize;
use serde_json::Value;

use crate::{ApiError, EXIT_ERROR};

pub const RELATIONS_SCHEMA: &str = "seshkit.session-relations/v1";
const MAX_RELATION_TREE_DEPTH: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Subagent,
    Continuation,
    Fork,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Parent,
    Child,
    Successor,
}

#[derive(Debug, Clone, Serialize)]
pub struct Relation {
    pub kind: Kind,
    pub direction: Direction,
    pub target: Option<String>,
    pub evidence: Evidence,
}

#[derive(Debug, Clone, Serialize)]
pub struct Evidence {
    pub origin: &'static str,
    pub field: &'static str,
    pub record: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RelationTreeNode {
    pub runtime: String,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub depth: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relation_kind: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<RelationTreeNode>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RelationTree {
    pub schema: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub root: RelationTreeNode,
    pub total_nodes: usize,
    pub max_depth_reached: usize,
    pub truncated: bool,
    pub cycle_detected: bool,
}

impl RelationTree {
    /// Serialize into the flat `relationTree` shape defined by `schemas/session-relations.v1.json`.
    pub fn to_schema_value(&self) -> Value {
        let mut nodes = Vec::new();
        fn flatten(node: &RelationTreeNode, parent: Option<&str>, out: &mut Vec<Value>) {
            let children: Vec<&str> = node.children.iter().map(|c| c.id.as_str()).collect();
            let rel_kind = node.relation_kind.as_deref().unwrap_or("root");
            out.push(serde_json::json!({
                "id": node.id,
                "runtime": node.runtime,
                "depth": node.depth,
                "parent_id": parent,
                "relation_kind": rel_kind,
                "children": children,
                "history_available": node.path.is_some(),
            }));
            for child in &node.children {
                flatten(child, Some(node.id.as_str()), out);
            }
        }
        flatten(&self.root, self.parent_id.as_deref(), &mut nodes);
        serde_json::json!({
            "root_id": self.root.id,
            "runtime": self.root.runtime,
            "max_depth": self.max_depth_reached,
            "truncated": self.truncated,
            "cycle_detected": self.cycle_detected,
            "node_count": nodes.len(),
            "nodes": nodes,
        })
    }
}

fn relation(
    kind: Kind,
    direction: Direction,
    target: Option<&str>,
    field: &'static str,
    record: String,
) -> Relation {
    Relation {
        kind,
        direction,
        target: target
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        evidence: Evidence {
            origin: "native",
            field,
            record,
        },
    }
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

fn extract_claude_subagent_target_from_result(val: Option<&Value>) -> Option<String> {
    let val = val?;
    if let Some(obj) = val.as_object() {
        for key in ["agentId", "sessionId", "childSessionId", "subagentId"] {
            if let Some(s) = obj
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(s.to_owned());
            }
        }
    } else if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
            return extract_claude_subagent_target_from_result(Some(&parsed));
        }
        if let Some(pos) = trimmed.find("agentId:") {
            let rest = trimmed[pos + "agentId:".len()..].trim();
            let id = rest
                .split(|c: char| c.is_whitespace() || matches!(c, ',' | ')' | ']' | '"' | '\''))
                .next()
                .unwrap_or("")
                .trim();
            if !id.is_empty() {
                return Some(id.to_owned());
            }
        }
    } else if let Some(arr) = val.as_array() {
        for item in arr {
            if let Some(found) = extract_claude_subagent_target_from_result(Some(item)) {
                return Some(found);
            }
            if let Some(found) = extract_claude_subagent_target_from_result(item.get("text")) {
                return Some(found);
            }
        }
    }
    None
}

fn discover_claude_sidechain_children(path: &Path) -> Vec<Relation> {
    let mut out = Vec::new();
    let (Some(parent), Some(stem)) = (path.parent(), path.file_stem().and_then(|s| s.to_str()))
    else {
        return out;
    };
    let subagents_dir = parent.join(stem).join("subagents");
    let Ok(entries) = std::fs::read_dir(&subagents_dir) else {
        return out;
    };
    let mut files: Vec<_> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl") && p.is_file())
        .collect();
    files.sort();
    for file_path in files {
        let fname = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_owned();
        let fstem = file_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let mut child_id: Option<String> = None;
        if let Ok(f) = File::open(&file_path) {
            let mut reader = BufReader::new(f);
            let mut line = Vec::new();
            for _ in 0..8 {
                line.clear();
                let Ok(n) = reader.read_until(b'\n', &mut line) else {
                    break;
                };
                if n == 0 {
                    break;
                }
                if let [Some(raw_id)] = jsonl::top_level(&line, [b"agentId"]) {
                    if let Some(s) = raw_id.str().filter(|s| !s.trim().is_empty()) {
                        child_id = Some(s.to_owned());
                        break;
                    }
                }
            }
        }
        let target = child_id.or_else(|| {
            let stripped = fstem.strip_prefix("agent-").unwrap_or(fstem).trim();
            (!stripped.is_empty()).then(|| stripped.to_owned())
        });
        out.push(relation(
            Kind::Subagent,
            Direction::Child,
            target.as_deref(),
            "subagents",
            format!("file:{fname}"),
        ));
    }
    out
}

fn extract_codex_parent_thread_id(payload: &Value) -> Option<String> {
    let subagent = &payload["source"]["subagent"];
    let candidates = [
        subagent["thread_spawn"]["parent_thread_id"].as_str(),
        subagent["parent_thread_id"].as_str(),
        subagent["parent_id"].as_str(),
        payload["parent_thread_id"].as_str(),
    ];
    candidates
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_owned)
}

fn file_relations(runtime: &str, path: &Path) -> Result<Vec<Relation>, ApiError> {
    let file = File::open(path)
        .map_err(|e| ApiError::not_found(format!("cannot open session history: {e}")))?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut relations = Vec::new();
    let mut successor = None;
    let mut line_no = 0;
    let mut has_agent_call = false;
    let mut has_concrete_claude_child = false;
    let mut agent_call_ids: HashSet<String> = HashSet::new();
    loop {
        line.clear();
        let bytes = reader
            .read_until(b'\n', &mut line)
            .map_err(|e| ApiError::not_found(format!("cannot read session history: {e}")))?;
        if bytes == 0 || line.last() != Some(&b'\n') {
            break;
        }
        line_no += 1;
        let [entry_type, custom_type] = jsonl::top_level(&line, [b"type", b"customType"]);
        let entry_type = entry_type.and_then(jsonl::Raw::str);
        let file_record = || format!("line:{line_no}");
        match runtime {
            "pi" if custom_type.and_then(jsonl::Raw::str) == Some("subagents:record") => {
                if let Some(entry) = jsonl::parse(&line) {
                    let record = entry["id"]
                        .as_str()
                        .map(|id| format!("entry:{id}"))
                        .unwrap_or_else(file_record);
                    relations.push(relation(
                        Kind::Subagent,
                        Direction::Child,
                        entry["data"]["id"].as_str(),
                        "customType",
                        record,
                    ));
                }
            }
            "claude" if entry_type == Some("continued-in") => {
                if let Some(entry) = jsonl::parse(&line) {
                    if let Some(id) = entry["continuedInSessionId"]
                        .as_str()
                        .filter(|id| !id.trim().is_empty())
                    {
                        successor = Some(relation(
                            Kind::Continuation,
                            Direction::Successor,
                            Some(id),
                            "continuedInSessionId",
                            file_record(),
                        ));
                    }
                }
            }
            "claude" if entry_type == Some("assistant") => {
                let row = crate::projection::listing_value(&line, "claude_relations");
                if let Some(parts) = row
                    .as_ref()
                    .and_then(|entry| entry["message"]["content"].as_array())
                {
                    for part in parts {
                        if part["type"] == "tool_use" && part["name"] == "Agent" {
                            has_agent_call = true;
                            if let Some(cid) = part["id"].as_str().filter(|s| !s.is_empty()) {
                                agent_call_ids.insert(cid.to_owned());
                            }
                        }
                    }
                }
            }
            "claude" if entry_type == Some("user") && !agent_call_ids.is_empty() => {
                if let Some(entry) = jsonl::parse(&line) {
                    if let Some(parts) = entry["message"]["content"].as_array() {
                        for part in parts {
                            if part["type"] == "tool_result" {
                                if let Some(tid) = part["tool_use_id"].as_str() {
                                    if agent_call_ids.contains(tid) {
                                        if let Some(child_id) =
                                            extract_claude_subagent_target_from_result(
                                                part.get("content"),
                                            )
                                        {
                                            has_concrete_claude_child = true;
                                            relations.push(relation(
                                                Kind::Subagent,
                                                Direction::Child,
                                                Some(&child_id),
                                                "message.content",
                                                file_record(),
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            "codex" if entry_type == Some("session_meta") => {
                if let Some(entry) = jsonl::parse(&line) {
                    let payload = &entry["payload"];
                    let thread_source = payload["thread_source"].as_str();
                    let has_source_subagent = payload["source"].get("subagent").is_some();
                    let field = if thread_source == Some("subagent") {
                        Some("payload.thread_source")
                    } else if has_source_subagent {
                        Some("payload.source.subagent")
                    } else {
                        None
                    };
                    if let Some(field) = field {
                        let parent_id = extract_codex_parent_thread_id(payload);
                        relations.push(relation(
                            Kind::Subagent,
                            Direction::Parent,
                            parent_id.as_deref(),
                            field,
                            file_record(),
                        ));
                    } else if let Some(forked) = payload["forked_from_id"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        relations.push(relation(
                            Kind::Continuation,
                            Direction::Parent,
                            Some(forked),
                            "payload.forked_from_id",
                            file_record(),
                        ));
                    }
                }
                break;
            }
            _ => {}
        }
    }
    if runtime == "claude" {
        let sidechains = discover_claude_sidechain_children(path);
        if !sidechains.is_empty() {
            has_concrete_claude_child = true;
            relations.extend(sidechains);
        }
        if has_agent_call && !has_concrete_claude_child {
            relations.push(relation(
                Kind::Subagent,
                Direction::Child,
                None,
                "message.content",
                "line:1".into(),
            ));
        }
    }
    if let Some(successor) = successor {
        relations.insert(0, successor);
    }
    Ok(relations)
}

fn opencode_relations(id: &str, path: &Path) -> Result<Vec<Relation>, ApiError> {
    let conn = opencode::connect_ro(path).map_err(ApiError::not_found)?;
    let mut relations = Vec::new();
    for table in ["session_v2", "session"] {
        if !opencode::table_exists(&conn, table) {
            continue;
        }
        let has_parent = table_has_column(&conn, table, "parent_id");
        let has_fork = table_has_column(&conn, table, "fork_session_id");
        if has_parent {
            let sql = format!("SELECT parent_id FROM {table} WHERE id = ?1 LIMIT 1");
            if let Ok(Some(pid)) = conn.query_row(&sql, [id], |r| r.get::<_, Option<String>>(0)) {
                if !pid.trim().is_empty() {
                    relations.push(relation(
                        Kind::Subagent,
                        Direction::Parent,
                        Some(&pid),
                        "parent_id",
                        format!("{table}:{id}"),
                    ));
                }
            }
            let child_sql = format!("SELECT id FROM {table} WHERE parent_id = ?1 ORDER BY id");
            if let Ok(mut stmt) = conn.prepare(&child_sql) {
                if let Ok(rows) = stmt.query_map([id], |r| r.get::<_, String>(0)) {
                    for cid in rows.flatten() {
                        if !cid.trim().is_empty() {
                            relations.push(relation(
                                Kind::Subagent,
                                Direction::Child,
                                Some(&cid),
                                "parent_id",
                                format!("{table}:{cid}"),
                            ));
                        }
                    }
                }
            }
        }
        if has_fork {
            let sql = format!("SELECT fork_session_id FROM {table} WHERE id = ?1 LIMIT 1");
            if let Ok(Some(fid)) = conn.query_row(&sql, [id], |r| r.get::<_, Option<String>>(0)) {
                if !fid.trim().is_empty() {
                    relations.push(relation(
                        Kind::Fork,
                        Direction::Parent,
                        Some(&fid),
                        "fork_session_id",
                        format!("{table}:{id}"),
                    ));
                }
            }
            let fork_sql = format!("SELECT id FROM {table} WHERE fork_session_id = ?1 ORDER BY id");
            if let Ok(mut stmt) = conn.prepare(&fork_sql) {
                if let Ok(rows) = stmt.query_map([id], |r| r.get::<_, String>(0)) {
                    for fid in rows.flatten() {
                        if !fid.trim().is_empty() {
                            relations.push(relation(
                                Kind::Fork,
                                Direction::Successor,
                                Some(&fid),
                                "fork_session_id",
                                format!("{table}:{fid}"),
                            ));
                        }
                    }
                }
            }
        }
    }
    Ok(relations)
}

fn extract_uuid_from_text(text: &str) -> Option<String> {
    for tok in text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | ',' | ';' | ':' | '(' | ')' | '[' | ']' | '<' | '>'
            )
    }) {
        let b = tok.as_bytes();
        if b.len() == 36
            && b[8] == b'-'
            && b[13] == b'-'
            && b[18] == b'-'
            && b[23] == b'-'
            && b.iter()
                .enumerate()
                .all(|(i, &ch)| matches!(i, 8 | 13 | 18 | 23) || ch.is_ascii_hexdigit())
        {
            return Some(tok.to_owned());
        }
    }
    None
}

fn antigravity_relations(id: &str, path: &Path) -> Result<Vec<Relation>, ApiError> {
    let mut relations = Vec::new();
    if let Some((_cid, Some(root))) = ag::conv_id_and_root(path) {
        let db = root.join("conversation_summaries.db");
        if db.is_file() {
            if let Ok(conn) = crate::parsers::open_sqlite_ro_low_io(&db, 500) {
                if table_has_column(&conn, "conversation_summaries", "parent_conversation_id") {
                    if let Ok(Some(pid)) = conn.query_row(
                        "SELECT parent_conversation_id FROM conversation_summaries WHERE conversation_id = ?1 LIMIT 1",
                        [id],
                        |r| r.get::<_, Option<String>>(0),
                    ) {
                        if !pid.trim().is_empty() {
                            relations.push(relation(
                                Kind::Subagent,
                                Direction::Parent,
                                Some(&pid),
                                "parent_conversation_id",
                                format!("conversation_summaries:{id}"),
                            ));
                        }
                    }
                    if let Ok(mut stmt) = conn.prepare(
                        "SELECT conversation_id FROM conversation_summaries WHERE parent_conversation_id = ?1 ORDER BY conversation_id",
                    ) {
                        if let Ok(rows) = stmt.query_map([id], |r| r.get::<_, String>(0)) {
                            for cid in rows.flatten() {
                                if !cid.trim().is_empty() {
                                    relations.push(relation(
                                        Kind::Subagent,
                                        Direction::Child,
                                        Some(&cid),
                                        "parent_conversation_id",
                                        format!("conversation_summaries:{cid}"),
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if let Ok(bytes) = std::fs::read(path) {
        let mut pending_subagent_steps: HashSet<i64> = HashSet::new();
        for (idx, line) in bytes.split(|&b| b == b'\n').enumerate() {
            if line.is_empty() {
                continue;
            }
            let Some(entry) = jsonl::parse(line) else {
                continue;
            };
            let line_no = idx + 1;
            let step = entry["step_index"].as_i64();
            if entry["type"].as_str() == Some("PLANNER_RESPONSE") {
                if let Some(calls) = entry["tool_calls"].as_array() {
                    for (c_idx, call) in calls.iter().enumerate() {
                        if call["name"].as_str() == Some("invoke_subagent") {
                            if let Some(s) = step {
                                pending_subagent_steps.insert(s + c_idx as i64 + 1);
                            }
                        }
                    }
                }
            } else if step.is_some_and(|s| pending_subagent_steps.remove(&s))
                || entry["tool_name"].as_str() == Some("invoke_subagent")
            {
                let target = entry["conversation_id"]
                    .as_str()
                    .or_else(|| entry["subagent_id"].as_str())
                    .or_else(|| entry["child_id"].as_str())
                    .map(str::to_owned)
                    .or_else(|| {
                        entry["content"]
                            .as_str()
                            .and_then(|s| extract_uuid_from_text(s))
                    });
                if target.is_some() {
                    relations.push(relation(
                        Kind::Subagent,
                        Direction::Child,
                        target.as_deref(),
                        "invoke_subagent",
                        format!("line:{line_no}"),
                    ));
                }
            }
        }
    }
    Ok(relations)
}

fn cursor_relations(path: &Path) -> Result<Vec<Relation>, ApiError> {
    use rusqlite::{types::ValueRef, OptionalExtension};
    let (dir, store) = crate::parsers::cursor::history_paths(path);
    if !store.is_file() && dir.join("prompt_history.json").is_file() {
        return Ok(Vec::new());
    }
    let conn = crate::parsers::cursor::connect_ro(&store).map_err(ApiError::not_found)?;
    let table = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta')",
            [],
            |r| r.get::<_, bool>(0),
        )
        .map_err(|e| ApiError::not_found(e.to_string()))?;
    if !table {
        return Ok(Vec::new());
    }
    let value = conn
        .query_row("SELECT value FROM meta WHERE key='0'", [], |r| {
            Ok(match r.get_ref(0)? {
                ValueRef::Text(data) | ValueRef::Blob(data) => decode_cursor_meta(data),
                _ => None,
            })
        })
        .optional()
        .map_err(|e| ApiError::not_found(e.to_string()))?
        .flatten();
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let info = &value["subagentInfo"];
    let target = ["rootParentAgentId", "parentAgentId"]
        .into_iter()
        .find_map(|field| {
            info[field]
                .as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
        });
    Ok(target
        .map(|id| {
            relation(
                Kind::Subagent,
                Direction::Parent,
                Some(id),
                "subagentInfo",
                "meta:0".into(),
            )
        })
        .into_iter()
        .collect())
}

fn decode_cursor_meta(data: &[u8]) -> Option<Value> {
    if let Ok(value @ Value::Object(_)) = serde_json::from_slice(data) {
        return Some(value);
    }
    let hex: Vec<_> = data
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let decoded = hex
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            Some(((pair[0] as char).to_digit(16)? * 16 + (pair[1] as char).to_digit(16)?) as u8)
        })
        .collect::<Option<Vec<_>>>()?;
    jsonl::parse(&decoded)
}

/// Read one hop of native history relations, without discovery or guessed links.
pub fn read_relations(runtime: &str, id: &str, path: &str) -> Result<Vec<Relation>, ApiError> {
    if id.trim().is_empty() {
        return Err(ApiError::usage(
            "relations require a full native session ID",
        ));
    }
    let mut relations = match runtime {
        "pi" | "claude" | "codex" => file_relations(runtime, Path::new(path))?,
        "opencode" => opencode_relations(id, Path::new(path))?,
        "antigravity" => antigravity_relations(id, Path::new(path))?,
        "cursor" => cursor_relations(Path::new(path))?,
        _ => {
            return Err(ApiError::new(
                "unsupported",
                format!("session relations are not available for {runtime}"),
                EXIT_ERROR,
            ))
        }
    };
    let mut seen = HashSet::new();
    relations.retain(|r| match &r.target {
        Some(target) => target != id && seen.insert((r.evidence.field, target.clone())),
        None => true,
    });
    Ok(relations)
}

fn infer_child_path(runtime: &str, parent_path: &str, child_id: &str) -> Option<String> {
    let parent = Path::new(parent_path);
    match runtime {
        "opencode" => parent.is_file().then(|| parent_path.to_owned()),
        "claude" => {
            let dir = parent.parent()?;
            let stem = parent.file_stem()?.to_str()?;
            let subagents = dir.join(stem).join("subagents");
            for name in [
                format!("agent-{child_id}.jsonl"),
                format!("{child_id}.jsonl"),
            ] {
                let candidate = subagents.join(name);
                if candidate.is_file() {
                    return Some(candidate.to_string_lossy().into_owned());
                }
            }
            None
        }
        "antigravity" => {
            let Some((_cid, Some(root))) = ag::conv_id_and_root(parent) else {
                return None;
            };
            let logs = root
                .join("brain")
                .join(child_id)
                .join(".system_generated")
                .join("logs");
            for name in ["transcript_full.jsonl", "transcript.jsonl"] {
                let candidate = logs.join(name);
                if candidate.is_file() {
                    return Some(candidate.to_string_lossy().into_owned());
                }
            }
            None
        }
        _ => None,
    }
}

/// Recursively resolve parent/child relation links into a cycle-safe tree
/// capped at depth 8 so callers can aggregate main + subagent sessions cleanly.
pub fn resolve_relation_tree(
    runtime: &str,
    root_id: &str,
    root_path: &str,
    all_sessions: &[SessionInfo],
) -> RelationTree {
    let by_rt_id: HashMap<(&str, &str), &SessionInfo> = all_sessions
        .iter()
        .map(|s| ((s.source.as_str(), s.id.as_str()), s))
        .collect();
    let by_id: HashMap<&str, &SessionInfo> =
        all_sessions.iter().map(|s| (s.id.as_str(), s)).collect();

    let mut visited: HashSet<String> = HashSet::new();
    let mut total_nodes = 0usize;
    let mut max_depth_reached = 0usize;
    let mut truncated = false;
    let mut cycle_detected = false;
    let mut parent_id: Option<String> = None;

    #[allow(clippy::too_many_arguments)]
    fn build(
        runtime: &str,
        id: &str,
        path_opt: Option<String>,
        depth: usize,
        relation_kind: Option<String>,
        by_rt_id: &HashMap<(&str, &str), &SessionInfo>,
        by_id: &HashMap<&str, &SessionInfo>,
        visited: &mut HashSet<String>,
        total_nodes: &mut usize,
        max_depth_reached: &mut usize,
        truncated: &mut bool,
        cycle_detected: &mut bool,
        root_parent: &mut Option<String>,
    ) -> RelationTreeNode {
        visited.insert(id.to_owned());
        *total_nodes += 1;
        if depth > *max_depth_reached {
            *max_depth_reached = depth;
        }
        let mut children = Vec::new();
        if let Some(ref p) = path_opt {
            if let Ok(rels) = read_relations(runtime, id, p) {
                if depth == 0 {
                    *root_parent = rels
                        .iter()
                        .find(|r| r.direction == Direction::Parent)
                        .and_then(|r| r.target.clone());
                }
                for rel in rels {
                    if rel.direction != Direction::Child {
                        continue;
                    }
                    let Some(child_id) = rel.target else {
                        continue;
                    };
                    if visited.contains(&child_id) {
                        *cycle_detected = true;
                        continue;
                    }
                    if depth >= MAX_RELATION_TREE_DEPTH {
                        *truncated = true;
                        continue;
                    }
                    let child_session = by_rt_id
                        .get(&(runtime, child_id.as_str()))
                        .or_else(|| by_id.get(child_id.as_str()))
                        .copied();
                    let child_rt = child_session.map(|s| s.source.as_str()).unwrap_or(runtime);
                    let child_path = child_session
                        .map(|s| s.path.clone())
                        .or_else(|| infer_child_path(runtime, p, &child_id));
                    let kind_str = match rel.kind {
                        Kind::Subagent => "subagent",
                        Kind::Continuation => "continuation",
                        Kind::Fork => "fork",
                    }
                    .to_owned();
                    let node = build(
                        child_rt,
                        &child_id,
                        child_path,
                        depth + 1,
                        Some(kind_str),
                        by_rt_id,
                        by_id,
                        visited,
                        total_nodes,
                        max_depth_reached,
                        truncated,
                        cycle_detected,
                        root_parent,
                    );
                    children.push(node);
                }
            }
        }
        RelationTreeNode {
            runtime: runtime.to_owned(),
            id: id.to_owned(),
            path: path_opt,
            depth,
            relation_kind,
            children,
        }
    }

    let root = build(
        runtime,
        root_id,
        (!root_path.trim().is_empty()).then(|| root_path.to_owned()),
        0,
        None,
        &by_rt_id,
        &by_id,
        &mut visited,
        &mut total_nodes,
        &mut max_depth_reached,
        &mut truncated,
        &mut cycle_detected,
        &mut parent_id,
    );

    RelationTree {
        schema: RELATIONS_SCHEMA,
        parent_id,
        root,
        total_nodes,
        max_depth_reached,
        truncated,
        cycle_detected,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "seshkit-relation-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cursor_reads_current_parent_from_the_wal_and_handles_hex_meta() {
        let dir = tmp_dir("cursor");
        let db = dir.join("store.db");
        let writer = rusqlite::Connection::open(&db).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE meta(key TEXT, value BLOB);").unwrap();
        let content = br#"{"subagentInfo":{"rootParentAgentId":"root","parentAgentId":"parent"}}"#;
        let hex: String = content.iter().map(|b| format!("{b:02x}")).collect();
        writer
            .execute("INSERT INTO meta VALUES('0',?1)", [hex.as_bytes()])
            .unwrap();
        let output = read_relations("cursor", "child", db.to_str().unwrap()).unwrap();
        assert_eq!(output.len(), 1);
        let output = serde_json::to_value(&output[0]).unwrap();
        assert_eq!(output["direction"], "parent");
        assert_eq!(output["target"], "root");
        assert_eq!(output["evidence"]["field"], "subagentInfo");
        drop(writer);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn opencode_relations_and_recursive_tree_resolve_parent_child_and_cycles() {
        let dir = tmp_dir("oc-tree");
        let db = dir.join("opencode.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, fork_session_id TEXT);
             INSERT INTO session_v2 VALUES ('root', NULL, NULL);
             INSERT INTO session_v2 VALUES ('child_a', 'root', NULL);
             INSERT INTO session_v2 VALUES ('grand_a', 'child_a', NULL);
             INSERT INTO session_v2 VALUES ('fork_1', NULL, 'root');",
        )
        .unwrap();
        drop(conn);

        let root_rels = read_relations("opencode", "root", db.to_str().unwrap()).unwrap();
        assert!(root_rels
            .iter()
            .any(|r| r.direction == Direction::Child && r.target.as_deref() == Some("child_a")));
        assert!(root_rels.iter().any(|r| r.kind == Kind::Fork
            && r.direction == Direction::Successor
            && r.target.as_deref() == Some("fork_1")));
        assert_eq!(serde_json::to_value(Kind::Fork).unwrap(), "fork");

        let child_rels = read_relations("opencode", "child_a", db.to_str().unwrap()).unwrap();
        assert!(child_rels
            .iter()
            .any(|r| r.direction == Direction::Parent && r.target.as_deref() == Some("root")));

        let tree = resolve_relation_tree("opencode", "root", db.to_str().unwrap(), &[]);
        assert_eq!(tree.total_nodes, 3);
        assert_eq!(tree.max_depth_reached, 2);
        assert!(!tree.cycle_detected);
        assert!(!tree.truncated);
        assert_eq!(tree.root.children[0].id, "child_a");
        assert_eq!(tree.root.children[0].children[0].id, "grand_a");
        let schema_tree = tree.to_schema_value();
        assert_eq!(schema_tree["root_id"], "root");
        assert_eq!(schema_tree["node_count"], 3);
        assert_eq!(schema_tree["nodes"][0]["relation_kind"], "root");
        assert_eq!(schema_tree["nodes"][1]["parent_id"], "root");

        // Verify cycle detection when a child points back to root as child.
        let c2 = rusqlite::Connection::open(&db).unwrap();
        c2.execute(
            "UPDATE session_v2 SET parent_id='grand_a' WHERE id='root'",
            [],
        )
        .unwrap();
        drop(c2);
        let cycle_tree = resolve_relation_tree("opencode", "root", db.to_str().unwrap(), &[]);
        assert!(cycle_tree.cycle_detected);
        assert_eq!(cycle_tree.total_nodes, 3);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn claude_sidechain_codex_parent_and_antigravity_relations() {
        let dir = tmp_dir("multi");
        // Claude sidechain directory discovery.
        let claude_main = dir.join("sess-main.jsonl");
        let sub_dir = dir.join("sess-main").join("subagents");
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::write(
            &claude_main,
            serde_json::json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"tu1","name":"Agent","input":{}}]}}).to_string() + "\n",
        )
        .unwrap();
        std::fs::write(
            sub_dir.join("agent-sub123.jsonl"),
            serde_json::json!({"type":"user","agentId":"sub123","message":{"content":"hi"}})
                .to_string()
                + "\n",
        )
        .unwrap();
        let claude_rels =
            read_relations("claude", "sess-main", claude_main.to_str().unwrap()).unwrap();
        assert!(claude_rels
            .iter()
            .any(|r| r.direction == Direction::Child && r.target.as_deref() == Some("sub123")));

        // Codex parent thread ID extraction.
        let codex_file = dir.join("rollout.jsonl");
        std::fs::write(
            &codex_file,
            serde_json::json!({"type":"session_meta","payload":{"id":"cx-child","source":{"subagent":{"thread_spawn":{"parent_thread_id":"cx-parent"}}}}}).to_string() + "\n",
        )
        .unwrap();
        let codex_rels = read_relations("codex", "cx-child", codex_file.to_str().unwrap()).unwrap();
        assert_eq!(codex_rels.len(), 1);
        assert_eq!(codex_rels[0].direction, Direction::Parent);
        assert_eq!(codex_rels[0].target.as_deref(), Some("cx-parent"));

        // Antigravity companion summary DB + invoke_subagent transcript fallback.
        let ag_root = dir.join("ag");
        let ag_logs = ag_root
            .join("brain")
            .join("ag-main")
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&ag_logs).unwrap();
        let ag_db = ag_root.join("conversation_summaries.db");
        let aconn = rusqlite::Connection::open(&ag_db).unwrap();
        aconn
            .execute_batch(
                "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, parent_conversation_id TEXT);
                 INSERT INTO conversation_summaries VALUES ('ag-main', NULL);
                 INSERT INTO conversation_summaries VALUES ('ag-child-1', 'ag-main');",
            )
            .unwrap();
        drop(aconn);
        let ag_tx = ag_logs.join("transcript_full.jsonl");
        std::fs::write(
            &ag_tx,
            serde_json::json!({"step_index":1,"type":"PLANNER_RESPONSE","tool_calls":[{"name":"invoke_subagent"}]}).to_string()
                + "\n"
                + &serde_json::json!({"step_index":2,"type":"GENERIC","content":"created subagent 11111111-2222-3333-4444-555555555555"}).to_string()
                + "\n",
        )
        .unwrap();
        let ag_rels = read_relations("antigravity", "ag-main", ag_tx.to_str().unwrap()).unwrap();
        assert!(ag_rels
            .iter()
            .any(|r| r.direction == Direction::Child && r.target.as_deref() == Some("ag-child-1")));
        assert!(ag_rels.iter().any(|r| r.direction == Direction::Child
            && r.target.as_deref() == Some("11111111-2222-3333-4444-555555555555")));

        let _ = std::fs::remove_dir_all(dir);
    }
}
