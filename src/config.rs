//! Runtime paths and environment resolution for FNOS and local development.

use anyhow::{Context, Result};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct AppPaths {
    pub data_dir: PathBuf,
    pub recordings_dir: PathBuf,
    pub work_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub covers_dir: PathBuf,
    pub key_file: PathBuf,
    pub settings_file: PathBuf,
    pub secrets_file: PathBuf,
    pub rooms_file: PathBuf,
    pub recordings_file: PathBuf,
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    pub socket_path: Option<PathBuf>,
    pub tcp_addr: Option<String>,
    pub dev_bypass_auth: bool,
    pub gateway_prefix: String,
}

fn env_nonempty(key: &str) -> Option<String> {
    env::var(key).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

impl AppPaths {
    pub fn from_env() -> Result<Self> {
        let data_dir = env_nonempty("LIVERECSYNC_DATA_DIR")
            .or_else(|| env_nonempty("TRIM_PKGVAR"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("./var"));
        let data_dir = data_dir.canonicalize_existing_or_self();

        let recordings_dir = if let Some(v) = env_nonempty("LIVERECSYNC_RECORDINGS_DIR") {
            PathBuf::from(v)
        } else if let Some(paths) = env_nonempty("TRIM_DATA_SHARE_PATHS") {
            paths
                .split(':')
                .map(str::trim)
                .find(|p| !p.is_empty())
                .map(PathBuf::from)
                .ok_or_else(|| anyhow::anyhow!("TRIM_DATA_SHARE_PATHS 为空，无法确定录像目录"))?
        } else {
            data_dir.join("recordings")
        };

        let logs_dir = data_dir.join("logs");
        let covers_dir = data_dir.join("covers");
        for dir in [&data_dir, &recordings_dir, &logs_dir, &covers_dir] {
            fs::create_dir_all(dir).with_context(|| format!("创建目录失败：{}", dir.display()))?;
        }

        let app_dest = env_nonempty("TRIM_APPDEST").map(PathBuf::from);
        let ffmpeg = if let Some(p) = env_nonempty("LIVERECSYNC_FFMPEG") {
            PathBuf::from(p)
        } else if let Some(dest) = &app_dest {
            let bundled = dest.join("bin/ffmpeg");
            if bundled.exists() {
                bundled
            } else if Path::new("/usr/bin/ffmpeg").exists() {
                PathBuf::from("/usr/bin/ffmpeg")
            } else {
                PathBuf::from("ffmpeg")
            }
        } else {
            PathBuf::from("ffmpeg")
        };
        let ffprobe = if let Some(p) = env_nonempty("LIVERECSYNC_FFPROBE") {
            PathBuf::from(p)
        } else {
            let sibling = ffmpeg.parent().map(|p| p.join("ffprobe")).filter(|p| p.exists());
            match sibling {
                Some(p) => p,
                None if Path::new("/usr/bin/ffprobe").exists() => PathBuf::from("/usr/bin/ffprobe"),
                None => PathBuf::from("ffprobe"),
            }
        };

        let socket_path = env_nonempty("LIVERECSYNC_SOCKET")
            .map(PathBuf::from)
            .or_else(|| app_dest.map(|d| d.join("app.sock")));
        let tcp_addr = env_nonempty("LIVERECSYNC_TCP_ADDR");
        let dev_bypass_auth = matches!(
            env_nonempty("LIVERECSYNC_DEV_BYPASS_AUTH").as_deref(),
            Some("1") | Some("true") | Some("TRUE")
        );
        let gateway_prefix = env_nonempty("LIVERECSYNC_PREFIX").unwrap_or_else(|| "/app/liverecsync".to_string());
        let gateway_prefix = format!("/{}", gateway_prefix.trim_matches('/'));

        let key_file = data_dir.join("secrets.key");
        let settings_file = data_dir.join("settings.json");
        let secrets_file = data_dir.join("secrets.json");
        let rooms_file = data_dir.join("rooms.json");
        let recordings_file = data_dir.join("recordings.json");

        Ok(Self {
            data_dir,
            recordings_dir,
            // Direct-output recording (0.4.0+) no longer creates or uses a `.work` directory.
            work_dir: PathBuf::new(),
            logs_dir,
            covers_dir,
            key_file,
            settings_file,
            secrets_file,
            rooms_file,
            recordings_file,
            ffmpeg,
            ffprobe,
            socket_path,
            tcp_addr,
            dev_bypass_auth,
            gateway_prefix,
        })
    }

    pub fn app_log(&self) -> PathBuf {
        self.logs_dir.join("app.log")
    }

    pub fn room_log(&self, room_id: u64) -> PathBuf {
        self.logs_dir.join(format!("room-{room_id}.log"))
    }
}

trait CanonicalizeOrSelf {
    fn canonicalize_existing_or_self(&self) -> PathBuf;
}

impl CanonicalizeOrSelf for PathBuf {
    fn canonicalize_existing_or_self(&self) -> PathBuf {
        fs::canonicalize(self).unwrap_or_else(|_| {
            if self.is_absolute() {
                self.clone()
            } else {
                env::current_dir().map(|cwd| cwd.join(self)).unwrap_or_else(|_| self.clone())
            }
        })
    }
}

/// Canonicalise a path that may not exist yet by canonicalising its nearest existing ancestor.
pub fn canonicalize_allow_missing(path: &Path) -> Result<PathBuf> {
    let mut missing = Vec::new();
    let mut current = path.to_path_buf();
    loop {
        if current.exists() {
            let mut base = fs::canonicalize(&current).with_context(|| format!("规范化路径失败：{}", current.display()))?;
            for part in missing.iter().rev() {
                base.push(part);
            }
            return Ok(base);
        }
        match current.file_name() {
            Some(name) => {
                missing.push(name.to_os_string());
                if !current.pop() {
                    anyhow::bail!("路径没有可用的上级目录：{}", path.display());
                }
            }
            None => anyhow::bail!("路径无效：{}", path.display()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalize_missing_leaf_under_temp() {
        let base = std::env::temp_dir().join(format!("liverecsync-path-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&base).unwrap();
        let child = base.join("a/b/c.txt");
        let c = canonicalize_allow_missing(&child).unwrap();
        assert!(c.ends_with("a/b/c.txt"));
        let _ = fs::remove_dir_all(&base);
    }
}
