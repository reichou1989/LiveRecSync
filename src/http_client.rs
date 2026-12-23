//! Shared long-lived HTTP clients to avoid per-request connection/TLS setup.

use std::time::Duration;

#[derive(Clone)]
pub struct HttpClients {
    pub fast: reqwest::Client,
    pub normal: reqwest::Client,
    pub long: reqwest::Client,
}

impl HttpClients {
    pub fn build(proxy_url: Option<&str>) -> Result<Self, String> {
        let mut fast = reqwest::Client::builder().timeout(Duration::from_secs(12)).user_agent("liverecsync/1");
        let mut normal = reqwest::Client::builder().timeout(Duration::from_secs(30)).user_agent("liverecsync/1");
        let mut long = reqwest::Client::builder().timeout(Duration::from_secs(180)).user_agent("liverecsync/1");
        if let Some(raw) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
            let proxy = reqwest::Proxy::all(raw).map_err(|e| format!("代理地址无效：{e}"))?;
            fast = fast.proxy(proxy.clone());
            normal = normal.proxy(proxy.clone());
            long = long.proxy(proxy);
        }
        Ok(Self {
            fast: fast.build().map_err(|e| format!("初始化 HTTP 客户端失败：{e}"))?,
            normal: normal.build().map_err(|e| format!("初始化 HTTP 客户端失败：{e}"))?,
            long: long.build().map_err(|e| format!("初始化 HTTP 客户端失败：{e}"))?,
        })
    }
}
