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

pub fn render_ariang_html(raw_html: &str, proto: &str, host: &str, port: &str) -> String {
    let clean_proto = if proto.eq_ignore_ascii_case("https") {
        "https"
    } else {
        "http"
    };
    let clean_host: String = host
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
        .collect();
    let clean_port: String = port.chars().filter(|c| c.is_ascii_digit()).collect();
    let default_target = "rpcAlias:\"\",rpcHost:\"\",rpcPort:\"6800\",rpcInterface:\"jsonrpc\",protocol:\"http\",httpMethod:\"POST\",rpcRequestHeaders:\"\",secret:\"\"";
    let patched_default = format!(
        "rpcAlias:\"NestHub Aria2\",rpcHost:\"{clean_host}\",rpcPort:\"{clean_port}\",rpcInterface:\"jsonrpc\",protocol:\"{clean_proto}\",httpMethod:\"POST\",rpcRequestHeaders:\"\",secret:\"\""
    );
    let mut out = if raw_html.contains(default_target) {
        raw_html.replacen(default_target, &patched_default, 1)
    } else {
        // Also handle pre-patched AriaNg copies that may carry a hardcoded secret or host.
        if let Some(start) = raw_html.find("rpcAlias:\"") {
            if let Some(rel_end) = raw_html[start..].find(",settingHistory:") {
                let block = &raw_html[start..start + rel_end];
                if block.contains("rpcInterface:\"") && block.contains("secret:\"") {
                    format!("{}{}{}", &raw_html[..start], patched_default, &raw_html[start + rel_end..])
                } else {
                    raw_html.to_string()
                }
            } else {
                raw_html.to_string()
            }
        } else {
            raw_html.to_string()
        }
    };

    let sync_script = r##"<script>(function(){try{var p=location.protocol==="https:"?"https":"http";var h=location.hostname;var pt=location.port||(p==="https"?"443":"80");var raw=localStorage.getItem("AriaNg.Options");var opts=raw?JSON.parse(raw):{};if(opts&&typeof opts==="object"){opts.rpcAlias="NestHub Aria2";opts.rpcHost=h;opts.rpcPort=String(pt);opts.rpcInterface="jsonrpc";opts.protocol=p;opts.httpMethod="POST";opts.secret="";localStorage.setItem("AriaNg.Options",JSON.stringify(opts));}}catch(_){}if(window.top===window.self){window.addEventListener("DOMContentLoaded",function(){if(document.getElementById("nh-return-bar"))return;var b=document.createElement("div");b.id="nh-return-bar";b.style.cssText="position:fixed;bottom:14px;right:14px;z-index:99999;display:flex;gap:6px;background:rgba(10,10,10,.92);border:1px solid #303030;border-radius:10px;padding:6px 8px;box-shadow:0 12px 30px rgba(0,0,0,.55);font:600 12px/1.2 -apple-system,BlinkMacSystemFont,Segoe UI,sans-serif;";var mk=function(href,txt,pri){var a=document.createElement("a");a.href=href;a.textContent=txt;a.style.cssText="text-decoration:none;padding:7px 10px;border-radius:7px;color:"+(pri?"#050505":"#F5F5F5")+";background:"+(pri?"#19C37D":"#171717")+";border:1px solid "+(pri?"#19C37D":"#303030")+";";return a;};b.appendChild(mk("/","Workbench",true));b.appendChild(mk("/files/","Files",false));b.appendChild(mk("/ariang/","Aria2 Manager",false));document.body.appendChild(b);});}})();</script>"##;
    if let Some(pos) = out.rfind("</head>") {
        out.insert_str(pos, sync_script);
    } else {
        out.push_str(sync_script);
    }
    out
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

    #[test]
    fn ariang_rewriter_injects_dynamic_origin_without_secret() {
        let sample = "<html><head></head><body>rpcAlias:\"\",rpcHost:\"\",rpcPort:\"6800\",rpcInterface:\"jsonrpc\",protocol:\"http\",httpMethod:\"POST\",rpcRequestHeaders:\"\",secret:\"\"</body></html>";
        let rendered = render_ariang_html(sample, "https", "media.example.com", "443");
        assert!(rendered.contains("rpcHost:\"media.example.com\",rpcPort:\"443\",rpcInterface:\"jsonrpc\",protocol:\"https\""));
        assert!(rendered.contains("secret:\"\""));
        assert!(rendered.contains("nh-return-bar"));

        let legacy = "<html><head></head><body>rpcAlias:\"Oracle VM\",rpcHost:\"old.example\",rpcPort:\"443\",rpcInterface:\"jsonrpc\",protocol:\"https\",httpMethod:\"POST\",rpcRequestHeaders:\"\",secret:\"LeakMe\",settingHistory:{}</body></html>";
        let scrubbed = render_ariang_html(legacy, "https", "new.example.com", "443");
        assert!(!scrubbed.contains("LeakMe"));
        assert!(scrubbed.contains("rpcHost:\"new.example.com\""));
        assert!(scrubbed.contains("secret:\"\""));
    }
}
