//! Lightweight Linux system metrics sampled on each heartbeat.

use std::fs;
use std::path::Path;
use std::time::Instant;

use crate::remote::models::HostSystemMetrics;

#[derive(Default)]
pub struct MetricsCollector {
    last_cpu: Option<(u64, u64)>,
    last_net: Option<(u64, u64, Instant)>,
}

impl MetricsCollector {
    pub fn sample(&mut self, data_root: &Path) -> HostSystemMetrics {
        let mut m = HostSystemMetrics::default();
        if let Some((idle, total)) = read_cpu_times() {
            if let Some((prev_idle, prev_total)) = self.last_cpu {
                let dt = total.saturating_sub(prev_total);
                let di = idle.saturating_sub(prev_idle);
                if dt > 0 {
                    m.cpu_percent = (((dt.saturating_sub(di)) as f64 / dt as f64) * 100.0).clamp(0.0, 100.0) as f32;
                }
            }
            self.last_cpu = Some((idle, total));
        }
        if let Ok(raw) = fs::read_to_string("/proc/loadavg") {
            let p: Vec<&str> = raw.split_whitespace().collect();
            if p.len() >= 3 {
                m.load1 = p[0].parse().unwrap_or(0.0);
                m.load5 = p[1].parse().unwrap_or(0.0);
                m.load15 = p[2].parse().unwrap_or(0.0);
            }
        }
        if let Ok(raw) = fs::read_to_string("/proc/meminfo") {
            let mut total = 0u64;
            let mut avail = 0u64;
            for line in raw.lines() {
                if let Some(v) = line.strip_prefix("MemTotal:") {
                    total = first_kb(v);
                } else if let Some(v) = line.strip_prefix("MemAvailable:") {
                    avail = first_kb(v);
                }
            }
            m.mem_total_bytes = total;
            m.mem_used_bytes = total.saturating_sub(avail);
        }
        let total = fs2::total_space(data_root).unwrap_or(0);
        let free = fs2::available_space(data_root).unwrap_or(0);
        m.disk_total_bytes = total;
        m.disk_free_bytes = free;
        m.disk_used_bytes = total.saturating_sub(free);
        if let Ok(raw) = fs::read_to_string("/proc/uptime") {
            m.uptime_secs = raw
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(0.0) as u64;
        }
        if let Some((rx, tx)) = read_net_bytes() {
            let now = Instant::now();
            if let Some((prev_rx, prev_tx, prev_time)) = self.last_net {
                let secs = now.duration_since(prev_time).as_secs_f64().max(0.001);
                m.net_rx_bps = ((rx.saturating_sub(prev_rx)) as f64 / secs) as u64;
                m.net_tx_bps = ((tx.saturating_sub(prev_tx)) as f64 / secs) as u64;
            }
            self.last_net = Some((rx, tx, now));
            m.net_rx_total_bytes = rx;
            m.net_tx_total_bytes = tx;
        }
        m
    }
}

fn first_kb(v: &str) -> u64 {
    v.split_whitespace()
        .next()
        .and_then(|n| n.parse::<u64>().ok())
        .unwrap_or(0)
        .saturating_mul(1024)
}

fn read_cpu_times() -> Option<(u64, u64)> {
    let raw = fs::read_to_string("/proc/stat").ok()?;
    let line = raw.lines().next()?;
    let parts: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .take(8)
        .filter_map(|p| p.parse().ok())
        .collect();
    if parts.len() < 5 {
        return None;
    }
    let idle = parts[3].saturating_add(parts[4]);
    let total: u64 = parts.iter().copied().sum();
    Some((idle, total))
}

fn default_interface() -> Option<String> {
    let raw = fs::read_to_string("/proc/net/route").ok()?;
    for line in raw.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 2 && cols[1] == "00000000" {
            return Some(cols[0].to_string());
        }
    }
    None
}

fn read_net_bytes() -> Option<(u64, u64)> {
    let raw = fs::read_to_string("/proc/net/dev").ok()?;
    let iface = default_interface();
    let mut rx = 0u64;
    let mut tx = 0u64;
    for line in raw.lines().skip(2) {
        let Some((name, rest)) = line.split_once(':') else { continue };
        let name = name.trim();
        if name == "lo" {
            continue;
        }
        if let Some(ref want) = iface {
            if name != want {
                continue;
            }
        }
        if name.starts_with("veth") || name.starts_with("docker") {
            continue;
        }
        let cols: Vec<&str> = rest.split_whitespace().collect();
        if cols.len() >= 9 {
            rx = rx.saturating_add(cols[0].parse::<u64>().unwrap_or(0));
            tx = tx.saturating_add(cols[8].parse::<u64>().unwrap_or(0));
        }
    }
    Some((rx, tx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meminfo_kb_conversion() {
        assert_eq!(first_kb("  16384 kB"), 16 * 1024 * 1024);
        assert_eq!(first_kb("bad"), 0);
    }

    #[test]
    fn collector_returns_non_panicking_metrics() {
        let mut c = MetricsCollector::default();
        let _ = c.sample(Path::new("."));
        let _ = c.sample(Path::new("."));
    }
}

