//! Wire contracts shared by the local NAS controller and the Linux Agent.

use serde::{Deserialize, Serialize};

use super::models::{HostSystemMetrics, StreamFingerprint};

pub const AGENT_PROTOCOL_VERSION: u32 = 1;
pub const TASK_ID_HEADER: &str = "x-liverecsync-agent-token";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentErrorBody {
    pub ok: bool,
    pub error: String,
    #[serde(default)]
    pub code: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentHealth {
    pub ok: bool,
    pub protocol_version: u32,
    pub agent_version: String,
    pub hysteria_version: String,
    pub ffmpeg_version: String,
    pub ffprobe_version: String,
    pub uptime_secs: u64,
    pub config_revision: u64,
    pub active_tasks: u32,
    pub max_recordings: u32,
    pub task_ids: Vec<String>,
    pub metrics: HostSystemMetrics,
    #[serde(default)]
    pub quarantine_pending_segments: u32,
    #[serde(default)]
    pub quarantine_pending_bytes: u64,
    #[serde(default)]
    pub quarantine_earliest_deadline: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct SegmentQuarantineInfo {
    /// pending_review, resolved
    pub state: String,
    pub reason: String,
    #[serde(default)]
    pub message: String,
    pub reported_at: i64,
    pub deadline: i64,
    #[serde(default)]
    pub auto_attempts: u32,
    #[serde(default)]
    pub integrity_failures: u32,
    #[serde(default)]
    pub no_progress_failures: u32,
    #[serde(default)]
    pub resolved_at: Option<i64>,
    #[serde(default)]
    pub resolution: Option<String>,
}

pub const QUARANTINE_REVIEW_DAYS: i64 = 7;

/// One read-only observation in the lightweight health self-check. `warn` also
/// covers facts that cannot be verified safely (for example a firewall rule in
/// a restricted environment); it must not be presented as a hard failure.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct SelfCheckItem {
    pub id: String,
    pub label: String,
    /// ok | warn | error
    pub status: String,
    pub detail: String,
    #[serde(default)]
    pub hint: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct SelfCheckGroup {
    pub id: String,
    pub title: String,
    /// ok | warn | error
    pub status: String,
    pub items: Vec<SelfCheckItem>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct AgentSelfCheckReport {
    pub ok: bool,
    pub agent_version: String,
    pub generated_at: i64,
    pub groups: Vec<SelfCheckGroup>,
    #[serde(default)]
    pub summary: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateTaskRequest {
    pub task_id: String,
    pub stream_url: String,
    #[serde(default)]
    pub protocol: String,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    pub segment_secs: u64,
    pub min_free_bytes: u64,
    pub reserve_bytes: u64,
    /// Optional display-only context supplied by the controller. Older agents ignore it.
    #[serde(default)]
    pub room_id: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub room_key: String,
    #[serde(default)]
    pub anchor_name: String,
    #[serde(default)]
    pub display_name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct SegmentMeta {
    pub seq: u32,
    pub size_bytes: u64,
    pub sha256: String,
    pub duration_sec: f64,
    #[serde(default)]
    pub fingerprint: StreamFingerprint,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub acked: bool,
    /// Destroyed by TTL auto-expiry or an explicit user cleanup action.
    #[serde(default)]
    pub destroyed: bool,
    #[serde(default)]
    pub destroy_reason: Option<String>,
    /// Set only by an authenticated App controller report after automatic retries
    /// are exhausted. Kept separate from successful `acked` / user `destroyed`.
    #[serde(default)]
    pub quarantine: Option<SegmentQuarantineInfo>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentTaskView {
    pub id: String,
    pub status: String,
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    pub segment_secs: u64,
    pub started_at: i64,
    #[serde(default)]
    pub ended_at: Option<i64>,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub segments: Vec<SegmentMeta>,
    #[serde(default)]
    pub expired_at: Option<i64>,
    #[serde(default)]
    pub expiry_reason: Option<String>,
    #[serde(default)]
    pub expired_segments: u32,
    #[serde(default)]
    pub expired_bytes: u64,
    /// PID and Linux /proc starttime of the running FFmpeg, used to adopt tasks across an Agent hot upgrade.
    #[serde(default)]
    pub ffmpeg_pid: Option<u32>,
    #[serde(default)]
    pub ffmpeg_start_ticks: Option<u64>,
    #[serde(default)]
    pub room_id: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub room_key: String,
    #[serde(default)]
    pub anchor_name: String,
    #[serde(default)]
    pub display_name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentTasksView {
    pub ok: bool,
    pub tasks: Vec<AgentTaskView>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentTaskCreated {
    pub ok: bool,
    pub task: AgentTaskView,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentSimpleResponse {
    pub ok: bool,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub config_revision: Option<u64>,
    #[serde(default)]
    pub pending_restart: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentHysteriaConfig {
    pub listen_port: u16,
    pub hop_start: u16,
    pub hop_end: u16,
    pub hop_interval_secs: u64,
    pub brutal_mbps: u64,
    pub salamander_password: String,
    pub hysteria_auth: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentConfigApply {
    pub config_revision: u64,
    pub hysteria: AgentHysteriaConfig,
    pub min_free_bytes: u64,
    pub reserve_bytes: u64,
    pub max_recordings: u32,
    #[serde(default = "default_ttl_days")]
    pub unacked_ttl_days: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentConfigAck {
    pub ok: bool,
    pub revision: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentFileConfig {
    pub root_dir: String,
    pub bind_addr: String,
    pub agent_token: String,
    pub hysteria: AgentHysteriaConfig,
    pub min_free_bytes: u64,
    pub reserve_bytes: u64,
    pub max_recordings: u32,
    pub config_revision: u64,
    #[serde(default = "default_ttl_days")]
    pub unacked_ttl_days: u64,
    #[serde(default)]
    pub ffmpeg_path: Option<String>,
    #[serde(default)]
    pub ffprobe_path: Option<String>,
    #[serde(default)]
    pub skip_firewall: bool,
    #[serde(default = "default_hysteria_service")]
    pub hysteria_service: String,
    #[serde(default = "default_agent_service")]
    pub agent_service: String,
}

fn default_hysteria_service() -> String {
    "liverecsync-hysteria.service".into()
}

fn default_agent_service() -> String {
    "liverecsync-agent.service".into()
}

fn default_ttl_days() -> u64 {
    crate::remote::models::DEFAULT_UNACKED_TTL_DAYS
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentStaleFilesView {
    pub ok: bool,
    pub ttl_days: u64,
    pub warn_hours: u64,
    pub generated_at: i64,
    pub tasks: Vec<crate::remote::models::OldFileTask>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct AgentComponentUpdateStatus {
    #[serde(default)]
    pub current_component: Option<String>,
    #[serde(default)]
    pub completed_components: Vec<String>,
    #[serde(default)]
    pub remaining_components: Vec<String>,
    #[serde(default)]
    pub target_version: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub can_rollback: bool,
    pub state: String,
    pub progress: u8,
    pub message: Option<String>,
    pub steps: Vec<String>,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct AgentComponentUpdateRequest {
    #[serde(default)]
    pub components: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct AgentSelfUpdateRequest {
    pub url: String,
    pub target_version: String,
}
