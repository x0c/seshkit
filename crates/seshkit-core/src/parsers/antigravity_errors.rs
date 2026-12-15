//! Read the user-facing error from native Antigravity step payloads.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Value};

use crate::parsers::{open_sqlite_ro_low_io, sqlite_file_sig, SqliteFileSig};

#[derive(Clone, Copy)]
enum Wire<'a> {
    Integer(u64),
    Bytes(&'a [u8]),
}

fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        if shift == 63 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 127) << shift;
        if byte & 128 == 0 {
            return Some(value);
        }
    }
    None
}

fn fields(mut bytes: &[u8]) -> Option<HashMap<u64, Wire<'_>>> {
    let mut result = HashMap::new();
    while !bytes.is_empty() {
        let tag = varint(&mut bytes)?;
        let number = tag >> 3;
        if number == 0 {
            return None;
        }
        match tag & 7 {
            0 => {
                result.insert(number, Wire::Integer(varint(&mut bytes)?));
            }
            2 => {
                let length = usize::try_from(varint(&mut bytes)?).ok()?;
                let (field, rest) = bytes.split_at_checked(length)?;
                result.insert(number, Wire::Bytes(field));
                bytes = rest;
            }
            1 => bytes = bytes.get(8..)?,
            5 => bytes = bytes.get(4..)?,
            _ => return None,
        }
    }
    Some(result)
}

fn nested<'a>(row: &HashMap<u64, Wire<'a>>, number: u64) -> Option<HashMap<u64, Wire<'a>>> {
    match row.get(&number)? {
        Wire::Bytes(bytes) => fields(bytes),
        _ => None,
    }
}

fn decode(idx: i64, bytes: &[u8], is_db_tail: bool) -> Option<Value> {
    let step = fields(bytes)?;
    if !matches!(step.get(&1), Some(Wire::Integer(17))) {
        return None;
    }
    let error = nested(&nested(&step, 24)?, 3)?;
    let Wire::Bytes(text) = error.get(&1)? else {
        return None;
    };
    let text = std::str::from_utf8(text).ok()?.trim();
    if text.is_empty() {
        return None;
    }
    let http_status = match error.get(&7) {
        Some(Wire::Integer(code)) if (100..=599).contains(code) => Some(*code),
        _ => None,
    };
    let time = nested(&step, 5)
        .and_then(|meta| nested(&meta, 1))
        .and_then(|stamp| {
            let Wire::Integer(sec) = stamp.get(&1)? else {
                return None;
            };
            let nanos = match stamp.get(&2) {
                Some(Wire::Integer(n)) if *n < 1_000_000_000 => *n,
                None => 0,
                _ => return None,
            };
            Some(*sec as f64 + nanos as f64 / 1e9)
        });
    let mut val = json!({
        "step_index": idx,
        "type": "ERROR_MESSAGE",
        "status": "ERROR",
        "timestamp": time,
        "error": text,
        "_db_error_record": format!("db:step:{idx}"),
        "_db_is_tail": is_db_tail,
    });
    if let Some(code) = http_status {
        val["_db_http_status"] = json!(code);
    }
    Some(val)
}

pub(crate) fn companion_path(path: &Path) -> Option<PathBuf> {
    let item = path.parent()?.parent()?.parent()?;
    let brain = item.parent()?;
    if brain.file_name()? != "brain" {
        return None;
    }
    let mut name = item.file_name()?.to_os_string();
    name.push(".db");
    Some(brain.parent()?.join("conversations").join(name))
}

const ERROR_CACHE_MAX_ENTRIES: usize = 256;

type ErrorCacheMap = HashMap<PathBuf, (SqliteFileSig, Vec<Value>)>;

fn error_cache() -> &'static Mutex<ErrorCacheMap> {
    static CACHE: OnceLock<Mutex<ErrorCacheMap>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn read(path: &Path) -> Option<VecDeque<Value>> {
    let db = companion_path(path)?;
    let sig = sqlite_file_sig(&db)?;
    {
        let guard = error_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_sig, cached_rows)) = guard.get(&db) {
            if *cached_sig == sig {
                return Some(cached_rows.iter().cloned().collect());
            }
        }
    }

    let conn = open_sqlite_ro_low_io(&db, 200).ok()?;
    let max_idx: Option<i64> = conn
        .query_row("SELECT max(idx) FROM steps", [], |r| r.get(0))
        .ok()
        .flatten();
    let mut stmt = conn.prepare("SELECT idx,step_payload FROM steps WHERE step_type=17 AND length(step_payload) BETWEEN 1 AND 1048576 ORDER BY idx").ok()?;
    let mut rows = stmt.query([]).ok()?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().ok()? {
        if let (Ok(idx), Ok(raw)) = (row.get(0), row.get::<_, Vec<u8>>(1)) {
            let is_tail = max_idx == Some(idx);
            if let Some(decoded) = decode(idx, &raw, is_tail) {
                out.push(decoded);
            }
        }
    }
    {
        let mut guard = error_cache().lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= ERROR_CACHE_MAX_ENTRIES && !guard.contains_key(&db) {
            guard.clear();
        }
        guard.insert(db, (sig, out.clone()));
    }
    Some(out.into_iter().collect())
}

pub fn merge_iter<'a>(
    path: &Path,
    source: impl Iterator<Item = Value> + 'a,
) -> impl Iterator<Item = Value> + 'a {
    let mut errors = read(path).unwrap_or_default();
    if path.extension().and_then(|e| e.to_str()) == Some("db") {
        errors.retain(|e| e["_db_is_tail"].as_bool() == Some(true));
    }
    let indices: HashSet<_> = errors
        .iter()
        .filter_map(|v| v["step_index"].as_i64())
        .collect();
    let mut native = source.peekable();
    std::iter::from_fn(move || loop {
        let Some(item) = native.peek() else {
            return errors.pop_front();
        };
        let step = item["step_index"].as_i64();
        if let Some(i) = step {
            if errors
                .front()
                .and_then(|e| e["step_index"].as_i64())
                .is_some_and(|error_index| error_index <= i)
            {
                return errors.pop_front();
            }
            if indices.contains(&i) && item["type"].as_str() == Some("ERROR_MESSAGE") {
                native.next();
                continue;
            }
        }
        return native.next();
    })
}

pub(crate) fn rows<'a>(path: &Path, bytes: &'a [u8]) -> impl Iterator<Item = Value> + 'a {
    let parsed = crate::jsonl::lines(bytes, 0).filter_map(crate::jsonl::parse);
    merge_iter(path, parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decode_only_user_facing_error_field() {
        assert_eq!(
            decode(3, &[8, 17, 194, 1, 5, 26, 3, 10, 1, b'x'], true).unwrap()["error"],
            "x"
        );
        assert!(decode(3, &[8, 17, 194, 1, 6, 26, 3, 10, 1, b'x'], true).is_none());
    }
}
