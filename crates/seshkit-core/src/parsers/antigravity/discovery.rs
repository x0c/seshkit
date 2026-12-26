use super::*;

pub(super) fn file_mtime_secs(path: &Path) -> Option<f64> {
    let m = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(m.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs_f64())
}

/// Discover Antigravity transcripts modified at or after `start` (epoch secs),
/// preferring `transcript_full.jsonl` over `transcript.jsonl` per conversation.
pub fn discover(home: &Path, start: f64) -> Vec<PathBuf> {
    let mut best: HashMap<String, (PathBuf, bool, f64)> = HashMap::new();
    for root in ROOT_NAMES {
        let brain = home.join(root).join("brain");
        let Ok(entries) = std::fs::read_dir(&brain) else {
            continue;
        };
        for entry in entries.flatten() {
            let conv_dir = entry.path();
            if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                continue;
            }
            let Some(cid) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let logs = conv_dir.join(".system_generated").join("logs");
            let full = logs.join("transcript_full.jsonl");
            let slim = logs.join("transcript.jsonl");
            let (chosen, is_full) = if full.is_file() {
                (full, true)
            } else if slim.is_file() {
                (slim, false)
            } else {
                continue;
            };
            let Some(file_mtime) = file_mtime_secs(&chosen) else {
                continue;
            };
            if file_mtime < start {
                continue;
            }
            match best.get(&cid) {
                None => {
                    best.insert(cid, (chosen, is_full, file_mtime));
                }
                Some((prev_path, prev_full, prev_mtime)) => {
                    let take = (is_full && !*prev_full)
                        || (is_full == *prev_full
                            && (file_mtime > *prev_mtime
                                || (file_mtime == *prev_mtime && chosen < *prev_path)));
                    if take {
                        best.insert(cid, (chosen, is_full, file_mtime));
                    }
                }
            }
        }
    }
    let mut out: Vec<PathBuf> = best.into_values().map(|(p, _, _)| p).collect();
    out.sort();
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_file_uri(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("file://") {
        let decoded = percent_decode(rest);
        if !decoded.is_empty() {
            return Some(decoded);
        }
    } else if trimmed.starts_with('/') {
        return Some(trimmed.to_string());
    }
    None
}

pub fn cwd_from_workspace_uris(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(list) = serde_json::from_str::<Vec<String>>(trimmed) {
        for item in list {
            if let Some(cwd) = decode_file_uri(&item) {
                return Some(cwd);
            }
        }
    }
    let stripped = trimmed
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .next()
        .unwrap_or("")
        .trim()
        .trim_matches('"')
        .trim_matches('\'');
    decode_file_uri(stripped)
}


pub fn conv_id_and_root(path: &Path) -> Option<(String, Option<PathBuf>)> {
    if let Some(logs_dir) = path
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == "logs"))
    {
        if let Some(sys_dir) = logs_dir
            .parent()
            .filter(|p| p.file_name().is_some_and(|n| n == ".system_generated"))
        {
            if let Some(conv_dir) = sys_dir.parent() {
                if let Some(cid) = conv_dir.file_name().and_then(|n| n.to_str()) {
                    if let Some(brain_dir) = conv_dir
                        .parent()
                        .filter(|p| p.file_name().is_some_and(|n| n == "brain"))
                    {
                        if let Some(root) = brain_dir.parent() {
                            return Some((cid.to_string(), Some(root.to_path_buf())));
                        }
                    }
                }
            }
        }
    }
    let cid = path.file_stem()?.to_str()?.to_string();
    Some((cid, None))
}

