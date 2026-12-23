//! Minimal client for the fnOS Open API over its fixed Unix Socket.
//!
//! Used only for user-authorized recording directories:
//!   * trim.file.getUserAccessibleFolders
//!   * trim.file.checkUserACL
//!   * trim.file.convertPath
//!
//! The bearer token is read from TRIM_API_TOKEN on every call and is never persisted or logged.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

use crate::models::APP_NAME;

pub const DEFAULT_SOCKET: &str = "/var/run/trim_open_gateway_apiscope.socket";

#[derive(Clone, Debug)]
pub struct Acl {
    pub readable: bool,
    pub writable: bool,
    pub deletable: bool,
}

fn socket_path() -> String {
    std::env::var("LIVERECSYNC_OPENAPI_SOCKET")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_SOCKET.to_string())
}

pub fn token_available() -> bool {
    std::env::var("TRIM_API_TOKEN").map(|t| !t.trim().is_empty()).unwrap_or(false)
}

fn app_name() -> String {
    std::env::var("TRIM_APPNAME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| APP_NAME.to_string())
}

/// Low-level call to POST /api/v1/trimapp. `data` is returned when business code is 0.
pub async fn call(req: &str, data: Value) -> Result<Value, String> {
    let token = std::env::var("TRIM_API_TOKEN").map(|t| t.trim().to_string()).unwrap_or_default();
    if token.is_empty() {
        return Err("飞牛开放 API 暂不可用：未取得授权令牌（TRIM_API_TOKEN）。请确认应用版本与系统版本满足要求，并重新启动应用后再试。".into());
    }
    let payload = json!({
        "reqId": uuid::Uuid::new_v4().simple().to_string(),
        "req": req,
        "appName": app_name(),
        "data": data,
    });
    let body = serde_json::to_vec(&payload).map_err(|e| format!("序列化开放 API 请求失败：{e}"))?;
    let head = format!(
        "POST /api/v1/trimapp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let path = socket_path();
    let io = async {
        let mut stream = UnixStream::connect(&path).await.map_err(|e| format!("无法连接飞牛开放 API Socket（{path}）：{e}"))?;
        stream.write_all(head.as_bytes()).await.map_err(|e| format!("发送开放 API 请求失败：{e}"))?;
        stream.write_all(&body).await.map_err(|e| format!("发送开放 API 请求失败：{e}"))?;
        stream.flush().await.map_err(|e| format!("发送开放 API 请求失败：{e}"))?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.map_err(|e| format!("读取开放 API 响应失败：{e}"))?;
        Ok::<Vec<u8>, String>(raw)
    };
    let raw = tokio::time::timeout(Duration::from_secs(8), io)
        .await
        .map_err(|_| "飞牛开放 API 请求超时，请稍后重试".to_string())??;
    let (status, resp_body) = parse_http_response(&raw).map_err(|e| format!("开放 API 响应格式异常：{e}"))?;
    let json: Value = serde_json::from_slice(&resp_body).map_err(|_| {
        if status == 401 {
            "飞牛开放 API 认证失败（令牌无效或已更新），请重新启动应用后再试".to_string()
        } else if status == 403 {
            "飞牛开放 API 无权限（应用可能缺少所需权限声明），请重新安装更新后的应用".to_string()
        } else {
            format!("开放 API 返回非 JSON 响应（HTTP {status}）")
        }
    })?;
    let code = json.get("code").and_then(Value::as_i64).unwrap_or(-1);
    let msg = json.get("msg").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if status == 401 {
        return Err(format!("飞牛开放 API 认证失败（HTTP 401）{}；请重新启动应用以刷新令牌", if msg.is_empty() { String::new() } else { format!("：{msg}") }));
    }
    if status == 403 {
        return Err(format!("飞牛开放 API 无权限（HTTP 403）{}；请确认应用已声明并获授相应 Scope", if msg.is_empty() { String::new() } else { format!("：{msg}") }));
    }
    if status != 200 || code != 0 {
        return Err(format!("飞牛开放 API 调用失败（HTTP {status}，code {code}）{}", if msg.is_empty() { String::new() } else { format!("：{msg}") }));
    }
    Ok(json.get("data").cloned().unwrap_or(Value::Null))
}

fn parse_http_response(raw: &[u8]) -> Result<(u16, Vec<u8>), String> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| "缺少响应头结束标记".to_string())?;
    let header_text = String::from_utf8_lossy(&raw[..split]);
    let mut lines = header_text.split("\r\n");
    let status_line = lines.next().ok_or_else(|| "缺少状态行".to_string())?;
    let status: u16 = status_line.split_whitespace().nth(1).ok_or_else(|| "缺少状态码".to_string())?.parse().map_err(|_| "状态码无效".to_string())?;
    let mut chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }
    let body = &raw[split + 4..];
    let decoded = if chunked { decode_chunked(body)? } else { body.to_vec() };
    Ok((status, decoded))
}

fn decode_chunked(mut body: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let Some(pos) = body.windows(2).position(|w| w == b"\r\n") else { return Err("chunked 响应不完整".into()) };
        let size_line = String::from_utf8_lossy(&body[..pos]);
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16).map_err(|_| "chunked 长度无效".to_string())?;
        body = &body[pos + 2..];
        if size == 0 {
            break;
        }
        if body.len() < size + 2 {
            return Err("chunked 数据截断".into());
        }
        out.extend_from_slice(&body[..size]);
        body = &body[size + 2..];
    }
    Ok(out)
}

fn trim_dir(path: &str) -> String {
    let p = path.trim();
    if p == "/" {
        "/".to_string()
    } else {
        p.trim_end_matches('/').to_string()
    }
}

/// Query only the directories the current user has authorized to this application.
pub async fn get_user_accessible_folders(uid: u64) -> Result<Vec<String>, String> {
    let data = call("trim.file.getUserAccessibleFolders", json!({ "uid": uid })).await?;
    let paths = data.get("paths").and_then(Value::as_array).cloned().unwrap_or_default();
    Ok(paths.into_iter().filter_map(|v| v.as_str().map(|s| trim_dir(s)).filter(|s| !s.is_empty())).collect())
}

pub async fn check_user_acl(uid: u64, path: &str) -> Result<Acl, String> {
    let data = call("trim.file.checkUserACL", json!({ "uid": uid, "path": [path] })).await?;
    let first = match &data {
        Value::Array(arr) => arr.first().cloned().unwrap_or(Value::Null),
        Value::Object(_) => data.clone(),
        _ => Value::Null,
    };
    if first.is_null() {
        return Err("飞牛 ACL 接口没有返回权限结果".into());
    }
    Ok(Acl {
        readable: first.get("readable").and_then(Value::as_bool).unwrap_or(false),
        writable: first.get("writable").and_then(Value::as_bool).unwrap_or(false),
        deletable: first.get("deletable").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// Convert internal /vol paths to friendly display paths. Best-effort; errors are returned to caller.
pub async fn convert_paths(paths: &[String], language: &str) -> Result<BTreeMap<String, String>, String> {
    if paths.is_empty() {
        return Ok(BTreeMap::new());
    }
    let data = call("trim.file.convertPath", json!({ "path": paths, "language": language })).await?;
    if data.get("status").and_then(Value::as_i64).unwrap_or(1) != 0 {
        return Err("路径转换接口返回失败状态".into());
    }
    let mut out = BTreeMap::new();
    if let Some(arr) = data.get("result").and_then(Value::as_array) {
        for item in arr {
            if let (Some(p), Some(s)) = (item.get("path").and_then(Value::as_str), item.get("semanticPath").and_then(Value::as_str)) {
                out.insert(trim_dir(p), s.to_string());
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_content_length_response() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\n\r\n{\"code\":0,\"x\":1}";
        let (status, body) = parse_http_response(raw).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"{\"code\":0,\"x\":1}");
    }

    #[test]
    fn decodes_chunked_response() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        let (status, body) = parse_http_response(raw).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"hello world");
    }

    #[test]
    fn trims_trailing_slashes_but_not_root() {
        assert_eq!(trim_dir("/vol1/1000/recordings-demo/"), "/vol1/1000/recordings-demo");
        assert_eq!(trim_dir("/"), "/");
    }
}
