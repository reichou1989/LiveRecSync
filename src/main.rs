//! liverecsync — 直播录传 backend entrypoint for FNOS.

use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;

use liverecsync::api;
use liverecsync::config::AppPaths;
use liverecsync::engine::AppState;
use liverecsync::logging;
use liverecsync::models;

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("liverecsync 启动失败：{e:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let paths = AppPaths::from_env()?;
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("liverecsync {}", models::APP_VERSION);
        return Ok(());
    }
    if args.iter().any(|a| a == "--healthcheck") {
        let ok = healthcheck(&paths).await;
        std::process::exit(if ok { 0 } else { 1 });
    }

    logging::init(&paths.app_log())?;
    tracing::info!(version = models::APP_VERSION, "正在启动 liverecsync");

    let state = AppState::init(paths.clone()).await.context("初始化应用状态失败")?;
    let app = api::app_router(state.clone());

    // Bind all configured listeners before serving so startup errors are reported clearly.
    #[cfg(unix)]
    let uds_listener = if let Some(socket) = &paths.socket_path {
        if socket.exists() {
            // Refuse to steal an actively served socket; clean only stale files.
            match tokio::net::UnixStream::connect(socket).await {
                Ok(_) => bail!("Socket 已被另一个 liverecsync 进程占用：{}", socket.display()),
                Err(_) => {
                    let _ = std::fs::remove_file(socket);
                }
            }
        }
        if let Some(parent) = socket.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let listener = tokio::net::UnixListener::bind(socket)
            .with_context(|| format!("绑定 Unix Socket 失败：{}", socket.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o666));
        }
        Some(listener)
    } else {
        None
    };
    #[cfg(not(unix))]
    let uds_listener: Option<()> = None;

    let tcp_listener = if let Some(addr) = &paths.tcp_addr {
        Some(tokio::net::TcpListener::bind(addr).await.with_context(|| format!("绑定 TCP 地址失败：{addr}"))?)
    } else {
        None
    };

    if uds_listener.is_none() && tcp_listener.is_none() {
        bail!("未配置监听地址：生产环境需要 TRIM_APPDEST（Unix Socket），本地开发请设置 LIVERECSYNC_TCP_ADDR");
    }

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut tasks: Vec<tokio::task::JoinHandle<Result<()>>> = Vec::new();

    #[cfg(unix)]
    if let Some(listener) = uds_listener {
        tracing::info!(socket = %paths.socket_path.as_ref().map(|p| p.display().to_string()).unwrap_or_default(), prefix = %paths.gateway_prefix, "HTTP 服务正在监听 FNOS 网关 Unix Socket");
        let app = app.clone();
        let mut rx = shutdown_rx.clone();
        tasks.push(tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    while !*rx.borrow() {
                        if rx.changed().await.is_err() {
                            break;
                        }
                    }
                })
                .await
                .map_err(|e| anyhow!("Unix Socket HTTP 服务异常：{e}"))
        }));
    }
    if let Some(listener) = tcp_listener {
        let addr = paths.tcp_addr.clone().unwrap_or_default();
        tracing::info!(%addr, "HTTP 服务正在监听本地回环 TCP 地址（仅用于本地开发/测试）");
        let app = app.clone();
        let mut rx = shutdown_rx.clone();
        tasks.push(tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    while !*rx.borrow() {
                        if rx.changed().await.is_err() {
                            break;
                        }
                    }
                })
                .await
                .map_err(|e| anyhow!("TCP HTTP 服务异常：{e}"))
        }));
    }

    wait_for_signal().await;
    tracing::info!("收到停止信号，正在优雅关闭");
    let _ = shutdown_tx.send(true);

    for task in tasks {
        match tokio::time::timeout(Duration::from_secs(12), task).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(e))) => tracing::error!(error = %e, "HTTP 服务退出时出错"),
            Ok(Err(e)) => tracing::error!(error = %e, "HTTP 服务任务异常"),
            Err(_) => tracing::warn!("HTTP 服务未在 12 秒内退出，将继续停止录制任务"),
        }
    }
    // Stop workers and let FFmpeg finalize. cmd/main allows enough time before SIGKILL.
    state.shutdown().await;
    #[cfg(unix)]
    if let Some(socket) = &paths.socket_path {
        let _ = std::fs::remove_file(socket);
    }
    tracing::info!("liverecsync 已退出");
    Ok(())
}

async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        let mut int = match signal(SignalKind::interrupt()) {
            Ok(s) => s,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Minimal unauthenticated readiness probe used by cmd/main. Returns true on HTTP 200 from /healthz.
async fn healthcheck(paths: &AppPaths) -> bool {
    let request = b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    let mut buf = [0u8; 256];
    #[cfg(unix)]
    if let Some(socket) = &paths.socket_path {
        let fut = async {
            let mut stream = tokio::net::UnixStream::connect(socket).await.ok()?;
            stream.write_all(request).await.ok()?;
            let n = stream.read(&mut buf).await.ok()?;
            Some(n)
        };
        if let Ok(Some(n)) = tokio::time::timeout(Duration::from_secs(2), fut).await {
            return String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200");
        }
        if paths.tcp_addr.is_none() {
            return false;
        }
    }
    if let Some(addr) = &paths.tcp_addr {
        let fut = async {
            let mut stream = tokio::net::TcpStream::connect(addr).await.ok()?;
            stream.write_all(request).await.ok()?;
            let n = stream.read(&mut buf).await.ok()?;
            Some(n)
        };
        if let Ok(Some(n)) = tokio::time::timeout(Duration::from_secs(2), fut).await {
            return String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200");
        }
    }
    false
}
