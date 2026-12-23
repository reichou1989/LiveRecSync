//! Runtime component download/cache for Hysteria 2 and FFmpeg/ffprobe.
//! FPK no longer ships the large binaries; each host downloads and verifies them on demand.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use sha2::{Digest, Sha256};

const HYSTERIA_LATEST_PAGE: &str = "https://github.com/HyNetworks/hysteria/releases/latest";
const HYSTERIA_DOWNLOAD_PREFIX: &str = "https://github.com/HyNetworks/hysteria/releases/download/app/v";
const BTBN_BASE: &str = "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/latest";
const BTBN_ASSETS_PAGE: &str = "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/expanded_assets/latest";

#[derive(Clone, Debug)]
pub struct ComponentCache {
    pub dir: PathBuf,
}

fn install_lock(kind: &'static str) -> &'static tokio::sync::Mutex<()> {
    static HYSTERIA: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    static FFMPEG: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    match kind {
        "hysteria" => HYSTERIA.get_or_init(|| tokio::sync::Mutex::new(())),
        _ => FFMPEG.get_or_init(|| tokio::sync::Mutex::new(())),
    }
}

fn sha256_file_hex(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    Some(hex::encode(Sha256::digest(&bytes)))
}

/// Extract an FFmpeg `.tar.xz` archive. GNU tar/busybox tar delegate `.xz` decompression to the
/// external `xz` binary, which is absent on some minimal server images. Prefer `tar -xJf`, then
/// fall back to Python's standard-library `lzma` + uncompressed `tar -xf` when `xz` is missing.
async fn extract_tar_xz(archive: &Path, dest: &Path) -> Result<(), String> {
    extract_tar_xz_with_path(archive, dest, None).await
}

async fn extract_tar_xz_with_path(archive: &Path, dest: &Path, path_override: Option<&Path>) -> Result<(), String> {
    let apply_path = |cmd: &mut tokio::process::Command| {
        if let Some(path) = path_override {
            cmd.env("PATH", path);
        }
    };
    let mut primary_cmd = tokio::process::Command::new("tar");
    primary_cmd.args(["-xJf"]).arg(archive).arg("-C").arg(dest);
    apply_path(&mut primary_cmd);
    let primary = primary_cmd.output().await;
    match primary {
        Ok(out) if out.status.success() => return Ok(()),
        Ok(out) => {
            let first_err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let tar_path = archive.with_extension("tar");
            let mut py_cmd = tokio::process::Command::new("python3");
            py_cmd
                .args(["-c", "import lzma,sys; open(sys.argv[2],'wb').write(lzma.open(sys.argv[1],'rb').read())"])
                .arg(archive)
                .arg(&tar_path);
            apply_path(&mut py_cmd);
            let py = py_cmd.output().await;
            if let Ok(pyout) = py {
                if pyout.status.success() && tar_path.is_file() {
                    let mut tar_cmd = tokio::process::Command::new("tar");
                    tar_cmd.args(["-xf"]).arg(&tar_path).arg("-C").arg(dest);
                    apply_path(&mut tar_cmd);
                    let extracted = tar_cmd.output().await;
                    let _ = fs::remove_file(&tar_path);
                    if let Ok(tout) = extracted {
                        if tout.status.success() {
                            tracing::info!("系统缺少 xz，已通过 Python lzma 回退解压 FFmpeg 归档");
                            return Ok(());
                        }
                    }
                }
            }
            let _ = fs::remove_file(&tar_path);
            let lower = first_err.to_ascii_lowercase();
            let hint = if first_err.contains("xz") || lower.contains("not found") || lower.contains("no such file") {
                "；请安装 xz 解压工具（Debian/Ubuntu: xz-utils，RHEL/Fedora/Alpine: xz），或重新运行最新 install-agent.sh"
            } else {
                ""
            };
            Err(format!("解压 FFmpeg 失败：{first_err}{hint}"))
        }
        Err(e) => Err(format!("解压 FFmpeg 失败：{e}")),
    }
}

fn verify_manifest(dir: &Path, names: &[&str]) -> bool {
    let Ok(raw) = fs::read_to_string(dir.join(".sha256")) else { return false };
    for name in names {
        let expected = raw.lines().find_map(|line| {
            let mut parts = line.split_whitespace();
            let hash = parts.next()?;
            let file = parts.next()?.trim_start_matches('*');
            (file == *name && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()))
                .then(|| hash.to_ascii_lowercase())
        });
        let Some(expected) = expected else { return false };
        let Some(actual) = sha256_file_hex(&dir.join(name)) else { return false };
        if actual != expected {
            return false;
        }
    }
    true
}

fn write_manifest(dir: &Path, names: &[&str]) -> Result<(), String> {
    let mut text = String::new();
    for name in names {
        let hash = sha256_file_hex(&dir.join(name)).ok_or_else(|| format!("无法读取组件 {name} 以生成校验记录"))?;
        text.push_str(&format!("{hash}  {name}\n"));
    }
    fs::write(dir.join(".sha256"), text).map_err(|e| e.to_string())
}

fn newest_version_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root) else { return Vec::new() };
    let mut dirs: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if !path.is_dir() {
                return None;
            }
            let name = e.file_name().to_string_lossy().to_string();
            if crate::version_utils::version_parts(&name).is_empty() {
                return None;
            }
            Some((name, path))
        })
        .collect();
    dirs.sort_by(|a, b| {
        if crate::version_utils::version_lt(&a.0, &b.0) {
            std::cmp::Ordering::Greater
        } else if crate::version_utils::version_lt(&b.0, &a.0) {
            std::cmp::Ordering::Less
        } else {
            b.0.cmp(&a.0)
        }
    });
    dirs.into_iter().map(|(_, p)| p).collect()
}

impl ComponentCache {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn client() -> Result<reqwest::Client, String> {
        use std::sync::OnceLock;
        static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
        if let Some(v) = CLIENT.get() { return v.clone(); }
        let built = (|| {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(120))
                .user_agent("liverecsync-components")
                .build()
                .map_err(|e| format!("初始化组件下载 HTTP 客户端失败：{e}"))
        })();
        let _ = CLIENT.set(built.clone());
        built
    }

    pub fn hysteria_dir(&self, version: &str) -> PathBuf {
        self.dir.join("hysteria").join(version)
    }

    pub fn ffmpeg_dir(&self, version: &str) -> PathBuf {
        self.dir.join("ffmpeg").join(version)
    }

    /// Find an already verified local Hysteria binary. Preference: explicit env, versioned cache, legacy assets.
    pub fn find_hysteria(&self, legacy_assets: Option<&Path>) -> Option<PathBuf> {
        if let Ok(p) = std::env::var("LIVERECSYNC_HYSTERIA") {
            let path = PathBuf::from(p.trim());
            if path.is_file() {
                return Some(path);
            }
        }
        for d in newest_version_dirs(&self.dir.join("hysteria")) {
            let p = d.join("hysteria");
            if p.is_file() && verify_manifest(&d, &["hysteria"]) {
                return Some(p);
            }
        }
        if let Some(assets) = legacy_assets {
            let p = assets.join("hysteria");
            if p.is_file() {
                return Some(p);
            }
        }
        None
    }

    pub fn find_hysteria_version(&self, version: &str) -> Option<PathBuf> {
        let dir = self.hysteria_dir(version);
        let path = dir.join("hysteria");
        if path.is_file() && verify_manifest(&dir, &["hysteria"]) { Some(path) } else { None }
    }

    pub fn find_ffmpeg(&self, legacy_assets: Option<&Path>) -> Option<(PathBuf, PathBuf)> {
        for d in newest_version_dirs(&self.dir.join("ffmpeg")) {
            let ff = d.join("ffmpeg");
            let fp = d.join("ffprobe");
            if ff.is_file() && fp.is_file() && verify_manifest(&d, &["ffmpeg", "ffprobe"]) {
                return Some((ff, fp));
            }
        }
        if let Some(assets) = legacy_assets {
            let ff = assets.join("ffmpeg");
            let fp = assets.join("ffprobe");
            if ff.is_file() && fp.is_file() {
                return Some((ff, fp));
            }
        }
        None
    }

    pub fn find_ffmpeg_version(&self, version: &str) -> Option<(PathBuf, PathBuf)> {
        let target = self.ffmpeg_dir(version);
        let ff = target.join("ffmpeg");
        let fp = target.join("ffprobe");
        if ff.is_file() && fp.is_file() && verify_manifest(&target, &["ffmpeg", "ffprobe"]) {
            Some((ff, fp))
        } else {
            None
        }
    }

    async fn download_bytes(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, String> {
        let resp = client.get(url).send().await.map_err(|e| format!("下载请求失败 {url}：{e}"))?;
        if !resp.status().is_success() {
            return Err(format!("下载失败 HTTP {}：{url}", resp.status()));
        }
        Ok(resp.bytes().await.map_err(|e| format!("读取下载内容失败：{e}"))?.to_vec())
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    async fn latest_hysteria(client: &reqwest::Client) -> Result<String, String> {
        let resp = client.get(HYSTERIA_LATEST_PAGE).send().await.map_err(|e| format!("Hysteria Releases 请求失败：{e}"))?;
        if !resp.status().is_success() {
            return Err(format!("Hysteria Releases HTTP {}", resp.status()));
        }
        let path = resp.url().path().to_string();
        let version = path.rsplit('/').next().unwrap_or("").trim_start_matches('v').to_string();
        if version.is_empty() || !version.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) {
            return Err(format!("无法解析 Hysteria 版本：{path}"));
        }
        Ok(version)
    }

    async fn latest_btbn(client: &reqwest::Client) -> Result<String, String> {
        let html = String::from_utf8_lossy(&Self::download_bytes(client, BTBN_ASSETS_PAGE).await?).to_string();
        parse_btbn_latest(&html).ok_or_else(|| "未找到 BtbN Linux GPL 静态包".to_string())
    }

    /// Ensure a Hysteria binary exists in cache. Downloads latest stable when missing.
    pub async fn ensure_hysteria(&self, legacy_assets: Option<&Path>) -> Result<PathBuf, String> {
        if let Some(p) = self.find_hysteria(legacy_assets) {
            return Ok(p);
        }
        let _guard = install_lock("hysteria").lock().await;
        if let Some(p) = self.find_hysteria(legacy_assets) {
            return Ok(p);
        }
        let client = Self::client()?;
        let version = Self::latest_hysteria(&client).await?;
        self.install_hysteria_version(&client, &version).await
    }

    /// Update flow: resolve the latest release, verify the exact versioned cache,
    /// and download it when missing. Never silently returns an older cached build.
    pub async fn ensure_hysteria_latest(&self) -> Result<PathBuf, String> {
        let _guard = install_lock("hysteria").lock().await;
        let client = Self::client()?;
        let version = Self::latest_hysteria(&client).await?;
        if let Some(bin) = self.find_hysteria_version(&version) {
            return Ok(bin);
        }
        self.install_hysteria_version(&client, &version).await
    }

    /// Forced reset: always re-download the latest official Hysteria into a temporary
    /// file and atomically replace any existing cache copy of the same version.
    pub async fn download_hysteria_latest(&self) -> Result<PathBuf, String> {
        let _guard = install_lock("hysteria").lock().await;
        let client = Self::client()?;
        let version = Self::latest_hysteria(&client).await?;
        self.install_hysteria_version(&client, &version).await
    }

    async fn install_hysteria_version(&self, client: &reqwest::Client, version: &str) -> Result<PathBuf, String> {
        let target = self.hysteria_dir(version);
        let bin = target.join("hysteria");
        let url = format!("{HYSTERIA_DOWNLOAD_PREFIX}{version}/hysteria-linux-amd64");
        let hashes_url = format!("{HYSTERIA_DOWNLOAD_PREFIX}{version}/hashes.txt");
        let hashes = String::from_utf8_lossy(&Self::download_bytes(client, &hashes_url).await?).to_string();
        let expected = parse_checksum_line(&hashes, "hysteria-linux-amd64")
            .ok_or_else(|| format!("Hysteria hashes.txt 中未找到 hysteria-linux-amd64 校验值（版本 {version}）"))?;
        let bytes = Self::download_bytes(client, &url).await?;
        if bytes.len() < 1024 * 1024 {
            return Err("Hysteria 下载内容异常（过小）".into());
        }
        let actual = Self::sha256_hex(&bytes);
        if !actual.eq_ignore_ascii_case(&expected) {
            return Err(format!("Hysteria 下载校验失败：期望 {expected}，实际 {actual}"));
        }
        fs::create_dir_all(&target).map_err(|e| e.to_string())?;
        let tmp = target.join(format!(
            ".hysteria.{}.{}.part",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755));
        }
        fs::rename(&tmp, &bin).map_err(|e| e.to_string())?;
        write_manifest(&target, &["hysteria"])?;
        Ok(bin)
    }

    /// Ensure ffmpeg and ffprobe exist in cache. Downloads BtbN stable GPL build and verifies checksum.
    pub async fn ensure_ffmpeg(&self, legacy_assets: Option<&Path>) -> Result<(PathBuf, PathBuf), String> {
        if let Some(pair) = self.find_ffmpeg(legacy_assets) {
            return Ok(pair);
        }
        let _guard = install_lock("ffmpeg").lock().await;
        if let Some(pair) = self.find_ffmpeg(legacy_assets) {
            return Ok(pair);
        }
        let client = Self::client()?;
        let version = Self::latest_btbn(&client).await?;
        self.install_ffmpeg_version(&client, &version, false).await
    }

    /// Update flow: force resolving the latest BtbN GPL build and use only the
    /// cache directory matching that version, so an old cache cannot mask an update.
    pub async fn ensure_ffmpeg_latest(&self) -> Result<(PathBuf, PathBuf), String> {
        let _guard = install_lock("ffmpeg").lock().await;
        let client = Self::client()?;
        let version = Self::latest_btbn(&client).await?;
        if let Some(pair) = self.find_ffmpeg_version(&version) {
            return Ok(pair);
        }
        self.install_ffmpeg_version(&client, &version, true).await
    }

    async fn install_ffmpeg_version(
        &self,
        client: &reqwest::Client,
        version: &str,
        force: bool,
    ) -> Result<(PathBuf, PathBuf), String> {
        let target = self.ffmpeg_dir(version);
        let ff = target.join("ffmpeg");
        let fp = target.join("ffprobe");
        if !force && ff.is_file() && fp.is_file() && verify_manifest(&target, &["ffmpeg", "ffprobe"]) {
            return Ok((ff, fp));
        }
        let filename = format!("ffmpeg-n{version}-latest-linux64-gpl-{version}.tar.xz");
        let archive_url = format!("{BTBN_BASE}/{filename}");
        let checksums_url = format!("{BTBN_BASE}/checksums.sha256");
        let checksums = String::from_utf8_lossy(&Self::download_bytes(client, &checksums_url).await?).to_string();
        let expected = parse_checksum_line(&checksums, &filename).ok_or_else(|| format!("BtbN checksums.sha256 未找到 {filename}"))?;
        let archive = Self::download_bytes(client, &archive_url).await?;
        let actual = Self::sha256_hex(&archive);
        if !actual.eq_ignore_ascii_case(&expected) {
            return Err(format!("FFmpeg 下载校验失败：期望 {expected}，实际 {actual}"));
        }
        let tmpdir = self.dir.join("ffmpeg").join(format!(
            ".tmp-{version}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&tmpdir).map_err(|e| e.to_string())?;
        let archive_path = tmpdir.join(&filename);
        fs::write(&archive_path, &archive).map_err(|e| e.to_string())?;
        if let Err(err) = extract_tar_xz(&archive_path, &tmpdir).await {
            let _ = fs::remove_dir_all(&tmpdir);
            return Err(err);
        }
        let mut found_ff = None;
        let mut found_fp = None;
        if let Ok(entries) = fs::read_dir(&tmpdir) {
            for entry in entries.flatten() {
                let bin_dir = entry.path().join("bin");
                if bin_dir.join("ffmpeg").is_file() && bin_dir.join("ffprobe").is_file() {
                    found_ff = Some(bin_dir.join("ffmpeg"));
                    found_fp = Some(bin_dir.join("ffprobe"));
                    break;
                }
            }
        }
        let (Some(src_ff), Some(src_fp)) = (found_ff, found_fp) else {
            let _ = fs::remove_dir_all(&tmpdir);
            return Err("FFmpeg 解压后未找到 ffmpeg/ffprobe".into());
        };
        fs::create_dir_all(&target).map_err(|e| e.to_string())?;
        let tmp_ff = target.join(format!(".ffmpeg.{}.{}", std::process::id(), uuid::Uuid::new_v4().simple()));
        let tmp_fp = target.join(format!(".ffprobe.{}.{}", std::process::id(), uuid::Uuid::new_v4().simple()));
        fs::copy(&src_ff, &tmp_ff).map_err(|e| e.to_string())?;
        fs::copy(&src_fp, &tmp_fp).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp_ff, fs::Permissions::from_mode(0o755));
            let _ = fs::set_permissions(&tmp_fp, fs::Permissions::from_mode(0o755));
        }
        fs::rename(&tmp_ff, &ff).map_err(|e| e.to_string())?;
        fs::rename(&tmp_fp, &fp).map_err(|e| e.to_string())?;
        write_manifest(&target, &["ffmpeg", "ffprobe"])?;
        let _ = fs::remove_dir_all(&tmpdir);
        Ok((ff, fp))
    }

    /// Ensure both Hysteria and FFmpeg components are available, returning their paths.
    pub async fn ensure_all(&self, legacy_assets: Option<&Path>) -> Result<(PathBuf, PathBuf, PathBuf), String> {
        let hy = self.ensure_hysteria(legacy_assets).await?;
        let (ff, fp) = self.ensure_ffmpeg(legacy_assets).await?;
        Ok((hy, ff, fp))
    }
}

fn parse_checksum_line(text: &str, filename: &str) -> Option<String> {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(name) = parts.next() else { continue };
        let name = name.trim_start_matches('*');
        if name == filename || name.ends_with(&format!("/{filename}")) {
            if hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
                return Some(hash.to_string());
            }
        }
    }
    None
}

pub fn parse_btbn_latest(html: &str) -> Option<String> {
    let mut best: (u64, u64) = (0, 0);
    let mut rest = html;
    while let Some(pos) = rest.find("ffmpeg-n") {
        rest = &rest[pos + "ffmpeg-n".len()..];
        let Some(ver_dash) = rest.find("-latest-linux64-gpl-") else { continue };
        let ver = &rest[..ver_dash];
        let after = &rest[ver_dash + "-latest-linux64-gpl-".len()..];
        if after.starts_with("shared") {
            continue;
        }
        let mut parts = ver.split('.');
        let major = parts.next().and_then(|x| x.parse::<u64>().ok());
        let minor = parts.next().and_then(|x| x.parse::<u64>().ok());
        if let (Some(major), Some(minor)) = (major, minor) {
            if (major, minor) > best {
                best = (major, minor);
            }
        }
    }
    if best == (0, 0) { None } else { Some(format!("{}.{}", best.0, best.1)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_checksum_lines_and_btbn_version() {
        let name = "ffmpeg-n9.1-latest-linux64-gpl-9.1.tar.xz";
        let text = format!("{}  {}\n", "a".repeat(64), name);
        assert_eq!(parse_checksum_line(&text, name), Some("a".repeat(64)));
        assert!(parse_checksum_line(&text, "other.tar.xz").is_none());
        assert_eq!(parse_btbn_latest("ffmpeg-n9.1-latest-linux64-gpl-9.1.tar.xz ffmpeg-n9.1-latest-linux64-gpl-shared-9.1.tar.xz").as_deref(), Some("9.1"));
    }

    #[test]
    fn newest_version_dirs_uses_numeric_version_order() {
        let base = std::env::temp_dir().join(format!("lr-components-order-{}", uuid::Uuid::new_v4().simple()));
        for name in ["2.9.0", "2.14.1", "2.10.0", "not-a-version"] {
            std::fs::create_dir_all(base.join(name)).unwrap();
        }
        let dirs = newest_version_dirs(&base);
        let names: Vec<String> = dirs
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names.first().map(String::as_str), Some("2.14.1"));
        assert!(names.iter().position(|n| n == "2.10.0") < names.iter().position(|n| n == "2.9.0"));
        assert!(!names.iter().any(|n| n == "not-a-version"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn extracts_tar_xz_via_python_when_system_xz_missing() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let base = std::env::temp_dir().join(format!("lr-tarx-test-{}", uuid::Uuid::new_v4().simple()));
            let src = base.join("src");
            fs::create_dir_all(src.join("bundle/bin")).unwrap();
            fs::write(src.join("bundle/bin/ffmpeg"), b"fake-ffmpeg").unwrap();
            let archive = base.join("ffmpeg-test.tar.xz");
            let status = tokio::process::Command::new("tar")
                .args(["-cJf"])
                .arg(&archive)
                .arg("-C")
                .arg(&src)
                .arg("bundle")
                .status()
                .await
                .unwrap();
            assert!(status.success(), "creating the test .tar.xz fixture requires xz in the build environment");

            let fake_path = base.join("path");
            fs::create_dir_all(&fake_path).unwrap();
            let tar_wrapper = fake_path.join("tar");
            fs::write(
                &tar_wrapper,
                "#!/bin/sh\ncase \" $* \" in\n  *\" -xJf \"*) echo 'tar (child): xz: Cannot exec: No such file or directory' >&2; exit 2 ;;\nesac\nexec /usr/bin/tar \"$@\"\n",
            )
            .unwrap();
            fs::set_permissions(&tar_wrapper, fs::Permissions::from_mode(0o755)).unwrap();
            let py = tokio::process::Command::new("sh")
                .args(["-c", "command -v python3"])
                .output()
                .await
                .unwrap();
            let py = String::from_utf8_lossy(&py.stdout).trim().to_string();
            assert!(!py.is_empty(), "python3 is required for the lzma fallback test");
            std::os::unix::fs::symlink(&py, fake_path.join("python3")).unwrap();

            let dest = base.join("out");
            fs::create_dir_all(&dest).unwrap();
            let result = extract_tar_xz_with_path(&archive, &dest, Some(&fake_path)).await;
            assert!(result.is_ok(), "fallback extraction failed: {result:?}");
            assert_eq!(fs::read(dest.join("bundle/bin/ffmpeg")).unwrap(), b"fake-ffmpeg");
            let _ = fs::remove_dir_all(&base);
        }
    }
}
