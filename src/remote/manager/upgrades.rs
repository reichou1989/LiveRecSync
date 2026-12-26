use super::*;

pub(crate) const GITHUB_SELF_UPDATE_MIN_AGENT_VERSION: &str = "1.0.26";

/// Target versions for the first component-manager milestone. Runtime operators can override
/// them without rebuilding while official-release discovery is rolled out in the next batch.
pub(crate) fn latest_hysteria_target() -> String {
    std::env::var("LIVERECSYNC_LATEST_HYSTERIA_VERSION").unwrap_or_else(|_| "2.14.1".into())
}

pub(crate) fn latest_ffmpeg_target() -> String {
    std::env::var("LIVERECSYNC_LATEST_FFMPEG_VERSION").unwrap_or_else(|_| "8.1.4".into())
}

#[derive(Clone, Default)]
pub(crate) struct LatestComponents {
    hysteria: Option<String>,
    ffmpeg: Option<String>,
    fetched_at: i64,
    error: Option<String>,
}

impl RemoteManager {
    pub(crate) fn latest_component_values(&self) -> (String, String) {
        let cache = self.latest_components.lock().unwrap_or_else(|e| e.into_inner());
        (
            cache.hysteria.clone().unwrap_or_else(latest_hysteria_target),
            cache.ffmpeg.clone().unwrap_or_else(latest_ffmpeg_target),
        )
    }

    pub(crate) async fn refresh_latest_components(self: &Arc<Self>) {
        match discover_latest_components().await {
            Ok((hysteria, ffmpeg)) => {
                let mut c = self.latest_components.lock().unwrap_or_else(|e| e.into_inner());
                c.hysteria = Some(hysteria.clone());
                c.ffmpeg = Some(ffmpeg.clone());
                c.fetched_at = now_ts();
                c.error = None;
                tracing::info!(target: "liverecsync::remote", "component latest check hysteria={} ffmpeg={}", hysteria, ffmpeg);
            }
            Err(e) => {
                let mut c = self.latest_components.lock().unwrap_or_else(|e| e.into_inner());
                c.fetched_at = now_ts();
                c.error = Some(e.clone());
                tracing::debug!(target: "liverecsync::remote", "component latest check failed, keep previous: {e}");
            }
        }
    }

    pub fn local_hysteria_info(&self) -> serde_json::Value {
        let current = self.local_hysteria_version.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let (latest, _) = self.latest_component_values();
        let st = self.local_hysteria_status.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let outdated = !current.is_empty() && version_lt(&current, &latest);
        serde_json::json!({
            "current": current,
            "latest": latest,
            "outdated": outdated,
            "state": st.state,
            "progress": st.progress,
            "message": st.message,
            "updated_at": st.updated_at,
            "has_binary": self.local_hysteria_path.lock().unwrap_or_else(|e| e.into_inner()).is_some(),
        })
    }

    /// Explicitly re-check the latest official Hysteria version from GitHub.
    pub async fn check_local_hysteria(self: &Arc<Self>) -> Result<serde_json::Value, String> {
        self.refresh_latest_components().await;
        let latest = self.latest_component_values().0;
        let current_path = self.local_hysteria_path.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(path) = current_path.filter(|p| p.is_file()) {
            let v = detect_binary_version(&path).await;
            if !v.is_empty() {
                *self.local_hysteria_version.lock().unwrap_or_else(|e| e.into_inner()) = v.clone();
            }
        } else {
            self.ensure_local_hysteria().await?;
        }
        if latest.is_empty() {
            return Err("无法获取 Hysteria 官方最新版本，请检查 NAS 的 GitHub 网络连接".into());
        }
        Ok(self.local_hysteria_info())
    }

    /// Explicit reset flow: download the latest official Hysteria even when the version
    /// matches the current cache, then atomically switch and restart local clients.
    pub async fn reset_local_hysteria(self: &Arc<Self>) -> Result<String, String> {
        {
            let st = self.local_hysteria_status.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(st.state.as_str(), "downloading" | "restarting") {
                return Err("本机 Hysteria 正在更新中".into());
            }
        }
        self.set_local_hysteria_status("downloading", 8, "正在重新下载 Hysteria 官方最新版本");
        let manager = self.clone();
        tokio::spawn(async move {
            let old = manager.local_hysteria_path.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let result = manager.components.download_hysteria_latest().await;
            match result {
                Ok(path) => {
                    let version = detect_binary_version(&path).await;
                    if version.is_empty() {
                        manager.set_local_hysteria_status("failed", 30, "新版本 Hysteria 无法执行 version 命令，已保留旧版本");
                        return;
                    }
                    manager.set_local_hysteria_status("restarting", 70, format!("已重新下载 Hysteria {version}，正在重启本机客户端"));
                    manager.stop_all_tunnels().await;
                    *manager.local_hysteria_path.lock().unwrap_or_else(|e| e.into_inner()) = Some(path.clone());
                    *manager.local_hysteria_version.lock().unwrap_or_else(|e| e.into_inner()) = version.clone();
                    manager.host_notify.notify_waiters();
                    manager.set_local_hysteria_status("success", 100, format!("本机 Hysteria 已重置到 {version}，客户端将自动重连"));
                    let _ = old;
                }
                Err(e) => manager.set_local_hysteria_status("failed", 0, format!("重置 Hysteria 失败：{e}")),
            }
        });
        Ok("已开始重置本机 Hysteria 客户端".into())
    }

    /// Agent releases use their own `agent-vX.Y.Z` channel and never require an
    /// App version bump. This URL is the offline fallback until discovery succeeds.
    pub fn latest_agent_asset_url(&self) -> String {
        if let Some((_, url)) = self.latest_agent_release.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return url;
        }
        format!(
            "https://github.com/reichou1989/LiveRecSync/releases/download/agent-v{}/liverecsync-agent-linux-amd64",
            crate::models::AGENT_VERSION
        )
    }

    pub fn latest_agent_target(&self) -> String {
        self.latest_agent_release
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|(version, _)| version.clone())
            .unwrap_or_else(|| crate::models::AGENT_VERSION.to_string())
    }

    /// Discover the newest independent Agent release. Agent-channel releases are
    /// marked prerelease so legacy App versions still resolve `/releases/latest`
    /// to their compatible App release.
    pub(crate) async fn refresh_latest_agent_release(self: &Arc<Self>) {
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent("liverecsync-app")
            .build()
        {
            Ok(c) => c,
            Err(_) => return,
        };
        let url = "https://api.github.com/repos/reichou1989/LiveRecSync/releases?per_page=50";
        let Ok(resp) = client
            .get(url)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .send()
            .await
        else {
            return;
        };
        if !resp.status().is_success() {
            return;
        }
        let Ok(list) = resp.json::<serde_json::Value>().await else { return };
        let Some(items) = list.as_array() else { return };
        let mut best: Option<(String, String)> = None;
        for item in items {
            if item.get("draft").and_then(|v| v.as_bool()).unwrap_or(false) {
                continue;
            }
            let Some(tag) = item.get("tag_name").and_then(|v| v.as_str()) else { continue };
            let Some(version) = tag.strip_prefix("agent-v").map(str::to_string) else { continue };
            if version.trim().is_empty() {
                continue;
            }
            let Some(asset_url) = item
                .get("assets")
                .and_then(|v| v.as_array())
                .and_then(|assets| {
                    assets.iter().find_map(|a| {
                        if a.get("name").and_then(|v| v.as_str()) == Some("liverecsync-agent-linux-amd64") {
                            a.get("browser_download_url").and_then(|v| v.as_str()).map(str::to_string)
                        } else {
                            None
                        }
                    })
                })
            else {
                continue;
            };
            if best.as_ref().map(|(cur, _)| version_lt(cur, &version)).unwrap_or(true) {
                best = Some((version, asset_url));
            }
        }
        if let Some(found) = best {
            *self.latest_agent_release.lock().unwrap_or_else(|e| e.into_inner()) = Some(found);
        }
    }

    /// Resolve and (if absent) download the local Hysteria client into the NAS component cache.
    pub async fn ensure_local_hysteria(&self) -> Result<PathBuf, String> {
        if let Some(p) = self.local_hysteria_path.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            if p.is_file() {
                return Ok(p);
            }
        }
        let path = self.components.ensure_hysteria(Some(&self.assets_dir)).await?;
        *self.local_hysteria_path.lock().unwrap_or_else(|e| e.into_inner()) = Some(path.clone());
        let version = detect_binary_version(&path).await;
        if !version.is_empty() {
            *self.local_hysteria_version.lock().unwrap_or_else(|e| e.into_inner()) = version;
        }
        Ok(path)
    }

    /// Download/switch to the latest official stable Hysteria client, restarting only local
    /// client processes and rolling back to the previous binary if the new one cannot start.
    pub async fn update_local_hysteria(self: &Arc<Self>) -> Result<String, String> {
        {
            let mut st = self.local_hysteria_status.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(st.state.as_str(), "downloading" | "restarting") {
                return Err("本机 Hysteria 正在更新中".into());
            }
            *st = HostUpgradeStatus {
                state: "downloading".into(), progress: 10,
                message: Some("正在获取 Hysteria 官方最新稳定版".into()),
                target_version: None, updated_at: Some(now_ts()),
            };
        }
        let manager = self.clone();
        tokio::spawn(async move {
            let old = manager.local_hysteria_path.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let result = manager.components.ensure_hysteria_latest().await;
            match result {
                Ok(path) => {
                    let version = detect_binary_version(&path).await;
                    if version.is_empty() {
                        manager.set_local_hysteria_status("failed", 30, "新版本 Hysteria 无法执行 version 命令，已保留旧版本");
                        return;
                    }
                    manager.set_local_hysteria_status("restarting", 60, format!("已下载并校验 Hysteria {version}，正在重启本机客户端"));
                    manager.stop_all_tunnels().await;
                    *manager.local_hysteria_path.lock().unwrap_or_else(|e| e.into_inner()) = Some(path.clone());
                    *manager.local_hysteria_version.lock().unwrap_or_else(|e| e.into_inner()) = version.clone();
                    manager.host_notify.notify_waiters();
                    manager.set_local_hysteria_status("success", 100, format!("本机 Hysteria 已更新到 {version}，客户端将自动重连"));
                    tracing::info!(target: "liverecsync::remote", "local hysteria updated version={}", version);
                    let _ = old;
                }
                Err(e) => {
                    manager.set_local_hysteria_status("failed", 0, format!("更新本机 Hysteria 失败：{e}"));
                }
            }
        });
        Ok("已开始后台检查并更新本机 Hysteria 客户端".into())
    }

    pub(crate) fn set_local_hysteria_status(&self, state: &str, progress: u8, message: impl Into<String>) {
        let mut st = self.local_hysteria_status.lock().unwrap_or_else(|e| e.into_inner());
        st.state = state.to_string();
        st.progress = progress;
        st.message = Some(message.into());
        st.target_version = Some(self.latest_component_values().0);
        st.updated_at = Some(now_ts());
    }

    pub(crate) async fn stop_all_tunnels(&self) {
        let children: Vec<TunnelProc> = {
            let mut tunnels = self.tunnels.lock().unwrap_or_else(|e| e.into_inner());
            tunnels.drain().map(|(_, p)| p).collect()
        };
        for mut t in children {
            crate::remote::tunnel::stop_child(&mut t.child).await;
        }
    }
}

pub(crate) async fn detect_binary_version(path: &std::path::Path) -> String {
    let out = tokio::process::Command::new(path).arg("version").output().await;
    let Ok(out) = out else { return String::new() };
    let text = format!("{} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    for line in text.lines() {
        if let Some(rest) = line.trim_start().strip_prefix("Version:") {
            let token = rest.split_whitespace().next().unwrap_or("");
            if token.chars().any(|c| c.is_ascii_digit()) {
                return normalize_version(token, 3);
            }
        }
        if let Some(pos) = line.to_ascii_lowercase().find("version") {
            let tail = line[pos + 7..].trim().trim_start_matches(':').trim();
            let token = tail.split_whitespace().next().unwrap_or("");
            if token.chars().any(|c| c.is_ascii_digit()) {
                return normalize_version(token, 3);
            }
        }
    }
    for token in text.split_whitespace() {
        let token = token.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-');
        if token.chars().any(|c| c.is_ascii_digit()) && token.contains('.') {
            return normalize_version(token, 3);
        }
    }
    String::new()
}

pub(crate) async fn discover_latest_components() -> Result<(String, String), String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .user_agent("liverecsync-component-check")
        .build()
        .map_err(|e| e.to_string())?;
    let hy_resp = client
        .get("https://github.com/HyNetworks/hysteria/releases/latest")
        .send()
        .await
        .map_err(|e| format!("Hysteria Releases request failed: {e}"))?;
    if !hy_resp.status().is_success() {
        return Err(format!("Hysteria Releases HTTP {}", hy_resp.status()));
    }
    let hy_path = hy_resp.url().path().to_string();
    let tag = hy_path.rsplit('/').next().unwrap_or("");
    let hy_version = tag.trim_start_matches('v').to_string();
    if hy_version.is_empty() || !hy_version.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) {
        return Err(format!("cannot parse Hysteria latest version: {hy_path}"));
    }
    let btb = client
        .get("https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/expanded_assets/latest")
        .send()
        .await
        .map_err(|e| format!("BtbN Releases request failed: {e}"))?;
    if !btb.status().is_success() {
        return Err(format!("BtbN Releases HTTP {}", btb.status()));
    }
    let html = btb.text().await.map_err(|e| e.to_string())?;
    let ff_version = parse_btbn_latest(&html).ok_or_else(|| "BtbN Linux GPL asset not found".to_string())?;
    Ok((hy_version, ff_version))
}

pub(crate) fn parse_btbn_latest(html: &str) -> Option<String> {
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

pub(crate) fn default_assets_dir() -> PathBuf {
    if let Ok(v) = std::env::var("LIVERECSYNC_REMOTE_ASSETS") {
        if !v.trim().is_empty() {
            return PathBuf::from(v.trim());
        }
    }
    if let Ok(dest) = std::env::var("TRIM_APPDEST") {
        if !dest.trim().is_empty() {
            return PathBuf::from(dest.trim()).join("remote-assets");
        }
    }
    PathBuf::from("remote-assets")
}

impl RemoteManager {

    pub async fn host_action(self: &Arc<Self>, id: &str, action: &str, task_id: Option<&str>, components: Option<&[String]>) -> Result<String, String> {
        self.host_by_id(id).await.ok_or_else(|| "远程主机不存在".to_string())?;
        match action {
            "enable" => {
                self.enable_host(id).await?;
                Ok("远程主机已启用".into())
            }
            "disable" => {
                self.disable_host(id).await?;
                Ok("远程主机已停用；正在进行中的任务会继续录制并拉回".into())
            }
            "test" => {
                let lock = self.host_lock(id);
                let _g = lock.lock().await;
                self.heartbeat_once(id).await;
                let view = self.hosts_view().await.hosts.into_iter().find(|h| h.host.id == id);
                match view {
                    Some(v) if matches!(v.status, HostRuntimeState::Online | HostRuntimeState::Judging) => {
                        Ok(format!("连接成功：Agent {}，Hysteria {}，FFmpeg {}，配置版本 {}", v.agent_version, v.hysteria_version, v.ffmpeg_version, v.host.config_revision))
                    }
                    Some(v) => Err(v.last_error.unwrap_or_else(|| "连接测试失败".into())),
                    None => Err("远程主机不存在".into()),
                }
            }
            "restart_agent" => {
                let (client, _, _) = self.client_for_host(id).await?;
                client.restart_agent().await.map_err(|e| e.to_string())?;
                Ok("已发送重启 Agent 指令".into())
            }
            "upgrade_agent" => {
                let latest = self.latest_agent_target();
                let current = self.runtime.read().await.get(id).map(|r| r.agent_version.clone()).unwrap_or_default();
                if current.trim().is_empty() {
                    return Err("远程主机尚未上报 Agent 版本，请先等待心跳或检测连接".into());
                }
                if !version_lt(current.trim(), &latest) {
                    return Err(format!("Agent 已是最新版本 {}，无需升级", latest));
                }
                if version_lt(current.trim(), GITHUB_SELF_UPDATE_MIN_AGENT_VERSION) {
                    return Err(format!(
                        "当前 Agent {} 版本过旧，不支持 GitHub 自更新（需 {} 及以上）。请在远程主机执行一次新版 install.sh（幂等安装，保留配置/证书/录像）。",
                        current.trim(), GITHUB_SELF_UPDATE_MIN_AGENT_VERSION
                    ));
                }
                {
                    let mut ups = self.upgrades.lock().unwrap_or_else(|e| e.into_inner());
                    let up = ups.entry(id.to_string()).or_default();
                if matches!(up.state.as_str(), "building" | "uploading" | "applying" | "verifying") {
                        return Err("该主机已有升级任务正在进行，请查看升级进度".into());
                    }
                    *up = HostUpgradeStatus {
                        state: "building".into(),
                        progress: 5,
                        message: Some("正在准备升级包".into()),
                        target_version: Some(latest.clone()),
                        updated_at: Some(now_ts()),
                    };
                }
                self.append_component_log(id, "building", 5, "正在准备升级包");
                let manager = self.clone();
                let hid = id.to_string();
                tokio::spawn(async move {
                    if manager.run_agent_upgrade(hid.clone()).await {
                        manager.announce_upgrade_success(&hid).await;
                    }
                });
                Ok(format!("已通知远程 Agent 从 GitHub 自行更新到 {}，可关闭或刷新页面，升级进度会显示在主机卡片", latest))
            }
            "update_components" => {
                let selected: Vec<String> = components
                    .unwrap_or(&[])
                    .iter()
                    .map(|c| c.trim().to_ascii_lowercase())
                    .filter(|c| matches!(c.as_str(), "agent" | "ffmpeg" | "hysteria"))
                    .collect();
                if selected.is_empty() {
                    return Err("请至少选择一个可更新组件".into());
                }
                let current = self.runtime.read().await.get(id).map(|r| r.agent_version.clone()).unwrap_or_default();
                if current.trim().is_empty() {
                    return Err("远程主机尚未上报 Agent 版本，请先等待心跳".into());
                }
                let needs_non_agent = selected.iter().any(|c| c != "agent");
                if needs_non_agent && version_lt(current.trim(), "1.0.21") {
                    return Err(format!("当前 Agent {} 尚不支持 Hysteria/FFmpeg 自主更新，请先勾选 Agent 完成热升级，再更新其他组件", current.trim()));
                }
                {
                    let mut ups = self.upgrades.lock().unwrap_or_else(|e| e.into_inner());
                    let up = ups.entry(id.to_string()).or_default();
                    if matches!(up.state.as_str(), "building" | "uploading" | "applying" | "verifying") {
                        return Err("该主机已有更新任务正在进行，请查看进度".into());
                    }
                    *up = HostUpgradeStatus {
                        state: "verifying".into(),
                        progress: 5,
                        message: Some(format!("已提交组件更新：{}", selected.join(" → "))),
                        target_version: Some(self.latest_agent_target()),
                        updated_at: Some(now_ts()),
                    };
                }
                self.append_component_log(
                    id,
                    "verifying",
                    5,
                    &format!("已提交组件更新：{}", selected.join(" → ")),
                );
                let manager = self.clone();
                let hid = id.to_string();
                tokio::spawn(async move { manager.run_components_update(hid, selected).await });
                Ok("已开始后台更新所选组件，顺序为 Agent（GitHub 自更新）→ FFmpeg（Agent 自下载）→ Hysteria（Agent 自下载），进度会显示在主机卡片".into())
            }
            "reload_hysteria" => {
                self.update_host(id, RemoteHostPatch::default()).await?;
                Ok("Hysteria 配置已重载并提交".into())
            }
            "force_end_task" => {
                let tid = task_id.ok_or_else(|| "缺少任务 ID".to_string())?;
                let sess = self
                    .sessions
                    .read()
                    .await
                    .iter()
                    .find(|s| s.attempts.iter().any(|a| a.task_id == tid))
                    .cloned()
                    .ok_or_else(|| "未找到对应远程任务".to_string())?;
                if let Ok((client, _, _)) = self.client_for_host(id).await {
                    let _ = client.stop_task(tid, "force").await;
                    self.mutate_session(&sess.id, |s| {
                        if let Some(a) = s.attempts.iter_mut().find(|a| a.task_id == tid) {
                            a.stop_sent = true;
                        }
                    })
                    .await;
                }
                self.begin_local_fallback(&sess.id, sess.room_id, "force_end_task").await;
                Ok("已结束该远程任务，并在直播仍进行时切换为本地兜底".into())
            }
            other => Err(format!("不支持的主机操作：{other}")),
        }
    }

    pub(crate) fn set_upgrade_status(&self, id: &str, state: &str, progress: u8, message: impl Into<String>) {
        let message = message.into();
        {
            let mut ups = self.upgrades.lock().unwrap_or_else(|e| e.into_inner());
            let up = ups.entry(id.to_string()).or_default();
            up.state = state.to_string();
            up.progress = progress;
            up.message = Some(message.clone());
            up.target_version = Some(self.latest_agent_target());
            up.updated_at = Some(now_ts());
        }
        self.append_component_log(id, state, progress, &message);
    }

    /// One-shot low-priority feedback for a completed upgrade job. Low-priority
    /// items are delivered by the notification poll cursor exactly once; they
    /// are never derived again from the persistent `upgrade_state` on page render.
    async fn announce_upgrade_success(self: &Arc<Self>, id: &str) {
        let Some(state) = self.state_ref() else { return };
        let detail = self
            .upgrades
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .and_then(|u| u.message.clone())
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| "组件更新完成".into());
        let name = self
            .host_by_id(id)
            .await
            .map(|h| h.name.trim().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| id.to_string());
        let message = format!("远程主机「{name}」组件更新完成：{}", detail.trim());
        let input = crate::notifications::PublishInput {
            source: Some("remote".into()),
            kind: "components.updated".into(),
            key: Some(format!("low:upgrade-success:{}", now_ts())),
            title: Some(format!("远程主机组件已更新 · {name}")),
            message: Some(message),
            ..Default::default()
        };
        if let Err(e) = state.notifications.publish(input) {
            tracing::warn!(target: "liverecsync::remote", host_id = id, error = %e, "发布组件更新成功轻提示失败");
        }
    }

    pub(crate) fn append_component_log(&self, id: &str, state: &str, progress: u8, message: &str) {
        let path = self.store.logs_dir.join(format!("components-{id}.log"));
        let line = format!(
            "{} state={} progress={}% {}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            state,
            progress,
            message
        );
        crate::log_utils::append_line(
            &path,
            &line,
            crate::log_utils::DEFAULT_LOG_ROTATE_BYTES,
            crate::log_utils::DEFAULT_LOG_KEEP_FILES,
        );
    }

    /// Background Agent update job: ask the Agent to download and verify the public GitHub Release
    /// binary itself, then wait for the restarted Agent to report the target version.
    pub(crate) async fn run_agent_upgrade(self: &Arc<Self>, id: String) -> bool {
        let target = self.latest_agent_target();
        let (client, _, _) = match self.client_for_host(&id).await {
            Ok(v) => v,
            Err(e) => {
                self.set_upgrade_status(&id, "failed", 30, format!("连接远程主机失败：{e}"));
                return false;
            }
        };
        let url = self.latest_agent_asset_url();
        self.set_upgrade_status(&id, "uploading", 30, format!("已通知远程 Agent 从 GitHub Release 下载最新版 {}", target));
        if let Err(e) = client.self_update_agent(&url, &target).await {
            let hint = if e.status == Some(404) || e.status == Some(405) {
                "（当前 Agent 可能低于 1.0.26，不支持 GitHub 自更新接口；请手动执行新版 install.sh 一次）"
            } else { "" };
            self.set_upgrade_status(&id, "failed", 50, format!("请求 Agent 自更新失败：{e}{hint}"));
            return false;
        }
        self.set_upgrade_status(&id, "verifying", 85, "远程 Agent 正在校验新版并热重启，等待新版本心跳…");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(240);
        loop {
            if tokio::time::Instant::now() >= deadline {
                self.set_upgrade_status(&id, "failed", 85, "240 秒内未检测到新 Agent 上线；请查看远程主机 agent.log / components-update.json");
                return false;
            }
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            let ok = if let Ok((client, _, _)) = self.client_for_host(&id).await {
                match client.health().await {
                    Ok(h) if h.ok && h.agent_version == target => true,
                    _ => false,
                }
            } else { false };
            if ok {
                self.set_upgrade_status(&id, "success", 100, format!("Agent 已成功升级到 {}，运行中的录制任务已自动接管", target));
                return true;
            }
        }
    }

    pub(crate) async fn run_components_update(self: &Arc<Self>, id: String, selected: Vec<String>) {
        let mut remaining: Vec<String> = selected.clone();
        if remaining.iter().any(|c| c == "agent") {
            let ok = self.run_agent_upgrade(id.clone()).await;
            if !ok {
                return;
            }
            remaining.retain(|c| c != "agent");
        }
        // Fixed order: FFmpeg before Hysteria. Agent (if selected) has already been updated above.
        let mut ordered: Vec<String> = Vec::new();
        if remaining.iter().any(|c| c == "ffmpeg") { ordered.push("ffmpeg".into()); }
        if remaining.iter().any(|c| c == "hysteria") { ordered.push("hysteria".into()); }
        if ordered.is_empty() {
            self.announce_upgrade_success(&id).await;
            return;
        }
        self.set_upgrade_status(&id, "verifying", 55, format!("Agent 阶段完成，正在请求远程主机更新：{}", ordered.join(" → ")));
        let (client, _, _) = match self.client_for_host(&id).await {
            Ok(v) => v,
            Err(e) => {
                self.set_upgrade_status(&id, "failed", 55, format!("连接远程主机失败：{e}"));
                return;
            }
        };
        if let Err(e) = client.update_components(ordered.clone()).await {
            let hint = if e.status == Some(404) || e.status == Some(405) {
                "（当前远程 Agent 尚无组件更新接口，请先勾选 Agent 热升级到 1.0.21）"
            } else { "" };
            self.set_upgrade_status(&id, "failed", 55, format!("请求远程组件更新失败：{e}{hint}"));
            return;
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
        loop {
            if tokio::time::Instant::now() >= deadline {
                self.set_upgrade_status(&id, "failed", 90, "等待远程组件更新结果超时（600 秒），请查看远程主机 components-update.json 与日志");
                return;
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            if let Ok((client, _, _)) = self.client_for_host(&id).await {
                if let Ok(st) = client.component_update_status().await {
                    if st.state == "done" {
                        // Refresh the host snapshot immediately so component cards never keep
                        // showing the pre-update FFmpeg version until the next heartbeat tick.
                        if let Ok((hc, _, _)) = self.client_for_host(&id).await {
                            if let Ok(hh) = hc.health().await {
                                self.update_runtime(&id, |rt| {
                                    rt.agent_version = hh.agent_version.clone();
                                    rt.hysteria_version = hh.hysteria_version.clone();
                                    rt.ffmpeg_version = hh.ffmpeg_version.clone();
                                }).await;
                            }
                        }
                        self.set_upgrade_status(&id, "success", 100, st.message.unwrap_or_else(|| "组件更新完成".into()));
                        self.announce_upgrade_success(&id).await;
                        return;
                    }
                    if st.state == "failed" {
                        self.set_upgrade_status(&id, "failed", st.progress, st.message.unwrap_or_else(|| "远程组件更新失败".into()));
                        return;
                    }
                    let msg = st.message.unwrap_or_else(|| "远程主机正在更新组件".into());
                    self.set_upgrade_status(&id, "verifying", 60u8.saturating_add(st.progress / 3), msg);
                }
            }
        }
    }
}
