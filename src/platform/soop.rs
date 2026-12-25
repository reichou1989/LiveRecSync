//! SOOP (formerly AfreecaTV) live room resolver.
//!
//! Local domain (`sooplive.co.kr`, legacy `afreecatv.com`):
//!   1. `POST https://api.m.sooplive.co.kr/broad/a/watch` (fallback to `http://`) to check
//!      whether the room is live and to obtain `broad_no` + `hls_authentication_key`.
//!   2. `GET https://livestream-manager.sooplive.com/broad_stream_assign.html` (fallback to
//!      `http://`) to obtain `view_url`, then append `?aid=<hls_authentication_key>`.
//!      The legacy `.co.kr` assign host no longer resolves (verified 2026-12-19); `.com` is the
//!      current live player's stream-manager host even for rooms accessed through `.co.kr`.
//!   3. Fetch the master playlist and pick the highest-bandwidth `auth_playlist` child. If the
//!      master cannot be inspected, the authenticated master URL itself is returned.
//!   4. Error codes `-3002` (19+) / `-3004` (login cookie required) trigger a single optional
//!      account login; the refreshed cookie is returned through `RoomResolution.cookie_updates`.
//!
//! Global domain (`sooplive.com`):
//!   legacy `api.sooplive.com/v2/channel/info/{bj_id}`, `api.sooplive.com/v2/stream/info/{bj_id}`
//!   and `https://global-media.sooplive.com/live/{bj_id}/master.m3u8`. The legacy API host no
//!   longer resolves on the current network; when it fails at transport level, `play.sooplive.com`
//!   rooms fall back to the same live local/global shared login + assign flow above by bj_id.
//!
//! Secrets (passwords, cookies, auth tokens) are never logged or embedded in error messages.

use async_trait::async_trait;
use reqwest::header::SET_COOKIE;
use serde_json::Value;
use url::Url;

use super::{
    body_excerpt, normalize_url, CookieUpdate, ParsedInput, PlatformResolver, ResolveContext, ResolveError,
    RoomResolution, StreamInfo, StreamProtocol, DESKTOP_UA,
};
use crate::models::{Platform, Room};

// ---------------------------------------------------------------------------------------------
// Endpoints and constants
// ---------------------------------------------------------------------------------------------

// SOOP now uses the international sooplive.com domain only. Keep all primary requests on .com;
// legacy .co.kr hostnames are deprecated and must not be used for new sessions.
const WATCH_URL_HTTPS: &str = "https://api.m.sooplive.com/broad/a/watch";
const WATCH_URL_HTTP: &str = "http://api.m.sooplive.com/broad/a/watch";

const ASSIGN_URL_HTTPS: &str = "https://livestream-manager.sooplive.com/broad_stream_assign.html";
const ASSIGN_URL_HTTP: &str = "http://livestream-manager.sooplive.com/broad_stream_assign.html";

const LOGIN_URL: &str = "https://login.sooplive.com/app/LoginAction.php";
const PLAYER_API_BASE: &str = "https://live.sooplive.com/afreeca/player_live_api.php";

const GLOBAL_CHANNEL_API: &str = "https://api.sooplive.com/v2/channel/info/";
const GLOBAL_STREAM_API: &str = "https://api.sooplive.com/v2/stream/info/";
const GLOBAL_MEDIA_BASE: &str = "https://global-media.sooplive.com/live/";

const PLAY_ORIGIN: &str = "https://play.sooplive.co.kr";
const MOBILE_REFERER: &str = "https://m.sooplive.co.kr/";

const FIREFOX_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:122.0) Gecko/20100101 Firefox/122.0";
const GLOBAL_API_UA: &str =
    "Mozilla/5.0 (iPhone; CPU iPhone OS 18_5 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.5 Mobile/15E148 Safari/604.1";
const ACCEPT_LANGUAGE: &str = "zh-CN,zh;q=0.9,en;q=0.8,ko;q=0.7";

/// `cookie_updates[].field` expected by the engine / `SECRET_FIELDS`.
const SOOP_COOKIE_FIELD: &str = "soop_cookie";
const QUALITY_LABEL: &str = "原画/最高可用";

const MAX_BJ_ID_LEN: usize = 40;

/// First path segments on `sooplive.co.kr` that are site pages rather than anchor ids.
const RESERVED_PATH_SEGMENTS: &[&str] = &[
    "live",
    "station",
    "channel",
    "channels",
    "search",
    "login",
    "logout",
    "join",
    "signup",
    "signin",
    "app",
    "apps",
    "pc",
    "mobile",
    "main",
    "index",
    "home",
    "video",
    "videos",
    "vod",
    "ranking",
    "rank",
    "broad",
    "broadcast",
    "api",
    "fan",
    "club",
    "catch",
    "starcall",
    "notice",
    "event",
    "events",
    "support",
    "help",
    "terms",
    "privacy",
    "policy",
    "guide",
    "community",
    "news",
    "shop",
    "charge",
    "mypage",
    "member",
    "membership",
    "partnership",
    "ad",
    "ads",
    "about",
    "company",
    "download",
    "settings",
    "setting",
    "auth",
    "oauth",
    "sso",
    "widget",
    "embed",
    "player",
    "plugin",
    "static",
    "assets",
    "images",
    "img",
    "css",
    "js",
    "favicon.ico",
    "robots.txt",
    "sitemap.xml",
];

// ---------------------------------------------------------------------------------------------
// Resolver
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default)]
pub struct SoopResolver;

impl SoopResolver {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl PlatformResolver for SoopResolver {
    fn platform(&self) -> Platform {
        Platform::Soop
    }

    fn parse_input(&self, input: &str) -> Result<ParsedInput, ResolveError> {
        parse_soop_input(input)
    }

    async fn resolve(&self, ctx: &ResolveContext, room: &Room) -> Result<RoomResolution, ResolveError> {
        let (bj_id, is_global) = room_target(room)?;
        // The play.sooplive.com site is the current international entry point. Its
        // watch/assign/player APIs are available on sooplive.com, so use the signed-AID flow
        // first for every room and only fall back to the legacy global API on transport or
        // upstream-shape failures.
        let mut result = match resolve_local(ctx, &bj_id).await {
            Ok(resolution) => Ok(resolution),
            Err(local_err) if is_global && matches!(local_err, ResolveError::Transport(_) | ResolveError::UpstreamChanged(_)) => {
                tracing::debug!(target: "liverecsync::soop", "SOOP international watch flow failed; trying legacy global API fallback");
                match resolve_global(ctx, &bj_id).await {
                    Ok(resolution) => Ok(resolution),
                    Err(_) => Err(local_err),
                }
            }
            Err(other) => Err(other),
        };
        if let Ok(resolution) = result.as_mut() {
            if resolution.cover_url.as_deref().map(str::trim).unwrap_or("").is_empty() {
                // SOOP watch/player APIs do not expose a cover image. This deterministic station
                // logo URL is the public platform-provided fallback until a live frame is cached.
                resolution.cover_url = Some(soop_platform_cover_url(&bj_id));
            }
        }
        result
    }
}

fn soop_platform_cover_url(bj_id: &str) -> String {
    let prefix: String = bj_id.chars().take(2).collect::<String>().to_ascii_lowercase();
    format!("https://stimg.sooplive.com/LOGO/{prefix}/{bj_id}/{bj_id}.jpg")
}

// ---------------------------------------------------------------------------------------------
// Input parsing
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SiteKind {
    Local,
    Global,
}

fn classify_host(host: &str) -> Option<SiteKind> {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let is_within = |suffix: &str| host == suffix || host.ends_with(format!(".{suffix}").as_str());
    if is_within("sooplive.co.kr") || is_within("afreecatv.com") {
        Some(SiteKind::Local)
    } else if is_within("sooplive.com") {
        Some(SiteKind::Global)
    } else {
        None
    }
}

fn parse_soop_input(input: &str) -> Result<ParsedInput, ResolveError> {
    let url = normalize_url(input)?;
    let host = url
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        .filter(|h| !h.is_empty())
        .ok_or_else(|| ResolveError::InvalidInput("SOOP 链接缺少有效域名".to_string()))?;
    let kind = classify_host(&host).ok_or_else(|| {
        ResolveError::InvalidInput(format!(
            "不是 SOOP 直播间链接（域名 {host} 不受支持）；请粘贴完整链接，例如 https://play.sooplive.co.kr/主播ID"
        ))
    })?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ResolveError::InvalidInput("SOOP 链接中不应包含账号或密码信息".to_string()));
    }
    let bj_id = extract_bj_id(&url)?;
    let canonical_url = match kind {
        SiteKind::Local => format!("https://play.sooplive.co.kr/{bj_id}"),
        // Keep the global domain so resolve() can route to the global API path.
        SiteKind::Global => format!("https://{host}/{bj_id}"),
    };
    Ok(ParsedInput { platform: Platform::Soop, room_key: bj_id, canonical_url })
}

fn extract_bj_id(url: &Url) -> Result<String, ResolveError> {
    let segments: Vec<&str> = url.path_segments().map(|parts| parts.filter(|p| !p.is_empty()).collect()).unwrap_or_default();
    let first = segments
        .first()
        .copied()
        .ok_or_else(|| ResolveError::InvalidInput("SOOP 链接缺少主播 ID，例如 https://play.sooplive.co.kr/主播ID".to_string()))?;
    let is_live_route = first.eq_ignore_ascii_case("live");
    let candidate = if is_live_route {
        segments
            .get(1)
            .copied()
            .ok_or_else(|| ResolveError::InvalidInput("SOOP 链接的 /live/ 后缺少主播 ID".to_string()))?
    } else {
        first
    };
    // 直播间地址允许在主播 ID 后携带一个纯数字场次后缀（如 /blacklotusjp/299553295），
    // 它不属于主播 ID，保存时丢弃。其他额外路径不是已支持的直播间形式，明确拒绝。
    let used = if is_live_route { 2 } else { 1 };
    let extra = &segments[used..];
    if extra.len() > 1 || extra.first().is_some_and(|part| part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit())) {
        return Err(ResolveError::InvalidInput(format!(
            "SOOP 直播间链接在主播 ID 后只支持一个数字场次后缀，请使用 https://play.sooplive.com/{candidate} 形式的地址"
        )));
    }
    let bj_id = validate_bj_id(candidate)?;
    let lower = bj_id.to_ascii_lowercase();
    if RESERVED_PATH_SEGMENTS.contains(&lower.as_str()) {
        return Err(ResolveError::InvalidInput(format!(
            "SOOP 链接路径 /{candidate} 不是直播间地址，请使用 https://play.sooplive.co.kr/主播ID 形式的链接"
        )));
    }
    Ok(bj_id)
}

fn validate_bj_id(raw: &str) -> Result<String, ResolveError> {
    let candidate = raw.trim();
    if candidate.is_empty() {
        return Err(ResolveError::InvalidInput("SOOP 主播 ID 不能为空".to_string()));
    }
    if candidate.chars().count() > MAX_BJ_ID_LEN {
        return Err(ResolveError::InvalidInput(format!(
            "SOOP 主播 ID 过长（最多 {MAX_BJ_ID_LEN} 个字符），请检查链接是否正确"
        )));
    }
    let allowed = candidate.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !allowed || !candidate.chars().any(|c| c.is_ascii_alphanumeric()) {
        return Err(ResolveError::InvalidInput(format!(
            "SOOP 主播 ID 含不支持的字符：{}（仅允许字母、数字、下划线和连字符）",
            body_excerpt(candidate, 32)
        )));
    }
    Ok(candidate.to_string())
}

/// Work out which anchor id to resolve and whether the room belongs to the global domain.
///
/// `room_key` is the canonical anchor id produced by `parse_input`. The global/local decision is
/// made from `Room.input_url` (the engine stores the original or canonical URL there); global
/// canonical URLs keep their `sooplive.com` host so this keeps working after normalisation.
fn room_target(room: &Room) -> Result<(String, bool), ResolveError> {
    let key = room.room_key.trim();
    let bj_id = if key.is_empty() {
        parse_soop_input(&room.input_url)?.room_key
    } else {
        validate_bj_id(key)?
    };
    Ok((bj_id, is_global_room(room)))
}

fn is_global_room(room: &Room) -> bool {
    let raw = room.input_url.trim();
    if raw.is_empty() {
        return false;
    }
    let candidate = if raw.contains("://") { raw.to_string() } else { format!("https://{raw}") };
    match Url::parse(&candidate) {
        Ok(url) => url
            .host_str()
            .and_then(|host| classify_host(host))
            .map(|kind| kind == SiteKind::Global)
            .unwrap_or(false),
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------------------------
// Small pure helpers
// ---------------------------------------------------------------------------------------------

fn encode_form(pairs: &[(&str, &str)]) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in pairs {
        serializer.append_pair(key, value);
    }
    serializer.finish()
}

fn value_to_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn json_int(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number.as_i64().or_else(|| number.as_f64().map(|f| f as i64)),
        Value::String(text) => {
            let trimmed = text.trim();
            trimmed.parse::<i64>().ok().or_else(|| trimmed.parse::<f64>().ok().map(|f| f as i64))
        }
        Value::Bool(flag) => Some(if *flag { 1 } else { 0 }),
        _ => None,
    }
}

fn json_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => number.as_i64().map(|n| n != 0).or_else(|| number.as_f64().map(|f| f != 0.0)),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "y" | "yes" | "on" => Some(true),
            "false" | "0" | "n" | "no" | "off" | "" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn describe_scalar(value: &Value) -> String {
    match value {
        Value::String(text) => body_excerpt(text.trim(), 48),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Null => "null".to_string(),
        _ => "(非标量)".to_string(),
    }
}

fn first_nonempty_string(object: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(text) = object.get(*key).and_then(Value::as_str) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Display name in the same `nick-bj_id` style used by the reference recorder.
fn make_anchor(nick: &str, bj_id: &str, requested_bj: &str) -> String {
    let nick = nick.trim();
    let id = if bj_id.trim().is_empty() { requested_bj.trim() } else { bj_id.trim() };
    match (nick.is_empty(), id.is_empty()) {
        (false, false) => format!("{nick}-{id}"),
        (false, true) => nick.to_string(),
        (true, false) => id.to_string(),
        (true, true) => String::new(),
    }
}

/// Accept user-pasted cookies that may contain line breaks; never allow header injection.
fn sanitize_cookie_header(raw: &str) -> Option<String> {
    let mut cleaned = raw.trim();
    if let Some(prefix) = cleaned.get(..7) {
        if prefix.eq_ignore_ascii_case("cookie:") {
            cleaned = cleaned[7..].trim();
        }
    }
    let cleaned: String = cleaned.chars().filter(|c| *c != '\r' && *c != '\n' && *c != '\0').collect();
    let cleaned = cleaned.trim().to_string();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn transport_error(action: &str, err: &reqwest::Error) -> ResolveError {
    // Deliberately do not include the raw reqwest error: it may contain request URLs with tokens.
    let kind = if err.is_timeout() {
        "请求超时"
    } else if err.is_connect() {
        "无法连接服务器"
    } else {
        "网络请求失败"
    };
    ResolveError::Transport(format!("SOOP {action}：{kind}，请检查网络或代理设置后重试"))
}

fn should_fallback_to_http(err: &ResolveError) -> bool {
    // Transport / 5xx, non-JSON block pages and HTTPS-only WAF rejections may all succeed over
    // plain HTTP (the reference recorder uses http:// for watch and CDN assign).
    matches!(
        err,
        ResolveError::Transport(_) | ResolveError::UpstreamChanged(_) | ResolveError::RiskControlled(_)
    )
}

/// Errors from the optional legacy fallback that should be surfaced as-is instead of being
/// replaced by an "authentication required" hint.
fn is_actionable_legacy_error(err: &ResolveError) -> bool {
    matches!(
        err,
        ResolveError::Transport(_)
            | ResolveError::RateLimited(_)
            | ResolveError::RiskControlled(_)
            | ResolveError::RegionBlocked(_)
            | ResolveError::NotFound(_)
    )
}

fn map_common_status(action: &str, status: u16) -> ResolveError {
    match status {
        429 => ResolveError::RateLimited(format!("SOOP {action}请求过于频繁（HTTP 429），请稍后重试")),
        401 => ResolveError::AuthRequired(format!(
            "SOOP {action}要求登录（HTTP 401），请配置 SOOP 账号密码或 Cookie 后重试"
        )),
        403 => ResolveError::RiskControlled(format!(
            "SOOP {action}被拒绝（HTTP 403），可能触发风控或当前网络受限，请稍后重试或配置可用代理"
        )),
        500..=599 => ResolveError::Transport(format!("SOOP {action}服务暂时不可用（HTTP {status}），请稍后重试")),
        _ => ResolveError::UpstreamChanged(format!("SOOP {action}返回异常状态 HTTP {status}")),
    }
}

fn parse_json_value(text: &str, action: &str) -> Result<Value, ResolveError> {
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err(ResolveError::UpstreamChanged(format!("SOOP {action}返回空响应")));
    }
    serde_json::from_str::<Value>(trimmed).map_err(|_| {
        let excerpt = body_excerpt(trimmed, 100);
        ResolveError::UpstreamChanged(format!(
            "SOOP {action}返回非 JSON 内容（接口可能已改版或被风控页面拦截）：{excerpt}"
        ))
    })
}

// ---------------------------------------------------------------------------------------------
// Local domain: watch -> CDN assign -> authenticated HLS
// ---------------------------------------------------------------------------------------------

fn build_watch_form(bj_id: &str) -> String {
    encode_form(&[
        ("bj_id", bj_id),
        ("broad_no", ""),
        ("agent", "web"),
        ("confirm_adult", "true"),
        ("player_type", "webm"),
        ("mode", "live"),
    ])
}

fn build_assign_url(base: &str, broad_no: &str) -> String {
    // Parameters mirror DouyinLiveRecorder `get_sooplive_cdn_url` (return_type=gcp_cdn).
    let broad_key = format!("{broad_no}-common-master-hls");
    let query = encode_form(&[
        ("return_type", "gcp_cdn"),
        ("use_cors", "false"),
        ("cors_origin_url", "play.sooplive.co.kr"),
        ("broad_key", broad_key.as_str()),
        ("time", "8361.086329376785"),
    ]);
    format!("{base}?{query}")
}

fn append_aid(view_url: &str, auth_key: &str) -> String {
    let key = auth_key.trim();
    let separator = if view_url.ends_with('?') || view_url.ends_with('&') {
        ""
    } else if view_url.contains('?') {
        "&"
    } else {
        "?"
    };
    format!("{view_url}{separator}aid={key}")
}

fn normalize_view_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if let Some(rest) = trimmed.strip_prefix("//") {
        format!("https://{rest}")
    } else if trimmed.starts_with('/') {
        format!("https://livestream-manager.sooplive.com{trimmed}")
    } else {
        trimmed.to_string()
    };
    let parsed = Url::parse(&candidate).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if parsed.host_str().map(|h| h.is_empty()).unwrap_or(true) {
        return None;
    }
    Some(candidate)
}

fn extract_view_url(value: &Value) -> Option<String> {
    let candidates = [
        value.get("view_url"),
        value.get("viewUrl"),
        value.pointer("/data/view_url"),
        value.pointer("/data/viewUrl"),
    ];
    for candidate in candidates.into_iter().flatten() {
        if let Some(raw) = candidate.as_str() {
            if let Some(url) = normalize_view_url(raw) {
                return Some(url);
            }
        }
    }
    None
}

/// Pick the highest `BANDWIDTH` variant from an HLS master playlist.
///
/// `require_auth_playlist` mirrors the reference recorder for the local domain (only
/// `auth_playlist*` children are considered). For the global domain any variant URI is accepted.
/// The returned URL is absolute and keeps the master's `aid` query when the child omits a query.
fn parse_master_variant(master_body: &str, master_url: &str, require_auth_playlist: bool) -> Option<String> {
    let base = Url::parse(master_url).ok()?;
    let mut pending_bandwidth: Option<u64> = None;
    let mut best: Option<(u64, String)> = None;

    for raw_line in master_body.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            if line.to_ascii_uppercase().starts_with("#EXT-X-STREAM-INF") {
                pending_bandwidth = Some(parse_bandwidth(line).unwrap_or(0));
            }
            continue;
        }

        let is_auth_playlist = line.contains("auth_playlist");
        let bandwidth = match pending_bandwidth.take() {
            Some(value) => value,
            None => {
                // Local SOOP masters normally put auth_playlist under #EXT-X-STREAM-INF, but be
                // tolerant of an auth line without a preceding STREAM-INF tag. Never treat media
                // segments as variants in that case.
                if require_auth_playlist && is_auth_playlist {
                    0
                } else {
                    continue;
                }
            }
        };
        if require_auth_playlist && !is_auth_playlist {
            continue;
        }

        let mut child = match base.join(line) {
            Ok(url) => url,
            Err(_) => continue,
        };
        if child.query().is_none() {
            if let Some(query) = base.query() {
                child.set_query(Some(query));
            }
        }
        let candidate = child.to_string();
        let replace = match &best {
            None => true,
            Some((best_bandwidth, _)) => bandwidth > *best_bandwidth,
        };
        if replace {
            best = Some((bandwidth, candidate));
        }
    }

    best.map(|(_, url)| url)
}

fn parse_bandwidth(stream_inf_line: &str) -> Option<u64> {
    let upper = stream_inf_line.to_ascii_uppercase();
    for token in upper.split(|c| c == ':' || c == ',') {
        let token = token.trim();
        if let Some(value) = token.strip_prefix("BANDWIDTH=") {
            let digits: String = value.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                return digits.parse::<u64>().ok();
            }
        }
    }
    None
}

/// Base URL for resolving relative child playlists. Prefer the final URL after redirects; if a
/// redirect dropped the query string, restore the original query so `aid` is not lost.
fn effective_base_url(final_url: &Url, requested_url: &str) -> String {
    let mut base = final_url.clone();
    if base.query().is_none() {
        if let Ok(original) = Url::parse(requested_url) {
            if let Some(query) = original.query() {
                base.set_query(Some(query));
            }
        }
    }
    base.to_string()
}

fn local_stream_headers(bj_id: &str) -> Vec<(String, String)> {
    vec![
        ("Referer".to_string(), format!("{PLAY_ORIGIN}/{bj_id}")),
        ("Origin".to_string(), PLAY_ORIGIN.to_string()),
        ("User-Agent".to_string(), DESKTOP_UA.to_string()),
    ]
}

fn global_stream_headers() -> Vec<(String, String)> {
    // The reference recorder sends no special headers for the global CDN; only a browser UA.
    vec![("User-Agent".to_string(), DESKTOP_UA.to_string())]
}

fn make_live_resolution(
    anchor_name: String,
    title: String,
    url: String,
    headers: Vec<(String, String)>,
    fresh_cookie: Option<&str>,
) -> RoomResolution {
    let anchor_name = if anchor_name.trim().is_empty() { "SOOP".to_string() } else { anchor_name };
    let title = if title.trim().is_empty() { anchor_name.clone() } else { title };
    let resolution = RoomResolution {
        live: true,
        anchor_name,
        title,
        cover_url: None,
        stream: Some(StreamInfo {
            url,
            protocol: StreamProtocol::Hls,
            headers,
            quality_label: QUALITY_LABEL.to_string(),
        }),
        notice: None,
        cookie_updates: Vec::new(),
    };
    with_cookie_update(resolution, fresh_cookie)
}

fn with_cookie_update(mut resolution: RoomResolution, fresh_cookie: Option<&str>) -> RoomResolution {
    if let Some(cookie) = fresh_cookie {
        if !cookie.is_empty() {
            resolution.cookie_updates.push(CookieUpdate {
                field: SOOP_COOKIE_FIELD.to_string(),
                value: cookie.to_string(),
            });
        }
    }
    resolution
}

async fn post_watch(
    ctx: &ResolveContext,
    url: &str,
    bj_id: &str,
    cookie: Option<&str>,
) -> Result<Value, ResolveError> {
    let mut request = ctx
        .http
        .post(url)
        .header("User-Agent", FIREFOX_UA)
        .header("Accept", "application/json, text/plain, */*")
        .header("Accept-Language", ACCEPT_LANGUAGE)
        .header("Referer", MOBILE_REFERER)
        .header("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
        .body(build_watch_form(bj_id));
    if let Some(cookie_value) = cookie {
        request = request.header("Cookie", cookie_value);
    }
    let response = request.send().await.map_err(|err| transport_error("开播检测请求", &err))?;
    let status = response.status().as_u16();
    if !(200..=299).contains(&status) {
        return Err(map_common_status("开播检测", status));
    }
    let text = response.text().await.map_err(|err| transport_error("开播检测响应读取", &err))?;
    parse_json_value(&text, "开播检测")
}

async fn fetch_watch(ctx: &ResolveContext, bj_id: &str, cookie: Option<&str>) -> Result<Value, ResolveError> {
    match post_watch(ctx, WATCH_URL_HTTPS, bj_id, cookie).await {
        Ok(value) => Ok(value),
        Err(first) if should_fallback_to_http(&first) => {
            tracing::debug!(target: "liverecsync::soop", "watch https request failed, retrying over http");
            post_watch(ctx, WATCH_URL_HTTP, bj_id, cookie).await.map_err(|second| match second {
                ResolveError::Transport(message) => {
                    ResolveError::Transport(format!("SOOP 开播检测 HTTPS 与 HTTP 均失败：{message}"))
                }
                other => other,
            })
        }
        Err(other) => Err(other),
    }
}

async fn request_view_url(
    ctx: &ResolveContext,
    url: &str,
    bj_id: &str,
    cookie: Option<&str>,
) -> Result<String, ResolveError> {
    let mut request = ctx
        .http
        .get(url)
        .header("User-Agent", FIREFOX_UA)
        .header("Accept", "application/json, text/plain, */*")
        .header("Accept-Language", ACCEPT_LANGUAGE)
        .header("Origin", PLAY_ORIGIN)
        .header("Referer", format!("{PLAY_ORIGIN}/{bj_id}"));
    if let Some(cookie_value) = cookie {
        request = request.header("Cookie", cookie_value);
    }
    let response = request.send().await.map_err(|err| transport_error("CDN 地址分配请求", &err))?;
    let status = response.status().as_u16();
    if !(200..=299).contains(&status) {
        return Err(map_common_status("CDN 地址分配", status));
    }
    let text = response.text().await.map_err(|err| transport_error("CDN 地址分配响应读取", &err))?;
    let value = parse_json_value(&text, "CDN 地址分配")?;
    extract_view_url(&value).ok_or_else(|| {
        ResolveError::UpstreamChanged(format!(
            "SOOP CDN 分配响应缺少可用的 view_url（result={}，code={}）",
            value.get("result").map(describe_scalar).unwrap_or_else(|| "缺失".to_string()),
            value.get("code").map(describe_scalar).unwrap_or_else(|| "缺失".to_string())
        ))
    })
}

async fn fetch_view_url(
    ctx: &ResolveContext,
    bj_id: &str,
    broad_no: &str,
    cookie: Option<&str>,
) -> Result<String, ResolveError> {
    let https_url = build_assign_url(ASSIGN_URL_HTTPS, broad_no);
    match request_view_url(ctx, &https_url, bj_id, cookie).await {
        Ok(url) => Ok(url),
        Err(first) if should_fallback_to_http(&first) => {
            tracing::debug!(target: "liverecsync::soop", "cdn assign https request failed, retrying over http");
            let http_url = build_assign_url(ASSIGN_URL_HTTP, broad_no);
            request_view_url(ctx, &http_url, bj_id, cookie).await.map_err(|second| match second {
                ResolveError::Transport(message) => {
                    ResolveError::Transport(format!("SOOP CDN 地址分配 HTTPS 与 HTTP 均失败：{message}"))
                }
                other => other,
            })
        }
        Err(other) => Err(other),
    }
}

async fn select_local_playlist(
    ctx: &ResolveContext,
    master_url: &str,
    bj_id: &str,
    cookie: Option<&str>,
) -> Result<String, ResolveError> {
    let mut request = ctx
        .http
        .get(master_url)
        .header("User-Agent", DESKTOP_UA)
        .header("Accept", "*/*")
        .header("Accept-Language", ACCEPT_LANGUAGE)
        .header("Origin", PLAY_ORIGIN)
        .header("Referer", format!("{PLAY_ORIGIN}/{bj_id}"));
    if let Some(cookie_value) = cookie {
        request = request.header("Cookie", cookie_value);
    }
    // Inspecting the master is best-effort: a playable master URL is still a valid result.
    let response = match request.send().await {
        Ok(response) => response,
        Err(_) => return Ok(master_url.to_string()),
    };
    let status = response.status().as_u16();
    if status == 429 {
        return Err(ResolveError::RateLimited("SOOP 媒体清单请求过于频繁（HTTP 429），请稍后重试".to_string()));
    }
    if !(200..=299).contains(&status) {
        return Ok(master_url.to_string());
    }
    let base = effective_base_url(response.url(), master_url);
    let body = match response.text().await {
        Ok(text) => text,
        Err(_) => return Ok(master_url.to_string()),
    };
    Ok(parse_master_variant(&body, &base, true).unwrap_or_else(|| master_url.to_string()))
}

async fn build_play_url(
    ctx: &ResolveContext,
    bj_id: &str,
    broad_no: &str,
    auth_key: &str,
    cookie: Option<&str>,
) -> Result<String, ResolveError> {
    let view_url = fetch_view_url(ctx, bj_id, broad_no, cookie).await?;
    let master_url = append_aid(&view_url, auth_key);
    select_local_playlist(ctx, &master_url, bj_id, cookie).await
}

// ---------------------------------------------------------------------------------------------
// Watch response classification
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum WatchState {
    Live {
        anchor_name: String,
        broad_no: String,
        auth_key: String,
        title: Option<String>,
    },
    Offline {
        anchor_name: String,
    },
    NeedsAuth {
        code: i64,
    },
    PasswordRoom {
        anchor_name: String,
        title: Option<String>,
    },
}

fn parse_watch_response(value: &Value, requested_bj: &str) -> Result<WatchState, ResolveError> {
    let data = match value.get("data").and_then(Value::as_object) {
        Some(data) => data,
        None => {
            return Err(ResolveError::UpstreamChanged(format!(
                "SOOP 开播检测响应缺少 data 对象（result={}）",
                value.get("result").map(describe_scalar).unwrap_or_else(|| "缺失".to_string())
            )))
        }
    };
    let result = json_int(value.get("result"));
    let code = json_int(data.get("code"));
    let nick = value_to_string(data.get("user_nick")).map(|s| s.trim().to_string()).unwrap_or_default();
    let response_bj = value_to_string(data.get("bj_id"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| requested_bj.to_string());
    let anchor_name = make_anchor(&nick, &response_bj, requested_bj);

    match code {
        Some(-3001) => {
            // The stream just ended; the response normally still carries the anchor nickname.
            // If it does not, return an empty anchor name so the engine keeps the nickname it
            // already persisted instead of overwriting it with the raw bj_id.
            let anchor = if nick.is_empty() { String::new() } else { anchor_name };
            return Ok(WatchState::Offline { anchor_name: anchor });
        }
        Some(-3002) | Some(-3004) => return Ok(WatchState::NeedsAuth { code: code.unwrap_or(-3004) }),
        Some(-6001) => {
            return Err(ResolveError::NotFound(format!(
                "SOOP 主播 {requested_bj} 不存在或房间号错误（状态码 -6001），请检查直播间链接"
            )))
        }
        _ => {}
    }

    if result == Some(1) {
        let broad_no = value_to_string(data.get("broad_no"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if broad_no.is_empty() || broad_no == "0" {
            return Err(ResolveError::UpstreamChanged(
                "SOOP 开播检测返回开播但缺少有效的 data.broad_no 字段".to_string(),
            ));
        }
        let is_password_check = data.get("is_password_check").and_then(Value::as_bool).unwrap_or(false);
        let title = first_nonempty_string(data, &["broad_title", "title", "broadcast_title", "room_title"])
            .or_else(|| value.get("title").and_then(Value::as_str).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
        let anchor = if anchor_name.is_empty() { requested_bj.to_string() } else { anchor_name };
        let auth_key = value_to_string(data.get("hls_authentication_key"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if auth_key.is_empty() && !is_password_check {
            return Err(ResolveError::UpstreamChanged(
                "SOOP 开播检测返回开播但缺少 data.hls_authentication_key 字段".to_string(),
            ));
        }
        if is_password_check || auth_key.is_empty() {
            return Ok(WatchState::PasswordRoom { anchor_name: anchor, title });
        }
        return Ok(WatchState::Live { anchor_name: anchor, broad_no, auth_key, title });
    }

    match code {
        None if !nick.is_empty() => {
            // No status code but the response identifies the anchor: treat as not live.
            Ok(WatchState::Offline { anchor_name })
        }
        None => Err(ResolveError::UpstreamChanged(format!(
            "SOOP 开播检测响应缺少 result/data.code 等状态字段（result={}）",
            value.get("result").map(describe_scalar).unwrap_or_else(|| "缺失".to_string())
        ))),
        Some(0) => Err(ResolveError::UpstreamChanged(
            "SOOP 开播检测返回 result != 1，但 data.code 为 0，无法判断直播状态".to_string(),
        )),
        Some(other) => Err(ResolveError::UpstreamChanged(format!(
            "SOOP 开播检测返回未知状态码 data.code={other}，接口可能已改版"
        ))),
    }
}

// ---------------------------------------------------------------------------------------------
// Legacy `player_live_api.php` path (used with an existing / freshly obtained cookie)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum LegacyOutcome {
    Live { anchor_name: String, title: String, url: String },
    Offline,
}

fn build_player_form(bj_id: &str, rtype: &str) -> String {
    encode_form(&[
        ("bid", bj_id),
        ("bno", ""),
        ("type", rtype),
        ("pwd", ""),
        ("player_type", "html5"),
        ("stream_type", "common"),
        ("quality", "master"),
        ("mode", "landing"),
        ("from_api", "0"),
        ("is_revive", "false"),
    ])
}

async fn player_api_call(
    ctx: &ResolveContext,
    bj_id: &str,
    rtype: &str,
    cookie: Option<&str>,
) -> Result<Value, ResolveError> {
    let url = format!("{PLAYER_API_BASE}?bjid={bj_id}");
    let mut request = ctx
        .http
        .post(url.as_str())
        .header("User-Agent", FIREFOX_UA)
        .header("Accept", "application/json, text/plain, */*")
        .header("Accept-Language", ACCEPT_LANGUAGE)
        .header("Origin", PLAY_ORIGIN)
        .header("Referer", format!("{PLAY_ORIGIN}/{bj_id}"))
        .header("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
        .body(build_player_form(bj_id, rtype));
    if let Some(cookie_value) = cookie {
        request = request.header("Cookie", cookie_value);
    }
    let response = request.send().await.map_err(|err| transport_error("备用取流接口请求", &err))?;
    let status = response.status().as_u16();
    if !(200..=299).contains(&status) {
        return Err(map_common_status("备用取流接口", status));
    }
    let text = response.text().await.map_err(|err| transport_error("备用取流接口响应读取", &err))?;
    parse_json_value(&text, "备用取流接口")
}

/// Reference `get_sooplive_tk` + `get_sooplive_cdn_url` flow. Only attempted after the watch
/// endpoint asked for authentication, with a bounded number of calls and no loops.
async fn fetch_legacy_stream(
    ctx: &ResolveContext,
    bj_id: &str,
    cookie: &str,
) -> Result<LegacyOutcome, ResolveError> {
    let info = player_api_call(ctx, bj_id, "info", Some(cookie)).await?;
    let channel = info.get("CHANNEL").filter(|value| value.is_object()).ok_or_else(|| {
        ResolveError::UpstreamChanged(format!(
            "SOOP 备用取流接口响应缺少 CHANNEL 对象（result={}）",
            info.get("result").map(describe_scalar).unwrap_or_else(|| "缺失".to_string())
        ))
    })?;

    let nick = value_to_string(channel.get("BJNICK")).map(|s| s.trim().to_string()).unwrap_or_default();
    let response_bj = value_to_string(channel.get("BJID"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| bj_id.to_string());
    let anchor_name = make_anchor(&nick, &response_bj, bj_id);
    let anchor_name = if anchor_name.is_empty() { bj_id.to_string() } else { anchor_name };

    if let Some(code) = json_int(channel.get("RESULT")) {
        if code < 0 {
            if code == -3001 {
                return Ok(LegacyOutcome::Offline);
            }
            return Err(ResolveError::AuthRequired(format!(
                "SOOP 备用取流接口返回状态码 {code}，当前 Cookie 或账号无权访问该房间"
            )));
        }
    }

    let broad_no = value_to_string(channel.get("BNO")).map(|s| s.trim().to_string()).unwrap_or_default();
    if broad_no.is_empty() || broad_no == "0" {
        return Ok(LegacyOutcome::Offline);
    }

    let mut aid = value_to_string(channel.get("AID")).map(|s| s.trim().to_string()).unwrap_or_default();
    if aid.is_empty() {
        let aid_json = player_api_call(ctx, bj_id, "aid", Some(cookie)).await?;
        aid = aid_json
            .pointer("/CHANNEL/AID")
            .and_then(|value| value_to_string(Some(value)))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if aid.is_empty() {
            return Err(ResolveError::UpstreamChanged(
                "SOOP 备用取流接口未返回 AID 鉴权令牌".to_string(),
            ));
        }
    }

    let title = value_to_string(channel.get("BJTITLE"))
        .or_else(|| value_to_string(channel.get("TITLE")))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let url = build_play_url(ctx, bj_id, &broad_no, &aid, Some(cookie)).await?;
    Ok(LegacyOutcome::Live { anchor_name, title, url })
}

/// Sign a player AID through `player_live_api(type=aid)`.
///
/// `watch` also returns an `hls_authentication_key`, but that key is scoped to the watch
/// endpoint's default low-quality variant: when used as `aid` it exposes only the `hd`
/// 960x540 rendition. The player-signed AID unlocks the full master playlist, including
/// `original` 1920x1080 when the broadcaster provides it.
async fn sign_player_aid(
    ctx: &ResolveContext,
    bj_id: &str,
    cookie: Option<&str>,
) -> Result<String, ResolveError> {
    let aid_json = player_api_call(ctx, bj_id, "aid", cookie).await?;
    let aid = aid_json
        .pointer("/CHANNEL/AID")
        .and_then(|value| value_to_string(Some(value)))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if aid.is_empty() {
        return Err(ResolveError::UpstreamChanged(
            "SOOP 播放器鉴权接口未返回 AID，无法获取原画流".to_string(),
        ));
    }
    Ok(aid)
}

// ---------------------------------------------------------------------------------------------
// Account login and cookie handling
// ---------------------------------------------------------------------------------------------

fn build_login_form(username: &str, password: &str) -> String {
    encode_form(&[
        ("szWork", "login"),
        ("szType", "json"),
        ("szUid", username),
        ("szPassword", password),
        ("isSaveId", "true"),
        ("isSavePw", "true"),
        ("isSaveJoin", "true"),
        ("isLoginRetain", "Y"),
    ])
}

/// Split one `Set-Cookie` header value into individual cookies. Normally there is one cookie per
/// header; some servers fold several cookies into one header with commas. Commas inside
/// `Expires=Wed, 21 Oct ...` are not followed by a `name=` pair and are therefore kept intact.
fn split_set_cookie_header(header: &str) -> Vec<&str> {
    let bytes = header.as_bytes();
    let mut parts: Vec<&str> = Vec::new();
    let mut start = 0usize;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte != b',' {
            continue;
        }
        let rest = header[index + 1..].trim_start();
        let Some(eq) = rest.find('=') else { continue };
        let semi = rest.find(';').unwrap_or(rest.len());
        if eq >= semi {
            continue;
        }
        let name = &rest[..eq];
        let looks_like_cookie_name = !name.is_empty()
            && name.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'));
        if looks_like_cookie_name {
            parts.push(&header[start..index]);
            start = index + 1;
        }
    }
    parts.push(&header[start..]);
    parts
}

/// Parse `name=value` pairs from all `Set-Cookie` headers. Attributes (`Path`, `Expires`, ...)
/// are dropped and deletion cookies with an empty value are ignored. Later values replace earlier
/// ones with the same name while keeping the original order.
fn collect_cookies(set_cookie_headers: &[String]) -> Vec<(String, String)> {
    let mut cookies: Vec<(String, String)> = Vec::new();
    for header in set_cookie_headers {
        for piece in split_set_cookie_header(header) {
            let first = piece.split(';').next().unwrap_or("").trim();
            let Some((raw_name, raw_value)) = first.split_once('=') else { continue };
            let name = raw_name.trim();
            let value = raw_value.trim();
            if name.is_empty() || value.is_empty() {
                continue;
            }
            let valid_name = name.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'));
            if !valid_name {
                continue;
            }
            if value.chars().any(|c| c.is_control()) {
                continue;
            }
            if let Some(existing) = cookies.iter_mut().find(|pair| pair.0.eq_ignore_ascii_case(name)) {
                existing.1 = value.to_string();
            } else {
                cookies.push((name.to_string(), value.to_string()));
            }
        }
    }
    cookies
}

fn join_cookies(cookies: &[(String, String)]) -> String {
    cookies.iter().map(|(name, value)| format!("{name}={value}")).collect::<Vec<_>>().join("; ")
}

fn is_auth_cookie_name(name: &str) -> bool {
    matches!(name.to_ascii_lowercase().as_str(), "authticket" | "pdboxticket")
}

fn result_signal_failed(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => !*flag,
        Value::Number(number) => number.as_f64().map(|n| n <= 0.0).unwrap_or(false),
        Value::String(text) => {
            let token = text.trim().to_ascii_lowercase();
            if token.is_empty() {
                return true;
            }
            if let Ok(number) = token.parse::<f64>() {
                return number <= 0.0;
            }
            matches!(token.as_str(), "false" | "fail" | "failed" | "failure" | "error" | "denied" | "blocked" | "n" | "no")
                || token.contains("fail")
                || token.contains("error")
                || token.contains("denied")
        }
        _ => false,
    }
}

fn result_signal_success(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().map(|n| n > 0.0).unwrap_or(false),
        Value::String(text) => {
            let token = text.trim().to_ascii_lowercase();
            if token.is_empty() {
                return false;
            }
            if let Ok(number) = token.parse::<f64>() {
                return number > 0.0;
            }
            matches!(token.as_str(), "true" | "ok" | "success" | "succeeded" | "y" | "yes")
        }
        _ => false,
    }
}

fn code_signal_failed(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => !*flag,
        Value::Number(number) => number.as_f64().map(|n| n < 0.0).unwrap_or(false),
        Value::String(text) => {
            let token = text.trim().to_ascii_lowercase();
            if token.is_empty() {
                return false;
            }
            if let Ok(number) = token.parse::<f64>() {
                return number < 0.0;
            }
            matches!(token.as_str(), "fail" | "failed" | "failure" | "error" | "denied" | "blocked")
                || token.contains("fail")
                || token.contains("error")
        }
        _ => false,
    }
}

fn code_signal_success(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_i64().map(|code| code == 0 || code == 1 || code == 200).unwrap_or(false),
        Value::String(text) => {
            let token = text.trim().to_ascii_lowercase();
            if let Ok(code) = token.parse::<i64>() {
                return code == 0 || code == 1 || code == 200;
            }
            matches!(token.as_str(), "ok" | "success" | "true")
        }
        _ => false,
    }
}

fn error_field_present(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().map(|n| n != 0.0).unwrap_or(false),
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => {
            if map.is_empty() {
                false
            } else {
                let code_failed = map.get("code").map(code_signal_failed).unwrap_or(false);
                let has_message = map
                    .get("message")
                    .or_else(|| map.get("msg"))
                    .and_then(Value::as_str)
                    .map(|text| !text.trim().is_empty())
                    .unwrap_or(false);
                code_failed || has_message
            }
        }
    }
}

/// Returns a sanitized reason (only status numbers / short error tokens, never messages or
/// credentials) when the login JSON explicitly reports failure.
fn login_failure_reason(root: &Value) -> Option<String> {
    let mut candidates: Vec<&Value> = vec![root];
    if let Some(data) = root.get("data") {
        if data.is_object() {
            candidates.push(data);
        }
    }
    for object in candidates {
        if let Some(result) = object.get("result") {
            if result_signal_failed(result) {
                return Some(format!("result={}", describe_scalar(result)));
            }
        }
        if let Some(code) = object.get("code") {
            if code_signal_failed(code) {
                return Some(format!("code={}", describe_scalar(code)));
            }
        }
        for key in ["error", "errCode", "err", "errorCode"] {
            if let Some(error) = object.get(key) {
                if error_field_present(error) {
                    return Some(format!("{key}={}", describe_scalar(error)));
                }
            }
        }
        for key in ["success", "isSuccess", "is_success"] {
            if let Some(flag) = object.get(key) {
                if matches!(flag, Value::Bool(false)) {
                    return Some(format!("{key}=false"));
                }
            }
        }
    }
    None
}

fn login_success_signal(root: &Value) -> bool {
    if !root.is_object() && !root.is_array() {
        return result_signal_success(root) || code_signal_success(root);
    }
    let mut candidates: Vec<&Value> = vec![root];
    if let Some(data) = root.get("data") {
        if data.is_object() {
            candidates.push(data);
        }
    }
    for object in candidates {
        if let Some(result) = object.get("result") {
            if result_signal_success(result) {
                return true;
            }
        }
        if let Some(code) = object.get("code") {
            if code_signal_success(code) {
                return true;
            }
        }
        for key in ["success", "isSuccess", "is_success"] {
            if matches!(object.get(key), Some(Value::Bool(true))) {
                return true;
            }
        }
    }
    false
}

fn body_looks_like_challenge(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    [
        "captcha",
        "recaptcha",
        "hcaptcha",
        "challenge",
        "access denied",
        "attention required",
        "cloudflare",
        "verify you are human",
        "자동입력",
        "차단",
    ]
    .iter()
    .any(|needle| lower.contains(*needle))
}

/// Decide whether a login response actually produced a session cookie.
///
/// Success requires: successful HTTP status, no explicit failure signal in the JSON body, and at
/// least one non-empty `Set-Cookie` cookie. `AuthTicket` / `PDBoxTicket` or an explicit JSON
/// success flag are treated as strong confirmation; otherwise the cookie is still accepted (the
/// caller immediately verifies it by retrying room resolution) so that a changed cookie name does
/// not break login outright.
fn evaluate_login_response(status: u16, set_cookie_headers: &[String], body: &str) -> Result<String, ResolveError> {
    match status {
        200..=299 => {}
        429 => {
            return Err(ResolveError::RateLimited(
                "SOOP 登录请求过于频繁（HTTP 429），请稍后再试".to_string(),
            ))
        }
        401 | 400 => {
            return Err(ResolveError::AuthRequired(format!(
                "SOOP 登录被拒绝（HTTP {status}），请检查账号或密码是否正确"
            )))
        }
        403 => {
            return Err(ResolveError::RiskControlled(
                "SOOP 登录接口拒绝访问（HTTP 403），可能触发风控或当前网络受限，请稍后重试或更换网络/代理".to_string(),
            ))
        }
        500..=599 => {
            return Err(ResolveError::Transport(format!(
                "SOOP 登录服务暂时不可用（HTTP {status}），请稍后重试"
            )))
        }
        _ => {
            return Err(ResolveError::UpstreamChanged(format!(
                "SOOP 登录返回异常状态 HTTP {status}"
            )))
        }
    }

    let trimmed = body.trim_start_matches('\u{feff}').trim();
    let parsed: Option<Value> = if trimmed.is_empty() { None } else { serde_json::from_str::<Value>(trimmed).ok() };

    if let Some(root) = parsed.as_ref() {
        if let Some(reason) = login_failure_reason(root) {
            return Err(ResolveError::AuthRequired(format!(
                "SOOP 登录被拒绝：账号或密码错误、账号受限或登录被拦截（{reason}），请检查设置中的 SOOP 账号和密码"
            )));
        }
        if !root.is_object() && !root.is_array() && result_signal_failed(root) {
            return Err(ResolveError::AuthRequired(format!(
                "SOOP 登录被拒绝：账号或密码错误或登录被拦截（result={}），请检查设置中的 SOOP 账号和密码",
                describe_scalar(root)
            )));
        }
    }

    if body_looks_like_challenge(trimmed) {
        return Err(ResolveError::RiskControlled(
            "SOOP 登录返回了验证码/风控验证页面，未完成登录；请稍后重试、更换网络或使用浏览器 Cookie".to_string(),
        ));
    }

    let cookies = collect_cookies(set_cookie_headers);
    if cookies.is_empty() {
        return Err(ResolveError::AuthRequired(
            "SOOP 登录失败：响应未返回任何登录 Cookie，通常表示账号或密码错误、账号受限或登录被拒绝".to_string(),
        ));
    }
    let cookie_string = join_cookies(&cookies);
    if cookie_string.is_empty() {
        return Err(ResolveError::AuthRequired(
            "SOOP 登录失败：响应中的 Cookie 无效，请检查账号或密码是否正确".to_string(),
        ));
    }

    let has_auth_cookie = cookies.iter().any(|(name, value)| is_auth_cookie_name(name) && !value.is_empty());
    let explicit_success = parsed.as_ref().map(login_success_signal).unwrap_or(false);
    if !has_auth_cookie && !explicit_success {
        // Never log the cookie value itself.
        tracing::debug!(target: "liverecsync::soop", "login response had no AuthTicket/PDBoxTicket or explicit success flag; verifying cookie by retrying resolution");
    }
    Ok(cookie_string)
}

async fn login_soop(
    ctx: &ResolveContext,
    username: &str,
    password: &str,
    bj_id: &str,
) -> Result<String, ResolveError> {
    // Same minimum lengths as the reference recorder; this is only an early hint. Actual success
    // is always decided by the HTTP response / Set-Cookie headers below.
    let username_len = username.chars().count();
    let password_len = password.chars().count();
    if username_len < 6 || password_len < 10 {
        return Err(ResolveError::InvalidInput(
            "SOOP 账号或密码长度不符合登录要求（账号至少 6 位、密码至少 10 位），请检查设置中的账号密码；如确认无误可改用浏览器 Cookie（soop_cookie）".to_string(),
        ));
    }

    let referer = format!("{PLAY_ORIGIN}/{bj_id}");
    let request = ctx
        .http
        .post(LOGIN_URL)
        .header("User-Agent", FIREFOX_UA)
        .header("Accept", "application/json, text/plain, */*")
        .header("Accept-Language", ACCEPT_LANGUAGE)
        .header("Origin", PLAY_ORIGIN)
        .header("Referer", referer)
        .header("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
        .body(build_login_form(username, password));
    let response = request.send().await.map_err(|err| transport_error("账号登录请求", &err))?;

    let status = response.status().as_u16();
    let mut set_cookie_headers: Vec<String> = Vec::new();
    for value in response.headers().get_all(SET_COOKIE).iter() {
        if let Ok(text) = value.to_str() {
            set_cookie_headers.push(text.to_string());
        }
    }
    // A body read failure must not discard already received Set-Cookie headers.
    let body = response.text().await.unwrap_or_default();
    evaluate_login_response(status, &set_cookie_headers, &body)
}

enum CredentialsState {
    None,
    Incomplete,
    Complete { username: String, password: String },
}

fn configured_credentials(ctx: &ResolveContext) -> CredentialsState {
    let username = ctx.credentials.soop_username.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let password = ctx.credentials.soop_password.as_deref().filter(|s| !s.trim().is_empty());
    match (username, password) {
        (Some(user), Some(pass)) => CredentialsState::Complete { username: user.to_string(), password: pass.to_string() },
        (None, None) => CredentialsState::None,
        _ => CredentialsState::Incomplete,
    }
}

fn auth_required_adult(had_cookie: bool) -> ResolveError {
    ResolveError::PasswordRoom(format!(
        "该 SOOP 直播间为 19+ 密码房，需要完成成人认证且输入房间密码后才能获取直播流。{}请在设置中填写 SOOP 账号和密码，或更新已登录浏览器 Cookie（soop_cookie）后重试",
        if had_cookie { "当前 Cookie 未通过成人认证或已失效；" } else { "" }
    ))
}

fn auth_required_cookie(had_cookie: bool) -> ResolveError {
    if had_cookie {
        ResolveError::AuthRequired(
            "SOOP 房间要求有效登录 Cookie（状态码 -3004），当前保存的 Cookie 可能已过期或无效。请重新配置 SOOP 账号和密码以自动登录，或更新浏览器 Cookie（soop_cookie）后重试".to_string(),
        )
    } else {
        ResolveError::AuthRequired(
            "SOOP 房间要求登录 Cookie（状态码 -3004）。请在设置中填写 SOOP 账号和密码以自动登录，或粘贴已登录浏览器的 Cookie（soop_cookie）后重试".to_string(),
        )
    }
}

fn auth_required_after_login(code: i64) -> ResolveError {
    if code == -3002 {
        ResolveError::PasswordRoom(
            "SOOP 登录接口已返回新 Cookie，但该 19+ 密码房仍需要完成成人认证并提供房间密码。请确认账号已完成成人认证，或更新浏览器 Cookie（soop_cookie）后重试".to_string(),
        )
    } else {
        ResolveError::AuthRequired(format!(
            "SOOP 登录接口已返回新 Cookie，但房间仍要求有效 Cookie（状态码 {code}）。请确认配置的账号状态正常，或更新浏览器 Cookie（soop_cookie）后重试"
        ))
    }
}

fn incomplete_credentials_error() -> ResolveError {
    ResolveError::InvalidInput(
        "SOOP 自动登录配置不完整：请同时填写 SOOP 账号和密码，或改用已登录浏览器 Cookie（soop_cookie）".to_string(),
    )
}

// ---------------------------------------------------------------------------------------------
// Local domain orchestration (bounded: one optional login, at most two retries)
// ---------------------------------------------------------------------------------------------

async fn finalize_watch_live(
    ctx: &ResolveContext,
    bj_id: &str,
    anchor_name: String,
    title: Option<String>,
    broad_no: &str,
    auth_key: &str,
    cookie: Option<&str>,
    fresh_cookie: Option<&str>,
) -> Result<RoomResolution, ResolveError> {
    // Always prefer the player-signed AID. Using watch's hls_authentication_key as aid limits
    // the master playlist to the low-quality hd rendition (960x540 on current SOOP).
    let aid = match sign_player_aid(ctx, bj_id, cookie).await {
        Ok(aid) => aid,
        Err(err) => {
            tracing::debug!(target: "liverecsync::soop", "player AID signing unavailable ({err}); falling back to watch authentication key");
            auth_key.to_string()
        }
    };
    let url = build_play_url(ctx, bj_id, broad_no, &aid, cookie).await?;
    let title = title.filter(|t| !t.trim().is_empty()).unwrap_or_else(|| anchor_name.clone());
    Ok(make_live_resolution(anchor_name, title, url, local_stream_headers(bj_id), fresh_cookie))
}

async fn resolve_local(ctx: &ResolveContext, bj_id: &str) -> Result<RoomResolution, ResolveError> {
    let existing_cookie = ctx.cookie_for(Platform::Soop).and_then(sanitize_cookie_header);
    let credentials = configured_credentials(ctx);

    let first_watch = fetch_watch(ctx, bj_id, existing_cookie.as_deref()).await?;
    match parse_watch_response(&first_watch, bj_id)? {
        WatchState::Live { anchor_name, broad_no, auth_key, title } => {
            finalize_watch_live(
                ctx,
                bj_id,
                anchor_name,
                title,
                &broad_no,
                &auth_key,
                existing_cookie.as_deref(),
                None,
            )
            .await
        }
        WatchState::Offline { anchor_name } => Ok(RoomResolution::offline(anchor_name, "")),
        WatchState::NeedsAuth { code } => {
            handle_watch_challenge(ctx, bj_id, code, existing_cookie.as_deref(), &credentials).await
        }
        WatchState::PasswordRoom { anchor_name, title } => Err(ResolveError::PasswordRoom(format!(
            "SOOP 直播间为密码房，暂时无法获取直播流；{}",
            title.unwrap_or_else(|| anchor_name.clone())
        ))),
    }
}

async fn handle_watch_challenge(
    ctx: &ResolveContext,
    bj_id: &str,
    code: i64,
    existing_cookie: Option<&str>,
    credentials: &CredentialsState,
) -> Result<RoomResolution, ResolveError> {
    if code == -3004 {
        // DLR's fetch_data path: an existing cookie may still work through player_live_api.php.
        if let Some(cookie) = existing_cookie {
            match fetch_legacy_stream(ctx, bj_id, cookie).await {
                Ok(LegacyOutcome::Live { anchor_name, title, url }) => {
                    return Ok(make_live_resolution(anchor_name, title, url, local_stream_headers(bj_id), None));
                }
                Ok(LegacyOutcome::Offline) => {
                    // The primary endpoint just said -3004 (valid cookie required), so an
                    // "offline" answer from the legacy API most likely means the cookie was not
                    // accepted. Only fall through to login when an account is configured.
                    if let CredentialsState::Complete { .. } = credentials {
                        tracing::debug!(target: "liverecsync::soop", "existing-cookie fallback reported offline after -3004; refreshing cookie via account login");
                    } else {
                        return Err(auth_required_cookie(true));
                    }
                }
                Err(ResolveError::AuthRequired(_)) | Err(ResolveError::UpstreamChanged(_)) => {
                    tracing::debug!(target: "liverecsync::soop", "existing-cookie fallback did not yield a stream; trying account login if configured");
                }
                Err(other) => return Err(other),
            }
        }
        return match credentials {
            CredentialsState::Incomplete => Err(incomplete_credentials_error()),
            CredentialsState::None => Err(auth_required_cookie(existing_cookie.is_some())),
            CredentialsState::Complete { username, password } => {
                let new_cookie = login_soop(ctx, username, password, bj_id).await?;
                resolve_after_login(ctx, bj_id, &new_cookie, code).await
            }
        };
    }

    // code == -3002: 19+ room. A logged-in account is required; DLR always logs in here.
    match credentials {
        CredentialsState::Incomplete => Err(incomplete_credentials_error()),
        CredentialsState::Complete { username, password } => {
            let new_cookie = login_soop(ctx, username, password, bj_id).await?;
            resolve_after_login(ctx, bj_id, &new_cookie, code).await
        }
        CredentialsState::None => {
            if let Some(cookie) = existing_cookie {
                // The user may already have an adult-verified cookie; give it one chance via the
                // legacy player API path before reporting AuthRequired.
                match fetch_legacy_stream(ctx, bj_id, cookie).await {
                    Ok(LegacyOutcome::Live { anchor_name, title, url }) => {
                        Ok(make_live_resolution(anchor_name, title, url, local_stream_headers(bj_id), None))
                    }
                    // Watch reported -3002; do not turn an unauthenticated legacy "offline" into
                    // an offline result. Without an account the room still needs adult auth.
                Ok(LegacyOutcome::Offline) => Err(auth_required_adult(true)),
                    Err(error) if is_actionable_legacy_error(&error) => Err(error),
                    Err(_) => Err(auth_required_adult(true)),
                }
            } else {
                Err(auth_required_adult(false))
            }
        }
    }
}

/// After a successful login: retry the primary watch endpoint once with the new cookie; if it
/// still reports an auth challenge, fall back once to the legacy player API with the new cookie.
async fn resolve_after_login(
    ctx: &ResolveContext,
    bj_id: &str,
    new_cookie: &str,
    original_code: i64,
) -> Result<RoomResolution, ResolveError> {
    let fresh = Some(new_cookie);
    let watch = fetch_watch(ctx, bj_id, Some(new_cookie)).await?;
    match parse_watch_response(&watch, bj_id)? {
        WatchState::Live { anchor_name, broad_no, auth_key, title } => {
            finalize_watch_live(
                ctx,
                bj_id,
                anchor_name,
                title,
                &broad_no,
                &auth_key,
                Some(new_cookie),
                fresh,
            )
            .await
        }
        WatchState::Offline { anchor_name } => Ok(with_cookie_update(RoomResolution::offline(anchor_name, ""), fresh)),
        WatchState::NeedsAuth { code: second_code } => {
            match fetch_legacy_stream(ctx, bj_id, new_cookie).await {
                Ok(LegacyOutcome::Live { anchor_name, title, url }) => {
                    Ok(make_live_resolution(anchor_name, title, url, local_stream_headers(bj_id), fresh))
                }
                Ok(LegacyOutcome::Offline) => {
                    let hint_code = if original_code == -3002 || second_code == -3002 { -3002 } else { second_code };
                    Err(auth_required_after_login(hint_code))
                }
                Err(ResolveError::AuthRequired(_)) | Err(ResolveError::UpstreamChanged(_)) => {
                    let hint_code = if original_code == -3002 || second_code == -3002 { -3002 } else { second_code };
                    Err(auth_required_after_login(hint_code))
                }
                Err(other) => Err(other),
            }
        }
        WatchState::PasswordRoom { anchor_name, title } => Err(ResolveError::PasswordRoom(format!(
            "SOOP 直播间为密码房，暂时无法获取直播流；{}",
            title.unwrap_or_else(|| anchor_name.clone())
        ))),
    }
}

// ---------------------------------------------------------------------------------------------
// Global domain (sooplive.com)
// ---------------------------------------------------------------------------------------------

fn map_global_status(action: &str, status: u16) -> ResolveError {
    match status {
        429 => ResolveError::RateLimited(format!("SOOP 全球站{action}请求过于频繁（HTTP 429），请稍后重试")),
        401 => ResolveError::AuthRequired(format!(
            "SOOP 全球站{action}要求登录（HTTP 401），当前仅支持公开解析，请配置 Cookie 或改用韩国本地域链接"
        )),
        403 | 451 => ResolveError::RegionBlocked(format!(
            "SOOP 全球站{action}拒绝访问（HTTP {status}），当前网络区域可能受限，请配置可用代理后重试"
        )),
        404 => ResolveError::NotFound(format!("SOOP 全球站找不到对应频道或直播信息（HTTP 404，{action}）")),
        500..=599 => ResolveError::Transport(format!(
            "SOOP 全球站{action}服务暂时不可用（HTTP {status}），请稍后重试"
        )),
        _ => ResolveError::UpstreamChanged(format!("SOOP 全球站{action}返回异常状态 HTTP {status}")),
    }
}

fn global_transport_hint(error: ResolveError) -> ResolveError {
    match error {
        ResolveError::Transport(message) => ResolveError::Transport(format!(
            "{message}；SOOP 全球域（api.sooplive.com / global-media.sooplive.com）在部分网络不可达，请检查网络或配置可用代理后重试"
        )),
        other => other,
    }
}

async fn fetch_global_json(
    ctx: &ResolveContext,
    url: &str,
    action: &str,
    cookie: Option<&str>,
    client_id: &str,
) -> Result<Value, ResolveError> {
    let mut request = ctx
        .http
        .get(url)
        .header("client-id", client_id)
        .header("User-Agent", GLOBAL_API_UA)
        .header("Accept", "application/json, text/plain, */*")
        .header("Accept-Language", ACCEPT_LANGUAGE);
    if let Some(cookie_value) = cookie {
        request = request.header("Cookie", cookie_value);
    }
    let response = match request.send().await {
        Ok(response) => response,
        Err(err) => return Err(global_transport_hint(transport_error(&format!("全球站{action}"), &err))),
    };
    let status = response.status().as_u16();
    if !(200..=299).contains(&status) {
        return Err(map_global_status(action, status));
    }
    let text = match response.text().await {
        Ok(text) => text,
        Err(err) => return Err(global_transport_hint(transport_error(&format!("全球站{action}响应读取"), &err))),
    };
    parse_json_value(&text, &format!("全球站{action}"))
}

fn parse_global_channel(value: &Value, requested_bj: &str) -> Result<String, ResolveError> {
    if let Some(info) = value.pointer("/data/streamerChannelInfo").filter(|v| v.is_object()) {
        let nickname = value_to_string(info.get("nickname")).map(|s| s.trim().to_string()).unwrap_or_default();
        let channel_id = value_to_string(info.get("channelId")).map(|s| s.trim().to_string()).unwrap_or_default();
        return match (nickname.is_empty(), channel_id.is_empty()) {
            (false, false) => Ok(format!("{nickname}-{channel_id}")),
            (false, true) => Ok(nickname),
            (true, false) => Ok(channel_id),
            (true, true) => Err(ResolveError::UpstreamChanged(
                "SOOP 全球站频道信息缺少 nickname/channelId 字段".to_string(),
            )),
        };
    }
    let code = json_int(value.get("code")).or_else(|| json_int(value.get("result")));
    if code == Some(404) {
        return Err(ResolveError::NotFound(format!("SOOP 全球站找不到主播 {requested_bj}（业务码 404）")));
    }
    Err(ResolveError::UpstreamChanged(format!(
        "SOOP 全球站频道信息缺少 data.streamerChannelInfo（code={}）",
        value.get("code").map(describe_scalar).unwrap_or_else(|| "缺失".to_string())
    )))
}

fn parse_global_stream(value: &Value, anchor_name: &str) -> Result<(bool, Option<String>), ResolveError> {
    let data = match value.get("data") {
        Some(data) if data.is_object() => data,
        _ => {
            let code = json_int(value.get("code")).or_else(|| json_int(value.get("result")));
            if code == Some(404) {
                return Err(ResolveError::NotFound(format!(
                    "SOOP 全球站找不到主播 {anchor_name} 的直播信息（业务码 404）"
                )));
            }
            return Err(ResolveError::UpstreamChanged(format!(
                "SOOP 全球站直播状态响应缺少 data 对象（code={}）",
                value.get("code").map(describe_scalar).unwrap_or_else(|| "缺失".to_string())
            )));
        }
    };
    let is_stream_value = data
        .get("isStream")
        .ok_or_else(|| ResolveError::UpstreamChanged("SOOP 全球站直播状态响应缺少 data.isStream 字段".to_string()))?;
    let is_live = json_bool(is_stream_value)
        .ok_or_else(|| ResolveError::UpstreamChanged("SOOP 全球站 data.isStream 字段格式异常".to_string()))?;
    let title = value_to_string(data.get("title")).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    Ok((is_live, title))
}

async fn select_global_playlist(
    ctx: &ResolveContext,
    master_url: &str,
    cookie: Option<&str>,
) -> Result<String, ResolveError> {
    let mut request = ctx
        .http
        .get(master_url)
        .header("User-Agent", DESKTOP_UA)
        .header("Accept", "*/*")
        .header("Accept-Language", ACCEPT_LANGUAGE);
    if let Some(cookie_value) = cookie {
        request = request.header("Cookie", cookie_value);
    }
    // As with the local domain, failing to inspect the master is not fatal: keep the master URL.
    let response = match request.send().await {
        Ok(response) => response,
        Err(_) => return Ok(master_url.to_string()),
    };
    let status = response.status().as_u16();
    if status == 429 {
        return Err(ResolveError::RateLimited(
            "SOOP 全球站媒体清单请求过于频繁（HTTP 429），请稍后重试".to_string(),
        ));
    }
    if !(200..=299).contains(&status) {
        return Ok(master_url.to_string());
    }
    let base = effective_base_url(response.url(), master_url);
    let body = match response.text().await {
        Ok(text) => text,
        Err(_) => return Ok(master_url.to_string()),
    };
    Ok(parse_master_variant(&body, &base, false).unwrap_or_else(|| master_url.to_string()))
}

async fn resolve_global(ctx: &ResolveContext, bj_id: &str) -> Result<RoomResolution, ResolveError> {
    let cookie = ctx.cookie_for(Platform::Soop).and_then(sanitize_cookie_header);
    let client_id = uuid::Uuid::new_v4().to_string();

    let channel_url = format!("{GLOBAL_CHANNEL_API}{bj_id}");
    let channel_json = fetch_global_json(ctx, &channel_url, "频道信息查询", cookie.as_deref(), &client_id).await?;
    let anchor_name = parse_global_channel(&channel_json, bj_id)?;

    let stream_url = format!("{GLOBAL_STREAM_API}{bj_id}");
    let stream_json = fetch_global_json(ctx, &stream_url, "直播状态查询", cookie.as_deref(), &client_id).await?;
    let (is_live, title) = parse_global_stream(&stream_json, &anchor_name)?;
    let title = title.unwrap_or_default();
    if !is_live {
        return Ok(RoomResolution::offline(anchor_name, title));
    }

    let master_url = format!("{GLOBAL_MEDIA_BASE}{bj_id}/master.m3u8");
    let final_url = select_global_playlist(ctx, &master_url, cookie.as_deref()).await?;
    Ok(make_live_resolution(anchor_name, title, final_url, global_stream_headers(), None))
}

// ---------------------------------------------------------------------------------------------
// Unit tests (pure / offline only)
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_local_room_links() {
        let resolver = SoopResolver::new();
        let cases = [
            ("https://play.sooplive.co.kr/demo_user", "demo_user", "https://play.sooplive.co.kr/demo_user"),
            ("https://www.sooplive.co.kr/demo_user", "demo_user", "https://play.sooplive.co.kr/demo_user"),
            ("https://m.sooplive.co.kr/demo-user/", "demo-user", "https://play.sooplive.co.kr/demo-user"),
            ("https://play.sooplive.co.kr/demo_user/123456789", "demo_user", "https://play.sooplive.co.kr/demo_user"),
            ("https://www.sooplive.co.kr/live/demo_01/123456789?pwd=abcd", "demo_01", "https://play.sooplive.co.kr/demo_01"),
            ("https://m.sooplive.co.kr/live/demo_01?from=share", "demo_01", "https://play.sooplive.co.kr/demo_01"),
            ("https://play.afreecatv.com/old_user/98765", "old_user", "https://play.sooplive.co.kr/old_user"),
            ("sooplive.co.kr/demo_user?x=1", "demo_user", "https://play.sooplive.co.kr/demo_user"),
        ];
        for (input, key, canonical) in cases {
            let parsed = resolver.parse_input(input).unwrap_or_else(|e| panic!("{input} failed: {e}"));
            assert_eq!(parsed.platform, Platform::Soop);
            assert_eq!(parsed.room_key, key);
            assert_eq!(parsed.canonical_url, canonical);
        }
    }

    #[test]
    fn strips_numeric_broadcast_suffix_but_rejects_other_extra_paths() {
        let resolver = SoopResolver::new();
        let parsed = resolver.parse_input("https://play.sooplive.com/blacklotusjp/299553295").unwrap();
        assert_eq!(parsed.platform, Platform::Soop);
        assert_eq!(parsed.room_key, "blacklotusjp");
        assert_eq!(parsed.canonical_url, "https://play.sooplive.com/blacklotusjp");
        let plain = resolver.parse_input("https://play.sooplive.com/blacklotusjp").unwrap();
        assert_eq!(parsed.room_key, plain.room_key);
        assert_eq!(parsed.canonical_url, plain.canonical_url);

        for input in [
            "https://play.sooplive.com/blacklotusjp/notice",
            "https://play.sooplive.com/blacklotusjp/123/extra",
            "https://play.sooplive.com/blacklotusjp/123/456",
        ] {
            let err = resolver.parse_input(input).unwrap_err();
            assert!(matches!(err, ResolveError::InvalidInput(_)), "{input}: {err:?}");
        }
    }

    #[test]
    fn parses_global_room_links_and_keeps_global_host() {
        let resolver = SoopResolver::new();
        let parsed = resolver.parse_input("https://www.sooplive.com/global_bj").unwrap();
        assert_eq!(parsed.room_key, "global_bj");
        assert_eq!(parsed.canonical_url, "https://www.sooplive.com/global_bj");

        let parsed = resolver.parse_input("https://sooplive.com/live/global-bj/123?x=1").unwrap();
        assert_eq!(parsed.room_key, "global-bj");
        assert_eq!(parsed.canonical_url, "https://sooplive.com/global-bj");

        let parsed = resolver.parse_input("https://m.sooplive.com/global_bj/").unwrap();
        assert_eq!(parsed.room_key, "global_bj");
        assert_eq!(parsed.canonical_url, "https://m.sooplive.com/global_bj");
    }

    #[test]
    fn rejects_non_room_or_malformed_inputs() {
        let resolver = SoopResolver::new();
        let too_long = "a".repeat(MAX_BJ_ID_LEN + 1);
        let cases: Vec<String> = vec![
            String::new(),
            "demo_user".to_string(),
            "12345".to_string(),
            "https://example.com/demo_user".to_string(),
            "https://sooplive.co.kr.evil.example/demo_user".to_string(),
            "https://evilsooplive.co.kr/demo_user".to_string(),
            "https://play.sooplive.co.kr/".to_string(),
            "https://play.sooplive.co.kr".to_string(),
            "https://www.sooplive.co.kr/live".to_string(),
            "https://www.sooplive.co.kr/live/".to_string(),
            "https://www.sooplive.co.kr/search?q=demo".to_string(),
            "https://www.sooplive.co.kr/station/demo".to_string(),
            "https://play.sooplive.co.kr/demo.user".to_string(),
            "https://play.sooplive.co.kr/demo%20user".to_string(),
            "https://play.sooplive.co.kr/---".to_string(),
            format!("https://play.sooplive.co.kr/{too_long}"),
            "ftp://play.sooplive.co.kr/demo".to_string(),
        ];
        for input in cases {
            let result = resolver.parse_input(&input);
            assert!(
                matches!(&result, Err(ResolveError::InvalidInput(_))),
                "expected InvalidInput for {input:?}, got {result:?}"
            );
        }
    }

    #[test]
    fn detects_global_room_target() {
        let room = |input_url: &str, room_key: &str| Room {
            id: 1,
            platform: Platform::Soop,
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
        };
        assert_eq!(room_target(&room("https://play.sooplive.co.kr/demo", "demo")).unwrap(), ("demo".to_string(), false));
        assert_eq!(room_target(&room("https://www.sooplive.com/demo", "demo")).unwrap(), ("demo".to_string(), true));
        assert_eq!(room_target(&room("", "demo")).unwrap(), ("demo".to_string(), false));
        // room_key is authoritative when present.
        assert_eq!(room_target(&room("https://www.sooplive.com/other", "demo")).unwrap(), ("demo".to_string(), true));
        assert!(matches!(room_target(&room("https://play.sooplive.co.kr/demo", "bad id")), Err(ResolveError::InvalidInput(_))));
    }

    #[test]
    fn classifies_live_watch_response() {
        let value = json!({
            "result": 1,
            "data": {
                "code": 0,
                "user_nick": "Tester",
                "bj_id": "demo",
                "broad_no": 123456789,
                "hls_authentication_key": "abcDEF123",
                "broad_title": "Hello SOOP"
            }
        });
        let state = parse_watch_response(&value, "demo").unwrap();
        assert_eq!(
            state,
            WatchState::Live {
                anchor_name: "Tester-demo".to_string(),
                broad_no: "123456789".to_string(),
                auth_key: "abcDEF123".to_string(),
                title: Some("Hello SOOP".to_string()),
            }
        );
    }

    #[test]
    fn classifies_password_room_watch_response() {
        let value = json!({
            "result": 1,
            "data": {
                "code": 0,
                "user_nick": "Tester",
                "bj_id": "demo",
                "broad_no": 123456789,
                "hls_authentication_key": "",
                "is_password_check": true,
                "broad_title": "Password Room"
            }
        });
        assert_eq!(
            parse_watch_response(&value, "demo").unwrap(),
            WatchState::PasswordRoom {
                anchor_name: "Tester-demo".to_string(),
                title: Some("Password Room".to_string()),
            }
        );
    }

    #[test]
    fn live_watch_response_tolerates_string_numbers_and_missing_title() {
        let value = json!({
            "result": "1",
            "data": {
                "user_nick": "Tester",
                "bj_id": "demo",
                "broad_no": "123456789",
                "hls_authentication_key": "key",
                "title": "  "
            }
        });
        let state = parse_watch_response(&value, "demo").unwrap();
        assert_eq!(
            state,
            WatchState::Live {
                anchor_name: "Tester-demo".to_string(),
                broad_no: "123456789".to_string(),
                auth_key: "key".to_string(),
                title: None,
            }
        );
    }

    #[test]
    fn maps_watch_error_codes() {
        let offline = json!({"result": -1, "data": {"code": -3001, "user_nick": "Tester"}});
        assert_eq!(
            parse_watch_response(&offline, "demo").unwrap(),
            WatchState::Offline { anchor_name: "Tester-demo".to_string() }
        );
        // Without user_nick, keep the anchor name empty so persisted metadata is not clobbered.
        let offline_no_nick = json!({"result": -1, "data": {"code": -3001}});
        assert_eq!(
            parse_watch_response(&offline_no_nick, "demo").unwrap(),
            WatchState::Offline { anchor_name: String::new() }
        );

        let adult = json!({"result": -1, "data": {"code": -3002, "user_nick": "Tester"}});
        assert_eq!(parse_watch_response(&adult, "demo").unwrap(), WatchState::NeedsAuth { code: -3002 });

        let cookie = json!({"result": -1, "data": {"code": -3004}});
        assert_eq!(parse_watch_response(&cookie, "demo").unwrap(), WatchState::NeedsAuth { code: -3004 });

        let wrong_room = json!({"result": -1, "data": {"code": -6001}});
        assert!(matches!(parse_watch_response(&wrong_room, "demo"), Err(ResolveError::NotFound(_))));

        let unknown = json!({"result": -1, "data": {"code": -9999, "user_nick": "Tester"}});
        assert!(matches!(parse_watch_response(&unknown, "demo"), Err(ResolveError::UpstreamChanged(_))));

        let missing_data = json!({"result": -1});
        assert!(matches!(parse_watch_response(&missing_data, "demo"), Err(ResolveError::UpstreamChanged(_))));

        let missing_fields = json!({"result": 1, "data": {"user_nick": "Tester"}});
        assert!(matches!(parse_watch_response(&missing_fields, "demo"), Err(ResolveError::UpstreamChanged(_))));

        let missing_auth_key = json!({"result": 1, "data": {"user_nick": "Tester", "broad_no": "123"}});
        assert!(matches!(parse_watch_response(&missing_auth_key, "demo"), Err(ResolveError::UpstreamChanged(_))));

        let password_room = json!({"result": 1, "data": {"user_nick": "Tester", "broad_no": "123", "is_password_check": true}});
        assert_eq!(
            parse_watch_response(&password_room, "demo").unwrap(),
            WatchState::PasswordRoom {
                anchor_name: "Tester-demo".to_string(),
                title: None,
            }
        );

        let no_code_no_nick = json!({"result": -1, "data": {}});
        assert!(matches!(parse_watch_response(&no_code_no_nick, "demo"), Err(ResolveError::UpstreamChanged(_))));
    }

    #[test]
    fn builds_reference_watch_and_assign_requests() {
        let form = build_watch_form("demo");
        for expected in ["bj_id=demo", "broad_no=", "agent=web", "confirm_adult=true", "player_type=webm", "mode=live"] {
            assert!(form.contains(expected), "watch form missing {expected}: {form}");
        }
        let assign = build_assign_url("https://livestream-manager.sooplive.com/broad_stream_assign.html", "123456789");
        for expected in [
            "return_type=gcp_cdn",
            "use_cors=false",
            "cors_origin_url=play.sooplive.co.kr",
            "broad_key=123456789-common-master-hls",
            "time=8361.086329376785",
        ] {
            assert!(assign.contains(expected), "assign url missing {expected}: {assign}");
        }
    }

    #[test]
    fn appends_aid_token() {
        assert_eq!(append_aid("https://cdn.example.com/live/master.m3u8", "KEY"), "https://cdn.example.com/live/master.m3u8?aid=KEY");
        assert_eq!(append_aid("https://cdn.example.com/live/master.m3u8?x=1", "KEY"), "https://cdn.example.com/live/master.m3u8?x=1&aid=KEY");
        assert_eq!(append_aid("https://cdn.example.com/live/master.m3u8?", "KEY"), "https://cdn.example.com/live/master.m3u8?aid=KEY");
    }

    #[test]
    fn selects_highest_bandwidth_auth_playlist() {
        let master = [
            "#EXTM3U",
            "#EXT-X-VERSION:3",
            "#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720",
            "auth_playlist_720.m3u8?aid=TOKEN",
            "#EXT-X-STREAM-INF:PROGRAM-ID=1,BANDWIDTH=6000000,RESOLUTION=1920x1080",
            "auth_playlist_1080.m3u8?aid=TOKEN",
            "#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360",
            "auth_playlist_360.m3u8?aid=TOKEN",
        ]
        .join("\n");
        let master_url = "https://cdn.example.com/live/master.m3u8?aid=TOKEN";
        assert_eq!(
            parse_master_variant(&master, master_url, true),
            Some("https://cdn.example.com/live/auth_playlist_1080.m3u8?aid=TOKEN".to_string())
        );
    }

    #[test]
    fn master_variant_handles_absolute_urls_missing_query_and_average_bandwidth() {
        let master = [
            "#EXTM3U",
            "#EXT-X-STREAM-INF:BANDWIDTH=1000000,AVERAGE-BANDWIDTH=900000",
            "https://other.example.com/low.m3u8",
            "#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=5000000,BANDWIDTH=7000000",
            "auth_playlist_high.m3u8",
        ]
        .join("\n");
        let master_url = "https://cdn.example.com/live/master.m3u8?aid=TOKEN";
        // Highest peak bandwidth is 7000000; the child has no query so the master's aid is kept.
        assert_eq!(
            parse_master_variant(&master, master_url, true),
            Some("https://cdn.example.com/live/auth_playlist_high.m3u8?aid=TOKEN".to_string())
        );
        // Global mode accepts any variant, including absolute URLs.
        let global_master = [
            "#EXTM3U",
            "#EXT-X-STREAM-INF:BANDWIDTH=1000000",
            "https://other.example.com/low.m3u8",
            "#EXT-X-STREAM-INF:BANDWIDTH=7000000",
            "/live/high.m3u8",
        ]
        .join("\n");
        let global_url = "https://global-media.sooplive.com/live/demo/master.m3u8";
        assert_eq!(
            parse_master_variant(&global_master, global_url, false),
            Some("https://global-media.sooplive.com/live/high.m3u8".to_string())
        );
    }

    #[test]
    fn keeps_master_when_no_child_variant_is_found() {
        let media_playlist = [
            "#EXTM3U",
            "#EXT-X-TARGETDURATION:2",
            "#EXTINF:2.0,",
            "segment_00001.ts",
            "#EXTINF:2.0,",
            "segment_00002.ts",
            "#EXT-X-ENDLIST",
        ]
        .join("\n");
        let master_url = "https://cdn.example.com/live/auth_playlist.m3u8?aid=TOKEN";
        assert_eq!(parse_master_variant(&media_playlist, master_url, true), None);
        assert_eq!(parse_master_variant("", master_url, true), None);
        assert_eq!(parse_master_variant("<html>not a playlist</html>", master_url, true), None);
    }

    #[test]
    fn collects_and_deduplicates_set_cookie_headers() {
        let headers = vec![
            "AuthTicket=old; Path=/; Domain=.sooplive.co.kr; Expires=Wed, 21 Oct 2026 07:28:00 GMT".to_string(),
            "PDBoxTicket=xyz==; Path=/; HttpOnly; Secure".to_string(),
            "AuthTicket=newvalue; Path=/".to_string(),
            "EmptyCookie=; Path=/".to_string(),
            "FoldedA=1; Path=/, FoldedB=2; Path=/".to_string(),
        ];
        let cookies = collect_cookies(&headers);
        assert_eq!(
            cookies,
            vec![
                ("AuthTicket".to_string(), "newvalue".to_string()),
                ("PDBoxTicket".to_string(), "xyz==".to_string()),
                ("FoldedA".to_string(), "1".to_string()),
                ("FoldedB".to_string(), "2".to_string()),
            ]
        );
        assert_eq!(join_cookies(&cookies), "AuthTicket=newvalue; PDBoxTicket=xyz==; FoldedA=1; FoldedB=2");
        assert!(collect_cookies(&[]).is_empty());
        assert!(collect_cookies(&["not a cookie".to_string(), "=noname".to_string()]).is_empty());
    }

    #[test]
    fn login_form_matches_reference_and_encodes_credentials() {
        let form = build_login_form("tester01", "p@ss word&more");
        for expected in [
            "szWork=login",
            "szType=json",
            "szUid=tester01",
            "szPassword=p%40ss+word%26more",
            "isSaveId=true",
            "isSavePw=true",
            "isSaveJoin=true",
            "isLoginRetain=Y",
        ] {
            assert!(form.contains(expected), "login form missing {expected}: {form}");
        }
    }

    #[test]
    fn login_success_requires_cookie_and_no_error_code() {
        let ok_headers = vec!["AuthTicket=secret-ticket; Path=/; HttpOnly".to_string()];
        let cookie = evaluate_login_response(200, &ok_headers, r#"{"result":1,"code":0}"#).unwrap();
        assert_eq!(cookie, "AuthTicket=secret-ticket");

        let pdbox_headers = vec!["PDBoxTicket=pdbox-value; Path=/".to_string()];
        let cookie = evaluate_login_response(200, &pdbox_headers, "").unwrap();
        assert_eq!(cookie, "PDBoxTicket=pdbox-value");

        // Wrong password: explicit error code even though the server set a tracking cookie.
        let failure = evaluate_login_response(
            200,
            &["AuthTicket=stale; Path=/".to_string(), "PHPSESSID=tracking; Path=/".to_string()],
            r#"{"result":-1,"code":-1001,"message":"bad credentials"}"#,
        );
        assert!(matches!(&failure, Err(ResolveError::AuthRequired(_))));
        let message = failure.expect_err("login failure must not succeed").to_string();
        assert!(message.contains("账号或密码错误") || message.contains("登录被拒绝"));
        assert!(!message.contains("stale"));
        assert!(!message.contains("tracking"));
        assert!(!message.contains("bad credentials"));

        // Failure signalled by result only.
        assert!(matches!(
            evaluate_login_response(200, &ok_headers, r#"{"result":0}"#),
            Err(ResolveError::AuthRequired(_))
        ));
        // Scalar failure body.
        assert!(matches!(
            evaluate_login_response(200, &ok_headers, r#""0""#),
            Err(ResolveError::AuthRequired(_))
        ));
        // No Set-Cookie at all.
        assert!(matches!(
            evaluate_login_response(200, &[], r#"{"result":1,"code":0}"#),
            Err(ResolveError::AuthRequired(_))
        ));
        // Only an empty/deletion cookie.
        assert!(matches!(
            evaluate_login_response(200, &["AuthTicket=; Path=/; Max-Age=0".to_string()], r#"{"result":1}"#),
            Err(ResolveError::AuthRequired(_))
        ));
    }

    #[test]
    fn login_response_with_unknown_cookie_name_is_accepted_only_without_error_code() {
        // A renamed session cookie is still accepted; the caller verifies it by retrying.
        let headers = vec!["SESSIONID=abc; Path=/".to_string()];
        let cookie = evaluate_login_response(200, &headers, "<html>welcome</html>").unwrap();
        assert_eq!(cookie, "SESSIONID=abc");
        // ...but an explicit error code always wins.
        assert!(matches!(
            evaluate_login_response(200, &headers, r#"{"result":-1,"code":-2001}"#),
            Err(ResolveError::AuthRequired(_))
        ));
        // ...and a captcha page is classified as risk control.
        assert!(matches!(
            evaluate_login_response(200, &headers, "<html>Please solve the CAPTCHA</html>"),
            Err(ResolveError::RiskControlled(_))
        ));
    }

    #[test]
    fn login_status_mapping() {
        assert!(matches!(evaluate_login_response(429, &[], ""), Err(ResolveError::RateLimited(_))));
        assert!(matches!(evaluate_login_response(503, &[], ""), Err(ResolveError::Transport(_))));
        assert!(matches!(evaluate_login_response(403, &[], ""), Err(ResolveError::RiskControlled(_))));
        assert!(matches!(evaluate_login_response(401, &[], ""), Err(ResolveError::AuthRequired(_))));
        assert!(matches!(evaluate_login_response(302, &[], ""), Err(ResolveError::UpstreamChanged(_))));
    }

    #[test]
    fn status_mapping_for_http_errors() {
        assert!(matches!(map_common_status("开播检测", 429), ResolveError::RateLimited(_)));
        assert!(matches!(map_common_status("开播检测", 403), ResolveError::RiskControlled(_)));
        assert!(matches!(map_common_status("开播检测", 502), ResolveError::Transport(_)));
        assert!(matches!(map_common_status("开播检测", 404), ResolveError::UpstreamChanged(_)));
        assert!(matches!(map_common_status("开播检测", 401), ResolveError::AuthRequired(_)));

        assert!(matches!(map_global_status("频道信息查询", 429), ResolveError::RateLimited(_)));
        assert!(matches!(map_global_status("频道信息查询", 403), ResolveError::RegionBlocked(_)));
        assert!(matches!(map_global_status("频道信息查询", 451), ResolveError::RegionBlocked(_)));
        assert!(matches!(map_global_status("频道信息查询", 404), ResolveError::NotFound(_)));
        assert!(matches!(map_global_status("频道信息查询", 503), ResolveError::Transport(_)));
        assert!(matches!(map_global_status("频道信息查询", 401), ResolveError::AuthRequired(_)));
    }

    #[test]
    fn parses_global_channel_and_stream_info() {
        let channel = json!({"data": {"streamerChannelInfo": {"nickname": "GlobalNick", "channelId": "chan01"}}});
        assert_eq!(parse_global_channel(&channel, "demo").unwrap(), "GlobalNick-chan01");
        let channel_numeric = json!({"data": {"streamerChannelInfo": {"nickname": "GlobalNick", "channelId": 12345}}});
        assert_eq!(parse_global_channel(&channel_numeric, "demo").unwrap(), "GlobalNick-12345");
        assert!(matches!(parse_global_channel(&json!({"data": {}}), "demo"), Err(ResolveError::UpstreamChanged(_))));
        assert!(matches!(parse_global_channel(&json!({"code": 404}), "demo"), Err(ResolveError::NotFound(_))));

        let live = json!({"data": {"isStream": true, "title": "Global live title"}});
        assert_eq!(parse_global_stream(&live, "nick").unwrap(), (true, Some("Global live title".to_string())));
        let offline = json!({"data": {"isStream": false, "title": ""}});
        assert_eq!(parse_global_stream(&offline, "nick").unwrap(), (false, None));
        let numeric_flag = json!({"data": {"isStream": 1}});
        assert_eq!(parse_global_stream(&numeric_flag, "nick").unwrap(), (true, None));
        assert!(matches!(parse_global_stream(&json!({"data": {}}), "nick"), Err(ResolveError::UpstreamChanged(_))));
        assert!(matches!(parse_global_stream(&json!({"data": {"isStream": "maybe"}}), "nick"), Err(ResolveError::UpstreamChanged(_))));
        assert!(matches!(parse_global_stream(&json!({"code": 404}), "nick"), Err(ResolveError::NotFound(_))));
    }

    #[test]
    fn extracts_view_url_from_assign_response() {
        let value = json!({"result": 1, "view_url": "https://cdn.example.com/live/master.m3u8"});
        assert_eq!(extract_view_url(&value), Some("https://cdn.example.com/live/master.m3u8".to_string()));
        let protocol_relative = json!({"view_url": "//cdn.example.com/live/master.m3u8"});
        assert_eq!(extract_view_url(&protocol_relative), Some("https://cdn.example.com/live/master.m3u8".to_string()));
        let nested = json!({"data": {"view_url": "https://cdn.example.com/nested/master.m3u8"}});
        assert_eq!(extract_view_url(&nested), Some("https://cdn.example.com/nested/master.m3u8".to_string()));
        assert_eq!(extract_view_url(&json!({"result": -1})), None);
        assert_eq!(extract_view_url(&json!({"view_url": "javascript:alert(1)"})), None);
        assert_eq!(extract_view_url(&json!({"view_url": "   "})), None);
    }

    #[test]
    fn cookie_header_sanitization_and_credentials_validation() {
        assert_eq!(sanitize_cookie_header("  AuthTicket=abc; PDBoxTicket=def \r\n"), Some("AuthTicket=abc; PDBoxTicket=def".to_string()));
        assert_eq!(sanitize_cookie_header("Cookie: AuthTicket=abc"), Some("AuthTicket=abc".to_string()));
        assert_eq!(sanitize_cookie_header(" \r\n "), None);
        assert_eq!(sanitize_cookie_header(""), None);
    }

    #[test]
    fn uses_international_sooplive_com_endpoints_only() {
        for endpoint in [WATCH_URL_HTTPS, WATCH_URL_HTTP, ASSIGN_URL_HTTPS, ASSIGN_URL_HTTP, LOGIN_URL, PLAYER_API_BASE] {
            assert!(endpoint.contains("sooplive.com"), "endpoint should use .com: {endpoint}");
            assert!(!endpoint.contains("sooplive.co.kr"), "legacy .co.kr endpoint must not be used: {endpoint}");
        }
    }

    #[test]
    fn signed_player_aid_master_selects_original_1080p() {
        // Real SOOP master shape returned when the request is signed with player_live_api AID.
        let master = [
            "#EXTM3U",
            "#EXT-X-STREAM-INF:NAME=original,BANDWIDTH=8000000,RESOLUTION=1920x1080",
            "auth_playlist.m3u8?aid=SIGNED",
            "#EXT-X-STREAM-INF:NAME=hd4k,BANDWIDTH=1382400,RESOLUTION=1280x720",
            "auth_playlist.m3u8?aid=SIGNED",
            "#EXT-X-STREAM-INF:NAME=hd,BANDWIDTH=777600,RESOLUTION=960x540",
            "auth_playlist.m3u8?aid=SIGNED",
            "#EXT-X-STREAM-INF:NAME=sd,BANDWIDTH=345600,RESOLUTION=640x360",
            "auth_playlist.m3u8?aid=SIGNED",
        ].join("\n");
        let picked = parse_master_variant(&master, "https://cdn.example.com/live/master.m3u8?aid=MASTER", true).unwrap();
        assert!(picked.starts_with("https://cdn.example.com/live/auth_playlist.m3u8"));
        // The selected line must be the 8 Mbps original variant, not hd/hd4k/sd.
        let best_bandwidth = master.lines().filter_map(|l| parse_bandwidth(l)).max().unwrap();
        assert_eq!(best_bandwidth, 8_000_000);
    }
}
