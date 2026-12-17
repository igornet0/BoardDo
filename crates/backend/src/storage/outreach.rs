//! Telegram outreach: campaigns, communities, leads, drafts, the send ledger.
//!
//! Entities are stored as JSON in `data` next to the columns used for
//! lookups, uniqueness and counting. Two invariants are enforced in SQL:
//! - a lead is unique per `dedupe_key`, a community per `(campaign, handle)`,
//!   a public post per `(campaign, source)`, an update per `(connection, update_id)`;
//! - a draft is sent at most once (`approved → sending` is a single UPDATE) and
//!   every outbound message is reserved against the daily / per-group limits
//!   by one `INSERT … SELECT … WHERE`, so concurrent senders can not overshoot.

use boarddo_shared::v2::{
    DAILY_SEND_CAP, DraftStatus, GROUP_SENDS_PER_MINUTE, LeadEvent, OutreachCampaign,
    OutreachCommunity, OutreachDraft, OutreachLead, OutreachMetrics, OutreachPost, OutreachStage,
    SendChannel, normalize_username,
};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use sqlx::FromRow;
use uuid::Uuid;

use super::Storage;

fn ts(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn decode<T: DeserializeOwned>(data: &str) -> anyhow::Result<T> {
    Ok(serde_json::from_str(data)?)
}

#[derive(FromRow)]
struct DataRow {
    data: String,
}

/// Result of reserving an outbound message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendReservation {
    Reserved,
    DailyCapReached,
    GroupRateReached,
    /// The draft already has a pending or sent ledger row; sending again
    /// could deliver the message twice.
    AlreadyReserved,
}

/// Opt-out list key: hashed so the list keeps no readable identifiers.
pub fn suppression_key(telegram_user_id: Option<i64>, username: Option<&str>) -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(id) = telegram_user_id {
        keys.push(hex::encode(Sha256::digest(format!("tg:{id}"))));
    }
    if let Some(u) = username.map(normalize_username).filter(|u| !u.is_empty()) {
        keys.push(hex::encode(Sha256::digest(format!("u:{u}"))));
    }
    keys
}

/// Counted outreach error (send failure, API error, rejected update).
#[derive(Debug, Clone, serde::Serialize, FromRow)]
pub struct OutreachErrorEntry {
    pub id: String,
    pub campaign_id: Option<String>,
    pub connection_id: Option<String>,
    pub kind: String,
    pub message: String,
    pub at: String,
}

impl Storage {
    pub(crate) async fn migrate_outreach(&self) -> anyhow::Result<()> {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS outreach_campaigns (
                id TEXT PRIMARY KEY,
                connection_id TEXT,
                data TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_outreach_campaigns_conn ON outreach_campaigns(connection_id);

            CREATE TABLE IF NOT EXISTS outreach_communities (
                id TEXT PRIMARY KEY,
                campaign_id TEXT NOT NULL,
                handle TEXT NOT NULL,
                data TEXT NOT NULL,
                created_at TEXT NOT NULL,
                UNIQUE(campaign_id, handle)
            );
            CREATE INDEX IF NOT EXISTS idx_outreach_communities_handle ON outreach_communities(handle);

            CREATE TABLE IF NOT EXISTS outreach_leads (
                id TEXT PRIMARY KEY,
                campaign_id TEXT NOT NULL,
                dedupe_key TEXT NOT NULL UNIQUE,
                stage TEXT NOT NULL,
                consent TEXT NOT NULL,
                telegram_user_id INTEGER,
                username TEXT,
                source TEXT NOT NULL,
                messages_sent INTEGER NOT NULL DEFAULT 0,
                qualified INTEGER NOT NULL DEFAULT 0,
                replied INTEGER NOT NULL DEFAULT 0,
                data TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_outreach_leads_campaign ON outreach_leads(campaign_id, stage);
            CREATE INDEX IF NOT EXISTS idx_outreach_leads_tg ON outreach_leads(telegram_user_id);
            CREATE INDEX IF NOT EXISTS idx_outreach_leads_username ON outreach_leads(username);

            CREATE TABLE IF NOT EXISTS outreach_lead_events (
                id TEXT PRIMARY KEY,
                lead_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                data TEXT NOT NULL,
                at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_outreach_lead_events_lead ON outreach_lead_events(lead_id, at);

            CREATE TABLE IF NOT EXISTS outreach_posts (
                id TEXT PRIMARY KEY,
                campaign_id TEXT NOT NULL,
                lead_id TEXT,
                author_username TEXT,
                source TEXT NOT NULL,
                data TEXT NOT NULL,
                seen_at TEXT NOT NULL,
                UNIQUE(campaign_id, source)
            );
            CREATE INDEX IF NOT EXISTS idx_outreach_posts_author ON outreach_posts(campaign_id, author_username);

            CREATE TABLE IF NOT EXISTS outreach_drafts (
                id TEXT PRIMARY KEY,
                campaign_id TEXT NOT NULL,
                lead_id TEXT,
                status TEXT NOT NULL,
                data TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_outreach_drafts_campaign ON outreach_drafts(campaign_id, status);

            CREATE TABLE IF NOT EXISTS outreach_messages (
                id TEXT PRIMARY KEY,
                draft_id TEXT UNIQUE,
                connection_id TEXT NOT NULL,
                campaign_id TEXT,
                lead_id TEXT,
                direction TEXT NOT NULL,
                channel TEXT NOT NULL,
                chat TEXT NOT NULL,
                status TEXT NOT NULL,
                telegram_message_id INTEGER,
                error TEXT,
                at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_outreach_messages_conn ON outreach_messages(connection_id, direction, at);
            CREATE INDEX IF NOT EXISTS idx_outreach_messages_chat ON outreach_messages(chat, direction, at);

            CREATE TABLE IF NOT EXISTS outreach_processed_updates (
                connection_id TEXT NOT NULL,
                update_id INTEGER NOT NULL,
                at TEXT NOT NULL,
                PRIMARY KEY(connection_id, update_id)
            );

            CREATE TABLE IF NOT EXISTS outreach_suppression (
                key TEXT PRIMARY KEY,
                reason TEXT NOT NULL,
                at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS outreach_errors (
                id TEXT PRIMARY KEY,
                campaign_id TEXT,
                connection_id TEXT,
                kind TEXT NOT NULL,
                message TEXT NOT NULL,
                at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_outreach_errors_campaign ON outreach_errors(campaign_id);

            CREATE TABLE IF NOT EXISTS outreach_bot_state (
                connection_id TEXT PRIMARY KEY,
                update_offset INTEGER NOT NULL
            );
            "#,
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // ── campaigns ────────────────────────────────────────────────────────

    pub async fn save_outreach_campaign(&self, c: &OutreachCampaign) -> anyhow::Result<()> {
        sqlx::query(
            r#"INSERT INTO outreach_campaigns (id, connection_id, data, created_at)
               VALUES (?, ?, ?, ?)
               ON CONFLICT(id) DO UPDATE SET connection_id = excluded.connection_id,
                                             data = excluded.data"#,
        )
        .bind(c.id.to_string())
        .bind(c.connection_id.map(|v| v.to_string()))
        .bind(serde_json::to_string(c)?)
        .bind(ts(c.created_at))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get_outreach_campaign(
        &self,
        id: Uuid,
    ) -> anyhow::Result<Option<OutreachCampaign>> {
        let row = sqlx::query_as::<_, DataRow>("SELECT data FROM outreach_campaigns WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        row.map(|r| decode(&r.data)).transpose()
    }

    pub async fn list_outreach_campaigns(&self) -> anyhow::Result<Vec<OutreachCampaign>> {
        let rows = sqlx::query_as::<_, DataRow>(
            "SELECT data FROM outreach_campaigns ORDER BY created_at DESC",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|r| decode(&r.data)).collect()
    }

    pub async fn outreach_campaigns_for_connection(
        &self,
        connection_id: Uuid,
    ) -> anyhow::Result<Vec<OutreachCampaign>> {
        let rows = sqlx::query_as::<_, DataRow>(
            "SELECT data FROM outreach_campaigns WHERE connection_id = ? ORDER BY created_at",
        )
        .bind(connection_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|r| decode(&r.data)).collect()
    }

    // ── communities ──────────────────────────────────────────────────────

    /// Inserts unless `(campaign, handle)` exists; returns the stored row and
    /// whether it was created now.
    pub async fn upsert_outreach_community(
        &self,
        c: &OutreachCommunity,
    ) -> anyhow::Result<(OutreachCommunity, bool)> {
        let res = sqlx::query(
            r#"INSERT INTO outreach_communities (id, campaign_id, handle, data, created_at)
               VALUES (?, ?, ?, ?, ?)
               ON CONFLICT(campaign_id, handle) DO NOTHING"#,
        )
        .bind(c.id.to_string())
        .bind(c.campaign_id.to_string())
        .bind(&c.handle)
        .bind(serde_json::to_string(c)?)
        .bind(ts(c.created_at))
        .execute(&self.pool)
        .await?;
        let created = res.rows_affected() == 1;
        let row = sqlx::query_as::<_, DataRow>(
            "SELECT data FROM outreach_communities WHERE campaign_id = ? AND handle = ?",
        )
        .bind(c.campaign_id.to_string())
        .bind(&c.handle)
        .fetch_one(&self.pool)
        .await?;
        Ok((decode(&row.data)?, created))
    }

    pub async fn save_outreach_community(&self, c: &OutreachCommunity) -> anyhow::Result<bool> {
        let res = sqlx::query("UPDATE outreach_communities SET data = ? WHERE id = ?")
            .bind(serde_json::to_string(c)?)
            .bind(c.id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() == 1)
    }

    pub async fn get_outreach_community(
        &self,
        id: Uuid,
    ) -> anyhow::Result<Option<OutreachCommunity>> {
        let row =
            sqlx::query_as::<_, DataRow>("SELECT data FROM outreach_communities WHERE id = ?")
                .bind(id.to_string())
                .fetch_optional(&self.pool)
                .await?;
        row.map(|r| decode(&r.data)).transpose()
    }

    pub async fn list_outreach_communities(
        &self,
        campaign_id: Uuid,
    ) -> anyhow::Result<Vec<OutreachCommunity>> {
        let rows = sqlx::query_as::<_, DataRow>(
            "SELECT data FROM outreach_communities WHERE campaign_id = ? ORDER BY created_at",
        )
        .bind(campaign_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|r| decode(&r.data)).collect()
    }

    /// Communities with this handle in campaigns that use `connection_id`.
    pub async fn outreach_communities_by_handle(
        &self,
        connection_id: Uuid,
        handle: &str,
    ) -> anyhow::Result<Vec<OutreachCommunity>> {
        let rows = sqlx::query_as::<_, DataRow>(
            r#"SELECT oc.data FROM outreach_communities oc
               JOIN outreach_campaigns c ON c.id = oc.campaign_id
               WHERE c.connection_id = ? AND oc.handle = ?"#,
        )
        .bind(connection_id.to_string())
        .bind(handle.to_ascii_lowercase())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|r| decode(&r.data)).collect()
    }

    // ── leads ────────────────────────────────────────────────────────────

    /// Inserts unless the dedupe key exists. Returns `false` on a duplicate.
    pub async fn insert_outreach_lead(&self, l: &OutreachLead) -> anyhow::Result<bool> {
        let res = sqlx::query(
            r#"INSERT INTO outreach_leads
               (id, campaign_id, dedupe_key, stage, consent, telegram_user_id, username, source,
                messages_sent, qualified, replied, data, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
               ON CONFLICT(dedupe_key) DO NOTHING"#,
        )
        .bind(l.id.to_string())
        .bind(l.campaign_id.to_string())
        .bind(&l.dedupe_key)
        .bind(l.stage.as_str())
        .bind(l.consent.as_str())
        .bind(l.telegram_user_id)
        .bind(l.username.as_deref().map(normalize_username))
        .bind(&l.source)
        .bind(l.messages_sent as i64)
        .bind(l.qualified_at.is_some() as i64)
        .bind(l.replied_at.is_some() as i64)
        .bind(serde_json::to_string(l)?)
        .bind(ts(l.updated_at))
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    pub async fn save_outreach_lead(&self, l: &OutreachLead) -> anyhow::Result<bool> {
        let res = sqlx::query(
            r#"UPDATE outreach_leads SET stage = ?, consent = ?, telegram_user_id = ?, username = ?,
                   messages_sent = ?, qualified = ?, replied = ?, data = ?, updated_at = ?
               WHERE id = ?"#,
        )
        .bind(l.stage.as_str())
        .bind(l.consent.as_str())
        .bind(l.telegram_user_id)
        .bind(l.username.as_deref().map(normalize_username))
        .bind(l.messages_sent as i64)
        .bind(l.qualified_at.is_some() as i64)
        .bind(l.replied_at.is_some() as i64)
        .bind(serde_json::to_string(l)?)
        .bind(ts(l.updated_at))
        .bind(l.id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    pub async fn get_outreach_lead(&self, id: Uuid) -> anyhow::Result<Option<OutreachLead>> {
        let row = sqlx::query_as::<_, DataRow>("SELECT data FROM outreach_leads WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        row.map(|r| decode(&r.data)).transpose()
    }

    pub async fn get_outreach_lead_by_dedupe(
        &self,
        key: &str,
    ) -> anyhow::Result<Option<OutreachLead>> {
        let row =
            sqlx::query_as::<_, DataRow>("SELECT data FROM outreach_leads WHERE dedupe_key = ?")
                .bind(key)
                .fetch_optional(&self.pool)
                .await?;
        row.map(|r| decode(&r.data)).transpose()
    }

    pub async fn list_outreach_leads(
        &self,
        campaign_id: Uuid,
        stage: Option<OutreachStage>,
    ) -> anyhow::Result<Vec<OutreachLead>> {
        let rows = sqlx::query_as::<_, DataRow>(
            r#"SELECT data FROM outreach_leads
               WHERE campaign_id = ? AND (? IS NULL OR stage = ?)
               ORDER BY updated_at DESC"#,
        )
        .bind(campaign_id.to_string())
        .bind(stage.map(|s| s.as_str()))
        .bind(stage.map(|s| s.as_str()))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|r| decode(&r.data)).collect()
    }

    /// Lead of one campaign matched by Telegram id, else by username.
    pub async fn find_outreach_lead_for_user(
        &self,
        campaign_id: Uuid,
        telegram_user_id: i64,
        username: Option<&str>,
    ) -> anyhow::Result<Option<OutreachLead>> {
        let row = sqlx::query_as::<_, DataRow>(
            r#"SELECT data FROM outreach_leads
               WHERE campaign_id = ? AND (telegram_user_id = ? OR (? IS NOT NULL AND username = ?))
               ORDER BY (telegram_user_id = ?) DESC, updated_at DESC LIMIT 1"#,
        )
        .bind(campaign_id.to_string())
        .bind(telegram_user_id)
        .bind(username.map(normalize_username))
        .bind(username.map(normalize_username))
        .bind(telegram_user_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|r| decode(&r.data)).transpose()
    }

    /// Deletes a lead with its history, posts and unsent drafts. Sent messages
    /// stay in the ledger (limits, metrics) but lose the link to the person.
    pub async fn delete_outreach_lead(&self, id: Uuid) -> anyhow::Result<bool> {
        let id = id.to_string();
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM outreach_lead_events WHERE lead_id = ?")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM outreach_posts WHERE lead_id = ?")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "DELETE FROM outreach_drafts WHERE lead_id = ? AND status IN ('draft', 'approved', 'rejected', 'failed')",
        )
        .bind(&id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE outreach_drafts SET lead_id = NULL, data = json_remove(data, '$.lead_id') WHERE lead_id = ?",
        )
        .bind(&id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE outreach_messages SET lead_id = NULL WHERE lead_id = ?")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        let res = sqlx::query("DELETE FROM outreach_leads WHERE id = ?")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(res.rows_affected() == 1)
    }

    pub async fn add_outreach_lead_event(&self, e: &LeadEvent) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO outreach_lead_events (id, lead_id, kind, data, at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(e.id.to_string())
        .bind(e.lead_id.to_string())
        .bind(&e.kind)
        .bind(serde_json::to_string(e)?)
        .bind(ts(e.at))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_outreach_lead_events(&self, lead_id: Uuid) -> anyhow::Result<Vec<LeadEvent>> {
        let rows = sqlx::query_as::<_, DataRow>(
            "SELECT data FROM outreach_lead_events WHERE lead_id = ? ORDER BY at, id",
        )
        .bind(lead_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|r| decode(&r.data)).collect()
    }

    // ── public posts ─────────────────────────────────────────────────────

    /// Returns `false` when the same `(campaign, source)` was already stored.
    pub async fn insert_outreach_post(&self, p: &OutreachPost) -> anyhow::Result<bool> {
        let res = sqlx::query(
            r#"INSERT INTO outreach_posts (id, campaign_id, lead_id, author_username, source, data, seen_at)
               VALUES (?, ?, ?, ?, ?, ?, ?)
               ON CONFLICT(campaign_id, source) DO NOTHING"#,
        )
        .bind(p.id.to_string())
        .bind(p.campaign_id.to_string())
        .bind(p.lead_id.map(|v| v.to_string()))
        .bind(p.author_username.as_deref().map(normalize_username))
        .bind(&p.source)
        .bind(serde_json::to_string(p)?)
        .bind(ts(p.seen_at))
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    pub async fn list_outreach_posts(
        &self,
        campaign_id: Uuid,
        author_username: Option<&str>,
    ) -> anyhow::Result<Vec<OutreachPost>> {
        let author = author_username.map(normalize_username);
        let rows = sqlx::query_as::<_, DataRow>(
            r#"SELECT data FROM outreach_posts
               WHERE campaign_id = ? AND (? IS NULL OR author_username = ?)
               ORDER BY seen_at"#,
        )
        .bind(campaign_id.to_string())
        .bind(author.as_deref())
        .bind(author.as_deref())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|r| decode(&r.data)).collect()
    }

    /// Links unattributed posts of `username` to the lead.
    pub async fn attach_outreach_posts(
        &self,
        campaign_id: Uuid,
        username: &str,
        lead_id: Uuid,
    ) -> anyhow::Result<u64> {
        let res = sqlx::query(
            r#"UPDATE outreach_posts SET lead_id = ?, data = json_set(data, '$.lead_id', ?)
               WHERE campaign_id = ? AND author_username = ? AND lead_id IS NULL"#,
        )
        .bind(lead_id.to_string())
        .bind(lead_id.to_string())
        .bind(campaign_id.to_string())
        .bind(normalize_username(username))
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected())
    }

    // ── drafts ───────────────────────────────────────────────────────────

    pub async fn insert_outreach_draft(&self, d: &OutreachDraft) -> anyhow::Result<()> {
        sqlx::query(
            r#"INSERT INTO outreach_drafts (id, campaign_id, lead_id, status, data, created_at)
               VALUES (?, ?, ?, ?, ?, ?)"#,
        )
        .bind(d.id.to_string())
        .bind(d.campaign_id.to_string())
        .bind(d.lead_id.map(|v| v.to_string()))
        .bind(d.status.as_str())
        .bind(serde_json::to_string(d)?)
        .bind(ts(d.created_at))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get_outreach_draft(&self, id: Uuid) -> anyhow::Result<Option<OutreachDraft>> {
        let row = sqlx::query_as::<_, DataRow>("SELECT data FROM outreach_drafts WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        row.map(|r| decode(&r.data)).transpose()
    }

    pub async fn list_outreach_drafts(
        &self,
        campaign_id: Uuid,
        status: Option<DraftStatus>,
    ) -> anyhow::Result<Vec<OutreachDraft>> {
        let rows = sqlx::query_as::<_, DataRow>(
            r#"SELECT data FROM outreach_drafts
               WHERE campaign_id = ? AND (? IS NULL OR status = ?)
               ORDER BY created_at"#,
        )
        .bind(campaign_id.to_string())
        .bind(status.map(|s| s.as_str()))
        .bind(status.map(|s| s.as_str()))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|r| decode(&r.data)).collect()
    }

    /// Writes `d` only if the stored status is still `expected`
    /// (compare-and-set). Returns `false` when someone else moved it first.
    pub async fn transition_outreach_draft(
        &self,
        d: &OutreachDraft,
        expected: DraftStatus,
    ) -> anyhow::Result<bool> {
        let res = sqlx::query(
            "UPDATE outreach_drafts SET status = ?, lead_id = ?, data = ? WHERE id = ? AND status = ?",
        )
        .bind(d.status.as_str())
        .bind(d.lead_id.map(|v| v.to_string()))
        .bind(serde_json::to_string(d)?)
        .bind(d.id.to_string())
        .bind(expected.as_str())
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    // ── send ledger ──────────────────────────────────────────────────────

    /// Reserves one outbound message against the bot's daily cap and, for
    /// groups, the per-chat minute rate. The row is `pending` until
    /// [`Storage::finish_outreach_message`]; pending rows count toward limits.
    #[allow(clippy::too_many_arguments)]
    pub async fn reserve_outreach_message(
        &self,
        id: Uuid,
        draft_id: Uuid,
        connection_id: Uuid,
        campaign_id: Uuid,
        lead_id: Option<Uuid>,
        channel: SendChannel,
        chat: &str,
        now: DateTime<Utc>,
    ) -> anyhow::Result<SendReservation> {
        let day_start = ts(now - Duration::hours(24));
        let minute_start = ts(now - Duration::seconds(60));
        let is_group = matches!(channel, SendChannel::GroupReply) as i64;
        let res = sqlx::query(
            r#"INSERT INTO outreach_messages
               (id, draft_id, connection_id, campaign_id, lead_id, direction, channel, chat, status, at)
               SELECT ?, ?, ?, ?, ?, 'out', ?, ?, 'pending', ?
               WHERE (SELECT COUNT(*) FROM outreach_messages
                      WHERE connection_id = ? AND direction = 'out'
                        AND status IN ('pending', 'sent') AND at > ?) < ?
                 AND (? = 0 OR (SELECT COUNT(*) FROM outreach_messages
                      WHERE chat = ? AND direction = 'out'
                        AND status IN ('pending', 'sent') AND at > ?) < ?)
               ON CONFLICT(draft_id) DO UPDATE SET
                 id = excluded.id, status = 'pending', at = excluded.at,
                 error = NULL, telegram_message_id = NULL
               WHERE outreach_messages.status = 'failed'"#,
        )
        .bind(id.to_string())
        .bind(draft_id.to_string())
        .bind(connection_id.to_string())
        .bind(campaign_id.to_string())
        .bind(lead_id.map(|v| v.to_string()))
        .bind(channel.as_str())
        .bind(chat)
        .bind(ts(now))
        .bind(connection_id.to_string())
        .bind(&day_start)
        .bind(DAILY_SEND_CAP as i64)
        .bind(is_group)
        .bind(chat)
        .bind(&minute_start)
        .bind(GROUP_SENDS_PER_MINUTE as i64)
        .execute(&self.pool)
        .await?;
        if res.rows_affected() == 1 {
            return Ok(SendReservation::Reserved);
        }
        let existing: Option<(String,)> =
            sqlx::query_as("SELECT status FROM outreach_messages WHERE draft_id = ?")
                .bind(draft_id.to_string())
                .fetch_optional(&self.pool)
                .await?;
        if matches!(existing, Some((ref st,)) if st != "failed") {
            return Ok(SendReservation::AlreadyReserved);
        }
        let (daily,): (i64,) = sqlx::query_as(
            r#"SELECT COUNT(*) FROM outreach_messages
               WHERE connection_id = ? AND direction = 'out'
                 AND status IN ('pending', 'sent') AND at > ?"#,
        )
        .bind(connection_id.to_string())
        .bind(&day_start)
        .fetch_one(&self.pool)
        .await?;
        Ok(if daily >= DAILY_SEND_CAP as i64 {
            SendReservation::DailyCapReached
        } else {
            SendReservation::GroupRateReached
        })
    }

    pub async fn finish_outreach_message(
        &self,
        id: Uuid,
        sent: bool,
        telegram_message_id: Option<i64>,
        error: Option<&str>,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE outreach_messages SET status = ?, telegram_message_id = ?, error = ? WHERE id = ?",
        )
        .bind(if sent { "sent" } else { "failed" })
        .bind(telegram_message_id)
        .bind(error)
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn record_inbound_outreach_message(
        &self,
        connection_id: Uuid,
        campaign_id: Option<Uuid>,
        lead_id: Option<Uuid>,
        chat: &str,
        telegram_message_id: Option<i64>,
        now: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        sqlx::query(
            r#"INSERT INTO outreach_messages
               (id, connection_id, campaign_id, lead_id, direction, channel, chat, status, telegram_message_id, at)
               VALUES (?, ?, ?, ?, 'in', 'bot_dm', ?, 'received', ?, ?)"#,
        )
        .bind(Uuid::now_v7().to_string())
        .bind(connection_id.to_string())
        .bind(campaign_id.map(|v| v.to_string()))
        .bind(lead_id.map(|v| v.to_string()))
        .bind(chat)
        .bind(telegram_message_id)
        .bind(ts(now))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Outbound messages sent or reserved by a connection in the last 24h.
    pub async fn outreach_sends_last_day(
        &self,
        connection_id: Uuid,
        now: DateTime<Utc>,
    ) -> anyhow::Result<u64> {
        let (n,): (i64,) = sqlx::query_as(
            r#"SELECT COUNT(*) FROM outreach_messages
               WHERE connection_id = ? AND direction = 'out'
                 AND status IN ('pending', 'sent') AND at > ?"#,
        )
        .bind(connection_id.to_string())
        .bind(ts(now - Duration::hours(24)))
        .fetch_one(&self.pool)
        .await?;
        Ok(n as u64)
    }

    // ── updates, opt-outs, errors, bot state ─────────────────────────────

    /// `true` the first time an update is seen; `false` for a redelivery.
    pub async fn claim_outreach_update(
        &self,
        connection_id: Uuid,
        update_id: i64,
        now: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let res = sqlx::query(
            "INSERT OR IGNORE INTO outreach_processed_updates (connection_id, update_id, at) VALUES (?, ?, ?)",
        )
        .bind(connection_id.to_string())
        .bind(update_id)
        .bind(ts(now))
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    pub async fn add_outreach_suppression(
        &self,
        keys: &[String],
        reason: &str,
        now: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        for k in keys {
            sqlx::query(
                "INSERT OR IGNORE INTO outreach_suppression (key, reason, at) VALUES (?, ?, ?)",
            )
            .bind(k)
            .bind(reason)
            .bind(ts(now))
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    pub async fn is_outreach_suppressed(&self, keys: &[String]) -> anyhow::Result<bool> {
        for k in keys {
            let hit: Option<(String,)> =
                sqlx::query_as("SELECT key FROM outreach_suppression WHERE key = ?")
                    .bind(k)
                    .fetch_optional(&self.pool)
                    .await?;
            if hit.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub async fn log_outreach_error(
        &self,
        campaign_id: Option<Uuid>,
        connection_id: Option<Uuid>,
        kind: &str,
        message: &str,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO outreach_errors (id, campaign_id, connection_id, kind, message, at) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(campaign_id.map(|v| v.to_string()))
        .bind(connection_id.map(|v| v.to_string()))
        .bind(kind)
        .bind(message)
        .bind(ts(Utc::now()))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_outreach_errors(
        &self,
        campaign_id: Uuid,
        limit: u32,
    ) -> anyhow::Result<Vec<OutreachErrorEntry>> {
        Ok(sqlx::query_as::<_, OutreachErrorEntry>(
            r#"SELECT id, campaign_id, connection_id, kind, message, at FROM outreach_errors
               WHERE campaign_id = ? ORDER BY at DESC LIMIT ?"#,
        )
        .bind(campaign_id.to_string())
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn outreach_update_offset(&self, connection_id: Uuid) -> anyhow::Result<i64> {
        let row: Option<(i64,)> =
            sqlx::query_as("SELECT update_offset FROM outreach_bot_state WHERE connection_id = ?")
                .bind(connection_id.to_string())
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|r| r.0).unwrap_or(0))
    }

    pub async fn set_outreach_update_offset(
        &self,
        connection_id: Uuid,
        offset: i64,
    ) -> anyhow::Result<()> {
        sqlx::query(
            r#"INSERT INTO outreach_bot_state (connection_id, update_offset) VALUES (?, ?)
               ON CONFLICT(connection_id) DO UPDATE SET update_offset = MAX(update_offset, excluded.update_offset)"#,
        )
        .bind(connection_id.to_string())
        .bind(offset)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // ── metrics ──────────────────────────────────────────────────────────

    pub async fn outreach_metrics(
        &self,
        campaign: &OutreachCampaign,
    ) -> anyhow::Result<OutreachMetrics> {
        let id = campaign.id.to_string();
        let count = |sql: &'static str| {
            let id = id.clone();
            async move {
                let (n,): (i64,) = sqlx::query_as(sql).bind(id).fetch_one(&self.pool).await?;
                anyhow::Ok(n as u64)
            }
        };
        Ok(OutreachMetrics {
            communities: count("SELECT COUNT(*) FROM outreach_communities WHERE campaign_id = ?").await?,
            found: count("SELECT COUNT(*) FROM outreach_leads WHERE campaign_id = ?").await?,
            inbound: count(
                "SELECT COUNT(*) FROM outreach_leads WHERE campaign_id = ? AND source IN ('bot_inbound', 'deep_link')",
            )
            .await?,
            qualified: count("SELECT COUNT(*) FROM outreach_leads WHERE campaign_id = ? AND qualified = 1").await?,
            contacted: count(
                "SELECT COUNT(*) FROM outreach_leads WHERE campaign_id = ? AND messages_sent > 0",
            )
            .await?,
            replies: count("SELECT COUNT(*) FROM outreach_leads WHERE campaign_id = ? AND replied = 1").await?,
            interested: count(
                "SELECT COUNT(*) FROM outreach_leads WHERE campaign_id = ? AND stage IN ('interested', 'converted')",
            )
            .await?,
            converted: count(
                "SELECT COUNT(*) FROM outreach_leads WHERE campaign_id = ? AND stage = 'converted'",
            )
            .await?,
            rejected: count(
                "SELECT COUNT(*) FROM outreach_leads WHERE campaign_id = ? AND stage = 'rejected'",
            )
            .await?,
            opt_outs: count(
                "SELECT COUNT(*) FROM outreach_leads WHERE campaign_id = ? AND consent = 'opted_out'",
            )
            .await?,
            drafts_pending: count(
                "SELECT COUNT(*) FROM outreach_drafts WHERE campaign_id = ? AND status IN ('draft', 'approved')",
            )
            .await?,
            messages_sent: count(
                "SELECT COUNT(*) FROM outreach_messages WHERE campaign_id = ? AND direction = 'out' AND status = 'sent'",
            )
            .await?,
            errors: count("SELECT COUNT(*) FROM outreach_errors WHERE campaign_id = ?").await?,
            spend: campaign.spend,
            cac: None,
            reply_rate: 0.0,
        }
        .finish())
    }

    /// Lifts an opt-out (the person started the bot again on their own).
    pub async fn remove_outreach_suppression(&self, keys: &[String]) -> anyhow::Result<()> {
        for k in keys {
            sqlx::query("DELETE FROM outreach_suppression WHERE key = ?")
                .bind(k)
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }
}
