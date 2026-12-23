//! Minimal loopback HTTP-CONNECT bridge backed by an upstream SOCKS5 proxy.
//!
//! FFmpeg's HTTP input understands `-http_proxy` (an HTTP CONNECT proxy) but not SOCKS5.
//! When the user explicitly enables proxying of selected platforms' media streams, each capture
//! gets its own loopback-only bridge: FFmpeg connects to `127.0.0.1:<random>`, while every
//! CONNECT tunnel (and plain absolute-URI HTTP request) is relayed through the saved SOCKS5
//! upstream, including optional username/password authentication and remote DNS resolution.
//!
//! The bridge binds only to loopback, lives only for one capture, and never logs proxy
//! credentials. Errors intentionally omit URLs/userinfo.

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

#[derive(Clone)]
struct SocksConfig {
    host: String,
    port: u16,
    username: Option<String>,
    password: Option<String>,
}

pub struct SocksBridge {
    port: u16,
    task: JoinHandle<()>,
}

impl SocksBridge {
    pub async fn start(proxy_url: &str) -> Result<Self, String> {
        let cfg = parse_socks_url(proxy_url)?;
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| format!("本地拉流代理桥监听失败：{e}"))?;
        let addr = listener.local_addr().map_err(|e| format!("本地拉流代理桥地址读取失败：{e}"))?;
        let task = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((client, _)) => {
                        let cfg = cfg.clone();
                        tokio::spawn(async move {
                            let _ = handle_client(client, cfg).await;
                        });
                    }
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        });
        Ok(Self { port: addr.port(), task })
    }

    pub fn http_proxy_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

impl Drop for SocksBridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn parse_socks_url(raw: &str) -> Result<SocksConfig, String> {
    let url = url::Url::parse(raw.trim()).map_err(|_| "平台请求代理不是有效的代理 URL".to_string())?;
    let scheme = url.scheme().to_ascii_lowercase();
    if scheme != "socks5" && scheme != "socks5h" {
        return Err("拉流代理桥仅支持 socks5:// 或 socks5h:// 上游代理".into());
    }
    let host = url.host_str().filter(|h| !h.trim().is_empty()).ok_or_else(|| "SOCKS5 代理缺少主机名".to_string())?.trim_matches(['[', ']']).to_string();
    let port = url.port().unwrap_or(1080);
    let username = if url.username().is_empty() { None } else { Some(percent_decode(url.username())) };
    let password = url.password().map(percent_decode);
    Ok(SocksConfig { host, port, username, password })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

async fn read_headers(stream: &mut TcpStream) -> Result<Vec<u8>, ()> {
    let mut buf: Vec<u8> = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    loop {
        let n = tokio::time::timeout(Duration::from_secs(15), stream.read(&mut tmp))
            .await
            .map_err(|_| ())?
            .map_err(|_| ())?;
        if n == 0 {
            return Err(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if find_header_end(&buf).is_some() {
            return Ok(buf);
        }
        if buf.len() > 32768 {
            return Err(());
        }
    }
}

fn parse_authority(authority: &str, default_port: u16) -> Result<(String, u16), ()> {
    let authority = authority.trim();
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']').ok_or(())?;
        let port = tail.strip_prefix(':').and_then(|p| p.parse::<u16>().ok()).unwrap_or(default_port);
        return Ok((host.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => {
            let port = port.parse::<u16>().map_err(|_| ())?;
            Ok((host.to_string(), port))
        }
        _ if !authority.is_empty() => Ok((authority.to_string(), default_port)),
        _ => Err(()),
    }
}

async fn connect_socks(cfg: &SocksConfig, host: &str, port: u16) -> Result<TcpStream, ()> {
    let mut s = tokio::time::timeout(Duration::from_secs(18), TcpStream::connect((cfg.host.as_str(), cfg.port)))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    let with_auth = cfg.username.is_some() || cfg.password.is_some();
    let greeting: &[u8] = if with_auth { &[0x05, 0x02, 0x00, 0x02] } else { &[0x05, 0x01, 0x00] };
    s.write_all(greeting).await.map_err(|_| ())?;
    let mut resp = [0u8; 2];
    tokio::time::timeout(Duration::from_secs(12), s.read_exact(&mut resp)).await.map_err(|_| ())?.map_err(|_| ())?;
    if resp[0] != 0x05 {
        return Err(());
    }
    match resp[1] {
        0x00 => {}
        0x02 if with_auth => {
            let user = cfg.username.as_deref().unwrap_or("").as_bytes();
            let pass = cfg.password.as_deref().unwrap_or("").as_bytes();
            if user.len() > 255 || pass.len() > 255 {
                return Err(());
            }
            let mut auth = Vec::with_capacity(3 + user.len() + pass.len());
            auth.extend([0x01, user.len() as u8]);
            auth.extend_from_slice(user);
            auth.push(pass.len() as u8);
            auth.extend_from_slice(pass);
            s.write_all(&auth).await.map_err(|_| ())?;
            let mut ar = [0u8; 2];
            tokio::time::timeout(Duration::from_secs(12), s.read_exact(&mut ar)).await.map_err(|_| ())?.map_err(|_| ())?;
            if ar[0] != 0x01 || ar[1] != 0x00 {
                return Err(());
            }
        }
        _ => return Err(()),
    }
    let host_bytes = host.as_bytes();
    if host_bytes.is_empty() || host_bytes.len() > 255 {
        return Err(());
    }
    let mut req = Vec::with_capacity(7 + host_bytes.len());
    req.extend([0x05, 0x01, 0x00, 0x03, host_bytes.len() as u8]);
    req.extend_from_slice(host_bytes);
    req.extend_from_slice(&port.to_be_bytes());
    s.write_all(&req).await.map_err(|_| ())?;
    let mut head = [0u8; 4];
    tokio::time::timeout(Duration::from_secs(20), s.read_exact(&mut head)).await.map_err(|_| ())?.map_err(|_| ())?;
    if head[0] != 0x05 || head[1] != 0x00 {
        return Err(());
    }
    let addr_len = match head[3] {
        0x01 => 4,
        0x04 => 16,
        0x03 => {
            let mut len = [0u8; 1];
            s.read_exact(&mut len).await.map_err(|_| ())?;
            len[0] as usize
        }
        _ => return Err(()),
    };
    let mut rest = vec![0u8; addr_len + 2];
    s.read_exact(&mut rest).await.map_err(|_| ())?;
    Ok(s)
}

async fn send_bad_gateway(client: &mut TcpStream, connect: bool) {
    let msg = if connect {
        "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    } else {
        "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    };
    let _ = client.write_all(msg.as_bytes()).await;
    let _ = client.shutdown().await;
}

async fn handle_client(mut client: TcpStream, cfg: SocksConfig) -> Result<(), ()> {
    let _ = client.set_nodelay(true);
    let raw = read_headers(&mut client).await?;
    let head_end = find_header_end(&raw).ok_or(())?;
    let extra = raw[head_end..].to_vec();
    let head = String::from_utf8_lossy(&raw[..head_end]);
    let first_line = head.lines().next().ok_or(())?;
    let mut parts = first_line.split_whitespace();
    let method = parts.next().ok_or(())?;
    let target = parts.next().ok_or(())?;
    let version = parts.next().unwrap_or("HTTP/1.1");
    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = parse_authority(target, 443)?;
        let Ok(mut upstream) = connect_socks(&cfg, &host, port).await else {
            send_bad_gateway(&mut client, true).await;
            return Err(());
        };
        if client
            .write_all(b"HTTP/1.1 200 Connection Established\r\nProxy-Agent: liverecsync-socks-bridge\r\n\r\n")
            .await
            .is_err()
        {
            return Err(());
        }
        if !extra.is_empty() {
            let _ = upstream.write_all(&extra).await;
        }
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        return Ok(());
    }

    // Plain HTTP through an HTTP proxy uses absolute-form request targets. Rewrite to origin-form
    // and tunnel it over the SOCKS5 upstream; HTTPS always arrives through CONNECT above.
    let parsed = url::Url::parse(target).map_err(|_| ())?;
    if parsed.scheme() != "http" {
        send_bad_gateway(&mut client, false).await;
        return Err(());
    }
    let host = parsed.host_str().ok_or(())?.trim_matches(['[', ']']).to_string();
    let port = parsed.port().unwrap_or(80);
    let Ok(mut upstream) = connect_socks(&cfg, &host, port).await else {
        send_bad_gateway(&mut client, false).await;
        return Err(());
    };
    let mut path = parsed.path().to_string();
    if path.is_empty() {
        path.push('/');
    }
    if let Some(q) = parsed.query() {
        path.push('?');
        path.push_str(q);
    }
    let rest_headers = head.split_once("\r\n").map(|(_, rest)| rest).unwrap_or("");
    let new_head = format!("{method} {path} {version}\r\n{rest_headers}");
    if upstream.write_all(new_head.as_bytes()).await.is_err() {
        return Err(());
    }
    if !extra.is_empty() {
        let _ = upstream.write_all(&extra).await;
    }
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_socks_urls_and_credentials_without_exposing_them() {
        let c = parse_socks_url("socks5://demo%40user:p%40ss@127.0.0.1:1080").unwrap();
        assert_eq!(c.host, "127.0.0.1");
        assert_eq!(c.port, 1080);
        assert_eq!(c.username.as_deref(), Some("demo@user"));
        assert_eq!(c.password.as_deref(), Some("p@ss"));
        let plain = parse_socks_url("socks5h://proxy.example:7891").unwrap();
        assert!(plain.username.is_none());
        assert!(parse_socks_url("http://proxy.example:7891").is_err());
    }

    #[test]
    fn parses_connect_authority_ipv4_hostname_and_ipv6() {
        assert_eq!(parse_authority("example.com:443", 443).unwrap(), ("example.com".into(), 443));
        assert_eq!(parse_authority("[2001:db8::1]:8443", 443).unwrap(), ("2001:db8::1".into(), 8443));
        assert_eq!(parse_authority("example.com", 80).unwrap(), ("example.com".into(), 80));
        assert!(parse_authority("", 80).is_err());
    }
}
