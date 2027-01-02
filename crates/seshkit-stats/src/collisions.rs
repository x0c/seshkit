//! Cross-session concurrent file write collision detection.
//!
//! Normalizes file paths lexically against each event's `cwd` (without touching
//! the filesystem, so historical deleted files still match) and clusters writes
//! to the same normalized absolute path by distinct sessions within a sliding
//! temporal window.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Default collision window: 30 minutes (1800 seconds).
pub const DEFAULT_COLLISION_WINDOW_SECS: f64 = 1800.0;

/// Single file edit/write event emitted by a session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileWriteEvent {
    pub session_ref: String,
    pub runtime: String,
    pub cwd: String,
    pub path: String,
    pub ts: f64,
}

/// Summary of one session participating in a file collision cluster.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CollisionSessionRef {
    pub session_ref: String,
    pub runtime: String,
    pub first_ts: f64,
    pub last_ts: f64,
    pub write_count: usize,
}

/// One cluster of concurrent writes to the same file across distinct sessions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileCollision {
    pub path: String,
    pub sessions: Vec<CollisionSessionRef>,
    pub first_ts: f64,
    pub last_ts: f64,
    pub span_secs: f64,
    pub write_count: usize,
}

/// Cross-session file collision report.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CollisionReport {
    pub window_secs: f64,
    pub collision_count: usize,
    pub affected_files: usize,
    pub affected_sessions: usize,
    pub collisions: Vec<FileCollision>,
}

fn is_windows_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
}

fn is_absolute_lexical(path: &str) -> bool {
    path.starts_with('/') || is_windows_drive_path(path)
}

/// Lexically normalize an absolute (or `cwd`-relative) path without I/O.
pub fn normalize_absolute_path(path: &str, cwd: &str) -> Option<String> {
    let raw = path.trim();
    if raw.is_empty() {
        return None;
    }
    let cwd_trimmed = cwd.trim();
    let combined = if is_absolute_lexical(raw) {
        raw.replace('\\', "/")
    } else if !cwd_trimmed.is_empty() && is_absolute_lexical(cwd_trimmed) {
        format!(
            "{}/{}",
            cwd_trimmed.replace('\\', "/").trim_end_matches('/'),
            raw.replace('\\', "/")
        )
    } else {
        return None;
    };

    let (prefix, rest) = if is_windows_drive_path(&combined) {
        (&combined[..2], &combined[2..])
    } else {
        ("", combined.as_str())
    };

    let mut stack: Vec<&str> = Vec::new();
    for seg in rest.split('/') {
        match seg {
            "" | "." => continue,
            ".." => {
                stack.pop();
            }
            s => stack.push(s),
        }
    }
    if prefix.is_empty() {
        if stack.is_empty() {
            Some("/".to_string())
        } else {
            Some(format!("/{}", stack.join("/")))
        }
    } else {
        Some(format!("{prefix}/{}", stack.join("/")))
    }
}

/// Detect pairs/clusters of distinct sessions writing the same normalized file
/// path within `window_secs` of consecutive writes.
pub fn detect_concurrent_collisions(
    events: &[FileWriteEvent],
    window_secs: f64,
) -> CollisionReport {
    let window = if window_secs.is_finite() && window_secs > 0.0 {
        window_secs
    } else {
        0.0
    };

    let mut by_path: BTreeMap<String, Vec<&FileWriteEvent>> = BTreeMap::new();
    for ev in events {
        if !ev.ts.is_finite() || ev.session_ref.trim().is_empty() {
            continue;
        }
        let Some(norm) = normalize_absolute_path(&ev.path, &ev.cwd) else {
            continue;
        };
        by_path.entry(norm).or_default().push(ev);
    }

    let mut collisions = Vec::new();
    for (path, mut group) in by_path {
        group.sort_by(|a, b| {
            a.ts.total_cmp(&b.ts)
                .then_with(|| a.session_ref.cmp(&b.session_ref))
        });

        let mut cluster: Vec<&FileWriteEvent> = Vec::new();
        let mut flush = |cluster: &mut Vec<&FileWriteEvent>| {
            if cluster.is_empty() {
                return;
            }
            let mut per_session: BTreeMap<&str, CollisionSessionRef> = BTreeMap::new();
            let mut first_ts = f64::INFINITY;
            let mut last_ts = f64::NEG_INFINITY;
            for ev in cluster.iter() {
                first_ts = first_ts.min(ev.ts);
                last_ts = last_ts.max(ev.ts);
                per_session
                    .entry(ev.session_ref.as_str())
                    .and_modify(|s| {
                        s.first_ts = s.first_ts.min(ev.ts);
                        s.last_ts = s.last_ts.max(ev.ts);
                        s.write_count += 1;
                    })
                    .or_insert_with(|| CollisionSessionRef {
                        session_ref: ev.session_ref.clone(),
                        runtime: ev.runtime.clone(),
                        first_ts: ev.ts,
                        last_ts: ev.ts,
                        write_count: 1,
                    });
            }
            if per_session.len() >= 2 {
                let mut sessions: Vec<CollisionSessionRef> = per_session.into_values().collect();
                sessions.sort_by(|a, b| {
                    a.first_ts
                        .total_cmp(&b.first_ts)
                        .then_with(|| a.session_ref.cmp(&b.session_ref))
                });
                collisions.push(FileCollision {
                    path: path.clone(),
                    sessions,
                    first_ts,
                    last_ts,
                    span_secs: (last_ts - first_ts).max(0.0),
                    write_count: cluster.len(),
                });
            }
            cluster.clear();
        };

        for ev in group {
            if let Some(prev) = cluster.last() {
                if ev.ts - prev.ts > window {
                    flush(&mut cluster);
                }
            }
            cluster.push(ev);
        }
        flush(&mut cluster);
    }

    collisions.sort_by(|a, b| {
        a.first_ts
            .total_cmp(&b.first_ts)
            .then_with(|| a.path.cmp(&b.path))
    });

    let affected_files = collisions
        .iter()
        .map(|c| c.path.as_str())
        .collect::<BTreeSet<_>>()
        .len();
    let affected_sessions = collisions
        .iter()
        .flat_map(|c| c.sessions.iter().map(|s| s.session_ref.as_str()))
        .collect::<BTreeSet<_>>()
        .len();

    CollisionReport {
        window_secs: window,
        collision_count: collisions.len(),
        affected_files,
        affected_sessions,
        collisions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(session: &str, runtime: &str, cwd: &str, path: &str, ts: f64) -> FileWriteEvent {
        FileWriteEvent {
            session_ref: session.to_string(),
            runtime: runtime.to_string(),
            cwd: cwd.to_string(),
            path: path.to_string(),
            ts,
        }
    }

    #[test]
    fn normalizes_relative_and_dot_segments_lexically() {
        assert_eq!(
            normalize_absolute_path("src/../src/lib.rs", "/repo/app"),
            Some("/repo/app/src/lib.rs".to_string())
        );
        assert_eq!(
            normalize_absolute_path("/repo/app//src/./lib.rs", "/other"),
            Some("/repo/app/src/lib.rs".to_string())
        );
        assert_eq!(normalize_absolute_path("src/lib.rs", ""), None);
    }

    #[test]
    fn detects_cross_session_collision_within_window_and_splits_distant_clusters() {
        let events = vec![
            // Cluster 1: two distinct sessions writing the same file via relative + absolute paths
            ev("claude:s1", "claude", "/repo", "src/main.rs", 1_000.0),
            ev(
                "codex:s2",
                "codex",
                "/other",
                "/repo/src/./main.rs",
                1_600.0,
            ),
            ev("claude:s1", "claude", "/repo", "src/main.rs", 1_900.0),
            // Same session far later: not a collision
            ev("claude:s1", "claude", "/repo", "src/main.rs", 10_000.0),
            ev("claude:s1", "claude", "/repo", "src/main.rs", 10_100.0),
            // Different file written by single session: not a collision
            ev("claude:s1", "claude", "/repo", "src/other.rs", 1_200.0),
        ];

        let report = detect_concurrent_collisions(&events, DEFAULT_COLLISION_WINDOW_SECS);
        assert_eq!(report.window_secs, 1800.0);
        assert_eq!(report.collision_count, 1);
        assert_eq!(report.affected_files, 1);
        assert_eq!(report.affected_sessions, 2);

        let c = &report.collisions[0];
        assert_eq!(c.path, "/repo/src/main.rs");
        assert_eq!(c.write_count, 3);
        assert_eq!(c.first_ts, 1_000.0);
        assert_eq!(c.last_ts, 1_900.0);
        assert_eq!(c.span_secs, 900.0);
        assert_eq!(c.sessions.len(), 2);
        assert_eq!(c.sessions[0].session_ref, "claude:s1");
        assert_eq!(c.sessions[0].write_count, 2);
        assert_eq!(c.sessions[1].session_ref, "codex:s2");
        assert_eq!(c.sessions[1].write_count, 1);
    }

    #[test]
    fn clusters_three_sessions_across_chained_window_and_tracks_exact_counts() {
        let events = vec![
            ev("s1", "claude", "/p", "a.rs", 0.0),
            ev("s2", "codex", "/p", "a.rs", 100.0),
            ev("s3", "pi", "/p", "a.rs", 200.0),
            // Outside 150s window from 200.0
            ev("s1", "claude", "/p", "a.rs", 500.0),
            ev("s2", "codex", "/p", "a.rs", 600.0),
        ];
        let report = detect_concurrent_collisions(&events, 150.0);
        assert_eq!(report.collision_count, 2);
        assert_eq!(report.affected_files, 1);
        assert_eq!(report.affected_sessions, 3);
        assert_eq!(report.collisions[0].sessions.len(), 3);
        assert_eq!(report.collisions[1].sessions.len(), 2);
    }

    #[test]
    fn respects_zero_window_and_ignores_non_finite_timestamps() {
        let events = vec![
            ev("s1", "claude", "/p", "a.rs", 10.0),
            ev("s2", "codex", "/p", "a.rs", 10.0),
            ev("s3", "pi", "/p", "a.rs", 11.0),
            ev("s4", "pi", "/p", "a.rs", f64::NAN),
        ];
        let report = detect_concurrent_collisions(&events, 0.0);
        assert_eq!(report.collision_count, 1);
        assert_eq!(report.collisions[0].write_count, 2);
        assert_eq!(report.affected_sessions, 2);
    }
}
