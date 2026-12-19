use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::process::Command;
use tokio::sync::{Mutex, Semaphore};

pub const THUMB_WIDTH: u32 = 160;
pub const THUMB_HEIGHT: u32 = 90;
pub const THUMB_MAX_COLUMNS: usize = 10;
pub const SPRITE_FILENAME: &str = "sprite.jpg";
pub const VTT_FILENAME: &str = "thumbs.vtt";
pub const META_FILENAME: &str = "meta.json";

#[derive(Debug, Clone, PartialEq)]
pub struct ThumbPlan {
    pub count: usize,
    pub columns: usize,
    pub rows: usize,
    pub interval_secs: f64,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThumbMeta {
    pub key: String,
    pub rel_path: String,
    pub file_size: u64,
    pub file_mtime_secs: u64,
    pub duration_secs: f64,
    pub interval_secs: f64,
    pub width: u32,
    pub height: u32,
    pub columns: usize,
    pub rows: usize,
    pub count: usize,
    pub version: String,
}

#[derive(Clone)]
pub struct ThumbnailManager {
    thumbs_root: PathBuf,
    download_dir: PathBuf,
    semaphore: Arc<Semaphore>,
    in_flight: Arc<Mutex<HashSet<String>>>,
}

pub fn thumb_key_for_rel(rel_path: &str) -> String {
    let normalized = rel_path.trim().trim_start_matches('/').replace('\\', "/");
    let mut hasher = Sha256::new();
    hasher.update(b"thumb:v1\n");
    hasher.update(normalized.as_bytes());
    let digest = hasher.finalize();
    hex::encode(&digest[..12]) // 24 lowercase hex chars
}

pub fn is_valid_thumb_key(key: &str) -> bool {
    key.len() == 24 && key.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn is_valid_thumb_asset(asset: &str) -> bool {
    matches!(asset, SPRITE_FILENAME | VTT_FILENAME)
}

pub fn is_video_rel_path(rel_path: &str) -> bool {
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "mp4" | "m4v" | "mov" | "mkv" | "webm" | "ts" | "m2ts" | "avi" | "flv" | "ogv"
    )
}

/// Smart auto interval targeting crisp scrub density while capping each video to one compact JPEG sheet.
pub fn smart_thumb_plan(duration_secs: f64) -> ThumbPlan {
    let dur = if duration_secs.is_finite() && duration_secs > 0.0 {
        duration_secs
    } else {
        10.0
    };
    let count = if dur <= 120.0 {
        (dur / 2.0).ceil().clamp(4.0, 60.0) as usize
    } else if dur <= 600.0 {
        (dur / 5.0).ceil().clamp(24.0, 120.0) as usize
    } else if dur <= 1800.0 {
        (dur / 12.0).ceil().clamp(50.0, 150.0) as usize
    } else {
        160
    };
    let interval_secs = (dur / count as f64).max(0.5);
    let columns = count.min(THUMB_MAX_COLUMNS).max(1);
    let rows = (count + columns - 1) / columns;
    ThumbPlan {
        count,
        columns,
        rows,
        interval_secs,
        width: THUMB_WIDTH,
        height: THUMB_HEIGHT,
    }
}

pub fn build_webvtt(duration_secs: f64, plan: &ThumbPlan, sprite_ref: &str) -> String {
    let mut out = String::from("WEBVTT\n\n");
    for idx in 0..plan.count {
        let start = (idx as f64) * plan.interval_secs;
        let end = (((idx + 1) as f64) * plan.interval_secs).min(duration_secs.max(start + 0.1));
        let col = idx % plan.columns;
        let row = idx / plan.columns;
        let x = (col as u32) * plan.width;
        let y = (row as u32) * plan.height;
        out.push_str(&format!(
            "{} --> {}\n{}#xywh={},{},{},{}\n\n",
            fmt_vtt_ts(start),
            fmt_vtt_ts(end),
            sprite_ref,
            x,
            y,
            plan.width,
            plan.height
        ));
    }
    out
}

fn fmt_vtt_ts(secs: f64) -> String {
    let total_ms = (secs.max(0.0) * 1000.0).round() as u64;
    let h = total_ms / 3_600_000;
    let m = (total_ms % 3_600_000) / 60_000;
    let s = (total_ms % 60_000) / 1000;
    let ms = total_ms % 1000;
    format!("{h:02}:{m:02}:{s:02}.{ms:03}")
}

fn file_mtime_secs(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

async fn probe_duration_secs(path: &Path) -> Result<f64, String> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
        .map_err(|e| format!("ffprobe failed: {e}"))?;
    if !out.status.success() {
        return Err("ffprobe exited non-zero".to_string());
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let dur = raw
        .trim()
        .parse::<f64>()
        .map_err(|_| "invalid duration output".to_string())?;
    if !dur.is_finite() || dur <= 0.0 {
        return Err("non-positive video duration".to_string());
    }
    Ok(dur)
}

async fn run_ffmpeg_sprite(src: &Path, dest_sprite: &Path, plan: &ThumbPlan, keyframe_only: bool) -> bool {
    let vf = format!(
        "fps=1/{:.6}:start_time=0,scale={}:{}:force_original_aspect_ratio=decrease,pad={}:{}:(ow-iw)/2:(oh-ih)/2:color=0x050505,tile={}x{}:margin=0:padding=0",
        plan.interval_secs,
        plan.width,
        plan.height,
        plan.width,
        plan.height,
        plan.columns,
        plan.rows
    );

    let mut cmd = if Path::new("/usr/bin/nice").exists() {
        let mut c = Command::new("/usr/bin/nice");
        c.args(["-n", "19", "ffmpeg"]);
        c
    } else {
        Command::new("ffmpeg")
    };

    cmd.args(["-hide_banner", "-loglevel", "error", "-threads", "1"]);
    if keyframe_only {
        cmd.args(["-skip_frame", "nokey"]);
    }
    cmd.arg("-i")
        .arg(src)
        .args(["-an", "-sn", "-dn", "-vf", &vf, "-frames:v", "1", "-q:v", "6", "-y"])
        .arg(dest_sprite)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    match cmd.output().await {
        Ok(out) if out.status.success() => tokio::fs::metadata(dest_sprite)
            .await
            .map(|m| m.len() > 0)
            .unwrap_or(false),
        _ => false,
    }
}

impl ThumbnailManager {
    pub fn new(data_dir: &Path, download_dir: &Path) -> Self {
        let thumbs_root = data_dir.join("thumbs");
        let _ = std::fs::create_dir_all(&thumbs_root);
        Self {
            thumbs_root,
            download_dir: download_dir.to_path_buf(),
            semaphore: Arc::new(Semaphore::new(1)),
            in_flight: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub fn dir_for_key(&self, key: &str) -> PathBuf {
        self.thumbs_root.join(key)
    }

    pub fn asset_path(&self, key: &str, asset: &str) -> Option<PathBuf> {
        if !is_valid_thumb_key(key) || !is_valid_thumb_asset(asset) {
            return None;
        }
        Some(self.thumbs_root.join(key).join(asset))
    }

    pub async fn get_fresh_meta(&self, rel_path: &str) -> Option<ThumbMeta> {
        let rel_clean = rel_path.trim().trim_start_matches('/').replace('\\', "/");
        if rel_clean.is_empty() || !is_video_rel_path(&rel_clean) {
            return None;
        }
        let src_path = self.download_dir.join(&rel_clean);
        let src_meta = tokio::fs::metadata(&src_path).await.ok()?;
        if !src_meta.is_file() {
            return None;
        }
        let key = thumb_key_for_rel(&rel_clean);
        let dir = self.dir_for_key(&key);
        let raw = tokio::fs::read_to_string(dir.join(META_FILENAME)).await.ok()?;
        let parsed: ThumbMeta = serde_json::from_str(&raw).ok()?;
        if parsed.file_size != src_meta.len() || parsed.file_mtime_secs != file_mtime_secs(&src_meta) {
            return None;
        }
        if !tokio::fs::metadata(dir.join(SPRITE_FILENAME)).await.is_ok_and(|m| m.len() > 0) {
            return None;
        }
        Some(parsed)
    }

    pub fn spawn_ensure(&self, rel_path: String) {
        let rel_clean = rel_path.trim().trim_start_matches('/').replace('\\', "/");
        if rel_clean.is_empty() || !is_video_rel_path(&rel_clean) {
            return;
        }
        let mgr = self.clone();
        tokio::spawn(async move {
            mgr.ensure_generated(&rel_clean).await;
        });
    }

    async fn ensure_generated(&self, rel_clean: &str) {
        let key = thumb_key_for_rel(rel_clean);
        {
            let mut guard = self.in_flight.lock().await;
            if !guard.insert(key.clone()) {
                return;
            }
        }
        let _permit = self.semaphore.acquire().await.ok();
        let _ = self.generate_inner(rel_clean, &key).await;
        self.in_flight.lock().await.remove(&key);
    }

    async fn generate_inner(&self, rel_clean: &str, key: &str) -> Result<(), String> {
        if self.get_fresh_meta(rel_clean).await.is_some() {
            return Ok(());
        }
        let src_path = self.download_dir.join(rel_clean);
        let src_meta = tokio::fs::metadata(&src_path)
            .await
            .map_err(|_| "source missing".to_string())?;
        if !src_meta.is_file() {
            return Err("source is not a file".to_string());
        }
        let fsize = src_meta.len();
        let fmtime = file_mtime_secs(&src_meta);
        let dur = probe_duration_secs(&src_path).await?;
        let plan = smart_thumb_plan(dur);

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let tmp_dir = self.thumbs_root.join(format!(".tmp_{key}_{now_ms}"));
        tokio::fs::create_dir_all(&tmp_dir)
            .await
            .map_err(|e| format!("create tmp thumb dir: {e}"))?;

        let tmp_sprite = tmp_dir.join(SPRITE_FILENAME);
        let ok = run_ffmpeg_sprite(&src_path, &tmp_sprite, &plan, true).await
            || run_ffmpeg_sprite(&src_path, &tmp_sprite, &plan, false).await;
        if !ok {
            let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
            return Err("ffmpeg sprite generation failed".to_string());
        }

        // Bail cleanly if the source file was deleted while ffmpeg was running.
        if !tokio::fs::metadata(&src_path).await.is_ok_and(|m| m.is_file() && m.len() == fsize) {
            let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
            return Ok(());
        }

        let vtt = build_webvtt(dur, &plan, SPRITE_FILENAME);
        let _ = tokio::fs::write(tmp_dir.join(VTT_FILENAME), vtt).await;

        let version = format!("{fsize}-{fmtime}");
        let meta = ThumbMeta {
            key: key.to_string(),
            rel_path: rel_clean.to_string(),
            file_size: fsize,
            file_mtime_secs: fmtime,
            duration_secs: dur,
            interval_secs: plan.interval_secs,
            width: plan.width,
            height: plan.height,
            columns: plan.columns,
            rows: plan.rows,
            count: plan.count,
            version,
        };
        let meta_json = serde_json::to_string(&meta).map_err(|e| e.to_string())?;
        tokio::fs::write(tmp_dir.join(META_FILENAME), meta_json)
            .await
            .map_err(|e| format!("write thumb meta: {e}"))?;

        let final_dir = self.dir_for_key(key);
        let _ = tokio::fs::remove_dir_all(&final_dir).await;
        if tokio::fs::rename(&tmp_dir, &final_dir).await.is_err() {
            let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
            return Err("atomic thumb swap failed".to_string());
        }
        Ok(())
    }

    /// Delete sprites for a single file path (exact key lookup — O(1)).
    pub async fn cleanup_for_rel(&self, rel_path: &str) {
        let rel_clean = rel_path.trim().trim_start_matches('/').replace('\\', "/");
        if rel_clean.is_empty() {
            return;
        }
        let key = thumb_key_for_rel(&rel_clean);
        let _ = tokio::fs::remove_dir_all(self.dir_for_key(&key)).await;
    }

    /// Delete sprites for a file or every video nested under a deleted folder prefix.
    pub async fn cleanup_for_prefix(&self, prefix_rel: &str) {
        let clean = prefix_rel.trim().trim_matches('/').replace('\\', "/");
        if clean.is_empty() {
            return;
        }
        self.cleanup_for_rel(&clean).await;
        let prefix = format!("{clean}/");
        let Ok(mut rd) = tokio::fs::read_dir(&self.thumbs_root).await else {
            return;
        };
        while let Ok(Some(entry)) = rd.next_entry().await {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if let Ok(raw) = tokio::fs::read_to_string(path.join(META_FILENAME)).await {
                if let Ok(meta) = serde_json::from_str::<ThumbMeta>(&raw) {
                    if meta.rel_path == clean || meta.rel_path.starts_with(&prefix) {
                        let _ = tokio::fs::remove_dir_all(&path).await;
                    }
                }
            }
        }
    }

    /// Re-key existing sprites when a file or folder is renamed/moved so previews remain instant.
    pub async fn move_for_rename(&self, old_rel: &str, new_rel: &str) {
        let old_clean = old_rel.trim().trim_matches('/').replace('\\', "/");
        let new_clean = new_rel.trim().trim_matches('/').replace('\\', "/");
        if old_clean.is_empty() || new_clean.is_empty() || old_clean == new_clean {
            return;
        }
        let old_prefix = format!("{old_clean}/");
        let mut to_move: Vec<(PathBuf, ThumbMeta, String)> = Vec::new();
        if let Ok(mut rd) = tokio::fs::read_dir(&self.thumbs_root).await {
            while let Ok(Some(entry)) = rd.next_entry().await {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                if let Ok(raw) = tokio::fs::read_to_string(path.join(META_FILENAME)).await {
                    if let Ok(meta) = serde_json::from_str::<ThumbMeta>(&raw) {
                        if meta.rel_path == old_clean {
                            to_move.push((path, meta, new_clean.clone()));
                        } else if meta.rel_path.starts_with(&old_prefix) {
                            let updated = format!("{new_clean}{}", &meta.rel_path[old_clean.len()..]);
                            to_move.push((path, meta, updated));
                        }
                    }
                }
            }
        }
        for (old_dir, mut meta, updated_rel) in to_move {
            let new_key = thumb_key_for_rel(&updated_rel);
            let new_dir = self.dir_for_key(&new_key);
            if old_dir == new_dir {
                continue;
            }
            let _ = tokio::fs::remove_dir_all(&new_dir).await;
            if tokio::fs::rename(&old_dir, &new_dir).await.is_ok() {
                meta.key = new_key;
                meta.rel_path = updated_rel;
                if let Ok(raw) = serde_json::to_string(&meta) {
                    let _ = tokio::fs::write(new_dir.join(META_FILENAME), raw).await;
                }
            } else {
                let _ = tokio::fs::remove_dir_all(&old_dir).await;
            }
        }
    }

    /// Startup sweep: removes stale `.tmp_*` folders and any sprites whose source file no longer exists.
    pub async fn prune_orphans(&self) {
        let Ok(mut rd) = tokio::fs::read_dir(&self.thumbs_root).await else {
            return;
        };
        while let Ok(Some(entry)) = rd.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if name.starts_with(".tmp_") || !is_valid_thumb_key(&name) {
                let _ = tokio::fs::remove_dir_all(&path).await;
                continue;
            }
            let remove = match tokio::fs::read_to_string(path.join(META_FILENAME)).await {
                Ok(raw) => match serde_json::from_str::<ThumbMeta>(&raw) {
                    Ok(meta) => !self.download_dir.join(&meta.rel_path).is_file(),
                    Err(_) => true,
                },
                Err(_) => true,
            };
            if remove {
                let _ = tokio::fs::remove_dir_all(&path).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smart_plan_scales_and_caps_cleanly() {
        let short = smart_thumb_plan(60.0);
        assert_eq!(short.count, 30);
        assert_eq!(short.columns, 10);
        assert_eq!(short.rows, 3);

        let movie = smart_thumb_plan(6142.6);
        assert_eq!(movie.count, 160);
        assert_eq!(movie.columns, 10);
        assert_eq!(movie.rows, 16);
        assert!(movie.interval_secs > 35.0 && movie.interval_secs < 45.0);

        let tiny = smart_thumb_plan(10.0);
        assert_eq!(tiny.count, 5);
        assert_eq!(tiny.columns, 5);
        assert_eq!(tiny.rows, 1);
    }

    #[test]
    fn vtt_and_key_validation_work() {
        let key = thumb_key_for_rel("Movies/demo.mp4");
        assert!(is_valid_thumb_key(&key));
        assert!(!is_valid_thumb_key("../etc/passwd"));
        assert!(is_valid_thumb_asset("sprite.jpg"));
        assert!(is_valid_thumb_asset("thumbs.vtt"));
        assert!(!is_valid_thumb_asset("meta.json"));

        let plan = smart_thumb_plan(12.0);
        let vtt = build_webvtt(12.0, &plan, "sprite.jpg");
        assert!(vtt.starts_with("WEBVTT\n\n"));
        assert!(vtt.contains("sprite.jpg#xywh=0,0,160,90"));
        assert!(vtt.contains("sprite.jpg#xywh=160,0,160,90"));
    }

    #[tokio::test]
    async fn cleanup_and_rename_remove_stale_thumbs() {
        let base = std::env::temp_dir().join(format!(
            "nh_thumb_test_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let data = base.join("data");
        let dl = base.join("dl");
        std::fs::create_dir_all(&dl).unwrap();
        let mgr = ThumbnailManager::new(&data, &dl);

        let k1 = thumb_key_for_rel("sub/clip.mp4");
        let d1 = mgr.dir_for_key(&k1);
        std::fs::create_dir_all(&d1).unwrap();
        let meta = ThumbMeta {
            key: k1.clone(),
            rel_path: "sub/clip.mp4".to_string(),
            file_size: 100,
            file_mtime_secs: 1,
            duration_secs: 20.0,
            interval_secs: 2.0,
            width: 160,
            height: 90,
            columns: 10,
            rows: 1,
            count: 10,
            version: "100-1".to_string(),
        };
        std::fs::write(d1.join(META_FILENAME), serde_json::to_string(&meta).unwrap()).unwrap();
        std::fs::write(d1.join(SPRITE_FILENAME), b"jpg").unwrap();

        // Rename moves folder to new key and rewrites rel_path
        mgr.move_for_rename("sub/clip.mp4", "archive/renamed.mp4").await;
        assert!(!d1.exists());
        let k2 = thumb_key_for_rel("archive/renamed.mp4");
        let d2 = mgr.dir_for_key(&k2);
        assert!(d2.join(SPRITE_FILENAME).exists());

        // Folder prefix cleanup deletes nested sprites
        mgr.cleanup_for_prefix("archive").await;
        assert!(!d2.exists());

        let _ = std::fs::remove_dir_all(&base);
    }
}
