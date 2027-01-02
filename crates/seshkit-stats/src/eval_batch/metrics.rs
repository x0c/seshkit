//! Deterministic per-session evaluation metrics: intervention windows,
//! trajectory health diagnostics, and tail integrity / evidence ladder.

use std::collections::{BTreeMap, BTreeSet};

use crate::collisions::normalize_absolute_path;

use super::extract::{
    args_hash, canonical_tool_kind, event_token_sum, extract_command_text, extract_file_path,
    is_clean_human_turn, is_edit_kind, is_error_result, is_ok_result, is_verification_command,
    is_verify_tool_call, is_visual_or_ui_check, median_usize, ms_diff,
};
use super::*;

/// Compute adjacent pre/post-intervention windows for every real human turn `k >= 2`.
pub fn compute_intervention_windows(events: &[EvalEvent], cwd: &str) -> InterventionSummary {
    let raw_user_turns = events.iter().filter(|e| e.kind == "user_message").count();
    let human_positions: Vec<usize> = events
        .iter()
        .enumerate()
        .filter(|(_, e)| is_clean_human_turn(e))
        .map(|(i, _)| i)
        .collect();
    let clean_human_turns = human_positions.len();
    let filtered_non_human_turns = raw_user_turns.saturating_sub(clean_human_turns);
    let media_attached_human_turns = human_positions
        .iter()
        .filter(|&&idx| {
            let e = &events[idx];
            e.media_count.unwrap_or(0) > 0 || !e.media_types.is_empty()
        })
        .count();

    let first_ts = events.iter().find_map(|e| e.ts.filter(|t| t.is_finite()));
    let mut windows = Vec::new();

    for h_idx in 1..human_positions.len() {
        let cur_pos = human_positions[h_idx];
        let prev_pos = human_positions[h_idx - 1];
        let next_pos = human_positions
            .get(h_idx + 1)
            .copied()
            .unwrap_or(events.len());
        let cur = &events[cur_pos];
        let prev = &events[prev_pos];

        let mut tool_calls_before = 0usize;
        let mut edited_paths: BTreeSet<String> = BTreeSet::new();
        let mut unnamed_edits = 0usize;
        let mut errors_before = 0usize;
        let mut tokens_sum = 0i64;
        let mut saw_tokens = false;
        let mut unrecovered_error_open = false;

        for ev in &events[..cur_pos] {
            if let Some(t) = event_token_sum(ev) {
                tokens_sum += t;
                saw_tokens = true;
            }
            if ev.kind == "tool_call" {
                tool_calls_before += 1;
                let canonical = canonical_tool_kind(ev.name.as_deref().unwrap_or(""));
                if is_edit_kind(canonical) {
                    if let Some(raw_path) = extract_file_path(ev.raw_input.as_ref()) {
                        let norm = normalize_absolute_path(&raw_path, cwd).unwrap_or(raw_path);
                        edited_paths.insert(norm);
                    } else {
                        unnamed_edits += 1;
                    }
                }
            } else if is_error_result(ev) {
                errors_before += 1;
                unrecovered_error_open = true;
            } else if is_ok_result(ev) {
                unrecovered_error_open = false;
            }
        }

        let mut tool_calls_since_prev_turn = 0usize;
        let mut errors_since_prev_turn = 0usize;
        for ev in &events[(prev_pos + 1)..cur_pos] {
            if ev.kind == "tool_call" {
                tool_calls_since_prev_turn += 1;
            } else if is_error_result(ev) {
                errors_since_prev_turn += 1;
            }
        }

        let mut first_action_ts: Option<f64> = None;
        let mut edited_files_after = false;
        let mut tool_calls_after = 0usize;
        let mut saw_ok_after = false;
        for ev in &events[(cur_pos + 1)..next_pos] {
            if first_action_ts.is_none()
                && matches!(ev.kind.as_str(), "tool_call" | "assistant_message")
            {
                first_action_ts = ev.ts.filter(|t| t.is_finite());
            }
            if ev.kind == "tool_call" {
                tool_calls_after += 1;
                let canonical = canonical_tool_kind(ev.name.as_deref().unwrap_or(""));
                if is_edit_kind(canonical) {
                    edited_files_after = true;
                }
            } else if is_ok_result(ev) {
                saw_ok_after = true;
            }
        }

        let edited_file_count_before = edited_paths.len() + unnamed_edits;
        windows.push(InterventionWindow {
            turn_index: h_idx + 1,
            seq: cur.seq,
            ts: cur.ts,
            prev_human_seq: prev.seq,
            prev_human_ts: prev.ts,
            pre: PreInterventionWindow {
                elapsed_since_start_ms: ms_diff(first_ts, cur.ts),
                elapsed_since_prev_turn_ms: ms_diff(prev.ts, cur.ts),
                tool_calls_before,
                edited_files_before: edited_file_count_before > 0,
                edited_file_count_before,
                errors_before,
                tokens_before: saw_tokens.then_some(tokens_sum),
                tool_calls_since_prev_turn,
                errors_since_prev_turn,
            },
            post: PostInterventionWindow {
                time_to_first_action_ms: ms_diff(cur.ts, first_action_ts),
                edited_files_after,
                tool_calls_after,
                recovered_previous_error: (unrecovered_error_open || errors_since_prev_turn > 0)
                    && saw_ok_after,
                further_human_interventions_remaining: human_positions.len() - 1 - h_idx,
            },
        });
    }

    InterventionSummary {
        raw_user_turns,
        clean_human_turns,
        filtered_non_human_turns,
        media_attached_human_turns,
        windows,
    }
}

/// Compute deterministic trajectory health diagnostics for one session.
pub fn compute_trajectory_health(events: &[EvalEvent]) -> TrajectoryHealth {
    let mut prev_sig: Option<(String, String)> = None;
    let mut cur_streak = 0usize;
    let mut max_identical_tool_streak = 0usize;
    let mut seen_sigs: BTreeSet<(String, String)> = BTreeSet::new();
    let mut identical_repeat_calls = 0usize;

    let mut cur_err_streak = 0usize;
    let mut max_consecutive_tool_errors = 0usize;
    let mut result_ordinal = 0usize;
    let mut open_error_ordinals: Vec<usize> = Vec::new();
    let mut recovery_distances: Vec<usize> = Vec::new();

    let mut explore = 0usize;
    let mut implement = 0usize;
    let mut verify = 0usize;
    let mut other = 0usize;

    let mut saw_verify = false;
    let mut post_verification_edits = 0usize;
    let mut last_edit_idx: Option<usize> = None;
    let mut last_shell_or_verify_idx: Option<usize> = None;

    let mut entered_implement = false;
    let mut post_impl_explore_run = 0usize;
    let mut backtracking_count = 0usize;

    for (idx, ev) in events.iter().enumerate() {
        if ev.kind == "tool_call" {
            let name = ev.name.as_deref().unwrap_or("");
            let canonical = canonical_tool_kind(name);
            let sig = (name.to_string(), args_hash(ev.raw_input.as_ref()));
            if prev_sig.as_ref() == Some(&sig) {
                cur_streak += 1;
            } else {
                cur_streak = 1;
                prev_sig = Some(sig.clone());
            }
            max_identical_tool_streak = max_identical_tool_streak.max(cur_streak);
            if !seen_sigs.insert(sig) {
                identical_repeat_calls += 1;
            }

            let is_verify = is_verify_tool_call(name, canonical, ev.raw_input.as_ref());
            if is_verify {
                verify += 1;
                saw_verify = true;
                last_shell_or_verify_idx = Some(idx);
                if post_impl_explore_run >= 3 {
                    backtracking_count += 1;
                }
                post_impl_explore_run = 0;
            } else if matches!(canonical, "file_read" | "code_search") {
                explore += 1;
                if entered_implement {
                    post_impl_explore_run += 1;
                }
            } else if is_edit_kind(canonical) {
                implement += 1;
                entered_implement = true;
                if saw_verify {
                    post_verification_edits += 1;
                }
                last_edit_idx = Some(idx);
                if post_impl_explore_run >= 3 {
                    backtracking_count += 1;
                }
                post_impl_explore_run = 0;
            } else {
                other += 1;
                if canonical == "shell_command" {
                    last_shell_or_verify_idx = Some(idx);
                }
                if post_impl_explore_run >= 3 {
                    backtracking_count += 1;
                }
                post_impl_explore_run = 0;
            }
        } else if ev.kind == "tool_result" {
            result_ordinal += 1;
            if is_error_result(ev) {
                cur_err_streak += 1;
                max_consecutive_tool_errors = max_consecutive_tool_errors.max(cur_err_streak);
                open_error_ordinals.push(result_ordinal);
            } else if is_ok_result(ev) {
                cur_err_streak = 0;
                for err_ord in open_error_ordinals.drain(..) {
                    recovery_distances.push(result_ordinal.saturating_sub(err_ord));
                }
            } else {
                cur_err_streak = 0;
            }
        }
    }
    if post_impl_explore_run >= 3 {
        backtracking_count += 1;
    }

    let total_calls = explore + implement + verify + other;
    let ratio = |n: usize| (total_calls > 0).then(|| n as f64 / total_calls as f64);
    let verification_omission = match last_edit_idx {
        Some(edit_i) => last_shell_or_verify_idx.is_none_or(|v_i| v_i <= edit_i),
        None => false,
    };

    // Verbosity metrics grouped by turn_id when present, else human/turn_start segments.
    let mut turn_chars: Vec<usize> = Vec::new();
    let mut text_only_assistant_turns = 0usize;
    let mut assistant_message_count = 0usize;
    let mut total_assistant_chars = 0usize;
    let mut total_thinking_chars = 0usize;

    let mut cur_has_turn = false;
    let mut cur_key: Option<String> = None;
    let mut cur_chars = 0usize;
    let mut cur_tools = 0usize;
    let mut cur_has_assistant = false;

    let flush_turn = |has_assistant: &mut bool,
                      chars: &mut usize,
                      tools: &mut usize,
                      turn_chars: &mut Vec<usize>,
                      text_only: &mut usize| {
        if *has_assistant || *tools > 0 {
            turn_chars.push(*chars);
            if *chars > 0 && *tools == 0 {
                *text_only += 1;
            }
        }
        *has_assistant = false;
        *chars = 0;
        *tools = 0;
    };

    for ev in events {
        if ev.kind == "thinking" {
            total_thinking_chars += ev.text.as_deref().map_or(0, |t| t.chars().count());
            continue;
        }
        if ev.kind == "turn_start" || is_clean_human_turn(ev) {
            flush_turn(
                &mut cur_has_assistant,
                &mut cur_chars,
                &mut cur_tools,
                &mut turn_chars,
                &mut text_only_assistant_turns,
            );
            cur_has_turn = true;
            cur_key = ev.turn_id.clone();
            continue;
        }
        if let Some(ref tid) = ev.turn_id {
            if cur_has_turn && cur_key.as_deref() != Some(tid.as_str()) {
                flush_turn(
                    &mut cur_has_assistant,
                    &mut cur_chars,
                    &mut cur_tools,
                    &mut turn_chars,
                    &mut text_only_assistant_turns,
                );
                cur_key = Some(tid.clone());
            } else if !cur_has_turn {
                cur_has_turn = true;
                cur_key = Some(tid.clone());
            }
        }
        if ev.kind == "assistant_message" {
            assistant_message_count += 1;
            let len = ev.text.as_deref().map_or(0, |t| t.chars().count());
            total_assistant_chars += len;
            cur_chars += len;
            cur_has_assistant = true;
        } else if ev.kind == "tool_call" {
            cur_tools += 1;
        }
    }
    flush_turn(
        &mut cur_has_assistant,
        &mut cur_chars,
        &mut cur_tools,
        &mut turn_chars,
        &mut text_only_assistant_turns,
    );

    let thinking_to_visible_ratio = (total_assistant_chars > 0)
        .then(|| total_thinking_chars as f64 / total_assistant_chars as f64);

    TrajectoryHealth {
        max_identical_tool_streak,
        identical_repeat_calls,
        max_consecutive_tool_errors,
        error_recovery_chains: recovery_distances.len(),
        median_error_recovery_calls: median_usize(&recovery_distances),
        phase_breakdown: PhaseBreakdown {
            explore,
            implement,
            verify,
            other,
            total: total_calls,
            explore_ratio: ratio(explore),
            implement_ratio: ratio(implement),
            verify_ratio: ratio(verify),
            other_ratio: ratio(other),
        },
        post_verification_edits,
        verification_omission,
        backtracking_count,
        verbosity_metrics: VerbosityMetrics {
            assistant_turns: turn_chars.len(),
            assistant_message_count,
            total_assistant_chars,
            median_assistant_chars: median_usize(&turn_chars),
            total_thinking_chars,
            thinking_to_visible_ratio,
            text_only_assistant_turns,
        },
    }
}

/// Compute tail integrity and verification evidence ladder for one session.
pub fn compute_tail_integrity(input: &EvalSessionInput) -> TailIntegrity {
    let events = &input.events;
    let mut result_by_call_id: BTreeMap<&str, &EvalEvent> = BTreeMap::new();
    for ev in events {
        if ev.kind == "tool_result" {
            if let Some(ref cid) = ev.call_id {
                if !cid.is_empty() {
                    result_by_call_id.insert(cid.as_str(), ev);
                }
            }
        }
    }

    let mut open_tool_calls = Vec::new();
    let mut call_name_by_id: BTreeMap<&str, &str> = BTreeMap::new();
    let mut edit_count = 0usize;
    let mut last_edit_idx: Option<usize> = None;
    let mut has_command_verification = false;
    let mut has_visual_or_ui_check = false;
    let mut verify_calls: Vec<(usize, Option<&str>)> = Vec::new();
    let mut last_substantive_human_turn_seq: Option<usize> = None;
    let mut last_substantive_human_ts: Option<f64> = None;
    let mut last_ok_result_idx: Option<usize> = None;
    let mut unrecovered_errors = Vec::new();

    for (idx, ev) in events.iter().enumerate() {
        if is_clean_human_turn(ev) {
            last_substantive_human_turn_seq = Some(ev.seq);
            last_substantive_human_ts = ev.ts;
        }
        if ev.kind == "tool_call" {
            let name = ev.name.as_deref().unwrap_or("");
            let canonical = canonical_tool_kind(name);
            if let Some(ref cid) = ev.call_id {
                if !cid.is_empty() {
                    call_name_by_id.insert(cid.as_str(), name);
                    if !result_by_call_id.contains_key(cid.as_str()) {
                        open_tool_calls.push(OpenToolCall {
                            call_id: cid.clone(),
                            name: name.to_string(),
                            canonical_kind: canonical.to_string(),
                            seq: ev.seq,
                            ts: ev.ts,
                        });
                    }
                }
            }
            if is_edit_kind(canonical) {
                edit_count += 1;
                last_edit_idx = Some(idx);
            }
            let is_cmd_verify = canonical == "shell_command"
                && is_verification_command(&extract_command_text(ev.raw_input.as_ref()));
            if is_cmd_verify {
                has_command_verification = true;
                verify_calls.push((idx, ev.call_id.as_deref()));
            }
            if is_visual_or_ui_check(name, ev.raw_input.as_ref()) {
                has_visual_or_ui_check = true;
                if !is_cmd_verify {
                    verify_calls.push((idx, ev.call_id.as_deref()));
                }
            }
        } else if is_ok_result(ev) {
            last_ok_result_idx = Some(idx);
        }
    }

    // Any error occurring after the last ok tool result is unrecovered.
    for (idx, ev) in events.iter().enumerate() {
        let is_err = is_error_result(ev) || (ev.kind != "tool_result" && ev.error_kind.is_some());
        if !is_err {
            continue;
        }
        if last_ok_result_idx.is_some_and(|ok_i| idx < ok_i) {
            continue;
        }
        let name = ev.name.clone().or_else(|| {
            ev.call_id
                .as_deref()
                .and_then(|cid| call_name_by_id.get(cid).copied().map(str::to_string))
        });
        unrecovered_errors.push(UnrecoveredError {
            seq: ev.seq,
            ts: ev.ts,
            call_id: ev.call_id.clone(),
            name,
            error_kind: ev.error_kind.clone(),
            message: ev.error_message.clone(),
        });
    }

    let has_passing_verification_after_last_edit = match last_edit_idx {
        Some(edit_i) => verify_calls.iter().any(|&(v_i, cid)| {
            v_i > edit_i
                && cid
                    .and_then(|id| result_by_call_id.get(id))
                    .is_some_and(|r| is_ok_result(r))
        }),
        None => false,
    };

    let terminal_status = input
        .terminal_status
        .clone()
        .or_else(|| input.turns.last().map(|t| t.status.clone()))
        .or_else(|| events.iter().rev().find_map(|e| e.terminal_status.clone()))
        .unwrap_or_else(|| "unknown".to_string());
    let terminal_error_kind = input
        .terminal_error_kind
        .clone()
        .or_else(|| input.turns.last().and_then(|t| t.error_kind.clone()))
        .or_else(|| {
            events
                .iter()
                .rev()
                .find_map(|e| e.terminal_error_kind.clone())
        });

    TailIntegrity {
        open_tool_calls,
        unrecovered_errors,
        evidence_ladder: EvidenceLadder {
            has_edits: edit_count > 0,
            edit_count,
            has_command_verification,
            has_passing_verification_after_last_edit,
            has_visual_or_ui_check,
            terminal_status,
            terminal_error_kind,
        },
        last_substantive_human_turn_seq,
        last_substantive_human_ts,
    }
}
