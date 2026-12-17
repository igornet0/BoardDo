//! Server-side authentication of API callers.
//!
//! A caller proves who it is with `Authorization: Bearer <token>` (or
//! `X-BoardDo-Token`). Each token maps to exactly one principal; the
//! principal is never taken from the request body. Tokens are kept only as
//! SHA-256 digests in memory and compared in constant time; they are never
//! logged.
//!
//! Sources:
//! - `BOARDDO_API_TOKEN` — the owner (`user`) token;
//! - `BOARDDO_API_TOKENS` — `principal=token,principal=token` for non-owner
//!   principals (agents, integrations);
//! - without `BOARDDO_API_TOKEN` an owner token is generated once into
//!   `<data_dir>/api_token` (mode 0600) and reused on restart.

use std::path::Path;

use axum::Json;
use axum::extract::{FromRequestParts, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use boarddo_shared::v2::{OWNER_PRINCIPAL, validate_principal};
use rand::RngCore;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::state::SharedState;

const TOKEN_FILE: &str = "api_token";
/// Shorter tokens are refused: they are guessable.
const MIN_TOKEN_LEN: usize = 24;

#[derive(Clone, Default)]
pub struct ApiAuth {
    entries: Vec<([u8; 32], String)>,
}

pub(crate) fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

pub(crate) fn ct_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

impl ApiAuth {
    /// No tokens: every request is refused.
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn with_token(mut self, principal: &str, token: &str) -> Result<Self, String> {
        validate_principal(principal)?;
        if token.len() < MIN_TOKEN_LEN {
            return Err(format!(
                "token for `{principal}` is shorter than {MIN_TOKEN_LEN} chars"
            ));
        }
        let d = digest(token);
        if self.entries.iter().any(|(e, _)| ct_eq(e, &d)) {
            return Err("the same token is assigned to two principals".into());
        }
        self.entries.push((d, principal.to_string()));
        Ok(self)
    }

    pub fn principal_for(&self, token: &str) -> Option<&str> {
        let d = digest(token);
        // Scan every entry so timing does not reveal the position of a match.
        let mut found = None;
        for (e, p) in &self.entries {
            if ct_eq(e, &d) {
                found = Some(p.as_str());
            }
        }
        found
    }

    /// Authenticate a raw token (HTTP `Authorization`, WS query/subprotocol).
    pub fn principal_for_token(&self, token: &str) -> Option<&str> {
        self.principal_for(token)
    }

    /// Authenticate a WebSocket upgrade request: `?token=` query parameter or
    /// `Sec-WebSocket-Protocol: boarddo.<token>` (browsers cannot set headers
    /// on WS).
    pub fn principal_from_ws(&self, parts: &Parts) -> Option<AuthPrincipal> {
        let mut token: Option<String> = None;
        if let Some(q) = parts.uri.query() {
            for pair in q.split('&') {
                if let Some((k, v)) = pair.split_once('=')
                    && k == "token"
                {
                    token = Some(v.to_string());
                }
            }
        }
        if token.is_none()
            && let Some(proto) = parts
                .headers
                .get("sec-websocket-protocol")
                .and_then(|v| v.to_str().ok())
        {
            for p in proto.split(',') {
                let p = p.trim();
                if let Some(t) = p.strip_prefix("boarddo.") {
                    token = Some(t.to_string());
                }
            }
        }
        let token = token.filter(|t| !t.is_empty())?;
        self.principal_for(&token)
            .map(|p| AuthPrincipal(p.to_string()))
    }

    pub fn principals(&self) -> Vec<&str> {
        self.entries.iter().map(|(_, p)| p.as_str()).collect()
    }

    pub fn from_env(data_dir: &Path) -> anyhow::Result<Self> {
        let mut auth = Self::empty();
        match std::env::var("BOARDDO_API_TOKEN") {
            Ok(t) if !t.trim().is_empty() => {
                auth = auth
                    .with_token(OWNER_PRINCIPAL, t.trim())
                    .map_err(anyhow::Error::msg)?;
            }
            _ => {
                let token = load_or_create_token_file(data_dir)?;
                auth = auth
                    .with_token(OWNER_PRINCIPAL, &token)
                    .map_err(anyhow::Error::msg)?;
                tracing::info!(
                    path = %data_dir.join(TOKEN_FILE).display(),
                    "owner API token loaded from file (set BOARDDO_API_TOKEN to override)"
                );
            }
        }
        if let Ok(list) = std::env::var("BOARDDO_API_TOKENS") {
            for pair in list.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let (p, t) = pair.split_once('=').ok_or_else(|| {
                    anyhow::anyhow!("BOARDDO_API_TOKENS entry must be principal=token")
                })?;
                let p = p.trim();
                if p == OWNER_PRINCIPAL {
                    anyhow::bail!("use BOARDDO_API_TOKEN for the owner token");
                }
                auth = auth.with_token(p, t.trim()).map_err(anyhow::Error::msg)?;
            }
        }
        tracing::info!(principals = ?auth.principals(), "API auth configured");
        Ok(auth)
    }
}

fn load_or_create_token_file(data_dir: &Path) -> anyhow::Result<String> {
    let path = data_dir.join(TOKEN_FILE);
    if let Ok(s) = std::fs::read_to_string(&path) {
        let s = s.trim().to_string();
        if s.len() >= MIN_TOKEN_LEN {
            return Ok(s);
        }
    }
    std::fs::create_dir_all(data_dir)?;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let token = hex::encode(bytes);
    write_private(&path, token.as_bytes())?;
    Ok(token)
}

#[cfg(unix)]
pub(crate) fn write_private(path: &Path, content: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(content)
}

#[cfg(not(unix))]
pub(crate) fn write_private(path: &Path, content: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, content)
}

/// The authenticated principal of a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthPrincipal(pub String);

impl AuthPrincipal {
    pub fn is_owner(&self) -> bool {
        self.0 == OWNER_PRINCIPAL
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

pub struct AuthRejection(&'static str);

impl IntoResponse for AuthRejection {
    fn into_response(self) -> Response {
        (
            StatusCode::UNAUTHORIZED,
            [(axum::http::header::WWW_AUTHENTICATE, "Bearer")],
            Json(json!({ "error": self.0, "kind": "unauthorized" })),
        )
            .into_response()
    }
}

fn bearer(parts: &Parts) -> Option<&str> {
    if let Some(v) = parts.headers.get(axum::http::header::AUTHORIZATION) {
        let v = v.to_str().ok()?;
        let (scheme, rest) = v.split_once(' ')?;
        return scheme.eq_ignore_ascii_case("bearer").then(|| rest.trim());
    }
    parts
        .headers
        .get("x-boarddo-token")?
        .to_str()
        .ok()
        .map(str::trim)
}

impl FromRequestParts<SharedState> for AuthPrincipal {
    type Rejection = AuthRejection;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &SharedState,
    ) -> Result<Self, Self::Rejection> {
        let token = bearer(parts).ok_or(AuthRejection("missing API token"))?;
        if token.is_empty() {
            return Err(AuthRejection("missing API token"));
        }
        state
            .auth
            .principal_for(token)
            .map(|p| AuthPrincipal(p.to_string()))
            .ok_or(AuthRejection("invalid API token"))
    }
}

/// Route-level guard used by routers whose handlers do not extract
/// `AuthPrincipal` themselves. Returns 401 without a valid token.
pub async fn require_auth(
    State(state): State<SharedState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if request.extensions().get::<AuthPrincipal>().is_some() {
        return next.run(request).await;
    }
    let mut parts = request.into_parts();
    match AuthPrincipal::from_request_parts(&mut parts.0, &state).await {
        Ok(principal) => {
            let mut request = axum::extract::Request::from_parts(parts.0, parts.1);
            request.extensions_mut().insert(principal);
            next.run(request).await
        }
        Err(rejection) => rejection.into_response(),
    }
}

/// Authenticate a WebSocket upgrade from `?token=` / `Sec-WebSocket-Protocol`.
pub fn authenticate_ws(parts: &Parts, state: &SharedState) -> Result<AuthPrincipal, AuthRejection> {
    state
        .auth
        .principal_from_ws(parts)
        .ok_or(AuthRejection("missing or invalid API token"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_tokens_to_principals() {
        let a = ApiAuth::empty()
            .with_token("user", "owner-token-0123456789abcdef")
            .unwrap()
            .with_token("agent", "agent-token-0123456789abcdef")
            .unwrap();
        assert_eq!(
            a.principal_for("owner-token-0123456789abcdef"),
            Some("user")
        );
        assert_eq!(
            a.principal_for("agent-token-0123456789abcdef"),
            Some("agent")
        );
        assert_eq!(a.principal_for("nope"), None);
        assert_eq!(a.principal_for(""), None);
    }

    #[test]
    fn refuses_weak_or_duplicate_tokens() {
        assert!(ApiAuth::empty().with_token("user", "short").is_err());
        assert!(
            ApiAuth::empty()
                .with_token("bad principal", "x".repeat(30).as_str())
                .is_err()
        );
        let t = "same-token-0123456789abcdef";
        assert!(
            ApiAuth::empty()
                .with_token("a", t)
                .unwrap()
                .with_token("b", t)
                .is_err()
        );
    }

    #[test]
    fn token_file_is_reused_and_private() {
        let dir = std::env::temp_dir().join(format!("boarddo-auth-{}", uuid::Uuid::new_v4()));
        let t1 = load_or_create_token_file(&dir).unwrap();
        let t2 = load_or_create_token_file(&dir).unwrap();
        assert_eq!(t1, t2);
        assert_eq!(t1.len(), 64);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(TOKEN_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn parts_with_uri(uri: &str, proto: Option<&str>) -> Parts {
        let mut b = axum::http::Request::builder().uri(uri);
        if let Some(p) = proto {
            b = b.header("sec-websocket-protocol", p);
        }
        b.body(()).unwrap().into_parts().0
    }

    #[test]
    fn ws_auth_from_query_and_subprotocol() {
        let auth = ApiAuth::empty()
            .with_token("user", "owner-token-0123456789abcdef")
            .unwrap();
        let ok = auth
            .principal_from_ws(&parts_with_uri(
                "/ws?token=owner-token-0123456789abcdef",
                None,
            ))
            .unwrap();
        assert!(ok.is_owner());
        let ok = auth
            .principal_from_ws(&parts_with_uri(
                "/ws",
                Some("boarddo.owner-token-0123456789abcdef"),
            ))
            .unwrap();
        assert!(ok.is_owner());
        assert!(
            auth.principal_from_ws(&parts_with_uri("/ws", None))
                .is_none(),
            "no token must be rejected"
        );
        assert!(
            auth.principal_from_ws(&parts_with_uri("/ws?token=wrong", None))
                .is_none()
        );
    }
}
