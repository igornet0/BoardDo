//! Message drafts: the agent proposes, the owner approves, then the engine
//! sends through the Bot API. Every send passes the consent / restriction /
//! rate gates twice (on approval and right before sending) and is reserved in
//! the send ledger first, so a retry never double-sends.
//!
//! Bot API limits are respected: a bot can only DM people who started it
//! (`contact_chat_id` is learned from their `/start`), reply in groups where it
//! is a member, and post in channels where it is an admin.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use boarddo_shared::v2::{
    CommunityKind, ConsentStatus, DraftStatus, MAX_UNANSWERED_MESSAGES, OPT_OUT_FOOTER,
    OutreachCampaign, OutreachCommunity, OutreachDraft, OutreachLead, OutreachStage, SendChannel,
    bot_deep_link, truncate_chars,
};

use super::bot_api::BotApiError;
use super::service::{
    OutreachError, R, advance, bot_for, campaign, check_telegram_connection, community, derived_id,
    draft, event, lead, persist, require_owner,
};
use crate::state::SharedState;
use crate::storage::{SendReservation, suppression_key};

pub const MAX_PENDING_DRAFTS: usize = 50;
pub const MAX_DRAFT_CHARS: usize = 3800;
pub const MAX_RATIONALE_CHARS: usize = 1000;
pub const MAX_IDEMPOTENCY_KEY: usize = 128;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DraftInput {
    pub campaign_id: Uuid,
    /// `bot_dm` | `group_reply` | `channel_post`.
    pub channel: String,
    pub text: String,
    #[serde(default)]
    pub lead_id: Option<Uuid>,
    #[serde(default)]
    pub community_id: Option<Uuid>,
    #[serde(default)]
    pub rationale: String,
    #[serde(default)]
    pub reply_to_message_id: Option<i64>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SendOutcome {
    pub draft: OutreachDraft,
    pub replayed: bool,
}

/// Where and what a draft would actually send once every gate passed.
#[derive(Debug, Clone, PartialEq)]
pub struct Gate {
    pub chat: String,
    pub text: String,
}

type Refusal = (&'static str, String);

fn has_restriction(l: &OutreachLead, r: &str) -> bool {
    l.restrictions.iter().any(|x| x == r)
}

fn gate_bot_dm(l: Option<&OutreachLead>, suppressed: bool, text: &str) -> Result<Gate, Refusal> {
    let Some(l) = l else {
        return Err(("lead_required", "a bot DM needs a lead".into()));
    };
    if has_restriction(l, "do_not_contact") {
        return Err(("do_not_contact", "the lead is marked do-not-contact".into()));
    }
    if has_restriction(l, "no_dm") {
        return Err((
            "restricted",
            "the lead is restricted from direct messages".into(),
        ));
    }
    if has_restriction(l, "bot_blocked") {
        return Err(("bot_blocked", "the lead blocked the bot".into()));
    }
    if l.stage == OutreachStage::Rejected {
        return Err(("lead_rejected", "the lead is rejected".into()));
    }
    if l.consent == ConsentStatus::OptedOut || suppressed {
        return Err(("opted_out", "the person asked not to be contacted".into()));
    }
    if !l.consent.allows_dm() {
        return Err((
            "consent_required",
            "a bot can only DM people who started it first; no inbound consent yet".into(),
        ));
    }
    let Some(chat_id) = l.contact_chat_id else {
        return Err((
            "no_private_chat",
            "the lead has no private chat with the bot".into(),
        ));
    };
    if l.unanswered >= MAX_UNANSWERED_MESSAGES {
        return Err((
            "awaiting_reply",
            format!(
                "already {} unanswered message(s); wait for a reply",
                l.unanswered
            ),
        ));
    }
    let mut text = text.to_string();
    if !text.contains(OPT_OUT_FOOTER.trim()) {
        text.push_str(OPT_OUT_FOOTER);
    }
    Ok(Gate {
        chat: chat_id.to_string(),
        text,
    })
}

fn gate_group_reply(
    c: Option<&OutreachCommunity>,
    l: Option<&OutreachLead>,
    suppressed: bool,
    text: &str,
) -> Result<Gate, Refusal> {
    let Some(c) = c else {
        return Err((
            "community_required",
            "a group reply needs a community".into(),
        ));
    };
    if c.kind == CommunityKind::PublicChannel {
        return Err((
            "not_a_group",
            format!("@{} is a channel, not a group", c.handle),
        ));
    }
    if !c.bot_member {
        return Err((
            "bot_not_member",
            format!("the bot is not a member of @{}", c.handle),
        ));
    }
    if !c.allows_promotion {
        return Err((
            "promotion_not_allowed",
            format!("@{} does not allow promotion", c.handle),
        ));
    }
    if let Some(l) = l {
        if has_restriction(l, "do_not_contact") || has_restriction(l, "no_group_reply") {
            return Err((
                "restricted",
                "the lead is restricted from group replies".into(),
            ));
        }
        if l.stage == OutreachStage::Rejected || l.consent == ConsentStatus::OptedOut || suppressed
        {
            return Err(("opted_out", "the person asked not to be contacted".into()));
        }
    }
    Ok(Gate {
        chat: format!("@{}", c.handle),
        text: text.to_string(),
    })
}

fn gate_channel_post(c: Option<&OutreachCommunity>, text: &str) -> Result<Gate, Refusal> {
    let Some(c) = c else {
        return Err((
            "community_required",
            "a channel post needs a community".into(),
        ));
    };
    if !c.owned {
        return Err((
            "not_owned_channel",
            format!("@{} is not an owned channel", c.handle),
        ));
    }
    if !c.bot_member {
        return Err((
            "bot_not_admin",
            format!("the bot is not an admin of @{}", c.handle),
        ));
    }
    Ok(Gate {
        chat: format!("@{}", c.handle),
        text: text.to_string(),
    })
}

/// Lawful alternatives offered when a gate refuses a send.
async fn alternatives(
    state: &SharedState,
    camp: &OutreachCampaign,
    l: Option<&OutreachLead>,
) -> R<Value> {
    let mut out = Vec::new();
    if let Some(bot) = camp.bot_username.as_deref() {
        let payload = match l {
            Some(l) => format!("l_{}", l.id.simple()),
            None => format!("c_{}", camp.id.simple()),
        };
        if let Ok(link) = bot_deep_link(bot, &payload) {
            out.push(json!({
                "kind": "deep_link",
                "link": link,
                "hint": "share this link publicly; the person opts in by pressing Start",
            }));
        }
    }
    for c in state.storage.list_outreach_communities(camp.id).await? {
        if c.bot_member && c.allows_promotion && c.kind != CommunityKind::PublicChannel {
            out.push(json!({ "kind": "group_reply", "community_id": c.id, "handle": c.handle }));
        }
        if c.owned && c.bot_member {
            out.push(json!({ "kind": "channel_post", "community_id": c.id, "handle": c.handle }));
        }
    }
    out.push(json!({
        "kind": "inbound",
        "hint": "wait for the person to message the bot; inbound messages grant DM consent",
    }));
    Ok(Value::Array(out))
}

/// Runs the policy gates for `channel`; a refusal carries lawful alternatives.
pub async fn check_send_gates(
    state: &SharedState,
    camp: &OutreachCampaign,
    channel: SendChannel,
    l: Option<&OutreachLead>,
    c: Option<&OutreachCommunity>,
    text: &str,
) -> R<Gate> {
    let suppressed = match l {
        Some(l) => {
            let keys = suppression_key(l.telegram_user_id, l.username.as_deref());
            !keys.is_empty() && state.storage.is_outreach_suppressed(&keys).await?
        }
        None => false,
    };
    let res = match channel {
        SendChannel::BotDm => gate_bot_dm(l, suppressed, text),
        SendChannel::GroupReply => gate_group_reply(c, l, suppressed, text),
        SendChannel::ChannelPost => gate_channel_post(c, text),
    };
    match res {
        Ok(g) => Ok(g),
        Err((code, msg)) => {
            let alts = alternatives(state, camp, l).await?;
            Err(OutreachError::blocked(code, msg)
                .with_details(json!({ "reason": code, "alternatives": alts })))
        }
    }
}

fn clean_text(text: &str) -> R<String> {
    let t = text.trim();
    if t.is_empty() {
        return Err(OutreachError::invalid("text is empty"));
    }
    if t.chars().count() > MAX_DRAFT_CHARS {
        return Err(OutreachError::invalid(format!(
            "text is longer than {MAX_DRAFT_CHARS} characters"
        )));
    }
    Ok(t.to_string())
}

async fn draft_targets(
    state: &SharedState,
    d: &OutreachDraft,
) -> R<(Option<OutreachLead>, Option<OutreachCommunity>)> {
    let l = match d.lead_id {
        Some(id) => Some(lead(state, id).await?),
        None => None,
    };
    let c = match d.community_id {
        Some(id) => Some(community(state, id).await?),
        None => None,
    };
    Ok((l, c))
}

/// `telegram.create_message_draft`: stores a draft that waits for owner approval.
pub async fn create_draft(state: &SharedState, input: DraftInput, actor: &str) -> R<Value> {
    let channel = SendChannel::parse(&input.channel).ok_or_else(|| {
        OutreachError::invalid(format!(
            "unknown channel `{}` (expected bot_dm, group_reply or channel_post)",
            input.channel
        ))
    })?;
    let id = match input.idempotency_key.as_deref().map(str::trim) {
        Some(k) if k.is_empty() || k.len() > MAX_IDEMPOTENCY_KEY => {
            return Err(OutreachError::invalid(format!(
                "idempotency_key must be 1..={MAX_IDEMPOTENCY_KEY} bytes"
            )));
        }
        Some(k) => derived_id(input.campaign_id, &format!("draft:{k}")),
        None => Uuid::new_v4(),
    };
    if let Some(existing) = state.storage.get_outreach_draft(id).await? {
        return Ok(json!({ "draft": existing, "requires_approval": true, "replayed": true }));
    }

    let camp = campaign(state, input.campaign_id).await?;
    let connection_id = camp.connection_id.ok_or_else(|| {
        OutreachError::blocked("no_connection", "the campaign has no telegram connection")
    })?;
    check_telegram_connection(state, connection_id).await?;
    let text = clean_text(&input.text)?;

    let l = match input.lead_id {
        Some(id) => {
            let l = lead(state, id).await?;
            if l.campaign_id != camp.id {
                return Err(OutreachError::invalid("lead belongs to another campaign"));
            }
            Some(l)
        }
        None => None,
    };
    let c = match input.community_id {
        Some(id) => {
            let c = community(state, id).await?;
            if c.campaign_id != camp.id {
                return Err(OutreachError::invalid(
                    "community belongs to another campaign",
                ));
            }
            Some(c)
        }
        None => None,
    };
    match channel {
        SendChannel::ChannelPost if l.is_some() => {
            return Err(OutreachError::invalid(
                "a channel post is not addressed to a lead",
            ));
        }
        SendChannel::BotDm if l.is_none() => {
            return Err(OutreachError::invalid("bot_dm needs lead_id"));
        }
        SendChannel::GroupReply | SendChannel::ChannelPost if c.is_none() => {
            return Err(OutreachError::invalid(format!(
                "{} needs community_id",
                channel.as_str()
            )));
        }
        _ => {}
    }

    let mut pending = state
        .storage
        .list_outreach_drafts(camp.id, Some(DraftStatus::Draft))
        .await?;
    pending.extend(
        state
            .storage
            .list_outreach_drafts(camp.id, Some(DraftStatus::Approved))
            .await?,
    );
    if pending.len() >= MAX_PENDING_DRAFTS {
        return Err(OutreachError::blocked(
            "too_many_pending",
            format!("{MAX_PENDING_DRAFTS} drafts already wait for review"),
        ));
    }
    if channel == SendChannel::BotDm
        && pending
            .iter()
            .any(|d| d.channel == SendChannel::BotDm && d.lead_id == input.lead_id)
    {
        return Err(OutreachError::blocked(
            "duplicate_draft",
            "a DM draft for this lead is already pending",
        ));
    }

    let gate = check_send_gates(state, &camp, channel, l.as_ref(), c.as_ref(), &text).await?;
    let d = OutreachDraft {
        id,
        campaign_id: camp.id,
        lead_id: input.lead_id,
        community_id: input.community_id,
        channel,
        connection_id,
        chat: gate.chat,
        reply_to_message_id: input.reply_to_message_id,
        text,
        rationale: truncate_chars(input.rationale.trim(), MAX_RATIONALE_CHARS),
        status: DraftStatus::Draft,
        created_by: actor.to_string(),
        approved_by: None,
        approved_at: None,
        sent_message_id: None,
        error: None,
        created_at: Utc::now(),
    };
    if let Err(e) = state.storage.insert_outreach_draft(&d).await {
        // A concurrent call with the same idempotency key won the insert.
        if let Some(existing) = state.storage.get_outreach_draft(id).await? {
            return Ok(json!({ "draft": existing, "requires_approval": true, "replayed": true }));
        }
        return Err(e.into());
    }
    if let Some(lid) = d.lead_id {
        event(
            state,
            lid,
            "draft_created",
            json!({ "draft_id": d.id, "channel": channel.as_str() }),
            actor,
        )
        .await?;
    }
    Ok(json!({ "draft": d, "requires_approval": true, "replayed": false }))
}

/// Owner approval (optionally with edited text). Gates are re-checked.
pub async fn approve_draft(
    state: &SharedState,
    id: Uuid,
    text: Option<String>,
    actor: &str,
) -> R<OutreachDraft> {
    require_owner(actor, "approving drafts")?;
    let mut d = draft(state, id).await?;
    let expected = d.status;
    if !matches!(expected, DraftStatus::Draft | DraftStatus::Failed) {
        return Err(OutreachError::blocked(
            "invalid_status",
            format!(
                "draft is {}, only draft or failed can be approved",
                expected.as_str()
            ),
        ));
    }
    if let Some(t) = text {
        d.text = clean_text(&t)?;
    }
    check_telegram_connection(state, d.connection_id).await?;
    let camp = campaign(state, d.campaign_id).await?;
    let (l, c) = draft_targets(state, &d).await?;
    let gate = check_send_gates(state, &camp, d.channel, l.as_ref(), c.as_ref(), &d.text).await?;
    d.chat = gate.chat;
    d.status = DraftStatus::Approved;
    d.approved_by = Some(actor.to_string());
    d.approved_at = Some(Utc::now());
    d.error = None;
    if !state
        .storage
        .transition_outreach_draft(&d, expected)
        .await?
    {
        return Err(OutreachError::blocked(
            "conflict",
            "the draft changed concurrently; reload it",
        ));
    }
    if let Some(lid) = d.lead_id {
        event(
            state,
            lid,
            "draft_approved",
            json!({ "draft_id": d.id }),
            actor,
        )
        .await?;
    }
    Ok(d)
}

pub async fn reject_draft(
    state: &SharedState,
    id: Uuid,
    reason: Option<String>,
    actor: &str,
) -> R<OutreachDraft> {
    require_owner(actor, "rejecting drafts")?;
    let mut d = draft(state, id).await?;
    let expected = d.status;
    if !matches!(
        expected,
        DraftStatus::Draft | DraftStatus::Approved | DraftStatus::Failed
    ) {
        return Err(OutreachError::blocked(
            "invalid_status",
            format!(
                "draft is {}, it can no longer be rejected",
                expected.as_str()
            ),
        ));
    }
    d.status = DraftStatus::Rejected;
    d.error = reason
        .map(|r| truncate_chars(r.trim(), MAX_RATIONALE_CHARS))
        .filter(|r| !r.is_empty());
    if !state
        .storage
        .transition_outreach_draft(&d, expected)
        .await?
    {
        return Err(OutreachError::blocked(
            "conflict",
            "the draft changed concurrently; reload it",
        ));
    }
    if let Some(lid) = d.lead_id {
        event(
            state,
            lid,
            "draft_rejected",
            json!({ "draft_id": d.id, "reason": d.error }),
            actor,
        )
        .await?;
    }
    Ok(d)
}

async fn fail_draft(
    state: &SharedState,
    d: &mut OutreachDraft,
    status: DraftStatus,
    error: &str,
) -> R<()> {
    d.status = status;
    d.error = Some(error.to_string());
    state
        .storage
        .transition_outreach_draft(d, DraftStatus::Sending)
        .await?;
    Ok(())
}

/// `telegram.send_message` with a `draft_id`: sends an approved draft once.
pub async fn send_draft(state: &SharedState, id: Uuid, actor: &str) -> R<SendOutcome> {
    let mut d = draft(state, id).await?;
    match d.status {
        DraftStatus::Sent => {
            return Ok(SendOutcome {
                draft: d,
                replayed: true,
            });
        }
        DraftStatus::Sending => {
            return Err(OutreachError::blocked(
                "send_in_progress",
                "the draft is being sent",
            ));
        }
        DraftStatus::Approved => {}
        other => {
            return Err(OutreachError::blocked(
                "not_approved",
                format!(
                    "draft is {}; the owner must approve it first",
                    other.as_str()
                ),
            ));
        }
    }
    let camp = campaign(state, d.campaign_id).await?;
    let (l, c) = draft_targets(state, &d).await?;
    let gate = check_send_gates(state, &camp, d.channel, l.as_ref(), c.as_ref(), &d.text).await?;
    let expected_text = match d.channel {
        SendChannel::BotDm => gate_bot_dm(l.as_ref(), false, &d.text)
            .map(|g| g.text)
            .unwrap_or_default(),
        _ => d.text.clone(),
    };
    if gate.chat != d.chat || gate.text != expected_text {
        return Err(OutreachError::blocked(
            "draft_stale",
            "the target changed since approval; re-approve",
        ));
    }

    d.status = DraftStatus::Sending;
    if !state
        .storage
        .transition_outreach_draft(&d, DraftStatus::Approved)
        .await?
    {
        return Err(OutreachError::blocked(
            "conflict",
            "the draft changed concurrently; reload it",
        ));
    }

    let ledger_id = Uuid::new_v4();
    let reservation = state
        .storage
        .reserve_outreach_message(
            ledger_id,
            d.id,
            d.connection_id,
            d.campaign_id,
            d.lead_id,
            d.channel,
            &d.chat,
            Utc::now(),
        )
        .await;
    let refusal = match reservation {
        Ok(SendReservation::Reserved) => None,
        Ok(SendReservation::DailyCapReached) => Some(OutreachError::blocked(
            "daily_cap",
            "the daily send cap for this bot is reached",
        )),
        Ok(SendReservation::GroupRateReached) => Some(OutreachError::blocked(
            "group_rate",
            "too many group messages this minute; retry later",
        )),
        Ok(SendReservation::AlreadyReserved) => Some(OutreachError::blocked(
            "already_sent",
            "this draft already has a send recorded",
        )),
        Err(e) => Some(OutreachError::from(e)),
    };
    if let Some(err) = refusal {
        d.status = DraftStatus::Approved;
        state
            .storage
            .transition_outreach_draft(&d, DraftStatus::Sending)
            .await?;
        return Err(err);
    }

    let bot = match bot_for(state, d.connection_id).await {
        Ok((_, bot)) => bot,
        Err(e) => {
            state
                .storage
                .finish_outreach_message(ledger_id, false, None, Some(&e.message))
                .await?;
            fail_draft(state, &mut d, DraftStatus::Failed, &e.to_string()).await?;
            state
                .storage
                .log_outreach_error(
                    Some(d.campaign_id),
                    Some(d.connection_id),
                    &e.code,
                    &e.message,
                )
                .await?;
            return Err(e);
        }
    };

    match bot
        .send_message(&d.chat, &gate.text, d.reply_to_message_id)
        .await
    {
        Ok(sent) => {
            state
                .storage
                .finish_outreach_message(ledger_id, true, Some(sent.message_id), None)
                .await?;
            d.status = DraftStatus::Sent;
            d.sent_message_id = Some(sent.message_id);
            d.error = None;
            state
                .storage
                .transition_outreach_draft(&d, DraftStatus::Sending)
                .await?;
            if let Some(mut l) = l {
                event(
                    state,
                    l.id,
                    "message_out",
                    json!({ "draft_id": d.id, "channel": d.channel.as_str(), "message_id": sent.message_id }),
                    actor,
                )
                .await?;
                l.messages_sent += 1;
                if d.channel == SendChannel::BotDm {
                    l.unanswered += 1;
                }
                advance(&mut l, OutreachStage::Contacted);
                persist(state, &camp, &mut l).await?;
            }
            Ok(SendOutcome {
                draft: d,
                replayed: false,
            })
        }
        Err(err) => {
            let msg = bot.redact(&err.to_string());
            state
                .storage
                .finish_outreach_message(ledger_id, false, None, Some(&msg))
                .await?;
            state
                .storage
                .log_outreach_error(Some(d.campaign_id), Some(d.connection_id), err.kind(), &msg)
                .await?;
            let out = match &err {
                BotApiError::RateLimited { retry_after } => {
                    d.status = DraftStatus::Approved;
                    d.error = Some(msg.clone());
                    state
                        .storage
                        .transition_outreach_draft(&d, DraftStatus::Sending)
                        .await?;
                    OutreachError::blocked("retry_later", "Telegram rate limit; retry later")
                        .with_details(json!({ "retry_after": retry_after }))
                }
                BotApiError::Transient(_) => {
                    fail_draft(state, &mut d, DraftStatus::Failed, &msg).await?;
                    OutreachError::blocked(
                        "send_uncertain",
                        "network error; the message may or may not have been delivered",
                    )
                }
                _ => {
                    fail_draft(state, &mut d, DraftStatus::Failed, &msg).await?;
                    OutreachError::blocked("send_failed", msg.clone())
                }
            };
            if matches!(err, BotApiError::Forbidden(_)) {
                match d.channel {
                    SendChannel::BotDm => {
                        if let Some(mut l) = l {
                            if !has_restriction(&l, "bot_blocked") {
                                l.restrictions.push("bot_blocked".into());
                            }
                            event(
                                state,
                                l.id,
                                "bot_blocked",
                                json!({ "draft_id": d.id }),
                                actor,
                            )
                            .await?;
                            persist(state, &camp, &mut l).await?;
                        }
                    }
                    SendChannel::GroupReply | SendChannel::ChannelPost => {
                        if let Some(mut c) = c {
                            c.bot_member = false;
                            state.storage.save_outreach_community(&c).await?;
                        }
                    }
                }
            }
            Err(out)
        }
    }
}
