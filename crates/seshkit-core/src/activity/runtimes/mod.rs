//! Runtime-specific `seshkit.activity/v1` snapshot adapters for Claude, Pi,
//! Antigravity, OpenCode, and Cursor.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::Path;

use crate::jsonl;
use rusqlite::{types::ValueRef, Connection};
use serde_json::Value;

use super::{
    classify_error_kind, finish_snapshot, label, line_evidence, read_committed_jsonl, unreadable,
    ActivityEvent, ActivitySnapshot, EventError, Evidence, Interaction, NativeError, Outcome,
    ToolResultOutcome, Turn, Usage,
};
use crate::parsers::parse_json_timestamp;
use crate::ApiError;

fn rec_evidence(origin: &'static str, record: String, field: &'static str) -> Evidence {
    Evidence {
        origin,
        record: Some(record),
        field,
    }
}

fn unknown_evidence(field: &'static str) -> Evidence {
    Evidence {
        origin: "unknown",
        record: None,
        field,
    }
}

fn decode_tool_input(raw: Option<&Value>) -> Option<Value> {
    let raw = raw.filter(|v| !v.is_null())?;
    Some(
        raw.as_str()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| raw.clone()),
    )
}

fn model_name(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "<synthetic>")
        .map(str::to_owned)
}

fn u64_opt(val: Option<&Value>) -> Option<u64> {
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

fn non_empty_usage(
    model: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    evidence: Evidence,
) -> Option<Usage> {
    if model.is_none()
        && input_tokens.is_none()
        && output_tokens.is_none()
        && cache_read_tokens.is_none()
        && cache_write_tokens.is_none()
    {
        return None;
    }
    Some(Usage {
        model,
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        evidence,
    })
}

#[derive(Default)]
struct OpenTurn {
    turn_index: usize,
    has_user: bool,
    has_clean_assistant_reply: bool,
    has_assistant_activity: bool,
    open_calls: HashSet<String>,
    unkeyed_calls: usize,
    pending_questions: HashMap<String, usize>,
    native_terminal: Option<Outcome>,
    last_stop_reason: Option<String>,
}

/// Shared user-delimited turn builder for runtimes without native turn envelopes.
struct SpanActivity {
    allow_inferred_tail_completion: bool,
    events: Vec<ActivityEvent>,
    turns: Vec<Turn>,
    current: Option<OpenTurn>,
}

impl SpanActivity {
    fn new(allow_inferred_tail_completion: bool) -> Self {
        Self {
            allow_inferred_tail_completion,
            events: Vec::new(),
            turns: Vec::new(),
            current: None,
        }
    }

    fn close_superseded_turn(&mut self) {
        let Some(open) = self.current.take() else {
            return;
        };
        let end_seq = self.turns[open.turn_index].end_seq;
        let last_record = self
            .events
            .get(end_seq.saturating_sub(1))
            .and_then(|e| e.evidence.record.clone());
        let outcome = if let Some(mut term) = open.native_terminal {
            if term.status == "completed" && (!open.open_calls.is_empty() || open.unkeyed_calls > 0)
            {
                Outcome {
                    status: "unknown",
                    evidence: unknown_evidence("unmatched_tool_call"),
                    stop_reason: term.stop_reason.take(),
                    error: None,
                }
            } else if term.status == "in_progress" {
                Outcome {
                    status: "unknown",
                    evidence: unknown_evidence("superseded"),
                    stop_reason: term.stop_reason.take(),
                    error: None,
                }
            } else {
                term
            }
        } else if open.has_assistant_activity
            && open.open_calls.is_empty()
            && open.unkeyed_calls == 0
        {
            Outcome {
                status: "completed",
                evidence: Evidence {
                    origin: "inferred",
                    record: last_record,
                    field: "turn_boundary",
                },
                stop_reason: open.last_stop_reason,
                error: None,
            }
        } else {
            Outcome {
                status: "unknown",
                evidence: unknown_evidence("superseded"),
                stop_reason: open.last_stop_reason,
                error: None,
            }
        };
        self.turns[open.turn_index].outcome = outcome;
    }

    fn ensure_open_turn(
        &mut self,
        seq: usize,
        evidence: Evidence,
        has_user: bool,
    ) -> &mut OpenTurn {
        if self.current.is_none() {
            let idx = self.turns.len();
            self.turns.push(Turn {
                turn_id: None,
                start_seq: seq,
                end_seq: seq,
                outcome: Outcome {
                    status: "in_progress",
                    evidence,
                    stop_reason: None,
                    error: None,
                },
            });
            self.current = Some(OpenTurn {
                turn_index: idx,
                has_user,
                ..OpenTurn::default()
            });
        }
        self.current.as_mut().unwrap()
    }

    fn push_human_user(
        &mut self,
        ts: Option<f64>,
        message_id: Option<String>,
        text: String,
        evidence: Evidence,
    ) {
        if text.trim().is_empty() {
            return;
        }
        if self.current.is_some() {
            self.close_superseded_turn();
        }
        let seq = self.events.len() + 1;
        let mut ev = ActivityEvent::base(seq, "user_message", ts, evidence.clone());
        ev.message_id = message_id;
        ev.origin = Some("human");
        ev.text = Some(text);
        self.events.push(ev);
        let turn_idx = {
            let open = self.ensure_open_turn(seq, evidence, true);
            open.has_user = true;
            open.turn_index
        };
        self.turns[turn_idx].end_seq = seq;
    }

    fn push_event(&mut self, mut ev: ActivityEvent, is_question_call: bool) -> usize {
        let seq = self.events.len() + 1;
        ev.seq = seq;
        let ev_evidence = ev.evidence.clone();
        if is_question_call {
            ev.interaction = Some(Interaction {
                purpose: "question",
                resolution: "pending",
                request_id: ev.call_id.clone(),
                evidence: ev_evidence.clone(),
            });
        }
        let kind = ev.kind;
        let has_error = ev.error.is_some();
        let call_id = ev.call_id.clone();
        let stop_reason = ev.stop_reason.clone();
        let result_status = ev.result.as_ref().map(|r| r.status);
        let has_nonempty_output = ev
            .raw_output
            .as_ref()
            .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()));

        self.events.push(ev);
        let (turn_idx, resolved_question) =
            {
                let open = self.ensure_open_turn(seq, ev_evidence, false);
                if let Some(sr) = stop_reason {
                    open.last_stop_reason = Some(sr);
                }
                let mut q_resolved = None;
                match kind {
                    "assistant_message" => {
                        open.has_assistant_activity = true;
                        if !has_error {
                            open.has_clean_assistant_reply = true;
                            if open
                                .native_terminal
                                .as_ref()
                                .is_some_and(|t| matches!(t.status, "failed" | "interrupted"))
                            {
                                open.native_terminal = None;
                            }
                        }
                    }
                    "thinking" => {
                        open.has_assistant_activity = true;
                    }
                    "tool_call" => {
                        open.has_assistant_activity = true;
                        if open.native_terminal.as_ref().is_some_and(|t| {
                            matches!(t.status, "failed" | "interrupted" | "completed")
                        }) {
                            open.native_terminal = None;
                        }
                        if let Some(cid) = call_id {
                            open.open_calls.insert(cid.clone());
                            if is_question_call {
                                open.pending_questions.insert(cid, seq - 1);
                            }
                        } else {
                            open.unkeyed_calls += 1;
                        }
                    }
                    "tool_result" => {
                        open.has_assistant_activity = true;
                        q_resolved = if let Some(cid) = call_id.as_deref() {
                            open.open_calls.remove(cid);
                            open.pending_questions.remove(cid)
                        } else {
                            if open.unkeyed_calls > 0 {
                                open.unkeyed_calls -= 1;
                            }
                            None
                        };
                    }
                    _ => {}
                }
                (open.turn_index, q_resolved)
            };
        if let Some(q_idx) = resolved_question {
            let answered = match result_status {
                Some("ok") => true,
                Some("error") => false,
                _ => has_nonempty_output,
            };
            if let Some(inter) = self.events[q_idx].interaction.as_mut() {
                inter.resolution = if answered { "answered" } else { "unknown" };
            }
        }
        self.turns[turn_idx].end_seq = seq;
        seq - 1
    }

    fn set_native_terminal(&mut self, outcome: Outcome) {
        if let Some(open) = self.current.as_mut() {
            if outcome.stop_reason.is_some() {
                open.last_stop_reason = outcome.stop_reason.clone();
            }
            open.native_terminal = Some(outcome);
        }
    }

    fn push_lifecycle_terminal(
        &mut self,
        ts: Option<f64>,
        outcome: Outcome,
        error: Option<EventError>,
    ) {
        let seq = self.events.len() + 1;
        let ev_evidence = outcome.evidence.clone();
        let mut ev = ActivityEvent::base(seq, "turn_end", ts, ev_evidence.clone());
        ev.stop_reason = outcome.stop_reason.clone();
        ev.terminal = Some(outcome.clone());
        ev.error = error;
        self.events.push(ev);
        let turn_idx = self.ensure_open_turn(seq, ev_evidence, false).turn_index;
        self.turns[turn_idx].end_seq = seq;
        self.set_native_terminal(outcome);
    }

    fn finish(mut self) -> (Vec<ActivityEvent>, Vec<Turn>) {
        if let Some(open) = self.current.take() {
            let end_seq = self.turns[open.turn_index].end_seq;
            let last_ev = self.events.get(end_seq.saturating_sub(1));
            let last_record = last_ev.and_then(|e| e.evidence.record.clone());
            let last_is_clean_assistant =
                last_ev.is_some_and(|e| e.kind == "assistant_message" && e.error.is_none());

            let outcome = if !open.pending_questions.is_empty() {
                let q_ev = open
                    .pending_questions
                    .values()
                    .copied()
                    .max()
                    .and_then(|i| self.events.get(i));
                Outcome {
                    status: "awaiting_input",
                    evidence: q_ev
                        .map(|e| e.evidence.clone())
                        .unwrap_or_else(|| unknown_evidence("interaction")),
                    stop_reason: open.last_stop_reason,
                    error: None,
                }
            } else if let Some(mut term) = open.native_terminal {
                if term.status == "completed"
                    && (!open.open_calls.is_empty() || open.unkeyed_calls > 0)
                {
                    Outcome {
                        status: "unknown",
                        evidence: unknown_evidence("unmatched_tool_call"),
                        stop_reason: term.stop_reason.take(),
                        error: None,
                    }
                } else {
                    term
                }
            } else if !open.has_assistant_activity {
                Outcome {
                    status: "in_progress",
                    evidence: Evidence {
                        origin: "inferred",
                        record: last_record,
                        field: "tail_role",
                    },
                    stop_reason: open.last_stop_reason,
                    error: None,
                }
            } else if !open.open_calls.is_empty() || open.unkeyed_calls > 0 {
                Outcome {
                    status: "unknown",
                    evidence: unknown_evidence("unmatched_tool_call"),
                    stop_reason: open.last_stop_reason,
                    error: None,
                }
            } else if self.allow_inferred_tail_completion && last_is_clean_assistant {
                Outcome {
                    status: "completed",
                    evidence: Evidence {
                        origin: "inferred",
                        record: last_record,
                        field: "turn_tail",
                    },
                    stop_reason: open.last_stop_reason,
                    error: None,
                }
            } else {
                Outcome {
                    status: "in_progress",
                    evidence: Evidence {
                        origin: "inferred",
                        record: last_record,
                        field: "turn_tail",
                    },
                    stop_reason: open.last_stop_reason,
                    error: None,
                }
            };
            self.turns[open.turn_index].outcome = outcome;
        }
        (self.events, self.turns)
    }
}

// ---------------------------------------------------------------------------
// Claude
// ---------------------------------------------------------------------------


mod antigravity;
mod claude;
mod cursor;
mod opencode;
mod pi;

#[cfg(test)]
mod tests;

pub(super) use antigravity::read_antigravity;
pub(super) use claude::read_claude;
pub(super) use cursor::read_cursor;
pub(super) use opencode::read_opencode;
pub(super) use pi::read_pi;
