//! Inbound Telegram updates (long polling via `getUpdates`).
//!
//! What a bot can lawfully learn from updates:
//! - private messages and `/start <payload>` from people who opened the bot
//!   (this is the only way a bot obtains a chat it may DM later);
//! - messages in groups where the bot is a member (privacy mode may limit
//!   these to commands/replies) and posts in channels where it is an admin;
//! - `my_chat_member` changes (bot blocked / unblocked / added / removed).
//!
//! Every update id is claimed once per connection, so re-delivery is harmless.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::Utc;
use serde_json::{Value, json};
use uuid::Uuid;

use boarddo_shared::v2::{
    AGENT_PRINCIPAL, ConsentStatus, MAX_SNIPPET_CHARS, OutreachCampaign, OutreachLead,
    OutreachPost, OutreachReplyClass, OutreachStage, classify_outreach_reply, is_sensitive,
    lead_dedupe_key, normalize_username, truncate_chars,
};

use super::bot_api::BotApiError;
use super::campaigns::post_id;
use super::leads::apply_opt_out;
use super::service::{OutreachError, R, advance, bot_for, event, persist, webhook_mode};
use crate::state::SharedState;
use crate::storage::suppression_key;

pub const POLL_INTERVAL: Duration = Duration::from_secs(5);
pub const MAX_BATCH: usize = 50;
const BACKOFF: Duration = Duration::from_secs(60);
const RATE_BACKOFF_MAX: u64 = 600;

static BACKOFF_UNTIL: Mutex<Option<HashMap<Uuid, Instant>>> = Mutex::new(None);

fn in_backoff(id: Uuid) -> bool {
    let guard = BACKOFF_UNTIL.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .as_ref()
        .and_then(|m| m.get(&id))
        .is_some_and(|until| Instant::now() < *until)
}

fn set_backoff(id: Uuid, d: Option<Duration>) {
    let mut guard = BACKOFF_UNTIL.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    match d {
        Some(d) => {
            map.insert(id, Instant::now() + d);
        }
        None => {
            map.remove(&id);
        }
    }
}

/// `/start`, `/start payload`, `/start@MyBot payload` → `Some(payload)` (possibly empty).
pub fn start_payload(text: &str) -> Option<String> {
    let t = text.trim();
    let mut parts = t.splitn(2, char::is_whitespace);
    let cmd = parts.next()?;
    let cmd = cmd.split('@').next()?;
    if cmd != "/start" {
        return None;
    }
    Some(parts.next().unwrap_or("").trim().to_string())
}

fn parse_hex_id(s: &str) -> Option<Uuid> {
    if s.len() != 32 {
        return None;
    }
    Uuid::try_parse(s).ok()
}

fn display_name(from: &Value) -> String {
    let first = from
        .get("first_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let last = from
        .get("last_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let name = format!("{first} {last}").trim().to_string();
    if !name.is_empty() {
        return truncate_chars(&name, 120);
    }
    match from.get("username").and_then(Value::as_str) {
        Some(u) => format!("@{}", normalize_username(u)),
        None => format!(
            "tg:{}",
            from.get("id").and_then(Value::as_i64).unwrap_or_default()
        ),
    }
}

fn username_of(v: &Value) -> Option<String> {
    v.get("username")
        .and_then(Value::as_str)
        .map(normalize_username)
        .filter(|u| !u.is_empty())
}

/// Picks the campaign (and maybe lead) a private message belongs to.
async fn resolve_private(
    state: &SharedState,
    connection_id: Uuid,
    user_id: i64,
    username: Option<&str>,
    payload: Option<&str>,
) -> R<Option<(OutreachCampaign, Option<OutreachLead>)>> {
    let campaigns = state
        .storage
        .outreach_campaigns_for_connection(connection_id)
        .await?;
    if campaigns.is_empty() {
        return Ok(None);
    }
    if let Some(p) = payload {
        if let Some(id) = p.strip_prefix("c_").and_then(parse_hex_id) {
            if let Some(c) = campaigns.iter().find(|c| c.id == id) {
                let l = state
                    .storage
                    .find_outreach_lead_for_user(c.id, user_id, username)
                    .await?;
                return Ok(Some((c.clone(), l)));
            }
        }
        if let Some(id) = p.strip_prefix("l_").and_then(parse_hex_id) {
            if let Some(l) = state.storage.get_outreach_lead(id).await? {
                if let Some(c) = campaigns.iter().find(|c| c.id == l.campaign_id) {
                    let id_ok = l.telegram_user_id.is_none_or(|x| x == user_id);
                    let name_ok = match (&l.username, username) {
                        (Some(a), Some(b)) => a == b,
                        (Some(_), None) => l.telegram_user_id == Some(user_id),
                        (None, _) => true,
                    };
                    if id_ok && name_ok {
                        return Ok(Some((c.clone(), Some(l))));
                    }
                    // Someone else used the link: their own lead in that campaign.
                    let own = state
                        .storage
                        .find_outreach_lead_for_user(c.id, user_id, username)
                        .await?;
                    return Ok(Some((c.clone(), own)));
                }
            }
        }
    }
    // Most recent campaign that already knows this person, else the latest campaign.
    for c in campaigns.iter().rev() {
        if let Some(l) = state
            .storage
            .find_outreach_lead_for_user(c.id, user_id, username)
            .await?
        {
            return Ok(Some((c.clone(), Some(l))));
        }
    }
    Ok(campaigns.last().cloned().map(|c| (c, None)))
}

fn new_inbound_lead(
    camp: &OutreachCampaign,
    from: &Value,
    user_id: i64,
    chat_id: i64,
) -> OutreachLead {
    let now = Utc::now();
    let username = username_of(from);
    let source_link = format!("tg://user?id={user_id}");
    OutreachLead {
        id: Uuid::now_v7(),
        campaign_id: camp.id,
        display_name: display_name(from),
        username: username.clone(),
        telegram_user_id: Some(user_id),
        contact_chat_id: Some(chat_id),
        source: "bot_inbound".into(),
        source_link: source_link.clone(),
        community_id: None,
        fit_signals: Vec::new(),
        score: 0,
        explanation: String::new(),
        evidence: Vec::new(),
        stage: OutreachStage::Discovered,
        consent: ConsentStatus::Inbound,
        restrictions: Vec::new(),
        dedupe_key: lead_dedupe_key(camp.id, Some(user_id), username.as_deref(), &source_link),
        messages_sent: 0,
        unanswered: 0,
        qualified_at: None,
        replied_at: None,
        crm_lead_id: None,
        created_at: now,
        updated_at: now,
    }
}

/// Inserts a new inbound lead; on a dedupe race returns the existing one.
async fn insert_lead(state: &SharedState, l: OutreachLead) -> R<OutreachLead> {
    if state.storage.insert_outreach_lead(&l).await? {
        if let Some(u) = l.username.as_deref() {
            state
                .storage
                .attach_outreach_posts(l.campaign_id, u, l.id)
                .await?;
        }
        event(
            state,
            l.id,
            "created",
            json!({ "source": "bot_inbound" }),
            AGENT_PRINCIPAL,
        )
        .await?;
        return Ok(l);
    }
    state
        .storage
        .get_outreach_lead_by_dedupe(&l.dedupe_key)
        .await?
        .ok_or_else(|| OutreachError::internal("inbound lead vanished after a dedupe conflict"))
}

fn mark_replied(l: &mut OutreachLead, chat_id: i64, user_id: i64) {
    l.contact_chat_id = Some(chat_id);
    if l.telegram_user_id.is_none() {
        l.telegram_user_id = Some(user_id);
    }
    l.restrictions.retain(|r| r != "bot_blocked");
    l.replied_at = Some(Utc::now());
    l.unanswered = 0;
}

async fn handle_private(state: &SharedState, connection_id: Uuid, msg: &Value) -> R<Value> {
    let from = msg.get("from").cloned().unwrap_or(Value::Null);
    let Some(user_id) = from.get("id").and_then(Value::as_i64) else {
        return Ok(json!({ "status": "ignored", "reason": "no sender" }));
    };
    let chat_id = msg
        .pointer("/chat/id")
        .and_then(Value::as_i64)
        .unwrap_or(user_id);
    let message_id = msg.get("message_id").and_then(Value::as_i64);
    let username = username_of(&from);
    let text = msg.get("text").and_then(Value::as_str).unwrap_or("");
    let payload = start_payload(text);

    let Some((camp, found)) = resolve_private(
        state,
        connection_id,
        user_id,
        username.as_deref(),
        payload.as_deref(),
    )
    .await?
    else {
        state
            .storage
            .record_inbound_outreach_message(
                connection_id,
                None,
                None,
                &chat_id.to_string(),
                message_id,
                Utc::now(),
            )
            .await?;
        return Ok(json!({ "status": "no_campaign" }));
    };

    let keys = suppression_key(Some(user_id), username.as_deref());
    let suppressed = state.storage.is_outreach_suppressed(&keys).await?;

    if let Some(payload) = payload {
        // `/start` is an explicit, user-initiated opt-in to talk to the bot.
        let mut l = match found {
            Some(l) => l,
            None => insert_lead(state, new_inbound_lead(&camp, &from, user_id, chat_id)).await?,
        };
        let was_opted_out = suppressed || l.consent == ConsentStatus::OptedOut;
        if was_opted_out {
            state.storage.remove_outreach_suppression(&keys).await?;
            event(
                state,
                l.id,
                "consent",
                json!({ "from": "opted_out", "to": "inbound", "via": "start" }),
                AGENT_PRINCIPAL,
            )
            .await?;
            if l.stage == OutreachStage::Rejected {
                l.stage = OutreachStage::Replied;
            }
        }
        if !l.consent.allows_dm() {
            l.consent = ConsentStatus::Inbound;
        }
        mark_replied(&mut l, chat_id, user_id);
        advance(&mut l, OutreachStage::Replied);
        event(
            state,
            l.id,
            "bot_started",
            json!({ "payload": truncate_chars(&payload, 64) }),
            AGENT_PRINCIPAL,
        )
        .await?;
        state
            .storage
            .record_inbound_outreach_message(
                connection_id,
                Some(camp.id),
                Some(l.id),
                &chat_id.to_string(),
                message_id,
                Utc::now(),
            )
            .await?;
        persist(state, &camp, &mut l).await?;
        return Ok(json!({ "status": "started", "campaign_id": camp.id, "lead_id": l.id }));
    }

    let class = classify_outreach_reply(text);
    let mut l = match found {
        Some(l) => l,
        None if suppressed => {
            // Deleted / opted-out person writing again: log only, no new record.
            state
                .storage
                .record_inbound_outreach_message(
                    connection_id,
                    Some(camp.id),
                    None,
                    &chat_id.to_string(),
                    message_id,
                    Utc::now(),
                )
                .await?;
            return Ok(json!({ "status": "suppressed" }));
        }
        None => insert_lead(state, new_inbound_lead(&camp, &from, user_id, chat_id)).await?,
    };
    mark_replied(&mut l, chat_id, user_id);
    if class == OutreachReplyClass::OptOut {
        apply_opt_out(state, &mut l, "reply_stop").await?;
    } else {
        if l.consent == ConsentStatus::Unknown {
            l.consent = ConsentStatus::Inbound;
        }
        let to = class.stage();
        if to == OutreachStage::Rejected {
            l.stage = OutreachStage::Rejected;
        } else {
            advance(&mut l, OutreachStage::Replied);
            advance(&mut l, to);
        }
    }
    // Only the class is stored, never the message text.
    event(
        state,
        l.id,
        "message_in",
        json!({ "class": class.as_str() }),
        AGENT_PRINCIPAL,
    )
    .await?;
    state
        .storage
        .record_inbound_outreach_message(
            connection_id,
            Some(camp.id),
            Some(l.id),
            &chat_id.to_string(),
            message_id,
            Utc::now(),
        )
        .await?;
    persist(state, &camp, &mut l).await?;
    Ok(
        json!({ "status": "reply", "class": class.as_str(), "campaign_id": camp.id, "lead_id": l.id, "stage": l.stage.as_str() }),
    )
}

async fn handle_public(state: &SharedState, connection_id: Uuid, msg: &Value) -> R<Value> {
    let Some(handle) = msg.get("chat").and_then(username_of) else {
        return Ok(json!({ "status": "ignored", "reason": "chat has no public username" }));
    };
    let Some(message_id) = msg.get("message_id").and_then(Value::as_i64) else {
        return Ok(json!({ "status": "ignored", "reason": "no message id" }));
    };
    let text = msg
        .get("text")
        .or_else(|| msg.get("caption"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if text.is_empty() {
        return Ok(json!({ "status": "ignored", "reason": "no text" }));
    }
    if is_sensitive(text) {
        return Ok(json!({ "status": "ignored", "reason": "sensitive" }));
    }
    let communities = state
        .storage
        .outreach_communities_by_handle(connection_id, &handle)
        .await?;
    if communities.is_empty() {
        return Ok(json!({ "status": "ignored", "reason": "unknown community" }));
    }
    let from = msg.get("from");
    let author_username = from.and_then(username_of);
    let author_name = match from {
        Some(f) => display_name(f),
        None => msg
            .pointer("/chat/title")
            .and_then(Value::as_str)
            .map(|t| truncate_chars(t, 120))
            .unwrap_or_else(|| format!("@{handle}")),
    };
    let mut stored = 0;
    for c in communities {
        if !c.bot_member {
            let mut c = c.clone();
            c.bot_member = true;
            state.storage.save_outreach_community(&c).await?;
        }
        let lead_id = match author_username.as_deref() {
            Some(u) => state
                .storage
                .find_outreach_lead_for_user(c.campaign_id, -1, Some(u))
                .await?
                .map(|l| l.id),
            None => None,
        };
        let p = OutreachPost {
            id: post_id(c.campaign_id, &handle, message_id),
            campaign_id: c.campaign_id,
            community_id: Some(c.id),
            lead_id,
            author_username: author_username.clone(),
            author_name: author_name.clone(),
            snippet: truncate_chars(text, MAX_SNIPPET_CHARS),
            source: format!("https://t.me/{handle}/{message_id}"),
            seen_at: Utc::now(),
        };
        if state.storage.insert_outreach_post(&p).await? {
            stored += 1;
        }
    }
    Ok(json!({ "status": "post", "handle": handle, "stored": stored }))
}

async fn handle_member(state: &SharedState, connection_id: Uuid, upd: &Value) -> R<Value> {
    let status = upd
        .pointer("/new_chat_member/status")
        .and_then(Value::as_str)
        .unwrap_or("");
    let chat_type = upd
        .pointer("/chat/type")
        .and_then(Value::as_str)
        .unwrap_or("");
    if chat_type == "private" {
        let Some(user_id) = upd.pointer("/from/id").and_then(Value::as_i64) else {
            return Ok(json!({ "status": "ignored" }));
        };
        let username = upd.get("from").and_then(username_of);
        let blocked = status == "kicked";
        let mut changed = 0;
        for camp in state
            .storage
            .outreach_campaigns_for_connection(connection_id)
            .await?
        {
            let Some(mut l) = state
                .storage
                .find_outreach_lead_for_user(camp.id, user_id, username.as_deref())
                .await?
            else {
                continue;
            };
            let has = l.restrictions.iter().any(|r| r == "bot_blocked");
            if blocked && !has {
                l.restrictions.push("bot_blocked".into());
            } else if !blocked && has && status == "member" {
                l.restrictions.retain(|r| r != "bot_blocked");
            } else {
                continue;
            }
            event(
                state,
                l.id,
                if blocked {
                    "bot_blocked"
                } else {
                    "bot_unblocked"
                },
                json!({}),
                AGENT_PRINCIPAL,
            )
            .await?;
            persist(state, &camp, &mut l).await?;
            changed += 1;
        }
        return Ok(
            json!({ "status": if blocked { "bot_blocked" } else { "bot_unblocked" }, "leads": changed }),
        );
    }
    let Some(handle) = upd.get("chat").and_then(username_of) else {
        return Ok(json!({ "status": "ignored", "reason": "chat has no public username" }));
    };
    let member = matches!(status, "member" | "administrator" | "creator");
    let mut changed = 0;
    for mut c in state
        .storage
        .outreach_communities_by_handle(connection_id, &handle)
        .await?
    {
        if c.bot_member != member {
            c.bot_member = member;
            state.storage.save_outreach_community(&c).await?;
            changed += 1;
        }
    }
    Ok(
        json!({ "status": "membership", "handle": handle, "bot_member": member, "communities": changed }),
    )
}

/// Handles one raw Bot API update exactly once.
pub async fn process_update(state: &SharedState, connection_id: Uuid, update: &Value) -> R<Value> {
    let Some(update_id) = update.get("update_id").and_then(Value::as_i64) else {
        return Err(OutreachError::invalid("update has no update_id"));
    };
    if !state
        .storage
        .claim_outreach_update(connection_id, update_id, Utc::now())
        .await?
    {
        return Ok(json!({ "status": "duplicate", "update_id": update_id }));
    }
    if let Some(m) = update.get("my_chat_member") {
        return handle_member(state, connection_id, m).await;
    }
    if let Some(m) = update.get("channel_post") {
        return handle_public(state, connection_id, m).await;
    }
    let Some(msg) = update.get("message") else {
        return Ok(json!({ "status": "ignored", "reason": "unsupported update" }));
    };
    if msg
        .pointer("/from/is_bot")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Ok(json!({ "status": "ignored", "reason": "from a bot" }));
    }
    match msg
        .pointer("/chat/type")
        .and_then(Value::as_str)
        .unwrap_or("")
    {
        "private" => handle_private(state, connection_id, msg).await,
        "group" | "supergroup" | "channel" => handle_public(state, connection_id, msg).await,
        _ => Ok(json!({ "status": "ignored", "reason": "unsupported chat" })),
    }
}

/// Connection-level errors are logged against every campaign using the
/// connection, so they appear in each campaign's error log (`None` otherwise).
async fn log_connection_error(
    state: &SharedState,
    connection_id: Uuid,
    kind: &str,
    message: &str,
) -> R<()> {
    let camps = state
        .storage
        .outreach_campaigns_for_connection(connection_id)
        .await?;
    if camps.is_empty() {
        state
            .storage
            .log_outreach_error(None, Some(connection_id), kind, message)
            .await?;
    }
    for c in camps {
        state
            .storage
            .log_outreach_error(Some(c.id), Some(connection_id), kind, message)
            .await?;
    }
    Ok(())
}

/// `telegram.process_incoming`: fetches and processes pending updates once.
pub async fn poll_connection(state: &SharedState, connection_id: Uuid) -> R<Value> {
    let (conn, bot) = bot_for(state, connection_id).await?;
    if webhook_mode(&conn.config) {
        return Err(OutreachError::blocked(
            "webhook_mode",
            "this bot receives updates by webhook; getUpdates is unavailable",
        ));
    }
    let offset = state.storage.outreach_update_offset(connection_id).await?;
    let updates = match bot.get_updates(offset, 0).await {
        Ok(u) => u,
        Err(e) => {
            let msg = bot.redact(&e.to_string());
            log_connection_error(state, connection_id, e.kind(), &msg).await?;
            let err = OutreachError::blocked("telegram_error", msg);
            return Err(match e {
                BotApiError::RateLimited { retry_after } => {
                    err.with_details(json!({ "retry_after": retry_after }))
                }
                _ => err,
            });
        }
    };
    let mut max_id = offset - 1;
    let mut counts: HashMap<String, u64> = HashMap::new();
    let mut errors = 0u64;
    for u in updates.iter().take(MAX_BATCH) {
        let uid = u.get("update_id").and_then(Value::as_i64).unwrap_or(max_id);
        match process_update(state, connection_id, u).await {
            Ok(v) => {
                let s = v
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("ok")
                    .to_string();
                *counts.entry(s).or_default() += 1;
            }
            Err(e) => {
                errors += 1;
                log_connection_error(
                    state,
                    connection_id,
                    "inbound_update",
                    &bot.redact(&e.to_string()),
                )
                .await?;
            }
        }
        max_id = max_id.max(uid);
    }
    if max_id + 1 > offset {
        state
            .storage
            .set_outreach_update_offset(connection_id, max_id + 1)
            .await?;
    }
    Ok(json!({
        "connection_id": connection_id,
        "received": updates.len().min(MAX_BATCH),
        "statuses": counts,
        "errors": errors,
        "next_offset": (max_id + 1).max(offset),
    }))
}

/// One pass over every enabled Telegram connection used by a campaign.
pub async fn poll_all(state: &SharedState) {
    let conns = match state.storage.list_connections_by_type("telegram").await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("outreach inbound: listing connections failed: {e}");
            return;
        }
    };
    for c in conns {
        if !c.enabled || webhook_mode(&c.config) || in_backoff(c.id) {
            continue;
        }
        match state.storage.outreach_campaigns_for_connection(c.id).await {
            Ok(v) if !v.is_empty() => {}
            _ => continue,
        }
        match poll_connection(state, c.id).await {
            Ok(_) => set_backoff(c.id, None),
            Err(e) => {
                let wait = e
                    .details
                    .as_ref()
                    .and_then(|d| d.get("retry_after"))
                    .and_then(Value::as_u64)
                    .map(|s| Duration::from_secs(s.clamp(1, RATE_BACKOFF_MAX)))
                    .unwrap_or(BACKOFF);
                set_backoff(c.id, Some(wait));
                // Error text is already token-redacted.
                tracing::warn!("outreach inbound: connection {} poll failed: {}", c.id, e);
            }
        }
    }
}

/// Background poller (never sends anything; only reads updates).
pub fn spawn(state: SharedState) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(POLL_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            poll_all(&state).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_payload_variants() {
        assert_eq!(start_payload("/start"), Some(String::new()));
        assert_eq!(start_payload("/start c_abc"), Some("c_abc".into()));
        assert_eq!(start_payload("/start@MyBot l_x"), Some("l_x".into()));
        assert_eq!(start_payload("/stop"), None);
        assert_eq!(start_payload("hello /start"), None);
    }
}
