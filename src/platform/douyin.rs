//! 抖音网页直播间解析器。
//!
//! 首版只支持网页直播间链接 `https://live.douyin.com/{web_rid}`：
//!   * `parse_input` 做纯本地校验与规范化，短链、用户主页、App 分享链接明确返回不支持；
//!   * `resolve` 使用 `ctx.http` 调用 `webcast/room/web/enter`，query 与参考仓库
//!     `DouyinLiveRecorder/src/spider.py::get_douyin_web_stream_data` 保持一致，并用纯 Rust
//!     [`douyin_sign::abogus`] 计算 `a_bogus`；
//!   * 解析 `status`、`title`、`data.user.nickname` 与 `stream_url`（`live_core_sdk_data` /
//!     `pull_datas` 里的 origin 流，以及 `hls_pull_url_map` / `flv_pull_url` 等映射）；
//!   * 优先返回 HLS，只有 FLV 时回退 FLV；画质按显式档位选择，找不到目标档位时降级/取最近可用档并写入 `notice`。
//!
//! 不硬编码任何参考仓库样例 Cookie/Token：用户配置的 Cookie 优先；未配置时尝试从
//! `https://live.douyin.com/` 的 `Set-Cookie` 提取匿名 Cookie（主要是 `ttwid`）并仅在内存中缓存。
//! 任何错误信息都不包含 Cookie 值或完整上游响应。

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::models::{Platform, Quality, Room};
use crate::platform::{
    normalize_url, ParsedInput, PlatformResolver, ResolveContext, ResolveError, RoomResolution, StreamInfo, StreamProtocol,
    DESKTOP_UA,
};

#[path = "douyin_sign.rs"]
pub mod douyin_sign;

use douyin_sign::abogus;

const LIVE_HOST: &str = "live.douyin.com";
const LIVE_HOME_URL: &str = "https://live.douyin.com/";
const ENTER_API_URL: &str = "https://live.douyin.com/webcast/room/web/enter/";
const DOUYIN_REFERER: &str = "https://live.douyin.com/";
const MAX_WEB_RID_LEN: usize = 64;

// 抖音各清晰度档位的内部排序（数值越大画质越高）。这些名字来自网页端 hls_pull_url_map / flv_pull_url
// 的键；参考仓库按 JSON 字典值顺序取索引，这里改为显式档位，避免依赖对象键顺序。
const RANK_ORIGIN: u8 = 100;
const RANK_BLURAY: u8 = 95;
const RANK_ULTRA: u8 = 80;
const RANK_HD: u8 = 60;
const RANK_SD: u8 = 40;
const RANK_SMOOTH: u8 = 20;
const RANK_UNKNOWN: u8 = 10;

/// 抖音解析器。内部只缓存匿名引导得到的 Cookie（不缓存、不打印用户配置的 Cookie）。
pub struct DouyinResolver {
    /// 从 `https://live.douyin.com/` 的 `Set-Cookie` 提取的匿名 Cookie（含 `ttwid` 等）。
    /// 仅用于未配置用户 Cookie 的请求；`PlatformResolver::resolve` 只有 `&self`，因此用异步互斥锁。
    anonymous_cookie: Mutex<Option<String>>,
}

impl DouyinResolver {
    pub fn new() -> Self {
        Self { anonymous_cookie: Mutex::new(None) }
    }

    /// 取得本次 API 请求要用的 Cookie：用户配置优先；否则使用缓存的匿名 Cookie；否则尝试匿名引导。
    async fn resolve_cookie(&self, ctx: &ResolveContext) -> Option<String> {
        if let Some(cookie) = ctx.cookie_for(Platform::Douyin).and_then(sanitize_cookie) {
            return Some(cookie);
        }

        {
            let cached = self.anonymous_cookie.lock().await;
            if let Some(cookie) = cached.as_ref() {
                return Some(cookie.clone());
            }
        }

        let fetched = self.bootstrap_anonymous_cookie(ctx).await;
        if let Some(cookie) = fetched.as_ref() {
            let mut cached = self.anonymous_cookie.lock().await;
            // 并发首次解析时只保留最先拿到的那一份；两者都是匿名引导结果，可互换。
            if cached.is_none() {
                *cached = Some(cookie.clone());
            }
        }
        fetched
    }

    /// 未配置 Cookie 时的匿名引导：GET 首页并读取响应的 `Set-Cookie`。
    /// 复用 `ctx.http`（其重定向策略已由 `build_http_client` 统一配置为有限跟随），不在此处单独设置；
    /// 失败（网络错误、无可用 Cookie）时返回 `None`，调用方继续尝试无 Cookie 请求。
    async fn bootstrap_anonymous_cookie(&self, ctx: &ResolveContext) -> Option<String> {
        let response = ctx
            .http
            .get(LIVE_HOME_URL)
            .header(reqwest::header::USER_AGENT, DESKTOP_UA)
            .header(reqwest::header::ACCEPT, "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
            .header(reqwest::header::ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9")
            .send()
            .await
            .ok()?;

        let set_cookies: Vec<&str> = response
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .collect();
        extract_anonymous_cookie(set_cookies)
    }
}

impl Default for DouyinResolver {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl PlatformResolver for DouyinResolver {
    fn platform(&self) -> Platform {
        Platform::Douyin
    }

    fn parse_input(&self, input: &str) -> Result<ParsedInput, ResolveError> {
        parse_douyin_input(input)
    }

    async fn resolve(&self, ctx: &ResolveContext, room: &Room) -> Result<RoomResolution, ResolveError> {
        // 正常流程下 room_key 已经是 parse_input 规范化后的 web_rid；若持久化数据异常，则退回解析原始链接。
        let web_rid = match normalize_web_rid(&room.room_key) {
            Some(rid) => rid,
            None => self.parse_input(&room.input_url)?.room_key,
        };

        let query = build_enter_query(&web_rid);
        // 签名用的 UA 必须与随后请求头里的 UA 完全一致。
        let a_bogus = abogus(&query, DESKTOP_UA).map_err(|e| ResolveError::SignerFailed(format!("抖音 a_bogus 签名失败：{e}")))?;
        let api_url = build_signed_api_url(&query, &a_bogus);

        let cookie = self.resolve_cookie(ctx).await;
        let request = apply_api_headers(ctx.http.get(api_url.as_str()), DESKTOP_UA, cookie.as_deref());
        let response = request.send().await.map_err(map_reqwest_error)?;

        let status = response.status();
        if !status.is_success() {
            return Err(map_http_status(status));
        }
        let body = response
            .text()
            .await
            .map_err(|e| ResolveError::Transport(format!("读取抖音接口响应失败：{}", transport_reason(&e))))?;

        interpret_enter_body(&body, ctx.quality, cookie.as_deref(), DESKTOP_UA)
    }
}

// ---------------------------------------------------------------------------
// 输入解析
// ---------------------------------------------------------------------------

/// 校验并规范化 web_rid：仅允许 ASCII 字母、数字、下划线，长度 1..=64，且至少含一个字母或数字。
fn normalize_web_rid(raw: &str) -> Option<String> {
    let rid = raw.trim();
    if rid.is_empty() || rid.len() > MAX_WEB_RID_LEN {
        return None;
    }
    if !rid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }
    if !rid.bytes().any(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    Some(rid.to_string())
}

fn is_douyin_family_host(host: &str) -> bool {
    host == "douyin.com"
        || host.ends_with(".douyin.com")
        || host == "iesdouyin.com"
        || host.ends_with(".iesdouyin.com")
}

/// 纯函数版 `parse_input`。只接受 `http(s)://live.douyin.com/{web_rid}`（可带 query、尾斜杠或无 scheme）。
fn parse_douyin_input(input: &str) -> Result<ParsedInput, ResolveError> {
    let url = normalize_url(input)?;
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();

    // 官方分享短链只做本地识别并提示改用标准长链接，绝不联网跟随或猜测跳转结果。
    if host == "v.douyin.com" || host.ends_with(".v.douyin.com") {
        return Err(ResolveError::ShortLinkUnsupported(
            "检测到抖音分享短链，暂不支持自动解析。请打开直播间后复制地址栏链接，或使用 https://live.douyin.com/[抖音号] 添加直播间。".into(),
        ));
    }

    // 从关注列表打开的长链接：/follow/live/{web_rid}，query 中的 anchor_id 是主播用户 ID，绝不用于房间识别。
    if host == "www.douyin.com" || host == "douyin.com" {
        let segments: Vec<&str> = url.path().split('/').filter(|p| !p.is_empty()).collect();
        if segments.len() == 3 && segments[0] == "follow" && segments[1] == "live" {
            let web_rid = normalize_web_rid(segments[2]).ok_or_else(|| {
                ResolveError::InvalidInput("抖音关注列表直播间的房间号格式不正确：仅支持字母、数字、下划线，长度 1-64".into())
            })?;
            return Ok(ParsedInput {
                platform: Platform::Douyin,
                room_key: web_rid.clone(),
                canonical_url: format!("https://{LIVE_HOST}/{web_rid}"),
            });
        }
    }

    if host != LIVE_HOST {
        if is_douyin_family_host(&host) {
            return Err(ResolveError::Unsupported(
                "首版仅支持抖音网页直播间链接（https://live.douyin.com/房间号）；暂不支持短链、用户主页或 App 分享链接，请在浏览器打开直播间后复制地址栏链接".into(),
            ));
        }
        return Err(ResolveError::InvalidInput(
            "仅支持抖音网页直播间链接，例如 https://live.douyin.com/123456789".into(),
        ));
    }

    let path = url.path();
    let trimmed = path.trim_matches('/');
    if trimmed.is_empty() {
        return Err(ResolveError::InvalidInput(
            "抖音直播间链接缺少房间号，格式应为 https://live.douyin.com/{房间号}".into(),
        ));
    }
    if trimmed.contains('/') {
        let first = trimmed.split('/').next().unwrap_or("");
        if first.eq_ignore_ascii_case("user")
            || first.eq_ignore_ascii_case("following")
            || first.eq_ignore_ascii_case("search")
            || first.eq_ignore_ascii_case("discover")
        {
            return Err(ResolveError::Unsupported(
                "首版仅支持抖音网页直播间链接（https://live.douyin.com/房间号）；暂不支持用户主页等子页面".into(),
            ));
        }
        return Err(ResolveError::InvalidInput(
            "抖音直播间链接格式不正确：仅支持 https://live.douyin.com/{房间号}，不支持子页面".into(),
        ));
    }

    let web_rid = normalize_web_rid(trimmed).ok_or_else(|| {
        ResolveError::InvalidInput("抖音直播间房间号格式不正确：仅支持字母、数字、下划线，长度 1-64".into())
    })?;

    Ok(ParsedInput {
        platform: Platform::Douyin,
        room_key: web_rid.clone(),
        canonical_url: format!("https://{LIVE_HOST}/{web_rid}"),
    })
}

// ---------------------------------------------------------------------------
// 请求构造
// ---------------------------------------------------------------------------

/// 按参考仓库 `get_douyin_web_stream_data` 的顺序与取值构造 enter API 的 query（不含 `a_bogus`）。
fn build_enter_query(web_rid: &str) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    serializer.append_pair("aid", "6383");
    serializer.append_pair("app_name", "douyin_web");
    serializer.append_pair("live_id", "1");
    serializer.append_pair("device_platform", "web");
    serializer.append_pair("language", "zh-CN");
    serializer.append_pair("browser_language", "zh-CN");
    serializer.append_pair("browser_platform", "Win32");
    serializer.append_pair("browser_name", "Chrome");
    serializer.append_pair("browser_version", "116.0.0.0");
    serializer.append_pair("web_rid", web_rid);
    serializer.append_pair("msToken", "");
    serializer.finish()
}

/// 把签名原样追加到 query 之后。`a_bogus` 含 `/`、`-`、结尾 `=`，与参考仓库一样不做 percent-encoding。
fn build_signed_api_url(query: &str, a_bogus: &str) -> String {
    format!("{ENTER_API_URL}?{query}&a_bogus={a_bogus}")
}

/// Cookie 头只接受可见 ASCII 且不含控制字符的值（避免非法请求头或换行注入）；非法时视为未配置。
fn sanitize_cookie(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().any(|c| c.is_control() || !c.is_ascii()) {
        return None;
    }
    Some(trimmed.to_string())
}

fn apply_api_headers(mut request: reqwest::RequestBuilder, user_agent: &str, cookie: Option<&str>) -> reqwest::RequestBuilder {
    request = request
        .header(reqwest::header::USER_AGENT, user_agent)
        .header(reqwest::header::REFERER, DOUYIN_REFERER)
        .header(reqwest::header::ACCEPT, "application/json, text/plain, */*")
        .header(reqwest::header::ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9");
    if let Some(cookie) = cookie.and_then(sanitize_cookie) {
        request = request.header(reqwest::header::COOKIE, cookie.as_str());
    }
    request
}

// 匿名引导只保留首页可能下发的匿名 Cookie；忽略登录态/追踪类 Cookie。
const ANONYMOUS_COOKIE_NAMES: [&str; 7] = ["ttwid", "msToken", "ttcid", "odin_tt", "__ac_nonce", "__ac_signature", "s_v_web_id"];
const MAX_ANONYMOUS_COOKIE_VALUE_LEN: usize = 2048;
const MAX_ANONYMOUS_COOKIE_TOTAL_LEN: usize = 4096;

/// 从 `Set-Cookie` 响应头提取匿名 Cookie，返回 `name=value; name2=value2` 形式的 Cookie 头值。
///
/// 只接受白名单内的匿名 Cookie 名；同名后者覆盖前者；拒绝控制字符、非 ASCII、超长值。
/// 这不是用户凭据，不写入日志、不持久化，仅在 resolver 内存中缓存。
fn extract_anonymous_cookie<'a>(set_cookies: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut collected: Vec<(String, String)> = Vec::new();
    for raw in set_cookies {
        let first = raw.split(';').next().unwrap_or("").trim();
        let Some((name, value)) = first.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.is_empty() || value.is_empty() {
            continue;
        }
        if value.len() > MAX_ANONYMOUS_COOKIE_VALUE_LEN || !value.is_ascii() || value.chars().any(|c| c.is_control()) {
            continue;
        }
        let Some(canonical) = ANONYMOUS_COOKIE_NAMES.iter().find(|allowed| allowed.eq_ignore_ascii_case(name)) else {
            continue;
        };
        if let Some(existing) = collected.iter_mut().find(|(n, _)| n.eq_ignore_ascii_case(*canonical)) {
            existing.1 = value.to_string();
        } else {
            collected.push(((*canonical).to_string(), value.to_string()));
        }
    }
    if collected.is_empty() {
        return None;
    }

    let joined = collected.iter().map(|(n, v)| format!("{n}={v}")).collect::<Vec<_>>().join("; ");
    if joined.len() <= MAX_ANONYMOUS_COOKIE_TOTAL_LEN {
        return Some(joined);
    }
    // 极端情况下（首页下发超长 msToken 等）按顺序保留能放下的部分；至少保留 ttwid（若存在）。
    let mut kept: Vec<String> = Vec::new();
    let mut total = 0usize;
    for (name, value) in &collected {
        let pair = format!("{name}={value}");
        let extra = if kept.is_empty() { pair.len() } else { pair.len() + 2 };
        if total + extra <= MAX_ANONYMOUS_COOKIE_TOTAL_LEN {
            total += extra;
            kept.push(pair);
        }
    }
    if kept.is_empty() {
        None
    } else {
        Some(kept.join("; "))
    }
}

// ---------------------------------------------------------------------------
// 响应解析：enter API JSON -> ParsedRoom -> RoomResolution
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ParsedRoom {
    live: bool,
    anchor_name: String,
    title: String,
    cover_url: Option<String>,
    /// `room_data.stream_url` 的原始 JSON 对象（若存在且非 null）。
    stream_url: Option<Value>,
}

/// 把 JSON 数字或数字字符串读成 i64。`status` / `status_code` 正常是整数，这里对字符串形式略作兼容。
fn value_to_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite() && f.fract() == 0.0).map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn status_message(value: &Value) -> &str {
    value
        .get("status_msg")
        .or_else(|| value.get("status_message"))
        .or_else(|| value.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// 上游短文案的脱敏摘录：去控制字符、最多 80 个字符。只用于错误信息，不包含 Cookie 或完整响应体。
fn clean_excerpt(message: &str) -> String {
    let cleaned: String = message.chars().filter(|c| !c.is_control()).take(80).collect();
    cleaned.trim().to_string()
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

const LOGIN_HINTS: &[&str] = &[
    "登录", "login", "logged out", "not logged", "passport", "session expired", "cookie expired", "cookie失效", "未登陆",
];
const RATE_LIMIT_HINTS: &[&str] = &[
    "频繁", "too many", "too frequent", "rate limit", "ratelimit", "rate_limit", "限流", "操作过快", "访问过快", "请求过快",
    "稍后再试", "稍后重试",
];
const RISK_HINTS: &[&str] = &[
    "验证", "captcha", "verify", "滑块", "安全校验", "人机", "风控", "risk", "challenge", "拦截", "blocked", "forbidden",
    "denied", "异常流量", "环境异常", "secsdk", "byted_acrawler", "waf",
];
const UNSUPPORTED_HINTS: &[&str] = &["不支持", "unsupported", "not support", "not supported", "暂未开放"];

/// 根据上游业务错误码与短文案分类（`status_code != 0`）。
fn classify_business_error(code: i64, message: &str) -> ResolveError {
    let lower = message.to_ascii_lowercase();
    let excerpt = clean_excerpt(message);
    let detail = if excerpt.is_empty() { String::new() } else { format!("：{excerpt}") };

    if code == 401 || contains_any(&lower, LOGIN_HINTS) {
        return ResolveError::AuthRequired(format!("抖音接口要求登录（status_code={code}）{detail}"));
    }
    if code == 429 || contains_any(&lower, RATE_LIMIT_HINTS) {
        return ResolveError::RateLimited(format!("抖音接口请求过于频繁（status_code={code}）{detail}"));
    }
    if code == 403 || contains_any(&lower, RISK_HINTS) {
        return ResolveError::RiskControlled(format!("抖音接口触发风控或验证（status_code={code}）{detail}"));
    }
    if contains_any(&lower, UNSUPPORTED_HINTS) {
        return ResolveError::Unsupported(format!("抖音接口提示暂不支持（status_code={code}）{detail}"));
    }
    ResolveError::UpstreamChanged(format!("抖音接口返回业务错误（status_code={code}）{detail}"))
}

/// 当业务码为 0 但缺少数据时，尝试从 `status_msg` 识别登录/限流/风控/不支持提示。
fn classify_hint(message: &str) -> Option<ResolveError> {
    let lower = message.to_ascii_lowercase();
    let excerpt = clean_excerpt(message);
    let detail = if excerpt.is_empty() { String::new() } else { format!("：{excerpt}") };
    if contains_any(&lower, LOGIN_HINTS) {
        Some(ResolveError::AuthRequired(format!("抖音接口要求登录{detail}")))
    } else if contains_any(&lower, RATE_LIMIT_HINTS) {
        Some(ResolveError::RateLimited(format!("抖音接口请求过于频繁{detail}")))
    } else if contains_any(&lower, RISK_HINTS) {
        Some(ResolveError::RiskControlled(format!("抖音接口触发风控或验证{detail}")))
    } else if contains_any(&lower, UNSUPPORTED_HINTS) {
        Some(ResolveError::Unsupported(format!("抖音接口提示暂不支持该直播类型{detail}")))
    } else {
        None
    }
}

/// 非 JSON / 空响应的分类：空响应与验证/风控页面归 `RiskControlled`，其他非 JSON 归 `UpstreamChanged`。
fn classify_non_json(body: &str) -> ResolveError {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return ResolveError::RiskControlled("抖音接口返回空响应，可能触发了风控或验证码".into());
    }
    let lower = trimmed.to_ascii_lowercase();
    let looks_html = lower.starts_with("<!doctype")
        || lower.starts_with("<html")
        || lower.starts_with("<head")
        || lower.starts_with("<body")
        || lower.contains("<script")
        || lower.contains("<title");
    // 页面里可能同时含验证/风控文案；先按页面提示判断，再区分普通 HTML。
    if contains_any(&lower, RISK_HINTS) || contains_any(&lower, &["访问过于频繁", "拒绝访问", "限制访问", "网络环境异常", "请完成验证"]) {
        return ResolveError::RiskControlled("抖音接口返回了验证或风控页面，请稍后重试或在设置中配置有效 Cookie".into());
    }
    if looks_html {
        return ResolveError::UpstreamChanged("抖音接口返回了 HTML 页面而非 JSON，接口可能已变更或返回了异常页面".into());
    }
    ResolveError::UpstreamChanged("抖音接口返回了非 JSON 内容，接口可能已变更".into())
}

fn is_usable_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    (lower.starts_with("http://") && trimmed.len() > "http://".len())
        || (lower.starts_with("https://") && trimmed.len() > "https://".len())
}

fn first_usable_url_in_list(value: &Value) -> Option<String> {
    let list = value.as_array()?;
    list.iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|url| is_usable_url(url))
        .map(str::to_string)
}

/// 封面：优先 room_data.cover / cover_url，其次 room_cover，最后主播头像；都要求是 http(s) URL。
fn extract_cover_url(room_data: &Value, user: &Value) -> Option<String> {
    if let Some(url) = room_data.get("cover").and_then(Value::as_str).map(str::trim).filter(|url| is_usable_url(url)) {
        return Some(url.to_string());
    }
    if let Some(url) = room_data.get("cover_url").and_then(Value::as_str).map(str::trim).filter(|url| is_usable_url(url)) {
        return Some(url.to_string());
    }
    if let Some(url) = room_data.get("cover").and_then(|cover| cover.get("url_list")).and_then(first_usable_url_in_list) {
        return Some(url);
    }
    if let Some(url) = room_data.get("room_cover").and_then(|cover| cover.get("url_list")).and_then(first_usable_url_in_list) {
        return Some(url);
    }
    if let Some(url) = user.get("avatar_thumb").and_then(|avatar| avatar.get("url_list")).and_then(first_usable_url_in_list) {
        return Some(url);
    }
    if let Some(url) = user.get("avatar_url").and_then(Value::as_str).map(str::trim).filter(|url| is_usable_url(url)) {
        return Some(url.to_string());
    }
    None
}

/// 解析 enter API 的响应体为 `ParsedRoom`（纯函数，便于离线 fixture 单测）。
///
/// 关键路径与参考仓库一致：`data.data[0]` 是 room_data，`data.user.nickname` 是主播名，`status == 2` 为开播。
fn parse_enter_response(body: &str) -> Result<ParsedRoom, ResolveError> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Err(ResolveError::RiskControlled("抖音接口返回空响应，可能触发了风控或验证码".into()));
    }

    let root: Value = match serde_json::from_str(trimmed) {
        Ok(value) => value,
        Err(_) => return Err(classify_non_json(trimmed)),
    };
    let Some(root_object) = root.as_object() else {
        return Err(ResolveError::UpstreamChanged("抖音接口返回的 JSON 顶层不是对象".into()));
    };

    // 顶层业务状态码；非 0 一律视为业务错误并按文案细分。
    if let Some(code) = root_object.get("status_code").and_then(value_to_i64) {
        if code != 0 {
            return Err(classify_business_error(code, status_message(&root)));
        }
    }

    let Some(data) = root_object.get("data").filter(|value| value.is_object()) else {
        let message = status_message(&root);
        if let Some(error) = classify_hint(message) {
            return Err(error);
        }
        return Err(ResolveError::UpstreamChanged("抖音响应缺少 data 对象，接口结构可能已变更".into()));
    };

    // 少数返回把 status_code 放在 data 内，同样检查。
    if let Some(code) = data.get("status_code").and_then(value_to_i64) {
        if code != 0 {
            let message = data.get("status_msg").and_then(Value::as_str).unwrap_or("");
            return Err(classify_business_error(code, message));
        }
    }

    let rooms = match data.get("data") {
        Some(Value::Array(items)) => items,
        _ => return Err(ResolveError::UpstreamChanged("抖音响应缺少直播间列表（data.data），接口结构可能已变更".into())),
    };
    let room_data = match rooms.first() {
        Some(value) if value.is_object() => value,
        Some(_) => return Err(ResolveError::UpstreamChanged("抖音响应中的直播间数据格式异常".into())),
        None => {
            let message = status_message(&root);
            if let Some(error) = classify_hint(message) {
                return Err(error);
            }
            return Err(ResolveError::UpstreamChanged(
                "抖音未返回直播间数据（data.data 为空），可能是不支持的直播类型或接口已变更".into(),
            ));
        }
    };

    let Some(user) = data.get("user").filter(|value| value.is_object()) else {
        return Err(ResolveError::UpstreamChanged("抖音响应缺少主播信息（data.user）".into()));
    };
    let Some(anchor_name) = user.get("nickname").and_then(Value::as_str).map(str::trim) else {
        return Err(ResolveError::UpstreamChanged("抖音响应缺少主播昵称（data.user.nickname）".into()));
    };
    let anchor_name = anchor_name.to_string();

    let status = room_data
        .get("status")
        .and_then(value_to_i64)
        .ok_or_else(|| ResolveError::UpstreamChanged("抖音直播间数据缺少开播状态（status）".into()))?;
    let live = status == 2;

    let title = room_data
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| anchor_name.clone());

    let cover_url = extract_cover_url(room_data, user);
    let stream_url = room_data.get("stream_url").filter(|value| !value.is_null()).cloned();

    Ok(ParsedRoom { live, anchor_name, title, cover_url, stream_url })
}

// ---------------------------------------------------------------------------
// 流地址提取与画质选择
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct StreamCandidate {
    url: String,
    rank: u8,
    label: String,
}

#[derive(Debug, Clone)]
struct SelectedStream {
    url: String,
    protocol: StreamProtocol,
    quality_label: String,
}

#[derive(Debug, Clone, Default)]
struct OriginStreams {
    hls: Option<String>,
    flv: Option<String>,
    vcodec: Option<String>,
}

impl OriginStreams {
    fn has_url(&self) -> bool {
        self.hls.is_some() || self.flv.is_some()
    }
}

/// 上游字段可能是 JSON 字符串，也可能已经是对象/数组；统一转成 `Value`。
fn parse_jsonish(value: &Value) -> Option<Value> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                serde_json::from_str::<Value>(trimmed).ok()
            }
        }
        Value::Object(_) | Value::Array(_) => Some(value.clone()),
        _ => None,
    }
}

/// VCodec 只允许短 ASCII 字母/数字/下划线/连字符，防止异常值污染追加后的 URL query。
fn sanitize_codec(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 32 {
        return None;
    }
    if !trimmed.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        return None;
    }
    Some(trimmed.to_string())
}

/// 解析 `sdk_params`（通常是 JSON 字符串）里的 `VCodec`。
fn parse_vcodec(sdk_params: &Value) -> Option<String> {
    let parsed = parse_jsonish(sdk_params)?;
    let raw = parsed.get("VCodec").or_else(|| parsed.get("vcodec"))?;
    sanitize_codec(raw.as_str()?)
}

/// 解析一段 `stream_data`：取 `data.origin.main` 的 `hls` / `flv` 与 `sdk_params.VCodec`。
fn parse_origin_main(stream_data: &Value) -> Option<OriginStreams> {
    let root = parse_jsonish(stream_data)?;
    let main = root.get("data")?.get("origin")?.get("main")?;
    if !main.is_object() {
        return None;
    }
    let hls = main
        .get("hls")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| is_usable_url(url))
        .map(str::to_string);
    let flv = main
        .get("flv")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| is_usable_url(url))
        .map(str::to_string);
    let vcodec = main.get("sdk_params").and_then(parse_vcodec);
    Some(OriginStreams { hls, flv, vcodec })
}

/// 按参考仓库逻辑从 `pull_datas` 取第一个可用条目：优先含 origin 流地址的条目，否则退回第一个带
/// `stream_data` 的条目。`pull_datas` 是对象时 serde_json 不保留插入顺序，因此这里不依赖“第一个键”。
fn pull_datas_stream_data(pull_datas: Option<&Value>) -> Option<Value> {
    let entries: Vec<&Value> = match pull_datas {
        Some(Value::Object(map)) => map.values().collect(),
        Some(Value::Array(items)) => items.iter().collect(),
        _ => Vec::new(),
    };
    let mut fallback: Option<Value> = None;
    for entry in entries {
        let stream_data = if let Some(value) = entry.get("stream_data") {
            value
        } else if entry.is_string() {
            entry
        } else {
            continue;
        };
        if fallback.is_none() {
            fallback = Some(stream_data.clone());
        }
        if parse_origin_main(stream_data).map(|origin| origin.has_url()).unwrap_or(false) {
            return Some(stream_data.clone());
        }
    }
    fallback
}

/// 在 URL 后追加 `codec=...`，保留原有 query 与签名参数。
///
/// 参考实现固定拼 `&codec=`；这里在 URL 无 `?` 时用 `?`，已以 `?`/`&` 结尾时不重复分隔符，
/// 且 VCodec 缺失时保持 URL 原样（避免生成空的 `codec=` 参数）。
fn append_codec_param(url: &str, codec: Option<&str>) -> String {
    let url = url.trim();
    let Some(codec) = codec.map(str::trim).filter(|codec| !codec.is_empty()) else {
        return url.to_string();
    };
    let mut out = String::with_capacity(url.len() + 8 + codec.len());
    out.push_str(url);
    if url.contains('?') {
        if !(url.ends_with('?') || url.ends_with('&')) {
            out.push('&');
        }
    } else {
        out.push('?');
    }
    out.push_str("codec=");
    out.push_str(codec);
    out
}

/// 提取 `live_core_sdk_data` / `pull_datas` 中的 origin 流（HLS 与 FLV 各一个候选）。
///
/// 对齐参考仓库：优先用 `pull_datas` 条目里的 `data.origin.main` 作为 origin URL；`VCodec` 优先取
/// `live_core_sdk_data.pull_data.stream_data` 的 `data.origin.main.sdk_params`，缺失时退回所选条目的。
fn origin_stream_candidates(stream_url: &Value) -> (Vec<StreamCandidate>, Vec<StreamCandidate>) {
    let mut hls = Vec::new();
    let mut flv = Vec::new();

    let pull_data_stream = stream_url
        .get("live_core_sdk_data")
        .and_then(|sdk| sdk.get("pull_data"))
        .and_then(|pull_data| pull_data.get("stream_data"));
    let pull_data_origin = pull_data_stream.and_then(parse_origin_main);

    let from_pull_datas = pull_datas_stream_data(stream_url.get("pull_datas")).and_then(|data| parse_origin_main(&data));
    let chosen = from_pull_datas.or_else(|| pull_data_origin.clone());
    let Some(origin) = chosen.filter(OriginStreams::has_url) else {
        return (hls, flv);
    };

    // 与参考仓库一致：codec 取自 live_core_sdk_data.pull_data 的 origin main；没有时退回所选 origin。
    let codec = pull_data_origin
        .as_ref()
        .and_then(|item| item.vcodec.clone())
        .or_else(|| origin.vcodec.clone());
    let codec = codec.as_deref();

    if let Some(raw_hls) = origin.hls.as_deref() {
        let url = append_codec_param(raw_hls, codec);
        if is_usable_url(&url) {
            hls.push(StreamCandidate { url, rank: RANK_ORIGIN, label: "原画".to_string() });
        }
    }
    if let Some(raw_flv) = origin.flv.as_deref() {
        let url = append_codec_param(raw_flv, codec);
        if is_usable_url(&url) {
            flv.push(StreamCandidate { url, rank: RANK_ORIGIN, label: "原画".to_string() });
        }
    }
    (hls, flv)
}

/// 把一个 pull map（`hls_pull_url_map` / `flv_pull_url` 等）转成候选列表。
/// 字段为字符串（旧版单地址）时按原画候选处理；对象时逐个键按档位分级；非 http(s) 地址忽略。
fn collect_pull_candidates(field: Option<&Value>, out: &mut Vec<StreamCandidate>) {
    match field {
        Some(Value::Object(map)) => {
            for (key, value) in map {
                let Some(raw_url) = value.as_str() else {
                    continue;
                };
                let url = raw_url.trim();
                if !is_usable_url(url) {
                    continue;
                }
                let (rank, label) = quality_tier(key);
                out.push(StreamCandidate { url: url.to_string(), rank, label });
            }
        }
        Some(Value::String(raw_url)) => {
            let url = raw_url.trim();
            if is_usable_url(url) {
                out.push(StreamCandidate { url: url.to_string(), rank: RANK_ORIGIN, label: "原画".to_string() });
            }
        }
        _ => {}
    }
}

/// 把抖音 map 键归一成显式档位（rank 越大画质越高）与中文标签。
fn quality_tier(key: &str) -> (u8, String) {
    let normalized = key.trim().to_ascii_uppercase();
    let known: Option<(u8, &'static str)> = match normalized.as_str() {
        "ORIGIN" | "OD" | "SOURCE" => Some((RANK_ORIGIN, "原画")),
        "BD" | "BLURAY" | "BLUE_RAY" | "BLUE" => Some((RANK_BLURAY, "蓝光")),
        "UHD" | "FULL_HD1" | "FULL_HD" | "FULLHD" | "FHD" | "ULTRA" => Some((RANK_ULTRA, "超清")),
        "HD1" | "HD" | "HIGH" | "SHD" => Some((RANK_HD, "高清")),
        "SD1" | "SD" | "STANDARD" => Some((RANK_SD, "标清")),
        "SD2" | "LD" | "LOW" | "SMOOTH" | "FLUENT" => Some((RANK_SMOOTH, "流畅")),
        _ => None,
    };
    if let Some((rank, label)) = known {
        return (rank, label.to_string());
    }

    // 对上游可能新增的带后缀键名做保守归类。
    if normalized.contains("ORIGIN") {
        return (RANK_ORIGIN, "原画".to_string());
    }
    if normalized.contains("BLU") || normalized.starts_with("BD") {
        return (RANK_BLURAY, "蓝光".to_string());
    }
    if normalized.contains("UHD") || normalized.contains("FULL") || normalized.contains("FHD") || normalized.contains("ULTRA") {
        return (RANK_ULTRA, "超清".to_string());
    }
    if normalized.contains("HD") {
        return (RANK_HD, "高清".to_string());
    }
    if normalized.contains("SD") {
        return (RANK_SD, "标清".to_string());
    }
    if normalized.contains("LD") || normalized.contains("LOW") || normalized.contains("SMOOTH") {
        return (RANK_SMOOTH, "流畅".to_string());
    }
    let short_key: String = normalized.chars().take(24).collect();
    let label = if short_key.is_empty() { "其他".to_string() } else { format!("其他({short_key})") };
    (RANK_UNKNOWN, label)
}

fn requested_tier(quality: Quality) -> (u8, &'static str) {
    match quality {
        Quality::Origin => (RANK_ORIGIN, "原画"),
        Quality::Bluray => (RANK_BLURAY, "蓝光"),
        Quality::Ultra => (RANK_ULTRA, "超清"),
        Quality::Hd => (RANK_HD, "高清"),
        Quality::Sd => (RANK_SD, "标清"),
        Quality::Smooth => (RANK_SMOOTH, "流畅"),
    }
}

/// 从候选池选择最合适的档位，并在非精确命中时写入中文 notice。
///
/// 规则：
///   * 有与请求完全同档的候选：直接选它（同档多个时取最先加入者，因此 origin SDK 流优先于 map 的 ORIGIN）；
///   * 原画：取最高可用档；非原画则提示降级；
///   * 蓝光：没有 BD 档时优先原画（参考仓库把 OD/BD 都映射到 ORIGIN），否则按普通档位降级；
///   * 其他档：优先降级到不高于目标档的最高可用档；若没有更低档，才使用高于目标档的最低可用档；
///   * 任何非精确命中都会设置 notice。
fn choose_candidate(pool: &[StreamCandidate], quality: Quality, notices: &mut Vec<String>) -> Option<StreamCandidate> {
    if pool.is_empty() {
        return None;
    }
    let (target, requested_label) = requested_tier(quality);

    if let Some(exact) = pool.iter().find(|candidate| candidate.rank == target) {
        return Some(exact.clone());
    }

    let selected = if quality == Quality::Origin {
        // 原画：最高可用档，同档取最先加入者。
        let mut best: Option<&StreamCandidate> = None;
        for candidate in pool {
            if best.map_or(true, |current| candidate.rank > current.rank) {
                best = Some(candidate);
            }
        }
        best.cloned()
    } else if quality == Quality::Bluray {
        // 蓝光：无 BD 时优先原画（rank >= RANK_ORIGIN），否则取低于蓝光的最高档。
        let mut origin: Option<&StreamCandidate> = None;
        for candidate in pool {
            if candidate.rank >= RANK_ORIGIN {
                origin = Some(candidate);
                break;
            }
        }
        if origin.is_some() {
            origin.cloned()
        } else {
            let mut lower: Option<&StreamCandidate> = None;
            for candidate in pool {
                if candidate.rank < target && lower.map_or(true, |current| candidate.rank > current.rank) {
                    lower = Some(candidate);
                }
            }
            lower.cloned()
        }
    } else {
        // 其他档：先找低于目标的最高档（降级）；没有更低档时才找高于目标的最低档。
        let mut lower: Option<&StreamCandidate> = None;
        for candidate in pool {
            if candidate.rank < target && lower.map_or(true, |current| candidate.rank > current.rank) {
                lower = Some(candidate);
            }
        }
        if let Some(candidate) = lower {
            Some(candidate.clone())
        } else {
            let mut upper: Option<&StreamCandidate> = None;
            for candidate in pool {
                if candidate.rank > target && upper.map_or(true, |current| candidate.rank < current.rank) {
                    upper = Some(candidate);
                }
            }
            upper.cloned()
        }
    };

    let selected = selected?;
    if selected.rank < target {
        notices.push(format!("未找到{requested_label}档位，已降级为{}", selected.label));
    } else if selected.rank > target {
        notices.push(format!("未找到{requested_label}档位，已使用可用的{}", selected.label));
    }
    Some(selected)
}

/// 从 `stream_url` 对象提取候选并选择：HLS 池非空则只用 HLS（即使 FLV 档位更高）；只有 FLV 时回退 FLV。
fn select_stream(stream_url: &Value, quality: Quality, notices: &mut Vec<String>) -> Result<SelectedStream, ResolveError> {
    if !stream_url.is_object() {
        return Err(ResolveError::UpstreamChanged("抖音流地址字段（stream_url）格式异常".into()));
    }

    let mut hls: Vec<StreamCandidate> = Vec::new();
    let mut flv: Vec<StreamCandidate> = Vec::new();

    let (origin_hls, origin_flv) = origin_stream_candidates(stream_url);
    hls.extend(origin_hls);
    flv.extend(origin_flv);

    collect_pull_candidates(stream_url.get("hls_pull_url_map"), &mut hls);
    collect_pull_candidates(stream_url.get("hls_pull_url"), &mut hls);
    collect_pull_candidates(stream_url.get("flv_pull_url"), &mut flv);
    collect_pull_candidates(stream_url.get("flv_pull_url_map"), &mut flv);

    let (protocol, pool, used_flv_fallback) = if !hls.is_empty() {
        (StreamProtocol::Hls, hls, false)
    } else if !flv.is_empty() {
        (StreamProtocol::Flv, flv, true)
    } else {
        return Err(ResolveError::UpstreamChanged(
            "抖音开播响应中没有可用的 HLS/FLV 流地址，可能为网页端不支持的直播类型或接口结构已变更".into(),
        ));
    };

    if used_flv_fallback {
        notices.push("该直播间未提供可用的 HLS 流，已回退到 FLV".to_string());
    }
    let selected = choose_candidate(&pool, quality, notices)
        .ok_or_else(|| ResolveError::UpstreamChanged("抖音开播响应中没有可用的流地址".into()))?;

    Ok(SelectedStream { url: selected.url, protocol, quality_label: selected.label })
}

fn build_stream_headers(cookie: Option<&str>, user_agent: &str) -> Vec<(String, String)> {
    let mut headers = vec![
        ("Referer".to_string(), DOUYIN_REFERER.to_string()),
        ("User-Agent".to_string(), user_agent.to_string()),
    ];
    if let Some(cookie) = cookie.and_then(sanitize_cookie) {
        headers.push(("Cookie".to_string(), cookie));
    }
    headers
}

/// 把解析后的直播间快照与画质选择结果组装成 `RoomResolution`。
fn build_resolution(parsed: ParsedRoom, quality: Quality, cookie: Option<&str>, user_agent: &str) -> Result<RoomResolution, ResolveError> {
    let ParsedRoom { live, anchor_name, title, cover_url, stream_url } = parsed;

    if !live {
        return Ok(RoomResolution {
            live: false,
            anchor_name,
            title,
            cover_url,
            stream: None,
            notice: None,
            cookie_updates: Vec::new(),
        });
    }

    let Some(stream_url) = stream_url.as_ref() else {
        return Err(ResolveError::Unsupported(
            "该直播类型或玩法网页端暂不支持解析（开播响应未返回 stream_url），请尝试在抖音 App 中分享直播间或配置有效 Cookie 后重试".into(),
        ));
    };

    let mut notices: Vec<String> = Vec::new();
    let selected = select_stream(stream_url, quality, &mut notices)?;
    let headers = build_stream_headers(cookie, user_agent);
    let stream = StreamInfo {
        url: selected.url,
        protocol: selected.protocol,
        headers,
        quality_label: selected.quality_label,
    };
    let notice = if notices.is_empty() { None } else { Some(notices.join("；")) };

    Ok(RoomResolution {
        live: true,
        anchor_name,
        title,
        cover_url,
        stream: Some(stream),
        notice,
        cookie_updates: Vec::new(),
    })
}

/// 纯函数：响应体 + 画质 + 实际使用的 Cookie/UA -> `RoomResolution`。
fn interpret_enter_body(body: &str, quality: Quality, cookie: Option<&str>, user_agent: &str) -> Result<RoomResolution, ResolveError> {
    let parsed = parse_enter_response(body)?;
    build_resolution(parsed, quality, cookie, user_agent)
}

// ---------------------------------------------------------------------------
// HTTP 错误映射
// ---------------------------------------------------------------------------

fn transport_reason(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "请求超时"
    } else if error.is_connect() {
        "无法连接服务器"
    } else {
        "网络请求异常"
    }
}

/// 不把 `reqwest::Error` 的 Display 拼进错误（其中可能带完整请求 URL/查询串）；只保留中文原因。
fn map_reqwest_error(error: reqwest::Error) -> ResolveError {
    ResolveError::Transport(format!("请求抖音接口失败：{}", transport_reason(&error)))
}

fn map_http_status(status: reqwest::StatusCode) -> ResolveError {
    let code = status.as_u16();
    match code {
        401 => ResolveError::AuthRequired("抖音接口要求登录（HTTP 401），请在设置中配置有效的抖音 Cookie 后重试".into()),
        403 => ResolveError::RiskControlled("抖音接口拒绝访问（HTTP 403），可能触发风控，请配置有效 Cookie 或稍后重试".into()),
        404 => ResolveError::NotFound("抖音直播间不存在或接口地址已变更（HTTP 404）".into()),
        408 => ResolveError::Transport("抖音接口请求超时（HTTP 408）".into()),
        429 => ResolveError::RateLimited("抖音接口请求过于频繁（HTTP 429），请稍后重试".into()),
        500..=599 => ResolveError::Transport(format!("抖音服务暂时不可用（HTTP {code}），请稍后重试")),
        300..=399 => ResolveError::RiskControlled(format!("抖音接口返回重定向（HTTP {code}），可能触发了验证或风控")),
        _ => ResolveError::UpstreamChanged(format!("抖音接口返回异常状态（HTTP {code}）")),
    }
}

// ---------------------------------------------------------------------------
// 单元测试（全部离线，不访问真实抖音）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TEST_UA: &str = DESKTOP_UA;
    const DLR_QUERY: &str = "aid=6383&app_name=douyin_web&live_id=1&device_platform=web&language=zh-CN&browser_language=zh-CN&browser_platform=Win32&browser_name=Chrome&browser_version=116.0.0.0&web_rid=80017709309&msToken=";

    fn sdk_stream_data(origin_hls: &str, origin_flv: &str, vcodec: Option<&str>) -> String {
        let sdk_params = match vcodec {
            Some(value) => json!({ "VCodec": value }).to_string(),
            None => "{}".to_string(),
        };
        json!({
            "data": {
                "origin": {
                    "main": {
                        "hls": origin_hls,
                        "flv": origin_flv,
                        "sdk_params": sdk_params
                    }
                }
            }
        })
        .to_string()
    }

    /// 带 live_core_sdk_data.pull_data.stream_data 的开播响应。
    fn live_body_with_sdk(origin_hls: &str, origin_flv: &str, vcodec: Option<&str>, hls_map: Value, flv_map: Value) -> String {
        let stream_data = sdk_stream_data(origin_hls, origin_flv, vcodec);
        json!({
            "status_code": 0,
            "data": {
                "user": {
                    "nickname": "测试主播",
                    "avatar_thumb": { "url_list": ["https://img.example/avatar.jpg"] }
                },
                "data": [{
                    "status": 2,
                    "title": "测试直播标题",
                    "cover": { "url_list": ["https://img.example/cover.jpg"] },
                    "stream_url": {
                        "live_core_sdk_data": { "pull_data": { "stream_data": stream_data } },
                        "hls_pull_url_map": hls_map,
                        "flv_pull_url": flv_map
                    }
                }]
            }
        })
        .to_string()
    }

    /// 只有 hls_pull_url_map / flv_pull_url、没有 live_core_sdk_data 的开播响应。
    fn live_body_with_maps(hls_map: Value, flv_map: Value) -> String {
        json!({
            "status_code": 0,
            "data": {
                "user": { "nickname": "测试主播" },
                "data": [{
                    "status": 2,
                    "title": "测试直播标题",
                    "stream_url": {
                        "hls_pull_url_map": hls_map,
                        "flv_pull_url": flv_map
                    }
                }]
            }
        })
        .to_string()
    }

    fn resolve_with(body: &str, quality: Quality) -> Result<RoomResolution, ResolveError> {
        interpret_enter_body(body, quality, None, TEST_UA)
    }

    // ----- parse_input -----

    #[test]
    fn parse_input_accepts_web_room_variants_and_canonicalises() {
        let resolver = DouyinResolver::new();
        let parsed = resolver.parse_input("https://live.douyin.com/80017709309").unwrap();
        assert_eq!(parsed.platform, Platform::Douyin);
        assert_eq!(parsed.room_key, "80017709309");
        assert_eq!(parsed.canonical_url, "https://live.douyin.com/80017709309");

        // query + 尾斜杠
        let parsed = resolver.parse_input("https://live.douyin.com/abc_123/?enter_from=web&from=share#frag").unwrap();
        assert_eq!(parsed.room_key, "abc_123");
        assert_eq!(parsed.canonical_url, "https://live.douyin.com/abc_123");

        // 无 scheme
        let parsed = resolver.parse_input("live.douyin.com/Room_01?foo=bar").unwrap();
        assert_eq!(parsed.room_key, "Room_01");
        assert_eq!(parsed.canonical_url, "https://live.douyin.com/Room_01");

        // 首尾空白、大写主机、http 同样规范化到 https。
        let parsed = resolver.parse_input("  http://LIVE.DOUYIN.COM/12345/  ").unwrap();
        assert_eq!(parsed.room_key, "12345");
        assert_eq!(parsed.canonical_url, "https://live.douyin.com/12345");
    }

    #[test]
    fn parse_input_rejects_short_links_homepages_and_non_room_inputs() {
        let resolver = DouyinResolver::new();
        // 短链/主页/App 分享链接：识别为抖音生态但首版不支持 -> Unsupported。
        for input in [
            "https://www.douyin.com/user/MS4wLjABAAAAexample",
            "https://www.douyin.com/root/live/123",
            "https://www.iesdouyin.com/share/user/example",
            "https://live.douyin.com/user/example",
            "https://live.douyin.com/following/list",
        ] {
            let err = resolver.parse_input(input).unwrap_err();
            assert!(matches!(err, ResolveError::Unsupported(_)), "{input} -> {err:?}");
            let text = err.to_string();
            assert!(text.contains("直播") || text.contains("暂不支持"), "unexpected message: {text}");
        }

        // 非抖音域名、缺少房间号、子页面、非法字符、过长、纯下划线、纯数字以外的任意文本。
        for input in [
            "https://example.com/12345",
            "https://live.douyin.com.evil.example/12345",
            "https://live.douyin.com/",
            "https://live.douyin.com/?foo=1",
            "https://live.douyin.com/123/extra",
            "https://live.douyin.com/abc-def",
            "https://live.douyin.com/abc%20def",
            "https://live.douyin.com/中文",
            "https://live.douyin.com/___",
            "123456",
            "",
            "not a url",
        ] {
            let err = resolver.parse_input(input).unwrap_err();
            assert!(
                matches!(err, ResolveError::InvalidInput(_) | ResolveError::Unsupported(_)),
                "{input} -> {err:?}"
            );
        }

        // 长度边界：64 允许，65 拒绝。
        let ok = "a".repeat(64);
        assert_eq!(resolver.parse_input(&format!("https://live.douyin.com/{ok}")).unwrap().room_key, ok);
        let too_long = "a".repeat(65);
        assert!(matches!(
            resolver.parse_input(&format!("https://live.douyin.com/{too_long}")),
            Err(ResolveError::InvalidInput(_))
        ));
    }

    #[test]
    fn parse_input_accepts_follow_list_live_long_link_and_ignores_anchor_id() {
        let resolver = DouyinResolver::new();
        for input in [
            "https://www.douyin.com/follow/live/764415684837?anchor_id=814084276627245",
            "https://www.douyin.com/follow/live/764415684837/?anchor_id=814084276627245&from=follow",
            "https://douyin.com/follow/live/764415684837",
        ] {
            let parsed = resolver.parse_input(input).unwrap_or_else(|e| panic!("{input}: {e}"));
            assert_eq!(parsed.platform, Platform::Douyin);
            assert_eq!(parsed.room_key, "764415684837");
            assert_eq!(parsed.canonical_url, "https://live.douyin.com/764415684837");
        }
        // 关注列表路径缺少/非法房间号仍拒绝，绝不使用 query 的 anchor_id 代替。
        for input in [
            "https://www.douyin.com/follow/live/?anchor_id=814084276627245",
            "https://www.douyin.com/follow/live/abc-def?anchor_id=814084276627245",
            "https://www.douyin.com/follow/live/123/extra",
            "https://www.douyin.com/live/123",
        ] {
            assert!(resolver.parse_input(input).is_err(), "{input} should fail");
        }
    }

    #[test]
    fn share_short_links_are_local_only_and_guide_to_long_link() {
        let resolver = DouyinResolver::new();
        for input in ["https://v.douyin.com/TBdB-XUCc34/", "https://v.douyin.com/ajY-6ZDPOw4/", "https://sub.v.douyin.com/x"] {
            let err = resolver.parse_input(input).unwrap_err();
            assert!(matches!(err, ResolveError::ShortLinkUnsupported(_)), "{input}: {err:?}");
            assert_eq!(err.code(), "short_link_unsupported");
            assert!(err.to_string().contains("暂不支持自动解析"));
            assert!(err.to_string().contains("https://live.douyin.com/[抖音号]"));
        }
    }

    // ----- 请求构造 -----

    #[test]
    fn enter_query_matches_reference_parameter_order_and_values() {
        let query = build_enter_query("80017709309");
        assert_eq!(query, DLR_QUERY);
        assert_eq!(query.matches("msToken=").count(), 1);
        assert!(query.ends_with("&web_rid=80017709309&msToken="));
    }

    #[test]
    fn signed_api_url_appends_signature_verbatim() {
        let query = build_enter_query("80017709309");
        let signature = "E7mh/abc-DEF0123456789=";
        let url = build_signed_api_url(&query, signature);
        assert_eq!(url, format!("https://live.douyin.com/webcast/room/web/enter/?{query}&a_bogus={signature}"));
        // 签名里的 '/' '-' '=' 必须原样保留，不能二次编码；原始 query 顺序与 & 也不能被破坏。
        assert!(url.contains("&a_bogus=E7mh/abc-DEF0123456789="));
        assert!(url.contains("web_rid=80017709309&msToken=&a_bogus="));
    }

    #[test]
    fn signer_integration_uses_desktop_ua_and_produces_query_safe_signature() {
        // 实际 a_bogus 依赖当前时间；这里只验证形状与 UA 常量一致性，黄金值在 douyin_sign 测试中冻结时钟验证。
        let query = build_enter_query("80017709309");
        let signature = abogus(&query, TEST_UA).unwrap();
        assert_eq!(signature.len(), 164);
        assert!(signature.ends_with('='));
        assert!(!signature.contains('&') && !signature.contains('?') && !signature.contains('#') && !signature.contains('%'));
        let url = build_signed_api_url(&query, &signature);
        assert!(url.ends_with(&format!("&a_bogus={signature}")));
        assert!(url.contains("&msToken=&a_bogus="));
    }

    // ----- Cookie 处理 -----

    #[test]
    fn anonymous_cookie_extraction_is_allowlisted_and_sanitised() {
        let cookie = extract_anonymous_cookie([
            "ttwid=anon_ttwid_value; Path=/; HttpOnly",
            "msToken=anon_ms_token_value; Max-Age=3600; Path=/",
            "passport_csrf_token=should_not_be_cached; Path=/",
            "ttcid=anon_ttcid; Path=/",
        ])
        .unwrap();
        assert_eq!(cookie, "ttwid=anon_ttwid_value; msToken=anon_ms_token_value; ttcid=anon_ttcid");
        assert!(!cookie.contains("passport_csrf_token"));
        assert!(!cookie.contains("should_not_be_cached"));

        // 同名后者覆盖前者；值里允许 '='。
        let cookie = extract_anonymous_cookie(["ttwid=first; Path=/", "ttwid=second=with=equals; Path=/"]).unwrap();
        assert_eq!(cookie, "ttwid=second=with=equals");

        // 非白名单、空值、控制字符、非 ASCII、超长值全部忽略。
        let long_value = "x".repeat(MAX_ANONYMOUS_COOKIE_VALUE_LEN + 1);
        let long_cookie = format!("ttcid={long_value}; Path=/");
        assert!(extract_anonymous_cookie([
            "other=value; Path=/",
            "ttwid=; Path=/",
            "ttwid=bad\r\nInjected: yes; Path=/",
            "msToken=中文; Path=/",
            long_cookie.as_str(),
        ])
        .is_none());
        assert!(extract_anonymous_cookie(Vec::<&str>::new()).is_none());
        assert!(extract_anonymous_cookie(["garbage-without-equals"]).is_none());
    }

    #[test]
    fn cookie_header_is_optional_and_trimmed() {
        let headers = build_stream_headers(Some("  ttwid=abc; msToken=def  "), TEST_UA);
        assert_eq!(headers.len(), 3);
        assert_eq!(headers[0], ("Referer".to_string(), "https://live.douyin.com/".to_string()));
        assert_eq!(headers[1], ("User-Agent".to_string(), TEST_UA.to_string()));
        assert_eq!(headers[2], ("Cookie".to_string(), "ttwid=abc; msToken=def".to_string()));

        let headers = build_stream_headers(None, TEST_UA);
        assert_eq!(headers.len(), 2);
        assert_eq!(headers[0].0, "Referer");
        assert_eq!(headers[1].0, "User-Agent");

        // 空串/控制字符/非 ASCII 不进入请求头。
        assert_eq!(build_stream_headers(Some("   "), TEST_UA).len(), 2);
        assert_eq!(build_stream_headers(Some("ttwid=x\r\nX-Evil: 1"), TEST_UA).len(), 2);
        assert_eq!(build_stream_headers(Some("ttwid=中文"), TEST_UA).len(), 2);
    }

    // ----- 开播解析与流选择 -----

    #[test]
    fn offline_room_returns_metadata_without_stream() {
        let body = json!({
            "status_code": 0,
            "data": {
                "user": {
                    "nickname": "离线主播",
                    "avatar_thumb": { "url_list": ["https://img.example/avatar.jpg"] }
                },
                "data": [{
                    "status": 4,
                    "title": "离线时的标题"
                }]
            }
        })
        .to_string();
        let resolution = resolve_with(&body, Quality::Origin).unwrap();
        assert!(!resolution.live);
        assert_eq!(resolution.anchor_name, "离线主播");
        assert_eq!(resolution.title, "离线时的标题");
        assert_eq!(resolution.cover_url.as_deref(), Some("https://img.example/avatar.jpg"));
        assert!(resolution.stream.is_none());
        assert!(resolution.notice.is_none());
        assert!(resolution.cookie_updates.is_empty());

        // status 是数字字符串也接受；title 缺失时回退主播昵称；cover 为空时回退头像。
        let body = json!({
            "status_code": "0",
            "data": {
                "user": { "nickname": "只有昵称", "avatar_url": "https://img.example/avatar2.jpg" },
                "data": [{ "status": "4", "title": "   " }]
            }
        })
        .to_string();
        let resolution = resolve_with(&body, Quality::Origin).unwrap();
        assert!(!resolution.live);
        assert_eq!(resolution.anchor_name, "只有昵称");
        assert_eq!(resolution.title, "只有昵称");
        assert_eq!(resolution.cover_url.as_deref(), Some("https://img.example/avatar2.jpg"));
        assert!(resolution.stream.is_none());
    }

    #[test]
    fn live_room_prefers_origin_hls_with_codec_and_preserves_query() {
        let body = live_body_with_sdk(
            "https://pull.example/origin.m3u8?sign=abc123&expire=1700000000&ratio=origin",
            "https://pull.example/origin.flv?sign=flv123&expire=1700000000",
            Some("h264"),
            json!({
                "ORIGIN": "https://pull.example/map-origin.m3u8?sign=map-origin",
                "FULL_HD1": "https://pull.example/full_hd1.m3u8?sign=full",
                "HD1": "https://pull.example/hd1.m3u8?sign=hd",
                "SD1": "https://pull.example/sd1.m3u8?sign=sd1",
                "SD2": "https://pull.example/sd2.m3u8?sign=sd2"
            }),
            json!({ "ORIGIN": "https://pull.example/map-origin.flv?sign=map-flv" }),
        );

        // 带 Cookie 验证请求头。
        let resolution = interpret_enter_body(&body, Quality::Origin, Some("ttwid=test; msToken=test2"), TEST_UA).unwrap();
        assert!(resolution.live);
        assert_eq!(resolution.anchor_name, "测试主播");
        assert_eq!(resolution.title, "测试直播标题");
        assert_eq!(resolution.cover_url.as_deref(), Some("https://img.example/cover.jpg"));
        assert!(resolution.notice.is_none());

        let stream = resolution.stream.expect("live room must have a stream");
        assert_eq!(stream.protocol, StreamProtocol::Hls);
        // origin SDK 的 HLS 优先于 map 的 ORIGIN；原始 query 的 & 与参数原样保留，只追加 &codec=h264。
        assert_eq!(
            stream.url,
            "https://pull.example/origin.m3u8?sign=abc123&expire=1700000000&ratio=origin&codec=h264"
        );
        assert_eq!(stream.quality_label, "原画");
        assert_eq!(stream.headers.len(), 3);
        assert_eq!(stream.headers[0], ("Referer".to_string(), "https://live.douyin.com/".to_string()));
        assert_eq!(stream.headers[1], ("User-Agent".to_string(), TEST_UA.to_string()));
        assert_eq!(stream.headers[2], ("Cookie".to_string(), "ttwid=test; msToken=test2".to_string()));

        // 无 Cookie 时 headers 只有 Referer / User-Agent。
        let resolution = resolve_with(&body, Quality::Origin).unwrap();
        let stream = resolution.stream.unwrap();
        assert_eq!(stream.headers.len(), 2);
        assert!(stream.headers.iter().all(|(name, _)| name.as_str() != "Cookie"));
    }

    #[test]
    fn pull_datas_origin_url_wins_but_codec_comes_from_pull_data() {
        let pull_data_sd = sdk_stream_data(
            "https://pull.example/pull-data.m3u8?sign=pd&expire=1",
            "https://pull.example/pull-data.flv?sign=pdf&expire=1",
            Some("h265"),
        );
        let pull_datas_sd = sdk_stream_data(
            "https://pull.example/pull-datas.m3u8?sign=ps&expire=2",
            "https://pull.example/pull-datas.flv?sign=psf&expire=2",
            Some("h264"),
        );
        let body = json!({
            "status_code": 0,
            "data": {
                "user": { "nickname": "双流主播" },
                "data": [{
                    "status": 2,
                    "title": "pull_datas 测试",
                    "stream_url": {
                        "live_core_sdk_data": { "pull_data": { "stream_data": pull_data_sd } },
                        "pull_datas": {
                            "origin": { "stream_data": pull_datas_sd }
                        },
                        "hls_pull_url_map": {},
                        "flv_pull_url": {}
                    }
                }]
            }
        })
        .to_string();

        let resolution = resolve_with(&body, Quality::Origin).unwrap();
        let stream = resolution.stream.unwrap();
        assert_eq!(stream.protocol, StreamProtocol::Hls);
        // 按 DLR：origin URL 来自 pull_datas 条目，VCodec 来自 live_core_sdk_data.pull_data.stream_data。
        assert_eq!(stream.url, "https://pull.example/pull-datas.m3u8?sign=ps&expire=2&codec=h265");
        assert_eq!(stream.quality_label, "原画");
        assert!(resolution.notice.is_none());
    }

    #[test]
    fn pull_datas_falls_back_when_it_has_no_origin_or_no_entries() {
        // pull_datas 条目没有 origin，pull_data 有 origin：应退回 pull_data。
        let pull_data_sd = sdk_stream_data("https://pull.example/pd.m3u8?sign=pd", "https://pull.example/pd.flv?sign=pdf", Some("h264"));
        let body = json!({
            "status_code": 0,
            "data": {
                "user": { "nickname": "回退主播" },
                "data": [{
                    "status": 2,
                    "title": "回退",
                    "stream_url": {
                        "live_core_sdk_data": { "pull_data": { "stream_data": pull_data_sd } },
                        "pull_datas": { "hd": { "stream_data": "{\"data\":{}}" } }
                    }
                }]
            }
        })
        .to_string();
        let resolution = resolve_with(&body, Quality::Origin).unwrap();
        let stream = resolution.stream.unwrap();
        assert_eq!(stream.url, "https://pull.example/pd.m3u8?sign=pd&codec=h264");

        // 仅 pull_data、没有 pull_datas 键。
        let body = live_body_with_sdk("https://pull.example/only.m3u8?sign=only", "", Some("h265"), json!({}), json!({}));
        let stream = resolve_with(&body, Quality::Origin).unwrap().stream.unwrap();
        assert_eq!(stream.protocol, StreamProtocol::Hls);
        assert_eq!(stream.url, "https://pull.example/only.m3u8?sign=only&codec=h265");
    }

    #[test]
    fn origin_codec_is_optional_and_separator_is_well_formed() {
        // 无 VCodec：保持 URL 原样，不生成悬空 codec=。
        let body = live_body_with_sdk("https://pull.example/no-codec.m3u8?sign=a&expire=1", "", None, json!({}), json!({}));
        let stream = resolve_with(&body, Quality::Origin).unwrap().stream.unwrap();
        assert_eq!(stream.url, "https://pull.example/no-codec.m3u8?sign=a&expire=1");

        // URL 没有 '?' 时用 '?' 引入 codec。
        let body = live_body_with_sdk("https://pull.example/plain.m3u8", "", Some("h265"), json!({}), json!({}));
        let stream = resolve_with(&body, Quality::Origin).unwrap().stream.unwrap();
        assert_eq!(stream.url, "https://pull.example/plain.m3u8?codec=h265");

        // 直接验证 append_codec_param 的边界。
        assert_eq!(append_codec_param("https://x.example/a.m3u8?sign=1&expire=2", Some("h264")), "https://x.example/a.m3u8?sign=1&expire=2&codec=h264");
        assert_eq!(append_codec_param("https://x.example/a.m3u8", Some("h264")), "https://x.example/a.m3u8?codec=h264");
        assert_eq!(append_codec_param("https://x.example/a.m3u8?sign=1&", Some("h264")), "https://x.example/a.m3u8?sign=1&codec=h264");
        assert_eq!(append_codec_param("https://x.example/a.m3u8?sign=1", None), "https://x.example/a.m3u8?sign=1");
        assert_eq!(append_codec_param("https://x.example/a.m3u8?sign=1", Some("   ")), "https://x.example/a.m3u8?sign=1");
        // 异常 VCodec 被 sanitize 掉，不会污染 URL。
        assert_eq!(sanitize_codec("h264"), Some("h264".to_string()));
        assert_eq!(sanitize_codec("h265&evil=1"), None);
        assert_eq!(sanitize_codec("h264\r\nX: y"), None);
        assert_eq!(sanitize_codec(""), None);
        assert_eq!(sanitize_codec(&"a".repeat(33)), None);
    }

    #[test]
    fn sdk_origin_flv_only_falls_back_to_flv_with_codec() {
        let body = live_body_with_sdk("", "https://pull.example/origin.flv?sign=flv&expire=9", Some("h265"), json!({}), json!({}));
        let resolution = resolve_with(&body, Quality::Origin).unwrap();
        let stream = resolution.stream.unwrap();
        assert_eq!(stream.protocol, StreamProtocol::Flv);
        assert_eq!(stream.url, "https://pull.example/origin.flv?sign=flv&expire=9&codec=h265");
        assert_eq!(stream.quality_label, "原画");
        assert!(resolution.notice.as_deref().unwrap_or("").contains("FLV"));
    }

    #[test]
    fn map_only_room_selects_explicit_quality_tiers() {
        let hls_map = json!({
            // 故意不按画质顺序书写；选择不应依赖 JSON 键顺序。
            "SD2": "https://cdn.example/sd2.m3u8?sign=sd2",
            "HD1": "https://cdn.example/hd1.m3u8?sign=hd1",
            "ORIGIN": "https://cdn.example/origin.m3u8?sign=origin&expire=1",
            "SD1": "https://cdn.example/sd1.m3u8?sign=sd1",
            "FULL_HD1": "https://cdn.example/full_hd1.m3u8?sign=full"
        });
        let flv_map = json!({
            "ORIGIN": "https://cdn.example/origin.flv?sign=flv-origin",
            "FULL_HD1": "https://cdn.example/full.flv?sign=flv-full"
        });
        let body = live_body_with_maps(hls_map, flv_map);

        let cases = [
            (Quality::Origin, "https://cdn.example/origin.m3u8?sign=origin&expire=1", "原画", false),
            (Quality::Bluray, "https://cdn.example/origin.m3u8?sign=origin&expire=1", "原画", true),
            (Quality::Ultra, "https://cdn.example/full_hd1.m3u8?sign=full", "超清", false),
            (Quality::Hd, "https://cdn.example/hd1.m3u8?sign=hd1", "高清", false),
            (Quality::Sd, "https://cdn.example/sd1.m3u8?sign=sd1", "标清", false),
            (Quality::Smooth, "https://cdn.example/sd2.m3u8?sign=sd2", "流畅", false),
        ];
        for (quality, expected_url, expected_label, expect_notice) in cases {
            let resolution = resolve_with(&body, quality).unwrap();
            let stream = resolution.stream.unwrap();
            assert_eq!(stream.protocol, StreamProtocol::Hls, "{quality:?}");
            assert_eq!(stream.url, expected_url, "{quality:?}");
            assert_eq!(stream.quality_label, expected_label, "{quality:?}");
            assert_eq!(resolution.notice.is_some(), expect_notice, "{quality:?} notice={:?}", resolution.notice);
            if expect_notice {
                assert!(resolution.notice.unwrap().contains("蓝光"));
            }
        }
    }

    #[test]
    fn missing_target_tier_downgrades_or_uses_nearest_and_sets_notice() {
        // 只有 FULL_HD1/HD1/SD1：请求原画 -> 取最高可用 FULL_HD1，降级并提示。
        let body = live_body_with_maps(
            json!({
                "SD1": "https://cdn.example/sd1.m3u8",
                "HD1": "https://cdn.example/hd1.m3u8",
                "FULL_HD1": "https://cdn.example/full.m3u8"
            }),
            json!({}),
        );
        let resolution = resolve_with(&body, Quality::Origin).unwrap();
        let stream = resolution.stream.unwrap();
        assert_eq!(stream.url, "https://cdn.example/full.m3u8");
        assert_eq!(stream.quality_label, "超清");
        let notice = resolution.notice.expect("downgrade must set notice");
        assert!(notice.contains("未找到原画") && notice.contains("降级") && notice.contains("超清"), "{notice}");

        // 有 ORIGIN + SD1，请求超清(80)：没有 <=80 的档位时？SD1(40) 是更低档 -> 降级到 SD1，而不是升级到原画。
        let body = live_body_with_maps(
            json!({ "ORIGIN": "https://cdn.example/origin.m3u8", "SD1": "https://cdn.example/sd1.m3u8" }),
            json!({}),
        );
        let resolution = resolve_with(&body, Quality::Ultra).unwrap();
        let stream = resolution.stream.unwrap();
        assert_eq!(stream.url, "https://cdn.example/sd1.m3u8");
        assert_eq!(stream.quality_label, "标清");
        let notice = resolution.notice.unwrap();
        assert!(notice.contains("未找到超清") && notice.contains("降级") && notice.contains("标清"), "{notice}");

        // 有 ORIGIN + UHD，请求高清(60)：没有更低档，取高于目标的最低档 UHD(80)，提示使用可用档。
        let body = live_body_with_maps(
            json!({ "ORIGIN": "https://cdn.example/origin.m3u8", "UHD": "https://cdn.example/uhd.m3u8" }),
            json!({}),
        );
        let resolution = resolve_with(&body, Quality::Hd).unwrap();
        let stream = resolution.stream.unwrap();
        assert_eq!(stream.url, "https://cdn.example/uhd.m3u8");
        assert_eq!(stream.quality_label, "超清");
        let notice = resolution.notice.unwrap();
        assert!(notice.contains("未找到高清") && notice.contains("已使用可用的超清"), "{notice}");

        // 请求流畅(20)但只有 ORIGIN + HD1：无更低档，取最低的更高档 HD1，而不是原画。
        let body = live_body_with_maps(
            json!({ "ORIGIN": "https://cdn.example/origin.m3u8", "HD1": "https://cdn.example/hd1.m3u8" }),
            json!({}),
        );
        let resolution = resolve_with(&body, Quality::Smooth).unwrap();
        let stream = resolution.stream.unwrap();
        assert_eq!(stream.url, "https://cdn.example/hd1.m3u8");
        assert_eq!(stream.quality_label, "高清");
        let notice = resolution.notice.unwrap();
        assert!(notice.contains("未找到流畅") && notice.contains("高清"), "{notice}");

        // 请求蓝光但没有 ORIGIN/BD，只有超清/高清：降级到最高可用超清。
        let body = live_body_with_maps(
            json!({ "FULL_HD1": "https://cdn.example/full.m3u8", "HD1": "https://cdn.example/hd1.m3u8" }),
            json!({}),
        );
        let resolution = resolve_with(&body, Quality::Bluray).unwrap();
        let stream = resolution.stream.unwrap();
        assert_eq!(stream.url, "https://cdn.example/full.m3u8");
        assert_eq!(stream.quality_label, "超清");
        let notice = resolution.notice.unwrap();
        assert!(notice.contains("未找到蓝光") && notice.contains("降级") && notice.contains("超清"), "{notice}");
    }

    #[test]
    fn hls_is_preferred_over_flv_even_when_flv_has_higher_tier() {
        let body = live_body_with_maps(
            json!({ "SD1": "https://hls.example/sd1.m3u8?sign=hls-sd" }),
            json!({ "ORIGIN": "https://flv.example/origin.flv?sign=flv-origin" }),
        );
        let resolution = resolve_with(&body, Quality::Origin).unwrap();
        let stream = resolution.stream.unwrap();
        assert_eq!(stream.protocol, StreamProtocol::Hls);
        assert_eq!(stream.url, "https://hls.example/sd1.m3u8?sign=hls-sd");
        assert_eq!(stream.quality_label, "标清");
        let notice = resolution.notice.unwrap();
        assert!(notice.contains("未找到原画") && notice.contains("降级"), "{notice}");
        assert!(!notice.contains("FLV"), "HLS existed, must not report FLV fallback: {notice}");
    }

    #[test]
    fn flv_only_room_returns_flv_with_fallback_notice() {
        let body = live_body_with_maps(json!({}), json!({ "ORIGIN": "https://flv.example/origin.flv?sign=abc&expire=2" }));
        let resolution = resolve_with(&body, Quality::Origin).unwrap();
        let stream = resolution.stream.unwrap();
        assert_eq!(stream.protocol, StreamProtocol::Flv);
        assert_eq!(stream.url, "https://flv.example/origin.flv?sign=abc&expire=2");
        assert_eq!(stream.quality_label, "原画");
        let notice = resolution.notice.unwrap();
        assert!(notice.contains("FLV") && notice.contains("回退"), "{notice}");

        // 字符串形式的旧版单地址字段也兼容。
        let body = json!({
            "status_code": 0,
            "data": {
                "user": { "nickname": "旧版主播" },
                "data": [{
                    "status": 2,
                    "title": "旧版",
                    "stream_url": {
                        "hls_pull_url": "https://legacy.example/live.m3u8?sign=legacy",
                        "flv_pull_url": "https://legacy.example/live.flv?sign=legacy"
                    }
                }]
            }
        })
        .to_string();
        let resolution = resolve_with(&body, Quality::Origin).unwrap();
        let stream = resolution.stream.unwrap();
        assert_eq!(stream.protocol, StreamProtocol::Hls);
        assert_eq!(stream.url, "https://legacy.example/live.m3u8?sign=legacy");
        assert!(resolution.notice.is_none());
    }

    #[test]
    fn invalid_or_unusable_urls_are_ignored_and_do_not_panic() {
        let body = live_body_with_maps(
            json!({
                "ORIGIN": "",
                "FULL_HD1": "javascript:alert(1)",
                "HD1": "ftp://cdn.example/hd.m3u8",
                "SD1": "https://cdn.example/has space.m3u8",
                "SD2": 12345
            }),
            json!({ "ORIGIN": "https://flv.example/ok.flv?sign=ok" }),
        );
        let resolution = resolve_with(&body, Quality::Origin).unwrap();
        let stream = resolution.stream.unwrap();
        assert_eq!(stream.protocol, StreamProtocol::Flv);
        assert_eq!(stream.url, "https://flv.example/ok.flv?sign=ok");

        // 没有任何可用 URL：UpstreamChanged，中文信息明确。
        let body = live_body_with_maps(json!({ "HD1": "not-a-url" }), json!({ "ORIGIN": "" }));
        let err = resolve_with(&body, Quality::Origin).unwrap_err();
        assert!(matches!(err, ResolveError::UpstreamChanged(_)), "{err:?}");
        assert!(err.to_string().contains("HLS/FLV") || err.to_string().contains("流地址"));
    }

    #[test]
    fn live_without_stream_url_is_unsupported_live_type() {
        let body = json!({
            "status_code": 0,
            "data": {
                "user": { "nickname": "特殊直播主播" },
                "data": [{ "status": 2, "title": "VR 直播" }]
            }
        })
        .to_string();
        let err = resolve_with(&body, Quality::Origin).unwrap_err();
        assert!(matches!(err, ResolveError::Unsupported(_)), "{err:?}");
        let text = err.to_string();
        assert!(text.contains("网页端") || text.contains("暂不支持"), "{text}");

        // stream_url 为 null 同样按缺失处理。
        let body = json!({
            "status_code": 0,
            "data": {
                "user": { "nickname": "特殊直播主播" },
                "data": [{ "status": 2, "title": "null stream_url", "stream_url": null }]
            }
        })
        .to_string();
        assert!(matches!(resolve_with(&body, Quality::Origin), Err(ResolveError::Unsupported(_))));

        // stream_url 是空对象：存在字段但没有可用流 -> UpstreamChanged。
        let body = live_body_with_maps(json!({}), json!({}));
        let err = resolve_with(&body, Quality::Origin).unwrap_err();
        assert!(matches!(err, ResolveError::UpstreamChanged(_)), "{err:?}");
    }

    // ----- 响应错误分类 -----

    #[test]
    fn empty_and_non_json_responses_are_classified() {
        let err = resolve_with("   ", Quality::Origin).unwrap_err();
        assert!(matches!(err, ResolveError::RiskControlled(_)), "{err:?}");

        let err = resolve_with("<html><head><title>验证码</title></head><body>请完成验证</body></html>", Quality::Origin).unwrap_err();
        assert!(matches!(err, ResolveError::RiskControlled(_)), "{err:?}");
        assert!(err.to_string().contains("风控") || err.to_string().contains("验证"));

        // 普通 HTML（无验证/风控文案）-> UpstreamChanged。
        let err = resolve_with("<!DOCTYPE html><html><body>maintenance</body></html>", Quality::Origin).unwrap_err();
        assert!(matches!(err, ResolveError::UpstreamChanged(_)), "{err:?}");

        // 纯文本/截断 JSON -> UpstreamChanged。
        for body in ["upstream error", "{\"data\":", "null", "[]"] {
            let err = resolve_with(body, Quality::Origin).unwrap_err();
            assert!(matches!(err, ResolveError::UpstreamChanged(_)), "{body:?} -> {err:?}");
        }
    }

    #[test]
    fn business_status_codes_are_mapped_by_hint() {
        let cases: [(&str, fn(&ResolveError) -> bool); 6] = [
            (r#"{"status_code": 10011, "status_msg": "系统繁忙，请稍后再试"}"#, |e| matches!(e, ResolveError::RateLimited(_))),
            (r#"{"status_code": 401, "status_msg": "未登录"}"#, |e| matches!(e, ResolveError::AuthRequired(_))),
            (r#"{"status_code": 10001, "status_msg": "请求过于频繁"}"#, |e| matches!(e, ResolveError::RateLimited(_))),
            (r#"{"status_code": 10002, "status_msg": "请完成验证码验证"}"#, |e| matches!(e, ResolveError::RiskControlled(_))),
            (r#"{"status_code": 10003, "status_msg": "该直播类型暂不支持"}"#, |e| matches!(e, ResolveError::Unsupported(_))),
            (r#"{"status_code": 10004, "status_msg": "unknown backend error"}"#, |e| matches!(e, ResolveError::UpstreamChanged(_))),
        ];
        for (body, predicate) in cases {
            let err = parse_enter_response(body).unwrap_err();
            assert!(predicate(&err), "{body} -> {err:?}");
        }

        // status_code 为 0 但 data 缺失，status_msg 给出登录/风控提示。
        let err = parse_enter_response(r#"{"status_code": 0, "data": null, "status_msg": "请先登录"}"#).unwrap_err();
        assert!(matches!(err, ResolveError::AuthRequired(_)), "{err:?}");
        let err = parse_enter_response(r#"{"status_code": 0, "data": null, "status_msg": "访问过于频繁"}"#).unwrap_err();
        assert!(matches!(err, ResolveError::RateLimited(_)), "{err:?}");

        // 直接测试 HTTP 状态映射。
        use reqwest::StatusCode;
        assert!(matches!(map_http_status(StatusCode::FORBIDDEN), ResolveError::RiskControlled(_)));
        assert!(matches!(map_http_status(StatusCode::UNAUTHORIZED), ResolveError::AuthRequired(_)));
        assert!(matches!(map_http_status(StatusCode::TOO_MANY_REQUESTS), ResolveError::RateLimited(_)));
        assert!(matches!(map_http_status(StatusCode::NOT_FOUND), ResolveError::NotFound(_)));
        assert!(matches!(map_http_status(StatusCode::BAD_GATEWAY), ResolveError::Transport(_)));
        assert!(matches!(map_http_status(StatusCode::BAD_REQUEST), ResolveError::UpstreamChanged(_)));
    }

    #[test]
    fn malformed_or_incomplete_json_is_upstream_changed() {
        let fixtures = [
            // 缺 data
            r#"{"status_code": 0}"#,
            // data 不是对象
            r#"{"status_code": 0, "data": []}"#,
            // 缺 data.data
            r#"{"status_code": 0, "data": {"user": {"nickname": "x"}}}"#,
            // data.data 不是数组
            r#"{"status_code": 0, "data": {"user": {"nickname": "x"}, "data": {}}}"#,
            // data.data 为空数组
            r#"{"status_code": 0, "data": {"user": {"nickname": "x"}, "data": []}}"#,
            // data.data[0] 不是对象
            r#"{"status_code": 0, "data": {"user": {"nickname": "x"}, "data": [null]}}"#,
            // 缺 user
            r#"{"status_code": 0, "data": {"data": [{"status": 4}]}}"#,
            // 缺 nickname
            r#"{"status_code": 0, "data": {"user": {}, "data": [{"status": 4}]}}"#,
            // 缺 status
            r#"{"status_code": 0, "data": {"user": {"nickname": "x"}, "data": [{"title": "t"}]}}"#,
            // status 不是数字
            r#"{"status_code": 0, "data": {"user": {"nickname": "x"}, "data": [{"status": "live"}]}}"#,
        ];
        for body in fixtures {
            let err = parse_enter_response(body).unwrap_err();
            assert!(matches!(err, ResolveError::UpstreamChanged(_)), "{body} -> {err:?}");
            // 错误信息不应回显完整上游响应。
            let text = err.to_string();
            assert!(!text.contains("status_code=0"), "unexpected raw echo in {text}");
        }
    }

    #[test]
    fn error_messages_do_not_echo_cookie_values() {
        // 模拟上游 status_msg 带敏感值：错误只保留脱敏后的短文案？这里验证 Cookie 本身不进入错误。
        let cookie = "ttwid=super_secret_cookie_value_12345; msToken=another_secret";
        let err = interpret_enter_body("", Quality::Origin, Some(cookie), TEST_UA).unwrap_err();
        let text = err.to_string();
        assert!(!text.contains("super_secret_cookie_value_12345"));
        assert!(!text.contains("another_secret"));
        assert!(!text.contains("ttwid="));

        let body = r#"{"status_code": 401, "status_msg": "未登录"}"#;
        let err = interpret_enter_body(body, Quality::Origin, Some(cookie), TEST_UA).unwrap_err();
        assert!(matches!(err, ResolveError::AuthRequired(_)));
        assert!(!err.to_string().contains("super_secret_cookie_value_12345"));
    }

    #[test]
    fn sdk_params_accepts_object_form_and_missing_vcodec() {
        // sdk_params 直接是对象（非字符串）时也兼容。
        let stream_data = json!({
            "data": {
                "origin": {
                    "main": {
                        "hls": "https://pull.example/object-sdk.m3u8?sign=obj",
                        "flv": "",
                        "sdk_params": { "VCodec": "h265" }
                    }
                }
            }
        })
        .to_string();
        let body = json!({
            "status_code": 0,
            "data": {
                "user": { "nickname": "对象参数主播" },
                "data": [{
                    "status": 2,
                    "title": "sdk_params 对象",
                    "stream_url": { "live_core_sdk_data": { "pull_data": { "stream_data": stream_data } } }
                }]
            }
        })
        .to_string();
        let stream = resolve_with(&body, Quality::Origin).unwrap().stream.unwrap();
        assert_eq!(stream.url, "https://pull.example/object-sdk.m3u8?sign=obj&codec=h265");

        // VCodec 缺失/空串：URL 不追加 codec。
        let body = live_body_with_sdk("https://pull.example/empty-codec.m3u8?sign=e", "", Some(""), json!({}), json!({}));
        let stream = resolve_with(&body, Quality::Origin).unwrap().stream.unwrap();
        assert_eq!(stream.url, "https://pull.example/empty-codec.m3u8?sign=e");
    }

    #[test]
    fn quality_tier_labels_cover_known_and_unknown_keys() {
        assert_eq!(quality_tier("ORIGIN"), (RANK_ORIGIN, "原画".to_string()));
        assert_eq!(quality_tier("origin"), (RANK_ORIGIN, "原画".to_string()));
        assert_eq!(quality_tier("BD"), (RANK_BLURAY, "蓝光".to_string()));
        assert_eq!(quality_tier("FULL_HD1"), (RANK_ULTRA, "超清".to_string()));
        assert_eq!(quality_tier("UHD"), (RANK_ULTRA, "超清".to_string()));
        assert_eq!(quality_tier("HD1"), (RANK_HD, "高清".to_string()));
        assert_eq!(quality_tier("SD1"), (RANK_SD, "标清".to_string()));
        assert_eq!(quality_tier("SD2"), (RANK_SMOOTH, "流畅".to_string()));
        assert_eq!(quality_tier("LD"), (RANK_SMOOTH, "流畅".to_string()));
        let (rank, label) = quality_tier("AV1_MAIN");
        assert_eq!(rank, RANK_UNKNOWN);
        assert!(label.contains("AV1_MAIN"));
    }
}
