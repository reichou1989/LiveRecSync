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
use super::models::{
    RemoteHostCreate, RemoteHostPatch, RemoteHostUi, RemoteLogView,
};

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/remote-hosts", get(list_hosts).post(create_host))
        .route("/remote-hosts/enroll", post(enroll_host))
        .route("/remote-hosts/{id}", axum::routing::put(update_host).delete(delete_host))
        .route("/remote-hosts/{id}/action", post(host_action))
        .route("/remote-hosts/{id}/enroll", post(enroll_existing_host))
        .route("/remote-hosts/{id}/logs", get(host_logs))
        .route("/remote-hosts/{id}/pull-check", get(pull_check))
        .route("/remote-hosts/{id}/old-files", get(old_files))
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

#[derive(Deserialize, Default)]
struct LogsQuery {
    #[serde(default)]
    lines: Option<usize>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    task_id: Option<String>,
}

async fn host_logs(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<LogsQuery>,
) -> Response {
    let lines = q.lines.unwrap_or(300);
    let source = q.source.as_deref().unwrap_or("agent");
    match state.remote.host_logs(&id, lines, source, q.task_id.as_deref()).await {
        Ok(view) => Json(view).into_response(),
        Err(e) => bad(e),
    }
}

async fn pull_check(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.remote.diagnose_pull(&id).await {
        Ok(report) => Json(report).into_response(),
        Err(e) => bad(e),
    }
}

async fn old_files(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.remote.old_files(&id).await {
        Ok(report) => Json(report).into_response(),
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

pub fn _type_anchor(_: RemoteHostUi, _: RemoteLogView) {}
