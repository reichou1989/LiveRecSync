//! Dedicated Linux x86_64 remote recording Agent binary.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};
use tracing_subscriber::fmt::MakeWriter;

use liverecsync::models::AGENT_VERSION;
use liverecsync::remote::bundle::REMOTE_ROOT;
use liverecsync::remote::protocol::{AgentFileConfig, AgentHysteriaConfig};
use liverecsync::remote_agent::api::router;
use liverecsync::remote_agent::firewall::apply_hysteria_network;
use liverecsync::remote_agent::record::{AgentPaths, AgentState};

#[derive(Clone)]
struct FileLog(Arc<PathBuf>);

impl<'a> MakeWriter<'a> for FileLog {
    type Writer = FileLog;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl Write for FileLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut file = OpenOptions::new().create(true).append(true).open(self.0.as_path())?;
        file.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn init_logging(path: &std::path::Path) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if OpenOptions::new().create(true).append(true).open(path).is_ok() {
        let writer = FileLog(Arc::new(path.to_path_buf()));
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
            )
            .with_ansi(false)
            .with_writer(writer)
            .try_init();
    }
}

fn rotate_task_log(path: &std::path::Path, keep_files_total: usize) {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("task.log");
    let archives = keep_files_total.saturating_sub(1).min(10);
    if archives == 0 {
        // One total slot: rotating means starting the active file over in place.
        let _ = OpenOptions::new().write(true).truncate(true).open(path);
        return;
    }
    for i in (1..=archives).rev() {
        let dst = path.with_file_name(format!("{name}.{i}"));
        let src = if i == 1 { path.to_path_buf() } else { path.with_file_name(format!("{name}.{}", i - 1)) };
        if i == archives && dst.exists() {
            let _ = std::fs::remove_file(&dst);
        }
        if src.exists() {
            let _ = std::fs::rename(&src, &dst);
        }
    }
}

/// Write one complete sanitized line. Redaction happens BEFORE bytes reach disk;
/// CR/LF are normalized into real rows and very long terminal progress lines are
/// bounded so the panel can always render them without a giant wall of text.
fn emit_task_log_line(
    writer: &mut std::fs::File,
    size: &mut u64,
    raw: &[u8],
    too_long: bool,
) {
    let text = String::from_utf8_lossy(raw);
    let clean = liverecsync::log_utils::strip_ansi(text.trim_end_matches(['\r', '\n']));
    let clean = clean.trim_end();
    if clean.is_empty() { return; }
    let mut redacted = liverecsync::logging::redact(clean);
    if too_long {
        let mut shortened: String = redacted.chars().take(32768).collect();
        shortened.push_str(" …[单行过长已截断]");
        redacted = shortened;
    }
    let out = format!("{redacted}\n");
    if writer.write_all(out.as_bytes()).is_err() {
        // Keep draining FFmpeg stderr even if the log file is temporarily unwritable.
        return;
    }
    *size = size.saturating_add(out.len() as u64);
}

/// Independent per-task log keeper process. It remains alive across Agent hot
/// upgrades (systemd `KillMode=process` keeps child processes) and reads FFmpeg
/// stderr through a pipe, writing bounded rolling files owned by this process.
fn run_task_log_helper(args: &[String]) -> i32 {
    let Some((log_arg, cmd)) = args.split_first() else { return 2 };
    let Some((sep, ffmpeg_args)) = cmd.split_first() else { return 2 };
    if sep != "--" || ffmpeg_args.is_empty() {
        return 2;
    }
    let log_path = std::path::PathBuf::from(log_arg);
    if let Some(parent) = log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let policy_root = log_path.parent().and_then(|p| p.parent()).map(std::path::Path::to_path_buf);
    let policy = || policy_root.as_deref().map(liverecsync::remote::ui::load_policy).unwrap_or_default();
    let mut limits = policy();
    if fs::metadata(&log_path).map(|m| m.len() >= limits.max_file_bytes).unwrap_or(false) {
        rotate_task_log(&log_path, limits.keep_files);
    }
    let open_writer = || -> std::io::Result<std::fs::File> {
        OpenOptions::new().create(true).append(true).open(&log_path)
    };
    let mut writer = match open_writer() {
        Ok(f) => f,
        Err(_) => return 1,
    };
    let mut size = fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
    let mut child = match std::process::Command::new(&ffmpeg_args[0])
        .args(&ffmpeg_args[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(writer, "启动 FFmpeg 失败：{e}");
            return 1;
        }
    };
    // The Agent uses the real FFmpeg PID for /proc adoption and signals.
    println!("PID {}", child.id());
    let _ = std::io::stdout().flush();
    let mut stderr = match child.stderr.take() {
        Some(s) => s,
        None => return 1,
    };
    let mut buf = [0u8; 8192];
    let mut pending: Vec<u8> = Vec::new();
    let mut too_long = false;
    let rotate_and_reopen = |writer: &mut std::fs::File, log_path: &std::path::Path, limits: &mut liverecsync::remote::ui::TaskLogPolicy| -> bool {
        let _ = writer.flush();
        let _ = writer.flush();
        *limits = policy();
        rotate_task_log(log_path, limits.keep_files);
        match open_writer() {
            Ok(f) => { *writer = f; true }
            Err(_) => false,
        }
    };
    loop {
        match stderr.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                for &b in &buf[..n] {
                    if b == b'\n' || b == b'\r' {
                        if !pending.is_empty() {
                            emit_task_log_line(&mut writer, &mut size, &pending, too_long);
                            pending.clear();
                            too_long = false;
                            if size >= limits.max_file_bytes {
                                if !rotate_and_reopen(&mut writer, &log_path, &mut limits) { return 1; }
                                size = 0;
                            }
                        }
                    } else if b != 0 {
                        pending.push(b);
                        if pending.len() >= 393216 { too_long = true; }
                        if pending.len() >= 65536 && !too_long { pending.truncate(32768); too_long = true; }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    if !pending.is_empty() {
        emit_task_log_line(&mut writer, &mut size, &pending, too_long);
    }
    let _ = writer.flush();
    match child.wait() {
        Ok(status) => status.code().unwrap_or(1),
        Err(_) => 1,
    }
}

fn root_dir() -> PathBuf {
    std::env::var("LIVERECSYNC_AGENT_ROOT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(REMOTE_ROOT))
}

fn read_config(paths: &AgentPaths) -> Result<AgentFileConfig> {
    let raw = fs::read_to_string(paths.agent_config_file())
        .with_context(|| format!("读取 Agent 配置失败：{}", paths.agent_config_file().display()))?;
    serde_json::from_str(&raw).context("解析 Agent 配置失败")
}

async fn ensure_runtime_components(paths: &AgentPaths) -> Result<()> {
    let cache = liverecsync::remote::components::ComponentCache::new(paths.root.join("components"));
    let (hy, ff, fp) = cache.ensure_all(None).await.map_err(|e| anyhow::anyhow!(e))?;
    fs::create_dir_all(&paths.bin)?;
    for (name, src) in [("hysteria", hy), ("ffmpeg", ff), ("ffprobe", fp)] {
        let dest = paths.bin.join(name);
        if src != dest {
            let _ = fs::remove_file(&dest);
            fs::copy(&src, &dest).with_context(|| format!("复制组件 {name} 到 {}", dest.display()))?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o755));
        }
    }
    Ok(())
}

async fn handle_enroll_payload(
    code_state: &Arc<Mutex<Option<String>>>,
    paths: &AgentPaths,
    payload: serde_json::Value,
) -> (u16, serde_json::Value) {
    let supplied = payload.get("code").and_then(|v| v.as_str()).unwrap_or("");
    let ok = {
        let mut guard = code_state.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_deref() {
            Some(expected)
                if expected.len() == supplied.len()
                    && expected
                        .bytes()
                        .zip(supplied.bytes())
                        .fold(0u8, |a, (x, y)| a | (x ^ y))
                        == 0 =>
            {
                *guard = None;
                true
            }
            _ => false,
        }
    };
    if !ok {
        return (
            401,
            serde_json::json!({"ok": false, "error": "配对码无效或已过期"}),
        );
    }
    let s = |k: &str| payload.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let n = |k: &str, d: u64| payload.get(k).and_then(|v| v.as_u64()).unwrap_or(d);
    let host_name = s("host_name");
    let cfg = AgentFileConfig {
        root_dir: REMOTE_ROOT.into(),
        bind_addr: "127.0.0.1:17890".into(),
        agent_token: s("agent_token"),
        hysteria: AgentHysteriaConfig {
            listen_port: n("listen_port", 24443) as u16,
            hop_start: n("hop_start", 30000) as u16,
            hop_end: n("hop_end", 30100) as u16,
            hop_interval_secs: n("hop_interval_secs", 30),
            brutal_mbps: n("brutal_mbps", 50),
            salamander_password: s("salamander_password"),
            hysteria_auth: s("hysteria_auth"),
        },
        min_free_bytes: (n("min_free_gb", 5) as f64 * 1024.0 * 1024.0 * 1024.0) as u64,
        reserve_bytes: 100 * 1024 * 1024,
        max_recordings: n("max_recordings", 2) as u32,
        config_revision: 1,
        unacked_ttl_days: n("unacked_ttl_days", 7),
        ffmpeg_path: None,
        ffprobe_path: None,
        skip_firewall: false,
        hysteria_service: "liverecsync-hysteria.service".into(),
        agent_service: "liverecsync-agent.service".into(),
    };
    if cfg.agent_token.len() < 16
        || cfg.hysteria.hysteria_auth.len() < 8
        || cfg.hysteria.salamander_password.len() < 8
    {
        return (
            400,
            serde_json::json!({"ok": false, "error": "配对配置缺少必要凭据"}),
        );
    }
    for d in [&paths.config, &paths.certs, &paths.data, &paths.recordings, &paths.logs] {
        if let Err(e) = fs::create_dir_all(d) {
            return (
                500,
                serde_json::json!({"ok": false, "error": format!("创建目录失败：{e}")}),
            );
        }
    }
    let hy_yaml =
        liverecsync::remote::bundle::render_hysteria_server_yaml(&cfg.hysteria, REMOTE_ROOT, &host_name);
    let _ = fs::write(paths.hysteria_config_file(), hy_yaml);
    let _ = fs::write(
        paths.agent_config_file(),
        serde_json::to_vec_pretty(&cfg).unwrap_or_default(),
    );
    let _ = fs::write(paths.certs.join("ca.crt"), s("ca_cert_pem"));
    let _ = fs::write(paths.certs.join("server.crt"), s("server_cert_pem"));
    let _ = fs::write(paths.certs.join("server.key"), s("server_key_pem"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(paths.agent_config_file(), fs::Permissions::from_mode(0o600));
        let _ = fs::set_permissions(paths.hysteria_config_file(), fs::Permissions::from_mode(0o600));
        let _ = fs::set_permissions(paths.certs.join("server.key"), fs::Permissions::from_mode(0o600));
    }
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let _ = tokio::process::Command::new("systemctl").args(["daemon-reload"]).status().await;
        let _ = tokio::process::Command::new("systemctl").args(["enable", "liverecsync-hysteria.service"]).status().await;
        let _ = tokio::process::Command::new("systemctl").args(["restart", "liverecsync-hysteria.service"]).status().await;
        let _ = tokio::process::Command::new("systemctl").args(["restart", "liverecsync-agent.service"]).status().await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        std::process::exit(0);
    });
    (200, serde_json::json!({"ok": true, "message": "配对完成，正在切换到正式服务"}))
}

async fn read_enroll_request(
    tls: &mut tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
) -> std::result::Result<serde_json::Value, String> {
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 64 * 1024 {
            return Err("请求头过大".into());
        }
        let n = tls.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("连接提前关闭".into());
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let first = head.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    if method != "POST" || path != "/v1/enroll" {
        return Err("仅支持 POST /v1/enroll".into());
    }
    let content_length = head
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            if k.eq_ignore_ascii_case("content-length") {
                v.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .ok_or_else(|| "缺少 Content-Length".to_string())?;
    if content_length > 1024 * 1024 {
        return Err("请求体过大".into());
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = tls.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("请求体不完整".into());
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);
    serde_json::from_slice(&body).map_err(|e| format!("JSON 无效：{e}"))
}

async fn write_enroll_response(
    tls: &mut tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
    status: u16,
    value: &serde_json::Value,
) {
    use tokio::io::AsyncWriteExt;
    let body = value.to_string();
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        _ => "Internal Server Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = tls.write_all(head.as_bytes()).await;
    let _ = tls.write_all(body.as_bytes()).await;
    let _ = tls.flush().await;
}

async fn run_enroll(paths: AgentPaths, port: u16) -> Result<()> {
    use sha2::Digest;
    use std::sync::Arc;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};

    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
    let code: String = {
        use rand::RngCore;
        let mut b = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut b);
        hex::encode(b)
    };
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new());
    params.distinguished_name.push(rcgen::DnType::CommonName, "liverecsync-enroll");
    let key = rcgen::KeyPair::generate(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(|e| anyhow::anyhow!(e))?;
    params.key_pair = Some(key);
    let cert = rcgen::Certificate::from_params(params).map_err(|e| anyhow::anyhow!(e))?;
    let cert_der_bytes = cert.serialize_der().map_err(|e| anyhow::anyhow!(e))?;
    let key_der_bytes = cert.serialize_private_key_der();
    let fingerprint = hex::encode(sha2::Sha256::digest(&cert_der_bytes));
    let cert_der = CertificateDer::from(cert_der_bytes);
    let key_der = PrivatePkcs8KeyDer::from(key_der_bytes);
    let mut tls_cfg = tokio_rustls::rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der.into())
        .map_err(|e| anyhow::anyhow!("初始化配对 TLS 失败：{e}"))?;
    tls_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls_cfg));
    let code_state = Arc::new(Mutex::new(Some(code.clone())));
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    println!("liverecsync-agent 临时加密配对服务已启动");
    println!("请将以下信息一次性粘贴到 App 现场配对：");
    println!("enroll_port={port}");
    println!("pairing_code={code}");
    println!("enroll_fingerprint={fingerprint}");
    println!("注意：配对码仅可使用一次；完成配对后临时服务会自动关闭。");
    loop {
        let (tcp, _) = listener.accept().await?;
        let acceptor = acceptor.clone();
        let code_state = code_state.clone();
        let paths = paths.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let mut tls = match tokio::time::timeout(
                std::time::Duration::from_secs(15),
                acceptor.accept(tcp),
            )
            .await
            {
                Ok(Ok(s)) => s,
                _ => return,
            };
            let payload = match tokio::time::timeout(
                std::time::Duration::from_secs(15),
                read_enroll_request(&mut tls),
            )
            .await
            {
                Ok(Ok(v)) => v,
                Ok(Err(e)) => {
                    let _ = write_enroll_response(&mut tls, 400, &serde_json::json!({"ok": false, "error": e})).await;
                    let _ = tls.shutdown().await;
                    return;
                }
                Err(_) => return,
            };
            let (status, value) = handle_enroll_payload(&code_state, &paths, payload).await;
            write_enroll_response(&mut tls, status, &value).await;
            let _ = tls.shutdown().await;
        });
    }
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("liverecsync-agent 失败：{e:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).map(String::as_str).unwrap_or("serve");
    if mode == "--version" || mode == "-V" {
        println!("liverecsync-agent {}", AGENT_VERSION);
        return Ok(());
    }
    if mode == "__task-log" {
        let code = run_task_log_helper(&args[2..]);
        std::process::exit(code);
    }
    let paths = AgentPaths::from_root(root_dir());
    if mode == "apply-net" {
        let cfg = read_config(&paths)?;
        let msg = apply_hysteria_network(&cfg.hysteria, cfg.skip_firewall)
            .map_err(|e| anyhow::anyhow!(e))?;
        println!("{msg}");
        return Ok(());
    }
    if mode == "ensure-components" {
        ensure_runtime_components(&paths).await?;
        println!("runtime components ready");
        return Ok(());
    }
    if mode == "enroll" {
        let port = args.get(2).and_then(|s| s.parse::<u16>().ok()).unwrap_or(17891);
        ensure_runtime_components(&paths).await?;
        return run_enroll(paths, port).await;
    }
    if mode != "serve" {
        bail!("未知命令：{mode}，可用命令：serve、apply-net、--version");
    }
    init_logging(&paths.agent_log());
    if !paths.bin.join("hysteria").is_file() || !paths.bin.join("ffmpeg").is_file() || !paths.bin.join("ffprobe").is_file() {
        let bg_paths = paths.clone();
        tokio::spawn(async move {
            match ensure_runtime_components(&bg_paths).await {
                Ok(()) => {
                    tracing::info!("runtime components downloaded");
                    let _ = tokio::process::Command::new("systemctl")
                        .args(["restart", "liverecsync-hysteria.service"])
                        .status()
                        .await;
                }
                Err(e) => tracing::warn!(error = %e, "runtime component download failed"),
            }
        });
    }
    let state = AgentState::init(paths.clone())
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    let cfg = state.config.read().await.clone();
    if !cfg.skip_firewall {
        match apply_hysteria_network(&cfg.hysteria, cfg.skip_firewall) {
            Ok(msg) => tracing::info!(rules = %msg, "端口跳跃网络规则已应用"),
            Err(e) => tracing::warn!(error = %e, "应用端口跳跃网络规则失败，请检查防火墙"),
        }
    }
    let listener = tokio::net::TcpListener::bind(&cfg.bind_addr)
        .await
        .with_context(|| format!("绑定 Agent 地址失败：{}", cfg.bind_addr))?;
    tracing::info!(
        version = AGENT_VERSION,
        bind = %cfg.bind_addr,
        max_recordings = cfg.max_recordings,
        config_revision = cfg.config_revision,
        "liverecsync-agent 已启动"
    );
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("Agent HTTP 服务异常退出")?;
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
