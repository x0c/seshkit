//! Runtime session scanners and conversation loaders.

pub mod antigravity;
pub(crate) mod antigravity_errors;
pub(crate) mod cache;
pub mod claude;
pub mod codex;
pub mod cursor;
pub mod kimi;
pub mod opencode;
pub mod pi;

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rusqlite::{Connection, OpenFlags};

use crate::envelope::ApiError;
use crate::models::{ConversationMessage, SessionInfo};

#[derive(Debug, Clone)]
pub struct ScanOptions {
    pub limit: usize,
    pub include_missing_cwd: bool,
    pub home: PathBuf,
}

pub trait RuntimeParser: Send + Sync {
    fn id(&self) -> &'static str;
    fn scan_sessions(&self, opts: &ScanOptions) -> Result<Vec<SessionInfo>, String>;
    /// Metadata projection: omitted loop counts must not affect session selection.
    fn scan_projected(
        &self,
        opts: &ScanOptions,
        _loop_count: bool,
    ) -> Result<Vec<SessionInfo>, String> {
        self.scan_sessions(opts)
    }
    fn find_exact(&self, _id: &str, _opts: &ScanOptions) -> Option<SessionInfo> {
        None
    }
    fn find_exact_projected(
        &self,
        id: &str,
        opts: &ScanOptions,
        _loop_count: bool,
    ) -> Option<SessionInfo> {
        self.find_exact(id, opts)
    }
    fn load_conversation(
        &self,
        session: &SessionInfo,
        include_errors: bool,
    ) -> Result<Vec<ConversationMessage>, ApiError> {
        self.load_history(&session.id, &session.path, include_errors)
    }

    /// Read a caller-resolved native history. This must not perform discovery.
    fn load_history(
        &self,
        id: &str,
        path: &str,
        include_errors: bool,
    ) -> Result<Vec<ConversationMessage>, ApiError>;
}

/// Process sessions in order with bounded in-flight history cost. Large or
/// un-sized histories run alone; multiple scans must not each buffer the fleet.
pub(crate) fn map_sessions<T: Send>(
    sessions: &[SessionInfo],
    f: impl Fn(&SessionInfo) -> T + Sync,
) -> Vec<T> {
    use rayon::prelude::*;
    const BATCH_BYTES: u64 = 32 * 1024 * 1024;
    let width = rayon::current_num_threads().clamp(1, 4);
    let mut output = Vec::with_capacity(sessions.len());
    let mut remaining = sessions;
    while !remaining.is_empty() {
        let mut bytes = 0u64;
        let len = remaining
            .iter()
            .take(width)
            .take_while(|s| {
                bytes = bytes.saturating_add(if s.size_bytes == 0 {
                    BATCH_BYTES
                } else {
                    s.size_bytes
                });
                bytes <= BATCH_BYTES
            })
            .count()
            .max(1);
        let (batch, rest) = remaining.split_at(len);
        if len == 1 {
            output.push(f(&batch[0]));
        } else {
            output.extend(batch.par_iter().map(&f).collect::<Vec<_>>());
        }
        remaining = rest;
    }
    output
}

pub fn registered_parsers() -> Vec<Box<dyn RuntimeParser>> {
    vec![
        Box::new(claude::ClaudeParser),
        Box::new(codex::CodexParser),
        Box::new(opencode::OpenCodeParser),
        Box::new(kimi::KimiParser),
        Box::new(cursor::CursorParser),
        Box::new(pi::PiParser),
        Box::new(antigravity::AntigravityParser),
    ]
}

pub fn parser_by_id(id: &str) -> Option<Box<dyn RuntimeParser>> {
    match id {
        "claude" => Some(Box::new(claude::ClaudeParser)),
        "codex" => Some(Box::new(codex::CodexParser)),
        "opencode" => Some(Box::new(opencode::OpenCodeParser)),
        "kimi" => Some(Box::new(kimi::KimiParser)),
        "cursor" => Some(Box::new(cursor::CursorParser)),
        "pi" => Some(Box::new(pi::PiParser)),
        "antigravity" => Some(Box::new(antigravity::AntigravityParser)),
        _ => None,
    }
}

pub(crate) fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub(crate) fn file_mtime_and_size(path: &Path) -> Option<(f64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    Some((mtime, meta.len()))
}

/// Nanosecond-precision file signature for a SQLite database and its active `-wal` sidecar.
/// Empty (0-byte) `-wal` files carry no uncheckpointed frames and normalize to `(0, 0)` so
/// stale/recreated empty WAL files never cause spurious cache invalidation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SqliteFileSig {
    pub db_mtime_ns: u128,
    pub db_len: u64,
    pub wal_mtime_ns: u128,
    pub wal_len: u64,
}

fn file_mtime_ns_and_len(path: &Path) -> Option<(u128, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some((mtime_ns, meta.len()))
}

fn sqlite_sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

pub(crate) fn sqlite_file_sig(path: &Path) -> Option<SqliteFileSig> {
    let (db_mtime_ns, db_len) = file_mtime_ns_and_len(path)?;
    let wal = sqlite_sidecar_path(path, "-wal");
    let (wal_mtime_ns, wal_len) = match file_mtime_ns_and_len(&wal) {
        Some((m, l)) if l > 0 => (m, l),
        _ => (0, 0),
    };
    Some(SqliteFileSig {
        db_mtime_ns,
        db_len,
        wal_mtime_ns,
        wal_len,
    })
}

fn has_nonempty_sidecar(path: &Path, suffix: &str) -> bool {
    std::fs::metadata(sqlite_sidecar_path(path, suffix))
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

fn sqlite_immutable_uri(path: &Path) -> Option<String> {
    if !path.is_absolute() {
        return None;
    }
    let raw = path.to_str()?;
    let mut encoded = String::with_capacity(raw.len() + 32);
    encoded.push_str("file:");
    #[cfg(windows)]
    {
        encoded.push_str("///");
    }
    for ch in raw.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            #[cfg(windows)]
            '\\' => encoded.push('/'),
            _ => encoded.push(ch),
        }
    }
    encoded.push_str("?mode=ro&immutable=1");
    Some(encoded)
}

/// Opens a SQLite database read-only while avoiding WAL-index (`-shm`) write amplification
/// on macOS APFS.
///
/// When neither `-wal` nor `-journal` contains uncommitted frames (`len == 0` or absent),
/// opens with `mode=ro&immutable=1`, which reads 100% of committed pages with 0 bytes of
/// disk writes. When a non-empty `-wal` or `-journal` exists, falls back to standard
/// `SQLITE_OPEN_READ_ONLY` so uncheckpointed WAL frames remain visible.
pub(crate) fn open_sqlite_ro_low_io(path: &Path, busy_ms: u64) -> Result<Connection, String> {
    if !path.is_file() {
        return Err(format!("sqlite database not found: {}", path.display()));
    }
    let has_active_wal = has_nonempty_sidecar(path, "-wal");
    let has_active_journal = has_nonempty_sidecar(path, "-journal");
    if !has_active_wal && !has_active_journal {
        if let Some(uri) = sqlite_immutable_uri(path) {
            if let Ok(conn) = Connection::open_with_flags(
                uri,
                OpenFlags::SQLITE_OPEN_READ_ONLY
                    | OpenFlags::SQLITE_OPEN_URI
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            ) {
                let _ = conn.busy_timeout(Duration::from_millis(busy_ms));
                return Ok(conn);
            }
        }
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    let _ = conn.busy_timeout(Duration::from_millis(busy_ms));
    Ok(conn)
}

pub(crate) fn cwd_exists(cwd: &str) -> bool {
    !cwd.is_empty() && Path::new(cwd).is_dir()
}

pub(crate) fn collect_jsonl_files(dir: &Path, depth: usize, out: &mut Vec<(PathBuf, f64, u64)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if depth > 0 {
                collect_jsonl_files(&path, depth - 1, out);
            }
        } else if path.extension().is_some_and(|e| e == "jsonl") {
            if let Some((mtime, size)) = file_mtime_and_size(&path) {
                out.push((path, mtime, size));
            }
        }
    }
}

pub(crate) fn parse_json_timestamp(val: Option<&serde_json::Value>) -> Option<f64> {
    let v = val?;
    if let Some(n) = v.as_f64() {
        if !n.is_finite() || n <= 0.0 {
            return None;
        }
        return Some(if n > 1e12 { n / 1000.0 } else { n });
    }
    if let Some(s) = v.as_str() {
        if let Ok(dt) =
            time::OffsetDateTime::parse(s.trim(), &time::format_description::well_known::Rfc3339)
        {
            return Some(dt.unix_timestamp_nanos() as f64 / 1e9);
        }
    }
    None
}
