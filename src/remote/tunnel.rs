//! Local Hysteria 2 client process helpers.

use std::fs;
use std::path::Path;
use std::process::Stdio;

use tokio::process::{Child, Command};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};

use super::bundle::render_hysteria_client_yaml;
use super::models::{RemoteHost, RemoteHostSecrets};
use super::store::RemoteStore;

pub fn pick_free_local_port() -> Result<u16, String> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| format!("申请本地隧道端口失败：{e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    drop(listener);
    Ok(port)
}

pub fn write_ca_file(store: &RemoteStore, host_id: &str, pem: &str) -> Result<std::path::PathBuf, String> {
    let dir = store.root.join("hosts").join(host_id);
    fs::create_dir_all(&dir).map_err(|e| format!("创建主机配置目录失败：{e}"))?;
    let path = dir.join("ca.crt");
    fs::write(&path, pem).map_err(|e| format!("写入 CA 证书失败：{e}"))?;
    Ok(path)
}

pub fn write_client_config(
    store: &RemoteStore,
    host: &RemoteHost,
    secrets: &RemoteHostSecrets,
    local_port: u16,
) -> Result<std::path::PathBuf, String> {
    let ca_path = write_ca_file(store, &host.id, &secrets.ca_cert_pem)?;
    let cfg_path = store.client_config_path(&host.id);
    let body = render_hysteria_client_yaml(host, secrets, local_port, &ca_path);
    fs::write(&cfg_path, body).map_err(|e| format!("写入 Hysteria 客户端配置失败：{e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&cfg_path, fs::Permissions::from_mode(0o600));
    }
    Ok(cfg_path)
}

pub fn spawn_client(
    binary: &Path,
    config_path: &Path,
    log_path: &Path,
) -> Result<Child, String> {
    if !binary.is_file() {
        return Err(format!(
            "缺少本地 Hysteria 客户端组件：{}；请先准备远程组件",
            binary.display()
        ));
    }
    if let Some(parent) = log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut cmd = Command::new(binary);
    cmd.args(["client", "-c"])
        .arg(config_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY")
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .env_remove("all_proxy");
    let mut child = cmd.spawn().map_err(|e| format!("启动 Hysteria 客户端失败：{e}"))?;
    if let Some(out) = child.stdout.take() {
        spawn_log_pump(out, log_path.to_path_buf());
    }
    if let Some(err) = child.stderr.take() {
        spawn_log_pump(err, log_path.to_path_buf());
    }
    Ok(child)
}

fn spawn_log_pump<R: AsyncRead + Unpin + Send + 'static>(reader: R, path: std::path::PathBuf) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            crate::log_utils::append_line(
                &path,
                &line,
                crate::log_utils::DEFAULT_LOG_ROTATE_BYTES,
                crate::log_utils::DEFAULT_LOG_KEEP_FILES,
            );
        }
    });
}

pub async fn stop_child(child: &mut Child) {
    let _ = child.start_kill();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), child.wait()).await;
}
