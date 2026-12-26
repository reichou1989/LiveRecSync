//! Axum HTTP API, gateway authentication middleware and static frontend hosting.

use std::fs;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, Request, State};
use axum::http::header::{
    ACCEPT_RANGES, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use tokio_util::io::ReaderStream;

use crate::engine::AppState;
use crate::models::{Platform, Quality, RecordMode, RoomPatch, APP_VERSION};
use crate::openapi;

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/static/app.js");
const LOGS_JS: &str = include_str!("../web/static/logs.js");
const ROOMS_JS: &str = include_str!("../web/static/rooms.js");
const RECORDINGS_JS: &str = include_str!("../web/static/recordings.js");
const REMOTE_HOSTS_VIEW_JS: &str = include_str!("../web/static/remote_hosts_view.js");
const SELF_CHECK_JS: &str = include_str!("../web/static/self_check.js");
const NOTIFICATIONS_JS: &str = include_str!("../web/static/notifications.js");
const BOOT_JS: &str = include_str!("../web/static/boot.js");
const TRIM_SDK_JS: &str = include_str!("../web/static/vendor/trim-web-app.js");
const STYLE_CSS: &str = include_str!("../web/static/style.css");
const APP_ICON: &[u8] = include_bytes!("../web/static/app-icon.png");

fn api_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (status, Json(json!({"ok": false, "error": message.into(), "code": code}))).into_response()
}

fn bad_request(message: impl Into<String>) -> Response {
    api_error(StatusCode::BAD_REQUEST, "bad_request", message)
}

fn parse_json<T: serde::de::DeserializeOwned>(payload: Result<Json<T>, JsonRejection>) -> Result<T, Response> {
    payload.map(|Json(v)| v).map_err(|e| bad_request(format!("请求 JSON 无效：{e}")))
}

async fn require_admin(State(state): State<Arc<AppState>>, request: Request, next: Next) -> Response {
    if state.paths.dev_bypass_auth {
        return next.run(request).await;
    }
    let headers = request.headers();
    let uid = headers.get("x-trim-userid").and_then(|v| v.to_str().ok()).unwrap_or("").trim();
    if uid.is_empty() {
        return api_error(StatusCode::UNAUTHORIZED, "unauthorized", "未检测到飞牛登录身份，请从飞牛桌面或飞牛 App 打开本应用");
    }
    let is_admin = headers
        .get("x-trim-isadmin")
        .and_then(|v| v.to_str().ok())
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes"))
        .unwrap_or(false);
    if !is_admin {
        return api_error(StatusCode::FORBIDDEN, "forbidden", "仅管理员可以使用直播录传的管理功能");
    }
    next.run(request).await
}

fn api_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/health", get(health))
        .route("/rooms", get(list_rooms).post(add_rooms))
        .route("/rooms/{id}", axum::routing::put(update_room).delete(delete_room))
        .route("/rooms/{id}/action", post(room_action))
        .route("/engine", post(engine_action))
        .route("/recordings", get(list_recordings))
        .route("/recordings/{id}", axum::routing::delete(delete_recording))
        .route("/videos", get(videos))
        .route("/content", get(content))
        .route("/settings", get(get_settings).put(put_settings))
        .route("/storage", get(storage_info))
        .route("/storage/recording-dir", axum::routing::put(set_recording_dir).delete(reset_recording_dir))
        .route("/proxy/test", post(proxy_test))
        .route("/covers", axum::routing::delete(clear_covers))
        .route("/covers/{id}", get(cover_image))
        .route("/translate/test", post(translate_test))
        .route("/logs", get(logs))
        .route("/logs/stats", get(logs_stats))
        .route("/logs/clear", post(logs_clear))
        .route("/logs/save", post(logs_save))
        .route("/notifications", get(notifications_list))
        .route("/notifications/catalog", get(notifications_catalog))
        .route("/notifications/publish", post(notifications_publish))
        .route("/notifications/resolve-test", post(notifications_resolve_test))
        .route("/notifications/test/clear", post(notifications_clear_test))
        .route("/notifications/{id}/read", post(notifications_read))
        .route("/notifications/{id}/acknowledge", post(notifications_acknowledge))
        .route("/onboarding", get(onboarding_state))
        .route("/onboarding/directory/confirm", post(onboarding_confirm_directory))
        .route("/onboarding/step", post(onboarding_step))
        .route("/onboarding/skip", post(onboarding_skip))
        .route("/onboarding/complete", post(onboarding_complete))
        .route("/onboarding/restart", post(onboarding_restart))
        .route("/ffmpeg", get(ffmpeg_info))
        .route("/system", get(system_info))
        .route("/app-time", get(app_time))
}

fn static_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/", get(index))
        .route("/static/{*path}", get(static_asset))
        .route("/favicon.ico", get(favicon))
}

/// Build the complete router for both root (local development) and the FNOS gateway prefix.
pub fn build_router(state: Arc<AppState>) -> Router {
    let prefix = state.paths.gateway_prefix.clone();
    let api = api_routes()
        .merge(crate::remote::api::routes())
        .route_layer(middleware::from_fn_with_state(state.clone(), require_admin));
    let statics = static_routes();
    let prefixed = Router::new()
        .nest("/api", api.clone())
        .merge(statics.clone());
    Router::new()
        .nest("/api", api)
        .merge(statics.clone())
        .nest(&prefix, prefixed)
        .route(&format!("{prefix}/"), get(index))
        .with_state(state)
}

async fn healthz() -> Json<Value> {
    Json(json!({"ok": true}))
}

async fn index() -> Response {
    let mut resp = Html(INDEX_HTML).into_response();
    resp.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-cache, no-store, must-revalidate"));
    resp
}

async fn favicon() -> Response {
    asset_response("image/png", APP_ICON.to_vec())
}

fn asset_response(content_type: &'static str, bytes: Vec<u8>) -> Response {
    let mut resp = Response::new(Body::from(bytes));
    resp.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    resp.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp
}

async fn static_asset(Path(path): Path<String>) -> Response {
    match path.as_str() {
        "app.js" => asset_response("application/javascript; charset=utf-8", APP_JS.as_bytes().to_vec()),
        "logs.js" => asset_response("application/javascript; charset=utf-8", LOGS_JS.as_bytes().to_vec()),
        "rooms.js" => asset_response("application/javascript; charset=utf-8", ROOMS_JS.as_bytes().to_vec()),
        "recordings.js" => asset_response("application/javascript; charset=utf-8", RECORDINGS_JS.as_bytes().to_vec()),
        "remote_hosts_view.js" => asset_response("application/javascript; charset=utf-8", REMOTE_HOSTS_VIEW_JS.as_bytes().to_vec()),
        "self_check.js" => asset_response("application/javascript; charset=utf-8", SELF_CHECK_JS.as_bytes().to_vec()),
        "notifications.js" => asset_response("application/javascript; charset=utf-8", NOTIFICATIONS_JS.as_bytes().to_vec()),
        "boot.js" => asset_response("application/javascript; charset=utf-8", BOOT_JS.as_bytes().to_vec()),
        "vendor/trim-web-app.js" => asset_response("application/javascript; charset=utf-8", TRIM_SDK_JS.as_bytes().to_vec()),
        "style.css" => asset_response("text/css; charset=utf-8", STYLE_CSS.as_bytes().to_vec()),
        "app-icon.png" => asset_response("image/png", APP_ICON.to_vec()),
        _ => api_error(StatusCode::NOT_FOUND, "not_found", "静态资源不存在"),
    }
}

async fn health(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(serde_json::to_value(state.health().await).unwrap_or_else(|_| json!({"ok": false, "error": "序列化健康状态失败"})))
}

async fn list_rooms(State(state): State<Arc<AppState>>) -> Json<Value> {
    let rooms = state.rooms_view().await;
    let platforms: Vec<Value> = Platform::all()
        .iter()
        .map(|p| json!({"id": p.as_str(), "label": p.display_name()}))
        .collect();
    Json(json!({"ok": true, "rooms": rooms, "platforms": platforms, "state_revision": state.state_revision.load(std::sync::atomic::Ordering::Relaxed)}))
}

async fn add_rooms(State(state): State<Arc<AppState>>, payload: Result<Json<Value>, JsonRejection>) -> Response {
    let body = match parse_json(payload) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut urls: Vec<String> = Vec::new();
    if let Some(arr) = body.get("urls").and_then(|v| v.as_array()) {
        for v in arr {
            if let Some(s) = v.as_str() {
                urls.push(s.to_string());
            }
        }
    } else if let Some(s) = body.get("url").and_then(|v| v.as_str()) {
        urls.push(s.to_string());
    } else if let Some(s) = body.get("urls").and_then(|v| v.as_str()) {
        // Allow newline/comma/space separated batch in a single string as a convenience.
        for part in s.split(|c: char| c == '\n' || c == '\r' || c == ',' || c == ' ' || c == '\t') {
            if !part.trim().is_empty() {
                urls.push(part.trim().to_string());
            }
        }
    }
    if urls.is_empty() {
        return bad_request("请至少输入一个直播间链接");
    }
    let quality: Quality = match body.get("quality") {
        Some(v) if !v.is_null() => match serde_json::from_value(v.clone()) {
            Ok(q) => q,
            Err(_) => return bad_request("画质参数无效"),
        },
        _ => state.settings.read().await.default_quality,
    };
    let alias = body.get("alias").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let auto_record = body.get("auto_record").and_then(|v| v.as_bool()).unwrap_or(true);
    let record_mode: RecordMode = match body.get("record_mode") {
        Some(v) if !v.is_null() => match serde_json::from_value(v.clone()) {
            Ok(m) => m,
            Err(_) => return bad_request("录制方式无效，只能是 local 或 remote"),
        },
        _ => RecordMode::Local,
    };
    match state.add_rooms(urls, quality, alias, auto_record, record_mode).await {
        Ok((added, errors)) => {
            if added.is_empty() && !errors.is_empty() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"ok": false, "error": errors.first().map(|e| e.error.clone()).unwrap_or_else(|| "未能添加直播间".into()), "code": "add_failed", "errors": errors})),
                )
                    .into_response();
            }
            let rooms = state.rooms_view().await;
            Json(json!({"ok": true, "added": added, "errors": errors, "rooms": rooms})).into_response()
        }
        Err(e) => bad_request(e),
    }
}

async fn update_room(State(state): State<Arc<AppState>>, Path(id): Path<u64>, payload: Result<Json<RoomPatch>, JsonRejection>) -> Response {
    let patch = match parse_json(payload) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match state.update_room(id, patch).await {
        Ok(room) => Json(json!({"ok": true, "room": room})).into_response(),
        Err(e) => {
            if e.contains("不存在") {
                api_error(StatusCode::NOT_FOUND, "not_found", e)
            } else {
                bad_request(e)
            }
        }
    }
}

async fn delete_room(State(state): State<Arc<AppState>>, Path(id): Path<u64>) -> Response {
    match state.delete_room(id).await {
        Ok(()) => Json(json!({"ok": true, "removed": true})).into_response(),
        Err(e) => api_error(StatusCode::NOT_FOUND, "not_found", e),
    }
}

async fn room_action(State(state): State<Arc<AppState>>, Path(id): Path<u64>, payload: Result<Json<Value>, JsonRejection>) -> Response {
    let body = match parse_json(payload) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let action = body.get("action").and_then(|v| v.as_str()).unwrap_or("");
    match state.room_action(id, action).await {
        Ok(message) => Json(json!({"ok": true, "message": message})).into_response(),
        Err(e) => {
            if e.contains("不存在") {
                api_error(StatusCode::NOT_FOUND, "not_found", e)
            } else {
                bad_request(e)
            }
        }
    }
}

async fn engine_action(State(state): State<Arc<AppState>>, payload: Result<Json<Value>, JsonRejection>) -> Response {
    let body = match parse_json(payload) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let action = body.get("action").and_then(|v| v.as_str()).unwrap_or("");
    match state.engine_action(action).await {
        Ok((paused, message)) => Json(json!({"ok": true, "paused": paused, "message": message})).into_response(),
        Err(e) => bad_request(e),
    }
}

#[derive(Deserialize)]
struct RecordingsQuery {
    status: Option<String>,
    platform: Option<String>,
}

async fn list_recordings(State(state): State<Arc<AppState>>, Query(q): Query<RecordingsQuery>) -> Json<Value> {
    let recs = state.recordings_view(q.status.as_deref(), q.platform.as_deref()).await;
    Json(json!({"ok": true, "recordings": recs}))
}

async fn delete_recording(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.delete_recording(&id).await {
        Ok((removed, freed)) => Json(json!({"ok": true, "removed_files": removed, "freed_bytes": freed})).into_response(),
        Err(e) => {
            if e.contains("正在录制") {
                api_error(StatusCode::CONFLICT, "recording_active", e)
            } else if e.contains("不存在") {
                api_error(StatusCode::NOT_FOUND, "not_found", e)
            } else {
                api_error(StatusCode::INTERNAL_SERVER_ERROR, "delete_failed", e)
            }
        }
    }
}

async fn get_settings(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(serde_json::to_value(state.settings_view().await).unwrap_or_else(|_| json!({"ok": false, "error": "序列化设置失败"})))
}

async fn put_settings(State(state): State<Arc<AppState>>, payload: Result<Json<Value>, JsonRejection>) -> Response {
    let body = match parse_json(payload) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match state.update_settings(&body).await {
        Ok(view) => Json(serde_json::to_value(view).unwrap_or_else(|_| json!({"ok": true}))).into_response(),
        Err(e) => bad_request(e),
    }
}

fn gateway_uid(headers: &HeaderMap) -> Option<u64> {
    headers
        .get("x-trim-userid")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

async fn storage_view_json(state: &Arc<AppState>, uid: Option<u64>) -> Value {
    let active = state.active_recordings_dir().await;
    let default_dir = state.paths.recordings_dir.clone();
    let settings = state.settings.read().await.clone();
    let is_custom = settings.recording_dir.is_some();
    let active_raw = active.display().to_string();
    let default_raw = default_dir.display().to_string();
    let token_ok = openapi::token_available();
    let mut openapi_error: Option<String> = None;
    let mut authorized_folders: Vec<String> = Vec::new();
    let mut display_active = active_raw.clone();
    let mut display_default = default_raw.clone();
    if token_ok {
        let mut paths_to_convert = vec![active_raw.clone()];
        if default_raw != active_raw {
            paths_to_convert.push(default_raw.clone());
        }
        if let Ok(map) = openapi::convert_paths(&paths_to_convert, "zh-CN").await {
            if let Some(d) = map.get(&active_raw) {
                display_active = d.clone();
            }
            if let Some(d) = map.get(&default_raw) {
                display_default = d.clone();
            }
        }
        match uid {
            Some(uid) => match openapi::get_user_accessible_folders(uid).await {
                Ok(paths) => authorized_folders = paths,
                Err(e) => openapi_error = Some(e),
            },
            None => openapi_error = Some("当前请求没有网关用户身份，无法查询该用户的目录授权。".into()),
        }
    } else if !state.paths.dev_bypass_auth {
        openapi_error = Some("飞牛开放 API 令牌不可用（TRIM_API_TOKEN 未注入）。请确认应用已安装并重新启动。".into());
    }
    json!({
        "ok": true,
        "recording_dir": active_raw,
        "recording_dir_display": display_active,
        "default_dir": default_raw,
        "default_dir_display": display_default,
        "is_custom": is_custom,
        "authorized_folders": authorized_folders,
        "openapi_available": token_ok,
        "openapi_error": openapi_error,
    })
}

async fn storage_info(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Json<Value> {
    Json(storage_view_json(&state, gateway_uid(&headers)).await)
}

async fn set_recording_dir(State(state): State<Arc<AppState>>, headers: HeaderMap, payload: Result<Json<Value>, JsonRejection>) -> Response {
    let body = match parse_json(payload) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(path) = body.get("path").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) else {
        return bad_request("缺少要设置的录像目录 path");
    };
    let uid = match gateway_uid(&headers) {
        Some(u) => u,
        None => return api_error(StatusCode::BAD_REQUEST, "user_required", "选择录像目录需要在飞牛桌面或飞牛 App 的登录环境中进行"),
    };
    match state.set_custom_recording_dir(uid, path).await {
        Ok(_root) => {
            let mut v = storage_view_json(&state, Some(uid)).await;
            if let Some(obj) = v.as_object_mut() {
                obj.insert("message".into(), json!("录像目录已更新；仅影响之后的新录制，历史录像仍保留在原目录。"));
            }
            Json(v).into_response()
        }
        Err(e) => {
            if e.contains("正在进行的录制") {
                api_error(StatusCode::CONFLICT, "recording_active", e)
            } else {
                api_error(StatusCode::BAD_REQUEST, "recording_dir_rejected", e)
            }
        }
    }
}

async fn reset_recording_dir(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    match state.reset_recording_dir().await {
        Ok(_) => {
            let mut v = storage_view_json(&state, gateway_uid(&headers)).await;
            if let Some(obj) = v.as_object_mut() {
                obj.insert("message".into(), json!("已恢复默认共享录像目录。"));
            }
            Json(v).into_response()
        }
        Err(e) => {
            if e.contains("正在进行的录制") {
                api_error(StatusCode::CONFLICT, "recording_active", e)
            } else {
                api_error(StatusCode::INTERNAL_SERVER_ERROR, "reset_failed", e)
            }
        }
    }
}

async fn proxy_test(State(state): State<Arc<AppState>>) -> Response {
    match crate::proxy_test::run(&state).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, "proxy_test_unavailable", e),
    }
}

async fn clear_covers(State(state): State<Arc<AppState>>) -> Response {
    match crate::covers::clear_cache(&state).await {
        Ok((removed, freed_bytes)) => {
            let info = crate::covers::cache_info(&state.paths);
            Json(json!({
                "ok": true,
                "removed": removed,
                "freed_bytes": freed_bytes,
                "cover_cache": info,
                "message": format!("已清除 {} 个本地封面缓存文件", removed),
            }))
            .into_response()
        }
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, "cover_cache_clear_failed", e),
    }
}

async fn cover_image(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let Ok(room_id) = id.parse::<u64>() else {
        return api_error(StatusCode::NOT_FOUND, "cover_not_found", "封面不存在");
    };
    let path = crate::covers::room_cover_path(&state.paths, room_id);
    match fs::read(&path) {
        Ok(bytes) if !bytes.is_empty() => {
            let mut resp = Response::new(Body::from(bytes));
            resp.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
            resp.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            resp
        }
        _ => api_error(StatusCode::NOT_FOUND, "cover_not_found", "该直播间暂未缓存本地封面"),
    }
}

async fn translate_test(State(state): State<Arc<AppState>>, payload: Result<Json<Value>, JsonRejection>) -> Response {
    let body = match parse_json(payload) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let sample = body.get("text").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
    match crate::translate::test_service(&state, sample).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, "translate_failed", e),
    }
}

#[derive(Deserialize)]
struct LogsQuery {
    file: Option<String>,
    room_id: Option<u64>,
    lines: Option<usize>,
}

async fn logs(State(state): State<Arc<AppState>>, Query(q): Query<LogsQuery>) -> Response {
    let max_lines = q.lines.unwrap_or(200).clamp(1, 2000);
    let file = q.file.unwrap_or_else(|| "app".to_string());
    let (label, path) = match file.as_str() {
        "room" => {
            let Some(room_id) = q.room_id else {
                return bad_request("查看房间日志需要 room_id");
            };
            ("room".to_string(), state.paths.room_log(room_id))
        }
        "app" | "engine" | "" => ("app".to_string(), state.paths.app_log()),
        "translation" | "ai_translate" => ("translation".to_string(), state.paths.logs_dir.join("translation.log")),
        _ => return bad_request("不支持的日志类型，仅支持 app、room 或 translation"),
    };
    let (lines, truncated) = crate::log_utils::tail_text(&path, max_lines, crate::log_utils::MAX_LOG_READ_BYTES);
    let age = std::fs::metadata(&path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Json(json!({"ok": true, "file": label, "lines": lines, "age_s": age, "truncated": truncated})).into_response()
}

fn app_log_kind(name: &str) -> (&'static str, bool) {
    let (base, archive) = match name.rsplit_once('.') {
        Some((b, suffix)) if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) => (b, true),
        _ => (name, false),
    };
    let group = if base == "app.log" { "app" }
        else if base == "translation.log" { "translation" }
        else if base == "remote.log" || (base.starts_with("components-") && base.ends_with(".log")) { "remote" }
        else if base.starts_with("hysteria-") && base.ends_with(".log") { "tunnel" }
        else if base == "launcher.log" { "launcher" }
        else if base.starts_with("room-") && base.ends_with(".log") { "rooms" }
        else if base == "remote_audit.jsonl" { "audit" }
        else if base.ends_with(".log") || base.ends_with(".jsonl") { "other" }
        else { "ignore" };
    (group, archive)
}

fn collect_app_log_files(state: &AppState) -> Vec<(String, &'static str, bool, PathBuf, u64, u64)> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(&state.paths.logs_dir) {
        for e in rd.flatten() {
            let Ok(meta) = e.metadata() else { continue };
            if !meta.is_file() { continue; }
            let name = e.file_name().to_string_lossy().to_string();
            let (group, archive) = app_log_kind(&name);
            if group == "ignore" { continue; }
            let modified = meta.modified().ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
            out.push((name, group, archive, e.path(), meta.len(), modified));
        }
    }
    // Remote operation audit lives in remote/remote_audit.jsonl, outside logs/.
    let audit = state.remote.store.audit_path();
    let parent = audit.parent();
    let base = audit.file_name().and_then(|s| s.to_str()).unwrap_or("remote_audit.jsonl");
    if let Some(parent) = parent {
        if let Ok(rd) = fs::read_dir(parent) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                let archive = name.strip_prefix(base).map(|s| s.starts_with('.') && s[1..].chars().all(|c| c.is_ascii_digit()) && s.len() > 1).unwrap_or(false);
                if name != base && !archive { continue; }
                let Ok(meta) = e.metadata() else { continue };
                if !meta.is_file() { continue; }
                let modified = meta.modified().ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
                out.push((name, "audit", archive, e.path(), meta.len(), modified));
            }
        }
    }
    out.sort_by(|a, b| a.1.cmp(b.1).then(a.2.cmp(&b.2)).then(a.0.cmp(&b.0)));
    out
}

fn app_log_stats_value(state: &AppState) -> Value {
    let settings = state.store.load_settings();
    let policy = crate::log_utils::AppLogPolicy::from_settings(&settings);
    let entries = collect_app_log_files(state);
    let groups = [
        ("app", "应用运行日志"), ("rooms", "直播间业务日志"), ("translation", "标题翻译日志"),
        ("remote", "远程调度与组件更新日志"), ("tunnel", "本机远程隧道日志"), ("audit", "远程操作审计"),
        ("launcher", "启动器日志"), ("other", "其他日志"),
    ];
    let mut arr = Vec::new();
    for (id, label) in groups {
        let files: Vec<Value> = entries.iter().filter(|e| e.1 == id).map(|e| json!({
            "name":e.0,"size":e.4,"modified_at":e.5,"current":!e.2,"archive":e.2
        })).collect();
        let total: u64 = entries.iter().filter(|e| e.1 == id).map(|e| e.4).sum();
        let active: u64 = entries.iter().filter(|e| e.1 == id && !e.2).map(|e| e.4).sum();
        let last = entries.iter().filter(|e| e.1 == id).map(|e| e.5).max().unwrap_or(0);
        let bases: std::collections::HashSet<String> = entries.iter().filter(|e| e.1 == id).map(|e| {
            match e.0.rsplit_once('.') {
                Some((b, suffix)) if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) => b.to_string(),
                _ => e.0.clone(),
            }
        }).collect();
        arr.push(json!({"id":id,"label":label,"file_count":files.len(),"total_bytes":total,"active_bytes":active,
            "last_modified":last,"files":files,"logical_files":bases.len()}));
    }
    let total_bytes: u64 = entries.iter().map(|e| e.4).sum();
    json!({"ok":true,"groups":arr,"total_bytes":total_bytes,"file_count":entries.len(),
        "policy":{"mode":policy.mode,"max_bytes":policy.max_bytes,"max_bytes_mb":settings.log_max_bytes_mb,
            "max_days":settings.log_max_days,"max_files_total":policy.max_files_total,
            "description":"同一类日志最多保留的文件槽位数，含正在写入的文件；保留历史文件数标题沿用旧名称"}})
}

async fn logs_stats(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(app_log_stats_value(&state))
}

#[derive(Deserialize, Default)]
struct LogClearBody { group: Option<String> }

async fn logs_clear(State(state): State<Arc<AppState>>, Json(body): Json<LogClearBody>) -> Response {
    let group = body.group.unwrap_or_default();
    let valid = ["app", "rooms", "translation", "remote", "tunnel", "audit", "launcher", "other"];
    if group != "all" && !valid.contains(&group.as_str()) { return bad_request("不支持清理该日志类型"); }
    let entries = collect_app_log_files(&state);
    let mut removed_files = 0u64;
    let mut cleared_active = 0u64;
    let mut freed_bytes = 0u64;
    for (name, kind, archive, path, size, _) in entries {
        if group != "all" && kind != group { continue; }
        if archive {
            if fs::remove_file(&path).is_ok() { removed_files += 1; freed_bytes += size; }
        } else if fs::OpenOptions::new().write(true).open(&path).and_then(|f| f.set_len(0)).is_ok() {
            cleared_active += 1;
            freed_bytes += size;
            let _ = name;
        }
    }
    if group == "audit" || group == "all" {
        state.remote.append_local_audit(json!({"event":"manual_log_clear","ts":chrono::Utc::now().timestamp(),"group":group,"freed_bytes":freed_bytes}));
    }
    if group == "app" || group == "all" {
        tracing::info!(target: "liverecsync", group = %group, freed_bytes, "管理员手动清理了本机日志");
    }
    let message = format!("清理完成：删除 {removed_files} 个旧文件，清空 {cleared_active} 个当前日志文件，释放 {freed_bytes} 字节");
    Json(json!({"ok":true,"message":message,"removed_files":removed_files,"cleared_active":cleared_active,"freed_bytes":freed_bytes,"stats":app_log_stats_value(&state)})).into_response()
}

#[derive(Deserialize, Default)]
struct LogSaveBody { group: Option<String> }

static SAVE_LOCAL_LOGS_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

async fn logs_save(State(state): State<Arc<AppState>>, Json(body): Json<LogSaveBody>) -> Response {
    let group = body.group.unwrap_or_default();
    let labels = [("app","应用运行日志"),("rooms","直播间业务日志"),("translation","标题翻译日志"),("remote","远程调度与组件日志"),("tunnel","本机远程隧道日志"),("audit","远程操作审计"),("launcher","启动器日志"),("other","其他日志")];
    if group != "all" && !labels.iter().any(|(id,_)| *id == group) { return bad_request("不支持的日志保存类型"); }
    let save_lock = SAVE_LOCAL_LOGS_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
    let _save_guard = match save_lock.try_lock() {
        Ok(g) => g,
        Err(_) => return (StatusCode::CONFLICT, Json(json!({"ok":false,"error":"已有本机日志保存任务正在进行，请等待完成后再试","code":"save_busy"}))).into_response(),
    };
    let selected: Vec<_> = collect_app_log_files(&state).into_iter().filter(|e| group == "all" || e.1 == group).collect();
    let planned_bytes: u64 = selected.iter().map(|e| e.4).sum();
    let root = state.active_recordings_dir().await; let dir = root.join("Logs");
    if let Err(e) = fs::create_dir_all(&dir) { return bad_request(format!("创建 Logs 目录失败：{e}")); }
    const DISK_MARGIN: u64 = 64 * 1024 * 1024;
    let space_dir = dir.clone();
    let available = match tokio::task::spawn_blocking(move || fs2::available_space(&space_dir)).await {
        Ok(Ok(v)) => v,
        _ => return bad_request("无法读取 Logs 目录剩余空间，已取消保存以保护磁盘"),
    };
    if available < planned_bytes.saturating_add(DISK_MARGIN) {
        return bad_request(format!("Logs 所在磁盘余量不足：需要至少为本次日志包和 64 MiB 安全余量留出空间（当前可用 {:.2} GiB）", available as f64 / 1024.0 / 1024.0 / 1024.0));
    }
    let now = chrono::Local::now();
    let label = labels.iter().find(|(id,_)| *id == group).map(|(_,l)| *l).unwrap_or("全部本机日志");
    let stamp = now.format("%Y%m%d-%H%M%S").to_string();
    let base = format!("App_本机_{label}_{stamp}");
    let target = crate::zip_util::unique_archive_path(&dir, &base);
    let tmp = dir.join(format!(".AppLogs-{}.part", uuid::Uuid::new_v4().simple()));
    let journal_dir = state.remote.store.root.join("task-journal");
    let created_at = now.to_rfc3339();
    let display_time = now.format("%Y-%m-%d %H:%M:%S").to_string();
    let group_build = group.clone();
    let label_build = label.to_string();
    let tmp_build = tmp.clone();
    let target_build = target.clone();
    let built = tokio::task::spawn_blocking(move || -> Result<(PathBuf, u64, usize), String> {
        let build = || -> Result<(u64, usize), String> {
            let file = fs::File::create(&tmp_build).map_err(|e| format!("创建日志归档临时文件失败：{e}"))?;
            let mut zw = crate::zip_util::ZipWriter::new(file);
            let mut meta = Vec::new();
            let mut original_total = 0u64;
            for (name, kind, archive, path, _size, modified) in selected {
                if !path.is_file() { continue; }
                let rel = format!("{kind}/{name}");
                let (orig, included) = zw.add_redacted_file(&rel, &path)?;
                original_total = original_total.saturating_add(orig);
                meta.push(json!({"path":rel,"size":orig,"included_bytes":included,"modified_at":modified,"archive":archive}));
            }
            if group_build == "all" {
                if let Ok(rd) = fs::read_dir(&journal_dir) {
                    let mut events: Vec<(String, PathBuf)> = rd.flatten().filter_map(|e| {
                        let name = e.file_name().to_string_lossy().to_string();
                        if !name.ends_with(".jsonl") || name.contains('/') || name.contains('\\') { return None; }
                        let p = e.path();
                        if !p.is_file() { return None; }
                        Some((name, p))
                    }).collect();
                    events.sort_by(|a, b| a.0.cmp(&b.0));
                    for (name, path) in events {
                        let rel = format!("events/{name}");
                        let (orig, included) = zw.add_redacted_file(&rel, &path)?;
                        original_total = original_total.saturating_add(orig);
                        meta.push(json!({"path":rel,"size":orig,"included_bytes":included}));
                    }
                }
            }
            let manifest = json!({"format":"liverecsync-log-archive-v1","source":"App","app_version":APP_VERSION,"group":group_build,"label":label_build,
                "created_at":created_at,"redacted":true,"streamed":true,"uncompressed_original_bytes":original_total,"files":meta});
            let txt = format!("Liverecsync App 本机日志保存包\n保存时间：{}\nApp {}\n类型：{}\n文件数：{}\n原始大小：{} 字节\n说明：导出时逐行再次脱敏，不包含配置、密钥、Cookie 或任意其他业务文件；ZIP 流式写入临时文件，完成后才原子改名，失败自动清理临时文件。\n", display_time, APP_VERSION, label_build, meta.len(), original_total);
            zw.add_entry("manifest.txt", txt.as_bytes())?;
            let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| format!("序列化日志清单失败：{e}"))?;
            zw.add_entry("manifest.json", &manifest_bytes)?;
            let file = zw.finish()?;
            file.sync_all().map_err(|e| format!("刷新日志归档失败：{e}"))?;
            drop(file);
            let bytes = fs::metadata(&tmp_build).map(|m| m.len()).unwrap_or(0);
            Ok((bytes, meta.len()))
        };
        match build() {
            Ok((bytes, files)) => {
                if let Err(e) = fs::rename(&tmp_build, &target_build) {
                    let _ = fs::remove_file(&tmp_build);
                    return Err(format!("完成日志归档失败：{e}"));
                }
                Ok((target_build, bytes, files))
            }
            Err(e) => { let _ = fs::remove_file(&tmp_build); Err(e) }
        }
    }).await;
    let (target, zip_bytes, _file_count) = match built {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return bad_request(e),
        Err(e) => { let _ = fs::remove_file(&tmp); return bad_request(format!("日志归档任务异常结束：{e}")); }
    };
    state.remote.append_local_audit(json!({"event":"logs_saved","actor":"user","timestamp":chrono::Utc::now().timestamp(),"source":"app","group":group,"file":target.display().to_string(),"bytes":zip_bytes}));
    Json(json!({"ok":true,"message":format!("已保存到 {}（{} 字节）",target.display(),zip_bytes),"path":target.display().to_string(),"bytes":zip_bytes})).into_response()
}

#[derive(Deserialize, Default)]
struct NotificationQuery {
    #[serde(default)]
    after_low: Option<u64>,
}

async fn notifications_list(State(state): State<Arc<AppState>>, Query(q): Query<NotificationQuery>) -> Json<Value> {
    state.notifications.reconcile_app(&state).await;
    Json(serde_json::to_value(state.notifications.snapshot(q.after_low)).unwrap_or_else(|_| json!({"ok":false,"error":"通知序列化失败"})))
}

async fn notifications_catalog() -> Json<Value> {
    Json(json!({
        "ok": true,
        "schema": crate::notifications::NOTIFICATION_SCHEMA,
        "policy_note": "优先级由通知模块按事件类型统一裁定；外部未登记组件的高优先级建议最多按中优先级处理。",
        "groups": crate::notifications::NotificationService::catalog(),
    }))
}

async fn app_time() -> Json<Value> {
    let local_now = chrono::Local::now();
    Json(json!({
        "ok": true,
        "now": chrono::Utc::now().timestamp(),
        "timezone_offset_minutes": local_now.offset().local_minus_utc() / 60,
        "timezone_name": local_now.format("%Z").to_string(),
    }))
}

async fn notifications_publish(State(state): State<Arc<AppState>>, payload: Result<Json<crate::notifications::PublishInput>, JsonRejection>) -> Response {
    let input = match parse_json(payload) { Ok(v) => v, Err(r) => return r };
    match state.notifications.publish(input) {
        Ok(outcome) => Json(serde_json::to_value(outcome).unwrap_or_default()).into_response(),
        Err(e) => bad_request(e),
    }
}

async fn notifications_read(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.notifications.mark_read(&id) {
        Ok(rec) => Json(json!({"ok":true,"notification":rec})).into_response(),
        Err(e) => bad_request(e),
    }
}

async fn notifications_acknowledge(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.notifications.acknowledge(&id) {
        Ok(rec) => Json(json!({"ok":true,"notification":rec})).into_response(),
        Err(e) => bad_request(e),
    }
}

async fn notifications_resolve_test(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let key = body.get("key").and_then(|v| v.as_str()).unwrap_or("");
    if !key.starts_with("test:") { return bad_request("只能处理测试通知"); }
    match state.notifications.resolve_test_by_key(key) {
        Ok(resolved) => Json(json!({"ok":true,"resolved":resolved})).into_response(),
        Err(e) => bad_request(e),
    }
}

async fn notifications_clear_test(State(state): State<Arc<AppState>>) -> Response {
    match state.notifications.clear_test() {
        Ok(removed) => Json(json!({"ok":true,"removed":removed,"message":format!("已清除 {removed} 条测试通知")})).into_response(),
        Err(e) => bad_request(e),
    }
}

// ---------------------------------------------------------------------------------------------
// First-run / upgrade guide state. The missing state file is the first-run marker.
// ---------------------------------------------------------------------------------------------

fn onboarding_result(result: Result<crate::onboarding::OnboardingView, crate::onboarding::OnboardingError>) -> Response {
    match result {
        Ok(view) => Json(json!({"ok": true, "onboarding": view})).into_response(),
        Err(e) => {
            let status = if matches!(e, crate::onboarding::OnboardingError::Io(_)) { StatusCode::INTERNAL_SERVER_ERROR } else { StatusCode::CONFLICT };
            api_error(status, e.code(), e.message())
        }
    }
}

async fn onboarding_state(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({"ok": true, "onboarding": state.onboarding.view()}))
}

/// Confirms the currently active recording directory. Custom selection is authorized through
/// `PUT /api/storage/recording-dir`; choosing the default shared directory is already active.
/// This endpoint verifies the directory exists and is writable before unlocking step 2.
async fn onboarding_confirm_directory(State(state): State<Arc<AppState>>) -> Response {
    let current = state.active_recordings_dir().await;
    if let Err(e) = fs::create_dir_all(&current) {
        return api_error(StatusCode::BAD_REQUEST, "directory_unavailable", format!("录像目录不可用：{e}"));
    }
    if !fs::metadata(&current).map(|m| m.is_dir()).unwrap_or(false) {
        return api_error(StatusCode::BAD_REQUEST, "directory_unavailable", "录像目录不存在或不是目录，请重新选择。");
    }
    let probe = current.join(format!(".lr-onboarding-write-check-{}", uuid::Uuid::new_v4().simple()));
    let writable = fs::OpenOptions::new().write(true).create_new(true).open(&probe).map(|f| {
        drop(f);
        let _ = fs::remove_file(&probe);
        true
    }).unwrap_or(false);
    if !writable {
        let _ = fs::remove_file(&probe);
        return api_error(StatusCode::BAD_REQUEST, "directory_unavailable", "录像目录不可写，请重新选择或检查目录授权。");
    }
    let is_custom = current != state.paths.recordings_dir;
    onboarding_result(state.onboarding.confirm_directory(&current.display().to_string(), is_custom))
}

async fn onboarding_step(State(state): State<Arc<AppState>>, payload: Result<Json<Value>, JsonRejection>) -> Response {
    let body = match parse_json(payload) { Ok(v) => v, Err(r) => return r };
    let Some(target) = body.get("to").and_then(|v| v.as_u64()).filter(|n| (1..=4).contains(n)) else { return bad_request("目标引导步骤无效"); };
    onboarding_result(state.onboarding.go_to(target as u8))
}

async fn onboarding_skip(State(state): State<Arc<AppState>>) -> Response {
    onboarding_result(state.onboarding.skip())
}

async fn onboarding_complete(State(state): State<Arc<AppState>>) -> Response {
    onboarding_result(state.onboarding.complete())
}

async fn onboarding_restart(State(state): State<Arc<AppState>>) -> Response {
    onboarding_result(state.onboarding.restart())
}

async fn ffmpeg_info(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({"ok": true, "ffmpeg": state.ffmpeg_health_snapshot()}))
}

async fn system_info(State(state): State<Arc<AppState>>) -> Json<Value> {
    let h = state.health().await;
    Json(json!({
        "ok": true,
        "version": APP_VERSION,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "uptime_s": h.uptime_s,
        "data_dir": h.engine.data_dir,
        "recordings_dir": h.engine.recordings_dir,
        "ffmpeg": h.engine.ffmpeg,
        "disk": h.disk,
    }))
}

// ---------------------------------------------------------------------------------------------
// Video library browsing and streaming
// ---------------------------------------------------------------------------------------------

#[derive(Deserialize)]
struct VideosQuery {
    path: Option<String>,
    /// Optional absolute root from a previously authorized directory (for old history playback).
    root: Option<String>,
}

fn normalize_relative(rel: &str) -> Result<Vec<String>, String> {
    if rel.contains('\0') || rel.contains('\\') {
        return Err("路径包含非法字符".into());
    }
    let mut parts = Vec::new();
    for part in rel.trim_matches('/').split('/') {
        if part.is_empty() {
            continue;
        }
        if part == "." || part == ".." {
            return Err("路径不允许包含相对跳转".into());
        }
        if part.starts_with('.') {
            return Err("不允许访问隐藏文件或临时目录".into());
        }
        if part.len() > 255 {
            return Err("路径片段过长".into());
        }
        parts.push(part.to_string());
    }
    Ok(parts)
}

fn media_type_for(ext: &str) -> &'static str {
    match ext {
        "mp4" | "m4v" => "video/mp4",
        "ts" => "video/mp2t",
        "flv" => "video/x-flv",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "aac" => "audio/aac",
        "mp3" => "audio/mpeg",
        _ => "application/octet-stream",
    }
}

fn is_playable_ext(ext: &str) -> bool {
    matches!(ext, "mp4" | "m4v" | "ts" | "flv" | "mkv" | "webm" | "mov" | "mp3" | "aac")
}

/// Resolve a relative path under the recordings root and guarantee it cannot escape via `..`,
/// absolute paths, or symlinks pointing outside the root.
fn resolve_under_root(root: &FsPath, rel: &str) -> Result<(PathBuf, Vec<String>), (StatusCode, String)> {
    let parts = normalize_relative(rel).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let canonical_root = fs::canonicalize(root).map_err(|_| (StatusCode::NOT_FOUND, "录像目录不存在".to_string()))?;
    let mut target = canonical_root.clone();
    for p in &parts {
        target.push(p);
    }
    let resolved = fs::canonicalize(&target).map_err(|_| (StatusCode::NOT_FOUND, "文件或目录不存在".to_string()))?;
    if !resolved.starts_with(&canonical_root) {
        return Err((StatusCode::FORBIDDEN, "路径超出录像目录范围".to_string()));
    }
    Ok((resolved, parts))
}

/// Resolve the requested recording root (active root by default, or an allow-listed historical root)
/// and enforce the current user's read permission for user-authorized custom directories.
async fn resolve_storage_root(state: &Arc<AppState>, headers: &HeaderMap, root_param: Option<&str>) -> Result<PathBuf, Response> {
    let active = state.active_recordings_dir().await;
    let requested = root_param.map(str::trim).filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or(active);
    let canonical = fs::canonicalize(&requested)
        .map_err(|_| api_error(StatusCode::NOT_FOUND, "recordings_dir_missing", "录像目录不存在或当前不可访问"))?;
    let allowed = state.allowed_recording_roots().await;
    if !allowed.contains(&canonical) {
        return Err(api_error(StatusCode::FORBIDDEN, "root_not_allowed", "该目录不是本应用已授权使用的录像目录"));
    }
    let default_canonical = fs::canonicalize(&state.paths.recordings_dir).unwrap_or_else(|_| state.paths.recordings_dir.clone());
    if !state.paths.dev_bypass_auth && canonical != default_canonical {
        let Some(uid) = gateway_uid(headers) else {
            return Err(api_error(StatusCode::UNAUTHORIZED, "unauthorized", "缺少飞牛登录身份"));
        };
        match openapi::check_user_acl(uid, &canonical.display().to_string()).await {
            Ok(acl) if acl.readable => {}
            Ok(_) => {
                return Err(api_error(StatusCode::FORBIDDEN, "acl_denied", "当前用户没有读取该自定义录像目录的权限，请重新选择目录并授权"));
            }
            Err(e) => {
                return Err(api_error(StatusCode::SERVICE_UNAVAILABLE, "acl_unavailable", format!("无法验证该录像目录的读取权限：{e}")));
            }
        }
    }
    Ok(canonical)
}

async fn videos(State(state): State<Arc<AppState>>, headers: HeaderMap, Query(q): Query<VideosQuery>) -> Response {
    let rel = q.path.unwrap_or_default();
    let root = match resolve_storage_root(&state, &headers, q.root.as_deref()).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let canonical_root = match fs::canonicalize(&root) {
        Ok(r) => r,
        Err(_) => return api_error(StatusCode::NOT_FOUND, "not_found", "录像目录不存在或不可访问"),
    };
    let (dir, parts) = match resolve_under_root(&root, &rel) {
        Ok(v) => v,
        Err((status, msg)) => return api_error(status, "invalid_path", msg),
    };
    let meta = match fs::metadata(&dir) {
        Ok(m) => m,
        Err(_) => return api_error(StatusCode::NOT_FOUND, "not_found", "目录不存在"),
    };
    if !meta.is_dir() {
        return api_error(StatusCode::BAD_REQUEST, "not_a_directory", "目标不是目录");
    }
    let rel_norm = parts.join("/");
    let display_path = if parts.is_empty() {
        canonical_root.display().to_string()
    } else {
        canonical_root.join(&rel_norm).display().to_string()
    };
    let parent: Option<String> = if parts.is_empty() {
        None
    } else {
        Some(parts[..parts.len() - 1].join("/"))
    };
    let mut entries: Vec<Value> = Vec::new();
    let read_dir = match fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, "read_failed", format!("读取目录失败：{e}")),
    };
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let full = entry.path();
        let meta = match fs::metadata(&full) {
            Ok(m) => m,
            Err(_) => continue,
        };
        // If a symlink resolves outside the root, hide it.
        if let Ok(canon) = fs::canonicalize(&full) {
            if !canon.starts_with(&canonical_root) {
                continue;
            }
        } else {
            continue;
        }
        let is_dir = meta.is_dir();
        let ext = if is_dir {
            String::new()
        } else {
            full.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase()
        };
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let entry_path = if rel_norm.is_empty() { name.clone() } else { format!("{rel_norm}/{name}") };
        entries.push(json!({
            "name": name,
            "path": entry_path,
            "is_dir": is_dir,
            "size": if is_dir { 0 } else { meta.len() },
            "modified": modified,
            "ext": ext,
            "playable": !is_dir && is_playable_ext(&ext),
        }));
    }
    entries.sort_by(|a, b| {
        let ad = a.get("is_dir").and_then(|v| v.as_bool()).unwrap_or(false);
        let bd = b.get("is_dir").and_then(|v| v.as_bool()).unwrap_or(false);
        bd.cmp(&ad).then_with(|| {
            let an = a.get("name").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
            let bn = b.get("name").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
            an.cmp(&bn)
        })
    });
    Json(json!({
        "ok": true,
        "root": canonical_root.display().to_string(),
        "path": rel_norm,
        "display_path": display_path,
        "parent": parent,
        "entries": entries,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct ContentQuery {
    path: Option<String>,
    download: Option<String>,
    root: Option<String>,
}

fn content_disposition(name: &str, download: bool) -> String {
    let ascii: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ' ') { c } else { '_' })
        .collect();
    let ascii = if ascii.trim().is_empty() { "recording".to_string() } else { ascii };
    let mut encoded = String::new();
    for b in name.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(*b, b'.' | b'_' | b'-') {
            encoded.push(*b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    let kind = if download { "attachment" } else { "inline" };
    format!("{kind}; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

fn range_not_satisfiable(len: u64) -> Response {
    let mut resp = api_error(StatusCode::RANGE_NOT_SATISFIABLE, "range_not_satisfiable", "请求的 Range 无效");
    resp.headers_mut().insert(CONTENT_RANGE, HeaderValue::from_str(&format!("bytes */{len}")).unwrap_or(HeaderValue::from_static("bytes */0")));
    resp
}

/// Parse a single `bytes=` range. Returns (start, end) inclusive.
fn parse_range(header: &str, len: u64) -> Result<(u64, u64), ()> {
    let spec = header.trim().strip_prefix("bytes=").ok_or(())?.trim();
    if spec.contains(',') || len == 0 {
        return Err(());
    }
    let (a, b) = spec.split_once('-').ok_or(())?;
    let (start, end) = if a.is_empty() {
        let suffix: u64 = b.parse().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        (len.saturating_sub(suffix), len - 1)
    } else {
        let start: u64 = a.parse().map_err(|_| ())?;
        let end = if b.is_empty() { len - 1 } else { b.parse::<u64>().map_err(|_| ())?.min(len - 1) };
        (start, end)
    };
    if start >= len || start > end {
        return Err(());
    }
    Ok((start, end))
}

async fn content(State(state): State<Arc<AppState>>, Query(q): Query<ContentQuery>, headers: HeaderMap) -> Response {
    let Some(rel) = q.path else {
        return bad_request("缺少 path 参数");
    };
    let root = match resolve_storage_root(&state, &headers, q.root.as_deref()).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let (file_path, _parts) = match resolve_under_root(&root, &rel) {
        Ok(v) => v,
        Err((status, msg)) => return api_error(status, "invalid_path", msg),
    };
    let meta = match tokio::fs::metadata(&file_path).await {
        Ok(m) => m,
        Err(_) => return api_error(StatusCode::NOT_FOUND, "not_found", "文件不存在"),
    };
    if !meta.is_file() {
        return api_error(StatusCode::BAD_REQUEST, "not_a_file", "目标不是文件");
    }
    let ext = file_path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if !is_playable_ext(&ext) {
        return api_error(StatusCode::FORBIDDEN, "forbidden_type", "仅允许访问录像媒体文件");
    }
    let len = meta.len();
    let download = matches!(q.download.as_deref(), Some("1") | Some("true"));
    let filename = file_path.file_name().and_then(|n| n.to_str()).unwrap_or("recording");
    let mime = if download { "application/octet-stream" } else { media_type_for(&ext) };

    let range_header = headers.get(RANGE).and_then(|v| v.to_str().ok()).map(|s| s.to_string());
    let (status, start, end) = if let Some(rh) = range_header {
        match parse_range(&rh, len) {
            Ok((s, e)) => (StatusCode::PARTIAL_CONTENT, s, e),
            Err(_) => return range_not_satisfiable(len),
        }
    } else {
        (StatusCode::OK, 0, len.saturating_sub(1))
    };
    let length = if len == 0 { 0 } else { end - start + 1 };
    let mut file = match tokio::fs::File::open(&file_path).await {
        Ok(f) => f,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, "open_failed", format!("打开文件失败：{e}")),
    };
    if start > 0 {
        if let Err(e) = file.seek(SeekFrom::Start(start)).await {
            return api_error(StatusCode::INTERNAL_SERVER_ERROR, "seek_failed", format!("定位文件失败：{e}"));
        }
    }
    let stream = ReaderStream::new(file.take(length));
    let body = Body::from_stream(stream);
    let mut builder = Response::builder().status(status);
    {
        let h = builder.headers_mut().expect("valid response builder");
        h.insert(CONTENT_TYPE, HeaderValue::from_static(mime));
        h.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        if let Ok(v) = HeaderValue::from_str(&length.to_string()) {
            h.insert(CONTENT_LENGTH, v);
        }
        if status == StatusCode::PARTIAL_CONTENT {
            if let Ok(v) = HeaderValue::from_str(&format!("bytes {start}-{end}/{len}")) {
                h.insert(CONTENT_RANGE, v);
            }
        }
        if download {
            if let Ok(v) = HeaderValue::from_str(&content_disposition(filename, true)) {
                h.insert(CONTENT_DISPOSITION, v);
            }
        }
        h.insert(CACHE_CONTROL, HeaderValue::from_static("private, max-age=0"));
    }
    builder.body(body).unwrap_or_else(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "response_failed", "构建响应失败"))
}

/// Router used by `main`: attaches unauthenticated `/healthz` and the rest.
pub fn app_router(state: Arc<AppState>) -> Router {
    build_router(state).route("/healthz", get(healthz))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths_reject_traversal_and_hidden() {
        assert_eq!(normalize_relative("").unwrap(), Vec::<String>::new());
        assert_eq!(normalize_relative("bilibili/主播/20261219").unwrap().len(), 3);
        assert!(normalize_relative("../etc").is_err());
        assert!(normalize_relative("a/../../b").is_err());
        assert!(normalize_relative(".work/abc").is_err());
        assert!(normalize_relative("/abs").unwrap().len() == 1); // leading slash trimmed, stays relative
        assert!(normalize_relative("a\\b").is_err());
        assert!(normalize_relative("a/\0b").is_err());
    }

    #[test]
    fn range_parsing() {
        assert_eq!(parse_range("bytes=0-99", 1000), Ok((0, 99)));
        assert_eq!(parse_range("bytes=500-", 1000), Ok((500, 999)));
        assert_eq!(parse_range("bytes=-100", 1000), Ok((900, 999)));
        assert_eq!(parse_range("bytes=900-2000", 1000), Ok((900, 999)));
        assert!(parse_range("bytes=1000-", 1000).is_err());
        assert!(parse_range("bytes=5-2", 1000).is_err());
        assert!(parse_range("items=0-1", 1000).is_err());
        assert!(parse_range("bytes=0-1,4-5", 1000).is_err());
        assert!(parse_range("bytes=-0", 1000).is_err());
        assert!(parse_range("bytes=0-1", 0).is_err());
    }

    #[test]
    fn content_disposition_is_header_safe() {
        let cd = content_disposition("主播_20261219 \"x\".mp4", true);
        assert!(cd.starts_with("attachment;"));
        assert!(!cd.contains('\n') && !cd.contains('\r'));
        assert!(cd.contains("filename*=UTF-8''"));
        assert!(cd.contains("%E4%B8%BB%E6%92%AD"));
    }
}
