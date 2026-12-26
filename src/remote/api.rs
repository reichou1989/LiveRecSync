//! Local administrative API for remote hosts.

use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::engine::AppState;

use super::manager::SettingsDefaults;
use super::models::{RemoteHostCreate, RemoteHostPatch, RemoteHostUi};

static SAVE_REMOTE_LOGS_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/remote-hosts", get(list_hosts).post(create_host))
        .route("/remote-hosts/enroll", post(enroll_host))
        .route("/remote-hosts/{id}", axum::routing::put(update_host).delete(delete_host))
        .route("/remote-hosts/{id}/action", post(host_action))
        .route("/remote-hosts/{id}/enroll", post(enroll_existing_host))
        .route("/remote-hosts/{id}/agent-ui/manifest", get(agent_ui_manifest))
        .route("/remote-hosts/{id}/agent-ui/asset/{*path}", get(agent_ui_asset))
        .route("/remote-hosts/{id}/agent-ui/api/{*path}", axum::routing::any(agent_ui_api))
        .route("/remote-hosts/{id}/pull-check", get(pull_check))
        .route("/remote-hosts/{id}/self-check", get(self_check))
        .route("/remote-hosts/{id}/old-files", get(old_files))
        .route("/remote-hosts/{id}/quarantine", get(list_quarantine))
        .route("/remote-hosts/{id}/save-logs", post(save_remote_logs))
        .route("/remote-hosts/{id}/task-journal", get(task_journal))
        .route("/remote-hosts/{id}/quarantine/{task_id}/{seq}/pull", post(pull_quarantine))
        .route("/remote-hosts/{id}/quarantine/{task_id}/{seq}/destroy", post(destroy_quarantine))
        .route("/remote-hosts/{id}/quarantine/{task_id}/{seq}/cleanup", post(cleanup_quarantine))
        .route("/remote-hosts/{id}/quarantine/{task_id}/{seq}/force-raw", post(force_raw_quarantine))
        .route("/remote-hosts/{id}/old-files/{task_id}/pull", post(pull_old_file))
        .route("/remote-hosts/{id}/old-files/{task_id}/destroy", post(destroy_old_file))
        .route("/remote-feature", post(set_remote_feature))
        .route("/remote-components/local-hysteria/update", post(update_local_hysteria))
        .route("/remote-components/local-hysteria/check", post(check_local_hysteria))
        .route("/remote-components/local-hysteria/reset", post(reset_local_hysteria))
}

fn bad(message: impl Into<String>) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": message.into(), "code": "bad_request"}))).into_response()
}

fn parse_json<T: serde::de::DeserializeOwned>(payload: Result<Json<T>, JsonRejection>) -> Result<T, Response> {
    payload.map(|Json(v)| v).map_err(|e| bad(format!("请求 JSON 无效：{e}")))
}

async fn list_hosts(State(state): State<Arc<AppState>>) -> Json<Value> {
    let list = state.remote.hosts_view().await;
    Json(json!({
        "ok": true,
        "feature_enabled": state.settings.read().await.remote_feature_enabled,
        "local_hysteria": state.remote.local_hysteria_info(),
        "hosts": list.hosts,
        "totals": list.totals,
        "state_revision": state.state_revision.load(std::sync::atomic::Ordering::Relaxed).max(state.remote.state_revision.load(std::sync::atomic::Ordering::Relaxed)),
        "defaults": {
            "segment_minutes": state.settings.read().await.remote_segment_minutes,
            "merge_minutes": state.settings.read().await.remote_merge_minutes,
            "heartbeat_secs": state.settings.read().await.remote_heartbeat_secs,
            "offline_failures": state.settings.read().await.remote_offline_failures,
            "fallback_after_secs": state.settings.read().await.remote_fallback_after_secs,
        }
    }))
}

async fn update_local_hysteria(State(state): State<Arc<AppState>>) -> Response {
    match state.remote.update_local_hysteria().await {
        Ok(message) => { state.remote.bump_state_revision(); Json(json!({"ok": true, "message": message})).into_response() },
        Err(e) => bad(e),
    }
}

async fn check_local_hysteria(State(state): State<Arc<AppState>>) -> Response {
    match state.remote.check_local_hysteria().await {
        Ok(info) => Json(json!({"ok": true, "local_hysteria": info})).into_response(),
        Err(e) => bad(e),
    }
}

async fn reset_local_hysteria(State(state): State<Arc<AppState>>) -> Response {
    match state.remote.reset_local_hysteria().await {
        Ok(message) => { state.remote.bump_state_revision(); Json(json!({"ok": true, "message": message})).into_response() },
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct RemoteFeatureBody {
    enabled: bool,
    #[serde(default)]
    confirmed: bool,
}

async fn set_remote_feature(
    State(state): State<Arc<AppState>>,
    payload: Result<Json<RemoteFeatureBody>, JsonRejection>,
) -> Response {
    let body = match parse_json(payload) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if body.enabled && !body.confirmed {
        return bad("启用远程主机前请先阅读说明并勾选确认");
    }
    let mut settings = state.settings.read().await.clone();
    settings.remote_feature_enabled = body.enabled;
    if let Err(e) = state.store.save_settings(&settings) {
        return bad(format!("保存远程主机功能开关失败：{e}"));
    }
    *state.settings.write().await = settings;
    state.remote.notify_settings_changed().await;
    Json(json!({"ok": true, "feature_enabled": body.enabled})).into_response()
}

async fn create_host(
    State(state): State<Arc<AppState>>,
    payload: Result<Json<RemoteHostCreate>, JsonRejection>,
) -> Response {
    let req = match parse_json(payload) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let settings = state.settings.read().await.clone();
    let defaults = SettingsDefaults {
        max_recordings: settings.remote_default_max_recordings,
        min_free_gb: settings.remote_default_min_free_gb,
        brutal_mbps: settings.remote_default_brutal_mbps,
        listen_port: settings.remote_default_listen_port,
        hop_start: settings.remote_default_hop_start,
        hop_end: settings.remote_default_hop_end,
        hop_interval_secs: settings.remote_default_hop_interval_secs,
    };
    match state.remote.create_host(req, &defaults).await {
        Ok(host) => {
            let ui = state.remote.hosts_view().await.hosts.into_iter().find(|h| h.host.id == host.id);
            (StatusCode::CREATED, Json(json!({"ok": true, "host": ui}))).into_response()
        }
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct EnrollBody {
    #[serde(flatten)]
    host: RemoteHostCreate,
    enroll_port: u16,
    pairing_code: String,
    #[serde(default)]
    enroll_fingerprint: String,
}

async fn enroll_host(
    State(state): State<Arc<AppState>>,
    payload: Result<Json<EnrollBody>, JsonRejection>,
) -> Response {
    let body = match parse_json(payload) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let settings = state.settings.read().await.clone();
    let defaults = SettingsDefaults {
        max_recordings: settings.remote_default_max_recordings,
        min_free_gb: settings.remote_default_min_free_gb,
        brutal_mbps: settings.remote_default_brutal_mbps,
        listen_port: settings.remote_default_listen_port,
        hop_start: settings.remote_default_hop_start,
        hop_end: settings.remote_default_hop_end,
        hop_interval_secs: settings.remote_default_hop_interval_secs,
    };
    match state
        .remote
        .enroll_host(
            body.host,
            &defaults,
            body.enroll_port,
            &body.pairing_code,
            &body.enroll_fingerprint,
        )
        .await
    {
        Ok(host) => {
            let ui = state.remote.hosts_view().await.hosts.into_iter().find(|h| h.host.id == host.id);
            (StatusCode::CREATED, Json(json!({"ok": true, "host": ui, "message": "现场配对成功，正在等待正式隧道心跳"}))).into_response()
        }
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct ExistingEnrollBody {
    enroll_port: u16,
    pairing_code: String,
    #[serde(default)]
    enroll_fingerprint: String,
}

async fn enroll_existing_host(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    payload: Result<Json<ExistingEnrollBody>, JsonRejection>,
) -> Response {
    let body = match parse_json(payload) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let host = match state.remote.host_by_id(&id).await {
        Some(h) => h,
        None => return bad("待配对的远程主机不存在"),
    };
    match state
        .remote
        .enroll_existing_host(
            &host,
            body.enroll_port,
            &body.pairing_code,
            &body.enroll_fingerprint,
        )
        .await
    {
        Ok(host) => {
            let ui = state.remote.hosts_view().await.hosts.into_iter().find(|h| h.host.id == host.id);
            (StatusCode::CREATED, Json(json!({"ok": true, "host": ui, "message": "现场配对成功，正在等待正式隧道心跳"}))).into_response()
        }
        Err(e) => bad(e),
    }
}

async fn update_host(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    payload: Result<Json<RemoteHostPatch>, JsonRejection>,
) -> Response {
    let patch = match parse_json(payload) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match state.remote.update_host(&id, patch).await {
        Ok(host) => {
            let ui = state.remote.hosts_view().await.hosts.into_iter().find(|h| h.host.id == host.id);
            Json(json!({"ok": true, "host": ui})).into_response()
        }
        Err(e) => bad(e),
    }
}

#[derive(Deserialize, Default)]
struct DeleteBody {
    #[serde(default)]
    force: bool,
    #[serde(default)]
    confirm_switch: bool,
}

async fn delete_host(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    payload: Option<Json<DeleteBody>>,
) -> Response {
    let body = payload.map(|Json(v)| v).unwrap_or_default();
    if body.force {
        // Force deletion intentionally discards unpulled remote TS only after an explicit request;
        // the frontend performs a second confirmation and sends force=true only after that.
    }
    match state.remote.delete_host(&id, body.force, body.confirm_switch).await {
        Ok(message) => { state.remote.bump_state_revision(); Json(json!({"ok": true, "message": message})).into_response() },
        Err(e) if e.starts_with("CONFIRM_SWITCH:") => (
            StatusCode::CONFLICT,
            Json(json!({
                "ok": false,
                "code": "active_tasks_need_confirm",
                "error": e.trim_start_matches("CONFIRM_SWITCH:"),
            })),
        )
            .into_response(),
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct ActionBody {
    action: String,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    components: Option<Vec<String>>,
}

async fn host_action(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    payload: Result<Json<ActionBody>, JsonRejection>,
) -> Response {
    let body = match parse_json(payload) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match state.remote.host_action(&id, &body.action, body.task_id.as_deref(), body.components.as_deref()).await {
        Ok(message) => { state.remote.bump_state_revision(); Json(json!({"ok": true, "message": message})).into_response() },
        Err(e) => bad(e),
    }
}

async fn pull_check(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.remote.diagnose_pull(&id).await {
        Ok(report) => Json(report).into_response(),
        Err(e) => bad(e),
    }
}

async fn self_check(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.remote.self_check(&id).await {
        Ok(report) => Json(report).into_response(),
        Err(e) => (StatusCode::TOO_MANY_REQUESTS, Json(json!({"ok":false,"error":e,"code":"self_check_busy"}))).into_response(),
    }
}

async fn old_files(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.remote.old_files(&id).await {
        Ok(report) => Json(report).into_response(),
        Err(e) => bad(e),
    }
}

async fn list_quarantine(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    if state.remote.host_by_id(&id).await.is_none() { return bad("远程主机不存在"); }
    let reviews: Vec<_> = state.remote.quarantine_reviews().await.into_iter().filter(|r| r.host_id == id).collect();
    Json(json!({"ok":true,"host_id":id,"reviews":reviews,"now":chrono::Utc::now().timestamp()})).into_response()
}

#[derive(Deserialize, Default)]
struct JournalQuery { task_id: Option<String> }

#[derive(Deserialize, Default)]
struct SaveLogsBody { group: Option<String> }

async fn save_remote_logs(State(state): State<Arc<AppState>>, Path(id): Path<String>, Json(body): Json<SaveLogsBody>) -> Response {
    let group = body.group.unwrap_or_default();
    if !matches!(group.as_str(), "task" | "diagnostics" | "audit" | "all") { return bad("不支持的日志保存类型"); }
    let save_lock = SAVE_REMOTE_LOGS_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
    let _save_guard = match save_lock.try_lock() {
        Ok(g) => g,
        Err(_) => return (StatusCode::CONFLICT, Json(json!({"ok":false,"error":"已有日志保存任务正在进行，请等待完成后再试","code":"save_busy"}))).into_response(),
    };
    let Some(host) = state.remote.host_by_id(&id).await else { return bad("远程主机不存在"); };
    let Ok((client, _, _)) = state.remote.client_for_host(&id).await else { return bad("连接远程 Agent 失败，无法保存日志"); };
    let root = state.active_recordings_dir().await; let dir = root.join("Logs");
    if let Err(e) = tokio::fs::create_dir_all(&dir).await { return bad(format!("创建 Logs 目录失败：{e}")); }
    // Estimate archive size from the Agent's lightweight storage stats so a
    // nearly-full NAS fails before creating a partial archive. The actual
    // streamed response is validated again after download.
    let mut estimated_bytes = 0u64;
    if let Ok((status, _, stats_bytes)) = client.ui_request(reqwest::Method::GET, "/v1/ui-api/logs/sources", None).await {
        if status == StatusCode::OK {
            let value: Value = serde_json::from_slice(&stats_bytes).unwrap_or_default();
            if let Some(groups) = value.pointer("/storage/groups").and_then(|v| v.as_array()) {
                for g in groups {
                    let gid = g.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    if group == "all" || gid == group {
                        estimated_bytes = estimated_bytes.saturating_add(g.get("total_bytes").and_then(|v| v.as_u64()).unwrap_or(0));
                    }
                }
            }
        }
    }
    const DISK_MARGIN: u64 = 64 * 1024 * 1024;
    let dir_space = dir.clone();
    let available = match tokio::task::spawn_blocking(move || fs2::available_space(&dir_space)).await {
        Ok(Ok(v)) => v,
        _ => return bad("无法读取 Logs 目录剩余空间，已取消保存以保护磁盘"),
    };
    if available < estimated_bytes.saturating_add(DISK_MARGIN) {
        return bad(format!("Logs 所在磁盘余量不足：需要至少为本次日志包和 64 MiB 安全余量留出空间（当前可用 {:.2} GiB）", available as f64 / 1024.0 / 1024.0 / 1024.0));
    }
    let payload = serde_json::to_vec(&json!({"group":group})).unwrap_or_default();
    let hostname = crate::recorder::sanitize_component(&host.name, 48);
    let label = match group.as_str() { "task" => "任务日志", "diagnostics" => "运行诊断日志", "audit" => "审计日志", _ => "全部日志" };
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let base = format!("Agent_{hostname}_{label}_{stamp}");
    let target = crate::zip_util::unique_archive_path(&dir, &base);
    let tmp = dir.join(format!(".AgentLogs-{}.part", uuid::Uuid::new_v4().simple()));
    let (_, _, total_bytes) = match client.ui_download_to_file(reqwest::Method::POST, "/v1/ui-api/logs/save", Some(payload), 240, &tmp).await {
        Ok(v) => v,
        Err(e) => { let _ = tokio::fs::remove_file(&tmp).await; return bad(format!("保存远程日志失败：{e}")); }
    };
    let verify_path = tmp.clone();
    let valid = tokio::task::spawn_blocking(move || crate::zip_util::validate_zip_file(&verify_path)).await;
    match valid {
        Ok(Ok(_)) if total_bytes >= 22 => {}
        Ok(Err(e)) => { let _ = tokio::fs::remove_file(&tmp).await; return bad(format!("Agent 返回的日志归档校验失败：{e}")); }
        Err(e) => { let _ = tokio::fs::remove_file(&tmp).await; return bad(format!("校验日志归档任务异常：{e}")); }
        _ => { let _ = tokio::fs::remove_file(&tmp).await; return bad("Agent 返回的日志归档为空或不完整"); }
    }
    if let Err(e) = tokio::fs::rename(&tmp, &target).await { let _ = tokio::fs::remove_file(&tmp).await; return bad(format!("完成日志归档失败：{e}")); }
    state.remote.append_local_audit(json!({"event":"logs_saved","actor":"user","timestamp":chrono::Utc::now().timestamp(),"source":"agent","host_id":id,"host_name":host.name,"group":group,"file":target.display().to_string(),"bytes":total_bytes}));
    Json(json!({"ok":true,"message":format!("已保存到 {}（{} 字节）", target.display(), total_bytes),"path":target.display().to_string(),"bytes":total_bytes})).into_response()
}

async fn task_journal(State(state): State<Arc<AppState>>, Path(id): Path<String>, Query(q): Query<JournalQuery>) -> Response {
    if state.remote.host_by_id(&id).await.is_none() { return bad("远程主机不存在"); }
    let task_id = q.task_id.unwrap_or_default();
    if task_id.is_empty() || task_id.len() > 128 || !task_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') { return bad("任务号无效"); }
    let path = state.remote.store.root.join("task-journal").join(format!("{task_id}.jsonl"));
    let mut events: Vec<Value> = std::fs::read_to_string(path).unwrap_or_default().lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).collect();
    if events.len() > 1000 { events = events.split_off(events.len() - 1000); }
    let reviews: Vec<_> = state.remote.quarantine_reviews().await.into_iter().filter(|r| r.host_id == id && r.task_id == task_id).collect();
    let local_now = chrono::Local::now();
    let timezone_offset_minutes = local_now.offset().local_minus_utc() / 60;
    let timezone_name = local_now.format("%Z").to_string();
    Json(json!({
        "ok": true, "task_id": task_id, "events": events, "reviews": reviews,
        "app_timezone_offset_minutes": timezone_offset_minutes,
        "app_timezone_name": timezone_name,
        "server_now": chrono::Utc::now().timestamp()
    })).into_response()
}

async fn pull_quarantine(State(state): State<Arc<AppState>>, Path((id, task_id, seq)): Path<(String, String, u32)>) -> Response {
    match state.remote.start_manual_quarantine_pull(&id, &task_id, seq).await {
        Ok(message) => Json(json!({"ok":true,"message":message})).into_response(),
        Err(e) => bad(e),
    }
}

async fn destroy_quarantine(State(state): State<Arc<AppState>>, Path((id, task_id, seq)): Path<(String, String, u32)>) -> Response {
    match state.remote.destroy_quarantine_review(&id, &task_id, seq).await {
        Ok(message) => Json(json!({"ok":true,"message":message})).into_response(),
        Err(e) => bad(e),
    }
}

async fn cleanup_quarantine(State(state): State<Arc<AppState>>, Path((id, task_id, seq)): Path<(String, String, u32)>) -> Response {
    match state.remote.confirm_quarantine_cleanup(&id, &task_id, seq).await {
        Ok(message) => Json(json!({"ok":true,"message":message})).into_response(),
        Err(e) => bad(e),
    }
}

async fn force_raw_quarantine(State(state): State<Arc<AppState>>, Path((id, task_id, seq)): Path<(String, String, u32)>) -> Response {
    match state.remote.force_save_manual_raw(&id, &task_id, seq).await {
        Ok(message) => Json(json!({"ok":true,"message":message})).into_response(),
        Err(e) => bad(e),
    }
}

async fn pull_old_file(
    State(state): State<Arc<AppState>>,
    Path((id, task_id)): Path<(String, String)>,
) -> Response {
    match state.remote.pull_old_files(&id, &task_id).await {
        Ok(message) => { state.remote.bump_state_revision(); Json(json!({"ok": true, "message": message})).into_response() },
        Err(e) => bad(e),
    }
}

async fn destroy_old_file(
    State(state): State<Arc<AppState>>,
    Path((id, task_id)): Path<(String, String)>,
) -> Response {
    match state.remote.destroy_old_files(&id, &task_id).await {
        Ok(message) => { state.remote.bump_state_revision(); Json(json!({"ok": true, "message": message})).into_response() },
        Err(e) => bad(e),
    }
}

pub fn _type_anchor(_: RemoteHostUi) {}

async fn agent_ui_proxy_response(resp: Result<(reqwest::StatusCode, reqwest::header::HeaderMap, Vec<u8>), crate::remote::client::AgentCallError>) -> Response {
    match resp {
        Ok((status, headers, bytes)) => {
            let code = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let mut out = Response::new(axum::body::Body::from(bytes));
            *out.status_mut() = code;
            if let Some(ct) = headers.get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()) {
                if let Ok(v) = axum::http::HeaderValue::from_str(ct) { out.headers_mut().insert(axum::http::header::CONTENT_TYPE, v); }
            }
            out.headers_mut().insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static("no-store"));
            out
        }
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({"ok":false,"error":e.to_string(),"code":e.code}))).into_response(),
    }
}

async fn agent_ui_manifest(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let client = match state.remote.client_for_host(&id).await { Ok((c, _, _)) => c, Err(e) => return (StatusCode::BAD_GATEWAY, Json(json!({"ok":false,"error":e}))).into_response() };
    agent_ui_proxy_response(client.ui_request(reqwest::Method::GET, "/v1/ui/manifest", None).await).await
}

async fn agent_ui_asset(State(state): State<Arc<AppState>>, Path((id, path)): Path<(String, String)>) -> Response {
    // Generic host currently serves a single self-contained HTML entry. Only the
    // manifest's relative index.html is addressable; no arbitrary Agent route.
    if path != "index.html" { return (StatusCode::NOT_FOUND, Json(json!({"ok":false,"error":"面板资源不存在"}))).into_response(); }
    let client = match state.remote.client_for_host(&id).await { Ok((c, _, _)) => c, Err(e) => return (StatusCode::BAD_GATEWAY, Json(json!({"ok":false,"error":e}))).into_response() };
    let mut resp = agent_ui_proxy_response(client.ui_request(reqwest::Method::GET, "/v1/ui/index.html", None).await).await;
    // The frame is same-origin with the admin App, but it receives no Agent token or
    // gateway credentials itself; every API call still passes the App admin proxy.
    resp.headers_mut().insert("x-content-type-options", axum::http::HeaderValue::from_static("nosniff"));
    resp.headers_mut().insert("referrer-policy", axum::http::HeaderValue::from_static("no-referrer"));
    resp
}

async fn agent_ui_api(State(state): State<Arc<AppState>>, Path((id, path)): Path<(String, String)>, request: axum::extract::Request) -> Response {
    let method = request.method().clone();
    let query = request.uri().query().map(|q| format!("?{q}")).unwrap_or_default();
    let allowed = matches!(path.as_str(), "tasks" | "tasks/events" | "tasks/detail" | "logs/sources" | "logs" | "logs/clear" | "files" | "settings");
    if !allowed { return (StatusCode::NOT_FOUND, Json(json!({"ok":false,"error":"面板接口不存在"}))).into_response(); }
    let allowed_method = (method == axum::http::Method::GET && path != "logs/clear")
        || (method == axum::http::Method::PUT && path == "settings")
        || (method == axum::http::Method::POST && path == "logs/clear");
    if !allowed_method {
        return (StatusCode::METHOD_NOT_ALLOWED, Json(json!({"ok":false,"error":"面板接口不支持该操作"}))).into_response();
    }
    let body = if method == axum::http::Method::PUT || method == axum::http::Method::POST {
        match axum::body::to_bytes(request.into_body(), 64 * 1024).await {
            Ok(b) if !b.is_empty() => Some(b.to_vec()), _ => return (StatusCode::BAD_REQUEST, Json(json!({"ok":false,"error":"请求体无效或超过 64 KiB"}))).into_response(),
        }
    } else { None };
    let client = match state.remote.client_for_host(&id).await { Ok((c, _, _)) => c, Err(e) => return (StatusCode::BAD_GATEWAY, Json(json!({"ok":false,"error":e}))).into_response() };
    let upstream = format!("/v1/ui-api/{path}{query}");
    let method = match method.as_str() { "PUT" => reqwest::Method::PUT, "POST" => reqwest::Method::POST, _ => reqwest::Method::GET };
    agent_ui_proxy_response(client.ui_request(method, &upstream, body).await).await
}
