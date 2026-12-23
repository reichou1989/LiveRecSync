use std::sync::Arc;
use std::time::Instant;

use chrono::Utc;
use serde_json::{json, Value};

use crate::engine::AppState;
use crate::logging::redact;
use crate::models::Settings;
use super::clean::RETRY_COOLDOWN_SECS;
use super::flow::{translate_detailed, translate_with_context};
use super::log::TranslationLogContext;

/// Translate text with saved provider settings and return (cleaned translation, elapsed ms).
pub async fn translate_text(state: &Arc<AppState>, text: &str) -> Result<(String, u64), String> {
    let detailed = translate_detailed(state, text).await?;
    Ok((detailed.translated, detailed.elapsed_ms))
}

/// UI/diagnostic test using saved settings, independent of the enable switch.
pub async fn test_service(state: &Arc<AppState>, sample: Option<&str>) -> Result<Value, String> {
    let settings = state.settings.read().await.clone();
    let text = sample
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Welcome to my live stream! Let's play games together tonight.");
    let original: String = text.chars().take(300).collect();
    let detailed = translate_with_context(
        state,
        &original,
        &TranslationLogContext {
            trigger: "测试翻译",
            room_id: None,
            anchor: None,
        },
    )
    .await?;
    Ok(json!({
        "ok": true,
        "original": original,
        "translated": detailed.translated,
        "model": settings.translate_model.trim(),
        "mode_requested": detailed.mode_requested,
        "mode_used": detailed.mode_used,
        "endpoint": detailed.endpoint,
        "compat_stage": detailed.stage,
        "elapsed_ms": detailed.elapsed_ms,
        "used_by_auto_translate": settings.translate_enabled,
    }))
}

pub fn active_for(settings: &Settings, platform: crate::models::Platform) -> bool {
    settings.translate_enabled && settings.translate_platforms.contains(&platform)
}

/// Title currently shown to users: translated only when translation is enabled for the platform
/// and the stored translation belongs to the current raw title.
pub fn display_title(settings: &Settings, room: &crate::models::Room) -> String {
    let raw = room.title.trim();
    if active_for(settings, room.platform)
        && !room.media.title_translated.trim().is_empty()
        && room.media.title_translated_source.trim() == raw
    {
        room.media.title_translated.trim().to_string()
    } else {
        room.title.clone()
    }
}

/// Worker hook: after raw title metadata is refreshed, schedule translation when enabled and
/// needed. Never blocks caller; failures keep the raw title and use a five-minute cooldown.
pub async fn translation_needed(state: &Arc<AppState>, room_id: u64) -> bool {
    let settings = state.settings.read().await.clone();
    if !settings.translate_enabled {
        return false;
    }
    let room = {
        let rooms = state.rooms.read().await;
        match rooms.iter().find(|r| r.id == room_id) {
            Some(r) => r.clone(),
            None => return false,
        }
    };
    if !active_for(&settings, room.platform) {
        return false;
    }
    let raw = room.title.trim().to_string();
    if raw.is_empty() {
        return false;
    }
    if room.media.title_translated_source == raw && !room.media.title_translated.trim().is_empty() {
        return false;
    }
    let now = Utc::now().timestamp();
    if room.media.title_translate_attempt_source == raw
        && !room.media.title_translate_error.trim().is_empty()
        && now.saturating_sub(room.media.title_translate_attempt_at) < RETRY_COOLDOWN_SECS
    {
        return false;
    }
    true
}

/// Worker hook: after raw title metadata is refreshed, schedule translation when enabled and
/// needed. Never blocks caller; failures keep the raw title and use a five-minute cooldown.
pub async fn maybe_schedule_translation(state: &Arc<AppState>, room_id: u64) {
    if !translation_needed(state, room_id).await {
        return;
    }
    let inserted = {
        let mut inflight = state.translations_in_progress.lock().unwrap_or_else(|e| e.into_inner());
        if inflight.contains(&room_id) {
            false
        } else {
            inflight.insert(room_id);
            true
        }
    };
    if !inserted {
        return;
    }
    let state_clone = state.clone();
    tokio::spawn(async move {
        loop {
            let wait_started = Instant::now();
            let permit = state_clone.translation_gate.clone().acquire_owned().await;
            let waited_ms = wait_started.elapsed().as_millis() as u64;
            tracing::debug!(room_id, waited_ms, "翻译请求已获得执行名额（全局串行）");
            let outcome = match permit {
                Ok(permit) => {
                    let result = translate_room_title(&state_clone, room_id).await;
                    drop(permit);
                    result
                }
                Err(_) => Ok(()),
            };
            if let Err(err) = outcome {
                tracing::warn!(room_id, error = %err, "直播间标题翻译失败，保留原文");
            }
            // If the title changed while waiting or in flight, loop once more for the latest
            // title instead of waiting for the next platform poll. On failure the cooldown
            // written by translate_room_title makes this return false.
            if !translation_needed(&state_clone, room_id).await {
                break;
            }
        }
        state_clone.translations_in_progress.lock().unwrap_or_else(|e| e.into_inner()).remove(&room_id);
    });
}

pub async fn translate_room_title(state: &Arc<AppState>, room_id: u64) -> Result<(), String> {
    let settings = state.settings.read().await.clone();
    let room = {
        let rooms = state.rooms.read().await;
        rooms.iter().find(|r| r.id == room_id).cloned().ok_or_else(|| "直播间已删除".to_string())?
    };
    if !active_for(&settings, room.platform) {
        return Ok(());
    }
    let raw = room.title.trim().to_string();
    if raw.is_empty() {
        return Ok(());
    }
    let now = Utc::now().timestamp();
    let log_ctx = TranslationLogContext {
        trigger: "自动翻译",
        room_id: Some(room_id),
        anchor: Some(room.anchor_name.clone()),
    };
    match translate_with_context(state, &raw, &log_ctx).await {
        Ok(outcome) => {
            let mut rooms = state.rooms.write().await;
            let Some(current) = rooms.iter_mut().find(|r| r.id == room_id) else { return Ok(()) };
            if current.title.trim() != raw {
                // The platform title changed while translating; drop stale output. The worker will
                // schedule the new title after its next metadata refresh.
                return Ok(());
            }
            current.media.title_translated = outcome.translated.clone();
            current.media.title_translated_source = raw.clone();
            current.media.title_translated_at = now;
            current.media.title_translate_attempt_source = raw.clone();
            current.media.title_translate_attempt_at = now;
            current.media.title_translate_error.clear();
            current.updated_at = now;
            drop(rooms);
            state.save_rooms().await;
            tracing::info!(
                room_id,
                platform = %room.platform,
                elapsed_ms = outcome.elapsed_ms,
                requested = %outcome.mode_requested,
                used = %outcome.mode_used,
                stage = outcome.stage,
                chars = outcome.translated.chars().count(),
                "直播间标题已翻译为中文"
            );
            Ok(())
        }
        Err(err) => {
            let mut rooms = state.rooms.write().await;
            if let Some(current) = rooms.iter_mut().find(|r| r.id == room_id) {
                if current.title.trim() == raw {
                    current.media.title_translate_attempt_source = raw.clone();
                    current.media.title_translate_attempt_at = now;
                    current.media.title_translate_error = err.chars().take(400).collect();
                }
            }
            drop(rooms);
            state.save_rooms().await;
            Err(err)
        }
    }
}
