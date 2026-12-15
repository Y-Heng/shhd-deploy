//! config.json 中敏感字段的本地加密。
//!
//! 采用 AES-256-GCM，密钥为随机生成的 32 字节，保存在与 config.json 同目录的
//! `secret.key`（仅当前用户可读）。磁盘上只存密文，反序列化到内存后仍是明文，
//! 因此界面与 SSH 逻辑无需改动。

use aes_gcm::aead::{Aead, KeyInit, OsRng, rand_core::RngCore};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{anyhow, Context, Result};
use base64::Engine;
use std::path::PathBuf;
use std::sync::OnceLock;

/// 磁盘密文前缀，用于区分加密值与历史明文
const PREFIX: &str = "enc:v1:";
/// GCM 推荐的非重复随机数长度
const NONCE_LEN: usize = 12;
/// 密钥长度（AES-256）
const KEY_LEN: usize = 32;

static MASTER_KEY: OnceLock<[u8; KEY_LEN]> = OnceLock::new();
/// 串行化首次密钥初始化，避免并发下读到另一个线程刚创建、尚未写完的密钥文件
static KEY_INIT: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 密钥文件路径（与 config.json 同目录）
fn key_file_path() -> PathBuf {
    crate::config::config_dir().join("secret.key")
}

/// 判断字符串是否为本模块产生的密文
pub fn is_encrypted(value: &str) -> bool {
    value.starts_with(PREFIX)
}

/// 取得主密钥（首次调用时加载或生成），进程内缓存
fn master_key() -> Result<[u8; KEY_LEN]> {
    if let Some(key) = MASTER_KEY.get() {
        return Ok(*key);
    }
    let _guard = KEY_INIT.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(key) = MASTER_KEY.get() {
        return Ok(*key);
    }
    let key = load_or_create_key()?;
    let _ = MASTER_KEY.set(key);
    Ok(*MASTER_KEY.get().expect("主密钥已初始化"))
}

/// 读取密钥文件；不存在时生成随机密钥并写入（仅当前用户可读）
fn load_or_create_key() -> Result<[u8; KEY_LEN]> {
    let path = key_file_path();
    if path.exists() {
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("读取密钥文件失败: {}", path.display()))?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(raw.trim())
            .context("密钥文件内容不是合法的 base64")?;
        if bytes.len() != KEY_LEN {
            return Err(anyhow!(
                "密钥文件长度不正确（应为 {} 字节，实际 {}）",
                KEY_LEN,
                bytes.len()
            ));
        }
        let mut key = [0u8; KEY_LEN];
        key.copy_from_slice(&bytes);
        return Ok(key);
    }

    let mut key = [0u8; KEY_LEN];
    OsRng.fill_bytes(&mut key);
    std::fs::create_dir_all(crate::config::config_dir())?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(key);
    // 先写临时文件再重命名，保证其它读取方看到的是完整内容
    let tmp_path = path.with_extension("key.tmp");
    std::fs::write(&tmp_path, encoded)
        .with_context(|| format!("写入密钥文件失败: {}", tmp_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp_path, &path)
        .with_context(|| format!("保存密钥文件失败: {}", path.display()))?;
    Ok(key)
}

/// 加密明文，返回带前缀的 base64 密文（nonce 拼在密文头部）
pub fn encrypt(plaintext: &str) -> Result<String> {
    let key = master_key()?;
    let cipher =
        Aes256Gcm::new_from_slice(&key).map_err(|error| anyhow!("初始化加密器失败: {error}"))?;
    let mut nonce_bytes = [0u8; NONCE_LEN];
    OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(nonce, plaintext.as_bytes())
        .map_err(|error| anyhow!("加密失败: {error}"))?;
    let mut buffer = Vec::with_capacity(NONCE_LEN + ciphertext.len());
    buffer.extend_from_slice(&nonce_bytes);
    buffer.extend_from_slice(&ciphertext);
    Ok(format!(
        "{}{}",
        PREFIX,
        base64::engine::general_purpose::STANDARD.encode(buffer)
    ))
}

/// 解密带前缀的密文，还原为明文
pub fn decrypt(stored: &str) -> Result<String> {
    let encoded = stored
        .strip_prefix(PREFIX)
        .ok_or_else(|| anyhow!("不是本工具的密文格式"))?;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .context("密文解码失败")?;
    if raw.len() < NONCE_LEN + 16 {
        return Err(anyhow!("密文长度不正确"));
    }
    let (nonce_bytes, ciphertext) = raw.split_at(NONCE_LEN);
    let key = master_key()?;
    let cipher =
        Aes256Gcm::new_from_slice(&key).map_err(|error| anyhow!("初始化加密器失败: {error}"))?;
    let plaintext = cipher
        .decrypt(Nonce::from_slice(nonce_bytes), ciphertext)
        .map_err(|_| anyhow!("解密失败：密钥不匹配或密文已损坏"))?;
    String::from_utf8(plaintext).context("解密结果不是合法的 UTF-8")
}

#[cfg(test)]
mod tests {
    use super::{decrypt, encrypt, is_encrypted};

    #[test]
    fn encrypt_then_decrypt_round_trips() {
        let secret = "P@ssw0rd-中文-123";
        let ciphertext = encrypt(secret).unwrap();
        assert!(is_encrypted(&ciphertext));
        assert_ne!(ciphertext, secret);
        assert_eq!(decrypt(&ciphertext).unwrap(), secret);
    }

    #[test]
    fn same_plaintext_produces_different_ciphertext() {
        let first = encrypt("same").unwrap();
        let second = encrypt("same").unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn decrypt_rejects_plaintext() {
        assert!(decrypt("plain").is_err());
    }
}
