//! Minimal Telegram Bot API client for outreach.
//!
//! Only official Bot API methods are used. A bot can *not* search
//! communities, list members of groups or write first to a user who never
//! started it — this client offers no such call.
//!
//! The token is part of every Bot API URL, so errors are built without the
//! URL and any accidental echo of the token is redacted before it reaches a
//! log, a stored error or an API response.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::connections::ResolvedConnection;

pub const DEFAULT_API_BASE: &str = "https://api.telegram.org";
const MAX_ATTEMPTS: u32 = 3;
/// Longest `retry_after` we wait inline; longer means the caller retries later.
const MAX_RETRY_AFTER_SECS: u64 = 30;

#[derive(Clone)]
pub struct BotApi {
    http: reqwest::Client,
    base: String,
    token: String,
}

impl std::fmt::Debug for BotApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BotApi")
            .field("base", &self.base)
            .field("token", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BotApiError {
    /// 401/404 from Telegram: wrong or revoked token.
    Unauthorized(String),
    /// 403: the user blocked the bot / never started it / bot not in chat.
    Forbidden(String),
    /// 400: bad request (chat not found, message too long, …).
    BadRequest(String),
    /// 429 that did not clear within our retry budget.
    RateLimited { retry_after: u64 },
    /// Network or 5xx after all retries.
    Transient(String),
    /// Not a Telegram connection / no token.
    Config(String),
}

impl BotApiError {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Unauthorized(_) => "unauthorized",
            Self::Forbidden(_) => "forbidden",
            Self::BadRequest(_) => "bad_request",
            Self::RateLimited { .. } => "rate_limited",
            Self::Transient(_) => "transient",
            Self::Config(_) => "config",
        }
    }
}

impl std::fmt::Display for BotApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized(m) => write!(f, "telegram unauthorized: {m}"),
            Self::Forbidden(m) => write!(f, "telegram forbidden: {m}"),
            Self::BadRequest(m) => write!(f, "telegram bad request: {m}"),
            Self::RateLimited { retry_after } => {
                write!(f, "telegram rate limited, retry after {retry_after}s")
            }
            Self::Transient(m) => write!(f, "telegram unavailable: {m}"),
            Self::Config(m) => write!(f, "telegram connection: {m}"),
        }
    }
}

#[derive(Debug, Deserialize)]
struct Envelope {
    ok: bool,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error_code: Option<u16>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    parameters: Option<ResponseParameters>,
}

#[derive(Debug, Deserialize)]
struct ResponseParameters {
    #[serde(default)]
    retry_after: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SentMessage {
    pub message_id: i64,
    pub chat_id: i64,
}

impl BotApi {
    pub fn new(base: impl Into<String>, token: impl Into<String>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(40))
            .build()
            .unwrap_or_default();
        Self {
            http,
            base: base.into().trim_end_matches('/').to_string(),
            token: token.into(),
        }
    }

    /// Builds a client from a `telegram` connection. Token: `credentials.bot_token`
    /// (or `credentials.token`); `config.api_base` overrides the endpoint.
    pub fn from_connection(conn: &ResolvedConnection) -> Result<Self, BotApiError> {
        if conn.connection_type != "telegram" {
            return Err(BotApiError::Config(format!(
                "connection {} is `{}`, expected `telegram`",
                conn.id, conn.connection_type
            )));
        }
        let token = conn
            .credentials
            .get("bot_token")
            .or_else(|| conn.credentials.get("token"))
            .and_then(Value::as_str)
            .filter(|t| !t.trim().is_empty())
            .ok_or_else(|| BotApiError::Config("bot token is not set".into()))?;
        let base = conn
            .config
            .get("api_base")
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_API_BASE);
        Ok(Self::new(base, token))
    }

    /// Removes the token from any text that might echo it.
    pub fn redact(&self, text: &str) -> String {
        redact_token(text, &self.token)
    }

    pub async fn get_me(&self) -> Result<Value, BotApiError> {
        self.call("getMe", json!({})).await
    }

    /// Long-poll updates. `timeout` is seconds Telegram holds the request.
    pub async fn get_updates(&self, offset: i64, timeout: u32) -> Result<Vec<Value>, BotApiError> {
        let res = self
            .call(
                "getUpdates",
                json!({
                    "offset": offset,
                    "timeout": timeout,
                    "allowed_updates": ["message", "my_chat_member", "channel_post"],
                }),
            )
            .await?;
        Ok(res.as_array().cloned().unwrap_or_default())
    }

    pub async fn send_message(
        &self,
        chat: &str,
        text: &str,
        reply_to_message_id: Option<i64>,
    ) -> Result<SentMessage, BotApiError> {
        let chat_id: Value = chat
            .parse::<i64>()
            .map(Value::from)
            .unwrap_or_else(|_| json!(chat));
        let mut body = json!({
            "chat_id": chat_id,
            "text": text,
            "link_preview_options": { "is_disabled": true },
        });
        if let Some(id) = reply_to_message_id {
            body["reply_parameters"] =
                json!({ "message_id": id, "allow_sending_without_reply": true });
        }
        let res = self.call("sendMessage", body).await?;
        Ok(SentMessage {
            message_id: res
                .get("message_id")
                .and_then(Value::as_i64)
                .unwrap_or_default(),
            chat_id: res
                .pointer("/chat/id")
                .and_then(Value::as_i64)
                .unwrap_or_default(),
        })
    }

    /// Webhook mode. Telegram echoes `secret_token` in the
    /// `X-Telegram-Bot-Api-Secret-Token` header of every update.
    pub async fn set_webhook(&self, url: &str, secret_token: &str) -> Result<(), BotApiError> {
        self.call(
            "setWebhook",
            json!({
                "url": url,
                "secret_token": secret_token,
                "allowed_updates": ["message", "my_chat_member", "channel_post"],
                "drop_pending_updates": false,
            }),
        )
        .await
        .map(|_| ())
    }

    pub async fn delete_webhook(&self) -> Result<(), BotApiError> {
        self.call("deleteWebhook", json!({ "drop_pending_updates": false }))
            .await
            .map(|_| ())
    }

    /// One Bot API call with bounded retries: 429 waits `retry_after`
    /// (up to [`MAX_RETRY_AFTER_SECS`]), 5xx/network back off exponentially.
    async fn call(&self, method: &str, body: Value) -> Result<Value, BotApiError> {
        let url = format!("{}/bot{}/{}", self.base, self.token, method);
        let mut last = BotApiError::Transient("no attempt".into());
        for attempt in 0..MAX_ATTEMPTS {
            if attempt > 0 {
                let wait = match &last {
                    BotApiError::RateLimited { retry_after } => Duration::from_secs(*retry_after),
                    _ => Duration::from_millis(200 * 2u64.pow(attempt)),
                };
                tokio::time::sleep(wait).await;
            }
            let resp = match self.http.post(&url).json(&body).send().await {
                Ok(r) => r,
                Err(e) => {
                    // `without_url` drops the URL (and with it the token).
                    last = BotApiError::Transient(self.redact(&e.without_url().to_string()));
                    continue;
                }
            };
            let status = resp.status().as_u16();
            let env: Envelope = match resp.json().await {
                Ok(env) => env,
                Err(e) => {
                    last = BotApiError::Transient(format!(
                        "HTTP {status}: {}",
                        self.redact(&e.without_url().to_string())
                    ));
                    if status >= 500 || status == 429 {
                        continue;
                    }
                    return Err(last);
                }
            };
            if env.ok {
                return Ok(env.result.unwrap_or(Value::Null));
            }
            let code = env.error_code.unwrap_or(status);
            let desc = self.redact(env.description.as_deref().unwrap_or("no description"));
            match code {
                429 => {
                    let retry_after = env.parameters.and_then(|p| p.retry_after).unwrap_or(1);
                    last = BotApiError::RateLimited { retry_after };
                    if retry_after > MAX_RETRY_AFTER_SECS {
                        return Err(last);
                    }
                }
                c if c >= 500 => last = BotApiError::Transient(format!("{c}: {desc}")),
                401 | 404 => return Err(BotApiError::Unauthorized(desc)),
                403 => return Err(BotApiError::Forbidden(desc)),
                _ => return Err(BotApiError::BadRequest(desc)),
            }
        }
        Err(last)
    }
}

pub fn redact_token(text: &str, token: &str) -> String {
    if token.is_empty() {
        return text.to_string();
    }
    let mut out = text.replace(token, "<redacted>");
    // The numeric bot id before `:` is not secret, but the hash part is.
    if let Some((_, hash)) = token.split_once(':') {
        if hash.len() >= 8 {
            out = out.replace(hash, "<redacted>");
        }
    }
    out
}
