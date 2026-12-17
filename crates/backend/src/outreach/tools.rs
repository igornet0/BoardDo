//! Agent-facing outreach tools. The agent can research, register leads,
//! qualify, draft and send *approved* drafts; it cannot create campaigns or
//! approve drafts (owner-only, enforced in the service layer as well).

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use boarddo_shared::v2::{AGENT_PRINCIPAL, ConsentStatus};

use super::campaigns::{CommunityInput, PostInput, analyze_public_content, discover_communities};
use super::drafts::{DraftInput, create_draft, send_draft};
use super::inbound::poll_connection;
use super::leads::{CrmUpdate, LeadInput, qualify_lead, update_lead_crm, upsert_lead};
use super::service::{OutreachError, R, metrics};
use crate::state::SharedState;

/// Upper bound for `leads.qualify` over a whole campaign.
pub const MAX_QUALIFY_BATCH: usize = 100;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DiscoverArgs {
    campaign_id: Uuid,
    communities: Vec<CommunityInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnalyzeArgs {
    campaign_id: Uuid,
    posts: Vec<PostInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QualifyArgs {
    #[serde(default)]
    lead_id: Option<Uuid>,
    #[serde(default)]
    campaign_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DraftIdArgs {
    draft_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConnectionArgs {
    connection_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CampaignArgs {
    campaign_id: Uuid,
}

fn parse<T: DeserializeOwned>(config: &Value) -> R<T> {
    serde_json::from_value(config.clone())
        .map_err(|e| OutreachError::invalid(format!("bad config: {e}")))
}

fn render(e: OutreachError) -> String {
    match e.details {
        Some(d) => format!("{}: {} {}", e.code, e.message, d),
        None => format!("{}: {}", e.code, e.message),
    }
}

async fn qualify(state: &SharedState, args: QualifyArgs) -> R<Value> {
    match (args.lead_id, args.campaign_id) {
        (Some(id), None) => qualify_lead(state, id, AGENT_PRINCIPAL).await,
        (None, Some(cid)) => {
            super::service::campaign(state, cid).await?;
            let leads = state.storage.list_outreach_leads(cid, None).await?;
            let mut results = Vec::new();
            let mut skipped = 0usize;
            let eligible = leads
                .into_iter()
                .filter(|l| l.consent != ConsentStatus::OptedOut);
            for l in eligible.take(MAX_QUALIFY_BATCH) {
                match qualify_lead(state, l.id, AGENT_PRINCIPAL).await {
                    Ok(v) => results.push(v),
                    Err(e) => {
                        skipped += 1;
                        results.push(json!({ "lead_id": l.id, "error": e }));
                    }
                }
            }
            Ok(
                json!({ "campaign_id": cid, "qualified": results.len() - skipped, "failed": skipped, "results": results }),
            )
        }
        _ => Err(OutreachError::invalid(
            "pass exactly one of lead_id or campaign_id",
        )),
    }
}

async fn run(state: &SharedState, type_id: &str, config: &Value) -> R<Value> {
    let actor = AGENT_PRINCIPAL;
    match type_id {
        "telegram.discover_communities" => {
            let a: DiscoverArgs = parse(config)?;
            discover_communities(state, a.campaign_id, a.communities, actor).await
        }
        "telegram.analyze_public_content" => {
            let a: AnalyzeArgs = parse(config)?;
            analyze_public_content(state, a.campaign_id, a.posts).await
        }
        "leads.create_or_update" => {
            let mut map: Map<String, Value> = match config {
                Value::Object(m) => m.clone(),
                _ => return Err(OutreachError::invalid("config must be an object")),
            };
            let campaign_id: Uuid = map
                .remove("campaign_id")
                .ok_or_else(|| OutreachError::invalid("campaign_id is required"))
                .and_then(|v| parse(&v))?;
            let input: LeadInput = parse(&Value::Object(map))?;
            upsert_lead(state, campaign_id, input, actor).await
        }
        "leads.qualify" => qualify(state, parse(config)?).await,
        "telegram.create_message_draft" => {
            let input: DraftInput = parse(config)?;
            create_draft(state, input, actor).await
        }
        "telegram.send_message" => {
            let a: DraftIdArgs = parse(config)?;
            let out = send_draft(state, a.draft_id, actor).await?;
            Ok(serde_json::to_value(out).map_err(|e| OutreachError::internal(e.to_string()))?)
        }
        "telegram.process_incoming" => {
            let a: ConnectionArgs = parse(config)?;
            poll_connection(state, a.connection_id).await
        }
        "crm.update_lead" => {
            let u: CrmUpdate = parse(config)?;
            update_lead_crm(state, u, actor).await
        }
        "crm.get_outreach_metrics" => {
            let a: CampaignArgs = parse(config)?;
            metrics(state, a.campaign_id).await
        }
        other => Err(OutreachError::invalid(format!(
            "unknown outreach tool `{other}`"
        ))),
    }
}

/// Executes one outreach tool call as the agent principal.
pub async fn execute(state: &SharedState, type_id: &str, config: &Value) -> Result<Value, String> {
    run(state, type_id, config).await.map_err(render)
}
