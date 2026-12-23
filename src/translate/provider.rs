use std::collections::VecDeque;
use std::time::{Duration, Instant};

use reqwest::header::{HeaderName, HeaderValue, ACCEPT, CONTENT_TYPE, RETRY_AFTER};
use serde_json::{Map, Value};

use crate::logging::redact;
use crate::models::Settings;

pub const API_MODE_CHAT: &str = "chat_completions";
pub const API_MODE_RESPONSES: &str = "responses";
pub const AUTH_BEARER: &str = "bearer";
pub const AUTH_API_KEY: &str = "api-key";
pub const AUTH_X_API_KEY: &str = "x-api-key";
pub const AUTH_NONE: &str = "none";

pub const RESERVED_EXTRA_BODY_KEYS: &[&str] = &["model", "messages", "input", "instructions", "stream"];
pub const RESERVED_HEADER_NAMES: &[&str] = &[
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "upgrade",
    "content-type",
    "accept",
    "authorization",
    "api-key",
    "x-api-key",
    "proxy-authorization",
];

#[derive(Clone, Debug)]

pub struct HttpResponse {
    pub status: u16,
    pub content_type: String,
    pub body: String,
    pub retry_after_secs: Option<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct Extraction {
    pub text: String,
    pub finish_reason: Option<String>,
    pub had_reasoning: bool,
    pub refusal: Option<String>,
}

#[derive(Clone, Debug)]
pub struct DetailedTranslation {
    pub translated: String,
    pub elapsed_ms: u64,
    pub mode_requested: &'static str,
    pub mode_used: &'static str,
    pub endpoint: String,
    pub stage: &'static str,
}

pub fn normalize_mode(mode: &str) -> &'static str {
    if mode.trim().eq_ignore_ascii_case(API_MODE_RESPONSES) || mode.trim().eq_ignore_ascii_case("responses") {
        API_MODE_RESPONSES
    } else {
        API_MODE_CHAT
    }
}

pub fn mode_label(mode: &str) -> &'static str {
    if normalize_mode(mode) == API_MODE_RESPONSES { "Responses" } else { "Chat Completions" }
}

pub fn validate_auth_mode(mode: &str) -> Result<(), String> {
    match mode.trim() {
        AUTH_BEARER | AUTH_API_KEY | AUTH_X_API_KEY | AUTH_NONE => Ok(()),
        other => Err(format!("不支持的认证方式：{other}（可选 bearer / api-key / x-api-key / none）")),
    }
}

/// Normalise a provider Base URL into the exact endpoint for the chosen API protocol.
/// - Accepts `https://host/v1`, `.../v1/`, full `/chat/completions` or `/responses` URLs.
/// - Switches a trailing known endpoint when the selected mode differs.
/// - Host-only Base URLs get `/v1`; existing query strings (e.g. Azure `api-version`) are kept.
pub fn normalize_endpoint(base_url: &str, api_mode: &str) -> Result<String, String> {
    let raw = base_url.trim().trim_end_matches('/');
    if raw.is_empty() {
        return Err("翻译服务地址为空".into());
    }
    let mut url = url::Url::parse(raw).map_err(|_| "翻译服务地址不是有效的 URL".to_string())?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err("翻译服务地址仅支持 http:// 或 https://".into());
    }
    if url.host_str().is_none() {
        return Err("翻译服务地址缺少主机名".into());
    }
    const CHAT_SUFFIX: &str = "/chat/completions";
    const RESP_SUFFIX: &str = "/responses";
    let mode = normalize_mode(api_mode);
    let mut path = url.path().trim_end_matches('/').to_string();
    if path.is_empty() {
        path.push_str("/v1");
    }
    if mode == API_MODE_CHAT {
        if path.ends_with(CHAT_SUFFIX) {
            // already canonical
        } else if path.ends_with(RESP_SUFFIX) {
            path.truncate(path.len() - RESP_SUFFIX.len());
            path.push_str(CHAT_SUFFIX);
        } else {
            path.push_str(CHAT_SUFFIX);
        }
    } else if path.ends_with(RESP_SUFFIX) {
        // already canonical
    } else if path.ends_with(CHAT_SUFFIX) {
        path.truncate(path.len() - CHAT_SUFFIX.len());
        path.push_str(RESP_SUFFIX);
    } else {
        path.push_str(RESP_SUFFIX);
    }
    url.set_path(&path);
    Ok(url.to_string())
}

pub fn parse_extra_headers(raw: &str) -> Result<Vec<(String, String)>, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(Vec::new());
    }
    if text.len() > 16384 {
        return Err("额外请求头 JSON 过长（最多 16 KB）".into());
    }
    let value: Value = serde_json::from_str(text).map_err(|e| format!("额外请求头必须是合法 JSON 对象：{e}"))?;
    let obj = value.as_object().ok_or_else(|| "额外请求头必须是 JSON 对象，例如 {\"X-Title\":\"LiveRecSync\"}".to_string())?;
    let mut out = Vec::new();
    for (name, v) in obj {
        let s = v.as_str().ok_or_else(|| format!("额外请求头 {name} 的值必须是字符串"))?;
        let trimmed = name.trim();
        let name_parsed = HeaderName::from_bytes(trimmed.as_bytes()).map_err(|_| format!("额外请求头名称无效：{name}"))?;
        let lower = trimmed.to_ascii_lowercase();
        if RESERVED_HEADER_NAMES.contains(&lower.as_str()) {
            return Err(format!("额外请求头不可覆盖系统/认证头：{trimmed}；认证请使用 API Key 与认证方式"));
        }
        HeaderValue::from_str(s).map_err(|_| format!("额外请求头 {trimmed} 的值包含非法字符（如换行）"))?;
        out.push((name_parsed.as_str().to_string(), s.to_string()));
    }
    Ok(out)
}

pub fn parse_extra_body(raw: &str) -> Result<Map<String, Value>, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(Map::new());
    }
    if text.len() > 32768 {
        return Err("额外请求参数 JSON 过长（最多 32 KB）".into());
    }
    let value: Value = serde_json::from_str(text).map_err(|e| format!("额外请求参数必须是合法 JSON 对象：{e}"))?;
    let obj = value.as_object().ok_or_else(|| "额外请求参数必须是 JSON 对象，例如 {\"top_p\":0.9}".to_string())?;
    for key in obj.keys() {
        if RESERVED_EXTRA_BODY_KEYS.contains(&key.as_str()) {
            return Err(format!("额外请求参数不可覆盖核心字段：{key}（model/messages/input/instructions/stream 由客户端管理）"));
        }
    }
    Ok(obj.clone())
}

/// Validate translation settings without performing network I/O.
pub fn validate_settings(settings: &Settings) -> Result<(), String> {
    let mode = settings.translate_api_mode.trim();
    if mode != API_MODE_CHAT && mode != API_MODE_RESPONSES {
        return Err("翻译接口协议无效（可选 chat_completions / responses）".into());
    }
    validate_auth_mode(&settings.translate_auth_mode)?;
    if settings.translate_base_url.chars().count() > 2048 {
        return Err("翻译服务地址过长（最多 2048 字符）".into());
    }
    if !settings.translate_base_url.trim().is_empty() {
        normalize_endpoint(&settings.translate_base_url, &settings.translate_api_mode)?;
    }
    if let Some(t) = settings.translate_temperature {
        if !t.is_finite() || !(0.0..=2.0).contains(&t) {
            return Err("翻译温度必须留空或为 0–2 之间的数字".into());
        }
    }
    if settings.translate_max_tokens != 0 && !(16..=32768).contains(&settings.translate_max_tokens) {
        return Err("翻译最大输出 Tokens 必须为 0（由服务端默认）或 16–32768".into());
    }
    parse_extra_headers(&settings.translate_extra_headers)?;
    parse_extra_body(&settings.translate_extra_body)?;
    Ok(())
}

pub fn auth_header_value(auth_mode: &str, key: &str) -> Option<(&'static str, String)> {
    let k = key.trim();
    if k.is_empty() {
        return None;
    }
    match auth_mode.trim() {
        AUTH_BEARER => Some(("authorization", format!("Bearer {k}"))),
        AUTH_API_KEY => Some(("api-key", k.to_string())),
        AUTH_X_API_KEY => Some(("x-api-key", k.to_string())),
        _ => None,
    }
}

pub async fn execute_http(
    client: &reqwest::Client,
    endpoint: &str,
    payload: &Value,
    auth_mode: &str,
    api_key: Option<&str>,
    extra_headers: &[(String, String)],
    timeout_secs: u64,
) -> Result<HttpResponse, String> {
    let mut request = client
        .post(endpoint)
        .timeout(Duration::from_secs(timeout_secs))
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json, text/event-stream");
    if let Some(key) = api_key {
        if let Some((name, value)) = auth_header_value(auth_mode, key) {
            request = request.header(name, value);
        }
    }
    for (name, value) in extra_headers {
        request = request.header(name, value);
    }
    let started = Instant::now();
    let response = match request.json(payload).send().await {
        Ok(r) => r,
        Err(e) => {
            let msg = if e.is_timeout() {
                format!("翻译服务请求超时（{} 秒）：{e}", timeout_secs)
            } else {
                format!("无法连接翻译服务：{e}")
            };
            return Err(redact(&msg).chars().take(420).collect());
        }
    };
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let retry_after_secs = response
        .headers()
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    let body = match response.text().await {
        Ok(t) => t,
        Err(e) => return Err(format!("读取翻译服务响应失败（耗时 {:.0} ms）：{e}", started.elapsed().as_millis())),
    };
    Ok(HttpResponse { status, content_type, body, retry_after_secs })
}

pub fn value_as_nonempty_string(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

pub fn error_text_from_value(value: &Value) -> Option<String> {
    if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
        if let Some(s) = error.as_str() {
            if !s.trim().is_empty() {
                return Some(s.trim().to_string());
            }
        }
        if let Some(obj) = error.as_object() {
            let message = value_as_nonempty_string(obj.get("message"))
                .or_else(|| value_as_nonempty_string(obj.get("msg")))
                .or_else(|| value_as_nonempty_string(obj.get("detail")))
                .or_else(|| value_as_nonempty_string(obj.get("error")));
            let code = value_as_nonempty_string(obj.get("code")).or_else(|| value_as_nonempty_string(obj.get("type")));
            if let Some(msg) = message {
                return Some(match code {
                    Some(c) if !msg.contains(&c) => format!("{msg}（{c}）"),
                    _ => msg,
                });
            }
            if let Some(c) = code {
                return Some(c);
            }
            return Some(error.to_string());
        }
        return Some(error.to_string());
    }
    if value.get("object").and_then(Value::as_str) == Some("error") {
        return Some(value.to_string());
    }
    if value.get("success").and_then(Value::as_bool) == Some(false) {
        return value_as_nonempty_string(value.get("message")).or_else(|| value_as_nonempty_string(value.get("detail")));
    }
    None
}

pub fn provider_message_from_body(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body.trim()).ok()?;
    error_text_from_value(&value)
        .or_else(|| value_as_nonempty_string(value.get("message")))
        .or_else(|| value_as_nonempty_string(value.get("msg")))
        .or_else(|| value_as_nonempty_string(value.get("detail")))
}

pub fn format_http_error(status: u16, body: &str, retry_after: Option<u64>) -> String {
    let detail = provider_message_from_body(body).unwrap_or_else(|| {
        let compact = body.split_whitespace().collect::<Vec<_>>().join(" ");
        compact.chars().take(320).collect()
    });
    let detail = redact(&detail);
    let suffix = if detail.is_empty() { String::new() } else { format!("：{detail}") };
    let retry = retry_after.map(|s| format!("（建议等待 {s} 秒）")).unwrap_or_default();
    format!("翻译服务返回 HTTP {status}{retry}{suffix}")
}

pub fn append_content_text(value: &Value, out: &mut String, refusal: &mut Option<String>) {
    match value {
        Value::String(s) => out.push_str(s),
        Value::Array(items) => {
            for item in items {
                append_content_text(item, out, refusal);
            }
        }
        Value::Object(obj) => {
            let kind = obj.get("type").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
            if kind == "refusal" || kind == "output_refusal" || kind == "refusal_delta" {
                if let Some(r) = value_as_nonempty_string(obj.get("refusal")).or_else(|| value_as_nonempty_string(obj.get("text"))) {
                    *refusal = Some(r);
                }
                return;
            }
            if matches!(kind.as_str(), "reasoning" | "thinking" | "reasoning_text" | "redacted_thinking" | "tool_use" | "function_call" | "input_image" | "image_url") {
                return;
            }
            if let Some(s) = obj.get("text").and_then(Value::as_str) {
                out.push_str(s);
            } else if let Some(c) = obj.get("content") {
                append_content_text(c, out, refusal);
            }
        }
        _ => {}
    }
}

pub fn has_reasoning(value: &Value) -> bool {
    let Some(obj) = value.as_object() else { return false };
    for key in ["reasoning_content", "reasoning", "reasoning_details", "thinking", "reasoning_text"] {
        match obj.get(key) {
            Some(Value::String(s)) if !s.trim().is_empty() => return true,
            Some(Value::Array(a)) if !a.is_empty() => return true,
            Some(Value::Object(o)) if !o.is_empty() => return true,
            _ => {}
        }
    }
    if obj.get("type").and_then(Value::as_str).map(|t| t.to_ascii_lowercase()).is_some_and(|t| t.contains("reasoning")) {
        return true;
    }
    false
}

pub fn extract_chat_completion(value: &Value) -> Result<Extraction, String> {
    let mut ext = Extraction::default();
    let choices = value.get("choices").and_then(Value::as_array);
    if choices.is_none() {
        if let Some(err) = error_text_from_value(value) {
            return Err(format!("翻译服务返回错误：{err}"));
        }
        return Err("翻译服务返回的 Chat Completions JSON 缺少 choices".into());
    }
    let choices = choices.unwrap();
    if choices.is_empty() {
        if let Some(err) = error_text_from_value(value) {
            return Err(format!("翻译服务返回错误：{err}"));
        }
        return Ok(ext);
    }
    let choice = choices
        .iter()
        .find(|c| c.get("index").and_then(Value::as_i64).unwrap_or(0) == 0)
        .unwrap_or(&choices[0]);
    if let Some(fr) = value_as_nonempty_string(choice.get("finish_reason")) {
        ext.finish_reason = Some(fr);
    }
    if has_reasoning(choice) {
        ext.had_reasoning = true;
    }
    let message = choice.get("message").or_else(|| choice.get("delta"));
    if let Some(msg) = message {
        if has_reasoning(msg) {
            ext.had_reasoning = true;
        }
        if let Some(refusal) = value_as_nonempty_string(msg.get("refusal")) {
            ext.refusal = Some(refusal);
        }
        if let Some(content) = msg.get("content") {
            append_content_text(content, &mut ext.text, &mut ext.refusal);
        }
    }
    if ext.text.trim().is_empty() {
        if let Some(legacy) = value_as_nonempty_string(choice.get("text")) {
            ext.text = legacy;
        }
    }
    if value.get("choices").is_some() && ext.text.trim().is_empty() {
        if let Some(err) = error_text_from_value(value) {
            return Err(format!("翻译服务返回错误：{err}"));
        }
    }
    Ok(ext)
}

pub fn extract_responses_api(value: &Value) -> Result<Extraction, String> {
    // Some gateways answer a Responses request with a Chat Completions body; accept it.
    if value.get("choices").is_some() && value.get("output").is_none() {
        return extract_chat_completion(value);
    }
    if let Some(err) = error_text_from_value(value) {
        return Err(format!("翻译服务返回错误：{err}"));
    }
    let mut ext = Extraction::default();
    if let Some(status) = value_as_nonempty_string(value.get("status")) {
        if status == "incomplete" || status == "failed" {
            if let Some(reason) = value.pointer("/incomplete_details/reason").and_then(Value::as_str) {
                ext.finish_reason = Some(reason.to_string());
            } else {
                ext.finish_reason = Some(status);
            }
        }
    }
    if let Some(output_text) = value_as_nonempty_string(value.get("output_text")) {
        ext.text.push_str(&output_text);
    }
    if let Some(output) = value.get("output").and_then(Value::as_array) {
        for item in output {
            if has_reasoning(item) {
                ext.had_reasoning = true;
            }
            let kind = item.get("type").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
            if kind.contains("reasoning") {
                ext.had_reasoning = true;
                continue;
            }
            if let Some(content) = item.get("content") {
                append_content_text(content, &mut ext.text, &mut ext.refusal);
            } else if let Some(text) = item.get("text").and_then(Value::as_str) {
                ext.text.push_str(text);
            }
        }
    }
    if ext.text.trim().is_empty() {
        // A few compatible gateways use top-level `content` or `output_text` in a message object.
        if let Some(content) = value.get("content") {
            append_content_text(content, &mut ext.text, &mut ext.refusal);
        }
    }
    Ok(ext)
}

pub fn parse_sse_data(body: &str) -> Vec<String> {
    let mut events = Vec::new();
    let mut data_lines: Vec<String> = Vec::new();
    for raw_line in body.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            if !data_lines.is_empty() {
                events.push(data_lines.join("\n"));
                data_lines.clear();
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        }
        // event:, id:, retry: and comment lines are intentionally ignored.
    }
    if !data_lines.is_empty() {
        events.push(data_lines.join("\n"));
    }
    events
}

pub fn extract_chat_sse(body: &str) -> Result<Extraction, String> {
    let mut ext = Extraction::default();
    let mut deltas = String::new();
    let mut fallback_full = String::new();
    let mut saw_delta_text = false;
    let mut saw_event = false;
    for event in parse_sse_data(body) {
        if event.trim().is_empty() {
            continue;
        }
        if event.trim() == "[DONE]" {
            break;
        }
        let Ok(value) = serde_json::from_str::<Value>(&event) else { continue };
        saw_event = true;
        if let Some(err) = error_text_from_value(&value) {
            return Err(format!("翻译服务流式返回错误：{err}"));
        }
        if let Some(choices) = value.get("choices").and_then(Value::as_array) {
            for choice in choices {
                if choice.get("index").and_then(Value::as_i64).unwrap_or(0) != 0 {
                    continue;
                }
                if let Some(fr) = value_as_nonempty_string(choice.get("finish_reason")) {
                    ext.finish_reason = Some(fr);
                }
                if has_reasoning(choice) {
                    ext.had_reasoning = true;
                }
                for key in ["delta", "message"] {
                    if let Some(msg) = choice.get(key) {
                        if has_reasoning(msg) {
                            ext.had_reasoning = true;
                        }
                        if let Some(r) = value_as_nonempty_string(msg.get("refusal")) {
                            ext.refusal = Some(r);
                        }
                        let mut piece = String::new();
                        if let Some(content) = msg.get("content") {
                            append_content_text(content, &mut piece, &mut ext.refusal);
                        }
                        if !piece.is_empty() {
                            if key == "delta" {
                                saw_delta_text = true;
                                deltas.push_str(&piece);
                            } else if !saw_delta_text {
                                fallback_full.push_str(&piece);
                            }
                        }
                    }
                }
                if let Some(legacy) = value_as_nonempty_string(choice.get("text")) {
                    if !saw_delta_text {
                        fallback_full.push_str(&legacy);
                    }
                }
            }
        }
    }
    if !saw_event {
        return Err("翻译服务返回了无法解析的 SSE 事件流".into());
    }
    ext.text = if saw_delta_text { deltas } else { fallback_full };
    Ok(ext)
}

pub fn extract_responses_sse(body: &str) -> Result<Extraction, String> {
    let mut ext = Extraction::default();
    let mut deltas = String::new();
    let mut fallback = String::new();
    let mut saw_delta = false;
    let mut saw_event = false;
    for event in parse_sse_data(body) {
        let trimmed = event.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "[DONE]" {
            break;
        }
        let Ok(value) = serde_json::from_str::<Value>(&event) else { continue };
        saw_event = true;
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
        if kind == "error" || kind == "response.failed" || kind == "response.error" {
            let msg = error_text_from_value(&value)
                .or_else(|| value.pointer("/response/error").and_then(error_text_from_value))
                .unwrap_or_else(|| "翻译服务流式返回失败事件".to_string());
            return Err(format!("翻译服务流式返回错误：{msg}"));
        }
        if kind == "response.refusal.delta" || kind == "response.refusal.done" {
            if let Some(r) = value_as_nonempty_string(value.get("delta")).or_else(|| value_as_nonempty_string(value.get("refusal"))) {
                ext.refusal = Some(r);
            }
            continue;
        }
        if kind == "response.output_text.delta" {
            if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                saw_delta = true;
                deltas.push_str(delta);
            }
            continue;
        }
        if kind == "response.output_text.done" {
            if let Some(text) = value_as_nonempty_string(value.get("text")) {
                fallback = text;
            }
            continue;
        }
        if kind == "response.completed" || kind == "response.incomplete" {
            if let Some(resp) = value.get("response") {
                if let Ok(full) = extract_responses_api(resp) {
                    ext.had_reasoning |= full.had_reasoning;
                    if ext.finish_reason.is_none() {
                        ext.finish_reason = full.finish_reason;
                    }
                    if fallback.trim().is_empty() {
                        fallback = full.text;
                    }
                    if ext.refusal.is_none() {
                        ext.refusal = full.refusal;
                    }
                }
            }
            continue;
        }
        // Non-standard gateways sometimes stream plain Chat Completions chunks on Responses mode.
        if value.get("choices").is_some() {
            let mut chat = String::new();
            if let Some(choices) = value.get("choices").and_then(Value::as_array) {
                for choice in choices {
                    if let Some(msg) = choice.get("delta").or_else(|| choice.get("message")) {
                        if has_reasoning(msg) {
                            ext.had_reasoning = true;
                        }
                        if let Some(content) = msg.get("content") {
                            append_content_text(content, &mut chat, &mut ext.refusal);
                        }
                    }
                    if let Some(fr) = value_as_nonempty_string(choice.get("finish_reason")) {
                        ext.finish_reason = Some(fr);
                    }
                }
            }
            if !chat.is_empty() {
                saw_delta = true;
                deltas.push_str(&chat);
            }
        } else if value.get("output").is_some() {
            if let Ok(full) = extract_responses_api(&value) {
                fallback.push_str(&full.text);
                ext.had_reasoning |= full.had_reasoning;
            }
        }
    }
    if !saw_event {
        return Err("翻译服务返回了无法解析的 SSE 事件流".into());
    }
    ext.text = if saw_delta { deltas } else { fallback };
    Ok(ext)
}

pub fn parse_response_body(api_mode: &str, content_type: &str, body: &str) -> Result<Extraction, String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Ok(Extraction::default());
    }
    let looks_sse = content_type.contains("text/event-stream") || trimmed.starts_with("data:") || trimmed.starts_with("event:");
    if looks_sse {
        return if normalize_mode(api_mode) == API_MODE_RESPONSES {
            extract_responses_sse(trimmed)
        } else {
            extract_chat_sse(trimmed)
        };
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(value) => {
            if normalize_mode(api_mode) == API_MODE_RESPONSES {
                extract_responses_api(&value)
            } else {
                extract_chat_completion(&value)
            }
        }
        Err(_) => {
            // Some providers omit / mislabel the SSE content-type; try SSE as a last resort.
            if trimmed.contains("data:") || trimmed.starts_with("event:") {
                return if normalize_mode(api_mode) == API_MODE_RESPONSES {
                    extract_responses_sse(trimmed)
                } else {
                    extract_chat_sse(trimmed)
                };
            }
            let preview: String = redact(trimmed).chars().take(240).collect();
            Err(format!("翻译服务返回的非 JSON/SSE 响应无法解析：{preview}"))
        }
    }
}

pub fn is_transient_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500 | 502 | 503 | 504 | 520 | 522 | 524 | 529)
}

pub fn is_endpoint_unavailable(status: u16) -> bool {
    matches!(status, 404 | 405 | 501)
}

pub fn empty_extraction_message(ext: &Extraction) -> String {
    let reason = ext.finish_reason.as_deref().unwrap_or("未知");
    if ext.had_reasoning {
        format!("翻译服务返回了空正文（模型只返回 reasoning/思考内容，finish_reason={reason}；客户端已尝试增大输出预算，可留空最大 Tokens 或配置更大值/更换模型）")
    } else if reason == "length" || reason == "max_output_tokens" {
        format!("翻译服务返回了空正文（输出被截断，finish_reason={reason}；请增大最大输出 Tokens 或留空）")
    } else if reason == "content_filter" || reason == "SAFETY" {
        format!("翻译服务返回了空正文（finish_reason={reason}，可能被内容审核拦截）")
    } else {
        format!("翻译服务返回了空正文（finish_reason={reason}）")
    }
}
