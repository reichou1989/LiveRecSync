//! Platform adapter interface and resolver registry.
//!
//! Each platform lives in its own module and only deals with:
//!   * parsing/canonicalising a user supplied room URL;
//!   * fetching room metadata and a playable stream URL with the right headers.
//! Scheduling, FFmpeg supervision, persistence and retries belong to the engine.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::models::{Credentials, Platform, Quality, Room};

pub mod bilibili;
pub mod douyin;
pub mod pandatv;
pub mod soop;

pub const DESKTOP_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// Canonical result of parsing a user supplied room link.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ParsedInput {
    pub platform: Platform,
    pub room_key: String,
    pub canonical_url: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamProtocol {
    Hls,
    Flv,
    Rtmp,
    Other,
}

/// A playable stream plus any headers FFmpeg must send.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StreamInfo {
    pub url: String,
    pub protocol: StreamProtocol,
    /// Headers required by the CDN / platform. Applied to the FFmpeg input.
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    pub quality_label: String,
}

/// Result of checking a room and (when live) resolving its stream.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoomResolution {
    pub live: bool,
    #[serde(default)]
    pub anchor_name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub cover_url: Option<String>,
    #[serde(default)]
    pub stream: Option<StreamInfo>,
    /// Optional user-facing note, e.g. quality was downgraded because no login cookie is configured.
    #[serde(default)]
    pub notice: Option<String>,
    /// Refreshed credentials that the engine should persist (encrypted), e.g. SOOP login cookies.
    /// Field names are the same keys as `SECRET_FIELDS`.
    #[serde(default)]
    pub cookie_updates: Vec<CookieUpdate>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CookieUpdate {
    pub field: String,
    pub value: String,
}

impl RoomResolution {
    pub fn offline(anchor_name: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            live: false,
            anchor_name: anchor_name.into(),
            title: title.into(),
            cover_url: None,
            stream: None,
            notice: None,
            cookie_updates: Vec::new(),
        }
    }
}

/// Resolver error with a stable machine code and a concise Chinese user message.
#[derive(Clone, Debug, thiserror::Error)]
pub enum ResolveError {
    #[error("链接格式不正确：{0}")]
    InvalidInput(String),
    #[error("找不到直播间：{0}")]
    NotFound(String),
    #[error("需要登录或有效 Cookie：{0}")]
    AuthRequired(String),
    #[error("开播-密码房：{0}")]
    PasswordRoom(String),
    #[error("开播-付费房：{0}")]
    PaidRoom(String),
    #[error("开播-人满：{0}")]
    RoomFull(String),
    #[error("平台风控或验证拦截：{0}")]
    RiskControlled(String),
    #[error("当前网络区域受限：{0}")]
    RegionBlocked(String),
    #[error("请求过于频繁：{0}")]
    RateLimited(String),
    #[error("网络请求失败：{0}")]
    Transport(String),
    #[error("平台返回结构异常：{0}")]
    UpstreamChanged(String),
    #[error("签名计算失败：{0}")]
    SignerFailed(String),
    #[error("暂不支持：{0}")]
    Unsupported(String),
    /// A known official share short-link. Resolution is intentionally local-only:
    /// no network request is made; the caller shows the canonical long-link guidance.
    #[error("{0}")]
    ShortLinkUnsupported(String),
}

impl ResolveError {
    pub fn code(&self) -> &'static str {
        match self {
            ResolveError::InvalidInput(_) => "invalid_input",
            ResolveError::NotFound(_) => "not_found",
            ResolveError::AuthRequired(_) => "auth_required",
            ResolveError::PasswordRoom(_) => "password_room",
            ResolveError::PaidRoom(_) => "paid_room",
            ResolveError::RoomFull(_) => "room_full",
            ResolveError::RiskControlled(_) => "risk_controlled",
            ResolveError::RegionBlocked(_) => "region_blocked",
            ResolveError::RateLimited(_) => "rate_limited",
            ResolveError::Transport(_) => "transport",
            ResolveError::UpstreamChanged(_) => "upstream_changed",
            ResolveError::SignerFailed(_) => "signer_failed",
            ResolveError::Unsupported(_) => "unsupported",
            ResolveError::ShortLinkUnsupported(_) => "short_link_unsupported",
        }
    }

    /// Errors that will not fix themselves by simply retrying soon.
    pub fn is_structural(&self) -> bool {
        matches!(
            self,
            ResolveError::InvalidInput(_)
                | ResolveError::NotFound(_)
                | ResolveError::AuthRequired(_)
                | ResolveError::Unsupported(_)
                | ResolveError::ShortLinkUnsupported(_)
                | ResolveError::SignerFailed(_)
                | ResolveError::UpstreamChanged(_)
                | ResolveError::PaidRoom(_)
                | ResolveError::PasswordRoom(_)
        )
    }
}

/// Everything a resolver needs for one request. Cookies are decrypted in memory only.
#[derive(Clone)]
pub struct ResolveContext {
    pub http: reqwest::Client,
    pub credentials: Credentials,
    pub quality: Quality,
}

impl std::fmt::Debug for ResolveContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolveContext")
            .field("quality", &self.quality)
            .field("proxy_configured", &self.credentials.platform_proxy_url.is_some())
            .finish_non_exhaustive()
    }
}

impl ResolveContext {
    pub fn cookie_for(&self, platform: Platform) -> Option<&str> {
        let value = match platform {
            Platform::Bilibili => &self.credentials.bilibili_cookie,
            Platform::Douyin => &self.credentials.douyin_cookie,
            Platform::Soop => &self.credentials.soop_cookie,
            Platform::Pandatv => &self.credentials.pandatv_cookie,
        };
        value.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }
}

/// Build the shared HTTP client. Proxy configuration is optional and applied explicitly.
pub fn build_http_client(proxy_url: Option<&str>) -> Result<reqwest::Client, ResolveError> {
    let mut builder = reqwest::Client::builder()
        .user_agent(DESKTOP_UA)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::limited(10));
    match proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(url) => {
            let proxy = reqwest::Proxy::all(url)
                .map_err(|e| ResolveError::InvalidInput(format!("代理地址无效：{e}")))?;
            builder = builder.proxy(proxy);
        }
        None => {
            // Do not silently inherit ambient proxy variables: configuration is explicit in the UI.
            builder = builder.no_proxy();
        }
    }
    builder
        .build()
        .map_err(|e| ResolveError::Transport(format!("初始化 HTTP 客户端失败：{e}")))
}

#[async_trait]
pub trait PlatformResolver: Send + Sync {
    fn platform(&self) -> Platform;

    /// Parse and canonicalise a room URL. Must not perform network I/O.
    fn parse_input(&self, input: &str) -> Result<ParsedInput, ResolveError>;

    /// Fetch room state and, when live, resolve a playable stream URL.
    async fn resolve(&self, ctx: &ResolveContext, room: &Room) -> Result<RoomResolution, ResolveError>;
}

/// Registry holding one resolver per supported platform.
pub struct Registry {
    resolvers: HashMap<Platform, Arc<dyn PlatformResolver>>,
}

impl Registry {
    pub fn new() -> Self {
        let mut resolvers: HashMap<Platform, Arc<dyn PlatformResolver>> = HashMap::new();
        let bili: Arc<dyn PlatformResolver> = Arc::new(bilibili::BilibiliResolver::new());
        let douyin: Arc<dyn PlatformResolver> = Arc::new(douyin::DouyinResolver::new());
        let soop: Arc<dyn PlatformResolver> = Arc::new(soop::SoopResolver::new());
        let panda: Arc<dyn PlatformResolver> = Arc::new(pandatv::PandatvResolver::new());
        resolvers.insert(Platform::Bilibili, bili);
        resolvers.insert(Platform::Douyin, douyin);
        resolvers.insert(Platform::Soop, soop);
        resolvers.insert(Platform::Pandatv, panda);
        Self { resolvers }
    }

    pub fn get(&self, platform: Platform) -> Option<Arc<dyn PlatformResolver>> {
        self.resolvers.get(&platform).cloned()
    }

    /// Detect the platform from a URL or numeric room id and parse it with that adapter.
    pub fn parse_any(&self, input: &str) -> Result<ParsedInput, ResolveError> {
        let platform = detect_platform(input)
            .ok_or_else(|| ResolveError::InvalidInput("无法识别平台，请粘贴 SOOP、PandaTV、抖音或 B站的直播间链接".into()))?;
        let resolver = self
            .get(platform)
            .ok_or_else(|| ResolveError::Unsupported(format!("暂不支持平台 {}", platform.display_name())))?;
        resolver.parse_input(input)
    }
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

/// Detect the platform from a URL. Numeric-only input is treated as a Bilibili short room id.
pub fn detect_platform(input: &str) -> Option<Platform> {
    let raw = input.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.chars().all(|c| c.is_ascii_digit()) {
        return Some(Platform::Bilibili);
    }
    let candidate = if raw.contains("://") { raw.to_string() } else { format!("https://{raw}") };
    let parsed = url::Url::parse(&candidate).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let is_host = |suffix: &str| host == suffix || host.ends_with(&format!(".{suffix}"));
    if is_host("bilibili.com") || is_host("b23.tv") || is_host("bili2233.cn") {
        Some(Platform::Bilibili)
    } else if is_host("douyin.com") || is_host("iesdouyin.com") {
        Some(Platform::Douyin)
    } else if is_host("sooplive.co.kr") || is_host("sooplive.com") || is_host("afreecatv.com") {
        Some(Platform::Soop)
    } else if is_host("pandalive.co.kr") {
        Some(Platform::Pandatv)
    } else {
        None
    }
}

/// Normalise an input URL: trim, require http(s), default missing scheme to https.
pub(crate) fn normalize_url(input: &str) -> Result<url::Url, ResolveError> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err(ResolveError::InvalidInput("链接不能为空".into()));
    }
    let candidate = if raw.contains("://") { raw.to_string() } else { format!("https://{raw}") };
    let url = url::Url::parse(&candidate).map_err(|_| ResolveError::InvalidInput("链接格式无效".into()))?;
    match url.scheme() {
        "http" | "https" => Ok(url),
        other => Err(ResolveError::InvalidInput(format!("不支持的链接协议：{other}"))),
    }
}

/// Safe excerpt of an upstream body for logs/errors. Never include cookies or full responses.
pub(crate) fn body_excerpt(body: &str, max_chars: usize) -> String {
    let cleaned: String = body.chars().map(|c| if c.is_control() { ' ' } else { c }).take(max_chars).collect();
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_supported_hosts() {
        assert_eq!(detect_platform("https://live.bilibili.com/123"), Some(Platform::Bilibili));
        assert_eq!(detect_platform("12345"), Some(Platform::Bilibili));
        assert_eq!(detect_platform("https://live.douyin.com/123"), Some(Platform::Douyin));
        assert_eq!(detect_platform("https://play.sooplive.co.kr/demo"), Some(Platform::Soop));
        assert_eq!(detect_platform("https://www.pandalive.co.kr/play/demo"), Some(Platform::Pandatv));
        assert_eq!(detect_platform("https://example.com/123"), None);
        assert_eq!(detect_platform(""), None);
    }
}
