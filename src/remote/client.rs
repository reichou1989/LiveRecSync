//! Agent API client used by the local controller over a loopback Hysteria forward.

use std::path::Path;
use std::time::Duration;

use reqwest::StatusCode;
use serde::de::DeserializeOwned;
use tokio::io::AsyncWriteExt;

use super::protocol::{
    AgentConfigAck, AgentConfigApply, AgentHealth, AgentSimpleResponse, AgentTaskCreated,
    AgentStaleFilesView, AgentTaskView, AgentTasksView, CreateTaskRequest, TASK_ID_HEADER,
};

#[derive(Clone, Debug)]
pub struct AgentClient {
    base: String,
    token: String,
    http: reqwest::Client,
}

#[derive(Clone, Debug)]
pub struct AgentCallError {
    pub status: Option<u16>,
    pub code: String,
    pub message: String,
}

impl AgentCallError {
    pub fn is_timeout(&self) -> bool {
        self.status.is_none()
    }
}

impl std::fmt::Display for AgentCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl AgentClient {
    /// Generic, token-authenticated transport for controller-side Agent panel proxy.
    /// Callers must allowlist the upstream path before calling.
    pub async fn ui_request(
        &self,
        method: reqwest::Method,
        path_and_query: &str,
        body: Option<Vec<u8>>,
    ) -> Result<(StatusCode, reqwest::header::HeaderMap, Vec<u8>), AgentCallError> {
        self.ui_request_timeout(method, path_and_query, body, 35).await
    }

    pub async fn ui_request_long(&self, method: reqwest::Method, path_and_query: &str, body: Option<Vec<u8>>, secs: u64) -> Result<(StatusCode, reqwest::header::HeaderMap, Vec<u8>), AgentCallError> {
        self.ui_request_timeout(method, path_and_query, body, secs.max(10)).await
    }

    /// Stream a successful Agent panel response directly into `dest` instead
    /// of buffering a potentially large archive in memory. Error responses are
    /// still parsed as the Agent's normal JSON error body.
    pub async fn ui_download_to_file(
        &self,
        method: reqwest::Method,
        path_and_query: &str,
        body: Option<Vec<u8>>,
        secs: u64,
        dest: &Path,
    ) -> Result<(u16, reqwest::header::HeaderMap, u64), AgentCallError> {
        let mut req = self.req(method, path_and_query).timeout(Duration::from_secs(secs.max(10)));
        if body.is_some() {
            req = req.header(reqwest::header::CONTENT_TYPE, "application/json");
        }
        if let Some(bytes) = body {
            req = req.body(bytes);
        }
        let mut resp = req.send().await.map_err(|e| AgentCallError {
            status: None,
            code: if e.is_timeout() { "timeout".into() } else { "transport".into() },
            message: format!("连接远程 Agent 保存日志失败：{e}"),
        })?;
        let status = resp.status();
        let headers = resp.headers().clone();
        if status != StatusCode::OK {
            let bytes = resp.bytes().await.unwrap_or_default();
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
            return Err(AgentCallError {
                status: Some(status.as_u16()),
                code: v.get("code").and_then(|x| x.as_str()).unwrap_or("agent_error").to_string(),
                message: v.get("error").and_then(|x| x.as_str()).map(str::to_string)
                    .unwrap_or_else(|| format!("Agent 返回 HTTP {}", status.as_u16())),
            });
        }
        let mut file = tokio::fs::File::create(dest).await.map_err(|e| AgentCallError {
            status: Some(status.as_u16()), code: "io".into(), message: format!("创建日志归档临时文件失败：{e}"),
        })?;
        let mut total = 0u64;
        loop {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    file.write_all(&chunk).await.map_err(|e| AgentCallError {
                        status: Some(status.as_u16()), code: "io".into(), message: format!("写入日志归档失败：{e}"),
                    })?;
                    total = total.saturating_add(chunk.len() as u64);
                }
                Ok(None) => break,
                Err(e) => return Err(AgentCallError {
                    status: None,
                    code: if e.is_timeout() { "timeout".into() } else { "transport".into() },
                    message: format!("读取远程日志归档中断：{e}"),
                }),
            }
        }
        file.flush().await.map_err(|e| AgentCallError {
            status: Some(status.as_u16()), code: "io".into(), message: format!("刷新日志归档临时文件失败：{e}"),
        })?;
        Ok((status.as_u16(), headers, total))
    }

    async fn ui_request_timeout(&self, method: reqwest::Method, path_and_query: &str, body: Option<Vec<u8>>, secs: u64) -> Result<(StatusCode, reqwest::header::HeaderMap, Vec<u8>), AgentCallError> {
        let mut req = self.req(method.clone(), path_and_query).timeout(Duration::from_secs(secs));
        if body.is_some() {
            req = req.header(reqwest::header::CONTENT_TYPE, "application/json");
        }
        if let Some(bytes) = body {
            req = req.body(bytes);
        }
        let resp = req.send().await.map_err(|e| AgentCallError {
            status: None,
            code: if e.is_timeout() { "timeout".into() } else { "transport".into() },
            message: format!("连接远程 Agent 面板失败：{e}"),
        })?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp.bytes().await.map_err(|e| AgentCallError {
            status: None, code: "transport".into(), message: format!("读取 Agent 面板响应失败：{e}"),
        })?.to_vec();
        let _ = method;
        Ok((status, headers, bytes))
    }

    pub fn new(local_port: u16, token: &str) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .pool_idle_timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| format!("创建 Agent HTTP 客户端失败：{e}"))?;
        Ok(Self {
            base: format!("http://127.0.0.1:{local_port}"),
            token: token.to_string(),
            http,
        })
    }

    fn req(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}{}", self.base, path))
            .header(TASK_ID_HEADER, &self.token)
    }

    async fn parse_json<T: DeserializeOwned>(resp: reqwest::Response) -> Result<T, AgentCallError> {
        let status = resp.status();
        let bytes = resp.bytes().await.map_err(|e| AgentCallError {
            status: None,
            code: "transport".into(),
            message: format!("读取 Agent 响应失败：{e}"),
        })?;
        if status.is_success() {
            serde_json::from_slice(&bytes).map_err(|e| AgentCallError {
                status: Some(status.as_u16()),
                code: "bad_json".into(),
                message: format!("Agent 响应解析失败：{e}"),
            })
        } else {
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
            Err(AgentCallError {
                status: Some(status.as_u16()),
                code: v.get("code").and_then(|x| x.as_str()).unwrap_or("agent_error").to_string(),
                message: v
                    .get("error")
                    .and_then(|x| x.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("Agent 返回 HTTP {}", status.as_u16())),
            })
        }
    }

    async fn send_json<T: DeserializeOwned>(req: reqwest::RequestBuilder, timeout: Duration) -> Result<T, AgentCallError> {
        let resp = req.timeout(timeout).send().await.map_err(|e| AgentCallError {
            status: None,
            code: if e.is_timeout() { "timeout".into() } else { "transport".into() },
            message: if e.is_timeout() {
                "连接远程 Agent 超时".into()
            } else {
                format!("连接远程 Agent 失败：{e}")
            },
        })?;
        Self::parse_json(resp).await
    }

    pub async fn health(&self) -> Result<AgentHealth, AgentCallError> {
        Self::send_json(self.req(reqwest::Method::GET, "/v1/health"), Duration::from_secs(6)).await
    }

    /// Lightweight read-only Agent self-check (Agent 1.3.0+). Older Agents
    /// return 404/405 and callers degrade to the basic health checks.
    pub async fn self_check(&self) -> Result<crate::remote::protocol::AgentSelfCheckReport, AgentCallError> {
        Self::send_json(self.req(reqwest::Method::GET, "/v1/self-check"), Duration::from_secs(5)).await
    }

    pub async fn create_task(&self, body: &CreateTaskRequest) -> Result<AgentTaskCreated, AgentCallError> {
        Self::send_json(
            self.req(reqwest::Method::POST, "/v1/tasks").json(body),
            Duration::from_secs(12),
        )
        .await
    }

    pub async fn task(&self, task_id: &str) -> Result<AgentTaskView, AgentCallError> {
        Self::send_json(
            self.req(reqwest::Method::GET, &format!("/v1/tasks/{task_id}")),
            Duration::from_secs(8),
        )
        .await
    }

    pub async fn list_tasks(&self) -> Result<AgentTasksView, AgentCallError> {
        Self::send_json(self.req(reqwest::Method::GET, "/v1/tasks"), Duration::from_secs(8)).await
    }

    pub async fn stop_task(&self, task_id: &str, reason: &str) -> Result<AgentSimpleResponse, AgentCallError> {
        Self::send_json(
            self.req(reqwest::Method::POST, &format!("/v1/tasks/{task_id}/stop"))
                .json(&serde_json::json!({"reason": reason})),
            Duration::from_secs(8),
        )
        .await
    }

    pub async fn ack_segment(&self, task_id: &str, seq: u32) -> Result<AgentSimpleResponse, AgentCallError> {
        Self::send_json(
            self.req(reqwest::Method::POST, &format!("/v1/tasks/{task_id}/segments/{seq}/ack")),
            Duration::from_secs(8),
        )
        .await
    }

    /// Probe segment availability/downloadability with a 1-byte Range request without
    /// materialising the file. Returns the HTTP status (206 = readable, 410 = already acked and
    /// deleted, 404 = missing).
    pub async fn probe_segment(&self, task_id: &str, seq: u32) -> Result<u16, AgentCallError> {
        let resp = self
            .req(
                reqwest::Method::GET,
                &format!("/v1/tasks/{task_id}/segments/{seq}"),
            )
            .header(reqwest::header::RANGE, "bytes=0-0")
            .timeout(Duration::from_secs(6))
            .send()
            .await
            .map_err(|e| AgentCallError {
                status: None,
                code: if e.is_timeout() { "timeout".into() } else { "transport".into() },
                message: format!("探测分段下载失败：{e}"),
            })?;
        let status = resp.status().as_u16();
        if status == 206 || status == 200 || status == 404 || status == 410 {
            return Ok(status);
        }
        let code = resp.status();
        let body = resp.bytes().await.unwrap_or_default();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        Err(AgentCallError {
            status: Some(code.as_u16()),
            code: v.get("code").and_then(|x| x.as_str()).unwrap_or("probe_failed").to_string(),
            message: v
                .get("error")
                .and_then(|x| x.as_str())
                .unwrap_or("探测分段下载失败")
                .to_string(),
        })
    }

    /// Download a segment into `part_path`, resuming with Range when a partial file already exists.
    /// Returns the number of bytes appended in this call.
    pub async fn download_segment(
        &self,
        task_id: &str,
        seq: u32,
        part_path: &Path,
    ) -> Result<u64, AgentCallError> {
        let existing = tokio::fs::metadata(part_path).await.map(|m| m.len()).unwrap_or(0);
        let mut req = self.req(
            reqwest::Method::GET,
            &format!("/v1/tasks/{task_id}/segments/{seq}"),
        );
        if existing > 0 {
            req = req.header(reqwest::header::RANGE, format!("bytes={existing}-"));
        }
        // Bound connection response and each idle gap between body chunks, not the
        // total transfer time. A slow but steadily progressing multi-hundred-MB
        // segment may run for minutes; a genuinely stalled link fails quickly and
        // resumes from the bytes already written via Range on the next attempt.
        let resp = tokio::time::timeout(Duration::from_secs(30), req.send()).await.map_err(|_| AgentCallError {
            status: None,
            code: "timeout".into(),
            message: "下载分段失败：等待 Agent 响应超时".into(),
        })?.map_err(|e| AgentCallError {
            status: None,
            code: if e.is_timeout() { "timeout".into() } else { "transport".into() },
            message: format!("下载分段失败：{e}"),
        })?;
        let status = resp.status();
        if !(status.is_success() || status == StatusCode::PARTIAL_CONTENT) {
            let bytes = resp.bytes().await.unwrap_or_default();
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
            return Err(AgentCallError {
                status: Some(status.as_u16()),
                code: v.get("code").and_then(|x| x.as_str()).unwrap_or("download_error").to_string(),
                message: v
                    .get("error")
                    .and_then(|x| x.as_str())
                    .unwrap_or("下载分段失败")
                    .to_string(),
            });
        }
        if let Some(parent) = part_path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| AgentCallError {
                status: None,
                code: "io".into(),
                message: format!("创建下载目录失败：{e}"),
            })?;
        }
        // Validate resume semantics before touching the local file. A stale/incorrect
        // Content-Range must never be appended at the wrong offset.
        let content_length = resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());
        let expected_final: Option<u64>;
        let append = if status == StatusCode::PARTIAL_CONTENT {
            let raw_range = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let parsed = raw_range
                .trim()
                .strip_prefix("bytes ")
                .and_then(|rest| rest.split_once('/'))
                .and_then(|(span, total)| {
                    let (start, end) = span.split_once('-')?;
                    Some((start.trim().parse::<u64>().ok()?, end.trim().parse::<u64>().ok()?, total.trim().parse::<u64>().ok()?))
                });
            let Some((start, end, total)) = parsed else {
                return Err(AgentCallError {
                    status: Some(status.as_u16()),
                    code: "bad_range".into(),
                    message: format!("续传响应范围无效（Content-Range: {raw_range}）"),
                });
            };
            if start != existing || end < start || total <= end || end >= total {
                return Err(AgentCallError {
                    status: Some(status.as_u16()),
                    code: "bad_range".into(),
                    message: format!("续传起点不一致：本地已有 {existing} 字节，远端返回 {raw_range}"),
                });
            }
            let span_len = end - start + 1;
            if let Some(len) = content_length {
                if len != span_len {
                    return Err(AgentCallError {
                        status: Some(status.as_u16()),
                        code: "bad_range".into(),
                        message: format!("续传响应长度不一致：Content-Length {len}，Content-Range {raw_range}"),
                    });
                }
            }
            expected_final = Some(total);
            existing > 0
        } else {
            expected_final = content_length;
            false
        };
        let mut file = if append {
            tokio::fs::OpenOptions::new().append(true).open(part_path).await
        } else {
            tokio::fs::File::create(part_path).await
        }
        .map_err(|e| AgentCallError {
            status: None,
            code: "io".into(),
            message: format!("打开分段临时文件失败：{e}"),
        })?;
        let mut resp = resp;
        let mut written = 0u64;
        loop {
            let next = tokio::time::timeout(Duration::from_secs(45), resp.chunk()).await.map_err(|_| AgentCallError {
                status: None,
                code: "timeout".into(),
                message: "读取分段数据流超时：45 秒未收到新数据".into(),
            })?;
            let Some(chunk) = next.map_err(|e| AgentCallError {
                status: None,
                code: "transport".into(),
                message: format!("读取分段数据流失败：{e}"),
            })? else {
                break;
            };
            file.write_all(&chunk).await.map_err(|e| AgentCallError {
                status: None,
                code: "io".into(),
                message: format!("写入分段临时文件失败：{e}"),
            })?;
            written += chunk.len() as u64;
        }
        file.flush().await.ok();
        file.sync_all().await.ok();
        if let Some(total) = expected_final {
            let got = tokio::fs::metadata(part_path).await.map(|m| m.len()).unwrap_or(0);
            if got != total {
                return Err(AgentCallError {
                    status: Some(status.as_u16()),
                    code: "incomplete".into(),
                    message: format!("下载未完整结束：本地 {got} 字节，远端声明总长 {total} 字节"),
                });
            }
        }
        Ok(written)
    }

    pub async fn apply_config(&self, body: &AgentConfigApply) -> Result<AgentSimpleResponse, AgentCallError> {
        Self::send_json(
            self.req(reqwest::Method::POST, "/v1/config/apply").json(body),
            Duration::from_secs(12),
        )
        .await
    }

    pub async fn commit_config(&self, revision: u64) -> Result<AgentConfigAck, AgentCallError> {
        Self::send_json(
            self.req(reqwest::Method::POST, "/v1/config/commit")
                .json(&serde_json::json!({"revision": revision})),
            Duration::from_secs(8),
        )
        .await
    }

    pub async fn rollback_config(&self, revision: u64) -> Result<AgentSimpleResponse, AgentCallError> {
        Self::send_json(
            self.req(reqwest::Method::POST, "/v1/config/rollback")
                .json(&serde_json::json!({"revision": revision})),
            Duration::from_secs(8),
        )
        .await
    }

    pub async fn restart_agent(&self) -> Result<AgentSimpleResponse, AgentCallError> {
        Self::send_json(
            self.req(reqwest::Method::POST, "/v1/service/restart-agent"),
            Duration::from_secs(8),
        )
        .await
    }

    pub async fn stale_files(&self) -> Result<AgentStaleFilesView, AgentCallError> {
        Self::send_json(self.req(reqwest::Method::GET, "/v1/stale-files"), Duration::from_secs(10)).await
    }

    pub async fn destroy_task(&self, task_id: &str) -> Result<AgentSimpleResponse, AgentCallError> {
        Self::send_json(
            self.req(reqwest::Method::POST, &format!("/v1/tasks/{task_id}/destroy")),
            Duration::from_secs(15),
        )
        .await
    }

    pub async fn report_quarantine(
        &self, task_id: &str, seq: u32, reason: &str, message: &str,
        attempts: u32, integrity_failures: u32, no_progress_failures: u32,
    ) -> Result<serde_json::Value, AgentCallError> {
        let body = serde_json::json!({"reason": reason, "message": message, "attempts": attempts,
            "integrity_failures": integrity_failures, "no_progress_failures": no_progress_failures});
        Self::send_json(self.req(reqwest::Method::POST, &format!("/v1/tasks/{task_id}/segments/{seq}/quarantine")).json(&body), Duration::from_secs(8)).await
    }

    pub async fn destroy_quarantined_segment(&self, task_id: &str, seq: u32, reason: &str) -> Result<serde_json::Value, AgentCallError> {
        let body = serde_json::json!({"reason": reason});
        Self::send_json(self.req(reqwest::Method::POST, &format!("/v1/tasks/{task_id}/segments/{seq}/quarantine/destroy")).json(&body), Duration::from_secs(10)).await
    }

    pub async fn upload_upgrade(&self, bundle: Vec<u8>) -> Result<AgentSimpleResponse, AgentCallError> {
        let resp = self
            .req(reqwest::Method::POST, "/v1/upgrade")
            .header(reqwest::header::CONTENT_TYPE, "application/gzip")
            .body(bundle)
            .timeout(Duration::from_secs(240))
            .send()
            .await
            .map_err(|e| AgentCallError {
                status: None,
                code: if e.is_timeout() { "timeout".into() } else { "transport".into() },
                message: format!("上传升级包失败：{e}"),
            })?;
        Self::parse_json(resp).await
    }

    pub async fn update_components(&self, components: Vec<String>) -> Result<AgentSimpleResponse, AgentCallError> {
        let body = serde_json::json!({ "components": components });
        let resp = self
            .req(reqwest::Method::POST, "/v1/components/update")
            .json(&body)
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| AgentCallError {
                status: None,
                code: if e.is_timeout() { "timeout".into() } else { "transport".into() },
                message: format!("请求 Agent 更新组件失败：{e}"),
            })?;
        Self::parse_json(resp).await
    }

    pub async fn component_update_status(&self) -> Result<crate::remote::protocol::AgentComponentUpdateStatus, AgentCallError> {
        Self::send_json(
            self.req(reqwest::Method::GET, "/v1/components/status"),
            Duration::from_secs(10),
        )
        .await
    }

    pub async fn self_update_agent(&self, url: &str, target_version: &str) -> Result<AgentSimpleResponse, AgentCallError> {
        let body = serde_json::json!({ "url": url, "target_version": target_version });
        let resp = self
            .req(reqwest::Method::POST, "/v1/agent/self-update")
            .json(&body)
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| AgentCallError {
                status: None,
                code: if e.is_timeout() { "timeout".into() } else { "transport".into() },
                message: format!("请求 Agent 自更新失败：{e}"),
            })?;
        Self::parse_json(resp).await
    }
}

#[cfg(test)]
mod download_resume_tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::AsyncReadExt;
    use tokio::net::{TcpListener, TcpStream};

    async fn read_head(stream: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 2048];
        loop {
            let n = stream.read(&mut tmp).await.unwrap_or(0);
            if n == 0 { break; }
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") { break; }
        }
        String::from_utf8_lossy(&buf).to_string()
    }

    async fn scripted_server(responses: Vec<Vec<u8>>) -> (u16, tokio::task::JoinHandle<()>, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_task = seen.clone();
        let handle = tokio::spawn(async move {
            for resp in responses {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let head = read_head(&mut socket).await;
                seen_task.lock().unwrap().push(head);
                let _ = socket.write_all(&resp).await;
                let _ = socket.shutdown().await;
            }
        });
        (port, handle, seen)
    }

    fn part_path(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lr-client-resume-{tag}-{}-{}", std::process::id(), chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("seg.part")
    }

    #[tokio::test]
    async fn wrong_content_range_start_is_rejected_without_touching_part_then_valid_resume_succeeds() {
        let part = part_path("range");
        std::fs::write(&part, b"AAAA").unwrap();
        let wrong = b"HTTP/1.1 206 Partial Content\r\nContent-Length: 4\r\nContent-Range: bytes 5-8/9\r\nConnection: close\r\n\r\nBBBB".to_vec();
        let good = b"HTTP/1.1 206 Partial Content\r\nContent-Length: 4\r\nContent-Range: bytes 4-7/8\r\nConnection: close\r\n\r\nBBBB".to_vec();
        let (port, server, seen) = scripted_server(vec![wrong, good]).await;
        let client = AgentClient::new(port, "test-token").unwrap();
        let err = client.download_segment("task-1", 1, &part).await.unwrap_err();
        assert_eq!(err.code, "bad_range", "wrong start must be rejected before append: {err}");
        assert!(err.message.contains("续传起点不一致"), "{}", err.message);
        assert_eq!(std::fs::read(&part).unwrap(), b"AAAA", "wrong Content-Range must leave existing .part untouched");
        let written = client.download_segment("task-1", 1, &part).await.unwrap();
        assert_eq!(written, 4);
        assert_eq!(std::fs::read(&part).unwrap(), b"AAAABBBB");
        let heads = seen.lock().unwrap();
        assert!(heads[0].to_ascii_lowercase().contains("range: bytes=4-"), "first request resumes from existing length");
        assert!(heads[1].to_ascii_lowercase().contains("range: bytes=4-"), "retry after rejected range resumes from unchanged part");
        server.abort();
        let _ = std::fs::remove_dir_all(part.parent().unwrap());
    }

    #[tokio::test]
    async fn full_200_response_after_partial_overwrites_from_zero() {
        let part = part_path("full");
        std::fs::write(&part, b"OLD").unwrap();
        let full = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nNEWW".to_vec();
        let (port, server, seen) = scripted_server(vec![full]).await;
        let client = AgentClient::new(port, "test-token").unwrap();
        let written = client.download_segment("task-1", 1, &part).await.unwrap();
        assert_eq!(written, 4);
        assert_eq!(std::fs::read(&part).unwrap(), b"NEWW", "200 full response must replace, not append to, the old part");
        assert!(seen.lock().unwrap()[0].to_ascii_lowercase().contains("range: bytes=3-"));
        server.abort();
        let _ = std::fs::remove_dir_all(part.parent().unwrap());
    }

    #[tokio::test]
    async fn truncated_206_keeps_received_bytes_and_next_range_resumes_to_exact_total() {
        let part = part_path("truncated");
        std::fs::write(&part, b"AAAA").unwrap();
        // Declares 4 more bytes but sends only 2 before closing the connection.
        let short = b"HTTP/1.1 206 Partial Content\r\nContent-Length: 4\r\nContent-Range: bytes 4-7/8\r\nConnection: close\r\n\r\nBB".to_vec();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_task = seen.clone();
        let server = tokio::spawn(async move {
            let full = b"AAAABBBB";
            let (mut first, _) = listener.accept().await.unwrap();
            let head = read_head(&mut first).await;
            seen_task.lock().unwrap().push(head);
            let _ = first.write_all(&short).await;
            let _ = first.shutdown().await;
            let (mut second, _) = listener.accept().await.unwrap();
            let head = read_head(&mut second).await;
            let start = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    if !k.eq_ignore_ascii_case("range") { return None; }
                    v.trim().strip_prefix("bytes=")?.strip_suffix('-')?.parse::<usize>().ok()
                })
                .unwrap_or(0);
            let body = &full[start..];
            let resp = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-7/8\r\nConnection: close\r\n\r\n",
                body.len(), start
            );
            seen_task.lock().unwrap().push(head);
            let _ = second.write_all(resp.as_bytes()).await;
            let _ = second.write_all(body).await;
            let _ = second.shutdown().await;
        });
        let client = AgentClient::new(port, "test-token").unwrap();
        let err = client.download_segment("task-1", 1, &part).await.unwrap_err();
        assert!(err.status.is_none(), "truncated body should be a transport error: {err}");
        let kept = std::fs::read(&part).unwrap();
        // Hyper may surface the truncation before or after delivering the two buffered bytes.
        // Either way only already-received bytes may remain, never garbage or a reset file.
        assert!(kept == b"AAAA" || kept == b"AAAABB", "received bytes before the drop must be kept for resume, got {kept:?}");
        let kept_len = kept.len();
        let written = client.download_segment("task-1", 1, &part).await.unwrap();
        assert_eq!(std::fs::read(&part).unwrap(), b"AAAABBBB");
        let second_head = seen.lock().unwrap()[1].to_ascii_lowercase();
        let start = second_head
            .lines()
            .find_map(|l| l.strip_prefix("range: bytes=")?.strip_suffix('-')?.parse::<usize>().ok())
            .expect("retry must send a Range header");
        // The kept length is read from the actual retry offset (file buffering may flush the last
        // two bytes slightly after the first read), and only that suffix may be reported as written.
        assert!(start == kept_len || start == kept_len + 2, "retry must resume from already received bytes, got offset {start} vs kept {kept_len}");
        assert_eq!(written, (8 - start) as u64);
        server.abort();
        let _ = std::fs::remove_dir_all(part.parent().unwrap());
    }
}
