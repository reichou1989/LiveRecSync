//! Shared, generic Agent panel contract and Agent-local logging policy.

use serde::{Deserialize, Serialize};

pub const UI_PROTOCOL_VERSION: u32 = 1;
pub const AGENT_LOG_POLICY_SCHEMA: u32 = 2;
pub const DEFAULT_TASK_LOG_BYTES: u64 = 1024 * 1024;
/// Maximum files kept for one task, including the file currently being written.
pub const DEFAULT_TASK_LOG_KEEP: usize = 3;
pub const DEFAULT_TASK_LOG_TOTAL: u64 = 256 * 1024 * 1024;
pub const DEFAULT_TASK_LOG_DAYS: u64 = 7;
pub const DEFAULT_DIAG_LOG_BYTES: u64 = 10 * 1024 * 1024;
pub const DEFAULT_DIAG_LOG_KEEP: usize = 4;
pub const DEFAULT_DIAG_LOG_TOTAL: u64 = 128 * 1024 * 1024;
pub const DEFAULT_DIAG_LOG_DAYS: u64 = 14;
pub const DEFAULT_AUDIT_LOG_BYTES: u64 = 10 * 1024 * 1024;
pub const DEFAULT_AUDIT_LOG_KEEP: usize = 6;
pub const DEFAULT_AUDIT_LOG_TOTAL: u64 = 64 * 1024 * 1024;
pub const DEFAULT_AUDIT_LOG_DAYS: u64 = 180;
pub const DEFAULT_AGENT_LOG_TOTAL: u64 = 512 * 1024 * 1024;
pub const MAX_DIAGNOSTIC_SECS: i64 = 24 * 3600;

/// `keep_files` counts all files of one log, INCLUDING the active file.
/// The number of rotated archives is therefore `keep_files.saturating_sub(1)`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TaskLogPolicy {
    pub max_file_bytes: u64,
    pub keep_files: usize,
    pub max_total_bytes: u64,
    pub retention_days: u64,
}

impl Default for TaskLogPolicy {
    fn default() -> Self {
        Self {
            max_file_bytes: DEFAULT_TASK_LOG_BYTES,
            keep_files: DEFAULT_TASK_LOG_KEEP,
            max_total_bytes: DEFAULT_TASK_LOG_TOTAL,
            retention_days: DEFAULT_TASK_LOG_DAYS,
        }
    }
}

impl TaskLogPolicy {
    pub fn archives(&self) -> usize { self.keep_files.saturating_sub(1) }
    pub fn validate(&self) -> Result<(), String> {
        if !(256 * 1024..=16 * 1024 * 1024).contains(&self.max_file_bytes) {
            return Err("任务日志单文件大小必须在 256 KiB–16 MiB 之间".into());
        }
        if !(1..=11).contains(&self.keep_files) {
            return Err("任务日志保留历史文件数（含正在写入）必须在 1–11 之间".into());
        }
        if !(16 * 1024 * 1024..=2 * 1024 * 1024 * 1024).contains(&self.max_total_bytes) {
            return Err("任务日志总预算必须在 16 MiB–2 GiB 之间".into());
        }
        if self.max_total_bytes < self.max_file_bytes {
            return Err("任务日志总预算不能小于单文件上限".into());
        }
        if !(1..=365).contains(&self.retention_days) {
            return Err("任务日志保留天数必须在 1–365 天之间".into());
        }
        Ok(())
    }
}

/// Rolling policy for Agent system/diagnostic or audit files.
/// `keep_files` again includes the active file.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SystemLogPolicy {
    pub max_file_bytes: u64,
    pub keep_files: usize,
    pub max_total_bytes: u64,
    pub retention_days: u64,
}

impl Default for SystemLogPolicy {
    fn default() -> Self {
        Self {
            max_file_bytes: DEFAULT_DIAG_LOG_BYTES,
            keep_files: DEFAULT_DIAG_LOG_KEEP,
            max_total_bytes: DEFAULT_DIAG_LOG_TOTAL,
            retention_days: DEFAULT_DIAG_LOG_DAYS,
        }
    }
}

pub fn audit_log_default() -> SystemLogPolicy {
    SystemLogPolicy {
        max_file_bytes: DEFAULT_AUDIT_LOG_BYTES,
        keep_files: DEFAULT_AUDIT_LOG_KEEP,
        max_total_bytes: DEFAULT_AUDIT_LOG_TOTAL,
        retention_days: DEFAULT_AUDIT_LOG_DAYS,
    }
}

impl SystemLogPolicy {
    pub fn archives(&self) -> usize { self.keep_files.saturating_sub(1) }
    pub fn validate(&self, label: &str) -> Result<(), String> {
        if !(256 * 1024..=64 * 1024 * 1024).contains(&self.max_file_bytes) {
            return Err(format!("{label}单文件大小必须在 256 KiB–64 MiB 之间"));
        }
        if !(1..=51).contains(&self.keep_files) {
            return Err(format!("{label}保留历史文件数（含正在写入）必须在 1–51 之间"));
        }
        if !(16 * 1024 * 1024..=4 * 1024 * 1024 * 1024).contains(&self.max_total_bytes) {
            return Err(format!("{label}总预算必须在 16 MiB–4 GiB 之间"));
        }
        if self.max_total_bytes < self.max_file_bytes {
            return Err(format!("{label}总预算不能小于单文件上限"));
        }
        if !(1..=3650).contains(&self.retention_days) {
            return Err(format!("{label}保留天数必须在 1–3650 天之间"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AgentLogSettings {
    pub schema: u32,
    pub task: TaskLogPolicy,
    pub diagnostics: SystemLogPolicy,
    #[serde(default = "audit_log_default")]
    pub audit: SystemLogPolicy,
    pub total_budget_bytes: u64,
    /// `warning` (default) or temporary `info`.
    pub diagnostic_level: String,
    /// Unix timestamp after which temporary info automatically falls back to warning.
    pub diagnostic_until: i64,
}

impl Default for AgentLogSettings {
    fn default() -> Self {
        Self {
            schema: AGENT_LOG_POLICY_SCHEMA,
            task: TaskLogPolicy::default(),
            diagnostics: SystemLogPolicy::default(),
            audit: audit_log_default(),
            total_budget_bytes: DEFAULT_AGENT_LOG_TOTAL,
            diagnostic_level: "warning".into(),
            diagnostic_until: 0,
        }
    }
}

impl AgentLogSettings {
    pub fn validate(&self) -> Result<(), String> {
        self.task.validate()?;
        self.diagnostics.validate("运行诊断日志")?;
        self.audit.validate("审计日志")?;
        if !(64 * 1024 * 1024..=16 * 1024 * 1024 * 1024).contains(&self.total_budget_bytes) {
            return Err("Agent 日志目录总预算必须在 64 MiB–16 GiB 之间".into());
        }
        let largest = self.task.max_total_bytes.max(self.diagnostics.max_total_bytes).max(self.audit.max_total_bytes);
        if self.total_budget_bytes < largest {
            return Err("日志目录总预算不能小于任一日志组的总预算".into());
        }
        if !matches!(self.diagnostic_level.as_str(), "warning" | "info") {
            return Err("FFmpeg 诊断级别只能是 warning 或 info".into());
        }
        Ok(())
    }

    /// Extra checks for a freshly submitted policy (not for an expired saved info window).
    pub fn validate_for_save(&self, now: i64) -> Result<(), String> {
        self.validate()?;
        if self.diagnostic_level == "info" {
            if self.diagnostic_until <= now {
                return Err("临时 info 诊断模式必须设置未来的到期时间".into());
            }
            if self.diagnostic_until > now.saturating_add(MAX_DIAGNOSTIC_SECS) {
                return Err("临时 info 诊断模式最长只能开启 24 小时".into());
            }
        }
        Ok(())
    }

    pub fn diagnostic_active(&self, now: i64) -> bool {
        self.diagnostic_level == "info" && self.diagnostic_until > now
    }

    pub fn effective_diagnostic_level(&self, now: i64) -> &'static str {
        if self.diagnostic_active(now) { "info" } else { "warning" }
    }

    pub fn diagnostic_remaining(&self, now: i64) -> i64 {
        if self.diagnostic_active(now) { self.diagnostic_until.saturating_sub(now) } else { 0 }
    }
}

pub fn policy_path(root: &std::path::Path) -> std::path::PathBuf {
    root.join("config").join("ui-settings.json")
}

/// Load and migrate Agent-local policy. Legacy flat TaskLogPolicy files used
/// `keep_files` as the number of OLD archives; schema 2 counts the active file too.
pub fn load_settings(root: &std::path::Path) -> AgentLogSettings {
    let Ok(raw) = std::fs::read_to_string(policy_path(root)) else { return AgentLogSettings::default() };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else { return AgentLogSettings::default() };
    let settings = if value.get("task").is_some() {
        serde_json::from_value::<AgentLogSettings>(value).ok()
    } else {
        serde_json::from_value::<TaskLogPolicy>(value).ok().map(|mut old| {
            old.keep_files = old.keep_files.saturating_add(1).min(11);
            AgentLogSettings { task: old, ..AgentLogSettings::default() }
        })
    };
    settings.filter(|s| s.validate().is_ok()).unwrap_or_default()
}

pub fn save_settings(root: &std::path::Path, settings: &AgentLogSettings) -> Result<(), String> {
    let dir = root.join("config");
    std::fs::create_dir_all(&dir).map_err(|_| "无法创建配置目录".to_string())?;
    let mut clean = settings.clone();
    clean.schema = AGENT_LOG_POLICY_SCHEMA;
    if clean.diagnostic_level != "info" {
        clean.diagnostic_until = 0;
    }
    crate::remote::store::write_json_atomic(&policy_path(root), &clean)
        .map_err(|_| "写入本地日志策略失败".to_string())
}

/// Task-only part used by the independent task-log helper.
pub fn load_policy(root: &std::path::Path) -> TaskLogPolicy {
    load_settings(root).task
}

pub fn effective_ffmpeg_log_level(root: &std::path::Path) -> &'static str {
    load_settings(root).effective_diagnostic_level(chrono::Utc::now().timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_defaults_and_bounds() {
        let s = AgentLogSettings::default();
        assert_eq!(s.task.max_file_bytes, 1024 * 1024);
        assert_eq!(s.task.keep_files, 3);
        assert_eq!(s.task.archives(), 2);
        assert_eq!(s.diagnostics.max_file_bytes, 10 * 1024 * 1024);
        assert_eq!(s.audit.retention_days, 180);
        s.validate().unwrap();
        let mut bad = s.clone();
        bad.task.keep_files = 0;
        assert!(bad.validate().is_err());
        bad = s.clone();
        bad.task.max_total_bytes = 1024;
        assert!(bad.validate().is_err());
        bad = s.clone();
        bad.total_budget_bytes = 1024;
        assert!(bad.validate().is_err());
    }

    #[test]
    fn legacy_task_policy_migrates_archive_count_to_total() {
        let root = std::env::temp_dir().join(format!("lr-ui-legacy-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::write(policy_path(&root), br#"{"max_file_bytes":524288,"keep_files":1,"max_total_bytes":33554432,"retention_days":3}"#).unwrap();
        let s = load_settings(&root);
        assert_eq!(s.schema, AGENT_LOG_POLICY_SCHEMA);
        assert_eq!(s.task.max_file_bytes, 524288);
        assert_eq!(s.task.keep_files, 2);
        assert_eq!(s.task.retention_days, 3);
        assert_eq!(s.diagnostics.keep_files, DEFAULT_DIAG_LOG_KEEP);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn diagnostic_info_expires_and_save_is_bounded() {
        let now = 1_000_000;
        let mut s = AgentLogSettings::default();
        assert_eq!(s.effective_diagnostic_level(now), "warning");
        s.diagnostic_level = "info".into();
        s.diagnostic_until = now + 60;
        s.validate_for_save(now).unwrap();
        assert_eq!(s.effective_diagnostic_level(now + 60), "warning");
        s.diagnostic_until = now + MAX_DIAGNOSTIC_SECS + 1;
        assert!(s.validate_for_save(now).is_err());
    }
}
