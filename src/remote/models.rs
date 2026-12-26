//! Persistent and API models for remote recording.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::models::{Platform, Quality};

pub const DEFAULT_REMOTE_SEGMENT_MINUTES: u64 = 5;
pub const DEFAULT_REMOTE_MERGE_MINUTES: u64 = 30;
pub const DEFAULT_REMOTE_HEARTBEAT_SECS: u64 = 5;
pub const DEFAULT_REMOTE_OFFLINE_FAILURES: u32 = 6;
pub const DEFAULT_REMOTE_FALLBACK_AFTER_SECS: u64 = 60;
pub const DEFAULT_REMOTE_MAX_RECORDINGS: u32 = 2;
pub const DEFAULT_REMOTE_MIN_FREE_GB: f64 = 5.0;
pub const DEFAULT_REMOTE_BRUTAL_MBPS: u64 = 50;
pub const DEFAULT_HYSTERIA_LISTEN_PORT: u16 = 24443;
pub const DEFAULT_HOP_START: u16 = 30000;
pub const DEFAULT_HOP_END: u16 = 30100;
pub const DEFAULT_HOP_INTERVAL_SECS: u64 = 30;
pub const DEFAULT_UNACKED_TTL_DAYS: u64 = 7;
pub const OLD_FILE_WARN_HOURS: u64 = 24;
pub const AGENT_API_PORT: u16 = 17890;
pub const RESERVED_SEGMENT_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const DISK_RECOVERY_HYSTERESIS_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum HostDeployState {
    #[default]
    Pending,
    Paired,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum HostRuntimeState {
    #[default]
    PendingDeploy,
    Connecting,
    Online,
    Judging,
    Offline,
    Disabled,
    Terminating,
}

impl HostRuntimeState {
    pub fn as_str(self) -> &'static str {
        match self {
            HostRuntimeState::PendingDeploy => "pending_deploy",
            HostRuntimeState::Connecting => "connecting",
            HostRuntimeState::Online => "online",
            HostRuntimeState::Judging => "judging",
            HostRuntimeState::Offline => "offline",
            HostRuntimeState::Disabled => "disabled",
            HostRuntimeState::Terminating => "terminating",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteHost {
    pub id: String,
    pub name: String,
    /// Public IPv4/IPv6 or domain used by both the Hysteria client and the server TLS SAN.
    pub public_host: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_max_recordings")]
    pub max_recordings: u32,
    #[serde(default)]
    pub deploy_state: HostDeployState,
    #[serde(default)]
    pub deployed_at: Option<i64>,
    #[serde(default = "default_min_free_gb")]
    pub min_free_gb: f64,
    #[serde(default = "default_brutal_mbps")]
    pub brutal_mbps: u64,
    #[serde(default = "default_listen_port")]
    pub listen_port: u16,
    #[serde(default = "default_hop_start")]
    pub hop_start: u16,
    #[serde(default = "default_hop_end")]
    pub hop_end: u16,
    #[serde(default = "default_hop_interval")]
    pub hop_interval_secs: u64,
    /// Terminal tasks with un-ACKed TS are auto-destroyed by the Agent after this many days.
    #[serde(default = "default_unacked_ttl_days")]
    pub unacked_ttl_days: u64,
    #[serde(default)]
    pub config_revision: u64,
    #[serde(default)]
    pub ca_cert_pem: String,
    #[serde(default)]
    pub ca_fingerprint: String,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub disabled_at: Option<i64>,
    /// True after a normal disable/delete request while the host still drains remote TS.
    #[serde(default)]
    pub deletion_requested: bool,
    #[serde(default)]
    pub deletion_requested_at: Option<i64>,
    #[serde(default)]
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct RemoteHostSecrets {
    pub agent_token: String,
    pub hysteria_auth: String,
    pub salamander_password: String,
    pub ca_cert_pem: String,
    pub ca_key_pem: String,
    pub server_cert_pem: String,
    pub server_key_pem: String,
}

fn default_true() -> bool {
    true
}
fn default_max_recordings() -> u32 {
    DEFAULT_REMOTE_MAX_RECORDINGS
}
fn default_min_free_gb() -> f64 {
    DEFAULT_REMOTE_MIN_FREE_GB
}
fn default_brutal_mbps() -> u64 {
    DEFAULT_REMOTE_BRUTAL_MBPS
}
fn default_listen_port() -> u16 {
    DEFAULT_HYSTERIA_LISTEN_PORT
}
fn default_hop_start() -> u16 {
    DEFAULT_HOP_START
}
fn default_hop_end() -> u16 {
    DEFAULT_HOP_END
}
fn default_hop_interval() -> u64 {
    DEFAULT_HOP_INTERVAL_SECS
}
fn default_unacked_ttl_days() -> u64 {
    DEFAULT_UNACKED_TTL_DAYS
}

#[derive(Clone, Debug, Deserialize)]
pub struct RemoteHostCreate {
    pub name: String,
    pub public_host: String,
    /// Optional existing pending host id when completing an on-site pairing.
    #[serde(default)]
    pub existing_host_id: Option<String>,
    #[serde(default)]
    pub max_recordings: Option<u32>,
    #[serde(default)]
    pub min_free_gb: Option<f64>,
    #[serde(default)]
    pub brutal_mbps: Option<u64>,
    #[serde(default)]
    pub listen_port: Option<u16>,
    #[serde(default)]
    pub hop_start: Option<u16>,
    #[serde(default)]
    pub hop_end: Option<u16>,
    #[serde(default)]
    pub hop_interval_secs: Option<u64>,
    #[serde(default)]
    pub unacked_ttl_days: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct RemoteHostPatch {
    pub name: Option<String>,
    pub public_host: Option<String>,
    pub max_recordings: Option<u32>,
    pub min_free_gb: Option<f64>,
    pub brutal_mbps: Option<u64>,
    pub listen_port: Option<u16>,
    pub hop_start: Option<u16>,
    pub hop_end: Option<u16>,
    pub hop_interval_secs: Option<u64>,
    pub regenerate_salamander: Option<bool>,
    pub unacked_ttl_days: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct HostSystemMetrics {
    #[serde(default)]
    pub cpu_percent: f32,
    #[serde(default)]
    pub load1: f32,
    #[serde(default)]
    pub load5: f32,
    #[serde(default)]
    pub load15: f32,
    #[serde(default)]
    pub mem_total_bytes: u64,
    #[serde(default)]
    pub mem_used_bytes: u64,
    #[serde(default)]
    pub disk_total_bytes: u64,
    #[serde(default)]
    pub disk_used_bytes: u64,
    #[serde(default)]
    pub disk_free_bytes: u64,
    /// Remote-host upload throughput (TS towards the NAS).
    #[serde(default)]
    pub net_tx_bps: u64,
    /// Remote-host download throughput (live stream pull).
    #[serde(default)]
    pub net_rx_bps: u64,
    #[serde(default)]
    pub net_tx_total_bytes: u64,
    #[serde(default)]
    pub net_rx_total_bytes: u64,
    #[serde(default)]
    pub uptime_secs: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteHostUi {
    #[serde(flatten)]
    pub host: RemoteHost,
    pub status: HostRuntimeState,
    pub state_label: String,
    pub paired: bool,
    pub last_heartbeat_at: Option<i64>,
    pub last_success_at: Option<i64>,
    pub consecutive_failures: u32,
    pub judging_remaining_secs: u32,
    pub fallback_remaining_secs: Option<u32>,
    pub active_recordings: u32,
    /// Human-readable details of active remote recordings for the host card.
    #[serde(default)]
    pub active_recording_details: Vec<HostActiveRecording>,
    #[serde(default)]
    pub old_files_tasks: u32,
    #[serde(default)]
    pub old_files_segments: u32,
    #[serde(default)]
    pub old_files_bytes: u64,
    #[serde(default)]
    pub latest_agent_version: String,
    #[serde(default)]
    pub agent_outdated: bool,
    #[serde(default)]
    pub agent_can_hot_upgrade: bool,
    #[serde(default)]
    pub upgrade_state: String,
    #[serde(default)]
    pub upgrade_progress: u8,
    #[serde(default)]
    pub upgrade_message: Option<String>,
    #[serde(default)]
    pub upgrade_target_version: Option<String>,
    #[serde(default)]
    pub upgrade_updated_at: Option<i64>,
    /// Per-component target version information for the multi-select "更新组件" dialog.
    #[serde(default)]
    pub components: Vec<HostComponentStatus>,
    pub pending_pull_segments: u32,
    pub pending_pull_bytes: u64,
    pub config_revision_ok: bool,
    pub agent_version: String,
    pub hysteria_version: String,
    pub ffmpeg_version: String,
    pub tunnel_state: String,
    pub last_error: Option<String>,
    pub metrics: HostSystemMetrics,
    pub metrics_history: Vec<HostSystemMetrics>,
    pub can_delete: bool,
    pub delete_block_reason: Option<String>,
    pub deleting: bool,
    #[serde(default)]
    pub quarantine_pending_count: u32,
    #[serde(default)]
    pub quarantine_pending_bytes: u64,
    #[serde(default)]
    pub quarantine_earliest_deadline: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HostActiveRecording {
    pub room_id: u64,
    pub platform: Platform,
    pub room_key: String,
    pub anchor_name: String,
    pub display_name: String,
    pub task_id: String,
    pub started_at: i64,
    pub elapsed_secs: u64,
    /// "recording" while the remote task is still capturing; "finalizing" once it has
    /// stopped/handed over but the session is still draining or pulling remaining segments.
    #[serde(default = "default_host_active_phase")]
    pub phase: String,
}

fn default_host_active_phase() -> String {
    "recording".into()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HostUpgradeStatus {
    pub state: String,
    pub progress: u8,
    pub message: Option<String>,
    pub target_version: Option<String>,
    pub updated_at: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HostComponentStatus {
    pub id: String,
    pub label: String,
    pub current: String,
    pub latest: String,
    pub outdated: bool,
    pub can_online_update: bool,
}

impl Default for HostUpgradeStatus {
    fn default() -> Self {
        Self { state: "idle".into(), progress: 0, message: None, target_version: None, updated_at: None }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteHostList {
    pub hosts: Vec<RemoteHostUi>,
    pub totals: RemoteHostTotals,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct RemoteHostTotals {
    pub total: usize,
    pub online: usize,
    pub active_recordings: u32,
    pub pending_deploy: usize,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    #[default]
    Active,
    Reconnecting,
    FallbackWait,
    Draining,
    Completed,
    Failed,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum AttemptStatus {
    #[default]
    Starting,
    Recording,
    Ended,
    Failed,
    HandedOver,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskAttempt {
    pub task_id: String,
    pub host_id: String,
    pub host_name: String,
    /// Global session sequence corresponding to this task's agent segment 1.
    pub base_seq: u32,
    #[serde(default)]
    pub status: AttemptStatus,
    #[serde(default)]
    pub started_at: i64,
    #[serde(default)]
    pub ended_at: Option<i64>,
    #[serde(default)]
    pub last_seen_at: i64,
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    /// Highest agent-local sequence observed (not the global sequence).
    #[serde(default)]
    pub last_remote_seq: u32,
    #[serde(default)]
    pub final_seq_known: bool,
    #[serde(default)]
    pub last_agent_status: String,
    #[serde(default)]
    pub stop_sent: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct StreamFingerprint {
    #[serde(default)]
    pub video_codec: String,
    #[serde(default)]
    pub video_profile: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub pix_fmt: String,
    #[serde(default)]
    pub audio_codec: String,
    #[serde(default)]
    pub audio_profile: String,
    #[serde(default)]
    pub sample_rate: String,
    #[serde(default)]
    pub channels: u32,
}

impl StreamFingerprint {
    pub fn signature(&self) -> String {
        format!(
            "{}|{}|{}x{}|{}|{}|{}|{}|{}",
            self.video_codec,
            self.video_profile,
            self.width,
            self.height,
            self.pix_fmt,
            self.audio_codec,
            self.audio_profile,
            self.sample_rate,
            self.channels
        )
    }
    pub fn is_usable(&self) -> bool {
        !self.video_codec.is_empty() || !self.audio_codec.is_empty()
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SegmentSyncState {
    #[default]
    Pending,
    Verified,
    MergeFailed,
    /// Local file has already been merged and removed; the remote Agent source is still waiting
    /// for its independent deletion ACK. Kept only so remote cleanup can retry after a completed
    /// recording session.
    Merged,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteSegmentState {
    /// Session-wide contiguous sequence.
    pub global_seq: u32,
    pub task_id: String,
    pub agent_seq: u32,
    pub host_id: String,
    pub host_name: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub duration_sec: f64,
    pub fingerprint: StreamFingerprint,
    #[serde(default)]
    pub state: SegmentSyncState,
    #[serde(default)]
    pub local_path: Option<String>,
    #[serde(default)]
    pub remote_acked: bool,
    #[serde(default)]
    pub downloaded_at: Option<i64>,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub last_error: Option<String>,
    /// Why this segment can no longer be obtained from the Agent (expired, destroyed, task lost).
    #[serde(default)]
    pub missing_reason: Option<String>,
    /// Consecutive full-file verification failures (size/hash/fingerprint/duration).
    #[serde(default)]
    pub integrity_failures: u32,
    /// Consecutive transfer attempts that made no forward byte progress.
    #[serde(default)]
    pub no_progress_failures: u32,
    /// Unix timestamp before which this Pending segment is not selected again.
    #[serde(default)]
    pub next_retry_at: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MissingSegment {
    pub global_seq: u32,
    pub task_id: String,
    pub host_id: String,
    pub reason: String,
    pub detected_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct RemoteSessionStats {
    pub downloaded_segments: u64,
    pub merged_parts: u64,
    pub merged_bytes: u64,
    pub discarded_segments: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteSession {
    pub id: String,
    pub room_id: u64,
    pub platform: Platform,
    pub anchor_name: String,
    pub title: String,
    #[serde(default)]
    pub title_translated: String,
    #[serde(default)]
    pub quality: Quality,
    pub root_dir: String,
    pub archive_dir: String,
    pub staging_dir: String,
    pub file_prefix: String,
    pub started_at: i64,
    #[serde(default)]
    pub ended_at: Option<i64>,
    #[serde(default)]
    pub status: SessionStatus,
    #[serde(default = "default_next_seq")]
    pub next_seq: u32,
    #[serde(default = "default_next_part")]
    pub next_part: u32,
    #[serde(default)]
    pub attempts: Vec<TaskAttempt>,
    /// Global sequence -> metadata. Verified entries remain until merged.
    #[serde(default)]
    pub segments: BTreeMap<u32, RemoteSegmentState>,
    #[serde(default)]
    pub current_group: Vec<u32>,
    #[serde(default)]
    pub current_group_duration: f64,
    #[serde(default)]
    pub current_group_fingerprint: Option<StreamFingerprint>,
    #[serde(default)]
    pub hosts_used: Vec<String>,
    #[serde(default)]
    pub last_host_id: Option<String>,
    #[serde(default)]
    pub last_host_name: Option<String>,
    #[serde(default)]
    pub local_fallback_active: bool,
    #[serde(default)]
    pub handed_over: bool,
    #[serde(default)]
    pub ending: bool,
    #[serde(default)]
    pub end_reason: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub stats: RemoteSessionStats,
    #[serde(default)]
    pub created_remote_recording_ids: Vec<String>,
    #[serde(default)]
    pub updating_room_runtime: bool,
    #[serde(default)]
    pub last_merge_attempt_at: i64,
    /// True when at least one segment is permanently unavailable and was skipped.
    #[serde(default)]
    pub incomplete: bool,
    #[serde(default)]
    pub missing_segments: Vec<MissingSegment>,
}

fn default_next_seq() -> u32 {
    1
}
fn default_next_part() -> u32 {
    1
}

impl RemoteSession {
    pub fn active_attempt(&self) -> Option<&TaskAttempt> {
        self.attempts.iter().rev().find(|a| {
            matches!(
                a.status,
                AttemptStatus::Starting | AttemptStatus::Recording | AttemptStatus::Ended
            ) && !a.final_seq_known
        })
    }

    pub fn active_attempt_mut(&mut self) -> Option<&mut TaskAttempt> {
        let idx = self.attempts.iter().rposition(|a| {
            matches!(
                a.status,
                AttemptStatus::Starting | AttemptStatus::Recording | AttemptStatus::Ended
            ) && !a.final_seq_known
        })?;
        self.attempts.get_mut(idx)
    }

    pub fn pending_segments(&self) -> Vec<&RemoteSegmentState> {
        self.segments
            .values()
            .filter(|s| s.state == SegmentSyncState::Pending)
            .collect()
    }

    pub fn pending_download_count(&self) -> usize {
        self.segments
            .values()
            .filter(|s| s.state == SegmentSyncState::Pending)
            .count()
    }

    pub fn has_unacked_remote_segments(&self) -> bool {
        self.segments.values().any(|s| !s.remote_acked && s.state != SegmentSyncState::MergeFailed)
    }

    pub fn mark_missing(&mut self, global_seq: u32, task_id: &str, host_id: &str, reason: &str) {
        self.incomplete = true;
        if !self
            .missing_segments
            .iter()
            .any(|m| m.global_seq == global_seq)
        {
            self.missing_segments.push(MissingSegment {
                global_seq,
                task_id: task_id.to_string(),
                host_id: host_id.to_string(),
                reason: reason.to_string(),
                detected_at: chrono::Utc::now().timestamp(),
            });
        }
        if let Some(seg) = self.segments.get_mut(&global_seq) {
            seg.state = SegmentSyncState::MergeFailed;
            seg.missing_reason = Some(reason.to_string());
            seg.remote_acked = true;
            seg.local_path = None;
            seg.last_error = Some(reason.to_string());
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RemoteSessionsFile {
    pub sessions: Vec<RemoteSession>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoomRemoteUi {
    pub room_id: u64,
    pub record_mode: crate::models::RecordMode,
    pub remote_recording: bool,
    pub remote_host_id: Option<String>,
    pub remote_host_name: Option<String>,
    pub local_fallback_active: bool,
    pub session_id: Option<String>,
    pub phase: Option<String>,
    pub pending_segments: usize,
    pub queued_seconds: f64,
    pub last_error: Option<String>,
    #[serde(default)]
    pub stopping: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteActionResponse {
    pub ok: bool,
    pub message: String,
}

/// Durable controller-side record for a segment that exhausted automatic pull retries.
/// Recovery files and evidence belong to the user/App, never to Agent log cleanup.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct QuarantineReview {
    pub key: String,
    pub host_id: String,
    pub host_name: String,
    pub session_id: String,
    pub room_id: u64,
    pub platform: String,
    pub anchor_name: String,
    pub display_name: String,
    pub task_id: String,
    pub agent_seq: u32,
    pub global_seq: u32,
    pub size_bytes: u64,
    pub duration_sec: f64,
    pub sha256: String,
    #[serde(default)] pub fingerprint: StreamFingerprint,
    pub started_at: i64,
    pub file_prefix: String,
    pub reason: String,
    pub message: String,
    pub auto_attempts: u32,
    pub integrity_failures: u32,
    pub no_progress_failures: u32,
    pub quarantined_at: i64,
    /// pending (waiting to tell Agent), confirmed, unsupported (old Agent), failed (retry)
    pub notify_state: String,
    pub notified_at: Option<i64>,
    #[serde(default)] pub last_notify_attempt_at: i64,
    pub deadline: i64,
    /// pending, recovering, recovered, destroyed, expired
    pub status: String,
    pub local_bad_path: Option<String>,
    pub manual_attempts: u32,
    pub last_manual_attempt_at: Option<i64>,
    pub last_error: Option<String>,
    pub recovered_path: Option<String>,
    pub resolved_at: Option<i64>,
    #[serde(default)]
    pub source_cleanup_pending: bool,
    /// SHA-256 / size of the actual local `.bad` evidence bytes (NOT the Agent's
    /// original metadata). Used as the reference for manual raw recovery.
    #[serde(default)] pub evidence_sha256: Option<String>,
    #[serde(default)] pub evidence_size: Option<u64>,
    /// None for legacy validated recovery, otherwise manual_raw_*.
    #[serde(default)] pub recovery_mode: Option<String>,
    #[serde(default)] pub recovered_sha256: Option<String>,
    #[serde(default)] pub recovered_size: Option<u64>,
    /// Manual raw retention never guarantees playability/merge suitability.
    #[serde(default)] pub raw_unverified: bool,
    #[serde(default)] pub evidence_matches: Option<bool>,
    /// Raw recovery waits for explicit cleanup confirmation; if never confirmed,
    /// maintenance falls back to the existing quarantine deadline cleanup.
    #[serde(default)] pub cleanup_awaiting_confirm: bool,
    #[serde(default)] pub cleanup_confirmed_at: Option<i64>,
    /// A downloaded file that differs from `.bad` is kept for an explicit
    /// "save current download anyway" decision instead of overwriting evidence.
    #[serde(default)] pub raw_download_path: Option<String>,
    #[serde(default)] pub raw_download_sha256: Option<String>,
    #[serde(default)] pub raw_download_size: Option<u64>,
    #[serde(default)] pub raw_download_matches_evidence: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HostPendingPull {
    pub segments: u32,
    pub bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PullDiagnosticCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PullDiagnosticReport {
    pub healthy: bool,
    pub host_id: String,
    pub host_name: String,
    pub summary: String,
    pub checks: Vec<PullDiagnosticCheck>,
    pub generated_at: i64,
}

/// App-side result of the lightweight "健康与自检". Quick checks use a short
/// bounded budget; optional deep Range probes are requested separately.
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct HealthSelfCheckReport {
    pub ok: bool,
    pub host_id: String,
    pub host_name: String,
    /// quick | deep
    pub mode: String,
    /// ok | warn | error
    pub status: String,
    /// True only when no confirmed hard error was found; warnings are shown separately.
    pub healthy: bool,
    /// True when an older Agent lacks the lightweight endpoint.
    pub degraded: bool,
    pub legacy_agent: bool,
    pub agent_version: String,
    pub summary: String,
    pub generated_at: i64,
    pub duration_ms: u64,
    pub cooldown_ms: u64,
    pub groups: Vec<crate::remote::protocol::SelfCheckGroup>,
    #[serde(default)]
    pub deep: Option<PullDiagnosticReport>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OldFileSegmentInfo {
    pub seq: u32,
    pub size_bytes: u64,
    pub destroyed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OldFileTask {
    pub task_id: String,
    pub status: String,
    pub ended_at: Option<i64>,
    pub age_secs: u64,
    pub ttl_secs: u64,
    pub remaining_secs: i64,
    pub old: bool,
    pub unacked_segments: u32,
    pub unacked_bytes: u64,
    pub expired: bool,
    pub expiry_reason: Option<String>,
    pub expired_at: Option<i64>,
    pub expired_segments: u32,
    pub expired_bytes: u64,
    /// Local mapping, filled by the NAS controller.
    #[serde(default)]
    pub room_id: Option<u64>,
    #[serde(default)]
    pub anchor_name: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub local_pending_segments: u32,
    #[serde(default)]
    pub local_can_pull: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OldFilesReport {
    pub ok: bool,
    pub host_id: String,
    pub host_name: String,
    pub ttl_days: u64,
    pub warn_hours: u64,
    pub tasks: Vec<OldFileTask>,
    pub old_tasks: u32,
    pub old_segments: u32,
    pub old_bytes: u64,
    pub expired_tasks: u32,
    pub generated_at: i64,
}
