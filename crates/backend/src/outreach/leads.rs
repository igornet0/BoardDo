//! Outreach leads: minimal data, dedupe, provenance, consent, correction
//! and deletion, qualification and CRM stage updates.
//!
//! A lead holds only what is needed to decide whether and how to talk to a
//! person: a display name, a public username or the id Telegram gave us when
//! the person wrote to the bot, the public link it came from and the fit
//! signals with their sources. A public username is *not* consent.

use std::collections::HashSet;

use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use boarddo_shared::v2::{
    ConsentStatus, LeadEvent, OutreachLead, OutreachStage, PublicText, is_sensitive,
    lead_dedupe_key, normalize_username, qualify, truncate_chars, valid_username,
};

use super::service::{
    OutreachError, R, advance, campaign, derived_id, event, is_owner, lead, lead_by_username,
    parse_post_link, persist, require_owner, scrub_crm,
};
use crate::state::SharedState;
use crate::storage::suppression_key;

pub const MAX_SIGNALS: usize = 10;
pub const MAX_SIGNAL_CHARS: usize = 160;
const MAX_NAME_CHARS: usize = 120;
const MAX_LINK_CHARS: usize = 300;
const MAX_NOTE_CHARS: usize = 500;
/// Texts used for one qualification.
const MAX_QUALIFY_TEXTS: usize = 200;

/// Restrictions a lead can carry. Every one of them blocks some channel.
pub const RESTRICTIONS: &[&str] = &["no_dm", "no_group_reply", "do_not_contact", "bot_blocked"];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeadInput {
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub telegram_user_id: Option<i64>,
    /// Where the person was seen: a public post link for `public_post`,
    /// any provenance note or link for `manual`.
    pub source_link: String,
    #[serde(default = "default_source")]
    pub source: String,
    #[serde(default)]
    pub community_id: Option<Uuid>,
    #[serde(default)]
    pub fit_signals: Vec<String>,
}

fn default_source() -> String {
    "manual".into()
}

fn clean_signals(raw: Vec<String>) -> R<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for s in raw {
        let s = s.trim();
        if s.is_empty() {
            continue;
        }
        if is_sensitive(s) {
            return Err(OutreachError::blocked(
                "sensitive_data",
                "fit signals must not describe health, religion, politics, ethnicity, \
                 sexual orientation, union membership or criminal records",
            ));
        }
        let s = truncate_chars(s, MAX_SIGNAL_CHARS);
        if !out.contains(&s) {
            out.push(s);
        }
    }
    if out.len() > MAX_SIGNALS {
        return Err(OutreachError::invalid(format!(
            "at most {MAX_SIGNALS} fit signals"
        )));
    }
    Ok(out)
}

fn clean_restrictions(raw: &[String]) -> R<Vec<String>> {
    raw.iter()
        .map(|r| {
            let r = r.trim().to_ascii_lowercase();
            if RESTRICTIONS.contains(&r.as_str()) {
                Ok(r)
            } else {
                Err(OutreachError::invalid(format!(
                    "unknown restriction `{r}`; allowed: {}",
                    RESTRICTIONS.join(", ")
                )))
            }
        })
        .collect()
}

fn clean_note(note: Option<String>) -> R<Option<String>> {
    let Some(n) = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty()) else {
        return Ok(None);
    };
    if is_sensitive(&n) {
        return Err(OutreachError::blocked(
            "sensitive_data",
            "notes must not hold sensitive personal data",
        ));
    }
    Ok(Some(truncate_chars(&n, MAX_NOTE_CHARS)))
}

fn clean_username(raw: Option<&str>) -> R<Option<String>> {
    let Some(u) = raw.map(normalize_username).filter(|u| !u.is_empty()) else {
        return Ok(None);
    };
    if !valid_username(&u) {
        return Err(OutreachError::invalid(format!(
            "`{u}` is not a valid Telegram username"
        )));
    }
    Ok(Some(u))
}

/// Records an opt-out: suppression list, consent and the `rejected` stage.
pub async fn apply_opt_out(state: &SharedState, l: &mut OutreachLead, reason: &str) -> R<()> {
    let keys = suppression_key(l.telegram_user_id, l.username.as_deref());
    if !keys.is_empty() {
        state
            .storage
            .add_outreach_suppression(&keys, reason, Utc::now())
            .await?;
    }
    l.consent = ConsentStatus::OptedOut;
    l.stage = OutreachStage::Rejected;
    Ok(())
}

/// `leads.create_or_update`: one record per person per campaign.
pub async fn upsert_lead(
    state: &SharedState,
    campaign_id: Uuid,
    input: LeadInput,
    actor: &str,
) -> R<Value> {
    let camp = campaign(state, campaign_id).await?;
    let username = clean_username(input.username.as_deref())?;
    if username.is_none() && input.telegram_user_id.is_none() {
        return Err(OutreachError::invalid(
            "a lead needs a public username or a Telegram user id",
        ));
    }
    let source = input.source.trim().to_ascii_lowercase();
    let source_link = input.source_link.trim().to_string();
    if source_link.is_empty() || source_link.chars().count() > MAX_LINK_CHARS {
        return Err(OutreachError::invalid(format!(
            "source_link is required (≤{MAX_LINK_CHARS} chars): where this person was seen"
        )));
    }
    match source.as_str() {
        "manual" => {}
        "public_post" => {
            parse_post_link(&source_link).map_err(OutreachError::invalid)?;
        }
        other => {
            return Err(OutreachError::invalid(format!(
                "source `{other}` is not accepted here; use `manual` or `public_post` \
                 (bot contacts are created by incoming updates)"
            )));
        }
    }
    if let Some(cid) = input.community_id {
        let c = super::service::community(state, cid).await?;
        if c.campaign_id != camp.id {
            return Err(OutreachError::invalid(
                "community belongs to another campaign",
            ));
        }
    }
    let signals = clean_signals(input.fit_signals)?;
    let display_name = input
        .display_name
        .map(|n| truncate_chars(n.trim(), MAX_NAME_CHARS))
        .filter(|n| !n.is_empty());

    let key = lead_dedupe_key(
        camp.id,
        input.telegram_user_id,
        username.as_deref(),
        &source_link,
    );
    let mut existing = state.storage.get_outreach_lead_by_dedupe(&key).await?;
    if existing.is_none() {
        if let Some(id) = input.telegram_user_id {
            existing = state
                .storage
                .find_outreach_lead_for_user(camp.id, id, username.as_deref())
                .await?;
        }
    }
    if existing.is_none() {
        if let Some(u) = &username {
            existing = lead_by_username(state, camp.id, u).await?;
        }
    }

    if let Some(mut l) = existing {
        if l.consent == ConsentStatus::OptedOut {
            return Err(OutreachError::blocked(
                "opted_out",
                "this person opted out; the record is kept only to honour the opt-out",
            ));
        }
        let mut changed: Vec<&str> = Vec::new();
        if let Some(n) = display_name.filter(|n| *n != l.display_name) {
            l.display_name = n;
            changed.push("display_name");
        }
        if l.username.is_none() && username.is_some() {
            l.username = username.clone();
            changed.push("username");
        }
        if l.telegram_user_id.is_none() && input.telegram_user_id.is_some() {
            l.telegram_user_id = input.telegram_user_id;
            changed.push("telegram_user_id");
        }
        if l.community_id.is_none() && input.community_id.is_some() {
            l.community_id = input.community_id;
            changed.push("community_id");
        }
        let mut added = Vec::new();
        for s in signals {
            if !l.fit_signals.contains(&s) && l.fit_signals.len() < MAX_SIGNALS {
                l.fit_signals.push(s.clone());
                added.push(s);
            }
        }
        if !added.is_empty() {
            changed.push("fit_signals");
        }
        if !changed.is_empty() {
            event(
                state,
                l.id,
                "updated",
                json!({ "fields": changed, "source": source, "source_link": source_link, "added_signals": added }),
                actor,
            )
            .await?;
        }
        if let Some(u) = l.username.clone() {
            state
                .storage
                .attach_outreach_posts(camp.id, &u, l.id)
                .await?;
        }
        persist(state, &camp, &mut l).await?;
        return Ok(json!({ "lead": l, "created": false, "changed": changed }));
    }

    let keys = suppression_key(input.telegram_user_id, username.as_deref());
    if state.storage.is_outreach_suppressed(&keys).await? {
        return Err(OutreachError::blocked(
            "opted_out",
            "this person asked not to be contacted (or asked to be deleted); not re-adding",
        ));
    }

    let now = Utc::now();
    let display_name = display_name.unwrap_or_else(|| match (&username, input.telegram_user_id) {
        (Some(u), _) => format!("@{u}"),
        (None, Some(id)) => format!("tg:{id}"),
        (None, None) => "unknown".into(),
    });
    let mut l = OutreachLead {
        id: Uuid::now_v7(),
        campaign_id: camp.id,
        display_name,
        username,
        telegram_user_id: input.telegram_user_id,
        contact_chat_id: None,
        source: source.clone(),
        source_link: source_link.clone(),
        community_id: input.community_id,
        fit_signals: signals,
        score: 0,
        explanation: String::new(),
        evidence: Vec::new(),
        stage: OutreachStage::Discovered,
        consent: ConsentStatus::Unknown,
        restrictions: Vec::new(),
        dedupe_key: key.clone(),
        messages_sent: 0,
        unanswered: 0,
        qualified_at: None,
        replied_at: None,
        crm_lead_id: None,
        created_at: now,
        updated_at: now,
    };
    if !state.storage.insert_outreach_lead(&l).await? {
        // A concurrent call inserted the same person first.
        let l = state
            .storage
            .get_outreach_lead_by_dedupe(&key)
            .await?
            .ok_or_else(|| OutreachError::internal("lead vanished after a dedupe conflict"))?;
        return Ok(json!({ "lead": l, "created": false, "changed": [] }));
    }
    event(
        state,
        l.id,
        "created",
        json!({ "source": source, "source_link": source_link }),
        actor,
    )
    .await?;
    if let Some(u) = l.username.clone() {
        state
            .storage
            .attach_outreach_posts(camp.id, &u, l.id)
            .await?;
    }
    persist(state, &camp, &mut l).await?;
    Ok(json!({ "lead": l, "created": true, "changed": [] }))
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeadCorrection {
    #[serde(default)]
    pub display_name: Option<String>,
    /// Empty string clears the username.
    #[serde(default)]
    pub username: Option<String>,
    /// Replaces the fit signals.
    #[serde(default)]
    pub fit_signals: Option<Vec<String>>,
    #[serde(default)]
    pub add_restrictions: Vec<String>,
    #[serde(default)]
    pub remove_restrictions: Vec<String>,
    /// `opted_in` (needs `consent_evidence`), `opted_out` or `unknown`.
    #[serde(default)]
    pub consent: Option<String>,
    #[serde(default)]
    pub consent_evidence: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

/// Owner correction of a lead (rectification, consent records, restrictions).
pub async fn correct_lead(
    state: &SharedState,
    id: Uuid,
    c: LeadCorrection,
    actor: &str,
) -> R<OutreachLead> {
    require_owner(actor, "correct leads")?;
    let mut l = lead(state, id).await?;
    let camp = campaign(state, l.campaign_id).await?;
    let mut changed: Vec<&str> = Vec::new();
    let mut detail = json!({});

    if let Some(n) = c
        .display_name
        .map(|n| truncate_chars(n.trim(), MAX_NAME_CHARS))
    {
        if n.is_empty() {
            return Err(OutreachError::invalid("display_name cannot be empty"));
        }
        if n != l.display_name {
            l.display_name = n;
            changed.push("display_name");
        }
    }
    if let Some(raw) = c.username {
        let u = clean_username(Some(&raw))?;
        if u.is_none() && l.telegram_user_id.is_none() {
            return Err(OutreachError::invalid(
                "cannot clear the username of a lead without a Telegram id",
            ));
        }
        if u != l.username {
            let key = lead_dedupe_key(
                l.campaign_id,
                l.telegram_user_id,
                u.as_deref(),
                &l.source_link,
            );
            if let Some(other) = state.storage.get_outreach_lead_by_dedupe(&key).await? {
                if other.id != l.id {
                    return Err(OutreachError::blocked(
                        "duplicate_lead",
                        "another lead already has this identity",
                    )
                    .with_details(json!({ "lead_id": other.id })));
                }
            }
            l.username = u;
            l.dedupe_key = key;
            changed.push("username");
        }
    }
    if let Some(signals) = c.fit_signals {
        l.fit_signals = clean_signals(signals)?;
        changed.push("fit_signals");
    }
    for r in clean_restrictions(&c.add_restrictions)? {
        if !l.restrictions.contains(&r) {
            l.restrictions.push(r);
            changed.push("restrictions");
        }
    }
    let remove = clean_restrictions(&c.remove_restrictions)?;
    if l.restrictions.iter().any(|r| remove.contains(r)) {
        l.restrictions.retain(|r| !remove.contains(r));
        changed.push("restrictions");
    }
    if let Some(raw) = c.consent {
        let to = ConsentStatus::parse(raw.trim())
            .ok_or_else(|| OutreachError::invalid(format!("unknown consent `{raw}`")))?;
        match to {
            ConsentStatus::Inbound => {
                return Err(OutreachError::invalid(
                    "`inbound` is recorded only when the person writes to the bot",
                ));
            }
            ConsentStatus::OptedIn => {
                let ev = c
                    .consent_evidence
                    .as_deref()
                    .map(str::trim)
                    .filter(|e| !e.is_empty())
                    .ok_or_else(|| {
                        OutreachError::invalid(
                            "opted_in needs consent_evidence (where and when the person agreed)",
                        )
                    })?;
                if l.consent == ConsentStatus::OptedOut {
                    return Err(OutreachError::blocked(
                        "opted_out",
                        "an opt-out is lifted only by the person writing to the bot again",
                    ));
                }
                l.consent = ConsentStatus::OptedIn;
                detail["consent_evidence"] = json!(truncate_chars(ev, MAX_NOTE_CHARS));
            }
            ConsentStatus::OptedOut => {
                apply_opt_out(state, &mut l, "owner_recorded_opt_out").await?
            }
            ConsentStatus::Unknown => {
                if l.consent == ConsentStatus::OptedOut {
                    return Err(OutreachError::blocked(
                        "opted_out",
                        "an opt-out is lifted only by the person writing to the bot again",
                    ));
                }
                l.consent = ConsentStatus::Unknown;
            }
        }
        detail["consent"] = json!(l.consent.as_str());
        changed.push("consent");
    }
    if let Some(note) = clean_note(c.note)? {
        detail["note"] = json!(note);
    }
    changed.dedup();
    detail["fields"] = json!(changed);
    event(state, l.id, "corrected", detail, actor).await?;
    persist(state, &camp, &mut l).await?;
    Ok(l)
}

/// Deletes a lead with its events, posts and pending drafts. With `suppress`
/// the identity goes to the suppression list so it is not re-added.
pub async fn delete_lead(state: &SharedState, id: Uuid, suppress: bool, actor: &str) -> R<Value> {
    require_owner(actor, "delete leads")?;
    let l = lead(state, id).await?;
    let keys = suppression_key(l.telegram_user_id, l.username.as_deref());
    let suppressed = suppress && !keys.is_empty();
    if suppressed {
        state
            .storage
            .add_outreach_suppression(&keys, "deleted_on_request", Utc::now())
            .await?;
    }
    scrub_crm(state, &l).await?;
    let deleted = state.storage.delete_outreach_lead(id).await?;
    Ok(json!({ "deleted": deleted, "suppressed": suppressed }))
}

/// `leads.qualify`: scores a lead against the campaign criteria using only
/// the public posts attributed to it and its fit signals. Every score comes
/// with an explanation and evidence (snippet + source link).
pub async fn qualify_lead(state: &SharedState, lead_id: Uuid, actor: &str) -> R<Value> {
    let mut l = lead(state, lead_id).await?;
    let camp = campaign(state, l.campaign_id).await?;
    if l.consent == ConsentStatus::OptedOut {
        return Err(OutreachError::blocked(
            "opted_out",
            "opted-out leads are not processed",
        ));
    }
    let username = l.username.as_deref().map(normalize_username);
    let mut seen = HashSet::new();
    let mut texts = Vec::new();
    for p in state.storage.list_outreach_posts(camp.id, None).await? {
        let by_author =
            username.is_some() && p.author_username.as_deref().map(normalize_username) == username;
        if (p.lead_id == Some(l.id) || by_author) && seen.insert(p.id) {
            texts.push(PublicText {
                text: p.snippet,
                source: p.source,
            });
        }
        if texts.len() >= MAX_QUALIFY_TEXTS {
            break;
        }
    }
    for s in &l.fit_signals {
        texts.push(PublicText {
            text: s.clone(),
            source: format!("fit_signal:{}", l.source_link),
        });
    }
    if texts.is_empty() {
        return Err(OutreachError::blocked(
            "no_public_content",
            "no public posts or fit signals for this lead; add them before qualifying",
        ));
    }
    let res = qualify(&camp.criteria, &texts);
    let before = l.stage;
    l.score = res.score;
    l.explanation = res.explanation.clone();
    l.evidence = res.evidence.clone();
    if res.qualified {
        l.qualified_at.get_or_insert_with(Utc::now);
        advance(&mut l, OutreachStage::Qualified);
    } else {
        l.qualified_at = None;
        // Not contacted yet: a lead that no longer fits drops back.
        if l.stage == OutreachStage::Qualified && l.messages_sent == 0 {
            l.stage = OutreachStage::Discovered;
        }
    }
    event(
        state,
        l.id,
        "qualified",
        json!({
            "score": res.score,
            "qualified": res.qualified,
            "explanation": res.explanation,
            "texts": texts.len(),
            "from": before.as_str(),
            "to": l.stage.as_str(),
        }),
        actor,
    )
    .await?;
    persist(state, &camp, &mut l).await?;
    Ok(json!({ "lead": l, "result": res }))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrmUpdate {
    pub lead_id: Uuid,
    #[serde(default)]
    pub stage: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub add_restrictions: Vec<String>,
    /// The person asked not to be contacted (e.g. in a group).
    #[serde(default)]
    pub opt_out: bool,
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

/// `crm.update_lead`: stage changes along the funnel graph, notes,
/// restrictions and opt-outs. `contacted`/`replied` come only from real
/// messages; `converted` is set by the owner.
pub async fn update_lead_crm(state: &SharedState, u: CrmUpdate, actor: &str) -> R<Value> {
    let mut l = lead(state, u.lead_id).await?;
    let camp = campaign(state, l.campaign_id).await?;
    let event_id = u.idempotency_key.as_deref().map(|k| derived_id(l.id, k));
    if let Some(eid) = event_id {
        let events = state.storage.list_outreach_lead_events(l.id).await?;
        if events.iter().any(|e| e.id == eid) {
            return Ok(json!({ "lead": l, "replayed": true }));
        }
    }
    let note = clean_note(u.note)?;
    let restrictions = clean_restrictions(&u.add_restrictions)?;
    let to = match u.stage.as_deref() {
        None => None,
        Some(s) => Some(
            OutreachStage::parse(s.trim())
                .ok_or_else(|| OutreachError::invalid(format!("unknown stage `{s}`")))?,
        ),
    };
    if to.is_none() && note.is_none() && restrictions.is_empty() && !u.opt_out {
        return Err(OutreachError::invalid("nothing to update"));
    }
    let from = l.stage;
    if let Some(to) = to {
        match to {
            OutreachStage::Contacted | OutreachStage::Replied if to != l.stage => {
                return Err(OutreachError::blocked(
                    "system_stage",
                    "`contacted` and `replied` are set only by real sent/received messages",
                ));
            }
            OutreachStage::Converted if !is_owner(actor) => {
                return Err(OutreachError::forbidden(
                    "only the owner marks a lead as converted",
                ));
            }
            _ => {}
        }
        if !l.stage.can_move_to(to) {
            return Err(OutreachError::blocked(
                "invalid_transition",
                format!(
                    "cannot move a lead from `{}` to `{}`",
                    l.stage.as_str(),
                    to.as_str()
                ),
            ));
        }
        l.stage = to;
    }
    for r in restrictions {
        if !l.restrictions.contains(&r) {
            l.restrictions.push(r);
        }
    }
    if u.opt_out {
        apply_opt_out(state, &mut l, "recorded_opt_out").await?;
    }
    persist(state, &camp, &mut l).await?;
    let e = LeadEvent {
        id: event_id.unwrap_or_else(Uuid::now_v7),
        lead_id: l.id,
        kind: "crm_update".into(),
        detail: json!({
            "from": from.as_str(),
            "to": l.stage.as_str(),
            "note": note,
            "restrictions": l.restrictions,
            "opt_out": u.opt_out,
        }),
        actor: actor.to_string(),
        at: Utc::now(),
    };
    state.storage.add_outreach_lead_event(&e).await?;
    Ok(json!({ "lead": l, "replayed": false }))
}
