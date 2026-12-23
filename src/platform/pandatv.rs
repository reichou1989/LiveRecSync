//! PandaTV (pandalive.co.kr) resolver.
//!
//! Resolution flow (all network I/O goes through the shared `ResolveContext::http`):
//!   1. `POST /v1/member/bj` (form `userId=...&info=media fanGrade`) returns `bjInfo` and, only
//!      while the broadcaster is on air, a non-null `media` object.
//!   2. `POST /v1/live/play` (form `action=watch&userId=...&password=...&shareLinkType=`) returns
//!      `PlayList.hls[0].url` (a master playlist) or an `errorData` object.
//!   3. The master playlist is fetched best-effort; when it advertises variants the highest
//!      BANDWIDTH child is used, otherwise the master URL itself is returned.
//!
//! Security: the configured Cookie is only sent to `pandalive.co.kr` hosts (API and same-site
//! CDN), never to third-party CDNs, never logged, never embedded in errors and never copied into
//! `StreamInfo.headers`. The room password (`pwd`) only travels in the POST form body; it is never
//! included in error messages or logs.

use async_trait::async_trait;
use reqwest::header::{HeaderValue, ACCEPT, ACCEPT_LANGUAGE, CONTENT_TYPE, COOKIE, ORIGIN, REFERER, USER_AGENT};
use reqwest::RequestBuilder;
use serde_json::Value;

use super::{
    normalize_url, ParsedInput, PlatformResolver, ResolveContext, ResolveError, RoomResolution, StreamInfo,
    StreamProtocol, DESKTOP_UA,
};
use crate::models::{Platform, Room};

const SITE_ORIGIN: &str = "https://www.pandalive.co.kr";
const SITE_REFERER: &str = "https://www.pandalive.co.kr/";
const API_MEMBER_BJ: &str = "https://api.pandalive.co.kr/v1/member/bj";
const API_LIVE_PLAY: &str = "https://api.pandalive.co.kr/v1/live/play";

const MAX_USER_ID_LEN: usize = 64;
const MAX_PWD_CHARS: usize = 128;

/// PandaTV room resolver.
#[derive(Debug, Default, Clone, Copy)]
pub struct PandatvResolver;

impl PandatvResolver {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl PlatformResolver for PandatvResolver {
    fn platform(&self) -> Platform {
        Platform::Pandatv
    }

    fn parse_input(&self, input: &str) -> Result<ParsedInput, ResolveError> {
        parse_pandatv_input(input)
    }

    async fn resolve(&self, ctx: &ResolveContext, room: &Room) -> Result<RoomResolution, ResolveError> {
        resolve_room(ctx, room).await
    }
}

// -------------------------------------------------------------------------------------------------
// Input parsing
// -------------------------------------------------------------------------------------------------

/// PandaTV user ids are ASCII login ids. Keep the accepted set deliberately small; it is used in
/// a URL path (canonical URL) and in form bodies.
fn is_valid_user_id(id: &str) -> bool {
    if id.is_empty() || id.len() > MAX_USER_ID_LEN {
        return false;
    }
    if id.bytes().all(|b| b == b'.') {
        return false;
    }
    id.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn normalize_panda_url(input: &str) -> Option<url::Url> {
    let raw = input.trim();
    if raw.is_empty() {
        return None;
    }
    let candidate = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("https://{raw}")
    };
    url::Url::parse(&candidate).ok()
}

fn is_panda_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "www.pandalive.co.kr" || host == "pandalive.co.kr"
}

/// Returns the single `pwd` query value (URL-decoded) when present and non-empty.
fn extract_pwd_from_url(input: &str) -> Option<String> {
    let url = normalize_panda_url(input)?;
    url.query_pairs()
        .find(|(key, value)| key == "pwd" && !value.is_empty())
        .map(|(_, value)| value.into_owned())
}

/// Extracts the user id from a `/play/{userId}` path. Used as a tolerant fallback in `resolve`
/// when a room was persisted with a non-normalised `room_key`.
fn user_id_from_input_url(input: &str) -> Option<String> {
    let url = normalize_panda_url(input)?;
    if !url.host_str().map(is_panda_host).unwrap_or(false) {
        return None;
    }
    let path = url.path();
    let trimmed = path.strip_prefix('/').unwrap_or(path);
    let trimmed = trimmed.strip_suffix('/').unwrap_or(trimmed);
    let mut segments = trimmed.split('/');
    let head = segments.next()?;
    let id = segments.next()?;
    if head != "play" || segments.next().is_some() || !is_valid_user_id(id) {
        return None;
    }
    Some(id.to_string())
}

/// Accepts `https://www.pandalive.co.kr/play/{userId}` and `https://pandalive.co.kr/play/{userId}`
/// (http / missing scheme tolerated, query and one trailing slash allowed). `pwd` is preserved in
/// the canonical URL so the engine keeps it with the room; `room_key` stays the plain user id so
/// equivalent links for the same broadcaster deduplicate.
fn parse_pandatv_input(input: &str) -> Result<ParsedInput, ResolveError> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err(ResolveError::InvalidInput(
            "PandaTV 直播间链接不能为空".into(),
        ));
    }
    let url = normalize_url(raw).map_err(|_| {
        ResolveError::InvalidInput(
            "PandaTV 直播间链接格式不正确，应形如 https://www.pandalive.co.kr/play/主播ID".into(),
        )
    })?;
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if !is_panda_host(&host) {
        return Err(ResolveError::InvalidInput(
            "PandaTV 直播间链接的域名应为 www.pandalive.co.kr".into(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ResolveError::InvalidInput(
            "PandaTV 直播间链接不应包含用户名或密码".into(),
        ));
    }

    // Path must be exactly /play/{userId}, with one optional trailing slash.
    let path = url.path();
    let trimmed = path.strip_prefix('/').unwrap_or(path);
    let trimmed = trimmed.strip_suffix('/').unwrap_or(trimmed);
    let mut segments = trimmed.split('/');
    let head = segments.next().unwrap_or("");
    let id = segments.next().unwrap_or("");
    if head != "play" || id.is_empty() || segments.next().is_some() {
        return Err(ResolveError::InvalidInput(
            "PandaTV 直播间链接应形如 https://www.pandalive.co.kr/play/主播ID".into(),
        ));
    }
    if !is_valid_user_id(id) {
        return Err(ResolveError::InvalidInput(
            "PandaTV 主播 ID 格式无效（仅支持 1-64 位字母、数字、下划线、连字符或点）".into(),
        ));
    }

    let pwd = url
        .query_pairs()
        .find(|(key, value)| key == "pwd" && !value.is_empty())
        .map(|(_, value)| value.into_owned());
    if let Some(pwd) = &pwd {
        if pwd.chars().count() > MAX_PWD_CHARS || pwd.chars().any(|c| c.is_control()) {
            return Err(ResolveError::InvalidInput(
                "PandaTV 房间密码格式无效（过长或包含控制字符）".into(),
            ));
        }
    }

    let mut canonical_url = format!("{SITE_ORIGIN}/play/{id}");
    if let Some(pwd) = &pwd {
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        serializer.append_pair("pwd", pwd);
        canonical_url.push('?');
        canonical_url.push_str(&serializer.finish());
    }

    Ok(ParsedInput {
        platform: Platform::Pandatv,
        room_key: id.to_string(),
        canonical_url,
    })
}

// -------------------------------------------------------------------------------------------------
// Small, panic-free helpers
// -------------------------------------------------------------------------------------------------

fn value_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// Collapses control characters/whitespace and caps the length of platform-provided text before it
/// is placed into a user-facing error. Never used for secrets.
fn sanitize_platform_text(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    cleaned.chars().take(200).collect()
}

fn panda_platform_message(value: &Value) -> String {
    let raw = value
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| {
            value
                .get("errorData")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            value
                .get("errorData")
                .and_then(|e| e.get("msg"))
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    sanitize_platform_text(raw)
}

fn panda_error_code(value: &Value) -> String {
    let raw = value
        .get("errorData")
        .and_then(|e| e.get("code"))
        .and_then(value_to_string)
        .or_else(|| value.get("code").and_then(value_to_string))
        .unwrap_or_default();
    sanitize_platform_text(&raw)
}

fn detail_suffix(code: &str, message: &str) -> String {
    let code = code.trim();
    let message = message.trim();
    match (code.is_empty(), message.is_empty()) {
        (false, false) => format!("（错误码 {code}：{message}）"),
        (false, true) => format!("（错误码 {code}）"),
        (true, false) => format!("（{message}）"),
        (true, true) => String::new(),
    }
}

fn is_http_url(raw: &str) -> bool {
    let raw = raw.trim();
    if raw.is_empty() {
        return false;
    }
    match url::Url::parse(raw) {
        Ok(parsed) => {
            matches!(parsed.scheme(), "http" | "https")
                && parsed.host_str().map(|h| !h.is_empty()).unwrap_or(false)
        }
        Err(_) => false,
    }
}

fn host_is_pandalive(raw_url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw_url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == "pandalive.co.kr" || host.ends_with(".pandalive.co.kr")
}

// -------------------------------------------------------------------------------------------------
// HTTP plumbing
// -------------------------------------------------------------------------------------------------

/// Encodes an `application/x-www-form-urlencoded` body. Built manually because reqwest's
/// `.form()` helper is gated behind the optional `multipart` feature, which this project does not
/// enable.
fn encode_form(pairs: &[(&str, &str)]) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in pairs {
        serializer.append_pair(key, value);
    }
    serializer.finish()
}

fn with_panda_headers(
    ctx: &ResolveContext,
    builder: RequestBuilder,
    include_cookie: bool,
) -> Result<RequestBuilder, ResolveError> {
    let mut builder = builder
        .header(USER_AGENT, DESKTOP_UA)
        .header(ACCEPT, "application/json, text/plain, */*")
        .header(ACCEPT_LANGUAGE, "ko-KR,ko;q=0.9,en-US;q=0.8,en;q=0.7,zh-CN;q=0.6")
        .header(ORIGIN, SITE_ORIGIN)
        .header(REFERER, SITE_REFERER);
    if include_cookie {
        if let Some(cookie) = ctx.cookie_for(Platform::Pandatv) {
            let value = HeaderValue::from_str(cookie).map_err(|_| {
                ResolveError::InvalidInput("PandaTV Cookie 含有非法字符（如换行），请重新粘贴".into())
            })?;
            builder = builder.header(COOKIE, value);
        }
    }
    Ok(builder)
}

/// Timeouts/connection failures become `Transport` with generic messages. Raw reqwest errors are
/// not echoed because they may contain a proxy URL with credentials.
fn map_panda_transport(err: reqwest::Error) -> ResolveError {
    if err.is_timeout() {
        ResolveError::Transport("PandaTV 接口请求超时，请检查网络或代理设置".into())
    } else if err.is_connect() {
        ResolveError::Transport("PandaTV 接口连接失败，请检查网络或代理设置（PandaTV 可能需要海外网络环境）".into())
    } else if err.is_redirect() {
        ResolveError::Transport("PandaTV 接口重定向异常，请稍后重试".into())
    } else if err.is_body() || err.is_decode() {
        ResolveError::Transport("PandaTV 接口响应读取中断，请稍后重试".into())
    } else {
        ResolveError::Transport("PandaTV 接口请求失败，请检查网络或代理设置".into())
    }
}

fn map_panda_status(stage: &str, status: reqwest::StatusCode) -> ResolveError {
    let code = status.as_u16();
    if code == 429 {
        ResolveError::RateLimited(format!("PandaTV {stage}接口请求过于频繁（HTTP 429），请稍后重试"))
    } else {
        ResolveError::Transport(format!("PandaTV {stage}接口返回 HTTP {code}，请稍后重试"))
    }
}

/// POSTs a form and returns `(status, json)`.
///
/// PandaTV returns meaningful JSON errors with HTTP 400 (invalid user -> `result:false` + message,
/// ended broadcast -> `errorData.code == castEnd`), so JSON is parsed regardless of status. Only
/// when the body is not usable JSON do we map the HTTP status directly.
async fn post_panda_form(
    ctx: &ResolveContext,
    url: &str,
    form: &str,
    stage: &str,
) -> Result<(reqwest::StatusCode, Value), ResolveError> {
    let builder = ctx
        .http
        .post(url)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(form.to_string());
    let builder = with_panda_headers(ctx, builder, true)?;
    let response = builder.send().await.map_err(map_panda_transport)?;
    let status = response.status();
    let text = response.text().await.map_err(map_panda_transport)?;
    match serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) {
        Ok(value) => Ok((status, value)),
        Err(_) => {
            if status.as_u16() == 429 {
                Err(ResolveError::RateLimited(format!(
                    "PandaTV {stage}接口请求过于频繁（HTTP 429），请稍后重试"
                )))
            } else if !status.is_success() {
                Err(map_panda_status(stage, status))
            } else {
                Err(ResolveError::UpstreamChanged(format!(
                    "PandaTV {stage}接口返回了无法解析的响应（非有效 JSON）"
                )))
            }
        }
    }
}

/// Status-level failures that should not be interpreted as platform business errors. HTTP 400 is
/// deliberately allowed through so the JSON parser can classify it (`castEnd`, user not found…).
fn check_panda_status(status: reqwest::StatusCode, stage: &str) -> Result<(), ResolveError> {
    let code = status.as_u16();
    if code == 429 {
        return Err(ResolveError::RateLimited(format!(
            "PandaTV {stage}接口请求过于频繁（HTTP 429），请稍后重试"
        )));
    }
    if status.is_server_error() {
        return Err(ResolveError::Transport(format!(
            "PandaTV {stage}接口暂时不可用（HTTP {code}），请稍后重试"
        )));
    }
    Ok(())
}

// -------------------------------------------------------------------------------------------------
// member/bj
// -------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct PandaMember {
    anchor_name: String,
    title: String,
    cover_url: Option<String>,
    is_live: bool,
}

fn classify_missing_bj_info(code: &str, message: &str) -> ResolveError {
    let c = code.to_ascii_lowercase();
    let m = message.to_ascii_lowercase();
    let has = |needle: &str| c.contains(needle) || m.contains(needle);
    let suffix = detail_suffix(code, message);

    if has("needadult") || has("adult") || has("성인") {
        ResolveError::AuthRequired(format!("PandaTV 该直播间需要登录 Cookie 进行成人验证{suffix}"))
    } else if has("needlogin") || has("login") || has("로그인") || has("auth") || has("unauthorized") || has("permission") {
        ResolveError::AuthRequired(format!("PandaTV 需要登录 Cookie 才能查看该主播{suffix}"))
    } else if has("ratelimit") || has("too many") || has("frequent") || has("limit") {
        ResolveError::RateLimited(format!("PandaTV 接口请求过于频繁，请稍后重试{suffix}"))
    } else if has("region") || has("country") || has("geo") || has("지역") {
        ResolveError::RegionBlocked(format!("PandaTV 当前网络区域无法访问该主播{suffix}"))
    } else if has("forbidden") || has("blocked") || has("denied") || has("차단") {
        ResolveError::RiskControlled(format!("PandaTV 拒绝访问该主播{suffix}"))
    } else if !message.is_empty() || !code.is_empty() {
        // The lookup endpoint returning no bjInfo with a platform message means the broadcaster
        // does not exist / is unavailable. Keep the platform's own message for the user.
        ResolveError::NotFound(format!("PandaTV 未找到该主播或主播信息不可用{suffix}"))
    } else {
        ResolveError::UpstreamChanged("PandaTV 主播信息响应缺少 bjInfo 字段".into())
    }
}

/// Parses a `/v1/member/bj` response.
///
/// Live detection follows DouyinLiveRecorder: the `media` key is present only while on air. A
/// `media: null` value is treated as absent. `bjInfo` is required; without it the platform message
/// drives NotFound / AuthRequired / RateLimited / … classification.
fn parse_member_response(value: &Value, requested_id: &str) -> Result<PandaMember, ResolveError> {
    let Some(bj_info) = value.get("bjInfo").filter(|v| v.is_object()) else {
        return Err(classify_missing_bj_info(
            &panda_error_code(value),
            &panda_platform_message(value),
        ));
    };

    let returned_id = bj_info
        .get("id")
        .and_then(value_to_string)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let nick = bj_info
        .get("nick")
        .and_then(value_to_string)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if returned_id.is_none() && nick.is_none() {
        return Err(ResolveError::UpstreamChanged(
            "PandaTV 主播信息缺少 id 与 nick 字段".into(),
        ));
    }
    let anchor_id = returned_id.unwrap_or_else(|| requested_id.to_string());
    let nick_text = nick.unwrap_or_default();
    let anchor_name = if nick_text.is_empty() {
        anchor_id
    } else {
        format!("{nick_text}-{anchor_id}")
    };

    let media = value.get("media").filter(|m| !m.is_null());
    let is_live = media.is_some();
    let media_obj = media.and_then(Value::as_object);

    // While live, `media.title` is the current broadcast title; fall back to the channel title,
    // channel description and finally the nickname. Offline responses only have the bjInfo fields.
    let title = media_obj
        .and_then(|m| non_empty_str(m.get("title")))
        .or_else(|| non_empty_str(bj_info.get("channelTitle")))
        .or_else(|| non_empty_str(bj_info.get("channelDesc")))
        .unwrap_or_else(|| nick_text.clone());
    let cover_url = media_obj
        .and_then(|m| non_empty_str(m.get("thumbUrl")))
        .or_else(|| non_empty_str(bj_info.get("thumbUrl")));

    Ok(PandaMember {
        anchor_name,
        title,
        cover_url,
        is_live,
    })
}

fn offline_resolution(member: &PandaMember) -> RoomResolution {
    let mut resolution = RoomResolution::offline(member.anchor_name.clone(), member.title.clone());
    resolution.cover_url = member.cover_url.clone();
    resolution
}

// -------------------------------------------------------------------------------------------------
// live/play
// -------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum PandaPlayOutcome {
    /// `PlayList.hls[0].url` — a validated absolute http(s) HLS URL.
    Stream { url: String },
    /// The broadcast ended between the member check and the play request (`castEnd`).
    Ended,
}

/// Classifies a non-empty `errorData` object (or a platform message without a code).
fn classify_play_error(code: &str, message: &str) -> Result<PandaPlayOutcome, ResolveError> {
    let c = code.to_ascii_lowercase();
    let m = message.to_ascii_lowercase();
    let has = |needle: &str| c.contains(needle) || m.contains(needle);
    let suffix = detail_suffix(code, message);

    if c == "needcoinpurchase" || has("needcoinpurchase") {
        return Err(ResolveError::PaidRoom(format!(
            "该直播间为付费房间，当前账号平台货币不足{suffix}"
        )));
    }
    if c == "needunlimititem" || has("needunlimititem") {
        return Err(ResolveError::RoomFull(format!(
            "该直播间当前人数已满员，需要满房入场券{suffix}"
        )));
    }

    if has("needadult") || has("adult") || has("성인") {
        // Keep the exact user-facing wording requested for this common case.
        return Err(ResolveError::AuthRequired(
            "该房间需要登录 Cookie 进行成人验证".into(),
        ));
    }
    if has("password") || has("passwd") || has("pwd") || has("비밀번호") {
        return Err(ResolveError::AuthRequired(
            "该房间需要房间密码，请在直播间链接中附带 ?pwd=密码 后重试".into(),
        ));
    }
    if has("needlogin")
        || has("login")
        || has("로그인")
        || has("auth")
        || has("token")
        || has("session")
        || has("member")
        || has("회원")
    {
        return Err(ResolveError::AuthRequired(format!(
            "PandaTV 需要登录 Cookie 后才能观看该房间{suffix}"
        )));
    }
    if has("castend")
        || has("castoff")
        || has("endcast")
        || has("notlive")
        || has("offair")
        || has("offline")
        || has("closed")
        || has("종료")
    {
        return Ok(PandaPlayOutcome::Ended);
    }
    if has("region") || has("country") || has("geo") || has("지역") || has("해외") {
        return Err(ResolveError::RegionBlocked(format!(
            "PandaTV 当前网络区域无法观看该房间{suffix}"
        )));
    }
    if has("ratelimit") || has("too many") || has("frequent") || has("limit") {
        return Err(ResolveError::RateLimited(format!(
            "PandaTV 接口请求过于频繁，请稍后重试{suffix}"
        )));
    }
    if has("forbidden")
        || has("blocked")
        || has("denied")
        || has("captcha")
        || has("risk")
        || has("차단")
    {
        return Err(ResolveError::RiskControlled(format!(
            "PandaTV 拒绝或限制了该房间的播放请求{suffix}"
        )));
    }
    if has("notfound") || has("not found") || has("nouser") || has("no user") || has("invalid") {
        return Err(ResolveError::NotFound(format!(
            "PandaTV 未找到该直播间{suffix}"
        )));
    }
    Err(ResolveError::UpstreamChanged(format!(
        "PandaTV 播放接口返回错误{suffix}"
    )))
}

fn missing_playlist_error(value: &Value, what: &str) -> ResolveError {
    let message = panda_platform_message(value);
    if message.is_empty() {
        ResolveError::UpstreamChanged(format!("PandaTV 播放接口响应缺少 {what}"))
    } else {
        ResolveError::UpstreamChanged(format!(
            "PandaTV 播放接口响应缺少 {what}（平台提示：{message}）"
        ))
    }
}

/// Parses a `/v1/live/play` response.
fn parse_play_response(value: &Value) -> Result<PandaPlayOutcome, ResolveError> {
    // `errorData` is normally an object with `code` (e.g. needAdult / castEnd), but the API also
    // uses an empty array when there is no error. Only a non-empty object is an error.
    if let Some(error_data) = value.get("errorData").and_then(Value::as_object) {
        let code = error_data
            .get("code")
            .and_then(value_to_string)
            .map(|s| sanitize_platform_text(&s))
            .unwrap_or_default();
        let error_message = error_data
            .get("message")
            .and_then(Value::as_str)
            .map(sanitize_platform_text)
            .unwrap_or_default();
        let top_message = panda_platform_message(value);
        let message = if error_message.is_empty() {
            top_message
        } else {
            error_message
        };
        if !code.is_empty() || !message.is_empty() {
            if code.eq_ignore_ascii_case("needCoinPurchase") {
                let coin = error_data.get("coin").and_then(value_to_string).unwrap_or_default();
                let info = error_data.get("info");
                let need = info.and_then(|v| v.get("needCoin")).and_then(value_to_string).unwrap_or_else(|| coin.clone());
                let have = info.and_then(|v| v.get("coinHave")).and_then(value_to_string).unwrap_or_default();
                return Err(ResolveError::PaidRoom(format!(
                    "该直播间为付费房间，当前账号平台货币不足（需要 {need}，当前 {have}）"
                )));
            }
            if code.eq_ignore_ascii_case("needUnlimitItem") {
                return Err(ResolveError::RoomFull(
                    "该直播间当前人数已满员，需要满房入场券；人数下降后会自动重新检测并恢复".into(),
                ));
            }
            return classify_play_error(&code, &message);
        }
    }

    let Some(playlist) = value.get("PlayList").and_then(Value::as_object) else {
        return Err(missing_playlist_error(value, "PlayList"));
    };
    let Some(hls) = playlist.get("hls").and_then(Value::as_array) else {
        return Err(missing_playlist_error(value, "PlayList.hls"));
    };
    let Some(first) = hls.first() else {
        return Err(missing_playlist_error(value, "PlayList.hls[0]"));
    };
    let Some(raw_url) = first.get("url").and_then(Value::as_str).map(str::trim) else {
        return Err(missing_playlist_error(value, "PlayList.hls[0].url"));
    };
    if raw_url.is_empty() {
        return Err(ResolveError::UpstreamChanged(
            "PandaTV 播放接口返回的 PlayList.hls[0].url 为空".into(),
        ));
    }
    if !is_http_url(raw_url) {
        return Err(ResolveError::UpstreamChanged(
            "PandaTV 播放接口返回的 HLS 地址格式无效".into(),
        ));
    }
    Ok(PandaPlayOutcome::Stream {
        url: raw_url.to_string(),
    })
}

// -------------------------------------------------------------------------------------------------
// Master playlist handling
// -------------------------------------------------------------------------------------------------

/// Parses `BANDWIDTH` from an `#EXT-X-STREAM-INF` attribute list; `AVERAGE-BANDWIDTH` is used only
/// when `BANDWIDTH` is absent. Returns 0 when neither is present/valid.
fn parse_bandwidth(attributes: &str) -> u64 {
    let mut average: Option<u64> = None;
    for part in attributes.split(',') {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim().trim_matches('"');
        if key.eq_ignore_ascii_case("BANDWIDTH") {
            if let Ok(parsed) = value.parse::<u64>() {
                return parsed;
            }
        } else if key.eq_ignore_ascii_case("AVERAGE-BANDWIDTH") {
            if let Ok(parsed) = value.parse::<u64>() {
                average = Some(parsed);
            }
        }
    }
    average.unwrap_or(0)
}

/// Picks the highest-bandwidth variant from an HLS master playlist, resolving relative URIs
/// against `master_url`. Returns `None` for media playlists (no `#EXT-X-STREAM-INF`) or malformed
/// input, in which case the caller keeps the master URL returned by the API.
fn pick_highest_bandwidth_variant(master_url: &str, playlist: &str) -> Option<String> {
    let base = url::Url::parse(master_url).ok()?;
    if !matches!(base.scheme(), "http" | "https") {
        return None;
    }
    let mut pending_bandwidth: Option<u64> = None;
    let mut best: Option<(u64, String)> = None;

    for raw_line in playlist.lines() {
        let line = raw_line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() {
            continue;
        }
        if let Some(attributes) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending_bandwidth = Some(parse_bandwidth(attributes));
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let Some(bandwidth) = pending_bandwidth.take() else {
            continue;
        };
        let Ok(joined) = base.join(line) else {
            continue;
        };
        if !matches!(joined.scheme(), "http" | "https") || joined.host_str().is_none() {
            continue;
        }
        let candidate = joined.to_string();
        if best.as_ref().map(|(best_bw, _)| bandwidth > *best_bw).unwrap_or(true) {
            best = Some((bandwidth, candidate));
        }
    }
    best.map(|(_, url)| url)
}

/// Best-effort master-playlist refinement. Any network/parse problem keeps the master URL, which
/// is itself a playable HLS playlist.
async fn resolve_media_url(ctx: &ResolveContext, master_url: &str) -> String {
    let include_cookie = host_is_pandalive(master_url);
    let Ok(builder) = with_panda_headers(ctx, ctx.http.get(master_url), include_cookie) else {
        return master_url.to_string();
    };
    let Ok(response) = builder.send().await else {
        return master_url.to_string();
    };
    if !response.status().is_success() {
        return master_url.to_string();
    }
    let Ok(text) = response.text().await else {
        return master_url.to_string();
    };
    pick_highest_bandwidth_variant(master_url, &text).unwrap_or_else(|| master_url.to_string())
}

fn panda_stream_headers() -> Vec<(String, String)> {
    vec![
        ("Referer".to_string(), SITE_REFERER.to_string()),
        ("Origin".to_string(), SITE_ORIGIN.to_string()),
        ("User-Agent".to_string(), DESKTOP_UA.to_string()),
    ]
}

// -------------------------------------------------------------------------------------------------
// Resolution
// -------------------------------------------------------------------------------------------------

fn resolve_user_id(room: &Room) -> Result<String, ResolveError> {
    let key = room.room_key.trim();
    if is_valid_user_id(key) {
        return Ok(key.to_string());
    }
    // Tolerate rooms persisted before room_key normalisation (e.g. room_key holding a full URL or
    // `{id}?pwd=...`): recover the id from the stored input URL.
    user_id_from_input_url(&room.input_url).ok_or_else(|| {
        ResolveError::InvalidInput("PandaTV 主播 ID 无效，无法解析房间标识".into())
    })
}

fn room_password(room: &Room) -> String {
    // `pwd` lives in the canonical input_url; room_key intentionally stays the plain user id.
    extract_pwd_from_url(&room.input_url)
        .or_else(|| {
            if room.room_key.contains('?') {
                extract_pwd_from_url(&room.room_key)
            } else {
                None
            }
        })
        .unwrap_or_default()
}

async fn resolve_room(ctx: &ResolveContext, room: &Room) -> Result<RoomResolution, ResolveError> {
    let user_id = resolve_user_id(room)?;
    let password = room_password(room);

    // 1) Broadcaster info + live status. `info=media fanGrade` is what the web player sends and
    //    what DouyinLiveRecorder sends; `media` is only present while live.
    let member_form = encode_form(&[("userId", user_id.as_str()), ("info", "media fanGrade")]);
    let (member_status, member_value) = post_panda_form(ctx, API_MEMBER_BJ, &member_form, "主播信息").await?;
    check_panda_status(member_status, "主播信息")?;
    let member = parse_member_response(&member_value, &user_id)?;
    if !member.is_live {
        return Ok(offline_resolution(&member));
    }

    // 2) Watch request. The password only ever appears URL-encoded in the form body.
    let play_form = encode_form(&[
        ("action", "watch"),
        ("userId", user_id.as_str()),
        ("password", password.as_str()),
        ("shareLinkType", ""),
    ]);
    let (play_status, play_value) = post_panda_form(ctx, API_LIVE_PLAY, &play_form, "播放").await?;
    check_panda_status(play_status, "播放")?;

    match parse_play_response(&play_value)? {
        PandaPlayOutcome::Ended => Ok(offline_resolution(&member)),
        PandaPlayOutcome::Stream { url: master_url } => {
            let media_url = resolve_media_url(ctx, &master_url).await;
            let stream = StreamInfo {
                url: media_url,
                protocol: StreamProtocol::Hls,
                headers: panda_stream_headers(),
                // PandaTV exposes one adaptive HLS ladder; the highest-bandwidth variant is the
                // closest equivalent of the source quality, so the app's quality enum is ignored.
                quality_label: "原画".to_string(),
            };
            Ok(RoomResolution {
                live: true,
                anchor_name: member.anchor_name,
                title: member.title,
                cover_url: member.cover_url,
                stream: Some(stream),
                notice: None,
                cookie_updates: Vec::new(),
            })
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Tests (offline only; no network access)
// -------------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn offline_member_json() -> Value {
        json!({
            "runningMission": false,
            "bjInfo": {
                "idx": 26803,
                "id": "demo",
                "idMasking": "demo",
                "nick": "测试主播",
                "thumbUrl": "https://cdn.example/upload/noimg/user/noimg_F1.jpg",
                "channelTitle": "测试主播的直播间",
                "channelDesc": "这里是频道简介",
                "isBJ": "N",
                "globalYN": "N"
            },
            "result": true,
            "message": "",
            "userIp": "127.0.0.1"
        })
    }

    fn live_member_json() -> Value {
        let mut value = offline_member_json();
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "media".into(),
                json!({
                    "code": "29473338_2026121953adffb94abcd23b",
                    "title": "今晚的直播标题",
                    "userId": "demo",
                    "userNick": "测试主播",
                    "isAdult": false,
                    "isPw": false,
                    "isLive": true,
                    "thumbUrl": "https://cdn.example/thumbnails/live.jpg"
                }),
            );
        }
        value
    }

    #[test]
    fn parse_input_accepts_canonical_links_and_preserves_pwd() {
        let resolver = PandatvResolver::new();
        assert_eq!(resolver.platform(), Platform::Pandatv);

        let parsed = resolver.parse_input("https://www.pandalive.co.kr/play/demo").unwrap();
        assert_eq!(parsed.platform, Platform::Pandatv);
        assert_eq!(parsed.room_key, "demo");
        assert_eq!(parsed.canonical_url, "https://www.pandalive.co.kr/play/demo");

        for input in [
            "https://pandalive.co.kr/play/demo",
            "http://www.pandalive.co.kr/play/demo/",
            "www.pandalive.co.kr/play/demo",
            "pandalive.co.kr/play/demo?utm_source=x&pwd=",
            "https://www.pandalive.co.kr/play/demo?utm_source=x#frag",
        ] {
            let parsed = resolver.parse_input(input).unwrap_or_else(|e| panic!("{input}: {e}"));
            assert_eq!(parsed.room_key, "demo");
            assert_eq!(
                parsed.canonical_url, "https://www.pandalive.co.kr/play/demo",
                "input {input}"
            );
        }

        let parsed = resolver
            .parse_input("https://pandalive.co.kr/play/demo/?pwd=1234&utm_source=x")
            .unwrap();
        assert_eq!(parsed.room_key, "demo");
        assert_eq!(parsed.canonical_url, "https://www.pandalive.co.kr/play/demo?pwd=1234");

        let parsed = resolver
            .parse_input("www.pandalive.co.kr/play/BJ_Name-01?pwd=a%26b%3Dc")
            .unwrap();
        assert_eq!(parsed.room_key, "BJ_Name-01");
        assert_eq!(
            parsed.canonical_url,
            "https://www.pandalive.co.kr/play/BJ_Name-01?pwd=a%26b%3Dc"
        );
    }

    #[test]
    fn parse_input_rejects_invalid_links_and_ids() {
        let resolver = PandatvResolver::new();
        let long_id = "a".repeat(MAX_USER_ID_LEN + 1);
        let long_pwd = "p".repeat(MAX_PWD_CHARS + 1);
        let cases = [
            String::new(),
            "   ".into(),
            "https://www.pandalive.co.kr/".into(),
            "https://www.pandalive.co.kr/play/".into(),
            "https://www.pandalive.co.kr/play/demo/extra".into(),
            "https://www.pandalive.co.kr/channel/demo".into(),
            "https://www.pandalive.co.kr/play/한글".into(),
            "https://www.pandalive.co.kr/play/demo%20name".into(),
            "https://www.pandalive.co.kr/play/demo%2Fname".into(),
            "https://www.pandalive.co.kr/play/..".into(),
            "https://www.pandalive.co.kr/play/...".into(),
            "https://www.pandalive.co.kr/play/a%2Eb".into(),
            "https://example.com/play/demo".into(),
            "https://api.pandalive.co.kr/play/demo".into(),
            "ftp://www.pandalive.co.kr/play/demo".into(),
            "https://user:pass@www.pandalive.co.kr/play/demo".into(),
            format!("https://www.pandalive.co.kr/play/{long_id}"),
            format!("https://www.pandalive.co.kr/play/demo?pwd={long_pwd}"),
            "https://www.pandalive.co.kr/play/demo?pwd=bad%0Avalue".into(),
        ];
        for input in cases {
            let err = resolver.parse_input(&input).expect_err(&input);
            assert!(
                matches!(err, ResolveError::InvalidInput(_)),
                "input {input:?} should be invalid input, got {err:?}"
            );
        }
    }

    #[test]
    fn parse_input_accepts_reasonable_id_characters() {
        let resolver = PandatvResolver::new();
        for id in ["a", "BJ_Name-01", "user.name", "_under", "12345"] {
            let input = format!("https://www.pandalive.co.kr/play/{id}");
            let parsed = resolver.parse_input(&input).unwrap_or_else(|e| panic!("{input}: {e}"));
            assert_eq!(parsed.room_key, id);
            assert_eq!(parsed.canonical_url, format!("https://www.pandalive.co.kr/play/{id}"));
        }
    }

    #[test]
    fn pwd_is_extracted_from_input_url_not_room_key() {
        assert_eq!(
            extract_pwd_from_url("https://www.pandalive.co.kr/play/demo?pwd=1234").as_deref(),
            Some("1234")
        );
        assert_eq!(
            extract_pwd_from_url("www.pandalive.co.kr/play/demo?foo=1&pwd=a%26b%3Dc").as_deref(),
            Some("a&b=c")
        );
        assert_eq!(extract_pwd_from_url("https://www.pandalive.co.kr/play/demo?pwd="), None);
        assert_eq!(extract_pwd_from_url("https://www.pandalive.co.kr/play/demo"), None);
        assert_eq!(extract_pwd_from_url("not a url at all"), None);
        assert_eq!(extract_pwd_from_url(""), None);

        let mut room = test_room("demo", "https://www.pandalive.co.kr/play/demo?pwd=s3cret");
        assert_eq!(room_password(&room), "s3cret");
        room.room_key = "demo".into();
        assert_eq!(room_password(&room), "s3cret");
        room.input_url = "https://www.pandalive.co.kr/play/demo".into();
        assert_eq!(room_password(&room), "");
    }

    fn test_room(room_key: &str, input_url: &str) -> Room {
        Room {
            id: 1,
            platform: Platform::Pandatv,
            input_url: input_url.to_string(),
            room_key: room_key.to_string(),
            alias: String::new(),
            quality: crate::models::Quality::Origin,
            enabled: true,
            auto_record: true,
            anchor_name: String::new(),
            title: String::new(),
            cover_url: String::new(),
            media: Default::default(),
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn form_encoding_matches_panda_api_contract() {
        assert_eq!(
            encode_form(&[("userId", "demo"), ("info", "media fanGrade")]),
            "userId=demo&info=media+fanGrade"
        );
        assert_eq!(
            encode_form(&[
                ("action", "watch"),
                ("userId", "demo"),
                ("password", "p@ss & word=1"),
                ("shareLinkType", ""),
            ]),
            "action=watch&userId=demo&password=p%40ss+%26+word%3D1&shareLinkType="
        );
    }

    #[test]
    fn member_offline_is_detected_and_metadata_extracted() {
        let member = parse_member_response(&offline_member_json(), "demo").unwrap();
        assert!(!member.is_live);
        assert_eq!(member.anchor_name, "测试主播-demo");
        assert_eq!(member.title, "测试主播的直播间");
        assert_eq!(
            member.cover_url.as_deref(),
            Some("https://cdn.example/upload/noimg/user/noimg_F1.jpg")
        );
        let res = offline_resolution(&member);
        assert!(!res.live);
        assert_eq!(res.anchor_name, "测试主播-demo");
        assert_eq!(res.title, "测试主播的直播间");
        assert!(res.stream.is_none());
    }

    #[test]
    fn member_live_requires_non_null_media_and_prefers_media_title_thumbnail() {
        let member = parse_member_response(&live_member_json(), "demo").unwrap();
        assert!(member.is_live);
        assert_eq!(member.anchor_name, "测试主播-demo");
        assert_eq!(member.title, "今晚的直播标题");
        assert_eq!(member.cover_url.as_deref(), Some("https://cdn.example/thumbnails/live.jpg"));

        // DLR checks key presence; a null media value is semantically "no broadcast" and treated
        // as offline here.
        let mut null_media = offline_member_json();
        null_media.as_object_mut().unwrap().insert("media".into(), Value::Null);
        let member = parse_member_response(&null_media, "demo").unwrap();
        assert!(!member.is_live);

        // Missing id falls back to the requested id; missing nick uses the id alone.
        let mut no_nick = offline_member_json();
        no_nick["bjInfo"].as_object_mut().unwrap().remove("nick");
        let member = parse_member_response(&no_nick, "demo").unwrap();
        assert_eq!(member.anchor_name, "demo");

        let mut numeric_id = offline_member_json();
        numeric_id["bjInfo"]["id"] = json!(26803);
        let member = parse_member_response(&numeric_id, "demo").unwrap();
        assert_eq!(member.anchor_name, "测试主播-26803");

        // Title falls back through channelTitle -> channelDesc -> nick.
        let mut no_title = offline_member_json();
        no_title["bjInfo"].as_object_mut().unwrap().remove("channelTitle");
        let member = parse_member_response(&no_title, "demo").unwrap();
        assert_eq!(member.title, "这里是频道简介");
        let mut bare = offline_member_json();
        let bj = bare["bjInfo"].as_object_mut().unwrap();
        bj.remove("channelTitle");
        bj.remove("channelDesc");
        bj.remove("thumbUrl");
        let member = parse_member_response(&bare, "demo").unwrap();
        assert_eq!(member.title, "测试主播");
        assert!(member.cover_url.is_none());
    }

    #[test]
    fn member_missing_bj_info_is_classified_with_platform_message() {
        // Real shape of an unknown user: HTTP 400 with result=false and a Korean message.
        let missing = json!({"result": false, "message": "유저 정보가 없습니다.", "userIp": "127.0.0.1"});
        let err = parse_member_response(&missing, "nobody").unwrap_err();
        assert!(matches!(err, ResolveError::NotFound(_)), "{err:?}");
        let text = err.to_string();
        assert!(text.contains("유저 정보가 없습니다."), "{text}");

        let auth = json!({"result": false, "message": "로그인이 필요합니다.", "errorData": {"code": "needLogin"}});
        assert!(matches!(parse_member_response(&auth, "demo").unwrap_err(), ResolveError::AuthRequired(_)));
        let adult = json!({"result": false, "message": "성인 인증이 필요합니다.", "errorData": {"code": "needAdult"}});
        assert!(matches!(parse_member_response(&adult, "demo").unwrap_err(), ResolveError::AuthRequired(_)));
        let rate = json!({"result": false, "message": "Too many requests"});
        assert!(matches!(parse_member_response(&rate, "demo").unwrap_err(), ResolveError::RateLimited(_)));
        let region = json!({"result": false, "message": "지역 제한", "errorData": {"code": "regionBlock"}});
        assert!(matches!(parse_member_response(&region, "demo").unwrap_err(), ResolveError::RegionBlocked(_)));

        let empty = json!({"result": false});
        assert!(matches!(parse_member_response(&empty, "demo").unwrap_err(), ResolveError::UpstreamChanged(_)));
        let no_message = json!({"result": false, "errorData": []});
        assert!(matches!(parse_member_response(&no_message, "demo").unwrap_err(), ResolveError::UpstreamChanged(_)));
        let weird = json!({"result": false, "message": "알 수 없는 오류"});
        let err = parse_member_response(&weird, "demo").unwrap_err();
        assert!(matches!(err, ResolveError::NotFound(_)), "{err:?}");
        assert!(err.to_string().contains("알 수 없는 오류"));

        // bjInfo exists but is not an object / lacks both identity fields.
        assert!(matches!(parse_member_response(&json!({"bjInfo": null}), "demo").unwrap_err(), ResolveError::UpstreamChanged(_)));
        assert!(matches!(parse_member_response(&json!({"bjInfo": {}}), "demo").unwrap_err(), ResolveError::UpstreamChanged(_)));
        assert!(matches!(parse_member_response(&json!([]), "demo").unwrap_err(), ResolveError::UpstreamChanged(_)));
    }

    #[test]
    fn play_success_returns_first_hls_url() {
        let value = json!({
            "result": true,
            "message": "시청이 시작되었습니다.",
            "PlayList": {
                "size": 1,
                "hls": [{"name": "자동", "sort": 1, "url": "https://cdn.example/live/master.m3u8?token=abc"}],
                "hls2": [],
                "whip": []
            }
        });
        assert_eq!(
            parse_play_response(&value).unwrap(),
            PandaPlayOutcome::Stream { url: "https://cdn.example/live/master.m3u8?token=abc".into() }
        );
    }

    #[test]
    fn play_need_adult_returns_exact_auth_required_message() {
        let value = json!({
            "result": false,
            "message": "성인 인증이 필요합니다.",
            "errorData": {"code": "needAdult"}
        });
        let err = parse_play_response(&value).unwrap_err();
        match err {
            ResolveError::AuthRequired(message) => {
                assert_eq!(message, "该房间需要登录 Cookie 进行成人验证");
            }
            other => panic!("expected AuthRequired, got {other:?}"),
        }
    }

    #[test]
    fn play_other_errors_are_classified() {
        // Real offline response shape: HTTP 400 with errorData.code = castEnd.
        let ended = json!({
            "result": false,
            "message": "종료되었거나 확인할 수 없는 방송입니다.\n다시 시도해 주세요.",
            "errorData": {"code": "castEnd"},
            "userIp": "127.0.0.1"
        });
        assert_eq!(parse_play_response(&ended).unwrap(), PandaPlayOutcome::Ended);

        let login = json!({"result": false, "message": "로그인 후 이용 가능합니다.", "errorData": {"code": "needLogin"}});
        let err = parse_play_response(&login).unwrap_err();
        assert!(matches!(err, ResolveError::AuthRequired(_)), "{err:?}");
        assert!(!err.to_string().contains("needAdult"));

        let password = json!({"result": false, "message": "비밀번호가 필요합니다.", "errorData": {"code": "needPassword"}});
        let err = parse_play_response(&password).unwrap_err();
        assert!(matches!(err, ResolveError::AuthRequired(_)), "{err:?}");
        assert!(err.to_string().contains("?pwd="), "{err}");

        let paid = json!({
            "result": false,
            "message": "하트 130개가 부족합니다.",
            "errorData": {
                "code": "needCoinPurchase",
                "coin": 130,
                "info": {"coin": 130, "needCoin": 130, "coinHave": 0}
            }
        });
        let err = parse_play_response(&paid).unwrap_err();
        assert!(matches!(err, ResolveError::PaidRoom(_)), "{err:?}");
        assert!(err.to_string().contains("130"));

        let full = json!({
            "result": false,
            "message": "보유한 풀방입장권이 없습니다.",
            "errorData": {"code": "needUnlimitItem"}
        });
        let err = parse_play_response(&full).unwrap_err();
        assert!(matches!(err, ResolveError::RoomFull(_)), "{err:?}");

        let region = json!({"result": false, "message": "해외에서는 시청할 수 없습니다.", "errorData": {"code": "regionBlock"}});
        assert!(matches!(parse_play_response(&region).unwrap_err(), ResolveError::RegionBlocked(_)));

        let limited = json!({"result": false, "message": "too many requests", "errorData": {"code": "rateLimit"}});
        assert!(matches!(parse_play_response(&limited).unwrap_err(), ResolveError::RateLimited(_)));

        let blocked = json!({"result": false, "message": "Forbidden", "errorData": {"code": "blocked"}});
        assert!(matches!(parse_play_response(&blocked).unwrap_err(), ResolveError::RiskControlled(_)));

        let not_found = json!({"result": false, "message": "not found", "errorData": {"code": "notFound"}});
        assert!(matches!(parse_play_response(&not_found).unwrap_err(), ResolveError::NotFound(_)));

        let unknown = json!({"result": false, "message": "알 수 없는 오류", "errorData": {"code": "mysteryCode"}});
        let err = parse_play_response(&unknown).unwrap_err();
        assert!(matches!(err, ResolveError::UpstreamChanged(_)), "{err:?}");
        assert!(err.to_string().contains("mysteryCode"));
        assert!(err.to_string().contains("알 수 없는 오류"));
    }

    #[test]
    fn play_missing_or_malformed_playlist_is_upstream_changed() {
        // errorData is an empty array (not an error) but PlayList is missing: include platform message.
        let missing = json!({"result": false, "message": "잠시 후 다시 시도해 주세요.", "errorData": []});
        let err = parse_play_response(&missing).unwrap_err();
        assert!(matches!(err, ResolveError::UpstreamChanged(_)), "{err:?}");
        assert!(err.to_string().contains("PlayList"));
        assert!(err.to_string().contains("잠시 후 다시 시도해 주세요."));

        for value in [
            json!({"result": true}),
            json!({"result": true, "PlayList": null}),
            json!({"result": true, "PlayList": []}),
            json!({"result": true, "PlayList": {}}),
            json!({"result": true, "PlayList": {"hls": null}}),
            json!({"result": true, "PlayList": {"hls": {}}}),
            json!({"result": true, "PlayList": {"hls": []}}),
            json!({"result": true, "PlayList": {"hls": [null]}}),
            json!({"result": true, "PlayList": {"hls": [{}]}}),
            json!({"result": true, "PlayList": {"hls": [{"url": ""}]}}),
            json!({"result": true, "PlayList": {"hls": [{"url": "   "}]}}),
            json!({"result": true, "PlayList": {"hls": [{"url": "not a url"}]}}),
            json!({"result": true, "PlayList": {"hls": [{"url": "ftp://cdn.example/a.m3u8"}]}}),
            json!({"result": true, "PlayList": {"hls": [{"url": 123}]}}),
            json!([]),
        ] {
            let err = parse_play_response(&value).unwrap_err();
            assert!(
                matches!(err, ResolveError::UpstreamChanged(_)),
                "value {value} should be UpstreamChanged, got {err:?}"
            );
        }
    }

    #[test]
    fn master_playlist_picks_highest_bandwidth_and_resolves_relative_uris() {
        let master = concat!(
            "#EXTM3U\r\n",
            "#EXT-X-SESSION-DATA:DATA-ID=\"NODE\",VALUE=\"example\"\r\n",
            "#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"720p\",NAME=\"720p\",AUTOSELECT=YES\r\n",
            "#EXT-X-STREAM-INF:BANDWIDTH=3422999,RESOLUTION=1280x720,CODECS=\"avc1.4D4020,mp4a.40.2\",VIDEO=\"720p\"\r\n",
            "https://cdn.example/720p/index.m3u8?token=abc\r\n",
            "#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=1000000,CODECS=\"avc1.4D401F,mp4a.40.2\"\r\n",
            "low/index.m3u8\r\n",
            "#EXT-X-STREAM-INF:BANDWIDTH=8498062,RESOLUTION=1920x1080,CODECS=\"avc1.64002A,mp4a.40.2\"\r\n",
            "https://cdn.example/1080p/index.m3u8?token=abc\r\n",
        );
        assert_eq!(
            pick_highest_bandwidth_variant("https://cdn.example/live/master.m3u8?token=master", master).as_deref(),
            Some("https://cdn.example/1080p/index.m3u8?token=abc")
        );

        // Relative and root-relative URIs are resolved against the master URL.
        let relative = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100\nlow/index.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=900\n/hls/high/index.m3u8?x=1\n";
        assert_eq!(
            pick_highest_bandwidth_variant("https://cdn.example/live/master.m3u8?token=t", relative).as_deref(),
            Some("https://cdn.example/hls/high/index.m3u8?x=1")
        );

        // AVERAGE-BANDWIDTH is only a fallback when BANDWIDTH is missing.
        let average_only = "#EXTM3U\n#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=2000000\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=3000000\nhigh.m3u8\n";
        assert_eq!(
            pick_highest_bandwidth_variant("https://cdn.example/live/master.m3u8", average_only).as_deref(),
            Some("https://cdn.example/live/high.m3u8")
        );
    }

    #[test]
    fn master_playlist_without_variants_or_malformed_returns_none() {
        // Media playlist: no EXT-X-STREAM-INF -> keep master URL.
        let media = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXTINF:6.0,\nseg1.ts\n#EXTINF:6.0,\nseg2.ts\n";
        assert_eq!(pick_highest_bandwidth_variant("https://cdn.example/live/master.m3u8", media), None);
        assert_eq!(pick_highest_bandwidth_variant("https://cdn.example/live/master.m3u8", ""), None);
        assert_eq!(pick_highest_bandwidth_variant("https://cdn.example/live/master.m3u8", "not a playlist"), None);
        assert_eq!(pick_highest_bandwidth_variant("not a url", "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\na.m3u8\n"), None);
        assert_eq!(pick_highest_bandwidth_variant("ftp://cdn.example/master.m3u8", "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\na.m3u8\n"), None);
        // STREAM-INF with a non-http URI (e.g. javascript:) is ignored.
        let bad = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100\njavascript:alert(1)\n#EXT-X-STREAM-INF:BANDWIDTH=50\nhttps://cdn.example/ok.m3u8\n";
        assert_eq!(
            pick_highest_bandwidth_variant("https://cdn.example/master.m3u8", bad).as_deref(),
            Some("https://cdn.example/ok.m3u8")
        );
    }

    #[test]
    fn resolve_helpers_use_room_key_and_input_url() {
        let mut room = test_room("demo", "https://www.pandalive.co.kr/play/demo?pwd=1234");
        assert_eq!(resolve_user_id(&room).unwrap(), "demo");
        assert_eq!(room_password(&room), "1234");

        // Fallback when room_key was not normalised.
        room.room_key = "https://www.pandalive.co.kr/play/demo?pwd=1234".into();
        assert_eq!(resolve_user_id(&room).unwrap(), "demo");
        assert_eq!(room_password(&room), "1234");

        // Missing/invalid identifiers are rejected without touching the network.
        room.room_key = String::new();
        room.input_url = "https://example.com/play/demo".into();
        assert!(matches!(resolve_user_id(&room).unwrap_err(), ResolveError::InvalidInput(_)));
        room.input_url = "https://www.pandalive.co.kr/play/bad%20id".into();
        assert!(matches!(resolve_user_id(&room).unwrap_err(), ResolveError::InvalidInput(_)));
    }

    #[test]
    fn cookie_is_only_attached_for_pandalive_hosts() {
        assert!(host_is_pandalive("https://api.pandalive.co.kr/v1/member/bj"));
        assert!(host_is_pandalive("https://www.pandalive.co.kr/live/a.m3u8"));
        assert!(host_is_pandalive("https://cdn.pandalive.co.kr/a.m3u8"));
        assert!(!host_is_pandalive("https://ffdced10e5f6.us-west-2.playback.live-video.net/master.m3u8"));
        assert!(!host_is_pandalive("https://pandalive.co.kr.evil.example/a.m3u8"));
        assert!(!host_is_pandalive("not a url"));
    }

    #[test]
    fn stream_headers_include_origin_referer_and_ua_but_no_cookie() {
        let headers = panda_stream_headers();
        let get = |name: &str| {
            headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("Referer"), Some("https://www.pandalive.co.kr/"));
        assert_eq!(get("Origin"), Some("https://www.pandalive.co.kr"));
        assert_eq!(get("User-Agent"), Some(DESKTOP_UA));
        assert!(get("Cookie").is_none());
    }
}
