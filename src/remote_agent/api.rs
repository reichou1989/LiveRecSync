//! Loopback-only HTTP API exposed by the remote Agent behind Hysteria 2.

use std::io::SeekFrom;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::header::{
    ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE,
};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use crate::remote::protocol::{
    AgentConfigAck, AgentConfigApply, AgentErrorBody, AgentHealth, AgentLogsView, AgentSimpleResponse,
    AgentTaskView, AgentTaskCreated, AgentTasksView, CreateTaskRequest, TASK_ID_HEADER,
};

use super::record::{AgentError, AgentState};

pub fn router(state: Arc<AgentState>) -> Router {
    let api = Router::new()
        .route("/v1/health", get(health))
        .route("/v1/system", get(system))
        .route("/v1/tasks", get(list_tasks).post(create_task))
        .route("/v1/tasks/{id}", get(get_task))
        .route("/v1/tasks/{id}/stop", post(stop_task))
        .route("/v1/tasks/{id}/destroy", post(destroy_task))
        .route("/v1/tasks/{id}/segments/{seq}", get(download_segment))
        .route("/v1/tasks/{id}/segments/{seq}/ack", post(ack_segment))
        .route("/v1/config/apply", post(apply_config))
        .route("/v1/config/commit", post(commit_config))
        .route("/v1/config/rollback", post(rollback_config))
        .route("/v1/service/restart-agent", post(restart_agent))
        .route("/v1/logs", get(logs))
        .route("/v1/stale-files", get(stale_files))
        .route("/v1/upgrade", post(upload_upgrade))
        .route("/v1/components/update", post(update_components))
        .route("/v1/components/status", get(component_status))
        .route("/v1/agent/self-update", post(agent_self_update))
        .layer(DefaultBodyLimit::max(300 * 1024 * 1024))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_token));
    Router::new().merge(api).with_state(state)
}

async fn require_token(State(state): State<Arc<AgentState>>, request: Request, next: Next) -> Response {
    let expected = state.config.read().await.agent_token.clone();
    let got = request
        .headers()
        .get(TASK_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if expected.is_empty() || !constant_time_eq(got.as_bytes(), expected.as_bytes()) {
        return err(StatusCode::UNAUTHORIZED, "unauthorized", "Agent 认证失败");
    }
    next.run(request).await
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn err(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    let body = AgentErrorBody { ok: false, error: message.into(), code: code.to_string() };
    (status, Json(body)).into_response()
}

fn agent_err(e: AgentError) -> Response {
    let status = StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    err(status, e.code, e.message)
}

async fn health(State(state): State<Arc<AgentState>>) -> Json<AgentHealth> {
    Json(state.health().await)
}

async fn system(State(state): State<Arc<AgentState>>) -> Json<serde_json::Value> {
    let h = state.health().await;
    Json(json!({"ok": true, "metrics": h.metrics, "active_tasks": h.active_tasks, "task_ids": h.task_ids}))
}

async fn list_tasks(State(state): State<Arc<AgentState>>) -> Json<AgentTasksView> {
    Json(state.list_tasks())
}

async fn get_task(
    State(state): State<Arc<AgentState>>,
    Path(id): Path<String>,
) -> Result<Json<AgentTaskView>, Response> {
    state.get_task(&id).map(Json).map_err(agent_err)
}

async fn create_task(
    State(state): State<Arc<AgentState>>,
    Json(req): Json<CreateTaskRequest>,
) -> Result<(StatusCode, Json<AgentTaskCreated>), Response> {
    state.create_task(req).await.map(|v| (StatusCode::CREATED, Json(v))).map_err(agent_err)
}

#[derive(Deserialize, Default)]
struct StopBody {
    #[serde(default)]
    reason: Option<String>,
}

async fn stop_task(
    State(state): State<Arc<AgentState>>,
    Path(id): Path<String>,
    body: Option<Json<StopBody>>,
) -> Result<Json<AgentSimpleResponse>, Response> {
    let reason = body
        .and_then(|Json(b)| b.reason)
        .unwrap_or_else(|| "stopped".into());
    let reason = match reason.as_str() {
        "stopped" | "engine_stop" | "room_disabled" | "room_deleted" | "host_delete" | "fallback" | "force" => reason,
        _ => "stopped".into(),
    };
    state.stop_task(&id, &reason).await.map(Json).map_err(agent_err)
}

async fn destroy_task(
    State(state): State<Arc<AgentState>>,
    Path(id): Path<String>,
) -> Result<Json<AgentSimpleResponse>, Response> {
    state.destroy_task(&id, "user_destroyed").await.map(Json).map_err(agent_err)
}

async fn stale_files(State(state): State<Arc<AgentState>>) -> Json<crate::remote::protocol::AgentStaleFilesView> {
    Json(state.stale_files_view())
}

async fn update_components(
    State(state): State<Arc<AgentState>>,
    Json(req): Json<crate::remote::protocol::AgentComponentUpdateRequest>,
) -> Result<Json<AgentSimpleResponse>, Response> {
    state.start_component_update(req).map(Json).map_err(agent_err)
}

async fn component_status(State(state): State<Arc<AgentState>>) -> Json<crate::remote::protocol::AgentComponentUpdateStatus> {
    Json(state.component_update_status())
}

async fn agent_self_update(
    State(state): State<Arc<AgentState>>,
    Json(req): Json<crate::remote::protocol::AgentSelfUpdateRequest>,
) -> Result<Json<AgentSimpleResponse>, Response> {
    state.start_agent_self_update(&req.url, &req.target_version).map(Json).map_err(agent_err)
}

async fn upload_upgrade(
    State(state): State<Arc<AgentState>>,
    body: Bytes,
) -> Result<Json<AgentSimpleResponse>, Response> {
    if body.len() < 1024 {
        return Err(err(StatusCode::BAD_REQUEST, "bad_request", "升级包为空或过小"));
    }
    let updates = state.paths.root.join("updates");
    tokio::fs::create_dir_all(&updates)
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, "io", format!("创建升级目录失败：{e}")))?;
    let archive = updates.join("upload.tar.gz");
    tokio::fs::write(&archive, &body)
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, "io", format!("保存升级包失败：{e}")))?;
    let listing = tokio::process::Command::new("tar")
        .args(["-tzf"])
        .arg(&archive)
        .output()
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, "tar", format!("检查升级包失败：{e}")))?;
    if !listing.status.success() {
        return Err(err(StatusCode::BAD_REQUEST, "bad_bundle", "升级包不是有效的 tar.gz"));
    }
    for line in String::from_utf8_lossy(&listing.stdout).lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('/') || trimmed.split('/').any(|p| p == "..") {
            return Err(err(StatusCode::BAD_REQUEST, "bad_bundle", "升级包包含非法路径"));
        }
    }
    let stage = updates.join("stage");
    let _ = tokio::fs::remove_dir_all(&stage).await;
    tokio::fs::create_dir_all(&stage)
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, "io", format!("创建升级暂存目录失败：{e}")))?;
    let extract = tokio::process::Command::new("tar")
        .args(["-xzf"])
        .arg(&archive)
        .arg("-C")
        .arg(&stage)
        .output()
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, "tar", format!("解压升级包失败：{e}")))?;
    if !extract.status.success() {
        return Err(err(StatusCode::BAD_REQUEST, "bad_bundle", "解压升级包失败"));
    }
    let script = stage.join("liverecsync").join("install.sh");
    if !script.is_file() {
        return Err(err(StatusCode::BAD_REQUEST, "bad_bundle", "升级包缺少 install.sh"));
    }
    let log = state.paths.logs.join("upgrade.log");
    let log_file = std::fs::OpenOptions::new().create(true).append(true).open(&log).ok();
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg("sleep 2; exec bash \"$1\" --upgrade")
        .arg("liverecsync-upgrade")
        .arg(&script)
        .stdin(std::process::Stdio::null());
    if let Some(f) = log_file {
        cmd.stdout(std::process::Stdio::from(f.try_clone().unwrap_or(f)));
    }
    cmd.spawn().map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, "upgrade", format!("启动升级脚本失败：{e}")))?;
    Ok(Json(AgentSimpleResponse::ok("升级包已校验并暂存，将在 2 秒后安装并热重启 Agent")))
}

async fn ack_segment(
    State(state): State<Arc<AgentState>>,
    Path((id, seq)): Path<(String, u32)>,
) -> Result<Json<AgentSimpleResponse>, Response> {
    state.ack_segment(&id, seq).await.map(Json).map_err(agent_err)
}

async fn download_segment(
    State(state): State<Arc<AgentState>>,
    Path((id, seq)): Path<(String, u32)>,
    headers: axum::http::HeaderMap,
) -> Response {
    let path = match state.segment_path(&id, seq) {
        Ok(p) => p,
        Err(e) => return agent_err(e),
    };
    let meta = match tokio::fs::metadata(&path).await {
        Ok(m) => m,
        Err(e) => return err(StatusCode::NOT_FOUND, "not_found", format!("读取分段失败：{e}")),
    };
    let total = meta.len();
    let mut start = 0u64;
    let mut end = total.saturating_sub(1);
    let mut partial = false;
    if let Some(raw) = headers.get(RANGE).and_then(|v| v.to_str().ok()) {
        if let Some(spec) = raw.strip_prefix("bytes=") {
            if let Some((s, e)) = spec.split_once('-') {
                if !s.is_empty() {
                    if let Ok(v) = s.parse::<u64>() {
                        start = v;
                    }
                }
                if !e.is_empty() {
                    if let Ok(v) = e.parse::<u64>() {
                        end = v.min(total.saturating_sub(1));
                    }
                }
                partial = true;
            }
        }
    }
    if total == 0 || start > end || start >= total {
        return Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(CONTENT_RANGE, format!("bytes */{total}"))
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response());
    }
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, "io", format!("打开分段失败：{e}")),
    };
    if start > 0 {
        if let Err(e) = file.seek(SeekFrom::Start(start)).await {
            return err(StatusCode::INTERNAL_SERVER_ERROR, "io", format!("定位分段失败：{e}"));
        }
    }
    let length = end - start + 1;
    let stream = ReaderStream::new(file.take(length));
    let mut builder = Response::builder()
        .status(if partial { StatusCode::PARTIAL_CONTENT } else { StatusCode::OK })
        .header(CONTENT_TYPE, "video/mp2t")
        .header(CONTENT_LENGTH, length.to_string())
        .header(ACCEPT_RANGES, "bytes")
        .header(
            CONTENT_DISPOSITION,
            format!("attachment; filename=\"seg_{seq:06}.ts\""),
        );
    if partial {
        builder = builder.header(CONTENT_RANGE, format!("bytes {start}-{end}/{total}"));
    }
    builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn apply_config(
    State(state): State<Arc<AgentState>>,
    Json(req): Json<AgentConfigApply>,
) -> Result<Json<AgentSimpleResponse>, Response> {
    state.apply_config(req).await.map(Json).map_err(agent_err)
}

#[derive(Deserialize)]
struct RevisionBody {
    revision: u64,
}

async fn commit_config(
    State(state): State<Arc<AgentState>>,
    Json(body): Json<RevisionBody>,
) -> Result<Json<AgentConfigAck>, Response> {
    state.commit_config(body.revision).await.map(Json).map_err(agent_err)
}

async fn rollback_config(
    State(state): State<Arc<AgentState>>,
    Json(body): Json<RevisionBody>,
) -> Result<Json<AgentSimpleResponse>, Response> {
    state.rollback_config(body.revision).await.map(Json).map_err(agent_err)
}

async fn restart_agent(State(state): State<Arc<AgentState>>) -> Json<AgentSimpleResponse> {
    state.restart_agent_requested();
    Json(AgentSimpleResponse::ok("Agent 即将重启"))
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

fn tail_file(path: &std::path::Path, limit: usize) -> Vec<String> {
    let Ok(raw) = std::fs::read_to_string(path) else { return Vec::new() };
    let all: Vec<String> = raw.lines().map(str::to_string).collect();
    let start = all.len().saturating_sub(limit);
    all[start..].to_vec()
}

async fn logs(
    State(state): State<Arc<AgentState>>,
    Query(q): Query<LogsQuery>,
) -> Json<AgentLogsView> {
    let limit = q.lines.unwrap_or(200).clamp(1, 2000);
    let source = q.source.unwrap_or_else(|| "agent".into());
    let logs_dir = &state.paths.logs;
    let task_file = |id: &str| logs_dir.join(format!("task-{id}.log"));
    let recent_task = || -> Option<std::path::PathBuf> {
        let mut files: Vec<(std::time::SystemTime, std::path::PathBuf)> = std::fs::read_dir(logs_dir)
            .ok()?
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                let name = p.file_name()?.to_string_lossy().to_string();
                if name.starts_with("task-") && name.ends_with(".log") {
                    let m = e.metadata().ok()?.modified().ok()?;
                    Some((m, p))
                } else {
                    None
                }
            })
            .collect();
        files.sort_by(|a, b| b.0.cmp(&a.0));
        files.into_iter().next().map(|(_, p)| p)
    };
    let mut out: Vec<String> = Vec::new();
    let mut push_labeled = |label: &str, path: &std::path::Path, n: usize| {
        for line in tail_file(path, n) {
            out.push(format!("[{label}] {line}"));
        }
    };
    match source.as_str() {
        "hysteria" => out = tail_file(&logs_dir.join("hysteria.log"), limit),
        "net" => out = tail_file(&logs_dir.join("net.log"), limit),
        "audit" => out = tail_file(&logs_dir.join("audit.log"), limit),
        "task" => {
            let path = q.task_id.as_deref().map(task_file).or_else(recent_task);
            if let Some(path) = path {
                out = tail_file(&path, limit);
            }
        }
        "all" => {
            let per = (limit / 5).max(20);
            push_labeled("agent", &state.paths.agent_log(), per);
            push_labeled("hysteria", &logs_dir.join("hysteria.log"), per);
            push_labeled("net", &logs_dir.join("net.log"), per);
            push_labeled("audit", &logs_dir.join("audit.log"), per);
            if let Some(path) = q.task_id.as_deref().map(task_file).or_else(recent_task) {
                push_labeled("task", &path, per);
            }
            let start = out.len().saturating_sub(limit);
            out = out[start..].to_vec();
        }
        _ => out = tail_file(&state.paths.agent_log(), limit),
    }
    Json(AgentLogsView { ok: true, lines: out })
}
