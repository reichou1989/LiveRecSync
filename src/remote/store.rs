//! Durable JSON and encrypted-secret storage for the remote controller.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};

use crate::config::AppPaths;
use crate::crypto::SecretBox;

use super::models::{QuarantineReview, RemoteHost, RemoteHostSecrets, RemoteSession};

#[derive(Clone)]
pub struct RemoteStore {
    pub root: PathBuf,
    pub hosts_file: PathBuf,
    pub sessions_file: PathBuf,
    pub secrets_dir: PathBuf,
    pub clients_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub components_dir: PathBuf,
    secret_box: Arc<SecretBox>,
}

impl RemoteStore {
    pub fn load_or_create(paths: &AppPaths) -> Result<Self> {
        let root = paths.data_dir.join("remote");
        let secrets_dir = root.join("secrets");
        let clients_dir = root.join("clients");
        let logs_dir = paths.logs_dir.clone();
        let components_dir = paths.data_dir.join("components");
        for dir in [&root, &secrets_dir, &clients_dir, &logs_dir, &components_dir] {
            fs::create_dir_all(dir).with_context(|| format!("创建远程目录失败：{}", dir.display()))?;
        }
        let secret_box = SecretBox::load_or_create(&paths.key_file)?;
        Ok(Self {
            hosts_file: root.join("remote_hosts.json"),
            sessions_file: root.join("remote_sessions.json"),
            root,
            secrets_dir,
            clients_dir,
            logs_dir,
            components_dir,
            secret_box: Arc::new(secret_box),
        })
    }

    pub fn load_hosts(&self) -> Vec<RemoteHost> {
        load_json_or_default(&self.hosts_file)
    }

    pub fn save_hosts(&self, hosts: &[RemoteHost]) -> Result<()> {
        write_json_atomic(&self.hosts_file, hosts)
    }

    pub fn load_sessions(&self) -> Vec<RemoteSession> {
        load_json_or_default(&self.sessions_file)
    }

    pub fn save_sessions(&self, sessions: &[RemoteSession]) -> Result<()> {
        write_json_atomic(&self.sessions_file, sessions)
    }

    pub fn load_quarantine_reviews(&self) -> Vec<QuarantineReview> {
        load_json_or_default(&self.root.join("quarantine_reviews.json"))
    }

    pub fn save_quarantine_reviews(&self, reviews: &[QuarantineReview]) -> Result<()> {
        write_json_atomic(&self.root.join("quarantine_reviews.json"), reviews)
    }

    fn secrets_path(&self, host_id: &str) -> PathBuf {
        self.secrets_dir.join(format!("{host_id}.enc"))
    }

    pub fn save_host_secrets(&self, host_id: &str, secrets: &RemoteHostSecrets) -> Result<(), String> {
        let raw = serde_json::to_string(secrets).map_err(|e| e.to_string())?;
        let sealed = self.secret_box.encrypt(&raw).map_err(|e| e.to_string())?;
        write_private(&self.secrets_path(host_id), sealed.as_bytes()).map_err(|e| e.to_string())
    }

    pub fn load_host_secrets(&self, host_id: &str) -> Result<RemoteHostSecrets, String> {
        let path = self.secrets_path(host_id);
        let sealed = fs::read_to_string(&path).map_err(|e| format!("读取主机密钥失败 {}：{e}", path.display()))?;
        let raw = self.secret_box.decrypt(sealed.trim()).map_err(|e| e.to_string())?;
        serde_json::from_str(&raw).map_err(|e| format!("解析主机密钥失败：{e}"))
    }

    pub fn delete_host_secrets(&self, host_id: &str) -> Result<(), String> {
        let path = self.secrets_path(host_id);
        if path.exists() {
            fs::remove_file(&path).map_err(|e| format!("删除主机密钥失败 {}：{e}", path.display()))?;
        }
        Ok(())
    }

    pub fn client_config_path(&self, host_id: &str) -> PathBuf {
        self.clients_dir.join(format!("{host_id}.yaml"))
    }

    pub fn remote_log_path(&self) -> PathBuf {
        self.logs_dir.join("remote.log")
    }

    pub fn audit_path(&self) -> PathBuf {
        self.root.join("remote_audit.jsonl")
    }

    pub fn append_audit(&self, value: &serde_json::Value) {
        if let Ok(line) = serde_json::to_string(value) {
            crate::log_utils::append_line(
                &self.audit_path(),
                &line,
                crate::log_utils::DEFAULT_LOG_ROTATE_BYTES,
                crate::log_utils::DEFAULT_LOG_KEEP_FILES,
            );
        }
    }

    pub fn append_event(&self, line: &str) {
        let line = format!("{} {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), line);
        crate::log_utils::append_line(
            &self.remote_log_path(),
            &line,
            crate::log_utils::DEFAULT_LOG_ROTATE_BYTES,
            crate::log_utils::DEFAULT_LOG_KEEP_FILES,
        );
    }
}

fn load_json_or_default<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    match fs::read_to_string(path) {
        Ok(raw) => match serde_json::from_str::<T>(&raw) {
            Ok(value) => value,
            Err(e) => {
                tracing::error!(path = %path.display(), error = %e, "远程状态文件解析失败，已备份后使用空状态");
                let _ = crate::recovery::backup_corrupt(path);
                T::default()
            }
        },
        Err(_) => T::default(),
    }
}

pub fn write_json_atomic<T: serde::Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    write_bytes_atomic(path, &bytes, false)
}

pub fn write_bytes_atomic(path: &Path, bytes: &[u8], private: bool) -> Result<()> {
    let parent = path.parent().ok_or_else(|| anyhow!("目标路径没有父目录"))?;
    fs::create_dir_all(parent).with_context(|| format!("创建目录失败：{}", parent.display()))?;
    // Every write gets its own temporary file. Concurrent writers for the same target
    // must never truncate or rename each other's in-flight data.
    let base = path.file_name().and_then(|s| s.to_str()).unwrap_or("state");
    let tmp = parent.join(format!(
        ".{}.{}.{}.tmp",
        base,
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    {
        let mut f = fs::File::create(&tmp).with_context(|| format!("创建临时文件失败：{}", tmp.display()))?;
        f.write_all(bytes)?;
        f.sync_all().ok();
    }
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = private;
    if let Err(e) = fs::rename(&tmp, path).with_context(|| format!("原子替换文件失败：{}", path.display())) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    write_bytes_atomic(path, bytes, true)
}
