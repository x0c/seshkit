# Evaluation & Audit Telemetry Design (R1–R8)

Read-only native history interpretation and normalized telemetry projections for coding-agent sessions across SeshKit's supported runtimes (`claude`, `codex`, `opencode`, `cursor`, `pi`, `antigravity`, and dormant `kimi` timing parity).

## Scope and Invariants

- **Pure library boundary:** SeshKit provides objective, native-evidence-backed telemetry projections only. It contains no downstream host coupling, no subjective quality scoring, no LLM-judge prompts, and no token pricing tables.
- **Backward compatibility:** Existing schema `required` arrays and field types remain compatible. Every addition in `activity.v1.json`, `skills.v1.json`, `performance.v1.json`, and `session-relations.v1.json` is additive and optional.
- **Missing stays null:** Unrecorded or incompatible values remain `null` or absent; they are never zero-filled, averaged across incompatible bases, or fabricated.
- **Evidence and coverage:** Derived and extracted fields preserve `evidence.origin` (`native`, `inferred`, or `unknown`), `record`/`field` locators, and dataset-level `coverage` (`complete`, `partial`, `unknown`, `conflicted`, `not_recorded`, `unsupported`).
- **Privacy by default:** Performance records never contain raw message content, credentials, or filesystem paths. Evaluation projections support explicit redaction and metadata-only stripping (see R8).

## Schema Inventory

| Schema | `$id` suffix | Status | Role |
|---|---|---|---|
| `seshkit.activity/v1` | `schemas/activity.v1.json` | Additive update | Provenance, media, per-event/turn model/effort/verbosity, `compaction`, `handoff_terminated`/`premature_stop`, optional `config` fingerprint |
| `seshkit.skills/v1` | `schemas/skills.v1.json` | Additive update | `kind` (`invocation`/`maintenance_read`), `status`, `available_skills`, `references_read`, `scripts_run` |
| `seshkit.mcp/v1` | `schemas/mcp.v1.json` | New | True structured cross-runtime MCP invocations + server/tool summaries |
| `seshkit.tools/v1` | `schemas/tools.v1.json` | New | Paired `tool_call`/`tool_result` telemetry, ATIF v2 aligned `canonical_kind`, shell errors, exact-duplicate retries, file footprint, output bloat |
| `seshkit.performance/v1` | `schemas/performance.v1.json` | Additive update | 6-bucket `temporal_breakdown`, weighted TPS, milestones, `after_seq`/`before_seq`/`after_ts`/`before_ts` selectors |
| `seshkit.session-relations/v1` | `schemas/session-relations.v1.json` | Additive update | Optional `fork` kind, cycle-safe `tree`, and recursive `rollup` |
| `seshkit.eval-summary/v1` | `schemas/eval-summary.v1.json` | New | Single-session & batch projection: context/KV-cache space, collisions, trajectory health, tail integrity, intervention windows |

---

## R1: Message Provenance & Media (`seshkit.activity/v1`)

Native `user`-role messages often mix genuine human prompts with machine-generated envelopes. SeshKit expands `event.origin` to:

```json
["human", "injected", "system", "delegation_callback", "peer_message", "handoff_notice", "setting_change", "unknown", null]
```

Classification matches generic protocol envelopes (such as peer relay prefixes, callback envelopes, handoff notices, setting-change notices, and `<task-notification>` wrappers) rather than product-specific strings. Downstream turn counting and intervention analysis count only `origin == "human"` as clean human turns while retaining `raw_user_turns` for auditability.

Events also carry additive media metadata:
- `media_count` (`integer | null`): count of native image/document blocks (Claude `image`/`document`, OpenCode file/image parts, Pi `image`, Antigravity `media`, Codex `input_image`) or evidenced image file path references (`.png`, `.jpg`, `.jpeg`, `.webp`, `.gif`).
- `media_types` (`string[]`): normalized media kinds or MIME categories observed on the event.

---

## R2: True MCP & Skill Extraction (`seshkit.mcp/v1`, `seshkit.skills/v1`)

### MCP (`seshkit.mcp/v1`)

MCP invocations are extracted exclusively from structured tool calls and native MCP event records—never from raw text substrings in system prompts, tool listings, or capability attachments.

| Runtime | Native Invocation Shapes | `invocation_mode` |
|---|---|---|
| Claude | `tool_use` named `mcp__<server>__<tool>` (dedup by `call_id`, paired with `tool_result`) | `direct` |
| Codex | (1) `function_call`/`custom_tool_call` with `namespace` `mcp__<server>[__]` or legacy `name` `mcp__<server>__<tool>`; (2) `event_msg` `mcp_tool_call_end`; (3) `event_msg` `item_completed` where `payload.item.type == "McpToolCall"` (all deduped by `call_id`) | `direct`, `event_msg`, `code_mode` |
| OpenCode | V1 (`part`) and V2 (`session_message`/`session_part`): flattened `<server>_<tool>` split longest-match-first against observed servers; static scan inside `execute` code tool for `tools["<server>"].<tool>(` / `tools.<server>.<tool>(` (skipping built-ins) | `direct`, `code_mode` |
| Pi | `toolCall` named `mcp__<server>__<tool>`, generic `mcp` wrapper (`arguments.server`/`arguments.tool`), and static scan inside `codemode` `arguments.code` for `tools.mcp__<server>__<tool>(` | `direct`, `generic_wrapper`, `code_mode` |
| Antigravity | `call_mcp_tool` with `args.ServerName`/`args.ToolName` (double-JSON-unescaped for quoted scalar strings) plus eager `mcp_<server>_<tool>` | `generic_wrapper`, `eager_prefixed` |
| Cursor | Reported explicitly in `excluded_runtimes` / `unsupported` when native history is encrypted or unmapped | `unknown` |

Each invocation records canonicalized `server`, exact `raw_server`, `tool`, `invocation_mode`, `call_id`, `status` (`ok`/`error`/`denied`/`timeout`/`unmatched`/`unknown`), `ts`, optional `duration_ms`, `seq`, `turn_id`, and `evidence`. `summary[]` aggregates both server-level (`level: "server"`, `tool: null`) and server+tool rows (`level: "tool"`).

### Skills (`seshkit.skills/v1`)

Additive fields on `skills.v1.json`:
- Top-level `available_skills: string[]`: advertised skill snapshot (for example from Claude `attachment.type == "skill_listing"` or Codex `world_state.host_skills`), never counted as invocations.
- Per-invocation `kind`: `"invocation"` (true trigger) vs `"maintenance_read"` (a `file_read` of a `SKILL.md` that is also written/edited in the same session, preventing skill-authoring sessions from inflating trigger counts).
- Per-invocation `status`: `"ok" | "error" | "unknown"` from paired `tool_result` by `call_id`.
- Per-invocation `references_read: string[]` and `scripts_run: string[]`: follow-up reads and shell script executions under the same skill's parent directory within the session.
- Shell-based reads (`cat`/`sed`/`head`/`bat`/`less` reading `.../SKILL.md`) are detected alongside dedicated file-read tools, and explicit user command forms (`<command-name>/skill</command-name>`, `/skill`, `$skill`) emit `detection: "command"`, `trigger: "explicit"`.
- Summary rows add `maintenance_read_count`, `ok_count`, `error_count`, and `unknown_status_count`.

---

## R3: Tool Call Stats, Shell Errors & File Footprint (`seshkit.tools/v1`)

Every `tool_call` is paired with its `tool_result` by `call_id` (handling out-of-order results safely).

- **`canonical_kind`** (aligned with ATIF v2 action categories):
  `shell_command`, `file_read`, `file_edit`, `file_write`, `code_search`, `web`, `skill`, `mcp`, `subagent`, `question`, `other`.
- **Per-call fields:** `call_id`, `name`, `canonical_kind`, `mcp_server`, `turn_id`, `seq`, `result_seq`, `ts`, `result_ts`, `duration_ms` (paired `result_ts - ts` when finite and non-negative), `status` (`ok`/`error`/`denied`/`timeout`/`unmatched`), `input_bytes`, `output_bytes`, `exit_code` (with optional `exit_code_evidence`), `shell_error_kind`, `args_hash`, `file_path` (normalized relative to session `cwd` when inside workspace), `outside_workspace`, and `evidence`.
- **`shell_error_kind` taxonomy:**
  `unknown_command`, `malformed_args`, `permission_denied`, `missing_path`, `glob_mismatch`, `python_syntax`, `python_runtime`, `build_or_test_failed`, `timeout`, `nonzero_exit`, `none` (or `null` for non-shell / unknown).
- **Deterministic retry semantics:** `args_hash` hashes normalized tool arguments while ignoring volatile keys (timestamps, call IDs). `retries` counts exact `(name, args_hash)` duplicates, `max_identical_streak`, `post_failure_retries`, `recovered_retries`, and `median_recovery_calls`. Distinct edits to the same file path MUST never be counted as duplicate retries (`distinct_edits_excluded`).
- **Aggregates:** `by_tool[]` (counts, error rate, P50/P95 `duration_ms`, total `output_bytes`), `by_kind[]`, `by_shell_error[]`, `file_footprint` (`unique_files_read`, `unique_files_written`, `read_write_ratio`, `outside_workspace_reads/writes`, `edit_churn`, `re_read_files`, plus optional native line/file counters), and `bloat_top_outputs` (top-N largest `tool_result` payloads).

---

## R4: Per-Turn Model, Effort, Verbosity, Stop-Cause & Config Fingerprint (`seshkit.activity/v1`)

- **Per-event and per-turn additive fields:** `model`, `reasoning_effort`, `output_chars`, and `thinking_chars` capture native model switching, thinking/effort changes (e.g., Codex `turn_context`, Pi `model_change`/`thinking_level_change`, Claude `message.model`, OpenCode/Antigravity model fields), and character verbosity without requiring raw prose retention.
- **Expanded `event_error.kind`:** adds `"handoff_terminated"` and `"premature_stop"` for sessions halted by handoff or ending without completion evidence.
- **Session config fingerprint (`config` on `activity.v1.json`, `config_fingerprint` on `eval-summary.v1.json`):** `runtime_version`, `git_branch`, `context_window`, `approval_policy`, `sandbox_policy`, `permission_mode`, `available_skills`, `mcp_servers`, `native_lines_added`, `native_lines_removed`, and `native_files_changed`.

---

## R5: Temporal 6-Bucket Waterfall & Window Slicing (`seshkit.performance/v1`)

Additive `summary.temporal_breakdown` separates wall time from active execution and avoids double-counting parallel tool calls:

| Field | Semantics |
|---|---|
| `wall_clock_ms` | Span from first to last event timestamp in the selected window |
| `agent_active_ms` | Wall time excluding human wait gaps (`turn_end` -> next human `user_message`) and `awaiting_input` pauses |
| `human_wait_ms` | Total human think, approval, and idle gap between turns |
| `llm_response_ms` | Merged non-overlapping LLM response intervals when recorded |
| `tool_merged_ms` | Merged union of paired `tool_call -> tool_result` intervals |
| `tool_serial_sum_ms` | Sum of individual paired tool durations (may exceed wall time under concurrency) |
| `parallel_tool_speedup` | `tool_serial_sum_ms / tool_merged_ms` when `tool_merged_ms > 0` |
| `retry_and_compaction_ms` | Explicit retry delta (e.g. `session_api_elapsed - session_api_without_retries_elapsed`) plus recorded compaction duration |
| `unattributed_remainder_ms` | Populated only when LLM and tool intervals are non-overlapping and clock-compatible; `null` otherwise |
| `weighted_tps` | `sum(output_tokens) * 1000 / sum(duration_ms)` strictly over one compatible non-overlapping `(weighted_tps_kind, weighted_tps_semantics)` set (never an average of per-record TPS) |
| Milestones | `time_to_first_tool_ms`, `time_to_first_edit_ms`, `time_to_first_verify_ms`, `time_to_terminal_ms` relative to first human prompt |

**Window slicing:** `selectors` adds optional inclusive `after_seq`, `before_seq`, `after_ts`, and `before_ts` bounds.

**Native timing parity:** Covers Pi (`message.durationMs`, monotonic `inclusive_output`), Codex (`task_complete.duration_ms` / `time_to_first_token_ms`), Claude (`turn_duration`, `cost-state` cumulative session/API/no-retry/tool durations, `thinkingDurationMs`, `api-request` join with `rate_basis: "unavailable"`), OpenCode V1 & V2 (`time.created..streamed/completed/firstToken`, `time_compacting`, conservative terminal-row pairing guard), Kimi (`turn.ended` + `step.end`), and Antigravity (wall-clock step intervals).

---

## R6: Spatial Metrics (`seshkit.activity/v1`, `seshkit.eval-summary/v1`)

- **First-class `"compaction"` event** in `activity.v1.json` with optional `compaction` metadata (`trigger`, `pre_tokens`, `post_tokens`, `duration_ms`), replacing prior folding of compaction rows into `"thinking"`.
- **Structured `"permission"` interaction** using `interaction.purpose = "permission"` and native `resolution` (`approved`, `denied`, `declined`, `dismissed`, `pending`, `unknown`).
- **Context & KV-cache space (`context_space`):** per-step curve (`input_total`, `input_uncached`, `cache_read`, `cache_write`, `output_total`, `reasoning`, `cache_hit_rate`, `cache_write_ratio`, `context_utilization`), peak input/utilization, mean cache hit rate, reasoning-to-output ratio, compaction reduction ratio, and `cache_drop_events` (flagging prefix-invalidation cliffs where `prev_cache_hit_rate >= 0.5 && cur_cache_hit_rate <= prev - 0.35 && cur_input_total >= 4000`, tagged with `associated_compaction`).
- **Tool-output bloat:** top-N largest `tool_result` outputs ranked by `output_bytes`.
- **File footprint:** unique reads/writes, `read_write_ratio`, outside-workspace counts, `edit_churn`, `re_read_files`, and native `lines_added`/`lines_removed`/`files_changed` when recorded.
- **Cross-session concurrent write collisions (`collisions`):** clusters distinct sessions writing or editing the same normalized absolute path within `window_secs` (default `1800`s), reporting `collision_count`, `affected_files`, `affected_sessions`, and per-cluster spans.

---

## R7: Subagent Tree, Trajectory Health & Tail Integrity (`seshkit.session-relations/v1`, `seshkit.eval-summary/v1`)

- **Subagent & fork trees (`session-relations.v1.json`):** additive `fork` relation kind, cycle-safe bounded-depth `tree` (`root_id`, `max_depth`, `truncated`, `cycle_detected`, `node_count`, `nodes[]`), and optional `rollup` across available child sessions (`session_count`, `available_sessions`, `missing_sessions`, token/tool/error/timing totals, `coverage`).
- **Deterministic trajectory health (`trajectory_health`):** objective behavioral diagnostics without subjective scoring:
  - `max_identical_tool_streak` and `identical_repeat_calls` (by `(tool_name, args_hash)`)
  - `max_consecutive_tool_errors`, `error_recovery_chains`, and `median_recovery_calls`
  - `phase_breakdown`: counts and ratios across `explore`, `implement`, `verify`, and `other`
  - `post_verification_edits` (rework edits after a verification command)
  - `verification_omission` (`true` when files were edited with zero verification commands after the final edit)
  - `backtracking_count` (returning to >=3 consecutive `explore` calls after entering `implement`)
  - `anti_patterns`: closed list (`stuck_in_loop`, `consecutive_tool_errors`, `post_verification_edits`, `verification_omission`, `backtracking`)
  - `verbosity_metrics`: `assistant_turns`, `total_assistant_chars`, `median_assistant_chars`, `total_thinking_chars`, `thinking_to_visible_ratio`, `text_only_assistant_turns`
- **Tail integrity (`tail_integrity`):** `open_tool_calls` (unmatched `call_id`), `unrecovered_errors`, `verification_evidence_level` (`none`, `edits_only`, `command_run`, `passing_after_last_edit`, `visual_or_ui_check`, `unknown`), `evidence_ladder`, and `last_substantive_human_turn`.
- **Adjacent intervention windows (`intervention_summary`):** tracks `raw_user_turns`, `clean_human_turns`, and `media_attached_human_turns`. For each real human turn `k >= 2`, captures `pre` state (elapsed since start/previous turn, tool calls, edits, errors, tokens) and `post` delta (time to first action, edits, tool calls, error recovery, remaining human interventions).

---

## R8: Batch Projection, Redaction & ATIF v2.0 Export

### CLI Flags (Batch & Safe Export)

| Flag | Purpose |
|---|---|
| `--redact` | Mask API keys, bearer/provider tokens, cloud credentials, PEM blocks, URL-embedded credentials, emails, and user home path prefixes |
| `--metadata-only` | Strip `text`, `raw_input`, and `raw_output` prose while preserving structure, byte counts, tool names, normalized relative paths, timings, usage, and statuses |
| `--include-ignored` | Include sessions normally filtered by default ignore rules |
| `--root <path>` | Override runtime history discovery root for fixture/archive evaluation |
| `--include-subagents` | Recursively resolve and include linked subagent/child histories in projections and rollups |
| `--format atif-v2` | Emit consolidated ATIF v2.0 NDJSON (`.atif.jsonl`) records |

### ATIF v2.0 (`.atif.jsonl`) Mapping

Grounded in the [ATIF v2.0 specification](https://atif.harborframework.com/guides/quickstart) and [ATIF v2.0 changelog](https://atif.harborframework.com/spec/v2.0/changelog), which defines a single NDJSON envelope (`AtifRecord`) discriminating on `type` (`"meta"`, `"event"`, `"session"`, `"trajectory"`, `"step"`, `"extension"`):

| Line / Record `type` | SeshKit Source | Key Fields |
|---|---|---|
| Line 1: `"meta"` | Export metadata | `meta.schema_version: "ATIF-v2.0"`, `meta.document_type: "trajectories"`, optional `meta.manifest` |
| `"session"` | `SessionInfo` + `SessionConfigFingerprint` | session identifier, runtime, normalized cwd (redacted if requested), git branch, config fingerprint |
| `"trajectory"` | `SessionInfo` + `RelationTree` | `agent`, `model`, `lineage` (parent/root/fork references), `final_metrics` (when summarized) |
| `"step"` | `ActivityEvent` / `Turn` + paired `tools.v1` record | interleaved message content, colocated `actions[]` with canonical ATIF action overlay (`canonical_kind`), observations, `exit_code`, `errored`, step token/timing metrics, and `compaction` markers |

When `--redact` or `--metadata-only` is combined with `--format atif-v2`, redaction runs on the serialized `AtifRecord` JSON values before writing NDJSON lines so no secrets, emails, or unredacted home paths leak into exported trajectories.
