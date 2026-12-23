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
        .route("/ffmpeg", get(ffmpeg_info))
        .route("/system", get(system_info))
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
