use axum::Json;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::HeaderMap;
use axum::http::StatusCode;
use boarddo_shared::RunWorkflowResponse;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::auth::ct_eq;
use crate::state::SharedState;
use crate::triggers::{Trigger, TriggerContext, WebhookTriggerIngress};

/// Header carrying the per-workflow webhook secret.
pub const SECRET_HEADER: &str = "x-webhook-secret";
/// Alternative signature header: `sha256=<hex sha256(secret + "." + body)>`.
pub const SIGNATURE_HEADER: &str = "x-boarddo-signature";

/// Verify a webhook caller.
///
/// `expected` is the secret stored in `<data_dir>/webhooks.key` for the
/// workflow. The caller may present it as `X-Webhook-Secret`, or as
/// `X-BoardDo-Signature: sha256=<hex(sha256(secret + "." + raw_body))>`.
/// Comparison is constant-time. A missing stored secret is a refusal, never a
/// bypass.
pub fn verify_secret(
    expected: Option<&str>,
    headers: &axum::http::HeaderMap,
    raw_body: &[u8],
) -> Result<(), &'static str> {
    let Some(expected) = expected.filter(|s| !s.is_empty()) else {
        return Err("webhook secret is not configured for this workflow");
    };
    if let Some(given) = headers
        .get(SECRET_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if ct_eq(&crate::auth::digest(given), &crate::auth::digest(expected)) {
            return Ok(());
        }
        return Err("webhook secret mismatch");
    }
    if let Some(sig) = headers
        .get(SIGNATURE_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .and_then(|s| s.strip_prefix("sha256="))
    {
        let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
        sha2::Digest::update(&mut hasher, expected.as_bytes());
        sha2::Digest::update(&mut hasher, b".");
        sha2::Digest::update(&mut hasher, raw_body);
        let computed = hex::encode(sha2::Digest::finalize(hasher));
        if ct_eq(&crate::auth::digest(sig), &crate::auth::digest(&computed)) {
            return Ok(());
        }
        return Err("webhook signature mismatch");
    }
    Err("missing webhook secret")
}

/// `POST /api/webhooks/:workflow_id` — fire workflows that contain `trigger.webhook`.
///
/// Public route (no API token): callers prove knowledge of the per-workflow
/// webhook secret. Without a secret the workflow can never be triggered.
pub async fn webhook(
    State(state): State<SharedState>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    Path(workflow_id): Path<Uuid>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<RunWorkflowResponse>, (StatusCode, String)> {
    if !state.rate_limiter.check(&format!("webhook:{peer}")) {
        return Err((StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded".into()));
    }

    let raw = body.to_vec();
    let payload: Value = if raw.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&raw)
            .map_err(|_| (StatusCode::BAD_REQUEST, "invalid JSON body".to_string()))?
    };

    let wf = state
        .storage
        .get_workflow(workflow_id)
        .await
        .map_err(internal)?
        .ok_or((StatusCode::NOT_FOUND, "workflow not found".into()))?;

    // Do not reveal whether the workflow has a secret or what it is.
    let expected = state.webhook_secret(workflow_id);
    if let Err(reason) = verify_secret(expected.as_deref(), &headers, &raw) {
        tracing::warn!(%workflow_id, reason, "webhook rejected");
        return Err((StatusCode::FORBIDDEN, "invalid webhook secret".into()));
    }

    if state.runtime.is_accepting(workflow_id) {
        return state
            .runtime
            .dispatch(
                &state,
                crate::runtime::RuntimeEvent {
                    workflow_id,
                    source: crate::runtime::RuntimeEventSource::Webhook,
                    payload,
                    schedule_node_id: None,
                },
            )
            .await
            .and_then(|opt| {
                opt.ok_or_else(|| anyhow::anyhow!("runtime skipped webhook (busy or stopping)"))
            })
            .map(Json)
            .map_err(|err| {
                let msg = err.to_string();
                if msg.contains("no `trigger.webhook`")
                    || msg.starts_with("Workflow validation failed")
                    || msg.contains("skipped")
                {
                    (StatusCode::BAD_REQUEST, msg)
                } else {
                    internal(err)
                }
            });
    }

    let ingress = WebhookTriggerIngress;

    ingress
        .fire(&state, &wf, TriggerContext::webhook(payload))
        .await
        .map(Json)
        .map_err(|err| {
            let msg = err.to_string();
            if msg.contains("no `trigger.webhook`") || msg.starts_with("Workflow validation failed")
            {
                (StatusCode::BAD_REQUEST, msg)
            } else {
                internal(err)
            }
        })
}

fn internal(err: anyhow::Error) -> (StatusCode, String) {
    tracing::error!(error = %err, "internal error");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal server error".to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;

    fn headers(name: &'static str, value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(name, value.parse().unwrap());
        h
    }

    #[test]
    fn rejects_missing_or_unconfigured_secret() {
        let h = HeaderMap::new();
        assert!(verify_secret(None, &h, b"{}").is_err());
        assert!(verify_secret(Some(""), &h, b"{}").is_err());
        assert!(verify_secret(Some("s3cret-value-0123456789"), &h, b"{}").is_err());
    }

    #[test]
    fn accepts_matching_secret_header() {
        let secret = "s3cret-value-0123456789";
        assert!(verify_secret(Some(secret), &headers(SECRET_HEADER, secret), b"{}").is_ok());
        assert!(verify_secret(Some(secret), &headers(SECRET_HEADER, "wrong"), b"{}").is_err());
    }

    #[test]
    fn accepts_valid_hmac_signature_and_rejects_tampered_body() {
        let secret = "s3cret-value-0123456789";
        let body = br#"{"a":1}"#;
        let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
        sha2::Digest::update(&mut hasher, secret.as_bytes());
        sha2::Digest::update(&mut hasher, b".");
        sha2::Digest::update(&mut hasher, body);
        let sig = format!("sha256={}", hex::encode(sha2::Digest::finalize(hasher)));
        let h = headers(SIGNATURE_HEADER, &sig);
        assert!(verify_secret(Some(secret), &h, body).is_ok());
        assert!(verify_secret(Some(secret), &h, br#"{"a":2}"#).is_err());
        assert!(verify_secret(Some("another-secret-0123456789"), &h, body).is_err());
    }
}
