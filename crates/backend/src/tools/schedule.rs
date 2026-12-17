//! Interval schedules for custom tools.
//!
//! A due schedule is leased atomically, run once under the key
//! `schedule:{id}:{slot}` and moved to its next slot. A slot is never
//! executed twice: a crash mid-run leaves the ledger row `interrupted`, and
//! the retry of that slot is recorded as a failure instead of re-executing.
//! Missed slots after downtime collapse into one run (no catch-up burst).

use std::sync::Arc;
use std::time::Duration;

use boarddo_shared::v2::{
    CreateToolScheduleRequest, OWNER_PRINCIPAL, SCHEDULE_PRINCIPAL, ToolSchedule,
    UpdateToolScheduleRequest, next_slot, validate_interval, validate_principal,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::storage::Storage;

use super::service::{RunContext, ToolError, ToolService};

/// How long a worker owns a claimed schedule; longer than any sandbox timeout.
const LEASE_SECS: i64 = 15 * 60;
/// Upper bound of schedules handled by one tick.
const MAX_PER_TICK: usize = 32;
pub const TICK_EVERY: Duration = Duration::from_secs(30);

fn internal(e: impl std::fmt::Display) -> ToolError {
    ToolError::Internal(e.to_string())
}

pub fn slot_key(id: Uuid, slot: DateTime<Utc>) -> String {
    format!("schedule:{id}:{}", slot.timestamp_micros())
}

pub async fn create(
    svc: &ToolService,
    storage: &Storage,
    req: CreateToolScheduleRequest,
    now: DateTime<Utc>,
) -> Result<ToolSchedule, ToolError> {
    validate_interval(req.interval_secs).map_err(ToolError::Invalid)?;
    let principal = req
        .principal
        .unwrap_or_else(|| SCHEDULE_PRINCIPAL.to_string());
    validate_principal(&principal).map_err(ToolError::Invalid)?;
    if principal == OWNER_PRINCIPAL {
        // Unattended runs must go through a grant and its budgets.
        return Err(ToolError::Invalid(
            "a schedule can not run as the owner; use a principal with a grant".into(),
        ));
    }
    let tool = svc.resolve_tool(&req.tool).await?;
    let s = ToolSchedule {
        id: Uuid::now_v7(),
        tool_id: tool.id,
        principal,
        input: req.input,
        interval_secs: req.interval_secs,
        next_run_at: req.start_at.unwrap_or(now),
        enabled: true,
        last_run_at: None,
        last_status: None,
        last_error: None,
        last_execution_id: None,
        consecutive_failures: 0,
        created_at: now,
    };
    storage.insert_tool_schedule(&s).await.map_err(internal)?;
    Ok(s)
}

pub async fn update(
    storage: &Storage,
    id: Uuid,
    req: UpdateToolScheduleRequest,
) -> Result<ToolSchedule, ToolError> {
    let cur = storage
        .get_tool_schedule(id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ToolError::NotFound("schedule not found".into()))?;
    let interval = req.interval_secs.unwrap_or(cur.interval_secs);
    validate_interval(interval).map_err(ToolError::Invalid)?;
    let input = req.input.unwrap_or(cur.input);
    let updated = storage
        .update_tool_schedule_settings(
            id,
            req.enabled.unwrap_or(cur.enabled),
            interval,
            &input,
            req.next_run_at.unwrap_or(cur.next_run_at),
        )
        .await
        .map_err(internal)?;
    if !updated {
        return Err(ToolError::NotFound("schedule not found".into()));
    }
    storage
        .get_tool_schedule(id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ToolError::NotFound("schedule not found".into()))
}

/// Outcome of one schedule slot.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SlotOutcome {
    pub schedule_id: Uuid,
    pub slot: DateTime<Utc>,
    pub status: String,
    pub error: Option<String>,
    pub execution_id: Option<Uuid>,
    /// False when another worker already moved the schedule on.
    pub recorded: bool,
}

/// Runs every due schedule once. Returns what happened to each slot.
pub async fn tick(
    svc: &ToolService,
    storage: &Storage,
    now: DateTime<Utc>,
) -> Result<Vec<SlotOutcome>, ToolError> {
    let mut out = Vec::new();
    while out.len() < MAX_PER_TICK {
        let lease_until = now + chrono::Duration::seconds(LEASE_SECS);
        let Some(s) = storage
            .claim_due_tool_schedule(now, lease_until)
            .await
            .map_err(internal)?
        else {
            break;
        };
        out.push(run_slot(svc, storage, &s, now).await?);
    }
    Ok(out)
}

async fn run_slot(
    svc: &ToolService,
    storage: &Storage,
    s: &ToolSchedule,
    now: DateTime<Utc>,
) -> Result<SlotOutcome, ToolError> {
    let slot = s.next_run_at;
    let ctx = RunContext::new(s.principal.clone(), Some(slot_key(s.id, slot)));
    let (success, status, error, execution_id) = match svc
        .run_tool_as(&s.tool_id.to_string(), s.input.clone(), &ctx)
        .await
    {
        Ok(resp) => {
            let exec = resp
                .get("execution_id")
                .and_then(Value::as_str)
                .and_then(|v| Uuid::parse_str(v).ok());
            if resp.get("status").and_then(Value::as_str) == Some("success") {
                (true, "success".to_string(), None, exec)
            } else {
                let msg = format!(
                    "{}: {}",
                    resp.get("error_type")
                        .and_then(Value::as_str)
                        .unwrap_or("Error"),
                    resp.get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("no message")
                );
                (false, "failed".to_string(), Some(msg), exec)
            }
        }
        Err(e) => {
            let status = match &e {
                ToolError::Forbidden(_) => "forbidden",
                ToolError::Exhausted(_) => "budget_exhausted",
                ToolError::Conflict(_) => "skipped",
                ToolError::NotFound(_) => "tool_missing",
                ToolError::VersionMissing(_) => "version_missing",
                _ => "error",
            };
            (false, status.to_string(), Some(e.to_string()), None)
        }
    };
    let finished = Utc::now().max(now);
    let next = next_slot(slot, s.interval_secs, finished);
    let recorded = storage
        .complete_tool_schedule_run(
            s.id,
            slot,
            next,
            success,
            &status,
            error.as_deref(),
            execution_id,
            finished,
        )
        .await
        .map_err(internal)?;
    Ok(SlotOutcome {
        schedule_id: s.id,
        slot,
        status,
        error,
        execution_id,
        recorded,
    })
}

/// Startup recovery + the periodic tick.
pub fn spawn(svc: Arc<ToolService>, storage: Storage) {
    tokio::spawn(async move {
        let mut every = tokio::time::interval(TICK_EVERY);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            match tick(&svc, &storage, Utc::now()).await {
                Ok(done) if !done.is_empty() => {
                    tracing::info!(slots = done.len(), "tool schedules ran");
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "tool schedule tick failed"),
            }
        }
    });
}

pub fn outcomes_json(o: &[SlotOutcome]) -> Value {
    json!({ "ran": o })
}
