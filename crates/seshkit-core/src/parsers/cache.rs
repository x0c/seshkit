//! Persistent SQLite metadata cache for immutable historical session files.
//!
//! Historical agent session rollouts/transcripts are append-only while active
//! and immutable once finished. Caching the parsed `SessionInfo` keyed by
//! `(runtime, cache_key, count_loops)` and validated against deterministic
//! freshness stamps `(stamp_a, stamp_b)` avoids re-reading and re-parsing
//! gigabytes of unchanged history on every `seshkit list` invocation.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use rusqlite::{params, Connection, OptionalExtension};

use crate::models::{display_cwd, SessionInfo};
use crate::parsers::{cwd_exists, env_dir, ScanOptions};
use crate::timeutil::format_message_time;

/// Bump whenever parser/status/completion semantics change so stale cached
/// `SessionInfo` rows in `session-list-v1.sqlite` are automatically invalidated.
pub(crate) const PARSER_CACHE_VERSION: &str = "v5";

fn versioned_runtime(runtime: &str) -> String {
    format!("{PARSER_CACHE_VERSION}:{runtime}")
}

pub(crate) struct CacheWrite {
    pub key: String,
    pub stamp_a: i64,
    pub stamp_b: i64,
    pub is_empty: bool,
    pub payload: Option<String>,
}

const POOL_MAX_CONNS_PER_PATH: usize = 8;
const POOL_MAX_PATHS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

fn file_identity(path: &Path) -> Option<FileIdentity> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(FileIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        Some(FileIdentity {})
    }
}

fn should_pool_path(path: &Path) -> bool {
    #[cfg(unix)]
    {
        !path.starts_with(std::env::temp_dir())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

struct PooledEntry {
    identity: FileIdentity,
    conns: Vec<Connection>,
}

fn cache_pool() -> &'static Mutex<HashMap<PathBuf, PooledEntry>> {
    static POOL: OnceLock<Mutex<HashMap<PathBuf, PooledEntry>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) struct SessionMetaCache {
    path: PathBuf,
    identity: Option<FileIdentity>,
    conn: Option<Connection>,
}

impl Drop for SessionMetaCache {
    fn drop(&mut self) {
        let Some(conn) = self.conn.take() else {
            return;
        };
        let Some(identity) = self.identity else {
            return;
        };
        if !should_pool_path(&self.path) {
            return;
        }
        // Only return the handle if the underlying file still has the same inode
        // (e.g., was not deleted/recreated by `corral cache clear`).
        if file_identity(&self.path) != Some(identity) {
            return;
        }
        let mut guard = cache_pool().lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= POOL_MAX_PATHS && !guard.contains_key(&self.path) {
            guard.clear();
        }
        let entry = guard
            .entry(self.path.clone())
            .or_insert_with(|| PooledEntry {
                identity,
                conns: Vec::new(),
            });
        if entry.identity != identity {
            entry.identity = identity;
            entry.conns.clear();
        }
        if entry.conns.len() < POOL_MAX_CONNS_PER_PATH {
            entry.conns.push(conn);
        }
    }
}

impl SessionMetaCache {
    fn disabled() -> bool {
        std::env::var("SESHKIT_CACHE")
            .ok()
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "off" | "no"
                )
            })
            .unwrap_or(false)
    }

    pub(crate) fn cache_path(home: &Path) -> PathBuf {
        let dir = if crate::paths::home_dir().as_deref() == Some(home) {
            env_dir("SESHKIT_CACHE_DIR")
                .or_else(|| env_dir("XDG_CACHE_HOME").map(|p| p.join("seshkit")))
                .unwrap_or_else(|| home.join(".cache").join("seshkit"))
        } else {
            home.join(".cache").join("seshkit")
        };
        dir.join("session-list-v1.sqlite")
    }

    pub(crate) fn open(home: &Path) -> Option<Self> {
        if Self::disabled() {
            return None;
        }
        let path = Self::cache_path(home);
        if should_pool_path(&path) {
            if let Some(cur_id) = file_identity(&path) {
                let mut guard = cache_pool().lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = guard.get_mut(&path) {
                    if entry.identity == cur_id {
                        if let Some(conn) = entry.conns.pop() {
                            return Some(Self {
                                path,
                                identity: Some(cur_id),
                                conn: Some(conn),
                            });
                        }
                    } else {
                        entry.conns.clear();
                    }
                }
            }
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok()?;
        }
        let conn = Connection::open(&path).ok()?;
        let _ = conn.execute_batch("PRAGMA busy_timeout=1500; PRAGMA synchronous=NORMAL;");
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap_or_default();
        if !journal_mode.eq_ignore_ascii_case("wal") {
            let _ = conn.execute_batch("PRAGMA journal_mode=WAL;");
        }
        let has_table: bool = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_cache' LIMIT 1",
                [],
                |_| Ok(true),
            )
            .unwrap_or(false);
        if !has_table {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS session_cache (
                     runtime TEXT NOT NULL,
                     cache_key TEXT NOT NULL,
                     count_loops INTEGER NOT NULL,
                     stamp_a INTEGER NOT NULL,
                     stamp_b INTEGER NOT NULL,
                     is_empty INTEGER NOT NULL,
                     payload TEXT,
                     PRIMARY KEY (runtime, cache_key, count_loops)
                 );",
            )
            .ok()?;
        }
        let identity = file_identity(&path);
        Some(Self {
            path,
            identity,
            conn: Some(conn),
        })
    }

    pub(crate) fn get(
        &self,
        runtime: &str,
        key: &str,
        stamp_a: i64,
        stamp_b: i64,
        count_loops: bool,
    ) -> Option<Option<SessionInfo>> {
        let conn = self.conn.as_ref()?;
        let loops_flag = i64::from(count_loops);
        let rt_key = versioned_runtime(runtime);
        let mut stmt = conn
            .prepare_cached(
                "SELECT stamp_a, stamp_b, is_empty, payload
                 FROM session_cache
                 WHERE runtime = ?1 AND cache_key = ?2 AND count_loops = ?3",
            )
            .ok()?;
        let row: Option<(i64, i64, i64, Option<String>)> = stmt
            .query_row(params![rt_key, key, loops_flag], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()
            .ok()?;
        let (cached_a, cached_b, is_empty, payload) = row?;
        if cached_a != stamp_a || cached_b != stamp_b {
            return None;
        }
        if is_empty != 0 {
            return Some(None);
        }
        let json = payload?;
        let info: SessionInfo = serde_json::from_str(&json).ok()?;
        Some(Some(info))
    }

    pub(crate) fn put_batch(&mut self, runtime: &str, count_loops: bool, rows: &[CacheWrite]) {
        if rows.is_empty() {
            return;
        }
        let Some(conn) = self.conn.as_mut() else {
            return;
        };
        let loops_flag = i64::from(count_loops);
        let rt_key = versioned_runtime(runtime);
        let Ok(tx) = conn.transaction() else {
            return;
        };
        {
            let Ok(mut stmt) = tx.prepare_cached(
                "INSERT OR REPLACE INTO session_cache
                 (runtime, cache_key, count_loops, stamp_a, stamp_b, is_empty, payload)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            ) else {
                return;
            };
            for row in rows {
                let _ = stmt.execute(params![
                    &rt_key,
                    &row.key,
                    loops_flag,
                    row.stamp_a,
                    row.stamp_b,
                    i64::from(row.is_empty),
                    row.payload.as_deref(),
                ]);
            }
        }
        let _ = tx.commit();
    }
}

/// Deterministic 64-bit FNV-1a hash for combining file timestamps/sizes/strings.
pub(crate) fn fnv1a_bytes(parts: &[&[u8]]) -> i64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for part in parts {
        for &byte in *part {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash as i64
}

/// Apply live-only filters and overlays on a cached or freshly parsed `SessionInfo`.
pub(crate) fn finalize_session(
    mut info: SessionInfo,
    opts: &ScanOptions,
    native_title_override: Option<Option<String>>,
) -> Option<SessionInfo> {
    if !opts.include_missing_cwd && !cwd_exists(&info.cwd) {
        return None;
    }
    if let Some(title) = native_title_override {
        info.native_title = title;
        info.fallback_title = info
            .native_title
            .as_deref()
            .unwrap_or(&info.first_user_msg)
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(60)
            .collect();
    }
    info.display_time = format_message_time(info.mtime);
    info.cwd_display = display_cwd(&info.cwd, &opts.home);
    Some(info)
}
