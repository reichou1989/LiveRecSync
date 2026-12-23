//! Local-at-rest encryption for cookies, account passwords and proxy credentials.
//!
//! A random 256-bit key is generated on first start and stored with mode 0600 in the
//! application's private data directory. Secrets are sealed with ChaCha20-Poly1305 and
//! a fresh random nonce for every value. This protects backups/casual file reads; it is
//! not a substitute for OS account security (anyone who can read both files as the app
//! user can decrypt them).

use anyhow::{anyhow, Context, Result};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use rand::rngs::OsRng;
use rand::RngCore;
use std::fs;
use std::path::Path;

pub struct SecretBox {
    key: [u8; 32],
}

impl SecretBox {
    /// Load an existing key or create a new random one with restrictive permissions.
    pub fn load_or_create(path: &Path) -> Result<Self> {
        if path.exists() {
            let raw = fs::read_to_string(path).with_context(|| format!("读取密钥文件失败：{}", path.display()))?;
            let bytes = hex::decode(raw.trim()).map_err(|_| anyhow!("密钥文件格式无效"))?;
            if bytes.len() != 32 {
                return Err(anyhow!("密钥文件长度无效（需要 32 字节）"));
            }
            let mut key = [0u8; 32];
            key.copy_from_slice(&bytes);
            return Ok(Self { key });
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("创建密钥目录失败：{}", parent.display()))?;
        }
        let mut key = [0u8; 32];
        OsRng.fill_bytes(&mut key);
        write_private(path, hex::encode(key).as_bytes())?;
        Ok(Self { key })
    }

    #[cfg(test)]
    pub fn from_key(key: [u8; 32]) -> Self {
        Self { key }
    }

    pub fn encrypt(&self, plaintext: &str) -> Result<String> {
        let cipher = ChaCha20Poly1305::new(Key::from_slice(&self.key));
        let mut nonce_bytes = [0u8; 12];
        OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let ciphertext = cipher
            .encrypt(nonce, plaintext.as_bytes())
            .map_err(|_| anyhow!("加密敏感配置失败"))?;
        let mut out = Vec::with_capacity(12 + ciphertext.len());
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);
        Ok(hex::encode(out))
    }

    pub fn decrypt(&self, sealed_hex: &str) -> Result<String> {
        let data = hex::decode(sealed_hex.trim()).map_err(|_| anyhow!("密文格式无效"))?;
        if data.len() < 12 + 16 {
            return Err(anyhow!("密文长度无效"));
        }
        let cipher = ChaCha20Poly1305::new(Key::from_slice(&self.key));
        let nonce = Nonce::from_slice(&data[..12]);
        let plaintext = cipher
            .decrypt(nonce, &data[12..])
            .map_err(|_| anyhow!("解密敏感配置失败（密钥不匹配或数据损坏）"))?;
        String::from_utf8(plaintext).map_err(|_| anyhow!("解密后的配置不是有效 UTF-8"))
    }
}

fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    fs::write(path, data).with_context(|| format!("写入密钥文件失败：{}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_tamper_detection() {
        let sb = SecretBox::from_key([7u8; 32]);
        let sealed = sb.encrypt("ttwid=abc; session=def").unwrap();
        assert!(!sealed.contains("ttwid"));
        assert_eq!(sb.decrypt(&sealed).unwrap(), "ttwid=abc; session=def");
        // Fresh nonce each time.
        assert_ne!(sealed, sb.encrypt("ttwid=abc; session=def").unwrap());
        // Tampered ciphertext must fail.
        let mut bytes = hex::decode(&sealed).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        assert!(sb.decrypt(&hex::encode(bytes)).is_err());
        // Wrong key must fail.
        let other = SecretBox::from_key([8u8; 32]);
        assert!(other.decrypt(&sealed).is_err());
    }

    #[test]
    fn loads_or_creates_key_file() {
        let dir = std::env::temp_dir().join(format!("liverecsync-crypto-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("secrets.key");
        let sb = SecretBox::load_or_create(&path).unwrap();
        let sealed = sb.encrypt("secret").unwrap();
        let sb2 = SecretBox::load_or_create(&path).unwrap();
        assert_eq!(sb2.decrypt(&sealed).unwrap(), "secret");
        let _ = fs::remove_dir_all(&dir);
    }
}
