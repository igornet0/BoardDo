//! Local AES-256-GCM secret store backed by SQLite.
//!
//! Key source, in order:
//! 1. `BOARDDO_SECRETS_KEY` (64 hex chars = 32 bytes);
//! 2. `<data_dir>/secrets.key` (0600), generated randomly on first start;
//! 3. a deterministic local-dev key — only when `BOARDDO_ALLOW_DEV_KEY=1`.
//!
//! Without (1) or (2) the store refuses to start unless (3) is set, so a
//! predictable key is never silently used.

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use async_trait::async_trait;
use chrono::Utc;
use rand::RngCore;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use super::SecretStore;

const NONCE_LEN: usize = 12;

pub struct EncryptedSqliteSecretStore {
    pool: SqlitePool,
    cipher: Aes256Gcm,
}

impl EncryptedSqliteSecretStore {
    pub fn new(pool: SqlitePool, master_key: [u8; 32]) -> Self {
        let cipher = Aes256Gcm::new_from_slice(&master_key).expect("AES-256 key length");
        Self { pool, cipher }
    }

    pub fn from_env(pool: SqlitePool, data_dir: &std::path::Path) -> anyhow::Result<Self> {
        let key = load_master_key(data_dir)?;
        Ok(Self::new(pool, key))
    }

    pub async fn migrate(&self) -> anyhow::Result<()> {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS secrets (
                key TEXT PRIMARY KEY NOT NULL,
                ciphertext BLOB NOT NULL,
                nonce BLOB NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            "#,
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

#[async_trait]
impl SecretStore for EncryptedSqliteSecretStore {
    async fn set(&self, key: &str, value: &[u8]) -> anyhow::Result<()> {
        let mut nonce_bytes = [0u8; NONCE_LEN];
        rand::thread_rng().fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let ciphertext = self
            .cipher
            .encrypt(nonce, value)
            .map_err(|e| anyhow::anyhow!("encrypt failed: {e}"))?;

        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"
            INSERT INTO secrets (key, ciphertext, nonce, created_at, updated_at)
            VALUES (?, ?, ?, ?, ?)
            ON CONFLICT(key) DO UPDATE SET
                ciphertext = excluded.ciphertext,
                nonce = excluded.nonce,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(key)
        .bind(&ciphertext)
        .bind(nonce_bytes.as_slice())
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn get(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let row: Option<(Vec<u8>, Vec<u8>)> =
            sqlx::query_as("SELECT ciphertext, nonce FROM secrets WHERE key = ?")
                .bind(key)
                .fetch_optional(&self.pool)
                .await?;

        let Some((ciphertext, nonce_bytes)) = row else {
            return Ok(None);
        };
        if nonce_bytes.len() != NONCE_LEN {
            anyhow::bail!("corrupt secret nonce for key");
        }
        let nonce = Nonce::from_slice(&nonce_bytes);
        let plain = self
            .cipher
            .decrypt(nonce, ciphertext.as_ref())
            .map_err(|_| anyhow::anyhow!("decrypt failed (wrong BOARDDO_SECRETS_KEY?)"))?;
        Ok(Some(plain))
    }

    async fn delete(&self, key: &str) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM secrets WHERE key = ?")
            .bind(key)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

const KEY_FILE: &str = "secrets.key";

fn parse_hex_key(hex_key: &str) -> anyhow::Result<[u8; 32]> {
    let bytes = hex::decode(hex_key.trim())
        .map_err(|_| anyhow::anyhow!("secrets key must be 64 hex characters"))?;
    if bytes.len() != 32 {
        anyhow::bail!("secrets key must decode to 32 bytes");
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&bytes);
    Ok(key)
}

fn load_master_key(data_dir: &std::path::Path) -> anyhow::Result<[u8; 32]> {
    if let Ok(hex_key) = std::env::var("BOARDDO_SECRETS_KEY")
        && !hex_key.trim().is_empty()
    {
        return parse_hex_key(&hex_key);
    }

    let path = data_dir.join(KEY_FILE);
    if path.exists() {
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;
        return parse_hex_key(&raw);
    }

    if std::env::var("BOARDDO_ALLOW_DEV_KEY").as_deref() == Ok("1") {
        tracing::warn!(
            "BOARDDO_SECRETS_KEY unset and BOARDDO_ALLOW_DEV_KEY=1 — using deterministic local-dev key"
        );
        let mut hasher = Sha256::new();
        hasher.update(b"boarddo-local-dev-secrets-v1");
        let digest = hasher.finalize();
        let mut key = [0u8; 32];
        key.copy_from_slice(&digest);
        return Ok(key);
    }

    // Generate a random master key once and persist it with 0600.
    std::fs::create_dir_all(data_dir)
        .map_err(|e| anyhow::anyhow!("cannot create data dir {}: {e}", data_dir.display()))?;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let encoded = hex::encode(bytes);
    crate::auth::write_private(&path, encoded.as_bytes())
        .map_err(|e| anyhow::anyhow!("cannot write {}: {e}", path.display()))?;
    tracing::info!(
        path = %path.display(),
        "generated new secrets master key (mode 0600); back it up — secrets are unreadable without it"
    );
    Ok(bytes)
}

/// Redact secret-looking fields from JSON before logging / WS / debugger export.
pub fn redact_value(value: &serde_json::Value) -> serde_json::Value {
    const SENSITIVE: &[&str] = &[
        "token",
        "password",
        "secret",
        "api_key",
        "apikey",
        "authorization",
        "auth",
        "bearer",
        "bot_token",
        "access_token",
        "refresh_token",
        "private_key",
        "client_secret",
        "api_hash",
    ];

    match value {
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                let lower = k.to_ascii_lowercase();
                if SENSITIVE.iter().any(|s| lower.contains(s)) {
                    out.insert(k.clone(), serde_json::Value::String("[REDACTED]".into()));
                } else {
                    out.insert(k.clone(), redact_value(v));
                }
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(redact_value).collect())
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redact_nested() {
        let v = json!({
            "url": "https://x",
            "headers": { "Authorization": "Bearer abc", "X-Trace": "1" },
            "token": "secret"
        });
        let r = redact_value(&v);
        assert_eq!(r["token"], "[REDACTED]");
        assert_eq!(r["headers"]["Authorization"], "[REDACTED]");
        assert_eq!(r["headers"]["X-Trace"], "1");
    }

    #[test]
    fn master_key_is_generated_once_and_reused() {
        let dir = std::env::temp_dir().join(format!("boarddo-key-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        // Make sure the env override does not interfere.
        // SAFETY: tests in this module do not rely on these vars concurrently.
        unsafe {
            std::env::remove_var("BOARDDO_SECRETS_KEY");
            std::env::remove_var("BOARDDO_ALLOW_DEV_KEY");
        }
        let first = load_master_key(&dir).unwrap();
        let second = load_master_key(&dir).unwrap();
        assert_eq!(first, second, "key must persist across restarts");
        assert!(dir.join(KEY_FILE).exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(KEY_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
