//! Local liveness requires process identity plus a specific history, presence lock, argv ref, or Pi claim.

use std::collections::{HashMap, HashSet};
use std::path::Path;
#[cfg(not(target_os = "macos"))]
use std::process::Command;
#[cfg(not(target_os = "macos"))]
use std::time::{SystemTime, UNIX_EPOCH};

use crate::models::SessionInfo;

#[derive(Debug, Clone)]
struct ProcInfo {
    runtime: &'static str,
    start_sec: u64,
    args: Vec<String>,
    cwd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ArgvSessionHint {
    Id(String),
    Path(String),
}

#[cfg(any(test, not(target_os = "macos")))]
fn elapsed_seconds(text: &str) -> Option<u64> {
    let (days, clock) = match text.split_once('-') {
        Some((days, clock)) => (days.parse::<u64>().ok()?, clock),
        None => (0, text),
    };
    let mut parts = clock.rsplit(':').map(str::parse::<u64>);
    let seconds = parts.next()?.ok()?;
    let minutes = parts.next()?.ok()?;
    let hours = parts.next().transpose().ok()?.unwrap_or(0);
    if parts.next().is_some() {
        return None;
    }
    Some(
        days.saturating_mul(86_400)
            .saturating_add(hours.saturating_mul(3600))
            .saturating_add(minutes.saturating_mul(60))
            .saturating_add(seconds),
    )
}

fn process_runtime(command: &str) -> Option<&'static str> {
    match Path::new(command).file_name()?.to_str()? {
        "pi" => Some("pi"),
        "codex" | "codex.exe" => Some("codex"),
        "claude" | "claude.exe" => Some("claude"),
        "agy" | "antigravity" => Some("antigravity"),
        "cursor-agent" | "agent" => Some("cursor"),
        "opencode" | "opencode.exe" => Some("opencode"),
        "kimi" | "kimi-code" => Some("kimi"),
        _ => None,
    }
}

fn is_interpreter_name(command: &str) -> bool {
    let Some(base) = Path::new(command).file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    base == "node"
        || base == "bun"
        || base == "deno"
        || base == "python"
        || base.starts_with("python3")
}

fn runtime_from_args(args: &[String]) -> Option<&'static str> {
    let first = args.first()?;
    if let Some(rt) = process_runtime(first) {
        return Some(rt);
    }
    if is_interpreter_name(first) {
        for arg in args.iter().skip(1).take(4) {
            if arg.starts_with('-') {
                continue;
            }
            if let Some(rt) = process_runtime(arg) {
                return Some(rt);
            }
            break;
        }
    }
    None
}

fn is_process_tracked_runtime(runtime: &str) -> bool {
    matches!(
        runtime,
        "pi" | "codex" | "claude" | "antigravity" | "cursor" | "opencode" | "kimi"
    )
}

fn is_uuid_like(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &c) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if c != b'-' {
                return false;
            }
        } else if !c.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn is_non_interactive_args(runtime: &str, args: &[String]) -> bool {
    let mut skip_next = false;
    for arg in args.iter().skip(1) {
        if skip_next {
            skip_next = false;
            continue;
        }
        let a = arg.as_str();
        // Skip flag arguments that take a value so their values aren't misread as subcommands.
        if matches!(
            a,
            "-s" | "--session"
                | "--session-id"
                | "-r"
                | "--resume"
                | "--conversation"
                | "--model"
                | "-m"
                | "--cwd"
                | "-C"
                | "--prompt"
                | "--settings"
        ) {
            skip_next = true;
            continue;
        }
        match runtime {
            "opencode" => {
                if matches!(
                    a,
                    "run"
                        | "acp"
                        | "serve"
                        | "web"
                        | "mcp"
                        | "stats"
                        | "export"
                        | "auth"
                        | "upgrade"
                        | "models"
                        | "completion"
                        | "debug"
                ) {
                    return true;
                }
            }
            "pi" => {
                if matches!(
                    a,
                    "-p" | "--print" | "auth" | "install" | "update" | "uninstall" | "config"
                ) {
                    return true;
                }
            }
            "claude" => {
                if matches!(
                    a,
                    "-p" | "--print" | "mcp" | "doctor" | "update" | "setup-token"
                ) {
                    return true;
                }
            }
            "kimi" => {
                if matches!(a, "-p" | "--print" | "server" | "web" | "auth") {
                    return true;
                }
            }
            "antigravity" => {
                if matches!(a, "acp" | "--headless" | "mcp" | "auth") {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn has_continue_flag(args: &[String]) -> bool {
    args.iter()
        .skip(1)
        .any(|a| matches!(a.as_str(), "-c" | "--continue"))
}

fn antigravity_presence_lock_id(path: &str) -> Option<&str> {
    let p = Path::new(path);
    let parent_name = p
        .parent()
        .and_then(|d| d.file_name())
        .and_then(|s| s.to_str())?;
    let name = p.file_name()?.to_str()?;
    if parent_name == "presence" {
        let stem = name.strip_suffix(".lock")?;
        return (!stem.is_empty()).then_some(stem);
    }
    None
}

/// Extract Antigravity session ID from an open presence lock path:
/// - `.../<root>/presence/<session_id>.lock`
///
/// Historical `conversations/<uuid>.db*` files are intentionally excluded: a newly started
/// bare `agy` process opens hundreds of historical conversation DBs in parallel during
/// startup `ListConversations` before creating its own conversation, which would falsely
/// bind the new PID to an unrelated historical session.
fn antigravity_presence_session_id(path: &str) -> Option<&str> {
    antigravity_presence_lock_id(path)
}

fn normalize_cursor_store_open_path(path: &str) -> Option<String> {
    if let Some(base) = path.strip_suffix("/store.db-wal") {
        Some(format!("{base}/store.db"))
    } else if let Some(base) = path.strip_suffix("/store.db-shm") {
        Some(format!("{base}/store.db"))
    } else if path.ends_with("/store.db") {
        Some(path.to_owned())
    } else {
        None
    }
}

fn extract_codex_rollout_uuid(path: &str) -> Option<String> {
    let stem = Path::new(path).file_stem()?.to_str()?;
    if !stem.starts_with("rollout-") || stem.len() < 36 {
        return None;
    }
    let tail = &stem[stem.len() - 36..];
    is_uuid_like(tail).then(|| tail.to_owned())
}

fn cursor_subagent_parent_id(store_db_path: &str) -> Option<String> {
    let store = Path::new(store_db_path);
    let dir = store.parent()?;
    let meta_bytes = std::fs::read(dir.join("meta.json")).ok()?;
    let meta: serde_json::Value = serde_json::from_slice(&meta_bytes).ok()?;
    if meta["isSubagent"].as_bool() != Some(true) {
        return None;
    }
    for key in ["rootParentAgentId", "parentAgentId"] {
        if let Some(id) = meta[key].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(id.to_owned());
        }
    }
    let conn = crate::parsers::open_sqlite_ro_low_io(store, 100).ok()?;
    let raw: String = conn
        .query_row("SELECT value FROM meta WHERE key = '0'", [], |r| r.get(0))
        .ok()?;
    let decoded = if raw.trim().starts_with('{') {
        serde_json::from_str::<serde_json::Value>(&raw).ok()
    } else {
        let hex_bytes: Option<Vec<u8>> = raw.len().is_multiple_of(2).then(|| {
            (0..raw.len())
                .step_by(2)
                .filter_map(|i| u8::from_str_radix(&raw[i..i + 2], 16).ok())
                .collect()
        });
        hex_bytes.and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
    }?;
    let sub = decoded.get("subagentInfo")?;
    for key in ["rootParentAgentId", "parentAgentId"] {
        if let Some(id) = sub[key].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(id.to_owned());
        }
    }
    None
}

fn is_tracked_open_path(path: &str) -> bool {
    path.ends_with(".jsonl")
        || normalize_cursor_store_open_path(path).is_some()
        || antigravity_presence_session_id(path).is_some()
}

fn flag_value<'a>(args: &'a [String], names: &[&str]) -> Option<&'a str> {
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        for &name in names {
            if arg == name {
                return iter
                    .next()
                    .map(String::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.starts_with('-'));
            }
            if let Some(rest) = arg.strip_prefix(name).and_then(|r| r.strip_prefix('=')) {
                let val = rest.trim();
                if !val.is_empty() {
                    return Some(val);
                }
            }
        }
    }
    None
}

fn argv_session_hint(runtime: &str, args: &[String]) -> Option<ArgvSessionHint> {
    match runtime {
        "antigravity" => flag_value(args, &["--conversation", "--resume", "-r"])
            .map(|v| ArgvSessionHint::Id(v.to_owned())),
        "pi" => {
            if let Some(v) = flag_value(args, &["--session"]) {
                if v.contains('/') || v.ends_with(".jsonl") {
                    Some(ArgvSessionHint::Path(v.to_owned()))
                } else {
                    Some(ArgvSessionHint::Id(v.to_owned()))
                }
            } else {
                flag_value(args, &["--session-id"]).map(|v| ArgvSessionHint::Id(v.to_owned()))
            }
        }
        "claude" => flag_value(args, &["--resume", "-r", "--session-id"])
            .map(|v| ArgvSessionHint::Id(v.to_owned())),
        "cursor" => flag_value(args, &["--resume"]).map(|v| ArgvSessionHint::Id(v.to_owned())),
        "codex" => {
            let mut iter = args.iter().skip(1);
            while let Some(arg) = iter.next() {
                if arg == "resume" {
                    for next in iter {
                        let trimmed = next.trim();
                        if trimmed.is_empty() || trimmed.starts_with('-') {
                            continue;
                        }
                        return Some(ArgvSessionHint::Id(trimmed.to_owned()));
                    }
                    return None;
                }
            }
            None
        }
        "opencode" => {
            flag_value(args, &["--session", "-s"]).map(|v| ArgvSessionHint::Id(v.to_owned()))
        }
        _ => None,
    }
}

fn canonical_path_str(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    std::fs::canonicalize(raw)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| raw.to_owned())
}

#[cfg(target_os = "macos")]
mod macos_proc {
    use std::collections::HashMap;
    use std::ffi::c_void;

    use super::ProcInfo;

    const PROC_PIDLISTFDS: i32 = 1;
    const PROC_PIDFDVNODEPATHINFO: i32 = 2;
    const PROC_PIDTBSDINFO: i32 = 3;
    const PROC_PIDVNODEPATHINFO: i32 = 9;
    const PROX_FDTYPE_VNODE: u32 = 1;
    const SZOMB: u32 = 5;

    const CTL_KERN: i32 = 1;
    const KERN_PROCARGS2: i32 = 49;

    const BSDINFO_SIZE: usize = 136;
    const BSDINFO_STATUS_OFF: usize = 4;
    const BSDINFO_COMM_OFF: usize = 48;
    const BSDINFO_COMM_LEN: usize = 16;
    const BSDINFO_NAME_OFF: usize = 64;
    const BSDINFO_NAME_LEN: usize = 32;
    const BSDINFO_START_SEC_OFF: usize = 120;

    const VNODE_PATHINFO_SIZE: usize = 1200;
    const VNODE_PATH_OFF: usize = 176;
    const VNODE_PATH_LEN: usize = 1024;

    const PROC_VNODEPATHINFO_SIZE: usize = 2352;
    const PROC_VNODE_CDIR_OFF: usize = 152;
    const PROC_VNODE_CDIR_LEN: usize = 1024;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ProcFdInfo {
        proc_fd: i32,
        proc_fdtype: u32,
    }

    extern "C" {
        fn proc_listallpids(buffer: *mut c_void, buffersize: i32) -> i32;
        fn proc_pidinfo(
            pid: i32,
            flavor: i32,
            arg: u64,
            buffer: *mut c_void,
            buffersize: i32,
        ) -> i32;
        fn proc_pidfdinfo(
            pid: i32,
            fd: i32,
            flavor: i32,
            buffer: *mut c_void,
            buffersize: i32,
        ) -> i32;
        fn sysctl(
            name: *const i32,
            namelen: u32,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *const c_void,
            newlen: usize,
        ) -> i32;
    }

    fn cstr_slice(buf: &[u8]) -> &str {
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        std::str::from_utf8(&buf[..len]).unwrap_or("")
    }

    fn proc_args(pid: i32) -> Vec<String> {
        let mib = [CTL_KERN, KERN_PROCARGS2, pid];
        let mut size: usize = 0;
        // SAFETY: null `oldp` queries required buffer size.
        let rc = unsafe {
            sysctl(
                mib.as_ptr(),
                mib.len() as u32,
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null(),
                0,
            )
        };
        if rc != 0 || !(4..=256 * 1024).contains(&size) {
            return Vec::new();
        }
        let mut buf = vec![0u8; size];
        // SAFETY: `buf` has `size` writable bytes.
        let rc = unsafe {
            sysctl(
                mib.as_ptr(),
                mib.len() as u32,
                buf.as_mut_ptr().cast::<c_void>(),
                &mut size,
                std::ptr::null(),
                0,
            )
        };
        if rc != 0 || size < 4 {
            return Vec::new();
        }
        let slice = &buf[..size];
        let argc = i32::from_ne_bytes(slice[..4].try_into().unwrap_or([0; 4]));
        if argc <= 0 {
            return Vec::new();
        }
        let mut pos = 4usize;
        // Skip exec_path (NUL-terminated) and trailing NUL padding.
        while pos < slice.len() && slice[pos] != 0 {
            pos += 1;
        }
        while pos < slice.len() && slice[pos] == 0 {
            pos += 1;
        }
        let mut args = Vec::with_capacity((argc as usize).min(32));
        for _ in 0..(argc as usize).min(64) {
            if pos >= slice.len() {
                break;
            }
            let start = pos;
            while pos < slice.len() && slice[pos] != 0 {
                pos += 1;
            }
            let s = std::str::from_utf8(&slice[start..pos]).unwrap_or("");
            if !s.is_empty() || args.is_empty() {
                args.push(s.to_owned());
            }
            pos += 1;
        }
        args
    }

    fn proc_cwd(pid: i32) -> Option<String> {
        let mut buf = [0u8; PROC_VNODEPATHINFO_SIZE];
        // SAFETY: `buf` is 2352 bytes matching `struct proc_vnodepathinfo`.
        let ret = unsafe {
            proc_pidinfo(
                pid,
                PROC_PIDVNODEPATHINFO,
                0,
                buf.as_mut_ptr().cast::<c_void>(),
                PROC_VNODEPATHINFO_SIZE as i32,
            )
        };
        if ret != PROC_VNODEPATHINFO_SIZE as i32 {
            return None;
        }
        let path = cstr_slice(&buf[PROC_VNODE_CDIR_OFF..PROC_VNODE_CDIR_OFF + PROC_VNODE_CDIR_LEN]);
        (!path.is_empty()).then(|| path.to_owned())
    }

    pub(super) fn proc_start_sec(pid: i32) -> Option<u64> {
        if pid <= 0 {
            return None;
        }
        let mut bsd = [0u8; BSDINFO_SIZE];
        // SAFETY: `bsd` is a 136-byte buffer matching `struct proc_bsdinfo`.
        let ret = unsafe {
            proc_pidinfo(
                pid,
                PROC_PIDTBSDINFO,
                0,
                bsd.as_mut_ptr().cast::<c_void>(),
                BSDINFO_SIZE as i32,
            )
        };
        if ret != BSDINFO_SIZE as i32 {
            return None;
        }
        let status = u32::from_ne_bytes(
            bsd[BSDINFO_STATUS_OFF..BSDINFO_STATUS_OFF + 4]
                .try_into()
                .unwrap_or([0; 4]),
        );
        if status == SZOMB {
            return None;
        }
        let start_sec = u64::from_ne_bytes(
            bsd[BSDINFO_START_SEC_OFF..BSDINFO_START_SEC_OFF + 8]
                .try_into()
                .unwrap_or([0; 8]),
        );
        (start_sec > 0).then_some(start_sec)
    }

    pub(super) fn process_snapshot() -> HashMap<u32, ProcInfo> {
        let mut map = HashMap::new();
        // SAFETY: passing null buffer queries the required number of PIDs.
        let count = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
        if count <= 0 {
            return map;
        }
        let capacity = (count as usize).saturating_add(64);
        let mut pids = vec![0i32; capacity];
        // SAFETY: `pids` has `capacity * 4` writable bytes.
        let n = unsafe {
            proc_listallpids(
                pids.as_mut_ptr().cast::<c_void>(),
                (capacity * std::mem::size_of::<i32>()) as i32,
            )
        };
        if n <= 0 {
            return map;
        }
        let mut bsd = [0u8; BSDINFO_SIZE];
        for &pid in &pids[..(n as usize).min(capacity)] {
            if pid <= 0 {
                continue;
            }
            // SAFETY: `bsd` is a 136-byte buffer matching `struct proc_bsdinfo`.
            let ret = unsafe {
                proc_pidinfo(
                    pid,
                    PROC_PIDTBSDINFO,
                    0,
                    bsd.as_mut_ptr().cast::<c_void>(),
                    BSDINFO_SIZE as i32,
                )
            };
            if ret != BSDINFO_SIZE as i32 {
                continue;
            }
            let status = u32::from_ne_bytes(
                bsd[BSDINFO_STATUS_OFF..BSDINFO_STATUS_OFF + 4]
                    .try_into()
                    .unwrap_or([0; 4]),
            );
            if status == SZOMB {
                continue;
            }
            let name = cstr_slice(&bsd[BSDINFO_NAME_OFF..BSDINFO_NAME_OFF + BSDINFO_NAME_LEN]);
            let comm = cstr_slice(&bsd[BSDINFO_COMM_OFF..BSDINFO_COMM_OFF + BSDINFO_COMM_LEN]);
            let mut args: Option<Vec<String>> = None;
            let runtime = super::process_runtime(if !name.is_empty() { name } else { comm })
                .or_else(|| super::process_runtime(comm))
                .or_else(|| {
                    if super::is_interpreter_name(name)
                        || super::is_interpreter_name(comm)
                        || name == "MainThread"
                        || comm == "MainThread"
                    {
                        let fetched = proc_args(pid);
                        let rt = super::runtime_from_args(&fetched);
                        args = Some(fetched);
                        rt
                    } else {
                        None
                    }
                });
            let Some(runtime) = runtime else {
                continue;
            };
            let start_sec = u64::from_ne_bytes(
                bsd[BSDINFO_START_SEC_OFF..BSDINFO_START_SEC_OFF + 8]
                    .try_into()
                    .unwrap_or([0; 8]),
            );
            let args = args.unwrap_or_else(|| proc_args(pid));
            let cwd = if matches!(runtime, "pi" | "opencode") {
                proc_cwd(pid)
            } else {
                None
            };
            map.insert(
                pid as u32,
                ProcInfo {
                    runtime,
                    start_sec,
                    args,
                    cwd,
                },
            );
        }
        map
    }

    pub(super) fn open_histories(pids: &[u32]) -> Vec<(u32, String)> {
        let mut out = Vec::new();
        let mut fd_buf: Vec<ProcFdInfo> = Vec::new();
        let mut vnode_buf = [0u8; VNODE_PATHINFO_SIZE];
        for &pid in pids {
            // SAFETY: null buffer queries required byte size for FD list.
            let bytes_needed =
                unsafe { proc_pidinfo(pid as i32, PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
            if bytes_needed <= 0 {
                continue;
            }
            let fd_count =
                (bytes_needed as usize / std::mem::size_of::<ProcFdInfo>()).saturating_add(16);
            fd_buf.resize(
                fd_count,
                ProcFdInfo {
                    proc_fd: 0,
                    proc_fdtype: 0,
                },
            );
            // SAFETY: `fd_buf` has `fd_count * 8` writable bytes.
            let filled = unsafe {
                proc_pidinfo(
                    pid as i32,
                    PROC_PIDLISTFDS,
                    0,
                    fd_buf.as_mut_ptr().cast::<c_void>(),
                    (fd_count * std::mem::size_of::<ProcFdInfo>()) as i32,
                )
            };
            if filled <= 0 {
                continue;
            }
            let actual = (filled as usize / std::mem::size_of::<ProcFdInfo>()).min(fd_count);
            for fd in &fd_buf[..actual] {
                if fd.proc_fdtype != PROX_FDTYPE_VNODE {
                    continue;
                }
                // SAFETY: `vnode_buf` is 1200 bytes matching `struct vnode_fdinfowithpath`.
                let ret = unsafe {
                    proc_pidfdinfo(
                        pid as i32,
                        fd.proc_fd,
                        PROC_PIDFDVNODEPATHINFO,
                        vnode_buf.as_mut_ptr().cast::<c_void>(),
                        VNODE_PATHINFO_SIZE as i32,
                    )
                };
                if ret <= 0 {
                    continue;
                }
                let path = cstr_slice(&vnode_buf[VNODE_PATH_OFF..VNODE_PATH_OFF + VNODE_PATH_LEN]);
                if super::is_tracked_open_path(path) {
                    out.push((pid, path.to_owned()));
                }
            }
        }
        out
    }
}

#[cfg(target_os = "macos")]
fn process_snapshot() -> HashMap<u32, ProcInfo> {
    macos_proc::process_snapshot()
}

#[cfg(not(target_os = "macos"))]
fn process_snapshot() -> HashMap<u32, ProcInfo> {
    let Ok(output) = Command::new("ps")
        .args(["-axww", "-o", "pid=,etime=,stat=,args="])
        .output()
    else {
        return HashMap::new();
    };
    if !output.status.success() {
        return HashMap::new();
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid: u32 = fields.next()?.parse().ok()?;
            let elapsed = elapsed_seconds(fields.next()?)?;
            if fields.next()?.starts_with('Z') {
                return None;
            }
            let args: Vec<String> = fields.map(str::to_owned).collect();
            let runtime = runtime_from_args(&args)?;
            let cwd = if matches!(runtime, "pi" | "opencode") {
                std::fs::read_link(format!("/proc/{pid}/cwd"))
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
            } else {
                None
            };
            Some((
                pid,
                ProcInfo {
                    runtime,
                    start_sec: now.saturating_sub(elapsed),
                    args,
                    cwd,
                },
            ))
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn open_histories(pids: &[u32]) -> Vec<(u32, String)> {
    pids.iter()
        .flat_map(|&pid| {
            std::fs::read_dir(format!("/proc/{pid}/fd"))
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(move |entry| {
                    let path = std::fs::read_link(entry.path())
                        .ok()?
                        .to_string_lossy()
                        .into_owned();
                    is_tracked_open_path(&path).then_some((pid, path))
                })
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn open_histories(pids: &[u32]) -> Vec<(u32, String)> {
    macos_proc::open_histories(pids)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn open_histories(_pids: &[u32]) -> Vec<(u32, String)> {
    Vec::new()
}

fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // SAFETY: `kill(pid, 0)` only checks process existence without sending a signal.
        let rc = unsafe { kill(pid as i32, 0) };
        if rc == 0 {
            return true;
        }
        let err = std::io::Error::last_os_error();
        // EPERM means the process exists but belongs to another user.
        err.raw_os_error() == Some(1)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// Reads `~/.claude/sessions/<pid>.json` registrations for live Claude Code sessions.
fn claude_registered_sessions(home: &Path) -> HashMap<String, Vec<u32>> {
    let mut map: HashMap<String, Vec<u32>> = HashMap::new();
    let root = crate::parsers::env_dir("CLAUDE_CONFIG_DIR")
        .unwrap_or_else(|| home.join(".claude"))
        .join("sessions");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return map;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(pid) = stem.parse::<u32>() else {
            continue;
        };
        if !pid_is_alive(pid) {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        if let Some(sid) = val
            .get("sessionId")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            map.entry(sid.to_owned()).or_default().push(pid);
        }
    }
    map
}

fn pi_session_created_ts(session: &SessionInfo) -> f64 {
    if !session.path.is_empty() {
        if let Ok(mut f) = std::fs::File::open(&session.path) {
            use std::io::Read;
            let mut buf = [0u8; 512];
            if let Ok(n) = f.read(&mut buf) {
                if let Some(first_line) = buf[..n].split(|&b| b == b'\n').next() {
                    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(first_line) {
                        if let Some(ts) = crate::parsers::parse_json_timestamp(val.get("timestamp"))
                        {
                            return ts;
                        }
                    }
                }
            }
        }
    }
    session.event_time.unwrap_or(session.file_mtime)
}

fn pi_claims(home: &Path) -> HashMap<String, String> {
    let root = crate::parsers::env_dir("SESHKIT_CACHE_DIR").unwrap_or_else(|| {
        crate::parsers::env_dir("XDG_CACHE_HOME")
            .unwrap_or_else(|| home.join(".cache"))
            .join("seshkit")
    });
    std::fs::read(root.join("pi-live-pids.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn pick_unclaimed_pid(pids: Option<&Vec<u32>>, claimed: &HashSet<u32>) -> Option<u32> {
    pids?
        .iter()
        .copied()
        .filter(|pid| !claimed.contains(pid))
        .min()
}

#[cfg(test)]
fn apply_with_snapshot(
    sessions: &mut [SessionInfo],
    processes: &HashMap<u32, ProcInfo>,
    open_paths: &[(u32, String)],
    claims: &HashMap<String, String>,
) {
    apply_with_snapshot_and_claude(sessions, processes, open_paths, claims, &HashMap::new());
}

fn apply_with_snapshot_and_claude(
    sessions: &mut [SessionInfo],
    processes: &HashMap<u32, ProcInfo>,
    open_paths: &[(u32, String)],
    claims: &HashMap<String, String>,
    claude_sessions: &HashMap<String, Vec<u32>>,
) {
    // Always reset tracked runtimes first so exited processes never leave stale `live=true`.
    for s in sessions.iter_mut() {
        if is_process_tracked_runtime(&s.source) {
            s.live = false;
            s.pid = None;
            s.pid_started_at = None;
        }
    }

    let interactive_procs: HashMap<u32, &ProcInfo> = processes
        .iter()
        .filter(|(_, p)| !is_non_interactive_args(p.runtime, &p.args))
        .map(|(&pid, p)| (pid, p))
        .collect();

    let mut files: HashMap<(&str, String), Vec<u32>> = HashMap::new();
    let mut by_open_lock: HashMap<(&str, String), Vec<u32>> = HashMap::new();
    let mut by_open_db: HashMap<(&str, String), Vec<u32>> = HashMap::new();
    let mut by_argv_id: HashMap<(&str, String), Vec<u32>> = HashMap::new();

    for (pid, path) in open_paths {
        let Some(proc_info) = interactive_procs.get(pid) else {
            continue;
        };
        if path.ends_with(".jsonl") {
            let canon = canonical_path_str(path);
            files
                .entry((proc_info.runtime, canon))
                .or_default()
                .push(*pid);
            if proc_info.runtime == "codex" {
                if let Some(uuid) = extract_codex_rollout_uuid(path) {
                    by_open_lock.entry(("codex", uuid)).or_default().push(*pid);
                }
            }
        } else if let Some(store_path) = normalize_cursor_store_open_path(path) {
            let canon = canonical_path_str(&store_path);
            files
                .entry((proc_info.runtime, canon))
                .or_default()
                .push(*pid);
            if proc_info.runtime == "cursor" {
                if let Some(parent_id) = cursor_subagent_parent_id(&store_path) {
                    by_open_db
                        .entry(("cursor", parent_id))
                        .or_default()
                        .push(*pid);
                }
            }
        } else if proc_info.runtime == "antigravity" {
            if let Some(session_id) = antigravity_presence_lock_id(path) {
                by_open_lock
                    .entry(("antigravity", session_id.to_owned()))
                    .or_default()
                    .push(*pid);
            }
        }
    }

    let mut explicit_pi_pids: HashSet<u32> = HashSet::new();
    let mut explicit_opencode_pids: HashSet<u32> = HashSet::new();
    for (&pid, proc_info) in &interactive_procs {
        if let Some(hint) = argv_session_hint(proc_info.runtime, &proc_info.args) {
            if proc_info.runtime == "pi" {
                explicit_pi_pids.insert(pid);
            } else if proc_info.runtime == "opencode" {
                explicit_opencode_pids.insert(pid);
            }
            match hint {
                ArgvSessionHint::Id(id) => {
                    by_argv_id
                        .entry((proc_info.runtime, id))
                        .or_default()
                        .push(pid);
                }
                ArgvSessionHint::Path(path) => {
                    let canon = canonical_path_str(&path);
                    files
                        .entry((proc_info.runtime, canon))
                        .or_default()
                        .push(pid);
                }
            }
        }
    }

    let mut claimed_pids: HashSet<u32> = HashSet::new();
    let mut claimed_sessions: HashSet<usize> = HashSet::new();
    let canon_paths: Vec<String> = sessions
        .iter()
        .map(|s| {
            if s.source == "cursor" && !s.path.is_empty() && Path::new(&s.path).is_dir() {
                canonical_path_str(&Path::new(&s.path).join("store.db").to_string_lossy())
            } else {
                canonical_path_str(&s.path)
            }
        })
        .collect();

    // Pass 1: Strongest runtime-owned live signals (open history file, Antigravity presence lock,
    // Codex open rollout UUID, Claude `~/.claude/sessions/<pid>.json` registration).
    for (idx, session) in sessions.iter_mut().enumerate() {
        let from_file = (!canon_paths[idx].is_empty())
            .then(|| {
                pick_unclaimed_pid(
                    files.get(&(session.source.as_str(), canon_paths[idx].clone())),
                    &claimed_pids,
                )
            })
            .flatten();
        let from_lock = pick_unclaimed_pid(
            by_open_lock.get(&(session.source.as_str(), session.id.clone())),
            &claimed_pids,
        );
        let from_claude = if session.source == "claude" {
            pick_unclaimed_pid(claude_sessions.get(&session.id), &claimed_pids)
        } else {
            None
        };
        if let Some(pid) = from_file.or(from_lock).or(from_claude) {
            session.pid = Some(pid);
            session.pid_started_at = processes.get(&pid).map(|p| p.start_sec).filter(|&s| s > 0);
            session.live = true;
            claimed_pids.insert(pid);
            claimed_sessions.insert(idx);
        }
    }

    // Pass 2: Open secondary DBs (Cursor subagent parent).
    for (idx, session) in sessions.iter_mut().enumerate() {
        if claimed_sessions.contains(&idx) {
            continue;
        }
        if let Some(pid) = pick_unclaimed_pid(
            by_open_db.get(&(session.source.as_str(), session.id.clone())),
            &claimed_pids,
        ) {
            session.pid = Some(pid);
            session.pid_started_at = processes.get(&pid).map(|p| p.start_sec).filter(|&s| s > 0);
            session.live = true;
            claimed_pids.insert(pid);
            claimed_sessions.insert(idx);
        }
    }

    // Pass 3: Argv session hints (strictly unclaimed PIDs so switching sessions inside one process
    // never leaves a ghost `live=true` on the previously started argv session!).
    for (idx, session) in sessions.iter_mut().enumerate() {
        if claimed_sessions.contains(&idx) {
            continue;
        }
        let from_argv = pick_unclaimed_pid(
            by_argv_id.get(&(session.source.as_str(), session.id.clone())),
            &claimed_pids,
        );
        let from_claim = if session.source == "pi" {
            claims
                .iter()
                .filter_map(|(key, id)| {
                    if *id != session.id {
                        return None;
                    }
                    let (pid, started) = key.split_once(':')?;
                    let pid = pid.parse::<u32>().ok()?;
                    let started = started.parse::<u64>().ok()?;
                    if claimed_pids.contains(&pid) {
                        return None;
                    }
                    let proc_info = interactive_procs.get(&pid)?;
                    (proc_info.runtime == "pi"
                        && proc_info.start_sec.abs_diff(started) <= 2
                        && session.file_mtime >= started as f64)
                        .then_some(pid)
                })
                .min()
        } else {
            None
        };
        if let Some(pid) = from_argv.or(from_claim) {
            session.pid = Some(pid);
            session.pid_started_at = processes.get(&pid).map(|p| p.start_sec).filter(|&s| s > 0);
            session.live = true;
            claimed_pids.insert(pid);
            claimed_sessions.insert(idx);
        }
    }

    // Pass 4a: Bare Pi TUI processes (`-c`/`--continue` or new session created near start_sec).
    // Pi records its session header `timestamp` at process initialization (~1-2s after `start_sec`),
    // even if the first message is sent later. Bounding the creation window and picking the
    // candidate closest to `start_sec` prevents an older bare/idle `pi` process in the same CWD
    // from hijacking a newer exited session as a false `External live` match.
    const BARE_PI_CREATION_WINDOW_SECS: f64 = 300.0;
    let mut bare_pi_procs: Vec<(u32, u64, String, bool)> = interactive_procs
        .iter()
        .filter(|(&pid, p)| {
            p.runtime == "pi" && !claimed_pids.contains(&pid) && !explicit_pi_pids.contains(&pid)
        })
        .filter_map(|(&pid, p)| {
            let cwd = p.cwd.as_deref().map(canonical_path_str)?;
            (!cwd.is_empty()).then_some((pid, p.start_sec, cwd, has_continue_flag(&p.args)))
        })
        .collect();
    if !bare_pi_procs.is_empty() {
        bare_pi_procs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let mut pi_candidates: Vec<(usize, String, f64, f64)> = sessions
            .iter()
            .enumerate()
            .filter(|(idx, s)| {
                s.source == "pi" && !claimed_sessions.contains(idx) && !s.cwd.is_empty()
            })
            .map(|(idx, s)| {
                (
                    idx,
                    canonical_path_str(&s.cwd),
                    pi_session_created_ts(s),
                    s.file_mtime,
                )
            })
            .collect();
        pi_candidates.sort_by(|a, b| b.3.total_cmp(&a.3));

        for (pid, start_sec, proc_cwd, is_continue) in bare_pi_procs {
            let start_f = start_sec as f64;
            let matched = if is_continue {
                pi_candidates
                    .iter()
                    .find(|(idx, s_cwd, _, _)| {
                        !claimed_sessions.contains(idx) && *s_cwd == proc_cwd
                    })
                    .map(|&(idx, _, _, _)| idx)
            } else {
                pi_candidates
                    .iter()
                    .filter(|(idx, s_cwd, created_ts, _)| {
                        !claimed_sessions.contains(idx)
                            && *s_cwd == proc_cwd
                            && *created_ts + 2.0 >= start_f
                            && *created_ts <= start_f + BARE_PI_CREATION_WINDOW_SECS
                    })
                    .min_by(|a, b| {
                        (a.2 - start_f)
                            .abs()
                            .total_cmp(&(b.2 - start_f).abs())
                            .then_with(|| b.3.total_cmp(&a.3))
                    })
                    .map(|&(idx, _, _, _)| idx)
            };
            if let Some(idx) = matched {
                sessions[idx].pid = Some(pid);
                sessions[idx].pid_started_at = (start_sec > 0).then_some(start_sec);
                sessions[idx].live = true;
                claimed_pids.insert(pid);
                claimed_sessions.insert(idx);
            }
        }
    }

    // Pass 4b: Bare OpenCode TUI processes (`-c`/`--continue` or 1-to-1 CWD match).
    let mut bare_oc_procs: Vec<(u32, u64, String, bool)> = interactive_procs
        .iter()
        .filter(|(&pid, p)| {
            p.runtime == "opencode"
                && !claimed_pids.contains(&pid)
                && !explicit_opencode_pids.contains(&pid)
        })
        .filter_map(|(&pid, p)| {
            let cwd = p.cwd.as_deref().map(canonical_path_str)?;
            (!cwd.is_empty()).then_some((pid, p.start_sec, cwd, has_continue_flag(&p.args)))
        })
        .collect();
    if !bare_oc_procs.is_empty() {
        bare_oc_procs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let mut oc_candidates: Vec<(usize, String, f64)> = sessions
            .iter()
            .enumerate()
            .filter(|(idx, s)| {
                s.source == "opencode" && !claimed_sessions.contains(idx) && !s.cwd.is_empty()
            })
            .map(|(idx, s)| (idx, canonical_path_str(&s.cwd), s.file_mtime))
            .collect();
        oc_candidates.sort_by(|a, b| b.2.total_cmp(&a.2));

        for (pid, start_sec, proc_cwd, is_continue) in bare_oc_procs {
            if let Some(&(idx, _, _)) = oc_candidates.iter().find(|(idx, s_cwd, mtime)| {
                !claimed_sessions.contains(idx)
                    && *s_cwd == proc_cwd
                    && (is_continue || *mtime + 2.0 >= start_sec as f64)
            }) {
                sessions[idx].pid = Some(pid);
                sessions[idx].pid_started_at = (start_sec > 0).then_some(start_sec);
                sessions[idx].live = true;
                claimed_pids.insert(pid);
                claimed_sessions.insert(idx);
            }
        }
    }
}

/// Returns the Unix epoch start time (seconds) of a live OS process, if available.
pub fn process_start_sec(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        macos_proc::proc_start_sec(pid as i32)
    }
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after_comm = stat.rsplit_once(')')?.1;
        let ticks: u64 = after_comm.split_whitespace().nth(19)?.parse().ok()?;
        let proc_stat = std::fs::read_to_string("/proc/stat").ok()?;
        let btime: u64 = proc_stat
            .lines()
            .find_map(|l| l.strip_prefix("btime ")?.trim().parse().ok())?;
        let clk_tck: u64 = 100;
        let sec = btime.saturating_add(ticks / clk_tck);
        (sec > 0).then_some(sec)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

pub fn apply(sessions: &mut [SessionInfo], home: &Path) {
    if sessions.is_empty() {
        return;
    }
    let runtimes: HashSet<&str> = sessions
        .iter()
        .map(|s| s.source.as_str())
        .filter(|rt| is_process_tracked_runtime(rt))
        .collect();
    if runtimes.is_empty() {
        return;
    }
    let processes = process_snapshot();
    let pids: Vec<_> = processes
        .iter()
        .filter(|(_, p)| runtimes.contains(p.runtime))
        .map(|(&pid, _)| pid)
        .collect();
    let claude_sessions = if runtimes.contains("claude") {
        claude_registered_sessions(home)
    } else {
        HashMap::new()
    };
    if pids.is_empty() && claude_sessions.is_empty() {
        // Clear any stale `live=true` / `pid=Some(...)` when no matching processes remain.
        for s in sessions.iter_mut() {
            if is_process_tracked_runtime(&s.source) {
                s.live = false;
                s.pid = None;
                s.pid_started_at = None;
            }
        }
        return;
    }
    let open_paths = open_histories(&pids);
    let claims = if runtimes.contains("pi") {
        pi_claims(home)
    } else {
        HashMap::new()
    };
    apply_with_snapshot_and_claude(sessions, &processes, &open_paths, &claims, &claude_sessions);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stub_session(source: &str, id: &str, path: &str, cwd: &str, mtime: f64) -> SessionInfo {
        SessionInfo {
            source: source.to_owned(),
            id: id.to_owned(),
            short_id: id.chars().take(8).collect(),
            cwd: cwd.to_owned(),
            cwd_display: cwd.to_owned(),
            mtime,
            display_time: String::new(),
            time_source: "file".to_owned(),
            event_time: Some(mtime),
            file_mtime: mtime,
            size_bytes: 0,
            size_kb: 0.0,
            native_title: None,
            fallback_title: String::new(),
            status_tag: "done".to_owned(),
            live: false,
            pid: None,
            pid_started_at: None,
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: String::new(),
            last_msg_role: None,
            path: path.to_owned(),
            loop_count: None,
            completion_id: String::new(),
            terminal_error_kind: None,
            terminal_error_retryable: None,
            superseded_by: None,
            models: Vec::new(),
        }
    }

    #[test]
    fn parse_ps_elapsed_fields() {
        assert_eq!(elapsed_seconds("08:13"), Some(493));
        assert_eq!(elapsed_seconds("3-01:00:00"), Some(262_800));
        assert_eq!(elapsed_seconds("1:2:3:4"), None);
    }

    #[test]
    fn detects_runtime_from_interpreter_argv() {
        assert_eq!(runtime_from_args(&["pi".into()]), Some("pi"));
        assert_eq!(
            runtime_from_args(&[
                "/opt/homebrew/bin/node".into(),
                "/opt/homebrew/bin/pi".into()
            ]),
            Some("pi")
        );
        assert_eq!(
            runtime_from_args(&[
                "node".into(),
                "/usr/local/bin/claude".into(),
                "--resume".into(),
                "abc".into()
            ]),
            Some("claude")
        );
        assert_eq!(
            runtime_from_args(&["node".into(), "server.js".into()]),
            None
        );
    }

    #[test]
    fn extracts_antigravity_presence_lock_and_argv_hints() {
        assert_eq!(
            antigravity_presence_session_id(
                "/Users/me/.gemini/antigravity-cli/presence/f82cfe5a-0403-47de-99e6-e31d7a31033d.lock"
            ),
            Some("f82cfe5a-0403-47de-99e6-e31d7a31033d")
        );
        assert_eq!(
            antigravity_presence_session_id("/Users/me/.gemini/antigravity-cli/other/foo.lock"),
            None
        );
        assert_eq!(
            argv_session_hint(
                "antigravity",
                &[
                    "agy".into(),
                    "--dangerously-skip-permissions".into(),
                    "--conversation".into(),
                    "d6cd5b8a-78c1-44c7-8943-62ebf68f67bd".into()
                ]
            ),
            Some(ArgvSessionHint::Id(
                "d6cd5b8a-78c1-44c7-8943-62ebf68f67bd".into()
            ))
        );
        assert_eq!(
            argv_session_hint(
                "codex",
                &["codex".into(), "resume".into(), "01a1ce57".into()]
            ),
            Some(ArgvSessionHint::Id("01a1ce57".into()))
        );
    }

    #[test]
    fn recognizes_wrapper_binaries_and_conversation_db_open_paths() {
        assert_eq!(
            process_runtime(
                "/opt/homebrew/lib/node_modules/@anthropic-ai/claude-code/bin/claude.exe"
            ),
            Some("claude")
        );
        assert_eq!(
            process_runtime("/opt/homebrew/lib/node_modules/@opencode/cli/bin/opencode.exe"),
            Some("opencode")
        );
        assert_eq!(
            process_runtime("/Users/me/.local/bin/agent"),
            Some("cursor")
        );
        assert_eq!(process_runtime("cursor-agent"), Some("cursor"));
        assert_eq!(
            antigravity_presence_session_id(
                "/Users/me/.gemini/antigravity-cli/conversations/f938d3fc-5df3-4dd5-b02f-aab8a1439ce0.db"
            ),
            None
        );
        assert_eq!(
            antigravity_presence_session_id(
                "/Users/me/.gemini/antigravity-cli/conversations/f938d3fc-5df3-4dd5-b02f-aab8a1439ce0.db-wal"
            ),
            None
        );
        assert_eq!(
            antigravity_presence_session_id(
                "/Users/me/.gemini/antigravity-cli/conversation_summaries.db"
            ),
            None
        );
        assert_eq!(
            argv_session_hint(
                "claude",
                &[
                    "claude".into(),
                    "--dangerously-skip-permissions".into(),
                    "--session-id".into(),
                    "12345678-1234-4123-8123-123456789abc".into(),
                ]
            ),
            Some(ArgvSessionHint::Id(
                "12345678-1234-4123-8123-123456789abc".into()
            ))
        );
        assert_eq!(
            argv_session_hint(
                "cursor",
                &["agent".into(), "--resume".into(), "chat-9".into()]
            ),
            Some(ArgvSessionHint::Id("chat-9".into()))
        );
    }

    #[test]
    fn open_presence_lock_beats_lower_pid_argv_hint() {
        let mut sessions = vec![stub_session(
            "antigravity",
            "1365c5c1-6070-409a-8e11-552a0acd355d",
            "/tmp/agy/conversations/1365c5c1-6070-409a-8e11-552a0acd355d.db",
            "/tmp",
            2000.0,
        )];
        let mut procs = HashMap::new();
        procs.insert(
            16095,
            ProcInfo {
                runtime: "antigravity",
                start_sec: 1900,
                args: vec![
                    "agy".into(),
                    "--conversation".into(),
                    "1365c5c1-6070-409a-8e11-552a0acd355d".into(),
                ],
                cwd: None,
            },
        );
        procs.insert(
            94860,
            ProcInfo {
                runtime: "antigravity",
                start_sec: 1950,
                args: vec!["agy".into(), "--dangerously-skip-permissions".into()],
                cwd: None,
            },
        );
        let open_paths = vec![(
            94860,
            "/tmp/agy/presence/1365c5c1-6070-409a-8e11-552a0acd355d.lock".into(),
        )];
        apply_with_snapshot(&mut sessions, &procs, &open_paths, &HashMap::new());
        assert!(sessions[0].live);
        assert_eq!(sessions[0].pid, Some(94860));
    }

    #[test]
    fn matches_antigravity_lock_and_bare_pi_tui_one_to_one() {
        let mut sessions = vec![
            stub_session(
                "antigravity",
                "f82cfe5a-0403-47de-99e6-e31d7a31033d",
                "/tmp/agy/conversations/f82cfe5a-0403-47de-99e6-e31d7a31033d.pb",
                "/tmp",
                2000.0,
            ),
            stub_session("pi", "0866f01d", "/tmp/pi/new.jsonl", "/tmp", 2100.0),
            stub_session("pi", "old00001", "/tmp/pi/old.jsonl", "/tmp", 1500.0),
        ];
        let mut procs = HashMap::new();
        procs.insert(
            58255,
            ProcInfo {
                runtime: "antigravity",
                start_sec: 1900,
                args: vec!["agy".into()],
                cwd: None,
            },
        );
        procs.insert(
            23515,
            ProcInfo {
                runtime: "pi",
                start_sec: 2000,
                args: vec!["pi".into()],
                cwd: Some("/tmp".into()),
            },
        );
        let open_paths = vec![(
            58255,
            "/tmp/agy/presence/f82cfe5a-0403-47de-99e6-e31d7a31033d.lock".into(),
        )];
        apply_with_snapshot(&mut sessions, &procs, &open_paths, &HashMap::new());

        assert!(sessions[0].live);
        assert_eq!(sessions[0].pid, Some(58255));
        assert!(sessions[1].live);
        assert_eq!(sessions[1].pid, Some(23515));
        assert!(!sessions[2].live);
        assert_eq!(sessions[2].pid, None);
    }

    #[test]
    fn switching_session_never_leaves_ghost_live_on_argv_session_and_clears_stale_live() {
        let mut sessions = vec![
            stub_session(
                "antigravity",
                "11111111-1111-4111-8111-111111111111",
                "/tmp/agy/brain/11111111-1111-4111-8111-111111111111/transcript_full.jsonl",
                "/tmp",
                2000.0,
            ),
            stub_session(
                "antigravity",
                "22222222-2222-4222-8222-222222222222",
                "/tmp/agy/brain/22222222-2222-4222-8222-222222222222/transcript_full.jsonl",
                "/tmp",
                2050.0,
            ),
        ];
        sessions[0].live = true;
        sessions[0].pid = Some(99999);

        let mut procs = HashMap::new();
        procs.insert(
            7777,
            ProcInfo {
                runtime: "antigravity",
                start_sec: 1900,
                args: vec![
                    "agy".into(),
                    "--conversation".into(),
                    "11111111-1111-4111-8111-111111111111".into(),
                ],
                cwd: None,
            },
        );
        // Process 7777 switched from 11111111 to 22222222 and holds presence lock for 22222222.
        let open_paths = vec![(
            7777,
            "/tmp/agy/presence/22222222-2222-4222-8222-222222222222.lock".into(),
        )];
        apply_with_snapshot(&mut sessions, &procs, &open_paths, &HashMap::new());
        assert!(
            !sessions[0].live && sessions[0].pid.is_none(),
            "old argv session must not remain a ghost live session once PID owns another lock"
        );
        assert!(sessions[1].live && sessions[1].pid == Some(7777));

        // Once process exits, stale live/pid must be cleared.
        apply_with_snapshot(&mut sessions, &HashMap::new(), &[], &HashMap::new());
        assert!(!sessions[1].live && sessions[1].pid.is_none());
    }

    #[test]
    fn presence_lock_outranks_lower_pid_conversation_db_reader() {
        let mut sessions = vec![stub_session(
            "antigravity",
            "33333333-3333-4333-8333-333333333333",
            "/tmp/agy/transcript_full.jsonl",
            "/tmp",
            2000.0,
        )];
        let mut procs = HashMap::new();
        procs.insert(
            1000,
            ProcInfo {
                runtime: "antigravity",
                start_sec: 1900,
                args: vec!["agy".into()],
                cwd: None,
            },
        );
        procs.insert(
            5000,
            ProcInfo {
                runtime: "antigravity",
                start_sec: 1950,
                args: vec!["agy".into()],
                cwd: None,
            },
        );
        let open_paths = vec![
            (
                1000,
                "/tmp/agy/conversations/33333333-3333-4333-8333-333333333333.db".into(),
            ),
            (
                5000,
                "/tmp/agy/presence/33333333-3333-4333-8333-333333333333.lock".into(),
            ),
        ];
        apply_with_snapshot(&mut sessions, &procs, &open_paths, &HashMap::new());
        assert!(sessions[0].live);
        assert_eq!(sessions[0].pid, Some(5000));
    }

    #[test]
    fn antigravity_startup_list_conversations_db_scan_never_claims_historical_session() {
        let mut sessions = vec![stub_session(
            "antigravity",
            "933fa3f6-14ea-4335-91fe-62e46054e02e",
            "/tmp/agy/brain/933fa3f6-14ea-4335-91fe-62e46054e02e/.system_generated/logs/transcript_full.jsonl",
            "/Users/me/Codes/PocketDesktop",
            1795708238.0,
        )];
        let mut procs = HashMap::new();
        // Newly spawned bare `agy` running startup `ListConversations` before creating its own conversation.
        procs.insert(
            92468,
            ProcInfo {
                runtime: "antigravity",
                start_sec: 1797066895,
                args: vec![
                    "agy".into(),
                    "--dangerously-skip-permissions".into(),
                    "--model".into(),
                    "gemini-4-neon-high".into(),
                ],
                cwd: Some("/Users/me/Codes/Corral".into()),
            },
        );
        let open_paths = vec![
            (
                92468,
                "/tmp/agy/conversations/933fa3f6-14ea-4335-91fe-62e46054e02e.db".into(),
            ),
            (
                92468,
                "/tmp/agy/conversations/933fa3f6-14ea-4335-91fe-62e46054e02e.db-wal".into(),
            ),
            (
                92468,
                "/tmp/agy/conversations/933fa3f6-14ea-4335-91fe-62e46054e02e.db-shm".into(),
            ),
        ];
        apply_with_snapshot(&mut sessions, &procs, &open_paths, &HashMap::new());
        assert!(
            !sessions[0].live && sessions[0].pid.is_none(),
            "startup ListConversations DB reads must never claim a historical session as live"
        );
    }

    #[test]
    fn claude_registry_opencode_bare_and_non_interactive_filtering() {
        let mut sessions = vec![
            stub_session("claude", "claude-s1", "/tmp/c1.jsonl", "/tmp", 2000.0),
            stub_session("opencode", "ses_oc1", "/tmp/oc.db", "/tmp", 2100.0),
            stub_session("opencode", "ses_oc_run", "/tmp/oc.db", "/var", 2100.0),
            stub_session(
                "codex",
                "01a24427-20cc-7a03-bb67-0e2c6b86ba96",
                "/tmp/rollout-2026-12-05T11-02-28-01a24427-20cc-7a03-bb67-0e2c6b86ba96.jsonl",
                "/tmp",
                2100.0,
            ),
        ];
        let mut procs = HashMap::new();
        procs.insert(
            4001,
            ProcInfo {
                runtime: "opencode",
                start_sec: 2050,
                args: vec!["opencode".into()],
                cwd: Some("/tmp".into()),
            },
        );
        // Non-interactive `opencode run` must NOT mark session live.
        procs.insert(
            4002,
            ProcInfo {
                runtime: "opencode",
                start_sec: 2050,
                args: vec!["opencode".into(), "run".into(), "hello".into()],
                cwd: Some("/var".into()),
            },
        );
        // Codex resume with flags before session ID.
        procs.insert(
            4003,
            ProcInfo {
                runtime: "codex",
                start_sec: 2050,
                args: vec![
                    "codex".into(),
                    "resume".into(),
                    "--dangerously-bypass-approvals-and-sandbox".into(),
                    "01a24427-20cc-7a03-bb67-0e2c6b86ba96".into(),
                ],
                cwd: None,
            },
        );
        let mut claude_reg = HashMap::new();
        claude_reg.insert("claude-s1".to_string(), vec![3001]);

        apply_with_snapshot_and_claude(&mut sessions, &procs, &[], &HashMap::new(), &claude_reg);
        assert!(sessions[0].live && sessions[0].pid == Some(3001));
        assert!(sessions[1].live && sessions[1].pid == Some(4001));
        assert!(!sessions[2].live && sessions[2].pid.is_none());
        assert!(sessions[3].live && sessions[3].pid == Some(4003));
    }

    #[test]
    fn bare_pi_prefers_session_created_near_start_and_never_hijacks_later_exited_session() {
        // Case 1: Older bare `pi` (started at t=10_000) has its own session created at t=10_001,
        // while a much newer exited session in the same CWD was created at t=80_000.
        // The process must bind to its own session (t=10_001), never steal the newer one (t=80_000).
        let mut sessions = vec![
            stub_session(
                "pi",
                "newer_exited",
                "/tmp/pi/newer.jsonl",
                "/tmp/proj",
                80_500.0,
            ),
            stub_session(
                "pi",
                "own_session",
                "/tmp/pi/own.jsonl",
                "/tmp/proj",
                10_001.0,
            ),
            // Case 2: Another CWD where an old idle test `pi` (started at t=10_000) has no matching
            // session near t=10_000, and an unrelated exited session was created 14h later.
            stub_session(
                "pi",
                "unrelated_later",
                "/tmp/pi/later.jsonl",
                "/tmp/corral",
                60_000.0,
            ),
        ];
        let mut procs = HashMap::new();
        procs.insert(
            67695,
            ProcInfo {
                runtime: "pi",
                start_sec: 10_000,
                args: vec!["pi".into()],
                cwd: Some("/tmp/proj".into()),
            },
        );
        procs.insert(
            67392,
            ProcInfo {
                runtime: "pi",
                start_sec: 10_000,
                args: vec!["pi".into()],
                cwd: Some("/tmp/corral".into()),
            },
        );

        apply_with_snapshot(&mut sessions, &procs, &[], &HashMap::new());
        assert!(
            !sessions[0].live && sessions[0].pid.is_none(),
            "newer exited Pi session must not be hijacked by an older bare Pi process"
        );
        assert!(
            sessions[1].live && sessions[1].pid == Some(67695),
            "bare Pi process must match the session created closest to its start_sec"
        );
        assert!(
            !sessions[2].live && sessions[2].pid.is_none(),
            "stale bare Pi process with no session near start_sec must not mark a much later session live"
        );
    }

    #[test]
    fn bare_pi_continue_flag_still_matches_most_recent_session_in_cwd() {
        let mut sessions = vec![
            stub_session(
                "pi",
                "latest_mod",
                "/tmp/pi/latest.jsonl",
                "/tmp/proj",
                9_000.0,
            ),
            stub_session(
                "pi",
                "older_mod",
                "/tmp/pi/older.jsonl",
                "/tmp/proj",
                5_000.0,
            ),
        ];
        let mut procs = HashMap::new();
        procs.insert(
            70001,
            ProcInfo {
                runtime: "pi",
                start_sec: 20_000,
                args: vec!["pi".into(), "-c".into()],
                cwd: Some("/tmp/proj".into()),
            },
        );
        apply_with_snapshot(&mut sessions, &procs, &[], &HashMap::new());
        assert!(sessions[0].live && sessions[0].pid == Some(70001));
        assert!(!sessions[1].live && sessions[1].pid.is_none());
    }

    #[test]
    fn acp_processes_are_excluded_as_non_interactive() {
        let mut sessions = vec![
            stub_session(
                "antigravity",
                "aaaaaaaa-1111-4111-8111-111111111111",
                "/tmp/agy/brain/aaaaaaaa-1111-4111-8111-111111111111/transcript_full.jsonl",
                "/tmp/proj",
                2000.0,
            ),
            stub_session("opencode", "ses_oc_acp", "/tmp/oc.db", "/tmp/proj", 2000.0),
        ];
        let mut procs = HashMap::new();
        procs.insert(
            81001,
            ProcInfo {
                runtime: "antigravity",
                start_sec: 1950,
                args: vec!["agy".into(), "acp".into()],
                cwd: Some("/tmp/proj".into()),
            },
        );
        procs.insert(
            81002,
            ProcInfo {
                runtime: "opencode",
                start_sec: 1950,
                args: vec!["opencode".into(), "acp".into()],
                cwd: Some("/tmp/proj".into()),
            },
        );
        let open_paths = vec![(
            81001,
            "/tmp/agy/presence/aaaaaaaa-1111-4111-8111-111111111111.lock".into(),
        )];
        apply_with_snapshot(&mut sessions, &procs, &open_paths, &HashMap::new());
        assert!(
            !sessions[0].live && sessions[0].pid.is_none(),
            "agy acp must not mark session as live outside tmux"
        );
        assert!(
            !sessions[1].live && sessions[1].pid.is_none(),
            "opencode acp must not mark session as live outside tmux"
        );
    }
}
