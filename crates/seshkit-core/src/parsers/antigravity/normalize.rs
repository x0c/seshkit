use super::*;

pub(crate) fn unwrap_user_request(content: &str) -> String {
    if let Some(start) = content.find("<USER_REQUEST>") {
        let rest = &content[start + "<USER_REQUEST>".len()..];
        let inner = if let Some(end) = rest.find("</USER_REQUEST>") {
            &rest[..end]
        } else {
            rest
        };
        return inner.trim().to_string();
    }
    content.trim().to_string()
}

/// Extracts uploaded image paths listed under Antigravity's `<ADDITIONAL_METADATA>`
/// block (`The user has uploaded N image(s):\n- /abs/path/uploaded_media_...`).
pub(crate) fn extract_uploaded_media_paths(content: &str) -> Vec<String> {
    const IMAGE_EXTS: &[&str] = &[
        "png", "jpg", "jpeg", "gif", "webp", "heic", "heif", "bmp", "tif", "tiff",
    ];
    let Some(meta_start) = content.find("<ADDITIONAL_METADATA>") else {
        return Vec::new();
    };
    let rest = &content[meta_start + "<ADDITIONAL_METADATA>".len()..];
    let meta = if let Some(meta_end) = rest.find("</ADDITIONAL_METADATA>") {
        &rest[..meta_end]
    } else {
        rest
    };

    let mut paths = Vec::new();
    let mut in_upload_list = false;
    for raw_line in meta.lines() {
        let line = raw_line.trim();
        if !in_upload_list {
            if line.starts_with("The user has uploaded ") && line.contains("image") {
                in_upload_list = true;
            }
            continue;
        }
        if let Some(item) = line.strip_prefix("- ") {
            let candidate = item.trim();
            let is_path = candidate.starts_with('/') || candidate.starts_with("~/");
            let ext = Path::new(candidate)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase());
            if is_path
                && ext.as_deref().is_some_and(|e| IMAGE_EXTS.contains(&e))
                && !paths.iter().any(|p| p == candidate)
            {
                paths.push(candidate.to_string());
            }
        } else {
            in_upload_list = false;
        }
    }
    paths
}

/// Unwraps `<USER_REQUEST>` while preserving uploaded image paths recorded in
/// `<ADDITIONAL_METADATA>` so conversation transcripts and media preview RPCs
/// retain user-attached images.
pub(crate) fn unwrap_user_request_with_media(content: &str) -> String {
    let body = unwrap_user_request(content);
    let media = extract_uploaded_media_paths(content);
    if media.is_empty() {
        return body;
    }
    let extra: Vec<String> = media
        .into_iter()
        .filter(|path| !body.contains(path.as_str()))
        .collect();
    if extra.is_empty() {
        return body;
    }
    if body.is_empty() {
        extra.join("\n")
    } else {
        format!("{body}\n{}", extra.join("\n"))
    }
}

pub(crate) fn is_human_user_row(entry: &Value) -> bool {
    let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
    if kind != "USER_INPUT" {
        return false;
    }
    if let Some(src) = entry.get("source").and_then(Value::as_str) {
        if matches!(
            src,
            "SYSTEM" | "SUBAGENT" | "BACKGROUND_TASK" | "SCHEDULE" | "TOOL"
        ) {
            return false;
        }
    }
    let raw = entry.get("content").and_then(Value::as_str).unwrap_or("");
    !raw.contains("<SYSTEM_MESSAGE>") || raw.contains("<USER_REQUEST>")
}

pub(crate) fn extract_planner_text(entry: &Value) -> String {
    for key in ["response", "text", "content", "message"] {
        if let Some(s) = entry.get(key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    String::new()
}

pub(crate) fn extract_error_text(entry: &Value) -> Option<String> {
    let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
    if kind == "ERROR_MESSAGE" || kind == "ERROR" {
        for key in ["error", "message", "content", "detail"] {
            if let Some(s) = entry.get(key).and_then(Value::as_str) {
                let t = s.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
        }
    }
    None
}


#[cfg(test)]
mod uploaded_media_tests {
    use super::*;

    #[test]
    fn unwrap_user_request_with_media_preserves_uploaded_images_from_metadata() {
        let raw = "<USER_REQUEST>\n看下这张图\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-12T15:11:18+08:00.\n\nThe user has uploaded 2 image(s):\n- /tmp/brain/abc/.user_uploaded/uploaded_media_0_123.jpg\n- /tmp/brain/abc/.user_uploaded/uploaded_media_1_123.png\nYou can embed these images in an artifact.\n</ADDITIONAL_METADATA>";
        assert_eq!(unwrap_user_request(raw), "看下这张图");
        assert_eq!(
            unwrap_user_request_with_media(raw),
            "看下这张图\n/tmp/brain/abc/.user_uploaded/uploaded_media_0_123.jpg\n/tmp/brain/abc/.user_uploaded/uploaded_media_1_123.png"
        );
    }

    #[test]
    fn unwrap_user_request_with_media_handles_image_only_turn_and_deduplicates() {
        let raw = "<USER_REQUEST>\n\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe user has uploaded 1 image(s):\n- /tmp/brain/abc/.user_uploaded/uploaded_media_1.webp\n- /tmp/brain/abc/.user_uploaded/uploaded_media_1.webp\n</ADDITIONAL_METADATA>";
        assert_eq!(unwrap_user_request(raw), "");
        assert_eq!(
            unwrap_user_request_with_media(raw),
            "/tmp/brain/abc/.user_uploaded/uploaded_media_1.webp"
        );
    }
}
