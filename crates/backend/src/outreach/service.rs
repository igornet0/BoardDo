//! Telegram outreach engine: shared errors, helpers, CRM sync and metrics.
//!
//! Business operations live in the sibling modules (`campaigns`, `leads`,
//! `drafts`, `inbound`). The owner API and the agent tools call the same
//! functions, so every consent / rate / approval gate applies to both.

use chrono::Utc;
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use boarddo_shared::v2::{
    Lead, LeadEvent, LeadStage, OWNER_PRINCIPAL, OutreachCampaign, OutreachCommunity,
    OutreachDraft, OutreachLead, OutreachStage, normalize_username, valid_username,
};

use crate::connections::{ConnectionProvider, ResolvedConnection};
use crate::outreach::bot_api::BotApi;
use crate::state::SharedState;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OutreachError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl OutreachError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: None,
        }
    }
    pub fn not_found(what: &str, id: impl std::fmt::Display) -> Self {
        Self::new("not_found", format!("{what} {id} not found"))
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid_input", message)
    }
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new("forbidden", message)
    }
    /// A policy gate refused the operation (consent, rate limit, state, …).
    pub fn blocked(code: &str, message: impl Into<String>) -> Self {
        Self::new(code, message)
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new("internal", message)
    }
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }
}

impl std::fmt::Display for OutreachError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl From<anyhow::Error> for OutreachError {
    fn from(e: anyhow::Error) -> Self {
        tracing::error!(error = %format!("{e:#}"), "outreach storage error");
        Self::internal("storage error")
    }
}

pub type R<T> = Result<T, OutreachError>;

/// Deterministic id for idempotent operations (`scope` + caller key).
pub fn derived_id(scope: Uuid, key: &str) -> Uuid {
    let mut h = Sha256::new();
    h.update(scope.as_bytes());
    h.update(key.as_bytes());
    let digest = h.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

pub fn is_owner(actor: &str) -> bool {
    actor == OWNER_PRINCIPAL
}

pub fn require_owner(actor: &str, what: &str) -> R<()> {
    if is_owner(actor) {
        Ok(())
    } else {
        Err(OutreachError::forbidden(format!(
            "{what} is reserved for the owner"
        )))
    }
}

pub async fn campaign(state: &SharedState, id: Uuid) -> R<OutreachCampaign> {
    state
        .storage
        .get_outreach_campaign(id)
        .await?
        .ok_or_else(|| OutreachError::not_found("campaign", id))
}

pub async fn lead(state: &SharedState, id: Uuid) -> R<OutreachLead> {
    state
        .storage
        .get_outreach_lead(id)
        .await?
        .ok_or_else(|| OutreachError::not_found("lead", id))
}

pub async fn draft(state: &SharedState, id: Uuid) -> R<OutreachDraft> {
    state
        .storage
        .get_outreach_draft(id)
        .await?
        .ok_or_else(|| OutreachError::not_found("draft", id))
}

pub async fn community(state: &SharedState, id: Uuid) -> R<OutreachCommunity> {
    state
        .storage
        .get_outreach_community(id)
        .await?
        .ok_or_else(|| OutreachError::not_found("community", id))
}

/// Appends to the lead's history (audit trail of every change and message).
pub async fn event(
    state: &SharedState,
    lead_id: Uuid,
    kind: &str,
    detail: Value,
    actor: &str,
) -> R<()> {
    let e = LeadEvent {
        id: Uuid::now_v7(),
        lead_id,
        kind: kind.to_string(),
        detail,
        actor: actor.to_string(),
        at: Utc::now(),
    };
    state.storage.add_outreach_lead_event(&e).await?;
    Ok(())
}

/// Saves the lead and mirrors it into the marketing CRM.
pub async fn persist(
    state: &SharedState,
    campaign: &OutreachCampaign,
    lead: &mut OutreachLead,
) -> R<()> {
    lead.updated_at = Utc::now();
    sync_crm(state, campaign, lead).await;
    state.storage.save_outreach_lead(lead).await?;
    Ok(())
}

/// Moves the lead forward when the stage graph allows it; returns whether it moved.
pub fn advance(lead: &mut OutreachLead, to: OutreachStage) -> bool {
    if lead.stage != to && lead.stage.can_move_to(to) {
        lead.stage = to;
        true
    } else {
        false
    }
}

pub async fn lead_by_username(
    state: &SharedState,
    campaign_id: Uuid,
    username: &str,
) -> R<Option<OutreachLead>> {
    let wanted = normalize_username(username);
    if wanted.is_empty() {
        return Ok(None);
    }
    Ok(state
        .storage
        .list_outreach_leads(campaign_id, None)
        .await?
        .into_iter()
        .find(|l| {
            l.username.as_deref().map(normalize_username).as_deref() == Some(wanted.as_str())
        }))
}

/// `https://t.me/<handle>/<post id>` (also `t.me/s/…`, `telegram.me`).
/// Private `t.me/c/…` links are refused: they are not public content.
pub fn parse_post_link(raw: &str) -> Result<(String, i64), String> {
    let s = raw.trim();
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s);
    let rest = rest.strip_prefix("www.").unwrap_or(rest);
    let path = rest
        .strip_prefix("t.me/")
        .or_else(|| rest.strip_prefix("telegram.me/"))
        .ok_or_else(|| "expected a https://t.me/<handle>/<post id> link".to_string())?;
    let path = path.split(['?', '#']).next().unwrap_or("");
    let mut parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    if parts.first() == Some(&"s") {
        parts.remove(0);
    }
    if parts.first() == Some(&"c") {
        return Err("private chat links (t.me/c/…) are not public content".into());
    }
    if parts.len() != 2 {
        return Err("expected a https://t.me/<handle>/<post id> link".into());
    }
    if !valid_username(parts[0]) {
        return Err(format!("`{}` is not a valid public handle", parts[0]));
    }
    let id: i64 = parts[1]
        .parse()
        .map_err(|_| "post id must be a number".to_string())?;
    if id <= 0 {
        return Err("post id must be positive".into());
    }
    Ok((normalize_username(parts[0]), id))
}

pub fn webhook_mode(config: &Value) -> bool {
    config
        .get("webhook")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Checks a connection is an enabled `telegram` connection.
pub async fn check_telegram_connection(state: &SharedState, id: Uuid) -> R<()> {
    let conn = state
        .storage
        .get_connection(id)
        .await?
        .ok_or_else(|| OutreachError::not_found("connection", id))?;
    if conn.connection_type != "telegram" {
        return Err(OutreachError::invalid(format!(
            "connection {id} is `{}`, expected `telegram`",
            conn.connection_type
        )));
    }
    if !conn.enabled {
        return Err(OutreachError::blocked(
            "connection_disabled",
            format!("connection {id} is disabled"),
        ));
    }
    Ok(())
}

/// Resolves the bot behind a connection (token stays inside `BotApi`).
pub async fn bot_for(state: &SharedState, connection_id: Uuid) -> R<(ResolvedConnection, BotApi)> {
    let key = connection_id.to_string();
    let public = state
        .connections
        .get_public(&key)
        .await
        .map_err(|e| OutreachError::blocked("connection_error", e))?
        .ok_or_else(|| OutreachError::not_found("connection", connection_id))?;
    if !public.enabled {
        return Err(OutreachError::blocked(
            "connection_disabled",
            format!("connection {connection_id} is disabled"),
        ));
    }
    let resolved = state
        .connections
        .resolve(&key)
        .await
        .map_err(|e| OutreachError::blocked("connection_error", e))?;
    let bot = BotApi::from_connection(&resolved)
        .map_err(|e| OutreachError::blocked("connection_error", e.to_string()))?;
    Ok((resolved, bot))
}

fn crm_stage(stage: OutreachStage) -> LeadStage {
    match stage {
        OutreachStage::Discovered | OutreachStage::Contacted | OutreachStage::Replied => {
            LeadStage::Cold
        }
        OutreachStage::Qualified => LeadStage::Qualified,
        OutreachStage::Interested => LeadStage::Interested,
        OutreachStage::Converted => LeadStage::Converted,
        OutreachStage::Rejected => LeadStage::Lost,
    }
}

/// Mirrors the lead into the marketing CRM when the campaign is tied to a
/// goal run. A CRM failure is logged, never fails the outreach operation.
pub async fn sync_crm(state: &SharedState, campaign: &OutreachCampaign, lead: &mut OutreachLead) {
    let (Some(goal_id), Some(run_id)) = (campaign.goal_id, campaign.run_id) else {
        return;
    };
    if let Err(e) = sync_crm_inner(state, goal_id, run_id, campaign, lead).await {
        tracing::warn!(lead = %lead.id, error = %format!("{e:#}"), "outreach crm sync failed");
        let _ = state
            .storage
            .log_outreach_error(
                Some(campaign.id),
                campaign.connection_id,
                "crm_sync",
                &format!("{e:#}"),
            )
            .await;
    }
}

async fn sync_crm_inner(
    state: &SharedState,
    goal_id: Uuid,
    run_id: Uuid,
    campaign: &OutreachCampaign,
    lead: &mut OutreachLead,
) -> anyhow::Result<()> {
    let now = Utc::now();
    let chat_key = format!("outreach:{}", lead.id);
    let mut metadata = Map::new();
    metadata.insert("outreach_campaign_id".into(), json!(campaign.id));
    metadata.insert("outreach_lead_id".into(), json!(lead.id));
    metadata.insert("outreach_stage".into(), json!(lead.stage.as_str()));
    metadata.insert("consent".into(), json!(lead.consent.as_str()));
    let mut reasons = Vec::new();
    if !lead.explanation.is_empty() {
        reasons.push(lead.explanation.clone());
    }
    reasons.extend(
        lead.evidence
            .iter()
            .map(|e| format!("{} — {}", e.criterion, e.source)),
    );

    let mut existing = match lead.crm_lead_id {
        Some(id) => state.storage.get_lead(id).await?,
        None => None,
    };
    if existing.is_none() {
        existing = state.storage.find_lead_by_chat(run_id, &chat_key).await?;
    }
    match existing {
        Some(mut crm) => {
            crm.stage = crm_stage(lead.stage);
            crm.score = lead.score as i32;
            crm.score_reasons = reasons;
            crm.source_reference = Some(lead.source_link.clone());
            crm.last_activity_at = now;
            crm.metadata.extend(metadata);
            state.storage.update_lead(&crm).await?;
            lead.crm_lead_id = Some(crm.id);
        }
        None => {
            let crm = Lead {
                id: Uuid::now_v7(),
                goal_id,
                run_id,
                campaign_id: None,
                experiment_id: None,
                source: "telegram_outreach".into(),
                source_reference: Some(lead.source_link.clone()),
                chat_id: Some(chat_key),
                account_id: None,
                stage: crm_stage(lead.stage),
                score: lead.score as i32,
                score_reasons: reasons,
                first_seen_at: lead.created_at,
                last_activity_at: now,
                metadata,
                simulated: false,
            };
            state.storage.insert_lead(&crm).await?;
            lead.crm_lead_id = Some(crm.id);
        }
    }
    Ok(())
}

/// Erasure: the CRM row is kept for aggregate counts but stripped of
/// everything that pointed back to the person.
pub async fn scrub_crm(state: &SharedState, lead: &OutreachLead) -> R<()> {
    let Some(id) = lead.crm_lead_id else {
        return Ok(());
    };
    if let Some(mut crm) = state.storage.get_lead(id).await? {
        crm.metadata = Map::from_iter([("outreach_erased".to_string(), json!(true))]);
        crm.source_reference = None;
        crm.score_reasons = Vec::new();
        crm.stage = LeadStage::Lost;
        crm.last_activity_at = Utc::now();
        state.storage.update_lead(&crm).await?;
    }
    Ok(())
}

pub async fn metrics(state: &SharedState, campaign_id: Uuid) -> R<Value> {
    let c = campaign(state, campaign_id).await?;
    let m = state.storage.outreach_metrics(&c).await?;
    let leads = state.storage.list_outreach_leads(c.id, None).await?;
    let mut stages = Map::new();
    for s in OutreachStage::ALL {
        stages.insert(
            s.as_str().into(),
            json!(leads.iter().filter(|l| l.stage == s).count()),
        );
    }
    let crm_linked = leads.iter().filter(|l| l.crm_lead_id.is_some()).count();
    Ok(json!({
        "campaign_id": c.id,
        "metrics": m,
        "stages": stages,
        "crm_linked": crm_linked,
    }))
}
