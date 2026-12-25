//! Application state, room workers and recording orchestration.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{DateTime, Local, Utc};
use rand::Rng;
use serde::Serialize;
use tokio::sync::{watch, Notify, RwLock};
use tokio::task::JoinHandle;

use crate::config::AppPaths;
use crate::covers;
use crate::detection::{DetectionGate, DetectionPermit};
use crate::logging::append_room_log;
use crate::models::*;
use crate::openapi;
use crate::platform::{build_http_client, Registry, ResolveContext, ResolveError, RoomResolution};
use crate::remote::manager::{RemoteManager, RemoteRoomOutcome};
use crate::recorder::{
    available_bytes, check_ffmpeg, cleanup_session_outputs, convert_completed_ts, delete_recording_files, record_session,
    sanitize_component, total_bytes, SessionRequest, StopReason,
};
use crate::store::Store;

#[derive(Clone, Debug, Serialize)]
pub struct AddError {
    pub url: String,
    pub error: String,
    pub code: String,
}

pub struct RoomControl {
    pub wake: Notify,
    pub stop_tx: watch::Sender<bool>,
    pub manual: AtomicBool,
    /// After a user stops a recording, do not auto-restart until the room has been observed offline
    /// or the user explicitly asks to record again.
    pub suppress_auto: AtomicBool,
    /// A one-shot detection requested while the room's enable switch is off. The worker
    /// consumes this once and never schedules periodic checks or starts recording for it.
    pub check_once: AtomicBool,
}

impl RoomControl {
    pub(crate) fn new() -> Self {
        let (stop_tx, _) = watch::channel(false);
        Self {
            wake: Notify::new(),
            stop_tx,
            manual: AtomicBool::new(false),
            suppress_auto: AtomicBool::new(false),
            check_once: AtomicBool::new(false),
        }
    }
    fn request_stop(&self) {
        self.stop_tx.send_replace(true);
        self.wake.notify_one();
    }
    fn clear_stop(&self) {
        self.stop_tx.send_replace(false);
    }
    fn wake(&self) {
        self.wake.notify_one();
    }
}

/// One-shot detection result badge lifetime for a disabled room (30 minutes).
pub(crate) const DISABLED_CHECK_TTL_SECS: i64 = 30 * 60;

/// Normalize the effective runtime shown by the API. A detection result captured while the
/// room is disabled stays visible for 30 minutes, then reverts to `disabled` (`已暂停`) unless
/// the switch was turned back on meanwhile.
    fn normalize_disabled_runtime(enabled: bool, rt: &mut RoomRuntime, now: i64) {
    if enabled {
        return;
    }
    if let Some(until) = rt.disabled_badge_until {
        if now >= until {
            rt.status = RoomPhase::Disabled.as_str().into();
            rt.is_live = false;
            rt.last_error = None;
            rt.error_code = None;
            rt.next_check_at = None;
            rt.recording_id = None;
            rt.recording_started_at = None;
            rt.disabled_badge_until = None;
            rt.notice = Some("已暂停该直播间的值守".into());
        }
    }
}

pub struct AppState {
    pub paths: AppPaths,
    pub store: Store,
    pub registry: Registry,
    pub rooms: RwLock<Vec<Room>>,
    pub recordings: RwLock<Vec<Recording>>,
    pub settings: RwLock<Settings>,
    pub secrets: RwLock<BTreeMap<String, String>>,
    pub credentials: RwLock<Credentials>,
    pub http_direct: RwLock<reqwest::Client>,
    pub http_platform_proxy: RwLock<reqwest::Client>,
    /// Currently active recording root (default app-share directory or a user-authorized custom dir).
    pub recording_root: RwLock<PathBuf>,
    pub runtime: RwLock<HashMap<u64, RoomRuntime>>,
    pub progress: StdMutex<HashMap<String, Arc<AtomicU64>>>,
    pub controls: StdMutex<HashMap<u64, Arc<RoomControl>>>,
    pub tasks: StdMutex<HashMap<u64, JoinHandle<()>>>,
    pub paused: AtomicBool,
    pub shutting_down: AtomicBool,
    pub started_at: Instant,
    pub ffmpeg_health: RwLock<FfmpegHealth>,
    pub disk_threshold_bytes: Arc<AtomicU64>,
    pub covers_in_progress: StdMutex<HashSet<u64>>,
    pub cover_clear_generation: AtomicU64,
    pub translations_in_progress: StdMutex<HashSet<u64>>,
    /// Global concurrency gate for automatic title translation (one request in flight).
    pub translation_gate: Arc<tokio::sync::Semaphore>,
    /// Global concurrency gate for live-room detection. Shared by every platform,
    /// periodic workers, manual "check now" and remote supervisors. Never held while recording.
    pub(crate) detection_gate: Arc<DetectionGate>,
    pub remote: Arc<RemoteManager>,
    /// Independent notification hub shared by every App module.
    pub notifications: Arc<crate::notifications::NotificationService>,
    /// Persisted first-run guide state (missing state file => show guide).
    pub onboarding: Arc<crate::onboarding::OnboardingService>,
    pub state_revision: AtomicU64,
}

fn gb_to_bytes(gb: f64) -> u64 {
    if gb <= 0.0 || !gb.is_finite() {
        0
    } else {
        (gb * 1024.0 * 1024.0 * 1024.0) as u64
    }
}

impl AppState {
    pub async fn init(paths: AppPaths) -> Result<Arc<Self>> {
        let store = Store::load_or_create(paths.clone())?;
        let settings = store.load_settings();
        crate::log_utils::configure_app_log_policy(&settings);
        let secret_map = store.load_secret_map();
        let credentials = Store::credentials_from_map(&secret_map);
        let http_direct = build_http_client(None)?;
        let http_platform_proxy = match build_http_client(credentials.platform_proxy_url.as_deref()) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "已保存的平台请求代理地址无法初始化，代理平台暂用直连；请在设置中更正");
                http_direct.clone()
            }
        };
        let default_root = paths.recordings_dir.clone();
        let mut active_root = default_root.clone();
        if let Some(custom) = settings.recording_dir.as_deref() {
            let candidate = PathBuf::from(custom);
            match fs::metadata(&candidate) {
                Ok(m) if m.is_dir() && fs::create_dir_all(&candidate).is_ok() => {
                    active_root = fs::canonicalize(&candidate).unwrap_or(candidate);
                }
                _ => {
                    tracing::warn!(path = %custom, "已保存的自定义录像目录不可用，回退到默认共享目录");
                }
            }
        }
        let rooms = store.load_rooms();
        let recordings = store.load_recordings();
        let ffmpeg_health = check_ffmpeg(&paths).await;
        let threshold = gb_to_bytes(settings.min_free_gb);
        let detection_limit = settings.detection_concurrency.max(1) as usize;
        let remote = RemoteManager::new(&paths).map_err(|e| anyhow::anyhow!(e))?;
        let notifications = crate::notifications::NotificationService::load_or_create(&paths.data_dir)
            .map_err(|e| anyhow::anyhow!(e))?;
        let onboarding = crate::onboarding::OnboardingService::load_or_create(&paths.data_dir)
            .map_err(|e| anyhow::anyhow!(e))?;
        let state = Arc::new(Self {
            paths: paths.clone(),
            store,
            registry: Registry::new(),
            rooms: RwLock::new(rooms.clone()),
            recordings: RwLock::new(recordings),
            settings: RwLock::new(settings.clone()),
            secrets: RwLock::new(secret_map),
            credentials: RwLock::new(credentials),
            http_direct: RwLock::new(http_direct),
            http_platform_proxy: RwLock::new(http_platform_proxy),
            recording_root: RwLock::new(active_root.clone()),
            runtime: RwLock::new(HashMap::new()),
            progress: StdMutex::new(HashMap::new()),
            controls: StdMutex::new(HashMap::new()),
            tasks: StdMutex::new(HashMap::new()),
            paused: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            started_at: Instant::now(),
            ffmpeg_health: RwLock::new(ffmpeg_health),
            disk_threshold_bytes: Arc::new(AtomicU64::new(threshold)),
            covers_in_progress: StdMutex::new(HashSet::new()),
            cover_clear_generation: AtomicU64::new(0),
            translations_in_progress: StdMutex::new(HashSet::new()),
            translation_gate: Arc::new(tokio::sync::Semaphore::new(1)),
            detection_gate: DetectionGate::new(detection_limit),
            remote,
            notifications,
            onboarding,
            state_revision: AtomicU64::new(1),
        });

        if !state.ffmpeg_health.read().await.available {
            tracing::error!(ffmpeg = %paths.ffmpeg.display(), "未找到可用的 FFmpeg，录制将无法启动");
        }

        // Recover sessions that were in flight when the service last stopped. Remuxing a large
        // completed TS can take far longer than the FNOS launcher's readiness timeout, so heavy
        // recovery runs in the background after the HTTP management service is ready. Recovery
        // merges its result by recording id and never resurrects records deleted in the meantime.
        {
            let recover_state = state.clone();
            tokio::spawn(async move {
                recover_state.recover_unfinished().await;
            });
        }

        // Initialise runtime and start one worker per persisted room.
        {
            let mut runtime = state.runtime.write().await;
            for room in &rooms {
                runtime.insert(
                    room.id,
                    RoomRuntime {
                        status: if room.enabled { RoomPhase::Pending.as_str() } else { RoomPhase::Disabled.as_str() }.to_string(),
                        ..Default::default()
                    },
                );
            }
        }
        for room in &rooms {
            state.ensure_worker(room.id).await;
        }
        covers::spawn_scheduler(&state);
        state
            .remote
            .attach(state.clone())
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        tracing::info!(version = APP_VERSION, data_dir = %paths.data_dir.display(), recordings_dir = %active_root.display(), default_recordings_dir = %paths.recordings_dir.display(), rooms = rooms.len(), "liverecsync 服务已初始化");
        spawn_log_maintenance(state.clone());
        Ok(state)
    }

    async fn recover_unfinished(self: &Arc<Self>) {
        let settings = self.settings.read().await.clone();
        let mut recs = self.recordings.read().await.clone();
        let mut changed = false;
        for rec in recs.iter_mut() {
            if matches!(rec.status, RecordingStatus::Starting | RecordingStatus::Recording | RecordingStatus::Finalizing) {
                if rec.started_at == 0 {
                    rec.started_at = Utc::now().timestamp();
                }
                if rec.file_prefix.trim().is_empty() {
                    // Legacy (<=0.3.0) session staged TS / segments.csv under .work. It is no longer
                    // used by new recordings; leave any recovery copy untouched and record status only.
                    tracing::warn!(recording_id = %rec.id, room_id = rec.room_id, "发现旧版 .work 未完成录制，保留现场并标记为已中断");
                    rec.status = RecordingStatus::Interrupted;
                    rec.ended_at = Some(Utc::now().timestamp());
                    rec.error = Some("旧版 .work 录制未完成；原始文件保留，可手动使用原文件".into());
                    changed = true;
                    continue;
                }
                tracing::warn!(recording_id = %rec.id, room_id = rec.room_id, "发现上次未完成收尾的直接输出录制，处理已完成 TS 并标记为已中断");
                append_room_log(
                    &self.paths.room_log(rec.room_id),
                    &format!("服务重启：发现未完成录制 {}，处理已完成 TS 分段", rec.id),
                );
                let prefix = rec.file_prefix.clone();
                let output_dir = PathBuf::from(&rec.archive_dir);
                let mut files = Vec::new();
                for (part, path) in crate::recorder::list_public_ts_parts(&output_dir, &prefix) {
                    let mp4 = output_dir.join(format!("{prefix}_{part:03}.mp4"));
                    if mp4.exists() {
                        if let Ok(info) = crate::recorder::probe_media(&self.paths, &mp4).await {
                            files.push(crate::models::RecordingFile {
                                mp4_path: mp4.display().to_string(),
                                raw_path: Some(path.display().to_string()),
                                size_bytes: info.size,
                                duration_sec: info.duration,
                                part,
                            });
                        } else if let Ok(file) = convert_completed_ts(&self.paths, &output_dir, &prefix, part).await {
                            files.push(file);
                        } else {
                            files.push(crate::models::RecordingFile {
                                mp4_path: String::new(),
                                raw_path: Some(path.display().to_string()),
                                size_bytes: fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
                                duration_sec: 0.0,
                                part,
                            });
                        }
                    } else {
                        match convert_completed_ts(&self.paths, &output_dir, &prefix, part).await {
                            Ok(file) => {
                                if file.duration_sec <= 0.0 {
                                    // If an earlier completed MP4 exists (from before restart) use it.
                                    if let Ok(info) = crate::recorder::probe_media(&self.paths, Path::new(&file.mp4_path)).await {
                                        let mut file = file;
                                        file.duration_sec = info.duration;
                                        file.size_bytes = info.size;
                                        files.push(file);
                                        continue;
                                    }
                                }
                                files.push(file)
                            }
                            Err(err) => {
                                rec.error = Some(format!("第 {part} 段重启恢复转封装失败：{err}"));
                                files.push(crate::models::RecordingFile {
                                    mp4_path: String::new(),
                                    raw_path: Some(path.display().to_string()),
                                    size_bytes: fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
                                    duration_sec: 0.0,
                                    part,
                                });
                            }
                        }
                    }
                }
                files.sort_by_key(|f| f.part);
                rec.files = files;
                rec.size_bytes = rec.files.iter().map(|f| f.size_bytes).sum();
                rec.duration_sec = rec.files.iter().map(|f| f.duration_sec).sum();
                rec.status = RecordingStatus::Interrupted;
                rec.ended_at = Some(Utc::now().timestamp());
                if !settings.keep_ts {
                    for f in rec.files.iter_mut() {
                        if !f.mp4_path.is_empty() {
                            if let Some(raw) = f.raw_path.clone() {
                                if fs::remove_file(&raw).is_ok() && Path::new(&f.mp4_path).exists() {
                                    f.raw_path = None;
                                }
                            }
                        }
                    }
                }
                changed = true;
            }
        }
        if changed {
            let recovered: HashMap<String, crate::models::Recording> =
                recs.into_iter().map(|r| (r.id.clone(), r)).collect();
            let mut current = self.recordings.write().await;
            let mut any = false;
            for rec in current.iter_mut() {
                if !matches!(rec.status, RecordingStatus::Starting | RecordingStatus::Recording | RecordingStatus::Finalizing) {
                    continue;
                }
                if let Some(done) = recovered.get(&rec.id) {
                    *rec = done.clone();
                    any = true;
                }
            }
            if any {
                let snapshot = current.clone();
                drop(current);
                if let Err(e) = self.store.save_recordings(&snapshot) {
                    tracing::error!(error = %e, "保存恢复后的录制记录失败");
                }
            }
        }
    }

    pub(crate) async fn save_rooms(&self) {
        let rooms = self.rooms.read().await.clone();
        if let Err(e) = self.store.save_rooms(&rooms) {
            tracing::error!(error = %e, "保存直播间配置失败");
        }
    }

    pub(crate) async fn save_recordings(&self) {
        let recs = self.recordings.read().await.clone();
        if let Err(e) = self.store.save_recordings(&recs) {
            tracing::error!(error = %e, "保存录制记录失败");
        }
    }

    pub async fn active_recordings_dir(&self) -> PathBuf {
        self.recording_root.read().await.clone()
    }

    pub(crate) async fn resolve_context(&self, platform: Platform, quality: Quality) -> ResolveContext {
        let settings = self.settings.read().await.clone();
        let credentials = self.credentials.read().await.clone();
        let use_platform_proxy = credentials.platform_proxy_url.is_some()
            && settings.platform_proxy_platforms.contains(&platform);
        let http = if use_platform_proxy {
            self.http_platform_proxy.read().await.clone()
        } else {
            self.http_direct.read().await.clone()
        };
        ResolveContext { http, credentials, quality }
    }

    /// Acquire one slot in the global detection concurrency limit.
    /// Manual checks are ordinary worker wake-ups and therefore use this same gate.
    pub(crate) async fn acquire_detection_permit(&self) -> DetectionPermit {
        self.detection_gate.acquire().await
    }

    /// Resolve metadata/live status and stream once, persisting cookie/meta updates.
    pub(crate) async fn resolve_room_once(self: &Arc<Self>, room: &Room) -> Result<RoomResolution, ResolveError> {
        let ctx = self.resolve_context(room.platform, room.quality).await;
        let resolver = self
            .registry
            .get(room.platform)
            .ok_or_else(|| ResolveError::Unsupported("平台适配器未注册".into()))?;
        // Remote rechecks/reconnect probes share the process-wide detection limit.
        // The permit is scoped to the resolve call only; recording never holds it.
        let res = {
            let _detection_permit = self.acquire_detection_permit().await;
            resolver.resolve(&ctx, room).await?
        };
        self.apply_cookie_updates(&res.cookie_updates).await;
        self.update_room_meta(room.id, &res.anchor_name, &res.title, res.cover_url.as_deref()).await;
        crate::translate::maybe_schedule_translation(self, room.id).await;
        Ok(res)
    }

    pub(crate) async fn add_remote_recording(&self, rec: Recording) {
        {
            let mut recs = self.recordings.write().await;
            if !recs.iter().any(|r| r.id == rec.id) {
                recs.push(rec);
            }
        }
        self.save_recordings().await;
    }

    async fn ensure_worker(self: &Arc<Self>, room_id: u64) {
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        if tasks.contains_key(&room_id) {
            return;
        }
        let control = {
            let mut controls = self.controls.lock().unwrap_or_else(|e| e.into_inner());
            controls
                .entry(room_id)
                .or_insert_with(|| Arc::new(RoomControl::new()))
                .clone()
        };
        let state = self.clone();
        let handle = tokio::spawn(async move {
            room_worker(state, room_id, control).await;
        });
        tasks.insert(room_id, handle);
    }

    fn control(&self, room_id: u64) -> Option<Arc<RoomControl>> {
        self.controls.lock().unwrap_or_else(|e| e.into_inner()).get(&room_id).cloned()
    }

    pub(crate) async fn set_runtime<F: FnOnce(&mut RoomRuntime)>(&self, room_id: u64, f: F) {
        let mut map = self.runtime.write().await;
        let rt = map.entry(room_id).or_default();
        f(rt);
        self.state_revision.fetch_add(1, Ordering::Relaxed);
    }

    pub fn bump_state_revision(&self) -> u64 {
        self.state_revision.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub async fn get_runtime(&self, room_id: u64) -> RoomRuntime {
        self.runtime.read().await.get(&room_id).cloned().unwrap_or_default()
    }

    pub async fn rooms_view(&self) -> Vec<RoomView> {
        let rooms = self.rooms.read().await.clone();
        let runtime = self.runtime.read().await.clone();
        let settings = self.settings.read().await.clone();
        let now = Utc::now().timestamp();
        let translating = self.translations_in_progress.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let remote_ui = self.remote.room_ui_snapshot().await;
        rooms
            .into_iter()
            .map(|room| {
                let mut rt = runtime.get(&room.id).cloned().unwrap_or_default();
                if rt.status.is_empty() {
                    rt.status = if room.enabled { RoomPhase::Pending.as_str() } else { RoomPhase::Disabled.as_str() }.into();
                }
                normalize_disabled_runtime(room.enabled, &mut rt, now);
                let (source, display_url, updated_at) = covers::effective_cover(&self.paths, &room);
                rt.cover_source = source.to_string();
                rt.cover_display_url = display_url;
                rt.cover_updated_at = updated_at;
                rt.cover_next_extract_at = if room.media.cover_next_extract_at > 0 {
                    Some(room.media.cover_next_extract_at)
                } else {
                    None
                };
                rt.title_display = crate::translate::display_title(&settings, &room);
                rt.title_translated = room.media.title_translated.clone();
                rt.title_translating = translating.contains(&room.id);
                rt.title_translate_error = if !room.media.title_translate_error.trim().is_empty()
                    && room.media.title_translate_attempt_source == room.title.trim()
                {
                    Some(room.media.title_translate_error.clone())
                } else {
                    None
                };
                rt.record_mode = room.media.record_mode;
                if let Some(rui) = remote_ui.get(&room.id) {
                    rt.remote_host_id = rui.remote_host_id.clone();
                    rt.remote_host_name = rui.remote_host_name.clone();
                    rt.local_fallback_active = rui.local_fallback_active;
                    rt.remote_session_id = rui.session_id.clone();
                    rt.remote_phase = rui.phase.clone();
                    rt.remote_pending_segments = rui.pending_segments as u32;
                    rt.remote_queued_seconds = rui.queued_seconds;
                    rt.remote_error = rui.last_error.clone();
                    if rui.local_fallback_active && rt.status == RoomPhase::Recording.as_str() {
                        rt.notice = Some("本机兜底录制中 · 远程暂无可用主机".into());
                    }
                    // Remote draining/recording overlays must not overwrite a room
                    // owned by local fallback. `run_recording_session` is the sole
                    // authority for its recording/finalizing/stopping runtime.
                    if !rui.local_fallback_active {
                        rt.stopping = rui.stopping;
                        if rui.stopping {
                            rt.status = "stopping".into();
                            rt.stopping = true;
                            rt.is_live = false;
                        }
                        if rui.remote_recording && room.enabled && !rui.stopping {
                            // Single source of truth: an active remote task always presents as
                            // recording, even if the room worker is doing a light platform refresh
                            // or was reattached after an app restart.
                            rt.status = RoomPhase::Recording.as_str().into();
                            rt.is_live = true;
                            rt.remote_phase = Some("recording".into());
                            rt.local_fallback_active = false;
                            rt.error_code = None;
                            rt.last_error = None;
                            rt.stopping = false;
                            rt.notice = Some(match rui.remote_host_name.as_deref() {
                                Some(host) if !host.is_empty() => format!("远程录制中 · {host}"),
                                _ => "远程录制中".into(),
                            });
                        }
                    }
                } else if room.media.record_mode == RecordMode::Remote {
                    rt.remote_host_id = None;
                    rt.remote_host_name = None;
                    rt.local_fallback_active = false;
                    rt.remote_session_id = None;
                    rt.remote_phase = None;
                    rt.remote_pending_segments = 0;
                    rt.remote_queued_seconds = 0.0;
                    rt.remote_error = None;
                    rt.stopping = false;
                }
                RoomView { room, runtime: rt }
            })
            .collect()
    }

    pub async fn add_rooms(self: &Arc<Self>, urls: Vec<String>, quality: Quality, alias: String, auto_record: bool, record_mode: RecordMode) -> Result<(Vec<RoomView>, Vec<AddError>), String> {
        let cleaned: Vec<String> = urls.into_iter().map(|u| u.trim().to_string()).filter(|u| !u.is_empty()).collect();
        if cleaned.is_empty() {
            return Err("请输入至少一个直播间链接".into());
        }
        if cleaned.len() > 100 {
            return Err("一次最多添加 100 个直播间".into());
        }
        let now = Utc::now().timestamp();
        let mut added_views = Vec::new();
        let mut errors = Vec::new();
        let single = cleaned.len() == 1;
        for url in cleaned {
            let parsed = match self.registry.parse_any(&url) {
                Ok(p) => p,
                Err(e) => {
                    errors.push(AddError { url, error: e.to_string(), code: e.code().to_string() });
                    continue;
                }
            };
            let duplicate = {
                let rooms = self.rooms.read().await;
                rooms.iter().any(|r| r.platform == parsed.platform && r.room_key.eq_ignore_ascii_case(&parsed.room_key))
            };
            if duplicate {
                errors.push(AddError {
                    url,
                    error: format!("该{}直播间已存在，无需重复添加", parsed.platform.display_name()),
                    code: "duplicate".into(),
                });
                continue;
            }
            let id = {
                let mut rooms = self.rooms.write().await;
                // Re-check inside the write lock to avoid a race between concurrent adds.
                if rooms.iter().any(|r| r.platform == parsed.platform && r.room_key.eq_ignore_ascii_case(&parsed.room_key)) {
                    errors.push(AddError { url, error: "该直播间已存在，无需重复添加".into(), code: "duplicate".into() });
                    continue;
                }
                let id = rooms.iter().map(|r| r.id).max().unwrap_or(0) + 1;
                let room = Room {
                    id,
                    platform: parsed.platform,
                    input_url: parsed.canonical_url,
                    room_key: parsed.room_key,
                    alias: if single { alias.trim().to_string() } else { String::new() },
                    quality,
                    enabled: true,
                    auto_record,
                    anchor_name: String::new(),
                    title: String::new(),
                    cover_url: String::new(),
                    media: RoomMedia { record_mode, ..Default::default() },
                    created_at: now,
                    updated_at: now,
                };
                rooms.push(room);
                id
            };
            self.save_rooms().await;
            self.set_runtime(id, |rt| {
                *rt = RoomRuntime { status: RoomPhase::Pending.as_str().to_string(), ..Default::default() };
            }).await;
            self.ensure_worker(id).await;
            if let Some(c) = self.control(id) {
                c.suppress_auto.store(false, Ordering::SeqCst);
                c.wake();
            }
            if let Some(view) = self.rooms_view().await.into_iter().find(|v| v.room.id == id) {
                added_views.push(view);
            }
        }
        Ok((added_views, errors))
    }

    pub async fn update_room(&self, id: u64, patch: RoomPatch) -> Result<RoomView, String> {
        let mut toggled_enabled: Option<bool> = None;
        {
            let mut rooms = self.rooms.write().await;
            let room = rooms.iter_mut().find(|r| r.id == id).ok_or_else(|| "直播间不存在".to_string())?;
            if let Some(alias) = patch.alias {
                room.alias = alias.trim().chars().take(80).collect();
            }
            if let Some(q) = patch.quality {
                room.quality = q;
            }
            if let Some(enabled) = patch.enabled {
                if room.enabled != enabled {
                    toggled_enabled = Some(enabled);
                }
                room.enabled = enabled;
            }
            if let Some(auto) = patch.auto_record {
                room.auto_record = auto;
            }
            room.updated_at = Utc::now().timestamp();
        }
        self.save_rooms().await;
        if let Some(enabled) = toggled_enabled {
            if let Some(c) = self.control(id) {
                if enabled {
                    c.manual.store(false, Ordering::SeqCst);
                    c.suppress_auto.store(false, Ordering::SeqCst);
                    c.check_once.store(false, Ordering::SeqCst);
                    c.clear_stop();
                    c.wake();
                } else {
                    c.manual.store(false, Ordering::SeqCst);
                    c.suppress_auto.store(false, Ordering::SeqCst);
                    c.check_once.store(false, Ordering::SeqCst);
                    c.request_stop();
                }
            }
            if !enabled {
                self.remote.clear_room_fallback(id).await;
                self.set_runtime(id, |rt| {
                    let was_active = rt.recording_id.is_some()
                        || rt.status == RoomPhase::Recording.as_str()
                        || rt.status == RoomPhase::Reconnecting.as_str()
                        || rt.remote_phase.as_deref() == Some("draining");
                    if was_active {
                        rt.status = "stopping".to_string();
                        rt.stopping = true;
                    } else {
                        rt.status = RoomPhase::Disabled.as_str().to_string();
                        rt.stopping = false;
                    }
                    rt.next_check_at = None;
                    rt.notice = Some(if was_active { "正在停止录制并收尾".into() } else { "已暂停该直播间的值守".into() });
                    rt.is_live = false;
                    rt.last_error = None;
                    rt.error_code = None;
                    if !was_active {
                        rt.recording_id = None;
                    }
                    rt.recording_started_at = None;
                    rt.disabled_badge_until = None;
                    if !was_active {
                        rt.recording_id = None;
                        rt.recording_started_at = None;
                        rt.stopping = false;
                    }
                }).await;
            } else {
                self.set_runtime(id, |rt| {
                    rt.status = RoomPhase::Pending.as_str().to_string();
                    rt.disabled_badge_until = None;
                    rt.is_live = false;
                    rt.last_error = None;
                    rt.error_code = None;
                    rt.notice = None;
                    rt.retry_count = 0;
                    rt.recording_id = None;
                    rt.recording_started_at = None;
                    rt.stopping = false;
                }).await;
            }
        } else if let Some(c) = self.control(id) {
            c.wake();
        }
        self.rooms_view().await.into_iter().find(|v| v.room.id == id).ok_or_else(|| "直播间不存在".into())
    }

    pub async fn delete_room(&self, id: u64) -> Result<(), String> {
        let existed = {
            let mut rooms = self.rooms.write().await;
            let before = rooms.len();
            rooms.retain(|r| r.id != id);
            before != rooms.len()
        };
        if !existed {
            return Err("直播间不存在".into());
        }
        self.save_rooms().await;
        covers::remove_room_cover(&self.paths, id);
        if let Some(c) = self.control(id) {
            c.manual.store(false, Ordering::SeqCst);
            c.request_stop();
        }
        self.remote.clear_room_fallback(id).await;
        self.controls.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        self.tasks.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        self.runtime.write().await.remove(&id);
        Ok(())
    }

    pub async fn room_action(&self, id: u64, action: &str) -> Result<String, String> {
        let room = {
            let rooms = self.rooms.read().await;
            rooms.iter().find(|r| r.id == id).cloned().ok_or_else(|| "直播间不存在".to_string())?
        };
        let control = self.control(id).ok_or_else(|| "直播间任务尚未就绪，请稍后重试".to_string())?;
        match action {
            "check_now" => {
                if self.paused.load(Ordering::SeqCst) {
                    return Err("录制引擎已停止，请先在概览页点击「启动引擎」".into());
                }
                if !room.enabled {
                    control.check_once.store(true, Ordering::SeqCst);
                    self.set_runtime(id, |rt| {
                        rt.status = RoomPhase::Resolving.as_str().into();
                        rt.is_live = false;
                        rt.last_error = None;
                        rt.error_code = None;
                        rt.next_check_at = None;
                        rt.notice = Some("正在执行一次性检测（未启用，不录制）".into());
                        rt.disabled_badge_until = None;
                    }).await;
                    control.wake();
                    return Ok("已请求一次性检测；结果角标保留 30 分钟，期间不会录制".into());
                } else {
                    control.check_once.store(false, Ordering::SeqCst);
                    control.clear_stop();
                    control.wake();
                    return Ok("已请求立即检测".into());
                }
            }
            other => Err(format!("不支持的操作：{other}")),
        }
    }

    /// Stop every room worker's active capture for an engine stop/restart. The HTTP management
    /// service stays alive so the user can start the engine again from the UI.
    async fn engine_request_stop_all(&self) {
        self.paused.store(true, Ordering::SeqCst);
        self.remote.clear_all_fallbacks().await;
        let controls: Vec<Arc<RoomControl>> = self
            .controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for c in controls {
            c.manual.store(false, Ordering::SeqCst);
            c.suppress_auto.store(false, Ordering::SeqCst);
            c.check_once.store(false, Ordering::SeqCst);
            c.request_stop();
        }
    }

    /// Wait until all recording sessions have finalized and workers have parked in stopped state.
    async fn engine_wait_until_idle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let recording_active = self.recordings.read().await.iter().any(|r| {
                matches!(r.status, RecordingStatus::Starting | RecordingStatus::Recording | RecordingStatus::Finalizing)
            });
            let workers_active = self.runtime.read().await.values().any(|rt| {
                matches!(rt.status.as_str(), "recording" | "resolving" | "reconnecting" | "starting" | "finalizing")
            });
            if !recording_active && !workers_active {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Re-enable workers after start/restart and clear any manual-stop suppression.
    async fn engine_start_workers(&self) {
        self.paused.store(false, Ordering::SeqCst);
        let controls: Vec<Arc<RoomControl>> = self
            .controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for c in controls {
            c.manual.store(false, Ordering::SeqCst);
            c.suppress_auto.store(false, Ordering::SeqCst);
            c.check_once.store(false, Ordering::SeqCst);
            c.clear_stop();
            c.wake();
        }
        let enabled: Vec<u64> = self
            .rooms
            .read()
            .await
            .iter()
            .filter(|r| r.enabled)
            .map(|r| r.id)
            .collect();
        for id in enabled {
            self.set_runtime(id, |rt| {
                rt.status = RoomPhase::Pending.as_str().into();
                rt.is_live = false;
                rt.last_error = None;
                rt.error_code = None;
                rt.notice = Some("录制引擎已启动，等待检测".into());
                rt.next_check_at = None;
                rt.recording_id = None;
                rt.recording_started_at = None;
                rt.retry_count = 0;
                rt.disabled_badge_until = None;
            })
            .await;
        }
    }

    pub async fn engine_action(&self, action: &str) -> Result<(bool, String), String> {
        match action {
            "start" => {
                if !self.paused.load(Ordering::SeqCst) {
                    return Ok((false, "录制引擎已处于启动状态".into()));
                }
                self.engine_start_workers().await;
                tracing::info!("录制引擎已启动");
                Ok((false, "录制引擎已启动，正在重新检测直播间".into()))
            }
            "stop" => {
                if self.paused.load(Ordering::SeqCst) {
                    return Ok((true, "录制引擎已处于停止状态".into()));
                }
                self.engine_request_stop_all().await;
                tracing::info!("正在停止录制引擎：已请求优雅停止所有录制任务");
                let idle = self.engine_wait_until_idle(Duration::from_secs(180)).await;
                if idle {
                    tracing::info!("录制引擎已停止");
                    Ok((true, "录制引擎已停止，所有录制任务已结束".into()))
                } else {
                    tracing::warn!("停止录制引擎等待收尾超时，仍有任务正在完成收尾");
                    Ok((true, "录制引擎已停止接收新任务，部分录制仍在收尾，完成后不会再开始录制".into()))
                }
            }
            "restart" => {
                self.engine_request_stop_all().await;
                tracing::info!("正在重启录制引擎：停止所有录制任务并等待收尾");
                let _ = self.engine_wait_until_idle(Duration::from_secs(180)).await;
                self.engine_start_workers().await;
                tracing::info!("录制引擎已重启");
                Ok((false, "录制引擎已重启，所有旧录制任务已停止并重新开始检测".into()))
            }
            other => Err(format!("不支持的操作：{other}")),
        }
    }

    pub(crate) async fn apply_cookie_updates(&self, updates: &[crate::platform::CookieUpdate]) {
        if updates.is_empty() {
            return;
        }
        let mut changed = false;
        {
            let mut secrets = self.secrets.write().await;
            for u in updates {
                if SECRET_FIELDS.contains(&u.field.as_str()) && !u.value.trim().is_empty() {
                    secrets.insert(u.field.clone(), u.value.trim().to_string());
                    changed = true;
                }
            }
            if changed {
                if let Err(e) = self.store.save_secret_map(&secrets) {
                    tracing::error!(error = %e, "回写 Cookie 失败");
                }
                *self.credentials.write().await = Store::credentials_from_map(&secrets);
                tracing::info!("已回写并加密保存刷新后的平台 Cookie");
            }
        }
    }

    async fn update_room_meta(&self, id: u64, anchor: &str, title: &str, cover: Option<&str>) {
        let mut changed = false;
        {
            let mut rooms = self.rooms.write().await;
            if let Some(room) = rooms.iter_mut().find(|r| r.id == id) {
                if !anchor.is_empty() && room.anchor_name != anchor {
                    room.anchor_name = anchor.to_string();
                    changed = true;
                }
                if !title.is_empty() && room.title != title {
                    room.title = title.to_string();
                    // A new raw title invalidates any previous translation cache/error for it.
                    room.media.title_translated.clear();
                    room.media.title_translated_source.clear();
                    room.media.title_translated_at = 0;
                    room.media.title_translate_attempt_source.clear();
                    room.media.title_translate_attempt_at = 0;
                    room.media.title_translate_error.clear();
                    changed = true;
                }
                if let Some(c) = cover {
                    if !c.is_empty() && room.cover_url != c {
                        room.cover_url = c.to_string();
                        changed = true;
                    }
                }
                if changed {
                    room.updated_at = Utc::now().timestamp();
                }
            }
        }
        if changed {
            self.save_rooms().await;
        }
    }

    pub async fn settings_view(&self) -> SettingsView {
        let values = self.settings.read().await.clone();
        let secrets_map = self.secrets.read().await.clone();
        let mut secrets = serde_json::Map::new();
        for field in SECRET_FIELDS {
            let configured = secrets_map.get(field).map(|v| !v.is_empty()).unwrap_or(false);
            secrets.insert(field.to_string(), serde_json::json!({"configured": configured}));
        }
        SettingsView { ok: true, values, secrets, cover_cache: covers::cache_info(&self.paths) }
    }

    pub async fn update_settings(self: &Arc<Self>, body: &serde_json::Value) -> Result<SettingsView, String> {
        let old_settings = self.settings.read().await.clone();
        let old_credentials = self.credentials.read().await.clone();
        let mut new_settings = old_settings.clone();
        if let Some(values) = body.get("values") {
            let obj = values.as_object().ok_or_else(|| "values 必须是对象".to_string())?;
            for (k, v) in obj {
                match k.as_str() {
                    "segment_minutes" => new_settings.segment_minutes = v.as_u64().ok_or_else(|| "分段时长必须是非负整数".to_string())?,
                    "keep_ts" => new_settings.keep_ts = v.as_bool().ok_or_else(|| "保留 TS 必须是布尔值".to_string())?,
                    "default_quality" => {
                        new_settings.default_quality = serde_json::from_value(v.clone()).map_err(|_| "默认画质无效".to_string())?
                    }
                    "min_free_gb" => new_settings.min_free_gb = v.as_f64().ok_or_else(|| "磁盘保护阈值必须是数字".to_string())?,
                    "poll_interval_secs" => new_settings.poll_interval_secs = v.as_u64().ok_or_else(|| "检测间隔必须是整数".to_string())?,
                    "detection_concurrency" => {
                        new_settings.detection_concurrency =
                            v.as_u64().ok_or_else(|| "检测并发限制必须是整数".to_string())?
                    },
                    "stall_timeout_secs" => new_settings.stall_timeout_secs = v.as_u64().ok_or_else(|| "卡流超时必须是整数".to_string())?,
                    "reconnect_base_secs" => new_settings.reconnect_base_secs = v.as_u64().ok_or_else(|| "重连基础间隔必须是整数".to_string())?,
                    "reconnect_max_secs" => new_settings.reconnect_max_secs = v.as_u64().ok_or_else(|| "重连最大间隔必须是整数".to_string())?,
                    "stop_grace_secs" => new_settings.stop_grace_secs = v.as_u64().ok_or_else(|| "停止宽限期必须是整数".to_string())?,
                    "recording_check_secs" => new_settings.recording_check_secs = v.as_u64().ok_or_else(|| "录制检查间隔必须是整数".to_string())?,
                    "platform_proxy_platforms" => {
                        let arr = v.as_array().ok_or_else(|| "平台请求代理的适用平台必须是数组".to_string())?;
                        let mut plats = Vec::new();
                        for item in arr {
                            let id = item.as_str().ok_or_else(|| "平台请求代理的适用平台格式无效".to_string())?;
                            let p = Platform::from_id(id).ok_or_else(|| format!("不支持的代理平台：{id}"))?;
                            if !plats.contains(&p) {
                                plats.push(p);
                            }
                        }
                        new_settings.platform_proxy_platforms = plats;
                    }
                    "platform_proxy_streams" => {
                        new_settings.platform_proxy_streams =
                            v.as_bool().ok_or_else(|| "是否代理拉流必须是布尔值".to_string())?;
                    }
                    "cover_refresh_minutes" => {
                        new_settings.cover_refresh_minutes =
                            v.as_u64().ok_or_else(|| "封面刷新间隔必须是整数分钟".to_string())?;
                    }
                    "translate_enabled" => {
                        new_settings.translate_enabled =
                            v.as_bool().ok_or_else(|| "是否开启标题翻译必须是布尔值".to_string())?;
                    }
                    "translate_platforms" => {
                        let arr = v.as_array().ok_or_else(|| "需要翻译标题的平台必须是数组".to_string())?;
                        let mut plats = Vec::new();
                        for item in arr {
                            let id = item.as_str().ok_or_else(|| "需要翻译标题的平台格式无效".to_string())?;
                            let p = Platform::from_id(id).ok_or_else(|| format!("不支持的翻译平台：{id}"))?;
                            if !plats.contains(&p) {
                                plats.push(p);
                            }
                        }
                        new_settings.translate_platforms = plats;
                    }
                    "translate_base_url" => {
                        new_settings.translate_base_url =
                            v.as_str().ok_or_else(|| "翻译服务地址必须是字符串".to_string())?.trim().to_string();
                    }
                    "translate_model" => {
                        new_settings.translate_model =
                            v.as_str().ok_or_else(|| "翻译模型名称必须是字符串".to_string())?.trim().to_string();
                    }
                    "translate_timeout_secs" => {
                        new_settings.translate_timeout_secs =
                            v.as_u64().ok_or_else(|| "翻译超时必须是非负整数秒".to_string())?;
                    }
                    "translate_api_mode" => {
                        let mode = v
                            .as_str()
                            .ok_or_else(|| "翻译接口协议必须是字符串".to_string())?
                            .trim()
                            .to_ascii_lowercase();
                        if mode != "chat_completions" && mode != "responses" {
                            return Err("翻译接口协议仅支持 chat_completions 或 responses".into());
                        }
                        new_settings.translate_api_mode = mode;
                    }
                    "translate_auth_mode" => {
                        let mode = v
                            .as_str()
                            .ok_or_else(|| "翻译认证方式必须是字符串".to_string())?
                            .trim()
                            .to_ascii_lowercase();
                        if !matches!(mode.as_str(), "bearer" | "api-key" | "x-api-key" | "none") {
                            return Err("翻译认证方式仅支持 bearer / api-key / x-api-key / none".into());
                        }
                        new_settings.translate_auth_mode = mode;
                    }
                    "translate_temperature" => {
                        if v.is_null() || v.as_str().map(|s| s.trim().is_empty()).unwrap_or(false) {
                            new_settings.translate_temperature = None;
                        } else {
                            let t = v.as_f64().ok_or_else(|| "翻译温度必须为数字或 null（留空）".to_string())?;
                            new_settings.translate_temperature = Some(t);
                        }
                    }
                    "translate_max_tokens" => {
                        new_settings.translate_max_tokens =
                            v.as_u64().ok_or_else(|| "翻译最大输出 Tokens 必须是非负整数".to_string())?;
                    }
                    "translate_use_proxy" => {
                        new_settings.translate_use_proxy =
                            v.as_bool().ok_or_else(|| "翻译是否走已保存代理必须是布尔值".to_string())?;
                    }
                    "translate_extra_headers" => {
                        new_settings.translate_extra_headers = v
                            .as_str()
                            .ok_or_else(|| "额外请求头必须是 JSON 字符串".to_string())?
                            .trim()
                            .to_string();
                    }
                    "translate_extra_body" => {
                        new_settings.translate_extra_body = v
                            .as_str()
                            .ok_or_else(|| "额外请求参数必须是 JSON 字符串".to_string())?
                            .trim()
                            .to_string();
                    }
                    "remote_segment_minutes" => {
                        new_settings.remote_segment_minutes = v.as_u64().ok_or_else(|| "远程分段时长必须是整数".to_string())?;
                    }
                    "remote_merge_minutes" => {
                        new_settings.remote_merge_minutes = v.as_u64().ok_or_else(|| "远程合并时长必须是整数".to_string())?;
                    }
                    "remote_heartbeat_secs" => {
                        new_settings.remote_heartbeat_secs = v.as_u64().ok_or_else(|| "远程心跳间隔必须是整数".to_string())?;
                    }
                    "remote_offline_failures" => {
                        new_settings.remote_offline_failures = v.as_u64().ok_or_else(|| "远程离线失败次数必须是整数".to_string())? as u32;
                    }
                    "remote_fallback_after_secs" => {
                        new_settings.remote_fallback_after_secs = v.as_u64().ok_or_else(|| "远程失联兜底等待必须是整数".to_string())?;
                    }
                    "remote_default_max_recordings" => {
                        new_settings.remote_default_max_recordings = v.as_u64().ok_or_else(|| "远程默认最大录制数必须是整数".to_string())? as u32;
                    }
                    "remote_default_min_free_gb" => {
                        new_settings.remote_default_min_free_gb = v.as_f64().ok_or_else(|| "远程默认最低剩余空间必须是数字".to_string())?;
                    }
                    "remote_default_brutal_mbps" => {
                        new_settings.remote_default_brutal_mbps = v.as_u64().ok_or_else(|| "远程默认 Brutal 带宽必须是整数".to_string())?;
                    }
                    "remote_default_listen_port" => {
                        new_settings.remote_default_listen_port = v.as_u64().ok_or_else(|| "远程默认监听端口必须是整数".to_string())? as u16;
                    }
                    "remote_default_hop_start" => {
                        new_settings.remote_default_hop_start = v.as_u64().ok_or_else(|| "远程默认端口跳跃起点必须是整数".to_string())? as u16;
                    }
                    "remote_default_hop_end" => {
                        new_settings.remote_default_hop_end = v.as_u64().ok_or_else(|| "远程默认端口跳跃终点必须是整数".to_string())? as u16;
                    }
                    "remote_default_hop_interval_secs" => {
                        new_settings.remote_default_hop_interval_secs = v.as_u64().ok_or_else(|| "远程默认端口跳跃间隔必须是整数".to_string())?;
                    }
                    "log_rotation" => {
                        let mode = v.as_str().ok_or_else(|| "日志轮转方式必须是字符串".to_string())?.trim().to_ascii_lowercase();
                        if !matches!(mode.as_str(), "size" | "daily" | "both") { return Err("日志轮转方式仅支持 size、daily 或 both".into()); }
                        new_settings.log_rotation = mode;
                    }
                    "log_max_bytes_mb" => new_settings.log_max_bytes_mb = v.as_u64().ok_or_else(|| "日志大小上限必须是整数 MB".to_string())?,
                    "log_max_days" => new_settings.log_max_days = v.as_u64().ok_or_else(|| "日志保留天数必须是整数".to_string())?,
                    "log_keep_files" => new_settings.log_keep_files = v.as_u64().ok_or_else(|| "日志保留文件数必须是整数".to_string())? as usize,
                    _ => {}
                }
            }
        }
        validate_settings(&new_settings)?;

        let mut new_secrets = self.secrets.read().await.clone();
        if let Some(secrets) = body.get("secrets") {
            let obj = secrets.as_object().ok_or_else(|| "secrets 必须是对象".to_string())?;
            for (k, v) in obj {
                if !SECRET_FIELDS.contains(&k.as_str()) {
                    continue;
                }
                let raw = v.as_str().unwrap_or("");
                let value = match k.as_str() {
                    "soop_password" => raw.to_string(),
                    _ => raw.trim().to_string(),
                };
                if !value.is_empty() {
                    new_secrets.insert(k.clone(), value);
                }
            }
        }
        if let Some(clear) = body.get("clear").and_then(|v| v.as_array()) {
            for k in clear {
                if let Some(name) = k.as_str() {
                    if SECRET_FIELDS.contains(&name) {
                        new_secrets.remove(name);
                    }
                }
            }
        }
        let new_creds = Store::credentials_from_map(&new_secrets);
        if new_settings.platform_proxy_streams {
            match new_creds.platform_proxy_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(url) if url.starts_with("socks5://") || url.starts_with("socks5h://") => {}
                Some(_) => {
                    return Err("“同时代理所选平台的 FFmpeg 拉流”目前仅支持 SOCKS5 上游代理（socks5:// 或 socks5h://）；如使用 HTTP 代理请关闭该选项。".into());
                }
                None => return Err("开启拉流代理前请先填写 SOCKS5 代理地址。".into()),
            }
        }
        let translation_provider_changed = old_settings.translate_base_url.trim() != new_settings.translate_base_url.trim()
            || old_settings.translate_model.trim() != new_settings.translate_model.trim()
            || old_settings.translate_timeout_secs != new_settings.translate_timeout_secs
            || old_settings.translate_api_mode != new_settings.translate_api_mode
            || old_settings.translate_auth_mode != new_settings.translate_auth_mode
            || old_settings.translate_temperature != new_settings.translate_temperature
            || old_settings.translate_max_tokens != new_settings.translate_max_tokens
            || old_settings.translate_extra_headers.trim() != new_settings.translate_extra_headers.trim()
            || old_settings.translate_extra_body.trim() != new_settings.translate_extra_body.trim()
            || old_credentials.translate_api_key != new_creds.translate_api_key;
        let translation_config_changed = translation_provider_changed
            || old_settings.translate_enabled != new_settings.translate_enabled
            || old_settings.translate_platforms != new_settings.translate_platforms;
        let cover_interval_changed = old_settings.cover_refresh_minutes != new_settings.cover_refresh_minutes;
        let new_cover_minutes = new_settings.cover_refresh_minutes;
        let new_direct = build_http_client(None).map_err(|e| e.to_string())?;
        let new_proxy = build_http_client(new_creds.platform_proxy_url.as_deref()).map_err(|e| e.to_string())?;

        self.store.save_settings(&new_settings).map_err(|e| format!("保存设置失败：{e}"))?;
        self.store.save_secret_map(&new_secrets).map_err(|e| format!("保存敏感配置失败：{e}"))?;
        let new_threshold = gb_to_bytes(new_settings.min_free_gb);
        let new_detection_limit = new_settings.detection_concurrency as usize;
        *self.settings.write().await = new_settings;
        crate::log_utils::configure_app_log_policy(&*self.settings.read().await);
        *self.secrets.write().await = new_secrets;
        *self.credentials.write().await = new_creds;
        *self.http_direct.write().await = new_direct;
        *self.http_platform_proxy.write().await = new_proxy;
        self.disk_threshold_bytes.store(new_threshold, Ordering::SeqCst);
        self.detection_gate.set_limit(new_detection_limit);
        self.bump_state_revision();
        if translation_config_changed || cover_interval_changed {
            let now = Utc::now().timestamp();
            let interval_secs = new_cover_minutes.max(1).saturating_mul(60);
            let mut rooms = self.rooms.write().await;
            for room in rooms.iter_mut() {
                if translation_config_changed {
                    room.media.title_translate_attempt_source.clear();
                    room.media.title_translate_attempt_at = 0;
                    room.media.title_translate_error.clear();
                    if translation_provider_changed {
                        room.media.title_translated.clear();
                        room.media.title_translated_source.clear();
                        room.media.title_translated_at = 0;
                    }
                }
                if cover_interval_changed
                    && room.media.cover_live_started_at > 0
                    && room.media.cover_cached_at > 0
                {
                    let next = room.media.cover_cached_at
                        + interval_secs as i64
                        + rand::thread_rng().gen_range(0..=60);
                    room.media.cover_next_extract_at = next.max(now);
                }
            }
            drop(rooms);
            self.save_rooms().await;
        }
        // Wake workers so changed poll intervals and thresholds apply promptly.
        let controls: Vec<Arc<RoomControl>> = self.controls.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect();
        for c in controls {
            c.wake();
        }
        let room_ids: Vec<u64> = self.rooms.read().await.iter().map(|r| r.id).collect();
        for id in room_ids {
            crate::translate::maybe_schedule_translation(self, id).await;
        }
        self.remote.notify_settings_changed().await;
        Ok(self.settings_view().await)
    }

    /// All recording roots this installation may still need to browse: the default app-share root,
    /// the active root, previously selected roots, and roots referenced by existing recordings.
    pub async fn allowed_recording_roots(&self) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = Vec::new();
        let mut push = |p: PathBuf| {
            if p.as_os_str().is_empty() {
                return;
            }
            let resolved = fs::canonicalize(&p).unwrap_or(p);
            if !roots.contains(&resolved) {
                roots.push(resolved);
            }
        };
        push(self.paths.recordings_dir.clone());
        push(self.active_recordings_dir().await);
        let settings = self.settings.read().await.clone();
        for p in settings.known_recording_dirs {
            push(PathBuf::from(p));
        }
        for rec in self.recordings.read().await.iter() {
            if !rec.root_dir.is_empty() {
                push(PathBuf::from(&rec.root_dir));
            }
        }
        roots
    }

    async fn has_active_capture(&self) -> bool {
        if self
            .recordings
            .read()
            .await
            .iter()
            .any(|r| matches!(r.status, RecordingStatus::Starting | RecordingStatus::Recording | RecordingStatus::Finalizing))
        {
            return true;
        }
        self.runtime.read().await.values().any(|rt| {
            matches!(
                rt.status.as_str(),
                "recording" | "resolving" | "reconnecting" | "starting"
            )
        })
    }

    /// Validate the user-selected directory through FNOS Open API and persist it as the active root.
    /// Only affects sessions started after this call; existing history stays untouched.
    pub async fn set_custom_recording_dir(&self, uid: u64, path: &str) -> Result<PathBuf, String> {
        if self.has_active_capture().await {
            return Err("有正在进行的录制或收尾任务，请先停止所有录制后再更换录像目录。".into());
        }
        let selected = path.trim().trim_end_matches('/').to_string();
        if selected.len() < 2 || !selected.starts_with("/vol") || selected.split('/').any(|c| c == ".." || c == ".") {
            return Err("所选目录路径无效：必须是 NAS 存储空间中的目录。".into());
        }
        let accessible = openapi::get_user_accessible_folders(uid)
            .await
            .map_err(|e| format!("无法确认目录授权：{e}"))?;
        if !accessible.iter().any(|p| p == &selected) {
            return Err("当前用户尚未把所选目录授权给直播录传。请点击「选择录像目录」并在系统弹窗中确认选择。".into());
        }
        let acl = openapi::check_user_acl(uid, &selected)
            .await
            .map_err(|e| format!("无法检查目录权限：{e}"))?;
        if !acl.readable || !acl.writable {
            return Err("当前用户对该目录没有读取与写入权限，请选择可读写的目录或调整目录权限后重试。".into());
        }
        let candidate = PathBuf::from(&selected);
        let meta = fs::metadata(&candidate).map_err(|e| format!("无法访问所选目录（{selected}）：{e}"))?;
        if !meta.is_dir() {
            return Err("所选路径不是目录，请选择一个文件夹。".into());
        }
        let probe = candidate.join(format!(".write-test-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&candidate).map_err(|e| format!("应用无法访问所选录像目录：{e}"))?;
        {
            use std::io::Write;
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&probe)
                .map_err(|e| format!("所选目录不可写：{e}"))?;
            f.write_all(b"liverecsync").map_err(|e| format!("写入测试失败：{e}"))?;
            let _ = f.sync_all();
        }
        let _ = fs::remove_file(&probe);
        let canonical = fs::canonicalize(&candidate).map_err(|e| format!("无法解析所选目录：{e}"))?;
        let canonical_str = canonical.display().to_string();

        let mut settings = self.settings.read().await.clone();
        let old_active = self.active_recordings_dir().await;
        settings.recording_dir = Some(canonical_str.clone());
        for p in [
            self.paths.recordings_dir.display().to_string(),
            old_active.display().to_string(),
            canonical_str,
        ] {
            if !p.is_empty() && !settings.known_recording_dirs.contains(&p) {
                settings.known_recording_dirs.push(p);
            }
        }
        self.store.save_settings(&settings).map_err(|e| format!("保存录像目录设置失败：{e}"))?;
        *self.settings.write().await = settings;
        *self.recording_root.write().await = canonical.clone();
        tracing::info!(uid, recordings_dir = %canonical.display(), "录像目录已更新（仅影响之后的新录制）");
        Ok(canonical)
    }

    /// Switch back to the default FNOS app-share directory.
    pub async fn reset_recording_dir(&self) -> Result<PathBuf, String> {
        if self.has_active_capture().await {
            return Err("有正在进行的录制或收尾任务，请先停止所有录制后再更换录像目录。".into());
        }
        let default_root = self.paths.recordings_dir.clone();
        fs::create_dir_all(&default_root).map_err(|e| format!("默认录像目录不可用：{e}"))?;
        let mut settings = self.settings.read().await.clone();
        let old_active = self.active_recordings_dir().await;
        if old_active != default_root {
            let old = old_active.display().to_string();
            if !settings.known_recording_dirs.contains(&old) {
                settings.known_recording_dirs.push(old);
            }
        }
        settings.recording_dir = None;
        self.store.save_settings(&settings).map_err(|e| format!("保存录像目录设置失败：{e}"))?;
        *self.settings.write().await = settings;
        *self.recording_root.write().await = default_root.clone();
        tracing::info!(recordings_dir = %default_root.display(), "已恢复默认录像目录");
        Ok(default_root)
    }

    pub fn ffmpeg_health_snapshot(&self) -> FfmpegHealth {
        self.ffmpeg_health.try_read().map(|g| g.clone()).unwrap_or(FfmpegHealth {
            available: false,
            path: self.paths.ffmpeg.display().to_string(),
            version: String::new(),
            ffprobe_available: false,
        })
    }

    async fn disk_health(&self) -> DiskHealth {
        let root = self.active_recordings_dir().await;
        let threshold = self.disk_threshold_bytes.load(Ordering::Relaxed);
        let free = available_bytes(&root);
        let total = total_bytes(&root);
        let percent_free = if total > 0 { (free as f64 / total as f64) * 100.0 } else { 0.0 };
        DiskHealth {
            path: root.display().to_string(),
            total_bytes: total,
            free_bytes: free,
            threshold_bytes: threshold,
            low: free < threshold,
            percent_free: (percent_free * 10.0).round() / 10.0,
        }
    }

    pub async fn health(&self) -> HealthView {
        let rooms = self.rooms.read().await.clone();
        let runtime = self.runtime.read().await.clone();
        let recs = self.recordings.read().await.clone();
        let ffmpeg = self.ffmpeg_health.read().await.clone();
        let remote_ui = self.remote.room_ui_snapshot().await;
        let now = Utc::now().timestamp();
        let mut stats = RoomStats { total: rooms.len(), ..Default::default() };
        let mut has_errors = false;
        for room in &rooms {
            let mut rt = runtime.get(&room.id).cloned().unwrap_or_default();
            normalize_disabled_runtime(room.enabled, &mut rt, now);
            if room.enabled && remote_ui.get(&room.id).map(|r| r.remote_recording).unwrap_or(false) {
                rt.status = RoomPhase::Recording.as_str().into();
                rt.is_live = true;
            }
            if room.enabled {
                stats.enabled += 1;
            }
            if rt.is_live {
                stats.live += 1;
            }
            if rt.status == RoomPhase::Recording.as_str() {
                stats.recording += 1;
                if room.enabled && remote_ui.get(&room.id).map(|r| r.remote_recording).unwrap_or(false) {
                    stats.remote_recording += 1;
                } else {
                    stats.local_recording += 1;
                }
            }
            if rt.status == RoomPhase::Offline.as_str() {
                stats.offline += 1;
            }
            if rt.status == RoomPhase::Error.as_str() {
                stats.error += 1;
                has_errors = true;
            }
            if rt.stopping {
                stats.stopping += 1;
            }
        }
        let progress = self.progress.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let confirmed_ids: std::collections::HashSet<String> = runtime
            .values()
            .filter(|rt| rt.status == RoomPhase::Recording.as_str())
            .filter_map(|rt| rt.recording_id.clone())
            .collect();
        let mut active = Vec::new();
        let mut history = Vec::new();
        for mut rec in recs {
            let active_flag = matches!(rec.status, RecordingStatus::Starting | RecordingStatus::Recording | RecordingStatus::Finalizing);
            if active_flag {
                if rec.status == RecordingStatus::Starting && confirmed_ids.contains(&rec.id) {
                    rec.status = RecordingStatus::Recording;
                }
                let size = progress.get(&rec.id).map(|p| p.load(Ordering::Relaxed));
                let dur = Some(((now - rec.started_at).max(0)) as f64);
                let mut view = RecordingView::from_recording(rec, true, size, dur);
                if runtime.get(&view.recording.room_id).map(|r| r.stopping && r.status == "stopping").unwrap_or(false) {
                    view.recording.status = RecordingStatus::Finalizing;
                }
                active.push(view);
            } else {
                history.push(RecordingView::from_recording(rec, false, None, None));
            }
        }
        active.extend(self.remote.active_recording_views().await);
        active.sort_by(|a, b| b.recording.started_at.cmp(&a.recording.started_at));
        history.sort_by(|a, b| b.recording.started_at.cmp(&a.recording.started_at));
        let history_total = history.len();
        history.truncate(100);
        let disk = self.disk_health().await;
        let paused = self.paused.load(Ordering::SeqCst);
        let active_root = self.active_recordings_dir().await;
        HealthView {
            ok: true,
            version: APP_VERSION.to_string(),
            now,
            uptime_s: self.started_at.elapsed().as_secs(),
            engine: EngineHealth {
                running: !self.shutting_down.load(Ordering::SeqCst),
                paused,
                ffmpeg: ffmpeg.clone(),
                data_dir: self.paths.data_dir.display().to_string(),
                recordings_dir: active_root.display().to_string(),
                default_recordings_dir: self.paths.recordings_dir.display().to_string(),
            },
            rooms: stats,
            disk: disk.clone(),
            recording: active,
            history,
            history_total,
            flags: HealthFlags {
                disk_low: disk.low,
                engine_paused: paused,
                ffmpeg_missing: !ffmpeg.available,
                has_errors,
            },
            state_revision: self.state_revision.load(Ordering::Relaxed),
        }
    }

    pub async fn recordings_view(&self, status_filter: Option<&str>, platform_filter: Option<&str>) -> Vec<RecordingView> {
        let recs = self.recordings.read().await.clone();
        let runtime = self.runtime.read().await.clone();
        let confirmed_ids: std::collections::HashSet<String> = runtime
            .values()
            .filter(|rt| rt.status == RoomPhase::Recording.as_str())
            .filter_map(|rt| rt.recording_id.clone())
            .collect();
        let now = Utc::now().timestamp();
        let progress = self.progress.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut out = Vec::new();
        for mut rec in recs {
            if let Some(p) = platform_filter {
                if rec.platform.as_str() != p {
                    continue;
                }
            }
            let active = matches!(rec.status, RecordingStatus::Starting | RecordingStatus::Recording | RecordingStatus::Finalizing);
            if active && rec.status == RecordingStatus::Starting && confirmed_ids.contains(&rec.id) {
                rec.status = RecordingStatus::Recording;
            }
            if let Some(s) = status_filter {
                if s == "active" {
                    if !active {
                        continue;
                    }
                } else if rec.status.as_str() != s {
                    continue;
                }
            }
            let size = progress.get(&rec.id).map(|p| p.load(Ordering::Relaxed));
            let dur = if active { Some(((now - rec.started_at).max(0)) as f64) } else { None };
            let mut view = RecordingView::from_recording(rec, active, size, dur);
            if active && runtime.get(&view.recording.room_id).map(|r| r.stopping && r.status == "stopping").unwrap_or(false) {
                view.recording.status = RecordingStatus::Finalizing;
            }
            out.push(view);
        }
        out.sort_by(|a, b| b.recording.started_at.cmp(&a.recording.started_at));
        out
    }

    pub async fn delete_recording(&self, id: &str) -> Result<(usize, u64), String> {
        let rec = {
            let recs = self.recordings.read().await;
            recs.iter().find(|r| r.id == id).cloned().ok_or_else(|| "录制记录不存在".to_string())?
        };
        if matches!(rec.status, RecordingStatus::Starting | RecordingStatus::Recording | RecordingStatus::Finalizing) {
            return Err("正在录制中，请先停止录制".into());
        }
        {
            let mut recs = self.recordings.write().await;
            recs.retain(|r| r.id != id);
        }
        self.save_recordings().await;
        let (removed, freed) = delete_recording_files(&self.paths, &rec);
        Ok((removed, freed))
    }

    pub async fn shutdown(self: &Arc<Self>) {
        self.shutting_down.store(true, Ordering::SeqCst);
        let controls: Vec<Arc<RoomControl>> = self.controls.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect();
        for c in controls {
            c.manual.store(false, Ordering::SeqCst);
            c.request_stop();
        }
        let handles: Vec<(u64, JoinHandle<()>)> = self.tasks.lock().unwrap_or_else(|e| e.into_inner()).drain().collect();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
        for (_, mut handle) in handles {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                handle.abort();
                continue;
            }
            if tokio::time::timeout(remaining, &mut handle).await.is_err() {
                handle.abort();
            }
        }
        self.remote.shutdown().await;
    }
}

fn spawn_log_maintenance(state: Arc<AppState>) {
    let weak = Arc::downgrade(&state);
    tokio::spawn(async move {
        loop {
            // Frequent enough that externally written files (launcher/system
            // process output) obey the policy promptly; append_line writers rotate immediately.
            tokio::time::sleep(Duration::from_secs(30)).await;
            let Some(state) = weak.upgrade() else { break };
            if state.shutting_down.load(Ordering::SeqCst) { break; }
            let settings = state.settings.read().await.clone();
            let policy = crate::log_utils::AppLogPolicy::from_settings(&settings);
            if let Ok(entries) = fs::read_dir(&state.paths.logs_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) != Some("log") { continue; }
                    crate::log_utils::maintain_local_log(&path, &policy);
                }
            }
            drop(state);
        }
    });
}

fn validate_settings(s: &Settings) -> Result<(), String> {
    if s.segment_minutes != 0 && !(1..=1440).contains(&s.segment_minutes) {
        return Err("分段时长必须为 0（关闭）或 1–1440 分钟".into());
    }
    if !s.min_free_gb.is_finite() || !(0.0..=100000.0).contains(&s.min_free_gb) {
        return Err("磁盘保护阈值必须在 0–100000 GB 之间".into());
    }
    if !(5..=3600).contains(&s.poll_interval_secs) {
        return Err("检测间隔必须在 5–3600 秒之间".into());
    }
    if !(1..=100).contains(&s.detection_concurrency) {
        return Err("检测并发限制必须在 1–100 之间".into());
    }
    if !(10..=600).contains(&s.stall_timeout_secs) {
        return Err("卡流超时必须在 10–600 秒之间".into());
    }
    if !(1..=60).contains(&s.reconnect_base_secs) {
        return Err("重连基础间隔必须在 1–60 秒之间".into());
    }
    if s.reconnect_max_secs < s.reconnect_base_secs || s.reconnect_max_secs > 3600 {
        return Err("重连最大间隔必须不小于基础间隔且不超过 3600 秒".into());
    }
    if !(3..=120).contains(&s.stop_grace_secs) {
        return Err("优雅停止宽限期必须在 3–120 秒之间".into());
    }
    if !(5..=600).contains(&s.recording_check_secs) {
        return Err("录制检查间隔必须在 5–600 秒之间".into());
    }
    if !(1..=1440).contains(&s.cover_refresh_minutes) {
        return Err("封面刷新间隔必须在 1–1440 分钟之间".into());
    }
    if !matches!(s.log_rotation.as_str(), "size" | "daily" | "both") { return Err("日志轮转方式仅支持 size、daily 或 both".into()); }
    if !(1..=1024).contains(&s.log_max_bytes_mb) { return Err("日志大小上限必须在 1–1024 MB 之间".into()); }
    if !(1..=365).contains(&s.log_max_days) { return Err("日志保留天数必须在 1–365 天之间".into()); }
    if !(1..=20).contains(&s.log_keep_files) { return Err("日志保留文件数必须在 1–20 之间".into()); }
    if s.translate_timeout_secs != 0 && !(5..=300).contains(&s.translate_timeout_secs) {
        return Err("标题翻译超时必须为 0 或 5–300 秒".into());
    }
    crate::remote::planner::validate_remote_defaults(
        s.remote_segment_minutes,
        s.remote_merge_minutes,
        s.remote_heartbeat_secs,
        s.remote_offline_failures,
        s.remote_fallback_after_secs,
    )?;
    crate::remote::planner::validate_host_numbers(
        s.remote_default_max_recordings,
        s.remote_default_min_free_gb,
        s.remote_default_brutal_mbps,
    )?;
    crate::remote::planner::validate_hysteria_network(
        s.remote_default_listen_port,
        s.remote_default_hop_start,
        s.remote_default_hop_end,
        s.remote_default_hop_interval_secs,
    )?;
    if s.translate_base_url.chars().count() > 2048 {
        return Err("翻译服务地址过长".into());
    }
    if s.translate_model.chars().count() > 256 {
        return Err("翻译模型名称过长".into());
    }
    crate::translate::validate_settings(s)?;
    if s.translate_enabled {
        if s.translate_base_url.trim().is_empty() {
            return Err("开启标题翻译前请填写 OpenAI 兼容服务地址（如 https://api.openai.com/v1）".into());
        }
        if s.translate_model.trim().is_empty() {
            return Err("开启标题翻译前请填写翻译模型名称".into());
        }
        if s.translate_platforms.is_empty() {
            return Err("开启标题翻译时至少选择一个需要翻译的平台".into());
        }
        if s.translate_timeout_secs == 0 {
            return Err("开启标题翻译时超时时间不能为 0".into());
        }
    }
    Ok(())
}

async fn wait_interruptible(control: &RoomControl, stop_rx: &mut watch::Receiver<bool>, dur: Duration) {
    if dur.is_zero() {
        return;
    }
    let sleep = tokio::time::sleep(dur);
    tokio::pin!(sleep);
    tokio::select! {
        _ = &mut sleep => {}
        _ = control.wake.notified() => {}
        _ = stop_rx.changed() => {}
    }
}

/// Wait for a one-shot disabled-room badge lifetime. Only an explicit wake (new check, switch
/// enable, engine stop or deletion) interrupts it; stale stop-channel versions must not erase
/// the 30-minute badge.
async fn wait_disabled_result(control: &RoomControl, dur: Duration) {
    tokio::select! {
        _ = tokio::time::sleep(dur) => {}
        _ = control.wake.notified() => {}
    }
}

/// Consume a pending wake permit left by a previous stop/disable action before starting a
/// one-shot detection, so it cannot short-circuit the 30-minute badge wait afterwards.
async fn drain_stale_wake(control: &RoomControl) {
    let _ = tokio::time::timeout(Duration::from_millis(2), control.wake.notified()).await;
}

fn jitter(base: u64) -> u64 {
    let max = (base / 5).max(1);
    rand::thread_rng().gen_range(0..=max)
}

async fn room_worker(state: Arc<AppState>, room_id: u64, control: Arc<RoomControl>) {
    let mut stop_rx = control.stop_tx.subscribe();
    tracing::debug!(room_id, "直播间工作器已启动");
    loop {
        if state.shutting_down.load(Ordering::SeqCst) {
            break;
        }
        let room = {
            let rooms = state.rooms.read().await;
            rooms.iter().find(|r| r.id == room_id).cloned()
        };
        let Some(room) = room else { break };
        if *stop_rx.borrow() {
            control.clear_stop();
        }
        let mut one_shot_disabled = if !room.enabled {
            if control.check_once.swap(false, Ordering::SeqCst) {
                true
            } else {
                control.manual.store(false, Ordering::SeqCst);
                state.set_runtime(room_id, |rt| {
                    if rt.stopping {
                        return;
                    }
                    let now = Utc::now().timestamp();
                    let badge_alive = rt
                        .disabled_badge_until
                        .map(|until| now < until)
                        .unwrap_or(false)
                        && matches!(rt.status.as_str(), "live" | "offline" | "error");
                    if badge_alive {
                        // An unrelated wake (e.g. alias/quality edit) must not cut the 30-minute
                        // one-shot result badge short.
                        return;
                    }
                    rt.status = RoomPhase::Disabled.as_str().into();
                    rt.next_check_at = None;
                    rt.recording_id = None;
                    rt.recording_started_at = None;
                    rt.is_live = false;
                    rt.disabled_badge_until = None;
                    rt.notice = Some("已暂停该直播间的值守".into());
                }).await;
                wait_interruptible(&control, &mut stop_rx, Duration::from_secs(3600)).await;
                continue;
            }
        } else {
            control.check_once.store(false, Ordering::SeqCst);
            false
        };
        if one_shot_disabled {
            drain_stale_wake(&control).await;
        }
        if state.paused.load(Ordering::SeqCst) {
            state.set_runtime(room_id, |rt| {
                if rt.stopping {
                    return;
                }
                rt.status = RoomPhase::Disabled.as_str().into();
                rt.next_check_at = None;
                rt.notice = Some("录制引擎已停止，请在概览页启动引擎".into());
                rt.is_live = false;
                rt.disabled_badge_until = None;
            }).await;
            wait_interruptible(&control, &mut stop_rx, Duration::from_secs(3600)).await;
            continue;
        }
        if *stop_rx.borrow() {
            control.clear_stop();
        }
        let settings = state.settings.read().await.clone();
        // One-shot detection while disabled only probes platform metadata/live state; it should
        // not be masked by disk protection because it never writes media.
        if !one_shot_disabled {
            let threshold = state.disk_threshold_bytes.load(Ordering::Relaxed);
            let free = available_bytes(&state.active_recordings_dir().await);
            if free < threshold {
                let msg = format!(
                    "录像磁盘剩余 {:.1} GB，低于保护阈值 {:.1} GB；已暂停检测与录制，空间恢复后自动继续",
                    free as f64 / 1024.0 / 1024.0 / 1024.0,
                    settings.min_free_gb
                );
                let next = Utc::now().timestamp() + 10;
                state.set_runtime(room_id, |rt| {
                    rt.status = RoomPhase::StorageLow.as_str().into();
                    rt.stopping = false;
                    rt.last_error = Some(msg.clone());
                    rt.error_code = Some("disk_low".into());
                    rt.recording_id = None;
                    rt.recording_started_at = None;
                    rt.next_check_at = Some(next);
                    rt.notice = Some("磁盘保护已触发".into());
                }).await;
                wait_interruptible(&control, &mut stop_rx, Duration::from_secs(10)).await;
                continue;
            }
        }
        // Resolve room state / stream.
        let prev_retry = state.get_runtime(room_id).await.retry_count;
        state.set_runtime(room_id, |rt| {
            if rt.stopping {
                return;
            }
            if rt.status != RoomPhase::Recording.as_str() {
                rt.status = RoomPhase::Resolving.as_str().into();
            }
            rt.next_check_at = None;
            if one_shot_disabled {
                rt.disabled_badge_until = None;
                rt.notice = Some("正在执行一次性检测（未启用，不录制）".into());
            }
        }).await;
        let ctx = state.resolve_context(room.platform, room.quality).await;
        let resolver = match state.registry.get(room.platform) {
            Some(r) => r,
            None => {
                let now = Utc::now().timestamp();
                let delay = if one_shot_disabled {
                    DISABLED_CHECK_TTL_SECS as u64
                } else {
                    settings.poll_interval_secs.max(30)
                };
                state.set_runtime(room_id, |rt| {
                    rt.status = RoomPhase::Error.as_str().into();
                    rt.last_error = Some("平台适配器未注册".into());
                    rt.error_code = Some("unsupported".into());
                    rt.last_checked_at = Some(now);
                    rt.next_check_at = if one_shot_disabled { None } else { Some(now + delay as i64) };
                    rt.notice = if one_shot_disabled { Some("检测失败；角标保留 30 分钟".into()) } else { None };
                    rt.disabled_badge_until = if one_shot_disabled { Some(now + DISABLED_CHECK_TTL_SECS) } else { None };
                }).await;
                if one_shot_disabled {
                    wait_disabled_result(&control, Duration::from_secs(delay)).await;
                } else {
                    wait_interruptible(&control, &mut stop_rx, Duration::from_secs(delay)).await;
                }
                continue;
            }
        };
        // Every room worker — periodic, manual wake-up or one-shot disabled check — shares
        // this single global gate across all platforms. The permit covers only resolution;
        // dropping it before recording ensures FFmpeg never occupies a detection slot.
        let result = {
            let _detection_permit = state.acquire_detection_permit().await;
            // The room may have been stopped, paused, disabled or deleted while queued.
            if state.shutting_down.load(Ordering::SeqCst) {
                break;
            }
            if state.paused.load(Ordering::SeqCst) {
                continue;
            }
            let queued_room = state.rooms.read().await.iter().find(|r| r.id == room_id).cloned();
            let Some(queued_room) = queued_room else { break };
            if !queued_room.enabled && !one_shot_disabled {
                continue;
            }
            resolver.resolve(&ctx, &queued_room).await
        };
        // If the room was deleted or service is stopping while the request was in flight, stop here.
        if state.shutting_down.load(Ordering::SeqCst) {
            break;
        }
        let still_exists = state.rooms.read().await.iter().any(|r| r.id == room_id);
        if !still_exists {
            break;
        }
        let enabled_now = state
            .rooms
            .read()
            .await
            .iter()
            .find(|r| r.id == room_id)
            .map(|r| r.enabled)
            .unwrap_or(false);
        if !enabled_now && !one_shot_disabled {
            // The switch was turned off while an enabled-room resolution was in flight. Do not
            // apply its result as a badge or start recording; park in the disabled state.
            control.check_once.store(false, Ordering::SeqCst);
            state.set_runtime(room_id, |rt| {
                rt.status = RoomPhase::Disabled.as_str().into();
                rt.is_live = false;
                rt.next_check_at = None;
                rt.recording_id = None;
                rt.recording_started_at = None;
                rt.disabled_badge_until = None;
                rt.notice = Some("已暂停该直播间的值守".into());
            }).await;
            continue;
        }
        one_shot_disabled = one_shot_disabled && !enabled_now;
        match result {
            Ok(resolution) => {
                state.apply_cookie_updates(&resolution.cookie_updates).await;
                state.update_room_meta(room_id, &resolution.anchor_name, &resolution.title, resolution.cover_url.as_deref()).await;
                crate::translate::maybe_schedule_translation(&state, room_id).await;
                let now = Utc::now().timestamp();
                if one_shot_disabled {
                    // Switch is off: probe once, publish the live/offline result for 30 minutes,
                    // and never start a recording or schedule periodic checks.
                    let live = resolution.live;
                    let stream_available = resolution.stream.is_some();
                    state.set_runtime(room_id, |rt| {
                        let phase = if live { RoomPhase::Live } else { RoomPhase::Offline };
                        rt.status = phase.as_str().into();
                        rt.is_live = live;
                        rt.last_checked_at = Some(now);
                        rt.last_error = None;
                        rt.error_code = None;
                        rt.recording_id = None;
                        rt.recording_started_at = None;
                        rt.next_check_at = None;
                        rt.retry_count = 0;
                        rt.quality_label = if live { resolution.stream.as_ref().map(|s| s.quality_label.clone()) } else { None };
                        rt.notice = Some(if live {
                            if stream_available { "已开播未录制".into() } else { "已开播未录制（暂未获取到可用流地址）".into() }
                        } else {
                            resolution.notice.clone().unwrap_or_else(|| "未开播".into())
                        });
                        rt.disabled_badge_until = Some(now + DISABLED_CHECK_TTL_SECS);
                    }).await;
                    append_room_log(
                        &state.paths.room_log(room_id),
                        &format!("一次性检测（未启用，不录制）：{}", if live { "已开播未录制" } else { "未开播" }),
                    );
                    wait_disabled_result(&control, Duration::from_secs(DISABLED_CHECK_TTL_SECS as u64)).await;
                    continue;
                }
                if !resolution.live {
                    state.remote.clear_room_fallback(room_id).await;
                }
                if !resolution.live || resolution.stream.is_none() {
                    control.suppress_auto.store(false, Ordering::SeqCst);
                    let delay = settings.poll_interval_secs + jitter(settings.poll_interval_secs);
                    let notice = if resolution.live { Some("已开播，但暂未获取到可用流地址".into()) } else { resolution.notice.clone() };
                    state.set_runtime(room_id, |rt| {
                        rt.status = if resolution.live { RoomPhase::Error.as_str() } else { RoomPhase::Offline.as_str() }.into();
                        rt.is_live = resolution.live;
                        rt.last_checked_at = Some(now);
                        rt.last_error = if resolution.live { Some("平台返回开播但无可用流地址".into()) } else { None };
                        rt.error_code = if resolution.live { Some("no_stream".into()) } else { None };
                        rt.recording_id = None;
                        rt.recording_started_at = None;
                        rt.next_check_at = Some(now + delay as i64);
                        rt.retry_count = 0;
                        rt.quality_label = None;
                        rt.notice = notice.clone();
                        rt.disabled_badge_until = None;
                    }).await;
                    wait_interruptible(&control, &mut stop_rx, Duration::from_secs(delay)).await;
                    continue;
                }
                let manual = control.manual.swap(false, Ordering::SeqCst);
                if !manual && (!room.auto_record || control.suppress_auto.load(Ordering::SeqCst)) {
                    let delay = settings.poll_interval_secs + jitter(settings.poll_interval_secs);
                    let notice = if !room.auto_record { "已开播；自动录制已关闭" } else { "已开播；当前不自动录制" };
                    state.set_runtime(room_id, |rt| {
                        rt.status = RoomPhase::Live.as_str().into();
                        rt.is_live = true;
                        rt.last_checked_at = Some(now);
                        rt.last_error = None;
                        rt.error_code = None;
                        rt.recording_id = None;
                        rt.recording_started_at = None;
                        rt.next_check_at = Some(now + delay as i64);
                        rt.retry_count = 0;
                        rt.quality_label = resolution.stream.as_ref().map(|s| s.quality_label.clone());
                        rt.notice = Some(notice.into());
                        rt.disabled_badge_until = None;
                    }).await;
                    wait_interruptible(&control, &mut stop_rx, Duration::from_secs(delay)).await;
                    continue;
                }
                if room.media.record_mode == RecordMode::Remote {
                    match state
                        .remote
                        .supervise_room(&state, &room, &resolution, &control, &mut stop_rx)
                        .await
                    {
                        RemoteRoomOutcome::Handled => {}
                        RemoteRoomOutcome::Fallback => {
                            run_recording_session(&state, &room, &resolution, &control, &mut stop_rx).await;
                        }
                    }
                } else {
                    run_recording_session(&state, &room, &resolution, &control, &mut stop_rx).await;
                }
            }
            Err(e) if matches!(&e, ResolveError::PasswordRoom(_) | ResolveError::PaidRoom(_) | ResolveError::RoomFull(_)) => {
                let retry = prev_retry.saturating_add(1);
                let delay = settings.poll_interval_secs.max(30) + jitter(settings.poll_interval_secs.max(30));
                let now = Utc::now().timestamp();
                let msg = e.to_string();
                let code = e.code().to_string();
                let special_title = match &e {
                    ResolveError::PasswordRoom(_) => "开播-密码",
                    ResolveError::PaidRoom(_) => "开播-付费",
                    ResolveError::RoomFull(_) => "开播-人满",
                    _ => "开播",
                };
                tracing::warn!(room_id, platform = %room.platform, code = %code, error = %msg, retry, "特殊状态直播间，暂不录制并继续检测");
                append_room_log(&state.paths.room_log(room_id), &format!("开播状态[{code}]：{msg}"));
                state.set_runtime(room_id, |rt| {
                    let special_status = match &e {
                        ResolveError::PasswordRoom(_) => RoomPhase::PasswordRoom.as_str(),
                        ResolveError::PaidRoom(_) => RoomPhase::PaidRoom.as_str(),
                        ResolveError::RoomFull(_) => RoomPhase::RoomFull.as_str(),
                        _ => RoomPhase::Error.as_str(),
                    };
                    rt.status = special_status.into();
                    rt.is_live = true;
                    rt.last_checked_at = Some(now);
                    rt.last_error = Some(format!("开播状态：{msg}"));
                    rt.error_code = Some(code.clone());
                    rt.next_check_at = if one_shot_disabled { None } else { Some(now + delay as i64) };
                    rt.retry_count = retry;
                    rt.recording_id = None;
                    rt.recording_started_at = None;
                    rt.quality_label = None;
                    rt.notice = Some(if one_shot_disabled { "检测结果；角标保留 30 分钟" } else { special_title }.into());
                    rt.disabled_badge_until = if one_shot_disabled { Some(now + DISABLED_CHECK_TTL_SECS) } else { None };
                }).await;
                if one_shot_disabled {
                    wait_disabled_result(&control, Duration::from_secs(DISABLED_CHECK_TTL_SECS as u64)).await;
                } else {
                    wait_interruptible(&control, &mut stop_rx, Duration::from_secs(delay)).await;
                }
            }
            Err(e) => {
                let retry = prev_retry.saturating_add(1);
                let delay = retry_delay(&e, prev_retry, &settings);
                let now = Utc::now().timestamp();
                let msg = e.to_string();
                let code = e.code().to_string();
                let structural = e.is_structural();
                tracing::warn!(room_id, platform = %room.platform, code = %code, error = %msg, retry, "直播间检测失败");
                append_room_log(&state.paths.room_log(room_id), &format!("检测失败[{code}]：{msg}"));
                state.set_runtime(room_id, |rt| {
                    rt.status = RoomPhase::Error.as_str().into();
                    rt.is_live = false;
                    rt.last_checked_at = Some(now);
                    rt.last_error = Some(msg.clone());
                    rt.error_code = Some(code.clone());
                    rt.next_check_at = if one_shot_disabled { None } else { Some(now + delay as i64) };
                    rt.retry_count = retry;
                    rt.recording_id = None;
                    rt.recording_started_at = None;
                    rt.notice = if one_shot_disabled {
                        Some("检测失败；角标保留 30 分钟".into())
                    } else if structural {
                        Some("需要处理后再试（检查链接、Cookie 或登录配置）".into())
                    } else {
                        None
                    };
                    rt.disabled_badge_until = if one_shot_disabled { Some(now + DISABLED_CHECK_TTL_SECS) } else { None };
                }).await;
                if one_shot_disabled {
                    wait_disabled_result(&control, Duration::from_secs(DISABLED_CHECK_TTL_SECS as u64)).await;
                } else {
                    wait_interruptible(&control, &mut stop_rx, Duration::from_secs(delay)).await;
                }
            }
        }
    }
    state.runtime.write().await.remove(&room_id);
    tracing::debug!(room_id, "直播间工作器已退出");
}

fn retry_delay(err: &ResolveError, retry: u32, settings: &Settings) -> u64 {
    let base = settings.reconnect_base_secs.max(1);
    let max = settings.reconnect_max_secs.max(base);
    let exp = base.saturating_mul(1u64 << retry.min(8)).min(max);
    let delay = match err {
        ResolveError::AuthRequired(_) | ResolveError::RiskControlled(_) | ResolveError::SignerFailed(_) | ResolveError::UpstreamChanged(_) => {
            max.max(settings.poll_interval_secs).min(300)
        }
        ResolveError::PasswordRoom(_) | ResolveError::PaidRoom(_) | ResolveError::RoomFull(_) => settings.poll_interval_secs.max(30),
        ResolveError::InvalidInput(_) | ResolveError::NotFound(_) | ResolveError::Unsupported(_) => settings.poll_interval_secs.max(60),
        _ => exp,
    };
    delay + jitter(delay)
}

pub(crate) async fn run_recording_session(
    state: &Arc<AppState>,
    room: &Room,
    resolution: &RoomResolution,
    control: &Arc<RoomControl>,
    stop_rx: &mut watch::Receiver<bool>,
) {
    let Some(stream) = resolution.stream.clone() else { return };
    let settings = state.settings.read().await.clone();
    let credentials = state.credentials.read().await.clone();
    let stream_proxy_url = if settings.platform_proxy_streams
        && settings.platform_proxy_platforms.contains(&room.platform)
    {
        credentials.platform_proxy_url.clone().filter(|s| !s.trim().is_empty())
    } else {
        None
    };
    let active_root = state.active_recordings_dir().await;
    let mut session_paths = state.paths.clone();
    session_paths.recordings_dir = active_root.clone();
    let recording_id = uuid::Uuid::new_v4().to_string();
    let now = Utc::now().timestamp();
    let dt: DateTime<Local> = DateTime::from_timestamp(now, 0).map(|d| d.with_timezone(&Local)).unwrap_or_else(Local::now);
    let anchor = if !resolution.anchor_name.trim().is_empty() {
        resolution.anchor_name.trim().to_string()
    } else if !room.anchor_name.trim().is_empty() {
        room.anchor_name.clone()
    } else {
        format!("{}直播间{}", room.platform.display_name(), room.room_key)
    };
    let title = if !resolution.title.trim().is_empty() { resolution.title.clone() } else { room.title.clone() };
    // Archive layout: /<platform>/<anchor>/<YYYY-MM-DD>/<anchor>_<date>_<time>_<NNN>.ts|mp4
    // The platform folder uses the display name (e.g. SOOP, B站, 抖音, PandaTV). Alias is only an
    // optional display preference; folder/file naming follows the anchor name.
    let platform_folder = sanitize_component(room.platform.display_name(), 24);
    let anchor_folder = sanitize_component(&anchor, 40);
    let date_folder = dt.format("%Y-%m-%d").to_string();
    let archive_dir = active_root
        .join(platform_folder)
        .join(anchor_folder)
        .join(date_folder);
    if let Err(e) = fs::create_dir_all(&archive_dir) {
        tracing::error!(room_id = room.id, error = %e, dir = %archive_dir.display(), "创建归档目录失败");
        return;
    }
    let file_prefix = crate::recorder::make_session_file_prefix(&anchor, now, &archive_dir);
    let progress = Arc::new(AtomicU64::new(0));
    state.progress.lock().unwrap_or_else(|e| e.into_inner()).insert(recording_id.clone(), progress.clone());
    let translated_title = {
        let rooms = state.rooms.read().await;
        match rooms.iter().find(|r| r.id == room.id) {
            Some(cur)
                if settings.translate_enabled
                    && settings.translate_platforms.contains(&room.platform)
                    && cur.media.title_translated_source.trim() == title.trim() =>
            {
                cur.media.title_translated.trim().to_string()
            }
            _ => String::new(),
        }
    };
    let recording = Recording {
        id: recording_id.clone(),
        room_id: room.id,
        platform: room.platform,
        anchor_name: anchor.clone(),
        title: title.clone(),
        title_translated: translated_title,
        file_prefix: file_prefix.clone(),
        quality: room.quality,
        started_at: now,
        ended_at: None,
        duration_sec: 0.0,
        size_bytes: 0,
        status: RecordingStatus::Starting,
        error: None,
        files: Vec::new(),
        // Direct output: there is no per-session working directory; keep legacy field empty.
        work_dir: String::new(),
        archive_dir: archive_dir.display().to_string(),
        kept_raw: false,
        root_dir: active_root.display().to_string(),
        source: RecordingSource::Local,
        remote_hosts: Vec::new(),
        remote_session_id: String::new(),
        incomplete: false,
        missing_segments: Vec::new(),
    };
    {
        let mut recs = state.recordings.write().await;
        recs.push(recording.clone());
    }
    state.save_recordings().await;
    state.set_runtime(room.id, |rt| {
        rt.status = RoomPhase::Recording.as_str().into();
        rt.stopping = false;
        rt.is_live = true;
        rt.last_checked_at = Some(now);
        rt.last_error = None;
        rt.error_code = None;
        rt.recording_id = Some(recording_id.clone());
        rt.recording_started_at = Some(now);
        rt.current_file = None;
        rt.next_check_at = None;
        rt.retry_count = 0;
        rt.quality_label = Some(stream.quality_label.clone());
        rt.notice = resolution.notice.clone();
        rt.disabled_badge_until = None;
    }).await;
    append_room_log(
        &state.paths.room_log(room.id),
        &format!("准备录制：主播={anchor} 标题={title} 清晰度={} 会话={recording_id}", stream.quality_label),
    );
    let request = SessionRequest {
        paths: &session_paths,
        room_id: room.id,
        platform: room.platform,
        stream: stream.clone(),
        quality: room.quality,
        settings: settings.clone(),
        output_dir: archive_dir.clone(),
        file_prefix: file_prefix.clone(),
        log_file: state.paths.room_log(room.id),
        progress: progress.clone(),
        threshold_bytes: state.disk_threshold_bytes.clone(),
        segment_override_secs: None,
        stream_proxy_url,
    };
    let outcome = match record_session(request, stop_rx.clone()).await {
        Ok(o) => o,
        Err(e) => {
            let msg = e.to_string();
            tracing::error!(room_id = room.id, error = %msg, "启动录制失败");
            state.progress.lock().unwrap_or_else(|e| e.into_inner()).remove(&recording_id);
            let mut recs = state.recordings.write().await;
            recs.retain(|r| r.id != recording_id);
            drop(recs);
            state.save_recordings().await;
            cleanup_session_outputs(&archive_dir, &file_prefix);
            state.set_runtime(room.id, |rt| {
                rt.status = RoomPhase::Error.as_str().into();
                rt.stopping = false;
                rt.is_live = false;
                rt.last_error = Some(msg.clone());
                rt.error_code = Some("ffmpeg_failed".into());
                rt.recording_id = None;
                rt.recording_started_at = None;
                rt.next_check_at = Some(Utc::now().timestamp() + settings.reconnect_base_secs as i64);
            }).await;
            return;
        }
    };
    if !state.shutting_down.load(Ordering::SeqCst) {
        state.set_runtime(room.id, |rt| {
            rt.stopping = true;
            rt.status = "stopping".into();
            rt.is_live = false;
            rt.notice = Some("正在停止录制并收尾".into());
        }).await;
    }

    // Unconfirmed with no data: drop the attempt from history and surface the error.
    if !outcome.confirmed && outcome.size_bytes == 0 {
        let msg = outcome.error.clone().unwrap_or_else(|| "FFmpeg 未能开始录制".to_string());
        tracing::warn!(room_id = room.id, error = %msg, "录制未能开始");
        append_room_log(&state.paths.room_log(room.id), &format!("录制未能开始：{msg}"));
        state.progress.lock().unwrap_or_else(|e| e.into_inner()).remove(&recording_id);
        {
            let mut recs = state.recordings.write().await;
            recs.retain(|r| r.id != recording_id);
        }
        state.save_recordings().await;
        cleanup_session_outputs(&archive_dir, &file_prefix);
        state.set_runtime(room.id, |rt| {
            rt.status = RoomPhase::Error.as_str().into();
            rt.stopping = false;
            rt.last_error = Some(msg.clone());
            rt.error_code = Some("ffmpeg_failed".into());
            rt.recording_id = None;
            rt.recording_started_at = None;
            rt.current_file = None;
            rt.next_check_at = Some(Utc::now().timestamp() + settings.reconnect_base_secs as i64);
        }).await;
        let delay = settings.reconnect_base_secs + jitter(settings.reconnect_base_secs);
        wait_interruptible(control, &mut stop_rx.clone(), Duration::from_secs(delay)).await;
        return;
    }

    // Update status to recording once confirmed.
    if outcome.confirmed {
        let mut recs = state.recordings.write().await;
        if let Some(r) = recs.iter_mut().find(|r| r.id == recording_id) {
            r.status = RecordingStatus::Recording;
        }
        drop(recs);
        state.save_recordings().await;
    }

    // Per-segment conversion already happened beside the live TS files while FFmpeg was recording
    // (and the final segment was converted when FFmpeg exited). Merge the produced files into the
    // recording metadata now; there is no second end-of-session re-encode/remux pass.
    let base_status = if outcome.forced_kill || !outcome.confirmed {
        RecordingStatus::Interrupted
    } else {
        match outcome.reason {
            StopReason::Natural => {
                if outcome.exit_code == Some(0) { RecordingStatus::Completed } else { RecordingStatus::Interrupted }
            }
            StopReason::Stopped | StopReason::StorageLow => RecordingStatus::Completed,
            StopReason::StallDetected | StopReason::StartupTimeout => RecordingStatus::Interrupted,
        }
    };
    let mut rec = {
        let recs = state.recordings.read().await;
        recs.iter().find(|r| r.id == recording_id).cloned()
    };
    let Some(mut rec) = rec.take() else {
        state.progress.lock().unwrap_or_else(|e| e.into_inner()).remove(&recording_id);
        state.set_runtime(room.id, |rt| {
            rt.stopping = false;
            rt.recording_id = None;
            rt.recording_started_at = None;
        }).await;
        return;
    };
    rec.files = outcome.files.clone();
    rec.files.sort_by_key(|f| f.part);
    rec.kept_raw = rec.files.iter().any(|f| f.raw_path.is_some());
    rec.size_bytes = rec.files.iter().map(|f| f.size_bytes).sum();
    rec.duration_sec = rec.files.iter().map(|f| f.duration_sec).sum();
    rec.ended_at = Some(Utc::now().timestamp());
    if rec.files.is_empty() {
        rec.status = RecordingStatus::Failed;
        rec.error = Some(outcome.error.clone().unwrap_or_else(|| "未生成有效的分段文件".to_string()));
    } else if outcome.conversion_errors.is_empty() && !outcome.forced_kill {
        rec.status = base_status;
        rec.error = None;
    } else if outcome.conversion_errors.is_empty() {
        rec.status = RecordingStatus::Interrupted;
        rec.error = Some(outcome.error.clone().unwrap_or_else(|| "FFmpeg 被强制终止".to_string()));
    } else {
        rec.status = RecordingStatus::Interrupted;
        let suffix = outcome.error.as_deref().map(|e| format!("；{e}")).unwrap_or_default();
        rec.error = Some(format!("{}{}", outcome.conversion_errors.join("；"), suffix));
    }
    append_room_log(
        &state.paths.room_log(room.id),
        &format!(
            "会话结束：status={} files={} size={} duration={:.1}s error={}",
            rec.status.as_str(),
            rec.files.len(),
            rec.size_bytes,
            rec.duration_sec,
            rec.error.as_deref().unwrap_or("-")
        ),
    );
    {
        let mut recs = state.recordings.write().await;
        if let Some(slot) = recs.iter_mut().find(|r| r.id == recording_id) {
            *slot = rec.clone();
        }
    }
    state.save_recordings().await;
    state.progress.lock().unwrap_or_else(|e| e.into_inner()).remove(&recording_id);

    let now2 = Utc::now().timestamp();
    let final_path = rec.files.first().map(|f| if !f.mp4_path.is_empty() { f.mp4_path.clone() } else { f.raw_path.clone().unwrap_or_default() });
    let paused = state.paused.load(Ordering::SeqCst);
    let current_room = { state.rooms.read().await.iter().find(|r| r.id == room.id).cloned() };
    let disabled = current_room.as_ref().map(|r| !r.enabled).unwrap_or(true);
    let storage_low = outcome.reason == StopReason::StorageLow
        || state.disk_threshold_bytes.load(Ordering::Relaxed) > available_bytes(&active_root);
    let rec_error = rec.error.clone();
    state.set_runtime(room.id, |rt| {
        apply_local_session_final_runtime(
            rt,
            now2,
            final_path,
            paused,
            disabled,
            storage_low,
            rec.status,
            rec_error,
            outcome.reason,
        );
    }).await;

    // Brief pause before re-checking/reconnecting, except for explicit stop/pause/disable.
    let delay = match outcome.reason {
        StopReason::Stopped => 1,
        StopReason::StorageLow => 5,
        _ => settings.reconnect_base_secs + jitter(settings.reconnect_base_secs.max(1)),
    };
    wait_interruptible(control, &mut stop_rx.clone(), Duration::from_secs(delay)).await;
}

/// Commit the terminal runtime state of a local capture session.
///
/// `stopping` means "the recording is still being finalized", so it must be cleared
/// on every exit from this function. In particular a normal broadcaster-ended session
/// (`Natural` + exit code 0 + `Completed`) is not still stopping: the worker must be
/// free to re-check the platform immediately and publish `offline` when it reports
/// the room as not live.
fn apply_local_session_final_runtime(
    rt: &mut RoomRuntime,
    now: i64,
    final_path: Option<String>,
    paused: bool,
    disabled: bool,
    storage_low: bool,
    rec_status: RecordingStatus,
    rec_error: Option<String>,
    reason: StopReason,
) {
    rt.recording_id = None;
    rt.recording_started_at = None;
    rt.last_checked_at = Some(now);
    rt.next_check_at = None;
    rt.disabled_badge_until = None;
    rt.current_file = final_path;
    rt.last_error = None;
    rt.error_code = None;
    rt.stopping = false;
    if paused || disabled {
        rt.status = RoomPhase::Disabled.as_str().into();
        rt.is_live = false;
        rt.notice = if paused { Some("录制引擎已停止，请在概览页启动引擎".into()) } else { Some("已暂停该直播间的值守".into()) };
    } else if storage_low {
        rt.status = RoomPhase::StorageLow.as_str().into();
        rt.last_error = Some("磁盘剩余空间低于保护阈值，已停止录制并等待空间恢复".into());
        rt.error_code = Some("disk_low".into());
        rt.notice = Some("磁盘保护已触发".into());
    } else if rec_status == RecordingStatus::Failed {
        rt.status = RoomPhase::Error.as_str().into();
        rt.is_live = false;
        rt.last_error = rec_error.clone().or_else(|| Some("录制收尾失败".into()));
        rt.error_code = Some("recording_failed".into());
        rt.retry_count = rt.retry_count.saturating_add(1);
    } else if reason == StopReason::Stopped {
        rt.status = RoomPhase::Live.as_str().into();
        rt.is_live = true;
        rt.notice = Some("录制已停止；本次开播不再自动录制".into());
    } else if rec_status == RecordingStatus::Interrupted || reason == StopReason::StallDetected {
        rt.status = RoomPhase::Reconnecting.as_str().into();
        rt.is_live = true;
        rt.last_error = rec_error.clone();
        rt.error_code = Some("recording_interrupted".into());
        rt.retry_count = rt.retry_count.saturating_add(1);
        rt.notice = Some("录制中断，已保留可恢复片段，准备重连".into());
    } else {
        rt.status = RoomPhase::Live.as_str().into();
        rt.is_live = true;
        rt.notice = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_one_shot_badge_expires_after_thirty_minutes() {
        assert_eq!(DISABLED_CHECK_TTL_SECS, 1800);
        let now = 1_000_000;
        let mut rt = RoomRuntime {
            status: "live".into(),
            is_live: true,
            last_checked_at: Some(now - 60),
            disabled_badge_until: Some(now + 1740),
            notice: Some("已开播未录制".into()),
            ..Default::default()
        };
        normalize_disabled_runtime(false, &mut rt, now);
        assert_eq!(rt.status, "live", "unexpired disabled detection badge must remain visible");
        assert!(rt.is_live);
        normalize_disabled_runtime(false, &mut rt, now + 1740);
        assert_eq!(rt.status, "disabled", "expired disabled badge must become 已暂停");
        assert!(!rt.is_live);
        assert!(rt.disabled_badge_until.is_none());
        assert_eq!(rt.notice.as_deref(), Some("已暂停该直播间的值守"));
    }

    #[test]
    fn disabled_offline_badge_expires_but_enabled_room_is_not_reset() {
        let now = 2_000_000;
        let mut offline = RoomRuntime {
            status: "offline".into(),
            last_checked_at: Some(now),
            disabled_badge_until: Some(now + DISABLED_CHECK_TTL_SECS),
            notice: Some("未开播".into()),
            ..Default::default()
        };
        normalize_disabled_runtime(false, &mut offline, now + DISABLED_CHECK_TTL_SECS - 1);
        assert_eq!(offline.status, "offline");
        normalize_disabled_runtime(false, &mut offline, now + DISABLED_CHECK_TTL_SECS);
        assert_eq!(offline.status, "disabled");

        let mut enabled_live = RoomRuntime {
            status: "live".into(),
            is_live: true,
            disabled_badge_until: Some(now),
            ..Default::default()
        };
        normalize_disabled_runtime(true, &mut enabled_live, now + 1);
        assert_eq!(enabled_live.status, "live", "enabled rooms keep normal live status");
    }

    #[test]
    fn natural_completed_session_clears_stopping_before_offline_recheck() {
        let mut rt = RoomRuntime {
            status: "stopping".into(),
            stopping: true,
            recording_id: Some("rec-1".into()),
            recording_started_at: Some(100),
            is_live: false,
            ..Default::default()
        };
        // Normal broadcaster-ended broadcast: FFmpeg exits naturally with code 0 and
        // finalization succeeds, so the recording is Completed.
        apply_local_session_final_runtime(
            &mut rt,
            200,
            Some("/recordings/live.mp4".into()),
            false,
            false,
            false,
            RecordingStatus::Completed,
            None,
            StopReason::Natural,
        );
        assert_eq!(rt.status, "live");
        assert!(rt.is_live);
        assert!(!rt.stopping, "a finalized natural end must not leave the room stuck in stopping");
        assert!(rt.recording_id.is_none());
        assert!(rt.recording_started_at.is_none());
        assert_eq!(rt.current_file.as_deref(), Some("/recordings/live.mp4"));

        // The following platform refresh publishes offline; no stale flag overrides it.
        rt.status = RoomPhase::Offline.as_str().into();
        rt.is_live = false;
        rt.notice = None;
        assert_eq!(rt.status, "offline");
        assert!(!rt.stopping);
    }

    #[test]
    fn terminal_session_outcomes_never_retain_stopping() {
        let cases = [
            // paused, disabled, storage_low, rec_status, reason
            (true, false, false, RecordingStatus::Completed, StopReason::Stopped),
            (false, true, false, RecordingStatus::Completed, StopReason::Stopped),
            (false, false, true, RecordingStatus::Completed, StopReason::StorageLow),
            (false, false, false, RecordingStatus::Failed, StopReason::Natural),
            (false, false, false, RecordingStatus::Completed, StopReason::Stopped),
            (false, false, false, RecordingStatus::Interrupted, StopReason::StallDetected),
            (false, false, false, RecordingStatus::Completed, StopReason::Natural),
        ];
        for (paused, disabled, storage_low, status, reason) in cases {
            let mut rt = RoomRuntime { status: "stopping".into(), stopping: true, ..Default::default() };
            apply_local_session_final_runtime(
                &mut rt, 1, None, paused, disabled, storage_low, status, None, reason,
            );
            assert!(!rt.stopping, "stopping retained for status={status:?} reason={reason:?}");
        }
    }

    #[test]
    fn detection_defaults_and_validation_are_global() {
        let defaults = Settings::default();
        assert_eq!(defaults.poll_interval_secs, 300);
        assert_eq!(defaults.detection_concurrency, 3);
        validate_settings(&defaults).unwrap();
        for valid in [1, 3, 100] {
            let mut s = defaults.clone();
            s.detection_concurrency = valid;
            validate_settings(&s).unwrap();
        }
        for invalid in [0, 101, u64::MAX] {
            let mut s = defaults.clone();
            s.detection_concurrency = invalid;
            assert!(validate_settings(&s).is_err(), "detection_concurrency={invalid} must be rejected");
        }
    }
}
