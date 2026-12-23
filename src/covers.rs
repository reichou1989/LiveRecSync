//! Live room cover-frame extraction, local cache, and periodic refresh scheduling.
//!
//! Platform-provided cover URLs remain the persisted fallback. Once a room is observed live,
//! a single frame is decoded by FFmpeg from the real live stream (using the same platform
//! headers and optional SOCKS5 bridge as recording) at ~1 minute plus random seconds, then at
//! the configurable interval plus random seconds until the room goes offline. Extracted JPEGs
//! live only in the app data/config directory (`<data_dir>/covers/<room_id>.jpg`).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use rand::Rng;
use tokio::process::Command;

use crate::engine::AppState;
use crate::logging::redact;
use crate::models::{CoverCacheInfo, Room};
use crate::recorder::append_input_args;
use crate::socks_bridge::SocksBridge;

const FIRST_DELAY_SECS: i64 = 60;
const JITTER_MAX_SECS: i64 = 60;
const FRAME_TIMEOUT_SECS: u64 = 60;

fn random_jitter() -> i64 {
    rand::thread_rng().gen_range(0..=JITTER_MAX_SECS)
}

fn refresh_interval_secs(state_interval_minutes: u64) -> i64 {
    state_interval_minutes.max(1).saturating_mul(60).min(i64::MAX as u64) as i64
}

/// Start the lightweight cover scheduler without keeping AppState alive by itself.
pub fn spawn_scheduler(state: &Arc<AppState>) {
    let weak = Arc::downgrade(state);
    tokio::spawn(async move {
        let mut first = true;
        loop {
            if !first {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            first = false;
            let Some(state) = weak.upgrade() else { break };
            if state.shutting_down.load(Ordering::SeqCst) {
                break;
            }
            tick(&state).await;
        }
    });
}

pub fn room_cover_path(paths: &crate::config::AppPaths, room_id: u64) -> PathBuf {
    paths.covers_dir.join(format!("{room_id}.jpg"))
}

/// Returns (source, display_url, updated_at) for the room's effective cover.
/// A valid local extracted frame always wins over the platform image fallback.
pub fn effective_cover(paths: &crate::config::AppPaths, room: &Room) -> (&'static str, String, Option<i64>) {
    if room.media.cover_cached_at > 0 {
        let path = room_cover_path(paths, room.id);
        if fs::metadata(&path).map(|m| m.is_file() && m.len() > 0).unwrap_or(false) {
            return (
                "extracted",
                format!("api/covers/{}?v={}", room.id, room.media.cover_cached_at),
                Some(room.media.cover_cached_at),
            );
        }
    }
    let fallback = room.cover_url.trim();
    if !fallback.is_empty() {
        return ("platform", fallback.to_string(), None);
    }
    ("none", String::new(), None)
}

pub fn cache_info(paths: &crate::config::AppPaths) -> CoverCacheInfo {
    let mut count = 0u64;
    let mut bytes = 0u64;
    if let Ok(entries) = fs::read_dir(&paths.covers_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.file_name().and_then(|n| n.to_str()).map(|n| n.starts_with('.')).unwrap_or(true) {
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("jpg") {
                continue;
            }
            if let Ok(meta) = fs::metadata(&path) {
                if meta.is_file() {
                    count = count.saturating_add(1);
                    bytes = bytes.saturating_add(meta.len());
                }
            }
        }
    }
    CoverCacheInfo { count, bytes, dir: paths.covers_dir.display().to_string() }
}

pub fn remove_room_cover(paths: &crate::config::AppPaths, room_id: u64) {
    let _ = fs::remove_file(room_cover_path(paths, room_id));
}

/// Clear all locally cached covers and fall back to platform images. Live rooms restart their
/// first-frame cycle (~1 minute + random seconds). In-flight extractions from the previous
/// generation are discarded and cannot repopulate the cache.
pub async fn clear_cache(state: &Arc<AppState>) -> Result<(u64, u64), String> {
    state.cover_clear_generation.fetch_add(1, Ordering::SeqCst);
    let mut removed = 0u64;
    let mut bytes = 0u64;
    let entries = fs::read_dir(&state.paths.covers_dir).map_err(|e| format!("读取封面缓存目录失败：{e}"))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_file() {
            continue;
        }
        let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
        if fs::remove_file(&path).is_ok() {
            removed = removed.saturating_add(1);
            bytes = bytes.saturating_add(len);
        }
    }
    let now = Utc::now().timestamp();
    {
        let mut rooms = state.rooms.write().await;
        for room in rooms.iter_mut() {
            room.media.cover_cached_at = 0;
            if room.media.cover_live_started_at > 0 {
                room.media.cover_live_started_at = now;
                room.media.cover_next_extract_at = now + FIRST_DELAY_SECS + random_jitter();
                room.media.cover_failures = 0;
            }
        }
    }
    state.save_rooms().await;
    tracing::info!(removed, bytes, "已清除本地封面缓存");
    Ok((removed, bytes))
}

async fn schedule_failure(state: &Arc<AppState>, room_id: u64, generation: u64) {
    if state.cover_clear_generation.load(Ordering::SeqCst) != generation {
        return;
    }
    let now = Utc::now().timestamp();
    {
        let mut rooms = state.rooms.write().await;
        if let Some(room) = rooms.iter_mut().find(|r| r.id == room_id) {
            room.media.cover_failures = room.media.cover_failures.saturating_add(1);
            let base = if room.media.cover_failures >= 3 { 120 } else { 30 };
            room.media.cover_next_extract_at = now + base + rand::thread_rng().gen_range(0..=(base / 2));
            room.updated_at = now;
        }
    }
    state.save_rooms().await;
}

async fn tick(state: &Arc<AppState>) {
    let live_ids: HashSet<u64> = {
        let runtime = state.runtime.read().await;
        runtime.iter().filter(|(_, rt)| rt.is_live).map(|(id, _)| *id).collect()
    };
    let settings = state.settings.read().await.clone();
    let paused = state.paused.load(Ordering::SeqCst);
    let now = Utc::now().timestamp();
    let mut due: Vec<u64> = Vec::new();
    let mut changed = false;
    {
        let mut rooms = state.rooms.write().await;
        for room in rooms.iter_mut() {
            let live = room.enabled && !paused && live_ids.contains(&room.id);
            if live {
                if room.media.cover_live_started_at <= 0 {
                    room.media.cover_live_started_at = now;
                    room.media.cover_failures = 0;
                    room.media.cover_next_extract_at = now + FIRST_DELAY_SECS + random_jitter();
                    changed = true;
                } else if room.media.cover_next_extract_at <= 0 {
                    room.media.cover_next_extract_at =
                        now + refresh_interval_secs(settings.cover_refresh_minutes) + random_jitter();
                    changed = true;
                }
                if room.media.cover_next_extract_at <= now {
                    due.push(room.id);
                }
            } else if room.media.cover_live_started_at != 0
                || room.media.cover_next_extract_at != 0
                || room.media.cover_failures != 0
            {
                // Live session ended: keep the last extracted image, only stop the cycle.
                room.media.cover_live_started_at = 0;
                room.media.cover_next_extract_at = 0;
                room.media.cover_failures = 0;
                changed = true;
            }
        }
    }
    if changed {
        state.save_rooms().await;
    }
    for room_id in due {
        let start = {
            let mut in_progress = state.covers_in_progress.lock().unwrap_or_else(|e| e.into_inner());
            if in_progress.contains(&room_id) {
                false
            } else {
                in_progress.insert(room_id);
                true
            }
        };
        if !start {
            continue;
        }
        let state_clone = state.clone();
        tokio::spawn(async move {
            if let Err(err) = extract_cover_for_room(&state_clone, room_id).await {
                tracing::warn!(room_id, error = %err, "封面抽帧失败");
            }
            state_clone.covers_in_progress.lock().unwrap_or_else(|e| e.into_inner()).remove(&room_id);
        });
    }
}

fn tail_stderr(stderr: &[u8]) -> String {
    let raw = String::from_utf8_lossy(stderr);
    let clean = redact(&raw);
    let lines: Vec<&str> = clean.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let tail = lines.iter().rev().take(3).cloned().collect::<Vec<_>>();
    tail.into_iter().rev().collect::<Vec<_>>().join("；").chars().take(420).collect()
}

async fn render_frame(
    ffmpeg: &Path,
    stream: &crate::platform::StreamInfo,
    stream_proxy_url: Option<&str>,
    temp_output: &Path,
) -> Result<u64, String> {
    let _ = fs::remove_file(temp_output);
    let bridge = match stream_proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(url) => Some(SocksBridge::start(url).await?),
        None => None,
    };
    let http_proxy = bridge.as_ref().map(|b| b.http_proxy_url());
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-nostdin".into(),
        "-loglevel".into(),
        "error".into(),
        "-y".into(),
    ];
    append_input_args(&mut args, stream, http_proxy.as_deref());
    args.extend([
        "-frames:v".into(),
        "1".into(),
        "-an".into(),
        "-sn".into(),
        "-dn".into(),
        "-vf".into(),
        "scale=640:-2:force_original_aspect_ratio=decrease".into(),
        "-q:v".into(),
        "3".into(),
        "-update".into(),
        "1".into(),
        "-f".into(),
        "image2".into(),
        temp_output.display().to_string(),
    ]);
    let mut command = Command::new(ffmpeg);
    command
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    for var in ["http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"] {
        command.env_remove(var);
    }
    let started = Instant::now();
    let output = tokio::time::timeout(Duration::from_secs(FRAME_TIMEOUT_SECS), command.output())
        .await
        .map_err(|_| format!("FFmpeg 抽帧超时（{} 秒内未完成）", FRAME_TIMEOUT_SECS))?
        .map_err(|e| format!("无法启动 FFmpeg 抽帧：{e}"))?;
    if !output.status.success() {
        let detail = tail_stderr(&output.stderr);
        return Err(if detail.is_empty() {
            format!("FFmpeg 抽帧失败（退出码 {:?}）", output.status.code())
        } else {
            format!("FFmpeg 抽帧失败：{detail}")
        });
    }
    let meta = fs::metadata(temp_output).map_err(|_| "FFmpeg 未生成封面图片".to_string())?;
    let mut header = [0u8; 3];
    {
        use std::io::Read;
        let mut file = fs::File::open(temp_output).map_err(|e| format!("读取抽帧临时文件失败：{e}"))?;
        file.read_exact(&mut header).map_err(|_| "封面图片内容不完整".to_string())?;
    }
    if meta.len() < 1024 || header[0] != 0xFF || header[1] != 0xD8 || header[2] != 0xFF {
        let _ = fs::remove_file(temp_output);
        return Err("FFmpeg 输出不是有效的 JPEG 图片".into());
    }
    tracing::debug!(bytes = meta.len(), elapsed_ms = started.elapsed().as_millis() as u64, "封面帧已渲染到临时文件");
    Ok(meta.len())
}

fn replace_file(temp: &Path, target: &Path) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建封面缓存目录失败：{e}"))?;
    }
    match fs::rename(temp, target) {
        Ok(()) => Ok(()),
        Err(first) => {
            // Windows rename cannot replace an existing file; remove old then retry once.
            let _ = fs::remove_file(target);
            fs::rename(temp, target).map_err(|e| format!("保存封面图片失败（{first}；{e}）"))
        }
    }
}

async fn extract_cover_for_room(state: &Arc<AppState>, room_id: u64) -> Result<(), String> {
    let generation = state.cover_clear_generation.load(Ordering::SeqCst);
    let Some(room) = state.rooms.read().await.iter().find(|r| r.id == room_id).cloned() else {
        return Ok(());
    };
    if !room.enabled {
        return Ok(());
    }
    let settings = state.settings.read().await.clone();
    let credentials = state.credentials.read().await.clone();
    let ctx = state.resolve_context(room.platform, room.quality).await;
    let Some(resolver) = state.registry.get(room.platform) else {
        schedule_failure(state, room_id, generation).await;
        return Err("平台适配器未注册".into());
    };
    // Cover refresh resolves the live stream through the same platform APIs as detection;
    // count it against the global detection limit, but never hold the slot during FFmpeg.
    let resolution = match {
        let _detection_permit = state.acquire_detection_permit().await;
        resolver.resolve(&ctx, &room).await
    } {
        Ok(res) => {
            state.apply_cookie_updates(&res.cookie_updates).await;
            res
        }
        Err(e) => {
            schedule_failure(state, room_id, generation).await;
            return Err(format!("解析直播流失败：{e}"));
        }
    };
    if generation != state.cover_clear_generation.load(Ordering::SeqCst) {
        return Ok(());
    }
    let Some(stream) = resolution.stream.filter(|_| resolution.live) else {
        schedule_failure(state, room_id, generation).await;
        return Err("平台当前未开播或没有可用视频流".into());
    };
    let stream_proxy_url = if settings.platform_proxy_streams
        && settings.platform_proxy_platforms.contains(&room.platform)
    {
        credentials.platform_proxy_url.clone().filter(|s| !s.trim().is_empty())
    } else {
        None
    };
    let temp_output = state
        .paths
        .covers_dir
        .join(format!(".tmp-{}-{}.jpg", room.id, uuid::Uuid::new_v4().simple()));
    let rendered = render_frame(&state.paths.ffmpeg, &stream, stream_proxy_url.as_deref(), &temp_output).await;
    let bytes = match rendered {
        Ok(bytes) => bytes,
        Err(err) => {
            let _ = fs::remove_file(&temp_output);
            schedule_failure(state, room_id, generation).await;
            return Err(err);
        }
    };
    if generation != state.cover_clear_generation.load(Ordering::SeqCst) {
        let _ = fs::remove_file(&temp_output);
        return Ok(());
    }
    let target = room_cover_path(&state.paths, room_id);
    if !state.rooms.read().await.iter().any(|r| r.id == room_id) {
        let _ = fs::remove_file(&temp_output);
        return Ok(());
    }
    if let Err(err) = replace_file(&temp_output, &target) {
        let _ = fs::remove_file(&temp_output);
        schedule_failure(state, room_id, generation).await;
        return Err(err);
    }
    let now = Utc::now().timestamp();
    let interval = refresh_interval_secs(settings.cover_refresh_minutes.max(1));
    let (applied, next_at) = {
        let mut rooms = state.rooms.write().await;
        if generation != state.cover_clear_generation.load(Ordering::SeqCst) {
            (false, 0)
        } else if let Some(current) = rooms.iter_mut().find(|r| r.id == room_id) {
            current.media.cover_cached_at = now;
            current.media.cover_failures = 0;
            current.media.cover_next_extract_at = now + interval + random_jitter();
            current.updated_at = now;
            (true, current.media.cover_next_extract_at)
        } else {
            (false, 0)
        }
    };
    if !applied {
        let _ = fs::remove_file(&target);
        let _ = fs::remove_file(&temp_output);
        return Ok(());
    }
    state.save_rooms().await;
    tracing::info!(room_id, platform = %room.platform, bytes, next_extract_at = next_at, "已抽帧并更新直播间本地封面");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Platform, Quality, RoomMedia, Room};

    fn test_paths(base: &Path) -> crate::config::AppPaths {
        crate::config::AppPaths {
            data_dir: base.join("data"),
            recordings_dir: base.join("recordings"),
            work_dir: PathBuf::new(),
            logs_dir: base.join("data/logs"),
            covers_dir: base.join("data/covers"),
            key_file: base.join("data/secrets.key"),
            settings_file: base.join("data/settings.json"),
            secrets_file: base.join("data/secrets.json"),
            rooms_file: base.join("data/rooms.json"),
            recordings_file: base.join("data/recordings.json"),
            ffmpeg: "ffmpeg".into(),
            ffprobe: "ffprobe".into(),
            socket_path: None,
            tcp_addr: None,
            dev_bypass_auth: true,
            gateway_prefix: "/app/liverecsync".into(),
        }
    }

    fn room_with_fallback(id: u64) -> Room {
        Room {
            id,
            platform: Platform::Soop,
            input_url: "https://play.sooplive.com/demo".into(),
            room_key: "demo".into(),
            alias: String::new(),
            quality: Quality::Origin,
            enabled: true,
            auto_record: true,
            anchor_name: String::new(),
            title: String::new(),
            cover_url: "https://stimg.example/fallback.jpg".into(),
            media: RoomMedia::default(),
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn cache_info_counts_only_final_jpegs_and_effective_cover_prefers_extracted() {
        let base = std::env::temp_dir().join(format!("liverecsync-cover-test-{}", uuid::Uuid::new_v4().simple()));
        let paths = test_paths(&base);
        fs::create_dir_all(&paths.covers_dir).unwrap();
        let mut room = room_with_fallback(7);
        assert_eq!(effective_cover(&paths, &room).0, "platform");
        fs::write(paths.covers_dir.join(".tmp-7-abc.jpg"), vec![0u8; 2048]).unwrap();
        fs::write(paths.covers_dir.join("7.jpg"), vec![1u8; 4096]).unwrap();
        fs::write(paths.covers_dir.join("note.txt"), b"ignore").unwrap();
        let info = cache_info(&paths);
        assert_eq!(info.count, 1);
        assert_eq!(info.bytes, 4096);
        room.media.cover_cached_at = 1_700_000_000;
        let (source, url, updated) = effective_cover(&paths, &room);
        assert_eq!(source, "extracted");
        assert_eq!(url, "api/covers/7?v=1700000000");
        assert_eq!(updated, Some(1_700_000_000));
        remove_room_cover(&paths, 7);
        let (fallback_source, fallback_url, updated_at) = effective_cover(&paths, &room);
        assert_eq!(fallback_source, "platform");
        assert_eq!(fallback_url, "https://stimg.example/fallback.jpg");
        assert_eq!(updated_at, None);
        let _ = fs::remove_dir_all(&base);
    }
}
