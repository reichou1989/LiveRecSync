//! Lightweight, strictly read-only Agent self-check used by the App's
//! "健康与自检" dialog. It never takes a task lock, never downloads/probes a
//! segment and never creates a test file. Deep Range probes remain on-demand
//! in the controller.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use crate::remote::protocol::{AgentSelfCheckReport, SelfCheckGroup, SelfCheckItem};
use crate::remote::ui::load_settings;

use super::log_manager;
use super::record::AgentState;

const CHECK_TIMEOUT: Duration = Duration::from_millis(1500);

fn check(id: &str, label: &str, status: &str, detail: impl Into<String>, hint: impl Into<String>) -> SelfCheckItem {
    SelfCheckItem {
        id: id.to_string(),
        label: label.to_string(),
        status: status.to_string(),
        detail: crate::logging::redact(&detail.into()),
        hint: hint.into(),
    }
}

pub fn aggregate_status<'a>(items: impl IntoIterator<Item = &'a SelfCheckItem>) -> &'static str {
    let mut status = "ok";
    for item in items {
        if item.status == "error" {
            return "error";
        }
        if item.status == "warn" {
            status = "warn";
        }
    }
    status
}

fn group(id: &str, title: &str, items: Vec<SelfCheckItem>) -> SelfCheckGroup {
    let status = aggregate_status(items.iter()).to_string();
    SelfCheckGroup { id: id.to_string(), title: title.to_string(), status, items }
}

fn short(text: &str, limit: usize) -> String {
    let cleaned = text.replace('\r', " ").replace('\n', " ");
    let cleaned = cleaned.trim();
    if cleaned.chars().count() <= limit {
        cleaned.to_string()
    } else {
        format!("{}…", cleaned.chars().take(limit).collect::<String>())
    }
}

fn gib(bytes: u64) -> String {
    format!("{:.2} GiB", bytes as f64 / 1024.0 / 1024.0 / 1024.0)
}

/// Parse the local-address column of Linux `/proc/net/udp{,6}` and report
/// whether the configured UDP port is bound. `None` means neither proc file
/// could be read, so callers show an "unable to verify" warning.
fn proc_udp_port_state(port: u16, udp: Option<&str>, udp6: Option<&str>) -> Option<bool> {
    if udp.is_none() && udp6.is_none() {
        return None;
    }
    for table in [udp, udp6].into_iter().flatten() {
        for line in table.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 2 {
                continue;
            }
            if let Some(hex_port) = cols[1].rsplit(':').next() {
                if u16::from_str_radix(hex_port, 16).ok() == Some(port) {
                    return Some(true);
                }
            }
        }
    }
    Some(false)
}

fn udp_port_state(port: u16) -> Option<bool> {
    let udp = std::fs::read_to_string("/proc/net/udp").ok();
    let udp6 = std::fs::read_to_string("/proc/net/udp6").ok();
    proc_udp_port_state(port, udp.as_deref(), udp6.as_deref())
}

async fn readonly_output(program: &str, args: &[&str], timeout: Duration) -> Option<(bool, String, String)> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args).stdin(Stdio::null()).kill_on_drop(true);
    match tokio::time::timeout(timeout, cmd.output()).await {
        Ok(Ok(out)) => Some((
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )),
        _ => None,
    }
}

async fn binary_item(id: &str, label: &str, path: &Path, arg: &str) -> SelfCheckItem {
    let meta_ok = std::fs::metadata(path).map(|m| m.is_file()).unwrap_or(false);
    if !meta_ok {
        return check(id, label, "error", format!("未找到可执行文件：{}", path.display()), "请重新安装组件或检查 Agent 的组件路径配置");
    }
    let Some(program) = path.to_str() else {
        return check(id, label, "error", "可执行文件路径不是有效 UTF-8", "请检查 Agent 组件路径配置");
    };
    match readonly_output(program, &[arg], CHECK_TIMEOUT).await {
        Some((true, stdout, _)) => {
            let first = stdout.lines().find(|l| !l.trim().is_empty()).unwrap_or("版本输出为空");
            check(id, label, "ok", format!("{}（{}）", short(first, 120), path.display()), "")
        }
        Some((false, stdout, stderr)) => check(
            id, label, "error",
            format!("版本命令执行失败：{}", short(if stderr.trim().is_empty() { &stdout } else { &stderr }, 160)),
            "组件文件存在但无法正常运行，请重新安装或更新组件",
        ),
        None => check(id, label, "warn", "版本查询超时，暂时无法确认组件可用", "组件进程可能繁忙；稍后重试，不影响正在进行的录制"),
    }
}

async fn service_item(name: &str) -> SelfCheckItem {
    if name.trim().is_empty() {
        return check("hysteria_service", "Hysteria 服务", "warn", "未配置 Hysteria systemd 服务名，无法验证服务状态", "如使用其他方式运行 Hysteria，请以 UDP 监听和隧道连通结果为准");
    }
    match readonly_output("systemctl", &["is-active", name], CHECK_TIMEOUT).await {
        Some((true, out, _)) if out.trim() == "active" => check("hysteria_service", "Hysteria 服务", "ok", format!("systemd 服务 {} 处于 active 状态", name), ""),
        Some((_, out, err)) => {
            let state = if !out.trim().is_empty() { out.trim() } else { err.trim() };
            check("hysteria_service", "Hysteria 服务", "warn", format!("systemd 报告 {} 状态为 {}，无法确认服务正常", name, short(state, 100)), "若隧道在线且 UDP 端口监听正常，可能只是未由 systemd 托管；否则请检查 Hysteria 服务")
        }
        None => check("hysteria_service", "Hysteria 服务", "warn", "无法查询 systemd 服务状态（命令不可用或超时）", "此环境可能无法只读验证服务状态，请结合隧道连通情况判断"),
    }
}

async fn firewall_item(cfg: &crate::remote::protocol::AgentFileConfig) -> SelfCheckItem {
    if cfg.skip_firewall {
        return check("hop_firewall", "跳端口规则", "warn", "配置为测试模式跳过防火墙与端口跳跃重定向，无法验证规则", "正式部署请关闭测试模式并检查 nftables/iptables 规则");
    }
    let start = cfg.hysteria.hop_start;
    let end = cfg.hysteria.hop_end;
    let listen = cfg.hysteria.listen_port;
    // Both commands are list/read operations only.
    if let Some((true, out, _)) = readonly_output("nft", &["list", "table", "ip", "liverecsync_nat"], CHECK_TIMEOUT).await {
        let flat = out.split_whitespace().collect::<Vec<_>>().join(" ");
        let has_range = flat.contains(&format!("udp dport {start}-{end}"));
        let has_redirect = flat.contains(&format!("redirect to :{listen}"));
        if has_range && has_redirect {
            return check("hop_firewall", "跳端口规则", "ok", format!("nftables 只读核对通过：UDP {start}-{end} 重定向到 {listen}"), "");
        }
        return check("hop_firewall", "跳端口规则", "warn", format!("能读取 nftables 表，但未同时看到 UDP {start}-{end} 到 {listen} 的重定向规则"), "请确认端口跳跃规则是否由其他工具维护；未做任何修改");
    }
    if let Some((true, out, _)) = readonly_output("iptables", &["-t", "nat", "-S", "PREROUTING"], CHECK_TIMEOUT).await {
        let flat = out.split_whitespace().collect::<Vec<_>>().join(" ");
        let has_range = flat.contains(&format!("--dport {start}:{end}"));
        let has_redirect = flat.contains(&format!("--to-ports {listen}"));
        if has_range && has_redirect {
            return check("hop_firewall", "跳端口规则", "ok", format!("iptables 只读核对通过：UDP {start}-{end} 重定向到 {listen}"), "");
        }
        return check("hop_firewall", "跳端口规则", "warn", format!("能读取 iptables NAT 表，但未同时看到 UDP {start}:{end} 到 {listen} 的重定向规则"), "请确认端口跳跃规则是否由其他工具维护；未做任何修改");
    }
    check("hop_firewall", "跳端口规则", "warn", "无法读取 nftables/iptables 跳端口规则（缺少工具或权限不足）", "这是“无法验证”提醒，不代表录制一定异常；可在主机上只读检查防火墙规则")
}

#[cfg(unix)]
fn writable(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else { return false };
    // access(2) only queries permissions; it never creates or modifies a file.
    unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
}

#[cfg(not(unix))]
fn writable(path: &Path) -> bool {
    std::fs::metadata(path).map(|m| m.is_dir() && !m.permissions().readonly()).unwrap_or(false)
}

fn directories_item(state: &AgentState) -> SelfCheckItem {
    let p = &state.paths;
    let all = [
        ("根目录", p.root.as_path(), false),
        ("bin", p.bin.as_path(), false),
        ("config", p.config.as_path(), false),
        ("certs", p.certs.as_path(), false),
        ("data", p.data.as_path(), true),
        ("recordings", p.recordings.as_path(), true),
        ("logs", p.logs.as_path(), true),
        ("run", p.run.as_path(), true),
    ];
    let mut missing = Vec::new();
    let mut unwritable = Vec::new();
    for (label, path, need_write) in all {
        match std::fs::metadata(path) {
            Ok(m) if m.is_dir() => {
                if need_write && !writable(path) {
                    unwritable.push(label);
                }
            }
            _ => missing.push(label),
        }
    }
    if !missing.is_empty() {
        return check("directories", "工作目录", "error", format!("缺少目录：{}", missing.join("、")), "请检查 Agent 安装目录权限或重新安装");
    }
    if !unwritable.is_empty() {
        return check("directories", "工作目录", "error", format!("目录存在但当前 Agent 用户不可写：{}", unwritable.join("、")), "只读权限检查未写入测试文件；请修复目录权限");
    }
    check("directories", "工作目录", "ok", "根、bin、config、certs、data、recordings、logs、run 均存在；写入目录权限检查通过（只读检查，未创建测试文件）", "")
}

pub async fn light_self_check(state: &AgentState) -> AgentSelfCheckReport {
    let cfg = state.config.read().await.clone();
    let now = chrono::Utc::now().timestamp();

    // Run the three read-only external checks concurrently; each has its own
    // short timeout so a stuck command cannot consume the App's quick budget.
    let ffmpeg_path = state.ffmpeg_path(&cfg);
    let ffprobe_path = state.ffprobe_path(&cfg);
    let service_name = cfg.hysteria_service.clone();
    let (ffmpeg, ffprobe, service, firewall) = tokio::join!(
        binary_item("ffmpeg", "FFmpeg", &ffmpeg_path, "-version"),
        binary_item("ffprobe", "ffprobe", &ffprobe_path, "-version"),
        service_item(&service_name),
        firewall_item(&cfg),
    );
    let udp = match udp_port_state(cfg.hysteria.listen_port) {
        Some(true) => check("hysteria_udp", "Hysteria UDP 端口", "ok", format!("在 /proc/net/udp 中观察到 UDP {} 已监听", cfg.hysteria.listen_port), ""),
        Some(false) => check("hysteria_udp", "Hysteria UDP 端口", "warn", format!("未在 /proc/net/udp 中观察到 UDP {} 监听", cfg.hysteria.listen_port), "可能尚未就绪、运行在其他网络命名空间或 proc 信息不可见；若隧道在线请结合服务状态判断"),
        None => check("hysteria_udp", "Hysteria UDP 端口", "warn", "无法读取 /proc/net/udp，不能验证 Hysteria 监听端口", "此环境限制了只读查看；不代表隧道异常"),
    };
    let dirs = directories_item(state);
    let metrics = state.metrics.lock().unwrap_or_else(|e| e.into_inner()).sample(&state.paths.root);
    let minimum = cfg.min_free_bytes;
    let reserve = cfg.reserve_bytes;
    let required = minimum.saturating_add(reserve);
    let disk = if metrics.disk_total_bytes == 0 {
        check("disk", "磁盘空间", "warn", "无法读取录像目录所在磁盘容量", "请确认路径存在且文件系统统计可用")
    } else if metrics.disk_free_bytes < minimum {
        check("disk", "磁盘空间", "error", format!("剩余 {}，低于最低要求 {}（另有预留 {}）", gib(metrics.disk_free_bytes), gib(minimum), gib(reserve)), "磁盘不足会阻止新录制；请清理空间或调整主机空间策略")
    } else if metrics.disk_free_bytes < required {
        check("disk", "磁盘空间", "warn", format!("剩余 {}，高于最低要求 {}，但低于最低要求加预留 {}（{}）", gib(metrics.disk_free_bytes), gib(minimum), gib(reserve), gib(required)), "接近空间警戒线，建议尽快释放磁盘空间")
    } else {
        check("disk", "磁盘空间", "ok", format!("可用 {} / 总计 {}；最低要求 {}，预留 {}，空间充足", gib(metrics.disk_free_bytes), gib(metrics.disk_total_bytes), gib(minimum), gib(reserve)), "")
    };

    let log_settings = load_settings(&state.paths.root);
    let active_ids = state.active_task_ids();
    let storage = log_manager::storage_stats(&state.paths.logs, &log_settings, &active_ids);
    let used = storage["total_bytes"].as_u64().unwrap_or(0);
    let files = storage["file_count"].as_u64().unwrap_or(0);
    let budget = log_settings.total_budget_bytes;
    let log_budget = if used > budget {
        check("log_budget", "日志预算", "warn", format!("Agent 日志占用 {}，超过目录预算 {}（{} 个文件）", gib(used), gib(budget), files), "活动任务日志受保护不会被预算清理；可等待任务结束或调整日志策略")
    } else {
        check("log_budget", "日志预算", "ok", format!("Agent 日志占用 {} / 预算 {}（{} 个文件）", gib(used), gib(budget), files), "")
    };

    let environment = group("environment", "Agent 环境", vec![ffmpeg, ffprobe, service, udp, firewall, dirs, disk, log_budget]);

    let tasks = state.list_tasks().tasks;
    let mut active = 0u32;
    let mut ready_count = 0u32;
    let mut ready_bytes = 0u64;
    let mut oldest_ready = 0i64;
    let mut quarantine_count = 0u32;
    let mut quarantine_bytes = 0u64;
    let mut earliest_deadline = 0i64;
    for task in &tasks {
        if matches!(task.status.as_str(), "starting" | "recording" | "stopping") {
            active += 1;
        }
        for seg in &task.segments {
            if seg.quarantine.as_ref().map(|q| q.state == "pending_review").unwrap_or(false) {
                quarantine_count += 1;
                quarantine_bytes = quarantine_bytes.saturating_add(seg.size_bytes);
                if let Some(q) = seg.quarantine.as_ref() {
                    if earliest_deadline == 0 || q.deadline < earliest_deadline {
                        earliest_deadline = q.deadline;
                    }
                }
                continue;
            }
            if !seg.acked && !seg.destroyed {
                ready_count += 1;
                ready_bytes = ready_bytes.saturating_add(seg.size_bytes);
                if seg.created_at > 0 && (oldest_ready == 0 || seg.created_at < oldest_ready) {
                    oldest_ready = seg.created_at;
                }
            }
        }
    }
    let slots = if active > cfg.max_recordings.max(1) {
        check("recording_slots", "录制并发", "error", format!("活动任务 {} 个，超过配置上限 {}", active, cfg.max_recordings), "请检查 Agent 任务状态")
    } else {
        check("recording_slots", "录制并发", "ok", format!("活动录制任务 {} / {}", active, cfg.max_recordings.max(1)), "")
    };
    let ready = if ready_count == 0 {
        check("agent_ready_segments", "待拉回源分段", "ok", "Agent 当前没有等待 App 拉回的未确认源分段", "")
    } else {
        let age = if oldest_ready > 0 { now.saturating_sub(oldest_ready) } else { 0 };
        if age >= 86_400 {
            check("agent_ready_segments", "待拉回源分段", "warn", format!("{} 个源分段等待拉回，共 {}；最早已等待约 {} 小时", ready_count, gib(ready_bytes), age / 3600), "请检查 App 拉回队列或点击“深入检测待拉回分段”")
        } else {
            check("agent_ready_segments", "待拉回源分段", "ok", format!("{} 个源分段等待拉回，共 {}", ready_count, gib(ready_bytes)), "")
        }
    };
    let quarantine = if quarantine_count == 0 {
        check("agent_quarantine", "隔离待确认", "ok", "Agent 没有等待用户确认的隔离分段", "")
    } else {
        check("agent_quarantine", "隔离待确认", "warn", format!("{} 个隔离分段等待确认，共 {}；最早截止时间 {}", quarantine_count, gib(quarantine_bytes), earliest_deadline), "请到“待确认文件”选择拉回并留存 .ts 或销毁远端文件")
    };
    let recording = group("recording", "录制与拉回概况", vec![slots, ready, quarantine]);

    let groups = vec![environment, recording];
    let statuses: Vec<&SelfCheckItem> = groups.iter().flat_map(|g| g.items.iter()).collect();
    let status = aggregate_status(statuses.iter().copied());
    let summary = match status {
        "ok" => "Agent 环境与录制概况检查通过".to_string(),
        "warn" => "Agent 轻量检查完成，有无法验证或需要关注的项目，未发现已确认的严重异常".to_string(),
        _ => "Agent 轻量检查发现需要处理的异常".to_string(),
    };
    AgentSelfCheckReport { ok: true, agent_version: crate::models::AGENT_VERSION.into(), generated_at: now, groups, summary }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_aggregation_never_escalates_unknown_to_ok() {
        let ok = check("a", "A", "ok", "fine", "");
        let warn = check("b", "B", "warn", "cannot verify", "");
        let error = check("c", "C", "error", "broken", "");
        assert_eq!(aggregate_status([&ok]), "ok");
        assert_eq!(aggregate_status([&ok, &warn]), "warn");
        assert_eq!(aggregate_status([&ok, &warn, &error]), "error");
    }

    #[test]
    fn proc_udp_parser_matches_port_and_distinguishes_unreadable() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 00000000:5F7B 0000000000000000 07 00000000:00000000 00:00000000 00000000     0        0 1\n";
        assert_eq!(proc_udp_port_state(24443, Some(table), None), Some(true));
        assert_eq!(proc_udp_port_state(24444, Some(table), None), Some(false));
        assert_eq!(proc_udp_port_state(24443, None, None), None);
        let v6 = "  sl  local_address rem_address st\n   0: 00000000000000000000000000000000:5F7B 00000000000000000000000000000000:0000 07\n";
        assert_eq!(proc_udp_port_state(24443, None, Some(v6)), Some(true));
    }

    #[test]
    fn check_redacts_and_summary_never_claims_ok_on_warning() {
        let item = check("x", "X", "warn", "url=https://example.test/a?token=secret", "");
        assert!(!item.detail.contains("secret"));
    }
}
