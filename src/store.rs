//! Durable JSON storage with atomic replacement and encrypted secret fields.

use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use crate::config::AppPaths;
use crate::crypto::SecretBox;
use crate::models::{Credentials, Recording, Room, Settings, SECRET_FIELDS};

#[derive(Clone)]
pub struct Store {
    pub paths: AppPaths,
    secret_box: Arc<SecretBox>,
}

impl Store {
    pub fn load_or_create(paths: AppPaths) -> Result<Self> {
        let secret_box = SecretBox::load_or_create(&paths.key_file)?;
        let store = Self { paths, secret_box: Arc::new(secret_box) };
        if !store.paths.settings_file.exists() {
            store.save_settings(&Settings::default())?;
        }
        Ok(store)
    }

    pub fn load_settings(&self) -> Settings {
        match fs::read_to_string(&self.paths.settings_file) {
            Ok(raw) => {
                // 1.1.2 introduced detection_concurrency. Older files therefore do not
                // contain that key; they also persisted the old default poll interval (30s)
                // on first launch. Migrate only that untouched old default once, when the
                // new key is absent. Explicit custom intervals and later choices are kept.
                let is_pre_concurrency_settings = serde_json::from_str::<serde_json::Value>(&raw)
                    .ok()
                    .and_then(|v| v.as_object().map(|obj| !obj.contains_key("detection_concurrency")))
                    .unwrap_or(false);
                match serde_json::from_str::<Settings>(&raw) {
                    Ok(mut s) => {
                        if is_pre_concurrency_settings {
                            if s.poll_interval_secs == 30 {
                                s.poll_interval_secs = 300;
                            }
                            if let Err(e) = self.save_settings(&s) {
                                tracing::warn!(error = %e, "保存设置迁移结果失败");
                            }
                        }
                        s
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "settings.json 无法解析，使用默认设置");
                        Settings::default()
                    }
                }
            }
            Err(_) => Settings::default(),
        }
    }

    pub fn save_settings(&self, settings: &Settings) -> Result<()> {
        write_json_atomic(&self.paths.settings_file, settings)
    }

    pub fn load_secret_map(&self) -> BTreeMap<String, String> {
        let raw = match fs::read_to_string(&self.paths.secrets_file) {
            Ok(v) => v,
            Err(_) => return BTreeMap::new(),
        };
        let sealed: BTreeMap<String, String> = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(e) => {
                tracing::error!(error = %e, "secrets.json 无法解析，已忽略保存的敏感配置");
                return BTreeMap::new();
            }
        };
        let mut out = BTreeMap::new();
        for (key, value) in sealed {
            if !SECRET_FIELDS.contains(&key.as_str()) {
                continue;
            }
            match self.secret_box.decrypt(&value) {
                Ok(plain) if !plain.is_empty() => {
                    out.insert(key, plain);
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(field = %key, error = %e, "敏感配置解密失败，请重新填写"),
            }
        }
        out
    }

    pub fn save_secret_map(&self, map: &BTreeMap<String, String>) -> Result<()> {
        let mut sealed = BTreeMap::new();
        for (key, value) in map {
            if !SECRET_FIELDS.contains(&key.as_str()) || value.is_empty() {
                continue;
            }
            sealed.insert(key.clone(), self.secret_box.encrypt(value)?);
        }
        write_json_atomic_private(&self.paths.secrets_file, &sealed)
    }

    pub fn credentials_from_map(map: &BTreeMap<String, String>) -> Credentials {
        let get = |k: &str| map.get(k).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        Credentials {
            douyin_cookie: get("douyin_cookie"),
            bilibili_cookie: get("bilibili_cookie"),
            soop_cookie: get("soop_cookie"),
            pandatv_cookie: get("pandatv_cookie"),
            soop_username: get("soop_username"),
            soop_password: get("soop_password"),
            platform_proxy_url: get("platform_proxy_url"),
            translate_api_key: get("translate_api_key"),
        }
    }

    pub fn load_rooms(&self) -> Vec<Room> {
        load_json_or_default(&self.paths.rooms_file)
    }

    pub fn save_rooms(&self, rooms: &[Room]) -> Result<()> {
        write_json_atomic(&self.paths.rooms_file, &rooms)
    }

    pub fn load_recordings(&self) -> Vec<Recording> {
        load_json_or_default(&self.paths.recordings_file)
    }

    pub fn save_recordings(&self, recordings: &[Recording]) -> Result<()> {
        write_json_atomic(&self.paths.recordings_file, &recordings)
    }
}

fn load_json_or_default<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    match fs::read_to_string(path) {
        Ok(raw) => match serde_json::from_str::<T>(&raw) {
            Ok(v) => v,
            Err(e) => {
                tracing::error!(path = %path.display(), error = %e, "状态文件无法解析，已备份后使用默认值");
                let _ = crate::recovery::backup_corrupt(path);
                T::default()
            }
        },
        Err(_) => T::default(),
    }
}

fn write_json_atomic<T: serde::Serialize>(path: &Path, value: &T) -> Result<()> {
    let data = serde_json::to_vec_pretty(value).context("序列化 JSON 失败")?;
    write_bytes_atomic(path, &data, false)
}

fn write_json_atomic_private<T: serde::Serialize>(path: &Path, value: &T) -> Result<()> {
    let data = serde_json::to_vec_pretty(value).context("序列化 JSON 失败")?;
    write_bytes_atomic(path, &data, true)
}

fn write_bytes_atomic(path: &Path, data: &[u8], private: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("创建目录失败：{}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
    {
        let mut file = fs::File::create(&tmp).with_context(|| format!("创建临时文件失败：{}", tmp.display()))?;
        file.write_all(data).with_context(|| format!("写入临时文件失败：{}", tmp.display()))?;
        file.sync_all().ok();
    }
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = private;
    fs::rename(&tmp, path).with_context(|| format!("原子替换文件失败：{}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_paths() -> AppPaths {
        use std::path::PathBuf;
        let base = std::env::temp_dir().join(format!("liverecsync-store-test-{}", uuid::Uuid::new_v4()));
        let data_dir = base.join("data");
        let recordings_dir = base.join("recordings");
        fs::create_dir_all(data_dir.join("logs")).unwrap();
        fs::create_dir_all(&recordings_dir).unwrap();
        AppPaths {
            key_file: data_dir.join("secrets.key"),
            settings_file: data_dir.join("settings.json"),
            secrets_file: data_dir.join("secrets.json"),
            rooms_file: data_dir.join("rooms.json"),
            recordings_file: data_dir.join("recordings.json"),
            data_dir: data_dir.clone(),
            recordings_dir,
            work_dir: PathBuf::new(),
            logs_dir: data_dir.join("logs"),
            covers_dir: data_dir.join("covers"),
            ffmpeg: "ffmpeg".into(),
            ffprobe: "ffprobe".into(),
            socket_path: None,
            tcp_addr: None,
            dev_bypass_auth: true,
            gateway_prefix: "/app/liverecsync".into(),
        }
    }

    #[test]
    fn secrets_are_encrypted_at_rest_and_roundtrip() {
        let paths = test_paths();
        let store = Store::load_or_create(paths.clone()).unwrap();
        let mut map = BTreeMap::new();
        map.insert("douyin_cookie".to_string(), "ttwid=very-secret".to_string());
        map.insert("soop_password".to_string(), "p@ssw0rd!".to_string());
        store.save_secret_map(&map).unwrap();
        let raw = fs::read_to_string(&paths.secrets_file).unwrap();
        assert!(!raw.contains("very-secret"));
        assert!(!raw.contains("p@ssw0rd!"));
        let loaded = store.load_secret_map();
        assert_eq!(loaded.get("douyin_cookie").unwrap(), "ttwid=very-secret");
        assert_eq!(loaded.get("soop_password").unwrap(), "p@ssw0rd!");
        let creds = Store::credentials_from_map(&loaded);
        assert_eq!(creds.soop_password.as_deref(), Some("p@ssw0rd!"));
        let _ = fs::remove_dir_all(paths.data_dir.parent().unwrap());
    }

    #[test]
    fn settings_roundtrip_defaults() {
        let paths = test_paths();
        let store = Store::load_or_create(paths.clone()).unwrap();
        let s = store.load_settings();
        assert_eq!(s.min_free_gb, 10.0);
        assert_eq!(s.segment_minutes, 60);
        assert_eq!(s.poll_interval_secs, 300);
        assert_eq!(s.detection_concurrency, 3);
        assert!(!s.keep_ts);
        let _ = fs::remove_dir_all(paths.data_dir.parent().unwrap());
    }

    #[test]
    fn old_default_poll_interval_is_migrated_once_to_global_defaults() {
        let paths = test_paths();
        let store = Store::load_or_create(paths.clone()).unwrap();
        // Simulate a pre-1.1.2 settings.json: old key set still has the old default 30
        // and the new detection_concurrency key is absent.
        let mut legacy = serde_json::to_value(Settings::default()).unwrap();
        legacy["poll_interval_secs"] = serde_json::json!(30);
        legacy.as_object_mut().unwrap().remove("detection_concurrency");
        fs::write(&paths.settings_file, serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();

        let migrated = store.load_settings();
        assert_eq!(migrated.poll_interval_secs, 300);
        assert_eq!(migrated.detection_concurrency, 3);
        // The migrated file now carries detection_concurrency. Choosing 30 explicitly
        // afterwards must survive the next restart unchanged.
        let mut explicit = migrated.clone();
        explicit.poll_interval_secs = 30;
        store.save_settings(&explicit).unwrap();
        let reloaded = store.load_settings();
        assert_eq!(reloaded.poll_interval_secs, 30);
        assert_eq!(reloaded.detection_concurrency, 3);
        let _ = fs::remove_dir_all(paths.data_dir.parent().unwrap());
    }

    #[test]
    fn custom_poll_interval_is_preserved_when_upgrading_settings() {
        let paths = test_paths();
        let store = Store::load_or_create(paths.clone()).unwrap();
        let mut legacy = serde_json::to_value(Settings::default()).unwrap();
        legacy["poll_interval_secs"] = serde_json::json!(120);
        legacy.as_object_mut().unwrap().remove("detection_concurrency");
        fs::write(&paths.settings_file, serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();

        let migrated = store.load_settings();
        assert_eq!(migrated.poll_interval_secs, 120);
        assert_eq!(migrated.detection_concurrency, 3);
        let _ = fs::remove_dir_all(paths.data_dir.parent().unwrap());
    }
}
