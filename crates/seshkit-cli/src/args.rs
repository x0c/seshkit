//! Clap CLI argument definitions for `seshkit`.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use seshkit_core::TOOL_VERSION;
use seshkit_stats::collisions::DEFAULT_COLLISION_WINDOW_SECS;

pub(crate) const STATS_DEFAULT_SINCE_SECONDS: f64 = 7.0 * 86_400.0;

#[derive(Debug, Parser)]
#[command(
    name = "seshkit",
    version = TOOL_VERSION,
    about = "Read/parse/export local coding-agent sessions",
    disable_version_flag = false
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Commands,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Commands {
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
pub(crate) struct ListArgs {
    /// Limit to one runtime (e.g. claude, codex, pi)
    #[arg(long)]
    pub(crate) runtime: Option<String>,
    /// Filter by status (done, pending, aborted, unknown)
    #[arg(long)]
    pub(crate) status: Option<String>,
    /// Substring filter on session cwd
    #[arg(long)]
    pub(crate) cwd: Option<String>,
    /// Filter sessions under a workspace root path prefix
    #[arg(long)]
    pub(crate) root: Option<String>,
    /// Include workspaces containing a .seshkit-ignore marker
    #[arg(long)]
    pub(crate) include_ignored: bool,
    /// Only return live sessions
    #[arg(long)]
    pub(crate) live: bool,
    /// Per-runtime scan depth (default 50)
    #[arg(long, default_value_t = 50)]
    pub(crate) limit: usize,
    /// Return at most N sessions after sorting
    #[arg(long)]
    pub(crate) top: Option<usize>,
    /// Comma-separated field projection
    #[arg(long)]
    pub(crate) fields: Option<String>,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    pub(crate) include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    pub(crate) home: Option<PathBuf>,
    /// Single-line compact JSON output with default compact fields
    #[arg(long)]
    pub(crate) compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct SearchArgs {
    /// One or more keywords to match (all must match)
    pub(crate) keywords: Vec<String>,
    /// Limit to one runtime
    #[arg(long)]
    pub(crate) runtime: Option<String>,
    /// Search full conversation text when title/preview does not match
    #[arg(long)]
    pub(crate) deep: bool,
    /// Only return live sessions
    #[arg(long)]
    pub(crate) live: bool,
    /// Per-runtime scan depth (default 100)
    #[arg(long, default_value_t = 100)]
    pub(crate) limit: usize,
    /// Return at most N results after sorting
    #[arg(long)]
    pub(crate) top: Option<usize>,
    /// Comma-separated field projection
    #[arg(long)]
    pub(crate) fields: Option<String>,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    pub(crate) include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    pub(crate) home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    pub(crate) compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum HistoryView {
    Conversation,
    Transcript,
    MessageEvidence,
    Relations,
    Activity,
}

#[derive(Debug, Args)]
pub(crate) struct ReadHistoryArgs {
    /// Runtime identifier, such as pi or opencode
    #[arg(long)]
    pub(crate) runtime: String,
    /// Full native session ID (used to select rows in shared databases)
    #[arg(long)]
    pub(crate) id: String,
    /// Trusted native history path, as returned by list
    #[arg(long)]
    pub(crate) path: String,
    /// Choose conversation, transcript, message evidence, session relations, or activity
    #[arg(long, value_enum, default_value = "conversation")]
    pub(crate) view: HistoryView,
    /// Return the first N transcript events
    #[arg(long)]
    pub(crate) limit_events: Option<usize>,
    /// Include error-only turns in conversation output
    #[arg(long)]
    pub(crate) include_errors: bool,
    /// Include recursive relation tree when --view relations is selected
    #[arg(long)]
    pub(crate) tree: bool,
    /// Include session config fingerprint when --view activity is selected
    #[arg(long)]
    pub(crate) include_config: bool,
    /// Single-line JSON output
    #[arg(long, alias = "json")]
    pub(crate) compact: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum OutputFormat {
    Json,
    #[value(name = "atif-v2")]
    AtifV2,
}

#[derive(Debug, Args)]
pub(crate) struct ShowArgs {
    /// Session reference (runtime:id, full id, or unique prefix)
    pub(crate) session: String,
    /// Number of trailing messages to show (default 20; ignored when --full)
    #[arg(long)]
    pub(crate) messages: Option<usize>,
    /// Return all conversation messages
    #[arg(long)]
    pub(crate) full: bool,
    /// Include error-only turns in conversation output
    #[arg(long)]
    pub(crate) include_errors: bool,
    /// Per-runtime scan depth for reference resolution (default 200)
    #[arg(long, default_value_t = 200)]
    pub(crate) limit: usize,
    /// Comma-separated field projection
    #[arg(long)]
    pub(crate) fields: Option<String>,
    /// Write full payload atomically to a JSON file
    #[arg(long)]
    pub(crate) out: Option<PathBuf>,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    pub(crate) include_missing_cwd: bool,
    /// Redact secrets, PII, and home paths in output
    #[arg(long)]
    pub(crate) redact: bool,
    /// Strip message/tool prose and raw payloads while preserving metadata and byte sizes
    #[arg(long)]
    pub(crate) metadata_only: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    pub(crate) home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    pub(crate) compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct ExportArgs {
    /// Start time bound (YYYY-MM-DD, 'YYYY-MM-DD HH:MM', 7d/24h/30m, or unix timestamp)
    #[arg(long)]
    pub(crate) since: Option<String>,
    /// End time bound (same formats as --since)
    #[arg(long)]
    pub(crate) until: Option<String>,
    /// Limit to one runtime
    #[arg(long)]
    pub(crate) runtime: Option<String>,
    /// Filter by status (done, pending, aborted, unknown)
    #[arg(long)]
    pub(crate) status: Option<String>,
    /// Substring filter on session cwd
    #[arg(long)]
    pub(crate) cwd: Option<String>,
    /// Filter sessions under a workspace root path prefix
    #[arg(long)]
    pub(crate) root: Option<String>,
    /// Include workspaces containing a .seshkit-ignore marker
    #[arg(long)]
    pub(crate) include_ignored: bool,
    /// Output format (json or atif-v2 NDJSON)
    #[arg(long, value_enum, default_value = "json")]
    pub(crate) format: OutputFormat,
    /// Per-runtime scan depth (default 100)
    #[arg(long, default_value_t = 100)]
    pub(crate) limit: usize,
    /// Include error-only turns in exported conversations
    #[arg(long)]
    pub(crate) include_errors: bool,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    pub(crate) include_missing_cwd: bool,
    /// Redact secrets, PII, and home paths in output
    #[arg(long)]
    pub(crate) redact: bool,
    /// Strip message/tool prose and raw payloads while preserving metadata and byte sizes
    #[arg(long)]
    pub(crate) metadata_only: bool,
    /// Write exported output atomically to a file
    #[arg(long)]
    pub(crate) out: Option<PathBuf>,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    pub(crate) home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    pub(crate) compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct ShareArgs {
    /// Session reference (runtime:id, full id, or unique prefix)
    pub(crate) session: String,
    /// Output format (json or atif-v2 NDJSON)
    #[arg(long, value_enum, default_value = "json")]
    pub(crate) format: OutputFormat,
    /// Per-runtime scan depth for reference resolution (default 200)
    #[arg(long, default_value_t = 200)]
    pub(crate) limit: usize,
    /// Write unified transcript output atomically to a file
    #[arg(long)]
    pub(crate) out: Option<PathBuf>,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    pub(crate) include_missing_cwd: bool,
    /// Redact secrets, PII, and home paths in output
    #[arg(long)]
    pub(crate) redact: bool,
    /// Strip message/tool prose and raw payloads while preserving metadata and byte sizes
    #[arg(long)]
    pub(crate) metadata_only: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    pub(crate) home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    pub(crate) compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct SkillsArgs {
    /// Optional session reference (omit to scan and summarize across sessions)
    pub(crate) session: Option<String>,
    /// Limit scan to one runtime
    #[arg(long)]
    pub(crate) runtime: Option<String>,
    /// Filter by trigger kind (explicit, auto, unknown)
    #[arg(long)]
    pub(crate) trigger: Option<String>,
    /// Summary or invocations detail mode
    #[arg(long, default_value = "summary")]
    pub(crate) detail: String,
    /// Start time bound
    #[arg(long)]
    pub(crate) since: Option<String>,
    /// End time bound
    #[arg(long)]
    pub(crate) until: Option<String>,
    /// Filter sessions under a workspace root path prefix
    #[arg(long)]
    pub(crate) root: Option<String>,
    /// Include workspaces containing a .seshkit-ignore marker
    #[arg(long)]
    pub(crate) include_ignored: bool,
    /// Per-runtime scan depth (default 50)
    #[arg(long, default_value_t = 50)]
    pub(crate) limit: usize,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    pub(crate) include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    pub(crate) home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    pub(crate) compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct ToolsArgs {
    /// Optional session reference (omit to scan and summarize across sessions)
    pub(crate) session: Option<String>,
    /// Limit scan to one runtime
    #[arg(long)]
    pub(crate) runtime: Option<String>,
    /// Start time bound
    #[arg(long)]
    pub(crate) since: Option<String>,
    /// End time bound
    #[arg(long)]
    pub(crate) until: Option<String>,
    /// Per-runtime scan depth (default 50)
    #[arg(long, default_value_t = 50)]
    pub(crate) limit: usize,
    /// Detail mode: summary or calls
    #[arg(long, default_value = "summary")]
    pub(crate) detail: String,
    /// Filter sessions under a workspace root path prefix
    #[arg(long)]
    pub(crate) root: Option<String>,
    /// Include workspaces containing a .seshkit-ignore marker
    #[arg(long)]
    pub(crate) include_ignored: bool,
    /// Include reachable subagent sessions when analyzing a single session
    #[arg(long)]
    pub(crate) include_subagents: bool,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    pub(crate) include_missing_cwd: bool,
    /// Redact secrets, PII, and home paths in output
    #[arg(long)]
    pub(crate) redact: bool,
    /// Strip raw input/output payloads while preserving metadata and byte sizes
    #[arg(long)]
    pub(crate) metadata_only: bool,
    /// Write output atomically to a JSON file
    #[arg(long)]
    pub(crate) out: Option<PathBuf>,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    pub(crate) home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    pub(crate) compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct McpArgs {
    /// Optional session reference (omit to scan and summarize across sessions)
    pub(crate) session: Option<String>,
    /// Limit scan to one runtime
    #[arg(long)]
    pub(crate) runtime: Option<String>,
    /// Known MCP server name for flattened-name splitting (repeatable)
    #[arg(long = "known-server")]
    pub(crate) known_servers: Vec<String>,
    /// Start time bound
    #[arg(long)]
    pub(crate) since: Option<String>,
    /// End time bound
    #[arg(long)]
    pub(crate) until: Option<String>,
    /// Per-runtime scan depth (default 50)
    #[arg(long, default_value_t = 50)]
    pub(crate) limit: usize,
    /// Detail mode: summary or invocations
    #[arg(long, default_value = "summary")]
    pub(crate) detail: String,
    /// Filter sessions under a workspace root path prefix
    #[arg(long)]
    pub(crate) root: Option<String>,
    /// Include workspaces containing a .seshkit-ignore marker
    #[arg(long)]
    pub(crate) include_ignored: bool,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    pub(crate) include_missing_cwd: bool,
    /// Redact secrets, PII, and home paths in output
    #[arg(long)]
    pub(crate) redact: bool,
    /// Write output atomically to a JSON file
    #[arg(long)]
    pub(crate) out: Option<PathBuf>,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    pub(crate) home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    pub(crate) compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct EvalArgs {
    /// Optional session reference (omit for multi-session batch evaluation)
    pub(crate) session: Option<String>,
    /// Limit scan to one runtime
    #[arg(long)]
    pub(crate) runtime: Option<String>,
    /// Substring filter on session cwd
    #[arg(long)]
    pub(crate) cwd: Option<String>,
    /// Start time bound
    #[arg(long)]
    pub(crate) since: Option<String>,
    /// End time bound
    #[arg(long)]
    pub(crate) until: Option<String>,
    /// Per-runtime scan depth (default 50)
    #[arg(long, default_value_t = 50)]
    pub(crate) limit: usize,
    /// Concurrent file-write collision window in seconds (default 1800)
    #[arg(long, default_value_t = DEFAULT_COLLISION_WINDOW_SECS)]
    pub(crate) collision_window: f64,
    /// Filter sessions under a workspace root path prefix
    #[arg(long)]
    pub(crate) root: Option<String>,
    /// Include workspaces containing a .seshkit-ignore marker
    #[arg(long)]
    pub(crate) include_ignored: bool,
    /// Include reachable subagent sessions and tree rollups
    #[arg(long)]
    pub(crate) include_subagents: bool,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    pub(crate) include_missing_cwd: bool,
    /// Redact secrets, PII, and home paths in output
    #[arg(long)]
    pub(crate) redact: bool,
    /// Strip message/tool prose and raw payloads while preserving metadata and byte sizes
    #[arg(long)]
    pub(crate) metadata_only: bool,
    /// Write output atomically to a JSON file
    #[arg(long)]
    pub(crate) out: Option<PathBuf>,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    pub(crate) home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    pub(crate) compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct VerifyArgs {
    /// Limit verification to one or more runtimes
    #[arg(long)]
    pub(crate) runtime: Vec<String>,
    /// Max sessions to sample per runtime (default 200)
    #[arg(long, default_value_t = 200)]
    pub(crate) sample: i64,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    pub(crate) include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    pub(crate) home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    pub(crate) compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct UsageArgs {
    /// Session reference (runtime:id, full id, or unique prefix)
    pub(crate) session: String,
    /// Detail view: summary, records, observations, or messages
    #[arg(long, default_value = "summary")]
    pub(crate) detail: String,
    /// Page size (valid with non-summary --detail only)
    #[arg(long)]
    pub(crate) limit: Option<i64>,
    /// Opaque page cursor (valid with non-summary --detail only)
    #[arg(long)]
    pub(crate) cursor: Option<String>,
    /// Filter by turn id (mutually exclusive with --message-id)
    #[arg(long)]
    pub(crate) turn_id: Option<String>,
    /// Filter by message id (mutually exclusive with --turn-id)
    #[arg(long)]
    pub(crate) message_id: Option<String>,
    /// Filter by native model name (repeatable)
    #[arg(long = "model")]
    pub(crate) models: Vec<String>,
    /// Pi history view: all-branches or active-branch
    #[arg(long, value_parser = ["all-branches", "active-branch"], default_value = "all-branches")]
    pub(crate) view: String,
    /// Include subagent relation tree and additive tree_rollup
    #[arg(long)]
    pub(crate) include_subagents: bool,
    /// Per-runtime scan depth for reference resolution (default 200)
    #[arg(long, default_value_t = 200)]
    pub(crate) scan_limit: usize,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    pub(crate) include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    pub(crate) home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    pub(crate) compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct PerformanceArgs {
    /// Session reference (runtime:id, full id, or unique prefix)
    pub(crate) session: String,
    /// Detail view: summary or records
    #[arg(long, default_value = "summary")]
    pub(crate) detail: String,
    /// Page size (valid with --detail records only)
    #[arg(long)]
    pub(crate) limit: Option<i64>,
    /// Opaque page cursor (valid with --detail records only)
    #[arg(long)]
    pub(crate) cursor: Option<String>,
    /// Filter by turn id (mutually exclusive with --message-id)
    #[arg(long)]
    pub(crate) turn_id: Option<String>,
    /// Filter by message id (mutually exclusive with --turn-id)
    #[arg(long)]
    pub(crate) message_id: Option<String>,
    /// Include records/events at or after this sequence number
    #[arg(long)]
    pub(crate) after_seq: Option<usize>,
    /// Include records/events at or before this sequence number
    #[arg(long)]
    pub(crate) before_seq: Option<usize>,
    /// Include records/events at or after this timestamp (unix seconds or time bound)
    #[arg(long)]
    pub(crate) after_ts: Option<String>,
    /// Include records/events at or before this timestamp (unix seconds or time bound)
    #[arg(long)]
    pub(crate) before_ts: Option<String>,
    /// Per-runtime scan depth for reference resolution (default 200)
    #[arg(long, default_value_t = 200)]
    pub(crate) scan_limit: usize,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    pub(crate) include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    pub(crate) home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    pub(crate) compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct StreamArgs {
    /// Session reference (runtime:id, full id, or unique prefix)
    pub(crate) session: String,
    /// Emit one bounded history snapshot and exit
    #[arg(long)]
    pub(crate) once: bool,
    /// Follow continuously without default 60s/1000-record/256KiB budgets
    #[arg(long)]
    pub(crate) unbounded: bool,
    /// Max follow seconds (default 60)
    #[arg(long, visible_alias = "duration", default_value_t = 60.0)]
    pub(crate) timeout: f64,
    /// Max event records to emit (default 1000)
    #[arg(long, default_value_t = 1000)]
    pub(crate) max_events: usize,
    /// Total output records, including the checkpoint and end record
    #[arg(long, default_value_t = 1000)]
    pub(crate) max_records: usize,
    /// Stop after this many polls
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    pub(crate) polls: Option<u32>,
    /// Polling interval in seconds (legacy spelling)
    #[arg(long, conflicts_with = "poll_interval_ms")]
    pub(crate) interval: Option<f64>,
    /// Max JSONL bytes to emit (default 262144)
    #[arg(long, default_value_t = 262_144)]
    pub(crate) max_bytes: usize,
    /// Poll interval in milliseconds when following (default 250)
    #[arg(long, default_value_t = 250)]
    pub(crate) poll_interval_ms: u64,
    /// Resume cursor from a previous checkpoint
    #[arg(long)]
    pub(crate) cursor: Option<String>,
    /// Per-runtime scan depth for reference resolution (default 200)
    #[arg(long, default_value_t = 200)]
    pub(crate) limit: usize,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    pub(crate) include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    pub(crate) home: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct UpgradeArgs {
    /// Check for updates without modifying installation
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Skip network lookup (for offline/test verification)
    #[arg(long)]
    pub(crate) offline: bool,
    /// Single-line compact JSON output
    #[arg(long)]
    pub(crate) compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct VersionArgs {
    /// Single-line JSON output
    #[arg(long)]
    pub(crate) compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct DescribeArgs {
    /// Optional command name to describe in detail
    pub(crate) command: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct StatsArgs {
    /// Window start (YYYY-MM-DD, 'YYYY-MM-DD HH:MM', 7d/24h/30m, or unix timestamp; default 7d ago)
    #[arg(long, default_value = "7d")]
    pub(crate) since: String,
    /// Window end (same formats as --since; default now)
    #[arg(long)]
    pub(crate) until: Option<String>,
    /// Ledger rows per session or grouped by full project cwd
    #[arg(long, default_value = "session")]
    pub(crate) by: String,
    /// Return at most N rows after sorting by active time
    #[arg(long)]
    pub(crate) top: Option<i64>,
    /// Substring filter on session cwd
    #[arg(long)]
    pub(crate) cwd: Option<String>,
    /// Filter sessions under a workspace root path prefix
    #[arg(long)]
    pub(crate) root: Option<String>,
    /// Include workspaces containing a .seshkit-ignore marker
    #[arg(long)]
    pub(crate) include_ignored: bool,
    /// v1 supports summary only
    #[arg(long, default_value = "summary")]
    pub(crate) detail: String,
    /// Detail page size (detail mode only; v1 has no detail pages)
    #[arg(long)]
    pub(crate) limit: Option<i64>,
    /// Opaque page cursor (detail mode only; v1 has no detail pages)
    #[arg(long)]
    pub(crate) cursor: Option<String>,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    pub(crate) include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    pub(crate) home: Option<PathBuf>,
    /// Single-line JSON output
    #[arg(long)]
    pub(crate) compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    pub(crate) json: bool,
}
