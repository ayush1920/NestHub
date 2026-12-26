use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Serialize)]
pub struct FsEntryItem {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified_at: String,
    pub kind: &'static str,
    pub mime: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct FsBreadcrumb {
    pub name: String,
    pub path: String,
}

pub fn detect_mime_type(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".mp4") || lower.ends_with(".m4v") {
        "video/mp4"
    } else if lower.ends_with(".mkv") {
        "video/x-matroska"
    } else if lower.ends_with(".webm") {
        "video/webm"
    } else if lower.ends_with(".mov") {
        "video/quicktime"
    } else if lower.ends_with(".ts") {
        "video/mp2t"
    } else if lower.ends_with(".m4a") {
        "audio/mp4"
    } else if lower.ends_with(".mp3") {
        "audio/mpeg"
    } else if lower.ends_with(".flac") {
        "audio/flac"
    } else if lower.ends_with(".wav") {
        "audio/wav"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".pdf") {
        "application/pdf"
    } else if lower.ends_with(".json") {
        "application/json; charset=utf-8"
    } else if lower.ends_with(".vtt") {
        "text/vtt; charset=utf-8"
    } else if lower.ends_with(".torrent") {
        "application/x-bittorrent"
    } else if lower.ends_with(".meta4") || lower.ends_with(".metalink") {
        "application/metalink4+xml"
    } else if lower.ends_with(".txt") || lower.ends_with(".log") || lower.ends_with(".srt") || lower.ends_with(".conf") || lower.ends_with(".md") {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

pub fn classify_file_kind(name: &str, is_dir: bool) -> &'static str {
    if is_dir {
        return "folder";
    }
    let lower = name.to_ascii_lowercase();
    if [".mp4", ".m4v", ".mkv", ".webm", ".mov", ".ts", ".avi"]
        .iter()
        .any(|ext| lower.ends_with(ext))
    {
        "video"
    } else if [".mp3", ".m4a", ".aac", ".flac", ".wav", ".ogg"]
        .iter()
        .any(|ext| lower.ends_with(ext))
    {
        "audio"
    } else if [".jpg", ".jpeg", ".png", ".webp", ".gif", ".svg"]
        .iter()
        .any(|ext| lower.ends_with(ext))
    {
        "image"
    } else if [".txt", ".log", ".srt", ".vtt", ".json", ".md", ".conf"]
        .iter()
        .any(|ext| lower.ends_with(ext))
    {
        "text"
    } else if lower.ends_with(".torrent") {
        "torrent"
    } else if lower.ends_with(".meta4") || lower.ends_with(".metalink") {
        "metalink"
    } else if [".zip", ".tar", ".gz", ".7z", ".rar"]
        .iter()
        .any(|ext| lower.ends_with(ext))
    {
        "archive"
    } else {
        "file"
    }
}

pub fn normalize_rel_parts(raw: &str) -> Result<Vec<String>, (StatusCode, &'static str)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return Ok(Vec::new());
    }
    if trimmed.contains('\0') || trimmed.contains('\\') {
        return Err((StatusCode::BAD_REQUEST, "Invalid path characters"));
    }
    let stripped = trimmed.trim_start_matches('/');
    let mut parts = Vec::new();
    for seg in Path::new(stripped).components() {
        match seg {
            Component::Normal(os) => {
                let s = os
                    .to_str()
                    .ok_or((StatusCode::BAD_REQUEST, "Non-UTF8 path segment"))?;
                if s.is_empty() || s == "." || s == ".." {
                    return Err((StatusCode::BAD_REQUEST, "Invalid path component"));
                }
                parts.push(s.to_string());
            }
            Component::CurDir => {}
            _ => return Err((StatusCode::BAD_REQUEST, "Path traversal is not allowed")),
        }
    }
    Ok(parts)
}

pub fn validate_single_entry_name(raw: &str) -> Result<String, (StatusCode, &'static str)> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err((StatusCode::BAD_REQUEST, "Invalid file or folder name"));
    }
    Ok(trimmed.to_string())
}

pub fn resolve_safe_rel_path(
    root: &Path,
    rel_raw: &str,
    must_exist: bool,
) -> Result<(PathBuf, String), (StatusCode, &'static str)> {
    let canon_root = std::fs::canonicalize(root)
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Download directory unavailable"))?;
    let parts = normalize_rel_parts(rel_raw)?;
    let mut joined = canon_root.clone();
    for p in &parts {
        joined.push(p);
    }
    let rel_clean = parts.join("/");

    if must_exist {
        let canon_target = std::fs::canonicalize(&joined)
            .map_err(|_| (StatusCode::NOT_FOUND, "Path not found"))?;
        if !canon_target.starts_with(&canon_root) {
            return Err((StatusCode::FORBIDDEN, "Path escapes download root"));
        }
        return Ok((canon_target, rel_clean));
    }

    if parts.is_empty() {
        return Ok((canon_root, rel_clean));
    }
    let mut check = joined.parent();
    while let Some(anc) = check {
        if anc.exists() {
            let canon_parent = std::fs::canonicalize(anc)
                .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid parent folder"))?;
            if !canon_parent.starts_with(&canon_root) {
                return Err((StatusCode::FORBIDDEN, "Parent escapes download root"));
            }
            break;
        }
        check = anc.parent();
    }
    Ok((joined, rel_clean))
}

pub fn build_breadcrumbs(rel: &str) -> Vec<FsBreadcrumb> {
    let mut out = vec![FsBreadcrumb {
        name: "Downloads".to_string(),
        path: String::new(),
    }];
    if rel.is_empty() {
        return out;
    }
    let mut acc = Vec::new();
    for seg in rel.split('/').filter(|s| !s.is_empty()) {
        acc.push(seg);
        out.push(FsBreadcrumb {
            name: seg.to_string(),
            path: acc.join("/"),
        });
    }
    out
}

pub async fn list_directory(
    root: &Path,
    rel_raw: &str,
) -> Result<(String, String, Vec<FsBreadcrumb>, Vec<FsEntryItem>), (StatusCode, &'static str)> {
    let (target_dir, clean_rel) = resolve_safe_rel_path(root, rel_raw, true)?;
    let dir_meta = tokio::fs::metadata(&target_dir)
        .await
        .map_err(|_| (StatusCode::NOT_FOUND, "Folder not found"))?;
    if !dir_meta.is_dir() {
        return Err((StatusCode::BAD_REQUEST, "Requested path is not a folder"));
    }

    let mut rd = tokio::fs::read_dir(&target_dir)
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read folder"))?;
    let mut items = Vec::new();
    while let Ok(Some(entry)) = rd.next_entry().await {
        let meta = match entry.metadata().await {
            Ok(m) => m,
            Err(_) => continue,
        };
        let is_dir = meta.is_dir();
        if !is_dir && !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let entry_rel = if clean_rel.is_empty() {
            name.clone()
        } else {
            format!("{clean_rel}/{name}")
        };
        let modified_at = meta
            .modified()
            .ok()
            .map(|t| DateTime::<Utc>::from(t).to_rfc3339())
            .unwrap_or_default();
        let size = if is_dir { 0 } else { meta.len() };
        items.push(FsEntryItem {
            kind: classify_file_kind(&name, is_dir),
            mime: if is_dir {
                "inode/directory"
            } else {
                detect_mime_type(&name)
            },
            name,
            path: entry_rel,
            is_dir,
            size,
            modified_at,
        });
    }

    items.sort_by(|a, b| match (a.is_dir, b.is_dir) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        (true, true) => a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()),
        (false, false) => b
            .modified_at
            .cmp(&a.modified_at)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase())),
    });

    let parent = match clean_rel.rsplit_once('/') {
        Some((p, _)) => p.to_string(),
        None => String::new(),
    };
    let breadcrumbs = build_breadcrumbs(&clean_rel);
    Ok((clean_rel, parent, breadcrumbs, items))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_rel_paths_block_traversal() {
        assert!(normalize_rel_parts("../etc/passwd").is_err());
        assert!(normalize_rel_parts("a\\b").is_err());
        assert!(normalize_rel_parts("foo/../../bar").is_err());
        assert_eq!(normalize_rel_parts("").unwrap(), Vec::<String>::new());
        assert_eq!(
            normalize_rel_parts("/Movies/2026/").unwrap(),
            vec!["Movies".to_string(), "2026".to_string()]
        );
    }

    #[test]
    fn safe_rel_paths_allow_root_and_new_subdirs() {
        let base = std::env::temp_dir().join(format!("nesthub_fs_ops_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let canon_base = std::fs::canonicalize(&base).unwrap();

        let (root_path, root_rel) = resolve_safe_rel_path(&base, "", false).unwrap();
        assert_eq!(root_path, canon_base);
        assert_eq!(root_rel, "");

        let (nested_path, nested_rel) = resolve_safe_rel_path(&base, "Movies/2026", false).unwrap();
        assert_eq!(nested_path, canon_base.join("Movies").join("2026"));
        assert_eq!(nested_rel, "Movies/2026");

        assert!(resolve_safe_rel_path(&base, "../outside", false).is_err());

        let _ = std::fs::remove_dir_all(&base);
    }
}
