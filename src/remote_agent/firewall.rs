//! Applies Hysteria port-hopping redirect and best-effort host firewall allow rules.

use std::io::Write;
use std::process::{Command, Stdio};

use crate::remote::protocol::AgentHysteriaConfig;

pub fn apply_hysteria_network(cfg: &AgentHysteriaConfig, skip: bool) -> Result<String, String> {
    if skip {
        return Ok("已跳过防火墙规则（测试模式）".into());
    }
    if cfg.hop_end < cfg.hop_start || cfg.hop_start < 1024 {
        return Err("端口跳跃范围无效".into());
    }
    if command_exists("nft") {
        apply_nft(cfg)?;
        best_effort_ufw(cfg);
        return Ok(format!(
            "nftables: UDP {}-{} -> {}",
            cfg.hop_start, cfg.hop_end, cfg.listen_port
        ));
    }
    if command_exists("iptables") {
        apply_iptables(cfg)?;
        best_effort_ufw(cfg);
        return Ok(format!(
            "iptables: UDP {}-{} -> {}",
            cfg.hop_start, cfg.hop_end, cfg.listen_port
        ));
    }
    Err("未找到 nft 或 iptables，无法配置端口跳跃重定向".into())
}

fn command_exists(name: &str) -> bool {
    for dir in ["/usr/sbin", "/sbin", "/usr/bin", "/bin", "/usr/local/sbin", "/usr/local/bin"] {
        if std::path::Path::new(dir).join(name).is_file() {
            return true;
        }
    }
    Command::new("sh")
        .args(["-c", &format!("command -v {} >/dev/null 2>&1", name)])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn command_path(name: &str) -> String {
    for dir in ["/usr/sbin", "/sbin", "/usr/bin", "/bin", "/usr/local/sbin", "/usr/local/bin"] {
        let p = std::path::Path::new(dir).join(name);
        if p.is_file() {
            return p.display().to_string();
        }
    }
    name.to_string()
}

fn run_quiet(cmd: &mut Command) -> Result<(), String> {
    let output = cmd.output().map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "{}",
            String::from_utf8_lossy(&output.stderr).trim().chars().take(400).collect::<String>()
        ))
    }
}

fn apply_nft(cfg: &AgentHysteriaConfig) -> Result<(), String> {
    let nft = command_path("nft");
    // Remove previous tables; absence is fine.
    let _ = Command::new(&nft)
        .args(["delete", "table", "ip", "liverecsync_nat"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = Command::new(&nft)
        .args(["delete", "table", "ip", "liverecsync_filter"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let script = format!(
        "table ip liverecsync_nat {{\n\
  chain prerouting {{\n\
    type nat hook prerouting priority dstnat; policy accept;\n\
    udp dport {start}-{end} redirect to :{listen}\n\
  }}\n\
}}\n\
table ip liverecsync_filter {{\n\
  chain input {{\n\
    type filter hook input priority filter - 10; policy accept;\n\
    udp dport {start}-{end} accept\n\
    udp dport {listen} accept\n\
  }}\n\
}}\n",
        start = cfg.hop_start,
        end = cfg.hop_end,
        listen = cfg.listen_port,
    );
    let mut child = Command::new(&nft)
        .args(["-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("启动 nft 失败：{e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(script.as_bytes()).map_err(|e| e.to_string())?;
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("nft 应用端口跳跃规则失败：{}", String::from_utf8_lossy(&out.stderr).trim()))
    }
}

fn apply_iptables(cfg: &AgentHysteriaConfig) -> Result<(), String> {
    let ipt = command_path("iptables");
    let range = format!("{}:{}", cfg.hop_start, cfg.hop_end);
    let listen = cfg.listen_port.to_string();
    let _ = Command::new(&ipt)
        .args(["-t", "nat", "-D", "PREROUTING", "-p", "udp", "--dport", &range, "-j", "REDIRECT", "--to-ports", &listen])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    run_quiet(Command::new(&ipt).args([
        "-t", "nat", "-I", "PREROUTING", "1", "-p", "udp", "--dport", &range, "-j", "REDIRECT",
        "--to-ports", &listen,
    ]))?;
    // Filter ACCEPT rules are best-effort because some hosts use nft-only filtering.
    let _ = Command::new(&ipt)
        .args(["-D", "INPUT", "-p", "udp", "--dport", &range, "-j", "ACCEPT"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = Command::new(&ipt)
        .args(["-I", "INPUT", "1", "-p", "udp", "--dport", &range, "-j", "ACCEPT"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = Command::new(&ipt)
        .args(["-I", "INPUT", "1", "-p", "udp", "--dport", &listen, "-j", "ACCEPT"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    Ok(())
}

fn best_effort_ufw(cfg: &AgentHysteriaConfig) {
    if !command_exists("ufw") {
        return;
    }
    let ufw = command_path("ufw");
    let active = Command::new(&ufw)
        .arg("status")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("Status: active"))
        .unwrap_or(false);
    if !active {
        return;
    }
    let range = format!("{}:{}/udp", cfg.hop_start, cfg.hop_end);
    let _ = Command::new(&ufw).args(["allow", &range]).output();
    let listen = format!("{}/udp", cfg.listen_port);
    let _ = Command::new(&ufw).args(["allow", &listen]).output();
}
