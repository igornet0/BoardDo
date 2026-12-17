//! Custom tool grants, the run ledger and schedules.
//!
//! `custom_tool_runs` is both the idempotency journal and the budget meter of
//! sandbox runs: a run is reserved by one atomic `INSERT … SELECT … WHERE`
//! that checks the grant's 24h limits, so concurrent callers can not overspend
//! and a repeated idempotency key can not execute twice.

use boarddo_shared::v2::{
    SCHEDULE_MAX_CONSECUTIVE_FAILURES, ToolAuditEntry, ToolGrant, ToolPermissions, ToolSchedule,
};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde_json::Value;
use sqlx::FromRow;
use uuid::Uuid;

use super::{Storage, parse_dt};

/// One fixed timestamp format so SQL string comparison orders correctly.
fn ts(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Micros, true)
}

/// A run to reserve before the sandbox starts.
#[derive(Debug, Clone)]
pub struct RunReservation {
    pub id: Uuid,
    pub tool_id: Uuid,
    pub principal: String,
    pub grant_id: Option<Uuid>,
    /// Caller key; `None` makes the run unique by its id.
    pub idempotency_key: Option<String>,
    /// `run` or `test`.
    pub kind: &'static str,
    /// Wall time charged while the run is in flight (the sandbox timeout).
    pub reserved_ms: u64,
    pub max_runs_per_day: Option<u32>,
    pub max_duration_ms_per_day: Option<u64>,
    pub now: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RunClaim {
    /// Reserved: execute, then [`Storage::finish_tool_run`].
    Reserved,
    /// Same key already finished: reuse the stored response.
    Done(Value),
    /// Same key is executing now.
    InFlight,
    /// Same key was cut off by a crash; its effect is unknown.
    Interrupted,
    /// Same key belongs to another tool.
    KeyReused,
    /// The grant's daily budget does not allow this run.
    BudgetExceeded,
}

/// Ledger row as shown to an operator.
#[derive(Debug, Clone, serde::Serialize, FromRow)]
pub struct ToolRunEntry {
    pub id: String,
    pub tool_id: String,
    pub principal: String,
    pub grant_id: Option<String>,
    pub idempotency_key: String,
    pub kind: String,
    pub status: String,
    pub execution_id: Option<String>,
    pub reserved_ms: i64,
    pub duration_ms: Option<i64>,
    pub started_at: String,
    pub finished_at: Option<String>,
}

/// Usage of a grant over the last 24h.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct GrantUsage {
    pub runs: u64,
    pub duration_ms: u64,
}

#[derive(FromRow)]
struct GrantRow {
    id: String,
    tool_id: String,
    principal: String,
    role: String,
    permissions: String,
    max_runs_per_day: Option<i64>,
    max_duration_ms_per_day: Option<i64>,
    expires_at: Option<String>,
    revoked_at: Option<String>,
    created_by: String,
    created_at: String,
}

#[derive(FromRow)]
struct AuditRow {
    id: String,
    tool_id: String,
    tool_name: String,
    actor: String,
    action: String,
    version: Option<i64>,
    summary: String,
    at: String,
}

#[derive(FromRow)]
struct ScheduleRow {
    id: String,
    tool_id: String,
    principal: String,
    input: String,
    interval_secs: i64,
    next_run_at: String,
    enabled: i64,
    last_run_at: Option<String>,
    last_status: Option<String>,
    last_error: Option<String>,
    last_execution_id: Option<String>,
    consecutive_failures: i64,
    created_at: String,
}

const GRANT_COLS: &str = "id, tool_id, principal, role, permissions, max_runs_per_day,
    max_duration_ms_per_day, expires_at, revoked_at, created_by, created_at";
const SCHEDULE_COLS: &str = "id, tool_id, principal, input, interval_secs, next_run_at, enabled,
    last_run_at, last_status, last_error, last_execution_id, consecutive_failures, created_at";

/// Finished runs count their real duration; in-flight and interrupted runs
/// count their full reservation (an interrupted run may have used all of it).
const USAGE_MS: &str = "COALESCE(SUM(CASE WHEN status = 'done' THEN COALESCE(duration_ms, 0) ELSE reserved_ms END), 0)";

impl Storage {
    pub async fn migrate_tool_grants(&self) -> anyhow::Result<()> {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS custom_tool_grants (
                id TEXT PRIMARY KEY NOT NULL,
                tool_id TEXT NOT NULL REFERENCES custom_tools(id) ON DELETE CASCADE,
                principal TEXT NOT NULL,
                permissions TEXT NOT NULL,
                max_runs_per_day INTEGER,
                max_duration_ms_per_day INTEGER,
                expires_at TEXT,
                revoked_at TEXT,
                created_by TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_custom_tool_grants_tool
                ON custom_tool_grants(tool_id, principal);

            CREATE TABLE IF NOT EXISTS custom_tool_runs (
                id TEXT PRIMARY KEY NOT NULL,
                tool_id TEXT NOT NULL REFERENCES custom_tools(id) ON DELETE CASCADE,
                principal TEXT NOT NULL,
                grant_id TEXT,
                idempotency_key TEXT NOT NULL,
                kind TEXT NOT NULL,
                status TEXT NOT NULL,
                execution_id TEXT,
                reserved_ms INTEGER NOT NULL,
                duration_ms INTEGER,
                response TEXT,
                started_at TEXT NOT NULL,
                finished_at TEXT,
                UNIQUE(principal, idempotency_key)
            );
            CREATE INDEX IF NOT EXISTS idx_custom_tool_runs_grant
                ON custom_tool_runs(grant_id, started_at);
            CREATE INDEX IF NOT EXISTS idx_custom_tool_runs_tool
                ON custom_tool_runs(tool_id, started_at);

            CREATE TABLE IF NOT EXISTS custom_tool_schedules (
                id TEXT PRIMARY KEY NOT NULL,
                tool_id TEXT NOT NULL REFERENCES custom_tools(id) ON DELETE CASCADE,
                principal TEXT NOT NULL,
                input TEXT NOT NULL,
                interval_secs INTEGER NOT NULL,
                next_run_at TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1,
                last_run_at TEXT,
                last_status TEXT,
                last_error TEXT,
                last_execution_id TEXT,
                consecutive_failures INTEGER NOT NULL DEFAULT 0,
                lease_until TEXT,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_custom_tool_schedules_due
                ON custom_tool_schedules(enabled, next_run_at);

            CREATE TABLE IF NOT EXISTS custom_tool_audit (
                id TEXT PRIMARY KEY NOT NULL,
                tool_id TEXT NOT NULL,
                tool_name TEXT NOT NULL,
                actor TEXT NOT NULL,
                action TEXT NOT NULL,
                version INTEGER,
                summary TEXT NOT NULL,
                at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_custom_tool_audit_tool
                ON custom_tool_audit(tool_id, at);
            "#,
        )
        .execute(self.pool())
        .await?;
        // Pre-role databases: every existing grant was a run grant.
        if let Err(e) = sqlx::query(
            "ALTER TABLE custom_tool_grants ADD COLUMN role TEXT NOT NULL DEFAULT 'executor'",
        )
        .execute(self.pool())
        .await
        {
            if !e.to_string().contains("duplicate column") {
                return Err(e.into());
            }
        }
        Ok(())
    }

    // ── audit ────────────────────────────────────────────────────────────

    /// Append-only record of who changed a tool and how. Kept after the
    /// tool is deleted (no foreign key) so deletions stay attributable.
    pub async fn insert_tool_audit(&self, e: &ToolAuditEntry) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO custom_tool_audit (id, tool_id, tool_name, actor, action, version, summary, at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        )
        .bind(e.id.to_string())
        .bind(e.tool_id.to_string())
        .bind(&e.tool_name)
        .bind(&e.actor)
        .bind(&e.action)
        .bind(e.version.map(|v| v as i64))
        .bind(serde_json::to_string(&e.summary)?)
        .bind(ts(e.at))
        .execute(self.pool())
        .await?;
        Ok(())
    }

    pub async fn list_tool_audit(
        &self,
        tool_id: Uuid,
        limit: u32,
    ) -> anyhow::Result<Vec<ToolAuditEntry>> {
        let rows: Vec<AuditRow> = sqlx::query_as(
            "SELECT id, tool_id, tool_name, actor, action, version, summary, at
             FROM custom_tool_audit WHERE tool_id = ?1 ORDER BY at DESC, id DESC LIMIT ?2",
        )
        .bind(tool_id.to_string())
        .bind(limit as i64)
        .fetch_all(self.pool())
        .await?;
        rows.into_iter()
            .map(|r| {
                Ok(ToolAuditEntry {
                    id: Uuid::parse_str(&r.id)?,
                    tool_id: Uuid::parse_str(&r.tool_id)?,
                    tool_name: r.tool_name,
                    actor: r.actor,
                    action: r.action,
                    version: r.version.map(|v| v.max(0) as u32),
                    summary: serde_json::from_str(&r.summary)?,
                    at: parse_dt(&r.at)?,
                })
            })
            .collect()
    }

    // ── grants ───────────────────────────────────────────────────────────

    pub async fn insert_tool_grant(&self, g: &ToolGrant) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO custom_tool_grants
               (id, tool_id, principal, permissions, max_runs_per_day, max_duration_ms_per_day,
                expires_at, revoked_at, created_by, created_at, role)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        )
        .bind(g.id.to_string())
        .bind(g.tool_id.to_string())
        .bind(&g.principal)
        .bind(serde_json::to_string(&g.permissions)?)
        .bind(g.max_runs_per_day.map(|v| v as i64))
        .bind(g.max_duration_ms_per_day.map(|v| v as i64))
        .bind(g.expires_at.map(ts))
        .bind(g.revoked_at.map(ts))
        .bind(&g.created_by)
        .bind(ts(g.created_at))
        .bind(&g.role)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    pub async fn get_tool_grant(&self, id: Uuid) -> anyhow::Result<Option<ToolGrant>> {
        let row: Option<GrantRow> = sqlx::query_as(&format!(
            "SELECT {GRANT_COLS} FROM custom_tool_grants WHERE id = ?1"
        ))
        .bind(id.to_string())
        .fetch_optional(self.pool())
        .await?;
        row.map(row_to_grant).transpose()
    }

    pub async fn list_tool_grants(&self, tool_id: Uuid) -> anyhow::Result<Vec<ToolGrant>> {
        let rows: Vec<GrantRow> = sqlx::query_as(&format!(
            "SELECT {GRANT_COLS} FROM custom_tool_grants WHERE tool_id = ?1 ORDER BY created_at"
        ))
        .bind(tool_id.to_string())
        .fetch_all(self.pool())
        .await?;
        rows.into_iter().map(row_to_grant).collect()
    }

    pub async fn list_tool_grants_for(
        &self,
        tool_id: Uuid,
        principal: &str,
    ) -> anyhow::Result<Vec<ToolGrant>> {
        let rows: Vec<GrantRow> = sqlx::query_as(&format!(
            "SELECT {GRANT_COLS} FROM custom_tool_grants
             WHERE tool_id = ?1 AND principal = ?2 ORDER BY created_at"
        ))
        .bind(tool_id.to_string())
        .bind(principal)
        .fetch_all(self.pool())
        .await?;
        rows.into_iter().map(row_to_grant).collect()
    }

    /// Returns false when the grant does not exist or was already revoked.
    pub async fn revoke_tool_grant(&self, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<bool> {
        let r = sqlx::query(
            "UPDATE custom_tool_grants SET revoked_at = ?2 WHERE id = ?1 AND revoked_at IS NULL",
        )
        .bind(id.to_string())
        .bind(ts(now))
        .execute(self.pool())
        .await?;
        Ok(r.rows_affected() == 1)
    }

    pub async fn tool_grant_usage(
        &self,
        grant_id: Uuid,
        now: DateTime<Utc>,
    ) -> anyhow::Result<GrantUsage> {
        let row: (i64, i64) = sqlx::query_as(&format!(
            "SELECT COUNT(*), {USAGE_MS} FROM custom_tool_runs
             WHERE grant_id = ?1 AND started_at >= ?2"
        ))
        .bind(grant_id.to_string())
        .bind(ts(now - Duration::hours(24)))
        .fetch_one(self.pool())
        .await?;
        Ok(GrantUsage {
            runs: row.0.max(0) as u64,
            duration_ms: row.1.max(0) as u64,
        })
    }

    // ── run ledger ───────────────────────────────────────────────────────

    pub async fn reserve_tool_run(&self, r: &RunReservation) -> anyhow::Result<RunClaim> {
        let key = r
            .idempotency_key
            .clone()
            .unwrap_or_else(|| format!("run:{}", r.id));
        let cutoff = ts(r.now - Duration::hours(24));
        let grant = r.grant_id.map(|g| g.to_string());
        let max_runs = r.max_runs_per_day.map(|v| v as i64);
        let max_ms = r.max_duration_ms_per_day.map(|v| v as i64);
        let inserted = sqlx::query(&format!(
            "INSERT INTO custom_tool_runs
               (id, tool_id, principal, grant_id, idempotency_key, kind, status,
                reserved_ms, started_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, 'running', ?7, ?8
             WHERE (?9 IS NULL OR (SELECT COUNT(*) FROM custom_tool_runs
                                   WHERE grant_id = ?4 AND started_at >= ?11) < ?9)
               AND (?10 IS NULL OR (SELECT {USAGE_MS} FROM custom_tool_runs
                                    WHERE grant_id = ?4 AND started_at >= ?11) + ?7 <= ?10)
             ON CONFLICT(principal, idempotency_key) DO NOTHING"
        ))
        .bind(r.id.to_string())
        .bind(r.tool_id.to_string())
        .bind(&r.principal)
        .bind(&grant)
        .bind(&key)
        .bind(r.kind)
        .bind(r.reserved_ms as i64)
        .bind(ts(r.now))
        .bind(max_runs)
        .bind(max_ms)
        .bind(&cutoff)
        .execute(self.pool())
        .await?;
        if inserted.rows_affected() == 1 {
            return Ok(RunClaim::Reserved);
        }
        let existing: Option<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT tool_id, status, response FROM custom_tool_runs
             WHERE principal = ?1 AND idempotency_key = ?2",
        )
        .bind(&r.principal)
        .bind(&key)
        .fetch_optional(self.pool())
        .await?;
        Ok(match existing {
            None => RunClaim::BudgetExceeded,
            Some((tool_id, _, _)) if tool_id != r.tool_id.to_string() => RunClaim::KeyReused,
            Some((_, status, response)) => match status.as_str() {
                "done" => RunClaim::Done(match response {
                    Some(s) => serde_json::from_str(&s)?,
                    None => Value::Null,
                }),
                "running" => RunClaim::InFlight,
                _ => RunClaim::Interrupted,
            },
        })
    }

    pub async fn finish_tool_run(
        &self,
        id: Uuid,
        execution_id: Option<Uuid>,
        duration_ms: u64,
        response: &Value,
        now: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE custom_tool_runs
             SET status = 'done', execution_id = ?2, duration_ms = ?3, response = ?4,
                 finished_at = ?5
             WHERE id = ?1 AND status = 'running'",
        )
        .bind(id.to_string())
        .bind(execution_id.map(|e| e.to_string()))
        .bind(duration_ms as i64)
        .bind(serde_json::to_string(response)?)
        .bind(ts(now))
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Startup recovery: runs left `running` by a dead process may or may not
    /// have taken effect. They keep their budget charge and their key can not
    /// be re-executed.
    pub async fn interrupt_running_tool_runs(&self, now: DateTime<Utc>) -> anyhow::Result<u64> {
        let r = sqlx::query(
            "UPDATE custom_tool_runs SET status = 'interrupted', finished_at = ?1
             WHERE status = 'running'",
        )
        .bind(ts(now))
        .execute(self.pool())
        .await?;
        Ok(r.rows_affected())
    }

    pub async fn list_tool_runs(
        &self,
        tool_id: Uuid,
        limit: u32,
    ) -> anyhow::Result<Vec<ToolRunEntry>> {
        Ok(sqlx::query_as(
            "SELECT id, tool_id, principal, grant_id, idempotency_key, kind, status, execution_id,
                    reserved_ms, duration_ms, started_at, finished_at
             FROM custom_tool_runs WHERE tool_id = ?1 ORDER BY started_at DESC LIMIT ?2",
        )
        .bind(tool_id.to_string())
        .bind(limit as i64)
        .fetch_all(self.pool())
        .await?)
    }

    // ── schedules ────────────────────────────────────────────────────────

    pub async fn insert_tool_schedule(&self, s: &ToolSchedule) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO custom_tool_schedules
               (id, tool_id, principal, input, interval_secs, next_run_at, enabled,
                consecutive_failures, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        )
        .bind(s.id.to_string())
        .bind(s.tool_id.to_string())
        .bind(&s.principal)
        .bind(serde_json::to_string(&s.input)?)
        .bind(s.interval_secs as i64)
        .bind(ts(s.next_run_at))
        .bind(s.enabled as i64)
        .bind(s.consecutive_failures as i64)
        .bind(ts(s.created_at))
        .execute(self.pool())
        .await?;
        Ok(())
    }

    pub async fn get_tool_schedule(&self, id: Uuid) -> anyhow::Result<Option<ToolSchedule>> {
        let row: Option<ScheduleRow> = sqlx::query_as(&format!(
            "SELECT {SCHEDULE_COLS} FROM custom_tool_schedules WHERE id = ?1"
        ))
        .bind(id.to_string())
        .fetch_optional(self.pool())
        .await?;
        row.map(row_to_schedule).transpose()
    }

    pub async fn list_tool_schedules(&self) -> anyhow::Result<Vec<ToolSchedule>> {
        let rows: Vec<ScheduleRow> = sqlx::query_as(&format!(
            "SELECT {SCHEDULE_COLS} FROM custom_tool_schedules ORDER BY created_at"
        ))
        .fetch_all(self.pool())
        .await?;
        rows.into_iter().map(row_to_schedule).collect()
    }

    /// Edits by the operator. Re-enabling resets the failure streak.
    pub async fn update_tool_schedule_settings(
        &self,
        id: Uuid,
        enabled: bool,
        interval_secs: u64,
        input: &Value,
        next_run_at: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let r = sqlx::query(
            "UPDATE custom_tool_schedules
             SET enabled = ?2, interval_secs = ?3, input = ?4, next_run_at = ?5,
                 consecutive_failures = CASE WHEN ?2 = 1 AND enabled = 0 THEN 0
                                             ELSE consecutive_failures END
             WHERE id = ?1",
        )
        .bind(id.to_string())
        .bind(enabled as i64)
        .bind(interval_secs as i64)
        .bind(serde_json::to_string(input)?)
        .bind(ts(next_run_at))
        .execute(self.pool())
        .await?;
        Ok(r.rows_affected() == 1)
    }

    pub async fn delete_tool_schedule(&self, id: Uuid) -> anyhow::Result<bool> {
        let r = sqlx::query("DELETE FROM custom_tool_schedules WHERE id = ?1")
            .bind(id.to_string())
            .execute(self.pool())
            .await?;
        Ok(r.rows_affected() == 1)
    }

    /// Atomically leases one due schedule; another worker can not take it
    /// until the lease runs out or the run is completed.
    pub async fn claim_due_tool_schedule(
        &self,
        now: DateTime<Utc>,
        lease_until: DateTime<Utc>,
    ) -> anyhow::Result<Option<ToolSchedule>> {
        let now_s = ts(now);
        let claimed: Option<(String,)> = sqlx::query_as(
            "UPDATE custom_tool_schedules SET lease_until = ?2
             WHERE id = (SELECT id FROM custom_tool_schedules
                         WHERE enabled = 1 AND next_run_at <= ?1
                           AND (lease_until IS NULL OR lease_until < ?1)
                         ORDER BY next_run_at LIMIT 1)
               AND enabled = 1 AND next_run_at <= ?1
               AND (lease_until IS NULL OR lease_until < ?1)
             RETURNING id",
        )
        .bind(&now_s)
        .bind(ts(lease_until))
        .fetch_optional(self.pool())
        .await?;
        match claimed {
            Some((id,)) => self.get_tool_schedule(Uuid::parse_str(&id)?).await,
            None => Ok(None),
        }
    }

    /// Records the outcome of the slot `slot` and moves the schedule on.
    /// Guarded by the slot so a stale worker can not overwrite a newer run.
    #[allow(clippy::too_many_arguments)]
    pub async fn complete_tool_schedule_run(
        &self,
        id: Uuid,
        slot: DateTime<Utc>,
        next_run_at: DateTime<Utc>,
        success: bool,
        status: &str,
        error: Option<&str>,
        execution_id: Option<Uuid>,
        now: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let r = sqlx::query(
            "UPDATE custom_tool_schedules
             SET next_run_at = ?3, last_run_at = ?4, last_status = ?5, last_error = ?6,
                 last_execution_id = ?7, lease_until = NULL,
                 consecutive_failures = CASE WHEN ?8 = 1 THEN 0 ELSE consecutive_failures + 1 END,
                 enabled = CASE WHEN ?8 = 0 AND consecutive_failures + 1 >= ?9 THEN 0
                                ELSE enabled END
             WHERE id = ?1 AND next_run_at = ?2",
        )
        .bind(id.to_string())
        .bind(ts(slot))
        .bind(ts(next_run_at))
        .bind(ts(now))
        .bind(status)
        .bind(error)
        .bind(execution_id.map(|e| e.to_string()))
        .bind(success as i64)
        .bind(SCHEDULE_MAX_CONSECUTIVE_FAILURES as i64)
        .execute(self.pool())
        .await?;
        Ok(r.rows_affected() == 1)
    }

    /// Startup recovery: leases of a dead process are released.
    pub async fn release_tool_schedule_leases(&self) -> anyhow::Result<u64> {
        let r = sqlx::query(
            "UPDATE custom_tool_schedules SET lease_until = NULL WHERE lease_until IS NOT NULL",
        )
        .execute(self.pool())
        .await?;
        Ok(r.rows_affected())
    }
}

fn opt_dt(s: Option<String>) -> anyhow::Result<Option<DateTime<Utc>>> {
    s.as_deref().map(parse_dt).transpose()
}

fn row_to_grant(r: GrantRow) -> anyhow::Result<ToolGrant> {
    Ok(ToolGrant {
        id: Uuid::parse_str(&r.id)?,
        tool_id: Uuid::parse_str(&r.tool_id)?,
        principal: r.principal,
        role: r.role,
        permissions: serde_json::from_str::<ToolPermissions>(&r.permissions)?,
        max_runs_per_day: r.max_runs_per_day.map(|v| v.max(0) as u32),
        max_duration_ms_per_day: r.max_duration_ms_per_day.map(|v| v.max(0) as u64),
        expires_at: opt_dt(r.expires_at)?,
        revoked_at: opt_dt(r.revoked_at)?,
        created_by: r.created_by,
        created_at: parse_dt(&r.created_at)?,
    })
}

fn row_to_schedule(r: ScheduleRow) -> anyhow::Result<ToolSchedule> {
    Ok(ToolSchedule {
        id: Uuid::parse_str(&r.id)?,
        tool_id: Uuid::parse_str(&r.tool_id)?,
        principal: r.principal,
        input: serde_json::from_str(&r.input)?,
        interval_secs: r.interval_secs.max(0) as u64,
        next_run_at: parse_dt(&r.next_run_at)?,
        enabled: r.enabled != 0,
        last_run_at: opt_dt(r.last_run_at)?,
        last_status: r.last_status,
        last_error: r.last_error,
        last_execution_id: r
            .last_execution_id
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()?,
        consecutive_failures: r.consecutive_failures.max(0) as u32,
        created_at: parse_dt(&r.created_at)?,
    })
}
