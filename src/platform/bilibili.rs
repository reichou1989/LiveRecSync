//! Bilibili live (live.bilibili.com) resolver.
//!
//! Resolution flow (all network I/O goes through the shared `ResolveContext::http`):
//!   1. `room_init` maps a short room id to the real room id / uid and reports the live status.
//!   2. `Master/info` and `getH5InfoByRoom` are best-effort metadata (anchor, title, cover).
//!   3. When live, `getRoomPlayInfo` is asked for HLS/FLV streams; HLS is preferred, but only
//!      TS-copy-compatible codecs (H.264/AVC and H.265/HEVC) are considered. AV1 or unknown
//!      codecs are skipped: muxing them into MPEG-TS yields broken/audio-only recordings.
//!   4. If v2 is unusable, `playUrl` (FLV `durl`) is used as a fallback.
//!
//! Security: the configured Cookie is only sent to Bilibili API endpoints. It is never logged,
//! never embedded in error messages and never copied into `StreamInfo.headers` (which may be
//! serialized or handed to FFmpeg).

use async_trait::async_trait;
use reqwest::header::{HeaderValue, ACCEPT, ACCEPT_LANGUAGE, COOKIE, ORIGIN, REFERER, USER_AGENT};
use reqwest::RequestBuilder;
use serde_json::Value;

use super::{
    normalize_url, ParsedInput, PlatformResolver, ResolveContext, ResolveError, RoomResolution, StreamInfo,
    StreamProtocol, DESKTOP_UA,
};
use crate::models::{Platform, Quality, Room};

const LIVE_HOST: &str = "live.bilibili.com";
const LIVE_ORIGIN: &str = "https://live.bilibili.com";
const LIVE_REFERER: &str = "https://live.bilibili.com/";

const API_ROOM_INIT: &str = "https://api.live.bilibili.com/room/v1/Room/room_init";
const API_MASTER_INFO: &str = "https://api.live.bilibili.com/live_user/v1/Master/info";
const API_H5_INFO: &str = "https://api.live.bilibili.com/xlive/web-room/v1/index/getH5InfoByRoom";
const API_PLAY_INFO: &str = "https://api.live.bilibili.com/xlive/web-room/v2/index/getRoomPlayInfo";
const API_PLAY_URL: &str = "https://api.live.bilibili.com/room/v1/Room/playUrl";

/// Bilibili live room resolver.
#[derive(Debug, Default, Clone, Copy)]
pub struct BilibiliResolver;

impl BilibiliResolver {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl PlatformResolver for BilibiliResolver {
    fn platform(&self) -> Platform {
        Platform::Bilibili
    }

    fn parse_input(&self, input: &str) -> Result<ParsedInput, ResolveError> {
        parse_bilibili_input(input)
    }

    async fn resolve(&self, ctx: &ResolveContext, room: &Room) -> Result<RoomResolution, ResolveError> {
        resolve_room(ctx, room).await
    }
}

// -------------------------------------------------------------------------------------------------
// Input parsing
// -------------------------------------------------------------------------------------------------

/// Accepts `https://live.bilibili.com/{id}` (query / trailing slash allowed, http and missing scheme
/// tolerated) and a pure numeric room id. Short ids are passed through as-is; `room_init` maps them
/// to the real room id.
fn parse_bilibili_input(input: &str) -> Result<ParsedInput, ResolveError> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err(ResolveError::InvalidInput(
            "B站直播间链接或房间号不能为空".into(),
        ));
    }

    if raw.bytes().all(|b| b.is_ascii_digit()) {
        let id = raw
            .parse::<u64>()
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(|| ResolveError::InvalidInput("B站房间号必须是正整数".into()))?;
        return Ok(ParsedInput {
            platform: Platform::Bilibili,
            room_key: id.to_string(),
            canonical_url: format!("{LIVE_ORIGIN}/{id}"),
        });
    }

    let url = normalize_url(raw).map_err(|_| {
        ResolveError::InvalidInput("B站直播间链接格式不正确，应形如 https://live.bilibili.com/123".into())
    })?;
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host != LIVE_HOST {
        let is_short = ["b23.tv", "bili2233.cn"].iter().any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")));
        if is_short {
            return Err(ResolveError::ShortLinkUnsupported(
                "检测到B站分享短链，暂不支持自动解析。请打开直播间后复制地址栏链接，或使用 https://live.bilibili.com/[房间号] 添加直播间。".into(),
            ));
        }
        return Err(ResolveError::InvalidInput("B站直播链接的域名应为 live.bilibili.com".into()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ResolveError::InvalidInput(
            "B站直播间链接不应包含用户名或密码".into(),
        ));
    }

    // The path must be exactly one numeric segment. One trailing slash is tolerated; query and
    // fragment are ignored (they never identify the room on Bilibili).
    let path = url.path();
    let trimmed = path.strip_prefix('/').unwrap_or(path);
    let trimmed = trimmed.strip_suffix('/').unwrap_or(trimmed);
    let id_part = if trimmed.is_empty() || trimmed.contains('/') {
        ""
    } else {
        trimmed
    };
    if id_part.is_empty() || !id_part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ResolveError::InvalidInput(
            "B站直播间链接应形如 https://live.bilibili.com/123".into(),
        ));
    }
    let id = id_part
        .parse::<u64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| ResolveError::InvalidInput("B站房间号必须是正整数".into()))?;

    Ok(ParsedInput {
        platform: Platform::Bilibili,
        room_key: id.to_string(),
        canonical_url: format!("{LIVE_ORIGIN}/{id}"),
    })
}

// -------------------------------------------------------------------------------------------------
// Quality mapping
// -------------------------------------------------------------------------------------------------

/// Maps the app's requested quality to Bilibili's `qn` value (same mapping as DouyinLiveRecorder).
fn requested_qn(quality: Quality) -> u32 {
    match quality {
        Quality::Origin => 10000,
        Quality::Bluray => 400,
        Quality::Ultra => 250,
        Quality::Hd => 150,
        Quality::Sd => 80,
        Quality::Smooth => 80,
    }
}

/// Human readable Chinese label for the qn actually returned by Bilibili.
fn qn_label(qn: u32) -> String {
    match qn {
        30000 => "杜比".to_string(),
        20000 => "4K".to_string(),
        15000 => "2K".to_string(),
        10000 => "原画".to_string(),
        400 => "蓝光".to_string(),
        250 => "超清".to_string(),
        150 => "高清".to_string(),
        80 => "流畅".to_string(),
        other => format!("清晰度 {other}"),
    }
}

// -------------------------------------------------------------------------------------------------
// Small, panic-free JSON helpers
// -------------------------------------------------------------------------------------------------

fn json_i64(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok())),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn json_u64(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_i64().and_then(|i| u64::try_from(i).ok()))
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite() && *f >= 0.0 && f.fract() == 0.0)
                    .map(|f| f as u64)
            }),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn json_bool(value: Option<&Value>) -> Option<bool> {
    match value? {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_i64().map(|i| i != 0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        },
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

/// Sanitised platform message for user-facing errors. Control characters are removed and the
/// length is capped so a misbehaving upstream cannot bloat errors or logs.
fn bili_message(value: &Value) -> String {
    let raw = value
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| value.get("msg").and_then(Value::as_str))
        .unwrap_or("");
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cleaned.trim().chars().take(160).collect()
}

// -------------------------------------------------------------------------------------------------
// Error mapping
// -------------------------------------------------------------------------------------------------

/// Maps a business error (`code != 0`) returned by a Bilibili JSON API to a user-facing error.
fn bili_api_error(stage: &str, code: i64, raw_msg: &str) -> ResolveError {
    let msg: String = raw_msg
        .chars()
        .filter(|c| !c.is_control())
        .take(160)
        .collect();
    let msg = msg.trim();
    let code_text = code.to_string();
    let detail = if msg.is_empty() || msg == code_text {
        format!("code {code}")
    } else {
        format!("code {code}：{msg}")
    };
    let lower = msg.to_ascii_lowercase();
    let has = |needle: &str| msg.contains(needle) || lower.contains(needle);

    match code {
        60004 => ResolveError::NotFound(format!("B站直播间不存在或已注销（{detail}）")),
        -509 | 429 => ResolveError::RateLimited(format!(
            "B站接口请求过于频繁，请稍后重试（{stage} 返回 {detail}）"
        )),
        -412 | -352 | 412 => ResolveError::RiskControlled(format!(
            "B站接口触发风控校验，请稍后重试或配置登录 Cookie（{stage} 返回 {detail}）"
        )),
        -403 => ResolveError::AuthRequired(format!(
            "B站接口拒绝访问，可能需要登录 Cookie（{stage} 返回 {detail}）"
        )),
        _ => {
            if has("不存在") || has("未找到") || has("已关闭") || has("封禁") || has("下架") {
                ResolveError::NotFound(format!("B站直播间不可用（{stage} 返回 {detail}）"))
            } else if has("频繁") || has("限流") || has("too many") || has("rate limit") {
                ResolveError::RateLimited(format!(
                    "B站接口请求过于频繁，请稍后重试（{stage} 返回 {detail}）"
                ))
            } else if has("风控") || has("验证") || has("拦截") || has("captcha") {
                ResolveError::RiskControlled(format!(
                    "B站接口触发风控校验，请稍后重试或配置登录 Cookie（{stage} 返回 {detail}）"
                ))
            } else if has("加密") || has("密码") || has("登录") || has("login") || has("auth") {
                ResolveError::AuthRequired(format!(
                    "B站直播间需要登录或密码（{stage} 返回 {detail}）"
                ))
            } else {
                ResolveError::UpstreamChanged(format!("B站 {stage} 接口返回业务错误（{detail}）"))
            }
        }
    }
}

/// Timeouts and connection errors become `Transport`. Raw reqwest errors are intentionally not
/// echoed because they may contain a configured proxy URL with credentials.
fn map_bili_transport(err: reqwest::Error) -> ResolveError {
    if err.is_timeout() {
        ResolveError::Transport("B站接口请求超时，请检查网络或代理设置".into())
    } else if err.is_connect() {
        ResolveError::Transport("B站接口连接失败，请检查网络或代理设置".into())
    } else if err.is_redirect() {
        ResolveError::Transport("B站接口重定向异常，请稍后重试".into())
    } else if err.is_body() || err.is_decode() {
        ResolveError::Transport("B站接口响应读取中断，请稍后重试".into())
    } else {
        ResolveError::Transport("B站接口请求失败，请检查网络或代理设置".into())
    }
}

/// HTTP 429 is a rate limit; other non-2xx responses are transport-level failures for Bilibili.
fn map_bili_status(status: reqwest::StatusCode) -> ResolveError {
    let code = status.as_u16();
    if code == 429 {
        ResolveError::RateLimited(format!("B站接口请求过于频繁（HTTP {code}），请稍后重试"))
    } else {
        ResolveError::Transport(format!("B站接口返回 HTTP {code}，请稍后重试"))
    }
}

// -------------------------------------------------------------------------------------------------
// HTTP plumbing
// -------------------------------------------------------------------------------------------------

fn with_bili_headers(ctx: &ResolveContext, builder: RequestBuilder) -> Result<RequestBuilder, ResolveError> {
    let mut builder = builder
        .header(USER_AGENT, DESKTOP_UA)
        .header(ACCEPT, "application/json, text/plain, */*")
        .header(ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9,en;q=0.8")
        .header(ORIGIN, LIVE_ORIGIN)
        .header(REFERER, LIVE_REFERER);
    if let Some(cookie) = ctx.cookie_for(Platform::Bilibili) {
        let value = HeaderValue::from_str(cookie).map_err(|_| {
            ResolveError::InvalidInput("B站 Cookie 含有非法字符（如换行），请重新粘贴".into())
        })?;
        builder = builder.header(COOKIE, value);
    }
    Ok(builder)
}

async fn get_bili_json(
    ctx: &ResolveContext,
    url: &str,
    query: &[(&str, &str)],
    stage: &str,
) -> Result<Value, ResolveError> {
    let builder = ctx.http.get(url).query(query);
    let builder = with_bili_headers(ctx, builder)?;
    let response = builder.send().await.map_err(map_bili_transport)?;
    let status = response.status();
    if !status.is_success() {
        return Err(map_bili_status(status));
    }
    let text = response.text().await.map_err(map_bili_transport)?;
    serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).map_err(|_| {
        ResolveError::UpstreamChanged(format!("B站 {stage} 接口返回了无法解析的响应（非有效 JSON）"))
    })
}

// -------------------------------------------------------------------------------------------------
// room_init / metadata
// -------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct RoomInit {
    room_id: u64,
    uid: u64,
    live_status: i64,
    is_hidden: bool,
    is_locked: bool,
    encrypted: bool,
    pwd_verified: bool,
}

fn parse_room_init_response(value: &Value) -> Result<RoomInit, ResolveError> {
    let code = json_i64(value.get("code"))
        .ok_or_else(|| ResolveError::UpstreamChanged("B站 room_init 响应缺少 code 字段".into()))?;
    if code != 0 {
        return Err(bili_api_error("room_init", code, &bili_message(value)));
    }
    let data = value
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| ResolveError::UpstreamChanged("B站 room_init 响应缺少 data 对象".into()))?;
    let room_id = json_u64(data.get("room_id"))
        .filter(|id| *id > 0)
        .ok_or_else(|| ResolveError::UpstreamChanged("B站 room_init 响应缺少有效的 room_id".into()))?;
    let uid = json_u64(data.get("uid"))
        .ok_or_else(|| ResolveError::UpstreamChanged("B站 room_init 响应缺少有效的 uid".into()))?;
    let live_status = json_i64(data.get("live_status"))
        .ok_or_else(|| ResolveError::UpstreamChanged("B站 room_init 响应缺少有效的 live_status".into()))?;

    let init = RoomInit {
        room_id,
        uid,
        live_status,
        is_hidden: json_bool(data.get("is_hidden")).unwrap_or(false),
        is_locked: json_bool(data.get("is_locked")).unwrap_or(false),
        encrypted: json_bool(data.get("encrypted")).unwrap_or(false),
        pwd_verified: json_bool(data.get("pwd_verified")).unwrap_or(false),
    };

    if init.is_hidden {
        return Err(ResolveError::NotFound("B站直播间已隐藏，无法访问".into()));
    }
    if init.is_locked {
        return Err(ResolveError::NotFound(
            "B站直播间已被锁定或封禁，暂时无法访问".into(),
        ));
    }
    if init.encrypted && !init.pwd_verified {
        return Err(ResolveError::AuthRequired(
            "B站直播间已加密，需要房间密码或已登录的 Cookie".into(),
        ));
    }
    Ok(init)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct MasterInfo {
    uname: String,
    face: Option<String>,
}

fn parse_master_info(value: &Value) -> Option<MasterInfo> {
    if json_i64(value.get("code"))? != 0 {
        return None;
    }
    let info = value.get("data")?.get("info")?;
    let uname = info
        .get("uname")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let face = non_empty_str(info.get("face"));
    if uname.is_empty() && face.is_none() {
        return None;
    }
    Some(MasterInfo { uname, face })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct H5Info {
    title: String,
    uname: String,
    cover: Option<String>,
    face: Option<String>,
}

fn parse_h5_info(value: &Value) -> Option<H5Info> {
    if json_i64(value.get("code"))? != 0 {
        return None;
    }
    let data = value.get("data")?;
    let room_info = data.get("room_info");
    let anchor = data.get("anchor_info").and_then(|a| a.get("base_info"));
    let title = room_info
        .and_then(|r| r.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let cover = non_empty_str(room_info.and_then(|r| r.get("cover")));
    let uname = anchor
        .and_then(|a| a.get("uname"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let face = non_empty_str(anchor.and_then(|a| a.get("face")));
    if title.is_empty() && uname.is_empty() && cover.is_none() && face.is_none() {
        return None;
    }
    Some(H5Info {
        title,
        uname,
        cover,
        face,
    })
}

async fn fetch_master_info(ctx: &ResolveContext, uid: u64) -> Option<MasterInfo> {
    let uid = uid.to_string();
    let value = get_bili_json(ctx, API_MASTER_INFO, &[("uid", uid.as_str())], "Master/info")
        .await
        .ok()?;
    parse_master_info(&value)
}

async fn fetch_h5_info(ctx: &ResolveContext, real_room_id: u64) -> Option<H5Info> {
    let room_id = real_room_id.to_string();
    let value = get_bili_json(ctx, API_H5_INFO, &[("room_id", room_id.as_str())], "getH5InfoByRoom")
        .await
        .ok()?;
    parse_h5_info(&value)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct BiliMeta {
    anchor_name: String,
    title: String,
    cover_url: Option<String>,
}

/// Metadata is best-effort: a failure of `Master/info` or `getH5InfoByRoom` must not break live
/// detection or stream resolution. The two calls are issued concurrently.
async fn fetch_metadata(ctx: &ResolveContext, uid: u64, real_room_id: u64) -> BiliMeta {
    let (master, h5) = tokio::join!(fetch_master_info(ctx, uid), fetch_h5_info(ctx, real_room_id));
    let master = master.unwrap_or_default();
    let h5 = h5.unwrap_or_default();
    let anchor_name = if !master.uname.is_empty() {
        master.uname
    } else {
        h5.uname
    };
    let cover_url = h5.cover.or(h5.face).or(master.face);
    BiliMeta {
        anchor_name,
        title: h5.title,
        cover_url,
    }
}

fn offline_resolution(meta: &BiliMeta) -> RoomResolution {
    let mut resolution = RoomResolution::offline(meta.anchor_name.clone(), meta.title.clone());
    resolution.cover_url = meta.cover_url.clone();
    resolution
}

// -------------------------------------------------------------------------------------------------
// getRoomPlayInfo (v2)
// -------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct SelectedStream {
    url: String,
    protocol: StreamProtocol,
    actual_qn: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PlayInfoOutcome {
    /// The stream is no longer live according to the play-info endpoint.
    Offline,
    /// A validated HLS (preferred) or FLV stream was selected.
    Streams(SelectedStream),
    /// Live, but the endpoint returned no playable stream description; the caller may fall back.
    NoStreams,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StreamCandidate {
    qn: u32,
    url: String,
    protocol: StreamProtocol,
    codec: String,
    format: String,
}

fn validate_http_url(raw: &str) -> bool {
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

/// Joins `host + base_url + extra` as returned by `getRoomPlayInfo` and validates the result.
/// Returns `None` when any required piece is missing or the resulting URL is not http(s).
fn build_stream_url(host: &str, base_url: &str, extra: &str) -> Option<String> {
    let host = host.trim();
    let base_url = base_url.trim();
    if base_url.is_empty() {
        return None;
    }
    let mut built = if base_url.starts_with("http://") || base_url.starts_with("https://") {
        base_url.to_string()
    } else {
        if host.is_empty() {
            return None;
        }
        let host = host.trim_end_matches('/');
        if !(host.starts_with("http://") || host.starts_with("https://")) {
            return None;
        }
        let base = if base_url.starts_with('/') {
            base_url.to_string()
        } else {
            format!("/{base_url}")
        };
        format!("{host}{base}")
    };

    let extra = extra.trim().trim_start_matches(['?', '&']);
    if !extra.is_empty() {
        if built.ends_with('?') || built.ends_with('&') {
            built.push_str(extra);
        } else if built.contains('?') {
            built.push('&');
            built.push_str(extra);
        } else {
            built.push('?');
            built.push_str(extra);
        }
    }
    validate_http_url(&built).then_some(built)
}

/// Codecs that can be stream-copied into MPEG-TS by FFmpeg. Bilibili also serves AV1 (often in
/// fMP4) which must not be selected for TS recording: the video track becomes private data and
/// only audio survives. Unknown codec names are treated as incompatible for the same reason.
fn is_compatible_codec(codec: &str) -> bool {
    matches!(codec, "avc" | "h264" | "hevc" | "h265")
}

/// Ranks compatible codecs only; lower is preferred. AVC/H.264 is more universally playable than
/// HEVC/H.265. Incompatible codecs are filtered out before ranking.
fn codec_rank(codec: &str) -> u8 {
    match codec {
        "avc" | "h264" => 0,
        "hevc" | "h265" => 1,
        _ => 2,
    }
}

fn format_rank(protocol: StreamProtocol, format: &str) -> u8 {
    match protocol {
        StreamProtocol::Hls => match format {
            "ts" => 0,
            "fmp4" => 1,
            _ => 2,
        },
        StreamProtocol::Flv => {
            if format == "flv" {
                0
            } else {
                1
            }
        }
        _ => 0,
    }
}

/// Picks the best quality not exceeding the requested one; if every returned quality is above the
/// request, the lowest available quality is used (same clamping behaviour as DouyinLiveRecorder).
fn choose_qn(candidates: &[StreamCandidate], requested_qn: u32) -> u32 {
    let mut qns: Vec<u32> = candidates.iter().map(|c| c.qn).collect();
    qns.sort_unstable_by(|a, b| b.cmp(a));
    qns.dedup();
    qns.iter()
        .copied()
        .find(|qn| *qn <= requested_qn)
        .or_else(|| qns.last().copied())
        .unwrap_or(requested_qn)
}

/// Among candidates of the chosen quality, prefer H.264/AVC over HEVC and TS over fMP4. The first
/// valid CDN host is already baked into each candidate by the parser.
fn select_candidate(candidates: &[StreamCandidate], requested_qn: u32) -> Option<SelectedStream> {
    if candidates.is_empty() {
        return None;
    }
    let target_qn = choose_qn(candidates, requested_qn);
    let best = candidates
        .iter()
        .filter(|c| c.qn == target_qn)
        .min_by_key(|c| (codec_rank(&c.codec), format_rank(c.protocol, &c.format), c.url.len()))?;
    Some(SelectedStream {
        url: best.url.clone(),
        protocol: best.protocol,
        actual_qn: best.qn,
    })
}

fn parse_play_info_response(value: &Value, requested_qn: u32) -> Result<PlayInfoOutcome, ResolveError> {
    let code = json_i64(value.get("code"))
        .ok_or_else(|| ResolveError::UpstreamChanged("B站 getRoomPlayInfo 响应缺少 code 字段".into()))?;
    if code != 0 {
        return Err(bili_api_error("getRoomPlayInfo", code, &bili_message(value)));
    }
    let data = value
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| ResolveError::UpstreamChanged("B站 getRoomPlayInfo 响应缺少 data 对象".into()))?;

    let playurl_info = data.get("playurl_info").filter(|p| !p.is_null());
    match json_i64(data.get("live_status")) {
        Some(status) if status != 1 => return Ok(PlayInfoOutcome::Offline),
        Some(_) => {}
        None => {
            if playurl_info.is_none() {
                return Err(ResolveError::UpstreamChanged(
                    "B站 getRoomPlayInfo 响应缺少 live_status 字段".into(),
                ));
            }
        }
    }

    let Some(playurl_info) = playurl_info else {
        // Live according to room_init, but the play descriptor is not ready yet. Let the caller
        // try the playUrl fallback.
        return Ok(PlayInfoOutcome::NoStreams);
    };
    let playurl = playurl_info
        .get("playurl")
        .and_then(Value::as_object)
        .ok_or_else(|| ResolveError::UpstreamChanged("B站 getRoomPlayInfo 响应缺少 playurl 对象".into()))?;
    let streams = playurl
        .get("stream")
        .and_then(Value::as_array)
        .ok_or_else(|| ResolveError::UpstreamChanged("B站 getRoomPlayInfo 响应缺少 stream 列表".into()))?;
    if streams.is_empty() {
        return Ok(PlayInfoOutcome::NoStreams);
    }

    let mut hls: Vec<StreamCandidate> = Vec::new();
    let mut flv: Vec<StreamCandidate> = Vec::new();
    let mut saw_codec = false;
    let mut saw_compatible_codec = false;
    let mut incompatible_codecs: Vec<String> = Vec::new();
    let mut saw_known_protocol = false;
    let mut unknown_protocols: Vec<String> = Vec::new();

    for stream in streams {
        let Some(stream_obj) = stream.as_object() else {
            continue;
        };
        let protocol_name = stream_obj
            .get("protocol_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let protocol = match protocol_name {
            "http_hls" => Some(StreamProtocol::Hls),
            "http_stream" => Some(StreamProtocol::Flv),
            _ => None,
        };
        if protocol.is_some() {
            saw_known_protocol = true;
        } else if !protocol_name.is_empty() && !unknown_protocols.iter().any(|p| p == protocol_name) {
            unknown_protocols.push(protocol_name.to_string());
        }

        let Some(formats) = stream_obj.get("format").and_then(Value::as_array) else {
            continue;
        };
        for format in formats {
            let Some(format_obj) = format.as_object() else {
                continue;
            };
            let format_name = format_obj
                .get("format_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let Some(codecs) = format_obj.get("codec").and_then(Value::as_array) else {
                continue;
            };
            for codec in codecs {
                let Some(codec_obj) = codec.as_object() else {
                    continue;
                };
                saw_codec = true;
                let Some(protocol) = protocol else {
                    continue;
                };
                let codec_name = codec_obj
                    .get("codec_name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                // Never let AV1 or an unrecognised codec win by quality. Remember it so that an
                // incompatible-only response produces an explicit, actionable error.
                if !is_compatible_codec(&codec_name) {
                    if !codec_name.is_empty() && !incompatible_codecs.iter().any(|c| c == &codec_name) {
                        incompatible_codecs.push(codec_name);
                    }
                    continue;
                }
                saw_compatible_codec = true;
                let Some(qn) = json_u64(codec_obj.get("current_qn"))
                    .and_then(|q| u32::try_from(q).ok())
                    .filter(|q| *q > 0)
                else {
                    continue;
                };
                let Some(base_url) = codec_obj
                    .get("base_url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let Some(url_infos) = codec_obj.get("url_info").and_then(Value::as_array) else {
                    continue;
                };
                // Use the first CDN host that yields a complete, valid URL.
                let mut built: Option<String> = None;
                for url_info in url_infos {
                    let host = url_info.get("host").and_then(Value::as_str).unwrap_or("");
                    let extra = url_info.get("extra").and_then(Value::as_str).unwrap_or("");
                    if let Some(url) = build_stream_url(host, base_url, extra) {
                        built = Some(url);
                        break;
                    }
                }
                let Some(url) = built else {
                    continue;
                };
                let candidate = StreamCandidate {
                    qn,
                    url,
                    protocol,
                    codec: codec_name,
                    format: format_name.clone(),
                };
                match protocol {
                    StreamProtocol::Hls => hls.push(candidate),
                    StreamProtocol::Flv => flv.push(candidate),
                    _ => {}
                }
            }
        }
    }

    // HLS is preferred whenever it has a valid TS-compatible (AVC/HEVC) candidate; otherwise use a
    // valid compatible FLV stream (e.g. AV1-only HLS + H.264 FLV must pick the FLV).
    let candidates = if !hls.is_empty() { hls } else { flv };
    if candidates.is_empty() {
        if saw_codec && !saw_known_protocol {
            let names = if unknown_protocols.is_empty() {
                "未知协议".to_string()
            } else {
                unknown_protocols.join("、")
            };
            return Err(ResolveError::UpstreamChanged(format!(
                "B站 getRoomPlayInfo 返回了暂不支持的流协议（{names}）"
            )));
        }
        if saw_compatible_codec {
            // Compatible codecs were advertised, but every one lacked a usable quality, host or
            // stream URL: this is a structural upstream problem, not a codec limitation.
            return Err(ResolveError::UpstreamChanged(
                "B站 getRoomPlayInfo 返回的流缺少有效的清晰度或播放地址（host/base_url/current_qn）".into(),
            ));
        }
        if !incompatible_codecs.is_empty() {
            return Err(ResolveError::Unsupported(format!(
                "B站直播流仅提供不兼容 TS 直拷贝的编码（{}）；未找到可用的 H.264/H.265 流",
                incompatible_codecs.join("、")
            )));
        }
        if saw_codec {
            return Err(ResolveError::Unsupported(
                "B站直播流未提供可识别的 H.264/H.265 编码，无法以 TS 直拷贝录制".into(),
            ));
        }
        return Err(ResolveError::UpstreamChanged(
            "B站 getRoomPlayInfo 未返回可用的 stream/format/codec 结构".into(),
        ));
    }

    let selected = select_candidate(&candidates, requested_qn).ok_or_else(|| {
        ResolveError::UpstreamChanged("B站 getRoomPlayInfo 返回的流无法选择可用清晰度".into())
    })?;
    Ok(PlayInfoOutcome::Streams(selected))
}

async fn fetch_play_info(
    ctx: &ResolveContext,
    real_room_id: u64,
    requested_qn: u32,
) -> Result<PlayInfoOutcome, ResolveError> {
    let room_id = real_room_id.to_string();
    let qn = requested_qn.to_string();
    // Parameter set mirrors DouyinLiveRecorder's get_bilibili_stream_data (codec includes 2).
    let query = [
        ("room_id", room_id.as_str()),
        ("protocol", "0,1"),
        ("format", "0,1,2"),
        ("codec", "0,1,2"),
        ("qn", qn.as_str()),
        ("platform", "web"),
        ("ptype", "8"),
        ("dolby", "5"),
        ("panorama", "1"),
        ("hdr_type", "0,1"),
    ];
    let value = get_bili_json(ctx, API_PLAY_INFO, &query, "getRoomPlayInfo").await?;
    parse_play_info_response(&value, requested_qn)
}

// -------------------------------------------------------------------------------------------------
// playUrl fallback (durl / FLV)
// -------------------------------------------------------------------------------------------------

fn url_looks_like_hls(raw: &str) -> bool {
    url::Url::parse(raw)
        .map(|u| u.path().to_ascii_lowercase().contains(".m3u8"))
        .unwrap_or(false)
}

fn parse_play_url_response(value: &Value, requested_qn: u32) -> Result<SelectedStream, ResolveError> {
    let code = json_i64(value.get("code"))
        .ok_or_else(|| ResolveError::UpstreamChanged("B站 playUrl 响应缺少 code 字段".into()))?;
    if code != 0 {
        return Err(bili_api_error("playUrl", code, &bili_message(value)));
    }
    let data = value
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| ResolveError::UpstreamChanged("B站 playUrl 响应缺少 data 对象".into()))?;
    let durl = data
        .get("durl")
        .and_then(Value::as_array)
        .ok_or_else(|| ResolveError::UpstreamChanged("B站 playUrl 响应缺少 durl 列表".into()))?;

    let mut urls: Vec<String> = Vec::new();
    for item in durl {
        let Some(raw) = item.get("url").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if validate_http_url(raw) {
            urls.push(raw.to_string());
        }
    }
    if urls.is_empty() {
        return Err(ResolveError::UpstreamChanged(
            "B站 playUrl 未返回可用的播放地址".into(),
        ));
    }

    // Same CDN preference as DouyinLiveRecorder: prefer the gotcha line when present, otherwise
    // use the last valid entry.
    let chosen = urls
        .iter()
        .find(|u| u.contains("d1--cn-gotcha"))
        .cloned()
        .or_else(|| urls.last().cloned())
        .ok_or_else(|| ResolveError::UpstreamChanged("B站 playUrl 未返回可用的播放地址".into()))?;

    let protocol = if url_looks_like_hls(&chosen) {
        StreamProtocol::Hls
    } else {
        StreamProtocol::Flv
    };
    // `current_qn` is the quality actually served. If the field is absent, assume the requested
    // quality so the label stays meaningful instead of failing an otherwise playable result.
    let actual_qn = json_u64(data.get("current_qn"))
        .and_then(|q| u32::try_from(q).ok())
        .filter(|q| *q > 0)
        .unwrap_or(requested_qn);
    Ok(SelectedStream {
        url: chosen,
        protocol,
        actual_qn,
    })
}

async fn fetch_play_url(
    ctx: &ResolveContext,
    real_room_id: u64,
    requested_qn: u32,
) -> Result<SelectedStream, ResolveError> {
    let room_id = real_room_id.to_string();
    let qn = requested_qn.to_string();
    let query = [
        ("cid", room_id.as_str()),
        ("qn", qn.as_str()),
        ("platform", "web"),
    ];
    let value = get_bili_json(ctx, API_PLAY_URL, &query, "playUrl").await?;
    parse_play_url_response(&value, requested_qn)
}

// -------------------------------------------------------------------------------------------------
// Final resolution assembly
// -------------------------------------------------------------------------------------------------

fn bili_stream_headers() -> Vec<(String, String)> {
    vec![
        ("Referer".to_string(), LIVE_REFERER.to_string()),
        ("Origin".to_string(), LIVE_ORIGIN.to_string()),
        ("User-Agent".to_string(), DESKTOP_UA.to_string()),
    ]
}

/// Builds the live resolution. `quality_label` always reflects the qn actually served. When the
/// platform downgrades the requested quality below what was asked, a user-facing notice is added;
/// without a login Cookie the notice explains that the highest quality needs login.
fn live_resolution(
    meta: &BiliMeta,
    selected: SelectedStream,
    requested_qn: u32,
    has_cookie: bool,
) -> RoomResolution {
    let label = qn_label(selected.actual_qn);
    let notice = if selected.actual_qn < requested_qn {
        Some(if has_cookie {
            format!("平台未返回所选清晰度，已使用可用清晰度「{label}」")
        } else {
            format!("最高画质需要登录 Cookie，已使用可用清晰度「{label}」")
        })
    } else {
        None
    };
    let stream = StreamInfo {
        url: selected.url,
        protocol: selected.protocol,
        headers: bili_stream_headers(),
        quality_label: label,
    };
    RoomResolution {
        live: true,
        anchor_name: meta.anchor_name.clone(),
        title: meta.title.clone(),
        cover_url: meta.cover_url.clone(),
        stream: Some(stream),
        notice,
        cookie_updates: Vec::new(),
    }
}

/// When both play endpoints fail, keep a structural primary error (more actionable) over a
/// transport error from the fallback, but surface a structural fallback error when the primary
/// failure was only transport/rate limiting.
fn prefer_fallback_error(primary: ResolveError, fallback: ResolveError) -> ResolveError {
    if fallback.is_structural() && !primary.is_structural() {
        fallback
    } else {
        primary
    }
}

fn room_key_number(room: &Room) -> Result<u64, ResolveError> {
    let key = room.room_key.trim();
    if !key.is_empty() {
        return key
            .parse::<u64>()
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(|| ResolveError::InvalidInput("B站房间号无效，应为正整数".into()));
    }
    // Tolerate rooms persisted before room_key normalisation.
    parse_bilibili_input(&room.input_url)
        .ok()
        .and_then(|parsed| parsed.room_key.parse::<u64>().ok())
        .filter(|id| *id > 0)
        .ok_or_else(|| ResolveError::InvalidInput("B站房间号无效，应为正整数".into()))
}

async fn resolve_room(ctx: &ResolveContext, room: &Room) -> Result<RoomResolution, ResolveError> {
    let room_key = room_key_number(room)?;
    let requested = requested_qn(ctx.quality);
    let has_cookie = ctx.cookie_for(Platform::Bilibili).is_some();

    let room_key_text = room_key.to_string();
    let init_value = get_bili_json(ctx, API_ROOM_INIT, &[("id", room_key_text.as_str())], "room_init").await?;
    let init = parse_room_init_response(&init_value)?;

    let meta = fetch_metadata(ctx, init.uid, init.room_id).await;
    if init.live_status != 1 {
        return Ok(offline_resolution(&meta));
    }

    // Preferred path: getRoomPlayInfo (HLS preferred, FLV accepted when HLS is absent).
    let mut primary_error: Option<ResolveError> = None;
    match fetch_play_info(ctx, init.room_id, requested).await {
        Ok(PlayInfoOutcome::Streams(selected)) => {
            return Ok(live_resolution(&meta, selected, requested, has_cookie));
        }
        Ok(PlayInfoOutcome::Offline) => return Ok(offline_resolution(&meta)),
        Ok(PlayInfoOutcome::NoStreams) => {}
        Err(err) => primary_error = Some(err),
    }

    // Fallback path: playUrl returns FLV durl entries. It is only attempted when v2 failed or
    // produced no usable stream.
    match fetch_play_url(ctx, init.room_id, requested).await {
        Ok(selected) => Ok(live_resolution(&meta, selected, requested, has_cookie)),
        Err(fallback_error) => Err(match primary_error {
            Some(primary) => prefer_fallback_error(primary, fallback_error),
            None => fallback_error,
        }),
    }
}

// -------------------------------------------------------------------------------------------------
// Tests (offline only; no network access)
// -------------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hls_codec(qn: u32, codec: &str, host: &str, base_url: &str, extra: &str) -> Value {
        json!({
            "codec_name": codec,
            "current_qn": qn,
            "accept_qn": [10000, 400, 250],
            "base_url": base_url,
            "url_info": [{ "host": host, "extra": extra }]
        })
    }

    fn play_info_with(hls_codecs: Vec<Value>, flv_codecs: Vec<Value>) -> Value {
        let mut streams = Vec::new();
        if !flv_codecs.is_empty() {
            streams.push(json!({
                "protocol_name": "http_stream",
                "format": [{ "format_name": "flv", "codec": flv_codecs }]
            }));
        }
        if !hls_codecs.is_empty() {
            streams.push(json!({
                "protocol_name": "http_hls",
                "format": [{ "format_name": "ts", "codec": hls_codecs }]
            }));
        }
        json!({
            "code": 0,
            "message": "OK",
            "data": { "room_id": 21452505, "live_status": 1, "playurl_info": { "playurl": { "stream": streams } } }
        })
    }

    #[test]
    fn parse_input_accepts_room_urls_and_numeric_ids() {
        let resolver = BilibiliResolver::new();
        assert_eq!(resolver.platform(), Platform::Bilibili);

        for input in [
            "https://live.bilibili.com/123",
            "https://live.bilibili.com/123/",
            "https://live.bilibili.com/123?spm_id_from=333.1007",
            "https://live.bilibili.com/123/?visit_id=abc#fragment",
            "http://live.bilibili.com/123",
            "live.bilibili.com/123",
        ] {
            let parsed = resolver.parse_input(input).unwrap_or_else(|e| panic!("{input}: {e}"));
            assert_eq!(parsed.platform, Platform::Bilibili);
            assert_eq!(parsed.room_key, "123");
            assert_eq!(parsed.canonical_url, "https://live.bilibili.com/123");
        }

        // Pure numeric ids (including short ids) are passed through; room_init maps them later.
        for input in ["12345", " 12345 ", "0012345"] {
            let parsed = resolver.parse_input(input).unwrap_or_else(|e| panic!("{input}: {e}"));
            assert_eq!(parsed.room_key, "12345");
            assert_eq!(parsed.canonical_url, "https://live.bilibili.com/12345");
        }
    }

    #[test]
    fn parse_input_rejects_invalid_inputs() {
        let resolver = BilibiliResolver::new();
        for input in [
            "",
            "   ",
            "abc",
            "0",
            "000",
            "https://live.bilibili.com/",
            "https://live.bilibili.com/abc",
            "https://live.bilibili.com/123abc",
            "https://live.bilibili.com/123/extra",
            "https://live.bilibili.com/0",
            "https://live.bilibili.com/-1",
            "https://space.bilibili.com/123",
            "https://www.douyin.com/123",
            "https://live.bilibili.com.evil.example/123",
            "https://user:pass@live.bilibili.com/123",
            "ftp://live.bilibili.com/123",
            "999999999999999999999999999999",
        ] {
            let err = resolver.parse_input(input).expect_err(input);
            assert!(
                matches!(err, ResolveError::InvalidInput(_)),
                "input {input:?} should be invalid input, got {err:?}"
            );
        }
    }

    #[test]
    fn share_short_links_are_local_only_and_guide_to_long_link() {
        let resolver = BilibiliResolver::new();
        for input in ["https://b23.tv/abc123", "https://bili2233.cn/xyz", "https://www.b23.tv/abc"] {
            let err = resolver.parse_input(input).unwrap_err();
            assert!(matches!(err, ResolveError::ShortLinkUnsupported(_)), "{input}: {err:?}");
            assert_eq!(err.code(), "short_link_unsupported");
            assert!(err.to_string().contains("暂不支持自动解析"));
            assert!(err.to_string().contains("https://live.bilibili.com/[房间号]"));
        }
    }

    #[test]
    fn requested_quality_maps_to_expected_qn() {
        assert_eq!(requested_qn(Quality::Origin), 10000);
        assert_eq!(requested_qn(Quality::Bluray), 400);
        assert_eq!(requested_qn(Quality::Ultra), 250);
        assert_eq!(requested_qn(Quality::Hd), 150);
        assert_eq!(requested_qn(Quality::Sd), 80);
        assert_eq!(requested_qn(Quality::Smooth), 80);
        assert_eq!(qn_label(10000), "原画");
        assert_eq!(qn_label(400), "蓝光");
        assert_eq!(qn_label(250), "超清");
        assert_eq!(qn_label(150), "高清");
        assert_eq!(qn_label(80), "流畅");
        assert_eq!(qn_label(20000), "4K");
        assert_eq!(qn_label(30000), "杜比");
    }

    #[test]
    fn room_init_short_id_maps_to_real_room_and_offline_status() {
        let value = json!({
            "code": 0, "msg": "ok", "message": "ok",
            "data": {
                "room_id": 5440, "short_id": 1, "uid": 9617619, "live_status": 2,
                "is_hidden": false, "is_locked": false, "encrypted": false, "pwd_verified": false
            }
        });
        let init = parse_room_init_response(&value).unwrap();
        assert_eq!(init.room_id, 5440);
        assert_eq!(init.uid, 9617619);
        assert_eq!(init.live_status, 2);
        assert!(!init.is_hidden && !init.is_locked && !init.encrypted);
    }

    #[test]
    fn room_init_errors_are_classified() {
        let not_found = json!({"code": 60004, "msg": "房间不存在", "message": "房间不存在", "data": []});
        let err = parse_room_init_response(&not_found).unwrap_err();
        assert!(matches!(err, ResolveError::NotFound(_)), "{err:?}");
        assert!(err.to_string().contains("60004"));
        assert!(err.to_string().contains("房间不存在"));

        let rate = json!({"code": -509, "message": "请求过于频繁"});
        assert!(matches!(parse_room_init_response(&rate).unwrap_err(), ResolveError::RateLimited(_)));

        let risk = json!({"code": -412, "message": "请求被拦截"});
        assert!(matches!(parse_room_init_response(&risk).unwrap_err(), ResolveError::RiskControlled(_)));

        let unknown = json!({"code": 12345, "message": "系统繁忙"});
        let err = parse_room_init_response(&unknown).unwrap_err();
        assert!(matches!(err, ResolveError::UpstreamChanged(_)), "{err:?}");
        assert!(err.to_string().contains("12345"));
        assert!(err.to_string().contains("系统繁忙"));

        let missing_code = json!({"data": {}});
        assert!(matches!(parse_room_init_response(&missing_code).unwrap_err(), ResolveError::UpstreamChanged(_)));
        let missing_data = json!({"code": 0, "data": []});
        assert!(matches!(parse_room_init_response(&missing_data).unwrap_err(), ResolveError::UpstreamChanged(_)));
        let missing_room = json!({"code": 0, "data": {"uid": 1, "live_status": 0}});
        assert!(matches!(parse_room_init_response(&missing_room).unwrap_err(), ResolveError::UpstreamChanged(_)));
        let missing_live = json!({"code": 0, "data": {"room_id": 1, "uid": 1}});
        assert!(matches!(parse_room_init_response(&missing_live).unwrap_err(), ResolveError::UpstreamChanged(_)));
    }

    #[test]
    fn room_init_hidden_locked_and_encrypted_are_classified() {
        let base = |extra: Value| {
            let mut data = json!({"room_id": 1, "uid": 2, "live_status": 1});
            if let (Some(target), Some(extra)) = (data.as_object_mut(), extra.as_object()) {
                for (k, v) in extra {
                    target.insert(k.clone(), v.clone());
                }
            }
            json!({"code": 0, "data": data})
        };
        let hidden = base(json!({"is_hidden": true}));
        assert!(matches!(parse_room_init_response(&hidden).unwrap_err(), ResolveError::NotFound(_)));
        let locked = base(json!({"is_locked": true}));
        assert!(matches!(parse_room_init_response(&locked).unwrap_err(), ResolveError::NotFound(_)));
        let encrypted = base(json!({"encrypted": true, "pwd_verified": false}));
        assert!(matches!(parse_room_init_response(&encrypted).unwrap_err(), ResolveError::AuthRequired(_)));
        let verified = base(json!({"encrypted": true, "pwd_verified": true}));
        assert!(parse_room_init_response(&verified).is_ok());
        let offline = base(json!({"live_status": 0}));
        assert_eq!(parse_room_init_response(&offline).unwrap().live_status, 0);
    }

    #[test]
    fn master_and_h5_metadata_are_parsed_safely() {
        let master = json!({"code": 0, "data": {"info": {"uid": 1, "uname": "测试主播", "face": "https://face.example/a.jpg"}}});
        let parsed = parse_master_info(&master).unwrap();
        assert_eq!(parsed.uname, "测试主播");
        assert_eq!(parsed.face.as_deref(), Some("https://face.example/a.jpg"));
        assert!(parse_master_info(&json!({"code": -1, "data": {"info": {"uname": "x"}}})).is_none());
        assert!(parse_master_info(&json!({"code": 0, "data": []})).is_none());

        let h5 = json!({
            "code": 0,
            "data": {
                "room_info": {"room_id": 1, "title": "直播标题", "cover": "https://cover.example/a.jpg"},
                "anchor_info": {"base_info": {"uname": "主播名", "face": "https://face.example/b.jpg"}}
            }
        });
        let parsed = parse_h5_info(&h5).unwrap();
        assert_eq!(parsed.title, "直播标题");
        assert_eq!(parsed.uname, "主播名");
        assert_eq!(parsed.cover.as_deref(), Some("https://cover.example/a.jpg"));
        assert!(parse_h5_info(&json!({"code": 0, "data": null})).is_none());
        assert!(parse_h5_info(&json!({"code": 0, "data": {"room_info": [], "anchor_info": "x"}})).is_none());
    }

    #[test]
    fn stream_url_builder_handles_host_base_and_extra() {
        assert_eq!(
            build_stream_url("https://host-a.example/", "/live/a.m3u8?", "expires=1&qn=250").as_deref(),
            Some("https://host-a.example/live/a.m3u8?expires=1&qn=250")
        );
        assert_eq!(
            build_stream_url("https://host-a.example", "/live/a.m3u8", "expires=1").as_deref(),
            Some("https://host-a.example/live/a.m3u8?expires=1")
        );
        assert_eq!(
            build_stream_url("https://host-a.example", "/live/a.m3u8?x=1", "expires=1").as_deref(),
            Some("https://host-a.example/live/a.m3u8?x=1&expires=1")
        );
        assert_eq!(
            build_stream_url("https://host-a.example", "live/a.m3u8", "").as_deref(),
            Some("https://host-a.example/live/a.m3u8")
        );
        assert_eq!(
            build_stream_url("https://host-a.example", "https://cdn.example/abs.m3u8", "qn=250").as_deref(),
            Some("https://cdn.example/abs.m3u8?qn=250")
        );
        assert!(build_stream_url("", "/live/a.m3u8", "x=1").is_none());
        assert!(build_stream_url("https://host-a.example", "", "x=1").is_none());
        assert!(build_stream_url("not-a-host", "/live/a.m3u8", "").is_none());
        assert!(build_stream_url("ftp://host-a.example", "/live/a.m3u8", "").is_none());
    }

    #[test]
    fn play_info_prefers_hls_over_flv_and_reports_actual_qn() {
        let value = json!({
            "code": 0,
            "data": {
                "live_status": 1,
                "playurl_info": {
                    "playurl": {
                        "stream": [
                            {
                                "protocol_name": "http_stream",
                                "format": [{"format_name": "flv", "codec": [{
                                    "codec_name": "avc", "current_qn": 250,
                                    "base_url": "/live/a.flv?",
                                    "url_info": [{"host": "https://flv-host.example", "extra": "qn=250"}]
                                }]}]
                            },
                            {
                                "protocol_name": "http_hls",
                                "format": [{"format_name": "ts", "codec": [
                                    {
                                        "codec_name": "hevc", "current_qn": 250,
                                        "base_url": "/live/a_hevc.m3u8?",
                                        "url_info": [{"host": "https://hevc-host.example", "extra": "qn=250&codec=1"}]
                                    },
                                    {
                                        "codec_name": "avc", "current_qn": 250,
                                        "base_url": "/live/a.m3u8?",
                                        "url_info": [
                                            {"host": "", "extra": "qn=250"},
                                            {"host": "https://hls-host.example", "extra": "expires=1&qn=250"}
                                        ]
                                    }
                                ]}]
                            }
                        ]
                    }
                }
            }
        });
        let outcome = parse_play_info_response(&value, 10000).unwrap();
        match outcome {
            PlayInfoOutcome::Streams(selected) => {
                assert_eq!(selected.protocol, StreamProtocol::Hls);
                assert_eq!(selected.actual_qn, 250);
                assert_eq!(selected.url, "https://hls-host.example/live/a.m3u8?expires=1&qn=250");
            }
            other => panic!("expected HLS stream, got {other:?}"),
        }
    }

    #[test]
    fn play_info_selects_best_quality_not_exceeding_request() {
        let codecs = |qns: &[u32]| -> Vec<Value> {
            qns.iter()
                .map(|qn| hls_codec(*qn, "avc", "https://host.example", &format!("/live/{qn}.m3u8?"), "x=1"))
                .collect()
        };
        let value = play_info_with(codecs(&[400, 250, 150]), vec![]);
        let pick = |requested: u32| match parse_play_info_response(&value, requested).unwrap() {
            PlayInfoOutcome::Streams(s) => s.actual_qn,
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(pick(10000), 400, "highest available when request is above everything");
        assert_eq!(pick(400), 400);
        assert_eq!(pick(250), 250);
        assert_eq!(pick(150), 150);
        assert_eq!(pick(80), 150, "lowest available when every returned quality is above request");
    }

    #[test]
    fn play_info_prefers_avc_and_ts_for_equal_qn() {
        let value = json!({
            "code": 0,
            "data": {
                "live_status": 1,
                "playurl_info": {"playurl": {"stream": [{
                    "protocol_name": "http_hls",
                    "format": [
                        {"format_name": "ts", "codec": [hls_codec(250, "hevc", "https://ts-hevc.example", "/a.m3u8", "x=1")]},
                        {"format_name": "fmp4", "codec": [
                            hls_codec(250, "avc", "https://fmp4-avc.example", "/a.m3u8", "x=1"),
                            hls_codec(250, "hevc", "https://fmp4-hevc.example", "/a.m3u8", "x=1")
                        ]},
                        {"format_name": "ts", "codec": [hls_codec(250, "avc", "https://ts-avc.example", "/a.m3u8", "x=1")]}
                    ]
                }]}}
            }
        });
        match parse_play_info_response(&value, 250).unwrap() {
            PlayInfoOutcome::Streams(s) => assert_eq!(s.url, "https://ts-avc.example/a.m3u8?x=1"),
            other => panic!("unexpected {other:?}"),
        }

        // H.264 in fMP4 is preferred over HEVC in TS when no AVC/TS variant exists.
        let only = json!({
            "code": 0,
            "data": {
                "live_status": 1,
                "playurl_info": {"playurl": {"stream": [{
                    "protocol_name": "http_hls",
                    "format": [
                        {"format_name": "ts", "codec": [hls_codec(250, "hevc", "https://ts-hevc.example", "/a.m3u8", "x=1")]},
                        {"format_name": "fmp4", "codec": [hls_codec(250, "avc", "https://fmp4-avc.example", "/a.m3u8", "x=1")]}
                    ]
                }]}}
            }
        });
        match parse_play_info_response(&only, 250).unwrap() {
            PlayInfoOutcome::Streams(s) => assert_eq!(s.url, "https://fmp4-avc.example/a.m3u8?x=1"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn play_info_skips_higher_qn_av1_hls_in_favor_of_compatible_h264_or_hevc() {
        // Regression: room 21452505 served qn400 AV1 fMP4 next to qn250 AVC HLS. Selecting AV1 for
        // an MPEG-TS recording lost the video track; the AVC candidate must win instead.
        let av1_and_avc = json!({
            "code": 0,
            "data": {
                "live_status": 1,
                "playurl_info": {"playurl": {"stream": [{
                    "protocol_name": "http_hls",
                    "format": [
                        {"format_name": "fmp4", "codec": [{
                            "codec_name": "av1", "current_qn": 400, "accept_qn": [10000, 400, 250],
                            "base_url": "/live/av1/index.m3u8?",
                            "url_info": [{"host": "https://av1-hls.example", "extra": "qn=400&codec=av1"}]
                        }]},
                        {"format_name": "ts", "codec": [{
                            "codec_name": "avc", "current_qn": 250, "accept_qn": [10000, 400, 250],
                            "base_url": "/live/avc.m3u8?",
                            "url_info": [{"host": "https://avc-hls.example", "extra": "qn=250"}]
                        }]}
                    ]
                }]}}
            }
        });
        for requested in [10000, 400, 250] {
            match parse_play_info_response(&av1_and_avc, requested).unwrap() {
                PlayInfoOutcome::Streams(s) => {
                    assert_eq!(s.protocol, StreamProtocol::Hls, "requested {requested}");
                    assert_eq!(s.actual_qn, 250, "AV1 qn400 must be skipped; requested {requested}");
                    assert_eq!(
                        s.url, "https://avc-hls.example/live/avc.m3u8?qn=250",
                        "requested {requested}"
                    );
                }
                other => panic!("requested {requested}: unexpected {other:?}"),
            }
        }

        // HEVC stays eligible (room 6 records 1080p HEVC): AV1 is skipped even when it comes first
        // and is the only codec at the highest qn.
        let av1_and_hevc = json!({
            "code": 0,
            "data": {
                "live_status": 1,
                "playurl_info": {"playurl": {"stream": [{
                    "protocol_name": "http_hls",
                    "format": [
                        {"format_name": "fmp4", "codec": [
                            {"codec_name": "av1", "current_qn": 400, "base_url": "/live/av1/index.m3u8?",
                             "url_info": [{"host": "https://av1-hls.example", "extra": "qn=400"}]},
                            {"codec_name": "hevc", "current_qn": 400, "base_url": "/live/hevc/index.m3u8?",
                             "url_info": [{"host": "https://hevc-hls.example", "extra": "qn=400"}]}
                        ]}
                    ]
                }]}}
            }
        });
        match parse_play_info_response(&av1_and_hevc, 10000).unwrap() {
            PlayInfoOutcome::Streams(s) => {
                assert_eq!(s.actual_qn, 400);
                assert_eq!(s.protocol, StreamProtocol::Hls);
                assert_eq!(s.url, "https://hevc-hls.example/live/hevc/index.m3u8?qn=400");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn play_info_uses_h264_flv_when_hls_only_has_av1() {
        // Regression: if every HLS candidate is AV1 (fMP4), a compatible H.264/H.265 FLV stream
        // must be used instead of silently recording an audio-only TS.
        let value = json!({
            "code": 0,
            "data": {
                "live_status": 1,
                "playurl_info": {"playurl": {"stream": [
                    {
                        "protocol_name": "http_hls",
                        "format": [{"format_name": "fmp4", "codec": [{
                            "codec_name": "av1", "current_qn": 400,
                            "base_url": "/live/av1/index.m3u8?",
                            "url_info": [{"host": "https://av1-hls.example", "extra": "qn=400"}]
                        }]}]
                    },
                    {
                        "protocol_name": "http_stream",
                        "format": [{"format_name": "flv", "codec": [{
                            "codec_name": "avc", "current_qn": 250,
                            "base_url": "/live/avc.flv?",
                            "url_info": [{"host": "https://flv-avc.example", "extra": "qn=250"}]
                        }]}]
                    }
                ]}}
            }
        });
        match parse_play_info_response(&value, 10000).unwrap() {
            PlayInfoOutcome::Streams(s) => {
                assert_eq!(s.protocol, StreamProtocol::Flv, "AV1-only HLS must fall back to compatible FLV");
                assert_eq!(s.actual_qn, 250);
                assert_eq!(s.url, "https://flv-avc.example/live/avc.flv?qn=250");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn play_info_av1_only_without_compatible_fallback_is_explicit_unsupported() {
        let av1_hls_only = json!({
            "code": 0,
            "data": {
                "live_status": 1,
                "playurl_info": {"playurl": {"stream": [{
                    "protocol_name": "http_hls",
                    "format": [{"format_name": "fmp4", "codec": [{
                        "codec_name": "av1", "current_qn": 400,
                        "base_url": "/live/av1/index.m3u8?",
                        "url_info": [{"host": "https://av1-hls.example", "extra": "qn=400"}]
                    }]}]
                }]}}
            }
        });
        let err = parse_play_info_response(&av1_hls_only, 10000).unwrap_err();
        assert!(matches!(err, ResolveError::Unsupported(_)), "{err:?}");
        let text = err.to_string();
        assert!(text.contains("av1"), "{text}");
        assert!(text.contains("TS 直拷贝"), "{text}");

        // AV1-only HLS plus AV1-only FLV: incompatible FLV must not be accepted either.
        let av1_everywhere = json!({
            "code": 0,
            "data": {
                "live_status": 1,
                "playurl_info": {"playurl": {"stream": [
                    {
                        "protocol_name": "http_hls",
                        "format": [{"format_name": "fmp4", "codec": [{
                            "codec_name": "av1", "current_qn": 400,
                            "base_url": "/live/av1/index.m3u8?",
                            "url_info": [{"host": "https://av1-hls.example", "extra": "qn=400"}]
                        }]}]
                    },
                    {
                        "protocol_name": "http_stream",
                        "format": [{"format_name": "flv", "codec": [{
                            "codec_name": "av1", "current_qn": 400,
                            "base_url": "/live/av1.flv?",
                            "url_info": [{"host": "https://av1-flv.example", "extra": "qn=400"}]
                        }]}]
                    }
                ]}}
            }
        });
        let err = parse_play_info_response(&av1_everywhere, 10000).unwrap_err();
        assert!(matches!(err, ResolveError::Unsupported(_)), "{err:?}");
        assert!(err.to_string().contains("av1"), "{err}");

        // Unknown codecs are excluded just like AV1.
        let unknown_only = play_info_with(
            vec![hls_codec(400, "vp9", "https://vp9-hls.example", "/live/vp9.m3u8?", "qn=400")],
            vec![],
        );
        let err = parse_play_info_response(&unknown_only, 10000).unwrap_err();
        assert!(matches!(err, ResolveError::Unsupported(_)), "{err:?}");
        assert!(err.to_string().contains("vp9"), "{err}");
    }

    #[test]
    fn play_info_falls_back_to_flv_only_when_no_hls_exists() {
        let value = play_info_with(
            vec![],
            vec![json!({
                "codec_name": "avc", "current_qn": 250,
                "base_url": "/live/a.flv?",
                "url_info": [{"host": "https://flv-host.example", "extra": "qn=250"}]
            })],
        );
        match parse_play_info_response(&value, 10000).unwrap() {
            PlayInfoOutcome::Streams(s) => {
                assert_eq!(s.protocol, StreamProtocol::Flv);
                assert_eq!(s.url, "https://flv-host.example/live/a.flv?qn=250");
                assert_eq!(s.actual_qn, 250);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn play_info_offline_empty_and_malformed_cases() {
        let offline = json!({"code": 0, "data": {"live_status": 2, "playurl_info": null}});
        assert_eq!(parse_play_info_response(&offline, 10000).unwrap(), PlayInfoOutcome::Offline);
        let offline_zero = json!({"code": 0, "data": {"live_status": 0, "playurl_info": null}});
        assert_eq!(parse_play_info_response(&offline_zero, 10000).unwrap(), PlayInfoOutcome::Offline);

        let no_streams = json!({"code": 0, "data": {"live_status": 1, "playurl_info": null}});
        assert_eq!(parse_play_info_response(&no_streams, 10000).unwrap(), PlayInfoOutcome::NoStreams);
        let empty_streams = json!({"code": 0, "data": {"live_status": 1, "playurl_info": {"playurl": {"stream": []}}}});
        assert_eq!(parse_play_info_response(&empty_streams, 10000).unwrap(), PlayInfoOutcome::NoStreams);

        let api_error = json!({"code": 60004, "message": "房间不存在", "data": null});
        assert!(matches!(parse_play_info_response(&api_error, 10000).unwrap_err(), ResolveError::NotFound(_)));
        let risk = json!({"code": -352, "message": "-352"});
        assert!(matches!(parse_play_info_response(&risk, 10000).unwrap_err(), ResolveError::RiskControlled(_)));

        let missing_code = json!({"data": {"live_status": 1}});
        assert!(matches!(parse_play_info_response(&missing_code, 10000).unwrap_err(), ResolveError::UpstreamChanged(_)));
        let missing_data = json!({"code": 0, "data": null});
        assert!(matches!(parse_play_info_response(&missing_data, 10000).unwrap_err(), ResolveError::UpstreamChanged(_)));
        let missing_status = json!({"code": 0, "data": {"playurl_info": null}});
        assert!(matches!(parse_play_info_response(&missing_status, 10000).unwrap_err(), ResolveError::UpstreamChanged(_)));
        let missing_playurl = json!({"code": 0, "data": {"live_status": 1, "playurl_info": {}}});
        assert!(matches!(parse_play_info_response(&missing_playurl, 10000).unwrap_err(), ResolveError::UpstreamChanged(_)));
        let missing_stream = json!({"code": 0, "data": {"live_status": 1, "playurl_info": {"playurl": {}}}});
        assert!(matches!(parse_play_info_response(&missing_stream, 10000).unwrap_err(), ResolveError::UpstreamChanged(_)));
        let bad_shapes = json!({"code": 0, "data": {"live_status": 1, "playurl_info": {"playurl": {"stream": [null, "x", {"protocol_name": "http_hls", "format": [null, {"format_name": "ts", "codec": [null, 5]}]}]}}}});
        assert!(matches!(parse_play_info_response(&bad_shapes, 10000).unwrap_err(), ResolveError::UpstreamChanged(_)));
    }

    #[test]
    fn play_info_missing_host_or_base_url_is_upstream_changed() {
        let missing_host = play_info_with(
            vec![json!({
                "codec_name": "avc", "current_qn": 250,
                "base_url": "/live/a.m3u8?", "url_info": [{"host": "", "extra": "x=1"}]
            })],
            vec![],
        );
        let err = parse_play_info_response(&missing_host, 10000).unwrap_err();
        assert!(matches!(err, ResolveError::UpstreamChanged(_)), "{err:?}");
        assert!(err.to_string().contains("host/base_url/current_qn"));

        let missing_base = play_info_with(
            vec![json!({
                "codec_name": "avc", "current_qn": 250,
                "base_url": "", "url_info": [{"host": "https://host.example", "extra": "x=1"}]
            })],
            vec![],
        );
        assert!(matches!(parse_play_info_response(&missing_base, 10000).unwrap_err(), ResolveError::UpstreamChanged(_)));

        let missing_qn = play_info_with(
            vec![json!({
                "codec_name": "avc",
                "base_url": "/live/a.m3u8?", "url_info": [{"host": "https://host.example", "extra": "x=1"}]
            })],
            vec![],
        );
        assert!(matches!(parse_play_info_response(&missing_qn, 10000).unwrap_err(), ResolveError::UpstreamChanged(_)));

        let bad_host = play_info_with(
            vec![json!({
                "codec_name": "avc", "current_qn": 250,
                "base_url": "/live/a.m3u8?", "url_info": [{"host": "not a url", "extra": "x=1"}]
            })],
            vec![],
        );
        assert!(matches!(parse_play_info_response(&bad_host, 10000).unwrap_err(), ResolveError::UpstreamChanged(_)));

        let unknown_protocol = json!({
            "code": 0,
            "data": {"live_status": 1, "playurl_info": {"playurl": {"stream": [{
                "protocol_name": "http_quic",
                "format": [{"format_name": "x", "codec": [{"codec_name": "avc", "current_qn": 250, "base_url": "/a", "url_info": [{"host": "https://h.example", "extra": ""}]}]}]
            }]}}}
        });
        let err = parse_play_info_response(&unknown_protocol, 10000).unwrap_err();
        assert!(matches!(err, ResolveError::UpstreamChanged(_)), "{err:?}");
        assert!(err.to_string().contains("http_quic"));
    }

    #[test]
    fn play_url_fallback_prefers_gotcha_else_last_and_detects_protocol() {
        let value = json!({
            "code": 0,
            "data": {
                "current_qn": 250,
                "durl": [
                    {"url": "https://first.example/live/a.flv?qn=250"},
                    {"url": "https://d1--cn-gotcha04b.example/live/a.flv?qn=250"},
                    {"url": "https://last.example/live/a.flv?qn=250"}
                ]
            }
        });
        let selected = parse_play_url_response(&value, 10000).unwrap();
        assert_eq!(selected.protocol, StreamProtocol::Flv);
        assert_eq!(selected.actual_qn, 250);
        assert_eq!(selected.url, "https://d1--cn-gotcha04b.example/live/a.flv?qn=250");

        let no_gotcha = json!({
            "code": 0,
            "data": {"current_qn": 250, "durl": [
                {"url": "https://first.example/live/a.flv?qn=250"},
                {"url": "https://last.example/live/a.flv?qn=250"},
                {"url": "not-a-url"}
            ]}
        });
        assert_eq!(
            parse_play_url_response(&no_gotcha, 10000).unwrap().url,
            "https://last.example/live/a.flv?qn=250"
        );

        let hls_like = json!({"code": 0, "data": {"durl": [{"url": "https://cdn.example/live/a.m3u8?token=x"}]}});
        let selected = parse_play_url_response(&hls_like, 400).unwrap();
        assert_eq!(selected.protocol, StreamProtocol::Hls);
        assert_eq!(selected.actual_qn, 400, "missing current_qn falls back to requested qn");

        let empty = json!({"code": 0, "data": {"durl": []}});
        assert!(matches!(parse_play_url_response(&empty, 10000).unwrap_err(), ResolveError::UpstreamChanged(_)));
        let missing_durl = json!({"code": 0, "data": {}});
        assert!(matches!(parse_play_url_response(&missing_durl, 10000).unwrap_err(), ResolveError::UpstreamChanged(_)));
        let missing_data = json!({"code": 0, "data": []});
        assert!(matches!(parse_play_url_response(&missing_data, 10000).unwrap_err(), ResolveError::UpstreamChanged(_)));
        let api_error = json!({"code": 60004, "message": "房间不存在"});
        assert!(matches!(parse_play_url_response(&api_error, 10000).unwrap_err(), ResolveError::NotFound(_)));
        let all_invalid = json!({"code": 0, "data": {"durl": [{"url": ""}, {"url": "ftp://x"}, {"nope": 1}]}});
        assert!(matches!(parse_play_url_response(&all_invalid, 10000).unwrap_err(), ResolveError::UpstreamChanged(_)));
    }

    #[test]
    fn live_resolution_sets_headers_actual_label_and_cookie_notice() {
        let meta = BiliMeta {
            anchor_name: "主播".into(),
            title: "标题".into(),
            cover_url: Some("https://cover.example/a.jpg".into()),
        };
        let selected = SelectedStream {
            url: "https://cdn.example/live/a.m3u8?token=x".into(),
            protocol: StreamProtocol::Hls,
            actual_qn: 250,
        };

        // Origin requested, no Cookie, platform only served 超清 -> notice mentions Cookie + actual label.
        let res = live_resolution(&meta, selected.clone(), 10000, false);
        assert!(res.live);
        assert_eq!(res.anchor_name, "主播");
        assert_eq!(res.title, "标题");
        let stream = res.stream.as_ref().unwrap();
        assert_eq!(stream.quality_label, "超清");
        assert_eq!(stream.protocol, StreamProtocol::Hls);
        let notice = res.notice.as_deref().unwrap_or("");
        assert!(notice.contains("最高画质需要登录 Cookie"), "{notice}");
        assert!(notice.contains("已使用可用清晰度"), "{notice}");
        assert!(notice.contains("超清"), "{notice}");
        let header = |name: &str| {
            stream
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(header("Referer"), Some("https://live.bilibili.com/"));
        assert_eq!(header("Origin"), Some("https://live.bilibili.com"));
        assert!(header("User-Agent").is_some());
        assert!(header("Cookie").is_none(), "Cookie must never be copied into StreamInfo headers");

        // With a Cookie configured but still downgraded, do not blame missing login.
        let res = live_resolution(&meta, selected.clone(), 10000, true);
        let notice = res.notice.as_deref().unwrap_or("");
        assert!(notice.contains("平台未返回所选清晰度"), "{notice}");
        assert!(!notice.contains("Cookie"), "{notice}");

        // Requested quality matched -> no notice.
        let res = live_resolution(&meta, selected.clone(), 250, false);
        assert!(res.notice.is_none());
        assert_eq!(res.stream.as_ref().unwrap().quality_label, "超清");

        // FLV result keeps its protocol and label.
        let flv = SelectedStream {
            url: "https://cdn.example/live/a.flv?qn=250".into(),
            protocol: StreamProtocol::Flv,
            actual_qn: 250,
        };
        let res = live_resolution(&meta, flv, 10000, false);
        assert_eq!(res.stream.as_ref().unwrap().protocol, StreamProtocol::Flv);
        assert!(res.notice.is_some());
    }

    #[test]
    fn offline_resolution_carries_known_metadata() {
        let meta = BiliMeta {
            anchor_name: "主播".into(),
            title: "标题".into(),
            cover_url: Some("https://cover.example/a.jpg".into()),
        };
        let res = offline_resolution(&meta);
        assert!(!res.live);
        assert_eq!(res.anchor_name, "主播");
        assert_eq!(res.title, "标题");
        assert_eq!(res.cover_url.as_deref(), Some("https://cover.example/a.jpg"));
        assert!(res.stream.is_none());
        assert!(res.notice.is_none());
        assert!(res.cookie_updates.is_empty());
    }

    #[test]
    fn fallback_error_preference_keeps_actionable_error() {
        let transport = || ResolveError::Transport("net".into());
        let upstream = || ResolveError::UpstreamChanged("bad shape".into());
        let not_found = || ResolveError::NotFound("gone".into());
        // Primary transport + structural fallback -> fallback is more useful.
        assert!(matches!(prefer_fallback_error(transport(), upstream()), ResolveError::UpstreamChanged(_)));
        // Primary structural + fallback transport -> keep primary.
        assert!(matches!(prefer_fallback_error(not_found(), transport()), ResolveError::NotFound(_)));
        // Both structural -> keep primary.
        assert!(matches!(prefer_fallback_error(not_found(), upstream()), ResolveError::NotFound(_)));
        // Both transport -> keep primary.
        assert!(matches!(prefer_fallback_error(transport(), transport()), ResolveError::Transport(_)));
    }
}
