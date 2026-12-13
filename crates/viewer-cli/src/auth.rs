//! auth manager —— 编程猫登录凭据的加密存储（参考 ~/gc 的 secret.rs / db.rs）。
//!
//! 存储层：
//! - SQLite `~/.config/bcm-viewer-cli/bcm.db`（0600，WAL）：`cookies` 表以
//!   (name, domain) 为主键去重合并，值列为 AES-256-GCM 密文。
//! - 密钥来源优先级：环境变量 `BCM_TOKEN_KEY`（64 位 hex）→ 密钥文件
//!   `~/.config/bcm-viewer-cli/.secret-key`（32 字节随机，0600）→ 系统密钥环
//!   （service `bcm-viewer-cli`，user `token-key`）→ 首次生成（同时写文件与密钥环）。
//! - 密文格式：`gcm1:<base64(nonce(12B) || ciphertext)>`，AAD 绑定 `bcm-token`。
//!
//! 对外接口：`cookie_merge`（登录脚本回传入库）、`cookie_header`（拼请求头给
//! bcapi/reqwest 用）、`cookie_status`（状态展示）。

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine as _;
use rusqlite::{Connection, OptionalExtension as _};
use std::io::Write as _;
use std::path::{Path, PathBuf};

const PREFIX: &str = "gcm1:";
const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;
const AAD: &[u8] = b"bcm-token";

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS cookies (
         name       TEXT NOT NULL,
         domain     TEXT NOT NULL,
         value      TEXT NOT NULL,
         updated_at TEXT NOT NULL DEFAULT (datetime('now','localtime')),
         PRIMARY KEY (name, domain)
     );
     CREATE TABLE IF NOT EXISTS kv (
         key        TEXT PRIMARY KEY,
         value      TEXT NOT NULL,
         updated_at TEXT NOT NULL DEFAULT (datetime('now','localtime'))
     );";

/// 数据目录：`~/.config/bcm-viewer-cli`（0700）。环境变量 `BCM_DATA_DIR` 可覆盖。
pub fn data_dir() -> PathBuf {
    if let Ok(p) = std::env::var("BCM_DATA_DIR") {
        return PathBuf::from(p);
    }
    dirs::config_dir()
        .map(|d| d.join("bcm-viewer-cli"))
        .unwrap_or_else(|| PathBuf::from(".bcm-viewer-cli"))
}

fn secure_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn db_path() -> PathBuf {
    data_dir().join("bcm.db")
}

fn key_path() -> PathBuf {
    data_dir().join(".secret-key")
}

fn open() -> Result<Connection, String> {
    let dir = data_dir();
    secure_dir(&dir).map_err(|e| format!("创建数据目录失败: {}", e))?;
    let path = db_path();
    let conn = Connection::open(&path).map_err(|e| format!("打开 SQLite 失败: {}", e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    conn.busy_timeout(std::time::Duration::from_secs(5)).map_err(|e| e.to_string())?;
    let _ = conn.pragma_update(None, "journal_mode", "WAL");
    conn.execute_batch(SCHEMA).map_err(|e| format!("初始化 schema 失败: {}", e))?;
    Ok(conn)
}

// ---- AES-256-GCM 密钥管理 ------------------------------------------------

/// 加载（或首次生成）32 字节密钥。优先级：BCM_TOKEN_KEY → 密钥文件 → 密钥环 → 生成。
fn ensure_key() -> Result<[u8; KEY_LEN], String> {
    if let Ok(hex) = std::env::var("BCM_TOKEN_KEY") {
        let bytes = hex::decode(hex.trim()).map_err(|e| format!("BCM_TOKEN_KEY 非法 hex: {}", e))?;
        if bytes.len() != KEY_LEN {
            return Err(format!("BCM_TOKEN_KEY 需 {} 字节（64 hex），实际 {}", KEY_LEN, bytes.len()));
        }
        let mut key = [0u8; KEY_LEN];
        key.copy_from_slice(&bytes);
        return Ok(key);
    }
    let path = key_path();
    if let Ok(data) = std::fs::read(&path) {
        if data.len() == KEY_LEN {
            let mut key = [0u8; KEY_LEN];
            key.copy_from_slice(&data);
            return Ok(key);
        }
        return Err(format!("密钥文件 {} 长度异常（{} 字节）", path.display(), data.len()));
    }
    // 密钥环后备
    if let Some(key) = keyring_key() {
        return Ok(key);
    }
    // 首次生成：OS 熵源 + 写文件 + 写密钥环
    let mut key = [0u8; KEY_LEN];
    use rand::RngCore;
    rand::rngs::OsRng.fill_bytes(&mut key);
    write_private_atomic(&path, &key)?;
    store_keyring_key(&key);
    Ok(key)
}

fn write_private_atomic(path: &Path, data: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    {
        let mut f = std::fs::File::create(&tmp).map_err(|e| format!("创建临时文件失败: {}", e))?;
        f.write_all(data).map_err(|e| format!("写临时文件失败: {}", e))?;
        f.sync_all().ok();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path).map_err(|e| format!("rename 失败: {}", e))?;
    Ok(())
}

#[cfg(not(target_os = "android"))]
fn keyring_entry() -> Option<keyring::Entry> {
    keyring::Entry::new("bcm-viewer-cli", "token-key").ok()
}

#[cfg(not(target_os = "android"))]
fn keyring_key() -> Option<[u8; KEY_LEN]> {
    let entry = keyring_entry()?;
    let pw = entry.get_password().ok()?;
    let bytes = hex::decode(pw.trim()).ok()?;
    if bytes.len() == KEY_LEN {
        let mut key = [0u8; KEY_LEN];
        key.copy_from_slice(&bytes);
        Some(key)
    } else {
        None
    }
}

#[cfg(not(target_os = "android"))]
fn store_keyring_key(key: &[u8; KEY_LEN]) {
    if let Some(entry) = keyring_entry() {
        let _ = entry.set_password(&hex::encode(key));
    }
}

/// 加密明文（已是密文则原样返回）。
pub fn protect(plain: &str) -> Result<String, String> {
    if plain.starts_with(PREFIX) || plain.is_empty() {
        return Ok(plain.to_string());
    }
    let key = ensure_key()?;
    let cipher = Aes256Gcm::new((&key).into());
    let mut nonce_bytes = [0u8; NONCE_LEN];
    use rand::RngCore;
    rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload { msg: plain.as_bytes(), aad: AAD },
        )
        .map_err(|_| "AES-256-GCM 加密失败".to_string())?;
    let mut blob = nonce_bytes.to_vec();
    blob.extend_from_slice(&ct);
    Ok(format!("{}{}", PREFIX, base64::engine::general_purpose::STANDARD.encode(blob)))
}

/// 解密密文；无前缀的明文原样透传（兼容旧数据）。
pub fn unprotect(stored: &str) -> Result<String, String> {
    let stored = stored.trim();
    if !stored.starts_with(PREFIX) {
        return Ok(stored.to_string());
    }
    let blob = base64::engine::general_purpose::STANDARD
        .decode(&stored[PREFIX.len()..])
        .map_err(|e| format!("密文 base64 解码失败: {}", e))?;
    if blob.len() <= NONCE_LEN {
        return Err("密文过短，已损坏".to_string());
    }
    let (nonce, ct) = blob.split_at(NONCE_LEN);
    let key = ensure_key()?;
    let cipher = Aes256Gcm::new((&key).into());
    let plain = cipher
        .decrypt(Nonce::from_slice(nonce), Payload { msg: ct, aad: AAD })
        .map_err(|_| "解密失败（密钥丢失/被篡改或密文损坏）：删除密钥文件后重新登录".to_string())?;
    String::from_utf8(plain).map_err(|_| "解密结果非 UTF-8".to_string())
}

// ---- cookies 表 ----------------------------------------------------------

/// 合并写入一批 Cookie（登录脚本回传）：(name, domain) 主键去重，新值覆盖。
/// 返回 (写入条数, 覆盖旧值条数)。
pub fn cookie_merge(cookies: &[serde_json::Value]) -> Result<(usize, usize), String> {
    let conn = open()?;
    let mut written = 0usize;
    let mut replaced = 0usize;
    for c in cookies {
        let (Some(name), Some(domain)) = (c["name"].as_str(), c["domain"].as_str()) else { continue };
        let value = c["value"].as_str().unwrap_or("");
        if value.is_empty() { continue; }
        let stored: Option<String> = conn
            .query_row(
                "SELECT value FROM cookies WHERE name = ?1 AND domain = ?2",
                [name, domain],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some(stored) = stored {
            if unprotect(&stored).map_err(|e| e.to_string())? == value {
                continue; // 同值重复回传
            }
            replaced += 1;
        }
        let encrypted = protect(value)?;
        conn.execute(
            "INSERT INTO cookies(name, domain, value) VALUES (?1, ?2, ?3)
             ON CONFLICT(name, domain) DO UPDATE SET value = ?3,
                 updated_at = datetime('now','localtime')",
            rusqlite::params![name, domain, encrypted],
        )
        .map_err(|e| e.to_string())?;
        written += 1;
    }
    Ok((written, replaced))
}

/// 读取 domain 后缀匹配的全部 Cookie，拼成 `Cookie: name=value; ...` 请求头值。
/// `domain_suffix` 为空串时返回全部。
pub fn cookie_header(domain_suffix: &str) -> Result<String, String> {
    let conn = open()?;
    let mut stmt = conn
        .prepare(
            "SELECT name, value FROM cookies
             WHERE ?1 = '' OR domain LIKE '%' || ?1
             ORDER BY domain, name",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([domain_suffix], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?;
    let mut parts = Vec::new();
    for row in rows {
        let (name, encrypted) = row.map_err(|e| e.to_string())?;
        let value = unprotect(&encrypted)?;
        parts.push(format!("{}={}", name, value));
    }
    Ok(parts.join("; "))
}

/// 凭据状态：Cookie 条数 + 最近登录时间（kv）。供 TUI 状态栏/帮助展示。
pub fn cookie_status() -> (usize, Option<String>) {
    let conn = match open() { Ok(c) => c, Err(_) => return (0, None) };
    let count: usize = conn
        .query_row("SELECT COUNT(*) FROM cookies", [], |r| r.get(0))
        .unwrap_or(0);
    let login_at: Option<String> = conn
        .query_row("SELECT value FROM kv WHERE key = 'login_at'", [], |r| r.get(0))
        .optional()
        .unwrap_or(None);
    (count, login_at)
}

/// 记录登录时间（kv）。
pub fn set_login_at(when: &str) -> Result<(), String> {
    let conn = open()?;
    conn.execute(
        "INSERT INTO kv(key, value) VALUES ('login_at', ?1)
         ON CONFLICT(key) DO UPDATE SET value = ?1, updated_at = datetime('now','localtime')",
        [when],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, OnceLock};

    // 测试共享进程级环境变量（BCM_TOKEN_KEY / BCM_DATA_DIR），并行运行会互相
    // 踩踏；用一把全局锁串行化所有 auth 测试，并给每个测试独立数据目录。
    fn test_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    /// 进入测试环境：取锁 + 设确定性密钥 + 每测试唯一数据目录（调用方负责
    /// 在作用域结束时 drop 返回的 guard）。
    fn test_env(tag: &str) -> std::sync::MutexGuard<'static, ()> {
        let guard = test_lock().lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("BCM_TOKEN_KEY", &"22".repeat(32));
        std::env::set_var("BCM_DATA_DIR", &format!("/tmp/bcm-auth-test-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(data_dir()); // 干净起点
        guard
    }

    #[test]
    fn protect_unprotect_roundtrip() {
        let _g = test_env("roundtrip");
        let plain = "authorization=eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzI1NiJ9.abc123";
        let enc = protect(plain).unwrap();
        assert!(enc.starts_with("gcm1:"));
        assert_ne!(enc, plain);
        assert_eq!(unprotect(&enc).unwrap(), plain);
    }

    #[test]
    fn protect_idempotent_on_ciphertext() {
        let _g = test_env("idempotent");
        let enc = protect("hello").unwrap();
        assert_eq!(protect(&enc).unwrap(), enc); // 已加密不再包裹
    }

    #[test]
    fn cookie_merge_dedupes_and_overwrites() {
        let _g = test_env("merge");
        let cookies = vec![
            serde_json::json!({"name": "authorization", "domain": ".codemao.cn", "value": "v1"}),
            serde_json::json!({"name": "auth__ca_uid_key__", "domain": ".codemao.cn", "value": "u1"}),
        ];
        let (w, r) = cookie_merge(&cookies).unwrap();
        assert_eq!((w, r), (2, 0));
        // 重复回传同值：0 写入
        let (w2, r2) = cookie_merge(&cookies).unwrap();
        assert_eq!((w2, r2), (0, 0));
        // 同键新值：覆盖
        let cookies2 = vec![serde_json::json!({"name": "authorization", "domain": ".codemao.cn", "value": "v2"})];
        let (w3, r3) = cookie_merge(&cookies2).unwrap();
        assert_eq!((w3, r3), (1, 1));
        // 读出的 header 含新值
        let header = cookie_header(".codemao.cn").unwrap();
        assert!(header.contains("authorization=v2"), "header={}", header);
        assert!(header.contains("auth__ca_uid_key__=u1"), "header={}", header);
    }

    #[test]
    fn cookie_header_empty_suffix_returns_all() {
        let _g = test_env("header-all");
        // 先写入一条，再读全部（空后缀）
        let cookies = vec![serde_json::json!({"name": "authorization", "domain": ".codemao.cn", "value": "tok"})];
        cookie_merge(&cookies).unwrap();
        let header = cookie_header("").unwrap();
        assert!(header.contains("authorization=tok"), "header={}", header);
    }

    #[test]
    fn unprotect_plaintext_passthrough() {
        let _g = test_env("passthrough");
        assert_eq!(unprotect("plain-value").unwrap(), "plain-value");
    }
}
