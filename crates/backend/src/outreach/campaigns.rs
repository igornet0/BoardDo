//! Campaigns, lawful community discovery (manual public links) and analysis
//! of public content supplied by the operator or the agent.

use std::collections::HashMap;

use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use boarddo_shared::v2::{
    CommunityKind, MAX_SNIPPET_CHARS, OutreachCampaign, OutreachCommunity, OutreachPost,
    community_relevance, is_sensitive, normalize_username, parse_criteria, parse_telegram_link,
    truncate_chars, valid_username,
};

use super::service::{
    OutreachError, R, campaign, check_telegram_connection, community, derived_id, is_owner,
    lead_by_username, parse_post_link, require_owner,
};
use crate::state::SharedState;

pub const MAX_COMMUNITIES_PER_CALL: usize = 50;
pub const MAX_POSTS_PER_CALL: usize = 100;
const MAX_NAME_CHARS: usize = 200;
const MAX_TEXT_CHARS: usize = 4000;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignInput {
    pub name: String,
    pub product: String,
    pub audience: String,
    /// Natural-language qualification criteria; defaults to `audience`.
    #[serde(default)]
    pub criteria: Option<String>,
    #[serde(default)]
    pub connection_id: Option<Uuid>,
    #[serde(default)]
    pub bot_username: Option<String>,
    #[serde(default)]
    pub goal_id: Option<Uuid>,
    #[serde(default)]
    pub run_id: Option<Uuid>,
    #[serde(default)]
    pub spend: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignPatch {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub criteria: Option<String>,
    #[serde(default)]
    pub connection_id: Option<Uuid>,
    /// Empty string clears it.
    #[serde(default)]
    pub bot_username: Option<String>,
    #[serde(default)]
    pub spend: Option<f64>,
}

fn required(field: &str, value: &str, max: usize) -> R<String> {
    let v = value.trim();
    if v.is_empty() {
        return Err(OutreachError::invalid(format!("`{field}` is required")));
    }
    if v.chars().count() > max {
        return Err(OutreachError::invalid(format!(
            "`{field}` is longer than {max} characters"
        )));
    }
    Ok(v.to_string())
}

fn bot_username(raw: &str) -> R<Option<String>> {
    let u = normalize_username(raw);
    if u.is_empty() {
        return Ok(None);
    }
    if !valid_username(&u) {
        return Err(OutreachError::invalid(format!(
            "`{raw}` is not a valid bot username"
        )));
    }
    Ok(Some(u))
}

fn spend(v: f64) -> R<f64> {
    if !v.is_finite() || v < 0.0 {
        return Err(OutreachError::invalid(
            "`spend` must be a non-negative number",
        ));
    }
    Ok(v)
}

fn criteria_from(text: &str) -> R<boarddo_shared::v2::QualificationCriteria> {
    let c = parse_criteria(text);
    if c.must.is_empty() && c.nice.is_empty() {
        return Err(OutreachError::invalid(
            "no usable qualification criteria found in the text (sensitive attributes are ignored)",
        )
        .with_details(json!({ "rejected_sensitive": c.rejected_sensitive })));
    }
    Ok(c)
}

pub async fn create_campaign(
    state: &SharedState,
    input: CampaignInput,
    actor: &str,
) -> R<OutreachCampaign> {
    require_owner(actor, "creating a campaign")?;
    let name = required("name", &input.name, MAX_NAME_CHARS)?;
    let product = required("product", &input.product, MAX_TEXT_CHARS)?;
    let audience = required("audience", &input.audience, MAX_TEXT_CHARS)?;
    let criteria = criteria_from(input.criteria.as_deref().unwrap_or(&audience))?;
    if let Some(id) = input.connection_id {
        check_telegram_connection(state, id).await?;
    }
    let bot = match input.bot_username.as_deref() {
        Some(raw) => bot_username(raw)?,
        None => None,
    };
    let goal_id = match input.run_id {
        Some(run_id) => {
            let run = state
                .storage
                .get_goal_run(run_id)
                .await?
                .ok_or_else(|| OutreachError::not_found("goal run", run_id))?;
            if input.goal_id.is_some_and(|g| g != run.goal_id) {
                return Err(OutreachError::invalid(
                    "`goal_id` does not match the goal of `run_id`",
                ));
            }
            Some(run.goal_id)
        }
        None if input.goal_id.is_some() => {
            return Err(OutreachError::invalid(
                "`goal_id` needs `run_id` (CRM leads belong to a run)",
            ));
        }
        None => None,
    };
    let c = OutreachCampaign {
        id: Uuid::now_v7(),
        name,
        product,
        audience,
        criteria,
        connection_id: input.connection_id,
        bot_username: bot,
        goal_id,
        run_id: input.run_id,
        spend: spend(input.spend.unwrap_or(0.0))?,
        created_by: actor.to_string(),
        created_at: Utc::now(),
    };
    state.storage.save_outreach_campaign(&c).await?;
    Ok(c)
}

pub async fn update_campaign(
    state: &SharedState,
    id: Uuid,
    patch: CampaignPatch,
    actor: &str,
) -> R<OutreachCampaign> {
    require_owner(actor, "editing a campaign")?;
    let mut c = campaign(state, id).await?;
    if let Some(name) = patch.name {
        c.name = required("name", &name, MAX_NAME_CHARS)?;
    }
    if let Some(text) = patch.criteria {
        c.criteria = criteria_from(&required("criteria", &text, MAX_TEXT_CHARS)?)?;
    }
    if let Some(conn) = patch.connection_id {
        check_telegram_connection(state, conn).await?;
        c.connection_id = Some(conn);
    }
    if let Some(raw) = patch.bot_username {
        c.bot_username = bot_username(&raw)?;
    }
    if let Some(v) = patch.spend {
        c.spend = spend(v)?;
    }
    state.storage.save_outreach_campaign(&c).await?;
    Ok(c)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommunityInput {
    /// Public link or handle: `https://t.me/name`, `t.me/name`, `@name`.
    pub link: String,
    #[serde(default)]
    pub title: Option<String>,
    /// Public description used for relevance only (not stored).
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    /// Owner only: the community's rules allow promotional replies.
    #[serde(default)]
    pub allows_promotion: Option<bool>,
    /// Owner only: the operator owns/administers this channel.
    #[serde(default)]
    pub owned: Option<bool>,
}

/// Registers public communities the caller found by hand (search engines,
/// directories, the product's own channels). The Bot API has no search.
pub async fn discover_communities(
    state: &SharedState,
    campaign_id: Uuid,
    items: Vec<CommunityInput>,
    actor: &str,
) -> R<Value> {
    let c = campaign(state, campaign_id).await?;
    if items.is_empty() {
        return Err(OutreachError::invalid("`communities` is empty"));
    }
    if items.len() > MAX_COMMUNITIES_PER_CALL {
        return Err(OutreachError::invalid(format!(
            "at most {MAX_COMMUNITIES_PER_CALL} communities per call"
        )));
    }
    let owner = is_owner(actor);
    let mut by_handle: HashMap<String, OutreachCommunity> = state
        .storage
        .list_outreach_communities(c.id)
        .await?
        .into_iter()
        .map(|x| (x.handle.clone(), x))
        .collect();
    let (mut added, mut updated) = (0u32, 0u32);
    let mut rejected = Vec::new();
    let mut touched = Vec::new();
    for item in items {
        if !owner && (item.allows_promotion.is_some() || item.owned.is_some()) {
            rejected.push(json!({
                "link": item.link,
                "error": "only the owner can mark a community as allowing promotion or owned",
            }));
            continue;
        }
        let link = match parse_telegram_link(&item.link) {
            Ok(l) => l,
            Err(e) => {
                rejected.push(json!({ "link": item.link, "error": e }));
                continue;
            }
        };
        let handle = normalize_username(&link.handle);
        let title = item
            .title
            .as_deref()
            .map(|t| truncate_chars(t.trim(), MAX_NAME_CHARS))
            .filter(|t| !t.is_empty());
        let description = item
            .description
            .as_deref()
            .map(|d| truncate_chars(d, MAX_TEXT_CHARS));
        let text = format!(
            "{} {} {}",
            title.as_deref().unwrap_or(""),
            description.as_deref().unwrap_or(""),
            handle
        );
        let (relevance, reasons) = community_relevance(&c.criteria, &text);
        let kind = item.kind.as_deref().map(CommunityKind::parse);
        if let Some(mut existing) = by_handle.remove(&handle) {
            if let Some(t) = title {
                existing.title = t;
            }
            if let Some(k) = kind {
                existing.kind = k;
            }
            existing.relevance = relevance;
            existing.reasons = reasons;
            if let Some(v) = item.allows_promotion {
                existing.allows_promotion = v;
            }
            if let Some(v) = item.owned {
                existing.owned = v;
            }
            state.storage.save_outreach_community(&existing).await?;
            updated += 1;
            touched.push(existing.clone());
            by_handle.insert(handle, existing);
        } else {
            let new = OutreachCommunity {
                id: Uuid::now_v7(),
                campaign_id: c.id,
                handle: handle.clone(),
                link: link.link,
                title: title.unwrap_or_else(|| handle.clone()),
                kind: kind.unwrap_or(CommunityKind::Unknown),
                relevance,
                reasons,
                source: format!("manual_link:{actor}"),
                bot_member: false,
                allows_promotion: item.allows_promotion.unwrap_or(false),
                owned: item.owned.unwrap_or(false),
                created_at: Utc::now(),
            };
            let (stored, inserted) = state.storage.upsert_outreach_community(&new).await?;
            if inserted {
                added += 1;
            } else {
                updated += 1;
            }
            touched.push(stored.clone());
            by_handle.insert(handle, stored);
        }
    }
    touched.sort_by(|a, b| {
        b.relevance
            .partial_cmp(&a.relevance)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(json!({
        "communities": touched,
        "added": added,
        "updated": updated,
        "rejected": rejected,
        "note": "Telegram Bot API has no community search: discovery registers public links supplied by a human or found in public directories.",
    }))
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommunityPatch {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub allows_promotion: Option<bool>,
    #[serde(default)]
    pub owned: Option<bool>,
    #[serde(default)]
    pub bot_member: Option<bool>,
}

pub async fn update_community(
    state: &SharedState,
    id: Uuid,
    patch: CommunityPatch,
    actor: &str,
) -> R<OutreachCommunity> {
    require_owner(actor, "editing a community")?;
    let mut x = community(state, id).await?;
    if let Some(t) = patch.title {
        x.title = required("title", &t, MAX_NAME_CHARS)?;
    }
    if let Some(k) = patch.kind {
        x.kind = CommunityKind::parse(&k);
    }
    if let Some(v) = patch.allows_promotion {
        x.allows_promotion = v;
    }
    if let Some(v) = patch.owned {
        x.owned = v;
    }
    if let Some(v) = patch.bot_member {
        x.bot_member = v;
    }
    state.storage.save_outreach_community(&x).await?;
    Ok(x)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostInput {
    /// Public post link `https://t.me/<handle>/<id>` of a registered community.
    pub source: String,
    pub text: String,
    #[serde(default)]
    pub author_username: Option<String>,
    #[serde(default)]
    pub author_name: Option<String>,
}

pub fn post_id(campaign_id: Uuid, handle: &str, message_id: i64) -> Uuid {
    derived_id(campaign_id, &format!("post:{handle}/{message_id}"))
}

/// Stores short snippets of public posts as evidence and scores each author.
/// The content is whatever the caller supplies; nothing is fetched here.
pub async fn analyze_public_content(
    state: &SharedState,
    campaign_id: Uuid,
    posts: Vec<PostInput>,
) -> R<Value> {
    let c = campaign(state, campaign_id).await?;
    if posts.is_empty() {
        return Err(OutreachError::invalid("`posts` is empty"));
    }
    if posts.len() > MAX_POSTS_PER_CALL {
        return Err(OutreachError::invalid(format!(
            "at most {MAX_POSTS_PER_CALL} posts per call"
        )));
    }
    let communities: HashMap<String, OutreachCommunity> = state
        .storage
        .list_outreach_communities(c.id)
        .await?
        .into_iter()
        .map(|x| (x.handle.clone(), x))
        .collect();
    let (mut stored, mut duplicates) = (0u32, 0u32);
    let mut skipped = Vec::new();
    // author key -> (username, name, best relevance, reasons, lead id)
    let mut authors: HashMap<String, (Option<String>, String, f64, Vec<String>, Option<Uuid>)> =
        HashMap::new();
    for p in posts {
        let (handle, message_id) = match parse_post_link(&p.source) {
            Ok(v) => v,
            Err(e) => {
                skipped.push(json!({ "source": p.source, "reason": e }));
                continue;
            }
        };
        let Some(comm) = communities.get(&handle) else {
            skipped.push(json!({
                "source": p.source,
                "reason": "community is not registered in this campaign (call telegram.discover_communities first)",
            }));
            continue;
        };
        let text = p.text.trim();
        if text.is_empty() {
            skipped.push(json!({ "source": p.source, "reason": "empty text" }));
            continue;
        }
        if is_sensitive(text) {
            skipped.push(json!({ "source": p.source, "reason": "sensitive_content: not stored" }));
            continue;
        }
        let username = match p
            .author_username
            .as_deref()
            .map(normalize_username)
            .filter(|u| !u.is_empty())
        {
            Some(u) if valid_username(&u) => Some(u),
            Some(_) => {
                skipped.push(json!({ "source": p.source, "reason": "invalid author_username" }));
                continue;
            }
            None => None,
        };
        let author_name = p
            .author_name
            .as_deref()
            .map(|n| truncate_chars(n.trim(), MAX_NAME_CHARS))
            .filter(|n| !n.is_empty())
            .or_else(|| username.clone())
            .unwrap_or_else(|| "unknown".into());
        let lead_id = match username.as_deref() {
            Some(u) => lead_by_username(state, c.id, u).await?.map(|l| l.id),
            None => None,
        };
        let snippet = truncate_chars(text, MAX_SNIPPET_CHARS);
        let source = format!("https://t.me/{handle}/{message_id}");
        let post = OutreachPost {
            id: post_id(c.id, &handle, message_id),
            campaign_id: c.id,
            community_id: Some(comm.id),
            lead_id,
            author_username: username.clone(),
            author_name: author_name.clone(),
            snippet: snippet.clone(),
            source,
            seen_at: Utc::now(),
        };
        if state.storage.insert_outreach_post(&post).await? {
            stored += 1;
        } else {
            duplicates += 1;
        }
        let (relevance, reasons) = community_relevance(&c.criteria, &snippet);
        let key = username
            .clone()
            .unwrap_or_else(|| format!("name:{author_name}"));
        let entry = authors.entry(key).or_insert_with(|| {
            (
                username.clone(),
                author_name.clone(),
                0.0,
                Vec::new(),
                lead_id,
            )
        });
        if relevance > entry.2 {
            entry.2 = relevance;
        }
        for r in reasons {
            if !entry.3.contains(&r) {
                entry.3.push(r);
            }
        }
    }
    let mut authors: Vec<Value> = authors
        .into_values()
        .map(|(username, name, relevance, reasons, lead_id)| {
            json!({
                "author_username": username,
                "author_name": name,
                "relevance": relevance,
                "reasons": reasons,
                "lead_id": lead_id,
                "contactable_hint": if username.is_some() {
                    "a username is not consent: the person must start the bot before any DM"
                } else {
                    "no username: only a public reply in a group that allows it, or inbound"
                },
            })
        })
        .collect();
    authors.sort_by(|a, b| {
        let ra = a["relevance"].as_f64().unwrap_or(0.0);
        let rb = b["relevance"].as_f64().unwrap_or(0.0);
        rb.partial_cmp(&ra).unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(json!({
        "stored": stored,
        "duplicates": duplicates,
        "skipped": skipped,
        "authors": authors,
        "note": "Snippets are caller-supplied public content; review them before acting on the scores.",
    }))
}
