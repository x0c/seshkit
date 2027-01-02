//! Codex JSONL activity snapshot reducer.

use std::collections::HashMap;

use serde_json::Value;

use crate::parsers::codex;
use crate::transcript::TranscriptEvent;

use super::classify::{
    classify_error_kind, classify_user_origin, is_permission_denial_text, label, line_evidence,
    MediaInfo,
};
use super::{ActivityEvent, EventError, Interaction, Outcome, Turn};

fn codex_message_phase(entry: &Value, end: Option<&'static str>) -> Option<&'static str> {
    let payload = &entry["payload"];
    let raw = match (entry["type"].as_str(), payload["type"].as_str()) {
        (Some("response_item"), Some("message")) => payload.get("phase").and_then(Value::as_str),
        (Some("event_msg"), Some("item_completed")) => payload
            .get("item")
            .and_then(|item| item.get("phase"))
            .and_then(Value::as_str),
        (Some("event_msg"), Some("task_complete")) if end == Some("completed") => {
            return Some("final_answer");
        }
        _ => None,
    };
    match raw {
        Some("commentary") => Some("commentary"),
        Some("final_answer") => Some("final_answer"),
        _ => None,
    }
}

fn codex_media_from_entry(entry: &Value) -> MediaInfo {
    let mut media = MediaInfo::default();
    if let Some(arr) = entry["payload"]["content"].as_array() {
        for block in arr {
            match block["type"].as_str() {
                Some("input_image" | "image_url" | "image") => {
                    let mime = block["image_url"]
                        .as_str()
                        .or_else(|| block["url"].as_str())
                        .and_then(|u| {
                            u.strip_prefix("data:")
                                .and_then(|r| r.split(';').next())
                                .filter(|m| !m.is_empty())
                        })
                        .unwrap_or("image");
                    media.add_type(mime);
                }
                Some("input_file" | "file") => {
                    media.add_type(label(&block["mime_type"]).unwrap_or("document"));
                }
                _ => {}
            }
        }
    }
    media
}

#[derive(Default)]
pub(super) struct CodexActivity {
    pub(super) events: Vec<ActivityEvent>,
    pub(super) turns: Vec<Turn>,
    active: Option<usize>,
    pending_questions: HashMap<String, usize>,
    current_model: Option<String>,
    current_effort: Option<String>,
}

impl CodexActivity {
    fn start(&mut self, id: Option<&str>, outcome: Outcome) {
        let start = self.events.len() + 1;
        self.turns.push(Turn {
            turn_id: id.map(str::to_owned),
            start_seq: start,
            end_seq: start - 1,
            outcome,
            model: self.current_model.clone(),
            reasoning_effort: self.current_effort.clone(),
            output_chars: None,
            thinking_chars: None,
        });
        self.active = Some(self.turns.len() - 1);
        self.pending_questions.clear();
    }

    pub(super) fn row(&mut self, line: usize, entry: &Value, events: Vec<TranscriptEvent>) -> bool {
        let payload = &entry["payload"];
        let entry_type = entry["type"].as_str().unwrap_or("");
        let payload_type = payload["type"].as_str().unwrap_or("");

        // Track configured model & reasoning effort from Codex turn_context.
        if entry_type == "turn_context" {
            if let Some(m) = label(&payload["model"])
                .or_else(|| label(&payload["collaboration_mode"]["settings"]["model"]))
            {
                self.current_model = Some(m.to_owned());
            }
            if let Some(eff) = label(&payload["effort"])
                .or_else(|| label(&payload["reasoning_effort"]))
                .or_else(|| label(&payload["collaboration_mode"]["settings"]["reasoning_effort"]))
            {
                self.current_effort = Some(eff.to_owned());
            }
            if let Some(i) = self.active {
                if self.current_model.is_some() {
                    self.turns[i].model = self.current_model.clone();
                }
                if self.current_effort.is_some() {
                    self.turns[i].reasoning_effort = self.current_effort.clone();
                }
            }
            return false;
        }

        // First-class compaction event for Codex compacted markers.
        if entry_type == "compacted" || matches!(payload_type, "compacted" | "context_compacted") {
            let seq = self.events.len() + 1;
            let mut ev = ActivityEvent::base(
                seq,
                "compaction",
                crate::parsers::parse_json_timestamp(entry.get("timestamp")),
                line_evidence("native", line, "payload.type"),
            );
            ev.turn_id = self
                .active
                .and_then(|i| self.turns[i].turn_id.clone())
                .or_else(|| label(&payload["turn_id"]).map(str::to_owned));
            ev.model = self.current_model.clone();
            ev.reasoning_effort = self.current_effort.clone();
            ev.text = label(&payload["message"])
                .or_else(|| label(&payload["summary"]))
                .or_else(|| label(&entry["message"]))
                .map(str::to_owned);
            let mut meta = serde_json::Map::new();
            if let Some(trigger) = payload.get("trigger") {
                meta.insert("trigger".into(), trigger.clone());
            }
            if let Some(arr) = payload["replacement_history"].as_array() {
                meta.insert("replacement_history_len".into(), arr.len().into());
            }
            if !meta.is_empty() {
                ev.raw_input = Some(Value::Object(meta));
            }
            ev.turn_link = Some(if self.active.is_some() {
                "attached"
            } else {
                "unassigned"
            });
            self.events.push(ev);
            if let Some(i) = self.active {
                self.turns[i].end_seq = self.events.len();
            }
            return false;
        }

        let id = label(&payload["turn_id"]);
        let start = codex::turn::is_start(entry);
        let end = codex::turn::terminal_kind(entry);
        let user_origins: Vec<&'static str> = events
            .iter()
            .filter(|e| e.event_type == "user_message")
            .map(|e| classify_user_origin(e.text.as_deref().unwrap_or(""), None))
            .collect();
        let is_human = user_origins.contains(&"human");
        let is_any_user = !user_origins.is_empty();
        if start {
            let outcome = Outcome::in_progress("native", line, "payload.type");
            if let Some(active) = self.active.filter(|&i| {
                let t = &self.turns[i];
                t.outcome.status == "in_progress"
                    && ((t.turn_id.is_none() && t.outcome.evidence.origin == "inferred")
                        || (id.is_some() && t.turn_id.as_deref() == id))
            }) {
                self.turns[active].turn_id = id.map(str::to_owned);
                self.turns[active].outcome = outcome;
            } else {
                self.start(id, outcome);
            }
        } else if (is_human || (is_any_user && self.active.is_none()))
            && self.active.is_none_or(|i| {
                let t = &self.turns[i];
                t.outcome.status != "in_progress"
                    || t.turn_id.as_deref().zip(id).is_some_and(|(a, b)| a != b)
            })
        {
            self.start(id, Outcome::in_progress("inferred", line, "user_message"));
        }

        let active = self.active.filter(|&i| {
            let t = &self.turns[i];
            if !matches!(t.outcome.status, "in_progress" | "awaiting_input") {
                return false;
            }
            let bound = t.turn_id.as_deref();
            if end.is_some() {
                return bound == id;
            }
            bound.zip(id).is_none_or(|(a, b)| a == b)
        });
        let turn_id = active
            .and_then(|i| self.turns[i].turn_id.clone())
            .or_else(|| id.map(str::to_owned));
        let native_message_id = (entry["type"] == "response_item" && payload["type"] == "message")
            .then(|| label(&payload["id"]))
            .flatten();
        if start {
            self.lifecycle(
                line,
                entry,
                turn_id.clone(),
                "turn_start",
                None,
                None,
                active.is_some(),
            );
        }
        let terminal_outcome = end.map(|status| Outcome::terminal(status, payload, line));
        let terminal_event_error = terminal_outcome.as_ref().and_then(|out| {
            let err = out.error.as_ref()?;
            let msg = err.message.clone().or_else(|| err.code.clone())?;
            let kind = if out.status == "interrupted" {
                "user_interrupt"
            } else {
                classify_error_kind(err.code.as_deref(), &msg)
            };
            Some(EventError {
                kind,
                message: msg,
                code: err.code.clone(),
                evidence: line_evidence("native", line, "payload"),
            })
        });

        let visible = end.is_none() || (end == Some("completed") && active.is_some());
        let phase = codex_message_phase(entry, end);
        let mut attached_error_to_text = false;
        let native_media = codex_media_from_entry(entry);
        let mut user_idx = 0usize;
        if visible {
            for atom in events {
                let seq = self.events.len() + 1;
                let call_id = atom.call_id.or(atom.id);
                let mut ev = ActivityEvent::base(
                    seq,
                    atom.event_type,
                    atom.ts,
                    line_evidence("native", line, "payload"),
                );
                ev.turn_id = turn_id.clone();
                ev.message_id = native_message_id.map(str::to_owned);
                ev.model = self.current_model.clone();
                ev.reasoning_effort = self.current_effort.clone();
                if atom.event_type == "user_message" {
                    ev.origin = Some(user_origins.get(user_idx).copied().unwrap_or("unknown"));
                    user_idx += 1;
                }
                if ev.kind == "assistant_message" {
                    ev.phase = phase;
                }
                ev.text = atom.text;
                if let Some(ref txt) = ev.text {
                    let chars = txt.chars().count();
                    if ev.kind == "assistant_message" {
                        ev.output_chars = Some(chars);
                        if let Some(i) = active {
                            self.turns[i].output_chars =
                                Some(self.turns[i].output_chars.unwrap_or(0) + chars);
                        }
                    } else if ev.kind == "thinking" {
                        ev.thinking_chars = Some(chars);
                        if let Some(i) = active {
                            self.turns[i].thinking_chars =
                                Some(self.turns[i].thinking_chars.unwrap_or(0) + chars);
                        }
                    }
                }
                ev.name = atom.name;
                ev.call_id = call_id.clone();
                ev.raw_input = atom.input;
                ev.raw_output = atom.output;
                ev.turn_link = Some(if active.is_some() {
                    "attached"
                } else {
                    "unassigned"
                });

                if ev.kind == "user_message" {
                    let mut media = native_media.clone();
                    if let Some(ref txt) = ev.text {
                        media.merge_text_paths(txt);
                    }
                    media.apply_to(&mut ev);
                } else if matches!(ev.kind, "tool_call" | "tool_result") {
                    let mut media = MediaInfo::default();
                    if let Some(ref v) = ev.raw_input {
                        media.merge_value_paths(v);
                    }
                    if let Some(ref v) = ev.raw_output {
                        media.merge_value_paths(v);
                    }
                    media.apply_to(&mut ev);
                }

                if ev.kind == "tool_call"
                    && matches!(
                        ev.name.as_deref(),
                        Some("request_user_input" | "request_user_input_async")
                    )
                {
                    let is_sync = ev.name.as_deref() == Some("request_user_input");
                    ev.interaction = Some(Interaction {
                        purpose: "question",
                        resolution: "pending",
                        request_id: call_id.clone(),
                        evidence: line_evidence("native", line, "payload.name"),
                    });
                    if is_sync {
                        if let Some(cid) = call_id {
                            self.pending_questions.insert(cid, seq - 1);
                        }
                    }
                } else if ev.kind == "tool_result" {
                    if let Some(cid) = call_id.as_deref() {
                        if let Some(q_idx) = self.pending_questions.remove(cid) {
                            let answered = ev
                                .raw_output
                                .as_ref()
                                .and_then(|v| {
                                    v.as_str()
                                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                                        .or_else(|| Some(v.clone()))
                                })
                                .is_some_and(|v| v.get("answers").is_some());
                            if let Some(inter) = self.events[q_idx].interaction.as_mut() {
                                inter.resolution = if answered { "answered" } else { "unknown" };
                            }
                        }
                    }
                    let out_str = ev
                        .raw_output
                        .as_ref()
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if !out_str.is_empty() && is_permission_denial_text(out_str) {
                        ev.interaction = Some(Interaction {
                            purpose: "permission",
                            resolution: "denied",
                            request_id: call_id.clone(),
                            evidence: line_evidence("native", line, "payload.output"),
                        });
                    }
                }
                if ev.kind == "assistant_message"
                    && terminal_event_error.is_some()
                    && active.is_some()
                {
                    ev.error = terminal_event_error.clone();
                    attached_error_to_text = true;
                }
                self.events.push(ev);
            }
        }
        if let Some(outcome) = terminal_outcome {
            let lifecycle_err = (!attached_error_to_text && active.is_some())
                .then(|| terminal_event_error.clone())
                .flatten();
            self.lifecycle(
                line,
                entry,
                turn_id,
                "turn_end",
                Some(outcome.clone()),
                lifecycle_err,
                active.is_some(),
            );
            if let Some(i) = active {
                self.turns[i].outcome = outcome;
                self.active = None;
                self.pending_questions.clear();
            }
        }
        if let Some(i) = active {
            self.turns[i].end_seq = self.events.len();
            if self.active == Some(i) {
                if !self.pending_questions.is_empty() {
                    self.turns[i].outcome.status = "awaiting_input";
                    self.turns[i].outcome.evidence = line_evidence("native", line, "payload.name");
                } else if self.turns[i].outcome.status == "awaiting_input" {
                    self.turns[i].outcome.status = "in_progress";
                }
            }
        }
        visible
    }

    #[allow(clippy::too_many_arguments)]
    fn lifecycle(
        &mut self,
        line: usize,
        entry: &Value,
        turn_id: Option<String>,
        kind: &'static str,
        terminal: Option<Outcome>,
        error: Option<EventError>,
        attached: bool,
    ) {
        let mut ev = ActivityEvent::base(
            self.events.len() + 1,
            kind,
            crate::parsers::parse_json_timestamp(entry.get("timestamp")),
            line_evidence("native", line, "payload.type"),
        );
        ev.turn_id = turn_id;
        ev.model = self.current_model.clone();
        ev.reasoning_effort = self.current_effort.clone();
        ev.terminal = terminal;
        ev.error = error;
        ev.turn_link = Some(if attached { "attached" } else { "unassigned" });
        self.events.push(ev);
    }
}
