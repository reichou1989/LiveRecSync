//! Runtime scheduling glue around the pure occupancy-ratio planner.

use super::models::RemoteHost;
use super::planner::{choose_host, HostSnapshot, ScheduleDecision};

pub fn decide_for_hosts(hosts: &[RemoteHost], snapshots: &[HostSnapshot]) -> ScheduleDecision {
    let enabled_ids: Vec<&str> = hosts
        .iter()
        .filter(|h| h.enabled && !h.deletion_requested)
        .map(|h| h.id.as_str())
        .collect();
    let filtered: Vec<HostSnapshot> = snapshots
        .iter()
        .filter(|s| enabled_ids.contains(&s.id.as_str()))
        .cloned()
        .collect();
    choose_host(&filtered)
}

