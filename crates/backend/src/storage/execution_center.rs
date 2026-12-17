//! Execution Center: reads events from every engine's own tables and merges
//! them into one feed, plus a per-engine state summary.
//!
//! Each source is read newest-first with keyset paging. A source that is
//! not read to its end reports a horizon (the oldest timestamp it reached);
//! [`merge_feed_bounded`] drops everything at or below the newest horizon, so
//! a page never silently skips rows that were not read.

use boarddo_shared::v2::{
    EngineState, ExecutionCenterState, FeedItem, FeedLevel, FeedPage, FeedQuery, FeedSource,
    LedgerEntry, approval_level, goal_audit_level, merge_feed_bounded, python_tool_level,
    tool_call_level, workflow_level,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{FromRow, Row};
use uuid::Uuid;

use super::{Storage, parse_dt};

/// Rows read per source before stopping is considered (see `scan`).
const SCAN_SOFT_CAP: usize = 20_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sub {
    Exec,
    Node,
    Audit,
    Approval,
    Journal,
    Ledger,
    PyTool,
}

impl Sub {
    const ALL: [Sub; 7] = [
        Sub::Exec,
        Sub::Node,
        Sub::Audit,
        Sub::Approval,
        Sub::Journal,
        Sub::Ledger,
        Sub::PyTool,
    ];

    fn source(self) -> FeedSource {
        match self {
            Sub::Exec | Sub::Node => FeedSource::Workflow,
            Sub::Audit => FeedSource::Goal,
            Sub::Approval => FeedSource::Approval,
            Sub::Journal => FeedSource::ToolCall,
            Sub::Ledger => FeedSource::ModelCall,
            Sub::PyTool => FeedSource::PythonTool,
        }
    }

    /// Whether this sub-source can be attributed to the run / workflow
    /// filters of `q`. Sources without such a link are excluded instead of
    /// leaking unrelated events into a scoped feed.
    fn scoped(self, q: &FeedQuery) -> bool {
        let run_ok = q.run_id.is_none()
            || matches!(
                self,
                Sub::Audit | Sub::Approval | Sub::Journal | Sub::Ledger
            );
        let wf_ok = q.workflow_id.is_none() || matches!(self, Sub::Exec | Sub::Node | Sub::Ledger);
        run_ok && wf_ok
    }

    /// Every query yields `fat` (event time), `fid` (row id) and `c1..c7`
    /// as TEXT, and references `?5` (workflow id) and `?6` (run id).
    fn inner(self) -> &'static str {
        match self {
            Sub::Exec => {
                "SELECT COALESCE(e.finished_at, e.started_at) AS fat, e.id AS fid,
                        e.workflow_id AS c1, e.status AS c2, e.trigger_type AS c3, e.error AS c4,
                        w.name AS c5, CAST(e.workflow_version AS TEXT) AS c6, NULL AS c7
                 FROM executions e LEFT JOIN workflows w ON w.id = e.workflow_id
                 WHERE (?5 IS NULL OR e.workflow_id = ?5) AND (?6 IS NULL OR 1)"
            }
            Sub::Node => {
                "SELECT COALESCE(n.finished_at, n.started_at) AS fat, n.id AS fid,
                        e.workflow_id AS c1, n.status AS c2, n.node_id AS c3, n.error AS c4,
                        n.execution_id AS c5, w.name AS c6, NULL AS c7
                 FROM node_executions n
                 JOIN executions e ON e.id = n.execution_id
                 LEFT JOIN workflows w ON w.id = e.workflow_id
                 WHERE n.status = 'failed'
                   AND (?5 IS NULL OR e.workflow_id = ?5) AND (?6 IS NULL OR 1)"
            }
            Sub::Audit => {
                "SELECT a.at AS fat, a.id AS fid, a.run_id AS c1, a.kind AS c2, a.message AS c3,
                        a.payload AS c4, r.goal_id AS c5, NULL AS c6, NULL AS c7
                 FROM agent_audit a LEFT JOIN goal_runs r ON r.id = a.run_id
                 WHERE (?6 IS NULL OR a.run_id = ?6) AND (?5 IS NULL OR 1)"
            }
            Sub::Approval => {
                "SELECT COALESCE(resolved_at, created_at) AS fat, id AS fid, run_id AS c1,
                        goal_id AS c2, title AS c3, status AS c4, capability AS c5,
                        tool_type_id AS c6, description AS c7
                 FROM agent_approvals
                 WHERE (?6 IS NULL OR run_id = ?6) AND (?5 IS NULL OR 1)"
            }
            Sub::Journal => {
                "SELECT COALESCE(finished_at, started_at) AS fat, idempotency_key AS fid,
                        run_id AS c1, type_id AS c2, status AS c3, error AS c4,
                        CAST(retry_safe AS TEXT) AS c5, CAST(attempts AS TEXT) AS c6, result AS c7
                 FROM tool_call_journal
                 WHERE (?6 IS NULL OR run_id = ?6) AND (?5 IS NULL OR 1)"
            }
            Sub::Ledger => {
                "SELECT at AS fat, id AS fid, data AS c1, NULL AS c2, NULL AS c3, NULL AS c4,
                        NULL AS c5, NULL AS c6, NULL AS c7
                 FROM execution_ledger
                 WHERE (?6 IS NULL OR goal_run_id = ?6) AND (?5 IS NULL OR workflow_id = ?5)"
            }
            Sub::PyTool => {
                "SELECT x.created_at AS fat, x.id AS fid, x.tool_id AS c1, t.name AS c2,
                        x.status AS c3, x.error_type AS c4, x.message AS c5,
                        CAST(x.duration_ms AS TEXT) AS c6, CAST(x.version AS TEXT) AS c7
                 FROM custom_tool_executions x LEFT JOIN custom_tools t ON t.id = x.tool_id
                 WHERE (?5 IS NULL OR 1) AND (?6 IS NULL OR 1)"
            }
        }
    }
}

struct RawRow {
    fat: String,
    fid: String,
    c: [Option<String>; 7],
}

impl RawRow {
    fn col(&self, i: usize) -> Option<&str> {
        self.c[i - 1].as_deref()
    }
    fn uuid(&self, i: usize) -> Option<Uuid> {
        self.col(i).and_then(|s| Uuid::parse_str(s).ok())
    }
    fn num(&self, i: usize) -> Option<i64> {
        self.col(i).and_then(|s| s.parse().ok())
    }
    /// Stored JSON text; text that is not JSON is kept as a string.
    fn json(&self, i: usize) -> Value {
        match self.col(i) {
            None => Value::Null,
            Some(s) => serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.to_string())),
        }
    }
}

fn base(
    sub: Sub,
    id: String,
    at: DateTime<Utc>,
    kind: String,
    level: FeedLevel,
    title: String,
) -> FeedItem {
    FeedItem {
        id,
        source: sub.source(),
        at,
        kind,
        level,
        title,
        message: None,
        status: None,
        run_id: None,
        goal_id: None,
        workflow_id: None,
        execution_id: None,
        payload: Value::Null,
    }
}

/// Builds a feed item; `Err` means the row is malformed.
fn build(sub: Sub, r: &RawRow, at: DateTime<Utc>) -> Result<FeedItem, String> {
    let status = || r.col(2).unwrap_or_default().to_string();
    Ok(match sub {
        Sub::Exec => {
            let st = status();
            let name = r.col(5).or(r.col(1)).unwrap_or("?");
            let mut it = base(
                sub,
                format!("workflow:{}", r.fid),
                at,
                format!("execution.{st}"),
                workflow_level(&st),
                format!("Workflow «{name}»: {st}"),
            );
            it.message = r.col(4).map(str::to_string);
            it.status = Some(st);
            it.workflow_id = r.uuid(1);
            it.execution_id = Uuid::parse_str(&r.fid).ok();
            it.payload = json!({ "trigger_type": r.col(3), "workflow_version": r.num(6) });
            it
        }
        Sub::Node => {
            let st = status();
            let node = r.col(3).unwrap_or("?");
            let name = r.col(6).or(r.col(1)).unwrap_or("?");
            let mut it = base(
                sub,
                format!("workflow:node:{}", r.fid),
                at,
                format!("node.{st}"),
                workflow_level(&st),
                format!("Node «{node}» {st} in workflow «{name}»"),
            );
            it.message = r.col(4).map(str::to_string);
            it.status = Some(st);
            it.workflow_id = r.uuid(1);
            it.execution_id = r.uuid(5);
            it.payload = json!({ "node_id": node, "node_execution_id": r.fid });
            it
        }
        Sub::Audit => {
            let kind = status();
            let message = r.col(3).map(str::to_string);
            let mut it = base(
                sub,
                format!("goal:{}", r.fid),
                at,
                kind.clone(),
                goal_audit_level(&kind, message.as_deref()),
                kind,
            );
            it.message = message;
            it.run_id = r.uuid(1);
            it.goal_id = r.uuid(5);
            it.payload = r.json(4);
            it
        }
        Sub::Approval => {
            let st = r.col(4).unwrap_or_default().to_string();
            let mut it = base(
                sub,
                format!("approval:{}", r.fid),
                at,
                format!("approval.{st}"),
                approval_level(&st),
                r.col(3).unwrap_or("approval").to_string(),
            );
            it.message = r.col(7).map(str::to_string);
            it.status = Some(st);
            it.run_id = r.uuid(1);
            it.goal_id = r.uuid(2);
            it.payload = json!({ "capability": r.col(5), "tool_type_id": r.col(6) });
            it
        }
        Sub::Journal => {
            let st = r.col(3).unwrap_or_default().to_string();
            let retry_safe = r.col(5) == Some("1");
            let tool = r.col(2).unwrap_or("?");
            let title = if st == "started" {
                format!("Tool {tool}: started (outcome not recorded yet)")
            } else {
                format!("Tool {tool}: {st}")
            };
            let mut it = base(
                sub,
                format!("tool_call:{}", r.fid),
                at,
                format!("tool_call.{st}"),
                tool_call_level(&st, retry_safe),
                title,
            );
            it.message = r.col(4).map(str::to_string);
            it.status = Some(st);
            it.run_id = r.uuid(1);
            it.payload = json!({
                "idempotency_key": r.fid,
                "retry_safe": retry_safe,
                "attempts": r.num(6),
                "result": r.json(7),
            });
            it
        }
        Sub::Ledger => {
            let entry: LedgerEntry = serde_json::from_str(r.col(1).unwrap_or_default())
                .map_err(|e| format!("ledger row is not a LedgerEntry: {e}"))?;
            let mut it = base(
                sub,
                format!("model_call:{}", r.fid),
                at,
                format!("model_call.{}", entry.kind),
                if entry.ok {
                    FeedLevel::Success
                } else {
                    FeedLevel::Error
                },
                format!("{}/{}", entry.provider, entry.model),
            );
            it.message = entry.error.clone();
            it.status = Some(if entry.ok { "ok" } else { "error" }.to_string());
            it.run_id = entry.scope.goal_run_id;
            it.workflow_id = entry.scope.workflow_id;
            it.execution_id = entry.scope.execution_id;
            it.payload = serde_json::to_value(&entry).map_err(|e| e.to_string())?;
            it
        }
        Sub::PyTool => {
            let st = r.col(3).unwrap_or_default().to_string();
            let name = r.col(2).or(r.col(1)).unwrap_or("?");
            let version = r.num(7);
            let mut it = base(
                sub,
                format!("python_tool:{}", r.fid),
                at,
                format!("python_tool.{st}"),
                python_tool_level(&st),
                match version {
                    Some(v) => format!("Python tool «{name}» v{v}: {st}"),
                    None => format!("Python tool «{name}»: {st}"),
                },
            );
            it.message = r.col(5).or(r.col(4)).map(str::to_string);
            it.status = Some(st);
            it.payload = json!({
                "tool_id": r.col(1),
                "version": version,
                "duration_ms": r.num(6),
                "error_type": r.col(4),
            });
            it
        }
    })
}

#[derive(FromRow)]
struct Counts {
    active: i64,
    attention: i64,
    failed: i64,
    succeeded: i64,
    total: i64,
    last_at: Option<String>,
}

#[derive(FromRow)]
struct LastError {
    err: Option<String>,
    at: Option<String>,
}

impl Storage {
    /// One page of the unified execution feed, newest first.
    pub async fn execution_feed(&self, q: &FeedQuery) -> anyhow::Result<FeedPage> {
        let limit = q.effective_limit();
        let mut parts = Vec::new();
        let mut horizon: Option<DateTime<Utc>> = None;
        for sub in Sub::ALL {
            if !q.wants(sub.source()) || !sub.scoped(q) {
                continue;
            }
            let (items, h) = self.scan_feed_source(sub, q, limit).await?;
            parts.push(items);
            horizon = horizon.max(h);
        }
        Ok(merge_feed_bounded(parts, q, horizon))
    }

    /// Reads one source newest-first until it is exhausted or more than
    /// `limit` matching items lie strictly above the horizon (the oldest
    /// timestamp read). Returns the items and the horizon (`None` when the
    /// source was read to its end).
    async fn scan_feed_source(
        &self,
        sub: Sub,
        q: &FeedQuery,
        limit: usize,
    ) -> anyhow::Result<(Vec<FeedItem>, Option<DateTime<Utc>>)> {
        let sql = format!(
            "SELECT * FROM ({}) WHERE fat IS NOT NULL
               AND (?1 IS NULL OR fat < ?1 OR (?7 AND fat = ?1))
               AND (?2 IS NULL OR fat < ?2 OR (fat = ?2 AND fid < ?3))
             ORDER BY fat DESC, fid DESC LIMIT ?4",
            sub.inner()
        );
        let batch = (limit + 1).clamp(100, 1000);
        let before = q.before.map(|b| b.to_rfc3339());
        let workflow = q.workflow_id.map(|u| u.to_string());
        let run = q.run_id.map(|u| u.to_string());
        let mut cursor: Option<(String, String)> = None;
        let mut first_at: Option<DateTime<Utc>> = None;
        let mut scanned = 0usize;
        let mut items = Vec::new();
        loop {
            let rows = sqlx::query(&sql)
                .bind(&before)
                .bind(cursor.as_ref().map(|c| c.0.clone()))
                .bind(cursor.as_ref().map(|c| c.1.clone()))
                .bind(batch as i64)
                .bind(&workflow)
                .bind(&run)
                .bind(q.before_id.is_some())
                .fetch_all(self.pool())
                .await?;
            let n = rows.len();
            for row in rows {
                let mut c: [Option<String>; 7] = Default::default();
                for (i, slot) in c.iter_mut().enumerate() {
                    *slot = row.try_get(format!("c{}", i + 1).as_str())?;
                }
                let raw = RawRow {
                    fat: row.try_get("fat")?,
                    fid: row.try_get("fid")?,
                    c,
                };
                scanned += 1;
                cursor = Some((raw.fat.clone(), raw.fid.clone()));
                let Ok(at) = parse_dt(&raw.fat) else {
                    tracing::warn!(source = ?sub, id = %raw.fid, at = %raw.fat, "execution feed: unparsable timestamp, row skipped");
                    continue;
                };
                first_at.get_or_insert(at);
                match build(sub, &raw, at) {
                    Ok(item) => {
                        if q.min_level.is_none_or(|m| item.level >= m)
                            && q.after_cursor(item.at, &item.id)
                        {
                            items.push(item);
                        }
                    }
                    Err(e) => {
                        tracing::warn!(source = ?sub, id = %raw.fid, error = %e, "execution feed: malformed row skipped")
                    }
                }
            }
            if n < batch {
                return Ok((items, None));
            }
            let Some(h) = cursor.as_ref().and_then(|c| parse_dt(&c.0).ok()) else {
                continue;
            };
            let enough = items.len() > limit && items[limit].at > h;
            // Past the soft cap, stop as soon as the horizon moved below the
            // first row: the next page then starts strictly earlier.
            let capped = scanned >= SCAN_SOFT_CAP && first_at.is_some_and(|f| h < f);
            if enough || capped {
                return Ok((items, Some(h)));
            }
        }
    }

    /// Per-engine counters. Finished work counts within `[since, now]`;
    /// `active` and `attention` are current.
    pub async fn execution_center_state(
        &self,
        since: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> anyhow::Result<ExecutionCenterState> {
        let s = since.to_rfc3339();
        let mut engines = Vec::new();

        let mut wf = self
            .engine_counts(
                FeedSource::Workflow,
                "SELECT
                   COALESCE(SUM(status IN ('pending','running')), 0) AS active,
                   0 AS attention,
                   COALESCE(SUM(status = 'failed' AND COALESCE(finished_at, started_at) >= ?1), 0) AS failed,
                   COALESCE(SUM(status = 'completed' AND COALESCE(finished_at, started_at) >= ?1), 0) AS succeeded,
                   COALESCE(SUM(COALESCE(finished_at, started_at) >= ?1), 0) AS total,
                   MAX(COALESCE(finished_at, started_at)) AS last_at
                 FROM executions",
                "SELECT error AS err, COALESCE(finished_at, started_at) AS at FROM executions
                 WHERE status = 'failed' ORDER BY at DESC LIMIT 1",
                &s,
            )
            .await?;
        let failed_nodes: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM node_executions
             WHERE status = 'failed' AND COALESCE(finished_at, started_at) >= ?",
        )
        .bind(&s)
        .fetch_one(self.pool())
        .await?;
        wf.extra = json!({ "failed_nodes": failed_nodes });
        engines.push(wf);

        engines.push(
            self.engine_counts(
                FeedSource::Goal,
                "SELECT
                   COALESCE(SUM(status = 'running'), 0) AS active,
                   COALESCE(SUM(status IN ('waiting_approval','paused')), 0) AS attention,
                   COALESCE(SUM(status = 'failed' AND COALESCE(finished_at, last_tick_at, started_at) >= ?1), 0) AS failed,
                   COALESCE(SUM(status = 'succeeded' AND COALESCE(finished_at, last_tick_at, started_at) >= ?1), 0) AS succeeded,
                   COALESCE(SUM(COALESCE(finished_at, last_tick_at, started_at) >= ?1), 0) AS total,
                   (SELECT MAX(at) FROM agent_audit) AS last_at
                 FROM goal_runs",
                "SELECT error AS err, COALESCE(finished_at, last_tick_at, started_at) AS at FROM goal_runs
                 WHERE error IS NOT NULL AND error != '' ORDER BY at DESC LIMIT 1",
                &s,
            )
            .await?,
        );

        let mut ap = self
            .engine_counts(
                FeedSource::Approval,
                "SELECT
                   0 AS active,
                   COALESCE(SUM(status = 'pending'), 0) AS attention,
                   0 AS failed,
                   COALESCE(SUM(status IN ('approved','edited') AND COALESCE(resolved_at, created_at) >= ?1), 0) AS succeeded,
                   COALESCE(SUM(COALESCE(resolved_at, created_at) >= ?1), 0) AS total,
                   MAX(COALESCE(resolved_at, created_at)) AS last_at
                 FROM agent_approvals",
                "SELECT NULL AS err, NULL AS at WHERE ?1 IS NULL",
                &s,
            )
            .await?;
        let (rejected, timed_out): (i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(status = 'rejected'), 0), COALESCE(SUM(status = 'timed_out'), 0)
             FROM agent_approvals WHERE COALESCE(resolved_at, created_at) >= ?",
        )
        .bind(&s)
        .fetch_one(self.pool())
        .await?;
        ap.extra = json!({ "rejected": rejected, "timed_out": timed_out });
        engines.push(ap);

        let mut tc = self
            .engine_counts(
                FeedSource::ToolCall,
                "SELECT
                   COALESCE(SUM(status = 'started'), 0) AS active,
                   COALESCE(SUM(status = 'started' OR (status = 'failed' AND retry_safe = 0)), 0) AS attention,
                   COALESCE(SUM(status = 'failed' AND COALESCE(finished_at, started_at) >= ?1), 0) AS failed,
                   COALESCE(SUM(status = 'succeeded' AND COALESCE(finished_at, started_at) >= ?1), 0) AS succeeded,
                   COALESCE(SUM(COALESCE(finished_at, started_at) >= ?1), 0) AS total,
                   MAX(COALESCE(finished_at, started_at)) AS last_at
                 FROM tool_call_journal",
                "SELECT error AS err, COALESCE(finished_at, started_at) AS at FROM tool_call_journal
                 WHERE status = 'failed' ORDER BY at DESC LIMIT 1",
                &s,
            )
            .await?;
        let uncertain: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tool_call_journal WHERE status = 'failed' AND retry_safe = 0",
        )
        .fetch_one(self.pool())
        .await?;
        tc.extra = json!({ "uncertain_failures": uncertain });
        engines.push(tc);

        let mut mc = self
            .engine_counts(
                FeedSource::ModelCall,
                "SELECT
                   0 AS active,
                   0 AS attention,
                   COALESCE(SUM(json_extract(data, '$.ok') = 0 AND at >= ?1), 0) AS failed,
                   COALESCE(SUM(json_extract(data, '$.ok') = 1 AND at >= ?1), 0) AS succeeded,
                   COALESCE(SUM(at >= ?1), 0) AS total,
                   MAX(at) AS last_at
                 FROM execution_ledger",
                "SELECT json_extract(data, '$.error') AS err, at FROM execution_ledger
                 WHERE json_extract(data, '$.ok') = 0 ORDER BY at DESC LIMIT 1",
                &s,
            )
            .await?;
        let (cost, unpriced): (f64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(json_extract(data, '$.cost_usd')), 0.0),
                    COALESCE(SUM(json_extract(data, '$.cost_usd') IS NULL), 0)
             FROM execution_ledger WHERE at >= ?",
        )
        .bind(&s)
        .fetch_one(self.pool())
        .await?;
        mc.extra = json!({ "cost_usd": cost, "unpriced_calls": unpriced });
        engines.push(mc);

        engines.push(
            self.engine_counts(
                FeedSource::PythonTool,
                "SELECT
                   0 AS active,
                   0 AS attention,
                   COALESCE(SUM(status != 'success' AND created_at >= ?1), 0) AS failed,
                   COALESCE(SUM(status = 'success' AND created_at >= ?1), 0) AS succeeded,
                   COALESCE(SUM(created_at >= ?1), 0) AS total,
                   MAX(created_at) AS last_at
                 FROM custom_tool_executions",
                "SELECT COALESCE(message, error_type, status) AS err, created_at AS at
                 FROM custom_tool_executions
                 WHERE status != 'success' ORDER BY created_at DESC LIMIT 1",
                &s,
            )
            .await?,
        );

        Ok(ExecutionCenterState::new(since, now, engines))
    }

    async fn engine_counts(
        &self,
        source: FeedSource,
        counts_sql: &str,
        last_error_sql: &str,
        since: &str,
    ) -> anyhow::Result<EngineState> {
        let c: Counts = sqlx::query_as(counts_sql)
            .bind(since)
            .fetch_one(self.pool())
            .await?;
        let last: Option<LastError> = sqlx::query_as(last_error_sql)
            .bind(since)
            .fetch_optional(self.pool())
            .await?;
        let (last_error, last_error_at) = match last {
            Some(l) => (l.err, l.at.as_deref().and_then(|a| parse_dt(a).ok())),
            None => (None, None),
        };
        Ok(EngineState {
            source: Some(source),
            active: c.active,
            attention: c.attention,
            failed: c.failed,
            succeeded: c.succeeded,
            total: c.total,
            last_at: c.last_at.as_deref().and_then(|a| parse_dt(a).ok()),
            last_error,
            last_error_at,
            extra: Value::Null,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boarddo_shared::{
        CreateWorkflowRequest, ExecutionChangelogEntry, ExecutionStatus, Node, NodeExecution,
        Position, WorkflowStatus,
    };
    use chrono::{Duration, TimeZone};
    use sqlx::sqlite::SqlitePoolOptions;

    async fn storage() -> Storage {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let s = Storage::from_pool(pool);
        s.migrate().await.unwrap();
        s
    }

    fn t(secs: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap() + Duration::seconds(secs)
    }

    async fn exec(s: &Storage, sql: &str, binds: &[Option<String>]) {
        let mut q = sqlx::query(sql);
        for b in binds {
            q = q.bind(b.clone());
        }
        q.execute(s.pool()).await.unwrap();
    }

    fn o<T: ToString>(v: T) -> Option<String> {
        Some(v.to_string())
    }

    struct Fixture {
        wf: Uuid,
        run: Uuid,
        goal: Uuid,
        other_run: Uuid,
    }

    /// One row per source at distinct times (secs 10..=80).
    async fn seed(s: &Storage) -> Fixture {
        let wf = Uuid::now_v7();
        let goal = Uuid::now_v7();
        let run = Uuid::now_v7();
        let other_run = Uuid::now_v7();
        exec(
            s,
            "INSERT INTO workflows (id, name, description, version, status, definition, created_at, updated_at)
             VALUES (?, 'Sync', '', 1, 'active', '{}', ?, ?)",
            &[o(wf), o(t(0).to_rfc3339()), o(t(0).to_rfc3339())],
        )
        .await;
        let ex = Uuid::now_v7();
        exec(
            s,
            "INSERT INTO executions (id, workflow_id, workflow_version, status, trigger_type, error, started_at, finished_at)
             VALUES (?, ?, 1, 'failed', 'manual', 'boom', ?, ?)",
            &[o(ex), o(wf), o(t(5).to_rfc3339()), o(t(10).to_rfc3339())],
        )
        .await;
        exec(
            s,
            "INSERT INTO node_executions (id, execution_id, node_id, status, input, error, started_at, finished_at)
             VALUES (?, ?, 'http', 'failed', '{}', 'timeout', ?, ?)",
            &[o(Uuid::now_v7()), o(ex), o(t(6).to_rfc3339()), o(t(9).to_rfc3339())],
        )
        .await;
        exec(
            s,
            "INSERT INTO node_executions (id, execution_id, node_id, status, input, started_at, finished_at)
             VALUES (?, ?, 'ok_node', 'completed', '{}', ?, ?)",
            &[o(Uuid::now_v7()), o(ex), o(t(6).to_rfc3339()), o(t(7).to_rfc3339())],
        )
        .await;
        exec(
            s,
            "INSERT INTO goal_specs (id, title, text, metric, target, constraints, budget, policy, agent_type_id, instructions, tools, tick_interval_secs, created_at, updated_at)
             VALUES (?, 'G', 'g', '{}', 1.0, '[]', '{}', '{}', 'agent', '', '[]', 60, ?, ?)",
            &[o(goal), o(t(0).to_rfc3339()), o(t(0).to_rfc3339())],
        )
        .await;
        for (r, status) in [(run, "waiting_approval"), (other_run, "running")] {
            exec(
                s,
                "INSERT INTO goal_runs (id, goal_id, status, current, target, strategy, actions_today, actions_day, tick_count, started_at)
                 VALUES (?, ?, ?, 0, 1, '', 0, '2026-01-01', 0, ?)",
                &[o(r), o(goal), o(status), o(t(1).to_rfc3339())],
            )
            .await;
        }
        exec(
            s,
            "INSERT INTO agent_audit (id, run_id, at, kind, message, payload) VALUES (?, ?, ?, 'tick', 'tick 1', '{\"n\":1}')",
            &[o(Uuid::now_v7()), o(run), o(t(20).to_rfc3339())],
        )
        .await;
        exec(
            s,
            "INSERT INTO agent_audit (id, run_id, at, kind, message, payload) VALUES (?, ?, ?, 'tick', 'other', NULL)",
            &[o(Uuid::now_v7()), o(other_run), o(t(21).to_rfc3339())],
        )
        .await;
        exec(
            s,
            "INSERT INTO agent_approvals (id, run_id, goal_id, title, capability, tool_type_id, payload, status, created_at)
             VALUES (?, ?, ?, 'Send email?', 'email.send', 'email', '{}', 'pending', ?)",
            &[o(Uuid::now_v7()), o(run), o(goal), o(t(30).to_rfc3339())],
        )
        .await;
        exec(
            s,
            "INSERT INTO tool_call_journal (idempotency_key, run_id, type_id, status, error, retry_safe, attempts, started_at, finished_at)
             VALUES ('k1', ?, 'email', 'failed', 'smtp down', 0, 1, ?, ?)",
            &[o(run), o(t(39).to_rfc3339()), o(t(40).to_rfc3339())],
        )
        .await;
        let entry = LedgerEntry {
            id: Uuid::now_v7(),
            at: t(50),
            provider: "openai".into(),
            model: "gpt".into(),
            kind: "chat".into(),
            input_tokens: 1,
            output_tokens: 1,
            cost_usd: Some(0.25),
            duration_ms: 5,
            ok: true,
            error: None,
            scope: boarddo_shared::v2::LedgerScope {
                goal_run_id: Some(run),
                ..Default::default()
            },
        };
        s.insert_ledger_entry(&entry).await.unwrap();
        let wf_entry = LedgerEntry {
            id: Uuid::now_v7(),
            at: t(55),
            ok: false,
            error: Some("rate limit".into()),
            cost_usd: None,
            scope: boarddo_shared::v2::LedgerScope {
                workflow_id: Some(wf),
                ..Default::default()
            },
            ..entry.clone()
        };
        s.insert_ledger_entry(&wf_entry).await.unwrap();
        let tool = Uuid::now_v7();
        exec(
            s,
            "INSERT INTO custom_tools (id, name, description, language, origin, created_by, tags, execution_stats, created_at, updated_at)
             VALUES (?, 'scorer', '', 'python', 'user', 'u', '[]', '{}', ?, ?)",
            &[o(tool), o(t(0).to_rfc3339()), o(t(0).to_rfc3339())],
        )
        .await;
        exec(
            s,
            "INSERT INTO custom_tool_executions (id, tool_id, version, status, duration_ms, error_type, message, created_at)
             VALUES (?, ?, 2, 'error', 12, 'ValueError', 'bad input', ?)",
            &[o(Uuid::now_v7()), o(tool), o(t(60).to_rfc3339())],
        )
        .await;
        exec(
            s,
            "INSERT INTO custom_tool_executions (id, tool_id, version, status, duration_ms, created_at)
             VALUES (?, ?, 2, 'success', 3, ?)",
            &[o(Uuid::now_v7()), o(tool), o(t(80).to_rfc3339())],
        )
        .await;
        Fixture {
            wf,
            run,
            goal,
            other_run,
        }
    }

    #[tokio::test]
    async fn feed_merges_every_engine_newest_first() {
        let s = storage().await;
        let f = seed(&s).await;
        let page = s.execution_feed(&FeedQuery::default()).await.unwrap();
        let kinds: Vec<_> = page.items.iter().map(|i| i.kind.as_str()).collect();
        assert_eq!(
            kinds,
            [
                "python_tool.success",
                "python_tool.error",
                "model_call.chat",
                "model_call.chat",
                "tool_call.failed",
                "approval.pending",
                "tick",
                "tick",
                "execution.failed",
                "node.failed",
            ]
        );
        assert!(page.next_before.is_none());
        let exec = page
            .items
            .iter()
            .find(|i| i.kind == "execution.failed")
            .unwrap();
        assert_eq!(exec.level, FeedLevel::Error);
        assert_eq!(exec.workflow_id, Some(f.wf));
        assert_eq!(exec.message.as_deref(), Some("boom"));
        assert!(exec.title.contains("Sync"));
        let audit = page
            .items
            .iter()
            .find(|i| i.message.as_deref() == Some("tick 1"))
            .unwrap();
        assert_eq!(audit.goal_id, Some(f.goal));
        assert_eq!(audit.payload, json!({"n": 1}));
        let call = page
            .items
            .iter()
            .find(|i| i.source == FeedSource::ToolCall)
            .unwrap();
        assert_eq!(
            call.level,
            FeedLevel::Error,
            "non-retry-safe failure is an error"
        );
        let model = page.items.iter().find(|i| i.at == t(55)).unwrap();
        assert_eq!(model.level, FeedLevel::Error);
        assert_eq!(model.message.as_deref(), Some("rate limit"));
        let py = page
            .items
            .iter()
            .find(|i| i.kind == "python_tool.error")
            .unwrap();
        assert_eq!(py.message.as_deref(), Some("bad input"));
        assert!(py.title.contains("scorer") && py.title.contains("v2"));
    }

    #[tokio::test]
    async fn run_and_workflow_filters_scope_the_feed() {
        let s = storage().await;
        let f = seed(&s).await;
        let page = s
            .execution_feed(&FeedQuery {
                run_id: Some(f.run),
                ..Default::default()
            })
            .await
            .unwrap();
        let kinds: Vec<_> = page.items.iter().map(|i| i.kind.as_str()).collect();
        assert_eq!(
            kinds,
            [
                "model_call.chat",
                "tool_call.failed",
                "approval.pending",
                "tick"
            ]
        );
        assert!(page.items.iter().all(|i| i.run_id == Some(f.run)));
        assert!(!page.items.iter().any(|i| i.run_id == Some(f.other_run)));

        let page = s
            .execution_feed(&FeedQuery {
                workflow_id: Some(f.wf),
                ..Default::default()
            })
            .await
            .unwrap();
        let kinds: Vec<_> = page.items.iter().map(|i| i.kind.as_str()).collect();
        assert_eq!(
            kinds,
            ["model_call.chat", "execution.failed", "node.failed"]
        );
        assert!(page.items.iter().all(|i| i.workflow_id == Some(f.wf)));
    }

    #[tokio::test]
    async fn source_and_level_filters() {
        let s = storage().await;
        seed(&s).await;
        let page = s
            .execution_feed(&FeedQuery {
                min_level: Some(FeedLevel::Error),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(page.items.iter().all(|i| i.level == FeedLevel::Error));
        assert_eq!(page.items.len(), 5);
        let page = s
            .execution_feed(&FeedQuery {
                sources: vec![FeedSource::Approval, FeedSource::PythonTool],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(page.items.len(), 3);
        assert!(
            page.items
                .iter()
                .all(|i| matches!(i.source, FeedSource::Approval | FeedSource::PythonTool))
        );
    }

    /// Regression: paging over many rows with shared timestamps and a level
    /// filter must return every matching row exactly once.
    #[tokio::test]
    async fn paging_is_lossless_with_ties_and_level_filter() {
        let s = storage().await;
        let goal = Uuid::now_v7();
        let run = Uuid::now_v7();
        exec(
            &s,
            "INSERT INTO goal_specs (id, title, text, metric, target, constraints, budget, policy, agent_type_id, instructions, tools, tick_interval_secs, created_at, updated_at)
             VALUES (?, 'G', 'g', '{}', 1.0, '[]', '{}', '{}', 'agent', '', '[]', 60, ?, ?)",
            &[o(goal), o(t(0).to_rfc3339()), o(t(0).to_rfc3339())],
        )
        .await;
        exec(
            &s,
            "INSERT INTO goal_runs (id, goal_id, status, current, target, strategy, actions_today, actions_day, tick_count, started_at)
             VALUES (?, ?, 'running', 0, 1, '', 0, '2026-01-01', 0, ?)",
            &[o(run), o(goal), o(t(0).to_rfc3339())],
        )
        .await;
        // 600 audit rows over 60 timestamps (10 per second); every third is
        // an error. Plus 250 journal rows sharing one timestamp.
        let mut expected = std::collections::BTreeSet::new();
        for i in 0..600 {
            let id = Uuid::now_v7();
            let kind = if i % 3 == 0 { "action.failed" } else { "tick" };
            if i % 3 == 0 {
                expected.insert(format!("goal:{id}"));
            }
            exec(
                &s,
                "INSERT INTO agent_audit (id, run_id, at, kind) VALUES (?, ?, ?, ?)",
                &[o(id), o(run), o(t(100 + i / 10).to_rfc3339()), o(kind)],
            )
            .await;
        }
        for i in 0..250 {
            let key = format!("key-{i:04}");
            expected.insert(format!("tool_call:{key}"));
            exec(
                &s,
                "INSERT INTO tool_call_journal (idempotency_key, run_id, type_id, status, error, retry_safe, attempts, started_at, finished_at)
                 VALUES (?, ?, 'x', 'failed', 'e', 0, 1, ?, ?)",
                &[o(&key), o(run), o(t(130).to_rfc3339()), o(t(130).to_rfc3339())],
            )
            .await;
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut before = None;
        let mut before_id = None;
        let mut pages = 0;
        loop {
            let page = s
                .execution_feed(&FeedQuery {
                    min_level: Some(FeedLevel::Error),
                    before,
                    before_id: before_id.clone(),
                    limit: Some(37),
                    ..Default::default()
                })
                .await
                .unwrap();
            pages += 1;
            assert!(pages < 200, "paging does not terminate");
            for it in &page.items {
                assert_eq!(it.level, FeedLevel::Error);
                assert!(seen.insert(it.id.clone()), "duplicate {}", it.id);
            }
            match page.next_before {
                Some(b) => {
                    let next = (b, page.next_before_id.clone());
                    assert!(
                        before.is_none_or(|old| (b, &next.1) < (old, &before_id)),
                        "cursor must move back"
                    );
                    before = Some(b);
                    before_id = next.1;
                }
                None => break,
            }
        }
        assert_eq!(seen, expected);
    }

    #[tokio::test]
    async fn malformed_rows_are_skipped_not_fatal() {
        let s = storage().await;
        exec(
            &s,
            "INSERT INTO execution_ledger (id, at, model, data) VALUES ('bad', ?, 'm', 'not json')",
            &[o(t(5).to_rfc3339())],
        )
        .await;
        exec(
            &s,
            "INSERT INTO execution_ledger (id, at, model, data) VALUES ('bad2', 'yesterday', 'm', '{}')",
            &[],
        )
        .await;
        let page = s.execution_feed(&FeedQuery::default()).await.unwrap();
        assert!(page.items.is_empty());
    }

    #[tokio::test]
    async fn state_counts_per_engine() {
        let s = storage().await;
        let f = seed(&s).await;
        let st = s.execution_center_state(t(0), t(100)).await.unwrap();
        let get = |src| st.engines.iter().find(|e| e.source == Some(src)).unwrap();

        let wf = get(FeedSource::Workflow);
        assert_eq!((wf.failed, wf.succeeded, wf.active), (1, 0, 0));
        assert_eq!(wf.last_error.as_deref(), Some("boom"));
        assert_eq!(wf.last_error_at, Some(t(10)));
        assert_eq!(wf.extra["failed_nodes"], 1);

        let goal = get(FeedSource::Goal);
        assert_eq!((goal.active, goal.attention), (1, 1));
        assert_eq!(goal.last_at, Some(t(21)));

        let ap = get(FeedSource::Approval);
        assert_eq!(ap.attention, 1);

        let tc = get(FeedSource::ToolCall);
        assert_eq!((tc.failed, tc.attention), (1, 1));
        assert_eq!(tc.extra["uncertain_failures"], 1);
        assert_eq!(tc.last_error.as_deref(), Some("smtp down"));

        let mc = get(FeedSource::ModelCall);
        assert_eq!((mc.succeeded, mc.failed, mc.total), (1, 1, 2));
        assert_eq!(mc.extra["cost_usd"], 0.25);
        assert_eq!(mc.extra["unpriced_calls"], 1);
        assert_eq!(mc.last_error.as_deref(), Some("rate limit"));

        let py = get(FeedSource::PythonTool);
        assert_eq!((py.succeeded, py.failed), (1, 1));
        assert_eq!(py.last_error.as_deref(), Some("bad input"));

        assert_eq!(st.attention_total, 1 + 1 + 1);
        assert_eq!(st.failed_total, 1 + 1 + 1 + 1);

        // A window after every finished row counts nothing finished but keeps
        // what is active or waiting.
        let late = s.execution_center_state(t(1000), t(1001)).await.unwrap();
        assert_eq!(late.failed_total, 0);
        assert_eq!(late.attention_total, 3);
        let _ = f;
    }

    // ── finish_execution idempotency, input redaction, recovery ─────────────

    fn node_exec(execution_id: Uuid, node_id: &str, input: Value) -> NodeExecution {
        NodeExecution {
            id: Uuid::now_v7(),
            execution_id,
            node_id: node_id.into(),
            status: ExecutionStatus::Completed,
            input,
            output: Some(json!({"ok": true})),
            error: None,
            started_at: t(1),
            finished_at: Some(t(2)),
            duration_ms: Some(1000),
        }
    }

    async fn running_execution(s: &Storage) -> (Uuid, Uuid) {
        let wf = Uuid::now_v7();
        let ex = Uuid::now_v7();
        exec(
            s,
            "INSERT INTO workflows (id, name, description, version, status, definition, created_at, updated_at)
             VALUES (?, 'W', '', 1, 'draft', '{}', ?, ?)",
            &[o(wf), o(t(0).to_rfc3339()), o(t(0).to_rfc3339())],
        )
        .await;
        s.create_execution(ex, wf, 1, "manual", &json!({}))
            .await
            .unwrap();
        (wf, ex)
    }

    #[tokio::test]
    async fn finish_execution_is_idempotent() {
        let s = storage().await;
        let (_wf, ex) = running_execution(&s).await;
        let first = node_exec(ex, "http", json!({"a": 1}));
        s.finish_execution(ex, ExecutionStatus::Completed, None, &[first.clone()])
            .await
            .unwrap();
        // Duplicate finish (retry / second caller) with the same rows must
        // not fail on the primary key nor overwrite the first terminal state.
        s.finish_execution(
            ex,
            ExecutionStatus::Failed,
            Some("late".into()),
            &[first.clone()],
        )
        .await
        .unwrap();

        let got = s.get_execution(ex).await.unwrap().unwrap();
        assert_eq!(got.status, ExecutionStatus::Completed);
        assert_eq!(got.error, None);
        let nodes = s.get_node_executions(ex).await.unwrap();
        assert_eq!(nodes.len(), 1, "duplicate node row inserted");
        assert_eq!(nodes[0].id, first.id);
    }

    #[tokio::test]
    async fn finish_execution_redacts_secrets_from_node_input() {
        let s = storage().await;
        let (_wf, ex) = running_execution(&s).await;
        let ne = node_exec(
            ex,
            "http",
            json!({
                "trigger": {"headers": {"Authorization": "Bearer supersecret"}},
                "variables": {"api_key": "sk-123", "password": "hunter2", "token": "tok-xyz"}
            }),
        );
        s.finish_execution(ex, ExecutionStatus::Completed, None, &[ne])
            .await
            .unwrap();
        let raw: String =
            sqlx::query_scalar("SELECT input FROM node_executions WHERE execution_id = ?")
                .bind(ex.to_string())
                .fetch_one(s.pool())
                .await
                .unwrap();
        assert!(!raw.contains("supersecret"), "{raw}");
        assert!(!raw.contains("sk-123"), "{raw}");
        assert!(!raw.contains("hunter2"), "{raw}");
        assert!(!raw.contains("tok-xyz"), "{raw}");
        assert!(raw.contains("[REDACTED]"), "{raw}");
    }

    #[tokio::test]
    async fn recover_running_executions_marks_failed() {
        let s = storage().await;
        let (_wf, ex) = running_execution(&s).await;
        let (_wf2, done) = running_execution(&s).await;
        s.finish_execution(done, ExecutionStatus::Completed, None, &[])
            .await
            .unwrap();
        s.create_execution_changelog(ex, _wf, "manual", &json!({}), &[])
            .await
            .unwrap();
        s.append_execution_changelog(
            ex,
            &[ExecutionChangelogEntry {
                at: t(1),
                kind: "node.started".into(),
                node_id: Some("a".into()),
                message: None,
                status: None,
                error: None,
                duration_ms: None,
                output: None,
            }],
            None,
            None,
            false,
        )
        .await
        .unwrap();

        let n = s.recover_running_executions().await.unwrap();
        assert_eq!(n, 1);

        let got = s.get_execution(ex).await.unwrap().unwrap();
        assert_eq!(got.status, ExecutionStatus::Failed);
        assert_eq!(got.error.as_deref(), Some("interrupted by server restart"));
        assert!(got.finished_at.is_some());
        let log = s.get_execution_changelog(ex).await.unwrap().unwrap();
        assert_eq!(log.status, ExecutionStatus::Failed);
        // Terminal executions are untouched by recovery.
        let done = s.get_execution(done).await.unwrap().unwrap();
        assert_eq!(done.status, ExecutionStatus::Completed);
        // Second run is a no-op.
        assert_eq!(s.recover_running_executions().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn create_workflow_persists_status_and_version_atomically() {
        let s = storage().await;
        let wf = s
            .create_workflow(CreateWorkflowRequest {
                name: "W".into(),
                description: String::new(),
                status: WorkflowStatus::Active,
                nodes: vec![Node {
                    id: "t".into(),
                    type_id: "trigger.manual".into(),
                    category: None,
                    position: Position::default(),
                    config: json!({}),
                }],
                edges: vec![],
            })
            .await
            .unwrap();
        assert_eq!(wf.status, WorkflowStatus::Active);
        let versions: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM workflow_versions WHERE workflow_id = ?")
                .bind(wf.id.to_string())
                .fetch_one(s.pool())
                .await
                .unwrap();
        assert_eq!(versions, 1);
        let got = s.get_workflow(wf.id).await.unwrap().unwrap();
        assert_eq!(got.status, WorkflowStatus::Active);
    }

    #[tokio::test]
    async fn concurrent_changelog_appends_do_not_lose_events() {
        let s = storage().await;
        let (_wf, ex) = running_execution(&s).await;
        s.create_execution_changelog(ex, _wf, "manual", &json!({}), &[])
            .await
            .unwrap();
        // Two concurrent writers: read-modify-write without a transaction
        // would drop one of the events.
        let entry = |node: &str| ExecutionChangelogEntry {
            at: t(1),
            kind: "node.started".into(),
            node_id: Some(node.into()),
            message: None,
            status: None,
            error: None,
            duration_ms: None,
            output: None,
        };
        let ea = [entry("a")];
        let eb = [entry("b")];
        let (a, b) = tokio::join!(
            s.append_execution_changelog(ex, &ea, None, None, false),
            s.append_execution_changelog(ex, &eb, None, None, false),
        );
        a.unwrap();
        b.unwrap();
        let log = s.get_execution_changelog(ex).await.unwrap().unwrap();
        let started = log
            .entries
            .iter()
            .filter(|e| e.kind == "node.started")
            .count();
        assert_eq!(started, 2, "{:?}", log.entries);
    }
}
