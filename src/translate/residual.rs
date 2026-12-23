use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::engine::AppState;
use crate::models::Settings;
use super::clean::clean_translation;
use super::flow::complete_custom;
use super::log::{translation_log, TranslationLogContext};
use super::prompts::*;

pub fn is_hangul(c: char) -> bool {
    matches!(
        c as u32,
        0xAC00..=0xD7A3 | 0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F | 0xD7B0..=0xD7FF
    )
}

pub fn contains_hangul(text: &str) -> bool {
    text.chars().any(is_hangul)
}

/// Extract contiguous Hangul fragments (including words joined only by spaces) from a
/// first-pass translation, preserving order and deduplicating exact repeats.
pub fn extract_hangul_segments(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if !is_hangul(chars[i]) {
            i += 1;
            continue;
        }
        let start = i;
        let mut end = i;
        let mut j = i;
        while j < chars.len() {
            if is_hangul(chars[j]) {
                j += 1;
                end = j;
            } else if chars[j].is_whitespace() {
                let mut k = j;
                while k < chars.len() && chars[k].is_whitespace() {
                    k += 1;
                }
                if k < chars.len() && is_hangul(chars[k]) {
                    j = k;
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        let segment = chars[start..end]
            .iter()
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !segment.is_empty() && !out.contains(&segment) {
            out.push(segment);
        }
        i = end.max(start + 1);
    }
    out
}

pub fn merge_residuals(first_translation: &str, resolved: &[(String, String)]) -> String {
    let mut draft = first_translation.to_string();
    for (ko, zh) in resolved {
        if !ko.is_empty() && !zh.is_empty() {
            draft = draft.replace(ko, zh);
        }
    }
    draft
}

pub fn residual_result_valid(segment: &str, cleaned: &str) -> bool {
    let value = cleaned.trim();
    !value.is_empty()
        && value != segment.trim()
        && !contains_hangul(value)
        && value.chars().count() <= 30
}

pub fn polished_result_valid(polished: &str, draft: &str, unresolved: &[String]) -> bool {
    let value = polished.trim();
    if value.is_empty() {
        return false;
    }
    if !contains_hangul(draft) {
        return !contains_hangul(value);
    }
    let mut rest = value.to_string();
    for segment in unresolved {
        if !rest.contains(segment) {
            return false;
        }
        rest = rest.replace(segment, "");
    }
    !contains_hangul(&rest)
}

pub fn auxiliary_timeout(settings: &Settings, deadline: Instant) -> Option<u64> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining < Duration::from_secs(3) {
        return None;
    }
    let cap = settings
        .translate_timeout_secs
        .clamp(5, RESIDUAL_CALL_TIMEOUT_CAP_SECS);
    Some((remaining.as_secs().max(2)).min(cap).max(2))
}

pub async fn translate_residual_segment(
    state: &Arc<AppState>,
    raw_title: &str,
    first_translation: &str,
    segment: &str,
    timeout_secs: u64,
) -> Result<String, String> {
    let user = format!(
        "韩语原标题：\n{raw_title}\n\n第一轮中文译文：\n{first_translation}\n\n需要单独翻译的残留韩语片段：\n{segment}\n\n只输出该片段在直播标题语境下最自然、简短的中文译法；如果无法确定含义，请原样输出上方韩语片段。不要解释、不要加引号、不要使用 Markdown。"
    );
    let raw = complete_custom(state, RESIDUAL_SYSTEM_PROMPT, &user, timeout_secs).await?;
    let cleaned = clean_translation(&raw, segment)?;
    if residual_result_valid(segment, &cleaned) {
        Ok(cleaned.trim().to_string())
    } else {
        Err("残留韩语未能得到可用的中文译法".into())
    }
}

pub async fn translate_polish(
    state: &Arc<AppState>,
    raw_title: &str,
    draft: &str,
    unresolved: &[String],
    timeout_secs: u64,
) -> Result<String, String> {
    let keep = if unresolved.is_empty() {
        "无".to_string()
    } else {
        unresolved.join("\n")
    };
    let user = format!(
        "韩语原标题：\n{raw_title}\n\n已替换残留韩语的中文初稿：\n{draft}\n\n必须原样保留、不得翻译或改写的韩语片段：\n{keep}\n\n请在不改变原意、不增删信息的前提下润色初稿；如果存在必须保留的韩语片段，请保持它们原样；只输出最终中文标题。"
    );
    let raw = complete_custom(state, POLISH_SYSTEM_PROMPT, &user, timeout_secs).await?;
    clean_translation(&raw, raw_title)
}

pub async fn refine_korean_residuals(
    state: &Arc<AppState>,
    ctx: &TranslationLogContext,
    raw_title: &str,
    first_translation: &str,
) -> String {
    let segments = extract_hangul_segments(first_translation);
    if segments.is_empty() {
        translation_log(state, ctx, "[残留检测] 未发现韩语残留，直接使用第一轮译文");
        return first_translation.to_string();
    }
    translation_log(
        state,
        ctx,
        &format!(
            "[残留检测] 发现 {} 个韩语残留片段: {}",
            segments.len(),
            segments.join(" | ")
        ),
    );
    let settings = state.settings.read().await.clone();
    let deadline = Instant::now() + Duration::from_secs(AUX_TOTAL_BUDGET_SECS);
    let mut resolved: Vec<(String, String)> = Vec::new();
    let mut unresolved: Vec<String> = Vec::new();
    for (index, segment) in segments.iter().enumerate() {
        if index >= MAX_RESIDUAL_SEGMENTS {
            translation_log(
                state,
                ctx,
                &format!("[二次翻译] 片段=\"{segment}\" 跳过（超出单次处理上限），保留韩文原字"),
            );
            unresolved.push(segment.clone());
            continue;
        }
        let Some(timeout) = auxiliary_timeout(&settings, deadline) else {
            translation_log(
                state,
                ctx,
                &format!("[二次翻译] 片段=\"{segment}\" 跳过（辅助阶段总预算已用尽），保留韩文原字"),
            );
            unresolved.push(segment.clone());
            continue;
        };
        let segment_started = Instant::now();
        match translate_residual_segment(state, raw_title, first_translation, segment, timeout).await {
            Ok(zh) => {
                translation_log(
                    state,
                    ctx,
                    &format!(
                        "[二次翻译] 片段=\"{segment}\" -> \"{zh}\" elapsed_ms={}",
                        segment_started.elapsed().as_millis()
                    ),
                );
                resolved.push((segment.clone(), zh));
            }
            Err(err) => {
                tracing::debug!(segment_chars = segment.chars().count(), error = %err, "残留韩语片段翻译失败，保留原字");
                translation_log(
                    state,
                    ctx,
                    &format!(
                        "[二次翻译] 片段=\"{segment}\" 未成功（保留韩文原字） elapsed_ms={} error={}",
                        segment_started.elapsed().as_millis(),
                        err
                    ),
                );
                unresolved.push(segment.clone());
            }
        }
    }
    let draft = merge_residuals(first_translation, &resolved);
    translation_log(state, ctx, &format!("[合并初稿] {draft}"));
    if resolved.is_empty() {
        tracing::info!(
            residual_segments = segments.len(),
            unresolved = unresolved.len(),
            "标题存在残留韩语，二次翻译未成功，保留韩文原字"
        );
        translation_log(
            state,
            ctx,
            &format!(
                "[最终] 状态=保留韩文原字 resolved=0 unresolved={} 结果: {draft}",
                unresolved.len()
            ),
        );
        return draft;
    }
    let polish_started = Instant::now();
    let final_text = if let Some(timeout) = auxiliary_timeout(&settings, deadline) {
        match translate_polish(state, raw_title, &draft, &unresolved, timeout).await {
            Ok(polished) if polished_result_valid(&polished, &draft, &unresolved) => {
                translation_log(
                    state,
                    ctx,
                    &format!(
                        "[润色] 成功 elapsed_ms={} 结果: {polished}",
                        polish_started.elapsed().as_millis()
                    ),
                );
                polished
            }
            Ok(polished) => {
                tracing::warn!(
                    polished_chars = polished.chars().count(),
                    draft_chars = draft.chars().count(),
                    "润色结果未通过校验（可能丢失待保留韩文或引入新韩文），使用合并初稿"
                );
                translation_log(
                    state,
                    ctx,
                    &format!(
                        "[润色] 未通过校验（可能丢失待保留韩文或引入新韩文），回退合并初稿；候选: {polished}"
                    ),
                );
                draft
            }
            Err(err) => {
                tracing::warn!(error = %err, "标题润色失败，使用合并初稿");
                translation_log(
                    state,
                    ctx,
                    &format!(
                        "[润色] 失败，回退合并初稿 elapsed_ms={} error={err}",
                        polish_started.elapsed().as_millis()
                    ),
                );
                draft
            }
        }
    } else {
        tracing::debug!("残留翻译/润色总预算已用尽，跳过润色并使用合并初稿");
        translation_log(state, ctx, "[润色] 跳过（辅助阶段总预算已用尽）");
        draft
    };
    tracing::info!(
        residual_segments = segments.len(),
        resolved = resolved.len(),
        unresolved = unresolved.len(),
        "标题残留韩语二次翻译完成"
    );
    let status = if contains_hangul(&final_text) {
        format!("保留韩文原字 unresolved={}", unresolved.len())
    } else {
        "完整中文".to_string()
    };
    translation_log(
        state,
        ctx,
        &format!(
            "[最终] 状态={status} resolved={} unresolved={} 结果: {final_text}",
            resolved.len(),
            unresolved.len()
        ),
    );
    final_text
}
