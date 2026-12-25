//! App-side quick self-check orchestration and concurrency guard.
//!
//! Quick checks are read-only and bounded to roughly ten seconds. Heavy Range
//! probes stay opt-in through the existing deep pull diagnosis.

use super::*;
use crate::remote::protocol::{AgentHealth, AgentSelfCheckReport, SelfCheckGroup, SelfCheckItem};

pub(super) const QUICK_TIMEOUT: Duration = Duration::from_secs(8);
pub(super) const DEEP_TIMEOUT: Duration = Duration::from_secs(60);
pub(super) const CHECK_COOLDOWN: Duration = Duration::from_secs(5);
pub(super) const MAX_CHECK_HOSTS: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CheckKind {
    Quick,
    Deep,
}

#[derive(Clone, Debug)]
pub(super) struct CheckSlot {
    pub host_id: String,
}

#[derive(Default)]
pub(super) struct SelfCheckGuard {
    pub slots: Vec<CheckSlot>,
    pub last_quick: HashMap<String, Instant>,
    pub last_deep: HashMap<String, Instant>,
}

impl SelfCheckGuard {
    fn prune(map: &mut HashMap<String, Instant>, now: Instant) {
        map.retain(|_, at| now.saturating_duration_since(*at) < Duration::from_secs(300));
    }

    pub fn try_begin(&mut self, host_id: &str, kind: CheckKind, now: Instant) -> Result<(), String> {
        if self.slots.iter().any(|s| s.host_id == host_id) {
            return Err("该主机已有自检正在进行，请等待本次检查结束".into());
        }
        if self.slots.len() >= MAX_CHECK_HOSTS {
            return Err("当前已有 2 台主机正在自检，请稍后再试".into());
        }
        let last = match kind { CheckKind::Quick => &self.last_quick, CheckKind::Deep => &self.last_deep };
        if let Some(at) = last.get(host_id) {
            let elapsed = now.saturating_duration_since(*at);
            if elapsed < CHECK_COOLDOWN {
                let remain = (CHECK_COOLDOWN - elapsed).as_secs().max(1);
                return Err(format!("该主机刚完成自检，请约 {} 秒后再试", remain));
            }
        }
        Self::prune(&mut self.last_quick, now);
        Self::prune(&mut self.last_deep, now);
        self.slots.push(CheckSlot { host_id: host_id.to_string() });
        Ok(())
    }

    pub fn finish(&mut self, host_id: &str, kind: CheckKind, now: Instant) {
        self.slots.retain(|s| s.host_id != host_id);
        match kind { CheckKind::Quick => &mut self.last_quick, CheckKind::Deep => &mut self.last_deep }.insert(host_id.to_string(), now);
    }
}

pub(super) struct SelfCheckPermit {
    pub manager: Arc<RemoteManager>,
    pub host_id: String,
    pub kind: CheckKind,
}

impl Drop for SelfCheckPermit {
    fn drop(&mut self) {
        let mut guard = self.manager.self_check_guard.lock().unwrap_or_else(|e| e.into_inner());
        guard.finish(&self.host_id, self.kind, Instant::now());
    }
}

fn norm_status(status: &str) -> &'static str {
    match status { "ok" => "ok", "warn" => "warn", _ => "error" }
}

fn overall<'a>(items: impl IntoIterator<Item = &'a SelfCheckItem>) -> &'static str {
    let mut out = "ok";
    for item in items {
        match norm_status(&item.status) {
            "error" => return "error",
            "warn" => out = "warn",
            _ => {}
        }
    }
    out
}

fn item(id: &str, label: &str, status: &str, detail: impl Into<String>, hint: impl Into<String>) -> SelfCheckItem {
    SelfCheckItem {
        id: id.into(), label: label.into(), status: norm_status(status).into(),
        detail: crate::logging::redact(&detail.into()), hint: hint.into(),
    }
}

fn group(id: &str, title: &str, items: Vec<SelfCheckItem>) -> SelfCheckGroup {
    let status = overall(items.iter()).to_string();
    SelfCheckGroup { id: id.into(), title: title.into(), status, items }
}

fn gib(bytes: u64) -> String {
    format!("{:.2} GiB", bytes as f64 / 1024.0 / 1024.0 / 1024.0)
}

enum Probe {
    New(AgentSelfCheckReport),
    Legacy(AgentHealth),
    Failed(String),
    Timeout,
}

impl RemoteManager {
    pub(super) fn begin_self_check(self: &Arc<Self>, host_id: &str, kind: CheckKind) -> Result<SelfCheckPermit, String> {
        self.self_check_guard.lock().unwrap_or_else(|e| e.into_inner()).try_begin(host_id, kind, Instant::now())?;
        Ok(SelfCheckPermit { manager: self.clone(), host_id: host_id.to_string(), kind })
    }

    /// Quick read-only self-check: local connection facts + lightweight Agent
    /// environment facts + recording/pull overview. No Range probe or task lock.
    pub async fn self_check(self: &Arc<Self>, id: &str) -> Result<HealthSelfCheckReport, String> {
        let started = Instant::now();
        let host = self.host_by_id(id).await.ok_or_else(|| "远程主机不存在".to_string())?;
        let _permit = self.begin_self_check(id, CheckKind::Quick)?;
        let timing = self.liveness().await;
        let rt = self.host_runtime(id).await;
        let status = state_for(&host, &rt, &timing);
        let mut connection: Vec<SelfCheckItem> = Vec::new();
        let host_item = match status {
            HostRuntimeState::Online if host.enabled && !host.deletion_requested => item(
                "host_state", "主机状态", "ok",
                format!("在线，连续心跳失败 0 次，最近成功心跳 {}", rt.tracker.last_success_at.map(|t| format!("Unix {t}")).unwrap_or_else(|| "无".into())), ""),
            HostRuntimeState::Disabled => item("host_state", "主机状态", "warn", "主机已停用；停用主机不会参与调度", "需要时在主机设置中重新启用"),
            HostRuntimeState::PendingDeploy => item("host_state", "主机状态", "warn", "主机尚未完成配对部署", "请先完成现场配对并等待心跳"),
            HostRuntimeState::Connecting | HostRuntimeState::Judging => item(
                "host_state", "主机状态", "warn",
                format!("{}，连续心跳失败 {} 次", state_label(status), rt.tracker.consecutive_failures),
                "正在等待心跳稳定；若持续失败请查看隧道与 Agent 状态"),
            HostRuntimeState::Terminating => item("host_state", "主机状态", "error", "主机正在删除收尾，不能用于录制", "请等待收尾完成"),
            _ => item(
                "host_state", "主机状态", "error",
                format!("{}，连续心跳失败 {} 次，最近错误：{}", state_label(status), rt.tracker.consecutive_failures, rt.last_error.as_deref().unwrap_or("无")),
                "请检查开发测试主机网络、Agent 服务及 Hysteria 隧道"),
        };
        connection.push(host_item);

        let tunnel_present = self.tunnels.lock().unwrap_or_else(|e| e.into_inner()).contains_key(id);
        let tunnel_item = if !host.enabled {
            item("local_tunnel", "本机 Hysteria 隧道", "warn", "主机已停用，本机隧道可能按需停止", "启用主机后隧道会由后台恢复")
        } else if tunnel_present && rt.tunnel_port.is_some() {
            item("local_tunnel", "本机 Hysteria 隧道", "ok",
                format!("本机转发端口已就绪，隧道状态 {}，客户端进程存在", if rt.tunnel_state.is_empty() { "未知" } else { &rt.tunnel_state }), "")
        } else {
            item("local_tunnel", "本机 Hysteria 隧道", "error",
                format!("隧道未就绪：状态 {}，最近错误 {}", if rt.tunnel_state.is_empty() { "未知" } else { &rt.tunnel_state }, rt.last_error.as_deref().unwrap_or("无")),
                "请检查本机 Hysteria 组件与网络；本次自检不会重启隧道")
        };
        connection.push(tunnel_item);

        let probe = match tokio::time::timeout(QUICK_TIMEOUT, async {
            let (client, _, _) = match self.client_for_host(id).await {
                Ok(v) => v,
                Err(e) => return Probe::Failed(format!("本地隧道入口不可用：{e}")),
            };
            match client.self_check().await {
                Ok(report) => Probe::New(report),
                Err(e) if matches!(e.status, Some(404) | Some(405)) => match client.health().await {
                    Ok(h) => Probe::Legacy(h),
                    Err(he) => Probe::Failed(format!("旧 Agent 不支持轻量自检，基础健康检查也失败：{he}")),
                },
                Err(e) => Probe::Failed(format!("Agent 轻量自检失败：{e}")),
            }
        }).await {
            Ok(p) => p,
            Err(_) => Probe::Timeout,
        };

        let mut legacy_agent = false;
        let mut degraded = false;
        let mut agent_version = String::new();
        let mut environment: Option<SelfCheckGroup> = None;
        let mut agent_recording_items: Vec<SelfCheckItem> = Vec::new();
        match probe {
            Probe::New(report) => {
                agent_version = report.agent_version.clone();
                connection.push(item("agent_api", "Agent 轻量自检接口", "ok",
                    format!("只读轻量接口已响应（Agent {}）", if agent_version.is_empty() { "版本未知" } else { &agent_version }), ""));
                for g in report.groups {
                    if g.id == "environment" {
                        environment = Some(g);
                    } else if g.id == "recording" {
                        agent_recording_items.extend(g.items);
                    }
                }
            }
            Probe::Legacy(h) => {
                legacy_agent = true;
                degraded = true;
                agent_version = h.agent_version.clone();
                connection.push(item("agent_api", "Agent 轻量自检接口", "warn",
                    format!("当前 Agent {} 不支持轻量自检接口，已降级完成基础连接检查；组件、服务、UDP 端口、跳端口规则、目录与日志预算等细项无法验证", if h.agent_version.is_empty() { "版本未知" } else { &h.agent_version }),
                    "升级 Agent 后可查看完整环境明细；现有健康、隧道和录制概况仍可参考"));
                let mut items = vec![
                    item("legacy_agent", "Agent 版本", "ok", format!("Agent {}，Hysteria {}，FFmpeg {}", h.agent_version, h.hysteria_version, h.ffmpeg_version), ""),
                    item("legacy_basic", "基础运行概况", "ok", format!("活动任务 {}/{}，配置版本 {}，磁盘可用 {}（基础心跳数据）", h.active_tasks, h.max_recordings, h.config_revision, gib(h.metrics.disk_free_bytes)), ""),
                    item("legacy_limits", "旧 Agent 自检限制", "warn", "旧 Agent 未提供 FFprobe 实测、服务状态、UDP 监听、防火墙规则、目录权限与日志预算的自检数据", "这些项目显示为无法验证，并不直接判为故障"),
                ];
                if !h.ffprobe_version.is_empty() {
                    items[0].detail = format!("Agent {}，Hysteria {}，FFmpeg {}，ffprobe {}", h.agent_version, h.hysteria_version, h.ffmpeg_version, h.ffprobe_version);
                }
                environment = Some(group("environment", "Agent 环境", items));
            }
            Probe::Failed(e) => {
                connection.push(item("agent_api", "Agent 轻量自检接口", "error", e, "本次仅做只读检查，未重启或修改任何服务"));
            }
            Probe::Timeout => {
                connection.push(item("agent_api", "Agent 轻量自检接口", "error",
                    format!("快速自检超过约 {} 秒总预算，已停止等待", QUICK_TIMEOUT.as_secs()),
                    "请确认隧道连通或稍后重试；本次只读请求不会占用录制任务锁"));
            }
        }
        let connection_group = group("connection", "连接链路", connection);
        let environment_group = environment.unwrap_or_else(|| group("environment", "Agent 环境", vec![
            item("agent_env_unavailable", "Agent 环境", "warn", "未能从 Agent 取得环境明细，当前仅能依据连接与本机概况判断", "待连接恢复后重新自检"),
        ]));

        let sessions = self.sessions.read().await.clone();
        let active_sessions = sessions.iter().filter(|s| !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)).count();
        let fallback_active = sessions.iter().filter(|s| s.local_fallback_active).count();
        let mut pending_count = 0u32;
        let mut pending_bytes = 0u64;
        let mut ack_pending = 0u32;
        for seg in sessions.iter().flat_map(|s| s.segments.values()).filter(|seg| seg.host_id == id) {
            if seg.state == SegmentSyncState::Pending {
                pending_count += 1;
                pending_bytes = pending_bytes.saturating_add(seg.size_bytes);
            }
            if !seg.remote_acked && matches!(seg.state, SegmentSyncState::Verified | SegmentSyncState::Merged) {
                ack_pending += 1;
            }
        }
        let now = now_ts();
        let reviews: Vec<_> = self.quarantine_reviews.read().await.iter().filter(|r| r.host_id == id && matches!(r.status.as_str(), "pending" | "recovering")).cloned().collect();
        let quarantine_bytes: u64 = reviews.iter().map(|r| r.size_bytes).sum();
        let earliest_deadline = reviews.iter().map(|r| r.deadline).min().unwrap_or(0);
        let mut recording_items = vec![
            item("app_sessions", "App 远端会话", if fallback_active > 0 { "warn" } else { "ok" },
                format!("进行中的远端会话 {} 个，其中本机兜底 {} 个", active_sessions, fallback_active),
                if fallback_active > 0 { "有会话已切换本机兜底录制；远端状态仅供参考，不会覆盖本地录制" } else { "" }),
            item("app_pull_queue", "App 拉回队列", "ok",
                if pending_count == 0 { format!("本机没有待拉回分段；待补发远端删除确认 {} 个", ack_pending) }
                else { format!("待拉回 {} 个分段，共 {}；待补发远端删除确认 {} 个", pending_count, gib(pending_bytes), ack_pending) }, ""),
            item("app_ack_pending", "远端删除确认", if ack_pending == 0 { "ok" } else { "warn" },
                if ack_pending == 0 { "本地已校验/已合并分段均已确认远端删除".into() }
                else { format!("{} 个已校验/已合并分段尚未收到 Agent 删除确认；后台独立重试，不阻塞后续拉回与合并", ack_pending) }, ""),
            item("app_quarantine", "隔离待确认", if reviews.is_empty() { "ok" } else { "warn" },
                if reviews.is_empty() { "本机没有等待用户确认的隔离分段".into() }
                else { format!("{} 个隔离分段等待确认，共 {}；最早截止时间 {}（Unix 时间）", reviews.len(), gib(quarantine_bytes), earliest_deadline) },
                if reviews.is_empty() { "" } else { "请到“待确认文件”选择拉回并留存 .ts 或销毁远端文件；不处理将按 7 天规则到期" }),
        ];
        // Agent-side counts are useful even when the App has no active local session.
        recording_items.extend(agent_recording_items);
        let recording_group = group("recording", "录制与拉回概况", recording_items);
        let groups = vec![connection_group, environment_group, recording_group];
        let all_items: Vec<&SelfCheckItem> = groups.iter().flat_map(|g| g.items.iter()).collect();
        let overall_status = overall(all_items.iter().copied());
        let error_count = all_items.iter().filter(|i| norm_status(&i.status) == "error").count();
        let warn_count = all_items.iter().filter(|i| norm_status(&i.status) == "warn").count();
        let summary = match overall_status {
            "ok" => "快速自检通过：连接链路、Agent 环境与录制拉回概况均未发现异常。".to_string(),
            "warn" => format!("快速自检完成：{} 项提醒或无法验证项，未发现已确认的严重异常{}。", warn_count, if degraded { "（旧 Agent 已降级为基础检查）" } else { "" }),
            _ => format!("快速自检发现 {} 项异常{}，请查看下方明细。", error_count, if warn_count > 0 { format!("，另有 {} 项提醒", warn_count) } else { String::new() }),
        };
        Ok(HealthSelfCheckReport {
            ok: true,
            host_id: host.id.clone(),
            host_name: host.name.clone(),
            mode: "quick".into(),
            status: overall_status.into(),
            healthy: overall_status != "error",
            degraded,
            legacy_agent,
            agent_version,
            summary,
            generated_at: now,
            duration_ms: started.elapsed().as_millis() as u64,
            cooldown_ms: CHECK_COOLDOWN.as_millis() as u64,
            groups,
            deep: None,
        })
    }

    /// On-demand deep diagnosis with its own 60-second budget and independent
    /// per-host concurrency/cooldown slot. Kept read-only; never acquires the
    /// recording task locks.
    pub async fn diagnose_pull(self: &Arc<Self>, id: &str) -> Result<PullDiagnosticReport, String> {
        if self.host_by_id(id).await.is_none() {
            return Err("远程主机不存在".into());
        }
        let _permit = self.begin_self_check(id, CheckKind::Deep)?;
        match tokio::time::timeout(DEEP_TIMEOUT, self.diagnose_pull_inner(id)).await {
            Ok(result) => result,
            Err(_) => Err(format!("深入检测超过 {} 秒独立预算，已停止等待；本次探测为只读，不会改动录制任务", DEEP_TIMEOUT.as_secs())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_enforces_single_host_cooldown_and_global_limit() {
        let mut g = SelfCheckGuard::default();
        let t0 = Instant::now();
        g.try_begin("a", CheckKind::Quick, t0).unwrap();
        assert!(g.try_begin("a", CheckKind::Quick, t0).is_err(), "same host single-flight");
        g.try_begin("b", CheckKind::Deep, t0).unwrap();
        assert!(g.try_begin("c", CheckKind::Quick, t0).is_err(), "global max two hosts");
        g.finish("a", CheckKind::Quick, t0);
        assert!(g.try_begin("a", CheckKind::Quick, t0 + Duration::from_secs(4)).is_err(), "quick cooldown");
        assert!(g.try_begin("a", CheckKind::Deep, t0 + Duration::from_secs(1)).is_ok(), "deep has independent cooldown");
        g.finish("a", CheckKind::Deep, t0);
        g.finish("b", CheckKind::Deep, t0);
        assert!(g.try_begin("a", CheckKind::Quick, t0 + Duration::from_secs(5)).is_ok());
        assert!(g.try_begin("c", CheckKind::Quick, t0 + Duration::from_secs(6)).is_ok(), "slot released after finish");
    }

    #[test]
    fn warn_never_masquerades_as_ok_or_hard_error() {
        let warn = item("x", "X", "warn", "无法验证防火墙", "");
        let ok = item("y", "Y", "ok", "fine", "");
        let bad = item("z", "Z", "error", "broken", "");
        assert_eq!(overall([&warn]), "warn");
        assert_eq!(overall([&ok, &warn]), "warn");
        assert_eq!(overall([&warn, &bad]), "error");
        assert_eq!(overall([&ok]), "ok");
    }
}
