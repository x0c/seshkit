//! Standalone Rust CLI for SeshKit (`seshkit`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::error::ErrorKind;
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::{json, Value};
use seshkit_core::activity::{
    read_activity, read_message_evidence, read_session_config, MESSAGE_EVIDENCE_SCHEMA,
};
use seshkit_core::atif::{export_session_atif_v2, render_atif_ndjson, AtifExportOptions};
use seshkit_core::commands::{
    cwd_matches_root, is_ignored_cwd, read_history, resolve_ref_projected, run_export, run_list,
    run_search, run_show, write_safe_output_json, write_safe_output_text, ExportQuery, ListQuery,
    SearchQuery, ShowQuery,
};
use seshkit_core::describe::{describe_all, describe_command};
use seshkit_core::mcp::{extract_mcp_for_session, summarize_mcp, McpInvocation, MCP_SCHEMA_ID};
use seshkit_core::models::{ConversationMessage, SessionInfo};
use seshkit_core::parsers::{parser_by_id, registered_parsers, ScanOptions};
use seshkit_core::performance::{run_performance_windowed, PerformanceQuery, PerformanceWindow};
use seshkit_core::redact::{redact_json_value, RedactOptions};
use seshkit_core::relations::{
    read_relations, resolve_relation_tree, RelationTree, RelationTreeNode, RELATIONS_SCHEMA,
};
use seshkit_core::skills::{
    load_session_skills, summarize_skills, SkillInvocation, SKILLS_SCHEMA_ID,
};
use seshkit_core::stream::{run_stream, stream_error_record, StreamQuery};
use seshkit_core::timeutil::{format_message_time, parse_time_bound};
use seshkit_core::tools::{
    load_paired_calls_for_session, pair_calls_from_activity_json, summarize_tools, PairedToolCall,
    TOOLS_SCHEMA_ID,
};
use seshkit_core::transcript::{
    load_events_at, run_share, ShareQuery, TranscriptEvent, TRANSCRIPT_SCHEMA_ID,
};
use seshkit_core::upgrade::{run_upgrade, UpgradeQuery};
use seshkit_core::verify::{run_verify, VerifyQuery};
use seshkit_core::{err, ok, write_json, ApiError, EXIT_ERROR, EXIT_OK, EXIT_USAGE, TOOL_VERSION};
use seshkit_stats::collisions::{CollisionReport, DEFAULT_COLLISION_WINDOW_SECS};
use seshkit_stats::context_space::{extract_codex_context_window, ContextSpaceMetrics};
use seshkit_stats::eval_batch::{
    evaluate_sessions, session_input_from_activity, EvalSessionInput, InterventionSummary,
    TailIntegrity, TrajectoryHealth,
};
use seshkit_stats::ledger::{
    build_stats_ledger, rollup_projects, summarize_session, union_seconds, SessionSummary,
    StatsGroupBy, StatsParams, StatsQuery, StatsTotals, StatsWindow, ACTIVE_GAP, EVENT_TAIL,
    STATS_SCHEMA_ID,
};
use seshkit_stats::usage_report::{run_usage, UsageQuery};
use seshkit_stats::{collect, Window};

const STATS_DEFAULT_SINCE_SECONDS: f64 = 7.0 * 86_400.0;

#[derive(Debug, Parser)]
#[command(
    name = "seshkit",
    version = TOOL_VERSION,
    about = "Read/parse/export local coding-agent sessions",
    disable_version_flag = false
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// List recent local agent sessions as structured JSON
    List(ListArgs),
    /// Search sessions by keywords in titles/previews (optional --deep full text)
    Search(SearchArgs),
    /// Show one session plus plain-text conversation messages
    Show(ShowArgs),
    /// Read plain conversation messages from an explicitly located native history
    ReadHistory(ReadHistoryArgs),
    /// Export full plain-text conversations in a time range
    Export(ExportArgs),
    /// Show preserved native token/cost usage for one session
    Usage(UsageArgs),
    /// Show preserved native timing/rate evidence for one session
    Performance(PerformanceArgs),
    /// Show windowed active-time ledger per session or per project (read-only, 7-day default)
    Stats(StatsArgs),
    /// Inspect or summarize normalized skill invocations across runtimes
    Skills(SkillsArgs),
    /// Inspect or summarize paired tool calls, shell errors, retries, and file footprint
    Tools(ToolsArgs),
    /// Inspect or summarize structured MCP server and tool invocations across runtimes
    Mcp(McpArgs),
    /// Emit single-session or batch evaluation telemetry summary
    Eval(EvalArgs),
    /// Export unified transcript events (thinking + tool calls)
    Share(ShareArgs),
    /// Read-only JSONL message events with automatic history degradation
    Stream(StreamArgs),
    /// Run conformance + real-history parity checks over local sessions
    Verify(VerifyArgs),
    /// Show the installed SeshKit package version (offline; no history scan)
    Version(VersionArgs),
    /// Check or upgrade this SeshKit installation; writes no session history
    Upgrade(UpgradeArgs),
    /// Machine-readable command/argument descriptions
    Describe(DescribeArgs),
}

#[derive(Debug, Args)]
struct ListArgs {
    /// Limit to one runtime (e.g. claude, codex, pi)
    #[arg(long)]
    runtime: Option<String>,
    /// Filter by status (done, pending, aborted, unknown)
    #[arg(long)]
    status: Option<String>,
    /// Substring filter on session cwd
    #[arg(long)]
    cwd: Option<String>,
    /// Filter sessions under a workspace root path prefix
    #[arg(long)]
    root: Option<String>,
    /// Include workspaces containing a .seshkit-ignore marker
    #[arg(long)]
    include_ignored: bool,
    /// Only return live sessions
    #[arg(long)]
    live: bool,
    /// Per-runtime scan depth (default 50)
    #[arg(long, default_value_t = 50)]
    limit: usize,
    /// Return at most N sessions after sorting
    #[arg(long)]
    top: Option<usize>,
    /// Comma-separated field projection
    #[arg(long)]
    fields: Option<String>,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line compact JSON output with default compact fields
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct SearchArgs {
    /// One or more keywords to match (all must match)
    keywords: Vec<String>,
    /// Limit to one runtime
    #[arg(long)]
    runtime: Option<String>,
    /// Search full conversation text when title/preview does not match
    #[arg(long)]
    deep: bool,
    /// Only return live sessions
    #[arg(long)]
    live: bool,
    /// Per-runtime scan depth (default 100)
    #[arg(long, default_value_t = 100)]
    limit: usize,
    /// Return at most N results after sorting
    #[arg(long)]
    top: Option<usize>,
    /// Comma-separated field projection
    #[arg(long)]
    fields: Option<String>,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum HistoryView {
    Conversation,
    Transcript,
    MessageEvidence,
    Relations,
    Activity,
}

#[derive(Debug, Args)]
struct ReadHistoryArgs {
    /// Runtime identifier, such as pi or opencode
    #[arg(long)]
    runtime: String,
    /// Full native session ID (used to select rows in shared databases)
    #[arg(long)]
    id: String,
    /// Trusted native history path, as returned by list
    #[arg(long)]
    path: String,
    /// Choose conversation, transcript, message evidence, session relations, or activity
    #[arg(long, value_enum, default_value = "conversation")]
    view: HistoryView,
    /// Return the first N transcript events
    #[arg(long)]
    limit_events: Option<usize>,
    /// Include error-only turns in conversation output
    #[arg(long)]
    include_errors: bool,
    /// Include recursive relation tree when --view relations is selected
    #[arg(long)]
    tree: bool,
    /// Include session config fingerprint when --view activity is selected
    #[arg(long)]
    include_config: bool,
    /// Single-line JSON output
    #[arg(long, alias = "json")]
    compact: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    Json,
    #[value(name = "atif-v2")]
    AtifV2,
}

#[derive(Debug, Args)]
struct ShowArgs {
    /// Session reference (runtime:id, full id, or unique prefix)
    session: String,
    /// Number of trailing messages to show (default 20; ignored when --full)
    #[arg(long)]
    messages: Option<usize>,
    /// Return all conversation messages
    #[arg(long)]
    full: bool,
    /// Include error-only turns in conversation output
    #[arg(long)]
    include_errors: bool,
    /// Per-runtime scan depth for reference resolution (default 200)
    #[arg(long, default_value_t = 200)]
    limit: usize,
    /// Comma-separated field projection
    #[arg(long)]
    fields: Option<String>,
    /// Write full payload atomically to a JSON file
    #[arg(long)]
    out: Option<PathBuf>,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Redact secrets, PII, and home paths in output
    #[arg(long)]
    redact: bool,
    /// Strip message/tool prose and raw payloads while preserving metadata and byte sizes
    #[arg(long)]
    metadata_only: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct ExportArgs {
    /// Start time bound (YYYY-MM-DD, 'YYYY-MM-DD HH:MM', 7d/24h/30m, or unix timestamp)
    #[arg(long)]
    since: Option<String>,
    /// End time bound (same formats as --since)
    #[arg(long)]
    until: Option<String>,
    /// Limit to one runtime
    #[arg(long)]
    runtime: Option<String>,
    /// Filter by status (done, pending, aborted, unknown)
    #[arg(long)]
    status: Option<String>,
    /// Substring filter on session cwd
    #[arg(long)]
    cwd: Option<String>,
    /// Filter sessions under a workspace root path prefix
    #[arg(long)]
    root: Option<String>,
    /// Include workspaces containing a .seshkit-ignore marker
    #[arg(long)]
    include_ignored: bool,
    /// Output format (json or atif-v2 NDJSON)
    #[arg(long, value_enum, default_value = "json")]
    format: OutputFormat,
    /// Per-runtime scan depth (default 100)
    #[arg(long, default_value_t = 100)]
    limit: usize,
    /// Include error-only turns in exported conversations
    #[arg(long)]
    include_errors: bool,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Redact secrets, PII, and home paths in output
    #[arg(long)]
    redact: bool,
    /// Strip message/tool prose and raw payloads while preserving metadata and byte sizes
    #[arg(long)]
    metadata_only: bool,
    /// Write exported output atomically to a file
    #[arg(long)]
    out: Option<PathBuf>,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct ShareArgs {
    /// Session reference (runtime:id, full id, or unique prefix)
    session: String,
    /// Output format (json or atif-v2 NDJSON)
    #[arg(long, value_enum, default_value = "json")]
    format: OutputFormat,
    /// Per-runtime scan depth for reference resolution (default 200)
    #[arg(long, default_value_t = 200)]
    limit: usize,
    /// Write unified transcript output atomically to a file
    #[arg(long)]
    out: Option<PathBuf>,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Redact secrets, PII, and home paths in output
    #[arg(long)]
    redact: bool,
    /// Strip message/tool prose and raw payloads while preserving metadata and byte sizes
    #[arg(long)]
    metadata_only: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct SkillsArgs {
    /// Optional session reference (omit to scan and summarize across sessions)
    session: Option<String>,
    /// Limit scan to one runtime
    #[arg(long)]
    runtime: Option<String>,
    /// Filter by trigger kind (explicit, auto, unknown)
    #[arg(long)]
    trigger: Option<String>,
    /// Summary or invocations detail mode
    #[arg(long, default_value = "summary")]
    detail: String,
    /// Start time bound
    #[arg(long)]
    since: Option<String>,
    /// End time bound
    #[arg(long)]
    until: Option<String>,
    /// Filter sessions under a workspace root path prefix
    #[arg(long)]
    root: Option<String>,
    /// Include workspaces containing a .seshkit-ignore marker
    #[arg(long)]
    include_ignored: bool,
    /// Per-runtime scan depth (default 50)
    #[arg(long, default_value_t = 50)]
    limit: usize,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct ToolsArgs {
    /// Optional session reference (omit to scan and summarize across sessions)
    session: Option<String>,
    /// Limit scan to one runtime
    #[arg(long)]
    runtime: Option<String>,
    /// Start time bound
    #[arg(long)]
    since: Option<String>,
    /// End time bound
    #[arg(long)]
    until: Option<String>,
    /// Per-runtime scan depth (default 50)
    #[arg(long, default_value_t = 50)]
    limit: usize,
    /// Detail mode: summary or calls
    #[arg(long, default_value = "summary")]
    detail: String,
    /// Filter sessions under a workspace root path prefix
    #[arg(long)]
    root: Option<String>,
    /// Include workspaces containing a .seshkit-ignore marker
    #[arg(long)]
    include_ignored: bool,
    /// Include reachable subagent sessions when analyzing a single session
    #[arg(long)]
    include_subagents: bool,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Redact secrets, PII, and home paths in output
    #[arg(long)]
    redact: bool,
    /// Strip raw input/output payloads while preserving metadata and byte sizes
    #[arg(long)]
    metadata_only: bool,
    /// Write output atomically to a JSON file
    #[arg(long)]
    out: Option<PathBuf>,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct McpArgs {
    /// Optional session reference (omit to scan and summarize across sessions)
    session: Option<String>,
    /// Limit scan to one runtime
    #[arg(long)]
    runtime: Option<String>,
    /// Known MCP server name for flattened-name splitting (repeatable)
    #[arg(long = "known-server")]
    known_servers: Vec<String>,
    /// Start time bound
    #[arg(long)]
    since: Option<String>,
    /// End time bound
    #[arg(long)]
    until: Option<String>,
    /// Per-runtime scan depth (default 50)
    #[arg(long, default_value_t = 50)]
    limit: usize,
    /// Detail mode: summary or invocations
    #[arg(long, default_value = "summary")]
    detail: String,
    /// Filter sessions under a workspace root path prefix
    #[arg(long)]
    root: Option<String>,
    /// Include workspaces containing a .seshkit-ignore marker
    #[arg(long)]
    include_ignored: bool,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Redact secrets, PII, and home paths in output
    #[arg(long)]
    redact: bool,
    /// Write output atomically to a JSON file
    #[arg(long)]
    out: Option<PathBuf>,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct EvalArgs {
    /// Optional session reference (omit for multi-session batch evaluation)
    session: Option<String>,
    /// Limit scan to one runtime
    #[arg(long)]
    runtime: Option<String>,
    /// Substring filter on session cwd
    #[arg(long)]
    cwd: Option<String>,
    /// Start time bound
    #[arg(long)]
    since: Option<String>,
    /// End time bound
    #[arg(long)]
    until: Option<String>,
    /// Per-runtime scan depth (default 50)
    #[arg(long, default_value_t = 50)]
    limit: usize,
    /// Concurrent file-write collision window in seconds (default 1800)
    #[arg(long, default_value_t = DEFAULT_COLLISION_WINDOW_SECS)]
    collision_window: f64,
    /// Filter sessions under a workspace root path prefix
    #[arg(long)]
    root: Option<String>,
    /// Include workspaces containing a .seshkit-ignore marker
    #[arg(long)]
    include_ignored: bool,
    /// Include reachable subagent sessions and tree rollups
    #[arg(long)]
    include_subagents: bool,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Redact secrets, PII, and home paths in output
    #[arg(long)]
    redact: bool,
    /// Strip message/tool prose and raw payloads while preserving metadata and byte sizes
    #[arg(long)]
    metadata_only: bool,
    /// Write output atomically to a JSON file
    #[arg(long)]
    out: Option<PathBuf>,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct VerifyArgs {
    /// Limit verification to one or more runtimes
    #[arg(long)]
    runtime: Vec<String>,
    /// Max sessions to sample per runtime (default 200)
    #[arg(long, default_value_t = 200)]
    sample: i64,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct UsageArgs {
    /// Session reference (runtime:id, full id, or unique prefix)
    session: String,
    /// Detail view: summary, records, observations, or messages
    #[arg(long, default_value = "summary")]
    detail: String,
    /// Page size (valid with non-summary --detail only)
    #[arg(long)]
    limit: Option<i64>,
    /// Opaque page cursor (valid with non-summary --detail only)
    #[arg(long)]
    cursor: Option<String>,
    /// Filter by turn id (mutually exclusive with --message-id)
    #[arg(long)]
    turn_id: Option<String>,
    /// Filter by message id (mutually exclusive with --turn-id)
    #[arg(long)]
    message_id: Option<String>,
    /// Filter by native model name (repeatable)
    #[arg(long = "model")]
    models: Vec<String>,
    /// Pi history view: all-branches or active-branch
    #[arg(long, value_parser = ["all-branches", "active-branch"], default_value = "all-branches")]
    view: String,
    /// Include subagent relation tree and additive tree_rollup
    #[arg(long)]
    include_subagents: bool,
    /// Per-runtime scan depth for reference resolution (default 200)
    #[arg(long, default_value_t = 200)]
    scan_limit: usize,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct PerformanceArgs {
    /// Session reference (runtime:id, full id, or unique prefix)
    session: String,
    /// Detail view: summary or records
    #[arg(long, default_value = "summary")]
    detail: String,
    /// Page size (valid with --detail records only)
    #[arg(long)]
    limit: Option<i64>,
    /// Opaque page cursor (valid with --detail records only)
    #[arg(long)]
    cursor: Option<String>,
    /// Filter by turn id (mutually exclusive with --message-id)
    #[arg(long)]
    turn_id: Option<String>,
    /// Filter by message id (mutually exclusive with --turn-id)
    #[arg(long)]
    message_id: Option<String>,
    /// Include records/events at or after this sequence number
    #[arg(long)]
    after_seq: Option<usize>,
    /// Include records/events at or before this sequence number
    #[arg(long)]
    before_seq: Option<usize>,
    /// Include records/events at or after this timestamp (unix seconds or time bound)
    #[arg(long)]
    after_ts: Option<String>,
    /// Include records/events at or before this timestamp (unix seconds or time bound)
    #[arg(long)]
    before_ts: Option<String>,
    /// Per-runtime scan depth for reference resolution (default 200)
    #[arg(long, default_value_t = 200)]
    scan_limit: usize,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct StreamArgs {
    /// Session reference (runtime:id, full id, or unique prefix)
    session: String,
    /// Emit one bounded history snapshot and exit
    #[arg(long)]
    once: bool,
    /// Follow continuously without default 60s/1000-record/256KiB budgets
    #[arg(long)]
    unbounded: bool,
    /// Max follow seconds (default 60)
    #[arg(long, visible_alias = "duration", default_value_t = 60.0)]
    timeout: f64,
    /// Max event records to emit (default 1000)
    #[arg(long, default_value_t = 1000)]
    max_events: usize,
    /// Total output records, including the checkpoint and end record
    #[arg(long, default_value_t = 1000)]
    max_records: usize,
    /// Stop after this many polls
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    polls: Option<u32>,
    /// Polling interval in seconds (legacy spelling)
    #[arg(long, conflicts_with = "poll_interval_ms")]
    interval: Option<f64>,
    /// Max JSONL bytes to emit (default 262144)
    #[arg(long, default_value_t = 262_144)]
    max_bytes: usize,
    /// Poll interval in milliseconds when following (default 250)
    #[arg(long, default_value_t = 250)]
    poll_interval_ms: u64,
    /// Resume cursor from a previous checkpoint
    #[arg(long)]
    cursor: Option<String>,
    /// Per-runtime scan depth for reference resolution (default 200)
    #[arg(long, default_value_t = 200)]
    limit: usize,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct UpgradeArgs {
    /// Check for updates without modifying installation
    #[arg(long)]
    dry_run: bool,
    /// Skip network lookup (for offline/test verification)
    #[arg(long)]
    offline: bool,
    /// Single-line compact JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct VersionArgs {
    /// Single-line JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct DescribeArgs {
    /// Optional command name to describe in detail
    command: Option<String>,
}

#[derive(Debug, Args)]
struct StatsArgs {
    /// Window start (YYYY-MM-DD, 'YYYY-MM-DD HH:MM', 7d/24h/30m, or unix timestamp; default 7d ago)
    #[arg(long, default_value = "7d")]
    since: String,
    /// Window end (same formats as --since; default now)
    #[arg(long)]
    until: Option<String>,
    /// Ledger rows per session or grouped by full project cwd
    #[arg(long, default_value = "session")]
    by: String,
    /// Return at most N rows after sorting by active time
    #[arg(long)]
    top: Option<i64>,
    /// Substring filter on session cwd
    #[arg(long)]
    cwd: Option<String>,
    /// Filter sessions under a workspace root path prefix
    #[arg(long)]
    root: Option<String>,
    /// Include workspaces containing a .seshkit-ignore marker
    #[arg(long)]
    include_ignored: bool,
    /// v1 supports summary only
    #[arg(long, default_value = "summary")]
    detail: String,
    /// Detail page size (detail mode only; v1 has no detail pages)
    #[arg(long)]
    limit: Option<i64>,
    /// Opaque page cursor (detail mode only; v1 has no detail pages)
    #[arg(long)]
    cursor: Option<String>,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

fn compact_requested(argv: &[String]) -> bool {
    argv.iter().any(|a| a == "--compact" || a == "--json")
}

fn resolve_home(explicit: Option<PathBuf>) -> Result<PathBuf, ApiError> {
    explicit.or_else(seshkit_stats::home_dir).ok_or_else(|| {
        ApiError::new(
            "environment_error",
            "cannot determine the home directory",
            EXIT_ERROR,
        )
    })
}

fn emit_snapshot<T: serde::Serialize>(env: &T, compact: bool, code: i32) -> ExitCode {
    use std::io::Write;
    let mut stdout = std::io::BufWriter::with_capacity(64 * 1024, std::io::stdout().lock());
    match write_json(&mut stdout, env, compact).and_then(|()| stdout.flush()) {
        Ok(()) => ExitCode::from(code as u8),
        Err(e) => {
            eprintln!("seshkit: failed to write JSON: {e}");
            ExitCode::from(EXIT_ERROR as u8)
        }
    }
}

fn emit_ok(data: serde_json::Value, compact: bool) -> ExitCode {
    emit_snapshot(&ok(data), compact, EXIT_OK)
}

fn emit_err(exc: &ApiError, compact: bool) -> ExitCode {
    emit_snapshot(&err(exc), compact, exc.exit_code)
}

fn resolve_redact_options(redact: bool, metadata_only: bool) -> Option<RedactOptions> {
    if metadata_only {
        Some(RedactOptions::metadata_only())
    } else if redact {
        Some(RedactOptions::default())
    } else {
        None
    }
}

fn parse_optional_time_bounds(
    since: Option<&str>,
    until: Option<&str>,
) -> Result<(Option<f64>, Option<f64>), ApiError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let since_val = match since {
        Some(raw) => Some(parse_time_bound(raw, false, now)?),
        None => None,
    };
    let until_val = match until {
        Some(raw) => Some(parse_time_bound(raw, true, now)?),
        None => None,
    };
    if let (Some(s), Some(u)) = (since_val, until_val) {
        if s > u {
            return Err(ApiError::usage("since is later than until"));
        }
    }
    Ok((since_val, until_val))
}

#[allow(clippy::too_many_arguments)]
fn scan_sessions_filtered(
    home: &Path,
    runtime: Option<&str>,
    limit: usize,
    include_missing_cwd: bool,
    include_ignored: bool,
    root: Option<&str>,
    cwd: Option<&str>,
    since: Option<f64>,
    until: Option<f64>,
) -> Result<(Vec<SessionInfo>, BTreeMap<String, String>), ApiError> {
    let parsers = match runtime {
        Some(rt) => match parser_by_id(rt) {
            Some(p) => vec![p],
            None => return Err(ApiError::usage(format!("unknown runtime: {rt}"))),
        },
        None => registered_parsers(),
    };
    let opts = ScanOptions {
        limit: limit.max(1),
        include_missing_cwd,
        home: home.to_path_buf(),
    };
    let cwd_needle = cwd.map(str::to_lowercase);
    let mut sessions = Vec::new();
    let mut scan_errors = BTreeMap::new();
    for parser in parsers {
        match parser.scan_projected(&opts, true) {
            Ok(rows) => {
                for s in rows {
                    if !include_ignored && is_ignored_cwd(&s.cwd) {
                        continue;
                    }
                    if !cwd_matches_root(&s.cwd, root) {
                        continue;
                    }
                    if let Some(ref needle) = cwd_needle {
                        if !s.cwd.to_lowercase().contains(needle) {
                            continue;
                        }
                    }
                    if let Some(s_ts) = since {
                        if s.mtime < s_ts {
                            continue;
                        }
                    }
                    if let Some(u_ts) = until {
                        if s.mtime > u_ts {
                            continue;
                        }
                    }
                    sessions.push(s);
                }
            }
            Err(e) => {
                scan_errors.insert(parser.id().to_string(), e);
            }
        }
    }
    sessions.sort_by(|a, b| b.mtime.total_cmp(&a.mtime).then_with(|| a.id.cmp(&b.id)));
    Ok((sessions, scan_errors))
}

fn synthetic_session_from_node(
    node: &RelationTreeNode,
    parent: &SessionInfo,
) -> Option<SessionInfo> {
    let path = node.path.clone()?;
    let short_id: String = node.id.chars().take(8).collect();
    Some(SessionInfo {
        source: node.runtime.clone(),
        id: node.id.clone(),
        short_id,
        cwd: parent.cwd.clone(),
        cwd_display: parent.cwd_display.clone(),
        mtime: parent.mtime,
        display_time: parent.display_time.clone(),
        time_source: parent.time_source.clone(),
        event_time: parent.event_time,
        file_mtime: parent.file_mtime,
        size_bytes: std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
        size_kb: 0.0,
        native_title: None,
        fallback_title: String::new(),
        status_tag: String::new(),
        live: false,
        pid: None,
        pid_started_at: None,
        first_user_msg: String::new(),
        last_user_msg: String::new(),
        last_agent_msg: String::new(),
        last_msg_role: None,
        path,
        loop_count: None,
        completion_id: String::new(),
        terminal_error_kind: None,
        terminal_error_retryable: None,
        superseded_by: None,
        models: Vec::new(),
    })
}

fn collect_tree_sessions(
    root: &SessionInfo,
    all_sessions: &[SessionInfo],
) -> (RelationTree, Vec<SessionInfo>, usize) {
    let tree = resolve_relation_tree(&root.source, &root.id, &root.path, all_sessions);
    let mut resolved = Vec::new();
    let mut missing = 0usize;
    let mut seen = BTreeSet::new();

    fn walk(
        node: &RelationTreeNode,
        root_session: &SessionInfo,
        all_sessions: &[SessionInfo],
        seen: &mut BTreeSet<(String, String)>,
        out: &mut Vec<SessionInfo>,
        missing: &mut usize,
    ) {
        let key = (node.runtime.clone(), node.id.clone());
        if seen.insert(key) {
            if let Some(found) = all_sessions
                .iter()
                .find(|s| s.source == node.runtime && s.id == node.id)
            {
                out.push(found.clone());
            } else if let Some(syn) = synthetic_session_from_node(node, root_session) {
                out.push(syn);
            } else {
                *missing += 1;
            }
        }
        for child in &node.children {
            walk(child, root_session, all_sessions, seen, out, missing);
        }
    }

    walk(
        &tree.root,
        root,
        all_sessions,
        &mut seen,
        &mut resolved,
        &mut missing,
    );
    (tree, resolved, missing)
}

fn load_usage_observations_for_session(
    session: &SessionInfo,
) -> Option<Vec<seshkit_stats::usage::Observation>> {
    let path = Path::new(&session.path);
    match session.source.as_str() {
        "claude" => seshkit_stats::claude::read_observations(path),
        "codex" => seshkit_stats::codex::read_observations(path),
        "pi" => seshkit_stats::pi::read_observations(path, false),
        "antigravity" => seshkit_stats::antigravity::read_observations(path),
        "opencode" => seshkit_stats::opencode::read_observations(path, &session.id).ok(),
        _ => None,
    }
}

fn usage_totals_for_session(session: &SessionInfo) -> Option<(i64, i64, i64, i64)> {
    let obs = load_usage_observations_for_session(session)?;
    if obs.is_empty() {
        return None;
    }
    let recs = seshkit_stats::usage::reconcile(&obs);
    let mut input = 0i64;
    let mut output = 0i64;
    let mut cache_read = 0i64;
    let mut cache_write = 0i64;
    for r in &recs {
        if let Some(v) = r.normalized.input_total {
            input += v;
        }
        if let Some(v) = r.normalized.output_total {
            output += v;
        }
        if let Some(v) = r.normalized.cache_read {
            cache_read += v;
        }
        if let Some(v) = r.normalized.cache_write {
            cache_write += v;
        }
    }
    Some((input, output, cache_read, cache_write))
}

fn build_tree_rollup(
    sessions: &[SessionInfo],
    missing_sessions: usize,
    home: &Path,
    include_missing_cwd: bool,
    scan_limit: usize,
) -> Value {
    let mut total_tool_calls = 0usize;
    let mut saw_tool_data = false;
    let mut total_errors = 0usize;
    let mut total_input = 0i64;
    let mut total_output = 0i64;
    let mut total_cache_read = 0i64;
    let mut total_cache_write = 0i64;
    let mut saw_usage = false;
    let mut total_wall_ms = 0.0f64;
    let mut total_active_ms = 0.0f64;
    let mut saw_perf = false;

    for s in sessions {
        let calls = load_paired_calls_for_session(s);
        if !calls.is_empty() {
            saw_tool_data = true;
            total_tool_calls += calls.len();
            total_errors += calls
                .iter()
                .filter(|c| matches!(c.status, "error" | "denied" | "timeout"))
                .count();
        }
        if let Some((i, o, cr, cw)) = usage_totals_for_session(s) {
            saw_usage = true;
            total_input += i;
            total_output += o;
            total_cache_read += cr;
            total_cache_write += cw;
        }
        let pq = PerformanceQuery {
            home: home.to_path_buf(),
            session_ref: s.key(),
            detail: "summary".into(),
            limit: None,
            cursor: None,
            turn_id: None,
            message_id: None,
            scan_limit,
            include_missing_cwd,
        };
        if let Ok(pv) = run_performance_windowed(&pq, None) {
            let tb = &pv["summary"]["temporal_breakdown"];
            if let Some(w) = tb["wall_clock_ms"].as_f64() {
                saw_perf = true;
                total_wall_ms += w;
            }
            if let Some(a) = tb["agent_active_ms"].as_f64() {
                saw_perf = true;
                total_active_ms += a;
            }
        }
    }

    let coverage = if missing_sessions == 0 && (saw_usage || saw_tool_data) {
        "complete"
    } else if saw_usage || saw_tool_data || saw_perf {
        "partial"
    } else {
        "unknown"
    };

    json!({
        "session_count": sessions.len() + missing_sessions,
        "available_sessions": sessions.len(),
        "missing_sessions": missing_sessions,
        "total_tool_calls": saw_tool_data.then_some(total_tool_calls),
        "total_errors": saw_tool_data.then_some(total_errors),
        "total_input_tokens": saw_usage.then_some(total_input),
        "total_output_tokens": saw_usage.then_some(total_output),
        "total_cache_read_tokens": saw_usage.then_some(total_cache_read),
        "total_cache_write_tokens": saw_usage.then_some(total_cache_write),
        "total_wall_clock_ms": saw_perf.then_some(total_wall_ms),
        "total_agent_active_ms": saw_perf.then_some(total_active_ms),
        "coverage": coverage,
    })
}

fn parallel_map<T: Sync, U: Send>(
    items: &[T],
    max_workers: usize,
    f: impl Fn(&T) -> U + Sync,
) -> Vec<U> {
    if items.len() <= 1 || max_workers <= 1 {
        return items.iter().map(f).collect();
    }
    let workers = max_workers.min(items.len());
    let chunk_size = items.len().div_ceil(workers);
    let mut results: Vec<Vec<U>> = std::thread::scope(|scope| {
        let handles: Vec<_> = items
            .chunks(chunk_size)
            .map(|chunk| scope.spawn(|| chunk.iter().map(&f).collect::<Vec<U>>()))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("worker thread panicked"))
            .collect()
    });
    let mut out = Vec::with_capacity(items.len());
    for batch in results.drain(..) {
        out.extend(batch);
    }
    out
}

fn dedup_session_models(models: &[String]) -> Vec<String> {
    let has_slug = models.iter().any(|m| !m.contains(' ') && !m.contains('('));
    let mut out = Vec::new();
    for m in models {
        if has_slug && (m.contains(' ') || m.contains('(')) {
            continue;
        }
        if !out.contains(m) {
            out.push(m.clone());
        }
    }
    out
}

fn normalize_file_count_rows(arr: Option<&mut Value>) {
    let Some(items) = arr.and_then(Value::as_array_mut) else {
        return;
    };
    for item in items {
        if let Some(obj) = item.as_object_mut() {
            if !obj.contains_key("file_path") {
                if let Some(path) = obj.remove("path") {
                    obj.insert("file_path".into(), path);
                }
            }
        }
    }
}

fn normalize_file_footprint(mut fp: Value) -> Value {
    if let Some(obj) = fp.as_object_mut() {
        normalize_file_count_rows(obj.get_mut("edit_churn"));
        normalize_file_count_rows(obj.get_mut("re_read_files"));
    }
    fp
}

fn normalize_tool_call_record(mut call: Value) -> Value {
    if let Some(obj) = call.as_object_mut() {
        let call_id = obj
            .get("call_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        if !matches!(obj.get("evidence"), Some(Value::Object(_))) {
            obj.insert(
                "evidence".into(),
                json!({
                    "origin": "native",
                    "field": "tool_call",
                    "record": call_id,
                }),
            );
        }
        if let Some(ev) = obj.get("exit_code_evidence").cloned() {
            if let Some(s) = ev.as_str() {
                let origin = match s {
                    "native" => "native",
                    "parsed" | "inferred" => "inferred",
                    _ => "unknown",
                };
                obj.insert(
                    "exit_code_evidence".into(),
                    json!({
                        "origin": origin,
                        "field": "exit_code",
                        "record": call_id,
                    }),
                );
            }
        }
    }
    call
}

fn reshape_tools_report_to_schema(
    raw: Value,
    runtime: Option<&str>,
    session_id: Option<&str>,
) -> Value {
    let total_calls = raw["total_calls"].as_u64().unwrap_or(0);
    let scanned_sessions = raw["scanned_sessions"].as_u64().unwrap_or(0);
    let state = if total_calls > 0 {
        "available"
    } else {
        "empty"
    };
    let by_tool = raw.get("by_tool").cloned().unwrap_or_else(|| json!([]));
    let by_kind = raw.get("by_kind").cloned().unwrap_or_else(|| json!([]));
    let by_shell_error = raw
        .get("by_shell_error")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let retries = raw.get("retries").cloned().unwrap_or_else(|| {
        json!({
            "exact_duplicate_repeats": 0,
            "max_identical_streak": 0,
            "post_failure_retries": 0,
            "recovered_retries": 0,
        })
    });
    let file_footprint = normalize_file_footprint(
        raw.get("file_footprint")
            .cloned()
            .unwrap_or_else(|| json!({"unique_files_read": 0, "unique_files_written": 0})),
    );
    let bloat_top_outputs = raw
        .get("bloat_top_outputs")
        .cloned()
        .unwrap_or_else(|| json!([]));

    let mut ok_count = 0u64;
    let mut error_count = 0u64;
    let mut denied_count = 0u64;
    let mut timeout_count = 0u64;
    let mut unmatched_count = 0u64;
    if let Some(rows) = by_tool.as_array() {
        for r in rows {
            ok_count += r["ok_count"].as_u64().unwrap_or(0);
            error_count += r["error_count"].as_u64().unwrap_or(0);
            denied_count += r["denied_count"].as_u64().unwrap_or(0);
            timeout_count += r["timeout_count"].as_u64().unwrap_or(0);
            unmatched_count += r["unmatched_count"].as_u64().unwrap_or(0);
        }
    }

    let summary = raw
        .get("summary")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| {
            json!({
                "total_calls": total_calls,
                "ok_count": ok_count,
                "error_count": error_count,
                "denied_count": denied_count,
                "timeout_count": timeout_count,
                "unmatched_count": unmatched_count,
                "by_tool": by_tool,
                "by_kind": by_kind,
                "by_shell_error": by_shell_error,
                "retries": retries,
                "file_footprint": file_footprint,
                "bloat_top_outputs": bloat_top_outputs,
            })
        });

    let mut out = json!({
        "schema": TOOLS_SCHEMA_ID,
        "state": state,
        "coverage": if total_calls > 0 { "partial" } else { "not_recorded" },
        "session_count": scanned_sessions,
        "total_calls": total_calls,
        "summary": summary,
    });
    if let Some(rt) = runtime {
        out["runtime"] = json!(rt);
    }
    if let Some(sid) = session_id {
        out["session_id"] = json!(sid);
    }
    if let Some(Value::Array(calls)) = raw.get("calls") {
        let norm_calls: Vec<Value> = calls
            .iter()
            .cloned()
            .map(normalize_tool_call_record)
            .collect();
        out["calls"] = Value::Array(norm_calls);
    }
    out
}

fn load_eval_input_and_calls(session: &SessionInfo) -> (EvalSessionInput, Vec<PairedToolCall>) {
    let path = Path::new(&session.path);
    let session_ref = session.key();
    let activity_val = read_activity(&session.source, &session.id, path)
        .ok()
        .and_then(|snap| serde_json::to_value(snap).ok());
    let (mut input, calls) = match activity_val {
        Some(ref val) => {
            let mut inp = session_input_from_activity(
                &session_ref,
                &session.source,
                &session.id,
                &session.cwd,
                val,
            );
            inp.loop_count = session.loop_count;
            let paired =
                pair_calls_from_activity_json(val, &session_ref, &session.source, &session.cwd);
            (inp, paired)
        }
        None => (
            EvalSessionInput {
                session_ref,
                runtime: session.source.clone(),
                id: session.id.clone(),
                cwd: session.cwd.clone(),
                loop_count: session.loop_count,
                terminal_error_kind: session.terminal_error_kind.clone(),
                ..Default::default()
            },
            load_paired_calls_for_session(session),
        ),
    };
    if input.model_context_window.is_none() && session.source == "codex" {
        input.model_context_window = extract_codex_context_window(path);
    }
    if let Some(obs) = load_usage_observations_for_session(session) {
        if !obs.is_empty() {
            input.usage_records = Some(seshkit_stats::usage::reconcile(&obs));
        }
    }
    if input.terminal_error_kind.is_none() {
        input.terminal_error_kind = session.terminal_error_kind.clone();
    }
    (input, calls)
}

fn context_space_to_schema(cs: &ContextSpaceMetrics) -> Value {
    let step_points: Vec<Value> = cs
        .step_points
        .iter()
        .map(|p| {
            json!({
                "index": p.seq_or_index,
                "seq": (p.seq_or_index > 0).then_some(p.seq_or_index),
                "ts": p.ts,
                "model": p.model,
                "input_total": p.input_total,
                "input_uncached": p.input_uncached,
                "cache_read": p.cache_read,
                "cache_write": p.cache_write,
                "output_total": p.output_total,
                "reasoning": p.reasoning,
                "cache_hit_rate": p.cache_hit_rate,
                "cache_write_ratio": p.cache_write_ratio,
                "context_utilization": p.context_utilization,
            })
        })
        .collect();
    let cache_drop_events: Vec<Value> = cs
        .cache_drop_events
        .iter()
        .map(|d| {
            json!({
                "prev_index": d.prev_seq_or_index,
                "cur_index": d.cur_seq_or_index,
                "ts": d.cur_ts,
                "prev_cache_hit_rate": d.prev_cache_hit_rate,
                "cur_cache_hit_rate": d.cur_cache_hit_rate,
                "drop_magnitude": d.drop_delta,
                "cur_input_total": d.cur_input_total,
                "associated_compaction": d.associated_compaction,
            })
        })
        .collect();
    json!({
        "model_context_window": cs.model_context_window,
        "step_points": step_points,
        "peak_input_tokens": cs.peak_input_tokens,
        "peak_context_utilization": cs.peak_context_utilization,
        "mean_cache_hit_rate": cs.mean_cache_hit_rate,
        "reasoning_output_ratio": cs.reasoning_output_ratio,
        "cache_drop_events": cache_drop_events,
        "compaction_count": cs.compaction_count,
        "pre_compaction_peak_utilization": cs.pre_compaction_peak_utilization,
        "post_compaction_token_reduction_ratio": cs.post_compaction_token_reduction_ratio,
    })
}

fn trajectory_health_to_schema(th: &TrajectoryHealth) -> Value {
    let mut anti_patterns = Vec::new();
    if th.max_identical_tool_streak >= 3 {
        anti_patterns.push("stuck_in_loop");
    }
    if th.max_consecutive_tool_errors >= 3 {
        anti_patterns.push("consecutive_tool_errors");
    }
    if th.post_verification_edits > 0 {
        anti_patterns.push("post_verification_edits");
    }
    if th.verification_omission {
        anti_patterns.push("verification_omission");
    }
    if th.backtracking_count > 0 {
        anti_patterns.push("backtracking");
    }
    let pb = &th.phase_breakdown;
    let vm = &th.verbosity_metrics;
    json!({
        "max_identical_tool_streak": th.max_identical_tool_streak,
        "identical_repeat_calls": th.identical_repeat_calls,
        "max_consecutive_tool_errors": th.max_consecutive_tool_errors,
        "error_recovery_chains": th.error_recovery_chains,
        "median_recovery_calls": th.median_error_recovery_calls,
        "phase_breakdown": {
            "explore": { "count": pb.explore, "ratio": pb.explore_ratio },
            "implement": { "count": pb.implement, "ratio": pb.implement_ratio },
            "verify": { "count": pb.verify, "ratio": pb.verify_ratio },
            "other": { "count": pb.other, "ratio": pb.other_ratio },
        },
        "post_verification_edits": th.post_verification_edits,
        "verification_omission": th.verification_omission,
        "backtracking_count": th.backtracking_count,
        "anti_patterns": anti_patterns,
        "verbosity_metrics": {
            "assistant_turns": vm.assistant_turns,
            "total_assistant_chars": vm.total_assistant_chars,
            "median_assistant_chars": vm.median_assistant_chars,
            "total_thinking_chars": vm.total_thinking_chars,
            "thinking_to_visible_ratio": vm.thinking_to_visible_ratio,
            "text_only_assistant_turns": vm.text_only_assistant_turns,
        },
    })
}

fn tail_integrity_to_schema(ti: &TailIntegrity) -> Value {
    let ladder = &ti.evidence_ladder;
    let level = if ladder.has_visual_or_ui_check {
        "visual_or_ui_check"
    } else if ladder.has_passing_verification_after_last_edit {
        "passing_after_last_edit"
    } else if ladder.has_command_verification {
        "command_run"
    } else if ladder.has_edits {
        "edits_only"
    } else {
        "none"
    };
    let open_calls: Vec<Value> = ti
        .open_tool_calls
        .iter()
        .map(|c| {
            json!({
                "call_id": c.call_id,
                "name": c.name,
                "seq": (c.seq > 0).then_some(c.seq),
                "ts": c.ts,
            })
        })
        .collect();
    let unrec: Vec<Value> = ti
        .unrecovered_errors
        .iter()
        .map(|e| {
            let msg = e
                .message
                .clone()
                .or_else(|| e.error_kind.clone())
                .or_else(|| e.name.clone())
                .unwrap_or_else(|| "error".to_string());
            json!({
                "kind": e.error_kind,
                "call_id": e.call_id,
                "seq": (e.seq > 0).then_some(e.seq),
                "ts": e.ts,
                "message": msg,
            })
        })
        .collect();
    let last_human =
        if ti.last_substantive_human_turn_seq.is_some() || ti.last_substantive_human_ts.is_some() {
            json!({
                "seq": ti.last_substantive_human_turn_seq.filter(|s| *s > 0),
                "ts": ti.last_substantive_human_ts,
                "turn_id": Value::Null,
            })
        } else {
            Value::Null
        };
    json!({
        "open_tool_calls": open_calls,
        "unrecovered_errors": unrec,
        "verification_evidence_level": level,
        "evidence_ladder": {
            "has_edits": ladder.has_edits,
            "has_command_verification": ladder.has_command_verification,
            "has_passing_verification_after_last_edit": ladder.has_passing_verification_after_last_edit,
            "has_visual_or_ui_check": ladder.has_visual_or_ui_check,
            "terminal_status": ladder.terminal_status,
            "terminal_error_kind": ladder.terminal_error_kind,
        },
        "last_substantive_human_turn": last_human,
    })
}

fn intervention_summary_to_schema(is: &InterventionSummary) -> Value {
    let windows: Vec<Value> = is
        .windows
        .iter()
        .map(|w| {
            json!({
                "turn_index": w.turn_index,
                "turn_seq": (w.seq > 0).then_some(w.seq),
                "turn_id": Value::Null,
                "ts": w.ts,
                "pre": {
                    "elapsed_since_start_ms": w.pre.elapsed_since_start_ms,
                    "elapsed_since_prev_turn_ms": w.pre.elapsed_since_prev_turn_ms,
                    "tool_calls_before": w.pre.tool_calls_before,
                    "edited_files_before": w.pre.edited_files_before,
                    "edited_file_count_before": w.pre.edited_file_count_before,
                    "errors_before": w.pre.errors_before,
                    "tokens_before": w.pre.tokens_before,
                },
                "post": {
                    "time_to_first_action_ms": w.post.time_to_first_action_ms,
                    "edited_files_after": w.post.edited_files_after,
                    "tool_calls_after": w.post.tool_calls_after,
                    "recovered_previous_error": w.post.recovered_previous_error,
                    "further_human_interventions_remaining": w.post.further_human_interventions_remaining,
                },
            })
        })
        .collect();
    json!({
        "raw_user_turns": is.raw_user_turns,
        "clean_human_turns": is.clean_human_turns,
        "media_attached_human_turns": is.media_attached_human_turns,
        "windows": windows,
    })
}

fn collision_report_to_schema(cr: &CollisionReport) -> Value {
    let collisions: Vec<Value> = cr
        .collisions
        .iter()
        .map(|c| {
            let refs: Vec<String> = c.sessions.iter().map(|s| s.session_ref.clone()).collect();
            json!({
                "path": c.path,
                "sessions": refs,
                "session_details": c.sessions,
                "first_ts": c.first_ts,
                "last_ts": c.last_ts,
                "span_secs": c.span_secs,
                "write_count": c.write_count,
            })
        })
        .collect();
    json!({
        "window_secs": cr.window_secs,
        "collision_count": cr.collision_count,
        "affected_files": cr.affected_files,
        "affected_sessions": cr.affected_sessions,
        "collisions": collisions,
    })
}

fn redaction_meta(opts: &Option<RedactOptions>) -> Value {
    match opts {
        Some(o) => json!({
            "redact_secrets": o.redact_secrets,
            "redact_pii": o.redact_pii,
            "redact_home": o.redact_home,
            "metadata_only": o.metadata_only,
        }),
        None => json!({
            "redact_secrets": false,
            "redact_pii": false,
            "redact_home": false,
            "metadata_only": false,
        }),
    }
}

fn cmd_list(args: &ListArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let query = ListQuery {
        home: resolve_home(args.home.clone())?,
        runtime: args.runtime.clone(),
        status: args.status.clone(),
        cwd: args.cwd.clone(),
        root: args.root.clone(),
        include_ignored: args.include_ignored,
        live_only: args.live,
        limit: args.limit,
        top: args.top,
        include_missing_cwd: args.include_missing_cwd,
        compact,
        fields: args.fields.clone(),
    };
    Ok((run_list(&query)?, compact))
}

fn cmd_search(args: &SearchArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let query = SearchQuery {
        home: resolve_home(args.home.clone())?,
        keywords: args.keywords.clone(),
        runtime: args.runtime.clone(),
        deep: args.deep,
        live_only: args.live,
        limit: args.limit,
        top: args.top,
        include_missing_cwd: args.include_missing_cwd,
        compact,
        fields: args.fields.clone(),
    };
    Ok((run_search(&query)?, compact))
}

fn cmd_read_history(args: &ReadHistoryArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let data = match args.view {
        HistoryView::Conversation => {
            if args.limit_events.is_some() {
                return Err(ApiError::usage("--limit-events requires --view transcript"));
            }
            let messages = read_history(&args.runtime, &args.id, &args.path, args.include_errors)?
                .into_iter()
                .map(ConversationMessage::into_cli_json)
                .collect::<Vec<_>>();
            serde_json::json!({"messages": messages})
        }
        HistoryView::Activity => {
            if args.limit_events.is_some() || args.include_errors {
                return Err(ApiError::usage(
                    "--view activity does not accept --limit-events or --include-errors",
                ));
            }
            let snapshot =
                read_activity(&args.runtime, &args.id, std::path::Path::new(&args.path))?;
            let mut val = serde_json::to_value(snapshot)
                .map_err(|e| ApiError::new("serialization_failed", e.to_string(), EXIT_ERROR))?;
            if args.include_config {
                let fp =
                    read_session_config(&args.runtime, &args.id, std::path::Path::new(&args.path));
                if let Some(obj) = val.as_object_mut() {
                    obj.insert(
                        "config".to_string(),
                        serde_json::to_value(fp).unwrap_or(Value::Null),
                    );
                }
            }
            val
        }
        HistoryView::Relations => {
            if args.limit_events.is_some() || args.include_errors {
                return Err(ApiError::usage(
                    "--view relations does not accept --limit-events or --include-errors",
                ));
            }
            let relations = read_relations(&args.runtime, &args.id, &args.path)?;
            let mut val = serde_json::json!({"schema": RELATIONS_SCHEMA, "runtime": args.runtime, "id": args.id,
                "count": relations.len(), "relations": relations});
            if args.tree {
                let tree = resolve_relation_tree(&args.runtime, &args.id, &args.path, &[]);
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("tree".to_string(), tree.to_schema_value());
                }
            }
            val
        }
        HistoryView::MessageEvidence => {
            if args.limit_events.is_some() {
                return Err(ApiError::usage("--limit-events requires --view transcript"));
            }
            let messages =
                read_message_evidence(&args.runtime, &args.id, &args.path, args.include_errors)?;
            serde_json::json!({"schema": MESSAGE_EVIDENCE_SCHEMA, "runtime": args.runtime, "id": args.id,
                "count": messages.len(), "messages": messages})
        }
        HistoryView::Transcript => {
            if args.include_errors {
                return Err(ApiError::usage(
                    "--include-errors applies to message views; transcript preserves error events",
                ));
            }
            let events = load_events_at(&args.runtime, &args.id, &args.path, true)?;
            let total = events.len();
            let events = events
                .into_iter()
                .take(args.limit_events.unwrap_or(total))
                .map(TranscriptEvent::into_json)
                .collect::<Vec<_>>();
            serde_json::json!({
                "schema": TRANSCRIPT_SCHEMA_ID, "count": events.len(), "total": total,
                "truncated": events.len() < total, "events": events,
            })
        }
    };
    Ok((data, args.compact))
}

fn cmd_show(args: &ShowArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let query = ShowQuery {
        home: resolve_home(args.home.clone())?,
        session_ref: args.session.clone(),
        limit: args.limit,
        messages: args.messages,
        full: args.full,
        include_errors: args.include_errors,
        include_missing_cwd: args.include_missing_cwd,
        redact: resolve_redact_options(args.redact, args.metadata_only),
        compact,
        fields: args.fields.clone(),
        out: args.out.clone(),
    };
    Ok((run_show(&query)?, compact))
}

fn cmd_export_atif(args: &ExportArgs) -> ExitCode {
    let compact = args.compact || args.json;
    let home = match resolve_home(args.home.clone()) {
        Ok(h) => h,
        Err(e) => return emit_err(&e, compact),
    };
    let (since, until) =
        match parse_optional_time_bounds(args.since.as_deref(), args.until.as_deref()) {
            Ok(pair) => pair,
            Err(e) => return emit_err(&e, compact),
        };
    let (mut sessions, _scan_errors) = match scan_sessions_filtered(
        &home,
        args.runtime.as_deref(),
        args.limit,
        args.include_missing_cwd,
        args.include_ignored,
        args.root.as_deref(),
        args.cwd.as_deref(),
        since,
        until,
    ) {
        Ok(res) => res,
        Err(e) => return emit_err(&e, compact),
    };
    if let Some(ref st) = args.status {
        sessions.retain(|s| seshkit_core::models::status_label(&s.status_tag) == st.as_str());
    }
    sessions.sort_by(|a, b| a.mtime.total_cmp(&b.mtime));
    let redact =
        resolve_redact_options(args.redact, args.metadata_only).unwrap_or_else(RedactOptions::none);
    let atif_opts = AtifExportOptions {
        home: home.clone(),
        redact: redact.clone(),
        include_thinking: !redact.metadata_only,
        include_tool_outputs: !redact.metadata_only,
    };
    let mut all_records = Vec::new();
    let mut protected = Vec::new();
    let mut load_errors = Vec::new();
    for s in &sessions {
        if !s.path.is_empty() {
            protected.push(PathBuf::from(&s.path));
        }
        match export_session_atif_v2(s, &atif_opts) {
            Ok(mut recs) => all_records.append(&mut recs),
            Err(e) => load_errors.push(json!({
                "id": s.id,
                "runtime": s.source,
                "error": e.message,
            })),
        }
    }
    let ndjson = render_atif_ndjson(&all_records);
    if let Some(ref out_path) = args.out {
        return match write_safe_output_text(out_path, &home, &protected, &ndjson) {
            Ok((written, output_bytes)) => emit_ok(
                json!({
                    "format": "atif-v2",
                    "schema_version": seshkit_core::atif::ATIF_SCHEMA_VERSION,
                    "output_path": written.to_string_lossy(),
                    "output_bytes": output_bytes,
                    "session_count": sessions.len() - load_errors.len(),
                    "record_count": all_records.len(),
                    "load_error_count": load_errors.len(),
                }),
                compact,
            ),
            Err(e) => emit_err(&e, compact),
        };
    }
    use std::io::Write;
    let mut stdout = std::io::BufWriter::with_capacity(64 * 1024, std::io::stdout().lock());
    match stdout
        .write_all(ndjson.as_bytes())
        .and_then(|()| stdout.flush())
    {
        Ok(()) => ExitCode::from(EXIT_OK as u8),
        Err(e) => {
            eprintln!("seshkit: failed to write ATIF NDJSON: {e}");
            ExitCode::from(EXIT_ERROR as u8)
        }
    }
}

fn cmd_export(args: &ExportArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let (since, until) = parse_optional_time_bounds(args.since.as_deref(), args.until.as_deref())?;
    let query = ExportQuery {
        home: resolve_home(args.home.clone())?,
        runtime: args.runtime.clone(),
        since,
        until,
        status: args.status.clone(),
        cwd: args.cwd.clone(),
        root: args.root.clone(),
        include_ignored: args.include_ignored,
        limit: args.limit,
        include_errors: args.include_errors,
        include_missing_cwd: args.include_missing_cwd,
        redact: resolve_redact_options(args.redact, args.metadata_only),
        compact,
        out: args.out.clone(),
    };
    Ok((run_export(&query)?, compact))
}

fn cmd_share_atif(args: &ShareArgs) -> ExitCode {
    let compact = args.compact || args.json;
    let home = match resolve_home(args.home.clone()) {
        Ok(h) => h,
        Err(e) => return emit_err(&e, compact),
    };
    let opts = ScanOptions {
        limit: args.limit,
        include_missing_cwd: args.include_missing_cwd,
        home: home.clone(),
    };
    let session = match resolve_ref_projected(&args.session, &opts, false) {
        Ok(s) => s,
        Err(e) => return emit_err(&e, compact),
    };
    let redact =
        resolve_redact_options(args.redact, args.metadata_only).unwrap_or_else(RedactOptions::none);
    let atif_opts = AtifExportOptions {
        home: home.clone(),
        redact: redact.clone(),
        include_thinking: !redact.metadata_only,
        include_tool_outputs: !redact.metadata_only,
    };
    let records = match export_session_atif_v2(&session, &atif_opts) {
        Ok(r) => r,
        Err(e) => return emit_err(&e, compact),
    };
    let ndjson = render_atif_ndjson(&records);
    if let Some(ref out_path) = args.out {
        let protected = if session.path.is_empty() {
            Vec::new()
        } else {
            vec![PathBuf::from(&session.path)]
        };
        return match write_safe_output_text(out_path, &home, &protected, &ndjson) {
            Ok((written, output_bytes)) => emit_ok(
                json!({
                    "format": "atif-v2",
                    "schema_version": seshkit_core::atif::ATIF_SCHEMA_VERSION,
                    "session_ref": session.key(),
                    "output_path": written.to_string_lossy(),
                    "output_bytes": output_bytes,
                    "record_count": records.len(),
                }),
                compact,
            ),
            Err(e) => emit_err(&e, compact),
        };
    }
    use std::io::Write;
    let mut stdout = std::io::BufWriter::with_capacity(64 * 1024, std::io::stdout().lock());
    match stdout
        .write_all(ndjson.as_bytes())
        .and_then(|()| stdout.flush())
    {
        Ok(()) => ExitCode::from(EXIT_OK as u8),
        Err(e) => {
            eprintln!("seshkit: failed to write ATIF NDJSON: {e}");
            ExitCode::from(EXIT_ERROR as u8)
        }
    }
}

fn cmd_share(args: &ShareArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let home = resolve_home(args.home.clone())?;
    let redact = resolve_redact_options(args.redact, args.metadata_only);
    if let Some(ref ropts) = redact {
        let query = ShareQuery {
            home: home.clone(),
            session_ref: args.session.clone(),
            limit: args.limit,
            include_missing_cwd: args.include_missing_cwd,
            compact,
            out: None,
        };
        let mut payload = run_share(&query)?;
        redact_json_value(&mut payload, &home, ropts);
        if let Some(ref out_path) = args.out {
            let scan_opts = ScanOptions {
                limit: args.limit,
                include_missing_cwd: args.include_missing_cwd,
                home: home.clone(),
            };
            let session = resolve_ref_projected(&args.session, &scan_opts, false)?;
            let protected = if session.path.is_empty() {
                Vec::new()
            } else {
                vec![PathBuf::from(&session.path)]
            };
            let env = ok(&payload);
            let (written, output_bytes) =
                write_safe_output_json(out_path, &home, &protected, &env, compact)?;
            let mut summary = json!({
                "schema": TRANSCRIPT_SCHEMA_ID,
                "runtime": session.source,
                "id": session.id,
                "output_path": written.to_string_lossy(),
                "output_bytes": output_bytes,
                "event_count": payload["event_count"],
                "counts": payload["counts"],
                "events_omitted": true,
            });
            redact_json_value(&mut summary, &home, ropts);
            return Ok((summary, compact));
        }
        return Ok((payload, compact));
    }
    let query = ShareQuery {
        home,
        session_ref: args.session.clone(),
        limit: args.limit,
        include_missing_cwd: args.include_missing_cwd,
        compact,
        out: args.out.clone(),
    };
    Ok((run_share(&query)?, compact))
}

fn cmd_skills(args: &SkillsArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    if let Some(ref trig) = args.trigger {
        if !matches!(trig.as_str(), "explicit" | "auto" | "unknown") {
            return Err(ApiError::usage(
                "--trigger must be explicit, auto, or unknown",
            ));
        }
    }
    if !matches!(args.detail.as_str(), "summary" | "invocations") {
        return Err(ApiError::usage("--detail must be summary or invocations"));
    }
    let home = resolve_home(args.home.clone())?;
    let (since, until) = parse_optional_time_bounds(args.since.as_deref(), args.until.as_deref())?;

    if let Some(ref sref) = args.session {
        let opts = ScanOptions {
            limit: 200,
            include_missing_cwd: args.include_missing_cwd,
            home,
        };
        let session = resolve_ref_projected(sref, &opts, false)?;
        let (mut invs, available_skills) = load_session_skills(&session);
        if let Some(ref trig) = args.trigger {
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
        let mut payload = json!({
            "schema": SKILLS_SCHEMA_ID,
            "state": state,
            "runtime": session.source,
            "session_id": session.id,
            "invocations": invs,
            "summary": summary,
        });
        if !available_skills.is_empty() {
            payload["available_skills"] = json!(available_skills);
        }
        return Ok((payload, compact));
    }

    let (sessions, scan_errors) = scan_sessions_filtered(
        &home,
        args.runtime.as_deref(),
        args.limit,
        args.include_missing_cwd,
        args.include_ignored,
        args.root.as_deref(),
        None,
        since,
        until,
    )?;
    let per_session_skills = parallel_map(&sessions, 4, load_session_skills);
    let mut paired = Vec::new();
    let mut invocations_json = Vec::new();
    let mut avail_set = BTreeSet::new();
    for (s, (mut invs, avail)) in sessions.iter().zip(per_session_skills) {
        for sk in avail {
            avail_set.insert(sk);
        }
        if let Some(ref trig) = args.trigger {
            invs.retain(|i| i.trigger == trig.as_str());
        }
        for inv in invs {
            if args.detail == "invocations" {
                let mut v = serde_json::to_value(&inv).unwrap_or(Value::Null);
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("session_ref".into(), json!(s.key()));
                    obj.insert("runtime".into(), json!(s.source));
                }
                invocations_json.push(v);
            }
            paired.push((s.key(), s.source.clone(), inv));
        }
    }
    let summary = summarize_skills(&paired);
    let state = if paired.is_empty() {
        "empty"
    } else {
        "available"
    };
    let mut payload = json!({
        "schema": SKILLS_SCHEMA_ID,
        "state": state,
        "sessions_scanned": sessions.len(),
        "summary": summary,
    });
    if args.detail == "invocations" {
        payload["invocations"] = json!(invocations_json);
    }
    if !avail_set.is_empty() {
        payload["available_skills"] = json!(avail_set.into_iter().collect::<Vec<_>>());
    }
    if !scan_errors.is_empty() {
        payload["scan_errors"] = serde_json::to_value(scan_errors).unwrap_or_default();
    }
    Ok((payload, compact))
}

fn cmd_tools(args: &ToolsArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    if !matches!(args.detail.as_str(), "summary" | "calls") {
        return Err(ApiError::usage("--detail must be summary or calls"));
    }
    let home = resolve_home(args.home.clone())?;
    let (since, until) = parse_optional_time_bounds(args.since.as_deref(), args.until.as_deref())?;
    let include_calls = args.detail == "calls";
    let redact = resolve_redact_options(args.redact, args.metadata_only);

    let (mut payload, protected) = if let Some(ref sref) = args.session {
        let opts = ScanOptions {
            limit: args.limit.max(200),
            include_missing_cwd: args.include_missing_cwd,
            home: home.clone(),
        };
        let session = resolve_ref_projected(sref, &opts, false)?;
        let mut protected = Vec::new();
        let (sessions_to_scan, rel_tree_val, missing_count) = if args.include_subagents {
            let (all_sessions, _) = scan_sessions_filtered(
                &home,
                None,
                args.limit.max(200),
                args.include_missing_cwd,
                true,
                None,
                None,
                None,
                None,
            )?;
            let (tree, tree_sessions, missing) = collect_tree_sessions(&session, &all_sessions);
            (tree_sessions, Some(tree.to_schema_value()), missing)
        } else {
            (vec![session.clone()], None, 0)
        };
        let batches = parallel_map(&sessions_to_scan, 4, load_paired_calls_for_session);
        let mut all_calls: Vec<PairedToolCall> = Vec::new();
        for (s, batch) in sessions_to_scan.iter().zip(batches) {
            if !s.path.is_empty() {
                protected.push(PathBuf::from(&s.path));
            }
            all_calls.extend(batch);
        }
        let report = summarize_tools(&all_calls, sessions_to_scan.len(), include_calls);
        let raw_val = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
        let mut val =
            reshape_tools_report_to_schema(raw_val, Some(&session.source), Some(&session.id));
        if let Some(obj) = val.as_object_mut() {
            if let Some(tv) = rel_tree_val {
                obj.insert("relation_tree".into(), tv);
                obj.insert("subagent_sessions_missing".into(), json!(missing_count));
            }
        }
        (val, protected)
    } else {
        let (sessions, scan_errors) = scan_sessions_filtered(
            &home,
            args.runtime.as_deref(),
            args.limit,
            args.include_missing_cwd,
            args.include_ignored,
            args.root.as_deref(),
            None,
            since,
            until,
        )?;
        let protected: Vec<PathBuf> = sessions
            .iter()
            .filter(|s| !s.path.is_empty())
            .map(|s| PathBuf::from(&s.path))
            .collect();
        let batches = parallel_map(&sessions, 4, load_paired_calls_for_session);
        let mut all_calls = Vec::new();
        for batch in batches {
            all_calls.extend(batch);
        }
        let report = summarize_tools(&all_calls, sessions.len(), include_calls);
        let raw_val = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
        let mut val = reshape_tools_report_to_schema(raw_val, None, None);
        if let Some(obj) = val.as_object_mut() {
            if !scan_errors.is_empty() {
                obj.insert(
                    "scan_errors".into(),
                    serde_json::to_value(scan_errors).unwrap_or_default(),
                );
            }
        }
        (val, protected)
    };

    if let Some(ref ropts) = redact {
        if ropts.any_enabled() {
            redact_json_value(&mut payload, &home, ropts);
        }
    }
    if let Some(ref out_path) = args.out {
        let env = ok(&payload);
        let (written, output_bytes) =
            write_safe_output_json(out_path, &home, &protected, &env, compact)?;
        return Ok((
            json!({
                "schema": TOOLS_SCHEMA_ID,
                "output_path": written.to_string_lossy(),
                "output_bytes": output_bytes,
                "state": payload["state"],
                "session_count": payload["session_count"],
                "total_calls": payload["total_calls"],
            }),
            compact,
        ));
    }
    Ok((payload, compact))
}

fn cmd_mcp(args: &McpArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    if !matches!(args.detail.as_str(), "summary" | "invocations") {
        return Err(ApiError::usage("--detail must be summary or invocations"));
    }
    let home = resolve_home(args.home.clone())?;
    let (since, until) = parse_optional_time_bounds(args.since.as_deref(), args.until.as_deref())?;
    let known: BTreeSet<String> = args
        .known_servers
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let redact = resolve_redact_options(args.redact, false);

    let (mut payload, protected) = if let Some(ref sref) = args.session {
        let opts = ScanOptions {
            limit: args.limit.max(200),
            include_missing_cwd: args.include_missing_cwd,
            home: home.clone(),
        };
        let session = resolve_ref_projected(sref, &opts, false)?;
        let protected = if session.path.is_empty() {
            Vec::new()
        } else {
            vec![PathBuf::from(&session.path)]
        };
        if session.source == "cursor" {
            (
                json!({
                    "schema": MCP_SCHEMA_ID,
                    "state": "unsupported",
                    "reason": "encrypted_or_unmapped_store",
                    "runtime": session.source,
                    "session_id": session.id,
                    "invocations": [],
                    "summary": [],
                    "by_tool": [],
                }),
                protected,
            )
        } else {
            let invs = extract_mcp_for_session(&session, &known);
            let (summary, by_tool) = summarize_mcp(&invs);
            let state = if invs.is_empty() {
                "empty"
            } else {
                "available"
            };
            (
                json!({
                    "schema": MCP_SCHEMA_ID,
                    "state": state,
                    "runtime": session.source,
                    "session_id": session.id,
                    "invocations": if args.detail == "invocations" { json!(invs) } else { json!([]) },
                    "invocation_count": invs.len(),
                    "summary": summary,
                    "by_tool": by_tool,
                }),
                protected,
            )
        }
    } else {
        let (sessions, scan_errors) = scan_sessions_filtered(
            &home,
            args.runtime.as_deref(),
            args.limit,
            args.include_missing_cwd,
            args.include_ignored,
            args.root.as_deref(),
            None,
            since,
            until,
        )?;
        let protected: Vec<PathBuf> = sessions
            .iter()
            .filter(|s| !s.path.is_empty())
            .map(|s| PathBuf::from(&s.path))
            .collect();
        let mut excluded_runtimes = BTreeSet::new();
        let mut excluded_sessions = 0usize;
        let mut all_invs: Vec<McpInvocation> = Vec::new();
        let mut inv_rows = Vec::new();
        for s in &sessions {
            if s.source == "cursor" {
                excluded_runtimes.insert("cursor".to_string());
                excluded_sessions += 1;
                continue;
            }
            let invs = extract_mcp_for_session(s, &known);
            for inv in invs {
                if args.detail == "invocations" {
                    let mut v = serde_json::to_value(&inv).unwrap_or(Value::Null);
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("session_ref".into(), json!(s.key()));
                        obj.insert("runtime".into(), json!(s.source));
                    }
                    inv_rows.push(v);
                }
                all_invs.push(inv);
            }
        }
        let (summary, by_tool) = summarize_mcp(&all_invs);
        let state = if !all_invs.is_empty() {
            "available"
        } else if excluded_sessions > 0 && excluded_sessions == sessions.len() {
            "unsupported"
        } else {
            "empty"
        };
        let mut val = json!({
            "schema": MCP_SCHEMA_ID,
            "state": state,
            "sessions_scanned": sessions.len(),
            "excluded_sessions": excluded_sessions,
            "excluded_runtimes": excluded_runtimes
                .into_iter()
                .map(|rt| json!({"runtime": rt, "reason": "unsupported_native_format"}))
                .collect::<Vec<_>>(),
            "invocation_count": all_invs.len(),
            "invocations": inv_rows,
            "summary": summary,
            "by_tool": by_tool,
        });
        if !scan_errors.is_empty() {
            val["scan_errors"] = serde_json::to_value(scan_errors).unwrap_or_default();
        }
        (val, protected)
    };

    if let Some(ref ropts) = redact {
        if ropts.any_enabled() {
            redact_json_value(&mut payload, &home, ropts);
        }
    }
    if let Some(ref out_path) = args.out {
        let env = ok(&payload);
        let (written, output_bytes) =
            write_safe_output_json(out_path, &home, &protected, &env, compact)?;
        return Ok((
            json!({
                "schema": MCP_SCHEMA_ID,
                "output_path": written.to_string_lossy(),
                "output_bytes": output_bytes,
                "state": payload["state"],
                "invocation_count": payload["invocation_count"],
            }),
            compact,
        ));
    }
    Ok((payload, compact))
}

fn cmd_eval(args: &EvalArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let home = resolve_home(args.home.clone())?;
    let (since, until) = parse_optional_time_bounds(args.since.as_deref(), args.until.as_deref())?;
    if !args.collision_window.is_finite() || args.collision_window < 0.0 {
        return Err(ApiError::usage(
            "--collision-window must be a non-negative finite number",
        ));
    }
    let redact = resolve_redact_options(args.redact, args.metadata_only);
    let window_json = json!({
        "since": since,
        "until": until,
        "since_display": since.map(format_message_time),
        "until_display": until.map(format_message_time),
    });
    let filters_json = json!({
        "runtime": args.runtime,
        "cwd": args.cwd,
        "root": args.root,
        "include_ignored": args.include_ignored,
        "include_subagents": args.include_subagents,
    });

    let (mut payload, protected) = if let Some(ref sref) = args.session {
        let opts = ScanOptions {
            limit: args.limit.max(200),
            include_missing_cwd: args.include_missing_cwd,
            home: home.clone(),
        };
        let session = resolve_ref_projected(sref, &opts, true)?;
        let (all_sessions, scan_errors) = if args.include_subagents {
            scan_sessions_filtered(
                &home,
                None,
                args.limit.max(200),
                args.include_missing_cwd,
                true,
                None,
                None,
                None,
                None,
            )?
        } else {
            (Vec::new(), BTreeMap::new())
        };
        let (tree, tree_sessions, missing_count) = if args.include_subagents {
            collect_tree_sessions(&session, &all_sessions)
        } else {
            let t = resolve_relation_tree(&session.source, &session.id, &session.path, &[]);
            (t, vec![session.clone()], 0)
        };
        let protected: Vec<PathBuf> = tree_sessions
            .iter()
            .filter(|s| !s.path.is_empty())
            .map(|s| PathBuf::from(&s.path))
            .collect();
        let loaded = parallel_map(&tree_sessions, 4, load_eval_input_and_calls);
        let mut inputs = Vec::with_capacity(loaded.len());
        let mut all_calls = Vec::new();
        for (inp, calls) in loaded {
            inputs.push(inp);
            all_calls.extend(calls);
        }
        let batch = evaluate_sessions(&inputs, args.collision_window);
        let root_report = batch
            .sessions
            .iter()
            .find(|r| r.runtime == session.source && r.id == session.id)
            .or_else(|| batch.sessions.first());

        let tools_report = summarize_tools(&all_calls, tree_sessions.len(), false);
        let tools_val = serde_json::to_value(tools_report).unwrap_or_else(|_| json!({}));
        let norm_fp = normalize_file_footprint(
            tools_val
                .get("file_footprint")
                .cloned()
                .unwrap_or_else(|| json!({})),
        );

        let config_fp = read_session_config(&session.source, &session.id, Path::new(&session.path));
        let pq = PerformanceQuery {
            home: home.clone(),
            session_ref: session.key(),
            detail: "summary".into(),
            limit: None,
            cursor: None,
            turn_id: None,
            message_id: None,
            scan_limit: args.limit.max(200),
            include_missing_cwd: args.include_missing_cwd,
        };
        let temporal_breakdown = run_performance_windowed(&pq, None)
            .ok()
            .and_then(|v| v["summary"]["temporal_breakdown"].as_object().cloned())
            .map(Value::Object)
            .unwrap_or(Value::Null);

        let tree_rollup = if args.include_subagents {
            build_tree_rollup(
                &tree_sessions,
                missing_count,
                &home,
                args.include_missing_cwd,
                args.limit.max(200),
            )
        } else {
            Value::Null
        };

        let mut val = json!({
            "schema": "seshkit.eval-summary/v1",
            "state": if root_report.is_some() { "available" } else { "empty" },
            "scope": "session",
            "coverage": "partial",
            "session_ref": session.key(),
            "runtime": session.source,
            "window": window_json,
            "filters": filters_json,
            "redaction": redaction_meta(&redact),
            "config_fingerprint": config_fp,
            "temporal_breakdown": temporal_breakdown,
            "tool_output_bloat": tools_val.get("bloat_top_outputs").cloned().unwrap_or_else(|| json!([])),
            "file_footprint": norm_fp,
            "relation_tree": tree.to_schema_value(),
            "collisions": collision_report_to_schema(&batch.collisions),
        });
        if let Some(rr) = root_report {
            val["context_space"] = context_space_to_schema(&rr.context_space);
            val["trajectory_health"] = trajectory_health_to_schema(&rr.trajectory_health);
            val["tail_integrity"] = tail_integrity_to_schema(&rr.tail_integrity);
            val["intervention_summary"] = intervention_summary_to_schema(&rr.interventions);
        }
        if !tree_rollup.is_null() {
            val["tree_rollup"] = tree_rollup;
        }
        if !scan_errors.is_empty() {
            val["scan_errors"] = serde_json::to_value(scan_errors).unwrap_or_default();
        }
        (val, protected)
    } else {
        let (sessions, scan_errors) = scan_sessions_filtered(
            &home,
            args.runtime.as_deref(),
            args.limit,
            args.include_missing_cwd,
            args.include_ignored,
            args.root.as_deref(),
            args.cwd.as_deref(),
            since,
            until,
        )?;
        let protected: Vec<PathBuf> = sessions
            .iter()
            .filter(|s| !s.path.is_empty())
            .map(|s| PathBuf::from(&s.path))
            .collect();
        let loaded = parallel_map(&sessions, 4, load_eval_input_and_calls);
        let mut inputs = Vec::with_capacity(loaded.len());
        let mut all_calls = Vec::new();
        for (inp, calls) in loaded {
            inputs.push(inp);
            all_calls.extend(calls);
        }
        let batch = evaluate_sessions(&inputs, args.collision_window);
        let tools_report = summarize_tools(&all_calls, sessions.len(), false);
        let tools_val = serde_json::to_value(tools_report).unwrap_or_else(|_| json!({}));
        let norm_fp = normalize_file_footprint(
            tools_val
                .get("file_footprint")
                .cloned()
                .unwrap_or_else(|| json!({})),
        );

        let mut dedup_by_model: BTreeMap<String, usize> = BTreeMap::new();
        let session_entries: Vec<Value> = batch
            .sessions
            .iter()
            .map(|r| {
                let models = dedup_session_models(&r.models);
                for m in &models {
                    *dedup_by_model.entry(m.clone()).or_insert(0) += 1;
                }
                json!({
                    "runtime": r.runtime,
                    "id": r.id,
                    "cwd": if r.cwd.is_empty() { Value::Null } else { json!(r.cwd) },
                    "model": models.first().cloned(),
                    "loop_count": r.loop_count,
                    "terminal_status": r.tail_integrity.evidence_ladder.terminal_status,
                    "terminal_error_kind": r.tail_integrity.evidence_ladder.terminal_error_kind,
                    "context_space": context_space_to_schema(&r.context_space),
                    "trajectory_health": trajectory_health_to_schema(&r.trajectory_health),
                    "tail_integrity": tail_integrity_to_schema(&r.tail_integrity),
                    "intervention_summary": intervention_summary_to_schema(&r.interventions),
                })
            })
            .collect();
        let t = &batch.totals;
        let totals_json = json!({
            "session_count": t.session_count,
            "by_runtime": t.by_runtime,
            "by_model": dedup_by_model,
            "by_terminal_status": t.by_terminal_status,
            "by_error_kind": t.by_error_kind,
            "median_loops": t.median_loops,
            "p90_loops": t.p90_loops,
            "verification_omission_rate": t.verification_omission_rate,
            "mean_cache_hit_rate": t.mean_cache_hit_rate,
            "total_collisions": t.total_collisions,
        });
        let mut val = json!({
            "schema": "seshkit.eval-summary/v1",
            "state": if session_entries.is_empty() { "empty" } else { "available" },
            "scope": "batch",
            "coverage": if session_entries.is_empty() { "not_recorded" } else { "partial" },
            "session_ref": Value::Null,
            "window": window_json,
            "filters": filters_json,
            "redaction": redaction_meta(&redact),
            "tool_output_bloat": tools_val.get("bloat_top_outputs").cloned().unwrap_or_else(|| json!([])),
            "file_footprint": norm_fp,
            "collisions": collision_report_to_schema(&batch.collisions),
            "sessions": session_entries,
            "totals": totals_json,
        });
        if !scan_errors.is_empty() {
            val["scan_errors"] = serde_json::to_value(scan_errors).unwrap_or_default();
        }
        (val, protected)
    };

    if let Some(ref ropts) = redact {
        if ropts.any_enabled() {
            redact_json_value(&mut payload, &home, ropts);
        }
    }
    if let Some(ref out_path) = args.out {
        let env = ok(&payload);
        let (written, output_bytes) =
            write_safe_output_json(out_path, &home, &protected, &env, compact)?;
        return Ok((
            json!({
                "schema": "seshkit.eval-summary/v1",
                "scope": payload["scope"],
                "state": payload["state"],
                "output_path": written.to_string_lossy(),
                "output_bytes": output_bytes,
            }),
            compact,
        ));
    }
    Ok((payload, compact))
}

fn cmd_verify(args: &VerifyArgs) -> Result<(serde_json::Value, bool, i32), ApiError> {
    if args.sample < 0 {
        return Err(ApiError::usage("--sample must be zero or greater"));
    }
    let compact = args.compact || args.json;
    let query = VerifyQuery {
        home: resolve_home(args.home.clone())?,
        runtimes: args.runtime.clone(),
        sample: args.sample as usize,
        include_missing_cwd: args.include_missing_cwd,
    };
    let (report, passed) = run_verify(&query)?;
    Ok((report, compact, if passed { EXIT_OK } else { EXIT_ERROR }))
}

fn cmd_usage(args: &UsageArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let home = resolve_home(args.home.clone())?;
    let query = UsageQuery {
        home: home.clone(),
        session_ref: args.session.clone(),
        detail: args.detail.clone(),
        limit: args.limit,
        cursor: args.cursor.clone(),
        turn_id: args.turn_id.clone(),
        message_id: args.message_id.clone(),
        models: args.models.clone(),
        active_branch: args.view == "active-branch",
        scan_limit: args.scan_limit,
        include_missing_cwd: args.include_missing_cwd,
    };
    let mut payload = run_usage(&query)?;
    if args.include_subagents {
        let opts = ScanOptions {
            limit: args.scan_limit,
            include_missing_cwd: args.include_missing_cwd,
            home: home.clone(),
        };
        let session = resolve_ref_projected(&args.session, &opts, false)?;
        let (all_sessions, _) = scan_sessions_filtered(
            &home,
            None,
            args.scan_limit,
            args.include_missing_cwd,
            true,
            None,
            None,
            None,
            None,
        )?;
        let (tree, tree_sessions, missing_count) = collect_tree_sessions(&session, &all_sessions);
        let rollup = build_tree_rollup(
            &tree_sessions,
            missing_count,
            &home,
            args.include_missing_cwd,
            args.scan_limit,
        );
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("relation_tree".into(), tree.to_schema_value());
            obj.insert("tree_rollup".into(), rollup);
        }
    }
    Ok((payload, compact))
}

fn cmd_performance(args: &PerformanceArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let (after_ts, before_ts) =
        parse_optional_time_bounds(args.after_ts.as_deref(), args.before_ts.as_deref())?;
    let window = if args.after_seq.is_some()
        || args.before_seq.is_some()
        || after_ts.is_some()
        || before_ts.is_some()
    {
        Some(PerformanceWindow {
            after_ts,
            before_ts,
            after_seq: args.after_seq,
            before_seq: args.before_seq,
        })
    } else {
        None
    };
    let query = PerformanceQuery {
        home: resolve_home(args.home.clone())?,
        session_ref: args.session.clone(),
        detail: args.detail.clone(),
        limit: args.limit,
        cursor: args.cursor.clone(),
        turn_id: args.turn_id.clone(),
        message_id: args.message_id.clone(),
        scan_limit: args.scan_limit,
        include_missing_cwd: args.include_missing_cwd,
    };
    Ok((run_performance_windowed(&query, window)?, compact))
}

fn cmd_upgrade(args: &UpgradeArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let query = UpgradeQuery {
        dry_run: args.dry_run,
        offline: args.offline,
    };
    Ok((run_upgrade(&query)?, compact))
}

fn cmd_stream(args: &StreamArgs) -> ExitCode {
    let home = match resolve_home(args.home.clone()) {
        Ok(h) => h,
        Err(e) => {
            let rec = stream_error_record(&args.session, &e);
            if let Ok(line) = serde_json::to_string(&rec) {
                println!("{line}");
            }
            return ExitCode::from(e.exit_code as u8);
        }
    };
    let query = StreamQuery {
        home,
        session_ref: args.session.clone(),
        once: args.once,
        unbounded: args.unbounded,
        timeout_secs: args.timeout,
        max_events: args.max_events,
        max_records: args.max_records,
        max_bytes: args.max_bytes,
        poll_interval_ms: args
            .interval
            .map_or(args.poll_interval_ms, |s| (s * 1000.0) as u64),
        polls: args.polls.map(|n| n as usize),
        cursor: args.cursor.clone(),
        scan_limit: args.limit,
        include_missing_cwd: args.include_missing_cwd,
    };
    let mut stdout = std::io::stdout().lock();
    match run_stream(&query, &mut stdout) {
        Ok(()) => ExitCode::from(EXIT_OK as u8),
        Err(e) => {
            let rec = stream_error_record(&args.session, &e);
            if let Ok(line) = serde_json::to_string(&rec) {
                println!("{line}");
            }
            ExitCode::from(e.exit_code as u8)
        }
    }
}

fn cmd_version(args: &VersionArgs) -> Result<(serde_json::Value, bool), ApiError> {
    Ok((
        serde_json::json!({
            "name": "seshkit",
            "version": TOOL_VERSION,
        }),
        args.compact || args.json,
    ))
}

fn cmd_describe(args: &DescribeArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let data = match &args.command {
        Some(target) => describe_command(target)?,
        None => describe_all(),
    };
    Ok((data, false))
}

fn cmd_stats(args: &StatsArgs) -> Result<(serde_json::Value, bool), ApiError> {
    if args.detail != "summary" {
        return Err(ApiError::usage("--detail v1 supports summary only"));
    }
    if args.limit.is_some() || args.cursor.is_some() {
        return Err(ApiError::usage(
            "--limit/--cursor are only valid with --detail <kind>; v1 supports summary only",
        ));
    }
    let by = match args.by.as_str() {
        "session" => StatsGroupBy::Session,
        "project" => StatsGroupBy::Project,
        _ => return Err(ApiError::usage("--by must be session or project")),
    };
    let top = match args.top {
        Some(n) if n < 0 => return Err(ApiError::usage("--top must be zero or greater")),
        Some(n) => Some(n as usize),
        None => None,
    };

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);

    let since = if args.since.is_empty() {
        now - STATS_DEFAULT_SINCE_SECONDS
    } else {
        parse_time_bound(&args.since, false, now)?
    };
    let until = match &args.until {
        Some(raw) => parse_time_bound(raw, true, now)?,
        None => now,
    };
    if since > until {
        return Err(ApiError::usage("since is later than until"));
    }

    let home = resolve_home(args.home.clone())?;
    let data = if args.include_ignored || args.root.is_some() {
        let prev_env = std::env::var_os("SESHKIT_INCLUDE_EPHEMERAL");
        if args.include_ignored {
            std::env::set_var("SESHKIT_INCLUDE_EPHEMERAL", "1");
        }
        let window = Window {
            start: since,
            end: until,
            full: false,
        };
        let raw_sessions = collect(&home, &window);
        if args.include_ignored {
            match prev_env {
                Some(v) => std::env::set_var("SESHKIT_INCLUDE_EPHEMERAL", v),
                None => std::env::remove_var("SESHKIT_INCLUDE_EPHEMERAL"),
            }
        }
        let cwd_needle = args.cwd.as_deref().map(str::to_lowercase);
        let mut summaries: Vec<SessionSummary> = Vec::new();
        let mut clipped_all: Vec<(f64, f64)> = Vec::new();
        for raw in raw_sessions {
            let cwd = raw.cwd.unwrap_or_default();
            if !args.include_missing_cwd && (cwd.is_empty() || !Path::new(&cwd).is_dir()) {
                continue;
            }
            if let Some(reason) = raw.excluded {
                if !((args.include_missing_cwd && reason == "missing_cwd")
                    || (args.include_ignored && reason == "ephemeral_marker"))
                {
                    continue;
                }
            }
            if !cwd_matches_root(&cwd, args.root.as_deref()) {
                continue;
            }
            if let Some(ref needle) = cwd_needle {
                if !cwd.to_lowercase().contains(needle) {
                    continue;
                }
            }
            let cwd_display = seshkit_core::models::display_cwd(&cwd, &home);
            let short_id: String = raw.id.chars().take(8).collect();
            let summary = summarize_session(
                raw.runtime.id(),
                &raw.id,
                &short_id,
                &cwd,
                &cwd_display,
                &raw.activity,
                since,
                until,
                raw.excluded.map(str::to_string),
                "complete",
            );
            if summary.activity_count == 0 || summary.intervals.is_empty() {
                continue;
            }
            clipped_all.extend_from_slice(&summary.intervals);
            summaries.push(summary);
        }
        summaries.sort_by(|a, b| {
            b.active_seconds
                .total_cmp(&a.active_seconds)
                .then_with(|| a.id.cmp(&b.id))
        });
        let totals = StatsTotals {
            session_count: summaries.len(),
            active_seconds_sum: summaries.iter().map(|s| s.active_seconds).sum(),
            active_seconds_union: union_seconds(&clipped_all),
        };
        let (rows_key, rows_val) = match by {
            StatsGroupBy::Session => {
                let mut rows = summaries;
                if let Some(n) = top {
                    rows.truncate(n);
                }
                ("sessions", serde_json::to_value(rows).unwrap_or_default())
            }
            StatsGroupBy::Project => {
                let mut rows = rollup_projects(&summaries);
                rows.sort_by(|a, b| {
                    b.active_seconds_sum
                        .total_cmp(&a.active_seconds_sum)
                        .then_with(|| a.cwd.cmp(&b.cwd))
                });
                if let Some(n) = top {
                    rows.truncate(n);
                }
                ("projects", serde_json::to_value(rows).unwrap_or_default())
            }
        };
        let mut out = json!({
            "schema": STATS_SCHEMA_ID,
            "backend": "native",
            "window": StatsWindow {
                since,
                until,
                since_display: format_message_time(since),
                until_display: format_message_time(until),
            },
            "params": StatsParams {
                active_gap: ACTIVE_GAP,
                event_tail: EVENT_TAIL,
            },
            "by": by.as_str(),
            "totals": totals,
        });
        out[rows_key] = rows_val;
        out
    } else {
        let query = StatsQuery {
            home: &home,
            since,
            until,
            by,
            top,
            cwd_filter: args.cwd.as_deref(),
            include_missing_cwd: args.include_missing_cwd,
        };
        build_stats_ledger(&query)
    };
    Ok((data, args.compact || args.json))
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().collect();
    let compact_fallback = compact_requested(&argv);

    let cli = match Cli::try_parse_from(&argv) {
        Ok(cli) => cli,
        Err(e) => match e.kind() {
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
                let _ = e.print();
                return ExitCode::from(EXIT_OK as u8);
            }
            _ => {
                let message = e
                    .to_string()
                    .lines()
                    .next()
                    .unwrap_or("invalid arguments")
                    .trim_start_matches("error: ")
                    .to_string();
                let api_err = ApiError::new("usage_error", message, EXIT_USAGE)
                    .with_hint("run seshkit describe or seshkit describe <command>")
                    .with_next_commands(["seshkit describe"]);
                return emit_err(&api_err, compact_fallback);
            }
        },
    };

    if let Commands::Verify(args) = &cli.command {
        return match cmd_verify(args) {
            Ok((data, compact, code)) => emit_snapshot(&ok(data), compact, code),
            Err(e) => emit_err(&e, compact_fallback),
        };
    }

    if let Commands::Stream(args) = &cli.command {
        return cmd_stream(args);
    }

    if let Commands::Share(args) = &cli.command {
        if args.format == OutputFormat::AtifV2 {
            return cmd_share_atif(args);
        }
    }

    if let Commands::Export(args) = &cli.command {
        if args.format == OutputFormat::AtifV2 {
            return cmd_export_atif(args);
        }
    }

    let result = match &cli.command {
        Commands::List(args) => cmd_list(args),
        Commands::Search(args) => cmd_search(args),
        Commands::Show(args) => cmd_show(args),
        Commands::ReadHistory(args) => cmd_read_history(args),
        Commands::Version(args) => cmd_version(args),
        Commands::Describe(args) => cmd_describe(args),
        Commands::Stats(args) => cmd_stats(args),
        Commands::Export(args) => cmd_export(args),
        Commands::Share(args) => cmd_share(args),
        Commands::Skills(args) => cmd_skills(args),
        Commands::Tools(args) => cmd_tools(args),
        Commands::Mcp(args) => cmd_mcp(args),
        Commands::Eval(args) => cmd_eval(args),
        Commands::Usage(args) => cmd_usage(args),
        Commands::Performance(args) => cmd_performance(args),
        Commands::Upgrade(args) => cmd_upgrade(args),
        Commands::Verify(_) | Commands::Stream(_) => unreachable!(),
    };

    match result {
        Ok((data, compact)) => emit_ok(data, compact),
        Err(e) => emit_err(&e, compact_fallback),
    }
}
