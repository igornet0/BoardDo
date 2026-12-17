//! Telegram outreach API — campaigns, communities, leads, drafts, delivery.
//!
//! Every route is owner-only except the inbound Bot API webhook, which is
//! authenticated by the per-connection `X-Telegram-Bot-Api-Secret-Token`.

use axum::Json;
use axum::Router;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, patch, post};
use boarddo_shared::connection::UpdateConnectionRequest;
use boarddo_shared::v2::{DraftStatus, OutreachStage};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::auth::{AuthPrincipal, ct_eq, digest};
use crate::outreach::service::{self, OutreachError};
use crate::outreach::{campaigns, drafts, inbound, leads};
use crate::state::SharedState;

/// JSON error body `{code, message, details?}` so policy refusals (e.g.
/// `consent_required` with alternatives) reach the client intact.
type ApiError = (StatusCode, Json<Value>);
type ApiResult<T> = Result<Json<T>, ApiError>;

/// Outreach payloads are small; the webhook route is unauthenticated until
/// the secret check, so keep the limit tight.
const BODY_LIMIT: usize = 1024 * 1024;
const SECRET_HEADER: &str = "x-telegram-bot-api-secret-token";
const DEFAULT_ERROR_LIMIT: u32 = 50;
const MAX_ERROR_LIMIT: u32 = 500;

/// Public part of the outreach API: the inbound Telegram webhook only
/// (authenticated by the per-connection secret header).
pub fn public_router() -> Router<SharedState> {
    Router::new()
        .route("/outreach/webhook/{connection_id}", post(inbound_webhook))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
}

/// Owner-only outreach API. The router-level guard rejects missing/invalid
/// tokens with 401 before the handlers' own `owner()` checks (403).
pub fn router(state: SharedState) -> Router<SharedState> {
    Router::new()
        .route(
            "/outreach/campaigns",
            post(create_campaign).get(list_campaigns),
        )
        .route(
            "/outreach/campaigns/{id}",
            get(get_campaign).patch(update_campaign),
        )
        .route(
            "/outreach/campaigns/{id}/communities",
            post(add_communities).get(list_communities),
        )
        .route(
            "/outreach/campaigns/{id}/posts",
            post(add_posts).get(list_posts),
        )
        .route(
            "/outreach/campaigns/{id}/leads",
            get(list_leads).post(upsert_lead),
        )
        .route("/outreach/campaigns/{id}/drafts", get(list_drafts))
        .route("/outreach/campaigns/{id}/metrics", get(metrics))
        .route("/outreach/campaigns/{id}/errors", get(list_errors))
        .route("/outreach/communities/{id}", patch(update_community))
        .route(
            "/outreach/leads/{id}",
            get(get_lead).patch(correct_lead).delete(delete_lead),
        )
        .route("/outreach/leads/{id}/qualify", post(qualify_lead))
        .route("/outreach/leads/{id}/crm", post(update_lead_crm))
        .route("/outreach/drafts", post(create_draft))
        .route("/outreach/drafts/{id}/approve", post(approve_draft))
        .route("/outreach/drafts/{id}/reject", post(reject_draft))
        .route("/outreach/drafts/{id}/send", post(send_draft))
        .route("/outreach/connections/{id}/poll", post(poll_connection))
        .route(
            "/outreach/connections/{id}/webhook",
            post(register_webhook).delete(remove_webhook),
        )
        .layer(axum::middleware::from_fn_with_state(
            state,
            crate::auth::require_auth,
        ))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
}

// ── helpers ─────────────────────────────────────────────────────────────────

fn status_for(code: &str) -> StatusCode {
    match code {
        "not_found" => StatusCode::NOT_FOUND,
        "invalid_input" => StatusCode::BAD_REQUEST,
        "forbidden" => StatusCode::FORBIDDEN,
        "internal" => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::CONFLICT,
    }
}

fn err(e: OutreachError) -> ApiError {
    let status = status_for(&e.code);
    (
        status,
        Json(serde_json::to_value(&e).unwrap_or_else(|_| json!({ "code": e.code }))),
    )
}

fn owner(p: &AuthPrincipal) -> Result<&str, ApiError> {
    service::require_owner(p.as_str(), "the outreach API").map_err(err)?;
    Ok(p.as_str())
}

fn ok<T>(r: service::R<T>) -> ApiResult<T> {
    r.map(Json).map_err(err)
}

fn storage<T>(r: anyhow::Result<T>) -> ApiResult<T> {
    ok(r.map_err(OutreachError::from))
}

// ── campaigns ───────────────────────────────────────────────────────────────

async fn create_campaign(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Json(input): Json<campaigns::CampaignInput>,
) -> ApiResult<Value> {
    let actor = owner(&p)?;
    let c = campaigns::create_campaign(&state, input, actor)
        .await
        .map_err(err)?;
    Ok(Json(json!(c)))
}

async fn list_campaigns(p: AuthPrincipal, State(state): State<SharedState>) -> ApiResult<Value> {
    owner(&p)?;
    let list = storage(state.storage.list_outreach_campaigns().await)?.0;
    Ok(Json(json!(list)))
}

async fn get_campaign(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
) -> ApiResult<Value> {
    owner(&p)?;
    let c = service::campaign(&state, id).await.map_err(err)?;
    Ok(Json(json!(c)))
}

async fn update_campaign(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
    Json(patch): Json<campaigns::CampaignPatch>,
) -> ApiResult<Value> {
    let actor = owner(&p)?;
    let c = campaigns::update_campaign(&state, id, patch, actor)
        .await
        .map_err(err)?;
    Ok(Json(json!(c)))
}

// ── communities & posts ─────────────────────────────────────────────────────

#[derive(Deserialize)]
struct CommunitiesBody {
    communities: Vec<campaigns::CommunityInput>,
}

async fn add_communities(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
    Json(body): Json<CommunitiesBody>,
) -> ApiResult<Value> {
    let actor = owner(&p)?;
    ok(campaigns::discover_communities(&state, id, body.communities, actor).await)
}

async fn list_communities(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
) -> ApiResult<Value> {
    owner(&p)?;
    service::campaign(&state, id).await.map_err(err)?;
    let list = storage(state.storage.list_outreach_communities(id).await)?.0;
    Ok(Json(json!(list)))
}

async fn update_community(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
    Json(patch): Json<campaigns::CommunityPatch>,
) -> ApiResult<Value> {
    let actor = owner(&p)?;
    let c = campaigns::update_community(&state, id, patch, actor)
        .await
        .map_err(err)?;
    Ok(Json(json!(c)))
}

#[derive(Deserialize)]
struct PostsBody {
    posts: Vec<campaigns::PostInput>,
}

async fn add_posts(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
    Json(body): Json<PostsBody>,
) -> ApiResult<Value> {
    owner(&p)?;
    ok(campaigns::analyze_public_content(&state, id, body.posts).await)
}

#[derive(Deserialize)]
struct PostsQuery {
    author: Option<String>,
}

async fn list_posts(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
    Query(q): Query<PostsQuery>,
) -> ApiResult<Value> {
    owner(&p)?;
    service::campaign(&state, id).await.map_err(err)?;
    let list = storage(
        state
            .storage
            .list_outreach_posts(id, q.author.as_deref())
            .await,
    )?
    .0;
    Ok(Json(json!(list)))
}

// ── leads ───────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct LeadsQuery {
    stage: Option<String>,
}

async fn list_leads(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
    Query(q): Query<LeadsQuery>,
) -> ApiResult<Value> {
    owner(&p)?;
    let stage = match q.stage.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(s) => Some(
            OutreachStage::parse(s)
                .ok_or_else(|| err(OutreachError::invalid(format!("unknown stage `{s}`"))))?,
        ),
    };
    service::campaign(&state, id).await.map_err(err)?;
    let list = storage(state.storage.list_outreach_leads(id, stage).await)?.0;
    Ok(Json(json!(list)))
}

async fn upsert_lead(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
    Json(input): Json<leads::LeadInput>,
) -> ApiResult<Value> {
    let actor = owner(&p)?;
    ok(leads::upsert_lead(&state, id, input, actor).await)
}

async fn get_lead(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
) -> ApiResult<Value> {
    owner(&p)?;
    let lead = service::lead(&state, id).await.map_err(err)?;
    let events = storage(state.storage.list_outreach_lead_events(id).await)?.0;
    Ok(Json(json!({ "lead": lead, "events": events })))
}

async fn correct_lead(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
    Json(c): Json<leads::LeadCorrection>,
) -> ApiResult<Value> {
    let actor = owner(&p)?;
    let lead = leads::correct_lead(&state, id, c, actor)
        .await
        .map_err(err)?;
    Ok(Json(json!(lead)))
}

#[derive(Deserialize)]
struct DeleteQuery {
    #[serde(default)]
    suppress: bool,
}

async fn delete_lead(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
    Query(q): Query<DeleteQuery>,
) -> ApiResult<Value> {
    let actor = owner(&p)?;
    ok(leads::delete_lead(&state, id, q.suppress, actor).await)
}

async fn qualify_lead(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
) -> ApiResult<Value> {
    let actor = owner(&p)?;
    ok(leads::qualify_lead(&state, id, actor).await)
}

/// `CrmUpdate` minus `lead_id`, which comes from the path.
async fn update_lead_crm(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
    Json(mut body): Json<Value>,
) -> ApiResult<Value> {
    let actor = owner(&p)?;
    let obj = body
        .as_object_mut()
        .ok_or_else(|| err(OutreachError::invalid("body must be a JSON object")))?;
    if let Some(other) = obj.get("lead_id").and_then(Value::as_str) {
        if other != id.to_string() {
            return Err(err(OutreachError::invalid(
                "lead_id in body does not match the path",
            )));
        }
    }
    obj.insert("lead_id".into(), json!(id));
    let update: leads::CrmUpdate = serde_json::from_value(body)
        .map_err(|e| err(OutreachError::invalid(format!("invalid CRM update: {e}"))))?;
    ok(leads::update_lead_crm(&state, update, actor).await)
}

// ── drafts ──────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct DraftsQuery {
    status: Option<String>,
}

async fn list_drafts(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
    Query(q): Query<DraftsQuery>,
) -> ApiResult<Value> {
    owner(&p)?;
    let status = match q.status.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(s) => Some(
            DraftStatus::parse(s)
                .ok_or_else(|| err(OutreachError::invalid(format!("unknown status `{s}`"))))?,
        ),
    };
    service::campaign(&state, id).await.map_err(err)?;
    let list = storage(state.storage.list_outreach_drafts(id, status).await)?.0;
    Ok(Json(json!(list)))
}

async fn create_draft(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Json(input): Json<drafts::DraftInput>,
) -> ApiResult<Value> {
    let actor = owner(&p)?;
    ok(drafts::create_draft(&state, input, actor).await)
}

#[derive(Deserialize, Default)]
struct ApproveBody {
    /// Optional edited text that replaces the draft's text on approval.
    #[serde(default)]
    text: Option<String>,
}

async fn approve_draft(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
    body: Option<Json<ApproveBody>>,
) -> ApiResult<Value> {
    let actor = owner(&p)?;
    let text = body.and_then(|Json(b)| b.text);
    let d = drafts::approve_draft(&state, id, text, actor)
        .await
        .map_err(err)?;
    Ok(Json(json!(d)))
}

#[derive(Deserialize, Default)]
struct RejectBody {
    #[serde(default)]
    reason: Option<String>,
}

async fn reject_draft(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
    body: Option<Json<RejectBody>>,
) -> ApiResult<Value> {
    let actor = owner(&p)?;
    let reason = body.and_then(|Json(b)| b.reason);
    let d = drafts::reject_draft(&state, id, reason, actor)
        .await
        .map_err(err)?;
    Ok(Json(json!(d)))
}

async fn send_draft(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
) -> ApiResult<Value> {
    let actor = owner(&p)?;
    let outcome = drafts::send_draft(&state, id, actor).await.map_err(err)?;
    Ok(Json(json!(outcome)))
}

// ── metrics & errors ────────────────────────────────────────────────────────

async fn metrics(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
) -> ApiResult<Value> {
    owner(&p)?;
    ok(service::metrics(&state, id).await)
}

#[derive(Deserialize)]
struct ErrorsQuery {
    limit: Option<u32>,
}

async fn list_errors(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
    Query(q): Query<ErrorsQuery>,
) -> ApiResult<Value> {
    owner(&p)?;
    service::campaign(&state, id).await.map_err(err)?;
    let limit = q
        .limit
        .unwrap_or(DEFAULT_ERROR_LIMIT)
        .clamp(1, MAX_ERROR_LIMIT);
    let list = storage(state.storage.list_outreach_errors(id, limit).await)?.0;
    Ok(Json(json!(list)))
}

// ── connections: polling & webhook ──────────────────────────────────────────

async fn poll_connection(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
) -> ApiResult<Value> {
    owner(&p)?;
    let mut report = inbound::poll_connection(&state, id).await.map_err(err)?;
    // Visible daily-cap headroom: sends (and live reservations) in the last 24h.
    let sent = storage(
        state
            .storage
            .outreach_sends_last_day(id, chrono::Utc::now())
            .await,
    )?
    .0;
    if let Some(obj) = report.as_object_mut() {
        obj.insert("sends_last_24h".into(), json!(sent));
    }
    Ok(Json(report))
}

fn webhook_secret(credentials: &Value) -> Option<String> {
    credentials
        .get("webhook_secret")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Persists `config.webhook` (keeps name, type, enabled and the secret).
async fn set_webhook_flag(state: &SharedState, id: Uuid, on: bool) -> Result<(), ApiError> {
    let conn = storage(state.connections.get(id).await)?
        .0
        .ok_or_else(|| err(OutreachError::not_found("connection", id)))?;
    let mut config = if conn.config.is_object() {
        conn.config
    } else {
        json!({})
    };
    config["webhook"] = json!(on);
    let req = UpdateConnectionRequest {
        name: conn.name,
        connection_type: conn.connection_type,
        config,
        secret: None,
        enabled: conn.enabled,
    };
    let _updated = storage(state.connections.update(id, req).await)?;
    Ok(())
}

#[derive(Deserialize)]
struct RegisterWebhookBody {
    /// Public https origin of this backend, e.g. `https://boarddo.example.com`.
    base_url: String,
}

async fn register_webhook(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
    Json(body): Json<RegisterWebhookBody>,
) -> ApiResult<Value> {
    owner(&p)?;
    let base = body.base_url.trim().trim_end_matches('/');
    if !base.starts_with("https://") || base.len() <= "https://".len() {
        return Err(err(OutreachError::invalid(
            "base_url must be an https:// URL",
        )));
    }
    service::check_telegram_connection(&state, id)
        .await
        .map_err(err)?;
    let (resolved, bot) = service::bot_for(&state, id).await.map_err(err)?;
    let secret = webhook_secret(&resolved.credentials).ok_or_else(|| {
        err(OutreachError::blocked(
            "webhook_secret_missing",
            "set credentials.webhook_secret on the connection before registering a webhook",
        ))
    })?;
    // Validate the token first so a bad token fails before Telegram stores a URL.
    let me = match bot.get_me().await {
        Ok(me) => me,
        Err(e) => {
            let msg = bot.redact(&e.to_string());
            let _ = state
                .storage
                .log_outreach_error(None, Some(id), e.kind(), &msg)
                .await;
            return Err(err(OutreachError::blocked(e.kind(), msg)));
        }
    };
    let bot_username = me.get("username").cloned().unwrap_or(Value::Null);
    let url = format!("{base}/api/outreach/webhook/{id}");
    if let Err(e) = bot.set_webhook(&url, &secret).await {
        let msg = bot.redact(&e.to_string());
        let _ = state
            .storage
            .log_outreach_error(None, Some(id), e.kind(), &msg)
            .await;
        return Err(err(OutreachError::blocked(e.kind(), msg)));
    }
    set_webhook_flag(&state, id, true).await?;
    Ok(Json(
        json!({ "ok": true, "webhook": true, "url": url, "bot_username": bot_username }),
    ))
}

async fn remove_webhook(
    p: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
) -> ApiResult<Value> {
    owner(&p)?;
    service::check_telegram_connection(&state, id)
        .await
        .map_err(err)?;
    let (_, bot) = service::bot_for(&state, id).await.map_err(err)?;
    if let Err(e) = bot.delete_webhook().await {
        let msg = bot.redact(&e.to_string());
        let _ = state
            .storage
            .log_outreach_error(None, Some(id), e.kind(), &msg)
            .await;
        return Err(err(OutreachError::blocked(e.kind(), msg)));
    }
    set_webhook_flag(&state, id, false).await?;
    Ok(Json(json!({ "ok": true, "webhook": false })))
}

/// Telegram Bot API webhook delivery. No owner token: Telegram authenticates
/// with the secret registered via `setWebhook`, compared in constant time.
async fn inbound_webhook(
    State(state): State<SharedState>,
    Path(connection_id): Path<Uuid>,
    headers: HeaderMap,
    Json(update): Json<Value>,
) -> ApiResult<Value> {
    let forbidden = || err(OutreachError::forbidden("webhook secret mismatch"));
    let (resolved, _) = service::bot_for(&state, connection_id).await.map_err(|e| {
        // Do not reveal whether the connection exists to unauthenticated callers.
        if e.code == "not_found" {
            forbidden()
        } else {
            err(e)
        }
    })?;
    if !service::webhook_mode(&resolved.config) {
        return Err(err(OutreachError::blocked(
            "not_webhook_mode",
            "connection is in polling mode",
        )));
    }
    let expected = webhook_secret(&resolved.credentials).ok_or_else(forbidden)?;
    let given = headers
        .get(SECRET_HEADER)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(forbidden)?;
    if !ct_eq(&digest(given), &digest(&expected)) {
        return Err(forbidden());
    }
    match inbound::process_update(&state, connection_id, &update).await {
        Ok(v) => Ok(Json(v)),
        // Retrying helps only for internal failures; a rejected update would
        // be redelivered forever, so acknowledge it (already logged/counted).
        Err(e) if e.code == "internal" => Err(err(e)),
        Err(e) => Ok(Json(json!({ "ok": false, "error": e }))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_map_to_statuses() {
        assert_eq!(status_for("not_found"), StatusCode::NOT_FOUND);
        assert_eq!(status_for("invalid_input"), StatusCode::BAD_REQUEST);
        assert_eq!(status_for("forbidden"), StatusCode::FORBIDDEN);
        assert_eq!(status_for("internal"), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(status_for("consent_required"), StatusCode::CONFLICT);
    }

    #[test]
    fn webhook_secret_requires_non_empty_value() {
        assert_eq!(
            webhook_secret(&json!({ "webhook_secret": " s3 " })).as_deref(),
            Some("s3")
        );
        assert!(webhook_secret(&json!({ "webhook_secret": "  " })).is_none());
        assert!(webhook_secret(&json!({})).is_none());
    }
}
