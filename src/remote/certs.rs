//! Per-host CA and Hysteria server certificates generated with rcgen.

use rcgen::{
    BasicConstraints, Certificate, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, KeyUsagePurpose, SanType, PKCS_ECDSA_P256_SHA256,
};
use std::net::IpAddr;
use sha2::{Digest, Sha256};

use super::models::RemoteHostSecrets;

pub fn generate_host_certs(host_id: &str, public_host: &str) -> Result<RemoteHostSecrets, String> {
    let host = public_host.trim();
    if host.is_empty() {
        return Err("公网地址不能为空".into());
    }

    let mut ca_params = CertificateParams::new(Vec::<String>::new());
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, format!("liverecsync remote CA {}", &host_id[..host_id.len().min(8)]));
    ca_params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let ca_key = KeyPair::generate(&PKCS_ECDSA_P256_SHA256).map_err(|e| format!("生成 CA 私钥失败：{e}"))?;
    ca_params.key_pair = Some(ca_key);
    let ca_cert = Certificate::from_params(ca_params).map_err(|e| format!("生成 CA 证书失败：{e}"))?;

    let mut leaf_params = CertificateParams::new(Vec::<String>::new());
    if let Ok(ip) = host.parse::<IpAddr>() {
        leaf_params.subject_alt_names.push(SanType::IpAddress(ip));
    } else {
        leaf_params
            .subject_alt_names
            .push(SanType::DnsName(host.to_string()));
    }
    leaf_params.distinguished_name.push(DnType::CommonName, host);
    leaf_params.is_ca = IsCa::NoCa;
    leaf_params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let leaf_key =
        KeyPair::generate(&PKCS_ECDSA_P256_SHA256).map_err(|e| format!("生成服务端私钥失败：{e}"))?;
    leaf_params.key_pair = Some(leaf_key);
    let leaf_cert = Certificate::from_params(leaf_params)
        .map_err(|e| format!("生成服务端证书请求失败：{e}"))?;

    Ok(RemoteHostSecrets {
        agent_token: random_secret_hex(32),
        hysteria_auth: random_secret_hex(24),
        salamander_password: random_secret_hex(24),
        ca_cert_pem: format!(
            "{}\n",
            ca_cert
                .serialize_pem()
                .map_err(|e| format!("导出 CA 证书失败：{e}"))?
                .trim()
        ),
        ca_key_pem: ca_cert.serialize_private_key_pem(),
        server_cert_pem: leaf_cert
            .serialize_pem_with_signer(&ca_cert)
            .map_err(|e| format!("签发或导出服务端证书失败：{e}"))?,
        server_key_pem: leaf_cert.serialize_private_key_pem(),
    })
}

pub fn ca_fingerprint_from_pem(pem: &str) -> Result<String, String> {
    let body: String = pem
        .lines()
        .filter(|line| !line.trim_start().starts_with("-----"))
        .collect();
    let der = base64_decode(&body)?;
    Ok(hex::encode(Sha256::digest(&der)))
}

pub fn random_secret_hex(bytes: usize) -> String {
    use rand::RngCore;
    let mut buf = vec![0u8; bytes.max(16)];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    hex::encode(buf)
}

fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buffer: u32 = 0;
    let mut bits = 0u8;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\r' | b'\n' | b' ' | b'\t' => continue,
            _ => return Err("CA 证书 PEM 非法".into()),
        };
        buffer = (buffer << 6) | val as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_pem_pair_and_fingerprint() {
        let s = generate_host_certs("host-12345678", "203.0.113.9").unwrap();
        assert!(s.ca_cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(s.ca_key_pem.contains("PRIVATE KEY"));
        assert!(s.server_cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(s.server_key_pem.contains("PRIVATE KEY"));
        assert_eq!(ca_fingerprint_from_pem(&s.ca_cert_pem).unwrap().len(), 64);
        assert_eq!(s.agent_token.len(), 64);
    }
}
