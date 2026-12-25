//! Unified rolling/retention manager for every Agent log in `<root>/logs`.
//!
//! Task FFmpeg logs are rolled by their dedicated keeper process. This manager
//! owns Agent system/audit logs and all group/total budgets, age cleanup, usage
//! statistics and explicit user-requested clearing.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::{json, Value};

use crate::log_utils::{copytruncate_rotate, prune_rotated_by_age};
use crate::remote::ui::{AgentLogSettings, SystemLogPolicy};

pub const DIAGNOSTIC_FILES: [&str; 4] = ["agent.log", "hysteria.log", "net.log", "upgrade.log"];

#[derive(Clone, Debug)]
struct Entry {
    name: String,
    path: PathBuf,
    group: &'static str,
    task_id: Option<String>,
    archive: bool,
    protected: bool,
    size: u64,
    modified: u64,
}

fn split_numeric_archive(name: &str, base: &str) -> Option<bool> {
    if name == base { return Some(false); }
    let suffix = name.strip_prefix(base)?.strip_prefix('.')?;
    (!suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit())).then_some(true)
}

fn task_id_of(name: &str) -> Option<String> {
    if let Some(rest) = name.strip_prefix("task-events-") {
        return rest.split(".log").next().filter(|s| !s.is_empty()).map(str::to_string);
    }
    if let Some(rest) = name.strip_prefix("task-") {
        return rest.split(".log").next().filter(|s| !s.is_empty()).map(str::to_string);
    }
    None
}

fn classify(name: &str, size: u64, modified: u64, active_tasks: &HashSet<String>) -> Option<Entry> {
    let make = |group: &'static str, task_id: Option<String>, archive: bool| {
        let protected = group == "task" && task_id.as_ref().map(|id| active_tasks.contains(id)).unwrap_or(false);
        Entry { name: name.to_string(), path: PathBuf::new(), group, task_id: task_id.clone(), archive, protected, size, modified }
    };
    if name.starts_with("task-") && name.contains(".log") {
        let task_id = task_id_of(name)?;
        // task-abc.log[.N] or task-events-abc.log[.N]
        let base_log_end = name.find(".log").map(|i| i + 4).unwrap_or(name.len());
        let rest = &name[base_log_end..];
        let archive = rest.starts_with('.') && rest[1..].chars().all(|c| c.is_ascii_digit()) && rest.len() > 1;
        return Some(make("task", Some(task_id), archive));
    }
    if let Some(archive) = split_numeric_archive(name, "audit.log") {
        return Some(make("audit", None, archive));
    }
    for base in ["agent.log", "hysteria.log", "net.log", "upgrade.log"] {
        if let Some(archive) = split_numeric_archive(name, base) { return Some(make("diagnostics", None, archive)); }
    }
    // Any other plain `.log`/`.log.N` file in the Agent log directory is an
    // Agent-managed diagnostic log too. Config/certs live elsewhere.
    if name.ends_with(".log") || name.contains(".log.") {
        let archive = name.rsplit_once(".log.").map(|(_, s)| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())).unwrap_or(false);
        return Some(make("diagnostics", None, archive));
    }
    None
}

fn scan(logs: &Path, active_tasks: &HashSet<String>) -> Vec<Entry> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(logs) else { return out };
    for e in rd.flatten() {
        let Ok(meta) = e.metadata() else { continue };
        if !meta.is_file() { continue; }
        let name = e.file_name().to_string_lossy().to_string();
        let modified = meta.modified().ok().and_then(|m| m.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
        if let Some(mut item) = classify(&name, meta.len(), modified, active_tasks) {
            item.path = e.path();
            out.push(item);
        }
    }
    out.sort_by(|a, b| a.group.cmp(b.group).then(a.modified.cmp(&b.modified)).then(a.name.cmp(&b.name)));
    out
}

fn remove_entry(logs: &Path, e: &Entry) -> (u64, bool) {
    if e.path.starts_with(logs) && fs::remove_file(&e.path).is_ok() { (e.size, true) } else { (0, false) }
}

fn truncate_active(logs: &Path, path: &Path) -> (u64, bool) {
    if !path.starts_with(logs) { return (0, false); }
    let Ok(meta) = fs::metadata(path) else { return (0, false) };
    if !meta.is_file() { return (0, false); }
    match OpenOptions::new().write(true).open(path).and_then(|f| f.set_len(0)) {
        Ok(_) => (meta.len(), true),
        Err(_) => (0, false),
    }
}

fn rotate_system(logs: &Path, name: &str, policy: &SystemLogPolicy) -> bool {
    let path = logs.join(name);
    let Ok(meta) = fs::metadata(&path) else { return false };
    if meta.len() >= policy.max_file_bytes {
        return copytruncate_rotate(&path, policy.archives()).unwrap_or(false);
    }
    false
}

/// Called by Agent expiry/maintenance every ~30 seconds.
pub fn maintain(logs: &Path, settings: &AgentLogSettings, active_tasks: &HashSet<String>) -> Value {
    // 1. Rotate active Agent-owned/system files according to unified policies.
    let mut rotated_files = 0u64;
    for name in DIAGNOSTIC_FILES {
        if rotate_system(logs, name, &settings.diagnostics) { rotated_files += 1; }
        prune_rotated_by_age(&logs.join(name), settings.diagnostics.retention_days);
    }
    if rotate_system(logs, "audit.log", &settings.audit) { rotated_files += 1; }
    prune_rotated_by_age(&logs.join("audit.log"), settings.audit.retention_days);

    let mut removed_files = 0u64;
    let mut removed_bytes = 0u64;
    let mut entries = scan(logs, active_tasks);

    // 2. Retention days. Terminal task logs age by any file mtime; system/audit
    // only rotate archives (never the active file) by age.
    for e in &entries {
        let expired = match e.group {
            "task" if !e.protected => e.modified.saturating_add(settings.task.retention_days.saturating_mul(86400)) < now_secs(),
            "diagnostics" if e.archive => e.modified.saturating_add(settings.diagnostics.retention_days.saturating_mul(86400)) < now_secs(),
            "audit" if e.archive => e.modified.saturating_add(settings.audit.retention_days.saturating_mul(86400)) < now_secs(),
            _ => false,
        };
        if expired {
            let (bytes, ok) = remove_entry(logs, e);
            if ok { removed_files += 1; removed_bytes += bytes; }
        }
    }

    // 3. Per-group budgets. Delete oldest deletable files first. Active task
    // files and all active current files are never removed by budget cleanup.
    for group in ["task", "diagnostics", "audit"] {
        entries = scan(logs, active_tasks);
        let group_budget = match group { "task" => settings.task.max_total_bytes, "diagnostics" => settings.diagnostics.max_total_bytes, _ => settings.audit.max_total_bytes };
        let mut total: u64 = entries.iter().filter(|e| e.group == group).map(|e| e.size).sum();
        if total <= group_budget { continue; }
        let mut candidates: Vec<&Entry> = entries.iter().filter(|e| e.group == group && !e.protected && (e.group == "task" || e.archive)).collect();
        candidates.sort_by_key(|e| e.modified);
        for e in candidates {
            if total <= group_budget { break; }
            let (bytes, ok) = remove_entry(logs, e);
            if ok { total = total.saturating_sub(bytes); removed_files += 1; removed_bytes += bytes; }
        }
    }

    // 4. Whole-directory hard budget across every Agent log group. Prefer
    // deleting archives of diagnostics, then terminal task logs, then audit.
    let mut over_budget = false;
    let mut final_entries = scan(logs, active_tasks);
    let mut grand: u64 = final_entries.iter().map(|e| e.size).sum();
    if grand > settings.total_budget_bytes {
        for group in ["diagnostics", "task", "audit"] {
            final_entries = scan(logs, active_tasks);
            let mut candidates: Vec<&Entry> = final_entries.iter().filter(|e| e.group == group && !e.protected && if group == "task" { true } else { e.archive }).collect();
            candidates.sort_by_key(|e| e.modified);
            for e in candidates {
                if grand <= settings.total_budget_bytes { break; }
                let (bytes, ok) = remove_entry(logs, e);
                if ok { grand = grand.saturating_sub(bytes); removed_files += 1; removed_bytes += bytes; }
            }
            if grand <= settings.total_budget_bytes { break; }
        }
        if grand > settings.total_budget_bytes { over_budget = true; }
    }

    json!({"rotated_files":rotated_files,"removed_files":removed_files,"removed_bytes":removed_bytes,"over_budget":over_budget,"total_bytes":grand})
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn storage_stats(logs: &Path, settings: &AgentLogSettings, active_tasks: &HashSet<String>) -> Value {
    let entries = scan(logs, active_tasks);
    let mut groups = Vec::new();
    for (id, label, budget, max_bytes, keep, days) in [
        ("task", "任务日志", settings.task.max_total_bytes, settings.task.max_file_bytes, settings.task.keep_files, settings.task.retention_days),
        ("diagnostics", "运行诊断日志", settings.diagnostics.max_total_bytes, settings.diagnostics.max_file_bytes, settings.diagnostics.keep_files, settings.diagnostics.retention_days),
        ("audit", "审计日志", settings.audit.max_total_bytes, settings.audit.max_file_bytes, settings.audit.keep_files, settings.audit.retention_days),
    ] {
        let files: Vec<Value> = entries.iter().filter(|e| e.group == id).map(|e| json!({
            "name":e.name,"size":e.size,"modified_at":e.modified,"archive":e.archive,
            "active_current":!e.archive,"protected":e.protected,"task_id":e.task_id
        })).collect();
        let total: u64 = entries.iter().filter(|e| e.group == id).map(|e| e.size).sum();
        groups.push(json!({"id":id,"label":label,"total_bytes":total,"file_count":files.len(),"files":files,
            "policy":{"max_total_bytes":budget,"max_file_bytes":max_bytes,"keep_files":keep,"retention_days":days}}));
    }
    let total_bytes: u64 = entries.iter().map(|e| e.size).sum();
    let total_budget = settings.total_budget_bytes;
    json!({"generated_at":now_secs(),"groups":groups,"total_bytes":total_bytes,"file_count":entries.len(),
        "total_budget_bytes":total_budget,"over_budget":total_bytes > total_budget})
}

fn append_clear_audit(logs: &Path, message: &str) {
    let path = logs.join("audit.log");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{} [manual_clear] {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), message);
    }
}

fn clear_one(logs: &Path, group: &str, entries: &[Entry]) -> Value {
    let mut removed_files = 0u64;
    let mut cleared_active = 0u64;
    let mut freed = 0u64;
    let mut protected = 0u64;
    let mut protected_bytes = 0u64;
    for e in entries.iter().filter(|e| e.group == group) {
        if e.protected {
            protected += 1;
            protected_bytes += e.size;
            continue;
        }
        if e.archive || group == "task" {
            let (bytes, ok) = remove_entry(logs, e);
            if ok { removed_files += 1; freed += bytes; }
        } else {
            let (bytes, ok) = truncate_active(logs, &logs.join(&e.name));
            if ok { cleared_active += 1; freed += bytes; }
        }
    }
    if group == "audit" {
        append_clear_audit(logs, &format!("手动清空审计日志，释放 {freed} 字节"));
    }
    json!({"group":group,"removed_files":removed_files,"cleared_active":cleared_active,"freed_bytes":freed,
        "protected_files":protected,"protected_bytes":protected_bytes})
}

/// Explicit operator clear: whole group including active current files.
/// Active task logs/archives are protected and reported in the result.
pub fn clear_group(logs: &Path, group: &str, active_tasks: &HashSet<String>) -> Result<Value, String> {
    let entries = scan(logs, active_tasks);
    let mut results = Vec::new();
    match group {
        "task" | "diagnostics" | "audit" => results.push(clear_one(logs, group, &entries)),
        "all" => {
            for g in ["task", "diagnostics", "audit"] { results.push(clear_one(logs, g, &entries)); }
        }
        _ => return Err("不支持的日志分组".into()),
    }
    let sum = |key: &str| -> u64 { results.iter().map(|r| r[key].as_u64().unwrap_or(0)).sum() };
    Ok(json!({"ok":true,"results":results,"removed_files":sum("removed_files"),"cleared_active":sum("cleared_active"),
        "freed_bytes":sum("freed_bytes"),"protected_files":sum("protected_files"),"protected_bytes":sum("protected_bytes")}))
}

pub fn events_path(journal_dir: &Path, task_id: &str) -> PathBuf {
    journal_dir.join(format!("{task_id}.jsonl"))
}

/// Lightweight structured task timeline, separate from raw FFmpeg stderr.
pub fn append_event(journal_dir: &Path, task_id: &str, level: &str, stage: &str, message: &str) {
    append_event_from(journal_dir, task_id, "agent", level, stage, message, None);
}

pub fn append_event_from(journal_dir: &Path, task_id: &str, source: &str, level: &str, stage: &str, message: &str, details: Option<Value>) {
    if task_id.is_empty() || !task_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') { return; }
    let _ = fs::create_dir_all(journal_dir);
    let now = chrono::Utc::now();
    let mut line = json!({"ts":now.timestamp(),"time":now.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string(),
        "source":source,"level":level,"stage":stage,"message":crate::logging::redact(message)});
    if let Some(d) = details { line["details"] = d; }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(events_path(journal_dir, task_id)) {
        let _ = serde_json::to_writer(&mut f, &line);
        let _ = f.write_all(b"\n");
    }
}

pub fn read_events(journal_dir: &Path, task_id: &str, limit: usize) -> Vec<Value> {
    if task_id.is_empty() || !task_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') { return Vec::new(); }
    let path = events_path(journal_dir, task_id);
    let Ok(raw) = fs::read_to_string(path) else { return Vec::new() };
    let mut events: Vec<Value> = raw.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).collect();
    let take = limit.clamp(1, 2000);
    if events.len() > take { events = events.split_off(events.len() - take); }
    events
}

/// Select existing files for a manual ZIP export. Paths are classified with the
/// same policy as storage statistics; no active log is modified.
pub fn archive_selection(logs: &Path, group: &str, active_tasks: &HashSet<String>) -> Result<Vec<(String, PathBuf, u64, i64)>, String> {
    if !matches!(group, "task" | "diagnostics" | "audit" | "all") { return Err("不支持的日志保存类型".into()); }
    let entries = scan(logs, active_tasks);
    Ok(entries.into_iter().filter(|e| group == "all" || e.group == group).map(|e| {
        let dir = match e.group { "task" => "tasks", "audit" => "audit", _ => "system" };
        (format!("{dir}/{}", e.name), e.path, e.size, e.modified as i64)
    }).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("lr-logmgr-{name}-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&p).unwrap(); p
    }
    #[test]
    fn rotates_all_system_logs_and_protects_active_tasks() {
        let d = tmp("rotate");
        let mut s = AgentLogSettings::default();
        s.total_budget_bytes = 64*1024*1024;
        s.diagnostics.max_file_bytes = 256*1024;
        s.diagnostics.keep_files = 3;
        s.diagnostics.max_total_bytes = 16*1024*1024;
        s.audit.max_file_bytes = 256*1024;
        s.audit.keep_files = 2;
        s.audit.max_total_bytes = 16*1024*1024;
        s.task.max_file_bytes = 256*1024;
        s.task.keep_files = 3;
        s.task.max_total_bytes = 16*1024*1024;
        for name in ["agent.log","hysteria.log","net.log","upgrade.log","audit.log"] {
            fs::write(d.join(name), vec![b'x'; 300*1024]).unwrap();
        }
        fs::write(d.join("task-active.log"), vec![b'a'; 1024]).unwrap();
        fs::write(d.join("task-old.log"), vec![b'b'; 1024]).unwrap();
        let active: HashSet<String> = ["active".to_string()].into_iter().collect();
        let r = maintain(&d, &s, &active);
        assert_eq!(r["rotated_files"], 5);
        for n in ["agent.log.1","hysteria.log.1","net.log.1","upgrade.log.1","audit.log.1"] { assert!(d.join(n).exists(), "{n}"); }
        assert_eq!(fs::metadata(d.join("agent.log")).unwrap().len(), 0);
        let cleared = clear_group(&d, "task", &active).unwrap();
        assert_eq!(cleared["protected_files"], 1);
        assert!(d.join("task-active.log").exists());
        assert!(!d.join("task-old.log").exists());
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn events_roundtrip_and_redact() {
        let d = tmp("events");
        append_event(&d, "abc123", "info", "created", "token=verysecret https://x.test/a?sig=abc");
        let v = read_events(&d, "abc123", 20);
        assert_eq!(v.len(), 1);
        let msg = v[0]["message"].as_str().unwrap();
        assert!(!msg.contains("verysecret") && !msg.contains("sig=abc"));
        assert!(msg.contains("<redacted>"));
        let _ = fs::remove_dir_all(d);
    }
}
