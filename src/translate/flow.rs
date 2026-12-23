use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::engine::AppState;
use crate::logging::redact;
use super::clean::clean_translation;
use super::log::{translation_log, TranslationLogContext};
use super::prompts::*;
use super::provider::*;
use super::residual::refine_korean_residuals;

pub async fn translate_first_pass(state: &Arc<AppState>, text: &str) -> Result<DetailedTranslation, String> {
    let settings = state.settings.read().await.clone();
    let credentials = state.credentials.read().await.clone();
    validate_settings(&settings)?;
    let original = text.trim();
    if original.is_empty() {
        return Err("待翻译文本为空".into());
    }
    let model = settings.translate_model.trim();
    if model.is_empty() {
        return Err("翻译模型名称为空".into());
    }
    let timeout_secs = settings.translate_timeout_secs.clamp(5, 300);
    let extra_headers = parse_extra_headers(&settings.translate_extra_headers)?;
    let api_key = credentials.translate_api_key.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let client = if settings.translate_use_proxy {
        state.http_platform_proxy.read().await.clone()
    } else {
        state.http_direct.read().await.clone()
    };
    let requested = normalize_mode(&settings.translate_api_mode);
    let modes_to_try: Vec<&'static str> = if requested == API_MODE_RESPONSES {
        vec![API_MODE_RESPONSES, API_MODE_CHAT]
    } else {
        vec![API_MODE_CHAT, API_MODE_RESPONSES]
    };
    let started = Instant::now();
    let mut last_error = String::from("翻译服务未返回可用结果".to_string());
    for (mode_index, mode) in modes_to_try.iter().enumerate() {
        let endpoint = normalize_endpoint(&settings.translate_base_url, mode)?;
        let full_payload = build_payload(mode, &settings, original, false, false)?;
        let minimal_payload = build_payload(mode, &settings, original, true, false)?;
        let mut queue: VecDeque<(&'static str, Value)> = VecDeque::new();
        if full_payload != minimal_payload {
            queue.push_back(("full", full_payload));
        }
        queue.push_back(("minimal", minimal_payload.clone()));
        let mut boost_queued = false;
        let mut endpoint_unavailable = false;
        let mut mode_last_error = String::new();
        while let Some((stage, payload)) = queue.pop_front() {
            let mut transient_attempt = 0u32;
            let response = loop {
                match execute_http(
                    &client,
                    &endpoint,
                    &payload,
                    &settings.translate_auth_mode,
                    api_key,
                    &extra_headers,
                    timeout_secs,
                )
                .await
                {
                    Ok(resp) => {
                        if is_transient_status(resp.status) && transient_attempt < 2 {
                            let delay = resp.retry_after_secs.unwrap_or((transient_attempt as u64 + 1) * 350).min(3);
                            tracing::debug!(mode = %mode_label(mode), status = resp.status, attempt = transient_attempt + 1, delay_secs = delay, "翻译服务暂时不可用，将重试");
                            tokio::time::sleep(Duration::from_secs(delay)).await;
                            transient_attempt += 1;
                            continue;
                        }
                        break Ok(resp);
                    }
                    Err(e) => break Err(e),
                }
            };
            let resp = match response {
                Ok(r) => r,
                Err(e) => {
                    mode_last_error = e;
                    break;
                }
            };
            if !(200..300).contains(&resp.status) {
                let err = format_http_error(resp.status, &resp.body, resp.retry_after_secs);
                tracing::debug!(mode = %mode_label(mode), stage, status = resp.status, "翻译请求返回非成功状态");
                if is_endpoint_unavailable(resp.status) {
                    endpoint_unavailable = true;
                    mode_last_error = err;
                    break;
                }
                mode_last_error = err;
                // Strict cloud models may reject temperature/max_tokens/extra parameters with
                // 400/415/422. The minimal payload is already queued after the full attempt.
                if (resp.status == 400 || resp.status == 415 || resp.status == 422) && queue.iter().any(|(s, _)| *s == "minimal") {
                    continue;
                }
                break;
            }
            let extracted = match parse_response_body(mode, &resp.content_type, &resp.body) {
                Ok(ext) => ext,
                Err(err) => {
                    mode_last_error = err;
                    if queue.iter().any(|(s, _)| *s == "minimal") {
                        continue;
                    }
                    break;
                }
            };
            tracing::debug!(
                mode = %mode_label(mode),
                stage,
                http_status = resp.status,
                finish_reason = ?extracted.finish_reason,
                had_reasoning = extracted.had_reasoning,
                raw_chars = extracted.text.chars().count(),
                "翻译响应解析完成"
            );
            if let Some(refusal) = extracted.refusal.as_deref().filter(|r| !r.trim().is_empty()) {
                last_error = format!("模型拒绝翻译：{}", redact(refusal).chars().take(180).collect::<String>());
                mode_last_error = last_error.clone();
                break;
            }
            if extracted.text.trim().is_empty() {
                let msg = empty_extraction_message(&extracted);
                if (extracted.had_reasoning || matches!(extracted.finish_reason.as_deref(), Some("length") | Some("max_output_tokens"))) && !boost_queued {
                    if let Ok(boosted) = build_payload(mode, &settings, original, true, true) {
                        boost_queued = true;
                        tracing::debug!(mode = %mode_label(mode), "模型疑似推理/截断导致空正文，追加一次更大输出预算的兼容重试");
                        queue.push_front(("boost", boosted));
                    }
                }
                mode_last_error = msg;
                continue;
            }
            match clean_translation(&extracted.text, original) {
                Ok(translated) => {
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    tracing::debug!(
                        requested = mode_label(requested),
                        used = mode_label(mode),
                        stage,
                        raw_chars = extracted.text.chars().count(),
                        clean_chars = translated.chars().count(),
                        elapsed_ms,
                        "翻译调用成功"
                    );
                    return Ok(DetailedTranslation {
                        translated,
                        elapsed_ms,
                        mode_requested: requested,
                        mode_used: mode,
                        endpoint,
                        stage,
                    });
                }
                Err(err) => {
                    mode_last_error = err;
                    // If the full payload returned junk, the minimal payload may behave better.
                    continue;
                }
            }
        }
        last_error = if mode_last_error.is_empty() { last_error } else { mode_last_error };
        if endpoint_unavailable && mode_index + 1 < modes_to_try.len() {
            tracing::debug!(from = %mode_label(mode), to = %mode_label(modes_to_try[mode_index + 1]), "翻译端点不可用，自动切换兼容协议重试");
            continue;
        }
        return Err(last_error);
    }
    Err(last_error)
}

/// Auxiliary completion for short residual/polish prompts. Uses the same configured provider,
/// model, protocol and compatibility fallback, with a hard per-call timeout so a stuck helper
/// request cannot block the serial translation queue indefinitely.
pub async fn complete_custom(
    state: &Arc<AppState>,
    system_prompt: &str,
    user_text: &str,
    timeout_secs: u64,
) -> Result<String, String> {
    let settings = state.settings.read().await.clone();
    let credentials = state.credentials.read().await.clone();
    validate_settings(&settings)?;
    let timeout_secs = timeout_secs.clamp(5, 300);
    let extra_headers = parse_extra_headers(&settings.translate_extra_headers)?;
    let api_key = credentials.translate_api_key.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let client = if settings.translate_use_proxy {
        state.http_platform_proxy.read().await.clone()
    } else {
        state.http_direct.read().await.clone()
    };
    let requested = normalize_mode(&settings.translate_api_mode);
    let modes_to_try: Vec<&'static str> = if requested == API_MODE_RESPONSES {
        vec![API_MODE_RESPONSES, API_MODE_CHAT]
    } else {
        vec![API_MODE_CHAT, API_MODE_RESPONSES]
    };
    let mut last_error = String::from("辅助翻译未返回可用结果");
    for (mode_index, mode) in modes_to_try.iter().enumerate() {
        let endpoint = normalize_endpoint(&settings.translate_base_url, mode)?;
        let full_payload = build_payload_prompts(mode, &settings, system_prompt, user_text, false, false)?;
        let minimal_payload = build_payload_prompts(mode, &settings, system_prompt, user_text, true, false)?;
        let mut queue: VecDeque<(&'static str, Value)> = VecDeque::new();
        if full_payload != minimal_payload {
            queue.push_back(("full", full_payload));
        }
        queue.push_back(("minimal", minimal_payload));
        let mut mode_error = String::new();
        let mut endpoint_unavailable = false;
        while let Some((stage, payload)) = queue.pop_front() {
            let mut transient_attempt = 0u32;
            let response = loop {
                match execute_http(
                    &client,
                    &endpoint,
                    &payload,
                    &settings.translate_auth_mode,
                    api_key,
                    &extra_headers,
                    timeout_secs,
                )
                .await
                {
                    Ok(resp) => {
                        if is_transient_status(resp.status) && transient_attempt < 1 {
                            let delay = resp.retry_after_secs.unwrap_or(600).min(2);
                            tokio::time::sleep(Duration::from_secs(delay)).await;
                            transient_attempt += 1;
                            continue;
                        }
                        break Ok(resp);
                    }
                    Err(e) => break Err(e),
                }
            };
            let resp = match response {
                Ok(r) => r,
                Err(e) => {
                    mode_error = e;
                    break;
                }
            };
            if !(200..300).contains(&resp.status) {
                let err = format_http_error(resp.status, &resp.body, resp.retry_after_secs);
                mode_error = err;
                if is_endpoint_unavailable(resp.status) {
                    endpoint_unavailable = true;
                    break;
                }
                if matches!(resp.status, 400 | 415 | 422) && queue.iter().any(|(s, _)| *s == "minimal") {
                    continue;
                }
                break;
            }
            let extracted = match parse_response_body(mode, &resp.content_type, &resp.body) {
                Ok(ext) => ext,
                Err(err) => {
                    mode_error = err;
                    if queue.iter().any(|(s, _)| *s == "minimal") {
                        continue;
                    }
                    break;
                }
            };
            tracing::debug!(
                mode = %mode_label(mode),
                stage,
                http_status = resp.status,
                finish_reason = ?extracted.finish_reason,
                had_reasoning = extracted.had_reasoning,
                raw_chars = extracted.text.chars().count(),
                "辅助翻译响应解析完成"
            );
            if let Some(refusal) = extracted.refusal.as_deref().filter(|r| !r.trim().is_empty()) {
                mode_error = format!("模型拒绝辅助翻译：{}", redact(refusal).chars().take(180).collect::<String>());
                break;
            }
            if extracted.text.trim().is_empty() {
                mode_error = empty_extraction_message(&extracted);
                continue;
            }
            return Ok(extracted.text);
        }
        last_error = if mode_error.is_empty() { last_error } else { mode_error };
        if endpoint_unavailable && mode_index + 1 < modes_to_try.len() {
            continue;
        }
        return Err(last_error);
    }
    Err(last_error)
}

pub async fn translate_with_context(
    state: &Arc<AppState>,
    text: &str,
    ctx: &TranslationLogContext,
) -> Result<DetailedTranslation, String> {
    let settings = state.settings.read().await.clone();
    let started = Instant::now();
    translation_log(
        state,
        ctx,
        &format!(
            "[开始] model={} timeout={}s 原标题: {}",
            settings.translate_model.trim(),
            settings.translate_timeout_secs,
            text.trim()
        ),
    );
    match translate_first_pass(state, text).await {
        Ok(mut detailed) => {
            translation_log(
                state,
                ctx,
                &format!(
                    "[第一轮] 成功 elapsed_ms={} 结果: {}",
                    detailed.elapsed_ms, detailed.translated
                ),
            );
            let refine_started = Instant::now();
            let refined = refine_korean_residuals(state, ctx, text, &detailed.translated).await;
            detailed.translated = refined;
            detailed.elapsed_ms = detailed
                .elapsed_ms
                .saturating_add(refine_started.elapsed().as_millis() as u64);
            Ok(detailed)
        }
        Err(err) => {
            translation_log(
                state,
                ctx,
                &format!(
                    "[第一轮] 失败 elapsed_ms={} 错误: {err}",
                    started.elapsed().as_millis()
                ),
            );
            Err(err)
        }
    }
}

pub async fn translate_detailed(state: &Arc<AppState>, text: &str) -> Result<DetailedTranslation, String> {
    translate_with_context(
        state,
        text,
        &TranslationLogContext {
            trigger: "翻译",
            room_id: None,
            anchor: None,
        },
    )
    .await
}
