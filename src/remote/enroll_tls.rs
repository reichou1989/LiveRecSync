//! Minimal TLS HTTP exchange for one-time on-site enrollment.
//!
//! The Agent serves its temporary pairing endpoint over HTTPS with an ephemeral
//! self-signed certificate. The certificate's SHA-256 fingerprint is printed by
//! the Agent and verified here before any credential is sent.

use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{
    self, DigitallySignedStruct, Error as TlsError, SignatureScheme,
};
use tokio_rustls::TlsConnector;

#[derive(Debug)]
struct FingerprintVerifier {
    expected: [u8; 32],
}

impl ServerCertVerifier for FingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let actual = Sha256::digest(end_entity.as_ref());
        if actual.as_slice() == self.expected.as_slice() {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::General("配对证书指纹不一致".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn parse_fingerprint(raw: &str) -> Result<[u8; 32], String> {
    let clean: String = raw
        .trim()
        .chars()
        .filter(|c| *c != ':' && !c.is_whitespace())
        .collect();
    if clean.len() != 64 || !clean.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("配对证书指纹应为 64 位十六进制字符串".into());
    }
    let bytes = hex::decode(clean).map_err(|_| "配对证书指纹格式无效".to_string())?;
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

pub async fn post_json(
    host: &str,
    port: u16,
    fingerprint: &str,
    payload: &serde_json::Value,
) -> Result<(u16, String), String> {
    let expected = parse_fingerprint(fingerprint)?;
    let body = serde_json::to_vec(payload).map_err(|e| e.to_string())?;
    let host_owned = host.trim().to_string();
    let result = tokio::time::timeout(
        Duration::from_secs(15),
        post_json_inner(&host_owned, port, expected, &body),
    )
    .await
    .map_err(|_| "连接远程主机临时配对服务超时".to_string())?;
    result
}

async fn post_json_inner(
    host: &str,
    port: u16,
    expected: [u8; 32],
    body: &[u8],
) -> Result<(u16, String), String> {
    let provider = rustls::crypto::ring::default_provider();
    let _ = provider.clone().install_default();
    let verifier = Arc::new(FingerprintVerifier { expected });
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("初始化配对 TLS 失败：{e}"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    let tcp = TcpStream::connect((host, port))
        .await
        .map_err(|e| format!("无法建立 TCP 连接：{e}"))?;
    let server_name = ServerName::try_from(host.to_string())
        .map_err(|_| format!("公网地址无法作为 TLS 主机名：{host}"))?;
    let mut tls = TlsConnector::from(Arc::new(config))
        .connect(server_name, tcp)
        .await
        .map_err(|e| format!("TLS 握手或证书指纹校验失败：{e}"))?;
    let head = format!(
        "POST /v1/enroll HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    tls.write_all(head.as_bytes())
        .await
        .map_err(|e| format!("发送配对请求失败：{e}"))?;
    tls.write_all(body)
        .await
        .map_err(|e| format!("发送配对内容失败：{e}"))?;
    let mut raw = Vec::new();
    tls.read_to_end(&mut raw)
        .await
        .map_err(|e| format!("读取配对响应失败：{e}"))?;
    let text = String::from_utf8_lossy(&raw);
    let (headers, resp_body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| "配对服务返回了无效响应".to_string())?;
    let status = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| "配对服务响应状态码无效".to_string())?;
    Ok((status, resp_body.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn spawn_test_server() -> (u16, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let provider = rustls::crypto::ring::default_provider();
        let _ = provider.clone().install_default();
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new());
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "enroll-test");
        let key = rcgen::KeyPair::generate(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        params.key_pair = Some(key);
        let cert = rcgen::Certificate::from_params(params).unwrap();
        let cert_der_bytes = cert.serialize_der().unwrap();
        let key_der_bytes = cert.serialize_private_key_der();
        let fingerprint = hex::encode(Sha256::digest(&cert_der_bytes));
        let tls_cfg = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(cert_der_bytes)],
                tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer::from(key_der_bytes).into(),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls_cfg));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((tcp, _)) = listener.accept().await else { break };
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else { return };
                    let mut buf = vec![0u8; 4096];
                    let _ = tls.read(&mut buf).await;
                    let body = br#"{"ok":true,"message":"paired"}"#;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = tls.write_all(head.as_bytes()).await;
                    let _ = tls.write_all(body).await;
                    let _ = tls.flush().await;
                    let _ = tls.shutdown().await;
                });
            }
        });
        (port, fingerprint)
    }

    #[test]
    fn validates_fingerprint_shape() {
        assert!(parse_fingerprint(&"a".repeat(64)).is_ok());
        assert!(parse_fingerprint(&"AA:".repeat(32)).is_ok());
        assert!(parse_fingerprint("abc").is_err());
        assert!(parse_fingerprint(&"z".repeat(64)).is_err());
        assert!(parse_fingerprint(&"GG:".repeat(32)).is_err());
    }

    #[tokio::test]
    async fn pins_exact_certificate_fingerprint() {
        let (port, fp) = spawn_test_server().await;
        let payload = serde_json::json!({"code":"test-code"});
        let (status, body) = post_json("127.0.0.1", port, &fp, &payload).await.unwrap();
        assert_eq!(status, 200);
        assert!(body.contains("paired"));
        let wrong = "00".repeat(32);
        assert!(post_json("127.0.0.1", port, &wrong, &payload).await.is_err());
    }
}
