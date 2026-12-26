//! Shared domain models and API-facing types for 直播录传 (liverecsync).

use serde::{Deserialize, Serialize};

pub const APP_NAME: &str = "liverecsync";
/// Application version shown to users, sourced from the Cargo package version.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Remote Agent is versioned and released independently from the NAS app.
pub const AGENT_VERSION: &str = "1.3.1";

/// How a live room is recorded: locally by this app, or dispatched to remote hosts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RecordMode {
    #[default]
    Local,
    Remote,
}

/// Origin of a finalized recording session/file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RecordingSource {
    #[default]
    Local,
    Remote,
}

/// Supported live platforms for the first release.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Bilibili,
    Douyin,
    Soop,
    Pandatv,
}

impl Platform {
    pub fn as_str(self) -> &'static str {
        match self {
            Platform::Bilibili => "bilibili",
            Platform::Douyin => "douyin",
            Platform::Soop => "soop",
            Platform::Pandatv => "pandatv",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Platform::Bilibili => "B站",
            Platform::Douyin => "抖音",
            Platform::Soop => "SOOP",
            Platform::Pandatv => "PandaTV",
        }
    }

    pub fn from_id(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "bilibili" | "b站" => Some(Platform::Bilibili),
            "douyin" | "抖音" => Some(Platform::Douyin),
            "soop" | "sooplive" => Some(Platform::Soop),
            "pandatv" | "pandalive" | "panda" => Some(Platform::Pandatv),
            _ => None,
        }
    }

    pub fn all() -> [Platform; 4] {
        [Platform::Bilibili, Platform::Douyin, Platform::Soop, Platform::Pandatv]
    }
}

impl std::fmt::Display for Platform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Requested capture quality. Platforms that expose only one public stream ignore it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    #[default]
    Origin,
    Bluray,
    Ultra,
    Hd,
    Sd,
    Smooth,
}

impl Quality {
    pub fn label(self) -> &'static str {
        match self {
            Quality::Origin => "原画",
            Quality::Bluray => "蓝光",
            Quality::Ultra => "超清",
            Quality::Hd => "高清",
            Quality::Sd => "标清",
            Quality::Smooth => "流畅",
        }
    }
}

/// A configured live room, persisted to disk.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Room {
    pub id: u64,
    pub platform: Platform,
    pub input_url: String,
    pub room_key: String,
    #[serde(default)]
    pub alias: String,
    #[serde(default = "default_quality")]
    pub quality: Quality,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub auto_record: bool,
    #[serde(default)]
    pub anchor_name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub cover_url: String,
    /// Locally cached cover extraction schedule and translated-title cache metadata.
    #[serde(default)]
    pub media: RoomMedia,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Persisted media metadata for a room: cover frame cache/schedule and translated title.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RoomMedia {
    /// Recording route chosen when the room is added; immutable afterwards.
    #[serde(default)]
    pub record_mode: RecordMode,
    /// Unix timestamp when the last extracted frame was stored; 0 means no local extracted cover.
    pub cover_cached_at: i64,
    /// Start of the currently-scheduled live cover cycle; 0 when no live cycle is tracked.
    pub cover_live_started_at: i64,
    /// Next due timestamp for cover extraction; 0 when not scheduled.
    pub cover_next_extract_at: i64,
    pub cover_failures: u32,
    /// Chinese translation of the raw `Room.title`; valid only when `title_translated_source`
    /// equals the current raw title.
    pub title_translated: String,
    pub title_translated_source: String,
    pub title_translated_at: i64,
    pub title_translate_attempt_source: String,
    pub title_translate_attempt_at: i64,
    pub title_translate_error: String,
}

fn default_quality() -> Quality {
    Quality::Origin
}
fn default_true() -> bool {
    true
}

/// Runtime room phase. Not persisted as an authoritative value.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RoomPhase {
    #[default]
    Pending,
    Disabled,
    Offline,
    Live,
    Resolving,
    Recording,
    Reconnecting,
    StorageLow,
    Error,
    PasswordRoom,
    PaidRoom,
    RoomFull,
}

impl RoomPhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            RoomPhase::Pending => "pending",
            RoomPhase::Disabled => "disabled",
            RoomPhase::Offline => "offline",
            RoomPhase::Live => "live",
            RoomPhase::Resolving => "resolving",
            RoomPhase::Recording => "recording",
            RoomPhase::Reconnecting => "reconnecting",
            RoomPhase::StorageLow => "storage_low",
            RoomPhase::Error => "error",
            RoomPhase::PasswordRoom => "password",
            RoomPhase::PaidRoom => "paid",
            RoomPhase::RoomFull => "room_full",
        }
    }
}

/// Runtime state for one room, kept in memory by the engine.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RoomRuntime {
    pub status: String,
    /// Add-time recording mode copied from Room.media for API display.
    #[serde(default)]
    pub record_mode: RecordMode,
    pub is_live: bool,
    pub last_checked_at: Option<i64>,
    pub last_error: Option<String>,
    pub error_code: Option<String>,
    pub recording_id: Option<String>,
    pub recording_started_at: Option<i64>,
    pub current_file: Option<String>,
    pub next_check_at: Option<i64>,
    pub retry_count: u32,
    pub quality_label: Option<String>,
    pub notice: Option<String>,
    /// Effective cover served to the UI: `extracted` local frame, `platform` fallback, or `none`.
    #[serde(default)]
    pub cover_source: String,
    #[serde(default)]
    pub cover_display_url: String,
    #[serde(default)]
    pub cover_updated_at: Option<i64>,
    #[serde(default)]
    pub cover_next_extract_at: Option<i64>,
    /// Title chosen for display (translated only when translation is active for the platform).
    #[serde(default)]
    pub title_display: String,
    #[serde(default)]
    pub title_translated: String,
    #[serde(default)]
    pub title_translating: bool,
    #[serde(default)]
    pub title_translate_error: Option<String>,
    /// Unix timestamp (seconds) until which a one-shot detection result for a disabled room
    /// remains visible as its badge (`未开播` / `已开播未录制` / `异常`). Once it expires while
    /// the room is still disabled, the effective status reverts to `disabled` (`已暂停`).
    #[serde(default)]
    pub disabled_badge_until: Option<i64>,
    /// Remote recording presentation fields (empty/false for local rooms).
    #[serde(default)]
    pub remote_host_id: Option<String>,
    #[serde(default)]
    pub remote_host_name: Option<String>,
    #[serde(default)]
    pub local_fallback_active: bool,
    #[serde(default)]
    pub remote_session_id: Option<String>,
    #[serde(default)]
    pub remote_phase: Option<String>,
    #[serde(default)]
    pub remote_pending_segments: u32,
    #[serde(default)]
    pub remote_queued_seconds: f64,
    #[serde(default)]
    pub remote_error: Option<String>,
    #[serde(default)]
    pub stopping: bool,
}

/// API view of a room: persisted fields + live runtime state.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoomView {
    #[serde(flatten)]
    pub room: Room,
    #[serde(flatten)]
    pub runtime: RoomRuntime,
}

/// A finalized or in-progress media file belonging to a recording session.
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct RecordingFile {
    /// Absolute path of the playable MP4, when remuxing succeeded.
    #[serde(default)]
    pub mp4_path: String,
    /// Absolute path of the preserved raw TS, when kept.
    #[serde(default)]
    pub raw_path: Option<String>,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default)]
    pub duration_sec: f64,
    #[serde(default)]
    pub part: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingStatus {
    Starting,
    Recording,
    Finalizing,
    Completed,
    Interrupted,
    Failed,
}

impl RecordingStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            RecordingStatus::Starting => "starting",
            RecordingStatus::Recording => "recording",
            RecordingStatus::Finalizing => "finalizing",
            RecordingStatus::Completed => "completed",
            RecordingStatus::Interrupted => "interrupted",
            RecordingStatus::Failed => "failed",
        }
    }
}

/// One continuous capture run of a room. Reconnects after an interruption create a new session.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Recording {
    pub id: String,
    pub room_id: u64,
    pub platform: Platform,
    pub anchor_name: String,
    pub title: String,
    /// Chinese title captured when translation was active at recording start.
    #[serde(default)]
    pub title_translated: String,
    /// Direct-output session stem (`<anchor>_<date>_<time>`) chosen when recording started.
    /// Empty for legacy 0.3.0 and earlier sessions that staged TS files under `.work`.
    #[serde(default)]
    pub file_prefix: String,
    #[serde(default)]
    pub quality: Quality,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    #[serde(default)]
    pub duration_sec: f64,
    #[serde(default)]
    pub size_bytes: u64,
    pub status: RecordingStatus,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub files: Vec<RecordingFile>,
    /// Working directory for raw TS segments, removed once finalized and no longer needed.
    #[serde(default)]
    pub work_dir: String,
    #[serde(default)]
    pub archive_dir: String,
    #[serde(default)]
    pub kept_raw: bool,
    /// Recording root active when this session was created. Empty for records written by 0.1.0
    /// (which always used the default app-share recordings directory).
    #[serde(default)]
    pub root_dir: String,
    #[serde(default)]
    pub source: RecordingSource,
    #[serde(default)]
    pub remote_hosts: Vec<String>,
    #[serde(default)]
    pub remote_session_id: String,
    /// True when a remote recording was finalized with permanently missing segments.
    #[serde(default)]
    pub incomplete: bool,
    #[serde(default)]
    pub missing_segments: Vec<u32>,
}

/// Non-secret user settings. Secrets live in the encrypted secret store.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Segment length in minutes. 0 disables segmentation (single TS then single MP4).
    pub segment_minutes: u64,
    /// Keep original TS files after a successful MP4 remux and validation.
    pub keep_ts: bool,
    pub default_quality: Quality,
    /// Stop recording gracefully when free space on the recording volume drops below this value.
    pub min_free_gb: f64,
    /// Global interval between checks for rooms that are offline or idle (all platforms).
    pub poll_interval_secs: u64,
    /// Global maximum number of simultaneous live-room detections (all platforms).
    /// Shared by periodic checks, manual "check now" requests and remote rechecks.
    #[serde(default = "default_detection_concurrency")]
    pub detection_concurrency: u64,
    /// If the current recording file does not grow for this many seconds, restart FFmpeg.
    pub stall_timeout_secs: u64,
    /// Reconnect backoff base and cap, in seconds.
    pub reconnect_base_secs: u64,
    pub reconnect_max_secs: u64,
    /// Maximum seconds to wait for FFmpeg to finalize after SIGINT before SIGKILL.
    pub stop_grace_secs: u64,
    /// Extra poll interval for rooms while they are actively recording (used only for light checks).
    pub recording_check_secs: u64,
    /// Optional user-authorized custom recording directory. `None` means the FNOS app shared directory.
    #[serde(default)]
    pub recording_dir: Option<String>,
    /// Every root ever selected for this installation, used for browsing/deleting recordings made
    /// before the directory was changed. The default app-share root is always implicit.
    #[serde(default)]
    pub known_recording_dirs: Vec<String>,
    /// Platforms whose API metadata requests go through the dedicated platform-request proxy.
    #[serde(default = "default_proxy_platforms")]
    pub platform_proxy_platforms: Vec<Platform>,
    /// Opt-in: also route FFmpeg media streams for those selected platforms through the same proxy.
    /// Default false keeps streams direct from the CDN regardless of platform API proxying.
    #[serde(default)]
    pub platform_proxy_streams: bool,
    /// Minutes between periodic cover frames while a room stays live (first frame is ~1 minute).
    #[serde(default = "default_cover_refresh_minutes")]
    pub cover_refresh_minutes: u64,
    /// Enable translating live room titles through an OpenAI-compatible service.
    #[serde(default)]
    pub translate_enabled: bool,
    /// Only titles of these platforms are translated when translation is enabled.
    #[serde(default = "default_translate_platforms")]
    pub translate_platforms: Vec<Platform>,
    /// OpenAI-compatible base URL, e.g. `http://127.0.0.1:8080/v1`.
    #[serde(default = "default_translate_base_url")]
    pub translate_base_url: String,
    #[serde(default = "default_translate_model")]
    pub translate_model: String,
    #[serde(default = "default_translate_timeout_secs")]
    pub translate_timeout_secs: u64,
    /// OpenAI-compatible protocol: `chat_completions` (widely supported) or `responses`.
    #[serde(default = "default_translate_api_mode")]
    pub translate_api_mode: String,
    /// How the API key is sent: bearer / api-key / x-api-key / none.
    #[serde(default = "default_translate_auth_mode")]
    pub translate_auth_mode: String,
    /// Optional sampling temperature (0–2). `None` omits the field for strict cloud models.
    #[serde(default)]
    pub translate_temperature: Option<f64>,
    /// Optional output token budget; 0 omits it so the provider default applies (reasoning-model friendly).
    #[serde(default)]
    pub translate_max_tokens: u64,
    /// Route translation requests through the saved platform-request proxy client.
    #[serde(default)]
    pub translate_use_proxy: bool,
    /// Optional JSON object of extra, non-secret HTTP headers.
    #[serde(default)]
    pub translate_extra_headers: String,
    /// Optional JSON object merged into the request body for provider-specific parameters.
    #[serde(default)]
    pub translate_extra_body: String,
    #[serde(default = "default_remote_segment_minutes")]
    pub remote_segment_minutes: u64,
    /// Feature-level gate: remote hosts UI and scheduling stay off until the user has read
    /// and confirmed the onboarding notice. Existing persisted configs default to off.
    #[serde(default)]
    pub remote_feature_enabled: bool,
    #[serde(default = "default_remote_merge_minutes")]
    pub remote_merge_minutes: u64,
    #[serde(default = "default_remote_heartbeat_secs")]
    pub remote_heartbeat_secs: u64,
    #[serde(default = "default_remote_offline_failures")]
    pub remote_offline_failures: u32,
    #[serde(default = "default_remote_fallback_after_secs")]
    pub remote_fallback_after_secs: u64,
    #[serde(default = "default_remote_max_recordings")]
    pub remote_default_max_recordings: u32,
    #[serde(default = "default_remote_min_free_gb")]
    pub remote_default_min_free_gb: f64,
    #[serde(default = "default_remote_brutal_mbps")]
    pub remote_default_brutal_mbps: u64,
    #[serde(default = "default_remote_listen_port")]
    pub remote_default_listen_port: u16,
    #[serde(default = "default_remote_hop_start")]
    pub remote_default_hop_start: u16,
    #[serde(default = "default_remote_hop_end")]
    pub remote_default_hop_end: u16,
    #[serde(default = "default_remote_hop_interval_secs")]
    pub remote_default_hop_interval_secs: u64,
    #[serde(default = "default_log_rotation")]
    pub log_rotation: String,
    #[serde(default = "default_log_max_bytes_mb")]
    pub log_max_bytes_mb: u64,
    #[serde(default = "default_log_max_days")]
    pub log_max_days: u64,
    #[serde(default = "default_log_keep_files")]
    pub log_keep_files: usize,
}

fn default_proxy_platforms() -> Vec<Platform> {
    vec![Platform::Soop, Platform::Pandatv]
}

fn default_detection_concurrency() -> u64 {
    3
}

fn default_translate_platforms() -> Vec<Platform> {
    vec![Platform::Soop, Platform::Pandatv]
}

fn default_cover_refresh_minutes() -> u64 {
    60
}

fn default_translate_base_url() -> String {
    "https://api.openai.com/v1".to_string()
}

fn default_translate_model() -> String {
    "gpt-4o-mini".to_string()
}

fn default_translate_timeout_secs() -> u64 {
    60
}

fn default_translate_api_mode() -> String {
    "chat_completions".to_string()
}

fn default_translate_auth_mode() -> String {
    "bearer".to_string()
}

fn default_remote_segment_minutes() -> u64 { crate::remote::models::DEFAULT_REMOTE_SEGMENT_MINUTES }
fn default_remote_merge_minutes() -> u64 { crate::remote::models::DEFAULT_REMOTE_MERGE_MINUTES }
fn default_remote_heartbeat_secs() -> u64 { crate::remote::models::DEFAULT_REMOTE_HEARTBEAT_SECS }
fn default_remote_offline_failures() -> u32 { crate::remote::models::DEFAULT_REMOTE_OFFLINE_FAILURES }
fn default_remote_fallback_after_secs() -> u64 { crate::remote::models::DEFAULT_REMOTE_FALLBACK_AFTER_SECS }
fn default_remote_max_recordings() -> u32 { crate::remote::models::DEFAULT_REMOTE_MAX_RECORDINGS }
fn default_remote_min_free_gb() -> f64 { crate::remote::models::DEFAULT_REMOTE_MIN_FREE_GB }
fn default_remote_brutal_mbps() -> u64 { crate::remote::models::DEFAULT_REMOTE_BRUTAL_MBPS }
fn default_remote_listen_port() -> u16 { crate::remote::models::DEFAULT_HYSTERIA_LISTEN_PORT }
fn default_remote_hop_start() -> u16 { crate::remote::models::DEFAULT_HOP_START }
fn default_remote_hop_end() -> u16 { crate::remote::models::DEFAULT_HOP_END }
fn default_remote_hop_interval_secs() -> u64 { crate::remote::models::DEFAULT_HOP_INTERVAL_SECS }
fn default_log_rotation() -> String { "size".into() }
fn default_log_max_bytes_mb() -> u64 { 5 }
fn default_log_max_days() -> u64 { 7 }
fn default_log_keep_files() -> usize { 3 }

impl Default for Settings {
    fn default() -> Self {
        Self {
            segment_minutes: 60,
            keep_ts: false,
            default_quality: Quality::Origin,
            min_free_gb: 10.0,
            poll_interval_secs: 300,
            detection_concurrency: default_detection_concurrency(),
            stall_timeout_secs: 45,
            reconnect_base_secs: 2,
            reconnect_max_secs: 60,
            stop_grace_secs: 15,
            recording_check_secs: 20,
            recording_dir: None,
            known_recording_dirs: Vec::new(),
            platform_proxy_platforms: default_proxy_platforms(),
            platform_proxy_streams: false,
            cover_refresh_minutes: default_cover_refresh_minutes(),
            translate_enabled: false,
            translate_platforms: default_translate_platforms(),
            translate_base_url: default_translate_base_url(),
            translate_model: default_translate_model(),
            translate_timeout_secs: default_translate_timeout_secs(),
            translate_api_mode: default_translate_api_mode(),
            translate_auth_mode: default_translate_auth_mode(),
            translate_temperature: None,
            translate_max_tokens: 0,
            translate_use_proxy: false,
            translate_extra_headers: String::new(),
            translate_extra_body: String::new(),
            remote_segment_minutes: default_remote_segment_minutes(),
            remote_feature_enabled: false,
            remote_merge_minutes: default_remote_merge_minutes(),
            remote_heartbeat_secs: default_remote_heartbeat_secs(),
            remote_offline_failures: default_remote_offline_failures(),
            remote_fallback_after_secs: default_remote_fallback_after_secs(),
            remote_default_max_recordings: default_remote_max_recordings(),
            remote_default_min_free_gb: default_remote_min_free_gb(),
            remote_default_brutal_mbps: default_remote_brutal_mbps(),
            remote_default_listen_port: default_remote_listen_port(),
            remote_default_hop_start: default_remote_hop_start(),
            remote_default_hop_end: default_remote_hop_end(),
            remote_default_hop_interval_secs: default_remote_hop_interval_secs(),
            log_rotation: default_log_rotation(),
            log_max_bytes_mb: default_log_max_bytes_mb(),
            log_max_days: default_log_max_days(),
            log_keep_files: default_log_keep_files(),
        }
    }
}

/// Names of encrypted secret fields. Values are never returned by the API in plaintext.
pub const SECRET_FIELDS: [&str; 8] = [
    "douyin_cookie",
    "bilibili_cookie",
    "soop_cookie",
    "pandatv_cookie",
    "soop_username",
    "soop_password",
    "platform_proxy_url",
    "translate_api_key",
];

/// Decrypted credentials used by resolvers and FFmpeg. Never serialize this struct to API responses.
#[derive(Clone, Debug, Default)]
pub struct Credentials {
    pub douyin_cookie: Option<String>,
    pub bilibili_cookie: Option<String>,
    pub soop_cookie: Option<String>,
    pub pandatv_cookie: Option<String>,
    pub soop_username: Option<String>,
    pub soop_password: Option<String>,
    pub platform_proxy_url: Option<String>,
    pub translate_api_key: Option<String>,
}

/// API response for GET /api/settings.
#[derive(Clone, Debug, Serialize)]
pub struct SettingsView {
    pub ok: bool,
    pub values: Settings,
    /// field -> {configured: bool}
    pub secrets: serde_json::Map<String, serde_json::Value>,
    pub cover_cache: CoverCacheInfo,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct CoverCacheInfo {
    pub count: u64,
    pub bytes: u64,
    pub dir: String,
}

/// Overall health summary used by the dashboard.
#[derive(Clone, Debug, Serialize)]
pub struct HealthView {
    pub ok: bool,
    pub version: String,
    pub now: i64,
    pub uptime_s: u64,
    pub engine: EngineHealth,
    pub rooms: RoomStats,
    pub disk: DiskHealth,
    pub recording: Vec<RecordingView>,
    pub history: Vec<RecordingView>,
    pub history_total: usize,
    pub flags: HealthFlags,
    #[serde(default)]
    pub state_revision: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct EngineHealth {
    pub running: bool,
    pub paused: bool,
    pub ffmpeg: FfmpegHealth,
    pub data_dir: String,
    pub recordings_dir: String,
    pub default_recordings_dir: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct FfmpegHealth {
    pub available: bool,
    pub path: String,
    pub version: String,
    pub ffprobe_available: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct RoomStats {
    pub total: usize,
    pub enabled: usize,
    pub live: usize,
    pub recording: usize,
    #[serde(default)]
    pub local_recording: usize,
    #[serde(default)]
    pub remote_recording: usize,
    pub offline: usize,
    pub error: usize,
    #[serde(default)]
    pub stopping: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct DiskHealth {
    pub path: String,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub threshold_bytes: u64,
    pub low: bool,
    pub percent_free: f64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct HealthFlags {
    pub disk_low: bool,
    pub engine_paused: bool,
    pub ffmpeg_missing: bool,
    pub has_errors: bool,
}

/// Recording plus live progress fields for the API.
#[derive(Clone, Debug, Serialize)]
pub struct RecordingView {
    #[serde(flatten)]
    pub recording: Recording,
    /// Current MP4 or raw path for display, if known.
    pub path: String,
    /// Display title: alias > anchor > platform room.
    pub display_name: String,
    pub active: bool,
}

impl RecordingView {
    pub fn from_recording(r: Recording, active: bool, current_size: Option<u64>, current_duration: Option<f64>) -> Self {
        let display_name = if !r.anchor_name.trim().is_empty() {
            r.anchor_name.clone()
        } else if !r.title.trim().is_empty() {
            r.title.clone()
        } else {
            format!("{} 直播间 {}", r.platform.display_name(), r.room_id)
        };
        let path = r
            .files
            .first()
            .map(|f| if !f.mp4_path.is_empty() { f.mp4_path.clone() } else { f.raw_path.clone().unwrap_or_default() })
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| if !r.archive_dir.is_empty() { r.archive_dir.clone() } else { r.work_dir.clone() });
        let mut rec = r;
        if let Some(sz) = current_size {
            rec.size_bytes = sz;
        }
        if let Some(d) = current_duration {
            rec.duration_sec = d;
        }
        Self { recording: rec, path, display_name, active }
    }
}

/// Generic API envelope for simple actions.
#[derive(Clone, Debug, Serialize)]
pub struct ActionResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Partial update accepted by `PUT /api/rooms/{id}`.
#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct RoomPatch {
    pub alias: Option<String>,
    pub quality: Option<Quality>,
    pub enabled: Option<bool>,
    pub auto_record: Option<bool>,
}
