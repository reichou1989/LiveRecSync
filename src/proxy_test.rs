//! Diagnostic for the per-platform request proxy.
//!
//! For each saved selected platform it tests one configured room through the *real* resolver:
//!   1. platform API metadata/stream-address resolution uses the saved platform-request proxy;
//!   2. if the room is live and a stream address is returned, the real supervised recorder pulls
//!      a few seconds directly from the CDN (never through the proxy) into a temp dir to verify
//!      that playback/recording is actually possible.
//!
//! It never keeps recordings, changes room/runtime state, or persists refreshed cookies.

use chrono::Utc;
use serde_json::{json, Value};
use std::sync::Arc;

use crate::engine::AppState;
use crate::models::{Platform, Room};
use crate::platform::ResolveError;
use crate::recorder::probe_stream;

fn base_result(platform: Platform) -> Value {
    json!({
        "platform": platform.as_str(),
        "label": platform.display_name(),
        "proxy_used": true,
        "status": "api_error",
        "success": false,
        "api_reachable": null,
        "live": null,
        "stream_resolved": false,
        "pull_ok": null,
        "room_id": null,
        "room_url": null,
        "room_name": null,
        "quality_label": null,
        "message": "",
        "detail": null,
        "error_code": null,
        "stream_via_proxy": false
    })
}

async fn test_platform(
    state: Arc<AppState>,
    platform: Platform,
    room: Option<Room>,
    stream_proxy_url: Option<String>,
) -> Value {
    let mut out = base_result(platform);
    let stream_via_proxy = stream_proxy_url.is_some();
    out["stream_via_proxy"] = json!(stream_via_proxy);
    let Some(room) = room else {
        out["status"] = json!("no_room");
        out["message"] = json!("未配置该平台的直播间，无法通过代理测试拉流。请先在「直播间」添加该平台房间后再测试。");
        return out;
    };
    let display_name = if !room.alias.trim().is_empty() { room.alias.clone() } else { room.anchor_name.clone() };
    out["room_id"] = json!(room.id);
    out["room_url"] = json!(room.input_url);
    out["room_name"] = json!(display_name);
    let ctx = state.resolve_context(platform, room.quality).await;
    let Some(resolver) = state.registry.get(platform) else {
        out["message"] = json!("平台适配器未注册");
        return out;
    };
    // Proxy diagnostics use the real resolver; share the global detection limit so a
    // user-triggered test cannot bypass the configured concurrency cap.
    let resolved = {
        let _detection_permit = state.acquire_detection_permit().await;
        resolver.resolve(&ctx, &room).await
    };
    match resolved {
        Ok(resolution) => {
            if !resolution.anchor_name.trim().is_empty() {
                out["room_name"] = json!(resolution.anchor_name);
            }
            out["api_reachable"] = json!(true);
            out["live"] = json!(resolution.live);
            if let Some(stream) = resolution.stream.as_ref() {
                out["quality_label"] = json!(stream.quality_label);
            }
            out["detail"] = json!(resolution.notice);
            if !resolution.live || resolution.stream.is_none() {
                let (status, message) = if resolution.live {
                    ("no_stream", "平台 API 经代理可达且显示开播，但没有解析到可用的流地址。")
                } else {
                    ("offline", "平台 API 经代理可达；测试直播间当前未开播，无法验证拉流。代理请求本身正常。")
                };
                out["status"] = json!(status);
                out["stream_resolved"] = json!(resolution.stream.is_some());
                out["message"] = json!(message);
                return out;
            }
            let stream = resolution.stream.clone().unwrap();
            out["stream_resolved"] = json!(true);
            match probe_stream(&state.paths, &stream, 3, stream_proxy_url.as_deref()).await {
                Ok(detail) => {
                    out["status"] = json!("pull_success");
                    out["success"] = json!(true);
                    out["pull_ok"] = json!(true);
                    out["message"] = json!(if stream_via_proxy {
                        "拉流成功：平台 API 与 FFmpeg 拉流均经已保存代理，平台解析并拉到有效媒体数据。"
                    } else {
                        "拉流成功：平台 API 经代理可达并解析到流地址，FFmpeg 直连 CDN 拉流验证通过。"
                    });
                    out["detail"] = json!(detail);
                }
                Err(detail) => {
                    out["status"] = json!("pull_failed");
                    out["pull_ok"] = json!(false);
                    out["message"] = json!(if stream_via_proxy {
                        "平台 API 可达且已解析到流地址，但 FFmpeg 经已保存代理拉流失败。流地址可能已过期、代理到 CDN 的线路暂时不可用，或直播刚结束。"
                    } else {
                        "平台 API 经代理可达且已解析到流地址，但 FFmpeg 直连 CDN 拉流失败。流地址可能已过期、CDN 暂时不可用，或直播刚结束。"
                    });
                    out["detail"] = json!(detail);
                }
            }
            out
        }
        Err(e) => {
            let (status, api_reachable, message) = match &e {
                ResolveError::Transport(_) => (
                    "transport_failed",
                    false,
                    format!("代理连接或网络请求失败：{e}"),
                ),
                ResolveError::SignerFailed(_) => (
                    "signer_failed",
                    false,
                    format!("平台签名计算失败，未能完成 API 验证：{e}"),
                ),
                ResolveError::AuthRequired(_) => (
                    "auth_required",
                    true,
                    format!("平台 API 经代理可达，但测试房间需要登录或有效 Cookie：{e}"),
                ),
                _ => (
                    "api_error",
                    true,
                    format!("平台 API 经代理已响应，但返回错误：{e}"),
                ),
            };
            out["status"] = json!(status);
            out["api_reachable"] = json!(api_reachable);
            out["message"] = json!(message);
            out["error_code"] = json!(e.code());
            out
        }
    }
}

pub async fn run(state: &Arc<AppState>) -> Result<Value, String> {
    let settings = state.settings.read().await.clone();
    let creds = state.credentials.read().await.clone();
    if creds.platform_proxy_url.as_deref().map(str::trim).filter(|s| !s.is_empty()).is_none() {
        return Err("尚未配置平台请求代理地址，请先填写代理地址并点击「保存修改」。".into());
    }
    if settings.platform_proxy_platforms.is_empty() {
        return Err("尚未勾选任何需要通过代理的平台，请先勾选并保存设置。".into());
    }
    let rooms = state.rooms.read().await.clone();
    let stream_proxy_url = if settings.platform_proxy_streams {
        creds.platform_proxy_url.clone().filter(|s| !s.trim().is_empty())
    } else {
        None
    };
    let mut jobs = Vec::new();
    for platform in settings.platform_proxy_platforms.iter().copied() {
        let room = rooms
            .iter()
            .filter(|r| r.platform == platform)
            .min_by_key(|r| (!r.enabled, r.id))
            .cloned();
        let state_clone = state.clone();
        let stream_proxy = stream_proxy_url.clone();
        jobs.push((
            platform,
            tokio::spawn(async move { test_platform(state_clone, platform, room, stream_proxy).await }),
        ));
    }
    let mut results: Vec<Value> = Vec::new();
    for (platform, job) in jobs {
        match job.await {
            Ok(result) => results.push(result),
            Err(_) => {
                let mut out = base_result(platform);
                out["message"] = json!("测试任务异常终止，请查看应用日志");
                results.push(out);
            }
        }
    }
    Ok(json!({
        "ok": true,
        "proxy_configured": true,
        "stream_via_proxy": stream_proxy_url.is_some(),
        "platforms": settings.platform_proxy_platforms.iter().map(|p| p.as_str()).collect::<Vec<_>>(),
        "tested_at": Utc::now().timestamp(),
        "results": results
    }))
}
